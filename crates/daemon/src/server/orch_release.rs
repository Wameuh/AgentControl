//! Watcher des builds de tag/release (`ci_watch`, `ci_watch_secs`) —
//! le pendant « release » de `orch_ci.rs`.
//!
//! Problème couvert : une branche verte n'implique PAS une release
//! publiée — le pipeline `build` d'un tag `v*` peut mourir en
//! silence (incident 2026-12-29 : `client-macos` annulé à ~15 min
//! sans runner, capacité macOS arm64 — actions/runner#4833 — la
//! release rc.39 est restée inexistante ~20 h jusqu'à relance
//! manuelle ; même signature le 25 déc.). Deuxième trou : les blobs
//! de logs GitHub sont purgés vite (BlobNotFound constaté à J+1) —
//! les preuves doivent être capturées PENDANT que le run est frais.
//!
//! À chaque `ci_watch_secs`, pour chaque workspace routé github.com :
//! `gh run list` → runs `push`/`workflow_dispatch` sur refs `v*`, on
//! ne retient QUE le plus récent (un tag plus récent supplante le
//! précédent — même règle que `tools/tag_release_gap.py` : seul le
//! rc max du cycle compte). Sur ce run :
//!
//! - **auto-retry** : toutes les jobs cancelled/failure sans
//!   `runner_name` (signature « jamais pourvu de runner » — la même
//!   que `tools/tag_build_retry.sh`), `run_attempt == 1`, run de
//!   moins de 24 h, pas déjà retenté → `gh run rerun --failed` une
//!   fois. Un job failed/cancelled AVEC runner (échec réel,
//!   annulation manuelle) n'est JAMAIS rejoué automatiquement.
//! - **alarme** : backlog item prioritaire dédupliqué (`--repo`
//!   taggé, `--no-plan` sous plan_review) quand (a) récurrence —
//!   signature plateforme mais `run_attempt >= 2`, ou (b) rouge
//!   réel — un job failed/timed_out sur runner, ou (c) état
//!   terminal non rejouable depuis plus de `RELEASE_ALARM_GRACE_S`.
//!   À la création de l'item, les métadonnées de jobs et la queue
//!   des logs de chaque job en échec sont copiées dans
//!   `<state_dir>/release-logs/<repo>__run<id>/` — avant purge.
//!
//! GitHub.com uniquement (gh CLI, même sous-processus sanctionné
//! que `agentbacklog`) : GitLab/Gerrit/git n'ont pas d'Actions —
//! `remote_forge` non-github → skip. Meilleur effort : un `gh`
//! muet ou un `agentbacklog` en échec ne casse jamais le cycle.

use super::orch::*;
use super::*;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// Préfixe des titres d'items « release rouge » — la dédup scanne
/// les items non soldés dessus (stable : ne pas reformuler).
const RELEASE_ITEM_MARK: &str = "Release CI rouge sur";

/// Fenêtre de sondage : un run/tag plus vieux que ça n'est plus
/// « la release en vol » — les tags dépassés sont couverts par
/// `tag_release_gap.py` côté workflow (cycle courant seulement).
const RELEASE_LOOKBACK_S: f64 = 3.0 * 24.0 * 3600.0;
/// Âge max d'un run pour qu'un auto-retry parte : au-delà, relancer
/// des jobs vieux d'un jour publieraient un artefact que plus personne
/// n'attend — on alarme à la place.
const RELEASE_RETRY_MAX_AGE_S: f64 = 24.0 * 3600.0;
/// Grâce avant alarme pour les états terminaux non rejouables
/// (annulation « ambiguë » type cancel manuel, run trop vieux pour
/// retry) — laisse la place à une relance manuelle rapide.
const RELEASE_ALARM_GRACE_S: f64 = 6.0 * 3600.0;
/// Jobs dont on capture les logs par run alarmé.
const RELEASE_MAX_LOG_JOBS: usize = 8;
/// Taille max conservée par log (queue — la fin est le diagnostic).
const RELEASE_LOG_TAIL: usize = 512 * 1024;
/// Plafond des maps persistées (run_id → epoch) — élagage au-delà.
const RELEASE_STATE_MAX: usize = 500;

/// Job d'un run, projection minimale pour la décision.
#[derive(Debug, Clone)]
struct RunJob {
    id: u64,
    name: String,
    conclusion: String,
    /// `""` = jamais pourvu de runner (signature plateforme).
    runner_name: String,
}

