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
use crate::auth::{AuthEvent, AuthFlow, AuthSink, AuthStatus, LoginMode};

/// Instantané persisté en mémoire du dernier statut sondé par agent —
/// badge « auth expirée » de list_agents (rafraîchi en tâche de fond,
/// throttle AUTH_CACHE_TTL ; jamais de sonde synchrone dans le chemin
/// de list_agents).
pub(crate) const AUTH_CACHE_TTL_SECS: i64 = 600;

pub(crate) type AuthCache = HashMap<String, (Option<bool>, i64)>;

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
        let status = if usable {
            // Sonde synchrone bornée (≤20 s) — spawn_blocking pour ne
            // pas geler l'executor async.
            let d = driver.clone();
            tokio::task::spawn_blocking(move || crate::auth::probe_status(&d, &env))
                .await
                .unwrap_or(AuthStatus::Unknown("probe join".into()))
        } else {
            AuthStatus::Unknown(format!("{} not found", driver.tool))
        };
        let now = proto::now_unix();
        {
            let mut cache = self.auth_status_cache.lock().unwrap();
            cache.insert(agent.clone(), (status.logged_in(), now));
        }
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
        });
        // Code d'erreur structuré pour le client : logged_in=false →
        // badge ; null → inconnu.
        v["state"] = match status.logged_in() {
            Some(true) => json!("ok"),
            Some(false) => json!("expired"),
            None => json!("unknown"),
        };
        Ok(v)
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
        // = paste-code (claude) ; « api_key » = stdin (codex). Une
        // méthode inconnue ou sans driver correspondant est refusée.
        if let Some(m) = method.as_deref() {
            let ok = match m {
                "oauth" => driver.mode == LoginMode::PasteCode,
                "api_key" => driver.mode == LoginMode::ApiKeyStdin,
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
        // Single-flight + création + insertion sous UN verrou :
        // AuthFlow::start est synchrone (fork/exec, pas d'AIO) — deux
        // auth_agent_login concurrents pour le même agent ne peuvent
        // pas créer deux flux (le second reçoit already_running).
        let mut flows = self.auth_flows.lock().unwrap();
        for f in flows.values() {
            if f.agent == agent {
                let snap = f.snapshot();
                let st = snap["state"].as_str().unwrap_or("");
                if !matches!(st, "done" | "failed" | "cancelled") {
                    let mut v = snap;
                    v["already_running"] = json!(true);
                    return Ok(v);
                }
            }
        }
        let flow = AuthFlow::start(
            flow_id.clone(),
            agent.clone(),
            driver.clone(),
            env,
            sink,
            status_probe,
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
            Some((logged_in, checked_at)) => json!({
                "state": match logged_in {
                    Some(true) => "ok",
                    Some(false) => "expired",
                    None => "unknown",
                },
                "checked_at": checked_at,
            }),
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
                            .map(|(_, t)| now - *t < AUTH_CACHE_TTL_SECS)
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
                let status =
                    tokio::task::spawn_blocking(move || crate::auth::probe_status(&drv, &env))
                        .await
                        .unwrap_or(AuthStatus::Unknown("probe join".into()));
                d.auth_status_cache
                    .lock()
                    .unwrap()
                    .insert(name, (status.logged_in(), proto::now_unix()));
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

/// Instruction de repli générique quand aucun driver ne correspond.
fn manual_hint(agent: &str) -> String {
    format!(
        "aucun pilotage d'auth connu pour « {agent} » — ouvrez le terminal intégré de la session et lancez la commande de login du CLI"
    )
}
