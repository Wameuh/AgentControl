#!/usr/bin/env python3
"""Faux `claude` pour les tests acp-claude : lit du NDJSON sur stdin,
répond aux control_request, et exécute les tours scriptés du fichier
scénario (JSON dans FAKE_SCENARIO).

Scénario :
{
  "init": {control initialize response},
  "turns": [[evt, ...], ...],        # un script par message user
  "on_interrupt": [evt, ...],       # émis sur control interrupt
}
Événements spéciaux : {"_sleep": s}, {"_perm_wait": rid},
{"_merge_user": true} (un message user arrivé pendant le tour est
fusionné : son uuid rejoint ceux du tour, comme un steer claude).

Corrélation : chaque ligne user porte un `uuid` (posé par
l'adaptateur) ; le `result` d'un tour échoie les uuid des messages
qu'il a consommés (comme le vrai CLI). `"uuid_mode"` dans le
scénario : "full" (défaut — `user_message_uuids` + singulier, CLI
≥ 2.1.259), "single" (singulier seul — CLI intermédiaire, ne porte
que le DERNIER message fusionné), "off" (aucun champ — repli FIFO ;
`"uuid_echo": false` équivaut à "off").
"""
import json
import os
import sys
import time

scenario = json.load(open(os.environ["FAKE_SCENARIO"]))
_pidfile = os.environ.get("FAKE_PIDFILE")
if _pidfile:
    open(_pidfile, "w").write(str(os.getpid()))
turns = list(scenario.get("turns", []))
default_turn = scenario.get("default_turn", [])
on_interrupt = scenario.get("on_interrupt", [])
pending_users = []
# Uuids des messages user consommés par le tour courant — échoie
# dans le prochain result (puis remis à zéro : un tour sans result
# laisse son uuid orphelin, comme le vrai bug).
uuid_mode = scenario.get("uuid_mode") or (
    "off" if scenario.get("uuid_echo") is False else "full"
)
turn_uuids = []
# File de réponses `mcp_status` : une entrée consommée par appel, la
# dernière se répète — permet de scripter pending → connected (#530).
# Absente/vide → `{}` (fail-open, comme un vieux CLI sans le sous-type).
_mcp_status = list(scenario.get("mcp_status") or [])
# État session factice : effortLevel posé par apply_flag_settings,
# relu par get_settings (comme le vrai claude).
_state = {"effortLevel": None}
_dump = os.environ.get("FAKE_DUMP")


def dump(obj):
    if _dump:
        with open(_dump, "a") as f:
            f.write(json.dumps(obj) + "\n")


# Spawn : argv + env reçus — les tests vérifient ce que l'adaptateur
# injecte dans le process claude (ex. DISABLE_AUTO_COMPACT, #525).
# Env FILTERÉ : l'environnement du harnais peut contenir des secrets
# (GH_TOKEN, ANTHROPIC_API_KEY…) qui ne doivent pas finir dans un dump
# de test ni dans un message d'échec.
_KEEP_ENV = ("DISABLE_AUTO_COMPACT", "DISABLE_COMPACT", "ACPD_AUTO_COMPACT")
dump({
    "argv": sys.argv[1:],
    "env": {k: os.environ[k] for k in _KEEP_ENV if k in os.environ},
})


def emit(evt):
    if "_sleep" in evt:
        time.sleep(evt["_sleep"])
        return
    if "_perm_wait" in evt:
        return
    if "_wait_file" in evt:
        # Bloque le script jusqu'à ce qu'un fichier témoin existe —
        # le test pilote la suite du tour de façon déterministe
        # (fenêtre d'observation sans sleep).
        path = evt["_wait_file"]
        deadline = time.time() + evt.get("_wait_timeout", 15)
        while not os.path.exists(path):
            if time.time() > deadline:
                break
            time.sleep(0.02)
        return
    if "_exit" in evt:
        # Mort brutale du backend (crash / kill -9) : stdout se ferme
        # sans result — l'adaptateur doit la signaler (#518).
        sys.stdout.flush()
        os._exit(evt.get("_exit", 1))
    # Comme le vrai CLI : la première frame de réponse du tour porte
    # les uuid des messages user consommés — ici on stampe TOUTES les
    # frames assistant/stream_event du tour (sur-ensemble sans
    # conséquence pour l'adaptateur, qui relit la même valeur).
    if (
        uuid_mode != "off"
        and turn_uuids
        and evt.get("type") in ("assistant", "stream_event")
        and "user_message_uuids" not in evt
        and "user_message_uuid" not in evt
    ):
        if uuid_mode == "single":
            evt = dict(evt, user_message_uuid=turn_uuids[-1])
        else:
            evt = dict(
                evt,
                user_message_uuid=turn_uuids[-1],
                user_message_uuids=list(turn_uuids),
            )
    if evt.get("type") == "result":
        if (
            uuid_mode != "off"
            and turn_uuids
            and "user_message_uuids" not in evt
            and "user_message_uuid" not in evt
        ):
            if uuid_mode == "single":
                evt = dict(evt, user_message_uuid=turn_uuids[-1])
            else:
                evt = dict(
                    evt,
                    user_message_uuid=turn_uuids[-1],
                    user_message_uuids=list(turn_uuids),
                )
        turn_uuids.clear()
    sys.stdout.write(json.dumps(evt) + "\n")
    sys.stdout.flush()


