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
//! pipés (jamais de PTY — `claude auth login` et `codex login
//! --with-api-key` fonctionnent hors-TTY). Les lignes de sortie sont
//! assainies (ANSI retiré, bornées) puis poussées au client en events
//! `auth_event` ; l'URL OAuth est extraite par regex pour être
//! cliquable côté client — le navigateur se fait sur la machine de
//! l'utilisateur, seul le code transite vers le démon.
//!
//! Sécurité : la saisie utilisateur (code, clé API) n'est JAMAIS
//! journalisée — ni tracing, ni journal session, ni état persisté ;
//! elle part directement sur le stdin du process. Les credentials
//! restent sur l'hôte du démon, exactement comme un login manuel.
//! La sortie du process n'est pas non plus écrite dans daemon.log —
//! elle n'existe que dans les pushes de la connexion demandeuse.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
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
}

impl LoginMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PasteCode => "paste_code",
            Self::ApiKeyStdin => "api_key",
        }
    }
    /// Libellé de la saisie attendue dans les events `prompt`.
    pub fn prompt_kind(self) -> &'static str {
        match self {
            Self::PasteCode => "code",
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
};

const CODEX_DRIVER: AuthDriver = AuthDriver {
    tool: "codex",
    status_argv: &["codex", "login", "status"],
    login_argv: &["codex", "login", "--with-api-key"],
    mode: LoginMode::ApiKeyStdin,
    manual: "dans le terminal intégré : `codex login` (ou `codex login --with-api-key`)",
    status_parse: StatusParse::LoggedInText,
};

/// Résultat d'une sonde de statut.
#[derive(Debug, Clone, PartialEq)]
pub enum AuthStatus {
    /// Le CLI rapporte une session authentifiée.
    LoggedIn,
    /// Le CLI rapporte explicitement l'absence de session.
    LoggedOut,
    /// Sonde muette : CLI absent, timeout ou sortie imprévisible.
    Unknown(String),
}

impl AuthStatus {
    pub fn logged_in(&self) -> Option<bool> {
        match self {
            Self::LoggedIn => Some(true),
            Self::LoggedOut => Some(false),
            Self::Unknown(_) => None,
        }
    }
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
                c.first().map(|a0| names.contains(&base(a0).as_str())).unwrap_or(false)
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
    let mut cmd = std::process::Command::new(driver.status_argv[0]);
    cmd.args(&driver.status_argv[1..])
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return AuthStatus::Unknown(format!("spawn: {e}")),
    };
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return AuthStatus::Unknown("status probe timeout".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return AuthStatus::Unknown(format!("wait: {e}")),
        }
    };
    let mut out = String::new();
    if let Some(mut p) = child.stdout.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = p.read_to_end(&mut buf);
        out.push_str(&String::from_utf8_lossy(&buf));
    }
    if let Some(mut p) = child.stderr.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = p.read_to_end(&mut buf);
        out.push('\n');
        out.push_str(&String::from_utf8_lossy(&buf));
    }
    if !status.success() && out.trim().is_empty() {
        return AuthStatus::Unknown(format!("exit {}", status.code().unwrap_or(-1)));
    }
    parse_status(driver.status_parse, &out)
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
        matches!(self, Self::Done { .. } | Self::Failed { .. } | Self::Cancelled)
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

struct FlowInner {
    state: FlowState,
    /// Horodatage de la transition terminale (GC des flows done).
    ended_at: Option<Instant>,
    /// Dernière URL OAuth extraite ( conservée pour auth_get).
    url: Option<String>,
    /// Queue bornée des dernières lignes de sortie (diagnostic).
    tail: std::collections::VecDeque<String>,
}

