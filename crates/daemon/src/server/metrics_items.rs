//! Cache des items `agentbacklog --list --all` pour `backlog_metrics`
//! (server/metrics.rs) — la réponse RPC agrège lead-time/attente sur
//! les timestamps des items, mais les relire à chaque appel coûte un
//! sous-processus + ~1,8 Mio de JSON (~200 ms sur une file de ~550
//! items, perf-analysis C9) pour des données qui ne changent qu'à la
//! mutation de la DB.
//!
//! Stratégie : le chemin de la DB est résolu comme le CLI
//! (`resolve_db_path` — `$AGENTBACKLOG_DB` sinon
//! `~/.agentbacklog/backlog.db`, `~`/`~user` expandé, relatif → cwd
//! du sous-processus) puis passé en `--db` explicite au `--list` ; le
//! cache (`ItemsCache`, sur `OrchProbe`) est indexé par une empreinte
//! (mtime_ns, taille) des fichiers SQLite `db`/`-wal`/`-shm` plus le
//! chemin. Hit = 3 `stat` ; miss = fetch complet. Toute écriture
//! committée (append WAL ou checkpoint) change l'empreinte →
//! relecture au prochain appel : fraîcheur exacte après mutation,
//! pas de TTL. Aucune lecture SQLite interne — le CLI reste la
//! seule source, le couplage AgentControl↔AgentBacklog est préservé.

use super::orch::Task;
use super::Daemon;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Cache des items `agentbacklog --list --all` servis à
/// `backlog_metrics` — invalidation par empreinte de la DB
/// (`db_fingerprint`), pas de TTL : la fraîcheur est exacte.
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

/// Chemin de la DB agentbacklog résolu comme le CLI — voir
/// `resolve_db_path` pour la correspondance exacte avec
/// `agentbacklog.py`.
fn agentbacklog_db_path(ws: &Path) -> Option<PathBuf> {
    let raw = std::env::var_os("AGENTBACKLOG_DB").map(PathBuf::from);
    resolve_db_path(raw, ws)
}

/// Résolution du chemin DB, calquée sur
/// `Path(os.environ.get("AGENTBACKLOG_DB", DEFAULT_DB)).expanduser()`
/// côté Python — les relatifs étant résolus par le sous-processus
/// dans son cwd (`ws`) :
///   - `AGENTBACKLOG_DB` (`raw`) prime, sinon
///     `~/.agentbacklog/backlog.db` (`std::env::home_dir` = HOME puis
///     repli passwd, comme `Path.home()`) ;
///   - `~`/`~user` expandé (`expand_user` — `os.path.expanduser`) ;
///   - relatif → joint à `ws`, le cwd du sous-processus — puis
///     absolutisé contre le cwd du démon : le `--db` explicite est
///     interprété par le subprocess DANS `ws`, donc un résultat
///     encore relatif (workspace lui-même relatif) serait joint une
///     seconde fois (revue #628).
/// `None` si le chemin final n'est pas UTF-8 — `--db` passe par argv
/// `&str` et `to_string_lossy` corromprait la cible : le caller
/// retombe alors sur la résolution naturelle du CLI, sans cache.
fn resolve_db_path(raw: Option<PathBuf>, ws: &Path) -> Option<PathBuf> {
    let base = match raw {
        Some(v) => v,
        None => std::env::home_dir()?
            .join(".agentbacklog")
            .join("backlog.db"),
    };
    let expanded = expand_user(&base);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(ws).join(&expanded),
            Err(_) => ws.join(expanded),
        }
    };
    joined.to_str()?;
    Some(joined)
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

impl Daemon {
    /// Items `agentbacklog --list --all` pour les agrégats de
    /// `backlog_metrics`, via `ItemsCache` : hit = 3 `stat` sur les
    /// fichiers SQLite (~µs) au lieu du sous-processus + parse de
    /// ~1,8 Mio ; miss = fetch complet puis mise en cache. Le chemin
    /// DB est résolu comme le CLI et passé en `--db` explicite :
    /// empreinte et lecture visent structurellement le même fichier.
    /// Une écriture committée sur la DB (append WAL ou checkpoint)
    /// change l'empreinte → relecture au prochain appel — fraîcheur
    /// exacte après mutation, aucun TTL.
    pub(super) async fn metrics_items(&self, bin: &str, ws: &Path) -> Option<Arc<Vec<Task>>> {
        let Some(db) = agentbacklog_db_path(ws) else {
            // DB non résoluble ou non UTF-8 (le `--db` explicite ne
            // peut pas porter un chemin non-UTF8 sans le corrompre) —
            // repli sur la lecture naturelle du CLI, sans cache.
            return self.orch_tasks(bin, ws).await.map(Arc::new);
        };
        let fp = db_fingerprint(&db);
        if let Some(items) = self.orch.metrics_items.get(fp) {
            return Some(items);
        }
        let items = Arc::new(self.orch_tasks_db(bin, ws, &db).await?);
        self.orch.metrics_items.put(fp, Arc::clone(&items));
        Some(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    /// `workspace` relatif + `AGENTBACKLOG_DB` relatif : le résultat
    /// doit être ABSOLU — le `--db` est interprété par le subprocess
    /// dans son cwd (`ws`), un chemin encore relatif y serait joint
    /// une seconde fois (revue #628, round 2).
    #[test]
    fn resolve_db_path_absolutise_le_relatif() {
        let cwd = std::env::current_dir().unwrap();
        // ws absolu + db relatif → joint sous ws.
        let ws = cwd.join("repo-ws");
        let p = resolve_db_path(Some(PathBuf::from("backlog.db")), &ws).unwrap();
        assert_eq!(p, ws.join("backlog.db"));
        assert!(p.is_absolute());
        // ws RELATIF + db relatif → cwd.join(ws).join(db), absolu.
        let rel_ws = Path::new("repo-relatif");
        let p = resolve_db_path(Some(PathBuf::from("backlog.db")), rel_ws).unwrap();
        assert_eq!(p, cwd.join("repo-relatif/backlog.db"));
        assert!(p.is_absolute());
        // db absolu → inchangé quel que soit ws.
        let p = resolve_db_path(Some(PathBuf::from("/tmp/x.db")), rel_ws).unwrap();
        assert_eq!(p, PathBuf::from("/tmp/x.db"));
        // `~` expandé avant jointure.
        let home = std::env::home_dir().unwrap();
        let p = resolve_db_path(Some(PathBuf::from("~/y.db")), rel_ws).unwrap();
        assert_eq!(p, home.join("y.db"));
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
