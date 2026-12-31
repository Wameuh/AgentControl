//! Couche ACP : JSON-RPC 2.0 en NDJSON sur stdio + mapping
//! des notifications `session/update` vers nos EventKind.

use proto::{EventKind, PermOption, ToolStatus};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Construction de messages JSON-RPC
// ---------------------------------------------------------------------------

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Message d'erreur lisible depuis un objet `error` JSON-RPC : les
/// adaptateurs enveloppent souvent la vraie raison dans `data`
/// (codex-acp : `data.message` = JSON string contenant `error.message`
/// du backend, ex. « The 'gpt-5.5' model is not supported… ») — sans
/// elle, last_error/events n'affichent que « Internal error » et le
/// diagnostic (auth expirée, modèle refusé, rate limit) est perdu.
/// Borné : le detail est tronqué pour tenir dans un event.
pub fn acp_error_string(err: &Value) -> String {
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let detail = err
        .get("data")
        .and_then(|d| {
            d.get("message")
                .or_else(|| d.get("details"))
                .and_then(Value::as_str)
                .or_else(|| d.as_str())
        })
        .map(str::trim)
        .filter(|d| !d.is_empty());
    let Some(detail) = detail else {
        return msg.to_string();
    };
    // data.message est parfois elle-même un JSON ({"error":{"message":…}})
    // — on tente d'en extraire le message le plus parlant, sinon on
    // garde la chaîne brute.
    let inner = serde_json::from_str::<Value>(detail).ok().and_then(|v| {
        v.get("error")
            .and_then(|e| e.get("message"))
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let detail = inner.as_deref().unwrap_or(detail);
    let detail: String = detail.chars().take(300).collect();
    if detail.is_empty() || detail == msg {
        return msg.to_string();
    }
    format!("{msg}: {detail}")
}

// ---------------------------------------------------------------------------
// Requêtes ACP côté client (nous -> agent)
// ---------------------------------------------------------------------------

pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            // On annonce l'elicitation : Devin l'utilise pour ask_user_question.
            // Champ ignoré par les agents qui ne la connaissent pas.
            "elicitation": {},
            "_meta": { "clientName": "agentcontrol-daemon" }
        },
        "clientInfo": { "name": "agentcontrol-daemon", "version": env!("CARGO_PKG_VERSION") }
    })
}

/// `meta` : objet `_meta` additionnel fusionné dans les params
/// (session/new|load) — ex. options propres à l'adaptateur
/// (`claudeCode.options` pour l'advisor chez claude-code-acp). None =
/// aucun `_meta` émis.
fn with_meta(mut params: Value, meta: Option<&Value>) -> Value {
    if let Some(m) = meta {
        params["_meta"] = m.clone();
    }
    params
}

pub fn session_new_params(cwd: &str, mcp_servers: Value, meta: Option<&Value>) -> Value {
    // capabilities.compaction : annonce le contrat compaction_update
    // (l'agent n'émet ces updates que si le client le déclare).
    with_meta(
        json!({"cwd": cwd, "mcpServers": mcp_servers, "capabilities": {"compaction": {}}}),
        meta,
    )
}

pub fn session_load_params(
    session_id: &str,
    cwd: &str,
    mcp_servers: Value,
    meta: Option<&Value>,
) -> Value {
    with_meta(
        json!({"sessionId": session_id, "cwd": cwd, "mcpServers": mcp_servers, "capabilities": {"compaction": {}}}),
        meta,
    )
}

pub fn session_prompt_params(session_id: &str, text: &str) -> Value {
    json!({
        "sessionId": session_id,
        "prompt": [{"type": "text", "text": text}]
    })
}

pub fn session_cancel_params(session_id: &str) -> Value {
    json!({"sessionId": session_id})
}

pub fn session_set_mode_params(session_id: &str, mode: &str) -> Value {
    json!({"sessionId": session_id, "modeId": mode})
}

pub fn session_set_model_params(session_id: &str, model: &str) -> Value {
    json!({"sessionId": session_id, "modelId": model})
}

// ---------------------------------------------------------------------------
// Mapping session/update -> EventKind
// ---------------------------------------------------------------------------

