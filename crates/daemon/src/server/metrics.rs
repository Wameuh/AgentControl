//! Journal de métriques backlog — série temporelle + agrégats.
//!
//! L'échantillonneur est adossé au tick de l'orchestrateur natif
//! (server/orch.rs) : en fin de cycle réussi, un sample est ajouté au
//! journal `~/.agentbacklog/metrics.jsonl`. Orchestrateur désactivé,
//! pausé ou bloqué → pas de samples : la série vit avec l'orch (pas de
//! collecteur dédié — simplicité d'abord ; flag `[backlog_orchestrator]
//! metrics = false` pour couper l'échantillonnage sans couper la RPC).
//!
//! Journal : JSONL append-only, une ligne par sample —
//!   {"ts":<epoch_s>, "pending":n, "poppable":n, "wip":n,
//!    "workers_alive":n, "working":n, "by_repo":{"<repo>":{"pending":n,"wip":n}}}
//! Rétention bornée : 30 jours ET ~100k samples (le premier seuil
//! atteint tronque, en gardant les plus récents) ; la compaction
//! réécrit le fichier (atomique `.part` + rename), déclenchée
//! périodiquement (tous les `COMPACT_EVERY` appends — borne d'âge) ou
//! sous pression taille (> `COMPACT_BYTES`).
//!
//! `backlog_metrics{window}` : lit la série bornée à la fenêtre
//! (lignes corrompues ignorées + comptées, fichier absent → série
//! vide — jamais d'erreur sur le journal) et calcule les agrégats à la
//! volée sur les timestamps des items AgentBacklog
//! (`--list --all` : created/started/done → lead time, attente file,
//! items terminés/jour) + le pic de workers de la série. Les items
//! sont servis par un cache (`ItemsCache`) invalidé par l'empreinte
//! mtime+taille de la DB — un refresh de la vue Backlog ne repaie
//! plus le sous-processus et la sérialisation de ~1,8 Mio tant que
//! la file n'a pas bougé. Les mêmes
//! agrégats sont calculés sur la fenêtre PRÉCÉDENTE de même durée
//! (`aggregates_prev`, `null` pour « all ») pour les tendances des
//! cartes. Un agentbacklog indisponible ne prive pas la réponse de la
//! série (`items_available:false`, champs items → null).

use super::orch::{
    acwait_live_sids, counts_as_working, now_secs, task_poppable, task_status, OrchProbe, Task,
    COMPONENT_ORIGIN,
};
use super::*;
use proto::SessionMeta;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// Âge max d'un sample conservé (30 j).
const MAX_AGE_S: f64 = 30.0 * 86_400.0;
/// Cardinalité max du journal — la troncation garde la queue récente.
const MAX_SAMPLES: usize = 100_000;
/// Compaction déclenchée dès que le fichier dépasse cette taille.
const COMPACT_BYTES: u64 = 4 << 20;
/// …ou périodiquement tous les N appends (~1 j à la cadence 60 s) —
/// la borne d'âge s'applique même sur un fichier resté petit.
const COMPACT_EVERY: u64 = 1440;
/// Plancher de la fenêtre effective pour « terminés/jour » — évite
/// d'extrapoler une rafale instantanée sur la fenêtre « all ».
const MIN_SPAN_DAYS: f64 = 1.0 / 24.0;

/// `metrics.jsonl` dans le `state_dir` configuré — à côté de l'état
/// orchestrateur (même périmètre « file backlog » : lock, pause,
/// state.json).
pub(crate) fn metrics_path(cfg: &cfg::OrchCfg) -> PathBuf {
    cfg.state_dir().join("metrics.jsonl")
}

/// Sample d'un tick : compteurs instantanés de la file.
/// `pending` = tous les items en attente (dep-bloqués inclus) ;
/// `poppable` = le sous-ensemble lançable (dep soldée) ;
/// `workers_alive` = sessions `origin` orchestrateur non terminales
/// (asleep/idle compris — nudgeable n'est pas mort) ; `working` =
/// sous-ensemble EN ACTIVITÉ — non-asleep et sans waiter ac-wait
/// vivant (le budget `max_working`, même règle que `counts_as_working`).
fn build_sample(tasks: &[Task], metas: &[SessionMeta]) -> Value {
    let pending = tasks.iter().filter(|t| task_status(t) == "pending").count();
    let poppable = tasks
        .iter()
        .filter(|t| task_status(t) == "pending" && task_poppable(t))
        .count();
    let wip = tasks.iter().filter(|t| task_status(t) == "wip").count();
    let live_waiters = acwait_live_sids();
    let workers_alive = metas
        .iter()
        .filter(|m| {
            m.origin.as_deref() == Some(COMPONENT_ORIGIN)
                && m.state != "dead"
                && m.state != "interrupted"
        })
        .count();
    let working = metas
        .iter()
        .filter(|m| {
            m.origin.as_deref() == Some(COMPONENT_ORIGIN)
                && m.state != "dead"
                && m.state != "interrupted"
                && counts_as_working(&m.state, &m.id, &live_waiters)
        })
        .count();
    // Répartition par workspace (tag `repo` des items) — optionnelle,
    // les items non taggés restent dans les totaux seuls.
    let mut by_repo: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for t in tasks {
        let repo = t.get("repo").and_then(Value::as_str).unwrap_or("");
        if repo.is_empty() {
            continue;
        }
        let e = by_repo.entry(repo.to_string()).or_default();
        match task_status(t) {
            "pending" => e.0 += 1,
            "wip" => e.1 += 1,
            _ => {}
        }
    }
    json!({
        "ts": now_secs(),
        "pending": pending,
        "poppable": poppable,
        "wip": wip,
        "workers_alive": workers_alive,
        "working": working,
        "by_repo": by_repo
            .into_iter()
            .map(|(k, (p, w))| (k, json!({ "pending": p, "wip": w })))
            .collect::<serde_json::Map<String, Value>>(),
    })
}

