//! Rate limit provider rapporté par l'agent (`rate_limit_update` ACP,
//! ex. claude `rate_limit_event`) : état de session, pas un message.
//!
//! Les events arrivent à chaque réponse API, même quand tout va bien —
//! le JSON brut ne doit JAMAIS finir dans le fil (#460). Ici :
//!   - l'instantané complet est conservé en mémoire et relu par
//!     `session_info` (`rate_limit`) → jauge du header côté client ;
//!   - un event `rate_limit` journalisé n'est émis que quand l'état
//!     SIGNIFICATIF change (statut, fenêtre de reset, palier
//!     d'utilisation, overage) — dedupe, pas de spam périodique ;
//!   - les transitions importantes (entrée en limited/rejected, retour
//!     à allowed) laissent en plus une sysline i18n dans le fil —
//!     « rate limit atteint — reset dans Xh » est l'info qui explique
//!     pourquoi l'agent ne répond plus.

use super::*;
use proto::{RateLimitInfo, RateLimitWindow};

/// Granularité du palier d'utilisation dans la signature de dedupe :
/// 5 % — assez fin pour que la jauge bouge, assez grossier pour
/// absorber le bruit d'une fenêtre qui se remplit doucement.
const UTIL_BUCKET: f64 = 0.05;

/// Classe d'état ramenée à trois paliers : Ok (allowed/vide), Warn
/// (allowed_warning, statut inconnu non bloquant — l'agent répond
/// encore) et Limited (rejected/limited — réellement freiné).
/// `allowed_warning` n'est PAS une limitation : la traiter comme
/// telle afficherait « rate limit atteint » alors que l'agent
/// répond, et masquerait la vraie transition vers rejected.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Ok,
    Warn,
    Limited,
}

fn class_of(status: &str) -> Class {
    match status {
        "" | "allowed" => Class::Ok,
        "rejected" | "limited" => Class::Limited,
        _ => Class::Warn,
    }
}

/// Classe la plus restrictive d'un instantané : le statut global
/// prime, les fenêtres et l'overage ne comptent que s'il est vide.
/// Fenêtre « rejected » COUVERTE par l'overage (`isUsingOverage`
/// vrai, overage non rejeté) = Warn : l'extra usage sert l'appel,
/// l'agent répond encore — pas de sysline « atteint ». Seul un
/// overage lui-même épuisé/rejeté laisse le Limited franc.
fn snapshot_class(info: &RateLimitInfo) -> Class {
    let mut c = if !info.status.is_empty() {
        class_of(&info.status)
    } else {
        let mut w = info
            .windows
            .iter()
            .map(|w| class_of(&w.status))
            .max()
            .unwrap_or(Class::Ok);
        if info.is_using_overage == Some(true) {
            if let Some(o) = info.overage_status.as_deref() {
                w = w.max(class_of(o));
            }
        }
        w
    };
    if c == Class::Limited
        && info.is_using_overage == Some(true)
        && info.overage_status.as_deref().map(class_of) != Some(Class::Limited)
    {
        c = Class::Warn;
    }
    c
}

