# Appairage téléphone ↔ serveur par QR — exploration des protocoles

Document d'exploration daté **2026-10-31** (record interne,
`docs/internal/`) — backlog #104, remplace #102/#103 (implémentés sur
`feat/qr-pairing`, jamais mergés, superseded).

## 1. Contexte et invariants

Architecture réelle du produit (vérifiée dans le code) :

- **Le démon n'écoute que sur loopback** (`127.0.0.1:7331`, plus socket
  Unix local) — invariant sécurité. Tout client distant l'atteint via
  SSH : `ssh -N -L <local>:127.0.0.1:7331 <host>` (transport CLI) ou un
  canal `direct-tcpip` dans la session SSH (transport natif russh —
  `open_direct_tcpip` dans `crates/client-core/src/lib.rs`).
- **Android = russh uniquement** (pas de binaire ssh) : auth par clé
  ed25519 générée par l'app (`ensure_keypair` →
  `<app_data>/agentcontrol_ed25519`) ou mot de passe en repli.
- **Le téléphone possède déjà sa propre clé** : `pubkey_line()` produit
  la ligne `authorized_keys` prête à poser. Le problème d'appairage se
  réduit donc à : *faire arriver cette pubkey dans l'`authorized_keys`
  du serveur* + *donner au téléphone l'endpoint SSH réel*.
- **Le desktop exécute déjà des scripts arbitraires sur le serveur** via
  sa session existante : `ssh host <script>` (CLI) ou
  `ssh_native::ssh_exec` (natif) — c'est ce que fait `ensure_daemon`
  pour installer/redémarrer le démon, poser des unités, etc.
- Profil sauvegardé (`connections.json`) : `{kind:"ssh", host, port,
  user, password, key, native, args[], remote_port, color}`. Attention :
  les profils **CLI** peuvent référencer un *alias* `~/.ssh/config`
  (ex. `vpsH`) qui n'a aucun sens pour le téléphone — l'endpoint doit
  être **résolu** (`ssh -G <alias>` donne `hostname`/`port`/`user`
  effectifs) avant de générer un QR, avec champ éditable (le desktop
  peut joindre le serveur par un nom LAN que le téléphone en 4G ne
  résoudra pas).

Exigences de la mission :

1. **TRÈS fiable** — l'appairage échoue rarement, sur réseaux variés.
2. **Aucun listener entrant sur le client desktop** (décision utilisateur :
   NAT/firewall = non fiable). Un listener *sur le serveur* n'est pas
   exclu par la lettre de la règle mais reste à pondérer (surface
   d'attaque).
3. Idéal : la clé privée du desktop ne quitte pas la machine ; le
   téléphone repart avec SA propre clé.

## 2. Ce que les messages doivent transporter

| Sens | Contenu | Taille |
|---|---|---|
| QR desktop → téléphone | endpoint SSH réel `{host, port, user}`, `remote_port` du démon, credential d'amorçage selon l'option | ~100 o sans secret, ~450 o avec clé ed25519 |
| téléphone → serveur | ligne `authorized_keys` du téléphone (`ssh-ed25519 AAAA… <tag>`) | ~100 o |

Capacité QR byte-mode : ~2 953 o (v40, EC-L) — le secret le plus gros
possible est une clé RSA (~2 Ko) ; ed25519 PEM ≈ 400 o.

## 3. Options évaluées

### A. Profil complet dans le QR (clé privée copiée)

Le QR porte `agentcontrol://pair?…&secret=<PEM b64>` — le téléphone
enregistre le même credential que le desktop. **C'est ce qu'implémentait
#102** (`pair.rs` : `pair_payload`/`pair_import_key`, branche
`feat/qr-pairing` non mergée).

- **Fiabilité du geste** : maximale — zéro réseau, l'écran→caméra ne
  peut pas échouer pour cause d'infra.
