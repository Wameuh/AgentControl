//! Backend Claude CLI : spawn `claude -p --input-format stream-json
//! --output-format stream-json`, traduit le protocole SDK (messages
//! `system`/`assistant`/`user`/`stream_event`/`result` + canal de
//! contrôle `control_request`/`control_response`) vers les updates ACP.

use crate::tools;
use acp_core::{Conn, RpcError};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};

/// Modèle annoncé par le contrôle `initialize` (alias + display).
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub value: String,
    pub name: String,
    pub description: String,
    /// Id résolu (ex. claude-haiku-5-5) — pour mapper system/init.
    pub resolved: String,
    /// Le modèle accepte un niveau d'effort (`/effort`, flag
    /// `effortLevel`) — `supportedEffortLevels` de l'initialize.
    pub supports_effort: bool,
    /// Niveaux réellement supportés par ce modèle (low…max) — jamais
    /// de liste codée en dur : elle est par-modèle.
    pub effort_levels: Vec<String>,
}

/// État connu de la session Claude (mis à jour par system/init,
/// set_mode, set_model…).
#[derive(Debug)]
pub struct Info {
    pub native_id: String,
    pub mode: String,
    pub model: String,
    pub models: Vec<ModelInfo>,
    pub commands: Vec<Value>,
    /// Niveau d'effort courant (résolu par `get_settings` →
    /// `applied.effort`, puis suivi des apply_flag_settings).
    pub effort: String,
    pub usage_size: u64,
    /// Dernière occupation contexte émise (snapshot par appel API ou
    /// post-compaction) — JAMAIS dérivée de result.usage, qui est un
    /// agrégat du tour et multi-compterait le préfixe partagé (#410).
    pub context_used: u64,
    pub cost_total: f64,
    pub dead: bool,
}

/// Réglages temporels du fallback de completion et du watchdog —
/// surchargeables par env (tests, tuning prod).
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// Grâce laissée au `result` normal après un stop_reason terminal
    /// avant de synthétiser la completion (fallback).
    pub result_grace: Duration,
    /// Âge max d'un crédit de late-result : un `result` arrivant après
    /// le fallback solde le tour DÉJÀ résolu, pas le prompt suivant.
    /// Un crédit dont le result n'arrive jamais expire pour ne pas
    /// absorber les results des tours suivants.
    pub late_result_ttl: Duration,
    /// Silence stdout de claude avec prompt en vol → notice diagnostic
    /// (cas sans end_turn NI result — ex. anthropics/claude-code#39700).
    pub silence_warn: Duration,
    /// Délai après session/cancel sans `result` → kill du process
    /// wedged (l'interrupt a été ignoré ; la session reste reprenable
    /// via --resume).
    pub cancel_grace: Duration,
    /// Période du watchdog.
    pub watchdog_tick: Duration,
    /// Borne du report du fallback pendant un Stop hook en vol : un
    /// Stop hook s'exécute APRÈS le end_turn et AVANT le result — le
    /// tour n'est pas fini tant qu'il n'a pas répondu. Au-delà de
    /// cette grâce (hook lui-même wedged) on laisse le fallback
    /// tirer plutôt que de recréer un hang éternel.
    pub stop_hook_grace: Duration,
}

impl Timings {
    fn from_env() -> Self {
        fn ms(name: &str, default: u64) -> Duration {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_millis)
                .unwrap_or_else(|| Duration::from_millis(default))
        }
        Self {
            result_grace: ms("ACPD_RESULT_GRACE_MS", 3_000),
            late_result_ttl: ms("ACPD_LATE_RESULT_TTL_MS", 60_000),
            silence_warn: ms("ACPD_SILENCE_WARN_MS", 120_000),
            cancel_grace: ms("ACPD_CANCEL_GRACE_MS", 30_000),
            watchdog_tick: ms("ACPD_WATCHDOG_TICK_MS", 10_000),
            stop_hook_grace: ms("ACPD_STOP_HOOK_GRACE_MS", 120_000),
        }
    }
}

/// Fin de tour détectée côté messages assistant (stop_reason
/// terminal) en attente du `result` qui devrait suivre.
struct PendingEnd {
    /// stopReason ACP synthétisé (end_turn|max_tokens|refusal).
    stop: &'static str,
    /// Instant d'armement — l'échéance de fallback est
    /// armed_at + result_grace.
    armed_at: Instant,
    /// `prompt_seq` au moment de l'armement — une frame main-chain
    /// postérieure dans la MÊME époque (aucun prompt plus récent
    /// poussé) prouve que le tour continue (Stop hook
    /// decision=block / additionalContext) et désarme cette fin.
    seq: u64,
}

/// File des prompts `session/prompt` en attente de leur `result`
/// (FIFO — claude traite les user messages dans l'ordre d'arrivée) +
/// état de corrélation fin de tour / fallback. Un seul mutex pour
/// waiters + pending_ends + crédits : le fallback et `handle_result`
/// ne peuvent pas s'entrelacer.
///
/// Limite assumée : dans le scénario dégradé « result manquant puis
/// tour suivant » (le bug upstream que ce fallback répare), l'ordre
/// d'arrivée des `result` ne permet pas de distinguer à quel prompt
/// ils appartiennent — le FIFO peut donc attribuer le result du tour
/// N au prompt N-1 déjà résolu par fallback (absorbé par le crédit)
/// et les stopReason peuvent se croiser. Mieux vaut une attribution
/// approximative qu'un hang ; les notices fallback gardent la trace.
#[derive(Default)]
pub struct PromptQueue {
    waiters: VecDeque<oneshot::Sender<Result<Value, RpcError>>>,
    /// stop_reasons terminaux vus sur la chaîne principale, en
    /// attente du `result` qui devrait suivre chacun — FIFO comme les
    /// tours. Plusieurs entrées sont possibles précisément dans le
    /// scénario du bug (result manquant puis tour suivant).
    pending_ends: VecDeque<PendingEnd>,
    /// Crédits de late-result : un `result` arrivant APRÈS un fallback
    /// solde le tour déjà résolu — il ne doit pas être attribué au
    /// prompt suivant. Horodaté (TTL) : si le result n'arrive jamais,
    /// le crédit expire au lieu d'absorber les résultats suivants.
    late_results: VecDeque<Instant>,
    /// Dernière notice « claude silent » émise (anti-spam watchdog).
    silence_notice_at: Option<Instant>,
    /// Nombre de prompts résolus (result, fallback, kill) — mark de
    /// corrélation pour le watchdog de cancel : un cancel n'est soldé
    /// que quand le tour interrompu a produit sa résolution, pas quand
    /// la file entière est vide (un prompt suivant ne doit pas payer
    /// la deadline d'un interrupt déjà abouti).
    resolved: u64,
    /// Nombre de prompts poussés — watermark d'époque pour distinguer
    /// la continuation d'un même tour (Stop hook block) de l'activité
    /// d'un prompt plus récent (queued/steer).
    prompt_seq: u64,
    /// Stop hooks en vol (`--include-hook-events`, hook_event=Stop) :
    /// ils tournent après le end_turn et avant le result — le tour
    /// n'est pas fini tant qu'ils n'ont pas répondu. `since` = début
    /// du plus ancien hook en vol (borne stop_hook_grace).
    stop_hooks: u32,
    stop_hook_since: Option<Instant>,
}