impl OrchProbe {
    /// Append du sample du tick + compaction opportuniste — appelé en
    /// fin de cycle réussi (la série reflète des cycles aboutis : un
    /// tick coupé à mi-course ne produit pas de point). Best-effort
    /// total : aucune erreur n'est propagée — le journal métriques ne
    /// doit jamais pouvoir casser la boucle d'orchestration.
    ///
    /// Le snapshot est celui capturé en DÉBUT de cycle (items + métas
    /// figés au lancement du tick) : un worker spawné ou un item poppé
    /// en cours de tick n'apparaît qu'au point suivant — voulu, la
    /// série décrit ce sur quoi l'orch a statué.
    ///
    /// Concurrence : appelé depuis la tâche `orch_loop` seule →
    /// l'append est séquentiel et la compaction (read→rewrite→rename)
    /// ne peut pas perdre un append concurrent.
    pub(crate) fn metrics_sample(&self, tasks: &[Task], metas: &[SessionMeta]) {
        let path = metrics_path(&self.cfg.read().unwrap());
        let line = match serde_json::to_string(&build_sample(tasks, metas)) {
            Ok(l) => l,
            Err(e) => {
                warn!("metrics: sample serialization: {e}");
                return;
            }
        };
        let dir = path.parent().map(PathBuf::from).unwrap_or_default();
        let appended = std::fs::create_dir_all(&dir).and_then(|_| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| writeln!(f, "{line}"))
        });
        if let Err(e) = appended {
            warn!("metrics: append {}: {e}", path.display());
            return;
        }
        // Compaction : périodique (borne d'âge) ou pression taille.
        let n = self.metrics_appends.fetch_add(1, Ordering::Relaxed) + 1;
        let oversized = std::fs::metadata(&path)
            .map(|m| m.len() > COMPACT_BYTES)
            .unwrap_or(false);
        if n < COMPACT_EVERY && !oversized {
            return;
        }
        self.metrics_appends.store(0, Ordering::Relaxed);
        match compact(&path) {
            Ok((kept, dropped)) if dropped > 0 => {
                info!("metrics: compaction — {kept} kept, {dropped} truncated/corrupt");
            }
            Ok(_) => {}
            Err(e) => warn!("metrics: compaction {}: {e}", path.display()),
        }
    }
}

/// Réécriture du journal : borne d'âge (> MAX_AGE_S) puis cardinalité
/// (> MAX_SAMPLES — garde la queue récente). Les lignes invalides ou
/// sans `ts` comptent « dropped ». `.part` + rename — même pattern
/// qu'`orchestrator-state.json` (pas de troncation visible).
/// → (kept, dropped) ; fichier absent/illisible → Ok((0, 0)).
fn compact(path: &std::path::Path) -> std::io::Result<(usize, usize)> {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return Ok((0, 0));
    };
    let cutoff = now_secs() - MAX_AGE_S;
    let mut kept: Vec<&str> = Vec::with_capacity(txt.lines().count());
    let mut dropped = 0usize;
    for line in txt.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fresh = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("ts").and_then(Value::as_f64))
            .is_some_and(|ts| ts >= cutoff);
        if fresh {
            kept.push(line);
        } else {
            dropped += 1;
        }
    }
    if kept.len() > MAX_SAMPLES {
        dropped += kept.len() - MAX_SAMPLES;
        kept.drain(..kept.len() - MAX_SAMPLES);
    }
    let tmp = path.with_extension("jsonl.part");
    let mut out = String::with_capacity(txt.len());
    for l in &kept {
        out.push_str(l);
        out.push('\n');
    }
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, path)?;
    Ok((kept.len(), dropped))
}

/// `window` RPC → (durée de fenêtre en s, label normalisé).
/// `None` en durée = fenêtre « all » non bornée ; absent/vide → "7d".
fn window_secs(w: Option<&str>) -> Result<(Option<f64>, String)> {
    let w = w.unwrap_or("7d").trim().to_ascii_lowercase();
    let w = if w.is_empty() { "7d".to_string() } else { w };
    if w == "all" {
        return Ok((None, w));
    }
    // Découpe par char, pas par octet : `split_at(len - 1)` paniquerait
    // sur une unité multi-octets (« café » → frontière au milieu de « é »)
    // — l'input vient du client, un parseur ne doit jamais paniquer.
    let unit = w.chars().last().unwrap_or(' ');
    let num = &w[..w.len().saturating_sub(unit.len_utf8())];
    let n: f64 = num
        .parse()
        .with_context(|| format!("invalid window « {w} » (e.g. 24h, 7d, 30d, all)"))?;
    let secs = match unit {
        'h' => n * 3_600.0,
        'd' => n * 86_400.0,
        _ => anyhow::bail!("invalid window « {w} » (e.g. 24h, 7d, 30d, all)"),
    };
    anyhow::ensure!(
        secs > 0.0,
        "invalid window « {w} » (e.g. 24h, 7d, 30d, all)"
    );
    Ok((Some(secs), w))
}

