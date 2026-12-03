#!/usr/bin/env python3
"""Liste les tags `v*` sans release GitHub associée — « tag sans
release » = le job `release` de build.yml est resté skipped (job
plateforme annulé sans runner, cf. tag-release-guard.yml / #414).

Règles :
  - seules les releases `gh release list` comptent (tag_name exact) ;
  - tags `vX.Y.Z-rc.N` : seul le plus grand N par version de base est
    pertinent — un rc.k plus ancien sans release est supplanté par
    rc.k+1 (le canal rc propose le max semver) ;
  - borne de cycle : on ne regarde que les tags postérieurs à la
    dernière release STABLE publiée — les tags d'avant (holes
    historiques) ne doivent pas crier à chaque passage ;
  - grâce (défaut 6 h, > durée totale du filet retry de
    tag-release-guard.yml) : en deçà on laisse la récupération
    automatique finir — l'alerte n'est qu'un dernier recours.

Sortie : un tag par ligne sur stdout (rien si aucun écart) ; les
diagnostics partent sur stderr. Appelle `gh` (GH_TOKEN requis).
Usage : GH_REPO=owner/name python3 tools/tag_release_gap.py
        [--grace-hours 4] [--repo owner/name]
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


def commit_date(repo, sha):
    return gh_json("api", f"repos/{repo}/commits/{sha}")["commit"][
        "committer"
    ]["date"]


def parse_ts(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00"))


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
    # Borne de cycle = date de publication de la dernière release
    # STABLE (non-prerelease) : tout tag plus vieux est de l'histoire,
    # pas de l'écart courant. Sans stable publiée → pas de borne.
    stables = [r["publishedAt"] for r in releases if not r["isPrerelease"]]
    bound = max(stables) if stables else None

    tags = [
        (n, s)
        for n, s in list_tags(repo)
        if STABLE_RE.match(n) or RC_RE.match(n)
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
        created = parse_ts(commit_date(repo, sha))
        if bound and created <= parse_ts(bound):
            continue
        if created > now - grace:
            continue
        gaps.append(name)
        print(f"{name}\t{created.isoformat()}", file=sys.stderr)

    for name in gaps:
        print(name)
    return 0


if __name__ == "__main__":
    sys.exit(main())