/// État partagé session : accessible aux handlers ACP et à l'acteur
/// qui lit stdout du process Claude.
pub struct Shared {
    pub acp_id: String,
    pub conn: Arc<Conn>,
    /// Écrit une ligne NDJSON vers stdin de claude (via la tâche writer).
    pub write_tx: mpsc::UnboundedSender<String>,
    /// control_request en vol → oneshot de la réponse `control_response`.
    pub ctrl_pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, RpcError>>>>,
    pub ctrl_next: AtomicU64,
    /// Prompts `session/prompt` en attente de leur `result` + état du
    /// fallback end_turn (cf. PromptQueue).
    pub prompts: Mutex<PromptQueue>,
    /// Permission requests ACP en vol : cancel → deny interrupt.
    pub perm_cancel: Mutex<Vec<(String, oneshot::Sender<()>)>>,
    pub perm_next: AtomicU64,
    pub info: Mutex<Info>,
    /// Process claude — tué via `kill()` sur erreur post-spawn ou
    /// mort détectée ; `wait()` y est fait pour ne pas laisser de
    /// zombie. `kill_on_drop` en garde-fou.
    pub child: tokio::sync::Mutex<Child>,
    /// Dernière ligne stdout lue — base du diagnostic « claude
    /// silent » du watchdog (activité du process, PAS des pipes :
    /// un waiter ac-wait fd-leaké #425/#503 ne peut ni fabriquer ni
    /// masquer ce signal).
    pub last_activity: Mutex<Instant>,
    /// session/cancel en attente de la résolution du tour interrompu
    /// — (deadline, mark `resolved` au moment du cancel). Le watchdog
    /// tue le process si la résolution n'arrive pas sous cancel_grace.
    pub cancel_at: Mutex<Option<(Instant, u64)>>,
    pub timings: Timings,
}

impl Shared {
    pub(crate) fn send_line(&self, v: Value) {
        let _ = self.write_tx.send(v.to_string());
    }

    /// control_request vers claude, attend la control_response.
    pub async fn ctrl_call(&self, request: Value) -> Result<Value, RpcError> {
        // Id string `req_N` (le schéma claude attend des ids string —
        // numériques tolérés mais pas le format canonique).
        let n = self.ctrl_next.fetch_add(1, Ordering::SeqCst);
        let rid = format!("req_{n}");
        let (tx, rx) = oneshot::channel();
        self.ctrl_pending.lock().unwrap().insert(rid.clone(), tx);
        self.send_line(json!({
            "type": "control_request",
            "request_id": rid,
            "request": request,
        }));
        match timeout(Duration::from_secs(180), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(RpcError::internal("claude control channel closed")),
            Err(_) => {
                self.ctrl_pending.lock().unwrap().remove(&rid);
                Err(RpcError::internal("claude control request timeout"))
            }
        }
    }

    /// control_request vers claude SANS attendre (interrupt…).
    pub fn ctrl_cast(&self, request: Value) {
        let n = self.ctrl_next.fetch_add(1, Ordering::SeqCst);
        self.send_line(json!({
            "type": "control_request",
            "request_id": format!("req_{n}"),
            "request": request,
        }));
    }

    /// Message user vers claude (prompt ou steer mid-turn — claude
    /// les met en file et émet un `result` par message, dans l'ordre).
    pub fn send_user(&self, content: Vec<Value>) {
        self.send_line(json!({
            "type": "user",
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "session_id": self.info.lock().unwrap().native_id,
        }));
    }

    /// Enregistre un prompt en attente de son `result`.
    pub fn push_prompt(&self) -> oneshot::Receiver<Result<Value, RpcError>> {
        let (tx, rx) = oneshot::channel();
        let mut q = self.prompts.lock().unwrap();
        q.prompt_seq += 1;
        q.waiters.push_back(tx);
        rx
    }

    /// `session/cancel` : interrupt claude + débloque les permissions
    /// en vol (deny interrupt) pour que le tour avorte proprement.
    /// Le watchdog tue le process si le tour interrompu n'est pas
    /// résolu sous `cancel_grace` — un interrupt ignoré = process
    /// wedged. Armé uniquement s'il y a un tour en vol : sans waiter,
    /// il n'y a rien à interrompre et aucune deadline à courir.
    pub fn cancel(&self) {
        self.ctrl_cast(json!({"subtype": "interrupt"}));
        let mark = {
            let q = self.prompts.lock().unwrap();
            (!q.waiters.is_empty()).then_some(q.resolved)
        };
        *self.cancel_at.lock().unwrap() =
            mark.map(|m| (Instant::now() + self.timings.cancel_grace, m));
        let senders: Vec<oneshot::Sender<()>> = {
            let mut v = self.perm_cancel.lock().unwrap();
            v.drain(..).map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(());
        }
    }

    pub fn is_dead(&self) -> bool {
        self.info.lock().unwrap().dead
    }

    /// Tue le process claude et échoue tout ce qui était en vol —
    /// appelé sur erreur post-spawn (ctrl initialize…) ou à la mort
    /// du process. Idempotent.
    pub async fn kill(&self) {
        {
            let mut i = self.info.lock().unwrap();
            i.dead = true;
        }
        let err = || RpcError::internal("claude process killed");
        let prompts: Vec<_> = {
            let mut q = self.prompts.lock().unwrap();
            let v: Vec<_> = q.waiters.drain(..).collect();
            q.resolved += v.len() as u64;
            v
        };
        for tx in prompts {
            let _ = tx.send(Err(err()));
        }
        let ctrls: Vec<_> = self
            .ctrl_pending
            .lock()
            .unwrap()
            .drain()
            .map(|(_, t)| t)
            .collect();
        for tx in ctrls {
            let _ = tx.send(Err(err()));
        }
        self.cancel();
        let mut c = self.child.lock().await;
        let _ = c.start_kill();
        let _ = c.wait().await;
    }

    /// session/update typé.
    pub fn update(&self, update: Value) {
        self.conn.session_update(&self.acp_id, update);
    }

