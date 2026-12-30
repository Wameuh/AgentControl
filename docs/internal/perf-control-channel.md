# Canal de contrôle séparé — évaluation (#563, suite C5 de l'analyse perf)

> **Date** : 2026-12-25 — décision datée (record interne,
> `docs/internal/`), non tenue à jour.

Question posée par l'analyse perf du 2026-12-22 (constat C5,
`docs/internal/perf-analysis.md`) : les réponses RPC sont
prioritaires dans la file userland du démon, mais une fois des centaines
de Ko de replay copiés dans les buffers kernel/TCP/tunnel, une sonde
`daemon_status` ne peut plus les doubler. Faut-il une **voie de contrôle
séparée** pour les signaux vitaux (watchdog, `daemon_status`, quelques
RPC légères) ?

**Décision : non, pas pour l'instant.** Les mitigations moins coûteuses
ont fermé le besoin réel. Ce document consigne la mesure comparative,
l'analyse des scénarios résiduels et les déclencheurs qui rouvriraient
la question.

## Ce qui a changé depuis l'analyse

| PR | Apport |
|---|---|
| #611 | Compression SSH `-C` **opt-in** par profil de connexion (OFF par défaut — oracle type CRIME, CVE-2026-106582) |
| #612 | Grâce watchdog bornée pendant les floods : timeouts excusés tant que `replay_pending > 0` ou que les réponses RPC progressent — 60 sondes / 15 min murales, collante (`graceDone`) |
| #615 | Coalescence sémantique des `tool_call_update` au replay (−29 % mesuré sur la queue bornée) |
| #619 | Fenêtre initiale de conversation via le replay `subscribe` (moins de RPC paginées) |
| #623 | Reprise incrémentale après reconnexion : curseur `after_seq` = plus haut seq reçu en continu — un reconnect ne re-télécharge plus le replay déjà reçu |
| #624 | `permessage-deflate` sur le WebSocket du mode web (négocié si le client l'offre — ~10× sur le JSON NDJSON) |
| #616 | `daemon_status` ne scanne plus tout `/proc` (rss/cpu via `/proc/self`) |

## Mesure comparative — sonde pendant un replay saturant

