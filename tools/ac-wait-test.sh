#!/usr/bin/env bash
# Test de tools/ac-wait — régression #425 : le worker détaché ne doit
# pas garder ouverts les fd hérités du process appelant. Un fd ≥3 vers
# le pipe de sortie du tool-call de l'agent maintient le pipe sans
# EOF → le tour ne se termine jamais (session « working » pour
# toujours, alors que devin, dont le runner ne passe pas de fd
# supplémentaire, repasse idle + état « wait »).
# Usage : bash tools/ac-wait-test.sh — requiert bash, setsid, nohup,
# timeout (coreutils — absent de macOS par défaut).
set -u
cd "$(dirname "$0")/.."
ROOT=$PWD
ACWAIT="$ROOT/tools/ac-wait"

command -v setsid >/dev/null || { echo "setsid requis"; exit 1; }
command -v timeout >/dev/null || { echo "timeout requis (coreutils)"; exit 1; }

fails=0
t() { if eval "$2" >/dev/null 2>&1; then echo "  PASS $1"; else echo "  FAIL $1"; fails=$((fails+1)); fi; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# Stub acctl : do_spawn exige `command -v acctl` ; le worker n'appelle
# acctl qu'à la notification — on annule le waiter avant qu'il n'en ait
# besoin (et la condition --until-file ne tombe jamais).
mkdir -p "$TMP/bin"
printf '#!/usr/bin/env bash\nexit 0\n' >"$TMP/bin/acctl"
chmod +x "$TMP/bin/acctl"
export PATH="$TMP/bin:$PATH"

export XDG_STATE_HOME="$TMP/state"
export AGENTCONTROL_SESSION="s-acwait-test"

echo "== fd hérités du spawn détaché (#425) =="

# Le sous-shell simule le runner d'agent : fd 3 et 4 = copies du pipe
# de sortie (stdout/stderr, eux, sont redirigés vers /dev/null et le
# log par ac-wait — les fd supplémentaires ne le sont pas). Si le
# worker en fuit un, `cat` n'a jamais d'EOF → timeout 124.
( exec 3>&1; exec 4>&1; "$ACWAIT" --name fdtest --until-file "$TMP/never.flag" --interval 5 ) \
  | timeout 15 cat >"$TMP/out"
rc=$?
t "pipe de sortie : EOF atteint (worker sans fd hérité)" '[ $rc = 0 ]'
WID=$(head -n1 "$TMP/out" 2>/dev/null)
t "waiter spawné (id w-*)" 'case "$WID" in w-*) true;; *) false;; esac'

# Le worker tourne réellement (log de poll) — pas un faux positif
# « pipe fermé car worker mort né ».
sleep 1
WLOG=$(ls "$XDG_STATE_HOME/ac-wait/$WID".log 2>/dev/null)
t "worker vivant (log de démarrage/poll)" '[ -n "$WLOG" ] && grep -qE "démarré|poll" "$WLOG"'

# Ménage : annule le waiter (.cancel + kill + .done).
[ -n "$WID" ] && "$ACWAIT" --cancel "$WID" >/dev/null 2>&1 || true

echo
if [ "$fails" = 0 ]; then echo "tous les tests passent"; else echo "$fails échec(s)"; exit 1; fi
