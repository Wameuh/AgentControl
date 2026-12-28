#!/usr/bin/env python3
"""detach — lance une commande HORS de l'arbre de process d'une session d'agent.

Pourquoi. Au boot, `agentcontrol-daemon` tue les « orphelins d'agents »
(#546, crates/daemon/src/procgroup.rs). Un démon démarré DEPUIS une
session d'agent a le démon de production parmi ses ancêtres : de
0.11.0-rc.35 à rc.38 il prend alors tous les adaptateurs vivants de ce
dernier pour des orphelins et les tue (corrigé par #637). `cargo test
--workspace` est concerné, `crates/daemon/tests/tcp_auth.rs` boote le vrai
binaire. Le contrôle de release éprouve justement des versions qui peuvent
avoir ce genre de défaut : il ne doit dépendre d'aucune pour être sûr.

Comment. Double fork + setsid, attente du rattachement à init (ou au
subreaper de la session utilisateur), puis contrôle FERMÉ PAR DÉFAUT :
si un ancêtre est encore un démon AgentControl, ou porte le marqueur
d'arbre d'agent, la commande n'est pas exécutée.

Usage :
    tools/release-check/detach.py --wait -- cargo test --workspace
    tools/release-check/detach.py --log /tmp/d.log -- ./mon-demon

`--wait` recopie la sortie et rend le code retour de la commande ; tuer
`detach.py` n'interrompt pas la commande, sa sortie reste dans son journal.
Sans `--wait`, imprime `{"pid": …, "start": …, "log": …}` et rend la main.

Linux uniquement (/proc).
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time

MARKER = "AGENTCONTROL_AGENT_TREE"
# Variables héritées d'une session d'agent ou d'un superviseur : elles
# feraient viser le démon live (SOCK/HOME) ou croire à une supervision.
SCRUB_PREFIXES = ("AGENTCONTROL_", "SUPERVISOR_")
SCRUB_NAMES = ("INVOCATION_ID", "JOURNAL_STREAM", "NOTIFY_SOCKET")
REFUSED = 120


class Refused(RuntimeError):
    """Le lancement a été refusé : l'arbre de process n'est pas sûr."""


def stat_fields(pid: int) -> list[str] | None:
    """Champs de /proc/<pid>/stat APRÈS le comm (qui peut contenir des ')')."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            return f.read().rsplit(")", 1)[1].split()
    except (OSError, IndexError):
        return None


def ppid_of(pid: int) -> int:
    f = stat_fields(pid)
    return int(f[1]) if f else 0


def start_time(pid: int) -> int:
    """Tick de démarrage : avec le pid, identifie un process sans ambiguïté
    malgré le recyclage des pids. 0 = process absent ou zombie."""
    f = stat_fields(pid)
    return int(f[19]) if f and f[0] != "Z" else 0


def ancestors(pid: int) -> list[int]:
    out: list[int] = []
    while len(out) < 64:
        pid = ppid_of(pid)
        if pid <= 0:
            break
        out.append(pid)
    return out


def read_bytes(path: str) -> bytes:
    try:
        with open(path, "rb") as f:
            return f.read()
    except OSError:
        return b""


def unsafe_ancestor(pid: int) -> str | None:
    """Raison pour laquelle un démon booté sous `pid` serait dangereux."""
    tree = os.environ.get(MARKER, "")
    for a in ancestors(pid):
        comm = read_bytes(f"/proc/{a}/comm").decode(errors="replace").strip()
        try:
            exe = os.path.basename(os.readlink(f"/proc/{a}/exe"))
        except OSError:
            exe = ""  # process d'un autre utilisateur (init…)
        if comm.startswith("agentcontrol-da") or "agentcontrol-daemon" in exe:
            return f"ancêtre {a} = démon AgentControl ({exe or comm})"
        if tree and tree == str(a):
            return f"ancêtre {a} = démon propriétaire de cet arbre d'agent"
        if any(v.startswith(MARKER.encode() + b"=")
               for v in read_bytes(f"/proc/{a}/environ").split(b"\0")):
            return f"ancêtre {a} ({comm}) appartient à un arbre d'agent"
    return None


def clean_env(env: dict[str, str]) -> dict[str, str]:
    return {k: v for k, v in env.items()
            if not k.startswith(SCRUB_PREFIXES) and k not in SCRUB_NAMES}