    /// Met à jour mode + annonce current_mode_update.
    pub fn set_mode_announced(&self, mode: &str) {
        {
            let mut i = self.info.lock().unwrap();
            i.mode = mode.to_string();
        }
        self.update(json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": mode,
        }));
        // configOptions["mode"].currentValue doit suivre sinon meta
        // garde une valeur périmée jusqu'à la prochaine annonce.
        self.emit_config_options();
    }

    /// Met à jour modèle + annonce config_option_update.
    pub fn set_model_announced(&self, model: &str) {
        {
            let mut i = self.info.lock().unwrap();
            i.model = model.to_string();
        }
        self.emit_config_options();
    }

    /// Niveaux d'effort du modèle courant — vide si le modèle ne les
    /// annonce pas (supportsEffort faux ou absent de la liste).
    pub fn current_effort_levels(&self) -> Vec<String> {
        let i = self.info.lock().unwrap();
        i.models
            .iter()
            .find(|m| m.value == i.model)
            .filter(|m| m.supports_effort)
            .map(|m| m.effort_levels.clone())
            .unwrap_or_default()
    }

    /// Le modèle courant annonce-t-il un contrôle d'effort ?
    pub fn effort_supported(&self) -> bool {
        !self.current_effort_levels().is_empty()
    }

    /// Relit le niveau d'effort résolu via `get_settings`
    /// (`applied.effort`, `effective.effortLevel` en repli) — met à
    /// jour l'info SANS émettre (le caller décide de l'annonce : avant
    /// session/new la config_options partira dans la réponse).
    /// Best-effort : un échec laisse la valeur courante inchangée.
    /// Retourne vrai si la valeur a changé.
    pub async fn poll_effort(&self) -> bool {
        if !self.effort_supported() {
            return false;
        }
        let Ok(resp) = self.ctrl_call(json!({"subtype": "get_settings"})).await else {
            return false;
        };
        let effort = resp
            .pointer("/applied/effort")
            .and_then(Value::as_str)
            .or_else(|| {
                resp.pointer("/effective/effortLevel")
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .to_string();
        let mut i = self.info.lock().unwrap();
        if i.effort == effort {
            return false;
        }
        i.effort = effort;
        true
    }

    /// poll_effort + ré-émission des configOptions si la valeur a
    /// changé — à appeler après un set_model (le défaut d'effort est
    /// par-modèle).
    pub async fn refresh_effort(&self) {
        if self.poll_effort().await {
            self.emit_config_options();
        }
    }

    /// Effort appliqué via apply_flag_settings + annonce.
    pub fn set_effort_announced(&self, effort: &str) {
        {
            let mut i = self.info.lock().unwrap();
            i.effort = effort.to_string();
        }
        self.emit_config_options();
    }

    /// configOptions ACP (mode + model + effort éventuel) — listes
    /// canonical du backend.
    pub fn config_options(&self) -> Vec<Value> {
        let i = self.info.lock().unwrap();
        let mode_opts: Vec<Value> = [
            ("default", "Default"),
            ("acceptEdits", "Accept Edits"),
            ("plan", "Plan Mode"),
            ("dontAsk", "Don't Ask"),
            ("bypassPermissions", "Bypass Permissions"),
        ]
        .iter()
        .map(|(v, n)| json!({"value": v, "name": n}))
        .collect();
        let model_opts: Vec<Value> = i
            .models
            .iter()
            .map(|m| json!({"value": m.value, "name": m.name, "description": m.description}))
            .collect();
        let mut opts = vec![
            json!({
                "id": "mode", "name": "Mode", "category": "mode",
                "currentValue": i.mode, "options": mode_opts,
            }),
            json!({
                "id": "model", "name": "Model", "category": "model",
                "currentValue": i.model, "options": model_opts,
            }),
        ];
        // Effort de raisonnement : annoncé uniquement quand le modèle
        // courant le supporte, avec SES niveaux (par-modèle).
        let effort_levels: Vec<String> = i
            .models
            .iter()
            .find(|m| m.value == i.model)
            .filter(|m| m.supports_effort)
            .map(|m| m.effort_levels.clone())
            .unwrap_or_default();
        if !effort_levels.is_empty() {
            let effort_opts: Vec<Value> = effort_levels
                .iter()
                .map(|l| json!({"value": l, "name": effort_label(l)}))
                .collect();
            opts.push(json!({
                "id": "thought_level", "name": "Effort", "category": "thought_level",
                "currentValue": i.effort, "options": effort_opts,
            }));
        }
        opts
    }

    pub fn emit_config_options(&self) {
        let opts = self.config_options();
        self.update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": opts,
        }));
    }

    /// usage_update {used,size,cost} — carburant de la jauge contexte
    /// et du seuil d'auto-compact côté démon.
    pub fn emit_usage(&self, used: u64, size: u64, cost: f64) {
        if used == 0 && size == 0 {
            return;
        }
        // Canari : une jauge impossible (used > fenêtre) doit être
        // visible dans les logs au lieu de passer en silence (#410).
        let overflow = size > 0 && used > size;
        if overflow {
            tracing::warn!(used, size, "usage_update impossible: used > contextWindow");
        }
        self.update(json!({
            "sessionUpdate": "usage_update",
            "used": used,
            "size": size,
            "cost": {"amount": cost, "currency": "USD"},
            "contextOverflow": overflow,
        }));
    }

    /// available_commands_update — les slash-commands claude
    /// (compaction incluse : « /compact » arrive en prompt).
    pub fn emit_commands(&self) {
        let cmds = self.info.lock().unwrap().commands.clone();
        if cmds.is_empty() {
            return;
        }
        self.update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": cmds,
        }));
    }
}

/// Session ACP : handle vers l'état partagé (process + acteur).
pub struct Session {
    pub shared: Arc<Shared>,
}

// ---------------------------------------------------------------------------
// Spawn
// ---------------------------------------------------------------------------

/// `claude` doit être résolu sur le PATH du process adaptateur (le
/// démon le spawn avec son PATH effectif agents).
pub fn claude_bin() -> String {
    std::env::var("ACPD_CLAUDE_BIN").unwrap_or_else(|_| "claude".into())
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid ne prend pas d'argument et est toujours sûre.
    (unsafe { libc::geteuid() }) == 0
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

/// Convertit les mcpServers ACP vers le `--mcp-config` de claude.
fn mcp_config(mcp_servers: &Value) -> Option<String> {
    let arr = mcp_servers.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = serde_json::Map::new();
    for s in arr {
        let name = s.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let typ = s.get("type").and_then(Value::as_str).unwrap_or("");
        let mut entry = serde_json::Map::new();
        if typ == "http" || typ == "sse" || s.get("url").is_some() {
            if let Some(u) = s.get("url") {
                let t = if typ.is_empty() { "http" } else { typ };
                entry.insert("type".into(), json!(t));
                entry.insert("url".into(), u.clone());
                if let Some(h) = headers_obj(s.get("headers")) {
                    entry.insert("headers".into(), h);
                }
            }
        } else {
            let command = s.get("command").and_then(Value::as_str).unwrap_or("");
            if command.is_empty() {
                continue;
            }
            entry.insert("type".into(), json!("stdio"));
            entry.insert("command".into(), json!(command));
            if let Some(a) = s.get("args").and_then(Value::as_array) {
                entry.insert("args".into(), Value::Array(a.clone()));
            }
            if let Some(env) = env_obj(s.get("env")) {
                entry.insert("env".into(), env);
            }
        }
        out.insert(name.to_string(), Value::Object(entry));
    }
    if out.is_empty() {
        None
    } else {
        Some(json!({"mcpServers": out}).to_string())
    }
}

/// ACP env : [{name,value}] ou {name:value} → objet JSON.
fn env_obj(v: Option<&Value>) -> Option<Value> {
    match v? {
        Value::Array(a) => {
            let mut m = serde_json::Map::new();
            for e in a {
                if let (Some(n), Some(val)) = (
                    e.get("name").and_then(Value::as_str),
                    e.get("value").and_then(Value::as_str),
                ) {
                    m.insert(n.to_string(), json!(val));
                }
            }
            if m.is_empty() {
                None
            } else {
                Some(Value::Object(m))
            }
        }
        Value::Object(o) => Some(Value::Object(o.clone())),
        _ => None,
    }
}

fn headers_obj(v: Option<&Value>) -> Option<Value> {
    env_obj(v)
}

/// Spawn le process claude + ses tâches I/O. `resume` = Some(sid)
/// pour `--resume <sid>` (session/load), None pour `--session-id
/// <acp_id>` (id qu'on contrôle → sessionId ACP == session native).
pub async fn spawn(
    acp_id: &str,
    cwd: &Path,
    mcp_servers: &Value,
    conn: Arc<Conn>,
    resume: Option<&str>,
) -> anyhow::Result<Session> {
    let cwd_s = cwd.display().to_string();
    let mut cmd = Command::new(claude_bin());
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        // Cycle de vie des hooks (hook_started/hook_response) : un
        // Stop hook s'exécute entre le end_turn et le result et peut
        // bloquer la fin — le fallback doit le savoir.
        "--include-hook-events",
        "--permission-prompt-tool",
        "stdio",
    ])
    .current_dir(&cwd_s)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    match resume {
        Some(sid) => {
            cmd.arg("--resume").arg(sid);
        }
        None => {
            cmd.arg("--session-id").arg(acp_id);
        }
    }
    // bypassPermissions nécessite l'opt-in explicite du CLI — on
    // l'annonce toujours sauf root (refusé par claude de toute façon).
    if !is_root() {
        cmd.arg("--allow-dangerously-skip-permissions");
    }
    if let Some(cfg) = mcp_config(mcp_servers) {
        cmd.arg("--mcp-config").arg(cfg);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("spawn {}: {e} — installer Claude Code", claude_bin()))?;
    let stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take();

    // writer stdin : mpsc<String> → lignes NDJSON flush.
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut w = stdin;
        while let Some(line) = write_rx.recv().await {
            if w.write_all(line.as_bytes()).await.is_err()
                || w.write_all(b"\n").await.is_err()
                || w.flush().await.is_err()
            {
                break;
            }
        }
    });
    // stderr → tracing (diagnostic seulement).
    if let Some(err) = stderr {
        tokio::spawn(async move {
            let mut r = BufReader::new(err).lines();
            while let Ok(Some(l)) = r.next_line().await {
                tracing::debug!(target: "acp-claude:stderr", "{l}");
            }
        });
    }
    // reaper : quand stdout se ferme, tue le process pour ne pas
    // laisser un claude orphelin (kill_on_drop ne joue qu'au drop
    // du Child, que plus personne ne détient — on le déplace ici).
    let shared_placeholder = Arc::new(Shared {
        acp_id: acp_id.to_string(),
        conn,
        child: tokio::sync::Mutex::new(child),
        write_tx,
        ctrl_pending: Mutex::new(HashMap::new()),
        ctrl_next: AtomicU64::new(1),
        prompts: Mutex::new(PromptQueue::default()),
        perm_cancel: Mutex::new(Vec::new()),
        perm_next: AtomicU64::new(1),
        last_activity: Mutex::new(Instant::now()),
        cancel_at: Mutex::new(None),
        timings: Timings::from_env(),
        info: Mutex::new(Info {
            native_id: acp_id.to_string(),
            mode: "default".into(),
            model: String::new(),
            models: Vec::new(),
            commands: Vec::new(),
            effort: String::new(),
            usage_size: 0,
            context_used: 0,
            cost_total: 0.0,
            dead: false,
        }),
    });
    let shared = shared_placeholder.clone();
    // Watchdog : diagnostic silence + récupération cancel→kill —
    // indépendant de la forme exacte du hang.
    tokio::spawn(watchdog_loop(shared_placeholder.clone()));
    let lines = BufReader::new(stdout).lines();
    tokio::spawn(run_actor(shared.clone(), lines));

    Ok(Session { shared })
}

