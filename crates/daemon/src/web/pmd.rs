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
//! historique non compressé est strictement identique. Backend
//! flate2/zlib-rs — pur Rust, déjà dans l'arbre (self-update), pas de
//! C. `zlib-rs` est requis pour `set_dictionary` : réinjection de la
//! fenêtre LZ77 après un bloc `BFINAL` (RFC 7692 §7.2.2).

use anyhow::{bail, Context, Result};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

/// Queue DEFLATE produite par SyncFlush, retirée à l'émission (RFC
/// 7692 §7.2.1.1) et rajoutée à la réception.
const SYNC_TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// Taille de réserve par tour de boucle — les messages NDJSON font
/// quelques centaines d'octets à quelques Mo ; 64 Kio par itération
/// borne le nombre de passages sans sur-allouer.
const CHUNK_RESERVE: usize = 64 * 1024;

/// Vrai si les en-têtes de la requête d'upgrade offrent
/// `permessage-deflate` dans des termes que ce codec sait honorer ;
/// renvoie la valeur de l'en-tête de réponse à émettre (`None` =
/// extension non acceptée, transport inchangé).
///
/// RFC 7692 §5 : une offre peut contenir PLUSIEURS éléments
/// `permessage-deflate` — ce sont des configurations alternatives en
/// ordre de préférence (`pmd; server_max_window_bits=10, pmd` = « je
/// préfère la fenêtre 10, sinon sans contrainte »). Chaque élément
/// est évalué indépendamment et le premier supportable est retenu ;
/// un élément invalide ou non supporté est simplement sauté, sans
/// empoisonner les suivants.
///
/// Contraintes honorées par élément :
/// - paramètres limités à la liste enregistrée
///   (`client_max_window_bits`, `server_max_window_bits`,
///   `client_no_context_takeover`, `server_no_context_takeover`), sans
///   doublon dans l'élément et sans valeur inattendue ;
/// - `client_max_window_bits=N` exige N ∈ 8..=15 (notre décompresseur
///   à fenêtre 15 couvre toutes les fenêtres inférieures) ;
/// - `server_max_window_bits` exige une valeur et seule 15 est
///   honorée : notre compresseur produit une fenêtre LZ77 de 15
///   fixes — `=15` est repris dans la réponse, comme l'exige la RFC ;
/// - `server_no_context_takeover` n'est PAS supporté (on garde le
///   contexte glissant — c'est lui qui fait le ratio) → l'élément
///   est sauté : l'accepter sans l'honorer établirait une
///   configuration que le pair a explicitement refusée (RFC 7692
///   §7.1.1.1) ;
/// - `client_no_context_takeover` est accepté sans écho : il borne le
///   compresseur du client lui-même, sans effet sur notre fenêtre.
pub fn offered(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .filter(|(n, _)| n == "sec-websocket-extensions")
        .flat_map(|(_, v)| v.split(','))
        .find_map(offer_element)
}

/// Évalue UN élément d'offre d'extension : `Some(valeur_de_réponse)`
/// s'il s'agit d'un `permessage-deflate` dont la configuration est
/// intégralement supportable, `None` sinon (élément ignoré — la
/// recherche continue sur l'élément suivant).
fn offer_element(ext: &str) -> Option<String> {
    let mut it = ext.split(';');
    let name = it.next()?.trim();
    if !name.eq_ignore_ascii_case("permessage-deflate") {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut smbw = false;
    for param in it {
        let param = param.trim();
        let (k, val) = match param.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (param, None),
        };
        if !seen.insert(k.to_ascii_lowercase()) {
            return None; // paramètre dupliqué dans l'élément
        }
        match k.to_ascii_lowercase().as_str() {
            "client_max_window_bits" => match val {
                None => {}
                Some(v) => match dec_u8(v) {
                    Some(n) if (8..=15).contains(&n) => {}
                    _ => return None,
                },
            },
            "server_max_window_bits" => match val.and_then(dec_u8) {
                Some(15) => smbw = true,
                _ => return None,
            },
            "client_no_context_takeover" => {
                if val.is_some() {
                    return None;
                }
            }
            // Contrainte sur NOTRE compresseur qu'on ne sait pas
            // honorer → cet élément d'offre est intenable.
            "server_no_context_takeover" => return None,
            _ => return None, // paramètre inconnu → offre invalide
        }
    }
    Some(if smbw {
        "permessage-deflate; server_max_window_bits=15".to_string()
    } else {
        "permessage-deflate".to_string()
    })
}

