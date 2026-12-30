"""Mise à jour en place depuis la release précédente, puis retour arrière.

La fixture est écrite par un VRAI démon de la version précédente, pas
fabriquée à la main : c'est son format qu'il faut savoir relire. Le retour
arrière compte autant, c'est le plan B d'une release ratée.
"""
from __future__ import annotations

import signal
import time
from typing import Any

from checks import Ctx
from fixtures import lost_events, populate, said, snapshot, turn, vocabulary
from sandbox import Daemon, Install
from wire import Wire


def compare(ctx: Ctx, when: str, old: dict[str, Any], new: dict[str, Any],
            base: dict[str, Any] | None = None) -> None:
    """`base` : relevé fait par la version qui RELIT, quand elle est plus
    ancienne. Ce qu'elle ne sait pas produire n'est pas exigé d'elle."""
    voc = vocabulary(base) if base else None
    lost = sorted(set(old["sessions"]) - set(new["sessions"]))
    ctx.check(f"{when} : toutes les sessions retrouvées", not lost,
              f"{len(old['sessions'])} sessions" + (f", perdues {lost[:5]}" if lost else ""))
    diff = [f"{sid}.{k}: {v!r} → {new['sessions'][sid].get(k)!r}"
            for sid, m in old["sessions"].items() if sid in new["sessions"]
            for k, v in m.items() if new["sessions"][sid].get(k) != v]
    ctx.check(f"{when} : métadonnées de session intactes", not diff,
              f"{len(diff)} écarts : {diff[:4]}" if diff else "")
    n = sum(map(len, old["events"].values()))
    bad = [f"{sid} {x}" for sid, evs in old["events"].items()
           for x in lost_events(evs, new["events"].get(sid, []), voc)]
    ctx.check(f"{when} : journaux relus à l'identique", not bad,
              f"{n} events" + (f", {len(bad)} perdus ou altérés : {bad[:4]}" if bad else ""))
    ctx.check(f"{when} : messages épinglés conservés", old["pins"] == new["pins"])
    miss = [k for k, v in old["prs"].items() if new["prs"].get(k) != v]
    ctx.check(f"{when} : registre PR conservé", not miss,
              f"{len(old['prs'])} PR" + (f", {len(miss)} écarts : "
              f"{[(k, old['prs'][k], new['prs'].get(k)) for k in miss[:3]]}" if miss else ""))
    gone = set((base or old)["components"]) - set(new["components"])
    ctx.check(f"{when} : composants conservés", not gone, f"perdus {gone}" if gone else "")


# Réglages par composant. Écrits à la main comme le documente INSTALL.md :
# quelques clés, le reste laissé aux valeurs par défaut de la version qui lit.
WRITTEN = {"backlog-orchestrator": {"enabled": False, "agent": "stub", "mode": "accept-edits",
                                    "max_workers": 3}}
# Changés depuis l'application une fois le candidat en place : c'est lui qui
# réécrit alors config.toml.
EDITED = {"backlog-orchestrator": {"max_workers": "4"}, "agents": {"codex": "codex-maison,acp"}}


def settings(w: Wire) -> dict[str, str]:
    """Réglages EFFECTIFS des composants internes, valeurs par défaut comprises."""
    comps = w.call("list_components")
    comps = comps if isinstance(comps, list) else comps["components"]
    return {f"{c['name']}.{k}": v for c in comps if c["kind"] == "internal"
            for k, v in (w.call("component_info", name=c["name"])["spec"].get("params") or {}).items()}


def ignored(now: dict[str, str], want: dict[str, dict]) -> list[str]:
    """Réglages de `want` qui n'ont pas la valeur demandée."""
    return [f"{c}.{k} = {now.get(f'{c}.{k}')!r}" for c, kv in want.items() for k, v in kv.items()
            if now.get(f"{c}.{k}") != str(v).lower()]


def same_settings(ctx: Ctx, old: dict[str, str], new: dict[str, str]) -> None:
    bad = ignored(new, WRITTEN)
    ctx.check("mise à jour : réglages écrits dans config.toml conservés", not bad, "; ".join(bad))
    # Personne n'a rien changé, et le serveur se comporte autrement : permis,
    # mais à annoncer dans les notes de version.
    moved = [f"{k} : {v!r} → {new.get(k)!r}" for k, v in sorted(old.items()) if new.get(k) != v]
    ctx.check("mise à jour : valeurs par défaut inchangées", not moved,
              f"{len(moved)} réglages : {'; '.join(moved)}" if moved else "", blocking=False)


def swap(d: Daemon, inst: Install) -> float:
    """Démarre `d` avec un autre binaire ; rend le temps de boot."""
    d.install = inst
    t0 = time.monotonic()
    d.start(timeout=120)
    return time.monotonic() - t0


def wakes_with_memory(ctx: Ctx, when: str, w: Wire, sid: str, needle: str,
                      resume: bool = False) -> None:
    """`resume` : v0.10.3 exige une reprise explicite après un restart, là
    où le candidat réveille la session au premier envoi."""
    if resume:
        w.call("resume_session", session=sid)
        w.wait_state(sid, "idle", timeout=60)
    got = said(turn(w, sid, "#stub recall"))
    ctx.check(f"{when} : une session réveillée garde son contexte natif",
              needle in got, got[:120])


