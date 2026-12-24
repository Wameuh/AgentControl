// ---------------------------------------------------------------------------
// Types miroir du protocole (+ quelques types UI transverses)
// ---------------------------------------------------------------------------

export type CmdInfo = string | { name: string; description?: string; hint?: string };

export interface SessionMeta {
  conn?: string;
  /** Connexion down → session affichée depuis le cache (grisée). */
  offline?: boolean;
  group?: string;
  id: string;
  agent: string;
  title: string;
  cwd: string;
  created_at: string;
  native_session_id?: string;
  mode?: string;
  model?: string;
  /** Provenance du modèle : "announced" (options ACP) | "catalogue"
   *  (variante hors annonce, posée via side-channel provider). */
  model_source?: string;
  /** Sid natif contre lequel le dernier override catalogue a tourné. */
  model_override_sid?: string;
  /** L'agent annonce session/load (absent = pas encore spawné). */
  supports_load?: boolean;
  available_modes: string[];
  available_commands: CmdInfo[];
  available_models: string[];
  /** Modèle advisor choisi (profils `advisor_models`) — "off" = off
   *  explicite ; absent = défaut du profil. Appliqué au spawn. */
  advisor?: string;
  /** Choix advisor déclarés par le profil — sélecteur header visible
   *  quand non vide (ex. claude-code-acp : fable/opus/sonnet). */
  advisor_models?: string[];
  config_options?: ConfigOption[];
  state: string;
  /** Dernier échec de tour (état "error") — kind : rate_limit | quota
   *  | model | auth | dead | other ; count = échecs consécutifs du
   *  même kind. `dead` = backend agent mort (#518), réparé par
   *  respawn. */
  last_error?: { message: string; kind: string; at: string; count: number; retry_at?: number | null };
  context_used?: number;
  context_size?: number;
  /** Consommation cumulée de la session dans l'unité native du
   *  provider (#520), injectée par session_info — `unit` = code
   *  devise ISO ("USD"…) ou unité provider ("ACU", "credits"…).
   *  null/absent tant qu'aucune source n'a rapporté. */
  consumption?: { amount: number; unit: string } | null;
  /** Instantané rate limit provider (rate_limit_update ACP), injecté
   *  par session_info — null/absent tant qu'aucun event agent n'en a
   *  rapporté. État de session : jauge du header, pas un message. */
  rate_limit?: RateLimitInfo | null;
  /** Politique compact effective, injectée par session_info (jamais
   *  persistée dans meta.json — absente sur les vieux démons) :
   *  `enabled` = déclencheur auto ; seuils null = règle absente ;
   *  `override` = compact.json session — un champ posé = réglé au
   *  niveau session, sinon la valeur est héritée agent/global. */
  compact?: {
    enabled: boolean;
    at_tokens?: number | null;
    at_pct?: number | null;
    /** Garde-fou de la retenue compact en secondes (défaut démon
     *  600 — #461) ; absente sur les vieux démons. */
    timeout_secs?: number;
    override?: {
      enabled?: boolean;
      at_tokens?: number | null;
      at_pct?: number | null;
      timeout_secs?: number | null;
    };
  };
  /** Session créatrice (spawn agent→agent) — affichage imbriqué sidebar. */
  spawned_by?: string;
  /** Surcharge d'organisation de l'arbre sidebar (display_parent,
   *  posée par set_session_parent) : absent/null = suivre spawned_by ;
   *  "" = détachée (racine du compartiment, spawned_by ignoré) ;
   *  id = enfant de cette session. Cosmétique — spawned_by (provenance)
   *  n'est jamais réécrit. */
  display_parent?: string | null;
  /** Provenance externe (session créée par un service via new_session
   *  `origin`) — badge « via » sidebar + marquage du prompt initial. */
  origin?: string;
  /** Détail du waiter ac-wait — présent quand state="wait" ou
   *  "wait-asleep" (#189 : âge du waiter le plus ancien, son nom, son
   *  timeout ; #222 : wait-asleep = session endormie sous waiter). */
  wait?: { secs: number; name?: string; timeout?: number };
  /** Horodatage (epoch s UTC) du dernier changement d'état persisté —
   *  absent sur les vieux démons ; l'âge « asleep depuis … » en est
   *  dérivé côté client (#383). */
  state_since?: number;
  /** Horodatage ISO du dernier event du journal — joint à la
   *  sérialisation list_sessions (jamais persisté dans meta.json) ;
   *  absent sur les vieux démons (#419, prefetch des queues). */
  last_event_ts?: string;
  /** Nombre de messages en file d'attente — joint à la sérialisation
   *  list_sessions (#524), absent = file vide ou vieux démon. La
   *  sidebar s'en sert pour composer l'état affiché (ex. compacting
   *  + file) — la gemme seule ne peut pas porter les deux signaux. */
  queue_len?: number;
  /** Vivant runtime de la session (process présent ET backend non
   *  mort — is_alive côté démon), joint à list_sessions (#545) : ni
   *  state ni last_error ne suffisent à le redéduire. Absent sur les
   *  vieux démons ; dans session_info il reste au niveau racine de la
   *  réponse, pas dans meta. */
  alive?: boolean;
  /** Révision de l'entrée de liste (#564) — empreinte du JSON servi,
   *  renvoyée au démon dans `known` de list_sessions_delta ; le
   *  client la garde dans son cache, l'UI ne s'en sert pas. Absent
   *  sur les vieux démons. */
  rev?: string;
}

