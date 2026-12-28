//! Handlers du cycle de vie des sessions : création/attach/fork/resume,
//! envoi de prompts, file d'attente, historique, configuration, réponses
//! aux demandes de l'agent, cycle de vie (kill/delete/subscribe).

use super::cfg::spawn_args;
use super::*;
use proto::{EventKind, SessionMeta};

use crate::session::SteerOutcome;
use crate::tui;

/// Origine d'une demande de respawn watchdog — détermine la
/// revalidation (`respawn_warranted` vs `dead_respawn_warranted`)
/// et le texte journalisé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RespawnWhy {
    /// Backstop timer : tour ouvert + silence prolongé après
    /// interrupt (#501).
    Timer,
    /// Échec de tour « kill attendu » après cancel watchdog
    /// (adaptateur a soldé le process wedged, #501).
    TurnError,
    /// Backend agent mort signalé par l'adaptateur
    /// (`agent_process_exited`) ou un RPC « process not
    /// running »/« process exited » — adaptateur zombie à
    /// recycler, file conservée (#518).
    DeadBackend,
}

/// Respawn préparé par `respawn_prepare_with_slot` et exécuté par
/// `respawn_run` — synchrone (`respawn_with_slot`) ou détaché
/// (`respawn_launch`, #575). Tous les champs sont capturés APRÈS
/// `mark_spawning` : le snapshot meta du départ ne doit plus être
/// relu (un rebind/kill concurrently aurait déjà invalidé la
/// génération).
struct RespawnJob {
    sid: String,
    s: Arc<Session>,
    /// État persisté avant mark_starting — solde d'un spawn échoué
    /// (settle_failed_respawn) quand plus personne d'autre ne possède
    /// le cycle (#575 review).
    prev_state: String,
    gen0: u64,
    cmd: Vec<String>,
    envs: HashMap<String, String>,
    native: Option<String>,
    skip_replay: bool,
    mcp: Value,
    cfg: crate::session::SpawnCfg,
    hints: crate::session::SpawnHints,
}

