// ---------------------------------------------------------------------------
// SSH natif (russh) — Android + tout hôte sans binaire ssh.
//
// Transports directs : canal `direct-tcpip` vers 127.0.0.1:<rport> dans
// la session — pas de binaire `ssh`, pas de port local ni process.
// Sécurité : `Opts.expected_hk` épingle les empreintes SHA256 des host
// keys (profils appairés B′ — la divergence exige une re-confirmation
// explicite, jamais un accept silencieux) ; `Opts.key` porte la clé
// jetable K du pairing (mémoire, jamais disque).
// ---------------------------------------------------------------------------
use super::{base_dir, log, Level};
use anyhow::{bail, Context, Result};
use russh::client;
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

/// Clé ed25519 générée par l'app : <base>/agentcontrol_ed25519{,.pub}
pub fn key_path() -> PathBuf {
    base_dir().join("agentcontrol_ed25519")
}

// rand 0.10 n'expose plus OsRng ; rand_core 0.10 non plus →
// petit RNG adossé à getrandom (CryptoRng vient par blanket impl).
struct OsRng;
impl rand_core::TryRng for OsRng {
    type Error = std::convert::Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        let mut b = [0u8; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut b = [0u8; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn try_fill_bytes(&mut self, d: &mut [u8]) -> Result<(), Self::Error> {
        getrandom::fill(d).expect("os rng");
        Ok(())
    }
}
impl rand_core::TryCryptoRng for OsRng {}

/// Paire ed25519 en mémoire — clé jetable du pairing (jamais écrite
/// sur disque : elle vit dans le QR puis est scrubbée à l'usage).
pub fn gen_ed25519() -> Result<ssh_key::PrivateKey> {
    ssh_key::PrivateKey::random(&mut OsRng, ssh_key::Algorithm::Ed25519).context("keygen ed25519")
}

/// (PEM privé, "<type> <b64>" public) d'une paire ed25519 jetable —
/// les deux formes nécessaires au pairing sans que l'appelant ait
/// besoin de la crate ssh_key.
pub fn gen_keypair_mem() -> Result<(String, String)> {
    let k = gen_ed25519()?;
    let pem = k
        .to_openssh(ssh_key::LineEnding::LF)
        .context("openssh pem")?
        .to_string();
    let pub_line = k.public_key().to_openssh().context("openssh pub")?;
    Ok((pem, pub_line))
}

/// Génère la paire si absente (chmod 600). Retourne le chemin.
pub fn ensure_keypair() -> Result<PathBuf> {
    let p = key_path();
    if p.exists() {
        return Ok(p);
    }
    let _ = std::fs::create_dir_all(base_dir());
    let key = gen_ed25519()?;
    let pem = key
        .to_openssh(ssh_key::LineEnding::LF)
        .context("openssh pem")?;
    write_secret(&p, pem.as_bytes())?;
    let pub_line = format!(
        "{} agentcontrol",
        key.public_key().to_openssh().unwrap_or_default()
    );
    std::fs::write(p.with_extension("pub"), &pub_line)?;
    log(Level::Info, format!("app ssh key generated: {}", pub_line));
    Ok(p)
}

/// Ligne authorized_keys à ajouter côté serveur ("ssh-ed25519 AAAA… agentcontrol").
pub fn pubkey_line() -> Result<String> {
    let p = ensure_keypair()?;
    let key = load_private_key(&p).context("private key")?;
    Ok(format!(
        "{} agentcontrol",
        key.public_key().to_openssh().unwrap_or_default()
    ))
}

// ---------------------------------------------------------------------
// Appairage par QR : clé privée PEM échangée entre appareils (repli A)
// et clé jetable K (protocole B′).
// ---------------------------------------------------------------------

/// Valide une clé privée PEM OpenSSH — parse complet : un secret
/// tronqué ou malformé est refusé ici plutôt qu'au premier connect.
pub fn check_key_pem(pem: &str) -> Result<()> {
    russh::keys::decode_secret_key(pem, None)
        .context("private key unreadable (OpenSSH format expected)")?;
    Ok(())
}

/// Lit + valide un fichier de clé privée (le `~` est déjà expansé
/// par l'appelant). Erreur contextualisée si absent ou illisible.
pub fn read_key_pem(path: &Path) -> Result<String> {
    let bytes = crate::secrets::read_secret_file(path)
        .with_context(|| format!("key {}", path.display()))?;
    let pem = String::from_utf8(bytes).context("non-text key (utf8)")?;
    check_key_pem(&pem)?;
    Ok(pem)
}

/// Charge une clé privée depuis un fichier — lecture via le secret-box
/// (fichier scellé keystore déchiffré, clair hérité accepté).
fn load_private_key(path: &Path) -> Result<russh::keys::PrivateKey> {
    let pem = read_key_pem(path)?;
    russh::keys::decode_secret_key(&pem, None).with_context(|| format!("key {}", path.display()))
}

/// Clé privée reçue par appairage : écrite dans paired_keys/ (jamais
/// sur le chemin de la clé app-générée — celle-ci peut être déjà
/// autorisée ailleurs). Validée avant écriture, chmod 600.
/// `name` (ex. "hôte_port") est assaini en nom de fichier sûr ;
/// un nouvel appairage du même hôte écrase la clé précédente.
/// Retourne le chemin à poser dans cfg.key.
pub fn import_paired_key(pem: &str, name: &str) -> Result<PathBuf> {
    check_key_pem(pem)?;
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let dir = base_dir().join("paired_keys");
    std::fs::create_dir_all(&dir).context("paired_keys")?;
    let p = dir.join(if safe.is_empty() { "paired" } else { &safe });
    write_secret(&p, pem.as_bytes()).with_context(|| format!("write {}", p.display()))?;
    Ok(p)
}

/// Écrit une clé privée en 0600 dès la création — jamais de fenêtre
/// en permissions d'umask entre `write` et `chmod`. Chiffré au repos
/// si la box keystore est installée (Android).
fn write_secret(path: &Path, data: &[u8]) -> std::io::Result<()> {
    crate::secrets::write_secret_file(path, data)
}

/// Options d'une connexion native : pinning de la host key et/ou
/// clé privée décodée en mémoire.
#[derive(Clone, Default)]
pub struct Opts {
    /// Empreintes `SHA256:…` épinglées — la clé présentée par le
    /// serveur doit en faire partie (certificats refusés). `None` =
    /// clé inconnue : refusée (TOFU — l'erreur `hostkey-unknown:<fp>`
    /// déclenche la confirmation côté UI, qui épingle ensuite). Un
    /// set vide est traité comme `None` : jamais produit par le
    /// pairing, et refuser tout serait un échec muet.
    pub expected_hk: Option<Arc<HashSet<String>>>,
    /// Porte de sortie pour les tests et outils non interactifs :
    /// accepte une host key inconnue quand `expected_hk` est absent
    /// (comportement accept-all historique). L'UI ne le pose jamais —
    /// l'utilisateur confirme l'empreinte, qui est épinglée.
    pub accept_unknown_hostkey: bool,
    /// Clé privée en mémoire (K jetable du pairing — jamais écrite
    /// sur disque). Prioritaire sur `key_path` quand présente.
    pub key: Option<Arc<russh::keys::PrivateKey>>,
    /// Slot rempli par le handler à la déconnexion — la raison russh
    /// (disconnect serveur, keepalive-timeout, erreur io) alimente le
    /// post-mortem du transport. Interne à open_direct_tcpip.
    #[doc(hidden)]
    pub disc: Option<Arc<std::sync::Mutex<Option<String>>>>,
    /// Slot de test : reçoit le `Debug` des compressions négociées au
    /// kex (`client_compression`/`server_compression`) — permet
    /// d'affirmer que la politique de compression est bien honorée.
    #[doc(hidden)]
    pub negotiated_compression: Option<Arc<std::sync::Mutex<String>>>,
    /// Opt-in compression SSH — OFF par défaut : le dictionnaire LZ77
    /// partagé entre canaux de la session ouvre un oracle de
    /// compression (CVE-2026-106582) et flate2 n'offre pas
    /// l'équivalent Z_HUFFMAN_ONLY d'OpenSSH ≥10.6. Quand `true`,
    /// l'ordre de préférence devient zlib@openssh.com > zlib > none.
    pub compress: bool,
}

struct Handler {
    expected_hk: Option<Arc<HashSet<String>>>,
    /// Empreinte de la host key présentée au handshake — lue par
    /// connect_auth si le pinning a échoué (l'erreur russh ne fait
    /// pas remonter la clé vue). Partagée Arc<Mutex> : le Handler
    /// est consommé par client::connect.
    seen_fp: Arc<std::sync::Mutex<Option<String>>>,
    /// `Opts.accept_unknown_hostkey` recopié : sans épinglage, la clé
    /// inconnue n'est acceptée que si l'appelant a demandé le repli
    /// non interactif.
    accept_unknown: bool,
    /// Raison de déconnexion capturée par `disconnected` — lue au
    /// post-mortem par le guard pour classer la mort du transport.
    disc: Arc<std::sync::Mutex<Option<String>>>,
    /// `Opts.negotiated_compression` recopié — rempli par `kex_done`.
    negotiated_compression: Option<Arc<std::sync::Mutex<String>>>,
}

impl client::Handler for Handler {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                let fp = key.fingerprint(russh::keys::HashAlg::Sha256).to_string();
                if let Ok(mut g) = self.seen_fp.lock() {
                    *g = Some(fp.clone());
                }
                match &self.expected_hk {
                    Some(hk) => {
                        let ok = hk.contains(&fp);
                        log(
                            if ok { Level::Info } else { Level::Warn },
                            format!(
                                "ssh host key: {fp}{}",
                                if ok {
                                    ""
                                } else {
                                    " — REFUSED (outside pinning)"
                                }
                            ),
                        );
                        Ok(ok)
                    }
                    // Pas d'épinglage : TOFU — la clé inconnue est
                    // refusée (connect_auth la remonte en
                    // `hostkey-unknown:<fp>` pour confirmation UI),
                    // sauf repli non interactif demandé explicitement.
                    None => {
                        log(
                            if self.accept_unknown {
                                Level::Info
                            } else {
                                Level::Warn
                            },
                            format!(
                                "ssh host key: {fp}{}",
                                if self.accept_unknown {
                                    ""
                                } else {
                                    " — REFUSED (unknown, unpinned)"
                                }
                            ),
                        );
                        Ok(self.accept_unknown)
                    }
                }
            }
            PublicKeyOrCertificate::Certificate(_) => {
                // Un profil épinglé n'attend que des host keys nues :
                // un certificat ne peut pas correspondre à `hk`. Sans
                // épinglage il suit le même sort qu'une clé inconnue —
                // refusé sauf repli explicite (seen_fp reste vide : un
                // fp de cert ne se vérifie pas comme une clé nue →
                // l'erreur connect reste générique, le log dit le refus).
                let pinned = self.expected_hk.is_some();
                let refused = pinned || !self.accept_unknown;
                log(
                    if refused { Level::Warn } else { Level::Info },
                    format!(
                        "ssh host key: certificate{}",
                        if refused { " — refused" } else { "" }
                    ),
                );
                Ok(!pinned && self.accept_unknown)
            }
        }
    }

    /// Fin de session : journalise et mémorise la cause réelle — un
    /// « EOF » de canal seul ne dit rien ; le Disconnect du serveur
    /// (message + code), le keepalive-timeout local et l'erreur io
    /// (RST…) sont des morts de nature différente.
    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        use client::DisconnectReason;
        let desc = match &reason {
            DisconnectReason::ReceivedDisconnect(d) => format!(
                "disconnect announced by the server ({:?}: {})",
                d.reason_code, d.message
            ),
            DisconnectReason::Error(russh::Error::KeepaliveTimeout) => {
                "local keepalive-timeout (server silent on keepalives)".into()
            }
            DisconnectReason::Error(russh::Error::IO(e)) => {
                format!("local network error ({e})")
            }
            DisconnectReason::Error(e) => format!("session error ({e})"),
        };
        log(Level::Warn, format!("native ssh: {desc}"));
        if let Ok(mut g) = self.disc.lock() {
            *g = Some(desc);
        }
        match reason {
            DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            DisconnectReason::Error(e) => Err(e),
        }
    }

    /// kex terminé : mémorise les compressions négociées (slot de
    /// test) — zlib/zlib@openssh.com attendus, `none` = repli serveur.
    async fn kex_done(
        &mut self,
        _shared_secret: Option<&[u8]>,
        names: &russh::Names,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if let Some(slot) = &self.negotiated_compression {
            if let Ok(mut s) = slot.lock() {
                *s = format!(
                    "client={:?} server={:?}",
                    names.client_compression, names.server_compression
                );
            }
        }
        Ok(())
    }
}

