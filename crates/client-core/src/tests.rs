use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{broadcast, oneshot, watch, Mutex};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ac-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn connect_fail_stage1() {
    let ssh = Transport::Ssh {
        host: "h".into(),
        remote_port: 7331,
        args: vec![],
    };
    let native = Transport::SshNative {
        host: "h".into(),
        port: 22,
        user: "u".into(),
        remote_port: 7331,
        password: None,
        key_path: None,
        expected_hk: None,
        accept_unknown_hostkey: false,
        compress: false,
    };
    let unix = Transport::Unix("/tmp/s.sock".into());
    let tcp = Transport::Tcp {
        addr: "127.0.0.1:1".into(),
        token: None,
    };

    // ssh CLI : TOUT échec étage 1 = transport (auth, DNS, timeout…).
    for m in [
        "ssh exited (255) : Permission denied (publickey,password)",
        "ssh exited (255) : Could not resolve hostname h",
        "tunnel ssh h timeout",
        "spawn ssh — is openssh installed?",
    ] {
        assert!(
            classify_connect_stage1(&ssh, m).starts_with("connect-failed:transport:"),
            "{m}"
        );
    }
    // russh : auth et timeout = transport ; direct-tcpip refusé = absent.
    assert!(classify_connect_stage1(&native, "password refused")
        .starts_with("connect-failed:transport:"));
    assert!(classify_connect_stage1(&native, "ssh connect timeout")
        .starts_with("connect-failed:transport:"));
    assert!(classify_connect_stage1(
        &native,
        "direct-tcpip — is the daemon listening on the remote port?"
    )
    .starts_with("connect-failed:daemon-absent:"));
    assert!(classify_connect_stage1(&native, "direct-tcpip timeout")
        .starts_with("connect-failed:daemon-unresponsive:"));
    // unix/tcp : rien n'écoute = absent.
    assert!(classify_connect_stage1(
        &unix,
        "unix /tmp/s.sock: No such file or directory (os error 2)"
    )
    .starts_with("connect-failed:daemon-absent:"));
    assert!(
        classify_connect_stage1(&tcp, "tcp 127.0.0.1:1: Connection refused (os error 111)")
            .starts_with("connect-failed:daemon-absent:")
    );
    // auth-required : le démon a répondu — échec d'authentification,
    // distinct de « démon absent » et de l'échec transport (B1).
    assert!(classify_connect_stage1(&tcp, "auth-required").starts_with("connect-failed:auth:"));
    // hostkey-mismatch / hostkey-unknown : contrat TOFU — tels quels.
    assert_eq!(
        classify_connect_stage1(&native, "hostkey-mismatch:SHA256:abc"),
        "hostkey-mismatch:SHA256:abc"
    );
    assert_eq!(
        classify_connect_stage1(&native, "hostkey-unknown:SHA256:def"),
        "hostkey-unknown:SHA256:def"
    );
}

