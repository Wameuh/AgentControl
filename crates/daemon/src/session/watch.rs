//! Watchdog « tour silencieux » : une session en tour ouvert
//! (state `working`/`compacting`) qui ne reçoit PLUS AUCUN event de
//! l'agent depuis `silence_secs` est soit un long tool call (attente
//! normale), soit une inférence gelée sans timeout côté agent
//! (cas W129 : ~4 min de stall `await_turn_completion` sans stream,
//! puis reprise naturelle). La boucle `server::watchdog` appelle
//! `watchdog_tick` périodiquement : journalisation une fois par
//! épisode, puis nudge « continue your task » en file — il s'enfile
//! derrière le tour en vol, inoffensif si le tour reprend seul,
//! salvateur si le RPC est mort sans bruit (cas #183).

use super::*;
use proto::EventKind;
use std::time::{Duration, Instant};
use tracing::warn;

use crate::server::WatchdogCfg;

/// État du watchdog par session : horloge du dernier event agent
/// reçu et marqueurs de l'épisode de silence courant (un seul log et
/// un seul nudge par épisode — les flags ne sont levés que par un
/// changement d'état, jamais par les events : un agent qui reprend
/// puis re-cale dans le même tour ne doit pas empiler les nudges en
/// file).
pub(super) struct TurnWatch {
    /// Dernier event reçu de l'agent (toute ligne JSON-RPC valide) —
    /// reculée aussi à chaque changement d'état : un état idle
    /// ancien ne doit pas faire tirer le watchdog sur le premier
    /// tour qui suit.
    pub(super) last_event: Instant,
    /// Avertissement « tour ouvert sans event » déjà journalisé pour
    /// l'épisode courant.
    pub(super) logged: bool,
    /// Nudge « continue your task » déjà enfilé pour l'épisode
    /// courant.
    pub(super) nudged: bool,
    /// Auto-interrupt (`session/cancel`) déjà tenté pour l'épisode —
    /// l'horodatage sert de borne au diagnostic « toujours silencieux »
    /// qui suit quand l'interrupt est ignoré (#501).
    pub(super) escalated: Option<Instant>,
    /// Alerte « toujours silencieux après interrupt » déjà émise pour
    /// l'épisode.
    pub(super) stuck: bool,
    /// Respawn backstop déjà demandé pour l'épisode (kill +
    /// session/load à contexte préservé — watchdog_respawn).
    pub(super) respawned: bool,
    /// `session/cancel` watchdog écrit vers l'agent et pas encore
    /// soldé — volonTAIREMENT épargné par note_agent_event : la
    /// réponse d'erreur du kill cancel→kill de l'adaptateur est une
    /// ligne agent comme une autre, et si elle remettait ce flag à
    /// zéro le respawn piloté par l'échec (« claude process
    /// killed ») ne partirait jamais (#501 review). Soldé sur fin
    /// de tour Ok ou nouveau spawn.
    pub(super) cancel_sent: bool,
    /// Demande de respawn posée par le chemin d'erreur du tour
    /// (kill attendu après cancel watchdog) — consommée par la
    /// boucle watchdog via take_respawn_request.
    pub(super) respawn_req: bool,
}

impl TurnWatch {
    pub(super) fn new() -> Self {
        Self {
            last_event: Instant::now(),
            logged: false,
            nudged: false,
            escalated: None,
            stuck: false,
            respawned: false,
            cancel_sent: false,
            respawn_req: false,
        }
    }
}

/// Prompt envoyé quand le silence dépasse le seuil — même formulation
/// que la reprise post-compact (le « continue » est le vocabulaire
/// établi pour relancer un agent silencieux).
const NUDGE_TEXT: &str = "continue your task";

impl Session {
    /// Toute ligne JSON-RPC reçue de l'agent = signe de vie : le
    /// watchdog mesure le silence depuis ce point (réponses,
    /// notifications session/update, requêtes agent→client — tout ce
    /// qui prouve que le process et le flux ACP vivent).
    pub(super) fn note_agent_event(&self) {
        self.watch.lock().unwrap().last_event = Instant::now();
    }

