//! Communication agent↔agent (a2a) : peer_send / peer_spawn, rate-limits
//! par paire et par créatrice, auto-resume de la cible morte.

use super::sessions::FreshDeliver;
use super::*;
use crate::session::PeerDelivery;
use proto::{EventKind, SessionMeta};

impl Daemon {
    pub(super) async fn h_peer_send(
        self: &Arc<Self>,
        from: String,
        session: String,
        text: String,
        delivery: String,
    ) -> Result<Value> {
        if !self.a2a.read().unwrap().enabled {
            anyhow::bail!("a2a disabled (config [a2a] enabled)");
        }
        let target = self.get_session(&session).await?;
        let sender = self.get_session(&from).await?;
        let fm = sender.meta_snapshot();
        let tm = target.meta_snapshot();
        self.peer_rate_check(&from, &session)?;

        // Journalisé dans le journal de l'ÉMETTEUR à l'envoi (il a
        // bien émis) ; chez la CIBLE, le PeerMessage n'est émis qu'à
        // la remise effective — un message encore en file (compact,
        // erreur, endormie, édition/withdraw) ne doit pas apparaître
        // dans la discussion avant livraison (#472).
        sender.emit(EventKind::PeerMessage {
            from_session: from.clone(),
            from_title: fm.title.clone(),
            to_session: session.clone(),
            to_title: tm.title.clone(),
            text: text.clone(),
            // Émis à l'envoi : ev.ts date déjà l'envoi.
            sent_at: None,
        });

        // Le prompt livré à l'agent cible porte la provenance +
        // l'instruction de réponse (le texte brut est celui journalisé
        // et éditable en file — le wrappé n'est construit qu'à la
        // livraison, voir PeerDelivery).
        let peer = PeerDelivery::new(
            text,
            from.clone(),
            fm.title.clone(),
            session.clone(),
            tm.title.clone(),
            format!(
                "[AgentControl] message de la session « {} » ({}, agent={})\n---\n",
                fm.title, from, fm.agent
            ),
            format!(
                "\n---\nRéponds via l'outil MCP `agentcontrol_send_message` \
                (session=\"{from}\") — ou ignore ce message s'il n'appelle \
                pas de réponse."
            ),
        );
        // Défaut steer : les messages agent→agent sont des
        // comptes-rendus/réponses utiles pendant le tour — la
        // file n'est retenue que sur "queue" explicite (valeur
        // inconnue → steer, comme un delivery absent).
        let steer = delivery != "queue";
        if !matches!(delivery.as_str(), "" | "queue" | "steer") {
            warn!("peer_send {from}→{session}: unknown delivery «{delivery}» → steer");
        }
        let dlv = if steer { "steer" } else { "queue" };
        // Livraison en tâche de fond : si send_peer_message
        // signale que la cible a basculé "asleep" entre le check
        // ci-dessous et l'enfilement, le réveil est déclenché
        // ici (dedoublonné par `waking`).
        let deliver = |peer: PeerDelivery, steer: bool| {
            let d = Arc::clone(self);
            let t = Arc::clone(&target);
            let sid = session.clone();
            tokio::spawn(async move {
                match t.send_peer_message(peer, steer).await {
                    Ok(true) => d.spawn_wake(&t, &sid),
                    Ok(false) => {}
                    Err(e) => t.emit(EventKind::Error {
                        message: format!("peer send: {e:#}"),
                    }),
                }
            });
        };
        if target.is_alive() {
            deliver(peer, steer);
            Ok(json!({"queued": true, "delivery": dlv}))
        } else if target.is_waking() || target.is_spawning() {
            // Réveil déjà lancé par un envoi user, ou spawn déjà
            // en vol (init, resume, /clear) : enfiler — le drain
            // post-spawn livrera (pas de second spawn).
            deliver(peer, steer);
            Ok(json!({"queued": true, "resuming": true, "delivery": dlv}))
        } else {
            // Cible morte ou endormie → auto-resume puis livraison.
            let d = Arc::clone(self);
            let t = Arc::clone(&target);
            tokio::spawn(async move {
                if let Err(e) = d.resume_and_deliver(&session, peer, steer).await {
                    t.emit(EventKind::Error {
                        message: format!("peer send: resume failed — {e:#}"),
                    });
                }
            });
            Ok(json!({"queued": true, "resumed": true, "delivery": dlv}))
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn h_peer_spawn(
        self: &Arc<Self>,
        from: String,
        agent: Option<String>,
        cwd: Option<String>,
        title: Option<String>,
        model: Option<String>,
        mode: Option<String>,
        prompt: Option<String>,
        group: Option<String>,
    ) -> Result<Value> {
        let creator = self.get_session(&from).await?;
        let cm = creator.meta_snapshot();
        let agent_id = agent.unwrap_or_else(|| cm.agent.clone());
        // cwd validé AVANT toute réservation de place : un refus
        // (dir inexistant) ne doit pas avoir d'effet de bord — la
        // récupération a2a tue des sessions (#536 review).
        // cwd hérité de la créatrice : déjà résolu — l'expansion
        // ne porte que sur le paramètre explicite (`~/…` admis) —
        // mais l'existence se revérifie (dir supprimé depuis, ou
        // `~/x` littéral persisté avant ce fix).
        let cwd = match cwd {
            Some(c) => resolve_cwd(&c)?,
            None => {
                let c = cm.cwd.clone();
                if !std::path::Path::new(&c).is_dir() {
                    anyhow::bail!("cwd not found: {c}");
                }
                c
            }
        };
        // agent_profile AVANT les réservations de place : le
        // hot-reload doit voir le profil (et son max_instances) avant
        // que la réservation ne tranche sur un id inconnu — et la
        // section [a2a] est rechargée au passage (même estampille
        // config.toml), donc le cap lu ci-dessous est frais.
        let profile = self
            .agent_profile(&agent_id)
            .await
            .with_context(|| format!("unknown agent: {agent_id}"))?;
        // `enabled` APRÈS le rechargement ci-dessus : un passage à
        // `enabled = false` est effectif dès le prochain spawn, comme
        // le documente la config — pas un spawn plus tard.
        if !self.a2a.read().unwrap().enabled {
            anyhow::bail!("a2a disabled (config [a2a] enabled)");
        }
        // Rate-limit APRÈS hot-reload + enabled : les spawns refusés
        // en amont (désactivé, agent inconnu, cwd) ne consomment pas
        // le budget et voient la valeur fraîche de spawn_per_min.
        // Un refus de CAP, lui, le consomme — volontairement : ça
        // borne les boucles de retry contre un cap saturé (#536).
        self.spawn_rate_check(&from)?;
        // Admission TOUT-OU-RIEN sous LE MÊME slot_lock : cap a2a
        // (plan sans mutation puis commit) PUIS place d'instance —
        // un refus n'importe laquelle des deux phases ne touche
        // aucune session. Deux peer_spawn concurrents ne passent plus
        // le décompte ensemble, et la récupération d'une fille
        // endormie est atomique vis-à-vis des autres réservations.
        let _slot = self
            .admit_spawn_slots(&agent_id, SlotNeed::New { a2a: true }, None)
            .await?;
        // Modèle/mode hérités seulement si même agent : leur
        // vocabulaire est propre à chaque CLI ("bypass" devin ne
        // veut rien dire pour claude).
        let same_agent = agent_id == cm.agent;
        let prompt = prompt.filter(|p| !p.trim().is_empty());
        let title = title
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                prompt.as_deref().and_then(|p| {
                    let t: String = p.lines().next().unwrap_or("").chars().take(48).collect();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                })
            })
            .unwrap_or_else(|| format!("spawn:{from}"));
        // Modèle effectif (param ou héritage même agent) : les
        // champs de provenance ne sont hérités que s'il y a
        // réellement un modèle — sinon source="catalogue" +
        // model=None bloquerait l'enregistrement du modèle
        // rapporté par l'agent (gardes agent.rs).
        let explicit_model = model.is_some();
        let eff_model = model.or(if same_agent { cm.model.clone() } else { None });
        let eff_source = if eff_model.is_some() {
            if explicit_model {
                Some("announced".to_string())
            } else {
                cm.model_source.clone()
            }
        } else {
            None
        };
        let eff_osid = if eff_source.as_deref() == Some("catalogue") {
            cm.model_override_sid.clone()
        } else {
            None
        };
        let meta = SessionMeta {
            id: proto::new_id("s"),
            agent: agent_id.clone(),
            title: title.clone(),
            cwd,
            reported_cwd: None,
            created_at: proto::now_iso(),
            native_session_id: None,
            mode: mode.or(if same_agent { cm.mode.clone() } else { None }),
            model_source: eff_source,
            model_override_sid: eff_osid,
            supports_load: None,
            model: eff_model,
            available_modes: vec![],
            available_commands: vec![],
            available_models: vec![],
            advisor: None,
            advisor_models: profile.advisor_models.clone(),
            config_options: vec![],
            pending_config: Default::default(),
            desired_config: Default::default(),
            state: "starting".into(),
            group: group.or_else(|| cm.group.clone()),
            spawned_by: Some(from.clone()),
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
        let session2 = Session::open(dir, &self.compact, Arc::clone(&self.caps))?;
        let sid2 = meta.id.clone();
        self.watch_prs(&session2);
        self.sessions
            .write()
            .await
            .insert(sid2.clone(), session2.clone());

        // La création elle-même est tracée dans les deux journaux
        // (le parent voit d'où vient la session, l'enfant qui l'a
        // créée) — distinct de la délégation de tâche ci-dessous.
        creator.emit(EventKind::sys(
            "peer_session_created",
            serde_json::json!({ "id": sid2, "title": title, "agent": agent_id }),
            format!("session created: {sid2} «{title}» (agent={agent_id})"),
        ));
        session2.emit(EventKind::sys(
            "peer_created_by",
            serde_json::json!({ "title": cm.title, "from": from }),
            format!("session created by «{}» ({from})", cm.title),
        ));

        let mut deliver = FreshDeliver::None;
        if let Some(task) = prompt {
            // Délégation de tâche = message pair→pair : PeerMessage
            // journalisé dans le journal du parent à la création
            // (traçabilité de la délégation) et chez l'enfant à la
            // remise effective du prompt initial (#472) ; le prompt
            // wrappé de provenance est construit par PeerDelivery à
            // la livraison.
            creator.emit(EventKind::PeerMessage {
                from_session: from.clone(),
                from_title: cm.title.clone(),
                to_session: sid2.clone(),
                to_title: title.clone(),
                text: task.clone(),
                // Émis à l'envoi : ev.ts date déjà l'envoi.
                sent_at: None,
            });
            deliver = FreshDeliver::Peer {
                peer: PeerDelivery::new(
                    task,
                    from.clone(),
                    cm.title.clone(),
                    sid2.clone(),
                    title.clone(),
                    format!(
                        "[AgentControl] tu es la session {sid2}, créée par \
                        « {} » ({from}, agent={}) — la tâche ci-dessous \
                        t'est déléguée.\n---\n",
                        cm.title, cm.agent
                    ),
                    format!(
                        "\n---\nQuand c'est terminé, rends compte via l'outil MCP \
                        `agentcontrol_send_message` (session=\"{from}\") — \
                        ou ignore cette instruction si la tâche n'appelle \
                        pas de compte-rendu."
                    ),
                ),
                creator: creator.clone(),
            };
        }
        let (cmd, envs) =
            self.agent_parts(&profile, meta.model.as_deref(), meta.mode.as_deref(), &sid2);
        // Réponse immédiate comme new_session : la session fille
        // est visible en "starting" — l'agent créateur n'attend
        // pas les secondes du handshake dans son appel d'outil.
        self.spawn_fresh(
            &session2,
            cmd,
            envs,
            None,
            true,
            meta.mode.clone(),
            meta.model.clone(),
            deliver,
        );
        Ok(json!({"session": sid2, "agent": agent_id, "title": title}))
    }
    /// Rate-limit par paire (from→to) : borne les boucles ping-pong.
    fn peer_rate_check(&self, from: &str, to: &str) -> Result<()> {
        let rate_per_min = self.a2a.read().unwrap().rate_per_min;
        if rate_per_min == 0 {
            return Ok(());
        }
        let now = std::time::Instant::now();
        let mut m = self.peer_rate.lock().unwrap();
        let q = m.entry((from.into(), to.into())).or_default();
        while q
            .front()
            .map(|t| now.duration_since(*t).as_secs() >= 60)
            .unwrap_or(false)
        {
            q.pop_front();
        }
        if q.len() >= rate_per_min as usize {
            anyhow::bail!("a2a rate-limit: {rate_per_min} messages/min exceeded ({from} → {to})");
        }
        q.push_back(now);
        Ok(())
    }

    /// Rate-limit par session créatrice (peer_spawn) — borne une boucle de
    /// création de sessions (un process agent + des tokens par spawn).
    /// 0 = illimité ; le cap global spawn_max_sessions borne le fan-out.
    fn spawn_rate_check(&self, from: &str) -> Result<()> {
        let spawn_per_min = self.a2a.read().unwrap().spawn_per_min;
        if spawn_per_min == 0 {
            return Ok(());
        }
        let now = std::time::Instant::now();
        let mut m = self.spawn_rate.lock().unwrap();
        let q = m.entry(from.into()).or_default();
        while q
            .front()
            .map(|t| now.duration_since(*t).as_secs() >= 60)
            .unwrap_or(false)
        {
            q.pop_front();
        }
        if q.len() >= spawn_per_min as usize {
            anyhow::bail!(
                "spawn rate-limit: {spawn_per_min} sessions/min exceeded (creator {from})"
            );
        }
        q.push_back(now);
        Ok(())
    }

    /// Cap global `spawn_max_sessions` — à appeler `slot_lock` TENU
    /// (section critique partagée avec `ensure_agent_slot_locked`) :
    /// décompte, récupération et insert de la fille forment une seule
    /// opération sérialisée.
    ///
    /// Comptent les filles `spawned_by` VIVANTES (agent joignable, ou
    /// spawn en vol) et ENDORMIES : une dormante ne consomme
    /// rien mais peut se réveiller et regonfler le fan-out — sa place
    /// est donc récupérable, pas gratuite. Les mortes (dead, agent
    /// mort hors « asleep ») ne comptent plus : le cap borne
    /// l'activité concurrente, pas le cumul historique des spawns
    /// (#536).
    ///
    /// À saturation, récupération avant refus : les filles endormies
    /// sont candidates au sacrifice — elles ne perdent que leur veille,
    /// un message pair les ressuscite (`resume_and_deliver`). Victimes
    /// LRU comme `ensure_agent_slot`, mais les sessions sous waiter
    /// ac-wait vivant sont EXCLUES (#181 — leur ping de retour est
    /// refusé sur « dead », les tuer garantirait l'échec du waiter),
    /// file non vide / réveil ou spawn en vol / override catalogue
    /// exclus aussi. « Stop » = passage à « dead » (pas
    /// de rm : journal et contexte natif survivent). Refus seulement
    /// s'il ne reste aucune endormie récupérable — message actionnable
    /// (clé, fichier, valeur, application à chaud).
    ///
    /// Phase PLAN du cap a2a — `slot_lock` TENU par l'appelant,
    /// AUCUNE mutation : renvoie `(max, victimes à retirer)` — les
    /// endormies a2a récupérables, filtrées (waiters ac-wait exclus,
    /// waking/spawning/queued/override exclus), triées LRU et bornées
    /// au besoin. Refus (erreur actionnable clé/fichier/valeur/procédure)
    /// si le cap est saturé sans assez de victimes. La phase COMMIT
    /// (`a2a_commit_reclaim`) ne s'exécute qu'une fois TOUTES les
    /// admissions du spawn validées — un peer_spawn refusé sur la
    /// place profil ou le cwd ne doit pas tuer de fille endormie
    /// (#536 review).
    /// `pub(super)` : utilisée aussi par `sessions` (fork, respawn).
    /// `exclude` : sid à ne JAMAIS choisir comme victime — le fork
    /// d'une session endormie passerait sinon sa propre source au
    /// `mark_dead` alors que l'opération doit la préserver (voire
    /// la refuser proprement à cap saturé — #536 review).
    pub(super) async fn a2a_spawn_plan(
        &self,
        exclude: Option<&str>,
    ) -> Result<(u32, Vec<Arc<Session>>)> {
        let max = self.a2a.read().unwrap().spawn_max_sessions;
        if max == 0 {
            anyhow::bail!(
                "agent→agent spawn disabled — [a2a] spawn_max_sessions = 0 \
                 dans {} (0 = spawn agent→agent interdit ; portez la \
                 valeur > 0 pour l'autoriser — rechargé à chaud, sans \
                 restart)",
                self.config_path().display()
            );
        }
        let (counted, victims) = self.a2a_cap_state(exclude).await;
        if counted < max as usize {
            return Ok((max, Vec::new()));
        }
        // Filtrage des candidates : exclusions puis LRU. Les sessions
        // sous waiter ac-wait vivant sont EXCLUES — pas seulement
        // dépriorisées : les tuer couperait silencieusement leur retour
        // planifié (le ping `acctl send --steer` est refusé sur une
        // session « dead », h_send), exactement ce que la protection
        // #181 cherche à éviter. Mieux vaut refuser le spawn.
        let waiting = orch::acwait_live_sids();
        let mut victims: Vec<Arc<Session>> = victims
            .into_iter()
            .filter(|s| {
                !waiting.contains(&s.meta_snapshot().id)
                    && !s.is_waking()
                    && !s.is_spawning()
                    && !s.has_queued()
                    && !s.catalogue_override_active()
            })
            .collect();
        victims.sort_by_cached_key(last_event_ts);
        let need = counted + 1 - max as usize;
        if victims.len() < need {
            anyhow::bail!("{}", self.a2a_cap_error(counted, max));
        }
        Ok((max, victims.into_iter().take(need).collect()))
    }

    /// Phase COMMIT du plan a2a — `slot_lock` TENU : retire les
    /// victimes planifiées (re-vérif par session : un réveil a pu la
    /// reprendre entre le tri et ici) puis re-dépouille — le cap reste
    /// une borne dure, pas une approximation.
    pub(super) async fn a2a_commit_reclaim(
        &self,
        max: u32,
        victims: Vec<Arc<Session>>,
    ) -> Result<()> {
        // Mêmes exclusions que le plan, re-vérifiées par victime :
        // plan et commit sont séparés par des .await (place profil
        // entre les deux) — une endormie a pu être reprise, enfiler
        // un message, passer sous override catalogue ou gagner un
        // waiter ac-wait entre-temps.
        let waiting = orch::acwait_live_sids();
        let mut retired = Vec::new();
        for s in victims {
            let id = s.meta_snapshot().id;
            // Mêmes exclusions que le plan, re-vérifiées par victime :
            // plan et commit sont séparés par des .await (place profil
            // entre les deux) — une endormie a pu être reprise, enfiler
            // un message, passer sous override catalogue ou gagner un
            // waiter ac-wait entre-temps.
            if s.meta_snapshot().state == "asleep"
                && !s.is_waking()
                && !s.is_spawning()
                && !s.has_queued()
                && !s.catalogue_override_active()
                && !waiting.contains(&id)
            {
                info!("a2a cap ({max}): retire asleep session {id} to free a spawn slot");
                s.mark_dead();
                s.emit(EventKind::sys(
                    "a2a_cap_reclaim",
                    serde_json::json!({ "spawn_max_sessions": max }),
                    "session retired to free an agent→agent spawn slot — \
                     a peer message will relaunch it",
                ));
                retired.push(s);
            }
        }
        // Une endormie a pu se réveiller pendant la récupération :
        // re-dépouiller avant de laisser passer. Si le compte reste
        // saturé (trop de candidates devenues inéligibles entre plan
        // et commit — hot-reload abaissant le cap, need > 1), le
        // refus doit rester SANS EFFET : rollback des victimes encore
        // mortes et non reprises vers « asleep » — jamais une session
        // qu'un pair aurait ressuscitée entre-temps (#536 review).
        let counted = self.a2a_counted().await;
        if counted >= max as usize {
            for s in retired {
                let m = s.meta_snapshot();
                if m.state == "dead" && !s.is_spawning() && !s.is_waking() {
                    s.mark_asleep();
                }
            }
            anyhow::bail!("{}", self.a2a_cap_error(counted, max));
        }
        Ok(())
    }

    /// Admission cap a2a seule (plan + commit immédiat) — pour les
    /// chemins qui ne réservent QUE le cap a2a (watchdog respawn) :
    /// l'atomicité multi-caps n'y est pas en jeu.
    /// `pub(super)` : appelée aussi par `sessions::watchdog_respawn`.
    pub(super) async fn ensure_a2a_spawn_slot(&self) -> Result<()> {
        let (max, victims) = self.a2a_spawn_plan(None).await?;
        self.a2a_commit_reclaim(max, victims).await
    }

    /// Nombre de filles agent→agent comptées par le cap
    /// (`a2a_counts`) — relecture après récupération.
    async fn a2a_counted(&self) -> usize {
        self.sessions
            .read()
            .await
            .values()
            .filter(|s| a2a_counts(s))
            .count()
    }

    /// Décompte du cap + candidates endormies (`spawned_by` posé
    /// obligatoirement — une session utilisateur endormie n'est JAMAIS
    /// une victime ; `exclude` sort la source d'un fork du lot sans
    /// la sortir du décompte) — `slot_lock` tenu par l'appelant.
    async fn a2a_cap_state(&self, exclude: Option<&str>) -> (usize, Vec<Arc<Session>>) {
        let sessions = self.sessions.read().await;
        let mut counted = 0usize;
        let mut asleep = Vec::new();
        for s in sessions.values() {
            let m = s.meta_snapshot();
            if m.spawned_by.is_none() {
                continue;
            }
            if a2a_counts(s) {
                counted += 1;
            }
            if m.state == "asleep" && Some(m.id.as_str()) != exclude {
                asleep.push(Arc::clone(s));
            }
        }
        (counted, asleep)
    }

    /// Message de refus actionnable : clé exacte, fichier de config,
    /// valeur courante et procédure d'application (la section `[a2a]`
    /// est rechargée à chaud par `reload_agent_profiles` — édition
    /// suffit, aucun restart du démon).
    fn a2a_cap_error(&self, counted: usize, max: u32) -> String {
        format!(
            "cap de sessions agent→agent atteint ({counted} ≥ \
             spawn_max_sessions={max}) — les sessions mortes ne comptent \
             plus et les endormies récupérables sont insuffisantes pour \
             libérer une place. Pour augmenter le plafond : \
             [a2a] spawn_max_sessions dans {} — rechargé à chaud \
             (re-scan ≤ 60 s ou dès le prochain spawn), sans restart \
             du démon",
            self.config_path().display()
        )
    }

    /// `<root>/config.toml` — chemin cité dans les erreurs de config.
    fn config_path(&self) -> std::path::PathBuf {
        self.root.join("config.toml")
    }

    /// Cible morte ou endormie : le message est enfilé d'abord (visible
    /// « en attente » pendant tout le respawn — sinon le relais
    /// d'appoint orchestrateur pourrait doubler l'envoi, #472), puis
    /// respawn de l'agent (même mécanique que ResumeSession — respawn
    /// sort "asleep" le cas échéant) et le drain post-spawn livre la
    /// file. Si un réveil déclenché par l'utilisateur est déjà en vol,
    /// on s'enfile simplement (drain post-spawn) plutôt que lancer un
    /// second spawn.
    pub(super) async fn resume_and_deliver(
        self: &Arc<Self>,
        session: &str,
        peer: PeerDelivery,
        steer: bool,
    ) -> Result<()> {
        let s = self.get_session(session).await?;
        if s.catalogue_override_active() {
            // Override catalogue en vol : enfiler — le respawn final
            // de l'override draine la file (spawn_agent post-spawn).
            if s.send_peer_message(peer, steer).await? {
                self.spawn_wake(&s, session);
            }
            return Ok(());
        }
        if !s.wake_begin() {
            // Un autre réveil est en vol : enfiler seulement. Ok(true) =
            // il a relâché `waking` entre-temps et la cible est endormie
            // → relancer (dedoublonné si un réveil a repris le flag).
            if s.send_peer_message(peer, steer).await? {
                self.spawn_wake(&s, session);
            }
            return Ok(());
        }
        let r: Result<bool> = async {
            s.emit(EventKind::sys(
                "agent_relaunched_peer",
                serde_json::json!({}),
                "agent relaunched (agent→agent message)",
            ));
            // Enfiler AVANT le respawn : pendant toute la fenêtre de
            // respawn le message est « en attente » pour
            // has_pending_peer_from — sinon peer_relayed le rate et
            // le relais d'appoint de l'orchestrateur doublonne
            // l'envoi (#472 review). Bonus : un échec de respawn le
            // laisse en file (livré au prochain réveil) au lieu de
            // perdre le PeerDelivery.
            s.send_peer_message(peer, steer).await?;
            self.respawn(&s, true).await?;
            // Vrai = cible retombée sans agent vivant (endormie ou
            // interrupted après échec — #507) avec la file non vide :
            // le drain post-spawn a pu manquer la fenêtre.
            Ok(!s.is_alive() && s.resumable_by_send() && s.has_queued())
        }
        .await;
        s.wake_done();
        // Ok(true) : rendormie entre le respawn et la livraison — le
        // message est en file ; relancer un réveil (wake_done vient de
        // libérer le flag) plutôt que l'y laisser jusqu'au prochain
        // envoi. Idem pour un envoi dedoublonné pendant ce réveil —
        // wake_pending armé + session retournée endormie + file non
        // vide = missed wakeup à combler par une nouvelle chaîne.
        let needs = matches!(r, Ok(true))
            || (s.take_wake_pending() && !s.is_alive() && s.resumable_by_send() && s.has_queued());
        if needs {
            self.spawn_wake(&s, session);
        }
        r.map(|_| ())
    }
}

/// La fille agent→agent compte-t-elle dans le cap `spawn_max_sessions` ?
/// Vivante (agent joignable, ou spawn en vol) ou endormie
/// (réveillable — sa place est récupérable par le spawn suivant) : oui.
/// Morte, ou agent mort hors « asleep » : non — le cap borne
/// l'activité concurrente, pas le cumul historique des spawns (#536).
/// `is_waking` n'entre PAS dans le décompte : `wake_begin` est armé
/// AVANT l'admission du respawn — une fille morte ou interrompue en
/// train de se réveiller se serait comptée elle-même et aurait bloqué
/// (voire fait tuer une endormie pour) sa propre résurrection, une
/// place libre restant invisible (#536 review). Une endormie qui se
/// réveille reste comptée via son état « asleep » — sa place est
/// détenue en continu, sans trou dans le décompte.
/// `pub(super)` : lue aussi par `sessions` (respawn, watchdog) pour
/// savoir si une résurrection doit reprendre une place du cap.
pub(super) fn a2a_counts(s: &Session) -> bool {
    let m = s.meta_snapshot();
    m.spawned_by.is_some() && (s.is_alive() || s.is_spawning() || m.state == "asleep")
}