// ---------------------------------------------------------------------------
// Acteur : lit stdout de claude, traduit vers ACP.
// ---------------------------------------------------------------------------

async fn run_actor<R: tokio::io::AsyncRead + Unpin>(
    shared: Arc<Shared>,
    mut lines: tokio::io::Lines<BufReader<R>>,
) {
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        *shared.last_activity.lock().unwrap() = Instant::now();
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        handle_claude_msg(&shared, &v).await;
    }
    // stdout fermé : process mort ou stdin côté claude fermé.
    finish_dead(&shared).await;
    shared.kill().await;
}

/// Marque la session morte et échoue tout ce qui était en vol.
async fn finish_dead(shared: &Shared) {
    {
        let mut i = shared.info.lock().unwrap();
        i.dead = true;
    }
    let err = || RpcError::internal("claude process exited");
    let prompts: Vec<_> = {
        let mut q = shared.prompts.lock().unwrap();
        let v: Vec<_> = q.waiters.drain(..).collect();
        q.resolved += v.len() as u64;
        v
    };
    for tx in prompts {
        let _ = tx.send(Err(err()));
    }
    let ctrls: Vec<_> = shared
        .ctrl_pending
        .lock()
        .unwrap()
        .drain()
        .map(|(_, t)| t)
        .collect();
    for tx in ctrls {
        let _ = tx.send(Err(err()));
    }
    // Permissions en vol : deny interrupt pour débloquer claude.
    shared.cancel();
}

// ---------------------------------------------------------------------------
// Fallback de completion + watchdog
// ---------------------------------------------------------------------------

/// stop_reason terminal d'un message assistant principal → stopReason
/// ACP. Exclus : tool_use/null (le tour continue), pause_turn (tour
/// suspendu qui reprendra — pas une fin).
fn terminal_stop_reason(s: &str) -> Option<&'static str> {
    match s {
        "end_turn" | "stop_sequence" => Some("end_turn"),
        "max_tokens" => Some("max_tokens"),
        "refusal" => Some("refusal"),
        _ => None,
    }
}

/// Désarme les fins de tour de l'époque COURANTE (`prompt_seq`) :
/// une frame main-chain postérieure à un end_turn que aucun prompt
/// plus récent ne peut expliquer prouve que le tour continue —
/// Stop hook `decision=block` / `additionalContext`, reprise après
/// hook. Les fins des époques antérieures (prompts queued/steer)
/// ne sont pas touchées : leur activité ne peut pas être distinguée
/// de celle du prompt suivant, et le fallback les résoudra.
/// Les fins de même époque forment un suffixe de la deque.
fn disarm_current_epoch_ends(q: &mut PromptQueue) {
    let seq = q.prompt_seq;
    while q.pending_ends.back().is_some_and(|e| e.seq == seq) {
        q.pending_ends.pop_back();
    }
}

/// Cycle de vie des Stop hooks (`--include-hook-events`) : un Stop
/// hook s'exécute APRÈS le end_turn et AVANT le result — il peut être
/// lent, et surtout renvoyer decision=block / additionalContext ou
/// sortir en code 2 : le tour continue alors (le end_turn était
/// prématuré). Sans ce suivi le fallback résoudrait le prompt pendant
/// que claude produit encore la suite.
fn track_stop_hook(shared: &Shared, subtype: &str, v: &Value) {
    if v.get("hook_event").and_then(Value::as_str) != Some("Stop") {
        return;
    }
    let mut q = shared.prompts.lock().unwrap();
    match subtype {
        "hook_started" => {
            if q.stop_hooks == 0 {
                q.stop_hook_since = Some(Instant::now());
            }
            q.stop_hooks += 1;
        }
        "hook_progress" => {
            // Hook long mais vivant : la borne court à partir de la
            // dernière activité du hook.
            if q.stop_hooks > 0 {
                q.stop_hook_since = Some(Instant::now());
            }
        }
        "hook_response" => {
            q.stop_hooks = q.stop_hooks.saturating_sub(1);
            if q.stop_hooks == 0 {
                q.stop_hook_since = None;
            }
            // Sortie bloquante → le tour continue : les fins armées de
            // cette époque sont prématurées (la suite du tour réarmera
            // sa propre fin sur son end_turn).
            if stop_hook_blocks(v) {
                disarm_current_epoch_ends(&mut q);
            }
        }
        _ => {}
    }
}