/// Garde la session SSH vivante ; la fermeture suit le drop du Handle.
pub struct NativeGuard {
    /// Pas d'appels dessus — sa durée de vie est ce qui compte ;
    /// `is_closed` est lu au post-mortem (mort de session vs canal seul).
    h: client::Handle<Handler>,
    /// Raison de déconnexion capturée par le handler (partagé).
    disc: Arc<std::sync::Mutex<Option<String>>>,
}

impl NativeGuard {
    /// Exec sur la session SSH vivante (le canal direct-tcpip n'est
    /// qu'un flux parmi d'autres) — utilisé pour relire `daemon.token`
    /// sans passer par le canal data : le jeton ne transite que par la
    /// session authentifiée, jamais en clair sur le port TCP.
    pub async fn exec(&self, script: &str) -> Result<(i32, String, String)> {
        exec_on(&self.h, script, None).await
    }

    /// Note post-mortem : la raison russh capturée si la session est
    /// morte, sinon la distinction canal-seul-fermé vs session morte.
    pub fn death_note(&self) -> String {
        if let Some(r) = self.disc.lock().ok().and_then(|d| d.clone()) {
            return r;
        }
        if self.h.is_closed() {
            "ssh session dead (no captured reason)".into()
        } else {
            "direct-tcpip channel closed — ssh session still alive".into()
        }
    }
}

