#!/usr/bin/env python3
"""PreToolUse hook: block merge commands — merges are the user's prerogative.

Exception: `gh pr merge <N>` is allowed when the PR targets the repo's
integration branch AND the latest review-shaped comment (marker
`^[*#]+ ?(Review|Verdict)`, from the review bot or an owner/member/
collaborator) carries an approving verdict **in title position**
(`Verdict: APPROVED` / `Verdict: mergeable`) posted after the
server-side push of the current head sha (repo PushEvents).

Everything else stays blocked: git merge, pulls/<n>/merge,
repos/<r>/merges, mergePullRequest, enablePullRequestAutoMerge,
gh pr merge --admin / to main / without approval / with a divergent
-R or pull URL. Read-only plumbing (merge-base, merge-file,
--merges) and git pull are unaffected.

CI GATE — once the verdict+freshness approval passes, the merge is
still refused while checks are not clean: any failing check on the PR
head, any check still pending, or a failing check on the TIP of the
integration branch itself (a red base means the merge lands on a
broken pipeline — advisory jobs like audit/js count even though they
are not required-status-checks). A PR labelled `ci-override`
(CI_OVERRIDE_LABEL, case-insensitive) bypasses the whole CI gate —
documented break-glass for fix-forward merges and unfixable exogenous
red; it does NOT bypass the approval requirement. Unreadable CI data
fails open (a `gh` outage must not deadlock merges); pending checks
on the BASE branch alone do not block (only explicit failures do).

Tripwire, not a security boundary: lexical tricks (`gh 'pr' 'merge'`)
are not matched, and a review-shaped comment self-posted under the
local gh account is indistinguishable from a real review — the hook
prevents policy-drift merges, not a determined bypass.

CONFIGURATION — this hook is an EXAMPLE of repo-local policy; adapt or
drop it per repo. Resolution (first non-empty wins):

1. env `AGENTCONTROL_INTEGRATION_BRANCH` — the allowed PR base;
   `none`/`off`/`disabled`/`false`/`0` disables the hook entirely.
2. `git config agentcontrol.integration-branch` in the repo where the
   command runs — the repo-local pin, recommended when copying this
   file elsewhere.
3. `[backlog_orchestrator] integration_branch` from the AgentControl
   daemon's config.toml (#316) — found next to `$AGENTCONTROL_SOCK`
   (injected into daemon-spawned sessions) or the default
   `~/.agentcontrol/config.toml`.
4. `DEFAULT_BASE` below ("next_release").

A resolved base that doesn't exist in the repo leaves the hook inert
(fail-open) — a blind copy into a repo without this merge policy does
nothing instead of blocking every merge. Approving verdict labels come
from `AGENTCONTROL_MERGE_VERDICTS` (CSV, default
`approved,mergeable`); the review-comment marker is REVIEW_MARKER,
the trusted bot logins REVIEW_BOTS — edit them to taste.
"""
import json
import os
import re
import shlex
import subprocess
import sys
from datetime import datetime, timedelta, timezone

HARD_BLOCK = [
    r"\bpulls/\d+/merge\b",                            # REST merge endpoint
    r"\brepos/\S+/merges\b",                           # REST "merge a branch" endpoint
    r"\b(?:mergePullRequest|enablePullRequestAutoMerge|autoMergePullRequest)\b",
    r"\bgit\s+(?:-\S+\s+\S+\s+|-\S+\s+)*merge\b(?!-)", # git [-C d] merge (not merge-base/-file)
]
GH_PR_MERGE = re.compile(r"\bgh\b[^;|&]*\bpr\s+merge\b")
REVIEW_MARKER = r"^[*#]+ ?(Review|Verdict)"
VERDICT_TITLE = re.compile(r"(?im)^\s*[*# ]*verdict\s*:\s*([a-z]+)\b")
REVIEW_BOTS = ("devin-ai-integration[bot]", "github-actions[bot]")
SKEW = timedelta(minutes=2)

# `gh pr merge` flags: booleans skipped, value-flags skip their value.
BOOL_FLAGS = {"--auto", "--disable-auto", "-d", "--delete-branch",
              "-m", "--merge", "-r", "--rebase", "-s", "--squash"}
VAL_FLAGS = {"-b", "--body", "--body-file", "--match-head-commit",
             "-t", "--subject", "-R", "--repo"}

DEFAULT_BASE = "next_release"

