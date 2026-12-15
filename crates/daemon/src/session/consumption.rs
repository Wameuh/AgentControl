//! Consommation cumulée par session (#520) — « combien cette
//! conversation m'a coûté », exprimée dans l'unité native du
//! provider et affichée en pastille du header client.
//!
//! Deux sources, normalisées dans `meta.consumption`
//! (`SessionConsumption`) + event `consumption_update` (dédupliqué,
//! relu par session_info) :
//!   - le `cost`/`currency` cumulés du flux ACP `usage_update`
//!     (claude → USD équivalent-API — affiché honnêtement comme tel,
//!     ce n'est pas la facturation abonnement) ;
//!   - une sonde provider HORS flux, cadencée : devin →
//!     `~/.local/share/devin/cli/sessions.db` (metadata
//!     `total_acu_cost` / `total_credit_cost`, indexée par id natif).
//!     Champs peuplés par les plans ACU/crédits — 0 sinon : rien
//!     n'est affiché plutôt qu'une conso inventée.
//!
//! Codex : codex-acp n'expose ni coût ni crédits par session dans le
//! flux ACP (TokenCount = tokens seuls ; les credits du rate_limit
//! sont une balance COMPTE — territoire #519) → pas de pastille,
//! fallback honnête.
//!
//! Le `cost` du usage_update continue d'alimenter usage_stats (#448)
//! — ici on ne fait que le refléter dans l'état de session.

use super::*;
use proto::{EventKind, SessionConsumption};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Cadence de la sonde provider : la requête est indexée mais la base
/// devin fait ~9 Go — une lecture par session et par TTL, jamais à
/// chaque event (usage_update arrive à chaque tour).
const PROBE_TTL: Duration = Duration::from_secs(120);

/// État de la sonde de consommation : binaire agent capturé au spawn
/// (basename argv[0] — « devin » → sessions.db) + dernier passage.
#[derive(Default)]
pub(crate) struct ConsumptionProbe {
    bin: Option<String>,
    at: Option<Instant>,
    /// Nombre de lectures réellement dispatchées — observable en
    /// test pour vérifier la cadence (TTL vs forced). Gardé sous le
    /// Mutex du probe : u64 simple suffit.
    #[cfg(test)]
    reads: u64,
}

impl ConsumptionProbe {
    /// Compteur de lectures dispatchées — n'a de corps qu'en test
    /// (le champ `reads` n'existe pas en build prod).
    #[cfg(test)]
    fn note_read(&mut self) {
        self.reads += 1;
    }
    #[cfg(not(test))]
    fn note_read(&mut self) {}
}

/// Store local du CLI devin (sessions.db) — même résolution XDG que
/// `devin_quota` (credentials.toml) ; absent → sonde silencieuse.
fn devin_db_path() -> Option<PathBuf> {
    Some(crate::devin_quota::devin_data_dir()?.join("cli/sessions.db"))
}

impl Session {
    /// Mémorise le binaire agent au spawn — pilote la sonde provider
    /// (« devin » → sessions.db). Le profil peut être reconfiguré
    /// entre deux spawns : la valeur suit la commande effective.
    pub(super) fn note_agent_bin(&self, command: &[String]) {
        if let Some(bin) = command
            .first()
            .and_then(|c| Path::new(c).file_name())
            .map(|s| s.to_string_lossy().to_lowercase())
        {
            self.consumption_probe.lock().unwrap().bin = Some(bin);
        }
    }

    /// Pose la consommation de session : persistée dans meta.json et
    /// publiée en `consumption_update` — dédupliquée à l'identique.
    /// `replaying` = effet de bord méta seul (replay session/load),
    /// l'event n'est pas ré-émis (le journal porte déjà l'historique).
    fn set_consumption(&self, c: SessionConsumption, replaying: bool) {
        {
            let mut m = self.meta.lock().unwrap();
            if m.consumption.as_ref() == Some(&c) {
                return;
            }
            m.consumption = Some(c.clone());
        }
        self.save_meta();
        if !replaying {
            self.emit(EventKind::ConsumptionUpdate {
                consumption: Some(c),
            });
        }
    }