/// Connecte + authentifie (clé, sinon mot de passe) et renvoie le handle.
async fn connect_auth(
    host: &str,
    port: u16,
    user: &str,
    password: Option<&str>,
    key: Option<&Path>,
    opts: &Opts,
) -> Result<client::Handle<Handler>> {
    // Compression SSH : opt-in explicite (`Opts.compress`) — même
    // choix que `-o Compression=yes` dans les args du tunnel binaire.
    // Ordre calqué sur OpenSSH : `zlib@openssh.com` (différée post-auth)
    // puis `zlib` (RFC 4253, immédiate), `none` en dernier comme repli
    // quand le serveur ne propose rien d'autre. Sans cet ordre, russh
    // classe `none` en première préférence et la négociation retombait
    // toujours dessus.
    let mut preferred = russh::Preferred::DEFAULT;
    if opts.compress {
        preferred.compression = std::borrow::Cow::Borrowed(&[
            russh::compression::ZLIB_LEGACY,
            russh::compression::ZLIB,
            russh::compression::NONE,
        ]);
    }
    let cfg = client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        preferred,
        ..Default::default()
    };
    let addrs = (host, port);
    let seen_fp = Arc::new(std::sync::Mutex::new(None));
    let handler = Handler {
        expected_hk: opts.expected_hk.clone().filter(|s| !s.is_empty()),
        seen_fp: seen_fp.clone(),
        accept_unknown: opts.accept_unknown_hostkey,
        disc: opts.disc.clone().unwrap_or_default(),
        negotiated_compression: opts.negotiated_compression.clone(),
    };
    let mut h = match tokio::time::timeout(
        Duration::from_secs(15),
        client::connect(Arc::new(cfg), addrs, handler),
    )
    .await
    {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            // Clé vue au handshake refusée par check_server_key →
            // erreur dédiée : épinglage hors liste = `hostkey-mismatch`
            // (re-confirmation), aucun épinglage = `hostkey-unknown`
            // (première connexion — TOFU). Le frontend confirme puis
            // épingle l'empreinte, jamais un accept silencieux.
            let fp = seen_fp.lock().ok().and_then(|g| g.clone());
            let pinned = opts.expected_hk.as_ref().filter(|s| !s.is_empty());
            match (pinned, fp) {
                (Some(hk), Some(fp)) if !hk.contains(&fp) => {
                    bail!("hostkey-mismatch:{fp}")
                }
                (None, Some(fp)) if !opts.accept_unknown_hostkey => {
                    bail!("hostkey-unknown:{fp}")
                }
                _ => return Err(e).context("ssh connect"),
            }
        }
        Err(_) => bail!("ssh connect timeout"),
    };
    // Clé en mémoire (pairing K) d'abord, puis fichier (app ou
    // explicite), puis mot de passe.
    if let Some(k) = &opts.key {
        let auth = h
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(k.clone(), None))
            .await;
        return match auth {
            Ok(r) if r.success() => Ok(h),
            _ => bail!("disposable key refused — QR expired or pairing cancelled"),
        };
    }
    let kp = key.map(PathBuf::from).unwrap_or_else(key_path);
    if kp.exists() {
        let key = load_private_key(&kp).with_context(|| format!("key {}", kp.display()))?;
        let auth = h
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), None))
            .await;
        match auth {
            Ok(r) if r.success() => return Ok(h),
            Ok(_) => log(Level::Warn, "key refused (partial auth) — trying password"),
            Err(e) => log(Level::Warn, format!("key auth: {e} — trying password")),
        }
    }
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        let r = h
            .authenticate_password(user, pw)
            .await
            .context("auth password")?;
        if r.success() {
            return Ok(h);
        }
        bail!("password refused");
    }
    bail!("auth failed — add the app's public key to the server's authorized_keys");
}