/// Le `hook_response` Stop indique-t-il une poursuite du tour ?
/// exit_code 2, `decision: "block"` ou `additionalContext` dans le
/// JSON de sortie du hook (contrat documenté des Stop hooks).
fn stop_hook_blocks(v: &Value) -> bool {
    if v.get("exit_code").and_then(Value::as_i64) == Some(2) {
        return true;
    }
    let out = v
        .get("stdout")
        .or_else(|| v.get("output"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(j) = serde_json::from_str::<Value>(out.trim()) else {
        return false;
    };
    j.get("decision").and_then(Value::as_str) == Some("block")
        || j.pointer("/hookSpecificOutput/additionalContext")
            .is_some_and(|c| !c.is_null())
}

/// Suit le stop_reason des messages assistant de la chaîne PRINCIPALE
/// (jamais sidechain/`parent_tool_use_id`, jamais isReplay — filtrés
/// en amont) pour armer le fallback de completion : claude n'émet
/// pas toujours le `result` final (anthropics/claude-code#30333,
/// #1920, #39700 — end_turn visible puis silence). Sans ça le RPC
/// session/prompt reste ouvert et le démon affiche « working » à
/// jamais alors que le contenu final est déjà streamé.
fn track_turn_end(shared: &Arc<Shared>, msg: &Value) {
    let stop = match msg.get("stop_reason").and_then(Value::as_str) {
        Some(s) => s,
        // stop_reason absent/null : pas de verdict — ne pas désarmer
        // les fins de tour éventuellement armées.
        None => return,
    };
    // stop_reason explicite non terminal (tool_use, pause_turn…) :
    // le tour continue — on n'arme rien. Les fins de tour DÉJÀ
    // armées ne sont JAMAIS désarmées ici : avec des prompts
    // queued/steered, l'activité qui suit un end_turn peut
    // appartenir au tour SUIVANT, pas à celui qui vient de finir —
    // les vider casserait le fallback du tour précédent.
    let Some(acp_stop) = terminal_stop_reason(stop) else {
        return;
    };
    let mut q = shared.prompts.lock().unwrap();
    let seq = q.prompt_seq;
    q.pending_ends.push_back(PendingEnd {
        stop: acp_stop,
        armed_at: Instant::now(),
        seq,
    });
    drop(q);
    // Timer de grâce : à l'échéance on draine les fins de tour
    // dues (le drain est idempotent — un result déjà arrivé a
    // dépilé l'entrée).
    let grace = shared.timings.result_grace;
    let sh = shared.clone();
    tokio::spawn(async move {
        tokio::time::sleep(grace).await;
        drain_overdue_ends(&sh);
    });
}

/// Résout par fallback tout `pending_end` dont la grâce est écoulée
/// et dont le `result` n'est pas arrivé — dans l'ordre FIFO. Chaque
/// résolution pose un crédit de late-result : le vrai `result`, s'il
/// arrive ensuite, solde ce tour-ci SANS dépiler le waiter suivant.
/// Appelé par les timers de grâce ET en backstop par le watchdog.
fn drain_overdue_ends(shared: &Shared) {
    let grace = shared.timings.result_grace;
    let now = Instant::now();
    let mut resolved: Vec<(&'static str, oneshot::Sender<Result<Value, RpcError>>)> = Vec::new();
    {
        let mut q = shared.prompts.lock().unwrap();
        // Stop hook en vol et frais : le end_turn qui a armé ces fins
        // n'était pas la fin du tour — on reporte le fallback. Passé
        // stop_hook_grace (hook wedged) on laisse tirer quand même.
        if q.stop_hooks > 0
            && q.stop_hook_since
                .is_some_and(|t| now.duration_since(t) < shared.timings.stop_hook_grace)
        {
            return;
        }
        while let Some(pe) = q.pending_ends.front() {
            if pe.armed_at + grace > now {
                break;
            }
            let pe = q.pending_ends.pop_front().unwrap();
            if let Some(tx) = q.waiters.pop_front() {
                q.late_results.push_back(now);
                q.resolved += 1;
                resolved.push((pe.stop, tx));
            }
            // Fin de tour sans waiter (result déjà passé ou prompt
            // jamais enregistré) : rien à résoudre, pas de crédit.
        }
    }
    for (stop, tx) in resolved {
        // Trace explicite : ce n'est PAS le chemin nominal — le bug
        // upstream (result absent) reste visible dans les logs et le fil.
        tracing::warn!("claude result missing — {stop} fallback");
        shared.update(json!({
            "sessionUpdate": "notice",
            "message": format!(
                "claude result missing — {stop} fallback: prompt resolved without upstream result"
            ),
        }));
        let _ = tx.send(Ok(json!({"stopReason": stop})));
    }
}

/// Watchdog périodique — couvre les hangs SANS stop_reason terminal
/// (milieu de tour figé, anthropics/claude-code#39700) que le fallback
/// ne peut pas deviner :
///
/// - silence stdout prolongé avec prompt en vol → notice visible ;
/// - cancel sans `result` sous cancel_grace → kill du process wedged
///   (la session reste reprenable : le transcript vit côté claude).
///
/// La mesure porte sur l'activité stdout de claude — jamais sur les
/// pipes : un waiter ac-wait fd-leaké (#425/#503) ne peut ni fabriquer
/// ni masquer ce diagnostic, et ne bloque pas la résolution d'un
/// prompt dont le `result` arrive normalement.
async fn watchdog_loop(shared: Arc<Shared>) {
    loop {
        tokio::time::sleep(shared.timings.watchdog_tick).await;
        if shared.is_dead() {
            return;
        }
        watchdog_tick(&shared).await;
    }
}

async fn watchdog_tick(shared: &Shared) {
    // Backstop du fallback : un timer de grâce perdu (ordonnancement)
    // ne doit pas laisser une fin de tour échu sans résolution.
    drain_overdue_ends(shared);
    let now = Instant::now();
    // Cancel en attente de la résolution du tour interrompu ? Le mark
    // `resolved` avance dès que N'IMPORTE quel prompt est résolu — le
    // premier résultat post-cancel est forcément celui du tour
    // interrompu (FIFO), donc un prompt suivant ne paie jamais la
    // deadline d'un interrupt déjà abouti.
    let cancel_pending = *shared.cancel_at.lock().unwrap();
    if let Some((dl, mark)) = cancel_pending {
        let (waiting, resolved) = {
            let q = shared.prompts.lock().unwrap();
            (!q.waiters.is_empty(), q.resolved)
        };
        if !waiting || resolved > mark {
            *shared.cancel_at.lock().unwrap() = None;
        } else if now >= dl {
            let grace = shared.timings.cancel_grace;
            tracing::warn!("claude ignored interrupt for {grace:?} — killing wedged process");
            shared.update(json!({
                "sessionUpdate": "notice",
                "message": format!(
                    "claude did not answer interrupt within {}s — process killed; the session can be resumed (session/load)",
                    grace.as_secs()
                ),
            }));
            shared.kill().await;
        }
        return;
    }
    // Silence stdout avec prompt en vol ? (permission ou control en
    // attente = attente LÉGITIME côté claude — pas de diagnostic.)
    let (waiting, silent_for, last_notice) = {
        let q = shared.prompts.lock().unwrap();
        let waiting = !q.waiters.is_empty() || !q.pending_ends.is_empty();
        let blocked = !shared.perm_cancel.lock().unwrap().is_empty()
            || !shared.ctrl_pending.lock().unwrap().is_empty();
        let last = *shared.last_activity.lock().unwrap();
        (
            waiting && !blocked,
            now.duration_since(last),
            q.silence_notice_at,
        )
    };
    if !waiting {
        shared.prompts.lock().unwrap().silence_notice_at = None;
        return;
    }
    let warn = shared.timings.silence_warn;
    if silent_for < warn {
        return;
    }
    let rewarn = last_notice
        .map(|t| now.duration_since(t) >= warn)
        .unwrap_or(true);
    if rewarn {
        shared.prompts.lock().unwrap().silence_notice_at = Some(now);
        tracing::warn!("claude stdout silent for {silent_for:?} with prompt pending");
        shared.update(json!({
            "sessionUpdate": "notice",
            "message": format!(
                "claude silent for {}s with a prompt in flight — possible hang; send session/cancel to interrupt",
                silent_for.as_secs()
            ),
        }));
    }
}

async fn handle_claude_msg(shared: &Arc<Shared>, v: &Value) {
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
    match ty {
        "control_response" => {
            // {"type":"control_response","response":{"subtype":..,
            //  "request_id":N,"response":{...}|"error":..}}
            if let Some(resp) = v.get("response") {
                if let Some(rid) = resp.get("request_id") {
                    let key = ctrl_id_key(rid);
                    if let Some(tx) = shared.ctrl_pending.lock().unwrap().remove(&key) {
                        let out = if let Some(e) = resp.get("error") {
                            let msg = e
                                .as_str()
                                .map(String::from)
                                .or_else(|| {
                                    e.get("message")
                                        .or_else(|| e.get("error"))
                                        .and_then(Value::as_str)
                                        .map(String::from)
                                })
                                .unwrap_or_else(|| "claude control error".into());
                            Err(RpcError::internal(msg))
                        } else {
                            Ok(resp.get("response").cloned().unwrap_or(Value::Null))
                        };
                        let _ = tx.send(out);
                    }
                }
            }
        }
        "control_request" => {
            let req = v.get("request").cloned().unwrap_or(Value::Null);
            // request_id propagé VERBATIM (string `req_*` côté claude)
            // — la control_response doit porter le même id.
            let rid = v.get("request_id").cloned().unwrap_or(Value::Null);
            let subtype = req.get("subtype").and_then(Value::as_str).unwrap_or("");
            match subtype {
                "can_use_tool" => {
                    let sh = shared.clone();
                    tokio::spawn(async move {
                        crate::permission::handle_permission(&sh, rid, &req).await;
                    });
                }
                // claude annule une de nos control_request (ex. interrupt
                // pendant initialize) — rien à répondre, le pending
                // reste jusqu'à son control_response ou la mort.
                "control_cancel_request" => {}
                // hook_callback / mcp_message / autre : non supporté —
                // refus propre pour que claude ne reste pas bloqué.
                other => {
                    tracing::debug!("unsupported control_request subtype: {other}");
                    shared.send_line(json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "error",
                            "request_id": rid,
                            "error": format!("unsupported control request: {other}"),
                        }
                    }));
                }
            }
        }
        "system" => handle_system(shared, v).await,
        "stream_event" => handle_stream_event(shared, v),
        "assistant" => handle_assistant(shared, v).await,
        "user" => handle_user(shared, v).await,
        "result" => handle_result(shared, v).await,
        "rate_limit_event" => {
            // Quota provider : les champs sont extraits en update
            // structuré — le démon en fait un indicateur d'état, plus
            // une notice JSON brute dans le fil (#460).
            if let Some(info) = v.get("rate_limit_info") {
                shared.update(rate_limit_update(info));
            }
        }
        _ => {}
    }
}

