//! Tests d'intégration acp-claude : le binary tourne contre un faux
//! `claude` (tests/fake_claude.py, scenario JSON) via ACPD_CLAUDE_BIN.
//! Couvre handshake, prompt streaming, tools, permissions, cancel,
//! configOptions, usage/compact updates, session/load replay et
//! races (permission en vol + prompt, stdin close, doublons).

use serde_json::{json, Value};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_claude.py");

struct Client {
    _child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    notes: Arc<Mutex<Vec<Value>>>,
    next_id: u64,
}

async fn start(scenario: Value) -> (Client, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let scen = dir.path().join("scenario.json");
    std::fs::write(&scen, scenario.to_string()).unwrap();
    let bin = env!("CARGO_BIN_EXE_acp-claude");
    let mut cmd = Command::new(bin);
    cmd.env("ACPD_CLAUDE_BIN", FAKE)
        .env("FAKE_SCENARIO", &scen)
        .env("FAKE_PIDFILE", dir.path().join("fake.pid"))
        .env("FAKE_DUMP", dir.path().join("dump.jsonl"))
        .env("HOME", dir.path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        // Hermétique : un DISABLE_AUTO_COMPACT/ACPD_AUTO_COMPACT
        // hérité de la machine de test ne doit pas fuiter dans
        // l'adaptateur (le cas « absent » du test env en dépend).
        .env_remove("DISABLE_AUTO_COMPACT")
        .env_remove("ACPD_AUTO_COMPACT")
        // Idem : un CLAUDE_CODE_DISABLE_1M_CONTEXT hérité de la
        // machine de test ne doit pas fausser les replis 1M.
        .env_remove("CLAUDE_CODE_DISABLE_1M_CONTEXT");
    // "_env": {"ACPD_*": "…"} — timings du fallback/watchdog par test.
    if let Some(env) = scenario.get("_env").and_then(Value::as_object) {
        for (k, v) in env {
            if let Some(vs) = v.as_str() {
                cmd.env(k, vs);
            }
        }
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn acp-claude");
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
                let _ = tx.send(v).await;
            }
        }
    });
    (
        Client {
            _child: child,
            stdin,
            rx,
            notes: Arc::new(Mutex::new(Vec::new())),
            next_id: 1,
        },
        dir,
    )
}

impl Client {
    async fn send(&mut self, msg: Value) {
        let mut l = msg.to_string();
        l.push('\n');
        self.stdin.write_all(l.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        match self.call_res(method, params).await {
            Ok(v) => v,
            Err(e) => panic!("RPC {method} error: {e}"),
        }
    }

    /// call() qui rend l'erreur RPC au lieu de paniquer.
    async fn call_res(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let v = self.recv(deadline).await;
            if v.get("id") == Some(&json!(id)) {
                return if let Some(e) = v.get("error") {
                    Err(e.clone())
                } else {
                    Ok(v.get("result").cloned().unwrap_or(Value::Null))
                };
            }
        }
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await;
    }

    /// Répond à une requête agent→client (permission, elicitation…).
    async fn respond_to(&mut self, req_id: &Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":req_id,"result":result}))
            .await;
    }

    async fn recv(&mut self, deadline: tokio::time::Instant) -> Value {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left.max(Duration::from_millis(1)), self.rx.recv()).await {
            Ok(Some(v)) => {
                // collecte les notifications pour assertions
                if v.get("method").is_some() {
                    self.notes.lock().unwrap().push(v.clone());
                }
                v
            }
            _ => panic!("timeout waiting acp message"),
        }
    }

    /// Attend une notification session/update du `sessionUpdate` donné.
    async fn wait_update(&mut self, kind: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            // d'abord le backlog collecté
            let found = self
                .notes
                .lock()
                .unwrap()
                .iter()
                .find_map(|n| update_of(n, kind).cloned());
            if let Some(u) = found {
                return u;
            }
            let v = self.recv(deadline).await;
            if v.get("method") == Some(&json!("session/update")) {
                if let Some(u) = update_of(&v, kind) {
                    return u.clone();
                }
            }
        }
    }

    /// wait_update restreint aux notes reçues APRÈS `seen` (index dans
    /// `notes`) et filtrées par `pred` — pour les enchaînements
    /// d'annonces config_option_update.
    async fn wait_update_scan(
        &mut self,
        kind: &str,
        seen: usize,
        pred: impl Fn(&Value) -> bool,
    ) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            {
                let notes = self.notes.lock().unwrap();
                for n in notes.iter().skip(seen) {
                    if let Some(u) = update_of(n, kind) {
                        if pred(u) {
                            return u.clone();
                        }
                    }
                }
            }
            let _ = self.recv(deadline).await;
        }
    }
}

fn update_of<'a>(n: &'a Value, kind: &str) -> Option<&'a Value> {
    let u = n.pointer("/params/update")?;
    if u.get("sessionUpdate").and_then(Value::as_str) == Some(kind) {
        Some(u)
    } else {
        None
    }
}

fn init_scenario(turns: Value) -> Value {
    json!({
        "init": {
            "commands": [
                {"name": "compact", "description": "Compact conversation", "argumentHint": ""},
                {"name": "review", "description": "Review", "argumentHint": ""}
            ],
            "models": [
                {"value": "default", "displayName": "Default", "resolvedModel": "claude-opus-9"},
                {"value": "haiku", "displayName": "Haiku", "resolvedModel": "claude-haiku-9"}
            ]
        },
        "turns": turns,
    })
}

async fn handshake(c: &mut Client) -> Value {
    c.call(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    )
    .await;
    c.call(
        "session/new",
        json!({"cwd":"/tmp","mcpServers":[],"capabilities":{"compaction":{}}}),
    )
    .await
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn handshake_exposes_modes_models_config() {
    let (mut c, _d) = start(init_scenario(json!([]))).await;
    let r = handshake(&mut c).await;
    assert!(r["sessionId"].as_str().unwrap().len() > 8);
    assert_eq!(r["modes"]["currentModeId"], "default");
    let modes: Vec<&str> = r["modes"]["availableModes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    for m in ["default", "acceptEdits", "plan", "bypassPermissions"] {
        assert!(modes.contains(&m), "missing mode {m}");
    }
    assert_eq!(r["models"]["currentModelId"], "default");
    let opts = r["configOptions"].as_array().unwrap();
    assert!(opts.iter().any(|o| o["id"] == "mode"));
    assert!(opts.iter().any(|o| o["id"] == "model"));
    // available_commands_update avec compact annoncé.
    let cmds = c.wait_update("available_commands_update").await;
    let names: Vec<&str> = cmds["availableCommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["name"].as_str())
        .collect();
    assert!(names.contains(&"compact"), "compact non annoncé: {names:?}");
}

#[tokio::test]
async fn prompt_streams_chunks_tools_usage() {
    let turn = json!([
        {"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}},
        {"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hmm"}}},
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}
        ],"usage":{"input_tokens":100,"output_tokens":10,"cache_read_input_tokens":50,"cache_creation_input_tokens":0}}},
        {"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"file.txt"}]}
        ]}},
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"done"}
        ],"usage":{"input_tokens":200,"output_tokens":20,"cache_read_input_tokens":50,"cache_creation_input_tokens":0}}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":200,"output_tokens":20,"cache_read_input_tokens":50,"cache_creation_input_tokens":0},
         "total_cost_usd":0.01,
         "modelUsage":{"claude":{"contextWindow":200000,"costUSD":0.01}}}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // prompt : on lit les updates jusqu'à la réponse.
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut resp = None;
    let mut saw_chunk = false;
    let mut saw_tool = false;
    let mut saw_tool_upd = false;
    let mut saw_usage = false;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
            continue;
        }
        if let Some(u) = v.pointer("/params/update") {
            match u["sessionUpdate"].as_str().unwrap_or("") {
                "agent_message_chunk" => saw_chunk = true,
                "tool_call" => {
                    saw_tool = true;
                    assert_eq!(u["toolCallId"], "toolu_1");
                    assert_eq!(u["title"], "$ ls");
                }
                "tool_call_update" => {
                    saw_tool_upd = true;
                    assert_eq!(u["status"], "completed");
                }
                "usage_update" => {
                    saw_usage = true;
                    assert!(u["used"].as_u64().unwrap() > 0);
                    assert_eq!(u["size"], 200000);
                    assert_eq!(u["cost"]["currency"], "USD");
                }
                _ => {}
            }
        }
    }
    let resp = resp.unwrap();
    assert_eq!(resp["result"]["stopReason"], "end_turn");
    assert!(saw_chunk && saw_tool && saw_tool_upd && saw_usage);
}

#[tokio::test]
async fn permission_roundtrip() {
    // Le tour : tool_use → control_request can_use_tool → (attend la
    // réponse ACP) → tool_result + result.
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_p","name":"Write","input":{"file_path":"/tmp/x","content":"hi"}}
        ]}},
        {"type":"control_request","request_id":"req_77","request":{
            "subtype":"can_use_tool","tool_name":"Write",
            "input":{"file_path":"/tmp/x","content":"hi"},
            "tool_use_id":"toolu_p"}},
        {"_perm_wait":"req_77"},
        {"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_p","is_error":false,"content":[{"type":"text","text":"ok"}]}
        ]}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"write"}]}}),
    )
    .await;
    // La permission arrive comme requête (avec id) — on la trouve en
    // lisant les messages.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut perm_id = None;
    while perm_id.is_none() {
        let v = c.recv(deadline).await;
        if v.get("method") == Some(&json!("session/request_permission")) {
            perm_id = v.get("id").cloned();
            // Vérifie le toolCall mappé.
            let tc = &v["params"]["toolCall"];
            assert_eq!(tc["toolCallId"], "toolu_p");
            assert_eq!(tc["kind"], "edit");
            assert!(tc["rawInput"]["file_path"] == "/tmp/x");
        }
    }
    c.respond_to(
        &perm_id.unwrap(),
        json!({"outcome":{"outcome":"selected","optionId":"allow"}}),
    )
    .await;
    // Le prompt doit se résoudre end_turn.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["stopReason"], "end_turn");
            break;
        }
    }
}

#[tokio::test]
async fn ask_user_question_elicitation_roundtrip() {
    // AskUserQuestion → elicitation/create (form) ; la réponse accept
    // est repliée en updatedInput.answers pour le control_response.
    let input = json!({"questions": [
        {"header":"Projet","question":"Type ?","multiSelect":false,
         "options":[{"label":"Mobile","description":"app"},{"label":"API"}]},
        {"header":"Fonctions","question":"Lesquelles ?","multiSelect":true,
         "options":[{"label":"Auth"},{"label":"Dashboard"}]}
    ]});
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_q","name":"AskUserQuestion","input":input}
        ]}},
        {"type":"control_request","request_id":"req_q","request":{
            "subtype":"can_use_tool","tool_name":"AskUserQuestion",
            "input":input,"tool_use_id":"toolu_q"}},
        {"_perm_wait":"req_q"},
        {"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_q","is_error":false,"content":[{"type":"text","text":"ok"}]}
        ]}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"plan"}]}}),
    )
    .await;
    // L'elicitation arrive comme requête agent→client.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut elicit_id = None;
    while elicit_id.is_none() {
        let v = c.recv(deadline).await;
        if v.get("method") == Some(&json!("elicitation/create")) {
            elicit_id = v.get("id").cloned();
            let p = &v["params"];
            assert_eq!(p["mode"], "form");
            assert_eq!(p["sessionId"], sid);
            let props = &p["requestedSchema"]["properties"];
            assert!(props["question_0"]["oneOf"].is_array());
            assert!(props["question_1"]["items"]["anyOf"].is_array());
            assert!(props["question_0_custom"].is_object());
        }
    }
    // Réponse formulaire : choix unique + multi + texte libre.
    c.respond_to(
        &elicit_id.unwrap(),
        json!({"action":"accept","content":{
            "question_0":"API",
            "question_1":["Auth","Dashboard"],
            "question_1_custom":"Redis, not Memcached"
        }}),
    )
    .await;
    // Le prompt se résout ; le control_response allow a porté les answers.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["stopReason"], "end_turn");
            break;
        }
    }
}

#[tokio::test]
async fn cancel_mid_turn() {
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"working"}]}},
        {"_sleep":0.3},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"cancelled",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["on_interrupt"] = json!([
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"cancelled",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"long"}]}}),
    )
    .await;
    // laisse le tour démarrer puis cancel.
    tokio::time::sleep(Duration::from_millis(100)).await;
    c.notify("session/cancel", json!({"sessionId":sid})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["stopReason"], "cancelled");
            break;
        }
    }
}

/// Résultat post-interrupt réel (claude 2.1.x) : terminal_reason
/// aborted_* mais subtype/is_error peuvent annoncer une erreur —
/// error_during_execution + is_error=true quand l'interrupt tombe
/// pendant le thinking (#424). Jamais compté en échec.
#[tokio::test]
async fn cancel_mid_turn_error_result_is_cancelled() {
    let aborted_result = json!({
        "type":"result","subtype":"error_during_execution","is_error":true,
        "terminal_reason":"aborted_streaming","stop_reason":null,
        "errors":["[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null"],
        "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0
    });
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"working"}]}},
        {"_sleep":0.3},
        aborted_result.clone()
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["on_interrupt"] = json!([aborted_result]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"long"}]}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Double stop : idempotent, le second interrupt est ignoré.
    c.notify("session/cancel", json!({"sessionId":sid})).await;
    c.notify("session/cancel", json!({"sessionId":sid})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            // Ok + stopReason cancelled — PAS une erreur JSON-RPC.
            assert_eq!(v["result"]["stopReason"], "cancelled");
            break;
        }
    }
}

/// Stop pendant une permission en attente : le deny interrupt dénonce
/// le control_request, claude avorte le tour → aborted_tools soldé en
/// cancelled, pas en échec.
#[tokio::test]
async fn cancel_during_permission_is_cancelled() {
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_c","name":"Write","input":{"file_path":"/tmp/x","content":"hi"}}
        ]}},
        {"type":"control_request","request_id":"req_c","request":{
            "subtype":"can_use_tool","tool_name":"Write",
            "input":{"file_path":"/tmp/x","content":"hi"},
            "tool_use_id":"toolu_c"}},
        {"_perm_wait":"req_c"},
        // Permission niée (interrupt) → claude avorte : result
        // aborted_tools, is_error possible — fin normale.
        {"type":"result","subtype":"error_during_execution","is_error":true,
         "terminal_reason":"aborted_tools","stop_reason":null,
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"write"}]}}),
    )
    .await;
    // La permission arrive — on NE répond PAS, on stoppe à la place.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("method") == Some(&json!("session/request_permission")) {
            break;
        }
    }
    c.notify("session/cancel", json!({"sessionId":sid})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["stopReason"], "cancelled");
            break;
        }
    }
}

