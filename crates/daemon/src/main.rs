mod acp;
mod auth;
mod caps;
mod catalogue;
mod components;
mod costs;
mod devin_quota;
mod forges;
mod journal;
mod jsonutil;
mod logging;
mod mcp;
mod procgroup;
mod prs;
mod quota_protection;
mod selfupdate;
mod server;
mod session;
mod skills;
mod term;
mod tui;
mod usage;
mod web;

use anyhow::{Context, Result};
use server::Daemon;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, serde::Deserialize)]
struct Config {
    #[serde(default = "default_tcp")]
    bind_tcp: String,
    /// Échappatoire explicite au garde loopback de `bind_tcp` : à true le
    /// bind est accepté hors loopback (conteneur, réseau privé isolé) et
    /// un warn est journalisé à chaque démarrage — l'auth `daemon.token`
    /// reste exigée sur chaque connexion TCP.
    #[serde(default)]
    allow_non_loopback_tcp: bool,
    /// Interface web servie par le démon (AC#14) — loopback uniquement,
    /// accès distant via `ssh -L`. Absent = désactivé.
    #[serde(default)]
    bind_http: Option<String>,
    /// Dossier des assets SPA — défaut : `<root>/web`, `<exe>/web` puis
    /// `<repo>/client/dist` en dev. `index.html` requis.
    #[serde(default)]
    web_dir: Option<String>,
    /// Reprise auto après un arrêt brutal : les sessions qui travaillaient
    /// au moment du crash sont respawnées et reçoivent un prompt de
    /// reprise. Les sessions idle ne sont jamais relancées.
    #[serde(default = "default_true")]
    auto_resume: bool,
    #[serde(default)]
    agents: HashMap<String, server::AgentConf>,
    #[serde(default)]
    retention: server::RetentionCfg,
    /// Communication agent↔agent (serveur MCP injecté dans les sessions).
    #[serde(default)]
    a2a: server::A2aCfg,
    /// Orchestrateur backlog natif (server/orch.rs) — opt-in via
    /// `enabled = true`, bascule à chaud par RPC OrchestratorSet.
    #[serde(default)]
    backlog_orchestrator: server::OrchCfg,
    /// File de revue locale générique (server/rq.rs) — opt-in via
    /// `enabled = true`, section `[review_queue]`, bascule à chaud
    /// par RPC ReviewQueueConfig / composant `review-queue`.
    #[serde(default)]
    review_queue: server::ReviewQueueCfg,
    /// Compact automatique au seuil de contexte : `[compact]` global,
    /// override par agent `[agents.<id>.compact]`, override par session
    /// via setcfg `ac.compact_*` (compact.json).
    #[serde(default)]
    compact: server::CompactCfg,
    /// Watchdog « tour silencieux » : session working/compacting sans
    /// event agent depuis silence_secs → log + nudge « continue », puis
    /// session/cancel automatique à escalate_secs sans rien en vol
    /// (session/watch.rs, server::watchdog).
    #[serde(default)]
    watchdog: server::WatchdogCfg,
    /// Skills agents embarqués : synchronisés dans les répertoires
    /// scannés par chaque provider au spawn et au boot (skills.rs) —
    /// `false` désactive globalement, `[agents.<id>] provision_skills
    /// = false` par profil.
    #[serde(default = "default_true")]
    provision_skills: bool,
    /// Forges de review au-delà de GitHub : `[[forges]]` {type, hosts,
    /// token_env, transport} — détection des URLs GitLab/Gerrit dans
    /// les sorties outils et transport du pipeline (gh/rest/glab/
    /// mcp→rest/git — voir docs/forges.md). github.com + gitlab.com
    /// implicites.
    #[serde(default)]
    forges: Vec<forges::ForgeCfg>,
    /// Overrides `[catalog.<name>]` des entrées du catalogue embarqué
    /// (repo/homepage/défauts de params — cf. server::CatalogPatch).
    /// Repointer une recette vers un fork/miroir sans recompiler.
    #[serde(default)]
    catalog: HashMap<String, server::CatalogPatch>,
}

