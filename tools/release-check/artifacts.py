"""Binaires sous test, et d'où ils viennent.

Le candidat est compilé depuis cet arbre. La version précédente est
l'archive PUBLIÉE, celle qui tourne chez les utilisateurs ; seul `smoke`,
exemple de la bibliothèque cliente que les archives ne contiennent pas, est
compilé depuis les sources de son tag. Elle est gardée en cache : rejouer le
contrôle ne la retélécharge ni ne la recompile.
"""
from __future__ import annotations

import hashlib
import io
import json
import os
import platform
import re
import shutil
import subprocess
import tarfile
import urllib.request
from pathlib import Path

from sandbox import BINARIES, HERE

REPO = HERE.parent.parent
API = "https://api.github.com/repos/Wameuh/AgentControl/releases?per_page=100"
ARCHIVE = f"agentcontrol-server-{platform.machine()}-linux.tar.gz"
CACHE = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "agentcontrol-release-check"
# Ce qui part dans les binaires livrés, exemples et tests exclus.
PRODUCT = ("crates", "client", "packaging", "skills", "Cargo.lock",
           ":!*/examples/*", ":!*/tests/*", ":!*/tests.rs", ":!client/tools")


class Unprepared(RuntimeError):
    """Le contrôle ne peut pas commencer."""


def run(*argv: str, cwd: Path = REPO, env: dict[str, str] | None = None) -> None:
    print(f"$ {' '.join(argv)}", flush=True)
    r = subprocess.run(argv, cwd=cwd, env={**os.environ, **(env or {})})
    if r.returncode:
        raise Unprepared(f"échec : {' '.join(argv)}")


def git(*args: str) -> str:
    r = subprocess.run(["git", "-C", str(REPO), *args], capture_output=True, text=True)
    if r.returncode:
        raise Unprepared(f"git {' '.join(args)} : {r.stderr.strip()}")
    return r.stdout.strip()


# --- versions ---------------------------------------------------------------

def rank(version: str) -> tuple[int, ...]:
    """Ordre semver, restreint aux formes du projet : X.Y.Z et X.Y.Z-rc.K."""
    core, _, rc = version.partition("-rc.")
    return (*map(int, core.split(".")), int(rc) if rc else 1 << 30)


def releases() -> dict[str, dict]:
    """Releases publiées, par version croissante. Les tags ne suffisent pas :
    un build annulé laisse un tag sans release."""
    try:
        with urllib.request.urlopen(API, timeout=30) as r:
            found = {x["tag_name"].removeprefix("v"): x for x in json.load(r)}
    except OSError as e:
        raise Unprepared(f"liste des releases illisible : {e}") from e
    known = [v for v in found if re.fullmatch(r"\d+\.\d+\.\d+(-rc\.\d+)?", v)]
    return {v: found[v] for v in sorted(known, key=rank)}


def choose(known: list[str], candidate: str) -> tuple[str, str | None]:
    """(version stable que le candidat remplacera, dernière release du cycle)."""
    if candidate in known:
        raise Unprepared(f"v{candidate} est déjà publiée : la version du candidat n'a pas "
                         "encore été montée (elle l'est quand la PR de release passe ready)")
    older = [v for v in known if "-" not in v and rank(v) < rank(candidate)]
    if not older:
        raise Unprepared(f"aucune release stable avant {candidate}")
    newer = [v for v in known if rank(v) > rank(older[-1])]
    return older[-1], newer[-1] if newer else None


def candidate_version() -> str:
    """Même source que release-on-merge.yml."""
    return json.loads((REPO / "client/package.json").read_text())["version"]


def provenance(published: str | None) -> dict[str, str]:
    """Situe l'arbre compilé : le verdict ne vaut que pour ce code-là."""
    git("fetch", "-q", "origin", "next_release")
    out = {"commit": git("rev-parse", "HEAD"),
           "écart avec next_release": _drift("origin/next_release")}
    if published:
        git("fetch", "-q", "origin", f"refs/tags/v{published}:refs/tags/v{published}")
        out[f"écart avec v{published}"] = _drift(f"v{published}")
    return out


