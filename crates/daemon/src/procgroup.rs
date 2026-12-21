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

/// Tue le groupe de processus d'un orphelin trouvé au boot — uniquement
/// quand le groupe est PROUVÉ dédié à l'arbre de l'agent :
///
/// - `via == "marker"` : spawn post-#546 isolé par `process_group(0)`
///   → le pgid ne contient que la descendance de ce spawn ;
/// - `pgid == pid` : le process est lui-même leader de groupe
///   (setsid/isolation) → le groupe ne peut contenir que sa
///   descendance.
///
/// Sinon — orphelin « pattern » pré-#546 qui n'a jamais été isolé et
/// partage le pgid de l'ancien démon ou d'un shell — on se limite à
/// SIGKILL sur le pid : un killpg pourrait atteindre des processus
/// sans rapport (jobs siblings, autre démon). Les autres membres du
/// groupe sont de toute façon ré-examinés un par un par le scan.
#[cfg(unix)]
pub fn kill_orphan(o: &OrphanProc) {
    let dedicated = o.via == "marker" || o.pgid == o.pid as libc::pid_t;
    unsafe {
        if dedicated && o.pgid > 0 {
            libc::kill(-o.pgid, libc::SIGKILL);
        } else {
            libc::kill(o.pid as libc::pid_t, libc::SIGKILL);
        }
    }
}
#[cfg(not(unix))]
pub fn kill_orphan(_o: &OrphanProc) {}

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
    // « agent » est un alias générique documenté (cursor) avec
    // collision possible — un exe `agent` sans rapport ne doit pas
    // devenir une cible.
    "agent",
];

/// Interpréteurs/lanceurs : quand argv[0] en est un, les arguments
/// suivants sont inspectés pour reconnaître un wrapper (ex.
/// `node /…/@agentclientprotocol/codex-acp/dist/index.js` — le
/// file_name d'argv[1] est `index.js`, le nom du paquet n'apparaît
/// que comme COMPOSANT de chemin).
const INTERPRETERS: &[&str] = &[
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
    "osascript",
    "env",
    "xargs",
    "npx",
    "npm",
    "pnpm",
    "yarn",
    "bunx",
    "tsx",
    "ts-node",
    "make",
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
    /// pgid du process au moment du scan (getpgid) — sert à décider
    /// si killpg est sûr (`kill_orphan`).
    pub pgid: i32,
    /// Pourquoi il matche : "marker" (env AGENTCONTROL_AGENT_TREE) ou
    /// "pattern" (commande d'un profil) — pour les logs.
    pub via: &'static str,
    /// argv[0] (ou « ? » si argv vide) pour le log.
    pub cmdline: String,
}

