//! Types partagés : journal d'événements + protocole client <-> daemon.
//! Tout est en JSON Lines (un objet JSON par ligne) sur socket Unix ou TCP.

mod components;
pub mod pagination;
pub mod release_verify;
pub use components::*;

use serde::{Deserialize, Serialize};

/// Erreur renvoyée par le démon quand une connexion TCP présente un
/// jeton absent/invalide — ou une 1re ligne qui n'est pas `auth`.
/// Chaîne fixe partagée client↔démon (le client la reconnaît pour
/// relire le jeton et retenter, cf. client-core::auth_handshake).
pub const ERR_AUTH_REQUIRED: &str = "auth-required";

// ---------------------------------------------------------------------------
// Journal events
// ---------------------------------------------------------------------------

/// Un événement journalisé. `seq` est strictement croissant par session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: String, // ISO-8601
    /// Charge textuelle externalisée en blob (#512) : présent quand la
    /// forme sérialisée de l'event dépassait le budget de frame — le
    /// champ `field` ne porte alors qu'un extrait et le contenu intégral
    /// se relit par tranches via `get_blob`. Posé à la SERVE (page
    /// `events`, push live) : le journal garde le texte intégral —
    /// l'externalisation est lazy, comme les vieux diffs (#465), ce
    /// qui couvre aussi les journaux d'avant le correctif. Additif :
    /// absent des événements jamais bornés, ignoré par les vieux
    /// clients (qui voient l'extrait — déjà mieux que l'omission).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub externalized: Option<EventExternalized>,
    #[serde(flatten)]
    pub kind: EventKind,
}

/// Marqueur d'externalisation d'un event — voir `Event::externalized`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventExternalized {
    /// Chemin relatif du blob (sessions/<id>/blobs/<nom>).
    pub blob: String,
    /// Champ du kind remplacé par l'extrait ("text", "message", "input"…).
    pub field: String,
    /// Taille totale du contenu d'origine en octets.
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    UserMessage {
        text: String,
        /// Envoyé en injection mid-turn (steer) — badge côté client.
        #[serde(default)]
        steer: bool,
        /// Provenance service du message (prompt initial d'une session
        /// créée via `origin`) — le client le badge « via X » au lieu de
        /// le présenter comme une saisie humaine. Absent des journaux
        /// ordinaires (jamais sérialisé quand None).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        /// Prompt de spawn d'une session service (journalisé à la
        /// création avec `origin`) — boilerplate de mission, pas un
        /// « post » utile : `first_post` le saute pour servir le premier
        /// vrai message. `false` partout ailleurs ; absent des journaux
        /// antérieurs (dégradation douce : repli détection `origin`).
        #[serde(default)]
        spawn_prompt: bool,
    },
    AgentText {
        text: String,
    },
    AgentThought {
        text: String,
    },
    /// Début ou mise à jour d'un tool call. Les grosses sorties vont en blob.
    ToolCall {
        call_id: String,
        title: String,
        #[serde(default)]
        kind: String, // exec, edit, read, search, think, other
        status: ToolStatus,
        /// Chemin relatif du blob (sessions/<id>/blobs/<blob>) si externalisé
        #[serde(skip_serializing_if = "Option::is_none")]
        blob: Option<String>,
        /// Extrait inline (tête) si pas de blob ou aperçu
        #[serde(skip_serializing_if = "Option::is_none")]
        excerpt: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        /// Blob du diff complet quand `diff` ne porte qu'un extrait
        /// (diff > MAX_INLINE externalisé — un Write/Edit de gros
        /// fichier ne doit pas produire de ligne NDJSON géante, #302).
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_blob: Option<String>,
        /// Taille totale du diff en octets quand il est externalisé.
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_size: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        locations: Option<Vec<String>>,
        /// Paramètres d'appel formatés (`rawInput` ACP : commande exec,
        /// chemins read/edit…) — affichés dans le bloc déplié, avant la
        /// sortie. Champ additif : les anciens journaux n'en ont pas.
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<String>,
    },
    /// Mise à jour de statut/contenu d'un tool call existant.
    ToolCallUpdate {
        call_id: String,
        status: ToolStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        excerpt: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        blob: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        /// Blob du diff complet quand `diff` ne porte qu'un extrait —
        /// même politique d'externalisation que ToolCall (#302).
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_blob: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_size: Option<u64>,
    },
    /// L'agent demande la permission d'exécuter quelque chose.
    PermissionRequest {
        request_id: String,
        title: String,
        /// Type d'action demandée (toolCall.kind : execute, edit, …)
        #[serde(default)]
        kind: String,
        /// toolCallId ACP — relie la demande au tool call affiché
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// Détail de la demande (commande, chemins, input brut…) : le
        /// "pourquoi" de la permission.
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default)]
        options: Vec<PermOption>,
    },
    PermissionResolved {
        request_id: String,
        /// "selected:<option_id>" | "cancelled" | "timeout"
        outcome: String,
    },
    /// Question ouverte de l'agent (elicitation ACP, ask_user_question…).
    QuestionRequest {
        request_id: String,
        message: String,
        /// Schéma JSON des champs attendus (transmis tel quel)
        #[serde(skip_serializing_if = "Option::is_none")]
        schema: Option<serde_json::Value>,
    },
    QuestionResolved {
        request_id: String,
        answer: serde_json::Value,
    },
    ModeChanged {
        mode: String,
    },
    CommandsAvailable {
        commands: Vec<CmdInfo>,
    },
    /// Options de configuration dynamiques (mode, model, …) — update ACP.
    ConfigOptions {
        options: Vec<ConfigOption>,
    },
    /// Jauge de contexte rapportée par l'agent (usage_update ACP) :
    /// `used`/`size` en tokens, coût cumulé éventuel.
    UsageUpdate {
        used: u64,
        size: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        currency: Option<String>,
    },
    /// Consommation cumulée de la session dans l'unité native du
    /// provider (#520) — normalisée par le démon depuis le `cost` du
    /// usage_update (claude USD…) ou une sonde provider hors flux
    /// (devin → sessions.db ACU/credits). État de session comme
    /// `rate_limit` : émis au changement significatif, relu par
    /// session_info (`consumption`) — pastille du header client.
    /// `None` = reset du cycle (/clear, rebind, « resume --fresh »,
    /// fallback session/load→new) — le client masque la pastille.
    ConsumptionUpdate {
        consumption: Option<SessionConsumption>,
    },
    /// Étapes de la tâche publiées par l'agent (session_set_steps) :
    /// remplacement complet de la liste — l'event porte l'état entier
    /// pour que le client reconstruise sans replay. Persistée dans
    /// steps.json (sidecar) et relue par session_info (`steps`).
    Steps {
        steps: Vec<SessionStep>,
    },
    /// Instantané rate limit du provider (rate_limit_update ACP,
    /// ex. claude `rate_limit_event`) : état de session, pas un
    /// message — le client l'affiche en indicateur de header et le
    /// fil ne voit qu'une sysline i18n aux transitions significatives.
    /// Le démon n'émet que sur changement significatif (statut,
    /// fenêtre de reset, palier d'utilisation) ; l'état complet est
    /// aussi relu par session_info (`rate_limit`).
    RateLimit {
        info: RateLimitInfo,
    },
    /// La file de prompts a muté : enqueue, pop de livraison,
    /// ré-enfilement sur échec, edit/drop/promote/clear, steer.
    /// Signal léger SANS payload — le client recharge la file via
    /// `queue_list`. Les transitions d'état ne suffisent pas : un pop
    /// suivi d'un nouveau tour peut ne produire aucun status_changed
    /// visible → le bandeau de file restait affiché pendant la
    /// livraison (#403). Journalisé (rejoué au subscribe → resync
    /// gratuit à la reconnexion) ; l'heuristique sysline côté client
    /// reste en repli pour les vieux démons.
    QueueChanged {},
    /// État du run : idle | working | waiting_input | dead
    StatusChanged {
        state: String,
    },
    Error {
        message: String,
    },
    /// Info système ("session resumed", "agent respawned", …)
    System {
        /// Phrase de repli lisible — affichée par les anciens clients,
        /// indexée par la recherche du journal, relayée par le MCP.
        text: String,
        /// Code i18n stable + paramètres JSON : le client connaît la
        /// langue de l'utilisateur et rédige la phrase lui-même
        /// (`sys_<code>` dans ses dictionnaires). Absent = sysline
        /// historique/texte libre (notice ACP…) — le client affiche
        /// `text` tel quel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
    },
    /// Message agent→agent. Côté ÉMETTEUR journalisé à l'envoi ; côté
    /// CIBLE à la remise effective seulement (#472 — une entrée encore
    /// en file/éditable n'apparaît pas dans la discussion). L'UI déduit
    /// la direction (from_session == session courante → sortant).
    PeerMessage {
        from_session: String,
        from_title: String,
        to_session: String,
        to_title: String,
        text: String,
        /// Marque d'ENVOI (epoch s, fractions) figée à la prise en
        /// charge du message : la cible la recopie dans l'event
        /// journalisé à la remise différée, ce qui permet à
        /// l'orchestrateur de distinguer un message du round courant
        /// d'un reliquat du round précédent coincé en file. Absente =
        /// event historique (époque « journalisé à l'envoi ») ou
        /// émission côté émetteur.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_at: Option<f64>,
    },
    /// Le journal a été vidé (/clear, /new, rebind vers une autre
    /// session native) : les seqs repartent à 1. Jamais journalisé —
    /// émis dans la numérotation de l'ANCIEN journal (dernier+1) juste
    /// avant le reset pour passer le filtre `seq > last` des abonnés,
    /// qui doivent jeter leur état affiché et repartir de 0.
    SessionCleared {},
    /// La session a été supprimée (autre client ou janitor) — event
    /// terminal, jamais journalisé : poussé sur le flux juste avant
    /// fermeture pour prévenir les clients abonnés.
    SessionDeleted {},
    /// Fin d'un session/load « refill » (skip_replay=false — fork,
    /// rebind : le journal est reconstruit depuis
    /// l'historique rejoué). Les events rejoués ont été journalisés
    /// mais volontairement PAS broadcastés un par un (#300) — ce
    /// marqueur terminal dit aux clients abonnés de recharger la
    /// queue du journal plutôt que le DOM n'a vu que les syslines
    /// de progression. Journalisé (seq stable, visible dans le
    /// paging) ; `events` = updates session/update vues pendant le
    /// load.
    HistoryReplayed {
        events: u64,
    },
}

impl EventKind {
    /// Sysline traduisible : `code` stable (clé `sys_<code>` côté
    /// client) + `params` pour l'interpolation. `text` reste la phrase
    /// de repli anglaise — journal lisible, anciens clients, MCP.
    pub fn sys(code: &str, params: serde_json::Value, text: impl Into<String>) -> Self {
        Self::System {
            text: text.into(),
            code: Some(code.to_string()),
            params: Some(params),
        }
    }

    /// Tag serde "type" — sans resérialiser l'event entier (recherche).
    pub fn type_tag(&self) -> &'static str {
        match self {
            Self::UserMessage { .. } => "user_message",
            Self::AgentText { .. } => "agent_text",
            Self::AgentThought { .. } => "agent_thought",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolCallUpdate { .. } => "tool_call_update",
            Self::PermissionRequest { .. } => "permission_request",
            Self::PermissionResolved { .. } => "permission_resolved",
            Self::QuestionRequest { .. } => "question_request",
            Self::QuestionResolved { .. } => "question_resolved",
            Self::ModeChanged { .. } => "mode_changed",
            Self::CommandsAvailable { .. } => "commands_available",
            Self::ConfigOptions { .. } => "config_options",
            Self::UsageUpdate { .. } => "usage_update",
            Self::ConsumptionUpdate { .. } => "consumption_update",
            Self::Steps { .. } => "steps",
            Self::RateLimit { .. } => "rate_limit",
            Self::QueueChanged {} => "queue_changed",
            Self::StatusChanged { .. } => "status_changed",
            Self::Error { .. } => "error",
            Self::System { .. } => "system",
            Self::PeerMessage { .. } => "peer_message",
            Self::SessionCleared {} => "session_cleared",
            Self::SessionDeleted {} => "session_deleted",
            Self::HistoryReplayed { .. } => "history_replayed",
        }
    }

    /// Texte indexable de l'event (champs porteurs de contenu lisible),
    /// utilisé par la recherche plein-texte du journal (SearchEvents).
    /// Les événements purement techniques (usage, config, état, mode,
    /// permission résolue, suppression) renvoient "" et sont ignorés du
    /// scan — chercher « working » ou « approved » dans ces métadonnées
    /// noierait les résultats de bruit.
    pub fn searchable_text(&self) -> String {
        fn joined<'a>(parts: impl IntoIterator<Item = Option<&'a str>>) -> String {
            parts.into_iter().flatten().collect::<Vec<_>>().join("\n")
        }
        match self {
            Self::UserMessage { text, .. }
            | Self::AgentText { text }
            | Self::AgentThought { text }
            | Self::System { text, .. }
            | Self::Error { message: text }
            | Self::QuestionRequest { message: text, .. } => text.clone(),
            Self::PeerMessage {
                from_title,
                to_title,
                text,
                ..
            } => joined(
                [Some(from_title), Some(to_title), Some(text)].map(|o| o.map(String::as_str)),
            ),
            Self::ToolCall {
                title,
                kind,
                excerpt,
                diff,
                locations,
                input,
                ..
            } => joined(
                [
                    Some(kind.as_str()),
                    Some(title.as_str()),
                    input.as_deref(),
                    excerpt.as_deref(),
                    diff.as_deref(),
                ]
                .into_iter()
                .chain(locations.iter().flatten().map(|l| Some(l.as_str()))),
            ),
            Self::ToolCallUpdate { excerpt, diff, .. } => {
                joined([excerpt.as_deref(), diff.as_deref()])
            }
            Self::PermissionRequest {
                title,
                kind,
                detail,
                options,
                ..
            } => joined(
                [Some(title.as_str()), Some(kind.as_str()), detail.as_deref()]
                    .into_iter()
                    .chain(options.iter().map(|o| Some(o.name.as_str()))),
            ),
            Self::QuestionResolved { answer, .. } => match answer {
                serde_json::Value::String(s) => s.clone(),
                v => v.to_string(),
            },
            Self::CommandsAvailable { commands } => commands
                .iter()
                .map(|c| format!("{} {}", c.name(), c.description()))
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Steps { steps } => steps
                .iter()
                .map(|s| format!("{} {}", s.status.as_str(), s.name))
                .collect::<Vec<_>>()
                .join("\n"),
            Self::ConfigOptions { .. }
            | Self::UsageUpdate { .. }
            | Self::ConsumptionUpdate { .. }
            | Self::RateLimit { .. }
            | Self::QueueChanged {}
            | Self::ModeChanged { .. }
            | Self::StatusChanged { .. }
            | Self::PermissionResolved { .. }
            | Self::SessionCleared {}
            | Self::SessionDeleted {}
            | Self::HistoryReplayed { .. } => String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    Running,
    Done,
    Failed,
}

