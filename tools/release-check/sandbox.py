"""Bac à sable : installs, démons et superviseur jetables, isolés du live.

Garanties recherchées, dans l'ordre :

1. aucun démon n'est lancé dans l'arbre d'une session d'agent — tout passe
   par `detach.py`, qui refuse sinon (voir son en-tête) ;
2. un démon jetable ne reconnaît que SES agents : tous les profils connus
   sont redéclarés sous des noms propres au bac, et un orphelin se
   reconnaît à ce nom. Ni agent réel ni bac voisin ne peut être visé ;
3. HOME, AGENTCONTROL_HOME, ports et PATH sont dédiés ; l'environnement est
   construit, jamais hérité ;
4. on n'arrête que des process lancés par CE run, identifiés par (pid, tick
   de démarrage), ou porteurs de sa marque unique dans leur environnement ;
   et on les arrête tous, scénario réussi ou non.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import detach
from wire import CURRENT, Wire

HERE = Path(__file__).resolve().parent
MARK = "AC_RELEASE_SANDBOX"
LIVE_PORT = 7331
# Profils intégrés ou auto-découverts sur le PATH : neutralisés d'office.
KNOWN_AGENTS = ("devin", "cursor", "claude", "codex", "gemini", "opencode")
BINARIES = ("agentcontrol-daemon", "acctl", "acp-claude", "ac-wait")
# Jeton laissé par un candidat : bien formé, inconnu de la version revenue.
STALE_TOKEN = "0" * 64
SUPERVISORD = shutil.which("supervisord")
SUPERVISOR_CONF = """\
[supervisord]
nodaemon=true
logfile={logs}/{name}.supervisord.log
pidfile={dir}/supervisord.pid
childlogdir={logs}
[program:agentcontrol-daemon]
command={exe}
directory={cwd}
autorestart=true
startsecs=1
redirect_stderr=true
stdout_logfile={out}
"""


class LiveFleetHit(RuntimeError):
    """Des agents étrangers au bac sont morts pendant un scénario."""


class LiveGuard:
    """Témoin : les adaptateurs des démons ÉTRANGERS au bac doivent
    survivre au contrôle. Ne regarde que les enfants directs d'un démon
    porteurs du marqueur d'arbre : ses `gh` périodiques naissent et
    meurent sans cesse."""

    def __init__(self) -> None:
        self.fleet = self._scan()

    @staticmethod
    def _scan() -> dict[int, int]:
        fleet = {}
        marker = detach.MARKER.encode() + b"="
        for p in Path("/proc").iterdir():
            if not p.name.isdigit():
                continue
            env = detach.read_bytes(f"{p}/environ").split(b"\0")
            owner = next((v.split(b"=", 1)[1] for v in env if v.startswith(marker)), b"")
            pid = int(p.name)
            # Le binaire de tests unitaires (`agentcontrol_daemon-<hash>`)
            # marque aussi ses agents factices : seul le vrai démon compte.
            if (owner and str(detach.ppid_of(pid)).encode() == owner
                    and detach.read_bytes(f"/proc/{owner.decode()}/comm").startswith(b"agentcontrol-da")
                    and not any(v.startswith(MARK.encode() + b"=") for v in env)):
                fleet[pid] = detach.start_time(pid)
        return fleet

    def verify(self) -> str:
        """Lève si la flotte est tombée ; signale un départ isolé, qui peut
        être légitime (session endormie ou supprimée entre-temps)."""
        gone = [p for p, t in self.fleet.items() if detach.start_time(p) != t]
        n = len(self.fleet)
        if len(gone) > 1 and len(gone) * 2 >= n:
            raise LiveFleetHit(f"{len(gone)}/{n} agents hors bac disparus : {gone}")
        self.fleet = self._scan()
        return f"{n - len(gone)}/{n} agents hors bac toujours vivants"


def _exe(pid: int) -> str:
    try:
        return os.readlink(f"/proc/{pid}/exe")
    except OSError:
        return ""


_given = {LIVE_PORT}


def free_port() -> int:
    """Port libre, jamais rendu deux fois : rien ne le réserve entre ce
    choix et le démarrage du démon qui l'utilisera."""
    while True:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        if port not in _given:
            _given.add(port)
            return port


