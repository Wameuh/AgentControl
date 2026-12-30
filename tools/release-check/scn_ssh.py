"""Connexion SSH : le transport réel du client desktop et d'Android.

Un sshd privé (port libre, clés jetables) et la vraie bibliothèque du
client, dans ses deux modes : binaire `ssh` et pile native. Le jeton du
démon y est lu À TRAVERS le canal SSH, ce qu'aucun test de CI n'exerce.
"""
from __future__ import annotations

import os
import pwd
import shutil
import socket
import subprocess
import time
from pathlib import Path

from checks import Ctx, failure, last_line, old_client
from fixtures import new_idle
from sandbox import STALE_TOKEN, Daemon, Sandbox, free_port

# Rarement dans le PATH d'un utilisateur, et sshd exige un chemin absolu.
SSHD = shutil.which("sshd", path=f"{os.environ.get('PATH', '')}:/usr/sbin:/usr/local/sbin")
CONF = """\
Port {port}
ListenAddress 127.0.0.1
HostKey {dir}/host
PidFile {dir}/sshd.pid
AuthorizedKeysFile {dir}/key.pub
StrictModes no
UsePAM no
PasswordAuthentication no
KbdInteractiveAuthentication no
SetEnv HOME={home} AGENTCONTROL_HOME={root}
"""


class Sshd:
    """Le client lit le jeton par `cat ${AGENTCONTROL_HOME:-$HOME/…}` côté
    serveur : sans ce SetEnv il lirait celui du démon live."""

    def __init__(self, box: Sandbox, d: Daemon):
        self.dir = box.root / f"sshd-{d.name}"
        self.dir.mkdir(mode=0o700)
        self.port = free_port()
        self.user = pwd.getpwuid(os.getuid()).pw_name
        self.d = d
        for k in ("host", "key"):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f",
                            str(self.dir / k)], check=True)
        conf = self.dir / "sshd_config"
        conf.write_text(CONF.format(port=self.port, dir=self.dir, home=d.home, root=d.root))
        self.proc = box.spawn([SSHD, "-D", "-e", "-f", str(conf)], env=box.env(d.home),
                              cwd=self.dir, log=box.logs / f"sshd-{d.name}.log")
        limit = time.monotonic() + 15
        while socket.socket().connect_ex(("127.0.0.1", self.port)):
            if time.monotonic() > limit:
                raise TimeoutError(f"sshd-{d.name} n'écoute pas, voir son journal")
            time.sleep(0.1)

    def client(self, lib: Path, native: bool, sid: str = "") -> subprocess.CompletedProcess:
        env = {"AGENTCONTROL_REMOTE_PORT": str(self.d.port)}
        if native:
            env |= {"AGENTCONTROL_SSH_NATIVE": f"{self.user}@127.0.0.1:{self.port}",
                    "AGENTCONTROL_SSH_KEY": str(self.dir / "key")}
        else:
            env |= {"AGENTCONTROL_SSH": f"{self.user}@127.0.0.1",
                    "AGENTCONTROL_SSH_ARGS":
                        f"-F /dev/null -p {self.port} -i {self.dir}/key -o IdentitiesOnly=yes "
                        f"-o UserKnownHostsFile={self.dir}/known_hosts"}
        return self.d.run_client([str(lib), *([sid] if sid else [])], timeout=60, **env)


def to_previous(ctx: Ctx, gate: Sshd, lib: Path, native: bool, target: str) -> None:
    r = gate.client(lib, native)
    ctx.check(f"client desktop candidat → {target}",
              r.returncode == 0 and f'"{ctx.previous_version}"' in r.stdout, failure(r),
              surface=1)


def run(ctx: Ctx) -> None:
    lib, old_lib = ctx.candidate / "smoke", ctx.previous / "smoke"
    if not (lib.exists() and SSHD and shutil.which("ssh") and shutil.which("ssh-keygen")):
        ctx.skip("connexion SSH", "ssh, ssh-keygen, sshd ou l'exemple `smoke` absent")
        return
    prev = f"v{ctx.previous_version}"
    with ctx.sandbox("ssh") as box:
        new = box.daemon("candidate", box.install("candidate", ctx.candidate)).start()
        old = box.daemon("previous", box.install("previous", ctx.previous)).start()
        gate, old_gate = Sshd(box, new), Sshd(box, old)
        with new.wire() as w:
            sid = new_idle(w, new, "vue par SSH")
        for native, mode in ((False, "binaire ssh"), (True, "SSH natif")):
            t0 = time.monotonic()
            r = gate.client(lib, native, sid)
            ctx.check(f"client desktop → démon candidat ({mode}, jeton lu par SSH)",
                      r.returncode == 0 and "vue par SSH" in r.stdout and "last events" in r.stdout,
                      f"{time.monotonic() - t0:.1f} s" if r.returncode == 0 else last_line(r)[:200])
            to_previous(ctx, old_gate, lib, native, f"démon {prev} ({mode})")
        if ctx.legacy:
            # Applications à jour, serveur revenu en arrière : le plan B.
            (old.root / "daemon.token").write_text(STALE_TOKEN)
            for native, mode in ((False, "binaire ssh"), (True, "SSH natif")):
                to_previous(ctx, old_gate, lib, native,
                            f"démon revenu en {prev}, jeton resté sur le disque ({mode})")
        if old_lib.exists() and b"AGENTCONTROL_SSH_NATIVE" in old_lib.read_bytes():
            for native, mode in ((False, "binaire ssh"), (True, "SSH natif")):
                old_client(ctx, f"client desktop {prev} → démon candidat ({mode})",
                           lambda n=native: gate.client(old_lib, n), surface=1)
        else:
            ctx.skip(f"client desktop {prev} → démon candidat (SSH)",
                     f"l'exemple `smoke` de {prev} ne connaît pas SSH ; même port et même "
                     "garde que par TCP, voir mixed", surface=1, blocking=False)
        new.stop()
        # Textes sur lesquels l'application se fonde pour annoncer « démon
        # absent » plutôt qu'une panne de transport (client-core, étage 1).
        for native, mode, needle in (
                (False, "binaire ssh", "Connection refused"),
                (True, "SSH natif", "is the daemon listening on the remote port")):
            ctx.refused(f"démon arrêté derrière un SSH sain ({mode}) : cause annoncée",
                        lambda n=native: gate.client(lib, n), needle)
