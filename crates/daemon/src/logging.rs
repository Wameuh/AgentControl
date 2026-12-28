//! Logging : stderr (capturé par supervisord → `docker logs`) + fichier
//! journalier persistant `<root>/logs/daemon.log.YYYY-MM-DD` (14 conservés).
//!
//! Le fichier survit aux restarts du démon et aux recréations du conteneur
//! (root bind-mounté) — c'est lui qui permet de comprendre post-mortem
//! pourquoi le démon s'est arrêté (signal, panic, erreur fatale).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::Level;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};

/// Initialise tracing. Le guard retourné flush le writer fichier non-bloquant
/// à son drop — le garder vivant jusqu'à la fin de main, sinon les derniers
/// logs d'un arrêt brutal peuvent être perdus.
pub fn init(root: &Path) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let log_dir = root.join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    // Option<Layer> : repli stderr-only si le fichier ne peut pas être créé.
    let (file_layer, guard) = match tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("daemon.log")
        .max_log_files(14)
        .build(&log_dir)
    {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            (
                Some(fmt::layer().with_ansi(false).with_writer(writer)),
                Some(guard),
            )
        }
        Err(e) => {
            eprintln!("agentcontrol-daemon: log file unavailable ({e}) — stderr only");
            (None, None)
        }
    };

    let stderr_layer = fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr);

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .with(file_layer)
        .init();

    install_panic_hook();
    guard
}

/// Fichier journal courant : le `daemon.log.<date>` au nom le plus élevé
/// (les dates ISO trient chronologiquement ; `daemon.log` nu toléré par
/// robustesse). Le suffixe est filtré sur `\d{4}-\d{2}-\d{2}` — un
/// résiduel `daemon.log.bak`/`.old` trierait au-dessus des noms datés
/// et serait taillé indéfiniment. None = répertoire absent ou vide.
pub fn current_log_file(root: &Path) -> Option<(String, PathBuf)> {
    let dir = root.join("logs");
    let mut best: Option<(String, PathBuf)> = None;
    for e in std::fs::read_dir(&dir).ok()? {
        let Ok(e) = e else { continue };
        let name = e.file_name().to_string_lossy().to_string();
        let dated = name.strip_prefix("daemon.log.").is_some_and(|s| {
            s.len() == 10
                && s.bytes().enumerate().all(|(i, b)| {
                    if i == 4 || i == 7 {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                })
        });
        if !(name == "daemon.log" || dated) {
            continue;
        }
        if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if best
            .as_ref()
            .map(|(n, _)| name.as_str() > n.as_str())
            .unwrap_or(true)
        {
            best = Some((name, e.path()));
        }
    }
    best
}

/// Tranche de lecture pour le suivi live (RPC `daemon_log_tail`) :
/// `incremental` = le client connaît déjà `offset` dans ce fichier →
/// lit [offset, offset+limit) ; sinon (premier appel, rotation, offset
/// invalide) → dernière page de `limit` octets. Ne renvoie que des
/// lignes complètes (coupe au dernier '\n' ; une ligne partielle en
/// cours d'écriture est retenue pour le poll suivant). Renvoie
/// (données UTF-8, nouvel offset absolu dans le fichier).
pub fn tail_slice(path: &Path, incremental: bool, offset: u64, limit: u64) -> (String, u64) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return (String::new(), offset);
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    // Incrémental réel seulement si l'offset tient dans le fichier —
    // offset > taille (rotation/troncature) retombe sur la dernière page.
    let incremental = incremental && offset <= size;
    let (start, end) = if incremental {
        (offset, size.min(offset.saturating_add(limit)))
    } else {
        // Dernière page : en mode reset on purge aussi la première
        // ligne partielle (la fenêtre peut commencer au milieu d'une
        // ligne) — repérée par drop_head dans cut_lines.
        (size.saturating_sub(limit), size)
    };
    if start >= end {
        return (String::new(), if incremental { offset } else { size });
    }
    let mut buf = vec![0u8; (end - start) as usize];
    if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut buf).is_err() {
        return (String::new(), offset);
    }
    // drop_head seulement si la fenêtre démarre au milieu du fichier —
    // start == 0 est une vraie frontière de ligne.
    cut_lines(&buf, start, !incremental && start > 0)
}

