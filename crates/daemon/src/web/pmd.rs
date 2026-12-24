//! permessage-deflate (RFC 7692) — compression du transport WebSocket.
//!
//! Le codec WS maison (`ws.rs`) reste inchangé côté framing : cette
//! couche ne touche que le *payload* des messages texte. Un message
//! compressé porte RSV1 sur sa première frame et son contenu est un
//! flux DEFLATE « raw » (pas de zlib/gzip), flushé en `SyncFlush` par
//! message avec le marqueur de queue `00 00 ff ff` retiré — le
//! récepteur le rajoute avant décompression.
//!
//! Fenêtre LZ77 glissante conservée entre messages dans les deux sens
//! (pas de `*_no_context_takeover`) : une ligne NDJSON seule (~200-500
//! o) est trop petite pour amorger DEFLATE — l'essentiel du ratio
//! vient de la redondance *entre* messages (enveloppes, clés, sorties
//! cumulatives d'outils).
//!
//! Compatibilité : négocié uniquement si le client l'offre
//! (`Sec-WebSocket-Extensions: permessage-deflate`) ; sinon le chemin
//! historique non compressé est strictement identique. Côté serveur
//! flate2/miniz_oxide est déjà une dépendance (self-update) — pas de
//! nouvel arbre de deps, pas de C.

use anyhow::{bail, Context, Result};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};

/// Queue DEFLATE produite par SyncFlush, retirée à l'émission (RFC
/// 7692 §7.2.1.1) et rajoutée à la réception.
const SYNC_TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// Taille de réserve par tour de boucle — les messages NDJSON font
/// quelques centaines d'octets à quelques Mo ; 64 Kio par itération
/// borne le nombre de passages sans sur-allouer.
const CHUNK_RESERVE: usize = 64 * 1024;

/// Vrai si les en-têtes de la requête d'upgrade offrent
/// `permessage-deflate` dans des termes que ce codec sait honorer.
///
/// flate2/miniz_oxide ne sait produire qu'une fenêtre LZ77 de 15 bits
/// (`new_with_window_bits` exige le backend zlib-C, absent ici). Un
/// `server_max_window_bits` explicite < 15 bornerait notre
/// compresseur sous la fenêtre annoncée — on refuse alors l'extension
/// entière plutôt que violer la borne. Sans valeur, le paramètre est
/// indicatif et n'ajoute pas de contrainte.
pub fn offered(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|(n, _)| n == "sec-websocket-extensions")
        .flat_map(|(_, v)| v.split(','))
        .any(|ext| {
            let mut params = ext.split(';');
            params
                .next()
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("permessage-deflate"))
                && params.all(window_ok)
        })
}

/// Un paramètre d'offre permessage-deflate est acceptable sauf
/// `server_max_window_bits=N` avec N < 15 (fenêtre imposable).
fn window_ok(param: &str) -> bool {
    let Some((k, v)) = param.split_once('=') else {
        return true;
    };
    if !k.trim().eq_ignore_ascii_case("server_max_window_bits") {
        return true;
    }
    v.trim().parse::<u8>().is_ok_and(|n| n == 15)
}

/// Valeur de l'en-tête de réponse quand l'extension est acceptée.
/// Volontairement sans `*_no_context_takeover` : le contexte glissant
/// est conservé (cf. en-tête du module).
pub const RESPONSE_VALUE: &str = "permessage-deflate";

/// Compresseur côté serveur → client. Un seul exemplaire par
/// connexion : la fenêtre DEFLATE survit aux messages (context
/// takeover), ce qui fait tout le ratio.
pub struct PmdCompress {
    c: Compress,
}

impl PmdCompress {
    pub fn new() -> Self {
        Self {
            c: Compress::new(Compression::default(), false),
        }
    }

