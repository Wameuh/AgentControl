"""Versions mixtes : chaque client contre le démon de l'AUTRE version.

Sur des données de taille production, avec de vrais binaires (`acctl`, et la
bibliothèque du client desktop). Le protocole n'a pas de version négociée :
tout repose sur des replis (« variante inconnue » → ancienne requête) qui ne
servent jamais en CI, où client et démon ont le même âge.
"""
from __future__ import annotations

import re
import subprocess
import time
from typing import Callable

from checks import Ctx, failure, old_client
from fixtures import knows, populate, said
from sandbox import STALE_TOKEN, Daemon, Install
from wire import LEGACY_FRAME, MAX_FRAME, Wire

TOUR = ("status, list, agents, events, pr ls, comp ls, new, send, sleep, "
        "réveil par send, kill")


def cli_tour(d: Daemon, ids: dict[str, str], cli: Install, tcp: bool) -> list[str]:
    """Usage courant du CLI (`TOUR`) ; rend la liste des étapes en défaut."""
    bad: list[str] = []

    def step(name: str, args: list[str], ok: Callable[[str], bool]) -> str:
        try:
            r = d.acctl(*args, install=cli, tcp=tcp)
        except subprocess.TimeoutExpired:
            bad.append(f"{name}: sans réponse")
            return ""
        if r.returncode or not ok(r.stdout):
            bad.append(f"{name}: rc={r.returncode} {(r.stderr or r.stdout).strip()[:160]}")
        return r.stdout

    step("status", ["status"], lambda o: '"version"' in o)
    step("list", ["list"], lambda o: ids["big"] in o and ids["plain"] in o)
    step("agents", ["agents"], lambda o: "stub" in o)
    step("events", ["events", ids["conf"]], lambda o: "4217" in o)
    step("pr ls", ["pr", "ls", "--all"], lambda o: "PR témoin" in o)
    step("comp ls", ["comp", "ls"], lambda o: "temoin" in o)
    with d.wire() as w:
        known = {s["id"] for s in w.sessions()}
        step("new", ["new", "stub", str(d.work), "bonjour", "--title", "par le CLI"],
             lambda o: "s-" in o)
        fresh = [s["id"] for s in w.sessions() if s["id"] not in known]
        if len(fresh) != 1:
            return bad + [f"new: {len(fresh)} session créée"]
        sid = fresh[0]
        answered(w, sid, "echo: bonjour", bad)
        step("send", ["send", sid, "deuxième"], lambda o: True)
        answered(w, sid, "echo: deuxième", bad)
        step("sleep", ["sleep", sid], lambda o: True)
        becomes(w, sid, "asleep", bad)
        step("send (réveil)", ["send", sid, "#stub recall"], lambda o: True)
        answered(w, sid, '"deuxième"', bad)
        step("kill", ["kill", sid], lambda o: True)
        becomes(w, sid, "dead", bad)
    return bad


def becomes(w: Wire, sid: str, state: str, bad: list[str]) -> None:
    try:
        w.wait_state(sid, state)
    except TimeoutError as e:
        bad.append(str(e))


def answered(w: Wire, sid: str, needle: str, bad: list[str], timeout: float = 20) -> None:
    limit = time.monotonic() + timeout
    while time.monotonic() < limit:
        if needle in said(w.events(sid)):
            w.wait_state(sid, "idle")
            return
        time.sleep(0.1)
    bad.append(f"réponse {needle!r} jamais reçue")


