//! Retenue de compact : un `/compact` agent-side rend la main
//! immédiatement — les prompts envoyés pendant le compact sont gardés
//! en file jusqu'au signal de fin (contexte réduit, message de clôture,
//! cancel ou timeout garde-fou).

use super::*;
use proto::EventKind;

/// Auto-compacts AUTOMatiques consécutifs sans réduction de jauge
/// constatée avant que le déclencheur ne se taise (#412) : un compact
/// qui ne réduit pas le contexte ne doit pas être retenté en boucle —
/// chaque essai coûte un tour bloqué et un « continue your task ».
const MAX_COMPACT_FAILS: u32 = 2;

/// Garde-fou anti-boucle de l'auto-compact (#412). La jauge seule ne
/// suffit pas : un agent dont le compact ne réduit pas `context_used`
/// (ou dont la jauge ne le reflète pas) ferait rejouer seuil → compact
/// → « continue your task » → seuil sans fin — la session « figée »
/// du symptôme. Ici on juge chaque auto-compact au franchissement
/// SUIVANT : la plus basse jauge vue depuis son armement est comparée
/// à sa valeur de départ — divisée par ~2 = le compact a mordu, sinon
/// échec (un simple passage sous le seuil ne suffit pas : la
/// compaction doit laisser une vraie marge, sinon le seuil est
/// regagné au tour suivant et la boucle reprend). `MAX_COMPACT_FAILS`
/// échecs d'affilée → `muted` : plus aucun déclenchement automatique
/// jusqu'à preuve d'efficacité (compact manuel / action utilisateur /
/// compact qui réduit).
#[derive(Default)]
pub(super) struct CompactGuard {
    /// Plus basse jauge contexte observée depuis l'armement du
    /// dernier auto-compact — None tant qu'aucun usage_update n'est
    /// arrivé dans la fenêtre (compté alors comme non-réduction).
    min_used: Option<u64>,
    /// `used_at_start` du dernier auto-compact, en attente du verdict
    /// qui sera rendu au prochain franchissement de seuil.
    pending_u0: Option<u64>,
    /// Auto-compacts automatiques inefficaces consécutifs.
    fails: u32,
    /// Déclenchement automatique suspendu (fails ≥ MAX_COMPACT_FAILS).
    muted: bool,
}

/// Verdict de `CompactGuard::check` — `MutedNew` = la suspension vient
/// d'être posée (le caller journalise l'événement une seule fois).
pub(super) enum CompactGate {
    Allow,
    Muted,
    MutedNew,
}

impl CompactGuard {
    /// Plie une lecture de jauge dans le minimum glissant.
    pub(super) fn note_used(&mut self, used: u64) {
        self.min_used = Some(self.min_used.map_or(used, |m| m.min(used)));
    }

    /// Un compact AUTO vient d'être armé : nouvelle fenêtre de mesure
    /// (le min repart de zéro — les lectures d'avant le compact ne
    /// disent rien de son efficacité).
    fn arm_auto(&mut self, used_at_start: Option<u64>) {
        self.pending_u0 = used_at_start;
        self.min_used = None;
    }

    /// Compact MANUEL ou message utilisateur : l'humain reprend la
    /// main — budget d'échecs et suspension levés (un /compact manuel
    /// qui réduit la jauge prouvera l'efficacité au prochain
    /// franchissement via `pending_u0`, conservé tel quel).
    fn user_takeover(&mut self) {
        self.fails = 0;
        self.muted = false;
    }