- **Fiabilité du résultat** : moyenne. Le secret n'est exportable que si
  le profil le connaît explicitement : auth par ssh-agent, clés
  implicites de `~/.ssh/config`, `IdentityAgent`, `ProxyJump`,
  `Match`-based → **rien à exporter** (le WIP refusait déjà :
  « aucun secret exportable »). Un profil CLI fonctionnant parfaitement
  peut donc être inpartageable par A. Et même exporté, l'endpoint
  littéral (alias, IP LAN) peut être injoignable du téléphone →
  « appairage réussi, connexion KO », le pire des échecs.
- **Secret transporté** : le credential *réel* — et sur desktop natif,
  `agentcontrol_ed25519` est **la même clé pour toutes les connexions**
  → le QR devient un passe-partout de tous les serveurs du profil.
- **Révocabilité** : nulle — révoquer = retirer la clé du serveur… ce
  qui coupe aussi le desktop. Les deux appareils partagent une identité.
- **Surface d'attaque ajoutée** : aucune côté réseau ; en revanche tout
  cliché du QR (photo, écran partagé, enregistrement Meet) = compromis
  permanent.
- **Complexité** : faible (c'est ce qui était codé) — c'est son seul
  vrai mérite.

Verdict : garde-fou acceptable en **repli opt-in** (« partager mes
identifiants » — avertissement explicite), pas comme protocole
principal : il échoue silencieusement pour les profils les plus propres
(agent/config) et viole les deux idéaux de la mission (clé qui sort,
pas de clé propre au téléphone).

### B. Appairage par forced-command SSH à clé jetable

Le desktop s'autorise temporairement *pour le téléphone* via le
mécanisme natif de sshd — aucun service nouveau, aucun port nouveau.

**Protocole :**

1. Desktop (action « Appairer un appareil » sur une connexion) :
   génère une paire jetable **K** (ed25519, ~400 o de PEM — tient
   largement dans le QR) ; via sa session SSH existante (`ssh host
   <script>` / `ssh_exec`) pose **idempotemment** :
   - `~/.agentcontrol/pair.sh` (script POSIX ~80 lignes),
   - une ligne `authorized_keys` :
     `restrict,command="$HOME/.agentcontrol/pair.sh" ssh-ed25519 <K.pub>
     agentcontrol-pair-tmp <nonce>`
     (`restrict` = no-pty/no-forwarding/no-rc ; OpenSSH ≥ 7.7 permet
     aussi `expiry-time="YYYYMMDDHHMMSS"` pour une TTL native).
2. QR = `{v:2, host, port, user, rport, k: <K_priv b64>, exp, nonce}` —
   endpoint **résolu** (cf. §1), champ éditable avant génération.
3. Téléphone : scanne, génère/charge SA clé (`ensure_keypair`, déjà
   là), ouvre une session russh authentifiée par K, `exec`
   `agentcontrol-pair <sa_pubkey> <label>` — sshd force l'exécution de
   `pair.sh`, qui reçoit la demande via `SSH_ORIGINAL_COMMAND` (le
   canal exec standard des forced commands — même mécanisme que
   gitolite/borg).
4. `pair.sh` : valide strictement la pubkey (types whitelistés
   `ssh-ed25519|ecdsa-*|sk-*`, charset base64, une ligne, longueur
   bornée — jamais d'eval), l'apprend à `authorized_keys` avec le tag
   `agentcontrol-pair <label> <ts>`, **puis supprime sa propre ligne K**
   (match sur le nonce) → K devient morte *par construction* : one-shot
   réel, pas par convention. Répond `pair-ok:<fingerprint>`.
5. Téléphone : reconnecte russh avec sa **propre** clé, ouvre le
   `direct-tcpip` vers `127.0.0.1:<rport>` — si le démon répond,
   profil créé + écran « appairé » ; sinon proposition d'
   `ensure_daemon` (chaîne complète de bootstrap possible depuis
   Android : la même `ssh_exec` existe).
6. Expirations : TTL ~10 min. Nettoyage triple redondance —
   `expiry-time` côté sshd, état d'expiration écrit par l'install
   (`pair.sh` refuse et s'auto-nettoie après l'heure), et retrait
   proactif de K+pair.sh par le desktop (même `ssh_exec`) à la
   fermeture/timeout du dialogue.

**Fiabilité réseau** : le canal d'appairage *est* le transport final
(même port 22, même chemin). Si l'appairage passe, la connexion passera
— et réciproquement : un échec est **honnêt** (le téléphone ne
joindra jamais ce serveur), pas un faux succès comme A. Fonctionne en
LAN, WAN, 4G→IP publique, VPN — partout où sshd est joignable. Pas
limité au LAN malgré l'absence de listener desktop.

**Secret transporté** : K_priv — à usage unique (auto-détruite au
succès), à fonction unique (ne peut qu'exécuter `pair.sh`), à durée
bornée (~10 min). Un K volé permet d'ajouter UNE clé arbitraire dans
la fenêtre : vrai risque résiduel, borné à la durée du dialogue et
atténué par : TTL courte, `restrict` total, tag visible dans
`authorized_keys`, journal `~/.agentcontrol/pair.log` consultable, et
le label de l'appareil affiché par le desktop au succès (un appairage
inattendu se voit). Incomparablement moins sensible que le credential
complet de A.

**Surface d'attaque ouverte** : aucun listener nouveau, aucun port.
L'ajout est un *bloc tagué* dans `authorized_keys` + un script
posix dans `$HOME` — auditables, retirables proprement, inertes sans
K. `pair.sh` doit être traité comme du code exposé : parsing strict de
`SSH_ORIGINAL_COMMAND`, pas d'eval, umask/perms 700/600 préservés,
édition du fichier sous verrou (`flock`/`mkdir`), écriture via
temp+rename pour le retrait de K.

**Complexité** : desktop = keygen (crate `ssh_key`, déjà présente via
russh) + `ssh_exec` (existe) + rendu QR (écrit dans le WIP) ;
téléphone = scan (écrit dans le WIP) + connexion russh à clé
explicite (`connect_auth` accepte déjà `key_path` — écrire K dans le
storage privé, ou refactor mineur pour accepter du PEM en mémoire) +
`exec` (existe) ; serveur = un script POSIX, posé par le même mécanisme
qu'`ensure_daemon`. Total : le plus de code des options A-D mais tout
est **réutilisation** de primitives existantes ; rien n'est
conceptuellement nouveau (forced-command est un pattern éprouvé :
gitolite, borgbackup, rsyncd, chored).

**Révocabilité** : excellente — chaque accès créé est une ligne
`agentcontrol-pair <label> <ts>` identifiable → « révoquer cet
appareil » devient trivial (et le téléphone a sa clé propre : la
retirer ne touche rien d'autre). K elle-même est auto-révoquée.

**Limites connues** : environnements où `authorized_keys` n'est pas la
source d'auth (`AuthorizedKeysCommand`, LDAP/sssd, gitolite,
configuration managée ansible/puppet qui reverterait l'ajout) ;
`AuthorizedKeysFile` non standard ; HOME en lecture seule. Dans ces cas
→ mode dégradé H.

### C. Endpoint éphémère sur le serveur

Le démon (ou un helper posé via SSH) ouvre un port TCP temporaire
(TTL, token one-shot, payload chiffré par une clé du QR) ; le
téléphone POST sa pubkey.

- **Fiabilité** : le téléphone joindra le serveur pour SSH de toute
  façon — mais un **second port** peut être filtré là où 22 passe
  (security groups cloud, pare-feu d'entreprise n'ouvrant que ssh).
  Strictement ≤ B sur réseaux restrictifs, égal ailleurs.
- **Surface** : un listener réseau nouveau sur le serveur, même bref —
  une exception à l'invariant loopback du démon, à écrire,
  sécuriser et maintenir (token, chiffrement, TTL, DoS).
- Si l'endpoint est *dans* le démon : le démon est injoignable sans
  SSH → poule-et-œuf, éliminé. Si c'est un helper séparé : c'est
  un mini-service exposé à écrire pour faire ce que sshd fait déjà
  mieux.
- **Complexité** : serveur élevée (code réseau exposé), téléphone
  faible (HTTP POST) — mais russh est de toute façon le transport
  final, rien n'économise sa mise en place.

Verdict : dominé par B — mêmes exigences de joignabilité en moins bon,
surface supplémentaire, gain UX marginal.

### D. Relais / rendez-vous (style magic-wormhole)

Les deux pairs sortent en outbound vers un rendezvous ; PAKE (SPAKE2)
pour le secret partagé, le QR ne transporte qu'un code.

- **Fiabilité réseau** : la meilleure *en théorie* — traverse NAT des
  deux côtés. Mais le rendezvous doit être **joignable des deux
  appareils** : hébergé par le projet = infrastructure permanente,
  SPOF assumé, confiance à établir, coût opérationnel (et les
  nameplates wormhole sont DoS-ables par énumération — surface
  documentée upstream). Auto-hébergé sur le serveur cible : retombe
  exactement sur le problème de C (un service exposé supplémentaire à
  joindre là où 22 passe déjà) → collapsé en C, en plus complexe.
- **Complexité** : la plus haute de toutes — protocole de rendezvous +
  PAKE + relais à opérer. Totalement disproportionné quand le serveur
  final est *par définition* joignable en SSH depuis le téléphone (sinon
  la connexion finale est impossible de toute façon).

Verdict : alternative stratégique seulement (ex. si un jour AgentControl
opère un relais public). Pas une implémentation.

### E. Couche réseau (Tailscale / WireGuard)

L'appairage devient « rejoindre le tailnet » : auth key dans le QR,
l'overlay résout NAT/reachability. Éprouvé, mais change le modèle
d'accès du produit (tailnet-native, compte/coordination externe ou
headscale). À documenter comme **stratégie alternative long terme** —
hors périmètre d'un protocole d'appairage.

### F. QR sans secret + auth manuelle

QR = `{host, port, user}` seul ; l'utilisateur pose la pubkey du
téléphone à la main. Fiable à 100 % mais ne livre pas « l'accès
direct » — rejeté comme option principale, **conservé comme mode
dégradé** (H).

### G. QR inversé (ajout) — le téléphone affiche sa pubkey

La pubkey du téléphone tient dans un petit QR (~100 o). Le téléphone
l'affiche, le desktop la scanne (webcam) et l'apprend via sa session
SSH existante — **aucun secret ne transite, aucun code serveur**, la
connexion finale est testée par le desktop lui-même.

- **Fiabilité** : exige une caméra côté desktop — absente sur la
  majorité des PC fixes ; et `getUserMedia` dans la webview
  (WebKitGTK/Tauri Linux) est peu fiable. Ne tient pas la barre
  « très fiable » en chemin principal.
- **Complément idéal** de B quand une caméra existe : accélère et élimine
  K. À garder pour une phase 2, détecté (caméra présente → « ou
  scannez le code du téléphone »).

### H. Mode dégradé manuel (ajout)

Le téléphone affiche sa `pubkey_line()` + instructions pour l'ajouter
à `~/.ssh/authorized_keys` du serveur ; le QR desktop ne porte que
l'endpoint. Zéro code nouveau, universel — couvre aussi les serveurs
à `authorized_keys` managé où B ne peut pas écrire. C'est le plan B
humain à exposer dans l'UI (« Ça ne marche pas ? Afficher ma clé »).

## 4. Tableau comparatif

| Critère | A. Profil en QR | B. Forced-command | C. Endpoint serveur | D. Relais/PAKE | E. Overlay | G. QR inversé |
|---|---|---|---|---|---|---|
| Fiabilité du geste | ★★★ (zéro réseau) | ★★ (SSH requis) | ★ (port≠22 filtrable) | ★★★ (outbound) | ★★ | ★ (caméra desktop) |
| Fiabilité du résultat | ★ (secrets/config non exportables, endpoint littéral) | ★★★ (transport = cible) | ★★ | ★★★ | ★★★ | ★★★ |
| Réseaux couverts | tous (mais résultat non garanti) | partout où sshd passe | ⊂ de B | partout (si infra) | tailnet | partout où sshd passe |
| Secret transporté | credential réel, permanent, parfois passe-partout | clé jetable, usage unique, TTL | token one-shot + clé sym | code PAKE | auth key | aucun |
| Surface ajoutée | aucune (mais secret permanent divulgué si QR vu) | bloc authorized_keys tagué + 1 script | listener serveur éphémère | infra de relais | démon overlay | aucune |
| Révocabilité | nulle (clé partagée) | forte (lignes taguées, K auto-morte) | forte | forte | gérée par l'overlay | forte |
| Complexité desktop | faible | moyenne | moyenne | haute | haute | moyenne |
| Complexité téléphone | faible | faible-moyenne | faible | haute | moyenne | faible |
| Complexité serveur | nulle | 1 script POSIX posé via SSH | service exposé à écrire | relais à opérer | infra overlay | nulle |
| Mode dégradé | — | H (+A opt-in) | B/H | — | — | H/B |

## 5. Recommandation

**Adopter B (forced-command à clé jetable) comme protocole principal**,
avec deux repli explicites : **H** (manuel) en mode dégradé universel,
**A** en opt-in averti pour les cas où le serveur ne permet pas l'écriture
(notion déjà codée par #102 — code réutilisable). **G** en phase 2 si
caméra détectée.

Pourquoi B et pas une autre :

1. **Seule option où le chemin d'appairage coïncide avec le chemin de
   production.** Le téléphone prouve pendant l'appairage qu'il fera ce
   qu'on lui demande ensuite : joindre sshd et s'authentifier. Aucun
   faux succès possible, aucune dépendance à un second port, un relais
   ou une caméra.
2. **Aucun listener ajouté nulle part** — ni desktop (exigence), ni
   serveur (invariant loopback du démon préservé). La seule surface est
   un script + des lignes taguées dans un mécanisme sshd éprouvé
   depuis 20 ans.
3. **Respecte les deux idéaux** : la clé privée du desktop ne quitte
   jamais la machine (elle n'est même pas lue) ; le téléphone repart
   avec sa propre clé — qu'il possède *déjà* dans le code actuel.
4. **Marche pour les profils CLI** (agent, alias, ProxyJump, config
   exotique) là où A ne peut rien exporter : on ne copie pas le
   credential du desktop, on en crée un neuf à périmètre minimal.
5. Risque résiduel unique (K volée dans la fenêtre ≈ 10 min → une clé
   arbitraire ajoutée) : borné par one-shot + double TTL + `restrict` +
   audit tagué — inférieur au risque A (permanent, irrévocable) et au
   coût de D (infra permanente pour le même résultat).

Risques à suivre en implémentation : parsing strict de
`SSH_ORIGINAL_COMMAND` (aucun eval, regex whitelist), édition
verrouillée et atomique d'`authorized_keys`, nettoyage garanti de K
sur tous les chemins de sortie (succès, cancel, timeout, crash desktop),
détection documentée des environnements à `authorized_keys` managé.

## 6. Esquisse d'implémentation de B

**Desktop** (`commands/pair.rs`, à reprendre du WIP pour le rendu QR) :

- `pair_begin(cfg) -> {qr_payload, expiry}` : résout l'endpoint
  (`ssh -G` si CLI/alias, champ éditable), génère K (`ssh_key` —
  déjà une dépendance via russh), `ssh_exec` un script d'install
  (style `ensure_daemon`) qui pose `pair.sh` + la ligne K taguée
  `<nonce>` + état d'expiration, retourne le payload QR.
- `pair_cancel()/pair_done()` : `ssh_exec` de retrait (ligne K du nonce
  + pair.sh si plus aucune ligne `agentcontrol-pair-tmp` ne subsiste).
- Dialogue : QR + compte à rebours + état (en attente / appairé /
  expiré) ; succès signalé par… le téléphone qui apparaît connecté
  (le desktop peut aussi poller `pair.log` via `ssh_exec`, optionnel).

**`pair.sh`** (POSIX sh, `~/.agentcontrol/pair.sh`) :

```
SSH_ORIGINAL_COMMAND = "agentcontrol-pair <pubkey> <label>" | "agentcontrol-pair-revoke <nonce>"
  → parse strict (read + case, regex ^(ssh-ed25519|ecdsa-sha2|sk-)…)
  → expiration (fichier d'état <nonce> écrit à l'install)
  → append ligne taguée `agentcontrol-pair <label> <ts>` (umask 077,
    authorized_keys 600, .ssh 700 — créés si absents)
  → retrait de la ligne K (temp+mv, verrou flock si dispo sinon mkdir)
  → echo "pair-ok:<sha256 de la clé installée>" ; log ~/.agentcontrol/pair.log
  → tout autre input / mauvais nonce : exit 1
```

**Téléphone** (`pairing.ts` du WIP pour le scan ; nouveau flux) :

1. Scan QR v2 → brouillon de profil `{host, port, user, rport}`.
2. `ensure_keypair()` → `pubkey_line()`.
3. russh `connect_auth` avec K (PEM en storage privé ou `key_path`
   temporaire — refactor mineur possible : accepter `&PrivateKey`),
   `exec` `agentcontrol-pair <pub> <device_label>` → attend `pair-ok:`.
4. Efface K du storage. Reconnexion avec SA clé + `direct-tcpip` →
   `DaemonStatus` : OK → sauvegarde profil + écran « appairé » ;
   channel refusé → proposer `ensure_daemon` (fonctionne aussi sous
   Android via `ssh_exec`).
5. Erreurs mappées : auth K KO → « QR expiré / hôte injoignable » ;
   exec KO → stderr pair.sh ; auth propre KO → « clé non installée »
   + suggestion du mode dégradé H.

**Réutilisation du WIP `feat/qr-pairing`** (non mergé) : parsing/rendu
QR (`pairing.ts`, 261 lignes), `check_key_pem`/`read_key_pem`,
`import_paired_key` (pour le repli A), i18n, modale. Le protocole
v1 de l'URI (`agentcontrol://pair?…&secret=`) reste le format du
repli A ; v2 ajoute `k=` + `nonce` + `exp`.

## 7. Menaces résiduelles et mitigations (B)

| Menace | Gravité | Mitigation |
|---|---|---|
| QR épaulé/photographié pendant la fenêtre → clé attaquante installée | moyenne | TTL ~10 min + one-shot auto-destruct + `restrict` + ligne taguée visible + `pair.log` + label affiché au succès ; l'utilisateur voit le compte à rebours |
| Injection via `SSH_ORIGINAL_COMMAND` | élevée si mal fait | parsing whitelist strict, aucun eval, arguments en positionnels, pubkey re-validée par `ssh-keygen -lf` si dispo (rejet sinon) |
| Corruption `authorized_keys` | élevée | append-only sous verrou, temp+mv pour le retrait, backup `.bak` avant édition, jamais de `sed -i` global — seules les lignes du nonce sont touchées |
| K persistant après crash desktop | faible | `expiry-time` sshd + état d'expiration lu par pair.sh (refus + auto-nettoyage) — ne dépend pas du desktop |
| Serveur à authorized_keys managé/non standard | fonctionnel | détection (pair.sh absent à l'usage / AuthorizedKeysCommand actif → ajout sans effet) → message explicite + mode dégradé H |
