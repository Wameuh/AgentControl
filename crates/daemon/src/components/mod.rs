//! Composants managés : programmes satellites supervisés par le démon
//! (spec : docs/components-integration.md §2.1-2.3).
//!
//! `Components` = registre des specs (components.toml) + déclarations
//! `internal` codées + état runtime des `process` (module `proc`) et des
//! sondés (`external`/`tool`). Les handlers RPC vivent dans
//! `server/components.rs` — ce module ne connaît que le modèle
//! `proto::Component*` et la mécanique de supervision.

pub(crate) mod catalog;
mod proc;
mod render;
pub(crate) mod version;

use crate::server::{orch, rq, OrchProbe, RqProbe};
use anyhow::{Context, Result};
use proto::{
    ComponentKind, ComponentSpec, ComponentState, ComponentStatus, ComponentsFile, Healthcheck,
    RestartPolicy,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Taille max d'un fichier de log composant avant rotation
/// (`<name>.log` → `<name>.log.1`, l'ancien écrasé — 1 Mio ×2 borné).
pub(crate) const LOG_MAX: u64 = 1024 * 1024;

/// Période des sondes de santé (process + external + tool).
const HEALTH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Plafond du backoff de respawn (restart_sec de base, ×2 par échec) —
/// la même borne que proc.rs applique aux délais effectifs.
const BACKOFF_CAP_SECS: u64 = 60;

/// Grâce de démarrage : un `process` dont la sonde échoue reste
/// `starting` pendant cette fenêtre avant de passer `degraded`.
const START_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// `ComponentQuery` : timeout d'une requête déclarée et plafonds de
/// sortie (stdout tronqué, stderr en queue).
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Plafond de stdout récupérable — au-delà, `truncated: true`.
const QUERY_MAX: usize = 512 * 1024;
/// Tranche stdout par réponse (~40 Kio brut → ~55 Kio de base64) :
/// sous `proto::MAX_FRAME_BYTES` avec l'enveloppe et le stderr du
/// premier chunk (#415). Le client pagine via `offset`/`next_offset`.
const QUERY_CHUNK: u64 = 40 * 1024;
const QUERY_ERR_MAX: usize = 4 * 1024;

/// Token de vue plugin (route `/plugin/<name>/` + bootstrap du bridge
/// postMessage) : TTL court, scopé au composant — éphémère par
/// construction, jamais persisté ni le `web.token` global.
pub(crate) const VIEW_TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Une feature interne exposée comme composant : état déduit de la
/// config/runtime du démon, jamais de cycle de vie.
struct Internal {
    name: &'static str,
    description: &'static str,
}

const INTERNALS: &[Internal] = &[
    Internal {
        name: "mcp-serve",
        description: "Agent↔agent MCP server injected into sessions (a2a)",
    },
    Internal {
        name: "prs-registry",
        description: "PR ↔ session registry (prs.json, tool-output watchers, \
                      [[forges]] editable hot — GitLab/Gerrit hosts)",
    },
    Internal {
        name: "web-ui",
        description: "Web UI served by the daemon (bind_http)",
    },
    Internal {
        name: "janitor",
        description: "Periodic maintenance (journal compaction, blob/session purge)",
    },
    Internal {
        name: "backlog-orchestrator",
        description: "AgentBacklog backlog orchestrator — opt-in internal \
                      loop (workers, nudges, orphan release, release-PR \
                      guard; ex-Python script)",
    },
    Internal {
        name: "agents",
        description: "ACP agent profiles — per-profile [agents.*] command \
                      editable (persisted in config.toml, hot-reload)",
    },
    Internal {
        name: "review-queue",
        description: "Generic local review queue — reviewer sessions \
                      reused per [repo,branch] thread, steer results \
                      back to the requester, forge-configurable reaper \
                      (opt-in, [review_queue] section)",
    },
];

pub struct Components {
    /// `<root>` du démon (cwd par défaut + AGENTCONTROL_HOME injecté,
    /// et emplacement de `components.toml`).
    root: PathBuf,
    /// `<root>/components` — pidfiles et logs des `process`.
    dir: PathBuf,
    /// Adresse TCP du démon (AGENTCONTROL_TCP injecté).
    bind_tcp: String,
    /// Specs chargées de components.toml (process/external/tool).
    specs: RwLock<BTreeMap<String, ComponentSpec>>,
    /// Runtime des `process` managés (voir proc.rs).
    procs: RwLock<HashMap<String, proc::Proc>>,
    /// Dernier verdict de sonde pour external/tool (kind sans cycle de
    /// vie : leur « état » n'est qu'une observation périodique — pour
    /// un `tool` absent il n'y a rien à retenir, l'entrée est effacée).
    observed: RwLock<HashMap<String, bool>>,
    /// Dernière version sondée de l'outil managé par composant
    /// (`version_argv` pour process/external, `command` pour tool —
    /// absente de la map tant que la sonde n'a rien rapporté).
    versions: RwLock<HashMap<String, String>>,
    /// Section `[a2a]` vivante (partagée avec `Daemon.a2a`) — l'état
    /// du composant interne `mcp-serve` suit `enabled` à chaud (#536).
    a2a: Arc<std::sync::RwLock<crate::server::A2aCfg>>,
    /// Surface web du démon (partagé avec `Daemon.web`) — l'état du
    /// composant interne `web-ui` suit la présence du listener.
    web: Arc<RwLock<Option<Value>>>,
    /// Posé au shutdown du démon : watchers et sondes s'arrêtent —
    /// aucun respawn pendant l'arrêt.
    down: Arc<AtomicBool>,
    /// Orchestrateur backlog natif — l'état du composant interne
    /// `backlog-orchestrator` suit sa phase (server/orch.rs).
    orch: Arc<OrchProbe>,
    /// File de revue locale — l'état du composant interne
    /// `review-queue` suit son activation (server/rq.rs).
    rq: Arc<RqProbe>,
    /// Profils agents vivants (partagé avec `Daemon.agents`) — alimente
    /// le schéma/valeurs du composant interne `agents` ET les dropdowns
    /// `*_agent` du schéma orchestrateur (lus à live : un profil
    /// `[agents.*]` ajouté à chaud y apparaît sans restart).
    agents: Arc<RwLock<HashMap<String, crate::server::AgentProfile>>>,
    /// Forges de review vivantes (partagé avec `Daemon.forges`) —
    /// schéma/valeurs du composant interne `prs-registry` (un `[[forges]]`
    /// édité à chaud y apparaît sans restart). std::sync::RwLock : les
    /// lectures sont brefs et la vérif forge (closure sync du
    /// PrVerifier) a besoin du même verrou.
    forges: Arc<std::sync::RwLock<crate::forges::ForgeLive>>,
    /// Caps moissonnées des profils (partagé avec `Daemon.caps`) —
    /// modèles/modes/config_options annoncés, unis aux listes
    /// dynamiques des dropdowns orchestrateur.
    caps: Arc<crate::caps::CapsRegistry>,
    /// Catalogues modèles sondés `catalogue_cmd` (partagé avec
    /// `Daemon.catalogues`) — variantes hors annonce ACP dans les
    /// listes dynamiques orchestrateur.
    catalogues: Arc<crate::catalogue::CatalogueCache>,
    /// Cache des sondes upstream du catalogue (tag+notes par repo,
    /// TTL ~5 min) — voir catalog.rs. Mutex std : sections courtes
    /// (get/insert), jamais tenue pendant un await.
    upstream: Mutex<HashMap<String, catalog::Upstream>>,
    /// Tokens de vue plugin émis (route `/plugin/<name>/`) :
    /// token → (composant, expiration). Mutex std : sections courtes
    /// (insert/get/retain), jamais tenue pendant un await.
    view_tokens: Mutex<HashMap<String, (String, std::time::Instant)>>,
    /// Overrides `[catalog.<name>]` de config.toml — appliqués aux
    /// entrées du catalogue dans `catalog()` et `install()`
    /// (catalog.rs : repo/homepage + défauts de params).
    catalog_patches: HashMap<String, crate::server::CatalogPatch>,
}

impl Components {
    /// Charge components.toml (absent = liste vide), prépare les specs
    /// et le runtime. Ne lance rien — `boot()` traite les orphelins,
    /// démarre les autostarts et la boucle de sondes.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        root: &Path,
        bind_tcp: String,
        a2a: Arc<std::sync::RwLock<crate::server::A2aCfg>>,
        web: Arc<RwLock<Option<Value>>>,
        orch: Arc<OrchProbe>,
        rq: Arc<RqProbe>,
        agents: Arc<RwLock<HashMap<String, crate::server::AgentProfile>>>,
        forges: Arc<std::sync::RwLock<crate::forges::ForgeLive>>,
        caps: Arc<crate::caps::CapsRegistry>,
        catalogues: Arc<crate::catalogue::CatalogueCache>,
        catalog_patches: HashMap<String, crate::server::CatalogPatch>,
    ) -> Arc<Self> {
        let dir = root.join("components");
        let specs = match read_specs(&root.join("components.toml")) {
            Ok(s) => s,
            Err(e) => {
                warn!("unreadable components.toml ({e:#}) — no spec loaded");
                Vec::new()
            }
        };
        let mut map = BTreeMap::new();
        for mut spec in specs {
            // Spec adossée au catalogue : la spec persistée est un
            // snapshot de l'entrée à l'install — les champs catalogue-
            // owned sont rafraîchis depuis l'entrée courante (le
            // catalogue évolue avec le binaire), les choix utilisateur
            // (params/autostart/description) préservés (catalog.rs).
            // Seules les specs MARQUÉES (`catalog` = nom de l'entrée
            // d'origine, posé par materialize_spec à l'install) sont
            // resynchronisées : une spec homonyme déclarée à la main
            // (command/env/cwd choisis — ex. « run in place » du README
            // autopilot) n'est jamais écrasée par l'entrée (#544).
            if let Some(entry) = spec.catalog.as_deref().and_then(catalog::entry_named) {
                catalog::resync(&mut spec, entry);
            } else if spec
                .catalog
                .as_deref()
                .is_some_and(|c| catalog::entry_named(c).is_none())
            {
                // Entrée catalogue disparue du binaire (composant
                // retiré) : la spec reste un composant ordinaire —
                // aucun resync, aucun crash — mais l'origine catalogue
                // est purgée (prochain save() l'efface du toml) et le
                // warn garde la trace.
                let cat = spec.catalog.take().unwrap_or_default();
                warn!(
                    "component « {} »: catalog entry « {cat} » no longer \
                     exists — kept as a regular component",
                    spec.name
                );
            }
            expand_home_fields(&mut spec);
            if let Err(e) = check_usable(&spec) {
                warn!("component « {} » skipped: {e}", spec.name);
                continue;
            }
            // Le backoff plafonne à 60 s — un restart_sec au-delà est
            // ramené à la borne plutôt que silencieusement ignoré.
            if spec.restart_sec > BACKOFF_CAP_SECS {
                warn!(
                    "component « {} »: restart_sec {} > {BACKOFF_CAP_SECS} — clamped to {BACKOFF_CAP_SECS}",
                    spec.name, spec.restart_sec
                );
                spec.restart_sec = BACKOFF_CAP_SECS;
            }
            map.insert(spec.name.clone(), spec);
        }
        for (name, patch) in &catalog_patches {
            let Some(entry) = catalog::entry_named(name) else {
                warn!("[catalog.{name}] ignored — no such catalog entry");
                continue;
            };
            for key in patch.params.keys() {
                if !entry.params.iter().any(|p| &p.key == key) {
                    warn!(
                        "[catalog.{name}] param « {key} » ignored — not \
                         declared by the catalog entry"
                    );
                }
            }
        }
        Arc::new(Self {
            root: root.to_path_buf(),
            dir,
            bind_tcp,
            specs: RwLock::new(map),
            procs: RwLock::new(HashMap::new()),
            observed: RwLock::new(HashMap::new()),
            versions: RwLock::new(HashMap::new()),
            a2a,
            web,
            down: Arc::new(AtomicBool::new(false)),
            orch,
            rq,
            agents,
            forges,
            caps,
            catalogues,
            upstream: Mutex::new(HashMap::new()),
            view_tokens: Mutex::new(HashMap::new()),
            catalog_patches,
        })
    }

    /// Réécrit `components.toml` depuis les specs courantes — atomique
    /// `.part` + rename (même pattern que `write_file`), utilisée par
    /// les RPC d'édition (upsert/remove/install).
    pub async fn save(&self) -> Result<()> {
        let specs: Vec<ComponentSpec> = self.specs.read().await.values().cloned().collect();
        let txt = toml::to_string_pretty(&ComponentsFile { components: specs })
            .context("serializing specs")?;
        let tmp = self.root.join("components.toml.part");
        let dst = self.root.join("components.toml");
        tokio::fs::write(&tmp, txt).await.context("writing .part")?;
        tokio::fs::rename(&tmp, &dst)
            .await
            .context("atomic rename")?;
        Ok(())
    }

    /// Démarrage : orphelins d'un crash éventuel, autostarts, puis la
    /// boucle de sondes périodiques.
    pub async fn boot(self: &Arc<Self>) {
        let specs: Vec<ComponentSpec> = self.specs.read().await.values().cloned().collect();
        for spec in &specs {
            if spec.kind != ComponentKind::Process {
                continue;
            }
            self.reap_orphan(spec).await;
            if spec.autostart {
                if let Err(e) = self.autostart(spec).await {
                    warn!("component « {} »: autostart failed: {e:#}", spec.name);
                }
            }
        }
        let c = Arc::clone(self);
        tokio::spawn(async move { c.health_loop().await });
    }

    /// pidfile d'un crash précédent : pid vivant = orphelin → SIGTERM +
    /// respawn déterministe (V1 — évite un process sauvage qui garde
    /// des fd/état), pid mort → le marqueur est juste nettoyé.
    async fn reap_orphan(&self, spec: &ComponentSpec) {
        let pidfile = self.dir.join(format!("{}.pid", spec.name));
        let txt = match std::fs::read_to_string(&pidfile) {
            Ok(t) => t,
            Err(_) => return,
        };
        let Ok(pid) = txt.trim().parse::<u32>() else {
            let _ = std::fs::remove_file(&pidfile);
            return;
        };
        if proc::is_our_orphan(pid, spec) {
            info!(
                "component « {} »: orphan pid {pid} — stopping before respawn",
                spec.name
            );
            proc::terminate_pid(pid).await;
        }
        let _ = std::fs::remove_file(&pidfile);
    }

    /// « Le feature interne tourne-t-il ? » — déduit de la cfg/runtime.
    /// `backlog-orchestrator` n'est pas appelé ici : `item_of` déduit son
    /// état de la phase de l'orchestrateur (running/degraded/stopped).
    async fn internal_active(&self, name: &str) -> bool {
        match name {
            "mcp-serve" => self.a2a.read().map(|c| c.enabled).unwrap_or(false),
            "web-ui" => self.web.read().await.is_some(),
            _ => true,
        }
    }

    // -------------------------------------------------------------------
    // Vue lecture (utilisée par les handlers RPC)
    // -------------------------------------------------------------------

    /// Item `ListComponents` pour une spec (toml) ou un internal.
    /// `shared` = proto ≥ CLIENT_PROTO_COMPONENTS : factorisation des
    /// enums dupliqués en `choice_sets` (voir `item_json_opt`).
    async fn item_of(&self, name: &str, shared: bool, lite: bool) -> Option<Value> {
        if let Some(spec) = self.specs.read().await.get(name).cloned() {
            let st = self.status_of(&spec).await;
            let mut item = item_json_opt(
                &render::masked_spec(&spec),
                &st,
                "components.toml",
                shared,
                lite,
            );
            // Vue plugin effective (spec.view_dir ou convention
            // components/<name>/web/) — le client n'affiche le bouton
            // « ouvrir la vue » que si ce flag est vrai.
            item["view"] = json!(self.plugin_view_dir(&spec).await.is_some());
            return Some(item);
        }
        if name == orch::COMPONENT_NAME {
            // État déduit de la phase de l'orchestrateur natif + son
            // instantané (ledger workers, gardes) dans `orchestrator`.
            // params_schema + params : la config éditable à chaud — le
            // client en tire son formulaire « Configurer » générique et
            // envoie `component_set_params` (intercepté → orch).
            let i = INTERNALS.iter().find(|i| i.name == name)?;
            let cfg = self.orch.cfg.read().unwrap().clone();
            // Listes modèles/modes/thought_level annoncées par les
            // profils configurés — union sur tous les `*_agent`
            // effectifs (meta.json des sessions) → les dropdowns
            // couvrent chaque profil routé par rôle. `agent` vide est
            // résolu pour les listes (premier profil disponible, même
            // règle qu'au dispatch) — les *valeurs* affichées restent
            // la config brute (« » = auto, jamais figé).
            let role_agents: Vec<String> = {
                let mut eff = cfg.clone();
                if eff.agent.is_empty() {
                    let agents = self.agents.read().await;
                    let mut ids: Vec<&str> = agents.keys().map(String::as_str).collect();
                    ids.sort_unstable();
                    eff.agent = ids
                        .into_iter()
                        .find(|id| crate::server::misc::profile_available(&agents[*id]))
                        .unwrap_or("")
                        .to_string();
                }
                eff.role_agents().into_iter().map(str::to_string).collect()
            };
            let role_refs: Vec<&str> = role_agents.iter().map(String::as_str).collect();
            // Sources par profil (caps + extras + catalogue) — les
            // dropdowns couvrent les modèles annoncés ACP, les
            // config_options (codex…), les extras statiques du profil
            // et le catalogue CLI sondé (devin models list), pas
            // seulement les meta.json des sessions passées.
            let mut srcs: HashMap<String, crate::server::orch_cfg::DynSrc> = HashMap::new();
            for a in &role_refs {
                srcs.insert(
                    (*a).to_string(),
                    crate::server::orch_cfg::dyn_src(&self.agents, &self.caps, &self.catalogues, a)
                        .await,
                );
            }
            let dyn_ = crate::server::orch_cfg::dyn_choices_multi(&self.root, &role_refs, &srcs);
            // Ids des profils vivants, triés — lus dans la map partagée
            // (hot-reload des `[agents.*]` inclus) : un profil déclaré
            // à chaud est proposable dans les dropdowns `*_agent`.
            let agent_ids = {
                let agents = self.agents.read().await;
                let mut v: Vec<String> = agents.keys().cloned().collect();
                v.sort();
                v
            };
            let spec = ComponentSpec {
                name: name.to_string(),
                kind: ComponentKind::Internal,
                command: Vec::new(),
                version_argv: None,
                min_version: None,
                env: HashMap::new(),
                cwd: None,
                autostart: cfg.enabled,
                restart: RestartPolicy::Never,
                restart_sec: 0,
                healthcheck: Healthcheck::None,
                description: Some(i.description.to_string()),
                queries: HashMap::new(),
                catalog: None,
                params_schema: crate::server::orch_cfg::params_schema(&dyn_, &agent_ids),
                params: crate::server::orch_cfg::params_values(&cfg),
                render: None,
                view_dir: None,
            };
            let st = ComponentStatus {
                state: self.orch.component_state(),
                ..Default::default()
            };
            let mut item = item_json_opt(&spec, &st, "internal", shared, lite);
            item["orchestrator"] = self.orch.status_json();
            // L'instantané orch (assignments, stalled_plans…) est
            // variable et non borné — re-borne l'item FINAL (#465
            // revue : il échappait à item_json_opt).
            if lite {
                bound_item_final(&mut item);
            }
            return Some(item);
        }
        if name == crate::server::agents_cfg::COMPONENT_NAME {
            // Profils agents ACP : un param `list` par profil (argv de
            // la commande) — le formulaire « Configurer » envoie
            // `component_set_params` (intercepté → agents_cfg, persiste
            // `[agents.*]` de config.toml + hot-reload des profils).
            let i = INTERNALS.iter().find(|i| i.name == name)?;
            let agents = self.agents.read().await;
            let spec = ComponentSpec {
                name: name.to_string(),
                kind: ComponentKind::Internal,
                command: Vec::new(),
                version_argv: None,
                min_version: None,
                env: HashMap::new(),
                cwd: None,
                autostart: true,
                restart: RestartPolicy::Never,
                restart_sec: 0,
                healthcheck: Healthcheck::None,
                description: Some(i.description.to_string()),
                queries: HashMap::new(),
                catalog: None,
                params_schema: crate::server::agents_cfg::params_schema(&agents),
                params: crate::server::agents_cfg::params_values(&agents),
                render: None,
                view_dir: None,
            };
            drop(agents);
            let st = ComponentStatus {
                state: ComponentState::Running,
                ..Default::default()
            };
            return Some(item_json_opt(&spec, &st, "internal", shared, lite));
        }
        if name == rq::COMPONENT_NAME {
            // File de revue locale : params_schema/params de la
            // section `[review_queue]` — le formulaire « Configurer »
            // envoie `component_set_params` (intercepté → rq_patch,
            // persiste config.toml + hot-reload). État déduit de
            // l'activation runtime ; file/threads dans `review_queue`.
            let i = INTERNALS.iter().find(|i| i.name == name)?;
            let agent_ids = {
                let agents = self.agents.read().await;
                let mut v: Vec<String> = agents.keys().cloned().collect();
                v.sort();
                v
            };
            let spec = ComponentSpec {
                name: name.to_string(),
                kind: ComponentKind::Internal,
                command: Vec::new(),
                version_argv: None,
                min_version: None,
                env: HashMap::new(),
                cwd: None,
                autostart: self.rq.is_enabled(),
                restart: RestartPolicy::Never,
                restart_sec: 0,
                healthcheck: Healthcheck::None,
                description: Some(i.description.to_string()),
                queries: HashMap::new(),
                catalog: None,
                params_schema: crate::server::rq_cfg::params_schema(&agent_ids),
                params: crate::server::rq_cfg::params_values(&self.rq.cfg.read().unwrap()),
                render: None,
                view_dir: None,
            };
            let st = ComponentStatus {
                state: self.rq.component_state(),
                ..Default::default()
            };
            let mut item = item_json_opt(&spec, &st, "internal", shared, lite);
            item["review_queue"] = self.rq.status_json();
            // Même borne finale que `orchestrator` (#465 revue).
            if lite {
                bound_item_final(&mut item);
            }
            return Some(item);
        }
        if name == crate::server::forges_cfg::COMPONENT_NAME {
            // Forges `[[forges]]` : un param `json` `forges` (tableau
            // des entrées déclarées) — le formulaire « Configurer »
            // envoie `component_set_params` (intercepté → forges_cfg,
            // persiste `[[forges]]` de config.toml + hot-reload du set
            // — watchers PR, forge_list et pr_sync voient le nouveau
            // set sans restart).
            let i = INTERNALS.iter().find(|i| i.name == name)?;
            let (schema, values) = {
                let live = self.forges.read().unwrap();
                (
                    crate::server::forges_cfg::params_schema(&live),
                    crate::server::forges_cfg::params_values(&live),
                )
            };
            let spec = ComponentSpec {
                name: name.to_string(),
                kind: ComponentKind::Internal,
                command: Vec::new(),
                version_argv: None,
                min_version: None,
                env: HashMap::new(),
                cwd: None,
                autostart: true,
                restart: RestartPolicy::Never,
                restart_sec: 0,
                healthcheck: Healthcheck::None,
                description: Some(i.description.to_string()),
                queries: HashMap::new(),
                catalog: None,
                params_schema: schema,
                params: values,
                render: None,
                view_dir: None,
            };
            let st = ComponentStatus {
                state: ComponentState::Running,
                ..Default::default()
            };
            return Some(item_json_opt(&spec, &st, "internal", shared, lite));
        }
        if let Some(i) = INTERNALS.iter().find(|i| i.name == name) {
            let running = self.internal_active(name).await;
            let spec = ComponentSpec {
                name: name.to_string(),
                kind: ComponentKind::Internal,
                command: Vec::new(),
                version_argv: None,
                min_version: None,
                env: HashMap::new(),
                cwd: None,
                autostart: true,
                restart: RestartPolicy::Never,
                restart_sec: 0,
                healthcheck: Healthcheck::None,
                description: Some(i.description.to_string()),
                queries: HashMap::new(),
                catalog: None,
                params_schema: Vec::new(),
                params: HashMap::new(),
                render: None,
                view_dir: None,
            };
            let st = ComponentStatus {
                state: if running {
                    ComponentState::Running
                } else {
                    ComponentState::Stopped
                },
                ..Default::default()
            };
            return Some(item_json_opt(&spec, &st, "internal", shared, lite));
        }
        None
    }

    /// Item allégé pour `ListComponents` (proto ≥ COMPONENTS) :
    /// nom/état/métadonnées seulement — `spec` (command, env, params,
    /// schémas) et les instantanés détaillés passent par
    /// `ComponentInfo`. `has_params` remplace la détection
    /// `spec.params_schema` côté client ; `queries` = noms des requêtes
    /// déclarées (découverte de la file backlog) ; les instantanés
    /// internes légers (`orchestrator`, `review_queue`) sont conservés.
    /// Ne construit JAMAIS params_schema : les enums dynamiques
    /// (modèles/modes annoncés) sont le poste le plus cher — l'item
    /// orch à lui seul pesait ~70 Ko (#429).
    async fn summary_of(&self, name: &str) -> Option<Value> {
        if let Some(spec) = self.specs.read().await.get(name).cloned() {
            let st = self.status_of(&spec).await;
            let mut queries: Vec<&str> = spec.queries.keys().map(String::as_str).collect();
            queries.sort_unstable();
            let mut item = json!({
                "name": spec.name,
                "kind": kind_name(spec.kind),
                "autostart": spec.autostart,
                "description": spec.description,
                "source": "components.toml",
                "catalog": catalog::entry_named(&spec.name).is_some(),
                "status": st,
                "has_params": !spec.params_schema.is_empty(),
                "queries": queries,
            });
            item["view"] = json!(self.plugin_view_dir(&spec).await.is_some());
            return Some(item);
        }
        let i = INTERNALS.iter().find(|i| i.name == name)?;
        // (state, autostart, has_params, extras) par branche — mêmes
        // règles qu'item_of, sans instancier de spec.
        let (state, autostart, has_params, extras) = if name == orch::COMPONENT_NAME {
            (
                self.orch.component_state(),
                self.orch.cfg.read().unwrap().enabled,
                true,
                vec![("orchestrator", self.orch.status_json())],
            )
        } else if name == crate::server::agents_cfg::COMPONENT_NAME {
            let agents = self.agents.read().await;
            (
                ComponentState::Running,
                true,
                !agents.is_empty(),
                Vec::new(),
            )
        } else if name == rq::COMPONENT_NAME {
            (
                self.rq.component_state(),
                self.rq.is_enabled(),
                true,
                vec![("review_queue", self.rq.status_json())],
            )
        } else if name == crate::server::forges_cfg::COMPONENT_NAME {
            (ComponentState::Running, true, true, Vec::new())
        } else {
            let running = self.internal_active(name).await;
            (
                if running {
                    ComponentState::Running
                } else {
                    ComponentState::Stopped
                },
                true,
                false,
                Vec::new(),
            )
        };
        let st = ComponentStatus {
            state,
            ..Default::default()
        };
        let mut item = json!({
            "name": name,
            "kind": "internal",
            "autostart": autostart,
            "description": i.description,
            "source": "internal",
            "catalog": false,
            "status": st,
            "has_params": has_params,
            "queries": Vec::<String>::new(),
        });
        for (k, v) in extras {
            item[k] = bound_list_extra(v);
        }
        Some(item)
    }

    /// Tous les composants (specs toml + internal), triés par nom.
    /// `lean` = proto ≥ CLIENT_PROTO_COMPONENTS : items sans `spec`
    /// (nom/état/métadonnées seulement — le détail passe par
    /// `ComponentInfo`) ; la liste ne peut plus dépasser le cap de
    /// frame quel que soit le nombre de composants (#429).
    pub async fn list(&self, lean: bool) -> Vec<Value> {
        let mut names: Vec<String> = self.specs.read().await.keys().cloned().collect();
        names.extend(INTERNALS.iter().map(|i| i.name.to_string()));
        names.sort();
        names.dedup();
        let mut out = Vec::with_capacity(names.len());
        for n in names {
            let v = if lean {
                self.summary_of(&n).await
            } else {
                self.item_of(&n, false, false).await
            };
            if let Some(v) = v {
                out.push(v);
            }
        }
        out
    }

    /// Spec + état détaillé (`ComponentInfo`). `shared` : factorisation
    /// `choice_sets` des enums dupliqués (proto ≥ COMPONENTS).
    /// `lite` = proto ≥ CLIENT_PROTO_COMPONENTS_LITE : item borné sous
    /// le cap de frame — les `choice_sets` volumineuses sont
    /// externalisées (`external`/`key`/`total`, servies par
    /// `component_choices`) et les longues chaînes tronquées (#465).
    pub async fn info(&self, name: &str, shared: bool, lite: bool) -> Result<Value> {
        self.item_of(name, shared, lite)
            .await
            .with_context(|| format!("unknown component: {name}"))
    }

    /// Page des choix d'un param `enum` — résout la spec COMPLÈTE en
    /// rejouant `item_of` non-lite (factorisation `choice_sets`
    /// reconstruite, internes inclus) puis pagine `choices`/`choice_labels`
    /// alignées. Un param dont le jeu est factorisé lit
    /// `choice_sets[choice_set]` ; sinon ses `choices` inline.
    /// Sert les `choice_sets` marqués `external` par `component_info`
    /// proto ≥ CLIENT_PROTO_COMPONENTS_LITE (#465).
    pub async fn choices_of(
        &self,
        name: &str,
        key: &str,
        offset: Option<u64>,
        limit: Option<u32>,
    ) -> Result<Value> {
        let item = self
            .item_of(name, true, false)
            .await
            .with_context(|| format!("unknown component: {name}"))?;
        let schema = item
            .pointer("/spec/params_schema")
            .and_then(Value::as_array)
            .context("component has no params_schema")?;
        let p = schema
            .iter()
            .find(|p| p.get("key").and_then(Value::as_str) == Some(key))
            .with_context(|| format!("unknown param key: {key}"))?;
        let (choices, labels) = match p.get("choice_set").and_then(Value::as_str) {
            Some(id) => {
                let set = item
                    .pointer(&format!("/choice_sets/{id}"))
                    .with_context(|| format!("missing choice_set: {id}"))?;
                (
                    set.get("choices").cloned().unwrap_or(Value::Null),
                    set.get("choice_labels").cloned().unwrap_or(Value::Null),
                )
            }
            None => (
                p.get("choices").cloned().unwrap_or(Value::Null),
                p.get("choice_labels").cloned().unwrap_or(Value::Null),
            ),
        };
        Ok(page_str_lists(&choices, &labels, offset, limit))
    }

    // -------------------------------------------------------------------
    // Cycle de vie — délégué à proc.rs (kind=process seulement)
    // -------------------------------------------------------------------

    /// Spawn un `process` managé (erreur si kind incompatible / déjà
    /// vivant / garde violée).
    pub async fn start(self: &Arc<Self>, name: &str) -> Result<ComponentStatus> {
        let spec = self.require_process(name).await?;
        self.spawn(spec.name).await
    }

    /// Stop gracieux (SIGTERM → SIGKILL après grâce) d'un `process`.
    pub async fn stop(self: &Arc<Self>, name: &str) -> Result<ComponentStatus> {
        let spec = self.require_process(name).await?;
        self.shutdown_proc(&spec.name).await
    }

    /// Restart = stop + start (le vieux watcher est invalidé par la
    /// génération — il ne respawnera pas en doublon).
    pub async fn restart(self: &Arc<Self>, name: &str) -> Result<ComponentStatus> {
        let spec = self.require_process(name).await?;
        self.shutdown_proc(&spec.name).await?;
        self.spawn(spec.name).await
    }

    async fn require_process(&self, name: &str) -> Result<ComponentSpec> {
        let spec = self
            .specs
            .read()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown component: {name}"))?;
        anyhow::ensure!(
            spec.kind == ComponentKind::Process,
            "« {name} » is kind={} — only a `process` has a managed lifecycle",
            kind_name(spec.kind),
        );
        Ok(spec)
    }

    // -------------------------------------------------------------------
    // Édition des specs déclarées (RPC upsert/remove/install)
    // -------------------------------------------------------------------

    /// Insère/remplace la spec déclarée `name` — `name` == `spec.name`
    /// exigé (la clé est le nom déclaré) — puis réécriture atomique de
    /// components.toml.
    ///
    /// Un `process` déjà vivant garde la spec avec laquelle il a été
    /// lancé : la nouvelle ne s'applique qu'au prochain (re)start —
    /// explicite (`ComponentRestart`/`Start`) ou supervisé (respawn
    /// sur exit). Exception : si l'édition change le kind hors
    /// `process`, le process vivant est arrêté — un ancien managé ne
    /// doit pas continuer à (re)tourner sous une spec sans cycle de
    /// vie.
    ///
    /// Chemin interne (recette `upsert_spec`, params à venir) — la
    /// garde « spec scellée » des entrées catalogue n'est appliquée
    /// que sur la surface d'édition utilisateur (`upsert_edit`).
    pub async fn upsert(
        self: &Arc<Self>,
        name: &str,
        spec: ComponentSpec,
    ) -> Result<ComponentStatus> {
        self.upsert_inner(name, spec, false).await
    }

    /// Variante pour `ComponentUpsert` (RPC — surface d'édition
    /// utilisateur) : sur un composant adossé au catalogue, la spec
    /// interne (kind/command/env/cwd/restart*/healthcheck/queries) est
    /// scellée — propriété du catalogue/dev. Seuls `autostart` et
    /// `description` (et demain les params déclarés) relèvent de
    /// l'utilisateur ; tout autre champ modifié est refusé avec la
    /// liste des champs scellés.
    pub async fn upsert_edit(
        self: &Arc<Self>,
        name: &str,
        spec: ComponentSpec,
    ) -> Result<ComponentStatus> {
        self.upsert_inner(name, spec, true).await
    }

    async fn upsert_inner(
        self: &Arc<Self>,
        name: &str,
        mut spec: ComponentSpec,
        edit_bound: bool,
    ) -> Result<ComponentStatus> {
        anyhow::ensure!(
            spec.name == name,
            "spec.name « {} » ≠ name « {name} » — the edit key is the declared name",
            spec.name
        );
        expand_home_fields(&mut spec);
        // Valeur env masquée par `masked_spec` (« •••••• », #480) =
        // « inchangée » : restaurée depuis la spec courante avant
        // comparaison/persist — sinon un round-trip lecture → upsert
        // graverait le masque ou serait refusé « env scellé ».
        if let Some(prev) = self.specs.read().await.get(name).cloned() {
            restore_masked_env(&mut spec, &prev);
        }
        check_editable(&spec)?;
        // `choice_set` est de la métadonnée RPC (factorisation des
        // enums dupliqués, proto ≥ COMPONENTS) — jamais une entrée
        // persistable : un client qui ré-émet la spec reçue ne doit
        // pas graver la référence dans components.toml.
        for p in &mut spec.params_schema {
            p.choice_set = None;
        }
        if edit_bound {
            self.check_edit_bound(&mut spec).await?;
        }
        // Même borne qu'au chargement : le backoff plafonne à 60 s.
        spec.restart_sec = spec.restart_sec.min(BACKOFF_CAP_SECS);
        let prev_kind = self.specs.read().await.get(name).map(|p| p.kind);
        let demote = matches!(
            prev_kind,
            Some(ComponentKind::Process) if spec.kind != ComponentKind::Process
        );
        // Champs gérés par le mécanisme de params (catalog installé) :
        // un upsert brut qui les laisse vides (éditeur spec, acctl add)
        // ne doit pas les perdre — hérités de la spec précédente.
        if let Some(prev) = self.specs.read().await.get(name).cloned() {
            if spec.catalog.is_none() {
                spec.catalog = prev.catalog;
            }
            if spec.params_schema.is_empty() {
                spec.params_schema = prev.params_schema;
            }
            if spec.render.is_none() {
                spec.render = prev.render;
            }
            for (k, v) in prev.params {
                spec.params.entry(k).or_insert(v);
            }
        }
        // Mutation mémoire AVANT le cycle de vie : un `start` concurrent
        // lit la nouvelle spec (kind≠process → require_process refuse) et
        // un respawn planifié sort via la garde kind — la fenêtre où un
        // process tournerait sous une spec remplacée est fermée.
        self.specs
            .write()
            .await
            .insert(name.to_string(), spec.clone());
        // Purge des caches sondés (inconditionnelle : éditer le seul
        // `healthcheck` invalide tout autant le verdict) — la prochaine
        // passe de health_loop resonde. `observed` porte le `state` des
        // `external` : conservé entre deux éditions de même kind pour ne
        // pas les faire clignoter « stopped », purgé dès que le kind
        // change ou que la spec est un `tool` — le verdict d'un tool ne
        // doit pas piloter l'état d'un nouvel external (permanent sans
        // healthcheck).
        self.versions.write().await.remove(name);
        if spec.kind == ComponentKind::Tool || prev_kind != Some(spec.kind) {
            self.observed.write().await.remove(name);
        }
        if demote {
            self.shutdown_proc(name).await?;
        }
        if let Err(e) = self.save().await {
            warn!("component « {name} » upserted in memory but save() failed — runtime diverges from toml until next boot: {e:#}");
            return Err(e);
        }
        Ok(self.status_of(&spec).await)
    }

    /// Garde « spec scellée » des composants catalogue — appelée par
    /// `upsert_inner` après expansion `~` (valeurs normalisées des deux
    /// côtés). Refuse aussi la création d'une spec portant le nom
    /// d'une entrée : il revient à `ComponentInstall` de la poser.
    /// Sur acceptation, `spec` récupère les métadonnées catalogue de
    /// la spec courante (`preserve_catalog_meta`).
    async fn check_edit_bound(&self, spec: &mut ComponentSpec) -> Result<()> {
        if catalog::entry_named(&spec.name).is_none() {
            return Ok(());
        }
        let cur = self.specs.read().await.get(&spec.name).cloned();
        let Some(cur) = cur else {
            anyhow::bail!(
                "« {} » is a catalog entry — install via \
                 ComponentInstall; the internal spec is not editable",
                spec.name
            );
        };
        let sealed = sealed_fields_changed(spec, &cur);
        anyhow::ensure!(
            sealed.is_empty(),
            "« {} »: internal spec sealed by the catalog — rejected \
             fields: {} (only autostart/description and declared \
             params are editable)",
            spec.name,
            sealed.join(", ")
        );
        preserve_catalog_meta(&cur, spec)?;
        Ok(())
    }

    /// Retire la spec déclarée `name` : un `process` vivant est arrêté
    /// proprement d'abord (SIGTERM → SIGKILL) et un éventuel orphelin
    /// pidfile reapé comme au boot ; le runtime (procs/observed) est
    /// purgé. Le fichier de log est conservé (trace). Réécriture
    /// atomique de components.toml.
    pub async fn remove(self: &Arc<Self>, name: &str) -> Result<()> {
        let spec = self
            .specs
            .read()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown component: {name}"))?;
        // Retrait de la spec AVANT le cycle de vie : tout start/stop/
        // respawn concurrent échoue alors « composant inconnu »
        // (require_process/spec_of) — pas de process démarré puis
        // dé-tracké qui fuirait en orphelin invisible.
        self.specs.write().await.remove(name);
        if spec.kind == ComponentKind::Process {
            self.shutdown_proc(name).await?;
            self.reap_orphan(&spec).await;
        }
        self.procs.write().await.remove(name);
        self.observed.write().await.remove(name);
        self.versions.write().await.remove(name);
        if let Err(e) = self.save().await {
            warn!("component « {name} » removed in memory but save() failed — it will resurrect at next boot: {e:#}");
            return Err(e);
        }
        Ok(())
    }

    /// `ComponentSetParams{name, params}` — fusion dans `spec.params`
    /// (valeur vide = retrait de la clé) après validation par le schéma
    /// déclaré (`params_schema` : clé inconnue refusée — filet contre
    /// les typos ; spec sans schéma = params libres, métadonnées
    /// seulement). Réécrit components.toml, re-rend la config managée
    /// quand les `required` sont tous remplis, puis relance le
    /// `process` s'il tourne pour appliquer.
    pub async fn set_params(
        self: &Arc<Self>,
        name: &str,
        updates: &HashMap<String, String>,
    ) -> Result<Value> {
        let mut spec = self
            .specs
            .read()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown component: {name}"))?;
        // Validation AVANT toute mutation — une valeur fautive ne doit
        // pas corrompre la moitié d'une fusion.
        let mut canon: Vec<(String, String)> = Vec::with_capacity(updates.len());
        for (k, v) in updates {
            match spec.params_schema.iter().find(|p| &p.key == k) {
                Some(ps) => {
                    if v.is_empty() {
                        canon.push((k.clone(), String::new()));
                    } else {
                        canon.push((k.clone(), render::validate_value(ps, v)?));
                    }
                }
                None if spec.params_schema.is_empty() => {
                    canon.push((k.clone(), v.clone()));
                }
                None => anyhow::bail!(
                    "undeclared parameter « {k} » — known: {}",
                    spec.params_schema
                        .iter()
                        .map(|p| p.key.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
        for (k, v) in canon {
            if v.is_empty() {
                spec.params.remove(&k);
            } else {
                spec.params.insert(k, v);
            }
        }
        self.specs
            .write()
            .await
            .insert(name.to_string(), spec.clone());
        if let Err(e) = self.save().await {
            warn!("component « {name} » params set in memory but save() failed: {e:#}");
            return Err(e);
        }
        let rendered = render::render_if_ready(&spec).await?;
        // « relance si running » : le process vivant recharge sa config.
        let alive = self
            .procs
            .read()
            .await
            .get(name)
            .and_then(|p| p.pid)
            .is_some();
        let restarted = if rendered && alive && spec.kind == ComponentKind::Process {
            match self.restart(name).await {
                Ok(_) => true,
                Err(e) => {
                    warn!("component « {name} »: restart after set_params failed: {e:#}");
                    false
                }
            }
        } else {
            false
        };
        let mut st = self.status_of(&spec).await;
        st.config_required = render::missing_required(&spec);
        Ok(json!({
            "name": name,
            "state": st.state,
            "params": render::masked_spec(&spec).params,
            "config_required": st.config_required,
            "rendered": rendered,
            "restarted": restarted,
        }))
    }

    /// Lecture du log `<root>/components/<name>.log` — tail paginé.
    /// `offset` absent → dernière page. Renvoie {data(b64), offset,
    /// size, truncated} ; `truncated` = octets en amont non renvoyés.
    pub async fn logs(&self, name: &str, offset: Option<u64>, limit: Option<u64>) -> Result<Value> {
        let spec = self
            .specs
            .read()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown component: {name}"))?;
        anyhow::ensure!(
            spec.kind == ComponentKind::Process,
            "« {name} » (kind={}) has no managed log",
            kind_name(spec.kind),
        );
        // Tranche brute bornée : ~44 Kio → ~60 Kio de base64, sous le
        // cap de frame protocole (#415 — l'ancienne borne 256 Kio
        // produisait des frames de ~350 Kio).
        let limit = limit.unwrap_or(64 * 1024).clamp(1, 44 * 1024);
        let path = self.dir.join(format!("{}.log", name));
        let data = tokio::fs::read(&path)
            .await
            .with_context(|| format!("no log for « {name} » ({})", path.display()))?;
        let size = data.len() as u64;
        let offset = offset
            .unwrap_or_else(|| size.saturating_sub(limit))
            .min(size);
        let end = (offset + limit).min(size);
        let slice = &data[offset as usize..end as usize];
        use base64::Engine;
        Ok(json!({
            "data": base64::engine::general_purpose::STANDARD.encode(slice),
            "offset": offset,
            "size": size,
            "truncated": offset > 0,
        }))
    }

    /// `ComponentQuery{name, query, offset?, limit?}` — exécute
    /// `spec.queries[query]` en argv direct (jamais de shell) : le
    /// composant expose ainsi des données auditées (file AgentBacklog,
    /// stats…) sans ouvrir un canal de commande libre au client.
    /// Bornes : timeout `QUERY_TIMEOUT`, stdout plafonné `QUERY_MAX`,
    /// stderr réduit à `QUERY_ERR_MAX` (diagnostic, premier chunk
    /// seulement). La sortie est servie par tranches `QUERY_CHUNK`
    /// (`offset`/`next_offset`) — une frame NDJSON unique ne dépasse
    /// jamais `proto::MAX_FRAME_BYTES` (#415). `code` vaut null si le
    /// process est tué par signal.
    pub async fn query(
        &self,
        name: &str,
        query: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<Value> {
        let spec = self
            .specs
            .read()
            .await
            .get(name)
            .cloned()
            .with_context(|| format!("unknown component: {name}"))?;
        let argv = spec
            .queries
            .get(query)
            .with_context(|| format!("no query « {query} » declared for « {name} »"))?
            .clone();
        let argv0 = argv.first().context("declared query is empty")?;
        let mut cmd = tokio::process::Command::new(catalog::expand_home(argv0));
        cmd.args(argv[1..].iter().map(|a| catalog::expand_home(a)))
            .envs(&spec.env)
            .envs(self.injected_env(name))
            .current_dir(
                spec.cwd
                    .as_deref()
                    .map(catalog::expand_home)
                    .unwrap_or_else(|| self.root.clone()),
            )
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(QUERY_TIMEOUT, cmd.output())
            .await
            .with_context(|| format!("query `{argv0}` : timeout {}s", QUERY_TIMEOUT.as_secs()))?
            .with_context(|| format!("query `{argv0}` : spawn failed"))?;
        let size = out.stdout.len() as u64;
        // Fenêtre de lecture bornée au chunk protocole (#415) — le
        // client avance via `next_offset` jusqu'à `size`/`QUERY_MAX`.
        let readable = (size as usize).min(QUERY_MAX);
        let off = offset.unwrap_or(0).min(readable as u64) as usize;
        let lim = limit.unwrap_or(QUERY_CHUNK).clamp(1, QUERY_CHUNK) as usize;
        let end = (off + lim).min(readable);
        use base64::Engine;
        let mut resp = json!({
            "code": out.status.code(),
            "data": base64::engine::general_purpose::STANDARD.encode(&out.stdout[off..end]),
            "offset": off as u64,
            "size": size,
            "next_offset": (end < readable).then_some(end as u64),
            "truncated": size as usize > QUERY_MAX,
        });
        // stderr = diagnostic de la 1re tranche seulement — il pèse
        // ~5 Kio de base64 et ne changerait pas entre les chunks.
        if off == 0 && !out.stderr.is_empty() {
            let tail = &out.stderr[out.stderr.len().saturating_sub(QUERY_ERR_MAX)..];
            resp["stderr"] = json!(base64::engine::general_purpose::STANDARD.encode(tail));
        }
        Ok(resp)
    }

    // -------------------------------------------------------------------
    // Vue plugin (option B — iframe sandboxée, /plugin/<name>/)
    // -------------------------------------------------------------------

    /// Dossier d'assets de la vue d'une spec : `spec.view_dir`
    /// (expansé `~`, relatif résolu sous le root du démon) ou la
    /// convention `<root>/components/<name>/web/`. `None` = pas de vue ;
    /// le chemin retourné est canonicalisé — c'est la racine de service
    /// de la route `/plugin/`, tout `..` est ensuite impossible.
    pub async fn plugin_view_dir(&self, spec: &ComponentSpec) -> Option<PathBuf> {
        let raw = match spec.view_dir.as_deref() {
            Some(d) if !d.trim().is_empty() => {
                let p = catalog::expand_home(d);
                if p.is_absolute() {
                    p
                } else {
                    self.root.join(p)
                }
            }
            _ => self.dir.join(&spec.name).join("web"),
        };
        let canon = raw.canonicalize().ok()?;
        canon.is_dir().then_some(canon)
    }

    /// Dossier de vue par nom de composant (spec courante requise).
    pub async fn plugin_view_dir_of(&self, name: &str) -> Option<PathBuf> {
        let spec = self.spec_of(name).await?;
        self.plugin_view_dir(&spec).await
    }

    /// Émet un token de vue plugin pour `name` — aléa 256 bits,
    /// scopé au composant, TTL `VIEW_TOKEN_TTL`, jamais persisté.
    /// Exige que le composant existe ET déclare une vue (spec.view_dir
    /// ou convention `components/<name>/web/` existante).
    pub async fn issue_view_token(&self, name: &str) -> Result<(String, u64)> {
        let spec = self
            .spec_of(name)
            .await
            .with_context(|| format!("unknown component: {name}"))?;
        anyhow::ensure!(
            self.plugin_view_dir(&spec).await.is_some(),
            "« {name} » has no plugin view — declare spec.view_dir \
             or drop assets in components/{name}/web/"
        );
        let token = rand_hex()?;
        let exp = std::time::Instant::now() + VIEW_TOKEN_TTL;
        // Purge paresseuse des expirés à chaque émission — la map reste
        // bornée sans sweeper dédié.
        let now = std::time::Instant::now();
        // Mutex empoisonné : récupérer le guard plutôt que paniquer —
        // un token émis dans un guard empoisonné reste valide (la map
        // n'est jamais dans un état incohérent : sections courtes).
        let mut m = self.view_tokens.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, (_, e)| *e > now);
        m.insert(token.clone(), (name.to_string(), exp));
        Ok((token, VIEW_TOKEN_TTL.as_secs()))
    }

    /// Le token de vue `token` est-il valide POUR `name` ? Scopé au
    /// composant (un token de A n'ouvre pas la vue de B), TTL vérifié.
    /// Sync : section Mutex std courte, aucun await dedans.
    pub fn view_token_valid(&self, name: &str, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let m = self.view_tokens.lock().unwrap_or_else(|e| e.into_inner());
        match m.get(token) {
            Some((n, exp)) => n == name && *exp > std::time::Instant::now(),
            None => false,
        }
    }

    /// Arrêt du démon : SIGTERM à tous les `process` managés d'un coup
    /// (la grâce court en parallèle — N composants ne coûtent pas
    /// N × 3 s), puis reap + SIGKILL résiduels. Même destin que les
    /// agents : ils repartent au boot si autostart. Les sondes et
    /// watchers s'arrêtent via le flag `down`.
    pub async fn shutdown(&self) {
        self.down.store(true, Ordering::SeqCst);
        let pids: Vec<u32> = {
            let mut procs = self.procs.write().await;
            procs
                .values_mut()
                .filter_map(|p| {
                    p.gen += 1;
                    p.desired = proc::Desired::Stopped;
                    p.pid.take()
                })
                .collect()
        };
        proc::terminate_pids(pids).await;
        let mut procs = self.procs.write().await;
        for (name, p) in procs.iter_mut() {
            p.state = ComponentState::Stopped;
            p.started = None;
            p.health = None;
            let _ = std::fs::remove_file(self.dir.join(format!("{name}.pid")));
        }
    }

    /// Vrai si le démon s'arrête — les watchers/sondes consultent ce
    /// flag avant tout respawn.
    pub(crate) fn is_down(&self) -> bool {
        self.down.load(Ordering::SeqCst)
    }

    // -------------------------------------------------------------------
    // Accessoires partagés avec proc.rs
    // -------------------------------------------------------------------

    pub(crate) async fn spec_of(&self, name: &str) -> Option<ComponentSpec> {
        self.specs.read().await.get(name).cloned()
    }

    /// Toutes les specs fichier (sans les internal).
    pub(crate) async fn specs_all(&self) -> Vec<ComponentSpec> {
        self.specs.read().await.values().cloned().collect()
    }

    pub(crate) fn components_dir(&self) -> &Path {
        &self.dir
    }

    /// `<root>` du démon — cwd par défaut des process.
    pub(crate) fn root_dir(&self) -> &Path {
        &self.root
    }

    /// Verdict de sonde courant d'un external/tool (pour status_of).
    pub(crate) async fn observed_health(&self, name: &str) -> Option<bool> {
        self.observed.read().await.get(name).copied()
    }

    /// Pose/efface le verdict courant — `None` = rien de valable à
    /// retenir (tool absent : l'état se suffit, et un `false` conservé
    /// flasherait « fail » à la réinstallation avant la prochaine
    /// passe).
    pub(crate) async fn set_observed(&self, name: &str, ok: Option<bool>) {
        let mut m = self.observed.write().await;
        match ok {
            Some(ok) => {
                m.insert(name.to_string(), ok);
            }
            None => {
                m.remove(name);
            }
        }
    }

    /// Version sondée courante de l'outil d'un composant (pour
    /// status_of — `tool` comme `process`/`external` avec
    /// `version_argv`).
    pub(crate) async fn probed_version(&self, name: &str) -> Option<String> {
        self.versions.read().await.get(name).cloned()
    }

    /// Pose/efface la version rapportée par la sonde d'un composant —
    /// `None` = sonde sans sortie exploitable (ou outil absent).
    pub(crate) async fn set_probed_version(&self, name: &str, v: Option<String>) {
        let mut m = self.versions.write().await;
        match v {
            Some(v) => {
                m.insert(name.to_string(), v);
            }
            None => {
                m.remove(name);
            }
        }
    }

    /// La version sondée est-elle sous le seuil déclaré
    /// (`min_version` de la spec, sinon de l'entrée catalogue
    /// homonyme) ? Version ou seuil absents/indéchiffrables → false.
    pub(crate) async fn version_outdated(&self, spec: &ComponentSpec) -> bool {
        let (Some(min), Some(v)) = (
            version::min_version(spec),
            self.probed_version(&spec.name).await,
        ) else {
            return false;
        };
        version::version_below_min(&v, &min)
    }

    /// Env injectée au spawn de tout `process` managé — le composant
    /// découvre le démon sans config (même idée qu'`agent_parts` a2a).
    /// AGENTCONTROL_TCP : l'adresse de bind peut être un wildcard
    /// (0.0.0.0/::) inutilisable comme cible de connexion → on expose
    /// l'équivalent loopback.
    pub(crate) fn injected_env(&self, name: &str) -> HashMap<String, String> {
        let tcp = match self.bind_tcp.rsplit_once(':') {
            Some(("0.0.0.0", port)) => format!("127.0.0.1:{port}"),
            Some(("::", port)) | Some(("[::]", port)) => format!("[::1]:{port}"),
            _ => self.bind_tcp.clone(),
        };
        HashMap::from([
            (
                "AGENTCONTROL_SOCK".into(),
                self.root.join("daemon.sock").display().to_string(),
            ),
            ("AGENTCONTROL_TCP".into(), tcp),
            ("AGENTCONTROL_HOME".into(), self.root.display().to_string()),
            ("AGENTCONTROL_COMPONENT".into(), name.to_string()),
        ])
    }
}

/// Lit et valide `<root>/components.toml` — absent = liste vide.
fn read_specs(path: &Path) -> Result<Vec<ComponentSpec>> {
    let txt = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading components.toml"),
    };
    let file: ComponentsFile = toml::from_str(&txt).context("invalid components.toml")?;
    Ok(file.components)
}

/// Item `ListComponents`/`ComponentInfo` — l'enveloppe JSON commune.
fn item_json(spec: &ComponentSpec, st: &ComponentStatus, source: &str) -> Value {
    json!({
        "name": spec.name,
        "kind": kind_name(spec.kind),
        "autostart": spec.autostart,
        "description": spec.description,
        "source": source,
        // Nom couvert par une entrée du catalogue → l'édition
        // utilisateur est bornée (upsert_edit) : le client n'expose
        // que les params déclarés, la spec interne est scellée.
        "catalog": catalog::entry_named(&spec.name).is_some(),
        "spec": spec,
        "status": st,
    })
}

/// `item_json` + factorisation `choice_sets` (proto ≥ COMPONENTS,
/// #429) : les enums `choices`/`choice_labels` strictement
/// identiques portés par ≥2 params sont déplacés dans
/// `item["choice_sets"]["csN"]` et remplacés par `choice_set` sur le
/// param — le schéma orchestrateur dupliquait ~12 fois les mêmes
/// listes de modèles/modes (~50 Ko → ~5 Ko). Le client réinjecte les
/// listes à la lecture ; les vieux proto gardent la forme à plat.
fn item_json_opt(
    spec: &ComponentSpec,
    st: &ComponentStatus,
    source: &str,
    shared: bool,
    lite: bool,
) -> Value {
    if !shared {
        return item_json(spec, st, source);
    }
    let mut s = spec.clone();
    // `lite` (#465) : TOUT enum est factorisé, pas seulement les
    // dupliqués — un jeu à usage unique mais volumineux doit pouvoir
    // être externalisé (`external`/`key` → component_choices), sinon
    // `params_schema` resterait non borné.
    let sets = share_spec_choices(&mut s, lite);
    let mut item = item_json(&s, st, source);
    if !sets.as_object().is_some_and(|m| m.is_empty()) {
        item["choice_sets"] = sets;
    }
    if lite {
        bound_component_item(&mut item, &s);
    }
    item
}

/// Remplace les `choices`/`choice_labels` dupliqués (≥2 params à
/// contenu identique) par des `choice_set` et retourne l'objet
/// `choice_sets` (vide = rien à factoriser). `all` = proto LITE :
/// chaque enum non vide est factorisé, même à usage unique — un jeu
/// volumineux unique doit rester externalisable (#465).
fn share_spec_choices(spec: &mut ComponentSpec, all: bool) -> Value {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for p in &spec.params_schema {
        if p.choices.is_empty() {
            continue;
        }
        let key = serde_json::to_string(&(&p.choices, &p.choice_labels)).unwrap_or_default();
        *counts.entry(key).or_default() += 1;
    }
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut sets = serde_json::Map::new();
    for p in &mut spec.params_schema {
        if p.choices.is_empty() {
            continue;
        }
        let key = serde_json::to_string(&(&p.choices, &p.choice_labels)).unwrap_or_default();
        if !all && counts.get(&key).copied().unwrap_or(0) < 2 {
            continue;
        }
        let id = match ids.get(&key) {
            Some(id) => id.clone(),
            None => {
                let id = format!("cs{}", sets.len());
                let mut set = serde_json::Map::new();
                set.insert(
                    "choices".into(),
                    serde_json::to_value(&p.choices).unwrap_or_default(),
                );
                if !p.choice_labels.is_empty() {
                    set.insert(
                        "choice_labels".into(),
                        serde_json::to_value(&p.choice_labels).unwrap_or_default(),
                    );
                }
                sets.insert(id.clone(), Value::Object(set));
                ids.insert(key, id.clone());
                id
            }
        };
        p.choice_set = Some(id);
        p.choices = Vec::new();
        p.choice_labels = Vec::new();
    }
    Value::Object(sets)
}

// -------------------------------------------------------------------
// Borne `component_info` proto ≥ CLIENT_PROTO_COMPONENTS_LITE (#465)
// -------------------------------------------------------------------

/// Budget OCTETS de la réponse `component_info` bornée — même marge
/// que les pages events/catalogues (~44 Kio, enveloppe incluse sous
/// `proto::MAX_FRAME_BYTES`).
const INFO_BUDGET: usize = 44 * 1024;
/// Un `choice_set` inline au-delà de cette taille est externalisé :
/// ses choix sont resservis à la demande par `component_choices`.
const SET_INLINE_BYTES: usize = 4 * 1024;

/// Borne `component_info` par construction (#465) : la factorisation
/// #429 déduplique mais n'empêche pas la croissance (catalogues
/// dynamiques de modèles/workspaces, descriptions longues, params
/// nombreux — 89 Ko observés). Étages :
/// 1. externalisation des `choice_sets` > `SET_INLINE_BYTES` en
///    `{external, key, total}` — `key` = clé du param déclarant le
///    jeu (stable ; `component_choices` le résout) ;
/// 2. `fit_json_budget` sur le reste (sauf `choice_sets`, dont les
///    valeurs inline ne doivent jamais être tronquées — une valeur
///    coupée ne matcherait plus le param) ;
/// 3. si le budget ne tient toujours pas, TOUS les sets restants
///    passent en marqueurs externes puis nouvelle tentative ;
/// 4. dernier recours : `spec` retiré — la fiche garde nom/état et
///    les marqueurs `external` restent résolubles via
///    `component_choices` (qui reconstruit la spec complète).
fn bound_component_item(item: &mut Value, spec: &ComponentSpec) {
    // set_id → clé du premier param l'utilisant (les sets partagés
    // ont des listes identiques : n'importe quelle clé résout).
    let mut set_key: HashMap<String, String> = HashMap::new();
    for p in &spec.params_schema {
        if let Some(id) = &p.choice_set {
            set_key.entry(id.clone()).or_insert_with(|| p.key.clone());
        }
    }
    bound_item_with_set_key(item, &set_key);
}

/// Instantané interne variable (`orchestrator`, `review_queue`) dans
/// un item de liste allégé : borné pour que la frame
/// `list_components` ne saute pas sur un gros ledger — même classe de
/// trou que `component_info` (#465 revue). La troncature pose
/// `bounded_degraded` dans l'extra (lecture seule, jamais
/// round-tripée).
fn bound_list_extra(v: Value) -> Value {
    const EXTRA_BUDGET: usize = 24 * 1024;
    if serde_json::to_string(&v).map(|s| s.len()).unwrap_or(0) <= EXTRA_BUDGET {
        return v;
    }
    match crate::jsonutil::fit_json_budget_ex(&v, EXTRA_BUDGET, &[]) {
        Some((mut fit, tr)) => {
            if tr && fit.is_object() {
                fit["bounded_degraded"] = json!(true);
            }
            fit
        }
        None => json!({ "bounded_degraded": true }),
    }
}

/// Re-borne un item APRÈS insertion d'extras internes (`orchestrator`,
/// `review_queue` — instantanés variables non couverts par
/// `item_json_opt`, #465 revue) : même pipeline, `set_key` relu depuis
/// la spec déjà factorisée dans l'item (`choice_set` + `key` par
/// param). Idempotent : relancer après le premier passage ne change
/// rien tant que rien n'a été ajouté.
fn bound_item_final(item: &mut Value) {
    let mut set_key: HashMap<String, String> = HashMap::new();
    if let Some(schema) = item
        .pointer("/spec/params_schema")
        .and_then(Value::as_array)
    {
        for p in schema {
            if let (Some(id), Some(k)) = (
                p.get("choice_set").and_then(Value::as_str),
                p.get("key").and_then(Value::as_str),
            ) {
                set_key
                    .entry(id.to_string())
                    .or_insert_with(|| k.to_string());
            }
        }
    }
    bound_item_with_set_key(item, &set_key);
}

fn bound_item_with_set_key(item: &mut Value, set_key: &HashMap<String, String>) {
    // `degraded` = la forme renvoyée n'est plus la spec fidèle —
    // marquée `bounded_degraded` pour que acctl/l'UI refusent un
    // round-trip d'édition sur une fiche amputée (#465 revue).
    let mut degraded = false;
    externalize_sets(item, set_key, SET_INLINE_BYTES);
    if let Some((fit, tr)) =
        crate::jsonutil::fit_json_budget_ex(item, INFO_BUDGET, &["choice_sets"])
    {
        degraded |= tr;
        *item = fit;
        if degraded {
            mark_degraded(item);
        }
        return;
    }
    externalize_sets(item, set_key, 0);
    if let Some((fit, tr)) =
        crate::jsonutil::fit_json_budget_ex(item, INFO_BUDGET, &["choice_sets"])
    {
        degraded |= tr;
        *item = fit;
        if degraded {
            mark_degraded(item);
        }
        return;
    }
    // Dernier recours : `spec` retiré — la fiche garde nom/état et
    // les marqueurs `external` restent résolubles via
    // `component_choices` (qui reconstruit la spec complète).
    if let Some(o) = item.as_object_mut() {
        if o.remove("spec").is_some() {
            degraded = true;
        }
    }
    match crate::jsonutil::fit_json_budget_ex(item, INFO_BUDGET, &["choice_sets"]) {
        Some((mut fit, tr)) => {
            degraded |= tr;
            if degraded {
                mark_degraded(&mut fit);
            }
            *item = fit;
        }
        // Forme terminale volontairement minimale : nom borné,
        // `status` passé par `bound_status` (config_required est une
        // liste non bornée — la conserver brute pouvait faire
        // échouer ce repli, #465 revue), métadonnées courtes +
        // marqueur.
        None => {
            let o = item.as_object().cloned().unwrap_or_default();
            let mut m = serde_json::Map::new();
            for k in ["name", "kind", "autostart", "status", "source", "catalog"] {
                if let Some(v) = o.get(k) {
                    let v = match (k, v) {
                        ("name", Value::String(s)) => {
                            json!(crate::jsonutil::json_budget_truncate(s, 256))
                        }
                        ("status", st) => bound_status(st),
                        (_, v) => v.clone(),
                    };
                    m.insert(k.into(), v);
                }
            }
            if let Some(Value::String(d)) = o.get("description") {
                m.insert(
                    "description".into(),
                    json!(crate::jsonutil::json_budget_truncate(d, 512)),
                );
            }
            m.insert("bounded_degraded".into(), json!(true));
            let mut it = Value::Object(m);
            // Garantie finale : une structure `status` inattendue ne
            // doit jamais faire échouer ce dernier recours — on ne
            // garde alors que nom + état.
            if serde_json::to_string(&it)
                .map(|s| s.len())
                .unwrap_or(usize::MAX)
                > INFO_BUDGET
            {
                let mut m2 = serde_json::Map::new();
                if let Some(Value::String(n)) = o.get("name") {
                    m2.insert(
                        "name".into(),
                        json!(crate::jsonutil::json_budget_truncate(n, 256)),
                    );
                }
                if let Some(st) = o.get("status") {
                    m2.insert(
                        "status".into(),
                        json!({ "state": st.get("state").cloned().unwrap_or(Value::Null) }),
                    );
                }
                m2.insert("bounded_degraded".into(), json!(true));
                it = Value::Object(m2);
            }
            *item = it;
        }
    }
}

/// Pose `"bounded_degraded": true` sur une fiche dont la forme a été
/// tronquée/externalisée au-delà du nominal — signal pour les
/// clients qui réutilisent `spec` (acctl `comp edit`, éditeur UI) :
/// une spec amputée ne doit jamais être ré-upsertée.
fn mark_degraded(item: &mut Value) {
    if let Some(o) = item.as_object_mut() {
        o.insert("bounded_degraded".into(), json!(true));
    }
}

/// `status` borné pour la forme terminale de `component_info` :
/// `config_required` est la seule liste non bornée (clés de params
/// required, longueur et nombre libres) — on n'en garde que 32
/// entrées de ≤128 o + le total, avec marqueur de troncature ; les
/// autres champs passent par `cap_json_strings` (revue #465).
fn bound_status(v: &Value) -> Value {
    let Value::Object(o) = v else {
        return match v {
            Value::String(s) => json!(crate::jsonutil::json_budget_truncate(s, 64)),
            other => other.clone(),
        };
    };
    let mut m = serde_json::Map::new();
    for (k, x) in o {
        if k == "config_required" {
            if let Some(a) = x.as_array() {
                let kept: Vec<Value> = a
                    .iter()
                    .take(32)
                    .map(|e| match e {
                        Value::String(s) => {
                            json!(crate::jsonutil::json_budget_truncate(s, 128))
                        }
                        other => other.clone(),
                    })
                    .collect();
                m.insert("config_required".into(), Value::Array(kept));
                m.insert("config_required_total".into(), json!(a.len()));
                if a.len() > 32 {
                    m.insert("config_required_truncated".into(), json!(true));
                }
            }
            continue;
        }
        let mut x = x.clone();
        let mut _tr = false;
        crate::jsonutil::cap_json_strings(&mut x, 512, &[], &mut _tr);
        m.insert(k.clone(), x);
    }
    Value::Object(m)
}

/// Remplace les `choice_sets` de plus de `threshold` octets
/// sérialisés par `{external: true, key, total}` — `threshold` 0
/// externalise tout (un set non vide dépasse toujours 0 octet). Les
/// sets déjà externalisés (`{external:true}`) sont sautés : les
/// retraiter perdrait leur `total` (#465 revue).
fn externalize_sets(item: &mut Value, set_key: &HashMap<String, String>, threshold: usize) {
    let Some(sets) = item.get_mut("choice_sets").and_then(Value::as_object_mut) else {
        return;
    };
    for (id, set) in sets.iter_mut() {
        if set.get("external").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let size = serde_json::to_string(set).map(|s| s.len()).unwrap_or(0);
        if size <= threshold {
            continue;
        }
        let total = set
            .get("choices")
            .and_then(Value::as_array)
            .map(|a| a.len() as u64)
            .unwrap_or(0);
        let key = set_key.get(id).cloned().unwrap_or_default();
        *set = json!({ "external": true, "key": key, "total": total });
    }
}

/// Pagination d'une paire `choices`/`choice_labels` (tables JSON de
/// chaînes) — fenêtre `offset`/`limit` ET budget octets, même contrat
/// que `catalogue::page_catalog` : {choices, choice_labels,
/// next_offset, total}. Les labels sont paginés alignés (Null quand
/// le param n'en déclare pas).
fn page_str_lists(
    choices: &Value,
    labels: &Value,
    offset: Option<u64>,
    limit: Option<u32>,
) -> Value {
    const PAGE_BYTES: usize = 40 * 1024;
    const DEFAULT_LIMIT: u64 = 500;
    const MAX_LIMIT: u64 = 5000;
    let arr = choices.as_array().cloned().unwrap_or_default();
    let labs = labels.as_array().cloned().unwrap_or_default();
    let total = arr.len() as u64;
    let start = offset.unwrap_or(0).min(total) as usize;
    let maxn = limit
        .map(|l| l as u64)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT);
    let mut out_c = Vec::new();
    let mut out_l = Vec::new();
    let mut bytes = 0usize;
    let mut end = start;
    // Une entrée indivisible a été tronquée : le marqueur `truncated`
    // de la page l'expose — les clients qui réinjectent ces choix
    // dans une spec (acctl comp edit) refusent le round-trip plutôt
    // que de persister une valeur amputée (#465 revue).
    let mut truncated = false;
    while end < arr.len() && (end - start) < maxn as usize {
        let sz = str_list_cost(&arr[end]) + labs.get(end).map(str_list_cost).unwrap_or(0) + 8;
        if end > start && bytes + sz > PAGE_BYTES {
            break;
        }
        if sz > PAGE_BYTES {
            // Entrée indivisible > budget : forme dégradée bornée —
            // la/les chaînes sont tronquées plutôt que de laisser la
            // frame exploser (revue #465).
            let mut c = arr[end].clone();
            shrink_str_value(&mut c, PAGE_BYTES.saturating_sub(64));
            let mut l = labs.get(end).cloned().unwrap_or(Value::Null);
            shrink_str_value(&mut l, 4 * 1024);
            bytes += str_list_cost(&c) + str_list_cost(&l) + 8;
            out_c.push(c);
            out_l.push(l);
            end += 1;
            truncated = true;
            continue;
        }
        bytes += sz;
        out_c.push(arr[end].clone());
        out_l.push(labs.get(end).cloned().unwrap_or(Value::Null));
        end += 1;
    }
    let next = (end < arr.len()).then_some(end as u64);
    let mut page = json!({
        "choices": out_c,
        "choice_labels": out_l,
        "next_offset": next,
        "total": total,
    });
    if truncated {
        page["truncated"] = json!(true);
    }
    page
}

/// Coût sérialisé d'une entrée de liste de chaînes — mesure exacte
/// (échappement JSON inclus) via `json_str_cost` ; les valeurs non
/// chaîne sont mesurées par leur forme JSON complète.
fn str_list_cost(v: &Value) -> usize {
    match v.as_str() {
        Some(s) => crate::jsonutil::json_str_cost(s),
        None => serde_json::to_string(v).map(|s| s.len()).unwrap_or(0),
    }
}

/// Tronque une `Value::String` à `budget` octets sérialisés (marqueur
/// '…' inclus) ; les autres formes sont laissées telles quelles.
fn shrink_str_value(v: &mut Value, budget: usize) {
    if let Value::String(s) = v {
        *s = crate::jsonutil::json_budget_truncate(s, budget);
    }
}

pub(crate) fn kind_name(k: ComponentKind) -> &'static str {
    match k {
        ComponentKind::Internal => "internal",
        ComponentKind::Process => "process",
        ComponentKind::External => "external",
        ComponentKind::Tool => "tool",
    }
}

/// Aléa 256 bits hexadécimal — même source que `gen_web_token`
/// (/dev/urandom), sans persistance : un token de vue est éphémère
/// par construction (TTL court, jamais écrit sur disque).
fn rand_hex() -> Result<String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .context("/dev/urandom")?
        .read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Remplace dans `spec.env` les valeurs masquées RPC
/// (`PARAM_SECRET_MASK`) par celles de la spec courante — une clé
/// absente de `prev` est retirée (le masque n'est jamais une valeur
/// voulue). Sans ça, l'upsert d'une spec relue masquerait le secret
/// ou divergerait du scellé `env`.
fn restore_masked_env(spec: &mut ComponentSpec, prev: &ComponentSpec) {
    let masked: Vec<String> = spec
        .env
        .iter()
        .filter(|(_, v)| v.as_str() == proto::PARAM_SECRET_MASK)
        .map(|(k, _)| k.clone())
        .collect();
    for k in masked {
        match prev.env.get(&k) {
            Some(v) => {
                spec.env.insert(k, v.clone());
            }
            None => {
                spec.env.remove(&k);
            }
        }
    }
}

/// Normalise `~`/`~/…` en tête de champ → HOME du démon, partout où
/// un chemin peut figurer (command, cwd, valeurs env, argv d'une
/// sonde `command`). Appliquée au chargement ET à l'upsert : la spec
/// persistée porte des chemins absolus (comme `materialize_spec`),
/// et `~` en spec brute fonctionne sans shell.
fn expand_home_fields(spec: &mut ComponentSpec) {
    spec.command = spec
        .command
        .iter()
        .map(|a| catalog::expand_home_str(a))
        .collect();
    spec.cwd = spec.cwd.as_deref().map(catalog::expand_home_str);
    spec.env = spec
        .env
        .iter()
        .map(|(k, v)| (k.clone(), catalog::expand_home_str(v)))
        .collect();
    if let Healthcheck::Command { argv } = &mut spec.healthcheck {
        *argv = argv.iter().map(|a| catalog::expand_home_str(a)).collect();
    }
    if let Some(argv) = &mut spec.version_argv {
        *argv = argv.iter().map(|a| catalog::expand_home_str(a)).collect();
    }
    spec.queries = spec
        .queries
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.iter().map(|a| catalog::expand_home_str(a)).collect(),
            )
        })
        .collect();
    if let Some(r) = &mut spec.render {
        r.path = catalog::expand_home_str(&r.path);
    }
    spec.view_dir = spec.view_dir.as_deref().map(catalog::expand_home_str);
}