    /// Changement d'état de session = nouvel épisode watchdog :
    /// l'horloge repart de maintenant et les flags log/nudge de
    /// l'épisode clos sont levés (un tour suivant a son propre budget
    /// de silence — idle→working→idle→working…). Appelé par set_state
    /// sur transition effective.
    pub(super) fn watch_state_change(&self) {
        let mut w = self.watch.lock().unwrap();
        w.last_event = Instant::now();
        w.logged = false;
        w.nudged = false;
        w.escalated = None;
        w.stuck = false;
        w.respawned = false;
    }

    /// Un passage de la boucle watchdog. Tour ouvert
    /// (`working`/`compacting`) + aucun event agent depuis
    /// `silence_secs` → event système « tour ouvert sans event
    /// depuis X s » une fois par épisode ; puis, sauf si un tool call
    /// est en cours (attente normale d'un long outil — le silence est
    /// alors attendu, pas un stall), nudge « continue your task » en
    /// file derrière le tour en vol.
    ///
    /// Escalade (#501) : passé `escalate_secs` de silence SANS tool
    /// call en vol NI permission/question en attente, le tour est
    /// très probablement wedged (stream API coupée, process muet —
    /// le SDK officiel n'a aucune détection de fin dans ce cas) →
    /// `session/cancel` est envoyé à l'agent une fois par épisode.
    /// Si le silence survit `respawn_secs` après cet interrupt
    /// (l'adaptateur a eu sa grâce cancel→kill pour rien), la
    /// fonction retourne `true` : l'appelant (boucle watchdog)
    /// déclenche `watchdog_respawn` — kill + session/load à
    /// contexte préservé, la file reprend. À `escalate_secs`
    /// d'escalade supplémentaire, une alerte « toujours silencieux »
    /// est émise une fois — l'action manuelle (Interrompre /
    /// Forcer l'arrêt) reste possible.
    ///
    /// Retour : `true` = un respawn backstop est dû CE passage
    /// (au plus une fois par épisode).
    pub fn watchdog_tick(&self, cfg: &WatchdogCfg) -> bool {
        if !cfg.enabled || cfg.silence_secs == 0 {
            return false;
        }
        let state = self.meta_snapshot().state;
        if state != "working" && state != "compacting" {
            return false;
        }
        // Un épisode « working » SANS prompt en vol est possible :
        // activité background signalée par l'adaptateur
        // (agent_activity, #585 — sidechain Task / tour autonome).
        // Il est traité comme un tour ouvert, volontairement : un
        // sidechain silencieusement wedged mérite le même nudge
        // « continue your task » qu'un tour principal — le prompt
        // n'est de toute façon livré qu'en file, et un long tool
        // sidechain reste couvert par tool_inflight comme un tool
        // principal. Pas de politique dédiée pour l'instant
        // (review #652).
        // Seuil d'entrée = le plus petit des deux watchdogs : une
        // escalate_secs < silence_secs reste effective.
        let watch_secs = if cfg.escalate_secs > 0 {
            cfg.silence_secs.min(cfg.escalate_secs)
        } else {
            cfg.silence_secs
        };
        let age = self.watch.lock().unwrap().last_event.elapsed();
        if age < Duration::from_secs(watch_secs) {
            return false;
        }
        // Plafond d'attente « outil en vol » : un tool_use jamais
        // suivi de son résultat (wedge entre émission et exécution)
        // ne doit pas masquer le silence à vie — au-delà, l'entrée
        // est évincée et le watchdog normal reprend. Plancher 1 h
        // (les builds légitimes sont longs ; un escalate_secs bas
        // ne doit pas l'écourter — #501 review), 15× silence quand
        // l'escalade est off.
        let tool_cap = Duration::from_secs(if cfg.escalate_secs > 0 {
            cfg.escalate_secs.saturating_mul(6).max(3_600)
        } else {
            cfg.silence_secs.saturating_mul(15)
        });
        let tools = {
            let mut ti = self.tool_inflight.lock().unwrap();
            ti.retain(|_, since| since.elapsed() < tool_cap);
            ti.len()
        };
        // Permission/question pendante = attente légitime côté agent,
        // au même titre qu'un tool call en vol.
        let pending = !self.pending_agent.lock().unwrap().is_empty();
        let esc_dur = Duration::from_secs(cfg.escalate_secs);
        let respawn_dur = Duration::from_secs(cfg.respawn_secs);
        let sid = self.meta_snapshot().id;
        // Marquage sous le lock : un seul log, un seul nudge, une seule
        // escalade, un seul respawn et une seule alerte « stuck » par
        // épisode (les flags survivent aux events — voir TurnWatch).
        let (log, nudge, escalate, stuck, respawn, since_int) = {
            let mut w = self.watch.lock().unwrap();
            let log = !w.logged;
            w.logged = true;
            let nudge = tools == 0 && !pending && cfg.nudge && !w.nudged;
            if nudge {
                w.nudged = true;
            }
            let quiet = tools == 0 && !pending;
            let escalate =
                cfg.escalate_secs > 0 && quiet && age >= esc_dur && w.escalated.is_none();
            if escalate {
                w.escalated = Some(Instant::now());
            }
            // Interrupt ignoré : l'escalade de l'adaptateur
            // (cancel→kill) a eu `respawn_secs` pour rien → le tour
            // est mort avec le process wedged, on demande au caller
            // de recycler l'agent (session/load, file préservée).
            let respawn = cfg.respawn_secs > 0
                && quiet
                && !w.respawned
                && w.escalated.is_some_and(|t| t.elapsed() >= respawn_dur);
            if respawn {
                w.respawned = true;
            }
            // Interrupt parti mais silence toujours complet un
            // escalate_secs plus tard → l'agent l'a ignoré et le
            // backstop n'a pas (encore) suffi : le dire une fois,
            // l'escalade ne se répète pas à l'infini.
            let stuck = !escalate
                && quiet
                && cfg.escalate_secs > 0
                && !w.stuck
                && w.escalated.is_some_and(|t| t.elapsed() >= esc_dur);
            if stuck {
                w.stuck = true;
            }
            let since_int = w
                .escalated
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(age.as_secs());
            (log, nudge, escalate, stuck, respawn, since_int)
        };
        if log {
            let text = if tools > 0 {
                format!(
                    "watchdog: open turn without events for {} s — {} tool call(s) in flight, normal wait",
                    age.as_secs(),
                    tools
                )
            } else {
                format!("watchdog: open turn without events for {} s", age.as_secs())
            };
            warn!("[{sid}] {text}");
            self.emit(EventKind::sys(
                "watchdog_silence",
                serde_json::json!({ "secs": age.as_secs(), "tools": tools }),
                text,
            ));
        }
        if nudge {
            self.emit(EventKind::sys(
                "watchdog_nudge",
                serde_json::json!({}),
                "watchdog: prolonged silence — sending « continue your task »",
            ));
            // Derrière le tour en vol : le runner le livrera à la fin
            // du prompt courant. Si `busy` est faux (état working sans
            // runner — incohérence), le drain explicite transforme le
            // nudge en vrai tour : auto-réparation du stall.
            if !self.enqueue_prompt(NUDGE_TEXT, false, PromptSrc::Auto) {
                self.spawn_drain();
            }
        }
        if escalate {
            self.emit(EventKind::sys(
                "watchdog_escalate",
                serde_json::json!({ "secs": age.as_secs() }),
                format!(
                    "watchdog: {} s of silence with nothing in flight — interrupting the turn",
                    age.as_secs()
                ),
            ));
            warn!(
                "[{sid}] watchdog: {} s silent, nothing in flight — session/cancel",
                age.as_secs()
            );
            // Interrupt agent-level : la file et la compaction ne sont
            // PAS touchées (≠ h_cancel qui purge la file) — le tour
            // wedged est interrompu, les messages en file reprendront.
            if let Err(e) = self.interrupt_agent() {
                warn!("[{sid}] watchdog interrupt failed: {e:#}");
            }
        }
        if stuck {
            self.emit(EventKind::sys(
                "watchdog_stuck",
                serde_json::json!({ "secs": since_int }),
                format!(
                    "watchdog: still silent {} s after auto-interrupt — manual action needed (Interrupt / Kill)",
                    since_int
                ),
            ));
            warn!(
                "[{sid}] watchdog: still silent {} s after interrupt",
                since_int
            );
        }
        respawn
    }