/// `rate_limit_info` brut → sessionUpdate `rate_limit_update` structuré
/// (statut, fenêtres unifiées, resets) — consommé par le démon comme
/// état de session, pas comme message.
fn rate_limit_update(info: &Value) -> Value {
    // Les champs top-level décrivent LA fenêtre nommée par
    // rateLimitType — autoritaires pour elle quand unifiedWindows
    // est absent, partiel (entrées sans status, vieilles versions)
    // ou muet sur cette fenêtre.
    let top_status = info.get("status").and_then(Value::as_str).unwrap_or("");
    let top_util = info.get("utilization").and_then(Value::as_f64);
    let top_reset = info.get("resetsAt");
    let named = info
        .get("rateLimitType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut windows = info
        .get("unifiedWindows")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(name, w)| {
                    let is_named = name == named;
                    json!({
                        "name": name,
                        "status": w.get("status").and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or(if is_named && !top_status.is_empty() {
                                Some(top_status)
                            } else {
                                None
                            })
                            .unwrap_or(""),
                        "utilization": w.get("utilization").and_then(Value::as_f64)
                            .or(if is_named { top_util } else { None })
                            .unwrap_or(0.0),
                        "resetsAt": w.get("resetsAt")
                            .filter(|v| !v.is_null())
                            .or(if is_named { top_reset } else { None }),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // La fenêtre nommée manque (unifiedWindows partiel ou absent) :
    // la synthétiser depuis les champs top-level pour que la jauge
    // ne reste pas à « —% »/0 % alors que l'info existe.
    if !named.is_empty() && !windows.iter().any(|w| w["name"] == named) {
        windows.push(json!({
            "name": named,
            "status": top_status,
            "utilization": top_util.unwrap_or(0.0),
            "resetsAt": top_reset,
        }));
    }
    json!({
        "sessionUpdate": "rate_limit_update",
        "status": info.get("status").and_then(Value::as_str).unwrap_or(""),
        "rateLimitType": info.get("rateLimitType"),
        "resetsAt": info.get("resetsAt"),
        "isUsingOverage": info.get("isUsingOverage"),
        "overageStatus": info.get("overageStatus"),
        "overageDisabledReason": info.get("overageDisabledReason"),
        "windows": windows,
    })
}

async fn handle_system(shared: &Arc<Shared>, v: &Value) {
    let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
    match subtype {
        "init" => {
            let mut i = shared.info.lock().unwrap();
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                if !sid.is_empty() {
                    i.native_id = sid.to_string();
                }
            }
            if let Some(pm) = v.get("permissionMode").and_then(Value::as_str) {
                i.mode = pm.to_string();
            }
            // model = id résolu (ex. claude-haiku-5-5) : si un alias
            // connu le résout, on aligne currentModelId dessus.
            if let Some(resolved) = v.get("model").and_then(Value::as_str) {
                if let Some(m) = i.models.iter().find(|m| m.resolved == resolved) {
                    i.model = m.value.clone();
                }
            }
            drop(i);
            // Annonces post-init : mode réel + configOptions.
            let mode = shared.info.lock().unwrap().mode.clone();
            shared.update(json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": mode,
            }));
            shared.emit_config_options();
        }
        "compact_boundary" => {
            // Fin de compaction native claude : signal explicite pour
            // end_compact + usage réduit (post_tokens = nouveau contexte).
            let meta = v.get("compact_metadata").cloned().unwrap_or(Value::Null);
            let trigger = meta.get("trigger").and_then(Value::as_str).unwrap_or("");
            let post = meta.get("post_tokens").and_then(Value::as_u64).unwrap_or(0);
            let pre = meta.get("pre_tokens").and_then(Value::as_u64).unwrap_or(0);
            tracing::info!("compact_boundary trigger={trigger} pre={pre} post={post}");
            shared.update(json!({
                "sessionUpdate": "compaction_update",
                "status": "completed",
            }));
            if post > 0 {
                // usage_size peut être 0 avant le premier result →
                // même fallback 200k que context_usage.
                let size = {
                    let s = shared.info.lock().unwrap().usage_size;
                    if s > 0 {
                        s
                    } else {
                        200_000
                    }
                };
                shared.info.lock().unwrap().context_used = post;
                shared.emit_usage(post, size, shared.info.lock().unwrap().cost_total);
            }
        }
        "status" => {
            let s = v.get("status").and_then(Value::as_str).unwrap_or("");
            if s == "compacting" {
                shared.update(json!({
                    "sessionUpdate": "compaction_update",
                    "status": "in_progress",
                }));
            }
        }
        "hook_started" | "hook_progress" | "hook_response" => {
            track_stop_hook(shared, subtype, v);
        }
        "api_retry" => {
            let attempt = v.get("attempt").and_then(Value::as_u64).unwrap_or(0);
            let delay = v.get("retry_delay_ms").and_then(Value::as_u64).unwrap_or(0);
            shared.update(json!({
                "sessionUpdate": "notice",
                "message": format!("api retry #{attempt} in {delay}ms"),
            }));
        }
        "auth_status" => {
            let status = v.get("auth_status").and_then(Value::as_str).unwrap_or("");
            if status == "failed" || status == "error" {
                let msg = v
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("authentication failed");
                shared.update(json!({
                    "sessionUpdate": "notice",
                    "message": format!("auth: {msg}"),
                }));
            }
        }
        _ => {}
    }
}

fn handle_stream_event(shared: &Arc<Shared>, v: &Value) {
    if v.get("isReplay").and_then(Value::as_bool).unwrap_or(false) {
        return;
    }
    let event = match v.get("event") {
        Some(e) => e,
        None => return,
    };
    let et = event.get("type").and_then(Value::as_str).unwrap_or("");
    if et != "content_block_delta" {
        return;
    }
    let delta = match event.get("delta") {
        Some(d) => d,
        None => return,
    };
    let (kind, text) = match delta.get("type").and_then(Value::as_str).unwrap_or("") {
        "text_delta" => ("agent_message_chunk", delta.get("text")),
        "thinking_delta" => ("agent_thought_chunk", delta.get("thinking")),
        _ => return,
    };
    let text = match text.and_then(Value::as_str) {
        Some(t) if !t.is_empty() => t,
        _ => return,
    };
    shared.update(json!({
        "sessionUpdate": kind,
        "content": {"type": "text", "text": text},
    }));
}

/// Contenu d'un message assistant : tool_use → tool_call ; texte et
/// thinking sont déjà streamés via stream_event (sinon doublon).
async fn handle_assistant(shared: &Arc<Shared>, v: &Value) {
    if v.get("isReplay").and_then(Value::as_bool).unwrap_or(false) {
        return;
    }
    let msg = match v.get("message") {
        Some(m) => m,
        None => return,
    };
    let content = match msg.get("content").and_then(Value::as_array) {
        Some(c) => c,
        None => return,
    };
    // Sidechain (Task / background subagents) : ni jauge contexte ni
    // suivi de fin de tour — leurs end_turn ne concernent pas le
    // prompt principal.
    let sidechain = v
        .get("parent_tool_use_id")
        .is_some_and(|p| !p.is_null() && p.as_str() != Some(""));
    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let id = block
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let input = block.get("input").cloned().unwrap_or(json!({}));
        let (title, kind, locations, blocks_content) = tools::tool_call_info(name, &input);
        shared.update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": title,
            "kind": kind,
            "status": "pending",
            "rawInput": input,
            "locations": locations,
            "content": blocks_content,
        }));
        // TodoWrite → plan (todo list vit dans le tool, pas en texte).
        if name == "TodoWrite" {
            if let Some(plan) = tools::plan_update(&input) {
                shared.update(plan);
            }
        }
    }
    // usage par message → jauge live (régulière, pas seulement fin de
    // tour). C'est un SNAPSHOT du contexte à cet appel API — le seul
    // signal fiable pour la jauge. Les messages de sidechain (Task et
    // autres sous-agents, parent_tool_use_id renseigné) ne font pas
    // partie du contexte principal : exclus.
    if !sidechain {
        if let Some(u) = usage_of(msg.get("usage")) {
            let (used, size) = context_usage(shared, &u);
            shared.info.lock().unwrap().context_used = used;
            let cost = shared.info.lock().unwrap().cost_total;
            shared.emit_usage(used, size, cost);
        }
        // Activité main-chain postérieure à une fin armée de la même
        // époque = le tour continue (Stop hook block, reprise…)
        // → désarme les fins prématurées avant d'évaluer ce stop.
        disarm_current_epoch_ends(&mut shared.prompts.lock().unwrap());
        // stop_reason terminal → armement du fallback de completion
        // (le `result` final n'est pas garanti upstream).
        track_turn_end(shared, msg);
    }
}