/** Registre PR ↔ session du démon (prs.json) — badge sidebar. */
export interface PrEntry {
  conn?: string;
  repo: string;
  pr: number;
  session: string;
  branch?: string;
  title?: string;
  status?: string;
  note?: string;
  via?: string;
  /** Type de forge : github (défaut) | gitlab | gerrit. */
  forge?: string;
  /** Hôte web canonique (`gitlab.example.com`, `gerrit.corp:8080`). */
  host?: string;
  /** URL canonique de la référence (lien badge). */
  url?: string;
  /** `I<40 hex>` Gerrit — adressage quand `pr` vaut 0. */
  change_id?: string;
  /** Syncs consécutifs sans lecture live — au-delà de
   *  `PR_UNRESOLVED_AFTER` (3 côté proto) l'entrée est « non
   *  résoluble » : repo/hôte injoignable ou référence inexistante. */
  sync_fails?: number;
  /** Horodatages ISO du registre — tri de la section « terminées ». */
  created_at?: string;
  updated_at?: string;
  /** Review lue sur la forge au dernier sync : approved |
   *  changes_requested | requested | required. */
  review?: string;
  /** Checks CI de la tête au dernier sync : pending | success |
   *  failure. */
  ci?: string;
  /** Review de l'orchestrateur local (PRReview-*) — injecté par
   *  h_pr_list, pas persisté : running | retry | queued. */
  native_review?: string;
}

/** État runtime d'un composant (champ `status` des items ListComponents). */
export interface CompStatus {
  /** starting | running | degraded | stopped | failed — ou les états
   *  d'observation d'un `tool` : installed | absent (snake_case proto). */
  state: string;
  /** Verdict de la dernière sonde : "ok" | "fail" — absent sans sonde. */
  health?: string;
  pid?: number;
  /** Secondes depuis le (re)spawn courant — 0 sans process vivant. */
  uptime_s?: number;
  /** Respawns supervisés depuis le boot du démon. */
  restarts?: number;
  /** Code du dernier exit (128+signal si tué par signal). */
  last_exit?: number;
  /** Version sondée de l'outil managé (`version_argv`, ou `command`
   *  d'un tool) — 1re ligne ≤200 c. */
  version?: string;
  /** Seuil `min_version` déclaré (spec ou entrée catalogue homonyme). */
  version_min?: string;
  /** Version sondée sous `version_min` — badge « mise à jour requise ». */
  version_outdated?: boolean;
}