/// Commande slash annoncée par l'agent (ACP availableCommands).
/// Désérialise depuis "/name" (ancien format) ou {name, description, input:{hint}}.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CmdInfo {
    Name(String),
    Full {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        hint: String,
    },
}

impl CmdInfo {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(s) => s.trim_start_matches('/'),
            Self::Full { name, .. } => name.trim_start_matches('/'),
        }
    }
    pub fn description(&self) -> &str {
        match self {
            Self::Name(_) => "",
            Self::Full { description, .. } => description,
        }
    }
    pub fn hint(&self) -> &str {
        match self {
            Self::Name(_) => "",
            Self::Full { hint, .. } => hint,
        }
    }
}

/// Option de config agent (ACP config_option_update — ex. mode, model chez Devin).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigOpt {
    pub value: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigOption {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default, rename = "currentValue")]
    pub current_value: String,
    #[serde(default)]
    pub options: Vec<ConfigOpt>,
}

// ---------------------------------------------------------------------------
// Capacités annoncées par un profil agent (cache démon agent_caps.json)
// ---------------------------------------------------------------------------

/// Capacités moissonnées pour un profil `[agents.<id>]` : modes, modèles
/// et options de config qu'au moins une session du profil a annoncés
/// (handshake session/new|load → `modes`/`models`/`configOptions`,
/// notifications `config_option_update`, ou probe `refresh_agent_caps`).
/// Alimente le dialogue « nouvelle session » (selects par agent via
/// `agent_caps` — `caps` retiré de `list_agents` proto ≥ 5, #505) et
/// la ré-application aux sessions du profil après un
/// refresh. Tous les champs sont additifs — absent/vide = l'agent n'a
/// rien annoncé (le client retombe sur la saisie libre).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentCaps {
    /// Horodatage ISO de la dernière moisson.
    #[serde(default)]
    pub updated_at: String,
    /// Modes ACP (`modes.availableModes` : id→`value`, name — ∪
    /// `configOptions` id|category « mode » : certains agents n'annoncent
    /// leurs modes que par configOption).
    #[serde(default)]
    pub modes: Vec<ConfigOpt>,
    /// Modèles ACP (`models.availableModels` : modelId→`value`, name —
    /// ∪ `configOptions` id|category « model » : codex/devin n'annoncent
    /// leurs modèles que par configOption, jamais availableModels).
    #[serde(default)]
    pub models: Vec<ConfigOpt>,
    /// Options de config dynamiques (extension `config_option_update` —
    /// mode/model/thought_level chez Devin).
    #[serde(default)]
    pub config_options: Vec<ConfigOption>,
    /// Valeur courante rapportée pour le mode (`modes.currentModeId` ou
    /// la configOption "mode") — indice d'affichage pour la présélection,
    /// pas un état fiable (elle peut être périmée ou propre à la session
    /// moissonnée). Vide = inconnue.
    #[serde(default)]
    pub current_mode: String,
    /// Idem pour le modèle (`models.currentModelId` ou configOption "model").
    #[serde(default)]
    pub current_model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermOption {
    pub option_id: String,
    pub name: String,
    /// allow_once | allow_always | reject_once | reject_always | autre
    #[serde(default)]
    pub kind: String,
}

/// Modèle « extra » déclaré par un profil agent (`[agents.<id>
/// .extra_models]`) : valeur transmise telle quelle à
/// session/set_model, libellé affiché dans les sélecteurs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtraModel {
    pub value: String,
    #[serde(default)]
    pub label: String,
}

// ---------------------------------------------------------------------------
// Étapes de tâche (skill ac-steps / session_set_steps)
// ---------------------------------------------------------------------------

/// Statut d'une étape — vocabulaire minimal voulu (pas de sous-tâches,
/// pas de descriptions) : todo | in_progress | done | abandoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Todo,
    InProgress,
    Done,
    Abandoned,
}

impl StepStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Abandoned => "abandoned",
        }
    }
}

/// Une étape de la liste publiée par l'agent : nom court + statut.
/// La liste est remplacée ENTIÈRE à chaque `session_set_steps` (état
/// borné côté démon, ~100 étapes max).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStep {
    pub name: String,
    pub status: StepStatus,
}

// ---------------------------------------------------------------------------
// Rate limit provider (rate_limit_update ACP — ex. claude rate_limit_event)
// ---------------------------------------------------------------------------

/// Fenêtre de rate limit unifiée (claude `unifiedWindows` : five_hour,
/// seven_day…) — utilisation 0..1, statut et prochain reset epoch s.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RateLimitWindow {
    pub name: String,
    /// "allowed" | "limited" | "rejected" | … — "" = non rapporté.
    #[serde(default)]
    pub status: String,
    /// Fraction de la fenêtre consommée (0..1).
    #[serde(default)]
    pub utilization: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// Instantané rate limit du provider — état de session rapporté par
/// l'agent, pas un message : indicateur de header côté client, sysline
/// i18n dans le fil uniquement aux transitions significatives.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RateLimitInfo {
    /// Statut global ("allowed", "rejected", …) — "" = inconnu.
    #[serde(default)]
    pub status: String,
    /// Type de fenêtre mis en avant par l'agent (ex. "five_hour").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_type: Option<String>,
    /// Prochain reset epoch s — fenêtre la plus contraignante.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    #[serde(default)]
    pub windows: Vec<RateLimitWindow>,
    /// L'agent puise dans l'overage (facturation à l'usage) si rapporté.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_using_overage: Option<bool>,
    /// Statut overage ("rejected", …) quand le provider le rapporte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overage_status: Option<String>,
    /// Raison de désactivation d'overage si rapportée.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overage_disabled_reason: Option<String>,
    /// Solde overage en micro-dollars (comptes à quota — ex. devin
    /// `overageBalanceMicros`) : positif = crédit prépayé, négatif =
    /// montant dû au-delà du forfait. Information d'infobulle, pas un
    /// facteur de sévérité.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overage_balance_micros: Option<i64>,
}

/// Consommation cumulée d'une session (#520) — montant + unité native
/// du provider. `unit` = code devise ISO ("USD", "EUR"…) pour un coût
/// monétaire (équivalent-API quand le provider facture par
/// abonnement — affiché honnêtement comme tel côté client), sinon
/// unité provider ("ACU", "credits"…). Les montants de deux unités
/// différentes ne sont JAMAIS additionnés.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionConsumption {
    /// Montant cumulé depuis le début du cycle de conversation
    /// courant — remis à zéro à chaque reset de contexte (/clear,
    /// rebind vers un autre natif, « resume --fresh », fallback
    /// session/load→new) ; un simple respawn à contexte préservé
    /// ne le touche pas.
    pub amount: f64,
    /// Unité d'affichage stable — devise ISO ou unité provider.
    pub unit: String,
}

// ---------------------------------------------------------------------------
// Métadonnées de session (meta.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub agent: String,
    pub title: String,
    pub cwd: String,
    /// Cwd « effectif » déclaré par l'agent (`session_set_cwd` /
    /// `acctl cwd`) — typiquement le worktree dédié d'un worker
    /// backlog, différent du cwd de spawn (`cwd`). Consommé par
    /// term_open avec repli sur `cwd` si absent ou invalide ;
    /// jamais utilisé pour borner les outils fichier (le workspace
    /// déclaré reste `cwd`). Additif — None sur les meta.json
    /// écrits avant le champ.
    #[serde(default)]
    pub reported_cwd: Option<String>,
    pub created_at: String,
    /// ID de session natif côté agent (pour session/load ou -r)
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Provenance du modèle courant : "announced" (options ACP) ou
    /// "catalogue" (variante hors annonce ACP, posée via le side-channel
    /// `model_override_cmd` du profil — cf. catalogue_only côté démon).
    #[serde(default)]
    pub model_source: Option<String>,
    /// Sid natif contre lequel `model_override_cmd` a été exécuté —
    /// un spawn qui atterrit sur un NOUVEAU sid (clear, fallback
    /// load→new, fork) doit rejouer l'override, le store provider
    /// étant indexé par sid.
    #[serde(default)]
    pub model_override_sid: Option<String>,
    /// L'agent annonce `session/load` (capacités ACP du handshake) —
    /// None = pas encore spawné. Sans load, le store provider indexé
    /// par sid ne peut pas suivre : le chemin catalogue-only est
    /// structurellement inapplicable.
    #[serde(default)]
    pub supports_load: Option<bool>,
    /// Modes annoncés par l'agent (session/new|load → modes.availableModes)
    #[serde(default)]
    pub available_modes: Vec<String>,
    /// Commandes slash annoncées par l'agent (available_commands_update)
    #[serde(default)]
    pub available_commands: Vec<CmdInfo>,
    /// Modèles annoncés par l'agent (session/new|load → models.availableModels),
    /// complétés au handshake par les `extra_models` du profil
    /// (`[agents.<id>.extra_models]`) : leurs valeurs sont fusionnées ici
    /// et `session/set_model` les accepte telles quelles — sélectionnables
    /// même hors annonce ACP (ex. variantes Fable de claude-code-acp).
    /// Le libellé affiché vient du profil via `model_catalog`.
    #[serde(default)]
    pub available_models: Vec<String>,
    /// Modèle advisor demandé pour cette session (profils déclarant
    /// `advisor_models`) — injecté via `_meta.claudeCode.options` au
    /// spawn ; "off" = désactivation explicite. None = défaut du profil.
    #[serde(default)]
    pub advisor: Option<String>,
    /// Choix advisor déclarés par le profil — snapshot de
    /// `[agents.<id>.advisor_models]` rafraîchi à chaque spawn ;
    /// pilote le sélecteur client, vide = fonctionnalité absente.
    #[serde(default)]
    pub advisor_models: Vec<String>,
    /// Options de config dynamiques (config_option_update — mode/model chez Devin)
    #[serde(default)]
    pub config_options: Vec<ConfigOption>,
    /// Config demandée pendant que l'agent était mort — rejouée au prochain
    /// spawn (session/load). Clés = id d'option ("model", "mode", …).
    #[serde(default)]
    pub pending_config: std::collections::HashMap<String, String>,
    /// Config « voulue » posée pendant que l'agent vivait (hors mode/model,
    /// qui ont leurs champs dédiés — `thought_level`, …) : comme l'env de
    /// spawn ne la porte pas et qu'un session/load peut restaurer des
    /// valeurs persistées différentes, chaque entrée est re-poussée à
    /// chaque spawn tant qu'elle diffère de ce que l'agent rapporte.
    #[serde(default)]
    pub desired_config: std::collections::HashMap<String, String>,
    /// running | waiting_input | idle | dead | interrupted | asleep | error
    /// (asleep : agent libéré volontairement, réveil auto au prochain envoi ;
    /// error : dernier tour session/prompt en échec — cf. `last_error`,
    /// livraison suspendue jusqu'à retry ou action explicite).
    /// `wait`/`wait-asleep` n'existent qu'à la sérialisation
    /// (list_sessions/session_info) : dérivés d'un `idle`/`asleep`
    /// réel ayant un waiter ac-wait vivant — affichage seul, jamais
    /// persisté. `wait-asleep` préserve la distinction endormie pour
    /// les gardes client (auto-resume, sleep, vue Repos).
    #[serde(default = "default_state")]
    pub state: String,
    /// Groupe nommé (sidebar) — None = non groupé.
    #[serde(default)]
    pub group: Option<String>,
    /// Session créatrice (spawn agent→agent via peer_spawn) — None = session
    /// créée par un client.
    #[serde(default)]
    pub spawned_by: Option<String>,
    /// Surcharge d'organisation pour l'arbre d'affichage (sidebar) —
    /// persistée dans meta.json, posée par `set_session_parent`
    /// (glisser-déposer / menu « Déplacer »). `spawned_by` reste la
    /// provenance historique et n'est JAMAIS réécrit : l'orchestrateur
    /// s'en sert pour surveiller ses workers, acctl/fork idem — la
    /// surcharge est purement cosmétique. Trois états :
    /// absent/null = suivre `spawned_by` ; `""` = session explicitement
    /// détachée (racine de son compartiment, spawned_by ignoré) ;
    /// id de session = enfant de cette session (même compartiment).
    #[serde(default)]
    pub display_parent: Option<String>,
    /// Provenance externe de la session — créée par un service/programme
    /// hors session (orchestrateur, cron, intégration…) via le paramètre
    /// `origin` de new_session. Champ libre : conventions suggérées
    /// « service:<nom> », « external:<nom> », « mcp:<serveur> ».
    /// Troisième cas de provenance : humain (ni l'un ni l'autre) /
    /// agent (spawned_by) / service (origin) — mutuellement exclusif
    /// avec spawned_by.
    #[serde(default)]
    pub origin: Option<String>,
    /// Dernière occupation contexte rapportée par l'agent (usage_update).
    #[serde(default)]
    pub context_used: Option<u64>,
    /// Fenêtre de contexte annoncée par l'agent (tokens).
    #[serde(default)]
    pub context_size: Option<u64>,
    /// Consommation cumulée de la session dans l'unité native du
    /// provider (#520) — None tant qu'aucune source n'a rapporté
    /// (cost d'usage_update, sonde sessions.db devin…). Additif :
    /// absent des meta.json écrits avant le champ.
    #[serde(default)]
    pub consumption: Option<SessionConsumption>,
    /// Dernier échec de tour session/prompt (état "error") — kind :
    /// rate_limit | quota | model | auth | dead | other. `rate_limit` =
    /// throttle transitoire à reprise auto ; `quota` = forfait/compte
    /// épuisé, bloqué sans retry jusqu'à action humaine ; `dead` =
    /// backend agent mort, réparé par respawn (#518). Effacé au
    /// premier tour réussi ou reset de cycle (spawn, /clear,
    /// set_model…).
    #[serde(default)]
    pub last_error: Option<LastError>,
    /// Détail du waiter ac-wait — présent seulement quand `state` est
    /// `wait`/`wait-asleep` (dérivé à la sérialisation comme `wait`,
    /// jamais persisté).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitInfo>,
    /// Horodatage (epoch secondes UTC) du dernier changement d'état
    /// persisté — posé à la création puis par chaque transition
    /// (`set_state`, reconcile au boot) ; le client en tire l'âge
    /// « asleep depuis … » (#383). None sur les meta.json écrits
    /// avant l'introduction du champ (additif — pas de bump (sync)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_since: Option<i64>,
}

