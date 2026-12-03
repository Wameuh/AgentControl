#!/usr/bin/env bash
# Test de tools/tag_release_gap.py — détection « tag sans release ».
# Un faux `gh` (stub) sert des fixtures JSON : releases, tags et dates
# de commits. On vérifie les règles : release existante, rc max par
# version, borne de cycle (postérieure à la dernière stable), grâce.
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
# Modes : `release list …` → releases.json ; `api repos/R/tags…` →
# tags.json ; `api repos/R/commits/<sha>` → dates.json[sha].
mkdir -p "$TMP/bin" "$TMP/case"
cat >"$TMP/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -u
if [ "${1:-}" = "release" ]; then
  cat "$STUB_DIR/releases.json"; exit 0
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
BOUND="$(D '10 days ago')"        # dernière stable publiée
PRE="$(D '20 days ago')"          # avant la borne → hors cycle
OLD="$(D '2 days ago')"           # cycle courant, hors grâce
GRACE="$(D '30 minutes ago')"     # dans la grâce

# releases.json : stable v1.0.0 (borne) + rc.18 publiée (prerelease)
cat >"$STUB_DIR/releases.json" <<EOF
[
  {"tagName":"v1.1.0-rc.18","isPrerelease":true,"publishedAt":"$(D '1 day ago')"},
  {"tagName":"v1.0.0","isPrerelease":false,"publishedAt":"$BOUND"}
]
EOF

cat >"$STUB_DIR/dates.json" <<EOF
{
  "shaA":"$PRE",
  "shaB":"$PRE",
  "shaC":"$OLD",
  "shaD":"$OLD",
  "shaE":"$OLD",
  "shaF":"$OLD",
  "shaG":"$OLD",
  "shaH":"$GRACE"
}
EOF

# Scénario 1 : rc.22 est le max rc et tombe DANS la grâce → les rc
# plus anciens (rc.21 sans release) sont supplantés, seul le stable
# v1.1.0 est signalé.
cat >"$STUB_DIR/tags.json" <<EOF
[
  {"name":"v1.0.0","commit":{"sha":"shaA"}},
  {"name":"v0.2.3","commit":{"sha":"shaB"}},
  {"name":"v1.1.0","commit":{"sha":"shaC"}},
  {"name":"v1.1.0-rc.17","commit":{"sha":"shaD"}},
  {"name":"v1.1.0-rc.18","commit":{"sha":"shaE"}},
  {"name":"v1.1.0-rc.21","commit":{"sha":"shaF"}},
  {"name":"v1.1.0-rc.22","commit":{"sha":"shaH"}}
]
EOF

OUT=$(python3 "$TOOL" 2>/dev/null)
RC=$?

echo "scénario 1 — rc max dans la grâce :"
printf '%s\n' "$OUT" | sed 's/^/  /'
t "exit 0" "[ $RC -eq 0 ]"
t "stable du cycle sans release signalé" "printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0'"
t "rc max en grâce non signalé (rc.22)" "! printf '%s\n' \"\$OUT\" | grep -q 'rc.22'"
t "rc plus ancien non signalé (rc.21 supplanté par rc.22)" "! printf '%s\n' \"\$OUT\" | grep -q 'rc.21'"
t "rc publié non signalé (rc.18 a une release)" "! printf '%s\n' \"\$OUT\" | grep -q 'rc.18'"
t "stable pré-cycle non signalé (v0.2.3 avant la borne)" "! printf '%s\n' \"\$OUT\" | grep -q 'v0.2.3'"
t "stable publié non signalé (v1.0.0)" "! printf '%s\n' \"\$OUT\" | grep -q '^v1.0.0$'"
t "exactement 1 écart" "[ \"\$(printf '%s\n' \"\$OUT\" | grep -c .)\" = 1 ]"

# Scénario 2 : sans rc.22, rc.21 redevient le max → signalé.
cat >"$STUB_DIR/tags.json" <<EOF
[
  {"name":"v1.0.0","commit":{"sha":"shaA"}},
  {"name":"v1.1.0","commit":{"sha":"shaC"}},
  {"name":"v1.1.0-rc.21","commit":{"sha":"shaF"}}
]
EOF

OUT=$(python3 "$TOOL" 2>/dev/null)

echo "scénario 2 — rc max hors grâce sans release :"
printf '%s\n' "$OUT" | sed 's/^/  /'
t "stable + rc.max signalés" "printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0' && printf '%s\n' \"\$OUT\" | grep -qx 'v1.1.0-rc.21'"
t "exactement 2 écarts" "[ \"\$(printf '%s\n' \"\$OUT\" | grep -c .)\" = 2 ]"

echo
if [ "$fails" -eq 0 ]; then echo "OK — tous les tests passent"; else echo "$fails échec(s)"; exit 1; fi
