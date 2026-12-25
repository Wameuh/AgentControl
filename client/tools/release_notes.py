#!/usr/bin/env python3
"""Génère la description de la release PR : notes de version en anglais,
lisibles par des utilisateurs (sections New features / Bug fixes /
Improvements), construites à partir des sujets de squash mergés sur
next_release dans le cycle courant.

Chaque ligne est un changement vécu par l'utilisateur : jamais de
référence interne — pas de suffixe `(#NNN)`, pas de lien PR, pas d'id
backlog, pas de jargon de composant interne. Les termes techniques
visibles (noms de fonctionnalités, commandes) restent bienvenus.

Libellés anglais : le sujet de commit est rédigé en français — chaque PR
feat/fix/perf doit donc déposer sa note utilisateur anglaise dans
`client/tools/release_notes_en.txt` (lignes `<PR>: <note>`). À défaut le
sujet nettoyé est repris et un avertissement est émis sur stderr
(visible dans les logs du workflow).

Version affichée = prochaine release calculée comme release-bump
(version.yml) : borne = `bump_version.py --bound` (dernier bump déjà
release, marqueur `(reset`/revert de bump, sinon dernier tag semver) ;
niveau = mot-clé parenthésé le plus fort du range `(major)` > `(sync)`
> patch — `(minor)` déprécié = patch. La règle vit dans
bump_version.detect_level (source de vérité partagée avec release-bump).

Le bloc généré est encadré de marqueurs `release-notes:start/end` : en
mode --merge-into, seule la zone entre marqueurs est remplacée — tout
texte hors marqueurs (annotation humaine) est préservé.

Usage :
  release_notes.py [--ref HEAD] [--date YYYY-MM-DD] [--out FILE]
                   [--merge-into BODY_FILE]
"""
import argparse
import datetime
import json
import os
import re
import subprocess
import sys

from bump_version import detect_level

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

MARK_START = "<!-- release-notes:start -->"
MARK_END = "<!-- release-notes:end -->"

# Notes anglaises rédigées par PR : lignes `<PR>: <note>` dans
# release_notes_en.txt (`#` = commentaire, pas de commentaire inline).
# Clé alternative `sha:<hex>:` (préfixe ≥7 accepté) pour un commit dont
# la PR n'est pas attribuable — squash sans suffixe `(#N)` ni merge
# `Merge pull request #N`. Section optionnelle `[feat|fix|perf]` juste
# après la clé — requise pour les sujets de commit non conventionnels
# (sans préfixe feat:/fix:/perf:), seule façon de les catégoriser ;
# `skip` exclut la PR des notes (fix interne sans valeur utilisateur).
EN_NOTES = os.path.join(ROOT, "client", "tools", "release_notes_en.txt")
EN_LINE = re.compile(
    r"\s*(?:(\d+)|sha:([0-9a-fA-F]{7,40}))\s*:\s*"
    r"(?:\[(feat|fix|perf|skip)\]\s*)?(.+?)\s*$")

# type conventional -> section user-facing ; les autres types (docs,
# test, chore, ci, build, refactor, style, …) sont internes et exclus.
CATEGORIES = [
    ("feat", "New features"),
    ("fix", "Bug fixes"),
    ("perf", "Improvements"),
]

SUBJECT = re.compile(r"^(\w+)(?:\([^)]*\))?!?\s*:\s*(.+?)\s*(?:\(#(\d+)\)\s*)?$")
# Sujet sans préfixe conventional mais suffixé `(#N)` — ex. « Chat :
# sélection et copie (#276) » : la note EN balisée `[section]` peut
# quand même être reprise (sinon la PR user-facing est invisible).
FALLBACK_PR = re.compile(r"\(#(\d+)\)\s*$")
SEMVER = re.compile(r"^v\d+\.\d+\.\d+$")
# Mots-clés de bump : info pipeline, jamais montrée à l'utilisateur.
KEYWORD = re.compile(r"\s*\((?:major|minor|sync|patch)\)", re.IGNORECASE)
# Références `(#N)` internes éventuellement nichées dans le titre
# (« … (#item) (#PR) ») : le suffixe final est capturé par SUBJECT,
# ceux de l'intérieur doivent être retirés du repli sujet brut.
INNER_PR = re.compile(r"\s*\(#\d+\)")

# Bloc process interne, replié : comment la release se publie. Miroir du
# commentaire d'en-tête de auto-release-pr.yml.
PROCESS = """<details><summary>Release process (internal)</summary>

To release: mark this PR **ready** → `release-bump` pushes the version
bump (`latest tag + level`, `(sync)`/`(major)` keywords from the
cycle's commits) → the 5 checks run on the bumped head and a
`v<NEXT>-rc.<k>` tag triggers the **prerelease** build — installable from
the app via auto-update by enabling the rc channel in settings, to test
before merging → merge → `release-on-merge` tags `v<NEXT>`, dispatches
the final release build and cleans up the cycle's rc releases.

</details>"""


