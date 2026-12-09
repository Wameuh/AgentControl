#!/bin/sh
# Test de l'installateur pair.sh — INSTALL_SH est EXTRAIT du code Rust
# (const r#"…"# dans src-tauri/src/commands/pair.rs) pour tester la
# logique réelle, pas une copie :
#   - pair.sh CRLF pré-existant (repro du bug : shebang `#!/bin/sh\r`
#     → « cannot execute: required file not found ») → réécrit en LF
#     exécutable, même si le marqueur de version est déjà à jour ;
#   - pair.sh « version courante » mais tronqué / non exécutable →
#     réécrit ;
#   - écriture atomique : tmp + mv, aucun pair.sh.tmp.* résiduel, pas
#     de fichier final partiel pris pour valide ;
#   - pair.sh sain à version courante → conservé (pas de réécriture).
# HERMÉTIQUE : le script généré est tronqué juste après l'auto-test
# `--selftest` — la suite d'INSTALL_SH (scan /etc/ssh, écriture
# authorized_keys, crontab) n'est jamais exécutée, la crontab réelle
# de la machine ne peut pas être touchée.
# Usage : sh tests/pair-install-test.sh — requiert sh, sed, awk, mktemp.
set -u
cd "$(dirname "$0")/.."

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
export HOME="$TMP/home"
mkdir -p "$HOME/.ssh" "$HOME/.agentcontrol"
D="$HOME/.agentcontrol"
PAIR_SRC="$PWD/src-tauri/pair.sh"
PVER=$(sed -n 's/^# ac-pair-version: \([0-9]*\).*/\1/p' "$PAIR_SRC" | head -n1)
CR=$(printf '\r')

fails=0
ok() { if [ "$1" = 0 ]; then echo "  PASS $2"; else echo "  FAIL $2"; fails=$((fails+1)); fi; }

# --- extraction d'INSTALL_SH depuis pair.rs -------------------------
awk '
  /^const INSTALL_SH: &str = r#"/ { sub(/^.*r#"/, ""); print; p=1; next }
  p && /^"#;$/ { exit }
  p { print }
' src-tauri/src/commands/pair.rs > "$TMP/install.tpl"
grep -q '@PAIRSH@' "$TMP/install.tpl"
ok $? "INSTALL_SH extrait de pair.rs"

# Contenu pair.sh normalisé LF (ce que normalize_lf produit côté Rust)
tr -d '\r' < "$PAIR_SRC" > "$TMP/pair-lf.sh"

# Génère le script d'install final pour un contenu pair.sh donné —
# tronqué après l'auto-test --selftest (exit 0) : hermétique, jamais
# de scan /etc/ssh ni de crontab.
gen_install() { # $1 = fichier contenant le contenu pair.sh
  sed -e "s/@PVER@/$PVER/g" -e 's/@TTL@/300/g' -e 's/@RPORT@/7331/g' \
      -e 's/@KB64@/QUJD/g' "$TMP/install.tpl" > "$TMP/install.subst"
  awk -v pf="$1" '
    /^@PAIRSH@$/ { while ((getline l < pf) > 0) print l; next }
    { print }
    /pair\.sh" --selftest/ { print "exit 0"; exit }
  ' "$TMP/install.subst" > "$TMP/install.final"
}

# Lance l'install ; sort 1 si le script a émis err:pairsh.
run_install() {
  sh "$TMP/install.final" > "$TMP/out" 2>&1
  ! grep -q 'err:pairsh' "$TMP/out"
}

pairsh_exec_ok() { "$D/pair.sh" --selftest >/dev/null 2>&1; }

# === 1. Repro CRLF puis réparation à version ÉGALE ====================
# Ancien déploiement cassé : pair.sh CRLF, marqueur v4 déjà présent.
sed "s/$/\r/" "$PAIR_SRC" > "$TMP/pair-crlf.sh"
cp "$TMP/pair-crlf.sh" "$D/pair.sh"
chmod 700 "$D/pair.sh"
pairsh_exec_ok
[ $? -ne 0 ]
ok $? "repro : pair.sh CRLF ne s'exécute pas (shebang irrésoluble)"

gen_install "$TMP/pair-lf.sh"
run_install
ok $? "install sur pair.sh CRLF : pas d'err:pairsh"
[ "$(head -n 1 "$D/pair.sh" 2>/dev/null)" = '#!/bin/sh' ]
ok $? "pair.sh réécrit : shebang LF exact"
! grep -q "$CR" "$D/pair.sh" 2>/dev/null
ok $? "pair.sh réécrit : aucun CR dans le fichier"
pairsh_exec_ok
ok $? "pair.sh réécrit : --selftest exécutable"
cmp -s "$D/pair.sh" "$TMP/pair-lf.sh"
ok $? "pair.sh réécrit : contenu identique à la source LF"

# === 2. Version courante mais tronqué (sentinelle perdue) ===========
sed '$d' "$TMP/pair-lf.sh" > "$D/pair.sh"   # tout sauf « # ac-pair-eof »
chmod 700 "$D/pair.sh"
run_install
ok $? "install sur pair.sh tronqué : pas d'err:pairsh"
cmp -s "$D/pair.sh" "$TMP/pair-lf.sh"
ok $? "pair.sh tronqué : réécrit intégralement"
pairsh_exec_ok
ok $? "pair.sh tronqué : exécutable après réparation"

# === 3. Version courante, non exécutable =============================
cp "$TMP/pair-lf.sh" "$D/pair.sh"
chmod 644 "$D/pair.sh"
run_install
ok $? "install sur pair.sh non exécutable : pas d'err:pairsh"
[ "$(stat -c %a "$D/pair.sh" 2>/dev/null || stat -f %Lp "$D/pair.sh")" = "700" ]
ok $? "pair.sh : mode 700 après réparation"
pairsh_exec_ok
ok $? "pair.sh non exécutable : exécutable après réparation"

# === 4. Écriture interrompue : tmp orphelin + pair.sh absent ===========
rm -f "$D/pair.sh"
printf 'garbage-partial' > "$D/pair.sh.tmp.4242"
run_install
ok $? "install sans pair.sh : pas d'err:pairsh"
cmp -s "$D/pair.sh" "$TMP/pair-lf.sh"
ok $? "pair.sh absent : installé complet (mv atomique)"
[ ! -e "$D/pair.sh.tmp.4242" ]
ok $? "tmp orphelin d'une coupure nettoyé"
ls "$D"/pair.sh.tmp.* >/dev/null 2>&1 && ok 1 "aucun tmp résiduel" || ok 0 "aucun tmp résiduel"

# === 5. pair.sh sain à version courante → conservé ====================
ino_before=$(stat -c %i "$D/pair.sh" 2>/dev/null || stat -f %i "$D/pair.sh")
run_install
ok $? "install sur pair.sh sain : pas d'err:pairsh"
ino_after=$(stat -c %i "$D/pair.sh" 2>/dev/null || stat -f %i "$D/pair.sh")
[ "$ino_before" = "$ino_after" ]
ok $? "pair.sh sain : même inode (pas de réécriture inutile)"
pairsh_exec_ok
ok $? "pair.sh sain : --selftest toujours OK"

echo ""
if [ "$fails" -eq 0 ]; then echo "Tous les tests passent."; else echo "$fails échec(s)."; fi
exit "$fails"
