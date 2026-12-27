# Analyse des performances AgentControl

Date : 2026-12-22. Portée : analyse en lecture seule du démon Rust, du client Tauri/web et du trafic réel du démon local. Aucun code du repo n'a été modifié hors du présent rapport ; le démon live n'a pas été redémarré ni reconfiguré.

## Résumé exécutif

1. **Le goulot dominant du chargement n'est pas le calcul démon mais le volume JSON non compressé et la séquentialité des pages.** Pour `s-47477032` (4 301 events, journal de 9,28 Mo), la première fenêtre de conversation transfère 218 events en **9 RPC `events` séquentiels** pour 311 Ko, plus 39 Ko de catalogues ; le replay `subscribe` peut ajouter 290 events / 503 Ko. Les réponses mettent seulement quelques millisecondes chacune en local.
2. **Le faux positif « connexion perdue » est confirmé**, avec une précision importante : les réponses RPC sont bien prioritaires dans la file d'émission démon, mais cette priorité ne peut pas retirer les centaines de Ko de replay déjà copiés dans les buffers kernel/TCP/SSH. Mesure sur lien limité : la sonde arrive après ~183 Ko de pushes et met **2,8 s à 64 Ko/s, 5,6 s à 32 Ko/s, 11,3 s à 16 Ko/s** — au-delà du timeout desktop de 8 s.
3. **Le cycle peut devenir auto-entretenu** : le flood maintient le transport « vivant », donc les timeouts sont excusés ; après ~6 sondes en échec puis un second strike (~60-70 s de congestion), le client tue/reconnecte, rouvre la session et relance listes + pages + replay, ce qui re-sature le lien.
4. **Aucune compression n'est utilisée sur le chemin principal** : ni `-C` sur le tunnel SSH desktop, ni compression WebSocket. Le journal test se gzippe à **9,2 %** de sa taille. Même en tenant compte d'un trafic moins compressible en live, c'est le levier transverse le plus important.
5. **Régression/manque d'optimisation important en mode web** : contrairement au bridge Tauri, `wsclient.ts` pagine `pr_list` sans utiliser le cache `if_version`. Le registre local fait 574 entrées / 235 Ko / 12 pages ; en web il est donc re-téléchargé à chaque refresh de sidebar (~10 s) alors qu'une réponse `unchanged` tient en 82 octets.
6. **79 % du journal test sont des `tool_call_update`** (7,34 Mo / 9,28 Mo), essentiellement des snapshots cumulatifs de sorties. Le client sait déjà les coalescer par frame de rendu ; le transport et le journal ne le font pas. Une reconstruction sémantique minimale de l'état final réduirait le journal test d'environ **47 %** et la queue de replay mesurée d'environ **29 %** — inférieur à la compression, mais structurellement utile.
7. **Le scan `/proc` de sysinfo rend chaque `daemon_status` anormalement coûteux** : ~25 ms par sonde sur ce démon, parce que sysinfo 0.32.1 liste tous les processus/tasks avant d'appliquer le filtre à un seul PID. Ce n'est pas la cause principale du symptôme, mais c'est un correctif très bon marché.

## Méthode et environnement de mesure

- Démon local `agentcontrol-daemon` v0.11.0-rc.33, pid 396984, socket loopback/Unix, machine 4 cœurs ; `/proc` contenait environ 296 processus et 2 438 tasks pendant les mesures.
- Mesures par client Python NDJSON ad hoc dans `/tmp` (lecture seule côté démon), et lectures directes des journaux `~/.agentcontrol/sessions/`.
- Les temps locaux mesurent surtout coût démon + sérialisation + loopback. Ils ne représentent pas un WAN ; les estimations à 16/32/64 Ko/s servent à modéliser un tunnel ou une connexion lente.
- Session longue de référence : `s-47477032`, 4 301 lignes-events, fichier `events.jsonl` de 9 279 045 octets.

### Mesures RPC locales représentatives