fn default_tcp() -> String {
    "127.0.0.1:7331".into()
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_tcp: default_tcp(),
            allow_non_loopback_tcp: false,
            bind_http: None,
            web_dir: None,
            auto_resume: true,
            agents: HashMap::new(),
            retention: server::RetentionCfg::default(),
            a2a: server::A2aCfg::default(),
            backlog_orchestrator: server::OrchCfg::default(),
            review_queue: server::ReviewQueueCfg::default(),
            compact: server::CompactCfg::default(),
            watchdog: server::WatchdogCfg::default(),
            provision_skills: true,
            forges: Vec::new(),
            catalog: HashMap::new(),
        }
    }
}

/// Options CLI du démon (la config reste la source normale — les flags
/// servent aux tests et à l'activation ponctuelle).
#[derive(Default)]
struct Cli {
    bind_http: Option<String>,
    web_dir: Option<String>,
}

fn parse_cli() -> Result<Cli> {
    let mut cli = Cli::default();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            // Déjà intercepté par main() — toléré si répété.
            "mcp-serve" => {}
            "--bind-http" => {
                cli.bind_http = Some(it.next().context("--bind-http <addr>")?);
            }
            "--web-dir" => {
                cli.web_dir = Some(it.next().context("--web-dir <path>")?);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    Ok(cli)
}

/// Vrai si `addr` se résout et que TOUTES les SocketAddr sont loopback
/// (127.0.0.0/8 ou ::1) : un enregistrement mixte loopback+externe
/// exposerait le port. Échec de résolution → faux.
async fn addr_is_loopback(addr: &str) -> bool {
    match tokio::net::lookup_host(addr).await {
        Ok(it) => {
            let addrs: Vec<_> = it.collect();
            !addrs.is_empty() && addrs.iter().all(|sa| sa.ip().is_loopback())
        }
        Err(_) => false,
    }
}

/// Les listeners du démon ne doivent JAMAIS exposer le démon sur le
/// réseau : loopback strict, l'accès distant passe par le tunnel SSH
/// (`ssh -L`). `name` = la clé de config fautive, `escape` = la clé
/// d'échappatoire éventuelle citée par l'erreur (`bind_tcp` en a une,
/// la web UI non) — le message indique exactement quoi corriger.
/// L'adresse est résolue comme le fera le bind (littéral IP ou nom —
/// `localhost` reste admis) et n'est acceptée que si TOUTES les
/// SocketAddr résolues sont loopback (127.0.0.0/8 ou ::1) : un
/// enregistrement mixte loopback+externe exposerait le port.
async fn check_loopback(name: &str, addr: &str, escape: Option<&str>) -> Result<()> {
    anyhow::ensure!(
        addr_is_loopback(addr).await,
        "{name} « {addr} » is not loopback — use 127.0.0.1 / ::1 \
         (remote access goes through `ssh -L`, never network exposure){}",
        escape
            .map(|k| format!(", or set `{k} = true` to expose anyway"))
            .unwrap_or_default()
    );
    Ok(())
}

/// Environnement conteneur ? Marqueurs standards : `/.dockerenv`
/// (Docker), `/run/.containerenv` (podman/systemd-nspawn) et le cgroup
/// de PID 1 (docker, kubepods, containerd, lxc, podman/libpod, cri-o…).
/// Dans un conteneur, binder `0.0.0.0` est le SEUL moyen d'être joint
/// (docker-proxy ne DNAT que vers l'IP eth0, pas la loopback interne)
/// et l'exposition réelle est bornée par le port publishing de
/// l'orchestrateur — le garde loopback y est donc rétrogradé en warn.
/// `AGENTCONTROL_CONTAINER=1|0` force le verdict (tests, conteneurs
/// sans marqueur — nested, userns, runtime exotique).
fn in_container() -> bool {
    if let Ok(v) = std::env::var("AGENTCONTROL_CONTAINER") {
        return matches!(v.trim(), "1" | "true" | "yes" | "on");
    }
    container_markers(
        std::path::Path::new("/.dockerenv"),
        std::path::Path::new("/run/.containerenv"),
        std::path::Path::new("/proc/1/cgroup"),
    )
}

/// Verdict conteneur sur des chemins injectés — testable hors Docker.
fn container_markers(
    dockerenv: &std::path::Path,
    containerenv: &std::path::Path,
    cgroup: &std::path::Path,
) -> bool {
    dockerenv.is_file()
        || containerenv.is_file()
        || std::fs::read_to_string(cgroup)
            .map(|s| {
                let s = s.to_ascii_lowercase();
                [
                    "docker",
                    "kubepods",
                    "containerd",
                    "libpod",
                    "podman",
                    "lxc",
                    "cri-o",
                    "crio",
                    "garden",
                ]
                .iter()
                .any(|k| s.contains(k))
            })
            .unwrap_or(false)
}

/// Jeton 64 hex — 32 octets /dev/urandom. Source partagée par
/// `web.token` (accès web UI) et `daemon.token` (auth du port TCP).
fn new_token() -> Result<String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .context("/dev/urandom")?
        .read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Écriture atomique `<name>.part` + `rename`, mode 0600 dès la
/// création — le jeton n'est jamais tronqué à moitié écrit ni lisible
/// par un autre utilisateur dans une fenêtre d'umask.
fn write_token_file(path: &std::path::Path, token: &str) -> Result<()> {
    use std::io::Write;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".part");
    let tmp = path.with_file_name(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(&tmp)
        .and_then(|mut f| f.write_all(token.as_bytes()))
        .with_context(|| format!("writing {}", tmp.display()))?;
    // Windows refuse le rename sur une cible existante — micro-fenêtre
    // acceptable (l'accès au port TCP est déjà un privilège local).
    #[cfg(windows)]
    let _ = std::fs::remove_file(path);
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    // Le rename conserve les perms du .part — on refixe au cas où un
    // ancien .part traînait avec un mode plus large que 0600.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Format attendu d'un jeton persisté : 32 octets aléatoires rendus en
/// 64 caractères hexadécimaux (`new_token`). Un fichier non vide mais
/// d'une autre forme est traité comme corrompu et régénéré.
fn is_token_shape(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Cycle de vie `daemon.token` (audit post-incident) : seuls le boot
/// (`load_or_create_token` ci-dessous) et `token_rotate`
/// (`server::misc::h_token_rotate` → `regen_token`) écrivent ce fichier.
/// `selfupdate`, les composants gérés et `acctl daemon-update` ne le
/// touchent pas ; `web.token` partage `regen_token` mais a son propre
/// cycle (régénéré à chaque boot). L'écriture est atomique
/// (`write_token_file` : `.part` + rename, 0600) — un `daemon.token.part`
/// orphelin n'est jamais lu. Au boot, un fichier absent, vide ou
/// malformé est régénéré ; un jeton valide est réutilisé tel quel pour
/// survivre aux restarts sans invalider les clients.
/// Jeton de service persisté (`<root>/<name>`, 0600) : réutilise le
/// fichier existant s'il est valide — `daemon.token` doit survivre
/// aux restarts sinon chaque boot invaliderait les clients. Resserre
/// les perms d'un fichier hérité trop lisible.
fn load_or_create_token(root: &std::path::Path, name: &str) -> Result<String> {
    let p = root.join(name);
    match std::fs::read_to_string(&p) {
        Ok(t) => {
            let t = t.trim().to_string();
            if is_token_shape(&t) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
                }
                tracing::info!("{name} reused existing");
                return Ok(t);
            }
            if !t.is_empty() {
                tracing::warn!("{name} malformed — regenerating");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    }
    let t = regen_token(root, name)?;
    tracing::info!("{name} generated (new install/root)");
    Ok(t)
}

/// (Re)génère le jeton — neuf et atomique. `daemon.token` : appelé par
/// `token_rotate` en plus du boot.
pub(crate) fn regen_token(root: &std::path::Path, name: &str) -> Result<String> {
    let t = new_token()?;
    write_token_file(&root.join(name), &t)?;
    Ok(t)
}

/// Token d'accès web : régénéré à chaque boot (les URLs du front sont
/// éphémères), persisté `<root>/web.token` mode 600 — l'utilisateur le
/// copie dans l'URL ou le colle dans le dialogue du front
/// (`acctl status` l'affiche aussi via daemon_status.web.url).
fn gen_web_token(root: &std::path::Path) -> Result<String> {
    regen_token(root, "web.token")
}

/// Source des assets de la web UI, par ordre : `--web-dir`/`web_dir`
/// explicite (override, index.html requis) > assets embarqués au build
/// (binaire autonome) > dossiers disque connus (`<root>/web` install
/// manuelle, `<exe>/web` tarball déballée, `<repo>/client/dist` quand
/// le binaire a été compilé sans frontend). `None` → placeholder.
fn resolve_assets(explicit: Option<&str>, root: &std::path::Path) -> Option<web::Assets> {
    if let Some(d) = explicit {
        let p = PathBuf::from(d);
        if p.join("index.html").is_file() {
            return Some(web::Assets::Dir(p));
        }
        tracing::warn!("web_dir {d}: index.html missing — ignored");
    }
    if let Some(m) = web::embedded_assets() {
        return Some(web::Assets::Embed(m));
    }
    let mut candidates = vec![root.join("web")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            candidates.push(d.join("web"));
        }
        // Dev : ancêtres du binaire → <repo>/client/dist.
        for anc in exe.ancestors() {
            candidates.push(anc.join("client/dist"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for anc in cwd.ancestors() {
            candidates.push(anc.join("client/dist"));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.join("index.html").is_file())
        .map(web::Assets::Dir)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// systemd --user démarre le démon avec un PATH minimal (/usr/bin…) qui exclut
/// ~/.local/bin — là où sont installés le démon lui-même et les agents (devin,
/// cursor-agent, codex…) → `spawn devin` échouait en ENOENT. On réinjecte les
/// dossiers « agents » usuels (cf. `agent_path_dirs` : dossier du binaire,
/// ~/.local/bin, npm-global, shims mise, cargo, nvm, /usr/local/bin,
/// homebrew) en tête de PATH si absents — la même liste que `command_path`
/// fouille à chaud, donc `available` et spawn résolvent le même binaire
/// (hérité par les agents et leurs sous-processus).
fn ensure_agent_path() {
    let mut dirs = server::misc::agent_path_dirs();
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    if let Ok(joined) = std::env::join_paths(&dirs) {
        std::env::set_var("PATH", joined);
    }
}

#[tokio::main]
async fn main() {
    // Subcommand caché : serveur MCP stdio (injecté dans les sessions agent
    // via mcpServers — voir server::Daemon::mcp_servers). Pas de logging
    // fichier ici : sa stderr remonte au démon via le reader stderr de
    // l'agent → lignes "[sid stderr]" dans le log démon.
    if std::env::args().nth(1).as_deref() == Some("mcp-serve") {
        if let Err(e) = mcp::serve_stdio().await {
            eprintln!("mcp-serve: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = run().await {
        // Stderr toujours ; le fichier a déjà sa copie via le error! de
        // run() (émis pendant que le guard du writer est vivant) quand
        // l'échec arrive après l'init du logging.
        eprintln!("agentcontrol-daemon: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    ensure_agent_path();
    let root = std::env::var("AGENTCONTROL_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".agentcontrol"));
    // Chemin absolu : injecté dans l'env des agents (AGENTCONTROL_SOCK).
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    std::fs::create_dir_all(root.join("sessions"))?;
    // Guard vivant jusqu'au retour de run() : flush les derniers logs
    // fichier — y compris l'erreur fatale, émise AVANT son drop.
    let _guard = logging::init(&root);
    tracing::info!(
        "=== agentcontrol-daemon v{} started (pid {}) — logs: {} ===",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        root.join("logs").display()
    );
    let res = serve(&root).await;
    if let Err(e) = &res {
        tracing::error!("stopped on fatal error: {e:#}");
    }
    res
}

async fn serve(root: &std::path::Path) -> Result<()> {
    // Marqueur d'instance : présent au démarrage = l'instance précédente
    // n'a pas eu d'arrêt propre (SIGKILL/OOM/panic → pid mort) → les
    // sessions qui travaillaient sont candidates à la reprise auto.
    // Un pid encore vivant = seconde instance → refus (deux démons sur
    // les mêmes sessions = split-brain ; le bind unix ci-dessous
    // volerait le socket sans ce garde-fou).
    let pid_path = root.join("daemon.pid");
    let crashed = match read_pid_marker(&pid_path)? {
        PidMarker::Absent => false,
        PidMarker::Running(pid) => {
            anyhow::bail!("another agentcontrol-daemon instance is already running (pid {pid})");
        }
        PidMarker::Stale => true,
    };

    // Config optionnelle
    let cfg_path = root.join("config.toml");
    let cfg: Config = if cfg_path.exists() {
        toml::from_str(&std::fs::read_to_string(&cfg_path)?).context("invalid config.toml")?
    } else {
        Config::default()
    };
    // CLI (optionnel) : --bind-http / --web-dir — utile en test et pour
    // activer la web UI sans toucher la config.
    let cli = parse_cli()?;
    let bind_http = cli.bind_http.or(cfg.bind_http.clone());
    let web_dir_cfg = cli.web_dir.or(cfg.web_dir.clone());

    // Merge built-ins + [agents.*] + auto-découverte PATH — la même
    // fonction que le hot-reload (agents_cfg.rs).
    let agents = server::agents_cfg::full_agent_profiles(cfg.agents);

    // Jeton d'authentification du port TCP — créé ici (avant tout
    // bind) : le loopback ne vaut pas isolation par utilisateur, un
    // autre compte local ou un `ssh -L` atteint le port.
    let tcp_token: std::sync::Arc<str> =
        std::sync::Arc::from(load_or_create_token(root, "daemon.token")?);

    let (daemon, resumable) = Daemon::open(
        root.to_path_buf(),
        agents,
        cfg.retention.clone(),
        cfg.a2a.clone(),
        cfg.forges.clone(),
        cfg.bind_tcp.clone(),
        cfg.backlog_orchestrator.clone(),
        cfg.review_queue.clone(),
        cfg.compact.clone(),
        cfg.watchdog.clone(),
        cfg.provision_skills,
        cfg.catalog.clone(),
        tcp_token,
    )
    .await?;
    tracing::info!(
        "{} session(s) loaded, root={}, agents: {}",
        daemon.sessions.read().await.len(),
        root.display(),
        daemon
            .agents
            .read()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );

    // Quota du compte devin (GetUserStatus hors-bande) → pastille
    // rate_limit des sessions `devin` — un poll mutualisé, no-op tant
    // qu'aucune session devin n'existe (devin_quota.rs).
    devin_quota::spawn(daemon.clone());

    // Socket Unix
    let sock_path = root.join("daemon.sock");
    let _ = std::fs::remove_file(&sock_path);
    let unix_listener = tokio::net::UnixListener::bind(&sock_path)
        .with_context(|| format!("bind {}", sock_path.display()))?;
    // Socket accessible au user uniquement
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    }

    // TCP loopback (pour tunnel SSH `ssh -L`) — même garde que
    // bind_http : un bind_tcp hors loopback exposerait le démon sur le
    // réseau. Deux échappatoires : `allow_non_loopback_tcp` explicite,
    // et la détection conteneur — en conteneur `0.0.0.0` est le seul
    // bind joignable (docker-proxy ne DNAT que vers l'IP eth0) et
    // l'exposition réelle est bornée par le port publishing (incident
    // v0.11.0-rc.2 : le garde transformait le devcontainer en
    // crash-loop). Dans les deux cas un warn est journalisé à chaque
    // démarrage — l'auth daemon.token reste exigée sur chaque connexion.
    // Hors conteneur le fatal est conservé.
    if !addr_is_loopback(&cfg.bind_tcp).await {
        if cfg.allow_non_loopback_tcp {
            tracing::warn!(
                "allow_non_loopback_tcp — bind_tcp « {} » is exposed outside \
                 loopback; every TCP connection still requires daemon.token",
                cfg.bind_tcp
            );
        } else if in_container() {
            tracing::warn!(
                "bind_tcp « {} » is not loopback — accepted: container \
                 environment detected (exposure bounded by the runtime's \
                 port publishing; every TCP connection still requires \
                 daemon.token)",
                cfg.bind_tcp
            );
        } else {
            check_loopback("bind_tcp", &cfg.bind_tcp, Some("allow_non_loopback_tcp")).await?;
        }
    }
    let tcp_listener = tokio::net::TcpListener::bind(&cfg.bind_tcp)
        .await
        .with_context(|| format!("bind {}", cfg.bind_tcp))?;

    // Listener web (opt-in) : SPA + WS/RPC/media loopback, token dans
    // web.token. Une panne/erreur de ce listener ne doit pas abattre le
    // démon → tâche séparée, hors du select de shutdown.
    // Garde loopback SANS échappatoire conteneur, contrairement à
    // bind_tcp : la web UI expose un terminal et le filesystem —
    // surface bien plus large que la RPC authentifiée. En conteneur,
    // la garder sur 127.0.0.1 et publier le port reste la bonne
    // topologie (le client y accède via tunnel SSH comme ailleurs).
    if let Some(addr) = &bind_http {
        check_loopback("bind_http", addr, None).await?;
        let token = gen_web_token(root)?;
        let assets = resolve_assets(web_dir_cfg.as_deref(), root);
        match &assets {
            Some(web::Assets::Embed(m)) => {
                tracing::info!("web assets: {} embedded file(s)", m.len())
            }
            Some(web::Assets::Dir(d)) => tracing::info!("web assets: {}", d.display()),
            None => tracing::warn!(
                "web assets not found (neither embed, nor root/web, nor exe/web, \
                 nor client/dist) — serving placeholder page"
            ),
        }
        let http_listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind {addr}"))?;
        let ctx = web::WebCtx::new(assets, token.clone());
        *daemon.web.write().await = Some(serde_json::json!({
            "bind": addr,
            "url": format!("http://{addr}/?token={token}"),
        }));
        let d = daemon.clone();
        tokio::spawn(async move { web::accept_http(d, http_listener, ctx).await });
        tracing::info!("web ui: http://{addr}/ (token: web.token)");
    }

    tracing::info!(
        "listening: unix:{} + {} | retention: journal>{}MB→{}MB, blobs<{}MB, purge_days={}",
        sock_path.display(),
        cfg.bind_tcp,
        cfg.retention.journal_max_mb,
        cfg.retention.journal_keep_mb,
        cfg.retention.blob_max_mb,
        cfg.retention.purge_days,
    );

    // Listeners bindés → l'instance est la nôtre : le marqueur nous
    // représente jusqu'à un arrêt propre (voir la branche signal).
    std::fs::write(&pid_path, std::process::id().to_string()).context("writing daemon.pid")?;

    let d1 = daemon.clone();
    let d2 = daemon.clone();
    tokio::spawn(async move { server::janitor(d2).await });
    let d4 = daemon.clone();
    tokio::spawn(async move { server::watchdog(d4).await });
    // Backfill stats d'usage (#448) : premier scan de tous les
    // journaux en chunks bornés — après le bind, sans bloquer le boot.
    daemon.usage_backfill();

    // Composants managés : orphelins d'un crash éventuel, autostarts et
    // boucle de sondes — après le bind des listeners : l'env injectée
    // (AGENTCONTROL_SOCK) n'est joignable qu'à partir d'ici.
    {
        let c = daemon.components.clone();
        tokio::spawn(async move { c.boot().await });
    }

    // Orchestrateur backlog natif : la boucle tourne toujours — la phase
    // porte l'activation (opt-in config ou bascule RPC à chaud).
    daemon.orch_boot();

    // File de revue locale : même mécanique — la boucle tourne
    // toujours, l'activation est portée par la phase du composant.
    daemon.rq_boot();

    // Re-scan périodique des `[agents.*]` de config.toml : profils
    // déclarés/modifiés/supprimés à la main pris en compte à chaud.
    daemon.agents_rescan_boot();

    // Idem `[[forges]]` : hôtes gitlab/gerrit édités à la main dans
    // config.toml → nouveau set de détection/sync sans restart.
    daemon.forges_rescan_boot();

    // Fraîcheur des capacités par profil (item #268) : re-sonde
    // périodique des profils dont l'instantané agent_caps.json est
    // absent ou périmé — un profil auto-découvert post-boot (#260) ou
    // une annonce provider périmée sont rattrapés sans action manuelle.
    daemon.caps_sweep_boot();

    // Rattrapage acp-* au boot (item #289) : un update depuis un
    // updater buggé (≤ 0.10.4-rc.9) n'a pas posé les adaptateurs
    // maison — le nouveau démon les installe depuis sa propre
    // release, une fois par version. Non bloquant : spawn_blocking,
    // agent_path_dirs() rescanne le dossier de l'exe à chaque
    // list_agents → effet immédiat sans restart.
    {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || selfupdate::acp_bootstrap(&root));
    }

    if crashed && !resumable.is_empty() {
        if cfg.auto_resume {
            let d3 = daemon.clone();
            tokio::spawn(async move { d3.auto_resume(resumable).await });
        } else {
            tracing::info!(
                "previous unclean shutdown — {} active session(s), auto resume disabled (auto_resume=false)",
                resumable.len()
            );
        }
    }

    // Les accept loops ne retournent jamais en pratique — si l'un le fait,
    // le select termine et supervisord relance : tracer la branche coupable.
    // `clean` distingue l'arrêt demandé (signal) d'une mort inattendue :
    // le marqueur n'est effacé que sur arrêt propre — tout autre exit
    // laisse un marqueur périmé → reprise auto au prochain démarrage.
    let d_shutdown = daemon.clone();
    let clean = tokio::select! {
        _ = server::accept_unix(d1, unix_listener) => {
            tracing::error!("accept_unix returned — unexpected stop");
            false
        }
        _ = server::accept_tcp(daemon, tcp_listener) => {
            tracing::error!("accept_tcp returned — unexpected stop");
            false
        }
        sig = shutdown_signal() => {
            tracing::info!(
                "signal {sig} received — stopping (sessions stay journaled on disk)"
            );
            true
        }
    };
    // Agents : killpg de l'arbre COMPLET de chaque session — propre ou
    // non. Sans ça, le drop du runtime ne tue que le leader
    // (kill_on_drop = SIGKILL sur le pid) et les petits-enfants des
    // adaptateurs npm (wrapper → binaire natif) survivent en orphelins
    // — la fuite #546. kill_for_respawn invalide aussi la génération :
    // un spawn en vol avorte au lieu de déposer un process que plus
    // rien ne tuerait.
    {
        let sessions: Vec<_> = d_shutdown.sessions.read().await.values().cloned().collect();
        // En parallèle + borne : un leader en D-state ne doit pas
        // retarder la mort des autres arbres ni le shutdown.
        let mut set = tokio::task::JoinSet::new();
        for s in sessions {
            set.spawn(async move {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(10), s.kill_for_respawn())
                        .await;
            });
        }
        while set.join_next().await.is_some() {}
    }
    // Composants managés : SIGTERM gracieux aux `process` vivants —
    // même destin que les agents, ils meurent avec le démon (et les
    // autostarts repartiront au prochain boot). Propre ou non : un
    // exit inattendu ne doit pas laisser d'orphelins managés.
    d_shutdown.components.shutdown().await;
    if clean {
        let _ = std::fs::remove_file(&pid_path);
    }
    tracing::info!(
        "=== agentcontrol-daemon stopped (pid {}) ===",
        std::process::id()
    );
    Ok(())
}

/// État du marqueur daemon.pid au démarrage.
enum PidMarker {
    /// Pas de marqueur → arrêt propre (ou premier démarrage).
    Absent,
    /// Marqueur présent mais le pid est mort/inconnu → arrêt brutal.
    Stale,
    /// Le pid du marqueur est un agentcontrol-daemon vivant.
    Running(u32),
}

fn read_pid_marker(path: &std::path::Path) -> Result<PidMarker> {
    let txt = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PidMarker::Absent),
        Err(e) => return Err(e).context("reading daemon.pid"),
    };
    let Ok(pid) = txt.trim().parse::<u32>() else {
        // Contenu illisible : écriture interrompue → arrêt brutal aussi.
        return Ok(PidMarker::Stale);
    };
    Ok(if daemon_process_alive(pid) {
        PidMarker::Running(pid)
    } else {
        PidMarker::Stale
    })
}

/// Vrai si `pid` est un agentcontrol-daemon vivant — via /proc (Linux).
/// Sans /proc ou si le pid appartient à un autre programme → faux, le
/// marqueur est traité comme périmé (sémantique crash).
fn daemon_process_alive(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .is_some_and(|n| n.contains("agentcontrol-daemon"))
}

/// SIGINT ou SIGTERM — le stop supervisord envoie SIGTERM : sans handler le
/// démon mourait sans laisser de trace dans son propre log.
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            _ = term.recv() => "SIGTERM",
        },
        Err(e) => {
            tracing::warn!("SIGTERM handler unavailable: {e}");
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ac-token-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn daemon_token_reused_across_restarts() {
        let root = tmpdir("reuse");
        let first = load_or_create_token(&root, "daemon.token").unwrap();
        assert!(is_token_shape(&first));
        // Second boot sur le même root = restart : le fichier gagne.
        let second = load_or_create_token(&root, "daemon.token").unwrap();
        assert_eq!(first, second);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn daemon_token_empty_or_malformed_regenerated() {
        let root = tmpdir("regen");
        for (i, contents) in ["", "   \n", "not-a-token", "abc\nextra"]
            .iter()
            .enumerate()
        {
            let p = root.join(format!("case-{i}.token"));
            std::fs::write(&p, contents).unwrap();
            let t = load_or_create_token(&root, &format!("case-{i}.token")).unwrap();
            assert!(is_token_shape(&t), "{contents:?} -> {t}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), t);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn daemon_token_orphan_part_never_read() {
        let root = tmpdir("part");
        // Jeton valide + .part orphelin : le .part est ignoré, pas de regen.
        let kept = "a".repeat(64);
        std::fs::write(root.join("daemon.token"), &kept).unwrap();
        std::fs::write(root.join("daemon.token.part"), "garbage").unwrap();
        assert_eq!(load_or_create_token(&root, "daemon.token").unwrap(), kept);
        // Sans jeton principal, un .part valide ne doit pas être promu.
        std::fs::remove_file(root.join("daemon.token")).unwrap();
        std::fs::write(root.join("daemon.token.part"), "b".repeat(64)).unwrap();
        let t = load_or_create_token(&root, "daemon.token").unwrap();
        assert!(is_token_shape(&t));
        assert_ne!(t, "b".repeat(64));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn regen_token_rotates_atomically() {
        let root = tmpdir("rotate");
        let first = load_or_create_token(&root, "daemon.token").unwrap();
        let second = regen_token(&root, "daemon.token").unwrap();
        assert_ne!(first, second);
        assert!(is_token_shape(&second));
        assert_eq!(
            std::fs::read_to_string(root.join("daemon.token")).unwrap(),
            second
        );
        assert!(!root.join("daemon.token.part").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    // Le garde n'admet que du loopback résolu — 127.0.0.0/8 entier,
    // ::1 et les noms (`localhost`) — et refuse jokers et adresses
    // externes, SocketAddr par SocketAddr.
    #[tokio::test]
    async fn loopback_only() {
        for a in [
            "127.0.0.1:7331",
            "127.0.0.2:7331",
            "[::1]:7331",
            "localhost:7331",
        ] {
            assert!(
                check_loopback("t", a, None).await.is_ok(),
                "{a} should pass"
            );
        }
        for a in ["0.0.0.0:7331", "192.168.1.10:7331", "[::]:7331"] {
            assert!(
                check_loopback("t", a, None).await.is_err(),
                "{a} should fail"
            );
        }
    }

    // Détection conteneur sur chemins injectés : /.dockerenv ou
    // /run/.containerenv suffisent ; sinon on grep le cgroup de PID 1
    // (docker, kubepods, containerd, lxc, podman…). Chemins absents →
    // faux, jamais de panique.
    #[test]
    fn container_markers_detects() {
        let dir = std::env::temp_dir().join(format!("ac-cmark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let none = dir.join("absent");
        let docker = dir.join(".dockerenv");
        let containerenv = dir.join("containerenv");
        let cgroup = dir.join("cgroup");
        std::fs::write(&docker, "").unwrap();
        std::fs::write(&cgroup, "12:memory:/docker/abc123\n").unwrap();

        assert!(container_markers(&docker, &none, &none));
        assert!(!container_markers(&none, &containerenv, &none));
        std::fs::write(&containerenv, "engine=podman\n").unwrap();
        assert!(container_markers(&none, &containerenv, &none));
        assert!(container_markers(&none, &none, &cgroup));
        // cgroup v2 sans marqueur → pas conteneur.
        std::fs::write(&cgroup, "0::/user.slice/user-1000.slice\n").unwrap();
        assert!(!container_markers(&none, &none, &cgroup));
        assert!(!container_markers(&none, &none, &none));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
