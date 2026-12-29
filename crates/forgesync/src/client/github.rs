//! Transports GitHub : `gh` CLI (défaut `auto` quand authentifié) et
//! REST v3 (`token_env`, repli `GH_TOKEN`/`GITHUB_TOKEN`, anonyme sinon).
//!
//! Le REST est volontairement dégradé : pas de `reviewDecision` ni de
//! rollup CI dans les listes (`caps.rollup = false` → le sync conserve
//! les badges stockés), `mark_ready` via GraphQL seulement quand un
//! token existe, post/commentaires d'écriture soumis à auth.

use super::{
    token_value, ChangeComment, ChangeInfo, ForgeCaps, ForgeClient, ForgeSpec, ForgeTarget,
    ListQuery,
};
use crate::{
    ci_state_branch, ci_state_from_vals, gh_api, gh_ci_state, gh_ok, gh_review_state, gh_run,
    gh_state, github_repo_ok, host_base, http_get, http_send, urlenc, GhCall, Http,
};
use serde_json::{json, Value};
use std::path::Path;

/// Champs demandés à `gh pr list|view` — tout `ChangeInfo` tient dedans.
/// `authorAssociation` n'est PAS un champ `gh --json` : l'association
/// est résolue à la demande via `GET /pulls/<n>` (voir
/// `change_author_assoc`).
const GH_FIELDS: &str = "number,title,body,state,isDraft,headRefName,headRefOid,\
     baseRefName,url,reviewRequests,reviewDecision,statusCheckRollup,\
     author,isCrossRepository";

/// `gh --repo` accepte `HOST/OWNER/REPO` (GHES compris) — forme unique.
fn repo_arg(host: &str, repo: &str) -> String {
    format!("{host}/{repo}")
}

/// État CI d'un check-run GitHub : `conclusion` si complété, sinon
/// `status` (IN_PROGRESS, QUEUED…) — même lecture que le rollup REST.
fn run_state(r: &Value) -> String {
    let c = r["conclusion"]
        .as_str()
        .or_else(|| r["status"].as_str())
        .unwrap_or("")
        .to_uppercase();
    if c == "COMPLETED" {
        r["conclusion"].as_str().unwrap_or("").to_uppercase()
    } else {
        c
    }
}

/// Payload `gh pr …` → ChangeInfo normalisé.
fn gh_change(v: &Value) -> ChangeInfo {
    let author = v["author"]["login"].as_str().unwrap_or("").to_string();
    ChangeInfo {
        number: v["number"].as_u64().unwrap_or(0),
        title: v["title"].as_str().unwrap_or("").into(),
        body: v["body"].as_str().unwrap_or("").into(),
        state: gh_state(v),
        branch: v["headRefName"].as_str().unwrap_or("").into(),
        base: v["baseRefName"].as_str().unwrap_or("").into(),
        head_sha: v["headRefOid"].as_str().unwrap_or("").into(),
        url: v["url"].as_str().unwrap_or("").into(),
        review: gh_review_state(v),
        ci: gh_ci_state(v),
        author_id: author.clone(),
        author,
        cross_repo: v["isCrossRepository"].as_bool(),
        ..Default::default()
    }
}

/// Payload REST `/pulls` → ChangeInfo — `merged_at` tranche merged vs
/// closed ; review/ci absents de ce endpoint → `""` (caps.rollup false).
fn rest_change(v: &Value) -> ChangeInfo {
    let state = if v["state"].as_str() == Some("open") {
        if v["draft"].as_bool().unwrap_or(false) {
            "draft"
        } else {
            "open"
        }
    } else if v["merged_at"].is_string() {
        "merged"
    } else {
        "closed"
    };
    // Fork = head.repo plein et différent de base.repo ; head.repo
    // null (fork supprimé) → inconnu, le gate retombe sur l'assoc.
    let cross_repo = match (
        v["head"]["repo"]["full_name"].as_str(),
        v["base"]["repo"]["full_name"].as_str(),
    ) {
        (Some(h), Some(b)) => Some(!h.eq_ignore_ascii_case(b)),
        _ => None,
    };
    let author = v["user"]["login"].as_str().unwrap_or("").to_string();
    ChangeInfo {
        number: v["number"].as_u64().unwrap_or(0),
        title: v["title"].as_str().unwrap_or("").into(),
        body: v["body"].as_str().unwrap_or("").into(),
        state: state.into(),
        branch: v["head"]["ref"].as_str().unwrap_or("").into(),
        base: v["base"]["ref"].as_str().unwrap_or("").into(),
        head_sha: v["head"]["sha"].as_str().unwrap_or("").into(),
        url: v["html_url"].as_str().unwrap_or("").into(),
        author_id: author.clone(),
        author,
        author_assoc: v["author_association"]
            .as_str()
            .unwrap_or("")
            .to_uppercase(),
        cross_repo,
        ..Default::default()
    }
}

