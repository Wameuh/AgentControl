"""Filet de CI du contrôle de release, qui sinon ne s'exécute qu'avant une
release : il refuse de lancer un démon là où il pourrait tuer des agents
vivants, et ne laisse aucun process derrière lui.
"""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from sandbox import Sandbox  # noqa: E402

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
        # sshd réécrit son environnement pour y afficher son titre.
        with tempfile.TemporaryDirectory() as tmp:
            box = Sandbox(Path(tmp) / "bac", "test")
            p = box.spawn(["sleep", "60"], env={"PATH": "/usr/bin:/bin"},
                          cwd=box.root, log=box.logs / "sleep.log")
            self.assertTrue(p.alive())
            box.close()
            self.assertFalse(p.alive())


if __name__ == "__main__":
    unittest.main()
