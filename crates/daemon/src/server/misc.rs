//! Handlers divers : statut du démon, liste des profils agents.

use super::*;

impl Daemon {
    pub(super) async fn h_daemon_status(self: &Arc<Self>) -> Result<Value> {
        // Hot-reload des profils [agents.*] : un profil déclaré
        // après le boot apparaît ici sans restart.
        self.reload_agent_profiles().await;
        let sessions = self.sessions.read().await;
        // Métriques de l'hôte où tourne le démon — champ additif :
        // les vieux clients l'ignorent, les nouveaux sur un vieux
        // démon voient le bloc absent (pas de (sync)).
        let host = self.host_stats();
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "sessions": sessions.len(),
            "agents": self.agents.read().await.keys().collect::<Vec<_>>(),
            // Capacité annoncée au client : ce démon sait répondre à
            // ReqKind::UpdateDaemon. Gate fiable côté client — un
            // démon plus vieux répondrait `parse: unknown variant`
            // avec id=0, droppé par le routage client → 60 s muet.
            "self_update": true,
            // Ce démon applique proto::MAX_FRAME_BYTES aux frames
            // sortantes (#415) et annonce son niveau de protocole aux
            // clients (#421). Absence = démon pré-cap : le client
            // sait que les frames larges qu'il reçoit sont normales
            // (vieil agneau, pas un incident) et propose l'update.
            "frame_cap": true,
            // Vrai si un superviseur (systemd/supervisord) relancera
            // le démon à sa mort — informatif : l'auto-update sait
            // désormais se passer de superviseur (restarter détaché,
            // selfupdate.rs), le client peut prévenir ou proposer
            // l'installation d'une unit.
            "supervised": crate::selfupdate::supervised(),
            // Idem pour ReqKind::FirstPost (bouton « premier post »).
            "first_post": true,
            // Même gate capacité : ReqKind::TermOpen connu →
            // le client affiche le bouton terminal.
            "terminal": true,
            // Idem pour les RPC fichiers en écriture
            // (WriteFile/CreatePath, AC#93/#99) — masque le « + »
            // pièces jointes sur les démons trop vieux.
            "files": true,
            // Interface web servie par ce démon (null si
            // bind_http absent) : {"bind", "url"?token=…}.
            "web": self.web.read().await.clone(),
            // Même gate capacité : les ReqKind Component* /
            // ListComponents sont connus → le client peut
            // afficher la section composants.
            "components": true,
            // Idem pour ReqKind::OrchestratorSet (orchestrateur
            // backlog natif — bascule à chaud).
            "orchestrator": true,
            // Idem pour PinMessage/UnpinMessage/ListPinned
            // (messages épinglés par session).
            "pinned": true,
            // Idem pour QueueSteer (bouton « steer » par entrée
            // de la file de prompts — injecte dans le tour en
            // cours sans l'annuler).
            "queue_steer": true,
            // Idem pour QueueClear (bouton « tout vider » de
            // l'en-tête du panneau file — drain atomique).
            "queue_clear": true,
            // Idem pour QueueGet (relecture intégrale d'une entrée
            // de file tronquée dans l'aperçu — #429).
            "queue_get": true,
            // Idem pour ReqKind::ModelCosts (suffixes de prix
            // des selects de modèles — costs.rs).
            "model_costs": true,
            // Idem pour ReqKind::UsageStats (stats d'usage par jour —
            // usage.rs, #448).
            "usage_stats": true,
            // Idem pour les capacités par profil agent : champ
            // `caps` de list_agents + RPC refresh_agent_caps
            // (bouton refresh mode/modèle du header).
            "agent_caps": true,
            // Idem pour ReqKind::DaemonLogTail (panneau logs
            // live — onglet « Démon »).
            "daemon_logs": true,
            // Idem pour ReqKind::InstallAgentAdapter (bouton
            // « installer » du dialogue nouvelle session —
            // agents_install.rs, #277).
            "agent_install": true,
            // Idem pour ReqKind::AgentsDoctor (diagnostic « pourquoi
            // indisponible » — agents_doctor.rs, #528 ; `acctl agents
            // doctor`).
            "agents_doctor": true,
            // Idem pour ReqKind::ModelCatalog (variantes modèle
            // hors annonce ACP — catalogue.rs, clés
            // catalogue_cmd/model_override_cmd des profils).
            "model_catalog": true,
            // Idem pour ReqKind::SessionSetSteps (étapes de
            // tâche publiées par l'agent — panneau du client).
            "steps": true,
            // Idem pour ReqKind::RollbackDaemon (rollback vers un
            // binaire mis en cache par les updates, #422).
            "rollback": true,
            // Idem pour les RPC auth guidée (auth_agent_* —
            // re-login claude/codex depuis le client, item #402).
            "auth_agents": true,
            // Idem pour ReqKind::PluginViewToken + la route
            // /plugin/<name>/ (vues plugin en iframe
            // sandboxée — option B).
            "plugin_views": true,
            // Gate capacité : ce démon exige `auth` en 1re ligne du
            // port TCP et sert `token_rotate`. `token_path` = où relire
            // le jeton côté admin (fichier 0600 — jamais renvoyé par
            // RPC). Un vieux démon n'a pas ce bloc (pre-auth).
            "auth": {
                "tcp": true,
                "token_path": self.root.join("daemon.token").display().to_string(),
            },
            "host": host,
            // Métriques par connexion vivante (#567) — compteurs
            // outbox/writer (files hi/lo, bytes, âge de tête,
            // production, session souscrite). Additif : les vieux
            // clients ignorent le champ. Borné par construction
            // (connstats::CONN_SNAPSHOT_MAX + budget octets) —
            // {total, omitted, entries} trié par backlog décroissant.
            "conns": connstats::snapshot(&self.conns),
            // Versions de démon conservées par le cache update
            // (agentcontrol-versions/, #422) — la liste des cibles
            // rollback proposées par l'UI ; vide avant le premier
            // update opéré par un démon ≥ cette version.
            "rollback_versions": crate::selfupdate::cached_versions(),
            // État « binaire remplacé, restart en attente » (#432) :
            // null en fonctionnement normal, sinon {installed, running}
            // — le client propose alors le restart (restart_daemon)
            // ou les instructions manuelles, au lieu de laisser chaque
            // update échouer sur « already replaced ».
            "pending_restart": crate::selfupdate::pending_restart(),
            // Idem pour ReqKind::RestartDaemon (restart à la demande —
            // débloque pending_restart sans nouvelle update).
            "restart_daemon": true,
            // Liste exhaustive des méthodes RPC connues (proto::
            // RPC_METHODS, #459) : le client gate chaque feature
            // récente sur la présence de SA méthode — plus jamais
            // d'« unknown variant » visible pour une feature dont le
            // démon est incapable. Additive : les vieux clients
            // ignorent le champ, les vieux démons ne l'ont pas (le
            // client retombe sur les flags booléens par feature).
            "methods": proto::RPC_METHODS,
            // Le replay `subscribe` de ce démon est borné en events ET
            // en octets et annonce ses champs de mesure
            // (replay_events/replay_bytes/replay_after/replay_to) : le
            // client peut charger la fenêtre initiale par replay plutôt
            // que par la cascade events/before_seq (#555). Sans ce flag,
            // un client récent sur un démon plus vieux garde les pages —
            // un subscribe(after_seq=fenêtre) y recevrait un replay non
            // borné en octets avant même que la réponse ne puisse
            // constater l'incapacité.
            "subscribe_replay": true,
        }))
    }

    /// Bloc `"host"` de daemon_status : cpu % (f64 arrondi à 1 décimale
    /// — un arrondi f32 s'élargirait en f64 avec du bruit binaire, cf.
    /// #122), mem used/total Mo, load1 (unix seulement — l'API renvoie
    /// 0 sur Windows) et rss_mb + daemon_cpu du process démon
    /// (distingue charge hôte vs démon). Le `System` persistant rend le delta CPU hôte significatif
    /// entre deux appels ; le poll client (~10 s) dépasse l'intervalle
    /// minimal interne de sysinfo — refresh direct à chaque appel.
    /// rss_mb/daemon_cpu ont leur propre baseline dans procstat.rs.
    fn host_stats(&self) -> Value {
        // Mutex empoisonné (panic d'un précédent appel) : récupérer le
        // guard plutôt que faire paniquer chaque daemon_status — une
        // métrique légèrement stale vaut mieux qu'une conn passée morte.
        let mut sys = self.host_sys.lock().unwrap_or_else(|e| e.into_inner());
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let mut host = json!({
            "cpu": ((sys.global_cpu_usage() as f64) * 10.0).round() / 10.0,
            "mem_used_mb": sys.used_memory() / 1_048_576,
            "mem_total_mb": sys.total_memory() / 1_048_576,
        });
        #[cfg(unix)]
        {
            let load = sysinfo::System::load_average();
            host["load1"] = json!((load.one * 100.0).round() / 100.0);
        }
        // rss_mb + daemon_cpu : sous Linux, lecture directe de
        // /proc/self (stat + status) — sysinfo liste tout /proc et
        // recurse dans task/ même avec ProcessesToUpdate::Some
        // (~25 ms/sonde, docs/internal/perf-analysis.md C6). Fallback sysinfo sur les
        // autres plateformes ou si /proc est illisible.
        #[cfg(target_os = "linux")]
        let self_proc = crate::procstat::self_stats();
        #[cfg(not(target_os = "linux"))]
        let self_proc: Option<(u64, f64)> = None;
        match self_proc {
            Some((rss_mb, daemon_cpu)) => {
                host["rss_mb"] = json!(rss_mb);
                host["daemon_cpu"] = json!(daemon_cpu);
            }
            None => {
                if let Ok(pid) = sysinfo::get_current_pid() {
                    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
                    if let Some(p) = sys.process(pid) {
                        host["rss_mb"] = json!(p.memory() / 1_048_576);
                        // CPU % du process démon — delta entre deux
                        // refresh du `System` persistant (le poll
                        // client ~10 s dépasse l'intervalle minimal) ;
                        // premier appel ≈ 0.
                        host["daemon_cpu"] = json!(((p.cpu_usage() as f64) * 10.0).round() / 10.0);
                    }
                }
            }
        }
        host
    }
    /// `UpdateDaemon` : télécharge la release demandée et remplace le
    /// binaire courant — le démon sort ensuite sous son superviseur
    /// (cf. selfupdate). Bloquant (https + IO) → `spawn_blocking`.
    /// Quand un restart est armé, `deferred_exit` attend la fin de la
    /// passe `kill_all_session_trees` avant `process::exit` — sinon
    /// les arbres d'agents fuiraient en orphelins (#546).
    pub(super) async fn h_update_daemon(self: &Arc<Self>, version: String) -> Result<Value> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let res =
            tokio::task::spawn_blocking(move || crate::selfupdate::self_update(&version, Some(rx)))
                .await
                .context("self-update task")??;
        self.arm_pre_exit_cleanup(tx, &res);
        Ok(res)
    }

    /// `RestartDaemon` (#432) : redémarrage à la demande — même issue
    /// que la fin d'update (superviseur ou restarter détaché), sans
    /// swap. Débloque l'état `pending_restart` ; restart aussi un
    /// démon sain. Bloquant léger (spawn helper) → spawn_blocking par
    /// symétrie avec update/rollback.
    pub(super) async fn h_restart_daemon(self: &Arc<Self>) -> Result<Value> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let res = tokio::task::spawn_blocking(move || crate::selfupdate::restart_now(Some(rx)))
            .await
            .context("daemon restart task")??;
        self.arm_pre_exit_cleanup(tx, &res);
        Ok(res)
    }

    /// `RollbackDaemon` (#422) : retour à un binaire mis en cache par
    /// les updates précédentes — zéro réseau, même issue que
    /// `update_daemon` (sortie supervisée / restarter détaché).
    /// Bloquant (IO) → `spawn_blocking`.
    pub(super) async fn h_rollback_daemon(
        self: &Arc<Self>,
        version: Option<String>,
    ) -> Result<Value> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let res = tokio::task::spawn_blocking(move || {
            crate::selfupdate::rollback(version.as_deref().unwrap_or(""), Some(rx))
        })
        .await
        .context("rollback task")??;
        self.arm_pre_exit_cleanup(tx, &res);
        Ok(res)
    }

    /// Si la réponse annonce un restart (`restarting:true`), lance en
    /// tâche de fond la passe de kill d'arbres des sessions puis
    /// signale `tx` — `deferred_exit` (endormi 400 ms pour laisser
    /// partir la réponse RPC) n'appelle `process::exit` qu'après la
    /// réception, bornée à 30 s. Sans restart armé, `tx` est droppé
    /// ici et rien ne se passe : le démon continue de vivre.
    fn arm_pre_exit_cleanup(self: &Arc<Self>, tx: std::sync::mpsc::Sender<()>, res: &Value) {
        if res["restarting"] != true {
            return;
        }
        let daemon = self.clone();
        tokio::spawn(async move {
            daemon.kill_all_session_trees().await;
            // send ou drop : deferred_exit ne distingue pas — dans
            // les deux cas l'exit procède (panic de la task incluse).
            let _ = tx.send(());
        });
    }

    /// `TokenRotate` (`acctl token rotate`) : régénère `daemon.token`
    /// (écriture atomique, 0600) puis diffuse la nouvelle valeur —
    /// `changed()` dans chaque conn TCP révoque les conns ouvertes :
    /// ré-authentification exigée au reconnect. Le jeton n'est JAMAIS
    /// renvoyé par RPC — l'admin le relit dans le fichier.
    /// `send_replace` (pas `send`) : un send() sans receivers échouerait
    /// en silence si aucune conn TCP n'était ouverte à cet instant.
    /// La diffusion est différée ~150 ms : un rotate émis DEPUIS une
    /// conn TCP a sa réponse encore en vol (dispatch spawné) — la
    /// révocation laisse d'abord sortir l'outbox (drain dans
    /// serve_conn), sinon le client perdrait sa propre réponse.
    pub(super) async fn h_token_rotate(self: &Arc<Self>) -> Result<Value> {
        let root = self.root.clone();
        let t = tokio::task::spawn_blocking(move || crate::regen_token(&root, "daemon.token"))
            .await
            .context("token rotate task")??;
        // Distinct du boot : une rotation invalide les jetons déjà
        // présentés — les « auth required » clients qui suivent sont
        // corrélables à cette ligne dans le journal.
        tracing::warn!("daemon.token rotated — open TCP conns must re-auth");
        let tx = self.tcp_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            tx.send_replace(std::sync::Arc::from(t.as_str()));
        });
        Ok(json!({ "rotated": true }))
    }
    /// Budget octets de la liste pour les clients proto ≥ FRAME_CAP :
    /// sous MAX_FRAME_BYTES avec l'enveloppe de réponse (même marge
    /// que h_list_sessions, #429).
    const AGENTS_BUDGET: usize = 60 * 1024;

    pub(super) async fn h_list_agents(self: &Arc<Self>, proto: Option<u32>) -> Result<Value> {
        // Hot-reload : les profils ajoutés à config.toml après
        // le boot sont listés (et spawnables) sans restart.
        self.reload_agent_profiles().await;
        let mut list: Vec<Value> = self
            .agents
            .read()
            .await
            .iter()
            .map(|(k, a)| {
                let available = profile_available(a);
                json!({
                    "id": k,
                    "name": a.name,
                    // argv effectivement retenu (premier
                    // candidat résolu, sinon le premier).
                    "command": effective_command(&a.commands),
                    // Toutes les commandes candidates, dans
                    // l'ordre d'essai (fallbacks).
                    "commands": a.commands,
                    "via": a.via.as_str(),
                    "available": available,
                    // Pourquoi indisponible : binaire(s)
                    // cherché(s) + hint d'install — affiché
                    // dans le dialogue nouvelle session.
                    "unavailable": (!available).then(|| unavailable_info(k, a)),
                    // Capacités moissonnées pour le profil
                    // (agent_caps.json — modes/models/config
                    // annoncés par les sessions passées et les
                    // probes). null tant que rien n'a été
                    // annoncé → le client garde la saisie libre.
                    "caps": self.caps.get(k),
                    // Modèles sélectionnables hors annonce ACP
                    // du profil ([agents.<id>.extra_models] ou
                    // registre auto — ex. opus de claude) :
                    // le client les fusionne à caps.models
                    // dans la vue des capacités.
                    "extra_models": a.extra_models,
                    // Hint « catalogue complet » (#305) : profil
                    // déclaré pinant un adaptateur autre que celui
                    // du registre alors que l'adaptateur préféré est
                    // installé (ex. claude-code-acp vs acp-claude).
                    // null sinon — additif, les vieux clients
                    // l'ignorent.
                    "hint": crate::server::agents_auto::catalogue_hint(
                        k,
                        a,
                        &command_available,
                    ),
                    // Santé auth (item #402) : dernier statut sondé
                    // `{state:"ok"|"expired"|"unknown", checked_at}`
                    // ou null tant que rien n'a été sondé — badge
                    // « auth expirée » du client. Le refresh tourne
                    // en tâche de fond (auth_status_refresh), jamais
                    // dans ce chemin de lecture.
                    "auth": self.auth_status_json(k),
                })
            })
            .collect();
        // `caps` = la partie variable et explosive de la réponse
        // (catalogue modèles par profil — #505 : la frame unique a
        // dépassé le cap et cassé le chargement des agents).
        // proto ≥ CLIENT_PROTO_AGENT_CAPS : retiré d'office, le client
        // le récupère via `agent_caps` par profil. proto ≥ FRAME_CAP
        // en dessous : conservé tant que la frame tient ; au-delà,
        // retiré — le client retombe sur la saisie libre (création de
        // session possible) plutôt que sur l'erreur « response too
        // large » qui vidait le sélecteur d'agents. proto legacy
        // (< FRAME_CAP, plafond 8 Mio) : forme complète inchangée.
        let level = proto.unwrap_or(0);
        let strip_caps = |list: &mut Vec<Value>| {
            for v in list.iter_mut() {
                if let Some(o) = v.as_object_mut() {
                    o.remove("caps");
                }
            }
        };
        let fits = |list: &[Value]| {
            serde_json::to_string(list)
                .map(|s| s.len() <= Self::AGENTS_BUDGET)
                .unwrap_or(false)
        };
        if level >= proto::CLIENT_PROTO_AGENT_CAPS {
            strip_caps(&mut list);
        } else if level >= proto::CLIENT_PROTO_FRAME_CAP && !fits(&list) {
            strip_caps(&mut list);
            anyhow::ensure!(
                fits(&list),
                "list_agents too large even without caps — update the client"
            );
        }
        // Sonde les statuts auth périmés en tâche de fond — la
        // prochaine lecture de list_agents verra le badge.
        self.auth_status_refresh();
        Ok(json!(list))
    }

    /// `AgentCaps` : {"agent", "caps"} — capacités détaillées d'UN
    /// profil (modes/models/config_options moissonnés, agent_caps.json),
    /// servies à la demande pour les clients proto ≥
    /// CLIENT_PROTO_AGENT_CAPS (#505). `caps` null = rien d'annoncé —
    /// le client garde la saisie libre. Profil inconnu → erreur franche
    /// (un agent retiré de la config ne doit pas répondre ses caps
    /// fantômes), comme model_catalog.
    pub(super) async fn h_agent_caps(self: &Arc<Self>, agent: String) -> Result<Value> {
        self.agent_profile(&agent)
            .await
            .ok_or_else(|| anyhow::anyhow!("unknown agent: {agent}"))?;
        let caps = self.caps.get(&agent);
        Ok(bound_agent_caps(json!({ "agent": agent, "caps": caps })))
    }

    /// `ModelCosts` : {"models": {<id>: {label, detail}}} — map vide
    /// quand le profil n'a pas de source de coût (provider inconnu,
    /// sonde en échec). La sonde tourne hors du chemin async.
    /// Proto ≥ CLIENT_PROTO_COMPONENTS : réponse paginée
    /// {models, next_offset, total} — un catalogue large (1000+
    /// modèles, ~200 Ko) dépassait le cap de frame (#429) ; les
    /// anciens proto gardent la map complète (plafond legacy).
    pub(super) async fn h_model_costs(
        self: &Arc<Self>,
        agent: String,
        offset: Option<u64>,
        limit: Option<u32>,
        proto: Option<u32>,
    ) -> Result<Value> {
        let command = self
            .agent_profile(&agent)
            .await
            .map(|p| effective_command(&p.commands).to_vec())
            .ok_or_else(|| anyhow::anyhow!("unknown agent: {agent}"))?;
        let costs = self.model_costs.get(&agent, &command).await;
        if proto.unwrap_or(0) < proto::CLIENT_PROTO_COMPONENTS {
            return Ok(json!({ "models": costs }));
        }
        Ok(crate::costs::page_costs(&costs, offset, limit))
    }

    /// `RefreshAgentCaps` : sonde les capacités d'un profil par un
    /// spawn jetable (session/new dans un cwd scratch, drain bref des
    /// notifications, kill — caps::probe), remplace l'instantané du
    /// cache et le ré-applique aux sessions du profil (listes fraîches
    /// sélectionnables sans recréer la session ; la valeur courante de
    /// chaque session est conservée). Cher (un spawn d'agent complet) :
    /// sérialisé par `probe_lock`, réservé à une action explicite.
    pub(super) async fn h_refresh_agent_caps(self: &Arc<Self>, agent: String) -> Result<Value> {
        let (caps, touched) = self.probe_agent_caps(&agent).await?;
        // Même borne qu'agent_caps (#505 revue) : `caps` est aussi
        // non borné ici — un profil géant produirait la même frame
        // > cap, et le client raterait son reload() sur l'erreur.
        Ok(bound_agent_caps(json!({
            "agent": agent,
            "caps": caps,
            "sessions": touched,
        })))
    }

    /// Sonde les capacités d'un profil et les applique : spawn jetable
    /// (session/new dans un cwd scratch, drain bref des notifications,
    /// kill — caps::probe), remplacement de l'instantané du cache et
    /// ré-application aux sessions du profil (listes fraîches
    /// sélectionnables sans recréer la session ; la valeur courante de
    /// chaque session est conservée). Partagé entre le RPC explicite
    /// `refresh_agent_caps` et le sweep périodique de fraîcheur
    /// (`caps_sweep_boot`, item #268). Sérialisé par `probe_lock` —
    /// un spawn d'agent complet à la fois, jamais en boucle.
    pub(crate) async fn probe_agent_caps(
        self: &Arc<Self>,
        agent: &str,
    ) -> Result<(proto::AgentCaps, Vec<String>)> {
        let profile = self
            .agent_profile(agent)
            .await
            .with_context(|| format!("unknown agent: {agent}"))?;
        if !profile_available(&profile) {
            anyhow::bail!(
                "agent command not found: {}",
                searched_commands(&profile).join(", ")
            )
        }
        let _permit = self.caps.probe_lock().lock().await;
        let cwd = self.root.join("probe");
        std::fs::create_dir_all(&cwd).context("probe cwd")?;
        let caps = crate::caps::probe(&profile, &cwd).await?;
        self.caps.set(agent, caps.clone());
        // Ré-application aux sessions du profil — meta + push
        // ConfigOptions aux clients abonnés. Les extra_models du
        // profil rejoignent available_models (fusion handshake).
        let extra_models: Vec<String> = profile
            .extra_models
            .iter()
            .map(|e| e.value.clone())
            .collect();
        let sessions = self.sessions.read().await;
        let mut touched = Vec::new();
        for s in sessions.values() {
            if s.meta_snapshot().agent != agent {
                continue;
            }
            if s.apply_caps(&caps, &extra_models) {
                touched.push(s.meta_snapshot().id);
            }
        }
        Ok((caps, touched))
    }

    /// `DaemonLogTail{file?, offset?, limit?}` — tail incrémental du
    /// journal du démon pour le panneau logs live : {file, offset,
    /// data, size}. `incremental` seulement si le fichier renvoyé est
    /// toujours le courant ET que l'offset tient dans sa taille —
    /// rotation jour ou troncature → dernière page du fichier courant.
    /// Borné (défaut et cap 24 Kio) et en spawn_blocking : le poll
    /// client tourne toutes les ~1,5 s sans gêner la boucle async.
    /// Le cap est en OCTETS DE TEXTE : l'échappement JSON des `"`/`\`
    /// double la taille — 24 Kio reste sous `proto::MAX_FRAME_BYTES`
    /// (#415 ; l'ancien cap 256 Kio produisait des frames >300 Kio).
    pub(super) async fn h_daemon_log_tail(
        self: &Arc<Self>,
        file: Option<String>,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<Value> {
        let root = self.root.clone();
        let limit = limit.unwrap_or(24 * 1024).clamp(4 * 1024, 24 * 1024);
        tokio::task::spawn_blocking(move || {
            let Some((name, path)) = crate::logging::current_log_file(&root) else {
                return json!({ "file": "", "offset": 0, "data": "", "size": 0 });
            };
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let incremental = file.as_deref() == Some(name.as_str());
            let (data, new_off) = crate::logging::tail_slice(&path, incremental, offset, limit);
            json!({
                "file": name,
                "offset": new_off,
                "data": data,
                "size": size,
            })
        })
        .await
        .context("daemon_log_tail task")
    }

    /// `ModelCatalog` : {"models": [{value, label}]} — liste vide quand
    /// le profil n'a pas de `catalogue_cmd` ou si la sonde échoue.
    /// Proto ≥ CLIENT_PROTO_COMPONENTS_LITE : réponse paginée
    /// {models, next_offset, total} — un catalogue large (1000+
    /// modèles) dépassait le cap de frame (#465) ; les proto plus
    /// anciens gardent la liste complète (plafond legacy).
    pub(super) async fn h_model_catalog(
        self: &Arc<Self>,
        agent: String,
        offset: Option<u64>,
        limit: Option<u32>,
        proto: Option<u32>,
    ) -> Result<Value> {
        let profile = self
            .agent_profile(&agent)
            .await
            .ok_or_else(|| anyhow::anyhow!("unknown agent: {agent}"))?;
        // Les deux clés sont requises pour qu'une valeur catalogue soit
        // applicable — servir le catalogue sans model_override_cmd
        // proposerait des options vouées à l'échec côté ACP.
        let mut models = if profile.catalogue_cmd.is_some() && profile.model_override_cmd.is_some()
        {
            self.catalogues
                .get(&agent, profile.catalogue_cmd.as_deref())
                .await
        } else {
            Vec::new()
        };
        // Modèles « extra » du profil (ex. Fable de claude-code-acp,
        // hors annonce ACP) : proposés même sans catalogue_cmd —
        // session/set_model les accepte tels quels, pas besoin du
        // side-channel model_override_cmd.
        {
            let known: std::collections::HashSet<String> =
                models.iter().map(|m| m.value.clone()).collect();
            for e in &profile.extra_models {
                if !known.contains(&e.value) {
                    models.push(crate::catalogue::CatalogEntry {
                        value: e.value.clone(),
                        label: if e.label.is_empty() {
                            e.value.clone()
                        } else {
                            e.label.clone()
                        },
                    });
                }
            }
        }
        if proto.unwrap_or(0) >= proto::CLIENT_PROTO_COMPONENTS_LITE {
            return Ok(crate::catalogue::page_catalog(&models, offset, limit));
        }
        Ok(json!({ "models": models }))
    }
}

