//! Watcher CI des branches d'intégration (`ci_watch`, `ci_watch_secs`).
//!
//! Problème couvert : la branche d'intégration peut passer au rouge
//! pour une cause exonère (DB d'advisories mise à jour, rate-limit
//! d'un registry, runner déprécié) — aucun push n'est en cause, donc
//! aucun pipeline de PR ne « porte » le signal. Sans ce watcher, le
//! rouge reste invisible jusqu'au prochain rapport humain et les
//! merges continuent pendant ce temps (les checks requis au merge
//! n'incluent pas les jobs advisory).
//!
//! À chaque `ci_watch_secs`, pour chaque workspace routé
//! (`repo_workspaces` + le workspace par défaut) : remote `origin`
//! résolu en forge (`remote_forge`), puis `ForgeClient::branch_ci`
//! sur `integration_branch`. Un état `failure` crée — une seule fois
//! par rouge — un item backlog prioritaire de fix, taggé du repo du
//! workspace ; la dédup scanne les items non soldés (un item soldé
//! n'empêche pas un nouvel item si le rouge persiste : le fix a
//! échoué ou était incomplet). `pending`/`success`/illisible =
//! rien.
//!
//! Volontairement en lecture seule côté forge : aucune annotation,
//! aucun commentaire — la boucle backlog existante (worker → PR →
//! review → merge) est le canal de réaction. Le gate pré-merge
//! (`.devin/hooks/block-merge.py` côté repo, règles du workspace
//! côté process) empêche la cascade pendant que l'item est traité.

use super::orch::*;
use super::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// Préfixe des titres d'items « CI rouge » créés par ce watcher — la
/// dédup matche dessus (stable : ne pas reformuler sans reporter la
/// dédup).
const CI_ITEM_MARK: &str = "CI rouge sur";

/// Description de l'item auto — `{BRANCH}` `{REPO}` `{WS}` sont
/// substitués à la création.
const CI_ITEM_DESC: &str = r#"[Item created automatically by backlog-orchestrator: red pipeline detected on the integration branch.]

The orchestrator's CI watch probed `{BRANCH}` on `{REPO}` ({WS}) and the branch head's checks are FAILING — merges into `{BRANCH}` are gated while this is red, and every new merge makes the signal harder to read.

MISSION:

1. Identify what is red: `git -C {WS} fetch origin && gh run list --repo {REPO} --branch {BRANCH} --limit 10` (or the repo's forge CLI equivalent — check-runs/statuses on the branch head). Distinguish a real regression from an exogenous cause (advisory DB update, registry rate-limit, deprecated runner).
2. Fix forward: dedicated worktree under the repo's worktree convention based on `origin/{BRANCH}` -> branch -> push -> draft PR -> review -> merge per the repo's rules. The fix PR's own checks must be green; label it `ci-override` if the repo's merge gate requires it to merge while `{BRANCH}` is still red — that IS the fix-forward path.
3. If the red is exogenous and unfixable from the repo (external outage), say so in the item/PR and release it back — do NOT merge workarounds that hide the signal.

Done when the item's PR is merged (done_when=pr_merged) — merging the fix is what turns `{BRANCH}` green again."#;

/// `cwd` configuré (`~`/`$VAR` possibles) → chemin absolu pour les
/// sondes — même expansion que les cwd de session.
fn ws_path(raw: &str) -> PathBuf {
    crate::server::expand_cwd(raw)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(raw))
}