def toml(d: dict[str, Any], prefix: str = "") -> str:
    """Émetteur TOML pour nos configs (scalaires, listes, tables,
    tableaux de tables) — la stdlib ne sait que lire."""
    scalars, tables = [], []
    for k, v in d.items():
        key = k if k.replace("-", "").replace("_", "").isalnum() else json.dumps(k)
        path = f"{prefix}{key}"
        if isinstance(v, dict):
            tables.append(f"\n[{path}]\n{toml(v, path + '.')}")
        elif isinstance(v, list) and v and isinstance(v[0], dict):
            tables += [f"\n[[{path}]]\n{toml(i, path + '.')}" for i in v]
        else:
            # Pour ces types la syntaxe JSON est aussi du TOML valide.
            scalars.append(f"{key} = {json.dumps(v, ensure_ascii=False)}\n")
    return "".join(scalars + tables)


@dataclass
class Proc:
    pid: int
    start: int

    def alive(self) -> bool:
        return self.start != 0 and detach.start_time(self.pid) == self.start

    def signal(self, sig: int) -> None:
        if self.alive():
            os.kill(self.pid, sig)

    def wait_gone(self, timeout: float) -> bool:
        limit = time.monotonic() + timeout
        while time.monotonic() < limit:
            if not self.alive():
                return True
            time.sleep(0.05)
        return not self.alive()


@dataclass
class Install:
    """Dossier d'installation : binaires COPIÉS, jamais liés — un
    self-update remplace le fichier en place et suivrait un lien."""
    name: str
    dir: Path

    @property
    def daemon(self) -> Path:
        return self.dir / "agentcontrol-daemon"

    @property
    def acctl(self) -> Path:
        return self.dir / "acctl"


class Sandbox:
    def __init__(self, root: Path, run_id: str):
        self.root = root
        self.run_id = run_id
        self.daemons: list[Daemon] = []
        self.launched: list[Proc] = []
        root.mkdir(parents=True, exist_ok=False)
        os.chmod(root, 0o700)
        self.logs = root / "logs"
        self.logs.mkdir()

    def agent(self, name: str) -> str:
        """Nom de fichier d'un agent, propre à ce bac (garantie 2)."""
        return f"ac-rel-{self.run_id}-{name}"

    # --- environnement ------------------------------------------------------

    def env(self, home: Path, install: Install | None = None,
            **extra: str) -> dict[str, str]:
        path = "/usr/bin:/bin:/usr/sbin:/sbin"
        if install:
            path = f"{install.dir}:{path}"
        return {"HOME": str(home), "PATH": path, "LANG": "C.UTF-8",
                "USER": os.environ.get("USER", "release-check"),
                MARK: self.run_id, **extra}

    def spawn(self, argv: list[str], *, env: dict[str, str], cwd: Path,
              log: Path) -> Proc:
        """Process détaché. Lève si detach.py refuse l'arbre."""
        r = subprocess.run(
            [sys.executable, "-I", str(HERE / "detach.py"), "--env-json",
             "--cwd", str(cwd), "--log", str(log), "--", *map(str, argv)],
            input=json.dumps(env), capture_output=True, text=True, timeout=30)
        if r.returncode != 0:
            raise RuntimeError(f"lancement refusé ({argv[0]}) : {r.stderr.strip()}")
        info = json.loads(r.stdout)
        self.launched.append(Proc(info["pid"], info["start"]))
        return self.launched[-1]

    # --- installs -----------------------------------------------------------

    def install(self, name: str, src: Path) -> Install:
        d = self.root / "install" / name
        d.mkdir(parents=True)
        for b in BINARIES:
            if (src / b).exists():
                shutil.copy2(src / b, d / b)
        inst = Install(name, d)
        if not inst.daemon.exists():
            raise FileNotFoundError(f"{src}/agentcontrol-daemon")
        self.stub(d / self.agent("stub"))
        # Le démon fouille son dossier avant /usr/local/bin : sans ce
        # leurre il appellerait le vrai `gh`.
        self.script(d / "gh", "echo '[]'\n")
        return inst

    def script(self, path: Path, body: str) -> Path:
        path.write_text("#!/bin/bash\n" + body)
        path.chmod(path.stat().st_mode | stat.S_IXUSR)
        return path

    def stub(self, path: Path) -> Path:
        """Agent ACP factice. `exec -a` donne au process un argv[0] du même
        genre qu'un adaptateur natif (`…/devin acp`) : c'est sur lui que
        porte la reconnaissance des orphelins."""
        return self.script(
            path, f'exec -a "$0" {sys.executable} -I {HERE}/stub_agent.py "$@"\n')

    def daemon(self, name: str, install: Install, **kw: Any) -> "Daemon":
        d = Daemon(self, name, install, **kw)
        self.daemons.append(d)
        return d

    # --- fin de vie ---------------------------------------------------------

    def survivors(self) -> list[Proc]:
        """Process de CE run encore vivants : ceux que le bac a lancés, et
        tous ceux dont l'environnement porte sa marque. Elle seule ne suffit
        pas : sshd l'efface en y écrivant son titre."""
        want = f"{MARK}={self.run_id}".encode()
        out = {p.pid: p for p in self.launched if p.alive()}
        for p in Path("/proc").iterdir():
            if (p.name.isdigit() and int(p.name) != os.getpid()
                    and want in detach.read_bytes(f"{p}/environ").split(b"\0")):
                pid = int(p.name)
                out.setdefault(pid, Proc(pid, detach.start_time(pid)))
        return [p for p in out.values() if p.start]

    def close(self) -> int:
        """Arrête tout ; rend le nombre de process qu'il a fallu tuer."""
        for d in self.daemons:
            d.stop(timeout=10)
        left = self.survivors()
        for _ in range(5):
            for p in self.survivors():
                p.signal(signal.SIGKILL)
            time.sleep(0.1)
            if not self.survivors():
                break
        return len(left)