| Opération | Volume réponse | Latence locale observée | Remarque |
|---|---:|---:|---|
| `daemon_status` | 2 466 o | ~25 ms | quasi entièrement attribuable au scan `/proc` (voir C5) |
| `list_sessions_page` page unique courante | 16,8 Ko | ~14 ms | 20 sessions dans la page mesurée |
| `session_info` `s-47477032` | 1,6 Ko | ~4,7 ms | marquée `catalogs_split` |
| `session_catalogs` `s-47477032` | 38,8 Ko | ~1,5 ms | re-fusionnée dans `session_info` côté bridge |
| fenêtre initiale `events` `s-47477032` | 311 466 o | ~59 ms wall local | 9 pages séquentielles, 218 events |
| `pr_list_page` registre complet | 235 576 o | ~53 ms wall local | 574 entrées, 12 pages |
| même avec `if_version` valide | 82 o | ~3 ms | `{unchanged:true}` |
| `backlog_metrics` | ~39 Ko | ~192-223 ms | la commande CLI sous-jacente émettait ~1,8 Mo avant agrégation |

Décomposition des 9 pages initiales mesurées : 129, 35, 3, 2, 1, 8, 2, 18 puis 20 events. La demande client est pourtant `limit=200` : c'est la borne d'octets côté démon (~48 Ko/page) qui découpe les réponses. Chaque page mesurée coûte environ 5-7 ms en local, mais elles sont strictement séquentielles car le curseur `before_seq` dépend de la page précédente.

## Constats détaillés

### C1 — La première ouverture d'une longue session est volumineuse et séquentielle

**Constat.** Ouvrir `s-47477032` sans cache ni tail prefetch déclenche :

1. `session_info` (`chat-view.ts` l.733-739) ;
2. fusion synchrone de `session_catalogs` quand `catalogs_split` est vrai (bridge Tauri `client/src-tauri/src/commands/session.rs` l.473-505, même contrat web `client/src/core/wsclient.ts` l.324-337) ;
3. rafale séquentielle `events` pour reconstituer `INITIAL_PAGE=200` (`chat-view.ts` l.2376-2402) ;
4. `subscribe` à la fin (`chat-view.ts` l.885-894), avec rattrapage borné côté démon.

Pour la session mesurée, cela représente au minimum ~351 Ko avant replay live. Sur loopback ce n'est pas dramatique ; à 32 Ko/s, le seul transfert initial vaut ~11 s, et à 16 Ko/s ~22 s, avant même le rendu DOM ou les blobs à la demande.

**Preuves.**

- `INITIAL_PAGE=200` : `client/src/features/chat-view.ts` l.47 ; fenêtre de replay `REPLAY_WINDOW=500` l.54.
- Pagination arrière séquentielle : `client/src/features/chat-view.ts` l.2376-2402 — chaque appel attend la page précédente pour calculer `before_seq`.
- Ouverture et insertion initiale : `client/src/features/chat-view.ts` l.853-874.
- Borne du replay : `crates/daemon/src/server/mod.rs` l.107-115 (`500` events / 512 Kio) et lecture en `spawn_blocking` l.1659-1673.
- Mesure directe : 9 pages, 218 events, 311 466 octets, ~59 ms wall local.

**Proposition chiffrée.**

