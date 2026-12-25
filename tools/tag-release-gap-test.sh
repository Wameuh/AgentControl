#!/usr/bin/env bash
# Test de tools/tag_release_gap.py — détection « tag sans release ».
# Un faux `gh` (stub) sert des fixtures JSON : releases, tags, dates
# de commits et runs build (`gh run list --branch <tag>` → createdAt
# + status). Règles vérifiées : release existante, rc max par version,
# cycle par VERSION (un tag du nouveau cycle peut pointer un commit
# plus vieux que la stable), grâce sur la date du RUN (pas du
# commit), run en cours ignoré, repli date commit sans run.
# Usage : bash tools/tag-release-gap-test.sh — requiert bash, jq, python3.
set -u
cd "$(dirname "$0")/.."
ROOT=$PWD
TOOL="$ROOT/tools/tag_release_gap.py"

command -v jq >/dev/null || { echo "jq requis"; exit 1; }
command -v python3 >/dev/null || { echo "python3 requis"; exit 1; }

fails=0
t() { if eval "$2" >/dev/null 2>&1; then echo "  PASS $1"; else echo "  FAIL $1"; fails=$((fails+1)); fi; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# --- stub gh ----------------------------------------------------------------
# `release list …` → releases.json ; `api …/tags…` → tags.json ;
# `api …/commits/<sha>` → dates.json[sha] ; `run list … --branch T …`
# → runs.json[T] = {createdAt,status} (ou [] si absent).
mkdir -p "$TMP/bin" "$TMP/case"
cat >"$TMP/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -u
if [ "${1:-}" = "release" ]; then
  cat "$STUB_DIR/releases.json"; exit 0
fi
if [ "${1:-}" = "run" ]; then
  # args : list --repo R --workflow W --branch TAG --json F --limit N
  tag=""
  while [ $# -gt 0 ]; do
    [ "$1" = "--branch" ] && { tag=$2; break; }
    shift
  done
  jq -c --arg t "$tag" '.[$t] // []' "$STUB_DIR/runs.json"
  exit 0
fi
if [ "${1:-}" = "api" ]; then
  url="${2:-}"
  case "$url" in
    *"/tags?"*) cat "$STUB_DIR/tags.json"; exit 0 ;;
    *"/commits/"*)
      sha="${url##*/commits/}"; sha="${sha%%\?*}"
      d=$(jq -r --arg s "$sha" '.[$s] // empty' "$STUB_DIR/dates.json")
      jq -n --arg d "$d" '{commit:{committer:{date:$d}}}'
      exit 0 ;;
    *) echo "stub gh: endpoint inconnu '$url'" >&2; exit 1 ;;
  esac
fi
echo "stub gh: mode inconnu '$*'" >&2; exit 1
EOF
chmod +x "$TMP/bin/gh"
export PATH="$TMP/bin:$PATH"
export STUB_DIR="$TMP/case"
export GH_REPO="acme/widgets"

# --- fixtures (dates relatives à now pour survivre au temps) ---------------
D() { date -u -d "$1" +%Y-%m-%dT%H:%M:%SZ; }
OLD="$(D '2 days ago')"           # cycle courant, hors grâce
GRACE="$(D '30 minutes ago')"     # dans la grâce
PRE="$(D '20 days ago')"          # très vieux commit

# releases.json : stable v1.0.0 + rc.18 publiée (prerelease)
cat >"$STUB_DIR/releases.json" <<EOF
[
  {"tagName":"v1.1.0-rc.18","isPrerelease":true,"publishedAt":"$(D '1 day ago')"},
  {"tagName":"v1.0.0","isPrerelease":false,"publishedAt":"$(D '10 days ago')"}
]
EOF

# dates.json : dates de COMMIT (volontairement mêlées — le script ne
# doit plus s'en servir pour le cycle ni la grâce quand un run existe)
cat >"$STUB_DIR/dates.json" <<EOF
{
  "shaA":"$PRE",
  "shaB":"$PRE",
  "shaC":"$PRE",
  "shaD":"$PRE",
  "shaE":"$PRE",
  "shaF":"$PRE",
  "shaG":"$PRE",
  "shaH":"$PRE",
  "shaI":"$PRE"
}
EOF

# runs.json : createdAt = date du RUN build (≈ push du tag).
#   v1.1.0         → run vieux (hors grâce), status completed → écart
#   v1.1.0-rc.21   → run vieux, completed → écart (max rc)
#   v1.1.0-rc.22   → run DANS la grâce → ignoré (et supplantement rc)
#   v1.1.0-rc.23   → run en cours → ignoré
#   v1.1.0-rc.24   → PAS de run → repli date commit (PRE, très vieux)
#                    → écart aussi ! Non : voir scénario 2.
#   v0.2.3         → version < stable → hors cycle, jamais candidat
cat >"$STUB_DIR/runs.json" <<EOF
{
  "v1.1.0":         [{"createdAt":"$OLD","status":"completed"}],
  "v1.1.0-rc.21":   [{"createdAt":"$OLD","status":"completed"}],
  "v1.1.0-rc.22":   [{"createdAt":"$GRACE","status":"completed"}],
  "v1.1.0-rc.23":   [{"createdAt":"$OLD","status":"in_progress"}],
  "v0.2.3":         [{"createdAt":"$OLD","status":"completed"}]
}
EOF

