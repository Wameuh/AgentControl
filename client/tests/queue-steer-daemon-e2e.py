#!/usr/bin/env python3
"""E2E démon queue_steer — vérifie steer_queued de bout en bout avec un
vrai démon et un agent ACP stub (pas de navigateur requis).

Scénarios couverts :
  1. steer accepté  → entrée sortie de file, user_message steer + event
     système « promu » au journal, file vide.
  2. refus rapide   → « requeued », entrée remise à sa position, event
     « steer refusé — message remis en file », pas de doublon au drain.
  3. retenue compact → « held »/« compact », file inchangée ; le message
     en file est ensuite livré par le drain à la fin du compact.
  4. index périmé   → « gone » sur file vide.
  5. entrée peer    → queue_steer fonctionne sans émettre de
     user_message (le peer_message existe déjà).
  6. #461           → /compact jamais steer-injecté pendant un tour :
     en file + sysline compact_deferred, queue_steer → held/busy sans
     mutation ; refus textuel de démarrage → compact_done soldé
     immédiatement (reason « command rejected »), sans timeout
     fantôme ni relance « continue your task ».

Usage : cargo build --release -p agentcontrol-daemon &&
        python3 client/tests/queue-steer-daemon-e2e.py
Env   : AC_DAEMON (défaut target/release/agentcontrol-daemon),
        AC_STUB   (défaut /tmp/acp-steer-stub.py — auto-généré si absent).
"""
import json, os, socket, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DAEMON = os.environ.get("AC_DAEMON", os.path.join(ROOT, "target/release/agentcontrol-daemon"))
STUB = os.environ.get("AC_STUB", "/tmp/acp-steer-stub.py")
MODE = "/tmp/acp-stub-mode"
REL = "/tmp/acp-stub-rel"
SAY = "/tmp/acp-stub-say"
PROMPTS = "/tmp/acp-stub-prompts"

STUB_SRC = '''#!/usr/bin/env python3
import sys, json, os, time, threading
MODE = "%s"; REL = "%s"; SAY = "%s"; PROMPTS = "%s"
held = []
out_lock = threading.Lock()
def send(v):
    with out_lock:
        sys.stdout.write(json.dumps(v) + "\\n"); sys.stdout.flush()
def mode():
    try: return open(MODE).read().strip()
    except OSError: return "hold"
def chunk(sid, text):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text}}}})
def handle(msg):
    mid, m = msg.get("id"), msg.get("method")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": False},
            "agentInfo": {"name": "steer-stub", "version": "1.0"}}})
    elif m in ("session/new", "session/load"):
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "native-1"}})
    elif m == "session/prompt":
        params = msg.get("params", {})
        text = "".join(b.get("text", "") for b in params.get("prompt", []))
        try:
            with open(PROMPTS, "a") as f: f.write(text[:60] + "\\n")
        except OSError: pass
        md = mode()
        if md == "accept":
            chunk(params.get("sessionId", ""), "[ok] " + text[:40])
            send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
        elif md == "refuse":
            send({"jsonrpc": "2.0", "id": mid, "error": {
                "code": -32000, "message": "steer refused"}})
        else:
            held.append((mid, params.get("sessionId", "")))
    elif m == "session/cancel":
        for h, s in held[:]:
            send({"jsonrpc": "2.0", "id": h, "result": {"stopReason": "cancelled"}})
            held.remove((h, s))
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
def watcher():
    while True:
        # Release unitaire : UN prompt, puis le fichier est consommé —
        # chaque release() du driver ne termine qu'un seul tour.
        if os.path.exists(REL) and held:
            try: os.remove(REL)
            except OSError: pass
            h, s = held.pop(0)
            chunk(s, "turn done")
            if mode() == "holderr":
                send({"jsonrpc": "2.0", "id": h, "error": {
                    "code": -32000, "message": "steer refused"}})
            else:
                send({"jsonrpc": "2.0", "id": h,
                      "result": {"stopReason": "end_turn"}})
        # SAY n'est consommé que s'il porte du contenu — une lecture en
        # vol pendant l'écriture ne doit pas avaler un message vide.
        if os.path.exists(SAY):
            try: txt = open(SAY).read().strip()
            except OSError: txt = ""
            if txt:
                chunk("native-1", txt)
                try: os.remove(SAY)
                except OSError: pass
        time.sleep(0.05)
threading.Thread(target=watcher, daemon=True).start()
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    try: handle(json.loads(line))
    except Exception: pass
''' % (MODE, REL, SAY, PROMPTS)

