"""Cadre des scénarios : contexte partagé, verdicts et rapport."""
from __future__ import annotations

import functools
import json
import re
import subprocess
import time
import traceback
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any, Callable

from sandbox import Sandbox

PASS, FAIL, SKIP = "PASS", "FAIL", "NON TESTÉ"

SURFACES = {
    1: "Compatibilité versions mixtes",
    2: "Self-update et retour arrière",
    3: "Cycle de vie des sessions",
    4: "Pipeline orchestrateur",
    5: "Persistance et migration",
    6: "Client",
}


@dataclass
class Check:
    surface: int
    scenario: str
    name: str
    status: str
    detail: str = ""
    # Un échec bloque la release, sauf s'il est classé tolérable ICI, à
    # l'écriture du test — pas après coup, au vu du résultat.
    blocking: bool = True


@dataclass
class Ctx:
    """Artefacts sous test. `previous` = dernière release stable,
    `published` = dernière pré-release publiée (cible des self-updates)."""
    work: Path
    candidate: Path
    previous: Path
    previous_version: str
    published_version: str | None = None
    options: dict[str, Any] = field(default_factory=dict)
    checks: list[Check] = field(default_factory=list)
    facts: dict[str, Any] = field(default_factory=dict)
    # Sortie à l'écran ; un scénario joué à côté des autres met la sienne de côté.
    say: Callable[[str], None] = functools.partial(print, flush=True)
    # Bacs ouverts, tous scénarios confondus : un abandon les ferme tous.
    boxes: list[Sandbox] = field(default_factory=list)
    _scope: tuple[int, str] = (0, "")

    @property
    def legacy(self) -> bool:
        """Version précédente d'avant la 0.11 : ni jeton TCP, ni release
        signée, ni ancien binaire gardé en cache."""
        return version_key(self.previous_version) < (0, 11)

    def scope(self, surface: int, scenario: str) -> None:
        self._scope = (surface, scenario)

    def check(self, name: str, ok: Any, detail: Any = "", *,
              blocking: bool = True, surface: int | None = None) -> bool:
        c = Check(surface or self._scope[0], self._scope[1], name,
                  PASS if ok else FAIL, str(detail)[:600], blocking)
        self.checks.append(c)
        self.say(f"  {c.status:4} {name}" + (f" — {c.detail}" if c.detail else ""))
        return bool(ok)

    def skip(self, name: str, why: str, *, surface: int | None = None,
             blocking: bool = True) -> None:
        self.checks.append(Check(surface or self._scope[0], self._scope[1], name,
                                 SKIP, why, blocking))
        self.say(f"  {SKIP} {name} — {why}")

    def refused(self, name: str, client: Callable[[], subprocess.CompletedProcess],
                needle: str, *, surface: int | None = None) -> None:
        """Le client doit être refusé vite et clairement : ni attente
        infinie, ni faux succès."""
        t0 = time.monotonic()
        try:
            r = client()
        except subprocess.TimeoutExpired:
            self.check(name, False, "le client reste pendu", surface=surface)
            return
        dt, out = time.monotonic() - t0, last_line(r)
        self.check(name, r.returncode != 0 and dt < 15 and needle in r.stderr + r.stdout,
                   f"{dt:.1f} s, rc={r.returncode} : {out[:160]}", surface=surface)

    def fact(self, key: str, value: Any) -> None:
        """Mesure rapportée telle quelle, sans verdict."""
        self.facts[key] = value
        self.say(f"  ·    {key} = {value}")

    def sandbox(self, name: str) -> "ScopedSandbox":
        return ScopedSandbox(self, name)


def last_line(r: subprocess.CompletedProcess) -> str:
    """Conclusion d'un client ; ses lignes de journal la précèdent."""
    return ((r.stderr.strip() or r.stdout.strip()).splitlines() or [""])[-1]


