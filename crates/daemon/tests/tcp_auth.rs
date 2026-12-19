//! Intégration B1 : le port TCP exige `{"req":"auth","token":…}` en
//! première ligne non vide — mauvais/absent jeton → « auth-required »
//! puis fermeture ; timeout 10 s sur la ligne d'auth ; rotation via
//! `token_rotate` (unix) révoque les conns TCP ouvertes ; le socket
//! unix reste sans gate (confiance FS). Spawne un vrai démon sur un
//! AGENTCONTROL_HOME temporaire — unix seulement (daemon.sock).
#![cfg(unix)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixStream};
use tokio::process::{Child, Command};

type TcpReader = BufReader<tokio::net::tcp::OwnedReadHalf>;
type TcpWriter = tokio::net::tcp::OwnedWriteHalf;

/// Démon de test : home temporaire + config.toml bind_tcp loopback,
/// process tué à la fin du test.
struct TestDaemon {
    home: PathBuf,
    addr: String,
    child: Child,
    keep_home: bool,
}

impl TestDaemon {
    async fn spawn(tag: &str) -> Self {
        // Port libre : bind :0, lecture, drop — le démon re-bind aussitôt
        // (race acceptable en test ; un échec serait vu à l'étape poll).
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        let config = format!("bind_tcp = \"{addr}\"\n");
        let d = Self::launch(tag, &config, &addr, &[]);
        d.wait_ready().await;
        d
    }