/// Retire récursivement les clés `description` — texte d'affichage
/// seul, le plus volumineux d'un `AgentCaps` (catalogue modèles).
fn strip_caps_descriptions(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("description");
            for x in o.values_mut() {
                strip_caps_descriptions(x);
            }
        }
        Value::Array(a) => {
            for x in a.iter_mut() {
                strip_caps_descriptions(x);
            }
        }
        _ => {}
    }
}

/// Borne OCTETS de la réponse `agent_caps` (#505 revue) : `caps` est
/// variable et non borné à la source — un seul profil (catalogue
/// modèles + descriptions longues) peut dépasser le cap de frame et
/// reproduire la panne #505 sur la RPC unitaire. Dégradation explicite
/// en retraits successifs, marqueur `caps_bounded` : descriptions
/// (affichage seul) → entrées des plus gros tableaux
/// modes/models/config_options (les `value`/ids restent intacts) →
/// `fit_json_budget` en dernier recours ; `caps` null si même le
/// plancher déborde — une frame rejetée par le cap serait pire qu'un
/// caps dégradé signalé.
fn bound_agent_caps(mut resp: Value) -> Value {
    const BUDGET: usize = 60 * 1024;
    let fits = |v: &Value| {
        serde_json::to_string(v)
            .map(|s| s.len() <= BUDGET)
            .unwrap_or(false)
    };
    if fits(&resp) {
        return resp;
    }
    resp["caps_bounded"] = json!(true);
    if let Some(caps) = resp.get_mut("caps") {
        if caps.is_object() {
            strip_caps_descriptions(caps);
        }
    }
    if fits(&resp) {
        return resp;
    }
    // Retraits successifs : on dépile l'entrée de queue du plus gros
    // des trois catalogues tant que la frame déborde.
    loop {
        let biggest = resp
            .get("caps")
            .and_then(|c| {
                ["modes", "models", "config_options"]
                    .iter()
                    .filter_map(|k| c.get(*k).and_then(Value::as_array).map(|a| (*k, a.len())))
                    .filter(|(_, n)| *n > 0)
                    .max_by_key(|(_, n)| *n)
            })
            .map(|(k, _)| k);
        let Some(key) = biggest else { break };
        if let Some(a) = resp
            .get_mut("caps")
            .and_then(|c| c.get_mut(key))
            .and_then(Value::as_array_mut)
        {
            // Par paquets (~1/16 du catalogue) : chaque itération
            // re-sérialise la réponse — une entrée à la fois serait
            // quadratique sur un caps géant (#505 revue).
            let batch = (a.len() / 16).max(1);
            for _ in 0..batch.min(a.len()) {
                a.pop();
            }
        }
        if fits(&resp) {
            return resp;
        }
    }
    // Dernier recours : troncature de chaînes par budgets décroissants
    // (peut rogner des valeurs — niveau plancher), caps null sinon.
    let fitted = resp
        .get("caps")
        .and_then(|c| crate::jsonutil::fit_json_budget(c, BUDGET, &[]));
    resp["caps"] = fitted.unwrap_or(Value::Null);
    resp
}

