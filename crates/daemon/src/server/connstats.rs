//! Métriques par connexion (item #567 — suite de docs/internal/perf-analysis.md C8/C10).
//!
//! Chaque `serve_conn` enregistre un `ConnStats` dans le registre du
//! démon ; l'`Outbox` et la tâche d'écriture l'alimentent à chaque frame
//! (octets en file par voie hi/lo, frames et octets écrits, âge de la
//! frame de tête à sa sortie de file, temps de production/sérialisation,
//! session souscrite). `daemon_status.conns` expose le tout — compteurs
//! uniquement : ni contenu, ni chemin, ni secret.
//!
//! Coût par frame : quelques `fetch_add`/`store` atomiques et un
//! `Instant` par frame — négligeable devant la sérialisation JSON.
//! L'âge de tête est ÉCHANTILLONNÉ à la déqueue (le writer connaît
//! l'instant d'enfilement de chaque frame via le tuple de la file) :
//! il mesure le délai vécu par la frame la plus vieille au moment où
//! elle part, pas un instantané continu de la file.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::ConnMeta;

/// Voie d'émission d'une connexion : `hi` = réponses RPC (drainées en
/// priorité), `lo` = pushes (replay, term_data, dir_changed).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Hi,
    Lo,
}

/// Compteurs d'UNE voie (hi ou lo) d'une connexion.
#[derive(Default)]
pub(crate) struct LaneStats {
    /// Octets actuellement DANS le channel (incrémenté à l'enfile,
    /// décrémenté à la déqueue par la tâche d'écriture — la frame en
    /// cours d'écriture n'y compte plus : `write_all`/`flush` peut
    /// piétiner jusqu'au timeout pendant que la file est vide).
    queued_bytes: AtomicUsize,
    frames_enq: AtomicU64,
    bytes_enq: AtomicU64,
    frames_written: AtomicU64,
    bytes_written: AtomicU64,
    /// Âge de la frame de tête à sa sortie de file, dernier
    /// échantillon et max observé (ms) — head-of-line vécu.
    head_age_ms: AtomicU64,
    head_age_max_ms: AtomicU64,
}

impl LaneStats {
    pub(crate) fn note_enqueued(&self, len: usize) {
        self.queued_bytes.fetch_add(len, Ordering::Relaxed);
        self.frames_enq.fetch_add(1, Ordering::Relaxed);
        self.bytes_enq.fetch_add(len as u64, Ordering::Relaxed);
    }

    /// Send en échec après réservation : la frame n'entre jamais en
    /// file — seul le backlog est annulé (la connexion est condamnée,
    /// les compteurs cumulatifs ne sont plus lus).
    pub(crate) fn note_enq_failed(&self, len: usize) {
        self.queued_bytes.fetch_sub(len, Ordering::Relaxed);
    }

    /// Sortie du channel : le backlog fond immédiatement (la frame
    /// n'y est plus) et l'âge de tête est observé — l'attente vécue
    /// en file, indépendamment de l'issue de l'écriture qui suit.
    pub(crate) fn note_dequeued(&self, len: usize, head_age: Duration) {
        self.queued_bytes.fetch_sub(len, Ordering::Relaxed);
        let ms = head_age.as_millis() as u64;
        self.head_age_ms.store(ms, Ordering::Relaxed);
        // fetch_max : pic de latence de file observable même entre deux
        // lectures de daemon_status.
        let mut cur = self.head_age_max_ms.load(Ordering::Relaxed);
        while ms > cur {
            match self.head_age_max_ms.compare_exchange_weak(
                cur,
                ms,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(c) => cur = c,
            }
        }
    }