def big_diff(w: Wire, sid: str) -> tuple[str, bool]:
    """Le gros diff EN ENTIER, et s'il est servi en blob plutôt qu'en ligne
    (l'event n'en porte alors que le début)."""
    ev = next(e for e in w.events(sid) if e.get("diff") or e.get("diff_blob"))
    if not ev.get("diff_blob"):
        return ev["diff"], False
    got, off, total = "", 0, 1
    while off < total:
        r = w.call("get_blob", session=sid, blob=ev["diff_blob"], offset=off, limit=32768)
        got, off, total = got + r["data"], off + r["size"], r["total"]
        if not r["size"]:
            break
    return got, True


def run(ctx: Ctx) -> None:
    with ctx.sandbox("upgrade") as box:
        old = box.install("previous", ctx.previous)
        new = box.install("candidate", ctx.candidate)
        d = box.daemon("prod", old, config={"backlog_orchestrator": WRITTEN["backlog-orchestrator"]})
        d.start()
        with d.wire(identity=None, timeout=120) as w:
            t0 = time.monotonic()
            ids = populate(d, w)
            before, conf = snapshot(w), settings(w)
            diff, _ = big_diff(w, ids["diff"])
            n = sum(map(len, before["events"].values()))
            ctx.fact("fixture", f"{len(before['sessions'])} sessions, {n} events, "
                                f"{len(before['prs'])} PR, produite en {time.monotonic() - t0:.0f} s")
            ctx.fact("plus grosse session", f"{len(before['events'][ids['big']])} events")
        ctx.check("arrêt propre de la version précédente", d.stop())

        ctx.fact("boot du candidat sur la fixture", f"{swap(d, new):.1f} s")
        # Relevé en forme historique (client sans niveau de protocole) : un
        # client à jour reçoit les gros diffs externalisés, pas l'original.
        with d.wire(identity=None, timeout=120) as w:
            compare(ctx, "mise à jour", before, snapshot(w))
            same_settings(ctx, conf, settings(w))
        with d.wire(timeout=120) as w:
            ctx.check("version du candidat active",
                      w.call("daemon_status")["version"] != ctx.previous_version)
            snapshot(w)  # tout relire comme un client à jour, pour les trames
            got, blob = big_diff(w, ids["diff"])
            ctx.check("gros diff historique servi à part, et relu en entier",
                      blob and got == diff, f"{len(got)} caractères relus, {len(diff)} attendus")
            wakes_with_memory(ctx, "mise à jour", w, ids["conf"], "4217")
            meta = next(s for s in w.sessions() if s["id"] == ids["conf"])
            ctx.check("mise à jour : modèle et mode choisis conservés au réveil",
                      (meta["model"], meta["mode"]) == ("stub-model-7", "accept-edits"),
                      f"{meta['model']}, {meta['mode']}")
            over = {k: v for k, v in w.frames.items() if v > 64 * 1024}
            ctx.check("aucune trame au-delà de 64 Kio pour un client à jour",
                      not over, over or f"max {max(w.frames.values())} o")
            # Laisse dans les journaux ce que seule la nouvelle version écrit.
            w.call("session_set_steps", session=ids["plain"],
                   steps=[{"name": "étape", "status": "in_progress"}])
            turn(w, ids["plain"], "écrit par le candidat")
            for name, params in EDITED.items():
                w.call("component_set_params", name=name, params=params)
        with d.wire(identity=None, timeout=120) as w:
            after = snapshot(w)
            kinds = {e["type"] for evs in after["events"].values() for e in evs}
            ctx.fact("types d'events en journal après mise à jour", ", ".join(sorted(kinds)))
        ctx.check("arrêt propre du candidat", d.stop())

        ctx.fact("boot de la version précédente au retour", f"{swap(d, old):.1f} s")
        with d.wire(identity=None, timeout=120) as w:
            ctx.check("retour arrière : ancienne version active",
                      w.call("daemon_status")["version"] == ctx.previous_version)
            back = snapshot(w)
            compare(ctx, "retour arrière", after, back, base=before)
            bad = ignored(settings(w), EDITED)
            ctx.check("retour arrière : réglages modifiés sous le candidat conservés",
                      not bad, "; ".join(bad))
            unseen = {e["type"] for evs in after["events"].values() for e in evs
                      } - set(vocabulary(before))
            ctx.fact("types d'events ignorés par l'ancienne version",
                     ", ".join(sorted(unseen)) or "aucun")
            turn_ok = [e for e in back["events"][ids["plain"]]
                       if e.get("text") == "écrit par le candidat"]
            ctx.check("retour arrière : échanges faits sous le candidat lisibles",
                      turn_ok)
            wakes_with_memory(ctx, "retour arrière", w, ids["plain"],
                              "écrit par le candidat", resume=True)
        d.stop(signal.SIGTERM)
