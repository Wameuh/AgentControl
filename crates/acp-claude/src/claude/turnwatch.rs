//! Fallback de completion `end_turn`, watchdog et corrélation
//! prompts/result — extrait de `claude.rs` (taille du module).
//!
//! Couvre le trou protocolaire où claude termine un tour par un
//! `stop_reason` terminal puis n'émet JAMAIS le `type=result` final
//! (anthropics/claude-code#30333, #1920, #39700) : sans ça le RPC
//! `session/prompt` reste ouvert et le démon affiche « working » à
//! jamais. Voir les commentaires de chaque fonction pour les règles
//! de corrélation FIFO / late-result / Stop hooks.

use super::Shared;
use acp_core::RpcError;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Réglages temporels du fallback de completion et du watchdog —
/// surchargeables par env (tests, tuning prod).
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// Grâce laissée au `result` normal après un stop_reason terminal
    /// avant de synthétiser la completion (fallback).
    pub result_grace: Duration,
    /// Âge max d'un crédit de late-result : un `result` arrivant après
    /// le fallback solde le tour DÉJÀ résolu, pas le prompt suivant.
    /// Un crédit dont le result n'arrive jamais expire pour ne pas
    /// absorber les results des tours suivants.
    pub late_result_ttl: Duration,
    /// Silence stdout de claude avec prompt en vol → notice diagnostic
    /// (cas sans end_turn NI result — ex. anthropics/claude-code#39700).
    pub silence_warn: Duration,
    /// Délai après session/cancel sans `result` → kill du process
    /// wedged (l'interrupt a été ignoré ; la session reste reprenable
    /// via --resume).
    pub cancel_grace: Duration,
    /// Période du watchdog.
    pub watchdog_tick: Duration,
    /// Borne du report du fallback pendant un Stop hook en vol : un
    /// Stop hook s'exécute APRÈS le end_turn et AVANT le result — le
    /// tour n'est pas fini tant qu'il n'a pas répondu. Au-delà de
    /// cette grâce (hook lui-même wedged) on laisse le fallback
    /// tirer plutôt que de recréer un hang éternel.
    pub stop_hook_grace: Duration,
    /// Plafond « outil en vol » pour le silence watchdog : un
    /// tool_use jamais suivi de tool_result (wedge entre émission
    /// et exécution) est évincé au-delà — sinon un orphelin
    /// masquerait le silence à vie (#501). 1 h par défaut.
    pub tool_inflight_max: Duration,
    /// Borne de la porte de readiness MCP avant un prompt : les
    /// connecteurs claude.ai s'attachent en async et un tour shapé
    /// trop tôt ne voit pas leurs outils (#530).
    pub mcp_ready_timeout: Duration,
    /// Intervalle de polling `mcp_status` pendant l'attente.
    pub mcp_ready_poll: Duration,
    /// Grâce de découverte : `mcp_status` peut répondre une liste
    /// vide tant que le fetch claude.ai n'a pas abouti — en dessous
    /// de cet âge depuis le spawn on continue de poller plutôt que
    /// de déclarer prêt.
    pub mcp_discovery_grace: Duration,
}

impl Timings {
    pub(crate) fn from_env() -> Self {
        fn ms(name: &str, default: u64) -> Duration {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_millis)
                .unwrap_or_else(|| Duration::from_millis(default))
        }
        Self {
            result_grace: ms("ACPD_RESULT_GRACE_MS", 3_000),
            late_result_ttl: ms("ACPD_LATE_RESULT_TTL_MS", 60_000),
            silence_warn: ms("ACPD_SILENCE_WARN_MS", 120_000),
            cancel_grace: ms("ACPD_CANCEL_GRACE_MS", 30_000),
            watchdog_tick: ms("ACPD_WATCHDOG_TICK_MS", 10_000),
            stop_hook_grace: ms("ACPD_STOP_HOOK_GRACE_MS", 120_000),
            tool_inflight_max: ms("ACPD_TOOL_INFLIGHT_MAX_MS", 3_600_000),
            mcp_ready_timeout: ms("ACPD_MCP_READY_TIMEOUT_MS", 10_000),
            mcp_ready_poll: ms("ACPD_MCP_READY_POLL_MS", 300),
            mcp_discovery_grace: ms("ACPD_MCP_DISCOVERY_GRACE_MS", 2_000),
        }
    }
}

