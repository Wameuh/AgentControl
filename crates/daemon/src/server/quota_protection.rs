//! Handler `QuotaProtection` (#544) — toggle « Protection quota » de
//! l'UI session au-dessus du composant `devin-quota-autopilot`.
//!
//! `mode` absent → lecture d'état ; `"off"|"fallback"|"stop"` →
//! armement/désarmement avec toute la plomberie : installation
//! catalogue + démarrage du composant si besoin, écriture de la
//! chaîne dans la config du composant (re-lue à chaque tick — pas de
//! restart). Les chaînes `managed_by != "ui"` (panneau composants, CLI)
//! ne sont jamais écrasées : Set sur chaîne étrangère → erreur franche.

use super::*;
use crate::quota_protection as qp;

/// Modèles de session non éligibles : la protection quota ne vise que
/// les sessions `devin` (GetUserStatus / rate_limit du compte).
const ELIGIBLE_AGENT: &str = "devin";

impl Daemon {
    /// `QuotaProtection{session, mode?}` → état complet dans les deux
    /// sens (la réponse du set = relecture, l'UI n'a rien à reshaper).
    pub(super) async fn h_quota_protection(
        self: &Arc<Self>,
        session: String,
        mode: Option<String>,
    ) -> Result<Value> {
        let s = self
            .sessions
            .read()
            .await
            .get(&session)
            .cloned()
            .with_context(|| format!("unknown session: {session}"))?;
        let meta = s.meta_snapshot();
        if mode.is_none() {
            return Ok(self.qp_state(&meta, &session).await);
        }
        let mode = mode.unwrap();
        anyhow::ensure!(
            matches!(mode.as_str(), "off" | "fallback" | "stop"),
            "unknown quota protection mode: {mode} (off|fallback|stop)"
        );
        self.qp_apply(&s, &meta, &session, &mode).await?;
        Ok(self.qp_state(&meta, &session).await)
    }

    /// État lu : éligibilité, composant, chaîne de la session,
    /// support du mode stop (sonde `--version` du script).
    async fn qp_state(&self, meta: &proto::SessionMeta, session: &str) -> Value {
        let spec = self.components.spec_of(qp::COMPONENT_NAME).await;
        let mut component = json!({ "installed": false, "state": "absent", "version": null });
        let mut chains = HashMap::new();
        if let Some(spec) = &spec {
            let st = self.components.status_of(spec).await;
            component = json!({
                "installed": true,
                "state": st.state,
                "version": st.version,
            });
            chains = qp::read_chains(&qp::config_path(spec, self.components.root_dir()));
        }
        let chain = qp::chain_info(&chains, session);
        // Sonde --version seulement si le composant existe (sinon
        // stop_supported=false de toute façon — économise un spawn).
        let version = match &spec {
            Some(sp) => qp::script_version(sp).await,
            None => None,
        };
        // Composant absent → installable : la recette embarque le script
        // 0.2.0 de cette release, donc stop reste proposable — le set
        // re-sondera APRÈS installation (qp_apply). Composant présent
        // mais sonde < 0.2.0/illisible → stop grisé, raison exposée.
        let stop_ok = spec.is_none() || qp::stop_supported(version.as_deref());
        let stop_reason = (!stop_ok).then(|| {
            "autopilot script too old — reinstall it via the components \
             panel (catalog) to enable the stop action"
                .to_string()
        });
        let mode = chain
            .as_ref()
            .map(|c| c.action.clone())
            .unwrap_or_else(|| "off".into());
        json!({
            "supported": true,
            "eligible": meta.agent == ELIGIBLE_AGENT,
            "mode": mode,
            "chain_state": chain.as_ref().map(|c| c.state.clone()),
            "managed": chain.as_ref().map(|c| c.managed).unwrap_or(false),
            "chain": chain.as_ref().map(|c| json!({
                "action": c.action, "state": c.state, "at_pct": c.at_pct,
                "premium": c.premium, "fallback": c.fallback,
            })),
            "component": component,
            "stop_supported": stop_ok,
            "stop_reason": stop_reason,
        })
    }

