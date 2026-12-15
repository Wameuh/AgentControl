//! Quota/budget du COMPTE devin pour les sessions `agent == "devin"`.
//!
//! Contrairement à claude (qui émet `rate_limit_event` dans son flux
//! ACP), `devin acp` ne rapporte rien du quota dans le protocole : la
//! donnée vit hors-bande, dans l'API interne Connect
//! `SeatManagementService/GetUserStatus` — la même que Devin Desktop
//! interroge (endpoint non documenté, schéma proto3-JSON : les clés
//! observées sont camelCase, la lecture accepte aussi snake_case).
//!
//! Un SEUL compte devin pour toutes les sessions → un poller global
//! mutualisé : une requête par intervalle, résultat distribué à chaque
//! session devin via `note_rate_limit` (la dedupe par signature de
//! ratelimit.rs absorbe les snapshots identiques — pas d'event
//! `rate_limit` spam, session_info reste frais). Credentials lus dans
//! `credentials.toml` du CLI devin à chaque poll (re-login pris en
//! compte sans restart) ; la clé ne transite que dans les headers /
//! le corps de la requête — jamais en log ni en event.
//!
//! Billing strategies gérées (planStatus.planInfo.billingStrategy) :
//!   - QUOTA  : dailyQuotaRemainingPercent / weeklyQuotaRemainingPercent
//!     + *_QuotaResetAtUnix → fenêtres "daily"/"weekly" ;
//!     overageBalanceMicros → `overage_balance_micros` (solde prépayé).
//!   - ACU    : acuConsumed/acuLimit + planEnd → fenêtre "acu_cycle".
//!   - CREDITS (anciens plans) : used/available *_credits → fenêtres
//!     "prompt_credits"/"flex_credits".
//! Parsing défensif : champ absent = fenêtre ignorée, réponse sans
//! champ connu = pas de pastille, erreur endpoint = snapshot conservé.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use proto::{RateLimitInfo, RateLimitWindow};
use serde_json::Value;
use tracing::{debug, warn};

use crate::server::Daemon;
use crate::session::Session;

/// Cadence de poll tant qu'au moins une session devin existe — le
/// quota bouge à l'échelle de la minute, 2 min suffit pour voir le mur
/// arriver avant l'erreur sans marteler l'API interne.
const ACTIVE_INTERVAL: Duration = Duration::from_secs(120);
/// Sans session devin on dort plus longtemps et on n'émet même pas la
/// requête : coût zéro en idle (le scan de la map de sessions reste
/// trivial à cette cadence).
const IDLE_INTERVAL: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Clé API + endpoint lus dans credentials.toml — jamais loggés.
struct Credentials {
    api_server_url: String,
    api_key: String,
}

/// `~/.local/share/devin/credentials.toml` (XDG_DATA_HOME honoré —
/// même résolution que le CLI devin). Par USER MACHINE, pas par
/// session : toutes les sessions du démon partagent le compte du user
/// qui fait tourner le démon.
fn credentials_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("devin").join("credentials.toml"))
}

fn load_credentials() -> Option<Credentials> {
    let path = credentials_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let v: toml::Value = text.parse().ok()?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    Some(Credentials {
        api_server_url: get("api_server_url")?,
        api_key: get("windsurf_api_key")?,
    })
}

/// POST Connect/JSON de GetUserStatus — bloquant (ureq), appelé via
/// spawn_blocking. La clé part en header `X-Api-Key` ET dans
/// `metadata.api_key` (les deux canaux sont attendus par le serveur).
fn fetch_user_status(creds: &Credentials) -> Result<Value, String> {
    let url = format!(
        "{}/exa.seat_management_pb.SeatManagementService/GetUserStatus",
        creds.api_server_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "metadata": {
            "api_key": creds.api_key,
            "ide_name": "devin",
            "ide_version": env!("CARGO_PKG_VERSION"),
            "extension_name": "devin",
            "extension_version": env!("CARGO_PKG_VERSION"),
        }
    });
    let resp = ureq::post(&url)
        .timeout(HTTP_TIMEOUT)
        .set("Content-Type", "application/json")
        .set("Connect-Protocol-Version", "1")
        .set("X-Api-Key", &creds.api_key)
        .send_string(&body.to_string())
        .map_err(|e| format!("{url}: {e}"))?;
    let text = resp
        .into_string()
        .map_err(|e| format!("{url}: body read: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{url}: json: {e}"))
}

