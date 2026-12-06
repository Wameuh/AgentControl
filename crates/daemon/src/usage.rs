//! Statistiques d'usage agrégées PAR JOUR (item #448, RPC `usage_stats`).
//!
//! Source de vérité = les journaux `events.jsonl` des sessions
//! (StatusChanged → durée active, UsageUpdate → coût par devise,
//! UserMessage/AgentText → compteurs, ConfigOptions → modèle daté).
//! Le scan est INCRÉMENTAL : chaque session mémorise son curseur
//! (offset octet + seq + high-water mark) dans `usage_stats.json`
//! (racine du démon) — un appel ne paie que les octets ajoutés depuis
//! le scan précédent. Les agrégats quotidiens sont persistés EN
//! PARALLÈLE des sessions : la suppression d'une session ou la
//! compaction de son journal ne perd pas l'historique déjà agrégé.
//!
//! Honnêteté des unités : les agents ne rapportent pas la même chose
//! (coût USD cumulé chez claude, ACU ailleurs, rien chez d'autres).
//! Les coûts sont conservés PAR DEVISE et ne sont JAMAIS additionnés
//! entre devises ; `used`/`size` de UsageUpdate est une jauge de
//! contexte (point-in-time), pas une consommation → non agrégé.
//! Le modèle est approximatif : dernière valeur d'option « model »
//! vue dans le journal (config_options), sinon meta.model en graine
//! — #447 affinera avec la timeline config dédiée.

use anyhow::{Context, Result};
use proto::EventKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// États StatusChanged comptés comme « activité agent » : tour en
/// cours et compact (compaction = travail agent-side). PAS
/// waiting_input : l'agent y est bloqué sur l'utilisateur — le
/// compter gonflerait la durée active de tout le temps où personne
/// ne répond (spec #448 : « somme des intervals en working »).
fn is_active_state(state: &str) -> bool {
    matches!(state, "working" | "compacting")
}

/// Fenêtre glissante de l'intervalle ouvert : au-delà de la fin du
/// dernier event du journal + GRACE, on ne compte plus — un « working »
/// sans aucun event depuis des jours est une session morte, pas du
/// temps actif. La queue non comptée rattrape au prochain event
/// (l'intervalle se clôture avec son vrai ts à la transition).
const OPEN_GRACE_SECS: f64 = 1800.0;
const DAY_SECS: f64 = 86_400.0;

// ---------------------------------------------------------------------------
// Agrégats persistés (usage_stats.json)
// ---------------------------------------------------------------------------

/// Métriques d'une session pour UN jour et UN modèle (clé "" = modèle
/// non rapporté). `costs` = devise → montant cumulé de la journée.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ModelUse {
    #[serde(default)]
    active_secs: f64,
    #[serde(default)]
    user_msgs: u64,
    #[serde(default)]
    agent_msgs: u64,
    #[serde(default)]
    costs: BTreeMap<String, f64>,
}

/// Une session vue un jour donné : agent + répartition par modèle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DaySession {
    #[serde(default)]
    agent: String,
    #[serde(default)]
    models: BTreeMap<String, ModelUse>,
}

/// Curseur de scan incrémental d'une session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ScanState {
    /// Offset octet de la prochaine ligne à lire (0 = jamais scanné).
    #[serde(default)]
    offset: u64,
    /// seq du dernier event consommé — le fast-path vérifie que la
    /// ligne à `offset` porte `seq + 1`.
    #[serde(default)]
    seq: u64,
    /// High-water mark (seq, ts ISO) du dernier scan — dédoublonne le
    /// re-scan complet après compaction (la queue conservée a déjà
    /// été comptée). Comparaison (seq ≤ ET ts ≤) : un journal
    /// réinitialisé (rebind) repart à seq 1 avec des ts plus récents
    /// → repasse le filtre.
    #[serde(default)]
    hwm_seq: u64,
    #[serde(default)]
    hwm_ts: String,
    /// Intervalle d'état en cours : `flushed` = horizon déjà imputé.
    /// Persisté pour que le temps actif survive aux scans et à
    /// l'extinction du démon en cours d'intervalle.
    #[serde(default)]
    pending: Option<Pending>,
    /// Modèle courant pour l'attribution des events ponctuels
    /// (messages, coût) — suit la dernière config_option « model »
    /// vue, graine = meta.model.
    #[serde(default)]
    cur_model: Option<String>,
    /// Dernier coût cumulé rapporté par devise — le delta entre deux
    /// UsageUpdate est le coût de la tranche. Un delta négatif =
    /// compteur réinitialisé (respawn, /clear) → on impute le cumul
    /// courant (il mesure l'usage depuis le reset).
    #[serde(default)]
    last_cost: BTreeMap<String, f64>,
}