/// Série du journal `path` au-dessus de `floor` (None = tout) —
/// (samples, lignes corrompues ignorées). Les lignes sous `floor`
/// ne sont pas materialisées : l'appelant ne descend jamais plus
/// bas que le début de la fenêtre précédente. Fichier absent → vide.
fn read_samples(path: &Path, floor: Option<f64>) -> (Vec<Value>, u64) {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return (Vec::new(), 0);
    };
    let mut out = Vec::new();
    let mut corrupt = 0u64;
    for line in txt.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => match v.get("ts").and_then(Value::as_f64) {
                // Pas de `ts` exploitable → inutilisable : comptée
                // corrompue, symétrique de `compact` qui la droppe.
                None => corrupt += 1,
                Some(ts) if floor.is_none_or(|f| ts >= f) => out.push(v),
                Some(_) => {}
            },
            Err(_) => corrupt += 1,
        }
    }
    (out, corrupt)
}

/// Répartition d'une série (bornée au plancher `prev_since` par
/// `read_samples`) en fenêtres courante/précédente :
/// courante = `ts >= since` (None = tout) ; précédente =
/// `[prev_since, since[` — la borne haute est exclusive (un sample à
/// `since` ne compte que dans la courante, pas de double comptage).
/// `prev_since` None → pas de fenêtre précédente.
fn split_windows(
    all: Vec<Value>,
    since: Option<f64>,
    prev_since: Option<f64>,
) -> (Vec<Value>, Vec<Value>) {
    let mut cur = Vec::new();
    let mut prev = Vec::new();
    for v in all {
        // `ts` est garanti par read_samples (sinon ligne corrompue).
        let t = v.get("ts").and_then(Value::as_f64).unwrap_or(f64::NAN);
        if since.is_none_or(|s| t >= s) {
            cur.push(v);
        } else if prev_since.is_some_and(|p| t >= p) {
            prev.push(v);
        }
    }
    (cur, prev)
}

/// Série servie par `backlog_metrics` : décimée par pas constant pour
/// rester sous ~40 Kio sérialisés — la frame NDJSON doit passer sous
/// `proto::MAX_FRAME_BYTES` (#429 : la fenêtre « all » sur ~30 j de
/// ticks renvoyait ~1 Mo). Premier/dernier sample toujours conservés
/// (bornes de la fenêtre pour le tracé).
fn bound_samples(samples: &[Value]) -> Vec<Value> {
    const BUDGET: usize = 40 * 1024;
    let total: usize = samples
        .iter()
        .map(|s| serde_json::to_string(s).map(|x| x.len()).unwrap_or(0))
        .sum();
    if total <= BUDGET || samples.len() <= 2 {
        return samples.to_vec();
    }
    // ceil : floor laisserait stride=1 pour BUDGET < total < 2*BUDGET
    // et la série repartirait entière, potentiellement > MAX_FRAME_BYTES.
    let stride = total.div_ceil(BUDGET);
    let mut out = Vec::with_capacity(samples.len() / stride + 2);
    let mut i = 0;
    while i < samples.len() {
        out.push(samples[i].clone());
        i += stride;
    }
    if out.last() != samples.last() {
        out.push(samples[samples.len() - 1].clone());
    }
    out
}

/// Cache des items `agentbacklog --list --all` servis à
/// `backlog_metrics` — invalidation par empreinte de la DB
/// (`backlog_db_fingerprint`), pas de TTL : la fraîcheur est exacte.
/// `std::sync::Mutex` : les sections get/put ne contiennent aucun
/// `.await` ; le fetch `--list` (~200 ms) reste hors verrou, deux
/// appels concurrents sur cache froid peuvent refetcher en double —
/// idempotent, dernier `put` gagne.
#[derive(Default)]
pub(crate) struct ItemsCache {
    cell: std::sync::Mutex<Option<CachedItems>>,
}

struct CachedItems {
    fingerprint: u64,
    items: Arc<Vec<Task>>,
}

impl ItemsCache {
    fn get(&self, fingerprint: u64) -> Option<Arc<Vec<Task>>> {
        let guard = self.cell.lock().ok()?;
        match &*guard {
            Some(c) if c.fingerprint == fingerprint => Some(Arc::clone(&c.items)),
            _ => None,
        }
    }

    fn put(&self, fingerprint: u64, items: Arc<Vec<Task>>) {
        if let Ok(mut guard) = self.cell.lock() {
            *guard = Some(CachedItems { fingerprint, items });
        }
    }
}

/// Chemin de la DB agentbacklog, résolu comme le CLI et passé en
/// `--db` explicite au `--list` : l'empreinte de cache et la lecture
/// visent structurellement le même fichier (revue #628 — un chemin
/// non expandé côté empreinte gèlerait le cache sur `~`/relatif).
///
/// Résolution = `Path(os.environ.get("AGENTBACKLOG_DB",
/// DEFAULT_DB)).expanduser()` côté Python, les relatifs étant
/// résolus par le sous-processus dans son cwd (`ws`) :
///   - `AGENTBACKLOG_DB` prime, sinon `~/.agentbacklog/backlog.db`
///     (`std::env::home_dir` = HOME puis repli passwd, comme
///     `Path.home()`) ;
///   - `~`/`~user` expandé (`expand_user` — `os.path.expanduser`) ;
///   - relatif → joint à `ws`, le cwd du sous-processus.
fn agentbacklog_db_path(ws: &Path) -> Option<PathBuf> {
    let raw = match std::env::var_os("AGENTBACKLOG_DB") {
        Some(v) => PathBuf::from(v),
        None => std::env::home_dir()?
            .join(".agentbacklog")
            .join("backlog.db"),
    };
    let expanded = expand_user(&raw);
    Some(if expanded.is_absolute() {
        expanded
    } else {
        ws.join(expanded)
    })
}