/// `ssh host <script>` sans binaire : canal exec → stdout/stderr
/// collectés à part. `on_stderr` reçoit chaque ligne stderr complète
/// au fil de l'eau (progression `step:*`, erreurs lisibles…) — le
/// retour est `(code, stdout, stderr)` : le résultat métier reste
/// sur stdout, les messages de diagnostic sur stderr.
#[allow(clippy::too_many_arguments)]
pub async fn ssh_exec(
    host: &str,
    port: u16,
    user: &str,
    password: Option<&str>,
    key_path: Option<&Path>,
    script: &str,
    on_stderr: Option<&mut (dyn FnMut(&str) + Send)>,
    opts: &Opts,
) -> Result<(i32, String, String)> {
    let h = connect_auth(host, port, user, password, key_path, opts).await?;
    exec_on(&h, script, on_stderr).await
}

/// `ssh host <script>` avec `stdin` poussé dans le canal exec puis EOF :
/// le script distant lit ses données d'entrée — `cat > archive.tgz`
/// reçoit un artefact déjà téléchargé ET vérifié côté app (option (a)
/// I1 : le serveur n'a plus besoin d'accéder à GitHub ni de curl pour
/// installer le démon). Même contrat que `ssh_exec` pour la sortie.
#[allow(clippy::too_many_arguments)]
pub async fn ssh_exec_stdin(
    host: &str,
    port: u16,
    user: &str,
    password: Option<&str>,
    key_path: Option<&Path>,
    script: &str,
    stdin: &[u8],
    on_stderr: Option<&mut (dyn FnMut(&str) + Send)>,
    opts: &Opts,
    read_timeout: Duration,
) -> Result<(i32, String, String)> {
    let h = connect_auth(host, port, user, password, key_path, opts).await?;
    exec_on_io(&h, script, Some(stdin), on_stderr, read_timeout).await
}

