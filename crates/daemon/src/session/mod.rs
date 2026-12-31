//! Session : état complet d'une session agent — meta, journal, process
//! ACP, file de prompts, retenue de compact. L'`impl Session` est éclatée
//! en sous-modules par domaine :
//!   agent.rs   — cycle de vie du process (spawn, lecture des lignes, exit, kill)
//!   prompt.rs  — envois user/peer, file d'attente, réponses perm./questions
//!   compact.rs — retenue des prompts pendant un /compact agent-side
//!   config.rs  — mode/modèle/groupe/titre/options de config dynamiques
//!   cwd.rs     — cwd « effectif » déclaré par l'agent (reported_cwd → term_open)
//!   pins.rs    — messages épinglés persistés (pinned.json)
//!   watch.rs   — watchdog « tour silencieux » (events agent, nudge)

mod agent;
mod compact;
mod config;
mod consumption;
mod cwd;
mod pins;
mod prompt;
mod ratelimit;
mod steps;
mod tool_context;
mod watch;

/// Défauts compilés des bornes session/load — budget d'attente de
/// wait_revived_or_done quand le spawn en vol n'a pas de hints.
pub(crate) use agent::HANDSHAKE_SESSION_MAX;
/// Issue d'un steer_queued — le serveur la traduit en {delivered, reason}.
pub(crate) use prompt::SteerOutcome;

use anyhow::{Context, Result};
use proto::{Event, EventKind, SessionMeta};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::process::Child;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::error;

use self::compact::{compact_done_text, compact_reject_text, CompactGuard};
use crate::caps::CapsRegistry;
use crate::journal::{self, Journal};
use crate::server::{CompactPartial, CompactPolicy, CompactSrc};

/// Requête émise par l'agent, en attente de réponse d'un client.
enum PendingAgent {
    Permission { acp_id: Value },
    Question { acp_id: Value },
}

/// Retenue active pendant un compact agent-side. `used_at_start` sert
/// de référence au signal "context compacted", `timer` est le garde-fou,
/// `auto` marque un compact déclenché par le démon sur seuil de
/// contexte (→ « continue your task » relancé automatiquement à la fin).
struct CompactHold {
    used_at_start: Option<u64>,
    timer: tokio::task::JoinHandle<()>,
    auto: bool,
    /// Borne du garde-fou au moment de l'armement — reprise dans le
    /// message de timeout pour que le client affiche la vraie valeur.
    timeout_secs: u64,
}

/// Retenue active après un tour `session/prompt` en échec — miroir de
/// `CompactHold` : le drain s'arrête en conservant `busy`, les envois
/// s'enfilent jusqu'à la sortie du hold (timer de retry pour
/// `rate_limit`, action explicite sinon). `timer` : None = jamais de
/// retry automatique (model/auth/other — seul l'utilisateur lève).
struct ErrorHold {
    timer: Option<tokio::task::JoinHandle<()>>,
}

/// Borne des respawns « backend mort » consécutifs sans tour réussi
/// (#518) : un claude qui meurt à chaque spawn (crash-loop) ne doit
/// pas faire tourner kill+session/load en boucle — passé ce nombre
/// la session reste en « error » (visible, last_error `dead`) et la
/// reprise passe par une action explicite ou l'orchestrateur.
pub(super) const DEAD_RESPAWN_MAX: u64 = 3;

/// Vérification post-application d'une valeur de config (#471) :
/// `want` = valeur demandée, `reported_gen` = génération des
/// configOptions rapportées au moment de l'armement (un rapport
/// postérieur seul peut juger la demande à l'échéance), `seq` =
/// génération d'armement (un ré-armement sur la même clé invalide le
/// timer de l'ancienne).
struct ConfigVerify {
    want: String,
    reported_gen: u64,
    seq: u64,
}

/// Mode/modèle à (ré-)affirmer via ACP après le handshake de spawn.
/// `quiet` : true pour les ré-affirmations de respawn (resume/wake/
/// clear/fork/boot) — la valeur peut venir d'un report agent hors des
/// options annoncées, rien à signaler ; false à la création, où une
/// demande non résoluble mérite un warning explicite.
#[derive(Clone, Default)]
pub(crate) struct SpawnCfg {
    pub mode: Option<String>,
    pub model: Option<String>,
    pub quiet: bool,
}

/// Indices de spawn dérivés du profil + meta de session (construits par
/// le serveur, `spawn_hints`) : `_meta` additionnel injecté dans
/// session/new|load (options propres à l'adaptateur — advisor
/// claude-code-acp) et ids des modèles « extra » du profil à fusionner
/// dans `available_models` après le handshake.
#[derive(Clone, Default)]
pub(crate) struct SpawnHints {
    pub acp_meta: Option<Value>,
    pub extra_models: Vec<String>,
    /// `advisor_models` du profil — resynchronisé dans meta à chaque
    /// spawn (une session créée avant l'ajout de la clé voit le
    /// sélecteur sans être recréée).
    pub advisor_models: Vec<String>,
    /// Racines de skills à synchroniser avant le spawn (chemins absolus
    /// `<cwd>/<dir-provider>` — calculés par le serveur depuis le profil
    /// + `provision_skills`, skills.rs). Vide = pas de provisionnement.
    pub skills_roots: Vec<PathBuf>,
    /// Bornes `session/load` résolues depuis `[session_load]`
    /// (config.toml — #575) : None = défauts compilés du handshake
    /// (spawns hors serveur, tests).
    pub load_idle: Option<std::time::Duration>,
    pub load_max: Option<std::time::Duration>,
}

