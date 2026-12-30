# AgentControl : analyse et refactor ciblé

> **Date** : 2026-12-17 → 2026-12-24 — analyse ponctuelle (record
> interne, `docs/internal/`), non tenue à jour ; les numéros de lignes
> cités sont ceux de la base figée ci-dessous.

Base : `origin/next_release` à `7518ee2e`. **Les lignes citées sont celles
de cette base**, avant extraction. Pour relire un passage : `git show
7518ee2e:crates/daemon/src/costs.rs | nl -ba`.

Les deux sondes de modèles partagent maintenant leur mécanique. Les
points 1 et 2, initialement documentés comme risques, ont ensuite été
reproduits et corrigés à la demande du mainteneur. Les références
ci-dessous décrivent toujours la base initiale.

## Périmètre et méthode

Inventaire des fichiers suivis sous les cinq racines, sous-répertoires et
tests internes inclus. Les lignes physiques incluent commentaires et lignes
vides ; les fichiers de traduction comptent aussi. Ni CSS, ni tests hors
`src`, ni code généré à la compilation dans ces chiffres.

| Racine | Extension | Fichiers | Lignes | Plus de 1 000 lignes |
| --- | --- | ---: | ---: | ---: |
| `crates/daemon/src` | `.rs` | 85 | 77 199 | 21 |
| `crates/acp-claude/src` | `.rs` | 7 | 4 754 | 1 |
| `crates/acctl/src` | `.rs` | 3 | 3 458 | 1 |
| `crates/proto/src` | `.rs` | 4 | 3 671 | 1 |
| `client/src` | `.ts` | 120 | 47 210 | 13 |

Recherche de blocs identiques puis lecture des chemins appelants, des
branches d'erreur et des tests associés. Pour le transport, la lecture suit
aussi les relais `client-core` et Tauri. C'est une revue ciblée, pas une
mesure de latence ni une reproduction sur un démon en production. La
priorité tient à l'effet possible sur l'utilisateur et au nombre de chemins
devant évoluer ensemble, pas à la seule longueur du fichier.

## Impact élevé : continuité et compatibilité

### 1. Le cache du chat et le démon ne décident pas du rattrapage avec les mêmes limites

- `client/src/features/chat-view.ts:51-54,796-845,885-900` : après contrôle
  de l'identité native et du numéro de séquence, la vue accepte le cache
  rendu ou brut si l'écart tient dans 500 événements. Elle s'abonne alors
  depuis la dernière séquence connue.
- `crates/daemon/src/server/mod.rs:103-115,1500-1508,1836-1855` et
  `crates/daemon/src/journal.rs:396-412` : le démon renvoie le suffixe le
  plus récent, limité aussi à 512 Kio (au moins un événement), et annonce
  `skipped`. `crates/client-core/src/lib.rs:2646-2681` journalise cette
  valeur mais ne retourne que le récepteur ; le pont Tauri renvoie `()`
  (`client/src-tauri/src/commands/connect.rs:424-437`).

**Risque** : si 30 événements d'environ 20 Kio suivent le cache, le nombre
convient mais pas le volume. La vue peut juxtaposer le cache et un suffixe
incomplet. Ce n'est pas une disparition du journal sur disque. La déduplication
par séquence (`chat-view.ts:1854-1896`) ne demande pas les éléments absents.

**Suivi** : `client/tests/hist-loss-e2e.mjs` reproduit le dépassement de
512 Kio et les pages de 48 Kio. Sur `skipped`, Web et Tauri relisent une
fenêtre bornée sans second abonnement. Le test vérifie les séquences 71 à
91, puis 1 à 91 après défilement, ainsi que `/clear` pendant la lecture.
Le pont Tauri est simulé dans ce test, pas un binaire natif.

**Trou adjacent restant (pré-existant, hors portée — revue PR #596,
risque A)** : la pompe de subscription du démon a son propre rattrapage
`Lagged` interne (`crates/daemon/src/server/mod.rs:2285-2319`), borné par
les mêmes 500 événements / 512 Kio — le code le note lui-même : « un lag >
fenêtre laisse un trou de seq — comblable via Events mais non signalé au
client ». Le correctif de la PR couvre les couches client-core/Tauri et
subscribe, pas celle-ci. Scénario : session à flux dense sur connexion
congestionnée — le broadcast interne (capacité 1024, `session/mod.rs:756`)
déborde, la pompe resynchronise et les événements du milieu manquent dans
la vue live jusqu'à la prochaine ouverture. Invisible côté client : la
coalescence `tool_call_update` crée des trous de seq légitimes qui
interdisent la détection par continuité, et en mode Tauri les rejeux du
resync de la pompe client-core sont indiscernables de ceux du démon —
une détection purement côté client est impossible. **Piste de correctif
(PR dédiée)** : la seule approche exacte est un signal du démon — champ
additif de l'enveloppe `Push` (ex. `replay_skipped`, omis à zéro, donc
compatible dans les deux sens) posé sur les pushes du backlog du resync
de pompe quand `skipped > 0`. Les deux clients répercutent déjà
l'enveloppe complète (`connect.rs` émet `v` tel quel, wsclient de même) :
côté Tauri la pompe traduirait le champ en `session-replay-gap` existant
(elle connaît le `conn` — le contrat est déjà testé par t23/t24) ; côté
web `main.ts` peut le lire directement dans le handler session-event.
Reste à reproduire le lag en test d'intégration démon (borne la capacité
du broadcast en test) — non trivial, d'où la PR dédiée.