impl Daemon {
    /// Liste triée (created_at décroissant) des metas avec l'état « wait »
    /// dérivé — partagée par list_sessions et sa variante paginée : la
    /// pagination ne doit pas changer le contenu, seulement le découp.
    /// L'Arc<Session> accompagne la meta pour que les sérialisations
    /// puissent joindre `last_event_ts` sans re-scanner les sessions non
    /// retournées (la page n'en lit que la tranche servie).
    pub(super) async fn sorted_session_metas(
        self: &Arc<Self>,
    ) -> Result<Vec<(SessionMeta, Arc<Session>)>> {
        let sessions = self.sessions.read().await;
        let mut list: Vec<(SessionMeta, Arc<Session>)> = sessions
            .values()
            .map(|s| (s.meta_snapshot(), s.clone()))
            .collect();
        // Tie-break sur l'id : created_at a une résolution
        // millis — deux sessions de la même ms s'ordonnaient
        // selon l'itération du HashMap, et la pagination
        // (offset) exige un tri déterministe.
        list.sort_by(|(a, _), (b, _)| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        // « wait » dérivé à l'affichage : idle/asleep + waiter
        // ac-wait vivant — la session se parque en attendant le
        // ping du waiter, pas une action utilisateur.
        // meta.state interne reste réel (orchestrateur, retries,
        // file de prompts raisonnent sur l'état vrai — un asleep
        // + waiter compte déjà dans `alive`, #181). Le détail du
        // waiter (âge/nom/timeout, #189) voyage dans `meta.wait`.
        let waiting = super::orch::acwait_live_waiters();
        let now = super::orch::now_secs();
        for (m, _) in &mut list {
            derive_wait_state(m, &waiting, now);
        }
        Ok(list)
    }

    /// Variante historique non paginée — tous les clients actuels
    /// passent par `list_sessions_page` (bornée en octets) ; cet
    /// endpoint ne sert plus que de repli vieux démon. Garde-fou
    /// (#429) pour les clients cap-frame (proto ≥ FRAME_CAP) qui
    /// l'appelleraient quand même : chaque meta est réduite à ses
    /// scalaires si la somme dépasse ~60 Kio, et une liste
    /// pathologique est refusée avec l'endpoint de pagination en
    /// message — jamais une frame > cap.
    pub(super) async fn h_list_sessions(self: &Arc<Self>, proto: Option<u32>) -> Result<Value> {
        // 60 Kio : sous proto::MAX_FRAME_BYTES (64 Kio) avec
        // l'enveloppe de réponse — la bande 44-60 Kio reste en
        // métas complètes (seules les frames vraiment trop grosses
        // dégradent).
        const BUDGET: usize = 60 * 1024;
        let capped = proto.unwrap_or(0) >= proto::CLIENT_PROTO_FRAME_CAP;
        let list = self.sorted_session_metas().await?;
        let metas = list
            .iter()
            .map(|(m, s)| session_meta_json(m, s))
            .collect::<Result<Vec<_>>>()?;
        if !capped {
            return Ok(json!(metas));
        }
        let size = |v: &[Value]| {
            serde_json::to_string(v)
                .map(|s| s.len())
                .unwrap_or(usize::MAX)
        };
        if size(&metas) <= BUDGET {
            return Ok(json!(metas));
        }
        // Dégradation : metas réduites à leurs scalaires (même garde
        // que la page #421) — le catalogue reste sur session_info.
        let minimal = list
            .iter()
            .map(|(m, s)| minimal_session_json(m, s))
            .collect::<Result<Vec<_>>>()?;
        if size(&minimal) <= BUDGET {
            return Ok(json!(minimal));
        }
        anyhow::bail!(
            "list_sessions too large ({} sessions) — use list_sessions_page",
            minimal.len()
        )
    }

    /// Page de list_sessions : une réponse JSON est UNE ligne NDJSON
    /// indivisible — sur un démon à beaucoup de sessions (des dizaines
    /// de Ko), elle monopolise le socket et fait expirer les petits RPC
    /// (sonde incluse). Le client pagine pour laisser les appels légers
    /// s'intercaler entre les pages ; `next_offset` null = fin.
    /// Chaque entrée porte `rev` — la révision servie dont le client a
    /// besoin pour le delta `list_sessions_delta` (#564).
    pub(super) async fn h_list_sessions_page(
        self: &Arc<Self>,
        limit: Option<u32>,
        offset: Option<u64>,
    ) -> Result<Value> {
        const DEFAULT_PAGE: u64 = 25;
        const MAX_PAGE: u64 = 200;
        let limit = limit
            .map(|l| l as u64)
            .unwrap_or(DEFAULT_PAGE)
            .clamp(1, MAX_PAGE);
        let offset = offset.unwrap_or(0);
        let list = self.sorted_session_metas().await?;
        let total = list.len() as u64;
        let start = (offset as usize).min(list.len());
        let mut sessions: Vec<Value> = Vec::new();
        let mut bytes = 0usize;
        let mut end = start;
        while end < list.len() && (sessions.len() as u64) < limit {
            let (m, s) = &list[end];
            let v = session_entry_json(m, s)?;
            let sz = serde_json::to_string(&v)?.len();
            if !sessions.is_empty() && bytes + sz > SESSION_PAGE_BYTES {
                break;
            }
            bytes += sz;
            sessions.push(v);
            end += 1;
        }
        let next = (end < list.len()).then_some(end as u64);
        Ok(json!({
            "sessions": sessions,
            "next_offset": next,
            "total": total,
        }))
    }

    /// Delta de list_sessions (#564) : le client envoie les `rev`
    /// connues (`known` = id → rev de sa dernière liste complète) ; le
    /// démon ne renvoie que les entrées ajoutées/modifiées, les ids
    /// supprimés, et `more` quand la borne octets a tronqué le diff —
    /// le client ré-applique puis re-demande avec son cache à jour
    /// (les `rev` fraîchement reçues sortent du diff suivant) jusqu'à
    /// `more: false`. À état inchangé la réponse tient en ~50 octets
    /// là où la pagination re-téléchargeait la liste entière à chaque
    /// tick sidebar (~10 s). La `rev` est une empreinte du JSON servi
    /// (`session_rev`) — pas de flag dirty à maintenir ; les champs
    /// volatils réels (state, last_event_ts, queue_len, alive,
    /// context_used…) invalident leur session seule, jamais la liste.
    /// `more` garantit la progression : au moins un item du diff
    /// tient toujours dans la borne (removed+sessions partagent le
    /// budget, cf. `sessions_delta_diff`) — jamais de réponse vide
    /// alors que le diff n'est pas vide.
    pub(super) async fn h_list_sessions_delta(
        self: &Arc<Self>,
        known: std::collections::HashMap<String, String>,
    ) -> Result<Value> {
        let list = self.sorted_session_metas().await?;
        let (sessions, removed, more) = sessions_delta_diff(&list, &known, SESSION_DELTA_BYTES)?;
        Ok(json!({
            "sessions": sessions,
            "removed": removed,
            "more": more,
            "total": list.len(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn h_new_session(
        self: &Arc<Self>,
        agent: String,
        cwd: String,
        title: Option<String>,
        model: Option<String>,
        mode: Option<String>,
        prompt: Option<String>,
        origin: Option<String>,
        group: Option<String>,
    ) -> Result<Value> {
        // Profil vide (orch `agent` non résolu, RPC explicite) :
        // erreur explicite plutôt que « unknown agent: » tronqué.
        anyhow::ensure!(
            !agent.trim().is_empty(),
            "no agent profile — declare an [agents.*] profile or \
             install an ACP adapter (orchestrator: set `agent`)"
        );
        // Chaîne vide = « l'agent décide » — des callers passent
        // Some("") (orchestrateur, défauts neutres) : normalisé en
        // None, jamais `--mode ""`/`--model ""` au spawn.
        let model = model.filter(|m| !m.trim().is_empty());
        let mode = mode.filter(|m| !m.trim().is_empty());
        // agent_profile : hot-reload — un profil [agents.*]
        // déclaré après le boot est spawnable sans restart.
        let profile = self
            .agent_profile(&agent)
            .await
            .with_context(|| format!("unknown agent: {agent}"))?;
        let _slot = self.ensure_agent_slot(&agent).await?;
        // `~`/`$VAR` expansés + existence validée ici — sinon le
        // spawn échouait en tâche de fond bien après la réponse.
        let cwd = resolve_cwd(&cwd)?;
        // Provenance externe (service) : forme libre — on normalise
        // juste (ligne unique, taille bornée) pour rester un badge.
        let origin = origin
            .map(|o| o.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|o| !o.is_empty())
            .map(|o| o.chars().take(80).collect::<String>());
        let meta = SessionMeta {
            id: proto::new_id("s"),
            agent: agent.clone(),
            title: title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| default_session_title(prompt.as_deref(), &cwd)),
            cwd,
            reported_cwd: None,
            created_at: proto::now_iso(),
            native_session_id: None,
            mode: mode.clone(),
            model: model.clone(),
            model_source: model.as_ref().map(|_| "announced".to_string()),
            model_override_sid: None,
            supports_load: None,
            available_modes: vec![],
            available_commands: vec![],
            available_models: vec![],
            advisor: None,
            advisor_models: profile.advisor_models.clone(),
            config_options: vec![],
            pending_config: Default::default(),
            desired_config: Default::default(),
            state: "starting".into(),
            // Même normalisation que set_group : blank → None.
            group: group.filter(|g| !g.trim().is_empty()),
            spawned_by: None,
            display_parent: None,
            origin: origin.clone(),
            context_used: None,
            context_size: None,
            consumption: None,
            last_error: None,
            wait: None,
            state_since: Some(proto::now_unix()),
        };
        let dir = Session::create_dir(&self.root, &meta)?;
        let session = Session::open_with(
            dir,
            &self.compact,
            Arc::clone(&self.caps),
            Arc::clone(&self.shutdown),
        )?;
        let sid = meta.id.clone();
        self.watch_prs(&session);
        self.sessions
            .write()
            .await
            .insert(sid.clone(), session.clone());
        // La création par un service est tracée dans le journal —
        // pendant du "session créée par « parent »" de peer_spawn.
        if let Some(o) = &origin {
            session.emit(EventKind::sys(
                "svc_session_created",
                serde_json::json!({ "origin": o }),
                format!("session created by service « {o} »"),
            ));
        }

        // Réponse immédiate : la session est visible en "starting",
        // le spawn (process + handshake) tourne en tâche de fond —
        // le dialogue client n'attend plus les secondes de l'init.
        let (cmd, envs) = self.agent_parts(&profile, model.as_deref(), mode.as_deref(), &sid);
        let deliver = match (prompt, &origin) {
            (Some(p), Some(o)) => {
                // Prompt initial d'un service : journalisé comme un
                // user_message portant la provenance (badge « via »
                // côté client — pas un faux PeerMessage d'une
                // session hôte), et livré wrappé pour que l'agent
                // sache qu'il répond à un programme.
                session.emit(EventKind::UserMessage {
                    text: p.clone(),
                    steer: false,
                    origin: Some(o.clone()),
                    spawn_prompt: true,
                });
                let wrapped = format!(
                    "[AgentControl] you are session {sid}, created by \
                            the external service \"{o}\" — the task below is \
                            assigned to you by this program (not by a human \
                            or another session).\n\
                            ---\n{p}\n---",
                );
                FreshDeliver::Service { wrapped }
            }
            (p, _) => p.map_or(FreshDeliver::None, FreshDeliver::UserPrompt),
        };
        self.spawn_fresh(&session, cmd, envs, None, true, mode, model, deliver);
        info!("session created: {sid} (agent={agent}) — spawning in background");
        Ok(json!({"session": sid}))
    }

    pub(super) async fn h_attach_session(
        self: &Arc<Self>,
        agent: String,
        cwd: String,
        native_id: String,
        title: Option<String>,
    ) -> Result<Value> {
        let profile = self
            .agent_profile(&agent)
            .await
            .with_context(|| format!("unknown agent: {agent}"))?;
        let _slot = self.ensure_agent_slot(&agent).await?;
        let cwd = resolve_cwd(&cwd)?;
        let meta = SessionMeta {
            id: proto::new_id("s"),
            agent: agent.clone(),
            title: title.unwrap_or_else(|| format!("attach:{native_id}")),
            cwd,
            reported_cwd: None,
            created_at: proto::now_iso(),
            native_session_id: Some(native_id),
            mode: None,
            model: None,
            model_source: None,
            model_override_sid: None,
            supports_load: None,
            available_modes: vec![],
            available_commands: vec![],
            available_models: vec![],
            advisor: None,
            advisor_models: profile.advisor_models.clone(),
            config_options: vec![],
            pending_config: Default::default(),
            desired_config: Default::default(),
            state: "starting".into(),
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
        let dir = Session::create_dir(&self.root, &meta)?;
        let session = Session::open_with(
            dir,
            &self.compact,
            Arc::clone(&self.caps),
            Arc::clone(&self.shutdown),
        )?;
        let sid = meta.id.clone();
        self.watch_prs(&session);
        self.sessions
            .write()
            .await
            .insert(sid.clone(), session.clone());
        let (cmd, envs) = self.agent_parts(&profile, None, None, &sid);
        let natif = meta.native_session_id.clone();
        // Même traitement que new_session : réponse dès l'insert,
        // spawn + session/load en tâche de fond.
        self.spawn_fresh(
            &session,
            cmd,
            envs,
            natif.clone(),
            true,
            None,
            None,
            FreshDeliver::None,
        );
        info!(
            "session attached: {sid} (agent={agent}, native={}) — spawning in background",
            natif.as_deref().unwrap_or_default()
        );
        Ok(json!({"session": sid}))
    }

    /// `session/list` de l'agent relayé tel quel — la réponse est
    /// agent-contrôlée : borne OCTETS sous le cap de frame (#429)
    /// en tronquant la liste `sessions`/`items` la plus grosse
    /// (l'agent peut rapporter des centaines de sessions natives).
    pub(super) async fn h_list_native_sessions(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let mut v = s.list_native_sessions().await?;
        bound_native_list(&mut v);
        Ok(v)
    }

    pub(super) async fn h_fork_session(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Le TUI fork mute le même sid natif que `devin -r` —
        // double mutation concurrente du store provider.
        if s.catalogue_override_active() {
            anyhow::bail!("catalogue override in progress — try again in a moment");
        }
        let meta = s.meta_snapshot();
        let native = meta
            .native_session_id
            .clone()
            .context("fork: session has no native id")?;
        let profile = self
            .agents
            .read()
            .await
            .get(&meta.agent)
            .with_context(|| format!("unknown agent: {}", meta.agent))?
            .clone();
        let bin = crate::server::misc::effective_command(&profile.commands)
            .first()
            .cloned()
            .context("empty agent command")?;
        // /fork n'existe que dans le TUI Devin (pas de méthode ACP).
        if !bin.to_lowercase().contains("devin") {
            anyhow::bail!("fork not supported for agent '{}'", meta.agent);
        }
        // UNE admission TOUT-OU-RIEN pour toutes les places de
        // l'opération, en préflight AVANT tout kill/appel TUI : cap
        // a2a si la source est une fille (le fork clone `spawned_by`)
        // + place par profil. La réservation est MATÉRIALISÉE sous
        // slot_lock — la fille est insérée et marquée `spawning`, la
        // source vivante aussi — puis le guard tombe AVANT le TUI :
        // fork_via_tui peut durer ~2 min et ne doit jamais geler les
        // admissions du démon ; les places restent comptées pendant
        // tout l'appel via les flags (#536 review).
        let was_alive = s.is_alive();
        let (session2, sid2, meta2) = {
            // `session` exclu des victims a2a : forker une fille
            // endormie à cap saturé ne doit pas la passer à dead —
            // le refus propre prime (#536 review).
            let slot_guard = self
                .admit_spawn_slots(
                    &meta.agent,
                    SlotNeed::New {
                        a2a: meta.spawned_by.is_some(),
                    },
                    Some(session.as_str()),
                )
                .await?;
            // Session AgentControl pour le fork : clone du meta
            // source (même groupe, agent, cwd, mode/model), id/titre
            // remplacés — le sid natif n'existe qu'après le TUI, il
            // est posé par set_native_id plus bas. Histoire rejouée
            // (skip_replay=false au spawn_fresh).
            let mut meta2 = meta.clone();
            meta2.id = proto::new_id("s");
            meta2.title = format!("{}_fork", meta.title);
            meta2.native_session_id = None;
            meta2.created_at = proto::now_iso();
            meta2.state = "starting".into();
            meta2.state_since = Some(proto::now_unix());
            meta2.pending_config.clear();
            meta2.context_used = None;
            meta2.context_size = None;
            // Le fork ouvre un nouveau cycle de consommation (#520) —
            // le cumul de la source ne se reporte pas.
            meta2.consumption = None;
            // Une fille forkée d'une session a2a reste une fille a2a :
            // le clone du meta garde spawned_by → elle comptera dans
            // le cap spawn_max_sessions (place réservée ci-dessus).
            let dir = Session::create_dir(&self.root, &meta2)?;
            let session2 = Session::open_with(
                dir,
                &self.compact,
                Arc::clone(&self.caps),
                Arc::clone(&self.shutdown),
            )?;
            let sid2 = meta2.id.clone();
            self.watch_prs(&session2);
            self.sessions
                .write()
                .await
                .insert(sid2.clone(), session2.clone());
            session2.mark_spawning();
            // Continuité de place de la source : marquée spawning,
            // elle reste comptée (a2a via is_spawning, profil via
            // live) à travers kill → restore — sa place n'est jamais
            // observable comme libre, aucune ré-admission requise.
            if was_alive {
                s.mark_spawning();
            }
            drop(slot_guard);
            (session2, sid2, meta2)
        };
        // Le TUI refuse d'ouvrir une session native verrouillée :
        // l'agent acp la tient → kill, puis respawn après le fork.
        if was_alive {
            s.emit(EventKind::sys(
                "fork_releasing",
                serde_json::json!({}),
                "fork: releasing the native session…",
            ));
            s.kill().await;
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        }
        let new_native = match tui::fork_via_tui(&bin, &meta.cwd, &native).await {
            Ok(id) => id,
            Err(e) => {
                // Le journal de la source doit dire pourquoi le fork a
                // échoué — l'erreur RPC n'atteint que l'appelant, et un
                // « releasing… » suivi de rien se lit comme une
                // disparition silencieuse.
                s.emit(EventKind::sys(
                    "fork_failed",
                    serde_json::json!({ "err": format!("{e:#}") }),
                    format!("fork failed: {e:#}"),
                ));
                // Placeholder retiré : jamais spawné, on le sort du
                // registre et on supprime son dossier — sinon il
                // resterait « spawning » à jamais et compterait une
                // place pour rien.
                session2.mark_dead();
                session2.emit_ephemeral(proto::EventKind::SessionDeleted {});
                self.sessions.write().await.remove(&sid2);
                if let Err(e2) = std::fs::remove_dir_all(&session2.dir) {
                    warn!("fork placeholder {sid2}: remove_dir_all: {e2}");
                }
                // Restaure la source si on l'avait tuée — sa place
                // est restée comptée (mark_spawning en section
                // critique), spawn_agent la reprend directement.
                if was_alive {
                    let (cmd, envs) = spawn_args(&profile, &meta);
                    if matches!(
                        s.spawn_agent(
                            &cmd,
                            &envs,
                            meta.native_session_id.clone(),
                            true,
                            self.mcp_servers(&session),
                            Some(crate::session::SpawnCfg {
                                model: meta.model.clone(),
                                quiet: true,
                                ..Default::default()
                            }),
                            self.spawn_hints(&profile, &meta),
                        )
                        .await,
                        Ok(true)
                    ) {
                        self.reapply_catalogue_if_new_sid(&s).await;
                    }
                }
                return Err(e.context("fork via the agent's TUI"));
            }
        };
        session2.set_native_id(&new_native);
        s.emit(EventKind::sys(
            "fork_done",
            serde_json::json!({ "sid": new_native.clone() }),
            format!("native session forked → {new_native}"),
        ));
        // Ré-ouvre la source si elle vivait. Le lock natif peut
        // traîner le temps que le TUI meure → retry sur le cas
        // "already open in another process". Place déjà comptée
        // (mark_spawning en section critique) — pas de slot_lock ici.
        if was_alive {
            let (cmd, envs) = spawn_args(&profile, &meta);
            for attempt in 0..8 {
                match s
                    .spawn_agent(
                        &cmd,
                        &envs,
                        meta.native_session_id.clone(),
                        true,
                        self.mcp_servers(&session),
                        Some(crate::session::SpawnCfg {
                            model: meta.model.clone(),
                            quiet: true,
                            ..Default::default()
                        }),
                        self.spawn_hints(&profile, &meta),
                    )
                    .await
                {
                    Ok(true) => {
                        self.reapply_catalogue_if_new_sid(&s).await;
                        break;
                    }
                    Ok(false) => break,
                    Err(e) => {
                        if attempt == 7 || !format!("{e:#}").contains("already open") {
                            s.emit(EventKind::sys(
                                "fork_source_lost",
                                serde_json::json!({ "err": format!("{e:#}") }),
                                format!("source not restored ({e:#}) — resume available"),
                            ));
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
        }
        let (cmd2, envs2) = spawn_args(&profile, &meta2);
        // Même traitement async que new/attach : la session
        // forkée apparaît en "starting" tout de suite, l'attache
        // (session/load + replay du journal) tourne en tâche de
        // fond — skip_replay=false pour journaliser le replay.
        self.spawn_fresh(
            &session2,
            cmd2,
            envs2,
            Some(new_native),
            false,
            meta2.mode.clone(),
            meta2.model.clone(),
            FreshDeliver::None,
        );
        info!("session forked: {sid2} (source={session}) — spawning in background");
        Ok(json!({ "session": sid2 }))
    }

    pub(super) async fn h_resume_session(
        self: &Arc<Self>,
        session: String,
        native_id: Option<String>,
        fresh: bool,
    ) -> Result<Value> {
        self.resume_session_inner(session, native_id, fresh, false)
            .await
    }

    /// Variante BLOQUANTE pour les appelants internes (orchestrateur,
    /// notifications A2A, file de reviews) : ils enchaînent un `h_send`
    /// et traitent l'`Ok` comme « l'agent est réellement reparti » —
    /// le spawn doit aller au bout (ou échouer) avant de rendre la
    /// main, comme avant #575. Le chemin RPC reste non bloquant : le
    /// client suit la progression par les events.
    pub(super) async fn resume_session_blocking(
        self: &Arc<Self>,
        session: String,
        native_id: Option<String>,
        fresh: bool,
    ) -> Result<Value> {
        self.resume_session_inner(session, native_id, fresh, true)
            .await
    }

    async fn resume_session_inner(
        self: &Arc<Self>,
        session: String,
        native_id: Option<String>,
        fresh: bool,
        blocking: bool,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Rebind pendant l'override : process déjà mort (kill
        // sauté) mais journal.reset + set_native_id
        // s'exécuteraient — le respawn final d'apply repartirait
        // sur le sid étranger avec un journal vidé. Même garde
        // que fork/clear/delete/kill.
        if s.catalogue_override_active() {
            anyhow::bail!("catalogue override in progress — try again in a moment");
        }
        // Abandon du contexte natif (« resume --fresh », bouton
        // client pendant un long chargement) : le prochain spawn
        // part en session/new — journal local conservé.
        if fresh {
            if native_id.is_some() {
                anyhow::bail!("fresh and native_id are mutually exclusive");
            }
            // Place réservée AVANT le kill : sans guard, la session
            // sortirait du décompte entre kill_for_respawn et le
            // mark_spawning du respawn — un spawn concurrent
            // prendrait sa place a2a/profil (#536 review). Le flag
            // n'est armé qu'APRÈS l'admission : un refus ne doit
            // laisser aucune mutation latente (sinon le prochain
            // spawn normal perdrait le contexte natif pour rien).
            let slot = self.ensure_respawn_slots(&s).await?;
            // Abandon du contexte natif (« resume --fresh », bouton
            // client pendant un long chargement) : le prochain spawn
            // part en session/new — journal local conservé. Le flag
            // force_new_context couvre aussi un spawn déjà en file
            // derrière le spawn_lock qui aurait capturé l'ancien id.
            s.force_new_context();
            // Avorte un spawn/session/load en vol : le kill
            // invalide la génération — l'essai courant se solde
            // « supplanté » et libère le spawn_lock.
            if s.is_alive() || s.is_spawning() {
                s.kill_for_respawn().await;
            }
            s.clear_native_id();
            s.emit(EventKind::sys(
                "ctx_fresh_restart",
                serde_json::json!({}),
                "native context dropped — session restarted on a fresh context",
            ));
            // respawn_launch gère la transition asleep → starting →
            // idle sans bloquer le RPC : le handshake part en tâche
            // de fond (#575), la progression arrive par les events.
            // Les appelants internes (blocking) gardent le contrat
            // synchrone : l'issue du spawn est connue au retour.
            if blocking {
                self.respawn_with_slot(&s, true, slot).await?;
            } else {
                self.respawn_launch_with_slot(&s, true, slot).await?;
            }
            info!("session resumed (fresh context): {session}");
            return Ok(json!({"session": session, "fresh": true}));
        }
        // Session en état « error » : le process est encore VIVANT
        // (hold_error n'est posé que si is_alive — et s'il meurt
        // ensuite on_agent_exit la passe « dead »). Le early-return
        // « already » ci-dessous la sauterait sans rejouer le
        // process : un jeton/env réparé depuis (setup-token,
        // CLAUDE_CODE_OAUTH_TOKEN) n'est injecté qu'au spawn et
        // n'atteindrait jamais la session — la « reprise » n'en
        // était pas une (#480 review). Resume explicite =
        // redémarrage réel sur le MÊME contexte natif :
        // kill_for_respawn solde le hold + les RPC en vol, et le
        // succès du spawn solde l'erreur (take_error_hold +
        // clear_last_error + idle dans spawn_agent).
        if native_id.is_none() && s.meta_snapshot().state == "error" {
            // Même continuité de place que resume --fresh : guard
            // avant le kill, tenu jusqu'au mark_spawning (#536).
            let slot = self.ensure_respawn_slots(&s).await?;
            s.kill_for_respawn().await;
            if blocking {
                self.respawn_with_slot(&s, true, slot).await?;
            } else {
                self.respawn_launch_with_slot(&s, true, slot).await?;
            }
            info!("session resumed (error restart): {session}");
            return Ok(json!({"session": session, "restarted": true}));
        }
        // Spawn déjà armé (resume, wake, /clear en vol) : un second
        // resume simple ne doit pas doubler le handshake — et sur un
        // load voué à l'échec (timeout déterministe) le second job
        // retomberait sur le même mur, réintroduisant le retry que
        // agent_init_no_retry supprime (#575 review). Le rebind
        // (native_id) et --fresh restent des supplants volontaires.
        if native_id.is_none() && (s.is_alive() || s.is_spawning()) {
            return Ok(json!({"session": session, "already": true}));
        }
        // Rebind vers une AUTRE session native : le journal local
        // reflète l'ancienne conversation → reset, puis le replay de
        // session/load le re-remplit (skip_replay=false).
        let rebind = match &native_id {
            Some(nid) => s.meta_snapshot().native_session_id.as_deref() != Some(nid.as_str()),
            None => false,
        };
        // Garde de slot pour le rebind : acquise AVANT le kill et
        // tenue jusqu'au mark_spawning du respawn — la fenêtre
        // kill → reset journal → respawn est la plus longue des
        // reprises, une place a2a/profil volée entre-temps ferait
        // échouer le respawn final (#536 review).
        let mut slot = None;
        if rebind {
            // Garde de slot AVANT toute mutation : un refus
            // d'admission ne doit ni tuer ni stamper — la marque
            // de reset survivrait au refus et de futurs steers
            // seraient classés « contexte reset » sans reset réel.
            slot = Some(self.ensure_respawn_slots(&s).await?);
            // Le journal va repartir à zéro : les steers en vol
            // capturés avant le rebind appartiennent à l'ancienne
            // conversation — stamp AVANT le kill pour que leur tâche
            // soit déjà soldée « reset » quand le RPC meurt (sinon la
            // remise en file gagnerait la course sur ce stamp et le
            // message de l'ancien contexte réapparaîtrait dans la
            // nouvelle file sans journal cohérent, #469 review).
            s.note_context_reset();
            // Inconditionnel, y compris agent déjà mort : un steer
            // peut encore être en vol dans la fenêtre où le process
            // est mort mais sa tâche n'a pas consommé le verdict —
            // sans le bump de génération, son issue « normale »
            // journaliserait le user_message dans le journal frais
            // ou remettrait l'ancien texte en file (#469 review).
            // kill_for_respawn solde aussi les acp_pending (« agent
            // replaced ») et reste sans effet sur un process absent ;
            // pour un spawn en vol, le bump de génération fait
            // bayer l'essai — sinon la garde anti-doublon de
            // spawn_agent sauterait le respawn et la session
            // resterait sur l'ancienne session native.
            s.kill_for_respawn().await;
            // Comme clear_context : l'event de contrôle part
            // dans l'ancienne numérotation, avant le reset.
            s.reset_text_anchor();
            s.emit_ephemeral(EventKind::SessionCleared {});
            s.journal.reset(&s.dir)?;
            // Consommation du cycle remplacé (#520) — après le reset
            // journal pour que l'event parte dans la nouvelle
            // numérotation, avant que le replay ne le déduplique.
            s.reset_consumption();
            s.emit(EventKind::sys(
                "rebound_reloaded",
                serde_json::json!({}),
                "native session rebound — history reloaded",
            ));
            // Le rebind change de conversation : les étapes de
            // l'ancienne n'ont plus de sens (steps.json vidé,
            // event `steps` repart dans le journal frais).
            s.clear_steps();
        }
        if let Some(nid) = native_id {
            s.set_native_id(&nid);
        }
        // respawn_launch gère la transition asleep → starting → idle
        // (resume explicite = réveil d'une session endormie) SANS
        // attendre la fin du handshake : le RPC rend la main dès le
        // spawn armé, le load long continue en tâche de fond (#575).
        // `blocking` (appelants internes) conserve l'attente de
        // l'issue du spawn — voir resume_session_blocking.
        match (slot, blocking) {
            (Some(g), true) => self.respawn_with_slot(&s, !rebind, g).await?,
            (Some(g), false) => self.respawn_launch_with_slot(&s, !rebind, g).await?,
            (None, true) => self.respawn(&s, !rebind).await?,
            (None, false) => self.respawn_launch(&s, !rebind).await?,
        }
        info!("session resumed: {session}");
        Ok(json!({"session": session}))
    }

    pub(super) async fn h_clear_session(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // /clear tuerait le process puis son spawn_agent
        // bailerait sur le flag — journal effacé + mark_dead
        // pour un clear qui n'a pas abouti. Refus propre.
        if s.catalogue_override_active() {
            anyhow::bail!("catalogue override in progress — try again in a moment");
        }
        // slot_lock pour TOUTE la fenêtre kill → spawn (#536), avec
        // la décision « place déjà détenue ? » prise SOUS le verrou
        // (ensure_respawn_slots → admit_spawn_slots) : une session
        // vivante n'a pas d'admission à refaire mais sans guard un
        // spawn concurrent verrait la place libre entre
        // kill_for_respawn et le marquage spawning — et la
        // prendrait (cap dépassé). Le guard ne tombe qu'après
        // mark_spawning : la session est recomptée avant que
        // quiconque observe le décompte.
        let slot = self.ensure_respawn_slots(&s).await?;
        // Kill silencieux (gen invalidée) puis journal vidé — les
        // events de mort du vieux process n'atterrissent nulle part.
        s.kill_for_respawn().await;
        s.clear_context()?;
        // File d'attente : les prompts appartenaient au contexte
        // effacé — clear_queue APRÈS le reset journalise l'annulation
        // dans le journal frais (visible, pas perdue en silence).
        s.clear_queue();
        let meta = s.meta_snapshot();
        let profile = self
            .agents
            .read()
            .await
            .get(&meta.agent)
            .with_context(|| format!("unknown agent: {}", meta.agent))?
            .clone();
        let (cmd, envs) = self.agent_parts(
            &profile,
            meta.model.as_deref(),
            meta.mode.as_deref(),
            &session,
        );
        // /clear sur une session endormie : la sortir d'abord —
        // sinon le garde asleep de spawn_agent stopperait le
        // respawn (contexte effacé → échec = dead, pas asleep).
        s.leave_asleep();
        s.mark_spawning();
        drop(slot);
        // resume_native_id=None → session/new : contexte agent vide.
        // Comme au respawn, le modèle de meta est ré-affirmé via
        // ACP (l'env seule ne garantit pas l'application réelle).
        if let Err(e) = s
            .spawn_agent(
                &cmd,
                &envs,
                None,
                true,
                self.mcp_servers(&session),
                Some(crate::session::SpawnCfg {
                    model: meta.model.clone(),
                    quiet: true,
                    ..Default::default()
                }),
                self.spawn_hints(&profile, &meta),
            )
            .await
        {
            // État cohérent avec la réalité : l'agent n'a pas
            // redémarré (meta garderait working/waiting_input).
            s.mark_dead();
            return Err(e.context("respawn after clear"));
        }
        // /clear a créé un nouveau sid natif : l'override
        // catalogue du sid effacé ne s'y applique pas — rejouer.
        // Action explicite : nouvelle chaîne de rejeu bornée.
        s.reset_catalogue_reapply();
        self.reapply_catalogue_if_new_sid(&s).await;
        info!("context cleared: {session}");
        Ok(json!({"session": session}))
    }

    pub(super) async fn h_send(
        self: &Arc<Self>,
        session: String,
        text: String,
        force: bool,
        steer: bool,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        if !s.accepting_prompts() {
            // Non relançable (dead = kill volontaire) et pas déjà en
            // train de se réveiller : refus explicite. Tout autre état
            // non acceptant (asleep, interrupted, error…) enfile puis
            // déclenche le réveil — l'utilisateur peut écrire pendant
            // le session/load, qui peut durer ~45 s (#507).
            if !s.resumable_by_send() && !s.is_waking() && !s.is_spawning() {
                anyhow::bail!("agent not running — resume_session first");
            }
            // Session relançable, réveil en cours, ou spawn en vol
            // (init/resume//clear) : le prompt s'enfile sans drain —
            // le spawn en cours livrera la file à son succès
            // (user_message journalisé à la livraison).
            if s.is_spawning() && !s.is_waking() && s.meta_snapshot().state != "asleep" {
                s.enqueue_for_spawn(&text, force);
                s.emit(EventKind::sys(
                    "queued_starting",
                    serde_json::json!({}),
                    "agent resuming — message queued, delivered when ready",
                ));
            } else {
                // Endormie ou réveil en vol : enfiler puis
                // déclencher le réveil — spawn_wake dédoublonne
                // (wake_begin en interne), un appel doublé est
                // un no-op.
                s.enqueue_for_wake(&text, force);
                self.spawn_wake(&s, &session);
            }
            let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
            return Ok(json!({
                "queued": true,
                "resuming": true,
                "queue": queue,
                "queue_trunc": queue_trunc,
                "steer_pending": steer_pending,
            }));
        }
        // send_prompt ne fait qu'enfiler (livraison en tâche de
        // fond) : l'attendre garantit une file à jour quand le
        // client la relit après la réponse. Le booléen couvre la
        // course "endormie entre le check ci-dessus et ici".
        if s.send_prompt(&text, force, steer).await? {
            self.spawn_wake(&s, &session);
        }
        let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
        Ok(json!({
            "queued": true,
            "queue": queue,
            "queue_trunc": queue_trunc,
            "steer_pending": steer_pending,
        }))
    }

    /// Endort une session : le process agent est libéré, la session native
    /// reste reprenable — réveil auto au prochain envoi (ou resume).
    pub(super) async fn h_sleep_session(
        self: &Arc<Self>,
        session: String,
        cancel_waiters: Option<bool>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Un waiter ac-wait survivrait au sommeil et son ping
        // (`acctl send --steer`) réveillerait la session — pour un
        // arrêt quota ça recréerait la dépense premium que l'appelant
        // veut stopper. `cancel_waiters` pose `.cancel` + tue le
        // worker + `.done` (même geste que la suppression de session,
        // moins la notification). Placé AVANT le early-return
        // "already asleep" : une session wait-asleep garde son waiter
        // sinon, et c'est justement le cas qui demande l'annulation.
        if cancel_waiters.unwrap_or(false) {
            super::orch::acwait_cancel_session(&session);
        }
        if s.meta_snapshot().state == "asleep" {
            return Ok(json!({"session": session, "already": true}));
        }
        // Rien à endormir sans process (dead/interrupted) : dead →
        // asleep rendrait une session tuée volontairement
        // auto-réveillable au prochain envoi — ça contournerait la
        // sémantique de kill_session, en particulier via l'outil
        // MCP utilisable par un pair.
        if !s.is_alive() && !s.is_spawning() && !s.is_waking() {
            anyhow::bail!("agent not running — nothing to put to sleep");
        }
        s.sleep().await;
        info!("session put to sleep: {session}");
        Ok(json!({"session": session}))
    }

    /// Déclenche le réveil d'une session endormie en tâche de fond.
    /// Acquiert `waking` ici même (wake_begin) : les envois concurrents
    /// s'enfilent, dedoublonnés — et un booléen "réveil à déclencher"
    /// droppé par un caller ne peut pas latcher le flag sans tâche.
    /// Un appel dedoublonné arme `wake_pending` : si le réveil en vol
    /// finit sans livrer (session rendormie en route ou échec), sa
    /// tâche enchaîne un nouveau réveil — l'envoi enfilé ne reste pas
    /// orphelin (le "resuming" retourné au caller reste vrai).
    /// Pub(super) : les prompts pairs et la reprise auto peuvent tomber
    /// sur une session qui vient de s'endormir et doivent déclencher le
    /// même réveil.
    pub(super) fn spawn_wake(self: &Arc<Self>, s: &Arc<Session>, session: &str) {
        if s.catalogue_override_active() {
            // Override catalogue en vol : le `devin -r` tourne, un
            // spawn maintenant violerait l'invariant du side-channel.
            // Enfiler suffit — le respawn final de l'override draine
            // la file (spawn_agent post-spawn) ; wake_pending couvre
            // le cas où il échouerait.
            s.arm_wake_pending();
            return;
        }
        if !s.wake_begin() {
            // Réveil déjà en vol — l'envoi est en file ; s'il finit
            // asleep (sleep en vol, échec), wake_pending le relance.
            s.arm_wake_pending();
            return;
        }
        let d = Arc::clone(self);
        let t = Arc::clone(s);
        let sid = session.to_string();
        tokio::spawn(async move {
            let r = d.wake_session(&sid).await;
            t.wake_done();
            if let Err(e) = &r {
                if format!("{e:#}").contains("went to sleep during spawn") {
                    // Rendormie pendant le réveil — la ligne
                    // "session endormie" l'explique.
                    t.emit(EventKind::sys(
                        "wake_interrupted",
                        serde_json::json!({}),
                        "wake interrupted — session put back to sleep",
                    ));
                } else {
                    // Retour à "asleep" (fait par respawn) → le
                    // prochain envoi retentera.
                    t.emit(EventKind::Error {
                        message: format!("wake failed: {e:#}"),
                    });
                }
            }
            // Missed wakeup : un envoi dedoublonné pendant le réveil a
            // armé wake_pending ; si la session est retombée sans
            // agent vivant (asleep, ou interrupted/error après un
            // respawn en échec — #507) avec une file non vide, enchaîner
            // un réveil (le flag est libre — chaque chaîne consomme
            // pending une fois, donc un échec persistant ne boucle pas
            // sans nouvel envoi ; un agent vivant drainera la file
            // lui-même, is_alive l'exclut).
            if t.take_wake_pending() && !t.is_alive() && t.resumable_by_send() && t.has_queued() {
                d.spawn_wake(&t, &sid);
            }
        });
    }

    /// Backstop watchdog « tour silencieux » (#501) et mort du
    /// backend agent (#518) : kill + respawn à contexte préservé
    /// (`session/load` → `--resume` côté adaptateur) — la file et la
    /// compaction reprennent là où l'arrêt les a laissées. Déclenché
    /// par la boucle watchdog au plus une fois par épisode de
    /// silence ou par mort signalée.
    /// La revalidation dépend de l'origine (`RespawnWhy`) : état
    /// error kill-ish encore en place pour TurnError, silence frais
    /// pour Timer, agent_dead + état récupérable pour DeadBackend —
    /// une action utilisateur entre la pose et ce tick invalide la
    /// demande dans tous les cas.
    pub(super) async fn watchdog_respawn(self: &Arc<Self>, s: &Arc<Session>, why: RespawnWhy) {
        let sid = s.meta_snapshot().id;
        // Shutdown armé : la session a été (ou va être) tuée par la
        // passe de exit — un respawn ici fuirait à process::exit.
        // spawn_agent le refuserait de toute façon ; on sort avant
        // l'admission pour ne pas consommer DEAD_RESPAWN_MAX.
        if s.shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Override catalogue en vol : un spawn ACP concurrent
        // violerait le side-channel — le prochain tick ne redemande
        // pas (flag consommé), l'alerte stuck reste le signal.
        if s.catalogue_override_active() {
            return;
        }
        // Revalidation : entre la pose de la demande et cette
        // tâche, une action utilisateur explicite (Kill/Sleep/
        // Resume/Clear) a pu changer l'état — ne pas tuer un agent
        // qu'il vient de reprendre ou d'endormir (#501 review).
        let warranted = match why {
            RespawnWhy::TurnError => s.respawn_warranted(self.watchdog.silence_secs, true),
            RespawnWhy::Timer => s.respawn_warranted(self.watchdog.silence_secs, false),
            RespawnWhy::DeadBackend => s.dead_respawn_warranted(),
        };
        if !warranted {
            return;
        }
        // Borne crash-loop (#518) : un backend qui meurt à chaque
        // spawn ne doit pas faire tourner kill+session/load sans
        // fin — le compteur ne se remet à zéro que sur un tour
        // réussi (TurnOutcome::Ok), pas sur un simple spawn.
        if why == RespawnWhy::DeadBackend {
            let n = s.note_dead_respawn_attempt();
            if n > crate::session::DEAD_RESPAWN_MAX {
                // `attempts` = respawns RÉELLEMENT exécutés : la
                // tentative refusée (n) n'a pas tué de process —
                // DEAD_RESPAWN_MAX est exactement ce nombre.
                s.emit(EventKind::sys(
                    "agent_respawn_gave_up",
                    serde_json::json!({
                        "attempts": crate::session::DEAD_RESPAWN_MAX
                    }),
                    format!(
                        "agent backend keeps dying — auto-respawn stopped after {} attempts (resume manually)",
                        crate::session::DEAD_RESPAWN_MAX
                    ),
                ));
                warn!("[{sid}] watchdog: dead-backend respawn cap reached ({n})");
                return;
            }
        }
        // `cause` distingue la mort backend (#518) du silence de tour
        // (#501) : le client a une clé i18n dédiée — sans elle la
        // sysline afficherait la cause « toujours silencieux ».
        let (text, params) = match why {
            RespawnWhy::DeadBackend => (
                "agent backend exited — respawning the agent (context preserved)",
                serde_json::json!({ "cause": "dead_backend" }),
            ),
            _ => (
                "watchdog: turn still silent after auto-interrupt — respawning the agent (context preserved)",
                serde_json::json!({}),
            ),
        };
        s.emit(EventKind::sys("watchdog_respawn", params, text));
        warn!("[{sid}] watchdog: respawn ({why:?})");
        // Admission COMPLÈTE et places AVANT le kill (#536) : le
        // guard couvre toute la fenêtre kill → spawn — une session
        // qui détient déjà ses places (vivante mais wedged) ne les
        // perd pas dans le décompte entre kill_for_respawn et
        // spawn_agent, et une session hors décompte (morte,
        // interrompue, backend agent_dead — is_alive() faux donc hors
        // max_instances) reprend ses places a2a ET profil sans
        // jamais doubler un cap. Le refus tue quand même la session
        // (issue identique à l'ancien ordre : kill puis
        // dead/note_failed) et ne consomme pas DEAD_RESPAWN_MAX.
        let meta = s.meta_snapshot();
        let profile = match self.agents.read().await.get(&meta.agent).cloned() {
            Some(p) => p,
            None => {
                s.mark_dead();
                return;
            }
        };
        // Admission COMPLÈTE (cap a2a + place profil) sous
        // slot_lock : un backend mort (agent_dead) sort is_alive()
        // donc du décompte max_instances — sans place profil, une
        // session dont la place a été reprise entre-temps dépasserait
        // max_instances à son respawn (#536 review). Refus = même
        // traitement qu'un échec de spawn (kill puis
        // dead/note_failed), sans consommer DEAD_RESPAWN_MAX.
        let slot_guard = match self.ensure_respawn_slots(s).await {
            Ok(g) => g,
            Err(e) => {
                warn!("[{sid}] watchdog respawn refused by slot admission: {e:#}");
                s.emit(EventKind::Error {
                    message: format!("watchdog respawn: {e:#}"),
                });
                s.kill_for_respawn().await;
                if why == RespawnWhy::DeadBackend {
                    s.undo_dead_respawn_attempt();
                }
                if why == RespawnWhy::DeadBackend && s.agent_dead() {
                    s.note_dead_respawn_failed();
                } else {
                    s.mark_dead();
                }
                return;
            }
        };
        // Solde les RPC en vol et invalide la génération — le
        // on_agent_exit du vieux reader se tait, la retenue d'erreur
        // (« claude process killed ») tombe avec le cycle.
        s.kill_for_respawn().await;
        let (cmd, envs) =
            self.agent_parts(&profile, meta.model.as_deref(), meta.mode.as_deref(), &sid);
        // native_session_id → session/load : le contexte natif est
        // repris (≠ /clear qui repart en session/new). skip_replay
        // comme aux autres respawns. mark_spawning avant de lâcher
        // le guard : la session est recomptée pendant que les autres
        // admissions restent bloquées.
        s.mark_spawning();
        drop(slot_guard);
        if let Err(e) = s
            .spawn_agent(
                &cmd,
                &envs,
                meta.native_session_id.clone(),
                true,
                self.mcp_servers(&sid),
                Some(crate::session::SpawnCfg {
                    model: meta.model.clone(),
                    quiet: true,
                    ..Default::default()
                }),
                self.spawn_hints(&profile, &meta),
            )
            .await
        {
            warn!("[{sid}] watchdog respawn failed: {e:#}");
            // Backend TOUJOURS mort (#518) : mark_dead() sortirait la
            // session de dead_respawn_warranted et de
            // l'orchestrateur — la ladder bornée (DEAD_RESPAWN_MAX)
            // et agent_respawn_gave_up ne pourraient jamais aboutir.
            // On conserve l'état error + la demande de respawn : le
            // prochain tick retente. Backend vivant / autre cause →
            // mark_dead historique.
            if why == RespawnWhy::DeadBackend && s.agent_dead() {
                s.note_dead_respawn_failed();
            } else {
                s.mark_dead();
            }
        }
    }

    /// Vrai si `value` est une variante catalogue-only pour la session :
    /// présente dans le catalogue du profil (`catalogue_cmd` ou
    /// `extra_models` — catalogue de secours déclaré) ET absente des
    /// valeurs modèle annoncées (config_options + availableModels
    /// réels). Profil sans catalogue/override → toujours faux : le
    /// chemin ACP (set_config_option/set_model) reste inchangé.
    async fn catalogue_only(&self, s: &Arc<Session>, value: &str) -> bool {
        let meta = s.meta_snapshot();
        let Some(profile) = self.agents.read().await.get(&meta.agent).cloned() else {
            return false;
        };
        if profile.catalogue_cmd.is_none() || profile.model_override_cmd.is_none() {
            return false;
        }
        let in_catalog = profile.extra_models.iter().any(|e| e.value == value)
            || self
                .catalogues
                .get(&meta.agent, profile.catalogue_cmd.as_deref())
                .await
                .iter()
                .any(|e| e.value == value);
        if !in_catalog {
            return false;
        }
        // Sans session/load le chemin est inapplicable (store indexé
        // par sid) — retomber sur l'ACP pour que l'erreur soit honnête.
        if meta.supports_load == Some(false) {
            return false;
        }
        !model_announced(&meta, &profile.extra_models, value)
    }

    /// Modèle catalogue choisi sur une session endormie/morte : rien à
    /// tuer — on enregistre la valeur et on invalide
    /// `model_override_sid` pour que le prochain respawn (réveil,
    /// resume) rejoue l'override via `reapply_catalogue_if_new_sid`.
    /// Même modèle déjà appliqué sur ce sid : re-sélection = no-op.
    fn stage_catalogue_model(&self, s: &Arc<Session>, model: &str) {
        let m = s.meta_snapshot();
        if m.model.as_deref() == Some(model)
            && m.model_source.as_deref() == Some("catalogue")
            && m.model_override_sid.is_some()
            && m.model_override_sid == m.native_session_id
        {
            return;
        }
        s.set_model_meta(Some(model.to_string()), Some("catalogue".into()));
        s.set_model_override_sid(None);
    }

    /// Application d'une valeur catalogue-only — l'ACP refuse les
    /// valeurs hors annonce : séquence kill (session_locks libérés) →
    /// `model_override_cmd` ({native_sid}/{model} substitués) → respawn
    /// (session/load restaure le modèle persisté). Jamais de
    /// set_config_option ni de pending_config pour ces valeurs. En cas
    /// d'échec de l'override : meta.model revenu à la valeur précédente
    /// + event Error, la session est quand même respawnée.
    async fn apply_catalogue_model(self: &Arc<Self>, s: &Arc<Session>, model: &str) -> Result<()> {
        // Sérialise les apply concurrents sur cette session : deux
        // `devin -r` en parallèle sur le même sid = last-writer-wins
        // incohérent entre store provider et meta. Relâché AVANT le
        // respawn final : le reapply interne à ce respawn est
        // séquentiel (même tâche), pas concurrent — le spawn_lock
        // gère les vraies courses de spawn.
        let apply_guard = s.catalogue_apply_lock().lock().await;
        let meta = s.meta_snapshot();
        // Re-sélection de la valeur déjà appliquée sur ce sid : le cycle
        // kill→override→load ne changerait rien — no-op.
        if meta.model.as_deref() == Some(model)
            && meta.model_source.as_deref() == Some("catalogue")
            && meta.model_override_sid.as_deref() == meta.native_session_id.as_deref()
        {
            return Ok(());
        }
        // Agent sans session/load : chaque spawn fait un session/new →
        // l'override viserait un sid mort né — refus explicite plutôt
        // qu'un cycle voué à l'échec.
        if meta.supports_load == Some(false) {
            let msg = "agent without session/load — catalogue variant not applicable";
            s.emit(EventKind::Error {
                message: msg.into(),
            });
            anyhow::bail!("{msg}");
        }
        let native = meta
            .native_session_id
            .clone()
            .context("session without native id — catalogue override impossible")?;
        let profile = self
            .agents
            .read()
            .await
            .get(&meta.agent)
            .with_context(|| format!("unknown agent: {}", meta.agent))?
            .clone();
        let tpl = profile
            .model_override_cmd
            .clone()
            .context("profile without model_override_cmd")?;
        let prev = (
            meta.model.clone(),
            meta.model_source.clone(),
            meta.model_override_sid.clone(),
        );
        // Le kill est destructif pour un tour en vol (le prompt meurt
        // avec le process) — signalé explicitement, la voie annoncée
        // (set_config_option) est non destructive.
        let busy = matches!(
            meta.state.as_str(),
            "running" | "working" | "waiting_input" | "starting" | "spawning" | "compacting"
        );
        s.set_model_meta(Some(model.to_string()), Some("catalogue".into()));
        s.emit(EventKind::sys(
            "catalogue_model",
            serde_json::json!({ "model": model, "busy": busy }),
            format!(
                "catalogue model « {model} » — applying via side-channel{}…",
                if busy {
                    " (the current turn will be interrupted)"
                } else {
                    ""
                }
            ),
        ));
        // Fenêtre critique : process acp mort, `devin -r` en cours —
        // catalogue_override_active bloque tout spawn concurrent
        // (spawn_agent, spawn_wake, resume_and_deliver) qui violerait
        // l'invariant « jamais d'acp pendant l'override ». Relâché AVANT
        // le respawn ci-dessous : c'est notre propre spawn_agent.
        s.set_catalogue_override_active(true);
        // Kill AVANT l'override : le process `devin acp` détient le lock
        // de session et réécrirait le store à sa fermeture — le
        // `devin -r` ne doit jamais tourner pendant qu'il vit.
        s.sleep_for_override().await;
        let rendered = tpl
            .replace("{native_sid}", &sh_quote(&native))
            .replace("{model}", &sh_quote(model));
        let cwd = meta.cwd.clone();
        let r = tokio::task::spawn_blocking(move || run_override_cmd(&rendered, &cwd))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("override join: {e}")));
        s.set_catalogue_override_active(false);
        if let Err(e) = r {
            // `creation` est vrai aussi pour une re-application de la
            // valeur courante (reapply sur nouveau sid, re-sélection) :
            // il n'y a alors AUCUNE valeur annoncée à restaurer.
            // Remettre l'uid catalogue avec "announced" empoisonnerait
            // pending_config à chaque spawn (refus ACP en boucle) et
            // afficherait une valeur jamais appliquée — on pose None :
            // le handshake du respawn écrira la valeur clampée
            // réellement retenue par l'agent.
            let creation =
                prev.0.as_deref() == Some(model) && prev.1.as_deref() == Some("catalogue");
            if creation {
                s.set_model_meta(None, Some("announced".into()));
            } else {
                s.set_model_meta(prev.0, prev.1);
            }
            s.clear_pending_model();
            s.emit(EventKind::Error {
                message: format!(
                    "model override « {model} » failed: {e:#} — {}",
                    if creation {
                        "value announced by the agent kept"
                    } else {
                        "previous value kept"
                    }
                ),
            });
        }
        // Le sid n'est mémorisé que si meta.model est ENCORE la valeur
        // qu'on vient d'appliquer : une valeur stagée pendant la
        // fenêtre (h_set_model sur session endormie →
        // stage_catalogue_model) doit rester « à rejouer » — sinon
        // reapply verrait override_sid == sid et la valeur stagée
        // ne serait jamais appliquée alors que meta l'affiche.
        let still_applied = {
            let m = s.meta_snapshot();
            m.model.as_deref() == Some(model) && m.model_source.as_deref() == Some("catalogue")
        };
        if still_applied {
            s.set_model_override_sid(Some(native));
        }
        // Session supprimée pendant l'override : ne pas respawner un
        // process orphelin (même garde que spawn_fresh).
        let session_id = s.meta_snapshot().id;
        drop(apply_guard);
        if !self.sessions.read().await.contains_key(&session_id) {
            return Ok(());
        }
        // skip_replay=true comme wake_session : le journal est intact
        // (sleep ne le reset pas) — sans ça tout le replay session/load
        // serait re-émis et re-journalisé (historique dupliqué).
        self.respawn(s, true).await
    }

    /// Rejoue l'override catalogue quand le spawn vient d'atterrir sur
    /// un sid natif DIFFÉRENT de celui contre lequel
    /// `model_override_cmd` a tourné (clear → session/new, fallback
    /// load→new, fork → nouveau sid) : le store provider est indexé par
    /// sid, sans ce rejeu la session repartirait sur le modèle par
    /// défaut du compte. No-op pour les valeurs annoncées et quand le
    /// sid correspond déjà.
    pub(super) async fn reapply_catalogue_if_new_sid(self: &Arc<Self>, s: &Arc<Session>) {
        let m = s.meta_snapshot();
        if m.model_source.as_deref() != Some("catalogue") {
            return;
        }
        let (Some(model), Some(sid)) = (m.model.clone(), m.native_session_id.clone()) else {
            return;
        };
        // Agent sans session/load : chaque spawn fait un session/new →
        // sid frais à chaque itération → rejeu infini (kill + override
        // + respawn en boucle). La feature est de toute façon
        // inapplicable — le store indexé par sid ne suit jamais.
        if m.supports_load == Some(false) {
            return;
        }
        if m.model_override_sid.as_deref() == Some(sid.as_str()) {
            return;
        }
        // Borne de la chaîne reapply→apply→respawn→reapply : si le sid
        // churn à chaque spawn (session/load qui dégrade en new en
        // permanence — entrée de store illisible), model_override_sid
        // ne rejoint jamais le sid courant et la boucle ne converge
        // pas. Halt après MAX reapplies automatiques ; toute action
        // explicite (re-sélection, stage, /clear, création) remet le
        // compteur à zéro.
        if s.catalogue_reapply_halted() {
            return;
        }
        if s.catalogue_reapply_streak() >= Session::CATALOGUE_REAPPLY_MAX {
            s.halt_catalogue_reapply();
            // PAS de set_model_override_sid ici : le figer sur le sid
            // courant rendrait la re-sélection explicite de la même
            // valeur no-op (gardes model==+sid==) — l'utilisateur
            // devrait choisir une autre valeur pour retenter. Sans
            // figé, override_sid reste le dernier sid réellement
            // ciblé : le halt bloque le rejeu automatique, et un
            // reset explicite permet à apply de retenter (le no-op
            // ne tire que si le sid correspond VRAIMENT).
            s.emit(EventKind::Error {
                message: format!(
                    "catalogue override « {model} » replay aborted — the native sid changes on every spawn ({sid})"
                ),
            });
            return;
        }
        s.bump_catalogue_reapply();
        s.emit(EventKind::sys(
            "model_replay",
            serde_json::json!({ "sid": sid, "model": model }),
            format!("new native sid {sid} — replaying model override « {model} »…"),
        ));
        // Box::pin : apply_catalogue_model → respawn → reapply est une
        // récursion async — l'indirection évite un futur de taille infinie.
        let _ = Box::pin(self.apply_catalogue_model(s, &model)).await;
    }

    /// Vrai si `value` figure dans le catalogue du profil — utilisé à la
    /// création pour taire apply_spawn_config sur une valeur qui n'a
    /// aucune chance d'être résolue contre les options annoncées.
    async fn catalogue_member(&self, agent: &str, value: &str) -> bool {
        let Some(p) = self.agents.read().await.get(agent).cloned() else {
            return false;
        };
        // Les deux clés : sans model_override_cmd la valeur catalogue
        // n'est pas applicable — inutile de sonder pour rien.
        if p.catalogue_cmd.is_none() || p.model_override_cmd.is_none() {
            return false;
        }
        // extra_models = catalogue de secours déclaré : membres sans
        // sonder (CLI trop vieux pour catalogue_cmd → liste vide).
        if p.extra_models.iter().any(|e| e.value == value) {
            return true;
        }
        self.catalogues
            .get(agent, p.catalogue_cmd.as_deref())
            .await
            .iter()
            .any(|e| e.value == value)
    }

    /// Réveil d'une session endormie (déclenché par un envoi user) :
    /// respawn + session/load — même mécanique que ResumeSession. Le drain
    /// post-spawn livre les prompts enfilés pendant le sommeil.
    async fn wake_session(self: &Arc<Self>, session: &str) -> Result<()> {
        let s = self.get_session(session).await?;
        s.emit(EventKind::sys(
            "waking",
            serde_json::json!({}),
            "waking the session…",
        ));
        self.respawn(&s, true).await
    }

    /// Respawn de l'agent sur sa session native (resume / réveil / message
    /// agent→agent). Sort "asleep" via mark_starting — sinon le garde
    /// anti-respawn de spawn_agent (state==asleep → bail) stopperait le
    /// réveil ; en cas d'échec la session retourne à un état cohérent
    /// (settle_failed_respawn) pour que le prochain envoi retente.
    pub(super) async fn respawn(
        self: &Arc<Self>,
        s: &Arc<Session>,
        skip_replay: bool,
    ) -> Result<()> {
        let slot = self.ensure_respawn_slots(s).await?;
        self.respawn_with_slot(s, skip_replay, slot).await
    }

    /// Préparation commune d'un respawn : sortie de veille, admission
    /// déjà faite par l'appelant, marque `spawning` posée AVANT de
    /// lâcher la place — puis tout le nécessaire au spawn est capturé
    /// dans un `RespawnJob`. Les erreurs d'ici (agent inconnu, mort
    /// zombie à solder) restent synchrones : l'appelant peut encore
    /// répondre une erreur RPC sans qu'aucun process ne soit lancé.
    async fn respawn_prepare_with_slot(
        self: &Arc<Self>,
        s: &Arc<Session>,
        skip_replay: bool,
        slot: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<RespawnJob> {
        let meta = s.meta_snapshot();
        let profile = self
            .agents
            .read()
            .await
            .get(&meta.agent)
            .with_context(|| format!("unknown agent: {}", meta.agent))?
            .clone();
        let (cmd, envs) = self.agent_parts(
            &profile,
            meta.model.as_deref(),
            meta.mode.as_deref(),
            &meta.id,
        );
        // État d'entrée capturé AVANT la transition : c'est lui qui
        // servira à solder un spawn détaché échoué (le RPC a pu
        // répondre — plus d'appelant pour poser l'état final, #575
        // review). Le agent/mode lookup ci-dessus est fallible : un
        // refus doit laisser la session dans son état d'entrée, pas
        // en « starting ». Snapshot frais : `meta` date d'avant
        // l'await sur agents et un sleep concurrent a pu passer.
        let prev_state = s.meta_snapshot().state;
        // « starting » matérialisé pour TOUS les états d'entrée (pas
        // seulement asleep) : le handshake part en tâche de fond et
        // peut durer des minutes — le client (bannière, bouton
        // « contexte neuf ») et les gardes anti-doublon ont besoin du
        // signal, et un second resume simple bute sur is_spawning
        // (#575 review). prev_state reste le solde d'échec.
        s.mark_starting();
        s.mark_spawning();
        drop(slot);
        // Backend mort mais adaptateur zombie (#518) : kill_for_respawn
        // solde les acp_pending et tue le cadavre AVANT le spawn —
        // sinon spawn_agent_once écraserait stdin_tx/child en
        // laissant les requêtes de l'ancien process sans réponse
        // (son on_agent_exit est muet par génération) et le
        // process adaptateur fuirait.
        if s.agent_dead() {
            s.kill_for_respawn().await;
        }
        // Génération avant le spawn : un kill/rebind intervenu (clear,
        // sleep, rebind) la change — la session ne doit alors PAS être
        // rendormie sur échec, l'état appartient au nouveau cycle.
        // Capturée APRÈS le kill interne du zombie (#518 review) :
        // kill_for_respawn pose supplant_mark à la nouvelle génération
        // — une baseline antérieure le lirait comme un kill externe
        // et empêcherait le retour à asleep sur échec de spawn.
        let gen0 = s.generation();
        Ok(RespawnJob {
            sid: meta.id.clone(),
            s: Arc::clone(s),
            prev_state,
            gen0,
            cmd,
            envs,
            native: meta.native_session_id.clone(),
            skip_replay,
            mcp: self.mcp_servers(&meta.id),
            cfg: crate::session::SpawnCfg {
                model: meta.model.clone(),
                quiet: true,
                ..Default::default()
            },
            hints: self.spawn_hints(&profile, &meta),
        })
    }

    /// Exécute le spawn préparé puis solde les post-conditions —
    /// partagé par le chemin synchrone (`respawn_with_slot`, réveils
    /// watchdog déjà en tâche de fond) et le lancement détaché de
    /// `resume_session` (#575). Une session supprimée en vol est tuée
    /// sans poser d'état ni d'event, comme `spawn_fresh`.
    async fn respawn_run(self: &Arc<Self>, job: RespawnJob) -> Result<()> {
        let sid = job.sid.clone();
        // Ré-affirmer le modèle demandé après session/load : le store
        // natif peut avoir persisté un autre modèle (défaut du compte,
        // changement hors démon) — sans push, le résumé tourne sur le
        // modèle restauré tout en affichant meta.model. Le mode est déjà
        // couvert (env re-injectée + restage pending_config d'agent.rs).
        let r = job
            .s
            .spawn_agent(
                &job.cmd,
                &job.envs,
                job.native.clone(),
                job.skip_replay,
                job.mcp.clone(),
                Some(job.cfg.clone()),
                job.hints.clone(),
            )
            .await;
        if !self.sessions.read().await.contains_key(&sid) {
            job.s.kill().await;
            return Ok(());
        }
        // Solde l'état final seulement si rien d'externe n'a repris la
        // session pendant le spawn : kill_for_respawn pose
        // supplant_mark au-delà de gen0 (clear, sleep, delete, un
        // second resume — son propre RespawnJob soldera alors).
        // L'état restauré dépend de prev_state : « asleep » → veille
        // (le prochain envoi retentera) ; un état impliquant un
        // process/spawn → « dead » explicite ; « dead »/« error »…
        // déjà honnêtes (#575 review — sinon un resume --fresh pendant
        // un long load laissait la session coincée en « starting »).
        if r.is_err() && job.s.supplant_mark() <= job.gen0 {
            job.s.settle_failed_respawn(&job.prev_state);
        }
        // Spawn atterri sur un NOUVEAU sid natif (fallback load→new) :
        // l'override catalogue du sid précédent ne s'applique pas —
        // rejouer contre le nouveau avant de rendre la main.
        if r.is_ok() {
            self.reapply_catalogue_if_new_sid(&job.s).await;
        }
        r.map(|_| ())
    }

    /// `respawn` avec la réservation de places DÉJÀ tenue par
    /// l'appelant — pour les chemins qui tuent AVANT de respawnner
    /// (resume --fresh, reprise d'erreur, rebind, changement
    /// d'advisor) : l'appelant prend `ensure_respawn_slots` avant
    /// son kill et garde le guard à travers toute la fenêtre —
    /// sinon la session sort du décompte entre kill_for_respawn et
    /// mark_spawning et un spawn concurrent prend sa place
    /// (#536 review). Le guard n'est jamais réentrant : ne pas
    /// appeler `respawn`/`ensure_respawn_slots` pendant qu'il est
    /// tenu.
    pub(super) async fn respawn_with_slot(
        self: &Arc<Self>,
        s: &Arc<Session>,
        skip_replay: bool,
        slot: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<()> {
        let job = self.respawn_prepare_with_slot(s, skip_replay, slot).await?;
        self.respawn_run(job).await
    }

    /// Variante NON BLOQUANTE de `respawn` pour `resume_session` : le
    /// RPC répond dès que la place est réservée et `spawning` posé —
    /// le handshake session/load (qui peut durer des dizaines de
    /// minutes sur une grosse session native, #575) continue en
    /// tâche de fond et sa progression/remplissage arrivent par les
    /// events. Une erreur de spawn n'est plus rendue à l'appelant :
    /// elle est émise en `Error` (le client n'attend plus le RPC).
    pub(super) async fn respawn_launch(
        self: &Arc<Self>,
        s: &Arc<Session>,
        skip_replay: bool,
    ) -> Result<()> {
        let slot = self.ensure_respawn_slots(s).await?;
        self.respawn_launch_with_slot(s, skip_replay, slot).await
    }

    /// `respawn_launch` avec la réservation de places déjà tenue —
    /// mêmes garde-fous que `respawn_with_slot`.
    pub(super) async fn respawn_launch_with_slot(
        self: &Arc<Self>,
        s: &Arc<Session>,
        skip_replay: bool,
        slot: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<()> {
        let job = self.respawn_prepare_with_slot(s, skip_replay, slot).await?;
        let d = Arc::clone(self);
        let s = Arc::clone(&job.s);
        let sid = job.sid.clone();
        let gen0 = job.gen0;
        tokio::spawn(async move {
            if let Err(e) = d.respawn_run(job).await {
                let msg = format!("{e:#}");
                // Bruit à taire : mort volontaire en vol (sleep,
                // supplant, shutdown) ou session déjà reprise par un
                // autre spawn — son état/event fait foi.
                let voluntary = msg.contains("went to sleep during spawn")
                    || msg.contains("spawn superseded")
                    || msg.contains("daemon shutting down");
                if !voluntary
                    && d.sessions.read().await.contains_key(&sid)
                    && s.supplant_mark() <= gen0
                    && !s.is_spawning()
                {
                    s.emit(EventKind::Error {
                        message: format!("resume failed: {msg}"),
                    });
                }
            }
        });
        Ok(())
    }

    /// Spawn d'une session fraîche en tâche de fond : la requête de
    /// création a déjà répondu (la session est insérée, visible en
    /// "starting") — process + handshake + config demandée à la
    /// création, livraison post-spawn (prompt initial / message de
    /// délégation) — tout s'enchaîne ici au lieu de bloquer le caller.
    ///
    /// Sur échec : event Error + état "dead" — sauf si la session a
    /// changé de main entre-temps : sleep (asleep), kill (dead), un
    /// autre spawn en vol, clear/rebind ("supplanté"), suppression
    /// (sortie de la liste) possèdent déjà leur état — un "dead" posé
    /// ici l'écraserait à tort. La créatrice d'un peer_spawn est
    /// notifiée de l'échec (sinon elle croirait sa fille au travail).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_fresh(
        self: &Arc<Self>,
        s: &Arc<Session>,
        cmd: Vec<String>,
        envs: HashMap<String, String>,
        native: Option<String>,
        skip_replay: bool,
        mode: Option<String>,
        model: Option<String>,
        deliver: FreshDeliver,
    ) {
        // Shutdown armé (kill_all_session_trees) : une session créée
        // pendant la fenêtre d'exit ne doit pas déposer d'agent —
        // la passe de kill ne la connaît pas et process::exit suivra
        // (#546). Le flag partagé rend le check suffisant même si la
        // session a été insérée après l'instantané.
        if self.shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Le spawn est logiquement "en vol" dès la réponse rendue : un
        // envoi tombé avant le démarrage effectif de spawn_agent
        // s'enfile au lieu de bailer "agent not running".
        s.mark_spawning();
        let d = Arc::clone(self);
        let s = Arc::clone(s);
        let sid = s.meta_snapshot().id;
        // Génération de départ : un kill_for_respawn (kill/clear/rebind/
        // sleep) pendant notre spawn pose supplant_mark au-delà — signal
        // typé, indépendant des libellés d'erreur remontés.
        let gen0 = s.generation();
        tokio::spawn(async move {
            // spawn_cfg : mode/model appliqués par spawn_agent SOUS le
            // flag spawning — ni le drain post-spawn ni un envoi
            // concurrent ne peut partir avant la config demandée.
            // Valeur possiblement catalogue-only : apply_spawn_config
            // sauterait la résolution (hors options annoncées) avec un
            // faux warning — le side-channel ci-dessous tranche une fois
            // le handshake fait.
            let cat_hit = match model.as_deref() {
                Some(m) => d.catalogue_member(&s.meta_snapshot().agent, m).await,
                None => false,
            };
            // Source posée AVANT le handshake : sinon la réconciliation
            // post-spawn (agent.rs) verrait un modèle « announced »
            // mismatché vs la valeur clampée reportée et stagerait
            // pending_config["model"] → replay de set_config_option
            // voués à l'échec (3 events Error factices) avant que le
            // side-channel ne purge. Avec "catalogue", le reconcile
            // skippe et set_model_meta purge le pending.
            if cat_hit {
                if let Some(m) = model.as_deref() {
                    s.set_model_meta(Some(m.to_string()), Some("catalogue".into()));
                }
            }
            // Profils « extra »/advisor : le hint se construit au spawn
            // depuis le profil courant (le snapshot meta porte déjà
            // advisor/advisor_models — voir h_set_advisor).
            let hints = {
                let m0 = s.meta_snapshot();
                match d.agents.read().await.get(&m0.agent) {
                    Some(p) => d.spawn_hints(p, &m0),
                    None => Default::default(),
                }
            };
            let r = s
                .spawn_agent(
                    &cmd,
                    &envs,
                    native,
                    skip_replay,
                    d.mcp_servers(&sid),
                    Some(crate::session::SpawnCfg {
                        mode,
                        model: if cat_hit { None } else { model.clone() },
                        quiet: false,
                    }),
                    hints,
                )
                .await;
            // Supprimée pendant le spawn : tuer l'agent frais éventuel —
            // ni état ni event pour une session disparue.
            if !d.sessions.read().await.contains_key(&sid) {
                s.kill().await;
                return;
            }
            match r {
                Ok(true) => {
                    // Modèle catalogue-only demandé à la création : le
                    // session/new vient de tourner sur la valeur clampée
                    // par l'agent — close→override→load pour persister la
                    // vraie valeur dans le store provider AVANT de livrer
                    // le prompt initial. Membre du catalogue mais annoncée
                    // aussi (rare) : apply_spawn_config l'avait sautée —
                    // on l'applique par le chemin normal.
                    if let Some(m) = model.as_deref() {
                        if cat_hit {
                            // Création/fork : intention explicite —
                            // nouvelle chaîne de rejeu bornée.
                            s.reset_catalogue_reapply();
                            if d.catalogue_only(&s, m).await {
                                let _ = d.apply_catalogue_model(&s, m).await;
                            } else {
                                // Membre du catalogue mais non
                                // applicable (agent sans session/load)
                                // : la provenance « catalogue » posée
                                // avant le handshake ne doit pas
                                // survivre — meta reflète la valeur
                                // annoncée/clampée réellement retenue.
                                let snap = s.meta_snapshot();
                                let reported = snap
                                    .config_options
                                    .iter()
                                    .find(|o| o.id == "model")
                                    .map(|o| o.current_value.clone());
                                s.set_model_meta(reported, Some("announced".into()));
                                let _ = s.apply_spawn_config(None, Some(m), false).await;
                            }
                        }
                    }
                    // Fork ou autre spawn sur un sid neuf avec modèle
                    // catalogue : l'override a tourné sur l'ancien sid —
                    // rejouer contre le nouveau (no-op si déjà fait).
                    d.reapply_catalogue_if_new_sid(&s).await;
                    match deliver {
                        FreshDeliver::None => {}
                        FreshDeliver::UserPrompt(p) => {
                            // Ok(true) : endormie entre le spawn et la
                            // livraison — prompt en file, réveil à lancer.
                            if let Ok(true) = s.send_prompt(&p, false, false).await {
                                d.spawn_wake(&s, &sid);
                            }
                        }
                        FreshDeliver::Peer { peer, .. } => {
                            match s.send_peer_message(peer, false).await {
                                // Endormie entre-temps → en file + réveil.
                                Ok(true) => d.spawn_wake(&s, &sid),
                                Ok(false) => {}
                                Err(e) => s.emit(EventKind::Error {
                                    message: format!("delegated task: {e:#}"),
                                }),
                            }
                        }
                        FreshDeliver::Service { wrapped } => {
                            match s.send_peer_prompt(&wrapped, false).await {
                                // Endormie entre-temps → en file + réveil.
                                Ok(true) => d.spawn_wake(&s, &sid),
                                Ok(false) => {}
                                Err(e) => s.emit(EventKind::Error {
                                    message: format!("delegated task: {e:#}"),
                                }),
                            }
                        }
                    }
                }
                // Supplanté en douceur après le handshake (kill/rebind
                // tombé dans la fenêtre) : le nouveau cycle possède la
                // session — ni config, ni livraison, ni état.
                Ok(false) => {}
                Err(e) => {
                    let msg = format!("{e:#}");
                    let st = s.meta_snapshot().state;
                    // Une op concurrente a repris la main : kill/clear/
                    // rebind (supplant_mark dépassé), sleep (asleep) ou
                    // respawn déjà reparti — son état fait foi, ni event
                    // ni dead.
                    if s.supplant_mark() > gen0 || st == "asleep" || s.is_spawning() {
                        return;
                    }
                    // Mort naturelle pendant le spawn ("/bin/false" & co) :
                    // on_agent_exit a déjà posé dead + "agent process
                    // exited" — l'erreur de handshake apporte le pourquoi
                    // et s'émet quand même (mark_dead no-op si déjà dead).
                    s.emit(EventKind::Error {
                        message: format!("spawn failed: {msg}"),
                    });
                    s.mark_dead();
                    if let FreshDeliver::Peer { creator, .. } = deliver {
                        creator.emit(EventKind::Error {
                            message: format!("child session {sid} failed to start: {msg}"),
                        });
                    }
                }
            }
        });
    }

    pub(super) async fn h_events(
        self: &Arc<Self>,
        session: String,
        before_seq: Option<u64>,
        after_seq: Option<u64>,
        limit: u32,
        proto: Option<u32>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Borne individuelle réservée aux clients déclarant le
        // contrat (#465) : en dessous, les formes historiques sont
        // servies telles quelles — un vieux pair sans proto garde le
        // plafond legacy #421 et n'est pas surpris par des diffs
        // externalisés/tronqués qu'il n'a pas demandé.
        let cap = proto
            .map(|p| p >= proto::CLIENT_PROTO_COMPONENTS_LITE)
            .unwrap_or(false);
        // Lecture disque (seek + parse JSONL) hors de l'executor :
        // c'est LA requête de la chaîne connect→open côté client,
        // un journal à index vide la gèlerait sinon (item #227).
        let s2 = Arc::clone(&s);
        let (events, last, more) =
            tokio::task::spawn_blocking(move || -> Result<(Vec<proto::Event>, u64, bool)> {
                // after_seq présent → page ascendante (saut de recherche) ;
                // sinon page arrière classique (pagination scroll-up).
                let events = match after_seq {
                    Some(a) => s2.journal.read_page_after(&s2.dir, a, limit as usize)?,
                    None => s2.journal.read_page(&s2.dir, before_seq, limit as usize)?,
                };
                // Borne individuelle AVANT la page (proto ≥ LITE
                // seulement) : un seul event historique (vieux diff
                // inline >100 Ko, journaux d'avant l'externalisation
                // #302) suffisait à faire sauter la frame entière
                // (#465).
                let events = if cap {
                    cap_events(&s2.dir, events)
                } else {
                    events
                };
                // Borne OCTETS en plus du count : des events journalisés
                // avec de gros diffs/sorties (journaux d'avant
                // l'externalisation, #302) produisaient une réponse hi de
                // ~2 Mo qui monopolisait le fil NDJSON — head-of-line
                // blocking de tous les RPC de la connexion. La troncature
                // garde les events les plus proches du curseur et rend
                // `more` pour que le client continue sa pagination.
                let (events, more) = bound_events_page(events, after_seq.is_some());
                Ok((events, s2.journal.last_seq(), more))
            })
            .await
            .context("reading journal")??;
        Ok(json!({"events": events, "last_seq": last, "more": more}))
    }

    /// Plafonds du scan par appel : assez pour couvrir un gros journal en
    /// quelques aller-retours sans monopoliser la requête des minutes —
    /// le client relance avec le curseur `next_before` pour continuer.
    pub(super) async fn h_search_events(
        self: &Arc<Self>,
        session: String,
        query: String,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(json!({"matches": [], "next_before": 0, "done": true, "scanned": 0}));
        }
        // Scan multi-pages (jusqu'à SEARCH_SCAN_CAP events) hors
        // de l'executor — le parse JSONL synchrone gèlerait un
        // worker async pendant des secondes sur gros journal.
        let s2 = Arc::clone(&s);
        tokio::task::spawn_blocking(move || -> Result<Value> {
            const SEARCH_CHUNK: usize = 500;
            const SEARCH_SCAN_CAP: u64 = 20_000;
            // `limit` est client-contrôlé : sans borne haute, des
            // milliers de matches × ~250 o dépassaient le cap de frame
            // (#429). 200 suffisent à l'UI (pagination curseur).
            let want = (limit as usize).clamp(1, 200);
            // Budget OCTETS des matches (~40 Kio) : des extraits
            // vicinaux plus gros qu'estimé ne doivent pas faire
            // sauter la frame — le curseur `next_before` permet de
            // reprendre le scan là où la borne a coupé.
            const MATCH_BYTES: usize = 40 * 1024;
            let mut matches = Vec::new();
            let mut match_bytes = 0usize;
            let mut byte_full = false;
            let mut cursor = before_seq.filter(|b| *b > 0).unwrap_or(u64::MAX);
            let mut scanned = 0u64;
            let mut done = false;
            while !done && !byte_full && matches.len() < want && scanned < SEARCH_SCAN_CAP {
                let page = s2.journal.read_page(&s2.dir, Some(cursor), SEARCH_CHUNK)?;
                if page.is_empty() {
                    done = true;
                    break;
                }
                // cursor suit le dernier seq réellement examiné : arrêt
                // en pleine page (limit/cap) → next_before reprend sur
                // le reste non scanné de la page au lieu de la sauter.
                for ev in page.iter().rev() {
                    scanned += 1;
                    if let Some(excerpt) = match_excerpt(&ev.kind.searchable_text(), &needle, 60) {
                        let m = json!({
                            "seq": ev.seq,
                            "ts": ev.ts,
                            "type": ev.kind.type_tag(),
                            "excerpt": excerpt,
                        });
                        let sz = serde_json::to_string(&m)?.len();
                        if match_bytes + sz > MATCH_BYTES {
                            // Curseur NON avancé : next_before reprend
                            // sur ce seq — le match coupé est
                            // re-scanné à l'appel suivant.
                            byte_full = true;
                            break;
                        }
                        match_bytes += sz;
                        matches.push(m);
                    }
                    cursor = ev.seq;
                    if matches.len() >= want || scanned >= SEARCH_SCAN_CAP {
                        break;
                    }
                }
                // Page courte entièrement examinée → début du journal.
                if cursor == page[0].seq && page.len() < SEARCH_CHUNK {
                    done = true;
                }
            }
            Ok(json!({
                "matches": matches,
                "next_before": if cursor == u64::MAX { 0 } else { cursor },
                "done": done,
                "scanned": scanned,
            }))
        })
        .await
        .context("searching journal")?
    }

    /// Premier post du cycle courant : le journal ne contient que le
    /// cycle en cours (vidé à /clear, /new, rebind) → le premier
    /// `user_message` est par construction celui d'après le dernier
    /// reset — SAUF pour une session service : son premier
    /// `user_message` est le prompt de spawn (boilerplate de mission),
    /// et le « premier post utile » est le `user_message` suivant (ex.
    /// le post « [Backlog] item » de l'orchestrateur).
    /// `truncated: true` = la compaction a coupé la tête — le
    /// vrai premier post n'existe plus.
    pub(super) async fn h_first_post(self: &Arc<Self>, session: String) -> Result<Value> {
        use crate::journal::FirstPost;
        let s = self.get_session(&session).await?;
        let origin = s.meta_snapshot().origin;
        // Scan de tête borné (FIRST_POST_SCAN_MAX lignes) hors de
        // l'executor — même classe de blocage que events/search.
        let s2 = Arc::clone(&s);
        let fp =
            tokio::task::spawn_blocking(move || s2.journal.first_post(&s2.dir, origin.as_deref()))
                .await
                .context("first_post")??;
        Ok(match fp {
            FirstPost::Found(ev) => {
                let proto::EventKind::UserMessage {
                    text,
                    steer,
                    origin,
                    ..
                } = ev.kind
                else {
                    unreachable!() // Found ne porte que ce kind
                };
                // Le texte est intégral côté journal mais un post
                // peut être massif (collage de logs) — la réponse
                // reste sous le cap de frame (#429). Budget en
                // OCTETS SÉRISÉS : l'échappement JSON des " / \
                // / contrôles gonfle jusqu'à ~6× (revue #507).
                let text = crate::jsonutil::json_budget_truncate(&text, 40 * 1024);
                json!({"post": {"seq": ev.seq, "ts": ev.ts, "text": text, "steer": steer, "origin": origin}})
            }
            FirstPost::Truncated => json!({"post": null, "truncated": true}),
            FirstPost::Empty => json!({"post": null}),
        })
    }

    /// Remplace la liste d'étapes de la tâche (skill ac-steps /
    /// `acctl steps set`) — voir SessionSetSteps dans proto. La
    /// réponse porte la liste normalisée stockée.
    pub(super) async fn h_session_set_steps(
        self: &Arc<Self>,
        session: String,
        steps: Vec<proto::SessionStep>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let steps = s.set_steps(steps)?;
        Ok(json!({"steps": steps}))
    }

    /// Déclare le cwd « effectif » de la session (skill/outillage
    /// agent, `acctl cwd`) — voir SessionSetCwd dans proto. Persisté
    /// dans meta.json (`reported_cwd`) ; `cwd: null` efface. La
    /// réponse porte la valeur stockée.
    pub(super) async fn h_session_set_cwd(
        self: &Arc<Self>,
        session: String,
        cwd: Option<String>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let stored = s.set_reported_cwd(cwd)?;
        Ok(json!({"cwd": stored}))
    }

    /// Sysline injectée par un composant/outillage de confiance
    /// (quota-autopilot…) — voir SessionNotice dans proto. Pure
    /// ligne `system` au journal : ni process, ni état, ni réveil —
    /// le seul canal pour notifier une session "asleep" sans la
    /// relancer (send/peer_send la réveilleraient).
    pub(super) async fn h_session_notice(
        self: &Arc<Self>,
        session: String,
        code: String,
        text: String,
        params: Option<Value>,
    ) -> Result<Value> {
        // `code` devient la clé i18n `sys_<code>` côté client —
        // borné à l'alphabet des codes existants pour garder la
        // clé prévisible ; `text` reste le repli lisible.
        let code_ok = !code.is_empty()
            && code.len() <= 100
            && code
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !code_ok {
            anyhow::bail!("invalid notice code (want [a-z0-9_]{{1,100}})");
        }
        if text.trim().is_empty() || text.chars().count() > 1000 {
            anyhow::bail!("invalid notice text (1..=1000 chars)");
        }
        // `params` alimente l'interpolation i18n du client — un objet
        // JSON modeste suffit ; une charge utile arbitraire serait
        // persistée telle quelle dans le journal.
        if let Some(p) = &params {
            let ok = p.is_object()
                && serde_json::to_string(p)
                    .map(|s| s.len() <= 4096)
                    .unwrap_or(false);
            if !ok {
                anyhow::bail!("invalid notice params (object ≤ 4KB)");
            }
        }
        let s = self.get_session(&session).await?;
        s.emit(EventKind::sys(
            &code,
            params.unwrap_or_else(|| json!({})),
            text,
        ));
        Ok(json!({"session": session}))
    }

    pub(super) async fn h_queue_list(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
        Ok(json!({
            "queue": queue,
            "queue_trunc": queue_trunc,
            "steer_pending": steer_pending,
        }))
    }

    /// Page d'une entrée de file (#429) : `queue_list` tronque les
    /// textes pour tenir le cap de frame, mais `queue_edit` attend le
    /// texte INTÉGRAL — le client pagine ici (offset = octet source,
    /// `next_offset` null en fin) avant d'ouvrir l'éditeur, sinon la
    /// fin du message serait perdue à la sauvegarde.
    pub(super) async fn h_queue_get(
        self: &Arc<Self>,
        session: String,
        index: u64,
        offset: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let Some((text, next_offset, total_bytes)) =
            s.queue_entry_page(index as usize, offset as usize)
        else {
            anyhow::bail!("queue index out of range: {index}");
        };
        Ok(json!({
            "text": text,
            "next_offset": next_offset,
            "total_bytes": total_bytes,
        }))
    }

    /// Épinglés : pin idempotent + liste complète renvoyée dans chaque
    /// réponse (le client met à jour sans second appel — la liste est
    /// bornée à PINS_MAX, pas de pagination).
    pub(super) async fn h_pin_message(
        self: &Arc<Self>,
        session: String,
        seq: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let e = s.pin(seq)?;
        info!("session {session}: message #{seq} pinned");
        Ok(json!({"pin": e, "pinned": s.pins_snapshot()}))
    }

    pub(super) async fn h_unpin_message(
        self: &Arc<Self>,
        session: String,
        seq: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let ok = s.unpin(seq);
        Ok(json!({"ok": ok, "pinned": s.pins_snapshot()}))
    }

    pub(super) async fn h_list_pinned(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        Ok(json!({"pinned": s.pins_snapshot()}))
    }

    pub(super) async fn h_queue_edit(
        self: &Arc<Self>,
        session: String,
        index: u64,
        text: String,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        Ok(json!({"ok": s.queue_edit(index as usize, &text)}))
    }

    pub(super) async fn h_queue_drop(
        self: &Arc<Self>,
        session: String,
        index: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        Ok(json!({"ok": s.queue_remove(index as usize)}))
    }

    // Promote : tête de file + annule le tour courant = envoi forcé,
    // mais le reste de la file est préservé (≠ Cancel qui vide tout).
    pub(super) async fn h_queue_promote(
        self: &Arc<Self>,
        session: String,
        index: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let ok = s.queue_promote(index as usize);
        if ok {
            let _ = s.cancel().await;
        }
        Ok(json!({"ok": ok}))
    }

    /// queue_steer : sort l'entrée de la file et tente de l'injecter en
    /// steer dans le tour en cours — le tour n'est PAS annulé (≠
    /// promote). `delivered` : "steer" (injection lancée ; un refus
    /// tardif retombe en file, event système + prochain refresh),
    /// "sent" (plus de tour → livraison directe par le drain), "requeued"
    /// (refus rapide → remise à sa position), "held" (retenue — reason :
    /// compact|busy|asleep|waking|spawning|not_ready), "gone" (index périmé).
    /// `queue` est renvoyée à jour dans tous les cas.
    pub(super) async fn h_queue_steer(
        self: &Arc<Self>,
        session: String,
        index: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let (delivered, reason) = match s.steer_queued(index as usize).await {
            SteerOutcome::Steer => ("steer", None),
            SteerOutcome::Sent => ("sent", None),
            SteerOutcome::Requeued(e) => ("requeued", Some(e)),
            SteerOutcome::Held(r) => {
                // Session endormie : la promotion vaut intention
                // de livraison — le réveil normal drainera la
                // file (spawn_wake dédoublonne).
                if r == "asleep" {
                    self.spawn_wake(&s, &session);
                }
                ("held", Some(r.to_string()))
            }
            SteerOutcome::Gone => ("gone", None),
        };
        info!("session {session}: queue_steer[{index}] → {delivered}");
        let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
        Ok(json!({
            "delivered": delivered,
            "reason": reason,
            "queue": queue,
            "queue_trunc": queue_trunc,
            "steer_pending": steer_pending,
        }))
    }

    /// queue_clear : vide la file entière en une seule opération
    /// atomique (le drain est sous le lock de prompt_queue — pas de
    /// course avec un enqueue concurrent, contrairement à une boucle
    /// queue_drop côté client). Le tour en cours et les retenues ne
    /// sont pas touchés. Réponse {cleared, queue}.
    pub(super) async fn h_queue_clear(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let cleared = s.clear_queue();
        info!("session {session}: queue_clear → {cleared} entrie(s)");
        let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
        Ok(json!({
            "cleared": cleared,
            "queue": queue,
            "queue_trunc": queue_trunc,
            "steer_pending": steer_pending,
        }))
    }

    pub(super) async fn h_cancel(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        s.clear_queue();
        s.cancel().await?;
        Ok(json!({"cancelled": true}))
    }

    pub(super) async fn h_session_info(
        self: &Arc<Self>,
        session: String,
        proto: Option<u32>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let mut meta = s.meta_snapshot();
        // Même dérivation « wait » que list_sessions (idle/asleep
        // + waiter ac-wait vivant) — affichage seul, avec le
        // détail du waiter dans `meta.wait` (#189).
        let waiting = super::orch::acwait_live_waiters();
        derive_wait_state(&mut meta, &waiting, super::orch::now_secs());
        let mut meta_v = serde_json::to_value(&meta)?;
        // Catalogues élidés pour les clients proto ≥ CLIENT_PROTO_CATALOGS
        // (#421) : ~40-80 Ko de données quasi statiques par agent qui
        // faisaient de session_info une frame > cap. Le client les
        // récupère via `session_catalogs` (marqueur `catalogs_split`).
        // En dessous : meta complet, comportement historique.
        let split = proto.unwrap_or(0) >= proto::CLIENT_PROTO_CATALOGS;
        if split {
            elide_catalogs(&mut meta_v);
        }
        // Politique compact effective (session > agent > global) +
        // override session brut — additif : le client affiche
        // l'état dans le sélecteur du header et teinte la jauge
        // quand le seuil est franchi auto-compact coupé (#423).
        {
            let pol = s.compact_policy();
            meta_v["compact"] = json!({
                "enabled": pol.enabled,
                "at_tokens": pol.at_tokens,
                "at_pct": pol.at_pct,
                "timeout_secs": pol.effective_timeout_secs(),
                "override": s.compact_override_snapshot(),
            });
        }
        // Instantané rate limit provider (rate_limit_update) — additif,
        // null tant qu'aucun event agent n'en a rapporté (#460) : le
        // client en fait la jauge du header.
        meta_v["rate_limit"] = serde_json::to_value(s.rate_limit_snapshot())?;
        let (queue, queue_trunc, steer_pending) = s.queue_snapshot_full();
        let mut out = json!({
            "meta": meta_v,
            "pending": s.pending_requests(),
            "alive": s.is_alive(),
            "queue": queue,
            "queue_trunc": queue_trunc,
            "steer_pending": steer_pending,
            "last_seq": s.journal.last_seq(),
            "steps": s.steps_snapshot(),
        });
        if split {
            out["catalogs_split"] = json!(true);
        }
        Ok(out)
    }

    /// Catalogues élidés de `session_info` (#421) : endpoint dédié,
    /// borné — les descriptions de schémas MCP peuvent eux-mêmes être
    /// grosses ; la borne garantit une frame sous le cap.
    /// `if_version` = `version` d'un fetch précédent → `{"unchanged":
    /// true}` quand le contenu n'a pas bougé (#551) : ~39 Ko évités à
    /// chaque réouverture à froid d'une session dont agent/modèle/
    /// commandes/options sont inchangés.
    pub(super) async fn h_session_catalogs(
        self: &Arc<Self>,
        session: String,
        if_version: Option<String>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let meta = s.meta_snapshot();
        let mut v = json!({
            "available_commands": meta.available_commands,
            "config_options": meta.config_options,
            "available_models": meta.available_models,
            "advisor_models": meta.advisor_models,
        });
        bound_catalogs(&mut v);
        // Empreinte du contenu réellement servi (post-borne) : tout
        // changement d'agent/modèle/commandes/options la fait varier —
        // pas de flag dirty à maintenir. Le coût (~39 Ko hashés) est
        // négligeable devant le transfert évité.
        let version = catalogs_version(&v);
        if if_version.as_deref() == Some(version.as_str()) {
            return Ok(json!({"unchanged": true, "version": version}));
        }
        v["version"] = json!(version);
        Ok(v)
    }

    pub(super) async fn h_set_mode(
        self: &Arc<Self>,
        session: String,
        mode: String,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        s.set_mode(&mode).await?;
        Ok(json!({"mode": mode}))
    }

    pub(super) async fn h_set_model(
        self: &Arc<Self>,
        session: String,
        model: String,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        if self.catalogue_only(&s, &model).await {
            // Action explicite : nouvelle chaîne de rejeu bornée.
            s.reset_catalogue_reapply();
            if s.is_alive() {
                self.apply_catalogue_model(&s, &model).await?;
            } else {
                // Endormie/morte : stage — le prochain respawn
                // rejoue l'override (comme les valeurs
                // annoncées qui attendent le réveil).
                self.stage_catalogue_model(&s, &model);
            }
            let applied = s.meta_snapshot().model.unwrap_or(model);
            return Ok(json!({"model": applied}));
        }
        s.set_model(&model).await?;
        // Valeur effective post-résolution (peut différer de la
        // demande : "swe-2" → "swe-2-high").
        let applied = s.meta_snapshot().model.unwrap_or(model);
        Ok(json!({"model": applied}))
    }

    /// Modèle advisor de la session : persisté dans meta puis appliqué
    /// par respawn — la valeur n'est lue par l'agent qu'au spawn
    /// (`advisorModel` via `_meta` → `--settings`), un process vivant
    /// doit donc être recyclé (kill + session/load). Session endormie :
    /// le choix est persisté et s'appliquera au prochain réveil.
    pub(super) async fn h_set_advisor(
        self: &Arc<Self>,
        session: String,
        advisor: String,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        let agent = s.meta_snapshot().agent;
        let profile = self
            .agents
            .read()
            .await
            .get(&agent)
            .cloned()
            .with_context(|| format!("unknown agent: {agent}"))?;
        if profile.advisor_models.is_empty() {
            anyhow::bail!("profile « {agent} » does not declare an advisor (advisor_models)");
        }
        // "" = retour au défaut du profil/agent (meta.advisor
        // → None, aucune injection _meta) ; "off" = désactivation
        // explicite ; sinon valeur parmi advisor_models.
        let advisor = advisor.trim().to_string();
        if !advisor.is_empty() && advisor != "off" && !profile.advisor_models.contains(&advisor) {
            anyhow::bail!(
                "unknown advisor: {advisor} (expected: default, off or {:?})",
                profile.advisor_models
            );
        }
        s.set_advisor_meta((!advisor.is_empty()).then_some(advisor.clone()));
        if s.is_alive() || s.is_spawning() {
            // Guard avant le kill — continuité de place pendant la
            // fenêtre kill → respawn (#536 review).
            let slot = self.ensure_respawn_slots(&s).await?;
            s.kill_for_respawn().await;
            self.respawn_with_slot(&s, true, slot).await?;
        }
        let shown = if advisor.is_empty() {
            "default"
        } else {
            advisor.as_str()
        };
        s.emit(EventKind::sys(
            "advisor_set",
            serde_json::json!({ "advisor": shown }),
            format!("advisor → {shown}"),
        ));
        Ok(json!({"advisor": advisor}))
    }

    pub(super) async fn h_set_config_option(
        self: &Arc<Self>,
        session: String,
        config_id: String,
        value: String,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Les valeurs catalogue-only passent par le side-channel,
        // jamais par session/set_config_option (refus ACP garanti).
        // L'option modèle peut être adressée par son id ACP ou sa
        // catégorie « model » — les deux déclenchent l'override.
        let is_model_cfg = config_id == "model" || {
            let m = s.meta_snapshot();
            m.config_options.iter().any(|o| {
                (o.id == config_id || o.category == config_id)
                    && (o.id == "model" || o.category == "model")
            })
        };
        if is_model_cfg && self.catalogue_only(&s, &value).await {
            s.reset_catalogue_reapply();
            if s.is_alive() {
                self.apply_catalogue_model(&s, &value).await?;
            } else {
                self.stage_catalogue_model(&s, &value);
            }
            let applied = s.meta_snapshot().model.unwrap_or(value);
            return Ok(json!({"config": config_id, "value": applied}));
        }
        s.set_config_option(&config_id, &value).await?;
        // #471 — valeur effective : meta fait foi (rapporté quand
        // l'agent l'a communiqué, demandé sinon) — le client aligne
        // son affichage dessus au lieu de deviner la demande.
        let applied = {
            let m = s.meta_snapshot();
            if is_model_cfg {
                m.model.unwrap_or(value)
            } else {
                m.config_options
                    .iter()
                    .find(|o| o.id == config_id || o.category == config_id)
                    .map(|o| o.current_value.clone())
                    .unwrap_or(value)
            }
        };
        Ok(json!({"config": config_id, "value": applied}))
    }

    pub(super) async fn h_respond(
        self: &Arc<Self>,
        session: String,
        request_id: String,
        option_id: Option<String>,
        answer: Option<Value>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        s.respond(&request_id, option_id.as_deref(), answer.as_ref())?;
        Ok(json!({"responded": request_id}))
    }

    pub(super) async fn h_rename_session(
        self: &Arc<Self>,
        session: String,
        title: String,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        s.rename(&title).await;
        Ok(json!({"title": title}))
    }

    pub(super) async fn h_set_session_group(
        self: &Arc<Self>,
        session: String,
        group: Option<String>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        s.set_group(group.clone()).await;
        Ok(json!({"group": group}))
    }

    /// Surcharge d'organisation `display_parent` — purement cosmétique
    /// (meta.json, jamais `spawned_by`). `parent` : null = suivi
    /// spawned_by, "" = détachée, id = enfant de cette session — la
    /// cible doit exister ici et la liaison ne doit pas refermer un
    /// cycle de l'arbre d'affichage (même règle `tree_parent` que la
    /// sidebar ; le client refuse déjà ces cibles au survol, ceci est
    /// le garde-fou côté autorité).
    pub(super) async fn h_set_session_parent(
        self: &Arc<Self>,
        session: String,
        parent: Option<String>,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Validation + écriture sous le MÊME write-lock : deux
        // reparentages croisés concurrents (A→B pendant que B→A) ne
        // peuvent plus se valider mutuellement sur des metas
        // pré-écriture puis refermer un cycle — le second attend le
        // premier et voit sa valeur déjà posée via meta_snapshot.
        // `set_display_parent` est synchrone (meta + meta.json) : pas
        // d'`.await` sous le guard.
        let sessions = self.sessions.write().await;
        if let Some(pid) = parent.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            if pid == session {
                anyhow::bail!("a session cannot be its own display parent");
            }
            if !sessions.contains_key(pid) {
                anyhow::bail!("unknown parent session: {pid}");
            }
            // Marche des ancêtres d'affichage de la cible : atteindre
            // `session` créerait un cycle (le `seen` rend la marche
            // anti-cycle sur une meta déjà corrompue).
            let mut seen = std::collections::HashSet::new();
            let mut cur = sessions.get(pid).map(|t| t.meta_snapshot());
            while let Some(m) = cur {
                let Some(p) = m.tree_parent().map(str::to_string) else {
                    break;
                };
                if p == session {
                    anyhow::bail!("display parent would create a cycle");
                }
                if !seen.insert(p.clone()) {
                    break;
                }
                cur = sessions.get(&p).map(|t| t.meta_snapshot());
            }
        }
        s.set_display_parent(parent);
        drop(sessions);
        Ok(json!({"parent": s.meta_snapshot().display_parent}))
    }

    pub(super) async fn h_delete_session(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Suppression pendant l'override : le respawn final
        // d'apply spawnerait un process orphelin (session
        // sortie du registre, dir supprimé). Refus propre —
        // apply vérifie aussi contains_key avant de respawner.
        if s.catalogue_override_active() {
            anyhow::bail!("catalogue override in progress — try again in a moment");
        }
        // Spawn en vol : invalider la génération fait avorter le
        // handshake immédiatement (kill simple = rien à tuer tant
        // que l'enfant n'est pas posé — il finirait session/new
        // pour être tué après coup).
        if s.is_spawning() {
            s.kill_for_respawn().await;
        } else {
            s.kill().await;
        }
        // Event terminal : les clients abonnés apprennent la
        // suppression avant que le flux ne se ferme.
        s.emit_ephemeral(proto::EventKind::SessionDeleted {});
        self.sessions.write().await.remove(&session);
        // Surcharges display_parent des autres sessions pointant la
        // supprimée : la référence devient orpheline (l'arbre la
        // traiterait déjà racine) — on la purge pour revenir au suivi
        // spawned_by plutôt que garder un id mort dans meta.json.
        {
            let sessions = self.sessions.read().await;
            for other in sessions.values() {
                if other.meta_snapshot().display_parent.as_deref() == Some(session.as_str()) {
                    other.set_display_parent(None);
                }
            }
        }
        // Waiters ac-wait de la session : annulés ici — sinon
        // le worker survivant pinguerait une session morte à
        // sa prochaine échéance (send en échec, loggé).
        super::orch::acwait_cancel_session(&session);
        // Stats d'usage (#448) : dernier scan du journal avant que le
        // dossier disparaisse — une session créée puis supprimée entre
        // deux passages du janitor perdrait sinon tout son historique,
        // et la dernière tranche d'une session déjà scannée serait
        // perdue. L'agent est tué : le journal est figé, le scan est
        // cohérent. Meilleur effort : un échec ne bloque pas la
        // suppression.
        {
            let m = s.meta_snapshot();
            let target: crate::usage::ScanTarget = (
                m.id.clone(),
                s.dir.clone(),
                m.agent.clone(),
                m.model.clone(),
            );
            let u = self.usage.clone();
            match tokio::task::spawn_blocking(move || u.scan_targets(&[target])).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!("usage final scan {session}: {e:#}"),
                Err(e) => warn!("usage final scan {session}: join: {e}"),
            }
        }
        // Un remove_dir_all en échec laisse meta.json sur
        // disque → la session ressuscite « interrompue » au
        // prochain boot du démon (orphelins post-restart,
        // item #250). Loggé : la GC orchestrateur la reprend.
        if let Err(e) = std::fs::remove_dir_all(&s.dir) {
            warn!("session {session}: remove_dir_all {}: {e}", s.dir.display());
        }
        // Pièces jointes du composer : <cwd>/.ac-uploads/<sid>/
        // part avec la session (le client ne peut plus écrire —
        // session morte). Borné au sous-dossier exact : les
        // autres sessions partagent .ac-uploads.
        purge_session_uploads(&s.meta_snapshot().cwd, &session);
        info!("session deleted: {session}");
        Ok(json!({"deleted": session}))
    }

    pub(super) async fn h_kill_session(self: &Arc<Self>, session: String) -> Result<Value> {
        let s = self.get_session(&session).await?;
        // Kill pendant l'override : no-op sur process déjà mort
        // puis le respawn final de apply ressusciterait la
        // session — kill silencieusement annulé.
        if s.catalogue_override_active() {
            anyhow::bail!("catalogue override in progress — try again in a moment");
        }
        if s.is_spawning() {
            // Kill pendant un spawn en vol (création async,
            // réveil, resume) : aucun enfant à tuer ou handshake
            // en cours — le kill simple laisserait le spawn
            // livrer un agent vivant après l'ordre de mort.
            // Invalider la génération fait échouer le spawn
            // ("supplanté") ; on_agent_exit se taira donc →
            // l'état dead est posé ici explicitement.
            s.kill_for_respawn().await;
            s.mark_dead();
        } else {
            s.kill().await;
        }
        info!("agent killed: {session}");
        Ok(json!({"killed": session}))
    }

    // Subscribe est géré par la couche connexion (streaming)
    pub(super) async fn h_subscribe(
        self: &Arc<Self>,
        session: String,
        after_seq: u64,
    ) -> Result<Value> {
        let s = self.get_session(&session).await?;
        Ok(json!({"subscribed": session, "after_seq": after_seq, "last_seq": s.journal.last_seq()}))
    }
}

/// Livraison post-spawn d'une session fraîche — voir `Daemon::spawn_fresh`.
/// Le prompt n'est livré qu'une fois l'agent prêt (handshake terminé) ;
/// les envois arrivés entre-temps en file passent avant lui (FIFO).
pub(super) enum FreshDeliver {
    /// Rien à livrer (attach simple).
    None,
    /// Prompt initial de new_session — envoi utilisateur standard.
    UserPrompt(String),
    /// Délégation peer_spawn : message pair à métadonnées complètes —
    /// le PeerMessage cible n'est journalisé qu'à la remise effective
    /// du prompt initial (#472) ; la créatrice est notifiée en cas
    /// d'échec du spawn.
    Peer {
        peer: crate::session::PeerDelivery,
        creator: Arc<Session>,
    },
    /// Prompt initial d'une session « service » (origin) : wrappé de la
    /// provenance comme un message pair, même livraison — mais le
    /// user_message badgé est journalisé à la création (rien à réémettre
    /// au drain) et il n'y a pas de session créatrice à notifier en cas
    /// d'échec du spawn.
    Service { wrapped: String },
}

/// Dérivation « wait » à l'affichage : `idle` → `wait`, `asleep` →
/// `wait-asleep` quand un waiter ac-wait vivant existe (le ping le
/// réveillera). L'état dérivé `wait-asleep` conserve la distinction
/// idle/asleep : le client garde ses gardes « endormie » (pas
/// d'auto-resume à la consultation, bouton sleep, vue Repos) tout en
/// voyant l'attente instrumentée et son détail `meta.wait` (#222).
/// `meta.state` interne n'est jamais touché — la dérivation vit
/// uniquement dans les sérialisations list_sessions/session_info.
fn derive_wait_state(
    m: &mut SessionMeta,
    waiting: &std::collections::HashMap<String, super::orch::AcwaitWait>,
    now: f64,
) {
    let derived = match m.state.as_str() {
        "idle" => "wait",
        "asleep" => "wait-asleep",
        _ => return,
    };
    if let Some(w) = waiting.get(m.id.as_str()) {
        m.state = derived.into();
        m.wait = Some(proto::WaitInfo {
            secs: w.started.map(|st| (now - st).max(0.0)).unwrap_or(0.0),
            name: w.name.clone(),
            timeout: w.timeout,
        });
    }
}

/// Champs « catalogue » du SessionMeta : annonces quasi statiques par
/// agent (commandes slash, options de config, modèles, advisors)
/// dupliquées dans CHAQUE entrée de liste — ~40-80 Ko/session qui
/// faisaient exploser les frames (#421 : session_info 88 Ko, pages
/// `list_sessions_page` de 400 Ko). Les listes les élaguent (elles ne
/// servent qu'à la sidebar) ; `session_info` les sépare via
/// `session_catalogs` pour les clients proto ≥ CLIENT_PROTO_CATALOGS.
const CATALOG_KEYS: [&str; 4] = [
    "available_commands",
    "config_options",
    "available_models",
    "advisor_models",
];

/// Remplace les clés catalogue par `[]` — tableau vide plutôt
/// qu'absent : les types TS les déclarent requis et un `.length`
/// sur `undefined` casserait un rendu de liste.
fn elide_catalogs(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        for k in CATALOG_KEYS {
            o.insert(k.into(), json!([]));
        }
    }
}

/// Borne OCTETS des catalogues `session_catalogs` (#421) : les
/// descriptions de schémas MCP peuvent eux-mêmes dépasser le cap de
/// frame — la réponse reste sous ~44 Kio par dégradation progressive :
/// retrait des textes (`description`/`hint`), troncature des tableaux,
/// puis vidage en dernier recours (sélecteurs vides plutôt qu'une
/// frame rejetée).
fn bound_catalogs(v: &mut Value) {
    const BUDGET: usize = 44 * 1024;
    let fits = |v: &Value| {
        serde_json::to_string(v)
            .map(|s| s.len() <= BUDGET)
            .unwrap_or(false)
    };
    if fits(v) {
        return;
    }
    strip_catalog_text(v);
    if fits(v) {
        return;
    }
    if let Some(o) = v.as_object_mut() {
        for val in o.values_mut() {
            if let Some(a) = val.as_array_mut() {
                a.truncate(24);
            }
        }
    }
    if !fits(v) {
        if let Some(o) = v.as_object_mut() {
            for val in o.values_mut() {
                *val = json!([]);
            }
        }
    }
}

/// Version courte du corps `session_catalogs` (#551) : empreinte du
/// JSON servi — `if_version` identique → `{"unchanged": true}`.
/// `DefaultHasher::new()` est déterministe (clés nulles) : la version
/// survit aux rechargements et reste comparable d'une ouverture à
/// l'autre. Même motif que l'empreinte orch de `pr_list_version`.
fn catalogs_version(v: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(v).unwrap_or_default().hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Retire récursivement les champs texte les plus lourds des items de
/// catalogue (`description`, `hint`, `label`) — noms/valeurs conservés.
fn strip_catalog_text(v: &mut Value) {
    match v {
        Value::Object(o) => {
            for (k, val) in o.iter_mut() {
                if matches!(k.as_str(), "description" | "hint" | "label") {
                    *val = json!("");
                } else {
                    strip_catalog_text(val);
                }
            }
        }
        Value::Array(a) => {
            for item in a.iter_mut() {
                strip_catalog_text(item);
            }
        }
        _ => {}
    }
}

/// Borne OCTETS d'une réponse `session/list` relayée (#429) : la
/// charge est agent-contrôlée (un agent peut lister des centaines de
/// sessions natives avec titres/descriptions). Dégradation :
/// troncature du plus grand tableau tant que la frame dépasse
/// ~44 Kio ; une entrée unique géante voit ses longues chaînes
/// réduites ; au pire la liste est vidée — une frame rejetée par le
/// cap serait pire qu'une liste partielle.
fn bound_native_list(v: &mut Value) {
    const BUDGET: usize = 44 * 1024;
    let fits = |v: &Value| {
        serde_json::to_string(v)
            .map(|s| s.len() <= BUDGET)
            .unwrap_or(false)
    };
    if fits(v) {
        return;
    }
    // Réponse = tableau racine (session/list peut être une liste
    // nue) : troncature directe, puis mêmes replis que le cas objet.
    let root_array = v.is_array();
    if root_array {
        loop {
            if fits(v) {
                return;
            }
            let done = match v.as_array_mut() {
                Some(a) if a.len() > 1 => {
                    a.pop();
                    false
                }
                _ => true,
            };
            if done {
                break;
            }
        }
    } else {
        // Clé du plus grand tableau racine (sessions/items…).
        let big_key = v.as_object().and_then(|o| {
            o.iter()
                .filter(|(_, x)| x.is_array())
                .max_by_key(|(_, x)| x.as_array().map(|a| a.len()).unwrap_or(0))
                .map(|(k, _)| k.clone())
        });
        if let Some(k) = big_key {
            loop {
                if fits(v) {
                    return;
                }
                let done = match v
                    .as_object_mut()
                    .and_then(|o| o.get_mut(&k))
                    .and_then(|x| x.as_array_mut())
                {
                    Some(a) if a.len() > 1 => {
                        a.pop();
                        false
                    }
                    _ => true,
                };
                if done {
                    break;
                }
            }
        }
    }
    if fits(v) {
        return;
    }
    // Dernier recours : chaînes longues réduites partout.
    cap_long_strings(v, 4 * 1024);
    if fits(v) {
        return;
    }
    // Incompressible : liste vide plutôt qu'une frame rejetée.
    if root_array {
        *v = json!([]);
    } else if let Some(o) = v.as_object_mut() {
        for val in o.values_mut() {
            if val.is_array() {
                *val = json!([]);
            }
        }
    }
}

/// Remplace récursivement les chaînes > `max` par une troncature
/// bornée (frontière UTF-8 + « … »).
fn cap_long_strings(v: &mut Value, max: usize) {
    match v {
        Value::String(s) => {
            if s.len() > max {
                let mut end = max;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
                s.push('…');
            }
        }
        Value::Array(a) => {
            for item in a.iter_mut() {
                cap_long_strings(item, max);
            }
        }
        Value::Object(o) => {
            for val in o.values_mut() {
                cap_long_strings(val, max);
            }
        }
        _ => {}
    }
}

/// Titre par défaut d'une session créée sans titre explicite (#437) :
/// 1re ligne du prompt initial quand il existe (service/CLI — même
/// règle que h_peer_spawn), sinon le nom du dossier de travail.
/// « session » ×N était illisible en sidebar ; le repli final ne sert
/// que pour un cwd sans composant de nom (ex. "/").
fn default_session_title(prompt: Option<&str>, cwd: &str) -> String {
    if let Some(p) = prompt {
        let t: String = p
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(48)
            .collect();
        if !t.is_empty() {
            return t;
        }
    }
    std::path::Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "session".into())
}

/// Budget OCTETS d'une page `list_sessions_page` en plus du count :
/// les SessionMeta (commandes, options, modèles…) pèsent ~30 Ko pièce
/// — une page de 25 entrées faisait ~750 Ko de frame NDJSON
/// indivisible, re-téléchargée à chaque poll sur les connexions
/// lentes (#415). La borne en octets rend la pagination robuste quelle
/// que soit la corpulence des metas ; toujours au moins une entrée
/// par page.
const SESSION_PAGE_BYTES: usize = 48 * 1024;

/// Budget OCTETS de la réponse `list_sessions_delta` (#564) : sous
/// proto::MAX_FRAME_BYTES (64 Kio) avec l'enveloppe — le diff
/// changed+removed est tronqué (`more`) plutôt que de produire une
/// frame rejetée quand beaucoup de sessions bougent d'un coup.
const SESSION_DELTA_BYTES: usize = 44 * 1024;

/// Pas de quantification de `wait.secs` pour la `rev` (#564) : l'âge
/// du waiter est recalculé à chaque sérialisation — sans quantification
/// une session garée sous ac-wait serait « changée » à chaque tick et
/// le delta ne gagnerait rien sur elle. Compromis assumé : l'âge servi
/// (précis) peut diverger de la rev d'un pas, donc une entrée dont
/// SEUL wait.secs bouge n'est pas resservie — le tooltip « depuis N s »
/// peut afficher une valeur figée jusqu'à ~30 s pendant la première
/// minute (puis `fmtDur` passe à la minute et l'écart devient
/// invisible). Le coût : ~1 refresh de meta par tranche de 30 s sur
/// les sessions garées — négligeable vs le tick à l'état inchangé.
const WAIT_SECS_REV_BUCKET: f64 = 30.0;

/// Révision courte d'une entrée de liste (#564) : empreinte du JSON
/// réellement servi — `if_version` par session pour le delta
/// `list_sessions_delta`. `DefaultHasher::new()` est déterministe
/// (clés nulles) et serde_json trie les clés d'objet (Map = BTreeMap,
/// pas de feature preserve_order) : la rev survit aux rechargements
/// et reste comparable d'une ouverture à l'autre. Même motif que
/// `catalogs_version`/`pr_list_version`. `wait.secs` est quantifié
/// (cf. WAIT_SECS_REV_BUCKET) — seul champ volatile à la
/// sérialisation ; tout autre champ (state, last_event_ts, queue_len,
/// alive, context_used…) est un vrai changement et invalide sa
/// session seule.
pub(super) fn session_rev(v: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let body = match v.pointer("/wait/secs").and_then(Value::as_f64) {
        Some(secs) => {
            let mut nv = v.clone();
            if let Some(o) = nv.pointer_mut("/wait").and_then(Value::as_object_mut) {
                o.insert("secs".into(), json!((secs / WAIT_SECS_REV_BUCKET).floor()));
            }
            serde_json::to_string(&nv).unwrap_or_default()
        }
        None => serde_json::to_string(v).unwrap_or_default(),
    };
    body.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Calcule le diff `list_sessions_delta` (#564) sur une liste déjà
/// triée : `known` = id → rev côté client. Retourne
/// `(sessions, removed, more)` — sessions = entrées ajoutées/
/// modifiées dans l'ordre servi, removed = ids disparus (triés),
/// more = la borne `budget` a tronqué le diff (le client ré-applique
/// puis re-demande avec ses rev fraîches jusqu'à `more: false`).
/// La borne s'applique à l'ENSEMBLE removed+sessions : la première
/// entrée peut dépasser le budget seulement si AUCUN item du diff
/// n'a encore été émis — sinon une réponse faite d'ids supprimés
/// plus une grosse meta pathologique dépasserait la frame (#564
/// revue). `more` garantit la progression : au moins un item du
/// diff tient toujours dans la borne.
pub(super) fn sessions_delta_diff(
    list: &[(SessionMeta, Arc<Session>)],
    known: &std::collections::HashMap<String, String>,
    budget: usize,
) -> Result<(Vec<Value>, Vec<String>, bool)> {
    // Ids courants — calculés depuis les metas seules (pas besoin
    // de sérialiser pour le diff des suppressions).
    let current: std::collections::HashSet<&str> =
        list.iter().map(|(m, _)| m.id.as_str()).collect();
    // Suppressions : ids connus absents de la liste courante,
    // triés pour une réponse déterministe.
    let mut removed: Vec<String> = known
        .keys()
        .filter(|id| !current.contains(id.as_str()))
        .cloned()
        .collect();
    removed.sort();
    // Sessions ajoutées/modifiées dans l'ordre de tri servi ; la
    // borne octets s'applique à l'ensemble de la réponse (removed
    // puis sessions) — `more` couvre les deux files.
    let mut sessions: Vec<Value> = Vec::new();
    let mut removed_out: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let mut more = false;
    for id in &removed {
        let sz = id.len() + 4;
        if !removed_out.is_empty() && bytes + sz > budget {
            more = true;
            break;
        }
        bytes += sz;
        removed_out.push(id.clone());
    }
    if !more {
        for (m, s) in list {
            let v = session_entry_json(m, s)?;
            let rev = v
                .get("rev")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if known.get(&m.id).map(String::as_str) == Some(rev.as_str()) {
                continue;
            }
            let sz = serde_json::to_string(&v)?.len() + 4;
            // Hors borne toléré seulement pour le TOUT premier item
            // du diff (garantie de progression, miroir de la page) —
            // `bytes` inclut déjà les `removed` servis.
            if !(sessions.is_empty() && removed_out.is_empty()) && bytes + sz > budget {
                more = true;
                break;
            }
            bytes += sz;
            sessions.push(v);
        }
        // `removed` tronquée OU sessions tronquées → plus à servir.
        more = more || removed_out.len() < removed.len();
    }
    Ok((sessions, removed_out, more))
}

/// Entrée de liste complète : meta sérialisée + joints runtime
/// (`last_event_ts`, `queue_len`, `alive`), catalogues élagués,
/// garde-fou minimal par entrée (#421) et `rev` (#564) — le `rev` est
/// calculé AVANT son insertion : l'empreinte couvre le contenu servi,
/// pas la clé qui le porte (le client la renvoie dans `known`, le
/// démon la recalcule à l'identique).
fn session_entry_json(m: &SessionMeta, s: &Arc<Session>) -> Result<Value> {
    let mut v = session_meta_json(m, s)?;
    // Garde-fou par entrée (#421) : la borne `!sessions.is_empty()`
    // laisse passer la PREMIÈRE entrée quelle que soit sa taille —
    // une meta pathologique produisait des pages de 400 Ko,
    // frames rejetées par le cap. Au-delà du budget, on réduit
    // aux scalaires essentiels : une entrée ne doit JAMAIS à
    // elle seule dépasser la frame.
    if serde_json::to_string(&v)?.len() > SESSION_PAGE_BYTES {
        v = minimal_session_json(m, s)?;
    }
    let rev = session_rev(&v);
    if let Some(o) = v.as_object_mut() {
        o.insert("rev".into(), json!(rev));
    }
    Ok(v)
}

/// Méta réduite aux scalaires — garde-fou par entrée (#421) : même
/// élaguée, une meta pathologique (titre/geants champs) ne doit
/// JAMAIS à elle seule dépasser le budget page, sinon la pagination
/// est impossible par construction. Les tableaux/objets (catalogues
/// déjà vides, last_error, wait…) sont sacrifiés — la fiche session
/// complète reste disponible via session_info.
fn minimal_session_json(m: &SessionMeta, s: &Arc<Session>) -> Result<Value> {
    let mut v = session_meta_json(m, s)?;
    if let Some(o) = v.as_object_mut() {
        o.retain(|_, val| val.is_string() || val.is_number() || val.is_boolean() || val.is_null());
    }
    Ok(v)
}

/// Sérialisation d'une meta de liste : la meta persistée ne porte pas
/// l'activité du journal — `last_event_ts` (dernier event, ISO-8601) est
/// jointe ici pour le prefetch client (#419). Additif côté wire : les
/// vieux clients l'ignorent, les vieux démons ne l'émettent pas.
/// Les catalogues sont élagués (cf. CATALOG_KEYS).
fn session_meta_json(m: &SessionMeta, s: &Arc<Session>) -> Result<Value> {
    let mut v = serde_json::to_value(m)?;
    let ts = last_event_ts(s);
    if !ts.is_empty() {
        if let Some(o) = v.as_object_mut() {
            o.insert("last_event_ts".into(), json!(ts));
        }
    }
    // File de prompts en attente (#524) : la sidebar compose l'état
    // affiché (ex. compacting + file) sans queue_list par session —
    // scalaire additif, absent quand la file est vide.
    let qlen = s.queue_len();
    if qlen > 0 {
        if let Some(o) = v.as_object_mut() {
            o.insert("queue_len".into(), json!(qlen));
        }
    }
    // Vivant runtime (#545) : ni state ni last_error ne suffisent à le
    // redéduire côté client (process présent ET backend non mort) — le
    // reconcile de la session ouverte s'en sert pour détecter une
    // divergence puis re-sonder session_info. Booléen → il survit à
    // minimal_session_json ; additif wire (vieux clients ignorent,
    // vieux démons ne l'émettent pas).
    if let Some(o) = v.as_object_mut() {
        o.insert("alive".into(), json!(s.is_alive()));
    }
    // Listes seulement (session_info ne passe pas par ici) : les
    // catalogues dupliqués par session ne servent pas à la sidebar —
    // ils sont récupérés à la demande (session_catalogs / fiche).
    elide_catalogs(&mut v);
    Ok(v)
}

/// Borne individuelle par event (#465) : `bound_events_page` garantit
/// au moins un event par page — sans borne propre, UN event
/// historique (diff inline ~107 Ko des journaux d'avant
/// l'externalisation #302, user_message de 500 ko collés #512)
/// faisait sauter `MAX_FRAME_BYTES`. Trois étages :
/// 1. externalisation lazy des gros `diff` des tool calls vers un
///    blob — même contrat qu'à l'écriture (`diff` = extrait,
///    `diff_blob`/`diff_size` renseignés, le client sait déjà les
///    rendre et `get_blob` les ressert) ;
/// 2. externalisation lazy du plus gros champ texte de l'event
///    (`externalized` : blob + extrait — user_message/agent_text/
///    peer_message… jamais plus d'omission définitive) ;
/// 3. filet générique `fit_json_budget` : toute chaîne restante est
///    tronquée avec marqueur '…' ; si même le plancher ne tient pas,
///    l'event est remplacé par un marqueur `error` borné.
///
/// `budget` = taille sérielle max de l'event seul : 32 Kio pour une
/// page `events` (plusieurs events + enveloppe sous ~48 Kio), ~56 Kio
/// pour un push (frame 64 Kio — ne pas dégrader les events 32-64 Kio
/// qui tenaient déjà). `send_push` réutilise ce traitement : un event
/// historique/payload ne doit JAMAIS devenir un `event_omitted` —
/// l'omission n'est plus que le dernier recours d'une structure
/// infaisable.
pub(super) fn cap_event(
    dir: &std::path::Path,
    mut ev: proto::Event,
    budget: usize,
) -> proto::Event {
    if serde_json::to_string(&ev).map(|s| s.len()).unwrap_or(0) <= budget {
        return ev;
    }
    // Snapshots d'état non bornés (journaux d'avant #523 — le journal
    // n'en écrit plus depuis) : la forme compacte de dénombrement
    // remplace le payload — la troncature générique détruirait la
    // structure sans garantie de tenir le plancher. Le pipeline
    // continue ensuite : params.model est agent-contrôlé et borné à
    // la source, mais un reliquat hors budget retombe sur le filet
    // générique plutôt que de ressortir tel quel.
    if let Some(k) = crate::session::catalog_snapshot(&ev.kind) {
        ev.kind = k;
        ev.externalized = None;
    }
    externalize_event_diff(dir, &mut ev);
    // Le diff externalisé peut déjà suffire — ne pas externaliser un
    // second champ pour rien.
    if serde_json::to_string(&ev).map(|s| s.len()).unwrap_or(0) > budget {
        externalize_event_payload(dir, &mut ev, budget);
    }
    if let Ok(v) = serde_json::to_value(&ev) {
        if let Some(fit) = crate::jsonutil::fit_json_budget(&v, budget, &[]) {
            if let Ok(e2) = serde_json::from_value::<proto::Event>(fit) {
                return e2;
            }
        }
    }
    // Dernier recours : event marqueur borné — jamais de frame
    // > cap à cause d'un seul event.
    ev.kind = proto::EventKind::Error {
        message: format!("event seq {} omitted: payload exceeds frame budget", ev.seq),
    };
    ev.externalized = None;
    ev
}

fn cap_events(dir: &std::path::Path, events: Vec<proto::Event>) -> Vec<proto::Event> {
    // Budget page : un event seul doit laisser la place aux autres
    // dans la frame (~48 Kio de JSON pour toute la page).
    const SINGLE_EVENT_BYTES: usize = 32 * 1024;
    events
        .into_iter()
        .map(|ev| cap_event(dir, ev, SINGLE_EVENT_BYTES))
        .collect()
}

/// Nom de blob content-adressé pour l'externalisation à la serve
/// (#512 revue) : `ev<seq>-<champ>` seul entrait en collision entre
/// cycles de journal — les seqs repartent à 1 après `/clear`/rebind
/// alors qu'un événement de l'ancien cycle peut être externalisé
/// APRÈS le reset et recréer `blobs/ev<N>-<champ>.txt` avec l'ancien
/// contenu ; `write_blob_once` déduplique par nom sans comparer les
/// données → le nouvel event aurait resservi le texte de l'ancien
/// cycle. Le digest du contenu rend le nom injectif : même nom ⇒
/// même contenu ⇒ l'idempotence de `write_blob_once` reste correcte.
/// 8 octets de sha1 (16 hex) : collision négligeable à cette échelle.
fn content_blob_name(prefix: &str, data: &[u8], ext: &str) -> String {
    use sha1::Digest;
    let d = sha1::Sha1::digest(data);
    let hex: String = d[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}.{ext}")
}

/// Étape 1 de `cap_events` : un `diff` inline > `FIELD_BYTES` des
/// tool calls part en blob `ev{seq}-{call_id}-{digest}.diff` (nom
/// content-adressé — `write_blob` ajoute, un nom partagé corromprait
/// les lectures décalées). `diff` garde un extrait, `diff_blob`/`diff_size`
/// permettent la récupération à la demande via `get_blob`.
fn externalize_event_diff(dir: &std::path::Path, ev: &mut proto::Event) {
    const FIELD_BYTES: usize = 8 * 1024;
    const EXCERPT_CHARS: usize = 4 * 1024;
    let (diff, diff_blob, diff_size, call_id) = match &mut ev.kind {
        proto::EventKind::ToolCall {
            diff,
            diff_blob,
            diff_size,
            call_id,
            ..
        }
        | proto::EventKind::ToolCallUpdate {
            diff,
            diff_blob,
            diff_size,
            call_id,
            ..
        } => (diff, diff_blob, diff_size, call_id.clone()),
        _ => return,
    };
    let Some(d) = diff.take() else { return };
    // Seuil mesuré sur la forme SÉRISÉE : un diff très échappé
    // (contrôles, guillemets, backslashes ~6×) resté inline serait
    // tronqué par le filet au lieu d'être récupérable via blob
    // (#465 revue). `diff_size` reste la taille octet du blob.
    if crate::jsonutil::json_str_cost(&d) <= FIELD_BYTES {
        *diff = Some(d);
        return;
    }
    // Blob déjà présent (event à moitié externalisé) : on ne
    // re-sérialise pas, l'extrait suffit. `diff_size` existant = taille
    // RÉELLE du diff complet — ne pas l'écraser par la longueur de
    // l'extrait inline (#465 revue).
    if diff_blob.is_some() {
        *diff = Some(d.chars().take(EXCERPT_CHARS).collect());
        if diff_size.is_none() {
            *diff_size = Some(d.len() as u64);
        }
        return;
    }
    let name = content_blob_name(&format!("ev{}-{}", ev.seq, call_id), d.as_bytes(), "diff");
    let size = d.len() as u64;
    let excerpt: String = d.chars().take(EXCERPT_CHARS).collect();
    match journal::write_blob_once(dir, &name, d.as_bytes()) {
        Ok(rel) => {
            *diff_blob = Some(rel);
            *diff = Some(excerpt);
            *diff_size = Some(size);
        }
        Err(_) => {
            // Blob impossible (disque plein…) : extrait seul — la
            // borne de frame prime sur la récupération.
            *diff = Some(excerpt);
            *diff_size = Some(size);
        }
    }
}

/// Étape 2 de `cap_event` (#512) : externalisation générique du plus
/// gros champ texte de l'event — `user_message` de 500 ko collés
/// (lore/document en roleplay), `agent_text` accumulé, `peer_message`,
/// `input` d'un tool_call… Le contenu part dans
/// `blobs/ev<seq>-<champ>.txt` ; le champ ne garde qu'un extrait
/// borné et `ev.externalized` pointe le blob — le client le relit
/// par tranches via `get_blob`, plus jamais d'`event_omitted`.
/// Le journal n'est PAS réécrit : l'event stocké garde son texte
/// intégral (recherche, first_post, orchestrateur intacts) — seule
/// la forme servie est bornée, ce qui couvre aussi les journaux
/// d'avant le correctif sans migration.
fn externalize_event_payload(dir: &std::path::Path, ev: &mut proto::Event, budget: usize) {
    /// Coût sérialisé max de l'extrait conservé dans le champ —
    /// borné pour que l'event tout entier tienne sous `budget`.
    const EXCERPT_BUDGET: usize = 8 * 1024;
    const EXCERPT_CHARS: usize = 4 * 1024;
    /// Champs porteurs d'un contenu lisible jugé « message ». Les
    /// métadonnées (call_id, status, origin…) sont trop petites pour
    /// compter ; `diff`/`diff_blob`/`excerpt`/`blob` ont déjà leur
    /// mécanisme (étape 1 / ToolCall.blob) et `answer`/`schema`/
    /// `params` sont des Value non-string pour l'essentiel — le
    /// filet `fit_json_budget` couvre leurs formes exotiques.
    const FIELDS: &[&str] = &["text", "message", "detail", "input", "title", "answer"];
    // Plancher : un champ qui tient déjà dans le quart du budget ne
    // gagne rien à être externalisé (l'extrait coûte presque aussi
    // cher) — le filet `fit_json_budget` suffit.
    let floor = budget / 4;
    // Un SEUL champ est externalisé : `externalized` ne porte qu'un
    // pointeur — un second champ hors budget retombe sur le filet
    // `fit_json_budget` (extrait seul, jamais d'omission).
    let Ok(mut v) = serde_json::to_value(&*ev) else {
        return;
    };
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    // Le plus gros champ candidat par coût SÉRISÉ (l'échappement JSON
    // peut gonfler ~6× — même piège que #465).
    let mut best: Option<(String, usize)> = None;
    for f in FIELDS {
        // Un event déjà externalisé ne re-externalise pas son champ.
        if ev.externalized.as_ref().is_some_and(|x| x.field == *f) {
            continue;
        }
        let Some(s) = obj.get(*f).and_then(|x| x.as_str()) else {
            continue;
        };
        let cost = crate::jsonutil::json_str_cost(s);
        if cost <= floor {
            continue;
        }
        if best.as_ref().map(|(_, c)| cost > *c).unwrap_or(true) {
            best = Some((f.to_string(), cost));
        }
    }
    let Some((field, _)) = best else { return };
    let Some(s) = obj.get(&field).and_then(|x| x.as_str()).map(str::to_string) else {
        return;
    };
    let size = s.len() as u64;
    let name = content_blob_name(&format!("ev{}-{}", ev.seq, field), s.as_bytes(), "txt");
    let Ok(rel) = journal::write_blob_once(dir, &name, s.as_bytes()) else {
        // Blob impossible : on laisse le filet fit_json_budget
        // tronquer — la borne de frame prime.
        return;
    };
    let mut excerpt: String = s.chars().take(EXCERPT_CHARS).collect();
    excerpt.push('…');
    if crate::jsonutil::json_str_cost(&excerpt) > EXCERPT_BUDGET {
        excerpt = crate::jsonutil::json_budget_truncate(&excerpt, EXCERPT_BUDGET);
    }
    obj.insert(field.clone(), serde_json::Value::String(excerpt));
    obj.insert(
        "externalized".to_string(),
        serde_json::json!({
            "blob": rel,
            "field": field,
            "size": size,
        }),
    );
    if let Ok(e2) = serde_json::from_value::<proto::Event>(v) {
        *ev = e2;
    }
}

/// Borne OCTETS d'une page `events` en plus du count (~48 ko de JSON,
/// sous `proto::MAX_FRAME_BYTES` avec l'enveloppe de réponse) : le
/// count seul laissait passer des pages de plusieurs Mo quand le
/// journal contient de gros diffs/sorties — une réponse hi de cette
/// taille monopolise le fil NDJSON et affame tous les autres RPC de la
/// connexion (head-of-line blocking, #302, durci par le cap structurel
/// #415). Toujours au moins un event (le plus proche du curseur).
///
/// `asc` = page `after_seq` (ordre croissant vers le présent) : on garde
/// le PRÉFIXE et la suite reste paginable via after_seq=dernier rendu.
/// Sinon (page `before_seq` ou queue du journal) : on garde le SUFFIXE
/// le plus proche du curseur — l'amont omis reste paginable via
/// before_seq=plus vieux seq rendu. Retourne (page, more).
fn bound_events_page(events: Vec<proto::Event>, asc: bool) -> (Vec<proto::Event>, bool) {
    const MAX_BYTES: usize = 48 * 1024;
    if events.len() <= 1 {
        return (events, false);
    }
    // Taille fil de chaque event ≈ sa ligne JSONL + enveloppe — le
    // surcoût de sérialisation est déjà payé par le spawn_blocking.
    let sizes: Vec<usize> = events
        .iter()
        .map(|e| serde_json::to_string(e).map(|s| s.len() + 1).unwrap_or(0))
        .collect();
    let total: usize = sizes.iter().sum();
    if total <= MAX_BYTES {
        return (events, false);
    }
    // Index de coupure : asc → on garde events[..k] ; sinon events[k..].
    let mut k = events.len();
    let mut acc = 0usize;
    if asc {
        for (i, &sz) in sizes.iter().enumerate() {
            if i > 0 && acc + sz > MAX_BYTES {
                k = i;
                break;
            }
            acc += sz;
        }
        (events[..k].to_vec(), k < events.len())
    } else {
        for i in (0..events.len()).rev() {
            let sz = sizes[i];
            if events.len() - i > 1 && acc + sz > MAX_BYTES {
                k = i + 1;
                break;
            }
            acc += sz;
            k = i;
        }
        (events[k..].to_vec(), k > 0)
    }
}

/// Extrait ~`ctx` caractères de contexte autour de la 1re occurrence de
/// `needle` (déjà en minuscules) dans `hay`, ou None si absente.
/// L'index est calculé sur la version minuscule puis reporté en chars sur
/// l'original — approximatif pour les rares chars dont la minuscule
/// s'étend (ex. 'İ'), sans conséquence sur un extrait d'aperçu.
fn match_excerpt(hay: &str, needle: &str, ctx: usize) -> Option<String> {
    let hay_lc = hay.to_lowercase();
    let pos = hay_lc.find(needle)?;
    let cp = hay_lc[..pos].chars().count();
    let start = cp.saturating_sub(ctx);
    let end = cp + needle.chars().count() + ctx;
    let mut s = String::new();
    if start > 0 {
        s.push('…');
    }
    s.extend(
        hay.chars()
            .skip(start)
            .take(end - start)
            .map(|c| if c == '\n' { ' ' } else { c }),
    );
    if hay.chars().nth(end).is_some() {
        s.push('…');
    }
    Some(s)
}

/// Entoure un mot de quotes simples pour `sh -c` — `'` interne échappé
/// en `'\''`. `{native_sid}`/`{model}` sont substitués AVEC quoting :
/// la valeur choisie (saisie libre possible) ne doit jamais pouvoir
/// casser hors de l'argument — le template reste de la config de
/// confiance, la valeur substituée non.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Modèle « annoncé », donc posable par l'ACP : option des
/// config_options de la session, ou availableModels réellement
/// remontés par l'agent. Les `extra_models` du profil fusionnent dans
/// `available_models` au handshake mais ne sont que des déclarations
/// daemon — un agent à config_options les refuse (devin : l'annonce
/// modèle n'existe que via « model ») : ils relèvent du side-channel
/// catalogue, pas de l'annonce.
fn model_announced(meta: &proto::SessionMeta, extras: &[proto::ExtraModel], value: &str) -> bool {
    let in_opts = meta
        .config_options
        .iter()
        .find(|o| o.id == "model" || o.category == "model")
        .is_some_and(|o| o.options.iter().any(|x| x.value == value));
    in_opts
        || meta
            .available_models
            .iter()
            .any(|v| v == value && !extras.iter().any(|e| e.value == *v))
}

/// Exécute `model_override_cmd` via `sh -c` ({native_sid}/{model}
/// substitués pré-quotés par l'appelant) avec borne de temps — `devin -r
/// … --model X` doit sortir vite (exit 1 « Scrollback error » sur
/// stdout non-TTY une fois le modèle persisté — le template le tolère
/// via `|| test $? -eq 1`) ; au-delà on tue. Le stderr est capturé
/// pour le message d'erreur. L'exécution shell (documentée
/// « template shell » dans cfg.rs) autorise les compositions
/// nécessaires à ces tolérances de code de sortie.
fn run_override_cmd(cmdline: &str, cwd: &str) -> Result<()> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    anyhow::ensure!(
        !cmdline.trim().is_empty(),
        "model_override_cmd empty after substitution"
    );
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(cmdline)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Groupe dédié : le timeout ne doit pas laisser les enfants de la
    // commande orphelins (même classe de fuite que les adaptateurs).
    crate::procgroup::isolate_std(&mut command);
    // Marqueur comme les autres spawns d'agents : un orphelin de
    // cette commande dans le groupe isolé est reconnu au boot si sa
    // cmdline (ou celle de son leader de groupe) matche un profil —
    // le marqueur seul ne suffit pas (env héritée, #546).
    let (mk, mv) = crate::procgroup::marker();
    command.env(mk, mv);
    let mut child = command.spawn().with_context(|| "spawn override sh -c")?;
    let mut err = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_end(&mut b);
        }
        b
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                crate::procgroup::kill_tree_std(&mut child);
                let _ = err_reader.join();
                anyhow::bail!("model_override_cmd timeout 60s");
            }
        }
    };
    // Leader sorti mais des descendants peuvent tenir stderr
    // (err_reader.join() pendrait) et survivre dans le groupe
    // isolé — même purge qu'au timeout (#546).
    crate::procgroup::kill_tree_std(&mut child);
    let err_bytes = err_reader.join().unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&err_bytes);
        let msg = msg.trim();
        anyhow::bail!(
            "exit {:?}{}",
            status.code(),
            if msg.is_empty() {
                String::new()
            } else {
                format!(" — {}", msg.chars().take(400).collect::<String>())
            }
        );
    }
    Ok(())
}

/// `session` utilisable comme composant de chemin unique sous
/// `.ac-uploads/` — rejette séparateurs, `.`/`..` et NUL (un id de
/// session hostile ne doit pas pouvoir viser ailleurs).
fn safe_session_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
}

