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
//! vue dans le journal (config_options historique, ou params.model
//! de la sysline `config_snapshot` depuis #523), sinon meta.model
//! en graine — #447 affinera avec la timeline config dédiée.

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
    /// Déduplique les warns de scan cycliques (journal corrompu
    /// persistant = même erreur à chaque passage janitor/RPC) —
    /// 1ʳᵉ occurrence puis résumé « ×N » par fenêtre.
    warn_limiter: crate::logging::WarnLimiter,
    /// Sérialise TOUTE la séquence snapshot → .tmp → rename : le
    /// temporaire est partagé entre appelants (backfill boot,
    /// janitor, RPC) — deux flush concurrents sur le même .tmp
    /// pouvaient produire un snapshot corrompu ou perdu.
    flush_lock: std::sync::Arc<Mutex<()>>,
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
            flush_lock: std::sync::Arc::new(Mutex::new(())),
            warn_limiter: crate::logging::WarnLimiter::new(),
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

        // Détection de reset de journal (rebind) : premier seq == 1
        // alors qu'on avait déjà consommé des seqs → nouvel epoch.
        // ⚠️ try_clone partage l'offset kernel (dup) : cette sonde doit
        // tourner AVANT le seek du reader de scan, sinon sa lecture
        // bufferisée avance l'offset partagé et le scan ne consomme
        // rien (offset retombé à 0 + seq ancien = stall définitif).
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

        let mut r = BufReader::new(f.try_clone()?);
        let start_off = if full { 0 } else { st.offset };
        r.seek(SeekFrom::Start(start_off))?;
        let dedup = full; // re-scan complet → sauter ce qui est compté

        // HWM de référence pour le dedup = celui d'AVANT ce scan
        // (les events retenus par une compaction ont déjà été comptés).
        let (dh_seq, dh_ts) = (st.hwm_seq, st.hwm_ts.clone());
        if reset_cycle {
            // Les compteurs de coût et l'intervalle ouvert décrivaient
            // l'ancien cycle. Les agrégats déjà imputés restent (ils
            // ont eu lieu). Le HWM repart à zéro : le nouveau cycle a
            // des seqs < ancien max, sinon il resterait gelé et une
            // compaction re-compterait la queue du journal.
            st.pending = None;
            st.cur_model = seed_model.map(String::from);
            st.last_cost.clear();
            st.hwm_seq = 0;
            st.hwm_ts.clear();
        }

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
                Self::attribute_active(sid, agent, &p.model, &p.state, p.flushed, topup_to, &mut g);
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
            "status_changed" | "usage_update" | "config_options" | "system" => {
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
                            Self::attribute_active(sid, agent, &p.model, &p.state, p.flushed, f, g);
                        }
                        st.pending = Some(Pending {
                            state: state.clone(),
                            model: st.cur_model.clone(),
                            flushed: f,
                        });
                    }
                    EventKind::ConfigOptions { options } => {
                        if let Some(o) = options.iter().find(|o| o.id == "model") {
                            Self::note_model(sid, agent, st, f, g, o.current_value.trim());
                        }
                    }
                    // Depuis #523 le journal ne porte plus le catalogue
                    // config_options en clair — la sysline compacte
                    // `config_snapshot` garde le modèle courant dans
                    // params.model pour cette même timeline.
                    EventKind::System { code, params, .. }
                        if code.as_deref() == Some("config_snapshot") =>
                    {
                        let new = params
                            .as_ref()
                            .and_then(|p| p.get("model"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        Self::note_model(sid, agent, st, f, g, new);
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

    /// Modèle courant rapporté par un event config — `config_options`
    /// historique ou sysline `config_snapshot` (#523) : split de
    /// l'intervalle ouvert sur le changement de modèle.
    fn note_model(sid: &str, agent: &str, st: &mut ScanState, f: f64, g: &mut Inner, new: &str) {
        if new.is_empty() || st.cur_model.as_deref() == Some(new) {
            return;
        }
        if let Some(p) = st.pending.as_mut() {
            Self::attribute_active(sid, agent, &p.model, &p.state, p.flushed, f, g);
            p.model = Some(new.to_string());
            p.flushed = f;
        }
        st.cur_model = Some(new.to_string());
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
                let msg = format!("usage scan {sid}: {e:#}");
                self.warn_limiter.warn(&msg, &msg);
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
        let _gate = self.flush_lock.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.dirty {
                return Ok(());
            }
            let s = serde_json::to_string(&*g)?;
            g.dirty = false;
            s
        };
        let tmp = self.path.with_extension("json.tmp");
        let res = (|| -> Result<()> {
            let mut f = File::create(&tmp)?;
            f.write_all(snapshot.as_bytes())?;
            f.flush()?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if res.is_err() {
            // Le snapshot n'est pas persisté — re-marquer sale pour
            // que le prochain flush réessaie (un scan concurrent a
            // pu re-marquer entre-temps : le |= est idempotent).
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
        }
        res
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

/// Détail par jour borné : sans plafond, un jour à forte
/// cardinalité (agents × modèles) peut à lui seul dépasser le
/// budget de frame — l'outbox remplacerait la réponse entière par
/// une erreur et `limit` ne servirait à rien. Les totaux du jour
/// restent EXACTS (calculés avant troncature) ; seuls les détails
/// les plus actifs sont listés, le reste est compté dans
/// `agents_omitted` / `models_omitted`.
const MAX_DAY_AGENTS: usize = 16;
const MAX_DAY_MODELS: usize = 8;

fn day_json(date: &str, sessions: &BTreeMap<String, DaySession>) -> Value {
    let mut totals = ModelUse::default();
    // agent → (nb sessions, ModelUse agrégé)
    let mut by_agent: BTreeMap<String, (usize, ModelUse)> = BTreeMap::new();
    // (agent, modèle) → ModelUse — pour la sous-liste modèles.
    let mut by_model: BTreeMap<(String, String), ModelUse> = BTreeMap::new();
    for s in sessions.values() {
        let aentry = by_agent
            .entry(s.agent.clone())
            .or_insert_with(|| (0usize, ModelUse::default()));
        aentry.0 += 1;
        for (model, u) in &s.models {
            merge_use(&mut aentry.1, u);
            merge_use(
                by_model
                    .entry((s.agent.clone(), model.clone()))
                    .or_default(),
                u,
            );
            merge_use(&mut totals, u);
        }
    }
    let mut agents: Vec<Value> = Vec::new();
    for (agent, (nsess, u)) in by_agent {
        // Top MAX_DAY_MODELS par temps actif pour cet agent.
        let mut ms: Vec<(&(String, String), &ModelUse)> = Vec::new();
        for (k, mu) in by_model.iter() {
            if k.0 == agent {
                ms.push((k, mu));
            }
        }
        ms.sort_by(|a, b| {
            b.1.active_secs
                .partial_cmp(&a.1.active_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0 .1.cmp(&b.0 .1))
        });
        let models_omitted = ms.len().saturating_sub(MAX_DAY_MODELS);
        let mut models: Vec<Value> = Vec::new();
        for ((_, m), mu) in ms.into_iter().take(MAX_DAY_MODELS) {
            models.push(json!({
                "model": if m.is_empty() { Value::Null } else { json!(m) },
                "active_secs": round3(mu.active_secs),
                "user_messages": mu.user_msgs,
                "agent_messages": mu.agent_msgs,
                "costs": cost_map(mu),
            }));
        }
        let mut aj = json!({
            "agent": agent,
            "sessions": nsess,
            "active_secs": round3(u.active_secs),
            "user_messages": u.user_msgs,
            "agent_messages": u.agent_msgs,
            "costs": cost_map(&u),
            "models": models,
        });
        if models_omitted > 0 {
            aj["models_omitted"] = json!(models_omitted);
        }
        agents.push(aj);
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
    let agents_omitted = agents.len().saturating_sub(MAX_DAY_AGENTS);
    agents.truncate(MAX_DAY_AGENTS);
    let mut dj = json!({
        "date": date,
        "sessions": sessions.len(),
        "active_secs": round3(totals.active_secs),
        "user_messages": totals.user_msgs,
        "agent_messages": totals.agent_msgs,
        "costs": cost_map(&totals),
        "by_agent": agents,
    });
    if agents_omitted > 0 {
        dj["agents_omitted"] = json!(agents_omitted);
    }
    dj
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
mod tests;
