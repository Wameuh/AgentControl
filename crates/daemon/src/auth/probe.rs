//! Sonde de statut et drivers d'auth des CLI agents (claude, codex)
//! — moitié « probe » du module `auth` : qui est connectable, comment
//! le vérifier (`auth status`), et la détection du wipe de credentials
//! OAuth (`.credentials.json` vidé par une race de refresh, #480).
//!
//! Le flux de login lui-même (`AuthFlow`, PTY, capture setup-token)
//! vit dans le module parent `auth`.

use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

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
    let text = std::fs::File::open(&path).ok().and_then(|f| {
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
    let Some(obj) = o.as_object() else {
        return false;
    };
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
pub(crate) fn refresh_token_expiry(v: &Value) -> Option<i64> {
    fn walk(v: &Value, depth: u8, best: &mut Option<i64>) {
        if depth > 3 {
            return;
        }
        match v {
            Value::Object(m) => {
                for (k, val) in m {
                    let kl = k.to_ascii_lowercase();
                    let expiry_key =
                        (kl.contains("refresh") && kl.contains("expir")) || kl == "loginexpiresat";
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
