#!/usr/bin/env bash
# tag_build_retry.sh <run_id> [repo] — décide si un run `build` de tag
# v* peut être relancé automatiquement (filet tag-release-guard.yml,
# incident #414 : job macos jamais pourvu de runner → release skipped
# en silence, capacité macOS arm64 actions/runner#4833).
#
# Critères (tous requis) :
#   - run_attempt <= 3 → plafond de 3 re-runs (le backoff 5/10/15 min
#     est appliqué par le workflow appelant) ;
#   - au moins un job cancelled/failure SANS runner_name — signature
#     de l'annulation plateforme (jamais assigné) ;
#   - AUCUN job cancelled/failure AVEC runner_name : un échec réel
#     coexistant (fail-fast de matrix, compile error, cancel manuel)
#     ne doit JAMAIS être rejoué — le run reste rouge et visible.
#
# Sortie : « retry<TAB><attempt> » ou « skip<TAB><raison> » ; exit 0.
# Appelle `gh api` (GH_TOKEN requis, repo via $2/GH_REPO/GITHUB_REPOSITORY).
set -euo pipefail

RUN_ID="${1:?usage: tag_build_retry.sh <run_id> [repo]}"
REPO="${2:-${GH_REPO:-${GITHUB_REPOSITORY:-}}}"
if [ -z "$REPO" ]; then
  printf 'skip\trepo inconnu\n'
  exit 0
fi

attempt=$(gh api "repos/$REPO/actions/runs/$RUN_ID" --jq '.run_attempt')
if [ "$attempt" -gt 3 ]; then
  printf 'skip\tplafond de 3 re-runs atteint (attempt %s)\n' "$attempt"
  exit 0
fi

# Jobs failed/cancelled : nom + runner_name (« » = jamais assigné).
jobs=$(gh api "repos/$REPO/actions/runs/$RUN_ID/jobs?per_page=100" \
  --paginate \
  --jq '.jobs[] | select(.conclusion == "cancelled" or .conclusion == "failure") | [.name, (.runner_name // "")] | @tsv')

stuck=$(printf '%s\n' "$jobs" | awk -F'\t' '$2 == "" {print $1}')
real=$(printf '%s\n' "$jobs" | awk -F'\t' '$2 != "" {print $1}')

if [ -z "$stuck" ]; then
  printf 'skip\taucun job sans runner — pas de signature plateforme\n'
  exit 0
fi
if [ -n "$real" ]; then
  printf 'skip\téchec réel sur runner coexistant : %s\n' \
    "$(printf '%s\n' "$real" | paste -sd' ' -)"
  exit 0
fi
printf 'retry\t%s\n' "$attempt"