/// Détail du waiter ac-wait vivant qui justifie l'état `wait` — le
/// plus ancien vivant rapporte (l'attente la plus longue est la plus
/// parlante pour repérer un waiter bloqué, #189).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitInfo {
    /// Âge du waiter en secondes (`now - started` au moment de la
    /// sérialisation — 0.5 pour « vient de démarrer »).
    pub secs: f64,
    /// Nom déclaré du waiter (`ac-wait --name`) — vide si absent.
    #[serde(default)]
    pub name: String,
    /// Timeout configuré du waiter (secondes), s'il en a un.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
}

/// Trace persistée du dernier échec `session/prompt` (état "error").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastError {
    /// Message d'erreur brut (tronqué à la pose).
    pub message: String,
    /// Classification : rate_limit | quota | model | auth | dead |
    /// other. `dead` = backend agent mort signalé par l'adaptateur
    /// ou un RPC « process not running » — réparé par respawn
    /// (watchdog ou orchestrateur), jamais un « other » terminal
    /// (#518).
    pub kind: String,
    /// Horodatage du premier échec de la série — conservé tant que le
    /// kind ne change pas (comme `count`) : base de l'âge « en erreur
    /// depuis … » côté client, qui survit aux retries auto #500.
    pub at: String,
    /// Échecs consécutifs du même kind.
    pub count: u32,
    /// Retry programmé pour `rate_limit` (epoch secondes UTC) — calé
    /// sur l'échéance de reset annoncée par le provider quand le
    /// message la porte (fenêtre de quota quotidienne incluse),
    /// sinon now + backoff. None = pas de retry automatique
    /// (quota/model/auth/other).
    #[serde(default)]
    pub retry_at: Option<i64>,
}

fn default_state() -> String {
    "idle".into()
}

impl SessionMeta {
    /// Parent d'affichage effectif pour l'arbre de la sidebar :
    /// `display_parent` prime sur `spawned_by` — `Some("")` = détachée
    /// (racine du compartiment, repli spawned_by NON consulté),
    /// `Some(id)` = cet id, `None` = repli sur `spawned_by`.
    /// `None` retourné = racine du compartiment.
    pub fn tree_parent(&self) -> Option<&str> {
        match self.display_parent.as_deref() {
            Some("") => None,
            Some(id) => Some(id),
            None => self.spawned_by.as_deref(),
        }
    }
}

// ---------------------------------------------------------------------------
// Messages épinglés (pinned.json dans le dossier de session)
// ---------------------------------------------------------------------------

/// Un message épinglé : référence au seq de l'event + contenu copié au
/// moment du pin. Le contenu copié survit au vidage du journal (/clear,
/// /new, rebind, compaction) — l'épinglé reste lisible même quand son
/// ancre est morte ; le couple (seq, ts) sert de détecteur : un event
/// retrouvé au même seq avec un autre ts appartient à un cycle plus
/// récent, pas au message épinglé (`live` recalculé au list).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinEntry {
    /// seq de l'event épinglé dans le journal de son cycle.
    pub seq: u64,
    /// ts de l'event au moment du pin — discriminant anti-collision de
    /// seq après un reset du journal (les seqs repartent à 1).
    pub ts: String,
    /// Type d'event (type_tag : user_message, agent_text, …).
    #[serde(rename = "type")]
    pub kind: String,
    /// Contenu textuel copié (searchable_text borné) — affiché dans le
    /// panneau même si l'event source a disparu du journal.
    pub text: String,
    /// Horodatage ISO du pin.
    pub pinned_at: String,
}

// ---------------------------------------------------------------------------
// Registre PR ↔ session (prs.json à la racine du démon)
// ---------------------------------------------------------------------------

/// Quelle session a créé quelle pull request / merge request / change.
/// Alimenté automatiquement (scan des sorties outils) et manuellement
/// (PrTrack / `acctl pr add`). Multi-forges : GitHub (défaut historique),
/// GitLab et Gerrit — le type d'hébergement est porté par `forge`+`host`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrEntry {
    /// "owner/name" (github), "group/sub/project" (gitlab), "project"
    /// (gerrit) — vide pour un change Gerrit connu par son seul Change-Id.
    pub repo: String,
    /// Numéro de la référence — 0 pour un Change-Id Gerrit non résolu.
    pub pr: u64,
    /// "github" | "gitlab" | "gerrit" — "" (entrées pré-multi-forges)
    /// est lu comme "github" à la charge du registre.
    #[serde(default)]
    pub forge: String,
    /// Hôte de la forge ("github.com", "gitlab.com", auto-hébergé…).
    /// "" → hôte par défaut de la forge (legacy).
    #[serde(default)]
    pub host: String,
    /// URL canonique de la référence (lien d'ouverture client).
    #[serde(default)]
    pub url: String,
    /// Change-Id Gerrit ("I<40 hex>") — présent aussi après résolution
    /// du numéro (le change garde sa double identité).
    #[serde(default)]
    pub change_id: Option<String>,
    /// Id de session ("s-xxxx") ou label libre ("auto-release-bot").
    pub session: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// open | draft | merged | closed
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub note: Option<String>,
    /// "manual" (pr_track) — prioritaire —, "detected" (scan auto sur
    /// signal fort : création) ou "weak" (URL citée sans commande de
    /// création — ex. `gh pr ready`/`view`/`merge` : PR possiblement
    /// étrangère à l'agent, reléguée dans la section « citées » du
    /// client tant qu'aucun signal fort ne la promeut).
    #[serde(default)]
    pub via: String,
    /// Syncs consécutifs sans lecture live (hôte/repo injoignable,
    /// référence absente). Au-delà de `PR_UNRESOLVED_AFTER` le client
    /// affiche l'entrée « non résoluble » ; remis à 0 à la première
    /// lecture réussie.
    #[serde(default)]
    pub sync_fails: u32,
    /// État de review lu sur la forge au dernier sync :
    /// "approved" | "changes_requested" | "requested" | "required".
    /// None = pas d'info (forge muette, gerrit, jamais syncée).
    #[serde(default)]
    pub review: Option<String>,
    /// État des checks CI de la tête au dernier sync :
    /// "pending" | "success" | "failure". None = pas d'info.
    #[serde(default)]
    pub ci: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// Seuil d'échecs de sync consécutifs au-delà duquel une entrée est
/// présentée « non résoluble » (repo fantôme, hôte mort). Réinitialisé
/// à la première lecture live — un hôte revenu démasque l'entrée.
pub const PR_UNRESOLVED_AFTER: u32 = 3;

// ---------------------------------------------------------------------------
// Protocole client -> daemon : { "id": n, "req": "...", ... }
// ---------------------------------------------------------------------------

/// Niveau de protocole annoncé via `ClientIdentity.proto` : 1 = le
/// client connaît le cap de frame `MAX_FRAME_BYTES` — il émet les
/// variantes paginées/chunkées et son lecteur tolère les frames
/// bornées. Le démon n'applique le cap strict qu'aux connexions
/// déclarant ce niveau ; en dessous (absent ou plus vieux), un plafond
/// legacy élargi laisse passer les frames pré-cap des vieux clients
/// (item #421 — fenêtre de versions mixtes).
pub const CLIENT_PROTO_FRAME_CAP: u32 = 1;

/// Niveau 2 : en plus du cap de frame, le client sait fusionner les
/// catalogues élidés — `session_info` ne porte plus
/// `available_commands`/`config_options`/`available_models`/
/// `advisor_models` (champs quasi statiques par agent, ~40-80 Ko par
/// session qui faisaient explosser chaque frame, #421) et les
/// récupère via `session_catalogs` à l'ouverture. En dessous, le
/// démon garde les catalogues dans `session_info` (comportement
/// d'avant la séparation).
pub const CLIENT_PROTO_CATALOGS: u32 = 2;

/// Niveau 3 : en plus des niveaux 1-2, le client connaît les formes
/// allégées des RPC « composants » et la pagination de `model_costs`
/// (#429 — frames > MAX_FRAME_BYTES) :
/// - `list_components` ne porte plus `spec` par item (détail via
///   `component_info`) mais `has_params`/`queries` ;
/// - `component_info` déduplique les `choices`/`choice_labels`
///   répétés des `params_schema` en `choice_sets` référencés par
///   `params_schema[].choice_set` ;
/// - `model_costs` pagine (`offset`/`limit` → `next_offset`).
///
/// En dessous, le démon garde les formes historiques (frames larges —
/// le plafond legacy s'applique aux clients sans proto).
pub const CLIENT_PROTO_COMPONENTS: u32 = 3;

/// Niveau 4 : en plus des niveaux 1-3, les RPC « gros catalogues »
/// sont bornés par construction (#465 — frames > MAX_FRAME_BYTES) :
/// - `component_info` externalise les jeux de choix trop gros en
///   `choice_sets[].external` — récupérés à la demande via
///   `component_choices` (pages `offset`/`limit`), et les champs
///   longs (descriptions, valeurs de params) sont tronqués avec
///   marqueur ; la réponse reste sous le cap quel que soit le
///   catalogue dynamique ;
/// - `model_catalog` pagine (`offset`/`limit` → `next_offset`,
///   `total`), comme `model_costs` ;
/// - `events` borne chaque event individuel (~32 Kio) avant la page —
///   un diff historique >100 Kio est externalisé en blob ou tronqué,
///   jamais de frame `events` > cap pour un seul event ;
/// - `component_catalog` reste borné par construction (catalogue
///   livré ~30 entrées fixes).
///
/// En dessous, le démon garde les formes proto-3 (listes complètes —
/// le plafond legacy couvre les clients sans proto).
pub const CLIENT_PROTO_COMPONENTS_LITE: u32 = 4;

/// Niveau 5 : en plus des niveaux 1-4, `list_agents` ne porte plus
/// `caps` par entrée — les capacités détaillées d'un profil
/// (modes/models/config_options moissonnés, quasi statiques mais à la
/// taille explosive : le catalogue modèles a fait passer la frame
/// unique au-delà du cap, #505) sont servies par `agent_caps` à la
/// demande, un profil par appel, borné par dégradations successives
/// (`caps_bounded`). En dessous, le démon garde `caps` dans
/// list_agents ; pour proto ≥ FRAME_CAP la frame trop grosse est
/// dégradée en retirant `caps` (saisie libre côté client — la création
/// de session reste possible) plutôt que de renvoyer une erreur sèche.
pub const CLIENT_PROTO_AGENT_CAPS: u32 = 5;

/// Identité non sensible du client, transportée dans l'enveloppe
/// `Request.client` : kind (`desktop`/`android`/`web`/`acctl`/…),
/// version réellement buildée et plateforme/OS. Additive — les vieux
/// pairs ignorent le champ et les clients anciens arrivent avec `None`
/// (journalisé `unknown`). Jamais de secret ici.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Niveau de protocole du client (voir `CLIENT_PROTO_FRAME_CAP`) —
    /// fixés par le code fil (client-core, acctl, pont WS), pas par
    /// l'appelant : il décrit ce que le pair sait faire sur le wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proto: Option<u32>,
}

