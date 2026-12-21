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
//! 3. `find_orphan_agents` — au boot, scan des orphelins (ppid 1,
//!    parent disparu, ou parent = ancêtre du démon pour les marqués)
//!    qui ressemblent à un agent : marqués `MARKER_ENV` (tout spawn
//!    post-#546, env héritée par le sous-arbre) ET rattachés à un
//!    arbre adaptateur prouvé (cmdline de profil ou pgid d'un
//!    leader prouvé), ou argv[0] correspondant aux commandes
//!    connues des profils (orphelins d'avant le marqueur). Les
//!    sessions ne sont
//!    JAMAIS réattachées à un ancien process (le stdio ACP est mort
//!    avec l'ancien démon) — un orphelin est par définition
//!    inutilisable, la reprise passe par session/load.

use std::collections::{HashMap, HashSet};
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
    kill_tree_with_fallback(child, None).await;
}

/// Idem avec un pid de repli : une fois l'enfant moissonné
/// (`try_wait`/`wait`), `Child::id()` rend `None` mais le groupe
/// survit — le pid du leader reste la base du killpg.
pub async fn kill_tree_with_fallback(child: &mut tokio::process::Child, fallback_pid: Option<u32>) {
    if let Some(pid) = child.id().or(fallback_pid) {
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

/// killpg du groupe de `pid`. Pour un enfant isolé au spawn le pgid
/// vaut le pid du leader — on tente donc `kill(-pid)` EN PREMIER :
/// ça marche même quand le leader est déjà mort/moissonné (le groupe
/// survit à son chef tant qu'il a des membres), ce que getpgid ne
/// permet plus (ESRCH sur un pid disparu). Repli getpgid pour un
/// éventuel enfant non isolé.
#[cfg(unix)]
fn kill_group_of(pid: u32) {
    unsafe {
        if libc::kill(-(pid as libc::pid_t), libc::SIGKILL) == 0 {
            return;
        }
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

/// Tue un orphelin trouvé au boot. Le mode est décidé au scan
/// (`OrphanProc::kill_group`) et retourné pour le log :
///
/// - `"group"` : killpg sur le pgid — uniquement quand le scan a
///   prouvé que TOUS les membres du groupe portent le marqueur
///   `AGENTCONTROL_AGENT_TREE`, donc que le groupe entier descend
///   d'un spawn isolé post-#546 ;
/// - `"pid"` : SIGKILL sur le seul pid — orphelins « pattern »
///   pré-#546 (jamais isolés : leur pgid peut être partagé avec le
///   démon, un shell, des siblings de pipeline — pgid == pid ne
///   prouve PAS un groupe dédié) et orphelins marqués dont le groupe
///   contient des process non marqués. Les autres membres du groupe
///   sont de toute façon ré-examinés un par un par le scan.
#[cfg(unix)]
pub fn kill_orphan(o: &OrphanProc) -> &'static str {
    unsafe {
        if o.kill_group && o.pgid > 0 {
            libc::kill(-o.pgid, libc::SIGKILL);
            return "group";
        }
        libc::kill(o.pid as libc::pid_t, libc::SIGKILL);
        "pid"
    }
}
#[cfg(not(unix))]
pub fn kill_orphan(_o: &OrphanProc) -> &'static str {
    "pid"
}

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
/// que comme COMPOSANT de chemin). Voir `is_adapter_path` pour la
/// forme exigeante du match.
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

/// Patterns d'appariement des orphelins pré-marqueur, indexés par
/// basename d'argv[0] : pour chaque commande de profil, le basename
/// de argv[0] (hors basenames génériques) et ses discriminants —
/// les arguments du mode agent (`acp`, `--experimental-acp`…).
///
/// Les discriminants sont exigés : `devin acp` matche, un `devin`
/// lancé directement par l'utilisateur (TUI, autre sous-commande)
/// n'est PAS un agent ACP et ne doit pas être tué. Les adaptateurs
/// dont le binaire EST le mode ACP (`codex-acp`, `acp-claude` —
/// argv sans discriminant) matchent sur le seul basename, leur nom
/// étant déjà spécifique.
pub struct ProfilePatterns {
    /// basename → liste des ensembles de discriminants (un par
    /// commande de profil avec ce basename). Ensemble vide = le
    /// basename seul suffit.
    by_name: std::collections::HashMap<String, Vec<Vec<String>>>,
}

impl ProfilePatterns {
    pub fn from_commands<'a>(argvs: impl Iterator<Item = &'a [String]>) -> Self {
        let mut by_name: std::collections::HashMap<String, Vec<Vec<String>>> =
            std::collections::HashMap::new();
        for argv in argvs {
            let Some(a0) = argv.first() else { continue };
            let Some(name) = Path::new(a0)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
            else {
                continue;
            };
            if name.len() < 4
                || GENERIC_BASENAMES
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            // argv brut comme discriminants : un profil custom avec
            // placeholder ({model}, {mode}…) ne matchera jamais
            // littéralement — faux négatif conservateur assumé (les
            // orphelins post-#546 sont couverts par le marqueur).
            let discriminants: Vec<String> = argv.iter().skip(1).cloned().collect();
            let sets = by_name.entry(name).or_default();
            if !sets.contains(&discriminants) {
                sets.push(discriminants);
            }
        }
        Self { by_name }
    }

    /// Vrai si `basename` est un argv[0] de profil ET que les
    /// discriminants d'au moins une de ses commandes sont tous
    /// présents dans `args` (argv[1..] du process candidat).
    fn matches(&self, basename: &str, args: &[String]) -> bool {
        let Some(sets) = self.by_name.get(basename) else {
            return false;
        };
        sets.iter()
            .any(|need| need.iter().all(|d| args.iter().any(|a| a == d)))
    }
}

/// Vrai si `arg` est un chemin d'adaptateur crédible : il contient
/// '/' (un vrai chemin, pas un argument positionnel), un composant
/// `node_modules` ou `.bin` (install npm/pnpm/yarn/bun — là où vivent
/// les wrappers ACP), et un composant exact ∈ `patterns` (le paquet,
/// ex. `codex-acp` dans `…/node_modules/@agentclientprotocol/
/// codex-acp/dist/index.js`).
///
/// Rejette les faux positifs : `node server.js devin` (argument
/// utilisateur sans '/' ni node_modules) et `node /srv/devin/
/// server.js` (projet utilisateur hors node_modules). Un adaptateur
/// installé hors npm (script bun/deno exotique) n'est pas couvert —
/// le marqueur env prend le relais pour les spawns post-#546.
///
/// Le chemin est essayé brut PUIS canonicalisé : une install npm
/// globale expose `~/.npm-global/bin/codex-acp` (symlink vers
/// `../lib/node_modules/…`) et `/proc/<pid>/cmdline` conserve le
/// chemin du symlink — sans composant `node_modules`/`.bin`. La
/// canonicalisation résout le shim vers le vrai chemin sous
/// node_modules.
///
/// Retourne le composant de chemin qui matche un basename de profil
/// (ex. `codex-acp` dans `…/node_modules/@agentclientprotocol/
/// codex-acp/dist/index.js`) — l'appelant applique alors les
/// discriminants de `ProfilePatterns::matches` sur le reste des args.
fn adapter_path_basename(arg: &str, patterns: &ProfilePatterns) -> Option<String> {
    basename_in(arg, patterns).or_else(|| {
        std::fs::canonicalize(arg)
            .ok()
            .and_then(|p| basename_in(&p.to_string_lossy(), patterns))
    })
}

fn basename_in(arg: &str, patterns: &ProfilePatterns) -> Option<String> {
    if !arg.contains('/') {
        return None;
    }
    let mut under_pkg_mgr = false;
    let mut hit = None;
    for c in arg.split('/') {
        // `..` non résolu : la canonicalisation d'adapter_path_basename
        // tranche sur le chemin réel — ne pas deviner sur le brut.
        if c == ".." {
            return None;
        }
        if c == "node_modules" || c == ".bin" {
            under_pkg_mgr = true;
        }
        // Le composant-pattern ne compte qu'APRÈS node_modules/.bin :
        // `/home/u/codex-acp/node_modules/foo/index.js` est un
        // checkout utilisateur (le pattern nomme le projet, pas le
        // paquet installé), pas un adaptateur.
        if under_pkg_mgr && hit.is_none() && patterns.by_name.contains_key(c) {
            hit = Some(c.to_string());
        }
    }
    hit
}

/// La cmdline ressemble-t-elle à une commande de profil ?
/// argv[0] : basename ∈ `patterns` avec ses discriminants (argv
/// après argv[0] — `devin acp` oui, `devin` seul non). Sinon, si
/// argv[0] est un interpréteur connu, un argument = chemin
/// d'adaptateur crédible (`adapter_path_basename`) discriminants
/// inclus — `node …/node_modules/.bin/codex-acp` oui,
/// `node server.js devin` non.
#[cfg(unix)]
fn profile_match(args: &[String], patterns: &ProfilePatterns) -> bool {
    let argv0 = args.first().and_then(|a| {
        Path::new(a)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    });
    // Args après argv[0] — base des discriminants (`acp`…) et des
    // chemins d'adaptateur.
    let rest = &args[1.min(args.len())..];
    let argv0_hit = argv0
        .as_ref()
        .map(|n| patterns.matches(n, rest))
        .unwrap_or(false);
    let interp_hit = argv0
        .as_ref()
        .map(|n| INTERPRETERS.iter().any(|g| g.eq_ignore_ascii_case(n)))
        .unwrap_or(false)
        && rest.iter().any(|a| {
            adapter_path_basename(a, patterns)
                .map(|b| patterns.matches(&b, rest))
                .unwrap_or(false)
        });
    argv0_hit || interp_hit
}

/// Un orphelin candidat au kill trouvé au boot.
#[derive(Debug)]
pub struct OrphanProc {
    pub pid: u32,
    /// pgid du process au moment du scan (getpgid) — base du killpg
    /// quand `kill_group` est vrai, et info de log sinon.
    pub pgid: i32,
    /// Pourquoi il matche : "marker" (env AGENTCONTROL_AGENT_TREE),
    /// "pattern" (commande d'un profil) ou "tree" (descendant d'un
    /// candidat — encore rattaché à lui au scan) — pour les logs.
    pub via: &'static str,
    /// Le scan a prouvé que TOUS les membres du pgid portent le
    /// marqueur → killpg sûr. Faux pour les orphelins « pattern »
    /// (jamais isolés, pgid potentiellement partagé) et pour un
    /// orphelin marqué dont le groupe contient un process étranger.
    pub kill_group: bool,
    /// argv[0] (ou « ? » si argv vide) pour le log.
    pub cmdline: String,
}

/// Chaîne des parents du démon (ppid → … → 1), via /proc — les
/// subreapers qui adopteront ses orphelins (systemd --user dans
/// l'install packagée). Un orphelin adopté par l'un d'eux a un parent
/// VIVANT : sans cette liste le scan est aveugle (ppid ≠ 1).
#[cfg(unix)]
fn ancestor_pids(self_pid: u32) -> HashSet<u32> {
    let mut out = HashSet::new();
    let mut cur = self_pid;
    for _ in 0..32 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{cur}/stat")) else {
            break;
        };
        let Some(rp) = stat.rfind(')') else { break };
        let f: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
        let Some(ppid) = f.get(1).and_then(|s| s.parse::<u32>().ok()) else {
            break;
        };
        if ppid <= 1 || !out.insert(ppid) {
            break;
        }
        cur = ppid;
    }
    out
}