REASON_T = (
    "Merge bloqué : réservé à l'utilisateur, sauf `gh pr merge <N>` vers "
    "`{b}` quand la dernière review auto est `Verdict: APPROVED` "
    "postérieure au push du head courant."
)
REASON_CI = (
    "Merge bloqué : checks CI pas verts — aucune check en échec ni en "
    "cours sur le head de la PR, et la branche `{b}` ne doit pas être "
    "rouge (sauf PR labellisée `ci-override`)."
)

# Check-run/status conclusions that mean "red" — same set as
# forgesync's gh_ci_state (FAILURE family); NEUTRAL/SKIPPED are
# neither success nor failure.
CI_FAIL = {"FAILURE", "CANCELLED", "TIMED_OUT", "ACTION_REQUIRED",
           "STARTUP_FAILURE", "STALE", "ERROR"}
CI_OVERRIDE_LABEL = "ci-override"


def run(cmd, timeout=4):
    try:
        return subprocess.run(cmd, capture_output=True, text=True,
                              timeout=timeout).stdout.strip()
    except Exception:
        return ""


def _toml_integration_branch(path):
    """`integration_branch` from `[backlog_orchestrator]` in a
    config.toml — tiny section scan (tomllib is 3.11+ only, this hook
    stays dependency-free)."""
    try:
        with open(path, encoding="utf-8") as f:
            lines = f.read().splitlines()
    except OSError:
        return ""
    in_sec = False
    for l in lines:
        s = l.strip()
        if s.startswith("["):
            in_sec = s == "[backlog_orchestrator]"
            continue
        if in_sec:
            m = re.match(
                r"integration_branch\s*=\s*[\"']([^\"']*)[\"']", s)
            if m:
                return m.group(1).strip()
    return ""


def _daemon_integration_branch():
    """integration_branch exposed by the AgentControl daemon (#316):
    config.toml next to `$AGENTCONTROL_SOCK` (env injected into
    daemon-spawned sessions), else `~/.agentcontrol/config.toml`."""
    cands = []
    sock = os.environ.get("AGENTCONTROL_SOCK") or ""
    if sock:
        cands.append(os.path.join(os.path.dirname(sock), "config.toml"))
    cands.append(os.path.expanduser("~/.agentcontrol/config.toml"))
    for p in cands:
        v = _toml_integration_branch(p)
        if v:
            return v
    return ""


def _disabled(v):
    return v.strip().lower() in (
        "none", "off", "disabled", "false", "0")


def resolve_base(cwd):
    """Allowed PR base for the repo at `cwd` — "" disables the hook.
    Order: env → repo git config → daemon config.toml → DEFAULT_BASE."""
    v = os.environ.get("AGENTCONTROL_INTEGRATION_BRANCH") or ""
    if v.strip():
        return "" if _disabled(v) else v.strip()
    v = run(["git", "-C", cwd, "config", "--get",
             "agentcontrol.integration-branch"])
    if v.strip():
        return "" if _disabled(v) else v.strip()
    name = _daemon_integration_branch() or DEFAULT_BASE
    return "" if _disabled(name) else name


def merge_verdicts():
    """Approving `Verdict:` tokens — env CSV, default kept."""
    v = os.environ.get("AGENTCONTROL_MERGE_VERDICTS") or ""
    toks = [t.strip().lower() for t in v.split(",") if t.strip()]
    return toks or ["approved", "mergeable"]


def local_ref_exists(cwd, name):
    """`name` resolves to a local head or remote-tracking ref in the
    repo at `cwd`."""
    if run(["git", "-C", cwd, "rev-parse", "--verify", "--quiet",
            "refs/heads/" + name]):
        return True
    out = run(["git", "-C", cwd, "for-each-ref",
               "--format=%(refname)", "refs/remotes/"])
    return any(l.rsplit("/", 1)[-1] == name for l in out.splitlines())


def remote_ref_exists(cwd, name, has_remote):
    """Like local_ref_exists, plus `git ls-remote --heads origin` when
    nothing matches locally — the base may exist only server-side.
    No `origin` remote at all → definitely absent; a reachable remote
    answering "no match" → absent; an unreachable one → assume the base
    exists (stay enforcing)."""
    if local_ref_exists(cwd, name):
        return True
    if not has_remote:
        return False
    try:
        p = subprocess.run(
            ["git", "-C", cwd, "ls-remote", "--exit-code", "--heads",
             "origin", name], capture_output=True, timeout=8)
    except Exception:
        return True  # can't decide → stay enforcing
    return p.returncode != 2  # 2 = def. absent; other rc → assume exists


def repo_nwo(cwd):
    url = run(["git", "-C", cwd, "remote", "get-url", "origin"])
    m = re.search(r"[:/]([^/:]+/[^/]+?)(?:\.git)?$", url)
    return m.group(1) if m else ""