/// `os.path.expanduser` : `~` → home de l'utilisateur courant
/// (`std::env::home_dir` = HOME puis repli passwd) ; `~user` → home
/// de `user` via passwd. Python renvoie l'entrée inchangée quand le
/// user est inconnu → idem ici : le chemin reste relatif à `ws`,
/// exactement comme le CLI le résoudrait.
fn expand_user(raw: &Path) -> PathBuf {
    let Some(s) = raw.to_str() else {
        return raw.to_path_buf();
    };
    let Some(rest) = s.strip_prefix('~') else {
        return raw.to_path_buf();
    };
    let (user, tail) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let home = match user {
        "" => std::env::home_dir(),
        name => named_home(name),
    };
    match home {
        Some(h) => h.join(tail),
        None => raw.to_path_buf(),
    }
}

/// Home d'un utilisateur nommé — `getpwnam`, comme le `pwd` de
/// Python. `None` hors unix ou user inconnu.
#[cfg(unix)]
fn named_home(name: &str) -> Option<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(name.as_bytes()).ok()?;
    // SAFETY: getpwnam retourne un pointeur statique ou NULL ; on ne
    // retient que pw_dir copié en PathBuf avant de rendre.
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
    }
}

#[cfg(not(unix))]
fn named_home(_name: &str) -> Option<PathBuf> {
    None
}

/// Empreinte (mtime_ns, taille) des trois fichiers SQLite d'un chemin
/// db, préfixée par le chemin lui-même — deux DB distinctes ne
/// partagent jamais d'empreinte. Un fichier absent compte dans le
/// hash (`None`), pas ignoré : la création du `-wal` change
/// l'empreinte.
fn db_fingerprint(db: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    db.as_os_str().as_encoded_bytes().hash(&mut h);
    for suffix in ["", "-wal", "-shm"] {
        let mut p = db.as_os_str().to_os_string();
        p.push(suffix);
        let sig = std::fs::metadata(Path::new(&p)).ok().and_then(|m| {
            m.modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|t| (t.as_nanos(), m.len()))
        });
        sig.hash(&mut h);
    }
    h.finish()
}

/// ISO-8601 (AgentBacklog : "…T…Z" en millis) → epoch secondes.
fn iso_epoch(s: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis() as f64 / 1_000.0)
}

