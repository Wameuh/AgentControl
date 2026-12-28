use super::{expand_cwd, expand_env, home_of, resolve_cwd};

#[test]
fn env_simple_vars() {
    std::env::set_var("AC_EXPAND_T1", "/v1");
    assert_eq!(expand_env("$AC_EXPAND_T1/x"), "/v1/x");
    assert_eq!(expand_env("${AC_EXPAND_T1}/x"), "/v1/x");
    assert_eq!(expand_env("pre$AC_EXPAND_T1"), "pre/v1");
}

#[test]
fn env_bornes() {
    // Inconnu, formes non-var et `${` non refermé : littéral, jamais
    // de shell. La valeur injectée n'est pas rescanée (pas de
    // récursion : T2 vaut "$AC_EXPAND_T1" affiché tel quel).
    std::env::set_var("AC_EXPAND_T2", "$AC_EXPAND_T1");
    assert_eq!(expand_env("$NOPE_X_123"), "$NOPE_X_123");
    assert_eq!(expand_env("$1"), "$1");
    assert_eq!(expand_env("$(id)"), "$(id)");
    assert_eq!(expand_env("${"), "${");
    assert_eq!(expand_env("$AC_EXPAND_T2"), "$AC_EXPAND_T1");
}

#[test]
fn tilde_home() {
    let home = std::env::var("HOME").unwrap();
    assert_eq!(expand_cwd("~").unwrap(), home);
    assert_eq!(expand_cwd("~/x").unwrap(), format!("{home}/x"));
    assert_eq!(expand_cwd("$HOME/x").unwrap(), format!("{home}/x"));
}

#[test]
#[cfg(unix)]
fn tilde_user() {
    // root existe partout ; un user improbable refuse proprement.
    // (pas de "/root" en dur : /var/root sur macOS)
    let root_home = home_of("root").unwrap().to_string_lossy().to_string();
    assert_eq!(expand_cwd("~root").unwrap(), root_home);
    assert_eq!(expand_cwd("~root/x").unwrap(), format!("{root_home}/x"));
    assert!(expand_cwd("~user_nope_zz9").is_err());
}

#[test]
fn resolve_valide_et_erreur_claire() {
    let home = std::env::var("HOME").unwrap();
    assert_eq!(resolve_cwd("~").unwrap(), home);
    let e = resolve_cwd("~/dir_nope_zz9").unwrap_err().to_string();
    assert!(e.contains("dir_nope_zz9"), "{e}");
    assert!(e.contains("expanded from"), "{e}");
    // Forme déjà absolue : pas de mention « depuis ».
    let e2 = resolve_cwd("/dir_nope_zz9").unwrap_err().to_string();
    assert!(!e2.contains("from"), "{e2}");
}

fn advisor_profile(models: &[&str]) -> super::AgentProfile {
    super::AgentProfile {
        name: "T".into(),
        commands: vec![],
        via: super::AgentVia::Builtin,
        env: Default::default(),
        compact: Default::default(),
        max_instances: 0,
        catalogue_cmd: None,
        model_override_cmd: None,
        extra_models: vec![],
        advisor_models: models.iter().map(|s| s.to_string()).collect(),
        provision_skills: true,
    }
}

fn advisor_meta(advisor: Option<&str>) -> proto::SessionMeta {
    proto::SessionMeta {
        id: "s-t".into(),
        agent: "t".into(),
        title: String::new(),
        cwd: String::new(),
        reported_cwd: None,
        created_at: String::new(),
        native_session_id: None,
        mode: None,
        model: None,
        model_source: None,
        model_override_sid: None,
        supports_load: None,
        available_modes: vec![],
        available_commands: vec![],
        available_models: vec![],
        advisor: advisor.map(str::to_string),
        advisor_models: vec![],
        config_options: vec![],
        pending_config: Default::default(),
        desired_config: Default::default(),
        state: "idle".into(),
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
    }
}

#[test]
fn advisor_meta_json() {
    use super::advisor_acp_meta;
    // Profil sans advisor_models → jamais d'injection.
    assert!(advisor_acp_meta(&advisor_profile(&[]), &advisor_meta(Some("opus"))).is_none());
    // advisor non posé → rien (défaut du profil/agent).
    assert!(advisor_acp_meta(&advisor_profile(&["opus"]), &advisor_meta(None)).is_none());
    // Valeur → advisorModel via extraArgs.settings.
    let v = advisor_acp_meta(&advisor_profile(&["opus"]), &advisor_meta(Some("fable"))).unwrap();
    assert_eq!(
        v["claudeCode"]["options"]["extraArgs"]["settings"],
        serde_json::json!("{\"advisorModel\":\"fable\"}")
    );
    // "off" → désactivation explicite par env.
    let v = advisor_acp_meta(&advisor_profile(&["opus"]), &advisor_meta(Some("off"))).unwrap();
    assert_eq!(
        v["claudeCode"]["options"]["env"]["CLAUDE_CODE_DISABLE_ADVISOR_TOOL"],
        "1"
    );
}

// --- Connexion NDJSON : ligne invalide, borne, cross-protocol ----

use super::{is_http_request_line, next_bounded_line, Daemon, MAX_LINE_BYTES};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt, AsyncWriteExt, BufReader};

/// Daemon minimal en tempdir — aucun listener ouvert, aucune
/// session : juste de quoi servir une connexion NDJSON sur duplex.
async fn daemon_test(tag: &str) -> Arc<Daemon> {
    let root = std::env::temp_dir().join(format!("ac-serveconn-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (d, _resumable) = Daemon::open(
        root,
        HashMap::new(),
        super::RetentionCfg::default(),
        super::A2aCfg::default(),
        Vec::new(),
        "127.0.0.1:0".into(),
        super::OrchCfg::default(),
        super::ReviewQueueCfg::default(),
        super::CompactCfg::default(),
        super::WatchdogCfg::default(),
        super::SessionLoadCfg::default(),
        false,
        HashMap::new(),
        std::sync::Arc::from("test-token"),
    )
    .await
    .unwrap();
    d
}

/// daemon_test avec une cfg `[session_load]` explicite — les tests des
/// bornes (sentinelle `max_secs = 0` → illimité) en ont besoin.
async fn daemon_test_load(tag: &str, session_load: super::SessionLoadCfg) -> Arc<Daemon> {
    let root = std::env::temp_dir().join(format!("ac-serveconn-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (d, _resumable) = Daemon::open(
        root,
        HashMap::new(),
        super::RetentionCfg::default(),
        super::A2aCfg::default(),
        Vec::new(),
        "127.0.0.1:0".into(),
        super::OrchCfg::default(),
        super::ReviewQueueCfg::default(),
        super::CompactCfg::default(),
        super::WatchdogCfg::default(),
        session_load,
        false,
        HashMap::new(),
        std::sync::Arc::from("test-token"),
    )
    .await
    .unwrap();
    d
}

/// Première ligne HTTP (« METHOD cible HTTP/v ») — signature
/// byte-level du garde cross-protocol.
#[test]
fn http_request_line_detection() {
    assert!(is_http_request_line(b"GET / HTTP/1.1"));
    assert!(is_http_request_line(b"POST /api/x HTTP/2"));
    assert!(is_http_request_line(b"OPTIONS * HTTP/1.1"));
    assert!(is_http_request_line(b"CONNECT h:443 HTTP/1.1"));
    assert!(!is_http_request_line(b"{\"id\":1,\"req\":\"x\"}"));
    // Pas de cible séparée par un espace.
    assert!(!is_http_request_line(b"GET /HTTP/1.1"));
    assert!(!is_http_request_line(b"GET / HTTP/"));
    // Méthode hors liste / casse → pas une request line reconnue :
    // retombe sur le chemin « ligne non-JSON » (erreur puis close).
    assert!(!is_http_request_line(b"PRI * HTTP/2.0"));
    assert!(!is_http_request_line(b"get / http/1.1"));
    assert!(!is_http_request_line(b""));
}

/// La borne de ligne : au-delà de MAX_LINE_BYTES la lecture échoue
/// sans lire le reste ; exactement à la borne elle passe. '\n' et
/// '\r' finaux retirés, queue de flux sans '\n' rendue telle quelle.
#[tokio::test]
async fn bounded_line_cap() {
    // Ligne énorme sans '\n' → erreur (le fragment reste dans buf :
    // un appel Err = connexion morte, buf n'est pas réutilisé).
    let big = vec![b'x'; MAX_LINE_BYTES + 8];
    let mut buf = Vec::new();
    assert!(next_bounded_line(&mut BufReader::new(&big[..]), &mut buf)
        .await
        .is_err());
    // Pareil avec le '\n' tout à la fin : la borne frappe avant.
    let mut big2 = vec![b'x'; MAX_LINE_BYTES + 8];
    big2.push(b'\n');
    assert!(
        next_bounded_line(&mut BufReader::new(&big2[..]), &mut Vec::new())
            .await
            .is_err()
    );
    // Exactement à la borne + '\n' → ligne complète.
    let mut ok = vec![b'y'; MAX_LINE_BYTES];
    ok.push(b'\n');
    let l = next_bounded_line(&mut BufReader::new(&ok[..]), &mut Vec::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(l.len(), MAX_LINE_BYTES);
    // « a\r\nb » : '\r' retiré, queue sans '\n' rendue puis EOF.
    let mut r = BufReader::new(&b"a\r\nb"[..]);
    let mut buf = Vec::new();
    assert_eq!(
        next_bounded_line(&mut r, &mut buf).await.unwrap().unwrap(),
        b"a"
    );
    assert_eq!(
        next_bounded_line(&mut r, &mut buf).await.unwrap().unwrap(),
        b"b"
    );
    assert!(next_bounded_line(&mut r, &mut buf).await.unwrap().is_none());
}

/// Une requête HTTP sur le socket NDJSON : la connexion se ferme
/// SANS répondre — le corps ne doit jamais être exécuté comme RPC.
#[tokio::test]
async fn serve_conn_ferme_sur_http() {
    let d = daemon_test("http").await;
    let (client, server) = tokio::io::duplex(64 * 1024);
    let serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "tcp 127.0.0.1:9", None, super::conn_meta())
                .await
        })
    };
    let (mut rd, mut wr) = tokio::io::split(client);
    wr.write_all(b"POST / HTTP/1.1\r\nHost: x\r\n\r\n{\"id\":1,\"req\":\"daemon_status\"}\n")
        .await
        .unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task");
    assert!(r.is_ok(), "{r:?}");
    // Aucune réponse émise — surtout pas d'« ok:true » pour le corps
    // JSON qui suivait les en-têtes HTTP.
    let out = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut v = Vec::new();
        rd.read_to_end(&mut v).await.map(|_| v)
    })
    .await
    .expect("eof")
    .unwrap();
    assert!(
        out.is_empty(),
        "réponse inattendue: {}",
        String::from_utf8_lossy(&out)
    );
}

/// Un JSON valide de `req` inconnue : erreur parse portant l'id, et
/// la connexion reste ouverte (compat client plus récent).
#[tokio::test]
async fn serve_conn_req_inconnue_reste_ouverte() {
    let d = daemon_test("unknown").await;
    let (client, server) = tokio::io::duplex(64 * 1024);
    let serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#1", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    wr.write_all(b"{\"id\":42,\"req\":\"no_such_req\"}\n")
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), rd.read_line(&mut line))
        .await
        .expect("timeout")
        .unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["id"], 42);
    assert_eq!(v["ok"], false);
    assert!(
        v["error"].as_str().unwrap_or_default().contains("parse"),
        "{v}"
    );
    // Toujours ouverte : une vraie requête obtient sa réponse.
    wr.write_all(b"{\"id\":7,\"req\":\"list_sessions\"}\n")
        .await
        .unwrap();
    line.clear();
    tokio::time::timeout(std::time::Duration::from_secs(5), rd.read_line(&mut line))
        .await
        .expect("timeout")
        .unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["id"], 7);
    assert_eq!(v["ok"], true);
    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

type TestRd = BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type TestWr = tokio::io::WriteHalf<tokio::io::DuplexStream>;

/// Une requête NDJSON → sa ligne de réponse (len brute + Value).
async fn rpc_call(
    rd: &mut TestRd,
    wr: &mut TestWr,
    serve: &mut tokio::task::JoinHandle<anyhow::Result<()>>,
    id: u64,
    body: &str,
) -> (usize, Value) {
    wr.write_all(format!("{{\"id\":{id},{body}}}\n").as_bytes())
        .await
        .unwrap();
    wr.flush().await.unwrap();
    // Les pushes partagent le même flux : on saute toute ligne qui
    // n'est pas la réponse de CET id.
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(std::time::Duration::from_secs(15), rd.read_line(&mut line))
            .await
            .expect("timeout")
            .unwrap();
        if n == 0 {
            let res = (&mut *serve).await;
            panic!("id={id}: EOF — serve result: {res:?}");
        }
        let len = line.len();
        let v: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("id={id} ligne {len} o non-JSON ({e}): {:.200}", line));
        if v.get("id").and_then(Value::as_u64) == Some(id) {
            return (len, v);
        }
        eprintln!("id={id}: ligne ignorée ({} o): {:.160}", len, line);
    }
}

/// `pr_list_page` : pagination bornée en octets + `if_version` →
/// `unchanged` (item #367 — le pr_list intégral dépassait 1,9 Mo).
#[tokio::test]
#[allow(unused_assignments)] // le compteur `next_id` déborde après le dernier appel!
async fn pr_list_page_pagination_and_version() {
    let d = daemon_test("prpage").await;
    // 25 entrées à notes volumineuses (~20 Kio) : la borne 128 Kio
    // page ~6 entrées même avec limit=50 — chaque ligne NDJSON reste
    // très en dessous du seuil « giant line ».
    for i in 0..25u64 {
        d.prs
            .track(crate::prs::TrackIn {
                session: Some("s-x".into()),
                repo: format!("o/r{i}"),
                pr: i + 1,
                forge: String::new(),
                host: String::new(),
                change_id: None,
                url: None,
                branch: None,
                title: None,
                status: None,
                note: Some("n".repeat(20 * 1024)),
                sync_fails: None,
                review: None,
                ci: None,
            })
            .unwrap();
    }
    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#prpage", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }
    // Page 1 : ~6 entrées (borne octets), total=25, version posée.
    // `client.proto` = niveau cap (#421) : sans lui la connexion serait
    // « pré-cap » et pr_list tolérerait la frame de 520 Kio — le test
    // du cap strict (#415) exige un pair à jour.
    let (len1, p1) =
        call!(r#""req":"pr_list_page","limit":50,"offset":0,"client":{"kind":"t","proto":1}"#);
    assert_eq!(p1["id"], 1);
    assert_eq!(p1["ok"], true, "{p1}");
    let prs1 = p1["result"]["prs"].as_array().unwrap();
    assert!(!prs1.is_empty() && prs1.len() < 25, "{}", prs1.len());
    assert_eq!(p1["result"]["total"], 25);
    assert!(p1["result"]["version"].as_str().is_some());
    // La ligne reste bornée (~48 Kio + enveloppe, #415) — très sous giant.
    assert!(len1 < 160 * 1024, "page1 = {len1} o");
    let version = p1["result"]["version"].as_str().unwrap().to_string();
    let off = p1["result"]["next_offset"].as_u64().unwrap();
    assert_eq!(off as usize, prs1.len());
    // if_version identique → unchanged, aucune entrée sérialisée.
    let (_, p2) = call!(&format!(
        r#""req":"pr_list_page","limit":50,"offset":0,"if_version":"{version}""#
    ));
    assert_eq!(p2["result"]["unchanged"], true, "{p2}");
    assert!(p2["result"].get("prs").is_none(), "{p2}");
    // Pages suivantes : on collecte tout le registre sans doublon.
    let mut seen: Vec<u64> = prs1.iter().map(|e| e["pr"].as_u64().unwrap()).collect();
    let mut offset = off;
    // ~2 entrées/page à la borne 48 Kio (#415) — 26 entrées ≈ 13 pages.
    for _ in 0..40 {
        let (_, pg) = call!(&format!(
            r#""req":"pr_list_page","limit":50,"offset":{offset}"#
        ));
        let arr = pg["result"]["prs"].as_array().unwrap();
        for e in arr {
            seen.push(e["pr"].as_u64().unwrap());
        }
        match pg["result"]["next_offset"].as_u64() {
            Some(n) if n > offset => offset = n,
            _ => break,
        }
    }
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen, (1..=25).collect::<Vec<u64>>(), "{seen:?}");
    // Mutation du registre → version change → if_version ne matche plus.
    d.prs
        .track(crate::prs::TrackIn {
            session: Some("s-x".into()),
            repo: "o/new".into(),
            pr: 99,
            forge: String::new(),
            host: String::new(),
            change_id: None,
            url: None,
            branch: None,
            title: None,
            status: None,
            note: None,
            sync_fails: None,
            review: None,
            ci: None,
        })
        .unwrap();
    let (_, p3) = call!(&format!(
        r#""req":"pr_list_page","limit":50,"offset":0,"if_version":"{version}""#
    ));
    assert_ne!(
        p3["result"].get("unchanged"),
        Some(&Value::Bool(true)),
        "{p3}"
    );
    assert_eq!(p3["result"]["total"], 26);
    // Filtre session + repli legacy pr_list : ~26 entrées × 20 Kio de
    // notes ≈ 520 Kio > proto::MAX_FRAME_BYTES — le cap structurel
    // (#415) remplace la réponse par une erreur explicite bornée
    // plutôt que d'émettre une frame géante indivisible.
    let (_, p4) = call!(r#""req":"pr_list_page","limit":50,"offset":0,"session":"nope""#);
    assert_eq!(p4["result"]["total"], 0);
    let (len5, p5) = call!(r#""req":"pr_list""#);
    assert_eq!(p5["ok"], false, "{p5}");
    // Garde proto-aware (#429) : erreur explicite pointant la variante
    // paginée — jamais une frame > cap.
    assert!(
        p5["error"]
            .as_str()
            .unwrap_or_default()
            .contains("pr_list too large"),
        "{p5}"
    );
    assert!(
        len5 <= proto::MAX_FRAME_BYTES + 64,
        "frame de remplacement = {len5} o"
    );
    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// Une ligne non-JSON (autre qu'HTTP) : l'erreur parse part d'abord,
/// puis la connexion se ferme.
#[tokio::test]
async fn serve_conn_ligne_non_json_ferme() {
    let d = daemon_test("garbage").await;
    let (client, server) = tokio::io::duplex(64 * 1024);
    let serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "tcp 127.0.0.1:10", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    wr.write_all(b"pas du json\n").await.unwrap();
    let mut line = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), rd.read_line(&mut line))
        .await
        .expect("timeout")
        .unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["id"], 0);
    assert_eq!(v["ok"], false);
    assert!(
        v["error"].as_str().unwrap_or_default().contains("parse"),
        "{v}"
    );
    // Puis fermeture : EOF côté client, serve_conn retourné propre.
    line.clear();
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), rd.read_line(&mut line))
        .await
        .expect("timeout")
        .unwrap();
    assert_eq!(n, 0, "{line}");
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// Fenêtre de versions mixtes (#421) : le cap `MAX_FRAME_BYTES` (#415)
/// ne s'applique strictement qu'aux clients déclarant
/// `ClientIdentity.proto >= CLIENT_PROTO_FRAME_CAP`. Un client pré-cap
/// (identité absente — vieux pair — ou proto plus bas) reçoit les
/// frames larges dans la limite legacy au lieu de l'erreur
/// « response too large » qui le privait de toute donnée.
#[tokio::test]
async fn frame_cap_legacy_vs_proto_client() {
    let d = daemon_test("framecap").await;
    // ~5 × 20 Kio de notes ≈ 100 Kio de réponse : > cap strict 64 Kio,
    // < plafond legacy 8 Mio — le cas exact des frames pré-cap.
    for i in 0..5u64 {
        d.prs
            .track(crate::prs::TrackIn {
                session: Some("s-x".into()),
                repo: format!("o/r{i}"),
                pr: i + 1,
                forge: String::new(),
                host: String::new(),
                change_id: None,
                url: None,
                branch: None,
                title: None,
                status: None,
                note: Some("n".repeat(20 * 1024)),
                sync_fails: None,
                review: None,
                ci: None,
            })
            .unwrap();
    }

    // ── Client pré-cap : aucune identité → meta None → plafond legacy.
    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#legacy", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let (len, v) = rpc_call(&mut rd, &mut wr, &mut serve, 1, r#""req":"pr_list""#).await;
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["result"].as_array().unwrap().len(), 5, "{v}");
    assert!(
        len > proto::MAX_FRAME_BYTES,
        "frame legacy attendue > {} o, obtenue {len} o",
        proto::MAX_FRAME_BYTES
    );
    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();

    // ── Client proto à jour : même requête → erreur bornée explicite.
    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#proto", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let (len, v) = rpc_call(
        &mut rd,
        &mut wr,
        &mut serve,
        1,
        r#""req":"pr_list","client":{"kind":"t","proto":1}"#,
    )
    .await;
    assert_eq!(v["ok"], false, "{v}");
    // #429 : garde explicite dans le handler (message + variante
    // paginée) — le cap générique reste le filet pour les autres RPC.
    assert!(
        v["error"]
            .as_str()
            .unwrap_or_default()
            .contains("pr_list too large"),
        "{v}"
    );
    assert!(
        len <= proto::MAX_FRAME_BYTES + 64,
        "frame de remplacement = {len} o"
    );
    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #421 (suite) : les catalogues par session — commandes slash,