### 2. Les consommateurs de pages ne reconnaissent pas les mêmes erreurs

`crates/acctl/src/main.rs:1525-1598` et `crates/daemon/src/mcp.rs:76-107`
repassent à la liste non paginée si le message d'erreur contient le nom de
la méthode. Or le démon inclut précisément ce nom dans `response too large`
(`crates/daemon/src/server/mod.rs:307-329`). Web et Tauri filtrent plutôt
des formes d'erreurs de compatibilité (`client/src/core/wsclient.ts:49-60,373-386,419-429`,
`client/src-tauri/src/commands/session.rs:56-79,508-516`).

Deux conséquences distinctes : le CLI peut redemander une réponse encore
plus grande ; une page sans tableau `sessions` vaut une fin de liste vide
pour CLI/MCP, mais une erreur pour les interfaces graphiques. Même le
repli historique diffère entre CLI et MCP si la réponse n'est pas un tableau.

**Suivi** : `crates/proto/src/pagination.rs` et
`client/src/core/wsclient.ts` réservent le repli au refus explicite de la
méthode demandée dès la première page. Une page invalide, un curseur
bloqué et l’épuisement de la garde sont des erreurs, pas une liste
partielle. `crates/acctl/src/pagination_tests.rs` et
`client/tests/pagination-test.mjs` exercent ce contrat avec des réponses
simulées.

### 3. Un tour Claude et un message en cours d'envoi ne sont pas la même unité

`crates/acp-claude/src/main.rs:555-556` enregistre le message avant envoi.
`crates/acp-claude/src/claude.rs:1584-1685,1721-1777` distingue une liste
d'UUID (ensemble exact), un seul UUID (préfixe de la file) et l'absence
d'identifiant (FIFO). Le temporisateur de `claude/turnwatch.rs:327-375`
peut déjà avoir résolu une attente et laissé un crédit pour un résultat tardif.
Dans le démon, `crates/daemon/src/session/prompt.rs:2027-2056,2087-2123,2174-2208`
traite séparément message direct, message d'un pair et message extrait de
la file : provenance, acquittement et écriture au journal diffèrent.

**Risque de refactor** : réduire ces chemins à un unique `pop_front()` ou
à un booléen « livré » peut solder le tour suivant ou dupliquer une bulle.
Ne pas fusionner les trois politiques. Pour une extraction ultérieure,
isoler d'abord la décision de corrélation dans `PromptQueue`, sans déplacer
les envois sous verrou. Conserver notamment les scénarios de
`crates/acp-claude/tests/acp_e2e.rs:680,875,2137` et de
`crates/daemon/src/session/agent/tests.rs:2441,2723,2775`.

## Impact moyen : maintenance et travail répété

### 4. Chaque page de sessions reprend le travail sur toute la liste

`crates/daemon/src/server/sessions.rs:37-64,132-159` reconstruit les
métadonnées, trie sur date puis identifiant et consulte les attentes **à
chaque page**. `crates/daemon/src/session/mod.rs:847-849` clone la structure
entière ; `server/sessions.rs:2665-2686` convertit la métadonnée en JSON
avant de vider quatre catalogues. La taille d'une entrée normale est ensuite
calculée deux fois. Ces appels viennent notamment du rafraîchissement de
`client/src/features/sidebar.ts:301-311`.

Pour P pages et N sessions, il y a P tris des N entrées, même si les
réponses sont petites. Cela ne quantifie pas le temps perdu. Profiler avec
de gros catalogues avant de changer le snapshot. Premier pas possible :
réutiliser la taille hors dégradation. Préserver l'ordre des égalités,
`wait`, `last_event_ts`, `queue_len` et les tableaux vides attendus par le
client (`server/tests.rs:648`). Ne pas ajouter de cache global sans définir
quand il expire.

### 5. Le cycle de l'orchestrateur combine décision, effets et réconciliation

`crates/daemon/src/server/orch.rs:1694-1779,1802-1803,2184-2243,2566-2631`
enchaîne instantanés, collecte, planification, budgets, réveils, sauvegarde
et publication d'état. `orch_plan.rs:805-845` reçoit les instantanés et un
état mutable. Des contrôles d'activation sont répétés avant les effets ;
ils ne sont pas redondants après un `await`. `orch.rs:558-580` fusionne
verdicts et demandes concurrentes avec deux règles de priorité différentes.

Extraire en premier le calcul pur des places disponibles, sans déplacer
la lecture des attentes ni les contrôles d'activation. Tester notamment
qu'une session endormie avec attente vivante compte dans la capacité totale
mais pas dans le travail actif (`server/orch/tests.rs:258,274`). Une
réécriture globale de cette fonction de 938 lignes n'est pas justifiée ici.

### 6. Quatre écritures de configuration répètent la même ouverture

