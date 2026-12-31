//! Envoi de prompts : file FIFO (user/peer), runner séquentiel, steer,
//! réponses aux permissions/questions de l'agent, snapshot de la file.

use super::agent::WriteHook;
use super::compact::is_compact_cmd;
use super::*;
use anyhow::{bail, Context, Result};
use proto::EventKind;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::acp;

/// Issue d'un tour `session/prompt` pour le runner.
pub(super) enum TurnOutcome {
    /// Réponse OK (ou stopReason `cancelled` — annulation volontaire,
    /// jamais une erreur).
    Ok,
    /// RPC ou stopReason en échec : kind = classification, msg brut,
    /// produced = le tour a émis au moins une sortie agent avant de
    /// mourir (#516 — une reprise productive morte solde la série).
    Failed {
        kind: &'static str,
        msg: String,
        produced: bool,
    },
    /// Génération périmée pendant le tour (clear/kill) : ni erreur ni
    /// action — le nouveau cycle décide.
    Cancelled,
}

/// Classification d'une erreur `session/prompt` — pilote le retry :
/// `rate_limit` = throttle transitoire, backoff automatique borné ;
/// `quota` = forfait/compte épuisé (quota mensuel, crédits) — état
/// bloqué SANS retry automatique, la réparation est humaine (plan,
/// profil agent) ; `model`/`auth` = jamais de retry sans action
/// explicite ; `other` = idem SAUF la famille transitoire
/// (`transient_failure` — « ended its turn without output », coupure
/// provider/transport) qui a sa reprise bornée dans hold_error.
/// Ordre des tests : auth > quota > rate_limit > model — un « 403 »
/// est auth même avec « quota » dans le texte, et les marqueurs de
/// forfait (« usage limit », « upgrade your plan », « insufficient
/// quota »…) priment sur le « rate limit »/« quota » générique :
/// un quota de plan ne se lève pas à la minute.
pub(super) fn classify_error(msg: &str) -> &'static str {
    let m = msg.to_lowercase();
    // Codes HTTP en mot entier : « 429 » nu matcherait « 1704290000 »
    // (timestamp/id/port) — le split sur non-alphanumérique impose une
    // frontière de token.
    let has_code = |code: &str| {
        m.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == code)
    };
    if m.contains("unauthorized")
        || has_code("401")
        || has_code("403")
        || m.contains("authentication")
        || m.contains("authenticate")
        || m.contains("oauth")
        || m.contains("credentials")
        || m.contains("login")
        || m.contains("api key")
    {
        return "auth";
    }
    // Limite de FORFAIT (Cursor : « You've hit your usage limit …
    // monthly cycle ends », « Upgrade your plan to continue » ;
    // OpenAI : « insufficient_quota ») — distincte du throttle
    // passager : aucun retry auto, l'utilisateur change de plan ou
    // de profil agent. Volontairement restrictif : le « quota »
    // générique et les fenêtres de modèle gratuit Devin (« free
    // model rate limit … reset in … ») restent `rate_limit`.
    // Garde-fou fenêtre glissante : un message qui porte AUSSI une
    // échéance de reset exploitable (« usage limit … try again in
    // 3 hours », Codex) est un throttle à horizon — `rate_limit`,
    // pas un forfait mort. Seule l'absence d'échéance fait basculer
    // en `quota`.
    let has_reset = parse_reset_at(msg, std::time::SystemTime::now()).is_some();
    if !has_reset
        && (m.contains("usage limit")
            || m.contains("usage_limit")
            || m.contains("upgrade your plan")
            || m.contains("monthly cycle")
            || m.contains("billing cycle")
            || m.contains("insufficient_quota")
            || m.contains("insufficient quota")
            || m.contains("out of credits")
            || m.contains("insufficient credits")
            || m.contains("credit balance")
            || m.contains("credits exhausted")
            || m.contains("spend limit")
            || m.contains("spend_limit"))
    {
        return "quota";
    }
    if m.contains("rate limit")
        || m.contains("ratelimit")
        || m.contains("rate_limit")
        || has_code("429")
        || has_code("529")
        // acp-claude : api_error_type=overloaded_error / HTTP 529 —
        // surcharge transitoire du provider, le retry borné a un sens.
        || m.contains("overloaded")
        || m.contains("quota")
        || m.contains("too many requests")
        || m.contains("resource exhausted")
        // « usage limit »/« spend limit » AVEC échéance parsable :
        // fenêtre glissante (Codex « try again in 3 hours ») — le
        // quota de forfait a été écarté plus haut, c'est un retry.
        || (has_reset
            && (m.contains("usage limit")
                || m.contains("usage_limit")
                || m.contains("spend limit")
                || m.contains("spend_limit")))
    {
        return "rate_limit";
    }
    if (m.contains("invalid params") && m.contains("model"))
        || m.contains("model not found")
        || m.contains("unknown model")
        || m.contains("model unavailable")
        || (m.contains("does not exist") && m.contains("model"))
        // codex-acp : « The 'gpt-5.5' model is not supported when using
        // Codex with a ChatGPT account » — un refus de modèle côté
        // provider, la réparation attendue est un set_model.
        || (m.contains("not supported") && m.contains("model"))
    {
        return "model";
    }
    // Backend agent mort : l'adaptateur (ou un autre proxy) répond
    // « process not running » / « process exited » / « agent exited »
    // sur un process zombie — JAMAIS un « other » terminal (#518) :
    // kind dédié `dead`, réparé par le respawn watchdog (agent_dead
    // → is_alive faux → kill+session/load, file conservée). « killed »
    // est volontairement exclu : c'est le cancel→kill du watchdog
    // (#501), déjà couvert par respawn_req.
    if m.contains("process not running")
        || m.contains("process exited")
        || m.contains("agent exited")
        || m.contains("agent process exited")
    {
        return "dead";
    }
    "other"
}

/// Livraison effective d'un steer : la requête `session/prompt`
/// concurrent a été écrite sur le stdin de l'agent — la bulle
/// (`user_message` steer / `peer_message`) est journalisée et
/// l'entrée `steer_pending` (« injection en cours ») soldée EN PLEIN
/// TOUR, sans attendre le verdict du RPC qui ne revient qu'en fin de
/// tour pour un steer accepté (#498). `delivered` est armé à
/// l'émission : les resolvers s'en servent pour ne pas reproduire la
/// bulle et pour requeuer en « déjà journalisé » — un refus laisse
/// la bulle + la sysline `steer_refused`/`steer_requeued`, jamais de
/// doublon au drain.
pub(super) struct SteerDelivery {
    /// Bulle à émettre à la remise — `None` si déjà journalisée
    /// (pair requeué, prompt de service, src UserJournaled).
    pub event: Option<EventKind>,
    /// Texte de l'entrée `steer_pending` à solder (brut, non wrappé).
    pub flight_text: String,
    /// Armé quand la bulle est émise.
    pub delivered: Arc<AtomicBool>,
    /// Accusé d'écriture transmis à la writer task : résolu APRÈS le
    /// callback (ou droppé si la ligne ne part jamais). L'appelant
    /// garde le receiver et DOIT l'attendre avant de lire `delivered`
    /// — sinon le verdict RPC peut tomber pendant que le callback
    /// n'a pas encore armé le flag (#498 review).
    pub settled_tx: oneshot::Sender<()>,
}

/// Backoff du retry `rate_limit` : 60 s au premier échec, doublé à
/// chaque échec consécutif du même kind, plafonné à `cap` secondes.
pub(super) fn backoff_for_capped(count: u32, cap: u64) -> std::time::Duration {
    // Borne du shift : 60 s × 2^10 ≈ 17 h — au-delà c'est `min(cap)`
    // qui décide, un cap supérieur serait inatteignable.
    let secs = 60u64.saturating_mul(1u64 << count.saturating_sub(1).min(10));
    std::time::Duration::from_secs(secs.min(cap))
}

/// Backoff standard `rate_limit` : plafond 1 h.
pub(super) fn backoff_for(count: u32) -> std::time::Duration {
    backoff_for_capped(count, 3600)
}

/// Plafond du backoff « fenêtre de quota » (modèle gratuit / limite
/// de plan sans échéance parsable) : 8 h — les fenêtres constatées
/// vont de la minute à ~7 h, une boucle horaire gaspillerait des
/// tentatives et maintiendrait le mode sériel orchestrateur en
/// vie artificiellement.
pub(super) const QUOTA_WINDOW_BACKOFF_CAP: u64 = 8 * 3600;

/// Reprises max d'un `other` transitoire (provider/transport sans
/// diagnostic — « ended its turn without output », coupure…) : au-delà
/// la retenue devient définitive, les échecs qui se répètent ne sont
/// pas du bruit. Chaque reprise rejoue le prompt fautif conservé.
pub(super) const TRANSIENT_MAX_RETRIES: u32 = 3;

/// `other` transitoire : la famille « ended its turn without output »
/// et les erreurs provider/transport sans diagnostic exploitable — le
/// tour est mort sans rien produire pour une cause qui ne se répare
/// ni par set_model ni par un changement de plan (contrairement aux
/// kinds auth/model/quota). Le coût d'une reprise est faible (le
/// transcript est préservé), celui d'un worker orchestrateur mort
/// toute une nuit est énorme — quelques tentatives espacées avant le
/// hold définitif, puis l'escalade orchestrateur prend le relais.
pub(super) fn transient_failure(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "ended its turn",
        "producing any output",
        "connection reset",
        "broken pipe",
        "unexpected eof",
        "timed out",
        "timeout",
        "try again",
        "temporarily unavailable",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "internal error",
        "internal_error",
    ]
    .iter()
    .any(|p| m.contains(p))
}

/// Vrai si le message décrit une fenêtre de quota à horizon long
/// (modèle gratuit Devin, limite de plan) plutôt qu'un throttle
/// passager à la minute — utilisé pour allonger le backoff quand
/// aucune échéance de reset n'a pu être parsée.
pub(super) fn quota_window(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("free model")
        || m.contains("model rate limit")
        || (m.contains("rate limit")
            && (m.contains("reset") || m.contains("upgrade") || m.contains("quota")))
}

/// Secondes epoch UTC d'un SystemTime (0 si avant l'epoch — jamais en
/// pratique, le temps système est post-1970).
pub(super) fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Jitter du retry calé sur une échéance annoncée : 5-15 s, dérivé de
/// façon déterministe du message et du count (pas de RNG — testable,
/// stable d'un spawn à l'autre pour une même annonce).
pub(super) fn reset_jitter(msg: &str, count: u32) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in msg.bytes().chain(count.to_le_bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    5 + h % 11
}

/// `<n>[.<d>] <unité?>` en tête de `s` — retourne (secondes, reste
/// après l'unité). Unité absente → `default_secs` (None = unité
/// exigée). Mots reconnus : second/sec, minute/min, hour/hr, day —
/// anglais uniquement, le provider n'annonce pas dans une autre
/// langue.
fn parse_duration_secs(s: &str, default_secs: Option<u64>) -> Option<(u64, &str)> {
    let s = s.trim_start_matches(|c: char| !c.is_ascii_digit());
    let int_len = s.bytes().take_while(u8::is_ascii_digit).count();
    if int_len == 0 {
        return None;
    }
    let (int_part, rest) = s.split_at(int_len);
    let mut secs: f64 = int_part.parse().ok()?;
    let rest = rest.trim_start();
    if let Some(frac) = rest.strip_prefix('.') {
        let flen = frac.bytes().take_while(u8::is_ascii_digit).count();
        if flen > 0 {
            secs += format!("0.{}", &frac[..flen]).parse::<f64>().ok()?;
        }
    }
    // Mot d'unité = premier run alphabétique après le nombre
    // (le reste avant lui — espaces, tirets — est sauté).
    let skip = rest
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let word = &rest[skip..];
    let unit_len = word.bytes().take_while(u8::is_ascii_alphabetic).count();
    let unit = &word[..unit_len];
    let mult = match unit {
        "" => default_secs?,
        u if u.starts_with("sec") => 1,
        u if u.starts_with("min") => 60,
        u if u.starts_with("h") || u.starts_with("hr") => 3600,
        u if u.starts_with("day") => 86400,
        _ => return None,
    };
    let tail = &rest[skip + unit_len..];
    Some(((secs * mult as f64).round() as u64, tail))
}

/// Durée composée « 4 hours 20 minutes » : somme des groupes
/// `<n> <unité>` consécutifs (séparateurs espace/virgule/"and"
/// tolérés). Unité exigée sur chaque groupe — « retry after 120 »
/// reste au parsing unitaire du caller. None = aucun groupe.
fn parse_duration_chain(s: &str) -> Option<u64> {
    let mut rest = s;
    let mut total = 0u64;
    let mut groups = 0u32;
    loop {
        // Séparateurs entre groupes : espaces, virgule, « and ».
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if let Some(r) = rest.strip_prefix("and ") {
            rest = r;
            continue;
        }
        let Some((secs, tail)) = parse_duration_secs(rest, None) else {
            break;
        };
        total = total.saturating_add(secs);
        groups += 1;
        rest = tail;
    }
    (groups > 0).then_some(total)
}

fn unix_to_system(unix: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix.max(0) as u64)
}

/// Horizon max d'une échéance de reset annoncée : 24 h — les
/// fenêtres de quota constatées (modèles gratuits) vont de la
/// minute à ~7 h ; au-delà on considère l'annonce inexploitable et
/// le backoff reprend la main.
pub(super) const RESET_MAX_AHEAD: i64 = 24 * 3600;

/// Horizon max d'une échéance STRUCTURÉE (`rate_limit_update` /
/// `resetsAt` epoch) : les fenêtres glissantes vont jusqu'à ~7 j
/// (claude `seven_day`). La donnée est machine-exacte — contrairement
/// à un texte ambigu — on programme la reprise même lointaine, bornée
/// à 8 j pour écarter une valeur aberrante.
pub(super) const RESET_STRUCTURED_MAX_AHEAD: i64 = 8 * 24 * 3600;

fn sane_reset_target(target: i64, now_unix: i64) -> Option<i64> {
    ((-300..=RESET_MAX_AHEAD).contains(&(target - now_unix))).then_some(target)
}

fn clock_utc_target(hh: u32, mm: u32, now: std::time::SystemTime) -> Option<std::time::SystemTime> {
    use chrono::Datelike;
    let now_unix = unix_secs(now);
    let dt = chrono::DateTime::<chrono::Utc>::from(now);
    let day = chrono::NaiveDate::from_ymd_opt(dt.year(), dt.month(), dt.day())?;
    for offset in [0i64, 1] {
        let target_unix = day
            .checked_add_signed(chrono::Duration::days(offset))
            .and_then(|d| d.and_hms_opt(hh, mm, 0))
            .map(|n| n.and_utc().timestamp());
        if let Some(t) = target_unix {
            if let Some(t) = sane_reset_target(t, now_unix) {
                return Some(unix_to_system(t));
            }
        }
    }
    None
}

