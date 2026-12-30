#!/usr/bin/env python3
"""Contrôle de release : le candidat face à la version précédente.

    tools/release-check/release_check.py                 tout, ~15 min
    tools/release-check/release_check.py --real          + un agent réel (facturé)
    tools/release-check/release_check.py --only web,ssh  une partie

Compile l'arbre courant, télécharge la release précédente, joue chaque
scénario dans un bac jetable et écrit report.md et report.json, à côté des
binaires testés (`candidate/`, à repasser par --candidate pour rejouer sans
recompiler). Ne touche à aucun démon existant. Procédure :
docs/maintainer.md § Release validation.

Code retour : 0 rien de bloquant (GO, ou GO SOUS RÉSERVE tant qu'il reste du
non testé), 1 NO-GO, 2 contrôle interrompu.
"""
from __future__ import annotations

import argparse
import dataclasses
import importlib
import shutil
import signal
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path

import artifacts
from checks import FAIL, PASS, SKIP, Ctx, run_scenario, verdict, write_report
from sandbox import LiveFleetHit, LiveGuard

# Scénario -> surface. Le garde-fou de la flotte d'abord, le facturé à la fin.
SCENARIOS = {"nested": 3, "upgrade": 5, "mixed": 1, "ssh": 6, "lifecycle": 3,
             "selfupdate": 2, "packages": 6, "orch": 4, "web": 6, "real": 3}

# Passe quatre minutes à attendre le ménage de l'orchestrateur : joué à côté
# des autres, il ne les ralentit pas et ne rallonge pas le contrôle.
ASIDE = "orch"
# Scénarios qui se servent de la bibliothèque du client desktop.
NEEDS_SMOKE = {"mixed", "ssh"}

# Aucun automate ici : reste au mainteneur, liste dans docs/maintainer.md.
MANUAL = {
    "application desktop (Linux, Windows, macOS)": "vérification manuelle",
    "application Android": "vérification manuelle",
}


def options() -> argparse.Namespace:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only", help=f"scénarios à jouer, parmi : {','.join(SCENARIOS)}")
    ap.add_argument("--real", action="store_true", help="joue aussi un agent Claude réel (facturé)")
    ap.add_argument("--candidate", type=Path, metavar="DOSSIER",
                    help="binaires candidats déjà prêts, au lieu de compiler")
    ap.add_argument("--previous", metavar="X.Y.Z", help="version de départ (défaut : dernière stable)")
    ap.add_argument("--out", type=Path, default=artifacts.REPO / "target/release-check",
                    help="dossier du rapport et des binaires (défaut : %(default)s)")
    ap.add_argument("--keep", action="store_true", help="garde les bacs même si tout passe")
    a = ap.parse_args()
    a.only = a.only.split(",") if a.only else list(SCENARIOS)
    if unknown := set(a.only) - set(SCENARIOS):
        ap.error(f"scénario inconnu : {', '.join(sorted(unknown))}")
    return a


def prepare(a: argparse.Namespace, work: Path) -> tuple[Ctx, dict[str, str]]:
    known = artifacts.releases()
    version = artifacts.candidate_version()
    previous, published = artifacts.choose(list(known), version)
    previous = a.previous or previous
    if previous not in known:
        raise artifacts.Unprepared(f"v{previous} n'est pas une release publiée")
    header = {"date": time.strftime("%Y-%m-%d %H:%M UTC", time.gmtime()),
              "candidat": f"{version}" + (f", binaires fournis : {a.candidate}" if a.candidate else ""),
              **artifacts.provenance(published),
              "version précédente": f"v{previous} (archive publiée)",
              "dernière release du cycle": f"v{published}" if published else "aucune"}
    smoke = bool(NEEDS_SMOKE & set(a.only))
    old = artifacts.fetch_previous(previous, known[previous], smoke)
    new = (a.candidate or a.out / "candidate").resolve()
    if not a.candidate:
        artifacts.build_candidate(new, smoke)
    return Ctx(work=work, candidate=new, previous=old, previous_version=previous,
               published_version=published,
               options={"real": a.real, "releases": known}), header


def scenario(ctx: Ctx, name: str) -> None:
    run_scenario(ctx, name, SCENARIOS[name],
                 lambda c: importlib.import_module(f"scn_{name}").run(c))


def play(ctx: Ctx, names: list[str], guard: LiveGuard) -> None:
    lines: list[str] = []
    aside = dataclasses.replace(ctx, checks=[], facts={}, say=lines.append)
    with ThreadPoolExecutor(1) as pool:
        job = pool.submit(scenario, aside, ASIDE) if ASIDE in names else None
        try:
            for name, surface in SCENARIOS.items():
                if name not in names:
                    ctx.scope(surface, name)
                    ctx.skip(f"scénario {name}", "écarté par --only")
                elif name != ASIDE:
                    scenario(ctx, name)
                    print(f"  {guard.verify()}", flush=True)
            while job and wait([job], timeout=5).not_done:
                guard.verify()
        except BaseException:
            # Sans ses démons, le scénario joué à côté s'arrête de lui-même.
            for box in list(ctx.boxes):
                box.close()
            raise
    if job:
        job.result()  # un plantage ne doit pas passer pour une surface sans résultat
        print("\n".join(lines))
        print(f"  {guard.verify()}", flush=True)
        ctx.checks += aside.checks
        ctx.facts |= aside.facts
    ctx.scope(6, "manuel")
    for name, why in MANUAL.items():
        ctx.skip(name, why)


def stop_cleanly() -> None:
    """Un arrêt demandé (Ctrl-C, terminal fermé…) ferme les bacs au lieu de
    laisser leurs démons ; un second n'interrompt pas ce ménage."""
    def stop(*_: object) -> None:
        for s in caught:
            signal.signal(s, signal.SIG_IGN)
        sys.exit(2)

    # Un signal déjà ignoré (`nohup`) doit le rester.
    caught = [s for s in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
              if signal.getsignal(s) != signal.SIG_IGN]
    for s in caught:
        signal.signal(s, stop)


def main() -> int:
    a = options()
    stop_cleanly()
    # Chemin court : un socket unix est limité à 108 caractères.
    work = Path(tempfile.mkdtemp(prefix="ac-rel-"))
    guard = LiveGuard()
    print(f"bacs : {work} ; {len(guard.fleet)} agents hors bac à préserver", flush=True)
    try:
        ctx, header = prepare(a, work)
    except artifacts.Unprepared as e:
        shutil.rmtree(work, ignore_errors=True)
        print(f"contrôle impossible — {e}", file=sys.stderr)
        return 2
    code = 0
    try:
        play(ctx, a.only, guard)
    except LiveFleetHit as e:
        print(f"\nARRÊT IMMÉDIAT — {e}", file=sys.stderr)
        ctx.check("agents hors bac préservés", False, e)
        code = 2
    report = write_report(ctx, a.out, header)
    result = verdict(ctx.checks)
    failed = [c for c in ctx.checks if c.status == FAIL]
    count = Counter(c.status for c in ctx.checks)
    print(f"\n{result} — {count[PASS]} réussis, {count[FAIL]} en échec, {count[SKIP]} non testés")
    print(f"rapport : {report}")
    for c in failed:
        print(f"  {'bloquant ' if c.blocking else 'tolérable'} {c.scenario} : {c.name} — {c.detail}")
    if a.keep or any(c.blocking for c in failed):
        print(f"bacs gardés : {work}")
    else:
        shutil.rmtree(work, ignore_errors=True)
    return code or (1 if result == "NO-GO" else 0)


if __name__ == "__main__":
    sys.exit(main())
