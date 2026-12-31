//! Cycle de vie du process agent : spawn ACP, handshake, lecture des
//! lignes stdout (events), réponses aux requêtes entrantes, kill/exit.

use super::*;
use anyhow::{bail, Context, Result};
use proto::{EventKind, ToolStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use crate::acp;
use crate::journal;

/// Issue d'une entrée `pending_config` soldée par
/// `settle_pending_entry` : `Done` = appliquée ou refus définitif
/// soldé (la paire sort de pending_config) ; `Retry` = échec
/// transitoire (la garder pour le prochain spawn — le settle final
/// de `spawn_agent` la retente une fois dans la même fenêtre).
enum PendingSettle {
    Done,
    Retry,
}

/// Ligne en file vers le stdin de l'agent + rappel « remise
/// effective » (#498) invoqué par la writer task APRÈS un
/// write_all+flush réussi — jamais si l'écriture échoue (process
/// mort, pipe brisé, file purgée) : le steer n'est alors pas
/// « delivered » et son requeue se fait en « non journalisé ». Le
/// canal est FIFO : les remises sont constatées dans l'ordre réel
/// des écritures.
pub(super) struct StdinLine {
    pub line: String,
    pub on_written: Option<Box<dyn FnOnce() + Send>>,
    /// Accusé « sort de l'écriture tranché » : résolu par la writer
    /// task APRÈS on_written (succès) ; droppé avec la ligne si elle
    /// ne part jamais (envoi impossible, file purgée au break, écriture
    /// en échec) — le receiver voit Err dans les deux cas. La
    /// continuation steer DOIT l'attendre avant de lire `delivered` :
    /// sans ça le verdict RPC peut être interprété pendant que le
    /// callback n'a pas encore armé le flag (#498 review).
    pub settled: Option<oneshot::Sender<()>>,
}

/// Rappel d'écriture + accusé pour `acp_request_on_written`.
pub(crate) struct WriteHook {
    /// Invoqué après write_all+flush réussi sur stdin.
    pub on_written: Box<dyn FnOnce() + Send>,
    /// Voir `StdinLine::settled`.
    pub settled: oneshot::Sender<()>,
}

/// Taille max d'une sortie inline dans un event — au-delà, le contenu
/// part en blob sur disque et l'event ne garde qu'un extrait.
const MAX_INLINE: usize = 32 * 1024;
/// Taille de l'extrait conservé dans l'event quand le contenu part en blob.
const EXCERPT: usize = 4 * 1024;
/// Bornes du handshake ACP (initialize / session/new|load) : un agent
/// qui ne répond jamais ne doit pas laisser le spawn pendu à vie — la
/// session restait « starting » sans que rien ne dise à quelle étape
/// le handshake en était (ni côté log ni côté client). Dépassé → même
/// traitement qu'un refus : kill du process + erreur nommant l'étape,
/// rejouée par spawn_attempts puis visible via spawn_fresh.
const HANDSHAKE_INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const HANDSHAKE_SESSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// session/load d'une très longue session native : le replay ACP peut
/// durer plusieurs minutes en émettant des session/update en continu,
/// ou passer des minutes à parser le store natif SANS rien émettre
/// (un agent vivant mais muet — #575). L'attente devient GLISSANTE —
/// chaque ligne reçue de l'agent (note_agent_event → watch.last_event)
/// la prolonge, et l'activité CPU du groupe de process compte aussi —
/// avec un plafond total : un agent muet ET inerte ou un load > MAX
/// reste borné (#269). Surchargeable par `[session_load]` dans
/// config.toml (SpawnHints.load_idle/load_max) ; ces constantes sont
/// le défaut compilé.
pub(crate) const HANDSHAKE_SESSION_IDLE: std::time::Duration = std::time::Duration::from_secs(300);
pub(crate) const HANDSHAKE_SESSION_MAX: std::time::Duration = std::time::Duration::from_secs(1800);

/// Bornes du session/load — fenêtre idle glissante + plafond absolu,
/// résolues depuis `[session_load]` (SpawnHints) ou les défauts.
#[derive(Clone, Copy)]
struct LoadBounds {
    idle: std::time::Duration,
    max: std::time::Duration,
}

impl Session {
    // -----------------------------------------------------------------------
    // Spawn / ACP
    // -----------------------------------------------------------------------

    /// Spawn avec retry : un premier essai qui échoue (agent qui meurt
    /// pendant initialize, verrou transitoire…) retente automatiquement.
    /// `skip_replay` : le journal local contient déjà l'historique de cette
    /// session native → les updates rejouées par session/load sont ignorées.
    /// Passer false après un rebind (journal reset) pour les journaliser.
    /// `spawn_cfg` : mode/modèle à ré-affirmer via ACP tant que
    /// `spawning` est encore vrai, donc avant tout drain ou envoi
    /// concurrent (le premier prompt voit la config demandée). Porté à la
    /// création (mode+model demandés, `quiet=false`) et aux respawns qui
    /// veulent forcer une valeur (resume/clear : le modèle, `quiet=true`
    /// — le mode est déjà couvert par l'env et le restage pending_config).
    /// Retour : Ok(true) spawn livré, Ok(false) supplanté en douceur — un
    /// kill/rebind a invalidé la génération après le handshake : la session
    /// appartient à un nouveau cycle (ni config, ni livraison, ni état).
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_agent(
        self: &Arc<Self>,
        command: &[String],
        envs: &HashMap<String, String>,
        resume_native_id: Option<String>,
        skip_replay: bool,
        mcp_servers: Value,
        spawn_cfg: Option<SpawnCfg>,
        hints: SpawnHints,
    ) -> Result<bool> {
        // Un seul spawn à la fois : un sleep pendant un réveil en vol
        // libère `waking`, et un nouvel envoi peut alors lancer un
        // second respawn — sans le lock les deux spawn_agent_once
        // s'exécuteraient en parallèle (handshakes ACP écrits dans le
        // stdin l'un de l'autre, stdin_tx/child en last-writer-wins).
        let _guard = self.spawn_lock.lock().await;
        // Shutdown armé (kill_all_session_trees — update/restart/
        // rollback/arrêt) : un spawn ici déposerait un arbre qu'aucune
        // passe de kill ne couvrirait avant process::exit (#546).
        // Vérifié sous le lock : un spawn déjà en vol est avorté par
        // l'invalidation de génération du kill_for_respawn.
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("daemon shutting down"));
        }
        // Binaire agent pour la sonde de consommation (#520 —
        // « devin » → sessions.db ACU/credits).
        self.note_agent_bin(command);
        // Override catalogue en vol : le `devin -r` tourne pendant que
        // le process acp est mort — un spawn ici créerait un acp
        // concurrent, exactement ce que le side-channel interdit.
        if self.catalogue_override_active() {
            return Err(anyhow::anyhow!("catalogue override in progress"));
        }
        // Le spawn attendu derrière le lock a livré un agent vivant :
        // respawner par-dessus le tuerait pour rien (deuxième réveil,
        // resume pendant un spawn).
        if self.is_alive() {
            // Marquage `spawning` posé en amont (réservation de place) : une
            // session vivante n'est pas en démarrage — ne pas le laisser bloqué.
            self.spawning.store(false, Ordering::SeqCst);
            return Ok(true);
        }
        // Nouveau process = nouveau cycle de livraison : retenue compact
        // et flag busy d'un éventuel tour mort avec l'ancien process.
        // La baseline compact repart à zéro : si le contexte repris est
        // déjà chaud, le premier usage_update live déclenchera (le seuil
        // se mesure au franchissement — un cycle d'agent neuf en refait
        // un, les updates rejoués par le load n'en font jamais).
        self.take_compact_hold();
        self.usage_seen.store(false, Ordering::SeqCst);
        self.busy.store(false, Ordering::SeqCst);
        // Nouveau process : aucune compaction native ne peut être « en
        // vol » d'un ancien cycle — le flag repart à zéro comme busy.
        self.agent_compacting.store(false, Ordering::SeqCst);
        // Idem pour l'activité background (#585) : elle appartient au
        // process tué — un drapeau survivant bloquerait le prochain
        // « idle » sans agent pour le solder.
        self.agent_bg_active.store(false, Ordering::SeqCst);
        // Nouveau process : aucun tool call ne peut être « en vol »
        // d'un ancien cycle — le watchdog ne doit pas lire une
        // attente fantôme.
        self.tool_inflight.lock().unwrap().clear();
        self.tool_inflight_bg.lock().unwrap().clear();
        self.tool_context.lock().unwrap().clear();
        // Idem pour les marques watchdog : un cancel/respawn d'un
        // cycle mort ne doit pas armer le suivant (#501).
        {
            let mut w = self.watch.lock().unwrap();
            w.cancel_sent = false;
            w.respawn_req = false;
        }
        // Fenêtre "pas encore prêt" : stdin posé tôt mais session/load pas
        // terminé — drain_queue/envois directs doivent rester en file.
        self.spawning.store(true, Ordering::SeqCst);
        // Nouvelles intentions externes de config pour CE spawn.
        self.spawn_user_cfg.lock().unwrap().clear();
        // Baseline de fraîcheur des annonces config_options pour le
        // settle final (spawn_agent) — même rôle que cfg_gen0 par
        // tentative dans spawn_agent_once.
        let cfg_gen0_spawn = self.config_gen.load(Ordering::SeqCst);
        // Skills agents embarqués : sync gérée des répertoires scannés
        // par le provider AVANT le process — le premier scan de skills
        // de l'agent doit déjà les voir. Best-effort : warn seulement,
        // jamais bloquant pour le spawn (skills.rs).
        crate::skills::sync(&hints.skills_roots);
        // Abandon du contexte natif demandé (« resume --fresh », bouton
        // client) : tout spawn repart en session/new — y compris un
        // spawn qui n'aurait capturé que plus tard l'ancien
        // native_session_id (file derrière le spawn_lock). Consommé
        // ici, sous le lock : une seule transition par demande.
        let resume_native_id = if self.force_new_context.swap(false, Ordering::SeqCst) {
            None
        } else {
            resume_native_id
        };
        // Marqueur « ce spawn recharge le contexte natif » — lu par
        // wait_revived_or_done APRÈS la fin du spawn (le prompt de
        // reprise post-crash n'appartient qu'à une vraie reprise,
        // pas à un /clear ni un --fresh — #575 review). Posé sous le
        // spawn_lock : toujours la valeur du spawn qui s'exécute.
        self.last_spawn_resume
            .store(resume_native_id.is_some(), Ordering::SeqCst);
        // L'opt-in compact (#504) pilote AUSSI la compaction native de
        // l'adaptateur (#525) : acp-claude lit ACPD_AUTO_COMPACT à
        // chaque spawn — la politique courante (session > agent >
        // global) s'applique donc à chaque (re)spawn du process.
        // Sans effet sur les autres adaptateurs (→ None).
        let envs_owned;
        let envs = match compact::native_compact_env(command.first(), self.compact_policy().enabled)
        {
            Some((k, v)) => {
                envs_owned = {
                    let mut e = envs.clone();
                    e.insert(k.to_string(), v.to_string());
                    e
                };
                &envs_owned
            }
            None => envs,
        };
        let r = self
            .spawn_attempts(
                command,
                envs,
                resume_native_id,
                skip_replay,
                mcp_servers,
                hints,
            )
            .await;
        // Shutdown armé PENDANT le spawn : la passe
        // kill_all_session_trees a pu déjà passer sur cette session
        // (son kill_for_respawn ne voit que le child du moment) — le
        // process qui vient d'être déposé échapperait à
        // process::exit. On solde nous-mêmes : killpg de l'arbre +
        // invalidation de génération (idempotent avec la passe).
        if self.shutdown.load(Ordering::SeqCst) {
            self.spawning.store(false, Ordering::SeqCst);
            self.kill_for_respawn().await;
            return Err(anyhow::anyhow!("daemon shutting down"));
        }
        // Config de création APPLIQUÉE sous le flag spawning : le drain
        // post-spawn (lancé juste après) et les envois extérieurs restent
        // en file tant que spawning est vrai — aucun tour ne peut partir
        // sous le mode par défaut devant la config demandée.
        if matches!(r, Ok(true)) {
            if let Some(cfg) = &spawn_cfg {
                self.apply_spawn_config(cfg.mode.as_deref(), cfg.model.as_deref(), cfg.quiet)
                    .await;
            }
            // Solde les demandes de config EXTERNES parquées pendant
            // la fenêtre de spawn qui sont arrivées APRÈS le drain du
            // handshake (attentes RPC d'apply_spawn_config, entrée
            // tardive) — toutes les clés, ordre model → mode →
            // options, puis re-affirmation des options par-modèle.
            self.settle_spawn_window_config(cfg_gen0_spawn).await;
            // Timeline config (#447) : une passe post-settle émet les
            // valeurs effectives initiales (annonce handshake) et les
            // diffs accumulés pendant le rejeu pending_config — les
            // push intermédiaires ont déjà émis les leurs.
            self.note_config_timeline();
        }
        self.spawning.store(false, Ordering::SeqCst);
        // Dérive de modèle annoncée PENDANT la fenêtre de spawn (le
        // settle ne couvre que les paires pending non tentées et un
        // seul passage de replay par itération) : solder le rejeu
        // d'options par-modèle armé — avant le drain, donc avant tout
        // prompt (#496).
        if matches!(r, Ok(true)) {
            self.flush_pending_config_replay().await;
        }
        // Drain post-spawn ici, flag retombé : lancé depuis
        // spawn_attempts (avant le store) la tâche pouvait casser sur
        // "spawn en vol" et les prompts en file n'étaient jamais livrés
        // (resume explicite, /clear — pas de second déclencheur).
        if matches!(r, Ok(true))
            && self.accepting_prompts()
            && !self.prompt_queue.lock().unwrap().is_empty()
        {
            self.spawn_drain();
        }
        r
    }

    async fn spawn_attempts(
        self: &Arc<Self>,
        command: &[String],
        envs: &HashMap<String, String>,
        resume_native_id: Option<String>,
        skip_replay: bool,
        mcp_servers: Value,
        hints: SpawnHints,
    ) -> Result<bool> {
        let mut last = anyhow::anyhow!("spawn not attempted");
        let sid = self.meta_snapshot().id;
        info!("[{sid}] spawn agent: {}", command.join(" "));
        // Génération attendue par tentative : spawn_agent_once incrémente
        // spawn_gen à son entrée. Un kill (sleep/clear/rebind) entre deux
        // essais la ferait dépasser — retenter produirait un agent sur un
        // contexte déjà supplanté.
        let mut expect = self.spawn_gen.load(Ordering::SeqCst);
        for attempt in 0..2 {
            // Shutdown armé entre deux tentatives : ne pas repartier
            // un process que la passe de kill ne reprendra pas.
            if self.shutdown.load(Ordering::SeqCst) {
                return Err(anyhow::anyhow!("daemon shutting down"));
            }
            // Une mise en sommeil pendant le spawn (ou pendant le backoff
            // d'un essai raté) arrête la boucle — pas de respawn : la
            // session appartient désormais à l'état "asleep". Ne vaut que
            // pour les reprises (session/load) : un /clear sur session
            // endormie doit repartir sur un contexte neuf.
            if resume_native_id.is_some() && self.meta_snapshot().state == "asleep" {
                return Err(anyhow::anyhow!("session went to sleep during spawn"));
            }
            expect += 1;
            if self.spawn_gen.load(Ordering::SeqCst) >= expect {
                return Err(anyhow::anyhow!("spawn superseded by a kill/rebind"));
            }
            match self
                .spawn_agent_once(
                    command,
                    envs,
                    resume_native_id.clone(),
                    skip_replay,
                    mcp_servers.clone(),
                    hints.clone(),
                )
                .await
            {
                Ok(delivered) => return Ok(delivered),
                Err(e) => {
                    warn!("[{sid}] spawn failed (attempt {}): {e:#}", attempt + 1);
                    last = e;
                    if attempt == 0 {
                        // Endormie pendant l'essai : pas de ligne "retry"
                        // trompeuse ni d'attente pour un arrêt volontaire.
                        if self.meta_snapshot().state == "asleep" {
                            return Err(anyhow::anyhow!("session went to sleep during spawn"));
                        }
                        // Timeout session/load : les bornes sont
                        // déterministes pour ce chargement — retenter à
                        // l'identique brûle un spawn pour le même mur
                        // (#575). On solde proprement au lieu de boucler.
                        if session_load_timeout(&format!("{last:#}")) {
                            self.emit(EventKind::sys(
                                "agent_init_no_retry",
                                serde_json::json!({ "err": format!("{last:#}") }),
                                format!(
                                    "session/load timed out — not retrying the same bounds ({last:#})"
                                ),
                            ));
                            return Err(last);
                        }
                        self.emit(EventKind::sys(
                            "agent_init_retry",
                            serde_json::json!({ "err": format!("{last:#}") }),
                            format!("agent exited during init — retry ({last:#})"),
                        ));
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                    }
                }
            }
        }
        error!("[{sid}] spawn aborted after 2 attempts: {last:#}");
        Err(last)
    }

    /// Réarme les refus définitifs (`config_rejected`) dont la valeur
    /// redevient RÉSOLVABLE sur la liste fraîchement annoncée : la
    /// marque tombe et la paire (k, v) — que meta.mode/model ne
    /// conserve plus après resync — est ré-insérée dans
    /// pending_config pour être rejouée (et appliquée si l'agent la
    /// confirme). Unknown/Ambiguous/liste vide = toujours non
    /// résolvable → la marque reste (sinon un passthrough sans garde
    /// re-bouclerait le warn).
    /// Appelée après chaque écriture fraîche de config_options /
    /// available_models / available_modes.
    pub(super) fn revive_rejected_config(&self) {
        // Deux phases : évaluer les valeurs HORS du lock config_rejected
        // (known_config_values prend meta — le reconcile tient meta
        // puis config_rejected, ordre inverse = deadlock).
        let snapshot: Vec<(String, String)> = {
            let rej = self.config_rejected.lock().unwrap();
            rej.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        if snapshot.is_empty() {
            return;
        }
        let mut rearm = Vec::new();
        let keep: std::collections::HashMap<String, String> = snapshot
            .into_iter()
            .filter(|(k, v)| {
                let known = self.known_config_values(k);
                if known.is_empty() {
                    return true; // rien à confirmer → marque conservée
                }
                match config::resolve_config_value(&known, v) {
                    config::Resolve::Hit(_) => {
                        rearm.push((k.clone(), v.clone()));
                        false
                    }
                    _ => true,
                }
            })
            .collect();
        if !rearm.is_empty() {
            {
                let mut m = self.meta.lock().unwrap();
                for (k, v) in &rearm {
                    m.pending_config.insert(k.clone(), v.clone());
                }
            }
            self.save_meta();
        }
        self.config_rejected
            .lock()
            .unwrap()
            // retain sur (k,v) exact : une marque posée entre le snapshot
            // et ici (autre cycle) n'est pas effacée à tort.
            .retain(|k, v| keep.get(k) == Some(v));
    }

    /// Vrai si `(config_id, valeur)` a déjà été soldé comme refus
    /// définitif — le reconcile saute alors le re-pending (le replay
    /// la re-échouerait à chaque spawn) et garde la valeur rapportée
    /// par l'agent dans meta.
    pub(super) fn config_rejected_has(&self, k: &str, v: &str) -> bool {
        self.config_rejected
            .lock()
            .unwrap()
            .get(k)
            .map(String::as_str)
            == Some(v)
    }

    /// Retour : Ok(true) agent prêt (session idle posée), Ok(false) le
    /// handshake a réussi mais un kill/rebind a supplanté la génération
    /// entre-temps — le nouveau cycle possède la session (rien à poser).
    async fn spawn_agent_once(
        self: &Arc<Self>,
        command: &[String],
        envs: &HashMap<String, String>,
        resume_native_id: Option<String>,
        skip_replay: bool,
        mcp_servers: Value,
        hints: SpawnHints,
    ) -> Result<bool> {
        // Nouvelle génération : tout reader d'un process précédent devient
        // périmé — son on_agent_exit ne touchera plus l'état partagé.
        let gen = self.spawn_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // Nouveau process = cycle propre : une mort annoncée par un
        // kill() antérieur (fork, delete, sleep, ou le kill_failed_spawn
        // de l'essai précédent — son exit sort de on_agent_exit AVANT
        // le swap et ne consommerait jamais le flag) ne doit pas
        // déteindre le crash éventuel de CE process. Reset PAR
        // TENTATIVE (spawn_attempts boucle jusqu'à 2 essais) : le flag
        // d'un kill en vol ne doit pas survivre au process suivant.
        self.expected_exit.store(false, Ordering::SeqCst);
        // Backend mort signalé par l'ancien cycle (adaptateur zombie,
        // #518) : le nouveau process est censé être vivant — les flags
        // repartent à zéro PAR TENTATIVE comme expected_exit. Une mort
        // du NOUVEAU backend (notice pendant le handshake) les
        // re-posera après ce point.
        self.agent_dead.store(false, Ordering::SeqCst);
        self.dead_respawn_req.store(false, Ordering::SeqCst);
        // Le token longue durée (setup-token #480) peut arriver via le
        // profil OU l'env du démon lui-même — dans les deux cas le
        // process n'utilise plus le fichier credentials : le flag
        // mémorise l'env effectif du spawn pour auth_race_risk.
        self.oauth_token_env.store(
            envs.get("CLAUDE_CODE_OAUTH_TOKEN")
                .map(|v| !v.is_empty())
                .unwrap_or(false)
                || std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
                    .map(|v| !v.is_empty())
                    .unwrap_or(false),
            Ordering::SeqCst,
        );
        // Baseline des annonces config_options : une liste jugée
        // « fraîche » au replay pending_config doit avoir été écrite
        // APRÈS ce point (réponse handshake ou event de ce spawn).
        let cfg_gen0 = self.config_gen.load(Ordering::SeqCst);
        // Un load tué en vol laisserait le flag vrai → les updates de la
        // session suivante seraient ignorées comme du replay. Idem pour
        // load_active (compteur + debounce meta) — un load avorté ne doit
        // pas laisser la session en mode « load » pour le spawn suivant.
        self.loading_replay.store(false, Ordering::SeqCst);
        self.load_active.store(false, Ordering::SeqCst);
        self.flush_meta_save();
        self.caps.resume_persist();
        let meta = self.meta_snapshot();
        let (cmd, args) = command.split_first().context("empty agent command")?;
        // argv[0] résolu à chaud (PATH effectif + dossiers usuels) : le
        // spawn emprunte le même binaire que celui qu'`available` a
        // validé — un agent installé après le boot, ou un argv[0] figé
        // par la résolution boot de `default_agents`, reste trouvable.
        // Repli sur le nom brut si rien ne résout (spawn → ENOENT
        // explicite, comme avant).
        let resolved = crate::server::misc::command_path(cmd);
        let cmd_os = resolved
            .as_ref()
            .map(|p| p.as_os_str())
            .unwrap_or_else(|| std::ffi::OsStr::new(cmd));
        // Groupe de processus dédié (pgid = pid du leader) : les
        // adaptateurs npm sont des arbres (wrapper node → binaire
        // natif) — killpg à la mort tue tout, pas seulement le leader
        // (#546). Le marqueur env permet au boot de reconnaître les
        // survivants d'un démon mort.
        let mut spawn_envs = envs.clone();
        let (mk, mv) = crate::procgroup::marker();
        spawn_envs.insert(mk.to_string(), mv);
        let mut command = Command::new(cmd_os);
        command
            .args(args)
            .current_dir(&meta.cwd)
            .envs(&spawn_envs)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        crate::procgroup::isolate(&mut command);
        let mut child = command.spawn().with_context(|| format!("spawn {cmd}"))?;

        let stdin = child.stdin.take().context("stdin")?;
        let stdout = child.stdout.take().context("stdout")?;
        let stderr = child.stderr.take().context("stderr")?;

        // Writer task
        let (tx, mut rx) = mpsc::unbounded_channel::<StdinLine>();
        {
            let mut stdin = stdin;
            tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    let written = stdin.write_all(msg.line.as_bytes()).await.is_ok()
                        && stdin.write_all(b"\n").await.is_ok();
                    if !written {
                        break;
                    }
                    let _ = stdin.flush().await;
                    // Remise effective (#498) : la ligne est dans le
                    // pipe de l'agent — le callback (bulle + delivered)
                    // passe AVANT l'accusé : une fois `settled` résolu,
                    // `delivered` fait foi. Les lignes non écrites
                    // (file abandonnée au break) voient leur sender
                    // droppé → le receiver se résout en Err.
                    if let Some(f) = msg.on_written {
                        f();
                    }
                    if let Some(tx) = msg.settled {
                        let _ = tx.send(());
                    }
                }
            });
        }
        *self.stdin_tx.lock().unwrap() = Some(tx);

        // Stderr -> journal au niveau déduit de la ligne
        // (logging::stderr_level) : les spans tracing internes de
        // l'agent (INFO/DEBUG/TRACE, très verbeux) sont déclassés en
        // debug ; warn/error/panic restent visibles.
        {
            let sid = meta.id.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    crate::logging::agent_stderr(&sid, &l);
                }
            });
        }

        // Reader task : dispatch responses / notifications / requests
        {
            let session = Arc::clone(self);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    session.handle_agent_line(&line, gen).await;
                }
                session.on_agent_exit(gen).await;
            });
        }

        let cpid = child.id();
        *self.child.lock().unwrap() = Some((child, cpid));
        // Surveillance de sortie du leader : l'EOF stdout peut ne
        // jamais arriver si un descendant hérite du pipe — try_wait
        // périodique détecte la mort du process et emprunte le même
        // chemin de nettoyage que la fin du reader (killpg de
        // l'arbre, #546). try_wait moissonne le child : le pid
        // stocké dans le slot garde la base du killpg dans
        // on_agent_exit.
        {
            let session = Arc::clone(self);
            let watched_pid = cpid;
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    // Génération périmée (respawn) : le slot child
                    // appartient au process de remplacement — ne pas
                    // le surveiller, un watcher dédié est déjà posé.
                    // Le pid surveillé doit aussi correspondre : un
                    // try_wait sur le child du successeur le
                    // moissonnerait prématurément.
                    if session.spawn_gen.load(Ordering::SeqCst) != gen {
                        break;
                    }
                    let exited = {
                        let mut slot = session.child.lock().unwrap();
                        match slot.as_mut() {
                            Some((c, pid)) if *pid == watched_pid => {
                                matches!(c.try_wait(), Ok(Some(_)))
                            }
                            _ => break,
                        }
                    };
                    if exited {
                        session.on_agent_exit(gen).await;
                        break;
                    }
                }
            });
        }
        // Un kill a pu atterrir pendant Command::spawn (sleep, clear,
        // rebind) — avant que le child soit posé, il n'y avait rien à
        // prendre : le process serait resté vivant sur un contexte
        // supplanté. Kill + bail ; la boucle ne retentera pas (check de
        // génération en tête).
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            self.kill_for_respawn().await;
            bail!("spawn superseded (kill during spawn)");
        }

        // Progression visible côté client : entre le spawn et
        // « agent started » il peut s'écouler des dizaines de secondes
        // (initialize + session/new) — sans cette ligne le chat semble
        // figé pendant le handshake.
        self.emit(EventKind::sys(
            "agent_launch",
            serde_json::json!({}),
            "agent launched — ACP handshake…",
        ));
        // ACP handshake : initialize puis session/new|load. Un échec ne
        // doit pas laisser le process vivant — sinon is_alive() ment
        // (agent initialisé mais sans session liée : les envois
        // répondent « Session not found » et resume_session répond
        // « already » sans jamais réparer) → kill silencieux, l'état
        // final est décidé par l'appelant du spawn.
        let hs = self
            .acp_handshake(
                &meta,
                resume_native_id.clone(),
                skip_replay,
                mcp_servers,
                hints.acp_meta.as_ref(),
                LoadBounds {
                    idle: hints.load_idle.unwrap_or(HANDSHAKE_SESSION_IDLE),
                    max: hints.load_max.unwrap_or(HANDSHAKE_SESSION_MAX),
                },
            )
            .await;
        let (resp, supports_load, fell_back) = match hs {
            Ok(v) => v,
            Err(e) => {
                self.kill_failed_spawn(gen).await;
                return Err(e);
            }
        };
        // Le marqueur « vraie reprise » se confirme ici : un repli
        // session/new (fell_back) ou un agent sans loadSession laisse
        // un contexte frais — wait_revived_or_done n'y enverra pas le
        // prompt « continue please » de l'ancien contexte (#575 review).
        self.last_spawn_resume.store(
            resume_native_id.is_some() && supports_load && !fell_back,
            Ordering::SeqCst,
        );

        if let Some(sid) = resp.get("sessionId").and_then(Value::as_str) {
            let mut m = self.meta.lock().unwrap();
            m.native_session_id = Some(sid.to_string());
        }
        // Modes disponibles éventuels — annonce fraîche de ce spawn,
        // comptée pour la fraîcheur du drop définitif pending_config.
        if let Some(modes) = resp.get("modes") {
            let mut m = self.meta.lock().unwrap();
            if let Some(cur) = modes.get("currentModeId").and_then(Value::as_str) {
                m.mode = Some(cur.to_string());
            }
            if let Some(av) = modes.get("availableModes").and_then(Value::as_array) {
                m.available_modes = av
                    .iter()
                    .filter_map(|x| x.get("id").and_then(Value::as_str).map(String::from))
                    .collect();
            }
            self.config_gen.fetch_add(1, Ordering::SeqCst);
        }
        // Capacité session/load persistée : le chemin catalogue-only
        // (store provider indexé par sid) n'a de sens que si l'agent
        // sait recharger une session — sinon chaque spawn fait un
        // session/new et l'override ne peut jamais suivre le sid.
        // Persisté AVANT le parsing models/configOptions : si l'agent
        // s'avère sans load, une provenance « catalogue » (modèle
        // stagé sur une session jamais spawnée) est aussitôt repassée
        // à "announced" — les valeurs clampées rapportées ci-dessous
        // sont alors écrites dans meta au lieu de rester masquées.
        let load_changed = {
            let mut m = self.meta.lock().unwrap();
            let mut changed = m.supports_load != Some(supports_load);
            m.supports_load = Some(supports_load);
            if !supports_load && m.model_source.as_deref() == Some("catalogue") {
                m.model_source = Some("announced".into());
                m.model = None;
                changed = true;
            }
            changed
        };
        if load_changed {
            self.save_meta();
        }
        // Modèles disponibles éventuels
        if let Some(models) = resp.get("models") {
            let mut m = self.meta.lock().unwrap();
            if let Some(cur) = models.get("currentModelId").and_then(Value::as_str) {
                // Source catalogue : currentModelId rapporte la valeur
                // clampée/annoncée — ne pas écraser l'uid demandé.
                if m.model_source.as_deref() != Some("catalogue") {
                    m.model = Some(cur.to_string());
                }
            }
            if let Some(av) = models.get("availableModels").and_then(Value::as_array) {
                m.available_models = av
                    .iter()
                    .filter_map(|x| {
                        x.get("modelId")
                            .or_else(|| x.get("id"))
                            .and_then(Value::as_str)
                            .map(String::from)
                    })
                    .collect();
                // Modèles « extra » du profil (ex. Fable de
                // claude-code-acp, hors annonce ACP) : fusionnés à la
                // liste rapportée — set_model les accepte tels quels.
                for v in &hints.extra_models {
                    if !m.available_models.contains(v) {
                        m.available_models.push(v.clone());
                    }
                }
            } else if !hints.extra_models.is_empty() {
                // L'agent n'annonce aucune liste : les extras seuls
                // constituent la liste affichable.
                for v in &hints.extra_models {
                    if !m.available_models.contains(v) {
                        m.available_models.push(v.clone());
                    }
                }
            }
            self.config_gen.fetch_add(1, Ordering::SeqCst);
        }
        // Choix advisor du profil : resynchronisés à chaque spawn —
        // une session créée avant l'ajout de la clé `advisor_models`
        // (ou sur un profil retouché) voit le sélecteur sans recréation.
        {
            let mut m = self.meta.lock().unwrap();
            if m.advisor_models != hints.advisor_models {
                m.advisor_models = hints.advisor_models.clone();
                drop(m);
                self.save_meta();
            }
        }
        // Options de config directement dans la réponse session/new|load
        // (Devin les envoie normalement via config_option_update, mais après
        // un session/load la réponse peut les porter elle-même).
        if let Some(opts) = resp.get("configOptions").and_then(Value::as_array) {
            let parsed: Vec<proto::ConfigOption> = opts
                .iter()
                .filter_map(|o| serde_json::from_value::<proto::ConfigOption>(o.clone()).ok())
                .collect();
            if !parsed.is_empty() {
                let mut m = self.meta.lock().unwrap();
                for o in &parsed {
                    match o.id.as_str() {
                        "mode" => m.mode = Some(o.current_value.clone()),
                        // Source catalogue : l'agent rapporte la valeur
                        // clampée (annoncée) — meta.model garde l'uid
                        // demandé, sinon la provenance deviendrait
                        // incohérente avec ce que le store applique.
                        "model" if m.model_source.as_deref() == Some("catalogue") => {}
                        "model" => m.model = Some(o.current_value.clone()),
                        _ => {}
                    }
                }
                m.config_options = parsed.clone();
                // Source catalogue : current_value rapporte la valeur
                // clampée — aligner sur l'uid catalogue pour que le
                // client voie la valeur réellement demandée.
                if m.model_source.as_deref() == Some("catalogue") {
                    if let Some(want) = m.model.clone() {
                        if let Some(o) = m.config_options.iter_mut().find(|o| o.id == "model") {
                            o.current_value = want;
                        }
                    }
                }
                // Liste fraîchement annoncée dans CETTE réponse — borne
                // la fraîcheur pour le drop définitif du replay
                // pending_config (uniquement si la liste a été
                // réellement réécrite : une annonce vide ne doit pas
                // valider la liste persistée).
                self.config_gen.fetch_add(1, Ordering::SeqCst);
                // #471 — annonce agent : alimente la source « rapporté »
                // utilisée par expire_config_verify (jamais les
                // écritures optimistes de meta.config_options).
                *self.config_reported.lock().unwrap() = parsed.clone();
                self.config_reported_gen.fetch_add(1, Ordering::SeqCst);
            }
            // #471 — cette annonce départage les valeurs modèle
            // demandées dont l'application n'a pas été confirmée
            // (set_model sans read-back, set_config_option sans
            // configOptions en réponse) : rapporté ≠ demandé →
            // sysline config_mismatch, rapporté = demandé → soldé.
            self.check_config_verify(&parsed);
        }
        // Une annonce fraîche peut rendre résoluble une valeur soldée
        // comme refus définitif → la marque tombe, la clé repassera
        // par pending_config au reconcile ci-dessous.
        self.revive_rejected_config();
        self.save_meta();
        // Capacités du profil : chaque handshake enrichit le cache démon
        // (agent_caps.json — selects du dialogue nouvelle session,
        // refresh_agent_caps). No-op si l'agent n'a rien annoncé.
        self.caps
            .harvest(&meta.agent, &crate::caps::caps_from_new_resp(&resp));
        // Un kill (sleep/clear/respawn concurrent) a invalidé la génération
        // pendant le handshake : le process vient d'être tué — ni line de
        // spawn, ni replay de config, ni "idle" (ils pollueraient le cycle
        // qui a pris le relais ; la config reste en pending_config pour le
        // prochain spawn).
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            return Ok(false);
        }
        if fell_back {
            // session/load perdu → session/new : nouveau contexte
            // natif — la consommation repart à zéro (#520), sinon la
            // pastille garderait le coût de l'ancienne conversation
            // tant que la nouvelle ne rapporte rien.
            self.reset_consumption();
        }
        // Sonde consommation post-handshake (#520) : une session
        // reprise/rebound affiche son cumul sans attendre le prochain
        // tour — le TTL a été réarmé par reset_consumption le cas
        // échéant ; no-op hors devin ou sous le TTL.
        self.maybe_probe_consumption(false);
        let (code, params, text) = match (resume_native_id.is_some(), fell_back) {
            (_, true) => (
                "agent_respawned_fresh",
                serde_json::json!({}),
                "agent respawned (native session lost — fresh context)".to_string(),
            ),
            (true, false) => {
                let n = self.replay_seen.load(Ordering::SeqCst);
                if n > 0 {
                    (
                        "agent_respawned",
                        serde_json::json!({ "n": n, "load": supports_load }),
                        format!(
                            "agent respawned (session/load={supports_load}, resumed — {n} events replayed)"
                        ),
                    )
                } else {
                    (
                        "agent_respawned",
                        serde_json::json!({ "load": supports_load }),
                        format!("agent respawned (session/load={supports_load}, resumed)"),
                    )
                }
            }
            (false, _) => (
                "agent_started",
                serde_json::json!({}),
                "agent started".to_string(),
            ),
        };
        self.emit(EventKind::sys(code, params, text));
        // Config demandée pendant que l'agent était mort : rejouer maintenant
        // (modèle/mode choisis hors-ligne appliqués au resume).
        // Réconciliation post-handshake : la valeur DEMANDÉE (snapshot
        // pré-spawn) prime sur ce que l'agent rapporte. Un session/load
        // peut restaurer le mode/modèle persisté côté agent en ignorant
        // l'env de spawn (DEVIN_PERMISSION_MODE…) — un agent endormi en
        // bypass repartait alors en mode par défaut, et le mode rapporté
        // écrasait meta.mode (spawn_args/env faux pour tous les réveils
        // suivants). Un mode ACP-only omis de l'env par env_mode n'a
        // jamais été posé non plus. Tout mismatch est re-poussé via
        // pending_config (set_config_option / set_mode au drain) et
        // meta.mode/model restaurés sur la valeur demandée ; le skip
        // évite l'appel redondant quand session/load l'avait restauré.
        {
            let mut m = self.meta.lock().unwrap();
            if let Some(want) = meta.mode.clone() {
                // "" n'est pas un mode poussable (apply_spawn_config le
                // filtre déjà) — sans garde, il bouclerait un set_mode
                // en échec à chaque spawn. Une valeur soldée comme refus
                // définitif n'est ni re-pendue ni restaurée dans meta :
                // le handshake a déjà posé la valeur rapportée par
                // l'agent (currentModeId), qui fait foi.
                if !want.is_empty()
                    && m.mode.as_deref() != Some(want.as_str())
                    && !self.config_rejected_has("mode", &want)
                    && !m.pending_config.contains_key("mode")
                {
                    m.pending_config.insert("mode".into(), want.clone());
                    m.mode = Some(want);
                }
            }
            if let Some(want) = meta.model.clone() {
                // model_source="catalogue" : la valeur est posée par le
                // side-channel (model_override_cmd), l'agent la reporte
                // clampée — la re-pousser par pending_config/set_config_
                // option serait un refus ACP garanti en boucle. On garde
                // meta.model tel quel (c'est la valeur demandée).
                if !want.is_empty()
                    && m.model_source.as_deref() != Some("catalogue")
                    && m.model.as_deref() != Some(want.as_str())
                    && !self.config_rejected_has("model", &want)
                    && !m.pending_config.contains_key("model")
                {
                    m.pending_config.insert("model".into(), want.clone());
                    m.model = Some(want);
                }
            }
            // Conditions de session posées en live (thought_level…) :
            // ni l'env ni le handshake ne les portent — re-poussées à
            // chaque spawn tant que la valeur rapportée diffère de la
            // voulue (desired_config, sticky par nature).
            let desired: Vec<(String, String)> = m
                .desired_config
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (k, v) in desired {
                let reported = m
                    .config_options
                    .iter()
                    .find(|o| o.id == k)
                    .map(|o| o.current_value.as_str());
                if reported != Some(v.as_str()) && !self.config_rejected_has(&k, &v) {
                    // Une valeur déjà soldée comme refus définitif n'est
                    // pas re-pendée : le replay la re-échouerait à chaque
                    // spawn (boucle de warn). revive_rejected_config la
                    // ré-arme si une annonce fraîche la rend résolvable.
                    m.pending_config.insert(k, v);
                }
            }
        }
        self.save_meta();
        // Ordre de rejeu : le modèle D'ABORD — certaines config_options
        // (thought_level chez Devin) sont par-modèle : les pousser avant
        // le set model les verrait évaluées contre l'ancien modèle (valeurs
        // hors liste → refus, ou niveau perdu). pending_config est une
        // HashMap : sans tri, l'ordre de drain est arbitraire.
        let mut pending: Vec<(String, String)> =
            { self.meta.lock().unwrap().pending_config.drain().collect() };
        pending.sort_by_key(|(k, _)| match k.as_str() {
            "model" => 0,
            "mode" => 1,
            _ => 2,
        });
        if !pending.is_empty() {
            self.save_meta(); // persiste la map vidée même si les appels échouent
        }
        for (k, v) in pending {
            // Retry = échec transitoire : la paire retourne en
            // pending_config — retentée une fois par le settle final
            // de spawn_agent dans la même fenêtre de spawn.
            if matches!(
                self.settle_pending_entry(&k, &v, cfg_gen0).await,
                PendingSettle::Retry
            ) {
                // Une intention plus récente a pu parquer pour la même
                // clé pendant le RPC : ne pas l'écraser avec l'ancienne
                // valeur — la nouvelle sera soldée par le settle final.
                self.meta
                    .lock()
                    .unwrap()
                    .pending_config
                    .entry(k)
                    .or_insert(v);
            }
        }
        if !self.meta.lock().unwrap().pending_config.is_empty() {
            self.save_meta();
        }
        // Reset de cycle : un spawn réussi solde la trace d'erreur
        // d'un éventuel cycle précédent (respawn, /clear, réveil) et
        // lève la retenue — le drain post-spawn livrera la file.
        self.take_error_hold();
        // Backend mort PENDANT le handshake (ex. claude meurt en plein
        // replay session/load, #518) : le spawn ne doit PAS être soldé
        // comme un succès — sinon la session finirait « idle » avec
        // last_error effacé et dead_respawn_req peut-être déjà
        // consommé par un tick watchdog pendant la fenêtre spawning
        // (demande définitivement perdue). On ré-affirme la mort :
        // req ré-armée pour le prochain tick, last_error dead
        // restauré après le clear, état error au lieu d'idle.
        if self.agent_dead.load(Ordering::SeqCst) {
            self.clear_last_error();
            self.note_agent_dead("agent backend exited during spawn");
            self.set_state("error");
            return Ok(true);
        }
        self.clear_last_error();
        // Solde de spawn conscient du signal background (#585) : une
        // task/sidechain reprise PENDANT le session/load a pu armer
        // agent_bg_active — « working », pas « idle » (review #652).
        self.settle_bg_end(Some("working"));
        Ok(true)
    }

    /// Solde une entrée `pending_config` `(k, v)` : applique la valeur
    /// via le canal idoine (config_option annoncée puis setter dédié
    /// pour model/mode) et classe l'issue — `Done` (appliquée, ou
    /// refus DÉFINITIF soldé : la valeur est absente de la liste
    /// fraîchement annoncée ce spawn, la re-pendre bouclerait le warn
    /// à chaque spawn) ; `Retry` (transitoire : agent pas prêt,
    /// transport, rate-limit — l'appelant la garde en pending_config
    /// pour le prochain spawn). N'émet jamais l'Error brut de
    /// set_config_option : l'échec est soldé ici avec son propre
    /// compte-rendu.
    async fn settle_pending_entry(
        self: &Arc<Self>,
        k: &str,
        v: &str,
        cfg_gen0: u64,
    ) -> PendingSettle {
        let r = match k {
            // model/mode : d'abord la config_option annoncée, puis le
            // setter dédié en repli. Le repli n'a pas toujours de
            // garde-fou (set_mode envoie la valeur brute) — un refus
            // de résolution au 1er essai sur liste fraîche reste
            // définitif même si le repli échoue pour une autre raison.
            id @ ("model" | "mode") => {
                // Essai silencieux : l'échec du 1er essai est enchaîné
                // par le setter dédié — un agent sans
                // session/set_config_option (claude-code-acp) ne doit
                // pas laisser d'erreur rouge quand le repli réussit.
                match self.set_config_option_quiet(id, v).await {
                    Ok(()) => Ok(()),
                    Err(e1) => {
                        let e1_res = config::is_resolution_error(&format!("{e1:#}"));
                        let fb = if id == "model" {
                            self.set_model_live(v).await.map(|_| ())
                        } else {
                            self.set_mode_live(v).await
                        };
                        match fb {
                            Ok(()) => Ok(()),
                            Err(e2) => {
                                let fresh = self.config_gen.load(Ordering::SeqCst) != cfg_gen0;
                                if fresh && e1_res {
                                    Err(e1)
                                } else {
                                    Err(e2)
                                }
                            }
                        }
                    }
                }
            }
            // Rejeu interne : silencieux — l'échec est soldé par le
            // bloc Err ci-dessous (re-pend ou refus définitif) avec
            // son propre event ; l'Error de set_config_option serait
            // un doublon.
            _ => self.set_config_option_quiet(k, v).await,
        };
        match r {
            Ok(()) => {
                self.config_rejected.lock().unwrap().remove(k);
                PendingSettle::Done
            }
            Err(e) => {
                let fresh = self.config_gen.load(Ordering::SeqCst) != cfg_gen0;
                let definitive = fresh && config::is_resolution_error(&format!("{e:#}"));
                if definitive {
                    // meta.mode/model reflètent la valeur DEMANDÉE (le
                    // reconcile la restaure) — resynchroniser sur le
                    // current_value annoncé pour que la session soit
                    // affichée/relancée sur ce qui tourne vraiment.
                    {
                        let mut m = self.meta.lock().unwrap();
                        if k == "model" || k == "mode" {
                            let cur = m
                                .config_options
                                .iter()
                                .find(|o| o.id == k || o.category == k)
                                .map(|o| o.current_value.clone());
                            if let Some(v) = cur {
                                if k == "model" {
                                    m.model = Some(v);
                                } else {
                                    m.mode = Some(v);
                                }
                            }
                        }
                    }
                    self.save_meta();
                    self.note_config_timeline();
                    let mut rej = self.config_rejected.lock().unwrap();
                    if rej.get(k).map(String::as_str) != Some(v) {
                        rej.insert(k.to_string(), v.to_string());
                        drop(rej);
                        self.emit(EventKind::sys(
                            "config_dropped",
                            serde_json::json!({
                                "id": k, "value": v, "err": format!("{e:#}"),
                            }),
                            format!(
                                "config {k}={v} dropped — definitive agent refusal \
                                 (value outside announced list): {e:#}"
                            ),
                        ));
                    }
                    PendingSettle::Done
                } else {
                    self.emit(EventKind::Error {
                        message: format!("deferred config {k}={v}: {e:#}"),
                    });
                    PendingSettle::Retry
                }
            }
        }
    }

    /// Solde les demandes de config EXTERNES parquées pendant la
    /// fenêtre de spawn (`config_parked` → pending_config) qui sont
    /// arrivées APRÈS le drain du handshake — pendant les RPC
    /// d'apply_spawn_config, entre deux entries du drain, ou pendant
    /// un replay. `spawning` est encore vrai : les nouveaux appels
    /// continuent de parquer et chaque passe les reprend tant qu'elles
    /// ne sont pas déjà tentées (une paire en échec transitoire n'est
    /// PAS retentée — elle attend le prochain spawn). Le replay des
    /// options par-modèle est DANS la boucle : un set model de la
    /// passe les a remises à leur défaut, et ses propres RPC peuvent
    /// laisser parquer de nouvelles demandes — on ne sort que quand
    /// une passe complète (settle + replay) ne révèle plus de paire
    /// non tentée, ce qui synchronise la fin du settle avec le
    /// relâchement du flag `spawning` par l'appelant.
    async fn settle_spawn_window_config(self: &Arc<Self>, cfg_gen0: u64) {
        let mut attempted: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        loop {
            // Ordre de rejeu : modèle D'ABORD (les options par-modèle
            // sont évaluées contre lui), mode, puis le reste — même
            // tri que le drain du handshake.
            let batch: Vec<(String, String)> = {
                let m = self.meta.lock().unwrap();
                let mut v: Vec<(String, String)> = m
                    .pending_config
                    .iter()
                    .map(|(k, x)| (k.clone(), x.clone()))
                    .filter(|p| !attempted.contains(p))
                    .collect();
                v.sort_by_key(|(k, _)| match k.as_str() {
                    "model" => 0,
                    "mode" => 1,
                    _ => 2,
                });
                v
            };
            for (k, v) in batch {
                attempted.insert((k.clone(), v.clone()));
                // Remplacée par une demande plus récente entre la
                // lecture et l'application → l'ancienne est sautée,
                // la nouvelle sera prise à la passe suivante.
                let current = self.meta.lock().unwrap().pending_config.get(&k).cloned();
                if current.as_deref() != Some(v.as_str()) {
                    continue;
                }
                if matches!(
                    self.settle_pending_entry(&k, &v, cfg_gen0).await,
                    PendingSettle::Done
                ) {
                    let mut m = self.meta.lock().unwrap();
                    if m.pending_config.get(&k).map(String::as_str) == Some(v.as_str()) {
                        m.pending_config.remove(&k);
                    }
                }
            }
            // Le replay émet des RPC pendant que `spawning` est vrai :
            // une demande externe peut parquer pendant l'attente —
            // revérifier APRÈS et reprendre tant qu'il reste des paires
            // non tentées (une paire en échec transitoire, déjà tentée,
            // attend le prochain spawn). Sans ça une demande arrivée
            // pendant le DERNIER replay restait pendante jusqu'au
            // prochain spawn alors que le 1er prompt pouvait partir.
            self.replay_model_scoped_config().await;
            let pending_left = {
                let m = self.meta.lock().unwrap();
                m.pending_config
                    .iter()
                    .map(|(k, x)| (k.clone(), x.clone()))
                    .any(|p| !attempted.contains(&p))
            };
            if !pending_left {
                break;
            }
        }
        if !self.meta.lock().unwrap().pending_config.is_empty() {
            self.save_meta();
        }
    }

    /// Fin du session/load (succès, erreur ou kill) : sort du mode
    /// replay + load, puis solde les meta sales accumulées pendant le
    /// load — une seule écriture meta.json finale au lieu d'une par
    /// event méta rejoué (#271).
    /// Un load « refill » (skip_replay=false — fork/rebind :
    /// le journal a été reconstruit depuis le replay, ses events
    /// n'ayant PAS été broadcastés, #300) se termine par le marqueur
    /// `history_replayed` : les clients abonnés rechargent la queue
    /// du journal au lieu d'avoir rendu le transcript au fil de l'eau.
    pub(super) fn end_load_replay(&self) {
        // Refill = load actif SANS skip_replay : le journal a été
        // rempli par le replay (capturé AVANT de lever les flags).
        let refill =
            self.load_active.load(Ordering::SeqCst) && !self.loading_replay.load(Ordering::SeqCst);
        // Flush du texte rejoué tamponné PENDANT que la suppression
        // broadcast est encore active : il est journalisé mais pas
        // poussé — le client le récupère via la queue rechargée au
        // marqueur (sinon ce dernier chunk Live arriverait juste
        // avant le reload).
        self.flush_text();
        self.load_active.store(false, Ordering::SeqCst);
        self.loading_replay.store(false, Ordering::SeqCst);
        self.flush_meta_save();
        self.caps.resume_persist();
        if refill {
            let n = self.replay_seen.load(Ordering::SeqCst);
            self.emit(EventKind::HistoryReplayed { events: n });
        }
    }

    /// Un update session/update de plus pendant le load : progression
    /// visible côté utilisateur — sysline « … N events rejoués » toutes
    /// les ~10 s. L'état « starting » seul ne dit rien pendant un
    /// chargement de plusieurs minutes ; l'utilisateur doit voir que ça
    /// avance (et pouvoir choisir d'abandonner le contexte natif,
    /// #271).
    pub(super) fn note_load_progress(&self) {
        let n = self.replay_seen.fetch_add(1, Ordering::SeqCst) + 1;
        let mut at = self.replay_report_at.lock().unwrap();
        if at.elapsed() < std::time::Duration::from_secs(10) {
            return;
        }
        *at = std::time::Instant::now();
        drop(at);
        // emit_live : pendant un replay « refill » le contenu est
        // journal-only (#300) mais la progression, elle, reste visible.
        self.emit_live(EventKind::sys(
            "load_long",
            serde_json::json!({ "n": n }),
            format!("very long native session — loading context… {n} events replayed"),
        ));
    }

    /// Abandon du contexte natif demandé (« resume --fresh », bouton
    /// client) : le prochain spawn_agent repart en session/new quoi
    /// qu'il arrive — y compris un spawn déjà en file derrière le
    /// spawn_lock qui aurait capturé l'ancien native_session_id.
    pub fn force_new_context(&self) {
        self.force_new_context.store(true, Ordering::SeqCst);
    }

    /// Handshake ACP d'un process frais : `initialize`, puis
    /// `session/load` quand une session native est à reprendre et que
    /// l'agent l'annonce, sinon `session/new`.
    /// Un session/load dont la session n'est plus résolvable côté agent
    /// (store vidé par un restart, id jamais persisté, erreur interne…)
    /// dégrade en `session/new` sur le MÊME process : la session démon
    /// garde son journal, l'agent repart sur un contexte neuf — la ligne
    /// système émise ici le rend visible au lieu d'une erreur fatale qui
    /// laissait la session inutilisable à vie. Seules les erreurs qui
    /// signalent une session encore VERROUILLÉE ailleurs (« already
    /// open », TUI, autre démon) restent fatales : un repli silencieux
    /// masquerait un vrai conflit — et la boucle de retry du fork
    /// compte dessus.
    /// Retour : (réponse session/new|load, supports_load, fell_back).
    /// `acp_meta` : objet `_meta` additionnel injecté dans les params
    /// session/new|load (options propres à l'adaptateur — voir
    /// SpawnHints, construit côté serveur depuis le profil).
    /// Chaque étape est tracée dans le log démon (initiate → ok, durée)
    /// et bornée : un agent muet sur session/new laissait le spawn
    /// pendu sans trace de où il en était — le blocage est maintenant
    /// localisable à la lecture du journal.
    async fn acp_handshake(
        &self,
        meta: &SessionMeta,
        resume_native_id: Option<String>,
        skip_replay: bool,
        mcp_servers: Value,
        acp_meta: Option<&Value>,
        load: LoadBounds,
    ) -> Result<(Value, bool, bool)> {
        let t_all = std::time::Instant::now();
        info!("[{}] handshake: initialize…", meta.id);
        let t0 = std::time::Instant::now();
        let init = self
            .acp_request_bounded(
                "initialize",
                acp::initialize_params(),
                HANDSHAKE_INIT_TIMEOUT,
            )
            .await
            .context("initialize")?;
        info!(
            "[{}] handshake: initialize ok in {} ms",
            meta.id,
            t0.elapsed().as_millis()
        );
        let agent_caps = init.get("agentCapabilities").cloned().unwrap_or(json!({}));
        let supports_load = agent_caps
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let (Some(native), true) = (resume_native_id, supports_load) {
            self.loading_replay.store(skip_replay, Ordering::SeqCst);
            // Load en vol : progression comptée + meta saves différées
            // (end_load_replay les solde — une seule écriture finale).
            self.load_active.store(true, Ordering::SeqCst);
            self.replay_seen.store(0, Ordering::SeqCst);
            self.caps.pause_persist();
            *self.replay_report_at.lock().unwrap() = std::time::Instant::now();
            info!("[{}] handshake: session/load…", meta.id);
            // Progression visible : un load long ne doit pas laisser le
            // chat figé sur « starting » pendant des minutes (#269) —
            // le compteur d'updates rejoués (#271) précise l'avancement.
            // emit_live : elle doit passer même en replay « refill »
            // (le contenu, lui, est journal-only — #300).
            self.emit_live(EventKind::sys(
                "load_resume",
                serde_json::json!({}),
                "resuming the native session — loading context…",
            ));
            let t0 = std::time::Instant::now();
            let r = self
                .acp_request_active(
                    "session/load",
                    acp::session_load_params(&native, &meta.cwd, mcp_servers.clone(), acp_meta),
                    load.idle,
                    load.max,
                )
                .await;
            self.end_load_replay();
            match r {
                Ok(v) => {
                    // replay_seen = updates session/update reçues pendant
                    // le load ; last_seq = taille du journal local —
                    // le couple documente la corrélation coût/taille
                    // pour le diagnostic session/load (#507).
                    info!(
                        "[{}] handshake: session/load ok in {} ms ({} updates rejouées, journal {} events)",
                        meta.id,
                        t0.elapsed().as_millis(),
                        self.replay_seen.load(Ordering::SeqCst),
                        self.journal.last_seq()
                    );
                    Ok((v, supports_load, false))
                }
                Err(e) => {
                    // Backend mort pendant le load (#518) : la notice
                    // agent_process_exited a posé agent_dead — replier
                    // sur session/new perdrait le contexte natif et le
                    // backend « frais » recréé dans le même adaptateur
                    // zombie serait condamné par le garde-fou
                    // post-handshake. Propager : le spawn échoue,
                    // dead_respawn_req reste armée, le respawn borné
                    // retente le load avec le même native_session_id.
                    if self.agent_dead() {
                        return Err(e).context("session/load (backend dead)");
                    }
                    if load_err_keeps_native(&format!("{e:#}")) {
                        return Err(e).context("session/load");
                    }
                    warn!(
                        "[{}] session/load impossible ({e:#}) — falling back to session/new",
                        meta.id
                    );
                    self.emit(EventKind::sys(
                        "native_lost_fresh",
                        serde_json::json!({ "err": format!("{e}") }),
                        format!("native session lost ({e}) — agent relaunched on a fresh context"),
                    ));
                    info!("[{}] handshake: session/new (repli)…", meta.id);
                    let t0 = std::time::Instant::now();
                    let v = self
                        .acp_request_bounded(
                            "session/new",
                            acp::session_new_params(&meta.cwd, mcp_servers, acp_meta),
                            HANDSHAKE_SESSION_TIMEOUT,
                        )
                        .await
                        .context("session/new (fallback after session/load)")?;
                    info!(
                        "[{}] handshake: session/new ok in {} ms",
                        meta.id,
                        t0.elapsed().as_millis()
                    );
                    Ok((v, supports_load, true))
                }
            }
        } else {
            info!("[{}] handshake: session/new…", meta.id);
            let t0 = std::time::Instant::now();
            let v = self
                .acp_request_bounded(
                    "session/new",
                    acp::session_new_params(&meta.cwd, mcp_servers, acp_meta),
                    HANDSHAKE_SESSION_TIMEOUT,
                )
                .await
                .context("session/new")?;
            info!(
                "[{}] handshake: session/new ok in {} ms",
                meta.id,
                t0.elapsed().as_millis()
            );
            Ok((v, supports_load, false))
        }
        .map(|(v, sl, fb)| {
            info!(
                "[{}] handshake done in {} ms",
                meta.id,
                t_all.elapsed().as_millis()
            );
            (v, sl, fb)
        })
    }

    /// Tue le process laissé par un handshake raté (initialize ou
    /// session/new|load en échec). Sans lui, `is_alive()` resterait vrai
    /// sur un agent sans session liée : les envois tomberaient sur
    /// « Session not found » en boucle et `resume_session` répondrait
    /// « already » — la session serait bloquée à vie. L'exit du reader
    /// est marqué par génération (`suppress_exit_gen`) : ménage fait,
    /// mais ni « agent process exited » ni dead — l'état final est posé
    /// par l'appelant du spawn (mark_dead, retour à asleep,
    /// interrupted…). Pas de bump de génération : ce kill n'est pas un
    /// supplant, les tentatives de spawn_attempts doivent continuer.
    /// Garde de génération : un kill_for_respawn externe a pu supplanter
    /// pendant le handshake — stdin_tx/acp_pending/child appartiennent
    /// alors au cycle nouveau (notre vieux process a déjà été pris) ;
    /// y toucher casserait le spawn frais en vol.
    async fn kill_failed_spawn(&self, gen: u64) {
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        self.suppress_exit_gen.store(gen, Ordering::SeqCst);
        *self.stdin_tx.lock().unwrap() = None;
        {
            let mut p = self.acp_pending.lock().unwrap();
            for (_, tx) in p.drain() {
                let _ = tx.send(Err("spawn failed".into()));
            }
        }
        self.kill().await;
    }

    /// Tue le process dont la session native a disparu côté agent
    /// (session/prompt « Session not found » en pleine vie — pas un
    /// handshake raté). L'exit normal du reader s'applique : dead +
    /// « agent process exited » — honnête, le process ne peut
    /// effectivement plus rien pour cette session, et le chemin de
    /// recours (resume → session/load → repli session/new) redevient
    /// praticable.
    /// Garde de génération : la réponse classée vient du process de la
    /// génération `gen` — un supplant entre-temps (kill_for_respawn,
    /// rebind) a déjà pris le vieux child ; stdin_tx/child visibles
    /// appartiendraient au process neuf en plein handshake → ne pas y
    /// toucher.
    pub(super) async fn drop_dead_binding(&self, gen: u64) {
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        *self.stdin_tx.lock().unwrap() = None;
        let c = { self.child.lock().unwrap().take() };
        if let Some((mut c, cpid)) = c {
            // killpg : l'adaptateur npm est un arbre (wrapper → binaire
            // natif) — tuer le seul leader laisserait les enfants
            // orphelins (#546). cpid : fallback si le watcher a déjà
            // moissonné le child (id() → None).
            crate::procgroup::kill_tree_with_fallback(&mut c, cpid).await;
        }
    }

    async fn on_agent_exit(&self, gen: u64) {
        // Un spawn plus récent a pris le relais (resume/rebind/clear) :
        // la mort du vieux process est attendue — ne pas marquer dead ni
        // lâcher le child (il appartient au process de la gen courante).
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        // EOF stdout (reader) et mort du leader (watcher try_wait)
        // appellent tous deux ce chemin pour la même mort — un seul
        // passage fait le ménage et le comptage, sinon double
        // sysline agent_exited et last_error.count +2 (#546).
        if self.exit_claimed.swap(gen, Ordering::SeqCst) == gen {
            return;
        }
        *self.stdin_tx.lock().unwrap() = None;
        let taken = { self.child.lock().unwrap().take() };
        if let Some((mut c, cpid)) = taken {
            // Mort subite du leader : l'arbre (wrapper → binaire
            // natif → outils) ne doit pas survivre en orphelins —
            // killpg du groupe. cpid couvre le cas où le child a déjà
            // été moissonné par le watcher (id() → None) (#546).
            crate::procgroup::kill_tree_with_fallback(&mut c, cpid).await;
        }
        // Un respawn a pu prendre le relais pendant l'attente du kill
        // (le child a été moissonné puis remplacé) — ne pas solder les
        // pending ni marquer dead au nom de la vieille génération.
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        self.flush_text();
        // Rejeter tout ce qui attend une réponse de l'agent
        let mut p = self.acp_pending.lock().unwrap();
        for (_, tx) in p.drain() {
            let _ = tx.send(Err("agent exited".into()));
        }
        // Tué par kill_failed_spawn : le ménage ci-dessus suffit — la
        // ligne « agent process exited » et l'état dead appartiennent à
        // une mort subite, pas à un handshake raté (l'appelant du spawn
        // pose l'état final). CAS : un marqueur posé pour une AUTRE
        // génération n'éteint pas cet exit.
        if self
            .suppress_exit_gen
            .compare_exchange(gen, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            info!(
                "[{}] failed handshake process killed (gen {gen})",
                self.meta_snapshot().id
            );
            return;
        }
        // Abort du timer de retry d'un éventuel hold : une session
        // morte ne doit pas se relancer toute seule.
        self.take_error_hold();
        self.set_state("dead");
        info!("[{}] agent process exited", self.meta_snapshot().id);
        // Crash non sollicité (kill() non passé par ici — kill_for_respawn
        // et consorts sont filtrés par la génération plus haut) :
        // laisser une trace last_error — « dead » seul ne dit pas si
        // l'adaptateur est mort de lui-même (OOM, panic, auth qui
        // suicide le process) ou tué volontairement.
        if !self.expected_exit.swap(false, Ordering::SeqCst) {
            let count = {
                let m = self.meta.lock().unwrap();
                match &m.last_error {
                    Some(le) if le.kind == "other" => le.count + 1,
                    _ => 1,
                }
            };
            self.set_last_error("other", "agent process exited", count, None);
        }
        self.emit(EventKind::sys(
            "agent_exited",
            serde_json::json!({}),
            "agent process exited",
        ));
    }

    pub(super) fn write_line(&self, v: &Value) -> Result<()> {
        self.write_line_raw(serde_json::to_string(v)?, None, None)
    }

    /// write_line + rappel « remise effective » et accusé d'écriture
    /// transportés jusqu'à la writer task : le rappel n'est invoqué
    /// qu'après l'écriture réelle sur stdin, jamais si l'empilement
    /// ou l'écriture échoue ; l'accusé se résout (ou est droppé) dans
    /// tous les cas pour que la continuation steer puisse trancher
    /// `delivered` sans course (#498).
    fn write_line_raw(
        &self,
        line: String,
        on_written: Option<Box<dyn FnOnce() + Send>>,
        settled: Option<oneshot::Sender<()>>,
    ) -> Result<()> {
        let guard = self.stdin_tx.lock().unwrap();
        match guard.as_ref() {
            Some(tx) => {
                // SendError<StdinLine> n'est pas Sync (le rappel
                // FnOnce) — erreur convertie à la main.
                if tx
                    .send(StdinLine {
                        line,
                        on_written,
                        settled,
                    })
                    .is_err()
                {
                    bail!("agent stdin closed");
                }
                Ok(())
            }
            None => bail!("agent not running"),
        }
    }

    /// Envoie une requête JSON-RPC à l'agent et attend la réponse.
    pub async fn acp_request(&self, method: &str, params: Value) -> Result<Value> {
        self.acp_request_inner(method, params, None, None).await
    }

    /// acp_request + rappel invoqué juste après l'écriture réussie de la
    /// requête sur le stdin de l'agent — la « remise effective » pour
    /// les steers (#498) : la bulle est journalisée et `steer_pending`
    /// soldé en plein tour, sans attendre le verdict du RPC qui ne
    /// revient qu'en fin de tour pour un steer accepté. `hook.settled`
    /// est résolu après le rappel (ou droppé si la ligne ne part
    /// jamais) — la continuation DOIT l'attendre avant de lire
    /// `delivered`, sinon le verdict peut être interprété pendant que
    /// le callback n'a pas encore armé le flag.
    pub async fn acp_request_on_written(
        &self,
        method: &str,
        params: Value,
        hook: WriteHook,
    ) -> Result<Value> {
        self.acp_request_inner(method, params, None, Some(hook))
            .await
    }

    /// acp_request bornée — réservée au handshake : `session/prompt`
    /// n'a PAS de borne (un long tour est légitime, le watchdog gère
    /// le silence). Au timeout l'entrée `acp_pending` est retirée : une
    /// réponse tardive serait sinon créditée à un appel soldé et la
    /// map fuirait jusqu'à la mort du process.
    async fn acp_request_bounded(
        &self,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> Result<Value> {
        self.acp_request_inner(method, params, Some(timeout), None)
            .await
    }

    /// Jiffies CPU cumulées du groupe de process de l'agent courant —
    /// le second signal de vie du handshake session/load (#575) : un
    /// agent qui parse un gros journal natif sans émettre de ligne ACP
    /// n'est pas muet s'il calcule. `None` si l'enfant n'est pas posé
    /// ou si /proc est indisponible (non-Linux) : l'attente glissante
    /// retombe alors sur les seules lignes émises.
    #[cfg(target_os = "linux")]
    fn agent_group_jiffies(&self) -> Option<u64> {
        let pid = self.child.lock().unwrap().as_ref().and_then(|(_, p)| *p)?;
        crate::procstat::group_jiffies(pid)
    }

    /// Hors Linux : pas de /proc — le signal CPU est absent, seules
    /// les lignes émises comptent (module procstat non compilé).
    #[cfg(not(target_os = "linux"))]
    fn agent_group_jiffies(&self) -> Option<u64> {
        None
    }

    /// Requête ACP à attente GLISSANTE : le délai court (`idle`) est
    /// recalé à chaque signe de vie — ligne reçue de l'agent
    /// (watch.last_event, alimenté par note_agent_event) OU progression
    /// CPU du groupe de process — plafonné à `max` au total. Réservée
    /// au session/load : une très longue session native peut rejouer
    /// son historique en notifications continues, ou passer des
    /// minutes à parser le store natif SANS rien émettre tout en
    /// travaillant réellement (#269, #575). Un agent réellement muet
    /// ET inerte échoue toujours sur `idle`, un load infini sur `max`.
    async fn acp_request_active(
        &self,
        method: &str,
        params: Value,
        idle: std::time::Duration,
        max: std::time::Duration,
    ) -> Result<Value> {
        let id = self.acp_next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, mut rx) = oneshot::channel();
        self.acp_pending.lock().unwrap().insert(id, tx);
        let msg = acp::request(id, method, params);
        if let Err(e) = self.write_line(&msg) {
            self.acp_pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        let start = std::time::Instant::now();
        // Dernier instant de vie observé : lignes agent (via
        // watch.last_event) et/ou jiffies CPU du groupe. L'idle part
        // de l'envoi de la requête — un agent silencieux dès le départ
        // n'a pas de grâce supplémentaire.
        let mut active_at = start;
        let mut cpu_last = self.agent_group_jiffies();
        let res = loop {
            let ev = self.watch.lock().unwrap().last_event;
            if ev > active_at {
                active_at = ev;
            }
            match self.agent_group_jiffies() {
                Some(j) => {
                    // Toute hausse de jiffies = le groupe a calculé
                    // depuis l'échantillon précédent — vie, même sans
                    // une seule ligne ACP.
                    if cpu_last.is_some_and(|p| j > p) {
                        active_at = std::time::Instant::now();
                    }
                    cpu_last = Some(j);
                }
                None => cpu_last = None,
            }
            let slice = idle
                .saturating_sub(active_at.elapsed())
                .min(max.saturating_sub(start.elapsed()))
                .min(std::time::Duration::from_secs(5));
            if slice.is_zero() {
                break Err(());
            }
            // Timeout de tranche : on REMONTE en tête de boucle pour
            // ré-échantillonner lignes ET jiffies CPU avant de conclure
            // — l'activité CPU pendant la tranche doit compter, sinon
            // le signal « muet mais qui calcule » n'est jamais observé
            // (casser ici sur l'active_at périmé sauterait le relevé).
            // Sans activité nouvelle, la tranche suivante tombe à 0 et
            // la boucle sort par `slice.is_zero()`.
            if let Ok(r) = tokio::time::timeout(slice, &mut rx).await {
                break Ok(r);
            }
        };
        let res = match res {
            Ok(r) => r,
            Err(()) => {
                self.acp_pending.lock().unwrap().remove(&id);
                // « timeout » en tête : load_err_keeps_native classe le
                // message comme empêchement TRANSITOIRE — le sid natif
                // est conservé pour une tentative ultérieure.
                let detail = if start.elapsed() >= max {
                    format!("max {} s exceeded", max.as_secs())
                } else {
                    format!("{} s without agent or process activity", idle.as_secs())
                };
                bail!("acp {method}: timeout — {detail}");
            }
        };
        match res {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => bail!("acp {method}: {e}"),
            Err(_) => bail!("acp {method}: channel closed"),
        }
    }

    async fn acp_request_inner(
        &self,
        method: &str,
        params: Value,
        timeout: Option<std::time::Duration>,
        hook: Option<WriteHook>,
    ) -> Result<Value> {
        let id = self.acp_next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.acp_pending.lock().unwrap().insert(id, tx);
        let msg = acp::request(id, method, params);
        // Le rappel on_written et l'accusé settled voyagent dans la
        // ligne : invoqué qu'après l'écriture RÉELLE sur stdin par la
        // writer task — la « remise effective » du steer (#498), pas
        // le simple empilement dans le canal. Si l'envoi échoue, le
        // hook est droppé avec la ligne → settled se résout en Err.
        let (on_written, settled) = match hook {
            Some(h) => (Some(h.on_written), Some(h.settled)),
            None => (None, None),
        };
        if let Err(e) = self.write_line_raw(serde_json::to_string(&msg)?, on_written, settled) {
            self.acp_pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        let res = match timeout {
            Some(t) => match tokio::time::timeout(t, rx).await {
                Ok(r) => r,
                Err(_) => {
                    self.acp_pending.lock().unwrap().remove(&id);
                    // « timeout » en tête : load_err_keeps_native classe
                    // le message comme empêchement TRANSITOIRE — un
                    // session/load lent garde le sid natif (repli
                    // session/new = perte de contexte sinon).
                    bail!(
                        "acp {method}: timeout — no response after {} s",
                        t.as_secs()
                    );
                }
            },
            None => rx.await,
        };
        match res {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => bail!("acp {method}: {e}"),
            Err(_) => bail!("acp {method}: channel closed"),
        }
    }

    // -----------------------------------------------------------------------
    // Dispatch des lignes sortantes de l'agent
    // -----------------------------------------------------------------------

    pub(super) async fn handle_agent_line(self: &Arc<Self>, line: &str, gen: u64) {
        // Ligne d'un process remplacé (clear/rebind) : ses updates et
        // requêtes n'ont plus de sens — et ses réponses n'ont plus
        // d'attendant (acp_pending soldé au kill).
        if self.spawn_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return,
        };
        let method = v.get("method").and_then(Value::as_str).unwrap_or("");
        let has_id = v.get("id").is_some();
        // Notices watchdog synthétiques de l'adaptateur (silence
        // stdout avec prompt en vol) : émises PAR l'absence
        // d'activité qu'elles dénonce — les compter comme signe de
        // vie réarmerait last_event et l'escalade [watchdog]
        // n'arriverait jamais à échéance (#501).
        let synthetic_notice = !has_id
            && method == "session/update"
            && v.pointer("/params/update/watchdog")
                .and_then(Value::as_bool)
                == Some(true);
        // Session déjà en erreur : l'erreur principale est visible et
        // le « interrupt to recover » de la notice est sans objet —
        // les notices « silent » répétées n'y sont que du bruit
        // (waiters orphelins des vieux CLI sans corrélation uuid,
        // #515). Arbitre assumé : un prompt encore légitimement en
        // vol (steer non consommé) qui se figerait ne serait plus
        // signalé — rare, et l'erreur reste de toute façon affichée.
        if synthetic_notice && self.meta_snapshot().state == "error" {
            return;
        }
        // Toute autre ligne valide = signe de vie pour le watchdog
        // « tour silencieux » (watch.rs) — réponses, notifications et
        // requêtes agent→client comptent pareil.
        if !synthetic_notice {
            self.note_agent_event();
        }
        // Réponse à une de nos requêtes ?
        if v.get("method").is_none() && v.get("id").is_some() {
            let id = v["id"].as_u64().unwrap_or(0);
            if let Some(tx) = self.acp_pending.lock().unwrap().remove(&id) {
                let r = if let Some(err) = v.get("error") {
                    Err(acp::acp_error_string(err))
                } else {
                    Ok(v.get("result").cloned().unwrap_or(Value::Null))
                };
                let _ = tx.send(r);
            }
            return;
        }
        if !has_id {
            // Notification agent -> client
            if method == "session/update" {
                self.handle_session_update(&v["params"]).await;
            }
            return;
        }
        // Requête agent -> client : permission, elicitation, fs, terminal…
        let acp_id = v["id"].clone();
        let mut params = v.get("params").cloned().unwrap_or(json!({}));
        match method {
            "session/request_permission" => {
                self.tool_context.lock().unwrap().complete(&mut params);
                let req = acp::parse_permission(&params);
                let request_id = proto::new_id("pr");
                self.pending_agent
                    .lock()
                    .unwrap()
                    .insert(request_id.clone(), PendingAgent::Permission { acp_id });
                self.set_state("waiting_input");
                self.emit(EventKind::PermissionRequest {
                    request_id,
                    title: req.title,
                    kind: req.kind,
                    call_id: req.call_id,
                    detail: req.detail,
                    options: req.options,
                });
            }
            m if m.contains("elicit") => {
                // elicitation/create : {message, requestedSchema}
                let request_id = proto::new_id("qr");
                self.pending_agent
                    .lock()
                    .unwrap()
                    .insert(request_id.clone(), PendingAgent::Question { acp_id });
                self.set_state("waiting_input");
                self.emit(EventKind::QuestionRequest {
                    request_id,
                    message: params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    schema: params.get("requestedSchema").cloned(),
                });
            }
            _ => {
                // fs/*, terminal/* non supportés : refus propre
                let resp = acp::error_response(&acp_id, -32601, "method not supported by host");
                let _ = self.write_line(&resp);
            }
        }
    }

    pub(super) async fn handle_session_update(&self, params: &Value) {
        let update = match params.get("update") {
            Some(u) => u,
            None => return,
        };
        // Mort du backend signalée par l'adaptateur (claude CLI mort
        // sous acp-claude — zombie, #518) : interceptée AVANT le
        // filtre replay — une mort en vol de session/load reste un
        // événement réel, pas du bruit d'historique.
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("agent_process_exited") {
            let msg = update
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("agent backend exited");
            self.note_agent_dead(msg);
            return;
        }
        if self.load_active.load(Ordering::SeqCst) {
            self.note_load_progress();
            // Rejeu ignoré (skip_replay) : seuls les updates à effet de
            // bord méta (mode, config, usage, commandes) justifient le
            // mapping complet — chunks, tool calls, plans et notices
            // sont sautés AVANT map_update (extraction de texte, diffs,
            // allocs) : sur ~85k updates rejoués le traitement ligne à
            // ligne reste cheap et n'étrangle pas l'executor partagé
            // (#271).
            if self.loading_replay.load(Ordering::SeqCst) {
                let su = update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !matches!(
                    su,
                    "current_mode_update"
                        | "config_option_update"
                        | "usage_update"
                        | "available_commands_update"
                        // agent_activity est un état LIVE synthétisé
                        // par l'adaptateur (jamais dans le transcript
                        // rejoué — les frames isReplay n'arment pas le
                        // signal) : une task/sidechain qui reprend en
                        // plein load doit passer, sinon l'unique
                        // active:true est perdu et bg_active déduplique
                        // les suivantes (review #652 r6).
                        | "agent_activity"
                ) {
                    return;
                }
            }
        }
        if !self.loading_replay.load(Ordering::SeqCst) {
            self.tool_context.lock().unwrap().observe(update);
        }
        match acp::map_update(update) {
            acp::Mapped::Chunk(kind, text) => {
                if !self.loading_replay.load(Ordering::SeqCst) {
                    self.push_chunk(kind, &text);
                }
            }
            acp::Mapped::Event(kind) => {
                // Pendant le replay de session/load : les events sont
                // traités pour leurs effets de bord méta (mode, config,
                // contexte) mais PAS re-journalisés — le journal local
                // contient déjà l'historique (sinon chaque resume
                // empilait commands_available/config_options en double,
                // et un `plan` rejoué dupliquerait un message entier).
                let replaying = self.loading_replay.load(Ordering::SeqCst);
                let mut compact_done = false;
                let mut agent_compact_done = false;
                let mut auto_compact: Option<(u64, u64)> = None;
                match &kind {
                    EventKind::ModeChanged { mode } => {
                        let mut m = self.meta.lock().unwrap();
                        if m.mode.as_deref() == Some(mode.as_str()) {
                            return; // déduplique les mode_changed à l'identique
                        }
                        m.mode = Some(mode.clone());
                        drop(m);
                        self.save_meta();
                        // mode_changed est déjà journalisé par l'event
                        // lui-même — pré-enregistrer la valeur pour que
                        // la passe n'émette que l'écart des AUTRES clés
                        // (#447 ; sinon chaque current_mode_update
                        // produirait deux lignes « mode »).
                        self.config_timeline
                            .lock()
                            .unwrap()
                            .insert("mode".into(), mode.clone());
                        if !replaying {
                            self.note_config_timeline();
                        }
                    }
                    EventKind::CommandsAvailable { commands } => {
                        {
                            self.meta.lock().unwrap().available_commands = commands.clone();
                        }
                        self.save_meta();
                    }
                    EventKind::ConfigOptions { options } => {
                        let (agent, model_drift) = {
                            let mut m = self.meta.lock().unwrap();
                            // Modèle rapporté différent de la dernière
                            // annonce : bascule côté agent (re-résolution
                            // au 1er tour, UI…) — les options
                            // par-modèle ont pu retomber à leur défaut.
                            // Même dualité id|category « model » que
                            // is_model_config_id (codex/devin
                            // n'annoncent le modèle que par catégorie).
                            let is_model_opt =
                                |o: &&proto::ConfigOption| o.id == "model" || o.category == "model";
                            let prev_model = m
                                .config_options
                                .iter()
                                .find(is_model_opt)
                                .map(|o| o.current_value.clone());
                            let new_model = options
                                .iter()
                                .find(is_model_opt)
                                .map(|o| o.current_value.clone());
                            let model_drift = prev_model.is_some()
                                && new_model.is_some()
                                && prev_model != new_model
                                && (!m.desired_config.is_empty()
                                    || m.pending_config
                                        .keys()
                                        .any(|k| k != "model" && k != "mode"));
                            m.config_options = options.clone();
                            // sync mode/model courants pour compat UI
                            for o in options {
                                match o.id.as_str() {
                                    "mode" => m.mode = Some(o.current_value.clone()),
                                    // Idem handshake : ne pas écraser
                                    // l'uid catalogue par la valeur
                                    // clampée rapportée par l'agent.
                                    "model" if m.model_source.as_deref() == Some("catalogue") => {}
                                    "model" => m.model = Some(o.current_value.clone()),
                                    _ => {}
                                }
                            }
                            // Idem handshake : current_value clampé →
                            // aligner sur l'uid catalogue demandé.
                            if m.model_source.as_deref() == Some("catalogue") {
                                if let Some(want) = m.model.clone() {
                                    if let Some(o) =
                                        m.config_options.iter_mut().find(|o| o.id == "model")
                                    {
                                        o.current_value = want;
                                    }
                                }
                            }
                            (m.agent.clone(), model_drift)
                        };
                        self.config_gen.fetch_add(1, Ordering::SeqCst);
                        // #471 — idem handshake : la liste live est un
                        // compte-rendu agent pour expire_config_verify.
                        *self.config_reported.lock().unwrap() = options.clone();
                        self.config_reported_gen.fetch_add(1, Ordering::SeqCst);
                        // #471 — annonce live : départage les valeurs
                        // modèle demandées en attente de vérification
                        // (même règle que le handshake ci-dessus).
                        self.check_config_verify(options);
                        self.revive_rejected_config();
                        self.save_meta();
                        // Le cache profil suit le flux live — addition,
                        // pas remplacement (le probe reste la voie refresh).
                        self.caps.update_options(&agent, options);
                        // Timeline config : l'annonce peut porter des
                        // current_value différents (clamps, options
                        // par-modèle) — seuls les écarts sont émis (#447).
                        if !replaying {
                            self.note_config_timeline();
                        }
                        // Bascule de modèle annoncée par l'agent : les
                        // options par-modèle ont pu retomber à leur
                        // défaut — desired_config est rejoué au prochain
                        // point sûr (#496). Pendant le spawn le settle
                        // couvre ; le flag reste armé pour le flush
                        // post-spawn (agent.rs spawn_agent). Le replay
                        // de load n'est pas une dérive : ses annonces
                        // sont l'historique, pas un changement réel.
                        if model_drift && !replaying {
                            self.note_model_scoped_drift();
                        }
                    }
                    EventKind::UsageUpdate {
                        used,
                        size,
                        cost,
                        currency,
                    } => {
                        // Consommation cumulée (#520) — AVANT la dédup
                        // jauge : un cost peut bouger à used/size
                        // identiques. Le cost alimente aussi
                        // usage_stats via le journal (inchangé).
                        self.note_acp_consumption(cost.as_ref(), currency.as_deref(), replaying);
                        self.maybe_probe_consumption(replaying);
                        let mut m = self.meta.lock().unwrap();
                        if m.context_used == Some(*used) && m.context_size == Some(*size) {
                            return; // déduplique (replay, heartbeat à l'identique)
                        }
                        let (prev_used, prev_size) = (m.context_used, m.context_size);
                        m.context_used = Some(*used);
                        m.context_size = Some(*size);
                        drop(m);
                        self.save_meta();
                        // Fenêtre de mesure du garde anti-boucle compact :
                        // le min de jauge depuis le dernier armement AUTO
                        // jugera son efficacité au prochain franchissement.
                        self.note_compact_used(*used);
                        // Fin de compact : l'occupation contexte est
                        // passée sous la valeur relevée au lancement.
                        if self
                            .compacting
                            .lock()
                            .unwrap()
                            .as_ref()
                            .and_then(|h| h.used_at_start)
                            .is_some_and(|u0| *used < u0)
                        {
                            compact_done = true;
                        }
                        // Filet compaction native (#525) : le terminal
                        // ACP peut manquer (ancien adaptateur, frame
                        // perdue) — une chute de jauge pendant une
                        // compaction native est le signal de fin le
                        // plus fiable (le contexte est réellement réduit).
                        agent_compact_done = !replaying
                            && self.agent_compacting.load(Ordering::SeqCst)
                            && prev_used.is_some_and(|u| *used < u);
                        // Compact auto au seuil : déclenché au
                        // FRANCHISSEMENT (prev sous seuil → now au-dessus)
                        // — un usage qui reste haut après un compact
                        // inefficace ne reboucle pas, un re-dépassement
                        // ultérieur (croissance) redéclenche à juste titre.
                        // Pas de baseline live encore (spawn récent) : le
                        // premier update compte comme franchissement s'il
                        // est déjà au-dessus — cas de la session reprise
                        // « chaude » (le replay ne nourrit pas `was`).
                        if !replaying {
                            let pol = self.compact_policy();
                            // Franchissement = franchissement du SEUIL,
                            // indépendamment de `enabled` : auto-compact
                            // coupé, la traversée remonte quand même à
                            // request_auto_compact qui signale la zone à
                            // risque sans enrôler /compact (#423).
                            let over = pol.over_threshold(*used, *size);
                            let seen = self.usage_seen.swap(true, Ordering::SeqCst);
                            let was = seen
                                && prev_used.is_some_and(|u| {
                                    pol.over_threshold(u, prev_size.unwrap_or(*size))
                                });
                            if over && !was {
                                auto_compact = Some((*used, *size));
                            }
                        }
                    }
                    _ => {}
                }
                if !replaying {
                    self.emit(kind);
                }
                if compact_done {
                    self.end_compact("context compacted", false);
                }
                // Filet compaction native (#525) : soldée aussi par la
                // chute de jauge si le terminal ACP n'est jamais arrivé
                // — une jauge qui tombe est une compaction réussie.
                if agent_compact_done {
                    self.note_agent_compact_end(true);
                }
                if let Some((u, s)) = auto_compact {
                    self.request_auto_compact(u, s);
                }
            }
            acp::Mapped::ToolUpdate {
                call_id,
                status,
                text,
                diff,
                title,
                kind,
                locations,
                input,
                sidechain,
            } => {
                if !self.loading_replay.load(Ordering::SeqCst) {
                    self.flush_text();
                    self.apply_tool_update(
                        call_id, status, text, diff, title, kind, locations, input, sidechain,
                    );
                }
            }
            acp::Mapped::Compaction {
                text,
                cancelled,
                failed,
            } => {
                // compaction_update terminal : le texte reste journalisé
                // en System (contrat historique) ET la retenue compact est
                // soldée tout de suite — signal de fin explicite de
                // l'agent, sans attendre l'usage réduit ni le timeout
                // (#412). Sans hold armé (compact initié par l'agent
                // lui-même) end_compact est un no-op.
                if !self.loading_replay.load(Ordering::SeqCst) {
                    let outcome = if cancelled {
                        "cancelled"
                    } else if failed {
                        "failed"
                    } else {
                        "done"
                    };
                    self.emit(EventKind::sys(
                        "compact_agent",
                        serde_json::json!({ "outcome": outcome }),
                        text,
                    ));
                    let reason = if cancelled {
                        "cancelled"
                    } else if failed {
                        "compaction failed"
                    } else {
                        "context compacted"
                    };
                    // Seule l'annulation explicite empêche la relance :
                    // un échec laisse repartir « continue your task »
                    // (comme le timeout) — le garde anti-boucle borne
                    // les réessais si le compact ne réduit rien.
                    self.end_compact(reason, cancelled);
                    // Compaction native terminée : l'état « compacting »
                    // posé par l'in_progress est rendu (#525). Succès
                    // seul → purge des /compact auto en file (double
                    // compaction) ; échec/annulation → filet daemon.
                    self.note_agent_compact_end(!cancelled && !failed);
                }
            }
            acp::Mapped::CompactionProgress => {
                // Début d'une compaction initiée par l'agent (#525) :
                // l'état « compacting » la rend visible là où seuls les
                // terminaux étaient journalisés. Le replay de load est
                // ignoré comme les autres updates d'historique.
                if !self.loading_replay.load(Ordering::SeqCst) {
                    self.note_agent_compact_start();
                }
            }
            acp::Mapped::AgentActivity(active) => {
                // Travail hors prompt (sidechain Task, tour autonome de
                // task-notification) : le session/prompt parent est
                // déjà soldé et la session « idle » alors que l'agent
                // produit encore (#585). Comme CompactionProgress,
                // rien n'est journalisé — l'état suffit. L'update est
                // TOUJOURS live (synthèse adaptateur, jamais du
                // replay — isReplay n'arme pas le signal) : traité
                // même pendant loading_replay, sinon le drapeau se
                // perdrait dans la fenêtre session/load (review #652).
                self.note_agent_activity(active);
            }
            acp::Mapped::RateLimit(info) => {
                // État provider, pas un message : stocké pour
                // session_info + event dédupliqué aux changements
                // significatifs (ratelimit.rs, #460).
                self.note_rate_limit(info);
            }
            acp::Mapped::Ignore => {}
        }
    }

    /// Signal `agent_activity` de l'agent (#585) : des frames de
    /// contenu arrivent alors qu'aucun session/prompt n'est en vol —
    /// sidechain d'un sous-agent Task ou tour autonome relancé par
    /// une task-notification. Le prompt parent est déjà soldé et la
    /// session est « idle » : sans ce signal la gemme reste au repos
    /// pendant que l'agent travaille.
    ///
    /// L'activité est MÉMORISÉE (`agent_bg_active`) : le signal peut
    /// arriver pendant que la session est encore « working » — la
    /// réponse session/prompt et les notifications courent sur le
    /// même fil, et la transition idle de prompt_rpc peut tomber
    /// APRÈS le signal. Sans drapeau persistant, ce no-op de
    /// transition laissait l'épisode invisible à jamais (review
    /// #652). Les transitions « idle » des chemins de résolution
    /// (prompt, compact, clear_error) consultent donc le drapeau.
    ///
    /// `active` ne fait que re-armer « working » depuis « idle » —
    /// un prompt en vol, une permission, une compaction ou un état
    /// terminal priment et ne sont jamais rétrogradés. La clôture
    /// (`false`) ne repasse à « idle » que si rien de tel n'est en
    /// cours : le signal est émis hors prompt, mais un prompt peut
    /// avoir été poussé entre-temps.
    pub(super) fn note_agent_activity(&self, active: bool) {
        if active {
            // Drapeau ET état sous le MÊME verrou meta que les
            // transitions de fin (`settle_bg_end`) : un agent_activity
            // arrivant pendant qu'un prompt vient de se solder ne
            // peut plus être écrasé par le « idle » qui suit — la
            // lecture du drapeau et la mutation d'état sont atomiques
            // dans les deux sens (review #652 r4).
            let applied = {
                let mut m = self.meta.lock().unwrap();
                self.agent_bg_active.store(true, Ordering::SeqCst);
                if m.state == "idle" {
                    Self::set_state_locked(&mut m, "working").then_some("working")
                } else {
                    None
                }
            };
            if let Some(s) = applied {
                self.state_changed_fx(s);
            }
            return;
        }
        if !self.agent_bg_active.swap(false, Ordering::SeqCst) {
            // Clôture sans épisode ouvert (doublon, rejeu) : rien à
            // solder — ne pas toucher l'état.
            return;
        }
        let busy = self.active_prompts.load(Ordering::SeqCst) > 0
            || !self.pending_agent.lock().unwrap().is_empty()
            || self.agent_compacting.load(Ordering::SeqCst)
            || self.compacting.lock().unwrap().is_some();
        if busy {
            return;
        }
        // État ET transition sous le verrou meta, avec re-contrôle
        // d'active_prompts juste avant : un prompt poussé entre le
        // test `busy` et la mutation serait rétrogradé à tort
        // (review #652).
        let applied = {
            let mut m = self.meta.lock().unwrap();
            if self.active_prompts.load(Ordering::SeqCst) > 0 || m.state != "working" {
                None
            } else {
                Self::set_state_locked(&mut m, "idle").then_some("idle")
            }
        };
        if let Some(s) = applied {
            self.state_changed_fx(s);
        }
    }

    /// Journalise un tool_call / tool_call_update, avec externalisation blob.
    /// Met aussi à jour `tool_inflight` (statuts Pending/Running = en
    /// vol, Done/Failed = terminé) — le watchdog s'en sert pour
    /// distinguer un long outil de la normale d'un stall d'inférence.
    /// `sidechain` marque les outils de sous-agent (#585) : suivis à
    /// part dans `tool_inflight_bg` pour survivre à la purge de fin de
    /// tour (review #652 r8).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_tool_update(
        &self,
        call_id: String,
        status: ToolStatus,
        text: String,
        diff: Option<String>,
        title: Option<String>,
        kind: Option<String>,
        locations: Option<Vec<String>>,
        input: Option<String>,
        sidechain: bool,
    ) {
        if !call_id.is_empty() {
            let mut ti = self.tool_inflight.lock().unwrap();
            match status {
                ToolStatus::Done | ToolStatus::Failed => {
                    ti.remove(call_id.as_str());
                    self.tool_inflight_bg
                        .lock()
                        .unwrap()
                        .remove(call_id.as_str());
                }
                _ => {
                    ti.insert(call_id.clone(), std::time::Instant::now());
                    if sidechain {
                        self.tool_inflight_bg
                            .lock()
                            .unwrap()
                            .insert(call_id.clone());
                    }
                }
            }
        }
        let is_new = {
            let mut tc = self.tool_calls.lock().unwrap();
            let known = tc.contains_key(&call_id);
            if let (Some(t), Some(k)) = (title.clone(), kind.clone()) {
                tc.insert(call_id.clone(), (t, k));
            }
            !known
        };

        // Externalise le texte volumineux en blob
        let (blob, excerpt, size) = if text.len() > MAX_INLINE {
            let name = format!("{}.out", call_id);
            match journal::write_blob(&self.dir, &name, text.as_bytes()) {
                Ok(rel) => (
                    Some(rel),
                    Some(text.chars().take(EXCERPT).collect()),
                    Some(text.len() as u64),
                ),
                Err(_) => (
                    None,
                    Some(text.chars().take(EXCERPT).collect()),
                    Some(text.len() as u64),
                ),
            }
        } else {
            (None, if text.is_empty() { None } else { Some(text) }, None)
        };

        // Même politique pour le diff : un Write/Edit d'un gros fichier
        // produit un diff de plusieurs Mo — journalisé ET poussé tel quel,
        // il monopolisait le fil NDJSON (head-of-line blocking de tous les
        // RPC, #302). Au-delà de MAX_INLINE le diff part en blob
        // `{call_id}.diff` et l'event ne garde qu'un extrait ; le complet
        // reste récupérable via get_blob (pas de troncature sèche).
        let (diff, diff_blob, diff_size) = match diff {
            Some(d) if d.len() > MAX_INLINE => {
                let excerpt: String = d.chars().take(EXCERPT).collect();
                let size = d.len() as u64;
                match journal::write_blob(&self.dir, &format!("{call_id}.diff"), d.as_bytes()) {
                    Ok(rel) => (Some(excerpt), Some(rel), Some(size)),
                    Err(_) => (Some(excerpt), None, Some(size)),
                }
            }
            other => (other, None, None),
        };

        if is_new {
            let (t, k) = self
                .tool_calls
                .lock()
                .unwrap()
                .get(&call_id)
                .cloned()
                .unwrap_or_else(|| {
                    (
                        title.unwrap_or_else(|| "tool call".into()),
                        kind.unwrap_or_else(|| "other".into()),
                    )
                });
            self.emit(EventKind::ToolCall {
                call_id,
                title: t,
                kind: k,
                status,
                blob,
                excerpt,
                size,
                diff,
                diff_blob,
                diff_size,
                locations,
                input,
            });
        } else {
            self.emit(EventKind::ToolCallUpdate {
                call_id,
                status,
                excerpt,
                blob,
                size,
                diff,
                diff_blob,
                diff_size,
            });
        }
    }

    pub async fn kill(&self) {
        // Mort annoncée : l'exit qui suit n'est pas un crash —
        // on_agent_exit n'y posera pas de last_error.
        self.expected_exit.store(true, Ordering::SeqCst);
        let c = { self.child.lock().unwrap().take() };
        if let Some((mut c, cpid)) = c {
            // killpg : l'enfant est isolé dans son groupe au spawn —
            // l'arbre entier (wrapper npm → binaire natif) meurt avec
            // lui, pas seulement le leader (#546). cpid : fallback si
            // le watcher a déjà moissonné le child (id() → None).
            crate::procgroup::kill_tree_with_fallback(&mut c, cpid).await;
        }
    }

    /// Tue l'agent en vue d'un respawn immédiat (clear) : la génération
    /// est invalidée AVANT le kill → le on_agent_exit du vieux reader se
    /// tait (ni "agent process exited" ni dead dans le nouveau cycle).
    /// Les requêtes ACP en vol sont soldées en erreur, sinon leurs
    /// appelants resteraient suspendus indéfiniment.
    pub async fn kill_for_respawn(&self) {
        debug!("[{}] kill for respawn", self.meta_snapshot().id);
        // supplant_mark = génération invalidée : un spawn concurrent la
        // compare à sa génération de départ — > départ = kill/rebind
        // intervenu PENDANT son spawn (signal typé, indépendant des
        // libellés d'erreur remontés par les pending soldés).
        let g = self.spawn_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.supplant_mark.store(g, Ordering::SeqCst);
        // Abort du timer de retry erreur : le nouveau cycle décidera —
        // laisser le timer survivre relancerait un drain sur l'agent
        // frais sans rapport avec l'échec soldé.
        self.take_error_hold();
        *self.stdin_tx.lock().unwrap() = None;
        {
            let mut p = self.acp_pending.lock().unwrap();
            for (_, tx) in p.drain() {
                let _ = tx.send(Err("agent replaced".into()));
            }
        }
        self.kill().await;
    }

    /// Marque la session morte — chemin d'erreur d'un respawn post-clear
    /// (set_state est privé, le handler serveur en a besoin ici).
    pub fn mark_dead(&self) {
        // Abort du timer de retry : une session morte ne doit pas se
        // relancer toute seule — le hold tombe avec l'agent.
        self.take_error_hold();
        self.set_state("dead");
    }

    /// Signale un spawn imminent sans attendre spawn_agent : la création
    /// async répond dès l'insert de la session et lance le spawn en tâche
    /// de fond — sans ce flag posé ici, un envoi tombé dans la fenêtre
    /// entre la réponse et le démarrage effectif bailerait "agent not
    /// running" au lieu de s'enfiler. spawn_agent reprend le flag
    /// (store true→false autour de ses tentatives réelles).
    pub fn mark_spawning(&self) {
        self.spawning.store(true, Ordering::SeqCst);
    }

    /// Remet la session en sommeil — retour d'état quand un réveil
    /// (respawn) a échoué : le prochain envoi retentera.
    pub fn mark_asleep(&self) {
        self.set_state("asleep");
    }

    /// État final d'un respawn échoué SANS supplant externe (#575
    /// review) : le RPC a pu répondre avant la fin du handshake, donc
    /// l'appelant ne pose plus l'état — c'est respawn_run qui solde,
    /// depuis `prev_state` (état capturé avant mark_starting) :
    /// - « asleep » → retour en veille, le prochain envoi retentera ;
    /// - un état d'entrée déjà terminal (« dead », « error »,
    ///   « interrupted »…) → restauré tel quel : mark_starting
    ///   l'avait masqué pendant le handshake ;
    /// - un état impliquant un process vivant ou un spawn en vol
    ///   (« starting », « idle », « working »…) → plus rien ne
    ///   possède le cycle : « dead », la reprise reste une action
    ///   explicite.
    pub fn settle_failed_respawn(&self, prev_state: &str) {
        // Ne solder que si l'état courant reflète encore NOTRE cycle :
        // mark_starting n'a posé que « starting » (peu importe l'état
        // d'entrée), et « dead » ne peut venir que de la mort du
        // process de ce spawn (on_agent_exit non supprimée — un kill
        // externe passe par kill_for_respawn, déjà filtré par
        // supplant_mark). Tout autre état courant appartient à un
        // autre cycle — un spawn frère soldé « asleep » pendant que
        // celui-ci avortait sur le garde endormi — et ne doit pas
        // être écrasé par notre prev_state périmé (#575 review).
        let cur = self.meta_snapshot().state;
        if cur != prev_state && cur != "starting" && cur != "dead" {
            return;
        }
        match prev_state {
            "asleep" => self.mark_asleep(),
            "dead" | "error" | "interrupted" => self.restore_state(prev_state),
            _ => self.mark_dead(),
        }
    }

    /// Ré-applique un état persisté capturé avant un spawn — solde
    /// d'échec de settle_failed_respawn pour les états d'entrée qui
    /// font déjà foi (mark_starting les a masqués le temps du
    /// handshake).
    pub fn restore_state(&self, state: &str) {
        self.set_state(state);
    }

    /// Mise en sommeil : état persisté "asleep" posé AVANT le kill —
    /// accepting_prompts() rend faux dès ici, donc un envoi tombé dans
    /// la fenêtre s'enfile pour le réveil au lieu d'être livré à un
    /// agent en train de mourir ou de bailer "agent not running". Kill
    /// silencieux (génération invalidée — ni "agent exited" ni dead) ;
    /// la session native, le journal et la file de prompts sont
    /// conservés — le prochain envoi (user ou peer) la réveillera via
    /// session/load. La retenue compact est levée : sinon son timer
    /// relancerait un drain sur un agent mort ("prompt failed" en
    /// rafale). Un réveil en vol s'arrête au check "asleep" de la
    /// boucle de spawn — `waking` n'est PAS relâché ici : le flag
    /// appartient à la tâche de réveil, qui le libère via wake_done
    /// (sinon un nouvel envoi ré-acquerrait le flag pendant que
    /// l'ancienne tâche le libère aussi — double relâchement croisé).
    pub async fn sleep(&self) {
        self.sleep_inner(
            "session_asleep",
            "session put to sleep — the agent will be relaunched on the next message",
        )
        .await;
    }

    /// Sleep pour l'override catalogue : le relaunch est immédiat
    /// (override → respawn dans la même opération) — le message
    /// « relancé au prochain message » de sleep() serait trompeur.
    pub async fn sleep_for_override(&self) {
        self.sleep_inner(
            "session_asleep_override",
            "session suspended — applying catalogue model…",
        )
        .await;
    }

    async fn sleep_inner(&self, code: &'static str, msg: &'static str) {
        self.set_state("asleep");
        self.take_compact_hold();
        self.kill_for_respawn().await;
        self.flush_text();
        self.emit(EventKind::sys(code, serde_json::json!({}), msg));
    }

    /// Sort de l'état "asleep" avant un spawn légitime (réveil auto ou
    /// resume explicite) — sans ça le garde "asleep" de spawn_agent
    /// arrêterait le réveil. Retourne vrai si la session était endormie
    /// (à restaurer via set_state("asleep") si le spawn échoue).
    pub fn leave_asleep(&self) -> bool {
        if self.meta_snapshot().state == "asleep" {
            self.set_state("starting");
            return true;
        }
        false
    }

    /// Spawn armé : la session passe en « starting » quel que soit son
    /// état d'entrée (#575) — le handshake peut durer des minutes en
    /// tâche de fond, et « starting » est le signal que lisent le
    /// client (bannière lifecycle, bouton « contexte neuf ») comme les
    /// gardes anti-doublon. L'état d'entrée reste connu de l'appelant
    /// (prev_state du RespawnJob) pour le solde d'échec.
    pub fn mark_starting(&self) {
        self.set_state("starting");
    }

    /// Le dernier spawn a-t-il tenté un session/load du contexte
    /// natif existant ? Posé par spawn_agent sous le spawn_lock —
    /// frais dès que le spawn a commencé, stable après sa fin
    /// jusqu'au spawn suivant. wait_revived_or_done n'envoie le
    /// prompt « continue please » de la reprise post-crash que pour
    /// une vraie reprise : un /clear ou un « resume --fresh » ne doit
    /// pas recevoir la consigne de l'ancien contexte (#575 review).
    pub fn spawn_was_resume(&self) -> bool {
        self.last_spawn_resume.load(Ordering::SeqCst)
    }

    /// Process agent joignable ET backend vivant : stdin posé et pas
    /// de mort interne signalée (agent_dead — l'adaptateur peut être
    /// un zombie, #518). « Vivant » = un prompt écrit dessus a une
    /// chance d'être traité.
    pub fn is_alive(&self) -> bool {
        self.stdin_tx.lock().unwrap().is_some() && !self.agent_dead.load(Ordering::SeqCst)
    }

    /// Backend rapporté mort (notification `agent_process_exited`
    /// ou échec « process not running »/« process exited ») —
    /// l'adaptateur peut être un zombie : distinct de la mort du
    /// process adaptateur lui-même (state « dead »).
    pub fn agent_dead(&self) -> bool {
        self.agent_dead.load(Ordering::SeqCst)
    }

    /// Surface la mort du backend agent (#518) : l'adaptateur reste
    /// vivant (process zombie) mais plus rien ne peut être livré —
    /// sans ce signal la session restait en error-hold comme si
    /// l'agent était vivant et le retry programmé tombait sur
    /// « process not running » classé « other » terminal.
    ///
    /// - `agent_dead` → is_alive() faux : envois sur le chemin de
    ///   réveil/respawn, plus de hold_error (l'agent ne peut pas
    ///   échouer « à l'identique » — il n'existe plus).
    /// - `dead_respawn_req` → la boucle watchdog exécute le même
    ///   kill+session/load que le backstop #501 (contexte préservé,
    ///   file conservée).
    /// - last_error kind `dead` (réparable — jamais un « other »
    ///   terminal) + sysline `agent_process_exited` : la mort
    ///   devient visible dans le journal et pour l'orchestrateur.
    ///
    ///   Idempotent : seul le premier signal journalise la sysline ;
    ///   `last_error`/`state` sont en revanche RÉAFFIRMÉS à chaque
    ///   appel (la réponse d'erreur du prompt arrive après la notice
    ///   et peut avoir effacé la trace entre-temps).
    pub(super) fn note_agent_dead(&self, msg: &str) {
        let first = !self.agent_dead.swap(true, Ordering::SeqCst);
        self.dead_respawn_req.store(true, Ordering::SeqCst);
        // Mort déjà arbitrée par la voie « agent process exited »
        // (adaptateur mort → state dead, on_agent_exit porte le
        // récit) : les flags suffisent — pas de double sysline ni
        // de last_error « dead » par-dessus le crash constaté.
        if self.meta_snapshot().state == "dead" {
            return;
        }
        // last_error `dead` : posée au premier signal et RÉTABLIE à
        // chaque appel tant que le backend reste mort. L'adaptateur
        // émet la notice AVANT de solder les waiters (FIFO) : la
        // réponse d'erreur du prompt arrive ensuite, son
        // clear_last_error(produced) et le re-départ « idle » de
        // prompt_rpc ne doivent pas faire perdre la trace ni
        // l'éligibilité orchestrateur (#518 review). Pas de
        // doublon : si le kind est déjà `dead`, on ne retouche ni
        // compte ni message.
        let has_dead_err = self
            .meta
            .lock()
            .unwrap()
            .last_error
            .as_ref()
            .is_some_and(|le| le.kind == "dead");
        if !has_dead_err {
            self.set_last_error("dead", msg, 1, None);
        }
        // « error » plutôt que « dead » : la session reste
        // relançable (respawn watchdog ou envoi utilisateur),
        // dead est réservé au kill volontaire.
        let st = self.meta_snapshot().state;
        if !matches!(st.as_str(), "asleep" | "starting") && !self.is_spawning() {
            self.set_state("error");
        }
        if first {
            self.emit(EventKind::sys(
                "agent_process_exited",
                serde_json::json!({ "msg": msg }),
                format!("agent backend exited — respawn required ({msg})"),
            ));
            info!("[{}] agent backend dead: {msg}", self.meta_snapshot().id);
        }
    }

    /// Échec d'un respawn DeadBackend alors que le backend est
    /// toujours mort (#518) : NE PAS mark_dead — l'état « dead »
    /// exclut la session de dead_respawn_warranted et de
    /// l'orchestrateur, ce qui court-circuiterait la ladder bornée
    /// (DEAD_RESPAWN_MAX) et agent_respawn_gave_up. On ré-affirme
    /// last_error `dead` + état « error » et ré-arme
    /// dead_respawn_req : le prochain tick watchdog retente.
    /// No-op si le backend n'est plus mort (vrai mark_dead à la
    /// charge de l'appelant).
    pub fn note_dead_respawn_failed(&self) {
        if !self.agent_dead.load(Ordering::SeqCst) {
            return;
        }
        self.dead_respawn_req.store(true, Ordering::SeqCst);
        let has_dead_err = self
            .meta
            .lock()
            .unwrap()
            .last_error
            .as_ref()
            .is_some_and(|le| le.kind == "dead");
        if !has_dead_err {
            self.set_last_error("dead", "agent backend exited — respawn failed", 1, None);
        }
        // « starting » possible si l'échec a frappé en plein
        // handshake : dead_respawn_warranted l'exclut aussi —
        // forcer « error » garde la session dans la ladder.
        let st = self.meta_snapshot().state;
        if !matches!(st.as_str(), "dead" | "asleep") {
            self.set_state("error");
        }
    }

    /// Génération courante des spawns — comparée avant/après une
    /// opération pour détecter un kill/rebind intervenu entre-temps.
    pub fn generation(&self) -> u64 {
        self.spawn_gen.load(Ordering::SeqCst)
    }

    /// Dernière génération invalidée par un kill_for_respawn — > `gen0`
    /// (génération au départ d'un spawn) = supplanté pendant le spawn.
    pub fn supplant_mark(&self) -> u64 {
        self.supplant_mark.load(Ordering::SeqCst)
    }

    /// Vrai si l'état persisté implique un tour de travail en vol au
    /// chargement — à lire AVANT reconcile_state() (qui repasse tout en
    /// "interrupted"). Sert à la reprise auto après un arrêt brutal du
    /// démon : "idle" est volontairement exclu (agent vivant mais sans
    /// travail en cours → pas de prompt "continue please").
    pub fn was_active(&self) -> bool {
        matches!(
            self.meta_snapshot().state.as_str(),
            "running" | "working" | "waiting_input" | "starting" | "compacting"
        )
    }

    /// À l'ouverture du démon : un état persisté qui implique un agent
    /// vivant repasse en interrupted — et on le journalise pour que les
    /// replays d'historique côté client ne ressuscitent pas "working".
    pub fn reconcile_state(&self) {
        let needs = {
            let mut m = self.meta.lock().unwrap();
            match m.state.as_str() {
                "running" | "working" | "waiting_input" | "idle" | "starting" | "compacting" => {
                    m.state = "interrupted".into();
                    m.state_since = Some(proto::now_unix());
                    true
                }
                "error" => {
                    // L'erreur concernait un process mort avec le démon
                    // et aucun hold ne survit à l'open (en mémoire) —
                    // garder « error » figerait la session (les gardes
                    // orch/acctl bloqueraient toute relance) alors que
                    // rien n'est réellement retenu.
                    m.state = "interrupted".into();
                    m.state_since = Some(proto::now_unix());
                    m.last_error = None;
                    true
                }
                _ => false,
            }
        };
        if needs {
            self.save_meta();
            self.emit(EventKind::StatusChanged {
                state: "interrupted".into(),
            });
        }
    }
}