/// Fin de tour détectée côté messages assistant (stop_reason
/// terminal) en attente du `result` qui devrait suivre.
pub(crate) struct PendingEnd {
    /// stopReason ACP synthétisé (end_turn — seul stop armant).
    stop: &'static str,
    /// Instant d'armement — l'échéance de fallback est
    /// armed_at + result_grace.
    armed_at: Instant,
    /// Un Stop hook a été armé JUSTE APRÈS ce end_turn
    /// (hook_started) : une réponse bloquante prouve que CETTE fin
    /// était prématurée — elle est désarmée quel que soit le nombre
    /// de waiters (contrairement aux frames de continuation, une
    /// réponse de hook est sans ambiguïté : elle appartient au tour
    /// qui vient de finir).
    hooked: bool,
    /// Uuids des messages user du tour qui a armé cette fin —
    /// stampés par le CLI sur la première frame de réponse du tour
    /// (`user_message_uuid(s)`). Vide sur les versions sans stamp :
    /// la corrélation retombe sur les règles positionnelles.
    pub(crate) uuids: Vec<String>,
    /// Armée alors qu'AUCUN waiter n'était en file — fin d'un tour
    /// autonome (task-notification) ou continuation post-résolution.
    /// Elle ne doit JAMAIS solder un prompt : un waiter apparu
    /// pendant la grâce lui est étranger (son propre end_turn/son
    /// propre result viendront) — la dépiler par FIFO volait sa
    /// résolution (#652 review).
    pub(crate) waiterless: bool,
}

/// Crédit de late-result : quand il a été posé (TTL) et les uuid des
/// messages user du tour que le fallback a résolu — la signature qui
/// permet à `handle_result` de reconnaître « ce result solde le tour
/// déjà résolu » plutôt qu'un tour sans waiter (activité autonome,
/// #585).
#[derive(Debug)]
pub(crate) struct LateCredit {
    pub(crate) at: Instant,
    pub(crate) uuids: Vec<String>,
}

/// Prompt en attente de son `result`. `uuid` est le champ posé sur la
/// ligne user envoyée à claude : le `result` liste les uuid des
/// messages qu'il solde (`user_message_uuids`, tous les prompts
/// fusionnés au tour ; `user_message_uuid` en repli) — corrélation
/// exacte, un steer fusionné est soldé AVEC le tour, un message pas
/// encore consommé garde son waiter pour son propre result (#515).
pub(crate) struct PromptWaiter {
    pub(crate) uuid: String,
    pub(crate) tx: oneshot::Sender<Result<Value, RpcError>>,
}