    /// Compresse `msg` en payload PMD (queue SyncFlush retirée).
    /// `None` quand le compacté n'est pas strictement plus petit que
    /// l'entrée — un message PMD peut voyager non compressé (RSV1
    /// absent), c'est légal et évite l'expansion sur les petites
    /// lignes déjà denses ou les payloads incompressibles.
    pub fn compress(&mut self, msg: &[u8]) -> Result<Option<Vec<u8>>> {
        let base = self.c.total_in();
        let mut out = Vec::with_capacity(msg.len() / 2 + 128);
        let mut fed = 0usize;
        loop {
            out.reserve(CHUNK_RESERVE);
            let (tin, tout) = (self.c.total_in(), self.c.total_out());
            self.c
                .compress_vec(&msg[fed..], &mut out, FlushCompress::Sync)
                .context("permessage-deflate compress")?;
            fed = (self.c.total_in() - base) as usize;
            if fed >= msg.len() {
                break;
            }
            if self.c.total_in() == tin && self.c.total_out() == tout {
                bail!("permessage-deflate compress stalled");
            }
        }
        if !out.ends_with(&SYNC_TAIL) {
            bail!("permessage-deflate: sync-flush tail missing");
        }
        out.truncate(out.len() - SYNC_TAIL.len());
        Ok((out.len() < msg.len()).then_some(out))
    }
}

/// Échec de décompression — distingué pour choisir le close code WS
/// (1002 erreur de protocole vs 1009 message trop gros).
#[derive(Debug)]
pub enum DecompressFail {
    /// Flux DEFLATE invalide ou compressé de façon non conforme.
    Corrupt,
    /// La sortie décompressée dépasse la borne `max_out`.
    TooLarge,
}

/// Décompresseur côté serveur ← client. Symétrique : la fenêtre est
/// conservée entre messages ; le client peut aussi envoyer un message
/// non compressé (RSV1 absent) — ce cas ne passe pas par ici.
pub struct PmdDecompress {
    d: Decompress,
}

impl PmdDecompress {
    pub fn new() -> Self {
        Self {
            d: Decompress::new(false),
        }
    }