/// Fenêtre la plus contraignante : statut limited d'abord, puis
/// plus forte utilisation — c'est elle dont le reset explique le
/// blocage (annoncer le reset five_hour quand c'est seven_day qui
/// refuse serait trop optimiste).
fn blocking_window(info: &RateLimitInfo) -> Option<&RateLimitWindow> {
    info.windows
        .iter()
        .filter(|w| w.resets_at.is_some())
        .max_by(|a, b| {
            (class_of(&a.status) == Class::Limited)
                .cmp(&(class_of(&b.status) == Class::Limited))
                .then_with(|| {
                    a.utilization
                        .partial_cmp(&b.utilization)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        })
}

/// Prochain reset epoch s à annoncer : `resets_at` top-level (reset
/// de la fenêtre nommée par `rate_limit_type`) en priorité, sinon
/// celui de la fenêtre bloquante — jamais le min global des fenêtres.
fn next_reset(info: &RateLimitInfo, now: u64) -> Option<u64> {
    if let Some(t) = info.resets_at.filter(|&t| t > now) {
        return Some(t);
    }
    blocking_window(info).and_then(|w| w.resets_at.filter(|&t| t > now))
}

/// Signature de l'état significatif : classe globale, fenêtre de
/// reset, overage et palier d'utilisation par fenêtre. Deux snapshots
/// à signature égale ne produisent ni event ni sysline.
fn signature(info: &RateLimitInfo) -> String {
    let mut parts = vec![
        match snapshot_class(info) {
            Class::Ok => "ok".to_string(),
            Class::Warn => "warn".to_string(),
            Class::Limited => "L".to_string(),
        },
        info.resets_at.map(|t| t.to_string()).unwrap_or_default(),
        info.rate_limit_type.clone().unwrap_or_default(),
        info.overage_status.clone().unwrap_or_default(),
        info.is_using_overage
            .map(|b| b.to_string())
            .unwrap_or_default(),
        // Solde overage bucketé au centime : un mouvement de balance
        // seul émet bien un event (client déjà ouvert) sans spammer à
        // chaque micro-variation.
        info.overage_balance_micros
            .map(|m| (m / 10_000).to_string())
            .unwrap_or_default(),
    ];
    let mut wins: Vec<String> = info
        .windows
        .iter()
        .map(|w| {
            format!(
                "{}:{}:{:.2}:{:?}",
                w.name,
                match class_of(&w.status) {
                    Class::Ok => "ok",
                    Class::Warn => "warn",
                    Class::Limited => "L",
                },
                (w.utilization / UTIL_BUCKET).floor(),
                w.resets_at
            )
        })
        .collect();
    wins.sort();
    parts.extend(wins);
    parts.join("|")
}

impl Session {
    /// Instantané courant — relu par session_info (`rate_limit`).
    pub(crate) fn rate_limit_snapshot(&self) -> Option<RateLimitInfo> {
        self.rate_limit.lock().unwrap().clone()
    }

    /// Prochain reset exploitable d'un instantané réellement bloquant :
    /// `resetsAt` epoch est la source de vérité machine-exacte —
    /// prioritaire sur le parsing du texte d'erreur, qui reste le
    /// repli quand aucun event `rate_limit` n'est arrivé. Borné à
    /// RESET_STRUCTURED_MAX_AHEAD (fenêtres glissantes ~7 j admises).
    pub(super) fn rate_limit_reset_at(&self, now_unix: i64) -> Option<i64> {
        let info = self.rate_limit_snapshot()?;
        if snapshot_class(&info) != Class::Limited {
            return None;
        }
        let t = next_reset(&info, now_unix.max(0) as u64)? as i64;
        let ahead = t - now_unix;
        (ahead > 0 && ahead <= super::prompt::RESET_STRUCTURED_MAX_AHEAD).then_some(t)
    }

    /// Nouveau snapshot rate limit : stocke l'état complet (session_info
    /// reste frais même entre deux events émis) et ne journalise
    /// l'event `rate_limit` que si la signature significative a changé.
    /// Les transitions ok ↔ limited laissent en outre une sysline.
    pub(crate) fn note_rate_limit(&self, info: RateLimitInfo) {
        self.note_rate_limit_inner(info, true);
    }

    /// Snapshot d'une sonde EXTERNE au flux agent (quota du compte
    /// devin, #519) : l'état est toujours stocké pour session_info,
    /// mais l'event n'est journalisé/poussé que si l'agent de la
    /// session tourne. Un quota de COMPTE n'est pas une activité de
    /// la session : pour une session endormie, chaque event
    /// journalisé réécrirait events.jsonl (mtime → purge
    /// d'inactivité) et daterait last_event_ts (tri LRU) sans que la
    /// session ait rien fait. La signature n'est pas figée non plus :
    /// au réveil, le prochain poll réémet si l'état a bougé pendant
    /// le sommeil — et session_info porte déjà le snapshot frais.
    pub(crate) fn note_rate_limit_polled(&self, info: RateLimitInfo) {
        self.note_rate_limit_inner(info, self.is_alive());
    }

    fn note_rate_limit_inner(&self, info: RateLimitInfo, journal_event: bool) {
        let prev_class = {
            let mut cur = self.rate_limit.lock().unwrap();
            let prev = cur.as_ref().map(snapshot_class).unwrap_or(Class::Ok);
            *cur = Some(info.clone());
            prev
        };
        let sig = signature(&info);
        {
            let mut last = self.rate_limit_sig.lock().unwrap();
            if last.as_deref() == Some(sig.as_str()) {
                return;
            }
            if !journal_event {
                return;
            }
            *last = Some(sig);
        }
        self.emit(EventKind::RateLimit { info: info.clone() });
        let now_class = snapshot_class(&info);
        // Sysline uniquement sur bascule vers/depuis Limited — Warn
        // (allowed_warning) change la jauge via l'event mais ne
        // prétend pas que le quota est atteint.
        let was_limited = prev_class == Class::Limited;
        let is_limited = now_class == Class::Limited;
        if was_limited != is_limited {
            // Transition significative → sysline i18n (pattern #435) :
            // le reset de la fenêtre bloquante explique « pourquoi
            // l'agent ne répond plus » et « quand ça revient ».
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let reset = next_reset(&info, now).map(|t| t.saturating_sub(now));
            let window = blocking_window(&info)
                .map(|w| w.name.clone())
                .filter(|n| !n.is_empty())
                .or_else(|| info.rate_limit_type.clone());
            if is_limited {
                self.emit(EventKind::sys(
                    "rate_limited",
                    serde_json::json!({
                        "window": window,
                        "secs": reset,
                    }),
                    format!(
                        "rate limit reached{}",
                        reset
                            .map(|s| format!(" — resets in {}s", s))
                            .unwrap_or_default()
                    ),
                ));
            } else {
                self.emit(EventKind::sys(
                    "rate_limit_cleared",
                    serde_json::json!({}),
                    "rate limit cleared",
                ));
            }
        }
        // Un snapshot limited exploitable réarme l'erreur retenue même
        // SANS transition de classe : un premier Limited sans reset
        // peut être enrichi du resetsAt par l'event suivant, et un
        // quota mal classé (event arrivé avant le result) se convertit.
        if is_limited {
            self.rearm_held_error_for_limit();
        }
    }

    /// Erreur retenue pendant qu'un snapshot limited arrive : le
    /// `resetsAt` structuré est la source de vérité machine-exacte.
    /// - `quota` → `rate_limit` seulement si un reset exploitable est
    ///   connu — même critère que `classify_turn_error`/`hold_error`
    ///   (un limited sans resetsAt reste un quota bloqué, pas un
    ///   backoff à l'aveugle). La livraison fautive conservée est
    ///   re-enfilée pour que la reprise programmée rejoue un tour.
    /// - `rate_limit` → recalage seulement si l'échéance bouge :
    ///   retry_at ≈ reset + jitter (5-15 s), une tolérance de 2 min
    ///   évite de réarmer (et de réémettre une sysline) à l'identique
    ///   à chaque mise à jour d'utilisation.
    fn rearm_held_error_for_limit(&self) {
        if !self.error_held() {
            return;
        }
        let Some(e) = self.meta_snapshot().last_error else {
            return;
        };
        match e.kind.as_str() {
            "quota" => {
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                if self.rate_limit_reset_at(now_unix).is_none() {
                    return;
                }
                self.requeue_failed_prompt();
                self.hold_error("rate_limit", &e.message);
            }
            "rate_limit" => {
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let changed = match (self.rate_limit_reset_at(now_unix), e.retry_at) {
                    (Some(t), Some(rt)) => (t - rt).abs() > 120,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if changed {
                    self.hold_error("rate_limit", &e.message);
                }
            }
            _ => {}
        }
    }
}