/// Un vrai échec (terminal_reason api_error, pas aborted) reste une
/// erreur — le garde-fou abort n'avale pas les erreurs réelles.
#[tokio::test]
async fn api_error_result_still_fails() {
    let turn = json!([
        {"type":"result","subtype":"success","is_error":true,
         "terminal_reason":"api_error","stop_reason":"stop_sequence",
         "errors":["Failed to authenticate: OAuth session expired"],
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let res = c
        .call_res(
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
    let err = res.expect_err("api error must surface as RPC error");
    assert!(err["message"]
        .as_str()
        .unwrap()
        .contains("Failed to authenticate"));
}

/// Watchdog aux timings courts : un waiter resté orphelin émettrait
/// des notices « claude silent » en boucle — le test les guette.
fn silence_env() -> Value {
    json!({
        "ACPD_SILENCE_WARN_MS": "200",
        "ACPD_WATCHDOG_TICK_MS": "50"
    })
}

/// Garde-fou : après la résolution des prompts, aucune notice
/// « claude silent » ne doit partir même avec un watchdog à 50 ms.
async fn assert_no_silence_notice(c: &mut Client) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, c.rx.recv()).await {
            Ok(Some(v)) => {
                if let Some(u) = v.pointer("/params/update") {
                    if u["sessionUpdate"] == "notice"
                        && u["message"].as_str().unwrap_or("").contains("silent")
                    {
                        panic!("notice silencieuse avec prompt fantôme: {u}");
                    }
                }
            }
            _ => break,
        }
    }
}

fn err_result_429() -> Value {
    json!({
        "type":"result","subtype":"success","is_error":true,
        "stop_reason":"stop_sequence","terminal_reason":"api_error",
        "errors":["usage_limit_reached"],
        "api_error_type":"rate_limit_error","api_error_status":429,
        "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0
    })
}

/// #515 : un steer fusionné au tour qui meurt en erreur est listé
/// dans `user_message_uuids` du result — les DEUX prompts doivent
/// être soldés par CE result (même erreur), pas un seul FIFO et un
/// orphelin qui ferait tourner le watchdog « claude silent » en
/// boucle (142 syslines sur 2 jours en prod).
#[tokio::test]
async fn merged_steer_settles_with_turn_error_result() {
    let turn = json!([
        {"_sleep":0.3},
        // Le second message user est arrivé pendant le tour : le
        // faux claude le fusionne — son uuid rejoint ceux du tour.
        {"_merge_user": true},
        err_result_429()
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = silence_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // Second prompt parti pendant le sleep du tour 1 — steer fusionné.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    // Les DEUX prompts se soldent en erreur par le même result.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) {
            r1 = Some(v);
        } else if v.get("id") == Some(&json!(id2)) {
            r2 = Some(v);
        }
    }
    for (tag, r) in [("P1", r1), ("P2", r2)] {
        let e = r.unwrap()["error"]["message"].as_str().unwrap().to_string();
        assert!(e.contains("rate_limit_error"), "{tag}: {e}");
    }
    assert_no_silence_notice(&mut c).await;
}

/// #515 (revue) : un result uuid ne doit PAS consommer la fin de tour
/// armée d'un AUTRE tour. Tour 1 : end_turn puis result perdu (le trou
/// protocolaire que pending_ends répare) — sa grâce n'est pas échue.
/// Tour 2 part et finit par un result d'erreur AVANT l'échéance,
/// uuid=[P2] seulement. Si handle_result dépilait pending_ends tête
/// de liste, la fin de P1 serait volée : P1 ne pourrait plus jamais
/// être soldé par le fallback → hang. Il faut : P2 soldé par uuid,
/// P1 soldé par SON fallback end_turn.
#[tokio::test]
async fn newer_turn_result_preserves_older_pending_end() {
    let turn1 = json!([asst_end("one")]); // end_turn, JAMAIS de result
    let turn2 = json!([asst_end("two"), err_result_429()]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // P2 part pendant que la grâce de P1 court — son result (~55 ms)
    // arrive bien avant l'échéance du fallback (~200 ms).
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) {
            r1 = Some(v);
        } else if v.get("id") == Some(&json!(id2)) {
            r2 = Some(v);
        }
    }
    // P2 : result d'erreur de son propre tour (uuid exact).
    let e2 = r2.unwrap()["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(e2.contains("rate_limit_error"), "{e2}");
    // P1 : fallback end_turn — sa fin armée a survécu au result de P2.
    assert_eq!(r1.unwrap()["result"]["stopReason"], "end_turn");
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

/// #515 (revue) : la fin armée du tour RÉELLEMENT soldé doit être
/// consommée, pas seulement « la tête ou rien ». Tour 1 : end_turn
/// puis result perdu → sa grâce court. Tour 2 : end_turn puis result
/// uuid=[P2] → P2 soldé, SA fin armée doit être refermée par
/// corrélation uuid. P3 part pendant la grâce de P1 et réfléchit
/// longtemps : si la fin de P2 était restée orpheline dans
/// pending_ends, son échéance solderait P3 par fallback (end_turn
/// prématuré) — or P3 doit recevoir SON result (refusal).
#[tokio::test]
async fn settled_turn_end_does_not_fallback_next_prompt() {
    let turn1 = json!([asst_end("one")]); // end_turn, JAMAIS de result
    let turn2 = json!([asst_end("two"), ok_result_sr("max_tokens")]);
    let turn3 = json!([
        {"_sleep":0.5},
        asst_end("three"),
        ok_result_sr("refusal")
    ]);
    let mut scen = init_scenario(json!([turn1, turn2, turn3]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // P2 part pendant la grâce de P1 ; son result (~55 ms) solde P2
    // par uuid exact AVANT l'échéance du fallback de P1 (~200 ms).
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (mut r1, mut r2, mut r3) = (None, None, None);
    let mut id3 = None;
    // P3 part dès que P2 est soldé — sa réflexion (500 ms) dépasse
    // l'échéance qu'aurait eue la fin orpheline de P2.
    while r1.is_none() || r2.is_none() || r3.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) {
            r1 = Some(v);
        } else if v.get("id") == Some(&json!(id2)) {
            r2 = Some(v);
            if id3.is_none() {
                let i = c.next_id;
                c.next_id += 1;
                id3 = Some(i);
                c.send(
                    json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{
                    "sessionId":sid,"prompt":[{"type":"text","text":"three"}]}}),
                )
                .await;
            }
        } else if let Some(i) = id3 {
            if v.get("id") == Some(&json!(i)) {
                r3 = Some(v);
            }
        }
    }
    // P2 : son propre result (max_tokens), pas un fallback.
    assert_eq!(r2.unwrap()["result"]["stopReason"], "max_tokens");
    // P1 : fallback end_turn — sa fin armée a survécu aux deux results.
    assert_eq!(r1.unwrap()["result"]["stopReason"], "end_turn");
    // P3 : SON result (refusal) — une fin orpheline de P2 l'aurait
    // soldé par fallback end_turn à ~255 ms, bien avant ses 500 ms.
    assert_eq!(r3.unwrap()["result"]["stopReason"], "refusal");
    // Une seule notice de fallback : celle de P1.
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

/// #515 (revue) : CLI intermédiaire n'exposant que
/// `user_message_uuid` SINGULIER — il ne porte que le DERNIER message
/// fusionné. Sur un steer fusionné à un tour qui meurt en erreur, le
/// result ne liste que l'uuid du steer : l'adaptateur doit solder le
/// PRÉFIXE de la file jusqu'à lui (P1 puis P2) — sinon le prompt
/// principal resterait orphelin, pire que le FIFO historique.
#[tokio::test]
async fn singular_uuid_settles_merged_prefix_on_error() {
    let turn = json!([
        {"_sleep":0.3},
        {"_merge_user": true},
        err_result_429()
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["uuid_mode"] = json!("single");
    scen["_env"] = silence_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    // Le result singulier (uuid du steer) solde le préfixe : LES DEUX
    // prompts sont résolus — aucun hang, aucun orphelin.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) {
            r1 = Some(v);
        } else if v.get("id") == Some(&json!(id2)) {
            r2 = Some(v);
        }
    }
    for (tag, r) in [("P1", r1), ("P2", r2)] {
        let e = r.unwrap()["error"]["message"].as_str().unwrap().to_string();
        assert!(e.contains("rate_limit_error"), "{tag}: {e}");
    }
    assert_no_silence_notice(&mut c).await;
}

/// #515 (correction review) : un prompt ÉCRIT mais PAS encore
/// consommé par le tour (user_message_uuids ne le liste pas) ne doit
/// PAS être soldé par le result d'erreur du tour en cours — claude
/// lui fera son propre tour et son propre result. Sans cette
/// corrélation exacte, le drain global soldait aussi les prompts
/// simplement en file.
#[tokio::test]
async fn unconsumed_prompt_survives_turn_error_result() {
    let turn1 = json!([
        {"_sleep":0.3},
        err_result_429()
        // PAS de _merge_user : le second message n'est pas consommé.
    ]);
    // Le second prompt a son propre tour → son propre result.
    let turn2 = json!([ok_result()]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = silence_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    // P1 soldé en erreur par le result du tour 1 ; P2 survit et est
    // soldé par le result de SON tour — pas d'erreur parasite.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (mut r1, mut r2) = (None, None);
    while r1.is_none() || r2.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) {
            r1 = Some(v);
        } else if v.get("id") == Some(&json!(id2)) {
            r2 = Some(v);
        }
    }
    let e1 = r1.unwrap()["error"]["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(e1.contains("rate_limit_error"), "{e1}");
    assert_eq!(r2.unwrap()["result"]["stopReason"], "end_turn");
    assert_no_silence_notice(&mut c).await;
}

#[tokio::test]
async fn config_mode_model_via_config_option() {
    let (mut c, _d) = start(init_scenario(json!([]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    // set_mode legacy
    let m = c
        .call("session/set_mode", json!({"sessionId":sid,"modeId":"plan"}))
        .await;
    assert_eq!(m, json!({}));
    // set_model legacy
    c.call(
        "session/set_model",
        json!({"sessionId":sid,"modelId":"haiku"}),
    )
    .await;
    // set_config_option mode/model
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"mode","value":"acceptEdits"}),
    )
    .await;
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"model","value":"default"}),
    )
    .await;
    // current_mode_update pour plan puis acceptEdits.
    let u = c.wait_update("current_mode_update").await;
    // (le premier set_mode a déjà émis plan — on vérifie juste qu'une
    // announcement est arrivée)
    assert!(u["currentModeId"].is_string());
}

#[tokio::test]
async fn compact_manual_full_loop() {
    let turn = json!([
        {"type":"system","subtype":"status","status":"compacting"},
        {"type":"system","subtype":"compact_boundary","compact_metadata":{
            "trigger":"manual","pre_tokens":50000,"post_tokens":8000,"duration_ms":100}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":8000,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},
         "total_cost_usd":0.0,
         "modelUsage":{"claude":{"contextWindow":200000,"costUSD":0.0}}}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"/compact"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut saw_compact = false;
    let mut saw_usage_reduced = false;
    loop {
        let v = c.recv(deadline).await;
        if let Some(u) = v.pointer("/params/update") {
            match u["sessionUpdate"].as_str().unwrap_or("") {
                "compaction_update" => {
                    if u["status"] == "completed" {
                        saw_compact = true;
                    }
                }
                "usage_update" if u["used"].as_u64().unwrap_or(0) <= 8000 => {
                    saw_usage_reduced = true;
                }
                _ => {}
            }
        }
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(saw_compact, "compaction_update completed manquant");
    assert!(saw_usage_reduced, "usage_update réduit manquant");
}

#[tokio::test]
async fn usage_never_uses_turn_aggregate() {
    // #410 : result.usage est un AGRÉGAT des appels du tour — la
    // jauge ne doit refléter que le dernier snapshot par appel.
    // Turn 1 : snapshots 60k → 62k, result annonce 500k (> size).
    // Turn 2 : compact_boundary post=8k puis snapshot 9k, result 600k.
    let asst = |used_in: u64, used_cr: u64, text: &str| {
        json!({"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":text}
        ],"usage":{"input_tokens":used_in,"output_tokens":5,
            "cache_read_input_tokens":used_cr,"cache_creation_input_tokens":0}}})
    };
    let turn1 = json!([
        asst(1000, 59000, "a"),
        asst(2000, 60000, "b"),
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":500000,"output_tokens":10,
            "cache_read_input_tokens":0,"cache_creation_input_tokens":0},
         "total_cost_usd":0.5,
         "modelUsage":{"claude":{"contextWindow":200000,"costUSD":0.5}}}
    ]);
    let turn2 = json!([
        {"type":"system","subtype":"compact_boundary","compact_metadata":{
            "trigger":"auto","pre_tokens":62000,"post_tokens":8000,"duration_ms":10}},
        asst(1000, 8000, "c"),
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":600000,"output_tokens":10,
            "cache_read_input_tokens":0,"cache_creation_input_tokens":0},
         "total_cost_usd":1.0,
         "modelUsage":{"claude":{"contextWindow":200000,"costUSD":1.0}}}
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    // Toutes les usage_update notées, dans l'ordre.
    let useds: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["used"].as_u64())
        .collect();
    assert!(!useds.is_empty(), "aucune usage_update");
    // Jamais d'agrégat : rien au-dessus de la fenêtre, et les valeurs
    // agrégées 500k/600k sont absentes par construction du filtre.
    assert!(
        useds.iter().all(|&u| u <= 200_000),
        "used > contextWindow (agrégat ?) : {useds:?}"
    );
    // Le reset post-compaction (8k) a été émis…
    assert!(useds.contains(&8000), "reset compact manquant: {useds:?}");
    // …et la jauge finale = dernier snapshot du tour 2 (9k), pas
    // l'agrégat 600k.
    assert_eq!(*useds.last().unwrap(), 9000, "useds: {useds:?}");
}

// ---------------------------------------------------------------------------
// #508 : modelUsage est indexé PAR MODÈLE (principal + sous-agents +
// appels secondaires) — size doit suivre le modèle principal, pas la
// dernière entrée itérée (oscillation 200k↔1M en prod).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_follows_main_model_not_last_modelusage_entry() {
    // Reproduit l'oscillation réelle : le modèle principal (opus,
    // fenêtre 1M) cohabite dans modelUsage avec des sous-agents
    // 200k dont une clé trie APRÈS la sienne — l'ancienne boucle
    // « dernier gagne » retenait 200k au tour 1 et 1M au tour 2.
    // Le message sidechain (parent_tool_use_id) ne doit ni fixer
    // stream_model ni entrer dans `used`.
    let asst = |model: &str, sidechain: bool, input: u64, cache_read: u64, text: &str| {
        // parent_tool_use_id vit sur l'enveloppe, pas sur message.
        let mut e = json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":text}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":cache_read,
                "cache_creation_input_tokens":0}}});
        if sidechain {
            e["parent_tool_use_id"] = json!("toolu_sub");
        }
        e
    };
    let result = |cost: f64, mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":cost,"modelUsage":mu})
    };
    // system/init annonce le tier 1M : le repli pré-modelUsage est
    // déjà correct, et modelUsage confirme ensuite.
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-opus-9",
        "betas":["context-1m-2025-08-07"]});
    let turn1 = json!([
        init_evt,
        asst("claude-opus-9", false, 1000, 50000, "a"),
        asst("claude-haiku-9", true, 10, 1000, "sub"),
        result(
            0.1,
            json!({
            "claude-haiku-9":{"contextWindow":200000,"costUSD":0.01},
            "claude-opus-9":{"contextWindow":1000000,"costUSD":0.09},
            "claude-sonnet-9":{"contextWindow":200000,"costUSD":0.001}})
        )
    ]);
    let turn2 = json!([
        asst("claude-opus-9", false, 2000, 51000, "b"),
        result(
            0.2,
            json!({
            "claude-haiku-9":{"contextWindow":200000,"costUSD":0.01},
            "claude-opus-9":{"contextWindow":1000000,"costUSD":0.19}})
        )
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update").cloned())
        .collect();
    assert!(!updates.is_empty(), "aucune usage_update");
    // size stable à 1M sur les deux tours — jamais 200k.
    for u in &updates {
        assert_eq!(u["size"], 1000000, "size instable: {u}");
    }
    // used = snapshot du stream principal uniquement (51k puis 53k) ;
    // le sidechain (10+1000) n'apparaît nulle part.
    let useds: Vec<u64> = updates.iter().filter_map(|u| u["used"].as_u64()).collect();
    assert!(
        useds.iter().all(|&u| u == 51000 || u == 53000),
        "used contaminé par le sidechain: {useds:?}"
    );
}

#[tokio::test]
async fn usage_size_fallback_respects_1m_beta() {
    // Avant le premier modelUsage : system/init `betas` annonce le
    // tier long-contexte → le repli suit le modèle du stream
    // (opus/sonnet = 1M, haiku = 200k même avec le tier). Sans beta
    // ou modèle inconnu, jamais 1M.
    let asst = |model: &str, input: u64, cache_read: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":cache_read,
                "cache_creation_input_tokens":0}}})
    };
    let init_evt = |betas: Value, model: &str| {
        json!({"type":"system","subtype":"init","session_id":"native-1",
            "permissionMode":"default","model":model,"betas":betas})
    };
    let result = json!({"type":"result","subtype":"success","is_error":false,
        "stop_reason":"end_turn",
        "usage":{"input_tokens":1,"output_tokens":1},
        "total_cost_usd":0.0,"modelUsage":{}});
    let turn1 = json!([
        init_evt(json!(["context-1m-2025-08-07"]), "claude-opus-9"),
        asst("claude-opus-9", 100, 1000),
        result.clone()
    ]);
    // Même session, modèle haiku : le tier ne s'applique pas.
    let turn2 = json!([
        init_evt(json!([]), "claude-haiku-9"),
        asst("claude-haiku-9", 50, 500),
        result.clone()
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // Tour 1 (opus + tier) : 1M sur les deux émissions (snapshot +
    // result). Tour 2 (haiku) : 200k — le tier ne s'y applique pas.
    assert_eq!(sizes.len(), 4, "sizes: {sizes:?}");
    assert!(
        sizes[..2].iter().all(|&s| s == 1_000_000),
        "repli 1M attendu avec beta context-1m: {sizes:?}"
    );
    assert!(
        sizes[2..].iter().all(|&s| s == 200_000),
        "haiku ne doit jamais afficher 1M: {sizes:?}"
    );
}

// ---------------------------------------------------------------------------
// #538 : un result dont modelUsage ne contient QUE des sous-agents (pas
// d'entrée du modèle principal) ne doit JAMAIS régresser la fenêtre
// apprise — c'est l'oscillation 200k↔1M observée en prod (jauge à 177 %).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_survives_subagent_only_modelusage() {
    let asst = |model: &str, sidechain: bool, input: u64, cache_read: u64| {
        let mut e = json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":cache_read,
                "cache_creation_input_tokens":0}}});
        if sidechain {
            e["parent_tool_use_id"] = json!("toolu_sub");
        }
        e
    };
    let result = |mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,"modelUsage":mu})
    };
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-opus-9",
        "betas":["context-1m-2025-08-07"]});
    // Tour 1 : principal opus (1M) + sous-agent haiku — preuve forte.
    let turn1 = json!([
        init_evt,
        asst("claude-opus-9", false, 1000, 50000),
        result(json!({
            "claude-opus-9":{"contextWindow":1000000},
            "claude-haiku-9":{"contextWindow":200000}}))
    ]);
    // Tour 2 : modelUsage SANS entrée du principal — uniquement le
    // sous-agent haiku. L'ancien repli « max de la map » écrivait
    // 200k par-dessus le 1M appris → oscillation.
    let turn2 = json!([
        asst("claude-opus-9", false, 2000, 51000),
        asst("claude-haiku-9", true, 10, 1000),
        result(json!({"claude-haiku-9":{"contextWindow":200000}}))
    ]);
    // Tour 3 : snapshot usage tout à zéro (frame parasite) puis result
    // sans modelUsage — ne doit émettre ni used=0 ni changer la taille.
    let mut zero_usage = asst("claude-opus-9", false, 0, 0);
    zero_usage["message"]["usage"] = json!({
        "input_tokens":0,"output_tokens":0,
        "cache_read_input_tokens":0,"cache_creation_input_tokens":0});
    let turn3 = json!([zero_usage, result(json!({}))]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2, turn3]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;
    send_prompt(&mut c, &sid, "three").await;

    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update").cloned())
        .collect();
    assert!(!updates.is_empty(), "aucune usage_update");
    for u in &updates {
        assert_eq!(u["size"], 1000000, "taille régressée: {u}");
        assert!(u["used"].as_u64().unwrap_or(0) > 0, "used=0 parasite: {u}");
    }
}

