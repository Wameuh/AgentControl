# Audit sécurité — protocole d'appairage QR par forced-command SSH

Revue de [`pairing-exploration.md`](pairing-exploration.md) (protocole
**B** recommandé, replis A/H/G).
Document de travail daté **2026-10-31** (record interne,
`docs/internal/`), à côté de l'original.

**Choix éditorial** : l'original reste inchangé (c'est la baseline de
l'exploration, référencée par le backlog). Toutes les corrections de
design sont portées ici — la **§3 (design B′)** fait office de spec à
implémenter et remplace la §6 de l'original.

## 0. Verdict

**GO conditionnel.** Le design B est sain dans son architecture (aucun
listener, transport d'appairage = transport final, clé jetable à pouvoir
minimal) mais **non implémentable en l'état** : six corrections sont
nécessaires, dont une bloquante (F-HK1 — absence totale de vérification
de la host key SSH, qui laisse un MITM guider le téléphone vers un faux
démon). Aucune correction ne remet en cause l'architecture — ce sont des
durcissements de spec. Après application de B′ : risque résiduel =
épaule-surf du QR dans une fenêtre de quelques minutes → au pire UNE clé
SSH taguée installée, détectée immédiatement (le téléphone légitime
échoue) et révocable proprement.

| Verdict par axe | statut |
|---|---|
| 1. pair.sh : parsing / édition authorized_keys / orphelines | à corriger (F-AK1, F-N1, F-L1, F-O1, F-F1) |
| 2. Fenêtre de vie de K | risque réel quantifié, à resserrer (F-K1, F-E1, F-E2) |
| 3. Confiance initiale côté téléphone (hostkey) | **bloquant** → F-HK1, correction B′-HK |
| 4. QR malveillant | à préciser (F-Q1) — parsing strict + confirmation endpoint |
| 5. Repli A | risques confirmés et quantifiés (F-A1) |
| 6. pair.log | règles à fixer (F-LG1) |
| 7. Révocation | flow à spécifier (F-R1) |
| 8. Race multi-appairage + invariant loopback | race réelle (F-L1) ; **invariant intact** — confirmé |

## 1. Findings classés par sévérité

### Critique

**F-HK1 — Aucune vérification de la host key SSH côté téléphone** (axe 3)

Le handler russh actuel accepte *toutes* les host keys
(`check_server_key` → `Ok(true)` après simple log —
`crates/client-core/src/lib.rs` ~l.780). TOFU muet, et même pas TOFU :
rien n'est persisté, chaque connexion est un premier contact.

Conséquences pendant l'appairage B :
- Connexion K : l'attaquant MITM **termine** la session SSH (auth
  publickey non relayable — la signature couvre le session-id). Il ne
  peut pas s'authentifier sur le vrai serveur, mais il voit la pubkey
  du téléphone (bénin : publique) et répond un **faux `pair-ok`** → le
  téléphone croit la clé installée.