    /// `write_all`+`flush` réussis : la frame a réellement quitté le
    /// démon — seuls ces compteurs disent « écrit ».
    pub(crate) fn note_written(&self, len: usize) {
        self.frames_written.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(len as u64, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> Value {
        json!({
            "queued_bytes": self.queued_bytes.load(Ordering::Relaxed),
            "frames_enq": self.frames_enq.load(Ordering::Relaxed),
            "bytes_enq": self.bytes_enq.load(Ordering::Relaxed),
            "frames_written": self.frames_written.load(Ordering::Relaxed),
            "bytes_written": self.bytes_written.load(Ordering::Relaxed),
            "head_age_ms": self.head_age_ms.load(Ordering::Relaxed),
            "head_age_max_ms": self.head_age_max_ms.load(Ordering::Relaxed),
        })
    }
}

/// Compteurs d'une connexion — partagés entre `serve_conn`, l'`Outbox`
/// (producteurs, clones dispatchés) et la tâche d'écriture (consommateur).
/// Retiré du registre à la fermeture de la connexion (garde Drop) :
/// aucune entrée ne survit à la conn.
pub(crate) struct ConnStats {
    pub(crate) id: u64,
    peer: String,
    opened: Instant,
    /// Identité client (auth TCP / 1re requête / pont WS) — lue au
    /// snapshot seulement, jamais sur le chemin chaud.
    meta: ConnMeta,
    /// Session actuellement souscrite (subscribe) — None sinon.
    subscribed: Mutex<Option<String>>,
    /// Nombre de `subscribe` honorés sur la vie de la connexion.
    subscribes: AtomicU64,
    /// Temps cumulé de production des frames (sérialisation JSON +
    /// bornage/copie des pushes) et nombre d'appels — sert à repérer
    /// une conn qui coûte cher à nourrir (replay d'un gros journal).
    produce_ns: AtomicU64,
    produce_calls: AtomicU64,
    pub(crate) hi: LaneStats,
    pub(crate) lo: LaneStats,
}

impl ConnStats {
    pub(crate) fn new(id: u64, peer: &str, meta: ConnMeta) -> Self {
        Self {
            id,
            peer: peer.to_string(),
            opened: Instant::now(),
            meta,
            subscribed: Mutex::new(None),
            subscribes: AtomicU64::new(0),
            produce_ns: AtomicU64::new(0),
            produce_calls: AtomicU64::new(0),
            hi: LaneStats::default(),
            lo: LaneStats::default(),
        }
    }

    pub(crate) fn lane(&self, lane: Lane) -> &LaneStats {
        match lane {
            Lane::Hi => &self.hi,
            Lane::Lo => &self.lo,
        }
    }

    pub(crate) fn note_produce(&self, d: Duration) {
        self.produce_ns
            .fetch_add(d.as_nanos() as u64, Ordering::Relaxed);
        self.produce_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// `Some(sid)` à la prise d'un subscribe, `None` quand la
    /// subscription tombe (broadcast fermé).
    pub(crate) fn set_subscribed(&self, sid: Option<&str>) {
        *self.subscribed.lock().unwrap_or_else(|e| e.into_inner()) = sid.map(str::to_string);
    }

    /// Compteur de `subscribe` honorés sur la vie de la connexion —
    /// un resubscribe (session différente ou replay après reset)
    /// s'incrémente, aidant à repérer les boucles de reconnexion.
    pub(crate) fn note_subscribe(&self) {
        self.subscribes.fetch_add(1, Ordering::Relaxed);
    }

    /// Backlog instantané total (hi+lo) — critère de tri du snapshot :
    /// la connexion qui sature remonte en tête, pas la plus ancienne
    /// ni la plus volumineuse sur sa vie.
    pub(crate) fn queued_total(&self) -> usize {
        self.hi.queued_bytes.load(Ordering::Relaxed) + self.lo.queued_bytes.load(Ordering::Relaxed)
    }

    /// Trafic cumulé écrit (hi+lo) — départage du tri.
    fn written_total(&self) -> u64 {
        self.hi.bytes_written.load(Ordering::Relaxed)
            + self.lo.bytes_written.load(Ordering::Relaxed)
    }

    /// Instantané JSON pour `daemon_status.conns` — compteurs et
    /// étiquettes seulement (peer = "tcp addr" / "unix#n" / "ws addr",
    /// identité client déjà assainie par ClientIdentity::sanitized).
    pub(crate) fn snapshot(&self) -> Value {
        let client = self
            .meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|i| i.describe());
        let subscribed = self
            .subscribed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let calls = self.produce_calls.load(Ordering::Relaxed);
        // ns → µs puis moyenne par frame ; calls=0 → 0 (pas de frame
        // produite ne peut pas avoir accumulé du temps).
        let produce_us = self
            .produce_ns
            .load(Ordering::Relaxed)
            .checked_div(1_000)
            .and_then(|us| us.checked_div(calls))
            .unwrap_or(0);
        json!({
            "id": self.id,
            "peer": self.peer,
            "client": client,
            "uptime_s": self.opened.elapsed().as_secs(),
            "subscribed": subscribed,
            "subscribes": self.subscribes.load(Ordering::Relaxed),
            "produce_us_avg": produce_us,
            "hi": self.hi.snapshot(),
            "lo": self.lo.snapshot(),
        })
    }
}

/// Registre conn_id → compteurs vivants. Les entrées sont posées au
/// début de `serve_conn` et retirées par la garde à TOUTES ses issues
/// (retours anticipés, erreurs, panic en unwinding).
pub(crate) type ConnRegistry = Arc<Mutex<HashMap<u64, Arc<ConnStats>>>>;

/// Retire l'entrée du registre à la mort de `serve_conn` — drop
/// explicite ou avortement de la tâche.
pub(crate) struct ConnStatsGuard {
    registry: ConnRegistry,
    id: u64,
}

impl ConnStatsGuard {
    pub(crate) fn register(registry: &ConnRegistry, stats: Arc<ConnStats>) -> Self {
        registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(stats.id, Arc::clone(&stats));
        Self {
            registry: Arc::clone(registry),
            id: stats.id,
        }
    }
}

impl Drop for ConnStatsGuard {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// Borne du snapshot `daemon_status.conns` — le nombre de connexions
/// acceptées n'est pas plafonné et l'entrée est enregistrée avant
/// l'auth : sans borne, une tempête de conns (ou des sockets TCP
/// jusqu'au timeout auth) ferait croître la réponse linéairement
/// jusqu'à dépasser `proto::MAX_FRAME_BYTES` — `daemon_status` (et
/// `acctl status`, les sondes watchdog) basculerait alors en
/// « response too large » exactement pendant l'incident que ces
/// métriques servent à diagnostiquer. Double garde : nombre d'entrées
/// ET budget sérialisé, dimensionnés très en dessous du cap strict.
pub(crate) const CONN_SNAPSHOT_MAX: usize = 32;
const CONN_SNAPSHOT_BUDGET: usize = 24 * 1024;

/// Instantané borné pour `daemon_status.conns` :
/// `{"total", "omitted", "entries":[…]}` — les connexions les plus
/// pertinentes d'abord (backlog en file décroissant, trafic écrit en
/// départage), au plus CONN_SNAPSHOT_MAX entrées et ~CONN_SNAPSHOT_BUDGET
/// octets sérialisés. `total`/`omitted` gardent la visibilité du
/// volume réel sans jamais sérialiser une liste non bornée.
pub(crate) fn snapshot(registry: &ConnRegistry) -> Value {
    // Copie des Arc sous le guard puis RELÂCHEMENT : le tri et les
    // sérialisations ne doivent pas bloquer les ouvertures/fermetures
    // de connexions — précisément le scénario de tempête visé.
    let mut stats: Vec<Arc<ConnStats>> = {
        let map = registry.lock().unwrap_or_else(|e| e.into_inner());
        map.values().cloned().collect()
    };
    stats.sort_by(|a, b| {
        b.queued_total()
            .cmp(&a.queued_total())
            .then_with(|| b.written_total().cmp(&a.written_total()))
    });
    let total = stats.len();
    let mut entries = Vec::new();
    // ~2 octets de structure « [] » + une virgule par entrée.
    let mut size = 2usize;
    let mut omitted = 0usize;
    for s in stats {
        if entries.len() >= CONN_SNAPSHOT_MAX {
            omitted += 1;
            continue;
        }
        let v = s.snapshot();
        // La taille réelle est mesurée sur la forme sérialisée — le
        // budget est une borne dure, pas une estimation de champs.
        let n = serde_json::to_string(&v)
            .map(|x| x.len() + 1)
            .unwrap_or(usize::MAX);
        if size + n > CONN_SNAPSHOT_BUDGET {
            omitted += 1;
            continue;
        }
        size += n;
        entries.push(v);
    }
    json!({
        "total": total,
        "omitted": omitted,
        "entries": entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// Sémantique file vs écriture (revue #629) : `queued_bytes` fond
    /// à la DÉQUEUE du channel — une frame bloquée en write+flush ne
    /// compte plus comme « en file » ; `frames_written` n'est posé
    /// qu'après flush réussi. L'âge de tête est observé à la déqueue.
    #[test]
    fn lane_backlog_vs_written() {
        let lane = LaneStats::default();
        lane.note_enqueued(100);
        lane.note_enqueued(50);
        assert_eq!(lane.queued_bytes.load(Ordering::Relaxed), 150);
        assert_eq!(lane.frames_enq.load(Ordering::Relaxed), 2);

        // Déqueue : le backlog fond même si le flush va piétiner.
        lane.note_dequeued(100, Duration::from_millis(7));
        assert_eq!(lane.queued_bytes.load(Ordering::Relaxed), 50);
        assert_eq!(lane.head_age_ms.load(Ordering::Relaxed), 7);
        assert_eq!(lane.frames_written.load(Ordering::Relaxed), 0);
        assert_eq!(lane.bytes_written.load(Ordering::Relaxed), 0);

        // Écriture réussie : seuls les compteurs « written » bougent.
        lane.note_written(100);
        assert_eq!(lane.frames_written.load(Ordering::Relaxed), 1);
        assert_eq!(lane.bytes_written.load(Ordering::Relaxed), 100);
        assert_eq!(lane.queued_bytes.load(Ordering::Relaxed), 50);

        // pic d'âge conservé pour le diagnostic.
        lane.note_dequeued(50, Duration::from_millis(3));
        assert_eq!(lane.head_age_ms.load(Ordering::Relaxed), 3);
        assert_eq!(lane.head_age_max_ms.load(Ordering::Relaxed), 7);
        assert_eq!(lane.queued_bytes.load(Ordering::Relaxed), 0);
    }
}
