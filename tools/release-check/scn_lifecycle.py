"""Cycle de vie d'une session : vrai démon, journal de taille production,
arrêts propres et brutaux en plein tour.

La CI couvre chaque mécanique isolément, le plus souvent client réel contre
démon factice ou l'inverse. Ici l'agent persiste sa conversation : on
vérifie donc que le contexte NATIF survit, pas seulement le journal.
"""
from __future__ import annotations

import signal
import time
from typing import Callable

import detach
from checks import Ctx
from fixtures import BULK, lost_events, new_idle, said, turn
from sandbox import Daemon, Proc
from wire import Wire

REPLAY_MAX = 500           # server::SUBSCRIBE_REPLAY_MAX
RESUME = "continue please"  # server::AUTO_RESUME_PROMPT


class Follower:
    """Client qui suit une session à travers les coupures, selon le contrat
    des vrais clients : `subscribe` après le dernier seq vu, puis pagination
    par `events` du trou que le rattrapage borné annonce (`skipped`)."""

    def __init__(self, d: Daemon, sid: str):
        self.d, self.sid = d, sid
        self.seen: dict[int, dict] = {}
        self.faults: list[str] = []
        self.wire: Wire | None = None

    def connect(self) -> dict:
        start = max(self.seen, default=0)
        last = [start]

        def on_push(msg: dict) -> None:
            seq = msg["event"]["seq"]
            if seq <= last[0]:
                self.faults.append(f"seq {seq} reçu après {last[0]}")
            last[0] = seq
            self.seen[seq] = msg["event"]

        self.wire = self.d.wire(tcp=True)
        self.wire.on_push = on_push
        ack = self.wire.call("subscribe", session=self.sid, after_seq=start)
        # Au-delà du trou annoncé, c'est au flux de livrer : le lire ici
        # cacherait ce qu'il aurait perdu.
        end = ack["replay_after"] + ack["skipped"]
        for e in self.wire.events(self.sid, start) if ack["skipped"] else []:
            if e["seq"] <= end:
                self.seen[e["seq"]] = e
        return ack

    def cut(self) -> None:
        if self.wire:
            self.wire.close()

    def wait_seq(self, seq: int, timeout: float = 60) -> None:
        limit = time.monotonic() + timeout
        while max(self.seen, default=0) < seq:
            if time.monotonic() > limit:
                raise TimeoutError(f"seq {seq} jamais reçu (vu {max(self.seen, default=0)})")
            time.sleep(0.01)


def last_seq(w: Wire, sid: str) -> int:
    return w.call("events", session=sid, limit=1)["last_seq"]


def child(w: Wire, sid: str) -> Proc:
    """Fait lancer un process enfant à l'agent : un arrêt doit l'emporter aussi."""
    pid = int(said(turn(w, sid, "#stub child")))
    return Proc(pid, detach.start_time(pid))


def soon(true: Callable[[], bool], timeout: float = 5) -> bool:
    """Un process tué met un instant à disparaître."""
    limit = time.monotonic() + timeout
    while not true():
        if time.monotonic() > limit:
            return False
        time.sleep(0.05)
    return True


def holes(events: list[dict]) -> list[int]:
    """Ruptures de continuité dans un journal."""
    seqs = [e["seq"] for e in events]
    return [b for a, b in zip(seqs, seqs[1:]) if b != a + 1]


def run(ctx: Ctx) -> None:
    with ctx.sandbox("lifecycle") as box:
        d = box.daemon("vie", box.install("candidate", ctx.candidate)).start()
        with d.wire(timeout=60) as w:
            big = big_journal(ctx, d, w)
            cut_mid_stream(ctx, d, w)
            parallel(ctx, d, w)
            sleep_wake(ctx, d, w, big)
            stop_kill_delete(ctx, d, w)
        restarts(ctx, d)


def big_journal(ctx: Ctx, d: Daemon, w: Wire) -> str:
    sid = new_idle(w, d, "grosse")
    turn(w, sid, f"#stub bulk n={BULK} size=120", timeout=600)
    f = Follower(d, sid)
    t0 = time.monotonic()
    ack = f.connect()
    f.wait_seq(ack["last_seq"])
    ctx.fact("première ouverture d'un gros journal",
             f"{ack['last_seq']} events, {ack['replay_events']} rejoués "
             f"({ack['replay_bytes'] // 1024} Kio), {time.monotonic() - t0:.1f} s trou comblé")
    ctx.check("ouverture d'un gros journal : rattrapage borné",
              ack["replay_events"] <= REPLAY_MAX and ack["skipped"] > 0,
              f"{ack['replay_events']} rejoués, {ack['skipped']} à paginer")
    same(ctx, "gros journal : rattrapage + pages = journal complet", f, w)
    f.cut()
    return sid


