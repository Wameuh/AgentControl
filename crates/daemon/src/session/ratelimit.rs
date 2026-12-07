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

/// Classe d'état ramenée à « ok » vs « limited » : tout statut non
/// "allowed"/vide (rejected, limited, allowed_warning…) est traité
/// comme une restriction — le détail reste dans l'instantané.
fn limited(status: &str) -> bool {
    !status.is_empty() && status != "allowed"
}

/// Statut le plus restrictif d'un instantané : le statut global prime,
/// les fenêtres et l'overage ne comptent que s'il est vide.
fn snapshot_limited(info: &RateLimitInfo) -> bool {
    if !info.status.is_empty() {
        return limited(&info.status);
    }
    info.windows.iter().any(|w| limited(&w.status))
        || info.overage_status.as_deref().is_some_and(limited)
}

/// Fenêtre la plus utile à signaler : celle qui consomme le plus
/// (utilization max), à statut égal la première venue.
fn worst_window(info: &RateLimitInfo) -> Option<&RateLimitWindow> {
    info.windows.iter().max_by(|a, b| {
        a.utilization
            .partial_cmp(&b.utilization)
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

/// Prochain reset epoch s : min des resets_at futurs parmi le top-level
/// et les fenêtres (un reset passé est ignoré — la fenêtre a tourné).
fn next_reset(info: &RateLimitInfo, now: u64) -> Option<u64> {
    info.resets_at
        .into_iter()
        .chain(info.windows.iter().filter_map(|w| w.resets_at))
        .filter(|&t| t > now)
        .min()
}

/// Signature de l'état significatif : classe globale, fenêtre de
/// reset, overage et palier d'utilisation par fenêtre. Deux snapshots
/// à signature égale ne produisent ni event ni sysline.
fn signature(info: &RateLimitInfo) -> String {
    let mut parts = vec![
        if snapshot_limited(info) { "L" } else { "ok" }.to_string(),
        info.resets_at.map(|t| t.to_string()).unwrap_or_default(),
        info.rate_limit_type.clone().unwrap_or_default(),
        info.overage_status.clone().unwrap_or_default(),
        info.is_using_overage
            .map(|b| b.to_string())
            .unwrap_or_default(),
    ];
    let mut wins: Vec<String> = info
        .windows
        .iter()
        .map(|w| {
            format!(
                "{}:{}:{:.2}:{:?}",
                w.name,
                if limited(&w.status) { "L" } else { "ok" },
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

    /// Nouveau snapshot rate limit : stocke l'état complet (session_info
    /// reste frais même entre deux events émis) et ne journalise
    /// l'event `rate_limit` que si la signature significative a changé.
    /// Les transitions ok ↔ limited laissent en outre une sysline.
    pub(super) fn note_rate_limit(&self, info: RateLimitInfo) {
        let prev_limited = {
            let mut cur = self.rate_limit.lock().unwrap();
            let prev = cur.as_ref().map(snapshot_limited).unwrap_or(false);
            *cur = Some(info.clone());
            prev
        };
        let sig = signature(&info);
        {
            let mut last = self.rate_limit_sig.lock().unwrap();
            if last.as_deref() == Some(sig.as_str()) {
                return;
            }
            *last = Some(sig);
        }
        self.emit(EventKind::RateLimit { info: info.clone() });
        let now_limited = snapshot_limited(&info);
        if now_limited == prev_limited {
            return;
        }
        // Transition significative → sysline i18n (pattern #435) : le
        // reset le plus proche explique « pourquoi l'agent ne répond
        // plus » et « quand ça revient ».
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let reset = next_reset(&info, now).map(|t| t.saturating_sub(now));
        let window = worst_window(&info)
            .map(|w| w.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| info.rate_limit_type.clone());
        if now_limited {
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
}