/// `HH:MM` 24 h en tête de `s` — retourne (heure, minute, octets lus).
fn parse_hhmm_clock(s: &str) -> Option<(u32, u32, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i > 2 || b.get(i) != Some(&b':') {
        return None;
    }
    let hh: u32 = s[..i].parse().ok()?;
    let m0 = i + 1;
    let mut j = m0;
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    if j - m0 != 2 {
        return None;
    }
    let mm: u32 = s[m0..j].parse().ok()?;
    (hh <= 23 && mm <= 59).then_some((hh, mm, j))
}

/// Heure 12 h en tête de `s` : `3pm`, `3:05 pm`, `11:50am` — retourne
/// (heure 0-23, minute, octets lus incluant le suffixe am/pm).
fn parse_meridiem_clock(s: &str) -> Option<(u32, u32, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i > 2 {
        return None;
    }
    let h12: u32 = s[..i].parse().ok()?;
    if !(1..=12).contains(&h12) {
        return None;
    }
    let mut minute = 0;
    let mut j = i;
    if b.get(j) == Some(&b':') {
        let m0 = j + 1;
        let mut k = m0;
        while k < b.len() && b[k].is_ascii_digit() {
            k += 1;
        }
        if k - m0 != 2 {
            return None;
        }
        minute = s[m0..k].parse().ok()?;
        if minute > 59 {
            return None;
        }
        j = k;
    }
    let rest = &s[j..];
    let spaces = rest.len() - rest.trim_start().len();
    let marker = &rest[spaces..];
    let (add, suffix) = if let Some(r) = marker.strip_prefix("am") {
        (0, r)
    } else {
        let r = marker.strip_prefix("pm")?;
        (12, r)
    };
    // `am`/`pm` doit être un mot : « 3pmx » n'est pas une heure.
    if suffix
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    let hour = if h12 == 12 { add } else { h12 + add };
    Some((hour, minute, j + spaces + 2))
}

/// Le premier mot alphabétique après l'heure est un fuseau UTC/GMT —
/// tolère `(UTC)`, `UTC)`, `UTC.` ; exige le marqueur pour ne pas
/// capter une heure locale ambigue (« meet at 5:30 »).
fn utc_clock_marked(rest: &str) -> bool {
    rest.split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| !w.is_empty())
        .is_some_and(|w| w == "utc" || w == "gmt")
}

/// `at HH:MM UTC` ou `at 3pm (UTC)` après un mot-clé de reset —
/// `s` est déjà lowercase. Jour J puis J+1 comme l'heure absolue
/// historique (un reset annoncé le soir vise le lendemain).
fn parse_reset_clock(s: &str, now: std::time::SystemTime) -> Option<std::time::SystemTime> {
    let s = s.trim_start();
    let s = s.strip_prefix("at ").unwrap_or(s).trim_start();
    for (hh, mm, used) in [parse_meridiem_clock(s), parse_hhmm_clock(s)]
        .into_iter()
        .flatten()
    {
        if utc_clock_marked(&s[used..]) {
            return clock_utc_target(hh, mm, now);
        }
    }
    None
}