/// Commentaire `issues/comments` (REST) → forme normalisée — `gh api`
/// rend le même JSON que le client REST, mapping partagé.
fn issue_comment(v: &Value) -> ChangeComment {
    ChangeComment {
        id: v["id"].as_u64().unwrap_or(0),
        author: v["user"]["login"].as_str().unwrap_or("").into(),
        author_id: v["user"]["login"].as_str().unwrap_or("").into(),
        assoc: v["author_association"]
            .as_str()
            .unwrap_or("")
            .to_uppercase(),
        body: v["body"].as_str().unwrap_or("").into(),
        created_at: super::norm_ts(v["created_at"].as_str().unwrap_or("")),
        system: false,
    }
}

/// `gh` CLI — transport historique, complet (rollup GraphQL de `gh pr`
/// inclus review+CI en un appel).
pub struct GhCliClient {
    host: String,
    target: ForgeTarget,
}

impl GhCliClient {
    pub fn new(spec: ForgeSpec, target: ForgeTarget) -> Self {
        Self {
            host: spec.host,
            target,
        }
    }

    fn repo(&self) -> String {
        repo_arg(&self.host, &self.target.repo)
    }
}

impl ForgeClient for GhCliClient {
    fn caps(&self) -> ForgeCaps {
        ForgeCaps {
            list: true,
            comments: true,
            post: true,
            mark_ready: true,
            checks: true,
            rollup: true,
        }
    }

    fn available(&self) -> bool {
        gh_ok(
            &["auth", "status", "--hostname", &self.host],
            &self.target.cwd,
        )
    }

    fn list_changes(&self, q: &ListQuery) -> Option<Vec<ChangeInfo>> {
        let state = if q.state.as_deref() == Some("open") {
            "open"
        } else {
            "all"
        };
        gh_out_args(
            &[
                "pr",
                "list",
                "--repo",
                &self.repo(),
                "--state",
                state,
                "--limit",
                &q.limit.to_string(),
                "--json",
                GH_FIELDS,
            ],
            &self.target.cwd,
        )
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .map(|v| v.iter().map(gh_change).collect())
    }