    /// Interrupt au niveau agent (`session/cancel` ACP) SANS vider la
    /// file ni solder la compaction — escalation watchdog : on débloque
    /// un tour wedged en préservant les messages en file (≠ `cancel`
    /// du handler qui purge via clear_queue, et ≠ end_compact qui
    /// relancerait « continue your task » derrière le dos d'un arrêt
    /// voulu). Si l'agent ignore l'interrupt, l'adaptateur tue le
    /// process claude après sa grâce cancel→kill ; le backstop
    /// `respawn_secs` (watchdog_respawn côté serveur) recycle alors
    /// l'agent à contexte préservé — la file reprend.
    pub(super) fn interrupt_agent(&self) -> anyhow::Result<()> {
        match self.meta_snapshot().native_session_id {
            Some(sid) => {
                self.write_line(&crate::acp::notification(
                    "session/cancel",
                    crate::acp::session_cancel_params(&sid),
                ))?;
                // L'adaptateur peut traduire ce cancel en kill du
                // process wedged : l'échec « process killed » du
                // tour en vol déclenchera alors le respawn
                // (respawn_req — prompt.rs), indépendamment du
                // backstop timer `respawn_secs`.
                self.watch.lock().unwrap().cancel_sent = true;
                Ok(())
            }
            None => Err(anyhow::anyhow!("no native session id")),
        }
    }

