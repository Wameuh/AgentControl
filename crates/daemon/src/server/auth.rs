//! Handlers RPC `auth_agent_*` (item #402) : auth guidée des agents
//! depuis le client — sonde de statut, flux de login piloté
//! (claude OAuth paste-code, codex api-key stdin), saisie, annulation.
//!
//! L'auth vit sur l'hôte du démon : les flux sont globaux au démon
//! (pas à la session) — multi-hôtes = multi-auths, chaque connexion
//! parle à SON démon. Les events `auth_event` sont poussés sur
//! l'Outbox de la connexion qui a démarré le flux (sink capturé au
//! start) ; un flux démarré via un transport sans outbox (/rpc
//! one-shot) reste pilotable par polling `auth_agent_get`.
//!
//! Jamais de secret dans les logs : `auth_agent_input` ne trace pas
//! la valeur, le flux ne journalise pas la sortie du CLI — tout part
//! en pushes vers la connexion demandeuse uniquement.

use super::*;
use crate::auth::{AuthEvent, AuthFlow, AuthSink, AuthStatus, AuthTokenSink, LoginMode};

/// Instantané persisté en mémoire du dernier statut sondé par agent —
/// badge « auth expirée » de list_agents (rafraîchi en tâche de fond,
/// throttle AUTH_CACHE_TTL ; jamais de sonde synchrone dans le chemin
/// de list_agents). `state` = code badge ("ok"|"expired"|"wiped"|
/// "unknown") — "wiped" distingue le credentials.json effacé par une
/// race de refresh du simple « jamais connecté » (#480) ;
/// `refresh_expires_at` = échéance du refresh token quand le CLI la
/// rapporte (badges « expire bientôt », best effort).
pub(crate) const AUTH_CACHE_TTL_SECS: i64 = 600;

#[derive(Clone)]
pub(crate) struct AuthBadge {
    pub state: &'static str,
    pub checked_at: i64,
    pub refresh_expires_at: Option<i64>,
}

pub(crate) type AuthCache = HashMap<String, AuthBadge>;

/// (nom du profil, commandes candidates, env brute) collectée pour
/// le refresh des badges — alias pour lisibilité/clippy.
type AgentAuthRow = (String, Vec<Vec<String>>, HashMap<String, String>);

impl Daemon {
    /// `AuthAgentStatus` : sonde bornée du statut d'auth de l'agent.
    /// Réponse `{agent, supported, tool?, usable?, logged_in?,
    /// detail?, manual?, checked_at}` — `supported:false` + `manual`
    /// quand aucun driver ne pilote ce CLI.
    pub(super) async fn h_auth_agent_status(self: &Arc<Self>, agent: String) -> Result<Value> {
        let profile = self
            .agent_profile(&agent)
            .await
            .ok_or_else(|| anyhow::anyhow!("unknown agent: {agent}"))?;
        let Some(driver) = crate::auth::driver_for(&agent, &profile.commands) else {
            return Ok(json!({
                "agent": agent,
                "supported": false,
                "manual": manual_hint(&agent),
            }));
        };
        let usable = crate::auth::driver_usable(&driver);
        // Env du profil : `CLAUDE_CONFIG_DIR`/`CODEX_HOME`… visent le
        // compte de CE profil, pas celui par défaut du démon — même
        // substitution de templates que le spawn de session.
        let env = profile_env(&profile);
        let probe = if usable {
            // Sonde synchrone bornée (≤20 s) — spawn_blocking pour ne
            // pas geler l'executor async.
            let d = driver.clone();
            let e = env.clone();
            tokio::task::spawn_blocking(move || crate::auth::probe_status_full(&d, &e))
                .await
                .unwrap_or(crate::auth::StatusProbe {
                    status: AuthStatus::Unknown("probe join".into()),
                    refresh_expires_at: None,
                })
        } else {
            crate::auth::StatusProbe {
                status: AuthStatus::Unknown(format!("{} not found", driver.tool)),
                refresh_expires_at: None,
            }
        };
        let status = probe.status;
        let now = proto::now_unix();
        {
            let mut cache = self.auth_status_cache.lock().unwrap();
            cache.insert(
                agent.clone(),
                AuthBadge {
                    state: status.badge_state(),
                    checked_at: now,
                    refresh_expires_at: probe.refresh_expires_at,
                },
            );
        }
        // Avertissement préventif (#480 §4) : login OAuth par fichier
        // (pas de CLAUDE_CODE_OAUTH_TOKEN dans l'env du profil) ET
        // plusieurs sessions vivantes partageant le même fichier de
        // credentials → race de refresh possible à tout moment.
        let risk = self.auth_race_risk(&driver, &env, &status).await;
        let mut v = json!({
            "agent": agent,
            "supported": true,
            "tool": driver.tool,
            "mode": driver.mode.as_str(),
            "usable": usable,
            "logged_in": status.logged_in(),
            "detail": match &status {
                AuthStatus::Unknown(d) => json!(d),
                _ => Value::Null,
            },
            "manual": driver.manual,
            "checked_at": now,
            // Capacité setup-token (#480) : le client propose la voie
            // durable headless — token ~1 an sans rotation, immunisé
            // contre la race du fichier credentials.
            "setup_token": driver.setup_argv.is_some(),
            // Échéance du refresh token si le CLI la rapporte —
            // le client peut badge « expire bientôt ».
            "refresh_expires_at": probe.refresh_expires_at,
            "risk": risk,
        });
        // Code d'état structuré pour le client : "ok"|"expired"|
        // "wiped"|"unknown" — "wiped" = credentials effacés par une
        // race de refresh (distinct du simple non-connecté).
        v["state"] = json!(status.badge_state());
        Ok(v)
    }

