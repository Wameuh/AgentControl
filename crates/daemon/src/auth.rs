//! Auth guidée des agents (item #402) : re-login claude/codex depuis
//! AgentControl, sans SSH dans le terminal de l'hôte du démon.
//!
//! Un « driver » décrit comment un CLI agent expose son auth :
//! commande de statut machine-readable (`check_status`), commande de
//! login pilotable (`start_login`), mode de saisie (`feed_input` —
//! code OAuth collé ou clé API sur stdin) et instructions de repli
//! manuel (`manual`) affichées quand le pilotage est impossible.
//!
//! Flux (`AuthFlow`) : process login spawné avec stdin/stdout/stderr
//! pipés pour `claude auth login` / `codex login --with-api-key`
//! (fonctionnent hors-TTY). Exception : `claude setup-token` est un
//! TUI Ink qui hard-wrappe à la largeur du terminal — sur pipes il
//! peut émettre un token coupé que le flux persisterait tronqué
//! (#480) ; il tourne donc dans un PTY large (500 cols) dont le flux
//! de sortie est scanné en continu pour le token.
//!
//! Sécurité : la saisie utilisateur (code, clé API) n'est JAMAIS
//! journalisée — ni tracing, ni journal session, ni état persisté ;
//! elle part directement sur le stdin du process. Les credentials
//! restent sur l'hôte du démon, exactement comme un login manuel.
//! La sortie du process n'est pas non plus écrite dans daemon.log —
//! elle n'existe que dans les pushes de la connexion demandeuse.

use anyhow::{Context, Result};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use tracing::warn;

/// Une ligne de sortie du process de login, normalisée pour le client.
const OUT_LINE_MAX: usize = 400;
/// Borne du nombre de lignes conservées en « queue » d'affichage.
const OUT_QUEUE_MAX: usize = 200;
/// Durée de vie max d'un flux (l'utilisateur peut mettre du temps à
/// faire son OAuth) — au-delà le process est tué.
const FLOW_TTL: Duration = Duration::from_secs(15 * 60);
/// Silence max sans aucune sortie avant abandon — un `claude auth
/// login` qui n'émet plus rien est probablement bloqué.
const FLOW_IDLE: Duration = Duration::from_secs(10 * 60);
/// Timeout des sondes de statut (`auth status`, `login status`).
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);

/// Voie de saisie attendue par le flux de login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    /// OAuth « paste code » : le CLI affiche une URL, l'utilisateur
    /// s'authentifie dans son navigateur puis colle le code.
    PasteCode,
    /// Clé API lue sur stdin (`codex login --with-api-key`).
    ApiKeyStdin,
    /// `claude setup-token` : même échange OAuth paste-code, mais le
    /// CLI émet un token longue durée à la fin au lieu d'écrire les
    /// credentials fichier — le token est capturé (jamais journalisé)
    /// puis persisté en `CLAUDE_CODE_OAUTH_TOKEN` du profil.
    SetupToken,
}

impl LoginMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PasteCode => "paste_code",
            Self::ApiKeyStdin => "api_key",
            Self::SetupToken => "setup_token",
        }
    }
    /// Libellé de la saisie attendue dans les events `prompt`.
    pub fn prompt_kind(self) -> &'static str {
        match self {
            Self::PasteCode | Self::SetupToken => "code",
            Self::ApiKeyStdin => "api_key",
        }
    }
}

/// Driver d'auth d'un CLI agent.
#[derive(Debug, Clone)]
pub struct AuthDriver {
    /// argv[0] de l'outil (ex. "claude") — résolu sur le PATH du démon.
    pub tool: &'static str,
    /// Commande de statut machine-readable (sonde `check_status`).
    pub status_argv: &'static [&'static str],
    /// Commande de login pilotée par le flux.
    pub login_argv: &'static [&'static str],
    /// Voie de saisie du flux.
    pub mode: LoginMode,
    /// Instruction de repli quand le pilotage est impossible ou en
    /// échec — la commande exacte à taper dans le terminal intégré.
    pub manual: &'static str,
    /// Vrai si le driver sait parser la sortie de `status_argv`.
    pub status_parse: StatusParse,
    /// argv de `setup-token` quand le CLI sait émettre un token
    /// longue durée headless (`claude setup-token`) — `None` =
    /// fonctionnalité absente (codex).
    pub setup_argv: Option<&'static [&'static str]>,
}

/// Comment `status_argv` est interprété.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusParse {
    /// JSON `{loggedIn: bool, …}` sur stdout (claude auth status --json).
    ClaudeJson,
    /// Texte libre : « logged in » / « not logged in » (codex login status).
    LoggedInText,
}

const CLAUDE_DRIVER: AuthDriver = AuthDriver {
    tool: "claude",
    status_argv: &["claude", "auth", "status", "--json"],
    login_argv: &["claude", "auth", "login"],
    mode: LoginMode::PasteCode,
    manual: "dans le terminal intégré : `claude auth login`",
    status_parse: StatusParse::ClaudeJson,
    // Voie durable headless (#480) : token ~1 an sans rotation —
    // immunisé contre la race de refresh du fichier credentials.
    setup_argv: Some(&["claude", "setup-token"]),
};

const CODEX_DRIVER: AuthDriver = AuthDriver {
    tool: "codex",
    status_argv: &["codex", "login", "status"],
    login_argv: &["codex", "login", "--with-api-key"],
    mode: LoginMode::ApiKeyStdin,
    manual: "dans le terminal intégré : `codex login` (ou `codex login --with-api-key`)",
    status_parse: StatusParse::LoggedInText,
    setup_argv: None,
};