#[test]
fn connect_fail_stage2() {
    let ssh = Transport::Ssh {
        host: "h".into(),
        remote_port: 7331,
        args: vec![],
    };
    let native = Transport::SshNative {
        host: "h".into(),
        port: 22,
        user: "u".into(),
        remote_port: 7331,
        password: None,
        key_path: None,
        expected_hk: None,
        accept_unknown_hostkey: false,
        compress: false,
    };
    let unix = Transport::Unix("/tmp/s.sock".into());

    // ssh -L, port démon refusé : stderr « connect failed:
    // Connection refused » → absent (cas install).
    let tail = "channel 2: open failed: connect failed: Connection refused";
    assert!(classify_connect_stage2(
        &ssh,
        "connection closed",
        "forwarded channel closed — ssh process still alive",
        tail
    )
    .starts_with("connect-failed:daemon-absent:"));
    // Politique de forward : « open failed » sans refused → transport.
    assert!(classify_connect_stage2(
        &ssh,
        "connection closed",
        "forwarded channel closed — ssh process still alive",
        "channel 2: open failed: administratively prohibited: open failed"
    )
    .starts_with("connect-failed:transport:"));
    // EOF sans signature → transport.
    assert!(
        classify_connect_stage2(&ssh, "connection closed", "remote eof", "")
            .starts_with("connect-failed:transport:")
    );
    // Timeout 60 s = port qui écoute sans répondre → unresponsive.
    assert!(classify_connect_stage2(&ssh, "daemon timeout", "", "")
        .starts_with("connect-failed:daemon-unresponsive:"));
    // russh : canal direct-tcpip refermé session vivante → absent.
    assert!(classify_connect_stage2(
        &native,
        "connection closed",
        "direct-tcpip channel closed — ssh session still alive",
        ""
    )
    .starts_with("connect-failed:daemon-absent:"));
    // unix : socket accepté puis EOF → absent.
    assert!(
        classify_connect_stage2(&unix, "connection closed", "remote eof", "")
            .starts_with("connect-failed:daemon-absent:")
    );
    // Le détail est borné ~400 c.
    let big = "x".repeat(2000);
    let out = classify_connect_stage1(&ssh, &big);
    assert!(out.starts_with("connect-failed:transport:"));
    assert!(out.len() < 460, "{}", out.len());
}

#[test]
fn req_classifiers() {
    // Lectures mutualisables ; mutations jamais dédupliquées.
    assert!(req_dedupable("list_sessions"));
    assert!(req_dedupable("daemon_status"));
    assert!(!req_dedupable("send"));
    assert!(!req_dedupable("new_session"));
    assert!(!req_dedupable("delete_session"));
    assert!(!req_dedupable("term_open"));
    // Grosses réponses = heavy ; sondes et petits RPC = light.
    assert!(req_heavy("list_sessions"));
    assert!(req_heavy("get_blob"));
    assert!(!req_heavy("daemon_status"));
    assert!(!req_heavy("session_info"));
    assert!(!req_heavy("send"));
}

#[test]
fn level_parse_and_order() {
    assert_eq!(Level::parse("WARN"), Some(Level::Warn));
    assert_eq!(Level::parse(" warning "), Some(Level::Warn));
    assert_eq!(Level::parse("err"), Some(Level::Error));
    assert_eq!(Level::parse("nope"), None);
    assert!(Level::Debug < Level::Info && Level::Info < Level::Warn && Level::Warn < Level::Error);
}

#[test]
fn rotation_shifts_and_bounds() {
    let d = tmpdir("rot");
    let log = d.join("client.log");
    for i in 0..5 {
        std::fs::write(&log, format!("gen {i}\n")).unwrap();
        rotate_logs(&d, "client", 3);
    }
    // .1/.2/.3 existent, .4 a été supprimé → contenu borné
    assert_eq!(
        std::fs::read_to_string(d.join("client.log.1")).unwrap(),
        "gen 4\n"
    );
    assert_eq!(
        std::fs::read_to_string(d.join("client.log.3")).unwrap(),
        "gen 2\n"
    );
    assert!(!d.join("client.log.4").exists());
}

#[test]
fn writer_rotates_at_max() {
    let d = tmpdir("wmax");
    let mut w = LogWriter::open_as(d.clone(), "client");
    let line = "x".repeat(1024);
    // ~1.5 MiB → doit déclencher une rotation
    for _ in 0..1500 {
        w.write_line(&line);
    }
    assert!(d.join("client.log.1").exists());
    assert!(std::fs::metadata(d.join("client.log")).unwrap().len() < LOG_MAX_BYTES + 2048);
    // l'écriture continue après rotation
    w.write_line("apres rotation");
    let tail = std::fs::read_to_string(d.join("client.log")).unwrap();
    assert!(tail.contains("apres rotation"));
}

// --- logs par scope : bases isolées, fusion « all », rétention ----------

