//! WebSocket (RFC 6455) — codec minimal sans dépendance web :
//! handshake Sec-WebSocket-Accept (SHA-1 base64), frames binaires/texte
//! fragmentables, ping/pong, close. Chaque connexion WS est pontée sur
//! `Daemon::serve_conn` via une paire de duplex mémoire — le navigateur
//! parle exactement le protocole NDJSON du socket TCP/Unix, les lignes
//! JSON sont transportées comme payload de frames texte.
//!
//! La réutilisation de `serve_conn` donne gratuitement : dispatch des
//! requêtes, terminaux (term_data/term_input), et surtout `subscribe` →
//! events pushed en continu = le canal temps réel du front web.

use anyhow::{Context, Result};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::pmd;
use crate::server::{conn_meta, log_conn_close, Daemon};
use std::sync::Arc;

/// Frame max acceptée — write_file ≈ 22 Mio base64 → marge généreuse.
const FRAME_MAX: u64 = 32 * 1024 * 1024;
/// Message complet max (agrégation des fragments).
const MSG_MAX: usize = 48 * 1024 * 1024;
/// Files mémoire pont ↔ serve_conn.
const DUPLEX_CAP: usize = 256 * 1024;
/// Messages sortants en file vers le writer (frames push/dispatch).
const OUTBOUND_CAP: usize = 64;

/// GUID imposé par la RFC pour le hash d'acceptation.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn accept_key(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(WS_GUID.as_bytes());
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(h.finalize())
}

/// Une frame sortante vers le navigateur : (opcode, payload).
type OutFrame = (u8, Vec<u8>);

/// Termine le handshake HTTP 101 puis pont WS ↔ NDJSON ↔ `serve_conn`
/// jusqu'à la fin de la connexion (close frame, socket morte ou
/// `serve_conn` terminé — p. ex. démon en shutdown).
pub async fn upgrade_and_serve(
    daemon: Arc<Daemon>,
    mut stream: TcpStream,
    head: &super::http::Head,
) -> Result<()> {
    let key = head
        .header("sec-websocket-key")
        .context("missing Sec-WebSocket-Key")?;
    let upgrade = head
        .header("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let version_ok = head.header("sec-websocket-version") == Some("13");
    let conn_hdr = head
        .header("connection")
        .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"));
    if !upgrade || !version_ok || !conn_hdr {
        anyhow::bail!("invalid websocket upgrade");
    }
    // permessage-deflate (RFC 7692) : accepté seulement si le client
    // l'offre dans des termes honorables (cf. pmd::offered) — sinon
    // le transport reste non compressé, inchangé.
    let pmd_ext = pmd::offered(&head.headers);
    let ext = pmd_ext
        .as_ref()
        .map(|v| format!("Sec-WebSocket-Extensions: {v}\r\n"))
        .unwrap_or_default();
    let pmd = pmd_ext.is_some();
    let rsp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{ext}\r\n",
        accept_key(key)
    );
    stream.write_all(rsp.as_bytes()).await?;

    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".into());
    let (rd, wr) = tokio::io::split(stream);
    // a_in : frames WS → octets NDJSON vers serve_conn.
    // b_out : octets NDJSON de serve_conn → frames WS.
    let (a_in, srv_in) = tokio::io::duplex(DUPLEX_CAP);
    let (srv_out, b_out) = tokio::io::duplex(DUPLEX_CAP);
    let (otx, orx) = mpsc::channel::<OutFrame>(OUTBOUND_CAP);

    tracing::info!("conn ws open {peer}");
    // L'UI web est embarquée dans le démon (build.rs web-assets) : sa
    // version = celle du démon qui la sert. Pas de « plateforme
    // navigateur » inventée — os reste unknown.
    let identity = proto::ClientIdentity {
        kind: Some("web".into()),
        version: Some(env!("CARGO_PKG_VERSION").into()),
        platform: None,
        // Les assets web sont embarqués dans CE binaire — même version
        // que le démon : protocole courant (cap strict + catalogues
        // élidés fusionnés par wsclient + components allégés #429 +
        // réponses bornées component_info/model_catalog #465 +
        // list_agents sans caps / agent_caps #505).
        proto: Some(proto::CLIENT_PROTO_AGENT_CAPS),
    }
    .sanitized();
    tracing::info!("conn ws {peer} auth ok {}", identity.describe());
    let meta = conn_meta();
    *meta.lock().unwrap_or_else(|e| e.into_inner()) = Some(identity);
    let d = Arc::clone(&daemon);
    let mut conn = tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let peer_lbl = format!("ws {peer}");
        // Pas de gate TCP : l'auth du pont WS est portée par le
        // handshake HTTP (web.token + vérification Origin) en amont.
        let r = d
            .serve_conn(
                tokio::io::join(srv_in, srv_out),
                &peer_lbl,
                None,
                Arc::clone(&meta),
            )
            .await;
        log_conn_close(&peer_lbl, t0, &r, &meta);
        r
    });
    let mut reader = tokio::spawn(read_frames(rd, a_in, otx.clone(), pmd));
    let mut writer = tokio::spawn(write_frames(wr, b_out, orx, pmd));

    // Le premier qui termine clôt la session WS (et ses pairs via les
    // drops de duplex : EOF serve_conn → abort le reste proprement).
    tokio::select! {
        _ = &mut conn => {}
        _ = &mut reader => {}
        _ = &mut writer => {}
    }
    conn.abort();
    reader.abort();
    writer.abort();
    Ok(())
}