/// Résultat d'une sonde de statut.
#[derive(Debug, Clone, PartialEq)]
pub enum AuthStatus {
    /// Le CLI rapporte une session authentifiée.
    LoggedIn,
    /// Le CLI rapporte explicitement l'absence de session.
    LoggedOut,
    /// Credentials EFFACÉS par une race de refresh entre processus
    /// concurrents partageant le même fichier (claude : accessToken/
    /// refreshToken vides + expiresAt 0, métadonnées intactes —
    /// anthropics/claude-code#88583). `auth status` dit juste
    /// loggedIn:false — c'est la structure du fichier
    /// `.credentials.json` qui distingue le wipe d'un simple
    /// « jamais connecté ». Re-login requis, et ça recommencera tant
    /// que les sessions partagent le fichier → setup-token recommandé.
    Wiped,
    /// Sonde muette : CLI absent, timeout ou sortie imprévisible.
    Unknown(String),
}

impl AuthStatus {
    pub fn logged_in(&self) -> Option<bool> {
        match self {
            Self::LoggedIn => Some(true),
            Self::LoggedOut | Self::Wiped => Some(false),
            Self::Unknown(_) => None,
        }
    }
    /// Code d'état exposé aux clients (badge list_agents,
    /// auth_agent_status) — "ok"|"expired"|"wiped"|"unknown".
    pub fn badge_state(&self) -> &'static str {
        match self {
            Self::LoggedIn => "ok",
            Self::LoggedOut => "expired",
            Self::Wiped => "wiped",
            Self::Unknown(_) => "unknown",
        }
    }
}

/// Sonde complète : statut + extras que le CLI a pu rapporter
/// (échéance du refresh token OAuth — best effort, absent = None).
pub struct StatusProbe {
    pub status: AuthStatus,
    /// Échéance du refresh token en unix secs, si `auth status`
    /// l'expose (clé *refresh*expir* dans le JSON) — sinon None.
    pub refresh_expires_at: Option<i64>,
}

/// Mappe un id de profil agent (+ ses argv de spawn) vers un driver.
/// La correspondance se fait sur l'id du profil (claude, codex —
/// registry agents_auto) puis sur le basename de l'argv[0] des
/// commandes du profil : un `[agents.*]` custom pointant le même CLI
/// hérite du driver. gemini/devin/cursor/opencode et les profils
/// inconnus → `None` : rien de vérifié/pilotable → repli manuel.
pub fn driver_for(agent_id: &str, commands: &[Vec<String>]) -> Option<AuthDriver> {
    // alias = argv[0] basename reconnus en plus de l'outil lui-même :
    // les ids de profils auto du registre (acp-claude, codex-acp…)
    // et les adaptateurs community (claude-code-acp) pointent le même
    // CLI à authentifier.
    let aliases: &[(&str, &[&str])] = &[
        ("claude", &["claude", "acp-claude", "claude-code-acp"]),
        ("codex", &["codex", "codex-acp"]),
    ];
    let base = |a0: &str| {
        std::path::Path::new(a0)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    for (tool, names) in aliases {
        let hit = agent_id == *tool
            || commands.iter().any(|c| {
                c.first()
                    .map(|a0| names.contains(&base(a0).as_str()))
                    .unwrap_or(false)
            });
        if hit {
            return Some(if *tool == "claude" {
                CLAUDE_DRIVER.clone()
            } else {
                CODEX_DRIVER.clone()
            });
        }
    }
    None
}

/// `driver_for` + garde « l'outil est lançable » : sans binaire
/// résolvable le flux ne peut pas démarrer — le statut rapporte
/// `Unknown` et le login retombe sur les instructions manuelles.
pub fn driver_usable(driver: &AuthDriver) -> bool {
    crate::server::misc::command_available(driver.tool)
}

// ---------------------------------------------------------------------------
// Sonde de statut (check_status)
// ---------------------------------------------------------------------------

/// Exécute `status_argv` hors-TTY avec timeout — sortie bornée,
/// jamais de stdin (un `login status` ne doit rien lire). Bloquant :
/// à appeler sous `spawn_blocking`.
///
/// `env` = env du profil agent (`[agents.*].env`, templates déjà
/// substitués) : `CLAUDE_CONFIG_DIR`, `CODEX_HOME`… déterminent QUEL
/// compte est sondé — sans elle la sonde lirait le compte par défaut
/// du démon et validerait le mauvais auth.
pub fn probe_status(driver: &AuthDriver, env: &HashMap<String, String>) -> AuthStatus {
    probe_status_full(driver, env).status
}

/// `probe_status` + extras JSON (échéance refresh token) et détection
/// du wipe de credentials (claude) — la variante complète pour les
/// badges et auth_agent_status.
pub fn probe_status_full(driver: &AuthDriver, env: &HashMap<String, String>) -> StatusProbe {
    let mut cmd = std::process::Command::new(driver.status_argv[0]);
    cmd.args(&driver.status_argv[1..])
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return StatusProbe {
                status: AuthStatus::Unknown(format!("spawn: {e}")),
                refresh_expires_at: None,
            }
        }
    };
    // Les pipes sont drainées PENDANT l'attente : un CLI qui émet
    // plus que le buffer pipe (~64 Kio) bloquerait en écriture et la
    // sonde attendrait le timeout complet pour rien.
    let out_h = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = std::io::Read::read_to_end(&mut p, &mut b);
            b
        })
    });
    let err_h = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = std::io::Read::read_to_end(&mut p, &mut b);
            b
        })
    });
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return StatusProbe {
                        status: AuthStatus::Unknown("status probe timeout".into()),
                        refresh_expires_at: None,
                    };
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                return StatusProbe {
                    status: AuthStatus::Unknown(format!("wait: {e}")),
                    refresh_expires_at: None,
                }
            }
        }
    };
    let mut out = String::new();
    if let Some(h) = out_h {
        if let Ok(b) = h.join() {
            out.push_str(&String::from_utf8_lossy(&b));
        }
    }
    if let Some(h) = err_h {
        if let Ok(b) = h.join() {
            out.push('\n');
            out.push_str(&String::from_utf8_lossy(&b));
        }
    }
    if !status.success() && out.trim().is_empty() {
        return StatusProbe {
            status: AuthStatus::Unknown(format!("exit {}", status.code().unwrap_or(-1))),
            refresh_expires_at: None,
        };
    }
    let mut probe = StatusProbe {
        status: parse_status(driver.status_parse, &out),
        // Échéance du refresh token : best effort sur le JSON claude
        // (les autres drivers n'en exposent pas).
        refresh_expires_at: if driver.status_parse == StatusParse::ClaudeJson {
            first_json_object(&out).and_then(|v| refresh_token_expiry(&v))
        } else {
            None
        },
    };
    // Wipe de credentials (claude, #480) : `auth status` dit
    // loggedIn:false dans les deux cas — le fichier
    // `.credentials.json` distingue « tokens effacés par une race de
    // refresh » d'un simple « jamais connecté ». Structure seule,
    // jamais de valeur lue ni journalisée.
    if probe.status == AuthStatus::LoggedOut
        && driver.tool == "claude"
        && claude_credentials_wiped(env)
    {
        probe.status = AuthStatus::Wiped;
    }
    probe
}