/// `argv[0]` des commandes candidates d'un profil, dans l'ordre
/// d'essai — liste vide si une commande est sans argv.
pub(crate) fn searched_commands(p: &AgentProfile) -> Vec<String> {
    p.commands
        .iter()
        .filter_map(|c| c.first().cloned())
        .collect()
}

/// Vrai si au moins une commande candidate du profil a un argv[0]
/// résolvable sur le PATH — `available` de list_agents.
pub(crate) fn profile_available(p: &AgentProfile) -> bool {
    p.commands
        .iter()
        .any(|c| c.first().map(|b| command_available(b)).unwrap_or(false))
}

/// Commande effective d'un profil : la première candidate dont argv[0]
/// résout (spawn et `available` voient le même binaire) ; aucune ne
/// résout → la première (le spawn échouera en ENOENT explicite, comme
/// avant les fallbacks). Liste vide → slice vide.
pub(crate) fn effective_command(commands: &[Vec<String>]) -> &[String] {
    effective_command_if(commands, command_available)
}

/// `effective_command` avec prédicat injectable (tests).
fn effective_command_if(commands: &[Vec<String>], resolves: impl Fn(&str) -> bool) -> &[String] {
    commands
        .iter()
        .find(|c| c.first().map(|b| resolves(b)).unwrap_or(false))
        .or_else(|| commands.first())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Diagnostic « pourquoi indisponible » de list_agents : les argv[0]
/// recherchés, la raison structurée (`cli_missing` /
/// `adapter_missing` / `command_missing` — item #528 : « codex CLI
/// trouvé mais adaptateur ACP absent » n'est plus un « non installé »
/// sec), les binaires `detect` du registre qui ont résolu, la commande
/// d'installation exacte quand le registre en connaît une, et un hint
/// d'install (registre d'abord, PATH générique sinon).
fn unavailable_info(id: &str, p: &AgentProfile) -> Value {
    unavailable_info_if(id, p, &command_available)
}

/// `unavailable_info` avec prédicat injectable (tests) — partagé avec
/// `agents doctor` (agents_doctor.rs) qui passe des résolutions live.
pub(crate) fn unavailable_info_if(
    id: &str,
    p: &AgentProfile,
    resolves: &dyn Fn(&str) -> bool,
) -> Value {
    let searched: Vec<String> = searched_commands(p);
    let reason = crate::server::agents_auto::unavailable_reason(id, p, resolves);
    let detected = crate::server::agents_auto::detected_tools(id, resolves);
    let install_cmds = crate::server::agents_auto::install_cmds_for(id);
    let hint = crate::server::agents_auto::install_hint_for(id)
        .map(str::to_string)
        .unwrap_or_else(|| {
            "check that the command is installed and reachable on the \
             daemon PATH (~/.local/bin, npm-global, nvm, mise…)"
                .to_string()
        });
    json!({
        "searched": searched,
        "reason": reason,
        // Outils « detect » du registre résolus (ex. ["codex"]) —
        // présent quand reason == "adapter_missing" : le CLI est là,
        // c'est l'adaptateur ACP qui manque.
        "detected": detected,
        "hint": hint,
        // Vrai quand le registre connaît une commande d'installation
        // pour cet id → le client propose le bouton « installer »
        // (install_agent_adapter, #277). Additif : absent = false.
        "installable": install_cmds.is_some(),
        // Vrai quand l'install registre répare CE profil (commande
        // canonique du spec parmi les siennes — #528 review) : le
        // client ne propose « installer » que là, pas pour une
        // commande custom cassée que npm i -g ne répare pas.
        "install_fixes": crate::server::agents_auto::install_fixes(id, p),
        // Commande d'installation exacte (première candidate) —
        // « npm i -g @agentclientprotocol/codex-acp ». Additif.
        "install_cmd": crate::server::agents_auto::install_cmd_for(id),
    })
}

/// `argv[0]` d'un profil agent résolvable : binaire sur le PATH du démon
/// (tel qu'assuré par ensure_agent_path) ou chemin absolu existant.
/// Réutilisé par la détection « installed » du catalogue composants.
pub(crate) fn command_available(cmd: &str) -> bool {
    command_path(cmd).is_some()
}

/// `command_path` SANS le cache TTL — diagnostic `agents doctor`
/// (item #528) : la vérité du moment de l'appel, pas l'instantané
/// 10 s. Réservé aux sondes explicites (un scan PATH par binaire —
/// trop coûteux pour list_agents/daemon_status).
pub(crate) fn command_path_live(cmd: &str) -> Option<std::path::PathBuf> {
    command_path_in(cmd, &search_dirs())
}

/// Dossiers fouillés par `command_path`, dans l'ordre — exposés par
/// `agents doctor` pour montrer exactement où le démon cherche
/// (cas « installé ailleurs que les dossiers usuels »).
pub(crate) fn command_search_dirs() -> Vec<PathBuf> {
    search_dirs()
}

/// TTL du cache de `command_path` : chaque `list_agents` (et chaque
/// `daemon_status`, `agent_profile`, auto-discovery) re-sonde la
/// disponibilité de chaque binaire — un `stat` par dossier PATH par
/// candidat, plus le `read_dir` de `nvm_node_bin` — des centaines de
/// syscalls bloquants sur le runtime async à chaque appel, et
/// `daemon_status` est pollé en continu par les clients. 10 s : un
/// binaire installé après le boot devient `available` au plus 10 s
/// plus tard — très en dessous de la cadence de re-scan des profils
/// (60 s) et invisible à l'échelle d'un spawn.
const CMD_PATH_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Cache court `argv[0] → résolution` partagé par tous les appelants
/// de `command_path` (`available`, `effective_command`,
/// auto-discovery, spawn). Les misses (binaire absent) sont cachés
/// aussi — ce sont eux qui coûtent le plus : le scan balaaye tous
/// les dossiers. Borné par la variété des argv[0] vus (~dizaines).
type CmdPathCache = std::sync::Mutex<HashMap<String, (std::time::Instant, Option<PathBuf>)>>;

fn cmd_path_cache() -> &'static CmdPathCache {
    static CACHE: std::sync::OnceLock<CmdPathCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Résout `argv[0]` en chemin concret : absolu existant+exécutable, ou
/// premier hit sur le PATH effectif du démon — `agent_path_dirs()`
/// (dossiers usuels injectés par `ensure_agent_path` au boot) puis le
/// PATH process. La recherche refait ses stats à chaque appel : un
/// binaire installé APRÈS le démarrage dans l'un de ces dossiers est
/// `available` sans restart (borné par `CMD_PATH_TTL`). `None` =
/// introuvable — `available:false` côté list_agents. Le chemin absolu
/// retourné lève l'ambiguïté d'un nom générique (`agent` peut désigner
/// autre chose selon la machine).
pub(crate) fn command_path(cmd: &str) -> Option<std::path::PathBuf> {
    {
        let cache = cmd_path_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, hit)) = cache.get(cmd) {
            if at.elapsed() < CMD_PATH_TTL {
                return hit.clone();
            }
        }
    }
    let resolved = command_path_in(cmd, &search_dirs());
    cmd_path_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            cmd.to_string(),
            (std::time::Instant::now(), resolved.clone()),
        );
    resolved
}

