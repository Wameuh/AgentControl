use super::*;
use std::collections::HashSet;

/// Pid marqueur d'un démon disparu : au-delà de pid_max, jamais
/// attribué — aucun process vivant ne peut lui être rattaché.
#[cfg(target_os = "linux")]
const DEAD_OWNER: u32 = 4_000_000_000;

#[test]
fn patterns_skip_generic_basenames() {
    let argvs: Vec<Vec<String>> = vec![
        vec!["codex-acp".into()],
        vec!["node".into(), "adapter.js".into()],
        vec!["/opt/agents/devin".into(), "acp".into()],
        vec!["python3".into(), "fake.py".into()],
        vec!["sh".into(), "-c".into(), "x".into()],
    ];
    let p = ProfilePatterns::from_commands(argvs.iter().map(Vec::as_slice));
    // Adaptateur sans discriminant : basename seul suffit.
    assert!(p.matches("codex-acp", &[]));
    assert!(p.matches("codex-acp", &["ignored".to_string()]));
    // CLI généraliste : le discriminant « acp » est exigé.
    assert!(p.matches("devin", &["acp".to_string()]));
    assert!(p.matches("devin", &["chat".to_string(), "acp".to_string()]));
    assert!(!p.matches("devin", &[]));
    assert!(!p.matches("devin", &["chat".to_string()]));
    // Génériques exclus, inconnus rejetés.
    assert!(!p.matches("node", &[]));
    assert!(!p.matches("python3", &[]));
    assert!(!p.matches("sh", &[]));
    assert!(!p.matches("other", &[]));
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

/// ppid d'un process via /proc (None si absent).
#[cfg(target_os = "linux")]
fn proc_ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rp = stat.rfind(')')?;
    stat[rp + 1..].split_whitespace().nth(1)?.parse().ok()
}

