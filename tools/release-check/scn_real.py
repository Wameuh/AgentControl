"""Un agent réel (Claude) de bout en bout : la chaîne ACP pour de vrai.

Facturé, donc sur demande (`--real`) et minimal : petit modèle, quatre
échanges courts. L'agent garde le HOME de l'utilisateur, comme en
production — ses identifiants ne sont ni copiés ni déplacés — mais il
travaille sur le démon et dans le dossier du bac.
"""
from __future__ import annotations

import os
import pwd
import re
import shutil
import subprocess
import time
from pathlib import Path

from checks import Ctx
from fixtures import TurnFailed, said, turn

ASK = "Quel nombre t'ai-je demandé de retenir ? Réponds par le nombre seul."


def run(ctx: Ctx) -> None:
    if not ctx.options.get("real"):
        ctx.skip("agent réel (Claude)", "non demandé : ajouter --real (facturé)")
        return
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    claude = shutil.which("claude") or str(home / ".local/bin/claude")
    if not Path(claude).exists():
        ctx.skip("agent réel (Claude)", "CLI claude absent")
        return
    # Demandé avant, et au CLI lui-même : ensuite, « non connecté » voudrait
    # dire que le démon n'a pas transmis à l'agent de quoi s'identifier.
    if subprocess.run([claude, "auth", "status"], env={**os.environ, "HOME": str(home)},
                      stdin=subprocess.DEVNULL, capture_output=True, timeout=30).returncode:
        ctx.skip("agent réel (Claude)", "CLI claude non connecté (`claude auth login`)")
        return
    with ctx.sandbox("real") as box:
        inst = box.install("candidate", ctx.candidate)
        # Nom propre au bac : le motif d'orphelins de ce démon ne doit pas
        # pouvoir désigner les `acp-claude` de la machine.
        adapter = inst.dir / box.agent("acp-claude")
        shutil.copy2(inst.dir / "acp-claude", adapter)
        d = box.daemon("reel", inst)
        d.write_config(agents={"claude": {
            "name": "Claude", "command": [str(adapter)],
            "env": {"HOME": str(home), "ACPD_CLAUDE_BIN": claude}}})
        (d.work / "temoin.txt").write_text("Le mot de passe du jour est CAPUCINE\n")
        try:
            converse(ctx, d.start())
        except TurnFailed as e:
            if "rate_limit_error" not in str(e):
                raise
            # Le compte a épuisé son quota : rien à reprocher au candidat.
            ctx.skip("agent réel (Claude)", f"limite d'usage du compte atteinte — {e}")
        finally:
            # Seule trace laissée dans le HOME réel : la conversation de ce
            # dossier jetable (même encodage du chemin que le CLI).
            slug = re.sub(r"[^A-Za-z0-9]", "-", str(d.work))
            shutil.rmtree(home / ".claude/projects" / slug, ignore_errors=True)


def converse(ctx: Ctx, d) -> None:
    with d.wire() as w:
        sid = w.call("new_session", agent="claude", cwd=str(d.work), title="réel")["session"]
        w.wait_state(sid, "idle", timeout=120)
        models = w.call("session_catalogs", session=sid)["available_models"]
        small = next((m for m in models if "haiku" in m), None)
        if small:
            w.call("set_model", session=sid, model=small)
        ctx.fact("modèle de l'agent réel", small or "défaut du CLI")

        t0 = time.monotonic()
        turn(w, sid, "Retiens ce nombre : 4217. Réponds seulement : OK", timeout=180)
        ctx.fact("premier tour de l'agent réel", f"{time.monotonic() - t0:.0f} s")
        evs = turn(w, sid, "Lis temoin.txt dans le dossier courant avec ton outil de "
                           "lecture, puis réponds par son dernier mot, seul.", timeout=180)
        ctx.check("agent réel : outil exécuté et visible, réponse juste",
                  "CAPUCINE" in said(evs) and any(e["type"] == "tool_call" for e in evs),
                  said(evs)[:120])
        # L'adaptateur, et le CLI qu'il a lancé.
        n = len(d.strays(timeout=0))
        w.call("sleep_session", session=sid)
        w.wait_state(sid, "asleep")
        left = d.strays()
        ctx.check("agent réel : process libérés en veille, CLI compris", n > 1 and not left,
                  f"{n} → {len(left)}")
        got = said(turn(w, sid, ASK, timeout=180))
        ctx.check("agent réel : contexte retrouvé au réveil", "4217" in got, got[:120])
    ctx.check("agent réel : arrêt propre du démon", d.stop())
    d.start()
    with d.wire() as w:
        got = said(turn(w, sid, ASK, timeout=180))
        ctx.check("agent réel : contexte retrouvé après redémarrage du démon",
                  "4217" in got, got[:120])
        usage = w.call("session_info", session=sid)["meta"].get("consumption")
        ctx.fact("consommation de l'agent réel", usage)