/// Classification d'un update ACP.
pub enum Mapped {
    /// Chunk de texte à accumuler (compacté plus tard)
    Chunk(&'static str, String), // "agent" | "thought" | "user"
    /// Un événement complet à journaliser
    Event(EventKind),
    /// Un update de tool call : (call_id, status, text, diff)
    ToolUpdate {
        call_id: String,
        status: ToolStatus,
        text: String,
        diff: Option<String>,
        title: Option<String>,
        kind: Option<String>,
        locations: Option<Vec<String>>,
        /// rawInput formaté (commande, paramètres) — journalisé sur
        /// l'event tool_call pour l'affichage du bloc déplié.
        input: Option<String>,
        /// Outil d'un sidechain (sous-agent Task, #585) : il peut
        /// survivre à la résolution du prompt principal — la purge
        /// tool_inflight de fin de tour le conserve (review #652).
        sidechain: bool,
    },
    /// compaction_update à état terminal : `text` est journalisé en
    /// System (comme avant) et la session solde sa retenue compact —
    /// signal de fin explicite là où ni l'usage ni le texte agent ne
    /// le trahissent (#412). `cancelled` = annulation (pas de
    /// « continue your task »), `failed` = échec franc.
    Compaction {
        text: String,
        cancelled: bool,
        failed: bool,
    },
    /// compaction_update à état non terminal (in_progress…) : une
    /// compaction pilotée par l'AGENT a démarré (#525) — la session
    /// pose l'état « compacting » sans rien journaliser (le
    /// status_changed suffit, comme pour le hold daemon).
    CompactionProgress,
    /// agent_activity : l'agent produit des frames HORS prompt
    /// résolu — sidechain de sous-agent ou tour autonome
    /// (task-notification) alors que le session/prompt précédent est
    /// déjà soldé (#585). `true` = du travail est en vol (la session
    /// doit afficher « working »), `false` = l'épisode est clos.
    AgentActivity(bool),
    /// Rien à journaliser
    Ignore,
    /// Instantané rate limit provider (rate_limit_update) — traité par
    /// la session (état + dedupe), jamais un message du fil.
    RateLimit(proto::RateLimitInfo),
}

/// Mappe une notification `session/update` vers notre modèle.
/// `update` = la valeur `params.update`.
pub fn map_update(update: &Value) -> Mapped {
    let su = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match su {
        "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
            let text = extract_text(&update["content"]);
            let kind = match su {
                "agent_thought_chunk" => "thought",
                "user_message_chunk" => "user",
                _ => "agent",
            };
            if text.is_empty() {
                Mapped::Ignore
            } else {
                Mapped::Chunk(kind, text)
            }
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool call")
                .to_string();
            let kind = update
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("other")
                .to_string();
            let status = map_status(update.get("status").and_then(Value::as_str));
            let (text, diff) = extract_content(update.get("content"));
            let locations = update.get("locations").map(|l| {
                l.as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.get("path").and_then(Value::as_str).map(String::from))
                            .collect()
                    })
                    .unwrap_or_default()
            });
            let input = update.get("rawInput").and_then(fmt_input);
            let sidechain = update
                .get("sidechain")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Mapped::ToolUpdate {
                call_id,
                status,
                text,
                diff,
                title: Some(title),
                kind: Some(kind),
                locations,
                input,
                sidechain,
            }
        }
        "tool_call_update" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = map_status(update.get("status").and_then(Value::as_str));
            let (text, diff) = extract_content(update.get("content"));
            Mapped::ToolUpdate {
                call_id,
                status,
                text,
                diff,
                title: update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(String::from),
                kind: update.get("kind").and_then(Value::as_str).map(String::from),
                locations: None,
                input: update.get("rawInput").and_then(fmt_input),
                sidechain: false,
            }
        }
        "plan" => {
            // entries: [{content, status, priority}]
            let mut md = String::from("**Plan**\n");
            if let Some(entries) = update.get("entries").and_then(Value::as_array) {
                for e in entries {
                    let c = e.get("content").and_then(Value::as_str).unwrap_or("");
                    let s = e.get("status").and_then(Value::as_str).unwrap_or("");
                    let mark = match s {
                        "completed" => "x",
                        "in_progress" => "~",
                        _ => " ",
                    };
                    md.push_str(&format!("- [{mark}] {c}\n"));
                }
            }
            Mapped::Event(EventKind::AgentText { text: md })
        }
        "available_commands_update" => {
            let commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|c| {
                            let name = c.get("name").and_then(Value::as_str)?;
                            Some(proto::CmdInfo::Full {
                                name: name.to_string(),
                                description: c
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                hint: c
                                    .get("input")
                                    .and_then(|i| i.get("hint"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Mapped::Event(EventKind::CommandsAvailable { commands })
        }
        "config_option_update" => {
            let options = update
                .get("configOptions")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|o| {
                            serde_json::from_value::<proto::ConfigOption>(o.clone()).ok()
                        })
                        .collect()
                })
                .unwrap_or_default();
            Mapped::Event(EventKind::ConfigOptions { options })
        }
        "current_mode_update" => {
            let mode = update
                .get("currentModeId")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            Mapped::Event(EventKind::ModeChanged { mode })
        }
        "usage_update" => {
            // Jauge contexte : {used, size} tokens (+ cost{amount,currency})
            let used = update.get("used").and_then(Value::as_u64).unwrap_or(0);
            let size = update.get("size").and_then(Value::as_u64).unwrap_or(0);
            if used == 0 && size == 0 {
                return Mapped::Ignore;
            }
            let cost = update
                .get("cost")
                .and_then(|c| c.get("amount"))
                .and_then(Value::as_f64);
            let currency = update
                .get("cost")
                .and_then(|c| c.get("currency"))
                .and_then(Value::as_str)
                .map(String::from);
            Mapped::Event(EventKind::UsageUpdate {
                used,
                size,
                cost,
                currency,
            })
        }
        "compaction_update" => {
            // Cycle de vie d'une compaction (capacité "compaction" annoncée
            // au session/new|load). Les états terminaux font un event ;
            // in_progress remonte un signal de progression (état
            // « compacting » visible, #525) sans rien journaliser —
            // « pending » reste ignoré (compaction pas encore démarrée).
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            match status {
                // Début d'une compaction native (claude compacte en
                // plein tour quand son auto-compact interne est armé —
                // #525) : surfacé comme état « compacting » côté
                // session, sinon la perte de contexte restait invisible.
                "in_progress" | "started" | "running" => Mapped::CompactionProgress,
                "completed" | "done" => Mapped::Compaction {
                    text: "context compacted".into(),
                    cancelled: false,
                    failed: false,
                },
                "failed" | "cancelled" | "canceled" | "error" => {
                    let err = update.get("error").and_then(Value::as_str).unwrap_or("");
                    let cancelled = matches!(status, "cancelled" | "canceled");
                    Mapped::Compaction {
                        text: if err.is_empty() {
                            format!("compact {status}")
                        } else {
                            format!("compact {status}: {err}")
                        },
                        cancelled,
                        failed: !cancelled,
                    }
                }
                _ => Mapped::Ignore,
            }
        }
        "notice" => {
            // Notice "live" de l'agent (progression, info transitoire).
            let text = update
                .get("message")
                .or_else(|| update.get("text"))
                .or_else(|| update.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if text.is_empty() {
                Mapped::Ignore
            } else {
                Mapped::Event(EventKind::System {
                    text,
                    code: None,
                    params: None,
                })
            }
        }
        "session_info_update" => Mapped::Ignore,
        "agent_activity" => Mapped::AgentActivity(
            update
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        ),
        "rate_limit_update" => Mapped::RateLimit(parse_rate_limit(update)),
        _ => Mapped::Ignore,
    }
}

/// Parse un `rate_limit_update` émis par l'adaptateur (champs déjà
/// structurés — l'adaptateur a extrait le JSON brut de l'agent).
fn parse_rate_limit(update: &Value) -> proto::RateLimitInfo {
    let windows = update
        .get("windows")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|w| proto::RateLimitWindow {
                    name: w
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    status: w
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    utilization: w.get("utilization").and_then(Value::as_f64).unwrap_or(0.0),
                    resets_at: w.get("resetsAt").and_then(Value::as_u64),
                })
                .collect()
        })
        .unwrap_or_default();
    proto::RateLimitInfo {
        status: update
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        rate_limit_type: update
            .get("rateLimitType")
            .and_then(Value::as_str)
            .map(String::from),
        resets_at: update.get("resetsAt").and_then(Value::as_u64),
        windows,
        is_using_overage: update.get("isUsingOverage").and_then(Value::as_bool),
        overage_status: update
            .get("overageStatus")
            .and_then(Value::as_str)
            .map(String::from),
        overage_disabled_reason: update
            .get("overageDisabledReason")
            .and_then(Value::as_str)
            .map(String::from),
        overage_balance_micros: update
            .get("overageBalanceMicros")
            .and_then(Value::as_i64)
            .or_else(|| {
                update
                    .get("overageBalanceMicros")
                    .and_then(Value::as_u64)
                    .and_then(|u| i64::try_from(u).ok())
            }),
    }
}

