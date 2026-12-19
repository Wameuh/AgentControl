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
//! session devin via `note_rate_limit_polled` — snapshot toujours
//! stocké (session_info frais) mais event journalisé seulement pour
//! les sessions dont l'agent tourne : un quota de compte n'est pas
//! une activité de session (purge/LRU), et la dedupe par signature
//! de ratelimit.rs absorbe les snapshots identiques. Credentials lus dans
//! `credentials.toml` du CLI devin à chaque poll (re-login pris en
//! compte sans restart) ; la clé ne transite que dans les headers /
//! le corps de la requête — jamais en log ni en event.
//!
//! Billing strategies gérées (planStatus.planInfo.billingStrategy) :
//! pour QUOTA, dailyQuotaRemainingPercent / weeklyQuotaRemainingPercent
//! et *_QuotaResetAtUnix → fenêtres "daily"/"weekly", et
//! overageBalanceMicros → `overage_balance_micros` (solde prépayé).
//! Pour ACU, acuConsumed/acuLimit + planEnd → fenêtre "acu_cycle".
//! Pour CREDITS (anciens plans), used/available *_credits → fenêtres
//! "prompt_credits"/"flex_credits".
//!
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
/// requête : coût quasi nul à cette cadence — un scan de la map de
/// sessions par minute, et une session devin créée pendant le sommeil
/// voit sa première pastille en ≤ 1 min au lieu de ≤ 5.
const IDLE_INTERVAL: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Clé API + endpoint lus dans credentials.toml — jamais loggés.
struct Credentials {
    api_server_url: String,
    api_key: String,
}

/// Racine `~/.local/share/devin` du CLI — XDG_DATA_HOME honoré,
/// même résolution que le CLI devin. Par USER MACHINE, pas par
/// session : toutes les sessions du démon partagent le compte du
/// user qui fait tourner le démon. Réutilisée par la sonde
/// consommation (`session/consumption.rs` → cli/sessions.db).
pub(crate) fn devin_data_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("devin"))
}

/// `~/.local/share/devin/credentials.toml` (XDG_DATA_HOME honoré —
/// même résolution que le CLI devin).
fn credentials_path() -> Option<PathBuf> {
    Some(devin_data_dir()?.join("credentials.toml"))
}

fn load_credentials() -> Option<Credentials> {
    let path = credentials_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let v: toml::Value = text.parse().ok()?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    Some(Credentials {
        // Même repli que les autres lecteurs du fichier : les
        // credentials anciens peuvent ne pas porter api_server_url.
        api_server_url: get("api_server_url")
            .unwrap_or_else(|| "https://server.codeium.com".to_string()),
        api_key: get("windsurf_api_key")?,
    })
}

