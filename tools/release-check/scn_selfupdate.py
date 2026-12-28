"""Self-update et retour arrière : le VRAI updater, vers de vraies releases.

Seul scénario qui sort sur le réseau (téléchargements publics de GitHub).
L'URL est figée dans le binaire : rien n'est simulé, et c'est l'artefact
publié lui-même — signature, contenu, édition de liens — qui est éprouvé.
Le candidat n'étant pas encore publié, la cible est la dernière pré-release ;
le lanceur signale l'écart de code entre les deux.
"""
from __future__ import annotations

import hashlib
import time
import urllib.error
import urllib.request

import detach
from checks import Ctx
from fixtures import new_idle, said, turn
from sandbox import SUPERVISORD, Daemon
from wire import RpcError, Wire

ASSET = ("https://github.com/Wameuh/AgentControl/releases/download/"
         "v{}/SHA256SUMS")
TOOLS = ("acp-claude", "ac-wait")


def reachable(version: str) -> str:
    """Chaîne vide si la release est téléchargeable, sinon la raison."""
    try:
        urllib.request.urlopen(ASSET.format(version), timeout=15).close()
        return ""
    except (urllib.error.URLError, OSError) as e:
        return str(e)


def sha(d: Daemon) -> str:
    return hashlib.sha256(d.install.daemon.read_bytes()).hexdigest()


def version(w: Wire) -> str:
    return w.call("daemon_status")["version"]


def refusal(w: Wire, req: str, **params) -> str:
    """Message du refus ; chaîne vide si la requête a été ACCEPTÉE."""
    try:
        w.call(req, timeout=180, **params)
        return ""
    except RpcError as e:
        return str(e)


def seed(d: Daemon) -> dict[str, str]:
    with d.wire() as w:
        ids = {k: new_idle(w, d, k) for k in ("repos", "travail", "veille")}
        for k, sid in ids.items():
            turn(w, sid, f"repère {k}")
        pose(w, ids)
    return ids


def pose(w: Wire, ids: dict[str, str]) -> None:
    """Une session dans chacun des états que la bascule suivante doit trouver."""
    w.call("sleep_session", session=ids["veille"])
    w.wait_state(ids["veille"], "asleep")
    w.call("send", session=ids["travail"], text="#stub hold")
    w.wait_state(ids["travail"], "working")


def intact(ctx: Ctx, when: str, d: Daemon, ids: dict[str, str]) -> None:
    """Chaque session retrouvée, avec le contexte natif de SON agent, puis
    remise dans l'état où la bascule suivante doit la prendre."""
    bad = []
    with d.wire() as w:
        for k, sid in ids.items():
            try:
                w.call("resume_session", session=sid)
                w.wait_state(sid, "idle", timeout=45)
                if f"repère {k}" not in said(turn(w, sid, "#stub recall")):
                    bad.append(f"{k}: contexte perdu")
            except (RpcError, TimeoutError) as e:
                bad.append(f"{k}: {e}")
        ctx.check(f"{when} : sessions au repos, au travail et endormie retrouvées",
                  not bad, "; ".join(bad))
        if not bad:
            pose(w, ids)


def run(ctx: Ctx) -> None:
    target = ctx.published_version
    why = "aucune release publiée indiquée" if not target else reachable(target)
    if why:
        ctx.skip("self-update réel", why)
        return
    from_previous(ctx, target)
    from_candidate(ctx, target)
    under_supervisor(ctx, target)


def from_previous(ctx: Ctx, target: str) -> None:
    """Ce que vivra un serveur resté sur la dernière version stable."""
    prev = f"v{ctx.previous_version}"
    if target == ctx.previous_version:
        ctx.skip(f"{prev} → nouvelle version", "déjà la dernière release publiée", blocking=False)
        return
    if not SUPERVISORD:
        ctx.skip(f"{prev} → nouvelle version sous superviseur", "supervisord absent")
        return
    with ctx.sandbox("update-previous") as box:
        d = box.daemon("stable", box.install("stable", ctx.previous))
        # Ces agents survivent à leur démon : l'updater de la v0.10.3 les
        # abandonne, c'est au nouveau démon de les nettoyer.
        d.env_extra["AC_STUB_LINGER"] = "1"
        for t in TOOLS:
            (d.install.dir / t).unlink(missing_ok=True)
        d.start(supervised=True)
        ids = seed(d)
        orphans = d.agents()
        with d.wire() as w:
            r = w.call("update_daemon", version=target, timeout=180)
        ctx.check(f"{prev} → v{target} : l'ancien updater installe la nouvelle release",
                  r.get("updated") == target and r.get("restarting"), r)
        d.await_restart(90)
        with d.wire() as w:
            v = version(w)
        ctx.check(f"{prev} → v{target} : relancé par le superviseur, bonne version",
                  v == target, v)
        intact(ctx, f"{prev} → v{target}", d, ids)
        name = f"{prev} → v{target} : agents abandonnés par l'ancien démon nettoyés"
        left = [p for p, t in orphans.items() if detach.start_time(p) == t]
        if left and 1 not in map(detach.ppid_of, left):
            # Sous `systemd --user`, c'est lui qui les recueille : rien ne les
            # distingue plus d'un service, et le démon les épargne exprès.
            ctx.skip(name, "orphelins recueillis par un autre process que PID 1", blocking=False)
        else:
            ctx.check(name, orphans and not left, f"{len(orphans) - len(left)}/{len(orphans)}")
        missing = [t for t in TOOLS if not _appears(d, t)]
        ctx.check(f"{prev} → v{target} : outils livrés rattrapés au premier boot",
                  not missing, f"absents : {missing}" if missing else ", ".join(TOOLS))

        if ctx.legacy:
            no_way_back(ctx, d, target)
            return
        with d.wire() as w:
            w.call("rollback_daemon", version=ctx.previous_version)
        d.await_restart(90)
        with d.wire() as w:
            v = version(w)
        ctx.check(f"retour vers {prev} depuis un serveur mis à jour", v == ctx.previous_version, v)
        intact(ctx, f"retour vers {prev}", d, ids)


