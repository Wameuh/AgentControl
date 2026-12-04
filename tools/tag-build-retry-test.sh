#!/usr/bin/env bash
# Test de tools/tag_build_retry.sh — décision de re-run auto des
# builds de tag (filet tag-release-guard.yml).
# Un faux `gh` (stub) applique le --jq reçu à des fixtures : run.json
# (run_attempt) et jobs.json (jobs failed/cancelled + runner_name).
# Couvre : capacité seule → retry ; échec réel seul → skip ; mixte
# capacité + échec réel → skip ; plafond 3 re-runs → skip ; aucun job
# failed → skip ; cancelled AVEC runner (cancel manuel) → skip.
# Usage : bash tools/tag-build-retry-test.sh — requiert bash, jq.
set -u
cd "$(dirname "$0")/.."
ROOT=$PWD
TOOL="$ROOT/tools/tag_build_retry.sh"

command -v jq >/dev/null || { echo "jq requis"; exit 1; }

fails=0
t() { if eval "$2" >/dev/null 2>&1; then echo "  PASS $1"; else echo "  FAIL $1"; fails=$((fails+1)); fi; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# --- stub gh ----------------------------------------------------------------
# `api <url> [--jq prog]` : url */jobs* → jobs.json, */actions/runs/N
# (sans /jobs) → run.json ; le --jq est appliqué comme le vrai gh.
mkdir -p "$TMP/bin" "$TMP/case"
cat >"$TMP/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -u
[ "${1:-}" = "api" ] || { echo "stub gh: mode inconnu '$*'" >&2; exit 1; }
shift
url=""; jqprog=""
while [ $# -gt 0 ]; do
  case "$1" in
    --jq) jqprog=$2; shift 2 ;;
    -*)   shift ;;
    *)    url=$1; shift ;;
  esac
done
case "$url" in
  *"/jobs"*) src="$STUB_DIR/jobs.json" ;;
  *"/actions/runs/"*) src="$STUB_DIR/run.json" ;;
  *) echo "stub gh: endpoint inconnu '$url'" >&2; exit 1 ;;
esac
[ -f "$src" ] || { echo "stub gh: fixture absente $src" >&2; exit 1; }
if [ -n "$jqprog" ]; then jq -r "$jqprog" "$src"; else cat "$src"; fi
EOF
chmod +x "$TMP/bin/gh"
export PATH="$TMP/bin:$PATH"
export STUB_DIR="$TMP/case"
export GH_REPO="acme/widgets"
export RUN_ID=12345

# Fixture helpers : run_attempt + liste de jobs "name|conclusion|runner"
mkrun() { printf '{"run_attempt":%s}\n' "$1" >"$STUB_DIR/run.json"; }
mkjobs() {
  {
    printf '{"jobs":['
    first=1
    while IFS='|' read -r nm co rn; do
      [ -n "$nm" ] || continue
      rn_json="null"; [ "$rn" != "-" ] && rn_json="\"$rn\""
      [ $first -eq 0 ] && printf ','
      first=0
      printf '{"name":"%s","conclusion":"%s","runner_name":%s}' "$nm" "$co" "$rn_json"
    done
    printf ']}\n'
  } >"$STUB_DIR/jobs.json"
}

run_tool() { bash "$TOOL" "$RUN_ID"; }

echo "cas 1 — capacité seule (job annulé sans runner) :"
mkrun 1
mkjobs <<'EOF'
client-macos|cancelled|-
daemon-linux|success|GitHub Actions 1
release|skipped|-
EOF
OUT=$(run_tool)
echo "  $OUT"
t "retry attempt 1" "printf '%s' \"\$OUT\" | grep -q '^retry	1$'"

echo "cas 2 — échec réel seul :"
mkrun 1
mkjobs <<'EOF'
daemon-linux|failure|GitHub Actions 9
client|success|GitHub Actions 8
EOF
OUT=$(run_tool)
echo "  $OUT"
t "skip (pas de signature plateforme)" "printf '%s' \"\$OUT\" | grep -q '^skip'"

echo "cas 3 — mixte : capacité + échec réel → pas de re-run :"
mkrun 2
mkjobs <<'EOF'
client-macos|cancelled|-
daemon-linux (ubuntu-latest, x86_64)|failure|GitHub Actions 9
client-android|success|GitHub Actions 8
EOF
OUT=$(run_tool)
echo "  $OUT"
t "skip (échec réel bloque)" "printf '%s' \"\$OUT\" | grep -q 'échec réel'"

echo "cas 4 — plafond : attempt 4 → skip :"
mkrun 4
mkjobs <<'EOF'
client-macos|cancelled|-
EOF
OUT=$(run_tool)
echo "  $OUT"
t "skip (plafond 3 re-runs)" "printf '%s' \"\$OUT\" | grep -q 'plafond'"

echo "cas 5 — aucun job failed/cancelled :"
mkrun 1
mkjobs <<'EOF'
daemon-linux|success|GitHub Actions 1
client|success|GitHub Actions 2
EOF
OUT=$(run_tool)
echo "  $OUT"
t "skip (run propre)" "printf '%s' \"\$OUT\" | grep -q '^skip'"

echo "cas 6 — cancelled AVEC runner (cancel manuel) + runnerless :"
mkrun 1
mkjobs <<'EOF'
client-macos|cancelled|GitHub Actions 7
client-android|cancelled|-
EOF
OUT=$(run_tool)
echo "  $OUT"
t "skip (le cancelled-sur-runner compte comme réel)" "printf '%s' \"\$OUT\" | grep -q 'échec réel'"

echo "cas 7 — attempt 3 encore dans le plafond :"
mkrun 3
mkjobs <<'EOF'
client-macos|failure|-
EOF
OUT=$(run_tool)
echo "  $OUT"
t "retry attempt 3" "printf '%s' \"\$OUT\" | grep -q '^retry	3$'"

echo
if [ "$fails" -eq 0 ]; then echo "OK — tous les tests passent"; else echo "$fails échec(s)"; exit 1; fi