def _drift(ref: str) -> str:
    """Compare l'arbre de TRAVAIL, modifications non commitées comprises."""
    n = len(git("diff", "--name-only", ref, "--", *PRODUCT).splitlines())
    sha = git("rev-parse", "--short=8", f"{ref}^{{commit}}")
    return f"{f'{n} fichier(s) du produit' if n else 'aucun'} ({sha})"


def download(release: dict, suffix: str) -> bytes:
    """Artefact d'une release, confronté à l'empreinte que GitHub publie."""
    asset = next((a for a in release["assets"] if a["name"].endswith(suffix)), None)
    if not asset:
        raise Unprepared(f"{release['tag_name']} : pas d'artefact {suffix}")
    print(f"téléchargement de {asset['browser_download_url']}", flush=True)
    with urllib.request.urlopen(asset["browser_download_url"], timeout=300) as r:
        data = r.read()
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    if asset.get("digest") not in (None, digest):
        raise Unprepared(f"{asset['name']} : {digest}, attendu {asset['digest']}")
    return data


# --- candidat ---------------------------------------------------------------

def build_candidate(dest: Path, smoke: bool) -> None:
    client = REPO / "client"
    lock, done = client / "package-lock.json", client / "node_modules/.package-lock.json"
    if not done.exists() or done.stat().st_mtime < lock.stat().st_mtime:
        run("npm", "ci", "--no-audit", "--no-fund", cwd=client)
    run("npm", "run", "build", cwd=client)  # la SPA, embarquée dans le démon
    run("cargo", "build", "--release", "-p", "agentcontrol-daemon", "-p", "acctl", "-p", "acp-claude")
    if smoke:
        run("cargo", "build", "--release", "-p", "client-core", "--example", "smoke")
    meta = subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"],
                          cwd=REPO, check=True, capture_output=True, text=True).stdout
    built = Path(json.loads(meta)["target_directory"]) / "release"
    dest.mkdir(parents=True, exist_ok=True)
    (dest / "smoke").unlink(missing_ok=True)  # jamais celui d'un autre passage
    for f in ("agentcontrol-daemon", "acctl", "acp-claude", *(["examples/smoke"] if smoke else [])):
        shutil.copy2(built / f, dest)
    shutil.copy2(REPO / "tools/ac-wait", dest)


# --- version précédente -----------------------------------------------------

def fetch_previous(version: str, release: dict, smoke: bool) -> Path:
    final = CACHE / f"v{version}"
    tmp = CACHE / f".v{version}-{os.getpid()}"
    tmp.mkdir(parents=True)
    # Chaque étape finit par un renommage : le cache n'est jamais à moitié plein.
    try:
        if not final.is_dir():
            _unpack(release, tmp / "bin")
            (tmp / "bin").rename(final)
        if smoke and not (final / "smoke").exists():
            _build_old_smoke(version, tmp).rename(final / "smoke")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    return final


def _unpack(release: dict, dest: Path) -> None:
    dest.mkdir()
    data = download(release, ARCHIVE)
    # Seuls des noms connus sont écrits, à plat : aucun chemin de l'archive
    # n'est suivi.
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        for m in tar:
            name = Path(m.name).name
            if m.isfile() and name in BINARIES:
                (dest / name).write_bytes(tar.extractfile(m).read())
                (dest / name).chmod(0o755)


def _build_old_smoke(version: str, tmp: Path) -> Path:
    tag = f"v{version}"
    git("fetch", "-q", "origin", f"refs/tags/{tag}:refs/tags/{tag}")
    src = tmp / "src"
    src.mkdir()
    git("archive", "-o", str(tmp / "src.tar"), tag)
    run("tar", "-xf", str(tmp / "src.tar"), "-C", str(src))
    # Dossier de compilation à part : partagé avec le candidat, chacun
    # écraserait l'exemple de l'autre.
    run("cargo", "build", "--release", "-p", "client-core", "--example", "smoke",
        cwd=src, env={"CARGO_TARGET_DIR": str(src / "target")})
    return src / "target/release/examples/smoke"