impl Daemon {
    /// Une passe du watcher CI — appelée depuis `orch_cycle` avec le
    /// snapshot d'état du tick (persisté en fin de cycle :
    /// `ci_watch_at` y vit). Best-effort : une forge muette ou un
    /// `agentbacklog` en échec ne casse jamais le cycle.
    pub(crate) async fn orch_ci_watch(
        self: &Arc<Self>,
        bin: &str,
        cfg: &cfg::OrchCfg,
        ws: &Path,
        tasks: &[Task],
        st: &mut OrchPersist,
    ) {
        // Sous watch_prs : « file seule » = aucune sonde forge.
        if !cfg.ci_watch || !cfg.watch_prs {
            return;
        }
        let now = now_secs();
        let period = cfg.ci_watch_secs.max(30) as f64;
        if now - st.ci_watch_at < period {
            return;
        }
        // Horodaté AVANT les sondes : un cycle avorté en vol ne
        // relance pas une rafale de `gh api` à chaque tick.
        st.ci_watch_at = now;
        let branch = cfg.integration_branch.trim().to_string();
        if branch.is_empty() {
            return;
        }
        // Cibles : workspace par défaut (repo non taggé) + chaque
        // workspace routé (tag = label repo_workspaces). Dédup sur le
        // cwd — deux labels vers le même chemin ne sondent qu'une fois.
        let mut targets: Vec<(String, PathBuf)> = vec![(String::new(), ws.to_path_buf())];
        for (label, cwd) in &cfg.repo_workspaces {
            let p = ws_path(cwd);
            if !targets.iter().any(|(_, w)| *w == p) {
                targets.push((label.clone(), p));
            }
        }
        // Sonde forge par workspace — spawn_blocking : remote_forge
        // lance git, branch_ci lance gh/glab ou du HTTP.
        let forges = Arc::clone(&self.forges);
        let branch_c = branch.clone();
        let probed = tokio::task::spawn_blocking(move || {
            let f = forges.read().unwrap();
            let set = f.set.list_json();
            let Some(set) = set.as_array() else {
                return Vec::new();
            };
            targets
                .iter()
                .filter_map(|(label, path)| {
                    let (kind, host, repo) = crate::forges::remote_forge(&f.set, path)?;
                    let client = forgesync::client_for(set, &kind, &host, &repo, path)?;
                    let state = client.branch_ci(&branch_c)?;
                    Some((label.clone(), repo, state))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (label, repo, state) in probed {
            if state != "failure" {
                continue;
            }
            // Dédup : un item non soldé pour ce repo couvrant cette
            // branche existe déjà — pas de second item à chaque
            // période tant que le fix n'est pas livré. Le test sur la
            // description évite qu'un ancien item d'une autre branche
            // d'intégration déduplique à tort (renommage de branche).
            let covered = tasks.iter().any(|t| {
                task_status(t) != "done"
                    && t.get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|ti| ti.contains(CI_ITEM_MARK))
                    && task_repo(t) == label
                    && t.get("description")
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.contains(&branch))
            });
            if covered {
                continue;
            }
            self.orch_ci_add_item(bin, cfg, &label, &repo, &branch, ws)
                .await;
        }
    }

    /// `agentbacklog --add` de l'item « CI rouge » pour un workspace —
    /// `--repo <label>` pour un workspace routé, rien pour le
    /// workspace par défaut (item non taggé → dispatch sur
    /// `workspace`). `--bump` en suivi : le fix d'un rouge est
    /// prioritaire par nature. Best-effort : rc≠0 → warn, jamais
    /// d'erreur fatale.
    async fn orch_ci_add_item(
        &self,
        bin: &str,
        cfg: &cfg::OrchCfg,
        label: &str,
        repo: &str,
        branch: &str,
        ws: &Path,
    ) {
        // Checkout cible AVANT la description : `{WS}` doit pointer le
        // dépôt routé (repo_workspaces), pas le workspace par défaut —
        // la mission du worker s'y réfère explicitement.
        let target_ws = if label.is_empty() {
            ws.to_path_buf()
        } else {
            cfg.repo_workspaces
                .get(label)
                .map(|c| ws_path(c))
                .unwrap_or_else(|| ws.to_path_buf())
        };
        let short = repo.rsplit('/').next().unwrap_or(repo);
        let title = format!("{CI_ITEM_MARK} `{branch}` — {short}");
        let desc = CI_ITEM_DESC
            .replace("{BRANCH}", branch)
            .replace("{REPO}", repo)
            .replace("{WS}", &target_ws.display().to_string());
        let mut argv: Vec<&str> = vec![bin, "--add", &title, "--desc", &desc];
        let repo_arg;
        if !label.is_empty() {
            repo_arg = label.to_string();
            argv.push("--repo");
            argv.push(&repo_arg);
        }
        // plan_review : fix-forward = implémentation directe, pas de
        // boucle plan/review (même choix que l'item patchnotes).
        if cfg.plan_review {
            argv.push("--no-plan");
        }
        argv.push("--json");
        let Ok((rc, out, err)) = run_out(&argv, &target_ws).await else {
            return;
        };
        if rc != 0 {
            warn!("orchestrator: ci_watch item add rc={rc} err={err}");
            return;
        }
        let id = serde_json::from_str::<Value>(&out)
            .ok()
            .and_then(|v| v.get("id").and_then(Value::as_u64))
            .or_else(|| {
                out.split(|c: char| !c.is_ascii_digit())
                    .rfind(|s| !s.is_empty())
                    .and_then(|s| s.parse().ok())
            });
        info!("orchestrator: ci_watch — `{branch}` red on {repo} → backlog item {id:?}");
        if let Some(id) = id {
            let _ = run_out(&[bin, "--bump", &id.to_string()], &target_ws).await;
        }
    }
}