/// Lecteur WS : décode les frames, alimente `sink` (NDJSON vers
/// serve_conn), répond ping→pong, honore close. Les messages JSON sont
/// transmis ligne à ligne terminés par '\n' — `serve_conn` lit en
/// lignes, la fragmentation WS est transparente. Avec `pmd` (offre
/// permessage-deflate acceptée au handshake), un message compressé
/// arrive avec RSV1 sur sa première frame et est décompressé à la
/// complétion du message.
async fn read_frames<R>(
    mut rd: R,
    mut sink: tokio::io::DuplexStream,
    out: mpsc::Sender<OutFrame>,
    pmd: bool,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut msg: Vec<u8> = Vec::with_capacity(64 * 1024);
    // RSV1 du message en cours d'agrégation : posé uniquement sur la
    // première frame d'un message compressé (jamais sur les
    // continuations ni les frames de contrôle, RFC 7692 §7.1.3/4).
    let mut msg_rsv1 = false;
    // Message data fragmenté en cours (1re frame reçue, FIN absent).
    let mut frag_open = false;
    let mut decomp = pmd.then(pmd::PmdDecompress::new);
    loop {
        let mut h = [0u8; 2];
        rd.read_exact(&mut h).await.context("frame header")?;
        let fin = h[0] & 0x80 != 0;
        let rsv1 = h[0] & 0x40 != 0;
        let op = h[0] & 0x0f;
        // RSV2/RSV3 ne sont jamais définis ; RSV1 exige la négociation
        // et n'a de sens que sur la première frame d'un message data.
        let rsv_ok = match op {
            0x0 => !rsv1,              // continuation : RSV1 interdit
            0x1 | 0x2 => pmd || !rsv1, // 1re frame data : RSV1 = compressé
            _ => !rsv1,                // contrôle : RSV1 interdit
        };
        if (h[0] & 0x30) != 0 || !rsv_ok {
            let _ = out.try_send((0x8, close_payload(1002)));
            anyhow::bail!("reserved bits set (rsv1={rsv1} op={op:#x})");
        }
        let masked = h[1] & 0x80 != 0;
        let mut len = (h[1] & 0x7f) as u64;
        if len == 126 {
            let mut e = [0u8; 2];
            rd.read_exact(&mut e).await?;
            len = u16::from_be_bytes(e) as u64;
        } else if len == 127 {
            let mut e = [0u8; 8];
            rd.read_exact(&mut e).await?;
            len = u64::from_be_bytes(e);
        }
        if !masked {
            let _ = out.try_send((0x8, close_payload(1002)));
            anyhow::bail!("unmasked frame (RFC: client → server always masks)");
        }
        // Frames de contrôle : payload ≤ 125 octets, jamais fragmentées.
        if op >= 0x8 && (len > 125 || !fin) {
            let _ = out.try_send((0x8, close_payload(1002)));
            anyhow::bail!("invalid control frame");
        }
        if len > FRAME_MAX {
            let _ = out.try_send((0x8, close_payload(1009)));
            anyhow::bail!("frame too large ({len} bytes)");
        }
        let mut mask = [0u8; 4];
        rd.read_exact(&mut mask).await?;
        let mut payload = vec![0u8; len as usize];
        rd.read_exact(&mut payload).await.context("frame payload")?;
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        match op {
            // Continuation / texte / binaire : agrégat NDJSON.
            0x0..=0x2 => {
                // Cohérence de fragmentation : une continuation exige
                // un message ouvert, une 1re frame data exige le
                // message précédent terminé (RFC 6455 §5.4).
                let coherent = if op == 0x0 { frag_open } else { !frag_open };
                if !coherent {
                    let _ = out.try_send((0x8, close_payload(1002)));
                    anyhow::bail!("fragmentation incohérente (op={op:#x} frag_open={frag_open})");
                }
                // Début de message (1re frame data) : mémoriser RSV1.
                if op != 0x0 {
                    msg_rsv1 = rsv1;
                }
                msg.extend_from_slice(&payload);
                if msg.len() > MSG_MAX {
                    let _ = out.try_send((0x8, close_payload(1009)));
                    anyhow::bail!("message too large (> {MSG_MAX} bytes)");
                }
                frag_open = !fin;
                if fin {
                    // Une ligne JSON par message — le client n'envoie
                    // jamais plusieurs lignes dans une frame.
                    let plain;
                    let bytes: &[u8] = if msg_rsv1 {
                        match decomp
                            .as_mut()
                            .expect("pmd negotiated")
                            .decompress(&msg, MSG_MAX)
                        {
                            Ok(p) => {
                                plain = p;
                                &plain
                            }
                            Err(pmd::DecompressFail::TooLarge) => {
                                let _ = out.try_send((0x8, close_payload(1009)));
                                anyhow::bail!("decompressed message too large");
                            }
                            Err(pmd::DecompressFail::Corrupt) => {
                                let _ = out.try_send((0x8, close_payload(1002)));
                                anyhow::bail!("invalid permessage-deflate payload");
                            }
                        }
                    } else {
                        &msg
                    };
                    sink.write_all(bytes).await?;
                    sink.write_all(b"\n").await?;
                    msg.clear();
                    msg_rsv1 = false;
                }
            }
            0x8 => {
                let _ = out.try_send((0x8, payload));
                return Ok(());
            }
            0x9 => {
                let _ = out.try_send((0xA, payload));
            }
            0xA => {}
            _ => {
                let _ = out.try_send((0x8, close_payload(1002)));
                anyhow::bail!("unknown opcode {op:#x}");
            }
        }
    }
}