pub struct Session {
    pub dir: PathBuf,
    pub meta: Mutex<SessionMeta>,
    pub journal: Journal,
    /// Diffusion live vers les clients subscribés.
    pub events_tx: broadcast::Sender<Event>,
    /// Lignes à écrire sur le stdin de l'agent.
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<agent::StdinLine>>>,
    /// Requêtes ACP sortantes en attente de réponse.
    acp_pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    /// Permissions / questions de l'agent en attente de réponse utilisateur.
    pending_agent: Mutex<HashMap<String, PendingAgent>>,
    acp_next_id: AtomicU64,
    /// Buffer de texte en cours d'accumulation (compactage des chunks).
    cur_text: Mutex<Option<(String, String)>>,
    /// Dernier bloc agent texte/pensée journalisé (is_thought, texte
    /// normalisé) — ancre de l'anti-doublon : un agent peut réémettre
    /// sa réponse en pensée après le message (ou l'inverse) ; la copie
    /// ne se journalise pas. La comparaison porte sur les blocs texte
    /// (les events intermédiaires — tool_call, status… — n'y coupent
    /// pas : le cas observé est message → tool_call → pensée identique).
    /// Remise à zéro à chaque message user/peer et au reset du journal :
    /// répéter un texte dans un nouveau cycle est un contenu légitime.
    last_text: Mutex<Option<(bool, String)>>,
    /// Titre/kind vus pour chaque tool call (pour les updates ultérieurs).
    tool_calls: Mutex<HashMap<String, (String, String)>>,
    /// Champs annoncés des tool calls en cours — complètent les
    /// demandes de permission (#587).
    tool_context: Mutex<tool_context::ToolContext>,
    /// Messages épinglés (persistés pinned.json — pins.rs).
    pinned: Mutex<Vec<proto::PinEntry>>,
    /// Étapes de tâche publiées par l'agent (persistées steps.json —
    /// steps.rs), remplacées en entier à chaque session_set_steps.
    steps: Mutex<Vec<proto::SessionStep>>,
    /// Dernier instantané rate limit provider (rate_limit_update ACP,
    /// ratelimit.rs) — mémoire vive : une session morte n'a plus de
    /// quota à suivre, et le journal rejoué reconstruit l'historique.
    rate_limit: Mutex<Option<proto::RateLimitInfo>>,
    /// Signature du dernier état SIGNIFICATIF émis — la dedupe : les
    /// events agent arrivent à chaque réponse API, on ne journalise
    /// l'event `rate_limit` que sur changement réel.
    rate_limit_sig: Mutex<Option<String>>,
    /// Sonde de consommation provider (#520) : binaire agent capturé
    /// au spawn + TTL de la lecture du store externe (sessions.db
    /// devin) — voir session/consumption.rs.
    consumption_probe: Mutex<consumption::ConsumptionProbe>,
    /// Vrai pendant session/load : les updates d'historique rejoué sont
    /// ignorés (le journal local est déjà la source de vérité).
    loading_replay: std::sync::atomic::AtomicBool,
    /// Vrai pendant TOUT session/load (skip_replay ou non) — pilote le
    /// compteur de progression « N events rejoués » et le debounce des
    /// save_meta (les events méta rejoués ne doivent pas écrire
    /// meta.json par event — I/O amplifiée sur un replay de ~85k
    /// updates, #271).
    load_active: std::sync::atomic::AtomicBool,
    /// Updates session/update vus depuis le début du load courant.
    replay_seen: AtomicU64,
    /// Throttle du sysline de progression (un report toutes les ~10 s).
    replay_report_at: Mutex<std::time::Instant>,
    /// meta.json sale pendant load_active — persisté une seule fois à
    /// la fin du load (end_load_replay → flush_meta_save).
    meta_dirty: std::sync::atomic::AtomicBool,
    /// « resume --fresh » / abandon du contexte natif : le prochain
    /// spawn_agent repart en session/new quoi qu'il arrive — y compris
    /// un spawn déjà en file derrière le spawn_lock qui aurait capturé
    /// l'ancien native_session_id avant le clear.
    force_new_context: std::sync::atomic::AtomicBool,
    /// Un tour session/prompt en cours (le runner draine la file).
    busy: std::sync::atomic::AtomicBool,
    /// Requêtes session/prompt en vol (runner + steer concurrents) —
    /// l'état ne repasse idle que quand toutes sont terminées.
    active_prompts: AtomicU64,
    /// `session/rename` ACP différé : le titre local est posé d'office
    /// (meta) mais l'appel agent attend la fin du tour en vol — un RPC
    /// pendant session/prompt peut avorter le tour silencieusement
    /// (#183). Posé entre deux tours ou à la fin du drain.
    pending_rename: Mutex<Option<String>>,
    /// Rejeu `replay_model_scoped_config` armé par une annonce
    /// configOptions dont le modèle courant a CHANGÉ hors fenêtre de
    /// spawn (re-résolution provider au premier tour, bascule côté
    /// agent…) : les options par-modèle (thought_level…) ont pu
    /// retomber à leur défaut — desired_config les ré-affirme au
    /// prochain point sûr, même contrainte #183 que pending_rename
    /// (#496). Soldé par flush_pending_config_replay entre deux tours,
    /// fin de drain, ou spawn d'une tâche quand la session est idle.
    pending_model_scoped_replay: std::sync::atomic::AtomicBool,
    /// `session/rename` déclaré supporté par l'agent : un premier refus
    /// « method not found » (-32601) le marque non supporté pour la
    /// durée de la session — l'appel est optionnel, pas la peine de
    /// retenter (et de risquer le stall) à chaque rename (#183).
    rename_supported: std::sync::atomic::AtomicBool,
    /// `session/set_config_option` déclaré supporté : même logique que
    /// rename_supported — les agents à modes/models ACP standard sans
    /// configOptions (claude-code-acp) répondent « Method not found » ;
    /// après le premier refus les appels sont soldés localement et les
    /// valeurs model/mode passent par les setters dédiés
    /// (session/set_model, session/set_mode) ou le repli prévu.
    config_option_supported: std::sync::atomic::AtomicBool,
    /// Le prochain exit du process agent est VOLONTAIRE (kill(),
    /// delete, fork…) : on_agent_exit ne doit pas le comptabiliser
    /// comme un crash (last_error). Posé par kill(), lu et soldé par
    /// on_agent_exit, remis à zéro par chaque spawn_agent — les kills
    /// supprimés par la génération (sleep/respawn) laissent le flag
    /// jusqu'au prochain spawn, sans effet (pas de process entre-temps).
    expected_exit: std::sync::atomic::AtomicBool,
    /// Vrai une fois la passe de shutdown (`kill_all_session_trees`)
    /// armée — update/rollback/restart et arrêt propre : plus aucun
    /// spawn_agent ne doit aboutir, sinon le nouveau process
    /// échapperait à la passe de kill et fuirait à
    /// `process::exit` (#546). Les spawns déjà en vol sont de toute
    /// façon avortés par l'invalidation de génération du kill.
    pub(crate) shutdown: Arc<std::sync::atomic::AtomicBool>,
    /// Backend de l'agent rapporté MORT alors que l'adaptateur, lui,
    /// reste vivant (claude CLI mort sous acp-claude — le « zombie »
    /// de #518) : notification `agent_process_exited` ou échec RPC
    /// « process not running »/« process exited ». is_alive() rend
    /// faux tant que ce flag tient → les envois repartent sur le
    /// chemin de réveil/respawn au lieu de partir dans un cadavre.
    /// Soldé par le prochain spawn (spawn_agent_once).
    agent_dead: std::sync::atomic::AtomicBool,
    /// Demande de respawn pour backend mort — posée par
    /// note_agent_dead, consommée par la boucle watchdog
    /// (watchdog_respawn mode DeadBackend, même kill+session/load
    /// que le backstop #501).
    dead_respawn_req: std::sync::atomic::AtomicBool,
    /// Respawns backend-mort consécutifs SANS tour réussi entre-temps
    /// — borne la boucle quand le backend meurt à chaque spawn
    /// (crash-loop) : au-delà de DEAD_RESPAWN_MAX on cesse de
    /// réessayer, l'état « error » + syslines restent le signal.
    /// Remis à zéro par un tour mené à bien (TurnOutcome::Ok).
    dead_respawn_fails: AtomicU64,
    /// Vrai si le process agent actuel a été spawné avec
    /// `CLAUDE_CODE_OAUTH_TOKEN` dans son env (pose setup-token #480
    /// ou env du démon) — le process n'utilise alors plus le fichier
    /// `~/.claude/.credentials.json` : ni race de refresh, ni wipe.
    /// Reflète l'env RÉEL du spawn, pas le profil courant : une
    /// session lancée AVANT la pose du token garde `false` tant
    /// qu'elle n'a pas respawné (auth_race_risk reste conservateur).
    pub oauth_token_env: std::sync::atomic::AtomicBool,
    /// Sorties visibles du tour en vol (texte/pensée/tool call) —
    /// snapshot au départ du `session/prompt` puis comparé à la fin :
    /// inchangé = tour terminé sans rien produire → tracer (#183),
    /// end_turn propre et avortement silencieux sinon indistinguables.
    turn_outputs: AtomicU64,
    /// Watchdog « tour silencieux » : horloge du dernier event agent
    /// + flags de l'épisode de silence courant (watch.rs).
    watch: Mutex<watch::TurnWatch>,
    /// Tool calls en vol (statut Pending/Running, non terminés) —
    /// pendant leur attente un silence d'events est normal : le
    /// watchdog journalise mais ne nudge pas (watch.rs). L'instant
    /// d'entrée borne l'attente : un tool « en vol » depuis plus du
    /// plafond est évincé pour ne pas masquer un wedge né entre le
    /// tool_use et son exécution (#501).
    tool_inflight: Mutex<HashMap<String, std::time::Instant>>,
    /// Call ids des tool_inflight marqués « sidechain » par
    /// l'adaptateur (tool_call.sidechain, #585) : un sous-agent peut
    /// poursuivre son outil APRÈS la résolution du prompt principal —
    /// la purge de fin de tour les conserve pour que le watchdog
    /// continue de voir l'attente légitime (review #652 r8).
    tool_inflight_bg: Mutex<HashSet<String>>,
    /// Messages en attente d'un tour libre (FIFO) : la provenance
    /// décide si le drain journalise un `user_message` (user) ou un
    /// `peer_message` à la remise effective (pair). Un prompt pair
    /// en file ne doit PAS apparaître dans la discussion du destinataire
    /// avant livraison — il peut encore être édité, retiré ou requeué.
    prompt_queue: Mutex<std::collections::VecDeque<QueuedPrompt>>,
    /// Dernière livraison ayant échoué un tour (`next`/`src`/`peer`
    /// au moment de l'échec) — voir l'init pour l'usage.
    last_failed_prompt: Mutex<Option<QueuedPrompt>>,
    /// Steers en vol : textes des session/prompt concurrents tentés et
    /// pas encore écrits sur stdin (remise effective, #498 — bulle
    /// journalisée et entrée soldée dès l'écriture ; refusé avant
    /// l'écriture ou réponse d'erreur → remis en file). Exposés à côté
    /// de la file (« injection en cours ») : jamais de bulle user pour
    /// un message qui peut resservir en file (#469).
    steer_pending: Mutex<Vec<String>>,
    /// Sessions sources des steers pair en vol (session/prompt
    /// concurrent pas encore résolu) : le PeerMessage n'est journalisé
    /// qu'à la remise effective (#472) — sans cette trace, un message
    /// pair injecté en cours de tour serait invisible pour la
    /// détection orchestrateur « le reviewer a-t-il été entendu ».
    /// Chaque entrée porte la marque d'envoi du message : un steer
    /// plus ancien que le watermark du round ne compte pas.
    peer_steer_flight: Mutex<Vec<(String, f64)>>,
    /// Compact agent-side en cours : les prompts sont retenus en file
    /// jusqu'au signal de fin (contexte réduit, message, cancel,
    /// timeout) — un prompt livré pendant le compact l'annulerait.
    compacting: Mutex<Option<CompactHold>>,
    /// Compaction native pilotée par l'AGENT en cours (compaction_update
    /// in_progress sans hold daemon, #525) : l'état « compacting » est
    /// posé pour la rendre visible — soldée par note_agent_compact_end.
    agent_compacting: std::sync::atomic::AtomicBool,
    /// Activité de l'agent HORS prompt résolu (agent_activity de
    /// l'adaptateur, #585) : sidechain Task / tour autonome. Persisté
    /// — pas une simple transition — car le signal peut arriver
    /// pendant que la session est encore « working » (la réponse
    /// session/prompt et la notification courent sur le même fil) :
    /// sans drapeau, la transition idle du prompt_rpc recouvrirait
    /// un « working » que le no-op n'a pas posé et l'épisode
    /// resterait invisible (review #652).
    agent_bg_active: std::sync::atomic::AtomicBool,
    /// Garde-fou anti-boucle de l'auto-compact (#412) — voir compact.rs.
    compact_guard: Mutex<CompactGuard>,
    /// Dernier tour en échec : livraison suspendue — le runner a breaké
    /// en conservant `busy`. Levée par le timer de retry (`rate_limit`)
    /// ou une action explicite (send user, force, set_model, respawn,
    /// /clear). Distinct de `compacting` : une session en erreur reste
    /// « error » (visible) et ne relance pas « continue your task ».
    error_hold: Mutex<Option<ErrorHold>>,
    /// Cache des capacités par profil agent (agent_caps.json) —
    /// alimenté aux handshakes et config_option_update (caps.rs).
    caps: Arc<CapsRegistry>,
    /// Seuil du compact auto résolu à l'open : global `[compact]` +
    /// override `[agents.<id>.compact]` (server/cfg.rs, CompactSrc) —
    /// l'override session (compact.json, clés `ac.compact_*`) s'applique
    /// par-dessus à chaque lecture via compact_policy().
    compact_base: CompactPolicy,
    /// Override du seuil persisté en `compact.json` (sidecar, clés
    /// `ac.compact_*` de setcfg) — session > agent > global.
    compact_override: Mutex<CompactPartial>,
    /// Self-ref pour lancer des tâches internes (drain, timer compact).
    me: Weak<Session>,
    /// Incrémentée à chaque spawn — le reader d'un vieux process compare
    /// sa génération à la courante : périmée → son on_agent_exit se tait
    /// (pas de "agent exited"/dead ni de take() sur le child du successeur).
    spawn_gen: AtomicU64,
    /// Dernière génération dont on_agent_exit a déjà été traité — EOF
    /// stdout et watcher try_wait peuvent signaler la même mort : un
    /// seul passage fait le ménage, le comptage last_error et la
    /// sysline (#546).
    exit_claimed: AtomicU64,
    /// Incrémentée à chaque écriture de `meta.config_options` (réponse
    /// session/new|load ou event config_option_update) et à chaque
    /// annonce fraîche `modes`/`models`/`available_*` du handshake —
    /// permet de distinguer une liste de valeurs FRAÎCHEMENT annoncée
    /// pendant le spawn courant d'un cache persisté potentiellement
    /// périmé (le replay pending_config n'y fait un drop définitif que
    /// sur frais).
    config_gen: AtomicU64,
    /// Dernière valeur effective journalisée par clé de config
    /// (timeline #447) — `note_config_timeline` n'émet un sysline
    /// `config_changed` que pour les écarts entre l'état effectif
    /// courant et ce qui a déjà été tracé. En mémoire seule : un
    /// restart du démon réémet l'état courant une fois (précédent :
    /// config_rejected).
    config_timeline: Mutex<BTreeMap<String, String>>,
    /// `config_id` → valeur déjà signalée comme refus définitif au
    /// replay pending_config — déduplique l'event système (une valeur
    /// impossible ne réémet pas à chaque spawn) et empêche le
    /// reconcile de la re-pendre. En mémoire seule : un restart du
    /// démon réémet l'event une fois, acceptable. Nettoyée quand la
    /// clé est appliquée avec succès, et par revive_rejected_config
    /// quand une annonce fraîche la rend à nouveau résolvable.
    config_rejected: Mutex<HashMap<String, String>>,
    /// Vérifications post-application en attente (#471) :
    /// `config_id` → valeur demandée dont l'application a réussi mais
    /// n'a produit aucune configOptions en retour (ni réponse
    /// set_config_option ni session/set_model — canal sans read-back).
    /// La prochaine annonce configOptions tranche via
    /// `check_config_verify` ; à l'échéance `expire_config_verify`
    /// signale l'incertitude au lieu de laisser croire à une
    /// confirmation. En mémoire seule : un restart démon abandonne
    /// les vérifications en vol (elles sont re-armées au prochain
    /// apply).
    config_verify: Mutex<HashMap<String, ConfigVerify>>,
    /// Dernières configOptions RAPPORTÉES par l'agent (handshake,
    /// config_option_update, configOptions jointes à une réponse RPC)
    /// — #471. Distincte de `meta.config_options` : celle-ci reçoit
    /// aussi des écritures optimistes (valeur demandée en l'absence de
    /// read-back) qui feraient croire à une confirmation à l'échéance
    /// de `expire_config_verify`.
    config_reported: Mutex<Vec<proto::ConfigOption>>,
    /// Génération des `config_reported` — incrémentée à chaque annonce
    /// agent ingérée. `ConfigVerify` la capture à l'armement : à
    /// l'échéance, seul un rapport postérieur peut produire un
    /// `config_mismatch` (un rapport périmé reste `config_unverified`).
    config_reported_gen: AtomicU64,
    /// Séquence d'armement des vérifications — une ré-armement
    /// (nouvelle tentative sur la même clé) invalide le timer de
    /// l'ancienne.
    config_verify_seq: AtomicU64,
    /// Divergences demandée/rapportée déjà signalées — déduplique les
    /// syslines `config_mismatch` quand le même écart est re-joué à
    /// chaque spawn via desired_config/pending_config.
    config_mismatch_seen: Mutex<HashSet<String>>,
    /// Baseline du seuil compact : vrai dès qu'un usage_update LIVE a
    /// été vu depuis le dernier spawn. Reset au spawn → le premier
    /// update live compte comme un franchissement quand il est déjà au
    /// seuil (session reprise « chaude »), sans jamais déclencher sur
    /// les updates rejoués du session/load.
    usage_seen: std::sync::atomic::AtomicBool,
    /// Génération qu'un kill_for_respawn vient d'invalider (dernier en
    /// date) — un spawn concurrent la compare à sa génération de départ
    /// : > départ = kill/rebind intervenu pendant SON spawn → la session
    /// appartient au nouveau cycle, l'erreur du spawn doit se taire.
    supplant_mark: AtomicU64,
    /// Génération courante au moment du dernier reset de contexte
    /// (clear_context ou rebind natif) — les steers en vol capturés à
    /// gen ≤ mark appartiennent à l'ancien contexte : abandon pur.
    /// Les respawns à contexte préservé (sleep, override, kill) ne
    /// stampe pas ce mark → leurs steers interrompus sont remis en
    /// file plutôt que perdus en silence (#469 review).
    context_reset_mark: AtomicU64,
    /// Génération du process tué par kill_failed_spawn (handshake raté)
    /// — son on_agent_exit doit faire le ménage sans poser « dead » ni
    /// journaliser « agent process exited » : l'état final appartient à
    /// l'appelant du spawn. CAS par génération : un marqueur périmé ne
    /// peut pas éteindre l'exit d'un autre process.
    suppress_exit_gen: AtomicU64,
    /// Réveil (respawn auto sur envoi vers une session "asleep") en cours —
    /// déduplique les envois concurrents : les suivants s'enfilent sans
    /// relancer un second spawn.
    waking: std::sync::atomic::AtomicBool,
    /// Rejeu catalogue consécutifs + halt — borne la chaîne
    /// reapply→apply→respawn→reapply quand session/load dégrade en
    /// session/new à chaque itération (sid instable : store provider
    /// illisible, sid expirant…). Remis à zéro par toute action
    /// explicite (sélection modèle, stage, /clear, création).
    catalogue_reapply_streak: AtomicU64,
    catalogue_reapply_halted: std::sync::atomic::AtomicBool,
    /// Override catalogue en vol (sleep→`model_override_cmd`) : le
    /// process ACP est mort et le `devin -r` tourne — tout spawn
    /// concurrent violerait l'invariant du side-channel. spawn_agent
    /// et les chemins de réveil le respectent.
    catalogue_override_active: std::sync::atomic::AtomicBool,
    /// Sérialise apply_catalogue_model par session : deux `devin -r`
    /// concurrents sur le même sid = last-writer-wins incohérent
    /// entre store provider et meta. Relâché avant le respawn final
    /// (le reapply interne à ce respawn est séquentiel, pas concurrent).
    catalogue_apply_lock: tokio::sync::Mutex<()>,
    /// Spawn en vol (process + handshake session/load) — le stdin est posé
    /// avant la fin du handshake : les envois doivent s'enfiler, un drain
    /// livrerait un "Session not found" sur l'agent pas encore prêt.
    spawning: std::sync::atomic::AtomicBool,
    /// Le DERNIER spawn a-t-on tenté un session/load du contexte
    /// natif existant (resume_native_id effectif — après
    /// force_new_context) ? Pose par spawn_agent sous le spawn_lock,
    /// donc toujours frais quand lu après la fin d'un spawn. Sert à
    /// wait_revived_or_done : le prompt « continue please » de la
    /// reprise post-crash n'a de sens que pour une vraie reprise du
    /// même contexte — un /clear ou un --fresh n'y a pas droit
    /// (#575 review).
    last_spawn_resume: std::sync::atomic::AtomicBool,
    /// Clés « mode »/« model » pour lesquelles un appel EXTERNE a été
    /// parqué pendant le spawn en cours (config_parked → pending_config)
    /// — apply_spawn_config ne doit pas ré-imposer la config de
    /// création par-dessus une intention utilisateur plus récente.
    /// Purgé à chaque spawn.
    spawn_user_cfg: Mutex<std::collections::BTreeSet<String>>,
    /// Un runner drain_queue actif — singleton via CAS : spawn_drain peut
    /// être appelé libéralement (hook post-spawn, wake_done, end_compact)
    /// sans risque de deux runners livrant la file en parallèle.
    runner_active: std::sync::atomic::AtomicBool,
    /// Envoi dedoublonné pendant un réveil en vol (missed wakeup) : si
    /// ce réveil finit avec la session retournée "asleep" (sleep en
    /// vol, échec), la tâche enchaîne un nouveau réveil pour livrer la
    /// file — sans ça l'envoi enfilé resterait orphelin jusqu'au
    /// suivant alors que le caller a reçu "resuming: true". Consommé
    /// une fois par chaîne : un échec persistant ne boucle pas.
    wake_pending: std::sync::atomic::AtomicBool,
    /// Sérialise spawn_agent (tentatives + handshake) : un sleep peut
    /// interrompre un réveil en vol et un nouvel envoi relancer un
    /// respawn concurrent — deux spawn_agent_once parallèles se
    /// marcheraient sur stdin_tx/child (handshakes ACP entremêlés).
    /// Couvre aussi resume_session pendant un spawn.
    spawn_lock: tokio::sync::Mutex<()>,
    /// `(Child, pid)` posés ensemble : une fois l'enfant moissonné
    /// (`try_wait`/`wait`) `Child::id()` rend `None` mais le groupe
    /// de processus survit — le pid capturé au spawn reste la base
    /// du killpg de l'arbre (#546). Verrou unique : pas de fenêtre
    /// entre le child et son pid (kill volontaire pendant le reap du
    /// watcher ne doit pas sauter le killpg).
    child: Mutex<Option<(Child, Option<u32>)>>,
}

