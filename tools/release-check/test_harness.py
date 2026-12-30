"""Filet de CI du contrôle de release, qui sinon ne s'exécute qu'avant une
release : il s'importe, choisit les bonnes versions, et refuse de lancer un
démon là où il pourrait tuer des agents vivants.
"""
import contextlib
import importlib
import io
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import artifacts  # noqa: E402
import release_check  # noqa: E402
from checks import FAIL, PASS, SKIP, Check, Ctx, verdict  # noqa: E402
from sandbox import LiveFleetHit, Sandbox  # noqa: E402

# Prend un nom de process, adopte les orphelins nés sous lui (comme le
# ferait un superviseur), puis demande un lancement détaché.
ADOPTER = """
import ctypes, subprocess, sys
prctl = ctypes.CDLL(None).prctl
prctl(15, sys.argv[1].encode(), 0, 0, 0)   # PR_SET_NAME
prctl(36, 1, 0, 0, 0)                      # PR_SET_CHILD_SUBREAPER
sys.exit(subprocess.run([sys.executable, sys.argv[2], "--wait", "--", "true"]).returncode)
"""
REFUSED = 120


def adopted_by(name: str, **env: str) -> int:
    return subprocess.run([sys.executable, "-c", ADOPTER, name, str(HERE / "detach.py")],
                          env={"PATH": "/usr/bin:/bin", **env}, stderr=subprocess.DEVNULL,
                          timeout=60).returncode


class Detach(unittest.TestCase):
    def test_lance_hors_de_l_arbre_appelant(self):
        r = subprocess.run([sys.executable, str(HERE / "detach.py"), "--wait", "--", "sh", "-c", "exit 7"],
                           stderr=subprocess.DEVNULL, timeout=60)
        self.assertEqual(r.returncode, 7)

    def refused(self, name: str, **env: str) -> None:
        if adopted_by("superviseur") == REFUSED:
            self.skipTest("lancé depuis une session d'agent : tout y est refusé, rien à distinguer")
        self.assertEqual(adopted_by(name, **env), REFUSED)

    def test_refuse_sous_un_demon(self):
        self.refused("agentcontrol-da")

    def test_refuse_dans_un_arbre_d_agent(self):
        self.refused("superviseur", AGENTCONTROL_AGENT_TREE="1")


class Bac(unittest.TestCase):
    def test_ferme_aussi_ce_qui_a_perdu_sa_marque(self):
        # sshd réécrit son environnement pour y afficher son titre. Ici, `env`
        # est tout ce que reçoit le process : la marque n'y est pas.
        with tempfile.TemporaryDirectory() as tmp:
            box = Sandbox(Path(tmp) / "bac", "test")
            p = box.spawn(["sleep", "60"], env={"PATH": "/usr/bin:/bin"},
                          cwd=box.root, log=box.logs / "sleep.log")
            self.assertTrue(p.alive())
            box.close()
            self.assertFalse(p.alive())


class Versions(unittest.TestCase):
    KNOWN = ["0.9.0", "0.10.3", "0.11.0-rc.9", "0.11.0-rc.38"]

    def test_derniere_stable_et_derniere_rc(self):
        self.assertEqual(sorted(reversed(self.KNOWN), key=artifacts.rank), self.KNOWN)
        self.assertEqual(artifacts.choose(self.KNOWN, "0.11.0"), ("0.10.3", "0.11.0-rc.38"))
        self.assertEqual(artifacts.choose(self.KNOWN + ["0.11.0"], "0.11.1"), ("0.11.0", None))

    def test_version_pas_encore_montee(self):
        with self.assertRaises(artifacts.Unprepared):
            artifacts.choose(self.KNOWN + ["0.11.0"], "0.11.0")


class Verdict(unittest.TestCase):
    def test_un_non_teste_n_est_pas_un_go(self):
        def of(*cases):
            return verdict([Check(1, "s", "n", st, blocking=b) for st, b in cases])
        self.assertEqual(of((PASS, True), (FAIL, False), (SKIP, False)), "GO")
        self.assertEqual(of((PASS, True), (SKIP, True)), "GO SOUS RÉSERVE")
        self.assertEqual(of((SKIP, True), (FAIL, True)), "NO-GO")


class Scenarios(unittest.TestCase):
    def test_tous_importables(self):
        for name in release_check.SCENARIOS:
            self.assertTrue(callable(importlib.import_module(f"scn_{name}").run), name)

    def test_un_scenario_qui_ne_s_importe_pas_est_un_echec(self):
        ctx = Ctx(work=HERE, candidate=HERE, previous=HERE, previous_version="0.0.0")
        with (mock.patch.dict(sys.modules, {f"scn_{release_check.ASIDE}": None}),
              contextlib.redirect_stdout(io.StringIO())):
            release_check.play(ctx, [release_check.ASIDE], SimpleNamespace(verify=str))
        self.assertEqual(verdict(ctx.checks), "NO-GO")

    def test_un_abandon_ferme_aussi_le_bac_joue_a_cote(self):
        opened, closed = threading.Event(), threading.Event()

        def scenario(ctx, name):
            if name == release_check.ASIDE:
                ctx.boxes.append(SimpleNamespace(close=closed.set))
                opened.set()
                closed.wait(5)
            else:
                opened.wait(5)
                raise LiveFleetHit("flotte touchée")

        ctx = Ctx(work=HERE, candidate=HERE, previous=HERE, previous_version="0.0.0")
        with mock.patch.object(release_check, "scenario", scenario):
            with self.assertRaises(LiveFleetHit):
                release_check.play(ctx, ["nested", release_check.ASIDE], guard=None)
        self.assertTrue(closed.is_set())


if __name__ == "__main__":
    unittest.main()
