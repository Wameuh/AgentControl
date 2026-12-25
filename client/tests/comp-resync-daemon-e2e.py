#!/usr/bin/env python3
"""E2E démon — resync des specs catalogue au chargement (bug #97)
et tolérance d'une spec dont l'entrée catalogue a disparu.

Une spec persistée est un SNAPSHOT de l'entrée catalogue à l'install :
avant le fix, un composant installé avant l'enrichissement de l'entrée
(params_schema/render/healthcheck…) gardait l'ancienne surface à vie.

Scénario : components.toml avec
  1. une spec « agentbacklog » adossée au catalogue (`catalog =
     "agentbacklog"`, marque posée par materialize_spec à l'install)
     mais snapshot d'époque (sans params_schema, healthcheck «
     d'époque ») + params utilisateur (valeur à conserver, clé
     zombie) — au boot du démon isolé :
       - les champs catalogue-owned sont rafraîchis (catalog =
         "agentbacklog", params_schema avec `install_spec`, healthcheck
         renvoyé à la valeur de l'entrée),
       - les choix utilisateur survivent (params.install_spec,
         description, autostart),
       - la clé zombie est purgée (component chargé quand même),
       - components.toml N'EST PAS réécrit au boot (merge en mémoire),
       - `component_set_params` accepte ensuite `install_spec`.
     NB : seules les specs MARQUÉES sont resynchronisées — une spec
     homonyme déclarée à la main n'est jamais écrasée par l'entrée
     catalogue (#544, voir le point 4).
  2. une spec « agentreviewer » orpheline — entrée catalogue retirée du
     binaire (la review PR est désormais interne, orch_review) : la spec
     reste un composant ordinaire (catalog:false, params conservés,
     origine `catalog` purgée), sans crash du démon.
  3. une spec « freetool » hors catalogue (sans schéma) : ses params
     libres sont préservés.
  4. une spec « devin-quota-autopilot » homonyme d'une entrée catalogue
     mais SANS marque `catalog` (déclarée à la main) : aucun resync —
     command/healthcheck/params/autostart custom préservés tels quels.

Usage : cargo build --release -p agentcontrol-daemon &&
        python3 client/tests/comp-resync-daemon-e2e.py
Env   : AC_DAEMON (défaut target/release/agentcontrol-daemon).
"""
import json, os, socket, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DAEMON = os.environ.get("AC_DAEMON", os.path.join(ROOT, "target/release/agentcontrol-daemon"))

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


class Conn:
    """Ligne JSON par ligne sur le socket TCP du démon — démux par id."""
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


