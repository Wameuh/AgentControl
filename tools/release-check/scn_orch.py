"""Pipeline orchestrateur de bout en bout, sur un item jouet.

File → worker → worktree → PR → revue refusée → correction → revue
approuvée → fusion → item clos → ménage. L'orchestrateur est celui du démon
candidat ; `agentbacklog`, `ac-wait`, `acctl`, git et le serveur MCP sont les
vrais ; seuls la forge (fake_gh.py) et le jugement des agents
(orch_actors.py) sont joués.
"""
from __future__ import annotations

import fcntl
import json
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

from checks import Ctx
from sandbox import HERE, Daemon, Sandbox

REPO = "example/toy"
PREFIXES = ("Backlog-W", "PRReview-")


class Pipeline:
    def __init__(self, box: Sandbox, d: Daemon, backlog: str):
        self.box, self.d = box, d
        self.forge = box.root / "forge"
        self.ws = box.root / "toy"
        self.hold = self.forge / "hold-reviews"    # tant qu'il existe, aucun verdict
        bare = self.forge / f"{REPO}.git"
        inst = d.install.dir
        py = f"exec {sys.executable} -I"
        box.script(inst / "gh", f'{py} {HERE}/fake_gh.py "$@"\n')
        box.script(inst / "agentbacklog", f'exec {backlog} "$@"\n')
        # Le démon exige un remote GitHub : git le joint « par SSH », et ce
        # faux ssh exécute la commande demandée sur le dépôt nu local.
        ssh = box.script(inst / "fake-ssh", f'cd {self.forge} && eval "exec ${{@: -1}}"\n')
        (d.home / ".gitconfig").write_text(
            f"[user]\n\tname = Agent factice\n\temail = agent@example.invalid\n"
            f"[core]\n\tsshCommand = {ssh}\n[init]\n\tdefaultBranch = main\n")
        self.env = {**d.env(), "AGENTBACKLOG_DB": str(d.home / "backlog.db"),
                    "AC_FAKE_FORGE": str(self.forge)}
        d.env_extra |= {k: self.env[k] for k in ("AGENTBACKLOG_DB", "AC_FAKE_FORGE")}
        d.env_extra["AC_STUB_HOOK"] = f"{sys.executable} -I {HERE}/orch_actors.py"

        bare.parent.mkdir(parents=True)
        (self.forge / "state.json").write_text('{"prs": [], "comments": []}')
        self.run("git", "init", "-q", "--bare", str(bare), cwd=self.forge)
        self.run("git", "clone", "-q", f"git@github.com:{REPO}.git", str(self.ws), cwd=self.forge)
        (self.ws / "AGENTS.md").write_text("# Jouet\nCible des PR : next_release.\n")
        for cmd in (["checkout", "-q", "-b", "main"], ["add", "-A"], ["commit", "-q", "-m", "base"],
                    ["branch", "next_release"], ["push", "-q", "origin", "main", "next_release"]):
            self.run("git", *cmd)
        d.write_config(backlog_orchestrator={
            "enabled": True, "poll_secs": 10, "workspace": str(self.ws),
            "worktree_dir": str(d.home / "worktrees"), "state_dir": str(d.home / "orch"),
            "agent": "stub", "max_workers": 2, "pr_review": True, "auto_patchnotes": False,
            "nudge_cooldown_secs": 60})

    def run(self, *argv: str, cwd: Path | None = None) -> str:
        r = subprocess.run(argv, cwd=cwd or self.ws, env=self.env, capture_output=True, text=True)
        if r.returncode:
            raise RuntimeError(f"{argv}: {r.stderr.strip()}")
        return r.stdout.strip()

    def add(self, title: str) -> int:
        out = self.run("agentbacklog", "--add", title, "--desc", "Item jouet.", "--no-plan", "--json")
        return json.loads(out)["id"]

    def item(self, n: int) -> dict:
        tasks = json.loads(self.run("agentbacklog", "--list", "--all", "--json"))
        return next(t for t in tasks if t["id"] == n)

    def state(self) -> dict:
        with (self.forge / "state.json").open() as f:
            fcntl.flock(f, fcntl.LOCK_SH)    # fake_gh.py le réécrit sur place
            return json.load(f)

    def pr_of(self, n: int) -> dict:
        return next((p for p in self.state()["prs"] if p["branch"] == f"feat/{n}"), {})

    def comments(self, pr: int) -> list[str]:
        return [c["body"] for c in self.state()["comments"] if c["pr"] == pr]

    def reviewer(self, n: int) -> str:
        """Session qui relit la PR de l'item sans avoir rendu son verdict,
        sinon "". Lu sur disque, donc valable démon arrêté : c'est l'état que
        trouvera le suivant."""
        f = self.d.home / "orch/orchestrator-state.json"
        reviews = json.loads(f.read_text()).get("pr_reviews", {}) if f.exists() else {}
        e = reviews.get(f"{REPO}#{self.pr_of(n).get('number')}", {})
        return e.get("sid", "") if e.get("state") == "running" else ""

    def sessions(self) -> list[str]:
        with self.d.wire() as w:
            return [s["title"] for s in w.sessions() if s["title"].startswith(PREFIXES)]

    def registry(self) -> dict[int, str]:
        with self.d.wire() as w:
            return {e["pr"]: e.get("status") for e in w.paged("pr_list_page", "prs")}

    def until(self, what: str, cond, timeout: float) -> float:
        """Attend `cond` ; rend la durée, ou lève avec l'état du pipeline."""
        t0 = time.monotonic()
        while not cond():
            if not self.d.proc.alive():
                raise RuntimeError(f"{what} : démon arrêté — {self.d.tail(5)}")
            if time.monotonic() - t0 > timeout:
                raise TimeoutError(f"{what} : rien après {timeout:.0f} s ; sessions "
                                   f"{self.sessions()} ; PR {self.state()['prs']}")
            time.sleep(0.5)
        return time.monotonic() - t0

    def within(self, timeout: float, cond) -> bool:
        """`until`, pour un contrôle : faux si rien ne vient à temps."""
        try:
            self.until("", cond, timeout)
        except TimeoutError:
            return False
        return True