    /// Remise à zéro du cycle de consommation (#520 review) : /clear,
    /// rebind vers un autre natif, « resume --fresh », fallback
    /// session/load→new — la nouvelle conversation repart à zéro.
    /// Sans remise explicite la pastille garderait le coût de
    /// l'ancienne tant qu'aucune source ne rapporte (un plan quota
    /// ne rapporte jamais). N'émet que si une valeur était affichée.
    /// À appeler APRÈS un journal.reset pour que l'event parte dans
    /// la nouvelle numérotation.
    pub(crate) fn reset_consumption(&self) {
        // La cadence repart à chaque reset de cycle : la première
        // activité du nouveau cycle sonde immédiatement — les
        // lectures en vol de l'ancien sont neutralisées par le
        // re-check du sid natif avant écriture.
        self.consumption_probe.lock().unwrap().at = None;
        let had = {
            let mut m = self.meta.lock().unwrap();
            m.consumption.take().is_some()
        };
        if !had {
            return;
        }
        self.save_meta();
        self.emit(EventKind::ConsumptionUpdate { consumption: None });
    }

    /// Consommation rapportée par le flux ACP (`usage_update`
    /// cost/currency cumulés — claude USD). Appelée à chaque
    /// usage_update, y compris quand la jauge est inchangée (un cost
    /// peut bouger à used/size identiques).
    pub(super) fn note_acp_consumption(
        &self,
        cost: Option<&f64>,
        currency: Option<&str>,
        replaying: bool,
    ) {
        let (Some(&amount), Some(unit)) = (cost, currency) else {
            return;
        };
        if unit.is_empty() || !amount.is_finite() || amount < 0.0 {
            return;
        }
        self.set_consumption(
            SessionConsumption {
                amount,
                unit: unit.to_string(),
            },
            replaying,
        );
    }

    /// Sonde provider cadencée — appelée à chaque usage_update (au
    /// moins un par tour) et post-handshake, mais ne lit le store
    /// externe que si le TTL est écoulé. Silencieuse pour les agents
    /// sans source connue.
    pub(super) fn maybe_probe_consumption(&self, replaying: bool) {
        self.probe_consumption(replaying, false);
    }

    /// Fin de tour : lecture FORCÉE (hors TTL) — la dernière écriture
    /// du store provider peut postdater le dernier usage_update et le
    /// TTL consommé par la sonde post-handshake ne doit pas laisser
    /// la pastille vide jusqu'au tour suivant (#520 review). Une
    /// lecture par tour est le coût assumé.
    pub(super) fn probe_consumption_turn_end(&self) {
        self.probe_consumption(false, true);
    }

    fn probe_consumption(&self, replaying: bool, force: bool) {
        if replaying || self.load_active.load(Ordering::SeqCst) {
            return;
        }
        {
            let mut p = self.consumption_probe.lock().unwrap();
            if p.bin.as_deref() != Some("devin") {
                return;
            }
            if !force && p.at.is_some_and(|t| t.elapsed() < PROBE_TTL) {
                return;
            }
            p.at = Some(Instant::now());
            p.note_read();
        }
        let (Some(sid), Some(this)) = (self.meta_snapshot().native_session_id, self.me.upgrade())
        else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        // JoinHandle droppé = tâche détachée : le résultat est
        // appliqué dans le closure via set_consumption.
        drop(tokio::task::spawn_blocking(move || {
            let Some(c) = probe_devin_consumption(&sid) else {
                return;
            };
            // La sonde a pu être lancée avant un reset de cycle
            // (/clear, rebind, « resume --fresh ») : ne poser le
            // coût que si le sid natif est toujours celui lu —
            // sinon c'est le cumul de l'ANCIENNE conversation
            // réinjecté dans le nouveau cycle (#520 review).
            if this.meta_snapshot().native_session_id.as_deref() != Some(sid.as_str()) {
                return;
            }
            this.set_consumption(c, false);
        }));
    }
}

