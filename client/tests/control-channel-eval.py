#!/usr/bin/env python3
"""Mesure #563 — latence des sondes daemon_status pendant un flood de replay.

Évalue si un canal de contrôle séparé reste nécessaire APRÈS compression
(#611 SSH opt-in, #624 permessage-deflate web), coalescence replay (#615),
grâce watchdog bornée (#612) et reprise incrémentale (#623). Résultat et
décision : docs/internal/perf-control-channel.md.

Scénario : démon jetable (AGENTCONTROL_HOME temporaire) + session
synthétique au journal ~520 Kio ; proxy TCP limitant le débit
daemon->client ; client NDJSON qui subscribe (replay borné 500 events /
512 Kio côté démon) puis envoie 12 sondes daemon_status espacées de 1,5 s.
Le débit N'EST PAS compressé — c'est le pire cas (SSH sans -C, TCP
direct) ; le mode web avec permessage-deflate divise le volume par ~10.
Le bucket du proxy démarre plein : chaque mesure autorise une rafale
initiale d'environ une seconde de débit.

Usage : cargo build --release -p agentcontrol-daemon &&
        python3 client/tests/control-channel-eval.py [débit...]   # défaut 65536 32768 16384
Env   : AC_DAEMON (défaut target/release/agentcontrol-daemon).
Sortie : tableau des latences par sonde — mesure, pas un gate CI.
"""
import json, os, socket, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DAEMON = os.environ.get("AC_DAEMON", os.path.join(ROOT, "target/release/agentcontrol-daemon"))

SESSION = "s-flood"
AFTER_SEQ = 100          # les 100 premiers events sont des system lignes
N_PROBES = 12
PROBE_INTERVAL = 1.5
PROBE_TIMEOUT = 120      # une sonde peut attendre ~durée du flood à 16 Ko/s


def make_home(home):
    """AGENTCONTROL_HOME minimal : config loopback + session synthétique
    dont le replay subscribe approche la borne 512 Kio."""
    with open(os.path.join(home, "config.toml"), "w") as f:
        f.write('bind_tcp = "127.0.0.1:%d"\nauto_resume = false\n' % PORT[0])
    sdir = os.path.join(home, "sessions", SESSION)
    os.makedirs(sdir)
    meta = {
        "id": SESSION, "agent": "devin", "title": "saturation probe eval",
        "cwd": "/tmp", "created_at": "2026-12-20T00:00:00.000Z",
    }
    with open(os.path.join(sdir, "meta.json"), "w") as f:
        json.dump(meta, f)
    ts = "2026-12-20T00:00:00.000Z"
    lines = []
    seq = 0
    for i in range(AFTER_SEQ):
        seq += 1
        lines.append(json.dumps(
            {"seq": seq, "ts": ts, "type": "system",
             "text": f"boot step {i}", "code": "boot", "params": {}}))
    chunk = "x" * 1400
    for i in range(340):
        seq += 1
        lines.append(json.dumps(
            {"seq": seq, "ts": ts, "type": "agent_text",
             "text": f"[chunk {i}] {chunk} tail{i}"}))
    with open(os.path.join(sdir, "events.jsonl"), "w") as f:
        f.write("\n".join(lines) + "\n")


PORT = [0]


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start_proxy(rate, daemon_port, listen_sock, stop):
    """Une connexion proxy->daemon ; débit daemon->client limité à `rate`
    octets/s (bucket 1 s), client->daemon non limité. `listen_sock` est
    lié/écoute par l'appelant avant le thread — un bind raté lève là,
    pas en silence ici."""
    cli, _ = listen_sock.accept()
    up = socket.create_connection(("127.0.0.1", daemon_port))
    for s in (cli, up):
        s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

    def c2s():
        try:
            while not stop.is_set():
                d = cli.recv(65536)
                if not d:
                    break
                up.sendall(d)
        except OSError:
            pass
        finally:
            try:
                up.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def s2c():
        budget = float(rate)
        last = time.monotonic()
        try:
            while not stop.is_set():
                d = up.recv(65536)
                if not d:
                    break
                view = memoryview(d)
                off = 0
                while off < len(d) and not stop.is_set():
                    now = time.monotonic()
                    budget = min(rate, budget + (now - last) * rate)
                    last = now
                    if budget < 1:
                        time.sleep(0.02)
                        continue
                    n = min(len(d) - off, int(budget))
                    cli.sendall(view[off:off + n])
                    off += n
                    budget -= n
        except OSError:
            pass
        finally:
            try:
                cli.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    threading.Thread(target=c2s, daemon=True).start()
    threading.Thread(target=s2c, daemon=True).start()
    return cli