/// options de config, modèles, advisors (~40-80 Ko/session, quasi
/// statiques par agent) — sont élagués des LISTES et séparés de
/// `session_info` pour les clients proto ≥ CLIENT_PROTO_CATALOGS :
/// `session_catalogs` les sert, borné sous le cap de frame. Sans
/// proto (vieux pair) : meta complet, comportement historique.
#[allow(unused_assignments)] // le compteur `next_id` déborde après le dernier appel!
#[tokio::test]
async fn session_catalogs_split_and_slim_lists() {
    let d = daemon_test("catsplit").await;
    // Catalogues gras — le cas réel (session_info 88 Ko sur ec2).
    let fat_cmds: Vec<proto::CmdInfo> = (0..120)
        .map(|i| proto::CmdInfo::Full {
            name: format!("/cmd-{i}"),
            description: "d".repeat(300),
            hint: String::new(),
        })
        .collect();
    let fat_opts: Vec<proto::ConfigOpt> = (0..80)
        .map(|i| proto::ConfigOpt {
            value: format!("v{i}"),
            name: format!("Option {i}"),
            description: "d".repeat(200),
        })
        .collect();
    let meta = proto::SessionMeta {
        id: "s-fat".into(),
        agent: "test".into(),
        title: "fat".into(),
        cwd: "/tmp".into(),
        reported_cwd: None,
        created_at: proto::now_iso(),
        native_session_id: None,
        mode: None,
        model: None,
        model_source: None,
        model_override_sid: None,
        supports_load: None,
        available_modes: vec![],
        available_commands: fat_cmds,
        available_models: (0..200).map(|i| format!("model-{i}")).collect(),
        advisor: None,
        advisor_models: vec!["adv".into()],
        config_options: vec![proto::ConfigOption {
            id: "model".into(),
            name: "Model".into(),
            category: "model".into(),
            current_value: "v0".into(),
            options: fat_opts,
        }],
        pending_config: Default::default(),
        desired_config: Default::default(),
        state: "idle".into(),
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
    let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-fat".into(), s);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#cats", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // ── Client sans proto (meta conn vide — la 1re requête ne porte
    // pas `client`) : meta complet, pas de marqueur. DOIT passer avant
    // la requête identifiée : la meta de connexion est collante.
    let (_, info0) = call!(r#""req":"session_info","session":"s-fat""#);
    assert_eq!(info0["ok"], true, "{info0}");
    assert!(info0["result"].get("catalogs_split").is_none(), "{info0}");
    assert_eq!(
        info0["result"]["meta"]["available_commands"]
            .as_array()
            .unwrap()
            .len(),
        120
    );

    // ── Client proto ≥ CATALOGS : session_info élide + marqueur.
    let (_, info) =
        call!(r#""req":"session_info","session":"s-fat","client":{"kind":"t","proto":2}"#);
    assert_eq!(info["ok"], true, "{info}");
    assert_eq!(info["result"]["catalogs_split"], true, "{info}");
    let m = &info["result"]["meta"];
    assert_eq!(m["available_commands"].as_array().unwrap().len(), 0, "{m}");
    assert_eq!(m["config_options"].as_array().unwrap().len(), 0, "{m}");
    assert_eq!(m["available_models"].as_array().unwrap().len(), 0, "{m}");
    assert_eq!(m["advisor_models"].as_array().unwrap().len(), 0, "{m}");
    // … et session_catalogs rend les catalogues, bornés.
    let (clen, cat) = call!(r#""req":"session_catalogs","session":"s-fat""#);
    assert_eq!(cat["ok"], true, "{cat}");
    assert_eq!(
        cat["result"]["available_commands"]
            .as_array()
            .unwrap()
            .len(),
        120
    );
    assert!(clen <= proto::MAX_FRAME_BYTES + 64, "catalogs = {clen} o");

    // ── if_version (#551) : empreinte du contenu — identique →
    // `unchanged` borné ; erronée → corps complet ; mutation →
    // nouvelle version (changement de commandes visible
    // immédiatement).
    let version = cat["result"]["version"].as_str().unwrap().to_string();
    assert!(!version.is_empty(), "{cat}");
    let (ulen, unch) = call!(&format!(
        r#""req":"session_catalogs","session":"s-fat","if_version":"{version}""#
    ));
    assert_eq!(unch["ok"], true, "{unch}");
    assert_eq!(unch["result"]["unchanged"], true, "{unch}");
    assert_eq!(unch["result"]["version"], version.as_str());
    assert!(ulen < 1024, "unchanged = {ulen} o");
    // Version inconnue → corps complet, même version.
    let (_, cat_bad) =
        call!(r#""req":"session_catalogs","session":"s-fat","if_version":"deadbeef""#);
    assert_eq!(cat_bad["result"]["version"], version.as_str(), "{cat_bad}");
    assert_eq!(
        cat_bad["result"]["available_commands"]
            .as_array()
            .unwrap()
            .len(),
        120
    );
    // Mutation des catalogues → nouvelle version, corps complet même
    // avec l'ancienne if_version.
    {
        let s = d.sessions.read().await.get("s-fat").unwrap().clone();
        s.meta
            .lock()
            .unwrap()
            .available_commands
            .push(proto::CmdInfo::Full {
                name: "/cmd-new".into(),
                description: String::new(),
                hint: String::new(),
            });
    }
    let (_, cat_mut) = call!(&format!(
        r#""req":"session_catalogs","session":"s-fat","if_version":"{version}""#
    ));
    let version2 = cat_mut["result"]["version"].as_str().unwrap().to_string();
    assert!(!version2.is_empty() && version2 != version, "{cat_mut}");
    assert_eq!(
        cat_mut["result"]["available_commands"]
            .as_array()
            .unwrap()
            .len(),
        121
    );
    // … et la nouvelle version rend `unchanged` à son tour.
    let (ulen2, unch2) = call!(&format!(
        r#""req":"session_catalogs","session":"s-fat","if_version":"{version2}""#
    ));
    assert_eq!(unch2["result"]["unchanged"], true, "{unch2}");
    assert!(ulen2 < 1024, "unchanged = {ulen2} o");

    // ── Liste paginée : entrées élaguées, page bornée malgré les
    // catalogues (avant : ~100 Ko/entrée → page de 400 Ko).
    let (plen, page) = call!(r#""req":"list_sessions_page","limit":50,"offset":0"#);
    assert_eq!(page["ok"], true, "{page}");
    let entries = page["result"]["sessions"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{page}");
    assert_eq!(
        entries[0]["available_commands"].as_array().unwrap().len(),
        0
    );
    assert!(plen <= proto::MAX_FRAME_BYTES, "page = {plen} o");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// Upload par lot : N create_path concurrents sur la même cible — un
/// seul crée, les autres doivent recevoir la collision normalisée
/// « already exists » (EEXIST du syscall), jamais le libellé OS brut que
/// le client ne savait pas dédupliquer (#427).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn create_path_concurrent_collision_is_already_exists() {
    let d = daemon_test("create-race").await;
    let cwd = std::env::temp_dir().join(format!("ac-create-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).unwrap();
    let meta = proto::SessionMeta {
        id: "s-up".into(),
        agent: "test".into(),
        title: "uploads".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        reported_cwd: None,
        created_at: proto::now_iso(),
        native_session_id: None,
        mode: None,
        model: None,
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
        state: "idle".into(),
        group: None,
        spawned_by: None,
        display_parent: None,
        origin: None,
        context_used: None,
        context_size: None,
        consumption: None,
        last_error: None,
        wait: None,
        state_since: Some(proto::now_unix()),
    };
    let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-up".into(), s);

    let mut handles = Vec::new();
    for _ in 0..48 {
        let d = Arc::clone(&d);
        handles.push(tokio::spawn(async move {
            d.h_create_path("s-up".into(), "same.txt".into(), false)
                .await
        }));
    }
    let mut created = 0usize;
    let mut exists = 0usize;
    let mut other = Vec::new();
    for h in handles {
        match h.await.unwrap() {
            Ok(_) => created += 1,
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("already exists") {
                    exists += 1;
                } else {
                    other.push(msg);
                }
            }
        }
    }
    assert_eq!(created, 1, "one creator wins — other: {other:?}");
    assert_eq!(exists, 47, "collisions normalized — other: {other:?}");
    assert!(other.is_empty(), "{other:?}");
    let _ = std::fs::remove_dir_all(&cwd);
}

/// #429 : `list_components`/`component_info` allégés pour les clients
/// proto ≥ CLIENT_PROTO_COMPONENTS — la liste ne porte plus `spec`
/// (params_schema = le poste le plus gras, ~70 Ko chez l'orchestrateur)
/// mais `has_params`/`queries`, et `component_info` factorise les enums
/// dupliqués en `choice_sets`. Sans proto (vieux pair, plafond legacy)
/// : formes historiques complètes, comportement inchangé.
#[allow(unused_assignments)]
#[tokio::test]
async fn components_lean_list_and_choice_sets() {
    let d = daemon_test("complean").await;
    // Spec « fat-comp » : 4 params enum partageant le même jeu de choix
    // (~25 Ko dupliqués ×4 ≈ 100 Ko dans la forme à plat) — le cas
    // schéma orchestrateur, en miniature.
    let choices: Vec<String> = (0..500)
        .map(|i| format!("model-family-{i}-{}", "x".repeat(20)))
        .collect();
    let labels: Vec<String> = (0..500).map(|i| format!("Modèle {i}")).collect();
    let param = |key: &str| proto::ParamSpec {
        key: key.into(),
        label: key.into(),
        description: None,
        required: false,
        kind: proto::ParamKind::Enum,
        default: None,
        secret: false,
        validation: None,
        choices: choices.clone(),
        choice_labels: labels.clone(),
        open_enum: false,
        group: None,
        choice_set: None,
    };
    let spec = proto::ComponentSpec {
        name: "fat-comp".into(),
        kind: proto::ComponentKind::External,
        command: vec![],
        version_argv: None,
        min_version: None,
        env: Default::default(),
        cwd: None,
        autostart: false,
        restart: proto::RestartPolicy::OnFailure,
        restart_sec: 5,
        healthcheck: proto::Healthcheck::None,
        description: Some("spec volontairement grasse".into()),
        queries: [("state".to_string(), vec!["true".to_string()])]
            .into_iter()
            .collect(),
        catalog: None,
        params_schema: vec![param("a"), param("b"), param("c"), param("d")],
        params: Default::default(),
        render: None,
        view_dir: None,
    };
    d.components
        .clone()
        .upsert("fat-comp", spec)
        .await
        .expect("upsert fat-comp");

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#complean", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // ── Sans proto (plafond legacy — meta conn vide) : formes
    // historiques, spec complète à plat. DOIT passer avant la requête
    // identifiée : la meta de connexion est collante.
    let (llen, list0) = call!(r#""req":"list_components""#);
    assert_eq!(list0["ok"], true, "{list0}");
    let fat0 = list0["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "fat-comp")
        .expect("fat-comp dans la liste");
    assert_eq!(
        fat0["spec"]["params_schema"][0]["choices"]
            .as_array()
            .unwrap()
            .len(),
        500
    );
    assert!(
        llen > proto::MAX_FRAME_BYTES,
        "liste à plat > cap ({llen} o)"
    );
    let (_, info0) = call!(r#""req":"component_info","name":"fat-comp""#);
    assert_eq!(info0["ok"], true, "{info0}");
    assert!(info0["result"].get("choice_sets").is_none(), "{info0}");
    assert_eq!(
        info0["result"]["spec"]["params_schema"][0]["choices"]
            .as_array()
            .unwrap()
            .len(),
        500
    );

    // ── proto ≥ COMPONENTS : liste allégée bornée quelle que soit la
    // masse des specs — has_params/queries remplacent spec.
    let (llen3, list3) = call!(r#""req":"list_components","client":{"kind":"t","proto":3}"#);
    assert_eq!(list3["ok"], true, "{list3}");
    assert!(
        llen3 <= proto::MAX_FRAME_BYTES + 64,
        "list_components lean = {llen3} o"
    );
    let fat3 = list3["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "fat-comp")
        .expect("fat-comp dans la liste lean");
    assert!(fat3.get("spec").is_none(), "{fat3}");
    assert_eq!(fat3["has_params"], true, "{fat3}");
    assert_eq!(fat3["queries"], serde_json::json!(["state"]), "{fat3}");
    // L'item orch garde son instantané léger.
    let orch = list3["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "backlog-orchestrator")
        .expect("backlog-orchestrator dans la liste");
    assert!(orch.get("orchestrator").is_some(), "{orch}");

    // ── component_info proto ≥ COMPONENTS : enums dupliqués →
    // choice_sets, params référencent par choice_set.
    let (ilen, info) =
        call!(r#""req":"component_info","name":"fat-comp","client":{"kind":"t","proto":3}"#);
    assert_eq!(info["ok"], true, "{info}");
    assert!(
        ilen <= proto::MAX_FRAME_BYTES + 64,
        "component_info dédupliquée = {ilen} o"
    );
    let sets = info["result"]["choice_sets"]
        .as_object()
        .expect("choice_sets présent");
    assert_eq!(sets.len(), 1, "{info}");
    assert_eq!(sets["cs0"]["choices"].as_array().unwrap().len(), 500);
    let schema = info["result"]["spec"]["params_schema"].as_array().unwrap();
    for p in schema {
        assert_eq!(p["choice_set"], "cs0", "{p}");
        // `choices` vide n'est pas sérialisé (skip_serializing_if).
        assert!(p["choices"].as_array().is_none_or(|a| a.is_empty()), "{p}");
    }

    // ── proto < COMPONENTS (mais ≥ cap) : formes historiques — la
    // liste à plat dépasse le cap strict → erreur bornée explicite
    // (même garde que pr_list, #415) plutôt qu'une frame géante.
    let (_, list2) = call!(r#""req":"list_components","client":{"kind":"t","proto":2}"#);
    assert_eq!(list2["ok"], false, "{list2}");
    assert!(
        list2["error"]
            .as_str()
            .unwrap_or_default()
            .contains("response too large"),
        "{list2}"
    );

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #429 (revue) : file de prompts — `queue_list` sert des aperçus
/// tronqués avec drapeaux `queue_trunc`, `queue_get` relit le texte
/// INTÉGRAL par pages bornées en octets sérialisés, `queue_edit`
/// réécrit le texte complet. Couvre le parcours lecture → édition →
/// relecture sur un message >8 Kio truffé de caractères échappables
/// (contrôles → \uXXXX, ~6× ; multi-octets → frontières UTF-8).
#[tokio::test]
#[allow(unused_assignments)]
async fn queue_trunc_flag_and_get_pages() {
    let d = daemon_test("qget").await;
    let meta = proto::SessionMeta {
        id: "s-q".into(),
        agent: "test".into(),
        title: "q".into(),
        cwd: "/tmp".into(),
        reported_cwd: None,
        created_at: proto::now_iso(),
        native_session_id: None,
        mode: None,
        model: None,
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
        state: "idle".into(),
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
    let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
    // ~15 Kio bruts, ~35 Kio sérialisés : > EACH (8 Kio) → tronqué.
    let mut big = String::new();
    for i in 0..300 {
        big.push_str(&format!("ligne {i} \"quoted\" \\path\n"));
    }
    big.push_str(&"\u{1}".repeat(6_000));
    big.push_str(&"é".repeat(2_000));
    s.send_prompt(&big, false, false).await.unwrap();
    d.sessions.write().await.insert("s-q".into(), s);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#qget", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // ── queue_list : aperçu tronqué, drapeau posé, frame sous le cap
    // même avec l'échappement ~6×.
    let (llen, list) = call!(r#""req":"queue_list","session":"s-q""#);
    assert_eq!(list["ok"], true, "{list}");
    let q = list["result"]["queue"].as_array().unwrap();
    let qt = list["result"]["queue_trunc"].as_array().unwrap();
    assert_eq!(q.len(), 1, "{list}");
    assert_eq!(qt.len(), 1, "{list}");
    assert_eq!(qt[0], true, "{list}");
    assert!(q[0].as_str().unwrap().ends_with('…'), "{list}");
    assert!(llen <= proto::MAX_FRAME_BYTES + 64, "queue_list = {llen} o");

    // ── queue_get : pagination jusqu'à next_offset null → le texte
    // INTÉGRAL est reproduit à l'identique (frontières UTF-8).
    let mut full = String::new();
    let mut offset = 0u64;
    let mut pages = 0u32;
    loop {
        pages += 1;
        let body = format!(r#""req":"queue_get","session":"s-q","index":0,"offset":{offset}"#);
        let (plen, page) = call!(&body);
        assert_eq!(page["ok"], true, "{page}");
        assert!(
            plen <= proto::MAX_FRAME_BYTES + 64,
            "page {pages} = {plen} o"
        );
        full.push_str(page["result"]["text"].as_str().unwrap());
        match page["result"]["next_offset"].as_u64() {
            Some(n) => {
                assert!(n > offset, "offset doit avancer : {n} <= {offset}");
                offset = n;
            }
            None => break,
        }
        assert!(pages < 100, "pagination ne converge pas");
    }
    assert_eq!(full, big, "relecture ≠ original");
    assert!(pages > 1, "une seule page — la pagination n'est pas testée");

    // ── queue_edit avec le texte INTÉGRAL relu : la file porte la
    // version éditée complète (jamais l'aperçu).
    let edited = format!("{big}EDIT");
    let body = format!(
        r#""req":"queue_edit","session":"s-q","index":0,"text":{}"#,
        serde_json::to_string(&edited).unwrap()
    );
    let (_, edit) = call!(&body);
    assert_eq!(edit["result"]["ok"], true, "{edit}");

    // Relecture complète post-édition → égalité stricte.
    let mut full2 = String::new();
    let mut offset = 0u64;
    loop {
        let body = format!(r#""req":"queue_get","session":"s-q","index":0,"offset":{offset}"#);
        let (_, page) = call!(&body);
        assert_eq!(page["ok"], true, "{page}");
        full2.push_str(page["result"]["text"].as_str().unwrap());
        match page["result"]["next_offset"].as_u64() {
            Some(n) => offset = n,
            None => break,
        }
    }
    assert_eq!(full2, edited, "texte édité ≠ attendu");

    // Index hors file → erreur bornée, pas de panic.
    let (_, bad) = call!(r#""req":"queue_get","session":"s-q","index":9,"offset":0"#);
    assert_eq!(bad["ok"], false, "{bad}");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #524 : `list_sessions` expose `queue_len` — la sidebar compose
/// l'état affiché (ex. compacting + file) sans queue_list par session.
/// Absent quand la file est vide (vieux démons : jamais émis).
#[tokio::test]
#[allow(unused_assignments)]
async fn list_sessions_exposes_queue_len() {
    let d = daemon_test("qlen").await;
    let meta = test_meta("s-ql");
    let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-ql".into(), s);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#qlen", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // File vide → champ absent (additif : rien à composer).
    let (_, empty) = call!(r#""req":"list_sessions""#);
    assert_eq!(empty["ok"], true, "{empty}");
    let metas = empty["result"].as_array().unwrap();
    assert_eq!(metas.len(), 1, "{empty}");
    assert!(metas[0].get("queue_len").is_none(), "{empty}");

    // Un envoi retenu (agent « test » non lançable → file) → queue_len.
    let (_, sent) = call!(r#""req":"send","session":"s-ql","text":"bonjour""#);
    assert_eq!(sent["ok"], true, "{sent}");
    let (_, queued) = call!(r#""req":"list_sessions""#);
    assert_eq!(queued["ok"], true, "{queued}");
    let metas = queued["result"].as_array().unwrap();
    assert_eq!(metas[0]["queue_len"], 1, "{queued}");

    // File vidée → champ à nouveau absent.
    let (_, cleared) = call!(r#""req":"queue_clear","session":"s-ql""#);
    assert_eq!(cleared["ok"], true, "{cleared}");
    let (_, done) = call!(r#""req":"list_sessions""#);
    let metas = done["result"].as_array().unwrap();
    assert!(metas[0].get("queue_len").is_none(), "{done}");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #564 : `session_rev` — `wait.secs` (âge écoulé du waiter,
/// recalculé à chaque sérialisation) est quantifié par pas de
/// WAIT_SECS_REV_BUCKET pour ne pas invalider la rev à chaque tick ;
/// tout autre champ est un vrai changement.
#[test]
fn session_rev_wait_secs_bucketed() {
    let v = |secs: f64| serde_json::json!({"id": "s", "wait": {"secs": secs, "name": "w"}});
    // Même pas de 30 s → même rev (le tick ~10 s ne doit pas
    // re-télécharger la meta d'une session garée sous waiter).
    assert_eq!(
        super::sessions::session_rev(&v(5.0)),
        super::sessions::session_rev(&v(20.0))
    );
    // Pas suivant → rev différente.
    assert_ne!(
        super::sessions::session_rev(&v(5.0)),
        super::sessions::session_rev(&v(40.0))
    );
    // Pas de wait → empreinte stable du contenu.
    let a = serde_json::json!({"id": "s", "state": "idle"});
    let b = serde_json::json!({"id": "s", "state": "idle"});
    assert_eq!(
        super::sessions::session_rev(&a),
        super::sessions::session_rev(&b)
    );
    let c = serde_json::json!({"id": "s", "state": "working"});
    assert_ne!(
        super::sessions::session_rev(&a),
        super::sessions::session_rev(&c)
    );
}

/// #564 : `list_sessions_delta` — chaque entrée de
/// `list_sessions_page` porte `rev` ; à état inchangé la réponse
/// tient en ~50 octets (vs la liste complète re-téléchargée à
/// chaque tick) ; une mutation unitaire ne sert que sa session ;
/// une suppression remonte dans `removed` ; une création dans
/// `sessions` ; `more`/`total` cohérents.
#[tokio::test]
#[allow(unused_assignments)]
async fn list_sessions_delta_flow() {
    let d = daemon_test("sdelta").await;
    for id in ["s-a", "s-b"] {
        let meta = test_meta(id);
        let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
        let s =
            crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
        d.sessions.write().await.insert(id.into(), s);
    }

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#sdelta", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // 1. Page complète : chaque entrée porte sa `rev`.
    let (_, page) = call!(r#""req":"list_sessions_page","limit":50,"offset":0"#);
    assert_eq!(page["ok"], true, "{page}");
    let entries = page["result"]["sessions"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{page}");
    let rev_of = |entries: &[serde_json::Value], id: &str| {
        entries
            .iter()
            .find(|e| e["id"] == id)
            .unwrap_or_else(|| panic!("{id} absente"))["rev"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let ra = rev_of(entries, "s-a");
    let rb = rev_of(entries, "s-b");
    assert!(!ra.is_empty() && ra != rb);

    // 2. Delta à état inchangé : sessions/removed vides, ~50 octets.
    let (dlen, unchanged) = call!(&format!(
        r#""req":"list_sessions_delta","known":{{"s-a":"{ra}","s-b":"{rb}"}}"#
    ));
    assert_eq!(unchanged["ok"], true, "{unchanged}");
    let r = &unchanged["result"];
    assert_eq!(r["sessions"].as_array().unwrap().len(), 0, "{r}");
    assert_eq!(r["removed"].as_array().unwrap().len(), 0, "{r}");
    assert_eq!(r["more"], false, "{r}");
    assert_eq!(r["total"], 2, "{r}");
    assert!(dlen < 1024, "delta inchangé = {dlen} o");

    // 3. Mutation unitaire (titre de s-a) : seule s-a est servie,
    //    avec une nouvelle rev ; s-b inchangée n'apparaît pas.
    {
        let s = d.sessions.read().await.get("s-a").unwrap().clone();
        s.meta.lock().unwrap().title = "renommée".into();
    }
    let (_, mutd) = call!(&format!(
        r#""req":"list_sessions_delta","known":{{"s-a":"{ra}","s-b":"{rb}"}}"#
    ));
    let sess = mutd["result"]["sessions"].as_array().unwrap();
    assert_eq!(sess.len(), 1, "{mutd}");
    assert_eq!(sess[0]["id"], "s-a", "{mutd}");
    assert_eq!(sess[0]["title"], "renommée", "{mutd}");
    let ra2 = sess[0]["rev"].as_str().unwrap().to_string();
    assert!(!ra2.is_empty() && ra2 != ra, "{mutd}");

    // 4. Suppression de s-b : `removed` la porte, sessions vide avec
    //    les revs à jour.
    d.sessions.write().await.remove("s-b");
    let (_, deld) = call!(&format!(
        r#""req":"list_sessions_delta","known":{{"s-a":"{ra2}","s-b":"{rb}"}}"#
    ));
    let r = &deld["result"];
    assert_eq!(r["sessions"].as_array().unwrap().len(), 0, "{r}");
    assert_eq!(r["removed"], serde_json::json!(["s-b"]), "{r}");
    assert_eq!(r["total"], 1, "{r}");

    // 5. Création de s-c : servie seule dans `sessions`.
    {
        let meta = test_meta("s-c");
        let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
        let s =
            crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
        d.sessions.write().await.insert("s-c".into(), s);
    }
    let (_, addd) = call!(&format!(
        r#""req":"list_sessions_delta","known":{{"s-a":"{ra2}"}}"#
    ));
    let r = &addd["result"];
    let sess = r["sessions"].as_array().unwrap();
    assert_eq!(sess.len(), 1, "{r}");
    assert_eq!(sess[0]["id"], "s-c", "{r}");
    assert_eq!(r["removed"].as_array().unwrap().len(), 0, "{r}");
    assert_eq!(r["total"], 2, "{r}");

    // 6. `known` vide = liste complète par diff (convergence `more`).
    let (_, full) = call!(r#""req":"list_sessions_delta","known":{}"#);
    let r = &full["result"];
    assert_eq!(r["more"], false, "{r}");
    assert_eq!(r["sessions"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(r["removed"].as_array().unwrap().len(), 0, "{r}");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #564 (revue) : la borne octets du delta couvre `removed` +
/// `sessions` — des suppressions qui consomment le budget ne doivent
/// pas laisser passer une première session hors borne (sinon la
/// réponse dépassait la frame sans que `more` ne tronque).
#[tokio::test]
async fn list_sessions_delta_mixed_truncation() {
    use super::sessions::sessions_delta_diff;
    use std::collections::HashMap;

    let d = daemon_test("sdelta-trunc").await;
    for id in ["s-a", "s-b", "s-c"] {
        let meta = test_meta(id);
        let dir = crate::session::Session::create_dir(&d.root, &meta).unwrap();
        let s =
            crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
        d.sessions.write().await.insert(id.into(), s);
    }
    // Revs « connues » = état initial complet (known plein).
    let list0 = d.sorted_session_metas().await.unwrap();
    let (all, _, more) = sessions_delta_diff(&list0, &HashMap::new(), usize::MAX).unwrap();
    assert!(!more);
    assert_eq!(all.len(), 3);
    let known: HashMap<String, String> = all
        .iter()
        .map(|v| {
            (
                v["id"].as_str().unwrap().to_string(),
                v["rev"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    // Mutations : titre de s-a (servie), suppression de s-b (removed),
    // s-c inchangée (absente du diff).
    {
        let s = d.sessions.read().await.get("s-a").unwrap().clone();
        s.meta.lock().unwrap().title = "renommée".into();
    }
    d.sessions.write().await.remove("s-b");
    let list1 = d.sorted_session_metas().await.unwrap();
    // Diff complet sans borne : calibrage des tailles réelles.
    let (full_sessions, full_removed, more) =
        sessions_delta_diff(&list1, &known, usize::MAX).unwrap();
    assert!(!more);
    assert_eq!(full_removed, vec!["s-b".to_string()]);
    assert_eq!(full_sessions.len(), 1, "{full_sessions:?}");
    assert_eq!(full_sessions[0]["id"], "s-a");
    let entry_sz = serde_json::to_string(&full_sessions[0]).unwrap().len() + 4;
    let removed_sz = "s-b".len() + 4;
    // Budget : `removed` rentre, la session non — elle doit être
    // différée (`more`), pas émise hors borne.
    let (sessions, removed, more) =
        sessions_delta_diff(&list1, &known, removed_sz + entry_sz - 1).unwrap();
    assert_eq!(removed, vec!["s-b".to_string()]);
    assert!(
        sessions.is_empty(),
        "session hors borne émise : {sessions:?}"
    );
    assert!(more, "diff tronqué sans more");
    // Round suivant : le client n'a digéré que `removed` (s-b sortie
    // de son known, s-a garde sa vieille rev) → s-a est resservie
    // seule, `more` retombe.
    let known2: HashMap<String, String> = known
        .iter()
        .filter(|(id, _)| id.as_str() != "s-b")
        .map(|(id, rev)| (id.clone(), rev.clone()))
        .collect();
    let (sessions, removed, more) =
        sessions_delta_diff(&list1, &known2, removed_sz + entry_sz).unwrap();
    assert!(removed.is_empty());
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["id"], "s-a");
    assert!(!more);
}

/// Méta de session minimale pour les fixtures events (#465).
fn test_meta(id: &str) -> proto::SessionMeta {
    proto::SessionMeta {
        id: id.into(),
        agent: "test".into(),
        title: id.into(),
        cwd: "/tmp".into(),
        reported_cwd: None,
        created_at: proto::now_iso(),
        native_session_id: None,
        mode: None,
        model: None,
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
        state: "idle".into(),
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
    }
}

/// #465 (acceptance) : un SEUL event historique avec `diff` inline
/// >100 Kio — le cas réel des journaux d'avant l'externalisation #302
/// (~107 Ko observés) — ne doit plus faire sauter la frame `events`.
/// Le diff part en blob à la LECTURE (diff_blob/diff_size + extrait),
/// `get_blob` ressert le contenu intégral, et la réponse tient sous
/// MAX_FRAME_BYTES malgré le `bound_events_page` « au moins un event ».
#[tokio::test]
#[allow(unused_assignments)]
async fn events_giant_inline_diff_bounded() {
    let d = daemon_test("evcap").await;
    let dir = crate::session::Session::create_dir(&d.root, &test_meta("s-ev")).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
    // Fixture obligatoire : diff inline >100 Kio journalisé tel quel
    // (ligne JSONL ~111 Ko comme les journaux de novembre).
    let giant = format!("{}{}", "d".repeat(60 * 1024), "é".repeat(60 * 1024));
    assert!(
        giant.len() > 110 * 1024,
        "fixture >110 Kio : {}",
        giant.len()
    );
    s.journal
        .append(proto::EventKind::ToolCallUpdate {
            call_id: "c-giant".into(),
            status: proto::ToolStatus::Done,
            excerpt: None,
            blob: None,
            size: None,
            diff: Some(giant.clone()),
            diff_blob: None,
            diff_size: None,
        })
        .unwrap();
    s.journal
        .append(proto::EventKind::AgentText {
            text: "après le géant".into(),
        })
        .unwrap();
    d.sessions.write().await.insert("s-ev".into(), s);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#evcap", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // proto ≥ COMPONENTS_LITE : la borne individuelle s'applique.
    let (elen, ev) = call!(r#""req":"events","session":"s-ev","client":{"kind":"t","proto":4}"#);
    assert_eq!(ev["ok"], true, "{ev}");
    assert!(
        elen <= proto::MAX_FRAME_BYTES + 64,
        "events avec un event >110 Kio = {elen} o"
    );
    let events = ev["result"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    let e0 = &events[0];
    assert_eq!(e0["type"], "tool_call_update", "{e0}");
    // Diff externalisé à la lecture : extrait borné + blob + taille.
    let blob = e0["diff_blob"].as_str().expect("diff_blob");
    assert!(blob.starts_with("blobs/ev1-c-giant"), "{blob}");
    assert_eq!(e0["diff_size"].as_u64().unwrap() as usize, giant.len());
    let excerpt = e0["diff"].as_str().unwrap();
    assert!(excerpt.len() < 8 * 1024, "extrait = {} o", excerpt.len());
    assert!(excerpt.starts_with("ddd"), "{excerpt:.40}");
    // Le second event passe intact.
    assert_eq!(events[1]["type"], "agent_text", "{events:?}");

    // Récupération à la demande : get_blob pagine le diff intégral
    // (data = texte, size = octets lus, total = taille blob).
    let mut got = String::new();
    let mut boff = 0u64;
    let mut total = 0u64;
    for _ in 0..16 {
        let body = format!(
            r#""req":"get_blob","session":"s-ev","blob":"{blob}","offset":{boff},"limit":65536"#
        );
        let (blen, b) = call!(&body);
        assert_eq!(b["ok"], true, "{b}");
        assert!(blen <= proto::MAX_FRAME_BYTES + 64, "get_blob = {blen} o");
        let r = &b["result"];
        total = r["total"].as_u64().unwrap();
        let chunk = r["data"].as_str().unwrap();
        let n = r["size"].as_u64().unwrap() as usize;
        got.push_str(chunk);
        if n == 0 || (boff as usize) + n >= total as usize {
            break;
        }
        boff += n as u64;
    }
    assert_eq!(total as usize, giant.len(), "taille blob ≠ diff");
    assert_eq!(got, giant, "blob ≠ diff journalisé");

    // Relecture (2e page events) : write_blob_once n'empile pas de
    // doublon — taille blob stable.
    let (_, ev2) = call!(r#""req":"events","session":"s-ev","client":{"kind":"t","proto":4}"#);
    assert_eq!(ev2["ok"], true, "{ev2}");
    let (_, b2) = call!(&format!(
        r#""req":"get_blob","session":"s-ev","blob":"{blob}","offset":0,"limit":16"#
    ));
    assert_eq!(
        b2["result"]["total"].as_u64().unwrap() as usize,
        giant.len(),
        "blob dupliqué par une relecture ?"
    );

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();

    // Régression compat (#465 revue) : un client SANS proto (vieux
    // pair, plafond legacy 8 Mio #421) reçoit la forme historique —
    // diff inline intégral, pas d'externalisation qu'il n'a pas
    // demandée. La frame dépasse MAX_FRAME_BYTES sans erreur : le
    // plafond legacy s'applique.
    let (client2, server2) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve2 = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server2, "unix#evcap-legacy", None, super::conn_meta())
                .await
        })
    };
    let (rd2, mut wr2) = tokio::io::split(client2);
    let mut rd2 = BufReader::new(rd2);
    // before_seq=2 isole l'event géant (seq 1) — la page par défaut
    // le couperait via bound_events_page (comportement #415 inchangé).
    let (elen3, ev3) = rpc_call(
        &mut rd2,
        &mut wr2,
        &mut serve2,
        1,
        r#""req":"events","session":"s-ev","before_seq":2"#,
    )
    .await;
    assert_eq!(ev3["ok"], true, "{ev3}");
    assert!(elen3 > proto::MAX_FRAME_BYTES, "legacy = {elen3} o");
    let e0l = &ev3["result"]["events"].as_array().unwrap()[0];
    assert_eq!(e0l["type"], "tool_call_update", "{e0l}");
    assert!(e0l["diff_blob"].is_null(), "{e0l}");
    assert_eq!(
        e0l["diff"].as_str().unwrap(),
        giant,
        "diff legacy tronqué ?"
    );
    drop(wr2);
    drop(rd2);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve2)
        .await
        .expect("serve_conn2 stuck")
        .expect("serve_conn2 task")
        .unwrap();
}

/// #512 (acceptance) : un `user_message` géant (collage ~360 Kio —
/// cas réel 499 Kio en JDR) ne doit plus être remplacé par le marqueur
/// `event_omitted` dans la page `events` (le push `subscribe` passe par
/// le même `cap_event`). Le texte part en blob à la LECTURE
/// (`externalized:{blob,field,size}` + extrait borné), `get_blob`
/// ressert l'intégral — y compris les caractères multi-octets à cheval
/// sur deux tranches (#512 revue) — et le journal garde le texte
/// complet (recherche/orchestrateur intacts).
#[tokio::test]
#[allow(unused_assignments)]
async fn events_giant_user_message_externalized() {
    let d = daemon_test("evmsg").await;
    let dir = crate::session::Session::create_dir(&d.root, &test_meta("s-msg")).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
    // Fixture : collage >350 Kio journalisé tel quel (l'utilisateur
    // colle un document entier — rien ne borne la saisie). Le préfixe
    // ASCII est VOLONTAIREMENT impair : la section « é » (2 o) commence
    // alors à une offset impaire et des frontières de tranche
    // BLOB_CHUNK (24 Kio, pair) coupent des `é` en deux — sans le
    // réalignement UTF-8 de get_blob (#512 revue) le texte relu
    // contiendrait des U+FFFD.
    let giant = format!("{}{}", "l".repeat(120 * 1024 + 1), "é".repeat(120 * 1024));
    assert!(
        giant.len() > 350 * 1024,
        "fixture >350 Kio : {}",
        giant.len()
    );
    s.journal
        .append(proto::EventKind::UserMessage {
            text: giant.clone(),
            steer: false,
            origin: None,
            spawn_prompt: false,
        })
        .unwrap();
    s.journal
        .append(proto::EventKind::AgentText {
            text: "reçu".into(),
        })
        .unwrap();
    d.sessions.write().await.insert("s-msg".into(), s);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#evmsg", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    let (elen, ev) = call!(r#""req":"events","session":"s-msg","client":{"kind":"t","proto":4}"#);
    assert_eq!(ev["ok"], true, "{ev}");
    assert!(
        elen <= proto::MAX_FRAME_BYTES + 64,
        "events avec un user_message >200 Kio = {elen} o"
    );
    let events = ev["result"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    let e0 = &events[0];
    assert_eq!(e0["type"], "user_message", "{e0}");
    // Externalisation lazy : extrait borné + pointeur blob.
    let ext = &e0["externalized"];
    let blob = ext["blob"].as_str().expect("externalized.blob");
    assert!(blob.starts_with("blobs/ev1-text"), "{blob}");
    assert_eq!(ext["field"].as_str().unwrap(), "text");
    assert_eq!(ext["size"].as_u64().unwrap() as usize, giant.len());
    let excerpt = e0["text"].as_str().unwrap();
    assert!(excerpt.len() < 8 * 1024, "extrait = {} o", excerpt.len());
    assert!(excerpt.starts_with("lll"), "{excerpt:.40}");
    assert!(excerpt.ends_with('…'), "{excerpt:.40}");
    // Le second event passe intact.
    assert_eq!(events[1]["type"], "agent_text", "{events:?}");

    // Récupération à la demande : get_blob pagine le texte intégral.
    let mut got = String::new();
    let mut boff = 0u64;
    let mut total = 0u64;
    for _ in 0..16 {
        let body = format!(
            r#""req":"get_blob","session":"s-msg","blob":"{blob}","offset":{boff},"limit":65536"#
        );
        let (blen, b) = call!(&body);
        assert_eq!(b["ok"], true, "{b}");
        assert!(blen <= proto::MAX_FRAME_BYTES + 64, "get_blob = {blen} o");
        let r = &b["result"];
        total = r["total"].as_u64().unwrap();
        let chunk = r["data"].as_str().unwrap();
        let n = r["size"].as_u64().unwrap() as usize;
        got.push_str(chunk);
        if n == 0 || (boff as usize) + n >= total as usize {
            break;
        }
        boff += n as u64;
    }
    assert_eq!(total as usize, giant.len(), "taille blob ≠ texte");
    assert_eq!(got, giant, "blob ≠ texte journalisé");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #512 revue : collision de nom de blob entre cycles de journal.
/// `journal.reset` (clear/rebind) vide events+blobs et les seqs
/// repartent à 1 — mais un event de l'ANCIEN cycle peut être servi
/// APRÈS (broadcast bufferisé, page lue avant reset) et recréer un
/// blob `ev1-text.*`. Sans digest de contenu, `write_blob_once`
/// déduplique par nom et le nouvel event seq 1 resservirait le texte
/// de l'ancien cycle. Le nom content-adressé rend ça impossible.
#[test]
fn cap_event_blob_names_content_addressed() {
    let dir = std::env::temp_dir().join(format!(
        "ac-capblob-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mk = |ch: char| proto::Event {
        seq: 1,
        ts: "t".into(),
        externalized: None,
        kind: proto::EventKind::UserMessage {
            text: ch.to_string().repeat(200 * 1024),
            steer: false,
            origin: None,
            spawn_prompt: false,
        },
    };
    let budget = 32 * 1024;
    // Cycle 0 : event seq 1 externalisé.
    let ea = super::sessions::cap_event(&dir, mk('a'), budget);
    // Reset/rebind : journal + blobs vidés ; un event de l'ANCIEN
    // cycle est servi APRÈS — il recrée son blob (même contenu ⇒
    // même nom content-adressé).
    let bdir = dir.join("blobs");
    std::fs::remove_dir_all(&bdir).unwrap();
    let _stale = super::sessions::cap_event(&dir, mk('a'), budget);
    // Cycle 1 : seq 1 réutilisé avec un contenu DIFFÉRENT.
    let eb = super::sessions::cap_event(&dir, mk('b'), budget);
    let blob_a = ea.externalized.as_ref().unwrap().blob.clone();
    let blob_b = eb.externalized.as_ref().unwrap().blob.clone();
    assert_ne!(blob_a, blob_b, "même nom pour deux contenus ?");
    let content_b = std::fs::read(dir.join(&blob_b)).unwrap();
    assert_eq!(
        content_b,
        "b".repeat(200 * 1024).as_bytes(),
        "blob du nouvel event = contenu de l'ancien cycle ?"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #465 (acceptance) : `component_info` proto ≥ COMPONENTS_LITE est
/// borné par construction même avec un catalogue de choix large +
/// enums à usage unique + descriptions longues — les `choice_sets`
/// volumineuses deviennent `{external, key, total}` et
/// `component_choices` les sert par pages. Proto 3 : forme #429
/// (factorisation seule) inchangée.
#[tokio::test]
#[allow(unused_assignments)]
async fn component_info_lite_bounded_and_choices_paged() {
    let d = daemon_test("complite").await;
    // Fixture « pire cas » : 4 enums dupliqués (factorisés #429) + 1
    // enum à usage unique de 800 choix (~30 Kio — non factorisé avant
    // ce fix) + descriptions longues + ~60 params de schéma.
    let choices: Vec<String> = (0..800)
        .map(|i| format!("model-family-{i}-{}", "x".repeat(20)))
        .collect();
    let labels: Vec<String> = (0..800).map(|i| format!("Modèle {i}")).collect();
    let shared_param = |key: &str| proto::ParamSpec {
        key: key.into(),
        label: key.into(),
        description: Some("d".repeat(2_000)),
        required: false,
        kind: proto::ParamKind::Enum,
        default: None,
        secret: false,
        validation: None,
        choices: choices[..400].to_vec(),
        choice_labels: labels[..400].to_vec(),
        open_enum: false,
        group: None,
        choice_set: None,
    };
    let unique_param = proto::ParamSpec {
        key: "unique_enum".into(),
        label: "unique".into(),
        description: None,
        required: false,
        kind: proto::ParamKind::Enum,
        default: None,
        secret: false,
        validation: None,
        choices: choices.clone(),
        choice_labels: labels.clone(),
        open_enum: false,
        group: None,
        choice_set: None,
    };
    let mut schema: Vec<proto::ParamSpec> = vec![
        shared_param("a"),
        shared_param("b"),
        shared_param("c"),
        unique_param,
    ];
    for i in 0..60 {
        schema.push(proto::ParamSpec {
            key: format!("p{i}"),
            label: format!("p{i}"),
            description: Some("desc ".repeat(60)),
            required: false,
            kind: proto::ParamKind::String,
            default: None,
            secret: false,
            validation: None,
            choices: vec![],
            choice_labels: vec![],
            open_enum: false,
            group: None,
            choice_set: None,
        });
    }
    let spec = proto::ComponentSpec {
        name: "lite-comp".into(),
        kind: proto::ComponentKind::External,
        command: vec![],
        version_argv: None,
        min_version: None,
        env: Default::default(),
        cwd: None,
        autostart: false,
        restart: proto::RestartPolicy::OnFailure,
        restart_sec: 5,
        healthcheck: proto::Healthcheck::None,
        description: Some("spec volontairement grasse".into()),
        queries: Default::default(),
        catalog: None,
        params_schema: schema,
        params: Default::default(),
        render: None,
        view_dir: None,
    };
    d.components
        .clone()
        .upsert("lite-comp", spec)
        .await
        .expect("upsert lite-comp");

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#complite", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // Proto 3 (factorisation #429 seule) : forme complète — peut
    // dépasser le cap strict → erreur bornée, jamais de frame géante.
    let (_, info3) =
        call!(r#""req":"component_info","name":"lite-comp","client":{"kind":"t","proto":3}"#);
    // (accepté ou refusé borné — les deux sont cap-safe ; on ne fige
    // pas le verdict, la forme proto 3 est couverte par le test #429.)
    let _ = info3;

    // Proto 4 : borné par construction.
    let (ilen, info) =
        call!(r#""req":"component_info","name":"lite-comp","client":{"kind":"t","proto":4}"#);
    assert_eq!(info["ok"], true, "{info}");
    assert!(
        ilen <= proto::MAX_FRAME_BYTES + 64,
        "component_info lite = {ilen} o"
    );
    let sets = info["result"]["choice_sets"]
        .as_object()
        .expect("choice_sets");
    // Tous les enums (dupliqués ET unique) sont factorisés en lite ;
    // les volumineux sont externalisés avec leur clé de param.
    let external: Vec<_> = sets
        .values()
        .filter(|s| s["external"].as_bool().unwrap_or(false))
        .collect();
    assert!(!external.is_empty(), "aucun set externalisé : {sets:?}");
    for s in &external {
        assert!(s["key"].as_str().is_some_and(|k| !k.is_empty()), "{s}");
        assert!(s["total"].as_u64().unwrap_or(0) > 0, "{s}");
    }
    // La spec reste présente (le cœur + schéma léger sont conservés).
    assert!(info["result"]["spec"].is_object(), "{info}");

    // component_choices : sert le jeu externalisé par pages.
    let (clen, c0) =
        call!(r#""req":"component_choices","name":"lite-comp","key":"unique_enum","limit":100"#);
    assert_eq!(c0["ok"], true, "{c0}");
    assert!(clen <= proto::MAX_FRAME_BYTES + 64, "choices = {clen} o");
    assert_eq!(c0["result"]["choices"].as_array().unwrap().len(), 100);
    assert_eq!(c0["result"]["total"].as_u64().unwrap(), 800);
    assert!(c0["result"]["next_offset"].as_u64().is_some(), "{c0}");
    // Toutes les pages → 800 choix intégraux, sans trou.
    let mut got = c0["result"]["choices"].as_array().unwrap().clone();
    let mut off = c0["result"]["next_offset"].as_u64();
    while let Some(o) = off {
        let body = format!(
            r#""req":"component_choices","name":"lite-comp","key":"unique_enum","offset":{o},"limit":500"#
        );
        let (_, page) = call!(&body);
        assert_eq!(page["ok"], true, "{page}");
        got.extend(page["result"]["choices"].as_array().unwrap().clone());
        off = page["result"]["next_offset"].as_u64();
    }
    assert_eq!(got.len(), 800, "pages incomplètes");
    assert_eq!(got[0], "model-family-0-xxxxxxxxxxxxxxxxxxxx");
    assert_eq!(got[799], format!("model-family-799-{}", "x".repeat(20)));
    // Un set partagé (clé « a ») résout la même liste.
    let (_, ca) = call!(r#""req":"component_choices","name":"lite-comp","key":"a","limit":10"#);
    assert_eq!(ca["ok"], true, "{ca}");
    assert_eq!(ca["result"]["total"].as_u64().unwrap(), 400);

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #465 (acceptance) : `model_catalog` proto ≥ COMPONENTS_LITE est
/// paginé — un catalogue synthétique de 1500 modèles (>64 Kio en
/// forme plate) se lit par pages `offset`/`next_offset`/`total`,
/// chaque frame sous MAX_FRAME_BYTES. Proto 3 : forme plate — la
/// garde Outbox la refuse bornée si elle dépasse (cap-safe).
#[tokio::test]
#[allow(unused_assignments)]
async fn model_catalog_paginated() {
    let d = daemon_test("catpage").await;
    // Sonde catalogue : script qui émet 1500 lignes modèle au format
    // « <uid>  <label> » indenté (parse_catalog).
    let dir = d.root.join("catbin");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("models.sh");
    let mut body = String::from("#!/bin/sh\n");
    for i in 0..1500 {
        body.push_str(&format!(
            " echo ' model-{i}-{}  Label {i}'\n",
            "y".repeat(30)
        ));
    }
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut profile = advisor_profile(&[]);
    profile.name = "catagent".into();
    profile.catalogue_cmd = Some(script.display().to_string());
    profile.model_override_cmd = Some("true".into());
    d.agents.write().await.insert("catagent".into(), profile);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#catpage", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // Proto 4 : première page bornée + curseur.
    let (plen, p0) = call!(
        r#""req":"model_catalog","agent":"catagent","limit":200,"client":{"kind":"t","proto":4}"#
    );
    assert_eq!(p0["ok"], true, "{p0}");
    assert!(
        plen <= proto::MAX_FRAME_BYTES + 64,
        "model_catalog page = {plen} o"
    );
    assert_eq!(p0["result"]["total"].as_u64().unwrap(), 1500, "{p0}");
    let first = p0["result"]["models"].as_array().unwrap();
    assert!(!first.is_empty());
    assert!(p0["result"]["next_offset"].as_u64().is_some(), "{p0}");

    // Toutes les pages → 1500 entrées, ordre stable, aucune frame
    // au-dessus du cap.
    let mut all: Vec<String> = first
        .iter()
        .map(|m| m["value"].as_str().unwrap().to_string())
        .collect();
    let mut off = p0["result"]["next_offset"].as_u64();
    while let Some(o) = off {
        let body = format!(
            r#""req":"model_catalog","agent":"catagent","offset":{o},"limit":500,"client":{{"kind":"t","proto":4}}"#
        );
        let (l, page) = call!(&body);
        assert_eq!(page["ok"], true, "{page}");
        assert!(l <= proto::MAX_FRAME_BYTES + 64, "page = {l} o");
        all.extend(
            page["result"]["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["value"].as_str().unwrap().to_string()),
        );
        off = page["result"]["next_offset"].as_u64();
    }
    assert_eq!(all.len(), 1500, "pages incomplètes");
    assert_eq!(all[0], format!("model-0-{}", "y".repeat(30)));
    assert_eq!(all[1499], format!("model-1499-{}", "y".repeat(30)));

    // Proto 3 : forme plate historique — 1500 modèles ≈ >64 Kio →
    // refus borné par la garde Outbox (cap-safe, pas de frame
    // géante), jamais de troncature silencieuse.
    let (_, flat) =
        call!(r#""req":"model_catalog","agent":"catagent","client":{"kind":"t","proto":3}"#);
    assert_eq!(flat["ok"], false, "{flat}");
    assert!(
        flat["error"]
            .as_str()
            .unwrap_or_default()
            .contains("too large"),
        "{flat}"
    );

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #472 review : `resume_and_deliver` enqueue le message pair AVANT le
/// respawn — il reste visible « en attente » pour
/// `has_pending_peer_from` pendant toute la fenêtre (sinon
/// `peer_relayed` rate le message et le relais d'appoint de
/// l'orchestrateur doublonne l'envoi), et un échec de respawn ne le
/// perd plus (avant : PeerDelivery droppé avec le Err).
#[tokio::test]
async fn peer_resume_enqueues_before_respawn() {
    let d = daemon_test("peerresume").await;
    // Cible endormie, agent « test » sans binaire : le respawn
    // échoue — le message doit quand même être en file.
    let mut tm = test_meta("s-target");
    tm.state = "asleep".into();
    let dir = crate::session::Session::create_dir(&d.root, &tm).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions
        .write()
        .await
        .insert("s-target".into(), s.clone());
    let peer = crate::session::PeerDelivery::new(
        "statut ?".into(),
        "s-src".into(),
        "Src".into(),
        "s-target".into(),
        "Target".into(),
        "[AC] msg\n---\n".into(),
        "\n---\n".into(),
    );
    // Err attendu (agent inconnu) — importe peu : l'enqueue a eu lieu.
    let _ = d.resume_and_deliver("s-target", peer, false).await;
    assert!(s.has_queued(), "message pair perdu au respawn raté");
    assert!(
        s.has_pending_peer_from("s-src", 0.0),
        "message pair invisible pendant/après le respawn"
    );
    // Pas de PeerMessage : rien n'a été livré (#472).
    let evs = s.journal.read_page(&s.dir, None, 100).unwrap();
    assert!(!evs
        .iter()
        .any(|e| matches!(e.kind, proto::EventKind::PeerMessage { .. })));
}

/// #480 — un flux `oauth` vivant ne doit JAMAIS être rattaché à une
/// demande `setup_token` : le single-flight refuse cross-mode
/// (`reason:"flow_running"`) au lieu de retourner `already_running`
/// sur le mauvais mode — sinon aucun token n'est persisté alors que
/// l'utilisateur a explicitement choisi la voie durable.
#[tokio::test]
async fn auth_login_refuse_rattachement_cross_mode() {
    let d = daemon_test("auth-xmode").await;
    // Profil claude minimal — relu par agent_profile (reload à
    // chaque appel) : pas besoin d'un vrai `claude` sur le PATH,
    // le single-flight est vérifié AVANT driver_usable.
    std::fs::write(
        d.root.join("config.toml"),
        "[agents.claude]\ncommand = [\"claude\"]\n",
    )
    .unwrap();
    // Flux OAuth vivant factice : process endormi, état non terminal.
    let dir = std::env::temp_dir().join(format!("ac-auth-xmode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake-login.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 60\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let argv: &'static [&'static str] = Box::leak(
        vec![Box::leak(script.to_string_lossy().into_owned().into_boxed_str()) as &'static str]
            .into_boxed_slice(),
    );
    let driver = crate::auth::AuthDriver {
        tool: "claude",
        status_argv: &["true"],
        login_argv: argv,
        mode: crate::auth::LoginMode::PasteCode,
        manual: "manual",
        status_parse: crate::auth::StatusParse::ClaudeJson,
        setup_argv: Some(&["claude", "setup-token"]),
    };
    let flow = crate::auth::AuthFlow::start(
        "a-live".into(),
        "claude".into(),
        driver,
        HashMap::new(),
        Arc::new(|_| {}),
        Arc::new(|| crate::auth::AuthStatus::LoggedOut),
        None,
    )
    .unwrap();
    d.auth_flows.lock().unwrap().insert("a-live".into(), flow);
    // setup_token demandé alors qu'un flux oauth vit → refus
    // explicite, surtout PAS already_running.
    let r = d
        .h_auth_agent_login("claude".into(), Some("setup_token".into()), None)
        .await
        .unwrap();
    assert_eq!(r["reason"], "flow_running");
    assert_eq!(r["running_mode"], "paste_code");
    assert!(r.get("already_running").is_none());
    // Même mode (défaut oauth) → already_running conservé.
    let r2 = d
        .h_auth_agent_login("claude".into(), None, None)
        .await
        .unwrap();
    assert_eq!(r2["already_running"], true);
    // Ménage : tue le faux processus.
    let _ = d.h_auth_agent_cancel("a-live".into()).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// #480 review : `resume_session` sur une session « error » (process
/// encore vivant — hold_error n'est posé que si is_alive) ne doit
/// PAS répondre `already:true` sans rien faire : c'est un
/// REdémarrage réel (kill_for_respawn + respawn) sur le MÊME
/// native_session_id, pour que le jeton/env réparé (setup-token,
/// CLAUDE_CODE_OAUTH_TOKEN — injecté uniquement au spawn) atteigne
/// enfin le process. Le succès du spawn solde l'erreur.
#[tokio::test]
async fn resume_session_error_restart() {
    let d = daemon_test("errresume").await;
    // Faux agent ACP (même fixture que session/agent/tests.rs) :
    // initialize → loadSession annoncé ; session/load écho de l'id
    // (contexte natif conservé) ; session/prompt → end_turn.
    let dir = d.root.join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake-agent.py");
    std::fs::write(
        &script,
        r#"import sys, json

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def err(mid, message):
    print(json.dumps({"jsonrpc": "2.0", "id": mid,
        "error": {"code": -32000, "message": message}}), flush=True)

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
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    let mut profile = advisor_profile(&[]);
    profile.name = "fakeerr".into();
    profile.commands = vec![vec!["python3".into(), script.display().to_string()]];
    d.agents.write().await.insert("fakeerr".into(), profile);
    // Session en erreur auth : la retenue n'existe en prod que sur
    // un process vivant, mais kill_for_respawn est sans effet sur
    // un process absent — le test couvre la voie respawn, pas le
    // hold lui-même.
    let mut tm = test_meta("s-err");
    tm.agent = "fakeerr".into();
    tm.state = "error".into();
    tm.native_session_id = Some("native-err-1".into());
    tm.last_error = Some(proto::LastError {
        message: "OAuth session expired and could not be refreshed".into(),
        kind: "auth".into(),
        at: proto::now_iso(),
        count: 1,
        retry_at: None,
    });
    let sdir = crate::session::Session::create_dir(&d.root, &tm).unwrap();
    let s = crate::session::Session::open(sdir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-err".into(), s.clone());
    // Avant le fix : {"already": true} — aucune reprise réelle.
    let r = d
        .h_resume_session("s-err".into(), None, false)
        .await
        .unwrap();
    assert_eq!(r["restarted"], true, "{r}");
    assert!(r.get("already").is_none(), "{r}");
    // Spawn réussi (fake ACP) : erreur soldée, état idle, et le
    // contexte natif est CONSERVÉ (pas de session/new).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if s.meta_snapshot().state == "idle" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "state={}",
            s.meta_snapshot().state
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let m = s.meta_snapshot();
    assert!(m.last_error.is_none(), "{:?}", m.last_error);
    assert_eq!(m.native_session_id.as_deref(), Some("native-err-1"));
}

/// #575 review : un resume DÉTACHÉ qui échoue ne doit pas laisser la
/// session dans un état qui ment sur le cycle de vie — le RPC a
/// répondu dès le spawn armé, plus personne ne pose l'état final.
/// Cas bloquant : session en « starting » (second resume --fresh
/// pendant un long session/load — le spawn d'origine est supplanté,
/// plus personne ne possède l'état) + spawn en échec → avant le fix
/// elle restait « starting » sans process indéfiniment. Attendu :
/// « dead » (reprise explicite requise). « asleep » retourne en
/// veille (prochain envoi retentera), « error » garde son état
/// d'entrée.
#[tokio::test]
async fn resume_detached_failure_settles_state() {
    let d = daemon_test("resumefail").await;
    // Agent mort-né : le process sort avant toute réponse ACP —
    // initialize/session/load/session/new échouent, 2 tentatives.
    let mut profile = advisor_profile(&[]);
    profile.name = "failagent".into();
    profile.commands = vec![vec![
        "python3".into(),
        "-c".into(),
        "import sys; sys.exit(1)".into(),
    ]];
    d.agents.write().await.insert("failagent".into(), profile);

    let starting = insert_meta_session_agent(&d, "s-start", "starting", None, "failagent").await;
    let asleep = insert_meta_session_agent(&d, "s-asleep", "asleep", None, "failagent").await;
    let errored = insert_meta_session_agent(&d, "s-error", "error", None, "failagent").await;

    // s-start : fresh pendant un load en vol (le scénario du review) ;
    // les deux autres : resume simple sur leurs états d'entrée.
    d.h_resume_session("s-start".into(), None, true)
        .await
        .unwrap();
    d.h_resume_session("s-asleep".into(), None, false)
        .await
        .unwrap();
    d.h_resume_session("s-error".into(), None, false)
        .await
        .unwrap();

    // Le RPC a répondu spawn armé : spawning retombe à la fin de
    // spawn_agent, le solde d'état suit dans la même tâche.
    for s in [&starting, &asleep, &errored] {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while s.is_spawning() {
            assert!(
                std::time::Instant::now() < deadline,
                "{} still spawning",
                s.meta_snapshot().id
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    wait_session_state(&d, "s-start", "dead").await;
    wait_session_state(&d, "s-asleep", "asleep").await;
    // « error » : le process meurt de lui-même en plein handshake →
    // on_agent_exit peut poser « dead » avant le solde du spawn
    // (mort non supprimée) ; sinon l'état d'entrée « error » fait
    // foi. Les deux sont des états terminaux honnêtes — jamais un
    // « starting »/« working » sans process. Attente comme les deux
    // autres : `spawning` retombe dans spawn_agent AVANT que
    // respawn_run ne solde l'état — une assertion immédiate lirait
    // « starting » dans la fenêtre (#575 review).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let st = errored.meta_snapshot().state;
        if matches!(st.as_str(), "dead" | "error") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "s-error state={st}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Contrat des appelants internes (resume_session_blocking) : le
    // spawn est attendu — l'échec est rendu à l'appelant, qui peut
    // alors jouer son repli (spawn de secours, unclaim…) comme avant
    // le passage du RPC en non bloquant.
    let blocked = insert_meta_session_agent(&d, "s-block", "dead", None, "failagent").await;
    let r = d
        .resume_session_blocking("s-block".into(), None, false)
        .await;
    assert!(
        r.is_err(),
        "blocking resume must surface the spawn failure: {r:?}"
    );
    assert!(!blocked.is_spawning());
    // prev_state « dead » restauré par le solde (mark_starting
    // l'avait masqué le temps du handshake).
    assert_eq!(blocked.meta_snapshot().state, "dead");
}

/// #575 review : un resume depuis un état NON-asleep (dead, error,
/// interrupted — les cas du bouton « Reprendre ») matérialise
/// « starting » pendant le handshake détaché : le client (bannière,
/// bouton « contexte neuf ») et les gardes anti-doublon en ont
/// besoin. Un second resume simple est dédupliqué (`already`) au
/// lieu de relancer le même session/load — qui retomberait sur le
/// même mur déterministe en cas d'échec.
#[tokio::test]
async fn resume_armed_starting_dedups_second_call() {
    let d = daemon_test("resumearm").await;
    // Agent ACP dont session/load dure ~2 s : la fenêtre « starting »
    // est observable entre l'armement et la fin du handshake.
    let dir = d.root.join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("slow-acp.py");
    std::fs::write(
        &script,
        r#"import sys, json, time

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
        time.sleep(2)
        ok(mid, {"sessionId": params.get("sessionId")})
    elif method == "session/new":
        ok(mid, {"sessionId": "new-native-1"})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    let mut profile = advisor_profile(&[]);
    profile.name = "slowacp".into();
    profile.commands = vec![vec!["python3".into(), script.display().to_string()]];
    d.agents.write().await.insert("slowacp".into(), profile);

    // État d'entrée « dead » — le cas principal du bouton Reprendre.
    let s = insert_meta_session_agent(&d, "s-arm", "dead", None, "slowacp").await;
    let r = d
        .h_resume_session("s-arm".into(), None, false)
        .await
        .unwrap();
    assert!(r.get("already").is_none(), "{r}");
    // Spawn armé → « starting » matérialisé pour un ex-« dead ».
    assert_eq!(s.meta_snapshot().state, "starting");
    assert!(s.is_spawning());
    // Second resume simple pendant le load → dédupliqué.
    let r2 = d
        .h_resume_session("s-arm".into(), None, false)
        .await
        .unwrap();
    assert_eq!(r2["already"], true, "{r2}");
    // Issue : le handshake aboutit → idle.
    wait_session_state(&d, "s-arm", "idle").await;
}

/// #575 review : la reprise post-crash ne doit pas perdre le prompt
/// « continue please » quand le CLIENT a gagné la course — son resume
/// matérialise désormais « starting » (avant : « interrupted » pendant
/// tout le handshake), et wait_revived_or_done doit couvrir les deux
/// états. Un spawn frais (/clear, --fresh) ne doit PAS recevoir le
/// prompt de l'ancien contexte.
#[tokio::test]
async fn auto_resume_survives_client_spawn_race() {
    let d = daemon_test("crashrace").await;
    install_fake_acp(&d, "fakecap").await;

    // Phase 1 — reprise client du MÊME contexte : le prompt de
    // reprise post-crash doit être livré une fois le load terminé.
    let s = insert_meta_session(&d, "s-crash", "interrupted", None).await;
    d.h_resume_session("s-crash".into(), None, false)
        .await
        .unwrap();
    // La reprise auto voit le spawn armé (« starting »/is_spawning)
    // et doit attendre sa fin au lieu de rendre la main sans prompt.
    d.resume_after_crash("s-crash").await;
    wait_session_state(&d, "s-crash", "idle").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let evs = s.journal.read_page(&s.dir, None, 200).unwrap();
        if evs.iter().any(|e| {
            matches!(&e.kind, proto::EventKind::UserMessage { text, .. } if text == "continue please")
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "resume prompt « continue please » not journaled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Phase 2 — « resume --fresh » pendant la fenêtre : le spawn
    // aboutit idle mais sur un NOUVEAU contexte — pas de prompt.
    let s2 = insert_meta_session(&d, "s-fresh", "interrupted", None).await;
    d.h_resume_session("s-fresh".into(), None, true)
        .await
        .unwrap();
    d.resume_after_crash("s-fresh").await;
    wait_session_state(&d, "s-fresh", "idle").await;
    // Laisse le drain passer puis vérifie l'absence du prompt.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let evs = s2.journal.read_page(&s2.dir, None, 200).unwrap();
    assert!(
        !evs.iter().any(|e| {
            matches!(&e.kind, proto::EventKind::UserMessage { text, .. } if text == "continue please")
        }),
        "fresh-context resume must not receive the crash-resume prompt"
    );
}

/// #575 review : `[session_load] max_secs = 0` (illimité →
/// Duration::MAX) ne doit PAS faire paniquer wait_revived_or_done —
/// `load_max + marge` débordait. La tâche de reprise attend sans
/// borne et le prompt est quand même livré.
#[tokio::test]
async fn auto_resume_unlimited_load_max_no_panic() {
    let d = daemon_test_load(
        "crashunlim",
        super::SessionLoadCfg {
            idle_secs: 300,
            max_secs: 0,
        },
    )
    .await;
    install_fake_acp(&d, "fakecap").await;
    let s = insert_meta_session(&d, "s-unlim", "interrupted", None).await;
    d.h_resume_session("s-unlim".into(), None, false)
        .await
        .unwrap();
    // Avant le fix : panic « overflow when adding durations » ici.
    d.resume_after_crash("s-unlim").await;
    wait_session_state(&d, "s-unlim", "idle").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let evs = s.journal.read_page(&s.dir, None, 200).unwrap();
        if evs.iter().any(|e| {
            matches!(&e.kind, proto::EventKind::UserMessage { text, .. } if text == "continue please")
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "resume prompt « continue please » not journaled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// #518 review : un respawn `DeadBackend` qui échoue pendant
/// session/load (backend mort à chaque tentative) ne doit PAS
/// `mark_dead()` — l'état « dead » exclut la session de
/// `dead_respawn_warranted` et de l'orchestrateur, ce qui
/// court-circuiterait la ladder `DEAD_RESPAWN_MAX` et
/// `agent_respawn_gave_up`. Attendu : état error conservé,
/// `dead_respawn_req` ré-armée à chaque échec, gave_up au cap.
#[tokio::test]
async fn watchdog_dead_backend_respawn_failure_keeps_retrying() {
    let d = daemon_test("wddead").await;
    let dir = std::env::temp_dir().join(format!("ac-wddead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Backend qui meurt PENDANT session/load : notice
    // agent_process_exited PUIS Err — le vrai comportement
    // acp-claude (handle_load revérifie is_dead après le replay).
    let script = dir.join("fake-dead-load.py");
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
        update(sid, {"sessionUpdate": "agent_process_exited",
                     "message": "claude process exited (exit status: 1)"})
        err(mid, "claude process exited during session/load")
    elif method == "session/new":
        ok(mid, {"sessionId": "new-native-1"})
    elif method == "session/prompt":
        err(mid, "claude process not running")
"#,
    )
    .unwrap();
    let mut profile = advisor_profile(&[]);
    profile.name = "fakewd".into();
    profile.commands = vec![vec!["python3".into(), script.display().to_string()]];
    d.agents.write().await.insert("fakewd".into(), profile);
    let mut tm = test_meta("s-wd");
    tm.agent = "fakewd".into();
    tm.state = "error".into();
    tm.native_session_id = Some("native-wd-1".into());
    tm.last_error = Some(proto::LastError {
        message: "claude process not running".into(),
        kind: "dead".into(),
        at: proto::now_iso(),
        count: 1,
        retry_at: None,
    });
    let sdir = crate::session::Session::create_dir(&d.root, &tm).unwrap();
    let s = crate::session::Session::open(sdir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-wd".into(), s.clone());

    // Mort initiale : spawn direct → les deux tentatives de
    // spawn_attempts voient la mort au load → agent_dead posé par
    // la notice, dead_respawn_req armée.
    let cmd = vec!["python3".to_string(), script.display().to_string()];
    let r = s
        .spawn_agent(
            &cmd,
            &Default::default(),
            Some("native-wd-1".into()),
            true,
            serde_json::json!([]),
            None,
            crate::session::SpawnHints::default(),
        )
        .await;
    assert!(r.is_err(), "spawn sur backend mort doit échouer");
    assert!(s.agent_dead(), "backend mort non marqué");
    assert!(
        s.take_dead_respawn_request(),
        "demande de respawn armée par la mort"
    );

    // watchdog_respawn(DeadBackend) : spawn retombe sur la mort →
    // la session doit RESTER error avec la demande ré-armée, pas
    // passer dead (sinon plus aucune reprise automatique).
    d.watchdog_respawn(&s, super::sessions::RespawnWhy::DeadBackend)
        .await;
    let m = s.meta_snapshot();
    assert_eq!(
        m.state, "error",
        "un respawn mort-né ne doit pas marquer la session dead"
    );
    assert_eq!(
        m.last_error.as_ref().map(|le| le.kind.as_str()),
        Some("dead")
    );
    assert!(s.agent_dead());
    assert!(
        s.take_dead_respawn_request(),
        "dead_respawn_req doit être ré-armée après l'échec"
    );

    // Deuxième tentative : même issue — la ladder continue.
    d.watchdog_respawn(&s, super::sessions::RespawnWhy::DeadBackend)
        .await;
    assert_eq!(s.meta_snapshot().state, "error");
    assert!(s.take_dead_respawn_request());

    // Troisième tentative : n=3 = DEAD_RESPAWN_MAX — encore
    // exécutée, même issue.
    d.watchdog_respawn(&s, super::sessions::RespawnWhy::DeadBackend)
        .await;
    assert_eq!(s.meta_snapshot().state, "error");
    assert!(s.take_dead_respawn_request());

    // Quatrième appel : n=4 > cap → gave_up, PAS de spawn, demande
    // non ré-armée ; état error conservé (reprise orchestrateur ou
    // manuelle toujours possible — pas de dead terminal).
    d.watchdog_respawn(&s, super::sessions::RespawnWhy::DeadBackend)
        .await;
    assert!(!s.take_dead_respawn_request(), "gave_up : plus de retry");
    assert_eq!(s.meta_snapshot().state, "error");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #480 review : `persist_agent_oauth_token` écrit le token en
/// `[agents.<id>.env]` de config.toml — section TOML correcte,
/// fichier sorti en 0600 même si l'original était 0644, profil
/// hot-appliqué.
#[tokio::test]
async fn persist_agent_oauth_token_env_0600() {
    let d = daemon_test("oauthtok").await;
    // Le profil doit vivre dans config.toml : persist_agent_oauth_
    // token recharge les profils avant de poser le token — un profil
    // inséré à la main dans la map serait écrasé par le reload.
    // Pire cas review #550 : le fichier est en 0644 (writer
    // concurrent) — le 0600 doit être forcé DANS la section
    // critique d'écriture (sur le contenu), pas sur l'ancien inode.
    let cfg = d.root.join("config.toml");
    std::fs::write(
        &cfg,
        "[agents.claudetok]\nname = \"claudetok\"\ncommand = [\"claude\"]\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    d.persist_agent_oauth_token("claudetok", "sk-ant-oat01-TOK".into())
        .await
        .unwrap();
    // Section [agents.claudetok.env] persistée, token présent.
    let toml = std::fs::read_to_string(d.root.join("config.toml")).unwrap();
    assert!(toml.contains("[agents.claudetok.env]"), "{toml}");
    assert!(toml.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{toml}");
    assert!(toml.contains("sk-ant-oat01-TOK"), "{toml}");
    // 0600 : le secret n'est pas lisible par les autres users.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d.root.join("config.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.toml mode {mode:o}");
    }
    // Hot-apply : la map vivante porte le token sans reload.
    let p = d.agents.read().await.get("claudetok").unwrap().clone();
    assert_eq!(
        p.env.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str),
        Some("sk-ant-oat01-TOK")
    );
}

/// #550 review : `persist_agent_oauth_token` et `h_agents_params_set`
/// tiennent `agents.write()` sur toute leur transaction (lecture →
/// persist → hot-apply) — deux écritures concurrentes sur le même
/// profil ne peuvent plus se croiser : dans les DEUX ordres le
/// résultat final contient le token ET l'édition (le second chemin
/// clone le profil déjà à jour).
#[tokio::test]
async fn persist_token_vs_params_set_no_lost_update() {
    let d = daemon_test("tokrace").await;
    // Profil déclaré dans config.toml : persist_agent_oauth_token
    // recharge les profils avant de poser le token — un profil
    // inséré à la main dans la map serait écrasé par le reload.
    std::fs::write(
        d.root.join("config.toml"),
        "[agents.claude]\nname = \"claude\"\ncommand = [\"claude\"]\n",
    )
    .unwrap();
    // h_agents_params_set travaille sur la map vivante sans reload :
    // peupler une première fois (persist_agent_oauth_token recharge
    // lui-même à chaque appel).
    d.reload_agent_profiles().await;
    for i in 0..10 {
        let token = format!("sk-ant-oat01-T{i:02}-PAD");
        let mut params = HashMap::new();
        params.insert("claude".to_string(), format!("claude,--flag{i}"));
        let (r1, r2) = tokio::join!(
            d.persist_agent_oauth_token("claude", token),
            d.h_agents_params_set(params),
        );
        r1.unwrap();
        r2.unwrap();
    }
    // config.toml : token présent (section env) — le secret n'a pas
    // été perdu par une réécriture concurrente.
    let toml = std::fs::read_to_string(d.root.join("config.toml")).unwrap();
    assert!(toml.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{toml}");
    assert!(toml.contains("sk-ant-oat01-T09"), "{toml}");
    // Map vivante : token + dernière commande éditée (le second
    // writer a relu le profil à jour, pas un clone périmé).
    let p = d.agents.read().await.get("claude").unwrap().clone();
    assert!(p.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
    assert_eq!(
        p.commands,
        vec![vec!["claude".to_string(), "--flag9".to_string()]]
    );
}

/// #505 : `caps` (catalogue modèles par profil) fait exploser la frame
/// unique de list_agents au-delà du cap. proto ≥ AGENT_CAPS → caps
/// hors liste, servis par `agent_caps` ; proto ≥ FRAME_CAP en dessous
/// → caps conservés si la frame tient, retirés sinon (saisie libre,
/// jamais d'erreur sèche) ; proto legacy → forme complète.
#[tokio::test]
#[allow(unused_assignments)] // le compteur `next_id` déborde après le dernier appel!
async fn list_agents_caps_split_and_degrade() {
    let d = daemon_test("agentcaps").await;
    // Deux profils dont les caps moissonnés totalisent > 60 Kio —
    // assez pour déborder le budget proto ≥ FRAME_CAP.
    std::fs::write(
        d.root.join("config.toml"),
        "[agents.t1]\nname = \"T1\"\ncommand = [\"sh\"]\n\n\
         [agents.t2]\nname = \"T2\"\ncommand = [\"sh\"]\n",
    )
    .unwrap();
    d.reload_agent_profiles().await;
    let big_caps = || proto::AgentCaps {
        updated_at: "2026-12-13T00:00:00Z".into(),
        models: (0..150)
            .map(|i| proto::ConfigOpt {
                value: format!("model-{i}-{}", "x".repeat(20)),
                name: format!("Model {i}"),
                description: "d".repeat(300),
            })
            .collect(),
        ..Default::default()
    };
    d.caps.set("t1", big_caps());
    d.caps.set("t2", big_caps());

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#ac505", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }
    let entry = |v: &Value, id: &str| {
        v["result"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == id)
            .unwrap_or_else(|| panic!("agent {id} absent: {v}"))
            .clone()
    };

    // proto legacy (absent) EN PREMIER : la 1re requête portant
    // `client` verrouille l'identité de la connexion — un appel sans
    // proto après un proto 5 hériterait du niveau conn (vrai legacy =
    // sa propre connexion). Plafond 8 Mio → forme complète avec caps.
    let (_, pl) = call!(r#""req":"list_agents""#);
    assert_eq!(pl["ok"], true, "{pl}");
    let e1 = entry(&pl, "t1");
    assert_eq!(e1["caps"]["models"].as_array().unwrap().len(), 150, "{e1}");

    // proto ≥ AGENT_CAPS : `caps` retiré d'office — la frame tient
    // toujours, le client les cherche via agent_caps.
    let (len5, p5) = call!(r#""req":"list_agents","client":{"kind":"t","proto":5}"#);
    assert_eq!(p5["ok"], true, "{p5}");
    assert!(len5 <= proto::MAX_FRAME_BYTES, "frame proto5 = {len5} o");
    let e1 = entry(&p5, "t1");
    assert!(e1.get("caps").is_none(), "caps doit être absent: {e1}");
    assert!(e1.get("extra_models").is_some(), "{e1}");

    // agent_caps : le détail revient par profil, borné par agent.
    let (lenc, pc) = call!(r#""req":"agent_caps","agent":"t1""#);
    assert_eq!(pc["ok"], true, "{pc}");
    assert_eq!(pc["result"]["agent"], "t1");
    assert_eq!(
        pc["result"]["caps"]["models"].as_array().unwrap().len(),
        150
    );
    assert!(lenc <= proto::MAX_FRAME_BYTES + 64, "agent_caps = {lenc} o");
    // Profil inconnu → erreur franche.
    let (_, pn) = call!(r#""req":"agent_caps","agent":"nope""#);
    assert_eq!(pn["ok"], false, "{pn}");
    assert!(
        pn["error"].as_str().unwrap_or("").contains("unknown agent"),
        "{pn}"
    );

    // proto ≥ FRAME_CAP < AGENT_CAPS : caps inline tant que la frame
    // tient… ici elle déborde (~100 Kio de caps) → dégradé : caps
    // retirés, ok:true — plus jamais l'erreur « response too large »
    // qui vidait le sélecteur d'agents (#505).
    let (len1, p1) = call!(r#""req":"list_agents","client":{"kind":"t","proto":3}"#);
    assert_eq!(p1["ok"], true, "{p1}");
    assert!(
        len1 <= proto::MAX_FRAME_BYTES + 64,
        "frame proto3 = {len1} o"
    );
    let e1 = entry(&p1, "t1");
    assert!(e1.get("caps").is_none(), "caps dégradé attendu: {e1}");
    assert_eq!(e1["name"], "T1");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// #505 revue : un SEUL `caps` peut dépasser le cap (catalogue
/// modèles + descriptions longues) — `agent_caps` borne à la source
/// par dégradations successives et marque `caps_bounded`, jamais
/// d'erreur « response too large » sur la RPC unitaire.
#[tokio::test]
#[allow(unused_assignments)] // le compteur `next_id` déborde après le dernier appel!
async fn agent_caps_bounded_single_profile() {
    let d = daemon_test("agentcapsbig").await;
    std::fs::write(
        d.root.join("config.toml"),
        "[agents.big]\nname = \"Big\"\ncommand = [\"sh\"]\n",
    )
    .unwrap();
    d.reload_agent_profiles().await;
    // ~800 Kio pour UN profil : descriptions de 500 car. × 1500
    // modèles — très au-delà du budget même après retrait des
    // descriptions, pour exercer le dépilement des catalogues.
    d.caps.set(
        "big",
        proto::AgentCaps {
            updated_at: "2026-12-13T00:00:00Z".into(),
            models: (0..1500)
                .map(|i| proto::ConfigOpt {
                    value: format!("model-{i}-{}", "x".repeat(30)),
                    name: format!("Model {i}"),
                    description: "d".repeat(500),
                })
                .collect(),
            ..Default::default()
        },
    );

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#ac505big", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    let (len, p) = call!(r#""req":"agent_caps","agent":"big""#);
    assert_eq!(p["ok"], true, "{p}");
    assert!(
        len <= proto::MAX_FRAME_BYTES + 64,
        "agent_caps = {len} o dépasse le cap"
    );
    assert_eq!(p["result"]["caps_bounded"], true, "{p}");
    let models = p["result"]["caps"]["models"]
        .as_array()
        .expect("models doit rester un tableau");
    // Préfixe préservé (on dépile en queue), descriptions retirées,
    // valeurs intactes — jamais de troncature d'id.
    assert!(
        !models.is_empty() && models.len() < 1500,
        "{}",
        models.len()
    );
    assert!(models[0]["value"].as_str().unwrap().starts_with("model-0-"));
    assert!(models[0].get("description").is_none(), "{:?}", models[0]);

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// `set_session_parent` (#513) : self-parent, parent inconnu et
/// cycle refusés ; les trois états (id / "" détachée / null repli)
/// sont persistés dans meta ; la suppression d'une session purge
/// les display_parent qui la citaient.
#[tokio::test]
async fn set_session_parent_guards_and_cleanup() {
    let d = daemon_test("sparent").await;
    for id in ["s-a", "s-b", "s-c"] {
        let dir = crate::session::Session::create_dir(&d.root, &test_meta(id)).unwrap();
        let s =
            crate::session::Session::open(dir, &d.compact, std::sync::Arc::clone(&d.caps)).unwrap();
        d.sessions.write().await.insert(id.into(), s);
    }

    // Self-parent et parent inconnu refusés.
    assert!(d
        .h_set_session_parent("s-a".into(), Some("s-a".into()))
        .await
        .is_err());
    assert!(d
        .h_set_session_parent("s-a".into(), Some("s-zz".into()))
        .await
        .is_err());

    // a→b, b→c valides ; c→a refermerait le cycle → refusé.
    d.h_set_session_parent("s-a".into(), Some("s-b".into()))
        .await
        .unwrap();
    d.h_set_session_parent("s-b".into(), Some("s-c".into()))
        .await
        .unwrap();
    assert!(d
        .h_set_session_parent("s-c".into(), Some("s-a".into()))
        .await
        .is_err());
    {
        let sessions = d.sessions.read().await;
        assert_eq!(
            sessions["s-a"].meta_snapshot().display_parent.as_deref(),
            Some("s-b")
        );
        assert_eq!(
            sessions["s-b"].meta_snapshot().display_parent.as_deref(),
            Some("s-c")
        );
    }

    // "" = détachée explicite, null = repli spawned_by.
    d.h_set_session_parent("s-a".into(), Some(String::new()))
        .await
        .unwrap();
    d.h_set_session_parent("s-b".into(), None).await.unwrap();
    {
        let sessions = d.sessions.read().await;
        assert_eq!(
            sessions["s-a"].meta_snapshot().display_parent.as_deref(),
            Some("")
        );
        assert_eq!(sessions["s-b"].meta_snapshot().display_parent, None);
    }

    // Re-crée le lien b→c puis supprime c : le display_parent de b
    // repasse à None (référence orpheline purgée).
    d.h_set_session_parent("s-b".into(), Some("s-c".into()))
        .await
        .unwrap();
    d.h_delete_session("s-c".into()).await.unwrap();
    {
        let sessions = d.sessions.read().await;
        assert_eq!(sessions["s-b"].meta_snapshot().display_parent, None);
    }
}

/// #523 : un commands_available/config_options hors budget (journal
/// d'avant la forme compacte) est servi en sysline de dénombrement
/// — la troncature générique détruirait la structure et le dernier
/// recours était `event_omitted`.
#[test]
fn cap_event_catalog_snapshot() {
    let dir = std::env::temp_dir().join(format!(
        "ac-capsnap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let budget = 32 * 1024;
    let cmds = proto::Event {
        seq: 8,
        ts: "t".into(),
        externalized: None,
        kind: proto::EventKind::CommandsAvailable {
            commands: vec![proto::CmdInfo::Full {
                name: "/x".into(),
                description: "d".repeat(200 * 1024),
                hint: String::new(),
            }],
        },
    };
    let out = super::sessions::cap_event(&dir, cmds, budget);
    match out.kind {
        proto::EventKind::System {
            code: Some(ref c),
            params: Some(ref p),
            ..
        } => {
            assert_eq!(c, "commands_snapshot");
            assert_eq!(p["commands"], 1);
        }
        ref k => panic!("expected commands_snapshot sysline, got {k:?}"),
    }
    assert!(serde_json::to_string(&out).unwrap().len() <= budget);
    let cfg = proto::Event {
        seq: 9,
        ts: "t".into(),
        externalized: None,
        kind: proto::EventKind::ConfigOptions {
            options: vec![proto::ConfigOption {
                id: "model".into(),
                category: "model".into(),
                current_value: "swe-2".into(),
                options: vec![proto::ConfigOpt {
                    value: "v".into(),
                    description: "d".repeat(200 * 1024),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
    };
    let out = super::sessions::cap_event(&dir, cfg, budget);
    match out.kind {
        proto::EventKind::System {
            code: Some(c),
            params: Some(p),
            ..
        } => {
            assert_eq!(c, "config_snapshot");
            assert_eq!(p["model"], "swe-2");
            assert_eq!(p["models"], 1);
        }
        ref k => panic!("expected config_snapshot sysline, got {k:?}"),
    }
    // currentValue agent-contrôlé géant : params.model est borné à la
    // source et le pipeline revérifie le budget — jamais de frame
    // hors cap via une sysline « compacte » (revue #588).
    let huge = proto::Event {
        seq: 10,
        ts: "t".into(),
        externalized: None,
        kind: proto::EventKind::ConfigOptions {
            options: vec![proto::ConfigOption {
                id: "model".into(),
                current_value: "m".repeat(500 * 1024),
                ..Default::default()
            }],
        },
    };
    let out = super::sessions::cap_event(&dir, huge, budget);
    assert!(
        serde_json::to_string(&out).unwrap().len() <= budget,
        "snapshot avec currentValue géant hors budget"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #528 : `agents_doctor` — diagnostic « pourquoi indisponible » :
/// dossiers fouillés, chaque binaire cherché avec son chemin résolu
/// ou null, raison structurée, commandes d'install du registre.
#[tokio::test]
#[allow(unused_assignments)] // le compteur `next_id` déborde après le dernier appel!
async fn agents_doctor_diagnostique_les_profils() {
    let d = daemon_test("agentsdoctor").await;
    std::fs::write(
        d.root.join("config.toml"),
        "[agents.ok]\nname = \"OK\"\ncommand = [\"sh\"]\n\n\
         [agents.missing]\nname = \"Missing\"\ncommand = [\"ac-no-such-bin-528\"]\n",
    )
    .unwrap();
    d.reload_agent_profiles().await;

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#ac528", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // Tous les profils : dirs non vide, une fiche par profil triée.
    let (_, p) = call!(r#""req":"agents_doctor""#);
    assert_eq!(p["ok"], true, "{p}");
    let r = &p["result"];
    assert!(r["dirs"].as_array().unwrap().len() > 3, "{r}");
    let profs = r["profiles"].as_array().unwrap();
    let ok = profs.iter().find(|x| x["id"] == "ok").expect("profil ok");
    assert_eq!(ok["available"], true, "{ok}");
    assert!(ok["commands"][0]["resolved"].is_string(), "{ok}");
    let missing = profs
        .iter()
        .find(|x| x["id"] == "missing")
        .expect("profil missing");
    assert_eq!(missing["available"], false, "{missing}");
    // Hors registre → command_missing, searched = argv[0] du profil.
    assert_eq!(missing["reason"], "command_missing", "{missing}");
    assert_eq!(
        missing["searched"],
        serde_json::json!(["ac-no-such-bin-528"])
    );
    assert_eq!(missing["commands"][0]["resolved"], Value::Null);

    // Filtre `agent` : une seule fiche ; inconnu → erreur franche.
    let (_, p1) = call!(r#""req":"agents_doctor","agent":"missing""#);
    assert_eq!(p1["ok"], true, "{p1}");
    assert_eq!(p1["result"]["profiles"].as_array().unwrap().len(), 1);
    let (_, p2) = call!(r#""req":"agents_doctor","agent":"nope""#);
    assert_eq!(p2["ok"], false, "{p2}");
    assert!(
        p2["error"].as_str().unwrap_or("").contains("unknown agent"),
        "{p2}"
    );

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

/// `session_notice` (#534) : sysline injectée au journal SANS toucher
/// au process ni à l'état — le seul canal de notification pour une
/// session "asleep" (quota-autopilot stop ; send/peer_send la
/// réveilleraient). Validation code/texte + event `system` code+params
/// relu via `events`.
#[tokio::test]
#[allow(unused_assignments)]
async fn session_notice_emits_sysline() {
    let d = daemon_test("notice").await;
    let mut m = test_meta("s-ntc");
    m.state = "asleep".into();
    let dir = crate::session::Session::create_dir(&d.root, &m).unwrap();
    let s = crate::session::Session::open(dir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-ntc".into(), s);

    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#notice", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let mut next_id = 1u64;
    macro_rules! call {
        ($body:expr) => {{
            let id = next_id;
            next_id += 1;
            rpc_call(&mut rd, &mut wr, &mut serve, id, $body).await
        }};
    }

    // Code/texte invalides → erreur, rien au journal.
    let (_, bad) =
        call!(r#""req":"session_notice","session":"s-ntc","code":"Bad Code!","text":"x""#);
    assert_eq!(bad["ok"], false, "{bad}");
    let (_, bad2) =
        call!(r#""req":"session_notice","session":"s-ntc","code":"ok_code","text":"   ""#);
    assert_eq!(bad2["ok"], false, "{bad2}");
    // Session inconnue → erreur.
    let (_, bad3) =
        call!(r#""req":"session_notice","session":"s-nope","code":"ok_code","text":"x""#);
    assert_eq!(bad3["ok"], false, "{bad3}");

    // Notice valide → ok, event `system` avec code + params au journal.
    let (_, ok) = call!(
        r#""req":"session_notice","session":"s-ntc","code":"quota_autopilot_stop","text":"quota 95% consumed — session put to sleep","params":{"consumed":95,"at":90,"window":"daily"}"#
    );
    assert_eq!(ok["ok"], true, "{ok}");

    let (_, ev) = call!(r#""req":"events","session":"s-ntc""#);
    assert_eq!(ev["ok"], true, "{ev}");
    let events = ev["result"]["events"].as_array().unwrap();
    let notice = events
        .iter()
        .find(|e| e["type"] == "system" && e["code"] == "quota_autopilot_stop")
        .unwrap_or_else(|| panic!("sysline absente: {events:?}"));
    assert_eq!(notice["params"]["consumed"], 95, "{notice}");
    assert_eq!(notice["params"]["window"], "daily", "{notice}");
    assert!(
        notice["text"].as_str().unwrap().contains("put to sleep"),
        "{notice}"
    );

    // La session est restée "asleep" — la notice ne l'a pas réveillée.
    let (_, info) = call!(r#""req":"session_info","session":"s-ntc""#);
    assert_eq!(info["result"]["meta"]["state"], "asleep", "{info}");

    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(5), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}

// --- Cap a2a `spawn_max_sessions` (#536) --------------------------------

/// Fixture JSON-RPC de l'agent ACP factice — initialize →
/// loadSession annoncé, session/new → « new-native-1 »,
/// session/load → écho, prompt → end_turn.
const FAKE_ACP_PY: &str = r#"import sys, json

def ok(mid, result):
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)

def err(mid, message):
    print(json.dumps({"jsonrpc": "2.0", "id": mid,
        "error": {"code": -32000, "message": message}}), flush=True)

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
        ok(mid, {"stopReason": "end_turn"})
"#;

/// Profil agent factice ACP minimal — même fixture JSON-RPC que
/// `resume_session_error_restart` : initialize → loadSession annoncé,
/// session/new → « new-native-1 », session/load → écho, prompt →
/// end_turn. `max_instances` reste 0 (illimité, via advisor_profile)
/// pour ne pas mélanger avec le cap de place par agent.
async fn install_fake_acp(d: &Arc<Daemon>, id: &str) {
    let dir = d.root.join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join(format!("{id}.py"));
    std::fs::write(&script, FAKE_ACP_PY).unwrap();
    let mut profile = advisor_profile(&[]);
    profile.name = id.into();
    profile.commands = vec![vec!["python3".into(), script.display().to_string()]];
    d.agents.write().await.insert(id.into(), profile);
}

/// Variante « devin » spawnable : `h_fork_session` exige "devin"
/// dans le binaire ET un spawn réel passe par le même wrapper
/// exécutable (shell → python3 fixture ACP). `max_instances`
/// configurable pour tester la place profil.
async fn install_fake_devin_acp(d: &Arc<Daemon>, max_instances: u32) {
    let dir = d.root.join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    let acp = dir.join("devin-acp.py");
    std::fs::write(&acp, FAKE_ACP_PY).unwrap();
    let wrap = dir.join("devin-fake");
    std::fs::write(
        &wrap,
        format!("#!/bin/sh\nexec python3 {} \"$@\"\n", acp.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut profile = advisor_profile(&[]);
    profile.name = "devin-fake".into();
    profile.commands = vec![vec![wrap.display().to_string()]];
    profile.max_instances = max_instances;
    d.agents.write().await.insert("devin-fake".into(), profile);
}

/// Session insérée dans la map avec l'état demandé — pour les
/// comptages du cap sans spawn réel (les états « asleep »/« dead »
/// sont préservés par Session::open, contrairement à « idle » que
/// reconcile_state repasserait en interrupted — non appelé ici de
/// toute façon hors Daemon::open).
async fn insert_meta_session(
    d: &Arc<Daemon>,
    id: &str,
    state: &str,
    spawned_by: Option<&str>,
) -> Arc<crate::session::Session> {
    insert_meta_session_agent(d, id, state, spawned_by, "fakecap").await
}

async fn insert_meta_session_agent(
    d: &Arc<Daemon>,
    id: &str,
    state: &str,
    spawned_by: Option<&str>,
    agent: &str,
) -> Arc<crate::session::Session> {
    let mut tm = test_meta(id);
    tm.agent = agent.into();
    tm.state = state.into();
    tm.spawned_by = spawned_by.map(str::to_string);
    // native_session_id factice : requis par resume_after_crash
    // (session/load) — sans lui la reprise sort tôt « rien à
    // recharger » et le test ne verrait jamais le cap.
    tm.native_session_id = Some(format!("native-{id}"));
    let sdir = crate::session::Session::create_dir(&d.root, &tm).unwrap();
    let s = crate::session::Session::open(sdir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert(id.into(), s.clone());
    s
}

/// Attend que la session atteigne l'état voulu (spawn fake ACP ≈
/// quelques centaines de ms, large marge pour CI chargée).
async fn wait_session_state(d: &Arc<Daemon>, sid: &str, want: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let st = d.get_session(sid).await.unwrap().meta_snapshot().state;
        if st == want {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{sid} state={st}, want {want}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Args de `h_peer_spawn` tous `None` — déstructurée puis seul
/// `agent` est injecté (`fakecap`) dans les tests du cap.
type PeerSpawnArgs = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn peer_spawn_args() -> PeerSpawnArgs {
    (None, None, None, None, None, None, None)
}

/// #536 : le cap ne compte que les sessions occupées — une fille
/// morte ne consomme plus de place, et à saturation une fille
/// endormie est récupérée (passée « dead », journal préservé) au
/// lieu d'un refus sec.
#[tokio::test]
async fn peer_spawn_cap_reclaims_asleep_and_ignores_dead() {
    let d = daemon_test("a2acap").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // Une fille morte ne compte plus dans le cap.
    let _dead = insert_meta_session(&d, "s-dead", "dead", Some("s-parent")).await;
    // Une fille endormie occupe une place — mais récupérable.
    let sleeper = insert_meta_session(&d, "s-sleep", "asleep", Some("s-parent")).await;
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .expect("spawn should reclaim the asleep daughter");
    let sid = r["session"].as_str().unwrap().to_string();
    // La victime est passée « dead » — pas de rm : son journal et
    // son contexte natif survivent, un message pair la ressuscite.
    assert_eq!(sleeper.meta_snapshot().state, "dead");
    // …et le spawn aboutit réellement (fake ACP → idle).
    wait_session_state(&d, &sid, "idle").await;
}

/// #536 : à cap atteint par une session VIVANTE (aucune endormie
/// récupérable), le refus cite la clé, le fichier, la valeur et la
/// procédure d'application ; la mort de la fille libère la place.
#[tokio::test]
async fn peer_spawn_cap_refusal_is_actionable_and_death_frees_slot() {
    let d = daemon_test("a2acap2").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // Première fille : spawn réel, deviendra vivante.
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let sid1 = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &sid1, "idle").await;
    // Cap atteint par la vivante : aucune endormie récupérable →
    // refus, message actionnable.
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let e = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("spawn_max_sessions=1"), "{msg}");
    assert!(msg.contains("[a2a]"), "{msg}");
    assert!(msg.contains("config.toml"), "{msg}");
    // La fille meurt → ne compte plus → le spawn repasse.
    d.h_kill_session(sid1.clone()).await.unwrap();
    wait_session_state(&d, &sid1, "dead").await;
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .expect("dead daughter frees the slot");
    wait_session_state(&d, r["session"].as_str().unwrap(), "idle").await;
}

/// #536 (review) : la résurrection d'une fille morte repasse par le
/// cap — sinon la récupération « dead » serait contournable. Cap=1 :
/// B vivante + A morte → respawn(A) refusé ; B meurt → respawn(A)
/// passe et A redevient vivante.
#[tokio::test]
async fn peer_spawn_cap_gates_dead_daughter_resurrection() {
    let d = daemon_test("a2acapres").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    async fn spawn_fakecap(d: &Arc<Daemon>) -> String {
        let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
        d.h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap()["session"]
            .as_str()
            .unwrap()
            .to_string()
    }
    // A spawnée puis tuée ; B prend sa place (cap=1 respecté).
    let a = spawn_fakecap(&d).await;
    wait_session_state(&d, &a, "idle").await;
    d.h_kill_session(a.clone()).await.unwrap();
    wait_session_state(&d, &a, "dead").await;
    let b = spawn_fakecap(&d).await;
    wait_session_state(&d, &b, "idle").await;
    // A morte ne compte plus, mais sa résurrection EST une nouvelle
    // occupation de place : refus tant que B vit.
    let sa = d.get_session(&a).await.unwrap();
    let e = d.respawn(&sa, true).await.unwrap_err();
    assert!(format!("{e:#}").contains("spawn_max_sessions=1"), "{e:#}");
    assert_eq!(sa.meta_snapshot().state, "dead");
    // B meurt → la place se libère → la résurrection passe.
    d.h_kill_session(b.clone()).await.unwrap();
    wait_session_state(&d, &b, "dead").await;
    d.respawn(&sa, true).await.expect("slot freed by B's death");
    wait_session_state(&d, &a, "idle").await;
}

/// #536 (review) : `/clear` sur une fille morte est un autre chemin
/// de résurrection — il passe par ensure_respawn_slots comme respawn.
/// Cap=1, B vivante → clear(A morte) refusé ; B meurt → clear passe
/// et A est relancée.
#[tokio::test]
async fn peer_spawn_cap_gates_clear_session() {
    let d = daemon_test("a2acapclear").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let a = insert_meta_session(&d, "s-a", "dead", Some("s-parent")).await;
    // B occupe la seule place (spawn réel → vivante).
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let b = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &b, "idle").await;
    // Clear de la fille morte = résurrection → refus tant que B vit.
    let e = d
        .h_clear_session(a.meta_snapshot().id.clone())
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("spawn_max_sessions=1"), "{e:#}");
    assert_eq!(a.meta_snapshot().state, "dead");
    // B meurt → la place se libère → le clear aboutit. Attente de
    // la mort effective : h_kill_session rend la main avant que le
    // reader n'ait consommé l'exit — is_alive() resterait vrai un
    // instant et le cap compterait encore B.
    d.h_kill_session(b.clone()).await.unwrap();
    wait_session_state(&d, &b, "dead").await;
    d.h_clear_session(a.meta_snapshot().id.clone())
        .await
        .expect("slot freed by B's death");
    wait_session_state(&d, &a.meta_snapshot().id, "idle").await;
}

/// #536 (review) : la reprise post-crash (`resume_after_crash`) d'une
/// fille interrompue passe par la même admission — cap=1 saturé par
/// B → refus silencieux (event Error, session inchangée) ; B meurt →
/// la reprise aboutit.
#[tokio::test]
async fn peer_spawn_cap_gates_auto_resume_after_crash() {
    let d = daemon_test("a2acapresume").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // Fille « interrompue » par le crash : ni vivante ni endormie →
    // hors décompte, mais sa reprise comptera.
    let a = insert_meta_session(&d, "s-a", "interrupted", Some("s-parent")).await;
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let b = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &b, "idle").await;
    // Reprise refusée par le cap : pas de spawn, état inchangé.
    d.resume_after_crash(&a.meta_snapshot().id).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!a.is_alive());
    assert_eq!(a.meta_snapshot().state, "interrupted");
    // Place libérée → la reprise passe et la fille revient.
    d.h_kill_session(b.clone()).await.unwrap();
    wait_session_state(&d, &b, "dead").await;
    d.resume_after_crash(&a.meta_snapshot().id).await;
    wait_session_state(&d, &a.meta_snapshot().id, "idle").await;
}

/// #536 (review) : une fille endormie sous waiter ac-wait vivant est
/// PROTÉGÉE — exclue des victimes (son ping de retour serait refusé
/// sur « dead »). Cap=1 → spawn refusé, l'endormie reste endormie.
#[tokio::test]
async fn peer_spawn_cap_excludes_acwait_waiter_from_victims() {
    let d = daemon_test("a2awaiter").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let w = insert_meta_session(&d, "s-waiter", "asleep", Some("s-parent")).await;
    // Waiter ac-wait vivant pour s-waiter : `.meta` (session, started
    // frais, timeout large) + `.pid` du process de test (vivant) —
    // pas de `.done`/`.cancel`. Répertoire réel ~/.local/state/ac-wait
    // (acwait_state_dir) ; sid de test → aucune session réelle
    // concernée, fichiers retirés en fin de test.
    let state_home = std::env::var("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap())
                .join(".local")
                .join("state")
        });
    let dir = state_home.join("ac-wait");
    std::fs::create_dir_all(&dir).unwrap();
    let base = dir.join(format!("testwait-{}-s-waiter", std::process::id()));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    std::fs::write(
        base.with_extension("meta"),
        format!("session=s-waiter\nstarted={now}\ntimeout=600\nname=test\n"),
    )
    .unwrap();
    std::fs::write(base.with_extension("pid"), std::process::id().to_string()).unwrap();
    // Cap atteint par l'endormie protégée : aucune victime
    // récupérable → refus, et la session reste endormie.
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let e = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("spawn_max_sessions=1"), "{e:#}");
    assert_eq!(w.meta_snapshot().state, "asleep");
    let _ = std::fs::remove_file(base.with_extension("meta"));
    let _ = std::fs::remove_file(base.with_extension("pid"));
}

/// #536 (review) : l'admission est TOUT-OU-RIEN — un peer_spawn
/// refusé APRÈS le plan a2a (place profil saturée, cwd invalide)
/// ne doit pas avoir tué la fille endormie récupérable : phase plan
/// sans mutation, commit seulement si tout passe.
#[tokio::test]
async fn peer_spawn_refused_keeps_asleep_victim() {
    let d = daemon_test("a2aatomic").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    // Place profil saturée et NON récupérable : max_instances=1,
    // une session fakecap « spawning » (vivante, pas idle) occupe
    // la place — aucune inactive à endormir → refus à coup sûr.
    d.agents
        .write()
        .await
        .get_mut("fakecap")
        .unwrap()
        .max_instances = 1;
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let victim = insert_meta_session(&d, "s-victim", "asleep", Some("s-parent")).await;
    let blocker = insert_meta_session(&d, "s-blocker", "idle", None).await;
    blocker.mark_spawning();
    // Cap a2a atteint par la victime récupérable, mais place profil
    // refusée → AUCUN commit : la fille reste endormie.
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let e = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("instance limit"), "{e:#}");
    assert_eq!(victim.meta_snapshot().state, "asleep");

    // Variante cwd : place profil redevenue disponible, mais un cwd
    // inexistant doit être refusé AVANT l'admission — la victime
    // endormie n'est toujours pas touchée.
    d.agents
        .write()
        .await
        .get_mut("fakecap")
        .unwrap()
        .max_instances = 0;
    blocker.mark_dead();
    let (agent, _cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let e = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            Some("/nonexistent-dir-536".into()),
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("nonexistent-dir-536"), "{e:#}");
    assert_eq!(victim.meta_snapshot().state, "asleep");
}

/// #536 (review) : le réveil pair (`spawn_wake` → wake_begin →
/// respawn) ne doit PAS contourner le cap — `waking` armé avant
/// l'admission ne prouve pas que la place est déjà détenue. Cap=1,
/// B vivante, A morte : la relance de A est refusée, A reste morte.
#[tokio::test]
async fn peer_spawn_cap_gates_wake_of_dead_daughter() {
    let d = daemon_test("a2awake").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // A : fille morte — hors décompte, mais sa résurrection doit
    // passer par le cap.
    let a = insert_meta_session(&d, "s-a", "dead", Some("s-parent")).await;
    // B : seule place du cap, occupée par une fille vivante.
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let b = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &b, "idle").await;
    // Chemin de réveil RÉEL : wake_begin arme `waking` AVANT
    // respawn — is_waking ne doit ni valoir « déjà comptée » (cap
    // contourné) ni entrer dans le décompte de son propre plan
    // (auto-refus à place libre).
    d.spawn_wake(&a, "s-a");
    // Laisse wake_begin s'armer puis attend la fin du réveil
    // (wake_done relâche le flag), avec une grâce large : sur le
    // code buggé la résurrection passerait par spawn_agent (fake
    // ACP ≈ quelques centaines de ms) et deviendrait visible.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while a.is_waking() {
        assert!(
            std::time::Instant::now() < deadline,
            "wake of dead daughter never finished"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!a.is_alive());
    assert_eq!(a.meta_snapshot().state, "dead");
}

/// #536 (review) : le symétrique du refus — cap=2, B vivante (1/2),
/// A morte réveillée par le VRAI chemin pair : `waking` armé ne doit
/// pas la compter dans son propre plan (sinon 2/2 → auto-refus et
/// possible sacrifice d'une endormie à place libre). La
/// résurrection aboutit, A redevient idle.
#[tokio::test]
async fn peer_spawn_cap_wake_dead_daughter_with_free_slot() {
    let d = daemon_test("a2awakeok").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 2,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let a = insert_meta_session(&d, "s-a", "dead", Some("s-parent")).await;
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let b = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &b, "idle").await;
    // Une place libre (1/2) : la résurrection de A doit passer.
    d.spawn_wake(&a, "s-a");
    wait_session_state(&d, "s-a", "idle").await;
    assert!(a.is_alive());
}

/// #536 (review) : un profil agent retiré par hot-reload ne doit pas
/// laisser le cap a2a commiter sa récupération — l'admission refuse
/// « unknown agent » en phase PLAN, avant tout mark_dead : la fille
/// endormie récupérable survit au respawn refusé.
#[tokio::test]
async fn peer_spawn_cap_unknown_agent_preserves_victim() {
    let d = daemon_test("a2aunknown").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let victim = insert_meta_session(&d, "s-victim", "asleep", Some("s-parent")).await;
    let a = insert_meta_session(&d, "s-a", "dead", Some("s-parent")).await;
    // Le profil disparaît (hot-reload simulé) pendant que les
    // sessions vivent.
    d.agents.write().await.remove("fakecap");
    let e = d.respawn(&a, true).await.unwrap_err();
    assert!(format!("{e:#}").contains("unknown agent"), "{e:#}");
    assert_eq!(a.meta_snapshot().state, "dead");
    assert_eq!(victim.meta_snapshot().state, "asleep");
}

/// #536 (review) : `/clear` d'une fille VIVANTE ne doit pas ouvrir
/// de trou dans le décompte — slot_lock couvre toute la fenêtre
/// kill → spawn et mark_spawning recompte avant le lâcher : un
/// peer_spawn concurrent est refusé (cap=1), la place reste détenue.
#[tokio::test]
async fn peer_spawn_cap_clear_keeps_slot_during_respawn() {
    let d = daemon_test("a2aclear").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // A : fille vivante occupant la seule place du cap.
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let a = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &a, "idle").await;
    // Clear en tâche de fond : pendant la fenêtre kill → respawn,
    // A doit rester comptée — le spawn concurrent est refusé.
    let d2 = Arc::clone(&d);
    let aid = a.clone();
    let clear = tokio::spawn(async move { d2.h_clear_session(aid).await });
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let e = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("spawn_max_sessions=1"), "{e:#}");
    // Le clear lui-même aboutit : A revient idle, toujours seule
    // place comptée.
    clear.await.unwrap().expect("clear completes");
    wait_session_state(&d, &a, "idle").await;
}

/// #536 : `spawn_max_sessions = 0` interdit le spawn — le message ne
/// suggère pas d'« augmenter » mais de porter la valeur > 0.
#[tokio::test]
async fn peer_spawn_cap_zero_disables_with_clear_message() {
    let d = daemon_test("a2acap0").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 0,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let e = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains("spawn_max_sessions = 0"), "{msg}");
    assert!(msg.contains("config.toml"), "{msg}");
    assert!(msg.contains("> 0"), "{msg}");
}

/// #536 : la section `[a2a]` de config.toml est rechargée à chaud par
/// `reload_agent_profiles` (même estampille que `[agents.*]`) —
/// section retirée → défauts, table mal typée → config conservée.
#[tokio::test]
async fn a2a_section_hot_reloads_with_config_stamp() {
    let d = daemon_test("a2areload").await;
    let cfg = d.root.join("config.toml");
    std::fs::write(&cfg, "[a2a]\nspawn_max_sessions = 7\nspawn_per_min = 3\n").unwrap();
    d.reload_agent_profiles().await;
    {
        let a = d.a2a.read().unwrap();
        assert_eq!(a.spawn_max_sessions, 7);
        assert_eq!(a.spawn_per_min, 3);
        assert!(a.enabled);
    }
    // Table mal typée → la config chargée est conservée.
    std::fs::write(&cfg, "a2a = 5\n").unwrap();
    d.reload_agent_profiles().await;
    assert_eq!(d.a2a.read().unwrap().spawn_max_sessions, 7);
    // Section retirée → retour aux défauts (comme au boot).
    std::fs::write(&cfg, "# plus de section a2a\n").unwrap();
    d.reload_agent_profiles().await;
    assert_eq!(
        d.a2a.read().unwrap().spawn_max_sessions,
        super::A2aCfg::default().spawn_max_sessions
    );
}

/// #536 (review) : le commit a2a n'est pas destructeur — si des
/// candidates deviennent inéligibles entre plan et commit (ici
/// simulé par un mark_spawning sur l'une d'elles), le compte reste
/// saturé → refus AVEC rollback : les victimes déjà tuées reviennent
/// « asleep », aucune endormie n'est perdue pour rien.
#[tokio::test]
async fn peer_spawn_cap_commit_rollback_restores_victims() {
    let d = daemon_test("a2acaprb").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // Deux filles endormies comptées (cap=1 → saturé, need=2).
    let a = insert_meta_session(&d, "s-a", "asleep", Some("s-parent")).await;
    let b = insert_meta_session(&d, "s-b", "asleep", Some("s-parent")).await;
    // section critique réelle : slot_lock tenu comme en admission.
    let guard = d.slot_lock.lock().await;
    let (max, victims) = d.a2a_spawn_plan(None).await.unwrap();
    assert_eq!(victims.len(), 2, "les deux endormies sont des victimes");
    // Entre plan et commit, B est reprise (spawn en vol) : elle
    // devient inéligible au sacrifice — A seule serait tuée et le
    // compte resterait saturé (B toujours comptée via son état).
    b.mark_spawning();
    let r = d.a2a_commit_reclaim(max, victims).await;
    drop(guard);
    assert!(r.is_err(), "cap toujours saturé → refus attendu");
    // Rollback : A restaurée endormie — pas de meurtres partiels.
    assert_eq!(a.meta_snapshot().state, "asleep");
    assert_eq!(b.meta_snapshot().state, "asleep");
}

/// Profil « devin » factice pour les tests de fork : `h_fork_session`
/// exige un binaire contenant "devin" — jamais exécuté dans ces
/// tests (refus cap avant le TUI, ou ENOENT immédiat après).
async fn install_fake_devin(d: &Arc<Daemon>) {
    let mut profile = advisor_profile(&[]);
    profile.name = "devin-fake".into();
    profile.commands = vec![vec!["devin-fake".into()]];
    d.agents.write().await.insert("devin-fake".into(), profile);
}

/// #536 (review) : forker une fille endormie à cap saturé ne doit
/// PAS choisir la source elle-même comme victime — la source est
/// exclue du lot : à cap=1 le fork est refusé proprement et la
/// source reste « asleep » (pas de dégradation silencieuse en
/// « dead », qui n'est pas réveillable par un simple envoi).
#[tokio::test]
async fn peer_spawn_cap_fork_asleep_source_refuses_at_saturated_cap() {
    let d = daemon_test("a2afork1").await;
    install_fake_devin(&d).await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let src =
        insert_meta_session_agent(&d, "s-src", "asleep", Some("s-parent"), "devin-fake").await;
    let e = d.h_fork_session("s-src".into()).await.unwrap_err();
    assert!(format!("{e:#}").contains("spawn_max_sessions=1"), "{e:#}");
    // Source intacte : toujours endormie, pas sacrifiée.
    assert_eq!(src.meta_snapshot().state, "asleep");
}

/// #536 (review) : même scénario à cap=2 avec une AUTRE endormie
/// récupérable — c'est elle la victime, jamais la source du fork.
/// Le TUI échoue ensuite (binaire factice inexistant) : le fork
/// retourne une erreur, mais la source reste « asleep » et la
/// victime « dead » — le sacrifice était justifié par le cap.
#[tokio::test]
async fn peer_spawn_cap_fork_asleep_source_sacrifices_other_victim() {
    let d = daemon_test("a2afork2").await;
    install_fake_devin(&d).await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 2,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    let src =
        insert_meta_session_agent(&d, "s-src", "asleep", Some("s-parent"), "devin-fake").await;
    let victim =
        insert_meta_session_agent(&d, "s-vic", "asleep", Some("s-parent"), "devin-fake").await;
    // Admission OK (victime = s-vic), puis échec TUI attendu :
    // « devin-fake » n'existe pas — erreur fork, pas erreur cap.
    let e = d.h_fork_session("s-src".into()).await.unwrap_err();
    assert!(!format!("{e:#}").contains("spawn_max_sessions"), "{e:#}");
    assert_eq!(src.meta_snapshot().state, "asleep", "source préservée");
    assert_eq!(victim.meta_snapshot().state, "dead", "victime récupérée");
}

/// #536 (review) : le fork ne doit pas sacrifier sa source non plus
/// sur la place PROFIL — `max_instances = 1`, source idle seule du
/// profil : l'ancienne sélection l'endormait pour libérer la place,
/// puis la restaurait après le TUI → source + fille vivaient à 2
/// instances pour un plafond de 1. Désormais la source est exclue
/// des victims : le fork est refusé proprement, la source reste
/// « idle » (ni endormie ni tuée).
#[tokio::test]
async fn peer_spawn_cap_fork_at_max_instances_refuses_and_preserves_source() {
    let d = daemon_test("a2aforkmi").await;
    install_fake_devin_acp(&d, 1).await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 20,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // Source : fille a2a vivante, SEULE instance du profil (max=1).
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("devin-fake".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let src = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &src, "idle").await;
    // Fork refusé : pas de victime hors source → « instance limit »,
    // avant tout kill/TUI — la source reste idle.
    let e = d.h_fork_session(src.clone()).await.unwrap_err();
    assert!(format!("{e:#}").contains("instance limit"), "{e:#}");
    assert_eq!(
        d.get_session(&src).await.unwrap().meta_snapshot().state,
        "idle"
    );
}

/// #536 (review) : `watchdog_respawn` passe par l'admission
/// COMPLÈTE — un backend mort (`agent_dead` → `is_alive()` faux)
/// sort du décompte `max_instances` : sa place peut être reprise
/// entre-temps. Avec `max_instances = 1` et B ayant pris la place,
/// le respawn DeadBackend d'A doit endormir B (victime éligible)
/// pour faire place — jamais deux instances vivantes.
#[tokio::test]
async fn watchdog_respawn_admits_agent_slot() {
    let d = daemon_test("a2awdslot").await;
    let dir = std::env::temp_dir().join(format!("ac-a2awdslot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Backend qui ne meurt QUE pour session/load « native-dead » :
    // A meurt à coup sûr, B (session/new) vit — même profil.
    let script = dir.join("fake-wdslot.py");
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
        if sid == "native-dead":
            update(sid, {"sessionUpdate": "agent_process_exited",
                         "message": "backend died"})
            err(mid, "process exited during session/load")
        else:
            ok(mid, {"sessionId": sid})
    elif method == "session/new":
        ok(mid, {"sessionId": "new-native-1"})
    elif method == "session/prompt":
        ok(mid, {"stopReason": "end_turn"})
"#,
    )
    .unwrap();
    let mut profile = advisor_profile(&[]);
    profile.name = "fakewdslot".into();
    profile.commands = vec![vec!["python3".into(), script.display().to_string()]];
    profile.max_instances = 1;
    d.agents.write().await.insert("fakewdslot".into(), profile);
    let cmd = vec!["python3".to_string(), script.display().to_string()];
    let spawn = |s: &Arc<crate::session::Session>, native: Option<String>| {
        let cmd = cmd.clone();
        let s = Arc::clone(s);
        async move {
            s.spawn_agent(
                &cmd,
                &Default::default(),
                native,
                true,
                serde_json::json!([]),
                None,
                crate::session::SpawnHints::default(),
            )
            .await
        }
    };
    // A : backend mort — spawn session/load « native-dead » échoue
    // avec notice agent_process_exited → agent_dead posé.
    let mut tm = test_meta("s-wda");
    tm.agent = "fakewdslot".into();
    tm.state = "error".into();
    tm.spawned_by = Some("s-parent".into());
    tm.native_session_id = Some("native-dead".into());
    tm.last_error = Some(proto::LastError {
        message: "process exited".into(),
        kind: "dead".into(),
        at: proto::now_iso(),
        count: 1,
        retry_at: None,
    });
    let sdir = crate::session::Session::create_dir(&d.root, &tm).unwrap();
    let a = crate::session::Session::open(sdir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-wda".into(), a.clone());
    assert!(spawn(&a, Some("native-dead".into())).await.is_err());
    assert!(a.agent_dead());
    assert!(a.take_dead_respawn_request());
    // B : session SAINE du même profil (session/new → idle) —
    // occupe la seule place max_instances.
    let mut tb = test_meta("s-wdb");
    tb.agent = "fakewdslot".into();
    tb.state = "idle".into();
    tb.native_session_id = Some("native-b".into());
    let bdir = crate::session::Session::create_dir(&d.root, &tb).unwrap();
    let b = crate::session::Session::open(bdir, &d.compact, Arc::clone(&d.caps)).unwrap();
    d.sessions.write().await.insert("s-wdb".into(), b.clone());
    spawn(&b, None).await.expect("B spawn");
    wait_session_state(&d, "s-wdb", "idle").await;
    assert!(b.is_alive());
    // Watchdog DeadBackend sur A : l'admission profil doit endormir
    // B (seule victime idle éligible) — A retente son load et
    // retombe en error, JAMAIS deux instances vivantes.
    d.watchdog_respawn(&a, super::sessions::RespawnWhy::DeadBackend)
        .await;
    assert_eq!(
        b.meta_snapshot().state,
        "asleep",
        "B doit être endormie par l'admission profil"
    );
    assert_eq!(a.meta_snapshot().state, "error");
    assert!(a.agent_dead());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #536 (review) : un `resume --fresh` REFUSÉ par le cap ne doit
/// laisser aucune mutation latente — `force_new_context` n'est armé
/// qu'après l'admission. Sinon la reprise normale suivante
/// repartirait en session/new et perdrait le contexte natif.
#[tokio::test]
async fn peer_spawn_cap_refused_fresh_keeps_native_context() {
    let d = daemon_test("a2afresh").await;
    install_fake_acp(&d, "fakecap").await;
    *d.a2a.write().unwrap() = super::A2aCfg {
        spawn_max_sessions: 1,
        ..Default::default()
    };
    let _parent = insert_meta_session(&d, "s-parent", "idle", None).await;
    // B : fille VIVANTE occupant la seule place du cap — non
    // récupérable (idle, pas endormie).
    let (agent, cwd, title, model, mode, prompt, group) = peer_spawn_args();
    let r = d
        .h_peer_spawn(
            "s-parent".into(),
            agent.or(Some("fakecap".into())),
            cwd,
            title,
            model,
            mode,
            prompt,
            group,
        )
        .await
        .unwrap();
    let b = r["session"].as_str().unwrap().to_string();
    wait_session_state(&d, &b, "idle").await;
    // A : fille MORTE (hors décompte) — sa résurrection a besoin
    // d'une place que B occupe sans victime éligible → refus.
    let a = insert_meta_session(&d, "s-fresh-a", "dead", Some("s-parent")).await;
    let e = d
        .h_resume_session("s-fresh-a".into(), None, true)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("spawn_max_sessions=1"), "{e:#}");
    assert_eq!(a.meta_snapshot().state, "dead");
    // Cap libéré (hot-reload) : la reprise NORMALE doit repartir
    // en session/load sur le MÊME contexte natif — pas de
    // session/new « new-native-1 ».
    d.a2a.write().unwrap().spawn_max_sessions = 2;
    d.h_resume_session("s-fresh-a".into(), None, false)
        .await
        .unwrap();
    wait_session_state(&d, "s-fresh-a", "idle").await;
    assert_eq!(
        a.meta_snapshot().native_session_id.as_deref(),
        Some("native-s-fresh-a"),
        "le flag force_new_context ne doit pas survivre au refus"
    );
}

/// Métriques par connexion (#567) : une connexion saturée par le
/// replay d'un `subscribe` est visible dans `daemon_status.conns`
/// (file lo garnie, session souscrite, frames écrites en retard)
/// pendant qu'une seconde connexion reste saine ; à la fermeture de
/// la première, son entrée disparaît — aucune fuite de structure.
#[tokio::test]
async fn conn_stats_replay_sature_puis_menage() {
    let d = daemon_test("connstats").await;
    // Session factice en base : meta + journal écrits à la main,
    // insérée dans la map — aucun agent à spawner.
    let s = insert_meta_session(&d, "s-connstats", "idle", None).await;
    // ~400 events ≈ 60-100 Kio de pushes : bien au-delà du buffer
    // duplex de la conn A — le writer se bloque sur flush et la file
    // lo se garnit (borne 8 Mio non atteinte).
    for i in 0..400u64 {
        s.emit(proto::EventKind::sys(
            "connstats_probe",
            serde_json::json!({"i": i}),
            format!("probe {i}"),
        ));
    }

    // Conn A « saturée » : on ne lit JAMAIS ses réponses — le buffer
    // sortant (8 Kio) se remplit et la file lo gonfle.
    let (client_a, server_a) = tokio::io::duplex(8 * 1024);
    let serve_a = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server_a, "test#sat", None, super::conn_meta())
                .await
        })
    };
    let (_rd_a, mut wr_a) = tokio::io::split(client_a);
    wr_a.write_all(
        b"{\"id\":1,\"req\":\"subscribe\",\"session\":\"s-connstats\",\"after_seq\":0}\n",
    )
    .await
    .unwrap();
    wr_a.flush().await.unwrap();

    // Conn B « saine » : ses daemon_status servent de sonde.
    let (client_b, server_b) = tokio::io::duplex(64 * 1024);
    let mut serve_b = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server_b, "test#ok", None, super::conn_meta())
                .await
        })
    };
    let (rd_b, mut wr_b) = tokio::io::split(client_b);
    let mut rd_b = BufReader::new(rd_b);

    // Poll : la conn saturée doit apparaître avec file lo garnie et
    // session souscrite — pendant que B reste lisible.
    let mut next_id = 1u64;
    let mut sat = None;
    for _ in 0..100 {
        let id = next_id;
        next_id += 1;
        let (_len, v) = rpc_call(
            &mut rd_b,
            &mut wr_b,
            &mut serve_b,
            id,
            "\"req\":\"daemon_status\"",
        )
        .await;
        let conns = v["result"]["conns"]["entries"].as_array().unwrap();
        if let Some(e) = conns.iter().find(|e| e["peer"] == "test#sat") {
            let lo = &e["lo"];
            if lo["queued_bytes"].as_u64().unwrap_or(0) > 0
                && e["subscribed"].as_str() == Some("s-connstats")
            {
                sat = Some(e.clone());
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let sat = sat.expect("conn saturée jamais visible dans daemon_status.conns");
    // Les deux voies sont comptées séparément : la réponse subscribe
    // est passée par hi, le replay par lo.
    assert!(sat["hi"]["frames_written"].as_u64().unwrap() >= 1, "{sat}");
    assert!(sat["lo"]["bytes_enq"].as_u64().unwrap() > 0, "{sat}");
    assert!(sat["lo"]["frames_enq"].as_u64().unwrap() > 0, "{sat}");
    assert_eq!(sat["subscribes"].as_u64().unwrap(), 1, "{sat}");
    // B, elle, ne montre aucune file garnie — la métrique distingue
    // bien la conn malade de la saine.
    let (_len, v) = rpc_call(
        &mut rd_b,
        &mut wr_b,
        &mut serve_b,
        next_id,
        "\"req\":\"daemon_status\"",
    )
    .await;
    next_id += 1;
    let ok = v["result"]["conns"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["peer"] == "test#ok")
        .expect("conn saine absente de daemon_status.conns")
        .clone();
    assert_eq!(ok["lo"]["queued_bytes"].as_u64().unwrap(), 0, "{ok}");

    // Fermeture de la conn saturée : l'entrée est retirée du registre
    // (garde Drop de serve_conn) — pas de fuite.
    drop(wr_a);
    drop(_rd_a);
    tokio::time::timeout(std::time::Duration::from_secs(10), serve_a)
        .await
        .expect("serve_conn A stuck")
        .expect("serve_conn A task")
        .unwrap();
    let (_len, v) = rpc_call(
        &mut rd_b,
        &mut wr_b,
        &mut serve_b,
        next_id,
        "\"req\":\"daemon_status\"",
    )
    .await;
    let conns = v["result"]["conns"]["entries"].as_array().unwrap();
    assert!(
        !conns.iter().any(|e| e["peer"] == "test#sat"),
        "entrée résiduelle après fermeture: {conns:?}"
    );
    assert_eq!(conns.len(), 1, "{conns:?}");

    drop(wr_b);
    drop(rd_b);
    tokio::time::timeout(std::time::Duration::from_secs(10), serve_b)
        .await
        .expect("serve_conn B stuck")
        .expect("serve_conn B task")
        .unwrap();
}

/// `daemon_status.conns` est borné par construction (revue #629) :
/// un registre plein de connexions factices ne doit jamais faire
/// dépasser la frame au cap strict — `total`/`omitted` rapportent le
/// volume réel, `entries` reste ≤ CONN_SNAPSHOT_MAX.
#[tokio::test]
async fn conn_stats_snapshot_borne() {
    let d = daemon_test("connstats-bound").await;
    // 300 connexions factices — très au-delà du pic plausible, et
    // assez pour exploser le cap de frame sans la borne.
    {
        let mut reg = d.conns.lock().unwrap();
        for i in 0..300u64 {
            reg.insert(
                1000 + i,
                Arc::new(super::connstats::ConnStats::new(
                    1000 + i,
                    &format!("fake#{i}"),
                    super::conn_meta(),
                )),
            );
        }
    }
    let (client, server) = tokio::io::duplex(4 * 1024 * 1024);
    let mut serve = {
        let d = Arc::clone(&d);
        tokio::spawn(async move {
            d.serve_conn(server, "unix#bound", None, super::conn_meta())
                .await
        })
    };
    let (rd, mut wr) = tokio::io::split(client);
    let mut rd = BufReader::new(rd);
    let (len, v) = rpc_call(&mut rd, &mut wr, &mut serve, 1, "\"req\":\"daemon_status\"").await;
    // La réponse ENTIÈRE tient sous le cap strict — daemon_status
    // reste servi même avec des centaines de connexions.
    assert!(
        len < proto::MAX_FRAME_BYTES,
        "daemon_status = {len} o ≥ cap {}",
        proto::MAX_FRAME_BYTES
    );
    let conns = &v["result"]["conns"];
    let entries = conns["entries"].as_array().unwrap();
    assert_eq!(conns["total"].as_u64().unwrap(), 301, "{conns}");
    assert_eq!(
        conns["omitted"].as_u64().unwrap(),
        301 - entries.len() as u64
    );
    assert!(
        entries.len() <= super::connstats::CONN_SNAPSHOT_MAX,
        "{}",
        entries.len()
    );
    // Le tri par backlog : les factices (file vide) passent après la
    // vraie conn si celle-ci a du trafic — ici toutes à 0, l'ordre
    // exact n'est pas garanti, seul le bornage compte.
    drop(wr);
    drop(rd);
    tokio::time::timeout(std::time::Duration::from_secs(10), serve)
        .await
        .expect("serve_conn stuck")
        .expect("serve_conn task")
        .unwrap();
}