/// Vide le cache `command_path` — après une install d'adaptateur
/// réussie et avant `agents doctor` : la prochaine sonde re-scanne
/// le PATH live au lieu de servir un miss vieux de <10 s (un
/// `npm i -g` vient d'atterrir — review #592).
pub(crate) fn command_path_flush() {
    cmd_path_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Dossiers fouillés par `command_path`, dans l'ordre : `agent_path_dirs()`
/// (injectés en tête du PATH par `ensure_agent_path`) puis le PATH process.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = agent_path_dirs();
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    dirs
}

/// Résout `cmd` contre `dirs` : chemin absolu ou relatif-with-séparateur
/// (`./agent`, `bin/x`) = littéral exécutable, sinon premier
/// `dirs/<cmd>` exécutable. `dirs` explicite pour les tests (pas de
/// mutation d'env process-wide).
fn command_path_in(cmd: &str, dirs: &[PathBuf]) -> Option<std::path::PathBuf> {
    let p = PathBuf::from(cmd);
    if p.is_absolute() || cmd.contains('/') || cmd.contains('\\') {
        return is_executable(&p).then_some(p);
    }
    dirs.iter().map(|d| d.join(cmd)).find(|c| is_executable(c))
}

/// Dossiers « agents » injectés en tête du PATH du démon au boot par
/// `ensure_agent_path` (main.rs) — et fouillés à chaud par
/// `command_path` : la liste est LE contrat partagé entre détection
/// (`available`) et spawn (le PATH process les contient déjà, donc
/// `Command::new` retrouve le même binaire). Couvre les installs hors
/// PATH systemd minimal : ~/.local/bin, npm-global, shims mise, cargo,
/// nvm, /usr/local/bin et homebrew (mac).
pub(crate) fn agent_path_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    [
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from)),
        home.as_ref().map(|h| h.join(".local/bin")),
        // $NVM_BIN (version active) prioritaire sur le repli
        // « dernier ~/.nvm/versions/node/*/bin ».
        std::env::var_os("NVM_BIN").map(PathBuf::from),
        // Agents npm-globaux (codex-acp, claude-code-acp…) : shebang
        // `#!/usr/bin/env node`, or nvm n'est pas sur le PATH systemd.
        nvm_node_bin(home.as_ref()),
        home.as_ref().map(|h| h.join(".npm-global/bin")),
        home.as_ref().map(|h| h.join(".local/share/mise/shims")),
        home.as_ref().map(|h| h.join(".cargo/bin")),
        Some(PathBuf::from("/usr/local/bin")),
        // macOS : installs hors /usr/local (Apple Silicon = /opt/homebrew).
        Some(PathBuf::from("/opt/homebrew/bin")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// `~/.nvm/versions/node/<version max>/bin` — repli quand $NVM_BIN est absent.
fn nvm_node_bin(home: Option<&PathBuf>) -> Option<PathBuf> {
    let versions = home?.join(".nvm/versions/node");
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for e in std::fs::read_dir(versions).ok()?.flatten() {
        let bin = e.path().join("bin");
        if !bin.is_dir() {
            continue;
        }
        let ver: Vec<u64> = e
            .file_name()
            .to_string_lossy()
            .trim_start_matches('v')
            .split('.')
            .map(|s| s.parse().unwrap_or(0))
            .collect();
        if best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, bin));
        }
    }
    best.map(|(_, p)| p)
}