/// Découpe `buf` (octets lus depuis `base` dans le fichier) en lignes
/// complètes : `drop_head` purge la première ligne partielle (début de
/// fenêtre de tail au milieu d'une ligne). Renvoie (texte, offset absolu
/// juste après la dernière ligne émise). Aucune ligne complète émise →
/// offset de fin de fenêtre en reset (on ne rejoue pas la même page
/// indéfiniment), offset inchangé en incrémental (attente de la fin de
/// ligne).
fn cut_lines(buf: &[u8], base: u64, drop_head: bool) -> (String, u64) {
    let mut lo = 0usize;
    if drop_head {
        match buf.iter().position(|&b| b == b'\n') {
            Some(i) => lo = i + 1,
            // Fenêtre sans aucun '\n' : rien d'exploitable — en reset on
            // avance quand même à end (le cas est pathologique : une
            // ligne > limit), en incrémental on attend sa complétion.
            None => return (String::new(), base + buf.len() as u64),
        }
    }
    match buf.iter().rposition(|&b| b == b'\n') {
        Some(i) if i >= lo => (
            String::from_utf8_lossy(&buf[lo..=i]).into_owned(),
            base + i as u64 + 1,
        ),
        // Le seul '\n' était dans la tête purgée (ligne > limit) : on
        // saute la fenêtre plutôt que de rejouer la même page. Sans
        // '\n' du tout en incrémental (lo == 0) : on attend la fin de
        // ligne — offset inchangé.
        _ => (
            String::new(),
            base + if lo > 0 { buf.len() as u64 } else { 0 },
        ),
    }
}

// ---------------------------------------------------------------------------
// Stderr des agents
// ---------------------------------------------------------------------------

/// Niveau de log attribué à une ligne de stderr d'agent. Les agents
/// (devin, claude…) émettent leurs spans tracing internes sur stderr —
/// des centaines de lignes `INFO …` par minute en exploitation, sans
/// valeur diagnostique pour le démon. On trie par NIVEAU de la ligne
/// (jamais par pattern de contenu fragile) : WARN/ERROR/panic restent
/// visibles, INFO/DEBUG/TRACE sont déclassés en debug (hors filtre
/// `info` par défaut → n'apparaissent qu'avec `RUST_LOG=debug` ou une
/// directive ciblée `RUST_LOG=agentcontrol_daemon=debug`).
/// Une ligne sans niveau reconnu garde info! : un stderr exotique
/// (panic partiel, trace C…) ne doit pas devenir invisible.
pub fn stderr_level(line: &str) -> Level {
    // Les agents peuvent colorer leurs niveaux (`\x1b[31mERROR\x1b[0m`
    // — acp-claude émet du ANSI) : on classe sur la ligne STRIPPÉE,
    // la ligne journalisée reste inchangée.
    let line = strip_ansi(line);
    let line = line.as_ref();
    // Préfixe de niveau explicite en TÊTE de ligne, casse libre —
    // évalué AVANT les marqueurs : « error: invalid INFO record »
    // doit rester ERROR, pas DEBUG. Couvre `eprintln!("error: …")`,
    // `INFO: …`, `warning: …` des CLI.
    let first = line
        .trim_start()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    match first.to_ascii_lowercase().as_str() {
        "error" | "fatal" | "panic" => return Level::ERROR,
        "warn" | "warning" => return Level::WARN,
        "info" | "debug" | "trace" => return Level::DEBUG,
        _ => {}
    }
    // Panique Rust : « thread '…' panicked at … » — « panicked » n'est
    // pas un mot entier « panic ». Contrôlée AVANT les marqueurs
    // INFO/DEBUG/TRACE : une panic cite « INFO » dans son payload
    // reste une ERROR — un crash ne doit jamais être déclassé.
    if line.contains("panicked") || line.contains("panics at") {
        return Level::ERROR;
    }
    // Jeton de niveau en mot entier — le format tracing fmt pose
    // «  INFO cible: msg », « WARN … », « ERROR … » ; la forme
    // « [INFO] msg » est couverte par le suiveur `]`.
    for (tok, lvl) in [
        ("ERROR", Level::ERROR),
        ("FATAL", Level::ERROR),
        ("WARN", Level::WARN),
        ("INFO", Level::DEBUG),
        ("DEBUG", Level::DEBUG),
        ("TRACE", Level::DEBUG),
    ] {
        if has_level_marker(line, tok) {
            return lvl;
        }
    }
    Level::INFO
}