/// POST Connect/JSON de GetUserStatus — bloquant (ureq), appelé via
/// spawn_blocking. La clé part en header `X-Api-Key` ET dans
/// `metadata.api_key` (les deux canaux sont attendus par le serveur).
fn fetch_user_status(creds: &Credentials) -> Result<Value, String> {
    let base = creds.api_server_url.trim_end_matches('/');
    // La clé transite en header `X-Api-Key` ET dans le corps : HTTPS
    // exigé, userinfo refusé, redirects désactivés — un redirect ne
    // doit jamais rejouer la clé vers un autre hôte.
    let authority = base
        .strip_prefix("https://")
        .ok_or("api_server_url must be https")?
        .split('/')
        .next()
        .unwrap_or("");
    if authority.contains('@') {
        return Err("api_server_url must not carry userinfo".into());
    }
    let url = format!("{base}/exa.seat_management_pb.SeatManagementService/GetUserStatus");
    let body = serde_json::json!({
        "metadata": {
            "api_key": creds.api_key,
            "ide_name": "devin",
            "ide_version": env!("CARGO_PKG_VERSION"),
            "extension_name": "devin",
            "extension_version": env!("CARGO_PKG_VERSION"),
        }
    });
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let resp = agent
        .post(&url)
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
                        s.note_rate_limit_polled(info.clone());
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

/// Entier signé (string int64 proto3-JSON acceptée) — soldes
/// overage négatifs possibles.
fn int(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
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
    let reset = field(ps, reset_key).and_then(epoch);
    let remaining = match field(ps, rem_key).and_then(num) {
        Some(r) => r,
        // proto3-JSON omet les scalaires à valeur par défaut : un
        // pourcentage absent AVEC un reset présent = 0 restant
        // (fenêtre saturée), pas une fenêtre inexistante — sinon la
        // saturation disparaîtrait du payload au lieu d'être rejetée.
        None if reset.is_some() => 0.0,
        None => return None,
    };
    let utilization = ((100.0 - remaining) / 100.0).clamp(0.0, 1.0);
    Some(RateLimitWindow {
        name: name.to_string(),
        status: window_status(utilization, remaining <= 0.0).to_string(),
        utilization,
        resets_at: reset,
    })
}

fn credits_window(
    name: &str,
    ps: &Value,
    used_key: &str,
    avail_key: &str,
) -> Option<RateLimitWindow> {
    // proto3-JSON omet les scalaires à valeur par défaut : dans une
    // stratégie crédits connue, un champ absent = 0 (used=0, avail=0)
    // — la fenêtre n'existe que si l'un des deux est rapporté.
    let used_v = field(ps, used_key);
    let avail_v = field(ps, avail_key);
    if used_v.is_none() && avail_v.is_none() {
        return None;
    }
    let used = used_v.and_then(num).unwrap_or(0.0);
    let avail = avail_v.and_then(num).unwrap_or(0.0);
    // Négatif = illimité chez le provider (-1 documenté) : pas de
    // fenêtre. available == 0 avec du utilisé = épuisé → 100 %.
    if avail < 0.0 || used < 0.0 {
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
        // resets_at non renseigné : les crédits anciens plans sont
        // cycliques mais la sémantique exacte du reset (par planEnd ?
        // glissant ?) n'est pas vérifiée — pas de devinette plutôt
        // qu'un reset faux.
        resets_at: None,
    })
}