Sous `crates/daemon/src/server/`, `agents_cfg.rs:498-536`,
`forges_cfg.rs:264-278`, `rq_cfg.rs:363-374` et `orch_cfg.rs:1660-1673`
répètent verrou, résolution du chemin, lecture, permissions et analyse TOML.
La fin de transaction est déjà partagée (`orch_cfg.rs:1684-1709`).
Le traitement des permissions dépend du contenu pour les profils.

Si une autre section apparaît, extraire une transaction qui garde le verrou
jusqu'au commit, et non une fonction qui le relâche après lecture. Préserver
les diagnostics par section, les liens symboliques, les commentaires et
les tests d'écritures simultanées (`server/tests.rs:2339`). Pas de changement
de persistance dans cette branche.

### 7. Modèles : séparer la mécanique de sonde des règles métier

**Implémenté en deux commits** dans `crates/daemon/src/model_probe.rs` :

1. `catalogue.rs:147-186` et `costs.rs:136-174` exécutent le même processus.
   Une seule fonction lit stdout sur un thread dédié, attend par intervalles
   de 50 ms avec un délai de 25 s pour le processus et ignore les sorties en
   échec. Les appelants conservent `spawn_blocking` et le décodage UTF-8
   tolérant. Test Unix : sortie de 1 Mio et sortie partielle suivie d'un échec.
2. `catalogue.rs:191-215` et `costs.rs:179-203` reconnaissent la même
   indentation et le même alphabet d'identifiants. L'itérateur renvoie des
   tranches empruntées. Le catalogue prend le nom avant le premier crochet
   et accepte un identifiant seul ; le prix vient du dernier groupe entre
   crochets. Les tests couvrent également tabulation, majuscules rejetées,
   ligne non indentée, ponctuation autorisée et crochets multiples.

**Non mutualisé** : une commande configurable et une commande déduite du
binaire ne sont pas interchangeables. Un résultat vide est mémorisé 60 s
pour le catalogue, pas pour les coûts (`catalogue.rs:18-71`, `costs.rs:24-71`).
Les réponses sont une liste ordonnée et une map paginée par clé, activées
à des versions différentes (`server/misc.rs:362-378,491-536`). Cette
extraction ne réduit pas le nombre de lancements.

**À examiner séparément** : les deux caches consultent l'identifiant du
profil avant la commande. Un changement de commande à identifiant constant
(`server/agents_cfg.rs:775-806`) peut laisser un ancien résultat positif
jusqu'à expiration du TTL d'une heure. Tester deux commandes successives
sous le même nom avant d'introduire une invalidation. Côté TypeScript,
`client/src/features/modelcosts.ts:56-104` accepte un résultat partiel
après 20 pages ; `client/src/features/modelcatalog.ts:53-100` passe en
échec après 100 pages non terminales. Un cache générique ne doit pas
masquer ce choix de produit.

## Impact limité : conventions et tests

### 8. Deux inventaires manuels dont un a déjà divergé

- `crates/acctl/src/main.rs:397-433,474-481,512,1069-1099,1342` :
  `review` est dispatchée mais absente de l'usage et des suggestions ;
  `daemon-restart` figure dans l'usage mais pas dans `COMMANDS`. `rm`,
  `model` et `setcfg` sont suggérées mais manquent dans l'usage. Distinguer
  noms canoniques et alias avant de dériver aide et suggestions d'une même
  table. Corriger les textes serait visible, donc hors refactor.
- `crates/proto/src/lib.rs:1116-1118,2247-2259,2361-2377` : Serde définit
  les noms RPC, `kind_name` les répète pour les logs et `RPC_METHODS` pour
  les capacités. `crates/proto/src/tests.rs:172-186` compare la liste au
  texte d'une erreur Serde, pas aux chaînes retournées par `kind_name`.
  Le `match` garantit l'exhaustivité, pas l'orthographe. Préférer un test
  sur des requêtes représentatives aux macros générant tout le protocole.

### 9. Conserver les tests de bout en bout, alléger leur préparation

`crates/daemon/src/server/tests.rs:316,382-395,712-725,1848-1865` :
`rpc_call` est partagé, mais le montage duplex, la tâche serveur et le
compteur de requêtes sont répétés. Une petite fixture pourrait en être
propriétaire. Garder les scénarios de plusieurs connexions et les assertions
sur la taille réelle des trames explicites. Même principe côté adaptateur :
les conversions d'outils sont déjà partagées par le direct et le rejeu
(`crates/acp-claude/src/claude.rs:1331,1426`, `replay.rs:88,119`) ;
inutile d'unifier leurs cycles de vie.

## Vérification à reproduire

Depuis la racine du worktree : `cargo fmt --all --check`,
`cargo build --release`, `cargo test --workspace` et
`cargo clippy --workspace --all-targets -- -D warnings`.
Le test `crates/daemon/src/server/tests.rs:1822-1901` passe par une commande
locale factice et le RPC `model_catalog` sur 1 500 entrées. Dans `client/` :
`npm ci` puis `npm run build`. Aucune vérification ne nécessite de redémarrer
le démon en service.
