#!/usr/bin/env python3
"""Liste les tags `v*` sans release GitHub associée — « tag sans
release » = le job `release` de build.yml est resté skipped (job
plateforme annulé sans runner, cf. tag-release-guard.yml / #414).

Règles :
  - seules les releases `gh release list` comptent (tag_name exact) ;
  - tags `vX.Y.Z-rc.N` : seul le plus grand N par version de base est
    pertinent — un rc.k plus ancien sans release est supplanté par
    rc.k+1 (le canal rc propose le max semver) ;
  - appartenance au cycle par VERSION (pas par date) : base
    X.Y.Z > dernière release stable publiée — un tag du nouveau
    cycle peut pointer un commit plus vieux que la publication de la
    stable (commit créé pendant son build) et ne doit pas être
    éliminé pour autant ;
  - grâce (défaut 6 h, > durée totale du filet retry de
    tag-release-guard.yml) calculée sur la date de création du RUN
    build du tag (`gh run list --branch <tag>`) — la vraie origine
    temporelle ; repli sur la date du commit si aucun run n'existe.

Sortie : un tag par ligne sur stdout (rien si aucun écart) ; les
diagnostics partent sur stderr. Appelle `gh` (GH_TOKEN requis).
Usage : GH_REPO=owner/name python3 tools/tag_release_gap.py
        [--grace-hours 6] [--repo owner/name]
"""
import argparse
import json
import os
import re
import subprocess
import sys
from datetime import datetime, timedelta, timezone

STABLE_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
RC_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)-rc\.(\d+)$")


def gh(*args, check=True):
    p = subprocess.run(["gh", *args], capture_output=True, text=True)
    if check and p.returncode != 0:
        sys.exit(f"gh {' '.join(args)} a échoué : {p.stderr.strip()}")
    return p.stdout


def gh_json(*args):
    return json.loads(gh(*args))


def list_tags(repo):
    """Toutes les tags : [(name, commit_sha)] — pagination /tags."""
    out = []
    page = 1
    while True:
        batch = gh_json(
            "api", f"repos/{repo}/tags?per_page=100&page={page}"
        )
        if not batch:
            break
        out.extend((t["name"], t["commit"]["sha"]) for t in batch)
        if len(batch) < 100:
            break
        page += 1
    return out


def parse_ts(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


def commit_date(repo, sha):
    return gh_json("api", f"repos/{repo}/commits/{sha}")["commit"][
        "committer"
    ]["date"]


def build_run(repo, tag):
    """Dernier run build.yml pour ce tag ({createdAt,status}) ou
    None — createdAt ≈ push du tag, status dit si la mécanique
    (build ou re-run) est encore en cours."""
    out = gh(
        "run", "list", "--repo", repo, "--workflow", "build.yml",
        "--branch", tag, "--json", "createdAt,status", "--limit", "1",
        check=False,
    )
    try:
        runs = json.loads(out)
    except ValueError:
        return None
    return runs[0] if runs else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument(
        "--repo",
        default=os.environ.get("GH_REPO")
        or os.environ.get("GITHUB_REPOSITORY"),
    )
    ap.add_argument("--grace-hours", type=float, default=6.0)
    args = ap.parse_args()
    if not args.repo:
        sys.exit("--repo ou GH_REPO requis")
    repo = args.repo

    releases = gh_json(
        "release", "list", "--repo", repo, "--limit", "200",
        "--json", "tagName,isPrerelease,publishedAt",
    )
    released = {r["tagName"] for r in releases}
    # Borne de cycle par VERSION : plus grand semver parmi les
    # releases stables publiées. Tout tag dont la base X.Y.Z est
    # supérieure appartient au cycle courant — indépendant des dates
    # de commit (un tag rc peut pointer un commit antérieur à la
    # publication de la stable, cf. review #494).
    bound = None
    for r in releases:
        if r["isPrerelease"]:
            continue
        m = STABLE_RE.match(r["tagName"])
        if not m:
            continue
        v = tuple(int(x) for x in m.groups())
        if bound is None or v > bound:
            bound = v

    def in_cycle(name):
        m = STABLE_RE.match(name) or RC_RE.match(name)
        if not m:
            return False
        v = tuple(int(x) for x in m.groups()[:3])
        return bound is None or v > bound

    tags = [
        (n, s)
        for n, s in list_tags(repo)
        if (STABLE_RE.match(n) or RC_RE.match(n)) and in_cycle(n)
    ]

    # RC : ne garder que le plus grand N par version de base.
    rc_max = {}
    stable = []
    for name, sha in tags:
        m = RC_RE.match(name)
        if m:
            base = name[: -len(f"-rc.{m.group(4)}")]
            n = int(m.group(4))
            if base not in rc_max or n > rc_max[base][0]:
                rc_max[base] = (n, name, sha)
        else:
            stable.append((name, sha))
    candidates = stable + [(n, s) for _, n, s in rc_max.values()]

    grace = timedelta(hours=args.grace_hours)
    now = datetime.now(timezone.utc)
    gaps = []
    for name, sha in sorted(candidates):
        if name in released:
            continue
        run = build_run(repo, name)
        # Build ou re-run encore en cours → la mécanique n'a pas fini,
        # pas d'alerte (couvre aussi un rerun manuel tardif).
        if run and run.get("status") in (
            "queued", "in_progress", "waiting", "requested", "pending",
        ):
            continue
        if run and run.get("createdAt"):
            dt, origin = parse_ts(run["createdAt"]), "run"
        else:
            dt, origin = parse_ts(commit_date(repo, sha)), "commit"
        if dt > now - grace:
            continue
        gaps.append(name)
        print(f"{name}\t{dt.isoformat()}\t{origin}", file=sys.stderr)

    for name in gaps:
        print(name)
    return 0


if __name__ == "__main__":
    sys.exit(main())