    /// Vrai si le chemin d'erreur d'un tour a demandé un respawn
    /// watchdog (kill attendu après cancel auto) — consommé par la
    /// boucle watchdog qui appelle `watchdog_respawn`.
    pub fn take_respawn_request(&self) -> bool {
        std::mem::take(&mut self.watch.lock().unwrap().respawn_req)
    }

    /// Vrai si la mort du backend agent a demandé un respawn
    /// watchdog (notification `agent_process_exited` ou échec RPC
    /// « process not running » — #518) — consommé par la boucle
    /// watchdog comme take_respawn_request.
    pub fn take_dead_respawn_request(&self) -> bool {
        self.dead_respawn_req.swap(false, Ordering::SeqCst)
    }

    /// Compte une tentative de respawn backend-mort et rend son rang
    /// (1-based) — watchdog_respawn l'appelle avant kill_for_respawn
    /// et borne à DEAD_RESPAWN_MAX (crash-loop #518). Le compteur ne
    /// se remet à zéro que sur un tour réussi (TurnOutcome::Ok).
    pub fn note_dead_respawn_attempt(&self) -> u64 {
        self.dead_respawn_fails.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Annule la tentative comptée par `note_dead_respawn_attempt` —
    /// pour les refus qui n'ont JAMAIS lancé de spawn (cap a2a
    /// saturé, #536 review) : DEAD_RESPAWN_MAX ne doit payer que les
    /// vraies tentatives, sinon quelques refus externes épuisaient le
    /// budget et coupaient l'auto-respawn définitivement.
    pub fn undo_dead_respawn_attempt(&self) {
        let _ = self
            .dead_respawn_fails
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            });
    }

    /// Le respawn « backend mort » est-il encore justifié ?
    /// Revalidation juste avant kill_for_respawn (même discipline
    /// que respawn_warranted) : entre la pose de la demande et le
    /// tick watchdog, une action explicite (Kill/Sleep) a pu
    /// changer l'état — « dead » (kill volontaire) et « asleep »
    /// (endormie volontaire) excluent le respawn. Pas de borne
    /// streak ici : elle est vérifiée par l'appelant qui la
    /// comptabilise (watchdog_respawn DeadBackend).
    pub fn dead_respawn_warranted(&self) -> bool {
        self.agent_dead()
            && !self.is_spawning()
            && !self.is_waking()
            && !matches!(
                self.meta_snapshot().state.as_str(),
                "dead" | "asleep" | "starting"
            )
    }

    /// Le respawn watchdog est-il encore justifié ? Revalidation
    /// juste avant `kill_for_respawn` : entre la pose de la demande
    /// et le tick suivant (check_secs), une action utilisateur
    /// explicite (Kill/Sleep/Resume/Clear) a pu changer l'état —
    /// la session en « error » au moment de l'échec ne le prouve
    /// plus (#501 review).
    ///
    /// - `from_turn_error` : la session doit être TOUJOURS dans
    ///   l'erreur produite par le tour tué (kill-ish dans
    ///   last_error) — tout autre état (dead/asleep/starting/idle)
    ///   invalide la demande.
    /// - backstop timer : tour toujours ouvert ET silence frais
    ///   d'au moins `silence_secs`.
    pub fn respawn_warranted(&self, silence_secs: u64, from_turn_error: bool) -> bool {
        let m = self.meta_snapshot();
        if from_turn_error {
            return m.state == "error"
                && m.last_error.as_ref().is_some_and(|le| {
                    le.message.contains("killed") || le.message.contains("not running")
                });
        }
        (m.state == "working" || m.state == "compacting")
            && self.watch.lock().unwrap().last_event.elapsed()
                >= Duration::from_secs(silence_secs.max(30))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{kinds, tmp_session};
    use super::super::PromptSrc;
    use super::*;
    use crate::server::WatchdogCfg;
    use proto::ToolStatus;
    use std::time::{Duration, Instant};

    fn cfg() -> WatchdogCfg {
        WatchdogCfg {
            enabled: true,
            silence_secs: 60,
            nudge: true,
            escalate_secs: 0,
            respawn_secs: 0,
            check_secs: 20,
        }
    }

    /// Tour ouvert + horloge fraîche → rien ; horloge reculée au-delà
    /// du seuil → log + nudge une seule fois ; un nouvel event ne
    /// réarme PAS (flags collés à l'épisode, voir TurnWatch).
    #[tokio::test]
    async fn watchdog_silence_nudge_once() {
        let (s, dir) = tmp_session("watch-silence");
        let c = cfg();
        // Idle → le watchdog ne regarde pas.
        s.watchdog_tick(&c);
        assert!(kinds(&dir).iter().all(|k| *k != "system"));

        s.set_state("working");
        s.watchdog_tick(&c); // horloge fraîche (set_state vient de toucher)
        assert!(!kinds(&dir).contains(&"system"));

        // Silence > seuil → un system + un « continue your task » Auto.
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(120);
        s.watchdog_tick(&c);
        let ks = kinds(&dir);
        assert!(ks.contains(&"system"));
        {
            let q = s.prompt_queue.lock().unwrap();
            assert_eq!(q.len(), 1);
            assert_eq!(q.front().unwrap().text, NUDGE_TEXT);
            assert_eq!(q.front().unwrap().src, PromptSrc::Auto);
        }
        // Second passage : ni second log ni second nudge.
        s.watchdog_tick(&c);
        assert_eq!(kinds(&dir).iter().filter(|k| **k == "system").count(), 2);
        assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tool call en cours : le silence est de l'attente normale → log
    /// explicite mais JAMAIS de nudge en file.
    #[tokio::test]
    async fn watchdog_tool_in_flight_no_nudge() {
        let (s, dir) = tmp_session("watch-tool");
        let c = cfg();
        s.set_state("working");
        s.tool_inflight
            .lock()
            .unwrap()
            .insert("call-1".into(), Instant::now());
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(120);
        s.watchdog_tick(&c);
        assert!(kinds(&dir).contains(&"system"));
        assert!(s.prompt_queue.lock().unwrap().is_empty());
        // Le tool se termine → le prochain épisode (changement d'état)
        // peut nudge.
        s.tool_inflight.lock().unwrap().clear();
        s.set_state("idle");
        s.set_state("working");
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(120);
        s.watchdog_tick(&c);
        assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Le suivi des tool calls : Pending/Running → en vol,
    /// Done/Failed → sorti ; un nouvel épisode (idle→working) réarme
    /// log+nudge.
    #[tokio::test]
    async fn watchdog_episode_reset() {
        let (s, dir) = tmp_session("watch-reset");
        let c = cfg();
        s.set_state("working");
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(120);
        s.watchdog_tick(&c);
        assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
        // Retour à idle puis nouveau tour : flags levés → nouveau
        // log + nouveau nudge autorisés.
        s.prompt_queue.lock().unwrap().clear();
        s.set_state("idle");
        s.set_state("working");
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(120);
        s.watchdog_tick(&c);
        assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Escalade #501 : silence > escalate_secs sans rien en vol →
    /// session/cancel part vers l'agent une seule fois par épisode,
    /// la file n'est PAS purgée. Un tool en vol ou une permission
    /// pendante bloquent l'escalade (attente légitime).
    #[tokio::test]
    async fn watchdog_escalate_interrupts_once() {
        let (s, dir) = tmp_session("watch-esc");
        // Agent « vivant » : stdin factice + session native connue —
        // on vérifie la ligne session/cancel réellement écrite.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<super::super::agent::StdinLine>();
        *s.stdin_tx.lock().unwrap() = Some(tx);
        s.meta.lock().unwrap().native_session_id = Some("n1".into());
        let c = WatchdogCfg {
            enabled: true,
            silence_secs: 60,
            nudge: true,
            escalate_secs: 120,
            respawn_secs: 0,
            check_secs: 20,
        };
        s.set_state("working");
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(130);
        s.watchdog_tick(&c);
        // Une sysline watchdog_escalate + la notification écrite.
        let sys: Vec<String> = std::fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "system")
            .filter_map(|v| v["code"].as_str().map(String::from))
            .collect();
        assert!(sys.contains(&"watchdog_escalate".to_string()), "{sys:?}");
        let line = rx.try_recv().expect("session/cancel written");
        let v: serde_json::Value = serde_json::from_str(&line.line).unwrap();
        assert_eq!(v["method"], "session/cancel");
        // Le cancel arme la marque « kill attendu » : l'échec
        // « process killed » du tour en vol demandera le respawn
        // (et survivra à la ligne d'erreur, contrairement aux flags
        // d'épisode — voir TurnWatch::cancel_sent).
        assert!(s.watch.lock().unwrap().cancel_sent);
        // Second passage : pas de second cancel (une escalade/épisode).
        s.watchdog_tick(&c);
        assert!(rx.try_recv().is_err());
        // Tool en vol → l'escalade ne tire pas (nouvel épisode).
        s.set_state("idle");
        s.set_state("working");
        s.tool_inflight
            .lock()
            .unwrap()
            .insert("call-1".into(), Instant::now());
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(600);
        s.watchdog_tick(&c);
        assert!(rx.try_recv().is_err());
        // … et la session n'a jamais été escaladée.
        let sys: Vec<String> = std::fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "system")
            .filter_map(|v| v["code"].as_str().map(String::from))
            .collect();
        assert_eq!(
            sys.iter().filter(|c| *c == "watchdog_escalate").count(),
            1,
            "{sys:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Interrupt ignoré : passé un second escalate_secs de silence
    /// complet, l'alerte « toujours silencieux » part une fois —
    /// escalated est armé à la main pour sauter l'escalade initiale.
    #[tokio::test]
    async fn watchdog_stuck_after_ignored_interrupt() {
        let (s, dir) = tmp_session("watch-stuck");
        let c = WatchdogCfg {
            enabled: true,
            silence_secs: 60,
            nudge: true,
            escalate_secs: 120,
            respawn_secs: 0,
            check_secs: 20,
        };
        s.set_state("working");
        // Escalade déjà tentée il y a > escalate_secs, silence total
        // depuis : le tour n'a jamais repris.
        s.watch.lock().unwrap().escalated = Some(Instant::now() - Duration::from_secs(130));
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(300);
        s.watchdog_tick(&c);
        let sys: Vec<String> = std::fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "system")
            .filter_map(|v| v["code"].as_str().map(String::from))
            .collect();
        assert!(sys.contains(&"watchdog_stuck".to_string()), "{sys:?}");
        // Une seule fois par épisode.
        s.watchdog_tick(&c);
        let sys: Vec<String> = std::fs::read_to_string(dir.join("events.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "system")
            .filter_map(|v| v["code"].as_str().map(String::from))
            .collect();
        assert_eq!(
            sys.iter().filter(|c| *c == "watchdog_stuck").count(),
            1,
            "{sys:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Backstop respawn (#501) : escalade partie il y a > respawn_secs
    /// et silence toujours complet → watchdog_tick retourne true UNE
    /// fois (la boucle watchdog déclenche watchdog_respawn). Un
    /// tool en vol ou une permission pendante bloquent le respawn au
    /// même titre que l'escalade.
    #[tokio::test]
    async fn watchdog_respawn_backstop_once() {
        let (s, dir) = tmp_session("watch-respawn");
        let c = WatchdogCfg {
            enabled: true,
            silence_secs: 60,
            nudge: true,
            escalate_secs: 120,
            respawn_secs: 90,
            check_secs: 20,
        };
        s.set_state("working");
        s.watch.lock().unwrap().escalated = Some(Instant::now() - Duration::from_secs(100));
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(300);
        assert!(s.watchdog_tick(&c), "respawn dû après interrupt ignoré");
        // Une seule fois par épisode.
        assert!(!s.watchdog_tick(&c));
        // … et un tool en vol bloque le respawn (nouvel épisode —
        // flags réarmés à la main, le cycle réel les remet à zéro
        // sur activity).
        s.set_state("idle");
        s.set_state("working");
        {
            let mut w = s.watch.lock().unwrap();
            w.respawned = false;
            w.escalated = Some(Instant::now() - Duration::from_secs(200));
            w.last_event = Instant::now() - Duration::from_secs(600);
        }
        s.tool_inflight
            .lock()
            .unwrap()
            .insert("call-1".into(), Instant::now());
        assert!(!s.watchdog_tick(&c), "tool en vol = attente légitime");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// respawn_warranted (#501 review) : le respawn piloté par
    /// l'erreur de tour n'est plus justifié dès que l'utilisateur a
    /// agi entre la pose de la demande et le tick (kill/sleep/
    /// resume changent l'état) ou que last_error n'est plus
    /// kill-ish ; le chemin timer exige toujours un tour ouvert +
    /// silence frais.
    #[tokio::test]
    async fn respawn_warranted_revalidation() {
        let (s, dir) = tmp_session("watch-warrant");
        s.set_state("working");
        s.hold_error("other", "claude process killed");
        assert_eq!(s.meta_snapshot().state, "error");
        assert!(s.respawn_warranted(240, true));
        // Kill utilisateur entre la pose et le tick → dead.
        s.set_state("dead");
        assert!(!s.respawn_warranted(240, true));
        // … ou une toute autre erreur en place.
        s.set_state("error");
        s.hold_error("auth", "bad credentials");
        assert!(!s.respawn_warranted(240, true));
        // Chemin timer : working + silence ≥ silence_secs.
        s.set_state("working");
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(300);
        assert!(s.respawn_warranted(240, false));
        s.watch.lock().unwrap().last_event = Instant::now();
        assert!(!s.respawn_warranted(240, false));
        // … et un état error ne passe jamais par le chemin timer.
        s.set_state("error");
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(9999);
        assert!(!s.respawn_warranted(240, false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// take_respawn_request : la demande posée par le chemin
    /// d'erreur du tour est consommée une fois par la boucle
    /// watchdog.
    #[test]
    fn respawn_request_taken_once() {
        let (s, dir) = tmp_session("watch-req");
        assert!(!s.take_respawn_request());
        s.watch.lock().unwrap().respawn_req = true;
        assert!(s.take_respawn_request());
        assert!(!s.take_respawn_request());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #518 : take_dead_respawn_request consomme une fois la demande
    /// posée par note_agent_dead ; dead_respawn_warranted exige
    /// agent_dead et exclut les états où le respawn n'a plus de sens
    /// (dead = kill volontaire, asleep/starting = cycle de vie).
    #[tokio::test]
    async fn dead_respawn_request_and_warrant() {
        let (s, dir) = tmp_session("watch-dead-req");
        assert!(!s.take_dead_respawn_request());
        assert!(!s.dead_respawn_warranted(), "pas mort → pas justifié");
        s.note_agent_dead("claude process not running");
        assert!(s.agent_dead());
        assert!(s.take_dead_respawn_request());
        assert!(!s.take_dead_respawn_request());
        // État « error » (cas nominal #518 : mort pendant un hold) →
        // le respawn est justifié.
        s.hold_error("dead", "claude process not running");
        assert_eq!(s.meta_snapshot().state, "error");
        assert!(s.dead_respawn_warranted());
        // Kill volontaire entre la pose et le tick → dead : plus
        // de respawn.
        s.set_state("dead");
        assert!(!s.dead_respawn_warranted());
        s.set_state("error");
        s.hold_error("dead", "claude process not running");
        // Spawn déjà en cours.
        s.spawning.store(true, Ordering::SeqCst);
        assert!(!s.dead_respawn_warranted());
        s.spawning.store(false, Ordering::SeqCst);
        // Mort signalée mais nouvelle génération (spawn reset
        // agent_dead) → plus rien.
        s.agent_dead
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!s.dead_respawn_warranted());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #501 review : une notice watchdog SYNTHÉTIQUE de l'adaptateur
    /// (`update.watchdog == true` — émise par le silence qu'elle
    /// dénonce) ne doit PAS réarmer last_event, sinon l'escalade
    /// n'arrive jamais à échéance. Toute autre ligne agent compte.
    #[tokio::test]
    async fn synthetic_watchdog_notice_keeps_silence_clock() {
        let (s, dir) = tmp_session("watch-synth");
        s.set_state("working");
        let gen = s.spawn_gen.load(std::sync::atomic::Ordering::SeqCst);
        s.watch.lock().unwrap().last_event = Instant::now() - Duration::from_secs(700);
        // Notice marquée synthétique → ignorée par note_agent_event.
        let line = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "n1", "update": {
                "sessionUpdate": "notice", "watchdog": true,
                "message": "claude silent for 700s"}}})
        .to_string();
        s.handle_agent_line(&line, gen).await;
        assert!(
            s.watch.lock().unwrap().last_event.elapsed() >= Duration::from_secs(690),
            "notice synthétique ne doit pas réarmer l'horloge"
        );
        // Une vraie ligne agent (notice non marquée) réarme.
        let line = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "n1", "update": {
                "sessionUpdate": "notice", "message": "api retry #1"}}})
        .to_string();
        s.handle_agent_line(&line, gen).await;
        assert!(
            s.watch.lock().unwrap().last_event.elapsed() < Duration::from_secs(10),
            "ligne agent réelle = signe de vie"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #515 : une notice watchdog synthétique reçue alors que la
    /// session est en « error » est ignorée — plus aucun prompt ne
    /// peut être légitimement en vol, le conseil « interrupt » est
    /// sans objet et la sysline est du bruit de waiter orphelin.
    /// En « working » la même notice passe et est journalisée.
    #[tokio::test]
    async fn synthetic_notice_dropped_in_error_state() {
        let (s, dir) = tmp_session("watch-err-notice");
        s.set_state("error");
        let gen = s.spawn_gen.load(std::sync::atomic::Ordering::SeqCst);
        let line = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "n1", "update": {
                "sessionUpdate": "notice", "watchdog": true,
                "message": "claude silent for 700s"}}})
        .to_string();
        s.handle_agent_line(&line, gen).await;
        assert!(
            !kinds(&dir).contains(&"system"),
            "notice watchdog en error ne doit pas être journalisée"
        );
        // Même ligne en « working » : journalisée normalement.
        s.set_state("working");
        s.handle_agent_line(&line, gen).await;
        assert!(kinds(&dir).contains(&"system"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// apply_tool_update maintient tool_inflight : un tool Pending
    /// puis Done ne laisse rien en vol.
    #[test]
    fn tool_inflight_tracking() {
        let (s, dir) = tmp_session("watch-tools");
        s.apply_tool_update(
            "c1".into(),
            ToolStatus::Running,
            String::new(),
            None,
            Some("bash".into()),
            Some("execute".into()),
            None,
            None,
            false,
        );
        assert_eq!(s.tool_inflight.lock().unwrap().len(), 1);
        s.apply_tool_update(
            "c1".into(),
            ToolStatus::Done,
            String::new(),
            None,
            None,
            None,
            None,
            None,
            false,
        );
        assert!(s.tool_inflight.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