#[test]
fn scoped_bases_tail_and_merge() {
    let d = tmpdir("scope");
    let l1 = "[2026-01-01T00:00:01.000Z] [INFO] [pid 1] un";
    let l2 = "[2026-01-01T00:00:02.000Z] [WARN] [pid 2] deux";
    let l3 = "[2026-01-01T00:00:03.000Z] [INFO] [pid 1] trois";
    std::fs::write(d.join("client-100-1000.log"), format!("{l1}\n{l3}\n")).unwrap();
    std::fs::write(d.join("client-200-2000.log"), format!("{l2}\n")).unwrap();
    std::fs::write(
        d.join("client.log"),
        "[2026-01-01T00:00:00.500Z] [INFO] [pid 9] legacy\n",
    )
    .unwrap();
    // Segment de rotation : pas une base à part.
    std::fs::write(d.join("client-100-1000.log.1"), "old\n").unwrap();

    assert_eq!(
        log_bases(&d),
        ["client", "client-100-1000", "client-200-2000"]
    );
    // tail_backfill : le segment .1 complète le courant (comme avant).
    assert_eq!(
        tail_base(&d, "client-100-1000", 10),
        vec!["old".to_string(), l1.to_string(), l3.to_string()]
    );
    assert_eq!(tail_base(&d, "client-200-2000", 10), vec![l2.to_string()]);

    // « all » : lignes fusionnées par timestamp, offset = map par base.
    let r = read_all(&d, None, 1 << 20);
    let lines: Vec<&str> = r["data"].as_str().unwrap().lines().collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains("legacy"));
    assert!(lines[1].contains("un"));
    assert!(lines[2].contains("deux"));
    assert!(lines[3].contains("trois"));
    let offs = r["offset"].as_object().unwrap();
    for b in ["client", "client-100-1000", "client-200-2000"] {
        assert!(offs.contains_key(b), "offset manquant pour {b}");
    }

    // Incrémental : une ligne ajoutée à une base → seul ce flux émet.
    let l4 = "[2026-01-01T00:00:04.000Z] [INFO] [pid 2] quatre";
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(d.join("client-200-2000.log"))
        .unwrap();
    writeln!(f, "{l4}").unwrap();
    drop(f);
    let r2 = read_all(&d, Some(&r["offset"]), 1 << 20);
    assert_eq!(r2["data"].as_str().unwrap().trim(), l4);
    // Les offsets des autres bases n'ont pas bougé.
    assert_eq!(
        r2["offset"]["client-100-1000"],
        r["offset"]["client-100-1000"]
    );
}

#[test]
fn scope_validation_falls_back_to_self() {
    // Injection de chemin / noms étrangers → jamais de fuite : self.
    for bad in [
        "../etc",
        "client-../../x",
        "client log",
        "daemon",
        "client-x", // pas une base d'instance stricte… reste lisible
    ] {
        let _ = log_scope(Some(bad)); // ne doit pas paniquer
    }
    assert!(matches!(log_scope(Some("../x")), LogScope::This));
    assert!(matches!(log_scope(Some("all")), LogScope::All));
    assert!(matches!(
        log_scope(Some("client-1-2")),
        LogScope::Base(b) if b == "client-1-2"
    ));
    assert!(matches!(log_scope(None), LogScope::This));
}

#[test]
fn prune_keeps_live_and_recent_bases() {
    let d = tmpdir("prune");
    let w = |name: &str, content: &str| {
        std::fs::write(d.join(name), content).unwrap();
    };
    w("client-1-100.log", "a\n");
    w("client-1-100.log.1", "a0\n"); // segment : supprimé avec la base
    w("client-2-200.log", "b\n"); // vivante
    w("client-3-300.log", "c\n"); // morte, plus récente des deux mortes
    w("client-4-400.log", "d\n"); // morte, la plus récente → gardée (keep=1)
    w("client-x.log", "x\n"); // pas une base d'instance → intacte
    w("client.log", "shared\n"); // partagé → intact

    prune_instance_logs_in(&d, &["client-2-200".to_string()], 1);

    assert!(!d.join("client-1-100.log").exists());
    assert!(!d.join("client-1-100.log.1").exists());
    assert!(!d.join("client-3-300.log").exists());
    assert!(d.join("client-4-400.log").exists());
    assert!(d.join("client-2-200.log").exists());
    assert!(d.join("client-x.log").exists());
    assert!(d.join("client.log").exists());
}