impl ClientIdentity {
    pub fn is_empty(&self) -> bool {
        self.kind.is_none()
            && self.version.is_none()
            && self.platform.is_none()
            && self.proto.is_none()
    }

    /// Copie assainie pour les logs : ASCII borné, pas de contrôle ni
    /// d'espace (une valeur cliente ne doit pas casser ni injecter de
    /// lignes dans daemon.log). Tronquée à 64 caractères.
    pub fn sanitized(&self) -> Self {
        fn clean(v: &Option<String>) -> Option<String> {
            let s = v.as_deref()?;
            let out: String = s
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | ':'))
                .take(64)
                .collect();
            (!out.is_empty()).then_some(out)
        }
        Self {
            kind: clean(&self.kind),
            version: clean(&self.version),
            platform: clean(&self.platform),
            // Niveau numérique — pas de texte à assainir, borné pour
            // qu'une valeur délirante ne demande pas de migration.
            proto: self.proto.map(|p| p.min(999)),
        }
    }

    /// Libellé stable `client=<kind> v<version> os=<platform>` —
    /// `unknown` par champ absent (vieux client ou transport sans
    /// métadonnée).
    pub fn describe(&self) -> String {
        format!(
            "client={} v{} os={}",
            self.kind.as_deref().unwrap_or("unknown"),
            self.version.as_deref().unwrap_or("unknown"),
            self.platform.as_deref().unwrap_or("unknown")
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub req: ReqKind,
    /// Identité client (voir `ClientIdentity`) — lue par le démon pour
    /// corréler les connexions dans ses logs. Sur TCP elle est portée
    /// par la ligne `auth` d'ouverture ; sur Unix/acctl par la première
    /// requête qui la porte. Absente chez les clients anciens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "req", rename_all = "snake_case")]
pub enum ReqKind {
    /// Authentifie une connexion TCP (loopback ≠ par-utilisateur : un
    /// autre utilisateur local ou un tunnel `ssh -L` atteint le port
    /// bind_tcp). Exigée en PREMIÈRE ligne non vide de toute connexion
    /// TCP, sous 10 s ; le serveur la traite dans la couche connexion
    /// (jamais dispatchée aux handlers) et compare le jeton en temps
    /// constant — `daemon.token` à la racine du démon, mode 0600.
    /// Les conns Unix et le pont WebSocket (auth `web.token` + Origin)
    /// n'envoient jamais cette requête. Compat : un vieux démon répond
    /// « unknown variant auth » → le client repasse en mode pré-auth.
    Auth {
        token: String,
    },
    /// Crée une session et démarre l'agent.
    NewSession {
        agent: String,
        cwd: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
        /// Provenance externe (service/programme appelant hors session,
        /// ex. "service:backlog-orchestrator") — persistée dans le meta
        /// et reflétée sur le prompt initial (user_message badgé, pas un
        /// PeerMessage). Ignorée par les démons anciens (champ optionnel,
        /// dégradation douce).
        #[serde(default)]
        origin: Option<String>,
        /// Groupe d'appartenance posé à la création (même normalisation
        /// que set_session_group : vide/blank → None) — évite un second
        /// RPC aux services qui rangent leurs sessions (ex. un watcher
        /// externe qui groupe ses reviews). Ignoré par les démons
        /// anciens (dégradation douce : session non groupée).
        #[serde(default)]
        group: Option<String>,
    },
    /// Reprend une session existante (respawn agent + session/load).
    /// Depuis #575 le RPC répond dès que le spawn est ARMÉ — le
    /// handshake session/load (qui peut durer des dizaines de minutes
    /// sur une longue session native) continue en tâche de fond et sa
    /// progression arrive par les events ; `Ok` ne signifie plus
    /// « agent reparti » mais « reprise lancée » (sauf erreur de
    /// préparation, toujours synchrone). Un client externe doit donc
    /// suivre l'état de session plutôt que bloquer sur la réponse.
    /// native_id : reprendre une AUTRE session native de l'agent.
    /// fresh : abandonner le contexte natif et repartir en session/new
    /// (journal local conservé) — issue explicite quand le replay d'une
    /// très longue session native est trop long ou voué à l'échec
    /// (« resume --fresh », bouton client pendant le chargement).
    /// Ignoré par les démons anciens (dégradation douce : resume
    /// normal sur le contexte natif — et pour EUX le RPC restait
    /// bloquant jusqu'à la fin du handshake).
    ResumeSession {
        session: String,
        #[serde(default)]
        native_id: Option<String>,
        #[serde(default)]
        fresh: bool,
    },
    /// Liste les sessions natives de l'agent (ACP session/list) via une
    /// session vivante de cet agent.
    ListNativeSessions {
        session: String,
    },
    /// Fork la session native (pas de méthode ACP — on pilote le TUI de
    /// l'agent dans un PTY : `devin -r` + /fork), puis attache la session
    /// forkée dans une nouvelle session AgentControl (même groupe, titre
    /// suffixé "_fork"). La source est libérée puis ré-ouverte.
    ForkSession {
        session: String,
    },
    /// Attache une session native de l'agent (créée hors AgentControl) :
    /// respawn + session/load sur l'ID natif fourni.
    AttachSession {
        agent: String,
        cwd: String,
        native_id: String,
        #[serde(default)]
        title: Option<String>,
    },
    ListSessions,
    /// Variante paginée de ListSessions : réponse
    /// `{"sessions": [...], "next_offset": n|null, "total": t}` au lieu
    /// du tableau brut — une grosse réponse reste UNE ligne NDJSON
    /// indivisible qui affame les petits RPC sur un lien lent ; paginer
    /// laisse la sonde et les appels légers s'intercaler entre les
    /// pages. Requête inconnue des vieux démons (`parse: unknown
    /// variant`) → le client retombe sur ListSessions (réponse unique).
    ListSessionsPage {
        /// Taille de page (défaut côté démon : 25, plafond 200).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        /// Décalage dans la liste triée (created_at décroissant).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
    },
    /// Delta de `list_sessions` (#564) : le client envoie les
    /// révisions `id → rev` de son dernier fetch complet (chaque
    /// entrée de `list_sessions_page` porte son `rev`) ; le démon ne
    /// renvoie que les sessions ajoutées/modifiées (métas complètes +
    /// `rev`), les ids supprimés et `more` si la borne octets a
    /// tronqué le diff — le client ré-applique et re-demande avec son
    /// cache à jour jusqu'à `more: false`. À état inchangé la réponse
    /// tient en ~50 octets au lieu de re-télécharger la liste à
    /// chaque tick sidebar. Requête inconnue des vieux démons
    /// (`parse: unknown variant`) → le client retombe sur la
    /// pagination `list_sessions_page`.
    ListSessionsDelta {
        /// Révisions connues : id de session → `rev` de la dernière
        /// entrée reçue. Vide = tout est « nouveau » (le démon sert
        /// alors la liste complète par tranches bornées).
        #[serde(default)]
        known: std::collections::HashMap<String, String>,
    },
    ListAgents,
    /// Capacités détaillées d'UN profil agent ({"agent", "caps"} —
    /// `caps` null quand rien n'a été annoncé/moissonné). Complète
    /// `list_agents` pour les clients proto ≥ CLIENT_PROTO_AGENT_CAPS
    /// (#505) : la frame unique de list_agents dépassait le cap de
    /// frame à cause des catalogues modèles par profil. Requête
    /// inconnue des vieux démons (`parse: unknown variant`) → le
    /// client retombe sur les `caps` inline de list_agents.
    AgentCaps {
        agent: String,
    },
    /// Coûts catalogue des modèles d'un profil agent (sonde provider
    /// type `devin models`, cache côté démon) — {"models": {id: {label,
    /// detail}}}. Map vide quand le provider n'expose pas de coût.
    /// Pour les clients `proto >= CLIENT_PROTO_COMPONENTS` la réponse
    /// est paginée : {"models": {…page…}, "next_offset": n|null,
    /// "total": t} — les providers à catalogue large (1000+ modèles)
    /// dépassaient le cap de frame (#429). En dessous, forme
    /// historique non paginée.
    ModelCosts {
        agent: String,
        /// Rang de départ dans la liste triée des modèles (pagination
        /// proto ≥ CLIENT_PROTO_COMPONENTS — ignoré sinon).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        /// Nombre max d'entrées par page (défaut côté démon — la page
        /// est aussi bornée en octets sous MAX_FRAME_BYTES).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Catalogue complet des modèles d'un profil agent (clés
    /// `catalogue_cmd`/`model_override_cmd` de `[agents.*]`) —
    /// {"models": [{value, label}]} ; vide quand le profil n'a pas de
    /// commande catalogue ou si la sonde échoue.
    /// Proto ≥ CLIENT_PROTO_COMPONENTS_LITE : réponse paginée
    /// {"models": […page…], "next_offset": n|null, "total": t} — un
    /// catalogue large (1000+ modèles) dépassait le cap de frame
    /// (#465). En dessous, forme historique non paginée.
    ModelCatalog {
        agent: String,
        /// Rang de départ dans le catalogue (pagination proto ≥
        /// CLIENT_PROTO_COMPONENTS_LITE — ignoré sinon).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        /// Nombre max d'entrées par page (défaut côté démon — la page
        /// est aussi bornée en octets sous MAX_FRAME_BYTES).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Send {
        session: String,
        text: String,
        /// Interrompt le tour en cours puis envoie en priorité (tête de file).
        #[serde(default)]
        force: bool,
        /// Steering : envoie session/prompt pendant le tour — l'agent peut
        /// injecter le message après le tool call en cours (capacité agent ;
        /// refus → fallback en file).
        #[serde(default)]
        steer: bool,
    },
    /// Message agent→agent (pont MCP `agentcontrol_send_message`, acctl msg).
    /// `delivery` : "steer" (défaut, session/prompt concurrent pendant le
    /// tour — après le tool call courant si l'agent le supporte, sinon
    /// enfile) | "queue" (fin de tâche). Cible morte → auto-resume +
    /// livraison.
    PeerSend {
        from: String,
        session: String,
        text: String,
        #[serde(default)]
        delivery: String,
    },
    /// Création de session par un agent (pont MCP
    /// `agentcontrol_create_session`, acctl spawn). `from` = session
    /// créatrice : les champs omis héritent de sa config (agent, cwd,
    /// groupe ; modèle/mode seulement si même agent — le vocabulaire est
    /// propre à chaque CLI). Le `prompt` éventuel est livré wrappé de
    /// provenance comme premier message : PeerMessage journalisé dans
    /// le journal de la créatrice à l'envoi, chez l'enfant à la remise
    /// effective (#472).
    PeerSpawn {
        from: String,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        group: Option<String>,
    },
    /// Lit un fichier (absolu ou relatif au cwd de la session) — panneau
    /// latéral du client pour les liens de fichiers de l'agent.
    /// `binary` → réponse {path, data(base64), size, truncated} au lieu de
    /// {path, content(utf8 lossy), truncated} — aperçu image du client.
    /// `limit` présent → lecture bornée [offset, offset+limit) : réponse
    /// {path, offset, size, data(base64), mtime_ms} — streaming vidéo du
    /// client + chargement progressif de l'éditeur. (`binary` est alors
    /// ignoré : la tranche est toujours brute.)
    ReadFile {
        session: String,
        path: String,
        #[serde(default)]
        binary: bool,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        limit: Option<u64>,
    },
    /// Écrit des octets dans un fichier du workspace — borné au cwd de la
    /// session (parent existant requis ; la cible peut être absente →
    /// création). `data` (base64) remplace la tranche [offset,
    /// offset+delete_len) — `delete_len` est clampé à la fin du fichier
    /// (u64::MAX = « remplacer tout »). `if_mtime_ms` : garde
    /// anti-écrasement — la mtime disque doit égaler celle lue par le
    /// client, sinon erreur préfixée "conflict: <mtime_ms>" (fichier
    /// supprimé entre-temps → conflict aussi). Écriture atomique
    /// (.part + rename, mode unix préservé). Réponse
    /// {path, size, mtime_ms} — la nouvelle mtime réarme la garde.
    WriteFile {
        session: String,
        path: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        delete_len: u64,
        data: String,
        #[serde(default)]
        if_mtime_ms: Option<u64>,
    },
    /// Liste un dossier du workspace (arborescence côté client). `path`
    /// relatif au cwd de la session ("" = racine) — borné au workspace.
    ListDir {
        session: String,
        #[serde(default)]
        path: String,
    },
    /// Supprime un fichier ou dossier du workspace — borné au cwd de la
    /// session, la racine du workspace elle-même est refusée.
    DeletePath {
        session: String,
        path: String,
    },
    /// Crée un fichier vide (`dir` false) ou un dossier (`dir` true) dans
    /// le workspace — borné au cwd de la session, racine refusée.
    /// Création EXCLUSIVE : la cible ne doit exister sous aucune forme
    /// (fichier, dossier ou lien symbolique) sinon erreur — jamais
    /// d'écrasement silencieux. Réponse {path, dir}.
    CreatePath {
        session: String,
        path: String,
        #[serde(default)]
        dir: bool,
    },
    /// Recherche récursive de fichiers par nom dans le workspace
    /// (sous-chaîne, insensible à la casse). `path` = sous-arbre de départ
    /// ("" = racine), borné au cwd. Renvoie {matches: [{path, dir, size}],
    /// truncated, scanned} — `truncated` si la limite de résultats ou
    /// d'entrées scannées est atteinte (gros node_modules…). Les liens
    /// symboliques sont listés mais jamais descendus.
    FindFiles {
        session: String,
        #[serde(default)]
        path: String,
        query: String,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Télécharge un fichier ou dossier du workspace, en tranches base64.
    /// `limit` = 0 → métadonnées seules {name, dir, size} ; sinon renvoie
    /// {name, dir, total, offset, data(b64)}. Un dossier est zippé côté
    /// démon à offset 0 → la réponse porte `archive` (blobs/dl-*.zip), à
    /// renvoyer tel quel sur les tranches suivantes.
    DownloadPath {
        session: String,
        path: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        limit: u64,
        /// Nom d'archive zip renvoyé à offset 0 (tranches suivantes).
        #[serde(default)]
        archive: Option<String>,
    },
    /// Surveille le dossier `path` (relatif au cwd, borné workspace,
    /// non récursif) pour l'auto-refresh de l'explorateur : le démon
    /// pousse `{push:"dir_changed", session, path}` après debounce+coalesce
    /// — trafic éphémère, JAMAIS journalisé. Le watch vit et meurt avec
    /// la connexion qui l'a demandé (une session affichée = un client) ;
    /// ré-émettre sur un dossier déjà suivi est idempotent. Réponse
    /// `{watching, dir}` — `watching:false` = plafond global atteint,
    /// le client retombe alors sur le refresh manuel.
    WatchDir {
        session: String,
        #[serde(default)]
        path: String,
    },
    /// Retire le watch `path` de `session` — ou tous ses watches quand
    /// `path` est absent (panneau fermé, session quittée). Réponse
    /// `{unwatched}` = nombre de watches réellement retirés.
    UnwatchDir {
        session: String,
        #[serde(default)]
        path: Option<String>,
    },
    /// Gestion de la file de prompts (index = position dans la file).
    QueueList {
        session: String,
    },
    QueueEdit {
        session: String,
        index: u64,
        text: String,
    },
    QueueDrop {
        session: String,
        index: u64,
    },
    /// Tête de file + annulation du tour courant = envoi forcé.
    QueuePromote {
        session: String,
        index: u64,
    },
    /// Retire l'entrée `index` de la file et tente de l'injecter en
    /// steer dans le tour en cours (session/prompt concurrent, SANS
    /// annuler le tour — ≠ QueuePromote). Refus ou impossibilité →
    /// l'entrée est remise à sa position. Réponse {delivered, reason?,
    /// queue} — delivered : "steer" | "sent" | "requeued" | "held" |
    /// "gone".
    QueueSteer {
        session: String,
        index: u64,
    },
    /// Vide toute la file d'un coup — atomique côté démon (pas de
    /// course avec un enqueue concurrent, contrairement à une boucle
    /// queue_drop côté client). Ne touche JAMAIS au tour en cours ni
    /// aux retenues : file uniquement. Réponse {cleared, queue}.
    QueueClear {
        session: String,
    },
    /// Page d'une entrée de la file (#429) : `queue_list` sert des
    /// aperçus bornés, mais `queue_edit` attend le texte INTÉGRAL —
    /// le client pagine par `offset` (octet du texte source) jusqu'à
    /// `next_offset: null`. Réponse {text, next_offset, total_bytes}.
    QueueGet {
        session: String,
        index: u64,
        offset: u64,
    },
    /// Page d'historique : les `limit` événements avant `before_seq`
    /// (before_seq absent ou 0 = depuis la fin), ou — si `after_seq` est
    /// fourni — les `limit` événements après `after_seq` en ordre croissant
    /// (pagination vers le présent depuis un saut de recherche).
    Events {
        session: String,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default)]
        after_seq: Option<u64>,
        #[serde(default = "default_limit")]
        limit: u32,
    },
    /// Recherche plein-texte dans le journal d'une session : scan à rebours
    /// depuis `before_seq` (absent = fin), renvoie {matches: [{seq, ts,
    /// type, excerpt}], next_before, done, scanned}. `next_before` est le
    /// curseur à repasser pour continuer le scan plus en arrière.
    SearchEvents {
        session: String,
        query: String,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default = "default_search_limit")]
        limit: u32,
    },
    /// Premier post du cycle courant : le premier `user_message` du
    /// journal. Le journal est vidé à /clear, /new et au rebind —
    /// « premier » suit donc automatiquement le dernier reset.
    /// Session créée par un service (`origin`) : son premier
    /// `user_message` est le prompt de spawn (`spawn_prompt: true` —
    /// boilerplate de mission, pas un post) et est sauté en faveur du
    /// `user_message` suivant (ex. le post « [Backlog] item »).
    /// Réponse : `{post: {seq, ts, text, steer, origin}}` ou `{post: null}`
    /// (aucun message utilisateur dans le cycle — ex. juste après
    /// un /clear) ; `{post: null, truncated: true}` quand la
    /// compaction du journal a supprimé la tête — le vrai premier
    /// post n'existe alors plus.
    FirstPost {
        session: String,
    },
    /// Épingle l'event de `seq` (message user/agent, ou tout event à
    /// contenu texte) dans la session — persisté dans pinned.json,
    /// visible de tout client. Idempotent : un seq déjà épinglé rend
    /// l'entrée existante. Réponse : `{pin: PinEntry, pinned: [..]}` —
    /// la liste complète recalculée (avec `live`) évite un second appel.
    PinMessage {
        session: String,
        seq: u64,
    },
    /// Retire l'épinglé de `seq`. Réponse : `{ok, pinned: [..]}`.
    UnpinMessage {
        session: String,
        seq: u64,
    },
    /// Liste les épinglés de la session : `[{seq, ts, type, text,
    /// pinned_at, live}]` — `live` = l'event source est encore dans le
    /// journal courant (saut possible) ; faux après /clear ou compaction
    /// (l'extrait copié reste affiché, l'épinglé n'est pas perdu).
    ListPinned {
        session: String,
    },
    /// Passe la connexion en mode push : tous les events > after_seq.
    Subscribe {
        session: String,
        #[serde(default)]
        after_seq: u64,
    },
    Cancel {
        session: String,
    },
    /// Meta + demandes en attente + état détaillé (pour reconnect UI).
    /// Pour les clients `proto >= CLIENT_PROTO_CATALOGS`, `meta` est
    /// élidé de ses catalogues (marqueur `catalogs_split`) — les
    /// récupérer via `SessionCatalogs`.
    SessionInfo {
        session: String,
    },
    /// Catalogues élidés de `session_info` (commandes slash, options
    /// de config, modèles, advisors) — endpoint dédié pour que la
    /// frame reste sous le cap (#421). Additif : les vieux démons
    /// répondent « unknown variant ».
    /// `if_version` = `version` d'un fetch précédent → `{"unchanged":
    /// true, "version"}` sans les catalogues quand le contenu n'a pas
    /// bougé (#551) ; ignoré par les vieux démons (champ inconnu) qui
    /// répondent toujours le corps complet.
    SessionCatalogs {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_version: Option<String>,
    },
    SetMode {
        session: String,
        mode: String,
    },
    SetModel {
        session: String,
        model: String,
    },
    /// Modèle advisor de la session (profils `advisor_models`) — appliqué
    /// au prochain spawn via `_meta` ACP ; "off" = désactivation explicite.
    SetAdvisor {
        session: String,
        advisor: String,
    },
    /// session/set_config_option (configId + value)
    SetConfigOption {
        session: String,
        config_id: String,
        value: String,
    },
    /// Remplace la liste d'étapes de la tâche de la session (publiée
    /// par l'agent via `acctl steps set`, skill ac-steps) : nom +
    /// statut ∈ todo|in_progress|done|abandoned, ≤ ~100 étapes, liste
    /// entière à chaque appel (idempotent — l'agent garde sa liste et
    /// repousse tout). Persistée dans steps.json (sidecar, pattern
    /// pinned.json) et journalisée en event `steps` (live update +
    /// reconstruction à l'ouverture) — relue par session_info
    /// (`steps`).
    /// Réponse : `{steps: [..]}` — la liste normalisée stockée.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    SessionSetSteps {
        session: String,
        steps: Vec<SessionStep>,
    },
    /// Déclare le cwd « effectif » de la session (skill/outillage
    /// agent, `acctl cwd`) — typiquement le worktree dédié dans
    /// lequel l'agent travaille réellement alors que `meta.cwd` reste
    /// le workspace de spawn. Persisté dans meta.json
    /// (`reported_cwd`) ; `cwd: None` efface la déclaration.
    /// Consommé par term_open (repli sur `cwd` si absent/invalide) —
    /// les outils fichier restent bornés à `meta.cwd`.
    /// Réponse : `{cwd: <chemin|null>}` — la valeur stockée.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    SessionSetCwd {
        session: String,
        cwd: Option<String>,
    },
    /// Sysline injectée sur une session par un composant/outillage de
    /// confiance (ex. devin-quota-autopilot qui endort une session au
    /// seuil de quota) : une ligne `system` au journal, SANS toucher
    /// au process ni à l'état — safe sur une session "asleep", ne la
    /// réveille pas (contrairement à `send`/`peer_send`).
    /// `code` = clé i18n stable côté client (`sys_<code>`), `text` =
    /// repli lisible (vieux clients, recherche, MCP) ; `params`
    /// optionnel pour l'interpolation.
    /// Réponse : `{session}`. Extension additive : démons anciens →
    /// erreur « req inconnue » (le composant dégrade en log).
    SessionNotice {
        session: String,
        code: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
    },
    /// Tue l'agent et supprime la session + ses fichiers (journal/blobs).
    DeleteSession {
        session: String,
    },
    /// /clear — vide le journal et repart sur une session native neuve
    /// (session/new), même session AgentControl (id, titre, groupe, cwd).
    ClearSession {
        session: String,
    },
    /// Endort la session : le process agent est libéré mais la session
    /// native (et le journal) sont conservés — état persisté "asleep".
    /// Le prochain prompt (user ou peer) la réveille via session/load ;
    /// un resume explicite la réveille aussi. ≠ KillSession (crash-like :
    /// "dead" + pas de réveil implicite sur envoi user).
    /// `cancel_waiters` : annule aussi les waiters ac-wait vivants de la
    /// session — leur ping (`acctl send --steer`) réveillerait la
    /// session endormie. Pour un arrêt définitif (quota-autopilot
    /// `action=stop`) ; un sleep ordinaire garde ses waiters
    /// (`wait-asleep` = le ping la réveille, feature voulue).
    /// Additif : vieux démons ignorent le champ, vieux clients ne
    /// l'envoient jamais.
    SleepSession {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_waiters: Option<bool>,
    },
    /// Renomme la session (meta local + session/rename chez l'agent si dispo).
    RenameSession {
        session: String,
        title: String,
    },
    /// Assigne la session à un groupe nommé (None = retirer du groupe).
    SetSessionGroup {
        session: String,
        group: Option<String>,
    },
    /// Pose la surcharge d'organisation `display_parent` (arbre
    /// sidebar) — `spawned_by` (provenance) inchangé. `parent` :
    /// null = revenir au suivi de spawned_by, `""` = détachée (racine
    /// du compartiment), id = rattacher sous cette session (elle doit
    /// exister sur ce démon et ne pas créer de cycle d'affichage).
    /// Réponse : `{parent}` — la valeur stockée.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    SetSessionParent {
        session: String,
        parent: Option<String>,
    },
    /// Réponse à une permission ou une question (request_id de l'event).
    Respond {
        session: String,
        request_id: String,
        option_id: Option<String>,
        answer: Option<serde_json::Value>,
    },
    /// Lit un extrait de blob.
    GetBlob {
        session: String,
        blob: String,
        #[serde(default)]
        offset: u64,
        #[serde(default = "default_blob_limit")]
        limit: u64,
    },
    /// Tue le process agent (la session reste, reprenable).
    KillSession {
        session: String,
    },
    /// Ouvre un shell PTY sur l'hôte du démon, cwd = workspace de la
    /// session. Réponse : `{term, cwd}`. La sortie arrive en pushes
    /// `{push:"term_data", term, data:base64}` et la fin en
    /// `{push:"term_exit", term, code:i64|null}`.
    /// Cycle de vie borné à la connexion : le PTY est tué si elle tombe.
    /// `term` optionnel = id choisi par le client : si l'appel abandonne
    /// (timeout/coupure) alors que le démon a spawné, `term_close` peut
    /// tuer l'orphelin — impossible avec un id serveur jamais reçu.
    /// Champ ignoré par les démons anciens (dégradation douce : l'id
    /// renvoyé est alors serveur-généré et le close anti-orphelin no-op).
    /// Le spawn est dispatché en tâche par la couche connexion (le
    /// fork/exec ne doit pas geler sa boucle de lecture) ; les autres
    /// requêtes terminal restent inline — ordre des inputs garanti.
    TermOpen {
        session: String,
        cols: u16,
        rows: u16,
        #[serde(default)]
        term: Option<String>,
    },
    /// Octets vers le PTY (saisie clavier, coller…) — `data` en base64.
    TermInput {
        term: String,
        data: String,
    },
    TermResize {
        term: String,
        cols: u16,
        rows: u16,
    },
    TermClose {
        term: String,
    },
    /// Registre PR ↔ session : liste, filtrable par session.
    PrList {
        #[serde(default)]
        session: Option<String>,
    },
    /// Variante paginée de PrList — même motif que ListSessionsPage :
    /// le registre complet dépassait 1,9 Mo en une seule ligne NDJSON
    /// sur les grosses instances, ce qui saturait le lien et déclenchait
    /// des retry storms (item #367). Réponse
    /// `{"prs": [...], "next_offset": n|null, "total": t, "version": v}`
    /// ; `if_version` = version d'un fetch précédent → `{"unchanged":
    /// true}` quand rien n'a bougé (registre + reviews natives). Requête
    /// inconnue des vieux démons (`parse: unknown variant`) → le client
    /// retombe sur PrList (réponse unique).
    PrListPage {
        #[serde(default)]
        session: Option<String>,
        /// Taille de page indicative (défaut côté démon : 50, plafond
        /// 200) — la page est aussi bornée en octets (~48 Kio) pour
        /// rester sous le cap de frame protocole (#415) quelle que
        /// soit la taille des entrées.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        /// Décalage dans la liste (plus récent d'abord).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        /// `version` renvoyée par un fetch précédent — inchangée →
        /// réponse `{"unchanged": true}` sans sérialiser les entrées.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_version: Option<String>,
    },
    /// Upsert manuel d'une entrée (champs Some écrasent, None conservent —
    /// `session` requis pour une entrée nouvelle). Prime sur `via: detected`.
    /// `forge`/`host`/`change_id`/`url` adressent les forges non-GitHub
    /// (défauts : github / github.com). Un Change-Id seul (repo vide,
    /// pr 0) adresse un change Gerrit non résolu.
    PrTrack {
        #[serde(default)]
        session: Option<String>,
        repo: String,
        pr: u64,
        #[serde(default)]
        forge: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        change_id: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        note: Option<String>,
        /// Compteur d'échecs de sync à écrire tel quel (résultat d'un
        /// `pr sync` côté acctl — 0 = vu live). None = inchangé.
        #[serde(default)]
        sync_fails: Option<u32>,
        /// État de review forge à écrire ("" efface — valeur calculée
        /// par le sync, jamais une saisie manuelle).
        #[serde(default)]
        review: Option<String>,
        /// État CI forge à écrire ("" efface — même convention).
        #[serde(default)]
        ci: Option<String>,
    },
    PrUntrack {
        repo: String,
        pr: u64,
        #[serde(default)]
        forge: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        change_id: Option<String>,
    },
    /// Forges de review actives (détection + sync) — effective set :
    /// github/gitlab.com implicites + `[[forges]]` de config.toml.
    /// Réponse : `[{type, hosts: [{host, token_env?}]}]` — `token_env`
    /// est le NOM d'une variable d'environnement, jamais un secret.
    ForgeList {},
    /// Resynchronise les statuts du registre PR depuis les forges live
    /// (gh pour github, REST gitlab/gerrit — même logique que
    /// `acctl pr sync`, appliquée côté démon). Throttlé : un appel dans
    /// la foulée d'un sync récent répond `throttled`, un sync déjà en
    /// vol répond `running`. Réponse :
    /// `{synced, checked, updated, notes[]}` ou `{synced:false, running|
    /// throttled: true}`.
    PrSync {},
    /// Composants managés (docs/components-integration.md §2.3) :
    /// liste name/kind/state/pid/autostart/health/uptime/restarts/
    /// last_exit/description/source.
    ListComponents,
    /// Spec complète + état détaillé d'un composant.
    ComponentInfo {
        name: String,
    },
    /// Cycle de vie — `process` managés seulement : internal/external/
    /// tool sont refusés (pas de process à piloter). Réponse {name,state}.
    ComponentStart {
        name: String,
    },
    ComponentStop {
        name: String,
    },
    ComponentRestart {
        name: String,
    },
    /// Tail paginé du log `<root>/components/<name>.log` : `offset`
    /// (absent = dernière page) + `limit` (défaut 64 Kio, cap 256 Kio) →
    /// {data(b64), offset, size, truncated} (`truncated` = il reste
    /// des octets en amont de la tranche renvoyée).
    ComponentLogs {
        name: String,
        #[serde(default)]
        offset: Option<u64>,
        #[serde(default)]
        limit: Option<u64>,
    },
    /// Édition : insère/remplace la spec d'un composant déclaré —
    /// `name` doit valoir `spec.name` ; réécriture atomique de
    /// components.toml. Un `process` vivant garde la spec avec
    /// laquelle il a été lancé jusqu'au prochain (re)start, explicite
    /// ou supervisé — la spec rechargée s'applique alors.
    ComponentUpsert {
        name: String,
        spec: ComponentSpec,
    },
    /// Retire une spec déclarée (un `process` vivant est arrêté
    /// proprement d'abord). Les `internal`, déclarés en code, sont
    /// inatteignables → « composant inconnu ».
    ComponentRemove {
        name: String,
    },
    /// Catalogue embarqué (§2.5) : métadonnées + `installed`/`version`
    /// détectés + `latest_version`/`latest_notes` upstream — cache
    /// ~5 min, `refresh:true` force le refetch ; échec réseau → champs
    /// null, jamais d'erreur.
    ComponentCatalog {
        #[serde(default)]
        refresh: Option<bool>,
    },
    /// Exécute la recette d'une entrée catalogue (steps auditées :
    /// `run` argv fixe, `write_file` borné HOME, `upsert_spec`…) →
    /// {installed, name, state, notes, config_required}. `params` porte
    /// les valeurs collectées côté client (dialogue des params
    /// déclarés par l'entrée) — validées avant la recette, rendues
    /// dans la config du composant quand les requis sont remplis.
    ComponentInstall {
        name: String,
        #[serde(default)]
        params: Option<std::collections::HashMap<String, String>>,
    },
    /// Édite les paramètres déclarés d'un composant (la seule surface
    /// de config utilisateur — cf. `spec.params_schema`) : fusion dans
    /// `spec.params` (une valeur vide retire la clé), validation par
    /// type/regex/choix, réécriture de components.toml, re-rendu de la
    /// config managée puis restart si le `process` tourne. Réponse :
    /// `{name, state, params(masqués), config_required, rendered,
    /// restarted}`.
    ComponentSetParams {
        name: String,
        params: std::collections::HashMap<String, String>,
    },
    /// Exécute une requête de données déclarée sur le composant —
    /// `spec.queries[query]` en argv direct, jamais de shell (le
    /// composant expose ses données auditées : ex.
    /// `agentbacklog --list --json`). Réponse :
    /// `{code, data(b64), offset, size, next_offset, truncated,
    /// stderr?(b64)}` ; absent = composant ou query inconnue → erreur.
    /// La sortie est paginée en tranches bornées (`offset`/`limit`,
    /// chunk ~40 Kio) : au-delà de `QUERY_MAX` côté démon le stdout
    /// reste tronqué (`truncated: true`, `next_offset: null`).
    ComponentQuery {
        name: String,
        query: String,
        /// Fenêtre de stdout à renvoyer (défaut 0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        /// Taille de tranche (défaut et plafond côté démon : ~40 Kio —
        /// une frame NDJSON reste sous le cap protocole #415).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
    /// Page d'un jeu de choix `enum` de `params_schema` — sert les
    /// `choice_sets` marqués `external` par `component_info` proto ≥
    /// CLIENT_PROTO_COMPONENTS_LITE (#465 : un catalogue dynamique de
    /// 1000+ modèles dépassait le cap de frame). `key` = clé du param
    /// déclarant le choix (stable, contrairement à l'id de set
    /// factorisé). Réponse :
    /// `{choices, choice_labels, next_offset, total}` — `choices` et
    /// `choice_labels` sont des pages alignées (même offset/limit).
    ComponentChoices {
        name: String,
        key: String,
        /// Rang de départ dans les choix (défaut 0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        /// Nombre max de choix par page (défaut/plafond côté démon —
        /// la page est aussi bornée en octets sous MAX_FRAME_BYTES).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Token de vue plugin éphémère (option B — vue en iframe
    /// sandboxée servie par le démon) : émis pour `name`, TTL ~5 min,
    /// scopé au composant, exigé par la route HTTP `/plugin/<name>/`
    /// (auth propre — jamais le `web.token` global) et renvoyé au
    /// plugin par le bridge postMessage `ready`. Le composant doit
    /// déclarer une vue (`spec.view_dir` ou convention
    /// `components/<name>/web/`). Réponse :
    /// `{component, token, ttl_s}`.
    PluginViewToken {
        name: String,
    },
    /// Protection quota Devin par session — toggle UI (#544) au-dessus
    /// du composant `devin-quota-autopilot` : `mode` absent = lecture
    /// de l'état, `"off"|"fallback"|"stop"` = armement/désarmement.
    /// Le démon gère toute la plomberie (installation + démarrage du
    /// composant, enrôlement/désenrôlement de la chaîne de la session
    /// dans sa config) — l'utilisateur ne voit jamais le panneau
    /// composants. Réponse : `{supported, eligible, mode, chain_state,
    /// managed, chain:{action,state,at_pct,premium,fallback}?,
    /// component:{installed,state,version}, stop_supported,
    /// stop_reason?}` — `mode` = "off" | action de la
    /// chaîne courante ("fallback"|"stop") ; `managed` distingue une
    /// chaîne posée par cet RPC d'une chaîne configurée à la main
    /// (jamais écrasée : Set sur chaîne étrangère → erreur).
    /// Extension additive : démons anciens → erreur « req inconnue ».
    QuotaProtection {
        session: String,
        /// Absent = get ; présent = set ("off" retire la chaîne).
        #[serde(default)]
        mode: Option<String>,
    },
    /// Bascule à chaud l'orchestrateur backlog natif (composant interne
    /// `backlog-orchestrator`, section `[backlog_orchestrator]` de
    /// config.toml pour l'activation par défaut) — bascule runtime
    /// seulement, la config n'est pas réécrite. Réponse :
    /// `{enabled, status}` — status = instantané exposé aussi dans
    /// `ListComponents`/`ComponentInfo`.
    OrchestratorSet {
        enabled: bool,
    },
    /// Lecture/édition à chaud de la config de l'orchestrateur backlog.
    /// `patch` absent = get → `{config, status}` ; `patch` présent =
    /// merge partiel validé par champ (clés = celles de
    /// `[backlog_orchestrator]` ; valeurs en JSON natif ou forme chaîne
    /// « "60" »/« "on" »/« Repo=/cwd,… » — les deux convergent sur la
    /// même validation) puis la section config.toml est réécrite
    /// (survit aux redémarrages) → `{config, applied, persisted,
    /// status}`. Application : au prochain tick (max_workers, poll_secs,
    /// nudge_cooldown, flags, group) ou au prochain spawn (agent, mode,
    /// model, thought_level, prompts, repo_workspaces, workspace) —
    /// `enabled` posé ici est persisté ET appliqué au runtime (à la
    /// différence d'`OrchestratorSet`, runtime seul). Extension
    /// additive : démons anciens → erreur « req inconnue », pas de
    /// coupure protocole.
    OrchestratorConfig {
        #[serde(default)]
        patch: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    },
    /// Spawn d'un « Manager » pour le workspace routé `repo` (feature
    /// d'intendance backlog : le client le propose quand le composant
    /// `agentbacklog` + l'orchestrateur sont actifs — cf.
    /// `orchestrator.workspaces` dans le status). Idempotent : un
    /// Manager vivant pour ce repo est renvoyé tel quel. Réponse :
    /// `{session, repo, cwd, title, existing}`.
    ManagerSpawn {
        repo: String,
    },
    /// Métriques backlog : série temporelle échantillonnée par le tick
    /// de l'orchestrateur natif (`~/.agentbacklog/metrics.jsonl`) +
    /// agrégats calculés à la volée sur les timestamps des items
    /// AgentBacklog. `window` : "24h"|"7d"|"30d"|"all" (défaut "7d").
    /// Réponse : `{window, since, generated_at, samples, aggregates,
    /// aggregates_prev, sample_count, corrupt_lines}` — lead time
    /// moyen/médian, attente file, items terminés/jour, pic de
    /// workers ; `aggregates_prev` = mêmes agrégats sur la fenêtre
    /// précédente de même durée (null pour "all") — sert aux
    /// tendances des cartes. Extension additive : démons anciens →
    /// erreur « req inconnue », pas de coupure protocole.
    BacklogMetrics {
        #[serde(default)]
        window: Option<String>,
    },
    /// Statistiques d'usage agrégées PAR JOUR (usage.rs) : durée
    /// active (intervalles « working »/« compacting » dérivés des
    /// StatusChanged — waiting_input exclu, l'agent y attend
    /// l'utilisateur),
    /// messages, sessions et coûts par devise — par agent puis par
    /// modèle quand le journal le permet (config_options historique,
    /// params.model des syslines `config_snapshot` depuis #523). Le démon
    /// scanne les journaux de façon incrémentale et persiste les
    /// agrégats (`usage_stats.json`) : l'historique survit à la
    /// suppression des sessions et à la compaction des journaux.
    /// `days` = profondeur de fenêtre en jours (défaut 30, plafond
    /// 366) ; `before` = borne haute EXCLUSIVE « AAAA-MM-JJ » pour
    /// paginer vers l'arrière dans la fenêtre ; `limit` = nombre max
    /// de jours par page (défaut 31, plafond 92 — la réponse reste
    /// sous le cap de frame quelle que soit la cardinalité
    /// agents×modèles). Réponse `{days, next_before, window_days,
    /// generated_at}` — chaque jour : `{date, sessions, active_secs,
    /// user_messages, agent_messages, costs, by_agent}` où `costs` et
    /// les coûts par agent/modèle sont des maps devise→montant
    /// (jamais additionnées entre devises hétérogènes). Extension
    /// additive : démons anciens → erreur « req inconnue ».
    UsageStats {
        #[serde(default)]
        days: Option<u32>,
        #[serde(default)]
        before: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Tail incrémental du journal du démon (`<root>/logs/
    /// daemon.log.<date>` — rotation quotidienne) pour le panneau logs
    /// live du client : `file` = nom renvoyé par l'appel précédent
    /// (changement = rotation jour → la réponse taille le NOUVEAU
    /// fichier), `offset` = position octet dans ce fichier, `limit` =
    /// fenêtre max par appel (défaut 64 Kio, cap 256 Kio). Réponse
    /// `{file, offset, data, size}` — `data` = lignes complètes UTF-8
    /// (une ligne partielle en fin de fichier est retenue jusqu'au
    /// prochain poll). `file` absent ≠ nom courant ou `offset` > taille
    /// → dernière page bornée par `limit`. Les octets du fichier
    /// remplacé entre deux polls d'une rotation sont perdus (le fichier
    /// daté est clos — pas de rattrapage multi-fichiers). Extension
    /// additive : démons anciens → erreur « req inconnue ».
    DaemonLogTail {
        #[serde(default)]
        file: Option<String>,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        limit: Option<u64>,
    },
    DaemonStatus,
    /// Auto-update du démon vers la release `version` demandée par le
    /// client (ex. "0.5.0" → tag v0.5.0 — jamais « latest » : le démon
    /// doit coller à la version du client, pas la dépasser). Le démon
    /// télécharge `agentcontrol-server-<arch>-linux.tar.gz`, remplace
    /// ses binaires (démon + adaptateurs `acp-*`, rename atomique)
    /// puis sort pour être relancé par
    /// son superviseur — le marqueur pid conservé déclenche la reprise
    /// auto des sessions au boot. Réponse : `{updated, path,
    /// restarting}` — `restarting:false` = binaire remplacé mais aucun
    /// superviseur détecté (restart manuel requis). `"latest"`/`""`
    /// (acctl sans arg) résout la dernière release publiée ; si elle
    /// n'est pas plus récente que le binaire courant, réponse
    /// `{noop: true, version, current, restarting:false}` sans update.
    UpdateDaemon {
        version: String,
    },
    /// Rollback du démon vers un binaire MIS EN CACHE par les updates
    /// précédentes (`agentcontrol-versions/<ver>/` à côté de l'exe —
    /// les N dernières versions sont conservées, ~3). Zéro réseau :
    /// la remise en place est un rename atomique puis la même sortie
    /// supervisée que `update_daemon`. `version` absent/vide = la
    /// plus récente version cachée STRICTEMENT inférieure à la
    /// courante ; une version demandée absente du cache → erreur
    /// listant les versions disponibles (pour une version jamais
    /// vue localement, `update_daemon` avec son tag explicite reste
    /// le chemin — il télécharge la release publiée). Réponse :
    /// `{rolled_back, path, restarting}`. Extension additive : démons
    /// anciens → erreur « req inconnue ».
    RollbackDaemon {
        #[serde(default)]
        version: Option<String>,
    },
    /// Redémarrage à la demande du démon (#432) : même issue que la fin
    /// d'`update_daemon`/`rollback_daemon` — sortie sèche sous
    /// superviseur, ou restarter détaché armé puis exit. Sert à
    /// débloquer l'état « binaire déjà remplacé, restart en attente »
    /// (exposé par `daemon_status.pending_restart`) sans passer par une
    /// nouvelle update — et à redémarrer un démon sain. Le process
    /// coupe les sessions actives quelques secondes : elles reprennent
    /// au boot (reprise auto). Réponse `{restarting, restart, path}` —
    /// `restarting:false` = même le helper n'a pas pu être armé
    /// (restart manuel requis). Extension additive : démons anciens →
    /// erreur « req inconnue ».
    RestartDaemon,
    /// Régénère `daemon.token` (32 octets aléatoires, écriture atomique
    /// mode 0600) et révoque les connexions TCP ouvertes — elles
    /// devront se ré-authentifier avec le nouveau jeton. Réservé aux
    /// connexions déjà authentifiées (socket Unix — pas d'auth — ou
    /// TCP authentifiée) : un appelant non authentifié ne peut jamais
    /// atteindre ce handler, la conn TCP est refermée avant le dispatch.
    /// Réponse `{rotated:true}` — le jeton lui-même n'est JAMAIS
    /// renvoyé par RPC (il se lit dans le fichier, 0600, côté admin).
    /// Extension additive : démons anciens → erreur « req inconnue ».
    TokenRotate,
    /// Moissonne les capacités d'un profil agent par un spawn jetable
    /// (initialize + session/new dans un cwd scratch, drain bref des
    /// notifications, kill) puis met à jour le cache `agent_caps.json`
    /// et les sessions du profil (meta + push ConfigOptions). Cher —
    /// un spawn d'agent complet : réservé à une action explicite
    /// (bouton refresh du client), jamais en boucle. Réponse :
    /// `{agent, caps, sessions:[ids rafraîchis]}`. Extension additive :
    /// démons anciens → erreur « req inconnue ».
    RefreshAgentCaps {
        agent: String,
    },
    /// Provisionne l'adaptateur ACP d'un agent du registre
    /// (agents_auto) côté démon — exécute les commandes d'installation
    /// déclarées (`npm i -g …`, dans le HOME de l'utilisateur, jamais
    /// de sudo, timeout borné ; `unavailable.installable` de
    /// list_agents annonce la capacité). Déclenché par l'utilisateur
    /// (bouton « installer » du dialogue nouvelle session,
    /// `acctl agents install <id>`). No-op `{already:true}` quand un
    /// adaptateur est déjà résolvable ; les candidates sont essayées
    /// dans l'ordre jusqu'à ce qu'un binaire du profil resolve.
    /// Réponse : `{agent, installed, already?, command?, resolved?}`.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    InstallAgentAdapter {
        agent: String,
    },
    /// Diagnostic « pourquoi cet agent n'est pas disponible »
    /// (item #528) — la réponse à « j'ai installé codex, AC dit non
    /// installé » SANS bidouiller les logs : pour chaque profil
    /// (ou `agent` seul), les dossiers PATH fouillés, chaque binaire
    /// cherché (commandes du profil + binaires `detect` du registre)
    /// avec son chemin résolu ou null, la raison de l'indisponibilité
    /// (`cli_missing` | `adapter_missing` | `command_missing`), les
    /// commandes d'installation connues et le hint. Les résolutions
    /// sont à chaud (pas de cache TTL) — l'état affiché est celui de
    /// l'instant de l'appel. Réponse : `{dirs, profiles:[…]}`.
    /// Extension additive : démons anciens → erreur « req inconnue »
    /// (le client/acctl retombe sur list_agents).
    AgentsDoctor {
        /// Restreint le diagnostic à un profil — absent = tous.
        #[serde(default)]
        agent: Option<String>,
    },
    /// Verdict de review de PR rendu en A2A par la session reviewer
    /// (pont MCP `agentcontrol_report_verdict`) : push direct au démon,
    /// qui poste lui-même le commentaire GitHub — la sortie de review
    /// ne dépend plus du scan de journal à idle. Réservé aux sessions
    /// dont `origin` = `feature:pr-review` avec une review `running`
    /// enregistrée ; `verdict` ∈ `APPROVED` | `CHANGES_REQUESTED`,
    /// `body` = corps du commentaire de review. Extension additive :
    /// démons anciens → erreur « req inconnue », le bloc journal reste
    /// le filet de secours.
    ReviewReport {
        session: String,
        verdict: String,
        body: String,
    },
    /// Demande INTERNE de review de PR (acctl `pr review`, tool MCP
    /// `agentcontrol_request_review`, futur bouton client) : injecte
    /// une demande dans la MÊME file que le trigger commentaire
    /// `/mr review` — mêmes gardes (`pr_review`, pool
    /// `pr_review_max_parallel`, `pr_rereview`, retries bornés,
    /// worktree au head courant) et même verdict `## Verdict:` posté
    /// par le démon sur GitHub (la preuve de merge ne change pas).
    /// `session` = demandeur A2A (None = utilisateur/acctl → pas de
    /// notification verdict) ; `repo` = `owner/name`, `pr` = numéro.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    PrReviewRequest {
        #[serde(default)]
        session: Option<String>,
        repo: String,
        pr: u64,
    },
    /// Demande de revue LOCALE générique (file `review-queue` du
    /// démon — indépendante du pipeline `/mr review`/PR) : un agent
    /// (ou l'utilisateur via `acctl review request`) demande la revue
    /// d'une branche ou d'un diff à cheval sur plusieurs dépôts
    /// locaux. `session` = demandeur A2A (None = utilisateur/acctl →
    /// pas de notification du résultat) ; `repos` = checkout(s)
    /// locaux `{path, branch?, base?}` — `branch` vide = branche
    /// courante du checkout, `base` vide = base par défaut du
    /// reviewer. La file gère session-par-thread (réutilisée entre
    /// rounds), compact-first, slot sémaphore et reaper forge.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    ReviewQueueRequest {
        #[serde(default)]
        session: Option<String>,
        repos: Vec<ReviewRepoSpec>,
        #[serde(default)]
        instructions: Option<String>,
    },
    /// État de la file de reviews locales : threads (session reviewer
    /// par couple [repo,branche] canonique), requêtes et configuration
    /// effective — lecture seule, pour `acctl review status` et le
    /// futur panneau client. Extension additive : démons anciens →
    /// erreur « req inconnue ».
    ReviewQueueStatus {},
    /// Santé d'auth d'un profil agent sur l'hôte du démon : sonde la
    /// commande de statut du driver (`claude auth status --json`,
    /// `codex login status`…) avec un timeout borné. Réponse :
    /// `{agent, supported, tool?, logged_in?, detail?, manual?,
    /// checked_at}` — `supported:false` + `manual` quand aucun driver
    /// ne pilote ce CLI (repli : la commande exacte à taper dans le
    /// terminal intégré). `logged_in` null = sonde muette (CLI absent
    /// ou sortie imprévisible). Jamais de secret dans la réponse.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    AuthAgentStatus {
        agent: String,
    },
    /// Démarre un flux de login guidé pour un profil agent (item #402)
    /// — le credential vit sur l'hôte du démon, strictement comme un
    /// login manuel. Réponse immédiate : `{auth, agent, supported,
    /// mode?, manual?}` — `supported:false` = rien de pilotable, le
    /// client affiche `manual`. Ensuite le flux pousse des frames
    /// `{push:"auth_event", auth, kind, …}` sur la connexion
    /// demandeuse : `output` (ligne stdout/stderr assainie), `url`
    /// (URL OAuth à ouvrir côté client), `prompt` (saisie attendue :
    /// `code`|`api_key`), `state` (`done`|`failed`|`cancelled`,
    /// `detail?`). `method` optionnel : "oauth" | "api_key" |
    /// "setup_token" (claude : token longue durée persisté en
    /// `CLAUDE_CODE_OAUTH_TOKEN`, #480 — pilote le choix quand le
    /// driver expose plusieurs voies). Un seul flux vivant par
    /// agent : un second start sur le MÊME mode répond
    /// `already_running` avec l'id du flux existant ; sur un AUTRE
    /// mode il est refusé (`reason:"flow_running"` +
    /// `running_mode`) — jamais de rattachement silencieux.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    AuthAgentLogin {
        agent: String,
        #[serde(default)]
        method: Option<String>,
    },
    /// Soumet une saisie au flux d'auth (`auth` = id du start). Pour
    /// claude : le code OAuth collé depuis le navigateur ; pour codex
    /// : la clé API. La valeur n'est JAMAIS journalisée (ni journal
    /// session, ni log démon) — elle part directement sur le stdin du
    /// process de login. Réponse `{state}` = état après soumission.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    AuthAgentInput {
        auth: String,
        input: String,
    },
    /// Instantané d'un flux d'auth (reconnexion / sondage) :
    /// `{auth, agent, state, url?, prompt?, detail?, manual?}`.
    /// Extension additive : démons anciens → erreur « req inconnue ».
    AuthAgentGet {
        auth: String,
    },
    /// Annule un flux d'auth (tue le process de login). Réponse
    /// `{ok}`. Extension additive : démons anciens → erreur
    /// « req inconnue ».
    AuthAgentCancel {
        auth: String,
    },
    /// Lecture/édition à chaud de la config `review_queue`
    /// (section `[review_queue]` de config.toml — même mécanique que
    /// `OrchestratorConfig`) : `patch` absent = get → `{config,
    /// status}` ; `patch` présent = merge validé puis section
    /// réécrite (survit aux redémarrages) → `{config, applied,
    /// persisted, status}`. Extension additive : démons anciens →
    /// erreur « req inconnue ».
    ReviewQueueConfig {
        #[serde(default)]
        patch: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    },
    /// Force une passe du reaper de la file de reviews locales
    /// (suppression des sessions reviewer dont les MR/PR sont clos
    /// ou dont l'idle dépasse le TTL) — le tick périodique fait la
    /// même chose ; RPC = déclenchement manuel / test. Réponse :
    /// `{reaped: [thread_id…], checked}`.
    ReviewQueueReap {},
}

