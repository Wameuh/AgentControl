//! Groupes de processus des agents — fin de la fuite d'orphelins (#546).
//!
//! Les adaptateurs ACP ne sont pas des binaires uniques : `codex-acp`
//! = wrapper node (`dist/index.js`) → binaire natif plateforme.
//! `Child::kill` n'envoie SIGKILL qu'au pid du leader — les
//! petits-enfants survivaient, et un démon mort avant son agent
//! reparentait le survivant à init (ppid 1) : ~60 orphelins / 1,6 Go
//! relevés en prod. Trois mécanismes ferment la fuite :
//!
//! 1. `isolate` — chaque spawn d'agent/probe pose `process_group(0)` :
//!    le sous-arbre entier partage un pgid (= pid du leader) ;
//! 2. `kill_tree` — à chaque mort volontaire (fin de session, rm,
//!    stop, sleep, clear, probe, spawn raté) on tue le GROUPE, pas
//!    seulement l'enfant ;
//! 3. `find_orphan_agents` — au boot, scan des orphelins (ppid 1 ou
//!    parent disparu) qui ressemblent à un agent : marqués
//!    `MARKER_ENV` (tout spawn post-#546, env héritée par le
//!    sous-arbre) ou argv[0] correspondant aux commandes connues des
//!    profils (orphelins d'avant le marqueur). Les sessions ne sont
//!    JAMAIS réattachées à un ancien process (le stdio ACP est mort
//!    avec l'ancien démon) — un orphelin est par définition
//!    inutilisable, la reprise passe par session/load.

use std::collections::HashSet;
use std::path::Path;

/// Variable d'env marqueur posée sur chaque spawn d'agent (session ou
/// probe caps, catalogue/coûts) : héritée par tout le sous-arbre —
/// wrapper npm ET binaire natif la portent — elle permet au boot de
/// distinguer un adaptateur orphelin d'un process utilisateur
/// quelconque. La valeur est le pid du démon : un orphelin d'une
/// incarnation précédente porte un pid mort, reconnaissable dans les
/// logs.
pub const MARKER_ENV: &str = "AGENTCONTROL_AGENT_TREE";

/// `(clé, valeur)` à insérer dans les envs d'un spawn.
pub fn marker() -> (&'static str, String) {
    (MARKER_ENV, std::process::id().to_string())
}

/// Place l'enfant dans son propre groupe de processus (pgid = son
/// pid) — unix seulement, no-op ailleurs.
#[cfg(unix)]
pub fn isolate(cmd: &mut tokio::process::Command) {
    cmd.process_group(0);
}
#[cfg(not(unix))]
pub fn isolate(_cmd: &mut tokio::process::Command) {}

/// Idem pour `std::process::Command` (probes synchrones catalogue /
/// coûts).
#[cfg(unix)]
pub fn isolate_std(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}
#[cfg(not(unix))]
pub fn isolate_std(_cmd: &mut std::process::Command) {}