/// Retire les séquences ANSI CSI (`ESC [ params final`, SGR `…m`
/// inclus) — `Cow::Borrowed` quand la ligne est déjà propre.
fn strip_ansi(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('\x1b') {
        return std::borrow::Cow::Borrowed(s);
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        // CSI : ESC '[' … octet final dans 0x40..=0x7E
        if b[i] == 0x1b && b.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                j += 1;
            }
            i = if j < b.len() { j + 1 } else { b.len() };
            continue;
        }
        // Autre échappement court (ESC + 1 octet) : on saute le ESC.
        if b[i] == 0x1b {
            i += 1;
            continue;
        }
        // Copie jusqu'au prochain ESC ou fin — par tranches UTF-8
        // sûres (on ne coupe jamais au milieu d'un caractère).
        let start = i;
        while i < b.len() && b[i] != 0x1b {
            i += 1;
        }
        out.push_str(&s[start..i]);
    }
    std::borrow::Cow::Owned(out)
}

/// `word` apparaît-il dans `hay` comme MARQUEUR de niveau : mot
/// entier (frontières non-alphanumériques, `_` inclus — un target
/// `chisel_agent::session_db` ne doit pas matcher un jeton coupé)
/// ET suivi de ` `/`\t`/`:`/`]` ou de la fin de ligne. Le suiveur exclut
/// `=` : « Set DEBUG=1 for details » n'est pas une ligne de niveau
/// DEBUG mais du texte libre — sans cette garde, tout stderr
/// mentionnant un niveau en prose serait déclassé à tort.
fn has_level_marker(hay: &str, word: &str) -> bool {
    let b = hay.as_bytes();
    let w = word.as_bytes();
    let mut i = 0;
    while let Some(p) = hay[i..].find(word).map(|p| p + i) {
        let end = p + w.len();
        let before_ok = p == 0 || !is_word_byte(b[p - 1]);
        let after_ok = match b.get(end) {
            None => true,
            Some(&c) => !is_word_byte(c) && matches!(c, b' ' | b'\t' | b':' | b'\r' | b']'),
        };
        if before_ok && after_ok {
            return true;
        }
        i = p + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Durée lisible pour les résumés (« 1h », « 30min », « 45s ») —
/// `{:?}` sur Duration affiche « 3600s », illisible dans un journal.
fn fmt_window(d: Duration) -> String {
    let s = d.as_secs();
    if s % 3600 == 0 {
        format!("{}h", s / 3600)
    } else if s % 60 == 0 {
        format!("{}min", s / 60)
    } else {
        format!("{s}s")
    }
}

/// Journalise une ligne de stderr d'agent à son niveau déduit
/// ([`stderr_level`]) — le miroir stderr du spawn (`session/agent.rs`)
/// passe par ici pour que la politique de niveau soit centralisée.
pub fn agent_stderr(sid: &str, line: &str) {
    match stderr_level(line) {
        Level::ERROR => tracing::error!("[{sid} stderr] {line}"),
        Level::WARN => tracing::warn!("[{sid} stderr] {line}"),
        Level::INFO => tracing::info!("[{sid} stderr] {line}"),
        _ => tracing::debug!("[{sid} stderr] {line}"),
    }
}

// ---------------------------------------------------------------------------
// Warns cycliques
// ---------------------------------------------------------------------------

/// Fenêtre du résumé anti-répétition : une clé déjà émise ne produit
/// qu'un « ×N » par fenêtre au plus — l'incident reste visible sans
/// qu'une condition permanente ne noie le journal (ex. « usage scan »
/// à chaque passage du janitor sur une session en échec). Doit rester
/// SUPÉRIEURE à l'intervalle du janitor (`retention.interval_secs`,
/// 600 s par défaut) : en dessous, chaque passage ré-émettrait un
/// résumé et la déduplication ne réduirait rien en configuration
/// réelle — 1 h ⇒ ~1 ligne/heure au lieu d'1 ligne/10 min.
pub const REPEAT_SUMMARY_WINDOW: Duration = Duration::from_secs(3600);

#[derive(Debug)]
struct WarnRepeat {
    /// Occurrences depuis le dernier résumé émis.
    count: u64,
    last_summary: Instant,
}

/// Déduplique les warns identiques cycliques ([`WarnLimiter::warn`]).
/// `Clone` = handle partagé — le store qui le porte (ex.
/// [`crate::usage::UsageStore`]) clone son Arc interne.
#[derive(Clone)]
pub struct WarnLimiter {
    inner: Arc<Mutex<HashMap<String, WarnRepeat>>>,
    window: Duration,
}

impl Default for WarnLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl WarnLimiter {
    /// Limiteur à fenêtre par défaut ([`REPEAT_SUMMARY_WINDOW`]).
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            window: REPEAT_SUMMARY_WINDOW,
        }
    }

    /// Fenêtre custom — pour les tests.
    #[cfg(test)]
    pub fn with_window(window: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            window,
        }
    }

    /// `warn!` dédupliqué par `key` (typiquement le message complet) :
    /// la première occurrence part telle quelle ; les répétitions sont
    /// comptées et un résumé « (×N en Ts) » n'est émis qu'une fois par
    /// fenêtre. Retourne true si une ligne a été émise (première
    /// occurrence ou résumé) — false = répétition silencieuse.
    pub fn warn(&self, key: &str, msg: &str) -> bool {
        enum Verdict {
            Emit,
            Summarize(u64),
            Skip,
        }
        let now = Instant::now();
        let verdict = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Borne défensive : des clés volatiles (chemins tmp,
            // timestamps) ne doivent pas faire gonfler le map — au-delà
            // on repart à neuf, les compteurs sont indicatifs.
            if g.len() > 1024 {
                g.clear();
            }
            match g.get_mut(key) {
                None => {
                    g.insert(
                        key.to_string(),
                        WarnRepeat {
                            count: 0,
                            last_summary: now,
                        },
                    );
                    Verdict::Emit
                }
                Some(r) => {
                    r.count += 1;
                    if now.duration_since(r.last_summary) >= self.window {
                        r.last_summary = now;
                        let n = r.count;
                        r.count = 0;
                        Verdict::Summarize(n)
                    } else {
                        Verdict::Skip
                    }
                }
            }
        };
        match verdict {
            Verdict::Emit => {
                tracing::warn!("{msg}");
                true
            }
            Verdict::Summarize(n) => {
                tracing::warn!("{msg} — {n} répétition(s) sur {}", fmt_window(self.window));
                true
            }
            Verdict::Skip => false,
        }
    }
}