/// Échéance de reset annoncée par le provider dans un message
/// rate_limit : « reset in 15 minutes », « reset in 4 hours 20
/// minutes » (durée composée), « try again in 2 hours »,
/// « retry-after: 120 » (secondes nues, convention HTTP), formes
/// claude « resets 11:50am (UTC) » / « reset at 3pm UTC » / « resets
/// 3pm UTC » (12 h + fuseau explicite), ou heure absolue 24 h
/// « at 13:56 UTC » (jour J, ou J+1 si déjà passée — un reset de
/// minuit passé le soir vise le lendemain). None = rien
/// d'exploitable ou échéance absurde (> 24 h dans le futur, > 5 min
/// dans le passé — le backoff classique reprend la main).
pub(super) fn parse_reset_at(
    msg: &str,
    now: std::time::SystemTime,
) -> Option<std::time::SystemTime> {
    let now_unix = unix_secs(now);
    let m = msg.to_lowercase();
    let sane = |target: i64| sane_reset_target(target, now_unix).map(unix_to_system);
    // (a) durée relative : « reset in 15 minutes », « try again in
    // 2 hours », « reset in 4 hours 20 minutes » — durée composée
    // acceptée. Une annonce refusée par `sane` ne court-circuite PAS
    // le scan : l'heure absolue « (at 18:01 UTC) » qui suit peut
    // rester la bonne échéance.
    for kw in [
        "reset in ",
        "resets in ",
        "try again in ",
        "try again at ",
        "retry after ",
        "retry in ",
        "retry-after",
        "retry_after",
    ] {
        let Some(i) = m.find(kw) else { continue };
        let rest = &m[i + kw.len()..];
        // retry-after admet la forme nue « : 120 » (secondes) ; les
        // autres tournures exigent une unité explicite.
        let bare = kw.starts_with("retry");
        let d = parse_duration_chain(rest).or_else(|| {
            if bare {
                parse_duration_secs(rest, Some(1)).map(|(s, _)| s)
            } else {
                None
            }
        });
        if let Some(d) = d {
            if let Some(t) = sane(now_unix.saturating_add(d as i64)) {
                return Some(t);
            }
        }
    }
    // (b) formes « reset(s) [at] <heure UTC> » — claude annonce
    // « resets 11:50am (UTC) » / « reset at 3pm UTC » sans « in ».
    // Le mot reset doit être suivi d'un espace (ou du « s » de
    // « resets » puis d'un espace) pour ne pas capter « resetting ».
    for (i, _) in m.match_indices("reset") {
        let mut j = i + "reset".len();
        if m.as_bytes().get(j) == Some(&b's') {
            j += 1;
        }
        let rest = &m[j..];
        if !rest.chars().next().is_some_and(|c| c.is_whitespace()) {
            continue;
        }
        if let Some(t) = parse_reset_clock(rest, now) {
            return Some(t);
        }
    }
    // (c) heure absolue UTC : « (at 13:56 UTC) » — le suffixe de fuseau
    // est exigé pour ne pas capter « meet at 5:30 ». Candidate jour J
    // puis J+1 : une annonce du soir pour « 18:01 UTC » vise le
    // lendemain, pas une heure déjà passée.
    for (i, _) in m.match_indices("at ") {
        let rest = m[i + 3..].trim_start();
        let b = rest.as_bytes();
        if b.len() < 5 || !b[0].is_ascii_digit() {
            continue;
        }
        let Some(colon) = rest.find(':') else {
            continue;
        };
        let (Ok(hh), Ok(mm)) = (
            rest[..colon].parse::<u32>(),
            rest[colon + 1..].get(..2).unwrap_or("").parse::<u32>(),
        ) else {
            continue;
        };
        let after = rest[colon + 3..].to_lowercase();
        let tz = after.trim_start().starts_with("utc") || after.trim_start().starts_with("gmt");
        if hh > 23 || mm > 59 || !tz {
            continue;
        }
        use chrono::Datelike;
        let dt = chrono::DateTime::<chrono::Utc>::from(now);
        let Some(day) = chrono::NaiveDate::from_ymd_opt(dt.year(), dt.month(), dt.day()) else {
            continue;
        };
        for offset in [0i64, 1] {
            let target_unix = day
                .checked_add_signed(chrono::Duration::days(offset))
                .and_then(|d| d.and_hms_opt(hh, mm, 0))
                .map(|n| n.and_utc().timestamp());
            if let Some(t) = target_unix {
                if let Some(t) = sane(t) {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// Aperçus bornés (budgets en OCTETS SÉRISÉS, jsonutil — #429)
/// partagés entre la file et les steers en vol : textes tronqués +
/// drapeaux de troncature alignés. `used` est un budget CUMULÉ à
/// travers les collections — file et steer_pending partagent la même
/// enveloppe ~40 Kio sous MAX_FRAME_BYTES, deux budgets séparés
/// laissaient les réponses dépasser le cap (#469 review).
fn budgeted_previews<'a>(
    texts: impl Iterator<Item = &'a String>,
    used: &mut usize,
) -> (Vec<String>, Vec<bool>) {
    const TOTAL: usize = 40 * 1024;
    const EACH: usize = 8 * 1024;
    const MIN_ENTRY: usize = 16; // en dessous, même « … » ne tient pas
    let mut out = Vec::new();
    let mut flags = Vec::new();
    for t in texts {
        if *used >= TOTAL {
            break;
        }
        let budget = EACH.min(TOTAL - *used);
        if budget < MIN_ENTRY {
            break;
        }
        let s = crate::jsonutil::json_budget_truncate(t, budget);
        let truncated = s != *t;
        *used += crate::jsonutil::json_str_cost(&s) + 1; // + virgule
        out.push(s);
        flags.push(truncated);
    }
    (out, flags)
}

/// Une entrée de file n'est une commande /compact que si son texte
/// final peut l'être : un message pair brut (« /compact ») serait
/// wrappé de provenance à la livraison — jamais une vraie commande.
pub(super) fn item_is_compact(item: &QueuedPrompt) -> bool {
    item.peer.is_none() && is_compact_cmd(&item.text)
}

impl Session {
    // -----------------------------------------------------------------------
    // API publique (dispatchée par le serveur)
    // -----------------------------------------------------------------------

    /// Enfile un prompt ; la livraison est pilotée par le runner (drain).
    /// `force` : sort d'une éventuelle retenue compact, annule le tour en
    /// cours et passe le message en tête. `steer` : session/prompt
    /// concurrent pendant le tour — l'agent l'injecte au prochain point
    /// d'arrêt s'il le supporte ; refus → fallback en file.
    /// Le `user_message` est journalisé à l'envoi effectif : au drain
    /// pour la file, à la remise (écriture du session/prompt
    /// concurrent sur stdin) pour un steer — un message en file peut
    /// être édité/retiré et un steer peut être refusé, le chat doit
    /// montrer la version réellement reçue par l'agent (#469 :
    /// pendant l'attente le texte vit dans `steer_pending`, affiché
    /// « injection en cours » dans la zone de file, jamais en bulle ;
    /// #498 : la bulle steer apparaît à la remise, pas à la fin du
    /// tour — un refus la laisse accompagnée de la sysline
    /// `steer_refused` et d'une remise en file « déjà journalisée »).
    /// Retourne dès l'enfilement : la file est à jour pour le client.
    /// Vrai = prompt enfilé sur session endormie — le caller (serveur)
    /// devrait appeler spawn_wake ; consultatif : `waking` n'est armé
    /// que par un réveil réellement lancé, ignorer le booléen laisse le
    /// message en file sans bloquer les réveils suivants.
    pub async fn send_prompt(&self, text: &str, force: bool, steer: bool) -> Result<bool> {
        // Retenue compact : aucun tour ne tourne (busy n'est tenu que par
        // la retenue) — tout envoi non forcé attend la fin du compact
        // dans la file ; le drain est relancé par end_compact.
        if !force {
            let c = self.compacting.lock().unwrap();
            if c.is_some() {
                self.enqueue_prompt(text, false, PromptSrc::User);
                drop(c);
                self.emit(EventKind::sys(
                    "queued_compact",
                    serde_json::json!({}),
                    "compact in progress — message queued",
                ));
                return Ok(false);
            }
        }
        // Retenue d'erreur : le runner a breaké en gardant `busy` —
        // plus aucun tour ne part. `rate_limit` : le message attend le
        // retry programmé en file. Autres kinds : un envoi utilisateur
        // explicite est l'action de déblocage — le hold tombe et la
        // livraison repart tout de suite (drain explicite, comme au
        // désarmement compact : busy vrai ne garantit plus un runner).
        if !force && self.error_held() {
            let kind = self
                .meta_snapshot()
                .last_error
                .map(|le| le.kind)
                .unwrap_or_default();
            // Backend mort pendant le hold (rate_limit ou autre) :
            // le timer de retry ne peut rien livrer — traiter
            // l'envoi comme un déblocage explicite et réveiller
            // (respawn) plutôt que remettre espoir dans le timer.
            if kind == "rate_limit" && !self.agent_dead() {
                self.enqueue_prompt(text, false, PromptSrc::User);
                self.emit(EventKind::sys(
                    "queued_rate_limit",
                    serde_json::json!({}),
                    "session in error (rate limit) — message queued, retry scheduled",
                ));
                return Ok(false);
            }
            let _ = self.clear_error();
            if self.agent_dead() {
                // Seul un respawn ranime le backend — même chemin
                // que l'envoi sur session endormie (le caller
                // déclenche spawn_wake sur le Ok(true)).
                self.enqueue_for_wake(text, force);
                return Ok(true);
            }
            self.enqueue_prompt(text, false, PromptSrc::User);
            self.spawn_drain();
            return Ok(false);
        }
        // Agent pas prêt à recevoir (mort, ou spawn/handshake en vol :
        // le stdin existe avant la fin du session/load) — enfiler : un
        // session/prompt écrit maintenant répondrait "Session not found".
        // Le hook post-spawn relance le drain.
        if !self.accepting_prompts() {
            // Endormie ou relançable par envoi entre le check du
            // handler et ici : enfiler et le signaler — le caller
            // (serveur) déclenche spawn_wake. Le booléen reste
            // consultatif : `waking` n'est armé que par le réveil
            // effectif, l'ignorer ne latche rien. Un spawn déjà en
            // vol n'a PAS besoin d'un second wake : son drain
            // post-spawn livrera la file — enfilage simple.
            if self.resumable_by_send() && !self.is_spawning() && !self.is_waking() {
                self.enqueue_for_wake(text, force);
                return Ok(true);
            }
            self.enqueue_prompt(text, force, PromptSrc::User);
            return Ok(false);
        }
        // /compact n'est JAMAIS steer-injecté : les agents ne peuvent
        // pas compacter pendant un tour — le refus est textuel (jamais
        // d'erreur RPC), la retenue armée deviendrait fantôme jusqu'au
        // timeout (#461). Il tombe dans le chemin normal : en file,
        // livré par le drain en fin de tour avec sysline explicite.
        if steer && !force && !is_compact_cmd(text) && self.busy.load(Ordering::SeqCst) {
            // Le user_message n'est journalisé qu'à la remise
            // (écriture du session/prompt sur stdin, #498) : le RPC
            // peut ne rendre la main qu'en fin de tour et un refus
            // remet le message en file — journaliser avant
            // l'écriture produirait une bulle user pour un message
            // jamais parti. Pendant l'attente le texte vit dans
            // steer_pending, affiché « injection en cours » dans la
            // zone de file ; bulle et retrait du chip partent dans la
            // même fenêtre (bulle d'abord, queue_changed juste après).
            let me = self.me.clone();
            let text = text.to_string();
            // Génération capturée AVANT le spawn : une tâche schedulée après
            // un clear est périmée d'emblée — elle n'arme ni compact ni
            // prompt pour le contexte disparu.
            let gen = self.spawn_gen.load(Ordering::SeqCst);
            // « Injection en cours » posée AVANT le spawn : la réponse
            // send porte steer_pending de façon déterministe (la tâche
            // soldera l'entrée via resolve_superseded_steer si le gen
            // est déjà périmé — flight_end y est toujours appelé).
            self.steer_flight_begin(&text);
            tokio::spawn(async move {
                let Some(s) = me.upgrade() else { return };
                if s.spawn_gen.load(Ordering::SeqCst) != gen {
                    // Kill entre l'enfilage et la tâche : jamais remis
                    // à l'agent — resolve_superseded tranche clear
                    // (abandon) vs respawn préservé (remise en file).
                    s.resolve_superseded_steer(&text, None, gen, false, true)
                        .await;
                    return;
                }
                // Reprise en main utilisateur — même levée du garde
                // anti-boucle compact que le drain.
                s.note_user_turn();
                // L'ancre anti-doublon date du tour PRÉCÉDENT : le
                // user_message steer n'est journalisé qu'à la remise
                // — sans reset, un texte agent identifiant la fin du
                // tour d'avant serait mangé comme doublon pendant
                // toute la durée du RPC (#469 review).
                s.reset_text_anchor();
                // Le user_message steer est remis à prompt_rpc : il
                // est journalisé à la REMISE effective — l'écriture de
                // la requête sur stdin (#498), en plein tour — avant le
                // flush du texte accumulé (la bulle précède la réponse
                // du steer dans le journal, #469 review). Un refus
                // laisse la bulle + la sysline steer_refused ; le
                // requeue se fait alors en UserJournaled pour ne pas
                // la dupliquer au drain.
                let delivered = Arc::new(AtomicBool::new(false));
                let (settled_tx, settled_rx) = oneshot::channel();
                let res = s
                    .prompt_rpc(
                        &text,
                        Some(SteerDelivery {
                            event: Some(EventKind::UserMessage {
                                text: text.clone(),
                                steer: true,
                                origin: None,
                                spawn_prompt: false,
                            }),
                            flight_text: text.clone(),
                            delivered: delivered.clone(),
                            settled_tx,
                        }),
                    )
                    .await;
                // Sort de l'écriture stdin tranché (callback fait ou
                // ligne abandonnée) — delivered fait foi pour tous les
                // arbitrages ci-dessous ; write_missed = la ligne
                // n'est jamais partie → le hook n'a pas soldé
                // steer_pending, le verdict doit le faire (#498 review).
                let write_missed = settled_rx.await.is_err();
                // Kill pendant le RPC : Ok = remis à l'agent avant la
                // mort (journalisable hors clear) ; Err = jamais livré.
                if s.spawn_gen.load(Ordering::SeqCst) != gen {
                    s.resolve_superseded_steer(
                        &text,
                        Some(res),
                        gen,
                        delivered.load(Ordering::SeqCst),
                        write_missed,
                    )
                    .await;
                    return;
                }
                match res {
                    Ok(_) => {
                        // La bulle a été journalisée à la remise
                        // (écriture stdin) ; ici on solde « en cours »
                        // si l'écriture ne l'a pas déjà fait — le
                        // client ne voit jamais le message ni dans la
                        // file ni hors du fil.
                        if write_missed {
                            s.steer_flight_end(&text);
                        }
                    }
                    Err(e) => {
                        if write_missed {
                            s.steer_flight_end(&text);
                        }
                        // Reset de contexte sans bump de génération
                        // (rebind sur agent déjà mort) : le message
                        // appartient à l'ancienne conversation —
                        // abandon, pas de remise en file dans le
                        // nouveau contexte (#469 review).
                        if s.context_reset_since(gen) {
                            return;
                        }
                        s.emit(EventKind::sys(
                            "steer_refused",
                            serde_json::json!({ "err": format!("{e}"), "src": "user" }),
                            format!("steer refused ({e}) — message queued"),
                        ));
                        // Remise en file inconditionnelle (la
                        // condition de drain ne doit pas la sauter).
                        // Si la requête a été écrite (refus ou mort en
                        // vol), la bulle steer est déjà au journal →
                        // UserJournaled : le drain livre sans la
                        // réémettre (#498). Écriture impossible → src
                        // User, le drain journalisera à la livraison.
                        // Un runner est supposé présent (busy vrai =
                        // tour en vol ou steer concurrent) ; si le pop
                        // du runner est déjà passé, son propre relais
                        // livrera — drain explicite seulement quand la
                        // file était vide.
                        let src = if delivered.load(Ordering::SeqCst) {
                            PromptSrc::UserJournaled
                        } else {
                            PromptSrc::User
                        };
                        let already = s.enqueue_prompt(&text, false, src);
                        if !already {
                            s.drain_queue().await;
                        }
                    }
                }
            });
            return Ok(false);
        }
        if force {
            // bypass volontaire : sort des retenues compact/erreur le
            // cas échéant, annule le tour courant, livre en priorité.
            let held = self.take_compact_hold();
            if held {
                self.emit(EventKind::sys(
                    "compact_interrupted",
                    serde_json::json!({}),
                    "compact interrupted — forced send",
                ));
            }
            // La retenue d'erreur tombe aussi — la trace last_error
            // survit jusqu'au prochain résultat de tour (un succès
            // l'efface, un échec la ré-écrit). `eheld` entre dans la
            // condition du drain : pendant le hold, busy resté vrai
            // sans runner rendrait `already` toujours vrai — le message
            // forcé s'empilerait sans jamais livrer.
            let eheld = self.take_error_hold();
            let _ = self.cancel().await;
            let already = self.enqueue_prompt(text, true, PromptSrc::User);
            if held || eheld || !already {
                // retenue levée (aucun runner ne tournait) ou file vide.
                self.spawn_drain();
            }
            return Ok(false);
        }
        let already = self.enqueue_prompt(text, false, PromptSrc::User);
        if already {
            // /compact demandé pendant un tour (steer ou non) : sysline
            // dédiée — le compact partira à la fin du tour, pas en
            // steer (#461).
            if is_compact_cmd(text) {
                self.emit(EventKind::sys(
                    "compact_deferred",
                    serde_json::json!({}),
                    "compact requested — queued for end of turn",
                ));
            } else {
                self.emit(EventKind::sys(
                    "queued_turn_end",
                    serde_json::json!({}),
                    "message queued — sent at end of turn",
                ));
            }
            return Ok(false); // un runner existe déjà
        }
        // /compact en file derrière un steer encore en vol : busy a
        // déjà retombé (file vide côté runner) mais active_prompts > 0
        // — le drain attend la fin de TOUS les prompts avant de
        // l'armer (#461). Même information « fin de tour ».
        if is_compact_cmd(text) && self.active_prompts.load(Ordering::SeqCst) > 0 {
            self.emit(EventKind::sys(
                "compact_deferred",
                serde_json::json!({}),
                "compact requested — queued for end of turn",
            ));
        }
        self.spawn_drain();
        Ok(false)
    }

    /// Livre un prompt agent→agent DÉJÀ wrappé et sans event
    /// `PeerMessage` à réémettre (prompt de service : son user_message
    /// badgé a été journalisé à la création). Même mécanique que
    /// send_prompt : `steer` tente un session/prompt concurrent pendant
    /// le tour (fallback en file si l'agent refuse), sinon enfile FIFO.
    /// Même convention que send_prompt : vrai = réveil à déclencher.
    pub async fn send_peer_prompt(&self, wrapped: &str, steer: bool) -> Result<bool> {
        self.send_peer_inner(wrapped, steer, None).await
    }

    /// Message agent→agent réel : `peer` porte le texte brut et le
    /// gabarit du prompt wrappé. Le `PeerMessage` cible n'est journalisé
    /// qu'à la remise effective — au drain pour la file, à l'écriture
    /// du session/prompt concurrent pour un steer (#498) — jamais pour
    /// une entrée encore éditable/retirable en file.
    pub async fn send_peer_message(&self, peer: PeerDelivery, steer: bool) -> Result<bool> {
        let text = peer.raw_text().to_string();
        self.send_peer_inner(&text, steer, Some(peer)).await
    }

    /// Chemin commun pair/service. `queue_text` = texte BRUT pour un
    /// vrai message pair (wrappé à la livraison), prompt final pour un
    /// service (`peer = None`, src Peer → pas de user_message au drain).
    async fn send_peer_inner(
        &self,
        queue_text: &str,
        steer: bool,
        peer: Option<PeerDelivery>,
    ) -> Result<bool> {
        let queued = || QueuedPrompt {
            text: queue_text.to_string(),
            src: PromptSrc::Peer,
            peer: peer.clone(),
        };
        {
            let c = self.compacting.lock().unwrap();
            if c.is_some() {
                self.enqueue_queued_prompt(queued(), false);
                drop(c);
                self.emit(EventKind::sys(
                    "queued_compact",
                    serde_json::json!({}),
                    "compact in progress — message queued",
                ));
                return Ok(false);
            }
        }
        // Retenue d'erreur : un peer ne peut pas « réparer » — le
        // message attend la sortie du hold (retry rate_limit ou action
        // utilisateur), sans lever la retenue. Même trace que le chemin
        // user : sans sysline, un pair enfilé pendant un hold long
        // (rate_limit) est invisible dans le journal jusqu'à sa
        // remise — indécidable pour un audit steer-vs-queue (#535).
        if self.error_held() {
            let kind = self
                .meta_snapshot()
                .last_error
                .map(|le| le.kind)
                .unwrap_or_default();
            if kind == "rate_limit" {
                self.emit(EventKind::sys(
                    "queued_rate_limit",
                    serde_json::json!({}),
                    "session in error (rate limit) — message queued, retry scheduled",
                ));
            } else {
                self.emit(EventKind::sys(
                    "queued_error",
                    serde_json::json!({ "kind": kind }),
                    "session in error — message queued",
                ));
            }
            self.enqueue_queued_prompt(queued(), false);
            return Ok(false);
        }
        // Même garde que send_prompt : mort ou spawn en vol → enfiler,
        // le drain post-spawn livrera. Endormie ou relançable entre le
        // check du handler et ici → enfiler ET signaler le réveil —
        // sauf si un spawn/réveil est déjà en vol (pas de second wake,
        // le drain post-spawn livrera).
        if !self.accepting_prompts() {
            if self.resumable_by_send() && !self.is_spawning() && !self.is_waking() {
                self.enqueue_queued_prompt(queued(), false);
                return Ok(true);
            }
            self.enqueue_queued_prompt(queued(), false);
            return Ok(false);
        }
        if steer && self.busy.load(Ordering::SeqCst) {
            // (retenue compact exclue ci-dessus : busy vrai ⇒ vrai tour)
            self.emit(EventKind::sys(
                "steer_sent",
                serde_json::json!({}),
                "steer → sent to the current turn",
            ));
            // « Injection en cours » dans la zone de file : le
            // PeerMessage n'existe pas encore — sans cette entrée le
            // message serait invisible jusqu'au verdict du RPC.
            self.steer_flight_begin(queue_text);
            let gen = self.spawn_gen.load(Ordering::SeqCst);
            let prompt_text = peer
                .as_ref()
                .map(|p| p.wrap(queue_text))
                .unwrap_or_else(|| queue_text.to_string());
            // Pair non encore journalisé : le PeerMessage est émis à
            // la remise effective — l'écriture du session/prompt sur
            // stdin (#498), avant le flush du texte accumulé. La trace
            // « steer pair en vol » couvre la fenêtre où le message
            // n'est ni en file ni dans le journal (#472).
            let delivered = Arc::new(AtomicBool::new(false));
            let (settled_tx, settled_rx) = oneshot::channel();
            let delivery = SteerDelivery {
                event: peer
                    .as_ref()
                    .filter(|p| !p.journaled())
                    .map(|p| p.event(queue_text)),
                flight_text: queue_text.to_string(),
                delivered: delivered.clone(),
                settled_tx,
            };
            let peer_from = peer
                .as_ref()
                .map(|p| (p.sender_session().to_string(), p.sent_at()));
            if let Some((f, t)) = &peer_from {
                self.peer_steer_begin(f, *t);
            }
            // Un PeerMessage ouvre un nouveau cycle comme un
            // UserMessage : l'ancre anti-doublon date du tour
            // PRÉCÉDENT — sans reset, un texte agent identique à la
            // fin du tour d'avant serait mangé comme doublon pendant
            // le RPC (#472 review).
            if peer.is_some() {
                self.reset_text_anchor();
            }
            let res = self.prompt_rpc(&prompt_text, Some(delivery)).await;
            // Sort de l'écriture stdin tranché — delivered fait foi
            // pour les arbitrages ; write_missed = ligne jamais partie
            // → le hook n'a pas soldé steer_pending (#498 review).
            let write_missed = settled_rx.await.is_err();
            // Kill pendant le RPC : même arbitrage que le steer user —
            // resolve_superseded_peer_steer tranche clear (abandon) vs
            // respawn préservé (remise en file, métadonnées pair
            // conservées) et journalise le PeerMessage si prompt_rpc
            // ne l'a pas déjà fait (#472 review).
            if self.spawn_gen.load(Ordering::SeqCst) != gen {
                self.resolve_superseded_peer_steer(
                    queue_text,
                    peer.clone(),
                    Some(res),
                    gen,
                    delivered.load(Ordering::SeqCst),
                    write_missed,
                )
                .await;
                return Ok(false);
            }
            if write_missed {
                self.steer_flight_end(queue_text);
            }
            if let Err(e) = res {
                // Reset de contexte sans bump de génération (rebind sur
                // agent déjà mort) : le message appartient à l'ancienne
                // conversation — abandon, pas de remise en file dans
                // le nouveau contexte (#472 review).
                if self.context_reset_since(gen) {
                    if let Some((f, t)) = &peer_from {
                        self.peer_steer_end(f, *t);
                    }
                    return Ok(false);
                }
                self.emit(EventKind::sys(
                    "steer_refused",
                    serde_json::json!({ "err": format!("{e}"), "src": "peer" }),
                    format!("steer refused ({e}) — message queued"),
                ));
                // Si la requête a été écrite, le PeerMessage est déjà
                // au journal (#498) : marquer la remise en file pour
                // que le drain ne le réémette pas — la sysline
                // steer_refused documente le refus.
                let mut item = queued();
                if delivered.load(Ordering::SeqCst) {
                    if let Some(p) = item.peer.as_mut() {
                        p.mark_journaled();
                    }
                }
                let already = self.enqueue_queued_prompt(item, false);
                if !already {
                    self.drain_queue().await;
                }
                // La remise en file couvre déjà « pair en attente » :
                // solder la trace steer APRÈS — sinon une fenêtre où le
                // message n'est ni en vol ni en file échapperait à
                // has_pending_peer_from (#472 review).
                if let Some((f, t)) = &peer_from {
                    self.peer_steer_end(f, *t);
                }
            } else if let Some((f, t)) = &peer_from {
                self.peer_steer_end(f, *t);
            }
            return Ok(false);
        }
        let already = self.enqueue_queued_prompt(queued(), false);
        if already {
            self.emit(EventKind::sys(
                "queued_turn_end",
                serde_json::json!({}),
                "message queued — sent at end of turn",
            ));
            return Ok(false); // un runner existe déjà
        }
        self.spawn_drain();
        Ok(false)
    }

    /// Enfile un prompt user pour une session endormie SANS lancer le
    /// drain (l'agent est mort — le spawn du réveil livrera la file à son
    /// succès). L'appelant doit déclencher le réveil via
    /// Daemon::spawn_wake — l'acquisition de `waking` se fait là-bas :
    /// un appel oublié laisse le message en file (livré au prochain
    /// réveil) au lieu de latcher le flag sans tâche derrière.
    /// `front` honore la sémantique "force" (tête de file).
    pub fn enqueue_for_wake(&self, text: &str, front: bool) {
        self.enqueue_prompt(text, front, PromptSrc::User);
    }

    /// Débute un réveil (dédoublonné entre envoi user et message pair) —
    /// vrai pour le premier arrivé, qui DOIT appeler wake_done en fin de
    /// tentative ; faux → le spawn d'un autre est en cours, enfiler suffit.
    pub fn wake_begin(&self) -> bool {
        !self.waking.swap(true, Ordering::SeqCst)
    }

    /// Un réveil (respawn auto) est en cours — les envois s'enfilent au
    /// lieu de relancer un second spawn.
    pub fn is_waking(&self) -> bool {
        self.waking.load(Ordering::SeqCst)
    }

    /// Fin du réveil (succès ou échec) — le prochain envoi relancera un
    /// spawn si la session est retournée à "asleep". Un envoi arrivé dans
    /// la fenêtre où le process était prêt mais `waking` encore vrai s'est
    /// enfilé alors que le drain post-spawn était déjà passé à file vide :
    /// relancer le drain si des items attendent (le CAS en fait un no-op
    /// si un runner tourne encore).
    pub fn wake_done(&self) {
        self.waking.store(false, Ordering::SeqCst);
        if self.accepting_prompts() && !self.prompt_queue.lock().unwrap().is_empty() {
            self.spawn_drain();
        }
    }

    /// Un envoi a été dedoublonné par le réveil en vol (spawn_wake a
    /// rendu la main sans lancer) — armé pour que la tâche propriétaire
    /// enchaîne un réveil si celle-ci finit avec la session toujours
    /// endormie et la file non vide.
    pub fn arm_wake_pending(&self) {
        self.wake_pending.store(true, Ordering::SeqCst);
    }

    /// Consomme le flag `wake_pending` (une fois par chaîne — appelé en
    /// fin de tâche de réveil, avant le re-check d'état).
    pub fn take_wake_pending(&self) -> bool {
        self.wake_pending.swap(false, Ordering::SeqCst)
    }

    /// File de prompts non vide (un envoi attend une livraison).
    pub fn has_queued(&self) -> bool {
        !self.prompt_queue.lock().unwrap().is_empty()
    }

    /// Nombre d'entrées en file — exposé dans les metas de
    /// list_sessions (`queue_len`, #524) pour que la sidebar puisse
    /// composer l'état affiché (ex. compacting + file d'attente) sans
    /// requête queue_list par session.
    pub fn queue_len(&self) -> usize {
        self.prompt_queue.lock().unwrap().len()
    }

    /// Un message pair de `from` est en file ou en steer en vol sans
    /// que son PeerMessage soit encore journalisé (émission à la
    /// remise effective, #472). L'orchestrateur compte ces messages
    /// comme « relayés » : sans ça, un verdict pair en attente de
    /// livraison (file, compact, erreur, injection en cours) serait
    /// invisible pour `peer_relayed` et le relais d'appoint
    /// doublerait l'envoi. `since` = marque d'envoi plancher (epoch s,
    /// watermark du round posé au claim-review) : un message plus
    /// ancien qu'un nouveau claim est un reliquat du round précédent
    /// — il ne doit ni compter comme relayé ni bloquer le relais
    /// d'appoint (#472 review).
    pub(crate) fn has_pending_peer_from(&self, from: &str, since: f64) -> bool {
        self.prompt_queue.lock().unwrap().iter().any(|i| {
            i.peer
                .as_ref()
                .is_some_and(|p| p.sender_session() == from && p.sent_at() > since)
        }) || self
            .peer_steer_flight
            .lock()
            .unwrap()
            .iter()
            .any(|(f, t)| f == from && *t > since)
    }

    /// Pose/solde la trace « steer pair en vol » — voir le champ.
    /// `sent_at` = marque d'envoi du message (epoch s), comparée au
    /// watermark par has_pending_peer_from.
    fn peer_steer_begin(&self, from: &str, sent_at: f64) {
        self.peer_steer_flight
            .lock()
            .unwrap()
            .push((from.to_string(), sent_at));
    }

    /// Solde la trace d'un steer pair — match exact sur (from, sent_at)
    /// : deux steers concurrents du même expéditeur soldent le bon
    /// marqueur (repli sur `from` seul si la marque a sauté).
    fn peer_steer_end(&self, from: &str, sent_at: f64) {
        let mut f = self.peer_steer_flight.lock().unwrap();
        let i = f
            .iter()
            .position(|(x, t)| x == from && *t == sent_at)
            .or_else(|| f.iter().position(|(x, _)| x == from));
        if let Some(i) = i {
            f.remove(i);
        }
    }

    /// Spawn en vol (process + handshake session/load).
    pub fn is_spawning(&self) -> bool {
        self.spawning.load(Ordering::SeqCst)
    }

    /// L'agent peut recevoir un session/prompt : process vivant ET
    /// handshake terminé (is_alive seul ne suffit pas — le stdin est
    /// posé avant la fin du session/load) ET session pas endormie (le
    /// state "asleep" précède le kill dans sleep() — sans ce check un
    /// envoi dans la fenêtre serait livré à un agent en train de mourir).
    pub fn accepting_prompts(&self) -> bool {
        self.is_alive() && !self.is_spawning() && self.meta.lock().unwrap().state != "asleep"
    }

    /// Session non acceptante mais relançable par un simple envoi :
    /// endormie, interrompue (daemon reparti) ou en erreur — tout état
    /// sauf « dead » (kill volontaire : la reprise reste une action
    /// explicite via resume_session). Un envoi y est enfilé puis
    /// déclenche le même réveil que pour "asleep" — livré à la fin du
    /// handshake, qui peut durer ~45 s sur les grosses sessions
    /// natives (#507). À n'appeler que sous `!accepting_prompts()`.
    pub fn resumable_by_send(&self) -> bool {
        self.meta.lock().unwrap().state != "dead"
    }

    /// Enfile un prompt pendant un spawn déjà en vol (init, resume,
    /// /clear, réveil pair) — pas de wake trigger : le drain post-spawn
    /// livrera. `front` honore la sémantique "force" (tête de file).
    pub fn enqueue_for_spawn(&self, text: &str, front: bool) {
        self.enqueue_prompt(text, front, PromptSrc::User);
    }

    /// Signal de mutation de la file pour les clients abonnés — émis à
    /// CHAQUE mutation de `prompt_queue` (enqueue, pop de livraison,
    /// ré-enfilement, edit/drop/promote/clear, steer). Les transitions
    /// d'état ne suffisent pas : un pop suivi d'un nouveau tour peut ne
    /// produire aucun `status_changed` visible (flicker working→idle→
    /// working en microsecondes, ou steer en vol qui maintient
    /// `active_prompts`) → le bandeau de file restait affiché pendant
    /// la livraison du message (#403). Journalisé : rejoué au subscribe
    /// → resync gratuit à la reconnexion.
    fn emit_queue_changed(&self) {
        self.emit(EventKind::QueueChanged {});
    }

    /// push + busy.swap sous le lock de la file : sérialisé avec le
    /// pop/store du runner → aucun message coincé entre les deux.
    /// Retourne vrai si un runner existe déjà.
    /// Entonnoir unique de l'enfilement : un prompt empilé pendant un
    /// réveil en vol (`waking` — y compris l'état "starting" du respawn,
    /// où l'envoi ne repasse jamais par spawn_wake) arme `wake_pending`
    /// ici — si ce réveil finit avec la session retournée "asleep", la
    /// tâche enchaîne un nouveau réveil au lieu de laisser le message
    /// orphelin. L'arm précède aussi le wake_begin raté de spawn_wake →
    /// le take du propriétaire voit forcément le flag.
    pub(super) fn enqueue_prompt(&self, text: &str, front: bool, src: PromptSrc) -> bool {
        self.enqueue_queued_prompt(QueuedPrompt::new(text, src), front)
    }

    /// Même entonnoir pour une entrée déjà enrichie (pair avec ses
    /// métadonnées de journalisation).
    fn enqueue_queued_prompt(&self, item: QueuedPrompt, front: bool) -> bool {
        if self.is_waking() {
            self.arm_wake_pending();
        }
        let already = {
            let mut q = self.prompt_queue.lock().unwrap();
            if front {
                q.push_front(item);
            } else {
                q.push_back(item);
            }
            self.busy.swap(true, Ordering::SeqCst)
        };
        self.emit_queue_changed();
        already
    }

    /// Lance le drain en tâche de fond (le runner libère `busy` à file
    /// vide ou s'arrête tant qu'une retenue compact est active).
    pub(super) fn spawn_drain(&self) {
        if let Some(s) = self.me.upgrade() {
            tokio::spawn(async move { s.drain_queue().await });
        }
    }

    /// Retire les /compact AUTO en file — purge après une compaction
    /// native RÉUSSIE (elle a déjà réduit le contexte : enchaîner un
    /// /compact daemon serait une Seconde compaction inutile, #525
    /// revue). Retourne vrai si la file a muté ; émet queue_changed
    /// pour resynchroniser le badge (#589) — les /compact manuels
    /// (src User) ne sont jamais purgés.
    pub(super) fn purge_auto_compact_prompts(&self) -> bool {
        let purged = {
            let mut q = self.prompt_queue.lock().unwrap();
            let before = q.len();
            q.retain(|t| !(item_is_compact(t) && t.src == PromptSrc::Auto));
            q.len() != before
        };
        if purged {
            self.emit_queue_changed();
        }
        purged
    }

    /// File vidée de l'extérieur pendant une retenue (purge des
    /// /compact auto post-compaction native, steer_queued…) : le
    /// break du runner garde `busy` sans rien pour le relâcher — le
    /// prochain enqueue verrait `already == true` et ne drainerait
    /// jamais, message coincé en file (#525 revue r5). Ne libère que
    /// si AUCUNE raison légitime ne retient busy : file vide, aucun
    /// tour en vol, pas de runner, pas de retenue compact/erreur, pas
    /// de compaction native — sinon les relais existants (end_compact,
    /// dernier prompt_rpc, hook post-spawn) gardent la main.
    pub(super) fn release_idle_busy(&self) {
        let q = self.prompt_queue.lock().unwrap();
        if q.is_empty()
            && !self.runner_active.load(Ordering::SeqCst)
            && self.active_prompts.load(Ordering::SeqCst) == 0
            && !self.agent_compacting.load(Ordering::SeqCst)
            && self.compacting.lock().unwrap().is_none()
            && self.error_hold.lock().unwrap().is_none()
        {
            self.busy.store(false, Ordering::SeqCst);
        }
    }

    /// Re-enfile la livraison fautive conservée — appelée quand une
    /// conversion quota → rate_limit survient APRÈS l'échec (snapshot
    /// limited arrivé trop tard pour classifier le tour) : sans ça le
    /// timer de reprise tirerait sur une file vide et la session
    /// resterait en « error » sans rien rejouer. Retourne vrai si une
    /// entrée a été remise en file.
    pub(super) fn requeue_failed_prompt(&self) -> bool {
        let Some(p) = self.last_failed_prompt.lock().unwrap().take() else {
            return false;
        };
        self.prompt_queue.lock().unwrap().push_front(p);
        self.emit_queue_changed();
        true
    }

    /// Classification d'un échec de tour : le texte d'abord, puis
    /// l'instantané rate_limit structuré — un `quota` texte alors
    /// qu'une fenêtre limited avec `resetsAt` exact est déjà connue
    /// (rate_limit_event arrivé AVANT le result, ordre normal claude)
    /// est un throttle à échéance, pas un forfait bloqué.
    pub(super) fn classify_turn_error(&self, msg: &str) -> &'static str {
        let kind = classify_error(msg);
        if kind == "quota"
            && self
                .rate_limit_reset_at(unix_secs(std::time::SystemTime::now()))
                .is_some()
        {
            "rate_limit"
        } else {
            kind
        }
    }

    /// /compact en tête de file en attente de la fin de TOUS les
    /// prompts en vol — `busy` ne couvre que le runner de file : un
    /// steer concurrent peut survivre à la fin du tour principal
    /// (`active_prompts` > 0) et l'agent ne compacte pas pendant
    /// qu'il travaille (#461), ou qu'une compaction native est en vol
    /// (`agent_compacting`, #525) — livrer le /compact pendant elle
    /// enchaînerait une seconde compaction. Le drain s'arrête dessus
    /// en conservant busy ; end_compact / note_agent_compact_end ou
    /// le prompt_rpc du dernier vol le relancent.
    fn compact_delivery_wait(&self) -> bool {
        self.prompt_queue
            .lock()
            .unwrap()
            .front()
            .is_some_and(item_is_compact)
            && (self.active_prompts.load(Ordering::SeqCst) > 0
                || self.agent_compacting.load(Ordering::SeqCst))
    }

    /// Le runner draine la file FIFO jusqu'à vide, puis libère `busy`
    /// (sous le lock de la file → un push concurrent reprendra le relais).
    /// Pendant une retenue compact il s'arrête sans libérer `busy` :
    /// `end_compact` relancera le drain pour livrer les retenus.
    /// Le `user_message` est journalisé ici, à l'envoi réel (texte final
    /// après édits) ; le `PeerMessage` d'un vrai message pair l'est au
    /// même endroit (#472) ; les prompts service (peer=None) et les
    /// user déjà journalisés (steer) passent en silence.
    /// Runner singleton via CAS : les spawn_drain concurrents sont des
    /// no-ops — jamais deux livraisons parallèles de la file.
    pub(super) async fn drain_queue(&self) {
        if self.runner_active.swap(true, Ordering::SeqCst) {
            return;
        }
        // Un runner démarré avant un clear ne doit ni livrer ni journaliser
        // les prompts de l'ancien contexte — la génération le fige.
        let gen = self.spawn_gen.load(Ordering::SeqCst);
        loop {
            if self.spawn_gen.load(Ordering::SeqCst) != gen {
                break;
            }
            // Agent pas prêt (spawn/handshake en vol, mort) : file et busy
            // conservés — le hook post-spawn ou le prochain réveil
            // relancera la livraison (évite le "Session not found" d'un
            // drain prématuré, et la perte des prompts sur "not running").
            if !self.accepting_prompts() {
                break;
            }
            if self.compacting.lock().unwrap().is_some() {
                break;
            }
            // Même retenue que compact : un tour en échec a suspendu la
            // livraison — sortie en conservant `busy`, le timer de
            // retry (rate_limit) ou l'action explicite relancera.
            if self.error_hold.lock().unwrap().is_some() {
                break;
            }
            let (next, src, mut peer) = {
                let mut q = self.prompt_queue.lock().unwrap();
                // /compact attend la fin de tous les prompts en vol
                // (steers concurrents inclus — voir compact_delivery_wait)
                // et une compaction native en cours : la livrer
                // pendant elle enchaînerait une seconde compaction
                // derrière celle de l'agent (#525 revue).
                if q.front().is_some_and(item_is_compact)
                    && (self.active_prompts.load(Ordering::SeqCst) > 0
                        || self.agent_compacting.load(Ordering::SeqCst))
                {
                    break;
                }
                match q.pop_front() {
                    Some(t) => {
                        // Un second /compact AUTO en file relancerait
                        // un compact juste après celui-ci — purgé. Les
                        // compact manuels (/compact <args>) gardent
                        // leur intention : l'utilisateur sait ce qu'il
                        // demande, un drop silencieux l'effacerait.
                        if item_is_compact(&t) {
                            q.retain(|t2| !(item_is_compact(t2) && t2.src == PromptSrc::Auto));
                        }
                        let QueuedPrompt { text, src, peer } = t;
                        (text, src, peer)
                    }
                    None => {
                        self.busy.store(false, Ordering::SeqCst);
                        break;
                    }
                }
            };
            // Livraison = mutation (pop + purge auto éventuelle) : le
            // bandeau de file doit se vider même si le tour suivant ne
            // produit aucune transition d'état visible (#403).
            self.emit_queue_changed();
            if src == PromptSrc::User {
                self.emit(EventKind::UserMessage {
                    text: next.clone(),
                    steer: false,
                    origin: None,
                    spawn_prompt: false,
                });
            }
            // Message pair réellement livré : le PeerMessage est émis
            // ICI (comme le user_message), avec le texte brut final —
            // pas au enqueue, où l'entrée pouvait encore être éditée,
            // retirée ou requeuée. `journaled` évite le doublon si le
            // tour est requeué sur kind retentable.
            if let Some(p) = peer.as_mut() {
                if !p.journaled() {
                    self.emit(p.event(&next));
                    p.mark_journaled();
                }
            }
            // Le prompt remis à l'agent : brut pour user/auto, wrappé de
            // provenance pour un vrai message pair, final pour un service.
            let prompt_text = peer
                .as_ref()
                .map(|p| p.wrap(&next))
                .unwrap_or_else(|| next.clone());
            // Message utilisateur réellement livré : l'humain reprend
            // la main — le budget d'échecs de l'auto-compact repart
            // (UserJournaled = même message, déjà journalé au steer).
            if matches!(src, PromptSrc::User | PromptSrc::UserJournaled) {
                self.note_user_turn();
            }
            let armed = is_compact_cmd(&prompt_text);
            if armed {
                self.arm_compact(src == PromptSrc::Auto);
            }
            match self.run_turn(&prompt_text).await {
                TurnOutcome::Ok => {
                    // Backend prouvé vivant par un tour mené à bien :
                    // la série de respawns « dead » repart à zéro
                    // (#518 — borne crash-loop).
                    self.dead_respawn_fails.store(0, Ordering::SeqCst);
                }
                TurnOutcome::Cancelled => {}
                TurnOutcome::Failed {
                    kind,
                    msg,
                    produced,
                } => {
                    // Sortie agent réelle pendant le tour : la limite /
                    // panne précédente est démontrée levée — la série
                    // d'erreurs repart à zéro (at=now, count=1) au lieu
                    // de conserver l'âge du premier échec (#516). Un
                    // retry mort sans aucune sortie garde la série
                    // (#500) : l'âge « en erreur depuis » reste honnête.
                    if produced {
                        self.clear_last_error();
                    }
                    // Backend mort (adaptateur zombie ou mort sans
                    // notice) : note_agent_dead pose agent_dead +
                    // dead_respawn_req — is_alive() tombe, le prompt
                    // est re-enfilé (branche !is_alive ci-dessous) et
                    // le watchdog recycle l'agent à contexte préservé.
                    // APRÈS le clear_last_error du produced : la trace
                    // « dead » doit survivre.
                    if kind == "dead" {
                        self.note_agent_dead(&msg);
                    }
                    // Kill attendu : le watchdog a envoyé
                    // session/cancel et l'adaptateur a traduit
                    // l'absence de réponse en kill du process wedged
                    // (« process killed » / « not running ») — le tour
                    // est mort, la session est à recycler à contexte
                    // préservé (watchdog_respawn via la boucle
                    // watchdog), pas à retenir en erreur (#501). Un
                    // autre kind d'échec n'est pas concerné.
                    {
                        let mut w = self.watch.lock().unwrap();
                        if w.cancel_sent && (msg.contains("killed") || msg.contains("not running"))
                        {
                            w.respawn_req = true;
                        }
                    }
                    if armed && self.take_compact_hold() {
                        // /compact refusé ou inconnu côté agent : aucune
                        // compaction ne tourne — désarmer plutôt que
                        // retenir les envois jusqu'au timeout.
                        self.emit(EventKind::sys(
                            "compact_failed",
                            serde_json::json!({}),
                            "compact done — command failed",
                        ));
                    }
                    // Re-enfilement à la livraison ratée : SEULEMENT si
                    // la file a une chance d'être retentée — kind
                    // `rate_limit` (le timer de retry du hold rejoue un
                    // vrai tour qui solde l'erreur au succès, sinon la
                    // retenue retomberait sur une file vide → « error »
                    // collant sans issue) ou agent mort (le respawn
                    // drainera). Pour les kinds sans retry auto
                    // (auth/model/quota/other) repousser le message en
                    // tête le laissait affiché « en file » alors qu'il
                    // était déjà journalisé comme envoyé — le
                    // symptôme « envoyé mais reste dans la file »
                    // (#403, sémantique (a) : le message reste
                    // journalisé comme un envoi échoué, l'utilisateur
                    // décide — forced send, set_model, resume). Quand
                    // il est remis en file, son src User devient
                    // UserJournaled : le user_message est déjà dans le
                    // journal, un second emit au drain le dupliquerait.
                    let src2 = if src == PromptSrc::User {
                        PromptSrc::UserJournaled
                    } else {
                        src
                    };
                    // Livraison fautive conservée : une conversion
                    // quota → rate_limit tardive (snapshot limited
                    // arrivé après le result) la re-enfilera via
                    // requeue_failed_prompt — sans elle la reprise
                    // programmée tirerait sur une file vide.
                    *self.last_failed_prompt.lock().unwrap() = Some(QueuedPrompt {
                        text: next.clone(),
                        src: src2,
                        peer: peer.clone(),
                    });
                    if kind == "rate_limit" || !self.is_alive() {
                        self.prompt_queue.lock().unwrap().push_front(QueuedPrompt {
                            text: next.clone(),
                            src: src2,
                            // peer.journaled a déjà été posé à l'émission
                            // ci-dessus : le retry ne doit pas dupliquer
                            // le PeerMessage.
                            peer: peer.clone(),
                        });
                        self.emit_queue_changed();
                    }
                    // Retenue d'erreur : suspendre la livraison (busy
                    // conservé comme pour compact) plutôt qu'enchaîner
                    // la file sur le même échec — c'est le mécanisme
                    // qui cassait la boucle de relance orchestrateur.
                    // Le timer rate_limit ou une action explicite la
                    // lèvera. Agent mort pendant le tour (binding
                    // perdu, kill) → pas de hold : on_agent_exit pose
                    // dead, un état « error » écrasé par-dessus serait
                    // un mensonge transitoire devenu permanent.
                    if self.is_alive() {
                        self.hold_error(kind, &msg);
                    } else if self.meta_snapshot().state != "dead" {
                        // Mort détectée mais l'exit pas encore propagé :
                        // laisser dead arriver plutôt qu'un « error »
                        // fantôme — et libérer busy pour ne pas figer
                        // la file si le drain post-respawn repart.
                        self.busy.store(false, Ordering::SeqCst);
                    }
                    break;
                }
            }
            // Entre deux tours : poser un rename ACP différé pendant
            // celui qui vient de finir — envoyé pendant le RPC il
            // pouvait avorter le tour en silence (#183). Idempotent
            // (dernier titre seul est envoyé). Même fenêtre pour le
            // rejeu d'options par-modèle armé par une dérive de
            // modèle annoncée en cours de tour (#496) — en spawn
            // détaché : l'await fermerait un cycle de futures Send
            // via send_prompt (voir spawn_config_replay_flush).
            self.flush_pending_rename().await;
            self.spawn_config_replay_flush();
        }
        // Fin de drain (file vide, break erreur, retenue) : dernier
        // point ordonné avant le prochain prompt — le RPC échoue en
        // silence si l'agent est mort (toléré).
        self.flush_pending_rename().await;
        self.spawn_config_replay_flush();
        self.runner_active.store(false, Ordering::SeqCst);
        // File vide mais busy retenu par la sortie sur break (purge
        // externe pendant la retenue) : sans ce reconciliage le prochain
        // enqueue voit already==true et ne draine jamais (#525 revue r5).
        self.release_idle_busy();
        // Fenêtre de sortie : un push arrivé pendant qu'on rendait le flag
        // (son spawn_drain a pu heurter le CAS et repartir sans livrer) —
        // relancer si des items livrables attendent. Les sorties sur
        // retenue (compact, spawn en vol, agent mort, /compact en attente
        // de fin de tous les prompts en vol) n'entrent pas ici : busy
        // resté vrai, le relais appartient à end_compact, au hook
        // post-spawn ou au dernier prompt_rpc.
        if self.accepting_prompts()
            && self.compacting.lock().unwrap().is_none()
            && self.error_hold.lock().unwrap().is_none()
            && !self.compact_delivery_wait()
            && !self.prompt_queue.lock().unwrap().is_empty()
        {
            self.spawn_drain();
        }
    }

    /// session/prompt + état working/idle partagé entre le runner et les
    /// prompts steer concurrents (idle seulement quand plus rien ne vole).
    /// `steer` = livraison effective d'un steer (SteerDelivery) : la
    /// bulle est journalisée et steer_pending soldé à l'ÉCRITURE de la
    /// requête sur stdin (#498) — le RPC ne rend la main qu'en fin de
    /// tour pour un steer accepté, la « remise » ne peut pas attendre
    /// son Ok. `delivered` est armé à l'émission pour que l'appelant ne
    /// la reproduise pas en cas de gen mismatch et requeue en « déjà
    /// journalisé ».
    async fn prompt_rpc(&self, text: &str, steer: Option<SteerDelivery>) -> Result<Value> {
        let sid = self
            .meta_snapshot()
            .native_session_id
            .context("no native session id")?;
        // Génération au lancement du tour : si un clear a remplacé l'agent
        // pendant le RPC, ni le flush ni l'état de sortie ne doivent
        // toucher le nouveau cycle.
        let gen = self.spawn_gen.load(Ordering::SeqCst);
        // Rappel « remise effective » pour acp_request_on_written :
        // invoqué juste après l'écriture réussie sur stdin — en plein
        // tour, pas à la réponse. Garde reset : un clear/rebind a pu
        // stamper son mark sans bumper la génération — la bulle
        // appartient à l'ancienne conversation. emit_pre_flush :
        // emit() flusherait cur_text AVANT de journaliser — la bulle
        // doit précéder la réponse du steer dans le journal (#469
        // review). steer_flight_end soldé ici : le message a quitté la
        // zone de file pour la discussion — plus rien « en cours ».
        let hook = steer.map(|d| {
            let SteerDelivery {
                event,
                flight_text,
                delivered,
                settled_tx,
            } = d;
            let me = self.me.clone();
            let on_written = Box::new(move || {
                let Some(s) = me.upgrade() else { return };
                // L'entrée steer_pending est soldée ICI dans tous les
                // cas (silencieusement si le contexte a été
                // réinitialisé — émettre flusherait/journaliserait
                // dans le journal frais) : une fois `settled` résolu,
                // les continuations savent que le retrait a eu lieu et
                // ne le refont pas — exactement-une-fois même avec des
                // textes dupliqués (#498 review).
                if s.context_reset_since(gen) {
                    s.steer_flight_end_quiet(&flight_text);
                    return;
                }
                // Les chunks reçus avant l'écriture précèdent
                // chronologiquement la bulle : flush d'abord, sinon
                // ils seraient journalisés après elle (#498 review).
                s.flush_text();
                if let Some(ev) = event {
                    s.emit_pre_flush(ev);
                    delivered.store(true, Ordering::SeqCst);
                }
                s.steer_flight_end(&flight_text);
            }) as Box<dyn FnOnce() + Send>;
            WriteHook {
                on_written,
                settled: settled_tx,
            }
        });
        self.active_prompts.fetch_add(1, Ordering::SeqCst);
        if self.spawn_gen.load(Ordering::SeqCst) == gen {
            self.set_state("working");
        }
        let resp = match hook {
            Some(h) => {
                self.acp_request_on_written(
                    "session/prompt",
                    acp::session_prompt_params(&sid, text),
                    h,
                )
                .await
            }
            None => {
                self.acp_request("session/prompt", acp::session_prompt_params(&sid, text))
                    .await
            }
        };
        // L'agent répond « Session not found » : sa session native a
        // disparu (store vidé, GC interne) — la liaison est morte pour
        // de bon et le process restant ne peut plus rien servir pour
        // cette session. Le tuer plutôt que de laisser un vivant sans
        // contexte : is_alive() resterait vrai → resume répondrait
        // « already » et chaque envoi retomberait sur la même erreur,
        // session coincée à vie (même impasse qu'un handshake raté).
        let binding_dead = matches!(&resp, Err(e) if session_binding_lost(&format!("{e:#}")));
        if self.spawn_gen.load(Ordering::SeqCst) == gen {
            self.flush_text();
            if self.active_prompts.fetch_sub(1, Ordering::SeqCst) == 1 {
                // Plus aucun tour en vol : les tool calls « en vol »
                // d'un agent mort en pleine requête ne doivent pas
                // survivre — le watchdog ne lirait plus qu'une
                // attente fantôme au tour suivant. Exception (#585) :
                // avec agent_bg_active, un outil sidechain peut
                // légitimement survivre au prompt principal — sa
                // purge le rendrait invisible au watchdog (nudge /
                // cancel / respawn pendant un long build, review
                // #652 r8). Seuls les call ids marqués sidechain
                // sont conservés ; les fantômes du tour soldé partent.
                if self.agent_bg_active.load(Ordering::SeqCst) {
                    let bg = self.tool_inflight_bg.lock().unwrap().clone();
                    self.tool_inflight
                        .lock()
                        .unwrap()
                        .retain(|id, _| bg.contains(id));
                } else {
                    self.tool_inflight.lock().unwrap().clear();
                }
                if self.compacting.lock().unwrap().is_some()
                    || self.agent_compacting.load(Ordering::SeqCst)
                {
                    // Le /compact a rendu la main mais la compaction tourne
                    // encore côté agent — l'état reste visible jusqu'au
                    // signal de fin (la retenue garde les envois en file).
                    // Idem pour une compaction native en vol (#525) :
                    // la fin du tour ne doit pas la masquer.
                    self.set_state("compacting");
                } else if !binding_dead && !self.error_held() && !self.agent_dead() {
                    // Pas de re-départ idle : le kill ci-dessous va
                    // poser dead via on_agent_exit — un « idle »
                    // posé ici le recouvrirait selon l'ordre. Même
                    // garde pour la retenue d'erreur : un steer en vol
                    // qui finit après hold_error ne doit pas redescendre
                    // l'état « error » à « idle ». Backend mort
                    // (agent_dead, #518) : la notice a posé « error »
                    // — un « idle » laisserait la session affichée
                    // saine alors que plus rien ne peut être livré.
                    // Sauf activité background signalée (#585) : le
                    // prompt est soldé mais le sidechain / le tour
                    // autonome travaille encore — agent_bg_active
                    // garde « working » jusqu'au agent_activity
                    // false de l'adaptateur. La lecture du drapeau
                    // et la transition sont atomiques sous meta
                    // (settle_bg_end, review #652 r4).
                    self.settle_bg_end(None);
                }
                // Dernier prompt en vol terminé — point sûr pour un
                // rename différé (le drain pouvait être fini depuis
                // longtemps : un steer peut être le dernier à rendre
                // la main, #183) et pour le rejeu d'options
                // par-modèle armé par une dérive de modèle (#496 —
                // spawn détaché, voir spawn_config_replay_flush).
                self.flush_pending_rename().await;
                self.spawn_config_replay_flush();
                // Relais file : un /compact en tête attendait
                // active_prompts == 0 (#461) — si le runner était
                // sorti entre-temps, c'est maintenant qu'il peut
                // partir. no-op tant qu'un runner vit (CAS).
                self.spawn_drain();
                // Fin de tour : la sonde consommation provider
                // (#520) relit le store en FORCE — la dernière
                // écriture peut postdater le dernier usage_update et
                // le TTL post-handshake ne doit pas laisser la
                // pastille vide jusqu'au tour d'après.
                self.probe_consumption_turn_end();
            }
        } else {
            self.active_prompts.fetch_sub(1, Ordering::SeqCst);
        }
        if binding_dead {
            self.drop_dead_binding(gen).await;
        }
        resp
    }

    /// Un tour session/prompt : working → réponse → idle.
    /// Issue typée pour le runner : Ok (end_turn ou cancelled), Failed
    /// (kind classifié → retenue d'erreur), Cancelled (génération
    /// périmée — silence total, le nouveau cycle décide).
    async fn run_turn(&self, text: &str) -> TurnOutcome {
        // Un tour de l'ancien contexte tué par un clear n'émet pas son
        // "prompt failed" dans le journal frais.
        let gen = self.spawn_gen.load(Ordering::SeqCst);
        // Compteur de sorties au départ du tour — comparé à la réponse
        // pour détecter un end_turn qui n'a rien produit (#183).
        let out0 = self.turn_outputs.load(Ordering::SeqCst);
        match self.prompt_rpc(text, None).await {
            Ok(v) => {
                let sr = v.get("stopReason").and_then(Value::as_str);
                if self.spawn_gen.load(Ordering::SeqCst) != gen {
                    return TurnOutcome::Cancelled;
                }
                let produced = self.turn_outputs.load(Ordering::SeqCst) != out0;
                match sr {
                    // Annulation volontaire (cancel utilisateur) : pas
                    // une erreur — la file poursuit normalement.
                    Some("cancelled") | Some("end_turn") | None => {
                        // Succès : la trace d'erreur d'un éventuel retry
                        // rate_limit s'efface (no-op sinon).
                        self.clear_last_error();
                        // Tour soldé : un cancel watchdog éventuel a
                        // été honoré — son marque ne doit pas faire
                        // respawner un échec ultérieur sans rapport.
                        self.watch.lock().unwrap().cancel_sent = false;
                        // Aucune sortie pendant le tour : un RPC annexe
                        // en plein vol (session/rename) pouvait avorter
                        // la réponse sans bruit — end_turn propre et
                        // avortement silencieux sinon indistinguables
                        // (#183). Tracer pour que l'œil comprenne la
                        // soudaine inactivité.
                        if self.turn_outputs.load(Ordering::SeqCst) == out0 {
                            self.emit(EventKind::sys(
                                "turn_no_output",
                                serde_json::json!({ "reason": sr.unwrap_or("?") }),
                                format!(
                                    "turn ended with no output (stopReason: {})",
                                    sr.unwrap_or("?")
                                ),
                            ));
                        }
                        TurnOutcome::Ok
                    }
                    Some(sr) => {
                        self.emit(EventKind::sys(
                            "turn_ended",
                            serde_json::json!({ "reason": sr }),
                            format!("turn ended: {sr}"),
                        ));
                        TurnOutcome::Failed {
                            kind: "other",
                            msg: format!("stopReason: {sr}"),
                            produced,
                        }
                    }
                }
            }
            Err(e) => {
                if self.spawn_gen.load(Ordering::SeqCst) != gen {
                    return TurnOutcome::Cancelled;
                }
                let msg = format!("{e}");
                self.emit(EventKind::Error {
                    message: format!("prompt failed: {msg}"),
                });
                TurnOutcome::Failed {
                    kind: self.classify_turn_error(&msg),
                    msg,
                    produced: self.turn_outputs.load(Ordering::SeqCst) != out0,
                }
            }
        }
    }

    /// Vide la file (Stop : annule aussi le tour en cours).
    /// Renvoie le nombre d'entrées retirées — `queue_clear` l'expose
    /// au client, `cancel` l'ignore. Le tour en cours n'est jamais
    /// touché : seules les entrées en attente sont drainées.
    pub fn clear_queue(&self) -> usize {
        let n = self.prompt_queue.lock().unwrap().drain(..).count();
        if n > 0 {
            self.emit_queue_changed();
            self.emit(EventKind::sys(
                "queue_cancelled",
                serde_json::json!({ "n": n }),
                format!("{n} queued message(s) cancelled"),
            ));
        }
        n
    }

    /// Contenu de la file dans l'ordre d'envoi (textes seuls) +
    /// drapeau de troncature par entrée — affichage seul (réponses
    /// RPC) : chaque texte plafonné et le total borné pour rester sous
    /// le cap de frame (#429 — la file est sans limite et un prompt
    /// peut approcher 64 Kio : deux messages massifs cassaient
    /// queue_list/session_info). Budgets en OCTETS SÉRISÉS (jsonutil)
    /// : l'échappement JSON des " / \ / contrôles peut gonfler ~6×.
    /// Un snapshot tronqué reste index-aligné sur la tête de file —
    /// queue_edit n'adresse que les index affichés. Le client se sert
    /// des drapeaux pour savoir quelles entrées exigent un `queue_get`
    /// avant édition/copie (l'aperçu tronqué détruirait la fin du
    /// message s'il était renvoyé tel quel à queue_edit) ;
    /// `queue_entry_page` relit le texte intégral pour ça.
    #[cfg(test)]
    pub fn queue_snapshot_flagged(&self) -> (Vec<String>, Vec<bool>) {
        let q = self.prompt_queue.lock().unwrap();
        budgeted_previews(q.iter().map(|i| &i.text), &mut 0)
    }

    /// Snapshot combiné file + steers en vol pour les réponses RPC :
    /// UN SEUL budget ~40 Kio sérialisés partagé entre les deux
    /// collections — steers D'ABORD (rares, transitoires :
    /// « injection en cours » doit rester visible même sous une
    /// grosse file), puis la file avec le reste — toujours un
    /// préfixe index-aligné pour queue_edit. Deux budgets séparés
    /// laissaient queue_list/session_info/send dépasser
    /// MAX_FRAME_BYTES quand file et steers étaient tous deux
    /// garnis (#469 review).
    pub fn queue_snapshot_full(&self) -> (Vec<String>, Vec<bool>, Vec<String>) {
        let q = self.prompt_queue.lock().unwrap();
        let p = self.steer_pending.lock().unwrap();
        let mut used = 0usize;
        let (steer_pending, _) = budgeted_previews(p.iter(), &mut used);
        let (queue, queue_trunc) = budgeted_previews(q.iter().map(|i| &i.text), &mut used);
        (queue, queue_trunc, steer_pending)
    }

    /// Steer en vol : le texte entre dans la zone de file
    /// (« injection en cours ») — jamais de bulle user tant que la
    /// requête session/prompt concurrent n'est pas écrite sur stdin
    /// (remise effective, #498) ; le refus la remet en file.
    fn steer_flight_begin(&self, text: &str) {
        self.steer_pending.lock().unwrap().push(text.to_string());
        self.emit_queue_changed();
    }

    /// Retrait d'une occurrence SANS queue_changed — réservé au hook
    /// d'écriture sur un contexte réinitialisé : émettre passerait par
    /// emit() qui flusherait cur_text et journaliserait dans le
    /// journal frais (#498 review).
    fn steer_flight_end_quiet(&self, text: &str) {
        let mut p = self.steer_pending.lock().unwrap();
        if let Some(i) = p.iter().position(|t| t == text) {
            p.remove(i);
        }
    }

    /// Résolution d'un steer en vol — un retrait par occurrence
    /// (doublons stricts possibles : le compte doit rester juste).
    fn steer_flight_end(&self, text: &str) {
        let removed = {
            let mut p = self.steer_pending.lock().unwrap();
            p.iter().position(|t| t == text).map(|i| p.remove(i))
        };
        if removed.is_some() {
            self.emit_queue_changed();
        }
    }

    /// Stampte la génération courante comme « contexte réinitialisé »
    /// pour les steers en vol — appelé par clear_context (/clear) et
    /// par le rebind vers une autre session native (journal reset) :
    /// les steers capturés avant appartiennent à l'ancien contexte et
    /// sont abandonnés plutôt que journalisés dans le journal frais ou
    /// remis en file sans sémantique (#469 review).
    pub fn note_context_reset(&self) {
        self.context_reset_mark
            .store(self.spawn_gen.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// Un reset de contexte (clear ou rebind) a-t-il été initié
    /// couvrant la génération `gen` ? Les steers capturés à
    /// gen ≤ mark appartiennent à l'ancien contexte et sont abandonnés
    /// (la file est de toute façon vidée par /clear ; pour un rebind
    /// le journal repart à zéro — journaliser le steer y serait un
    /// mensonge). Les respawns à contexte préservé — sleep, override
    /// catalogue, kill — ne stampe pas le mark → remise en file
    /// honnête, jamais de perte silencieuse (#469 review).
    fn context_reset_since(&self, gen: u64) -> bool {
        self.context_reset_mark.load(Ordering::SeqCst) >= gen
    }

    /// Issue d'un steer de `send_prompt` interrompu par un
    /// kill_for_respawn : `res` = None si la tâche a été supplantée
    /// avant même le session/prompt, Some(verdict) sinon ;
    /// `journaled` = prompt_rpc a déjà émis le user_message à la
    /// remise (écriture stdin, #498) — ne pas le reproduire.
    /// - reset de contexte (clear ou rebind) : abandon — le message
    ///   appartenait à l'ancien contexte (file vidée par /clear,
    ///   journal réinitialisé par rebind) ;
    /// - Ok : remise établie → user_message déjà journalisé à
    ///   l'écriture si le RPC est parti (sauf reset : journal déjà
    ///   réinitialisé, le check ci-dessus a filtré) ;
    /// - jamais parti ou Err : remise en file — UserJournaled si la
    ///   bulle est déjà au journal (#498), User sinon ; sysline
    ///   honnête, jamais de perte.
    ///
    /// `write_missed` = la ligne n'est jamais partie → le hook
    /// d'écriture n'a pas soldé steer_pending, ce resolver le fait —
    /// sinon le hook l'a déjà fait et un second retrait volerait
    /// l'occurrence d'un steer jumeau au même texte (#498 review).
    async fn resolve_superseded_steer(
        &self,
        text: &str,
        res: Option<Result<Value>>,
        gen: u64,
        journaled: bool,
        write_missed: bool,
    ) {
        if write_missed {
            self.steer_flight_end(text);
        }
        if self.context_reset_since(gen) {
            return;
        }
        match res {
            Some(Ok(_)) => {
                if !journaled {
                    self.emit(EventKind::UserMessage {
                        text: text.to_string(),
                        steer: true,
                        origin: None,
                        spawn_prompt: false,
                    });
                }
            }
            other => {
                let why = match other {
                    Some(Err(e)) => format!("{e}"),
                    _ => "agent replaced".to_string(),
                };
                self.emit(EventKind::sys(
                    "steer_refused",
                    serde_json::json!({ "err": why, "src": "user" }),
                    format!("steer interrupted ({why}) — message queued"),
                ));
                // Bulle déjà journalisée à la remise (écriture sur
                // stdin, #498) ? UserJournaled : le drain livre sans
                // la réémettre — jamais de doublon.
                let src = if journaled {
                    PromptSrc::UserJournaled
                } else {
                    PromptSrc::User
                };
                let already = self.enqueue_prompt(text, false, src);
                if !already {
                    self.drain_queue().await;
                }
            }
        }
    }

    /// Même arbitrage que `resolve_superseded_steer` pour un steer de
    /// `send_peer_message` interrompu par kill/respawn : reset de
    /// contexte → abandon ; Ok → PeerMessage si prompt_rpc ne l'a pas
    /// déjà émis (`delivered`, à l'écriture stdin #498) et que la
    /// métadonnées n'est pas déjà journalisée ; jamais parti ou Err →
    /// remise en file avec ses métadonnées pair (`journaled` posé si
    /// la bulle est déjà au journal — le drain ne la réémet pas,
    /// #472 review, #498). `write_missed` : ligne jamais partie → le
    /// hook n'a pas soldé steer_pending, ce resolver le fait.
    async fn resolve_superseded_peer_steer(
        &self,
        text: &str,
        peer: Option<PeerDelivery>,
        res: Option<Result<Value>>,
        gen: u64,
        delivered: bool,
        write_missed: bool,
    ) {
        if write_missed {
            self.steer_flight_end(text);
        }
        let peer_from = peer
            .as_ref()
            .map(|p| (p.sender_session().to_string(), p.sent_at()));
        if self.context_reset_since(gen) {
            if let Some((f, t)) = &peer_from {
                self.peer_steer_end(f, *t);
            }
            return;
        }
        match res {
            Some(Ok(_)) => {
                if let Some(p) = &peer {
                    if !delivered && !p.journaled() {
                        self.emit(p.event(text));
                    }
                }
                if let Some((f, t)) = &peer_from {
                    self.peer_steer_end(f, *t);
                }
            }
            other => {
                let why = match other {
                    Some(Err(e)) => format!("{e}"),
                    _ => "agent replaced".to_string(),
                };
                self.emit(EventKind::sys(
                    "steer_refused",
                    serde_json::json!({ "err": why, "src": "peer" }),
                    format!("steer interrupted ({why}) — message queued"),
                ));
                if self.is_waking() {
                    self.arm_wake_pending();
                }
                // Bulle déjà journalisée à la remise (écriture sur
                // stdin, #498) ? peer.journaled posé : le drain livre
                // sans réémettre le PeerMessage — jamais de doublon.
                let peer = peer.map(|mut p| {
                    if delivered {
                        p.mark_journaled();
                    }
                    p
                });
                let already = self.enqueue_queued_prompt(
                    QueuedPrompt {
                        text: text.to_string(),
                        src: PromptSrc::Peer,
                        peer,
                    },
                    false,
                );
                if !already {
                    self.drain_queue().await;
                }
                // Solder la trace steer APRÈS la remise en file : pas
                // de fenêtre où le message n'est ni en vol ni en file
                // pour has_pending_peer_from (#472 review).
                if let Some((f, t)) = &peer_from {
                    self.peer_steer_end(f, *t);
                }
            }
        }
    }

    /// Même issue pour un steer de `steer_queued` interrompu : remise
    /// à sa position initiale avec sa provenance (src + métadonnées
    /// pair), ack « requeued » pour le RPC en vol — ou « context
    /// reset » si clear/rebind a purgé le contexte. `journaled` =
    /// prompt_rpc a déjà émis l'event d'envoi à la remise (user_message
    /// ou peer_message, à l'écriture stdin #498) — ne pas le reproduire
    /// et requeuer en « déjà journalisé ». `write_missed` : ligne
    /// jamais partie → le hook n'a pas soldé steer_pending, ce
    /// resolver le fait.
    /// Ok : user_message pour src User, PeerMessage pour une entrée
    /// pair non journalisée ; Auto/service : rien (déjà tracés).
    #[allow(clippy::too_many_arguments)]
    async fn resolve_superseded_queued_steer(
        &self,
        text: &str,
        src: PromptSrc,
        peer: Option<PeerDelivery>,
        idx: usize,
        res: Option<Result<Value>>,
        gen: u64,
        journaled: bool,
        write_missed: bool,
        ack_tx: oneshot::Sender<Option<String>>,
    ) {
        if write_missed {
            self.steer_flight_end(text);
        }
        if self.context_reset_since(gen) {
            let _ = ack_tx.send(Some("context reset".into()));
            return;
        }
        match res {
            Some(Ok(_)) => {
                if !journaled {
                    if let Some(p) = &peer {
                        // `p.journaled()` : une première livraison a
                        // déjà émis ce PeerMessage (requeue
                        // rate_limit/agent mort) — ne pas le
                        // reproduire (#472 review).
                        if !p.journaled() {
                            self.emit(p.event(text));
                        }
                    } else if src == PromptSrc::User {
                        self.emit(EventKind::UserMessage {
                            text: text.to_string(),
                            steer: true,
                            origin: None,
                            spawn_prompt: false,
                        });
                    }
                }
                let _ = ack_tx.send(None);
            }
            other => {
                let why = match other {
                    Some(Err(e)) => format!("{e}"),
                    _ => "agent replaced".to_string(),
                };
                let src_tag = if peer.is_some() {
                    "peer"
                } else {
                    match src {
                        PromptSrc::User | PromptSrc::UserJournaled => "user",
                        PromptSrc::Peer => "peer",
                        PromptSrc::Auto => "auto",
                    }
                };
                self.emit(EventKind::sys(
                    "steer_requeued",
                    serde_json::json!({ "err": why, "src": src_tag }),
                    format!("steer interrupted ({why}) — message put back in queue"),
                ));
                // Même arm que enqueue_prompt : remise en file pendant
                // un réveil en vol — l'entrée doit survivre à un
                // réveil raté.
                if self.is_waking() {
                    self.arm_wake_pending();
                }
                // Bulle déjà journalisée à la remise (écriture sur
                // stdin, #498) ? src User → UserJournaled et
                // peer.journaled posé : le drain livre sans réémettre
                // — jamais de doublon.
                let (src, peer) = if journaled {
                    (
                        if src == PromptSrc::User {
                            PromptSrc::UserJournaled
                        } else {
                            src
                        },
                        peer.map(|mut p| {
                            p.mark_journaled();
                            p
                        }),
                    )
                } else {
                    (src, peer)
                };
                let was_busy = {
                    let mut q = self.prompt_queue.lock().unwrap();
                    let at = idx.min(q.len());
                    q.insert(
                        at,
                        QueuedPrompt {
                            text: text.to_string(),
                            src,
                            peer,
                        },
                    );
                    self.busy.swap(true, Ordering::SeqCst)
                };
                self.emit_queue_changed();
                // ack APRÈS la réinsertion : la file renvoyée avec
                // « requeued » contient déjà l'entrée restaurée.
                let _ = ack_tx.send(Some(why));
                if !was_busy {
                    self.drain_queue().await;
                }
            }
        }
    }

    /// Aperçus des steers en vol — même budget que la file ;
    /// affichage seul (l'entrée n'existe pas dans prompt_queue : pas
    /// d'édition, de drop ni de promote tant que le RPC n'est pas
    /// résolu). Pour les réponses RPC préférer `queue_snapshot_full`
    /// (budget partagé — ne pas recomposer deux budgets de 40 Kio).
    #[cfg(test)]
    pub fn steer_pending_snapshot(&self) -> Vec<String> {
        let p = self.steer_pending.lock().unwrap();
        budgeted_previews(p.iter(), &mut 0).0
    }

    /// Page d'une entrée de file pour `queue_get` (#429) : `queue_list`
    /// sert des aperçus bornés mais `queue_edit` attend le texte
    /// INTÉGRAL — le client pagine par `offset` (octet du texte source,
    /// recalé sur frontière UTF-8) jusqu'à `next_offset = None`.
    /// Réponse : (texte de la page, prochain offset, taille totale).
    pub fn queue_entry_page(
        &self,
        index: usize,
        offset: usize,
    ) -> Option<(String, Option<usize>, usize)> {
        const PAGE: usize = 32 * 1024; // octets sérialisés JSON
        let q = self.prompt_queue.lock().unwrap();
        let item = q.get(index)?;
        let text = &item.text;
        let total = text.len();
        let mut start = offset.min(total);
        while start < total && !text.is_char_boundary(start) {
            start += 1;
        }
        // Coût = guillemets + chars échappés — jamais de débordement
        // de frame même sur un texte rempli de caractères de contrôle.
        let mut cost = 2;
        let mut end = start;
        for (i, c) in text[start..].char_indices() {
            let w = crate::jsonutil::json_char_width(c);
            if cost + w > PAGE {
                break;
            }
            cost += w;
            end = start + i + c.len_utf8();
        }
        if end == start {
            // Un char seul ne peut pas dépasser PAGE (max 6 o) — garde
            // anti-boucle infinie si l'appelant repasse le même offset.
            if let Some(c) = text[start..].chars().next() {
                end = start + c.len_utf8();
            }
        }
        let next = (end < total).then_some(end);
        Some((text[start..end].to_string(), next, total))
    }

    pub fn queue_edit(&self, idx: usize, text: &str) -> bool {
        let ok = {
            let mut q = self.prompt_queue.lock().unwrap();
            if let Some(slot) = q.get_mut(idx) {
                slot.text = text.to_string();
                // Le texte livré différera du user_message déjà journalisé
                // (steer refusé) : le drain réémettra la version finale.
                if slot.src == PromptSrc::UserJournaled {
                    slot.src = PromptSrc::User;
                }
                // Idem pour un pair requeué après une première
                // livraison : l'event portera le texte édité.
                if let Some(p) = slot.peer.as_mut() {
                    p.journaled = false;
                }
                true
            } else {
                false
            }
        };
        if ok {
            self.emit_queue_changed();
        }
        ok
    }

    pub fn queue_remove(&self, idx: usize) -> bool {
        let ok = self.prompt_queue.lock().unwrap().remove(idx).is_some();
        if ok {
            self.emit_queue_changed();
        }
        ok
    }

    /// Passe en tête de file — combiné au cancel serveur = envoi forcé
    /// (contrairement à clear_queue, le reste de la file est préservé).
    pub fn queue_promote(&self, idx: usize) -> bool {
        let ok = {
            let mut q = self.prompt_queue.lock().unwrap();
            match q.remove(idx) {
                Some(t) => {
                    q.push_front(t);
                    true
                }
                None => false,
            }
        };
        if ok {
            self.emit_queue_changed();
        }
        ok
    }

    /// Promotion « steer » d'une entrée de file : la retire puis tente
    /// un session/prompt concurrent dans le tour en cours — même
    /// mécanique que le steer de send_prompt, SANS annuler le tour
    /// (≠ queue_promote + cancel). Refus → l'entrée est remise à sa
    /// position initiale, jamais perdue ni dupliquée. Les retenues du
    /// drain s'appliquent : compact en cours = interdit (Held),
    /// agent pas prêt = Held (le handler décide du réveil), session
    /// sans tour = remise en tête + drain (livraison normale directe).
    pub async fn steer_queued(&self, idx: usize) -> SteerOutcome {
        // Retenue compact prioritaire : un prompt injecté pendant le
        // compact l'annulerait côté agent — la file reste inchangée.
        if self.compacting.lock().unwrap().is_some() {
            return SteerOutcome::Held("compact");
        }
        // Retenue d'erreur : pas de tour en cours à « steer » — le
        // steer injecterait un session/prompt direct malgré le hold.
        if self.error_held() {
            return SteerOutcome::Held("error");
        }
        // Agent pas prêt (mort, spawn/réveil en vol, endormie) : un
        // session/prompt répondrait "Session not found" — même garde
        // que send_prompt. L'entrée reste en file ; le handler traduit
        // "asleep" en réveil (spawn_wake livrera la file au retour).
        if !self.accepting_prompts() {
            let why = if self.meta_snapshot().state == "asleep" {
                "asleep"
            } else if self.is_waking() {
                "waking"
            } else if self.is_spawning() {
                "spawning"
            } else {
                "not_ready"
            };
            return SteerOutcome::Held(why);
        }
        // Pop sous le lock : une entrée retirée ici ne peut pas être
        // livrée en double par le runner (le drain repart d'un push ou
        // du re-queue explicite ci-dessous). /compact occupé : Held AVANT
        // le retrait — jamais steer-injecté (#461), file strictement
        // inchangée (pas de trou FIFO ni d'orphelin si le runner sort
        // entre la lecture et la réinsertion).
        let item = {
            let mut q = self.prompt_queue.lock().unwrap();
            if self.busy.load(Ordering::SeqCst) && q.get(idx).is_some_and(item_is_compact) {
                return SteerOutcome::Held("busy");
            }
            match q.remove(idx) {
                Some(e) => e,
                None => return SteerOutcome::Gone,
            }
        };
        self.emit_queue_changed();
        let QueuedPrompt { text, src, peer } = item;
        // Session libre (busy faux ⇒ file vide et aucun tour) : le steer
        // n'a pas d'objet — remise en file et drain relancé = livraison
        // immédiate par le chemin normal.
        if !self.busy.load(Ordering::SeqCst) {
            // Même arm que enqueue_prompt : remise en file pendant un
            // réveil en vol — l'entrée doit survivre à un réveil raté.
            if self.is_waking() {
                self.arm_wake_pending();
            }
            {
                let mut q = self.prompt_queue.lock().unwrap();
                let at = idx.min(q.len());
                q.insert(at, QueuedPrompt { text, src, peer });
                // Même invariant que enqueue_prompt : file non vide ⇒
                // busy posé sous le lock de la file.
                self.busy.store(true, Ordering::SeqCst);
            }
            self.emit_queue_changed();
            self.spawn_drain();
            return SteerOutcome::Sent;
        }
        // Compact armé entre le premier check et le pop (le runner vient
        // de livrer un /compact) : la retenue prime — remise à sa place.
        if self.compacting.lock().unwrap().is_some() {
            // Parité enqueue_prompt : réveil en vol → arm pour que la
            // tâche propriétaire enchaîne un réveil si la session
            // retourne « asleep » avec la file non vide.
            if self.is_waking() {
                self.arm_wake_pending();
            }
            let mut q = self.prompt_queue.lock().unwrap();
            let at = idx.min(q.len());
            q.insert(at, QueuedPrompt { text, src, peer });
            drop(q);
            self.emit_queue_changed();
            return SteerOutcome::Held("compact");
        }
        // /compact ne peut pas être steer-injecté : l'agent ne compacte
        // pas pendant un tour — le refus serait textuel (jamais d'erreur
        // RPC) et la retenue armée deviendrait fantôme (#461). File
        // quasi toujours déjà filtrée AVANT le pop ci-dessus — cette
        // branche ne couvre que la fenêtre où busy a basculé entre les
        // deux lectures : remise à sa place avec l'invariant des
        // branches voisines (busy.swap sous le lock + drain si le
        // runner était déjà parti), puis Held.
        if peer.is_none() && is_compact_cmd(&text) {
            if self.is_waking() {
                self.arm_wake_pending();
            }
            let was_busy = {
                let mut q = self.prompt_queue.lock().unwrap();
                let at = idx.min(q.len());
                q.insert(at, QueuedPrompt { text, src, peer });
                self.busy.swap(true, Ordering::SeqCst)
            };
            self.emit_queue_changed();
            if !was_busy {
                self.spawn_drain();
            }
            return SteerOutcome::Held("busy");
        }
        // Génération capturée AVANT le spawn : une tâche schedulée après
        // un clear est périmée d'emblée (comme le steer de send_prompt).
        let gen = self.spawn_gen.load(Ordering::SeqCst);
        let me = self.me.clone();
        // Verdict rapide remonté au RPC : l'agent répond vite à un steer
        // refusé → le client reçoit « requeued » sans attendre le refresh.
        // Un steer accepté, lui, tient le RPC jusqu'à la fin du tour —
        // au-delà d'un court budget la réponse reste « steer » optimiste
        // (un refus tardif retombe en file + event système).
        let (ack_tx, ack_rx) = oneshot::channel::<Option<String>>();
        // « Injection en cours » posée AVANT le spawn : la réponse
        // queue_steer porte steer_pending de façon déterministe — la
        // tâche soldera l'entrée via resolve_superseded_queued_steer
        // si le gen est déjà périmé. User → user_message steer
        // journalisé à la remise (écriture stdin, #498) ; pair →
        // PeerMessage à la remise effective (#472/#498) ;
        // Auto/service : déjà tracés par leur émetteur.
        self.steer_flight_begin(&text);
        tokio::spawn(async move {
            let Some(s) = me.upgrade() else { return };
            if s.spawn_gen.load(Ordering::SeqCst) != gen {
                // Kill entre la promotion et la tâche : jamais remis
                // à l'agent — resolve_superseded_queued tranche clear
                // (abandon) vs respawn préservé (remise en file) et
                // répond à l'ack (sinon le RPC attendrait le timeout).
                s.resolve_superseded_queued_steer(
                    &text, src, peer, idx, None, gen, false, true, ack_tx,
                )
                .await;
                return;
            }
            s.emit(EventKind::sys(
                "promoted_steer",
                serde_json::json!({}),
                "queued message promoted to steer by the user",
            ));
            // Même levée du garde compact que le drain : un message
            // utilisateur remis à l'agent est une reprise en main.
            if matches!(src, PromptSrc::User | PromptSrc::UserJournaled) {
                s.note_user_turn();
                // Même raison que le steer de send_prompt : l'ancre
                // anti-doublon ne doit pas dater du tour précédent
                // pendant que le user_message attend sa remise
                // (#469 review).
                s.reset_text_anchor();
            }
            // Idem pour un PeerMessage promu en steer : il ouvre un
            // nouveau cycle comme un user_message — le PeerMessage
            // n'est pas encore journalisé quand le RPC part (#472).
            if peer.is_some() {
                s.reset_text_anchor();
            }
            // src User → user_message steer journalisé à la remise
            // (écriture sur stdin, #498) avant le flush du texte
            // accumulé (bulle avant la réponse du steer — dédup client
            // alignée, #469 review) ; pair non journalisé → PeerMessage
            // à la remise effective (#472) ; UserJournaled/Auto/
            // service : déjà tracés (event None — seule la sortie de
            // steer_pending est due à l'écriture).
            // Le prompt wrappé n'est construit qu'ici — la file
            // gardait le texte brut éditable.
            let prompt_text = peer
                .as_ref()
                .map(|p| p.wrap(&text))
                .unwrap_or_else(|| text.clone());
            let delivered = Arc::new(AtomicBool::new(false));
            let (settled_tx, settled_rx) = oneshot::channel();
            let delivery = SteerDelivery {
                event: if src == PromptSrc::User {
                    Some(EventKind::UserMessage {
                        text: text.clone(),
                        steer: true,
                        origin: None,
                        spawn_prompt: false,
                    })
                } else {
                    peer.as_ref()
                        .filter(|p| !p.journaled())
                        .map(|p| p.event(&text))
                },
                flight_text: text.clone(),
                delivered: delivered.clone(),
                settled_tx,
            };
            // Même trace « steer pair en vol » que send_peer_inner :
            // le PeerMessage n'existe pas encore dans le journal (#472).
            let peer_from = peer
                .as_ref()
                .map(|p| (p.sender_session().to_string(), p.sent_at()));
            if let Some((f, t)) = &peer_from {
                s.peer_steer_begin(f, *t);
            }
            let res = s.prompt_rpc(&prompt_text, Some(delivery)).await;
            // Sort de l'écriture stdin tranché — delivered fait foi
            // pour les arbitrages ; write_missed = ligne jamais partie
            // → le hook n'a pas soldé steer_pending (#498 review).
            let write_missed = settled_rx.await.is_err();
            match res {
                Ok(res) => {
                    // Kill pendant le RPC : Ok = remis à l'agent avant
                    // la mort — resolve_superseded_queued journalise
                    // (hors clear, si prompt_rpc ne l'a pas fait) ou
                    // remet en file, et répond à l'ack.
                    if s.spawn_gen.load(Ordering::SeqCst) != gen {
                        s.resolve_superseded_queued_steer(
                            &text,
                            src,
                            peer,
                            idx,
                            Some(Ok(res)),
                            gen,
                            delivered.load(Ordering::SeqCst),
                            write_missed,
                            ack_tx,
                        )
                        .await;
                        if let Some(f) = &peer_from {
                            s.peer_steer_end(&f.0, f.1);
                        }
                        return;
                    }
                    // Remise établie : la bulle a été journalisée à
                    // l'écriture (stdin) — ici on solde « en cours »
                    // si l'écriture ne l'a pas déjà fait et on accuse
                    // réception. Garde reset :
                    // un clear/rebind sans bump de génération (agent
                    // mort) a supprimé la bulle — le message appartient
                    // à l'ancienne conversation, accuser « context
                    // reset » plutôt que « livré » (#469 review).
                    if write_missed {
                        s.steer_flight_end(&text);
                    }
                    if let Some(f) = &peer_from {
                        s.peer_steer_end(&f.0, f.1);
                    }
                    if s.context_reset_since(gen) {
                        let _ = ack_tx.send(Some("context reset".into()));
                    } else {
                        let _ = ack_tx.send(None);
                    }
                }
                Err(e) => {
                    // Kill pendant le RPC : reset de contexte →
                    // abandon ; respawn préservé → remise en file +
                    // ack — jamais de perte silencieuse (#469 review).
                    // resolve_superseded_queued_steer solde aussi
                    // steer_pending.
                    if s.spawn_gen.load(Ordering::SeqCst) != gen {
                        s.resolve_superseded_queued_steer(
                            &text,
                            src,
                            peer,
                            idx,
                            Some(Err(e)),
                            gen,
                            delivered.load(Ordering::SeqCst),
                            write_missed,
                            ack_tx,
                        )
                        .await;
                        if let Some(f) = &peer_from {
                            s.peer_steer_end(&f.0, f.1);
                        }
                        return;
                    }
                    if write_missed {
                        s.steer_flight_end(&text);
                    }
                    // Même garde que le steer de send_prompt : reset
                    // de contexte sans bump de génération → abandon,
                    // pas de remise en file dans le nouveau contexte.
                    if s.context_reset_since(gen) {
                        if let Some(f) = &peer_from {
                            s.peer_steer_end(&f.0, f.1);
                        }
                        let _ = ack_tx.send(Some("context reset".into()));
                        return;
                    }
                    let src_tag = if peer.is_some() {
                        "peer"
                    } else {
                        match src {
                            PromptSrc::User | PromptSrc::UserJournaled => "user",
                            PromptSrc::Peer => "peer",
                            PromptSrc::Auto => "auto",
                        }
                    };
                    s.emit(EventKind::sys(
                        "steer_requeued",
                        serde_json::json!({ "err": format!("{e}"), "src": src_tag }),
                        format!("steer refused ({e}) — message put back in queue"),
                    ));
                    // Bulle déjà journalisée à la remise (écriture
                    // sur stdin, #498) ? src User → UserJournaled et
                    // peer.journaled posé : le drain livre sans
                    // réémettre — la sysline steer_requeued documente
                    // le refus. Sinon src inchangé : le drain
                    // journalisera à la livraison effective.
                    // Même arm que enqueue_prompt : remise en file
                    // pendant un réveil en vol — l'entrée doit survivre
                    // à un réveil raté.
                    if s.is_waking() {
                        s.arm_wake_pending();
                    }
                    let (src2, peer2) = if delivered.load(Ordering::SeqCst) {
                        (
                            if src == PromptSrc::User {
                                PromptSrc::UserJournaled
                            } else {
                                src
                            },
                            peer.map(|mut p| {
                                p.mark_journaled();
                                p
                            }),
                        )
                    } else {
                        (src, peer)
                    };
                    // Remise à la position initiale — busy.swap sous le
                    // lock de la file, sérialisé avec le pop du runner.
                    let was_busy = {
                        let mut q = s.prompt_queue.lock().unwrap();
                        let at = idx.min(q.len());
                        q.insert(
                            at,
                            QueuedPrompt {
                                text: text.clone(),
                                src: src2,
                                peer: peer2,
                            },
                        );
                        s.busy.swap(true, Ordering::SeqCst)
                    };
                    s.emit_queue_changed();
                    // La remise en file couvre déjà la détection
                    // « pair en attente » — solder la trace steer.
                    if let Some(f) = &peer_from {
                        s.peer_steer_end(&f.0, f.1);
                    }
                    // ack APRÈS la réinsertion : la file renvoyée avec
                    // « requeued » contient déjà l'entrée restaurée.
                    let _ = ack_tx.send(Some(format!("{e}")));
                    // busy vrai peut survivre sans runner (le drain
                    // s'arrête sur une retenue en conservant busy) —
                    // le « runner déjà là » supposé par was_busy est
                    // alors faux → drain explicite pour ne pas
                    // orpheliner l'entrée remise.
                    if !was_busy {
                        s.drain_queue().await;
                    }
                }
            }
        });
        match tokio::time::timeout(std::time::Duration::from_secs(2), ack_rx).await {
            Ok(Ok(Some(e))) => SteerOutcome::Requeued(e),
            // Accepté et terminé vite, timeout (toujours en vol) ou
            // tâche morte : dans tous les cas l'entrée n'est plus en
            // file — le client la reverrait via un refus tardif.
            _ => SteerOutcome::Steer,
        }
    }

    pub async fn cancel(&self) -> Result<()> {
        let res = match self.meta_snapshot().native_session_id {
            Some(sid) => self.write_line(&acp::notification(
                "session/cancel",
                acp::session_cancel_params(&sid),
            )),
            None => Err(anyhow::anyhow!("no native session id")),
        };
        // Un cancel utilisateur met aussi fin à la retenue compact —
        // après la notification (ordre réseau) mais même si elle a
        // échoué (agent mort : la retenue ne survivrait qu'au timeout).
        // Le drain relancé livre les messages encore en file (le Stop
        // serveur les a vidés, le promote les garde).
        self.end_compact("cancelled", true);
        res
    }

    /// Répond à une permission ou question pending.
    pub fn respond(
        &self,
        request_id: &str,
        option_id: Option<&str>,
        answer: Option<&Value>,
    ) -> Result<()> {
        let pending = self.pending_agent.lock().unwrap().remove(request_id);
        match pending {
            Some(PendingAgent::Permission { acp_id }) => {
                self.write_line(&acp::response(&acp_id, acp::permission_response(option_id)))?;
                self.emit(EventKind::PermissionResolved {
                    request_id: request_id.into(),
                    outcome: option_id
                        .map(|o| format!("selected:{o}"))
                        .unwrap_or_else(|| "cancelled".into()),
                });
                self.set_state("working");
                Ok(())
            }
            Some(PendingAgent::Question { acp_id }) => {
                self.write_line(&acp::response(&acp_id, acp::elicitation_response(answer)))?;
                self.emit(EventKind::QuestionResolved {
                    request_id: request_id.into(),
                    answer: answer.cloned().unwrap_or(Value::Null),
                });
                self.set_state("working");
                Ok(())
            }
            None => bail!("no pending request {request_id}"),
        }
    }

    /// Liste les demandes en attente (pour reconnect / UI).
    pub fn pending_requests(&self) -> Vec<String> {
        self.pending_agent.lock().unwrap().keys().cloned().collect()
    }
}

/// L'agent répond que l'id de session native n'existe plus chez lui
/// (« Session not found », « unknown session », « no such session »…) :
/// la liaison démon↔agent est définitivement morte. Phrases complètes
/// où « session » est le sujet du marqueur — l'erreur arrive wrappée
/// « acp session/prompt: <msg> » : une conjonction « session » +
/// marqueur disjoints serait toujours vraie (le préfixe contient
/// « session ») et un « file not found » / « unknown tool » tuerait un
/// agent sain.
pub(super) fn session_binding_lost(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "session not found",
        "session is not found",
        "session was not found",
        "no such session",
        "unknown session",
        "session does not exist",
        "session doesn't exist",
        "session not exist",
        "cannot find session",
        "could not find session",
        "can not find session",
        "session introuvable",
        "session not found",
        "session inexistante",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// Issue d'un `steer_queued` — traduite par le handler en
/// {delivered, reason} pour le client.
#[derive(Debug)]
pub enum SteerOutcome {
    /// Steer lancé dans le tour courant (ou achevé sous le budget
    /// d'attente) — un refus tardif retombe en file + event système.
    Steer,
    /// Plus de tour en cours : remise en file et drain relancé —
    /// livraison normale directe.
    Sent,
    /// L'agent a refusé rapidement — entrée remise à sa position.
    Requeued(String),
    /// Livraison impossible pour l'instant — file inchangée :
    /// "compact" | "busy" (/compact non steer-injectable, #461) |
    /// "asleep" | "waking" | "spawning" | "not_ready".
    Held(&'static str),
    /// Index hors file — entrée déjà livrée ou retirée entre
    /// l'affichage et le clic.
    Gone,
}