// #538 (revue) : principal sur lane décorée `[…​[1m]` + sous-agent de
// MÊME base canonique en lane nue — un modelUsage ne contenant que
// l'entrée nue ne doit pas prouver 200k et régresser le 1M appris.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_ignores_nude_lane_subagent_when_main_is_decorated() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = |mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,"modelUsage":mu})
    };
    // system/init.model = forme RÉSOLUE (même namespace que les clés
    // modelUsage) : décorée ici, comme les clés du tour 1.
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-opus-9[1m]",
        "betas":["context-1m-2025-08-07"]});
    // Tour 1 : le principal tourne la lane 1M — sa clé modelUsage est
    // la forme décorée `claude-opus-9[1m]` (resolvedModel identique).
    let turn1 = json!([
        init_evt,
        asst("claude-opus-9", 1000),
        result(json!({
            "claude-opus-9[1m]":{"contextWindow":1000000,
                "canonicalModel":"claude-opus-9"},
            "claude-haiku-9":{"contextWindow":200000}}))
    ]);
    // Tour 2 : modelUsage SANS l'entrée principale — uniquement un
    // sous-agent épinglé au même modèle de base hors lane 1M. La clé
    // nue `claude-opus-9` matcherait stream_model ET canonicalModel :
    // elle doit être rejetée comme preuve (lane incompatible).
    let turn2 = json!([
        asst("claude-opus-9", 2000),
        result(json!({
            "claude-opus-9":{"contextWindow":200000,
                "canonicalModel":"claude-opus-9"}}))
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["init"]["models"] = json!([
        {"value":"default","displayName":"Default",
            "resolvedModel":"claude-opus-9[1m]"},
        {"value":"haiku","displayName":"Haiku",
            "resolvedModel":"claude-haiku-9"}
    ]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update").cloned())
        .collect();
    assert!(!updates.is_empty(), "aucune usage_update");
    for u in &updates {
        assert_eq!(u["size"], 1000000, "fenêtre régressée par la lane nue: {u}");
    }
}

// #538 (revue round 4) : le SÉLECTEUR peut être décoré (`fable[1m]`
// via extra_models/set_model, absent du catalogue initialize) alors
// que la forme RÉSOLUE — system/init.model et les clés modelUsage —
// reste nue (comportement réel constaté : la décoration [1m] des
// clés dépend du preset, pas du sélecteur). La lane doit suivre la
// forme résolue : la clé nue principale prouve 1M, la clé décorée
// d'un sous-agent est rejetée.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_lane_follows_resolved_form_not_selector() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = |mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,"modelUsage":mu})
    };
    // init.model = forme résolue NUE (clés modelUsage nues aussi),
    // alors que le sélecteur demandé sera `fable[1m]`.
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-fable-5",
        "betas":["context-1m-2025-08-07"]});
    // Tour 1 : principal = clé NUE `claude-fable-5` à 1M ; le sous-agent
    // décoré `claude-fable-5[1m]` à 200k doit être rejeté (lane nue).
    let turn1 = json!([
        init_evt,
        asst("claude-fable-5", 1000),
        result(json!({
            "claude-fable-5":{"contextWindow":1000000,
                "canonicalModel":"claude-fable-5"},
            "claude-fable-5[1m]":{"contextWindow":200000,
                "canonicalModel":"claude-fable-5"}}))
    ]);
    // Tour 2 : modelUsage SANS l'entrée principale — uniquement la clé
    // décorée du sous-agent. Elle ne doit rien prouver.
    let turn2 = json!([
        asst("claude-fable-5", 2000),
        result(json!({
            "claude-fable-5[1m]":{"contextWindow":200000,
                "canonicalModel":"claude-fable-5"}}))
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    // Sélecteur décoré absent du catalogue initialize (extra_models) —
    // il ne doit PAS imposer la lane [1m] aux clés.
    c.call(
        "session/set_model",
        json!({"sessionId":sid,"modelId":"fable[1m]"}),
    )
    .await;

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // Le 1er snapshot du tour 1 ignore le repli (claude-fable-5 est
    // dans la table mesurée 1M, #579 — sans beta requis) ;
    // modelUsage confirme ensuite : 1M partout — jamais les 200k de
    // la lane décorée.
    assert_eq!(
        sizes,
        vec![1_000_000, 1_000_000, 1_000_000, 1_000_000],
        "séquence de tailles inattendue: {sizes:?}"
    );
    // ... et le sélecteur demandé reste annoncé tel quel : i.model
    // est le currentValue persisté par le démon (respawn/reconcile) —
    // il ne doit JAMAIS être réécrit en forme résolue nue (#538 r7).
    let model_value = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "config_option_update"))
        .filter_map(|u| {
            u["configOptions"]
                .as_array()?
                .iter()
                .find(|o| o["id"] == "model")?
                .get("currentValue")?
                .as_str()
                .map(str::to_string)
        })
        .next_back();
    assert_eq!(
        model_value.as_deref(),
        Some("fable[1m]"),
        "currentValue modèle ne doit pas être réécrit en forme résolue"
    );
}

#[tokio::test]
async fn usage_size_resets_on_model_switch() {
    // La fenêtre apprise appartient à l'ancien modèle : un
    // session/set_model doit la réinitialiser (repli modèle+beta) jusqu'à
    // la prochaine preuve modelUsage — sinon la jauge garde la fenêtre
    // de l'ancien modèle (#538).
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = |mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,"modelUsage":mu})
    };
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-opus-9",
        "betas":["context-1m-2025-08-07"]});
    let turn1 = json!([
        init_evt,
        asst("claude-opus-9", 1000),
        result(json!({"claude-opus-9":{"contextWindow":1000000}}))
    ]);
    // Tour 2 après bascule sur haiku : preuve forte 200k.
    let turn2 = json!([
        asst("claude-haiku-9", 500),
        result(json!({"claude-haiku-9":{"contextWindow":200000}}))
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    // Bascule modèle : l'alias « haiku » résout claude-haiku-9.
    c.call(
        "session/set_model",
        json!({"sessionId":sid,"modelId":"haiku"}),
    )
    .await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // Séquence EXACTE attendue : chaque tour émet le snapshot assistant
    // puis la ré-émission du result — [1M, 1M] avant set_model puis
    // [200k, 200k] après. Sans le reset, le snapshot du tour 2 lirait
    // encore l'ancienne fenêtre → [1M, 1M, 1M, 200k] fautif.
    assert_eq!(
        sizes,
        vec![1_000_000, 1_000_000, 200_000, 200_000],
        "séquence de tailles inattendue: {sizes:?}"
    );
}

// #538 (revue round 5) : la bascule de modèle peut aussi arriver par
// une RE-INIT vers un id hors catalogue (full id, variante, /model
// interne) — pas seulement par session/set_model. Le reset doit
// jouer sur le changement de system/init.model, et le resolvedModel
// de l'ANCIEN alias catalogue ne doit plus servir de candidat :
// sinon l'entrée modelUsage de l'ancien modèle (sous-agent opus)
// ré-apprendrait la fenêtre périmée.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_resets_on_uncatalogued_model_reinit() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = |mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,"modelUsage":mu})
    };
    let init_evt = |model: &str| {
        json!({"type":"system","subtype":"init","session_id":"native-1",
            "permissionMode":"default","model":model,
            "betas":["context-1m-2025-08-07"]})
    };
    // Tour 1 : opus (catalogué via alias default) apprend 1M.
    let turn1 = json!([
        init_evt("claude-opus-9"),
        asst("claude-opus-9", 1000),
        result(json!({"claude-opus-9":{"contextWindow":1000000}}))
    ]);
    // Tour 2 : RE-INIT vers un full id haiku ABSENT du catalogue —
    // i.model reste « default » (resolved claude-opus-9, périmé) ;
    // modelUsage ne contient que l'entrée de l'ancien modèle (sous-
    // agent opus). Sans reset ni exclusion du resolved périmé, la
    // fenêtre 1M serait ré-apprise.
    let turn2 = json!([
        init_evt("claude-haiku-4-5-20251001"),
        asst("claude-haiku-4-5-20251001", 500),
        result(json!({"claude-opus-9":{"contextWindow":1000000}}))
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // [1M, 1M] tour 1 ; tour 2 : repli haiku 200k — jamais le 1M de
    // l'ancien modèle.
    assert_eq!(
        sizes,
        vec![1_000_000, 1_000_000, 200_000, 200_000],
        "séquence de tailles inattendue: {sizes:?}"
    );
}

// #538 (revue round 6) : même scénario que ci-dessus mais le modèle
// initial est un FULL ID sélectionné (valeur resolved_extras /
// extra_models, pas l'alias catalogue) — i.model appartient alors au
// namespace des ids résolus et ne doit pas rester un candidat périmé
// après la re-init hors catalogue : il est réaligné sur
// system/init.model.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_resets_on_reinit_after_full_id_model() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = |mu: Value| {
        json!({"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,"modelUsage":mu})
    };
    let init_evt = |model: &str| {
        json!({"type":"system","subtype":"init","session_id":"native-1",
            "permissionMode":"default","model":model,
            "betas":["context-1m-2025-08-07"]})
    };
    // Tour 1 : full id `claude-opus-9-x1` (hors catalogue) — sa clé
    // modelUsage homonyme prouve 1M.
    let turn1 = json!([
        init_evt("claude-opus-9-x1"),
        asst("claude-opus-9-x1", 1000),
        result(json!({"claude-opus-9-x1":{"contextWindow":1000000}}))
    ]);
    // Tour 2 : re-init vers un autre id hors catalogue ; modelUsage ne
    // contient que l'entrée de l'ANCIEN modèle (sous-agent). Si i.model
    // restait `claude-opus-9-x1`, la clé exacte ré-apprendrait 1M.
    let turn2 = json!([
        init_evt("claude-haiku-4-5-20251001"),
        asst("claude-haiku-4-5-20251001", 500),
        result(json!({"claude-opus-9-x1":{"contextWindow":1000000}}))
    ]);
    let (mut c, _d) = start(init_scenario(json!([turn1, turn2]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    // Sélection par full id (chemin resolved_extras / extra_models).
    c.call(
        "session/set_model",
        json!({"sessionId":sid,"modelId":"claude-opus-9-x1"}),
    )
    .await;

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    assert_eq!(
        sizes,
        vec![1_000_000, 1_000_000, 200_000, 200_000],
        "séquence de tailles inattendue: {sizes:?}"
    );
}

// ---------------------------------------------------------------------------
// #579 : vérité terrain CLI 2.1.x — modelUsage.contextWindow mesure
// 1M pour toute la génération 5.x (et opus 4.7/4.8) SANS beta, 200k
// pour 4.6 et antérieures. Le repli suit cette table ; le beta
// `context-1m` ne sert plus qu'aux modèles hors table.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_fallback_uses_measured_window_table() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = json!({"type":"result","subtype":"success","is_error":false,
        "stop_reason":"end_turn",
        "usage":{"input_tokens":1,"output_tokens":1},
        "total_cost_usd":0.0,"modelUsage":{}});
    let init_evt = |model: &str| {
        json!({"type":"system","subtype":"init","session_id":"native-1",
            "permissionMode":"default","model":model})
    };
    // Re-init vers un autre modèle à chaque tour : isole le repli
    // (usage_size + plancher réinitialisés, modelUsage vide).
    let turns = json!([
        [
            init_evt("claude-opus-5-6"),
            asst("claude-opus-5-6", 100),
            result.clone()
        ],
        [
            init_evt("claude-haiku-5-5"),
            asst("claude-haiku-5-5", 100),
            result.clone()
        ],
        [
            init_evt("claude-opus-4-6"),
            asst("claude-opus-4-6", 100),
            result.clone()
        ]
    ]);
    let (mut c, _d) = start(init_scenario(turns)).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;
    send_prompt(&mut c, &sid, "three").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // Chaque tour émet le snapshot assistant puis la ré-émission du
    // result : 1M pour les modèles 5.x (opus ET haiku — plus de
    // 200k pour haiku), 200k pour opus 4.6. Aucun beta dans les init.
    assert_eq!(
        sizes,
        vec![1_000_000, 1_000_000, 1_000_000, 1_000_000, 200_000, 200_000],
        "repli table mesurée incorrect: {sizes:?}"
    );
}

// #579 revue : la lane `[1m]` explicite (`claude-opus-4-6[1m]`,
// `claude-sonnet-4-6[1m]` — documentée Claude Code) est une lane 1M
// même sur la génération 4.6 dont la forme NUE mesure 200k. La
// décoration est un choix de lane, pas un modèle : le repli doit
// l'honorer avant la table 200k des 4.x.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_fallback_honors_explicit_1m_lane() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = json!({"type":"result","subtype":"success","is_error":false,
        "stop_reason":"end_turn",
        "usage":{"input_tokens":1,"output_tokens":1},
        "total_cost_usd":0.0,"modelUsage":{}});
    let init_evt = |model: &str| {
        json!({"type":"system","subtype":"init","session_id":"native-1",
            "permissionMode":"default","model":model})
    };
    // Re-init vers une autre lane 4.6 à chaque tour (opus puis
    // sonnet) : isole le repli, modelUsage vide → pré-modelUsage.
    // COMBINAISON RÉALISTE : system/init porte la forme résolue
    // DÉCORÉE (`claude-*-4-6[1m]`) mais message.model rapporte la
    // forme NUE — la décoration vit dans les formes résolues, pas
    // dans le stream (#579 revue).
    let turns = json!([
        [
            init_evt("claude-opus-4-6[1m]"),
            asst("claude-opus-4-6", 100),
            result.clone()
        ],
        [
            init_evt("claude-sonnet-4-6[1m]"),
            asst("claude-sonnet-4-6", 100),
            result.clone()
        ]
    ]);
    let (mut c, _d) = start(init_scenario(turns)).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // Sans beta ni modelUsage : la décoration `[1m]` seule doit
    // donner 1M — jamais les 200k de la lane nue 4.6.
    assert_eq!(
        sizes,
        vec![1_000_000, 1_000_000, 1_000_000, 1_000_000],
        "lane [1m] non honorée: {sizes:?}"
    );
}

// #579 revue r3 : `CLAUDE_CODE_DISABLE_1M_CONTEXT=1` force la
// fenêtre effective à 200k pour TOUT — modèles 5.x/4.7+ natifs 1M ET
// lanes `[1m]` (modelUsage.contextWindow le confirmera à 200k).
// Le repli pré-modelUsage doit suivre la fenêtre effective, pas la
// nominale — sinon la jauge et le seuil d'auto-compact sont calibrés
// ~900k sur un budget de 200k.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_fallback_respects_disable_1m_context_env() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let result = json!({"type":"result","subtype":"success","is_error":false,
        "stop_reason":"end_turn",
        "usage":{"input_tokens":1,"output_tokens":1},
        "total_cost_usd":0.0,"modelUsage":{}});
    let init_evt = |model: &str| {
        json!({"type":"system","subtype":"init","session_id":"native-1",
            "permissionMode":"default","model":model})
    };
    // Tour 1 : modèle 5.x natif 1M ; tour 2 : lane [1m] 4.6 (init
    // décoré + stream nu). modelUsage vide → repli seul.
    let turns = json!([
        [
            init_evt("claude-opus-5-6"),
            asst("claude-opus-5-6", 100),
            result.clone()
        ],
        [
            init_evt("claude-opus-4-6[1m]"),
            asst("claude-opus-4-6", 100),
            result.clone()
        ]
    ]);
    let mut scen = init_scenario(turns);
    scen["_env"] = json!({"CLAUDE_CODE_DISABLE_1M_CONTEXT": "1"});
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;
    send_prompt(&mut c, &sid, "two").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // 200k partout : ni la table 5.x ni la lane [1m] ne doivent
    // remonter 1M quand le réglage est actif.
    assert_eq!(
        sizes,
        vec![200_000, 200_000, 200_000, 200_000],
        "CLAUDE_CODE_DISABLE_1M_CONTEXT non honoré: {sizes:?}"
    );
}

// #579 : invariant auto-guérissant — `used` est une borne inférieure
// de la fenêtre. Si la découverte sous-estime (ici : table 200k pour
// opus-4-6 alors que l'usage atteint 250k/300k, et modelUsage
// confirme même un cw=200k), size est clampe à l'usage observé :
// la jauge ne peut plus afficher used > size.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_floor_clamps_underestimated_window() {
    let asst = |model: &str, input: u64, cache_read: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":cache_read,
                "cache_creation_input_tokens":0}}})
    };
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-opus-4-6"});
    let turn = json!([
        init_evt,
        asst("claude-opus-4-6", 100000, 150000),   // used = 250k > fenêtre 200k
        asst("claude-opus-4-6", 150000, 150000),   // used = 300k
        {"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,
            "modelUsage":{"claude-opus-4-6":{"contextWindow":200000}}}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;

    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update").cloned())
        .collect();
    assert!(updates.len() >= 3, "usage_update manquantes: {updates:?}");
    // Jamais used > size : le plancher monte avec l'usage.
    for u in &updates {
        let used = u["used"].as_u64().unwrap();
        let size = u["size"].as_u64().unwrap();
        assert!(
            size >= used,
            "jauge impossible used={used} size={size}: {u}"
        );
    }
    // Snapshot 250k → size clampe à 250k ; snapshot 300k → 300k ;
    // ré-émission du result (context_used=300k) → 300k.
    assert_eq!(updates[0]["size"], 250_000, "{updates:?}");
    assert_eq!(updates[1]["size"], 300_000, "{updates:?}");
    assert_eq!(
        *updates.last().unwrap().get("size").unwrap(),
        json!(300_000)
    );
}

// #579 : modelUsage contradictoire — une entrée exact-key du modèle
// principal (1M) cohabite avec une entrée canonicalModel-only d'une
// lane secondaire (200k). L'ancienne règle « preuves consensus »
// rendait None à jamais ; la clé exacte du candidat prioritaire
// tranche.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_size_contradictory_proofs_exact_key_wins() {
    let asst = |model: &str, input: u64| {
        json!({"type":"assistant","message":{"role":"assistant","model":model,
            "content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":input,"output_tokens":5,
                "cache_read_input_tokens":1000,
                "cache_creation_input_tokens":0}}})
    };
    let init_evt = json!({"type":"system","subtype":"init","session_id":"native-1",
        "permissionMode":"default","model":"claude-opus-9"});
    let turn = json!([
        init_evt,
        asst("claude-opus-9", 1000),
        {"type":"result","subtype":"success","is_error":false,
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1},
            "total_cost_usd":0.0,
            "modelUsage":{
                "claude-opus-9":{"contextWindow":1000000,
                    "canonicalModel":"claude-opus-9"},
                "claude-opus-9-lane-b":{"contextWindow":200000,
                    "canonicalModel":"claude-opus-9"}}}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    send_prompt(&mut c, &sid, "one").await;

    let sizes: Vec<u64> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "usage_update"))
        .filter_map(|u| u["size"].as_u64())
        .collect();
    // Sans beta : le repli pour claude-opus-9 (inconnu) est 200k —
    // le snapshot l'affiche ; la clé exacte modelUsage doit apprendre
    // 1M à la fin du tour (avant : preuves contradictoires → None →
    // 200k pour toujours).
    assert_eq!(
        sizes,
        vec![200_000, 1_000_000],
        "clé exacte n'a pas départagé: {sizes:?}"
    );
}