// --- dispatch_rx_line : parse paresseux + orphelins (item #367) -----------

/// Client minimal hors-ligne — dispatch_rx_line n'a besoin que de
/// pending/pushes/compteurs (pas de transport).
fn stub_client() -> Arc<Client> {
    let (dead_tx, dead) = watch::channel(false);
    Arc::new(Client {
        pending: Mutex::new(Inflight::default()),
        outq: std::sync::Mutex::new(OutQueue::default()),
        outq_notify: tokio::sync::Notify::new(),
        open_light: AtomicU64::new(0),
        open_heavy: AtomicU64::new(0),
        last_heavy_tx_ms: AtomicU64::new(0),
        next_id: AtomicU64::new(1),
        next_waiter: AtomicU64::new(1),
        pushes: broadcast::channel(512).0,
        dead,
        dead_tx,
        last_rx_ms: AtomicU64::new(now_ms()),
        desc: "test".into(),
        client_identity: None,
        closed: AtomicBool::new(false),
        reader_abort: std::sync::OnceLock::new(),
        dead_info: std::sync::Mutex::new(None),
        guard: None,
        created_ms: AtomicU64::new(now_ms()),
        rx_lines: AtomicU64::new(0),
        tx_lines: AtomicU64::new(0),
        rx_bytes: AtomicU64::new(0),
        tx_bytes: AtomicU64::new(0),
        rx_partial: AtomicU64::new(0),
        last_tx_ms: AtomicU64::new(now_ms()),
        abandoned_calls: AtomicU64::new(0),
        late_responses: AtomicU64::new(0),
        parsed_responses: AtomicU64::new(0),
        resp_lines: AtomicU64::new(0),
        replay_pending_events: AtomicU64::new(0),
        me: std::sync::OnceLock::new(),
    })
}

fn entry(waiters: Vec<(u64, WaiterTx)>, dedup_key: Option<&str>) -> InflightEntry {
    InflightEntry {
        method: "test".into(),
        dedup_key: dedup_key.map(String::from),
        class: ReqClass::Heavy,
        written: true,
        waiters,
    }
}

