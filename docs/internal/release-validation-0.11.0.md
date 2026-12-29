# Validation de release 0.11.0 (#574)

> **Date** : 2026-12-29 — instantané daté, non tenu à jour. Le verdict
> vaut pour le code testé, pas pour la suite de `next_release`.

## Verdict

**GO SOUS RÉSERVE** : ne pas fusionner tout de suite la PR de release #334.
Le code de `2ea1f4f1` est bon pour la release, et le seul défaut bloquant
trouvé est corrigé (#637). Trois choses restent à faire **avant** de
fusionner :

1. Publier une rc qui contient #637 : passer #334 en « ready » suffit. La
   dernière publiée, la rc.38, porte encore le défaut.
2. Avec cette rc, rejouer
   `tools/release-check/release_check.py --only selfupdate,packages`. Ces deux
   scénarios éprouvent ce qui est **publié**, archives et signatures : ici
   c'était la rc.38, pas le candidat.
3. Toujours avec elle, dérouler à la main la courte liste desktop et Android de
   [maintainer.md](../maintainer.md#release-validation). Rien ici n'a ouvert
   ces applications. Sur Linux, y ajouter la saisie accentuée dans l'AppImage
   (touches mortes, et IBus ou Fcitx si possible) : #640 vient de changer la
   façon dont elle charge les modules de saisie du système.

Et une quatrième **juste après** la sortie de la v0.11.0 : recopier les notes
de version sur sa page GitHub, publiée vide (voir « À annoncer »).

Si `next_release` avance d'ici là, rejouer le contrôle : ce verdict ne
couvre que `2ea1f4f1`. Les PR de #574 fusionnées ensuite ne comptent pas :
elles n'ajoutent que l'outil, sa documentation et des notes de version.

## Ce qui a été testé

- **Candidat** : `next_release` à `2ea1f4f1` (0.11.0). Même verdict la
  veille à `ccbb7115`, `a66fa0c1`, `c445bd2d` et `cb8ae1e4`, avec un contrôle
  moins strict : ses revues l'ont durci.
- **Face à** la v0.10.3, dernière version stable, puis la v0.11.0-rc.38, pour
  les serveurs du canal rc. Archives publiées dans les deux cas.
- **Dernier passage** : depuis la v0.10.3, agent Claude réel compris, 135
  contrôles réussis et 2 échecs tolérables ; depuis la rc.38, sans agent réel,
  116 réussis et aucun échec.
- **Déjà couvert par la CI**, sur le même code produit (tête de #642) :
  tests, et construction du démon et des applications Linux, Windows, macOS
  et Android.
- **Plusieurs passages précédents ont fini en NO-GO**, sans défaut nouveau du
  candidat. Le contrôle est corrigé à chaque fois :
  - la sonde web envoyait son message pendant la reconnexion de l'onglet
    (voir les anomalies tolérables) ; elle attend maintenant qu'il s'annonce
    connecté ;
  - le compte de l'agent réel avait épuisé son quota, ce qui compte
    désormais comme « NON TESTÉ » ;
  - le worker factice agissait avant que l'orchestrateur ait inscrit son
    item ;
  - depuis la rc.38, dernière publiée, ses paquets étaient comparés à
    eux-mêmes ;
  - un onglet v0.10.3 resté ouvert s'était figé, défaut de l'ancien client
    (voir les anomalies tolérables) ; le contrôle rouvre alors la session,
    comme le ferait l'utilisateur ;
  - la remontée de l'historique, faite par script, s'arrêtait parfois sur une
    machine saturée ; elle passe désormais par de vrais tours de molette,
    qui ne la bloquent dans aucune des deux versions ;
  - depuis la rc.35, l'APK était jugé impossible à installer par-dessus :
    son `versionCode` ne change pas au cours d'un cycle, ce qu'Android accepte.

  Tous les scénarios, agent réel excepté, passent aussi sur un cœur saturé.

| Surface | Ce qui a été joué | Résultat |
|---|---|---|
| 1. Versions mixtes | `acctl` v0.10.3 ↔ démon candidat et l'inverse, par socket unix et TCP ; bibliothèque du client desktop candidat face à un démon v0.10.3, par TCP et SSH, y compris avec un jeton laissé par le candidat ; onglet web v0.10.3 resté ouvert pendant la mise à jour ; interface candidate face à un démon v0.10.3 (replis de protocole constatés sur le fil) | OK. Un client v0.10.3 est refusé par TCP, comme prévu ; par SSH c'est déduit, pas joué : même port, même garde |
| 2. Self-update | Vrai updater et vraies releases : v0.10.3 → rc.38 sous supervisord, candidat → rc.38 avec et sans superviseur, retour depuis le cache, redémarrage à la demande, retour à v0.10.3 ; à chaque bascule, une session au repos, une au travail et une endormie | OK |
| 3. Cycle de vie | Journal de 20 000 events, coupure en plein flot, 12 sessions de front, veille et réveil, annulation, agent tué, kill, suppression, arrêts propre et brutal en plein tour ; démon lancé depuis une session ; Claude réel (outil, veille, redémarrage du démon) | OK après #637. Aucun event journalisé perdu ni doublé, contexte de l'agent conservé, aucun process laissé derrière |
| 4. Orchestrateur | Deux items jouets, de la file à la fusion : worktree, PR, revue refusée, correction, revue approuvée, ménage ; pour le second, démon redémarré en pleine revue. Forge simulée, le reste réel | OK, la revue interrompue est refaite |
| 5. Persistance | Home de taille production (63 sessions, 20 626 events, 300 PR, épingles, composants, réglages) écrit par la v0.10.3, puis par la rc.38 : relu après la mise à jour, puis après le retour arrière | OK, à l'identique |
| 6. Client | Interface web dans un vrai Chrome : liste, historique, envoi, fichier, redémarrage ; connexion SSH à travers un vrai sshd, binaire `ssh` et pile native ; APK et `.deb` de la rc.38 installables par-dessus ceux de la v0.10.3 (même signataire, versions croissantes) | OK. Applications desktop et Android à essayer à la main |

## Anomalies

### Bloquante — trouvée et corrigée

**Un démon lancé depuis une session d'agent tuait tous les agents du
démon hôte** (rc.35 à rc.38, et `next_release` jusqu'à `25d43087`). Au
boot, le nettoyage des orphelins (#546) prenait pour orphelin tout agent
dont le parent est un ancêtre du démon qui démarre : c'est le cas de
toute la flotte quand un agent lance `cargo test --workspace` ou essaie un
build. Reproduit dans un bac (3 agents sur 3 tués), corrigé par #637 (0 sur
3, les vrais orphelins toujours nettoyés).

C'est le binaire **lancé** qui tue, pas celui qui héberge. Une branche
partie avant #637 garde donc le défaut, même sur un serveur à jour : la
rebaser avant d'y lancer les tests depuis une session.

### Tolérables

| Constat | Depuis v0.10.3 | Suite |
|---|---|---|
| Un client v0.10.3 ne se connecte plus à un serveur à jour, sauf par son socket local : refus immédiat, `auth-required` | Rupture voulue (#410) | À annoncer |
| Un orchestrateur activé à la main dans `config.toml` change de comportement : dix clés qui avaient une valeur par défaut n'en ont plus (agent, modèle, effort, modes de chaque rôle, répertoires). Notamment, les items étiquetés `AgentControl` attendent tant que `repo_workspaces` ne dit pas où les traiter | Changement voulu (#401), annoncé pour les seules installations neuves. Vérifié : en écrivant ces dix clés, on retrouve les réglages de la v0.10.3 à l'identique | À annoncer |
| Hors conteneur, un serveur dont `bind_tcp` n'est pas en loopback ne redémarre pas après la mise à jour ; la cause et le remède sont dans son journal | Changement voulu (#409, #411) | À annoncer |
| Pas de retour à la v0.10.3 depuis l'application : son updater ne garde pas l'ancien binaire, et cette release n'est pas signée. Fonctionne avec `AGENTCONTROL_ALLOW_UNSIGNED=1` | Changement voulu (#413) | À annoncer |
| Un onglet web v0.10.3 resté ouvert peut se figer quand le démon redémarre : il se dit reconnecté mais n'affiche plus les nouveaux messages, jusqu'à un clic sur la session ou un rechargement. Face à un démon à jour, il montre aussi des lignes brutes `queue_changed`, et perd la liste des PR au-delà de 60 Kio | Le gel est un défaut de l'ancien client, à tout redémarrage, corrigé dans le candidat (#608) : vérifié en forçant le même chemin de reconnexion. Le reste vient du démon, qui croit tout onglet de son âge | À annoncer |
| Deux messages d'aide de l'application (`dupdate_self_manual`, `drs_manual_sup`) citent l'unité systemd `agentcontrol` ; celle livrée s'appelle `agentcontrol-daemon` | Nouveau | À corriger |
| Après un redémarrage du démon, la fenêtre du jeton web se ferme avant que la connexion soit rétablie (jusqu'à 2 s observées). Un message envoyé entre-temps est refusé, `connection lost` ; son texte reste dans le champ | Identique | À améliorer |
| Sur une machine très chargée, remonter l'historique à coups de touche « Début » peut arrêter le chargement des messages anciens. Redescendre un peu puis remonter le relance ; la molette ne le provoque pas | Identique | À améliorer |
| Les messages en file d'attente sont perdus quand le démon s'arrête | Identique | À améliorer |
| Une revue de PR en cours quand le démon s'arrête est perdue : le suivant la reprend de zéro 2 minutes plus tard, et l'essai compte parmi les 4 permis | Identique | Mettre à jour hors revue, si possible |
| Une revue de PR mise en pause par la limite d'usage de son relecteur est arrêtée dès sa reprise, si plus de 45 minutes ont passé depuis son début : la pause suspend le délai, pas le chronomètre. Elle repart de zéro, et l'essai compte aussi | Identique | À corriger |
| L'orchestrateur garde un worker 4 minutes après la fusion de sa PR | Identique | Aucune |
| RUSTSEC-2026-0724, `zbus` 5.19.0 : déni de service local sur le client Linux, corrigé en 6.9.0. Rend rouge le job `audit`, consultatif | Identique | À mettre à jour |

## À annoncer aux utilisateurs de la v0.10.3

Ces phrases sont dans les notes de version (« Migration: … »), sur les
lignes de #401, #410, #411, #413 et #608. **Elles ne paraissent que dans la
description de #334** : comme les précédentes, la page GitHub de la v0.11.0
sortira vide, et l'application n'affiche pas de notes. Les y recopier dès la
publication, commandes dans [maintainer.md](../maintainer.md).

1. Mettre à jour **les applications d'abord, les serveurs ensuite** : une
   application à jour parle encore à un serveur v0.10.3, pas l'inverse.
2. Garder une copie de l'ancien `agentcontrol-daemon`.
3. Dans `config.toml`, avant la mise à jour : écrire les clés qu'un
   orchestrateur activé à la main laissait par défaut (la note de #401 en
   donne la liste et les valeurs) ; poser `allow_non_loopback_tcp = true` si
   `bind_tcp` n'est pas en loopback.
4. Après la mise à jour, recharger les onglets web restés ouverts.

Rien de tout cela ne concerne un serveur déjà en rc : depuis la rc.38,
aucun réglage par défaut ne change.

## Non testé

- **Application desktop** (Linux, Windows, macOS) et **Android** : ni
  affichage ni émulateur sur la machine de contrôle. Liste à dérouler à la
  main dans [maintainer.md](../maintainer.md#release-validation), avec une rc
  publiée **après** #637.
- **Agents réels autres que Claude.**
- **Client en retard de plus de 1 024 events** sur une session en direct :
  jamais provoqué, même en rafale sur un cœur saturé. D'après le code, le
  démon renvoie alors les 500 derniers au plus, sans signaler les autres. Ils
  restent dans le journal et s'affichent en rechargeant l'application.
  Identique en v0.10.3.
- **Serveur v0.10.3 sans superviseur** : d'après son code, il installe la
  nouvelle version mais demande un redémarrage à la main.

## Rejouer

`tools/release-check/release_check.py --real`, procédure dans
[maintainer.md § Release validation](../maintainer.md#release-validation).
