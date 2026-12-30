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
//!    parent disparu, ou parent = ancêtre du démon pour les marqués),
//!    hors agents d'un démon encore vivant (boot imbriqué, #574),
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
/// quelconque. La valeur est le pid du démon propriétaire : elle
/// protège les agents d'un démon encore vivant (`live_owners`) ; un
/// orphelin d'une incarnation précédente porte un pid mort.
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

/// Démons propriétaires encore vivants, parmi les process marqués
/// `(ppid, owner)` : ceux dont au moins un process a toujours le démon
/// dans sa chaîne de parents. Les ancêtres d'un orphelin adopté (init,
/// subreaper) sont plus vieux que son démon : aucun n'a pu recycler son
/// pid. Seul un descendant de l'orphelin le pourrait, et l'arbre serait
/// alors épargné à tort — l'erreur sans danger.
#[cfg(unix)]
fn live_owners(
    marked: impl Iterator<Item = (u32, u32)>,
    parents: &HashMap<u32, u32>,
) -> HashSet<u32> {
    marked
        .filter(|&(ppid, owner)| {
            std::iter::successors(Some(ppid), |p| parents.get(p).copied())
                .take(64)
                .any(|p| p == owner)
        })
        .map(|(_, owner)| owner)
        .collect()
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
///   --user dans l'install packagée). Un marqueur MORT ne suffit
///   pas : la mort du démon ne rend pas orphelin un process sous un
///   parent adoptif étranger et légitime (tmux, shell…) ;
/// - démon propriétaire mort (process marqués) : un démon lancé
///   DEPUIS une session d'agent a le démon hôte pour ancêtre — les
///   agents de celui-ci ont alors la forme d'orphelins « soft » alors
///   qu'ils travaillent (#574, voir `live_owners`) ;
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
        /// Pid du démon qui a spawné l'arbre (valeur du marqueur).
        owner: Option<u32>,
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
        let marker = p.environ().iter().find_map(|e| {
            e.to_string_lossy()
                .strip_prefix(&marker_prefix)
                .map(str::to_string)
        });
        let marked = marker.is_some();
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
            owner: marker.and_then(|v| v.parse().ok()),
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

    let live_owners = {
        let parents: HashMap<u32, u32> = scans.iter().map(|s| (s.pid, s.ppid)).collect();
        live_owners(
            scans.iter().filter_map(|s| Some((s.ppid, s.owner?))),
            &parents,
        )
    };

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
        // Le démon propriétaire vit : ses agents sont à lui, y compris
        // un éventuel orphelin qu'il nettoiera lui-même.
        if s.owner.is_some_and(|o| live_owners.contains(&o)) {
            continue;
        }
        let proven = s.pattern_hit || anchor_pgids.contains(&s.pgid);
        if s.marked {
            // Orphelin « dur » (ppid 1 / parent disparu) ou « soft »
            // (parent = ancêtre du démon : adoption par le subreaper
            // de supervision). Un marqueur MORT ne suffit pas : la
            // mort du démon ne rend pas orphelin un process sous
            // parent adoptif étranger et légitime (tmux, shell
            // interactif…).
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
mod tests;