/// File des prompts `session/prompt` en attente de leur `result`,
/// avec l'état de corrélation fin de tour / fallback. Un seul mutex
/// pour waiters, pending_ends et crédits : le fallback et
/// `handle_result` ne peuvent pas s'entrelacer.
///
/// Attribution : un `result` portant `user_message_uuids` solde
/// EXACTEMENT les waiters listés (succès comme erreur) ; sans ces
/// champs (CLI < 2.1.259) on retombe sur le FIFO — dans le scénario
/// dégradé « result manquant puis tour suivant » l'ordre d'arrivée
/// des `result` ne permet pas de distinguer à quel prompt ils
/// appartiennent, le FIFO peut donc attribuer le result du tour N au
/// prompt N-1 déjà résolu par fallback (absorbé par le crédit) et les
/// stopReason peuvent se croiser. Mieux vaut une attribution
/// approximative qu'un hang ; les notices fallback gardent la trace.
#[derive(Default)]
pub struct PromptQueue {
    pub(crate) waiters: VecDeque<PromptWaiter>,
    /// stop_reasons terminaux vus sur la chaîne principale, en
    /// attente du `result` qui devrait suivre chacun — FIFO comme les
    /// tours. Plusieurs entrées sont possibles précisément dans le
    /// scénario du bug (result manquant puis tour suivant).
    pub(crate) pending_ends: VecDeque<PendingEnd>,
    /// Crédits de late-result : un `result` arrivant APRÈS un fallback
    /// solde le tour déjà résolu — il ne doit pas être attribué au
    /// prompt suivant. Horodaté (TTL) : si le result n'arrive jamais,
    /// le crédit expire au lieu d'absorber les résultats suivants.
    /// Les `uuids` du PendingEnd soldé étiquettent le crédit : un
    /// result absorbed peut alors distinguer « late-result d'un tour
    /// résolu » (les siens) d'un « tour autonome » (task-notification,
    /// #585) — les deux familles soldent le signal d'activité
    /// background (`note_bg_end_unless_sidechain_tools`).
    pub(crate) late_results: VecDeque<LateCredit>,
    /// Dernière notice « claude silent » émise (anti-spam watchdog).
    pub(crate) silence_notice_at: Option<Instant>,
    /// Notices « claude silent » déjà émises pour l'épisode courant —
    /// pilote le backoff exponentiel (une par silence_warn, puis
    /// intervalles ×2 plafonnés) : un waiter orphelin ne doit pas
    /// inonder le journal à cadence fixe (#515).
    pub(crate) silence_repeats: u32,
    /// Nombre de prompts résolus (result, fallback, kill) — mark de
    /// corrélation pour le watchdog de cancel : un cancel n'est soldé
    /// que quand le tour interrompu a produit sa résolution, pas quand
    /// la file entière est vide (un prompt suivant ne doit pas payer
    /// la deadline d'un interrupt déjà abouti).
    pub(crate) resolved: u64,
    /// Stop hooks en vol (`--include-hook-events`, hook_event=Stop) :
    /// ils tournent après le end_turn et avant le result — le tour
    /// n'est pas fini tant qu'ils n'ont pas répondu. `since` = début
    /// du plus ancien hook en vol (borne stop_hook_grace).
    pub(crate) stop_hooks: u32,
    pub(crate) stop_hook_since: Option<Instant>,
    /// Outils en vol : `tool_use` vus (assistant, toute chaîne) sans
    /// `tool_result` correspondant (user). Un long outil (build de
    /// plusieurs minutes, bash lent) ne produit RIEN sur stdout
    /// pendant son exécution — ce silence est légitime, pas un
    /// figeage de génération : le watchdog ne doit émettre AUCUNE
    /// notice tant que l'ensemble n'est pas vide (#501). L'instant
    /// d'entrée borne l'attente : au-delà de
    /// `Timings::tool_inflight_max` l'entrée est évincée (tool_use
    /// orphelin = wedge entre émission et exécution).
    pub(crate) tools_in_flight: HashMap<String, Instant>,
    /// Sous-ensemble SIDECHAIN de tools_in_flight (tool_use avec
    /// parent_tool_use_id) : un long outil de sous-agent peut
    /// chevaucher la résolution du prompt principal — ses frames
    /// ont toutes été émises PENDANT que des waiters existaient,
    /// donc note_bg_activity les a ignorées, et l'outil ne produit
    /// rien pendant son exécution (#652 review r2). À la résolution
    /// du dernier waiter, un reste non vide arme agent_activity —
    /// la session ne repasse pas « idle » pendant l'outil.
    pub(crate) sidechain_tools: HashMap<String, Instant>,
    /// Uuids des messages user du tour en cours de stream — stampés
    /// par le CLI sur la première frame de réponse (assistant /
    /// stream_event). Instantané au moment où une fin de tour est
    /// armée : c'est l'étiquette qui permet à `handle_result` de
    /// consommer la `pending_end` du tour réellement soldé (#515).
    /// Remis à zéro à chaque result.
    pub(crate) current_turn_uuids: Vec<String>,
    /// Activité « hors prompt » déjà signalée au démon
    /// (`agent_activity active:true`) : claude continue d'émettre des
    /// frames APRÈS le result qui a soldé le session/prompt —
    /// sidechain d'un sous-agent Task ou tour autonome relancé par une
    /// task-notification (#585). Sans ce signal la session affiche
    /// « idle » pendant que l'agent travaille. Soldé par
    /// `active:false` quand le travail hors prompt se termine —
    /// résultat autonome, late-result absorbé, ou résolution d'un
    /// waiter quand plus aucun outil sidechain ne tourne
    /// (`settle_bg_on_waiter_resolution`).
    pub(crate) bg_active: bool,
}