    /// Verdict au moment d'un (re)franchissement du seuil : plie la
    /// lecture courante, juge le compact précédent le cas échéant et
    /// dit si un nouvel auto-compact peut partir.
    pub(super) fn check(&mut self, used: u64) -> CompactGate {
        self.note_used(used);
        let mut just_muted = false;
        if let Some(u0) = self.pending_u0.take() {
            // Efficace = la jauge est descendue sous la MOITIÉ de la
            // valeur de départ : une compaction réelle laisse une
            // marge franche (résumé + fenêtre récente), un « compact »
            // cosmétique qui shave quelques k tokens referait franchir
            // le seuil presque aussitôt — exactement la boucle #412.
            if self.min_used.is_some_and(|m| m < u0 / 2) {
                // Franche réduction de jauge → compact efficace :
                // budget d'échecs soldé.
                self.fails = 0;
                self.muted = false;
            } else {
                self.fails = (self.fails + 1).min(MAX_COMPACT_FAILS);
                if self.fails >= MAX_COMPACT_FAILS && !self.muted {
                    self.muted = true;
                    just_muted = true;
                }
            }
        }
        if just_muted {
            CompactGate::MutedNew
        } else if self.muted {
            CompactGate::Muted
        } else {
            CompactGate::Allow
        }
    }
}