def no_way_back(ctx: Ctx, d: Daemon, target: str) -> None:
    """La v0.10.3 ne garde pas le binaire qu'elle remplace, et sa release
    n'est pas signée : le refus doit être clair, et sans effet."""
    prev, before = f"v{ctx.previous_version}", sha(d)
    with d.wire() as w:
        cache = refusal(w, "rollback_daemon", version="")
        unsigned = refusal(w, "update_daemon", version=ctx.previous_version)
        alive = version(w) == target
    ctx.check(f"retour vers {prev} depuis un serveur mis à jour : refus explicite, démon intact",
              alive and sha(d) == before and cache and "unsigned" in unsigned,
              f"cache : {cache[:90]} ; update : {unsigned[:110]}")


def from_candidate(ctx: Ctx, target: str) -> None:
    """Le prochain update sera conduit par l'updater du CANDIDAT ; sans
    superviseur il doit se relancer seul."""
    prev = f"v{ctx.previous_version}"
    with ctx.sandbox("update-candidate") as box:
        d = box.daemon("seul", box.install("seul", ctx.candidate))
        if ctx.legacy:
            d.env_extra["AGENTCONTROL_ALLOW_UNSIGNED"] = "1"
        d.start()
        ids = seed(d)
        original = sha(d)
        with d.wire() as w:
            mine = version(w)
            r = w.call("update_daemon", version="latest", timeout=60)
            ctx.check("« latest » ne rétrograde jamais", r.get("noop") is True, r)
            err = refusal(w, "update_daemon", version="0.0.1")
            ctx.check("release inexistante : erreur explicite, binaire intact",
                      err and sha(d) == original, err[:140])
            r = w.call("update_daemon", version=target, timeout=180)
        d.await_restart(90)
        with d.wire() as w:
            st = w.call("daemon_status")
        ctx.check(f"candidat → v{target} sans superviseur : relancé seul",
                  r.get("restart") == "helper" and st["version"] == target,
                  f"{r.get('restart')}, version {st['version']}")
        ctx.check("release publiée vérifiée avant le swap",
                  "signature minisign + sha256 vérifiés" in d.log())
        intact(ctx, f"candidat → v{target}", d, ids)

        ctx.check("binaire remplacé gardé en cache", mine in st["rollback_versions"],
                  st["rollback_versions"])
        with d.wire() as w:
            w.call("rollback_daemon", version=mine)
        d.await_restart(90)
        with d.wire() as w:
            v = version(w)
        ctx.check("retour arrière depuis le cache : binaire d'origine relancé",
                  v == mine and sha(d) == original, v)
        intact(ctx, "retour arrière", d, ids)

        with d.wire() as w:
            w.call("restart_daemon")
        d.await_restart(90)
        with d.wire() as w:
            ctx.check("redémarrage à la demande", version(w) == mine)
        intact(ctx, "redémarrage à la demande", d, ids)

        with d.wire() as w:
            w.call("update_daemon", version=ctx.previous_version, timeout=180)
        d.await_restart(90)
        with d.wire(identity=None) as w:
            v = version(w)
        ctx.check(f"plan B : retour à {prev}"
                  + (" avec AGENTCONTROL_ALLOW_UNSIGNED=1" if ctx.legacy else ""),
                  v == ctx.previous_version, v)
        intact(ctx, f"retour à {prev}", d, ids)


def under_supervisor(ctx: Ctx, target: str) -> None:
    """Le même updater sur un serveur : il s'arrête et laisse le superviseur
    relancer, sans démarrer lui-même un second démon."""
    if not SUPERVISORD:
        ctx.skip("candidat → nouvelle version sous superviseur", "supervisord absent")
        return
    with ctx.sandbox("update-supervised") as box:
        d = box.daemon("serveur", box.install("serveur", ctx.candidate)).start(supervised=True)
        ids = seed(d)
        with d.wire() as w:
            mine = version(w)
        for name, req, goal in ((f"candidat → v{target} sous superviseur", "update_daemon", target),
                                ("retour arrière sous superviseur", "rollback_daemon", mine)):
            with d.wire() as w:
                r = w.call(req, version=goal, timeout=180)
            d.await_restart(90)
            with d.wire() as w:
                v = version(w)
            ctx.check(f"{name} : relancé par lui seul, bonne version",
                      r.get("restart") == "supervisor" and v == goal
                      and detach.ppid_of(d.proc.pid) == d.supervisor.pid,
                      f"{r.get('restart')}, version {v}")
            intact(ctx, name, d, ids)


def _appears(d: Daemon, tool: str, timeout: float = 60) -> bool:
    limit = time.monotonic() + timeout
    while time.monotonic() < limit:
        if (d.install.dir / tool).exists():
            return True
        time.sleep(0.5)
    return False