/// Interprète la sortie de la commande de statut.
pub fn parse_status(kind: StatusParse, out: &str) -> AuthStatus {
    match kind {
        StatusParse::ClaudeJson => {
            // `claude auth status --json` : {"loggedIn":true,...} —
            // certaines versions préfixent du bruit : on isole le
            // premier objet JSON équilibré.
            if let Some(v) = first_json_object(out) {
                if let Some(b) = v.get("loggedIn").and_then(Value::as_bool) {
                    return if b {
                        AuthStatus::LoggedIn
                    } else {
                        AuthStatus::LoggedOut
                    };
                }
            }
            AuthStatus::Unknown("unparseable claude auth status".into())
        }
        StatusParse::LoggedInText => {
            let l = out.to_lowercase();
            if l.contains("not logged in") || l.contains("logged out") {
                AuthStatus::LoggedOut
            } else if l.contains("logged in") {
                AuthStatus::LoggedIn
            } else {
                AuthStatus::Unknown("unparseable codex login status".into())
            }
        }
    }
}

/// Répertoire de credentials claude : `CLAUDE_CONFIG_DIR` du profil
/// (env déjà substituée) prime, sinon `~/.claude` — HOME du profil
/// puis HOME du démon. `None` = HOME introuvable → pas de wipe
/// détectable (on ne devine pas un autre HOME que celui sondé).
pub fn claude_config_dir(env: &HashMap<String, String>) -> Option<std::path::PathBuf> {
    if let Some(d) = env.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
        return Some(std::path::PathBuf::from(d));
    }
    let home = env
        .get("HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))?;
    Some(home.join(".claude"))
}

/// Vrai si `~/.claude/.credentials.json` (ou l'équivalent
/// `CLAUDE_CONFIG_DIR`) montre un WIPE : `claudeAiOauth` présent avec
/// accessToken ET refreshToken vides et expiresAt nul, MAIS des
/// métadonnées non vides (subscriptionType, scopes…) — la signature
/// exacte du bug upstream où l'échec de refresh vide le fichier au
/// lieu de le laisser intact (anthropics/claude-code#88583). Un
/// fichier absent, non-JSON, sans `claudeAiOauth`, ou avec des
/// jetons non vides → false. Ne lit que la STRUCTURE : les valeurs
/// de jetons ne sont jamais inspectées au-delà de « vide ou non ».
pub fn claude_credentials_wiped(env: &HashMap<String, String>) -> bool {
    let Some(dir) = claude_config_dir(env) else {
        return false;
    };
    let path = dir.join(".credentials.json");
    // Lecture bornée : un fichier corrompu énorme ne doit pas être
    // aspiré en mémoire pour une sonde de statut.
    let text = std::fs::File::open(&path)
        .ok()
        .and_then(|f| {
            use std::io::Read;
            let mut buf = String::new();
            f.take(256 * 1024).read_to_string(&mut buf).ok()?;
            Some(buf)
        });
    let Some(text) = text else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    // Les credentials OAuth vivent sous `claudeAiOauth` ; à défaut on
    // regarde la racine (certaines versions aplatissent).
    let o = v.get("claudeAiOauth").unwrap_or(&v);
    let Some(obj) = o.as_object() else { return false };
    // Un objet sans AUCUNE des trois clés n'est pas un fichier de
    // credentials → pas un wipe.
    if !obj.contains_key("accessToken") && !obj.contains_key("refreshToken") {
        return false;
    }
    let empty_str = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    };
    let expires_zero = match obj.get("expiresAt") {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(1) == 0,
        Some(Value::String(s)) => {
            let s = s.trim();
            s.is_empty() || s == "0"
        }
        _ => false,
    };
    if !(empty_str("accessToken") && empty_str("refreshToken") && expires_zero) {
        return false;
    }
    // Les trois champs sont vides — wipe seulement si des métadonnées
    // survivent (sinon c'est un fichier vide = jamais loggé).
    const TOKEN_KEYS: [&str; 3] = ["accessToken", "refreshToken", "expiresAt"];
    obj.iter().any(|(k, val)| {
        !TOKEN_KEYS.contains(&k.as_str())
            && match val {
                Value::Null => false,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
                _ => true,
            }
    })
}

/// Échéance du refresh token OAuth dans le JSON `auth status` :
/// recherche récursive (profondeur ≤3) d'une clé contenant « refresh »
/// ET « expir » (refreshTokenExpiresAt, refreshExpiresAt…) ou de la
/// clé documentée `loginExpiresAt` émise par les CLI actuels.
/// Valeur acceptée : RFC3339, entier unix (s ou ms) ou chaîne
/// numérique. La plus proche échéance gagne ; illisible → ignorée.
fn refresh_token_expiry(v: &Value) -> Option<i64> {
    fn walk(v: &Value, depth: u8, best: &mut Option<i64>) {
        if depth > 3 {
            return;
        }
        match v {
            Value::Object(m) => {
                for (k, val) in m {
                    let kl = k.to_ascii_lowercase();
                    let expiry_key = (kl.contains("refresh") && kl.contains("expir"))
                        || kl == "loginexpiresat";
                    if expiry_key {
                        if let Some(t) = parse_expiry_value(val) {
                            *best = Some(best.map_or(t, |b: i64| b.min(t)));
                        }
                    }
                    walk(val, depth + 1, best);
                }
            }
            Value::Array(a) => {
                for val in a {
                    walk(val, depth + 1, best);
                }
            }
            _ => {}
        }
    }
    fn parse_expiry_value(val: &Value) -> Option<i64> {
        match val {
            Value::Number(n) => n.as_i64().map(normalize_unix),
            Value::String(s) => {
                let s = s.trim();
                if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
                    return Some(t.timestamp());
                }
                s.parse::<i64>().ok().map(normalize_unix)
            }
            _ => None,
        }
    }
    /// Unix ms vs s : > ~33 000 ans en secondes = des millisecondes.
    fn normalize_unix(t: i64) -> i64 {
        if t > 1_000_000_000_000 {
            t / 1000
        } else {
            t
        }
    }
    let mut best = None;
    walk(v, 0, &mut best);
    best
}