    /// `risk` de auth_agent_status (#480 §4) : "refresh_race" quand
    /// ≥2 sessions VIVANTES et VULNÉRABLES partagent le même
    /// répertoire de credentials claude — chaque refresh concurrent
    /// peut vider le fichier des autres. « Vulnérable » = le process
    /// a été spawné SANS CLAUDE_CODE_OAUTH_TOKEN (flag
    /// `Session::oauth_token_env` — l'env du spawn, pas le profil
    /// courant) : une session lancée avant la pose du token reste
    /// comptée jusqu'à son respawn, même si le profil l'a déjà
    /// reçue (sinon le risque disparaîtrait alors que les process
    /// file-based existent toujours — review #550). Calculé aussi
    /// sur `wiped` : c'est précisément le moment où l'explication de
    /// la race et l'aiguillage setup-token servent. None sinon
    /// (sessions toutes tokenisées, une seule vulnérable, autre
    /// driver).
    async fn auth_race_risk(
        &self,
        driver: &crate::auth::AuthDriver,
        env: &HashMap<String, String>,
        status: &AuthStatus,
    ) -> Option<&'static str> {
        if driver.tool != "claude" || !matches!(status, AuthStatus::LoggedIn | AuthStatus::Wiped) {
            return None;
        }
        let dir = crate::auth::claude_config_dir(env)?;
        let agents = self.agents.read().await;
        let sessions = self.sessions.read().await;
        let mut n = 0usize;
        for s in sessions.values() {
            let meta = s.meta.lock().unwrap();
            // Process agent vivant = credentials chargés en mémoire
            // et refreshs possibles : tous les états sauf ceux sans
            // process (asleep = endormi, dead/interrupted = agent
            // mort). « error » compte : la retenue n'existe que sur
            // un process vivant. « working » est l'état nominal d'un
            // tour en cours — l'omettre manquerait le cas principal
            // de la race.
            if !session_agent_alive(&meta.state) {
                continue;
            }
            // Process spawné avec CLAUDE_CODE_OAUTH_TOKEN dans son env
            // : il n'utilise plus le fichier credentials — ni race ni
            // wipe. Le flag porte l'env du SPAWN (pas le profil
            // courant) : une session lancée avant la pose du token
            // reste comptée jusqu'à son prochain respawn — le calcul
            // reste conservateur (review #550).
            if s.oauth_token_env.load(std::sync::atomic::Ordering::Relaxed) {
                continue;
            }
            let Some(p) = agents.get(&meta.agent) else {
                continue;
            };
            let Some(d) = crate::auth::driver_for(&meta.agent, &p.commands) else {
                continue;
            };
            if d.tool != "claude" {
                continue;
            }
            let penv = profile_env_map(p.env.clone());
            if crate::auth::claude_config_dir(&penv).as_ref() == Some(&dir) {
                n += 1;
            }
        }
        (n >= 2).then_some("refresh_race")
    }

    /// `AuthAgentLogin` : démarre le flux de login de l'agent.
    /// Réponse immédiate `{auth, agent, supported, mode?, manual?}` —
    /// les instructions/URL arrivent ensuite en pushes `auth_event`.
    /// `method` : "oauth" | "api_key" — sur codex, "oauth" n'est PAS
    /// pilotable (redirection localhost sur l'hôte du démon,
    /// injoignable du client) → repli manuel explicite.
    pub(super) async fn h_auth_agent_login(
        self: &Arc<Self>,
        agent: String,
        method: Option<String>,
        outbox: Option<Outbox>,
    ) -> Result<Value> {
        let profile = self
            .agent_profile(&agent)
            .await
            .ok_or_else(|| anyhow::anyhow!("unknown agent: {agent}"))?;
        let Some(driver) = crate::auth::driver_for(&agent, &profile.commands) else {
            return Ok(json!({
                "agent": agent,
                "supported": false,
                "manual": manual_hint(&agent),
            }));
        };
        // Voie demandée non pilotable → repli manuel propre. « oauth »
        // = paste-code (claude) ; « api_key » = stdin (codex) ;
        // « setup_token » = `claude setup-token` (token longue durée
        // persisté en CLAUDE_CODE_OAUTH_TOKEN du profil — #480).
        // Une méthode inconnue ou sans driver correspondant est refusée.
        let mut driver = driver;
        if let Some(m) = method.as_deref() {
            let ok = match m {
                "oauth" => driver.mode == LoginMode::PasteCode,
                "api_key" => driver.mode == LoginMode::ApiKeyStdin,
                "setup_token" => driver.setup_argv.is_some(),
                _ => false,
            };
            if !ok {
                return Ok(json!({
                    "agent": agent,
                    "supported": false,
                    "reason": "method_unsupported",
                    "manual": driver.manual,
                }));
            }
            if m == "setup_token" {
                // Même échange OAuth paste-code que `auth login`, mais
                // argv et mode détournés : le CLI émet le token final
                // sur stdout (capturé par le flux, jamais journalisé)
                // au lieu de réécrire le fichier credentials sujet à
                // la race de refresh.
                driver.login_argv = driver.setup_argv.unwrap();
                driver.mode = LoginMode::SetupToken;
            }
        }
        // Single-flight + création + insertion sous UN verrou :
        // AuthFlow::start est synchrone (fork/exec, pas d'AIO) — deux
        // auth_agent_login concurrents pour le même agent ne peuvent
        // pas créer deux flux. Placé AVANT driver_usable : un flux
        // vivant suffit à répondre (already_running ou refus de mode)
        // sans re-sonder le binaire. Le mode compte (#480) : un flux
        // `oauth` vivant ne doit JAMAIS être rattaché à une demande
        // `setup_token` (et inversement) — ce serait un attachement
        // silencieux à la mauvaise voie, sans token persisté.
        let mut flows = self.auth_flows.lock().unwrap();
        for f in flows.values() {
            if f.agent == agent {
                let snap = f.snapshot();
                let st = snap["state"].as_str().unwrap_or("");
                if matches!(st, "done" | "failed" | "cancelled") {
                    continue;
                }
                if f.mode() != driver.mode {
                    return Ok(json!({
                        "agent": agent,
                        "supported": true,
                        "reason": "flow_running",
                        "running_mode": f.mode().as_str(),
                        "manual": driver.manual,
                    }));
                }
                let mut v = snap;
                v["already_running"] = json!(true);
                return Ok(v);
            }
        }
        if !crate::auth::driver_usable(&driver) {
            return Ok(json!({
                "agent": agent,
                "supported": false,
                "reason": "tool_missing",
                "manual": driver.manual,
            }));
        }
        let flow_id = proto::new_id("a");
        // Sink : events → pushes `auth_event` sur l'outbox de la conn
        // demandeuse. Sans outbox (one-shot /rpc) : sink muet — le
        // client peut suivre par auth_get.
        let sink: AuthSink = match outbox {
            Some(ob) => {
                let fid = flow_id.clone();
                Arc::new(move |ev: AuthEvent| {
                    let mut frame = json!({
                        "push": "auth_event",
                        "auth": fid,
                    });
                    if let Value::Object(m) = ev.fields {
                        for (k, v) in m {
                            frame[k] = v;
                        }
                    }
                    frame["kind"] = json!(ev.kind);
                    let _ = ob.line(&frame);
                })
            }
            None => Arc::new(|_| {}),
        };
        // Badge auth : un login réussi change l'état — invalider le
        // cache pour que list_agents re-sonde au prochain refresh
        // au lieu d'afficher wiped/expired jusqu'au TTL (10 min,
        // review #550). failed/cancelled ne changent rien → on ne
        // touche qu'au « done ».
        let sink: AuthSink = {
            let inner = sink;
            let d = Arc::clone(self);
            let a = agent.clone();
            Arc::new(move |ev: AuthEvent| {
                if ev.kind == "state"
                    && ev.fields.get("state").and_then(Value::as_str) == Some("done")
                {
                    d.auth_status_cache.lock().unwrap().remove(&a);
                }
                inner(ev);
            })
        };
        // Sonde de statut injectée dans le flux : closure synchrone
        // bornée (probe_status ≤ STATUS_TIMEOUT) — le flux l'exécute
        // via spawn_blocking, jamais sur l'executor async. L'env du
        // profil accompagne la sonde ET le process de login : le
        // compte validé est celui que les sessions du profil
        // utilisent (ex. CODEX_HOME dédié).
        let env = profile_env(&profile);
        let d = driver.clone();
        let e = env.clone();
        let status_probe: Arc<dyn Fn() -> AuthStatus + Send + Sync> =
            Arc::new(move || crate::auth::probe_status(&d, &e));
        // Réceptacle du token setup-token : persisté en
        // `[agents.<id>.env] CLAUDE_CODE_OAUTH_TOKEN` de config.toml
        // (0600) — JAMAIS dans les events, le tail ou les logs : le
        // flux ne le voit que via cette closure, appelée une fois à
        // la fin d'un flux réussi.
        let token_sink: Option<AuthTokenSink> = (driver.mode == LoginMode::SetupToken).then(|| {
            let d = Arc::clone(self);
            let a = agent.clone();
            Arc::new(move |tok: String| {
                let d = Arc::clone(&d);
                let a = a.clone();
                Box::pin(async move { d.persist_agent_oauth_token(&a, tok).await })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
            }) as AuthTokenSink
        });
        let flow = AuthFlow::start(
            flow_id.clone(),
            agent.clone(),
            driver.clone(),
            env,
            sink,
            status_probe,
            token_sink,
        )
        .map_err(|e| anyhow::anyhow!("auth login start: {e:#}"))?;
        flows.insert(flow_id.clone(), Arc::clone(&flow));
        drop(flows);
        Ok(json!({
            "auth": flow_id,
            "agent": agent,
            "supported": true,
            "mode": driver.mode.as_str(),
            "prompt": driver.mode.prompt_kind(),
            "manual": driver.manual,
        }))
    }

    /// Wrapper connexion (serve_conn) : `AuthAgentLogin` doit tourner
    /// INLINE avec l'outbox de la connexion pour pousser `auth_event` —
    /// comme h_dir_watch/h_term, jamais dans le dispatch concurrent.
    /// Renvoie `None` pour les autres kinds.
    pub(super) async fn h_auth_agent_login_conn(
        self: &Arc<Self>,
        req: &Request,
        outbox: &Outbox,
    ) -> Option<Response> {
        let ReqKind::AuthAgentLogin { agent, method } = &req.req else {
            return None;
        };
        self.auth_flows_gc();
        Some(
            match self
                .h_auth_agent_login(agent.clone(), method.clone(), Some(outbox.clone()))
                .await
            {
                Ok(v) => Response::ok(req.id, v),
                Err(e) => Response::err(req.id, format!("{e:#}")),
            },
        )
    }

    /// `AuthAgentInput` : soumet la saisie au flux (code/clé). La
    /// valeur n'est JAMAIS journalisée — flux direct vers stdin.
    pub(super) async fn h_auth_agent_input(
        self: &Arc<Self>,
        auth: String,
        input: String,
    ) -> Result<Value> {
        let flow = self
            .auth_flows
            .lock()
            .unwrap()
            .get(&auth)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown auth flow: {auth}"))?;
        let state = flow.snapshot()["state"].as_str().unwrap_or("").to_string();
        if matches!(state.as_str(), "done" | "failed" | "cancelled") {
            anyhow::bail!("auth flow already {state}");
        }
        // Borne la saisie : un collage géant ne doit pas écrire des
        // Mo dans le stdin du CLI. Le code OAuth tient en <2 Kio.
        anyhow::ensure!(input.len() <= 8192, "auth input too large (max 8 Kio)");
        flow.feed(input.trim()).await?;
        Ok(json!({ "auth": auth, "state": flow.snapshot()["state"] }))
    }

    /// `AuthAgentGet` : instantané du flux (reconnexion / sondage).
    pub(super) async fn h_auth_agent_get(self: &Arc<Self>, auth: String) -> Result<Value> {
        let flow = self
            .auth_flows
            .lock()
            .unwrap()
            .get(&auth)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown auth flow: {auth}"))?;
        Ok(flow.snapshot())
    }

    /// `AuthAgentCancel` : tue le flux (process login + état).
    pub(super) async fn h_auth_agent_cancel(self: &Arc<Self>, auth: String) -> Result<Value> {
        let flow = self
            .auth_flows
            .lock()
            .unwrap()
            .get(&auth)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown auth flow: {auth}"))?;
        flow.cancel().await;
        self.auth_flows.lock().unwrap().remove(&auth);
        Ok(json!({ "ok": true }))
    }

    /// Instantané du dernier statut sondé pour `agent` (badge de
    /// list_agents) — `Value::Null` tant que rien n'a été sondé.
    /// Jamais de sonde ici : lecture du cache seul.
    pub(crate) fn auth_status_json(&self, agent: &str) -> Value {
        let cache = self.auth_status_cache.lock().unwrap();
        match cache.get(agent) {
            Some(b) => {
                // Compat vieux clients (#480) : « wiped » n'existe pas
                // dans leur vocabulaire — list_agents rapporte
                // state:"expired" + wiped:true (additif) pour qu'ils
                // gardent le badge auth ; les nouveaux clients lisent
                // le flag pour distinguer le wipe du simple expiré.
                let wiped = b.state == "wiped";
                let mut v = json!({
                    "state": if wiped { "expired" } else { b.state },
                    "checked_at": b.checked_at,
                });
                if wiped {
                    v["wiped"] = json!(true);
                }
                if let Some(t) = b.refresh_expires_at {
                    v["refresh_expires_at"] = json!(t);
                }
                v
            }
            None => Value::Null,
        }
    }

    /// Rafraîchit en tâche de fond les statuts auth périmés
    /// (TTL AUTH_CACHE_TTL_SECS) pour les profils dotés d'un driver —
    /// appelé depuis list_agents : jamais de sonde dans le chemin de
    /// lecture, et un seul refresh à la fois (flag atomique).
    pub(crate) fn auth_status_refresh(self: &Arc<Self>) {
        if self
            .auth_refresh_running
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let d = Arc::clone(self);
        tokio::spawn(async move {
            let agents: Vec<AgentAuthRow> = {
                let map = d.agents.read().await;
                map.iter()
                    .map(|(k, a)| (k.clone(), a.commands.clone(), a.env.clone()))
                    .collect()
            };
            let now = proto::now_unix();
            let stale: Vec<(String, crate::auth::AuthDriver, HashMap<String, String>)> = {
                let cache = d.auth_status_cache.lock().unwrap();
                agents
                    .into_iter()
                    .filter_map(|(name, cmds, raw_env)| {
                        let drv = crate::auth::driver_for(&name, &cmds)?;
                        if !crate::auth::driver_usable(&drv) {
                            return None;
                        }
                        let fresh = cache
                            .get(&name)
                            .map(|b| now - b.checked_at < AUTH_CACHE_TTL_SECS)
                            .unwrap_or(false);
                        (!fresh).then_some((name, drv, profile_env_map(raw_env)))
                    })
                    .collect()
            };
            // Séquentiel et borné : une sonde ≤20 s par agent, jamais
            // en parallèle (un spawn par agent suffirait à saturer).
            // L'env du profil accompagne la sonde — le badge reflète
            // le compte que les sessions utilisent réellement.
            for (name, drv, env) in stale {
                let probe =
                    tokio::task::spawn_blocking(move || crate::auth::probe_status_full(&drv, &env))
                        .await
                        .unwrap_or(crate::auth::StatusProbe {
                            status: AuthStatus::Unknown("probe join".into()),
                            refresh_expires_at: None,
                        });
                d.auth_status_cache.lock().unwrap().insert(
                    name,
                    AuthBadge {
                        state: probe.status.badge_state(),
                        checked_at: proto::now_unix(),
                        refresh_expires_at: probe.refresh_expires_at,
                    },
                );
            }
            d.auth_refresh_running
                .store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }

    /// Purge paresseuse des flux terminés depuis >2 min — appelée à
    /// chaque `auth_agent_login` pour garder la map bornée (les flux
    /// `done` restent interrogeables par auth_get pendant cette
    /// fenêtre pour que le client lise le résultat final).
    pub(crate) fn auth_flows_gc(&self) {
        let mut flows = self.auth_flows.lock().unwrap();
        flows.retain(|_, f| f.ended_secs_ago().map(|s| s < 120).unwrap_or(true));
    }
}

/// Env d'exécution d'un profil agent pour les commandes d'auth :
/// mêmes substitutions `{model}`/`{mode}` que le spawn de session
/// (vides ici — pas de modèle en contexte de login), valeurs vides
/// omises. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`… déterminent le compte
/// sondé/écrit : sans elles le CLI viserait le compte par défaut.
fn profile_env(p: &crate::server::cfg::AgentProfile) -> HashMap<String, String> {
    profile_env_map(p.env.clone())
}

/// Variante map nue (utilisée par le refresh qui n'a que l'env brute
/// du profil, pas la structure complète sous la main).
fn profile_env_map(raw: HashMap<String, String>) -> HashMap<String, String> {
    raw.into_iter()
        .map(|(k, v)| (k, v.replace("{model}", "").replace("{mode}", "")))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// Vrai si l'état de session correspond à un process agent vivant
/// (credentials chargés en mémoire, refreshs possibles) — utilisé par
/// la détection du risque de race de refresh sur `.credentials.json`.
/// Les états sans process (asleep = endormi, dead/interrupted =
/// agent mort) sont exclus ; « error » COMPTE : hold_error n'est
/// posé que sur un process vivant et la session ne passe « dead »
/// que si le process meurt ensuite — un « error » détient encore
/// ses jetons et peut rafraîchir (#480 review). « working »/
/// « running »/« idle »/« starting »/« spawning »/« compacting »/
/// « waiting_input » comptent tous pour la même raison.
fn session_agent_alive(state: &str) -> bool {
    !matches!(state, "asleep" | "dead" | "interrupted")
}

/// Instruction de repli générique quand aucun driver ne correspond.
fn manual_hint(agent: &str) -> String {
    format!(
        "aucun pilotage d'auth connu pour « {agent} » — ouvrez le terminal intégré de la session et lancez la commande de login du CLI"
    )
}

#[cfg(test)]
mod tests {
    use super::session_agent_alive;

    /// États avec process agent vivant (credentials en mémoire,
    /// refreshs possibles) vs états sans process — la détection du
    /// risque de race de refresh ne doit compter que les vivants.
    /// « error » compte : la retenue n'existe que sur un process
    /// vivant (hold_error exige is_alive).
    #[test]
    fn agent_alive_states() {
        for s in [
            "starting",
            "spawning",
            "running",
            "working",
            "waiting_input",
            "idle",
            "compacting",
            "error",
        ] {
            assert!(session_agent_alive(s), "{s} devrait être vivant");
        }
        for s in ["asleep", "dead", "interrupted"] {
            assert!(!session_agent_alive(s), "{s} ne devrait pas être vivant");
        }
    }
}
