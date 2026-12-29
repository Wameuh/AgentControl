"""Paquets publiés : la mise à jour par-dessus la version précédente est-elle
possible ? Lu dans les artefacts eux-mêmes, sans appareil ni écran.

C'est ce qui ne se rattrape pas après coup : un APK signé par un autre
certificat, ou de `versionCode` plus petit, oblige chaque utilisateur à
désinstaller et à perdre ses connexions enregistrées.
"""
from __future__ import annotations

import re
import shutil
import subprocess
from pathlib import Path

import apk
import artifacts
from checks import Ctx


def run(ctx: Ctx) -> None:
    if not ctx.published_version:
        ctx.skip("paquets publiés", "aucune release publiée dans ce cycle")
        return
    if ctx.published_version == ctx.previous_version:
        ctx.skip("paquets publiés", "la version de départ est déjà la dernière publiée",
                 blocking=False)
        return
    old = ctx.options["releases"][ctx.previous_version]
    new = ctx.options["releases"][ctx.published_version]
    gone = kinds(old) - kinds(new)
    ctx.check("aucun type de paquet perdu depuis la version précédente", not gone,
              ", ".join(sorted(gone or kinds(new))))
    folder = ctx.work / "packages"
    folder.mkdir()
    android(ctx, *(fetch(r, ".apk", folder) for r in (old, new)))
    if shutil.which("dpkg-deb"):
        debian(ctx, *(fetch(r, "_amd64.deb", folder) for r in (old, new)))
    else:
        ctx.skip("paquet Debian", "dpkg-deb absent")


def kinds(release: dict) -> set[str]:
    """Noms d'artefacts débarrassés de leur version."""
    return {re.sub(r"_\d+\.\d+\.\d+(-rc\.\d+)?_", "_", a["name"]) for a in release["assets"]}


def fetch(release: dict, suffix: str, folder: Path) -> Path:
    path = folder / f"{release['tag_name']}{suffix}"
    path.write_bytes(artifacts.download(release, suffix))
    return path


def android(ctx: Ctx, old: Path, new: Path) -> None:
    signers = apk.signer(old), apk.signer(new)
    ctx.check("APK : même signataire que la version précédente", signers[0] == signers[1],
              " → ".join(s[:16] for s in signers))
    was, now = apk.manifest(old), apk.manifest(new)
    # Une rc et la version finale de son cycle portent le même : Android l'accepte.
    ctx.check("APK : versionCode jamais en baisse", now["versionCode"] >= was["versionCode"],
              f"{was['versionCode']} → {now['versionCode']}")
    ctx.check("APK : aucun Android supporté abandonné",
              now["minSdkVersion"] <= was["minSdkVersion"],
              f"API {was['minSdkVersion']} → {now['minSdkVersion']}", blocking=False)


def debian(ctx: Ctx, old: Path, new: Path) -> None:
    def field(path: Path, name: str) -> str:
        return subprocess.run(["dpkg-deb", "-f", str(path), name], check=True,
                              capture_output=True, text=True).stdout.strip()

    names, versions = ([field(p, f) for p in (old, new)] for f in ("Package", "Version"))
    newer = subprocess.run(["dpkg", "--compare-versions", versions[1], "gt", versions[0]])
    ctx.check("paquet Debian : même nom, version croissante",
              names[0] == names[1] and newer.returncode == 0,
              f"{names[1]} {versions[0]} → {versions[1]}")
    added = set(field(new, "Depends").split(", ")) - set(field(old, "Depends").split(", "))
    ctx.fact("dépendances ajoutées au paquet Debian", ", ".join(sorted(added)) or "aucune")