// ---------------------------------------------------------------------------
// Fonctions fallback / watchdog
// ---------------------------------------------------------------------------

/// stop_reason terminal d'un message assistant principal → stopReason
/// ACP. Exclus : tool_use/null (le tour continue), pause_turn (tour
/// suspendu qui reprendra — pas une fin), et refusal/max_tokens :
/// claude peut ENCHAÎNER automatiquement après eux (fallback model
/// sur refusal — system/model_refusal_fallback, reprise
/// max-output-tokens) avec un silence supérieur à la grâce. Le
/// end_turn de la continuation arma le fallback à sa place ; si le
/// tour est vraiment fini sans result, le watchdog cancel/kill et la
/// notice silence prennent le relais.
fn terminal_stop_reason(s: &str) -> Option<&'static str> {
    match s {
        "end_turn" | "stop_sequence" => Some("end_turn"),
        _ => None,
    }
}

/// Une frame main-chain postérieure à une fin armée : si UN SEUL
/// prompt est non résolu, cette activité ne peut être que la
/// continuation de son tour (Stop hook decision=block /
/// additionalContext, reprise après hook) — aucun prompt plus récent
/// ne peut l'expliquer → les fins armées étaient prématurées, on les
/// désarme (le end_turn de la continuation réarmera sa propre grâce).
///
/// Avec 2+ waiters l'attribution est structurellement ambiguë (un
/// prompt steer peut avoir été poussé avant la fin du tour
/// précédent) : on GARDE les fins armées — le fallback les résoudra
/// en FIFO, ce qui vaut mieux qu'une désarmement qui recréerait le
/// hang. Les fins sans waiter sont de toute façon ignorées au drain.
pub(crate) fn disarm_ends_on_continuation(q: &mut PromptQueue) {
    if q.waiters.len() <= 1 {
        q.pending_ends.clear();
    }
}

/// Cycle de vie des Stop hooks (`--include-hook-events`) : un Stop
/// hook s'exécute APRÈS le end_turn et AVANT le result — il peut être
/// lent, et surtout renvoyer decision=block / additionalContext ou
/// sortir en code 2 : le tour continue alors (le end_turn était
/// prématuré). Sans ce suivi le fallback résoudrait le prompt pendant
/// que claude produit encore la suite.
pub(crate) fn track_stop_hook(shared: &Shared, subtype: &str, v: &Value) {
    if v.get("hook_event").and_then(Value::as_str) != Some("Stop") {
        return;
    }
    let mut q = shared.prompts.lock().unwrap();
    match subtype {
        "hook_started" => {
            if q.stop_hooks == 0 {
                q.stop_hook_since = Some(Instant::now());
            }
            q.stop_hooks += 1;
            // Le hook a été déclenché par le end_turn le plus récent
            // (dos de la deque) — on le marque pour qu'une réponse
            // bloquante sache quelle fin est prématurée.
            if let Some(e) = q.pending_ends.back_mut() {
                e.hooked = true;
            }
        }
        "hook_progress" => {
            // Hook long mais vivant : la borne court à partir de la
            // dernière activité du hook.
            if q.stop_hooks > 0 {
                q.stop_hook_since = Some(Instant::now());
            }
        }
        "hook_response" => {
            q.stop_hooks = q.stop_hooks.saturating_sub(1);
            if q.stop_hooks == 0 {
                q.stop_hook_since = None;
            }
            // Sortie bloquante → le tour continue : la fin qui a
            // déclenché ce hook était prématurée — désarmée par
            // identité (marque `hooked`), indépendamment du nombre
            // de waiters : un prompt queued ne peut pas avoir
            // commencé, la réponse prouve à quel tour elle appartient.
            // Repli sur la règle « un seul prompt en vol » pour les
            // fins non rattachées à un hook.
            if stop_hook_blocks(v) {
                q.pending_ends.retain(|e| !e.hooked);
                disarm_ends_on_continuation(&mut q);
            }
        }
        _ => {}
    }
}