/// Un dépôt local visé par une revue de la file `review-queue` :
/// checkout + branche relue + base de diff optionnelle.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewRepoSpec {
    /// Chemin absolu (ou `~`/`$VAR` — expansé côté démon) du
    /// checkout git à reviewer.
    pub path: String,
    /// Branche à reviewer — vide/absent = branche courante du
    /// checkout (`git rev-parse --abbrev-ref HEAD`).
    #[serde(default)]
    pub branch: Option<String>,
    /// Base du diff — vide/absent = base par défaut du reviewer
    /// (`origin/HEAD` quand il résout).
    #[serde(default)]
    pub base: Option<String>,
}

impl ReqKind {
    /// Nom du variant — pour les logs (`debug!`), sans sérialiser le payload
    /// (qui peut contenir des prompts/texte volumineux ou sensibles).
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Auth { .. } => "auth",
            Self::NewSession { .. } => "new_session",
            Self::ResumeSession { .. } => "resume_session",
            Self::ListNativeSessions { .. } => "list_native_sessions",
            Self::ForkSession { .. } => "fork_session",
            Self::AttachSession { .. } => "attach_session",
            Self::ListSessions => "list_sessions",
            Self::ListSessionsPage { .. } => "list_sessions_page",
            Self::ListSessionsDelta { .. } => "list_sessions_delta",
            Self::ListAgents => "list_agents",
            Self::AgentCaps { .. } => "agent_caps",
            Self::ModelCosts { .. } => "model_costs",
            Self::ModelCatalog { .. } => "model_catalog",
            Self::Send { .. } => "send",
            Self::PeerSend { .. } => "peer_send",
            Self::PeerSpawn { .. } => "peer_spawn",
            Self::ReadFile { .. } => "read_file",
            Self::WriteFile { .. } => "write_file",
            Self::ListDir { .. } => "list_dir",
            Self::DeletePath { .. } => "delete_path",
            Self::CreatePath { .. } => "create_path",
            Self::FindFiles { .. } => "find_files",
            Self::DownloadPath { .. } => "download_path",
            Self::WatchDir { .. } => "watch_dir",
            Self::UnwatchDir { .. } => "unwatch_dir",
            Self::QueueList { .. } => "queue_list",
            Self::QueueEdit { .. } => "queue_edit",
            Self::QueueDrop { .. } => "queue_drop",
            Self::QueuePromote { .. } => "queue_promote",
            Self::QueueSteer { .. } => "queue_steer",
            Self::QueueClear { .. } => "queue_clear",
            Self::QueueGet { .. } => "queue_get",
            Self::Events { .. } => "events",
            Self::SearchEvents { .. } => "search_events",
            Self::FirstPost { .. } => "first_post",
            Self::PinMessage { .. } => "pin_message",
            Self::UnpinMessage { .. } => "unpin_message",
            Self::ListPinned { .. } => "list_pinned",
            Self::Subscribe { .. } => "subscribe",
            Self::Cancel { .. } => "cancel",
            Self::SessionInfo { .. } => "session_info",
            Self::SessionCatalogs { .. } => "session_catalogs",
            Self::SetMode { .. } => "set_mode",
            Self::SetModel { .. } => "set_model",
            Self::SetAdvisor { .. } => "set_advisor",
            Self::SetConfigOption { .. } => "set_config_option",
            Self::SessionSetSteps { .. } => "session_set_steps",
            Self::SessionSetCwd { .. } => "session_set_cwd",
            Self::SessionNotice { .. } => "session_notice",
            Self::DeleteSession { .. } => "delete_session",
            Self::ClearSession { .. } => "clear_session",
            Self::SleepSession { .. } => "sleep_session",
            Self::RenameSession { .. } => "rename_session",
            Self::SetSessionGroup { .. } => "set_session_group",
            Self::SetSessionParent { .. } => "set_session_parent",
            Self::Respond { .. } => "respond",
            Self::GetBlob { .. } => "get_blob",
            Self::KillSession { .. } => "kill_session",
            Self::TermOpen { .. } => "term_open",
            Self::TermInput { .. } => "term_input",
            Self::TermResize { .. } => "term_resize",
            Self::TermClose { .. } => "term_close",
            Self::PrList { .. } => "pr_list",
            Self::PrListPage { .. } => "pr_list_page",
            Self::PrTrack { .. } => "pr_track",
            Self::PrUntrack { .. } => "pr_untrack",
            Self::ForgeList {} => "forge_list",
            Self::PrSync {} => "pr_sync",
            Self::ListComponents => "list_components",
            Self::ComponentInfo { .. } => "component_info",
            Self::ComponentStart { .. } => "component_start",
            Self::ComponentStop { .. } => "component_stop",
            Self::ComponentRestart { .. } => "component_restart",
            Self::ComponentLogs { .. } => "component_logs",
            Self::ComponentUpsert { .. } => "component_upsert",
            Self::ComponentRemove { .. } => "component_remove",
            Self::ComponentCatalog { .. } => "component_catalog",
            Self::ComponentInstall { .. } => "component_install",
            Self::ComponentSetParams { .. } => "component_set_params",
            Self::ComponentQuery { .. } => "component_query",
            Self::ComponentChoices { .. } => "component_choices",
            Self::PluginViewToken { .. } => "plugin_view_token",
            Self::QuotaProtection { .. } => "quota_protection",
            Self::OrchestratorSet { .. } => "orchestrator_set",
            Self::OrchestratorConfig { .. } => "orchestrator_config",
            Self::ManagerSpawn { .. } => "manager_spawn",
            Self::BacklogMetrics { .. } => "backlog_metrics",
            Self::UsageStats { .. } => "usage_stats",
            Self::DaemonLogTail { .. } => "daemon_log_tail",
            Self::DaemonStatus => "daemon_status",
            Self::UpdateDaemon { .. } => "update_daemon",
            Self::RollbackDaemon { .. } => "rollback_daemon",
            Self::RestartDaemon => "restart_daemon",
            Self::TokenRotate => "token_rotate",
            Self::RefreshAgentCaps { .. } => "refresh_agent_caps",
            Self::InstallAgentAdapter { .. } => "install_agent_adapter",
            Self::AgentsDoctor { .. } => "agents_doctor",
            Self::ReviewReport { .. } => "review_report",
            Self::PrReviewRequest { .. } => "pr_review_request",
            Self::ReviewQueueRequest { .. } => "review_queue_request",
            Self::ReviewQueueStatus {} => "review_queue_status",
            Self::ReviewQueueConfig { .. } => "review_queue_config",
            Self::ReviewQueueReap {} => "review_queue_reap",
            Self::AuthAgentStatus { .. } => "auth_agent_status",
            Self::AuthAgentLogin { .. } => "auth_agent_login",
            Self::AuthAgentInput { .. } => "auth_agent_input",
            Self::AuthAgentGet { .. } => "auth_agent_get",
            Self::AuthAgentCancel { .. } => "auth_agent_cancel",
        }
    }
}