/// « Disparu » pour nos besoins : absent de la table OU zombie non
/// récolté — en conteneur PID 1 ne reap pas toujours, un leader
/// mort resterait sinon visible et bloquerait la preuve « groupe
/// sans leader ».
#[cfg(unix)]
fn proc_gone(sys: &sysinfo::System, pid: u32) -> bool {
    match sys.processes().get(&sysinfo::Pid::from_u32(pid)) {
        None => true,
        Some(p) => p.status() == sysinfo::ProcessStatus::Zombie,
    }
}

/// Scanne les process orphelins ressemblant à des agents — unix
/// seulement (sysinfo + /proc). Critères DEUX fois exigeants :
///
/// - orphelin « dur » : ppid == 1 (reparenté à init) ou parent
///   disparu de la table (course de scan) — SEUL critère applicable
///   aux process NON marqués : un service sibling sous le subreaper
///   de supervision est indistinguable d'un orphelin legacy, on
///   assume le faux négatif plutôt qu'un SIGKILL hors périmètre ;
/// - orphelin « soft » (process MARQUÉ seulement) : parent dans la
///   chaîne d'ancêtres du démon (adoption par le subreaper — systemd
///   --user dans l'install packagée). Le pid du marqueur n'est PAS
///   un critère : un démon mort ne rend pas orphelin un process sous
///   un parent adoptif étranger et légitime (tmux, shell…) ;
/// - agent : env `MARKER_ENV` présent (spawns post-#546 — tout le
///   sous-arbre la porte) OU la cmdline ressemble à une commande de
///   profil au sens de `ProfilePatterns` : basename d'argv[0] d'un
///   profil AVEC ses discriminants de mode (`devin acp` oui, `devin`
///   seul non), ou — seulement quand argv[0] est un interpréteur
///   connu — un argument qui est un chemin d'adaptateur crédible
///   (`adapter_path_basename` : composant `node_modules`/`.bin` +
///   basename de profil), discriminants inclus ;
/// - preuve d'appartenance à l'arbre adaptateur, exigée pour TOUT
///   process marqué (orphelin dur compris) : `AGENTCONTROL_AGENT_TREE`
///   est hérité par tout ce que l'agent lance (`nohup`, `setsid`,
///   tmux, daemons détachés) — un worker utilisateur dans un groupe
///   sans leader vivant la conserve sans appartenir à l'arbre.
///   Preuves acceptées : cmdline matchant `ProfilePatterns`, ou pgid
///   d'un leader prouvé (marqué + pattern + pid == pgid). Tout le
///   reste passe en faux négatif — un orphelin adaptateur résiduel
///   est préférable à un SIGKILL sur un process utilisateur.
///
/// `kill_group` n'est vrai que pour un orphelin « marker » dont le
/// pgid ne contient QUE des process marqués — un killpg ne peut alors
/// pas atteindre de process étranger. Les orphelins « pattern » et les
/// groupes mixtes sont tués au pid seul.
///
/// `self_pid` est exclu (le démon lui-même a ppid 1 sous supervisord).
/// Le kill est laissé à l'appelant (`kill_orphan`).
#[cfg(unix)]
pub fn find_orphan_agents(patterns: &ProfilePatterns, self_pid: u32) -> Vec<OrphanProc> {
    find_orphan_agents_inner(patterns, self_pid, &ancestor_pids(self_pid))
}