/// Texte ramené à sa forme de comparaison anti-doublon : espaces
/// collapsés — le rendu markdown est insensible à ces différences.
fn norm_collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Forme compacte des snapshots d'état #523 : `commands_available` /
/// `config_options` sont des catalogues NON BORNÉS (descriptions de
/// skills, familles de modèles — ~30-100 Ko sur les agents très
/// outillés) qui ne sont pas des messages. La vérité fraîche vit
/// dans meta — `session_info`/`session_catalogs`, déjà consultés par
/// le client à l'ouverture et re-sondés sur l'event live. Les
/// journaliser en clair dupliquait le catalogue dans CHAQUE journal
/// de session et faisaient sauter la borne de frame → `event_omitted`
/// au boot. L'event devient une sysline de dénombrement ; `model`
/// reste dans params pour la timeline de coûts (usage.rs).
/// `cap_event` réutilise la même forme pour les journaux d'avant.
pub(crate) fn catalog_snapshot(kind: &EventKind) -> Option<EventKind> {
    match kind {
        EventKind::CommandsAvailable { commands } => Some(EventKind::sys(
            "commands_snapshot",
            serde_json::json!({ "commands": commands.len() }),
            format!("{} commands available", commands.len()),
        )),
        EventKind::ConfigOptions { options } => {
            let model_opt = options
                .iter()
                .find(|o| o.id == "model" || o.category == "model");
            let models = model_opt.map(|o| o.options.len()).unwrap_or(0);
            // currentValue est agent-contrôlé comme le reste du
            // catalogue — borné : la sysline doit rester petite même
            // sur une valeur pathologique (revue #588).
            let model: String = model_opt
                .map(|o| o.current_value.trim())
                .unwrap_or("")
                .chars()
                .take(256)
                .collect();
            Some(EventKind::sys(
                "config_snapshot",
                serde_json::json!({
                    "options": options.len(),
                    "models": models,
                    "model": model,
                }),
                format!(
                    "{} config options · {} model values · current {}",
                    options.len(),
                    models,
                    model
                ),
            ))
        }
        _ => None,
    }
}