#[tokio::test]
async fn load_replays_transcript_in_order() {
    let (mut c, dir) = start(init_scenario(json!([]))).await;
    // Transcript factice dans le HOME isolé.
    let proj = dir.path().join(".claude/projects/-tmp");
    std::fs::create_dir_all(&proj).unwrap();
    let sid = "sess-replay-1";
    let mut f = std::fs::File::create(proj.join(format!("{sid}.jsonl"))).unwrap();
    let entries = [
        json!({"type":"user","sessionId":sid,"cwd":"/tmp","message":{"role":"user","content":[{"type":"text","text":"first question"}]}}),
        json!({"type":"assistant","sessionId":sid,"message":{"role":"assistant","content":[{"type":"text","text":"first answer"}]}}),
        json!({"type":"user","sessionId":sid,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"res"}]}]}}),
    ];
    for e in &entries {
        writeln!(f, "{e}").unwrap();
    }
    drop(f);

    // Les updates de replay arrivent AVANT la réponse session/load.
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/load","params":{
        "sessionId":sid,"cwd":"/tmp","mcpServers":[]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut order = Vec::new();
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["sessionId"], sid);
            break;
        }
        if let Some(u) = v.pointer("/params/update") {
            order.push(u["sessionUpdate"].as_str().unwrap_or("").to_string());
        }
    }
    // user_message_chunk puis agent_message_chunk puis tool_call_update.
    let pos = |k: &str| order.iter().position(|x| x == k);
    assert!(pos("user_message_chunk").is_some());
    assert!(pos("agent_message_chunk").is_some());
    assert!(pos("tool_call_update").is_some());
    assert!(
        pos("user_message_chunk").unwrap() < pos("agent_message_chunk").unwrap()
            && pos("agent_message_chunk").unwrap() < pos("tool_call_update").unwrap(),
        "ordre replay incorrect: {order:?}"
    );
    // load d'une session inexistante → erreur (fallback session/new côté démon).
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/load","params":{
        "sessionId":"nope","cwd":"/tmp","mcpServers":[]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id2)) {
            assert!(v.get("error").is_some());
            break;
        }
    }
}

#[tokio::test]
async fn session_list_and_rename() {
    let (mut c, dir) = start(init_scenario(json!([]))).await;
    // une session native factice
    let proj = dir.path().join(".claude/projects/-tmp");
    std::fs::create_dir_all(&proj).unwrap();
    let mut f = std::fs::File::create(proj.join("native-9.jsonl")).unwrap();
    writeln!(
        f,
        "{}",
        json!({"type":"user","sessionId":"native-9","cwd":"/tmp","message":{"role":"user","content":[{"type":"text","text":"list me"}]}})
    )
    .unwrap();
    drop(f);
    let r = c.call("session/list", json!({})).await;
    let sessions = r["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|s| s["sessionId"] == "native-9"));
    assert_eq!(sessions[0]["title"], "list me");
    // rename best-effort
    let rr = c
        .call(
            "session/rename",
            json!({"sessionId":"native-9","title":"Mon titre"}),
        )
        .await;
    assert_eq!(rr, json!({}));
}

#[tokio::test]
async fn prompt_during_open_permission_is_queued() {
    // Race : un 2e prompt arrive pendant qu'une permission est en vol —
    // claude le met en file, on répond permission puis les deux
    // results arrivent dans l'ordre.
    let turn1 = json!([
        {"type":"control_request","request_id":"req_50","request":{
            "subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf /"},"tool_use_id":"t1"}},
        {"_perm_wait":"req_50"},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let turn2 = json!([
        {"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"second"}]}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let scen = init_scenario(json!([turn1, turn2]));
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // prompt 1
    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // prompt 2 pendant que la permission est ouverte
    tokio::time::sleep(Duration::from_millis(150)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;
    // attendre la permission puis allow
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut perm_id = None;
    while perm_id.is_none() {
        let v = c.recv(deadline).await;
        if v.get("method") == Some(&json!("session/request_permission")) {
            perm_id = v.get("id").cloned();
        }
    }
    c.respond_to(
        &perm_id.unwrap(),
        json!({"outcome":{"outcome":"selected","optionId":"reject"}}),
    )
    .await;
    // les deux prompts se résolvent (ordre FIFO des results).
    let mut done = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while done.len() < 2 {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) || v.get("id") == Some(&json!(id2)) {
            done.push(v["id"].clone());
        }
    }
    done.sort_by_key(|v| v.as_u64().unwrap());
    assert_eq!(done, vec![json!(id1), json!(id2)]);
}

#[tokio::test]
async fn duplicate_new_and_stdin_close() {
    let (mut c, _d) = start(init_scenario(json!([]))).await;
    let r1 = handshake(&mut c).await;
    let r2 = c
        .call("session/new", json!({"cwd":"/tmp","mcpServers":[]}))
        .await;
    assert_ne!(r1["sessionId"], r2["sessionId"]);
    // fermeture stdin → le process adaptateur doit mourir proprement.
    drop(c.stdin);
    drop(c.rx);
    let mut child = c._child;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("acp-claude ne sort pas à la fermeture stdin")
        .unwrap();
    // mort = n'importe quel statut (success ou non) — l'essentiel est qu'il a fini.
    let _ = status;
}

/// Envoie un session/prompt et rend la réponse JSON-RPC complète
/// (result OU error) — pour les tours qui échouent.
async fn send_prompt(c: &mut Client, sid: &str, text: &str) -> Value {
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":text}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            return v;
        }
    }
}

#[tokio::test]
async fn result_failures_have_honest_messages_and_keep_session() {
    // #380 : les combos `result` en échec doivent produire un message
    // explicite — jamais le nu « claude result success » — et ne pas
    // tuer le process claude : le prompt suivant répond normalement.
    let turns = json!([
        // 1. subtype=success + is_error : tour clos sur erreur
        //    (auth ici — forme réelle observée headless).
        [
            {"type":"result","subtype":"success","is_error":true,
             "stop_reason":"stop_sequence","terminal_reason":"api_error",
             "num_turns":1,"duration_ms":200,
             "result":"Failed to authenticate: OAuth session expired and could not be refreshed",
             "api_error_status":null,
             "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
        ],
        // 2. error_max_turns avec errors[] rempli.
        [
            {"type":"result","subtype":"error_max_turns","is_error":true,
             "stop_reason":"max_turn_requests","num_turns":50,
             "errors":["Reached maximum number of turns (50)"],
             "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
        ],
        // 3. error_during_execution + champs api_error_* (surcharge).
        [
            {"type":"result","subtype":"error_during_execution","is_error":true,
             "terminal_reason":"api_error","num_turns":2,
             "api_error_type":"overloaded_error","api_error_status":529,
             "api_error_code":"overloaded","result":"",
             "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
        ],
        // 4. cancel → stopReason cancelled, pas une erreur.
        [
            {"type":"result","subtype":"success","is_error":false,
             "stop_reason":"cancelled","num_turns":1,
             "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
        ]
    ]);
    let mut scen = init_scenario(turns);
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // 1. success + is_error → erreur explicite, contexte complet.
    let v = send_prompt(&mut c, &sid, "one").await;
    let msg = v["error"]["message"].as_str().unwrap_or("").to_string();
    assert!(msg.contains("despite success subtype"), "{msg}");
    assert!(msg.contains("Failed to authenticate"), "{msg}");
    assert!(msg.contains("terminal_reason=api_error"), "{msg}");
    assert!(msg.contains("turns=1"), "{msg}");
    assert!(!msg.contains("claude result success"), "{msg}");

    // 2. error_max_turns → errors[] jointes + stop_reason.
    let v = send_prompt(&mut c, &sid, "two").await;
    let msg = v["error"]["message"].as_str().unwrap_or("").to_string();
    assert!(msg.contains("Reached maximum number of turns"), "{msg}");
    assert!(msg.contains("error_max_turns"), "{msg}");
    assert!(msg.contains("stop_reason=max_turn_requests"), "{msg}");

    // 3. error_during_execution → champs api_error_* exposés.
    let v = send_prompt(&mut c, &sid, "three").await;
    let msg = v["error"]["message"].as_str().unwrap_or("").to_string();
    assert!(msg.contains("type=overloaded_error"), "{msg}");
    assert!(msg.contains("http=529"), "{msg}");
    assert!(msg.contains("error_during_execution"), "{msg}");

    // 4. cancelled → succès côté ACP, la session vit toujours.
    let v = send_prompt(&mut c, &sid, "four").await;
    assert_eq!(v["result"]["stopReason"], "cancelled");
}

#[tokio::test]
async fn ctrl_init_failure_kills_claude_no_orphan() {
    // ctrl initialize en échec → session/new erreur ET le process
    // claude est tué (pas d'orphelin attendant stdin).
    let scen = json!({"init_error": true, "turns": []});
    let (mut c, dir) = start(scen).await;
    c.call("initialize", json!({"protocolVersion":1})).await;
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{
        "cwd":"/tmp","mcpServers":[]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert!(v.get("error").is_some(), "session/new aurait dû échouer");
            break;
        }
    }
    // Le pid du fake claude est mort.
    let pidfile = dir.path().join("fake.pid");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut pid: Option<i32> = None;
    while pid.is_none() {
        if let Ok(s) = std::fs::read_to_string(&pidfile) {
            pid = s.trim().parse().ok();
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("fake.pid jamais écrit");
        }
    }
    // kill(pid, 0) → erreur = process mort ; EPERM = vivant.
    let alive = unsafe { libc::kill(pid.unwrap(), 0) } == 0;
    assert!(
        !alive,
        "claude orphelin : pid {} encore vivant",
        pid.unwrap()
    );
}

// ---------------------------------------------------------------------------
// thought_level : niveau d'effort par-modèle (supportedEffortLevels).
// ---------------------------------------------------------------------------

/// Scénario avec capacités d'effort par modèle : default/haiku en
/// ont (niveaux DIFFÉRENTS), old non.
fn effort_scenario() -> Value {
    let mut s = init_scenario(json!([]));
    s["init"]["models"] = json!([
        {"value":"default","displayName":"Default","resolvedModel":"claude-opus-9",
         "supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"]},
        {"value":"haiku","displayName":"Haiku","resolvedModel":"claude-haiku-9",
         "supportsEffort":true,"supportedEffortLevels":["low","medium","high"]},
        {"value":"old","displayName":"Old","resolvedModel":"claude-old-1",
         "supportsEffort":false}
    ]);
    s["default_effort"] = json!("medium");
    s
}

/// Extrait l'option thought_level d'une liste de configOptions.
fn thought_level_opt(opts: &Value) -> Option<&Value> {
    opts.as_array()?
        .iter()
        .find(|o| o["id"] == "thought_level" || o["category"] == "thought_level")
}

fn opt_values(opt: &Value) -> Vec<String> {
    opt["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["value"].as_str().map(String::from))
        .collect()
}

#[tokio::test]
async fn thought_level_exposed_with_per_model_levels() {
    let (mut c, _d) = start(effort_scenario()).await;
    let r = handshake(&mut c).await;
    let opt =
        thought_level_opt(&r["configOptions"]).expect("thought_level absent des configOptions");
    // Niveaux du modèle COURANT (default), pas une liste globale.
    assert_eq!(
        opt_values(opt),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    // currentValue = niveau résolu rapporté par get_settings.
    assert_eq!(opt["currentValue"], "medium");
    // mode/model toujours présents (pas de régression).
    assert!(r["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["id"] == "model"));
}

#[tokio::test]
async fn thought_level_set_model_reemits_options() {
    let (mut c, dir) = start(effort_scenario()).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // Set effort → apply_flag_settings côté claude + annonce.
    let seen = c.notes.lock().unwrap().len();
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"thought_level","value":"high"}),
    )
    .await;
    let u = c
        .wait_update_scan("config_option_update", seen, |u| {
            thought_level_opt(&u["configOptions"])
                .map(|o| o["currentValue"] == "high")
                .unwrap_or(false)
        })
        .await;
    let opt = thought_level_opt(&u["configOptions"]).expect("thought_level perdu");
    assert_eq!(opt["currentValue"], "high");
    // Le fake a bien reçu apply_flag_settings effortLevel=high.
    let dump = std::fs::read_to_string(dir.path().join("dump.jsonl")).unwrap_or_default();
    assert!(
        dump.contains("\"effortLevel\": \"high\"") || dump.contains("\"effortLevel\":\"high\""),
        "{dump}"
    );

    // Changement de modèle → options re-émises avec LES niveaux du
    // nouveau modèle (haiku n'a pas xhigh/max). `seen` AVANT l'appel :
    // l'update précède la réponse RPC et est déjà dans notes au retour.
    let seen = c.notes.lock().unwrap().len();
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"model","value":"haiku"}),
    )
    .await;
    // Il peut y avoir plusieurs config_option_update (model announce
    // puis refresh effort) — on attend celle dont thought_level a les
    // options haiku.
    let u = c
        .wait_update_scan("config_option_update", seen, |u| {
            thought_level_opt(&u["configOptions"])
                .map(|o| opt_values(o) == vec!["low", "medium", "high"])
                .unwrap_or(false)
        })
        .await;
    let opt = thought_level_opt(&u["configOptions"]).unwrap();
    // L'effort session (high) est toujours valide pour haiku.
    assert_eq!(opt["currentValue"], "high");
}

#[tokio::test]
async fn thought_level_rejects_bad_values_and_unsupported_models() {
    let (mut c, _d) = start(effort_scenario()).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // Valeur hors liste → refus local explicite (apply_flag_settings
    // répondrait success même pour du bruit — la garde est ici).
    let e = c
        .call_res(
            "session/set_config_option",
            json!({"sessionId":sid,"configId":"thought_level","value":"ludicrous"}),
        )
        .await
        .expect_err("valeur invalide acceptée");
    assert!(
        e["message"].as_str().unwrap_or("").contains("ludicrous"),
        "{e}"
    );

    // Modèle sans support effort → l'option disparaît et le set est refusé.
    let seen = c.notes.lock().unwrap().len();
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"model","value":"old"}),
    )
    .await;
    c.wait_update_scan("config_option_update", seen, |u| {
        thought_level_opt(&u["configOptions"]).is_none()
    })
    .await;
    let e = c
        .call_res(
            "session/set_config_option",
            json!({"sessionId":sid,"configId":"thought_level","value":"high"}),
        )
        .await
        .expect_err("effort accepté sur modèle sans support");
    assert!(
        e["message"]
            .as_str()
            .unwrap_or("")
            .contains("does not support"),
        "{e}"
    );
}

#[tokio::test]
async fn thought_level_backend_error_propagates() {
    let mut scen = effort_scenario();
    scen["effort_reject"] = json!(true);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    let e = c
        .call_res(
            "session/set_config_option",
            json!({"sessionId":sid,"configId":"thought_level","value":"high"}),
        )
        .await
        .expect_err("refus backend non propagé");
    assert!(
        e["message"]
            .as_str()
            .unwrap_or("")
            .contains("effort rejected"),
        "{e}"
    );
    // currentValue inchangé (medium) — pas d'annonce menteuse.
}

#[tokio::test]
async fn thought_level_absent_without_effort_capability() {
    // Régression : modèles sans champs effort → pas d'option, et
    // get_settings n'est même pas interrogé (fake ne répondrait pas
    // mais le test vérifie surtout l'absence d'option).
    let (mut c, _d) = start(init_scenario(json!([]))).await;
    let r = handshake(&mut c).await;
    assert!(thought_level_opt(&r["configOptions"]).is_none());
    assert_eq!(
        r["configOptions"].as_array().unwrap().len(),
        2,
        "configOptions devrait rester mode+model"
    );
}