enum Poll {
    /// Snapshot à distribuer aux sessions devin.
    Updated(RateLimitInfo),
    /// Pas de credentials lisibles ou réponse sans champ quota connu —
    /// on ne touche pas aux snapshots existants.
    Unavailable,
    /// Endpoint en erreur — warn une fois par message distinct.
    Failed(String),
}

async fn poll_once() -> Poll {
    let Some(creds) = load_credentials() else {
        return Poll::Unavailable;
    };
    let res = tokio::task::spawn_blocking(move || fetch_user_status(&creds))
        .await
        .map_err(|e| format!("join: {e}"));
    match res {
        Ok(Ok(v)) => match status_to_rate_limit(&v) {
            Some(info) => Poll::Updated(info),
            None => Poll::Unavailable,
        },
        Ok(Err(e)) => Poll::Failed(e),
        Err(e) => Poll::Failed(e),
    }
}

/// Sessions chargées dont le profil est « devin » — `meta.agent` est
/// l'id de profil, pas le binaire : un profil custom wrappant devin
/// n'est pas couvert (documenté, le cas nominal est le builtin).
async fn devin_sessions(d: &Daemon) -> Vec<Arc<Session>> {
    d.sessions
        .read()
        .await
        .values()
        .filter(|s| s.meta_snapshot().agent == "devin")
        .cloned()
        .collect()
}

/// Boucle de fond unique : scan → poll mutualisé → distribution.
/// Déduplique les erreurs (warn seulement quand le message change)
/// pour ne pas spammer le log si l'endpoint est down.
pub fn spawn(d: Arc<Daemon>) {
    tokio::spawn(async move {
        let mut last_err: Option<String> = None;
        loop {
            let devins = devin_sessions(&d).await;
            if devins.is_empty() {
                tokio::time::sleep(IDLE_INTERVAL).await;
                continue;
            }
            match poll_once().await {
                Poll::Updated(info) => {
                    last_err = None;
                    for s in &devins {
                        s.note_rate_limit(info.clone());
                    }
                }
                Poll::Unavailable => {}
                Poll::Failed(msg) => {
                    if last_err.as_deref() != Some(msg.as_str()) {
                        warn!("[devin-quota] GetUserStatus failed: {msg}");
                        last_err = Some(msg);
                    } else {
                        debug!("[devin-quota] GetUserStatus still failing");
                    }
                }
            }
            tokio::time::sleep(ACTIVE_INTERVAL).await;
        }
    });
}

// ---------------------------------------------------------------------------
// Mapping GetUserStatusResponse → RateLimitInfo
// ---------------------------------------------------------------------------

/// Accès champ tolérant : proto3-JSON émet camelCase, certaines
/// implémentations snake_case — la comparaison normalise `_` et casse.
fn field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    let obj = v.as_object()?;
    let norm = |s: &str| {
        s.chars()
            .filter(|c| *c != '_')
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let want = norm(name);
    obj.iter().find(|(k, _)| norm(k) == want).map(|(_, v)| v)
}

/// Nombre JSON : number ou string int64/float (proto3-JSON encode les
/// int64 en string).
fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

fn uint(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
}

/// Epoch secondes : int unix direct ou string.
fn epoch(v: &Value) -> Option<u64> {
    uint(v)
}

/// Timestamp RFC3339 (planStart/planEnd sont des strings ISO) → epoch s.
fn rfc3339(v: &Value) -> Option<u64> {
    let s = v.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp().max(0) as u64)
}

/// Statut de fenêtre synthétisé : rejected à saturation, warn au-delà
/// du seuil d'affichage client (80 %), allowed sinon.
fn window_status(utilization: f64, exhausted: bool) -> &'static str {
    if exhausted || utilization >= 1.0 {
        "rejected"
    } else if utilization >= 0.8 {
        "allowed_warning"
    } else {
        "allowed"
    }
}

fn quota_window(name: &str, ps: &Value, rem_key: &str, reset_key: &str) -> Option<RateLimitWindow> {
    let remaining = field(ps, rem_key).and_then(num)?;
    let utilization = ((100.0 - remaining) / 100.0).clamp(0.0, 1.0);
    Some(RateLimitWindow {
        name: name.to_string(),
        status: window_status(utilization, remaining <= 0.0).to_string(),
        utilization,
        resets_at: field(ps, reset_key).and_then(epoch),
    })
}