/// Exec sur une session déjà ouverte — factorisé entre ssh_exec et
/// pair_attempt (connexion K jetable + pinning, ouverte par l'appelant).
async fn exec_on(
    h: &client::Handle<Handler>,
    script: &str,
    on_stderr: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<(i32, String, String)> {
    exec_on_io(h, script, None, on_stderr, Duration::from_secs(120)).await
}

/// `exec_on` + stdin optionnel : `Some(bytes)` envoie les octets dans le
/// canal puis ferme l'entrée (EOF côté remote) avant de lire la sortie.
/// `read_timeout` borne la boucle de lecture post-stdin (l'envoi a son
/// propre timeout de 300 s).
async fn exec_on_io(
    h: &client::Handle<Handler>,
    script: &str,
    stdin: Option<&[u8]>,
    mut on_stderr: Option<&mut (dyn FnMut(&str) + Send)>,
    read_timeout: Duration,
) -> Result<(i32, String, String)> {
    use russh::ChannelMsg;
    let mut ch = h.channel_open_session().await.context("channel session")?;
    ch.exec(true, script.as_bytes().to_vec())
        .await
        .context("exec")?;
    if let Some(data) = stdin {
        // ch.data() gère la fenêtre SSH (backpressure) — timeout propre
        // à l'envoi : pousser l'archive sur une liaison lente ne doit
        // pas être plafonné par le timeout du read-loop.
        tokio::time::timeout(Duration::from_secs(300), ch.data(data))
            .await
            .map_err(|_| anyhow::anyhow!("stdin push timeout"))?
            .context("stdin push")?;
        ch.eof().await.context("stdin eof")?;
    }
    let mut out = Vec::new();
    let mut err = Vec::new();
    // Lignes stderr complètes → callback (les lignes partielles en
    // fin de flux sont livrées aussi, via le drain post-boucle).
    let mut err_rest = Vec::new();
    let mut feed_err = |data: &[u8]| {
        err.extend_from_slice(data);
        if let Some(cb) = on_stderr.as_deref_mut() {
            err_rest.extend_from_slice(data);
            while let Some(i) = err_rest.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&err_rest[..i]).to_string();
                err_rest.drain(..=i);
                cb(line.trim_end_matches('\r'));
            }
        }
    };
    let mut code = -1i32;
    tokio::time::timeout(read_timeout, async {
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, .. } => feed_err(&data),
                ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
                _ => {}
            }
        }
    })
    .await
    .context("exec timeout")?;
    // Reliquat stderr sans '\n' final → dernière ligne au callback.
    if !err_rest.is_empty() {
        if let Some(cb) = on_stderr {
            cb(String::from_utf8_lossy(&err_rest).as_ref());
        }
    }
    Ok((
        code,
        String::from_utf8_lossy(&out).to_string(),
        String::from_utf8_lossy(&err).to_string(),
    ))
}

