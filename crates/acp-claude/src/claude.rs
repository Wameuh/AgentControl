//! Backend Claude CLI : spawn `claude -p --input-format stream-json
//! --output-format stream-json`, traduit le protocole SDK (messages
//! `system`/`assistant`/`user`/`stream_event`/`result` + canal de
//! contrôle `control_request`/`control_response`) vers les updates ACP.

use crate::tools;
use acp_core::{Conn, RpcError};
use serde_json::{json, Value};
use std::collections::HashMap;

mod turnwatch;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Duration};
use turnwatch::{
    disarm_ends_on_continuation, track_stop_hook, track_turn_end, watchdog_loop, PromptQueue,
    PromptWaiter, Timings,
};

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
    /// Dernier id de modèle vu sur le stream principal (`message.model`
    /// d'un assistant hors sidechain) — candidat privilégié pour
    /// choisir l'entrée `modelUsage` du modèle principal (#508).
    pub stream_model: String,
    /// Id de modèle RÉSOLU rapporté par `system/init.model` — même
    /// namespace que les clés `result.modelUsage`. Référence de lane
    /// principale pour `usage_size` (avec `resolvedModel` et
    /// `stream_model`) : le sélecteur `i.model` peut être décoré
    /// `fable[1m]` alors que les clés restent nues, et inversement
    /// (#538 revue).
    pub init_model: String,
    /// Tier long-contexte 1M (beta `context-1m*`) vu dans `betas` de
    /// system/init — ne sert plus qu'au repli des modèles NON
    /// reconnus de la table mesurée : la fenêtre est une propriété
    /// du modèle, pas du tier compte (#579).
    pub has_1m_beta: bool,
    /// Borne inférieure de la fenêtre de contexte : max `used`
    /// observé sur le stream principal. L'usage d'un appel API ne
    /// peut pas dépasser la fenêtre — si la découverte
    /// (modelUsage/repli) sous-estime, `context_size` clampe au
    /// plancher plutôt que d'afficher une jauge impossible (#579).
    /// Remis à zéro avec `usage_size` à chaque changement de modèle.
    pub context_floor: u64,
    /// Dernière occupation contexte émise (snapshot par appel API ou
    /// post-compaction) — JAMAIS dérivée de result.usage, qui est un
    /// agrégat du tour et multi-compterait le préfixe partagé (#410).
    pub context_used: u64,
    pub cost_total: f64,
    pub dead: bool,
    /// La mort du process a été demandée par NOUS (kill() — cancel→kill
    /// du watchdog, erreur post-spawn) : la fermeture du stdout qui
    /// suit ne doit PAS émettre la notice `agent_process_exited` — le
    /// démon connaît déjà la cause (« claude process killed »,
    /// respawn #501). Posé par kill(), lu par finish_dead.
    pub expect_exit: bool,
    /// Épisode de compaction native en cours : `status:"compacting"`
    /// vu, terminal pas encore émis. Déduplique les status compacting
    /// répétés (~30 s) et le couple compact_result → compact_boundary.
    pub compact_open: bool,
    /// Un compaction_update terminal a déjà été émis pour l'épisode
    /// courant (compact_result prime ; compact_boundary ne doit pas
    /// doublonner le « completed » qui suit un succès).
    pub compact_terminal_sent: bool,
    /// status:null vu pendant l'épisode SANS compact_result ni
    /// permissionMode : la compaction s'est terminée côté claude mais
    /// le verdict est ambigu (skip/blocage PreCompact, interrupt, vieux
    /// CLI). Aucun terminal irréversible n'est émis tant qu'un
    /// compact_boundary peut encore trancher — « failed » part à la
    /// grâce ou à la fin de tour (#525 revue r4).
    pub compact_unresolved: bool,
    /// Compteur d'épisodes : invalide les timers de grâce des
    /// épisodes clos (un « completed » tardif ou un nouvel épisode ne
    /// doit pas hériter du failed d'un unresolved précédent).
    pub compact_epoch: u64,
}

impl Info {
    /// Meilleur id « modèle principal » connu pour la fenêtre de
    /// contexte : le dernier vu sur le stream principal, sinon le
    /// résolu du modèle courant, sinon la valeur courante.
    fn window_model(&self) -> &str {
        if !self.stream_model.is_empty() {
            return &self.stream_model;
        }
        if let Some(m) = self.models.iter().find(|m| m.value == self.model) {
            if !m.resolved.is_empty() {
                return m.resolved.as_str();
            }
        }
        &self.model
    }

    /// Décoration `[…]` de la lane principale — MÊMES sources que le
    /// matching `modelUsage` (#538) : `init_model`, `resolvedModel`
    /// catalogue fiable, `stream_model`. Le stream peut rapporter la
    /// forme nue (`claude-opus-4-6`) pendant que la lane est décorée
    /// (`claude-opus-4-6[1m]`) : la décoration vit dans les formes
    /// RÉSOLUES. Deux décorations distinctes = lane incertaine →
    /// None ; lane nue → Some("").
    fn lane_deco(&self) -> Option<String> {
        let resolved = self
            .models
            .iter()
            .find(|m| m.value == self.model)
            .map(|m| m.resolved.clone())
            .unwrap_or_default();
        // Même garde que main_model_context_window : un resolvedModel
        // catalogue n'est fiable que s'il correspond à la forme
        // résolue réellement rapportée (#538 revue r5).
        let resolved_trusted =
            resolved.is_empty() || self.init_model.is_empty() || self.init_model == resolved;
        let forms = [
            self.init_model.clone(),
            if resolved_trusted {
                resolved
            } else {
                String::new()
            },
            self.stream_model.clone(),
        ];
        let mut deco = String::new();
        let mut conflict = false;
        for c in forms.iter().filter(|c| !c.is_empty()) {
            let d = deco_of(c);
            if d.is_empty() {
                continue;
            }
            if deco.is_empty() {
                deco = d.to_string();
            } else if deco != d {
                conflict = true;
            }
        }
        (!conflict).then_some(deco)
    }
}

/// Décoration `[…]` d'un id de modèle (`claude-opus-5[1m]` → `[1m]`,
/// id nu → `""`).
fn deco_of(s: &str) -> &str {
    s.find('[').map(|p| &s[p..]).unwrap_or("")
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
    /// Porte de readiness MCP avant le premier prompt (connecteurs
    /// claude.ai async — #530).
    pub mcp_gate: Mutex<McpGate>,
    pub timings: Timings,
}

/// État de la porte MCP : `settled` une fois la readiness résolue
/// (tous connectés, timeout, ou `mcp_status` indisponible) — un
/// connecteur durablement pending ne doit pas taxer chaque prompt.
/// `cancelled` mémorise un session/cancel reçu pendant la fenêtre
/// d'attente (aucun waiter n'existe encore pour l'interrompre).
#[derive(Debug)]
pub struct McpGate {
    pub settled: bool,
    pub cancelled: bool,
    pub spawned_at: Instant,
}

impl Shared {
    pub(crate) fn send_line(&self, v: Value) {
        let _ = self.write_tx.send(v.to_string());
    }

