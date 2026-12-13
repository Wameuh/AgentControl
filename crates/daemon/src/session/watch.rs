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
}

impl TurnWatch {
    pub(super) fn new() -> Self {
        Self {
            last_event: Instant::now(),
            logged: false,
            nudged: false,
            escalated: None,
            stuck: false,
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
    /// `session/cancel` est envoyé à l'agent une fois par épisode ;
    /// l'adaptateur applique sa grâce cancel→kill→resume et la file
    /// reprend. Si le silence survit à un second `escalate_secs`,
    /// une alerte « toujours silencieux » est émise une fois —
    /// l'action manuelle (Interrompre / Forcer l'arrêt) reste possible.
    pub fn watchdog_tick(&self, cfg: &WatchdogCfg) {
        if !cfg.enabled || cfg.silence_secs == 0 {
            return;
        }
        let state = self.meta_snapshot().state;
        if state != "working" && state != "compacting" {
            return;
        }
        // Seuil d'entrée = le plus petit des deux watchdogs : une
        // escalate_secs < silence_secs reste effective.
        let watch_secs = if cfg.escalate_secs > 0 {
            cfg.silence_secs.min(cfg.escalate_secs)
        } else {
            cfg.silence_secs
        };
        let age = self.watch.lock().unwrap().last_event.elapsed();
        if age < Duration::from_secs(watch_secs) {
            return;
        }
        // Plafond d'attente « outil en vol » : un tool_use jamais
        // suivi de son résultat (wedge entre émission et exécution)
        // ne doit pas masquer le silence à vie — au-delà, l'entrée
        // est évincée et le watchdog normal reprend. 6× escalate
        // (défaut 1 h) ou 15× silence quand l'escalade est off.
        let tool_cap = Duration::from_secs(if cfg.escalate_secs > 0 {
            cfg.escalate_secs.saturating_mul(6)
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
        let sid = self.meta_snapshot().id;
        // Marquage sous le lock : un seul log, un seul nudge, une seule
        // escalade et une seule alerte « stuck » par épisode (les flags
        // survivent aux events — voir TurnWatch).
        let (log, nudge, escalate, stuck) = {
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
            // Interrupt parti mais silence toujours complet un
            // escalate_secs plus tard → l'agent l'a ignoré (aucune
            // mécanique cancel→kill côté adaptateur) : le dire une
            // fois, l'escalade ne se répète pas à l'infini.
            let stuck = !escalate
                && quiet
                && cfg.escalate_secs > 0
                && !w.stuck
                && w.escalated.is_some_and(|t| t.elapsed() >= esc_dur);
            if stuck {
                w.stuck = true;
            }
            (log, nudge, escalate, stuck)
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
                serde_json::json!({ "secs": age.as_secs() }),
                format!(
                    "watchdog: still silent {} s after auto-interrupt — manual action needed (Interrupt / Kill)",
                    age.as_secs()
                ),
            ));
            warn!(
                "[{sid}] watchdog: still silent {} s after interrupt",
                age.as_secs()
            );
        }
    }

    /// Interrupt au niveau agent (`session/cancel` ACP) SANS vider la
    /// file ni solder la compaction — escalation watchdog : on débloque
    /// un tour wedged en préservant les messages en file (≠ `cancel`
    /// du handler qui purge via clear_queue, et ≠ end_compact qui
    /// relancerait « continue your task » derrière le dos d'un arrêt
    /// voulu). L'adaptateur traduit le cancel en interrupt + grâce
    /// cancel→kill→resume quand le process ignore l'interrupt.
    pub(super) fn interrupt_agent(&self) -> anyhow::Result<()> {
        match self.meta_snapshot().native_session_id {
            Some(sid) => self.write_line(&crate::acp::notification(
                "session/cancel",
                crate::acp::session_cancel_params(&sid),
            )),
            None => Err(anyhow::anyhow!("no native session id")),
        }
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
        );
        assert!(s.tool_inflight.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