/// Toutes les méthodes RPC connues de ce build — la liste complète des
/// variants `ReqKind` (miroir de `kind_name`, gardée synchronisée par
/// `rpc_methods_wire` dans tests.rs). Annoncée par `daemon_status`
/// (`methods`) : le client gate chaque feature récente sur la présence
/// de sa méthode au lieu de découvrir « unknown variant » à l'appel —
/// mur des versions mixtes (#459). Additive : les vieux démons n'ont
/// pas ce champ et les vieux clients ignorent le leur.
pub const RPC_METHODS: &[&str] = &[
    "auth",
    "new_session",
    "resume_session",
    "list_native_sessions",
    "fork_session",
    "attach_session",
    "list_sessions",
    "list_sessions_page",
    "list_sessions_delta",
    "list_agents",
    "agent_caps",
    "model_costs",
    "model_catalog",
    "send",
    "peer_send",
    "peer_spawn",
    "read_file",
    "write_file",
    "list_dir",
    "delete_path",
    "create_path",
    "find_files",
    "download_path",
    "watch_dir",
    "unwatch_dir",
    "queue_list",
    "queue_edit",
    "queue_drop",
    "queue_promote",
    "queue_steer",
    "queue_clear",
    "queue_get",
    "events",
    "search_events",
    "first_post",
    "pin_message",
    "unpin_message",
    "list_pinned",
    "subscribe",
    "cancel",
    "session_info",
    "session_catalogs",
    "set_mode",
    "set_model",
    "set_advisor",
    "set_config_option",
    "session_set_steps",
    "session_set_cwd",
    "session_notice",
    "delete_session",
    "clear_session",
    "sleep_session",
    "rename_session",
    "set_session_group",
    "set_session_parent",
    "respond",
    "get_blob",
    "kill_session",
    "term_open",
    "term_input",
    "term_resize",
    "term_close",
    "pr_list",
    "pr_list_page",
    "pr_track",
    "pr_untrack",
    "forge_list",
    "pr_sync",
    "list_components",
    "component_info",
    "component_start",
    "component_stop",
    "component_restart",
    "component_logs",
    "component_upsert",
    "component_remove",
    "component_catalog",
    "component_install",
    "component_set_params",
    "component_query",
    "component_choices",
    "plugin_view_token",
    "quota_protection",
    "orchestrator_set",
    "orchestrator_config",
    "manager_spawn",
    "backlog_metrics",
    "usage_stats",
    "daemon_log_tail",
    "daemon_status",
    "update_daemon",
    "rollback_daemon",
    "restart_daemon",
    "token_rotate",
    "refresh_agent_caps",
    "install_agent_adapter",
    "agents_doctor",
    "review_report",
    "pr_review_request",
    "review_queue_request",
    "review_queue_status",
    "review_queue_config",
    "review_queue_reap",
    "auth_agent_status",
    "auth_agent_login",
    "auth_agent_input",
    "auth_agent_get",
    "auth_agent_cancel",
];