#[cfg(unix)]
fn find_orphan_agents_inner(
    patterns: &ProfilePatterns,
    self_pid: u32,
    ancestors: &HashSet<u32>,
) -> Vec<OrphanProc> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::new()
            .with_cmd(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );

    // Passe 1 : état de chaque process — orphelin, marqué, pgid, args.
    struct Scan {
        pid: u32,
        ppid: u32,
        /// ppid == 1 ou parent disparu — critère orphelin « dur ».
        orphan_base: bool,
        marked: bool,
        pgid: i32,
        args: Vec<String>,
        /// La cmdline matche `ProfilePatterns` — calculé pour les
        /// scans marqués (ancrage pgid + preuve « soft ») et les
        /// orphelins durs non marqués (fallback legacy).
        pattern_hit: bool,
    }
    let mut scans = Vec::new();
    // pgid → nombre de membres SANS marqueur (killpg sûr ⇔ 0).
    let mut unmarked_per_group: HashMap<i32, usize> = HashMap::new();
    let marker_prefix = format!("{MARKER_ENV}=");
    for (pid, p) in sys.processes() {
        let pid_u = pid.as_u32();
        // Zombie non récolté (PID 1 ne reap pas toujours) : mort —
        // rien à tuer, et le compter comme membre du groupe
        // fausserait la preuve « tout marqué ».
        if p.status() == sysinfo::ProcessStatus::Zombie {
            continue;
        }
        let pgid = unsafe { libc::getpgid(pid_u as libc::pid_t) };
        // Le marqueur est hérité par TOUT ce que l'agent lance
        // (`nohup`, tmux, serveurs détachés) : présent = « potentiellement
        // de l'arbre », jamais preuve d'appartenance à lui seul.
        let marked = p
            .environ()
            .iter()
            .any(|e| e.to_string_lossy().starts_with(&marker_prefix));
        if !marked && pgid > 0 {
            *unmarked_per_group.entry(pgid).or_default() += 1;
        }
        if pid_u == self_pid || pid_u <= 1 {
            continue;
        }
        let ppid = p.parent().map(|pp| pp.as_u32()).unwrap_or(0);
        let parent_alive = ppid != 0 && !proc_gone(&sys, ppid);
        let args: Vec<String> = p
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        scans.push(Scan {
            pid: pid_u,
            ppid,
            orphan_base: ppid == 1 || !parent_alive,
            marked,
            pgid,
            args,
            pattern_hit: false,
        });
    }

    // Passe 2 : discriminant de profil. Calculé pour les scans
    // marqués (preuve « soft » + ancrage pgid des leaders) et les
    // orphelins durs non marqués (fallback legacy) — les non marqués
    // non orphelins ne peuvent plus être retenus, inutile de payer
    // le canonicalize sur leurs args.
    for s in &mut scans {
        if s.marked || s.orphan_base {
            s.pattern_hit = profile_match(&s.args, patterns);
        }
    }
    // pgid des leaders d'arbre prouvés : marqué + cmdline de profil +
    // leader de groupe (pid == pgid — l'isolation process_group(0)
    // au spawn). Un membre marqué du même groupe hors patterns
    // (binaire natif `codex` sous le wrapper `codex-acp`, outil
    // interne…) est rattaché à l'arbre même si son parent adoptif
    // est vivant et qu'il n'est pas (plus) descendant du leader.
    let anchor_pgids: HashSet<i32> = scans
        .iter()
        .filter(|s| s.marked && s.pattern_hit && s.pgid > 0 && s.pgid == s.pid as i32)
        .map(|s| s.pgid)
        .collect();

    // Preuve d'appartenance à un arbre adaptateur — exigée pour
    // TOUT process marqué, orphelin « dur » compris : le marqueur
    // est hérité (`nohup`, `setsid`, tmux, serveurs détachés) et ne
    // dit rien de l'appartenance réelle. Deux formes seulement :
    //  - sa cmdline matche `ProfilePatterns` ;
    //  - son pgid est celui d'un leader prouvé (ancré plus haut).
    // Un « groupe sans leader vivant tout marqué » n'est PAS une
    // preuve : un daemon utilisateur détaché (`setsid sh -c 'worker &
    // exit'`) produit exactement cette forme sans être un arbre
    // adaptateur — le binaire natif orphelin passe en faux négatif.
    let group_all_marked =
        |s: &Scan| s.pgid > 0 && unmarked_per_group.get(&s.pgid).copied().unwrap_or(0) == 0;

    let mut out = Vec::new();
    for s in &scans {
        let proven = s.pattern_hit || anchor_pgids.contains(&s.pgid);
        if s.marked {
            // Orphelin « dur » (ppid 1 / parent disparu) ou « soft »
            // (parent = ancêtre du démon : adoption par le subreaper
            // de supervision). Le pid du marqueur n'est PAS un
            // critère : un démon mort ne rend pas orphelin un
            // process sous parent adoptif étranger et légitime
            // (tmux, shell interactif…).
            if !(s.orphan_base || ancestors.contains(&s.ppid)) || !proven {
                continue;
            }
            out.push(OrphanProc {
                pid: s.pid,
                pgid: s.pgid,
                via: "marker",
                kill_group: group_all_marked(s),
                cmdline: s.args.first().cloned().unwrap_or_else(|| "?".into()),
            });
        } else if s.orphan_base && s.pattern_hit {
            // Fallback legacy (pre-marqueur) : orphelin dur dont la
            // cmdline est une commande de profil — tué au pid seul,
            // son pgid peut être partagé avec des tiers.
            out.push(OrphanProc {
                pid: s.pid,
                pgid: s.pgid,
                via: "pattern",
                kill_group: false,
                cmdline: s.args.first().cloned().unwrap_or_else(|| "?".into()),
            });
        }
    }

    // Expansion aux descendants : un orphelin « pattern » legacy est
    // tué au pid seul (son pgid peut être partagé) — ses enfants
    // encore rattachés à lui au moment du scan ne sont PAS orphelins
    // et échapperaient au filtre ppid, puis deviendraient orphelins
    // APRÈS le kill sans jamais être revus (ex. le binaire natif
    // `codex` sous le wrapper `codex-acp`, argv[0] hors patterns).
    // Tout descendant d'un candidat fait partie de son arbre : on
    // le tue au pid dans la même passe (`via = "tree"`, kill_group
    // toujours faux — son groupe peut être étranger).
    let index: HashMap<u32, usize> = scans.iter().enumerate().map(|(i, s)| (s.pid, i)).collect();
    let mut children_of: HashMap<u32, Vec<u32>> = HashMap::new();
    for s in &scans {
        children_of.entry(s.ppid).or_default().push(s.pid);
    }
    let mut seen: HashSet<u32> = out.iter().map(|o| o.pid).collect();
    let mut queue: Vec<u32> = out.iter().map(|o| o.pid).collect();
    while let Some(p) = queue.pop() {
        let Some(kids) = children_of.get(&p) else {
            continue;
        };
        for &k in kids {
            if !seen.insert(k) {
                continue;
            }
            let Some(&i) = index.get(&k) else {
                continue;
            };
            let s = &scans[i];
            out.push(OrphanProc {
                pid: s.pid,
                pgid: s.pgid,
                via: "tree",
                kill_group: false,
                cmdline: s.args.first().cloned().unwrap_or_else(|| "?".into()),
            });
            queue.push(k);
        }
    }
    out
}

