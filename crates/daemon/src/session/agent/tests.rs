use super::*;
use crate::journal::Journal;
use crate::server::CompactSrc;
use proto::SessionMeta;
use serde_json::json;
use std::path::{Path, PathBuf};

fn test_compact_src() -> CompactSrc {
    CompactSrc {
        global: crate::server::CompactCfg::default(),
        by_agent: Default::default(),
    }
}

fn tmp_session(tag: &str, native_id: &str) -> (Arc<Session>, PathBuf) {
    tmp_session_cfg(tag, native_id, None, None)
}

fn tmp_session_cfg(
    tag: &str,
    native_id: &str,
    mode: Option<&str>,
    model: Option<&str>,
) -> (Arc<Session>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ac-spawn-test-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let meta = SessionMeta {
        id: "s-test".into(),
        agent: "test".into(),
        title: "t".into(),
        cwd: "/tmp".into(),
        reported_cwd: None,
        created_at: proto::now_iso(),
        native_session_id: Some(native_id.to_string()),
        mode: mode.map(String::from),
        model: model.map(String::from),
        model_source: None,
        model_override_sid: None,
        supports_load: None,
        available_modes: vec![],
        available_commands: vec![],
        available_models: vec![],
        advisor: None,
        advisor_models: vec![],
        config_options: vec![],
        pending_config: Default::default(),
        desired_config: Default::default(),
        state: "interrupted".into(),
        group: None,
        spawned_by: None,
        display_parent: None,
        origin: None,
        context_used: None,
        context_size: None,
        consumption: None,
        last_error: None,
        wait: None,
        state_since: None,
    };
    std::fs::write(
        dir.join("meta.json"),
        serde_json::to_string_pretty(&meta).unwrap(),
    )
    .unwrap();
    (
        Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap(),
        dir,
    )
}

/// Faux agent ACP en python : initialize → loadSession annoncé ;
/// session/load sur « gone-native » → « Session not found », sinon
/// écho de l'id ; session/new → « new-native-1 » (ou l'échec du
/// mode `fail_new`)；session/prompt → end_turn, sauf « live-native »
/// dont la session a disparu en pleine vie (« Session not found »).
/// `fail_new` couvre le cas où le repli lui-même échoue (agent cassé).
fn fake_agent(dir: &Path, fail_new: bool) -> PathBuf {
    let script = dir.join("fake-agent.py");
    let new_branch = if fail_new {
        r#"err(mid, "session/new refused")"#
    } else {
        r#"ok(mid, {"sessionId": "new-native-1"})"#
    };
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        if params.get("sessionId") == "gone-native":
            err(mid, "Session not found")
        else:
            ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        {new_branch}
    elif method == "session/prompt":
        if params.get("sessionId") == "live-native":
            err(mid, "Session not found")
        else:
            ok(mid, {{"stopReason": "end_turn"}})
"#
        ),
    )
    .unwrap();
    script
}

/// Variante : chaque requête est loguée dans `req.log` (method +
/// params, une ligne JSON) et session/load rapporte le mode persisté
/// côté agent (« default ») — pas celui demandé — via configOptions,
/// comme le fait Devin au resume.
fn fake_agent_mode_report(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-mode.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId"),
                 "configOptions": [
                     {{"id": "mode", "currentValue": "default",
                       "options": [{{"value": "default"}},
                                   {{"value": "bypass"}}]}}]}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method in ("session/set_config_option", "session/set_mode",
                    "session/set_model"):
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// Faux agent « claude-like » (#395) : session/load annonce une
/// configOption « model » PARTIELLE (default/opus/sonnet) + des
/// availableModels réduits — les extras du profil (hints.extra_models)
/// complètent available_models côté démon, comme les uid/alias hors
/// annonce ACP. session/set_model refuse « claude-bad-backend » pour
/// couvrir la propagation de la cause backend. Chaque requête est
/// loguée dans req.log.
fn fake_agent_models(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-models.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId"),
                 "models": {{"currentModelId": "default",
                            "availableModels": [
                                {{"modelId": "default"}},
                                {{"modelId": "opus"}},
                                {{"modelId": "sonnet"}}]}},
                 "configOptions": [
                     {{"id": "model", "name": "Model", "category": "model",
                       "currentValue": "default",
                       "options": [{{"value": "default", "name": "Default"}},
                                   {{"value": "opus", "name": "Opus"}},
                                   {{"value": "sonnet", "name": "Sonnet"}}]}}]}})
    elif method == "session/set_model":
        if params.get("modelId") == "claude-bad-backend":
            err(mid, "Unable to validate model: unknown model id")
        else:
            ok(mid, {{}})
    elif method in ("session/set_config_option", "session/set_mode"):
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// Faux agent dont session/prompt échoue TOUJOURS avec `err_msg`
/// (erreur JSON-RPC) — couvre la remise en file à la livraison ratée
/// et le signal `queue_changed` (#403). session/load et session/new
/// répondent normalement pour permettre le spawn.
fn fake_agent_prompt_err(dir: &Path, err_msg: &str) -> PathBuf {
    let script = dir.join("fake-agent-err.py");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        err(mid, {err_msg:?})
"#
        ),
    )
    .unwrap();
    script
}

/// #518 : ordre réel de l'adaptateur acp-claude — la notice
/// `agent_process_exited` part AVANT la réponse d'erreur du
/// session/prompt (finish_dead solde les waiters après l'update),
/// et le tour a produit une sortie partielle. Le prompt échoue
/// « process not running » → kind `dead`.
fn fake_agent_dead_backend(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-dead.py");
    std::fs::write(
        &script,
        r#"import sys, json, time

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def err(mid, message):
    print(json.dumps({"jsonrpc": "2.0", "id": mid,
        "error": {"code": -32000, "message": message}}), flush=True)

def update(sid, upd):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": sid, "update": upd}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        ok(mid, {"sessionId": params.get("sessionId")})
    elif method == "session/new":
        ok(mid, {"sessionId": "new-native-1"})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        # Mort signalée PUIS sortie partielle PUIS erreur du prompt —
        # l'ordre FIFO exact d'acp-claude (finish_dead émet l'update
        # avant de solder les waiters).
        update(sid, {"sessionUpdate": "agent_process_exited",
                     "message": "claude process exited (exit status: 1)"})
        update(sid, {"sessionUpdate": "agent_message_chunk",
                     "content": {"type": "text", "text": "partial"}})
        time.sleep(0.05)
        err(mid, "claude process not running")
"#,
    )
    .unwrap();
    script
}

/// #518 review : mort du backend PENDANT session/load — la notice
/// `agent_process_exited` part AVANT la réponse ok du load (backend
/// mort en plein replay, adaptateur qui n'a pas revérifié). Le
/// démon doit traiter le spawn comme un échec de vivacité, pas un
/// succès « idle ».
fn fake_agent_dead_on_load(dir: &Path, fail_load: bool) -> PathBuf {
    let script = dir.join("fake-agent-dead-load.py");
    // fail_load=true reproduit l'acp-claude réel :notice PUIS Err du
    // load (handle_load revérifie is_dead après le replay). false =
    // adaptateur qui solde quand même le load en ok.
    let load_tail = if fail_load {
        r#"err(mid, "claude process exited during session/load")"#
    } else {
        r#"ok(mid, {"sessionId": sid})"#
    };
    std::fs::write(
        &script,
        r#"import sys, json

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def err(mid, message):
    print(json.dumps({"jsonrpc": "2.0", "id": mid,
        "error": {"code": -32000, "message": message}}), flush=True)

def update(sid, upd):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": sid, "update": upd}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        sid = params.get("sessionId")
        # Mort signalée PUIS load soldé — l'adaptateur n'a pas
        # revérifié is_dead() après le replay.
        update(sid, {"sessionUpdate": "agent_process_exited",
                     "message": "claude process exited (exit status: 1)"})
        LOAD_TAIL
    elif method == "session/new":
        ok(mid, {"sessionId": "new-native-1"})
    elif method == "session/prompt":
        print(json.dumps({"jsonrpc": "2.0", "id": mid,
            "error": {"code": -32000,
                      "message": "claude process not running"}}), flush=True)
"#
        .replace("LOAD_TAIL", load_tail),
    )
    .unwrap();
    script
}

/// Variante de `fake_agent_prompt_err` : le SECOND session/prompt émet
/// une sortie agent (agent_message_chunk) avant d'échouer — un retry
/// productif qui meurt en plein tour (#516).
fn fake_agent_prompt_err_after_output(dir: &Path, err_msg: &str) -> PathBuf {
    let script = dir.join("fake-agent-err-output.py");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, time

prompts = 0

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

def note(sid):
    print(json.dumps({{"jsonrpc": "2.0", "method": "session/update",
        "params": {{"sessionId": sid,
                   "update": {{"sessionUpdate": "agent_message_chunk",
                              "content": {{"type": "text",
                                          "text": "still working"}}}}}}}}),
          flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        prompts += 1
        if prompts == 2:
            note(params.get("sessionId"))
            time.sleep(0.05)
        err(mid, {err_msg:?})
"#
        ),
    )
    .unwrap();
    script
}

/// Faux agent « devin-like » au handshake LENT (#408) : session/new
/// tarde ~1,2 s à répondre — la fenêtre où le process est vivant
/// (is_alive, stdin posé) mais la session native pas encore liée.
/// Annonce une configOption « model » (default|swe-2-high) et une
/// « thought_level » PAR-MODÈLE (low|medium|high, défaut medium) ; le
/// set model renvoie des configOptions fraîches où thought_level est
/// RETOMBSTÉ à « medium » — comme Devin, qui réinitialise les options
/// par-modèle à chaque changement de modèle. Chaque requête est
/// loguée dans req.log (method + params).
fn fake_agent_slow_config(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-slow.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, time

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

def config_options(model, effort):
    return [
        {{"id": "model", "category": "model", "currentValue": model,
          "options": [{{"value": "default"}}, {{"value": "swe-2-high"}}]}},
        {{"id": "thought_level", "currentValue": effort,
          "options": [{{"value": "low"}}, {{"value": "medium"}},
                      {{"value": "high"}}]}}]

CURRENT_MODEL = ["default"]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/new":
        time.sleep(1.2)
        ok(mid, {{"sessionId": "new-native-1",
                 "configOptions": config_options("default", "medium")}})
    elif method == "session/set_config_option":
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model" and val == "swe-2-high":
            # Changement de modèle : thought_level retombe à son
            # défaut chez cet agent (options par-modèle).
            CURRENT_MODEL[0] = "swe-2-high"
            ok(mid, {{"configOptions": config_options("swe-2-high", "medium")}})
        elif cid == "thought_level":
            ok(mid, {{"configOptions": config_options(CURRENT_MODEL[0], val)}})
        else:
            ok(mid, {{}})
    elif method in ("session/set_model", "session/set_mode"):
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// Parse req.log : (index de ligne, configId, value) pour les
/// session/set_config_option, dans l'ordre d'arrivée.
fn config_option_calls(dir: &Path) -> Vec<(usize, String, String)> {
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap_or_default();
    log.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let e = serde_json::from_str::<serde_json::Value>(l).ok()?;
            if e["method"] != "session/set_config_option" {
                return None;
            }
            Some((
                i,
                e["params"]["configId"].as_str().unwrap_or("").to_string(),
                e["params"]["value"].as_str().unwrap_or("").to_string(),
            ))
        })
        .collect()
}