    /// control_request vers claude, attend la control_response.
    pub async fn ctrl_call(&self, request: Value) -> Result<Value, RpcError> {
        // Backend mort : échouer immédiatement plutôt que d'attendre
        // le timeout de 180 s sur une control_response qui ne viendra
        // jamais (#518 — mort pendant session/load ou post-handshake).
        if self.is_dead() {
            return Err(RpcError::internal("claude process not running"));
        }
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
    /// les queue ; un message arrivé pendant un tour peut être
    /// fusionné à sa fin et soldé par SON result).
    /// `uuid` est echo par claude sur le `result` qui solde ce
    /// message (`user_message_uuids`) : c'est la clé de corrélation
    /// exacte entre un prompt et sa résolution (#515).
    pub fn send_user(&self, content: Vec<Value>, uuid: &str) {
        self.send_line(json!({
            "type": "user",
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "session_id": self.info.lock().unwrap().native_id,
            "uuid": uuid,
        }));
    }

    /// Enregistre un prompt en attente de son `result`, clé par
    /// l'uuid posé sur la ligne user.
    pub fn push_prompt(&self, uuid: String) -> oneshot::Receiver<Result<Value, RpcError>> {
        let (tx, rx) = oneshot::channel();
        self.prompts
            .lock()
            .unwrap()
            .waiters
            .push_back(PromptWaiter { uuid, tx });
        rx
    }

    /// `session/cancel` : interrupt claude + débloque les permissions
    /// en vol (deny interrupt) pour que le tour avorte proprement.
    /// Le watchdog tue le process si le tour interrompu n'est pas
    /// résolu sous `cancel_grace` — un interrupt ignoré = process
    /// wedged. Armé uniquement s'il y a un tour en vol : sans waiter,
    /// il n'y a rien à interrompre et aucune deadline à courir.
    /// NE pose PAS `mcp_gate.cancelled` : cancel() sert aussi au
    /// cleanup interne (kill/finish_dead) et une mort backend ne doit
    /// pas être reclassée en annulation volontaire (#530 review).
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

    /// `session/cancel` côté client — annulation UTILISATEUR : pose le
    /// flag de la porte MCP (un prompt en attente de readiness est
    /// résolu `cancelled` sans être envoyé) puis delegue à cancel().
    /// cancel() seul ne suffit pas : il est aussi appelé par le
    /// cleanup interne, qui ne doit pas annuler la porte.
    pub fn cancel_user(&self) {
        self.mcp_gate.lock().unwrap().cancelled = true;
        self.cancel();
    }

    /// Readiness MCP avant d'envoyer un prompt (#530) : les
    /// connecteurs claude.ai (et les serveurs MCP async en général)
    /// s'attachent en arrière-plan — un tour shapé avant leur
    /// connexion ne voit pas leurs outils (`system/init` les annonce
    /// `pending`, le `mcp_status` de contrôle les suit jusqu'à
    /// `connected`). Borné par `timings.mcp_ready_timeout`, fail-open
    /// sur erreur ou sous-type inconnu (vieux CLI) ; `settled` une
    /// fois résolu pour ne pas taxer chaque prompt suivant d'un
    /// connecteur durablement pending.
    ///
    /// Retourne `false` si un `session/cancel` est arrivé pendant
    /// l'attente : aucun waiter n'existe encore, l'interrupt seul ne
    /// peut pas annuler un prompt pas encore envoyé — l'appelant
    /// résout alors `cancelled` sans écrire la ligne user.
    pub async fn wait_mcp_ready(&self) -> bool {
        {
            let g = self.mcp_gate.lock().unwrap();
            if g.settled {
                return true;
            }
        }
        // Un cancel antérieur à cette attente est sans objet (rien en
        // vol à interrompre) — seul un cancel PENDANT l'attente compte.
        self.mcp_gate.lock().unwrap().cancelled = false;
        let deadline = Instant::now() + self.timings.mcp_ready_timeout;
        let mut ready = false;
        while !ready {
            if self.mcp_gate.lock().unwrap().cancelled {
                tracing::info!("mcp readiness wait cancelled");
                // PAS settled : une annulation n'est pas une résolution
                // de readiness — le prompt suivant repollera.
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::info!("mcp readiness timeout — forwarding prompt anyway");
                break;
            }
            let resp = timeout(remaining, self.ctrl_call(json!({"subtype": "mcp_status"}))).await;
            ready = match resp {
                Ok(Ok(v)) => {
                    let age = self.mcp_gate.lock().unwrap().spawned_at.elapsed();
                    mcp_servers_ready(&v, age, self.timings.mcp_discovery_grace)
                }
                // timeout ou erreur (vieux CLI sans `mcp_status`) :
                // fail-open — comportement d'avant la porte.
                _ => true,
            };
            if !ready {
                tokio::time::sleep(self.timings.mcp_ready_poll).await;
            }
        }
        // Un cancel arrivant pendant le dernier ctrl_call ne doit pas
        // être perdu : on revérifie avant de déclarer le prompt envoyable.
        if self.mcp_gate.lock().unwrap().cancelled {
            tracing::info!("mcp readiness wait cancelled");
            return false;
        }
        self.mcp_gate.lock().unwrap().settled = true;
        true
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
            // Mort volontaire : finish_dead (stdout fermé) ne doit pas
            // la signaler comme une mort interne — voir expect_exit.
            i.expect_exit = true;
        }
        let err = || RpcError::internal("claude process killed");
        let prompts: Vec<_> = {
            let mut q = self.prompts.lock().unwrap();
            let v: Vec<_> = q.waiters.drain(..).map(|w| w.tx).collect();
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

    /// Fenêtre de contexte pour la jauge : fenêtre découverte
    /// (`usage_size` modelUsage ou repli modèle+beta, #508/#579),
    /// plancher `context_floor` en garde-fou — jamais sous l'usage
    /// observé.
    pub fn context_size(&self) -> u64 {
        let i = self.info.lock().unwrap();
        discovered_context_size(&i).max(i.context_floor)
    }

    /// Enregistre un snapshot d'usage : `context_used` + plancher de
    /// fenêtre. `used` est une borne inférieure de la vraie fenêtre —
    /// quand il dépasse la fenêtre découverte, celle-ci est prouvée
    /// fausse : on clampe et on log (le canari `used > size` ne peut
    /// plus se produire, #579).
    fn record_context_used(&self, used: u64) {
        if used == 0 {
            return;
        }
        let mut i = self.info.lock().unwrap();
        i.context_used = used;
        if used <= i.context_floor {
            return;
        }
        i.context_floor = used;
        let discovered = discovered_context_size(&i);
        if used > discovered {
            tracing::warn!(
                used,
                discovered,
                "context window discovery underestimated — size clamped to observed usage"
            );
        }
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
            // Fenêtre apprise = propriété de l'ANCIEN modèle : la
            // réinitialiser laisse le repli modèle+beta tenir lieu
            // jusqu'à la prochaine preuve modelUsage, et stream_model
            // (dernier vu sur le stream) est périmé par définition —
            // le prochain message assistant le repeuplera (#538).
            // Le plancher de fenêtre aussi : borne du NOUVEAU modèle.
            i.usage_size = 0;
            i.context_floor = 0;
            i.stream_model.clear();
            // init_model = modèle résolu de l'ANCIENNE sélection :
            // périmé aussi — le prochain system/init le repeuplera.
            i.init_model.clear();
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
        // Snapshot vide : rien à jauger — un used=0 ferait chuter la
        // jauge à 0 % puis remonter au prochain vrai snapshot (#538).
        if used == 0 {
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
    // Auto-compact natif du CLI : le démon pilote l'opt-in #504 via
    // ACPD_AUTO_COMPACT posé à chaque spawn de session — "off" force
    // DISABLE_AUTO_COMPACT=1 (compaction interne coupée, /compact
    // manuel préservé) ; "on" retire la variable de l'env du process
    // pour que ses propres settings décident (défaut = actif). Variable
    // absente → environnement inchangé (usage hors démon).
    match std::env::var("ACPD_AUTO_COMPACT").as_deref() {
        Ok("off") | Ok("0") | Ok("false") => {
            cmd.env("DISABLE_AUTO_COMPACT", "1");
        }
        Ok("on") | Ok("1") | Ok("true") => {
            cmd.env_remove("DISABLE_AUTO_COMPACT");
        }
        _ => {}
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
        mcp_gate: Mutex::new(McpGate {
            settled: false,
            cancelled: false,
            spawned_at: Instant::now(),
        }),
        timings: Timings::from_env(),
        info: Mutex::new(Info {
            native_id: acp_id.to_string(),
            mode: "default".into(),
            model: String::new(),
            models: Vec::new(),
            commands: Vec::new(),
            effort: String::new(),
            usage_size: 0,
            context_floor: 0,
            stream_model: String::new(),
            init_model: String::new(),
            has_1m_beta: false,
            context_used: 0,
            cost_total: 0.0,
            dead: false,
            expect_exit: false,
            compact_open: false,
            compact_terminal_sent: false,
            compact_unresolved: false,
            compact_epoch: 0,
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
    let voluntary = {
        let mut i = shared.info.lock().unwrap();
        i.dead = true;
        i.expect_exit
    };
    // Statut de sortie best-effort pour le diagnostic — le process
    // n'est pas encore récolté ici (kill() suit), try_wait suffit si
    // la mort est déjà visible.
    let status = {
        let mut c = shared.child.lock().await;
        c.try_wait().ok().flatten()
    };
    let msg = match &status {
        Some(s) => format!("claude process exited ({s})"),
        None => "claude process exited".to_string(),
    };
    // La mort du backend ne doit JAMAIS être silencieuse (#518) :
    // log horodaté (stderr de l'adaptateur → journal du démon) +
    // notification au démon AVANT de solder les waiters — il marque
    // le backend mort (agent_dead) et programme le respawn au lieu
    // de laisser la session pourrir en error-hold. Skip sur mort
    // volontaire : kill() a déjà soldé les waiters en « process
    // killed » et le démon pilote le respawn (#501).
    tracing::error!("[acp-claude] session {}: {msg}", shared.acp_id);
    if !voluntary {
        shared.update(json!({
            "sessionUpdate": "agent_process_exited",
            "message": msg,
        }));
    }
    let err = || RpcError::internal("claude process exited");
    let prompts: Vec<_> = {
        let mut q = shared.prompts.lock().unwrap();
        let v: Vec<_> = q.waiters.drain(..).map(|w| w.tx).collect();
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

async fn handle_claude_msg(shared: &Arc<Shared>, v: &Value) {
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
    let is_replay = v.get("isReplay").and_then(Value::as_bool).unwrap_or(false);
    // Le CLI stampe la première frame de réponse du tour avec les
    // uuid des messages user consommés (`user_message_uuid(s)`,
    // assistant / stream_event) — on mémorise le tour courant pour
    // étiqueter les pending_end armés pendant lui : c'est ce qui
    // permet à handle_result de consommer la fin du tour réellement
    // soldé (#515). isReplay et sidechain exclus, comme pour le
    // suivi de fin de tour.
    if matches!(ty, "assistant" | "stream_event") && !is_replay {
        let sidechain = v
            .get("parent_tool_use_id")
            .is_some_and(|p| !p.is_null() && p.as_str() != Some(""));
        if !sidechain {
            let uuids = match result_user_uuids(v) {
                ResultUuids::Full(l) => l,
                ResultUuids::Last(u) => vec![u],
                ResultUuids::None => Vec::new(),
            };
            if !uuids.is_empty() {
                shared.prompts.lock().unwrap().current_turn_uuids = uuids;
            }
        }
    }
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
        // assistant / stream_event / user : toute frame de contenu
        // LIVE (hors isReplay — le replay n'est pas du travail en
        // vol, #652 review) arrivant alors qu'aucun prompt n'est en
        // vol = travail background (sidechain Task, tour autonome de
        // task-notification) — le démon est déjà repassé « idle »
        // sur le result du tour parent, on lui signale l'activité
        // pour qu'il rebascule en « working » (#585).
        "stream_event" => {
            if !is_replay {
                turnwatch::note_bg_activity(shared);
            }
            handle_stream_event(shared, v);
        }
        "assistant" => {
            if !is_replay {
                turnwatch::note_bg_activity(shared);
            }
            handle_assistant(shared, v).await;
        }
        "user" => {
            if !is_replay {
                turnwatch::note_bg_activity(shared);
            }
            handle_user(shared, v).await;
        }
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
            // connu le résout, on aligne currentModelId dessus — SAUF
            // si le modèle courant résout déjà vers ce même uid :
            // plusieurs alias partagent un resolvedModel (« default »
            // et « opus » → claude-opus-5-5), réaligner écraserait le
            // choix explicite à chaque system/init (#496).
            if let Some(resolved) = v.get("model").and_then(Value::as_str) {
                // Changement de modèle RÉSOLU constaté à la re-init —
                // catalogué ou non (full id, variante, extra_model) :
                // la fenêtre apprise et stream_model appartiennent à
                // l'ancien modèle → même reset que set_model (#538).
                // init_model vide = premier init → rien à réinitialiser.
                if !i.init_model.is_empty() && i.init_model != resolved {
                    i.usage_size = 0;
                    i.context_floor = 0;
                    i.stream_model.clear();
                }
                // Forme RÉSOLUE rapportée par claude — même namespace
                // que les clés modelUsage : référence de lane pour
                // usage_size (#538 revue).
                i.init_model = resolved.to_string();
                let cur_ok = i
                    .models
                    .iter()
                    .any(|m| m.value == i.model && m.resolved == resolved);
                if !cur_ok {
                    // Realignement sur l'alias catalogue uniquement —
                    // JAMAIS sur la forme résolue brute : i.model est
                    // le currentValue annoncé (persisté par le démon,
                    // réaffirmé au respawn) et doit rester la valeur
                    // demandée (`fable[1m]`), pas `claude-fable-5`.
                    // Hors catalogue, i.model reste tel quel et le
                    // matching modelUsage l'exclut comme périmé (#538
                    // revue r6/r7).
                    if let Some(m) = i.models.iter().find(|m| m.resolved == resolved) {
                        i.model = m.value.clone();
                    }
                }
            }
            // betas : le tier long-contexte 1M (beta `context-1m-*`)
            // conditionne le repli de fenêtre avant le premier
            // modelUsage (#508). Recalculé à chaque init qui porte le
            // champ ; absent → on garde la valeur précédente.
            if let Some(betas) = v.get("betas").and_then(Value::as_array) {
                i.has_1m_beta = betas
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|b| b.starts_with("context-1m"));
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
            // Si compact_result a déjà soldé l'épisode (chemin nominal
            // des CLI récents), ne pas doublonner le terminal — mais
            // l'épisode reste refermé et l'usage post_tokens émis. Un
            // boundary après un « failed » de grâce est dédupliqué par
            // compact_terminal_sent comme après un compact_result.
            let already = {
                let mut i = shared.info.lock().unwrap();
                let sent = i.compact_terminal_sent;
                i.compact_open = false;
                i.compact_unresolved = false;
                i.compact_terminal_sent = false;
                sent
            };
            if !already {
                shared.update(json!({
                    "sessionUpdate": "compaction_update",
                    "status": "completed",
                }));
            }
            if post > 0 {
                // usage_size peut être 0 avant le premier result →
                // même repli que context_usage ; le plancher se met à
                // jour AVANT le calcul de size (#579).
                shared.record_context_used(post);
                let size = shared.context_size();
                shared.emit_usage(post, size, shared.info.lock().unwrap().cost_total);
            }
        }
        "status" => {
            // compact_result est le terminal de l'épisode : success →
            // completed, sinon failed/cancelled + compact_error. Toujours
            // émis, même si compact_terminal_sent est resté vrai d'un
            // épisode précédent sans status « compacting » (compaction
            // trop courte pour être annoncée) — seul le compact_boundary
            // qui peut suivre se déduplique.
            if let Some(res) = v.get("compact_result").and_then(Value::as_str) {
                {
                    let mut i = shared.info.lock().unwrap();
                    i.compact_open = false;
                    i.compact_unresolved = false;
                    i.compact_terminal_sent = true;
                }
                let status = match res {
                    "success" => "completed",
                    "cancelled" | "canceled" => "cancelled",
                    _ => "failed",
                };
                let mut u = json!({
                    "sessionUpdate": "compaction_update",
                    "status": status,
                });
                if let Some(e) = v.get("compact_error").and_then(Value::as_str) {
                    u["error"] = json!(e);
                }
                shared.update(u);
                return;
            }
            if v.get("status").and_then(Value::as_str) == Some("compacting") {
                // Re-émis toutes les ~30 s pendant la compaction : une
                // seule annonce in_progress par épisode. Un nouvel
                // épisode invalide la grâce d'un unresolved précédent
                // (epoch).
                let mut i = shared.info.lock().unwrap();
                if i.compact_open {
                    return;
                }
                i.compact_open = true;
                i.compact_unresolved = false;
                i.compact_terminal_sent = false;
                i.compact_epoch += 1;
                drop(i);
                shared.update(json!({
                    "sessionUpdate": "compaction_update",
                    "status": "in_progress",
                }));
                return;
            }
            // status:null SANS compact_result ni permissionMode pendant
            // un épisode = la compaction s'est terminée côté claude mais
            // le verdict est AMBIGU : skip/blocage PreCompact, interrupt
            // ou vieux CLI dont le compact_boundary n'est pas encore
            // arrivé. On ne peut pas trancher ici — émettre d'emblée un
            // terminal serait irréversible et potentiellement faux
            // (« cancelled » supprimerait la relance « continue your
            // task » du hold auto, et un boundary ultérieur donnerait
            // deux verdicts contradictoires, #525 revue r4). L'épisode
            // passe « unresolved » : un compact_boundary ou un
            // compact_result reste prioritaire ; à défaut le timer de
            // grâce émet « failed » (jamais cancelled — un skip ou un
            // silence ne sont pas une annulation utilisateur). Les
            // frames status:null + permissionMode sont une autre
            // famille (annonce de mode) — exclues.
            let grace = {
                let mut i = shared.info.lock().unwrap();
                if i.compact_open
                    && !i.compact_terminal_sent
                    && !i.compact_unresolved
                    && matches!(v.get("status"), Some(Value::Null))
                    && v.get("permissionMode").is_none()
                {
                    i.compact_open = false;
                    i.compact_unresolved = true;
                    Some(i.compact_epoch)
                } else {
                    None
                }
            };
            if let Some(epoch) = grace {
                arm_compact_verdict_grace(shared.clone(), epoch);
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
        // Outil en vol : silence stdout légitime pendant l'exécution
        // (long build, bash lent) — le watchdog n'avertit que quand
        // plus rien ne tourne (#501).
        if !id.is_empty() {
            let mut q = shared.prompts.lock().unwrap();
            q.tools_in_flight
                .insert(id.clone(), std::time::Instant::now());
            // Tool de sidechain : peut survivre à la résolution du
            // prompt principal — settle_bg_on_waiter_resolution s'en
            // sert pour armer/clore le signal (#652 reviews).
            if sidechain {
                q.sidechain_tools
                    .insert(id.clone(), std::time::Instant::now());
            }
        }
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
            // Sidechain : l'outil peut survivre à la résolution du
            // prompt principal — le démon le conserve dans
            // tool_inflight pour que le watchdog voie l'attente
            // légitime (review #652 r8).
            "sidechain": sidechain,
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
        // Modèle du stream principal : candidat privilégié pour
        // choisir l'entrée modelUsage principale à la fin du tour
        // (#508) — les sous-agents ont leur propre entrée.
        if let Some(m) = msg.get("model").and_then(Value::as_str) {
            if !m.is_empty() {
                shared.info.lock().unwrap().stream_model = m.to_string();
            }
        }
        if let Some(u) = usage_of(msg.get("usage")) {
            let (used, size) = context_usage(shared, &u);
            // Snapshot vide (usage présente mais tous compteurs à 0 —
            // frames parasites sans appel API) : ne pas émettre un
            // used=0 qui ferait chuter la jauge puis remonter au
            // prochain vrai snapshot (#538).
            if used > 0 {
                let cost = shared.info.lock().unwrap().cost_total;
                shared.emit_usage(used, size, cost);
            }
        }
        // Activité main-chain postérieure à une fin armée : un seul
        // prompt en vol → c'est la continuation de son tour (Stop
        // hook block, reprise…) → désarme les fins prématurées avant
        // d'évaluer ce stop. 2+ waiters → attribution ambiguë, on garde.
        disarm_ends_on_continuation(&mut shared.prompts.lock().unwrap());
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
    // tool_result / feedback de hook postérieurs à une fin armée :
    // un seul prompt en vol → continuation de son tour → désarme
    // (sidechain exclu ; 2+ waiters = attribution ambiguë, on garde).
    let sidechain = v
        .get("parent_tool_use_id")
        .is_some_and(|p| !p.is_null() && p.as_str() != Some(""));
    if !sidechain {
        disarm_ends_on_continuation(&mut shared.prompts.lock().unwrap());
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
        // L'outil a rendu son résultat — plus d'attente légitime à
        // suivre pour lui (watchdog « silence »).
        {
            let mut q = shared.prompts.lock().unwrap();
            q.tools_in_flight.remove(&id);
            q.sidechain_tools.remove(&id);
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

/// Grâce laissée à un compact_boundary / compact_result pour trancher
/// un status:null ambigu : à défaut l'épisode est soldé « failed » —
/// jamais « cancelled », qui supprimerait la relance « continue your
/// task » du hold auto et ne est pas la sémantique d'un skip
/// PreCompact ou d'un silence (#525 revue r4). L'epoch vérifiée
/// invalide les timers d'épisodes déjà résolus.
fn arm_compact_verdict_grace(shared: Arc<Shared>, epoch: u64) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let fire = {
            let mut i = shared.info.lock().unwrap();
            if i.compact_unresolved && i.compact_epoch == epoch {
                i.compact_unresolved = false;
                i.compact_open = false;
                i.compact_terminal_sent = true;
                true
            } else {
                false
            }
        };
        if fire {
            shared.update(json!({
                "sessionUpdate": "compaction_update",
                "status": "failed",
                "error": "compaction ended without result",
            }));
        }
    });
}

/// `result` : résout le(s) prompt(s) que ce tour a consommé — par
/// `user_message_uuids` quand le CLI les fournit, FIFO sinon — +
/// usage/cost.
async fn handle_result(shared: &Arc<Shared>, v: &Value) {
    // Verdict manquant pour une compaction native soldée « sans
    // résultat » (status:null ambigu) : le result est la dernière
    // frame du tour et un compact_boundary ne peut pas le suivre —
    // ni boundary ni compact_result n'est arrivé → failed, jamais
    // cancelled (pas une annulation utilisateur, #525 revue r4). Le
    // timer de grâce reste le filet des compactions post-tour, qui
    // n'ont pas de result pour les trancher.
    {
        let mut i = shared.info.lock().unwrap();
        if i.compact_unresolved {
            i.compact_unresolved = false;
            i.compact_open = false;
            i.compact_terminal_sent = true;
            drop(i);
            shared.update(json!({
                "sessionUpdate": "compaction_update",
                "status": "failed",
                "error": "compaction ended without result",
            }));
        }
    }
    // modelUsage → contextWindow du SEUL modèle principal : AVANT
    // l'emit, sinon le premier usage_update du process rapporte le
    // repli. La map est indexée par modèle (principal + sous-agents +
    // appels secondaires) — itérer et écraser faisait osciller size
    // 200k↔1M dans une même session (#508). Seule une preuve
    // LANE-COMPATIBLE du modèle principal écrit usage_size : le repli
    // « max de la map » n'a vu que les modèles du tour — un result à
    // sous-agents seuls (haiku 200k) régresserait le 1M appris, et un
    // seed faible installerait la fenêtre d'un sous-agent de façon
    // persistante (#538). Preuves contradictoires → la clé exacte du
    // candidat prioritaire départage (#579) ; lane incertaine → on
    // n'écrit rien, le repli dynamique tient lieu.
    if let Some(mu) = v.get("modelUsage").and_then(Value::as_object) {
        if let Some(cw) = main_model_context_window(shared, mu) {
            shared.info.lock().unwrap().usage_size = cw;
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
    let (used, cost) = {
        let i = shared.info.lock().unwrap();
        (i.context_used, i.cost_total)
    };
    let size = shared.context_size();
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

    // Corrélation prompt↔result. Priorité aux uuid que claude pose
    // sur chaque ligne user et liste dans `user_message_uuids` du
    // result (CLI ≥ 2.1.259 ; `user_message_uuid` en repli) : un
    // result solde EXACTEMENT les prompts qu'il a consommés — un
    // steer fusionné au tour meurt avec lui (succès comme erreur),
    // un message pas encore consommé garde son waiter pour son
    // propre result (#515). Sans ces champs (vieux CLI) on retombe
    // sur le FIFO historique.
    //
    // Règles du repli FIFO / late-result : un `result` arrivant
    // APRÈS un fallback end_turn solde le tour DÉJÀ résolu — il ne
    // doit pas être attribué au prompt suivant :
    // - une fin de tour armée existe → ce result solde le plus vieux
    //   tour non résolu (le result d'un tour plus récent ne peut pas
    //   devancer les résultats plus anciens) → pop normal ;
    // - sinon, result « propre » + crédit de late-result frais →
    //   absorbé SANS dépiler (le tour qu'il solde est déjà résolu) ;
    // - results anormaux (abort/error) → toujours le tour courant :
    //   un cancel ou un échec ne doit jamais être absorbé par un
    //   crédit stale.
    //
    // Même logique côté uuid : un result ne matchant AUCUN waiter
    // appartient à un tour déjà résolu (fallback/kill) → absorbé.
    //
    // `user_message_uuid` SINGULIER : ne porte que le DERNIER message
    // fusionné — pas une liste complète. Les messages user étant
    // consommés FIFO, on solde le PRÉFIXE de la file jusqu'au waiter
    // matché inclus : les prompts absorbés par des tours précédents
    // dont le result s'est perdu sont soldés avec (attribution
    // dégradée, identique au FIFO historique) au lieu de rester
    // orphelins — sans ça un steer fusionné sur un CLI intermédiaire
    // orphelinerait le prompt PRINCIPAL.
    enum Pop {
        Uuid(Vec<oneshot::Sender<Result<Value, RpcError>>>),
        Waiter(Option<oneshot::Sender<Result<Value, RpcError>>>),
        Late,
    }
    let result_uuids = result_user_uuids(v);
    let pop = {
        let mut q = shared.prompts.lock().unwrap();
        let ttl = shared.timings.late_result_ttl;
        while q.late_results.front().is_some_and(|c| c.at.elapsed() > ttl) {
            q.late_results.pop_front();
        }
        let abnormal = aborted || is_error || subtype.starts_with("error");
        // Le result solde le tour qui streamait : le tour courant
        // est clos, son étiquette uuid n'a plus de sens.
        q.current_turn_uuids.clear();
        // Tour démarré par le CLI (origin.kind non-humain —
        // task-notification, channel, auto-continuation…) : ses
        // results ne soldent un waiter QUE via les uuid qu'ils
        // listent (prompt fusionné), jamais par repli FIFO ni en
        // consommant un crédit de late-result — sinon le zero-turn
        // d'une notification volerait la résolution d'un prompt en
        // vol (#652 review).
        let cli_started = result_is_cli_started(v);
        match result_uuids {
            ResultUuids::Full(list) if !list.is_empty() => {
                // Soldes exacts par uuid — l'ordre de la file est
                // préservé pour les waiters non listés.
                let head_uuid = q.waiters.front().map(|w| w.uuid.clone());
                let drained: Vec<PromptWaiter> = q.waiters.drain(..).collect();
                let (hit, miss): (Vec<_>, Vec<_>) = drained
                    .into_iter()
                    .partition(|w| list.iter().any(|u| u == &w.uuid));
                q.waiters = miss.into_iter().collect();
                let settled: Vec<String> = hit.iter().map(|w| w.uuid.clone()).collect();
                let senders: Vec<_> = hit.into_iter().map(|w| w.tx).collect();
                if senders.is_empty() {
                    consume_turn_end(&mut q, &list, false);
                    // Tour sans waiter : late-result d'un tour soldé
                    // par le fallback (crédit uuid concordant) ou
                    // tour autonome (task-notification, #585). Les
                    // deux soldent le signal d'activité background
                    // via note_bg_end_unless_sidechain_tools — sous
                    // réserve qu'aucun outil sidechain ne tourne
                    // encore (reviews #652 r3/r4).
                    // Retirer le crédit EFFECTIVEMENT concordant —
                    // pas la tête : avec plusieurs crédits (deux
                    // prompts soldés par fallback), un late-result
                    // du second arrivant avant celui du premier
                    // étiquetterait les crédits restants faux et un
                    // late-result légitime serait classé « tour
                    // autonome » (#652 review r3).
                    if cli_started {
                        Pop::Waiter(None)
                    } else {
                        let late_hit = q.late_results.iter().position(|c| {
                            c.uuids.is_empty() || c.uuids.iter().any(|u| list.contains(u))
                        });
                        if let Some(i) = late_hit {
                            q.late_results.remove(i);
                            Pop::Late
                        } else {
                            Pop::Waiter(None)
                        }
                    }
                } else {
                    // La fin de tour armée est consommée par
                    // corrélation uuid (étiquette du tour soldé) ;
                    // repli sur la règle de tête quand les frames
                    // ne portent pas de stamp. Ni l'une ni l'autre
                    // ne doit toucher la fin d'un AUTRE tour — la
                    // voler orphelinerait son prompt (#515 revue).
                    let head_settled = head_uuid.is_some_and(|h| settled.iter().any(|u| u == &h));
                    consume_turn_end(&mut q, &settled, head_settled);
                    q.resolved += senders.len() as u64;
                    Pop::Uuid(senders)
                }
            }
            ResultUuids::Last(u) => {
                let drained: Vec<PromptWaiter> = q.waiters.drain(..).collect();
                match drained.iter().position(|w| w.uuid == u) {
                    Some(i) => {
                        // Le préfixe inclut toujours le waiter de
                        // tête → cette fin armée est consommée
                        // (FIFO dégradé, comme le repli historique) —
                        // par étiquette uuid quand les frames sont
                        // stampées, par la tête sinon.
                        let mut it = drained.into_iter();
                        let prefix: Vec<PromptWaiter> = it.by_ref().take(i + 1).collect();
                        q.waiters = it.collect();
                        let settled: Vec<String> = prefix.iter().map(|w| w.uuid.clone()).collect();
                        consume_turn_end(&mut q, &settled, true);
                        let senders: Vec<_> = prefix.into_iter().map(|w| w.tx).collect();
                        q.resolved += senders.len() as u64;
                        Pop::Uuid(senders)
                    }
                    None => {
                        q.waiters = drained.into_iter().collect();
                        consume_turn_end(&mut q, std::slice::from_ref(&u), false);
                        // Même discrimination que le chemin Full —
                        // retrait du crédit concordant par position,
                        // pas de la tête (voir ci-dessus, #652 r3) —
                        // sauf tour CLI : aucun crédit consommable.
                        if cli_started {
                            Pop::Waiter(None)
                        } else {
                            let late_hit = q
                                .late_results
                                .iter()
                                .position(|c| c.uuids.is_empty() || c.uuids.contains(&u));
                            if let Some(i) = late_hit {
                                q.late_results.remove(i);
                                Pop::Late
                            } else {
                                Pop::Waiter(None)
                            }
                        }
                    }
                }
            }
            // user_message_uuids présent mais VIDE = zero-turn : la
            // notification n'a consommé aucun prompt — ni waiter ni
            // crédit. Tour CLI sans aucun champ uuid : idem, le
            // repli FIFO volait la résolution d'un prompt en vol.
            ResultUuids::Full(_) | ResultUuids::None if cli_started => Pop::Waiter(None),
            // Full vide sans origin CLI (CLI ancien/incohérent) ou
            // aucun champ uuid → repli FIFO.
            ResultUuids::Full(_) | ResultUuids::None => {
                let had_pending = q.pending_ends.pop_front().is_some();
                // Le crédit n'absorbe que les results cohérents avec
                // la fin armée (end_turn/stop_sequence) : un result
                // max_tokens ou refusal est forcément celui du tour
                // SUIVANT — le tour soldé par fallback avait un stop
                // terminal end_turn, le sien ne peut pas être
                // max_tokens. Sans ce garde-fou, le result propre de
                // P2 serait absorbé et P2 resterait pendu (ces stops
                // n'arment pas de pending_end → pas de fallback non
                // plus).
                let absorbable = matches!(stop_reason, Some("end_turn") | Some("stop_sequence"));
                if !had_pending && !abnormal && absorbable && q.late_results.pop_front().is_some() {
                    Pop::Late
                } else {
                    let w = q.waiters.pop_front();
                    let tx = w.map(|w| w.tx);
                    if tx.is_some() {
                        q.resolved += 1;
                    }
                    Pop::Waiter(tx)
                }
            }
        }
    };
    let senders: Vec<oneshot::Sender<Result<Value, RpcError>>> = match pop {
        Pop::Late => {
            tracing::info!("claude result absorbed by post-fallback late-result credit");
            // Le result absorbé solde la continuation du tour :
            // clôturer le signal background — SAUF si un tool_use
            // sidechain est encore en vol (sa chaîne produira les
            // frames qui solderont, #652 review r3).
            turnwatch::note_bg_end_unless_sidechain_tools(shared);
            return;
        }
        Pop::Uuid(v) => v,
        Pop::Waiter(tx) => tx.into_iter().collect(),
    };
    if senders.is_empty() {
        // Result sans waiter ni crédit concordant = fin d'un tour
        // autonome ou absorbé : il solde le signal d'activité
        // background (#585) — SAUF si un tool_use sidechain d'une
        // AUTRE chaîne tourne encore : aucune frame n'arrivera avant
        // son tool_result, clôturer ici recréerait la fenêtre idle
        // du bug (review #652 r4). Même garde que Pop::Late.
        turnwatch::note_bg_end_unless_sidechain_tools(shared);
        return;
    }
    // Un prompt est résolu : solde du signal background — clôture
    // active:false si l'épisode est mort avec ce tour (sinon le
    // drapeau démon restait vrai à jamais, review #652 r5), armement
    // active:true si un tool_use sidechain émis pendant le tour
    // tourne encore (silence de l'outil = fenêtre idle, r2), rien
    // si la chaîne sidechain continue. Les updates partent AVANT
    // la réponse : le démon les voit pendant que le prompt est
    // encore en vol.
    turnwatch::settle_bg_on_waiter_resolution(shared);

    if aborted {
        for tx in senders {
            let _ = tx.send(Ok(json!({"stopReason": "cancelled"})));
        }
        return;
    }
    if is_error || subtype.starts_with("error") {
        let msg = result_error_message(v);
        for tx in senders {
            let _ = tx.send(Err(RpcError::internal(msg.clone())));
        }
        return;
    }
    let stop = match stop_reason {
        Some("max_tokens") | Some("max_turn_requests") => "max_tokens",
        Some("refusal") => "refusal",
        _ => "end_turn",
    };
    for tx in senders {
        let _ = tx.send(Ok(json!({"stopReason": stop})));
    }
}

/// Corrélation uuid d'un `result` : `Full` = liste COMPLÈTE des
/// prompts fusionnés au tour (`user_message_uuids`, CLI ≥ 2.1.259) ;
/// `Last` = uuid du DERNIER message fusionné seulement
/// (`user_message_uuid`, versions intermédiaires — insuffisant pour
/// une correspondance exacte, d'où le solde du préfixe) ; `None` =
/// aucun champ → repli FIFO.
enum ResultUuids {
    Full(Vec<String>),
    Last(String),
    None,
}

fn result_user_uuids(v: &Value) -> ResultUuids {
    // `user_message_uuids` est une liste COMPLÈTE : sa PRÉSENCE fait
    // foi, même vide — un tableau vide est un zero-turn (la
    // notification n'a consommé aucun prompt, #652 review). Seule
    // son absence laisse le singulier puis le repli FIFO.
    if let Some(a) = v.get("user_message_uuids").and_then(Value::as_array) {
        let list: Vec<String> = a
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        return ResultUuids::Full(list);
    }
    match v
        .get("user_message_uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(u) => ResultUuids::Last(u.to_string()),
        None => ResultUuids::None,
    }
}

/// `origin.kind` du result : le CLI stampe l'origine du tour qui
/// l'a produit — absent/null/`"human"` = prompt envoyé via
/// session/prompt ; toute autre kind (`task-notification`,
/// `channel`, `auto-continuation`…) = tour démarré par le CLI
/// lui-même (zero-turn de notification de background, comme
/// `is_prompted_result` du SDK officiel). Un tel result ne doit
/// JAMAIS solder un waiter par repli FIFO ni consommer un crédit
/// de late-result quand aucun uuid de waiter n'est listé — sinon
/// le zero-turn d'une notification volait la résolution d'un
/// prompt utilisateur en vol (#652 review).
fn result_is_cli_started(v: &Value) -> bool {
    v.get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .is_some_and(|k| k != "human")
}

/// Consomme la `pending_end` armée par le tour que ce result solde.
/// D'abord par étiquette uuid : chaque fin armée porte les uuid des
/// messages user de SON tour (snapshot des frames stampées) — on
/// retire celle qui intersecte les waiters soldés. À défaut (frames
/// sans stamp, vieux CLI), règle de tête : le result solde le plus
/// ancien waiter non résolu ⇒ sa fin est la plus ancienne armée.
/// Ne touche à rien sinon — la fin d'un autre tour (result perdu,
/// tour plus récent) ne doit jamais être volée : orpheline, elle
/// solderait par fallback un prompt sans rapport (#515 revue).
fn consume_turn_end(q: &mut PromptQueue, settled: &[String], head_settled: bool) {
    if let Some(pos) = q
        .pending_ends
        .iter()
        .rposition(|pe| pe.uuids.iter().any(|u| settled.iter().any(|s| s == u)))
    {
        q.pending_ends.remove(pos);
    } else if head_settled {
        q.pending_ends.pop_front();
    }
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

/// Choisit dans `result.modelUsage` l'entrée du modèle PRINCIPAL —
/// sa `contextWindow` seule devient `usage_size` ; les sous-agents
/// (Task) et appels secondaires ont leur propre fenêtre et ne doivent
/// pas l'écraser (#508). Candidates : résolu du modèle courant (forme
/// la plus spécifique, possiblement décorée `[1m]`), dernier modèle
/// du stream principal (`message.model` hors sidechain), valeur
/// courante ; pour chacune, clé exacte puis `canonicalModel` de
/// l'entrée (les clés peuvent être des alias ou des ids provider).
///
/// La fonction ne rend une fenêtre que sur preuve LANE-COMPATIBLE :
/// les correspondances admissibles (clé exacte + canonicalModel)
/// doivent porter la même décoration `[…]` que la lane du modèle
/// principal. La lane est
/// dérivée des seules formes RÉSOLUES — `system/init.model` (conservé
/// dans `init_model`, même namespace que les clés), `resolvedModel`
/// du catalogue, dernier modèle du stream ; le sélecteur `i.model`
/// n'y participe JAMAIS : `fable[1m]` demandé peut être rapporté nu
/// (`claude-fable-5`) aussi bien que suffixé selon le preset, et
/// c'est la forme résolue qui fixe la décoration des clés. Deux
/// décorations distinctes = lane incertaine → aucune preuve
/// admissible. Une clé d'une autre lane peut désigner un sous-agent
/// épinglé au même modèle de base (`claude-opus-5` 200k pendant que
/// le principal tourne `claude-opus-5[1m]` 1M) — ni l'une ni l'autre
/// ne doivent écrire `usage_size` : on retourne None et le repli
/// dynamique (modèle + tier beta) tient lieu (#538). Preuves
/// contradictoires DANS la lane (ex. entrée exact-key 1M + entrée
/// canonicalModel-only 200k) : la clé exacte du candidat prioritaire
/// départage — mieux vaut une fenêtre probablement juste (le plancher
/// used>size borne l'erreur, #579) que de ne rien apprendre.
fn main_model_context_window(shared: &Shared, mu: &serde_json::Map<String, Value>) -> Option<u64> {
    let (candidates, lane) = {
        let i = shared.info.lock().unwrap();
        let resolved = i
            .models
            .iter()
            .find(|m| m.value == i.model)
            .map(|m| m.resolved.clone())
            .unwrap_or_default();
        // Le resolvedModel du catalogue n'est fiable que s'il
        // correspond à la forme résolue réellement rapportée : après
        // une bascule hors catalogue (full id, variante, extra_model
        // sans init.realign), i.model pointe encore l'ANCIEN alias et
        // ce resolved serait un candidat périmé — l'ancien modèle
        // réapparaîtrait via ses sous-agents dans modelUsage (#538
        // revue r5). Init pas encore vu → on garde resolved, seule
        // source de forme résolue.
        let resolved_trusted =
            resolved.is_empty() || i.init_model.is_empty() || i.init_model == resolved;
        // Formes résolues = candidates au matching ET références de
        // lane ; le sélecteur i.model n'est candidat qu'au matching.
        let resolved_forms: Vec<String> = [
            i.init_model.clone(),
            if resolved_trusted {
                resolved
            } else {
                String::new()
            },
            i.stream_model.clone(),
        ]
        .into_iter()
        .filter(|c| !c.is_empty())
        .collect();
        let mut cands = resolved_forms.clone();
        // Le sélecteur i.model n'est candidat que s'il correspond à la
        // forme résolue rapportée : égal à init_model (full id
        // sélectionné), alias catalogue qui résout vers init_model,
        // ou init pas encore vu. Sinon il est PÉRIMÉ (bascule hors
        // catalogue sans realign) et sa clé exacte ré-apprendrait la
        // fenêtre de l'ancien modèle (#538 revue r6/r7). On ne le
        // réécrit jamais : c'est le currentValue annoncé.
        let selector_trusted = i.init_model.is_empty()
            || i.model == i.init_model
            || i.models
                .iter()
                .any(|m| m.value == i.model && m.resolved == i.init_model);
        if selector_trusted && !i.model.is_empty() {
            cands.push(i.model.clone());
        }
        // Lane attendue : la décoration […] des formes résolues —
        // mêmes sources et même règle de conflit que le repli de
        // fenêtre (Info::lane_deco, #579).
        let lane = i.lane_deco();
        (cands, lane)
    };
    let main_deco = lane?;
    let cw_of = |m: &Value| m.get("contextWindow").and_then(Value::as_u64);
    let mut proofs = std::collections::BTreeSet::new();
    for cand in &candidates {
        if deco_of(cand) == main_deco {
            if let Some(cw) = mu.get(cand.as_str()).and_then(cw_of) {
                proofs.insert(cw);
            }
        }
        for (key, m) in mu {
            if deco_of(key) == main_deco
                && m.get("canonicalModel").and_then(Value::as_str) == Some(cand.as_str())
            {
                if let Some(cw) = cw_of(m) {
                    proofs.insert(cw);
                }
            }
        }
    }
    if proofs.len() == 1 {
        return proofs.iter().next().copied();
    }
    // Preuves contradictoires (même modèle vu sous des fenêtres
    // différentes — lane secondaire, entrée canonicalModel-only) :
    // la clé EXACTE du candidat le plus faisant autorité tranche —
    // c'est la forme que le CLI indexe lui-même dans modelUsage.
    // Mieux vaut une fenêtre probablement juste (le plancher
    // used>size borne l'erreur, #579) que de ne rien apprendre.
    if !proofs.is_empty() {
        for cand in &candidates {
            if deco_of(cand) == main_deco {
                if let Some(cw) = mu.get(cand.as_str()).and_then(cw_of) {
                    return Some(cw);
                }
            }
        }
    }
    None
}

/// `CLAUDE_CODE_DISABLE_1M_CONTEXT` actif ? Claude Code traite alors
/// les modèles 1M (nativement ou lane `[1m]`) comme une fenêtre 200k
/// — et `modelUsage.contextWindow` le confirme. Le repli doit suivre
/// la fenêtre EFFECTIVE, pas la nominale du modèle (#579 revue) ;
/// lue dans l'env de l'adaptateur, héritée par le claude spawné.
fn long_context_disabled() -> bool {
    std::env::var("CLAUDE_CODE_DISABLE_1M_CONTEXT")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false)
}

/// Fenêtre de contexte de repli quand modelUsage n'a pas encore
/// parlé (début de session, result sans modelUsage). Table
/// RE-MESURÉE sur le CLI 2.1.x via `modelUsage.contextWindow`
/// (#579) : toute la génération 5.x (opus/sonnet/fable/haiku) et
/// opus 4.7/4.8 → 1M SANS beta requis — la fenêtre est une propriété
/// du modèle, pas du tier compte (1M rapporté sur un compte sans
/// `context-1m`) ; lane 4.6 NUE et antérieures → 200k. La lane
/// `[1m]` explicite (`claude-opus-4-6[1m]`, documentée) reste 1M :
/// la décoration est un choix de lane, pas un modèle.
fn fallback_context_window(model_id: &str, has_1m_beta: bool) -> u64 {
    if long_context_disabled() {
        return 200_000;
    }
    /// Préfixes d'ids résolus mesurés à 1M (claude 2.1.357,
    /// 2026-12-29). Fable 5.x non mesurable (crédits) — rangé avec
    /// la génération 5.x, le plancher used>size couvre l'erreur.
    const ONE_M: &[&str] = &[
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-fable-5",
        "claude-haiku-5",
        "claude-opus-4-7",
        "claude-opus-4-8",
    ];
    let id = model_id.to_ascii_lowercase();
    // Lane longue explicite : l'id résolu/stream porte la
    // décoration `[1m]` — le CLI l'a sélectionnée, la fenêtre est 1M
    // quelle que soit la génération (opus/sonnet 4.6 inclus).
    if id.contains("[1m]") {
        return 1_000_000;
    }
    if ONE_M.iter().any(|p| id.starts_with(p)) {
        return 1_000_000;
    }
    // Génération 4.x mesurée à 200k — opus 4.7/4.8 (1M) sont captés
    // par la table ci-dessus avant ce test.
    if id.starts_with("claude-") && (id.contains("-4-") || id.ends_with("-4")) {
        return 200_000;
    }
    if has_1m_beta && (id.contains("sonnet") || id.contains("opus")) {
        return 1_000_000;
    }
    200_000
}

/// Contexte occupé ≈ input + caches (les tokens du tour courant) ;
/// size = fenêtre du modèle principal (modelUsage, sinon repli),
/// plancher `context_floor` inclus (#579).
fn context_usage(shared: &Shared, u: &Usage) -> (u64, u64) {
    let used = u.input + u.cache_read + u.cache_create;
    shared.record_context_used(used);
    (used, shared.context_size())
}

/// Fenêtre « découverte » : `usage_size` appris via modelUsage (> 0),
/// sinon repli par modèle + tier (#508) — SANS le plancher
/// `context_floor`, qui n'entre que dans `context_size()`.
fn discovered_context_size(i: &Info) -> u64 {
    if i.usage_size > 0 {
        return i.usage_size;
    }
    // La décoration `[…]` de la lane vit dans les formes RÉSOLUES
    // (init_model / resolvedModel catalogue), pas forcément dans le
    // stream : `message.model` peut être nu (`claude-opus-4-6`) pendant
    // que la lane est `claude-opus-4-6[1m]` (#579 revue). On la
    // compose sur la base window_model — sauf si celle-ci porte déjà
    // sa propre décoration.
    let base = i.window_model();
    let composed;
    let id = match i.lane_deco() {
        Some(d) if !d.is_empty() && !base.contains('[') => {
            composed = format!("{base}{d}");
            composed.as_str()
        }
        _ => base,
    };
    fallback_context_window(id, i.has_1m_beta)
}

/// `mcp_status` → readiness MCP ? Liste absente ou forme inattendue →
/// fail-open. Liste vide : pas (encore) de serveur découvert — le
/// fetch des connecteurs claude.ai peut tarder après le spawn, donc
/// le vide n'est accepté qu'une fois la grâce de discovery écoulée.
/// Seuls les connecteurs claude.ai `pending` bloquent : ils se
/// connectent réellement en arrière-plan, contrairement aux serveurs
/// MCP lazy (HTTP/SSE à discovery cachée, tool-search différé) qui
/// restent `pending` par design jusqu'au premier appel d'outil — les
/// retenir serait une attente sans gain (#530 review). États
/// terminaux (`failed`, `needs-auth`, `disabled`) et statuts
/// inconnus : fail-open aussi.
fn mcp_servers_ready(resp: &Value, age: Duration, discovery_grace: Duration) -> bool {
    let Some(list) = resp.get("mcpServers").and_then(Value::as_array) else {
        return true;
    };
    // Le fetch claude.ai fusionne ses entrées en deux phases : des
    // serveurs locaux/MCP utilisateur peuvent déjà être listés alors
    // qu'aucun connecteur claude.ai n'est encore découvert — l'absence
    // d'entrée claude.ai est ambiguë tant que la grâce de discovery
    // court, même si la liste n'est pas vide (#530 review).
    if !list.iter().any(is_claudeai_connector) && age < discovery_grace {
        return false;
    }
    !list.iter().any(|s| {
        is_claudeai_connector(s) && s.get("status").and_then(Value::as_str) == Some("pending")
    })
}

/// Entrée `mcp_status` identifiée comme connecteur claude.ai —
/// forme observée (claude 2.1.x) : `source`/`scope: "claudeai"` et/ou
/// `config.type: "claudeai-proxy"`.
fn is_claudeai_connector(s: &Value) -> bool {
    s.get("source").and_then(Value::as_str) == Some("claudeai")
        || s.get("scope").and_then(Value::as_str) == Some("claudeai")
        || s.pointer("/config/type").and_then(Value::as_str) == Some("claudeai-proxy")
}

/// Clé de corrélation d'un request_id JSON-RPC/contrôle : string →
/// tel quel, nombre → sa forme décimale (ids sortants `req_N` et
/// entrants `req_*` coexistent sans collision).
pub(crate) fn ctrl_id_key(v: &Value) -> String {
    v.as_str()
        .map(String::from)
        .unwrap_or_else(|| v.to_string())
}