/// tool_result dans un message `user` → tool_call_update.
async fn handle_user(shared: &Arc<Shared>, v: &Value) {
    if v.get("isReplay").and_then(Value::as_bool).unwrap_or(false) {
        return;
    }
    let msg = match v.get("message") {
        Some(m) => m,
        None => return,
    };
    let content = match msg.get("content") {
        Some(c) => c,
        None => return,
    };
    let blocks: Vec<&Value> = match content {
        Value::Array(a) => a.iter().collect(),
        Value::String(_) => return, // écho de notre propre prompt
        _ => vec![],
    };
    // tool_result / feedback de hook postérieurs à une fin armée de
    // la même époque = le tour continue → désarme (sidechain exclu).
    let sidechain = v
        .get("parent_tool_use_id")
        .is_some_and(|p| !p.is_null() && p.as_str() != Some(""));
    if !sidechain {
        disarm_current_epoch_ends(&mut shared.prompts.lock().unwrap());
    }
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (text, image_blocks) = tools::tool_result_text(block.get("content"));
        let mut acp_content: Vec<Value> = Vec::new();
        if !text.is_empty() {
            acp_content.push(json!({
                "type": "content",
                "content": {"type": "text", "text": text},
            }));
        }
        for img in image_blocks {
            acp_content.push(json!({
                "type": "content",
                "content": img,
            }));
        }
        shared.update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": if is_error { "failed" } else { "completed" },
            "content": acp_content,
        }));
    }
    // TodoWrite peut aussi arriver en tool_result — le plan update est
    // émis depuis le tool_use (handle_assistant) via input.todos.
}