/// Réponse géante (> GIANT_RX_LINE_BYTES) sans aucune entrée pending :
/// la sonde lit id/ok mais `result` n'est JAMAIS matérialisé —
/// parsed_responses reste à 0, late compte le gaspillage évité.
#[tokio::test]
async fn dispatch_giant_response_unknown_id_skips_parse() {
    let c = stub_client();
    let big = "x".repeat(300 * 1024);
    let line = format!(r#"{{"id":77,"ok":true,"result":{{"blob":"{big}"}}}}"#);
    assert!(line.len() > GIANT_RX_LINE_BYTES);
    dispatch_rx_line(&c, line.as_bytes()).await;
    assert_eq!(c.late_responses.load(Ordering::Relaxed), 1);
    assert_eq!(c.parsed_responses.load(Ordering::Relaxed), 0);
}

/// Même ligne géante avec un waiter en vol : une SEULE matérialisation
/// du result, livrée en Arc au waiter.
#[tokio::test]
async fn dispatch_giant_response_with_waiter_parses_once() {
    let c = stub_client();
    let (tx, rx) = oneshot::channel();
    {
        let mut m = c.pending.lock().await;
        m.by_id.insert(9, entry(vec![(1, tx)], None));
    }
    c.open_heavy.store(1, Ordering::Relaxed);
    let big = "y".repeat(300 * 1024);
    let line = format!(r#"{{"id":9,"ok":true,"result":{{"blob":"{big}"}}}}"#);
    dispatch_rx_line(&c, line.as_bytes()).await;
    assert_eq!(c.parsed_responses.load(Ordering::Relaxed), 1);
    assert_eq!(c.late_responses.load(Ordering::Relaxed), 0);
    // Réponse consommée : compteur open soldé.
    assert_eq!(c.open_heavy.load(Ordering::Relaxed), 0);
    let v = rx.await.unwrap().unwrap();
    assert_eq!(v["blob"].as_str().unwrap().len(), big.len());
}

/// Entrée orpheline (waiters vides, grace ORPHAN_GRACE) : la réponse
/// arrive mais personne n'attend — pas de parse `result` non plus.
#[tokio::test]
async fn dispatch_orphan_response_skips_parse() {
    let c = stub_client();
    {
        let mut m = c.pending.lock().await;
        m.by_id.insert(10, entry(vec![], Some("k")));
        m.by_key.insert("k".into(), 10);
    }
    c.open_heavy.store(1, Ordering::Relaxed);
    let big = "z".repeat(300 * 1024);
    let line = format!(r#"{{"id":10,"ok":true,"result":{{"blob":"{big}"}}}}"#);
    dispatch_rx_line(&c, line.as_bytes()).await;
    assert_eq!(c.late_responses.load(Ordering::Relaxed), 1);
    assert_eq!(c.parsed_responses.load(Ordering::Relaxed), 0);
    // L'entrée est soldée à la réponse (parsing sauté, compteur ok).
    let m = c.pending.lock().await;
    assert!(!m.by_id.contains_key(&10));
    assert!(!m.by_key.contains_key("k"));
    drop(m);
    assert_eq!(c.open_heavy.load(Ordering::Relaxed), 0);
}

/// subscribe : la réponse arme `replay_pending_events` avec
/// `replay_events` annoncé et chaque push `event` dispatché le
/// décrémente — les pushes non-event ne comptent pas, le compteur
/// sature à 0 (events live / SessionCleared éteignent tôt, #548).
#[tokio::test]
async fn subscribe_replay_pending_counts_event_pushes() {
    let c = stub_client();
    let (tx, _rx) = oneshot::channel();
    {
        let mut m = c.pending.lock().await;
        let mut e = entry(vec![(1, tx)], None);
        e.method = "subscribe".into();
        m.by_id.insert(3, e);
    }
    c.open_heavy.store(1, Ordering::Relaxed);
    let resp = r#"{"id":3,"ok":true,"result":{"subscribed":"s","last_seq":9,"skipped":0,"replay_events":3,"replay_bytes":123}}"#;
    dispatch_rx_line(&c, resp.as_bytes()).await;
    assert_eq!(c.stats().await.replay_pending, 3);
    for line in [
        r#"{"push":"event","session":"s","event":{"seq":7}}"#,
        r#"{"push":"term_data","term":"t","data":"x"}"#,
        r#"{"push":"event","session":"s","event":{"seq":8}}"#,
    ] {
        dispatch_rx_line(&c, line.as_bytes()).await;
    }
    assert_eq!(c.stats().await.replay_pending, 1);
    dispatch_rx_line(
        &c,
        r#"{"push":"event","session":"s","event":{"seq":9}}"#.as_bytes(),
    )
    .await;
    assert_eq!(c.stats().await.replay_pending, 0);
    // Saturant : un event de plus ne fait pas sous-débiter.
    dispatch_rx_line(
        &c,
        r#"{"push":"event","session":"s","event":{"seq":10}}"#.as_bytes(),
    )
    .await;
    assert_eq!(c.stats().await.replay_pending, 0);
}

/// Waiter abandonné sur un appel dédupliquable : l'entrée survit
/// (orpheline) — un retry identique se ré-attache via by_key et
/// reçoit la réponse en vol au lieu de relancer une requête lourde.
#[tokio::test]
async fn settle_waiter_keeps_dedup_orphan_for_reattach() {
    let c = stub_client();
    let (tx1, _rx1) = oneshot::channel();
    {
        let mut m = c.pending.lock().await;
        m.by_id.insert(5, entry(vec![(1, tx1)], Some("k")));
        m.by_key.insert("k".into(), 5);
    }
    c.open_heavy.store(1, Ordering::Relaxed);
    {
        let mut m = c.pending.lock().await;
        settle_waiter(&mut m, &c, 5, 1);
    }
    assert_eq!(c.abandoned_calls.load(Ordering::Relaxed), 1);
    {
        let m = c.pending.lock().await;
        // Orpheline conservée : ni by_id ni by_key purgés, compteur
        // open Heavy intact (la requête est toujours sur le wire).
        assert!(m.by_id.contains_key(&5));
        assert_eq!(m.by_key.get("k"), Some(&5));
        assert!(m.by_id[&5].waiters.is_empty());
    }
    assert_eq!(c.open_heavy.load(Ordering::Relaxed), 1);
    // Retry : nouveau waiter sur la même entrée → la réponse en vol
    // est livrée (une seule matérialisation).
    let (tx2, rx2) = oneshot::channel();
    {
        let mut m = c.pending.lock().await;
        m.by_id.get_mut(&5).unwrap().waiters.push((2, tx2));
    }
    dispatch_rx_line(&c, br#"{"id":5,"ok":true,"result":{"prs":[]}}"#.as_slice()).await;
    let v = rx2.await.unwrap().unwrap();
    assert_eq!(v["prs"].as_array().unwrap().len(), 0);
    assert_eq!(c.parsed_responses.load(Ordering::Relaxed), 1);
}

/// Waiter abandonné sur un appel NON dédupliquable : retrait
/// immédiat (personne ne peut se ré-attacher — pas de dedup_key).
#[tokio::test]
async fn settle_waiter_drops_non_dedup_entry() {
    let c = stub_client();
    let (tx, _rx) = oneshot::channel();
    {
        let mut m = c.pending.lock().await;
        m.by_id.insert(6, entry(vec![(1, tx)], None));
    }
    c.open_heavy.store(1, Ordering::Relaxed);
    {
        let mut m = c.pending.lock().await;
        settle_waiter(&mut m, &c, 6, 1);
    }
    let m = c.pending.lock().await;
    assert!(!m.by_id.contains_key(&6));
    drop(m);
    assert_eq!(c.open_heavy.load(Ordering::Relaxed), 0);
}

// --- auth_handshake : EOF/timeout ≠ refus auth (item #379) -------------

/// Moitiés d'un flux bidirectionnel : `io` pour le handshake client,
/// `peer` joue le pair (démon ou rien).
fn handshake_pair() -> (BufReader<BoxedStream>, BoxedWriter, tokio::io::DuplexStream) {
    let (io, peer) = tokio::io::duplex(4096);
    let (rd, wr) = tokio::io::split(io);
    (
        BufReader::new(Box::new(rd) as BoxedStream),
        Box::new(wr) as BoxedWriter,
        peer,
    )
}

/// Le pair écrit une ligne de réponse puis reste ouvert le temps du test.
async fn feed_line(peer: &mut tokio::io::DuplexStream, line: &str) {
    peer.write_all(line.as_bytes()).await.unwrap();
    peer.flush().await.unwrap();
}

/// AsyncRead en EOF immédiat — le pair a accepté la connexion puis
/// refermé sans réponse (canal forwardé mort, démon absent).
struct EofRead;
impl AsyncRead for EofRead {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// EOF immédiat (démon absent derrière le forward) : le handshake doit
/// rendre `Silent`, JAMAIS `Refused` — sinon connect() classe l'échec
/// en `auth-required` et l'offre d'install n'apparaît pas (#379).
#[tokio::test]
async fn auth_handshake_eof_is_silent_not_refused() {
    let mut br = BufReader::new(Box::new(EofRead) as BoxedStream);
    let mut w = Box::new(tokio::io::sink()) as BoxedWriter;
    let out = auth_handshake(&mut br, &mut w, "").await.unwrap();
    assert!(matches!(out, AuthOutcome::Silent(Silence::Closed)));
}

/// AsyncRead qui échoue immédiatement (RST côté pair).
struct FailRead;
impl AsyncRead for FailRead {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "rst",
        )))
    }
}

/// Erreur de lecture (RST) : même classe `Silent(Closed)` — le canal a
/// été aboyé sans réponse auth, pas un refus.
#[tokio::test]
async fn auth_handshake_read_error_is_silent() {
    let mut br = BufReader::new(Box::new(FailRead) as BoxedStream);
    let mut w = Box::new(tokio::io::sink()) as BoxedWriter;
    let out = auth_handshake(&mut br, &mut w, "").await.unwrap();
    assert!(matches!(out, AuthOutcome::Silent(Silence::Closed)));
}

/// Vraie réponse `auth-required` : toujours `Refused` → retry token /
/// erreur auth, pas d'offre d'install.
#[tokio::test]
async fn auth_handshake_auth_required_is_refused() {
    let (mut br, mut w, mut peer) = handshake_pair();
    tokio::spawn(async move {
        feed_line(&mut peer, "{\"id\":0,\"error\":\"auth-required\"}\n").await;
    });
    let out = auth_handshake(&mut br, &mut w, "bad-token").await.unwrap();
    assert!(matches!(out, AuthOutcome::Refused));
}

/// Compat pré-B1 : « unknown variant `auth` » → `PreAuth`.
#[tokio::test]
async fn auth_handshake_unknown_variant_is_preauth() {
    let (mut br, mut w, mut peer) = handshake_pair();
    tokio::spawn(async move {
        feed_line(
            &mut peer,
            "{\"id\":0,\"error\":\"unknown variant `auth`, expected ...\"}\n",
        )
        .await;
    });
    let out = auth_handshake(&mut br, &mut w, "").await.unwrap();
    assert!(matches!(out, AuthOutcome::PreAuth));
}

/// Réponse ok → `Authed`.
#[tokio::test]
async fn auth_handshake_ok_is_authed() {
    let (mut br, mut w, mut peer) = handshake_pair();
    tokio::spawn(async move {
        feed_line(&mut peer, "{\"id\":0,\"ok\":true}\n").await;
    });
    let out = auth_handshake(&mut br, &mut w, "tok").await.unwrap();
    assert!(matches!(out, AuthOutcome::Authed));
}

/// La ligne `auth` porte `Request.client` (kind/version/platform) —
/// métadonnées non sensibles, le jeton reste dans `req.token`.
#[tokio::test]
async fn auth_handshake_sends_client_identity() {
    let (mut br, mut w, peer) = handshake_pair();
    let (pr, mut pw) = tokio::io::split(peer);
    let peer_task = tokio::spawn(async move {
        let mut line = String::new();
        BufReader::new(pr).read_line(&mut line).await.unwrap();
        pw.write_all(b"{\"id\":0,\"ok\":true}\n").await.unwrap();
        pw.flush().await.unwrap();
        line
    });
    let identity = ClientIdentity {
        kind: Some("desktop".into()),
        version: Some("1.2.3-rc.1".into()),
        platform: Some("linux".into()),
        proto: None,
    };
    let out = auth_handshake_with_identity(&mut br, &mut w, "tok", &identity)
        .await
        .unwrap();
    assert!(matches!(out, AuthOutcome::Authed));
    let line = peer_task.await.unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["req"], "auth");
    assert_eq!(v["token"], "tok");
    assert_eq!(v["client"]["kind"], "desktop");
    assert_eq!(v["client"]["version"], "1.2.3-rc.1");
    // Niveau protocole estampillé par le code fil — le niveau max de
    // ce client (cap de frame + catalogues élidés #421, composants
    // allégés #429, réponses bornées #465, agent_caps #505) ; le
    // démon dégrade selon le niveau déclaré.
    assert_eq!(
        v["client"]["proto"].as_u64(),
        Some(proto::CLIENT_PROTO_AGENT_CAPS as u64)
    );
    assert_eq!(v["client"]["platform"], "linux");
}