/// Extrait le premier objet JSON `{…}` d'une sortie possiblement bruitée.
fn first_json_object(s: &str) -> Option<Value> {
    let start = s.find('{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for (i, c) in s[start..].char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&s[start..=start + i]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Flux de login (start_login / feed_input / cancel)
// ---------------------------------------------------------------------------

/// État courant d'un flux — sérialisé dans les events et `auth_get`.
#[derive(Debug, Clone, PartialEq)]
pub enum FlowState {
    /// Process lancé, en attente de la première instruction (URL).
    Starting,
    /// Saisie utilisateur attendue (code OAuth ou clé API).
    AwaitingInput { kind: &'static str },
    /// Login validé par la sonde de statut.
    Done { detail: String },
    /// Échec : process mort sans session, timeout, erreur de spawn.
    Failed { detail: String },
    /// Annulé par le client.
    Cancelled,
}

impl FlowState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::AwaitingInput { .. } => "awaiting_input",
            Self::Done { .. } => "done",
            Self::Failed { .. } => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Done { .. } | Self::Failed { .. } | Self::Cancelled
        )
    }
}

/// Une frame `auth_event` prête à pousser — le handler serveur la
/// complète avec `{"push":"auth_event","auth":id,…}`.
#[derive(Debug)]
pub struct AuthEvent {
    pub kind: &'static str,
    pub fields: Value,
}

/// Sink des events : closure appelée par le flux (Outbox de la conn
/// demandeuse côté serveur — jamais journalisée).
pub type AuthSink = Arc<dyn Fn(AuthEvent) + Send + Sync>;

/// Réceptacle du token émis par `claude setup-token` : appelé UNE
/// fois quand le flux a capturé un token et que le process a réussi.
/// Le token n'est JAMAIS passé par les events ni les logs — cette
/// closure est le seul chemin (persist config.toml côté serveur).
/// Async : la persistance touche la map des profils (RwLock async).
pub type AuthTokenSink = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        + Send
        + Sync,
>;

struct FlowInner {
    state: FlowState,
    /// Horodatage de la transition terminale (GC des flows done).
    ended_at: Option<Instant>,
    /// Dernière URL OAuth extraite ( conservée pour auth_get).
    url: Option<String>,
    /// Queue bornée des dernières lignes de sortie (diagnostic).
    tail: std::collections::VecDeque<String>,
    /// Token capé en mode SetupToken — secret : jamais sérialisé dans
    /// snapshot/events ; consommé par token_sink à la fin du flux.
    setup_token: Option<String>,
}

/// Handle du process de login : pipes tokio pour les modes
/// paste-code/api-key ; PTY large pour SetupToken — `claude
/// setup-token` est un TUI Ink qui hard-wrappe à la largeur du
/// terminal : sur pipes le token peut être coupé et un fragment
/// persisté en « succès » (review #550). Le PTY tourne à 500 cols —
/// au-delà de toute longueur réelle de token — et sa sortie est
/// scannée en continu (buffer dé-wrappé) plutôt que ligne par ligne.
enum Proc {
    Pipe {
        stdin: AsyncMutex<Option<ChildStdin>>,
        child: AsyncMutex<Child>,
    },
    Pty {
        /// Écriture côté master (code OAuth collé) — std Write
        /// bloquant, toujours via spawn_blocking dans `feed`.
        writer: Arc<std::sync::Mutex<Box<dyn Write + Send>>>,
        child: Arc<std::sync::Mutex<Box<dyn portable_pty::Child + Send + Sync>>>,
        /// Gardé vivant tant que le flux vit : le drop ferme le
        /// master → EOF/SIGHUP côté process.
        master: std::sync::Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>,
    },
}

/// Flux de login piloté — vit dans la map du démon, cycle de vie
/// borné par TTL/idle ; `Drop` tue le process.
pub struct AuthFlow {
    pub id: String,
    pub agent: String,
    driver: AuthDriver,
    inner: Mutex<FlowInner>,
    /// tokio::Mutex : feed/cancel sont async (write stdin, kill).
    proc: Proc,
    sink: AuthSink,
    /// Réceptacle du token setup-token (None hors mode SetupToken).
    token_sink: Option<AuthTokenSink>,
    started: Instant,
    last_output: Mutex<Instant>,
    seq: std::sync::atomic::AtomicU64,
}