/// Scanne les process orphelins ressemblant à des agents — unix
/// seulement (sysinfo + /proc). Critères DEUX fois exigeants :
///
/// - orphelin : ppid == 1 (reparenté à init) OU parent disparu de la
///   table (course de scan) — un agent vivant d'un AUTRE démon a pour
///   père ce démon (ppid ≠ 1) et n'est jamais touché ;
/// - agent : env `MARKER_ENV` présent (spawns post-#546 — tout le
///   sous-arbre la porte) OU la cmdline ressemble à une commande de
///   profil : file_name de argv[0] dans `patterns`, ou — seulement
///   quand argv[0] est un interpréteur connu — un composant de chemin
///   ('/'-séparé) d'un argument ultérieur dans `patterns` (wrapper
///   `node …/codex-acp/dist/index.js`).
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
        let cmd = p.cmd();
        let via = if marked {
            "marker"
        } else {
            let basename = |a: &std::ffi::OsString| {
                Path::new(a)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            };
            let argv0 = cmd.first().and_then(basename);
            let hit = argv0
                .as_ref()
                .map(|n| patterns.contains(n))
                .unwrap_or(false)
                || (argv0
                    .as_ref()
                    .map(|n| INTERPRETERS.iter().any(|g| g.eq_ignore_ascii_case(n)))
                    .unwrap_or(false)
                    && cmd.iter().skip(1).any(|a| {
                        // Composant de chemin exact (« codex-acp » dans
                        // « …/@agentclientprotocol/codex-acp/dist/… »)
                        // — pas de substring : « index.js » ou une
                        // valeur utilisateur contenant le nom ne
                        // matchent pas.
                        a.to_string_lossy().split('/').any(|c| patterns.contains(c))
                    }));
            if hit {
                "pattern"
            } else {
                continue;
            }
        };
        let pgid = unsafe { libc::getpgid(pid_u as libc::pid_t) };
        let cmdline = cmd
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_else(|| "?".into());
        out.push(OrphanProc {
            pid: pid_u,
            pgid,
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

    /// Spawn `sh -c '<cmd> &'` : le process visé est orphelin dès que
    /// le shell sort — son pid est lu dans `dir/pidfile`. setsid=true
    /// en fait un leader de groupe dédié (comme les agents isolés au
    /// spawn) ; setsid=false le laisse dans le groupe du test — le
    /// cas « orphelin legacy » qui partage le pgid d'un tiers.
    #[cfg(unix)]
    fn spawn_orphan(dir: &Path, pidfile: &str, cmd: &str, setsid: bool) -> u32 {
        let pf = dir.join(pidfile);
        let prefix = if setsid { "setsid " } else { "" };
        let st = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{prefix}{cmd} & echo $! > {}", pf.display()))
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
            true,
        );
        // Orphelin « pattern » : argv[0] file_name dans `patterns`
        // (simule un codex-acp d'avant le marqueur), groupe dédié.
        let link = dir.join("codex-acp-orph546");
        std::os::unix::fs::symlink(&sleep_bin, &link).unwrap();
        let pid_pattern = spawn_orphan(
            &dir,
            "pattern.pid",
            &format!("{} 300", link.display()),
            true,
        );
        // Orphelin « pattern » SANS groupe dédié : pgid = celui du test
        // — le kill doit se limiter au pid (killpg atteindrait le test).
        let pid_shared = spawn_orphan(
            &dir,
            "shared.pid",
            &format!("{} 300", link.display()),
            false,
        );
        // Témoin orphelin : ni marqueur ni pattern — doit survivre.
        let pid_plain = spawn_orphan(&dir, "plain.pid", &format!("{sleep_bin} 300"), true);
        // Témoin non-orphelin : marqué mais fils direct du test (ppid
        // vivant) — doit survivre.
        let mut child_alive = std::process::Command::new("env")
            .arg(format!("{MARKER_ENV}=1"))
            .arg(&sleep_bin)
            .arg("300")
            .spawn()
            .unwrap();

        for pid in [pid_marked, pid_pattern, pid_shared, pid_plain] {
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
        assert!(
            pids.contains(&pid_shared),
            "shared-pgid pattern orphan missed: {found:?}"
        );
        assert!(!pids.contains(&pid_plain), "plain orphan wrongly matched");
        assert!(
            !pids.contains(&child_alive.id()),
            "live child wrongly matched"
        );

        // Ne tuer que les orphelins créés par CE test — le scan peut
        // légitimement remonter des orphelins préexistants sur la
        // machine, qui ne nous appartiennent pas.
        let ours: HashSet<u32> = [pid_marked, pid_pattern, pid_shared].into_iter().collect();
        for o in found.iter().filter(|o| ours.contains(&o.pid)) {
            kill_orphan(o);
        }
        // Les orphelins agents sont morts (y compris le partageur de
        // pgid, tué au pid seul) ; les témoins vivent — et le test
        // aussi, la preuve que killpg n'a pas visé notre groupe.
        for _ in 0..150 {
            if !pid_alive(pid_marked) && !pid_alive(pid_pattern) && !pid_alive(pid_shared) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!pid_alive(pid_marked));
        assert!(!pid_alive(pid_pattern));
        assert!(!pid_alive(pid_shared));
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