PASS = 0
FAIL = 0

def check(name, ok, extra=""):
    global PASS, FAIL
    if ok:
        PASS += 1
        print("PASS", name)
    else:
        FAIL += 1
        print("FAIL", name, extra)

def set_mode(m):
    with open(MODE, "w") as f:
        f.write(m)

def release():
    open(REL, "w").close()

def clear_release():
    try:
        os.remove(REL)
    except OSError:
        pass

def prompts_count(txt):
    """Nombre de prompts `txt` réellement livrés à l'agent (journal stub)."""
    try:
        with open(PROMPTS) as f:
            return sum(1 for line in f.read().splitlines() if line.strip() == txt)
    except OSError:
        return 0

def say(txt):
    # Écriture atomique : le watcher du stub ne voit que le contenu
    # complet, jamais un fichier vide en cours d'écriture.
    with open(SAY + ".tmp", "w") as f:
        f.write(txt)
    os.replace(SAY + ".tmp", SAY)


class Conn:
    """Ligne JSON par ligne sur le socket TCP du démon — démux par id,
    les pushes (subscribe) sont collectés à part."""
    def __init__(self, port, home):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=30)
        self.f = self.sock.makefile("rwb")
        # B1 : le port TCP exige `auth` en première ligne — daemon.token
        # vit à la racine du démon (0600). FileNotFoundError = démon pas
        # encore prêt → la boucle d'appel retente.
        token = open(os.path.join(home, "daemon.token")).read().strip()
        self.f.write((json.dumps({"id": 0, "req": "auth", "token": token}) + "\n").encode())
        self.f.flush()
        line = self.f.readline()
        if not line:
            raise OSError("conn fermée avant la réponse auth")
        resp = json.loads(line)
        assert resp.get("ok"), f"tcp auth refusée: {resp}"
        self.n = 0
        self.lock = threading.Lock()
        self.pending = {}
        self.pushes = []
        self.running = True
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        while self.running:
            line = self.f.readline()
            if not line:
                break
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if "id" in msg and msg["id"] in self.pending:
                self.pending.pop(msg["id"]).append(msg)
            else:
                self.pushes.append(msg)

    def rpc(self, req, timeout=15, **params):
        with self.lock:
            self.n += 1
            rid = self.n
            ev = []
            self.pending[rid] = ev
        self.f.write((json.dumps({"id": rid, "req": req, **params}) + "\n").encode())
        self.f.flush()
        t0 = time.time()
        while time.time() - t0 < timeout:
            if ev:
                return ev[0]
            time.sleep(0.02)
        raise TimeoutError(f"rpc {req} timeout")

    def result(self, req, **params):
        r = self.rpc(req, **params)
        if not r.get("ok"):
            raise RuntimeError(f"{req} failed: {r}")
        return r["result"]


def wait_for(fn, timeout=15, step=0.1):
    t0 = time.time()
    while time.time() - t0 < timeout:
        v = fn()
        if v:
            return v
        time.sleep(step)
    return fn()