#[tokio::test]
async fn rate_limit_event_becomes_structured_update() {
    // #460 : le rate_limit_event claude ne doit plus partir en notice
    // JSON brute — l'adaptateur émet un rate_limit_update structuré.
    let rl = |status: &str, util: f64| {
        json!({
            "type":"rate_limit_event",
            "rate_limit_info":{
                "isUsingOverage":false,
                "overageDisabledReason":"org_level_disabled",
                "overageStatus":"rejected",
                "rateLimitType":"five_hour",
                "resetsAt":1796645400u64,
                "status":status,
                "unifiedWindows":{
                    "five_hour":{"resetsAt":1796645400u64,"status":status,"utilization":util},
                    "seven_day":{"resetsAt":1797000000u64,"status":"allowed","utilization":0.42}
                }
            }
        })
    };
    let turn = json!([
        rl("allowed", 0.05),
        rl("rejected", 1.0),
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut updates = Vec::new();
    let mut resp = None;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
            continue;
        }
        if let Some(u) = v.pointer("/params/update") {
            updates.push(u.clone());
        }
    }
    let rl_updates: Vec<&Value> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "rate_limit_update")
        .collect();
    assert_eq!(rl_updates.len(), 2, "updates: {updates:?}");
    let u = rl_updates[0];
    assert_eq!(u["status"], "allowed");
    assert_eq!(u["rateLimitType"], "five_hour");
    assert_eq!(u["resetsAt"], 1796645400u64);
    assert_eq!(u["overageStatus"], "rejected");
    assert_eq!(u["windows"].as_array().unwrap().len(), 2);
    let five = u["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "five_hour")
        .unwrap();
    assert_eq!(five["utilization"].as_f64().unwrap(), 0.05);
    assert_eq!(five["resetsAt"], 1796645400u64);
    assert_eq!(rl_updates[1]["status"], "rejected");
    // Aucune notice avec le JSON brut.
    assert!(
        !updates.iter().any(|u| {
            u["sessionUpdate"] == "notice"
                && u["message"].as_str().unwrap_or("").contains("rate limit")
        }),
        "notice brute interdite: {updates:?}"
    );
}

#[tokio::test]
async fn rate_limit_event_without_unified_windows() {
    // #460 revue : certaines auth (API key, Bedrock, Vertex) ou
    // versions n'envoient pas unifiedWindows — le top-level porte
    // alors status/utilization/resetsAt, qui doivent être propagés
    // dans la fenêtre synthétique au lieu d'un utilization 0.0.
    let turn = json!([
        {"type":"rate_limit_event",
         "rate_limit_info":{
            "status":"rejected",
            "rateLimitType":"five_hour",
            "resetsAt":1796645400u64,
            "utilization":0.97,
            "isUsingOverage":false,
            "overageStatus":"rejected"
         }},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut updates = Vec::new();
    let mut resp = None;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
            continue;
        }
        if let Some(u) = v.pointer("/params/update") {
            updates.push(u.clone());
        }
    }
    let rl = updates
        .iter()
        .find(|u| u["sessionUpdate"] == "rate_limit_update")
        .expect("rate_limit_update attendu");
    assert_eq!(rl["status"], "rejected");
    let wins = rl["windows"].as_array().unwrap();
    assert_eq!(wins.len(), 1, "{wins:?}");
    assert_eq!(wins[0]["name"], "five_hour");
    assert_eq!(wins[0]["status"], "rejected");
    assert_eq!(wins[0]["utilization"].as_f64().unwrap(), 0.97);
    assert_eq!(wins[0]["resetsAt"], 1796645400u64);
}

#[tokio::test]
async fn rate_limit_event_partial_unified_windows() {
    // #460 revue round 4 : unifiedWindows présent mais entrées sans
    // status (vieilles versions) et fenêtre rateLimitType absente —
    // les champs top-level, autoritaires pour la fenêtre nommée,
    // doivent compléter l'entrée existante ou la synthétiser.
    let ev = |info: Value| json!({"type":"rate_limit_event","rate_limit_info":info});
    let turn = json!([
        // five_hour sans status ; seven_day (rateLimitType) ABSENTE
        // d'unifiedWindows → synthétisée depuis le top-level.
        ev(json!({
            "status":"rejected",
            "rateLimitType":"seven_day",
            "resetsAt":1797000000u64,
            "utilization":0.91,
            "unifiedWindows":{
                "five_hour":{"resetsAt":1796645400u64,"utilization":0.99}
            }
        })),
        // seven_day présente mais sans status ni utilization →
        // complétée par le top-level ; five_hour garde ses valeurs.
        ev(json!({
            "status":"allowed_warning",
            "rateLimitType":"seven_day",
            "resetsAt":1797000000u64,
            "utilization":0.55,
            "unifiedWindows":{
                "five_hour":{"status":"allowed","utilization":0.30,"resetsAt":1796645400u64},
                "seven_day":{"resetsAt":1797000000u64}
            }
        })),
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut updates = Vec::new();
    let mut resp = None;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
            continue;
        }
        if let Some(u) = v.pointer("/params/update") {
            updates.push(u.clone());
        }
    }
    let rl: Vec<&Value> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "rate_limit_update")
        .collect();
    assert_eq!(rl.len(), 2, "updates: {updates:?}");

    // Event 1 : five_hour brute (status vide) + seven_day synthétisée.
    let w1 = rl[0]["windows"].as_array().unwrap();
    assert_eq!(w1.len(), 2, "{w1:?}");
    let five1 = w1.iter().find(|w| w["name"] == "five_hour").unwrap();
    assert_eq!(five1["status"], "");
    assert_eq!(five1["utilization"].as_f64().unwrap(), 0.99);
    let seven1 = w1.iter().find(|w| w["name"] == "seven_day").unwrap();
    assert_eq!(seven1["status"], "rejected");
    assert_eq!(seven1["utilization"].as_f64().unwrap(), 0.91);
    assert_eq!(seven1["resetsAt"], 1797000000u64);

    // Event 2 : seven_day complétée par le top-level, five_hour intacte.
    let w2 = rl[1]["windows"].as_array().unwrap();
    let five2 = w2.iter().find(|w| w["name"] == "five_hour").unwrap();
    assert_eq!(five2["status"], "allowed");
    assert_eq!(five2["utilization"].as_f64().unwrap(), 0.30);
    let seven2 = w2.iter().find(|w| w["name"] == "seven_day").unwrap();
    assert_eq!(seven2["status"], "allowed_warning");
    assert_eq!(seven2["utilization"].as_f64().unwrap(), 0.55);
    assert_eq!(seven2["resetsAt"], 1797000000u64);
}

// ---------------------------------------------------------------------------
// #470 — fallback de completion : end_turn visible mais `result` jamais
// émis en amont (anthropics/claude-code#30333, #1920, #39700).
// ---------------------------------------------------------------------------

/// Message assistant de fin de tour (stop_reason terminal).
fn asst_end(text: &str) -> Value {
    json!({"type":"assistant","message":{"role":"assistant","content":[
        {"type":"text","text":text}
    ],"stop_reason":"end_turn"}})
}

fn ok_result() -> Value {
    json!({"type":"result","subtype":"success","is_error":false,
           "stop_reason":"end_turn",
           "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0})
}

/// `result` success avec un stop_reason choisi — permet de distinguer
/// quelle résolution (result vs fallback) a soldé quel prompt.
fn ok_result_sr(stop: &str) -> Value {
    json!({"type":"result","subtype":"success","is_error":false,
           "stop_reason":stop,
           "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0})
}

/// `result` cancelled — réponse typique d'un interrupt abouti.
fn cancelled_result() -> Value {
    json!({"type":"result","subtype":"success","is_error":false,
           "stop_reason":"cancelled",
           "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0})
}

/// Timings courts pour les tests de fallback/watchdog.
fn fast_env() -> Value {
    json!({
        "ACPD_RESULT_GRACE_MS": "200",
        "ACPD_LATE_RESULT_TTL_MS": "5000",
        "ACPD_SILENCE_WARN_MS": "400",
        "ACPD_WATCHDOG_TICK_MS": "50",
        "ACPD_CANCEL_GRACE_MS": "400",
    })
}

/// Notices « result missing » collectées (fallback end_turn).
fn fallback_notices(c: &Client) -> Vec<String> {
    c.notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "notice"))
        .filter_map(|u| u["message"].as_str().map(String::from))
        .filter(|m| m.contains("result missing"))
        .collect()
}

#[tokio::test]
async fn end_turn_without_result_resolves_via_fallback() {
    // Tour 1 : end_turn puis JAMAIS de result (le bug upstream).
    // Tour 2 : result normal — la session doit rester pleinement
    // fonctionnelle après un fallback.
    let mut scen = init_scenario(json!([
        [asst_end("done")],
        [asst_end("second"), ok_result()],
    ]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    let v = send_prompt(&mut c, &sid, "two").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    // Exactement UN fallback tracé — le 2e tour est passé par le
    // result normal (pending_end armé → pop nominal, pas de crédit
    // absorbé à tort).
    let notices = fallback_notices(&c);
    assert_eq!(notices.len(), 1, "notices: {notices:?}");
    assert!(notices[0].contains("end_turn fallback"), "{notices:?}");
}

#[tokio::test]
async fn sidechain_and_replay_end_turn_do_not_fallback() {
    // end_turn sur une frame isReplay et sur une sidechain (Task /
    // background subagent, parent_tool_use_id) ne doit JAMAIS armer
    // le fallback du prompt principal — sinon on résoudrait le tour
    // principal sur la foi d'un sous-agent.
    let turn = json!([
        {"type":"assistant","isReplay":true,"parent_tool_use_id":null,
         "message":{"role":"assistant","content":[{"type":"text","text":"old"}],
                    "stop_reason":"end_turn"}},
        {"type":"assistant","parent_tool_use_id":"toolu_task",
         "message":{"role":"assistant","content":[{"type":"text","text":"sub"}],
                    "stop_reason":"end_turn"}},
        // Le silence dépasse la grâce : si l'un des deux end_turn
        // ci-dessus avait armé le fallback, le prompt serait déjà
        // résolu + notice émise.
        {"_sleep":0.5},
        asst_end("main"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    assert!(
        fallback_notices(&c).is_empty(),
        "fallback indu par sidechain/replay: {:?}",
        fallback_notices(&c)
    );
}

#[tokio::test]
async fn late_result_after_fallback_does_not_settle_next_prompt() {
    // Tour 1 : end_turn, puis result EN RETARD (après la grâce de
    // 200 ms — le fake dort 600 ms). Le fallback résout P1 et pose un
    // crédit de late-result.
    // P2 est envoyé pendant que le fake dort encore dans le script du
    // tour 1 : son waiter est déjà en file quand le result tardif
    // arrive — il NE DOIT PAS être soldé par ce result (FIFO).
    // Le tour 2 n'émet son chunk distinctif qu'après : si P2 était
    // résolu à tort par le result tardif, sa réponse précéderait le
    // chunk — le test le détecte.
    let turn1 = json!([
        asst_end("one"),
        {"_sleep":0.6},
        ok_result(),
    ]);
    let turn2 = json!([
        {"_sleep":0.4},
        {"type":"stream_event","event":{"type":"content_block_delta",
            "delta":{"type":"text_delta","text":"P2MARK"}}},
        asst_end("two"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v1 = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v1["result"]["stopReason"], "end_turn");

    // P2 part pendant le sleep du tour 1 (result tardif à ~600 ms).
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut saw_mark = false;
    let mut resp2 = None;
    while resp2.is_none() {
        let v = c.recv(deadline).await;
        if let Some(u) = v.pointer("/params/update") {
            if u["sessionUpdate"] == "agent_message_chunk"
                && u.pointer("/content/text").and_then(Value::as_str) == Some("P2MARK")
            {
                saw_mark = true;
            }
        }
        if v.get("id") == Some(&json!(id2)) {
            resp2 = Some(v);
        }
    }
    assert!(
        saw_mark,
        "P2 résolu avant son contenu — le result tardif de P1 a été attribué à P2"
    );
    assert_eq!(resp2.unwrap()["result"]["stopReason"], "end_turn");
    assert_eq!(fallback_notices(&c).len(), 1);
}

#[tokio::test]
async fn concurrent_prompts_keep_fifo_with_fallback() {
    // Steer : P2 part pendant que P1 est encore dans sa grâce. Le
    // tour 2 émet end_turn + result(max_tokens) — le result solde P1
    // (FIFO, le plus vieux waiter) et P2 est soldé par SON fallback
    // en end_turn. Les stopReason distincts prouvent l'attribution
    // sans tri tautologique des ids.
    // uuid_echo=false : simule un CLI < 2.1.259 sans
    // user_message_uuids — seul le repli FIFO dégradé est testé ici
    // (avec écho uuid, le result du tour 2 solderait P2, pas P1).
    let turn1 = json!([asst_end("one")]); // end_turn, pas de result
    let turn2 = json!([asst_end("two"), ok_result_sr("max_tokens")]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["uuid_echo"] = json!(false);
    let mut env = fast_env();
    // Grâce large : le result du tour 2 doit arriver bien avant
    // l'échéance du fallback de P1 pour garantir l'ordre voulu.
    env["ACPD_RESULT_GRACE_MS"] = json!("400");
    scen["_env"] = env;
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // P2 pendant la grâce de P1 (end_turn émis, result jamais venu).
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let mut stops = std::collections::HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while stops.len() < 2 {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) || v.get("id") == Some(&json!(id2)) {
            let stop = v["result"]["stopReason"]
                .as_str()
                .unwrap_or("?")
                .to_string();
            stops.insert(v["id"].as_u64().unwrap(), stop);
        }
    }
    // P1 soldé par le result du tour 2 (FIFO) → stop_reason max_tokens ;
    // P2 soldé par son propre fallback end_turn.
    assert_eq!(stops[&id1], "max_tokens", "FIFO: {stops:?}");
    assert_eq!(stops[&id2], "end_turn", "FIFO: {stops:?}");
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

/// Collecte les updates `agent_activity` (valeur de `active`) jusqu'à
/// en avoir `n` — elles arrivent APRÈS la résolution du prompt
/// (activité hors prompt), d'où l'attente dédiée.
async fn wait_activities(c: &mut Client, n: usize) -> Vec<bool> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let found: Vec<bool> = c
            .notes
            .lock()
            .unwrap()
            .iter()
            .filter_map(|note| update_of(note, "agent_activity"))
            .filter_map(|u| u["active"].as_bool())
            .collect();
        if found.len() >= n {
            return found;
        }
        let _ = c.recv(deadline).await;
    }
}

fn bg_asst(text: &str) -> Value {
    json!({"type":"assistant","parent_tool_use_id":"toolu_task",
           "message":{"role":"assistant","content":[{"type":"text","text":text}]}})
}

#[tokio::test]
async fn background_frames_after_result_emit_agent_activity() {
    // #585 — reproduit s-b8776125 : le `result` solde le
    // session/prompt (waiter résolu → idle côté démon) puis claude
    // continue à produire des frames SANS prompt en vol — sidechain
    // d'un sous-agent Task, tool_result, puis un tour autonome
    // (task-notification). L'adaptateur doit émettre
    // `agent_activity` active:true puis active:false pour que le
    // démon affiche « working » pendant ce travail.
    let turn = json!([
        asst_end("main done"),
        ok_result(),
        // Sidechain du sous-agent : toujours actif après le result.
        bg_asst("sub thinking"),
        {"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_sub",
             "content":[{"type":"text","text":"ok"}]}
        ]}},
        // Fin du tour autonome — aucun waiter en file.
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
    // Dédup : un seul épisode signalé — pas de 3e update en plus.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let all: Vec<bool> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|note| update_of(note, "agent_activity"))
        .filter_map(|u| u["active"].as_bool())
        .collect();
    assert_eq!(all, vec![true, false], "agent_activity en double: {all:?}");
    assert!(fallback_notices(&c).is_empty());
}

#[tokio::test]
async fn sidechain_tool_in_flight_at_result_arms_agent_activity() {
    // #652 review r2 : le tool_use de la sidechain est émis PENDANT
    // le tour principal — ses frames ont été ignorées par
    // note_bg_activity (waiter encore présent) et le long outil ne
    // produit RIEN avant son tool_result. Sans suivi dédié, la
    // session restait « idle » pendant toute l'exécution — le cœur
    // du bug #585. La résolution du dernier waiter doit armer
    // agent_activity immédiatement.
    let turn = json!([
        // Sidechain : lance un long outil avant la fin du tour.
        {"type":"assistant","parent_tool_use_id":"toolu_task",
         "message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_sub","name":"Bash",
             "input":{"command":"sleep 60"}}
         ]}},
        asst_end("main done"),
        ok_result(),
        // Silence pendant l'outil — aucune frame n'arrive.
        {"_sleep":0.3},
        // tool_result de la sidechain.
        {"type":"user","parent_tool_use_id":"toolu_task",
         "message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_sub",
             "content":[{"type":"text","text":"done"}]}
         ]}},
        bg_asst("sub continues"),
        // Fin du tour autonome.
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    // active:true armé À la résolution (outil sidechain en vol),
    // active:false à la fin du tour autonome.
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn fallback_resolution_arms_agent_activity_for_sidechain_tool() {
    // #652 review r3 : le result du tour principal est PERDU — le
    // prompt est soldé par le fallback end_turn. Un tool_use de
    // sidechain émis pendant le tour tourne encore : sans armement
    // sur le chemin fallback, la session restait « idle » pendant
    // tout le silence de l'outil.
    let turn = json!([
        {"type":"assistant","parent_tool_use_id":"toolu_task",
         "message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_sub","name":"Bash",
             "input":{"command":"sleep 60"}}
         ]}},
        asst_end("main done"),
        // PAS de result — le fallback (~200 ms, fast_env) soldera.
        // Silence pendant l'outil : aucune frame n'arrive.
        {"_sleep":0.6},
        {"type":"user","parent_tool_use_id":"toolu_task",
         "message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_sub",
             "content":[{"type":"text","text":"done"}]}
         ]}},
        bg_asst("sub continues"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    assert_eq!(fallback_notices(&c).len(), 1);

    // active:true armé À la résolution fallback (outil sidechain en
    // vol), active:false à la clôture du tour absorbé.
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn absorbed_late_result_closes_bg_activity() {
    // #652 review r3 : fallback solde le tour, la continuation
    // (stop hook decision=block, reprise) émet des frames hors
    // prompt → agent_activity:true. Le result final du tour arrive
    // ensuite et est ABSORBÉ par le crédit de late-result — sans
    // clôture, bg_active restait vrai à jamais et la session ne
    // repassait plus « idle ».
    let turn = json!([
        asst_end("done"),
        // Pas de result → fallback à ~200 ms.
        {"_sleep":0.5},
        // Continuation hors prompt : arme agent_activity.
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"retrying after hook"}
        ]}},
        // Result tardif du tour soldé → absorbé par le crédit.
        ok_result(),
        // Aucune frame ensuite : le signal DOIT être soldé ici.
        {"_sleep":0.3},
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    // La continuation arme true, le result absorbé solde false —
    // et rien d'autre : pas de working fantôme résiduel.
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn autonomous_result_keeps_bg_while_sidechain_tool_in_flight() {
    // #652 review r4 : le result d'un tour AUTONOME arrive pendant
    // qu'un tool_use sidechain d'une AUTRE chaîne tourne encore —
    // aucune frame avant son tool_result. Clore le signal ici
    // recréerait la fenêtre « idle » du bug #585 : la sidebar
    // retomberait au repos pendant l'outil long.
    let gate_dir = tempfile::tempdir().unwrap();
    let gate = gate_dir.path().join("go");
    let turn = json!([
        // Sidechain A : long outil lancé pendant le tour principal.
        {"type":"assistant","parent_tool_use_id":"toolu_taskA",
         "message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_subA","name":"Bash",
             "input":{"command":"sleep 60"}}
         ]}},
        asst_end("main done"),
        ok_result(),
        // Sidechain B : tour autonome mené à son result PENDANT que
        // l'outil de A tourne encore.
        {"type":"assistant","parent_tool_use_id":"toolu_taskB",
         "message":{"role":"assistant","content":[
            {"type":"text","text":"B thinks"}
         ]}},
        ok_result(),
        // Marqueur stream_event : sa trace côté client (chunk texte)
        // prouve que le result autonome a bien été traité — la
        // fenêtre de bug est alors ouverte, le fake attend le
        // fichier-témoin.
        {"type":"stream_event","event":{"type":"content_block_delta",
         "delta":{"type":"text_delta","text":"autonomous-marker"}}},
        {"_wait_file": gate.display().to_string(), "_wait_timeout": 15},
        //tool_result de A, puis fin de B → clôture du signal.
        {"type":"user","parent_tool_use_id":"toolu_taskA",
         "message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_subA",
             "content":[{"type":"text","text":"done"}]}
         ]}},
        {"type":"assistant","parent_tool_use_id":"toolu_taskB",
         "message":{"role":"assistant","content":[
            {"type":"text","text":"B done"}
         ]}},
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    // Attendre que le marqueur soit traité → le result autonome a
    // été vu ; à cet instant SEUL active:true doit exister.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let seen_marker = c
            .notes
            .lock()
            .unwrap()
            .iter()
            .any(|n| n.to_string().contains("autonomous-marker"));
        if seen_marker {
            break;
        }
        let _ = c.recv(deadline).await;
        assert!(tokio::time::Instant::now() < deadline, "marqueur jamais vu");
    }
    let acts: Vec<bool> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "agent_activity"))
        .filter_map(|u| u["active"].as_bool())
        .collect();
    assert_eq!(
        acts,
        vec![true],
        "result autonome a clôturé à tort: {acts:?}"
    );

    // Libère la fin : tool_result + clôture → active:false.
    std::fs::write(&gate, b"go").unwrap();
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn waiter_resolution_closes_bg_episode_absorbed_by_next_turn() {
    // #652 review r5 : P1 soldé + sidechain en vol → active:true.
    // P2 envoyé ; la completion de la task est ABSORBÉE par le tour
    // de P2 (message fusionné pendant un tour) — son result résout
    // le waiter de P2 et aucune frame ne suit. L'épisode background
    // doit être CLÔTURÉ (active:false) : sans ça le drapeau démon
    // restait vrai à jamais → session « working » infinie, la
    // régression inverse de #585.
    let turn1 = json!([
        // Sidechain lance un outil pendant P1 — armé à la résolution.
        {"type":"assistant","parent_tool_use_id":"toolu_task",
         "message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_sub","name":"Bash",
             "input":{"command":"sleep 60"}}
         ]}},
        asst_end("p1 done"),
        ok_result(),
    ]);
    let turn2 = json!([
        // Pendant P2 : la task termine — tool_result puis frames,
        // absorbées par le tour de P2 (waiter présent → pas de
        // nouvel agent_activity).
        {"type":"user","parent_tool_use_id":"toolu_task",
         "message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_sub",
             "content":[{"type":"text","text":"done"}]}
         ]}},
        bg_asst("task finished"),
        asst_end("p2 done"),
        ok_result(),
        // Aucune frame ensuite : le signal DOIT être soldé là.
        {"_sleep":0.3},
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    // Armé à la résolution de P1 (outil sidechain en vol).
    assert_eq!(wait_activities(&mut c, 1).await, vec![true]);

    let v = send_prompt(&mut c, &sid, "two").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    // La completion absorbée par P2 clôt l'épisode → active:false.
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn waiter_resolution_keeps_bg_while_sidechain_tool_flies() {
    // #652 review r5 (cas complémentaire) : P2 se termine pendant
    // qu'un AUTRE outil sidechain reste en vol — la résolution du
    // waiter ne doit RIEN émettre (l'épisode continue) ; la clôture
    // vient du résultat autonome une fois l'outil rendu.
    let gate_dir = tempfile::tempdir().unwrap();
    let gate = gate_dir.path().join("go");
    let turn1 = json!([
        {"type":"assistant","parent_tool_use_id":"toolu_task",
         "message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_sub","name":"Bash",
             "input":{"command":"sleep 60"}}
         ]}},
        asst_end("p1 done"),
        ok_result(),
    ]);
    let turn2 = json!([
        bg_asst("still working"),
        asst_end("p2 done"),
        ok_result(),
        // Fenêtre d'observation : le fake attend le témoin — à cet
        // instant le résultat de P2 a été traité et AUCUN
        // active:false ne doit exister (outil sidechain en vol).
        {"_wait_file": gate.display().to_string(), "_wait_timeout": 15},
        // L'outil rend son résultat puis la chaîne termine.
        {"type":"user","parent_tool_use_id":"toolu_task",
         "message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_sub",
             "content":[{"type":"text","text":"done"}]}
         ]}},
        bg_asst("task done"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    assert_eq!(wait_activities(&mut c, 1).await, vec![true]);

    let v = send_prompt(&mut c, &sid, "two").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    // P2 résolu, outil sidechain encore en vol : SEUL active:true
    // doit avoir été émis — pas de clôture prématurée.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let acts: Vec<bool> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "agent_activity"))
        .filter_map(|u| u["active"].as_bool())
        .collect();
    assert_eq!(acts, vec![true], "clôture prématurée: {acts:?}");

    // Libère : tool_result + fin de chaîne → active:false.
    std::fs::write(&gate, b"go").unwrap();
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn replay_frames_after_result_do_not_emit_agent_activity() {
    // #652 review : une frame isReplay après le result n'est PAS du
    // travail live — elle ne doit pas armer agent_activity (sinon
    // la session resterait « working » sans fin de tour pour la
    // solder).
    let turn = json!([
        asst_end("main done"),
        ok_result(),
        {"type":"assistant","isReplay":true,
         "message":{"role":"assistant","content":[{"type":"text","text":"old"}]}},
        {"type":"user","isReplay":true,
         "message":{"role":"user","content":[{"type":"text","text":"old"}]}},
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    // Laisse le temps aux frames replay d'être traitées.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let acts: Vec<bool> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|note| update_of(note, "agent_activity"))
        .filter_map(|u| u["active"].as_bool())
        .collect();
    assert!(acts.is_empty(), "agent_activity sur isReplay: {acts:?}");
}

#[tokio::test]
async fn autonomous_result_with_stale_late_credit_closes_bg_activity() {
    // #585 — un crédit de late-result FRAIS (tour 1 soldé par
    // fallback, son result jamais arrivé) ne doit PAS faire absorber
    // le result d'un tour autonome : ses uuid ne matchent pas le
    // crédit → agent_activity se solde quand même (active:false).
    // Sinon la session resterait « working » à jamais.
    let turn1 = json!([asst_end("one"), {"_sleep":0.6}]); // pas de result → fallback + crédit
    let turn2 = json!([
        asst_end("two"),
        ok_result(),
        bg_asst("sub work"),
        // Result du tour autonome, stampé d'un uuid ÉTRANGER au
        // crédit de late-result (la task-notification a son propre
        // uuid — chemin user_message_uuids, CLI ≥ 2.1.259).
        {"type":"result","subtype":"success","is_error":false,
         "stop_reason":"end_turn","user_message_uuids":["uuid-bg"],
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0},
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // P1 résolu par le fallback (end_turn sans result dans la grâce).
    let v1 = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v1["result"]["stopReason"], "end_turn");

    // P2 : tour normal puis activité background + result autonome.
    let v2 = send_prompt(&mut c, &sid, "two").await;
    assert_eq!(v2["result"]["stopReason"], "end_turn");

    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

#[tokio::test]
async fn autonomous_turn_fallback_settles_bg_activity() {
    // #652 review r10 : un tour AUTONOME (task-notification) qui
    // finit par end_turn SANS result — le même trou upstream que
    // pour les prompts — armait une pending_end sans waiter que
    // drain_overdue_ends retirait sans rien faire : bg_active
    // restait coincé à vrai, session « working » à jamais. La fin
    // effective de ce tour doit solder l'épisode background.
    let turn = json!([
        asst_end("main done"),
        ok_result(),
        // Tour autonome : frames main-chain hors prompt (le signal
        // agent_activity s'arme), puis end_turn — JAMAIS de result.
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"auto working"}]}},
        asst_end("auto done"),
        // > grâce (200 ms) : le drain orphelin doit solder.
        {"_sleep":0.6},
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");

    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
    // La fin orpheline ne produit PAS de notice fallback (rien à
    // résoudre) — seul le signal background est soldé.
    assert!(
        fallback_notices(&c).is_empty(),
        "{:?}",
        fallback_notices(&c)
    );
}

#[tokio::test]
async fn orphan_fallback_does_not_steal_late_arriving_prompt() {
    // #652 review r11 : la PendingEnd d'un tour AUTONOME armée sans
    // waiter expirait en dépilant le premier waiter FIFO — un prompt
    // utilisateur envoyé PENDANT la grâce (avant sa première frame,
    // latence API normale) se faisait voler sa résolution : end_turn
    // synthétique + crédit de late-result pour le mauvais tour.
    // La fin orpheline ne doit solder QUE l'activité background.
    let turn1 = json!([
        asst_end("one"),
        ok_result(),
        // Tour autonome : frames main-chain hors prompt puis
        // end_turn SANS result — pending_end armée sans waiter.
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"auto working"}]}},
        asst_end("auto done"),
    ]);
    let turn2 = json!([
        // Première réponse de P2 retardée AU-DELÀ de la grâce :
        // au moment du drain, son waiter est en file mais son tour
        // n'a encore rien streamé.
        {"_sleep":0.5},
        asst_end("two"),
        ok_result_sr("max_tokens"),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v1 = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v1["result"]["stopReason"], "end_turn");
    // P2 part pendant la grâce de la fin autonome (~200 ms).
    tokio::time::sleep(Duration::from_millis(50)).await;
    let v2 = send_prompt(&mut c, &sid, "two").await;
    // Si le fallback orphelin avait volé le waiter, P2 serait
    // « end_turn » — son vrai result porte « max_tokens ».
    assert_eq!(v2["result"]["stopReason"], "max_tokens");

    // L'épisode background (frames autonomes) est clos par la fin
    // orpheline : active:true puis active:false.
    let acts = wait_activities(&mut c, 2).await;
    assert_eq!(acts, vec![true, false], "agent_activity: {acts:?}");
}