fn acu_window(ps: &Value) -> Option<RateLimitWindow> {
    // acu_consumed est un scalaire proto3 non optionnel : la valeur 0
    // est omise en JSON — en début de cycle la réponse porte la limite
    // sans consumed. La limite positive est le discriminant suffisant,
    // un consumed absent vaut 0 (cycle à 0 %), pas « fenêtre absente ».
    let limit = field(ps, "acu_limit")
        .and_then(num)
        .or_else(|| field(ps, "primary_acu_limit").and_then(num))?;
    if limit <= 0.0 {
        return None;
    }
    let consumed = field(ps, "acu_consumed").and_then(num).unwrap_or(0.0);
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
    // planInfo est dupliqué par le serveur : nested sous
    // planStatus ET top-level dans la réponse — lecture avec repli.
    let top_plan = field(resp, "plan_info").or_else(|| field(user, "plan_info"));
    let plan_field = |key: &str| {
        field(ps, "plan_info")
            .and_then(|pi| field(pi, key))
            .or_else(|| top_plan.and_then(|pi| field(pi, key)))
    };
    let strategy = plan_field("billing_strategy")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    // planInfo.hideDailyQuota/hideWeeklyQuota : le provider masque la
    // fenêtre dans son client officiel — on ne l'expose pas non plus
    // (les champs quota peuvent rester présents dans le payload).
    let hidden = |key: &str| plan_field(key).and_then(Value::as_bool) == Some(true);

    let mut windows = Vec::new();
    let push_quota = |windows: &mut Vec<RateLimitWindow>| {
        // Plan « fenêtre hebdo seule » (ex. Max) : hideDailyQuota
        // masque la fenêtre daily et dailyQuotaRemainingPercent
        // porte alors en fait la part de la fenêtre weekly visible —
        // weeklyQuotaRemainingPercent est absent du payload alors que
        // weeklyQuotaResetAtUnix reste présent. Sans ce repli, la
        // règle proto3 « absent + reset = saturé » synthétiserait une
        // weekly rejected à 100 % fantôme. On réinterprète la valeur
        // daily comme weekly, avec le reset weekly.
        if hidden("hide_daily_quota") && field(ps, "weekly_quota_remaining_percent").is_none() {
            if let Some(w) = quota_window(
                "weekly",
                ps,
                "daily_quota_remaining_percent",
                "weekly_quota_reset_at_unix",
            ) {
                windows.push(w);
            }
            return;
        }
        for (name, rem, reset, hide) in [
            (
                "daily",
                "daily_quota_remaining_percent",
                "daily_quota_reset_at_unix",
                "hide_daily_quota",
            ),
            (
                "weekly",
                "weekly_quota_remaining_percent",
                "weekly_quota_reset_at_unix",
                "hide_weekly_quota",
            ),
        ] {
            if hidden(hide) {
                continue;
            }
            if let Some(w) = quota_window(name, ps, rem, reset) {
                windows.push(w);
            }
        }
    };
    let push_credits = |windows: &mut Vec<RateLimitWindow>| {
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
    };

    if strategy.contains("ACU") {
        if let Some(w) = acu_window(ps) {
            windows.push(w);
        }
    } else if strategy.contains("QUOTA") {
        push_quota(&mut windows);
    } else if strategy.contains("CREDIT") {
        push_credits(&mut windows);
    } else {
        // billingStrategy absent/inconnu : inférence sur les champs
        // présents — la hiérarchie la plus spécifique d'abord.
        if let Some(w) = acu_window(ps) {
            windows.push(w);
        } else {
            push_quota(&mut windows);
            if windows.is_empty() {
                push_credits(&mut windows);
            }
        }
    }
    if windows.is_empty() {
        return None;
    }

    // resets_at top-level = celui de la fenêtre BLOQUANTE (même
    // priorité que ratelimit.rs : limited d'abord, puis plus forte
    // utilisation) — jamais le min global : un reset daily proche ne
    // doit pas faire croire que la weekly épuisée revient tôt.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let limited = |w: &RateLimitWindow| matches!(w.status.as_str(), "rejected" | "limited");
    let resets_at = windows
        .iter()
        .filter(|w| w.resets_at.is_some())
        .max_by(|a, b| {
            limited(a).cmp(&limited(b)).then_with(|| {
                a.utilization
                    .partial_cmp(&b.utilization)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        })
        .and_then(|w| w.resets_at)
        .filter(|&t| t > now);

    // Fenêtre saturée MAIS solde overage prépayé positif : les
    // requêtes suivantes sont servies par l'extra usage — le modèle
    // sait déjà qu'un rejected couvert par l'overage n'est pas un
    // blocage franc (snapshot_class dans ratelimit.rs, même règle
    // côté client). Sans cette synthèse la pastille passerait
    // severe « rate_limited » alors que le compte continue à
    // fonctionner sur ses crédits prépayés.
    let overage_balance = field(ps, "overage_balance_micros").and_then(int);
    let blocked = windows
        .iter()
        .any(|w| matches!(w.status.as_str(), "rejected" | "limited"));
    let (is_using_overage, overage_status) = if blocked && overage_balance.is_some_and(|b| b > 0) {
        (Some(true), Some("allowed".to_string()))
    } else {
        (None, None)
    };

    Some(RateLimitInfo {
        status: String::new(),
        rate_limit_type: None,
        resets_at,
        windows,
        is_using_overage,
        overage_status,
        overage_disabled_reason: None,
        overage_balance_micros: overage_balance,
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
        // resets_at = fenêtre la plus contraignante (weekly, 85 %
        // utilisé) — pas le min global des resets.
        assert_eq!(info.resets_at, Some(4_000_086_400));
    }

    /// proto3-JSON omet les scalaires à 0 : pourcentage absent + reset
    /// présent = fenêtre saturée (rejected), pas fenêtre inexistante.
    #[test]
    fn quota_omitted_percent_with_reset_is_saturated() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
                    "dailyQuotaResetAtUnix": "4000000000",
                    "weeklyQuotaRemainingPercent": 50,
                    "weeklyQuotaResetAtUnix": "4000086400"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 2);
        let daily = &info.windows[0];
        assert_eq!(daily.name, "daily");
        assert_eq!(daily.utilization, 1.0);
        assert_eq!(daily.status, "rejected");
        assert_eq!(daily.resets_at, Some(4_000_000_000));
        // La fenêtre bloquante (daily rejected) donne le resets_at.
        assert_eq!(info.resets_at, Some(4_000_000_000));
    }

    /// planInfo.hide*Quota : fenêtres masquées par le provider — les
    /// champs peuvent rester dans le payload, on ne les expose pas.
    #[test]
    fn quota_hidden_windows_are_filtered() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": {
                        "billingStrategy": "BILLING_STRATEGY_QUOTA",
                        "hideDailyQuota": true
                    },
                    "dailyQuotaRemainingPercent": 10,
                    "dailyQuotaResetAtUnix": "4000000000",
                    "weeklyQuotaRemainingPercent": 60,
                    "weeklyQuotaResetAtUnix": "4000086400"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        assert_eq!(info.windows[0].name, "weekly");
        assert_eq!(info.resets_at, Some(4_000_086_400));
    }

    /// Solde overage négatif (montant dû) — i64, pas u64.
    #[test]
    fn negative_overage_balance_is_kept() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
                    "dailyQuotaRemainingPercent": 100,
                    "overageBalanceMicros": "-5000000"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.overage_balance_micros, Some(-5_000_000));
    }

    #[test]
    fn quota_saturation_is_rejected() {
        let resp = json!({
            "user_status": {
                "plan_status": {
                    "plan_info": { "billing_strategy": "BILLING_STRATEGY_QUOTA" },
                    "daily_quota_remaining_percent": 0,
                    "weekly_quota_remaining_percent": 40,
                    "daily_quota_reset_at_unix": 4_000_000_000u64,
                    "weekly_quota_reset_at_unix": 4_000_086_400u64
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows[0].status, "rejected");
        assert_eq!(info.windows[0].utilization, 1.0);
        assert_eq!(info.windows[1].status, "allowed");
        // Fenêtre bloquante = daily rejected → son reset, pas weekly.
        assert_eq!(info.resets_at, Some(4_000_000_000));
    }

    /// available == 0 (explicite ou omis par proto3) avec du utilisé =
    /// crédits épuisés → fenêtre à 100 %, pas fenêtre absente.
    #[test]
    fn credits_exhausted_shows_full_window() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_CREDITS" },
                    "usedPromptCredits": 30,
                    "availablePromptCredits": 0
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        assert_eq!(info.windows[0].name, "prompt_credits");
        assert_eq!(info.windows[0].utilization, 1.0);
        assert_eq!(info.windows[0].status, "rejected");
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

    /// Plan Max (`hideDailyQuota`, pas de daily côté UX) : le champ
    /// dailyQuotaRemainingPercent porte la part de la fenêtre weekly
    /// visible et weeklyQuotaRemainingPercent est ABSENT — avec
    /// weeklyQuotaResetAtUnix présent. La valeur daily doit être
    /// réinterprétée comme weekly, pas synthétiser une weekly
    /// saturée fantôme via la règle proto3 « absent + reset ».
    #[test]
    fn quota_hidden_daily_reinterprets_value_as_weekly() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": {
                        "billingStrategy": "BILLING_STRATEGY_QUOTA",
                        "hideDailyQuota": true
                    },
                    "dailyQuotaRemainingPercent": 37,
                    "dailyQuotaResetAtUnix": "4000000000",
                    "weeklyQuotaResetAtUnix": "4000086400"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        let w = &info.windows[0];
        assert_eq!(w.name, "weekly");
        assert!((w.utilization - 0.63).abs() < 1e-9);
        assert_eq!(w.status, "allowed"); // 63 % utilisé < seuil warn 80 %
        assert_eq!(w.resets_at, Some(4_000_086_400));
        assert_eq!(info.resets_at, Some(4_000_086_400));
    }

    /// Même shape Max avec la valeur reportée à 0 : weekly réellement
    /// saturée → rejected, pas de fantôme.
    #[test]
    fn quota_hidden_daily_zero_remaining_is_rejected() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": {
                        "billingStrategy": "BILLING_STRATEGY_QUOTA",
                        "hideDailyQuota": true
                    },
                    "dailyQuotaResetAtUnix": "4000000000",
                    "weeklyQuotaResetAtUnix": "4000086400"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        assert_eq!(info.windows[0].name, "weekly");
        assert_eq!(info.windows[0].utilization, 1.0);
        assert_eq!(info.windows[0].status, "rejected");
    }

    /// Quota épuisé + solde overage prépayé positif : le modèle
    /// dégrade le rejected en Warn via is_using_overage/overage_status
    /// — le compte continue sur l'extra usage, pas de blocage franc.
    #[test]
    fn quota_saturated_with_overage_balance_is_covered() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
                    "dailyQuotaRemainingPercent": 0,
                    "weeklyQuotaRemainingPercent": 40,
                    "dailyQuotaResetAtUnix": "4000000000",
                    "weeklyQuotaResetAtUnix": "4000086400",
                    "overageBalanceMicros": "5000000"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows[0].status, "rejected");
        assert_eq!(info.is_using_overage, Some(true));
        assert_eq!(info.overage_status.as_deref(), Some("allowed"));
        assert_eq!(info.overage_balance_micros, Some(5_000_000));
    }

    /// Saturation SANS solde overage (absent, nul ou négatif) : le
    /// rejet reste franc — pas de couverture synthétisée.
    #[test]
    fn quota_saturated_without_overage_stays_hard() {
        for balance in [json!("0"), json!("-1000"), serde_json::Value::Null] {
            let mut ps = json!({
                "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
                "dailyQuotaRemainingPercent": 0,
                "dailyQuotaResetAtUnix": "4000000000"
            });
            if !balance.is_null() {
                ps["overageBalanceMicros"] = balance.clone();
            }
            let resp = json!({ "userStatus": { "planStatus": ps } });
            let info = status_to_rate_limit(&resp).unwrap();
            assert_eq!(info.windows[0].status, "rejected");
            assert_eq!(info.is_using_overage, None, "balance {balance}");
            assert_eq!(info.overage_status, None);
        }
    }

    /// Solde positif mais quota NON saturé : pas « using overage » —
    /// l'extra usage ne sert qu'une fois le quota inclus épuisé.
    #[test]
    fn overage_balance_without_saturation_is_not_using() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
                    "dailyQuotaRemainingPercent": 50,
                    "dailyQuotaResetAtUnix": "4000000000",
                    "overageBalanceMicros": "5000000"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.is_using_overage, None);
        assert_eq!(info.overage_status, None);
        assert_eq!(info.overage_balance_micros, Some(5_000_000));
    }

    /// proto3 omet les scalaires à 0 : début de cycle ACU, la réponse
    /// porte acuLimit SANS acuConsumed — la fenêtre doit exister à 0 %.
    #[test]
    fn acu_plan_omitted_consumed_is_zero_percent() {
        let resp = json!({
            "userStatus": {
                "planStatus": {
                    "planInfo": { "billingStrategy": "BILLING_STRATEGY_ACU" },
                    "acuLimit": "500",
                    "planEnd": "2099-01-10T00:00:00Z"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        let w = &info.windows[0];
        assert_eq!(w.name, "acu_cycle");
        assert_eq!(w.utilization, 0.0);
        assert_eq!(w.status, "allowed");
    }

    /// billingStrategy/hide*Quota lus aussi dans le planInfo
    /// top-level de la réponse quand le nested planStatus.planInfo
    /// est absent.
    #[test]
    fn plan_info_top_level_is_a_fallback() {
        let resp = json!({
            "planInfo": { "billingStrategy": "BILLING_STRATEGY_QUOTA" },
            "userStatus": {
                "planStatus": {
                    "dailyQuotaRemainingPercent": 50,
                    "dailyQuotaResetAtUnix": "4000000000"
                }
            }
        });
        let info = status_to_rate_limit(&resp).unwrap();
        assert_eq!(info.windows.len(), 1);
        assert_eq!(info.windows[0].name, "daily");
    }
}