def run(ctx: Ctx) -> None:
    prev = f"v{ctx.previous_version}"
    with ctx.sandbox("mixed") as box:
        old = box.install("previous", ctx.previous)
        new = box.install("candidate", ctx.candidate)
        homes = {}
        for name, inst in (("previous", old), ("candidate", new)):
            d = box.daemon(name, inst)
            d.start()
            with d.wire(identity=None, timeout=120) as w:
                homes[name] = d, populate(d, w)
        d_old, ids_old = homes["previous"]
        d_new, ids_new = homes["candidate"]

        for tcp in (False, True):
            via = "TCP" if tcp else "socket unix"
            bad = cli_tour(d_old, ids_old, new, tcp)
            ctx.check(f"acctl candidat → démon {prev} ({via})", not bad,
                      "; ".join(bad) or TOUR)
        bad = cli_tour(d_new, ids_new, old, tcp=False)
        ctx.check(f"acctl {prev} → démon candidat (socket unix)", not bad,
                  "; ".join(bad) or TOUR)
        old_client(ctx, f"acctl {prev} → démon candidat (TCP)",
                   lambda: d_new.acctl("status", install=old, tcp=True))
        if ctx.legacy:
            with d_old.wire() as w:
                ctx.check(f"démon {prev} sans liste de PR paginée : le CLI a emprunté son repli",
                          not knows(w, "pr_list_page"))
            r = d_old.acctl("steps", "set", "a:todo", install=new,
                            AGENTCONTROL_SESSION=ids_old["conf"])
            ctx.check(f"fonction absente du démon {prev} : erreur explicite, pas un faux succès",
                      r.returncode != 0 and "unknown variant" in r.stderr + r.stdout,
                      (r.stderr + r.stdout).strip()[:140])

        # Les applications déjà installées lisent cette sortie au `grep`
        # avant de proposer d'installer le démon : illisible, elles le
        # croiraient absent et remettraient leur propre version à la place.
        seen = re.findall(r'"version":"([^"]*)"', d_new.acctl("status").stdout)
        with d_new.wire() as w:
            want = w.call("daemon_status")["version"]
        ctx.check("version du démon lisible par les applications déjà installées",
                  seen == [want], seen)

        desktop(ctx, prev, d_old, d_new)
        frames(ctx, d_new)


def desktop(ctx: Ctx, prev: str, d_old: Daemon, d_new: Daemon) -> None:
    """Bibliothèque de connexion du client desktop (`client-core`)."""
    new_lib, old_lib = ctx.candidate / "smoke", ctx.previous / "smoke"
    if not (new_lib.exists() and old_lib.exists()):
        ctx.skip("client-core croisé (TCP)", "exemples `smoke` non compilés")
        return
    # Une application garde le jeton d'un serveur revenu en arrière.
    stale = {"token": False, "AGENTCONTROL_TOKEN": STALE_TOKEN} if ctx.legacy else {}
    r = d_old.run_client([str(new_lib)], tcp=True, **stale)
    ctx.check(f"client desktop candidat → démon {prev} "
              f"(TCP, {'jeton que ce démon ignore' if stale else 'jeton'})",
              r.returncode == 0 and ctx.previous_version in r.stdout, failure(r))
    r = d_new.run_client([str(new_lib)], tcp=True)
    ctx.check("client desktop candidat → démon candidat (TCP, jeton)",
              r.returncode == 0, failure(r))
    ctx.refused("client desktop candidat → démon candidat (TCP, mauvais jeton)",
                lambda: d_new.run_client([str(new_lib)], tcp=True, token=False,
                                         AGENTCONTROL_TOKEN="faux"), "auth")
    old_client(ctx, f"client desktop {prev} → démon candidat (TCP)",
               lambda: d_new.run_client([str(old_lib)], tcp=True))


def frames(ctx: Ctx, d: Daemon) -> None:
    """Un client sans niveau de protocole reçoit les formes COMPLÈTES, sous
    le plafond historique ; un client à jour jamais plus de 64 Kio."""
    with d.wire(identity=None, timeout=60) as w:
        w.call("list_sessions")
        w.call("pr_list")
        w.call("list_components")
        size = max(w.frames.values())
        ctx.check("formes historiques servies aux anciens clients",
                  64 * 1024 < size < LEGACY_FRAME, f"max {size // 1024} Kio")
    with d.wire() as w:
        r = w.raw("list_sessions")
        size = w.frames["list_sessions"]
        # Contrat : forme allégée si elle tient, sinon renvoi explicite vers
        # la variante paginée — jamais une trame hors plafond.
        ctx.check("liste non paginée bornée pour un client à jour",
                  size <= MAX_FRAME and (r["ok"] or "list_sessions_page" in r["error"]),
                  f"{size // 1024} Kio" if r["ok"] else r["error"][:120])
        first = w.call("list_sessions_delta", known={})
        rows = {s["id"]: s.get("rev") for s in first["sessions"]}
        while first.get("more"):
            first = w.call("list_sessions_delta", known=rows)
            rows |= {s["id"]: s.get("rev") for s in first["sessions"]}
        again = w.call("list_sessions_delta", known=rows)
        ctx.check("rafraîchissement delta : rien à renvoyer si rien n'a changé",
                  len(rows) == len(w.sessions()) and not again["sessions"],
                  f"{len(rows)} sessions, {w.frames['list_sessions_delta'] // 1024} Kio max")