/// Vrai si l'erreur est un timeout du `session/load` lui-même (idle ou
/// max) — le seul cas où retenter spawn_attempts à l'identique est
/// voué au même échec (#575). Les timeouts d'`initialize`/`session/new`
/// ou les erreurs load non-timeout gardent le retry borné.
fn session_load_timeout(msg: &str) -> bool {
    let m = msg.to_lowercase();
    // Forme exacte du timeout LOCAL (« acp session/load: timeout — … »,
    // acp_request_active/inner) : une erreur applicative transitoire
    // du type « timeout waiting for session lock » contient « timeout »
    // mais pas « acp session/load: », et le repli session/new après
    // perte de contexte préfixe « session/new (fallback after
    // session/load) » — ce « session/load » est du contexte, pas la
    // méthode en timeout : elle garde son retry borné (#575 review).
    m.contains("acp session/load: timeout —")
}

/// session/load en échec : vrai quand l'erreur signale une session
/// native encore VERROUILLÉE ou un empêchement transitoire — le repli
/// session/new serait alors une perte de contexte silencieuse (la
/// session existe toujours, tenue par un TUI ou un autre démon), et le
/// retry de spawn_attempts/fork peut la libérer. Tout le reste est
/// traité comme définitif (« Session not found », store vidé, id
/// inconnu, erreur interne de l'agent) → repli sur session/new :
/// une session recréée vaut mieux qu'une session coincée à vie.
fn load_err_keeps_native(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "already open",
        "in use",
        "locked",
        "busy",
        "temporar",
        "timeout",
        "timed out",
        "unavailable",
        // Mort du backend en plein load (#518) : transitoire côté
        // démon — le respawn borné retente le load sur un process
        // frais ; replier sur session/new perdrait le contexte natif.
        "process exited",
        "process not running",
        "agent exited",
    ]
    .iter()
    .any(|k| m.contains(k))
}

#[cfg(test)]
mod tests;