/// Le `hook_response` Stop indique-t-il une poursuite du tour ?
/// `decision: "block"` ou `additionalContext` dans le JSON de sortie
/// du hook, ou exit_code 2 — MAIS `continue: false` dans ce JSON
/// prend le dessus sur tout (y compris exit 2) : ce n'est alors PAS
/// une continuation.
fn stop_hook_blocks(v: &Value) -> bool {
    let out = v
        .get("stdout")
        .or_else(|| v.get("output"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Ok(j) = serde_json::from_str::<Value>(out.trim()) {
        let cont = j
            .get("continue")
            .or_else(|| j.pointer("/hookSpecificOutput/continue"));
        if cont.and_then(Value::as_bool) == Some(false) {
            return false;
        }
        if j.get("decision").and_then(Value::as_str) == Some("block")
            || j.pointer("/hookSpecificOutput/additionalContext")
                .is_some_and(|c| !c.is_null())
        {
            return true;
        }
    }
    v.get("exit_code").and_then(Value::as_i64) == Some(2)
}

/// Suit le stop_reason des messages assistant de la chaîne PRINCIPALE
/// (jamais sidechain/`parent_tool_use_id`, jamais isReplay — filtrés
/// en amont) pour armer le fallback de completion : claude n'émet
/// pas toujours le `result` final (anthropics/claude-code#30333,
/// #1920, #39700 — end_turn visible puis silence). Sans ça le RPC
/// session/prompt reste ouvert et le démon affiche « working » à
/// jamais alors que le contenu final est déjà streamé.
pub(crate) fn track_turn_end(shared: &Arc<Shared>, msg: &Value) {
    let stop = match msg.get("stop_reason").and_then(Value::as_str) {
        Some(s) => s,
        // stop_reason absent/null : pas de verdict — ne pas désarmer
        // les fins de tour éventuellement armées.
        None => return,
    };
    // stop_reason explicite non terminal (tool_use, pause_turn…) :
    // le tour continue — on n'arme rien. Les fins de tour DÉJÀ
    // armées ne sont JAMAIS désarmées ici : avec des prompts
    // queued/steered, l'activité qui suit un end_turn peut
    // appartenir au tour SUIVANT, pas à celui qui vient de finir —
    // les vider casserait le fallback du tour précédent.
    let Some(acp_stop) = terminal_stop_reason(stop) else {
        return;
    };
    let mut q = shared.prompts.lock().unwrap();
    let uuids = q.current_turn_uuids.clone();
    let waiterless = q.waiters.is_empty();
    q.pending_ends.push_back(PendingEnd {
        stop: acp_stop,
        armed_at: Instant::now(),
        hooked: false,
        uuids,
        waiterless,
    });
    drop(q);
    // Timer de grâce : à l'échéance on draine les fins de tour
    // dues (le drain est idempotent — un result déjà arrivé a
    // dépilé l'entrée).
    let grace = shared.timings.result_grace;
    let sh = shared.clone();
    tokio::spawn(async move {
        tokio::time::sleep(grace).await;
        drain_overdue_ends(&sh);
    });
}

/// Résout par fallback tout `pending_end` dont la grâce est écoulée
/// et dont le `result` n'est pas arrivé — dans l'ordre FIFO. Chaque
/// résolution pose un crédit de late-result : le vrai `result`, s'il
/// arrive ensuite, solde ce tour-ci SANS dépiler le waiter suivant.
/// Appelé par les timers de grâce ET en backstop par le watchdog.
fn drain_overdue_ends(shared: &Shared) {
    let grace = shared.timings.result_grace;
    let now = Instant::now();
    let mut resolved: Vec<(&'static str, oneshot::Sender<Result<Value, RpcError>>)> = Vec::new();
    let mut orphan_end = false;
    {
        let mut q = shared.prompts.lock().unwrap();
        // Stop hook en vol et frais : le end_turn qui a armé ces fins
        // n'était pas la fin du tour — on reporte le fallback. Passé
        // stop_hook_grace (hook wedged) on laisse tirer quand même.
        if q.stop_hooks > 0
            && q.stop_hook_since
                .is_some_and(|t| now.duration_since(t) < shared.timings.stop_hook_grace)
        {
            return;
        }
        while let Some(pe) = q.pending_ends.front() {
            if pe.armed_at + grace > now {
                break;
            }
            let pe = q.pending_ends.pop_front().unwrap();
            // La fin ne peut solder que LE waiter de son tour :
            // - armée sans waiter (tour autonome / continuation) →
            //   jamais de prompt à résoudre, même si un waiter est
            //   apparu pendant la grâce (étranger à ce tour) ;
            // - stampée (pe.uuids non vide) → le waiter dont l'uuid
            //   figure dans SON tour, pas le premier en file ;
            // - non stampée → repli FIFO historique.
            let owner = if pe.waiterless {
                None
            } else if pe.uuids.is_empty() {
                if q.waiters.is_empty() {
                    None
                } else {
                    Some(0)
                }
            } else {
                q.waiters
                    .iter()
                    .position(|w| pe.uuids.iter().any(|u| u == &w.uuid))
            };
            if let Some(i) = owner {
                let w = q.waiters.remove(i).unwrap();
                q.late_results.push_back(LateCredit {
                    at: now,
                    uuids: pe.uuids.clone(),
                });
                q.resolved += 1;
                resolved.push((pe.stop, w.tx));
            } else {
                // Fin de tour sans waiter à elle (result déjà passé,
                // prompt jamais enregistré, ou tour autonome
                // task-notification soldé par fallback) : rien à
                // résoudre, pas de crédit — mais la fin effective de
                // ce tour solde l'épisode background qu'il a pu
                // armer, sinon bg_active restait coincé à vrai et la
                // session « working » à jamais (#652 review).
                orphan_end = true;
            }
        }
    }
    if !resolved.is_empty() {
        // Même solde que handle_result : clôture/armement du signal
        // background à la résolution du dernier waiter — un tool
        // sidechain en vol n'est plus invisible, un épisode soldé
        // par le fallback est clôturé (reviews #652 r2/r3/r5).
        settle_bg_on_waiter_resolution(shared);
    }
    if orphan_end {
        // Sous réserve d'un outil sidechain encore en vol : sa
        // chaîne produira les frames qui solderont.
        note_bg_end_unless_sidechain_tools(shared);
    }
    for (stop, tx) in resolved {
        // Trace explicite : ce n'est PAS le chemin nominal — le bug
        // upstream (result absent) reste visible dans les logs et le fil.
        tracing::warn!("claude result missing — {stop} fallback");
        shared.update(json!({
            "sessionUpdate": "notice",
            "message": format!(
                "claude result missing — {stop} fallback: prompt resolved without upstream result"
            ),
        }));
        let _ = tx.send(Ok(json!({"stopReason": stop})));
    }
}

/// Activité « hors prompt » : claude peut continuer à produire des
/// frames APRÈS le result qui a soldé le session/prompt — sidechain
/// d'un sous-agent Task ou tour autonome relancé par une
/// task-notification (#585). Sans waiter, rien ne résoudra un
/// hypothétique prompt et l'état « idle » du tour précédent est déjà
/// rendu : on signale au démon qu'il y a du travail en vol
/// (`agent_activity`) pour que la session n'affiche pas « idle »
/// pendant ce temps. Dédupliqué par `bg_active` — un seul signal par
/// épisode, remis à zéro à chaque result.
pub(crate) fn note_bg_activity(shared: &Shared) {
    let emit = {
        let mut q = shared.prompts.lock().unwrap();
        if !q.waiters.is_empty() || q.bg_active {
            false
        } else {
            q.bg_active = true;
            true
        }
    };
    if emit {
        shared.update(json!({
            "sessionUpdate": "agent_activity",
            "active": true,
        }));
    }
}

/// Fin d'un tour soldé SANS waiter (résultat absorbé — late-result ou
/// tour autonome) : si de l'activité background avait été signalée,
/// ce résultat la solde → retour au repos. Un résultat qui résout des
/// waiters ne passe pas ici : l'idle qui suit appartient au
/// prompt_rpc, et l'activité background éventuelle est re-signalée au
/// prochain événement (`bg_active` y est remis à zéro).
pub(crate) fn note_bg_end(shared: &Shared) {
    let emit = {
        let mut q = shared.prompts.lock().unwrap();
        std::mem::take(&mut q.bg_active)
    };
    if emit {
        shared.update(json!({
            "sessionUpdate": "agent_activity",
            "active": false,
        }));
    }
}

/// Clôture du signal background à la fin d'un tour ABSORBÉ
/// (late-result d'un tour soldé par fallback, #652 review r3) : le
/// résultat solde la continuation du tour, mais un tool_use
/// sidechain encore en vol continue de travailler — son tool_result
/// et la suite de sa chaîne solderont le signal. Sans outil
/// sidechain suivi, aucune frame ne viendra : on clôt ici, sinon
/// `bg_active` restait vrai à jamais et la session ne repassait
/// plus jamais « idle ».
pub(crate) fn note_bg_end_unless_sidechain_tools(shared: &Shared) {
    let close = {
        let mut q = shared.prompts.lock().unwrap();
        let max = shared.timings.tool_inflight_max;
        q.sidechain_tools.retain(|_, since| since.elapsed() < max);
        q.sidechain_tools.is_empty()
    };
    if close {
        note_bg_end(shared);
    }
}

/// Solde du signal background à la résolution d'un waiter — result
/// normal ou fallback end_turn (#652 review r5). Trois cas :
///
/// - épisode OUVERT sans outil sidechain suivi : ce result a soldé
///   le travail — émettre `active:false`. L'effacement silencieux
///   laissait le drapeau démon vrai à jamais quand la completion
///   d'une task était absorbée par le tour suivant (message fusionné
///   pendant un tour, #515) : plus aucune frame ne venait solder.
/// - pas d'épisode mais tool_use sidechain en vol : armer
///   `active:true` — son silence d'exécution est la fenêtre idle
///   du bug (review r2).
/// - épisode ouvert AVEC outil sidechain : rien — la chaîne
///   continue, elle soldera elle-même.
///
/// `waiters` est relu sous verrou : appelé seulement quand le
/// DERNIER waiter vient d'être résolu côté appelant, mais un
/// prompt suivant a pu s'enregistrer entre-temps.
pub(crate) fn settle_bg_on_waiter_resolution(shared: &Shared) {
    enum Act {
        None,
        Close,
        Arm,
    }
    let act = {
        let mut q = shared.prompts.lock().unwrap();
        let max = shared.timings.tool_inflight_max;
        q.sidechain_tools.retain(|_, since| since.elapsed() < max);
        if q.bg_active {
            if q.sidechain_tools.is_empty() {
                q.bg_active = false;
                Act::Close
            } else {
                Act::None
            }
        } else if q.waiters.is_empty() && !q.sidechain_tools.is_empty() {
            q.bg_active = true;
            Act::Arm
        } else {
            Act::None
        }
    };
    match act {
        Act::Close => {
            shared.update(json!({
                "sessionUpdate": "agent_activity",
                "active": false,
            }));
        }
        Act::Arm => {
            shared.update(json!({
                "sessionUpdate": "agent_activity",
                "active": true,
            }));
        }
        Act::None => {}
    }
}

/// Watchdog périodique — couvre les hangs SANS stop_reason terminal
/// (milieu de tour figé, anthropics/claude-code#39700) que le fallback
/// ne peut pas deviner :
///
/// - silence stdout prolongé avec prompt en vol → notice visible ;
/// - cancel sans `result` sous cancel_grace → kill du process wedged
///   (la session reste reprenable : le transcript vit côté claude).
///
/// La mesure porte sur l'activité stdout de claude — jamais sur les
/// pipes : un waiter ac-wait fd-leaké (#425/#503) ne peut ni fabriquer
/// ni masquer ce diagnostic, et ne bloque pas la résolution d'un
/// prompt dont le `result` arrive normalement.
pub(crate) async fn watchdog_loop(shared: Arc<Shared>) {
    loop {
        tokio::time::sleep(shared.timings.watchdog_tick).await;
        if shared.is_dead() {
            return;
        }
        watchdog_tick(&shared).await;
    }
}

async fn watchdog_tick(shared: &Shared) {
    // Backstop du fallback : un timer de grâce perdu (ordonnancement)
    // ne doit pas laisser une fin de tour échu sans résolution.
    drain_overdue_ends(shared);
    let now = Instant::now();
    // Cancel en attente de la résolution du tour interrompu ? Le mark
    // `resolved` avance dès que N'IMPORTE quel prompt est résolu — le
    // premier résultat post-cancel est forcément celui du tour
    // interrompu (FIFO), donc un prompt suivant ne paie jamais la
    // deadline d'un interrupt déjà abouti.
    let cancel_pending = *shared.cancel_at.lock().unwrap();
    if let Some((dl, mark)) = cancel_pending {
        let (waiting, resolved) = {
            let q = shared.prompts.lock().unwrap();
            (!q.waiters.is_empty(), q.resolved)
        };
        if !waiting || resolved > mark {
            *shared.cancel_at.lock().unwrap() = None;
        } else if now >= dl {
            let grace = shared.timings.cancel_grace;
            tracing::warn!("claude ignored interrupt for {grace:?} — killing wedged process");
            shared.update(json!({
                "sessionUpdate": "notice",
                // Synthétique comme la notice de silence : émise par
                // le watchdog, pas par l'agent — ne doit pas compter
                // comme activité (watchdog démon, #501).
                "watchdog": true,
                "message": format!(
                    "claude did not answer interrupt within {}s — process killed; the session can be resumed (session/load)",
                    grace.as_secs()
                ),
            }));
            shared.kill().await;
        }
        return;
    }
    // Silence stdout avec prompt en vol ? (permission ou control en
    // attente = attente LÉGITIME côté claude — pas de diagnostic ;
    // outil en vol = long tool call, silence attendu — idem, #501.)
    let (waiting, silent_for, last_notice, tools) = {
        let mut q = shared.prompts.lock().unwrap();
        let waiting = !q.waiters.is_empty() || !q.pending_ends.is_empty();
        if !waiting {
            // Ménage : des tool_use orphelins (tour avorté sans
            // tool_result) ne doivent pas masquer un futur silence.
            q.tools_in_flight.clear();
        } else {
            // Plafond d'attente : un tool_use jamais suivi de son
            // tool_result (wedge entre émission et exécution) est
            // évincé — sinon l'entrée orpheline masquerait le
            // silence à vie (#501).
            let max = shared.timings.tool_inflight_max;
            q.tools_in_flight.retain(|_, since| since.elapsed() < max);
        }
        // Sidechain : toujours évincé par TTL (jamais de clear
        // global — un outil de sous-agent peut légitimement survivre
        // à la résolution du prompt, #652 review r2).
        let max = shared.timings.tool_inflight_max;
        q.sidechain_tools.retain(|_, since| since.elapsed() < max);
        let blocked = !shared.perm_cancel.lock().unwrap().is_empty()
            || !shared.ctrl_pending.lock().unwrap().is_empty();
        let last = *shared.last_activity.lock().unwrap();
        (
            waiting && !blocked,
            now.duration_since(last),
            q.silence_notice_at,
            q.tools_in_flight.len(),
        )
    };
    if !waiting || tools > 0 {
        if !waiting {
            let mut q = shared.prompts.lock().unwrap();
            q.silence_notice_at = None;
            q.silence_repeats = 0;
        }
        return;
    }
    let warn = shared.timings.silence_warn;
    if silent_for < warn {
        return;
    }
    // Backoff : la n-ième notice n'est réémise qu'après
    // warn × 2^min(i,4) — 120 s, 4 min, 8 min, 16 min, 32 min puis
    // ~32 min de pas fixe. Un hang réel garde un signal régulier ;
    // un waiter orphelin (cas #515) ne spamme plus à cadence fixe.
    let repeats = shared.prompts.lock().unwrap().silence_repeats;
    let interval = warn.saturating_mul(1u32 << repeats.min(4));
    let rewarn = last_notice
        .map(|t| now.duration_since(t) >= interval)
        .unwrap_or(true);
    if rewarn {
        {
            let mut q = shared.prompts.lock().unwrap();
            q.silence_notice_at = Some(now);
            q.silence_repeats = q.silence_repeats.saturating_add(1);
        }
        tracing::warn!("claude stdout silent for {silent_for:?} with prompt pending");
        shared.update(json!({
            "sessionUpdate": "notice",
            // Marqueur « synthétique » : cette notice est émise PAR
            // le silence qu'elle dénonce — le démon ne doit PAS la
            // compter comme activité agent (sinon elle réarme
            // last_event et l'escalade ne part jamais, #501).
            "watchdog": true,
            "message": format!(
                "claude silent for {}s with a prompt in flight and no tool running — possible hang; interrupt the session to recover",
                silent_for.as_secs()
            ),
        }));
    }
}
