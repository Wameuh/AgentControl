"""Worker et reviewer joués par l'agent factice (AC_STUB_HOOK).

Prompt sur stdin, réponse de l'agent sur stdout. Tout ce que ferait un vrai
agent passe par les vrais outils : git, agentbacklog, ac-wait, acctl, et le
serveur MCP du démon pour rendre le verdict. Seule la forge est factice.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable

SID = os.environ["AGENTCONTROL_SESSION"]
BASE = "next_release"
DEFECT = "DEFAUT"   # présent au premier jet, retiré après la première revue
HOLD = Path(os.environ["AC_FAKE_FORGE"]) / "hold-reviews"


def sh(*argv: str, cwd: str | None = None) -> str:
    r = subprocess.run(argv, cwd=cwd, capture_output=True, text=True)
    if r.returncode:
        raise RuntimeError(f"{argv}: {r.stderr.strip() or r.stdout.strip()}")
    return r.stdout.strip()


def tool(*argv: str) -> str:
    """Commande montrée au démon comme appel d'outil : c'est dans ces
    sorties, pas dans le texte de l'agent, qu'il reconnaît les PR."""
    out = sh(*argv)
    print("##tool " + json.dumps({"title": " ".join(argv), "output": out}))
    return out


def patient(what: str, attempt: Callable[[], Any]) -> Any:
    """Réessaie tant que `attempt` rend None. Un vrai agent met des secondes
    à agir ; celui-ci peut devancer ce que l'orchestrateur n'inscrit qu'après
    l'avoir lancé."""
    for _ in range(120):
        found = attempt()
        if found is not None:
            return found
        time.sleep(0.5)
    raise TimeoutError(what)


def my_item() -> dict:
    def look() -> dict | None:
        tasks = json.loads(sh("agentbacklog", "--list", "--json"))
        return next((t for t in tasks if t.get("agent_id") == SID), None)

    return patient("aucun item inscrit au nom de cette session", look)


def verdicts(pr: str) -> list[str]:
    cs = json.loads(sh("gh", "api", f"repos/example/toy/issues/{pr}/comments"))
    return [c["body"].splitlines()[0] for c in cs if c["body"].startswith("## Verdict")]


def ask_review(pr: str) -> None:
    done = len(verdicts(pr))
    sh("gh", "pr", "comment", pr, "--body", "/mr review")
    probe = (f"test $(gh api repos/example/toy/issues/{pr}/comments"
             f" | grep -o '## Verdict' | wc -l) -gt {done}")
    sh("ac-wait", "--name", f"verdict PR #{pr}", "--interval", "1", "--timeout", "300",
       "--", "bash", "-c", probe)


def start_item() -> str:
    item = my_item()
    n = item["id"]
    wt = Path(os.environ["HOME"]) / "worktrees" / f"toy-{n}"
    branch = f"feat/{n}"
    sh("git", "fetch", "-q", "origin")
    sh("git", "worktree", "add", "-q", "-b", branch, str(wt), f"origin/{BASE}")
    sh("acctl", "cwd", str(wt))
    sh("acctl", "steps", "set", "Implémenter:in_progress,Revue:todo")
    (wt / f"item-{n}.txt").write_text(f"{item['title']}\n{DEFECT}\n")
    sh("git", "add", "-A", cwd=str(wt))
    sh("git", "commit", "-q", "-m", f"feat: item {n}", cwd=str(wt))
    sh("git", "push", "-q", "-u", "origin", branch, cwd=str(wt))
    url = tool("gh", "pr", "create", "--draft", "--base", BASE, "--head", branch,
               "--title", f"feat: item {n}", "--body", f"Item {n}")
    ask_review(url.rsplit("/", 1)[1])
    return f"PR ouverte : {url}"


def on_verdict(pr: str) -> str:
    n = my_item()["id"]
    wt = Path(os.environ["HOME"]) / "worktrees" / f"toy-{n}"
    if "APPROVED" not in verdicts(pr)[-1]:
        f = wt / f"item-{n}.txt"
        f.write_text(f.read_text().replace(DEFECT, "corrigé"))
        sh("git", "commit", "-q", "-am", "fix: retour de revue", cwd=str(wt))
        sh("git", "push", "-q", cwd=str(wt))
        ask_review(pr)
        return f"PR #{pr} corrigée, nouvelle revue demandée"
    sh("gh", "pr", "ready", pr)
    tool("gh", "pr", "merge", pr, "--squash", "--delete-branch")
    sh("git", "worktree", "remove", "--force", str(wt))
    sh("acctl", "steps", "set", "Implémenter:done,Revue:done")
    sh("agentbacklog", "--done", str(n), "--agent-id", SID)
    return "done"


def mcp_call(tool: str, args: dict) -> str:
    """Appel d'outil par le serveur MCP que le démon a donné à la session."""
    srv = next(s for s in json.loads(os.environ["AC_STUB_MCP"]) if s["name"] == "agentcontrol")
    msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize",
             "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": {"name": "ac-rel-stub", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
             "params": {"name": tool, "arguments": args}}]
    p = subprocess.Popen([srv["command"], *srv["args"]], text=True,
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         env={**os.environ, **{e["name"]: e["value"] for e in srv["env"]}})
    for m in msgs:
        p.stdin.write(json.dumps(m) + "\n")
    p.stdin.flush()
    for line in p.stdout:
        r = json.loads(line)
        if r.get("id") == 2:
            p.stdin.close()
            p.wait(timeout=10)
            return json.dumps(r.get("result") or r.get("error"), ensure_ascii=False)
    raise RuntimeError("serveur MCP muet")


def review(prompt: str) -> str:
    agent = os.getppid()
    while HOLD.exists():    # le scénario arrête le démon pendant ce temps
        time.sleep(0.1)
    if os.getppid() != agent:
        return ""           # un agent mort avec son démon ne rend rien
    pr = re.search(r"REVIEWER of PR #(\d+)", prompt)[1]
    want = re.search(r"exact head ([0-9a-f]{40})", prompt)[1]
    here = sh("git", "rev-parse", "HEAD")
    diff = sh("git", "diff", f"origin/{BASE}...HEAD")
    ok = here == want and f"+{DEFECT}" not in diff
    return report("APPROVED" if ok else "CHANGES_REQUESTED",
                  f"tête relue {here}, attendue {want}, PR {pr}")


def report(verdict: str, body: str) -> str:
    def send() -> str | None:
        out = mcp_call("agentcontrol_report_verdict", {"verdict": verdict, "body": body})
        return None if "no review in progress" in out else out

    return patient("verdict refusé : revue jamais associée à cette session", send)


def main() -> None:
    prompt = sys.stdin.read()
    ping = re.search(r"verdict PR #(\d+) : OK", prompt)
    if "You are the REVIEWER of PR" in prompt:
        print(review(prompt))
    elif "## ASSIGNED ITEM" in prompt:
        print(start_item())
    elif ping:
        print(on_verdict(ping[1]))
    else:
        print("rien à faire")


if __name__ == "__main__":
    main()