/// Refuse les specs inutilisables : nom invalide ou réservé à un
/// composant interne, `kind=internal` dans le fichier (les internes se
/// déclarent dans le code, pas dans components.toml), `process`/`tool`
/// sans commande (un tool sans commande n'a pas de sonde — sa commande
/// *est* sa sonde), ou garde superviseur — un composant managé ne doit
/// jamais être le démon lui-même, supervisord ou systemctl.
fn check_usable(spec: &ComponentSpec) -> Result<()> {
    anyhow::ensure!(
        !spec.name.is_empty()
            && spec
                .name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "invalid name « {} » (expected [a-z0-9-]+)",
        spec.name
    );
    anyhow::ensure!(
        spec.kind != ComponentKind::Internal,
        "kind=internal cannot be declared in components.toml"
    );
    anyhow::ensure!(
        !INTERNALS.iter().any(|i| i.name == spec.name),
        "name « {} » reserved for an internal component",
        spec.name
    );
    if matches!(spec.kind, ComponentKind::Process | ComponentKind::Tool) {
        let argv0 = spec
            .command
            .first()
            .with_context(|| format!("spec `{}` without a command", kind_name(spec.kind)))?;
        check_not_supervisor(argv0)?;
    }
    // Même garde sur la sonde `command` — elle tourne toutes les 30 s,
    // un `systemctl`/`supervisord` y serait exécuté en boucle.
    if let Healthcheck::Command { argv } = &spec.healthcheck {
        if let Some(argv0) = argv.first() {
            check_not_supervisor(argv0)?;
        }
    }
    // Idem pour la sonde de version — même cadence que le healthcheck.
    if let Some(argv) = &spec.version_argv {
        let argv0 = argv
            .first()
            .context("empty version_argv — declare the probe argv")?;
        check_not_supervisor(argv0)?;
    }
    // Un seuil sans composante numérique ne pourrait jamais être
    // comparé, et un seuil sans sonde de version applicable ne serait
    // jamais évalué — refusés à l'enregistrement plutôt que muets.
    if let Some(min) = &spec.min_version {
        anyhow::ensure!(
            version::nums(min).is_some(),
            "min_version « {min} » has no numeric component"
        );
        anyhow::ensure!(
            version::version_argv(spec).is_some(),
            "min_version without a version probe — declare version_argv"
        );
    }
    // Schéma de params : clés uniques et bien formées, enum exige ses
    // choix, `validation` doit compiler — le schéma est la promesse
    // faite au formulaire client, une entrée cassée est refusée ici.
    let mut seen = std::collections::HashSet::new();
    for p in &spec.params_schema {
        anyhow::ensure!(
            !p.key.is_empty()
                && p.key.chars().all(|c| c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, '.' | '_' | '-')),
            "invalid param « {} » (expected [a-z0-9_.-]+)",
            p.key
        );
        anyhow::ensure!(seen.insert(p.key.as_str()), "duplicate param « {} »", p.key);
        if p.kind == proto::ParamKind::Enum {
            anyhow::ensure!(
                !p.choices.is_empty(),
                "param « {} »: kind=enum requires `choices`",
                p.key
            );
        }
        if let Some(re) = &p.validation {
            regex::Regex::new(re)
                .with_context(|| format!("param « {} »: invalid validation regex", p.key))?;
        }
        // Un défaut invalide se ferait refuser à chaque set/rendu —
        // valider à l'enregistrement plutôt.
        if let Some(d) = &p.default {
            if !d.is_empty() {
                render::validate_value(p, d)
                    .with_context(|| format!("param « {} »: invalid default", p.key))?;
            }
        }
        // `secret` sans défaut : le schéma part en clair dans
        // `component_catalog`/`component_info` — un défaut y fuiterait.
        anyhow::ensure!(
            !(p.secret && p.default.as_deref().is_some_and(|d| !d.is_empty())),
            "param « {} »: a secret declares no default",
            p.key
        );
        // `secret` + `json` : le masque « •••••• » n'est pas du JSON —
        // le formulaire n'a pas de chemin « vide = conserver » pour ce
        // kind, le combo est refusé tant qu'aucun besoin ne l'exige.
        anyhow::ensure!(
            !(p.secret && p.kind == proto::ParamKind::Json),
            "param « {} »: secret+json not supported",
            p.key
        );
    }
    // Valeurs posées : les clés déclarées doivent valider — un upsert
    // ou une édition brute du toml peut y injecter du non canonique
    // (un bool verbatim « bogus » rendrait sinon un TOML syntaxiquement
    // cassé ; le rendu revalide aussi, en défense en profondeur).
    for (k, v) in &spec.params {
        if v.is_empty() {
            continue; // retrait explicite — effective() retombe au défaut
        }
        if let Some(ps) = spec.params_schema.iter().find(|p| &p.key == k) {
            render::validate_value(ps, v)
                .with_context(|| format!("param « {k} »: invalid value"))?;
        }
    }
    if let Some(d) = &spec.view_dir {
        anyhow::ensure!(!d.trim().is_empty(), "empty view_dir");
    }
    // Queries déclarées : nom [a-z0-9-]+, argv non vide, argv0 jamais
    // superviseur — `ComponentQuery` les exécute sans audit au runtime.
    for (qname, qargv) in &spec.queries {
        anyhow::ensure!(
            !qname.is_empty()
                && qname
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "invalid query « {qname} » (expected [a-z0-9-]+)"
        );
        anyhow::ensure!(!qargv.is_empty(), "query « {qname} »: empty argv");
        check_not_supervisor(&qargv[0])?;
    }
    Ok(())
}

