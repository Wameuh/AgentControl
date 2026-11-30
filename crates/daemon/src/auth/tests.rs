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
        vec![Box::leak(script.to_string_lossy().into_owned().into_boxed_str()) as &'static str]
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
        ev.lock()
            .unwrap()
            .push((e.kind.to_string(), e.fields.clone()));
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
    assert!(evs
        .iter()
        .any(|(k, v)| k == "state" && v["state"] == "done"));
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
    let path: &'static str = Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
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

/// Events collectés par le sink de test.
type TestEvents = Arc<Mutex<Vec<(String, Value)>>>;

fn test_sink() -> (AuthSink, TestEvents) {
    let events: TestEvents = Arc::new(Mutex::new(Vec::new()));
    let ev = Arc::clone(&events);
    let sink: AuthSink = Arc::new(move |e| {
        ev.lock()
            .unwrap()
            .push((e.kind.to_string(), e.fields.clone()));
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