/** Item ListComponents : spec aplatie + état (`item_json` côté démon). */
export interface CompItem {
  name: string;
  /** internal | process | external | tool. */
  kind: string;
  autostart?: boolean;
  description?: string;
  /** Provenance de la spec : "internal" | "components.toml". */
  source?: string;
  /** Spec complète (command, env, healthcheck…), sérialisée telle quelle.
   *  Absente des items allégés (proto ≥ COMPONENTS) — `has_params` /
   *  `queries` la remplacent, le détail vient de `component_info`. */
  spec?: Record<string, unknown>;
  /** Vrai si la spec déclare des params éditables (proto ≥ COMPONENTS —
   *  remplace la lecture de `spec.params_schema` sur la liste). */
  has_params?: boolean;
  /** Noms des requêtes déclarées (`spec.queries` keys, proto ≥ COMPONENTS). */
  queries?: string[];
  /** Jeux de choix factorisés (proto ≥ COMPONENTS) : un param
   *  `choice_set: "csN"` de `spec.params_schema` pioche
   *  `choices`/`choice_labels` dans `choice_sets.csN` — les enums
   *  dupliqués ne sont plus répétés par param. Proto ≥ COMPONENTS_LITE :
   *  un set volumineux arrive `{external, key, total}` — les choix se
   *  résolvent à la demande via `component_choices` (#465). */
  choice_sets?: Record<
    string,
    {
      choices?: string[];
      choice_labels?: string[];
      external?: boolean;
      key?: string;
      total?: number;
    }
  >;
  status?: CompStatus;
  /** Instantané de l'orchestrateur natif — présent sur l'item
   *  `backlog-orchestrator` (status_json côté démon). `workspaces` =
   *  routing repo → cwd pour la surface « Manager » (vide si éteint). */
  orchestrator?: {
    enabled?: boolean;
    workspaces?: { repo?: string; cwd?: string }[];
    [k: string]: unknown;
  };
}

export interface ConfigOpt { value: string; name: string; description?: string }
export interface ConfigOption {
  id: string; name: string; category?: string;
  currentValue?: string; options: ConfigOpt[];
}

/** Capacités moissonnées par le démon pour un profil agent
 *  (agent_caps.json — handshakes session/new|load, config_option_update
 *  et probes refresh_agent_caps). Tout est optionnel : absent = l'agent
 *  n'a rien annoncé → saisie libre. */
export interface AgentCaps {
  updated_at?: string;
  modes?: ConfigOpt[];
  models?: ConfigOpt[];
  config_options?: ConfigOption[];
  /** Valeur courante rapportée (currentModeId / configOption "mode") —
   *  indice d'affichage, peut être périmée. */
  current_mode?: string;
  current_model?: string;
}

/** Fenêtre de rate limit unifiée (five_hour, seven_day…) — miroir
 *  proto::RateLimitWindow. */
export interface RateLimitWindow {
  name: string;
  status?: string;
  /** Fraction consommée 0..1. */
  utilization?: number;
  resets_at?: number;
}

/** Consommation cumulée d'une session (proto SessionConsumption) —
 *  `unit` = code devise ISO ou unité provider, jamais additionnée
 *  entre unités. */
export type SessionConsumption = { amount: number; unit: string };

/** Instantané rate limit provider — miroir proto::RateLimitInfo. */
export interface RateLimitInfo {
  status?: string;
  rate_limit_type?: string;
  resets_at?: number;
  windows?: RateLimitWindow[];
  is_using_overage?: boolean;
  overage_status?: string;
  overage_disabled_reason?: string;
  /** Solde overage prépayé en micro-dollars (comptes quota devin). */
  overage_balance_micros?: number;
}

export interface AcEvent {
  seq: number;
  ts: string;
  type: string;
  [k: string]: unknown;
}

export interface DirEntry { name: string; dir: boolean; size: number }

