//! Pilotage du TUI de l'agent dans un PTY pour les actions absentes de
//! l'ACP — typiquement le `/fork` de Devin (commande interne au REPL, pas
//! de méthode `session/fork` côté `devin acp`).
//!
//! Stratégie : portable-pty alloue le PTY (même patron que `term.rs` —
//! pas de `script(1)`/`stty`, donc portable Linux/macOS et sans dépendance
//! runtime externe) et fixe la taille à 40×120 via `PtySize`. On attend le
//! marqueur de prompt OSC `133;A` émis par le TUI quand la saisie est
//! prête — envoyer plus tôt perd les frappes (flush du tty au chargement
//! de la session) — puis on tape `/fork` + Entrée et on parse l'id natif
//! imprimé (« Run devin -r <id> to launch forked session » ancien
//! format, « Use /resume <id> to open it » récent — voir
//! `find_forked_id`).

use anyhow::{anyhow, Context, Result};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Timeout global du fork TUI (load session + fork + réponse).
const FORK_TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Attente max du marqueur de prompt avant envoi de secours.
const PROMPT_FALLBACK: Duration = Duration::from_secs(25);
/// Attente max du résultat après l'envoi de `/fork`.
const FORK_REPLY_TIMEOUT: Duration = Duration::from_secs(45);

/// Fork `native_id` via le TUI de l'agent ; retourne l'id natif de la
/// session forkée. `bin` = binaire de l'agent (ex. `devin`).
pub async fn fork_via_tui(bin: &str, cwd: &str, native_id: &str) -> Result<String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("openpty for the TUI fork")?;
    let mut cmd = CommandBuilder::new(bin);
    cmd.cwd(cwd);
    cmd.args(["-r", native_id, "--respect-workspace-trust", "false"]);
    // Le TUI a besoin d'un TERM pour rendre et émettre ses OSC.
    cmd.env("TERM", "xterm-256color");
    let child = pair.slave.spawn_command(cmd).context("spawn agent TUI")?;
    // Le slave doit être fermé côté parent : sans ça le master ne voit
    // jamais EOF à la mort du TUI.
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().context("pty reader")?;
    let mut writer = pair.master.take_writer().context("pty writer")?;

    // Le Read du master PTY est bloquant → thread dédié qui pousse les
    // trames dans une file bornée (même patron que `term.rs`). À la fin
    // du thread le sender est droppé → `rx.recv()` rend `None` = EOF.
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let child = std::sync::Mutex::new(child);

    let mut raw: Vec<u8> = Vec::new();
    // Sortie reçue APRÈS l'envoi de /fork — c'est là seulement qu'on cherche
    // le résultat (l'historique rejoué peut contenir un ancien "forked").
    let mut post: Vec<u8> = Vec::new();
    let mut sent = false;
    let mut sent_at = Instant::now();
    let t0 = Instant::now();
    let deadline = t0 + FORK_TOTAL_TIMEOUT;

    let result = loop {
        let now = Instant::now();
        if now >= deadline {
            break Err(anyhow!("TUI fork timeout"));
        }
        if sent && now.duration_since(sent_at) > FORK_REPLY_TIMEOUT {
            break Err(anyhow!("no /fork response (timeout)"));
        }
        let slice = (deadline - now).min(Duration::from_millis(400));
        match tokio::time::timeout(slice, rx.recv()).await {
            Ok(Some(chunk)) => {
                raw.extend_from_slice(&chunk);
                if sent {
                    post.extend_from_slice(&chunk);
                }
            }
            // Le reader s'est arrêté = TUI mort (slave fermé → EIO/EOF).
            Ok(None) => break Err(anyhow!("the TUI exited without forking")),
            Err(_) => {}
        }

        // Prompt prêt : le TUI émet OSC 133;A à chaque cycle de saisie.
        // (fallback 25 s si le marqueur n'arrive jamais.)
        if !sent && (memmem(&raw, b"133;A") || now.duration_since(t0) > PROMPT_FALLBACK) {
            for b in b"/fork" {
                // Quelques octets : le write PTY ne peut pas remplir le
                // buffer d'entrée du slave — pas besoin de thread writer.
                writer.write_all(&[*b])?;
                writer.flush()?;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            writer.write_all(b"\r")?;
            writer.flush()?;
            sent = true;
            sent_at = Instant::now();
        }

        if sent {
            let clean = strip_ansi(&post);
            if let Some(id) = find_forked_id(&clean) {
                break Ok(id);
            }
            if let Some(msg) = fork_error(&clean) {
                break Err(anyhow!(msg));
            }
        }
    };

    // Master fermé (drop ci-dessous) → SIGHUP au groupe fg du PTY ;
    // kill explicite + reap borné en file de sûreté (un TUI qui
    // survivrait au SIGHUP ne doit pas fuiter).
    drop(writer);
    drop(pair.master);
    {
        let mut c = child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = c.kill();
    }
    let _ = crate::term::reap(&child);
    result
}