/// Ouvre un canal direct-tcpip vers 127.0.0.1:remote_port dans la
/// session SSH — équivalent `ssh -L` sans port local ni process.
pub async fn open_direct_tcpip(
    host: &str,
    port: u16,
    user: &str,
    remote_port: u16,
    password: Option<&str>,
    key_path: Option<&Path>,
    opts: &Opts,
) -> Result<(NativeGuard, impl AsyncRead + AsyncWrite + Unpin + Send)> {
    // Slot de la raison de déconnexion — le handler russh l'écrit à la
    // mort de la session, le guard le lit au post-mortem du transport.
    let disc = Arc::new(std::sync::Mutex::new(None));
    let mut opts = opts.clone();
    opts.disc = Some(disc.clone());
    let h = connect_auth(host, port, user, password, key_path, &opts).await?;
    let ch = tokio::time::timeout(
        Duration::from_secs(10),
        h.channel_open_direct_tcpip("127.0.0.1", remote_port as u32, "127.0.0.1", 0),
    )
    .await
    .context("direct-tcpip timeout")?
    .context("direct-tcpip — is the daemon listening on the remote port?")?;
    Ok((NativeGuard { h, disc }, ch.into_stream()))
}

/// Appairage B′ — côté appareil qui scanne le QR : ouvre une session
/// authentifiée par la clé jetable K (PEM, mémoire seulement) en
/// épinglant `hk` (MITM tué au handshake), exécute la forced command
/// `agentcontrol-pair <type> <b64> <label>` et exige un retour
/// `pair-ok:<fp>` dont l'empreinte est celle de NOTRE clé app —
/// preuve que c'est bien elle qui vient d'être installée, pas un
/// ack vide forgé. Retourne le fingerprint confirmé.
pub async fn pair_attempt(
    host: &str,
    port: u16,
    user: &str,
    k_pem: &str,
    hk: HashSet<String>,
    label: &str,
) -> Result<String> {
    let kp = ensure_keypair()?;
    let own = load_private_key(&kp).context("app key")?;
    let own_pub = own.public_key().to_openssh().unwrap_or_default();
    let own_fp = own
        .public_key()
        .fingerprint(russh::keys::HashAlg::Sha256)
        .to_string();
    let mut it = own_pub.split_whitespace();
    let (ty, b64) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    if ty.is_empty() || b64.is_empty() {
        bail!("unreadable app pubkey");
    }
    let key = russh::keys::decode_secret_key(k_pem, None)
        .context("disposable K key unreadable — incomplete QR?")?;
    let opts = Opts {
        expected_hk: Some(Arc::new(hk)),
        key: Some(Arc::new(key)),
        ..Default::default()
    };
    let h = connect_auth(host, port, user, None, None, &opts)
        .await
        .context("K connection — QR expired or host unreachable")?;
    let cmd = format!("agentcontrol-pair {ty} {b64} {label}");
    let (code, out, err) = exec_on(&h, &cmd, None).await?;
    let fp = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("pair-ok:"))
        .map(str::trim)
        .with_context(|| {
            let detail = if err.trim().is_empty() {
                String::new()
            } else {
                format!(" : {}", err.trim())
            };
            // 127 / « cannot execute » / « required file not found » =
            // le shebang de pair.sh ne se résout pas côté serveur
            // (script CRLF ou corrompu) — pas un refus métier
            // pair-refused:* ; la prochaine pair_begin répare
            // l'installation.
            let exec_broken = code == 127
                || err.contains("cannot execute")
                || err.contains("required file not found")
                || err.contains("No such file or directory");
            if exec_broken {
                format!(
                    "pair.sh missing or corrupted on the server — \
                     generate a new QR code to reinstall it{detail}"
                )
            } else {
                format!("pair.sh refused (code {code}){detail}")
            }
        })?;
    if fp != own_fp {
        bail!("inconsistent pair-ok — the installed key is not ours");
    }
    Ok(fp.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::client::Handler as _;
    use russh::server;

    // Serveur SSH in-process : handshake réel (la négociation de la
    // host key est la seule chose qui compte pour le TOFU) + auth
    // acceptée pour vérifier qu'une connexion épinglée/acceptée va
    // jusqu'au bout.
    struct TestServer;
    impl server::Handler for TestServer {
        type Error = russh::Error;
        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: server::VerifiedPublicKey<'_>,
        ) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }
        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }
    }

    /// (port, empreinte SHA256 de la host key du serveur).
    async fn fake_server() -> (u16, String) {
        let key = gen_ed25519().expect("server key");
        let fp = key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let mut cfg = server::Config::default();
        cfg.keys.push(key);
        let cfg = Arc::new(cfg);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                let cfg = cfg.clone();
                tokio::spawn(async move {
                    let _ = server::run_stream(cfg, s, TestServer).await;
                });
            }
        });
        (port, fp)
    }

    /// Handler sans épinglage : la clé inconnue est refusée, sauf repli
    /// non interactif — et l'empreinte vue est mémorisée pour
    /// `hostkey-unknown`.
    #[tokio::test]
    async fn handler_tofu() {
        let key = gen_ed25519().expect("key").public_key().clone();
        let koc = PublicKeyOrCertificate::PublicKey {
            key: key.clone(),
            hash_alg: None,
        };
        let fp = key.fingerprint(russh::keys::HashAlg::Sha256).to_string();
        let mk = |accept: bool| Handler {
            expected_hk: None,
            seen_fp: Arc::new(std::sync::Mutex::new(None)),
            accept_unknown: accept,
            disc: Arc::new(std::sync::Mutex::new(None)),
            negotiated_compression: None,
        };
        let mut h = mk(false);
        assert!(!h.check_server_key(&koc).await.unwrap());
        assert_eq!(*h.seen_fp.lock().unwrap(), Some(fp));
        let mut h = mk(true);
        assert!(h.check_server_key(&koc).await.unwrap());
    }

    /// Sans épinglage ni repli : connect_auth refuse et l'erreur typée
    /// `hostkey-unknown:<fp>` porte l'empreinte réelle du serveur ; le
    /// repli `accept_unknown_hostkey` passe, l'épinglage exact aussi.
    #[tokio::test]
    async fn connect_unknown_hostkey() {
        let (port, fp) = fake_server().await;
        let r = connect_auth("127.0.0.1", port, "u", None, None, &Opts::default()).await;
        let e = match r {
            Err(e) => format!("{:#}", e),
            Ok(_) => panic!("connexion inattendue sans épinglage"),
        };
        assert_eq!(e, format!("hostkey-unknown:{fp}"));

        let opts = Opts {
            accept_unknown_hostkey: true,
            ..Default::default()
        };
        connect_auth("127.0.0.1", port, "u", Some("pw"), None, &opts)
            .await
            .expect("accept_unknown doit connecter");

        let opts = Opts {
            expected_hk: Some(Arc::new(HashSet::from([fp]))),
            ..Default::default()
        };
        connect_auth("127.0.0.1", port, "u", Some("pw"), None, &opts)
            .await
            .expect("épinglage exact doit connecter");
    }

    /// Compression = opt-in : par défaut la négociation retombe sur
    /// `none` (russh place none en tête de COMPRESSION_ORDER) ; avec
    /// `Opts.compress` le client négocie une variante zlib dans les
    /// deux sens. Le serveur russh in-process annonce les trois.
    #[tokio::test]
    async fn connect_compression_opt_in() {
        let (port, _fp) = fake_server().await;
        let dial = |compress: bool| async move {
            let slot = Arc::new(std::sync::Mutex::new(String::new()));
            let opts = Opts {
                accept_unknown_hostkey: true,
                negotiated_compression: Some(slot.clone()),
                compress,
                ..Default::default()
            };
            connect_auth("127.0.0.1", port, "u", Some("pw"), None, &opts)
                .await
                .expect("connexion doit réussir");
            let seen = slot.lock().unwrap().clone();
            seen
        };
        let off = dial(false).await;
        assert!(
            off.contains("None"),
            "défaut sans compression attendu : {off}"
        );
        let on = dial(true).await;
        assert!(
            on.contains("Zlib"),
            "compression négociée inattendue : {on}"
        );
    }
}