export type AgentOpt = {
  id: string;
  name: string;
  available?: boolean;
  caps?: AgentCaps;
  /** Présent quand agent_caps a dû dégrader la réponse pour tenir le
   *  budget de frame (#505) : descriptions retirées et/ou queues des
   *  catalogues modes/models/config_options dépilées — la liste
   *  affichée est un préfixe, pas l'inventaire complet. */
  caps_bounded?: boolean;
  /** Provenance du profil : builtin | config ([agents.*]) | auto (adaptateur ACP découvert sur le PATH). */
  via?: string;
  /** Commande effective (premier candidat résolu) + toutes les
   *  candidates essayées dans l'ordre (fallbacks). */
  command?: string[];
  commands?: string[][];
  /** Présent quand available === false : pourquoi indisponible —
   *  argv[0] recherchés + hint d'install. `installable` = le registre
   *  connaît une commande d'installation (install_agent_adapter, #277)
   *  → le client propose le bouton « installer ». `reason` (#528) :
   *  "cli_missing" (le CLI/outil est absent) | "adapter_missing" (CLI
   *  trouvé, adaptateur ACP absent — `detected` liste les outils
   *  repérés, `install_cmd` la commande exacte) | "command_missing"
   *  (hors registre / spec sans detect). */
  unavailable?: {
    searched?: string[];
    reason?: string;
    detected?: string[];
    hint?: string;
    installable?: boolean;
    /** Vrai quand l'install registre répare CE profil (commande
     *  canonique du spec parmi les siennes) — distinct d'`installable`
     *  qui ne dit que « le registre sait installer cet id ». Le
     *  client ne propose « installer » que sur install_fixes ;
     *  absent = vieux démon → repli sur installable. */
    install_fixes?: boolean;
    install_cmd?: string | null;
  } | null;
  /** Modèles sélectionnables hors annonce ACP du profil
   *  ([agents.<id>.extra_models] / registre auto — ex. opus de
   *  claude) : le client les fusionne à caps.models dans la vue des
   *  capacités ; au spawn ils rejoignent available_models via le
   *  handshake (session/set_model les accepte tels quels). */
  extra_models?: { value: string; label?: string }[];
  /** Santé auth sondée côté démon (item #402 — RPC auth_agent_*,
   *  cache TTL 10 min rafraîchi en tâche de fond par list_agents) :
   *  `state` = "ok" | "expired" | "unknown" (+ flag additif
   *  `wiped:true` quand les credentials ont été effacés par une race
   *  de refresh — #480 ; state reste "expired" pour les vieux
   *  clients), `checked_at` epoch s, `refresh_expires_at` = échéance
   *  du refresh-token si le driver la rapporte. null/absent = jamais
   *  sondé ou agent sans driver. */
  auth?: {
    state: string;
    checked_at?: number;
    refresh_expires_at?: number | null;
    wiped?: boolean;
  } | null;
};

/** Coût catalogue d'un modèle (RPC model_costs) : `label` compact pour
 *  le libellé d'option (« Free », « $1/$5 »), `detail` = texte brut du
 *  catalogue pour le tooltip. `name` = nom humain du catalogue
 *  (« SWE-2.1 Max ») ; les `*_per_mtok` sont les tarifs structurés
 *  USD/1M tokens (absents = classe non tarifée ou modèle Free) — base
 *  de l'estimation `/session-stats` (#556). */
export type ModelCostInfo = {
  label: string;
  detail?: string;
  name?: string;
  input_per_mtok?: number;
  cached_input_per_mtok?: number;
  output_per_mtok?: number;
  free?: boolean;
};