/// Entier décimal strict : chiffres uniquement, pas de zéro initial
/// (hors "0" seul) — la prose RFC n'autorise pas `+15` ni `015`.
fn dec_u8(v: &str) -> Option<u8> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) || (v.len() > 1 && v.starts_with('0'))
    {
        return None;
    }
    v.parse().ok()
}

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
    ///
    /// Toujours compressé une fois l'extension négociée — y compris
    /// quand le résultat est plus gros que l'entrée. Un repli RSV1=0
    /// serait licite côté RFC (un message non compressé n'affecte pas
    /// la fenêtre du pair, §7.2.3.2) MAIS seulement si le compresseur
    /// ne l'ingérait pas non plus : flate2 ne permet pas de sauter une
    /// entrée, notre fenêtre contiendrait donc des octets que celle du
    /// pair n'a jamais vus → le moindre repli désynchronise le
    /// contexte glissant et corrompt les messages suivants.
    ///
    /// La boucle ne s'arrête que quand l'entrée est consommée ET que
    /// la sortie est drainée : `compress_vec` n'écrit que dans la
    /// capacité spare du Vec — une tranche peut se terminer pile au
    /// bord des 64 Kio réservés avec du flush encore pendant. Le
    /// critère de fin est « sortie non saturée » : si deflate avait
    /// encore quelque chose à écrire, il aurait rempli le buffer.
    /// (Boucler sur « plus de progrès » ne marche pas : un SyncFlush
    /// sur entrée vide ré-émet le marqueur `00 00 00 ff ff` à chaque
    /// appel — progression infinie.)
    ///
    /// La première réserve est proportionnée à la taille du message
    /// (les RPC font ~200 o — une alloc 64 Kio par message serait de
    /// la pression allocateur inutile) ; les itérations suivantes
    /// prennent la pleine QUANTUM.
    pub fn compress(&mut self, msg: &[u8]) -> Result<Vec<u8>> {
        let base = self.c.total_in();
        // deflateBound : la sortie worst-case d'un DEFLATE raw — une
        // seule itération dans le cas courant, la boucle ne sert que
        // de garde si la borne était trop juste.
        let bound = msg.len() + (msg.len() >> 12) + (msg.len() >> 14) + (msg.len() >> 25) + 64;
        let mut out = Vec::with_capacity(bound);
        let mut fed = 0usize;
        let mut quantum = CHUNK_RESERVE.min(msg.len().saturating_mul(8).saturating_add(512));
        loop {
            out.reserve(quantum);
            quantum = CHUNK_RESERVE;
            let spare = out.capacity() - out.len();
            let (tin, tout) = (self.c.total_in(), self.c.total_out());
            self.c
                .compress_vec(&msg[fed..], &mut out, FlushCompress::Sync)
                .context("permessage-deflate compress")?;
            fed = (self.c.total_in() - base) as usize;
            let produced = (self.c.total_out() - tout) as usize;
            if fed >= msg.len() && produced < spare {
                break; // entrée consommée, sortie drainée
            }
            if self.c.total_in() == tin && self.c.total_out() == tout {
                bail!("permessage-deflate compress stalled");
            }
        }
        if fed != msg.len() {
            bail!("permessage-deflate compress: input not fully consumed");
        }
        if !out.ends_with(&SYNC_TAIL) {
            bail!("permessage-deflate: sync-flush tail missing");
        }
        out.truncate(out.len() - SYNC_TAIL.len());
        Ok(out)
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

/// Fenêtre LZ77 DEFLATE — 32 Kio de plaintext historique conservés
/// pour être réinjectés comme dictionnaire après un `BFINAL`
/// (RFC 7692 §7.2.2 : la continuité de fenêtre n'a pas d'exception
/// pour les blocs finalisés).
const LZ77_WINDOW: usize = 32 * 1024;

/// Décompresseur côté serveur ← client. Symétrique : la fenêtre est
/// conservée entre messages ; le client peut aussi envoyer un message
/// non compressé (RSV1 absent) — ce cas ne passe pas par ici.
pub struct PmdDecompress {
    d: Decompress,
    /// Derniers ≤32 Kio de plaintext produit — fenêtre de secours
    /// réinjectée via `set_dictionary` quand un flux `BFINAL` force
    /// un `reset` (l'état inflate est terminé, pas la fenêtre LZ77).
    hist: Vec<u8>,
}

impl PmdDecompress {
    pub fn new() -> Self {
        Self {
            d: Decompress::new(false),
            hist: Vec::new(),
        }
    }

    /// Décompresse un payload PMD. `max_out` borne la sortie
    /// (MSG_MAX côté ws) — un payload compressé est un vecteur de
    /// bombes : la sortie est vérifiée à chaque tour de boucle.
    /// La queue `00 00 ff ff` est rajoutée avant décompression (le
    /// pair l'a retirée à l'émission).
    ///
    /// Comme côté compression, la boucle ne s'arrête que quand
    /// l'entrée est consommée ET la sortie drainée — sinon la fin du
    /// plaintext peut être silencieusement tronquée quand la capacité
    /// spare s'épuise pile en fin de message. Une entrée non
    /// intégralement consommée (queue tronquée ou octets parasites)
    /// est rejetée : `Corrupt`.
    ///
    /// Cas limite : la sortie peut remplir la capacité spare EXACTEMENT
    /// en fin de message (`produced == spare`). L'itération suivante
    /// reçoit une entrée vide et inflate n'a légitimement plus rien à
    /// produire (le flux n'est jamais finalisé — il attend le bloc
    /// suivant) : un appel sans progrès sur entrée vide est donc la
    /// fin NORMALE du message, pas une corruption. `Corrupt` n'est
    /// réservé qu'à l'absence de progrès alors qu'il reste de l'entrée.
    ///
    /// `BFINAL=1` : la RFC 7692 §7.2.3.4/§7.2.3.5 autorise des blocs
    /// DEFLATE finalisés au sein d'un message — `decompress_vec` rend
    /// alors `Status::StreamEnd` avant la fin de l'entrée. Le flux
    /// inflate est terminé mais PAS la fenêtre LZ77 (RFC 7692 §7.2.2
    /// — le context takeover survit aux frontières de flux) : on
    /// `reset(false)` puis on réinjecte les derniers 32 Kio de
    /// plaintext via `set_dictionary`, et les octets restants (blocs
    /// suivants du message) sont décodés normalement. Le seul reliquat
    /// toléré est notre propre queue `SYNC_TAIL` ; toute autre entrée
    /// invalide ou tronquée est `Corrupt`.
    ///
    /// Les compteurs `total_in/out` sont lus en deltas PAR APPEL :
    /// `reset` les remet à zéro en cours de message.
    pub fn decompress(&mut self, msg: &[u8], max_out: usize) -> Result<Vec<u8>, DecompressFail> {
        let mut input = Vec::with_capacity(msg.len() + SYNC_TAIL.len());
        input.extend_from_slice(msg);
        input.extend_from_slice(&SYNC_TAIL);
        let mut out = Vec::with_capacity(msg.len().saturating_mul(2).min(1 << 20) + 128);
        let mut pos = 0usize;
        // Même politique de réserve que compress() : petit au départ,
        // 64 Kio ensuite.
        let mut quantum = CHUNK_RESERVE.min(msg.len().saturating_mul(8).saturating_add(512));
        // Vrai dès qu'un flux DEFLATE complet (BFINAL) a été vu.
        let mut stream_done = false;
        // Portion d'`out` déjà pliée dans `self.hist`.
        let mut hist_fed = 0usize;
        loop {
            // Après un StreamEnd, si le seul reliquat est notre queue
            // SyncFlush elle est dénuée de sens (le flux est terminé)
            // — on la saute au lieu de la parser en bloc incomplet.
            if stream_done && pos + SYNC_TAIL.len() == input.len() && input[pos..] == SYNC_TAIL[..]
            {
                pos = input.len();
                break;
            }
            out.reserve(quantum);
            quantum = CHUNK_RESERVE;
            let spare = out.capacity() - out.len();
            let (tin, tout) = (self.d.total_in(), self.d.total_out());
            let status = self
                .d
                .decompress_vec(&input[pos..], &mut out, FlushDecompress::Sync)
                .map_err(|_| DecompressFail::Corrupt)?;
            pos += (self.d.total_in() - tin) as usize;
            let produced = (self.d.total_out() - tout) as usize;
            // Plie la sortie dans l'historique LZ77 (32 Kio max) —
            // nécessaire si un BFINAL survient en cours de message.
            self.hist.extend_from_slice(&out[hist_fed..]);
            hist_fed = out.len();
            if self.hist.len() > LZ77_WINDOW {
                let excess = self.hist.len() - LZ77_WINDOW;
                self.hist.drain(..excess);
            }
            if out.len() > max_out {
                return Err(DecompressFail::TooLarge);
            }
            if matches!(status, Status::StreamEnd) {
                stream_done = true;
                self.d.reset(false);
                // Restaure la fenêtre LZ77 : sans dictionnaire, les
                // back-references au-delà de la frontière BFINAL
                // (légales, §7.2.2) échoueraient — et l'erreur serait
                // avalée ou corromprait le message.
                if !self.hist.is_empty() {
                    let h = &self.hist[..];
                    self.d
                        .set_dictionary(h)
                        .map_err(|_| DecompressFail::Corrupt)?;
                }
                continue;
            }
            if pos >= input.len() && produced < spare {
                break; // entrée consommée, sortie drainée
            }
            if self.d.total_in() == tin && self.d.total_out() == tout {
                if pos >= input.len() {
                    break; // entrée vide : fin normale du message
                }
                return Err(DecompressFail::Corrupt);
            }
        }
        if pos != input.len() {
            return Err(DecompressFail::Corrupt);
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
        assert_eq!(
            offered(&headers("permessage-deflate")).as_deref(),
            Some("permessage-deflate")
        );
        assert!(offered(&headers("permessage-deflate; client_max_window_bits")).is_some());
        // Plusieurs extensions dans la même liste, dans le désordre.
        assert!(offered(&headers(
            "x-custom, permessage-deflate; client_max_window_bits, y-other"
        ))
        .is_some());
        // En-tête dupliqué.
        let mut h = headers("x-custom");
        h.push((
            "sec-websocket-extensions".into(),
            "permessage-deflate".into(),
        ));
        assert!(offered(&h).is_some());
    }

    #[test]
    fn offered_rejects_absent_or_incompatible() {
        assert!(offered(&[]).is_none());
        assert!(offered(&headers("x-custom")).is_none());
        // Fenêtre serveur bornée sous 15 : non honorables (notre
        // compresseur produit toujours une fenêtre 15).
        for v in ["10", "12", "14"] {
            assert!(offered(&headers(&format!(
                "permessage-deflate; server_max_window_bits={v}"
            )))
            .is_none());
        }
        // 15 = la fenêtre produite : accepté ET repris dans la réponse.
        assert_eq!(
            offered(&headers("permessage-deflate; server_max_window_bits=15")).as_deref(),
            Some("permessage-deflate; server_max_window_bits=15")
        );
        // Valeur exotique ou absente → refus (l'ABNF exige une valeur,
        // digits décimaux sans zéro initial).
        for v in ["abc", "99", "0", "16", "015", "+15"] {
            assert!(offered(&headers(&format!(
                "permessage-deflate; server_max_window_bits={v}"
            )))
            .is_none());
        }
        assert!(offered(&headers("permessage-deflate; server_max_window_bits")).is_none());
        // Paramètre inconnu ou doublon DANS UN ÉLÉMENT → cet élément
        // est intenable.
        assert!(offered(&headers("permessage-deflate; foo=1")).is_none());
        assert!(offered(&headers(
            "permessage-deflate; client_max_window_bits=12; client_max_window_bits=12"
        ))
        .is_none());
        // client_max_window_bits : valeur hors 8..=15 invalide.
        assert!(offered(&headers("permessage-deflate; client_max_window_bits=20")).is_none());
        assert!(offered(&headers("permessage-deflate; client_max_window_bits=10")).is_some());
        // no_context_takeover n'accepte pas de valeur.
        assert!(offered(&headers("permessage-deflate; client_no_context_takeover=1")).is_none());
        assert!(offered(&headers("permessage-deflate; client_no_context_takeover")).is_some());
        // server_no_context_takeover : non supporté → l'élément est
        // sauté, la compression n'est pas proposée.
        assert!(offered(&headers("permessage-deflate; server_no_context_takeover")).is_none());
    }

    #[test]
    fn offered_multiple_elements_are_alternatives() {
        // RFC 7692 §5 : plusieurs éléments = configurations alternatives
        // en ordre de préférence — le premier supportable gagne.
        assert_eq!(
            offered(&headers("permessage-deflate, permessage-deflate")).as_deref(),
            Some("permessage-deflate")
        );
        assert_eq!(
            offered(&headers(
                "permessage-deflate; server_max_window_bits=10, permessage-deflate"
            ))
            .as_deref(),
            Some("permessage-deflate")
        );
        // Le premier élément supportable l'emporte, même si un élément
        // ultérieur serait différent.
        assert_eq!(
            offered(&headers(
                "permessage-deflate; server_max_window_bits=15, permessage-deflate"
            ))
            .as_deref(),
            Some("permessage-deflate; server_max_window_bits=15")
        );
        // Un élément intenable (ici : contrainte serveur non supportée)
        // ne fait pas échouer les alternatives suivantes.
        assert_eq!(
            offered(&headers(
                "permessage-deflate; server_no_context_takeover, permessage-deflate"
            ))
            .as_deref(),
            Some("permessage-deflate")
        );
        // Paramètre dupliqué dans le 1er élément → sauté, le 2e tient.
        assert_eq!(
            offered(&headers(
                "permessage-deflate; client_max_window_bits=12; client_max_window_bits=12, permessage-deflate"
            ))
            .as_deref(),
            Some("permessage-deflate")
        );
        // Un autre nom d'extension est ignoré sans effet.
        assert_eq!(
            offered(&headers(
                "x-permessage-foo, permessage-deflate; client_max_window_bits=10"
            ))
            .as_deref(),
            Some("permessage-deflate")
        );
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
            let p = c.compress(&msg).unwrap();
            total_wire += p.len();
            let back = d.decompress(&p, 1 << 20).unwrap();
            assert_eq!(back, msg, "message {i} corrompu");
        }
        // Le contexte glissant doit produire un vrai gain sur du
        // NDJSON répétitif — sinon le test ne prouve rien.
        assert!(
            total_wire * 2 < total_raw,
            "ratio insuffisant : {total_wire}/{total_raw}"
        );
    }

    /// Octets pleins d'entropie (xorshift64*) — le pire cas.
    fn random_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                (s.wrapping_mul(0x2545F4914F6CDD1D) >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn incompressible_still_compressed() {
        // Pas de repli non compressé : un message RSV1=0 n'entrerait
        // pas dans la fenêtre LZ77 du pair alors que le nôtre l'a
        // ingéré → désync du contexte (RFC 7692 §7.2.3.2). Même un
        // payload incompressible part compressé, et le roundtrip
        // reste intègre.
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        let msg = random_bytes(4096, 0x9E3779B97F4A7C15);
        let p = c.compress(&msg).unwrap();
        assert_eq!(d.decompress(&p, 1 << 20).unwrap(), msg);
    }

    /// Non-régression review : une suite mêlant compressible et
    /// incompressible reste décodable de bout en bout — le contexte
    /// glissant ne doit jamais se désynchroniser, quel que soit le
    /// contenu des messages intermédiaires.
    #[test]
    fn context_survives_mixed_messages() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        for i in 0..50 {
            let msg = if i % 3 == 0 {
                sample_line(i)
            } else {
                random_bytes(512 + i * 7, 0xDEADBEEF + i as u64)
            };
            let p = c.compress(&msg).unwrap();
            let back = d.decompress(&p, 1 << 20).unwrap();
            assert_eq!(back, msg, "message {i} corrompu");
        }
        // Et un message compressible APRÈS les aléatoires doit encore
        // profiter du contexte accumulé avant eux.
        let m1 = sample_line(1000);
        let p1 = c.compress(&m1).unwrap();
        assert_eq!(d.decompress(&p1, 1 << 20).unwrap(), m1);
    }

    #[test]
    fn empty_message_roundtrips() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        // Message vide : compressé comme les autres (RSV1=1) — le
        // roundtrip doit donner une chaîne vide.
        let p = c.compress(b"").unwrap();
        assert!(d.decompress(&p, 1 << 20).unwrap().is_empty());
        let m = sample_line(0);
        let cp = c.compress(&m).unwrap();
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
        let p = c.compress(&msg).unwrap();
        assert!(d.decompress(&p, 10).is_err());
    }

    /// Non-régression review : sortie > CHUNK_RESERVE (64 Kio) et <
    /// MSG_MAX — la boucle de drain doit itérer plusieurs fois sans
    /// tronquer le payload.
    #[test]
    fn decompress_drains_multi_chunk_output() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        // ~200 Kio très compressible → payload compressé minuscule mais
        // sortie multi-chunks.
        let mut msg = Vec::new();
        for i in 0..2000 {
            msg.extend_from_slice(&sample_line(i));
            msg.push(b'\n');
        }
        let p = c.compress(&msg).unwrap();
        let back = d.decompress(&p, 1 << 20).unwrap();
        assert_eq!(back, msg);
        assert!(msg.len() > 64 * 1024);
    }

    /// Non-régression review round 3 : une sortie qui remplit la
    /// capacité spare EXACTEMENT en fin de message (`produced ==
    /// spare`, entrée déjà consommée) ne doit pas être prise pour une
    /// corruption — le message PMD n'est jamais finalisé, inflate
    /// attend légitimement le bloc suivant. Tailles calées sur les
    /// frontières de CHUNK_RESERVE (64 Kio) ±1.
    #[test]
    fn decompress_exact_buffer_boundary() {
        let mut c = PmdCompress::new();
        let mut d = PmdDecompress::new();
        for n in [
            64 * 1024 - 1,
            64 * 1024,
            64 * 1024 + 1,
            128 * 1024 - 1,
            128 * 1024,
            128 * 1024 + 1,
        ] {
            // Contenu compressible → payload minuscule, grosse sortie.
            let msg = vec![b'x'; n];
            let p = c.compress(&msg).unwrap();
            let back = d.decompress(&p, 1 << 20).unwrap();
            assert_eq!(back.len(), n, "taille {n} tronquée/rejetée");
            assert_eq!(back, msg, "taille {n} corrompue");
        }
    }

    /// Vecteurs RFC 7692 §7.2.3.4/§7.2.3.5 : blocs DEFLATE avec
    /// `BFINAL=1` — `StreamEnd` en cours de message, puis padding.
    #[test]
    fn decompress_bfinal_rfc_vectors() {
        let mut d = PmdDecompress::new();
        // §7.2.3.4 : "Hello" via un bloc BFINAL=1 + octet d'en-tête.
        let v1: &[u8] = &[0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x00];
        assert_eq!(d.decompress(v1, 1 << 20).unwrap(), b"Hello");
        // §7.2.3.5 : deux blocs DEFLATE dans un même message.
        let v2: &[u8] = &[
            0xf2, 0x48, 0x05, 0x00, 0x00, 0x00, 0xff, 0xff, 0xca, 0xc9, 0xc9, 0x07, 0x00,
        ];
        assert_eq!(d.decompress(v2, 1 << 20).unwrap(), b"Hello");
    }

    /// Un message BFINAL ne doit pas casser les suivants : le
    /// décompresseur est réinitialisé sur `StreamEnd` et le message
    /// d'après (flux `Finish`, fenêtre repartie vide) passe.
    #[test]
    fn decompress_message_after_streamend() {
        let mut d = PmdDecompress::new();
        let v1: &[u8] = &[0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x00];
        assert_eq!(d.decompress(v1, 1 << 20).unwrap(), b"Hello");
        // Pair qui clôt aussi par BFINAL (FlushCompress::Finish) —
        // sa fenêtre s'est réinitialisée des deux côtés.
        let mut c = Compress::new(Compression::default(), false);
        let mut p = Vec::with_capacity(64);
        c.compress_vec(b"world", &mut p, FlushCompress::Finish)
            .unwrap();
        assert_eq!(d.decompress(&p, 1 << 20).unwrap(), b"world");
        // Et un message sync-flush classique juste après.
        let mut c2 = PmdCompress::new();
        let p2 = c2.compress(b"again").unwrap();
        assert_eq!(d.decompress(&p2, 1 << 20).unwrap(), b"again");
    }

    /// La fenêtre LZ77 survit à un BFINAL (RFC 7692 §7.2.2) : un pair
    /// peut clôturer son flux DEFLATE tout en gardant son historique —
    /// les back-references au-delà de la frontière restent valides,
    /// dans le même message comme au suivant.
    #[test]
    fn decompress_bfinal_preserves_lz77_window() {
        let mut d = PmdDecompress::new();
        // Message 1 : historique compressé ordinaire (~9 Kio).
        let hist_text = "the quick brown fox jumps over the lazy dog. ".repeat(200);
        let m1 = format!("{{\"line\":\"{hist_text}\"}}");
        let mut c1 = PmdCompress::new();
        let p1 = c1.compress(m1.as_bytes()).unwrap();
        assert_eq!(d.decompress(&p1, 1 << 20).unwrap(), m1.as_bytes());

        // Message 2 : le pair reset son flux (BFINAL via Finish) mais
        // GARDE sa fenêtre LZ77 → set_dictionary côté compresseur.
        let mut c2 = Compress::new(Compression::default(), false);
        c2.set_dictionary(&d.hist).unwrap();
        let m2 = b"and again the quick brown fox jumps over the lazy dog";
        let mut p2 = Vec::with_capacity(8192);
        c2.compress_vec(m2, &mut p2, FlushCompress::Finish).unwrap();
        // Sanity : les back-references dans le dictionnaire doivent
        // réellement servir, sinon le test ne prouve rien.
        assert!(
            p2.len() < m2.len(),
            "pas de backref : {} >= {}",
            p2.len(),
            m2.len()
        );
        assert_eq!(d.decompress(&p2, 1 << 20).unwrap(), m2);

        // Message 3 : context takeover après BFINAL — nouveau flux
        // (sync-flush) référençant l'historique m1+m2.
        let mut c3 = Compress::new(Compression::default(), false);
        c3.set_dictionary(&d.hist).unwrap();
        let m3 = b"the quick brown fox";
        let mut p3 = Vec::with_capacity(8192);
        c3.compress_vec(m3, &mut p3, FlushCompress::Sync).unwrap();
        // Retire la queue SyncFlush comme le fait le codec PMD.
        p3.truncate(p3.len() - SYNC_TAIL.len());
        assert_eq!(d.decompress(&p3, 1 << 20).unwrap(), m3);
    }

    /// Après un StreamEnd, une entrée qui n'est ni un flux valide ni
    /// notre queue SyncFlush est de la corruption — pas du padding.
    #[test]
    fn decompress_bfinal_then_garbage_is_corrupt() {
        let mut d = PmdDecompress::new();
        let v1: &[u8] = &[0xf3, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x00];
        assert_eq!(d.decompress(v1, 1 << 20).unwrap(), b"Hello");
        // Même message allongé de garbage après le bloc BFINAL.
        let mut bad = v1.to_vec();
        bad.extend_from_slice(&[0xff; 8]);
        assert!(matches!(
            d.decompress(&bad, 1 << 20),
            Err(DecompressFail::Corrupt)
        ));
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
            let p = c.compress(line).unwrap();
            compressed_msgs += 1;
            wire += p.len() as u64 + frame_overhead(p.len());
        }
        let cpu = t0.elapsed();
        // Sonde de contrôle : ~200 o de JSON, émise après la rafale.
        let probe = b"{\"req\":\"daemon_status\",\"id\":1}";
        let probe_wire = {
            let p = c.compress(probe).unwrap();
            p.len() as u64 + frame_overhead(p.len())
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
            sink += c.compress(&sample).unwrap().len();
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