// ---------------------------------------------------------------------------
// Forges de review — conventions partagées démon ↔ acctl
// ---------------------------------------------------------------------------

/// Hôte implicite d'une forge — "" (entrée legacy) se résout là.
/// Gerrit et git nu n'ont pas d'hôte implicite : toujours déclarés
/// via `[[forges]]`.
pub fn forge_default_host(forge: &str) -> &'static str {
    match forge_kind(forge) {
        "gitlab" => "gitlab.com",
        "gerrit" | "git" => "",
        _ => "github.com",
    }
}

/// Forge normalisée d'une entrée : "" (legacy) → "github".
pub fn forge_kind(forge: &str) -> &str {
    if forge.is_empty() {
        "github"
    } else {
        forge
    }
}

/// URL canonique web d'une référence — lien d'ouverture côté client.
/// Gerrit sans numéro : URL de recherche du Change-Id. Git nu : pas
/// de référence forge, lien vers le projet.
pub fn forge_url(forge: &str, host: &str, repo: &str, pr: u64, change_id: Option<&str>) -> String {
    match forge_kind(forge) {
        "gitlab" => format!("https://{host}/{repo}/-/merge_requests/{pr}"),
        "gerrit" => {
            if pr > 0 {
                format!("https://{host}/c/{repo}/+/{pr}")
            } else {
                format!("https://{host}/q/{}", change_id.unwrap_or_default())
            }
        }
        "git" => format!("https://{host}/{repo}"),
        _ => format!("https://{host}/{repo}/pull/{pr}"),
    }
}