def pr_target(seg, nwo):
    """Parse `gh pr merge` args → (pr_number, ok). Fail closed on
    --admin, unknown flags, a divergent -R/--repo or pull URL, and on
    non-verifiable targets (branch names)."""
    try:
        toks = shlex.split(seg)
    except ValueError:
        return "", False
    try:
        i = toks.index("merge")
    except ValueError:
        return "", False
    pos = None
    j = i + 1
    while j < len(toks):
        t = toks[j]
        if t == "--admin":
            return "", False
        # redirections shell : ">f"/"2>&1" en un token, "> f" en deux
        # — sans ça la cible de redirect passerait pour un positionnel.
        if re.fullmatch(r"\d*(>>?|<)", t):
            j += 2
            continue
        if re.match(r"\d*(>>?|<|>&|<&)", t) or t == "&":
            j += 1
            continue
        if t in BOOL_FLAGS:
            j += 1
            continue
        if t in VAL_FLAGS:
            if t in ("-R", "--repo") and j + 1 < len(toks) \
                    and toks[j + 1].lower() != nwo.lower():
                return "", False
            j += 2
            continue
        if t.startswith("--repo="):
            if t.split("=", 1)[1].lower() != nwo.lower():
                return "", False
            j += 1
            continue
        if t.startswith("-"):
            return "", False
        if pos is None:
            pos = t
        else:
            return "", False
        j += 1
    if not pos:
        return "", False
    m = re.search(r"github\.com/([^/]+/[^/]+)/pull/(\d+)", pos)
    if m:
        return (m.group(2), m.group(1).lower() == nwo.lower())
    if re.fullmatch(r"\d+", pos):
        return pos, True
    return "", False


def latest_verdict(n, nwo):
    """(created_at, verdict-token) of the newest review-shaped comment
    from a plausible reviewer; ('', '') if none/unverifiable."""
    bot_sel = " or ".join(f'.user.login == "{b}"' for b in REVIEW_BOTS)
    out = run(["gh", "api", "--paginate",
               f"repos/{nwo}/issues/{n}/comments?per_page=100",
               "--jq",
               rf'.[] | select(.body | test("{REVIEW_MARKER}"))'
               rf' | select({bot_sel} or .author_association == "OWNER"'
               ' or .author_association == "MEMBER"'
               ' or .author_association == "COLLABORATOR")'
               ' | .created_at + "\\u0001" + .body'], timeout=8)
    # rows are `created_at + \u0001 + body`; bodies keep their newlines,
    # so the last row starts at the last \u0001 (bodies can't contain it).
    idx = out.rfind("\u0001")
    if idx == -1:
        return "", ""
    start = out.rfind("\n", 0, idx)
    created_s = out[start + 1:idx]
    body = out[idx + 1:]
    m = VERDICT_TITLE.search(body)
    return created_s, (m.group(1).lower() if m else "")


def pushed_at(nwo, head, ref):
    """Server-side timestamp of the push that set `head` as a branch
    tip (repo PushEvents) — committer.date is author-controlled.
    The events feed can lag hours → fall back to the per-ref
    activity feed, which reports pushes near-instantly."""
    ts = run(["gh", "api", "--paginate",
              f"repos/{nwo}/events?per_page=100",
              "--jq",
              rf'[.[] | select(.type == "PushEvent"'
              rf' and .payload.head == "{head}")]'
              ' | .[0].created_at // ""'], timeout=8)
    if ts or not ref:
        return ts
    return run(["gh", "api", "--method", "GET", f"repos/{nwo}/activity",
                "-f", f"ref={ref}", "-f", "per_page=100",
                "--jq",
                rf'[.[] | select(.after == "{head}")]'
                ' | .[0].timestamp // ""'], timeout=8)


def pr_view(n, nwo):
    """PR fields needed by the gates — None if unreadable."""
    out = run(["gh", "pr", "view", n, "-R", nwo,
               "--json", "baseRefName,headRefOid,headRefName,"
               "statusCheckRollup,labels"], timeout=8)
    try:
        return json.loads(out)
    except Exception:
        return None


def approved_base_merge(n, nwo, base):
    """The PR dict when base+head+fresh-APPROVED all hold, else None."""
    pr = pr_view(n, nwo)
    if not pr:
        return None
    if pr.get("baseRefName") != base:
        return None
    head = pr.get("headRefOid") or ""
    created_s, verdict = latest_verdict(n, nwo)
    if not created_s or verdict not in merge_verdicts():
        return None
    name = pr.get("headRefName") or ""
    pushed = pushed_at(nwo, head, f"refs/heads/{name}" if name else "")
    if not pushed:
        return None
    try:
        ok = datetime.fromisoformat(created_s.replace("Z", "+00:00")) \
            >= datetime.fromisoformat(pushed.replace("Z", "+00:00")) - SKEW
    except ValueError:
        return None
    return pr if ok else None