    fn get_change(&self, id: &str) -> Option<ChangeInfo> {
        gh_out_args(
            &[
                "pr",
                "view",
                id,
                "--repo",
                &self.repo(),
                "--json",
                GH_FIELDS,
            ],
            &self.target.cwd,
        )
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| gh_change(&v))
    }

    fn list_comments(&self, id: &str, since: Option<&str>) -> Option<Vec<ChangeComment>> {
        // `?since=` filtre côté serveur ; toutes les pages lues (le
        // trigger `/mr review` peut vivre au-delà de la 100e entrée —
        // régression vs l'ancien `--paginate` sinon), borné à 10 pages.
        let pages = super::paged(10, |p| {
            let mut ep = format!(
                "repos/{}/issues/{id}/comments?per_page=100&page={p}",
                self.target.repo
            );
            if let Some(s) = since {
                ep.push_str(&format!("&since={s}"));
            }
            match gh_api(&self.host, &ep, &[]) {
                GhCall::Ok(body) => serde_json::from_str::<Vec<Value>>(&body).ok(),
                _ => None,
            }
        })?;
        Some(pages.iter().map(issue_comment).collect())
    }

    fn post_comment(&self, id: &str, body: &str) -> bool {
        gh_run(
            &["pr", "comment", id, "--repo", &self.repo(), "--body", body],
            &self.target.cwd,
        )
        .is_some()
    }

    fn mark_ready(&self, id: &str) -> bool {
        gh_run(
            &["pr", "ready", id, "--repo", &self.repo()],
            &self.target.cwd,
        )
        .is_some()
    }

    fn mark_draft(&self, id: &str) -> bool {
        gh_run(
            &["pr", "ready", id, "--repo", &self.repo(), "--undo"],
            &self.target.cwd,
        )
        .is_some()
    }

    fn head_ref(&self, id: &str) -> Option<String> {
        Some(format!("pull/{id}/head"))
    }

    /// `author_association` n'est pas dans `gh pr list --json` —
    /// `GET pulls/<n>` à la demande (gate de confiance des modes
    /// auto, jamais invoqué pour un same-repo).
    fn change_author_assoc(&self, change: &ChangeInfo) -> String {
        if !change.author_assoc.is_empty() {
            return change.author_assoc.clone();
        }
        match gh_api(
            &self.host,
            &format!("repos/{}/pulls/{}", self.target.repo, change.number),
            &[],
        ) {
            GhCall::Ok(body) => serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["author_association"].as_str().map(str::to_uppercase))
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn verify(&self, id: &str) -> Option<bool> {
        if self.host != "github.com" && !self.host.contains('.') && !self.host.contains(':') {
            // Hôte malformé → jamais résolvable.
            return Some(false);
        }
        if !github_repo_ok(&self.target.repo) {
            return Some(false);
        }
        if !self.available() {
            return None;
        }
        match gh_api(
            &self.host,
            &format!("repos/{}/pulls/{id}", self.target.repo),
            &[],
        ) {
            GhCall::Ok(_) => Some(true),
            GhCall::Http(404) | GhCall::Http(410) => Some(false),
            // 403 (rate-limit, SSO non granté), 5xx, échec sans statut →
            // indécidable : à retenter, pas un refus définitif.
            _ => None,
        }
    }

    /// CI de la tête de branche : check-runs + contextes de statut
    /// du commit (le `ref` de l'endpoint accepte le nom de branche,
    /// urlencodé pour les `/` internes). None si les deux lectures
    /// échouent ou si aucune check n'est rattachée.
    fn branch_ci(&self, branch: &str) -> Option<String> {
        let b = urlenc(branch);
        let mut vals: Vec<String> = Vec::new();
        let mut answered = false;
        if let GhCall::Ok(body) = gh_api(
            &self.host,
            &format!(
                "repos/{}/commits/{b}/check-runs?per_page=100",
                self.target.repo
            ),
            &[],
        ) {
            answered = true;
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                for r in v["check_runs"].as_array().cloned().unwrap_or_default() {
                    vals.push(run_state(&r));
                }
            }
        }
        if let GhCall::Ok(body) = gh_api(
            &self.host,
            &format!("repos/{}/commits/{b}/status", self.target.repo),
            &[],
        ) {
            answered = true;
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                for s in v["statuses"].as_array().cloned().unwrap_or_default() {
                    vals.push(s["state"].as_str().unwrap_or("").to_uppercase());
                }
            }
        }
        if !answered {
            return None;
        }
        // Fail-first : échec explicite > pending (cf. ci_state_branch).
        Some(ci_state_branch(&vals)).filter(|s| !s.is_empty())
    }
}

/// `gh_out` version client — stdout vide accepté.
fn gh_out_args(args: &[&str], cwd: &Path) -> Option<String> {
    gh_run(args, cwd)
}

/// REST v3 — `api.github.com` ou `<host>/api/v3` (GHES). Lecture
/// anonyme possible sur repo public ; écriture/undraft = token requis.
pub struct GhRestClient {
    target: ForgeTarget,
    /// Base API (`https://api.github.com` ou `https://h/api/v3`).
    api: String,
    /// Endpoint GraphQL (`…/graphql` — pas `…/api/v3/graphql` sur
    /// GHES : le préfixe `v3` est propre au REST).
    gql: String,
    /// Token résolu (token_env, puis GH_TOKEN/GITHUB_TOKEN).
    token: Option<String>,
}