@dataclass
class Daemon:
    box: Sandbox
    name: str
    install: Install
    config: dict[str, Any] = field(default_factory=dict)
    web: bool = False
    web_dir: Path | None = None
    proc: Proc | None = None
    supervisor: Proc | None = None

    def __post_init__(self) -> None:
        base = self.box.root / "daemons" / self.name
        self.root = base / "ac"        # AGENTCONTROL_HOME
        self.home = base / "home"      # HOME
        self.work = base / "work"      # cwd des sessions, hors de tout repo
        for d in (self.root, self.home, self.work):
            d.mkdir(parents=True)
        self.port = free_port()
        self.http_port = free_port()
        self.env_extra: dict[str, str] = {}
        self.write_config()

    # --- configuration ------------------------------------------------------

    def write_config(self, **over: Any) -> None:
        def command(name: str) -> list[str]:
            return [str(self.install.dir / self.box.agent(name)), "acp"]

        agents = {a: {"command": command(a)} for a in KNOWN_AGENTS}
        agents["stub"] = {"name": "Stub", "max_instances": 0, "command": command("stub")}
        cfg: dict[str, Any] = {"bind_tcp": f"127.0.0.1:{self.port}",
                               "agents": agents}
        if self.web:
            cfg["bind_http"] = f"127.0.0.1:{self.http_port}"
            if self.web_dir:
                cfg["web_dir"] = str(self.web_dir)
        extra = {**self.config, **over}
        agents.update(extra.pop("agents", {}))
        (self.root / "config.toml").write_text(toml({**cfg, **extra}))

    def env(self) -> dict[str, str]:
        return self.box.env(self.home, self.install,
                            AGENTCONTROL_HOME=str(self.root),
                            AC_STUB_STATE=str(self.home / ".stub"),
                            **self.env_extra)

    # --- cycle de vie -------------------------------------------------------

    def start(self, timeout: float = 60, supervised: bool = False) -> "Daemon":
        """`supervised` : sous un vrai supervisord, qui relance le démon à
        chaque sortie, comme sur un serveur de production."""
        if supervised:
            conf = self.root.parent / "supervisord.conf"
            conf.write_text(SUPERVISOR_CONF.format(
                logs=self.box.logs, name=self.name, dir=self.root.parent,
                exe=self.install.daemon, cwd=self.work, out=self.stdout_log))
            self.supervisor = self.box.spawn(
                [SUPERVISORD, "-n", "-c", str(conf)], env=self.env(), cwd=self.work,
                log=self.box.logs / f"{self.name}.supervisord.out")
            return self.await_restart(timeout)
        self.proc = self.box.spawn([str(self.install.daemon)], env=self.env(),
                                   cwd=self.work, log=self.stdout_log)
        exe = os.readlink(f"/proc/{self.proc.pid}/exe")
        if not exe.startswith(str(self.box.root)):
            raise RuntimeError(f"binaire inattendu : {exe}")
        self.wait_ready(timeout)
        return self

    def await_restart(self, timeout: float = 60) -> "Daemon":
        """Attend l'incarnation SUIVANTE, relancée par un tiers (superviseur
        ou restarter du self-update), et l'adopte."""
        limit = time.monotonic() + timeout
        while time.monotonic() < limit:
            for p in self.box.survivors():
                exe = _exe(p.pid).removesuffix(" (deleted)")
                if exe == str(self.install.daemon) and p != self.proc:
                    self.proc = p
                    self.wait_ready(max(1, limit - time.monotonic()))
                    return self
            time.sleep(0.1)
        raise TimeoutError(f"{self.name} : jamais relancé — {self.tail(5)}")

    def wait_ready(self, timeout: float = 60, proc: bool = True) -> None:
        limit = time.monotonic() + timeout
        err: Exception | None = None
        while time.monotonic() < limit:
            if proc and self.proc and not self.proc.alive():
                raise RuntimeError(
                    f"{self.name} : mort au démarrage — {self.tail(5)}")
            try:
                with self.wire(timeout=5) as w:
                    w.call("daemon_status")
                    return
            except (OSError, RuntimeError, TimeoutError) as e:
                err = e
                time.sleep(0.1)
        raise TimeoutError(f"{self.name} : injoignable ({err}) — {self.tail(5)}")

    def stop(self, sig: int = signal.SIGTERM, timeout: float = 20) -> bool:
        """Vrai si le démon s'est arrêté de lui-même dans le délai."""
        if self.supervisor:
            # Il transmet l'arrêt au démon ; le viser lui-même le ferait relancer.
            self.supervisor.signal(signal.SIGTERM)
            ok = self.supervisor.wait_gone(timeout)
            self.supervisor = None
            return ok and self.proc is not None and not self.proc.alive()
        if not self.proc or not self.proc.alive():
            return True
        self.proc.signal(sig)
        ok = self.proc.wait_gone(timeout)
        if not ok:
            self.proc.signal(signal.SIGKILL)
            self.proc.wait_gone(5)
        return ok

    # --- accès --------------------------------------------------------------

    def agents(self) -> dict[int, int]:
        """Adaptateurs vivants, enfants directs du démon : pid -> départ."""
        return {p.pid: p.start for p in self.box.survivors()
                if self.proc and detach.ppid_of(p.pid) == self.proc.pid}

    def strays(self, timeout: float = 5) -> list[int]:
        """Process du bac autres que ce démon, une fois laissé à ses
        commandes éphémères (`gh`) le temps de finir."""
        limit = time.monotonic() + timeout
        while True:
            left = [p.pid for p in self.box.survivors() if p != self.proc]
            if not left or time.monotonic() > limit:
                return left
            time.sleep(0.1)

    @property
    def sock(self) -> Path:
        return self.root / "daemon.sock"

    @property
    def token(self) -> str:
        """Jeton TCP ; chaîne vide pour une version qui n'en a pas."""
        p = self.root / "daemon.token"
        return p.read_text().strip() if p.exists() else ""

    @property
    def web_token(self) -> str:
        """Jeton de l'interface web, régénéré à chaque boot."""
        return (self.root / "web.token").read_text().strip()

    @property
    def web_url(self) -> str:
        return f"http://127.0.0.1:{self.http_port}/?token={self.web_token}"

    def wire(self, *, tcp: bool = False, auth: bool = True,
             identity: dict | None = CURRENT, timeout: float = 30) -> Wire:
        if not tcp:
            return Wire(unix=self.sock, identity=identity, timeout=timeout)
        return Wire(port=self.port, identity=identity, timeout=timeout,
                    token=(self.token or None) if auth else None)

    def run_client(self, argv: list[str], *, tcp: bool = False, token: bool = True,
                   timeout: float = 30, **env: str) -> subprocess.CompletedProcess:
        """Lance un VRAI client contre ce démon, par le socket unix ou le TCP.
        `token=False` : le client ne connaît pas le jeton."""
        e = self.box.env(self.home, self.install, **env)
        if tcp:
            e["AGENTCONTROL_TCP"] = f"127.0.0.1:{self.port}"
            if token:
                e["AGENTCONTROL_TOKEN"] = self.token
        else:
            e["AGENTCONTROL_SOCK"] = str(self.sock)
        return subprocess.run(argv, env=e, cwd=self.work, capture_output=True,
                              text=True, timeout=timeout)

    def acctl(self, *args: str, install: Install | None = None,
              **kw: Any) -> subprocess.CompletedProcess:
        """`acctl`, éventuellement celui d'une AUTRE version."""
        return self.run_client([str((install or self.install).acctl), *args], **kw)

    @property
    def stdout_log(self) -> Path:
        return self.box.logs / f"{self.name}.out"

    def log(self) -> str:
        """Journal du démon, sans couleurs. Le fichier fait foi ; stdout ne
        sert que si le démon est mort avant de l'ouvrir."""
        files = sorted((self.root / "logs").glob("daemon.log*")) or [self.stdout_log]
        text = "".join(p.read_text(errors="replace") for p in files if p.exists())
        return re.sub(r"\x1b\[[0-9;]*m", "", text)

    def tail(self, n: int) -> str:
        return " | ".join(self.log().strip().splitlines()[-n:])