/// Nom de la référence selon la forge — « PR » github, « MR » gitlab,
/// « Change » gerrit : libellés UI (client, acctl) qui disent « PR,
/// MR ou Change » selon l'entrée affichée.
pub fn forge_noun(forge: &str) -> &'static str {
    match forge_kind(forge) {
        "gitlab" => "MR",
        "gerrit" => "Change",
        "git" => "Ref",
        _ => "PR",
    }
}

/// Badge compact de la référence (sidebar client, `acctl list`) :
/// `#N` github, `!N` gitlab, `c#N` gerrit, `c#I<8>` pour un Change-Id
/// non résolu. Convention GitLab `!N` / préfixe `c#` — lisible et court.
pub fn forge_badge(forge: &str, pr: u64, change_id: Option<&str>) -> String {
    match forge_kind(forge) {
        "gitlab" => format!("!{pr}"),
        "gerrit" => {
            if pr > 0 {
                format!("c#{pr}")
            } else {
                let short: String = change_id.unwrap_or("").chars().take(9).collect();
                format!("c#{short}")
            }
        }
        _ => format!("#{pr}"),
    }
}

fn default_limit() -> u32 {
    200
}
fn default_search_limit() -> u32 {
    30
}
fn default_blob_limit() -> u64 {
    65536
}

/// Budget dur d'une frame NDJSON sortante (réponse ou push) : au-delà,
/// le démon la remplace par une erreur explicite ou la journalise —
/// une ligne indivisible plus grosse monopolise le fil et affame les
/// sondes sur les liens lents (head-of-line, item #415). Les charges
/// utiles légitimes (fichiers, blobs, logs, pages) sont chunkées en
/// dessous de cette borne côté handlers.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Daemon -> client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }
    pub fn err(id: u64, msg: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(msg.into()),
        }
    }
}

/// Message pushé hors requête (après Subscribe).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Push {
    pub push: &'static str, // "event"
    pub session: String,
    pub event: Event,
    /// Vrai pour les events du rattrapage `subscribe`/`Lagged` (backlog
    /// journal rejoué en pushes, #555) — le client distingue ce rejeu
    /// du live pour ses effets de bord (resync de contrôle coalescé en
    /// fin de rafale, rendu non-live). Absent = live : les vieux
    /// démons ne l'émettent jamais.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replay: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Secondes epoch UTC courantes — pour les champs d'horodatage
/// numériques (state_since, retry_at…).
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// ID court type "s-a3f9c2d1".
pub fn new_id(prefix: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in t.to_be_bytes().iter().chain(prefix.as_bytes()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    // mix in pid + random-ish
    h ^= std::process::id() as u64;
    h = h.wrapping_mul(0x100000001b3);
    format!("{}-{:08x}", prefix, (h & 0xffff_ffff) as u32)
}

#[cfg(test)]
mod tests;