#[tokio::test]
async fn cli_started_results_never_steal_waiter() {
    // #652 review r10 : le zero-turn d'une task-notification
    // (`origin.kind: "task-notification"`, `num_turns: 0`) peut
    // arriver PENDANT qu'un prompt utilisateur est en vol — il ne
    // doit JAMAIS le solder, ni par repli FIFO ni en consommant un
    // crédit de late-result. Deux formes canoniques : liste uuid
    // explicitement vide, et aucun champ uuid.
    let turn1 = json!([asst_end("one"), ok_result()]);
    let turn2 = json!([
        // Zero-turn n°1 : user_message_uuids présent mais VIDE.
        {"type":"result","subtype":"success","is_error":false,
         "stop_reason":"end_turn","origin":{"kind":"task-notification"},
         "user_message_uuids":[],
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0},
        // Zero-turn n°2 : aucun champ uuid du tout.
        {"type":"result","subtype":"success","is_error":false,
         "stop_reason":"end_turn","origin":{"kind":"task-notification"},
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0},
        // Le vrai tour de P2 — son result doit le solder.
        asst_end("two"),
        ok_result_sr("max_tokens"),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v1 = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v1["result"]["stopReason"], "end_turn");
    let v2 = send_prompt(&mut c, &sid, "two").await;
    // Si un zero-turn avait volé le waiter, P2 serait soldé
    // « end_turn » par le premier result — le sien porte
    // « max_tokens » et doit être celui qui répond.
    assert_eq!(v2["result"]["stopReason"], "max_tokens");
}

#[tokio::test]
async fn cli_started_result_listing_waiter_uuid_still_resolves() {
    // #652 review r10 (cas inverse) : un prompt envoyé PENDANT un
    // tour task-notification peut être fusionné et nommé dans
    // user_message_uuids — le result DOIT alors résoudre ce
    // waiter (le garde origin ne bloque que les results qui ne
    // listent aucun uuid de waiter). Le fake stampe
    // user_message_uuids=[uuid de P2] sur le result : c'est le
    // prompt fusionné, pas un zero-turn.
    let turn1 = json!([asst_end("one"), ok_result()]);
    let turn2 = json!([
        // Task-notification ayant fusionné le prompt P2 : le fake
        // y ajoute user_message_uuids=[uuid P2] (champs absents).
        {"type":"result","subtype":"success","is_error":false,
         "stop_reason":"end_turn","origin":{"kind":"task-notification"},
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0},
        // Le result « propre » de P2, jamais atteint si le premier
        // a soldé le waiter — stop différent pour le distinguer.
        ok_result_sr("max_tokens"),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v1 = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v1["result"]["stopReason"], "end_turn");
    let v2 = send_prompt(&mut c, &sid, "two").await;
    // Résolu par le result task-notification (uuid listé) — PAS par
    // le max_tokens qui suit : end_turn prouve la corrélation.
    assert_eq!(v2["result"]["stopReason"], "end_turn");
}

#[tokio::test]
async fn next_turn_tool_use_does_not_disarm_pending_fallback() {
    // Régression review : P1 finit par end_turn sans result — son
    // fallback est armé. P2 démarre PENDANT la grâce avec un
    // stop_reason non terminal (tool_use). Cette activité appartient
    // au tour SUIVANT : elle ne doit pas désarmer la fin de tour de
    // P1, sinon le result de P2 solderait P1 (FIFO) et P2 resterait
    // pendu indéfiniment.
    let turn1 = json!([asst_end("one")]); // end_turn, pas de result
    let turn2 = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_x","name":"Bash",
             "input":{"command":"ls"}}],
            "stop_reason":"tool_use"}},
        {"_sleep":0.35},
        asst_end("two"),
        ok_result_sr("max_tokens"),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // P2 part pendant la grâce de P1 ; son tour commence par
    // tool_use (stop_reason non terminal) avant son end_turn.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let mut stops = std::collections::HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while stops.len() < 2 {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) || v.get("id") == Some(&json!(id2)) {
            let stop = v["result"]["stopReason"]
                .as_str()
                .unwrap_or("?")
                .to_string();
            stops.insert(v["id"].as_u64().unwrap(), stop);
        }
    }
    // P1 : fallback end_turn (son propre stop observé). P2 : result
    // max_tokens de son tour. Un clear() global sur tool_use
    // inverserait ces attributions et pendrait P2.
    assert_eq!(stops[&id1], "end_turn", "P1: {stops:?}");
    assert_eq!(stops[&id2], "max_tokens", "P2: {stops:?}");
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