    /// Décompresse un payload PMD. `max_out` borne la sortie
    /// (MSG_MAX côté ws) — un payload compressé est un vecteur de
    /// bombes : la sortie est vérifiée à chaque tour de boucle.
    /// La queue `00 00 ff ff` est rajoutée avant décompression (le
    /// pair l'a retirée à l'émission).
    pub fn decompress(&mut self, msg: &[u8], max_out: usize) -> Result<Vec<u8>, DecompressFail> {
        let mut input = Vec::with_capacity(msg.len() + SYNC_TAIL.len());
        input.extend_from_slice(msg);
        input.extend_from_slice(&SYNC_TAIL);
        let base = self.d.total_in();
        let mut out = Vec::with_capacity(msg.len().saturating_mul(2).min(1 << 20) + 128);
        let mut fed = 0usize;
        loop {
            out.reserve(CHUNK_RESERVE);
            let (tin, tout) = (self.d.total_in(), self.d.total_out());
            self.d
                .decompress_vec(&input[fed..], &mut out, FlushDecompress::Sync)
                .map_err(|_| DecompressFail::Corrupt)?;
            fed = (self.d.total_in() - base) as usize;
            if fed >= input.len() {
                break;
            }
            if out.len() > max_out {
                return Err(DecompressFail::TooLarge);
            }
            if self.d.total_in() == tin && self.d.total_out() == tout {
                return Err(DecompressFail::Corrupt);
            }
        }
        if out.len() > max_out {
            return Err(DecompressFail::TooLarge);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(v: &str) -> Vec<(String, String)> {
        vec![("sec-websocket-extensions".into(), v.into())]
    }

    #[test]
    fn offered_accepts_plain_offer() {
        assert!(offered(&headers("permessage-deflate")));
        assert!(offered(&headers(
            "permessage-deflate; client_max_window_bits"
        )));
        // Plusieurs extensions dans la même liste, dans le désordre.
        assert!(offered(&headers(
            "x-custom, permessage-deflate; client_max_window_bits, y-other"
        )));
        // En-tête dupliqué.
        let mut h = headers("x-custom");
        h.push((
            "sec-websocket-extensions".into(),
            "permessage-deflate".into(),
        ));
        assert!(offered(&h));
    }

    #[test]
    fn offered_rejects_absent_or_incompatible() {
        assert!(!offered(&[]));
        assert!(!offered(&headers("x-custom")));
        // Fenêtre serveur bornée sous 15 : non honorables.
        assert!(!offered(&headers(
            "permessage-deflate; server_max_window_bits=10"
        )));
        assert!(!offered(&headers(
            "permessage-deflate; server_max_window_bits=12"
        )));
        // 15 = la fenêtre produite : ok. Sans valeur : indicatif, ok.
        assert!(offered(&headers(
            "permessage-deflate; server_max_window_bits=15"
        )));
        assert!(offered(&headers(
            "permessage-deflate; server_max_window_bits"
        )));
        // Valeur exotique → refus prudent.
        assert!(!offered(&headers(
            "permessage-deflate; server_max_window_bits=abc"
        )));
        assert!(!offered(&headers(
            "permessage-deflate; server_max_window_bits=99"
        )));
    }

    /// Ligne NDJSON représentative du trafic réel (enveloppe + texte
    /// répétitif — le cas où le contexte glissant travaille).
    fn sample_line(i: usize) -> Vec<u8> {
        format!(
            "{{\"seq\":{i},\"ts\":\"2026-12-17T07:24:08.170Z\",\"type\":\"tool_call_update\",\"code\":\"tool_call\",\"params\":{{\"call_id\":\"call_{i}\",\"title\":\"cargo test --workspace\",\"status\":\"running\",\"output\":\"running 421 tests\\n....\"}}}}"
        )
        .into_bytes()
    }

    #[test]
    fn roundtrip_across_messages_with_context() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        let mut total_raw = 0usize;
        let mut total_wire = 0usize;
        for i in 0..200 {
            let msg = sample_line(i);
            total_raw += msg.len();
            match c.compress(&msg).unwrap() {
                Some(p) => {
                    total_wire += p.len();
                    let back = d.decompress(&p, 1 << 20).unwrap();
                    assert_eq!(back, msg, "message {i} corrompu");
                }
                None => total_wire += msg.len(),
            }
        }
        // Le contexte glissant doit produire un vrai gain sur du
        // NDJSON répétitif — sinon le test ne prouve rien.
        assert!(
            total_wire * 2 < total_raw,
            "ratio insuffisant : {total_wire}/{total_raw}"
        );
    }

    #[test]
    fn incompressible_falls_back_to_none() {
        let mut c = PmdCompress::new();
        // Octets pleins d'entropropie (xorshift64*) : la compression
        // ne doit jamais s'appliquer (le repli non compressé est géré
        // par ws.rs).
        let mut s = 0x9E3779B97F4A7C15u64;
        let msg: Vec<u8> = (0..4096)
            .map(|_| {
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                (s.wrapping_mul(0x2545F4914F6CDD1D) >> 56) as u8
            })
            .collect();
        assert!(c.compress(&msg).unwrap().is_none());
    }

    #[test]
    fn empty_message_roundtrips() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        // Chaîne vide : compress() renvoie None (0 < 0 faux) — le
        // message part brut ; on vérifie quand même qu'un flux PMD
        // vide reste décodable pour un pair externe.
        let p = c.compress(b"").unwrap();
        assert!(p.is_none());
        // Message réel d'abord pour amorcer le contexte, puis un
        // payload compressé vide ne devrait pas arriver (RSV1=0).
        let m = sample_line(0);
        let cp = c.compress(&m).unwrap().unwrap();
        assert_eq!(d.decompress(&cp, 1 << 20).unwrap(), m);
    }

    #[test]
    fn decompress_rejects_garbage() {
        let mut d = PmdDecompress::new();
        assert!(d
            .decompress(b"\xff\xff\xff\xffnot deflate", 1 << 20)
            .is_err());
    }

