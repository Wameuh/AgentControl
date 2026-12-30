//! Exécution commune aux sondes de catalogue et de tarifs des modèles.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_secs(25);

/// Appelé dans `spawn_blocking` avec une commande non vide, sans shell.
pub(crate) fn run(argv: &[String]) -> Option<Vec<u8>> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Groupe dédié + marqueur : un timeout ne doit pas laisser
    // d'orphelin (même classe de fuite que les adaptateurs, #546).
    crate::procgroup::isolate_std(&mut command);
    let (mk, mv) = crate::procgroup::marker();
    command.env(mk, mv);
    let mut child = command.spawn().ok()?;
    // stdout lu sur un thread dédié : sans ça un catalogue plus gros
    // que le buffer du pipe bloquerait l'enfant avant sa sortie.
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                crate::procgroup::kill_tree_std(&mut child);
                let _ = reader.join();
                return None;
            }
        }
    };
    // Leader sorti mais des descendants peuvent tenir le pipe
    // (reader.join() pendrait) et survivre dans le groupe isolé —
    // même purge qu'au timeout (#546).
    crate::procgroup::kill_tree_std(&mut child);
    let bytes = reader.join().unwrap_or_default();
    if !status.success() {
        return None;
    }
    Some(bytes)
}

/// Lignes indentées de `devin models` : identifiant et reste de la ligne.
/// Les alias (`aliases:`), titres de famille et instructions sont ignorés.
pub(crate) fn model_rows(out: &str) -> impl Iterator<Item = (&str, &str)> {
    out.lines().filter_map(|line| {
        if !line.starts_with([' ', '\t']) {
            return None;
        }
        let line = line.trim();
        let uid = line.split_whitespace().next()?;
        if !uid
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        {
            return None;
        }
        Some((uid, line[uid.len()..].trim()))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn reads_large_catalogue_and_discards_failed_output() {
        let run_script = |script: &str| run(&["sh".into(), "-c".into(), script.into()]);
        let out = run_script("head -c 1048576 /dev/zero").unwrap();
        assert_eq!(out.len(), 1024 * 1024);
        assert!(run_script("printf partial; exit 1").is_none());
    }
}