/// Intervalle d'état ouvert : état courant + modèle + horizon
/// d'imputation (epoch secondes UTC).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    state: String,
    #[serde(default)]
    model: Option<String>,
    flushed: f64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Inner {
    /// "YYYY-MM-DD" (UTC) → session id → agrégats du jour.
    #[serde(default)]
    days: BTreeMap<String, BTreeMap<String, DaySession>>,
    /// Curseurs de scan par session id.
    #[serde(default)]
    scans: HashMap<String, ScanState>,
    #[serde(skip)]
    dirty: bool,
}

/// Store des agrégats — `Clone` = handle partagé (le Mutex vit sous
/// Arc ; scan et requête se sérialisent dessus, le fichier n'est
/// réécrit qu'au flush).
#[derive(Clone)]
pub struct UsageStore {
    path: PathBuf,
    inner: std::sync::Arc<Mutex<Inner>>,
}

/// Cible de scan : (session id, dossier, agent, modèle meta).
pub type ScanTarget = (String, PathBuf, String, Option<String>);

impl UsageStore {
    pub fn open(root: &Path) -> Self {
        let path = root.join("usage_stats.json");
        let inner = match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str::<Inner>(&s).unwrap_or_default(),
            Err(_) => Inner::default(),
        };
        Self {
            path,
            inner: std::sync::Arc::new(Mutex::new(inner)),
        }
    }

    /// Scanne une session : consomme les octets ajoutés au journal
    /// depuis le curseur (ou re-scan dédoublonné après réécriture)
    /// puis impute l'intervalle ouvert jusqu'à présent.
    pub fn scan_session(
        &self,
        sid: &str,
        dir: &Path,
        agent: &str,
        seed_model: Option<&str>,
    ) -> Result<()> {
        let path = dir.join("events.jsonl");
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).context("events.jsonl"),
        };
        let len = f.metadata()?.len();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = g.scans.get(sid).cloned().unwrap_or_default();
        // Premier scan : modèle graine = meta courante (approximation
        // documentée — #447 apportera la timeline fine).
        if st.cur_model.is_none() {
            st.cur_model = seed_model.map(String::from);
        }

        // --- Fenêtre de lecture -------------------------------------------
        // `full` = re-lecture complète (premier scan, fichier rétréci,
        // ou fast-path invalide) ; sinon reprise à `offset`.
        let mut full = st.offset == 0 && st.seq == 0;
        if !full {
            if st.offset > len {
                full = true; // fichier rétréci : compaction ou reset
            } else if st.offset < len {
                // Fast-path : la ligne à `offset` doit être seq+1.
                let mut rf = f.try_clone()?;
                rf.seek(SeekFrom::Start(st.offset))?;
                let mut line = String::new();
                let n = BufReader::new(&mut rf).read_line(&mut line)?;
                let ok = n > 0
                    && line.ends_with('\n')
                    && line_seq_ts(&line).map(|(s, _)| s) == Some(st.seq + 1);
                if !ok {
                    full = true; // réécriture (compaction/reset)
                }
            }
            // st.offset == len : rien de nouveau — seul le top-up
            // d'intervalle ouvert reste à faire.
        }

        let mut r = BufReader::new(f.try_clone()?);
        let start_off = if full { 0 } else { st.offset };
        r.seek(SeekFrom::Start(start_off))?;
        let dedup = full; // re-scan complet → sauter ce qui est compté

        // Détection de reset de journal (rebind) : premier seq == 1
        // alors qu'on avait déjà consommé des seqs → nouvel epoch.
        let mut reset_cycle = false;
        if full && st.seq > 0 {
            let mut probe = String::new();
            let mut pr = BufReader::new(f.try_clone()?);
            if pr.read_line(&mut probe).unwrap_or(0) > 0 {
                if let Some((s1, _)) = line_seq_ts(probe.trim_end()) {
                    reset_cycle = s1 == 1;
                }
            }
        }
        if reset_cycle {
            // Les compteurs de coût et l'intervalle ouvert décrivaient
            // l'ancien cycle. Les agrégats déjà imputés restent (ils
            // ont eu lieu).
            st.pending = None;
            st.cur_model = seed_model.map(String::from);
            st.last_cost.clear();
        }
        // HWM de référence pour le dedup = celui d'AVANT ce scan
        // (les events retenus par une compaction ont déjà été comptés).
        let (dh_seq, dh_ts) = (st.hwm_seq, st.hwm_ts.clone());

        // --- Lecture des lignes --------------------------------------------
        let mut pos = start_off;
        let mut last_seq = st.seq;
        let mut last_ts_f = ts_epoch(&st.hwm_ts).unwrap_or(0.0);
        let mut line = String::new();
        loop {
            line.clear();
            let n = match r.read_line(&mut line) {
                Ok(n) => n,
                Err(_) => break,
            };
            if n == 0 {
                break;
            }
            if !line.ends_with('\n') {
                // Queue partielle (append en cours ou crash) : on ne la
                // consomme pas — le prochain scan la relira complète
                // depuis son début de ligne.
                break;
            }
            pos += n as u64;
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            let Some((seq, ts)) = line_seq_ts(trimmed) else {
                continue; // ligne illisible — ignorée comme les readers
            };
            last_seq = seq;
            last_ts_f = ts_epoch(ts).unwrap_or(last_ts_f);
            // High-water mark sur TOUS les events (même non comptés).
            if seq > st.hwm_seq || (seq == st.hwm_seq && ts > st.hwm_ts.as_str()) {
                st.hwm_seq = seq;
                st.hwm_ts = ts.to_string();
            }
            if dedup && seq <= dh_seq && ts <= dh_ts.as_str() {
                continue; // déjà compté avant la compaction
            }
            self.consume_line(trimmed, ts, agent, sid, &mut st, &mut g);
        }

        // --- Imputation de l'intervalle ouvert ------------------------------
        // Top-up jusqu'à min(now, dernier event + GRACE) : le temps actif
        // en cours est compté, sans jamais projeter un « working » mort.
        let now = proto::now_unix() as f64;
        let topup_to = now.min(last_ts_f + OPEN_GRACE_SECS);
        if let Some(p) = st.pending.clone() {
            if topup_to > p.flushed {
                self.attribute_active(sid, agent, &p.model, &p.state, p.flushed, topup_to, &mut g);
                st.pending = Some(Pending {
                    flushed: topup_to,
                    ..p
                });
            }
        }
        st.seq = last_seq;
        st.offset = pos;
        g.scans.insert(sid.to_string(), st);
        g.dirty = true;
        Ok(())
    }

    /// Traite une ligne déjà validée comme ligne d'event complète.
    /// `st` et `g` sont empruntés séparément : les mutations d'agrégats
    /// vont dans `g.days`, l'état du curseur dans `st`.
    #[allow(clippy::too_many_arguments)]
    fn consume_line(
        &self,
        line: &str,
        ts: &str,
        agent: &str,
        sid: &str,
        st: &mut ScanState,
        g: &mut Inner,
    ) {
        // Type tag serde : `,"type":"<snake>"` — une seule recherche,
        // le parse JSON complet réservé aux kinds utiles.
        let Some(tpos) = line.find("\"type\":\"") else {
            return;
        };
        let rest = &line[tpos + 8..];
        let Some(tend) = rest.find('"') else {
            return;
        };
        match &rest[..tend] {
            // Compteurs : le ts extrait cheap suffit, pas de parse complet.
            "user_message" => {
                if let Some(f) = ts_epoch(ts) {
                    self.bump_point(sid, agent, st.cur_model.as_deref(), f, g, |u| {
                        u.user_msgs += 1
                    });
                }
            }
            "agent_text" => {
                if let Some(f) = ts_epoch(ts) {
                    self.bump_point(sid, agent, st.cur_model.as_deref(), f, g, |u| {
                        u.agent_msgs += 1
                    });
                }
            }
            "status_changed" | "usage_update" | "config_options" => {
                let Ok(ev) = serde_json::from_str::<proto::Event>(line) else {
                    return;
                };
                let Some(f) = ts_epoch(&ev.ts) else {
                    return;
                };
                match &ev.kind {
                    EventKind::StatusChanged { state } => {
                        // Clôt l'intervalle ouvert sous l'ancien état,
                        // puis rouvre sous le nouveau.
                        if let Some(p) = st.pending.take() {
                            self.attribute_active(sid, agent, &p.model, &p.state, p.flushed, f, g);
                        }
                        st.pending = Some(Pending {
                            state: state.clone(),
                            model: st.cur_model.clone(),
                            flushed: f,
                        });
                    }
                    EventKind::ConfigOptions { options } => {
                        if let Some(o) = options.iter().find(|o| o.id == "model") {
                            let new = o.current_value.trim();
                            if !new.is_empty() && st.cur_model.as_deref() != Some(new) {
                                // Split de l'intervalle ouvert sur le
                                // changement de modèle.
                                if let Some(p) = st.pending.as_mut() {
                                    self.attribute_active(
                                        sid, agent, &p.model, &p.state, p.flushed, f, g,
                                    );
                                    p.model = Some(new.to_string());
                                    p.flushed = f;
                                }
                                st.cur_model = Some(new.to_string());
                            }
                        }
                    }
                    EventKind::UsageUpdate { cost, currency, .. } => {
                        if let (Some(amount), Some(cur)) = (cost.as_ref(), currency.as_deref()) {
                            let contrib = match st.last_cost.get(cur).copied() {
                                Some(last) => {
                                    let d = *amount - last;
                                    // Compteur reparti à zéro (respawn,
                                    // /clear) : le cumul courant mesure
                                    // l'usage depuis le reset.
                                    if d < 0.0 {
                                        *amount
                                    } else {
                                        d
                                    }
                                }
                                // Premier coût vu pour cette devise :
                                // cumul depuis un point inconnu (début
                                // de session, voire avant le feature)
                                // → baseline, on ne compte que les
                                // deltas suivants. Jamais de déversement
                                // d'un cumul sur un seul jour.
                                None => 0.0,
                            };
                            st.last_cost.insert(cur.to_string(), *amount);
                            if contrib != 0.0 {
                                let cur_owned = cur.to_string();
                                let model = st.cur_model.clone();
                                self.bump_point(sid, agent, model.as_deref(), f, g, move |u| {
                                    *u.costs.entry(cur_owned).or_insert(0.0) += contrib;
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Impute [from, to) d'un intervalle d'état sur les jours UTC,
    /// par modèle — ne produit rien pour les états non actifs.
    fn attribute_active(
        &self,
        sid: &str,
        agent: &str,
        model: &Option<String>,
        state: &str,
        from: f64,
        to: f64,
        g: &mut Inner,
    ) {
        if to <= from || !is_active_state(state) {
            return;
        }
        let key = model.clone().unwrap_or_default();
        let mut cur = from;
        while cur < to {
            let next_boundary = (cur / DAY_SECS).floor() * DAY_SECS + DAY_SECS;
            let seg_end = to.min(next_boundary);
            let secs = seg_end - cur;
            if secs > 0.0 {
                let day = day_str(cur);
                let entry = g
                    .days
                    .entry(day)
                    .or_default()
                    .entry(sid.to_string())
                    .or_insert_with(|| DaySession {
                        agent: agent.to_string(),
                        models: BTreeMap::new(),
                    });
                entry.models.entry(key.clone()).or_default().active_secs += secs;
            }
            cur = next_boundary;
        }
    }

    /// Event ponctuel (message, coût) rattaché au jour de son ts et au
    /// modèle courant de la session.
    fn bump_point(
        &self,
        sid: &str,
        agent: &str,
        model: Option<&str>,
        ts_f: f64,
        g: &mut Inner,
        f: impl FnOnce(&mut ModelUse),
    ) {
        let day = day_str(ts_f);
        let key = model.unwrap_or_default().to_string();
        let entry = g
            .days
            .entry(day)
            .or_default()
            .entry(sid.to_string())
            .or_insert_with(|| DaySession {
                agent: agent.to_string(),
                models: BTreeMap::new(),
            });
        f(entry.models.entry(key).or_default());
    }

    /// Scanne une liste de cibles (RPC + backfill) puis flush.
    /// Une session en échec (journal corrompu, I/O) est loguée et
    /// ignorée — elle ne prive pas les autres de leurs stats ni le
    /// RPC de sa réponse.
    pub fn scan_targets(&self, targets: &[ScanTarget]) -> Result<()> {
        for (sid, dir, agent, model) in targets {
            if let Err(e) = self.scan_session(sid, dir, agent, model.as_deref()) {
                tracing::warn!("usage scan {sid}: {e:#}");
            }
        }
        self.flush()
    }

    /// Oublie les curseurs des sessions dont le dossier n'existe plus
    /// (supprimées) — les agrégats, eux, sont CONSERVÉS (c'est tout
    /// l'intérêt de la persistance).
    pub fn prune_scans(&self, valid: &HashSet<String>) {
        let root = self.path.parent().map(Path::to_path_buf);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let gone: Vec<String> = g
            .scans
            .keys()
            .filter(|sid| {
                !valid.contains(*sid)
                    && root
                        .as_ref()
                        .map(|r| !crate::journal::session_dir(r, sid).exists())
                        .unwrap_or(false)
            })
            .cloned()
            .collect();
        let dirty = !gone.is_empty();
        for sid in gone {
            g.scans.remove(&sid);
        }
        if dirty {
            g.dirty = true;
        }
    }

    /// Écrit le store si sale (tmp + rename atomique).
    pub fn flush(&self) -> Result<()> {
        let snapshot = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.dirty {
                return Ok(());
            }
            g.dirty = false;
            serde_json::to_string(&*g)?
        };
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(snapshot.as_bytes())?;
            f.flush()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    // -------------------------------------------------------------------
    // Requête
    // -------------------------------------------------------------------

    /// Réponse `usage_stats` : jours UTC descendants, pagination par
    /// `before` (exclu) + `limit`, fenêtre `days` glissante.
    pub fn query(
        &self,
        days: Option<u32>,
        before: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value> {
        let window = days.unwrap_or(30).clamp(1, 366) as i64;
        let max_days = limit.unwrap_or(31).clamp(1, 92) as usize;
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Bornes : min = aujourd'hui - (window-1) ; before = AAAA-MM-JJ.
        let today = day_str(proto::now_unix() as f64);
        let min_day = shift_day(&today, -(window - 1));
        let upper = match before {
            Some(b) => {
                if !valid_day(b) {
                    anyhow::bail!("invalid before date: {b}");
                }
                Some(b.to_string())
            }
            None => None,
        };

        let mut keys: Vec<&String> = g
            .days
            .keys()
            .filter(|d| {
                d.as_str() >= min_day.as_str()
                    && upper
                        .as_ref()
                        .map(|u| d.as_str() < u.as_str())
                        .unwrap_or(true)
            })
            .collect();
        keys.sort_by(|a, b| b.cmp(a)); // descendant
        let total_eligible = keys.len();
        let mut out_days: Vec<Value> = Vec::new();
        /// Budget octets d'une page — même marge que les pages sessions
        /// (~44 Kio, frame < MAX_FRAME_BYTES quelle que soit la
        /// cardinalité agents×modèles).
        const PAGE_BYTES: usize = 44 * 1024;
        let mut bytes = 0usize;
        let mut consumed = 0usize;
        for k in keys.iter().take(max_days) {
            let Some(sessions) = g.days.get(k.as_str()) else {
                continue;
            };
            let v = day_json(k, sessions);
            let sz = serde_json::to_string(&v).map(|s| s.len()).unwrap_or(0) + 1;
            if !out_days.is_empty() && bytes + sz > PAGE_BYTES {
                break;
            }
            bytes += sz;
            out_days.push(v);
            consumed += 1;
        }
        let next_before = if consumed < total_eligible {
            out_days
                .last()
                .and_then(|v| v["date"].as_str().map(String::from))
        } else {
            None
        };
        Ok(json!({
            "days": out_days,
            "next_before": next_before,
            "window_days": window,
            "generated_at": proto::now_iso(),
        }))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `(seq, ts)` en tête de ligne d'event — extraction cheap sans parse
/// JSON complet (les lignes user_message peuvent faire des dizaines de
/// Ko). ts = "YYYY-MM-DDTHH:MM:SS.mmmZ" (24 chars, toujours UTC).
fn line_seq_ts(line: &str) -> Option<(u64, &str)> {
    let rest = line.strip_prefix("{\"seq\":")?;
    let dlen = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if dlen == 0 {
        return None;
    }
    let seq: u64 = rest[..dlen].parse().ok()?;
    let rest = rest[dlen..].strip_prefix(",\"ts\":\"")?;
    if rest.len() < 24 {
        return None;
    }
    let ts = &rest[..24];
    if !ts.ends_with('Z') {
        return None;
    }
    Some((seq, ts))
}

/// ts ISO → epoch secondes (f64). None si illisible.
fn ts_epoch(ts: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.timestamp_millis() as f64 / 1000.0)
}

/// epoch → "YYYY-MM-DD" UTC.
fn day_str(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn valid_day(d: &str) -> bool {
    chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok()
}

/// Décale une date « AAAA-MM-JJ » de `n` jours (n peut être négatif).
fn shift_day(d: &str, n: i64) -> String {
    chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
        .ok()
        .and_then(|dt| dt.checked_add_signed(chrono::Duration::days(n)))
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| d.to_string())
}

// ---------------------------------------------------------------------------
// Requête : agrégation jour → sessions → agent → modèle
// ---------------------------------------------------------------------------

fn day_json(date: &str, sessions: &BTreeMap<String, DaySession>) -> Value {
    let mut totals = ModelUse::default();
    // agent → (nb sessions, ModelUse agrégé)
    let mut by_agent: BTreeMap<String, (usize, ModelUse)> = BTreeMap::new();
    // (agent, modèle) → ModelUse — pour la sous-liste modèles.
    let mut by_model: BTreeMap<(String, String), ModelUse> = BTreeMap::new();
    for (_sid, s) in sessions {
        let aentry = by_agent
            .entry(s.agent.clone())
            .or_insert_with(|| (0usize, ModelUse::default()));
        aentry.0 += 1;
        for (model, u) in &s.models {
            merge_use(&mut aentry.1, u);
            merge_use(
                &mut by_model
                    .entry((s.agent.clone(), model.clone()))
                    .or_default(),
                u,
            );
            merge_use(&mut totals, u);
        }
    }
    let mut agents: Vec<Value> = Vec::new();
    for (agent, (nsess, u)) in by_agent {
        let mut models: Vec<Value> = Vec::new();
        for ((_, m), mu) in by_model.iter().filter(|((a, _), _)| *a == agent) {
            models.push(json!({
                "model": if m.is_empty() { Value::Null } else { json!(m) },
                "active_secs": round3(mu.active_secs),
                "user_messages": mu.user_msgs,
                "agent_messages": mu.agent_msgs,
                "costs": cost_map(mu),
            }));
        }
        agents.push(json!({
            "agent": agent,
            "sessions": nsess,
            "active_secs": round3(u.active_secs),
            "user_messages": u.user_msgs,
            "agent_messages": u.agent_msgs,
            "costs": cost_map(&u),
            "models": models,
        }));
    }
    // Tri : agent le plus actif d'abord, nom en départage.
    agents.sort_by(|a, b| {
        b["active_secs"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["active_secs"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a["agent"].as_str().cmp(&b["agent"].as_str()))
    });
    json!({
        "date": date,
        "sessions": sessions.len(),
        "active_secs": round3(totals.active_secs),
        "user_messages": totals.user_msgs,
        "agent_messages": totals.agent_msgs,
        "costs": cost_map(&totals),
        "by_agent": agents,
    })
}

fn merge_use(dst: &mut ModelUse, src: &ModelUse) {
    dst.active_secs += src.active_secs;
    dst.user_msgs += src.user_msgs;
    dst.agent_msgs += src.agent_msgs;
    for (c, v) in &src.costs {
        *dst.costs.entry(c.clone()).or_insert(0.0) += v;
    }
}

/// Map devise→montant arrondie — jamais additionnée entre devises.
fn cost_map(u: &ModelUse) -> Value {
    let mut m = serde_json::Map::new();
    for (c, v) in &u.costs {
        m.insert(c.clone(), json!(round3(*v)));
    }
    Value::Object(m)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    fn store() -> (UsageStore, PathBuf) {
        // Compteur : les tests tournent en parallèle — chacun son dossier.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ac-usage-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("root/sessions")).unwrap();
        (UsageStore::open(&dir.join("root")), dir)
    }

    fn sdir(dir: &Path) -> PathBuf {
        let d = dir.join("root/sessions/s-1");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_events(dir: &Path, lines: &[String]) {
        let mut f = File::create(dir.join("events.jsonl")).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn append_event(dir: &Path, line: &str) {
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.join("events.jsonl"))
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    /// Ligne status_changed complète : `{"seq":N,"ts":"…","type":
    /// "status_changed","state":"…"}`.
    fn status(seq: u64, ts: &str, state: &str) -> String {
        format!(
            "{{\"seq\":{seq},\"ts\":\"{ts}\",\"type\":\"status_changed\",\"state\":\"{state}\"}}"
        )
    }

    fn usage(seq: u64, ts: &str, cost: f64, currency: &str) -> String {
        format!(
            "{{\"seq\":{seq},\"ts\":\"{ts}\",\"type\":\"usage_update\",\"used\":10,\"size\":100,\"cost\":{cost},\"currency\":\"{currency}\"}}"
        )
    }

    #[test]
    fn active_seconds_split_across_days() {
        let (st, dir) = store();
        let s = sdir(&dir);
        // working 2026-12-05T23:00 → 2026-12-06T01:00 = 2h, dont
        // 1h le 05 et 1h le 06.
        write_events(
            &s,
            &[
                status(1, "2026-12-05T23:00:00.000Z", "working"),
                status(2, "2026-12-06T01:00:00.000Z", "idle"),
            ],
        );
        st.scan_session("s-1", &s, "devin", Some("m1")).unwrap();
        let g = st.inner.lock().unwrap();
        let d5 = &g.days["2026-12-05"]["s-1"].models["m1"];
        let d6 = &g.days["2026-12-06"]["s-1"].models["m1"];
        assert_eq!(d5.active_secs, 3600.0);
        assert_eq!(d6.active_secs, 3600.0);
    }

    #[test]
    fn incremental_scan_no_double_count() {
        let (st, dir) = store();
        let s = sdir(&dir);
        write_events(&s, &[status(1, "2026-12-05T10:00:00.000Z", "working")]);
        st.scan_session("s-1", &s, "devin", None).unwrap();
        append_event(&s, &status(2, "2026-12-05T11:00:00.000Z", "idle"));
        st.scan_session("s-1", &s, "devin", None).unwrap();
        // Re-scan complet (compaction simulée : fichier réécrit plus
        // court, queue conservée = dernier event seul) → les events
        // déjà comptés ne doivent pas l'être une seconde fois.
        write_events(&s, &[status(2, "2026-12-05T11:00:00.000Z", "idle")]);
        st.scan_session("s-1", &s, "devin", None).unwrap();
        let g = st.inner.lock().unwrap();
        // working [10:00,11:00) = 3600 exactement, une seule fois.
        let closed = g.days["2026-12-05"]["s-1"].models[""].active_secs;
        assert!((closed - 3600.0).abs() < 1.0, "closed={closed}");
    }

    #[test]
    fn cost_deltas_per_currency() {
        let (st, dir) = store();
        let s = sdir(&dir);
        write_events(
            &s,
            &[
                // cumul 2.0 puis 3.5 → delta 1.5 ; reset à 0.4 → +0.4
                usage(1, "2026-12-05T10:00:00.000Z", 2.0, "USD"),
                usage(2, "2026-12-05T11:00:00.000Z", 3.5, "USD"),
                usage(3, "2026-12-05T12:00:00.000Z", 0.4, "USD"),
            ],
        );
        st.scan_session("s-1", &s, "claude", None).unwrap();
        let g = st.inner.lock().unwrap();
        let costs = &g.days["2026-12-05"]["s-1"].models[""].costs;
        assert!((costs["USD"] - 1.9).abs() < 0.001, "costs={costs:?}");
    }

    #[test]
    fn first_cost_is_baseline_then_deltas_count() {
        let (st, dir) = store();
        let s = sdir(&dir);
        // Journal « pré-compaction » : commence à seq 7 — le premier
        // coût vu (cumul 9.0) est une baseline, pas un usage du jour.
        write_events(&s, &[usage(7, "2026-12-05T10:00:00.000Z", 9.0, "USD")]);
        st.scan_session("s-1", &s, "claude", None).unwrap();
        {
            let g = st.inner.lock().unwrap();
            // Baseline seule → aucun jour créé (rien de mesurable).
            assert!(g.days.get("2026-12-05").is_none());
        }
        // …puis le delta suivant compte normalement.
        append_event(&s, &usage(8, "2026-12-05T11:00:00.000Z", 9.5, "USD"));
        st.scan_session("s-1", &s, "claude", None).unwrap();
        let g = st.inner.lock().unwrap();
        let costs = &g.days["2026-12-05"]["s-1"].models[""].costs;
        assert!((costs["USD"] - 0.5).abs() < 0.001, "costs={costs:?}");
    }

    #[test]
    fn model_switch_splits_active_time() {
        let (st, dir) = store();
        let s = sdir(&dir);
        write_events(
            &s,
            &[
                status(1, "2026-12-05T10:00:00.000Z", "working"),
                "{\"seq\":2,\"ts\":\"2026-12-05T10:30:00.000Z\",\"type\":\"config_options\",\"options\":[{\"id\":\"model\",\"name\":\"Model\",\"currentValue\":\"m2\",\"options\":[]}]}".to_string(),
                status(3, "2026-12-05T11:00:00.000Z", "idle"),
            ],
        );
        st.scan_session("s-1", &s, "devin", Some("m1")).unwrap();
        let g = st.inner.lock().unwrap();
        let d = &g.days["2026-12-05"]["s-1"];
        // m1 : 10:00→10:30 = 1800 ; m2 : 10:30→11:00 = 1800.
        assert_eq!(d.models["m1"].active_secs, 1800.0);
        assert_eq!(d.models["m2"].active_secs, 1800.0);
    }

    #[test]
    fn query_paginates_and_never_sums_currencies() {
        let (st, dir) = store();
        let s = sdir(&dir);
        write_events(
            &s,
            &[
                status(1, "2026-12-05T10:00:00.000Z", "working"),
                "{\"seq\":2,\"ts\":\"2026-12-05T10:05:00.000Z\",\"type\":\"user_message\",\"text\":\"bonjour\"}".to_string(),
                // 1er coût par devise = baseline ; les suivants = deltas.
                usage(3, "2026-12-05T10:06:00.000Z", 1.0, "USD"),
                usage(4, "2026-12-05T10:07:00.000Z", 2.0, "ACU"),
                usage(5, "2026-12-05T10:08:00.000Z", 1.5, "USD"),
                usage(6, "2026-12-05T10:09:00.000Z", 3.0, "ACU"),
                status(7, "2026-12-05T10:10:00.000Z", "idle"),
            ],
        );
        st.scan_session("s-1", &s, "devin", None).unwrap();
        let v = st.query(Some(30), None, Some(10)).unwrap();
        let days = v["days"].as_array().unwrap();
        let d = days.iter().find(|d| d["date"] == "2026-12-05").unwrap();
        assert_eq!(d["sessions"], 1);
        assert_eq!(d["user_messages"], 1);
        // Deux devises distinctes : USD=0.5 (1.5-1.0), ACU=1.0 (3.0-2.0)
        // — jamais fusionnées.
        assert_eq!(d["costs"]["USD"], 0.5);
        assert_eq!(d["costs"]["ACU"], 1.0);
        assert!(d["costs"].get("TOTAL").is_none());
        assert_eq!(d["by_agent"][0]["agent"], "devin");
        assert_eq!(d["active_secs"].as_f64().unwrap(), 600.0);
        assert_eq!(v["next_before"], Value::Null);
    }

    #[test]
    fn aggregates_survive_session_deletion() {
        let (st, dir) = store();
        let s = sdir(&dir);
        write_events(
            &s,
            &[
                status(1, "2026-12-05T10:00:00.000Z", "working"),
                status(2, "2026-12-05T11:00:00.000Z", "idle"),
            ],
        );
        st.scan_session("s-1", &s, "devin", None).unwrap();
        st.flush().unwrap();
        // Session supprimée (dossier effacé) → les agrégats persistent.
        std::fs::remove_dir_all(&s).unwrap();
        let valid = HashSet::new();
        st.prune_scans(&valid);
        let v = st.query(Some(30), None, None).unwrap();
        let days = v["days"].as_array().unwrap();
        let d = days.iter().find(|d| d["date"] == "2026-12-05").unwrap();
        assert_eq!(d["active_secs"].as_f64().unwrap(), 3600.0);
        assert!(st.inner.lock().unwrap().scans.is_empty());
    }
}