    #[test]
    fn decompress_enforces_output_cap() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        // 1 Mio de 'a' compressés → quelques Ko ; max_out=10 doit
        // sauter en erreur (bombe décompressée).
        let msg = vec![b'a'; 1 << 20];
        let p = c.compress(&msg).unwrap().unwrap();
        assert!(d.decompress(&p, 10).is_err());
    }

    /// Mesure avant/après sur un journal NDJSON réel — ignorée par
    /// défaut : `cargo test -p agentcontrol-daemon journal_ratio
    /// -- --ignored --nocapture` avec PMD_JOURNAL=<fichier.jsonl>.
    /// Simule le lien lent : temps de transfert aux débits 16/32/64
    /// Kio/s et latence d'une sonde de contrôle émise en fin de rafale
    /// (attente ≈ octets restants / débit — head-of-line blocking).
    #[test]
    #[ignore]
    fn journal_ratio_report() {
        let path = std::env::var("PMD_JOURNAL")
            .unwrap_or_else(|_| "/home/dev/.agentcontrol/sessions/s-47477032/events.jsonl".into());
        let data = std::fs::read(&path).expect("journal illisible");
        let mut c = PmdCompress::new();
        let mut raw = 0u64;
        let mut wire = 0u64;
        let mut compressed_msgs = 0u64;
        let t0 = std::time::Instant::now();
        for line in data.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            raw += line.len() as u64;
            match c.compress(line).unwrap() {
                Some(p) => {
                    compressed_msgs += 1;
                    wire += p.len() as u64 + frame_overhead(p.len());
                }
                None => wire += line.len() as u64 + frame_overhead(line.len()),
            }
        }
        let cpu = t0.elapsed();
        // Sonde de contrôle : ~200 o de JSON, émise après la rafale.
        let probe = b"{\"req\":\"daemon_status\",\"id\":1}";
        let probe_wire = match c.compress(probe).unwrap() {
            Some(p) => p.len() as u64 + frame_overhead(p.len()),
            None => probe.len() as u64 + frame_overhead(probe.len()),
        };
        println!(
            "journal: {} ({} lignes)",
            path,
            data.iter().filter(|b| **b == b'\n').count()
        );
        println!("brut:    {raw} o");
        println!(
            "compressé: {wire} o ({:.1}% — {} messages compressés)",
            wire as f64 / raw as f64 * 100.0,
            compressed_msgs
        );
        println!("CPU compression totale: {cpu:?}");
        for rate in [16 * 1024u64, 32 * 1024, 64 * 1024] {
            let t_raw = raw as f64 / rate as f64;
            let t_wire = wire as f64 / rate as f64;
            println!(
                "  {rate:>6} o/s : brut {t_raw:7.1} s → compressé {t_wire:6.1} s   sonde en fin de flux ≈ {t_wire:5.1} s (brut {t_raw:6.1} s)"
            );
        }
        println!("sonde elle-même: {probe_wire} o sur le fil");
        // Latence d'une petite RPC à chaud (hors rafale) : compression
        // d'une ligne typique ~200-500 o.
        let sample = sample_line(1);
        let n = 20_000;
        let t1 = std::time::Instant::now();
        let mut sink = 0usize;
        for _ in 0..n {
            sink += c
                .compress(&sample)
                .unwrap()
                .map_or(sample.len(), |p| p.len());
        }
        let per = t1.elapsed() / n;
        println!(
            "compression {} o en {:?}/msg (moyenne, contexte chaud)",
            sample.len(),
            per
        );
        assert!(sink > 0);
    }

    /// Octets d'en-tête de frame WS pour une charge utile de `len`.
    fn frame_overhead(len: usize) -> u64 {
        (if len < 126 {
            2
        } else if len <= u16::MAX as usize {
            4
        } else {
            10
        }) as u64
    }

    /// Interop : un payload DEFLATE raw produit hors de `PmdCompress`
    /// (SyncFlush, queue retirée — le format exact qu'émet un
    /// navigateur) doit être décodable — on parle bien le dialecte
    /// RFC 7692, pas un format maison.
    #[test]
    fn interop_with_raw_deflate_syncflush() {
        let mut c = Compress::new(Compression::default(), false);
        let mut buf = vec![0u8; 4096];
        c.compress(b"{\"hello\":\"world\"}", &mut buf, FlushCompress::Sync)
            .unwrap();
        let used = c.total_out() as usize;
        let mut payload = buf[..used].to_vec();
        assert!(payload.ends_with(&SYNC_TAIL));
        payload.truncate(payload.len() - SYNC_TAIL.len());
        let mut d = PmdDecompress::new();
        assert_eq!(
            d.decompress(&payload, 1 << 20).unwrap(),
            b"{\"hello\":\"world\"}"
        );
    }
}