    /// Applique un mode : off = retrait de la chaîne UI ; fallback/stop
    /// = installation + démarrage du composant si besoin puis écriture
    /// de la chaîne (premium = modèle courant, ou premium existant
    /// conservé d'une chaîne UI déjà posée — ex. re-armement après
    /// « fired » où la session est sur le modèle de repli).
    async fn qp_apply(
        self: &Arc<Self>,
        s: &Arc<Session>,
        meta: &proto::SessionMeta,
        session: &str,
        mode: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            meta.agent == ELIGIBLE_AGENT,
            "quota protection is only available on devin sessions"
        );
        // 0. Off : retrait seul — JAMAIS d'installation/démarrage à
        // cette occasion (un toggle inactif ne doit rien changer).
        // La garde « chaîne étrangère » s'applique aussi ici : off ne
        // doit pas retirer une chaîne posée à la main.
        if mode == "off" {
            if let Some(spec) = self.components.spec_of(qp::COMPONENT_NAME).await {
                let cfg_path = qp::config_path(&spec, self.components.root_dir());
                let mut chains = qp::read_chains(&cfg_path);
                if let Some(c) = qp::chain_info(&chains, session) {
                    anyhow::ensure!(
                        c.managed,
                        "a manually-configured quota chain exists for this \
                         session — remove it via the components panel first"
                    );
                }
                qp::remove_chain(&mut chains, session);
                qp::write_chains(&cfg_path, &chains, None)?;
            }
            return Ok(());
        }
        // 1. Composant : absent → install catalogue ; arrêté → start.
        let mut spec = self.components.spec_of(qp::COMPONENT_NAME).await;
        if spec.is_none() {
            // La recette est auditable (WriteFile borné HOME + chmod +
            // upsert) — jamais de commande client.
            self.components.install(qp::COMPONENT_NAME, None).await?;
            spec = self.components.spec_of(qp::COMPONENT_NAME).await;
            anyhow::ensure!(
                spec.is_some(),
                "quota autopilot installed but no spec found"
            );
        }
        let spec = spec.unwrap();
        let st = self.components.status_of(&spec).await;
        let alive = matches!(
            st.state,
            proto::ComponentState::Running
                | proto::ComponentState::Starting
                | proto::ComponentState::Degraded
        );
        if !alive {
            self.components.start(qp::COMPONENT_NAME).await?;
        }
        let cfg_path = qp::config_path(&spec, self.components.root_dir());
        // Lecture d'amorçage (premium/at + garde fail-fast) — la carte
        // réellement écrite est relue fraîchement avant write_chains.
        let chains = qp::read_chains(&cfg_path);
        let existing = qp::chain_info(&chains, session);
        // Chaîne étrangère (manuelle) : jamais écrasée — le toggle
        // refuse tant qu'elle existe (retrait manuel via le panneau
        // composants / `chain rm`).
        if let Some(c) = &existing {
            anyhow::ensure!(
                c.managed,
                "a manually-configured quota chain exists for this session — \
                 remove it via the components panel first"
            );
        }
        // 2. Stop : exige la sonde --version ≥ 0.2.0.
        if mode == "stop" {
            let v = qp::script_version(&spec).await;
            anyhow::ensure!(
                qp::stop_supported(v.as_deref()),
                "the installed quota autopilot does not support the stop \
                 action — reinstall it via the catalog (Components panel)"
            );
        }
        // 3. Premium : modèle courant, sauf réutilisation du premium
        // d'une chaîne UI existante (re-armement : la session peut
        // être sur le fallback — remettre le premium, pas le figer).
        let premium = existing
            .as_ref()
            .map(|c| c.premium.clone())
            .filter(|p| !p.is_empty())
            .or_else(|| meta.model.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "current model unknown — the quota chain needs the \
                     premium model to watch"
                )
            })?;
        // 4. Fallback : modèle « Free » vérifiable (cost-map ∩ valeurs
        // connues de la session) — jamais de repli payant deviné.
        let fallback = if mode == "fallback" {
            let known = crate::server::orch_cfg::meta_config_values(meta, "model");
            let command = self
                .agent_profile(ELIGIBLE_AGENT)
                .await
                .map(|p| misc::effective_command(&p.commands).to_vec())
                .unwrap_or_default();
            let costs = if command.is_empty() {
                HashMap::new()
            } else {
                self.model_costs.get(ELIGIBLE_AGENT, &command).await
            };
            Some(qp::pick_fallback(&known, &costs).ok_or_else(|| {
                anyhow::anyhow!(
                    "no verifiable free fallback model for this session — \
                         use the stop mode instead"
                )
            })?)
        } else {
            None
        };
        let at = existing
            .as_ref()
            .map(|c| c.at_pct)
            .unwrap_or_else(|| qp::read_threshold(&cfg_path));
        // 5. Écriture fusionnée — miroir de `_save_merged` de
        // l'autopilot : RELECTURE FRAÎCHE au moment d'écrire. La
        // sélection du fallback a pu sonder longs instants pendant
        // lesquels un `chain set/rm` CLI, le panneau composants ou le
        // moteur ont pu toucher la config — la map lue au départ
        // écraserait ces mutations. On ne touche que la clé de cette
        // session (et la garde managed_by est rejouée sur la valeur
        // fraîche : une chaîne étrangère posée entre-temps n'est pas
        // squattée).
        let mut chains = qp::read_chains(&cfg_path);
        if let Some(c) = qp::chain_info(&chains, session) {
            anyhow::ensure!(
                c.managed,
                "a manually-configured quota chain exists for this session — \
                 remove it via the components panel first"
            );
        }
        qp::upsert_chain(
            &mut chains,
            session,
            &premium,
            mode,
            fallback.as_deref(),
            at,
        );
        qp::write_chains(&cfg_path, &chains, None)?;
        // 6. Le modèle doit égaler le premium de la chaîne (l'engine
        // désarme sinon après la grâce de 120 s) : ré-alignement via le
        // chemin gardé set_model — no-op si déjà dessus. La meta est
        // RELUE : les sondes ci-dessus ont pu durer, un changement de
        // modèle de l'utilisateur entre-temps ne doit pas être écrasé.
        if s.meta_snapshot().model.as_deref() != Some(premium.as_str()) {
            s.set_model(&premium).await?;
        }
        Ok(())
    }
}