// Type alias (pas interface) → signature d'index implicite, assignable à
// Record<string, unknown> pour connKeyOf().
export type SavedConn = {
  kind: string;
  host?: string;
  addr?: string;
  path?: string;
  /** Jeton `daemon.token` du transport TCP direct (auth 1re ligne,
   *  B1) — saisi à la main (pas de canal SSH pour le lire) ; absent =
   *  démon pré-B1 sans exigence. Les transports SSH ne le stockent
   *  JAMAIS : il est relu sur le canal ssh à chaque connexion. */
  token?: string;
  remote_port?: number;
  args?: string[];
  port?: number;
  user?: string;
  password?: string;
  key?: string;
  native?: boolean;
  /** Empreintes `SHA256:…` de host key épinglées — persistées par
   *  l'appairage B′ ; toute connexion native du profil les impose. */
  host_keys?: string[];
  /** Opt-in compression SSH — OFF par défaut (oracle de compression
   *  type CRIME sur le dictionnaire LZ77 partagé, CVE-2026-106582) :
   *  les replays Événements NDJSON compressent ~10× sur lien lent. */
  compress?: boolean;
  /** Accent propre à la connexion (multi-instances : une couleur par
   *  démon pour identifier l'instance d'un coup d'œil). Nom d'accent
   *  ("sage" | "gold" | …) — absent = accent global des réglages. */
  color?: string;
};

export type SendMode = "normal" | "steer" | "force";

export type ConnLive = "ok" | "reconnecting" | "down";

// ---------------------------------------------------------------------------
// Composants managés (miroir proto::components — docs/components-integration.md)
// ---------------------------------------------------------------------------

export type ComponentKind = "internal" | "process" | "external" | "tool";
export type ComponentState =
  | "starting" | "running" | "degraded" | "stopped" | "failed"
  // États passifs des `tool` (proto ≥0.8) — + tolérance aux états futurs.
  | "installed" | "absent" | (string & {});

/** healthcheck sérialisé `{kind, …}` (tag interne serde). */
export type ComponentHealthcheck =
  | { kind: "none" }
  | { kind: "process" }
  | { kind: "tcp"; addr: string }
  | { kind: "http"; url: string }
  | { kind: "command"; argv: string[] };

/** Type d'un paramètre déclaré — pilote le widget du formulaire et la
 *  validation côté démon. */
export type ParamKind =
  | "string" | "path" | "int" | "duration" | "bool" | "enum" | "list" | "json";

/** Paramètre de config déclaré (catalogue → spec.params_schema) : la
 *  seule surface éditable d'un composant managé — la spec interne
 *  (command/restart/healthcheck) reste propriété du catalogue. */
export interface ParamSpec {
  key: string;
  label: string;
  description?: string | null;
  required: boolean;
  kind: ParamKind;
  /** Forme chaîne — castée selon kind. */
  default?: string | null;
  secret?: boolean;
  /** Regex (string/path). */
  validation?: string | null;
  /** Valeurs autorisées (enum). */
  choices?: string[];
  /** Libellés d'affichage parallèles à `choices` (même index) —
   *  absent/vide = afficher les valeurs brutes. */
  choice_labels?: string[];
  /** Enum « ouverte » : `choices` est indicative (annoncée par
   *  l'agent) — une valeur hors liste reste enregistrable, le client
   *  la signale « (?) » au lieu de bloquer. */
  open_enum?: boolean;
  /** Section d'affichage du formulaire — les params d'un même groupe
   *  sont rendus sous un titre (ex. orchestrateur : workers /
   *  pipeline / pr_reviews / general). Absent = flux continu. */
  group?: string | null;
  /** Référence vers `choice_sets[id]` de l'item RPC (proto ≥
   *  COMPONENTS) — factorisation des enums dupliqués ; le client
   *  réinjecte choices/choice_labels avant usage. */
  choice_set?: string | null;
}