/// Logge les panics (fichier + stderr via tracing) puis délègue au hook par
/// défaut qui imprime sur stderr. Sans ça, un panic dans une tâche tokio
/// tue la tâche silencieusement, et un panic dans main ne laisse qu'une
/// trace stderr volatile.
fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // force_capture : capture() honore RUST_BACKTRACE (absente sous
        // supervisord) → backtrace vide justement au moment du crash.
        let bt = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic: {info}\n{bt}");
        prev(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn current_log_picks_latest_dated() {
        let dir = std::env::temp_dir().join(format!("ac-logtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        write(&dir.join("logs"), "daemon.log.2026-11-08", "old\n");
        write(&dir.join("logs"), "daemon.log.2026-11-09", "new\n");
        write(&dir.join("logs"), "daemon.log.bak", "ignore\n");
        write(&dir.join("logs"), "client.log", "ignore\n");
        let (name, _) = current_log_file(&dir).unwrap();
        assert_eq!(name, "daemon.log.2026-11-09");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_slice_incremental_and_rotation() {
        let dir = std::env::temp_dir().join(format!("ac-slicetest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 3 lignes complètes + une partielle en cours d'écriture.
        let p = write(&dir, "f.log", "l1\nl2\nl3\npartial");
        // Premier appel (non incrémental) : dernière page, tête et queue
        // partielles purgées → lignes complètes seulement.
        let (d, off) = tail_slice(&p, false, 0, 1024);
        assert_eq!(d, "l1\nl2\nl3\n");
        assert_eq!(off, 9); // après "l3\n" — "partial" retenu
                            // Incrémental : rien de nouveau tant que la ligne n'est pas finie.
        let (d, off2) = tail_slice(&p, true, off, 1024);
        assert_eq!((d.as_str(), off2), ("", 9));
        // La ligne se complète → émise au poll suivant.
        std::fs::write(&p, "l1\nl2\nl3\npartial\n").unwrap();
        let (d, off3) = tail_slice(&p, true, off2, 1024);
        assert_eq!(d, "partial\n");
        assert_eq!(off3, 17);
        // Offset invalide (> taille) → retombe sur la dernière page.
        let (d, _) = tail_slice(&p, true, 999, 1024);
        assert!(d.contains("l3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stderr_level_demotes_agent_info_spans() {
        // Span tracing interne d'agent — le bruit à 82 % du journal.
        assert_eq!(
            stderr_level(
                "2026-12-28T07:33:22.123Z  INFO chisel_agent::session_db: close time.busy=1.78ms time.idle=74.9µs"
            ),
            Level::DEBUG
        );
        assert_eq!(stderr_level("DEBUG toolbox::exec: poll"), Level::DEBUG);
        assert_eq!(stderr_level("  TRACE somewhere: x"), Level::DEBUG);
        // warn/error/panic restent visibles.
        assert_eq!(
            stderr_level("2026-12-28T07:33:22Z ERROR agent: boom"),
            Level::ERROR
        );
        assert_eq!(stderr_level("WARN rate limit reached"), Level::WARN);
        assert_eq!(
            stderr_level("thread 'main' panicked at src/main.rs:1:1"),
            Level::ERROR
        );
        // Une panic prime sur un marqueur INFO/DEBUG cité dans son
        // payload — un crash reste visible.
        assert_eq!(
            stderr_level("thread 'main' panicked at src/x.rs:1:1: invalid INFO record"),
            Level::ERROR
        );
        assert_eq!(
            stderr_level("thread 'w' panicked at a.rs:2:2: DEBUG context lost"),
            Level::ERROR
        );
        // Préfixes CLI usuels, casse libre.
        assert_eq!(stderr_level("error: connection refused"), Level::ERROR);
        assert_eq!(stderr_level("Error: auth failed"), Level::ERROR);
        assert_eq!(stderr_level("warning: deprecated flag"), Level::WARN);
        // Ligne sans niveau → info! (comportement historique préservé).
        assert_eq!(stderr_level("plain agent output"), Level::INFO);
        // Mot entier seulement : « INFORMATION » ne matche pas INFO.
        assert_eq!(stderr_level("INFORMATION notice"), Level::INFO);
        // INFO dans le message d'une ligne WARN → WARN gagne (itéré
        // d'abord) — visible, direction conservative.
        assert_eq!(stderr_level("WARN foo: got INFO back"), Level::WARN);
        // « DEBUG=1 » n'est pas un marqueur de niveau — texte libre.
        assert_eq!(stderr_level("Set DEBUG=1 for details"), Level::INFO);
        assert_eq!(stderr_level("run with TRACE=1 to see more"), Level::INFO);
        // Forme « LEVEL: message » reconnue.
        assert_eq!(stderr_level("INFO: agent notice"), Level::DEBUG);
        assert_eq!(stderr_level("ERROR: auth failed"), Level::ERROR);
        // Niveaux ANSI (acp-claude coloré) — classés sur la forme
        // strippée, la ligne journalisée garde ses codes.
        assert_eq!(
            stderr_level("\u{1b}[31mERROR\u{1b}[0m backend died"),
            Level::ERROR
        );
        assert_eq!(
            stderr_level("\u{1b}[33mWARN\u{1b}[0m quota low"),
            Level::WARN
        );
        assert_eq!(
            stderr_level("\u{1b}[32mINFO\u{1b}[0m chisel_agent::db: close"),
            Level::DEBUG
        );
        // Forme « [LEVEL] message ».
        assert_eq!(stderr_level("[INFO] routine notice"), Level::DEBUG);
        assert_eq!(stderr_level("[ERROR] boom"), Level::ERROR);
        // Préfixe explicite prioritaire sur les marqueurs cités dans
        // le message — une ligne error/warn ne doit JAMAIS être
        // déclassée par un « INFO »/« DEBUG » de son texte.
        assert_eq!(stderr_level("error: invalid INFO record"), Level::ERROR);
        assert_eq!(stderr_level("warning: TRACE may leak secrets"), Level::WARN);
        assert_eq!(
            stderr_level("error: unrecognized argument INFO"),
            Level::ERROR
        );
        // Préfixes minuscules info:/debug:/trace: déclassés aussi.
        assert_eq!(stderr_level("info: routine notice"), Level::DEBUG);
        assert_eq!(stderr_level("debug: verbose detail"), Level::DEBUG);
    }

    #[test]
    fn warn_limiter_first_then_summaries() {
        let l = WarnLimiter::with_window(Duration::from_millis(30));
        // 1ʳᵉ occurrence : émise (comportement = warn! normal).
        assert!(l.warn("k", "boom"));
        // Répétitions dans la fenêtre : silencieuses.
        assert!(!l.warn("k", "boom"));
        assert!(!l.warn("k", "boom"));
        std::thread::sleep(Duration::from_millis(40));
        // Fenêtre écoulée : résumé « ×N » puis recompte à zéro.
        assert!(l.warn("k", "boom"));
        assert!(!l.warn("k", "boom"));
        // Clé distincte : toujours émise immédiatement.
        assert!(l.warn("other", "boom"));
    }

    #[test]
    fn tail_slice_window_drops_partial_head() {
        let dir = std::env::temp_dir().join(format!("ac-win-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Fenêtre de 8 octets sur un fichier plus grand : [12..20) =
        // "cc\ndddd\n" — la ligne « cc » (queue de "cccc") est purgée.
        let p = write(&dir, "f.log", "aaaa\nbbbb\ncccc\ndddd\n");
        let (d, off) = tail_slice(&p, false, 0, 8);
        assert_eq!(d, "dddd\n");
        assert_eq!(off, 20);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
