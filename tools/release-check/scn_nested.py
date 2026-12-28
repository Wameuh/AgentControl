"""Nettoyage des orphelins au boot : ni trop, ni trop peu.

Trop : de 0.11.0-rc.35 à rc.38, un démon booté DEPUIS une session prenait
pour des orphelins tous les agents du démon hôte et tuait la flotte. Le
montage reproduit la chaîne démon → agent → shell → démon entièrement dans
le bac : le démon live n'est l'ancêtre d'aucun de ces process.

Trop peu : après un SIGKILL du démon, ses agents encore debout doivent être
nettoyés au boot suivant (#546), sinon ils s'accumulent en mémoire.
"""
from __future__ import annotations

import shlex
import signal
import time

import detach
from checks import Ctx


def run(ctx: Ctx) -> None:
    nested_boot(ctx)
    real_orphans(ctx)


def real_orphans(ctx: Ctx) -> None:
    with ctx.sandbox("orphans") as box:
        d = box.daemon("crash", box.install("candidate", ctx.candidate))
        d.env_extra["AC_STUB_LINGER"] = "1"
        d.write_config(auto_resume=False)
        d.start()
        with d.wire() as w:
            for i in range(2):
                sid = w.call("new_session", agent="stub", cwd=str(d.work),
                             title=f"orphelin {i}")["session"]
                w.wait_state(sid, "idle")
        orphans = d.agents()
        d.stop(signal.SIGKILL)
        time.sleep(1)
        left = [p for p, t in orphans.items() if detach.start_time(p) == t]
        ctx.check("les agents survivent au SIGKILL du démon (prémisse)",
                  len(left) == 2, f"{len(left)}/2")
        d.start()
        time.sleep(1)
        left = [p for p, t in orphans.items() if detach.start_time(p) == t]
        ctx.check("les orphelins d'un démon mort sont nettoyés au boot suivant",
                  not left, f"{2 - len(left)}/2 nettoyés")


def nested_boot(ctx: Ctx) -> None:
    with ctx.sandbox("nested") as box:
        inst = box.install("candidate", ctx.candidate)
        host = box.daemon("host", inst).start()
        # Jamais démarré par nous : seules sa config et son home servent.
        inner = box.daemon("inner", inst)
        with host.wire() as w:
            sids = [w.call("new_session", agent="stub", cwd=str(host.work),
                           title=f"victime {i}")["session"] for i in range(3)]
            for s in sids:
                w.wait_state(s, "idle")
            w.call("send", session=sids[0], text="#stub hold")
            w.wait_state(sids[0], "working")
            before = host.agents()
            ctx.check("flotte hôte en place", len(before) == 3, f"{len(before)} agents")

            env = " ".join(f"{k}={shlex.quote(v)}" for k, v in inner.env().items())
            out = shlex.quote(str(inner.stdout_log))
            w.call("send", session=sids[1],
                   text=f"#stub sh env {env} {inst.daemon} >{out} 2>&1 & sleep 4")
            time.sleep(6)
            booted = "listening:" in inner.log()
            ctx.check("démon imbriqué démarré", booted, "" if booted else inner.tail(3))
            after = host.agents()
            killed = [p for p in before if after.get(p) != before[p]]
            ctx.check("un démon lancé depuis une session n'en tue aucune autre",
                      not killed, f"{len(killed)}/{len(before)} agents de l'hôte tués")
            reaped = inner.log().count("orphaned agent process killed at boot")
            ctx.fact("process tués par le démon imbriqué", reaped)
