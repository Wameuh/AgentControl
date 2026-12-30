"""Agent ACP factice (JSON-RPC NDJSON sur stdio) pour le contrôle de release.

Contrairement aux stubs de `client/tests/`, il PERSISTE sa conversation et
la rejoue sur `session/load` : veille, réveil et reprise après crash sont
donc exercés comme avec un agent réel. Il se pilote par le prompt :

    #stub bulk n=2000 size=80   n appels d'outil + n messages
    #stub diff kb=300           un appel d'outil portant un gros diff
    #stub wait s=3              travaille s secondes
    #stub hold                  ne rend la main que sur session/cancel
    #stub die                   meurt en plein tour, la première fois seulement :
                                le démon garde ce prompt et le rejoue à la reprise
    #stub recall                cite les prompts qu'il a en mémoire
    #stub sh <commande>         exécute une commande et rend sa sortie
    #stub child                 lance un process enfant sans fin, comme un serveur
                                MCP, et rend son pid

Sans directive il répond en écho, ou passe le prompt à `AC_STUB_HOOK`
(commande) dont la sortie devient sa réponse — sauf les lignes
`##tool {"title": …, "output": …}`, rendues comme appels d'outil.
`AC_STUB_MCP` y porte les serveurs MCP fournis à la session par le démon.

Env : AC_STUB_STATE (dossier d'état), AC_STUB_LINGER (survit à la mort du
démon, comme les adaptateurs npm : l'orphelin que le boot suivant nettoie).
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

STATE = Path(os.environ.get("AC_STUB_STATE", "/tmp/ac-stub"))
# Un devin réel en annonce ~1000 : avec un catalogue court, aucun plafond de
# trame ne serait jamais approché.
N_MODELS = 300
HOOK = os.environ.get("AC_STUB_HOOK")
MODES = ["normal", "accept-edits", "bypass"]

out_lock = threading.Lock()
cancelled = threading.Event()


def send(msg: dict) -> None:
    line = json.dumps({"jsonrpc": "2.0", **msg}, ensure_ascii=False)
    with out_lock:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()


class Session:
    def __init__(self, sid: str):
        self.id = sid
        self.path = STATE / f"{sid}.jsonl"
        self.conf = STATE / f"{sid}.conf"
        self.model, self.mode = "stub-model-0", MODES[0]
        if self.conf.exists():
            self.model, self.mode = json.loads(self.conf.read_text())
        self.calls = 0

    def save_conf(self) -> None:
        self.conf.write_text(json.dumps([self.model, self.mode]))

    def emit(self, update: dict, *, store: bool = True) -> None:
        if store:
            with self.path.open("a") as f:
                f.write(json.dumps(update, ensure_ascii=False) + "\n")
        send({"method": "session/update",
              "params": {"sessionId": self.id, "update": update}})

    def say(self, text: str) -> None:
        self.emit({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": text}})

    def tool(self, title: str, content: list[dict]) -> None:
        self.calls += 1
        self.emit({"sessionUpdate": "tool_call",
                   "toolCallId": f"c-{uuid.uuid4().hex[:12]}", "title": title,
                   "kind": "execute", "status": "completed", "content": content})

    def history(self) -> list[dict]:
        return [json.loads(l) for l in self.path.read_text().splitlines()]

    def options(self) -> list[dict]:
        return [{"id": "model", "name": "Model", "category": "model",
                 "type": "select", "currentValue": self.model,
                 "options": [{"value": f"stub-model-{i}", "name": f"Stub model {i}",
                              "description": f"Modèle factice {i} du catalogue de test"}
                             for i in range(N_MODELS)]}]

    def announce(self) -> dict:
        return {"sessionId": self.id,
                "modes": {"currentModeId": self.mode,
                          "availableModes": [{"id": m, "name": m} for m in MODES]},
                "models": {"currentModelId": self.model,
                           "availableModels": [
                               {"modelId": f"stub-model-{i}", "name": f"Stub model {i}"}
                               for i in range(N_MODELS)]},
                "configOptions": self.options()}


sessions: dict[str, Session] = {}


mcp_servers: list = []


def shell(cmd: str, stdin: str = "") -> str:
    # Session à part, comme les outils shell des vrais agents : un process
    # lancé ici n'est PAS dans le groupe de l'adaptateur.
    r = subprocess.run(["bash", "-c", cmd], input=stdin, text=True,
                       start_new_session=True,
                       env={**os.environ, "AC_STUB_MCP": json.dumps(mcp_servers)},
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return r.stdout + (f"\n[rc={r.returncode}]" if r.returncode else "")


def text_block(t: str) -> list[dict]:
    return [{"type": "content", "content": {"type": "text", "text": t}}]


def act(s: Session, prompt: str) -> str:
    """Joue un tour ; rend le stopReason."""
    line = next((l for l in prompt.splitlines() if l.startswith("#stub ")), "")
    verb, _, rest = line[6:].strip().partition(" ")
    arg = dict(kv.split("=", 1) for kv in rest.split() if "=" in kv) if verb != "sh" else {}
    if verb == "bulk":
        size = int(arg.get("size", 80))
        for i in range(int(arg.get("n", 100))):
            s.tool(f"step {i}", text_block(f"{i}:" + "x" * size))
            s.say(f"message {i}\n")
        s.say("bulk terminé")
    elif verb == "diff":
        kb = int(arg.get("kb", 100))
        old = "\n".join(f"ligne {i}" for i in range(kb * 40))
        s.tool("edit", [{"type": "diff", "path": "/tmp/gros.txt", "oldText": old,
                         "newText": old.replace("ligne", "LIGNE")}])
        s.say("diff terminé")
    elif verb == "wait":
        end = time.monotonic() + float(arg.get("s", 2))
        while time.monotonic() < end and not cancelled.is_set():
            time.sleep(0.05)
        s.say("attente terminée")
    elif verb == "hold":
        s.say("tour retenu")
        cancelled.wait()
    elif verb == "die":
        once = STATE / f"{s.id}.died"
        if not once.exists():
            once.touch()
            s.say("je meurs")
            os._exit(3)
        s.say("prompt rejoué")
    elif verb == "recall":
        seen = [u["content"]["text"] for u in s.history()
                if u.get("sessionUpdate") == "user_message_chunk"]
        s.say("mémoire: " + json.dumps(seen[:-1], ensure_ascii=False))
    elif verb == "sh":
        s.say(shell(rest))
    elif verb == "child":
        quiet = dict.fromkeys(("stdin", "stdout", "stderr"), subprocess.DEVNULL)
        s.say(str(subprocess.Popen(["sleep", "100000"], **quiet).pid))
    elif HOOK:
        said = []
        for l in shell(HOOK, prompt).splitlines():
            if l.startswith("##tool "):
                call = json.loads(l[7:])
                s.tool(call["title"], text_block(call["output"]))
            else:
                said.append(l)
        s.say("\n".join(said))
    else:
        s.say(f"echo: {prompt}")
    s.emit({"sessionUpdate": "usage_update", "used": 1000 + s.calls, "size": 200000},
           store=False)
    return "cancelled" if cancelled.is_set() else "end_turn"


def run_prompt(mid: object, s: Session, prompt: str) -> None:
    cancelled.clear()
    # Stocké mais pas renvoyé : comme un agent réel, l'écho du prompt ne
    # revient qu'au rejeu.
    with s.path.open("a") as f:
        f.write(json.dumps({"sessionUpdate": "user_message_chunk",
                            "content": {"type": "text", "text": prompt}}) + "\n")
    try:
        send({"id": mid, "result": {"stopReason": act(s, prompt)}})
    except Exception as e:  # noqa: BLE001 — rapporté au démon, pas avalé
        send({"id": mid, "error": {"code": -32000, "message": f"stub: {e}"}})


def handle(msg: dict) -> None:
    mid, method, p = msg.get("id"), msg.get("method"), msg.get("params") or {}
    if p.get("mcpServers"):
        mcp_servers[:] = p["mcpServers"]
    if method == "initialize":
        send({"id": mid, "result": {
            "protocolVersion": 1, "agentCapabilities": {"loadSession": True},
            "agentInfo": {"name": "ac-rel-stub", "version": "1"}}})
    elif method == "session/new":
        s = Session(f"stub-{uuid.uuid4().hex[:12]}")
        sessions[s.id] = s
        s.path.touch()
        s.save_conf()
        send({"id": mid, "result": s.announce()})
    elif method == "session/load":
        s = Session(p["sessionId"])
        if not s.path.exists():
            send({"id": mid, "error": {"code": -32002, "message": "Session not found"}})
            return
        sessions[s.id] = s
        for u in s.history():
            s.emit(u, store=False)
        send({"id": mid, "result": s.announce()})
    elif method == "session/prompt":
        text = "".join(b.get("text", "") for b in p.get("prompt", []))
        threading.Thread(target=run_prompt, args=(mid, sessions[p["sessionId"]], text),
                         daemon=True).start()
    elif method == "session/cancel":
        cancelled.set()
    elif method in ("session/set_model", "session/set_mode", "session/set_config_option"):
        s = sessions[p["sessionId"]]
        if method.endswith("mode"):
            s.mode = p["modeId"]
        elif method.endswith("model"):
            s.model = p["modelId"]
        elif p.get("configId") == "model":
            s.model = p["value"]
        s.save_conf()
        send({"id": mid, "result": {"configOptions": s.options()}})
    elif mid is not None and method:
        send({"id": mid, "error": {"code": -32601, "message": "Method not found"}})


def main() -> None:
    STATE.mkdir(parents=True, exist_ok=True)
    for line in sys.stdin:
        if line.strip():
            handle(json.loads(line))
    while os.environ.get("AC_STUB_LINGER"):
        time.sleep(60)


if __name__ == "__main__":
    main()