impl GhRestClient {
    pub fn new(spec: ForgeSpec, target: ForgeTarget) -> Self {
        let (api, gql) = if spec.host == "github.com" {
            (
                "https://api.github.com".into(),
                "https://api.github.com/graphql".into(),
            )
        } else {
            (
                format!("{}/api/v3", host_base(&spec.host)),
                format!("{}/api/graphql", host_base(&spec.host)),
            )
        };
        // Repli implicite : les variables standard de `gh` servent de
        // token quand `token_env` n'est pas configuré.
        let token = token_value(spec.token_env.as_deref())
            .or_else(|| token_value(Some("GH_TOKEN")))
            .or_else(|| token_value(Some("GITHUB_TOKEN")));
        Self {
            target,
            api,
            gql,
            token,
        }
    }

    fn headers(&self) -> Vec<(&'static str, String)> {
        let mut h = vec![
            ("Accept", "application/vnd.github+json".to_string()),
            ("User-Agent", "agentcontrol-forgesync".to_string()),
        ];
        if let Some(t) = &self.token {
            h.push(("Authorization", format!("Bearer {t}")));
        }
        h
    }

    fn get(&self, path: &str) -> Http {
        http_get(&format!("{}{path}", self.api), &self.headers())
    }

    /// Check runs + status contexts du head → pending|success|failure.
    fn rollup(&self, sha: &str) -> String {
        ci_state_from_vals(&self.rollup_vals(sha))
    }

    /// Valeurs brutes des checks du commit (conclusion/state) —
    /// `rollup` les classe pending-first (sémantique change/PR) ;
    /// `branch_ci` les re-classe fail-first (tête de branche).
    fn rollup_vals(&self, sha: &str) -> Vec<String> {
        let mut vals: Vec<String> = Vec::new();
        if let Http::Ok(v) = self.get(&format!(
            "/repos/{}/commits/{sha}/check-runs?per_page=100",
            self.target.repo
        )) {
            for r in v["check_runs"].as_array().cloned().unwrap_or_default() {
                vals.push(run_state(&r));
            }
        }
        if let Http::Ok(v) = self.get(&format!("/repos/{}/commits/{sha}/status", self.target.repo))
        {
            for s in v["statuses"].as_array().cloned().unwrap_or_default() {
                vals.push(s["state"].as_str().unwrap_or("").to_uppercase());
            }
        }
        vals
    }

    /// Mutation draft/undraft GraphQL — `mutation` =
    /// `markPullRequestReadyForReview` ou `convertPullRequestToDraft`
    /// (aucun équivalent REST v3 ; token requis).
    fn graphql_draft(&self, id: &str, mutation: &str) -> bool {
        if self.token.is_none() {
            return false;
        }
        let node = match self.get(&format!("/repos/{}/pulls/{id}", self.target.repo)) {
            Http::Ok(v) => v["node_id"].as_str().unwrap_or("").to_string(),
            _ => return false,
        };
        if node.is_empty() {
            return false;
        }
        matches!(
            http_send(
                "POST",
                &self.gql,
                &self.headers(),
                &json!({"query": format!(
                    "mutation {{ {mutation}(input: {{pullRequestId: \"{node}\"}}) {{ pullRequest {{ isDraft }} }} }}"
                )}),
            ),
            Http::Ok(_)
        )
    }
}

impl ForgeClient for GhRestClient {
    fn caps(&self) -> ForgeCaps {
        let authed = self.token.is_some();
        ForgeCaps {
            list: true,
            comments: true,
            post: authed,
            mark_ready: authed,
            checks: true,
            rollup: false,
        }
    }

    fn list_changes(&self, q: &ListQuery) -> Option<Vec<ChangeInfo>> {
        let state = if q.state.as_deref() == Some("open") {
            "open"
        } else {
            "all"
        };
        match self.get(&format!(
            "/repos/{}/pulls?state={state}&per_page={}",
            self.target.repo,
            q.limit.min(100)
        )) {
            Http::Ok(v) => v.as_array().map(|a| a.iter().map(rest_change).collect()),
            _ => None,
        }
    }