/// Run `gh run list --json` → champs utiles.
#[derive(Debug, Clone)]
struct TagRun {
    id: u64,
    /// Ref du tag (`vX.Y.Z[-rc.N]`).
    tag: String,
    status: String,
    /// `run_attempt` — 1 = premier essai.
    attempt: u64,
    /// Conclusion du run — indicative seule : un run « failure »
    /// peut n'être qu'un job plateforme annulé (incident rc.37),
    /// d'où l'inspection des jobs.
    conclusion: String,
    created_at: f64,
    updated_at: f64,
    url: String,
}

/// Décision pure sur un run candidat — séparée des appels gh pour
/// être testable.
#[derive(Debug, PartialEq)]
enum RunAction {
    /// Rien à faire (succès, skipped, trop vieux, pas de job en échec).
    Ignore,
    /// `gh run rerun --failed` une fois.
    Retry,
    /// Item backlog d'alarme (+ capture de logs).
    Alarm,
}

/// Vrai si `conclusion` est un état terminal « mauvais » du point de
/// vue release (cancelled plateforme, failure, timed_out).
fn bad_conclusion(c: &str) -> bool {
    matches!(c, "cancelled" | "failure" | "timed_out")
}

/// Signature « annulation plateforme » : au moins un job en échec
/// sans runner ET aucun job en échec sur runner — identique à
/// `tools/tag_build_retry.sh` : un échec réel coexistant (compile
/// error, fail-fast matrix, cancel manuel en vol) bloque le retry.
fn platform_signature(jobs: &[RunJob]) -> bool {
    let bad: Vec<&RunJob> = jobs
        .iter()
        .filter(|j| bad_conclusion(&j.conclusion))
        .collect();
    !bad.is_empty() && bad.iter().all(|j| j.runner_name.is_empty())
}

/// Vrai si au moins un job a vraiment tourné sur un runner puis
/// échoué/timeout — rouge réel, jamais du flaky d'attente de runner.
fn real_failure(jobs: &[RunJob]) -> bool {
    jobs.iter().any(|j| {
        !j.runner_name.is_empty() && matches!(j.conclusion.as_str(), "failure" | "timed_out")
    })
}

/// Décision retry/alarme pour le run candidat — `retried` = l'or
/// watcher l'a déjà relancé une fois. Les jobs font foi : la
/// conclusion du run peut être « failure » pour un simple cancelled
/// plateforme (cas réel rc.37).
fn run_action(run: &TagRun, jobs: &[RunJob], retried: bool, now: f64) -> RunAction {
    if !jobs.iter().any(|j| bad_conclusion(&j.conclusion)) {
        return RunAction::Ignore;
    }
    let age = now - run.created_at;
    let bad_age = now - run.updated_at;
    if platform_signature(jobs) {
        // Une fois, et seulement sur un run frais : au-delà de
        // RETRY_MAX_AGE ou déjà retenté, on n'insiste pas — alarme.
        if run.attempt == 1 && !retried && age <= RELEASE_RETRY_MAX_AGE_S {
            return RunAction::Retry;
        }
        // Récidive plateforme (deuxième annulation) = pattern à
        // creuser → alarme immédiate, pas de grâce.
        if run.attempt >= 2 {
            return RunAction::Alarm;
        }
        return if bad_age > RELEASE_ALARM_GRACE_S {
            RunAction::Alarm
        } else {
            RunAction::Ignore
        };
    }
    if real_failure(jobs) || bad_age > RELEASE_ALARM_GRACE_S {
        RunAction::Alarm
    } else {
        RunAction::Ignore
    }
}

/// Parse une ligne `gh run list --json` → TagRun (horodatages RFC3339
/// → epoch). None si incomplet.
fn parse_tag_run(v: &Value) -> Option<TagRun> {
    let ts = |k: &str| {
        chrono::DateTime::parse_from_rfc3339(v[k].as_str()?)
            .ok()
            .map(|d| d.timestamp_millis() as f64 / 1000.0)
    };
    Some(TagRun {
        id: v["databaseId"].as_u64()?,
        tag: v["headBranch"].as_str()?.to_string(),
        status: v["status"].as_str()?.to_string(),
        attempt: v["attempt"].as_u64().unwrap_or(1),
        conclusion: v["conclusion"].as_str().unwrap_or("").to_string(),
        created_at: ts("createdAt")?,
        updated_at: ts("updatedAt").or_else(|| ts("createdAt")).unwrap_or(0.0),
        url: v["url"].as_str().unwrap_or("").to_string(),
    })
}