impl AuthFlow {
    /// Démarre le process de login du driver et sa surveillance.
    /// `sink` reçoit les events dans l'ordre (une seule tâche émet —
    /// le lecteur de sortie). Synchrone (spawn = fork/exec, pas
    /// d'AIO) : l'appelant peut insérer le flux dans sa map sous le
    /// même verrou que le check single-flight — deux `auth_agent_login`
    /// concurrents ne peuvent pas créer deux flux pour un agent.
    /// Renvoie le flux ou l'erreur de spawn.
    /// `env` = env du profil agent (templates substitués) — le login
    /// doit écrire les credentials dans le MÊME contexte que les
    /// sessions du profil (ex. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
    /// Sans elle le CLI écrirait sur le compte par défaut du démon.
    /// `token_sink` = réceptacle du token `claude setup-token`
    /// (persist `[agents.*.env]` côté serveur) — `None` pour les
    /// autres modes.
    pub fn start(
        id: String,
        agent: String,
        driver: AuthDriver,
        env: HashMap<String, String>,
        sink: AuthSink,
        status_probe: Arc<dyn Fn() -> AuthStatus + Send + Sync>,
        token_sink: Option<AuthTokenSink>,
    ) -> Result<Arc<Self>> {
        let argv = driver.login_argv;
        // Channel de lignes partagé par les deux voies de spawn :
        // pipes tokio (read_lines) ou thread PTY (lignes décodées du
        // flux octet). Une seule file → une seule supervise.
        let (tx, rx) = mpsc::channel::<String>(256);
        let proc = if driver.mode == LoginMode::SetupToken {
            Self::spawn_pty(&argv, &env, tx.clone())
        } else {
            Self::spawn_pipe(&argv, &env, tx.clone())
        }
        .context("login spawn")?;
        drop(tx);
        let now = Instant::now();
        let flow = Arc::new(Self {
            id,
            agent,
            driver: driver.clone(),
            inner: Mutex::new(FlowInner {
                state: FlowState::Starting,
                ended_at: None,
                url: None,
                tail: std::collections::VecDeque::new(),
                setup_token: None,
            }),
            proc,
            sink: sink.clone(),
            token_sink,
            started: now,
            last_output: Mutex::new(now),
            seq: std::sync::atomic::AtomicU64::new(0),
        });
        // Voie api_key : le CLI lit stdin d'emblée — le prompt est
        // poussé tout de suite (pas d'URL à attendre).
        if driver.mode == LoginMode::ApiKeyStdin {
            flow.set_state(FlowState::AwaitingInput { kind: "api_key" });
            flow.emit("prompt", json!({"prompt": "api_key"}));
        }
        // Supervision : parse des lignes, état, fin de process,
        // timeouts — UNE tâche, ordre préservé.
        let f = Arc::clone(&flow);
        tokio::spawn(async move {
            f.supervise(rx, status_probe).await;
        });
        // Garde-fou global : TTL + idle → cancel (la surveillance
        // vérifie à chaque ligne ; un flux totalement muet est tué
        // par la tâche de garde ci-dessous).
        let f2 = Arc::clone(&flow);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                if f2.inner.lock().unwrap().state.is_terminal() {
                    return;
                }
                let idle = f2.last_output.lock().unwrap().elapsed();
                if f2.started.elapsed() > FLOW_TTL || idle > FLOW_IDLE {
                    warn!("auth flow {} timed out", f2.id);
                    f2.finish_failed("login timed out".into()).await;
                    return;
                }
            }
        });
        Ok(flow)
    }

    /// Spawn « pipes » : stdin/stdout/stderr pipés, TERM=dumb — les
    /// modes paste-code/api-key n'ont pas besoin d'un TTY.
    /// tokio Command::spawn est synchrone (fork/exec) — pas de
    /// timeout possible ; un exec qui pend reste un child tué par
    /// kill_on_drop au drop du flux.
    fn spawn_pipe(
        argv: &[&'static str],
        env: &HashMap<String, String>,
        tx: mpsc::Sender<String>,
    ) -> Result<Proc> {
        let mut cmd = Command::new(argv[0]);
        cmd.args(&argv[1..])
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Le login ne doit JAMAIS attendre une saisie terminal
            // (pas de TTY → les CLI basculent sur stdin/stdout).
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .kill_on_drop(true);
        let mut spawned = cmd.spawn().context("login spawn")?;
        let stdin = spawned.stdin.take().context("login stdin")?;
        let stdout = spawned.stdout.take().context("login stdout")?;
        let stderr = spawned.stderr.take().context("login stderr")?;
        // Lecteurs stdout+stderr → une file de lignes partagée.
        // ChildStdout/ChildStderr sont des types distincts — le pump
        // est générique sur AsyncRead.
        tokio::spawn(read_lines(stdout, tx.clone()));
        tokio::spawn(read_lines(stderr, tx.clone()));
        Ok(Proc::Pipe {
            stdin: AsyncMutex::new(Some(stdin)),
            child: AsyncMutex::new(spawned),
        })
    }

    /// Spawn « PTY » pour `claude setup-token` : TUI Ink exigeant un
    /// vrai terminal — 500 cols pour que le token (~100 car.) ne soit
    /// jamais hard-wrappé ; la sortie est lue en flux d'octets par un
    /// thread et re-découpée en lignes pour la supervise. L'env du
    /// profil est passé comme pour les pipes.
    fn spawn_pty(
        argv: &[&'static str],
        env: &HashMap<String, String>,
        tx: mpsc::Sender<String>,
    ) -> Result<Proc> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 50,
                cols: 500,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("pty open")?;
        let mut pcmd = CommandBuilder::new(argv[0]);
        pcmd.args(argv[1..].iter());
        for (k, v) in env {
            pcmd.env(k, v);
        }
        pcmd.env("TERM", "xterm-256color");
        pcmd.env("COLORTERM", "truecolor");
        let child = pair.slave.spawn_command(pcmd).context("login spawn")?;
        // Le slave doit être fermé côté parent : sans ça le master ne
        // voit jamais EOF à la mort du process (cf. term.rs).
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().context("pty reader")?;
        let writer = pair.master.take_writer().context("pty writer")?;
        // Reader : octets → lignes complètes ('\n') dans le channel
        // partagé. Le TUI repeint l'écran (CR/curseur) : les lignes
        // sont sales mais strip_ansi + bornes de la supervise
        // s'en chargent ; le token est capté sur le buffer continu.
        std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 8192];
            loop {
                match reader.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        while let Some(i) = buf.iter().position(|&b| b == b'\n') {
                            let mut line: Vec<u8> = buf.drain(..=i).collect();
                            line.pop(); // '\n' — le '\r' éventuel part au trim
                            if tx
                                .blocking_send(String::from_utf8_lossy(&line).into_owned())
                                .is_err()
                            {
                                return;
                            }
                        }
                        // Flux sans '\n' (dernier morceau) : borne
                        // large — un TUI peut émettre des frames sans
                        // retour ligne ; on vide pour ne pas gonfler.
                        if buf.len() > 1024 * 1024 {
                            buf.clear();
                        }
                    }
                    Err(_) => break, // EIO = slave fermé (mort du process)
                }
            }
            if !buf.is_empty() {
                let _ = tx.blocking_send(String::from_utf8_lossy(&buf).into_owned());
            }
        });
        Ok(Proc::Pty {
            writer: Arc::new(std::sync::Mutex::new(Box::new(writer))),
            child: Arc::new(std::sync::Mutex::new(child)),
            master: std::sync::Mutex::new(Some(pair.master)),
        })
    }

    /// Émet un event `auth_event` vers la connexion demandeuse.
    fn emit(&self, kind: &'static str, fields: Value) {
        self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (self.sink)(AuthEvent { kind, fields });
    }

    /// Mode de login du flux ("paste_code"|"api_key"|"setup_token")
    /// — le single-flight RPC compare au mode demandé : un flux
    /// vivant d'un AUTRE mode ne doit jamais être « rattaché ».
    pub fn mode(&self) -> LoginMode {
        self.driver.mode
    }

    /// État courant pour `auth_get` / les réponses RPC.
    pub fn snapshot(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        let mut v = json!({
            "auth": self.id,
            "agent": self.agent,
            "state": inner.state.as_str(),
            // mode + manual : une réponse `already_running` (snapshot
            // brut) garde le repli manuel et le type de saisie —
            // le client n'a pas besoin de les re-demander.
            "mode": self.driver.mode.as_str(),
            "manual": self.driver.manual,
        });
        if let Some(u) = &inner.url {
            v["url"] = json!(u);
        }
        if let FlowState::AwaitingInput { kind } = &inner.state {
            v["prompt"] = json!(kind);
        }
        match &inner.state {
            FlowState::Done { detail } | FlowState::Failed { detail } => {
                v["detail"] = json!(detail)
            }
            _ => {}
        }
        if let Some(l) = inner.tail.back() {
            v["last_line"] = json!(l);
        }
        v
    }

    /// Soumet une saisie au process (code OAuth / clé API). La valeur
    /// n'est jamais loguée ni conservée — écriture directe stdin/PTY.
    pub async fn feed(&self, input: &str) -> Result<()> {
        match &self.proc {
            Proc::Pipe { stdin, .. } => {
                let mut g = stdin.lock().await;
                let Some(stdin) = g.as_mut() else {
                    anyhow::bail!("login process stdin closed");
                };
                stdin
                    .write_all(input.as_bytes())
                    .await
                    .context("write login stdin")?;
                stdin.write_all(b"\n").await?;
                stdin.flush().await?;
                // `codex login --with-api-key` lit stdin jusqu'à EOF
                // (read_to_string) : un saut de ligne ne suffit pas, il
                // attendrait indéfiniment. On ferme stdin pour livrer EOF —
                // le ChildStdin droppé émet la fermeture côté process.
                // PasteCode garde stdin ouvert (le CLI peut re-demander).
                if self.driver.mode == LoginMode::ApiKeyStdin {
                    g.take();
                }
            }
            Proc::Pty { writer, .. } => {
                // Write std bloquant → spawn_blocking (un buffer PTY
                // plein ne doit pas geler l'executor async).
                let w = Arc::clone(writer);
                let data = input.as_bytes().to_vec();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut g = w.lock().unwrap();
                    // Ink en raw mode : Entrée = '\r' — un '\n' collé
                    // au burst du collage est absorbé comme de la
                    // suite du paste, le code reste dans le champ.
                    // On écrit le texte, on laisse le TUI encaisser le
                    // paste (~200 ms, convention tui.rs), puis '\r'
                    // SEUL dans un write séparé.
                    g.write_all(&data)
                        .and_then(|_| g.flush())
                        .context("write pty")?;
                    std::thread::sleep(Duration::from_millis(200));
                    g.write_all(b"\r")
                        .and_then(|_| g.flush())
                        .context("write pty enter")
                })
                .await
                .context("pty write join")??;
            }
        }
        Ok(())
    }

    /// Tue le process de login (pipes ou PTY) — les deux voies.
    async fn kill_proc(&self) {
        match &self.proc {
            Proc::Pipe { child, .. } => {
                let _ = child.lock().await.start_kill();
            }
            Proc::Pty { child, master, .. } => {
                {
                    let mut c = child.lock().unwrap();
                    let _ = c.kill();
                }
                // Drop du master : EOF/SIGHUP côté process.
                *master.lock().unwrap() = None;
            }
        }
    }

    /// Annule le flux : tue le process, état `cancelled`.
    pub async fn cancel(&self) {
        self.kill_proc().await;
        self.set_state(FlowState::Cancelled);
        self.emit("state", json!({"state": "cancelled"}));
    }

    fn set_state(&self, s: FlowState) {
        let mut inner = self.inner.lock().unwrap();
        if s.is_terminal() && inner.ended_at.is_none() {
            inner.ended_at = Some(Instant::now());
        }
        inner.state = s;
    }

    /// Âge depuis la transition terminale (None = flux vivant).
    /// Sert à la GC : un flux `done` reste interrogeable ~2 min pour
    /// que le client lise le résultat final.
    pub fn ended_secs_ago(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .ended_at
            .map(|t| t.elapsed().as_secs())
    }

    /// Sonde de statut en `spawn_blocking` — la closure est synchrone
    /// et bornée (≤ STATUS_TIMEOUT) mais ne doit pas geler l'executor.
    async fn probe_async(probe: &Arc<dyn Fn() -> AuthStatus + Send + Sync>) -> AuthStatus {
        let p = Arc::clone(probe);
        tokio::task::spawn_blocking(move || p())
            .await
            .unwrap_or(AuthStatus::Unknown("status probe join".into()))
    }

    async fn finish_failed(&self, detail: String) {
        if self.inner.lock().unwrap().state.is_terminal() {
            return;
        }
        self.set_state(FlowState::Failed {
            detail: detail.clone(),
        });
        self.emit(
            "state",
            json!({"state": "failed", "detail": bound(&detail, 300)}),
        );
        self.kill_proc().await;
    }

    /// Boucle de supervision : consomme les lignes de sortie, pilote
    /// l'état, détecte la fin du process et valide par la sonde.
    async fn supervise(
        self: &Arc<Self>,
        mut rx: mpsc::Receiver<String>,
        status_probe: Arc<dyn Fn() -> AuthStatus + Send + Sync>,
    ) {
        let mut saw_input_prompt = false;
        while let Some(line) = rx.recv().await {
            *self.last_output.lock().unwrap() = Instant::now();
            // Deux représentations : `raw` = ligne ANSI-stripée NON
            // tronquée (détection URL/prompts — une URL OAuth complète
            // doit survivre entière), `clean` = bornée pour l'affichage
            // et le tail. L'URL extraite de `raw` est conservée à part
            // (borne propre 2048) — jamais le `clean` amputé.
            let raw = strip_ansi(&line);
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            // Mode SetupToken : le CLI imprime le token en clair sur
            // stdout — on le capture pour le token_sink et on le
            // masque partout où la ligne peut être affichée (events,
            // tail, last_line). Jamais journalisé. La correspondance
            // est CONTIGUË par ligne : le PTY large (500 cols) rend le
            // wrap impossible pour un token ~100 car. ; un token
            // réellement coupé N'EST PAS recousu — ce serait
            // ambigu (le texte suivant peut STARTER par des caractères
            // du charset) → pas de token → échec explicite, jamais un
            // fragment persisté.
            if self.driver.mode == LoginMode::SetupToken {
                if let Some(tok) = find_setup_token(raw) {
                    self.inner.lock().unwrap().setup_token = Some(tok);
                }
            }
            let clean = bound(redact_secrets(raw).trim(), OUT_LINE_MAX).to_string();
            {
                let mut inner = self.inner.lock().unwrap();
                inner.tail.push_back(clean.clone());
                while inner.tail.len() > OUT_QUEUE_MAX {
                    inner.tail.pop_front();
                }
            }
            self.emit("output", json!({"text": clean}));

            // URL OAuth → event dédié (cliquable côté client) + état.
            if let Some(url) = extract_url(raw) {
                self.inner.lock().unwrap().url = Some(url.clone());
                self.emit("url", json!({"url": url}));
                if self.inner.lock().unwrap().state == FlowState::Starting {
                    self.set_state(FlowState::AwaitingInput { kind: "code" });
                    self.emit("prompt", json!({"prompt": self.driver.mode.prompt_kind()}));
                    saw_input_prompt = true;
                }
                continue;
            }
            {
                let low = raw.to_lowercase();
                if (low.contains("paste code") || low.contains("paste the code"))
                    && !saw_input_prompt
                {
                    saw_input_prompt = true;
                    self.set_state(FlowState::AwaitingInput { kind: "code" });
                    self.emit("prompt", json!({"prompt": "code"}));
                    continue;
                }
                // Succès rapporté par le CLI → validation par la sonde.
                // Inutilisable en SetupToken : le token est persisté
                // via CLAUDE_CODE_OAUTH_TOKEN, le fichier credentials
                // n'est pas réécrit — la sonde dirait loggedIn:false.
                if self.driver.mode != LoginMode::SetupToken
                    && (low.contains("login successful")
                        || low.contains("successfully logged in")
                        || low.contains("authentication successful"))
                {
                    self.verify_done(&status_probe).await;
                    return;
                }
            }
        }
        // Sortie fermée : stdout+stderr/PTY épuisés — le process est
        // mort ou sur le point de l'être. Attendre son statut puis
        // valider. PTY : wait() est bloquant → spawn_blocking.
        let exit_ok = match &self.proc {
            Proc::Pipe { child, .. } => {
                let mut c = child.lock().await;
                match c.wait().await {
                    Ok(s) => s.success(),
                    Err(e) => {
                        self.finish_failed(format!("login wait: {e}")).await;
                        return;
                    }
                }
            }
            Proc::Pty { child, .. } => {
                let c = Arc::clone(child);
                tokio::task::spawn_blocking(move || {
                    c.lock()
                        .unwrap()
                        .wait()
                        .map(|s| s.exit_code() == 0)
                        .unwrap_or(false)
                })
                .await
                .unwrap_or(false)
            }
        };
        if self.inner.lock().unwrap().state.is_terminal() {
            return;
        }
        // SetupToken : succès = exit 0 + token capturé, persisté via
        // token_sink (config.toml du profil). Pas de sonde de statut :
        // le fichier credentials n'est pas concerné par ce flux.
        if self.driver.mode == LoginMode::SetupToken {
            let token = self.inner.lock().unwrap().setup_token.clone();
            match (exit_ok, token) {
                (true, Some(tok)) => {
                    if let Some(hook) = &self.token_sink {
                        if let Err(e) = hook(tok).await {
                            self.finish_failed(format!("token save failed: {e:#}")).await;
                            return;
                        }
                    }
                    self.set_state(FlowState::Done {
                        detail: "setup token saved".into(),
                    });
                    self.emit("state", json!({"state": "done"}));
                }
                (true, None) => {
                    self.finish_failed("setup-token ended without emitting a token".into())
                        .await;
                }
                (false, _) => {
                    let detail = self
                        .inner
                        .lock()
                        .unwrap()
                        .tail
                        .back()
                        .cloned()
                        .unwrap_or_else(|| "setup-token failed".into());
                    self.finish_failed(bound(&detail, 300)).await;
                }
            }
            return;
        }
        let _ = exit_ok;
        // Process terminé : la session a-t-elle été créée ? La sonde
        // de statut est la seule source de vérité (le code collé a pu
        // être refusé sans message clair).
        match Self::probe_async(&status_probe).await.logged_in() {
            Some(true) => self.verify_done(&status_probe).await,
            Some(false) => {
                let detail = self
                    .inner
                    .lock()
                    .unwrap()
                    .tail
                    .back()
                    .cloned()
                    .unwrap_or_else(|| "login failed".into());
                self.finish_failed(bound(&detail, 300)).await;
            }
            None => {
                // Sonde muette : on ne peut pas conclure — échec
                // explicite avec la dernière ligne en diagnostic.
                let detail = self
                    .inner
                    .lock()
                    .unwrap()
                    .tail
                    .back()
                    .cloned()
                    .unwrap_or_else(|| "login ended, status unknown".into());
                self.finish_failed(bound(&detail, 300)).await;
            }
        }
    }

    /// Validation « done » : re-sonde le statut — `done` seulement si
    /// le CLI confirme la session (un « success » affiché peut être
    /// mensonger sur un refresh partiel).
    async fn verify_done(&self, status_probe: &Arc<dyn Fn() -> AuthStatus + Send + Sync>) {
        if self.inner.lock().unwrap().state.is_terminal() {
            return;
        }
        match Self::probe_async(status_probe).await.logged_in() {
            Some(true) => {
                self.set_state(FlowState::Done {
                    detail: "authenticated".into(),
                });
                self.emit("state", json!({"state": "done"}));
            }
            Some(false) => {
                self.finish_failed("login reported success but status check failed".into())
                    .await
            }
            None => {
                self.finish_failed("login reported success but status check inconclusive".into())
                    .await
            }
        }
    }
}