def main():
    if not os.path.exists(DAEMON):
        print(f"daemon introuvable: {DAEMON} — cargo build --release -p agentcontrol-daemon")
        sys.exit(2)

    home = tempfile.mkdtemp(prefix="ac-resync-home-")
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    with open(os.path.join(home, "config.toml"), "w") as f:
        f.write('bind_tcp = "127.0.0.1:%d"\n' % port)

    # Spec « agentbacklog » adossée au catalogue mais snapshot d'avant
    # l'enrichissement de l'entrée : marque `catalog` posée (comme
    # materialize_spec à l'install), ni params_schema — healthcheck
    # « d'époque » + params posés « à la main » (valeur à garder, clé
    # zombie) + description/autostart choix utilisateur.
    components_toml = os.path.join(home, "components.toml")
    with open(components_toml, "w") as f:
        f.write(
            '[[components]]\n'
            'name = "agentbacklog"\n'
            'kind = "tool"\n'
            'command = ["agentbacklog", "--version"]\n'
            'catalog = "agentbacklog"\n'
            'autostart = false\n'
            'description = "File FIFO custom descr"\n'
            '\n'
            '[components.healthcheck]\n'
            'kind = "command"\n'
            'argv = ["true"]\n'
            '\n'
            '[components.params]\n'
            'install_spec = "agentbacklog"\n'
            'zombie = "dead-key"\n'
            '\n'
            # Spec orpheline : son entrée catalogue (« agentreviewer »)
            # n'existe plus dans le binaire — la spec doit être conservée
            # comme composant ordinaire, sans resync ni crash.
            '[[components]]\n'
            'name = "agentreviewer"\n'
            'kind = "process"\n'
            'command = ["agent-reviewer", "--watch"]\n'
            'autostart = false\n'
            'restart = "on-failure"\n'
            'restart_sec = 5\n'
            'catalog = "agentreviewer"\n'
            'description = "Legacy watcher spec"\n'
            '\n'
            '[components.params]\n'
            'repo = "o/r"\n'
            'zombie = "x"\n'
            '\n'
            # Entrée hors catalogue (sans schéma) : ses params sont
            # libres (set_params accepte toute clé) — le resync ne doit
            # pas les purger. « agentbacklog » serait catalogué
            # (install_spec) : les clés non déclarées y sont purgées.
            '[[components]]\n'
            'name = "freetool"\n'
            'kind = "tool"\n'
            'command = ["agentbacklog", "--version"]\n'
            '\n'
            '[components.params]\n'
            'meta = "free-note"\n'
            '\n'
            # Homonyme d'une entrée catalogue (« devin-quota-autopilot »)
            # déclaré à la main SANS marque `catalog` : le resync ne doit
            # PAS le toucher — command/healthcheck/params custom sont
            # préservés (protection #544 contre le détournement d'une
            # spec utilisateur par l'entrée homonyme).
            '[[components]]\n'
            'name = "devin-quota-autopilot"\n'
            'kind = "process"\n'
            'command = ["my-local-autopilot", "--run"]\n'
            'autostart = false\n'
            'description = "Homonyme déclaré à la main"\n'
            '\n'
            '[components.healthcheck]\n'
            'kind = "command"\n'
            'argv = ["/bin/true"]\n'
            '\n'
            '[components.params]\n'
            'foo = "bar"\n'
        )

    env = dict(os.environ, AGENTCONTROL_HOME=home, HOME=home)
    daemon = subprocess.Popen([DAEMON], env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.STDOUT)
    c = None
    try:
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

        item = c.result("component_info", name="agentbacklog")
        spec = item.get("spec", {})

        # --- Champs catalogue-owned rafraîchis -------------------------
        check("item.catalog = true", item.get("catalog") is True, str(item.get("catalog")))
        check("spec.catalog = agentbacklog",
              spec.get("catalog") == "agentbacklog", str(spec.get("catalog")))
        keys = [p.get("key") for p in spec.get("params_schema", [])]
        check("params_schema rafraîchi (clé « install_spec » présente)",
              keys == ["install_spec"], str(keys))
        check("healthcheck d'époque resynchronisé (none)",
              spec.get("healthcheck", {}).get("kind") in (None, "none"),
              str(spec.get("healthcheck")))
        check("command catalogue",
              spec.get("command") == ["agentbacklog", "--version"],
              str(spec.get("command")))

        # --- Choix utilisateur préservés / hygiène ---------------------
        params = spec.get("params", {})
        check("param user « install_spec » conservé",
              params.get("install_spec") == "agentbacklog", str(params))
        check("clé zombie purgée", "zombie" not in params, str(params))
        check("description utilisateur conservée",
              spec.get("description") == "File FIFO custom descr",
              str(spec.get("description")))
        check("autostart utilisateur conservé",
              spec.get("autostart") is False, str(spec.get("autostart")))

        # --- Params libres (entrée sans schéma) préservés --------------
        bl = c.result("component_info", name="freetool")
        check("params libres sans schéma préservés (freetool)",
              bl.get("spec", {}).get("params", {}).get("meta") == "free-note",
              str(bl.get("spec", {}).get("params")))

        # --- Merge en mémoire : components.toml non réécrit au boot ----
        with open(components_toml) as f:
            txt = f.read()
        check("components.toml inchangé au boot (pas de réécriture)",
              "params_schema" not in txt, "params_schema écrit au boot")

        # --- La spec orpheline est conservée comme composant ordinaire -
        orp = c.result("component_info", name="agentreviewer")
        ospec = orp.get("spec", {})
        check("spec orpheline chargée (catalog:false)",
              orp.get("catalog") is False, str(orp.get("catalog")))
        check("origine catalogue purgée de la spec orpheline",
              not ospec.get("catalog"), str(ospec.get("catalog")))
        check("command orphelin préservé",
              ospec.get("command") == ["agent-reviewer", "--watch"],
              str(ospec.get("command")))
        oparams = ospec.get("params", {})
        check("params orphelins préservés (pas de resync)",
              oparams.get("repo") == "o/r" and oparams.get("zombie") == "x",
              str(oparams))

        # --- Homonyme non marqué : jamais resynchronisé (#544) --------
        hm = c.result("component_info", name="devin-quota-autopilot")
        hspec = hm.get("spec", {})
        # `item.catalog` reflète l'existence d'une entrée catalogue
        # HOMONYME (entry_named(spec.name)) — pas la marque de la spec :
        # il reste true ici, seule la spec fait foi (catalog absent,
        # champs custom préservés).
        check("homonyme non marqué : item.catalog reflète le nom",
              hm.get("catalog") is True, str(hm.get("catalog")))
        check("homonyme non marqué : pas d'origine catalogue",
              not hspec.get("catalog"), str(hspec.get("catalog")))
        check("homonyme non marqué : command préservée",
              hspec.get("command") == ["my-local-autopilot", "--run"],
              str(hspec.get("command")))
        check("homonyme non marqué : healthcheck custom préservé",
              hspec.get("healthcheck", {}).get("argv") == ["/bin/true"],
              str(hspec.get("healthcheck")))
        check("homonyme non marqué : params libres préservés",
              hspec.get("params", {}).get("foo") == "bar",
              str(hspec.get("params")))
        check("homonyme non marqué : autostart préservé",
              hspec.get("autostart") is False, str(hspec.get("autostart")))

        # --- Le param déclaré reste utilisable (le bug : « non déclaré »)
        r = c.result("component_set_params", name="agentbacklog",
                     params={"install_spec": "git+https://git.acme.corp/ab"})
        params = r.get("params", {})
        check("comp set « install_spec » accepté sur spec resynchronisée",
              params.get("install_spec") == "git+https://git.acme.corp/ab", str(params))
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except subprocess.TimeoutExpired:
            daemon.kill()
        if c is not None:
            c.running = False
            c.sock.close()

    print(f"\n{PASS} PASS / {FAIL} FAIL")
    sys.exit(1 if FAIL else 0)


if __name__ == "__main__":
    main()