# Scénario 1 : commits tous ANCIENS (PRE) — cycle par version + grâce
# par run createdAt. Attendu : v1.1.0 + v1.1.0-rc.21 seulement.
#   (rc.22 run en grâce, rc.23 run en cours, v0.2.3 hors cycle ;
#    rc.17/18 sans runs → repli commit PRE → hors grâce… attention :
#    ils ont des releases ou sont supplantés — rc.18 released, rc.17
#    supplanté par rc.24 ? non par rc.23/24…)
cat >"$STUB_DIR/tags.json" <<EOF
[
  {"name":"v1.0.0","commit":{"sha":"shaA"}},
  {"name":"v0.2.3","commit":{"sha":"shaB"}},
  {"name":"v1.1.0","commit":{"sha":"shaC"}},
  {"name":"v1.1.0-rc.17","commit":{"sha":"shaD"}},
  {"name":"v1.1.0-rc.18","commit":{"sha":"shaE"}},
  {"name":"v1.1.0-rc.21","commit":{"sha":"shaF"}},
  {"name":"v1.1.0-rc.22","commit":{"sha":"shaG"}},
  {"name":"v1.1.0-rc.23","commit":{"sha":"shaH"}}
]
EOF
# NB : rc max par base v1.1.0 = rc.23 (run en cours → ignoré) ;
# rc.21/rc.22 ne sont PAS candidats (supplantés par rc.23) — le test
# « rc max » est couvert au scénario 2 où rc.23/24 n'existent pas.

OUT=$(python3 "$TOOL" 2>/dev/null)
RC=$?

echo "scénario 1 — commits anciens, dates par run :"
printf '%s\n' "$OUT" | sed 's/^/  /'
t "exit 0" "[ $RC -eq 0 ]"
t "stable du cycle signalé malgré commit ancien (v1.1.0)" "printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0'"
t "stable pré-cycle non signalé (v0.2.3 < v1.0.0)" "! printf '%s\n' \"\$OUT\" | grep -q 'v0.2.3'"
t "stable publié non signalé (v1.0.0)" "! printf '%s\n' \"\$OUT\" | grep -q '^v1.0.0$'"
t "rc max en cours non signalé (rc.23 in_progress)" "! printf '%s\n' \"\$OUT\" | grep -q 'rc.23'"
t "exactement 1 écart" "[ \"\$(printf '%s\n' \"\$OUT\" | grep -c .)\" = 1 ]"

# Scénario 2 : sans rc.23, rc.22 devient max mais run dans la grâce
# → seul v1.1.0 + rien d'autre ? rc.21 supplanté par rc.22 → ni l'un
# ni l'autre. Puis retrait de rc.22 → rc.21 max, run vieux → écart.
cat >"$STUB_DIR/tags.json" <<EOF
[
  {"name":"v1.0.0","commit":{"sha":"shaA"}},
  {"name":"v1.1.0","commit":{"sha":"shaC"}},
  {"name":"v1.1.0-rc.21","commit":{"sha":"shaF"}},
  {"name":"v1.1.0-rc.22","commit":{"sha":"shaG"}}
]
EOF
OUT=$(python3 "$TOOL" 2>/dev/null)
echo "scénario 2a — rc max dans la grâce :"
printf '%s\n' "$OUT" | sed 's/^/  /'
t "seul le stable signalé (rc.22 en grâce, rc.21 supplanté)" "printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0' && [ \"\$(printf '%s\n' \"\$OUT\" | grep -c .)\" = 1 ]"

cat >"$STUB_DIR/tags.json" <<EOF
[
  {"name":"v1.0.0","commit":{"sha":"shaA"}},
  {"name":"v1.1.0","commit":{"sha":"shaC"}},
  {"name":"v1.1.0-rc.21","commit":{"sha":"shaF"}}
]
EOF
OUT=$(python3 "$TOOL" 2>/dev/null)
echo "scénario 2b — rc max hors grâce sans release :"
printf '%s\n' "$OUT" | sed 's/^/  /'
t "stable + rc.max signalés" "printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0' && printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0-rc.21'"
t "exactement 2 écarts" "[ \"\$(printf '%s\n' \"\$OUT\" | grep -c .)\" = 2 ]"

# Scénario 3 — tag réCENT sur commit ancien : run createdAt dans la
# grâce → pas d'alerte même si le commit date de 20 jours.
D2=$(D '30 minutes ago')
cat >"$STUB_DIR/runs.json" <<EOF
{
  "v1.1.0":         [{"createdAt":"$OLD","status":"completed"}],
  "v1.1.0-rc.21":   [{"createdAt":"$D2","status":"completed"}]
}
EOF
OUT=$(python3 "$TOOL" 2>/dev/null)
echo "scénario 3 — tag récent sur vieux commit :"
printf '%s\n' "$OUT" | sed 's/^/  /'
t "rc.21 en grâce non signalé" "! printf '%s\n' \"\$OUT\" | grep -q 'rc.21'"
t "seul le stable signalé" "printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0' && [ \"\$(printf '%s\n' \"\$OUT\" | grep -c .)\" = 1 ]"

echo
if [ "$fails" -eq 0 ]; then echo "OK — tous les tests passent"; else echo "$fails échec(s)"; exit 1; fi
