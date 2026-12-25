# Budget de frame protocole — inventaire des RPC (#429, #465)

`proto::MAX_FRAME_BYTES` = 64 Kio (`crates/proto/src/lib.rs`). Toute
réponse NDJSON/WS plus grosse est soit bornée à la source, soit
remplacée par une erreur explicite pour les clients déclarant
`ClientIdentity.proto >= CLIENT_PROTO_FRAME_CAP` (plafond legacy 8 Mio
en dessous — fenêtre de versions mixtes, #421).

Ce document énumère **toutes** les variantes `ReqKind` et leur statut
de borne. Règle pour les futures RPC : une réponse non bornée par
construction DOIT être paginée ou élidée — ne jamais reproduire la
course de taupe #302/#367/#415/#421/#429.

## Mécanismes de borne

- **Cap générique** (`server/mod.rs`) : filet pour tout le reste —
  frame > cap → `response too large` borné, jamais de frame géante.
- **Pages en octets** : `list_sessions_page` (~44 Kio/page),
  `pr_list_page` (~48 Kio/page), `component_logs`, `component_query`,
  `get_blob`/`download_path`/`read_file` (tranches), `daemon_log_tail`
  (24 Kio), `events`/`search_events` (page + budget ~40 Kio de
  matches), `session_catalogs`.
- **Élision proto-gated** : `session_info`/`list_sessions_page` sans
  catalogues (proto ≥ `CLIENT_PROTO_CATALOGS`), `list_components`
  sans `spec` + `component_info` à `choice_sets` dédupliqués, forme
  legacy complète en dessous (proto ≥ `CLIENT_PROTO_COMPONENTS` = 3) ;
  proto ≥ `CLIENT_PROTO_COMPONENTS_LITE` (4) : `component_info` borne
  par construction (sets externalisés `component_choices`, marqueur
  `bounded_degraded` si tronqué), `model_catalog`/`component_choices`
  paginés, `events` borne chaque event (~32 Kio, diff >8 Kio → blob,
  plus gros champ texte >¼ budget → blob `ev{seq}-<champ>-<sha1>.txt`
  content-adressé + marqueur `externalized`, #512) ;
  proto ≥ `CLIENT_PROTO_AGENT_CAPS` (5) : `list_agents` sans `caps`
  (détail via `agent_caps`), et pour proto ≥ FRAME_CAP < 5 une liste
  trop grosse est dégradée en retirant `caps` (#505).
- **Troncatures internes** : `queue_snapshot_full` (40 Kio total
  **partagés** entre `queue` et `steer_pending` / 8 Kio par entrée,
  budgets en octets SÉRISÉS via `jsonutil` — l'échappement JSON gonfle
  jusqu'à ~6× ; steers en vol d'abord — rares et transitoires — puis
  la file avec le reste, toujours préfixe index-aligné — deux budgets
  séparés laissaient les réponses dépasser le cap, #469 review),
  `first_post` et `read_file` (40 Kio
  sérialisés), `queue_get` (pages ~32 Kio sérialisés pour relire un
  texte de file intégralement), `list_native_sessions` (44 Kio),
  `find_files`/`list_dir` (~44 Kio + `truncated`), `backlog_metrics`
  (série décimée ~40 Kio, agrégats sur la série complète).
- **Garde explicite** : `list_sessions`/`pr_list` historiques →
  erreur `… too large — use <variante>_page` pour proto ≥ FRAME_CAP.

## Inventaire par RPC

| RPC | Borne |
|---|---|
| `auth`, `auth_agent_*` | Requêtes/réponses courtes par construction (inputs ≤ 8 Kio) |
| `new_session`, `attach_session`, `resume_session`, `fork_session`, `clear_session`, `sleep_session`, `rename_session`, `set_session_group`, `set_session_parent`, `delete_session`, `kill_session`, `session_set_steps`, `session_set_cwd`, `session_notice`, `set_mode`, `set_model`, `set_advisor`, `set_config_option`, `respond`, `peer_send`, `peer_spawn`, `cancel`, `subscribe` | Accusés courts `{session}` / échos — bornés par construction |
| `list_sessions` | Garde proto-aware : dégradé scalaires puis erreur « use list_sessions_page » (#429) |
| `list_sessions_page` | Page bornée en octets (#415/#367) + entrées sans catalogues (proto ≥ 2) + `rev` par entrée (#564) |
| `list_sessions_delta` | Diff borné en octets (~44 Kio, `removed`+`sessions` partagent le budget, `more` → rounds client) (#564) |
| `list_native_sessions` | `bound_native_list` : troncature du plus grand tableau sous ~44 Kio (#429) |
| `session_info` | Catalogues élidés proto ≥ 2 + `bound_catalogs` (#421) |
| `session_catalogs` | `bound_catalogs` (#421) + `if_version` → `unchanged` sur empreinte du contenu (#551) |
| `events` | Page bornée `bound_events_page` (#415) + borne individuelle ~32 Kio par event pour proto ≥ 4 (#465) : diff >8 Kio externalisé en blob `ev{seq}-{call}-{sha1}.diff` à la lecture (`write_blob_once` atomique), puis (#512) le plus gros champ texte (`text`/`message`/`detail`/`input`/`title`/`answer`) >¼ budget externalisé en `ev{seq}-<champ>-<sha1>.txt` content-adressé (collision impossible entre cycles de journal — #512 revue) — l'event garde un extrait ≤8 Kio et porte `externalized:{blob,field,size}`, le client relit l'intégral via `get_blob` ; snapshots d'état non bornés `commands_available`/`config_options` → sysline compacte `commands_snapshot`/`config_snapshot` (#523, `params.model` borné 256 car.) ; filet `fit_json_budget`, dernier recours event marqueur `error` — un journal historique à diff inline >100 Kio ou un `user_message` de 500 ko reste sous le cap. Le push `subscribe` passe par le même `cap_event` (~56 Kio) : `event_omitted` n'est plus qu'un dernier recours. Proto < 4 : formes historiques (plafond legacy 8 Mio) |
| `search_events` | `limit` clampé ≤200 + budget ~40 Kio de matches, curseur `next_before` (#429) |
| `first_post` | Texte cappé 40 Kio sérialisés (#429) |
| `pin/unpin/list_pinned` | `PINS_MAX` borné |
| `queue_list/edit/drop/promote/steer/clear`, `send`, `session_info` | `queue_snapshot_full` ≤ 40 Kio total **partagé** `queue`+`steer_pending` / 8 Kio par entrée (sérialisé) + `queue_trunc` par entrée ; les textes tronqués se relisent intégraux via `queue_get` avant édition/copier |
| `queue_get` | Pages ~32 Kio sérialisés (`next_offset`) — texte de file intégral (#429) |
| `read_file`, `write_file`, `download_path`, `get_blob` | Tranches offset/limit (`DL_CHUNK`/`BLOB_CHUNK`/`WRITE_CAP` 16 Mio), texte sans limit cappé 24 Kio brut puis 40 Kio sérialisés |
| `list_dir`, `find_files` | ~44 Kio sérialisés + `truncated` (#415) |
| `delete_path`, `create_path`, `watch_dir`, `unwatch_dir` | Accusés courts |
| `list_agents` | `caps` par profil sorti de la liste : absent proto ≥ 5 (`agent_caps` à la demande) ; pour proto ≥ FRAME_CAP < 5, conservé si la frame tient sous ~60 Kio sinon retiré (saisie libre — plus d'erreur sèche, #505) ; legacy complet (plafond 8 Mio) |
| `agent_caps` | `{agent, caps}` d'UN profil borné par dégradations successives (#505 revue) : descriptions retirées → entrées des plus gros tableaux `modes`/`models`/`config_options` dépilées → `fit_json_budget` en dernier recours, `caps` null au plancher — marqueur `caps_bounded`, jamais de frame > cap |
| `model_costs` | Paginé `offset`/`limit` + budget ~44 Kio/page (proto ≥ 3) ; forme legacy complète sinon (plafond 8 Mio) (#429) |
| `model_catalog` | Paginé `offset`/`limit` → `next_offset`/`total`, budget ~44 Kio/page mesuré en octets sérialisés (proto ≥ 4, #465) ; entrée unique > budget → value/label tronqués ; forme legacy complète sinon (plafond 8 Mio) |
| `refresh_agent_caps` | `{agent, caps, sessions}` — même borne `bound_agent_caps` qu'`agent_caps` (caps non borné à la source, #505 revue) : `caps_bounded` si dégradé |
| `install_agent_adapter`, `update_daemon`, `rollback_daemon`, `token_rotate`, `daemon_log_tail`, `forge_list`, `pr_sync`, `pr_track`, `pr_untrack` | Accusés/statuts courts (log_tail cappé 24 Kio) |
| `daemon_status` | Borné par construction (#567) : `conns` = `{total, omitted, entries}` — ≤ 32 entrées ET ~24 Kio sérialisés mesurés sur la forme réelle, tri par backlog décroissant ; compteurs par connexion uniquement (pas de contenu) |
| `pr_list` | Garde proto-aware : erreur « use pr_list_page » (#429) |
| `pr_list_page` | Page bornée en octets (#367) |
| `list_components` | Items allégés sans `spec` (`has_params`/`queries`) proto ≥ 3 — plus de params_schema dans la liste (#429) |
| `component_info` | Borne par construction proto ≥ 4 (#465) : tous les enums factorisés, `choice_sets` >4 Kio → `{external,key,total}` résolus via `component_choices` (paginé), `fit_json_budget` ~44 Kio avec replis (sets tous externes → `spec` retiré → forme minimale) ; toute troncature pose `bounded_degraded` — acctl/UI refusent alors le round-trip d'édition. Proto 3 : `choice_sets` dédupliqués ; legacy : spec complète (plafond 8 Mio) |
| `component_start/stop/restart`, `component_remove`, `component_set_params`, `plugin_view_token` | Accusés courts |
| `component_logs`, `component_query` | Sortie paginée bornée sous le cap (#415) |
| `component_upsert`, `component_install` | Accusés courts |
| `component_catalog` | Entrées catalogue embarquées — borné par le catalogue livré (~30 entrées) |
| `orchestrator_set`, `orchestrator_config`, `manager_spawn`, `restart_daemon`, `review_queue_request`, `review_queue_status`, `review_queue_config`, `review_queue_reap`, `review_report`, `pr_review_request` | Accusés/statuts courts |
| `backlog_metrics` | Série décimée ~40 Kio (`bound_samples`), agrégats calculés avant décimation (#429) |
| `term_open/input/resize/close` | Requêtes courtes ; la sortie terminale passe par les Push (marqueur de troncature `send_push`) |

## Vérifications

- `server::tests::components_lean_list_and_choice_sets` — liste lean
  bornée + `choice_sets` + formes legacy (frame > cap → erreur
  explicite pour proto < 3).
- `costs::tests::page_costs_pagine_sous_le_cap` — chaque page
  `model_costs` < cap, énumération complète sans trou.
- `server::metrics::tests::bound_samples_tient_le_budget` — série
  décimée sous ~45 Kio, bornes conservées.
- `components::tests::choice_sets_factorisent_les_enums_dupliques` —
  dédup ≥2 params, enums uniques intacts.
- Tests frame cap existants : `frame_cap_legacy_vs_proto_client`,
  `pr_list_page_pagination_and_version`,
  `session_catalogs_split_and_slim_lists`.
- `server::tests::events_giant_inline_diff_bounded` — journal
  fixture avec `diff` inline >100 Kio : externalisé en blob,
  `get_blob` ressert l'intégral, frame `events` < cap (#465).
- `server::tests::component_info_lite_bounded_and_choices_paged` —
  fiche multi-énum gros : `component_info` < cap, sets externalisés
  résolus via `component_choices` paginé (#465).
- `server::tests::model_catalog_paginated` — catalogue 1000+
  entrées : énumération complète par pages < cap (#465).
- `catalogue::tests::page_catalog_*` — entrée unique > budget et
  entrée massivement échappée restent bornées (#465 revue).
- `components::tests::bound_component_item_*` / `externalize_sets_*`
  / `page_str_lists_*` — marqueur `bounded_degraded`, `total`
  préservé, forme terminale minimale, entrée géante bornée (#465).
- `journal::tests::write_blob_once_concurrent_idempotent` —
  externalisation concurrente : pas de doublon ni de partiel (#465).
- `server::tests::conn_stats_snapshot_borne` — `daemon_status` reste
  sous `MAX_FRAME_BYTES` avec 300 connexions factices ; `conns`
  borné à 32 entrées / ~24 Kio (#567).
- `server::tests::list_agents_caps_split_and_degrade` — `caps` hors
  liste proto ≥ 5 + `agent_caps` par profil, dégradé sans caps pour
  proto ≥ FRAME_CAP < 5 quand la frame déborde, forme complète legacy
  (#505).