def same(ctx: Ctx, name: str, f: Follower, w: Wire) -> None:
    """Ce qu'a vu un client est exactement ce que dit le journal."""
    want = w.events(f.sid)
    lost = sorted({e["seq"] for e in want} - set(f.seen))
    odd = lost_events(list(f.seen.values()), want)
    ctx.check(name, not lost and not odd and not f.faults,
              f"{len(want)} events" + (f", {len(lost)} jamais reçus dès {lost[0]}" if lost else "")
              + (f", {len(odd)} différents : {odd[:2]}" if odd else "")
              + (f", ordre : {f.faults[:3]}" if f.faults else ""))


def cut_mid_stream(ctx: Ctx, d: Daemon, w: Wire) -> None:
    """Coupure en plein flot, plus longue que la fenêtre de rattrapage."""
    sid = new_idle(w, d, "coupée")
    f = Follower(d, sid)
    f.connect()
    w.call("send", session=sid, text="#stub bulk n=4000 size=200")
    f.wait_seq(300)
    f.cut()
    gap = max(f.seen) + 2 * REPLAY_MAX
    limit = time.monotonic() + 60
    worst = 0.0
    while last_seq(w, sid) < gap and time.monotonic() < limit:
        t0 = time.monotonic()
        w.call("daemon_status")
        worst = max(worst, time.monotonic() - t0)
    live = w.state(sid) == "working"
    ack = f.connect()
    w.wait_state(sid, "idle", timeout=120)
    f.wait_seq(last_seq(w, sid))
    ctx.check("coupure en plein flot : reconnexion pendant le tour, hors de portée du rattrapage",
              live and ack["skipped"] > 0,
              f"{ack['skipped']} events sautés puis paginés, "
              f"tour {'encore en cours' if live else 'déjà fini'}")
    ctx.fact("daemon_status pendant une rafale", f"{worst * 1000:.0f} ms au pire")
    same(ctx, "coupure en plein flot : rien de perdu ni doublé à la reconnexion", f, w)
    f.cut()


def parallel(ctx: Ctx, d: Daemon, w: Wire, n: int = 12, steps: int = 400) -> None:
    sids = [new_idle(w, d, f"parallèle {i}") for i in range(n)]
    for sid in sids:
        w.call("send", session=sid, text=f"#stub bulk n={steps}")
    bad, spans = [], []
    for sid in sids:
        limit = time.monotonic() + 120
        while "bulk terminé" not in said(w.events(sid)):
            if time.monotonic() > limit:
                bad.append(f"{sid} inachevée")
                break
            time.sleep(0.1)
        evs = w.events(sid)
        calls = [e for e in evs if e["type"] == "tool_call"]
        if [e.get("title") for e in calls] != [f"step {i}" for i in range(steps)] or holes(evs):
            bad.append(f"{sid}: {len(calls)}/{steps} appels, trous {holes(evs)[:3]}")
        if calls:
            spans.append((calls[0]["ts"], calls[-1]["ts"]))
        w.call("sleep_session", session=sid)
    crowd = max((sum(a <= t <= b for a, b in spans) for t, _ in spans), default=0)
    ctx.check(f"{n} sessions de front : journaux complets et ordonnés",
              not bad and crowd > n // 2,
              "; ".join(bad[:4]) or f"{n} × {steps} appels d'outil, jusqu'à {crowd} sessions à la fois")


def sleep_wake(ctx: Ctx, d: Daemon, w: Wire, sid: str) -> None:
    """Sur la GROSSE session : au réveil l'agent rejoue tout son historique,
    qui ne doit pas être journalisé une seconde fois."""
    kid = child(w, sid)
    before = last_seq(w, sid)
    pids = d.agents()
    w.call("sleep_session", session=sid)
    w.wait_state(sid, "asleep")
    ctx.check("veille : process de l'agent libérés, enfants compris",
              soon(lambda: not kid.alive() and len(d.agents()) == len(pids) - 1),
              f"{len(pids)} → {len(d.agents())} agents")
    t0 = time.monotonic()
    got = said(turn(w, sid, "#stub recall", timeout=120))
    ctx.fact("réveil d'une grosse session", f"{time.monotonic() - t0:.1f} s, réponse comprise")
    ctx.check("réveil par envoi : contexte natif retrouvé", "#stub bulk" in got, got[:120])
    added = last_seq(w, sid) - before
    ctx.check("réveil : l'historique rejoué par l'agent n'est pas re-journalisé",
              added < 50, f"{added} events ajoutés")