/** Spec [[components]] de components.toml — lue et écrite telle quelle. */
export interface ComponentSpec {
  name: string;
  kind: ComponentKind;
  command: string[];
  /** Sonde de version de l'outil managé (process/external ; remplace
   *  `command` pour un tool) — déclarée par le catalogue ou à la main. */
  version_argv?: string[] | null;
  /** Version minimale exigée de l'outil managé → badge « obsolète ». */
  min_version?: string | null;
  env: Record<string, string>;
  cwd: string | null;
  autostart: boolean;
  restart: "always" | "on-failure" | "never";
  restart_sec: number;
  healthcheck: ComponentHealthcheck;
  description: string | null;
  /** Entrée catalogue d'origine — non nul = composant managé par
   *  catalogue : l'édition utilisateur se borne aux `params`. */
  catalog?: string | null;
  /** Paramètres éditables déclarés (schéma copié à l'install). */
  params_schema?: ParamSpec[];
  /** Valeurs effectives des params — `secret` masqués (« •••••• »). */
  params?: Record<string, string>;
  /** Cible de rendu de la config managée (fichier possédé démon). */
  render?: { path: string; template: string } | null;
  /** Requêtes de données déclarées (`component_query` → argv). */
  queries?: Record<string, string[]>;
  /** Vue plugin (option B) : dossier d'assets servi sous
   *  `/plugin/<name>/` — iframe sandboxée + bridge postMessage. */
  view_dir?: string | null;
}

export interface ComponentStatus {
  state: ComponentState;
  /** "ok" | "fail" | "outdated" — « outdated » = outil sous
   *  `version_min` (actionnable : mettre à jour l'outil). */
  health?: string;
  pid?: number;
  uptime_s?: number;
  restarts?: number;
  last_exit?: number;
  /** Version sondée de l'outil managé (≤200 c). */
  version?: string;
  /** Seuil `min_version` déclaré (spec ou entrée catalogue homonyme). */
  version_min?: string;
  /** Version sondée sous `version_min` — badge « mise à jour requise ». */
  version_outdated?: boolean;
  /** Params required sans valeur — « configuration requise » :
   *  spawn bloqué tant que la liste n'est pas vide. */
  config_required?: string[];
}

/** Item ListComponents / ComponentInfo : spec + état runtime. `source`
 *  = "internal" (déclaré en code, non éditable) | "components.toml".
 *  `catalog` = le nom est couvert par une entrée du catalogue →
 *  édition bornée aux params déclarés, spec interne scellée. */
export interface ComponentItem {
  name: string;
  kind: ComponentKind;
  autostart: boolean;
  description?: string | null;
  source?: string;
  catalog?: boolean;
  /** Spec complète — absente des items `list_components` allégés
   *  (proto ≥ COMPONENTS) : `has_params`/`queries` la remplacent et
   *  `component_info` la fournit à la demande. */
  spec?: ComponentSpec;
  /** Proto ≥ COMPONENTS : la spec déclare des params éditables. */
  has_params?: boolean;
  /** Proto ≥ COMPONENTS : noms des requêtes déclarées. */
  queries?: string[];
  /** Proto ≥ COMPONENTS : jeux de choix factorisés — voir CompItem.
   *  Proto ≥ COMPONENTS_LITE : sets volumineux en `{external, key}`. */
  choice_sets?: Record<
    string,
    {
      choices?: string[];
      choice_labels?: string[];
      external?: boolean;
      key?: string;
      total?: number;
    }
  >;
  status: ComponentStatus;
  /** Proto ≥ COMPONENTS_LITE : la fiche a été dégradée par la borne
   *  de frame (#465) — spec possiblement tronquée, ne pas la
   *  ré-upserter (édition refusée côté client/acctl). */
  bounded_degraded?: boolean;
  /** Vue plugin effective (spec.view_dir ou convention
   *  components/<name>/web/ côté démon) — bouton « ouvrir la vue ». */
  view?: boolean;
}

/** Entrée du catalogue embarqué (ComponentCatalog) : métadonnées +
 *  detection installed/version + sondes upstream. */
export interface CatalogEntry {
  name: string;
  description: string;
  repo?: string | null;
  homepage?: string | null;
  suggested_spec: ComponentSpec;
  /** Paramètres éditables déclarés — collectés au dialogue d'install. */
  params?: ParamSpec[];
  installed: boolean;
  version?: string | null;
  latest_version?: string | null;
  latest_notes?: string | null;
}
