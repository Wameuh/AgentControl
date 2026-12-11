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
        setup_argv: None,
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
        None,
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
            setup_argv: None,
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
        None,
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
        None,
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
        None,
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

// ---------------------------------------------------------------------------
// Wipe de credentials + flux setup-token (#480)
// ---------------------------------------------------------------------------

/// Écrit `.credentials.json` sous un `CLAUDE_CONFIG_DIR` temporaire et
/// retourne (env, dir) — env prête pour les sondes/fonctions testées.
fn creds_env(body: &str) -> (HashMap<String, String>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "ac-creds-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".credentials.json"), body).unwrap();
    let mut env = HashMap::new();
    env.insert("CLAUDE_CONFIG_DIR".to_string(), dir.display().to_string());
    (env, dir)
}

/// Le wipe exact de l'incident : accessToken/refreshToken vides,
/// expiresAt 0, métadonnées (subscriptionType, scopes) intactes —
/// distingué du « jamais connecté » (fichier absent ou sans oauth).
#[test]
fn credentials_wiped_detects_blanked_tokens() {
    let (env, dir) = creds_env(
        r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"",
            "expiresAt":0,"subscriptionType":"max","scopes":["user:inference"]}}"#,
    );
    assert!(claude_credentials_wiped(&env));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn credentials_wiped_rejects_other_states() {
    // Fichier absent → pas de wipe.
    let dir = std::env::temp_dir().join(format!("ac-creds-none-{}", std::process::id()));
    let mut env = HashMap::new();
    env.insert("CLAUDE_CONFIG_DIR".to_string(), dir.display().to_string());
    assert!(!claude_credentials_wiped(&env));
    // Jetons remplis → login normal, pas un wipe.
    let (env, d1) = creds_env(
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat-aaa","refreshToken":"rt",
            "expiresAt":1893456000,"subscriptionType":"max"}}"#,
    );
    assert!(!claude_credentials_wiped(&env));
    let _ = std::fs::remove_dir_all(&d1);
    // Tokens vides mais AUCUNE métadonnée → fichier vide = jamais loggé.
    let (env, d2) =
        creds_env(r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0}}"#);
    assert!(!claude_credentials_wiped(&env));
    // Structure sans claudeAiOauth → pas un fichier de credentials.
    let (env, d3) = creds_env(r#"{"other":true}"#);
    assert!(!claude_credentials_wiped(&env));
    let _ = std::fs::remove_dir_all(&d2);
    let _ = std::fs::remove_dir_all(&d3);
}

/// La sonde complète distingue Wiped de LoggedOut : `auth status`
/// dit loggedIn:false dans les deux cas — c'est la structure du
/// fichier credentials qui tranche (driver.tool == "claude" requis).
#[test]
fn probe_status_reports_wiped() {
    let (mut driver, dir) = status_driver("#!/bin/sh\necho '{\"loggedIn\":false}'\n".into());
    driver.tool = "claude";
    let (env, cdir) = creds_env(
        r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"",
            "expiresAt":0,"subscriptionType":"max"}}"#,
    );
    let probe = probe_status_full(&driver, &env);
    assert_eq!(probe.status, AuthStatus::Wiped);
    assert_eq!(probe.status.badge_state(), "wiped");
    // Même sonde sans fichier credentials → simple LoggedOut.
    let mut env2 = HashMap::new();
    env2.insert(
        "CLAUDE_CONFIG_DIR".to_string(),
        dir.join("no-creds").display().to_string(),
    );
    assert_eq!(
        probe_status_full(&driver, &env2).status,
        AuthStatus::LoggedOut
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cdir);
}