fn extract_text(content: &Value) -> String {
    // content: {type:"text", text:"..."} ou tableau de blocs
    if let Some(t) = content.get("text").and_then(Value::as_str) {
        return t.to_string();
    }
    if let Some(arr) = content.as_array() {
        return arr
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
    }
    String::new()
}

/// Extrait le texte et les diffs du champ `content` d'un tool_call.
fn extract_content(content: Option<&Value>) -> (String, Option<String>) {
    let mut text = String::new();
    let mut diffs = Vec::new();
    if let Some(v) = content {
        let arr: Vec<&Value> = match v.as_array() {
            Some(a) => a.iter().collect(),
            None => vec![v],
        };
        for item in arr {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "content" => {
                    if let Some(inner) = item.get("content") {
                        text.push_str(&extract_text(inner));
                    }
                }
                "diff" => {
                    let path = item.get("path").and_then(Value::as_str).unwrap_or("");
                    let new = item.get("newText").and_then(Value::as_str).unwrap_or("");
                    diffs.push(format!("--- {path}\n{new}"));
                }
                "terminal" => {
                    let id = item.get("terminalId").and_then(Value::as_str).unwrap_or("");
                    text.push_str(&format!("[terminal {id}]"));
                }
                _ => {
                    // blocs texte directs
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
            }
        }
    }
    (
        text,
        if diffs.is_empty() {
            None
        } else {
            Some(diffs.join("\n"))
        },
    )
}