fn is_executable(p: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un binaire posé dans un dossier « agent » est résolu par
    /// `command_path_in` — la recherche à chaud (dirs explicites, pas
    /// le PATH process figé) voit les installs post-boot.
    #[cfg(unix)]
    #[test]
    fn command_path_trouve_les_installs_post_boot() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!(
            "ac-cmdpath-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bin_dir = home.join(".local/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("ac-test-agent-xyz");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let found = command_path_in("ac-test-agent-xyz", std::slice::from_ref(&bin_dir));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(found.as_deref(), Some(bin.as_path()));
    }

    /// Fallbacks : le premier candidat dont argv[0] « résout » gagne ;
    /// aucun → le premier (spawn → ENOENT explicite) ; liste vide → vide.
    #[test]
    fn effective_command_ordre_des_fallbacks() {
        let cmds = vec![
            vec!["absent-1".to_string()],
            vec!["present".to_string(), "acp".to_string()],
            vec!["aussi-present".to_string()],
        ];
        let eff = effective_command_if(&cmds, |b| b == "present" || b == "aussi-present");
        assert_eq!(eff, ["present", "acp"]);
        // Rien ne résout → le premier candidat.
        let eff = effective_command_if(&cmds, |_| false);
        assert_eq!(eff, ["absent-1"]);
        // Liste vide → slice vide (pas de panic).
        assert!(effective_command_if(&[], |_| true).is_empty());
    }

    /// `profile_available` : vrai dès qu'UNE candidate résout.
    #[test]
    fn profile_available_une_candidate_suffit() {
        let mut p = crate::server::AgentProfile {
            name: "t".into(),
            commands: vec![vec!["nope".into()], vec!["nope2".into()]],
            via: crate::server::AgentVia::Auto,
            env: HashMap::new(),
            compact: Default::default(),
            max_instances: super::DEFAULT_MAX_INSTANCES,
            catalogue_cmd: None,
            model_override_cmd: None,
            extra_models: vec![],
            advisor_models: vec![],
            provision_skills: true,
        };
        assert!(!profile_available(&p));
        p.commands[1] = vec!["sh".into()]; // /bin/sh ou /usr/bin/sh sur PATH
        assert!(profile_available(&p));
    }

    /// argv[0] avec séparateur = chemin relatif littéral, jamais cherché
    /// dans les dossiers agents : `./agent` ne doit PAS se résoudre
    /// vers `dir/agent` même si `dir` est dans les dossiers fouillés.
    #[cfg(unix)]
    #[test]
    fn command_path_relatif_litteral() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ac-cmdpath-rel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ac-rel-agent-xyz");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Le cwd du test ne contient pas `./ac-rel-agent-xyz` : le
        // littéral relatif ne résout rien — et les dossiers ne sont
        // pas fouillés pour un argv[0] à séparateur.
        let found = command_path_in("./ac-rel-agent-xyz", std::slice::from_ref(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found.is_none());
    }

    /// #528 : `unavailable` distingue « CLI absent » de « CLI trouvé,
    /// adaptateur ACP manquant » — le cas codex (detect=["codex"],
    /// commands=["codex-acp"]) avec la commande d'install exacte.
    #[test]
    fn unavailable_info_distingue_cli_et_adaptateur() {
        let p = crate::server::AgentProfile {
            name: "Codex CLI".into(),
            commands: vec![vec!["codex-acp".into()]],
            via: crate::server::AgentVia::Auto,
            env: HashMap::new(),
            compact: Default::default(),
            max_instances: super::DEFAULT_MAX_INSTANCES,
            catalogue_cmd: None,
            model_override_cmd: None,
            extra_models: vec![],
            advisor_models: vec![],
            provision_skills: true,
        };
        // codex présent, codex-acp absent → adapter_missing + detected
        // + install_cmd exact + install_fixes (commande canonique).
        let v = unavailable_info_if("codex", &p, &|b| b == "codex");
        assert_eq!(v["reason"], "adapter_missing");
        assert_eq!(v["detected"], serde_json::json!(["codex"]));
        assert_eq!(v["installable"], true);
        assert_eq!(v["install_fixes"], true);
        assert_eq!(v["install_cmd"], "npm i -g @agentclientprotocol/codex-acp");
        assert_eq!(v["searched"], serde_json::json!(["codex-acp"]));
        // Rien du tout → cli_missing.
        let v = unavailable_info_if("codex", &p, &|_| false);
        assert_eq!(v["reason"], "cli_missing");
        assert_eq!(v["detected"], serde_json::json!([]));
        // Id hors registre → command_missing, pas d'install.
        let v = unavailable_info_if("nope", &p, &|_| false);
        assert_eq!(v["reason"], "command_missing");
        assert_eq!(v["installable"], false);
        assert!(v["install_cmd"].is_null());
        // Adaptateur du registre RÉSOLU mais commande du profil
        // absente (ex. [agents.codex] épinglant un chemin custom
        // cassé) → command_missing, pas adapter_missing (review #592).
        let v = unavailable_info_if("codex", &p, &|b| b == "codex" || b == "codex-acp");
        assert_eq!(v["reason"], "command_missing");
        assert_eq!(v["detected"], serde_json::json!(["codex"]));
        // Profil 100 % custom ([agents.codex] command=["/opt/…"]) :
        // même avec codex présent et codex-acp absent, la raison est
        // command_missing — installer codex-acp ne répare pas
        // l'épinglé → install_fixes false (review #592 r5).
        let custom = crate::server::AgentProfile {
            commands: vec![vec!["/opt/codex-acp-custom".into()]],
            ..p.clone()
        };
        let v = unavailable_info_if("codex", &custom, &|b| b == "codex");
        assert_eq!(v["reason"], "command_missing");
        assert_eq!(v["installable"], true); // le registre sait installer…
        assert_eq!(v["install_fixes"], false); // …mais pas ce profil
        assert_eq!(v["searched"], serde_json::json!(["/opt/codex-acp-custom"]));
        // gemini (detect vide, install = le binaire cherché) : profil
        // canonique → command_missing MAIS install_fixes vrai — le
        // npm i -g @google/gemini-cli pose exactement `gemini`.
        let gemini = crate::server::AgentProfile {
            name: "Gemini CLI".into(),
            commands: vec![vec!["gemini".into(), "--experimental-acp".into()]],
            via: crate::server::AgentVia::Config,
            ..p.clone()
        };
        let v = unavailable_info_if("gemini", &gemini, &|_| false);
        assert_eq!(v["reason"], "command_missing");
        assert_eq!(v["install_fixes"], true);
        // …mais épinglé sur /opt/gemini → install_fixes faux.
        let gemini_custom = crate::server::AgentProfile {
            commands: vec![vec!["/opt/gemini".into()]],
            ..gemini.clone()
        };
        let v = unavailable_info_if("gemini", &gemini_custom, &|_| false);
        assert_eq!(v["install_fixes"], false);
    }

    /// #528 review : `command_path_flush` invalide un miss caché —
    /// un binaire qui apparaît après un probe négatif est vu sans
    /// attendre le TTL (install en un clic, agents doctor).
    #[cfg(unix)]
    #[test]
    fn command_path_flush_efface_le_miss() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ac-flush-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("ac-flush-agent-528");
        // argv[0] absolu = chemin littéral — pas besoin d'un dossier
        // du PATH pour ce test.
        let cmd = bin.display().to_string();
        assert!(command_path(&cmd).is_none()); // miss mis en cache
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Le miss caché est servi pendant le TTL…
        assert!(command_path(&cmd).is_none());
        // …jusqu'au flush : la sonde suivante est live.
        command_path_flush();
        let found = command_path(&cmd);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(found.is_some());
    }
}