- Reconnexion avec la clé propre : MITM à nouveau accepté silencieusement
  → le téléphone ouvre `direct-tcpip` vers le **faux démon** de
  l'attaquant. Le client parle ensuite un protocole de confiance avec un
  serveur hostile (sorties d'agents forgées, prompts phishés, contenu
  arbitraire rendu dans l'UI).

C'est le même trou que le « QR forgé » de l'axe 4, mais atteignable **sans
forger le QR** — juste en se plaçant sur le chemin réseau (hotspot, DNS
empoisonné, BGP, proxy captif).

**Correction (B′-HK)** : le QR embarque `hk` = l'ensemble des empreintes
SHA256 des host keys du serveur, lues **côté serveur** via la session
desktop déjà authentifiée (`ssh-keygen -lf /etc/ssh/ssh_host_*_key.pub` —
la confiance existante du desktop est la racine). Le handler russh du flux
d'appairage épingle : `check_server_key` compare la clé présentée à `hk`
→ MITM tué dès le handshake 1, avant toute auth. L'empreinte est
**persistée dans le profil** (`host_keys`) et vérifiée sur toutes les
connexions natives suivantes → cela corrige aussi l'accept-all existant
(vrai TOFU pour tout le produit, pas seulement le pairing). Si `hk` est
introuvable côté serveur (fichiers hostkey absents/illisibles,
`sshd -T` refusé) → **refuser l'appairage B** et basculer sur H — jamais
de repli silencieux vers du non-pinné.

### Haute

**F-AK1 — Injection de lignes dans `authorized_keys` via champs non bornés**
(axe 1)

`SSH_ORIGINAL_COMMAND` est une chaîne brute contrôlée par le client. Le
label ou le blob pubkey contenant CR/LF permet d'injecter des **lignes
supplémentaires** dans `authorized_keys` : une ligne non taguée, voire
portant `command=`/`from=` arbitraires — le pouvoir de K dépasse alors
« installer une clé taguée ». Correctif : rejet de tout octet
CR/LF/NUL/contrôle dans TOUS les champs ; champs positionnels stricts
(`agentcontrol-pair <type> <b64> <label>`) ; label borné
`[A-Za-z0-9._-]{1,32}` ; le commentaire de la ligne installée est
**toujours** construit par pair.sh (`agentcontrol-pair <label> <ts>`),
jamais repris du client.

**F-K1 — Une clé installée = shell utilisateur complet** (axes 2, 5)

Quantification du « K volé dans la fenêtre » : ce n'est pas « une clé de
plus », c'est un **shell interactif complet en tant que l'utilisateur**
(la clé installée n'a pas de `restrict` — le produit exige exec +
forwarding). C'est le pire résultat du protocole ; il faut le resserrer
sur les trois plans : (a) durcir la ligne installée —
`restrict,port-forwarding,permitopen="127.0.0.1:<rport>"` garde exec +
le seul forward utile (le démon loopback), coupe PTY/agent/X11/user-rc
et tout autre forward (la clé volée ne devient pas un pivot SOCKS dans
le LAN) ; (b) fenêtre réduite : TTL **≤ 5 min** (le geste prend des
secondes ; 10 min est du confort non justifié) ; (c) détection bruyante
obligatoire — `pair-ok:<fp>` vérifié par le téléphone, échec du
légitime = alarme immédiate utilisateur.

**F-N1 — Confiance dans un nonce fourni par le client** (axe 1)

Design initial : `SSH_ORIGINAL_COMMAND = "agentcontrol-pair <pubkey>
<label>" | "agentcontrol-pair-revoke <nonce>"`. pair.sh ne peut pas
savoir **quelle** ligne K a authentifié la session (la clé utilisée
n'est pas exposée à la forced command). Conséquences : le retrait de la
« ligne K » se fait sur un nonce *choisi par l'appelant* → un détenteur
de K_A peut faire retirer la ligne K_B d'un appairage parallèle
(DoS croisé) ; pire, `agentcontrol-pair` sans fiable attribution peut
retirer la mauvaise ligne et laisser **sa propre K orpheline et
encore valide**. Correctif : `command="…/pair.sh <nonce> <rport>"`
— le nonce est **embarqué dans la forced command** (écrit à
l'install, jamais envoyé par le client). pair.sh connaît sa propre ligne
par construction ; `agentcontrol-pair-revoke` devient self-scope sans
argument ; le `nonce` sort du QR (payload plus petit, rien à deviner/
spoofer — entropie non critique, 128 bits restent recommandés pour
l'unicité).

### Moyenne

**F-L1 — One-shot non transactionnel : la race est réelle** (axe 8)

SSH multiplexe les canaux : un détenteur de K peut ouvrir **plusieurs
canaux exec en parallèle sur une seule session** (ou plusieurs sessions).
Si « valider → append → retirer K » n'est pas une seule transaction sous
verrou, deux requêtes concurrentes passent toutes deux la validation
avant le retrait → **deux clés installées pour un K**. Correctif : un
lockfile unique `~/.agentcontrol/pair.lock` (`flock -w 10`, fallback
`mkdir` + PID + timestamp avec expiration de lock stale) pris par
**tous** les chemins qui touchent `authorized_keys` — install, pair,
revoke, cleanup, sweep. Sous le verrou : check-expiry → « ma ligne K
est-elle encore présente ? » (re-check) → validate → append →
remove-K → reply. Invariant garanti : ≤ 1 installation par K, quel que
soit l'ordre des courses — le perdant voit sa ligne K disparue et sort
en refus.

**F-E1 — `expiry-time` indisponible < OpenSSH 7.7, et une option
inconnue tue la ligne entière** (axe 2)

OpenSSH ignore une ligne `authorized_keys` portant une option inconnue →
sur < 7.7, écrire `expiry-time=` rend K **silencieusement inutilisable**
(fail-closed, mais appairage KO sans diagnostic clair). Le script
d'install doit détecter la version sshd (`sshd -V 2>&1`, PATH
`/usr/sbin`) et n'émettre `expiry-time` que si ≥ 7.7. Plancher dur :
`restrict` exige ≥ 7.2 (2016 — raisonnable). Sans `expiry-time`, la
couverture devient : état d'expiration lu par pair.sh (refus +
auto-nettoyage **à l'invocation**) + retrait par le desktop + **sweep
périodique** (F-O1) — c'est le sweep qui ferme le cas « jamais invoquée ».

**F-E2 — Horloge : `exp` calculée côté desktop, interprétée côté
serveur** (axe 2)

Skew d'horloge desktop/serveur (+ ambiguïtés de fuseau selon versions)
→ fenêtre raccourcie (échecs) ou allongée (dérive). L'heure
autoritaire est celle du serveur : l'install génère `exp` avec `date`
**côté serveur** et la renvoie au desktop. Le `exp` du QR devient purement
indicatif (compte à rebours UI).

**F-O1 — Lignes K orphelines** (axe 1)

Trois cas :
- pair.sh supprimé : la forced command échoue → session K refuse →
  ligne morte **fail-closed** (lint, pas d'exploit).
- pair.sh remplacé par un tiers : exige déjà l'écriture dans `$HOME`
  user → attaquant déjà à l'intérieur du compte (hors modèle de menace —
  le K n'ajoute rien à ce qu'il peut déjà faire).
- Abandon + < 7.7 + jamais invoquée : K reste une clé autorisée
  **indéfiniment** — si la payload a fuité (photo du QR), la capacité
  « installer une clé » survit à la fenêtre. Correctif : sweep
  périodique (`~/.cron.d` existe déjà sur la plateforme, ou au
  démarrage du démon) qui retire les lignes `agentcontrol-pair-tmp`
  dont le fichier d'état `<nonce>.exp` est expiré. pair.sh devient
  **permanent et versionné** (réinstall idempotent si version plus
  vieille) : ne pas le supprimer en fin d'appairage — le garder rend les
  chemins stables et divise par deux les écritures authorized_keys.

**F-F1 — Intégrité du fichier `authorized_keys`** (axe 1)

Points précisés : `authorized_keys` **symlinké** (setups managés) →
`mv` remplacerait le lien, pas la cible → **refus net** (`-L` → message
« authorized_keys managé » → mode H). Temp file dans `~/.ssh` même
(même filesystem → rename atomique ; contexte SELinux hérité du
répertoire + `restorecon` best-effort). Backup `.bak` 600, **une seule
rotation** (un `.bak` qui conserve la ligne K retirée est une fuite
résiduelle — le garder 600 et borné). `.ssh`/`authorized_keys` créés
si absents avec 700/600 ; jamais de chmod sur l'existant (StrictModes
fera échouer honnêtement si HOME est group-writable). `umask 077`,
`PATH` et `IFS` fixés en tête de script (l'environnement forced-command
est maigre).

### Faible

**F-Q1 — QR malveillant** (axe 4)

Avec `hk` pinné, un QR forgé vers un serveur d'attaquant ne peut plus
passer la vérification hostkey **que si l'attaquant contrôle aussi la
génération du QR** (il mettrait *sa* hostkey dans `hk`) — reste donc la
barrière utilisateur : **confirmation explicite** « appairer vers
`user@host:port` ? » (+ option : afficher l'empreinte abrégée pour
comparaison hors-bande) avant toute connexion. Parsing strict : schéma
exact + `v` supportée, tailles bornées par champ, charset `host`/`user`,
`port`/`rport` ∈ [1,65535], `k` doit parser comme PEM ed25519.
Un QR forgé ne peut alors plus voler que : la pubkey du téléphone
(publique — bénin) et un refus. `k` n'est jamais persisté au-delà du
flux (mémoire/storage 600, scrub après usage/échec).

**F-LG1 — `pair.log` : règles de contenu** (axe 6)

Jamais : la payload QR, `K_priv`, `SSH_ORIGINAL_COMMAND` brute, la
pubkey complète. Toujours : `ts`, `nonce`, événement
(pair-ok/revoke/expired/refused+raison), **fingerprint** SHA256 de la
clé installée, label **sanitizé** (un label avec `\n` injecterait de
fausses lignes de log — le même filtre charset suffit). Log borné
(append + rotation naïve ou troncature aux N dernières lignes).

**F-R1 — Processus de révocation** (axe 7)

À spécifier : la révocation d'un appareil se fait **via la session SSH
du desktop de confiance** (jamais via K — K ne sert qu'à l'install et
à l'auto-révocation), avec `ssh_exec` qui : liste les lignes
`agentcontrol-pair ` (label + ts + fingerprint via `ssh-keygen -lf`),
sélectionne par **fingerprint exact** (les labels peuvent être
dupliqués/ambigus), retire la ligne par la même procédure verrouillée
temp+mv. UX : « Révoquer cet appareil » → confirmation → la connexion
du téléphone meurt au prochain handshake.

**F-A1 — Repli A quantifié** (axe 5)

Confirmé dans le code : `agentcontrol_ed25519` est **une seule clé par
installation d'app** (`key_path()` → `<base>/agentcontrol_ed25519`,
partagée par tous les profils). Le QR-A exporte donc un **passe-partout
permanent de tous les serveurs** où cette clé est installée — vs B :
capacité bornée à 1 clé / 1 serveur / quelques minutes. Révocation A =
chasse sur N serveurs + coupe aussi le desktop (identité partagée).
Recommandation durcie : garder A en opt-in uniquement, avec avertissement
« ce QR donne un accès permanent à TOUS vos serveurs » et refus sur
profil CLI (déjà prévu).

**F-M1 — Environnements managés** (axe 8)

`ForceCommand` global, `AuthorizedKeysCommand`, `AuthorizedKeysFile` non
standard, `PubkeyAuthentication no`, `PermitOpen` restrictif,
HOME read-only : l'ajout n'a aucun effet ou l'auth est refusée →
fail honnête → détection (auth K KO après install, `AuthorizedKeysFile`
lu dans `/etc/ssh/sshd_config` best-effort) → message explicite + H.

## 2. Réponses aux questions de l'audit (axes 1–8)

1. **pair.sh** : eval interdit confirmé indispensable ; la whitelist de
   types reste `ssh-ed25519|ecdsa-sha2-*|sk-*` (pas de `ssh-rsa` — la
   clé téléphone est ed25519 de toute façon, whitelist serrée =
   surface minimale) ; `ssh-keygen -lf` sur fichier temp re-valide le
   blob (rejet si KO ; si `ssh-keygen` absent → charset+longueur+préfixe
   seulement, log). Parsing positionnel — jamais la ligne entière en
   « pubkey ». Manipulation : un seul lockfile pour tout (F-L1), append
   sous verrou, retrait temp+mv, backup `.bak` unique 600. Orphelines :
   cf. F-O1 — fail-closed ou hors modèle, sweep périodique pour le cas
   résiduel. **Injection : CR/LF est le vrai vecteur** (F-AK1).
2. **Fenêtre K** : volée → UNE clé taguée installée (F-K1) — mais
   resserrée par `restrict,port-forwarding,permitopen` sur la ligne
   installée, TTL ≤ 5 min, unicité transactionnelle (F-L1), détection
   immédiate (le légitime échoue bruyamment). QR visible à l'écran :
   risque accepté — règle absolue « jamais la payload en log/télémétrie
   » (ni côté desktop, ni dans pair.log). Nonce : n'a plus besoin
   d'être un secret client — il sort du QR (F-N1) ; côté serveur 128
   bits CSPRNG. `expiry-time` : générée côté serveur et seulement si
   ≥ 7.7 (F-E1/E2) ; le « triple nettoyage » devient : expiry-time
   (si dispo) + état expiré auto-nettoyant (à l'invocation) + sweep
   périodique — qui couvre effectivement le cas < 7.7 abandonné.
3. **Confiance initiale** : TOFU muet actuel = MITM possible → `hk` dans
   le QR est **la** correction (F-HK1). Bonus : persister `hk` dans le
   profil transforme l'accept-all de `check_server_key` en vrai pinning
   pour toutes les connexions natives du produit.
4. **QR malveillant** : confirmation explicite endpoint + hostkey pinnée
   (F-Q1). Le trou « faux démon » se ferme par F-HK1 ; le résidu =
   phishing d'endpoint, filtré par la confirmation utilisateur.
5. **Repli A** : quantifié (F-A1) — passe-partout permanent multi-serveurs
   vs capacité bornée. Opt-in averti seulement.
6. **pair.log** : règles F-LG1 — fingerprints et labels sanitizés
   seulement.
7. **Révocation** : flow précisé (F-R1) — session desktop de confiance,
   match par fingerprint, procédure verrouillée partagée.
8. **Race + loopback** : race confirmée → verrou transactionnel (F-L1).
   Invariant loopback **intact et renforcé** : pair.sh ne fait que des
   I/O fichiers locaux, n'ouvre aucun socket ; la ligne K a `restrict`
   (aucun forwarding — la session K ne peut même pas atteindre le démon) ;
   la clé installée est bornée par `permitopen="127.0.0.1:<rport>"` —
   rien ne bind, rien ne forward ailleurs que vers le loopback du démon.

## 3. Design B′ — spec corrigée à implémenter

### 3.1 Payload QR (v2.1)

```json
{"v":2,"host":"…","port":22,"user":"…","rport":7331,
 "k":"<PEM ed25519 privé>","hk":["SHA256:…","SHA256:…",…],"exp":1730000000}
```

- `hk` : empreintes SHA256 de **toutes** les host keys du serveur (lues
  côté serveur : `ssh-keygen -lf /etc/ssh/ssh_host_*_key.pub` — plus
  l'éd25519 d'abord ; ~44 o par fp, ~150 o pour 3 algos). **Obligatoire** :
  absent → refus B, bascule H.
- `nonce` : **retiré** — il vit dans la forced command côté serveur.
- `exp` : indicatif UI seulement (horloge serveur).
- Taille totale ≈ 700–900 o → tient largement (v29-M) ; ne pas ajouter
  les pubkeys hostkey complètes (les fps suffisent — la clé présentée
  est vérifiée par fp).

### 3.2 Ligne K installée (par le script d'install `ssh_exec`)

```
restrict,expiry-time="YYYYMMDDHHMMSS",command="/abs/home/.agentcontrol/pair.sh <nonce> <rport>" ssh-ed25519 <K.pub> agentcontrol-pair-tmp <nonce>
```

- `command=` en chemin **absolu** (résolu à l'install) — pas de `$HOME`
  à expander côté sshd, pas d'ambiguïté de quoting. `nonce` et `rport`
  sont passés en arguments **dans** la forced command (écrits à
  l'install — le client n'a rien à fournir ni à pouvoir forger).
- `expiry-time` **uniquement si sshd ≥ 7.7** (détection dans l'install).
- Nonce : 128 bits hex CSPRNG, généré côté serveur, embarqué dans la
  commande. Commentaire `agentcontrol-pair-tmp <nonce>` en fin de ligne
  (match de retrait ancré : `agentcontrol-pair-tmp <nonce>$`).

### 3.3 `pair.sh` v2 — squelette durci

```sh
#!/bin/sh
# ~/.agentcontrol/pair.sh <nonce> <rport>  — forcé par authorized_keys (restrict,command=)
PATH=/usr/bin:/bin; export PATH
IFS=' '; LC_ALL=C; umask 077
NONCE="$1"; RPORT="$2"
[ -n "$NONCE" ] || exit 1
case "$RPORT" in ''|*[!0-9]*) exit 1;; esac; [ "$RPORT" -ge 1 ] && [ "$RPORT" -le 65535 ] || exit 1
AK="$HOME/.ssh/authorized_keys"; STATE="$HOME/.agentcontrol/pair-$NONCE.exp"
LOCK="$HOME/.agentcontrol/pair.lock"; LOG="$HOME/.agentcontrol/pair.log"

lock_take() {  # flock -w 10 si dispo, sinon mkdir+PID+stale-timeout
}
log() {  # ts + nonce + event + label SANITIZÉ — jamais de clé, jamais $1 brut
}
die() { log "refused:$1"; exit 1; }

lock_take || die lock
# 1. Expiration (état écrit à l'install — heure SERVEUR)
[ -f "$STATE" ] && [ "$(date +%s)" -lt "$(cat "$STATE")" ] || {
    remove_k_line; log expired; exit 1; }
# 2. Re-check one-shot sous verrou : ma ligne K existe encore ?
grep -q "agentcontrol-pair-tmp $NONCE\$" "$AK" || die gone
# 3. Parse SSH_ORIGINAL_COMMAND — positionnel strict
set -- $SSH_ORIGINAL_COMMAND        # read+case équivalent ; vide → die
[ "$1" = agentcontrol-pair ] || {
    [ "$1" = agentcontrol-pair-revoke ] && { remove_k_line; rm -f "$STATE"; log revoked; exit 0; }
    die cmd; }
TYPE=$2; B64=$3; LABEL=$4
case "$TYPE" in ssh-ed25519|ecdsa-sha2-nistp256|ecdsa-sha2-nistp384|ecdsa-sha2-nistp521|sk-ssh-ed25519@openssh.com|sk-ecdsa-sha2-nistp256@openssh.com) ;; *) die type;; esac
# CR/LF/NUL/contrôle refusés partout (case sur $'…' ou tr -d '[:print:]')
echo "$B64" | grep -Eq '^[A-Za-z0-9+/=]{40,800}$' || die b64
echo "$LABEL" | grep -Eq '^[A-Za-z0-9._-]{1,32}$' || die label
# Re-validation réelle du blob : printf '%s %s\n' "$TYPE" "$B64" > tmp ; ssh-keygen -lf tmp || die key
# 4. Append ligne installée (commentaire construit ICI, jamais du client)
printf '%s\n' "restrict,port-forwarding,permitopen=\"127.0.0.1:$RPORT\" $TYPE $B64 agentcontrol-pair $LABEL $(date +%Y%m%d-%H%M%S)" >> "$AK" || die append
# 5. Retrait de MA ligne K — temp+mv dans ~/.ssh (même fs)
remove_k_line    # grep -v ancré + cp backup .bak 600
rm -f "$STATE"
FP=$(ssh-keygen -lf tmp | awk '{print $2}')   # avant rm tmp
log "pair-ok $FP $LABEL"
echo "pair-ok:$FP"
```

Points non négociables : `SSH_ORIGINAL_COMMAND` vide/absent → refus ;
le verrou couvre 1→5 ; `remove_k_line` matche `agentcontrol-pair-tmp
$NONCE` **ancré en fin de commentaire** ; pas de `sed -i` global ;
`.bak` unique en 600 ; `restorecon` best-effort post-mv.

### 3.4 Install / cleanup côté desktop (`ssh_exec`)

- `pair_begin` : résout l'endpoint (`ssh -G`), génère K, `ssh_exec`
  l'install qui : détecte sshd (`-V`), crée `~/.agentcontrol` (700),
  pose `pair.sh` **versionné** (idempotent — réécrit si version plus
  vieille, sinon conserve), lit les hostkey fps (`ssh-keygen -lf
  /etc/ssh/ssh_host_*_key.pub` — cross-check contre le `known_hosts`
  du desktop pour le nom résolu quand dispo, warning si divergence),
  génère `nonce` + `exp` (heure serveur), append la ligne K **sous le
  même lockfile**, renvoie `{hk[], exp, nonce}`.
- `pair_done/pair_cancel` : retrait sous verrou de la ligne du nonce +
  état — **conserve `pair.sh`** (permanent).
- Règle logging : la payload QR/`k` ne va **jamais** en log/telemetry ;
  nonces et fps oui.
- Sweep périodique (cron user `~/.cron.d` ou hook au démarrage du démon) :
  retire `agentcontrol-pair-tmp <nonce>` quand `pair-<nonce>.exp` est
  passé (ou absent et ligne > 24 h) ; nettoie les `.exp` orphelins.

### 3.5 Flux téléphone

1. Scan → parse strict v2.1 → écran de confirmation
   « Appairer vers `user@host:port` ? » (+ empreinte abrégée affichable).
2. `ensure_keypair` → `pubkey_line` → connexion russh : **handler qui
   épingle `hk`** — `check_server_key` : la clé présentée (non-certificat)
   doit avoir son `fingerprint(Sha256)` ∈ `hk` ; certificat host → refus.
3. `exec "agentcontrol-pair <type> <b64> <label>"` → attend `pair-ok:<fp>`
   → vérifie `fp == fp(pubkey propre)` (preuve que C'EST sa clé qui est
   installée — pas un ack vide).
4. Scrub K. **Persiste `hk` dans le profil** (`host_keys`) — toutes les
   connexions natives du profil vérifient désormais la clé (rotation →
   re-confirmation explicite utilisateur, pas d'accept silencieux).
5. Reconnexion avec sa clé + `direct-tcpip` → status démon → profil +
   écran appairé ; channel refusé → `ensure_daemon`.

Refactor russh associé : `Handler` paramétré par `expected_hk:
Option<HashSet<String>>` ; `connect_auth` accepte `&PrivateKey` en
mémoire (évite d'écrire K au disque — sinon temp 600 + rm). Appliquer
le pinning à **tous** les chemins natifs quand `host_keys` existe dans
le profil — c'est le bonus sécurité de la feature.

### 3.6 Révocation d'un appareil (desktop, session de confiance)

`ssh_exec` : sous le même lock — `ssh-keygen -lf` sur chaque ligne
`agentcontrol-pair ` → liste {fp, label, ts} → UI « révoquer » → retrait
par match exact du fp → temp+mv + `.bak`. `agentcontrol-pair-revoke`
(K, sans arg) = annulation par le téléphone pendant la fenêtre.

## 4. Menaces résiduelles après B′ (tableau mis à jour)

| Menace | Gravité | Mitigation B′ |
|---|---|---|
| QR épaulé/photographié dans la fenêtre | faible-moyenne | TTL ≤5 min, unicité transactionnelle (≤1 install), ligne installée durcie (`restrict,port-forwarding,permitopen`), `hk` pinning (le MITM ne peut pas relayer), tag + pair.log + label au succès, échec bruyant du légitime = alarme |
| MITM réseau pendant/après appairage | ~~élevée~~ → faible | `hk` pinning obligatoire + persisté (refus B si introuvable) |
| Injection `SSH_ORIGINAL_COMMAND` | ~~élevée~~ → faible | champs positionnels, rejet CR/LF/NUL, whitelist types, `ssh-keygen -lf`, commentaire construit serveur |
| Corruption `authorized_keys` | faible | lockfile unique tous chemins, temp+mv même fs, `.bak` 600, match ancré, refuse symlink |
| Double install par channels parallèles | faible | transaction unique sous verrou + re-check ligne K |
| Ligne K orpheline | faible | expiry-time ≥7.7 + état expiré auto-nettoyant + sweep périodique |
| QR forgé | faible | confirmation endpoint explicite + pinning `hk` |
| pair.log leak/injection | faible | jamais secrets, label sanitizé, fps seulement, borné |
| authorized_keys managé / sshd exotique | fonctionnel | détection (install/auth KO) → message + mode H |

## 5. Checklist d'acceptation pour l'implémentation

- [ ] QR v2.1 : `hk` obligatoire, `nonce` absent, `exp` indicatif ;
      parsing strict + confirmation `user@host:port`.
- [ ] pair.sh : `command="…pair.sh <nonce> <rport>"`, lockfile unique,
      champs positionnels + rejet contrôles, `ssh-keygen -lf`,
      commentaire serveur, `restrict,port-forwarding,permitopen` sur la
      ligne installée, `pair-ok:<fp>` réel.
- [ ] Install : détecte `sshd -V` (≥7.7 → expiry-time), lit les hostkey
      fps côté serveur, `exp` heure serveur, même lockfile, pair.sh
      versionné permanent.
- [ ] Téléphone : handler épinglant `hk`, `pair-ok` vérifié, K scrubé,
      `hk` persisté dans le profil et appliqué à toutes les connexions
      natives du profil.
- [ ] Sweep périodique des lignes/états expirés.
- [ ] pair.log : fps + labels sanitizés uniquement, borné.
- [ ] Révocation : session desktop, match par fp, procédure verrouillée.
- [ ] Repli H exposé ; A reste opt-in averti (passe-partout permanent).