def run(ctx: Ctx) -> None:
    backlog = shutil.which("agentbacklog") or str(Path.home() / ".local/bin/agentbacklog")
    if not Path(backlog).exists():
        ctx.skip("pipeline orchestrateur", "CLI agentbacklog absente")
        return
    with ctx.sandbox("orch") as box:
        d = box.daemon("orch", box.install("candidate", ctx.candidate))
        p = Pipeline(box, d, backlog)
        d.start()
        one = p.add("Premier item")
        dt = p.until("item clos", lambda: p.item(one)["status"] == "done", 300)
        ctx.fact("pipeline complet, deux tours de revue", f"{dt:.0f} s")
        outcome(ctx, p, one, "pipeline")

        # Une mise à jour du démon tombe forcément au milieu d'une revue. Le
        # reviewer est retenu jusqu'à l'arrêt ; le démon suivant doit refaire
        # la revue, qu'il relance de lui-même au bout de 2 min.
        p.hold.touch()
        two = p.add("Second item, démon redémarré en route")
        p.until("revue en cours", lambda: p.reviewer(two), 120)
        d.stop(signal.SIGTERM)
        ctx.check("pipeline : démon arrêté en pleine revue", p.reviewer(two))
        p.hold.unlink()
        d.start()
        dt = p.until("item clos après redémarrage", lambda: p.item(two)["status"] == "done", 400)
        ctx.fact("pipeline avec redémarrage du démon pendant la revue", f"{dt:.0f} s")
        outcome(ctx, p, two, "pipeline, démon redémarré pendant la revue")
        cleanup(ctx, p)

        unknown = p.forge / "unknown.log"
        ctx.check("aucun appel `gh` non prévu par la fausse forge", not unknown.exists(),
                  unknown.read_text()[:300] if unknown.exists() else "")


def outcome(ctx: Ctx, p: Pipeline, n: int, name: str) -> None:
    pr = p.pr_of(n)
    reviews = [c for c in p.comments(pr["number"]) if c.startswith("## Verdict")]
    verdicts = [c.splitlines()[0].removeprefix("## Verdict: ") for c in reviews]
    ctx.check(f"{name} : PR fusionnée après refus puis approbation",
              pr["state"] == "MERGED" and verdicts == ["CHANGES_REQUESTED", "APPROVED"],
              ", ".join(verdicts))
    ctx.check(f"{name} : chaque revue faite sur la tête exacte de la PR",
              reviews and all(map(_exact, reviews)) and pr["head"] in reviews[-1])
    # L'item est clos pendant le tour de l'agent ; le démon lit la fusion dans
    # la sortie de ses outils, donc à la fin de ce tour.
    merged = p.within(30, lambda: p.registry().get(pr["number"]) == "merged")
    ctx.check(f"{name} : registre PR à jour", merged, p.registry())


def cleanup(ctx: Ctx, p: Pipeline) -> None:
    # 240 s de grâce par worker (CLEAN_GRACE_S), même PR fusionnée.
    t0 = time.monotonic()
    gone = p.within(330, lambda: not p.sessions())
    ctx.check("ménage : sessions workers et reviewers retirées", gone,
              f"{time.monotonic() - t0:.0f} s" if gone else p.sessions())
    trees = p.run("git", "worktree", "list").splitlines()
    ctx.check("ménage : aucun worktree laissé", len(trees) == 1, trees[1:] or "")


def _exact(comment: str) -> bool:
    words = comment.replace(",", " ").split()
    return words[words.index("relue") + 1] == words[words.index("attendue") + 1]