def git(*args):
    return subprocess.run(["git", "-C", ROOT, *args], check=True,
                          capture_output=True, text=True).stdout


def semver_tags():
    """Tags vX.Y.Z (rc exclus) du plus récent au plus ancien."""
    out = git("tag", "-l", "v*", "--sort=-version:refname")
    return [t for t in out.splitlines() if SEMVER.match(t)]


def find_bound(ref):
    """Dernier point DEJA RELEASE = commit `chore: bump version` dont le
    tag vX.Y.Z existe ; sinon dernier tag semver ; sinon None (racine).
    Borne des notes : tout ce qui n'est pas encore sorti doit être
    documenté — les marqueurs `(reset`/revert de bump ne coupent PAS la
    plage (un cycle annulé garde ses changements dans la release)."""
    for c in git("rev-list", "--grep=^chore: bump version", ref).split():
        # Dernière occurrence X.Y.Z du sujet — comme `tail -1` de
        # version.yml, les deux implémentations restent synchrones.
        v = re.findall(r"\d+\.\d+\.\d+", git("log", "-1", "--format=%s", c))
        if v and f"v{v[-1]}" in semver_tags():
            return c
    tags = semver_tags()
    return tags[0] if tags else None


def scan_bound(ref):
    """Borne du scan de mots-clés = `bump_version.py --bound` — même
    règle que release-bump (version.yml) : dernier bump déjà release,
    marqueur `(reset`/revert de bump, sinon dernier tag semver. Un bump
    annulé ne doit pas faire remonter le niveau au cycle précédent
    (incident #435/#436). Sortie vide → None (racine)."""
    out = subprocess.run(
        [sys.executable,
         os.path.join(os.path.dirname(os.path.abspath(__file__)),
                      "bump_version.py"), "--bound", ref],
        check=True, capture_output=True, text=True, cwd=ROOT).stdout
    return out.strip() or None


def bump_level(rev_range):
    # Règle mots-clés → niveau : detect_level de bump_version.py fait
    # foi (version.yml l'appelle en --detect-level) — pas de duplicata.
    return detect_level(git("log", "--format=%x1e%B", rev_range))


def next_version(rev_range):
    """Dernier tag semver + niveau ; base package.json si aucun tag."""
    tags = semver_tags()
    if tags:
        base = tags[0][1:]
    else:
        pkg = json.load(open(os.path.join(ROOT, "client", "package.json")))
        base = pkg["version"].split("-")[0]
    ma, mi, pa = (int(x) for x in base.split("."))
    level = bump_level(rev_range)
    return {
        "major": f"{ma + 1}.0.0",
        "minor": f"{ma}.{mi + 1}.0",
        "patch": f"{ma}.{mi}.{pa + 1}",
    }[level]


def english_notes():
    """{clé: (section|None, note)} depuis EN_NOTES ; {} si absent.
    Clé = numéro de PR, ou `sha:<hex>` minuscule pour un commit sans PR
    attribuable (squash sans suffixe `(#N)`)."""
    try:
        raw = open(EN_NOTES, encoding="utf-8").read().splitlines()
    except OSError:
        return {}
    out = {}
    for ln in raw:
        if (m := EN_LINE.match(ln)):
            out[m.group(1) or f"sha:{m.group(2).lower()}"] = \
                (m.group(3), m.group(4))
    return out


def note_for(en, pr, sha):
    """(section, note) EN pour une PR ou le sha du commit, sinon None —
    la note `sha:<hex>:` d'un commit ne s'applique qu'à lui."""
    if pr and (hit := en.get(pr)):
        return hit
    return next((v for k, v in en.items()
                 if k.startswith("sha:") and sha.startswith(k[4:])),
                None)


MERGE_PR = re.compile(r"^Merge pull request #(\d+)\b")


def merge_pr_map(rev_range):
    """{sha: pr} — commits apportés par un merge commit `Merge pull
    request #N` (leurs sujets ne portent pas de suffixe `(#N)`, contraire-
    ment aux squashes). Sans ça leurs sujets bruts — souvent en français —
    étaient repris tels quels et la note anglaise de la PR ne s'appliquait
    jamais."""
    out = {}
    in_range = set(git("rev-list", rev_range).split())
    for m in git("log", "--merges", "--format=%H", rev_range).split():
        g = MERGE_PR.match(git("log", "-1", "--format=%s", m))
        if not g:
            continue
        pr = g.group(1)
        inner = git("rev-list", f"{m}^2", "--not", f"{m}^1").split()
        out.update({sha: pr for sha in inner if sha in in_range})
    return out