    fn get_change(&self, id: &str) -> Option<ChangeInfo> {
        match self.get(&format!("/repos/{}/pulls/{id}", self.target.repo)) {
            Http::Ok(v) => {
                let mut c = rest_change(&v);
                if !c.head_sha.is_empty() {
                    c.ci = self.rollup(&c.head_sha);
                }
                Some(c)
            }
            _ => None,
        }
    }

    fn list_comments(&self, id: &str, since: Option<&str>) -> Option<Vec<ChangeComment>> {
        let pages = super::paged(10, |p| {
            let mut ep = format!(
                "/repos/{}/issues/{id}/comments?per_page=100&page={p}",
                self.target.repo
            );
            if let Some(s) = since {
                ep.push_str(&format!("&since={s}"));
            }
            match self.get(&ep) {
                Http::Ok(v) => v.as_array().cloned(),
                _ => None,
            }
        })?;
        Some(pages.iter().map(issue_comment).collect())
    }

    fn post_comment(&self, id: &str, body: &str) -> bool {
        if self.token.is_none() {
            return false;
        }
        matches!(
            http_send(
                "POST",
                &format!(
                    "{}/repos/{}/issues/{id}/comments",
                    self.api, self.target.repo
                ),
                &self.headers(),
                &json!({"body": body}),
            ),
            Http::Ok(_)
        )
    }

    /// Undraft = mutation GraphQL `markPullRequestReadyForReview` — pas
    /// d'équivalent REST v3 ; token requis (sinon caps.post l'exclut).
    fn mark_ready(&self, id: &str) -> bool {
        self.graphql_draft(id, "markPullRequestReadyForReview")
    }

    /// Re-draft = mutation `convertPullRequestToDraft` — mêmes gardes.
    fn mark_draft(&self, id: &str) -> bool {
        self.graphql_draft(id, "convertPullRequestToDraft")
    }

    fn head_ref(&self, id: &str) -> Option<String> {
        Some(format!("pull/{id}/head"))
    }

    fn checks_status(&self, id: &str) -> Option<String> {
        let sha = self.get_change(id)?.head_sha;
        if sha.is_empty() {
            return None;
        }
        Some(self.rollup(&sha)).filter(|s| !s.is_empty())
    }

    /// CI de la tête de branche : sha via `commits/{ref}` puis le même
    /// rollup check-runs + statuts que les PR.
    fn branch_ci(&self, branch: &str) -> Option<String> {
        let b = urlenc(branch);
        let sha = match self.get(&format!("/repos/{}/commits/{b}", self.target.repo)) {
            Http::Ok(v) => v["sha"].as_str().unwrap_or("").to_string(),
            _ => return None,
        };
        if sha.is_empty() {
            return None;
        }
        // Fail-first : un check rouge explicite sur la tête prime sur
        // pending — le watcher doit voir le rouge dès qu'il existe.
        Some(ci_state_branch(&self.rollup_vals(&sha))).filter(|s| !s.is_empty())
    }

    /// Le listing `?state=` porte déjà `author_association` (mappé
    /// par `rest_change`) → early-return ; ce `GET /pulls/<n>` n'est
    /// que le filet quand le payload ne l'a pas.
    fn change_author_assoc(&self, change: &ChangeInfo) -> String {
        if !change.author_assoc.is_empty() {
            return change.author_assoc.clone();
        }
        match self.get(&format!(
            "/repos/{}/pulls/{}",
            self.target.repo, change.number
        )) {
            Http::Ok(v) => v["author_association"]
                .as_str()
                .unwrap_or("")
                .to_uppercase(),
            _ => String::new(),
        }
    }

    fn verify(&self, id: &str) -> Option<bool> {
        if !github_repo_ok(&self.target.repo) {
            return Some(false);
        }
        match self.get(&format!("/repos/{}/pulls/{id}", self.target.repo)) {
            Http::Ok(_) => Some(true),
            Http::Code(404) | Http::Code(410) => Some(false),
            // 401 : repo privé sans token → jamais lisible ; 403 :
            // rate-limit/SSO → indécidable, à retenter.
            Http::Code(401) => Some(false),
            _ => None,
        }
    }
}