#[cfg(not(unix))]
pub fn find_orphan_agents(_patterns: &ProfilePatterns, _self_pid: u32) -> Vec<OrphanProc> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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
            &format!("env {MARKER_ENV}=1 {} 300", link.display()),
            true,
        );
        // NÉGATIF « marqué solo » : orphelin dur + marqueur mais
        // argv hors profil et groupe dédié à lui seul (leader) —
        // ressemblerait à un daemon utilisateur détaché (`setsid`)
        // ayant hérité l'env : il doit survivre.
        let pid_marked_solo = spawn_orphan(
            &dir,
            "marked-solo.pid",
            &format!("env {MARKER_ENV}=1 {sleep_bin} 300"),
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
                "env {MARKER_ENV}=1 {sleep_bin} 300 & echo $! > {}; sleep 0.3",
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
            &format!("env {MARKER_ENV}=1 {sleep_bin} 300"),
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
            &format!("env {MARKER_ENV}=1 python3 {}", fake_py.display()),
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
            &format!("env {MARKER_ENV}=1 python3 {}", proj_py.display()),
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
                "env {MARKER_ENV}=1 python3 {} codex-acp-orph546",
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
            &format!("env {MARKER_ENV}=1 python3 {}", checkout_py.display()),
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
            &format!("env {MARKER_ENV}=1 bash {} acp", cli_sh.display()),
            true,
        );
        let pid_cli_plain = spawn_orphan(
            &dir,
            "cli-plain.pid",
            &format!("env {MARKER_ENV}=1 bash {}", cli_sh.display()),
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
            &format!("env {MARKER_ENV}=1 python3 {}", shim.display()),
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
            &format!("env {MARKER_ENV}=1 bash {}", wrap_sh.display()),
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
            .arg(format!("{MARKER_ENV}=1"))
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
            .arg(format!("{MARKER_ENV}=4000000000"))
            .arg(&sleep_bin)
            .arg("300")
            .spawn()
            .unwrap();
        // Témoin « marqueur mort + parent vivant + cmdline de
        // profil » : un `devin acp`/`codex-acp` lancé À LA MAIN dans
        // un shell/tmux hérité de l'agent après restart du démon —
        // parent légitime vivant, pas orphelin : il doit survivre.
        let mut child_pattern_alive = std::process::Command::new("env")
            .arg(format!("{MARKER_ENV}=4000000000"))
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

        // Pid « démon mort » garanti : au-delà de pid_max, jamais
        // attribué — le marqueur pointe un daemon disparu.
        let dead_pid: u32 = 4_000_000_000;

        // Le sh interne spawnde DEUX orphelins-candidats puis meurt :
        // le pattern nu (adoption → ancêtres, mais NON marqué →
        // jamais candidat) et le marqué (adoption → ancêtres +
        // pattern_hit = preuve).
        let pf_pat = dir.join("adopted-pattern.pid");
        let pf_mk = dir.join("adopted-marked.pid");
        let inner = format!(
            "{} 300 & echo $! > {}; env {MARKER_ENV}={dead_pid} {} 300 & echo $! > {}; sleep 0.5",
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
}