#[tokio::test]
async fn answered_interrupt_does_not_kill_next_prompt() {
    // Régression review : un cancel dont le tour interrompu produit
    // bien son result ne doit PAS laisser la deadline armée — un
    // prompt suivant ne doit pas être tué à cancel_grace alors que
    // l'interrupt a fonctionné. Le mark `resolved` solde le cancel
    // dès la première résolution post-interrupt (FIFO).
    // Tour 1 : 400 ms de silence — le fake ne lit l'interrupt
    // qu'ensuite et émet le result cancelled (~405 ms).
    // Tour 2 : ~700 ms de tour, au-delà de cancel_grace (800 ms
    // depuis le cancel à ~50 ms → deadline ~850 ms) : sans le fix,
    // le watchdog tuerait le process en plein tour 2.
    let turn1 = json!([{"_sleep":0.4}]);
    let turn2 = json!([
        {"_sleep":0.7},
        asst_end("two"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["on_interrupt"] = json!([cancelled_result()]);
    scen["default_turn"] = json!([]);
    let mut env = fast_env();
    env["ACPD_CANCEL_GRACE_MS"] = json!("800");
    scen["_env"] = env;
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // Cancel pendant le silence du tour 1 — l'interrupt sera lu par
    // le fake à la fin de son script et produira le result cancelled.
    tokio::time::sleep(Duration::from_millis(50)).await;
    c.notify("session/cancel", json!({"sessionId":sid})).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut v1 = None;
    while v1.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) {
            v1 = Some(v);
        }
    }
    assert_eq!(v1.unwrap()["result"]["stopReason"], "cancelled");

    // Prompt suivant envoyé juste après : son tour dépasse la
    // deadline du cancel — il doit survivre et répondre normally.
    let v2 = send_prompt(&mut c, &sid, "two").await;
    assert_eq!(v2["result"]["stopReason"], "end_turn");
}

#[tokio::test]
async fn steer_sent_before_end_turn_keeps_pending_fallback() {
    // Régression review : P2 (steer) envoyé PENDANT le tour de P1,
    // AVANT son end_turn. La fin de P1 est armée alors que 2 waiters
    // sont déjà en file — les frames du tour de P2 ne doivent PAS la
    // désarmer (attribution ambiguë → on garde, le fallback FIFO
    // tranche). Sinon P1 perd son fallback et P2 reste pendu.
    // Tour 1 : 300 ms de tour puis end_turn, JAMAIS de result.
    // Tour 2 : end_turn + result(max_tokens) — le result solde P1
    // (FIFO), le fallback solde P2. uuid_echo=false : CLI ancien sans
    // user_message_uuids — le repli FIFO est le seul chemin testé.
    let turn1 = json!([
        {"_sleep":0.3},
        asst_end("one"),
    ]);
    let turn2 = json!([asst_end("two"), ok_result_sr("max_tokens")]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["uuid_echo"] = json!(false);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // P2 part PENDANT le sleep du tour 1 — avant tout end_turn.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let mut stops = std::collections::HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while stops.len() < 2 {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) || v.get("id") == Some(&json!(id2)) {
            let stop = v["result"]["stopReason"]
                .as_str()
                .unwrap_or("?")
                .to_string();
            stops.insert(v["id"].as_u64().unwrap(), stop);
        }
    }
    // Les deux prompts se résolvent — pas de hang. P1 soldé par le
    // result du tour 2 (FIFO dégradé), P2 par son fallback.
    assert_eq!(stops[&id1], "max_tokens", "P1: {stops:?}");
    assert_eq!(stops[&id2], "end_turn", "P2: {stops:?}");
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

#[tokio::test]
async fn refusal_retry_does_not_fallback_prematurely() {
    // stop_reason=refusal n'est PAS une borne de tour fiable : claude
    // peut enchainer sur un fallback model (model_refusal_fallback)
    // avec un silence > grâce. Le fallback ne doit pas tirer sur
    // refusal — le end_turn de la continuation arme la grâce, et le
    // result final solde nominalement.
    let turn = json!([
        {"type":"system","subtype":"model_refusal_fallback",
         "fallback_model":"claude-haiku-9"},
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"no"}],
            "stop_reason":"refusal"}},
        // Latence de retry > grâce (200 ms) : aucune frame pendant.
        {"_sleep":0.4},
        asst_end("two"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    assert!(
        fallback_notices(&c).is_empty(),
        "fallback prématuré sur refusal/retry: {:?}",
        fallback_notices(&c)
    );
}

#[tokio::test]
async fn late_result_credit_skips_next_turn_result() {
    // Régression review : P1 end_turn sans result → fallback + crédit
    // de late-result. P1 n'émet JAMAIS son result ; P2 part dans la
    // fenêtre du crédit et finit par max_tokens (stop n'armant PAS
    // de pending_end). Son result ne doit PAS être absorbé par le
    // crédit — sinon P2 n'a ni result ni fallback → hang.
    let turn1 = json!([
        asst_end("one"),
        {"_sleep":0.6}, // P2 envoyé pendant ce sleep
        // pas de result — le bug upstream.
    ]);
    // max_tokens n'arme pas de pending_end : seule la corrélation
    // result↔waiter peut résoudre P2.
    let turn2 = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"maxed"}],
            "stop_reason":"max_tokens"}},
        ok_result_sr("max_tokens"),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v1 = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v1["result"]["stopReason"], "end_turn");

    // P2 part pendant le sleep du tour 1 — son result (~610 ms) est
    // dans la fenêtre du crédit (TTL 5 s) mais stop=max_tokens → ne
    // doit pas être absorbé.
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut resp2 = None;
    while resp2.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id2)) {
            resp2 = Some(v);
        }
    }
    assert_eq!(resp2.unwrap()["result"]["stopReason"], "max_tokens");
    // Un seul fallback (P1) — P2 résolu par son propre result.
    assert_eq!(fallback_notices(&c).len(), 1, "{:?}", fallback_notices(&c));
}

#[tokio::test]
async fn stop_hook_block_with_steered_prompt_disarms() {
    // Régression review : Stop hook decision=block alors que P2 est
    // déjà steeré (2 waiters). La réponse bloquante n'est PAS
    // ambiguë — elle prouve que le end_turn appartient au tour qui
    // vient de finir : la fin prématurée est désarmée par identité
    // (marque `hooked`), pas par le nombre de waiters. Sinon le
    // fallback résoudrait P1 pendant la continuation et P2 serait
    // soldé par le fallback de la fin suivante.
    let turn1 = json!([
        asst_end("one"),
        hook_started(),
        {"_sleep":0.3}, // hook long — P2 envoyé pendant ce sleep
        hook_response("{\"decision\":\"block\",\"reason\":\"keep going\"}"),
        asst_end("two"),
        ok_result(),
    ]);
    // Tour de P2 : long + result max_tokens — large pour qu'un
    // fallback parasite de la fin de P1 ait le temps de tirer.
    let turn2 = json!([
        {"_sleep":0.5},
        asst_end("three"),
        ok_result_sr("max_tokens"),
    ]);
    let mut scen = init_scenario(json!([turn1, turn2]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id1 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id1,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"one"}]}}),
    )
    .await;
    // P2 steeré pendant le hook — 2 waiters quand la réponse block
    // arrive.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let id2 = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id2,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"two"}]}}),
    )
    .await;

    let mut stops = std::collections::HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while stops.len() < 2 {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id1)) || v.get("id") == Some(&json!(id2)) {
            let stop = v["result"]["stopReason"]
                .as_str()
                .unwrap_or("?")
                .to_string();
            stops.insert(v["id"].as_u64().unwrap(), stop);
        }
    }
    // P1 résolu par le result de son tour (end_turn), P2 par le
    // sien (max_tokens) — aucun fallback parasite.
    assert_eq!(stops[&id1], "end_turn", "P1: {stops:?}");
    assert_eq!(stops[&id2], "max_tokens", "P2: {stops:?}");
    assert!(
        fallback_notices(&c).is_empty(),
        "fallback parasite: {:?}",
        fallback_notices(&c)
    );
}

/// Helpers frames `system` hook (--include-hook-events).
fn hook_started() -> Value {
    json!({"type":"system","subtype":"hook_started",
           "hook_event":"Stop","hook_name":"Stop","hook_id":"h1"})
}

fn hook_response(stdout: &str) -> Value {
    json!({"type":"system","subtype":"hook_response",
           "hook_event":"Stop","hook_name":"Stop","hook_id":"h1",
           "outcome":"success","exit_code":0,"stdout":stdout})
}

#[tokio::test]
async fn stop_hook_block_continuation_waits_for_result() {
    // Un Stop hook s'exécute APRÈS end_turn et AVANT result. S'il
    // bloque (decision=block), le tour continue : le fallback ne doit
    // ni résoudre pendant le hook ni sur le end_turn prématuré — le
    // result final reste la résolution nominale, sans notice.
    let turn = json!([
        asst_end("one"),
        hook_started(),
        {"_sleep":0.4}, // hook long : end_turn déjà échu à 200 ms
        hook_response("{\"decision\":\"block\",\"reason\":\"keep going\"}"),
        // Continuation : les frames main-chain désarment la fin
        // prématurée et le nouvel end_turn réarme la grâce.
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"suite"}],
            "stop_reason":"tool_use"}},
        asst_end("two"),
        ok_result(),
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    assert!(
        fallback_notices(&c).is_empty(),
        "fallback prématuré pendant/après Stop hook: {:?}",
        fallback_notices(&c)
    );
}

#[tokio::test]
async fn stop_hook_allow_then_missing_result_still_falls_back() {
    // Stop hook qui laisse finir (pas de decision=block) suivi d'un
    // result manquant : le fallback doit tirer APRÈS la réponse du
    // hook — les hooks ne doivent pas désarmer le fix #470.
    let turn = json!([
        asst_end("one"),
        hook_started(),
        {"_sleep":0.3},
        hook_response("{}"),
        // rien d'autre — pas de result (le bug upstream).
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let v = send_prompt(&mut c, &sid, "one").await;
    assert_eq!(v["result"]["stopReason"], "end_turn");
    let notices = fallback_notices(&c);
    assert_eq!(notices.len(), 1, "notices: {notices:?}");
    assert!(notices[0].contains("end_turn fallback"), "{notices:?}");
}

#[tokio::test]
async fn silent_mid_turn_warns_then_cancel_kill_recovers() {
    // Hang SANS end_turn ni result : génération figée en milieu de
    // tour, aucun outil en vol (#39700, cas #501). Le fallback ne peut
    // rien deviner — le watchdog doit (a) émettre un diagnostic
    // visible, (b) transformer un cancel sans réponse en kill du
    // process wedged (session reprenable).
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"demi-phrase coupée"}]}},
        // rien d'autre — pas de result, pas d'end_turn.
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    // Pas d'on_interrupt : l'interrupt est ACKé mais le tour ne
    // produit jamais de result → process wedged.
    scen["_env"] = fast_env();
    let (mut c, dir) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hang"}]}}),
    )
    .await;

    // (a) Notice de silence pendant que le prompt est en vol.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if let Some(u) = v.pointer("/params/update") {
            if u["sessionUpdate"] == "notice"
                && u["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("claude silent")
            {
                break;
            }
        }
    }

    // (b) Cancel → interrupt ignoré → cancel_grace → kill → le prompt
    // se solde en ERREUR (plus de working éternel).
    c.notify("session/cancel", json!({"sessionId":sid})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut resp = None;
    let mut saw_kill_notice = false;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
            continue;
        }
        if let Some(u) = v.pointer("/params/update") {
            if u["sessionUpdate"] == "notice"
                && u["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("did not answer interrupt")
            {
                saw_kill_notice = true;
            }
        }
    }
    assert!(saw_kill_notice, "notice de kill absente");
    let resp = resp.unwrap();
    assert!(
        resp.get("error").is_some(),
        "prompt aurait dû échouer: {resp}"
    );

    // Le process claude est réellement mort.
    let pidfile = dir.path().join("fake.pid");
    let mut pid: Option<i32> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while pid.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(s) = std::fs::read_to_string(&pidfile) {
            pid = s.trim().parse().ok();
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let pid = pid.expect("fake.pid jamais écrit");
    // Le prompt est soldé en erreur AVANT que kill() appelle
    // start_kill — poller la mort réelle du process.
    let mut alive = true;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while alive && tokio::time::Instant::now() < deadline {
        alive = unsafe { libc::kill(pid, 0) } == 0;
        if alive {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert!(!alive, "process wedged toujours vivant: pid {pid}");
}

/// #501 : un tool_use sans tool_result = long tool call légitime —
/// le silence stdout qui suit ne doit produire AUCUNE notice watchdog
/// (avant : « possible hang » toutes les silence_warn, bruit certain
/// pendant un build de plusieurs minutes).
#[tokio::test]
async fn tool_in_flight_silence_emits_no_notice() {
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_long","name":"Bash",
             "input":{"command":"sleep 60"}}],
            "stop_reason":"tool_use"}},
        // L'outil « tourne » : 2 s de silence total, > silence_warn
        // (400 ms) — sans le suivi tool-in-flight, ~4 notices
        // « claude silent » auraient été émises.
        {"_sleep":2.0},
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"build"}]}}),
    )
    .await;

    // Laisse le watchdog tourner large au-delà de silence_warn puis
    // draine tout ce qui est arrivé — aucune notice « claude silent ».
    tokio::time::sleep(Duration::from_millis(2600)).await;
    let mut silence_notices = 0;
    while let Ok(v) = c.rx.try_recv() {
        if v.get("method").is_some() {
            c.notes.lock().unwrap().push(v.clone());
        }
        if let Some(u) = v.pointer("/params/update") {
            if u["sessionUpdate"] == "notice"
                && u["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("claude silent")
            {
                silence_notices += 1;
            }
        }
    }
    assert_eq!(silence_notices, 0, "notice pendant un outil en vol");
}

/// #501 (suite) : le tool_result lève l'outil de l'ensemble en vol —
/// le silence postérieur redevient suspect et le watchdog reprend
/// ses notices (le suivi ne doit pas supprimer le watchdog à jamais).
#[tokio::test]
async fn tool_result_rearms_silence_watchdog() {
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"toolu_done","name":"Bash",
             "input":{"command":"ls"}}],
            "stop_reason":"tool_use"}},
        {"_sleep":0.3},
        {"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_done",
             "content":[{"type":"text","text":"ok"}]}]}},
        // Outil terminé puis silence : le watchdog doit tirer.
        {"_sleep":1.5},
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let v = c.recv(deadline).await;
        if let Some(u) = v.pointer("/params/update") {
            if u["sessionUpdate"] == "notice"
                && u["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("claude silent")
            {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// #496 : alias frères partageant un resolvedModel — le system/init du
// premier tour ne doit pas faire rebasculer le modèle choisi.
// ---------------------------------------------------------------------------

/// « default » et « opus » résolvent vers le MÊME uid (claude-opus-9) :
/// le system/init émis par claude à chaque (re)démarrage rapporte cet
/// uid, et l'alignement sur le premier alias de la liste écrasait le
/// choix « opus » → « default » au premier prompt.
#[tokio::test]
async fn first_turn_init_keeps_chosen_model_alias() {
    let mut scen = effort_scenario();
    scen["init"]["models"] = json!([
        {"value":"default","displayName":"Default","resolvedModel":"claude-opus-9",
         "supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"]},
        {"value":"opus","displayName":"Opus","resolvedModel":"claude-opus-9",
         "supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"]},
        {"value":"haiku","displayName":"Haiku","resolvedModel":"claude-haiku-9",
         "supportsEffort":true,"supportedEffortLevels":["low","medium","high"]}
    ]);
    // Le vrai claude émet system/init au premier tour avec l'uid résolu.
    scen["turns"] = json!([[
        {"type":"system","subtype":"init","session_id":"native-1",
         "permissionMode":"default","model":"claude-opus-9"},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},
         "total_cost_usd":0.0,"modelUsage":{}}
    ]]);
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // Chemin création : modèle PUIS effort (ordre du dialog client).
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"model","value":"opus"}),
    )
    .await;
    c.call(
        "session/set_config_option",
        json!({"sessionId":sid,"configId":"thought_level","value":"high"}),
    )
    .await;

    let seen = c.notes.lock().unwrap().len();
    c.call(
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}),
    )
    .await;

    // La ré-annonce post-init doit conserver « opus » (pas de repli
    // sur l'alias frère « default ») et l'effort « high ».
    let u = c
        .wait_update_scan("config_option_update", seen, |_| true)
        .await;
    let model = u["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "model")
        .cloned()
        .expect("model option missing");
    assert_eq!(model["currentValue"], "opus", "{u}");
    let opt = thought_level_opt(&u["configOptions"]).expect("thought_level perdu");
    assert_eq!(opt["currentValue"], "high", "{u}");
}

// ---------------------------------------------------------------------------
// #518 — mort interne du process claude : jamais silencieuse.
// ---------------------------------------------------------------------------

/// claude meurt en plein tour (stdout se ferme sans result) :
/// l'adaptateur émet `agent_process_exited` AVANT de solder le
/// prompt en erreur, et les prompts suivants échouent « not
/// running » — la mort n'est plus invisible pour le démon.
#[tokio::test]
async fn internal_claude_death_is_surfaced() {
    let turn = json!([
        asst_end("partial"),
        {"_exit": 1},
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // Prompt en vol au moment de la mort.
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut resp = None;
    let mut saw_exited = false;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
            continue;
        }
        if let Some(u) = v.pointer("/params/update") {
            if u["sessionUpdate"] == "agent_process_exited" {
                saw_exited = true;
                assert!(
                    u["message"].as_str().unwrap_or("").contains("exited"),
                    "message de mort absente: {u}"
                );
            }
        }
    }
    assert!(saw_exited, "agent_process_exited non émis");
    let resp = resp.unwrap();
    assert!(
        resp.get("error").is_some(),
        "prompt aurait dû échouer: {resp}"
    );
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("exited"),
        "erreur de mort attendue: {resp}"
    );

    // Prompt suivant sur le cadavre : erreur explicite, pas de hang.
    let v = send_prompt(&mut c, &sid, "again").await;
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("not running"),
        "prompt sur cadavre: {v}"
    );
}

/// Mort VOLONTAIRE (cancel→kill du watchdog sur process wedged) :
/// pas de notice `agent_process_exited` — le démon connaît déjà la
/// cause (« claude process killed », respawn #501).
#[tokio::test]
async fn voluntary_kill_emits_no_exit_notice() {
    let turn = json!([
        {"type":"assistant","message":{"role":"assistant","content":[
            {"type":"text","text":"demi-phrase coupée"}]}},
        // rien d'autre — pas de result, pas d'end_turn : wedged.
    ]);
    let mut scen = init_scenario(json!([turn]));
    scen["default_turn"] = json!([]);
    scen["_env"] = fast_env();
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hang"}]}}),
    )
    .await;
    // Laisse le silence s'installer puis cancel → interrupt ignoré
    // (pas d'on_interrupt) → cancel_grace → kill volontaire.
    tokio::time::sleep(Duration::from_millis(600)).await;
    c.notify("session/cancel", json!({"sessionId":sid})).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut resp = None;
    while resp.is_none() {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            resp = Some(v);
        }
    }
    assert!(resp.unwrap().get("error").is_some());
    // Aucun agent_process_exited dans les notifications collectées.
    let leaked = c.notes.lock().unwrap().iter().any(|n| {
        n.pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("agent_process_exited")
    });
    assert!(!leaked, "notice de mort sur kill volontaire");
}