/// argv0 ne doit jamais être le démon ni son superviseur — un
/// composant managé ne gère ni l'un ni l'autre (commande du process
/// ou sonde `command`, exécutée toutes les 30 s).
fn check_not_supervisor(argv0: &str) -> Result<()> {
    let base = Path::new(argv0)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| argv0.to_string());
    anyhow::ensure!(
        !matches!(
            base.as_str(),
            "agentcontrol-daemon" | "supervisord" | "systemctl"
        ),
        "forbidden command « {argv0} » — a component manages neither the daemon nor its supervisor"
    );
    Ok(())
}

/// Gardes d'édition (upsert/install) au-delà de `check_usable` : la
/// sonde doit être cohérente avec le kind — `healthcheck=process`
/// exige un pid managé, absent pour `external`/`tool`. Les champs de
/// cycle de vie (autostart/restart*) sont acceptés hors `process` mais
/// sans effet — la spec reste auto-porteuse.
fn check_editable(spec: &ComponentSpec) -> Result<()> {
    check_usable(spec)?;
    anyhow::ensure!(
        spec.kind == ComponentKind::Process || !matches!(spec.healthcheck, Healthcheck::Process),
        "healthcheck kind=process without a managed pid — « {} » is kind={}",
        spec.name,
        kind_name(spec.kind)
    );
    Ok(())
}

