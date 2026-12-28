"""Interface web : la vraie SPA dans un vrai Chrome, contre un vrai démon.

Le déroulé est celui d'une mise à jour vécue par un utilisateur : un onglet
de l'ancienne version reste ouvert pendant que le démon change, un onglet
neuf prend la suite, puis le démon revient en arrière sous cet onglet. Les
deux croisements SPA / démon s'y produisent naturellement, et les replis
du client sont RELEVÉS sur le fil, pas supposés.
"""
from __future__ import annotations

import glob
import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

from checks import Ctx
from fixtures import BULK, populate
from sandbox import HERE, MARK, Daemon, Sandbox
from wire import MAX_FRAME

CLIENT = HERE.parent.parent / "client"


def chrome() -> str | None:
    cache = str(Path.home() / ".cache/puppeteer/chrome*/*/*/chrome*")
    found = [p for p in sorted(glob.glob(cache), reverse=True)
             if os.path.basename(p) in ("chrome", "chrome-headless-shell")]
    return (os.environ.get("CHROMIUM") or shutil.which("chromium")
            or shutil.which("google-chrome") or (found[0] if found else None))


class Probe:
    """Dialogue avec web_probe.mjs : `probe("click", tab=…, sel=…)`."""

    def __init__(self, box: Sandbox):
        # L'environnement du lanceur : `node` est souvent un raccourci (mise,
        # volta…) qui a besoin du vrai HOME. La marque suffit à tout fermer.
        self.p = subprocess.Popen(
            ["node", str(HERE / "web_probe.mjs"), str(CLIENT), chrome()],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            env={**os.environ, MARK: box.run_id})

    def __call__(self, op: str, **kw: Any) -> Any:
        self.p.stdin.write(json.dumps({"op": op, **kw}) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError("sonde navigateur morte")
        r = json.loads(line)
        if not r["ok"]:
            raise RuntimeError(f"{op}: {r['error']}")
        return r["value"]

    def __enter__(self) -> "Probe":
        return self

    def __exit__(self, failed: type | None, *_: object) -> None:
        self.p.stdin.close()
        if failed:
            # Au milieu d'une opération il ne lirait pas la fin de l'entrée ;
            # sur SIGTERM il ferme d'abord son navigateur.
            self.p.terminate()
        try:
            self.p.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.p.kill()


def swap(d: Daemon, inst) -> None:
    d.stop()
    d.install = inst
    d.start(timeout=120)


def reconnect(p: Probe, tab: str, d: Daemon) -> None:
    """Le jeton change à chaque boot : l'onglet doit le redemander."""
    p("token", tab=tab, token=d.web_token)


def choose(p: Probe, tab: str, title: str) -> None:
    p("text", tab=tab, sel="#session-list", text=title)
    p("click", tab=tab, sel=".sess", text=title)


def talk(ctx: Ctx, p: Probe, tab: str, name: str) -> None:
    """Ouvre la grosse session, lit sa fin, et y tient un échange."""
    choose(p, tab, "Grosse session")
    r = p("text", tab=tab, sel="#events", text="bulk terminé")
    ctx.check(f"{name} : session ouverte, historique affiché", r["found"], r["seen"][-120:].strip())
    p("send", tab=tab, text=f"bonjour, {tab}")
    r = p("text", tab=tab, sel="#events", text=f"echo: bonjour, {tab}", timeout=45000)
    ctx.check(f"{name} : message envoyé, réponse affichée", r["found"],
              "" if r["found"] else r["seen"][-200:].strip())


def run(ctx: Ctx) -> None:
    if not (chrome() and shutil.which("node") and (CLIENT / "node_modules/puppeteer-core").exists()):
        ctx.skip("interface web", "Chrome, node ou client/node_modules absent")
        return
    prev = f"v{ctx.previous_version}"
    with ctx.sandbox("web") as box, Probe(box) as p:
        old = box.install("previous", ctx.previous)
        new = box.install("candidate", ctx.candidate)
        d = box.daemon("prod", old, web=True).start()
        (d.work / "temoin.txt").write_text("contenu témoin 4217\n")
        with d.wire(identity=None, timeout=120) as w:
            populate(d, w)

        p("open", tab="ancien", url=d.web_url)
        talk(ctx, p, "ancien", f"SPA {prev} ↔ démon {prev} (référence)")
        p("net", tab="ancien")  # le relevé repart de zéro
        swap(d, new)
        reconnect(p, "ancien", d)
        # Un second échange, distinct du premier, sur le démon mis à jour.
        name = f"onglet {prev} resté ouvert ↔ démon candidat"
        p("send", tab="ancien", text="toujours là ?")
        r = p("text", tab="ancien", sel="#events", text="echo: toujours là ?", timeout=45000)
        if ctx.legacy and not r["found"]:
            # Défaut de l'ancien client à tout redémarrage du démon, corrigé
            # par #608 : reconnecté par sa sonde et non par son minuteur, il
            # ne se réabonne pas. Un clic sur la session y remédie.
            ctx.fact(f"onglet {prev} resté ouvert", "figé jusqu'à un clic sur la session")
            choose(p, "ancien", "Grosse session")
            r = p("text", tab="ancien", sel="#events", text="echo: toujours là ?", timeout=20000)
        ctx.check(f"{name} : se reconnecte et converse", r["found"], r["seen"][-120:].strip(),
                  surface=1)
        clean(ctx, p, "ancien", name, surface=1, stale=True)

        p("open", tab="neuf", url=d.web_url)
        fresh_tab(ctx, p, d)

        swap(d, old)
        reconnect(p, "neuf", d)
        name = f"SPA candidate ↔ démon {prev}"
        choose(p, "neuf", "Session renommée")
        r = p("text", tab="neuf", sel="#events", text="4217")
        ctx.check(f"{name} : liste et historique affichés", r["found"], r["seen"][-120:].strip(),
                  surface=1)
        p("send", tab="neuf", text="retour arrière")
        r = p("text", tab="neuf", sel="#events", text="echo: retour arrière", timeout=45000)
        ctx.check(f"{name} : message envoyé, réponse affichée", r["found"],
                  "" if r["found"] else r["seen"][-200:].strip(), surface=1)
        net = clean(ctx, p, "neuf", name, surface=1, newer=True)
        used = f"{name} : replis de protocole réellement empruntés"
        if ctx.legacy or net["unknown"]:
            # Sans refus constaté, ce croisement n'aurait rien prouvé.
            ctx.check(used, net["unknown"], net["unknown"], surface=1)
        else:
            ctx.skip(used, "aucun : les deux versions parlent le même protocole", surface=1,
                     blocking=False)
        p("shot", tab="neuf", path=str(box.logs / "neuf.png"))


def fresh_tab(ctx: Ctx, p: Probe, d: Daemon) -> None:
    name = "SPA candidate ↔ démon candidat"
    r = p("text", tab="neuf", sel="#session-list", text="Session renommée")
    ctx.check(f"{name} : sessions d'avant la mise à jour listées", r["found"],
              f"{p('count', tab='neuf', sel='.sess')} lignes")
    talk(ctx, p, "neuf", name)
    goal = f"message {BULK - 400}"
    r = p("scrollUp", tab="neuf", sel="#events", until=goal)
    ctx.check(f"{name} : remontée dans l'historique", r["found"] and r["steps"] > 0,
              f"« {goal} » {'atteint' if r['found'] else 'jamais atteint'} en {r['steps']} crans")
    p("click", tab="neuf", sel="#btn-files")
    p("text", tab="neuf", sel="#file-panel", text="temoin.txt")
    p("click", tab="neuf", sel="#file-panel *", text="temoin.txt")
    r = p("text", tab="neuf", sel="#file-viewer", text="contenu témoin 4217")
    ctx.check(f"{name} : fichier du workspace ouvert", r["found"], r["seen"].strip()[-80:])

    d.stop()
    d.start()
    reconnect(p, "neuf", d)
    p("send", tab="neuf", text="après redémarrage")
    r = p("text", tab="neuf", sel="#events", text="echo: après redémarrage", timeout=45000)
    ctx.check(f"{name} : l'onglet survit à un redémarrage du démon", r["found"],
              r["seen"][-120:].strip())
    net = clean(ctx, p, "neuf", name)
    ctx.check(f"{name} : flux compressé, trames sous 64 Kio",
              "permessage-deflate" in net["ext"] and net["maxFrame"] <= MAX_FRAME,
              f"{net['ext']}, {net['maxFrame']} o max")


def clean(ctx: Ctx, p: Probe, tab: str, name: str, surface: int | None = None,
          stale: bool = False, newer: bool = False) -> dict:
    """Relevé de l'onglet depuis le précédent.

    `stale` : onglet plus vieux que le démon, qui sert l'interface et la croit
    donc de son âge. Ce qu'il lui refuse revient en rechargeant la page : à
    annoncer, pas bloquant. `newer` : onglet plus récent que le démon ; une
    requête que celui-ci ne connaît pas y est un repli prévu, pas un refus."""
    net = p("net", tab=tab)
    refused = net["refused"] if newer else {**net["unknown"], **net["refused"]}
    ctx.check(f"{name} : aucune erreur JavaScript", not net["errors"], net["errors"][:2] or "",
              surface=surface)
    ctx.check(f"{name} : aucune requête refusée par le démon", not refused,
              refused or "", surface=surface, blocking=not stale)
    return net
