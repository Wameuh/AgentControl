"""Home de démon de taille production, et relevé comparable entre versions.

La taille compte : sous ~64 Kio par réponse aucun plafond de trame n'est
atteint, et tous les chemins de dégradation passeraient sans être pris.
"""
from __future__ import annotations

import time
from typing import Any

from sandbox import Daemon
from wire import RpcError, Wire

SESSIONS = 60
BULK = 10_000       # appels d'outil + messages de la grosse session
PRS = 300
BATCH = 12

COMPONENT = {
    "name": "temoin", "kind": "process", "command": ["/bin/sleep", "100000"], "autostart": True,
    "restart": "on-failure", "description": "Composant témoin",
    "params": {"note": "valeur libre"},
}


def new_idle(w: Wire, d: Daemon, title: str, **kw: Any) -> str:
    sid = w.call("new_session", agent="stub", cwd=str(d.work), title=title, **kw)["session"]
    w.wait_state(sid, "idle", timeout=60)
    return sid


class TurnFailed(RuntimeError):
    """L'agent a répondu par une erreur ; le message est le sien."""


def turn(w: Wire, sid: str, text: str, timeout: float = 60) -> list[dict]:
    """Un prompt et son tour complet ; rend les events produits."""
    after = w.call("events", session=sid, limit=1)["last_seq"]
    w.call("send", session=sid, text=text)

    def done() -> bool:
        evs = {e["type"]: e for e in w.events(sid, after)}
        if "error" in evs:
            raise TurnFailed(evs["error"]["message"])
        return {"user_message", "agent_text"} <= set(evs) and w.state(sid) == "idle"

    limit = time.monotonic() + timeout
    while not done():
        if time.monotonic() > limit:
            raise TimeoutError(f"{sid}: tour {text[:40]!r} inachevé")
        time.sleep(0.05)
    return w.events(sid, after)


def said(events: list[dict]) -> str:
    return "".join(e.get("text", "") for e in events if e["type"] == "agent_text")


def populate(d: Daemon, w: Wire) -> dict[str, str]:
    """Remplit un démon ; rend les sessions remarquables par rôle."""
    ids: list[str] = []
    for start in range(0, SESSIONS, BATCH):
        batch = [w.call("new_session", agent="stub", cwd=str(d.work),
                        title=f"Séance {i} — été",
                        group=f"groupe {i % 5}" if i % 2 else None)["session"]
                 for i in range(start, min(start + BATCH, SESSIONS))]
        for i, sid in enumerate(batch, start):
            w.wait_state(sid, "idle", timeout=60)
            turn(w, sid, f"bonjour numéro {i}")
        for sid in batch:
            w.call("sleep_session", session=sid)
        ids += batch
    big = new_idle(w, d, "Grosse session")
    turn(w, big, f"#stub bulk n={BULK} size=120", timeout=600)
    diff = new_idle(w, d, "Gros diff")
    turn(w, diff, "#stub diff kb=300", timeout=60)
    conf = new_idle(w, d, "Session configurée")
    turn(w, conf, "souviens-toi de la clé 4217")
    w.call("set_model", session=conf, model="stub-model-7")
    w.call("set_mode", session=conf, mode="accept-edits")
    w.call("rename_session", session=conf, title="Session renommée")
    seq = next(e["seq"] for e in w.events(conf) if e["type"] == "user_message")
    w.call("pin_message", session=conf, seq=seq)
    for i in range(PRS):
        w.call("pr_track", repo=f"example/projet-{i % 7}", pr=1000 + i, session=ids[i % len(ids)],
               title=f"PR témoin {i}", status="merged" if i % 3 else "closed",
               url=f"https://github.com/example/projet-{i % 7}/pull/{1000 + i}",
               note="fixture")
    w.call("component_upsert", name="temoin", spec=COMPONENT)
    return {"big": big, "diff": diff, "conf": conf, "plain": ids[0]}


STABLE = ("title", "agent", "cwd", "group", "model", "mode", "created_at",
          "native_session_id")


def snapshot(w: Wire) -> dict[str, Any]:
    """État durable, en forme indépendante de la version."""
    metas = {s["id"]: {k: s.get(k) for k in STABLE} for s in w.sessions()}
    prs = w.paged("pr_list_page", "prs") if knows(w, "pr_list_page") else _legacy_prs(w)
    comps = w.call("list_components")
    comps = comps if isinstance(comps, list) else comps["components"]
    return {
        "sessions": metas,
        "events": {sid: w.events(sid) for sid in metas},
        "pins": {sid: _pins(w, sid) for sid in metas},
        "prs": {f"{p['repo']}#{p['pr']}": (p.get("title"), p.get("status"), p.get("session"))
                for p in prs},
        "components": sorted(c["name"] for c in comps),
    }


def knows(w: Wire, req: str) -> bool:
    """Le démon connaît-il cette liste paginée ? Sinon ses clients se replient."""
    try:
        w.call(req, limit=1, offset=0)
        return True
    except RpcError as e:
        if "unknown variant" not in str(e):
            raise
        return False


def _legacy_prs(w: Wire) -> list[dict]:
    r = w.call("pr_list")
    return r if isinstance(r, list) else r["prs"]


def _pins(w: Wire, sid: str) -> list[int]:
    r = w.call("list_pinned", session=sid)
    return sorted(p["seq"] for p in (r if isinstance(r, list) else r["pinned"]))


def vocabulary(snap: dict[str, Any]) -> dict[str, set[str]]:
    """Types d'events et champs qu'une version sait produire, relevés sur
    ses propres journaux : ce qu'on peut exiger d'elle au retour arrière."""
    voc: dict[str, set[str]] = {}
    for evs in snap["events"].values():
        for e in evs:
            voc.setdefault(e["type"], set()).update(e)
    return voc


def lost_events(old: list[dict], new: list[dict],
                voc: dict[str, set[str]] | None = None) -> list[str]:
    """Events de `old` absents ou altérés dans `new`. Un champ AJOUTÉ n'est
    pas une perte. `voc` restreint aux types et champs connus du lecteur."""
    by_seq = {e["seq"]: e for e in new}
    out = []
    for e in old:
        if voc is not None:
            if e["type"] not in voc:
                continue
            e = {k: v for k, v in e.items() if k in voc[e["type"]]}
        n = by_seq.get(e["seq"])
        if n is None:
            out.append(f"seq {e['seq']} ({e['type']}) absent")
        elif any(n.get(k) != v for k, v in e.items()):
            keys = [k for k, v in e.items() if n.get(k) != v]
            out.append(f"seq {e['seq']} ({e['type']}) altéré : {keys}")
    return out