/// Attend le reparentement d'un orphelin. La cible n'est PAS
/// toujours init : sur les hôtes supervisés (systemd --user, et
/// le Runner.Worker des CI qui pose PR_SET_CHILD_SUBREAPER) les
/// orphelins rejoignent un subreaper ANCÊTRE vivant. Le noyau ne
/// choisit que init ou un ancêtre — un ppid « mort » n'est que la
/// fenêtre zombie du parent mourant, pas un état stable : on
/// n'accepte donc que ppid ≤ 1 ou parent ∈ `ancestors` (la
/// chaîne du processus de test — même critère que le scan).
#[cfg(target_os = "linux")]
fn wait_orphan(pid: u32, ancestors: &HashSet<u32>) {
    let mut last = None;
    for _ in 0..400 {
        last = proc_ppid(pid);
        if let Some(ppid) = last {
            if ppid <= 1 || ancestors.contains(&ppid) {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let diag = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map(|s| {
            s.lines()
                .find(|l| l.starts_with("State:"))
                .unwrap_or("?")
                .to_string()
        })
        .unwrap_or_else(|_| "proc gone".into());
    panic!("pid {pid} never reparented (last_ppid={last:?}, {diag})");
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // Un zombie (parent subreaper vivant ne le récolte pas
    // forcément) répond encore à kill(pid, 0) — état « Z » dans
    // /proc/<pid>/stat = mort pour nos besoins.
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(rp) = stat.rfind(')') {
            if stat[rp + 1..].split_whitespace().next() == Some("Z") {
                return false;
            }
        }
    }
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Réconciliation boot (#546) : parmi les orphelins, seuls les
/// agents sont tués — marqués (env héritée) ou reconnus par un
/// argv[0] de profil. Les orphelins sans rapport et les process
/// marqués mais NON orphelins (parent vivant) survivent.
#[cfg(target_os = "linux")]
#[test]
fn boot_reconcile_kills_only_orphan_agents() {
    // GitHub-hosted runners : Runner.Worker est subreaper ET
    // tue les orphelins qu'il adopte après quelques secondes
    // (nettoyage anti-fuite du runner) — les processus de test
    // n'ont aucune chance de survivre à la fenêtre
    // d'observation. Self-hosted / devcontainer : test complet.
    if std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted") {
        eprintln!("github-hosted runner kills adopted orphans — test skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("ac-orph-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sleep_bin = ["/bin/sleep", "/usr/bin/sleep"]
        .iter()
        .find(|p| Path::new(p).exists())
        .expect("sleep binary")
        .to_string();
    // Le reaper des orphelins dépend de l'hôte : init (ppid 1)
    // en conteneur nu, subreaper ancêtre vivant sous supervision
    // (systemd --user, Runner.Worker des CI). Les process marqués
    // restent visibles dans les deux cas (critère ancêtres) ; les
    // non marqués exigent l'orphelin « dur » — on mémorise lequel
    // s'applique pour conditionner les assertions legacy.
    let ancestors = ancestor_pids(std::process::id());

    // Orphelin « pattern » : argv[0] file_name dans `patterns`
    // (simule un codex-acp d'avant le marqueur), groupe dédié.
    // NON marqué : visible seulement si le reaper est init —
    // assertions conditionnelles plus bas.
    let link = dir.join("codex-acp-orph546");
    std::os::unix::fs::symlink(&sleep_bin, &link).unwrap();
    // Orphelin marqué + cmdline de profil : le marqueur seul ne
    // suffit plus (env héritée) — la preuve pattern_hit est
    // exigée. Tué via « marker ».
    let pid_marked = spawn_orphan(
        &dir,
        "marked.pid",
        &format!("env {MARKER_ENV}={DEAD_OWNER} {} 300", link.display()),
        true,
    );
    // NÉGATIF « marqué solo » : orphelin dur + marqueur mais
    // argv hors profil et groupe dédié à lui seul (leader) —
    // ressemblerait à un daemon utilisateur détaché (`setsid`)
    // ayant hérité l'env : il doit survivre.
    let pid_marked_solo = spawn_orphan(
        &dir,
        "marked-solo.pid",
        &format!("env {MARKER_ENV}={DEAD_OWNER} {sleep_bin} 300"),
        true,
    );
    // NÉGATIF « daemon utilisateur détaché » : sleep marqué,
    // non leader (pid != pgid), seul membre d'un groupe tout
    // marqué dont le leader (sh setsid) est mort — la forme
    // exacte du binaire natif orphelin, mais aussi celle d'un
    // `setsid sh -c 'worker & exit'` utilisateur : sans
    // corrélation positive avec l'adaptateur, il doit survivre
    // (faux négatif assumé — un orphelin résiduel vaut mieux
    // qu'un SIGKILL hors périmètre).
    let dl_pidfile = dir.join("deadleader-sleep.pid");
    let pid_deadleader = {
        // Le sh interne vit 0,3 s puis meurt : son enfant sleep
        // est alors orphelin dans un groupe sans leader.
        let inner = format!(
            "env {MARKER_ENV}={DEAD_OWNER} {sleep_bin} 300 & echo $! > {}; sleep 0.3",
            dl_pidfile.display()
        );
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("setsid sh -c '{inner}' &"))
            .status()
            .unwrap();
        let mut p = 0u32;
        for _ in 0..150 {
            if let Ok(t) = std::fs::read_to_string(&dl_pidfile) {
                if let Ok(v) = t.trim().parse::<u32>() {
                    p = v;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(p > 0, "deadleader sleep pid never written");
        p
    };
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
    // Témoin orphelin : ni pattern ni preuve — doit survivre.
    // Marqué pour rester visible sous un reaper ancêtre (sinon
    // le test serait vacuement vrai sur ces hôtes).
    let pid_plain = spawn_orphan(
        &dir,
        "plain.pid",
        &format!("env {MARKER_ENV}={DEAD_OWNER} {sleep_bin} 300"),
        true,
    );
    // Wrapper interprété POSITIF : `python3 …/node_modules/pkg/
    // codex-acp-orph546/fake.py` — le nom du paquet n'apparaît
    // que comme composant de chemin sous node_modules (comme le
    // vrai `node …/@agentclientprotocol/codex-acp/dist/index.js`).
    let pkg = dir.join("node_modules/pkg/codex-acp-orph546");
    std::fs::create_dir_all(&pkg).unwrap();
    let fake_py = pkg.join("fake.py");
    std::fs::write(&fake_py, "import time\ntime.sleep(300)\n").unwrap();
    let pid_wrapper = spawn_orphan(
        &dir,
        "wrapper.pid",
        &format!(
            "env {MARKER_ENV}={DEAD_OWNER} python3 {}",
            fake_py.display()
        ),
        true,
    );
    // NÉGATIF 1 : `python3 /projet/codex-acp-orph546/server.py`
    // — nom de pattern en composant de chemin mais HORS
    // node_modules → pas un adaptateur, doit survivre.
    let proj = dir.join("projects/codex-acp-orph546");
    std::fs::create_dir_all(&proj).unwrap();
    let proj_py = proj.join("server.py");
    std::fs::write(&proj_py, "import time\ntime.sleep(300)\n").unwrap();
    let pid_proj = spawn_orphan(
        &dir,
        "proj.pid",
        &format!(
            "env {MARKER_ENV}={DEAD_OWNER} python3 {}",
            proj_py.display()
        ),
        true,
    );
    // NÉGATIF 2 : `python3 server.py codex-acp-orph546` — nom de
    // pattern en argument positionnel (pas de chemin) → survit.
    let plain_py = dir.join("server.py");
    std::fs::write(&plain_py, "import time\ntime.sleep(300)\n").unwrap();
    let pid_arg = spawn_orphan(
        &dir,
        "arg.pid",
        &format!(
            "env {MARKER_ENV}={DEAD_OWNER} python3 {} codex-acp-orph546",
            plain_py.display()
        ),
        true,
    );
    // NÉGATIF 3 : checkout utilisateur `/proj/codex-acp-orph546/
    // node_modules/foo/fake.py` — le composant-pattern nomme le
    // PROJET (avant node_modules), pas le paquet installé :
    // l'ordre chemin doit être respecté → survit.
    let checkout = dir.join("projects/codex-acp-orph546/node_modules/foo");
    std::fs::create_dir_all(&checkout).unwrap();
    let checkout_py = checkout.join("fake.py");
    std::fs::write(&checkout_py, "import time\ntime.sleep(300)\n").unwrap();
    let pid_checkout = spawn_orphan(
        &dir,
        "checkout.pid",
        &format!(
            "env {MARKER_ENV}={DEAD_OWNER} python3 {}",
            checkout_py.display()
        ),
        true,
    );
    // CLI généraliste POSITIF/NÉGATIF : argv[0] = « devin-orph547 »
    // (exec -a), discriminant « acp » exigé par le profil
    // ["devin-orph547","acp"]. Avec « acp » → agent, tué ; sans →
    // simple CLI utilisateur orpheline, épargnée.
    let cli_sh = dir.join("cli.sh");
    std::fs::write(
        &cli_sh,
        "#!/bin/bash\nexec -a devin-orph547 python3 -c 'import time; time.sleep(300)' \"$@\"\n",
    )
    .unwrap();
    let pid_cli_acp = spawn_orphan(
        &dir,
        "cli-acp.pid",
        &format!(
            "env {MARKER_ENV}={DEAD_OWNER} bash {} acp",
            cli_sh.display()
        ),
        true,
    );
    let pid_cli_plain = spawn_orphan(
        &dir,
        "cli-plain.pid",
        &format!("env {MARKER_ENV}={DEAD_OWNER} bash {}", cli_sh.display()),
        true,
    );
    // Shim npm global : `bin/codex-acp-orph546` est un symlink
    // vers `../lib/node_modules/pkg/…` — /proc/cmdline garde le
    // chemin du shim (pas de composant node_modules/.bin) ; la
    // canonicalisation doit le résoudre. POSITIF.
    let shim_dir = dir.join("bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let real_py = dir.join("lib/node_modules/pkg/codex-acp-orph546/real.py");
    std::fs::create_dir_all(real_py.parent().unwrap()).unwrap();
    std::fs::write(&real_py, "import time\ntime.sleep(300)\n").unwrap();
    let shim = shim_dir.join("codex-acp-orph546");
    std::os::unix::fs::symlink(&real_py, &shim).unwrap();
    let pid_shim = spawn_orphan(
        &dir,
        "shim.pid",
        &format!("env {MARKER_ENV}={DEAD_OWNER} python3 {}", shim.display()),
        true,
    );
    // Arbre legacy : wrapper `codex-acp-orph546` (exec -a) avec un
    // enfant `sleep` encore rattaché — argv[0] hors patterns.
    // L'enfant doit être tué via l'expansion « tree » dans la
    // même passe, pas seulement après reparentement.
    let wrap_sh = dir.join("wrap.sh");
    let child_pidfile = dir.join("wrap-child.pid");
    std::fs::write(
            &wrap_sh,
            format!(
                "#!/bin/bash\nsleep 300 &\necho $! > {}\nexec -a codex-acp-orph546 python3 -c 'import time; time.sleep(300)'\n",
                child_pidfile.display()
            ),
        )
        .unwrap();
    let pid_wrap = spawn_orphan(
        &dir,
        "wrap.pid",
        &format!("env {MARKER_ENV}={DEAD_OWNER} bash {}", wrap_sh.display()),
        true,
    );
    let mut pid_wrap_child = 0u32;
    for _ in 0..100 {
        if let Ok(t) = std::fs::read_to_string(&child_pidfile) {
            if let Ok(p) = t.trim().parse::<u32>() {
                pid_wrap_child = p;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(pid_wrap_child > 0, "wrap child pid never written");
    // Témoin non-orphelin : marqué mais fils direct du test (ppid
    // vivant) — doit survivre.
    let mut child_alive = std::process::Command::new("env")
        .arg(format!("{MARKER_ENV}={DEAD_OWNER}"))
        .arg(&sleep_bin)
        .arg("300")
        .spawn()
        .unwrap();
    // Témoin « marqueur mort + parent vivant » : env héritée
    // (nohup/tmux…) — le pid du marqueur est mort mais le parent
    // (ici le test) vit et la cmdline ne matche aucun profil :
    // sans preuve d'appartenance à un arbre adaptateur, il doit
    // survivre.
    let mut child_deadmark = std::process::Command::new("env")
        .arg(format!("{MARKER_ENV}={DEAD_OWNER}"))
        .arg(&sleep_bin)
        .arg("300")
        .spawn()
        .unwrap();
    // Témoin « marqueur mort + parent vivant + cmdline de
    // profil » : un `devin acp`/`codex-acp` lancé À LA MAIN dans
    // un shell/tmux hérité de l'agent après restart du démon —
    // parent légitime vivant, pas orphelin : il doit survivre.
    let mut child_pattern_alive = std::process::Command::new("env")
        .arg(format!("{MARKER_ENV}={DEAD_OWNER}"))
        .arg(&link)
        .arg("300")
        .spawn()
        .unwrap();

    for pid in [
        pid_marked,
        pid_marked_solo,
        pid_deadleader,
        pid_pattern,
        pid_shared,
        pid_plain,
        pid_wrapper,
        pid_proj,
        pid_arg,
        pid_checkout,
        pid_cli_acp,
        pid_cli_plain,
        pid_shim,
        pid_wrap,
    ] {
        wait_orphan(pid, &ancestors);
    }
    // L'enfant du wrapper est rattaché à lui (pas orphelin) —
    // il doit être capté par l'expansion « tree », pas par le
    // filtre orphelin.

    // Profils : adaptateur sans discriminant + CLI exigeant « acp ».
    let argvs: Vec<Vec<String>> = vec![
        vec!["codex-acp-orph546".to_string()],
        vec!["devin-orph547".to_string(), "acp".to_string()],
    ];
    let patterns = ProfilePatterns::from_commands(argvs.iter().map(Vec::as_slice));
    let found = find_orphan_agents(&patterns, std::process::id());
    let pids: HashSet<u32> = found.iter().map(|o| o.pid).collect();
    // Orphelins « legacy » non marqués : visibles uniquement si
    // le reaper est init (ppid 1). Sous un subreaper ancêtre ils
    // sont indiscernables d'un service sibling — faux négatif
    // voulu, on vérifie la non-visibilité au lieu de la mort.
    let init_reaper = proc_ppid(pid_pattern) == Some(1);
    for (pid, label) in [(pid_pattern, "pattern"), (pid_shared, "shared-pgid")] {
        assert_eq!(
            pids.contains(&pid),
            init_reaper,
            "{label} orphan visibility mismatch (init_reaper={init_reaper}): {found:?}"
        );
    }
    // Marqués + preuve d'arbre : visibles quel que soit le reaper.
    for (pid, label) in [
        (pid_marked, "marked+pattern"),
        (pid_wrapper, "node_modules wrapper"),
        (pid_cli_acp, "cli+acp"),
        (pid_shim, "npm bin symlink wrapper"),
        (pid_wrap, "legacy wrapper"),
        (pid_wrap_child, "attached descendant of legacy wrapper"),
    ] {
        assert!(pids.contains(&pid), "{label} orphan missed: {found:?}");
    }
    assert!(
        !pids.contains(&pid_deadleader),
        "detached user daemon (dead leader, all-marked group) wrongly matched"
    );
    assert!(
        !pids.contains(&pid_marked_solo),
        "marked solo orphan (no tree proof) wrongly matched"
    );
    assert!(!pids.contains(&pid_plain), "plain orphan wrongly matched");
    assert!(
        !pids.contains(&pid_proj),
        "project-dir orphan wrongly matched"
    );
    assert!(!pids.contains(&pid_arg), "bare-arg orphan wrongly matched");
    assert!(
        !pids.contains(&pid_checkout),
        "user checkout with own node_modules wrongly matched"
    );
    assert!(
        !pids.contains(&pid_cli_plain),
        "cli without acp discriminant wrongly matched"
    );
    assert!(
        !pids.contains(&child_alive.id()),
        "live child wrongly matched"
    );
    assert!(
        !pids.contains(&child_deadmark.id()),
        "marked dead-marker proc with live parent wrongly matched"
    );
    assert!(
        !pids.contains(&child_pattern_alive.id()),
        "profile-cmdline proc under live parent wrongly matched"
    );

    // Ne tuer que les orphelins créés par CE test — le scan peut
    // légitimement remonter des orphelins préexistants sur la
    // machine, qui ne nous appartiennent pas.
    let ours: HashSet<u32> = [
        pid_marked,
        pid_pattern,
        pid_shared,
        pid_wrapper,
        pid_cli_acp,
        pid_shim,
        pid_wrap,
        pid_wrap_child,
    ]
    .into_iter()
    .collect();
    for o in found.iter().filter(|o| ours.contains(&o.pid)) {
        kill_orphan(o);
    }
    // Les orphelins agents sont morts ; les témoins vivent — et le
    // test aussi, la preuve que killpg n'a pas visé notre groupe.
    // pid_pattern/pid_shared ne sont trouvés que sous reaper
    // init : sinon ils restent vivants (faux négatif voulu) et
    // sont tués manuellement au nettoyage.
    for _ in 0..150 {
        if !pid_alive(pid_marked)
            && !(init_reaper && pid_alive(pid_pattern))
            && !(init_reaper && pid_alive(pid_shared))
            && !pid_alive(pid_wrapper)
            && !pid_alive(pid_cli_acp)
            && !pid_alive(pid_shim)
            && !pid_alive(pid_wrap)
            && !pid_alive(pid_wrap_child)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!pid_alive(pid_marked));
    if init_reaper {
        assert!(!pid_alive(pid_pattern));
        assert!(!pid_alive(pid_shared));
    } else {
        assert!(pid_alive(pid_pattern));
        assert!(pid_alive(pid_shared));
    }
    assert!(!pid_alive(pid_wrapper));
    assert!(!pid_alive(pid_cli_acp));
    assert!(!pid_alive(pid_shim));
    assert!(!pid_alive(pid_wrap));
    assert!(!pid_alive(pid_wrap_child));
    assert!(pid_alive(pid_plain));
    assert!(pid_alive(pid_proj));
    assert!(pid_alive(pid_arg));
    assert!(pid_alive(pid_checkout));
    assert!(pid_alive(pid_cli_plain));
    assert!(pid_alive(pid_marked_solo));
    assert!(pid_alive(pid_deadleader));
    assert!(pid_alive(child_alive.id()));
    assert!(pid_alive(child_deadmark.id()));
    assert!(pid_alive(child_pattern_alive.id()));

    unsafe {
        // Orphelins legacy non tués par le scan (reaper non-init)
        // : nettoyage manuel — ESRCH inoffensif s'ils sont morts.
        libc::kill(pid_pattern as i32, libc::SIGKILL);
        libc::kill(pid_shared as i32, libc::SIGKILL);
        libc::kill(pid_plain as i32, libc::SIGKILL);
        libc::kill(pid_proj as i32, libc::SIGKILL);
        libc::kill(pid_arg as i32, libc::SIGKILL);
        libc::kill(pid_checkout as i32, libc::SIGKILL);
        libc::kill(pid_cli_plain as i32, libc::SIGKILL);
        libc::kill(pid_marked_solo as i32, libc::SIGKILL);
        libc::kill(pid_deadleader as i32, libc::SIGKILL);
        libc::kill(child_alive.id() as i32, libc::SIGKILL);
        libc::kill(child_deadmark.id() as i32, libc::SIGKILL);
        libc::kill(child_pattern_alive.id() as i32, libc::SIGKILL);
    }
    let _ = child_alive.wait();
    let _ = child_deadmark.wait();
    let _ = child_pattern_alive.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Subreaper Linux (PR_SET_CHILD_SUBREAPER=36) : python qui
/// adoptera les orphelins de son descendant direct. `inner_cmd`
/// est exécuté par un `sh` enfant — quand ce sh meurt, ses
/// enfants sont adoptés par le subreaper (ppid = son pid, VIVANT
/// — le cas systemd --user de l'install packagée).
#[cfg(target_os = "linux")]
fn spawn_subreaper(dir: &Path, inner_cmd: &str) -> (u32, std::process::Child) {
    let script = dir.join("subreaper.py");
    std::fs::write(
        &script,
        "import ctypes,os,sys,time\n\
             ctypes.CDLL(None).prctl(36,1,0,0,0)\n\
             if os.fork()==0:\n    os.execvp(\"sh\",[\"sh\",\"-c\",sys.argv[1]])\n\
             time.sleep(300)\n",
    )
    .unwrap();
    let py = ["/usr/bin/python3", "/usr/local/bin/python3"]
        .iter()
        .find(|p| Path::new(p).exists())
        .expect("python3")
        .to_string();
    let c = std::process::Command::new(py)
        .arg(&script)
        .arg(inner_cmd)
        .spawn()
        .unwrap();
    let pid = c.id();
    // Le fork+exec du sh est quasi immédiat ; on rend la main,
    // l'appelant attend le pidfile de l'orphelin.
    (pid, c)
}

/// Adoption par subreaper (#546) : un orphelin legacy n'est PAS
/// forcément reparenté à init — sous systemd --user il rejoint le
/// subreaper VIVANT. Deux filets : le parent dans les ancêtres du
/// scan (find_orphan_agents_inner injecte la liste) et, pour les
/// marqués, le pid du marqueur pointant un démon mort.
#[cfg(target_os = "linux")]
#[test]
fn boot_reconcile_sees_subreaper_adopted_orphans() {
    let Some(_) = ["/usr/bin/python3", "/usr/local/bin/python3"]
        .iter()
        .find(|p| Path::new(p).exists())
    else {
        eprintln!("python3 missing — test skipped");
        return;
    };
    // Même contrainte que boot_reconcile_kills_only_orphan_agents :
    // github-hosted tue les orphelins adoptés par son subreaper.
    if std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted") {
        eprintln!("github-hosted runner kills adopted orphans — test skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("ac-subreap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sleep_bin = ["/bin/sleep", "/usr/bin/sleep"]
        .iter()
        .find(|p| Path::new(p).exists())
        .expect("sleep binary")
        .to_string();
    let link = dir.join("codex-acp-sub546");
    std::os::unix::fs::symlink(&sleep_bin, &link).unwrap();

    // Le sh interne spawnde DEUX orphelins-candidats puis meurt :
    // le pattern nu (adoption → ancêtres, mais NON marqué →
    // jamais candidat) et le marqué (adoption → ancêtres +
    // pattern_hit = preuve).
    let pf_pat = dir.join("adopted-pattern.pid");
    let pf_mk = dir.join("adopted-marked.pid");
    let inner = format!(
        "{} 300 & echo $! > {}; env {MARKER_ENV}={DEAD_OWNER} {} 300 & echo $! > {}; sleep 0.5",
        link.display(),
        pf_pat.display(),
        link.display(),
        pf_mk.display(),
    );
    let (sub_pid, mut sub) = spawn_subreaper(&dir, &inner);

    let read_pid = |pf: &Path| -> u32 {
        for _ in 0..150 {
            if let Ok(t) = std::fs::read_to_string(pf) {
                if let Ok(p) = t.trim().parse::<u32>() {
                    return p;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("pidfile {} never written", pf.display());
    };
    let pid_pattern = read_pid(&pf_pat);
    let pid_marked = read_pid(&pf_mk);
    // Le parent adoptif réel n'est pas nécessairement le subreaper
    // python : si son prctl n'a pas pris (ou si l'environnement a
    // son propre subreaper ancêtre, ex. Runner.Worker des CI), les
    // orphelins rejoignent ce dernier — la condition « soft
    // orphan » (parent vivant dans la chaîne du démon) est
    // remplie dans les deux cas. On attend donc n'importe quel
    // reparentement vers un parent vivant de la chaîne (ou
    // init).
    let mut anc = ancestor_pids(std::process::id());
    anc.insert(sub_pid);
    wait_orphan(pid_pattern, &anc);
    wait_orphan(pid_marked, &anc);
    // Reparent à init ou parent disparu : le non marqué serait
    // orphelin « dur » et légitimement vu — la prémisse
    // « parent adoptif vivant » du test n'existe pas ici, on
    // sort proprement.
    let soft_orphan = |pid: u32| match proc_ppid(pid) {
        Some(ppid) => ppid > 1 && pid_alive(ppid),
        None => false,
    };
    if !soft_orphan(pid_pattern) || !soft_orphan(pid_marked) {
        eprintln!("orphans reparented to init — ancestor-adoption not testable");
        unsafe {
            libc::kill(pid_pattern as i32, libc::SIGKILL);
            libc::kill(pid_marked as i32, libc::SIGKILL);
            libc::kill(sub_pid as i32, libc::SIGKILL);
        }
        let _ = sub.wait();
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let patterns = ProfilePatterns::from_commands(
        [vec!["codex-acp-sub546".to_string()]]
            .iter()
            .map(Vec::as_slice),
    );
    // Avec les ancêtres : le pattern NON marqué n'est PAS vu —
    // un service sibling sous le subreaper est indistinguable
    // d'un orphelin legacy (faux négatif assumé). Le marqué
    // l'est via adoption + pattern_hit (preuve d'appartenance à
    // l'arbre adaptateur).
    let found = find_orphan_agents_inner(&patterns, std::process::id(), &anc);
    let pids: HashSet<u32> = found.iter().map(|o| o.pid).collect();
    assert!(
        !pids.contains(&pid_pattern),
        "unmarked sibling wrongly matched via ancestors: {found:?}"
    );
    assert!(
        pids.contains(&pid_marked),
        "subreaper-adopted marked orphan missed: {found:?}"
    );
    // Sans ancêtres (subreaper hors de la chaîne) : ni l'un ni
    // l'autre n'est orphelin — le parent adoptif est vivant et
    // n'est pas dans la chaîne du démon, le marqueur mort ne
    // suffit pas.
    let found_noanc = find_orphan_agents_inner(&patterns, std::process::id(), &HashSet::new());
    let pids_noanc: HashSet<u32> = found_noanc.iter().map(|o| o.pid).collect();
    assert!(!pids_noanc.contains(&pid_pattern));
    assert!(!pids_noanc.contains(&pid_marked));

    // pid_pattern (non marqué) n'est plus candidat — kill
    // manuel pour ne pas le laisser fuir.
    unsafe {
        libc::kill(pid_pattern as i32, libc::SIGKILL);
    }
    let ours: HashSet<u32> = [pid_marked].into_iter().collect();
    for o in found.iter().filter(|o| ours.contains(&o.pid)) {
        kill_orphan(o);
    }
    for _ in 0..150 {
        if !pid_alive(pid_pattern) && !pid_alive(pid_marked) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!pid_alive(pid_pattern));
    assert!(!pid_alive(pid_marked));

    unsafe {
        libc::kill(sub_pid as i32, libc::SIGKILL);
    }
    let _ = sub.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Démon imbriqué : lancé DEPUIS une session d'agent (`cargo test`, un
/// worker qui essaie son build…), il a pour ancêtres l'adaptateur et le
/// démon hôte. Les agents de l'hôte ont donc un parent dans sa chaîne
/// d'ancêtres — la forme d'une adoption par subreaper — mais leur
/// démon est vivant : aucun n'est orphelin. Sans ce garde-fou, chaque
/// boot imbriqué tuait toute la flotte de l'hôte (#574).
#[cfg(target_os = "linux")]
#[test]
fn nested_boot_spares_live_daemon_fleet() {
    let dir = std::env::temp_dir().join(format!("ac-nested-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Adaptateur (cmdline de profil) et son sous-process, lui aussi
    // reconnaissable : `acp-claude` → `claude`.
    let adapter = dir.join("adapter.sh");
    std::fs::write(
        &adapter,
        "#!/bin/bash\nbash -c 'exec -a acp-nested574 sleep 300' &\necho $! > \"$1\"\n\
         exec -a acp-nested574 sleep 300\n",
    )
    .unwrap();
    // Le test joue le démon hôte : marqueur = son pid, agents = ses
    // enfants directs, isolés dans leur groupe comme au vrai spawn.
    let host = std::process::id();
    let spawn = |tag: &str| {
        let pidfile = dir.join(tag);
        let mut cmd = std::process::Command::new("bash");
        cmd.arg(&adapter)
            .arg(&pidfile)
            .env(MARKER_ENV, host.to_string());
        isolate_std(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        for _ in 0..200 {
            let sub = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok());
            // exec -a posé des deux côtés, sinon la cmdline est encore
            // celle de bash et le scan ne prouverait rien.
            let named = |pid: u32| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|c| c.starts_with(b"acp-nested574\0"))
            };
            if let Some(sub) = sub.filter(|s| named(*s) && named(child.id())) {
                return (child, sub);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        kill_tree_std(&mut child);
        panic!("adapter {tag} never ready");
    };
    let (mut caller, caller_sub) = spawn("caller");
    let (mut sibling, sibling_sub) = spawn("sibling");

    let patterns = ProfilePatterns::from_commands(
        [vec!["acp-nested574".to_string()]]
            .iter()
            .map(Vec::as_slice),
    );
    // Vue du démon imbriqué, lancé par `caller_sub`.
    let ancestors: HashSet<u32> = [caller_sub, caller.id(), host].into_iter().collect();
    let found = find_orphan_agents_inner(&patterns, DEAD_OWNER - 1, &ancestors);

    let fleet = [caller.id(), caller_sub, sibling.id(), sibling_sub];
    let hit: Vec<_> = found.iter().filter(|o| fleet.contains(&o.pid)).collect();
    for c in [&mut caller, &mut sibling] {
        kill_tree_std(c);
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(hit.is_empty(), "live fleet taken for orphans: {hit:?}");
}

/// `live_owners` : rattachement direct, via l'adaptateur, démon en PID 1
/// (conteneur sans superviseur) ; un orphelin adopté ne compte pas.
#[cfg(unix)]
#[test]
fn live_owners_requires_attachment() {
    // 1 ─ 50 (démon) ─ 60 (adaptateur) ─ 70 ; 1 ─ 80 (orphelin de 40).
    let parents: HashMap<u32, u32> = [(50, 1), (60, 50), (70, 60), (80, 1)].into();
    let of = |marked: &[(u32, u32)]| live_owners(marked.iter().copied(), &parents);
    assert_eq!(of(&[(50, 50)]), HashSet::from([50]));
    assert_eq!(of(&[(60, 50)]), HashSet::from([50]));
    assert_eq!(of(&[(1, 40)]), HashSet::new());
    assert_eq!(of(&[(1, 1)]), HashSet::from([1]));
    // Un seul agent rattaché suffit à protéger les autres du même démon.
    assert_eq!(of(&[(1, 50), (50, 50)]), HashSet::from([50]));
}
