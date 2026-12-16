//! Failover provider de l'orchestrateur (item #193).
//!
//! Changer un profil `*_agent` à chaud (`acctl comp set`, UI) ne
//! touche que les PROCHAINS spawns : les sessions déjà en backoff
//! `rate_limit` (`last_error.kind == "rate_limit"`, `error_hold` armé)
//! ou bloquées `quota` (forfait épuisé — même besoin de bascule)
//! retenteraient ou patieraient indéfiniment sur l'ancien provider —
//! et le mode sériel (`rate_limited_count > 0`) gèlerait toute la
//! pipeline.
//!
//! À chaque cycle, une session du composant (`origin:
//! component:backlog-orchestrator`) remplissant TOUS ces critères
//! est remplacée par une session équivalente sur le profil courant
//! de son rôle :
//!
//!   - `state == "error"` et `last_error.kind` ∈ {`rate_limit`,
//!     `quota`} — les holds `model`/`auth`/`other` relèvent d'une
//!     intervention manuelle, jamais d'un respawn automatique ;
//!   - `meta.agent` ≠ agent effectif du rôle (`agent_or`) — c'est le
//!     drift post-`comp set` qui déclenche le failover. Self-healing
//!     par construction : un restart entre le set et le tick, ou un
//!     spawn manqué, est rattrapé au cycle suivant sans file
//!     d'événements à rejouer ;
//!   - pas de waiter `ac-wait` vivant (`acwait_pending`) — une session
//!     endormie sous waiter doit continuer à être réveillée par le
//!     ping sur l'ancien provider ;
//!   - sessions actives (`working`, `compacting`, `waiting_input`,
//!     `idle`, `asleep` hors ac-wait) : jamais ciblées — elles
//!     finissent leur tour sur l'ancien provider.
//!
//! Par rôle :
//!
//!   - **worker** (`Backlog-W*`) : items `wip` possédés réassignés au
//!     nouveau SID (`--reassign --force`), PRs ouvertes du registre
//!     réattribuées (`prs.track` — `via: manual`, attribution
//!     délibérée), puis spawn d'un worker de reprise dont le prompt
//!     récapitule items + PRs + worktrees.
//!   - **planner/implementer** (`Backlog-P*`) : items `wip` réassignés
//!     au remplaçant — prompt planner (phase `planning`, avec le
//!     chemin du brouillon `PLAN_FILE` retrouvé dans le journal de
//!     l'ancienne session) ou implémenteur (phase `implementing`).
//!     `plan_marker_seq` de l'item est réinitialisé : le journal du
//!     nouveau SID repart à seq 1 et le watermark de l'ancien le
//!     rendrait invisible. Les items `plan_review`/`reviewing`
//!     gardent l'ancien `agent_id` — les chemins « planner mort »
//!     existants (verdict → release/re-spawn) les résorbent.
//!   - **reviewer** (`Backlog-R*`) : items `reviewing` →
//!     `--unclaim-review` (retour `plan_review`, le dispatch respawn
//!     un reviewer sur le nouveau profil), mappings `st.reviewers` /
//!     watermarks du SID abandonné — pas de spawn direct, le pipeline
//!     pourvoit.
//!   - **PR reviewer** (`PRReview-*`) : géré dans
//!     `orch_pr_review_tick` (orch_review.rs) — l'entrée
//!     `pr_reviews` repasse en `retry_wait` immédiat, la passe retry
//!     relance sur le nouveau profil.
//!
//! NB : le failover n'est PAS automatique côté provider — si le
//! nouveau profil partage le même compte/quota, le rate limit se
//! reproduira (et la session restera en backoff normal sur le bon
//! profil, sans nouvelle suppression : `meta.agent` correspond
//! désormais à l'agent effectif). C'est le choix du profil cible qui
//! appartient à l'utilisateur.

use super::orch::*;
use super::orch_plan;
use super::orch_review::err_kind_backoff;
use super::*;
use proto::SessionMeta;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

/// Rôle pipeline d'une session pour le failover — déduit du titre
/// (même convention que `role_of`, ordre reviewer → planner →
/// worker pour rester correct sous un `title_prefix` custom
/// recouvrant les préfixes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailRole {
    Worker,
    Planner,
    Reviewer,
}