/// Classification stage1 des marqueurs de silence : ssh -L EOF =
/// « daemon-absent » (l'install est proposée), timeout = « unresponsive »,
/// et le stderr « administratively prohibited » reste un problème
/// transport — jamais la classe `auth`.
#[test]
fn connect_fail_preauth_silence() {
    let ssh = Transport::Ssh {
        host: "h".into(),
        remote_port: 7331,
        args: vec![],
    };
    let native = Transport::SshNative {
        host: "h".into(),
        port: 22,
        user: "u".into(),
        remote_port: 7331,
        password: None,
        key_path: None,
        expected_hk: None,
        accept_unknown_hostkey: false,
        compress: false,
    };
    let tcp = Transport::Tcp {
        addr: "127.0.0.1:7331".into(),
        token: None,
    };

    // EOF nu (stderr vide) → absent sur ssh, transport sur tcp.
    let eof =
        format!("{ERR_PREAUTH_CLOSED}: conn closed before auth response — daemon unreachable?");
    assert!(classify_connect_stage1(&ssh, &eof).starts_with("connect-failed:daemon-absent:"));
    assert!(classify_connect_stage1(&native, &eof).starts_with("connect-failed:daemon-absent:"));
    assert!(classify_connect_stage1(&tcp, &eof).starts_with("connect-failed:transport:"));
    // « Connection refused » explicite dans stderr → absent.
    let refused = format!(
        "{ERR_PREAUTH_CLOSED}: conn closed… : channel 2: open failed: connect failed: Connection refused"
    );
    assert!(classify_connect_stage1(&ssh, &refused).starts_with("connect-failed:daemon-absent:"));
    // Forward interdit / autre cause « open failed » → transport.
    let prohibited = format!(
        "{ERR_PREAUTH_CLOSED}: conn closed… : channel 2: open failed: administratively prohibited: open failed"
    );
    assert!(classify_connect_stage1(&ssh, &prohibited).starts_with("connect-failed:transport:"));
    // Timeout auth = port qui écoute sans répondre → unresponsive.
    let tmo = format!("{ERR_PREAUTH_TIMEOUT}: no auth response within 15 s");
    assert!(classify_connect_stage1(&ssh, &tmo).starts_with("connect-failed:daemon-unresponsive:"));
    assert!(classify_connect_stage1(&tcp, &tmo).starts_with("connect-failed:daemon-unresponsive:"));
    // Vrai refus auth : la classe `auth` prime toujours.
    assert!(classify_connect_stage1(&ssh, "auth-required").starts_with("connect-failed:auth:"));
}

