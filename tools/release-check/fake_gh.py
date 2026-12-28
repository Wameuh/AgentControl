"""Fausse CLI `gh` pour le pipeline orchestrateur.

Un dépôt nu tient lieu de forge ; PR et commentaires vivent dans
`state.json` à côté. Ne couvre que ce que le démon et les agents factices
appellent : tout le reste échoue ET se note dans `unknown.log`, pour qu'un
nouvel appel du démon se voie au lieu de passer pour une panne.
"""
from __future__ import annotations

import argparse
import fcntl
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import NoReturn

FORGE = Path(os.environ["AC_FAKE_FORGE"])
REPO = "example/toy"
BARE = FORGE / f"{REPO}.git"


def unsupported(argv: list[str], why: object) -> NoReturn:
    with (FORGE / "unknown.log").open("a") as f:
        f.write(f"{json.dumps(argv)} : {why}\n")
    sys.exit(f"gh: appel non prévu par la fausse forge : {why}")


def git(*args: str) -> str:
    return subprocess.run(["git", "-C", str(BARE), *args], check=True,
                          capture_output=True, text=True).stdout.strip()


def head(pr: dict) -> str:
    """Tête courante ; tenue à jour dans refs/pull/N/head, comme GitHub."""
    if pr["state"] != "OPEN":
        return pr["head"]
    pr["head"] = git("rev-parse", f"refs/heads/{pr['branch']}")
    git("update-ref", f"refs/pull/{pr['number']}/head", pr["head"])
    return pr["head"]


def as_cli(pr: dict) -> dict:
    return {"number": pr["number"], "title": pr["title"], "body": pr["body"],
            "state": pr["state"], "isDraft": pr["draft"],
            "headRefName": pr["branch"], "headRefOid": head(pr),
            "baseRefName": pr["base"], "url": f"https://github.com/{REPO}/pull/{pr['number']}",
            "reviewRequests": [], "reviewDecision": "", "statusCheckRollup": [],
            "author": {"login": "worker"}, "isCrossRepository": False}


def as_rest(pr: dict) -> dict:
    repo = {"full_name": REPO}
    return {"number": pr["number"], "title": pr["title"], "body": pr["body"],
            "state": "open" if pr["state"] == "OPEN" else "closed", "draft": pr["draft"],
            "merged_at": pr.get("merged_at"),
            "head": {"ref": pr["branch"], "sha": head(pr), "repo": repo},
            "base": {"ref": pr["base"], "repo": repo},
            "user": {"login": "worker"}, "author_association": "OWNER",
            "html_url": f"https://github.com/{REPO}/pull/{pr['number']}"}


def pr_command(st: dict, a: argparse.Namespace) -> object:
    if a.verb == "list":
        return [as_cli(p) for p in st["prs"] if a.state == "all" or p["state"] == "OPEN"]
    if a.verb == "create":
        n = len(st["prs"]) + 1
        pr = {"number": n, "title": a.title, "body": a.body, "state": "OPEN",
              "draft": a.draft, "branch": a.head, "base": a.base, "head": ""}
        st["prs"].append(pr)
        return as_cli(pr)["url"]
    pr = st["prs"][int(a.id) - 1]
    if a.verb == "view":
        return as_cli(pr)
    if a.verb == "comment":
        st["comments"].append({
            "id": len(st["comments"]) + 1, "pr": pr["number"], "body": a.body,
            "user": {"login": "worker"}, "author_association": "OWNER",
            "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})
    elif a.verb == "ready":
        pr["draft"] = a.undo
    elif a.verb == "merge":
        if pr["draft"]:
            sys.exit("PR en brouillon")
        sha = head(pr)
        git("merge-base", "--is-ancestor", f"refs/heads/{pr['base']}", sha)
        git("update-ref", f"refs/heads/{pr['base']}", sha)
        git("update-ref", "-d", f"refs/heads/{pr['branch']}")
        pr.update(state="MERGED", merged_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
        return f"✓ Squashed and merged pull request {REPO}#{pr['number']} ({pr['title']})"
    return ""


def api(st: dict, endpoint: str) -> object:
    m = re.match(rf"repos/{REPO}/(pulls|issues)/(\d+)(/comments)?(?:\?(.*))?$", endpoint)
    if not m:
        raise LookupError("route inconnue")
    if int(m[2]) > len(st["prs"]):
        sys.exit("gh: Not Found (HTTP 404)")
    if m[1] == "pulls":
        return as_rest(st["prs"][int(m[2]) - 1])
    if re.search(r"\bpage=(?!1\b)", m[4] or ""):
        return []
    return [c for c in st["comments"] if c["pr"] == int(m[2])]


def main() -> None:
    argv = sys.argv[1:]
    if argv[:2] == ["auth", "status"]:
        return
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("pr")
    p.add_argument("verb", choices=["list", "view", "create", "comment", "ready", "merge"])
    p.add_argument("id", nargs="?")
    for o in ("--repo", "--state", "--limit", "--json", "--base", "--head", "--title", "--body"):
        p.add_argument(o)
    for o in ("--draft", "--undo", "--squash", "--delete-branch"):
        p.add_argument(o, action="store_true")
    p = sub.add_parser("api")
    p.add_argument("endpoint")
    p.add_argument("--hostname")
    try:
        a = ap.parse_args(argv)
    except SystemExit:
        unsupported(argv, "arguments")
    with (FORGE / "state.json").open("r+") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        st = json.load(f)
        try:
            out = pr_command(st, a) if a.cmd == "pr" else api(st, a.endpoint)
        except Exception as e:  # noqa: BLE001 — ce qu'elle ne sait pas servir doit se voir
            unsupported(argv, repr(e))
        f.seek(0)
        f.truncate()
        json.dump(st, f)
    if out != "":
        print(out if isinstance(out, str) else json.dumps(out))


if __name__ == "__main__":
    main()