fn map_status(s: Option<&str>) -> ToolStatus {
    match s.unwrap_or("") {
        "completed" => ToolStatus::Done,
        "failed" => ToolStatus::Failed,
        "in_progress" => ToolStatus::Running,
        _ => ToolStatus::Pending,
    }
}

// ---------------------------------------------------------------------------
// Permission / elicitation : parse des requêtes agent -> client
// ---------------------------------------------------------------------------

pub struct PermissionReq {
    pub title: String,
    pub options: Vec<PermOption>,
    pub kind: String,
    pub call_id: Option<String>,
    pub detail: Option<String>,
}

/// Tronque une chaîne pour l'affichage dans le détail d'une permission.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let c: String = s.chars().take(max).collect();
        format!("{c}…")
    }
}

/// Rend un rawInput ACP lisible : champ notable seul → la valeur brute ;
/// plusieurs champs → "clé: valeur" par ligne ; sinon JSON compacté.
fn fmt_detail(v: &Value) -> Option<String> {
    fmt_raw_input(v, 1500, 400, 800)
}

/// Même forme que `fmt_detail` mais bornes larges : le journal garde la
/// commande quasiment entière (les heredocs/scripts longs sont repliés
/// côté client, pas tronqués ici à 400 chars).
fn fmt_input(v: &Value) -> Option<String> {
    fmt_raw_input(v, 12_000, 12_000, 2000)
}