def main():
    if not os.path.exists(DAEMON):
        print(f"daemon introuvable: {DAEMON} — cargo build --release -p agentcontrol-daemon")
        sys.exit(2)
    os.makedirs(os.path.dirname(STUB) or "/tmp", exist_ok=True)
    if not os.path.exists(STUB):
        with open(STUB, "w") as f:
            f.write(STUB_SRC)
        os.chmod(STUB, 0o755)
    set_mode("hold")
    clear_release()
    for stale in (SAY, PROMPTS):
        try:
            os.remove(stale)
        except OSError:
            pass

    home = tempfile.mkdtemp(prefix="ac-steer-home-")
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    with open(os.path.join(home, "config.toml"), "w") as f:
        f.write(
            'bind_tcp = "127.0.0.1:%d"\n'
            "auto_resume = false\n\n"
            "[a2a]\n"
            "enabled = true\n\n"
            "[agents.stub]\n"
            'name = "Stub"\n'
            'command = ["python3", "%s"]\n' % (port, STUB)
        )

    env = dict(os.environ, AGENTCONTROL_HOME=home)
    daemon = subprocess.Popen([DAEMON], env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.STDOUT)
    try:
        # Attente du listener
        t0 = time.time()
        while time.time() - t0 < 15:
            try:
                c = Conn(port, home)
                break
            except OSError:
                if daemon.poll() is not None:
                    print("le démon est mort au démarrage")
                    sys.exit(2)
                time.sleep(0.1)
        else:
            print("listener introuvable après 15 s")
            sys.exit(2)

        sid = c.result("new_session", agent="stub", cwd="/tmp", title="steer-e2e")["session"]
        # Le spawn est async : attendre le handshake complet (idle).
        ok = wait_for(lambda: c.result("session_info", session=sid)
                      .get("meta", {}).get("state") == "idle", 20)
        check("session prête (idle après spawn)", ok,
              c.result("session_info", session=sid).get("meta", {}).get("state"))

        # --- 1. Steer accepté -------------------------------------------------
        c.result("send", session=sid, text="first")        # tour retenu (busy)
        time.sleep(0.4)
        c.result("send", session=sid, text="second")       # en file
        q = c.result("queue_list", session=sid)["queue"]
        check("second en file", q == ["second"], str(q))

        set_mode("accept")
        r = c.result("queue_steer", session=sid, index=0)
        check("steer accepté → delivered=steer", r["delivered"] == "steer", str(r))
        check("steer : file renvoyée vide", r.get("queue") == [], str(r))

        evs = c.result("events", session=sid, limit=50)["events"]
        um = [e for e in evs if e["type"] == "user_message" and e.get("text") == "second"]
        sy = [e for e in evs if e["type"] == "system"]
        check("user_message steer=true « second » au journal",
              len(um) == 1 and um[0].get("steer") is True, str(um))
        check("event « promoted to steer » au journal",
              any("promoted to steer" in (e.get("text") or "") for e in sy),
              str([e.get("text") for e in sy]))
        check("« second » absent de queue_list",
              c.result("queue_list", session=sid)["queue"] == [])

        # --- 2. Refus rapide → requeue ---------------------------------------
        c.result("send", session=sid, text="third")        # en file (busy)
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"] == ["third"], 5)
        check("third en file", q)
        set_mode("refuse")
        r = c.result("queue_steer", session=sid, index=0)
        check("refus rapide → delivered=requeued", r["delivered"] == "requeued", str(r))
        check("requeued : entrée remise en file", r.get("queue") == ["third"], str(r))
        time.sleep(0.3)
        evs = c.result("events", session=sid, limit=50)["events"]
        check("event « steer refused — put back in queue »",
              any(e["type"] == "system" and "put back in queue" in (e.get("text") or "")
                  for e in evs),
              str([e.get("text") for e in evs if e["type"] == "system"]))

        # --- 2b. Régression #461 : /compact jamais steer-injecté -----------
        # Pendant un tour occupé, un /compact n'est plus steer-injecté :
        # il part en file (sysline dédiée compact_deferred) et queue_steer
        # répond held/busy SANS mutation — file strictement inchangée,
        # rien n'atteint l'agent (le refus textuel de l'agent rendait la
        # retenue fantôme jusqu'au timeout avant ce fix).
        n_cpt = prompts_count("/compact")
        c.result("send", session=sid, text="/compact")
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"]
                     == ["third", "/compact"], 5)
        check("/compact en file derrière third", q,
              str(c.result("queue_list", session=sid)["queue"]))
        evs = c.result("events", session=sid, limit=100)["events"]
        check("sysline « compact requested — queued for end of turn »",
              any(e["type"] == "system" and e.get("code") == "compact_deferred"
                  for e in evs),
              str([e.get("code") for e in evs if e["type"] == "system"]))
        r = c.result("queue_steer", session=sid, index=1)
        check("/compact steer → held/busy", r["delivered"] == "held"
              and r.get("reason") == "busy", str(r))
        check("held/busy : file inchangée", r.get("queue") == ["third", "/compact"],
              str(r))
        time.sleep(0.3)
        check("/compact jamais injecté à l'agent",
              prompts_count("/compact") == n_cpt,
              f"prompts={prompts_count('/compact')} attendu={n_cpt}")
        # Purge la file pour la suite — le tour « first » tourne encore.
        c.result("queue_drop", session=sid, index=1)
        c.result("queue_drop", session=sid, index=0)
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"] == [], 5)
        check("file purgée avant la phase rejet", q,
              str(c.result("queue_list", session=sid)["queue"]))

        # --- 2c. Refus textuel de démarrage → retenue soldée immédiatement -
        # send+steer d'un /compact pendant le tour : en file (compact_
        # deferred), livré par le drain en fin de tour avec armement au
        # drain. L'agent répond « Cannot compact while the agent is
        # working. » en TEXTE — le RPC reste Ok. La retenue doit être
        # soldée aussitôt (reason « command rejected »), jamais après le
        # timeout, et sans relance « continue your task ».
        set_mode("hold")
        n_cpt = prompts_count("/compact")
        c.result("send", session=sid, text="/compact", steer=True)
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"]
                     == ["/compact"], 5)
        check("send+steer /compact : en file", q,
              str(c.result("queue_list", session=sid)["queue"]))
        time.sleep(0.2)
        check("send+steer /compact : pas injecté", prompts_count("/compact") == n_cpt,
              f"prompts={prompts_count('/compact')}")
        release()                     # « first » rend la main → drain livre /compact
        ok = wait_for(lambda: prompts_count("/compact") == n_cpt + 1, 5)
        check("fin de tour : /compact livré par le drain", ok,
              f"prompts={prompts_count('/compact')}")
        # La retenue est armée : un prompt suivant est retenu en file.
        c.result("send", session=sid, text="during-compact")
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"]
                     == ["during-compact"], 5)
        check("message retenu pendant la retenue compact", q,
              str(c.result("queue_list", session=sid)["queue"]))
        # L'agent « répond » le refus métier en texte — jamais d'erreur RPC.
        say("Cannot compact while the agent is working.")
        ok = wait_for(lambda: any(
            e["type"] == "system" and e.get("code") == "compact_done"
            and (e.get("params") or {}).get("reason") == "command rejected"
            for e in c.result("events", session=sid, limit=200)["events"]), 5)
        check("refus texte → compact_done « command rejected » immédiat", ok,
              str([e.get("params") for e in c.result("events", session=sid,
                                                     limit=200)["events"]
                   if e["type"] == "system" and e.get("code") == "compact_done"]))
        check("pas de « continue your task » après rejet",
              prompts_count("continue your task") == 0,
              f"prompts={prompts_count('continue your task')}")
        release()                     # tour /compact → end_turn → drain « during-compact »
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"] == [], 10)
        check("rejet : file drainée (pas de timeout fantôme)", q,
              str(c.result("queue_list", session=sid)["queue"]))
        release()                     # tour during-compact → end_turn
        ok = wait_for(lambda: c.result("session_info", session=sid)
                      .get("meta", {}).get("state") == "idle", 10)
        st = c.result("session_info", session=sid).get("meta", {}).get("state")
        check("session idle après le refus de compact", ok, st)

        # --- 2d. /compact attend la fin de TOUS les prompts en vol ---------
        # `busy` ne couvre que le runner de file : un steer accepté peut
        # survivre à la fin du tour principal (active_prompts > 0). Le
        # drain ne doit pas livrer /compact tant que le steer vole —
        # sinon on rejoue « Cannot compact while the agent is working. »
        # et la demande est perdue (rejet soldé sans rejeu, #461).
        set_mode("hold")
        c.result("send", session=sid, text="main2d")       # tour retenu
        ok = wait_for(lambda: c.result("session_info", session=sid)
                      .get("meta", {}).get("state") == "working", 5)
        check("tour main2d retenu (busy)", ok,
              c.result("session_info", session=sid).get("meta", {}).get("state"))
        c.result("send", session=sid, text="steer2d")      # en file
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"]
                     == ["steer2d"], 5)
        check("steer2d en file", q,
              str(c.result("queue_list", session=sid)["queue"]))
        # Steer accepté et RETENU côté agent (mode hold) : il reste en
        # vol après la fin du tour principal.
        r = c.result("queue_steer", session=sid, index=0)
        check("steer2d accepté → delivered=steer", r["delivered"] == "steer", str(r))
        release()                     # tour principal finit — steer2d reste en vol
        time.sleep(0.8)
        # busy a retombé (file vide côté runner) mais active_prompts = 1 :
        # /compact part en file et DOIT attendre la fin du steer.
        n_cpt = prompts_count("/compact")
        c.result("send", session=sid, text="/compact", steer=True)
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"]
                     == ["/compact"], 5)
        check("/compact en file derrière le steer", q,
              str(c.result("queue_list", session=sid)["queue"]))
        time.sleep(0.6)
        check("/compact PAS livré tant que le steer vole",
              prompts_count("/compact") == n_cpt,
              f"prompts={prompts_count('/compact')} attendu={n_cpt}")
        release()                     # steer2d rend la main → relais drain
        ok = wait_for(lambda: prompts_count("/compact") == n_cpt + 1, 5)
        check("/compact livré après la fin du steer", ok,
              f"prompts={prompts_count('/compact')}")
        # La retenue est armée : finir proprement (signal agent + release).
        say("compact done")
        release()                     # tour /compact → end_turn
        ok = wait_for(lambda: c.result("session_info", session=sid)
                      .get("meta", {}).get("state") == "idle", 10)
        st = c.result("session_info", session=sid).get("meta", {}).get("state")
        check("session idle après compact 2d", ok, st)

        # --- 3. Compact hold --------------------------------------------------
        # La phase 2c a soldé file + retenue compact (rejet texte) —
        # re-stage un tour retenu pour remettre la session busy.
        set_mode("hold")
        c.result("send", session=sid, text="t3")        # livré direct (idle) → retenu
        ok = wait_for(lambda: c.result("session_info", session=sid)
                      .get("meta", {}).get("state") == "working", 5)
        check("tour t3 retenu (session busy)", ok,
              c.result("session_info", session=sid).get("meta", {}).get("state"))
        c.result("send", session=sid, text="/compact")  # en file derrière le tour
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"] == ["/compact"], 5)
        check("/compact en file derrière le tour", q,
              str(c.result("queue_list", session=sid)["queue"]))
        release()                     # fin du tour « t3 » → /compact drainé, retenue armée
        time.sleep(0.6)
        c.result("send", session=sid, text="fourth")       # retenu par le compact
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"] == ["fourth"], 5)
        check("fourth retenu par le compact", q,
              str(c.result("queue_list", session=sid)["queue"]))
        r = c.result("queue_steer", session=sid, index=0)
        check("compact → held/compact", r["delivered"] == "held" and r.get("reason") == "compact",
              str(r))
        check("held : file inchangée", r.get("queue") == ["fourth"], str(r))

        say("compact done")           # signal agent → fin de la retenue
        release()                     # le tour /compact rend la main aussi
        q = wait_for(lambda: c.result("queue_list", session=sid)["queue"] == [], 10)
        check("fin du compact → fourth drainé", q,
              str(c.result("queue_list", session=sid)["queue"]))

        # --- 4. Index périmé --------------------------------------------------
        r = c.result("queue_steer", session=sid, index=0)
        check("file vide → gone", r["delivered"] == "gone", str(r))

        # --- 5. Entrée peer ---------------------------------------------------
        # Tour « fourth » encore retenu (mode hold) → peer_send en file.
        # peer_send exige une session émettrice réelle + a2a.enabled.
        sid2 = c.result("new_session", agent="stub", cwd="/tmp",
                        title="steer-peer")["session"]
        ok = wait_for(lambda: c.result("session_info", session=sid2)
                      .get("meta", {}).get("state") == "idle", 20)
        check("session peer prête", ok)
        # Fenêtre bornée par seq (last_seq avant le peer_send) : les
        # events > marque sont comptés — la fenêtre « 80 derniers »
        # débordait depuis #486 (queue_changed émis à chaque mutation
        # de la file → les user_message les plus anciens sortaient de
        # la page, le compte « après » devenait < « avant »).
        seq_mark = c.result("events", session=sid, limit=1)["last_seq"]
        c.result("peer_send", **{"from": sid2, "session": sid,
                                 "text": "coucou du peer", "delivery": "queue"})
        q = wait_for(lambda: any("coucou du peer" in t for t in
                     c.result("queue_list", session=sid)["queue"]), 5)
        check("message peer en file", q,
              str(c.result("queue_list", session=sid)["queue"]))
        set_mode("accept")
        r = c.result("queue_steer", session=sid, index=0)
        check("peer → delivered=steer", r["delivered"] == "steer", str(r))
        new_evs = c.result("events", session=sid, after_seq=seq_mark,
                           limit=500)["events"]
        check("steer peer : aucun user_message ajouté",
              not any(e["type"] == "user_message" for e in new_evs),
              str([e["type"] for e in new_evs]))
        check("steer peer : peer_message tracé",
              any(e["type"] == "peer_message" and "coucou" in (e.get("text") or "")
                  for e in new_evs), str([e["type"] for e in new_evs]))

        release()                     # tout termine proprement
        clear_release()

    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=10)
        except subprocess.TimeoutExpired:
            daemon.kill()

    print(f"\n{PASS} PASS, {FAIL} FAIL")
    sys.exit(1 if FAIL else 0)


if __name__ == "__main__":
    main()