    /// Spawn sans attente de readiness : config.toml arbitraire,
    /// `addr` = adresse testée par wait_ready/tcp (peut différer du
    /// bind, ex. bind 0.0.0.0 joint via 127.0.0.1), env vars en plus.
    /// Pour les cas où le démon doit REFUSER de démarrer (garde
    /// loopback) — l'appelant attend la sortie du process.
    fn launch(tag: &str, config: &str, addr: &str, envs: &[(&str, &str)]) -> Self {
        let home = std::env::temp_dir().join(format!("ac-tcpauth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self::launch_in(home, config, addr, envs)
    }

    /// Lance le démon sur un home existant (restart = même
    /// AGENTCONTROL_HOME) — ne purge pas le répertoire.
    fn launch_in(home: PathBuf, config: &str, addr: &str, envs: &[(&str, &str)]) -> Self {
        std::fs::write(home.join("config.toml"), config).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentcontrol-daemon"));
        cmd.env("AGENTCONTROL_HOME", &home)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn daemon");
        Self {
            home,
            addr: addr.to_string(),
            child,
            keep_home: false,
        }
    }

    /// Home temporaire + port TCP libre (bind :0, lecture, drop — le
    /// démon re-bind aussitôt ; race acceptable en test).
    fn prepare(tag: &str) -> (PathBuf, String) {
        let home = std::env::temp_dir().join(format!("ac-tcpauth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        (home, addr)
    }

    /// Boot un démon sur un home existant (restart = même home/addr).
    async fn spawn_at(home: PathBuf, addr: String) -> Self {
        let config = format!("bind_tcp = \"{addr}\"\n");
        let d = Self::launch_in(home, &config, &addr, &[]);
        d.wait_ready().await;
        d
    }

    /// Arrêt contrôlé pour un restart de test : garde le home (le
    /// second boot doit relire daemon.token) et attend la mort du
    /// process.
    async fn stop(mut self) {
        self.keep_home = true;
        let _ = self.child.kill().await;
    }

    /// Le listener TCP monte avant la fin de l'init (chargement des
    /// sessions, scan agents) — on poll l'accept plutôt qu'un sleep,
    /// puis l'existence de daemon.sock (bind juste après).
    async fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match TcpStream::connect(&self.addr).await {
                Ok(s) => {
                    drop(s);
                    break;
                }
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("daemon TCP {} unreachable: {e}", self.addr),
            }
        }
        while Instant::now() < deadline {
            if UnixStream::connect(self.home.join("daemon.sock"))
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("daemon.sock never bound in {}", self.home.display());
    }

    fn token(&self) -> String {
        std::fs::read_to_string(self.home.join("daemon.token"))
            .unwrap()
            .trim()
            .to_string()
    }

    async fn tcp(&self) -> (TcpReader, TcpWriter) {
        let s = TcpStream::connect(&self.addr).await.unwrap();
        let (r, w) = s.into_split();
        (BufReader::new(r), w)
    }

    /// Envoie une ligne brute sur la conn TCP (handshake d'auth ou
    /// requête), lit UNE réponse JSON. None = conn refermée / timeout.
    async fn tcp_roundtrip(r: &mut TcpReader, w: &mut TcpWriter, line: &str) -> Option<Value> {
        w.write_all(line.as_bytes()).await.ok()?;
        w.write_all(b"\n").await.ok()?;
        w.flush().await.ok()?;
        // (&mut r) : lines() consomme son receveur — une réemprunte
        // garde le BufReader réutilisable.
        let l = match tokio::time::timeout(Duration::from_secs(15), (&mut *r).lines().next_line())
            .await
        {
            Ok(Ok(Some(l))) => l,
            _ => return None,
        };
        serde_json::from_str(&l).ok()
    }

    /// Une requête brute sur le socket unix (pas de gate d'auth).
    async fn unix_call(&self, line: &str) -> Value {
        let s = UnixStream::connect(self.home.join("daemon.sock"))
            .await
            .unwrap();
        let (ur, mut uw) = s.into_split();
        let mut ur = BufReader::new(ur);
        uw.write_all(line.as_bytes()).await.unwrap();
        uw.write_all(b"\n").await.unwrap();
        uw.flush().await.unwrap();
        let l = tokio::time::timeout(Duration::from_secs(15), (&mut ur).lines().next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&l).unwrap()
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if !self.keep_home {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }
}

/// Contenu concaténé des `daemon.log*` du home de test (le fichier
/// courant peut tourner à minuit — on lit tous les datés présents).
fn daemon_log_text(home: &Path) -> String {
    let mut out = String::new();
    let Ok(rd) = std::fs::read_dir(home.join("logs")) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("daemon.log"))
                .unwrap_or(false)
        })
        .collect();
    paths.sort();
    for p in paths {
        if let Ok(s) = std::fs::read_to_string(&p) {
            out.push_str(&s);
        }
    }
    out
}

/// Poll le journal du démon jusqu'à la sous-chaîne attendue — le writer
/// tracing non-bloquant peut prendre quelques ms à flusher.
async fn wait_log_contains(home: &Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = daemon_log_text(home);
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "daemon.log missing {needle:?}\n--- tail ---\n{}",
            &text[text.len().saturating_sub(2000)..]
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_auth_gate() {
    let d = TestDaemon::spawn("gate").await;
    // Le jeton attendu, lu côté « admin » (même machine que le démon).
    let token = d.token();
    assert_eq!(token.len(), 64, "daemon.token = 32 octets hex");

    // ── 1. Première ligne non-JSON : « auth-required » + fermeture.
    let (mut r, mut w) = d.tcp().await;
    w.write_all(b"hello\n").await.unwrap();
    w.flush().await.unwrap();
    let l = (&mut r).lines().next_line().await.unwrap().unwrap();
    let v: Value = serde_json::from_str(&l).unwrap();
    assert_eq!(v["error"], "auth-required", "non-JSON first line: {v}");
    // Fermeture juste après la réponse.
    assert!((&mut r).lines().next_line().await.unwrap().is_none());

    // ── 2. JSON valide mais requête ≠ auth : idem, id propagé.
    let (mut r, mut w) = d.tcp().await;
    let v = TestDaemon::tcp_roundtrip(&mut r, &mut w, r#"{"id":7,"req":"daemon_status"}"#)
        .await
        .unwrap();
    assert_eq!(v["id"], 7);
    assert_eq!(v["error"], "auth-required", "non-auth request: {v}");
    assert!((&mut r).lines().next_line().await.unwrap().is_none());

    // ── 3. Mauvais jeton : auth-required, pas d'oracle sur la valeur.
    let (mut r, mut w) = d.tcp().await;
    let v = TestDaemon::tcp_roundtrip(
        &mut r,
        &mut w,
        r#"{"id":1,"req":"auth","token":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
    )
    .await
    .unwrap();
    assert_eq!(v["error"], "auth-required", "wrong token: {v}");

    // ── 4. Ligne HTTP : fermeture silencieuse (pas de réponse).
    let (mut r, mut w) = d.tcp().await;
    w.write_all(b"GET / HTTP/1.1\n").await.unwrap();
    w.flush().await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), (&mut r).lines().next_line())
        .await
        .unwrap()
        .unwrap();
    assert!(got.is_none(), "http line should close silently");

    // ── 5. Auth timeout : conn ouverte sans ligne → le démon referme
    // sous ~10 s (constant AUTH_TIMEOUT). Lancé en tâche pour ne pas
    // rallonger le test.
    let addr = d.addr.clone();
    let timeout_probe = tokio::spawn(async move {
        let t0 = Instant::now();
        let s = TcpStream::connect(addr).await.unwrap();
        let (mut r, _w) = s.into_split();
        let mut buf = [0u8; 4096];
        // EOF = le démon a refermé (le timeout auth est côté serveur).
        while matches!(r.read(&mut buf).await, Ok(n) if n > 0) {}
        t0.elapsed()
    });

    // ── 6. Bon jeton : {ok:true} puis une vraie RPC répond.
    let (mut r, mut w) = d.tcp().await;
    let auth = json!({"id": 1, "req": "auth", "token": token.as_str()}).to_string();
    let v = TestDaemon::tcp_roundtrip(&mut r, &mut w, &auth)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "good token: {v}");
    let v = TestDaemon::tcp_roundtrip(&mut r, &mut w, r#"{"id":2,"req":"daemon_status"}"#)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "rpc after auth: {v}");
    assert_eq!(v["result"]["auth"]["tcp"], true, "cap gate: {v}");

    // ── 7. Socket unix : pas de gate — daemon_status direct.
    let v = d.unix_call(r#"{"id":1,"req":"daemon_status"}"#).await;
    assert_eq!(v["ok"], true, "unix conn without auth: {v}");

    // ── 8. Rotation : token_rotate émis depuis une conn TCP
    // authentifiée — la réponse sort AVANT la révocation (drain).
    let (mut rt, mut wt) = d.tcp().await;
    let auth2 = json!({"id": 1, "req": "auth", "token": token.as_str()}).to_string();
    let v = TestDaemon::tcp_roundtrip(&mut rt, &mut wt, &auth2)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "re-auth before rotate: {v}");
    let v = TestDaemon::tcp_roundtrip(&mut rt, &mut wt, r#"{"id":2,"req":"token_rotate"}"#)
        .await
        .expect("rotate response should reach its own conn");
    assert_eq!(v["ok"], true, "token_rotate over tcp: {v}");
    assert!(
        v["result"].get("token").is_none(),
        "token never in RPC response: {v}"
    );
    let new_token = d.token();
    assert_ne!(new_token, token, "daemon.token must change on rotate");
    // Les deux conns TCP authentifiées (étapes 6 et 8) sont révoquées.
    let eof2 = tokio::time::timeout(Duration::from_secs(5), (&mut rt).lines().next_line())
        .await
        .unwrap()
        .unwrap();
    assert!(eof2.is_none(), "rotating conn must be revoked too");
    let eof = tokio::time::timeout(Duration::from_secs(5), (&mut r).lines().next_line())
        .await
        .unwrap()
        .unwrap();
    assert!(eof.is_none(), "rotated conn must be revoked");
    // Nouvelle conn : ancien jeton refusé, nouveau accepté.
    let (mut r2, mut w2) = d.tcp().await;
    let old = json!({"id": 1, "req": "auth", "token": token.as_str()}).to_string();
    let v = TestDaemon::tcp_roundtrip(&mut r2, &mut w2, &old)
        .await
        .unwrap();
    assert_eq!(v["error"], "auth-required", "old token after rotate: {v}");
    let (mut r3, mut w3) = d.tcp().await;
    let new = json!({"id": 1, "req": "auth", "token": new_token.as_str()}).to_string();
    let v = TestDaemon::tcp_roundtrip(&mut r3, &mut w3, &new)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "new token after rotate: {v}");

    // ── Timeout auth (probe lancée en 5) : fermée entre ~9 et 15 s.
    let elapsed = timeout_probe.await.unwrap();
    assert!(
        elapsed >= Duration::from_secs(9) && elapsed <= Duration::from_secs(15),
        "auth timeout ≈10 s, got {elapsed:?}"
    );
}

/// Handshake TCP avec `Request.client` : le démon journalise
/// `auth ok client=… v… os=…`, le close reprend la même identité, le
/// jeton ne fuite jamais dans daemon.log — et `daemon_log_tail` sert
/// la ligne au client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_auth_logs_client_identity() {
    let d = TestDaemon::spawn("ident").await;
    let token = d.token();
    let (mut r, mut w) = d.tcp().await;
    let auth = json!({
        "id": 1,
        "req": "auth",
        "token": token,
        "client": {
            "kind": "desktop",
            "version": "9.9.9-test",
            "platform": "testos"
        }
    })
    .to_string();
    let v = TestDaemon::tcp_roundtrip(&mut r, &mut w, &auth)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "auth with client identity: {v}");

    let ident = "client=desktop v9.9.9-test os=testos";
    let log = wait_log_contains(&d.home, &format!("auth ok {ident}")).await;
    assert!(
        log.contains("conn tcp"),
        "auth line should name the tcp conn:\n{log}"
    );
    assert!(
        !log.contains(&token),
        "daemon.log must never contain the token"
    );

    // Même visibilité via le RPC du panneau logs.
    let v = d
        .unix_call(r#"{"id":1,"req":"daemon_log_tail","limit":262144}"#)
        .await;
    assert_eq!(v["ok"], true, "daemon_log_tail: {v}");
    let data = v["result"]["data"].as_str().unwrap_or_default();
    assert!(
        data.contains(&format!("auth ok {ident}")),
        "log tail missing auth line:\n{data}"
    );
    assert!(
        !data.contains(&token),
        "daemon_log_tail must not expose the token"
    );

    // Fermeture : la ligne de close reprend l'identité connue.
    drop(w);
    drop(r);
    let close_log = wait_log_contains(&d.home, &format!("{ident} closed")).await;
    assert!(
        close_log.contains("conn tcp"),
        "close line should name the tcp conn:\n{close_log}"
    );
    assert!(
        !close_log.contains(&token),
        "daemon.log must never contain the token"
    );
}