/// Rend un rawInput ACP lisible : champ notable seul → la valeur brute ;
/// plusieurs champs → "clé: valeur" par ligne ; sinon JSON compacté.
/// `single`/`field`/`json` = bornes de clip par forme.
fn fmt_raw_input(v: &Value, single: usize, field: usize, json: usize) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(clip(s, single)),
        Value::Object(m) => {
            const KEYS: [&str; 18] = [
                "command",
                "cmd",
                "file_path",
                "path",
                "file",
                "url",
                "uri",
                "query",
                "pattern",
                "regex",
                "description",
                "prompt",
                "question",
                "reason",
                "message",
                "content",
                "text",
                "code",
            ];
            let mut lines: Vec<(&str, String)> = Vec::new();
            for k in KEYS {
                if let Some(s) = m.get(k).and_then(Value::as_str) {
                    if !s.is_empty() {
                        lines.push((k, clip(s, field)));
                    }
                }
            }
            match lines.len() {
                0 => {
                    let js = serde_json::to_string(v).unwrap_or_default();
                    if js == "{}" {
                        None
                    } else {
                        Some(clip(&js, json))
                    }
                }
                1 => Some(lines[0].1.clone()),
                _ => Some(
                    lines
                        .iter()
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
            }
        }
        Value::Array(_) => {
            let js = serde_json::to_string(v).unwrap_or_default();
            if js == "[]" {
                None
            } else {
                Some(clip(&js, json))
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn parse_permission(params: &Value) -> PermissionReq {
    let tc = params.get("toolCall");
    let title = tc
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .or_else(|| params.get("title").and_then(Value::as_str))
        .unwrap_or("permission request")
        .to_string();
    let kind = tc
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let call_id = tc
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)
        .map(String::from);
    // Le "pourquoi" : rawInput (commande, paths, args) + locations + contenu.
    let mut parts: Vec<String> = Vec::new();
    let raw_input = tc
        .and_then(|t| t.get("rawInput"))
        .or_else(|| params.get("rawInput"));
    // rawInput.plan (ExitPlanMode…) : le plan EST la demande — le
    // publier en entier (borné) plutôt que dans le dump JSON tronqué,
    // et le retirer du rawInput générique pour ne pas le dupliquer.
    let mut detail_input = raw_input.cloned();
    if let Some(m) = detail_input.as_mut().and_then(Value::as_object_mut) {
        if let Some(plan) = m
            .remove("plan")
            .and_then(|p| p.as_str().map(str::to_string))
            .filter(|s| !s.trim().is_empty())
        {
            parts.push(clip(&plan, 12_000));
        }
    }
    if let Some(d) = detail_input.as_ref().and_then(fmt_detail) {
        parts.push(d);
    }
    if let Some(locs) = tc
        .and_then(|t| t.get("locations"))
        .and_then(Value::as_array)
    {
        let paths: Vec<&str> = locs
            .iter()
            .filter_map(|l| l.get("path").and_then(Value::as_str))
            .collect();
        if !paths.is_empty() {
            parts.push(paths.join("\n"));
        }
    }
    if let Some(content) = tc.and_then(|t| t.get("content")) {
        let (text, diff) = extract_content(Some(content));
        let mut s = text;
        if let Some(d) = diff {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(&d);
        }
        if !s.is_empty() {
            parts.push(clip(&s, 1500));
        }
    }
    let detail = parts.join("\n");
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|o| PermOption {
                    option_id: o
                        .get("optionId")
                        .or_else(|| o.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    name: o
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    kind: o
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    PermissionReq {
        title,
        options,
        kind,
        call_id,
        detail: if detail.is_empty() {
            None
        } else {
            Some(detail)
        },
    }
}

/// Résultat de permission sélectionnée -> réponse ACP.
pub fn permission_response(option_id: Option<&str>) -> Value {
    match option_id {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// Réponse à une elicitation : answer = contenu JSON, None = decline/cancel.
pub fn elicitation_response(answer: Option<&Value>) -> Value {
    match answer {
        Some(content) => json!({"action": "accept", "content": content}),
        None => json!({"action": "cancel"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_error_sans_data() {
        let e = json!({"code": -32601, "message": "Method not found"});
        assert_eq!(acp_error_string(&e), "Method not found");
    }

    #[test]
    fn acp_error_data_clair_et_borne() {
        let e = json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"message": "quota exceeded for this account"}
        });
        assert_eq!(
            acp_error_string(&e),
            "Internal error: quota exceeded for this account"
        );
        // Detail identique au message → pas de doublon.
        let e2 = json!({
            "code": -1,
            "message": "boom",
            "data": {"message": "boom"}
        });
        assert_eq!(acp_error_string(&e2), "boom");
        // data en string brute (pas d'objet message/details).
        let e3 = json!({
            "code": -1,
            "message": "Internal error",
            "data": "backend said no"
        });
        assert_eq!(acp_error_string(&e3), "Internal error: backend said no");
    }

    #[test]
    fn permission_rawinput_plan_devient_le_detail() {
        // ExitPlanMode : rawInput = {plan: "<markdown>"} — le détail de
        // la permission doit porter le plan (borné), pas le dump JSON.
        let plan = "# Plan\n\n1. étape un\n2. étape deux";
        let params = json!({
            "toolCall": {
                "toolCallId": "toolu_1",
                "title": "Exit Plan Mode",
                "kind": "switch_mode",
                "rawInput": {"plan": plan, "planFilePath": "/tmp/p.md"}
            },
            "options": []
        });
        let req = parse_permission(&params);
        let d = req.detail.unwrap();
        assert!(d.contains(plan), "detail: {d}");
        assert!(!d.contains("\\\"plan\\\""), "plan dupliqué en JSON: {d}");
        // Les autres champs du rawInput restent visibles.
        assert!(d.contains("planFilePath"));
    }

    #[test]
    fn acp_error_data_json_extrait_le_message_interne() {
        // Forme réelle codex-acp : data.message = JSON string
        // {"error":{"message":"The 'gpt-5.5' model is not supported…"}}.
        let inner = json!({
            "type": "error", "status": 400,
            "error": {"type": "invalid_request_error",
                      "message": "The 'gpt-5.5' model is not supported when using Codex with a ChatGPT account.",
                      "code": "model_not_found"}
        });
        let e = json!({
            "code": -32603,
            "message": "Internal error",
            "data": {"message": inner.to_string(), "codex_error_info": "other"}
        });
        let s = acp_error_string(&e);
        assert!(s.starts_with("Internal error: "));
        assert!(s.contains("gpt-5.5"));
        assert!(s.contains("not supported"));
        assert!(s.len() < 400);
    }
}

#[cfg(test)]
mod ratelimit_tests {
    use super::*;

    #[test]
    fn rate_limit_update_parsed() {
        let u = json!({
            "sessionUpdate": "rate_limit_update",
            "status": "allowed",
            "rateLimitType": "five_hour",
            "resetsAt": 1796645400u64,
            "isUsingOverage": false,
            "overageStatus": "rejected",
            "windows": [
                {"name":"five_hour","status":"allowed","utilization":0.05,"resetsAt":1796645400u64},
                {"name":"seven_day","status":"allowed","utilization":0.42}
            ]
        });
        match map_update(&u) {
            Mapped::RateLimit(info) => {
                assert_eq!(info.status, "allowed");
                assert_eq!(info.rate_limit_type.as_deref(), Some("five_hour"));
                assert_eq!(info.resets_at, Some(1796645400));
                assert_eq!(info.is_using_overage, Some(false));
                assert_eq!(info.overage_status.as_deref(), Some("rejected"));
                assert_eq!(info.windows.len(), 2);
                assert_eq!(info.windows[0].name, "five_hour");
                assert_eq!(info.windows[0].utilization, 0.05);
                assert_eq!(info.windows[1].resets_at, None);
            }
            _ => panic!("expected RateLimit"),
        }
    }

    #[test]
    fn rate_limit_update_minimal() {
        let u = json!({"sessionUpdate":"rate_limit_update","status":"rejected"});
        match map_update(&u) {
            Mapped::RateLimit(info) => {
                assert_eq!(info.status, "rejected");
                assert!(info.windows.is_empty());
                assert_eq!(info.resets_at, None);
            }
            _ => panic!("expected RateLimit"),
        }
    }
}