/// Faux agent « dérive modèle au 1er tour » (#496) : handshake rapide,
/// configOptions model (default|swe-2-high) + thought_level
/// (low|medium|high, défaut medium) ; le set model fait retomber
/// thought_level à « medium » (options par-modèle) ; le PREMIER
/// session/prompt annonce un config_option_update où le modèle a
/// rebasculé à « default » et l'effort à « medium » — la dérive
/// observée chez claude. req.log comme les autres fakes.
fn fake_agent_model_drift(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-model-drift.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

LOG = {log:?}
CURRENT_MODEL = ["default"]

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def config_options(model, effort):
    return [
        {{"id": "model", "category": "model", "currentValue": model,
          "options": [{{"value": "default"}}, {{"value": "swe-2-high"}}]}},
        {{"id": "thought_level", "currentValue": effort,
          "options": [{{"value": "low"}}, {{"value": "medium"}},
                      {{"value": "high"}}]}}]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "native-drift",
                 "configOptions": config_options("default", "medium")}})
    elif method == "session/set_config_option":
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model" and val == "swe-2-high":
            CURRENT_MODEL[0] = "swe-2-high"
            ok(mid, {{"configOptions": config_options("swe-2-high", "medium")}})
        elif cid == "thought_level":
            ok(mid, {{"configOptions": config_options(CURRENT_MODEL[0], val)}})
        else:
            ok(mid, {{}})
    elif method in ("session/set_model", "session/set_mode"):
        ok(mid, {{}})
    elif method == "session/prompt":
        # Dérive annoncée pendant le tour (#496) : le modèle rapporté
        # change et les options par-modèle retombent à leur défaut.
        print(json.dumps({{"jsonrpc": "2.0", "method": "session/update",
            "params": {{"sessionId": "native-drift",
                "update": {{"sessionUpdate": "config_option_update",
                    "configOptions": config_options("default", "medium")}}}}}}),
            flush=True)
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// Faux agent pour #408 review : session/new annonce les configOptions
/// « mode » (default|spawn-mode|user-mode) et « model »
/// (default|spawn-model|user-model). Le set_config_option
/// model=spawn-model (la valeur du spawn_cfg) BLOQUE ~1 s avant de
/// répondre — la fenêtre où une demande externe peut arriver après le
/// drain du handshake, pendant apply_spawn_config. req.log comme les
/// autres fakes.
fn fake_agent_blocking_spawn_cfg(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-block.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, time

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def config_options(model, mode):
    return [
        {{"id": "mode", "category": "mode", "currentValue": mode,
          "options": [{{"value": "default"}}, {{"value": "spawn-mode"}},
                      {{"value": "user-mode"}}]}},
        {{"id": "model", "category": "model", "currentValue": model,
          "options": [{{"value": "default"}}, {{"value": "spawn-model"}},
                      {{"value": "user-model"}}]}}]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/new":
        time.sleep(0.8)
        ok(mid, {{"sessionId": "new-native-1",
                 "configOptions": config_options("default", "default")}})
    elif method == "session/set_config_option":
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model" and val == "spawn-model":
            time.sleep(1.0)
            ok(mid, {{"configOptions": config_options("spawn-model", "default")}})
        else:
            ok(mid, {{}})
    elif method in ("session/set_model", "session/set_mode"):
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// #408 review P1+P2 : spawn_cfg demande model=spawn-model +
/// mode=spawn-mode ; PENDANT le RPC bloqué d'apply_spawn_config
/// (post-handshake, spawning encore vrai) l'utilisateur change pour
/// user-model/user-mode — plus récent, doit primer : les valeurs
/// spawn-* ne doivent pas être ré-imposées par-dessus, et les
/// demandes parquées après le drain du handshake doivent être
/// soldées par le drain final (toutes clés, pas seulement les
/// options par-modèle).
#[tokio::test]
async fn spawn_window_late_model_mode_win_over_spawn_cfg() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("spawnlate", "native-old3", None, None);
    let agent = fake_agent_blocking_spawn_cfg(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            Some(crate::session::SpawnCfg {
                mode: Some("spawn-mode".into()),
                model: Some("spawn-model".into()),
                quiet: false,
            }),
            SpawnHints::default(),
        )
        .await
    });
    // Attendre que apply_spawn_config ait ENVOYÉ le set model
    // spawn-model (logué à la réception — l'agent dort 1 s avant de
    // répondre) : la demande utilisateur arrive pendant le blocage.
    let log_path = dir.join("req.log");
    let mut sent = false;
    for _ in 0..400 {
        if std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .contains("spawn-model")
        {
            sent = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(sent, "spawn-model set_config_option never sent");
    // Fenêtre post-handshake : spawning vrai, native_session_id frais.
    assert!(s.is_spawning(), "expected still spawning");
    s.set_model("user-model")
        .await
        .expect("set_model during spawn");
    s.set_mode("user-mode")
        .await
        .expect("set_mode during spawn");
    let ok = spawn.await.unwrap().unwrap();
    assert!(ok && s.is_alive());
    // La dernière intention utilisateur prime : meta + agent.
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("user-model"));
    assert_eq!(s.meta_snapshot().mode.as_deref(), Some("user-mode"));
    let calls = config_option_calls(&dir);
    let model_calls: Vec<&str> = calls
        .iter()
        .filter(|(_, c, _)| c == "model")
        .map(|(_, _, v)| v.as_str())
        .collect();
    let mode_calls: Vec<&str> = calls
        .iter()
        .filter(|(_, c, _)| c == "mode")
        .map(|(_, _, v)| v.as_str())
        .collect();
    // spawn_cfg d'abord (apply_spawn_config), choix utilisateur
    // ensuite (drain final) — jamais l'inverse.
    assert_eq!(
        model_calls,
        vec!["spawn-model", "user-model"],
        "model order wrong: {calls:?}"
    );
    assert_eq!(
        mode_calls,
        vec!["spawn-mode", "user-mode"],
        "mode order wrong: {calls:?}"
    );
    // Rien de perdu en pending : tout a été soldé ce spawn.
    assert!(
        s.meta_snapshot().pending_config.is_empty(),
        "pending_config not drained: {:?}",
        s.meta_snapshot().pending_config
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #408 review P2 : spawn_cfg demande spawn-model/spawn-mode ; les
/// choix utilisateur user-model/user-mode sont parqués PENDANT le
/// handshake (session/new lent) → drainés par le drain du handshake,
/// PUIS apply_spawn_config ne doit PAS ré-imposer les valeurs de
/// création par-dessus (spawn_user_cfg) : les spawn-* ne doivent
/// jamais être envoyés.
#[tokio::test]
async fn spawn_window_user_choice_beats_spawn_cfg() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("spawnbeat", "native-old4", None, None);
    let agent = fake_agent_blocking_spawn_cfg(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            Some(crate::session::SpawnCfg {
                mode: Some("spawn-mode".into()),
                model: Some("spawn-model".into()),
                quiet: false,
            }),
            SpawnHints::default(),
        )
        .await
    });
    // Fenêtre handshake : process vivant, spawning vrai, session/new
    // encore en vol (0,8 s de sleep côté agent).
    for _ in 0..200 {
        if s.is_alive() && s.is_spawning() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    s.set_model("user-model")
        .await
        .expect("set_model during spawn");
    s.set_mode("user-mode")
        .await
        .expect("set_mode during spawn");
    let ok = spawn.await.unwrap().unwrap();
    assert!(ok && s.is_alive());
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("user-model"));
    assert_eq!(s.meta_snapshot().mode.as_deref(), Some("user-mode"));
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap();
    // Les valeurs de création ne sont JAMAIS parties : l'intention
    // utilisateur plus récente a primé sur spawn_cfg.
    assert!(
        !log.contains("spawn-model") && !log.contains("spawn-mode"),
        "spawn_cfg re-imposed over user choice: {log}"
    );
    let calls = config_option_calls(&dir);
    assert!(
        calls
            .iter()
            .any(|(_, c, v)| c == "model" && v == "user-model"),
        "user-model not applied: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(_, c, v)| c == "mode" && v == "user-mode"),
        "user-mode not applied: {calls:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent pour les tests de concurrence #408 round 2 : annonce
/// mode/model/thought_level et suit l'état courant dans ses réponses
/// configOptions. Comportements déclenchés par la VALEUR :
/// - thought_level=low : dort 1 s puis répond une erreur transitoire
///   (échec retentable, pas un refus de résolution) ;
/// - thought_level=high : la 2e occurrence dort 1,2 s (la ré-affirmation
///   du replay post-set-model — la fenêtre où une demande externe peut
///   parquer) ;
/// - model : change CURRENT_MODEL et remet thought_level à « medium »
///   (options par-modèle remises à défaut à chaque set model).
fn fake_agent_race_config(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-race.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, time

LOG = {log:?}
STATE = {{"model": "default", "mode": "default",
          "thought": "medium", "high_count": 0}}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

def config_options():
    return [
        {{"id": "mode", "category": "mode", "currentValue": STATE["mode"],
          "options": [{{"value": "default"}}, {{"value": "late-mode"}}]}},
        {{"id": "model", "category": "model", "currentValue": STATE["model"],
          "options": [{{"value": "default"}}, {{"value": "spawn-model"}},
                      {{"value": "late-model"}}]}},
        {{"id": "thought_level", "currentValue": STATE["thought"],
          "options": [{{"value": "low"}}, {{"value": "medium"}},
                      {{"value": "high"}}]}}]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/new":
        time.sleep(1.2)
        ok(mid, {{"sessionId": "new-native-1",
                 "configOptions": config_options()}})
    elif method == "session/set_config_option":
        cid = params.get("configId")
        val = params.get("value")
        if cid == "thought_level" and val == "low":
            time.sleep(1.0)
            err(mid, "transient boom")
        elif cid == "thought_level" and val == "high":
            STATE["high_count"] += 1
            if STATE["high_count"] == 2:
                time.sleep(1.2)
            STATE["thought"] = "high"
            ok(mid, {{"configOptions": config_options()}})
        elif cid == "model":
            STATE["model"] = val
            STATE["thought"] = "medium"
            ok(mid, {{"configOptions": config_options()}})
        elif cid == "mode":
            STATE["mode"] = val
            ok(mid, {{"configOptions": config_options()}})
        else:
            ok(mid, {{}})
    elif method in ("session/set_model", "session/set_mode"):
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// Attend que req.log contienne `n` occurrences d'un set_config_option
/// `(cid, val)` — le fake logue À LA RÉCEPTION, donc la ligne est là
/// pendant que l'agent dort sur le RPC.
async fn wait_config_calls(dir: &Path, cid: &str, val: &str, n: usize) {
    for _ in 0..600 {
        let count = config_option_calls(dir)
            .iter()
            .filter(|(_, c, v)| c == cid && v == val)
            .count();
        if count >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("timeout waiting for {n} call(s) {cid}={val}");
}

/// #408 review round 2 : une demande model/mode parquée PENDANT le
/// replay final (RPC thought_level=high bloqué) doit être soldée dans
/// la même fenêtre de spawn — sinon elle attend le prochain spawn et
/// le 1er prompt peut partir sous l'ancien modèle.
#[tokio::test]
async fn spawn_window_park_during_replay_is_settled() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("spawnreplay", "native-old5", None, None);
    let agent = fake_agent_race_config(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            Some(crate::session::SpawnCfg {
                mode: None,
                model: Some("spawn-model".into()),
                quiet: false,
            }),
            SpawnHints::default(),
        )
        .await
    });
    // Penser thought_level=high pendant le handshake (session/new
    // dort 1,2 s) : drain l'applique, apply_spawn_config change le
    // modèle → l'agent remet thought_level à medium → le replay de la
    // boucle settle re-pousse high (2e occurrence = bloquée 1,2 s).
    for _ in 0..200 {
        if s.is_alive() && s.is_spawning() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    s.set_config_option("thought_level", "high")
        .await
        .expect("park thought_level during spawn");
    // La 2e poussée high est EN VOL (agent endormi) : parquer
    // model/mode maintenant — fenêtre du replay final.
    wait_config_calls(&dir, "thought_level", "high", 2).await;
    s.set_model("late-model")
        .await
        .expect("set_model during replay");
    s.set_mode("late-mode")
        .await
        .expect("set_mode during replay");
    let ok = spawn.await.unwrap().unwrap();
    assert!(ok && s.is_alive());
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("late-model"));
    assert_eq!(s.meta_snapshot().mode.as_deref(), Some("late-mode"));
    assert!(
        s.meta_snapshot().pending_config.is_empty(),
        "pending_config not drained: {:?}",
        s.meta_snapshot().pending_config
    );
    let calls = config_option_calls(&dir);
    // Les demandes arrivées pendant le replay ont été appliquées
    // APRÈS lui (et pas au prochain spawn).
    let replay_pos = calls
        .iter()
        .filter(|(_, c, v)| c == "thought_level" && v == "high")
        .nth(1)
        .map(|(i, _, _)| *i)
        .expect("replay high missing");
    let late_model_pos = calls
        .iter()
        .find(|(_, c, v)| c == "model" && v == "late-model")
        .map(|(i, _, _)| *i)
        .expect("late-model never sent");
    let late_mode_pos = calls
        .iter()
        .find(|(_, c, v)| c == "mode" && v == "late-mode")
        .map(|(i, _, _)| *i)
        .expect("late-mode never sent");
    assert!(
        late_model_pos > replay_pos && late_mode_pos > replay_pos,
        "late config not applied after replay: {calls:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #408 review round 2 : le retry du drain du handshake ne doit pas
/// ré-écraser une intention plus récente. low est drainé puis son RPC
/// échoue transitoirement ; high est parqué PENDANT le RPC — high doit
/// être appliquée, pas low.
#[tokio::test]
async fn spawn_window_retry_keeps_newer_intent() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("spawnretry", "native-old6", None, None);
    let agent = fake_agent_race_config(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
    });
    for _ in 0..200 {
        if s.is_alive() && s.is_spawning() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Penser low pendant le handshake → drain du handshake le solde ;
    // son RPC dort 1 s puis échoue.
    s.set_config_option("thought_level", "low")
        .await
        .expect("park thought_level=low");
    // Le RPC low est EN VOL : parquer high — intention plus récente.
    wait_config_calls(&dir, "thought_level", "low", 1).await;
    s.set_config_option("thought_level", "high")
        .await
        .expect("park thought_level=high");
    let ok = spawn.await.unwrap().unwrap();
    assert!(ok && s.is_alive());
    let calls = config_option_calls(&dir);
    let efforts: Vec<&str> = calls
        .iter()
        .filter(|(_, c, _)| c == "thought_level")
        .map(|(_, _, v)| v.as_str())
        .collect();
    // low tentée une seule fois (échec transitoire soldé) puis high —
    // jamais low ré-inséré par-dessus la demande plus récente.
    assert_eq!(
        efforts,
        vec!["low", "high"],
        "effort order wrong: {calls:?}"
    );
    assert!(
        s.meta_snapshot().pending_config.is_empty(),
        "stale pending_config: {:?}",
        s.meta_snapshot().pending_config
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Kinds du journal (même lecture que `kinds` de session/tests.rs —
/// dupliquée : les helpers de tests ne sont pas partagés entre
/// sous-modules).
fn journal_kinds(dir: &Path) -> Vec<&'static str> {
    let j = Journal::open(dir).unwrap();
    j.read_page(dir, None, 200)
        .unwrap()
        .iter()
        .map(|e| e.kind.type_tag())
        .collect()
}

fn script_texts(dir: &Path) -> Vec<String> {
    let j = Journal::open(dir).unwrap();
    j.read_page(dir, None, 200)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::System { text, .. } | EventKind::Error { message: text } => {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

/// Un python disponible ? Sans lui le faux agent ne peut pas
/// tourner — le test s'auto-skip plutôt que d'échouer sur un env.
fn python() -> Option<String> {
    for c in ["python3", "python"] {
        if std::process::Command::new(c)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Some(c.to_string());
        }
    }
    None
}

#[test]
fn load_err_classification() {
    // Session verrouillée/transitoire → pas de repli.
    for m in [
        "acp session/load: already open in another process",
        "resource is busy",
        "timed out waiting for session lock",
        "Session LOCKED by tui",
        // Mort du backend en plein load (#518) : transitoire — le
        // respawn borné retente le load, pas de repli session/new.
        "acp session/load: claude process exited during session/load",
        "claude process not running",
        "agent exited",
    ] {
        assert!(load_err_keeps_native(m), "{m}");
    }
    // Session définitivement perdue → repli session/new.
    for m in [
        "acp session/load: Session not found",
        "No such session",
        "unknown session id",
        "internal error",
        "EOF",
    ] {
        assert!(!load_err_keeps_native(m), "{m}");
    }
}

/// #575 : seul le timeout du session/load LUI-MÊME désarme le retry —
/// une borne déterministe retomberait sur le même mur au second
/// essai. Les timeouts d'initialize/session/new et les erreurs load
/// non-timeout gardent le retry borné.
#[test]
fn session_load_timeout_classification() {
    for m in [
        "session/load: acp session/load: timeout — 300 s without agent or process activity",
        "session/load: acp session/load: timeout — max 1800 s exceeded",
        "acp session/load: timeout — no response after 60 s",
    ] {
        assert!(session_load_timeout(m), "{m}");
    }
    for m in [
        "initialize: acp initialize: timeout — 60 s",
        "session/new: acp session/new: timeout — 180 s",
        "session/load: acp session/load: channel closed",
        "session/load: acp session/load: Session not found",
        // Timeout LOCAL seulement (« acp session/load: timeout — ») :
        // une erreur applicative transitoire du load reste retentable,
        // et le repli session/new après perte de contexte garde son
        // retry borné — son contexte mentionne « session/load » sans
        // que ce soit la méthode en timeout.
        "session/load: acp session/load: timeout",
        "session/load: timeout waiting for session lock",
        "session/new (fallback after session/load): acp session/new: timeout — no response after 180 s",
        "agent exited during init",
    ] {
        assert!(!session_load_timeout(m), "{m}");
    }
}

/// Faux agent « session/load à comportement scripté » (#575) :
/// `mode` = "hang" (le load dort sans rien émettre — agent muet ET
/// inerte) ou "busy" (le load boucle en CPU ~2,5 s sans rien émettre
/// — agent muet mais vivant). Chaque requête est loguée dans
/// req.log.
fn fake_agent_load_mode(dir: &Path, mode: &str) -> PathBuf {
    let script = dir.join(format!("fake-agent-load-{mode}.py"));
    let log = dir.join("req.log");
    let load_branch = match mode {
        "hang" => r#"time.sleep(60)"#,
        "busy" => {
            r#"t0 = time.time()
        while time.time() - t0 < 2.5:
            pass"#
        }
        other => panic!("unknown load mode {other}"),
    };
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, time

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        {load_branch}
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string(),
            load_branch = load_branch,
        ),
    )
    .unwrap();
    script
}

fn load_bounds(idle_secs: u64, max_secs: u64) -> SpawnHints {
    SpawnHints {
        load_idle: Some(std::time::Duration::from_secs(idle_secs)),
        load_max: Some(std::time::Duration::from_secs(max_secs)),
        ..Default::default()
    }
}

/// #575 : un agent muet ET inerte (ni ligne ACP, ni jiffies CPU)
/// pendant `load_idle` est tué — et le timeout session/load ne doit
/// PAS être retenté (même borne déterministe → même échec, burn de
/// spawns). Un seul session/load dans req.log.
#[tokio::test]
async fn load_silent_inert_agent_killed_once() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("loadhang", "native-hang");
    let agent = fake_agent_load_mode(&dir, "hang");
    let cmd = vec![py, agent.display().to_string()];
    let r = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-hang".into()),
            true,
            json!([]),
            None,
            load_bounds(1, 30),
        )
        .await;
    let e = format!("{:#}", r.unwrap_err());
    assert!(e.contains("session/load") && e.contains("timeout"), "{e}");
    assert!(!s.is_alive(), "agent should have been killed");
    // Une seule tentative : le retry à bornes identiques était voué
    // au même échec — la sysline agent_init_no_retry le trace.
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap_or_default();
    assert_eq!(
        log.lines().filter(|l| l.contains("session/load")).count(),
        1,
        "session/load retried: {log}"
    );
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("not retrying the same bounds")),
        "no-retry sysline missing: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #575 : un agent MUET mais qui calcule (jiffies CPU du groupe en