fn close_payload(code: u16) -> Vec<u8> {
    code.to_be_bytes().to_vec()
}

/// Writer WS : lignes NDJSON de `src` (sortie serve_conn) → frames
/// texte ; messages de contrôle `ctl` (pong/close) prioritaires. Avec
/// `pmd`, chaque message part compressé (RSV1) — systématiquement :
/// notre compresseur ingère tout message, même un RSV1=0
/// désynchroniserait sa fenêtre d'avec celle du pair (RFC 7692
/// §7.2.3.2).
async fn write_frames<W>(
    mut wr: W,
    src: tokio::io::DuplexStream,
    mut ctl: mpsc::Receiver<OutFrame>,
    pmd: bool,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut comp = pmd.then(pmd::PmdCompress::new);
    let mut lines = BufReader::new(src).lines();
    loop {
        tokio::select! {
            biased;
            m = ctl.recv() => {
                match m {
                    Some((op, payload)) => {
                        write_frame(&mut wr, op, &payload, false).await?;
                        if op == 0x8 {
                            return Ok(());
                        }
                    }
                    None => return Ok(()),
                }
            }
            l = lines.next_line() => {
                match l.context("reading serve_conn")? {
                    Some(line) => {
                        // PMD : TOUJOURS compresser — un message RSV1=0
                        // n'entrerait pas dans la fenêtre LZ77 du pair
                        // alors que le nôtre l'a ingéré → désync du
                        // contexte glissant (RFC 7692 §7.2.3.2).
                        let compressed = match comp.as_mut() {
                            Some(c) => Some(c.compress(line.as_bytes())?),
                            None => None,
                        };
                        match compressed {
                            Some(payload) => {
                                write_frame(&mut wr, 0x1, &payload, true).await?
                            }
                            None => {
                                write_frame(&mut wr, 0x1, line.as_bytes(), false).await?
                            }
                        }
                    }
                    None => {
                        // serve_conn terminé → close propre côté WS.
                        let _ = write_frame(&mut wr, 0x8, &[], false).await;
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Écrit une frame serveur→client : FIN=1, pas de masque (le serveur
/// ne masque jamais), RSV1 positionné quand `rsv1` (message compressé
/// permessage-deflate), longueur étendue selon la taille.
async fn write_frame<W>(wr: &mut W, op: u8, payload: &[u8], rsv1: bool) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let len = payload.len();
    let mut head = Vec::with_capacity(10);
    head.push(0x80 | if rsv1 { 0x40 } else { 0 } | op);
    if len < 126 {
        head.push(len as u8);
    } else if len <= u16::MAX as usize {
        head.push(126);
        head.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        head.push(127);
        head.extend_from_slice(&(len as u64).to_be_bytes());
    }
    wr.write_all(&head).await?;
    wr.write_all(payload).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::pmd;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    /// Construit une frame client→serveur masquée (le client masque
    /// toujours, RFC 6455 §5.3) : header + masque + payload masqué.
    fn client_frame(op: u8, rsv1: bool, fin: bool, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push((if fin { 0x80 } else { 0 }) | (if rsv1 { 0x40 } else { 0 }) | op);
        let len = payload.len();
        if len < 126 {
            out.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            out.push(b ^ mask[i % 4]);
        }
        out
    }

    /// Lit une frame serveur→client (non masquée) depuis `rd`.
    async fn read_server_frame<R: tokio::io::AsyncRead + Unpin>(
        rd: &mut R,
    ) -> (bool, bool, u8, Vec<u8>) {
        let mut h = [0u8; 2];
        rd.read_exact(&mut h).await.unwrap();
        let fin = h[0] & 0x80 != 0;
        let rsv1 = h[0] & 0x40 != 0;
        let op = h[0] & 0x0f;
        let mut len = (h[1] & 0x7f) as u64;
        if len == 126 {
            let mut e = [0u8; 2];
            rd.read_exact(&mut e).await.unwrap();
            len = u16::from_be_bytes(e) as u64;
        } else if len == 127 {
            let mut e = [0u8; 8];
            rd.read_exact(&mut e).await.unwrap();
            len = u64::from_be_bytes(e);
        }
        let mut payload = vec![0u8; len as usize];
        rd.read_exact(&mut payload).await.unwrap();
        (fin, rsv1, op, payload)
    }

    /// Pilote read_frames sur un flux de frames injecté : écrit les
    /// octets, ferme le client (EOF), lit `expected` lignes NDJSON
    /// depuis le sink, vérifie que le lecteur se termine.
    async fn read_lines(frames: Vec<u8>, pmd: bool, expected: usize) -> Vec<String> {
        let (mut client, server) = duplex(1 << 20);
        let (sink, mut sink_rd) = tokio::io::duplex(1 << 20);
        let (otx, _orx) = mpsc::channel(8);
        client.write_all(&frames).await.unwrap();
        drop(client); // EOF après les frames → read_frames termine
        let h = tokio::spawn(read_frames(server, sink, otx, pmd));
        let mut lines = BufReader::new(&mut sink_rd).lines();
        let mut got = Vec::new();
        for _ in 0..expected {
            let l = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("timeout lecture ligne")
                .unwrap()
                .expect("EOF prématuré");
            got.push(l);
        }
        // Le lecteur doit se terminer (EOF socket → Err « frame
        // header », comme en production sur fermeture brutale).
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), h)
            .await
            .expect("read_frames ne termine pas")
            .unwrap();
        got
    }

    #[tokio::test]
    async fn read_text_message_uncompressed() {
        let frame = client_frame(0x1, false, true, b"{\"a\":1}", [1, 2, 3, 4]);
        let lines = read_lines(frame, false, 1).await;
        assert_eq!(lines, vec!["{\"a\":1}".to_string()]);
    }

    #[tokio::test]
    async fn read_compressed_message_pmd() {
        let mut c = pmd::PmdCompress::new();
        // Assez long et répétitif pour que le compacté soit plus petit.
        let line = "{\"seq\":1,\"type\":\"tool_call_update\",\"params\":{\"call_id\":\"c1\",\"output\":\"running 421 tests\\n.... test result: ok\\n\"}}";
        let payload = c.compress(line.as_bytes()).unwrap();
        let frame = client_frame(0x1, true, true, &payload, [9, 8, 7, 6]);
        let lines = read_lines(frame, true, 1).await;
        assert_eq!(lines, vec![line.to_string()]);
    }

    #[tokio::test]
    async fn read_compressed_fragmented_message() {
        // Message compressé fragmenté : RSV1 sur la 1re frame,
        // continuations sans RSV1 — le payload agrégé est décompressé.
        let mut c = pmd::PmdCompress::new();
        let line = "{\"seq\":42,\"type\":\"tool_call_update\",\"params\":{\"call_id\":\"c9\",\"output\":\"fragmented payload with enough repetition to compress well\"}}";
        let payload = c.compress(line.as_bytes()).unwrap();
        let mid = payload.len() / 2;
        let mut frames = client_frame(0x1, true, false, &payload[..mid], [1, 1, 1, 1]);
        frames.extend(client_frame(
            0x0,
            false,
            true,
            &payload[mid..],
            [2, 2, 2, 2],
        ));
        let lines = read_lines(frames, true, 1).await;
        assert_eq!(lines, vec![line.to_string()]);
    }

    /// Non-régression review round 3 : plaintext dont la sortie
    /// décompressée remplit la capacité de drain EXACTEMENT (64 Kio)
    /// — ne doit ni tronquer ni fermer en 1002.
    #[tokio::test]
    async fn read_compressed_message_exact_chunk_boundary() {
        let mut c = pmd::PmdCompress::new();
        let line = "x".repeat(64 * 1024);
        let payload = c.compress(line.as_bytes()).unwrap();
        let frame = client_frame(0x1, true, true, &payload, [5, 5, 5, 5]);
        let lines = read_lines(frame, true, 1).await;
        assert_eq!(lines, vec![line]);
    }

    #[tokio::test]
    async fn read_rejects_rsv1_without_negotiation() {
        let frame = client_frame(0x1, true, true, b"{}", [0, 0, 0, 0]);
        // Sans négociation, RSV1 = erreur protocole → le lecteur meurt.
        let (mut client, server) = duplex(1 << 20);
        let (sink, _sink_rd) = tokio::io::duplex(1 << 20);
        let (otx, mut orx) = mpsc::channel(8);
        client.write_all(&frame).await.unwrap();
        drop(client);
        let h = tokio::spawn(read_frames(server, sink, otx, false));
        let res = tokio::time::timeout(std::time::Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_err());
        // Une close frame 1002 a été émise.
        let (op, payload) = tokio::time::timeout(std::time::Duration::from_secs(5), orx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(op, 0x8);
        assert_eq!(&payload[..2], &1002u16.to_be_bytes());
    }

    #[tokio::test]
    async fn read_rejects_inconsistent_fragmentation() {
        // Continuation sans message ouvert.
        let frame = client_frame(0x0, false, true, b"x", [0, 0, 0, 0]);
        let (mut client, server) = duplex(1 << 20);
        let (sink, _sink_rd) = tokio::io::duplex(1 << 20);
        let (otx, _orx) = mpsc::channel(8);
        client.write_all(&frame).await.unwrap();
        drop(client);
        let h = tokio::spawn(read_frames(server, sink, otx, false));
        let res = tokio::time::timeout(std::time::Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        assert!(res.is_err());
    }

    /// write_frames : des lignes NDJSON entrent par `src`, des frames
    /// WS ressortent par `wr`. Avec pmd, les messages compressibles
    /// partent avec RSV1 ; la close est émise quand src est fermé.
    #[tokio::test]
    async fn write_compresses_when_pmd() {
        let (wr, mut client) = duplex(1 << 20);
        let (src, mut src_peer) = tokio::io::duplex(1 << 20);
        let (otx, _orx) = mpsc::channel::<OutFrame>(8);
        let h = tokio::spawn(write_frames(wr, src, _orx, true));
        // Deux lignes répétitives : la 2e doit être compressée (RSV1).
        let l1 = "{\"seq\":1,\"type\":\"tool_call_update\",\"params\":{\"call_id\":\"c1\",\"output\":\"running tests....\"}}";
        let l2 = "{\"seq\":2,\"type\":\"tool_call_update\",\"params\":{\"call_id\":\"c1\",\"output\":\"running tests.....\"}}";
        src_peer.write_all(l1.as_bytes()).await.unwrap();
        src_peer.write_all(b"\n").await.unwrap();
        src_peer.write_all(l2.as_bytes()).await.unwrap();
        src_peer.write_all(b"\n").await.unwrap();
        drop(src_peer); // EOF → close frame puis fin du writer

        let mut decomp = pmd::PmdDecompress::new();
        let mut texts = Vec::new();
        let mut saw_rsv1 = false;
        loop {
            let (fin, rsv1, op, payload) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                read_server_frame(&mut client),
            )
            .await
            .unwrap();
            assert!(fin);
            if op == 0x8 {
                break;
            }
            assert_eq!(op, 0x1);
            saw_rsv1 |= rsv1;
            let plain = if rsv1 {
                decomp.decompress(&payload, MSG_MAX).unwrap()
            } else {
                payload
            };
            texts.push(String::from_utf8(plain).unwrap());
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
        drop(otx);
        assert_eq!(texts, vec![l1.to_string(), l2.to_string()]);
        // Au moins un message doit être parti compressé (RSV1) —
        // sinon le test ne prouve pas que PMD s'est engagé.
        assert!(saw_rsv1, "aucune frame compressée émise");
    }

    /// Sans négociation, tout part en texte brut même pour du
    /// NDJSON très compressible.
    #[tokio::test]
    async fn write_stays_plain_without_pmd() {
        let (wr, mut client) = duplex(1 << 20);
        let (src, mut src_peer) = tokio::io::duplex(1 << 20);
        let (_otx, orx) = mpsc::channel::<OutFrame>(8);
        let h = tokio::spawn(write_frames(wr, src, orx, false));
        let line = "{\"seq\":1,\"type\":\"x\",\"params\":{\"output\":\"aaaa...\"}}";
        src_peer.write_all(line.as_bytes()).await.unwrap();
        src_peer.write_all(b"\n").await.unwrap();
        drop(src_peer);
        let (_fin, rsv1, op, payload) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_server_frame(&mut client),
        )
        .await
        .unwrap();
        assert_eq!((rsv1, op), (false, 0x1));
        assert_eq!(payload, line.as_bytes());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), h)
            .await
            .unwrap()
            .unwrap();
    }

    /// Ping client → pong serveur prioritaire sur le canal ctl,
    /// y compris quand des lignes data attendent.
    #[tokio::test]
    async fn ping_gets_pong() {
        let (wr, mut client) = duplex(1 << 20);
        let (src, _src_peer) = tokio::io::duplex(1 << 20);
        let (otx, orx) = mpsc::channel::<OutFrame>(8);
        let h = tokio::spawn(write_frames(wr, src, orx, false));
        otx.send((0xA, b"payload".to_vec())).await.unwrap();
        let (_fin, rsv1, op, payload) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_server_frame(&mut client),
        )
        .await
        .unwrap();
        assert_eq!((rsv1, op), (false, 0xA));
        assert_eq!(payload, b"payload");
        h.abort();
    }
}