def stop_kill_delete(ctx: Ctx, d: Daemon, w: Wire) -> None:
    sid = new_idle(w, d, "arrêts")
    turn(w, sid, "mot de passe : capucine")

    w.call("send", session=sid, text="#stub hold")
    w.wait_state(sid, "working")
    w.call("cancel", session=sid)
    w.wait_state(sid, "idle", timeout=15)
    got = said(turn(w, sid, "#stub recall"))
    ctx.check("annulation d'un tour : la session reste utilisable", "capucine" in got, got[:120])

    n = len(d.agents())
    kid = child(w, sid)
    # Sans intervention : le chien de garde relance l'agent, et le prompt
    # interrompu lui est rejoué.
    w.call("send", session=sid, text="#stub die")
    t0 = time.monotonic()
    while "prompt rejoué" not in said(w.events(sid)) and time.monotonic() - t0 < 90:
        time.sleep(0.2)
    ctx.check("agent mort en plein tour : relancé seul, prompt rejoué",
              "prompt rejoué" in said(w.events(sid)), f"{time.monotonic() - t0:.0f} s")
    w.wait_state(sid, "idle", timeout=30)
    got = said(turn(w, sid, "#stub recall"))
    ctx.check("agent mort en plein tour : contexte natif conservé", "capucine" in got, got[:120])
    ctx.check("agent mort en plein tour : ses process enfants emportés",
              soon(lambda: not kid.alive() and len(d.agents()) == n))

    kid = child(w, sid)
    w.call("kill_session", session=sid)
    st = w.wait_state(sid, "dead", timeout=15)
    ctx.check("kill : process terminés, enfants compris",
              soon(lambda: not kid.alive() and len(d.agents()) == n - 1), f"état {st}")
    w.call("resume_session", session=sid)
    w.wait_state(sid, "idle", timeout=30)
    ctx.check("reprise après kill : contexte retrouvé",
              "capucine" in said(turn(w, sid, "#stub recall")))

    kid = child(w, sid)
    w.call("delete_session", session=sid)
    gone = soon(lambda: not kid.alive() and len(d.agents()) == n - 1)
    left = [p.name for p in (d.root / "sessions").glob(f"*{sid}*")]
    ctx.check("suppression : process et fichiers partis",
              gone and not left and sid not in {s["id"] for s in w.sessions()}, left or "")


def restarts(ctx: Ctx, d: Daemon) -> None:
    for sig, name in ((signal.SIGTERM, "arrêt propre"), (signal.SIGKILL, "arrêt brutal")):
        with d.wire() as w:
            sid = new_idle(w, d, name)
            turn(w, sid, "le code est 9176")
            child(w, sid)
            f = Follower(d, sid)
            f.connect()
            # Un flot qui n'a aucune chance de finir avant l'arrêt.
            w.call("send", session=sid, text="#stub bulk n=1000000")
            f.wait_seq(last_seq(w, sid) + 300)
            w.call("send", session=sid, text="message en attente")
            busy = w.state(sid) == "working"
        ok = d.stop(sig)
        ctx.check(f"{name} : survenu en plein tour", busy)
        if sig == signal.SIGTERM:
            ctx.check(f"{name} en plein tour : le démon s'arrête dans le délai", ok)
            left = d.strays()
            ctx.check(f"{name} : aucun process laissé derrière", not left, left or "")
        d.start()
        with d.wire() as w:
            st = w.state(sid)
            if sig == signal.SIGKILL:
                limit = time.monotonic() + 30
                while f"echo: {RESUME}" not in said(w.events(sid)) and time.monotonic() < limit:
                    time.sleep(0.1)
                ctx.check(f"{name} : la session qui travaillait reprend seule",
                          f"echo: {RESUME}" in said(w.events(sid)), f"état au boot : {st}")
                w.wait_state(sid, "idle", timeout=30)
            # Par le contenu : un démon redémarré réattribue les numéros
            # d'events qu'il aurait perdus.
            evs = w.events(sid)
            lost = lost_events(list(f.seen.values()), evs)
            ctx.check(f"{name} : aucun event déjà vu par un client n'est perdu",
                      not lost and not holes(evs),
                      f"{len(f.seen)} vus, {len(lost)} perdus {lost[:2]}, trous {holes(evs)[:3]}")
            got = said(turn(w, sid, "#stub recall"))
            ctx.check(f"{name} : la session reprend avec son contexte natif",
                      "9176" in got, f"état au boot : {st} ; {got[:100]}")
            kept = any(e.get("text") == "message en attente" for e in w.events(sid))
            ctx.fact(f"{name} : message en file au moment de l'arrêt",
                     "remis à l'agent" if kept else "absent du journal")
            w.call("sleep_session", session=sid)
        f.cut()