Harnais : `client/tests/control-channel-eval.py`. Démon jetable +
session synthétique au journal ~520 Kio ; proxy TCP limitant le débit
daemon→client (bucket 1 s **démarrant plein** — une rafale initiale
d'environ une seconde de débit est autorisée à chaque mesure) ; client
NDJSON qui `subscribe` (replay borné à 500 events / 512 Kio côté démon)
puis envoie 12 sondes `daemon_status` espacées de 1,5 s. **Débit non
compressé** = pire cas (SSH sans `-C`, TCP direct) ; le mode web divise
le volume par ~10.

Résultat sur `next_release` (post-#624), replay de 507 830 o / 341 events :

| Débit imposé | Latence 1ʳᵉ sonde | Latences sondes 1-6 | Sondes > timeout desktop 8 s |
|---:|---:|---:|---:|
| 64 Ko/s | 7,1 s | 7,1 → 1,3 s | 0 / 12 |
| 32 Ko/s | 15,2 s | 15,2 → 8,1 s | 6 / 12 |
| 16 Ko/s | 31,4 s | 31,4 → 16,6 s | 12 / 12 |

La sonde attend essentiellement la durée totale du flood
(~508 Kio / débit) : le proxy à grand buffer se comporte comme un
tunnel SSH à grande fenêtre — les octets déjà engagés ne sont plus
réordonnables. **Le head-of-line transport persiste** : aucun mécanisme
côté file userland ne peut y changer quoi que ce soit.

Comparaison avec la mesure d'origine (rc.33, même ordre de grandeur :
~183 Ko engagés → 2,8 s / 5,6 s / 11,3 s) : les latences brutes sont du
même ordre, parfois pires selon la profondeur de buffer du chemin — le
problème n'a pas disparu du transport, il a été rendu **tolérable**.

## Pourquoi la voie de contrôle n'est plus justifiée

1. **Le symptôme utilisateur est traité en amont.** Le faux positif
   « connexion perdue » venait du watchdog qui recyclait la connexion
   après ~60-70 s de congestion. La grâce flood (#612) excuse les
   timeouts de sonde pendant tout le replay annoncé
   (`replay_pending > 0`, fenêtre murale 15 min ≫ ~31 s de flood max à
   16 Ko/s), avec repli sur la croissance de `responses` pour les
   floods d'un autre type. Les deux transports exposent les compteurs
   (`ClientStats.replay_pending`/`responses` côté Tauri,
   `wsclient.ts` côté web) — la grâce est effective sur desktop et web.

2. **Le reconnect n'est plus coûteux.** C'était le second temps du
   cercle vicieux : tuer la connexion relançait un replay complet qui
   re-saturait le lien. La reprise incrémentale (#623) reprend au
   dernier seq reçu en continu, trous `skipped`/Lagged bornés — même si
   une strike finissait par tomber, le coût est marginal.

3. **Le volume est déjà réduit à la source.** Replay borné 512 Kio,
   coalescence −29 %, compression web ~10× (permessage-deflate
   négocié par défaut quand le client l'offre), compression SSH
   disponible en opt-in. À 16 Ko/s compressé, le pire replay tient en
   ~3 s — sous le timeout desktop.

4. **Un canal de contrôle ne guérit pas le vrai problème.** Il
   accélérerait `daemon_status` (et quelques RPC blanches), mais les
   RPC de travail — `send`, `events`, `session_info` — resteraient
   derrière le flood : la session serait « vue vivante » mais
   injouable. Le seul consommateur à besoin strict de latence est le
   watchdog, déjà couvert par la grâce.

5. **Coût réel.** Un second transport par type de connexion
   (unix/tcp/ws/ssh-tunnel), auth à dupliquer ou à borner par scope,
   multiplexage, cycle de vie/reconnexion à synchroniser avec la
   connexion principale, compat vieilles versions. 3-5 j estimés au
   moment de l'analyse — pour un bénéfice rendu marginal par #612/#623.

## Scénarios résiduels (acceptés)

- **Flood live non-replay** (agent qui produit durablement plus vite
  que le lien) : ni `replay_pending` ni croissance de `responses`
  pérenne → budget strict (6 sondes excusées ≈ 1 min) puis strike →
  reconnect + reprise incrémentale. C'est le comportement voulu : un
  lien incapable de suivre n'est pas « vivant », et le recyclage est
  désormais bon marché.
- **Latence `daemon_status` brute** jusqu'à ~30 s sur replay max à
  16 Ko/s non compressé : cosmétique (statuts hôte/`pending_restart`
  rafraîchis en retard), jamais bloquant — les timeouts sont excusés.
- **`acctl` et l'orchestrateur** ne passent pas par le client : ils
  parlent au démon sur leur propre connexion, isolée par construction
  (files hi/lo et writer par connexion, C8).

## Déclencheurs de réouverture

Réévaluer un canal de contrôle si l'un de ces cas se produit :

- un flood **non borné et non replay** (stream live durable > grâce
  stricte) prouve des faux positifs réels après #623 ;
- la borne du replay augmente (512 Kio → plusieurs Mio) sans
  compression SSH par défaut ;
- un besoin d'un **signal vital autre que le watchdog** émerge
  (ex. détection de mort du process démon côté client qui ne peut pas
  attendre ~30 s) ;
- les mesures montrent des timeouts de sondes hors grâce (`excused`
  plafonné à 6) en production sur des liens lents réels.

## Reproduire

```sh
cargo build --release -p agentcontrol-daemon   # ou AC_DAEMON=…/agentcontrol-daemon
python3 client/tests/control-channel-eval.py [65536 32768 16384]
```

Le script monte un démon jetable (`AGENTCONTROL_HOME` temporaire,
`auto_resume=false`), fabrique une session `s-flood` au journal ~520
Kio, bridge un proxy limitant le débit daemon→client, et journalise la
latence de chaque sonde. C'est une mesure manuelle, pas un gate CI.