/// Sans handshake TCP (socket unix), la 1re requête porte `client` :
/// le démon mémorise l'identité pour le close (`conn unix#n client …`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_client_identity_logged() {
    let d = TestDaemon::spawn("unixid").await;
    let line = json!({
        "id": 1,
        "req": "daemon_status",
        "client": {
            "kind": "acctl",
            "version": "1.2.3",
            "platform": "linux"
        }
    })
    .to_string();
    let v = d.unix_call(&line).await;
    assert_eq!(v["ok"], true, "daemon_status: {v}");

    let ident = "client=acctl v1.2.3 os=linux";
    let log = wait_log_contains(&d.home, ident).await;
    assert!(
        log.contains("conn unix"),
        "unix conn should carry the client identity:\n{log}"
    );
    let close_log = wait_log_contains(&d.home, &format!("{ident} closed")).await;
    assert!(
        close_log.contains("conn unix"),
        "close line should name the unix conn:\n{close_log}"
    );
}

/// Garde loopback vs conteneur (incident v0.11.0-rc.2 : le devcontainer
/// crash-loopait sur bind_tcp 0.0.0.0) — bind_tcp hors loopback :
/// fatal hors conteneur, warn + bind accepté en conteneur
/// (`AGENTCONTROL_CONTAINER` force le verdict : les tests peuvent
/// eux-mêmes tourner dans un conteneur).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_guard_container() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let config = format!("bind_tcp = \"0.0.0.0:{port}\"\n");
    let connect = format!("127.0.0.1:{port}");

    // ── Hors conteneur (verdict forcé même si le test tourne dans un
    // conteneur) : check_loopback fatal → le process sort sans binder.
    let mut d = TestDaemon::launch(
        "noloop",
        &config,
        &connect,
        &[("AGENTCONTROL_CONTAINER", "0")],
    );
    let status = tokio::time::timeout(Duration::from_secs(20), d.child.wait())
        .await
        .expect("daemon should exit on non-loopback bind outside a container")
        .unwrap();
    assert!(!status.success(), "expected fatal exit, got {status}");
    // La cause est bien le garde loopback, pas une autre erreur de boot.
    let logs = std::fs::read_dir(d.home.join("logs")).unwrap();
    let found = logs
        .filter_map(|e| e.ok())
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .any(|c| c.contains("is not loopback"));
    assert!(found, "daemon.log should mention the loopback guard");

    // ── En conteneur : le même bind est accepté (warn), le port
    // répond et l'auth TCP reste exigée.
    let d = TestDaemon::launch(
        "cloop",
        &config,
        &connect,
        &[("AGENTCONTROL_CONTAINER", "1")],
    );
    d.wait_ready().await;
    let token = d.token();
    let (mut r, mut w) = d.tcp().await;
    let auth = json!({"id": 1, "req": "auth", "token": token.as_str()}).to_string();
    let v = TestDaemon::tcp_roundtrip(&mut r, &mut w, &auth)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "auth over container-accepted bind: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_token_survives_restart() {
    let (home, addr) = TestDaemon::prepare("restart");
    let d1 = TestDaemon::spawn_at(home.clone(), addr.clone()).await;
    let token = d1.token();
    d1.stop().await;

    // Restart sur le même AGENTCONTROL_HOME : daemon.token est relu,
    // pas régénéré — sinon tous les clients TCP existants casseraient.
    let d2 = TestDaemon::spawn_at(home, addr).await;
    assert_eq!(d2.token(), token, "daemon.token must survive restart");
    let (mut r, mut w) = d2.tcp().await;
    let auth = json!({"id": 1, "req": "auth", "token": token.as_str()}).to_string();
    let v = TestDaemon::tcp_roundtrip(&mut r, &mut w, &auth)
        .await
        .unwrap();
    assert_eq!(v["ok"], true, "pre-restart token still valid: {v}");
}