def entries(rev_range):
    """Sujets du range (chronologique) -> {section: [(titre, pr)]}."""
    out = {name: [] for _, name in CATEGORIES}
    types = {t: name for t, name in CATEGORIES}
    en = english_notes()
    owner = merge_pr_map(rev_range)
    subjects = git("log", "--format=%H%x00%s", "--reverse",
                   rev_range).splitlines()
    seen = set()
    for line in subjects:
        sha, _, s = line.partition("\x00")
        m = SUBJECT.match(s)
        # Conventionnel = type en minuscules (« feat: », « fix(scope): ») ;
        # « Chat : … » matche SUBJECT mais n'est pas un type conventional.
        if not m or m.group(1) != m.group(1).lower():
            fb = FALLBACK_PR.search(s)
            pr = fb.group(1) if fb else None
            if (hit := note_for(en, pr, sha)):
                sec, note = hit
                if sec == "skip":
                    continue
                if sec and note and (note, pr or sha) not in seen:
                    seen.add((note, pr or sha))
                    out[types[sec]].append((note, pr))
                elif not sec:
                    print(f"release_notes: {pr or 'commit ' + sha[:7]} a "
                          f"une note anglaise sans section "
                          "[feat|fix|perf] sur un sujet non conventionnel "
                          "— ignorée", file=sys.stderr)
            continue
        if m.group(1) not in types:
            continue
        pr = m.group(3) or owner.get(sha)
        hit = note_for(en, pr, sha)
        if hit and hit[0] == "skip":
            continue
        title = (hit[1] if hit else "").strip() or None
        if title is None:
            title = INNER_PR.sub("", KEYWORD.sub("", m.group(2))).strip()
            if not title:
                continue
            title = title[0].upper() + title[1:]
            print(f"release_notes: {pr or 'commit ' + sha[:7]} sans note "
                  f"anglaise dans {os.path.relpath(EN_NOTES, ROOT)} — "
                  "sujet brut repris", file=sys.stderr)
        key = (title, pr)
        if key in seen:
            continue
        seen.add(key)
        out[types[m.group(1)]].append((title, pr))
    return out


def render(version, date, ent):
    lines = [MARK_START,
             f"## Release notes — v{version}",
             "",
             f"_Automatically generated — last updated: {date}._",
             ""]
    written = False
    for _, name in CATEGORIES:
        if not ent[name]:
            continue
        written = True
        lines.append(f"### {name}")
        # Notes 100 % utilisateur : jamais de suffixe `(#N)` ni de
        # référence interne (lien PR, id backlog, nom de composant
        # interne) — le numéro de PR ne sert qu'à la dédup/attribution.
        lines += [f"- {t}" for t, _ in ent[name]]
        lines.append("")
    if not written:
        lines += ["This release contains internal improvements and "
                  "maintenance.", ""]
    lines += [PROCESS, "", MARK_END, ""]
    return "\n".join(lines)


def merge_into(current, block):
    """Remplace la zone marquée de `current` par `block` ; si la body n'a
    pas de marqueurs (legacy ou vierge), le bloc seul fait foi."""
    i, j = current.find(MARK_START), current.find(MARK_END)
    if i == -1 or j == -1 or j < i:
        return block
    tail = current[j + len(MARK_END):]
    return current[:i] + block + (tail if tail.strip() else "")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ref", default="HEAD")
    ap.add_argument("--date", default=datetime.date.today().isoformat())
    ap.add_argument("--out", help="fichier de sortie (défaut: stdout)")
    ap.add_argument("--merge-into", metavar="FILE",
                    help="body existante : remplace la zone marquée, "
                         "préserve le contenu hors marqueurs")
    a = ap.parse_args()

    # Deux plages distinctes : les notes couvrent tout ce qui n'est pas
    # encore release (borne = dernier point réellement sorti), tandis
    # que le niveau de version suit la borne de release-bump — un
    # marqueur `(reset`/revert de bump borne le scan des mots-clés sans
    # tronquer les notes.
    bound = find_bound(a.ref)
    notes_range = f"{bound}..{a.ref}" if bound else a.ref
    kw_bound = scan_bound(a.ref)
    kw_range = f"{kw_bound}..{a.ref}" if kw_bound else a.ref
    body = render(next_version(kw_range), a.date, entries(notes_range))
    if a.merge_into:
        body = merge_into(open(a.merge_into).read(), body)
    if a.out:
        open(a.out, "w").write(body)
    else:
        sys.stdout.write(body)


if __name__ == "__main__":
    main()