/// Supprime `<cwd>/.ac-uploads/<session>/` (pièces jointes du composer)
/// à la suppression de la session. Garde-fous : seul ce sous-dossier
/// exact — jamais `.ac-uploads/` entier ni le workspace ; cwd, base et
/// cible sont canonicalisés et `base` doit rester sous le cwd (un
/// `.ac-uploads` symlink sortant est refusé) ; `<sid>` symlink — même
/// vers un sibling — est refusé car la cible canonicalisée doit être
/// le chemin joint lui-même. Absents/illisibles → no-op.
pub(super) fn purge_session_uploads(cwd: &str, session: &str) {
    if !safe_session_component(session) {
        return;
    }
    let Ok(cwd) = std::fs::canonicalize(cwd) else {
        return;
    };
    let Ok(base) = std::fs::canonicalize(cwd.join(".ac-uploads")) else {
        return;
    };
    // `.ac-uploads` lui-même symlink sortant : sa canonicalisation
    // mènerait hors du workspace — on ne touche à rien.
    if !base.starts_with(&cwd) {
        return;
    }
    let joined = base.join(session);
    let Ok(target) = std::fs::canonicalize(&joined) else {
        return;
    };
    // `<sid>` symlink — même vers un sibling de .ac-uploads : la cible
    // canonicalisée diffère du chemin joint → refus. On ne supprime
    // que le dossier réel `<sid>`, jamais ce vers quoi il pointe.
    if target != joined || !target.is_dir() {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(&target) {
        warn!("purge .ac-uploads/{session}: {e}");
    }
}

#[cfg(test)]
mod tests;