/// Amorce l'ancre anti-doublon depuis la queue du journal à l'open :
/// le bloc texte agent le plus récent fixe l'état, sauf si un message
/// user/peer plus récent a déjà ouvert un nouveau tour. Un écho émis
/// juste après un restart du démon reste ainsi couvert par la dédup.
fn seed_text_anchor(journal: &Journal, dir: &std::path::Path) -> Option<(bool, String)> {
    let page = journal.read_page(dir, None, 50).ok()?;
    for e in page.iter().rev() {
        match &e.kind {
            EventKind::AgentText { text } => return Some((false, norm_collapse(text))),
            EventKind::AgentThought { text } => return Some((true, norm_collapse(text))),
            EventKind::UserMessage { .. } | EventKind::PeerMessage { .. } => return None,
            _ => {}
        }
    }
    None
}

/// Provenance d'un prompt en file — détermine si le drain journalise un
/// `user_message` (user), un `peer_message` (pair avec métadonnées) ou
/// passe en silence (pair sans event / auto).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptSrc {
    User,
    /// Message user déjà journalisé (première livraison tentée puis
    /// échouée sur kind retentable — rate_limit, agent mort) — le
    /// drain le livre sans réémettre un second `user_message`.
    /// Repasse à `User` si le texte est édité dans la file : le chat
    /// doit montrer la version réellement reçue par l'agent.
    UserJournaled,
    Peer,
    /// Prompt interne du démon (compact auto, reprise « continue your
    /// task ») : livré sans user_message — le System event émis au
    /// déclenchement garde la traçabilité, et `Auto` arme la retenue
    /// compact en mode auto (relance à la fin).
    Auto,
}

/// Entrée de file : texte à livrer + provenance. Pour un message pair
/// (`peer = Some`), `text` est le message BRUT (éditable tel quel dans
/// la file) — le prompt wrappé de provenance n'est construit qu'à la
/// remise effective, et l'event `PeerMessage` n'est émis qu'à ce
/// moment-là (drain ou steer accepté).
#[derive(Debug, Clone)]
struct QueuedPrompt {
    text: String,
    src: PromptSrc,
    peer: Option<PeerDelivery>,
}

impl QueuedPrompt {
    fn new(text: &str, src: PromptSrc) -> Self {
        Self {
            text: text.to_string(),
            src,
            peer: None,
        }
    }
}

/// Métadonnées d'un message agent→agent en attente ou en cours de
/// livraison : le texte brut (pour l'event et l'édition en file), le
/// gabarit du prompt wrappé (préfixe/suffixe autour du texte) et la
/// trace « peer_message déjà émis » pour ne pas le dupliquer quand une
/// première livraison a échoué sur un kind retentable.
#[derive(Debug, Clone)]
pub(crate) struct PeerDelivery {
    text: String,
    from_session: String,
    from_title: String,
    to_session: String,
    to_title: String,
    wrap_prefix: String,
    wrap_suffix: String,
    journaled: bool,
    /// Marque d'envoi (epoch s) figée à la création : recopiée dans
    /// l'event PeerMessage journalisé à la remise — l'orchestrateur
    /// compare cette date au watermark du round (#472 review).
    sent_at: f64,
}

impl PeerDelivery {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        text: String,
        from_session: String,
        from_title: String,
        to_session: String,
        to_title: String,
        wrap_prefix: String,
        wrap_suffix: String,
    ) -> Self {
        Self {
            text,
            from_session,
            from_title,
            to_session,
            to_title,
            wrap_prefix,
            wrap_suffix,
            journaled: false,
            sent_at: crate::server::orch::now_secs(),
        }
    }

    /// Texte brut du message pair (celui journalisé dans PeerMessage).
    pub(crate) fn raw_text(&self) -> &str {
        &self.text
    }

    /// Prompt effectivement remis à l'agent : le texte brut encapsulé
    /// dans la provenance (`---` + consigne de réponse du caller).
    pub(crate) fn wrap(&self, text: &str) -> String {
        format!("{}{}{}", self.wrap_prefix, text, self.wrap_suffix)
    }

    /// Event `PeerMessage` à journaliser dans le journal de la CIBLE à
    /// la remise effective — `text` = version livrée (post-édition en
    /// file), jamais le prompt wrappé.
    pub(crate) fn event(&self, text: &str) -> EventKind {
        EventKind::PeerMessage {
            from_session: self.from_session.clone(),
            from_title: self.from_title.clone(),
            to_session: self.to_session.clone(),
            to_title: self.to_title.clone(),
            text: text.to_string(),
            sent_at: Some(self.sent_at),
        }
    }

    /// Vrai si le `peer_message` correspondant a déjà été émis (première
    /// livraison tentée puis requeuée sur kind retentable).
    pub(crate) fn journaled(&self) -> bool {
        self.journaled
    }

    pub(crate) fn mark_journaled(&mut self) {
        self.journaled = true;
    }

    /// Une entrée de file pair « en attente » compte pour la détection
    /// orchestrateur « le reviewer a-t-il été entendu » : tant qu'elle
    /// n'est pas journalisée, elle n'apparaît pas encore dans le journal
    /// mais sa livraison est déjà engagée.
    pub(crate) fn sender_session(&self) -> &str {
        &self.from_session
    }

    /// Marque d'envoi du message (epoch s) — voir le champ.
    pub(crate) fn sent_at(&self) -> f64 {
        self.sent_at
    }
}