/// Un push NDJSON est toujours matérialisé et broadcasté tel quel.
#[tokio::test]
async fn dispatch_push_broadcasts_value() {
    let c = stub_client();
    let mut rx = c.pushes.subscribe();
    dispatch_rx_line(
        &c,
        br#"{"push":"event","session":"s-1","event":{"seq":3,"ts":"t","type":"system","text":"hi"}}"#
            .as_slice(),
    )
    .await;
    let v = rx.try_recv().unwrap();
    assert_eq!(v["session"], "s-1");
    assert_eq!(v["event"]["seq"], 3);
}

/// subscribe : le `skipped` du démon (events du trou exclus par la
/// borne octets du replay) remonte dans la réponse — champ absent → 0.
/// Le receiver reçoit les pushes comme avant.
#[tokio::test]
async fn subscribe_reports_skipped() {
    for (result, expected) in [
        (
            serde_json::json!({"replay_events": 25, "replay_bytes": 4096, "skipped": 5}),
            5u64,
        ),
        (serde_json::json!({"replay_events": 0}), 0u64),
    ] {
        let c = stub_client();
        let response = serde_json::json!({"id": 1, "ok": true, "result": result}).to_string();
        let call = c.subscribe("s1", 60);
        let peer = async {
            c.outq_notify.notified().await;
            dispatch_rx_line(&c, response.as_bytes()).await;
            dispatch_rx_line(
                &c,
                br#"{"push":"event","session":"s1","event":{"seq":66}}"#.as_slice(),
            )
            .await;
        };
        let (result, ()) = tokio::join!(call, peer);
        let (mut rx, resp) = result.unwrap();
        assert_eq!(
            resp.get("skipped").and_then(Value::as_u64).unwrap_or(0),
            expected
        );
        assert_eq!(rx.try_recv().unwrap()["event"]["seq"], 66);
    }
}