/// #525 : ACPD_AUTO_COMPACT (posé par le démon à chaque spawn de
/// session) pilote DISABLE_AUTO_COMPACT dans l'env du process claude —
/// "off" l'active (l'opt-out #504 couvre la compaction native), "on"
/// le retire, absent → environnement inchangé.
#[tokio::test]
async fn auto_compact_env_maps_to_disable_auto_compact() {
    // (ACPD_AUTO_COMPACT, DISABLE_AUTO_COMPACT hérité de l'adaptateur,
    //  valeur attendue dans l'env du claude spawné)
    for (acpd, inherit_disable, want) in [
        (Some("off"), false, Some("1")),
        (Some("on"), false, None),
        // « on » doit RETIRER un DISABLE_AUTO_COMPACT hérité
        // (env_remove) — pas seulement ne pas l'ajouter.
        (Some("on"), true, None),
        (None, false, None),
        // ACPD absent = comportement historique : un
        // DISABLE_AUTO_COMPACT hérité reste tel quel.
        (None, true, Some("1")),
    ] {
        let mut scen = init_scenario(json!([]));
        let mut env = serde_json::Map::new();
        if let Some(v) = acpd {
            env.insert("ACPD_AUTO_COMPACT".into(), json!(v));
        }
        if inherit_disable {
            env.insert("DISABLE_AUTO_COMPACT".into(), json!("1"));
        }
        if !env.is_empty() {
            scen["_env"] = Value::Object(env);
        }
        let (mut c, dir) = start(scen).await;
        handshake(&mut c).await;
        let dump = std::fs::read_to_string(dir.path().join("dump.jsonl")).unwrap_or_default();
        let line = dump.lines().next().unwrap_or("");
        let env = serde_json::from_str::<Value>(line)
            .unwrap_or_else(|e| panic!("dump illisible ({e}): {dump}"))["env"]
            .clone();
        assert_eq!(
            env.get("DISABLE_AUTO_COMPACT").and_then(Value::as_str),
            want,
            "ACPD_AUTO_COMPACT={acpd:?} inherit={inherit_disable} → DISABLE_AUTO_COMPACT attendu {want:?} ; dump={dump}"
        );
    }
}

/// #525 (revue) : compact_result est le terminal de l'épisode —
/// failed + compact_error → compaction_update failed (sinon le démon
/// restait en « compacting » : aucun compact_boundary ne suit un
/// échec). success → completed, et le compact_boundary qui suit ne
/// doit PAS doublonner le terminal.
#[tokio::test]
async fn compact_result_terminal_dedupes_boundary() {
    // Échec : status compacting → status null/compact_result failed.
    let fail_turn = json!([
        {"type":"system","subtype":"status","status":"compacting"},
        {"type":"system","subtype":"status","status":null,
         "compact_result":"failed","compact_error":"too_few_groups"},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let (mut c, _d) = start(init_scenario(json!([fail_turn]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    send_prompt(&mut c, &sid, "go").await;
    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "compaction_update").cloned())
        .collect();
    assert_eq!(updates.len(), 2, "{updates:?}");
    assert_eq!(updates[0]["status"], "in_progress");
    assert_eq!(updates[1]["status"], "failed");
    assert_eq!(updates[1]["error"], "too_few_groups");

    // Succès : compact_result success PUIS compact_boundary — un seul
    // « completed » émis (le boundary ne doublonne pas).
    let ok_turn = json!([
        {"type":"system","subtype":"status","status":"compacting"},
        {"type":"system","subtype":"status","status":null,
         "compact_result":"success"},
        {"type":"system","subtype":"compact_boundary","compact_metadata":{
            "trigger":"auto","pre_tokens":90000,"post_tokens":12000,"duration_ms":50}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let (mut c, _d) = start(init_scenario(json!([ok_turn]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    send_prompt(&mut c, &sid, "go").await;
    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "compaction_update").cloned())
        .collect();
    let statuses: Vec<&str> = updates
        .iter()
        .filter_map(|u| u["status"].as_str())
        .collect();
    assert_eq!(statuses, ["in_progress", "completed"], "{updates:?}");
}

/// #525 (revue r3/r4) : status:null SANS compact_result ni
/// permissionMode pendant un épisode = verdict ambigu — aucun
/// terminal irréversible immédiat. Un compact_boundary reste
/// prioritaire (« completed »), sinon le result de fin de tour (ou la
/// grâce de 10 s pour une compaction post-tour) solde en « failed »
/// — JAMAIS « cancelled », qui supprimerait la relance « continue
/// your task » du hold auto (#525 revue r4). Les frames
/// status:null + permissionMode (annonce de mode) ne soldent pas
/// l'épisode.
#[tokio::test]
async fn status_null_without_result_ends_episode() {
    // Skip : compacting → status:null nu → result solde en failed.
    let skip_turn = json!([
        {"type":"system","subtype":"status","status":"compacting"},
        {"type":"system","subtype":"status","status":null},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let (mut c, _d) = start(init_scenario(json!([skip_turn]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    send_prompt(&mut c, &sid, "go").await;
    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "compaction_update").cloned())
        .collect();
    let statuses: Vec<&str> = updates
        .iter()
        .filter_map(|u| u["status"].as_str())
        .collect();
    assert_eq!(statuses, ["in_progress", "failed"], "{updates:?}");

    // Vieux CLI : status:null sans résultat PUIS compact_boundary →
    // un seul « completed » (le boundary tranche avant tout terminal
    // irréversible — pas de cancelled followed de completed).
    let old_cli_turn = json!([
        {"type":"system","subtype":"status","status":"compacting"},
        {"type":"system","subtype":"status","status":null},
        {"type":"system","subtype":"compact_boundary","compact_metadata":{
            "trigger":"auto","pre_tokens":90000,"post_tokens":12000,"duration_ms":50}},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let (mut c, _d) = start(init_scenario(json!([old_cli_turn]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    send_prompt(&mut c, &sid, "go").await;
    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "compaction_update").cloned())
        .collect();
    let statuses: Vec<&str> = updates
        .iter()
        .filter_map(|u| u["status"].as_str())
        .collect();
    assert_eq!(statuses, ["in_progress", "completed"], "{updates:?}");

    // status:null + permissionMode = annonce de mode, PAS une fin
    // d'épisode : compacting → status:null/permissionMode → compact_result.
    let mode_turn = json!([
        {"type":"system","subtype":"status","status":"compacting"},
        {"type":"system","subtype":"status","status":null,"permissionMode":"default"},
        {"type":"system","subtype":"status","status":null,
         "compact_result":"success"},
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ]);
    let (mut c, _d) = start(init_scenario(json!([mode_turn]))).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();
    send_prompt(&mut c, &sid, "go").await;
    let updates: Vec<Value> = c
        .notes
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| update_of(n, "compaction_update").cloned())
        .collect();
    let statuses: Vec<&str> = updates
        .iter()
        .filter_map(|u| u["status"].as_str())
        .collect();
    assert_eq!(statuses, ["in_progress", "completed"], "{updates:?}");
}

// ---------------------------------------------------------------------------
// Porte de readiness MCP (#530)
// ---------------------------------------------------------------------------

fn ok_result_turn() -> Value {
    json!([
        {"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn",
         "usage":{"input_tokens":1,"output_tokens":1},"total_cost_usd":0.0}
    ])
}

/// Séquence des marqueurs dump : "mcp" = control mcp_status reçu,
/// "user" = message user reçu. La porte MCP impose que tout mcp
/// polling d'un prompt précède son envoi.
fn dump_marks(dir: &std::path::Path) -> Vec<&'static str> {
    let dump = std::fs::read_to_string(dir.join("dump.jsonl")).unwrap_or_default();
    dump.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            if v.get("ctrl").and_then(Value::as_str) == Some("mcp_status") {
                Some("mcp")
            } else if v.get("recv").and_then(Value::as_str) == Some("user") {
                Some("user")
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn prompt_waits_for_mcp_connectors_then_settles() {
    // #530 : connecteur claude.ai `pending` → le prompt est retenu
    // jusqu'au `connected` ; une fois settled, les prompts suivants
    // ne repollent pas.
    let pending =
        json!({"mcpServers":[{"name":"claude.ai Docs","status":"pending","source":"claudeai"}]});
    let connected =
        json!({"mcpServers":[{"name":"claude.ai Docs","status":"connected","source":"claudeai"}]});
    let mut scen = init_scenario(json!([ok_result_turn()]));
    scen["default_turn"] = ok_result_turn();
    scen["mcp_status"] = json!([pending, pending, connected]);
    scen["_env"] = json!({"ACPD_MCP_READY_POLL_MS":"10"});
    let (mut c, d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let resp = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(resp["result"]["stopReason"], "end_turn");

    // 2e prompt : settled → aucun mcp_status supplémentaire.
    let resp = send_prompt(&mut c, &sid, "again").await;
    assert_eq!(resp["result"]["stopReason"], "end_turn");

    let marks = dump_marks(d.path());
    let mcp = marks.iter().filter(|m| **m == "mcp").count();
    let users = marks.iter().filter(|m| **m == "user").count();
    assert_eq!(mcp, 3, "attendu 3 polls mcp_status, marks={marks:?}");
    assert_eq!(users, 2, "marks={marks:?}");
    // Tous les polls du 1er prompt ont précédé son envoi ; le 2e
    // prompt n'a rien ajouté.
    let last_mcp = marks.iter().rposition(|m| *m == "mcp").unwrap();
    let first_user = marks.iter().position(|m| *m == "user").unwrap();
    assert!(last_mcp < first_user, "marks={marks:?}");
}

#[tokio::test]
async fn prompt_proceeds_when_mcp_never_connects() {
    // Connecteur durablement pending : la borne timeout libère le
    // prompt (fail-open) au lieu de le retenir indéfiniment.
    let pending =
        json!({"mcpServers":[{"name":"claude.ai Docs","status":"pending","source":"claudeai"}]});
    let mut scen = init_scenario(json!([ok_result_turn()]));
    scen["default_turn"] = ok_result_turn();
    scen["mcp_status"] = json!([pending]);
    scen["_env"] = json!({
        "ACPD_MCP_READY_POLL_MS":"10",
        "ACPD_MCP_READY_TIMEOUT_MS":"150",
    });
    let (mut c, d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let resp = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(resp["result"]["stopReason"], "end_turn");

    let marks = dump_marks(d.path());
    let mcp = marks.iter().filter(|m| **m == "mcp").count();
    assert!(mcp >= 2, "la porte a pollé avant de céder: {marks:?}");
    assert!(
        marks.contains(&"user"),
        "le prompt est bien passé: {marks:?}"
    );
}

#[tokio::test]
async fn prompt_not_blocked_by_terminal_mcp_states() {
    // #530 review : seuls les `pending` claude.ai retiennent le
    // prompt — états terminaux (failed/needs-auth/disabled), MCP lazy
    // pending par design et connectés laissent passer immédiatement,
    // même mélangés.
    let pending = json!({"mcpServers":[
        {"name":"a","status":"pending","source":"claudeai"},
        {"name":"b","status":"connected"}]});
    let settled_mix = json!({"mcpServers":[
        {"name":"a","status":"connected","source":"claudeai"},
        {"name":"b","status":"connected"},
        {"name":"c","status":"failed"},
        {"name":"d","status":"needs-auth"},
        {"name":"e","status":"disabled"},
        // MCP lazy (HTTP/SSE à discovery cachée) : pending PAR DESIGN
        // jusqu'au premier appel d'outil — ne doit PAS retenir (#530 r3).
        {"name":"lazy-http","status":"pending"}]});
    let mut scen = init_scenario(json!([ok_result_turn()]));
    scen["default_turn"] = ok_result_turn();
    scen["mcp_status"] = json!([pending, settled_mix]);
    scen["_env"] = json!({"ACPD_MCP_READY_POLL_MS":"10"});
    let (mut c, d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let resp = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(resp["result"]["stopReason"], "end_turn");

    let marks = dump_marks(d.path());
    assert_eq!(
        marks.iter().filter(|m| **m == "mcp").count(),
        2,
        "un pending puis un mix terminal → 2 polls, marks={marks:?}"
    );
    assert!(marks.contains(&"user"), "marks={marks:?}");
}

#[tokio::test]
async fn cancel_during_mcp_wait_cancels_prompt() {
    // #530 review : session/cancel pendant la fenêtre d'attente MCP —
    // aucun waiter n'existe encore, l'interrupt seul ne peut pas
    // annuler le prompt pas encore envoyé. La porte doit le retenir
    // et résoudre `cancelled` sans rien écrire à claude — et SANS
    // marquer la porte settled : le prompt suivant repollera.
    let pending =
        json!({"mcpServers":[{"name":"claude.ai Docs","status":"pending","source":"claudeai"}]});
    let connected =
        json!({"mcpServers":[{"name":"claude.ai Docs","status":"connected","source":"claudeai"}]});
    // ~1 s de pending à poll 10 ms : large fenêtre pour le cancel à
    // 120 ms, puis connected pour le prompt suivant.
    let mut queue: Vec<Value> = (0..100).map(|_| pending.clone()).collect();
    queue.push(connected);
    let mut scen = init_scenario(json!([ok_result_turn()]));
    scen["default_turn"] = ok_result_turn();
    scen["mcp_status"] = Value::Array(queue);
    scen["_env"] = json!({
        "ACPD_MCP_READY_POLL_MS":"10",
        "ACPD_MCP_READY_TIMEOUT_MS":"5000",
    });
    let (mut c, d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    // Prompt en vol (attente MCP), puis cancel pendant la fenêtre.
    let id = c.next_id;
    c.next_id += 1;
    c.send(
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    c.notify("session/cancel", json!({"sessionId":sid})).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = c.recv(deadline).await;
        if v.get("id") == Some(&json!(id)) {
            assert_eq!(v["result"]["stopReason"], "cancelled");
            break;
        }
    }

    // Le prompt annulé n'a JAMAIS été envoyé à claude.
    let marks = dump_marks(d.path());
    assert!(!marks.contains(&"user"), "marks={marks:?}");

    // Prompt suivant : la porte n'était PAS settled — il repolle
    // mcp_status jusqu'au connected avant d'écrire le user.
    let resp = send_prompt(&mut c, &sid, "again").await;
    assert_eq!(resp["result"]["stopReason"], "end_turn");
    let marks = dump_marks(d.path());
    let mcp = marks.iter().filter(|m| **m == "mcp").count();
    let users = marks.iter().filter(|m| **m == "user").count();
    // ~12 polls avant le cancel + ~80 restants avant connected :
    // bien plus que les ~12 d'une porte soldée par l'annulation.
    assert!(mcp >= 50, "repoll attendu après cancel: {marks:?}");
    assert_eq!(users, 1, "seul le 2e prompt est envoyé: {marks:?}");
}

#[tokio::test]
async fn prompt_waits_for_late_claudeai_discovery() {
    // #530 review r4 : la grâce de discovery vaut aussi quand la liste
    // contient déjà un serveur local — l'absence d'entrée claude.ai
    // reste ambiguë (fetch pas encore fusionné) tant que la grâce
    // court. 1re réponse : MCP local seul → on continue de poller ;
    // 2e : connecteur claude.ai pending apparu → attente ; 3e :
    // connected → envoi. AUCUN user après la 1re réponse.
    let local_only = json!({"mcpServers":[
        {"name":"local","status":"connected"}]});
    let claudeai_pending = json!({"mcpServers":[
        {"name":"local","status":"connected"},
        {"name":"claude.ai Docs","status":"pending",
         "scope":"claudeai","config":{"type":"claudeai-proxy"}}]});
    let claudeai_connected = json!({"mcpServers":[
        {"name":"local","status":"connected"},
        {"name":"claude.ai Docs","status":"connected",
         "scope":"claudeai","config":{"type":"claudeai-proxy"}}]});
    let mut scen = init_scenario(json!([ok_result_turn()]));
    scen["default_turn"] = ok_result_turn();
    scen["mcp_status"] = json!([local_only, claudeai_pending, claudeai_connected]);
    // Grâce large : la découverte tardive doit être observée même si
    // le prompt part >2 s après le spawn.
    scen["_env"] = json!({
        "ACPD_MCP_READY_POLL_MS":"10",
        "ACPD_MCP_DISCOVERY_GRACE_MS":"60000",
    });
    let (mut c, d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let resp = send_prompt(&mut c, &sid, "hi").await;
    assert_eq!(resp["result"]["stopReason"], "end_turn");

    let marks = dump_marks(d.path());
    assert_eq!(
        marks.iter().filter(|m| **m == "mcp").count(),
        3,
        "attendu 3 polls (local seul → pending → connected): {marks:?}"
    );
    assert_eq!(marks.iter().filter(|m| **m == "user").count(), 1);
    // Le user n'arrive qu'après le dernier mcp_status.
    let last_mcp = marks.iter().rposition(|m| *m == "mcp").unwrap();
    let first_user = marks.iter().position(|m| *m == "user").unwrap();
    assert!(last_mcp < first_user, "marks={marks:?}");
}

#[tokio::test]
async fn backend_death_during_mcp_wait_is_error_not_cancelled() {
    // #530 review : une mort du backend pendant l'attente MCP ne doit
    // pas être reclassée en annulation utilisateur — le prompt
    // répond en erreur (le démon retombe sur reprise/#518).
    let mut scen = init_scenario(json!([]));
    scen["default_turn"] = ok_result_turn();
    scen["mcp_status"] = json!([json!({"_exit": 1})]);
    scen["_env"] = json!({
        "ACPD_MCP_READY_POLL_MS":"10",
        "ACPD_MCP_READY_TIMEOUT_MS":"5000",
    });
    let (mut c, _d) = start(scen).await;
    let r = handshake(&mut c).await;
    let sid = r["sessionId"].as_str().unwrap().to_string();

    let resp = send_prompt(&mut c, &sid, "hi").await;
    assert!(
        resp.get("error").is_some(),
        "mort backend → erreur RPC, pas cancelled: {resp}"
    );
}