def _grandchild(w: int, mid: int, argv: list[str], env: dict[str, str],
                cwd: str, log: str, wait: bool) -> None:
    """Ne retourne jamais. `w` : pipe de compte rendu vers le lanceur."""
    def say(**kw: object) -> None:
        os.write(w, (json.dumps(kw) + "\n").encode())

    try:
        deadline = time.monotonic() + 10
        while os.getppid() == mid and time.monotonic() < deadline:
            time.sleep(0.005)
        why = ("toujours rattaché au lanceur" if os.getppid() == mid
               else unsafe_ancestor(os.getpid()))
        if why:
            say(refused=why)
            os._exit(REFUSED)
        out = os.open(log, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        nul = os.open(os.devnull, os.O_RDONLY)
        for src, dst in ((nul, 0), (out, 1), (out, 2)):
            os.dup2(src, dst)
        os.chdir(cwd)
        if wait:
            p = subprocess.Popen(argv, env=env)
            say(pid=p.pid, start=start_time(p.pid))
            say(rc=p.wait())
            os._exit(0)
        os.set_inheritable(w, False)
        say(pid=os.getpid(), start=start_time(os.getpid()))
        os.execvpe(argv[0], argv, env)
    except BaseException as e:  # noqa: BLE001 — dernier rempart avant _exit
        say(error=f"{type(e).__name__}: {e}")
        os._exit(121)


def launch(argv: list[str], *, env: dict[str, str], cwd: str, log: str,
           wait: bool = False):
    """Lance `argv` détaché. Rend (infos, pipe) — `pipe` porte `{"rc": n}`
    en fin de commande quand `wait` est vrai.

    À appeler depuis un process mono-thread (fork) : le harnais passe par
    la ligne de commande, jamais par un import depuis ses threads."""
    r, w = os.pipe()
    mid = os.fork()
    if mid == 0:
        os.close(r)
        os.setsid()
        me = os.getpid()
        if os.fork() != 0:
            os._exit(0)
        _grandchild(w, me, argv, env, cwd, log, wait)
    os.close(w)
    os.waitpid(mid, 0)
    pipe = os.fdopen(r)
    line = pipe.readline()
    info = json.loads(line) if line else {"error": "lanceur mort sans compte rendu"}
    if "refused" in info:
        raise Refused(info["refused"])
    if "error" not in info and not wait:
        # exec réussi = pipe fermé sans second message.
        tail = pipe.readline()
        if tail:
            info = json.loads(tail)
    if "error" in info:
        raise RuntimeError(info["error"])
    return info, pipe


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("--log", help="fichier de sortie (défaut : temporaire)")
    ap.add_argument("--cwd", default=os.getcwd())
    ap.add_argument("--wait", action="store_true",
                    help="recopie la sortie et rend le code retour")
    ap.add_argument("--env-json", action="store_true",
                    help="lit l'environnement COMPLET en JSON sur stdin")
    ap.add_argument("argv", nargs=argparse.REMAINDER)
    a = ap.parse_args()
    argv = a.argv[1:] if a.argv[:1] == ["--"] else a.argv
    if not argv:
        ap.error("commande manquante")
    if a.log:
        return run(a, argv, a.log)
    fd, log = tempfile.mkstemp(prefix="ac-detach-", suffix=".log")
    os.close(fd)
    code = run(a, argv, log)
    if a.wait:  # sortie déjà recopiée
        os.unlink(log)
    return code


def run(a: argparse.Namespace, argv: list[str], log: str) -> int:
    env = json.load(sys.stdin) if a.env_json else clean_env(dict(os.environ))
    try:
        info, pipe = launch(argv, env=env, cwd=a.cwd, log=log, wait=a.wait)
    except Refused as e:
        print(f"detach: refusé — {e}", file=sys.stderr)
        return REFUSED
    except RuntimeError as e:
        print(f"detach: {e}", file=sys.stderr)
        return 121
    if not a.wait:
        print(json.dumps({**info, "log": log}))
        return 0
    print(f"detach: pid {info['pid']}, sortie : {log}", file=sys.stderr)
    with open(log, errors="replace") as out:
        while start_time(info["pid"]):
            sys.stdout.write(out.read())
            sys.stdout.flush()
            time.sleep(0.2)
        end = pipe.readline()
        sys.stdout.write(out.read())
    return int(json.loads(end)["rc"]) if end else 121


if __name__ == "__main__":
    sys.exit(main())