/// Jobs du run → Vec<RunJob> (TSV `id<TAB>name<TAB>conclusion<TAB>runner`).
fn parse_run_jobs(tsv: &str) -> Vec<RunJob> {
    tsv.lines()
        .filter_map(|l| {
            let mut it = l.split('\t');
            Some(RunJob {
                id: it.next()?.parse().ok()?,
                name: it.next()?.to_string(),
                conclusion: it.next()?.to_string(),
                runner_name: it.next().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// Élagage des maps `run → epoch` persistées : rétention 30 j,
/// plafond 500 entrées (les plus récentes).
fn prune_release_state(map: &mut HashMap<String, f64>, now: f64) {
    let cutoff = now - 30.0 * 24.0 * 3600.0;
    map.retain(|_, t| *t > cutoff);
    if map.len() > RELEASE_STATE_MAX {
        let mut v: Vec<(String, f64)> = map.drain().collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1));
        v.truncate(RELEASE_STATE_MAX);
        map.extend(v);
    }
}

impl Daemon {
    /// Une passe du watcher releases — appelée depuis `orch_cycle`
    /// juste après `orch_ci_watch`, même garde `ci_watch`/`watch_prs`,
    /// cadence `ci_watch_secs` propre (`release_watch_at`).
    pub(crate) async fn orch_release_watch(
        self: &Arc<Self>,
        bin: &str,
        cfg: &cfg::OrchCfg,
        ws: &Path,
        tasks: &[Task],
        st: &mut OrchPersist,
    ) {
        if !cfg.ci_watch || !cfg.watch_prs {
            return;
        }
        let now = now_secs();
        let period = cfg.ci_watch_secs.max(30) as f64;
        if now - st.release_watch_at < period {
            return;
        }
        // Horodaté AVANT les sondes (un cycle avorté ne relance pas
        // une rafale de `gh api`) — même patron que ci_watch.
        st.release_watch_at = now;
        // Cibles : mêmes workspaces que ci_watch (défaut + routés,
        // dédup sur le cwd).
        let mut targets: Vec<(String, PathBuf)> = vec![(String::new(), ws.to_path_buf())];
        for (label, cwd) in &cfg.repo_workspaces {
            let p = crate::server::expand_cwd(cwd)
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(cwd));
            if !targets.iter().any(|(_, w)| *w == p) {
                targets.push((label.clone(), p));
            }
        }
        // Résolution forge par workspace — github.com uniquement
        // (Actions) ; spawn_blocking : remote_forge lance git.
        let forges = Arc::clone(&self.forges);
        let resolved = tokio::task::spawn_blocking(move || {
            let f = forges.read().unwrap();
            targets
                .iter()
                .filter_map(|(label, path)| {
                    let (kind, host, repo) = crate::forges::remote_forge(&f.set, path)?;
                    (kind == "github" && host == "github.com")
                        .then(|| (label.clone(), repo, path.clone()))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();

        for (label, repo, path) in resolved {
            // Runs de la fenêtre de sondage — `--created` garantit que
            // le `--limit 60` couvre toute la lookback même sur un
            // repo à forte cadence de runs.
            // `--created` accepte la syntaxe search (`>=YYYY-MM-DD`) —
            // la borne fine reste le filtre client RELEASE_LOOKBACK_S.
            let since = chrono::DateTime::from_timestamp((now - RELEASE_LOOKBACK_S) as i64, 0)
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default();
            let Ok((rc, out, err)) = run_out(
                &[
                    "gh",
                    "run",
                    "list",
                    "--repo",
                    &repo,
                    "--limit",
                    "60",
                    "--created",
                    &format!(">={since}"),
                    "--json",
                    "databaseId,headBranch,event,status,conclusion,attempt,createdAt,updatedAt,url",
                ],
                &path,
            )
            .await
            else {
                continue;
            };
            if rc != 0 {
                warn!("orchestrator: release_watch `gh run list` {repo} rc={rc} err={err}");
                continue;
            }
            let Ok(list) = serde_json::from_str::<Value>(&out) else {
                continue;
            };
            // Run candidat = plus récent run de tag v* — un tag plus
            // récent supplante les précédents (release en vol unique).
            let candidate = list
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| {
                    matches!(
                        v["event"].as_str(),
                        Some("push") | Some("workflow_dispatch")
                    ) && v["headBranch"].as_str().is_some_and(|b| b.starts_with('v'))
                })
                .filter_map(parse_tag_run)
                .filter(|r| now - r.created_at <= RELEASE_LOOKBACK_S)
                .max_by(|a, b| a.created_at.total_cmp(&b.created_at));
            let Some(run) = candidate else { continue };
            if run.status != "completed" {
                continue;
            }
            if matches!(run.conclusion.as_str(), "success" | "skipped" | "neutral") {
                continue;
            }
            // Jobs du run — la conclusion du run peut être « failure »
            // pour un simple cancelled plateforme (cas réel rc.37) :
            // ce sont les jobs qui font foi.
            let Ok((rc, out, err)) = run_out(
                &[
                    "gh",
                    "api",
                    &format!("repos/{repo}/actions/runs/{}/jobs?per_page=100", run.id),
                    "--paginate",
                    "--jq",
                    ".jobs[] | [.id, .name, (.conclusion // \"\"), (.runner_name // \"\")] | @tsv",
                ],
                &path,
            )
            .await
            else {
                continue;
            };
            if rc != 0 {
                warn!(
                    "orchestrator: release_watch jobs {} rc={rc} err={err}",
                    run.id
                );
                continue;
            }
            let jobs = parse_run_jobs(&out);
            if !jobs.iter().any(|j| bad_conclusion(&j.conclusion)) {
                continue;
            }
            let key = format!("{repo}#{}", run.id);
            let retried = st.release_retried.contains_key(&key);
            match run_action(&run, &jobs, retried, now) {
                RunAction::Ignore => {}
                RunAction::Retry => {
                    let Ok((rc, _, err)) = run_out(
                        &[
                            "gh",
                            "run",
                            "rerun",
                            &run.id.to_string(),
                            "--repo",
                            &repo,
                            "--failed",
                        ],
                        &path,
                    )
                    .await
                    else {
                        continue;
                    };
                    if rc == 0 {
                        info!(
                            "orchestrator: release_watch — rerun --failed {} ({})",
                            run.id, run.tag
                        );
                        st.release_retried.insert(key, now);
                    } else {
                        warn!(
                            "orchestrator: release_watch rerun {} rc={rc} err={err}",
                            run.id
                        );
                    }
                }
                RunAction::Alarm => {
                    if st.release_alarms.contains_key(&key) {
                        continue;
                    }
                    // Dédup inter-états : un item non soldé couvrant ce
                    // run existe déjà (état persisté perdu).
                    let covered = tasks.iter().any(|t| {
                        task_status(t) != "done"
                            && t.get("title")
                                .and_then(Value::as_str)
                                .is_some_and(|ti| ti.contains(RELEASE_ITEM_MARK))
                            && t.get("description")
                                .and_then(Value::as_str)
                                .is_some_and(|d| d.contains(&format!("/runs/{}", run.id)))
                    });
                    if covered {
                        st.release_alarms.insert(key.clone(), now);
                        continue;
                    }
                    let sdir = cfg.state_dir();
                    let logdir = self
                        .capture_release_logs(&repo, &path, &run, &jobs, &sdir)
                        .await;
                    self.orch_release_add_item(bin, cfg, &label, &repo, &run, &jobs, &logdir)
                        .await;
                    st.release_alarms.insert(key, now);
                }
            }
        }
        prune_release_state(&mut st.release_retried, now);
        prune_release_state(&mut st.release_alarms, now);
    }

    /// Snapshot des preuves d'un run alarmé : `jobs.json` (métadonnées
    /// complètes — timing, runner, tentatives) + queue de log par job
    /// en échec — dans `<state_dir>/release-logs/<repo>__run<id>/`.
    /// Les blobs GitHub partent vite (BlobNotFound à J+1) : capturer
    /// pendant que le run est frais est tout l'intérêt du watcher.
    /// Best-effort : un log manquant n'empêche ni item ni retry.
    async fn capture_release_logs(
        &self,
        repo: &str,
        cwd: &Path,
        run: &TagRun,
        jobs: &[RunJob],
        state_dir: &Path,
    ) -> Option<PathBuf> {
        let dir = state_dir.join("release-logs").join(format!(
            "{}__run{}",
            repo.replace('/', "__"),
            run.id
        ));
        if std::fs::create_dir_all(&dir).is_err() {
            return None;
        }
        // Métadonnées du run — le diagnostic timing/runner passe par
        // là même quand les logs sont déjà purgés.
        if let Ok((rc, out, _)) = run_out(
            &[
                "gh",
                "api",
                &format!("repos/{repo}/actions/runs/{}/jobs?per_page=100", run.id),
                "--paginate",
            ],
            cwd,
        )
        .await
        {
            if rc == 0 {
                let _ = std::fs::write(dir.join("jobs.json"), out);
            }
        }
        let bad: Vec<&RunJob> = jobs
            .iter()
            .filter(|j| bad_conclusion(&j.conclusion))
            .take(RELEASE_MAX_LOG_JOBS)
            .collect();
        for j in bad {
            let Ok((rc, out, _)) = run_out(
                &[
                    "gh",
                    "run",
                    "view",
                    "--repo",
                    repo,
                    "--job",
                    &j.id.to_string(),
                    "--log",
                ],
                cwd,
            )
            .await
            else {
                continue;
            };
            if rc != 0 {
                continue;
            }
            // Queue du log : la fin porte le diagnostic.
            let tail = if out.len() > RELEASE_LOG_TAIL {
                let mut start = out.len() - RELEASE_LOG_TAIL;
                while !out.is_char_boundary(start) {
                    start += 1;
                }
                format!("[…tronqué — queue seule…]\n{}", &out[start..])
            } else {
                out
            };
            let safe = j
                .name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>();
            let _ = std::fs::write(dir.join(format!("job-{}-{}.log", j.id, safe)), tail);
        }
        Some(dir)
    }

    /// `agentbacklog --add` de l'item « release rouge » — même patron
    /// que `orch_ci_add_item` : `--repo <label>` pour un workspace
    /// routé, `--bump` en suivi, `--no-plan` sous plan_review.
    async fn orch_release_add_item(
        &self,
        bin: &str,
        cfg: &cfg::OrchCfg,
        label: &str,
        repo: &str,
        run: &TagRun,
        jobs: &[RunJob],
        logdir: &Option<PathBuf>,
    ) {
        let target_ws = if label.is_empty() {
            cfg.workspace.clone()
        } else {
            cfg.repo_workspaces
                .get(label)
                .map(|c| crate::server::expand_cwd(c).unwrap_or_else(|_| c.clone()))
                .unwrap_or_else(|| cfg.workspace.clone())
        };
        let short = repo.rsplit('/').next().unwrap_or(repo);
        let title = format!("{RELEASE_ITEM_MARK} `{}` — {short}", run.tag);
        let bad: Vec<String> = jobs
            .iter()
            .filter(|j| bad_conclusion(&j.conclusion))
            .map(|j| {
                format!(
                    "- `{}` {} (runner: {})",
                    j.name,
                    j.conclusion,
                    if j.runner_name.is_empty() {
                        "aucun"
                    } else {
                        &j.runner_name
                    }
                )
            })
            .collect();
        let logs = logdir
            .as_ref()
            .map(|d| format!("Logs capturés : `{}`.", d.display()))
            .unwrap_or_else(|| "Capture de logs impossible.".to_string());
        let concl = if run.conclusion.is_empty() {
            "?"
        } else {
            run.conclusion.as_str()
        };
        let ws_desc = if label.is_empty() {
            "workspace par défaut".to_string()
        } else {
            label.to_string()
        };
        let desc = format!(
            "[Item created automatically by backlog-orchestrator: release/tag build stuck or red.]\n\n\
             The orchestrator's release watch probed the LATEST `v*` tag run on `{repo}` \
             ({ws}) : run [{run_id}]({url}) on tag `{tag}` is `{concl}` (attempt {attempt}) \
             with failing jobs — the GitHub release is NOT published and nothing else will tell you.\n\n\
             Failing jobs:\n{bad}\n\n\
             {logs}\n\n\
             MISSION:\n\n\
             1. First check whether the release already exists or a newer run already fixed it \
             (`gh release view {tag} --repo {repo}`, `gh run list --repo {repo} --branch {tag}`) — \
             if the tag's release is published or superseded by a newer tag, release this item back.\n\
             2. If the tag still needs its build: `gh run rerun {run_id} --repo {repo} --failed` \
             once (runnerless cancellations are platform flake — macOS arm64 capacity, \
             actions/runner#4833). If it cancels AGAIN at ~15 min with no runner, do NOT keep \
             retrying: the job metadata is already snapshotted under the logs dir — release the \
             item with a note; this recurrence is the pattern the watcher exists to surface.\n\
             3. If the failure is real (compile error, test), fix forward per the repo's rules \
             (dedicated worktree, PR to the integration branch).\n\n\
             Done when the item's PR is merged or the release is confirmed published.",
            repo = repo,
            ws = ws_desc,
            run_id = run.id,
            url = run.url,
            tag = run.tag,
            concl = concl,
            attempt = run.attempt,
            bad = bad.join("\n"),
            logs = logs,
        );
        let mut argv: Vec<&str> = vec![bin, "--add", &title, "--desc", &desc];
        let repo_arg;
        if !label.is_empty() {
            repo_arg = label.to_string();
            argv.push("--repo");
            argv.push(&repo_arg);
        }
        if cfg.plan_review {
            argv.push("--no-plan");
        }
        argv.push("--json");
        let target = PathBuf::from(&target_ws);
        let Ok((rc, out, err)) = run_out(&argv, &target).await else {
            return;
        };
        if rc != 0 {
            warn!("orchestrator: release_watch item add rc={rc} err={err}");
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
        info!(
            "orchestrator: release_watch — `{}` on {repo} → backlog item {id:?}",
            run.tag
        );
        if let Some(id) = id {
            let _ = run_out(&[bin, "--bump", &id.to_string()], &target).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, concl: &str, runner: &str) -> RunJob {
        RunJob {
            id: 1,
            name: name.into(),
            conclusion: concl.into(),
            runner_name: runner.into(),
        }
    }

    /// Run créé il y a `age_h` h, dernier état il y a `bad_age_h` h.
    fn run(attempt: u64, concl: &str, age_h: f64, bad_age_h: f64) -> (TagRun, f64) {
        let now = 2_000_000.0;
        (
            TagRun {
                id: 42,
                tag: "v1.0.0-rc.1".into(),
                status: "completed".into(),
                attempt,
                conclusion: concl.into(),
                created_at: now - age_h * 3600.0,
                updated_at: now - bad_age_h * 3600.0,
                url: "u".into(),
            },
            now,
        )
    }

    #[test]
    fn platform_cancel_retry_once() {
        let (r, now) = run(1, "cancelled", 1.0, 0.1);
        let jobs = vec![
            job("client-macos", "cancelled", ""),
            job("release", "skipped", ""),
            job("daemon-linux", "success", "GitHub Actions 1"),
        ];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Retry);
        // Déjà retenté → plus de retry ; grâce non écoulée → ignore.
        assert_eq!(run_action(&r, &jobs, true, now), RunAction::Ignore);
    }

    #[test]
    fn platform_recurrence_alarms() {
        let (r, now) = run(2, "cancelled", 1.0, 0.1);
        let jobs = vec![job("client-macos", "cancelled", "")];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Alarm);
    }

    #[test]
    fn real_failure_never_retried() {
        // Un job failed AVEC runner → signature cassée → alarme, pas retry.
        let (r, now) = run(1, "failure", 1.0, 0.1);
        let jobs = vec![
            job("client-macos", "failure", "macos-15"),
            job("daemon-linux", "success", "ubuntu"),
        ];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Alarm);
    }

    #[test]
    fn runnerless_failure_is_platform() {
        // Run « failure » dont le seul job mauvais est cancelled sans
        // runner (cas réel rc.37) → retry.
        let (r, now) = run(1, "failure", 1.0, 0.1);
        let jobs = vec![
            job("client-macos", "cancelled", ""),
            job("release", "skipped", ""),
        ];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Retry);
    }

    #[test]
    fn stale_run_alarms_after_grace() {
        // Trop vieux pour retry (> 24 h) mais grâce 6 h écoulée → alarme.
        let (r, now) = run(1, "cancelled", 30.0, 7.0);
        let jobs = vec![job("client-macos", "cancelled", "")];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Alarm);
    }

    #[test]
    fn ambiguous_cancel_waits_grace() {
        // Cancel avec runner (manuel ou éviction) : ni retry ni alarme
        // tant que la grâce n'est pas passée.
        let (r, now) = run(1, "cancelled", 1.0, 1.0);
        let jobs = vec![job("client-macos", "cancelled", "macos-15-arm64")];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Ignore);
    }

    #[test]
    fn green_run_ignored() {
        let (r, now) = run(1, "success", 1.0, 0.1);
        let jobs = vec![job("client-macos", "success", "macos-15")];
        assert_eq!(run_action(&r, &jobs, false, now), RunAction::Ignore);
    }
}