def ctrl_response(rid, response):
    sys.stdout.write(
        json.dumps(
            {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": rid,
                    "response": response,
                },
            }
        )
        + "\n"
    )
    sys.stdout.flush()


def run_turn():
    script = turns.pop(0) if turns else default_turn
    for evt in script:
        if "_perm_wait" in evt:
            # Bloque jusqu'à la control_response du control_request
            # can_use_tool émis juste avant. Les messages user reçus
            # pendant l'attente sont mis en file (comme claude les
            # queue en queued_turns) — jamais perdus.
            target = evt["_perm_wait"]
            for line in sys.stdin:
                try:
                    m = json.loads(line)
                except Exception:
                    continue
                if m.get("type") == "control_response":
                    r = m.get("response", {})
                    if r.get("request_id") == target:
                        break
                elif m.get("type") == "user":
                    pending_users.append(line)
            continue
        if "_merge_user" in evt:
            # Un message user arrivé pendant le tour est fusionné :
            # on consomme sa ligne ICI (son uuid rejoint ceux du
            # tour) au lieu de déclencher un tour séparé — comme le
            # steer que claude queue dans le tour courant.
            for line in sys.stdin:
                try:
                    m = json.loads(line)
                except Exception:
                    continue
                if m.get("type") == "user":
                    u = m.get("uuid")
                    if isinstance(u, str) and u:
                        turn_uuids.append(u)
                    break
            continue
        emit(evt)


def input_lines():
    while True:
        if pending_users:
            yield pending_users.pop(0)
        else:
            l = sys.stdin.readline()
            if not l:
                return
            yield l


for line in input_lines():
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    t = msg.get("type")
    if t == "control_request":
        rid = msg.get("request_id")
        req = msg.get("request", {})
        sub = req.get("subtype")
        if sub == "initialize":
            if scenario.get("init_error"):
                sys.stdout.write(
                    json.dumps(
                        {
                            "type": "control_response",
                            "response": {
                                "subtype": "error",
                                "request_id": rid,
                                "error": "init failed",
                            },
                        }
                    )
                    + "\n"
                )
                sys.stdout.flush()
            else:
                ctrl_response(rid, scenario.get("init", {}))
        elif sub == "interrupt":
            for evt in on_interrupt:
                emit(evt)
            ctrl_response(rid, {})
        elif sub == "apply_flag_settings":
            settings = req.get("settings") or {}
            dump({"apply_flag_settings": settings})
            if scenario.get("effort_reject"):
                sys.stdout.write(
                    json.dumps(
                        {
                            "type": "control_response",
                            "response": {
                                "subtype": "error",
                                "request_id": rid,
                                "error": "effort rejected",
                            },
                        }
                    )
                    + "\n"
                )
                sys.stdout.flush()
            else:
                lvl = settings.get("effortLevel")
                if isinstance(lvl, str):
                    _state["effortLevel"] = lvl
                ctrl_response(rid, {})
        elif sub == "get_settings":
            eff = _state["effortLevel"]
            if eff is None:
                eff = scenario.get("default_effort")
            resp = {"applied": {"effort": eff}} if eff else {}
            ctrl_response(rid, resp)
        elif sub == "mcp_status":
            dump({"ctrl": "mcp_status"})
            resp = _mcp_status.pop(0) if len(_mcp_status) > 1 else (_mcp_status[0] if _mcp_status else {})
            if isinstance(resp, dict) and "_exit" in resp:
                # Mort brutale pendant l'attente MCP (#530 review).
                sys.stdout.flush()
                os._exit(resp["_exit"])
            ctrl_response(rid, resp)
        elif sub in (
            "set_permission_mode",
            "set_model",
            "set_max_thinking_tokens",
        ):
            ctrl_response(rid, {})
        else:
            sys.stdout.write(
                json.dumps(
                    {
                        "type": "control_response",
                        "response": {
                            "subtype": "error",
                            "request_id": rid,
                            "error": f"unsupported: {sub}",
                        },
                    }
                )
                + "\n"
            )
            sys.stdout.flush()
    elif t == "user":
        dump({"recv": "user"})
        # Le message ouvre un tour : ses uuid repartent de zéro —
        # un éventuel uuid non soldé du tour précédent reste orphelin.
        u = msg.get("uuid")
        turn_uuids.clear()
        if isinstance(u, str) and u:
            turn_uuids.append(u)
        run_turn()
    # control_response / autre : ignoré