/// La session est-elle un candidat failover ? Retourne le rôle, les
/// profils acceptés pour ce rôle et le profil de remplacement —
/// `None` sinon. Voir l'en-tête de module pour la liste exhaustive
/// des critères. Pour un worker, `expected` = profils des entrées du
/// `worker_pool` (count > 0) : un worker légitimement sur l'entrée 2
/// ne dérive PAS ; son entrée disparue du pool → failover vers la
/// 1re entrée restante. Sans pool : singleton `agent_or(worker_agent)`
/// — comportement historique inchangé.
fn fail_role(
    m: &SessionMeta,
    cfg: &cfg::OrchCfg,
    tasks: &[Task],
) -> Option<(FailRole, Vec<String>, String)> {
    if m.origin.as_deref() != Some(COMPONENT_ORIGIN)
        || m.state != "error"
        || !m
            .last_error
            .as_ref()
            .is_some_and(|e| err_kind_backoff(&e.kind))
        || acwait_pending(&m.id)
    {
        return None;
    }
    // Profils exigés par la spec `agent` des items wip possédés : un
    // exécutant spawné SUR le profil requis par l'item n'est pas en
    // drift (sinon un item spec'd claude sous planner_agent=devin
    // bouclerait en failover à chaque tick). La spec concerne
    // l'exécution — le reviewer garde `reviewer_agent`.
    let mut spec_agents: Vec<String> = tasks
        .iter()
        .filter(|t| task_agent(t) == m.id && task_status(t) == "wip")
        .map(task_spec_agent)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    spec_agents.sort();
    spec_agents.dedup();
    let (role, mut expected, replacement) = if m.title.starts_with(orch_plan::REVIEWER_PREFIX) {
        let a = cfg.agent_or(&cfg.reviewer_agent).to_string();
        (FailRole::Reviewer, vec![a.clone()], a)
    } else if m.title.starts_with(orch_plan::PLANNER_PREFIX) {
        let a = cfg.agent_or(&cfg.planner_agent).to_string();
        let mut e = vec![a.clone()];
        e.extend(spec_agents.iter().cloned());
        (FailRole::Planner, e, a)
    } else if m.title.starts_with(&cfg.title_prefix) {
        if cfg.worker_pool.is_empty() {
            let a = cfg.agent_or(&cfg.worker_agent).to_string();
            let mut e = vec![a.clone()];
            e.extend(spec_agents.iter().cloned());
            (FailRole::Worker, e, a)
        } else {
            // Entrées effectives (repli profil worker), count > 0
            // seuls : une entrée à 0 slot n'est pas un profil attendu.
            let entries = cfg.worker_entries();
            let mut expected: Vec<String> = entries
                .iter()
                .filter(|e| e.count > 0)
                .map(|e| e.profile.clone())
                .collect();
            expected.extend(spec_agents.iter().cloned());
            // Remplacement = 1re entrée du pool (ordre déclaré) —
            // failover_worker raffine par la spec des items.
            let replacement = entries
                .iter()
                .find(|e| e.count > 0)
                .map(|e| e.profile.clone())
                .unwrap_or_else(|| cfg.agent_or(&cfg.worker_agent).to_string());
            (FailRole::Worker, expected, replacement)
        }
    } else {
        return None;
    };
    expected.sort();
    expected.dedup();
    if expected.is_empty() || expected.iter().any(|a| a == &m.agent) {
        return None;
    }
    Some((role, expected, replacement))
}

/// Prompt du worker de reprise : le contexte de l'ancienne session
/// est perdu — items `wip` et PRs sont réinjectés explicitement.
const WORKER_FAILOVER_PROMPT: &str = r#"[Session created automatically by the backlog-orchestrator service — TAKEOVER worker after a provider profile switch (rate_limit/quota failover), not by a human or a parent session.]

You are a worker on the repo (cwd {WS}) — you replace a session destroyed because it was stuck in rate_limit or quota-blocked on the old profile. Its context is lost; the work is recoverable via the AgentBacklog queue, the worktrees and the PR registry.

Start by reading {RULES} — the repo's branch, PR, review, CI and merge rules live there and take precedence.

## ITEMS TO RESUME (wip, already assigned to you)
{ITEMS}

## OPEN PRs TO FOLLOW (already attributed to you in the registry)
{PRS}

## MISSION
1. For each item above: check its state (`agentbacklog --list --json`), find or create the dedicated worktree under {WORKTREE_DIR} (e.g. `git worktree add {WORKTREE_DIR}/<feat> -b <branch> origin/{BASE}` — NEVER in the main checkout {WS}; the exact convention is the repo rules' one), continue the work and drive the PR through the repo rules' full cycle (merge: {MERGE_RULE}); once the worktree exists, run `acctl cwd <its absolute path>` — the session terminal then opens there (re-declare if you move).
2. Continue until your items are `--done` and your PRs settled (merged or closed), then STOP outright. You NEVER run `agentbacklog --pop` yourself: the orchestrator dispatches the next work (one worker = one item; a pop would bypass the plan review in plan_review mode and the "fresh context per item" invariant).
3. `agentbacklog --done <ID> --agent-id "$AGENTCONTROL_SESSION"` per each item's done_when (`agentbacklog --list --json`: 'pr_merged' = your item's PR MERGED, 'deliverable' = its own criteria met, never waiting for a merge); unrecoverable blocker: `agentbacklog --release <ID> --agent-id "$AGENTCONTROL_SESSION"`, explain the reason, then stop.