/// hausse, aucune ligne ACP) survit à `load_idle` — le signal de vie
/// indépendant de l'émission. Le load aboutit.
#[tokio::test]
async fn load_busy_cpu_agent_survives_idle() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("loadbusy", "native-busy");
    let agent = fake_agent_load_mode(&dir, "busy");
    let cmd = vec![py, agent.display().to_string()];
    let t0 = std::time::Instant::now();
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-busy".into()),
            true,
            json!([]),
            None,
            // idle 1 s < busy-loop 2,5 s : sans le signal CPU le load
            // serait tué ; le plafond 30 s laisse la marge.
            load_bounds(1, 30),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    assert!(
        t0.elapsed() >= std::time::Duration::from_millis(2200),
        "busy loop should have outlived the 1 s idle bound"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bug remonté : restart démon → session/load « Session not found »
/// → session coincée à vie. Le spawn doit dégrader en session/new
/// sur le même process : session utilisable, journal conservé,
/// ligne système explicative, native_session_id remplacé.
#[tokio::test]
async fn spawn_load_falls_back_to_new() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("fallback", "gone-native");
    let agent = fake_agent(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("gone-native".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok);
    assert!(s.is_alive());
    // L'id natif a été remplacé par celui de la session/new.
    assert_eq!(
        s.meta_snapshot().native_session_id.as_deref(),
        Some("new-native-1")
    );
    let texts = script_texts(&dir);
    assert!(
        texts.iter().any(|t| t.contains("native session lost")),
        "fallback sysline missing: {texts:?}"
    );
    // La session reste utilisable : un prompt part, aucun
    // « prompt failed » ne retombe (le faux agent répond end_turn).
    s.send_prompt("ping", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let texts = script_texts(&dir);
    assert!(
        !texts.iter().any(|t| t.contains("prompt failed")),
        "prompt failed after fallback: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bug remonté : sleep d'une session bypass → session/load rapporte
/// le mode persisté côté agent (« default ») qui écrasait meta.mode
/// sans rien re-pousser → l'agent restait en mode par défaut. Le
/// reconcile post-handshake doit envoyer session/set_config_option
/// « mode »=bypass et garder meta.mode sur la valeur demandée.
#[tokio::test]
async fn load_mode_mismatch_is_repushed() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("modefix", "native-mode", Some("bypass"), None);
    let agent = fake_agent_mode_report(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-mode".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    // meta.mode reste sur la valeur demandée — pas le « default »
    // rapporté (sinon spawn_args/env repartent faux au prochain
    // réveil).
    assert_eq!(s.meta_snapshot().mode.as_deref(), Some("bypass"));
    // Le mode a été re-poussé vers l'agent : set_config_option ou
    // set_mode avec « bypass » doit apparaître dans req.log.
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap();
    assert!(
        log.contains("\"session/set_config_option\"") && log.contains("\"bypass\"")
            || log.contains("\"session/set_mode\"") && log.contains("\"bypass\""),
        "mode not re-pushed: {log}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// session/load échoue ET session/new aussi → spawn en échec, mais
/// le process ne doit pas rester zombie : is_alive faux (sinon
/// « already » au resume et « working » au send, tous deux en
/// échec « Session not found » — l'état mensonger remonté).
#[tokio::test]
async fn failed_handshake_leaves_no_zombie() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("zombie", "gone-native");
    let agent = fake_agent(&dir, true);
    let cmd = vec![py, agent.display().to_string()];
    let r = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("gone-native".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await;
    assert!(r.is_err());
    // Pas de process survivant → resume/send pourront retenter.
    assert!(!s.is_alive());
    // Laisser le reader digérer l'exit : l'exit du process tué par
    // le handshake ne doit produire ni « agent process exited » ni
    // dead — l'état appartient à l'appelant (ici : interrupted).
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(s.meta_snapshot().state, "interrupted");
    let texts = script_texts(&dir);
    assert!(
        !texts.iter().any(|t| t.contains("agent process exited")),
        "exit not suppressed: {texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Liaison morte en pleine vie : l'agent était bound (« live-native »
/// chargé au spawn) puis session/prompt répond « Session not found »
/// — le process ne peut plus rien servir pour cette session. Le
/// tuer rend is_alive faux → resume/« already » débloqués ; l'exit
/// normal (dead + « agent process exited ») s'applique : honnête.
#[tokio::test]
async fn lost_binding_kills_process() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("binding", "live-native");
    let agent = fake_agent(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("live-native".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("ping", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!s.is_alive());
    assert_eq!(s.meta_snapshot().state, "dead");
    let texts = script_texts(&dir);
    assert!(
        texts.iter().any(|t| t.contains("prompt failed")),
        "prompt failure not journaled: {texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #395 : session claude avec configOptions « model » partielles +
/// extras available_models → sélectionner un extra ne produit plus
/// « set_config_option model unknown » : la valeur est routée vers
/// session/set_model (canal des availableModels). Un id hors des deux
/// listes garde une erreur explicite ; un refus backend est propagé
/// avec sa cause, sans repli « /model » (réservé à method-not-found).
#[tokio::test]
async fn model_extras_route_to_set_model() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("modelextra", "native-models");
    let agent = fake_agent_models(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let hints = SpawnHints {
        extra_models: vec![
            "claude-opus-5".into(),
            "claude-sonnet-5".into(),
            "claude-bad-backend".into(),
        ],
        ..Default::default()
    };
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-models".into()),
            true,
            json!([]),
            None,
            hints,
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    // Sanity : extras bien fusionnés dans available_models, absents
    // des options de la configOption « model ».
    {
        let m = s.meta_snapshot();
        assert!(m.available_models.iter().any(|v| v == "claude-opus-5"));
        let opts = m
            .config_options
            .iter()
            .find(|o| o.id == "model")
            .map(|o| {
                o.options
                    .iter()
                    .map(|x| x.value.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert!(opts.contains(&"opus".to_string()) && !opts.contains(&"claude-opus-5".to_string()));
    }
    // Extra via le chemin set_config_option (celui du bug) → set_model.
    s.set_config_option("model", "claude-opus-5").await.unwrap();
    // Extra via set_model → set_model aussi.
    s.set_model("claude-sonnet-5").await.unwrap();
    // Options officielles → canal set_config_option.
    s.set_config_option("model", "opus").await.unwrap();
    s.set_model("sonnet").await.unwrap();
    // Id hors des deux listes → erreur explicite des deux côtés.
    assert!(s.set_config_option("model", "no-such-model").await.is_err());
    assert!(s.set_model("no-such-model").await.is_err());
    // Refus backend propagé avec sa cause — pas de repli /model.
    let e = s.set_model("claude-bad-backend").await.unwrap_err();
    assert!(
        format!("{e:#}").contains("Unable to validate model"),
        "backend cause lost: {e:#}"
    );
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap();
    let entries: Vec<serde_json::Value> = log
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let set_model_ids: Vec<&str> = entries
        .iter()
        .filter(|e| e["method"] == "session/set_model")
        .filter_map(|e| e["params"]["modelId"].as_str())
        .collect();
    for v in ["claude-opus-5", "claude-sonnet-5", "claude-bad-backend"] {
        assert!(
            set_model_ids.contains(&v),
            "{v} not sent via set_model: {log}"
        );
    }
    // Jamais de set_config_option pour une valeur hors options.
    for e in &entries {
        if e["method"] == "session/set_config_option" {
            let v = e["params"]["value"].as_str().unwrap_or("");
            assert!(
                !v.starts_with("claude-"),
                "extra via set_config_option: {e}"
            );
        }
    }
    // Aucun prompt « /model » : le repli est réservé à method-not-found.
    assert!(
        !entries.iter().any(|e| e["method"] == "session/prompt"),
        "unexpected /model fallback: {log}"
    );
    // Erreur de garde explicite journalisée pour l'id inconnu.
    assert!(
        script_texts(&dir)
            .iter()
            .any(|t| t.contains("unknown") && t.contains("no-such-model")),
        "missing unknown-model error"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #403 cause 1 : la livraison émet `queue_changed` — le client vide
/// le bandeau de file sur ce signal, sans dépendre d'une transition
/// d'état (un tour enchaîné peut ne produire aucun status_changed
/// visible). Et cause 2, sémantique (a) : un tour qui échoue sur un
/// kind terminal (auth) ne remet PAS le message en file — il reste
/// journalisé comme envoyé, la file ne montre plus que l'attente
/// réelle.
#[tokio::test]
async fn queue_delivery_and_terminal_failure() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("qfail-auth", "native-auth");
    let agent = fake_agent_prompt_err(&dir, "HTTP 401 unauthorized: token expired");
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-auth".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("hello", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    // Kind terminal (auth) : PAS de remise en file — la file est vide,
    // le message reste journalisé comme un envoi échoué.
    assert!(s.queue_snapshot_flagged().0.is_empty());
    assert!(s.error_held());
    assert_eq!(s.meta_snapshot().last_error.as_ref().unwrap().kind, "auth");
    let ks = journal_kinds(&dir);
    // enqueue + pop de livraison = 2 signaux ; pas de ré-enfilement.
    assert_eq!(
        ks.iter().filter(|k| **k == "queue_changed").count(),
        2,
        "{ks:?}"
    );
    assert!(ks.contains(&"user_message"), "{ks:?}");
    assert!(ks.contains(&"error"), "{ks:?}");
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #403 cause 2 : `rate_limit` GARDE la remise en file — le timer de
/// retry du hold rejoue un vrai tour (ne pas casser le retry qui
/// dépend de la remise en tête de file).
#[tokio::test]
async fn queue_rate_limit_still_requeued() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("qfail-rl", "native-rl");
    let agent = fake_agent_prompt_err(&dir, "HTTP 429 rate limit exceeded");
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-rl".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("retry me", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    // rate_limit : le message fautif est remis en tête — le retry
    // programmé le rejouera.
    assert_eq!(s.queue_snapshot_flagged().0, vec!["retry me".to_string()]);
    assert!(s.error_held());
    assert_eq!(
        s.meta_snapshot().last_error.as_ref().unwrap().kind,
        "rate_limit"
    );
    let ks = journal_kinds(&dir);
    // enqueue + pop + ré-enfilement = 3 signaux.
    assert_eq!(
        ks.iter().filter(|k| **k == "queue_changed").count(),
        3,
        "{ks:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #516 : un retry qui produit réellement (sortie agent) puis meurt en
/// plein tour prouve que l'incapacité précédente est levée — la série
/// d'erreurs repart à zéro (at/now, count=1) au lieu de conserver
/// l'horodatage du premier échec de la série.
#[tokio::test]
async fn error_series_resets_after_productive_retry() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("series-productive", "native-516");
    let agent = fake_agent_prompt_err_after_output(&dir, "HTTP 429 rate limit exceeded");
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-516".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());

    // 1er tour : échec immédiat sans sortie → série initiale.
    s.send_prompt("first", false, false).await.unwrap();
    for _ in 0..200 {
        if s.error_held() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(s.error_held());
    let le1 = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le1.kind, "rate_limit");
    assert_eq!(le1.count, 1);
    let at1 = le1.at.clone();

    // Fenêtre de retry expirée : sans solde de série, le prochain
    // échec compterait 2 et garderait `at1`.
    s.meta.lock().unwrap().last_error.as_mut().unwrap().retry_at = Some(0);

    // Reprise forcée : le 2e tour émet une sortie agent puis échoue.
    s.send_prompt("second", true, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(s.error_held());
    let le2 = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le2.kind, "rate_limit");
    assert_eq!(le2.count, 1, "productive retry must start a fresh series");
    assert_ne!(le2.at, at1);

    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #518 review : mort signalée en plein tour (notice FIFO avant
/// l'erreur du prompt) avec sortie partielle (`produced` →
/// clear_last_error). La session ne doit NI repasser à idle NI perdre
/// last_error `dead` : la mort reste visible et éligible à la
/// reprise (watchdog DeadBackend / orchestrateur), le prompt fautif
/// est ré-enfilé pour le respawn, et la sysline n'est pas dupliquée
/// par le second signal.
#[tokio::test]
async fn agent_process_exited_survives_prompt_error() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("dead-backend", "native-dead");
    let agent = fake_agent_dead_backend(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-dead".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("boom", false, false).await.unwrap();
    // Tour soldé : notice + erreur « process not running » traitées.
    for _ in 0..300 {
        if s.agent_dead() && !s.is_alive() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(s.agent_dead(), "backend mort non marqué");
    assert!(!s.is_alive(), "is_alive doit tomber sur backend mort");
    let m = s.meta_snapshot();
    assert_eq!(m.state, "error", "la mort ne doit pas finir en idle");
    let le = m.last_error.expect("last_error dead attendu");
    assert_eq!(le.kind, "dead");
    assert_eq!(le.count, 1);
    // Le prompt fautif est ré-enfilé (le respawn drainera) — une
    // seule entrée, pas de doublon.
    assert_eq!(s.queue_snapshot_flagged().0, vec!["boom".to_string()]);
    // Pas de hold_error sur la voie dead : c'est le respawn watchdog
    // (dead_respawn_req) qui répare, pas un timer de retry.
    assert!(!s.error_held());
    assert!(s.take_dead_respawn_request(), "demande de respawn attendue");
    assert!(!s.take_dead_respawn_request());
    // Sysline unique malgré les deux signaux (notice + échec de tour).
    let raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    assert_eq!(
        raw.matches("\"agent_process_exited\"").count(),
        1,
        "sysline dupliquée: {raw}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #518 review round 3 : mort du backend PENDANT session/load — la
/// notice arrive avant la réponse ok du load, pendant la fenêtre
/// `spawning` où `dead_respawn_warranted` refuse (un tick watchdog a
/// pu consommer la demande). Le spawn ne doit PAS être soldé en
/// succès « idle » sans trace : agent_dead reste, last_error `dead`
/// restauré, dead_respawn_req RÉ-ARMÉE pour le prochain tick, état
/// error — sinon la session resterait zombie sans aucune reprise.
#[tokio::test]
async fn agent_process_exited_during_load_keeps_dead() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("dead-load", "native-dead-load");
    let agent = fake_agent_dead_on_load(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    // Le spawn retourne une fois le handshake soldé — la notice a
    // été lue avant la réponse du load (FIFO stdout).
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-dead-load".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok, "le spawn adaptateur a abouti (load ok)");
    // Laisse le reader traiter la notice avant le ok du load.
    for _ in 0..300 {
        if s.agent_dead() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(s.agent_dead(), "mort pendant load non marquée");
    assert!(!s.is_alive(), "is_alive doit tomber sur backend mort");
    let m = s.meta_snapshot();
    assert_eq!(
        m.state, "error",
        "un spawn sur backend mort ne doit pas finir en idle"
    );
    let le = m.last_error.expect("last_error dead attendu");
    assert_eq!(le.kind, "dead");
    // La demande de respawn a été ré-armée en fin de spawn — un tick
    // watchdog pendant la fenêtre spawning a pu la consommer.
    assert!(
        s.take_dead_respawn_request(),
        "dead_respawn_req doit être ré-armée après un spawn sur backend mort"
    );
    assert!(!s.take_dead_respawn_request());
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #518 review round 4 : mort du backend pendant session/load avec
/// load soldé en ERREUR (vrai acp-claude : handle_load revérifie
/// is_dead après le replay). Le handshake ne doit PAS replier sur
/// session/new — ce serait une perte du contexte natif et un
/// agent_dead non réinitialisé condamnerait le backend frais. Le
/// spawn échoue, la session garde son native_session_id, et
/// dead_respawn_req reste armée pour le respawn borné.
#[tokio::test]
async fn agent_process_exited_load_error_keeps_native() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("dead-load-err", "native-dead-load-err");
    // Session déjà chargée par le passé : son contexte natif est en
    // meta — le repli session/new l'écraserait avec « new-native-1 ».
    s.meta.lock().unwrap().native_session_id = Some("native-dead-load-err".into());
    let agent = fake_agent_dead_on_load(&dir, true);
    let cmd = vec![py, agent.display().to_string()];
    // spawn_attempts retente une fois sur un nouveau process : les
    // deux essais voient la mort pendant le load → Err global.
    let r = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-dead-load-err".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await;
    assert!(r.is_err(), "un load sur backend mort ne doit pas aboutir");
    for _ in 0..300 {
        if s.agent_dead() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(s.agent_dead(), "mort pendant load non marquée");
    assert!(!s.is_alive());
    let m = s.meta_snapshot();
    // Contexte natif PRÉSERVÉ : jamais de repli session/new.
    assert_eq!(
        m.native_session_id.as_deref(),
        Some("native-dead-load-err"),
        "le repli session/new ne doit pas avoir écrasé le contexte"
    );
    assert!(
        s.take_dead_respawn_request(),
        "dead_respawn_req doit survivre à l'échec de spawn"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent « tour long + steer » (#469) : le PREMIER session/prompt
/// ne répond jamais (tour en vol → busy durable, prompts suivants
/// concurrents) ; les suivants répondent `end_turn` (`refuse=false`)
/// ou une erreur JSON-RPC (`refuse=true` — steer refusé). Le process
/// continue de lire stdin : le steer arrive pendant le tour.
fn fake_agent_steer(dir: &Path, refuse: bool) -> PathBuf {
    fake_agent_steer_hang(dir, refuse, 1)
}

/// Variante : les `hang` premiers session/prompt ne répondent jamais
/// (tours bloqués) — permet de garder un steer en vol pendant un
/// sleep/clear (#469 review).
fn fake_agent_steer_hang(dir: &Path, refuse: bool, hang: usize) -> PathBuf {
    let script = dir.join("fake-agent-steer.py");
    let verdict = if refuse {
        r#"err(mid, "cannot inject into running turn")"#
    } else {
        r#"ok(mid, {"stopReason": "end_turn"})"#
    };
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

prompts = 0

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        prompts += 1
        if prompts <= {hang}:
            continue  # tour principal : jamais de réponse
        {verdict}
"#
        ),
    )
    .unwrap();
    script
}

/// Variante « steer à réponse conditionnée » (#469 review) : le 1er
/// prompt ne répond jamais (tour en vol) ; le steer (2e prompt)
/// n'émet son verdict (Ok/Err) qu'une fois le fichier `go` créé —
/// permet de stamper un reset de contexte pendant que le
/// session/prompt du steer est réellement en vol.
fn fake_agent_steer_gated(dir: &Path, refuse: bool) -> PathBuf {
    let script = dir.join("fake-agent-steer-gated.py");
    let go = dir.join("go");
    let verdict = if refuse {
        r#"err(mid, "cannot inject into running turn")"#
    } else {
        r#"ok(mid, {"stopReason": "end_turn"})"#
    };
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, os, time

prompts = 0
GO = r"{go}"

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        prompts += 1
        if prompts == 1:
            continue  # tour principal : jamais de réponse
        while not os.path.exists(GO):
            time.sleep(0.02)  # steer : verdict sur déblocage
        {verdict}
"#,
            go = go.display()
        ),
    )
    .unwrap();
    script
}

/// Faux agent « steers jumeaux » (#498 review) : le 1er prompt pend
/// (tour en vol) ; le steer A (prompt 2) est lu puis REFUSÉ sur `go1`,
/// après quoi l'agent n'ouvre plus stdin tant que `go2` est absent —
/// la ligne du steer B (très longue, > tampon pipe) reste bloquée en
/// écriture côté daemon ; le prompt 3 (B) est accepté ensuite. Sert à
/// vérifier que le verdict du steer A ne solde pas l'entrée
/// steer_pending du jumeau B au même texte.
fn fake_agent_steer_twins(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-steer-twins.py");
    let go1 = dir.join("go1");
    let go2 = dir.join("go2");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, os, time

prompts = 0
GO1 = r"{go1}"
GO2 = r"{go2}"

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        prompts += 1
        if prompts == 1:
            continue  # tour principal : jamais de réponse
        if prompts == 2:
            # steer A : lu, refusé sur go1 — puis plus rien n'est lu
            # tant que go2 est absent (ligne de B bloquée en écriture).
            while not os.path.exists(GO1):
                time.sleep(0.02)
            err(mid, "cannot inject into running turn")
            while not os.path.exists(GO2):
                time.sleep(0.02)
            continue
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            go1 = go1.display(),
            go2 = go2.display()
        ),
    )
    .unwrap();
    script
}

/// Faux agent « steer refusé puis tour principal terminé » (#498
/// review) : le 1er prompt attend le fichier `go` puis répond
/// end_turn ; le steer (2e prompt, lu après) est REFUSÉ ; tout
/// prompt suivant (la remise en file drainée) est accepté. Chaque
/// session/prompt reçu est loggé (texte) dans `prompts.log` — permet
/// de vérifier que le message refusé est réellement relivré.
fn fake_agent_steer_refused_then_drain(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-steer-drain.py");
    let go = dir.join("go");
    let log = dir.join("prompts.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, os, time

prompts = 0
GO = r"{go}"
LOG = r"{log}"

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        prompts += 1
        pr = params.get("prompt") or []
        text = pr[0].get("text", "") if pr else ""
        with open(LOG, "a") as f:
            f.write(text + "\n")
        if prompts == 1:
            while not os.path.exists(GO):
                time.sleep(0.02)  # tour principal : fin sur `go`
            ok(mid, {{"stopReason": "end_turn"}})
        elif prompts == 2:
            err(mid, "cannot inject into running turn")
        else:
            ok(mid, {{"stopReason": "end_turn"}})
"#,
            go = go.display(),
            log = log.display()
        ),
    )
    .unwrap();
    script
}

/// Faux agent « steer + texte agent répété » (#469 review) : le
/// PREMIER prompt émet un chunk « Done » puis un tool_call (flush →
/// AgentText « Done » journalisé, ancre anti-doublon armée) et reste
/// en vol ; le steer (2e prompt) émet le MÊME « Done » puis
/// end_turn — sans reset d'ancre au démarrage du steer, le second
/// « Done » serait dédupliqué à tort.
fn fake_agent_steer_dup(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-steer-dup.py");
    std::fs::write(
        &script,
        r#"import sys, json

prompts = 0

def note(mid, text):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": "native-steer-dup",
                   "update": {"sessionUpdate": "agent_message_chunk",
                              "content": {"type": "text", "text": text}}}}),
          flush=True)

def tool(mid):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": "native-steer-dup",
                   "update": {"sessionUpdate": "tool_call",
                              "toolCallId": "t1", "title": "t",
                              "kind": "execute", "status": "in_progress"}}}),
          flush=True)

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        ok(mid, {"sessionId": params.get("sessionId")})
    elif method == "session/new":
        ok(mid, {"sessionId": "native-steer-dup"})
    elif method == "session/prompt":
        prompts += 1
        if prompts == 1:
            note(mid, "Done")
            tool(mid)      # flush → AgentText "Done" journalisé
            continue       # tour principal : jamais de réponse
        note(mid, "Done")  # sortie du tour steer : même texte
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

/// AgentText « Done » du journal — pour le test anti-doublon steer.
fn agent_done_count(dir: &Path) -> usize {
    let j = Journal::open(dir).unwrap();
    j.read_page(dir, None, 200)
        .unwrap()
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::AgentText { text } if text == "Done"))
        .count()
}

/// Séquence ordonnée des UserMessage (tag "um"/"um-steer") et
/// AgentText du journal — pour asserter que la bulle steer précède
/// sa réponse même quand le texte était déjà accumulé (#469).
fn journal_um_at_seq(dir: &Path) -> Vec<(String, String)> {
    let j = Journal::open(dir).unwrap();
    j.read_page(dir, None, 200)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::UserMessage { text, steer, .. } => Some((
                if *steer { "um-steer" } else { "um" }.to_string(),
                text.clone(),
            )),
            EventKind::AgentText { text } => Some(("at".to_string(), text.clone())),
            _ => None,
        })
        .collect()
}

/// user_messages du journal : (texte, steer) dans l'ordre.
fn user_messages(dir: &Path) -> Vec<(String, bool)> {
    let j = Journal::open(dir).unwrap();
    j.read_page(dir, None, 200)
        .unwrap()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::UserMessage { text, steer, .. } => Some((text.clone(), *steer)),
            _ => None,
        })
        .collect()
}

/// Poll le journal jusqu'à la bulle `text`/`steer` — la remise
/// effective (écriture stdin, #498) a eu lieu alors que le RPC steer
/// est encore en vol : steer_pending est déjà soldé, seule la bulle
/// marque « le message est parti ». False si le délai est dépassé.
async fn wait_user_message(dir: &Path, text: &str, steer: bool) -> bool {
    for _ in 0..200 {
        if user_messages(dir)
            .iter()
            .any(|(t, st)| t == text && *st == steer)
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// Même attente pour un event de `kind` (PeerMessage — pas de bulle
/// user) : la remise effective a eu lieu, le RPC steer est en vol.
async fn wait_journal_kind(dir: &Path, kind: &'static str) -> bool {
    for _ in 0..200 {
        if journal_kinds(dir).contains(&kind) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// Attente d'une sysline par son `code` i18n ("steer_refused"…) —
/// `type_tag` des System vaut toujours "system", le code est dans le
/// champ `code` de l'event.
async fn wait_sysline_code(dir: &Path, code: &str) -> bool {
    for _ in 0..200 {
        let j = Journal::open(dir).unwrap();
        let found = j.read_page(dir, None, 200).unwrap().iter().any(
            |e| matches!(&e.kind, EventKind::System { code: c, .. } if c.as_deref() == Some(code)),
        );
        if found {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// #469/#498 : un steer n'est journalisé en `user_message` qu'à la
/// remise — l'écriture du session/prompt sur stdin : pendant
/// l'attente du verdict il vit dans `steer_pending` (zone de file),
/// jamais en bulle prématurée ; la bulle et le retrait du chip
/// partent à la remise, en plein tour.
#[tokio::test]
async fn steer_journaled_only_on_delivery() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-ok", "native-steer-ok");
    let agent = fake_agent_steer(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-ok".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    // Tour principal : enfilé puis livré — le prompt reste en vol
    // chez l'agent (jamais de réponse) → busy durable.
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(s.busy.load(std::sync::atomic::Ordering::SeqCst));
    // Steer : session/prompt concurrent — accepté par l'agent.
    s.send_prompt("steer this", false, true).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // Remise établie : user_message steer journalisé, plus rien en vol.
    assert!(s.steer_pending_snapshot().is_empty());
    assert!(s.queue_snapshot_flagged().0.is_empty());
    let ums = user_messages(&dir);
    assert_eq!(ums.len(), 2, "{ums:?}");
    assert_eq!(ums[0], ("main turn".to_string(), false));
    assert_eq!(ums[1], ("steer this".to_string(), true));
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #498 : la bulle steer est journalisée à la REMISE (écriture du
/// session/prompt sur stdin), pas à la réponse du RPC — pendant que
/// l'agent n'a pas encore rendu son verdict, le user_message steer
/// est déjà dans le journal et steer_pending est soldé.
#[tokio::test]
async fn steer_journaled_at_write_before_verdict() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-write", "native-steer-write");
    // Steer à verdict CONDITIONNÉ : le RPC reste en vol jusqu'à ce
    // que le fichier `go` soit créé — la fenêtre où l'ancienne
    // implémentation n'avait encore rien journalisé.
    let agent = fake_agent_steer_gated(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-write".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // Le RPC steer est TOUJOURS en vol (go absent) : la bulle doit
    // déjà être au journal et « injection en cours » soldée.
    assert!(s.steer_pending_snapshot().is_empty());
    let ums = user_messages(&dir);
    assert_eq!(ums.len(), 2, "{ums:?}");
    assert_eq!(ums[0], ("main turn".to_string(), false));
    assert_eq!(ums[1], ("steer this".to_string(), true));
    // Verdict tardif (fin de tour) : aucun doublon.
    std::fs::write(dir.join("go"), "").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let ums = user_messages(&dir);
    assert_eq!(ums.len(), 2, "{ums:?}");
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #498 review : deux steers AU MÊME TEXTE en vol — le verdict du
/// premier (ici un refus) ne doit PAS solder l'entrée steer_pending
/// du second : la remise (hook d'écriture) solde déjà chaque vol
/// exactement une fois, un second retrait par texte volerait
/// l'occurrence du jumeau encore en file « injection en cours ».
/// Le steer B est volontairement bloqué en écriture (ligne > tampon
/// pipe, agent qui ne lit plus stdin) : sa bulle et son entrée ne
/// peuvent venir que de son propre hook.
#[tokio::test]
async fn steer_twins_same_text_verdict_keeps_pending() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-twins", "native-steer-twins");
    let agent = fake_agent_steer_twins(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-twins".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(s.busy.load(std::sync::atomic::Ordering::SeqCst));
    // Texte > tampon pipe (64 Kio) : la 2e ligne identique ne peut
    // pas partir tant que l'agent ne lit plus stdin.
    let big = "x".repeat(80_000);
    let s_a = s.clone();
    let text_a = big.clone();
    tokio::spawn(async move {
        let _ = s_a.send_prompt(&text_a, false, true).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let s_b = s.clone();
    let text_b = big.clone();
    tokio::spawn(async move {
        let _ = s_b.send_prompt(&text_b, false, true).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // A est écrite et lue par l'agent (en attente de go1) ; B est
    // encore bloquée en écriture. On attend que le hook d'A ait soldé
    // SA propre entrée (deux occurrences « big » → une) — la bulle
    // d'A est émise dans le même callback, juste avant le solde.
    // NB : steer_pending_snapshot sert des APERÇUS bornés (~8 Kio
    // chacun, « … ») — on asserte le COMPTE, pas le texte.
    for _ in 0..200 {
        if s.steer_pending_snapshot().len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(s.steer_pending_snapshot().len(), 1);
    assert!(wait_user_message(&dir, &big, true).await);
    // Verdict de A : refus → sysline steer_refused ; le message A est
    // remis en file « déjà journalisé ».
    std::fs::write(dir.join("go1"), "").unwrap();
    assert!(wait_sysline_code(&dir, "steer_refused").await);
    // L'agent est désormais suspendu sur go2 : l'écriture de B ne
    // peut pas aboutir — son entrée doit être toujours là. Avant le
    // fix, le verdict d'A l'avait retirée par correspondance de texte.
    assert_eq!(s.steer_pending_snapshot().len(), 1);
    // go2 : l'agent lit B → écriture effective → bulle + solde par
    // le hook ; le verdict Ok ne doit rien retirer de plus.
    std::fs::write(dir.join("go2"), "").unwrap();
    for _ in 0..200 {
        if s.steer_pending_snapshot().is_empty()
            && user_messages(&dir)
                .iter()
                .filter(|(t, st)| t == &big && *st)
                .count()
                == 2
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(s.steer_pending_snapshot().is_empty());
    assert_eq!(
        user_messages(&dir)
            .iter()
            .filter(|(t, st)| t == &big && *st)
            .count(),
        2
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #498 : steer refusé → la bulle écrite à la remise RESTE au journal
/// (accompagnée de la sysline steer_refused) et le message est remis
/// en file « déjà journalisé » — le drain le RELIVRE réellement à
/// l'agent sans réémettre de second user_message (UserJournaled).
#[tokio::test]
async fn steer_refused_requeues_journaled_once() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-no", "native-steer-no");
    // Le tour principal ne finit qu'au `go` ; le steer est refusé et
    // la remise en file drainée est acceptée — prompts.log prouve la
    // redelivery réelle.
    let agent = fake_agent_steer_refused_then_drain(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-no".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    // Remise effective : la bulle steer est déjà au journal.
    assert!(wait_user_message(&dir, "steer this", true).await);
    // Fin du tour principal → l'agent lit le steer et le refuse ;
    // remise en file UserJournaled puis drain → 3e prompt accepté.
    std::fs::write(dir.join("go"), "").unwrap();
    let log_path = dir.join("prompts.log");
    for _ in 0..300 {
        let n = std::fs::read_to_string(&log_path)
            .map(|c| c.lines().count())
            .unwrap_or(0);
        if n >= 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    // Bulles : main + steer (une seule occurrence du steer — la
    // redelivery drainée ne réémet pas de user_message).
    let ums = user_messages(&dir);
    assert_eq!(ums.len(), 2, "{ums:?}");
    assert_eq!(ums[0], ("main turn".to_string(), false));
    assert_eq!(ums[1], ("steer this".to_string(), true));
    assert!(journal_kinds(&dir).contains(&"system"));
    // Côté agent : steer reçu 2× (refusé puis relivré par le drain).
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert_eq!(
        log.lines().filter(|l| *l == "steer this").count(),
        2,
        "steer non relivré par le drain: {log:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #469 review : un steer en vol interrompu par un SLEEP (kill_for_
/// respawn à contexte préservé) ne doit pas disparaître avec
/// steer_pending — le RPC soldé « agent replaced » le remet en file,
/// sans doublon de bulle (#498 : la bulle steer écrite à la remise
/// RESTE — une seule occurrence malgrée la remise en file).
#[tokio::test]
async fn steer_interrupted_by_sleep_requeues() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-sleep", "native-steer-sleep");
    // Les 2 premiers prompts pendent : tour principal + steer restent
    // en vol quand sleep() invalide la génération.
    let agent = fake_agent_steer_hang(&dir, false, 2);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-sleep".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    // Remise effective : la bulle steer est déjà au journal et
    // steer_pending soldé (#498) — le RPC reste en vol (le fake
    // agent ne répond jamais au 2e prompt).
    assert!(wait_user_message(&dir, "steer this", true).await);
    assert!(s.steer_pending_snapshot().is_empty());
    // Sleep : kill_for_respawn solde le RPC steer en erreur —
    // gen mismatch SANS clear → remise en file, pas d'abandon.
    s.sleep().await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    let q = s.queue_snapshot_flagged().0;
    assert!(
        q.iter().any(|t| t == "steer this"),
        "steer perdu au sleep — file: {q:?}"
    );
    let ums = user_messages(&dir);
    // La bulle steer a été écrite à la remise AVANT le kill : une
    // seule occurrence, jamais réémise par le drain (UserJournaled).
    assert_eq!(
        ums.iter()
            .filter(|(t, st)| t == "steer this" && *st)
            .count(),
        1,
        "{ums:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #469 review : un steer en vol pendant un /clear (contexte effacé)
/// est abandonné avec le reste — ni bulle ni résurrection en file,
/// que la tâche se résolve avant ou après clear_queue.
#[tokio::test]
async fn steer_interrupted_by_clear_is_dropped() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-clear", "native-steer-clear");
    let agent = fake_agent_steer_hang(&dir, false, 2);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-clear".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    // Remise effective : bulle steer au journal, steer_pending soldé
    // (#498) — le RPC reste en vol.
    assert!(wait_user_message(&dir, "steer this", true).await);
    // Séquence de h_clear_session : kill → clear_context (stamp le
    // mark) → clear_queue. Le steer ne doit survivre nulle part.
    s.kill_for_respawn().await;
    s.clear_context().unwrap();
    s.clear_queue();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    assert!(s.queue_snapshot_flagged().0.is_empty());
    // Journal reset par clear_context — aucune bulle residuelle.
    assert!(user_messages(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #469 review : l'ancre anti-doublon est réinitialisée au démarrage
/// d'un steer user — sinon un texte agent identique à la fin du tour
/// PRÉCÉDENT serait mangé comme doublon pendant que le user_message
/// steer n'est pas encore journalisé (remise en fin de RPC).
#[tokio::test]
async fn steer_resets_text_dedup_anchor() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-dup", "native-steer-dup");
    let agent = fake_agent_steer_dup(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-dup".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // Le tour 1 a journalisé AgentText "Done" et reste en vol.
    assert_eq!(agent_done_count(&dir), 1);
    s.send_prompt("steer this", false, true).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    // Le steer a été livré (user_message steer journalisé) et sa
    // sortie "Done" — identique à celle du tour 1 — doit être
    // journalisée elle aussi, pas dédupliquée.
    let ums = user_messages(&dir);
    assert!(
        ums.iter().any(|(t, st)| t == "steer this" && *st),
        "{ums:?}"
    );
    assert_eq!(agent_done_count(&dir), 2);
    // Ordre journal : la bulle steer doit PRÉCÉDER le "Done" de sa
    // réponse — sinon la dédup client (ancre réinitialisée sur
    // user_message) mangerait un texte identique au tour précédent.
    let seq = journal_um_at_seq(&dir);
    let um_pos = seq
        .iter()
        .position(|(k, t)| k == "um-steer" && t == "steer this")
        .expect("steer user_message missing");
    let last_done = seq
        .iter()
        .rposition(|(k, t)| k == "at" && t == "Done")
        .expect("agent Done missing");
    assert!(um_pos < last_done, "{seq:?}");
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #469 review : un steer en vol pendant un REBIND vers une autre
/// session native (journal reset, file conservée) est abandonné
/// comme pour /clear — ni user_message tardif dans le journal frais,
/// ni remise en file sans sémantique pour la nouvelle conversation.
#[tokio::test]
async fn steer_interrupted_by_rebind_is_dropped() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-rebind", "native-steer-rebind");
    let agent = fake_agent_steer_hang(&dir, false, 2);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-rebind".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    // Remise effective : bulle steer au journal, steer_pending soldé
    // (#498) — le RPC reste en vol.
    assert!(wait_user_message(&dir, "steer this", true).await);
    // Séquence de la branche rebind de h_resume_session : stamp du
    // mark AVANT le kill (sinon la remise en file gagnerait la course
    // — pas de clear_queue pour rattraper), puis journal.reset. Le
    // steer appartient à l'ancienne conversation : abandon.
    s.note_context_reset();
    s.kill_for_respawn().await;
    s.journal.reset(&dir).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    assert!(!s
        .queue_snapshot_flagged()
        .0
        .iter()
        .any(|t| t == "steer this"));
    assert!(user_messages(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #469 review : rebind pendant la fenêtre « agent déjà mort » — le
/// process est mort et la génération PAS encore bumpée quand le
/// steer est en vol. On reproduit la fenêtre en stampant
/// note_context_reset + journal.reset SANS kill_for_respawn (gen
/// inchangée), puis on laisse le session/prompt du steer se résoudre
/// en Ok : ni bulle user_message dans le journal frais, ni remise en
/// file — le message appartient à l'ancienne conversation.
#[tokio::test]
async fn steer_reset_without_gen_bump_ok_is_dropped() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-reset-ok", "native-steer-reset-ok");
    let agent = fake_agent_steer_gated(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-reset-ok".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    // Remise effective : bulle steer au journal, steer_pending soldé
    // (#498) — le RPC reste en vol (verdict conditionné à `go`).
    assert!(wait_user_message(&dir, "steer this", true).await);
    // Fenêtre fatale : reset stampé + journal vidé, gen INCHANGÉE —
    // exactement ce que faisait l'ancienne garde `is_alive ||
    // is_spawning` sur un agent mort (kill_for_respawn sauté).
    s.note_context_reset();
    s.journal.reset(&dir).unwrap();
    // Le RPC steer se résout maintenant (Ok) via le chemin « normal ».
    std::fs::write(dir.join("go"), "").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    assert!(
        user_messages(&dir).is_empty(),
        "bulle user_message dans le journal frais"
    );
    assert!(!s
        .queue_snapshot_flagged()
        .0
        .iter()
        .any(|t| t == "steer this"));
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Même fenêtre, verdict Err : le steer refusé ne doit PAS être remis
/// en file dans le nouveau contexte.
#[tokio::test]
async fn steer_reset_without_gen_bump_err_is_dropped() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("steer-reset-err", "native-steer-reset-err");
    let agent = fake_agent_steer_gated(&dir, true);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-steer-reset-err".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    s.send_prompt("steer this", false, true).await.unwrap();
    // Remise effective : bulle steer au journal, steer_pending soldé
    // (#498) — le RPC reste en vol (verdict conditionné à `go`).
    assert!(wait_user_message(&dir, "steer this", true).await);
    s.note_context_reset();
    s.journal.reset(&dir).unwrap();
    std::fs::write(dir.join("go"), "").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    assert!(user_messages(&dir).is_empty());
    assert!(
        !s.queue_snapshot_flagged()
            .0
            .iter()
            .any(|t| t == "steer this"),
        "steer de l'ancien contexte remis en file"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #469 review : file et steers en vol partagent UN budget ~40 Kio
/// sérialisés — la réponse queue_list/session_info ne peut plus
/// dépasser MAX_FRAME_BYTES même garnie (deux budgets séparés
/// additionnaient ~80 Kio).
#[test]
fn queue_snapshot_full_stays_under_frame_cap() {
    let (s, dir) = tmp_session("snap-full", "native-snap-full");
    // Textes au-delà du budget par entrée (8 Kio) et du total (40 Kio)
    // dans les DEUX collections — le pire cas de la review.
    let big = "x".repeat(16 * 1024);
    {
        let mut q = s.prompt_queue.lock().unwrap();
        for _ in 0..40 {
            q.push_back(QueuedPrompt::new(&big, PromptSrc::User));
        }
    }
    {
        // Steers d'abord dans le budget : peu d'entrées pour laisser
        // de la place à la file — les deux collections doivent
        // apparaître dans le snapshot.
        let mut p = s.steer_pending.lock().unwrap();
        for _ in 0..3 {
            p.push(big.clone());
        }
    }
    let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
    let frame = serde_json::to_vec(&json!({
        "queue": queue,
        "queue_trunc": queue_trunc,
        "steer_pending": steer_pending,
    }))
    .unwrap();
    assert!(
        frame.len() < proto::MAX_FRAME_BYTES,
        "snapshot frame trop grosse : {}o",
        frame.len()
    );
    // Steers d'abord : « injection en cours » reste visible ; la file
    // est tronquée en préfixe index-aligné.
    assert!(!steer_pending.is_empty());
    assert!(!queue.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #408 : pendant la fenêtre de spawn (process vivant, handshake en
/// vol), un set_config_option externe ne doit PLUS échouer en dur sur
/// « no native session id » — la valeur est parquée dans
/// pending_config et rejouée par le drain post-handshake.
#[tokio::test]
async fn spawn_window_config_is_parked_then_replayed() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("spawnpark", "native-old", None, None);
    let agent = fake_agent_slow_config(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
    });
    // Attendre la fenêtre : process vivant + spawn en vol, session
    // native pas encore liée (encore l'ancien id ou None).
    let mut parked_during_spawn = false;
    for _ in 0..200 {
        if s.is_alive() && s.is_spawning() {
            parked_during_spawn = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(parked_during_spawn, "spawn window never observed");
    // LE cas du bug : cette requête échouait « no native session id »
    // et la valeur était perdue.
    s.set_config_option("thought_level", "high")
        .await
        .expect("set_config_option during spawn must be parked, not error");
    // Idem pour set_model/set_mode : plus d'erreur « no native
    // session id » — valeurs parquées pour le drain.
    s.set_model("swe-2-high")
        .await
        .expect("set_model during spawn");
    s.set_mode("bypass").await.expect("set_mode during spawn");
    let ok = spawn.await.unwrap().unwrap();
    assert!(ok && s.is_alive());
    // Les trois valeurs ont été rejouées après le handshake.
    let calls = config_option_calls(&dir);
    let has = |cid: &str, v: &str| calls.iter().any(|(_, c, x)| c == cid && x == v);
    assert!(
        has("thought_level", "high"),
        "effort not replayed: {calls:?}"
    );
    assert!(has("model", "swe-2-high"), "model not replayed: {calls:?}");
    // mode n'est pas annoncé en configOption → drain via
    // set_config_option « mode » (ou repli set_mode).
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap();
    assert!(
        has("mode", "bypass") || (log.contains("session/set_mode") && log.contains("bypass")),
        "mode not replayed: {log}"
    );
    // Aucune erreur « no native session id » nulle part.
    assert!(
        !script_texts(&dir)
            .iter()
            .any(|t| t.contains("no native session id")),
        "native-session-id error leaked: {:?}",
        script_texts(&dir)
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #408 suite : modèle non-défaut + effort — l'effort parqué doit
/// être (re)poussé APRÈS le set model du spawn : chez cet agent le
/// set model fait retomber thought_level à « medium », un replay
/// avant lui serait écrasé (même symptôme final : effort perdu).
#[tokio::test]
async fn spawn_window_effort_applied_after_model() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("spawneffort", "native-old2", None, None);
    let agent = fake_agent_slow_config(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            Some(crate::session::SpawnCfg {
                mode: None,
                model: Some("swe-2-high".into()),
                quiet: false,
            }),
            SpawnHints::default(),
        )
        .await
    });
    for _ in 0..200 {
        if s.is_alive() && s.is_spawning() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    s.set_config_option("thought_level", "high")
        .await
        .expect("set_config_option during spawn must be parked, not error");
    let ok = spawn.await.unwrap().unwrap();
    assert!(ok && s.is_alive());
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("swe-2-high"));
    let calls = config_option_calls(&dir);
    let model_idx = calls
        .iter()
        .position(|(_, c, v)| c == "model" && v == "swe-2-high")
        .expect("model never pushed");
    let last_effort_idx = calls
        .iter()
        .rposition(|(_, c, v)| c == "thought_level" && v == "high")
        .expect("effort never replayed");
    assert!(
        last_effort_idx > model_idx,
        "effort replayed before final model set — would be reset: {calls:?}"
    );
    // L'état rapporté final est bien l'effort demandé.
    let effort_now = s
        .meta_snapshot()
        .config_options
        .iter()
        .find(|o| o.id == "thought_level")
        .map(|o| o.current_value.clone());
    assert_eq!(effort_now.as_deref(), Some("high"));
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #496 : l'agent annonce une dérive de modèle PENDANT le tour (modèle
/// rapporté changé, options par-modèle retombées à leur défaut) —
/// desired_config doit être rejoué à la frontière sûre : le second
/// set_config_option thought_level=high part après la dérive, comme
/// le ferait le rejeu post-set-model du spawn.
#[tokio::test]
async fn model_drift_replays_desired_effort() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session_cfg("drift", "native-drift", None, None);
    let agent = fake_agent_model_drift(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    // Chemin setcfg : modèle puis effort — thought_level=high devient
    // une condition collante (desired_config, rejouée à chaque spawn
    // et désormais à chaque dérive de modèle annoncée).
    s.set_model("swe-2-high").await.unwrap();
    s.set_config_option("thought_level", "high").await.unwrap();
    // Premier tour : l'agent annonce model→default + effort→medium.
    s.send_prompt("hi", false, false).await.unwrap();
    // Le rejeu part en spawn détaché à la fin du tour : sonder req.log
    // jusqu'au second set_config_option thought_level=high (le 1er
    // vient du set live ci-dessus).
    let effort_high_calls = |dir: &Path| {
        config_option_calls(dir)
            .iter()
            .filter(|(_, c, v)| c == "thought_level" && v == "high")
            .count()
    };
    let mut replayed = false;
    for _ in 0..100 {
        if effort_high_calls(&dir) >= 2 {
            replayed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        replayed,
        "effort not replayed after model drift: {:?}",
        config_option_calls(&dir)
    );
    // La réponse du rejeu rapporte thought_level=high : meta alignée.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let effort_now = s
        .meta_snapshot()
        .config_options
        .iter()
        .find(|o| o.id == "thought_level")
        .map(|o| o.current_value.clone());
    assert_eq!(effort_now.as_deref(), Some("high"));
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn binding_lost_classification() {
    use crate::session::prompt::session_binding_lost;
    for m in [
        "acp session/prompt: Session not found",
        "acp session/load: unknown session",
        "no such session abc",
        "the session is not found",
        "acp session/prompt: session does not exist",
        "Session not found",
    ] {
        assert!(session_binding_lost(m), "{m}");
    }
    // Erreurs non-liaison — y compris wrappées sous le préfixe
    // « acp session/prompt: » (qui contient « session » : il ne doit
    // pas activer la classification à lui seul).
    for m in [
        "file not found",
        "acp session/prompt: file not found",
        "acp session/prompt: unknown tool",
        "acp session/prompt: model does not exist",
        "acp session/prompt: tool call failed",
        "network error",
    ] {
        assert!(!session_binding_lost(m), "{m}");
    }
}

/// Faux agent « modes-only » : session/set_config_option répond
/// « Method not found » (pas de configOptions côté adaptateur) tandis
/// que session/set_mode accepte — le pendant du cas Devin, et la
/// combinaison qui doit continuer à marcher via le repli (#430).
fn fake_agent_modes_only(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-modes-only.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32601, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method in ("session/load", "session/new"):
        ok(mid, {{"sessionId": params.get("sessionId") or "new-native-1",
                 "modes": {{"currentModeId": "default",
                           "availableModes": [{{"id": "default"}},
                                              {{"id": "plan"}},
                                              {{"id": "smart"}}]}}}})
    elif method == "session/set_config_option":
        err(mid, "Method not found")
    elif method == "session/set_mode":
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// #430 : `session/set_config_option` indisponible → `set_mode`
/// retombe sur `session/set_mode` — le même repli que
/// settle_pending_entry. Avant, ce chemin était le SEUL essayé et
/// un échec laissait la valeur demandée à la création appliquée mais
/// le switch live en erreur.
#[tokio::test]
async fn set_mode_falls_back_to_set_mode() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("setmodefb2", "native-old6");
    let agent = fake_agent_modes_only(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_mode("plan")
        .await
        .expect("set_mode must fall back to session/set_mode");
    assert_eq!(s.meta_snapshot().mode.as_deref(), Some("plan"));
    // set_config_option tenté en premier, session/set_mode en repli.
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap_or_default();
    let cfg_pos = log
        .find("session/set_config_option")
        .expect("set_config_option never attempted");
    let set_mode_pos = log
        .find("session/set_mode")
        .expect("session/set_mode never sent");
    assert!(
        set_mode_pos > cfg_pos,
        "fallback sent before set_config_option attempt"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent « configOptions-only » : session/set_mode répond
/// « Method not found » (l'adaptateur n'implémente pas le setter
/// dédié) tandis que session/set_config_option accepte la configId
/// « mode » — le canal prioritaire de `set_mode` (#430).
fn fake_agent_no_set_mode(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-no-set-mode.py");
    let log = dir.join("req.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32601, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method in ("session/load", "session/new"):
        ok(mid, {{"sessionId": params.get("sessionId") or "new-native-1",
                 "configOptions": [
                     {{"id": "mode", "category": "mode",
                       "currentValue": "default",
                       "options": [{{"value": "default"}},
                                   {{"value": "plan"}},
                                   {{"value": "smart"}}]}}]}})
    elif method == "session/set_mode":
        err(mid, "Method not found")
    elif method == "session/set_config_option":
        ok(mid, {{}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// #430 : mode exposé uniquement par configOptions → `set_mode`
/// passe par `session/set_config_option` « mode » SANS tenter
/// session/set_mode — même canal prioritaire que la création.
#[tokio::test]
async fn set_mode_prefers_config_option() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("setmodefb3", "native-old7");
    let agent = fake_agent_no_set_mode(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_mode("plan")
        .await
        .expect("set_mode via set_config_option");
    assert_eq!(s.meta_snapshot().mode.as_deref(), Some("plan"));
    let calls = config_option_calls(&dir);
    assert!(
        calls.iter().any(|(_, c, v)| c == "mode" && v == "plan"),
        "set_config_option mode=plan never sent: {calls:?}"
    );
    let log = std::fs::read_to_string(dir.join("req.log")).unwrap_or_default();
    assert!(
        !log.contains("session/set_mode"),
        "session/set_mode attempted although config_option succeeded"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — faux agent « clamp » : annonce une configOption model
/// (default|swe-2-high) et répond Ok à session/set_config_option MAIS
/// joint des configOptions dont le currentValue reste « default » —
/// le RPC a réussi, la valeur retenue est une autre. Le démon doit
/// aligner meta.model sur le RAPPORTÉ et émettre une sysline
/// explicite « demandé X — agent rapporte Y », pas un succès muet.
fn fake_agent_model_clamp(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-clamp.py");
    std::fs::write(
        &script,
        r#"import sys, json

CONFIG = [{"id": "model", "name": "Model", "category": "model",
           "currentValue": "default",
           "options": [{"value": "default", "name": "Default"},
                       {"value": "swe-2-high", "name": "SWE-2 High"}]}]

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        ok(mid, {"sessionId": params.get("sessionId"),
                 "configOptions": CONFIG})
    elif method == "session/set_config_option":
        # Clamp silencieux : succès RPC, currentValue rapporté = « default ».
        ok(mid, {"configOptions": [dict(CONFIG[0], currentValue="default")]})
    elif method == "session/set_model":
        ok(mid, {})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

#[tokio::test]
async fn set_model_clamp_reports_actual() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("modelclamp", "native-clamp");
    let agent = fake_agent_model_clamp(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-clamp".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_model("swe-2-high").await.unwrap();
    // La valeur demandée n'est PAS retenue : meta reflète le rapporté.
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("default"));
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("requested — agent reports")),
        "config_mismatch sysline missing: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("model → default")),
        "model_applied should carry the reported value: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — session/set_model n'a pas de read-back : la valeur demandée
/// est armée pour vérification ; la config_option_update suivante
/// (ici rapportant une valeur différente) doit trancher — meta aligné
/// sur le rapporté + sysline de divergence.
fn fake_agent_model_verify(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-verify.py");
    std::fs::write(
        &script,
        r#"import sys, json

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def notify(update):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
                      "params": update}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        # configOptions NON vide mais sans option « model » : set_model
        # passe par session/set_model (pas de read-back → armé #471).
        ok(mid, {"sessionId": params.get("sessionId"),
                 "configOptions": [
                     {"id": "other", "name": "Other", "category": "other",
                      "currentValue": "o1",
                      "options": [{"value": "o1"}, {"value": "o2"}]}]})
    elif method == "session/set_model":
        ok(mid, {})
        # Le compte-rendu tardif : l'agent rapporte une autre valeur.
        notify({"sessionId": params.get("sessionId"),
                "update": {"sessionUpdate": "config_option_update",
                           "configOptions": [
                               {"id": "model", "name": "Model",
                                "category": "model",
                                "currentValue": "reported-y",
                                "options": [{"value": "reported-y"},
                                            {"value": "wanted-x"}]}]}})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

#[tokio::test]
async fn set_model_verify_via_config_update() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("modelverify", "native-verify");
    let agent = fake_agent_model_verify(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-verify".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_model("wanted-x").await.unwrap();
    // L'annonce de vérification arrive en notification — laisser le
    // reader la digérer avant d'affirmer.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("reported-y"));
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("requested — agent reports")),
        "config_mismatch sysline missing: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — même race que set_model_verify mais sur le canal principal
/// `session/set_config_option` : l'agent (comme acp-claude) émet la
/// config_option_update AVANT de répondre `{}` — sans configOptions
/// dans la réponse. La valeur rapportée ingérée pendant le RPC doit
/// faire foi : meta alignée sur le clamp, pas sur la demande.
fn fake_agent_setcfg_notify(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-setcfg-notify.py");
    std::fs::write(
        &script,
        r#"import sys, json

CONFIG = [{"id": "model", "name": "Model", "category": "model",
           "currentValue": "default",
           "options": [{"value": "default", "name": "Default"},
                       {"value": "wanted-x", "name": "Wanted X"}]}]

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def notify(update):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
                      "params": update}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        ok(mid, {"sessionId": params.get("sessionId"),
                 "configOptions": CONFIG})
    elif method == "session/set_config_option":
        # Compte-rendu AVANT la réponse (acp-claude set_model_announced
        # puis Ok({})) : clamp rapporté, pas de configOptions jointes.
        notify({"sessionId": params.get("sessionId"),
                "update": {"sessionUpdate": "config_option_update",
                           "configOptions": [
                               {"id": "model", "name": "Model",
                                "category": "model",
                                "currentValue": "clamped-y",
                                "options": [{"value": "clamped-y"},
                                            {"value": "wanted-x"}]}]}})
        ok(mid, {})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

#[tokio::test]
async fn set_config_option_verify_via_config_update() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("setcfgverify", "native-setcfg-verify");
    let agent = fake_agent_setcfg_notify(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-setcfg-verify".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_config_option("model", "wanted-x").await.unwrap();
    // L'annonce peut être digérée pendant ou juste après le RPC —
    // laisser le reader la traiter avant d'affirmer.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // Le rapporté (« clamped-y ») fait foi, pas la demande.
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("clamped-y"));
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("requested — agent reports")),
        "config_mismatch sysline missing: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — agent muet : session/set_config_option réussit avec `{}`
/// (pas de configOptions, aucune config_option_update). La valeur
/// demandée reste affichée (optimiste) mais l'échéance de la
/// vérification doit émettre config_unverified — jamais un succès
/// muet. L'écriture optimiste dans meta.config_options ne doit PAS
/// compter comme un compte-rendu (source : config_reported).
fn fake_agent_setcfg_silent(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-setcfg-silent.py");
    std::fs::write(
        &script,
        r#"import sys, json

CONFIG = [{"id": "model", "name": "Model", "category": "model",
           "currentValue": "default",
           "options": [{"value": "default", "name": "Default"},
                       {"value": "wanted-x", "name": "Wanted X"},
                       {"value": "wanted-y", "name": "Wanted Y"}]}]

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        ok(mid, {"sessionId": params.get("sessionId"),
                 "configOptions": CONFIG})
    elif method == "session/set_config_option":
        # Succès sans aucun compte-rendu : ni configOptions jointes,
        # ni notification.
        ok(mid, {})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

#[tokio::test]
async fn set_config_option_unverified_without_report() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("setcfgunver", "native-setcfg-unver");
    let agent = fake_agent_setcfg_silent(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-setcfg-unver".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_config_option("model", "wanted-x").await.unwrap();
    // Valeur demandée affichée (optimiste) — mais pas de preuve.
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("wanted-x"));
    // VERIFY_TTL = 300 ms sous cfg(test) — laisser l'échéance tirer.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("no current value to verify")),
        "config_unverified sysline missing: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — clamp vers la valeur d'AVANT : l'agent émet une
/// config_option_update rapportant `currentValue` identique à la valeur
/// connue (`default`) pendant le RPC `session/set_config_option`, puis
/// répond `{}`. Cette annonce est autoritaire — un clamp vers l'ancien
/// état est un compte-rendu comme un autre : meta alignée sur `default`,
/// divergence signalée (pas de « non vérifié »).
fn fake_agent_setcfg_clamp_prior(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-setcfg-clamp-prior.py");
    std::fs::write(
        &script,
        r#"import sys, json

CONFIG = [{"id": "model", "name": "Model", "category": "model",
           "currentValue": "default",
           "options": [{"value": "default", "name": "Default"},
                       {"value": "wanted-x", "name": "Wanted X"}]}]

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def notify(update):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
                      "params": update}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        ok(mid, {"sessionId": params.get("sessionId"),
                 "configOptions": CONFIG})
    elif method == "session/set_config_option":
        # Clamp vers l'ANCIENNE valeur : l'annonce doit faire foi même
        # si elle égale la valeur d'avant le RPC.
        notify({"sessionId": params.get("sessionId"),
                "update": {"sessionUpdate": "config_option_update",
                           "configOptions": [
                               {"id": "model", "name": "Model",
                                "category": "model",
                                "currentValue": "default",
                                "options": [{"value": "default"},
                                            {"value": "wanted-x"}]}]}})
        ok(mid, {})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

#[tokio::test]
async fn set_config_option_clamp_to_prior_is_authoritative() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("setcfgprior", "native-setcfg-prior");
    let agent = fake_agent_setcfg_clamp_prior(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-setcfg-prior".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_config_option("model", "wanted-x").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // Le rapporté (« default » = valeur d'avant) fait foi — jamais la
    // demande optimiste.
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("default"));
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("requested — agent reports")),
        "config_mismatch sysline missing: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — deux changements silencieux consécutifs : l'agent n'émet
/// aucun compte-rendu après le handshake (config_reported reste figé
/// sur « default »). La vérification armée pour la SECONDE demande ne
/// doit pas traiter le rapport périmé comme une divergence — à
/// l'échéance : config_unverified, pas config_mismatch.
#[tokio::test]
async fn set_config_option_stale_report_yields_unverified() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("setcfgstale", "native-setcfg-silent");
    let agent = fake_agent_setcfg_silent(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-setcfg-silent".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_config_option("model", "wanted-x").await.unwrap();
    s.set_config_option("model", "wanted-y").await.unwrap();
    // VERIFY_TTL = 300 ms sous cfg(test) — laisser l'échéance tirer.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("no current value to verify")),
        "config_unverified sysline missing: {texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|t| t.contains("requested — agent reports")),
        "stale report must not produce config_mismatch: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #471 — agent SANS canal de rapport modèle : configOptions annoncées
/// sans clé « model », session/set_model répond `{}` sans read-back ni
/// notification. L'absence de canal ne doit PAS faire taire la
/// vérification : à l'échéance, config_unverified (incertitude honnête)
/// — jamais un succès muet.
fn fake_agent_set_model_no_channel(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-set-model-no-channel.py");
    std::fs::write(
        &script,
        r#"import sys, json

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        # configOptions SANS clé modèle : aucun canal de compte-rendu
        # n'existe pour cette valeur.
        ok(mid, {"sessionId": params.get("sessionId"),
                 "configOptions": [
                     {"id": "other", "name": "Other", "category": "other",
                      "currentValue": "o1",
                      "options": [{"value": "o1"}, {"value": "o2"}]}]})
    elif method == "session/set_model":
        ok(mid, {})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    script
}

#[tokio::test]
async fn set_model_unverified_without_model_channel() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("modelnochannel", "native-model-nochannel");
    let agent = fake_agent_set_model_no_channel(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-model-nochannel".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.set_model("wanted-x").await.unwrap();
    // Valeur demandée affichée (optimiste) — mais aucun canal ne peut
    // la vérifier.
    assert_eq!(s.meta_snapshot().model.as_deref(), Some("wanted-x"));
    // VERIFY_TTL = 300 ms sous cfg(test) — laisser l'échéance tirer.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let texts = script_texts(&dir);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("no current value to verify")),
        "config_unverified sysline missing: {texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|t| t.contains("requested — agent reports")),
        "no channel must not produce config_mismatch: {texts:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent ACP qui logue chaque requête dans `req-peer.log` —
/// pour vérifier le prompt effectivement remis à l'agent (texte
/// wrappé de provenance, pas le brut de la file).
fn fake_agent_peer(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-peer.py");
    let log = dir.join("req-peer.log");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json

LOG = {log:?}

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if mid is None:
        continue
    with open(LOG, "a") as f:
        f.write(json.dumps({{"method": method, "params": params}}) + "\n")
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": params.get("sessionId")}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            log = log.display().to_string()
        ),
    )
    .unwrap();
    script
}

/// #472 : le PeerMessage cible n'est journalisé qu'à la remise
/// effective — un message pair encore en file (éditable, retirable)
/// n'apparaît PAS dans la discussion du destinataire ; la livraison
/// (drain) émet l'event avec le texte final et remet le prompt wrappé
/// de provenance.
#[tokio::test]
async fn peer_message_journaled_only_on_delivery() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("peer-msg", "native-peer-msg");
    let peer = || {
        crate::session::PeerDelivery::new(
            "rendez-vous à 15h".to_string(),
            "s-exp".to_string(),
            "Expéditrice".to_string(),
            "s-test".to_string(),
            "Cible".to_string(),
            "[AC] msg de «Expéditrice»\n---\n".to_string(),
            "\n---\nréponds via MCP".to_string(),
        )
    };
    // Sans agent : le message s'enfile — AUCUN peer_message au
    // journal (le bug #472 l'émettait dès l'envoi, avant même de
    // savoir si le message serait livré).
    let p = peer();
    let sent_at = p.sent_at();
    s.send_peer_message(p, false).await.unwrap();
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "rendez-vous à 15h"
    );
    assert!(s.has_pending_peer_from("s-exp", 0.0));
    // Borne watermark (#472 review) : un message ENVOYÉ avant le
    // claim ne compte pas comme « en attente » du round courant.
    assert!(s.has_pending_peer_from("s-exp", sent_at - 1.0));
    assert!(!s.has_pending_peer_from("s-exp", sent_at + 1.0));
    assert!(!journal_kinds(&dir).contains(&"peer_message"));
    // Édition en file : le journal ne bouge toujours pas.
    assert!(s.queue_edit(0, "rendez-vous à 16h"));
    assert!(!journal_kinds(&dir).contains(&"peer_message"));
    // Retrait : jamais journalisé non plus — et plus « en attente ».
    assert!(s.queue_remove(0));
    assert!(!journal_kinds(&dir).contains(&"peer_message"));
    assert!(!s.has_pending_peer_from("s-exp", 0.0));

    // Avec agent : la remise effective journalise PeerMessage (texte
    // brut final) et remet le prompt wrappé de provenance.
    let agent = fake_agent_peer(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-peer-msg".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_peer_message(peer(), false).await.unwrap();
    for _ in 0..200 {
        if journal_kinds(&dir).contains(&"peer_message") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        journal_kinds(&dir).contains(&"peer_message"),
        "peer_message jamais journalisé à la livraison"
    );
    // Le prompt remis à l'agent = texte brut encapsulé dans la
    // provenance — jamais le texte brut seul ni le peer brut de file.
    let log = std::fs::read_to_string(dir.join("req-peer.log")).unwrap_or_default();
    let prompt = log
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["method"] == "session/prompt")
        .and_then(|v| v["params"]["prompt"][0]["text"].as_str().map(String::from))
        .expect("session/prompt jamais reçu par le fake agent");
    assert!(prompt.contains("rendez-vous à 15h"), "prompt: {prompt}");
    assert!(prompt.contains("msg de «Expéditrice»"), "prompt: {prompt}");
    assert!(prompt.contains("réponds via MCP"), "prompt: {prompt}");
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Pair de test : PeerDelivery minimal pour les tests de steer.
fn test_peer() -> crate::session::PeerDelivery {
    crate::session::PeerDelivery::new(
        "rendez-vous à 15h".to_string(),
        "s-exp".to_string(),
        "Expéditrice".to_string(),
        "s-test".to_string(),
        "Cible".to_string(),
        "[AC] msg\n---\n".to_string(),
        "\n---\nréponds".to_string(),
    )
}

/// #535 : un message pair enfilé pendant une retenue d'erreur laissait
/// seulement un `queue_changed` muet — la cause du queueing était
/// invisible dans le journal. La sysline `queued_rate_limit` /
/// `queued_error` documente le hold comme pour le chemin user.
#[tokio::test]
async fn peer_queued_during_error_hold_journals_sysline() {
    let (s, dir) = tmp_session("peer-hold", "native-peer-hold");
    let sys_code = |code: &str| {
        Journal::open(&dir)
            .unwrap()
            .read_page(&dir, None, 200)
            .unwrap()
            .iter()
            .any(|e| {
                matches!(&e.kind, EventKind::System { code: c, .. } if c.as_deref() == Some(code))
            })
    };
    s.hold_error("rate_limit", "429 — retry scheduled");
    s.send_peer_message(test_peer(), false).await.unwrap();
    assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
    assert!(
        sys_code("queued_rate_limit"),
        "queued_rate_limit absent du journal"
    );
    assert!(!sys_code("queued_error"));
    // Kind non rate_limit : hold conservé (un pair ne lève jamais la
    // retenue) + sysline générique `queued_error`.
    s.clear_error();
    s.hold_error("quota", "usage limit reached");
    s.send_peer_message(test_peer(), false).await.unwrap();
    assert_eq!(s.prompt_queue.lock().unwrap().len(), 2);
    assert!(sys_code("queued_error"), "queued_error absent du journal");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #472 review : un steer PAIR en vol interrompu par un SLEEP
/// (kill_for_respawn à contexte préservé) est remis en file avec ses
/// métadonnées — jamais perdu. #498 : le PeerMessage a été journalisé
/// à la remise (écriture stdin) AVANT le kill — il reste au journal
/// (une seule occurrence, peer.journaled empêche le doublon au drain).
#[tokio::test]
async fn peer_steer_interrupted_by_sleep_requeues() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("peer-steer-sleep", "native-peer-steer-sleep");
    // Les 2 premiers prompts pendent : tour principal + steer pair
    // restent en vol quand sleep() invalide la génération.
    let agent = fake_agent_steer_hang(&dir, false, 2);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-peer-steer-sleep".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    // send_peer_message attend le verdict du steer en ligne (les
    // callers daemon spawnent toujours) — spawn comme eux.
    let s2 = s.clone();
    tokio::spawn(async move { s2.send_peer_message(test_peer(), true).await });
    // Remise effective : PeerMessage au journal, steer_pending soldé
    // (#498) — le RPC reste en vol (le fake agent ne répond jamais).
    assert!(wait_journal_kind(&dir, "peer_message").await);
    assert!(s.steer_pending_snapshot().is_empty());
    // Sleep : kill_for_respawn solde le RPC steer en erreur — gen
    // mismatch SANS clear → remise en file (métadonnées pair), pas
    // d'abandon silencieux.
    s.sleep().await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    let q = s.queue_snapshot_flagged().0;
    assert!(
        q.iter().any(|t| t == "rendez-vous à 15h"),
        "steer pair perdu au sleep — file: {q:?}"
    );
    assert!(s.has_pending_peer_from("s-exp", 0.0));
    // Le PeerMessage a été journalisé à la remise (écriture stdin)
    // avant le kill (#498) — une seule occurrence, pas de doublon.
    assert_eq!(
        journal_kinds(&dir)
            .iter()
            .filter(|&&k| k == "peer_message")
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #472 review : un steer PAIR en vol pendant un /clear (contexte
/// effacé) est abandonné avec le reste — ni PeerMessage tardif dans
/// le journal frais, ni remise en file sans sémantique.
#[tokio::test]
async fn peer_steer_interrupted_by_clear_is_dropped() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("peer-steer-clear", "native-peer-steer-clear");
    let agent = fake_agent_steer_hang(&dir, false, 2);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-peer-steer-clear".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("main turn", false, false).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let s2 = s.clone();
    tokio::spawn(async move { s2.send_peer_message(test_peer(), true).await });
    // Remise effective : PeerMessage au journal, steer_pending soldé
    // (#498) — le RPC reste en vol.
    assert!(wait_journal_kind(&dir, "peer_message").await);
    // Séquence de h_clear_session : kill → clear_context (stamp le
    // mark) → clear_queue. Le steer pair ne doit survivre nulle part.
    s.kill_for_respawn().await;
    s.clear_context().unwrap();
    s.clear_queue();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(s.steer_pending_snapshot().is_empty());
    assert!(s.queue_snapshot_flagged().0.is_empty());
    assert!(!s.has_pending_peer_from("s-exp", 0.0));
    assert!(!journal_kinds(&dir).contains(&"peer_message"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent ACP qui lance un petit-enfant `sleep 300` au démarrage
/// (même groupe de processus, env marqueur héritée) et consigne son
/// pid + la valeur du marqueur dans `dir/tree.pid` / `tree.env` —
/// reproduit la chaîne wrapper node → binaire natif de codex-acp.
#[cfg(unix)]
fn fake_agent_tree(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-tree.py");
    let pidfile = dir.join("tree.pid");
    let envfile = dir.join("tree.env");
    std::fs::write(
        &script,
        format!(
            r#"import sys, json, subprocess, os

p = subprocess.Popen(["sleep", "300"])
with open({pidfile:?}, "w") as f:
    f.write(str(p.pid))
with open({envfile:?}, "w") as f:
    f.write(os.environ.get("AGENTCONTROL_AGENT_TREE", ""))

def ok(mid, result):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": result}}), flush=True)

def err(mid, message):
    print(json.dumps({{"jsonrpc": "2.0", "id": mid,
        "error": {{"code": -32000, "message": message}}}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {{"protocolVersion": 1,
                 "agentCapabilities": {{"loadSession": True}}}})
    elif method == "session/load":
        ok(mid, {{"sessionId": "native-tree"}})
    elif method == "session/new":
        ok(mid, {{"sessionId": "new-native-1"}})
    elif method == "session/prompt":
        ok(mid, {{"stopReason": "end_turn"}})
"#,
            pidfile = pidfile.display(),
            envfile = envfile.display(),
        ),
    )
    .unwrap();
    script
}

#[cfg(unix)]
fn pid_dead(pid: u32) -> bool {
    for _ in 0..150 {
        if unsafe { libc::kill(pid as i32, 0) } != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// #546 : la mort d'une session doit tuer l'ARBRE de l'adaptateur,
/// pas seulement le leader — sinon les petits-enfants (binaire natif
/// des wrappers npm) survivent en orphelins. Et le spawn pose le
/// marqueur env qui permet la réconciliation au boot.
#[cfg(unix)]
#[tokio::test]
async fn kill_terminates_whole_process_tree() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("treekill", "native-tree");
    let agent = fake_agent_tree(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-tree".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    // Le petit-enfant a démarré et porte le marqueur (pid du démon =
    // ce process de test).
    let pidfile = dir.join("tree.pid");
    let mut gpid = 0u32;
    for _ in 0..100 {
        if let Ok(t) = std::fs::read_to_string(&pidfile) {
            if let Ok(p) = t.trim().parse::<u32>() {
                gpid = p;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(gpid > 0, "grandchild pidfile missing");
    let marker = std::fs::read_to_string(dir.join("tree.env")).unwrap();
    assert_eq!(marker.trim(), std::process::id().to_string());

    s.kill().await;
    assert!(pid_dead(gpid), "grandchild pid {gpid} survived kill()");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent ACP qui spawn un `sleep 300`, consigne son pid puis
/// MEURT immédiatement (exit → EOF stdout) — reproduit un crash du
/// leader adaptateur avec descendants vivants (#546).
#[cfg(unix)]
fn fake_agent_sudden_exit(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-exit.py");
    let pidfile = dir.join("exit-tree.pid");
    std::fs::write(
        &script,
        format!(
            r#"import sys, subprocess

p = subprocess.Popen(["sleep", "300"])
with open({pidfile:?}, "w") as f:
    f.write(str(p.pid))
sys.exit(0)
"#,
            pidfile = pidfile.display(),
        ),
    )
    .unwrap();
    script
}

/// #546 : la mort subite du leader (crash, stdout fermé) doit tuer
/// l'arbre — sinon les descendants (binaire natif du wrapper npm)
/// survivent en orphelins jusqu'au prochain boot.
#[cfg(unix)]
#[tokio::test]
async fn leader_exit_terminates_whole_process_tree() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("treeexit", "native-exit");
    let agent = fake_agent_sudden_exit(&dir);
    let cmd = vec![py, agent.display().to_string()];
    // Le process meurt pendant/après le handshake — spawn_agent
    // renvoie une erreur ou un ok suivi d'un dead ; dans les deux cas
    // l'arbre doit être mort.
    let _ = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-exit".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await;

    let pidfile = dir.join("exit-tree.pid");
    let mut gpid = 0u32;
    for _ in 0..100 {
        if let Ok(t) = std::fs::read_to_string(&pidfile) {
            if let Ok(p) = t.trim().parse::<u32>() {
                gpid = p;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(gpid > 0, "grandchild pidfile missing");
    // Laisse le watcher/on_agent_exit faire son travail (poll 2 s).
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(pid_dead(gpid), "grandchild pid {gpid} survived leader exit");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #546 : EOF stdout (reader) et mort du leader (watcher try_wait)
/// signalent la même mort — on_agent_exit ne doit s'exécuter qu'une
/// fois, sinon double sysline agent_exited et last_error.count +2.
#[cfg(unix)]
#[tokio::test]
async fn agent_exit_is_handled_once() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("once", "live-native");
    let agent = fake_agent(&dir, false);
    let cmd = vec![py, agent.display().to_string()];
    let ok = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("live-native".into()),
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    // Mort subite non sollicitée : ni kill() ni handshake raté — les
    // DEUX chemins (EOF + watcher) arrivent pour la même gen.
    let cpid = s
        .child
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|(_, p)| *p)
        .expect("child pid after spawn");
    unsafe { libc::kill(cpid as i32, libc::SIGKILL) };
    // Watcher (poll 2 s) + EOF reader — laisser les deux passer.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(s.meta_snapshot().state, "dead");
    let le = s
        .meta_snapshot()
        .last_error
        .expect("last_error dead attendu");
    assert_eq!(le.count, 1, "on_agent_exit a compté la mort deux fois");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #546 : shutdown armé PENDANT un spawn en vol — la course exacte
/// de kill_all_session_trees (flag posé, puis kill_for_respawn sur
/// l'instantané) contre un spawn_agent qui dépose son process après
/// le passage de la session. Le process déposé doit être tué par le
/// rattrapage final de spawn_agent, pas fuir à process::exit.
#[cfg(unix)]
#[tokio::test]
async fn shutdown_during_spawn_kills_deposited_tree() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("shutspawn", "native-shut");
    // session/new dort 1,2 s côté fake agent : la fenêtre entre le
    // dépôt du child et la fin du handshake est large.
    let agent = fake_agent_slow_config(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let s2 = Arc::clone(&s);
    let cmd2 = cmd.clone();
    let spawn = tokio::spawn(async move {
        s2.spawn_agent(
            &cmd2,
            &Default::default(),
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
    });
    // Le child est déposé en slot dès le spawn du process, avant la
    // fin du handshake : attendre qu'il existe puis armer shutdown —
    // le check d'entrée est déjà passé, seul le rattrapage final
    // peut encore le voir.
    let mut cpid = 0u32;
    for _ in 0..400 {
        cpid = s
            .child
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|(_, p)| *p)
            .unwrap_or(0);
        if cpid > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(cpid > 0, "child never deposited");
    s.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    let r = spawn.await.expect("spawn task");
    assert!(r.is_err(), "spawn would have leaked a tree: {r:?}");
    assert!(
        pid_dead(cpid),
        "deposited agent pid {cpid} survived shutdown"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #585 : faux agent qui, APRÈS avoir soldé le session/prompt
/// (stopReason end_turn), continue d'émettre des updates — chunk +
/// `agent_activity` true puis false — comme le fait acp-claude quand
/// une sidechain Task / un tour autonome de task-notification
/// survit au result du tour parent.
fn fake_agent_bg_activity(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-bgact.py");
    std::fs::write(
        &script,
        r#"import sys, json, time, os

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def update(sid, upd):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": sid, "update": upd}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/new":
        ok(mid, {"sessionId": "n-bg"})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        # La course exacte de la review #652 : la notification
        # agent_activity part AVANT la réponse du prompt — le
        # lecteur traite l'update (état encore « working » →
        # no-op de transition) puis la réponse solde le prompt ;
        # la transition idle de prompt_rpc doit respecter le
        # drapeau persisté, sinon l'épisode resterait invisible.
        # BG_AFTER=1 : le signal part APRÈS la réponse du prompt —
        # la session est réellement retombée « idle » quand
        # agent_activity:true arrive (chemin nominal idle→working).
        after = os.environ.get("BG_AFTER") == "1"
        if not after:
            update(sid, {"sessionUpdate": "agent_message_chunk",
                         "content": {"type": "text", "text": "bg"}})
            update(sid, {"sessionUpdate": "agent_activity", "active": True})
        ok(mid, {"stopReason": "end_turn"})
        if after:
            # BG_AFTER_DELAY_MS : 0 = notification collée à la
            # réponse (fenêtre de course review #652 r4) ; >0 = la
            # session est réellement retombée « idle » d'abord
            # (chemin nominal idle→working).
            time.sleep(float(os.environ.get("BG_AFTER_DELAY_MS", "0")) / 1000)
            update(sid, {"sessionUpdate": "agent_message_chunk",
                         "content": {"type": "text", "text": "bg"}})
            update(sid, {"sessionUpdate": "agent_activity", "active": True})
        # La clôture attend un fichier-témoin : le test vérifie
        # l'état PENDANT la fenêtre background (prompt soldé, agent
        # encore occupé) avant de la libérer — déterministe, pas de
        # sleep censé suffire (review #652).
        flag = os.environ.get("BG_FLAG") or "/nonexistent-bg-flag"
        while not os.path.exists(flag):
            time.sleep(0.02)
        update(sid, {"sessionUpdate": "agent_activity", "active": False})
"#,
    )
    .unwrap();
    script
}

/// #585 régression : une session/prompt soldé ne doit PAS laisser la
/// session « idle » pendant que l'agent produit encore des frames
/// hors prompt (sidechain Task, tour autonome). `agent_activity`
/// doit la faire rebasculer « working » jusqu'à la clôture du
/// signal — sinon la gemme sidebar ment (bug observé : tour actif
/// affiché idle ~25 min).
///
/// Couvre la course de la review #652 : `agent_activity:true` arrive
/// AVANT la réponse du prompt (même fil, état encore « working » →
/// no-op de transition) — sans drapeau `agent_bg_active` persisté,
/// la transition idle de prompt_rpc recouvrait le signal et
/// l'épisode restait invisible. Le fake bloque la clôture sur un
/// fichier-témoin : le test assert l'état PENDANT la fenêtre
/// background, déterministe.
#[tokio::test]
async fn agent_activity_out_of_prompt_restores_working() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("bgact", "n-bg");
    let flag = dir.join("bg-go");
    let agent = fake_agent_bg_activity(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let envs =
        std::collections::HashMap::from([("BG_FLAG".to_string(), flag.display().to_string())]);
    let ok = s
        .spawn_agent(
            &cmd,
            &envs,
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());

    // Séquence des transitions d'état, dans l'ordre — les events
    // StatusChanged sont émis à chaque set_state (aucun polling,
    // aucune fenêtre manquée). Abonnement APRÈS le spawn : son
    // « idle » initial ne fait pas partie de l'épisode testé.
    let mut rx = s.events_tx.subscribe();
    s.send_prompt("hi", false, false).await.unwrap();

    // Attend la résolution du prompt (active_prompts retombé à 0)
    // puis laisse prompt_rpc finir sa transition — le fake n'a PAS
    // encore émis agent_activity:false (flag absent), la fenêtre
    // background est grande ouverte.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while s.active_prompts.load(Ordering::SeqCst) > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt never resolved"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // ÉTAT CLÉ : prompt soldé, agent_activity:false pas encore émis
    // — la session DOIT être « working » (sidechain en vol), pas
    // « idle ». Sans le drapeau persisté elle serait déjà « idle ».
    let mid = s.meta_snapshot().state;
    assert_eq!(mid, "working", "état pendant la fenêtre background: {mid}");

    // Libère la clôture : agent_activity:false → retour « idle ».
    std::fs::write(&flag, b"go").unwrap();
    let mut states: Vec<String> = Vec::new();
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
        {
            if let EventKind::StatusChanged { state } = ev.kind {
                states.push(state);
                if states.last().map(String::as_str) == Some("idle") && states.len() >= 2 {
                    break;
                }
            }
        }
    }
    assert_eq!(
        states.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["working", "idle"],
        "séquence d'états: {states:?}"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #585 / review #652 : chemin nominal — agent_activity:true arrive
/// APRÈS que la session soit réellement retombée « idle » (pas la
/// course « pendant le prompt » du test précédent) : idle → working
/// → idle complet.
#[tokio::test]
async fn agent_activity_after_idle_restores_working() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("bgact2", "n-bg2");
    let flag = dir.join("bg-go");
    let agent = fake_agent_bg_activity(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let envs = std::collections::HashMap::from([
        ("BG_FLAG".to_string(), flag.display().to_string()),
        ("BG_AFTER".to_string(), "1".to_string()),
        // 150 ms : le « idle » du prompt est réellement posé avant
        // la notification — chemin nominal idle→working.
        ("BG_AFTER_DELAY_MS".to_string(), "150".to_string()),
    ]);
    let ok = s
        .spawn_agent(
            &cmd,
            &envs,
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    let mut rx = s.events_tx.subscribe();
    s.send_prompt("hi", false, false).await.unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut states: Vec<String> = Vec::new();
    // Phase 1 : attendre working(prompt) → idle(prompt soldé) →
    // working(agent_activity post-idle). Le fake est ensuite bloqué
    // sur le fichier-témoin — la fenêtre background reste ouverte.
    while tokio::time::Instant::now() < deadline {
        let n = states.len();
        if n >= 3
            && states[n - 3..]
                .iter()
                .map(String::as_str)
                .eq(["working", "idle", "working"])
        {
            break;
        }
        if let Ok(Ok(ev)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
        {
            if let EventKind::StatusChanged { state } = ev.kind {
                states.push(state);
            }
        }
    }
    let n = states.len();
    assert!(
        n >= 3
            && states[n - 3..]
                .iter()
                .map(String::as_str)
                .eq(["working", "idle", "working"]),
        "chemin idle→working non observé: {states:?}"
    );
    // Libère la clôture → idle final, sans autre transition.
    std::fs::write(&flag, b"go").unwrap();
    let mut tail: Vec<String> = Vec::new();
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
        {
            if let EventKind::StatusChanged { state } = ev.kind {
                tail.push(state);
                if tail.last().map(String::as_str) == Some("idle") {
                    break;
                }
            }
        }
    }
    assert_eq!(
        tail.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["idle"],
        "clôture: {tail:?} (états: {states:?})"
    );
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #585 / review #652 r4 : la lecture du drapeau et la transition
/// d'état doivent être atomiques — un `agent_activity:true` ne peut
/// pas être écrasé par un « idle » de fin de prompt qui lit le
/// drapeau avant sa mutation. Test de course réel : les deux
/// chemins critiques sont alignés sur une barrière et répétés —
/// l'invariant « drapeau posé ⇒ jamais idle » doit tenir à chaque
/// itération (avant le correctif, l'entrelacement perdait le signal
/// et laissait la session idle avec du travail en vol).
#[test]
fn bg_activity_flag_and_idle_transition_are_atomic() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (s, dir) = tmp_session("bgrace", "n-bgr");
        let flag = dir.join("bg-go");
        let agent = fake_agent_bg_activity(&dir);
        let cmd = vec![py, agent.display().to_string()];
        let envs =
            std::collections::HashMap::from([("BG_FLAG".to_string(), flag.display().to_string())]);
        let ok = s
            .spawn_agent(
                &cmd,
                &envs,
                None,
                true,
                json!([]),
                None,
                SpawnHints::default(),
            )
            .await
            .unwrap();
        assert!(ok && s.is_alive());
        // Laisse le spawn finir son propre « idle ».
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        for i in 0..400 {
            // État de départ contrôlé : working, drapeau levé.
            s.set_state("working");
            s.agent_bg_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            std::thread::scope(|scope| {
                let b1 = barrier.clone();
                let s1 = &s;
                let h1 = scope.spawn(move || {
                    b1.wait();
                    s1.settle_bg_end(None);
                });
                let b2 = barrier;
                let s2 = &s;
                let h2 = scope.spawn(move || {
                    b2.wait();
                    s2.note_agent_activity(true);
                });
                h1.join().unwrap();
                h2.join().unwrap();
            });
            let flag_set = s.agent_bg_active.load(std::sync::atomic::Ordering::SeqCst);
            let state = s.meta_snapshot().state;
            assert!(
                !(flag_set && state == "idle"),
                "itération {i}: drapeau posé mais état « idle » — le signal \
                 a été écrasé (course non atomique)"
            );
            // État final attendu : working (le signal a gagné ou le
            // drapeau a bloqué l'idle) — jamais idle avec drapeau.
            assert_eq!(state, "working", "itération {i}: état {state}");
        }
        s.kill().await;
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// #585 / review #652 r4 : la notification agent_activity:true est
/// émise IMMÉDIATEMENT après la réponse du prompt (BG_AFTER_DELAY_MS
/// absent = 0) — elle tombe dans la fenêtre exacte entre la lecture
/// du drapeau et la transition idle de prompt_rpc. Avec la
/// transition atomique (settle_bg_end sous meta), l'épisode
/// background ne peut JAMAIS laisser la session « idle » : soit le
/// signal pose le drapeau avant le solde (idle sauté), soit le idle
/// est posé puis le signal rebascule en working. L'assertion porte
/// sur l'invariant, pas sur l'entrelacement réel.
#[tokio::test]
async fn agent_activity_racing_prompt_settle_stays_working() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("bgrace2", "n-bgr2");
    let flag = dir.join("bg-go");
    let agent = fake_agent_bg_activity(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let envs = std::collections::HashMap::from([
        ("BG_FLAG".to_string(), flag.display().to_string()),
        ("BG_AFTER".to_string(), "1".to_string()),
        // Pas de BG_AFTER_DELAY_MS → 0 : notification collée à la
        // réponse, dans la fenêtre de la course.
    ]);
    let ok = s
        .spawn_agent(
            &cmd,
            &envs,
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());
    s.send_prompt("hi", false, false).await.unwrap();

    // Attendre que l'épisode soit armé (drapeau posé) : à cet
    // instant l'état DOIT être « working » — jamais « idle » avec
    // du travail background en vol (invariant atomique).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let armed = s.agent_bg_active.load(std::sync::atomic::Ordering::SeqCst);
        let state = s.meta_snapshot().state;
        assert!(
            !(armed && state == "idle"),
            "drapeau posé mais état « idle » — signal écrasé par la course"
        );
        if armed && state == "working" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "agent_activity jamais armé (état {state})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Libère la clôture → idle final.
    std::fs::write(&flag, b"go").unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if s.meta_snapshot().state == "idle" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "jamais retourné idle après agent_activity:false"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Faux agent pour la fenêtre session/load (#652 review r6) :
/// annonce loadSession ; pendant session/load émet des updates
/// (replay poubelle + agent_activity:true LIVE) AVANT la réponse —
/// le filtre de replay ne doit pas perdre le signal. Ensuite
/// attend le fichier-témoin BG_FLAG pour émettre active:false,
/// tout en répondant aux requêtes éventuelles du spawn.
fn fake_agent_bg_load(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-bgload.py");
    std::fs::write(
        &script,
        r#"import sys, json, time, os, select

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def update(sid, upd):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": sid, "update": upd}}), flush=True)

flag = os.environ.get("BG_FLAG", "/nonexistent-bg-flag")

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1,
                 "agentCapabilities": {"loadSession": True}})
    elif method == "session/load":
        sid = params.get("sessionId")
        # Update de replay (filtré) puis le signal LIVE — les deux
        # arrivent pendant loading_replay, avant la réponse.
        update(sid, {"sessionUpdate": "agent_message_chunk",
                     "content": {"type": "text", "text": "hist"}})
        update(sid, {"sessionUpdate": "agent_activity", "active": True})
        ok(mid, {"sessionId": sid})
        # Fenêtre d'observation : attendre le témoin pour émettre la
        # clôture — les requêtes spawn intermédiaires sont servies.
        deadline = time.time() + 30
        while not os.path.exists(flag) and time.time() < deadline:
            r, _, _ = select.select([sys.stdin], [], [], 0.05)
            if r:
                try:
                    m2 = json.loads(sys.stdin.readline())
                except Exception:
                    continue
                mid2 = m2.get("id")
                meth2 = m2.get("method")
                if mid2 is not None and meth2:
                    ok(mid2, {"sessionId": sid} if meth2 == "session/load" else {})
        update(sid, {"sessionUpdate": "agent_activity", "active": False})
    elif method == "session/new":
        ok(mid, {"sessionId": "n-bgload"})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
    elif method in ("session/set_config_option", "session/set_mode",
                    "session/set_model"):
        ok(mid, {})
"#,
    )
    .unwrap();
    script
}

/// #585 / review #652 r6 : une task/sidechain qui reprend PENDANT le
/// session/load émet agent_activity:true une seule fois (bg_active
/// déduplique la suite). Si le filtre de replay le perd, la session
/// reste « idle » pendant toute la reprise autonome — et le
/// agent_activity:false final ne répare rien. Le signal est un état
/// LIVE, pas de l'historique : il doit passer le filtre, et le
/// solde de spawn doit respecter le drapeau.
#[tokio::test]
async fn agent_activity_during_load_survives_replay_filter() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("bgload", "native-bgload");
    let flag = dir.join("bg-go");
    let agent = fake_agent_bg_load(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let envs =
        std::collections::HashMap::from([("BG_FLAG".to_string(), flag.display().to_string())]);
    let ok = s
        .spawn_agent(
            &cmd,
            &envs,
            Some("native-bgload".into()),
            true, // skip_replay : le filtre loading_replay est actif
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());

    // Le signal émis pendant le replay a armé le drapeau : le solde
    // de spawn doit laisser « working », pas « idle ».
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let state = s.meta_snapshot().state;
        assert!(
            !(s.agent_bg_active.load(std::sync::atomic::Ordering::SeqCst) && state == "idle"),
            "drapeau posé mais état « idle » — signal perdu au load"
        );
        if s.agent_bg_active.load(std::sync::atomic::Ordering::SeqCst) && state == "working" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "agent_activity du load jamais pris en compte (état {state})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Libère la clôture → idle.
    std::fs::write(&flag, b"go").unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if s.meta_snapshot().state == "idle" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "jamais retourné idle après agent_activity:false du load"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #585 / review #652 r8 : faux agent qui, pendant le session/prompt,
/// émet DEUX tool_call — un sidechain (`"sidechain": true`, peut
/// survivre au prompt principal) et un main-chain — puis
/// agent_activity:true, puis résout le prompt et se tait (outil
/// sidechain long et silencieux). La clôture (tool_call_update
/// completed + agent_activity:false) attend le fichier-témoin.
fn fake_agent_bg_tool(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agent-bgtool.py");
    std::fs::write(
        &script,
        r#"import sys, json, time, os

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def update(sid, upd):
    print(json.dumps({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": sid, "update": upd}}), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        ok(mid, {"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/new":
        ok(mid, {"sessionId": "n-bgtool"})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "sc-1",
                     "title": "Task", "kind": "execute", "status": "pending",
                     "sidechain": True})
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "m-1",
                     "title": "Bash", "kind": "execute", "status": "pending"})
        update(sid, {"sessionUpdate": "agent_activity", "active": True})
        ok(mid, {"stopReason": "end_turn"})
        flag = os.environ.get("BG_FLAG") or "/nonexistent-bg-flag"
        while not os.path.exists(flag):
            time.sleep(0.02)
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "sc-1",
                     "status": "completed"})
        update(sid, {"sessionUpdate": "agent_activity", "active": False})
"#,
    )
    .unwrap();
    script
}

/// #585 / review #652 r8 : la purge tool_inflight de fin de prompt ne
/// doit PAS effacer un outil sidechain encore en vol — sinon pendant
/// son silence légitime (long build de sous-agent) le watchdog voit
/// « working » + 0 outil → nudge « continue your task » puis
/// session/cancel/respawn, perturbant exactement le cas du bug.
/// Le test vérifie : après résolution du prompt, seul le call id
/// sidechain survit dans tool_inflight ; un watchdog_tick au-delà du
/// seuil de silence ne produit NI nudge NI escalation ; la clôture
/// (tool_call_update completed) nettoie les deux ensembles.
#[tokio::test]
async fn sidechain_tool_survives_prompt_resolution_for_watchdog() {
    let Some(py) = python() else {
        eprintln!("python missing — test skipped");
        return;
    };
    let (s, dir) = tmp_session("bgtool", "n-bgtool");
    let flag = dir.join("bg-go");
    let agent = fake_agent_bg_tool(&dir);
    let cmd = vec![py, agent.display().to_string()];
    let envs =
        std::collections::HashMap::from([("BG_FLAG".to_string(), flag.display().to_string())]);
    let ok = s
        .spawn_agent(
            &cmd,
            &envs,
            None,
            true,
            json!([]),
            None,
            SpawnHints::default(),
        )
        .await
        .unwrap();
    assert!(ok && s.is_alive());

    s.send_prompt("hi", false, false).await.unwrap();

    // Attend la résolution du prompt + la transition de solde — le
    // fake reste bloqué sur le fichier-témoin, la fenêtre bg est
    // grande ouverte.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while s.active_prompts.load(Ordering::SeqCst) > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt never resolved"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // La purge de fin de tour a conservé l'outil sidechain et
    // évincé le main-chain ; l'épisode bg garde « working ».
    {
        let ti = s.tool_inflight.lock().unwrap();
        assert!(ti.contains_key("sc-1"), "outil sidechain évincé: {ti:?}");
        assert!(!ti.contains_key("m-1"), "outil main-chain conservé: {ti:?}");
    }
    assert!(s.tool_inflight_bg.lock().unwrap().contains("sc-1"));
    assert_eq!(s.meta_snapshot().state, "working");

    // Silence prolongé au-delà du seuil : le watchdog journalise
    // l'épisode mais NE doit NI nudge NI escalader — l'outil
    // sidechain en vol est une attente légitime.
    let cfg = crate::server::WatchdogCfg {
        enabled: true,
        silence_secs: 60,
        nudge: true,
        escalate_secs: 0,
        respawn_secs: 0,
        check_secs: 20,
    };
    s.watch.lock().unwrap().last_event =
        std::time::Instant::now() - std::time::Duration::from_secs(120);
    assert!(!s.watchdog_tick(&cfg));
    assert!(
        s.prompt_queue.lock().unwrap().is_empty(),
        "nudge watchdog parti pendant un outil sidechain en vol"
    );

    // Libère la clôture : tool_call_update completed +
    // agent_activity:false → idle, et les deux ensembles sont
    // purgés par la fin de l'outil.
    std::fs::write(&flag, b"go").unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if s.meta_snapshot().state == "idle" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "jamais retourné idle après clôture bg"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Laisse la notification tool_call_update se traiter.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(s.tool_inflight.lock().unwrap().is_empty());
    assert!(s.tool_inflight_bg.lock().unwrap().is_empty());
    s.kill().await;
    let _ = std::fs::remove_dir_all(&dir);
}
