# Budget de frame protocole — inventaire des RPC (#429)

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
  legacy complète en dessous (proto ≥ `CLIENT_PROTO_COMPONENTS` = 3).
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
| `new_session`, `attach_session`, `resume_session`, `fork_session`, `clear_session`, `sleep_session`, `rename_session`, `set_session_group`, `delete_session`, `kill_session`, `session_set_steps`, `session_set_cwd`, `set_mode`, `set_model`, `set_advisor`, `set_config_option`, `respond`, `send`, `peer_send`, `peer_spawn`, `cancel`, `subscribe` | Accusés courts `{session}` / échos — bornés par construction |
| `list_sessions` | Garde proto-aware : dégradé scalaires puis erreur « use list_sessions_page » (#429) |
| `list_sessions_page` | Page bornée en octets (#415/#367) + entrées sans catalogues (proto ≥ 2) |
| `list_native_sessions` | `bound_native_list` : troncature du plus grand tableau sous ~44 Kio (#429) |
| `session_info` | Catalogues élidés proto ≥ 2 + `bound_catalogs` (#421) |
| `session_catalogs` | `bound_catalogs` (#421) |
| `events` | Page bornée `bound_events_page` (#415) |
| `search_events` | `limit` clampé ≤200 + budget ~40 Kio de matches, curseur `next_before` (#429) |
| `first_post` | Texte cappé 40 Kio sérialisés (#429) |
| `pin/unpin/list_pinned` | `PINS_MAX` borné |
| `queue_list/edit/drop/promote/steer/clear`, `send`, `session_info` | `queue_snapshot_full` ≤ 40 Kio total **partagé** `queue`+`steer_pending` / 8 Kio par entrée (sérialisé) + `queue_trunc` par entrée ; les textes tronqués se relisent intégraux via `queue_get` avant édition/copier |
| `queue_get` | Pages ~32 Kio sérialisés (`next_offset`) — texte de file intégral (#429) |
| `read_file`, `write_file`, `download_path`, `get_blob` | Tranches offset/limit (`DL_CHUNK`/`BLOB_CHUNK`/`WRITE_CAP` 16 Mio), texte sans limit cappé 24 Kio brut puis 40 Kio sérialisés |
| `list_dir`, `find_files` | ~44 Kio sérialisés + `truncated` (#415) |
| `delete_path`, `create_path`, `watch_dir`, `unwatch_dir` | Accusés courts |
| `list_agents` | Profils de config — petit par construction |
| `model_costs` | Paginé `offset`/`limit` + budget ~44 Kio/page (proto ≥ 3) ; forme legacy complète sinon (plafond 8 Mio) (#429) |
| `model_catalog` | `{value,label}` courts (~40-50 o/entrée — 1000 modèles ≈ 50 Kio) ; catalogue provider théoriquement non borné → le cap générique reste le filet |
| `refresh_agent_caps`, `install_agent_adapter`, `update_daemon`, `rollback_daemon`, `token_rotate`, `daemon_status`, `daemon_log_tail`, `forge_list`, `pr_sync`, `pr_track`, `pr_untrack` | Accusés/statuts courts (log_tail cappé 24 Kio) |
| `pr_list` | Garde proto-aware : erreur « use pr_list_page » (#429) |
| `pr_list_page` | Page bornée en octets (#367) |
| `list_components` | Items allégés sans `spec` (`has_params`/`queries`) proto ≥ 3 — plus de params_schema dans la liste (#429) |
| `component_info` | `choice_sets` dédupliqués proto ≥ 3 ; spec complète sinon — un seul composant, ~50-100 Kio max mesuré, cap générique en filet |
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