fn mean(v: &[f64]) -> Option<f64> {
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// Agrégats calculés à la volée :
/// - lead time / attente file : timestamps des items (l'événement
///   — done / started — borne l'appartenance à la fenêtre, pas
///   l'item) ; les durées s'expriment en secondes. `until` borne le
///   haut de la fenêtre de façon EXCLUSIVE (None = sans borne) —
///   utilisé pour la fenêtre PRÉCÉDENTE (`aggregates_prev`, tendance
///   des cartes), rendant les deux fenêtres strictement disjointes ;
/// - items terminés/jour : fenêtre bornée → count/fenêtre ; « all » →
///   étendue réelle [premier done, `now`], plancher 1 h pour ne
///   pas extrapoler une rafale instantanée ;
/// - pic de workers : max `workers_alive` de la série.
fn aggregates(
    items: Option<&[Task]>,
    samples: &[Value],
    since: Option<f64>,
    span: Option<f64>,
    until: Option<f64>,
    now: f64,
) -> Value {
    let mut lead: Vec<f64> = Vec::new();
    let mut wait: Vec<f64> = Vec::new();
    let mut done_ts: Vec<f64> = Vec::new();
    let mut started_n = 0usize;
    if let Some(items) = items {
        for t in items {
            let created = t
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(iso_epoch);
            let started = t
                .get("started_at")
                .and_then(Value::as_str)
                .and_then(iso_epoch);
            let done = t.get("done_at").and_then(Value::as_str).and_then(iso_epoch);
            // L'événement (done/started) compte sur son propre timestamp
            // dans la fenêtre ; `created_at` ne conditionne que la durée
            // — un item sans created_at compte toujours au throughput.
            if let Some(d) = done {
                if since.is_none_or(|s| d >= s) && until.is_none_or(|u| d < u) {
                    done_ts.push(d);
                    if let Some(c) = created {
                        lead.push(d - c);
                    }
                }
            }
            if let Some(s0) = started {
                if since.is_none_or(|s| s0 >= s) && until.is_none_or(|u| s0 < u) {
                    started_n += 1;
                    if let Some(c) = created {
                        wait.push(s0 - c);
                    }
                }
            }
        }
    }
    let span_days = match span {
        Some(s) => (s / 86_400.0).max(MIN_SPAN_DAYS),
        None => done_ts
            .iter()
            .copied()
            .reduce(f64::min)
            .map(|first| ((now - first) / 86_400.0).max(MIN_SPAN_DAYS))
            .unwrap_or(0.0),
    };
    let done_per_day = if span_days > 0.0 {
        done_ts.len() as f64 / span_days
    } else {
        0.0
    };
    let workers_peak = samples
        .iter()
        .filter_map(|s| s.get("workers_alive").and_then(Value::as_u64))
        .max();
    json!({
        "items_available": items.is_some(),
        "items_total": items.map_or(0, |i| i.len()),
        "items_done": done_ts.len(),
        "items_started": started_n,
        "done_per_day": done_per_day,
        "lead_time_avg_s": mean(&lead),
        "lead_time_median_s": median(&mut lead),
        "queue_wait_avg_s": mean(&wait),
        "queue_wait_median_s": median(&mut wait),
        "workers_peak": workers_peak,
    })
}

impl Daemon {
    /// `BacklogMetrics{window}` — série du journal + agrégats à la
    /// volée. Le journal absent/corrompu renvoie une série vide
    /// proprement ; un agentbacklog indisponible ne prive pas la
    /// réponse de la série (agrégats items → null).
    pub(super) async fn h_backlog_metrics(
        self: &Arc<Self>,
        window: Option<String>,
    ) -> Result<Value> {
        let (span, label) = window_secs(window.as_deref())?;
        let now = now_secs();
        let since = span.map(|s| now - s);
        let mpath = metrics_path(&self.orch.cfg.read().unwrap());
        // Lecture unique du journal (plancher = début de la fenêtre
        // précédente — rien de plus vieux n'est jamais utilisé) puis
        // répartition en mémoire : fenêtre courante = `ts >= since` ;
        // précédente = `[since - span, since[` — borne haute
        // EXCLUSIVE pour les samples (un point à `since` ne compte
        // que dans la courante, pas de double comptage).
        let prev_since = since.zip(span).map(|(s, sp)| s - sp);
        let (all, corrupt) = read_samples(&mpath, prev_since);
        let (samples, prev_samples) = split_windows(all, since, prev_since);
        // Items = source des agrégats lead-time/attente — best-effort :
        // binaire non résolvable ou --list en échec → agrégats null.
        // `metrics_items` sert le cache invalidé par l'empreinte de la
        // DB : ~200 ms de sous-processus + ~1,8 Mio de JSON évités tant
        // que la file n'a pas bougé (fraîcheur exacte, pas de TTL).
        let items = match self.orch_agentbacklog_bin().await {
            Some(bin) => {
                let ws = PathBuf::from(&self.orch.cfg.read().unwrap().workspace);
                self.metrics_items(&bin, &ws).await
            }
            None => None,
        };
        let items = items.as_deref().map(Vec::as_slice);
        // Agrégats calculés sur la série COMPLÈTE — `samples` servi au
        // client est décimé sous le cap de frame (#429 : ~1 Mo de
        // JSONL → « response too large »). Le tracé n'a besoin que
        // de la forme (~800 points côté client).
        let agg = aggregates(items, &samples, since, span, None, now);
        // Fenêtre PRÉCÉDENTE de même durée → `aggregates_prev` alimente
        // les tendances des cartes (▲/▼). Fenêtre « all » non bornée →
        // pas de base de comparaison (null). Les items sont réutilisés
        // tels quels : `aggregates` filtre sur l'horodatage de
        // l'événement, borne haute `until` = début de la fenêtre
        // courante.
        let aggregates_prev = match (since, span) {
            (Some(cur_since), Some(sp)) => Some(aggregates(
                items,
                &prev_samples,
                Some(cur_since - sp),
                Some(sp),
                Some(cur_since),
                cur_since,
            )),
            _ => None,
        };
        Ok(json!({
            "window": label,
            "since": since,
            "generated_at": proto::now_iso(),
            "journal": mpath.display().to_string(),
            "sample_count": samples.len(),
            "corrupt_lines": corrupt,
            "samples": bound_samples(&samples),
            "aggregates": agg,
            "aggregates_prev": aggregates_prev,
        }))
    }

    /// Items `agentbacklog --list --all` pour les agrégats de
    /// `backlog_metrics`, via `ItemsCache` : hit = 3 `stat` sur les
    /// fichiers SQLite (~µs) au lieu du sous-processus + parse de
    /// ~1,8 Mio ; miss = fetch complet puis mise en cache. Le chemin
    /// DB est résolu une fois (`agentbacklog_db_path`, fidèle au CLI)
    /// et passé en `--db` explicite : empreinte et lecture visent
    /// structurellement le même fichier. Une écriture committée sur
    /// la DB (append WAL ou checkpoint) change l'empreinte → relecture
    /// au prochain appel — fraîcheur exacte après mutation, aucun TTL.
    async fn metrics_items(&self, bin: &str, ws: &Path) -> Option<Arc<Vec<Task>>> {
        let db = agentbacklog_db_path(ws)?;
        let fp = db_fingerprint(&db);
        if let Some(items) = self.orch.metrics_items.get(fp) {
            return Some(items);
        }
        let items = Arc::new(self.orch_tasks_db(bin, ws, &db).await?);
        self.orch.metrics_items.put(fp, Arc::clone(&items));
        Some(items)
    }

    /// `UsageStats{days,before,limit}` — delta-scan des journaux des
    /// sessions chargées puis requête paginée sur les agrégats
    /// persistés (usage.rs, #448). L'I/O disque part en
    /// spawn_blocking : un premier scan d'historique ne doit pas
    /// geler l'executor async (même motif que read_tail borné).
    pub(super) async fn h_usage_stats(
        self: &Arc<Self>,
        days: Option<u32>,
        before: Option<String>,
        limit: Option<u32>,
    ) -> Result<Value> {
        let targets: Vec<crate::usage::ScanTarget> = {
            let sessions = self.sessions.read().await;
            sessions
                .values()
                .map(|s| {
                    let m = s.meta_snapshot();
                    (
                        m.id.clone(),
                        s.dir.clone(),
                        m.agent.clone(),
                        m.model.clone(),
                    )
                })
                .collect()
        };
        let valid: std::collections::HashSet<String> =
            targets.iter().map(|t| t.0.clone()).collect();
        let usage = self.usage.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            usage.scan_targets(&targets)?;
            usage.prune_scans(&valid);
            Ok(())
        })
        .await??;
        self.usage.query(days, before.as_deref(), limit)
    }

    /// Backfill initial des stats d'usage (#448) : premier scan de
    /// tous les journaux chargés au boot, en chunks spawn_blocking
    /// pour ne pas geler l'executor — le curseur incrémental rend les
    /// passes suivantes marginales. Les sessions créées ensuite sont
    /// couvertes par le scan du RPC et du janitor.
    pub fn usage_backfill(self: &Arc<Self>) {
        let d = Arc::clone(self);
        tokio::spawn(async move {
            let targets: Vec<crate::usage::ScanTarget> = {
                let sessions = d.sessions.read().await;
                sessions
                    .values()
                    .map(|s| {
                        let m = s.meta_snapshot();
                        (
                            m.id.clone(),
                            s.dir.clone(),
                            m.agent.clone(),
                            m.model.clone(),
                        )
                    })
                    .collect()
            };
            for chunk in targets.chunks(8) {
                let c: Vec<crate::usage::ScanTarget> = chunk.to_vec();
                let u = d.usage.clone();
                let _ = tokio::task::spawn_blocking(move || u.scan_targets(&c)).await;
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(origin: Option<&str>, state: &str) -> SessionMeta {
        SessionMeta {
            id: "s-x".into(),
            agent: "devin".into(),
            title: "Backlog-W1".into(),
            cwd: "/workspace".into(),
            reported_cwd: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            native_session_id: None,
            mode: None,
            model: None,
            model_source: None,
            model_override_sid: None,
            supports_load: None,
            available_modes: Vec::new(),
            available_commands: Vec::new(),
            available_models: Vec::new(),
            advisor: None,
            advisor_models: Vec::new(),
            config_options: Vec::new(),
            pending_config: Default::default(),
            desired_config: Default::default(),
            state: state.into(),
            group: None,
            spawned_by: None,
            display_parent: None,
            origin: origin.map(str::to_string),
            context_used: None,
            context_size: None,
            consumption: None,
            last_error: None,
            wait: None,
            state_since: None,
        }
    }

    fn task(status: &str, repo: Option<&str>, dep_status: Option<&str>) -> Value {
        json!({
            "id": 1, "status": status, "repo": repo,
            "dependencies": match dep_status {
                Some(s) => json!([{ "id": 2, "status": s }]),
                None => json!([]),
            },
        })
    }

    #[test]
    fn window_parse() {
        assert_eq!(window_secs(None).unwrap().0, Some(7.0 * 86_400.0));
        assert_eq!(window_secs(Some("")).unwrap().0, Some(7.0 * 86_400.0));
        assert_eq!(window_secs(Some("24h")).unwrap().0, Some(86_400.0));
        assert_eq!(window_secs(Some("30d")).unwrap().0, Some(30.0 * 86_400.0));
        assert_eq!(window_secs(Some("all")).unwrap().0, None);
        assert_eq!(window_secs(Some(" ALL ")).unwrap().0, None);
        assert!(window_secs(Some("7w")).is_err());
        assert!(window_secs(Some("xd")).is_err());
        assert!(window_secs(Some("h")).is_err());
        assert!(window_secs(Some("0d")).is_err());
        assert!(window_secs(Some("-5d")).is_err());
        // Multi-octets : `split_at(len - 1)` paniquait sur la
        // frontière interne de « é » — la découpe par char dégrade
        // proprement en erreur, jamais en panic.
        assert!(window_secs(Some("café")).is_err());
        assert!(window_secs(Some("7é")).is_err());
        assert!(window_secs(Some("€")).is_err());
    }

    #[test]
    fn sample_counts() {
        let tasks = vec![
            task("pending", Some("AgentControl"), None),
            task("pending", Some("AgentControl"), Some("pending")), // dep-bloqué
            task("wip", Some("AgentControl"), None),
            task("done", Some("AgentControl"), None),
            task("pending", None, None), // non taggé : totaux seuls
        ];
        let metas = vec![
            meta(Some(COMPONENT_ORIGIN), "working"),
            meta(Some(COMPONENT_ORIGIN), "asleep"),
            meta(Some(COMPONENT_ORIGIN), "dead"),
            meta(Some("feature:backlog-manager"), "idle"),
            meta(None, "working"),
        ];
        let s = build_sample(&tasks, &metas);
        assert_eq!(s["pending"], 3);
        assert_eq!(s["poppable"], 2); // le dep-bloqué ne compte pas
        assert_eq!(s["wip"], 1);
        assert_eq!(s["workers_alive"], 2); // dead exclu, non-orch exclus
                                           // working : sous-ensemble en activité — seul le meta « working »
                                           // (asleep et dead exclus, autres origines exclues).
        assert_eq!(s["working"], 1);
        assert_eq!(s["by_repo"]["AgentControl"]["pending"], 2);
        assert_eq!(s["by_repo"]["AgentControl"]["wip"], 1);
        assert!(s["ts"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn split_windows_bounds() {
        let samples = vec![
            json!({"ts": 0.0}),
            json!({"ts": 30.0}),
            json!({"ts": 50.0}),
            json!({"ts": 100.0}),
            json!({"ts": 200.0}),
        ];
        // since=100, prev=[50,100[ : 50→prev, 100→cur (borne haute
        // exclusive), 30 et 0 hors des deux fenêtres.
        let (cur, prev) = split_windows(samples.clone(), Some(100.0), Some(50.0));
        let ts = |v: &Value| v["ts"].as_f64().unwrap() as i64;
        assert_eq!(cur.iter().map(ts).collect::<Vec<_>>(), vec![100, 200]);
        assert_eq!(prev.iter().map(ts).collect::<Vec<_>>(), vec![50]);
        // Fenêtre « all » : tout en courant, pas de précédente.
        let (cur, prev) = split_windows(samples, None, None);
        assert_eq!(cur.len(), 5);
        assert!(prev.is_empty());
    }

    #[test]
    fn aggregate_math() {
        let now = iso_epoch("2026-10-31T00:00:00Z").unwrap();
        // Item 1 : créé il y a 2 j, attente 1 h, lead 1 j → done hier.
        // Item 2 : créé il y a 10 j, lead 10 j → done hier ; démarré le
        // 10-22 (hors fenêtre 7d qui commence le 10-24 → attente ignorée).
        // Item 3 : wip démarré hier (attente 3 h), pas de done.
        // Item 4 : done il y a 60 j — hors fenêtre 7d, dans « all ».
        let items = vec![
            json!({"status":"done","created_at":"2026-10-29T00:00:00Z",
                   "started_at":"2026-10-29T01:00:00Z","done_at":"2026-10-30T00:00:00Z"}),
            json!({"status":"done","created_at":"2026-10-20T00:00:00Z",
                   "started_at":"2026-10-22T00:00:00Z","done_at":"2026-10-30T00:00:00Z"}),
            json!({"status":"wip","created_at":"2026-10-30T18:00:00Z",
                   "started_at":"2026-10-30T21:00:00Z","done_at":null}),
            json!({"status":"done","created_at":"2026-08-01T00:00:00Z",
                   "started_at":"2026-08-02T00:00:00Z","done_at":"2026-09-01T00:00:00Z"}),
        ];
        let samples = vec![
            json!({"ts": now - 100.0, "workers_alive": 1}),
            json!({"ts": now - 50.0, "workers_alive": 4}),
        ];
        let since_7d = now - 7.0 * 86_400.0;
        let v = aggregates(
            Some(&items),
            &samples,
            Some(since_7d),
            Some(7.0 * 86_400.0),
            None,
            now,
        );
        assert_eq!(v["items_done"], 2);
        // Item 2 a démarré le 10-22 — avant la fenêtre (10-24) : hors
        // comptage attente. Items 1 et 3 → attentes 1 h et 3 h.
        assert_eq!(v["items_started"], 2);
        // lead moyen = (1 j + 10 j) / 2 = 5.5 j
        assert_eq!(v["lead_time_avg_s"], 5.5 * 86_400.0);
        assert_eq!(v["lead_time_median_s"], 5.5 * 86_400.0);
        // attente : (1 h + 3 h) / 2 = 2 h
        assert_eq!(v["queue_wait_avg_s"], 2.0 * 3_600.0);
        assert_eq!(v["queue_wait_median_s"], 2.0 * 3_600.0);
        assert_eq!(v["done_per_day"], 2.0 / 7.0);
        assert_eq!(v["workers_peak"], 4);
        // Fenêtre « all » : l'item de septembre rentre (done 60 j) —
        // span réel ~60 j → done_per_day = 3 / 60.
        let v_all = aggregates(Some(&items), &samples, None, None, None, now);
        assert_eq!(v_all["items_done"], 3);
        let dpd = v_all["done_per_day"].as_f64().unwrap();
        assert!((dpd - 3.0 / 60.0).abs() < 0.01);
        // Fenêtre PRÉCÉDENTE (10-17 → 10-24, `until` = début de la
        // fenêtre courante) : aucun done dans cette bande — seul le
        // started de l'item 2 (10-22) compte → attente 2 j, lead vide.
        let prev_since = since_7d - 7.0 * 86_400.0;
        let v_prev = aggregates(
            Some(&items),
            &[],
            Some(prev_since),
            Some(7.0 * 86_400.0),
            Some(since_7d),
            since_7d,
        );
        assert_eq!(v_prev["items_done"], 0);
        assert_eq!(v_prev["items_started"], 1);
        assert_eq!(v_prev["queue_wait_avg_s"], 2.0 * 86_400.0);
        assert!(v_prev["lead_time_avg_s"].is_null());
        assert!(v_prev["workers_peak"].is_null());
        // Sans items : agrégats null mais la réponse reste formée.
        let v_none = aggregates(
            None,
            &samples,
            Some(since_7d),
            Some(7.0 * 86_400.0),
            None,
            now,
        );
        assert_eq!(v_none["items_available"], false);
        assert!(v_none["lead_time_avg_s"].is_null());
        assert_eq!(v_none["workers_peak"], 4);
    }

    #[test]
    fn compact_bounds() {
        let dir = std::env::temp_dir().join(format!("ac-metrics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metrics.jsonl");
        let fresh = now_secs() - 100.0;
        let stale = now_secs() - 40.0 * 86_400.0; // > MAX_AGE_S
        let content = format!(
            "{}\n{}\ncorrompu{{{{\n{}\n{}\n",
            json!({"ts": fresh, "pending": 1}),
            json!({"ts": stale, "pending": 9}),
            json!({"ts": fresh, "pending": 2}),
            json!({"foo": 1}), // sans ts → dropped
        );
        std::fs::write(&path, content).unwrap();
        let (kept, dropped) = compact(&path).unwrap();
        // dropped : ligne stale + ligne corrompue + ligne sans ts.
        assert_eq!((kept, dropped), (2, 3));
        let out = std::fs::read_to_string(&path).unwrap();
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"pending\":1") && out.contains("\"pending\":2"));
        // Le .part ne traîne pas après un rename réussi.
        assert!(!path.with_extension("jsonl.part").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #429 : la série servie est décimée sous ~40 Kio — la fenêtre
    /// « all » sur ~30 j de ticks (1/min) renvoyait ~1 Mo et explosait
    /// le cap de frame. Premier/dernier sample conservés (bornes de la
    /// fenêtre pour le tracé), agrégats calculés sur la série complète.
    #[test]
    fn bound_samples_tient_le_budget() {
        let samples: Vec<Value> = (0..50_000)
            .map(|i| {
                json!({
                    "ts": i as f64,
                    "pending": i % 7,
                    "poppable": i % 5,
                    "wip": i % 3,
                    "workers_alive": i % 4,
                    "working": i % 2,
                    "by_repo": {"AgentControl": {"pending": i % 7, "wip": i % 3}},
                })
            })
            .collect();
        let out = bound_samples(&samples);
        let bytes: usize = out
            .iter()
            .map(|s| serde_json::to_string(s).unwrap().len())
            .sum();
        assert!(bytes <= 45 * 1024, "série servie = {bytes} o");
        assert!(out.len() < samples.len() / 10);
        assert_eq!(out.first(), samples.first());
        assert_eq!(out.last(), samples.last());
        // Sous le budget → inchangée.
        let small = &samples[..10];
        assert_eq!(bound_samples(small).len(), 10);
        // Cas limite : total entre 1× et 2× BUDGET — un stride floor
        // vaudrait 1 et renverrait la série entière.
        let pad = "x".repeat(96);
        let edge: Vec<Value> = (0..400)
            .map(|i| json!({"ts": i as f64, "pad": pad}))
            .collect();
        let edge_bytes: usize = edge
            .iter()
            .map(|s| serde_json::to_string(s).unwrap().len())
            .sum();
        assert!(edge_bytes > 40 * 1024 && edge_bytes < 80 * 1024);
        let out_edge = bound_samples(&edge);
        let out_edge_bytes: usize = out_edge
            .iter()
            .map(|s| serde_json::to_string(s).unwrap().len())
            .sum();
        assert!(
            out_edge_bytes <= 45 * 1024,
            "cas limite = {out_edge_bytes} o"
        );
        assert!(out_edge.len() < edge.len());
        assert_eq!(out_edge.first(), edge.first());
        assert_eq!(out_edge.last(), edge.last());
    }

    /// L'empreinte DB change à chaque mutation des fichiers SQLite —
    /// c'est elle qui invalide le cache `backlog_metrics` : création
    /// du `-wal`, puis réécriture du fichier principal. Idempotente à
    /// état égal (sinon le cache ne servirait jamais).
    #[test]
    fn db_fingerprint_suit_les_mutations() {
        let dir = std::env::temp_dir().join(format!("ac-metrics-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("backlog.db");
        std::fs::write(&db, b"sqlite-header").unwrap();
        let f1 = db_fingerprint(&db);
        // Le -wal apparaît (première connexion WAL) → empreinte change.
        std::fs::write(dir.join("backlog.db-wal"), b"wal-frame").unwrap();
        let f2 = db_fingerprint(&db);
        assert_ne!(f1, f2);
        // Réécriture du fichier principal (checkpoint) → change encore.
        std::fs::write(&db, b"sqlite-header-v2-longer").unwrap();
        let f3 = db_fingerprint(&db);
        assert_ne!(f2, f3);
        assert_eq!(f3, db_fingerprint(&db));
        // DB absente : empreinte stable, pas de panic.
        let missing = dir.join("absent.db");
        assert_eq!(db_fingerprint(&missing), db_fingerprint(&missing));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Résolution du chemin DB fidèle au CLI (`expanduser` + relatif
    /// → cwd du sous-processus) — revue #628 : une empreinte calculée
    /// sur le chemin brut gèlerait le cache pour `~`/relatif.
    #[test]
    fn expand_user_resout_comme_le_cli() {
        // `~` → home (HOME env dans les tests).
        let home = std::env::home_dir().unwrap();
        assert_eq!(expand_user(Path::new("~")), home);
        assert_eq!(
            expand_user(Path::new("~/backlog/x.db")),
            home.join("backlog/x.db")
        );
        // Chemin déjà absolu ou sans `~` → inchangé.
        assert_eq!(
            expand_user(Path::new("/tmp/x.db")),
            PathBuf::from("/tmp/x.db")
        );
        assert_eq!(
            expand_user(Path::new("relatif/x.db")),
            PathBuf::from("relatif/x.db")
        );
        // `~user` connu → son home ; inconnu → inchangé (Python
        // renvoie l'entrée telle quelle → relative au cwd du CLI).
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let pw = unsafe { libc::getpwuid(libc::getuid()) };
            assert!(!pw.is_null());
            let me = unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) };
            let expected = PathBuf::from(std::ffi::OsStr::from_bytes(me.to_bytes()));
            // Le login de l'uid courant — pas $USER (souvent absent ou
            // différent du nom passwd, ex. conteneur root).
            let name = unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) };
            let user = name.to_str().unwrap();
            assert_eq!(
                expand_user(Path::new(&format!("~{user}/x.db"))),
                expected.join("x.db")
            );
        }
        assert_eq!(
            expand_user(Path::new("~ac566-no-such-user/x.db")),
            PathBuf::from("~ac566-no-such-user/x.db")
        );
    }

    /// Le cache ne sert que sous la même empreinte ; `put` remplace —
    /// une file mutée ne peut pas resservir l'ancienne liste.
    #[test]
    fn items_cache_invalide_par_empreinte() {
        let cache = ItemsCache::default();
        let items = Arc::new(vec![json!({"id": 1})]);
        assert!(cache.get(1).is_none());
        cache.put(1, Arc::clone(&items));
        assert!(Arc::ptr_eq(&cache.get(1).unwrap(), &items));
        assert!(cache.get(2).is_none());
        let items2 = Arc::new(vec![json!({"id": 2})]);
        cache.put(2, Arc::clone(&items2));
        assert!(Arc::ptr_eq(&cache.get(2).unwrap(), &items2));
        assert!(cache.get(1).is_none());
    }
}