def failure(r: subprocess.CompletedProcess) -> str:
    """Détail d'un client qui devait réussir : rien, sauf s'il a échoué."""
    return last_line(r)[:160] if r.returncode else ""


def old_client(ctx: Ctx, name: str, client: Callable[[], subprocess.CompletedProcess],
               *, surface: int | None = None) -> None:
    """Client de la release précédente par TCP ou SSH. Avant la 0.11 il n'a
    pas de jeton et doit être refusé (rupture assumée, #410) ; depuis, il
    doit se connecter."""
    if ctx.legacy:
        ctx.refused(f"{name} : refus net, faute de jeton", client, "auth-required",
                    surface=surface)
        return
    r = client()
    ctx.check(name, r.returncode == 0, failure(r), surface=surface)


def version_key(v: str) -> tuple[int, ...]:
    return tuple(int(n) for n in re.findall(r"\d+", v.split("-")[0])[:3])


class ScopedSandbox:
    """Bac fermé quoi qu'il arrive, scénario réussi ou non."""

    def __init__(self, ctx: Ctx, name: str):
        self.ctx = ctx
        self.name = name
        run_id = f"{name}-{time.time_ns():x}"
        self.box = Sandbox(ctx.work / name, run_id)

    def __enter__(self) -> Sandbox:
        self.ctx.boxes.append(self.box)
        return self.box

    def __exit__(self, *_: object) -> None:
        self.box.close()
        self.ctx.boxes.remove(self.box)


def run_scenario(ctx: Ctx, name: str, surface: int,
                 fn: Callable[[Ctx], None]) -> None:
    ctx.say(f"\n== {name} — {SURFACES[surface]}")
    ctx.scope(surface, name)
    t0 = time.monotonic()
    try:
        fn(ctx)
    except Exception as e:  # noqa: BLE001 — un scénario cassé = un échec visible
        ctx.say(traceback.format_exc())
        ctx.check("scénario mené à terme", False, f"{type(e).__name__}: {e}")
    ctx.facts[f"durée {name}"] = f"{time.monotonic() - t0:.0f} s"


def verdict(checks: list[Check]) -> str:
    """GO, GO SOUS RÉSERVE (parties bloquantes non testées) ou NO-GO."""
    if any(c.status == FAIL and c.blocking for c in checks):
        return "NO-GO"
    if any(c.status == SKIP and c.blocking for c in checks):
        return "GO SOUS RÉSERVE"
    return "GO"


def _cell(s: str) -> str:
    return s.replace("|", "\\|").replace("\n", " ")


def markdown(ctx: Ctx, header: dict[str, str]) -> str:
    out = ["# Contrôle de release", ""]
    out += [f"- **{k}** : {v}" for k, v in header.items()]
    out += ["", f"**Verdict automatique : {verdict(ctx.checks)}**", "",
            "| Surface | Scénario | Test | Résultat | Détail |",
            "|---|---|---|---|---|"]
    for c in sorted(ctx.checks, key=lambda c: c.surface):
        st = c.status if c.status != FAIL else (
            "**FAIL**" if c.blocking else "FAIL (tolérable)")
        out.append(f"| {c.surface}. {SURFACES[c.surface]} | {c.scenario} | "
                   f"{_cell(c.name)} | {st} | {_cell(c.detail)} |")
    out += ["", "## Mesures", "", "| Mesure | Valeur |", "|---|---|"]
    out += [f"| {_cell(str(k))} | {_cell(str(v))} |" for k, v in ctx.facts.items()]
    return "\n".join(out) + "\n"


def write_report(ctx: Ctx, out: Path, header: dict[str, str]) -> Path:
    out.mkdir(parents=True, exist_ok=True)
    (out / "report.json").write_text(json.dumps(
        {"header": header, "verdict": verdict(ctx.checks),
         "checks": [asdict(c) for c in ctx.checks], "facts": ctx.facts},
        ensure_ascii=False, indent=1))
    md = out / "report.md"
    md.write_text(markdown(ctx, header))
    return md