fn credits_window(
    name: &str,
    ps: &Value,
    used_key: &str,
    avail_key: &str,
) -> Option<RateLimitWindow> {
    let used = field(ps, used_key).and_then(num)?;
    let avail = field(ps, avail_key).and_then(num)?;
    // -1 = illimité chez le provider : pas de fenêtre à afficher.
    if avail <= 0.0 || used < 0.0 {
        return None;
    }
    let total = used + avail;
    if total <= 0.0 {
        return None;
    }
    let utilization = (used / total).clamp(0.0, 1.0);
    Some(RateLimitWindow {
        name: name.to_string(),
        status: window_status(utilization, utilization >= 1.0).to_string(),
        utilization,
        resets_at: None,
    })
}

fn acu_window(ps: &Value) -> Option<RateLimitWindow> {
    let consumed = field(ps, "acu_consumed").and_then(num)?;
    // acu_limit prioritaire, primary_acu_limit en repli.
    let limit = field(ps, "acu_limit")
        .and_then(num)
        .or_else(|| field(ps, "primary_acu_limit").and_then(num))?;
    if limit <= 0.0 {
        return None;
    }
    let utilization = (consumed / limit).clamp(0.0, 1.0);
    Some(RateLimitWindow {
        name: "acu_cycle".to_string(),
        status: window_status(utilization, consumed >= limit).to_string(),
        utilization,
        resets_at: field(ps, "plan_end").and_then(rfc3339),
    })
}