/// Pump d'une sortie de process (stdout ou stderr) : lignes → file
/// partagée, sortie du process ou file morte → fin de tâche.
async fn read_lines<R>(pipe: R, tx: mpsc::Sender<String>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let mut lines = BufReader::new(pipe).lines();
    while let Ok(Some(l)) = lines.next_line().await {
        if tx.send(l).await.is_err() {
            break;
        }
    }
}

/// Retire les séquences ANSI d'une ligne (sans troncature — la borne
/// d'affichage est appliquée par l'appelant via `bound`).
fn strip_ansi(s: &str) -> String {
    // ANSI CSI/OSC : ESC [ … letter, ESC ] … BEL/ST.
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for c2 in chars.by_ref() {
                        if ('@'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    for c2 in chars.by_ref() {
                        if c2 == '\u{7}' || c2 == '\u{1b}' {
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Ligne affichable : ANSI retiré + borne d'affichage. Utilisée par
/// les tests (la supervision inline `strip_ansi` + `bound` pour
/// garder l'URL complète hors de la troncature).
#[cfg(test)]
fn sanitize_line(s: &str) -> String {
    bound(strip_ansi(s).trim(), OUT_LINE_MAX).to_string()
}

/// Préfixe des jetons OAuth Claude (`sk-ant-oat…` setup-token,
/// `sk-ant-…` clés) — le seul motif de secret que le flux auth peut
/// voir passer en clair (sortie de `claude setup-token`).
const OAUTH_TOKEN_PREFIX: &str = "sk-ant-";

/// Longueur MINIMALE d'un setup-token capturé (~100 car. en réel) :
/// en dessous, c'est un fragment (wrap, frame TUI tronquée, collage
/// partiel) — on préfère un échec explicite à persister un secret
/// invalide en annonçant « réparé ».
const SETUP_TOKEN_MIN_LEN: usize = 64;

/// Extrait le PLUS LONG jeton `sk-ant-…` d'une ligne : correspondance
/// CONTIGUË de charset `[A-Za-z0-9_-]` — aucune traversée de frontière
/// de ligne (un wrap TUI produirait un faux token recousu avec le
/// texte suivant ; le PTY 500 cols rend ce cas impossible, et un
/// token réellement fragmenté doit échouer, pas être persisté).
fn find_setup_token(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut best: Option<String> = None;
    let mut off = 0usize;
    while let Some(rel) = text[off..].find(OAUTH_TOKEN_PREFIX) {
        let start = off + rel;
        let mut j = start + OAUTH_TOKEN_PREFIX.len();
        while j < bytes.len() {
            let b = bytes[j];
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
                j += 1;
            } else {
                break;
            }
        }
        let cand = &text[start..j];
        if cand.len() >= SETUP_TOKEN_MIN_LEN
            && best.as_ref().map_or(true, |b| cand.len() > b.len())
        {
            best = Some(cand.to_string());
        }
        off = start + OAUTH_TOKEN_PREFIX.len();
    }
    best
}

/// Masque tout jeton `sk-ant-…` d'une ligne destinée à l'affichage
/// (events `output`, tail, `last_line` du snapshot) — défense en
/// profondeur : le flux SetupToken capture le token mais ne doit
/// JAMAIS le laisser fuir dans une sortie client.
fn redact_secrets(s: &str) -> String {
    if !s.contains(OAUTH_TOKEN_PREFIX) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(OAUTH_TOKEN_PREFIX) {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        if end >= OAUTH_TOKEN_PREFIX.len() + 10 {
            out.push_str("•••");
        } else {
            out.push_str(&after[..end]);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Extrait la première URL http(s) d'une ligne de sortie.
fn extract_url(line: &str) -> Option<String> {
    // Recherche insensible à la casse SAINEMENT : eq_ignore_ascii_case
    // sur des positions byte — `to_lowercase()` peut changer la
    // longueur en octets (ex. « İ ») et désaligner la slice.
    let idx = line.char_indices().find_map(|(i, _)| {
        let s = &line[i..];
        [(8usize, "https://"), (7, "http://")]
            .iter()
            .find(|(n, pat)| {
                s.len() >= *n && s.is_char_boundary(*n) && s[..*n].eq_ignore_ascii_case(pat)
            })
            .map(|_| i)
    })?;
    let rest = &line[idx..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | ','))
        .unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches(['.', ';', ':']);
    (url.len() > 12 && url.len() < 2048).then(|| url.to_string())
}

fn bound(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    // « … » fait 3 octets — on réserve leur place et on recule sur une
    // frontière UTF-8 (jamais de slice au milieu d'un char).
    let mut end = n.saturating_sub(3);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests;