/// Tue l'arbre d'un enfant tokio : killpg sur son groupe (pgid = pid
/// grâce à `isolate`) puis wait du leader pour le récolter. Remplace
/// `Child::kill` partout où l'enfant a été isolé — `Child::kill` ne
/// vise que le pid et laisse les petits-enfants orphelins.
pub async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        kill_group_of(pid);
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// Idem pour `std::process::Child` (probes synchrones).
pub fn kill_tree_std(child: &mut std::process::Child) {
    kill_group_of(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// killpg du groupe de `pid` — pgid = pid pour un enfant isolé. Pour
/// un orphelin quelconque (réconciliation boot) le pgid est lu via
/// getpgid : un petit-enfant survivant a le pgid de son leader mort.
#[cfg(unix)]
fn kill_group_of(pid: u32) {
    unsafe {
        let pgid = libc::getpgid(pid as libc::pid_t);
        if pgid > 0 {
            libc::kill(-pgid, libc::SIGKILL);
        } else {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}
#[cfg(not(unix))]
fn kill_group_of(_pid: u32) {}

/// Tue le groupe de processus d'un orphelin trouvé au boot — même
/// helper que kill_group_of (pgid résolu par getpgid).
#[cfg(unix)]
pub fn kill_orphan(pid: u32) {
    kill_group_of(pid);
}
#[cfg(not(unix))]
pub fn kill_orphan(_pid: u32) {}

/// Basenames à NE PAS retenir comme pattern de profil : les argv[0]
/// génériques (interpréteurs, shells) matcheraient n'importe quel
/// orphelin du même nom — un `node` ou `python3` orphelin n'est pas
/// forcément un agent. Les profils exotiques ainsi passés sont couverts
/// par le marqueur env (spawns post-#546) ; les orphelins pré-marqueur
/// à nom générique restent un cas résiduel assumé.
const GENERIC_BASENAMES: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "node",
    "nodejs",
    "deno",
    "bun",
    "python",
    "python3",
    "ruby",
    "perl",
    "php",
    "java",
    "dotnet",
    "pwsh",
    "powershell",
    "osascript",
    "env",
    "xargs",
    "make",
    "npx",
    "npm",
    "pnpm",
    "yarn",
    "bunx",
    "tsx",
    "ts-node",
    "go",
    "rustc",
    "cargo",
];

/// Patterns d'appariement des orphelins pré-marqueur : file_name de
/// chaque argv[0] candidat de chaque profil, hors basenames génériques.
/// Ex. `codex-acp`, `devin`, `claude`, `cursor-agent`.
pub fn command_patterns<'a>(argvs: impl Iterator<Item = &'a [String]>) -> HashSet<String> {
    argvs
        .filter_map(|argv| argv.first())
        .filter_map(|a0| {
            Path::new(a0)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .filter(|n| n.len() >= 4 && !GENERIC_BASENAMES.iter().any(|g| g.eq_ignore_ascii_case(n)))
        .collect()
}

/// Un orphelin candidat au kill trouvé au boot.
#[derive(Debug)]
pub struct OrphanProc {
    pub pid: u32,
    /// Pourquoi il matche : "marker" (env AGENTCONTROL_AGENT_TREE) ou
    /// "pattern" (argv[0] d'un profil) — pour les logs.
    pub via: &'static str,
    /// argv[0] (ou la commande entière si argv vide) pour le log.
    pub cmdline: String,
}

/// Scanne les process orphelins ressemblant à des agents — unix
/// seulement (sysinfo + /proc). Critères DEUX fois exigeants :
///
/// - orphelin : ppid == 1 (reparenté à init) OU parent disparu de la
///   table (course de scan) — un agent vivant d'un AUTRE démon a pour
///   père ce démon (ppid ≠ 1) et n'est jamais touché ;
/// - agent : env `MARKER_ENV` présent (spawns post-#546 — tout le
///   sous-arbre la porte) OU un arg de la cmdline dont le file_name
///   est dans `patterns` (commandes connues des profils — orphelins
///   d'avant le marqueur).
///
/// `self_pid` est exclu (le démon lui-même a ppid 1 sous supervisord).
/// Le kill est laissé à l'appelant (`kill_orphan`, par groupe).
#[cfg(unix)]
pub fn find_orphan_agents(patterns: &HashSet<String>, self_pid: u32) -> Vec<OrphanProc> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::new()
            .with_cmd(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );
    let mut out = Vec::new();
    for (pid, p) in sys.processes() {
        let pid_u = pid.as_u32();
        if pid_u == self_pid || pid_u <= 1 {
            continue;
        }
        let ppid = p.parent().map(|pp| pp.as_u32()).unwrap_or(0);
        let parent_alive = ppid != 0 && sys.processes().contains_key(&Pid::from_u32(ppid));
        if ppid != 1 && parent_alive {
            continue;
        }
        let marked = p
            .environ()
            .iter()
            .any(|e| e.to_string_lossy().starts_with(&format!("{MARKER_ENV}=")));
        let via = if marked {
            "marker"
        } else {
            let hit = p.cmd().iter().any(|a| {
                Path::new(a)
                    .file_name()
                    .map(|n| patterns.contains(&n.to_string_lossy().into_owned()))
                    .unwrap_or(false)
            });
            if hit {
                "pattern"
            } else {
                continue;
            }
        };
        let cmdline = p
            .cmd()
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_else(|| "?".into());
        out.push(OrphanProc {
            pid: pid_u,
            via,
            cmdline,
        });
    }
    out
}

#[cfg(not(unix))]
pub fn find_orphan_agents(_patterns: &HashSet<String>, _self_pid: u32) -> Vec<OrphanProc> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_skip_generic_basenames() {
        let argvs: Vec<Vec<String>> = vec![
            vec!["codex-acp".into(), "acp".into()],
            vec!["node".into(), "adapter.js".into()],
            vec!["/opt/agents/devin".into(), "acp".into()],
            vec!["python3".into(), "fake.py".into()],
            vec!["sh".into(), "-c".into(), "x".into()],
        ];
        let p = command_patterns(argvs.iter().map(Vec::as_slice));
        assert!(p.contains("codex-acp"));
        assert!(p.contains("devin"));
        assert!(!p.contains("node"));
        assert!(!p.contains("python3"));
        assert!(!p.contains("sh"));
        assert_eq!(p.len(), 2);
    }

    /// Spawn `sh -c 'setsid <cmd> &'` : le process visé devient leader
    /// de son propre groupe (comme les agents isolés au spawn) puis est
    /// orphelin dès que le shell sort — son pid est lu dans
    /// `dir/pidfile`. setsid est requis : sans lui l'orphelin
    /// partagerait le groupe du test et kill_orphan (killpg) tuerait
    /// le test lui-même.
    #[cfg(unix)]
    fn spawn_orphan(dir: &Path, pidfile: &str, cmd: &str) -> u32 {
        let pf = dir.join(pidfile);
        let st = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("setsid {cmd} & echo $! > {}", pf.display()))
            .status()
            .unwrap();
        assert!(st.success());
        for _ in 0..100 {
            if let Ok(t) = std::fs::read_to_string(&pf) {
                if let Ok(p) = t.trim().parse::<u32>() {
                    return p;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("no pid written to {}", pf.display());
    }

    /// Attend que `pid` soit reparenté à init (ppid 1) — /proc only.
    #[cfg(target_os = "linux")]
    fn wait_orphan(pid: u32) {
        for _ in 0..150 {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                // ppid = 1er champ après la dernière ')' (le comm peut
                // contenir des espaces/")").
                if let Some(rp) = stat.rfind(')') {
                    let f: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
                    if f.get(1) == Some(&"1") {
                        return;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("pid {pid} never reparented to init");
    }

    #[cfg(unix)]
    fn pid_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    /// Réconciliation boot (#546) : parmi les orphelins, seuls les
    /// agents sont tués — marqués (env héritée) ou reconnus par un
    /// argv[0] de profil. Les orphelins sans rapport et les process
    /// marqués mais NON orphelins (parent vivant) survivent.
    #[cfg(target_os = "linux")]
    #[test]
    fn boot_reconcile_kills_only_orphan_agents() {
        let dir = std::env::temp_dir().join(format!("ac-orph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sleep_bin = ["/bin/sleep", "/usr/bin/sleep"]
            .iter()
            .find(|p| Path::new(p).exists())
            .expect("sleep binary")
            .to_string();

        // Orphelin marqué : la valeur importe peu, la présence compte.
        let pid_marked = spawn_orphan(
            &dir,
            "marked.pid",
            &format!("env {MARKER_ENV}=1 {sleep_bin} 300"),
        );
        // Orphelin « pattern » : argv[0] file_name dans `patterns`
        // (simule un codex-acp d'avant le marqueur).
        let link = dir.join("codex-acp-orph546");
        std::os::unix::fs::symlink(&sleep_bin, &link).unwrap();
        let pid_pattern = spawn_orphan(&dir, "pattern.pid", &format!("{} 300", link.display()));
        // Témoin orphelin : ni marqueur ni pattern — doit survivre.
        let pid_plain = spawn_orphan(&dir, "plain.pid", &format!("{sleep_bin} 300"));
        // Témoin non-orphelin : marqué mais fils direct du test (ppid
        // vivant) — doit survivre.
        let mut child_alive = std::process::Command::new("env")
            .arg(format!("{MARKER_ENV}=1"))
            .arg(&sleep_bin)
            .arg("300")
            .spawn()
            .unwrap();

        for pid in [pid_marked, pid_pattern, pid_plain] {
            wait_orphan(pid);
        }

        let patterns = HashSet::from(["codex-acp-orph546".to_string()]);
        let found = find_orphan_agents(&patterns, std::process::id());
        let pids: HashSet<u32> = found.iter().map(|o| o.pid).collect();
        assert!(
            pids.contains(&pid_marked),
            "marked orphan missed: {found:?}"
        );
        assert!(
            pids.contains(&pid_pattern),
            "pattern orphan missed: {found:?}"
        );
        assert!(!pids.contains(&pid_plain), "plain orphan wrongly matched");
        assert!(
            !pids.contains(&child_alive.id()),
            "live child wrongly matched"
        );

        for o in &found {
            kill_orphan(o.pid);
        }
        // Les deux orphelins agents sont morts ; les témoins vivent.
        for _ in 0..150 {
            if !pid_alive(pid_marked) && !pid_alive(pid_pattern) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!pid_alive(pid_marked));
        assert!(!pid_alive(pid_pattern));
        assert!(pid_alive(pid_plain));
        assert!(pid_alive(child_alive.id()));

        unsafe {
            libc::kill(pid_plain as i32, libc::SIGKILL);
            libc::kill(child_alive.id() as i32, libc::SIGKILL);
        }
        let _ = child_alive.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