- **Compresser le transport** avant toute optimisation de pagination : impact élevé (potentiellement plusieurs fois moins d'octets ; le journal test gzippe à 9,2 %), effort faible à moyen selon SSH seul ou SSH+WebSocket.
- **Versionner/cacher les catalogues** par hash de contenu ou par révision démon : 39 Ko évités à chaque ouverture quand rien n'a changé ; impact moyen, effort moyen (~1-2 j).
- **Introduire une réponse/stream d'historique par budget d'octets côté serveur** plutôt que N RPC chaînés, ou fournir un manifeste de curseurs permettant de paralléliser des fenêtres arrière : impact élevé sur RTT WAN, effort élevé (~3-5 j) car le contrat d'ordre et la reprise doivent rester exacts.
- Rendre la fenêtre initiale **adaptative au lien** (moins d'events sur connexion lente, complétion en arrière-plan) : impact moyen, effort moyen.

### C2 — Le journal est dominé par des snapshots cumulatifs de `tool_call_update`

**Constat.** Dans `s-47477032`, les `tool_call_update` représentent 3 137 events sur 4 301 et **7 339 792 octets sur 9 279 045, soit 79,1 %**. Les sorties sont des snapshots cumulatifs : chaque update répète le préfixe déjà envoyé.

**Preuves.**

- Comptage direct du fichier journal : 3 137 `tool_call_update`; 7,34 Mo sur 9,28 Mo.
- Le renderer documente explicitement la sémantique cumulative : `client/src/features/event-renderers.ts` l.1066-1086.
- Le client coalescing déjà les updates d'une même frame : `client/src/features/chat-view.ts` l.1806-1830 (« seul le dernier est jamais visible »).
- Simulation sur les 290 events du replay borné : 503 419 octets d'origine ; en ne gardant que le dernier update porteur de contenu par `call_id` plus l'update terminal nécessaire à l'état final : 161 events / 356 697 octets, soit **-29,1 %**. Sur le journal complet, la même reconstruction sémantique donne 2 009 events / 4,90 Mo, soit **-47,2 %**. Ce n'est pas une simple suppression d'events : les updates terminaux sans excerpt doivent être conservés, sinon la sortie précédemment accumulée perdrait son statut final.

**Proposition chiffrée.**

- **Transport/journal en deltas ou chunks** plutôt que snapshots cumulatifs : impact élevé sur les longues sessions, effort élevé (~4-8 j) car cela touche protocole, journal, recherche, replay et compatibilité.
- **Coalescence sémantique au replay** (dernier snapshot porteur + transition terminale par `call_id`) : impact moyen (-29 % mesuré sur la queue bornée), effort moyen (~2-4 j) ; moins rentable que la compression mais indépendant du transport.
- **Compaction du journal hors ligne** selon la même sémantique : impact moyen sur disque/recherche/chargements ultérieurs, effort moyen ; à ne faire qu'avec un format/version de journal explicite.

### C3 — Aucune compression transport malgré un JSON extrêmement compressible

**Constat.** Le tunnel SSH desktop est lancé sans `-C` ; le chemin WebSocket maison ne négocie pas `permessage-deflate` ; aucune compression applicative NDJSON n'a été trouvée.

**Preuves.**

- Arguments SSH du transport binaire : `crates/client-core/src/lib.rs` l.900-929 (`-N -L`, keepalives, host-key checking — pas de `-C`).
- La seule occurrence `Deflated` pertinente concerne les exports zip de fichiers, pas le transport RPC.
- Mesure fichier : gzip du journal `s-47477032` = 857 891 octets contre 9 279 045, ratio **0,092** (~10,8×).
- Les événements de conversation sont particulièrement répétitifs (enveloppes JSON, snapshots cumulatifs), donc le ratio réel variera, mais même une compression 3-5× transformerait les scénarios à lien lent.

**Proposition chiffrée.**

1. **Ajouter `-C` au tunnel SSH desktop** (ou option `Compression yes`) : effort faible (~0,5-1 j avec tests de compatibilité), impact très élevé sur desktop/tunnel. Coût : CPU supplémentaire des deux côtés ; généralement favorable sur WAN, à mesurer sur réseau local très rapide.
2. **Compression applicative ou `permessage-deflate` côté web** : effort moyen (~2-4 j, selon qu'on reste sur codec maison ou bibliothèque WS), impact très élevé en mode web.
3. Si la compression SSH est adoptée, mesurer avant/après la latence des petites sondes : la compression peut ajouter un peu de latence mais réduit fortement le head-of-line sur les gros flux.

### C4 — Mode web : `pr_list` retélécharge 235 Ko toutes les ~10 s sur ce démon

**Constat.** Le bridge Tauri utilise un cache versionné `if_version` pour `pr_list_page`. Le client web pagine aussi, mais ne transmet jamais `if_version` et ne conserve pas la version/réponse : chaque refresh rapporte le registre complet.

**Preuves.**

- Cache Tauri : `client/src-tauri/src/commands/session.rs` l.126-150, réponse `unchanged` réutilisée l.160-164 et cache écrit l.187-193.
- Web : `client/src/core/wsclient.ts` l.353-397 — pagination `pr_list_page` sans `if_version` ni cache.
- Le refresh sidebar appelle `list_sessions` et `pr_list` en parallèle (`client/src/features/sidebar.ts` l.297-310), et le watchdog appelle `refresh()` à chaque tick de 10 s (`client/src/features/connections.ts` l.814-847).
- Mesure réelle : 574 entrées, 270 `open` + 13 `draft`, 12 pages, 235 576 octets. Réponse avec `if_version` valide : 82 octets.
- À 32 Ko/s, 235 Ko prennent ~7,4 s toutes les 10 s ; à 16 Ko/s, ~14,7 s toutes les 10 s : le mode web peut saturer durablement le lien avant même tout chargement de conversation.
- De plus, le client web émet immédiatement chaque RPC (`wsclient.ts` l.460-479) ; il n'a pas les classes Light/Heavy du client Rust (`crates/client-core/src/lib.rs` l.1529-1564). Les deux chaînes paginées `list_sessions`/`pr_list` peuvent donc s'entrelacer librement.

**Proposition chiffrée.**

- **Porter le cache `if_version` dans `wsclient.ts` à parité avec Tauri** : impact très élevé en web (235 Ko → 82 o quand inchangé), effort faible (~0,5-1 j). C'est le correctif performance le plus évident de cette analyse.
- **Porter ou simplifier l'ordonnancement Light/Heavy en web** : impact moyen à élevé sur liens lents, effort moyen (~1-2 j).
- À plus long terme, distinguer les PR pertinentes pour la sidebar des 574 entrées du registre ou fournir un delta par version : impact élevé à grande échelle, effort moyen/élevé.

### C5 — Le faux positif de déconnexion : mécanisme end-to-end confirmé

**Constat.** Le mécanisme n'est pas exactement « la sonde reste derrière la file démon » : côté démon, les réponses RPC ont une voie haute drainée avant les pushes. En revanche, cette priorité s'arrête aux frames encore dans la file userland. Pendant un replay, des centaines de Ko de pushes sont rapidement copiés dans le buffer kernel/TCP puis dans le tunnel ; ils ne peuvent plus être réordonnés. Une sonde émise ensuite passe devant les frames encore en file, mais reste derrière les octets déjà engagés.

**Preuves code.**

- Une writer task par connexion, deux files `hi`/`lo`, `select! biased` qui draine les réponses avant les pushes : `crates/daemon/src/server/mod.rs` l.1701-1758.
- Les requêtes sont dispatchées en tâches concurrentes, donc `daemon_status` n'attend pas la fin du handler `subscribe` : `crates/daemon/src/server/mod.rs` l.2083-2100.
- Mais le replay envoie en rafale chaque event historique : `crates/daemon/src/server/mod.rs` l.2020-2025.
- La file sortante est bornée à 8 Mio (`mod.rs` l.129 et réservation l.353-367), très au-dessus des ~500 Ko d'un replay : la congestion part donc dans kernel/tunnel avant de déclencher la protection.
- Watchdog desktop : timeout `daemon_status` 8 s (`client/src-tauri/src/commands/session.rs` l.280-292) ; web 60 s.
- Timeouts excusés si `silent_ms < 8 s`, mais plafonnés : `client/src/features/connections.ts` l.32-38 et logique l.412-444 ; 2 strikes déclarent down l.445-452.

**Mesure end-to-end.** Un proxy local limitant le débit a été interposé entre un client de test et le démon ; `subscribe(after_seq=3801)` sur `s-47477032`, puis sonde `daemon_status` pendant le replay :

| Débit imposé | Latence de la sonde | Position dans le flot entrant |
|---:|---:|---|
| 64 Ko/s | 2,81 s | après 183 451 octets / 58 pushes |
| 32 Ko/s | 5,63 s | après 183 451 octets / 58 pushes |
| 16 Ko/s | 11,25 s | après 183 451 octets / 58 pushes |

La constance des 183 Ko montre précisément l'effet de buffer kernel : à ces débits, le démon a déjà engagé cette quantité avant que la réponse haute priorité puisse être insérée. À 16 Ko/s, le timeout desktop de 8 s est donc dépassé. Le replay complet mesuré fait 503 419 octets (~31 s à 16 Ko/s), et une ouverture complète peut dépasser 1 Mo une fois ajoutés catalogues, pages initiales, listes et prefetch — cela atteint la zone des ~60-70 s nécessaire au plafond d'excuses puis aux deux strikes.

**Verdict sur les trois suspects initiaux.**

- **(a) head-of-line blocking : confirmé**, mais principalement dans les buffers kernel/tunnel, pas dans l'ordre des files démon.
- **(b) silence démon > 8 s pendant calcul/sérialisation : non confirmé comme cause principale sur cette machine.** Les pages `events` coûtent 5-7 ms et le replay disque est en `spawn_blocking`. Ce cas reste possible sur hôte très chargé ou journal/index pathologique, mais aucune mesure ne le montre ici.
- **(c) frame WebSocket livrée seulement complète : facteur secondaire.** Les frames sont bornées (~64 Kio) ; même à 16 Ko/s une frame met ~4 s, sous le timeout web de 60 s. Le problème web est plutôt le volume continu et l'absence de cache `pr_list`.

**Options de correctif.**

| Option | Impact estimé | Effort estimé | Avantages / inconvénients |
|---|---:|---:|---|
| Utiliser `replay_bytes` + progression d'octets côté client pour accorder une grâce bornée aux sondes pendant le replay | Élevé | 1-2 j | Cible exactement le faux positif ; ne réduit pas le temps de chargement. Nécessite comptage fiable des pushes et garde-fou absolu. |
| Compression SSH `-C` puis compression web | Très élevé | 0,5-4 j selon portée | Réduit à la fois latence, volume et probabilité du faux positif ; ne garantit pas l'isolation de la sonde. |
| Connexion/canal de contrôle séparé pour `daemon_status` | Très élevé | 3-5 j | Robuste même si le canal données est saturé ; double transports/tunnels/auth et complexifie le cycle de vie. |
| Pacing/réordonnancement du replay : pauses, insertion opportuniste des réponses hi, petites rafales puis yield | Élevé | 2-4 j | Garde une seule connexion ; ne peut pas retirer les octets déjà copiés kernel, mais limite la profondeur engagée. |
| Reprise incrémentale après reconnect au dernier seq réellement reçu | Élevé | 2-4 j | Évite de re-télécharger le même replay après faux positif ; exige une persistance/validation du seq côté client et la gestion des resets de journal. |
| Plafond d'excuses basé sur octets reçus utiles plutôt que nombre de sondes | Moyen | 1-2 j | Mieux qu'un compte aveugle ; ne suffit pas si « utile » inclut un flood qui empêche tout RPC. |

Recommandation : traiter d'abord la compression et la grâce de replay basée sur `replay_bytes` ; garder la voie de contrôle séparée comme solution structurelle si les faux positifs persistent.

### C6 — `daemon_status` scanne tout `/proc` pour ne lire qu'un seul processus

**Constat.** Chaque sonde `daemon_status` coûte ~25 ms sur le démon local. La cause est le rafraîchissement sysinfo du process démon : malgré `ProcessesToUpdate::Some(&[pid])`, sysinfo liste d'abord tout `/proc` et recurse dans `task/` avant de filtrer.

**Preuves.**

- Appel démon : `crates/daemon/src/server/misc.rs` l.147-175, notamment `refresh_processes(ProcessesToUpdate::Some(&[pid]))` l.164-165.
- sysinfo 0.32.1 : `unix/linux/process.rs` l.722-803 ; le filtre est appliqué seulement après `read_dir` et la collecte des entries l.761-779.
- Machine de mesure : ~296 pids / 2 438 tasks, 4 cœurs. Le coût croît avec le nombre de tasks de l'hôte.
- Le handler n'est pas isolé en `spawn_blocking` ; il consomme un worker tokio pendant ce scan. Les requêtes sont concurrentes, donc cela ne gèle pas toute la connexion, mais c'est un coût répété par client toutes les 10 s.

**Proposition chiffrée.**

- Lire directement `/proc/self/stat` et `/proc/self/status` (Linux) ou cacher le résultat 1-2 s, avec fallback sysinfo sur les autres plateformes : impact moyen (25 ms → typiquement <1-2 ms par sonde), effort faible (~0,5-1 j).
- À défaut, `spawn_blocking` évite d'occuper le runtime async mais ne réduit pas le CPU total : impact faible/moyen, effort très faible.

### C7 — Refresh périodique, prefetch et registre PR : trafic de fond non négligeable

**Constat.** Même sans session ouverte, le client entretient plusieurs flux :

- watchdog `daemon_status` toutes les 10 s puis `sidebar.refresh()` ;
- `list_sessions` + `pr_list` en parallèle à chaque refresh ;
- `prCountTick` toutes les 60 s, potentiellement précédé de `pr_sync` quand des badges existent ;
- prefetch des queues toutes les ~60 s par défaut.

**Preuves.**

- Watchdog et refresh : `client/src/features/connections.ts` l.814-847.
- Refresh sidebar : `client/src/features/sidebar.ts` l.297-310.
- Tick PR : `client/src/features/sidebar.ts` l.457-480, timer l.1800.
- Prefetch : `client/src/features/session-prefetch.ts` l.1-8, 17-22, 135-145 — jusqu'à `TAIL_MAX` sessions, 5 events chacune, 3 requêtes concurrentes.
- Mesures : `list_sessions_page` courant 16,8 Ko ; registre PR complet 235 Ko en web non caché ; un event peut atteindre la borne ~48 Ko si sa sortie/diff est grosse.

**Proposition chiffrée.**

- Court terme : corriger le cache `if_version` web (cf. C4) — le plus gros gain.
- Ajouter un **budget d'octets explicite** au prefetch ou réduire son occurrence sur connexion lente : impact moyen, effort faible/moyen (~0,5-1,5 j). Le prefetch est utile à la latence de switch, mais il peut concurrencer la session affichée sur un lien étroit.
- Versionner ou delta-encoder `list_sessions` : impact moyen à fort quand le nombre de sessions croît, effort moyen/élevé. Une simple version globale sera souvent invalidée par `last_event_ts` sur agents actifs ; un delta par session ou une révision par champ est plus utile mais plus complexe.
- Persister le cache PR côté client entre redémarrages : impact moyen au boot (évite le premier téléchargement de 235 Ko), effort faible/moyen, avec invalidation par version.

### C8 — Concurrence inter-connexions : isolation correcte, mais pas de QoS globale

**Constat.** Un client qui flood ne met pas directement ses frames dans la writer queue d'un autre client : chaque connexion a son writer, ses files hi/lo et son compteur de backlog. Les handlers sont également concurrents. Il n'y a donc pas de head-of-line global simple.

**Preuves.**

- Writer et outbox instanciés dans `serve_conn` pour chaque connexion : `crates/daemon/src/server/mod.rs` l.1686-1758.
- Dispatch concurrent par connexion : `mod.rs` l.2083-2100.
- Replay disque hors executor async : `mod.rs` l.1651-1673.

**Limites.**

- Toutes les connexions partagent CPU, runtime tokio, bande passante hôte et éventuellement le même process sshd côté serveur.
- `send_push` sérialise l'event séparément pour chaque connexion abonnée (`mod.rs` l.2316-2338) : N clients abonnés à la même session multiplient le coût de sérialisation. Ce n'était pas le goulot mesuré ici, mais cela peut compter avec plusieurs clients sur un hôte chargé.
- Il n'existe ni métrique ni limite de débit par connexion permettant de diagnostiquer ou lisser la concurrence.

**Proposition chiffrée.** Ajouter des compteurs par connexion (bytes en file, bytes écrits, age du plus vieux frame, temps de sérialisation) dans `daemon_status` ou une méthode de diagnostic : impact moyen pour le debugging production, effort faible/moyen. Une QoS inter-connexions n'est pas prioritaire tant que la compression et les caches ne sont pas en place.

### C9 — `backlog_metrics` est coûteux à produire malgré une réponse modeste

**Constat.** La réponse RPC mesurée fait ~39 Ko mais prend ~192-223 ms en local. La cause n'est pas le transfert : la commande `agentbacklog --list --all --json` produit environ 1,8 Mo / 532 items, que le démon lit et agrège à chaque appel.

**Preuves.**

- Mesure directe : 192, 222 et 223 ms pour trois appels successifs ; réponse ~39,3 Ko.
- Sortie CLI mesurée : ~1,8 Mo / 532 items.

**Proposition chiffrée.** Ajouter un mode compact/aggregate à `agentbacklog` ou un cache démon invalidé sur mutation : impact faible/moyen (vue Backlog plus rapide, moins de charge CPU), effort faible/moyen (~0,5-1,5 j). Ce n'est pas sur le chemin principal du chargement de session.

### C10 — Rendu client et télémétrie : bonnes bases live, angles morts au chargement

**Constat.** Le rendu live est déjà relativement soigné : coalescing par `requestAnimationFrame`, déduplication des `tool_call_update` par frame, sentinelles et pagination. Le point aveugle se situe plutôt au chargement initial et à l'observabilité réseau.

**Preuves.**

- Coalescing live : `client/src/features/chat-view.ts` l.1795-1845.
- La pagination scroll-up boucle parce que les rafales de `tool_call_update` ne produisent pas de nœud propre : `chat-view.ts` l.2438-2475.
- Télémétrie #297 : latence RPC par méthode, bytes WS reçus, durée `JSON.parse`, pushes Tauri, long tasks, DOM flush, input/fitInput et FPS échantillonné (`client/src/features/telemetry.ts` l.1-15, 61-84, 152-173).
- Les injections core sont minimales : `client/src/core/probe.ts` l.9-16.

**Manques pour diagnostiquer ce symptôme en production.**

- octets par méthode RPC, pas seulement latence ;
- temps de séjour avant émission / concurrence des requêtes ;
- phases d'ouverture (`session_info`, catalogs, chaque page `events`, subscribe, premier rendu) ;
- `replay_events`/`replay_bytes` annoncés puis octets/events effectivement reçus ;
- cache hit/miss des conversations et catalogs ;
- corrélation explicite watchdog ↔ bytes reçus pendant la fenêtre ;
- distinction desktop SSH natif/binaire/web dans les lignes de métriques.

**Proposition chiffrée.** Étendre `telemetry.ts` avec un résumé par phase d'ouverture et bytes/méthode : impact élevé pour réduire le temps de diagnostic futur, effort faible/moyen (~1-2 j). Ne pas ajouter de contenu utilisateur ni chemins : compteurs et tailles seulement.

## Classement final par impact

Échelle d'effort indicative : S < 1 j, M ≈ 1-3 j, L > 3 j. Les impacts tiennent compte à la fois du chargement initial, des liens lents et de la probabilité du faux positif.

| Rang | Action | Impact estimé | Effort | Constats |
|---:|---|---|---|---|
| 1 | Compression transport : `-C` SSH desktop immédiatement, puis compression web/WS | Très élevé, transverse | S/M | C3, C5 |
| 2 | Cache `if_version` de `pr_list` dans le client web + parité Light/Heavy | Très élevé en mode web | S | C4, C7 |
| 3 | Grâce de watchdog pendant replay basée sur `replay_bytes`/octets de progression ; reprise au seq connu | Très élevé sur le symptôme utilisateur | M | C5 |
| 4 | Réduire les snapshots cumulatifs : coalescence au replay puis deltas/chunks à terme | Élevé sur longues sessions | M/L | C2 |
| 5 | Versionner/cacher `session_catalogs` et rendre l'historique initial moins séquentiel/adaptatif | Élevé sur ouverture | M/L | C1 |
| 6 | Télémétrie bytes/phase/replay/watchdog | Élevé comme multiplicateur de diagnostic | M | C10 |
| 7 | Remplacer le scan sysinfo complet par `/proc/self` ou cache court | Moyen, quasi gratuit | S | C6 |
| 8 | Budget d'octets/adaptation du prefetch ; versionnement ou delta de `list_sessions` | Moyen | M | C7 |
| 9 | Mode compact/cache pour `backlog_metrics` | Faible/moyen | S/M | C9 |
| 10 | Compteurs/QoS inter-connexions | Moyen mais non urgent | M | C8 |

## Conclusion

Le symptôme n'est pas un simple bug de timeout : c'est l'interaction d'un protocole JSON volumineux, d'un replay borné mais encore large, de buffers kernel/tunnel impossibles à réordonner, et d'un watchdog qui finit par recycler la connexion quand la congestion dure plus d'une minute. Les deux gains rapides et sûrs sont la compression du tunnel et le cache `if_version` web ; le correctif spécifique du faux positif doit ensuite exploiter `replay_bytes` et la progression réelle plutôt que de compter aveuglément des sondes. Les refontes de pagination et de `tool_call_update` sont structurelles mais doivent être planifiées après ces quick wins.