/// `result` : résout le plus vieux prompt en attente (FIFO) + usage/cost.
async fn handle_result(shared: &Arc<Shared>, v: &Value) {
    // modelUsage → contextWindow pour size : AVANT l'emit, sinon le
    // premier usage_update du process rapporte le défaut 200k.
    if let Some(mu) = v.get("modelUsage").and_then(Value::as_object) {
        for (_, m) in mu {
            if let Some(cw) = m.get("contextWindow").and_then(Value::as_u64) {
                shared.info.lock().unwrap().usage_size = cw;
            }
        }
    }
    // result.usage est un AGRÉGAT du tour (somme des appels API,
    // voire cumul session) — il sert au coût mais JAMAIS à
    // context_used : la somme multi-compte le préfixe partagé et la
    // jauge affichait used > size (#410). On ré-émet le dernier
    // snapshot connu (info.context_used) pour rafraîchir size
    // (contextWindow du modelUsage ci-dessus) et le coût.
    if let Some(c) = v.get("total_cost_usd").and_then(Value::as_f64) {
        shared.info.lock().unwrap().cost_total = c;
    }
    let (used, size, cost) = {
        let i = shared.info.lock().unwrap();
        (
            i.context_used,
            if i.usage_size > 0 {
                i.usage_size
            } else {
                200_000
            },
            i.cost_total,
        )
    };
    if used > 0 {
        shared.emit_usage(used, size, cost);
    }

    let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
    let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    // Un tour interrompu par l'utilisateur (control interrupt) se solde
    // par terminal_reason aborted_* (aborted_streaming / aborted_tools)
    // ou stop_reason cancelled — le subtype/is_error peuvent pourtant
    // annoncer une erreur (error_during_execution + is_error=true quand
    // l'interrupt tombe pendant le thinking, #424). C'est une fin de
    // tour NORMALE : classée sur terminal_reason, jamais sur
    // subtype/is_error, sinon le démon pose « error » + « no auto
    // retry » sur un simple Stop.
    let terminal = v
        .get("terminal_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stop_reason = v.get("stop_reason").and_then(Value::as_str);
    let aborted = terminal.starts_with("aborted")
        || matches!(stop_reason, Some("cancelled") | Some("canceled"));

    // Corrélation FIFO / late-result. Un `result` arrivant APRÈS un
    // fallback end_turn solde le tour DÉJÀ résolu — il ne doit pas
    // être attribué au prompt suivant. Règles :
    // - une fin de tour armée existe → ce result solde le plus vieux
    //   tour non résolu (le result d'un tour plus récent ne peut pas
    //   devancer les résultats plus anciens) → pop normal ;
    // - sinon, result « propre » + crédit de late-result frais →
    //   absorbé SANS dépiler (le tour qu'il solde est déjà résolu) ;
    // - results anormaux (abort/error) → toujours le tour courant :
    //   un cancel ou un échec ne doit jamais être absorbé par un
    //   crédit stale.
    enum Pop {
        Waiter(Option<oneshot::Sender<Result<Value, RpcError>>>),
        Late,
    }
    let pop = {
        let mut q = shared.prompts.lock().unwrap();
        let had_pending = q.pending_ends.pop_front().is_some();
        let ttl = shared.timings.late_result_ttl;
        while q.late_results.front().is_some_and(|t| t.elapsed() > ttl) {
            q.late_results.pop_front();
        }
        let abnormal = aborted || is_error || subtype.starts_with("error");
        if !had_pending && !abnormal && q.late_results.pop_front().is_some() {
            Pop::Late
        } else {
            let tx = q.waiters.pop_front();
            if tx.is_some() {
                q.resolved += 1;
            }
            Pop::Waiter(tx)
        }
    };
    let tx = match pop {
        Pop::Late => {
            tracing::info!("claude result absorbed by post-fallback late-result credit");
            return;
        }
        Pop::Waiter(tx) => tx,
    };
    let Some(tx) = tx else { return };

    if aborted {
        let _ = tx.send(Ok(json!({"stopReason": "cancelled"})));
        return;
    }
    if is_error || subtype.starts_with("error") {
        let msg = result_error_message(v);
        let _ = tx.send(Err(RpcError::internal(msg)));
        return;
    }
    let stop = match stop_reason {
        Some("max_tokens") | Some("max_turn_requests") => "max_tokens",
        Some("refusal") => "refusal",
        _ => "end_turn",
    };
    let _ = tx.send(Ok(json!({"stopReason": stop})));
}

/// Message d'échec d'un `result` — toujours explicite. `errors[]`
/// jointes si présentes ; sinon la cause réelle : pour
/// subtype=success&is_error le tour s'est terminé sur une erreur
/// (API, auth, structured output refusé…) et `result` porte le texte
/// d'erreur, `api_error_*` la classe quand c'est une erreur API.
/// Jamais le nu « claude result success » qui ne disait ni la cause
/// ni même que c'était un échec (#380).
fn result_error_message(v: &Value) -> String {
    let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("error");
    let mut head = if subtype == "success" {
        // Combo observé en prod : is_error=true sur subtype=success —
        // claude a clos le tour sur une erreur (API/auth…) alors que
        // le subtype annonce un succès.
        "claude reported error despite success subtype".to_string()
    } else {
        format!("claude result {subtype}")
    };
    // Champs de classification d'une erreur API terminale — leur
    // présence rend le message auto-explicatif pour le retry borné
    // du démon (rate_limit_error/overloaded_error → rate_limit).
    let mut api = Vec::new();
    if let Some(t) = v.get("api_error_type").and_then(Value::as_str) {
        api.push(format!("type={t}"));
    }
    if let Some(s) = v.get("api_error_status").and_then(Value::as_i64) {
        api.push(format!("http={s}"));
    }
    if let Some(c) = v.get("api_error_code").and_then(Value::as_str) {
        api.push(format!("code={c}"));
    }
    if let Some(o) = v.get("api_error_origin").and_then(Value::as_str) {
        api.push(format!("origin={o}"));
    }
    if let Some(a) = v.get("api_error").and_then(Value::as_str) {
        api.push(format!("api_error={a}"));
    }
    if !api.is_empty() {
        head.push_str(&format!(" ({})", api.join(" ")));
    }
    // Texte porteur : `errors[]` jointes d'abord, sinon `result` =
    // texte final du tour, ou le texte d'erreur quand is_error (y
    // compris sur subtype=success).
    let detail = v
        .get("errors")
        .and_then(Value::as_array)
        .map(|errs| {
            errs.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|s| !s.is_empty())
        .or_else(|| {
            v.get("result")
                .and_then(Value::as_str)
                .or_else(|| v.get("error").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .unwrap_or_default();
    let msg = if detail.is_empty() {
        head
    } else {
        format!("{head}: {}", excerpt(&detail, 500))
    };
    result_with_context(msg, v)
}

/// Extrait borné d'un texte potentiellement long (journal + meta
/// last_error tronquent à 300 de toute façon).
fn excerpt(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Contexte de fin de tour accolé au message d'échec — stop_reason,
/// terminal_reason (aborted_*/api_error…), nombre de tours, arrêt
/// sur check de permission.
fn result_with_context(msg: String, v: &Value) -> String {
    let mut ctx = Vec::new();
    if let Some(sr) = v.get("stop_reason").and_then(Value::as_str) {
        ctx.push(format!("stop_reason={sr}"));
    }
    if let Some(tr) = v.get("terminal_reason").and_then(Value::as_str) {
        ctx.push(format!("terminal_reason={tr}"));
    }
    if let Some(n) = v.get("num_turns").and_then(Value::as_u64) {
        ctx.push(format!("turns={n}"));
    }
    if v.get("stopped_by_permission_check")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        ctx.push("stopped_by_permission_check".to_string());
    }
    if ctx.is_empty() {
        msg
    } else {
        format!("{msg} [{}]", ctx.join(" "))
    }
}

/// Libellé affiché d'un niveau d'effort (valeur = id protocole).
fn effort_label(level: &str) -> String {
    match level {
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "X-High".to_string(),
        "max" => "Max".to_string(),
        "minimal" => "Minimal".to_string(),
        "none" => "Off".to_string(),
        "auto" => "Auto".to_string(),
        "default" => "Default".to_string(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => other.to_string(),
            }
        }
    }
}

/// usage {input_tokens, cache_read_input_tokens,
/// cache_creation_input_tokens, output_tokens} → (used,size).
fn usage_of(u: Option<&Value>) -> Option<Usage> {
    let u = u?;
    Some(Usage {
        input: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read: u
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_create: u
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
    })
}

struct Usage {
    input: u64,
    cache_read: u64,
    cache_create: u64,
    #[allow(dead_code)]
    output: u64,
}

/// Contexte occupé ≈ input + caches (les tokens du tour courant) ;
/// size = contextWindow du modèle (200k par défaut).
fn context_usage(shared: &Shared, u: &Usage) -> (u64, u64) {
    let used = u.input + u.cache_read + u.cache_create;
    let size = {
        let i = shared.info.lock().unwrap();
        if i.usage_size > 0 {
            i.usage_size
        } else {
            200_000
        }
    };
    (used, size)
}

/// Clé de corrélation d'un request_id JSON-RPC/contrôle : string →
/// tel quel, nombre → sa forme décimale (ids sortants `req_N` et
/// entrants `req_*` coexistent sans collision).
pub(crate) fn ctrl_id_key(v: &Value) -> String {
    v.as_str()
        .map(String::from)
        .unwrap_or_else(|| v.to_string())
}