/// Champs internes scellés ayant divergé entre la spec envoyée et la
/// spec courante — helper pur de `check_edit_bound` : tout champ qui
/// n'est ni `autostart` ni `description` (ni les params déclarés à
/// venir) appartient au catalogue/dev, pas à l'utilisateur.
fn sealed_fields_changed(new: &ComponentSpec, cur: &ComponentSpec) -> Vec<&'static str> {
    let mut out = Vec::new();
    if new.kind != cur.kind {
        out.push("kind");
    }
    if new.command != cur.command {
        out.push("command");
    }
    if new.env != cur.env {
        out.push("env");
    }
    if new.cwd != cur.cwd {
        out.push("cwd");
    }
    if new.restart != cur.restart {
        out.push("restart");
    }
    if new.restart_sec != cur.restart_sec {
        out.push("restart_sec");
    }
    if new.healthcheck != cur.healthcheck {
        out.push("healthcheck");
    }
    if new.queries != cur.queries {
        out.push("queries");
    }
    if new.version_argv != cur.version_argv {
        out.push("version_argv");
    }
    if new.min_version != cur.min_version {
        out.push("min_version");
    }
    if new.view_dir != cur.view_dir {
        out.push("view_dir");
    }
    out
}

/// Recopie dans `spec` les métadonnées catalogue portées par `cur` —
/// `params`/`params_schema`/`catalog`/`render` : ces champs (write-path
/// params dédié, pas la surface d'édition) ne peuvent ni être effacés
/// par une spec qui les omet, ni forgés par une spec qui les porte.
/// Copie au niveau JSON — no-op tant que `ComponentSpec` ne sérialise
/// pas ces clés, donc rétro- et avant-compatible. Une re-désérialisation
/// en échec est un refus, pas un fallback : la spec entrante, qui peut
/// porter des métas forgées, ne doit pas passer telle quelle.
fn preserve_catalog_meta(cur: &ComponentSpec, spec: &mut ComponentSpec) -> Result<()> {
    const META: [&str; 4] = ["params", "params_schema", "catalog", "render"];
    let mut new = serde_json::to_value(&*spec).context("spec → json")?;
    let old = serde_json::to_value(cur).context("spec courante → json")?;
    let (Some(new), Some(old)) = (new.as_object_mut(), old.as_object()) else {
        // Une spec sérialise toujours en objet — hors-objet impossible.
        return Ok(());
    };
    for k in META {
        match old.get(k) {
            Some(v) => new.insert(k.to_string(), v.clone()),
            None => new.remove(k),
        };
    }
    *spec = serde_json::from_value(Value::Object(std::mem::take(new)))
        .context("catalog metadata inconsistent with the spec")?;
    Ok(())
}

#[cfg(test)]
mod tests;