Steps: publish your task's step list via `acctl steps set` (ac-steps skill, provisioned in your workspace) — a fresh list at the start of every new non-trivial request/item in the session (the panel tracks the current task, not session history), then an update at each step transition; the client's "Steps" panel shows it to the user.

Absolute rules: never stop/restart/touch the agentcontrol-daemon daemon; no secrets committed; push only to your PR branch; clean up your worktree at the end. Language: write PR text and review comments in the repository's language; reply in the user's language."#;

/// Note ajoutée aux prompts planner/implementer pour expliciter la
/// reprise — le reste du prompt standard s'applique tel quel.
const FAILOVER_NOTE: &str = r#"

## TAKEOVER (provider failover)
You are resuming the role of a session destroyed because it was stuck in rate_limit or quota-blocked on the old profile — its context is lost. The item is reassigned to you: do not call --claim or --pop for it, continue the work directly."#;

impl Daemon {
    /// Passe failover provider — appelée en tête de `orch_cycle`
    /// (avant le dispatch, pour que le pipeline profite du profil
    /// libéré dans le même tick). Traite workers, planners et
    /// reviewers ; les `PRReview-*` relèvent de `orch_review.rs`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn orch_failover_tick(
        self: &Arc<Self>,
        bin: &str,
        cfg: &cfg::OrchCfg,
        ws: &Path,
        tasks: &[Task],
        metas: &[SessionMeta],
        prs: &[proto::PrEntry],
        st: &mut OrchPersist,
    ) {
        // Snapshot des cibles : les suppressions/spawns mutent
        // `self.sessions` mais pas `metas` — itérer la liste figée.
        let targets: Vec<(SessionMeta, FailRole, String)> = metas
            .iter()
            .filter_map(|m| fail_role(m, cfg, tasks).map(|(r, _e, repl)| (m.clone(), r, repl)))
            .collect();
        for (m, role, effective) in targets {
            if !self.orch.is_enabled() {
                return;
            }
            info!(
                "orchestrator: provider failover — {} ({}) {} on « {} » → « {} »",
                m.title,
                m.id,
                m.last_error
                    .as_ref()
                    .map(|e| e.kind.as_str())
                    .unwrap_or("?"),
                m.agent,
                effective
            );
            match role {
                FailRole::Worker => self.failover_worker(bin, cfg, ws, &m, tasks, prs, st).await,
                FailRole::Planner => self.failover_planner(bin, cfg, ws, &m, tasks, st).await,
                FailRole::Reviewer => self.failover_reviewer(bin, ws, &m, tasks, st).await,
            }
        }
    }

    /// Suppression + purge des maps d'état indexées par SID — commune
    /// à tous les rôles (nudges, clean_since, assignments ; les
    /// watermarks par item sont gérés par l'appelant).
    async fn failover_rm(self: &Arc<Self>, sid: &str, st: &mut OrchPersist) {
        if let Err(e) = self.h_delete_session(sid.to_string()).await {
            warn!("orchestrator: failover rm {sid}: {e:#}");
        }
        st.nudges.remove(sid);
        st.plan_nudges.remove(sid);
        st.clean_since.remove(sid);
        st.assignments.remove(sid);
        st.reviewers.retain(|_, v| v.as_str() != sid);
    }

    /// Worker `Backlog-W*` : réassigne les items `wip`, réattribue
    /// les PRs ouvertes du registre, spawn le remplaçant, rm l'ancien.
    #[allow(clippy::too_many_arguments)]
    async fn failover_worker(
        self: &Arc<Self>,
        bin: &str,
        cfg: &cfg::OrchCfg,
        ws: &Path,
        m: &SessionMeta,
        tasks: &[Task],
        prs: &[proto::PrEntry],
        st: &mut OrchPersist,
    ) {
        let sid = m.id.as_str();
        let my_wip: Vec<Task> = tasks
            .iter()
            .filter(|t| task_agent(t) == sid && task_status(t) == "wip")
            .cloned()
            .collect();
        // Spec `agent` des items wip : un item spec'd n'est re-cueilli
        // que par une entrée de pool à ce profil — jamais reassigné à
        // un slot d'un autre agent. Specs contradictoires ou profil
        // absent du pool → session conservée (backoff), réessai au
        // prochain tick comme un spawn refusé.
        let mut spec_agents: Vec<&str> = my_wip
            .iter()
            .map(task_spec_agent)
            .filter(|s| !s.is_empty())
            .collect();
        spec_agents.sort();
        spec_agents.dedup();
        if spec_agents.len() > 1 {
            warn!(
                "orchestrator: worker failover {sid} — wip items require \
                 conflicting agents {spec_agents:?}, session kept"
            );
            return;
        }
        let entry = if let Some(req) = spec_agents.first() {
            match cfg
                .worker_entries()
                .into_iter()
                .find(|e| e.count > 0 && e.profile == *req)
            {
                Some(e) => e,
                None => {
                    warn!(
                        "orchestrator: worker failover {sid} — no pool \
                         entry for agent={req}, session kept"
                    );
                    return;
                }
            }
        } else {
            // Remplaçant = 1re entrée du pool (count > 0) — son
            // profil, modèle et effort sont propagés au spawn de
            // reprise ; sans pool, l'entrée implicite legacy =
            // worker_agent + valeurs globales, strictement identique
            // à avant.
            cfg.worker_entries()
                .into_iter()
                .find(|e| e.count > 0)
                .unwrap_or_else(|| cfg::WorkerPoolEntry {
                    profile: cfg.agent_or(&cfg.worker_agent).to_string(),
                    count: 1,
                    model: cfg.model.clone(),
                    effort: cfg.thought_level.clone(),
                    mode: cfg.mode.clone(),
                })
        };
        // Overrides model/effort de l'item (un worker = un item
        // en pratique ; le 1er wip spec'd fait foi pour le spawn) —
        // `mode` est résolu plus bas avec la spec en priorité.
        let mut eff = entry.clone();
        if let Some(t) = my_wip
            .iter()
            .find(|t| !task_spec_model(t).is_empty() || !task_spec_effort(t).is_empty())
        {
            for (dst, src) in [
                (&mut eff.model, task_spec_model(t)),
                (&mut eff.effort, task_spec_effort(t)),
            ] {
                if !src.is_empty() {
                    *dst = src.to_string();
                }
            }
        }
        let entry = eff;
        let new_agent = entry.profile.clone();
        let my_prs: Vec<proto::PrEntry> = prs
            .iter()
            .filter(|p| p.session == sid && !matches!(p.status.as_str(), "closed" | "merged"))
            .cloned()
            .collect();
        if my_wip.is_empty() && my_prs.is_empty() {
            // Rien à reprendre : suppression simple — le prochain
            // dispatch pourvoira si du travail existe.
            self.failover_rm(sid, st).await;
            return;
        }
        let items_txt = if my_wip.is_empty() {
            "(none — items settled)".to_string()
        } else {
            my_wip
                .iter()
                .map(|t| format!("- #{} {}", task_id(t), orch_plan::item_body(t)))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let prs_txt = if my_prs.is_empty() {
            "(none)".to_string()
        } else {
            my_prs
                .iter()
                .map(|p| {
                    format!(
                        "- {}#{} {}",
                        p.repo,
                        p.pr,
                        p.title.clone().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Workspace du remplaçant : celui de l'item wip à reprendre
        // (tag repo → repo_workspaces) ; worker sans wip (PR seules)
        // → workspace par défaut comme avant.
        let fo_ws = my_wip
            .first()
            .map(|t| cfg.workspace_for(task_repo(t)).to_string())
            .unwrap_or_else(|| cfg.workspace.clone());
        let fo_repo = my_wip.first().map(task_repo).unwrap_or("");
        let pairs: Vec<(&str, String)> = [
            ("WS", fo_ws.clone()),
            ("ITEMS", items_txt),
            ("PRS", prs_txt),
        ]
        .into_iter()
        .chain(orch_plan::workflow_pairs(cfg, fo_repo, &fo_ws))
        .collect();
        let prompt = orch_plan::fill(WORKER_FAILOVER_PROMPT, &pairs);
        // plan_review : les workers implémentent → implement_mode ;
        // sinon le mode historique du rôle — la spec `mode` de l'item
        // prime (premier wip spec'd, un worker = un item en pratique).
        let mode = my_wip
            .iter()
            .map(task_spec_mode)
            .find(|s| !s.is_empty())
            .unwrap_or(if cfg.plan_review {
                cfg.implement_mode.as_str()
            } else {
                cfg.mode.as_str()
            });
        st.counter += 1;
        let Some(nsid) = self
            .plan_spawn(
                st.counter,
                &cfg.title_prefix,
                &new_agent,
                mode,
                &entry.model,
                &entry.effort,
                prompt,
                &fo_ws,
                cfg,
            )
            .await
        else {
            // Spawn refusé : on NE touche pas à l'ancienne session —
            // elle reste en backoff et le prochain tick réessaiera
            // (spawn refusé = souvent quota/profile → attendre).
            warn!("orchestrator: worker failover {sid} — spawn {new_agent} refused, session kept");
            return;
        };
        for t in &my_wip {
            let id = task_id(t).to_string();
            let (rc, _o, e) = run_out(
                &[bin, "--reassign", &id, "--agent-id", &nsid, "--force"],
                ws,
            )
            .await
            .unwrap_or((-1, String::new(), "run_out failed".into()));
            if rc != 0 {
                warn!("orchestrator: failover --reassign #{id} → {nsid} rc={rc} {e}");
            }
        }
        // Réattribution registre PR : `session: Some` = upsert
        // délibéré (via: manual) — l'ancienne session est morte, la
        // nouvelle porte la suite (surveillance merge incluse).
        for p in &my_prs {
            let _ = self.prs.track(crate::prs::TrackIn {
                session: Some(nsid.clone()),
                repo: p.repo.clone(),
                pr: p.pr,
                forge: p.forge.clone(),
                host: p.host.clone(),
                change_id: p.change_id.clone(),
                url: Some(p.url.clone()),
                branch: p.branch.clone(),
                title: p.title.clone(),
                status: None,
                note: None,
                sync_fails: None,
                review: None,
                ci: None,
            });
        }
        info!(
            "orchestrator: failover worker {sid} → {nsid} ({} items, {} PRs)",
            my_wip.len(),
            my_prs.len()
        );
        self.failover_rm(sid, st).await;
    }

    /// Planner/implémenteur `Backlog-P*` : items `wip` → spawn du
    /// remplaçant (planner en phase planning, implémenteur en phase
    /// implementing) + `--reassign`. Items en review : l'ancien
    /// `agent_id` reste — les chemins « planner mort » du pipeline
    /// les résorbent (verdict → release/re-spawn).
    async fn failover_planner(
        self: &Arc<Self>,
        bin: &str,
        cfg: &cfg::OrchCfg,
        ws: &Path,
        m: &SessionMeta,
        tasks: &[Task],
        st: &mut OrchPersist,
    ) {
        let sid = m.id.as_str();
        let new_agent = cfg.agent_or(&cfg.planner_agent).to_string();
        let my_wip: Vec<Task> = tasks
            .iter()
            .filter(|t| task_agent(t) == sid && task_status(t) == "wip")
            .cloned()
            .collect();
        if my_wip.is_empty() {
            self.failover_rm(sid, st).await;
            return;
        }
        // Comme pour le worker : si un spawn est refusé (quota,
        // profile), l'ancienne session est CONSERVÉE — elle reste en
        // backoff et le prochain tick réessaiera pour les items non
        // encore remplacés. Suppression seulement quand tout est
        // réassigné (les items déjà partis ne lui appartiennent plus).
        let mut all_replaced = true;
        for t in &my_wip {
            if !self.orch.is_enabled() {
                return;
            }
            let key = task_id(t).to_string();
            let implementing = st.item_phase.get(&key).is_some_and(|p| p == "implementing");
            // Spec de l'item : le remplaçant reprend le profil exigé
            // (planner ET implémenteur = même exécutant) avec les
            // overrides model/effort/mode — prioritaire sur les valeurs
            // de rôle.
            let spec_agent = task_spec_agent(t);
            let spec_mode = task_spec_mode(t);
            let spec_model = task_spec_model(t);
            let spec_effort = task_spec_effort(t);
            let agent = if spec_agent.is_empty() {
                new_agent.as_str()
            } else {
                spec_agent
            };
            let (tpl, mode) = if implementing {
                (orch_plan::IMPLEMENTER_PROMPT, cfg.implement_mode.as_str())
            } else {
                (orch_plan::PLANNER_PROMPT, cfg.planner_mode.as_str())
            };
            let mode = if spec_mode.is_empty() {
                mode
            } else {
                spec_mode
            };
            // Workspace routé de l'item repris (tag repo →
            // repo_workspaces) — le remplaçant travaille dans le bon
            // checkout.
            let iws = cfg.workspace_for(task_repo(t)).to_string();
            let pairs: Vec<(&str, String)> = [
                ("ID", key.clone()),
                ("ITEM", orch_plan::item_body(t)),
                ("WS", iws.clone()),
                (
                    "ROUND",
                    t.get("review_round")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .to_string(),
                ),
                (
                    "PLAN",
                    orch_plan::clip_inline(
                        orch_plan::task_plan_content(t),
                        orch_plan::PLAN_INLINE_MAX,
                    ),
                ),
                ("DOD", task_dod(t).replace("<ID>", &key)),
            ]
            .into_iter()
            .chain(orch_plan::workflow_pairs(cfg, task_repo(t), &iws))
            .collect();
            let mut prompt = orch_plan::fill(tpl, &pairs);
            // Brouillon de plan déjà déposé par l'ancienne session :
            // le nouveau planner repart de ce fichier plutôt que de
            // zéro (marqueur PLAN_FILE retrouvé dans son journal).
            if !implementing {
                if let Ok(s) = self.get_session(sid).await {
                    if let Some((_seq, path)) = self.plan_marker(&s, m).await {
                        prompt.push_str(&format!(
                            "\n\nBrouillon de plan deja depose par la session precedente : {} — verifie-le et continue/affine au lieu de repartir de zero.",
                            path.display()
                        ));
                    }
                }
            }
            prompt.push_str(FAILOVER_NOTE);
            st.counter += 1;
            let Some(nsid) = self
                .plan_spawn(
                    st.counter,
                    orch_plan::PLANNER_PREFIX,
                    agent,
                    mode,
                    if spec_model.is_empty() {
                        cfg.model_or(&cfg.planner_model)
                    } else {
                        spec_model
                    },
                    if spec_effort.is_empty() {
                        cfg.effort_or(&cfg.planner_effort)
                    } else {
                        spec_effort
                    },
                    prompt,
                    &iws,
                    cfg,
                )
                .await
            else {
                warn!(
                    "orchestrator: planner failover {sid} — spawn {agent} refused for #{key}, session kept for retry"
                );
                all_replaced = false;
                continue;
            };
            let (rc, _o, e) = run_out(
                &[bin, "--reassign", &key, "--agent-id", &nsid, "--force"],
                ws,
            )
            .await
            .unwrap_or((-1, String::new(), "run_out failed".into()));
            if rc != 0 {
                warn!("orchestrator: failover --reassign #{key} → {nsid} rc={rc} {e}");
                self.plan_rm_session(&nsid, st).await;
                all_replaced = false;
                continue;
            }
            // Le journal du nouveau SID repart à seq 1 : sans reset,
            // le watermark de l'ancienne session masquerait ses
            // futurs marqueurs PLAN_FILE (plan_review) / verdict.
            st.plan_marker_seq.remove(&key);
            st.reviewer_seq.remove(&key);
            st.planner_seq.remove(&key);
            st.planner_claim_at.remove(&key);
            info!("orchestrator: planner failover {sid} → {nsid} for #{key}");
        }
        if all_replaced {
            self.failover_rm(sid, st).await;
        }
    }

    /// Reviewer `Backlog-R*` : items `reviewing` → `--unclaim-review`
    /// (le dispatch respawn un reviewer sur le nouveau profil au
    /// prochain tick) ; mappings et watermarks du SID abandonné.
    /// Pas de spawn direct — le pipeline pourvoit.
    async fn failover_reviewer(
        self: &Arc<Self>,
        bin: &str,
        ws: &Path,
        m: &SessionMeta,
        tasks: &[Task],
        st: &mut OrchPersist,
    ) {
        let sid = m.id.as_str();
        let mut keys: Vec<String> = Vec::new();
        for t in tasks.iter().filter(|t| {
            task_status(t) == "reviewing"
                && t.get("reviewer_id").and_then(Value::as_str) == Some(sid)
        }) {
            let key = task_id(t).to_string();
            let (rc, _o, e) = run_out(&[bin, "--unclaim-review", &key], ws)
                .await
                .unwrap_or((-1, String::new(), "run_out failed".into()));
            if rc != 0 {
                warn!("orchestrator: failover --unclaim-review #{key} rc={rc} {e}");
            }
            keys.push(key);
        }
        // Items mappés à ce reviewer hors review active (plan_review
        // entre rounds, wip deny/conditional) : le mapping saute —
        // le dispatch respawne un reviewer frais — et les watermarks
        // sont purgés : le journal du nouveau SID repart à seq 1,
        // l'ancien watermark masquerait ses marqueurs de verdict.
        for (key, rsid) in st.reviewers.iter() {
            if rsid.as_str() == sid && !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        for key in &keys {
            st.reviewers.remove(key);
            st.reviewer_seq.remove(key);
            st.planner_seq.remove(key);
            st.planner_claim_at.remove(key);
            st.review_started.remove(key);
            st.review_retry.remove(key);
        }
        self.failover_rm(sid, st).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::orch_review::PR_REVIEW_ORIGIN;
    use super::*;
    use proto::LastError;

    fn meta(id: &str, title: &str, agent: &str) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            agent: agent.into(),
            title: title.into(),
            cwd: String::new(),
            reported_cwd: None,
            created_at: String::new(),
            native_session_id: None,
            mode: None,
            model: None,
            model_source: None,
            model_override_sid: None,
            supports_load: None,
            available_modes: vec![],
            available_commands: vec![],
            available_models: vec![],
            advisor: None,
            advisor_models: vec![],
            config_options: vec![],
            pending_config: Default::default(),
            desired_config: Default::default(),
            state: "error".into(),
            group: None,
            spawned_by: None,
            display_parent: None,
            origin: Some(COMPONENT_ORIGIN.into()),
            context_used: None,
            context_size: None,
            consumption: None,
            last_error: Some(LastError {
                message: "rl".into(),
                kind: "rate_limit".into(),
                at: String::new(),
                count: 1,
                retry_at: None,
            }),
            wait: None,
            state_since: None,
        }
    }

    fn cfg() -> cfg::OrchCfg {
        cfg::OrchCfg {
            agent: "devin".into(),
            worker_agent: "cursor".into(),
            planner_agent: String::new(),
            reviewer_agent: "claude".into(),
            pr_reviewer_agent: String::new(),
            title_prefix: "Backlog-W".into(),
            ..Default::default()
        }
    }

    #[test]
    fn prompt_failover_sans_workflow_en_dur() {
        // Item #319 : le prompt de reprise ne récite aucune règle
        // propre à un repo (branche, forge, convention de worktree).
        for tpl in [WORKER_FAILOVER_PROMPT, FAILOVER_NOTE] {
            for b in [
                "next_release",
                "gh pr",
                "gh api",
                "/mr review",
                "Verdict:",
                "ac-<feat>",
                "worktrees/ac",
                "AGENTS.md",
                "CLAUDE.md",
            ] {
                assert!(!tpl.contains(b), "« {b} » dans un prompt intégré");
            }
        }
    }

    #[test]
    fn fail_role_rate_limit_sur_perime() {
        let c = cfg();
        // Worker sur « cursor » = worker_agent → pas de drift.
        let m = meta("s-1", "Backlog-W1 #42 · t", "cursor");
        assert!(fail_role(&m, &c, &[]).is_none());
        // Worker sur « devin » (ancien worker_agent ou fallback agent)
        // → worker, effectif cursor.
        let m = meta("s-1", "Backlog-W1 #42 · t", "devin");
        assert_eq!(
            fail_role(&m, &c, &[]),
            Some((
                FailRole::Worker,
                vec!["cursor".to_string()],
                "cursor".to_string()
            ))
        );
        // Planner : planner_agent vide → fallback agent=devin ; session
        // sur cursor → planner, effectif devin.
        let m = meta("s-2", "Backlog-P3", "cursor");
        assert_eq!(
            fail_role(&m, &c, &[]),
            Some((
                FailRole::Planner,
                vec!["devin".to_string()],
                "devin".to_string()
            ))
        );
        // Reviewer : reviewer_agent=claude ; session sur devin → drift.
        let m = meta("s-3", "Backlog-R2", "devin");
        assert_eq!(
            fail_role(&m, &c, &[]),
            Some((
                FailRole::Reviewer,
                vec!["claude".to_string()],
                "claude".to_string()
            ))
        );
    }

    #[test]
    fn fail_role_worker_pool_profils_attendus() {
        let mut c = cfg();
        // Pool : devin×1 + claude×1 — cursor n'est plus un profil
        // worker attendu.
        c.worker_pool = vec![
            cfg::WorkerPoolEntry {
                profile: "devin".into(),
                count: 1,
                ..Default::default()
            },
            cfg::WorkerPoolEntry {
                profile: "claude".into(),
                count: 1,
                ..Default::default()
            },
        ];
        // Worker sur claude = entrée 2 du pool → PAS de drift.
        let m = meta("s-1", "Backlog-W1", "claude");
        assert!(fail_role(&m, &c, &[]).is_none());
        // Worker sur cursor (worker_agent legacy) → drift vers la
        // 1re entrée du pool (devin).
        let m = meta("s-2", "Backlog-W2", "cursor");
        assert_eq!(
            fail_role(&m, &c, &[]),
            Some((
                FailRole::Worker,
                vec!["claude".to_string(), "devin".to_string()],
                "devin".to_string()
            ))
        );
        // Entrée à count=0 : son profil ne compte plus comme attendu.
        c.worker_pool[1].count = 0;
        let m = meta("s-3", "Backlog-W3", "claude");
        assert!(fail_role(&m, &c, &[]).is_some());
    }

    #[test]
    fn fail_role_ignore_hold_etranger_et_actif() {
        let c = cfg();
        // Hold model → jamais failover.
        let mut m = meta("s-1", "Backlog-W1", "devin");
        m.last_error = Some(LastError {
            message: "x".into(),
            kind: "model".into(),
            at: String::new(),
            count: 1,
            retry_at: None,
        });
        assert!(fail_role(&m, &c, &[]).is_none());
        // Hold quota (forfait épuisé) + drift de profil → failover :
        // le changement de `*_agent` est la sortie du blocage.
        let mut m = meta("s-1", "Backlog-W1", "devin");
        m.last_error = Some(LastError {
            message: "usage limit".into(),
            kind: "quota".into(),
            at: String::new(),
            count: 1,
            retry_at: None,
        });
        assert_eq!(
            fail_role(&m, &c, &[]),
            Some((
                FailRole::Worker,
                vec!["cursor".to_string()],
                "cursor".to_string()
            ))
        );
        // Session active (working) → pas de drift même si agent diffère.
        let mut m = meta("s-1", "Backlog-W1", "devin");
        m.state = "working".into();
        assert!(fail_role(&m, &c, &[]).is_none());
        // Origin manager → exclue.
        let mut m = meta("s-1", "Backlog-W1", "devin");
        m.origin = Some(MANAGER_ORIGIN.into());
        assert!(fail_role(&m, &c, &[]).is_none());
        // Origin PRReview → hors périmètre de cette passe (gérée par
        // orch_review) — le titre PRReview-* ne matcherait aucun
        // préfixe de toute façon.
        let mut m = meta("s-4", "PRReview-12", "devin");
        m.origin = Some(PR_REVIEW_ORIGIN.into());
        assert!(fail_role(&m, &c, &[]).is_none());
    }

    #[test]
    fn fail_role_spec_agent_des_items_wip() {
        let c = cfg(); // worker_agent=cursor, planner→devin, reviewer=claude
                       // Worker spawné SUR le profil exigé par son item wip
                       // (agent=claude) : pas de drift même hors worker_agent —
                       // sinon il bouclerait en failover à chaque tick.
        let wip_spec = vec![serde_json::json!({
            "id": 7, "status": "wip", "agent_id": "s-1",
            "agent": "claude"
        })];
        let m = meta("s-1", "Backlog-W1 #7", "claude");
        assert!(fail_role(&m, &c, &wip_spec).is_none());
        // …mais sur un AUTRE profil que la spec → drift, et le
        // profil spec'd entre dans les attendus.
        let m = meta("s-1", "Backlog-W1 #7", "devin");
        let r = fail_role(&m, &c, &wip_spec).unwrap();
        assert_eq!(r.0, FailRole::Worker);
        assert!(r.1.contains(&"claude".to_string()));
        // Planner idem : item spec'd planner_agent → exécutant = spec.
        let m = meta("s-2", "Backlog-P3", "claude");
        let wip_p = vec![serde_json::json!({
            "id": 8, "status": "wip", "agent_id": "s-2",
            "agent": "claude"
        })];
        assert!(fail_role(&m, &c, &wip_p).is_none());
        // Reviewer : la spec d'exécution ne s'applique PAS — même un
        // item spec'd agent=devin ne sort pas le reviewer du drift
        // (reviewer_agent=claude reste la seule référence).
        let m = meta("s-3", "Backlog-R2", "devin");
        let reviewing = vec![serde_json::json!({
            "id": 9, "status": "reviewing", "agent_id": "s-3",
            "reviewer_id": "s-3", "agent": "devin"
        })];
        assert!(fail_role(&m, &c, &reviewing).is_some());
        // Item non wip / non possédé → spec ignorée.
        let m = meta("s-1", "Backlog-W1 #7", "devin");
        let done_item = vec![serde_json::json!({
            "id": 7, "status": "done", "agent_id": "s-1", "agent": "claude"
        })];
        assert!(fail_role(&m, &c, &done_item).is_some());
    }
}