/// Flux de login piloté — vit dans la map du démon, cycle de vie
/// borné par TTL/idle ; `Drop` tue le process.
pub struct AuthFlow {
    pub id: String,
    pub agent: String,
    driver: AuthDriver,
    inner: Mutex<FlowInner>,
    /// tokio::Mutex : feed/cancel sont async (write stdin, kill).
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<Child>,
    sink: AuthSink,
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
    pub fn start(
        id: String,
        agent: String,
        driver: AuthDriver,
        env: HashMap<String, String>,
        sink: AuthSink,
        status_probe: Arc<dyn Fn() -> AuthStatus + Send + Sync>,
    ) -> Result<Arc<Self>> {
        let argv = driver.login_argv;
        let mut cmd = Command::new(argv[0]);
        cmd.args(&argv[1..])
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Le login ne doit JAMAIS attendre une saisie terminal
            // (pas de TTY → les CLI basculent sur stdin/stdout).
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .kill_on_drop(true);
        // tokio Command::spawn est synchrone (fork/exec) — pas de
        // timeout possible ; un exec qui pend reste un child tué par
        // kill_on_drop au drop du flux.
        let mut spawned = cmd.spawn().context("login spawn")?;
        let stdin = spawned.stdin.take().context("login stdin")?;
        let stdout = spawned.stdout.take().context("login stdout")?;
        let stderr = spawned.stderr.take().context("login stderr")?;
        let child = spawned;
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
            }),
            stdin: AsyncMutex::new(Some(stdin)),
            child: AsyncMutex::new(child),
            sink: sink.clone(),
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
        // Lecteurs stdout+stderr → une file de lignes partagée.
        // ChildStdout/ChildStderr sont des types distincts — le pump
        // est générique sur AsyncRead.
        let (tx, rx) = mpsc::channel::<String>(256);
        tokio::spawn(read_lines(stdout, tx.clone()));
        tokio::spawn(read_lines(stderr, tx.clone()));
        drop(tx);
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

    /// Émet un event `auth_event` vers la connexion demandeuse.
    fn emit(&self, kind: &'static str, fields: Value) {
        self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (self.sink)(AuthEvent { kind, fields });
    }

    /// État courant pour `auth_get` / les réponses RPC.
    pub fn snapshot(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        let mut v = json!({
            "auth": self.id,
            "agent": self.agent,
            "state": inner.state.as_str(),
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
    /// n'est jamais loguée ni conservée — écriture directe stdin.
    pub async fn feed(&self, input: &str) -> Result<()> {
        let mut g = self.stdin.lock().await;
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
        Ok(())
    }

    /// Annule le flux : tue le process, état `cancelled`.
    pub async fn cancel(&self) {
        {
            let mut c = self.child.lock().await;
            let _ = c.start_kill();
        }
        self.stdin.lock().await.take();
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
    async fn probe_async(
        probe: &Arc<dyn Fn() -> AuthStatus + Send + Sync>,
    ) -> AuthStatus {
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
        let _ = self.child.lock().await.start_kill();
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
            let clean = bound(raw, OUT_LINE_MAX).to_string();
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
                    self.emit(
                        "prompt",
                        json!({"prompt": self.driver.mode.prompt_kind()}),
                    );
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
                if low.contains("login successful")
                    || low.contains("successfully logged in")
                    || low.contains("authentication successful")
                {
                    self.verify_done(&status_probe).await;
                    return;
                }
            }
        }
        // Sortie fermée : stdout+stderr épuisés — le process est mort
        // ou sur le point de l'être. Attendre son statut puis valider.
        let status = {
            let mut c = self.child.lock().await;
            match c.wait().await {
                Ok(s) => s,
                Err(e) => {
                    self.finish_failed(format!("login wait: {e}")).await;
                    return;
                }
            }
        };
        let _ = status;
        if self.inner.lock().unwrap().state.is_terminal() {
            return;
        }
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
            Some(false) => self
                .finish_failed("login reported success but status check failed".into())
                .await,
            None => self
                .finish_failed("login reported success but status check inconclusive".into())
                .await,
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

/// Extrait la première URL http(s) d'une ligne de sortie.
fn extract_url(line: &str) -> Option<String> {
    let l = line.to_lowercase();
    let idx = l.find("https://").or_else(|| l.find("http://"))?;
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
mod tests {
    use super::*;

    #[test]
    fn parse_claude_json() {
        assert_eq!(
            parse_status(
                StatusParse::ClaudeJson,
                r#"{"loggedIn":true,"authMethod":"claude.ai","loginExpiresAt":"2026-01-01"}"#
            ),
            AuthStatus::LoggedIn
        );
        assert_eq!(
            parse_status(StatusParse::ClaudeJson, r#"{"loggedIn":false}"#),
            AuthStatus::LoggedOut
        );
        // Bruit avant l'objet JSON.
        assert_eq!(
            parse_status(
                StatusParse::ClaudeJson,
                "warn: something\n{\"loggedIn\":true}\n"
            ),
            AuthStatus::LoggedIn
        );
        assert!(matches!(
            parse_status(StatusParse::ClaudeJson, "not json"),
            AuthStatus::Unknown(_)
        ));
    }

    #[test]
    fn parse_codex_text() {
        assert_eq!(
            parse_status(StatusParse::LoggedInText, "Logged in using ChatGPT"),
            AuthStatus::LoggedIn
        );
        assert_eq!(
            parse_status(StatusParse::LoggedInText, "Not logged in"),
            AuthStatus::LoggedOut
        );
        assert!(matches!(
            parse_status(StatusParse::LoggedInText, "???"),
            AuthStatus::Unknown(_)
        ));
    }

    #[test]
    fn driver_matching() {
        let d = driver_for("claude", &[vec!["acp-claude".into()]]);
        assert!(d.is_some());
        assert_eq!(d.unwrap().tool, "claude");
        // Custom profile pointant le CLI claude → même driver.
        let d2 = driver_for("mon-agent", &[vec!["claude".into(), "-p".into()]]);
        assert_eq!(d2.unwrap().tool, "claude");
        // Adaptateur ACP du registre → même driver (argv[0] alias).
        let d3 = driver_for("mon-agent", &[vec!["acp-claude".into()]]);
        assert_eq!(d3.unwrap().tool, "claude");
        let d4 = driver_for("mon-agent", &[vec!["codex-acp".into()]]);
        assert_eq!(d4.unwrap().tool, "codex");
        assert!(driver_for("devin", &[vec!["devin".into(), "acp".into()]]).is_none());
        assert!(driver_for("gemini", &[vec!["gemini".into()]]).is_none());
    }

    #[test]
    fn url_and_line_sanitize() {
        assert_eq!(
            extract_url("If the browser didn't open, visit: https://claude.ai/oauth/authorize?x=1"),
            Some("https://claude.ai/oauth/authorize?x=1".into())
        );
        assert_eq!(extract_url("no url here"), None);
        assert_eq!(sanitize_line("\u{1b}[32mok\u{1b}[0m"), "ok");
        let long = "x".repeat(1000);
        assert!(sanitize_line(&long).len() <= OUT_LINE_MAX + 1);
    }

    /// Driver claude testé sur un process fake scripté : le script
    /// émet l'URL puis le prompt, lit le code sur stdin, imprime le
    /// succès et sort — la sonde (injectée) confirme logged_in.
    #[tokio::test]
    async fn flow_claude_fake_process() {
        let dir = std::env::temp_dir().join(format!("ac-auth-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-login.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             echo 'Opening browser to sign in…'\n\
             echo 'If the browser didn'\"'\"'t open, visit: https://claude.ai/oauth/authorize?state=abc123'\n\
             printf 'Paste code here if prompted > '\n\
             read code\n\
             echo \"got:$code\" >&2\n\
             echo 'Login successful'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // argv 'static requis par la signature du driver — fuite
        // assumée en test.
        let argv: &'static [&'static str] = Box::leak(
            vec![Box::leak(
                script.to_string_lossy().into_owned().into_boxed_str(),
            ) as &'static str]
            .into_boxed_slice(),
        );
        let driver = AuthDriver {
            tool: "fake",
            status_argv: &["true"],
            login_argv: argv,
            mode: LoginMode::PasteCode,
            manual: "manual",
            status_parse: StatusParse::ClaudeJson,
        };
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let ev = Arc::clone(&events);
        let sink: AuthSink = Arc::new(move |e| {
            ev.lock().unwrap().push((e.kind.to_string(), e.fields.clone()));
        });
        let flow = AuthFlow::start(
            "a-test".into(),
            "claude".into(),
            driver,
            HashMap::new(),
            sink,
            Arc::new(|| AuthStatus::LoggedIn),
        )
        .unwrap();
        // Attend l'URL puis le prompt.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = flow.snapshot();
            if st["state"] == "awaiting_input" {
                break;
            }
            assert!(Instant::now() < deadline, "no prompt: {st}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = flow.snapshot();
        assert!(snap["url"].as_str().unwrap().contains("claude.ai/oauth"));
        // Soumet le code — jamais logué.
        flow.feed("test-code-123").await.unwrap();
        // Attend la fin.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = flow.snapshot()["state"].as_str().unwrap().to_string();
            if st == "done" || st == "failed" {
                break;
            }
            assert!(Instant::now() < deadline, "flow stuck: {st}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(flow.snapshot()["state"], "done");
        let evs = events.lock().unwrap();
        assert!(evs.iter().any(|(k, _)| k == "url"));
        assert!(evs.iter().any(|(k, _)| k == "prompt"));
        assert!(evs.iter().any(|(k, v)| k == "state" && v["state"] == "done"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Écrit un script exécutable temporaire et fuit son argv en
    /// 'static (signature du driver) — pattern du test claude.
    fn fake_driver(body: String, mode: LoginMode) -> (AuthDriver, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ac-auth-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-login.sh");
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path: &'static str = Box::leak(
            script.to_string_lossy().into_owned().into_boxed_str(),
        );
        let argv: &'static [&'static str] = Box::leak(vec![path].into_boxed_slice());
        (
            AuthDriver {
                tool: "fake",
                status_argv: &["true"],
                login_argv: argv,
                mode,
                manual: "manual",
                status_parse: StatusParse::ClaudeJson,
            },
            dir,
        )
    }

    fn test_sink() -> (AuthSink, Arc<Mutex<Vec<(String, Value)>>>) {
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let ev = Arc::clone(&events);
        let sink: AuthSink = Arc::new(move |e| {
            ev.lock().unwrap().push((e.kind.to_string(), e.fields.clone()));
        });
        (sink, events)
    }

    async fn wait_state(flow: &AuthFlow, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = flow.snapshot()["state"].as_str().unwrap_or("").to_string();
            if st == want {
                return;
            }
            assert!(
                Instant::now() < deadline && !TERMINAL_STATES.contains(&st.as_str()),
                "flow stuck at {st}, wanted {want}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    const TERMINAL_STATES: &[&str] = &["done", "failed", "cancelled"];

    /// Codex `login --with-api-key` lit stdin jusqu'à EOF : le fake
    /// `cat` ne rend la main qu'à la fermeture — si feed() ne ferme
    /// pas stdin le flux resterait bloqué (test en échec au deadline).
    #[tokio::test]
    async fn flow_codex_api_key_eof() {
        let (driver, dir) = fake_driver(
            "#!/bin/sh\n\
             key=$(cat)\n\
             echo \"key-len:${#key}\" >&2\n\
             echo 'Login successful'\n"
                .into(),
            LoginMode::ApiKeyStdin,
        );
        let (sink, _events) = test_sink();
        let flow = AuthFlow::start(
            "a-test".into(),
            "codex".into(),
            driver,
            HashMap::new(),
            sink,
            Arc::new(|| AuthStatus::LoggedIn),
        )
        .unwrap();
        // Le prompt api_key est émis dès le démarrage du flux.
        wait_state(&flow, "awaiting_input").await;
        flow.feed("sk-test-key").await.unwrap();
        wait_state(&flow, "done").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Une URL OAuth dont la ligne dépasse OUT_LINE_MAX doit arriver
    /// INTACTE dans l'event `url` et le snapshot — la troncature
    /// n'est que cosmétique (ligne `output`).
    #[tokio::test]
    async fn flow_long_url_not_truncated() {
        let long_url = format!(
            "https://claude.ai/oauth/authorize?state={}x=1",
            "a".repeat(500)
        );
        assert!(long_url.len() > OUT_LINE_MAX);
        let (driver, dir) = fake_driver(
            format!(
                "#!/bin/sh\n\
                 echo 'visit: {long_url}'\n\
                 printf 'Paste code here if prompted > '\n\
                 read code\n\
                 echo 'Login successful'\n"
            ),
            LoginMode::PasteCode,
        );
        let (sink, events) = test_sink();
        let flow = AuthFlow::start(
            "a-test".into(),
            "claude".into(),
            driver,
            HashMap::new(),
            sink,
            Arc::new(|| AuthStatus::LoggedIn),
        )
        .unwrap();
        wait_state(&flow, "awaiting_input").await;
        let snap_url = flow.snapshot()["url"].as_str().unwrap().to_string();
        assert_eq!(snap_url, long_url);
        flow.feed("code").await.unwrap();
        wait_state(&flow, "done").await;
        let evs = events.lock().unwrap();
        let url_ev = evs
            .iter()
            .find(|(k, _)| k == "url")
            .map(|(_, v)| v["url"].as_str().unwrap().to_string());
        assert_eq!(url_ev.as_deref(), Some(long_url.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Écrit un script status executable et retourne un driver dont
    /// status_argv le pointe (login inutilisé — sonde seule).
    fn status_driver(body: String) -> (AuthDriver, std::path::PathBuf) {
        let (mut d, dir) = fake_driver("#!/bin/sh\nexit 0\n".into(), LoginMode::PasteCode);
        let script = dir.join("fake-status.sh");
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let p: &'static str = Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let sa: &'static [&'static str] = Box::leak(vec![p].into_boxed_slice());
        d.status_argv = sa;
        d.status_parse = StatusParse::ClaudeJson;
        (d, dir)
    }

    /// L'env du profil détermine QUEL compte la sonde lit : deux
    /// profils (deux `*_CONFIG_DIR`/`*_HOME` distincts) ne doivent pas
    /// partager le verdict — sinon le badge et la validation
    /// confondraient les comptes.
    #[test]
    fn probe_status_uses_profile_env() {
        let (driver, dir) = status_driver(
            "#!/bin/sh\n\
             if [ \"$FAKE_CFG\" = \"/profiles/b\" ]; then\n\
             \x20 echo '{\"loggedIn\":true}'\n\
             else\n\
             \x20 echo '{\"loggedIn\":false}'\n\
             fi\n"
                .into(),
        );
        let mut env_b = HashMap::new();
        env_b.insert("FAKE_CFG".to_string(), "/profiles/b".to_string());
        assert_eq!(
            probe_status(&driver, &env_b),
            AuthStatus::LoggedIn,
            "profil B (env dédié) doit être vu connecté"
        );
        assert_eq!(
            probe_status(&driver, &HashMap::new()),
            AuthStatus::LoggedOut,
            "sans env du profil, le compte par défaut est déconnecté"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Le process de login reçoit lui aussi l'env du profil : un
    /// `CLAUDE_CONFIG_DIR` dédié doit voir ses credentials écrits dans
    /// le bon répertoire — le fake affiche la variable reçue.
    #[tokio::test]
    async fn flow_login_receives_profile_env() {
        let (driver, dir) = fake_driver(
            "#!/bin/sh\n\
             echo \"cfg:$FAKE_CFG\"\n\
             echo 'Login successful'\n"
                .into(),
            LoginMode::PasteCode,
        );
        let (sink, events) = test_sink();
        let mut env = HashMap::new();
        env.insert("FAKE_CFG".to_string(), "/profiles/b".to_string());
        let flow = AuthFlow::start(
            "a-test".into(),
            "claude".into(),
            driver,
            env,
            sink,
            Arc::new(|| AuthStatus::LoggedIn),
        )
        .unwrap();
        wait_state(&flow, "done").await;
        let evs = events.lock().unwrap();
        assert!(
            evs.iter().any(|(k, v)| {
                k == "output" && v["text"].as_str().unwrap_or("").contains("cfg:/profiles/b")
            }),
            "le login n'a pas reçu l'env du profil : {evs:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