class Client:
    """NDJSON minimal : auth + RPC, démux par id, compte pushes/octet."""

    def __init__(self, sock, token):
        self.f = sock.makefile("rwb")
        self.n = 0
        self.pending = {}
        self.lock = threading.Lock()
        self.rx_bytes = 0
        self.pushes = 0
        self.rx_lock = threading.Lock()
        self.stop = threading.Event()
        threading.Thread(target=self._reader, daemon=True).start()
        self.rpc("auth", token=token)

    def _reader(self):
        while not self.stop.is_set():
            try:
                line = self.f.readline()
            except OSError:
                return
            if not line:
                return
            with self.rx_lock:
                self.rx_bytes += len(line)
                rx_at = self.rx_bytes
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            rid = msg.get("id")
            with self.lock:
                if rid is not None and rid in self.pending:
                    self.pending[rid].append((time.monotonic(), rx_at, msg))
                else:
                    self.pushes += 1

    def rpc(self, req, timeout=30, **params):
        with self.lock:
            self.n += 1
            rid = self.n
            self.pending[rid] = []
        self.f.write((json.dumps({"id": rid, "req": req, **params}) + "\n").encode())
        self.f.flush()
        t0 = time.monotonic()
        while time.monotonic() - t0 < timeout:
            with self.lock:
                if self.pending.get(rid):
                    return self.pending[rid][0][2]
            time.sleep(0.02)
        return None


def measure(rate, daemon_port, token):
    """Un run : subscribe puis N_PROBES sondes pendant le flood.
    Le socket d'écoute du proxy est bindé ici (port libre dédié à ce
    run) — jamais de port deviné ni de collision avec un service local."""
    listen_sock = socket.socket()
    listen_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listen_sock.bind(("127.0.0.1", 0))
    listen_sock.listen(1)
    proxy_port = listen_sock.getsockname()[1]

    stop = threading.Event()
    proxy_thread = threading.Thread(
        target=start_proxy, args=(rate, daemon_port, listen_sock, stop),
        daemon=True)
    proxy_thread.start()

    cli = socket.create_connection(("127.0.0.1", proxy_port), timeout=30)
    cli.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    c = Client(cli, token)

    sub = c.rpc("subscribe", session=SESSION, after_seq=AFTER_SEQ,
                timeout=180)
    res = (sub or {}).get("result", {})

    # sondes espacées — latence = réponse - envoi de CETTE sonde
    sent = []
    for _ in range(N_PROBES):
        with c.lock:
            c.n += 1
            rid = c.n
            c.pending[rid] = []
        c.f.write((json.dumps({"id": rid, "req": "daemon_status"}) + "\n").encode())
        c.f.flush()
        sent.append((rid, time.monotonic()))
        time.sleep(PROBE_INTERVAL)

    got = {}
    deadline = time.monotonic() + PROBE_TIMEOUT
    while time.monotonic() < deadline and len(got) < len(sent):
        for rid, t0 in sent:
            if rid not in got:
                with c.lock:
                    ev = c.pending.get(rid)
                if ev:
                    got[rid] = (ev[0][0] - t0, ev[0][2].get("ok"))
        if len(got) < len(sent):
            time.sleep(0.05)

    c.stop.set()
    try:
        cli.close()
        listen_sock.close()
    except OSError:
        pass
    stop.set()

    lats = [round(got[r][0], 2) for r, _ in sent if r in got]
    ok = sum(1 for r, _ in sent if r in got and got[r][1])
    return {
        "rate": rate,
        "replay_bytes": res.get("replay_bytes"),
        "replay_events": res.get("replay_events"),
        "rx": c.rx_bytes,
        "pushes": c.pushes,
        "ok": ok,
        "n": len(sent),
        "lats": lats,
        "over8": sum(1 for l in lats if l > 8),
        "over60": sum(1 for l in lats if l > 60),
    }


def main():
    if not os.path.exists(DAEMON):
        print(f"daemon introuvable: {DAEMON} — cargo build --release -p agentcontrol-daemon")
        sys.exit(2)
    rates = [int(x) for x in sys.argv[1:]] or [65536, 32768, 16384]

    home = tempfile.mkdtemp(prefix="ac-saturation-home-")
    PORT[0] = free_port()
    make_home(home)

    env = dict(os.environ, AGENTCONTROL_HOME=home, HOME=home)
    daemon = subprocess.Popen([DAEMON], env=env,
                              stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    token_path = os.path.join(home, "daemon.token")
    try:
        t0 = time.time()
        token = None
        while time.time() - t0 < 15:
            if os.path.exists(token_path):
                token = open(token_path).read().strip()
                # le listener TCP monte juste après le token
                try:
                    s = socket.create_connection(("127.0.0.1", PORT[0]), timeout=1)
                    s.close()
                    break
                except OSError:
                    pass
            if daemon.poll() is not None:
                print("le démon est mort au démarrage")
                sys.exit(2)
            time.sleep(0.1)
        else:
            print("listener introuvable après 15 s")
            sys.exit(2)

        for rate in rates:
            r = measure(rate, PORT[0], token)
            print(f"rate={r['rate']}B/s sub={r['replay_events']}ev/"
                  f"{r['replay_bytes']}B rx={r['rx']} pushes={r['pushes']} "
                  f"probes ok={r['ok']}/{r['n']}", flush=True)
            print(f"  latences(s)={r['lats']}", flush=True)
            print(f"  >8s={r['over8']} >60s={r['over60']}", flush=True)
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except subprocess.TimeoutExpired:
            daemon.kill()


if __name__ == "__main__":
    main()