/// `/compact` (avec ou sans arguments) déclenche une compaction côté
/// agent — le prompt rend la main immédiatement mais la compaction
/// continue en arrière-plan.
pub(super) fn is_compact_cmd(text: &str) -> bool {
    text.trim_start()
        .strip_prefix("/compact")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// Heuristique de fin de compact sur un message agent : un mot en
/// "compact…" + un terme de clôture, en bornes de mot (évite de matcher
/// "uncompacted" ou un "done" noyé dans une sous-chaîne).
pub(super) fn compact_done_text(text: &str) -> bool {
    let l = text.to_lowercase();
    let mut compact = false;
    let mut done = false;
    for w in l.split(|c: char| !c.is_alphanumeric()) {
        compact |= w.starts_with("compact");
        done |= matches!(
            w,
            "compacted"
                | "compacté"
                | "compactée"
                | "cancel"
                | "cancelled"
                | "canceled"
                | "annulé"
                | "annulée"
                | "abort"
                | "aborted"
                | "finish"
                | "finished"
                | "done"
                | "interrupt"
                | "interrupted"
                | "error"
                | "errors"
                | "fail"
                | "failed"
                | "échoué"
                | "failure"
                | "cancellation"
                | "complete"
                | "completed"
                | "terminé"
                | "terminée"
        );
    }
    compact && done
}

/// Refus métier de DÉMARRAGE d'un compact (#461) : l'agent répond en
/// texte — jamais d'erreur RPC — quand il ne peut pas compacter
/// (ex. devin « Cannot compact while the agent is working. » émis en
/// réponse à un /compact steer pendant un tour). Sans détection, la
/// retenue armée restait fantôme jusqu'au timeout. Le hold n'étant
/// armé qu'autour d'un /compact délivré, un tel message dans la
/// fenêtre est un refus de démarrage, pas un contenu de compaction.
pub(super) fn compact_reject_text(text: &str) -> bool {
    let l = text.to_lowercase();
    const REFUSALS: &[&str] = &[
        "cannot compact",
        "can't compact",
        "can not compact",
        "could not compact",
        "couldn't compact",
        "unable to compact",
        "not able to compact",
        "won't compact",
        "will not compact",
        "cannot be compacted",
        "can't be compacted",
        "unable to be compacted",
        "compact is not supported",
        "compaction is not supported",
        "compact not supported",
        "impossible de compacter",
        "ne peut pas compacter",
        "pas possible de compacter",
        "compaction impossible",
        "compaction n'est pas possible",
        "compactage impossible",
    ];
    REFUSALS.iter().any(|p| l.contains(p))
}

/// (clé, valeur) d'env injectée au spawn de l'adaptateur acp-claude
/// pour piloter sa compaction native (#525) : `ACPD_AUTO_COMPACT` =
/// "on"|"off" reflète la politique compact résolue (#504 — session >
/// agent > global), l'adaptateur la traduit en DISABLE_AUTO_COMPACT
/// côté process claude à chaque spawn. None pour tout autre argv[0].
pub(super) fn native_compact_env(
    argv0: Option<&String>,
    enabled: bool,
) -> Option<(&'static str, &'static str)> {
    let is_acp_claude = argv0
        .and_then(|c| std::path::Path::new(c).file_stem())
        .and_then(|s| s.to_str())
        == Some("acp-claude");
    is_acp_claude.then_some(("ACPD_AUTO_COMPACT", if enabled { "on" } else { "off" }))
}

impl Session {
    /// Compaction native pilotée par l'AGENT (compaction_update
    /// in_progress sans hold daemon, #525) : sans elle la compaction
    /// restait invisible — aucun état « compacting », la sysline
    /// « context compacted » n'arrivant qu'après coup. Un hold
    /// daemon (/compact, auto) prime : il pose déjà cet état.
    pub(super) fn note_agent_compact_start(&self) {
        if self.compacting.lock().unwrap().is_some()
            || self.agent_compacting.swap(true, Ordering::SeqCst)
        {
            return;
        }
        self.set_state("compacting");
    }

    /// Symétrique de note_agent_compact_start : le drapeau tombe et
    /// l'état « compacting » est remplacé par celui que la session
    /// aurait sans la compaction — waiting_input si une
    /// permission/question attend, working si un tour est en vol
    /// (la compaction native a lieu en plein tour), idle sinon. Si
    /// l'état a été pris entre-temps (erreur, mort, hold daemon) on
    /// ne l'écrase pas.
    /// `succeeded` : la compaction native a réellement réduit le
    /// contexte → les /compact AUTO encore en file sont purgés (ils
    /// enchaîneleraient une Seconde compaction inutile, #525 revue) ;
    /// sur échec/annulation ils restent — filet daemon. Les /compact
    /// manuels (src User) ne sont jamais purgés.
    pub(super) fn note_agent_compact_end(&self, succeeded: bool) {
        // La purge précède le test du drapeau : un terminal « completed »
        // peut arriver sans in_progress préalable (annonce perdue) — la
        // compaction native a quand même réussi et le /compact auto en
        // file reste à purger (#525 revue). Elle émet queue_changed
        // pour resynchroniser le badge de file (#589).
        if succeeded {
            self.purge_auto_compact_prompts();
        }
        let was_open = self.agent_compacting.swap(false, Ordering::SeqCst);
        if was_open && self.meta.lock().unwrap().state == "compacting" {
            // pending_agent d'abord : une permission/question en attente
            // porte son propre état même si le tour est encore actif.
            // `busy` n'est PAS une preuve de tour en vol (drapeau de
            // runner/file) — active_prompts seul dit qu'un session/prompt
            // est réellement en cours.
            // Attente/activity d'abord ; « idle » passe par
            // settle_bg_end : la lecture du drapeau background et la
            // transition sont atomiques sous meta (review #652 r4) —
            // un agent_activity:true ne peut plus être écrasé.
            if !self.pending_agent.lock().unwrap().is_empty() {
                self.set_state("waiting_input");
            } else if self.active_prompts.load(Ordering::SeqCst) > 0 {
                self.set_state("working");
            } else {
                self.settle_bg_end(Some("working"));
            }
        }
        // Relais file : un /compact retenu par l'épisode (ou une file
        // purgée qui peut s'être vidée pendant qu'un drain la gardait
        // busy) doit repartir maintenant — sans ce spawn il attendait
        // le prochain enqueue, voire bouclait le drain en spin tant
        // que compact_delivery_wait ne lisait pas agent_compacting
        // (#525 revue r4). Le runner no-op (CAS) si un drain vit déjà
        // et libère busy lui-même sur file vide.
        self.spawn_drain();
        // Si le runner était en pleine sortie (CAS perdu pour le spawn
        // ci-dessus) et que la purge a vidé la file, busy resterait
        // collé sans runner — le prochain enqueue ne drainerait jamais
        // (#525 revue r5). release_idle_busy ne touche que le cas
        // « file vide, rien ne justifie busy ».
        self.release_idle_busy();
    }

    /// Seuil de contexte franchi : enfile `/compact` EN TÊTE de file
    /// (provenance Auto — livré sans user_message, la retenue s'armera
    /// au drain avec le flag auto → « continue your task » à la fin).
    /// En tête plutôt qu'en queue : la protection contexte prime sur
    /// les messages déjà en attente (ils patientent pendant le compact).
    pub(super) fn request_auto_compact(&self, used: u64, size: u64) {
        if self.compacting.lock().unwrap().is_some() {
            return; // un compact (manuel ou auto) tourne déjà
        }
        // Déjà un /compact en attente (franchissement double — ex.
        // baseline reset par un spawn entre trigger et drain) : un
        // doublon relancerait un second compact juste après le premier.
        if self
            .prompt_queue
            .lock()
            .unwrap()
            .iter()
            .any(super::prompt::item_is_compact)
        {
            return;
        }
        // Auto-compact désactivé — `[compact] enabled = false` global,
        // override `[agents.<id>.compact]` ou `ac.compact_enabled=off`
        // session (#423) : jamais de /compact automatique, mais le
        // franchissement du seuil reste signalé une fois — l'utilisateur
        // doit voir qu'il est dans la zone à risque et garder la main
        // sur le compact manuel. Le garde anti-boucle n'est pas jugé :
        // il ne mesure que les compacts automatiques.
        if !self.compact_policy().enabled {
            self.emit(EventKind::sys(
                "compact_threshold_off",
                serde_json::json!({ "used": used, "size": size }),
                format!(
                    "context threshold reached ({}) — auto compact disabled, run /compact manually if needed",
                    describe_usage(used, size)
                ),
            ));
            return;
        }
        // Agent qui annonce ses commandes sans y lister /compact : le
        // prompt serait retenu jusqu'à la borne du garde-fou pour rien —
        // court-circuit. Liste vide = agent muet sur ses capacités →
        // on tente quand même (le timeout borne l'échec).
        {
            let m = self.meta.lock().unwrap();
            if !m.available_commands.is_empty()
                && !m.available_commands.iter().any(|c| c.name() == "compact")
            {
                drop(m);
                self.emit(EventKind::sys(
                    "compact_unsupported",
                    serde_json::json!({ "used": used, "size": size }),
                    format!(
                        "context threshold reached ({}) — auto compact impossible: /compact not supported by the agent",
                        describe_usage(used, size)
                    ),
                ));
                return;
            }
        }
        // Garde-fou anti-boucle (#412) : juge le compact AUTO précédent
        // sur la plus basse jauge vue depuis son armement — inefficace
        // à répétition → déclenchement suspendu (muted) jusqu'à action
        // utilisateur ou compact qui réduit.
        match self.compact_guard.lock().unwrap().check(used) {
            CompactGate::Allow => {}
            CompactGate::Muted => return,
            CompactGate::MutedNew => {
                self.emit(EventKind::sys(
                    "compact_suspended",
                    serde_json::json!({ "n": MAX_COMPACT_FAILS }),
                    format!(
                        "auto compact suspended — {} consecutive compacts without context reduction (send a message or run /compact to retry)",
                        MAX_COMPACT_FAILS
                    ),
                ));
                return;
            }
        }
        self.emit(EventKind::sys(
            "compact_threshold",
            serde_json::json!({ "used": used, "size": size }),
            format!(
                "context threshold reached ({}) — automatic compact",
                describe_usage(used, size)
            ),
        ));
        self.enqueue_prompt("/compact", true, PromptSrc::Auto);
        self.spawn_drain();
    }

    /// Arme la retenue compact : le prochain retour à idle devient
    /// "compacting" et les prompts sont retenus en file jusqu'au signal
    /// de fin (contexte réduit, message agent, cancel) ou au timeout.
    /// `auto` = déclenché par le seuil démon → la fin relance l'agent.
    pub(super) fn arm_compact(&self, auto: bool) {
        // Borne du garde-fou : politique compact (session > agent >
        // global, `ac.compact_timeout_secs` / `[compact] timeout_secs`)
        // — une compaction réelle peut dépasser l'ancienne borne fixe
        // de 180 s (#461).
        let timeout_secs = self.compact_policy().effective_timeout_secs();
        let mut c = self.compacting.lock().unwrap();
        if let Some(old) = c.take() {
            old.timer.abort();
        }
        let used_at_start = self.meta.lock().unwrap().context_used;
        let me = self.me.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)).await;
            if let Some(s) = me.upgrade() {
                s.end_compact("timeout", false);
            }
        });
        *c = Some(CompactHold {
            used_at_start,
            timer,
            auto,
            timeout_secs,
        });
        // Garde anti-boucle : un armement AUTO ouvre la fenêtre de
        // mesure (min de jauge + u0 en attente de verdict) ; un
        // armement MANUEL lève la suspension — l'humain reprend la
        // main sur la compaction.
        let mut g = self.compact_guard.lock().unwrap();
        if auto {
            g.arm_auto(used_at_start);
        } else {
            g.user_takeover();
        }
    }

    /// Plie une lecture de jauge dans la fenêtre de mesure du garde
    /// anti-boucle — appelé sur chaque usage_update live.
    pub(super) fn note_compact_used(&self, used: u64) {
        self.compact_guard.lock().unwrap().note_used(used);
    }

    /// Message utilisateur délivré : même levée que le compact manuel —
    /// l'utilisateur a repris la main, le budget d'échecs repart.
    pub(super) fn note_user_turn(&self) {
        self.compact_guard.lock().unwrap().user_takeover();
    }

    /// Retire la retenue et son garde-fou — renvoie le hold pour que
    /// l'appelant lise `auto` (end_compact) ; None si rien d'armé.
    fn take_hold(&self) -> Option<CompactHold> {
        let h = self.compacting.lock().unwrap().take();
        if let Some(h) = &h {
            h.timer.abort();
        }
        h
    }

    /// Stoppe la retenue compact (annule le garde-fou) sans rien livrer.
    /// Retourne vrai si une retenue était active.
    pub(super) fn take_compact_hold(&self) -> bool {
        self.take_hold().is_some()
    }

    /// Fin normale du compact : journalise, repasse idle (si l'agent
    /// vit encore) et relance le drain pour livrer les retenus.
    /// Compact auto → « continue your task » repart en tête de file —
    /// sauf `cancelled` (cancel utilisateur exprès) : relancer derrière
    /// son dos serait se battre avec lui. Enfilé même agent mort : le
    /// drain post-respawn livrera (un respawn purge la retenue, pas la
    /// file). La file reste volatile : un redémarrage du démon la perd
    /// — le reset de baseline au spawn re-déclenchera un compact si le
    /// seuil est toujours dépassé.
    pub(super) fn end_compact(&self, reason: &str, cancelled: bool) {
        let Some(h) = self.take_hold() else {
            return;
        };
        // Timeout : rien n'a jamais confirmé la compaction — message de
        // repli honnête (« aucune confirmation après X s ») et borne
        // exposée au client, plutôt qu'un « compact done » qui laisse
        // croire à une compaction réussie (#461).
        let mut params = serde_json::json!({ "reason": reason });
        let text = match reason {
            "timeout" => {
                params["secs"] = serde_json::json!(h.timeout_secs);
                format!(
                    "compact hold released — no compaction confirmation after {}s",
                    h.timeout_secs
                )
            }
            "command rejected" => {
                "compact rejected — the agent refused to start compaction".to_string()
            }
            _ => format!("compact done — {reason}"),
        };
        self.emit(EventKind::sys("compact_done", params, text));
        if h.auto && !cancelled {
            self.emit(EventKind::sys(
                "compact_resumed",
                serde_json::json!({}),
                "resumed — sending « continue your task »",
            ));
            self.enqueue_prompt("continue your task", true, PromptSrc::Auto);
        }
        if self.is_alive() {
            // Activité background signalée (#585) : le compact est
            // soldé mais le sidechain / le tour autonome travaille
            // encore — « working » ; sinon « idle » gardé par le
            // drapeau, atomique sous meta (review #652 r4).
            self.settle_bg_end(Some("working"));
            self.spawn_drain();
        }
    }
}

/// `184 000/200 000 tokens` pour les messages de seuil.
fn describe_usage(used: u64, size: u64) -> String {
    if size > 0 {
        format!("{used}/{size} tokens")
    } else {
        format!("{used} tokens")
    }
}