/// `userStatus.planStatus` → RateLimitInfo. `None` = aucun champ
/// quota exploitable (plan inconnu, réponse dégradée) → pas de
/// pastille plutôt qu'une jauge fausse.
fn status_to_rate_limit(resp: &Value) -> Option<RateLimitInfo> {
    let user = field(resp, "user_status")?;
    let ps = field(user, "plan_status")?;
    let strategy = field(ps, "plan_info")
        .and_then(|pi| field(pi, "billing_strategy"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();

    let mut windows = Vec::new();
    if strategy.contains("ACU") {
        if let Some(w) = acu_window(ps) {
            windows.push(w);
        }
    } else if strategy.contains("QUOTA") {
        for (name, rem, reset) in [
            (
                "daily",
                "daily_quota_remaining_percent",
                "daily_quota_reset_at_unix",
            ),
            (
                "weekly",
                "weekly_quota_remaining_percent",
                "weekly_quota_reset_at_unix",
            ),
        ] {
            if let Some(w) = quota_window(name, ps, rem, reset) {
                windows.push(w);
            }
        }
    } else if strategy.contains("CREDIT") {
        for (name, used, avail) in [
            (
                "prompt_credits",
                "used_prompt_credits",
                "available_prompt_credits",
            ),
            (
                "flex_credits",
                "used_flex_credits",
                "available_flex_credits",
            ),
        ] {
            if let Some(w) = credits_window(name, ps, used, avail) {
                windows.push(w);
            }
        }
    } else {
        // billingStrategy absent/inconnu : inférence sur les champs
        // présents — la hiérarchie la plus spécifique d'abord.
        if let Some(w) = acu_window(ps) {
            windows.push(w);
        } else {
            for (name, rem, reset) in [
                (
                    "daily",
                    "daily_quota_remaining_percent",
                    "daily_quota_reset_at_unix",
                ),
                (
                    "weekly",
                    "weekly_quota_remaining_percent",
                    "weekly_quota_reset_at_unix",
                ),
            ] {
                if let Some(w) = quota_window(name, ps, rem, reset) {
                    windows.push(w);
                }
            }
            if windows.is_empty() {
                for (name, used, avail) in [
                    (
                        "prompt_credits",
                        "used_prompt_credits",
                        "available_prompt_credits",
                    ),
                    (
                        "flex_credits",
                        "used_flex_credits",
                        "available_flex_credits",
                    ),
                ] {
                    if let Some(w) = credits_window(name, ps, used, avail) {
                        windows.push(w);
                    }
                }
            }
        }
    }
    if windows.is_empty() {
        return None;
    }

    // Prochain reset affiché en infobulle : le plus proche dans le
    // futur parmi les fenêtres (jamais un min global passé).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let resets_at = windows
        .iter()
        .filter_map(|w| w.resets_at)
        .filter(|&t| t > now)
        .min();

    Some(RateLimitInfo {
        status: String::new(),
        rate_limit_type: None,
        resets_at,
        windows,
        is_using_overage: None,
        overage_status: None,
        overage_disabled_reason: None,
        overage_balance_micros: field(ps, "overage_balance_micros").and_then(uint),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Réponse QUOTA réelle (compte Pro) — valeurs du 2026-12-15.
    #[test]
    fn quota_plan_maps_daily_weekly_overage() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA", "planName": "Pro" },
                    "planStart": "2026-12-10T07:28:14Z",
                    "planEnd": "2099-01-10T00:00:00Z",
                    "availablePromptCredits": -1,
                    "dailyQuotaRemainingPercent": 100,
                    "weeklyQuotaRemainingPercent": 15,
                    "overageBalanceMicros": "272122972",
                    "dailyQuotaResetAtUnix": "4000000000",
                    "weeklyQuotaResetAtUnix": "4000086400"
                }
            }
        });
        let info = status_to_rate_limit(&resp).expect("quota snapshot");
        assert_eq!(info.windows.len(), 2);
        let daily = &info.windows[0];
        assert_eq!(daily.name, "daily");
        assert_eq!(daily.utilization, 0.0);
        assert_eq!(daily.status, "allowed");
        assert_eq!(daily.resets_at, Some(4_000_000_000));
        let weekly = &info.windows[1];
        assert!((weekly.utilization - 0.85).abs() < 1e-9);
        assert_eq!(weekly.status, "allowed_warning"); // 15 % restant ≥ 80 % utilisé
        assert_eq!(info.overage_balance_micros, Some(272_122_972));
        // resets_at = plus proche reset futur (daily < weekly).
        assert_eq!(info.resets_at, Some(4_000_000_000));
    }

    #[test]
    fn quota_saturation_is_rejected() {
        let resp = json!({
            "user_status": {
                "plan_status": {
                    "plan_info": { "billing_strategy": "BILLING_STRATEGY_QUOTA" },
                    "daily_quota_remaining_percent": 0,
                    "weekly_quota_remaining_percent": 40,
                    "daily_quota_reset_at_unix": 1_800_000_000u64,
                    "weekly_quota_reset_at_unix": 1_800_100_000u64
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows[0].status, "rejected");
        assert_eq!(info.windows[0].utilization, 1.0);
        assert_eq!(info.windows[1].status, "allowed");
    }

    #[test]
    fn acu_plan_maps_cycle_window() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_ACU" },
                    "acuConsumed": "350",
                    "acuLimit": "500",
                    "primaryAcuLimit": "500",
                    "planEnd": "2099-01-10T00:00:00Z"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        let w = &info.windows[0];
        assert_eq!(w.name, "acu_cycle");
        assert!((w.utilization - 0.7).abs() < 1e-9);
        assert_eq!(w.status, "allowed");
        // planEnd RFC3339 → epoch.
        assert_eq!(w.resets_at, Some(4_071_686_400));
        assert_eq!(info.resets_at, Some(4_071_686_400));
    }

    #[test]
    fn credits_plan_maps_used_over_total() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_CREDITS" },
                    "usedPromptCredits": 30,
                    "availablePromptCredits": 70,
                    "usedFlexCredits": 0,
                    "availableFlexCredits": -1
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        // flex illimité (-1) ignoré, prompt = 30 %.
        assert_eq!(info.windows.len(), 1);
        assert_eq!(info.windows[0].name, "prompt_credits");
        assert!((info.windows[0].utilization - 0.3).abs() < 1e-9);
    }

    #[test]
    fn unknown_or_empty_plan_yields_none() {
        assert!(status_to_rate_limit(&json!({})).is_none());
        assert!(status_to_rate_limit(&json!({"userStatus": {}})).is_none());
        // planStatus présent mais aucun champ quota connu.
        assert!(status_to_rate_limit(&json!({
            "userStatus": { "planStatus": { "planInfo": { "billingStrategy": "BILLING_STRATEGY_WHATEVER" } } }
        }))
        .is_none());
    }

    #[test]
    fn missing_fields_skip_windows_not_fail() {
        // Quota strategy mais seule la fenêtre weekly rapportée.
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
                    "weeklyQuotaRemainingPercent": 50
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        assert_eq!(info.windows[0].name, "weekly");
        assert_eq!(info.windows[0].resets_at, None);
        assert_eq!(info.resets_at, None);
    }
}