/// Erreur de fork reconnaissable dans la sortie TUI nettoyée.
fn fork_error(clean: &str) -> Option<&'static str> {
    [
        ("Failed to fork", "the TUI refused the fork"),
        (
            "already open in another process",
            "native session locked by another process",
        ),
        ("already in use", "native session locked by another process"),
        (
            "Unknown command: /fork",
            "this agent version does not know /fork",
        ),
        (
            "No conversation to fork yet",
            "the session has no conversation to fork",
        ),
    ]
    .iter()
    .find(|(pat, _)| clean.contains(pat))
    .map(|(_, msg)| *msg)
}

/// Recherche l'id natif de la session forkée dans le texte nettoyé.
/// Deux formats de sortie selon la version du TUI :
///
/// - ancien : « Run devin -r <id> to launch forked session »
/// - récent : « Use /resume <id> to open it » (sous « Session forked »)
///
/// Chaque ancre est essayée à toutes ses occurrences : la liste des
/// commandes (« /resume [session-id] … ») peut rendre le même motif
/// avant la vraie ligne de résultat — le candidat est validé par
/// charset et rejeté s'il n'est pas un id plausible.
fn find_forked_id(clean: &str) -> Option<String> {
    [
        ("devin -r ", " to launch forked"),
        ("/resume ", " to open it"),
    ]
    .iter()
    .find_map(|(anchor, tail)| {
        clean.match_indices(anchor).find_map(|(i, _)| {
            let start = i + anchor.len();
            let end = clean[start..].find(tail).map(|e| start + e)?;
            let id = clean[start..end].trim();
            (valid_native_id(id)).then(|| id.to_string())
        })
    })
}

/// Id natif plausible : slug alphanumérique + tirets, borné.
fn valid_native_id(id: &str) -> bool {
    !id.is_empty() && id.len() < 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `needle` dans `hay` (memmem minimal, pas de dépendance).
fn memmem(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// Retire CSI (`ESC [ … @-~`) et OSC (`ESC ] … BEL|ESC\`) d'un flux PTY.
fn strip_ansi(raw: &[u8]) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0x1b && i + 1 < raw.len() {
            match raw[i + 1] {
                b'[' => {
                    i += 2;
                    while i < raw.len() && !(0x40..=0x7e).contains(&raw[i]) {
                        i += 1;
                    }
                    i += 1;
                }
                b']' => {
                    i += 2;
                    while i < raw.len() {
                        if raw[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if raw[i] == 0x1b && i + 1 < raw.len() && raw[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => i += 2,
            }
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_forked_id() {
        let clean = " ✓ Session forked\r\n   Run devin -r elite-anise to launch forked session\r\n";
        assert_eq!(find_forked_id(clean).as_deref(), Some("elite-anise"));
        // Format récent (devin ≥ ~3000.16) : « Use /resume <id> to open it ».
        let clean2 = " ✓ Session forked\r\n   Use /resume hill-bolt to open it\r\n";
        assert_eq!(find_forked_id(clean2).as_deref(), Some("hill-bolt"));
        // La liste des commandes cite « /resume [session-id] » avant le
        // résultat — le candidat invalide est sauté, le vrai id gagne.
        let clean3 = " /resume [session-id]  Resume a previous session\r\n ✓ Session forked\r\n   Use /resume hill-bolt to open it\r\n";
        assert_eq!(find_forked_id(clean3).as_deref(), Some("hill-bolt"));
        assert_eq!(find_forked_id("no fork here"), None);
        assert_eq!(find_forked_id("devin -r bogus id! to launch forked"), None);
        assert_eq!(find_forked_id("Use /resume bogus id! to open it"), None);
    }

    #[test]
    fn ansi_stripped() {
        let raw = b"\x1b[2Jok \x1b]133;A\x07prompt\x1b[?2026h end";
        assert_eq!(strip_ansi(raw), "ok prompt end");
    }

    /// Intégration : un faux TUI shell émet OSC `133;A`, lit une ligne
    /// puis répond "Run devin -r <id> to launch forked session". Couvre
    /// tout le chemin PTY portable-pty (openpty → prompt → /fork →
    /// parse → cleanup), sans dépendre d'un `devin` réel.
    #[cfg(unix)]
    #[tokio::test]
    async fn fork_via_tui_fake_tui() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ac-tui-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-tui.sh");
        // read -r attend la ligne /fork (\r → NL par icrnl) ; le sleep
        // final laisse le temps au kill de cleanup de se faire.
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf '\\033]133;A\\007'\nIFS= read -r line\nprintf 'Session forked\\r\\n   Run devin -r fake-pty-id to launch forked session\\r\\n'\nsleep 5\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let id = fork_via_tui(fake.to_str().unwrap(), "/tmp", "native-x")
            .await
            .expect("fork via fake TUI");
        assert_eq!(id, "fake-pty-id");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