impl Session {
    /// Ouvre une session existante sur disque (sans spawn d'agent).
    /// `src` = seuils compact du démon (global + overrides par profil
    /// agent) — résolus contre `meta.agent` puis l'override sidecar.
    /// `caps` = cache démon des capacités par profil (agent_caps.json).
    /// Usage prod : `open_with` (drapeau de shutdown partagé).
    #[cfg(test)]
    pub fn open(
        dir: PathBuf,
        compact_src: &CompactSrc,
        caps: Arc<CapsRegistry>,
    ) -> Result<Arc<Self>> {
        Self::open_with(
            dir,
            compact_src,
            caps,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    /// `open` avec le drapeau de shutdown PARTAGÉ avec le démon :
    /// posé par `kill_all_session_trees` (update/restart/rollback/
    /// arrêt), il interdit tout spawn ultérieur — une session créée
    /// pendant la fenêtre d'exit hérite du flag et ne peut pas
    /// déposer d'arbre hors de la passe de kill (#546).
    pub fn open_with(
        dir: PathBuf,
        compact_src: &CompactSrc,
        caps: Arc<CapsRegistry>,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Arc<Self>> {
        let mut meta: SessionMeta = serde_json::from_str(
            &std::fs::read_to_string(dir.join("meta.json")).context("meta.json unreadable")?,
        )?;
        let journal = Journal::open(&dir)?;
        // Backfill state_since pour les meta.json d'avant #383 : le
        // dernier StatusChanged du journal date l'entrée dans l'état
        // courant. Best-effort — événement compacté/absent ou état
        // divergé (crash entre save_meta et emit) → None, le prochain
        // set_state posera la valeur exacte.
        let backfilled = if meta.state_since.is_none() {
            let found = journal
                .read_tail(&dir, 0, 500, 256 * 1024)
                .ok()
                .and_then(|(evs, ..)| {
                    // Le DERNIER StatusChanged date la transition la
                    // plus récente — accepté seulement s'il correspond
                    // à l'état persisté (un écart = journal et meta
                    // désynchronisés, ex. crash entre save_meta et
                    // emit → on préfère None plutôt qu'un âge faux).
                    let last = evs.iter().rev().find_map(|e| match &e.kind {
                        EventKind::StatusChanged { state } => Some((state, e.ts.as_str())),
                        _ => None,
                    })?;
                    if last.0 != &meta.state {
                        return None;
                    }
                    chrono::DateTime::parse_from_rfc3339(last.1)
                        .ok()
                        .map(|t| t.timestamp())
                });
            if let Some(ts) = found {
                meta.state_since = Some(ts);
                true
            } else {
                false
            }
        } else {
            false
        };
        let last_text = seed_text_anchor(&journal, &dir);
        // Chargés avant le struct literal : `dir` y est déplacé en
        // premier champ — un open_pins/open_steps(&dir) inline serait
        // un borrow-after-move.
        let pinned = Self::open_pins(&dir);
        let steps = Self::open_steps(&dir);
        let compact_base = compact_src.base_for(&meta.agent);
        let compact_override = Self::open_compact_override(&dir);
        let (events_tx, _) = broadcast::channel(1024);
        let s = Arc::new_cyclic(|me| Self {
            dir,
            meta: Mutex::new(meta),
            journal,
            events_tx,
            stdin_tx: Mutex::new(None),
            acp_pending: Mutex::new(HashMap::new()),
            pending_agent: Mutex::new(HashMap::new()),
            acp_next_id: AtomicU64::new(1),
            cur_text: Mutex::new(None),
            last_text: Mutex::new(last_text),
            tool_calls: Mutex::new(HashMap::new()),
            tool_context: Default::default(),
            pinned,
            steps,
            rate_limit: Mutex::new(None),
            rate_limit_sig: Mutex::new(None),
            consumption_probe: Mutex::new(consumption::ConsumptionProbe::default()),
            loading_replay: std::sync::atomic::AtomicBool::new(false),
            load_active: std::sync::atomic::AtomicBool::new(false),
            replay_seen: AtomicU64::new(0),
            replay_report_at: Mutex::new(std::time::Instant::now()),
            meta_dirty: std::sync::atomic::AtomicBool::new(false),
            force_new_context: std::sync::atomic::AtomicBool::new(false),
            busy: std::sync::atomic::AtomicBool::new(false),
            active_prompts: AtomicU64::new(0),
            pending_rename: Mutex::new(None),
            pending_model_scoped_replay: std::sync::atomic::AtomicBool::new(false),
            rename_supported: std::sync::atomic::AtomicBool::new(true),
            config_option_supported: std::sync::atomic::AtomicBool::new(true),
            expected_exit: std::sync::atomic::AtomicBool::new(false),
            shutdown,
            agent_dead: std::sync::atomic::AtomicBool::new(false),
            dead_respawn_req: std::sync::atomic::AtomicBool::new(false),
            dead_respawn_fails: AtomicU64::new(0),
            oauth_token_env: std::sync::atomic::AtomicBool::new(false),
            turn_outputs: AtomicU64::new(0),
            watch: Mutex::new(watch::TurnWatch::new()),
            tool_inflight: Mutex::new(HashMap::new()),
            tool_inflight_bg: Mutex::new(HashSet::new()),
            prompt_queue: Mutex::new(std::collections::VecDeque::new()),
            // Dernière livraison ayant échoué un tour : conservée pour
            // qu'une conversion quota → rate_limit tardive (snapshot
            // limited arrivé après le result) puisse la re-enfiler —
            // sinon la reprise programmée tirerait sur une file vide.
            last_failed_prompt: Mutex::new(None),
            steer_pending: Mutex::new(Vec::new()),
            peer_steer_flight: Mutex::new(Vec::new()),
            compacting: Mutex::new(None),
            agent_compacting: std::sync::atomic::AtomicBool::new(false),
            agent_bg_active: std::sync::atomic::AtomicBool::new(false),
            compact_guard: Mutex::new(CompactGuard::default()),
            error_hold: Mutex::new(None),
            caps,
            compact_base,
            compact_override,
            me: me.clone(),
            spawn_gen: AtomicU64::new(0),
            exit_claimed: AtomicU64::new(0),
            config_gen: AtomicU64::new(0),
            config_rejected: Mutex::new(HashMap::new()),
            config_verify: Mutex::new(HashMap::new()),
            config_reported: Mutex::new(Vec::new()),
            config_reported_gen: AtomicU64::new(0),
            config_verify_seq: AtomicU64::new(0),
            config_mismatch_seen: Mutex::new(HashSet::new()),
            config_timeline: Mutex::new(BTreeMap::new()),
            usage_seen: std::sync::atomic::AtomicBool::new(false),
            supplant_mark: AtomicU64::new(0),
            context_reset_mark: AtomicU64::new(0),
            suppress_exit_gen: AtomicU64::new(0),
            waking: std::sync::atomic::AtomicBool::new(false),
            catalogue_reapply_streak: AtomicU64::new(0),
            catalogue_reapply_halted: std::sync::atomic::AtomicBool::new(false),
            catalogue_override_active: std::sync::atomic::AtomicBool::new(false),
            catalogue_apply_lock: tokio::sync::Mutex::new(()),
            spawning: std::sync::atomic::AtomicBool::new(false),
            last_spawn_resume: std::sync::atomic::AtomicBool::new(false),
            spawn_user_cfg: Mutex::new(std::collections::BTreeSet::new()),
            runner_active: std::sync::atomic::AtomicBool::new(false),
            wake_pending: std::sync::atomic::AtomicBool::new(false),
            spawn_lock: tokio::sync::Mutex::new(()),
            child: Mutex::new(None),
        });
        // Persiste le backfill une fois — sinon il serait recalculé à
        // chaque open tant que meta.json ne porte pas le champ.
        if backfilled {
            s.save_meta();
        }
        Ok(s)
    }

    /// Crée le répertoire d'une nouvelle session.
    pub fn create_dir(root: &std::path::Path, meta: &SessionMeta) -> Result<PathBuf> {
        let dir = journal::session_dir(root, &meta.id);
        std::fs::create_dir_all(dir.join("blobs"))?;
        std::fs::write(dir.join("meta.json"), serde_json::to_string_pretty(meta)?)?;
        Ok(dir)
    }

    fn save_meta(&self) {
        // Pendant un session/load, les events méta rejoués (mode,
        // config, usage, commandes) arrivent en rafale — écrire
        // meta.json à chaque event sur un replay de ~85k updates
        // serait de l'I/O amplifiée (#271). On marque dirty et le
        // flush unique a lieu en fin de load (end_load_replay).
        if self.load_active.load(Ordering::SeqCst) {
            self.meta_dirty.store(true, Ordering::SeqCst);
            return;
        }
        self.write_meta();
    }

    fn write_meta(&self) {
        if let Ok(m) = self.meta.lock() {
            let _ = std::fs::write(
                self.dir.join("meta.json"),
                serde_json::to_string_pretty(&*m).unwrap_or_default(),
            );
        }
    }

    /// Persiste meta.json si des écritures ont été différées pendant un
    /// load — appelé en fin de session/load (agent.rs) et au reset des
    /// flags de spawn. No-op tant qu'un load est encore en vol (sa fin
    /// flushera) ou si rien n'est dirty.
    pub(super) fn flush_meta_save(&self) {
        if self.load_active.load(Ordering::SeqCst) {
            return;
        }
        if self.meta_dirty.swap(false, Ordering::SeqCst) {
            self.write_meta();
        }
    }

    pub fn meta_snapshot(&self) -> SessionMeta {
        self.meta.lock().unwrap().clone()
    }

    /// Seuil compact effectif : base (global → agent) + override
    /// session (compact.json). Recalculé à chaque lecture — un setcfg
    /// `ac.compact_*` prend effet immédiatement.
    pub(crate) fn compact_policy(&self) -> CompactPolicy {
        let mut p = self.compact_base.clone();
        self.compact_override.lock().unwrap().apply_to(&mut p);
        p
    }

    /// Override session brut (compact.json) — exposé à session_info
    /// pour que le client distingue « réglé sur cette session »
    /// d'« hérité » (agent/global) dans le sélecteur du header (#423).
    pub(crate) fn compact_override_snapshot(&self) -> CompactPartial {
        self.compact_override.lock().unwrap().clone()
    }

    // -----------------------------------------------------------------------
    // Journalisation
    // -----------------------------------------------------------------------

    /// Vrai pendant un session/load « refill » (skip_replay=false —
    /// fork, rebind : le journal est à reconstruire depuis l'historique
    /// rejoué). Les events sont alors journalisés
    /// normalement mais le push live aux abonnés est supprimé : un
    /// replay de ~85k updates ne doit ni flooder le DOM client ni
    /// saturer le lien — le client recharge sa queue au marqueur
    /// `history_replayed` de fin de load (#300). Le resume normal
    /// (skip_replay=true) n'est pas concerné : ses updates sont
    /// droppés avant tout emit.
    fn replay_journal_only(&self) -> bool {
        self.load_active.load(Ordering::SeqCst) && !self.loading_replay.load(Ordering::SeqCst)
    }

    pub fn emit(&self, kind: EventKind) {
        self.emit_inner(kind, false);
    }

    /// emit() dont le broadcast est garanti même pendant un replay
    /// « refill » — réservé aux syslines de progression et au marqueur
    /// de fin (le contenu rejoué, lui, reste journal-only, #300).
    fn emit_live(&self, kind: EventKind) {
        self.emit_inner(kind, true);
    }

    /// emit() sans flush préalable de cur_text — réservé aux events
    /// « bulle » d'un steer à la remise effective (user_message #469/
    /// #498, peer_message #472/#498) : la bulle doit précéder la
    /// réponse du steer dans le journal même quand son texte est déjà
    /// accumulé. La remise soldant steer_pending émet queue_changed
    /// juste après, qui flushe cur_text. Tout autre event passerait
    /// sinon APRÈS le flush d'emit_inner et inverserait l'ordre
    /// bulle/agent_text.
    pub(crate) fn emit_pre_flush(&self, kind: EventKind) {
        self.emit_inner_no_flush(kind, false);
    }

    fn emit_inner(&self, kind: EventKind, live: bool) {
        // Flush un éventuel texte accumulé avant tout event non-chunk.
        self.flush_text();
        self.emit_inner_no_flush(kind, live);
    }

    fn emit_inner_no_flush(&self, kind: EventKind, live: bool) {
        // Snapshots d'état non bornés → forme compacte (#523) : le
        // journal ET le push portent la sysline de dénombrement, le
        // client re-sonde les catalogues (session_info /
        // session_catalogs) — même forme live/replay, jamais de frame
        // hors budget.
        let kind = catalog_snapshot(&kind).unwrap_or(kind);
        // Même anti-doublon que flush_text pour les textes émis en
        // direct (un update `plan` produit un AgentText).
        let dup = match &kind {
            EventKind::AgentText { text } => self.is_text_dup(false, &norm_collapse(text)),
            EventKind::AgentThought { text } => self.is_text_dup(true, &norm_collapse(text)),
            _ => false,
        };
        if dup {
            return;
        }
        match self.journal.append(kind) {
            Ok(ev) => {
                self.note_text_anchor(&ev.kind);
                if Self::is_agent_output(&ev.kind) {
                    self.turn_outputs.fetch_add(1, Ordering::SeqCst);
                }
                if live || !self.replay_journal_only() {
                    let _ = self.events_tx.send(ev);
                }
            }
            Err(e) => error!("[{}] journal append failed: {e}", self.meta_snapshot().id),
        }
    }

    /// Production « visible » d'un tour : texte, pensée, tool call.
    /// Sert à détecter un `end_turn` qui n'a rien produit (#183) —
    /// un turn mort en silence ressemble sinon à un end_turn propre.
    fn is_agent_output(kind: &EventKind) -> bool {
        matches!(
            kind,
            EventKind::AgentText { .. }
                | EventKind::AgentThought { .. }
                | EventKind::ToolCall { .. }
                | EventKind::ToolCallUpdate { .. }
        )
    }

    /// Doublon de `is_thought`/`norm` par rapport au dernier bloc texte
    /// journalisé ? Le message identique à une pensée n'est PAS un
    /// doublon (contenu canonique) ; toute autre répétition en est une.
    fn is_text_dup(&self, is_thought: bool, norm: &str) -> bool {
        if norm.is_empty() {
            return false;
        }
        let last = self.last_text.lock().unwrap();
        let dup = matches!(last.as_ref(), Some((_, t)) if *t == norm);
        let prev_thought = last.as_ref().is_some_and(|p| p.0);
        dup && (is_thought || !prev_thought)
    }

    /// Maintient l'ancre anti-doublon : mémorise le dernier bloc
    /// texte/pensée d'agent journalisé ; un message user/peer ouvre un
    /// nouveau tour (répéter un texte y est légitime) → reset.
    fn note_text_anchor(&self, kind: &EventKind) {
        let mut last = self.last_text.lock().unwrap();
        match kind {
            EventKind::AgentText { text } => *last = Some((false, norm_collapse(text))),
            EventKind::AgentThought { text } => *last = Some((true, norm_collapse(text))),
            EventKind::UserMessage { .. } | EventKind::PeerMessage { .. } => *last = None,
            _ => {}
        }
    }

    /// Le journal repart à zéro (/clear, rebind de la session native) —
    /// le premier bloc texte du nouveau cycle n'est pas un doublon du
    /// dernier de l'ancien, même à contenu normalisé identique.
    pub fn reset_text_anchor(&self) {
        self.last_text.lock().unwrap().take();
    }

    /// Accumule un chunk de texte ; flushé au prochain event non-chunk ou fin de tour.
    fn push_chunk(&self, kind: &str, text: &str) {
        {
            let mut cur = self.cur_text.lock().unwrap();
            match &mut *cur {
                Some((k, buf)) if k == kind => buf.push_str(text),
                _ => {
                    // kind différent : flush l'ancien d'abord
                    drop(cur);
                    self.flush_text();
                    *self.cur_text.lock().unwrap() = Some((kind.to_string(), text.to_string()));
                }
            }
        }
        // Fin de compact signalée par le texte agent : détectée dès que
        // le buffer la contient — le flush peut ne jamais venir si c'est
        // le dernier message du compact. Le chunk entrant est testé à
        // part : accumulé sans séparateur, il peut fusionner un
        // mot-frontière («…done» + «compact…» → «donecompact») et
        // masquer le signal que le chunk seul portait.
        let hold_armed = kind == "agent" && self.compacting.lock().unwrap().is_some();
        let compact_done = hold_armed
            && (compact_done_text(text)
                || self
                    .cur_text
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(_, buf)| compact_done_text(buf)));
        // Refus métier de démarrage (« Cannot compact while the agent
        // is working. ») : l'agent « répond » le refus en texte, le RPC
        // rend Ok — sans ça la retenue resterait fantôme jusqu'au
        // timeout (#461). Soldée immédiatement, jamais de relance.
        let compact_reject = hold_armed
            && !compact_done
            && (compact_reject_text(text)
                || self
                    .cur_text
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(_, buf)| compact_reject_text(buf)));
        if compact_done {
            self.end_compact("signal agent", false);
        } else if compact_reject {
            self.end_compact("command rejected", true);
        }
    }

    fn flush_text(&self) {
        let taken = self.cur_text.lock().unwrap().take();
        if let Some((kind, buf)) = taken {
            if buf.is_empty() {
                return;
            }
            let hold_armed = kind == "agent" && self.compacting.lock().unwrap().is_some();
            let compact_done = hold_armed && compact_done_text(&buf);
            // Même refus de démarrage que push_chunk (#461) — le message
            // complet peut n'arriver qu'ici, flushé sans autre chunk.
            let compact_reject = hold_armed && !compact_done && compact_reject_text(&buf);
            // Anti-doublon : le même texte émis en pensée ET en message
            // (observé en live : pensée reprise intégrale du message qui
            // précède), ou répété dans le même rôle, ne se journalise
            // qu'une fois. Exception : le message identique à la pensée
            // qui précède reste journalisé — c'est le contenu canonique
            // (la pensée redondante est masquée côté client).
            if (kind == "agent" || kind == "thought")
                && self.is_text_dup(kind == "thought", &norm_collapse(&buf))
            {
                // Un message dédupliqué peut quand même porter le
                // signal de fin de compact — le traiter avant de sortir.
                if compact_done {
                    self.end_compact("signal agent", false);
                } else if compact_reject {
                    self.end_compact("command rejected", true);
                }
                return;
            }
            let ev_kind = match kind.as_str() {
                "thought" => EventKind::AgentThought { text: buf },
                "user" => EventKind::UserMessage {
                    text: buf,
                    steer: false,
                    origin: None,
                    spawn_prompt: false,
                },
                _ => EventKind::AgentText { text: buf },
            };
            match self.journal.append(ev_kind) {
                Ok(ev) => {
                    self.note_text_anchor(&ev.kind);
                    if Self::is_agent_output(&ev.kind) {
                        self.turn_outputs.fetch_add(1, Ordering::SeqCst);
                    }
                    // Replay « refill » : journalisé mais pas poussé
                    // live — le client le récupère via la queue
                    // rechargée au marqueur history_replayed (#300).
                    if !self.replay_journal_only() {
                        let _ = self.events_tx.send(ev);
                    }
                }
                Err(e) => error!("journal append failed: {e}"),
            }
            // L'agent annonce la fin de sa compaction par un message —
            // relâche les prompts retenus. Un refus de démarrage est
            // soldé pareil mais sans relance « continue your task »
            // (rien n'a été compacté, le tour n'a jamais été interrompu).
            if compact_done {
                self.end_compact("signal agent", false);
            } else if compact_reject {
                self.end_compact("command rejected", true);
            }
        }
    }

    /// Push sans journalisation — pour l'event terminal `session_deleted`
    /// (le dossier de la session va disparaître).
    pub fn emit_ephemeral(&self, kind: EventKind) {
        let ev = Event {
            seq: self.journal.last_seq() + 1,
            ts: proto::now_iso(),
            externalized: None,
            kind,
        };
        let _ = self.events_tx.send(ev);
    }

    /// Mutation d'état sous `meta` DÉJÀ verrouillé — retourne vrai
    /// si la transition a eu lieu. Extraite pour que les transitions
    /// gardées par le drapeau d'activité background
    /// (`settle_bg_end`, `note_agent_activity`) décident et mutent
    /// sous le même verrou : un `agent_activity` ne peut plus se
    /// glisser entre la lecture du drapeau et le changement d'état
    /// (review #652 r4). Les effets de bord (watchdog, meta
    /// persistée, événement) restent à la charge de l'appelant,
    /// hors verrou.
    fn set_state_locked(m: &mut SessionMeta, state: &str) -> bool {
        if m.state == state {
            return false;
        }
        m.state = state.into();
        // Âge d'état pour le client (« asleep depuis … », #383) —
        // persisté avec le reste du meta, survit au restart.
        m.state_since = Some(proto::now_unix());
        true
    }

    /// Effets de bord d'une transition d'état — à appeler hors du
    /// verrou `meta`, uniquement quand `set_state_locked` a muté.
    fn state_changed_fx(&self, state: &str) {
        // Transition = nouvel épisode watchdog : l'horloge repart
        // (un idle ancien ne doit pas faire tirer le premier tour)
        // et les flags log/nudge de l'épisode clos sont levés.
        self.watch_state_change();
        self.save_meta();
        self.emit(EventKind::StatusChanged {
            state: state.into(),
        });
    }

    fn set_state(&self, state: &str) {
        let changed = {
            let mut m = self.meta.lock().unwrap();
            Self::set_state_locked(&mut m, state)
        };
        if changed {
            self.state_changed_fx(state);
        }
    }

    /// Solde de fin d'épisode (prompt résolu, compact soldé, erreur
    /// levée) gardé par l'activité background (#585) — ATOMIQUE avec
    /// `note_agent_activity` : la lecture du drapeau et la mutation
    /// d'état se font sous le même verrou `meta`, donc un
    /// `agent_activity:true` ne peut plus passer entre le test du
    /// drapeau et la transition `idle` (review #652 r4).
    ///
    /// `if_bg` = état forcé quand le drapeau est posé (`Some`, ex.
    /// "working" pour les fins de compact/clear_error) ; `None` =
    /// ne rien changer (prompt_rpc : « working » est déjà l'état,
    /// le signal background le conserve).
    pub(super) fn settle_bg_end(&self, if_bg: Option<&str>) {
        let applied = {
            let mut m = self.meta.lock().unwrap();
            if self.agent_bg_active.load(Ordering::SeqCst) {
                match if_bg {
                    Some(s) => Self::set_state_locked(&mut m, s).then_some(s),
                    None => None,
                }
            } else {
                Self::set_state_locked(&mut m, "idle").then_some("idle")
            }
        };
        if let Some(s) = applied {
            self.state_changed_fx(s);
        }
    }

    // -------------------------------------------------------------------
    // Retenue d'erreur (tour session/prompt en échec)
    // -------------------------------------------------------------------

    /// Une retenue d'erreur est-elle active (livraison suspendue) ?
    pub fn error_held(&self) -> bool {
        self.error_hold.lock().unwrap().is_some()
    }

    /// Retire la retenue d'erreur (annule le timer de retry s'il y en a
    /// un). Retourne vrai si une retenue était active.
    pub(super) fn take_error_hold(&self) -> bool {
        let h = self.error_hold.lock().unwrap().take();
        if let Some(h) = &h {
            if let Some(t) = &h.timer {
                t.abort();
            }
        }
        h.is_some()
    }

    /// Pose la retenue d'erreur + état « error » + trace persistée —
    /// appelé par le drain après un tour en échec, juste avant de
    /// breaker en conservant `busy`. Reprise automatique : `rate_limit`
    /// (backoff borné, échéance provider quand annoncée) et `other`
    /// transitoire (TRANSIENT_MAX_RETRIES tentatives) — à l'échéance
    /// le hold tombe et le drain relance UN tour, qui ré-armera si
    /// l'échec persiste. model/auth/quota et `other` non transitoire :
    /// jamais de retry sans action explicite.
    pub(super) fn hold_error(&self, kind: &str, msg: &str) {
        // Un `quota` texte peut être reclassé `rate_limit` à
        // l'installation du hold : le snapshot limited a pu arriver
        // entre la classification du tour et ce point (course ACP —
        // notifications session/update et réponse prompt traitées en
        // parallèle). Sans réévaluation la session resterait « quota
        // épuisé » sans reprise alors que le resetsAt exact est connu.
        // Le prompt fautif conservé est re-enfilé pour que la reprise
        // programmée rejoue réellement un tour.
        let kind = if kind == "quota"
            && self
                .rate_limit_reset_at(prompt::unix_secs(std::time::SystemTime::now()))
                .is_some()
        {
            self.requeue_failed_prompt();
            "rate_limit"
        } else {
            kind
        };
        // Échéance annoncée par le provider : le `resetsAt` epoch de
        // l'instantané rate_limit (machine-exact, fenêtre 5 h/7 j)
        // prime sur le parsing du texte d'erreur (« resets 11:50am
        // (UTC) », « reset in 15 minutes »…). Le texte reste le repli
        // quand aucun event structuré n'est arrivé.
        let now = std::time::SystemTime::now();
        let now_unix = prompt::unix_secs(now);
        let announced = (kind == "rate_limit")
            .then(|| {
                self.rate_limit_reset_at(now_unix)
                    .or_else(|| prompt::parse_reset_at(msg, now).map(prompt::unix_secs))
            })
            .flatten();
        let prev = self.meta.lock().unwrap().last_error.clone();
        let prev_rl = prev.as_ref().filter(|le| le.kind == "rate_limit");
        let in_window = kind == "rate_limit"
            && prev_rl
                .and_then(|le| le.retry_at)
                .is_some_and(|t| t > now_unix);
        let count = if in_window {
            prev_rl.map(|le| le.count).unwrap_or(1)
        } else {
            // Série `other` : seules les erreurs transitoires (dont le
            // hold portait un retry_at) alimentent le budget borné —
            // un « other » permanent ne doit ni le consommer ni le
            // voir remis à zéro par une panne transitoire isolée.
            let same_series = match (&prev, kind) {
                (Some(le), "other") => le.kind == "other" && le.retry_at.is_some(),
                (Some(le), k) => le.kind == k,
                _ => false,
            };
            match &prev {
                Some(le) if same_series => le.count + 1,
                _ => 1,
            }
        };
        // `other` transitoire (provider/transport sans diagnostic —
        // « ended its turn without output », coupure…) : même mécanique
        // de reprise que rate_limit (timer + retry_at + drain) mais
        // bornée à TRANSIENT_MAX_RETRIES — au-delà la retenue devient
        // définitive. Le prompt fautif est re-enfilé pour que la
        // reprise rejoue réellement un tour (comme la conversion
        // quota → rate_limit ci-dessus).
        let transient_retry = kind == "other"
            && prompt::transient_failure(msg)
            && count <= prompt::TRANSIENT_MAX_RETRIES;
        if transient_retry {
            self.requeue_failed_prompt();
        }
        // Échéance : annonce fraîche > fenêtre précédente (recalage sur
        // le reset connu, pas de double) > backoff exponentiel.
        let fresh = announced;
        let reused = if fresh.is_none() && in_window {
            prev_rl.and_then(|le| le.retry_at)
        } else {
            None
        };
        let (delay, retry_at) = if let Some(t) = fresh.or(reused) {
            let jittered = fresh
                .map(|_| prompt::reset_jitter(msg, count) as i64)
                .unwrap_or(0);
            let target = t + jittered;
            // Annonce fraîche : borne [60 s, horizon structuré] (le
            // parse texte a déjà rejeté l'absurde à 24 h, le resetsAt
            // structuré est borné à ~7 j — fenêtre de quota
            // quotidienne/hebdomadaire : ne PAS réessayer avant le
            // reset annoncé, même lointain). Fenêtre reprise :
            // échéance déjà calibrée, on ne fait que ne pas la
            // dépasser.
            let d = if fresh.is_some() {
                (target - now_unix).clamp(60, prompt::RESET_STRUCTURED_MAX_AHEAD + 300)
            } else {
                (target - now_unix).max(0)
            };
            (std::time::Duration::from_secs(d as u64), Some(now_unix + d))
        } else {
            // Pas d'échéance annoncée : backoff exponentiel — long
            // (plafond 8 h) pour une fenêtre de quota à horizon
            // long (modèle gratuit / limite de plan) sans reset
            // lisible, standard (1 h) pour le throttle passager.
            let d = if kind == "rate_limit" && prompt::quota_window(msg) {
                prompt::backoff_for_capped(count, prompt::QUOTA_WINDOW_BACKOFF_CAP)
            } else {
                prompt::backoff_for(count)
            };
            // `other` transitoire : jitter déterministe (5-15 s) pour
            // désynchroniser les sessions qui butent toutes sur la
            // même panne provider passagère.
            let d = if transient_retry {
                d + std::time::Duration::from_secs(prompt::reset_jitter(msg, count))
            } else {
                d
            };
            (d, Some(now_unix + d.as_secs() as i64))
        };
        // retry_at n'a de sens que pour les kinds à reprise automatique
        // (rate_limit, other transitoire borné) — les autres n'en ont
        // jamais.
        let retry_at = (kind == "rate_limit" || transient_retry)
            .then_some(retry_at)
            .flatten();
        self.set_last_error(kind, msg, count, retry_at);
        let mut h = self.error_hold.lock().unwrap();
        if let Some(old) = h.take() {
            if let Some(t) = &old.timer {
                t.abort();
            }
        }
        let timer = (kind == "rate_limit" || transient_retry).then(|| {
            let me = self.me.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                if let Some(s) = me.upgrade() {
                    // Échéance du backoff : le hold tombe, le drain
                    // retente la file (un seul retry — un nouvel échec
                    // ré-armera avec le backoff suivant).
                    s.take_error_hold();
                    s.spawn_drain();
                }
            })
        });
        *h = Some(ErrorHold { timer });
        drop(h);
        // « dead » déjà posé entre le check du drain et ici → reculer :
        // « error » écraserait l'état terminal. La fenêtre résiduelle
        // (exit entre ce check et set_state) est couverte par le
        // take_error_hold d'on_agent_exit.
        if self.meta_snapshot().state == "dead" {
            self.take_error_hold();
            return;
        }
        self.set_state("error");
        let (code, text) = if transient_retry {
            (
                "err_transient",
                format!(
                    "session in error: transient failure — auto retry \
                     {count}/{max} scheduled ({msg})",
                    max = prompt::TRANSIENT_MAX_RETRIES,
                ),
            )
        } else {
            match kind {
                "rate_limit" => (
                    "err_rate_limit",
                    format!("session in error: rate limit — auto retry scheduled ({msg})"),
                ),
                "quota" => (
                    "err_quota",
                    format!(
                        "session in error: quota exhausted — no auto retry \
                         (plan/profile change or forced send to unblock) ({msg})"
                    ),
                ),
                _ => (
                    "err_other",
                    format!(
                        "session in error: {kind} — no auto retry (forced send, set_model or resume to unblock) ({msg})"
                    ),
                ),
            }
        };
        // `retry_at` est exposé au client : la pastille live reflète la
        // méta (kind=other + retry programmé = « wait », pas « error »)
        // sans attendre le prochain session_info. count/max ne sont
        // pertinents que pour la reprise transitoire bornée.
        let params = if transient_retry {
            serde_json::json!({
                "kind": kind, "msg": msg, "count": count,
                "max": prompt::TRANSIENT_MAX_RETRIES, "retry_at": retry_at,
            })
        } else {
            serde_json::json!({ "kind": kind, "msg": msg, "retry_at": retry_at })
        };
        self.emit(EventKind::sys(code, params, text));
    }

    /// Enregistre l'échec dans meta.last_error — `count` et `retry_at`
    /// sont calculés par l'appelant (hold_error gère la fenêtre
    /// annoncée : un échec in-window ne doit pas incrémenter).
    /// `at` = horodatage du PREMIER échec de la série : conservé tant
    /// que le kind ne change pas (comme `count`), sinon l'âge « en
    /// erreur depuis … » du client repartirait à zéro à chaque retry
    /// automatique rate_limit qui repasse par working→error (#500).
    pub(super) fn set_last_error(&self, kind: &str, msg: &str, count: u32, retry_at: Option<i64>) {
        let mut m = self.meta.lock().unwrap();
        let mut message = msg.to_string();
        if message.chars().count() > 300 {
            message = message.chars().take(300).collect();
        }
        let at = match &m.last_error {
            Some(prev) if prev.kind == kind => prev.at.clone(),
            _ => proto::now_iso(),
        };
        m.last_error = Some(proto::LastError {
            message,
            kind: kind.to_string(),
            at,
            count,
            retry_at,
        });
        drop(m);
        self.save_meta();
    }

    /// Efface la trace d'erreur persistée (succès de tour, reset de
    /// cycle) — n'a pas d'effet sans last_error posé.
    pub(super) fn clear_last_error(&self) {
        {
            let mut m = self.meta.lock().unwrap();
            if m.last_error.is_none() {
                return;
            }
            m.last_error = None;
        }
        // Succès/clear explicite : la livraison fautive conservée pour
        // une conversion rate_limit n'a plus lieu d'être — la garder
        // re-enfilerait un prompt que l'utilisateur a déjà dépassé.
        *self.last_failed_prompt.lock().unwrap() = None;
        self.save_meta();
    }

    /// Sortie complète de l'état d'erreur (action explicite : force,
    /// set_model, respawn, /clear) — lève la retenue, efface la trace
    /// et repasse « idle » si l'état était « error » et l'agent vivant.
    /// Retourne vrai si une retenue a été levée — l'appelant peut alors
    /// relancer le drain (busy conservé vrai sans runner coincerait la
    /// file, désormais toujours garnie du prompt fautif re-enfilé).
    pub(super) fn clear_error(&self) -> bool {
        let held = self.take_error_hold();
        self.clear_last_error();
        if self.meta_snapshot().state == "error" && self.is_alive() {
            // Activité background signalée (#585) : l'agent produit
            // encore hors prompt — « working » ; sinon « idle »
            // gardé par le drapeau, atomique sous meta (review #652).
            self.settle_bg_end(Some("working"));
        }
        held
    }
}

#[cfg(test)]
mod tests;