/// `claude setup-token` de bout en bout : URL OAuth → code collé →
/// le CLI émet `sk-ant-oat…` sur stdout → flux done, token capturé
/// par le sink et JAMAIS dans les events ni le snapshot.
#[tokio::test]
async fn flow_setup_token_captures_secret() {
    // Token réaliste (~100 car.) — le plancher de capture est 64 :
    // un fragment hard-wrapé/tronqué ne doit JAMAIS être persisté.
    let token = format!("sk-ant-oat01-{}", "Ab3_-xY9".repeat(12));
    assert!(token.len() >= 64);
    let (mut driver, dir) = fake_driver(
        format!(
            "#!/bin/sh\n\
             echo 'visit: https://claude.ai/oauth/authorize?state=tok1'\n\
             printf 'Paste code here if prompted > '\n\
             read code\n\
             echo 'Authorization code received, generating token…'\n\
             echo '{token}'\n\
             echo 'Setup token generated successfully'\n"
        ),
        LoginMode::SetupToken,
    );
    driver.setup_argv = Some(&["setup-token"]);
    let (sink, events) = test_sink();
    let got: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let g = Arc::clone(&got);
    let token_sink: AuthTokenSink = Arc::new(move |tok: String| {
        g.lock().unwrap().push(tok);
        Box::pin(async { Ok(()) })
            as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
    });
    let flow = AuthFlow::start(
        "a-test".into(),
        "claude".into(),
        driver,
        HashMap::new(),
        sink,
        Arc::new(|| AuthStatus::LoggedOut), // la sonde ne doit PAS valider
        Some(token_sink),
    )
    .unwrap();
    wait_state(&flow, "awaiting_input").await;
    flow.feed("auth-code-xyz").await.unwrap();
    wait_state(&flow, "done").await;
    // Le token est remonté au sink, une seule fois.
    assert_eq!(got.lock().unwrap().as_slice(), std::slice::from_ref(&token));
    // Jamais dans les events ni le snapshot : ni output, ni url,
    // ni last_line, ni detail.
    let evs = events.lock().unwrap();
    for (k, v) in evs.iter() {
        let blob = v.to_string();
        assert!(
            !blob.contains(&token),
            "token fuité dans l'event {k}: {blob}"
        );
    }
    let snap = flow.snapshot();
    assert!(!snap.to_string().contains(&token), "token dans le snapshot");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Token setup-token fragmenté sur DEUX lignes (wrap/troncature,
/// #480 review) : AUCUNE correspondance contiguë valide → pas de
/// token capté → échec explicite. Le fragment fait ~85 car. —
/// au-dessus de l'ancien plancher 64, sous le plancher 100 : le
/// cas réel observé (~79 car. sur ligne de 80 colonnes) est couvert.
/// Recoudre les fragments serait ambigu (le texte suivant peut
/// commencer par des caractères du charset) — jamais de fragment
/// persisté.
#[tokio::test]
async fn flow_setup_token_split_lines_not_persisted() {
    let token = format!("sk-ant-oat01-{}", "Ab3_-xY9".repeat(12));
    assert!(token.len() >= 100);
    let (frag1, frag2) = token.split_at(85);
    let (mut driver, dir) = fake_driver(
        format!(
            "#!/bin/sh\n\
             echo 'visit: https://claude.ai/oauth/authorize?state=tok3'\n\
             printf 'Paste code here if prompted > '\n\
             read code\n\
             echo 'generating…'\n\
             echo '{frag1}'\n\
             echo '{frag2}'\n\
             echo 'done'\n"
        ),
        LoginMode::SetupToken,
    );
    driver.setup_argv = Some(&["setup-token"]);
    let (sink, _events) = test_sink();
    let got: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let g = Arc::clone(&got);
    let token_sink: AuthTokenSink = Arc::new(move |tok: String| {
        g.lock().unwrap().push(tok);
        Box::pin(async { Ok(()) })
            as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
    });
    let flow = AuthFlow::start(
        "a-test".into(),
        "claude".into(),
        driver,
        HashMap::new(),
        sink,
        Arc::new(|| AuthStatus::LoggedOut),
        Some(token_sink),
    )
    .unwrap();
    wait_state(&flow, "awaiting_input").await;
    flow.feed("auth-code-xyz").await.unwrap();
    wait_state(&flow, "failed").await;
    // Rien de persisté — ni fragment ni faux token recousu.
    assert!(got.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un fragment trop court (wrap + troncature) ne doit JAMAIS être
/// persisté : le flux échoue explicitement.
#[tokio::test]
async fn flow_setup_token_fragment_rejected() {
    let (mut driver, dir) = fake_driver(
        "#!/bin/sh\n\
         echo 'visit: https://claude.ai/oauth/authorize?state=tok4'\n\
         printf 'Paste code here if prompted > '\n\
         read code\n\
         echo 'sk-ant-oat01-SHORT'\n\
         echo 'done'\n"
            .into(),
        LoginMode::SetupToken,
    );
    driver.setup_argv = Some(&["setup-token"]);
    let (sink, _events) = test_sink();
    let flow = AuthFlow::start(
        "a-test".into(),
        "claude".into(),
        driver,
        HashMap::new(),
        sink,
        Arc::new(|| AuthStatus::LoggedOut),
        None,
    )
    .unwrap();
    wait_state(&flow, "awaiting_input").await;
    flow.feed("auth-code-xyz").await.unwrap();
    wait_state(&flow, "failed").await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sortie du CLI setup-token SANS token → échec explicite (jamais
/// de done sans secret persisté).
#[tokio::test]
async fn flow_setup_token_without_token_fails() {
    let (mut driver, dir) = fake_driver(
        "#!/bin/sh\n\
         echo 'visit: https://claude.ai/oauth/authorize?state=tok2'\n\
         printf 'Paste code here if prompted > '\n\
         read code\n\
         echo 'something went wrong'\n\
         exit 1\n"
            .into(),
        LoginMode::SetupToken,
    );
    driver.setup_argv = Some(&["setup-token"]);
    let (sink, _events) = test_sink();
    let flow = AuthFlow::start(
        "a-test".into(),
        "claude".into(),
        driver,
        HashMap::new(),
        sink,
        Arc::new(|| AuthStatus::LoggedOut),
        None,
    )
    .unwrap();
    wait_state(&flow, "awaiting_input").await;
    flow.feed("code").await.unwrap();
    wait_state(&flow, "failed").await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// `claude setup-token` est un TUI Ink en raw mode : Entrée = '\r',
/// un '\n' collé au burst du collage est absorbé comme de la suite
/// du paste (#480 review round 3). Ce fake python passe le tty en
/// raw et n'accepte la soumission QUE sur '\r' — un feed qui
/// écrirait "code\n" en une seule écriture resterait bloqué (le
/// '\n' entre dans le champ au lieu de soumettre) et le test
/// échouerait au deadline.
#[tokio::test]
async fn flow_setup_token_pty_requires_cr_submit() {
    let token = format!("sk-ant-oat01-{}", "Qz8_-wX2".repeat(12));
    let (mut driver, dir) = fake_driver(
        format!(
            "#!/usr/bin/env python3
import os, sys, tty
tty.setraw(0)
sys.stdout.write('visit: https://claude.ai/oauth/authorize?state=raw1\\n')
sys.stdout.write('Paste code here if prompted > ')
sys.stdout.flush()
code = b''
while True:
    ch = os.read(0, 1)
    if not ch or ch == b'\\r':
        break
    code += ch
sys.stdout.write('\\ncode=%r\\n' % code)
sys.stdout.write('generating token…\\n')
sys.stdout.write('{token}\\n')
sys.stdout.write('Setup token generated successfully\\n')
sys.stdout.flush()
"
        ),
        LoginMode::SetupToken,
    );
    driver.setup_argv = Some(&["setup-token"]);
    let (sink, _events) = test_sink();
    let got: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let g = Arc::clone(&got);
    let token_sink: AuthTokenSink = Arc::new(move |tok: String| {
        g.lock().unwrap().push(tok);
        Box::pin(async { Ok(()) })
            as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
    });
    let flow = AuthFlow::start(
        "a-test".into(),
        "claude".into(),
        driver,
        HashMap::new(),
        sink,
        Arc::new(|| AuthStatus::LoggedOut),
        Some(token_sink),
    )
    .unwrap();
    wait_state(&flow, "awaiting_input").await;
    flow.feed("auth-code-xyz").await.unwrap();
    wait_state(&flow, "done").await;
    assert_eq!(got.lock().unwrap().as_slice(), std::slice::from_ref(&token));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `find_setup_token` : seul un `sk-ant-oat…` COMPLET (≥100 car.,
/// forme réelle ~108) est capté — un fragment de ~85 car. (wrap
/// observé ~79) et un `sk-ant-…` d'un autre type sont rejetés.
#[test]
fn setup_token_fragment_and_wrong_prefix_rejected() {
    let full = format!("sk-ant-oat01-{}", "xY9_-Ab3".repeat(12));
    assert!(full.len() >= 100);
    assert_eq!(find_setup_token(&full).as_deref(), Some(full.as_str()));
    let frag = &full[..85];
    assert!(frag.len() >= 64 && frag.len() < 100);
    assert!(find_setup_token(frag).is_none());
    // Une clé sk-ant-… qui n'est pas un setup-token n'est jamais captée.
    let other = format!("sk-ant-api03-{}", "z".repeat(120));
    assert!(find_setup_token(&other).is_none());
    // Le préfixe exige la forme `sk-ant-oat01-` : une autre version
    // de jeton (`oat99`, `oat-`) n'est pas persistée (review #550).
    for bad in [
        format!("sk-ant-oat99-{}", "y".repeat(120)),
        format!("sk-ant-oat-{}", "y".repeat(120)),
    ] {
        assert!(find_setup_token(&bad).is_none(), "{bad}");
    }
}

/// `refresh_expires_at` : les CLI actuels émettent `loginExpiresAt`
/// (clé documentée) en plus des variantes `*refresh*expir*` — les
/// deux doivent être reconnues (#480 review round 3).
#[test]
fn refresh_expires_at_loginexpiresat() {
    let v = serde_json::json!({
        "loggedIn": true,
        "loginExpiresAt": "2030-06-01T00:00:00Z"
    });
    let t = probe::refresh_token_expiry(&v).expect("loginExpiresAt non lu");
    assert_eq!(
        t,
        chrono::DateTime::parse_from_rfc3339("2030-06-01T00:00:00Z")
            .unwrap()
            .timestamp()
    );
    // Imbriqué + variante refresh historique : la plus proche gagne.
    let v2 = serde_json::json!({
        "oauth": { "refreshTokenExpiresAt": 4_102_444_800i64 }
    });
    assert_eq!(probe::refresh_token_expiry(&v2), Some(4_102_444_800));
    let v3 = serde_json::json!({ "oauth": { "expiresAt": 123 } });
    assert_eq!(probe::refresh_token_expiry(&v3), None);
}