def ci_state(items, fail_first=False):
    """pending|success|failure|'' over statusCheckRollup-style items
    ({conclusion} or {state}) — mirrors forgesync gh_ci_state.
    fail_first=True (sonde de base) : un échec explicite prime sur
    pending — « failure + pending » reste rouge ; pending SEUL ne
    bloque toujours pas."""
    pending = failed = ok = False
    for it in items or []:
        val = (it.get("conclusion") or it.get("state") or "").upper()
        if val == "SUCCESS":
            ok = True
        elif val in ("NEUTRAL", "SKIPPED"):
            pass
        elif val in CI_FAIL:
            failed = True
        else:
            pending = True
    if failed and fail_first:
        return "failure"
    if pending:
        return "pending"
    if failed:
        return "failure"
    return "success" if ok else ""


def _gh_json(args, timeout=8):
    out = run(["gh", "api"] + args, timeout=timeout)
    try:
        return json.loads(out)
    except Exception:
        return None


def base_ci_state(nwo, base):
    """CI state of the integration branch TIP — '' when unreadable
    (fail-open: a gh outage must not deadlock merges)."""
    ref = _gh_json([f"repos/{nwo}/git/ref/heads/{base}"])
    sha = ((ref or {}).get("object") or {}).get("sha") or ""
    if not sha:
        return ""
    vals = []
    runs = _gh_json([f"repos/{nwo}/commits/{sha}/check-runs"
                     "?per_page=100"])
    for r in (runs or {}).get("check_runs") or []:
        vals.append({"conclusion": r.get("conclusion")
                     or r.get("status") or ""})
    st = _gh_json([f"repos/{nwo}/commits/{sha}/status"])
    for s in (st or {}).get("statuses") or []:
        vals.append({"state": s.get("state") or ""})
    # fail_first : un check rouge explicite (ex. audit tombé pendant
    # que les builds tournent) doit déjà compter — pending seul ne
    # bloque pas, mais failure + pending = rouge.
    return ci_state(vals, fail_first=True)


def ci_gate_ok(pr, nwo, base):
    """True when the merge may proceed on CI grounds: `ci-override`
    label bypasses everything; otherwise the PR head must have no
    failing/pending check AND the base tip must not be red."""
    labels = {str(l.get("name", "")).lower()
              for l in pr.get("labels") or []}
    if CI_OVERRIDE_LABEL in labels:
        return True
    head = ci_state(pr.get("statusCheckRollup"))
    if head in ("failure", "pending"):
        return False
    # Base : seuls les échecs explicites bloquent — un run encore en
    # cours sur next_release ne doit pas geler les merges (la PR
    # porte ses propres checks).
    return base_ci_state(nwo, base) != "failure"


def main():
    try:
        data = json.load(sys.stdin)
    except Exception:
        return 0
    ti = data.get("tool_input") or {}
    cmd = " ".join(str(ti.get(k) or "")
                   for k in ("command", "text_input", "bytes_input"))
    cwd = ti.get("workdir") or os.environ.get("DEVIN_PROJECT_DIR") \
        or os.getcwd()
    base, nwo = None, None
    for seg in re.split(r"&&|\|\||[;|]", cmd):
        hit_hard = any(re.search(p, seg) for p in HARD_BLOCK)
        hit_gh = bool(GH_PR_MERGE.search(seg))
        if not (hit_hard or hit_gh):
            continue
        if base is None:
            base = resolve_base(cwd)
        if not base:
            continue  # unconfigured/absent branch → hook inert
        reason = REASON_T.format(b=base)
        if hit_hard:
            if local_ref_exists(cwd, base):
                print(json.dumps(
                    {"decision": "block", "reason": reason}))
                return 0
            continue
        if nwo is None:
            nwo = repo_nwo(cwd)
        if not remote_ref_exists(cwd, base, bool(nwo)):
            continue  # base absent from this repo → inert
        n, ok = pr_target(seg, nwo) if nwo else ("", False)
        pr = approved_base_merge(n, nwo, base) if ok and n else None
        if pr is not None and not ci_gate_ok(pr, nwo, base):
            print(json.dumps({"decision": "block",
                              "reason": REASON_CI.format(b=base)}))
            return 0
        if not (ok and pr):
            print(json.dumps({"decision": "block", "reason": reason}))
            return 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