#[cfg(test)]
impl Session {
    /// Arme la sonde « devin » + sid natif factices pour les tests de
    /// cadence (session::tests) — la lecture part en spawn_blocking
    /// et rend None sur une base absente, sans effet de bord.
    pub(crate) fn arm_consumption_probe_for_test(&self, native_sid: &str) {
        self.meta.lock().unwrap().native_session_id = Some(native_sid.into());
        let mut p = self.consumption_probe.lock().unwrap();
        p.bin = Some("devin".into());
        p.at = None;
        p.reads = 0;
    }

    /// Lectures dispatchées par la sonde — assertions de cadence.
    pub(crate) fn consumption_probe_reads(&self) -> u64 {
        self.consumption_probe.lock().unwrap().reads
    }
}

/// `sessions.db` du CLI devin → `SessionConsumption` de la session
/// native. Lecture seule, requête indexée par id — jamais de scan.
/// `total_acu_cost` prioritaire (unité native des plans ACU),
/// `total_credit_cost` sinon ; 0/absent = non rapporté → None.
fn probe_devin_consumption(native_sid: &str) -> Option<SessionConsumption> {
    let path = devin_db_path()?;
    if !path.exists() {
        return None;
    }
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    conn.busy_timeout(Duration::from_millis(200)).ok()?;
    use rusqlite::OptionalExtension;
    let meta: String = conn
        .query_row(
            "SELECT metadata FROM sessions WHERE id = ?1",
            [native_sid],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()?;
    parse_devin_metadata(&meta)
}

/// `sessions.metadata` JSON → consommation. Pure — testable sans
/// sqlite. Les compteurs absents/≤0 sont traités comme « non
/// rapportés » : un plan sans facturation ACU/credits n'a tout
/// simplement rien à afficher.
fn parse_devin_metadata(meta: &str) -> Option<SessionConsumption> {
    let v: serde_json::Value = serde_json::from_str(meta).ok()?;
    let num = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_f64().or_else(|| x.as_i64().map(|i| i as f64)))
            .unwrap_or(0.0)
    };
    let (acu, credits) = (num("total_acu_cost"), num("total_credit_cost"));
    let ok = |n: f64| n.is_finite() && n > 0.0;
    if ok(acu) {
        Some(SessionConsumption {
            amount: acu,
            unit: "ACU".into(),
        })
    } else if ok(credits) {
        Some(SessionConsumption {
            amount: credits,
            unit: "credits".into(),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devin_metadata_acu_prioritaire() {
        let c = parse_devin_metadata(
            r#"{"total_acu_cost":2.34,"total_credit_cost":0,"client_meta":{}}"#,
        )
        .unwrap();
        assert_eq!(c.amount, 2.34);
        assert_eq!(c.unit, "ACU");
    }

    #[test]
    fn devin_metadata_credits_sans_acu() {
        let c = parse_devin_metadata(
            r#"{"total_acu_cost":0.0,"total_credit_cost":57,"client_meta":{}}"#,
        )
        .unwrap();
        assert_eq!(c.unit, "credits");
        assert_eq!(c.amount, 57.0);
    }

    #[test]
    fn devin_metadata_zero_rien_affiche() {
        // Plan sans facturation ACU/credits (quota) : les champs restent
        // à 0 — aucun affichage plutôt qu'une conso inventée.
        assert!(parse_devin_metadata(
            r#"{"total_acu_cost":0.0,"total_credit_cost":0,"client_meta":{}}"#
        )
        .is_none());
        assert!(parse_devin_metadata(r#"{"client_meta":{}}"#).is_none());
        assert!(parse_devin_metadata("pas du json").is_none());
    }
}
