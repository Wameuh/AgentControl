use super::*;

fn profile(command: &[&str]) -> AgentProfile {
    AgentProfile {
        name: "Test".into(),
        commands: vec![command.iter().map(|s| s.to_string()).collect()],
        via: super::super::AgentVia::Builtin,
        env: HashMap::new(),
        compact: Default::default(),
        max_instances: super::super::DEFAULT_MAX_INSTANCES,
        catalogue_cmd: None,
        model_override_cmd: None,
        extra_models: Vec::new(),
        advisor_models: Vec::new(),
        provision_skills: true,
    }
}

#[test]
fn apply_edits_valide_et_remplace_la_commande() {
    let mut agents = HashMap::new();
    agents.insert("cursor".to_string(), profile(&["cursor-agent", "acp"]));
    let params = HashMap::from([("cursor".to_string(), "agent,acp".to_string())]);
    let edits = apply_edits(&agents, &params).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].1.commands, vec![vec!["agent", "acp"]]);
    // L'original n'est pas muté.
    assert_eq!(agents["cursor"].commands, vec![vec!["cursor-agent", "acp"]]);
}

#[test]
fn apply_edits_refuse_inconnu_et_vide() {
    let agents = HashMap::from([("devin".to_string(), profile(&["devin", "acp"]))]);
    assert!(apply_edits(
        &agents,
        &HashMap::from([("nope".to_string(), "x".to_string())])
    )
    .is_err());
    assert!(apply_edits(
        &agents,
        &HashMap::from([("devin".to_string(), " , ".to_string())])
    )
    .is_err());
}

#[test]
fn persist_recrit_section_complete_en_preservant_le_reste() {
    let dir = std::env::temp_dir().join(format!("ac-agents-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
            dir.join("config.toml"),
            "# user comment\n[agents.devin.env]\nDEVIN_PERMISSION_MODE = \"{mode}\"\n\n[backlog_orchestrator]\nenabled = true\n",
        )
        .unwrap();
    let mut p = profile(&["agent", "acp"]);
    p.name = "Cursor CLI".into();
    p.env.insert("FOO".into(), "bar".into());
    persist(&dir, &[("cursor".to_string(), p)]).unwrap();
    let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(text.contains("# user comment"));
    assert!(text.contains("DEVIN_PERMISSION_MODE"));
    assert!(text.contains("enabled = true"));
    assert!(text.contains("[agents.cursor]"));
    assert!(
        text.contains("command = [\"agent\", \"acp\"]")
            || text.contains("command = [ \"agent\", \"acp\" ]")
    );
    assert!(text.contains("FOO = \"bar\""));
    let _ = std::fs::remove_dir_all(&dir);
}

fn conf(command: &[&str]) -> AgentConf {
    AgentConf {
        name: None,
        command: super::super::cfg::AgentCommand::Argv(
            command.iter().map(|s| s.to_string()).collect(),
        ),
        env: HashMap::new(),
        compact: Default::default(),
        max_instances: None,
        catalogue_cmd: None,
        model_override_cmd: None,
        extra_models: Vec::new(),
        advisor_models: Vec::new(),
        provision_skills: None,
    }
}

/// Merge hot-reload : built-ins toujours présents, une section
/// `[agents.*]` upserte son profil (override d'un built-in ou
/// nouveau custom) et un id absent des deux sources disparaît —
/// le résultat est exactement ce qu'aurait un boot.
#[test]
fn merged_agent_profiles_reflete_la_config() {
    let confs = HashMap::from([
        ("cursor".to_string(), conf(&["my-cursor", "acp"])),
        ("codex".to_string(), conf(&["codex-acp"])),
    ]);
    let m = merged_agent_profiles(confs);
    assert!(m.contains_key("devin"));
    // Override : la section remplace le built-in entier.
    assert_eq!(
        m["cursor"].commands,
        vec![vec!["my-cursor".to_string(), "acp".to_string()]]
    );
    assert_eq!(m["codex"].commands, vec![vec!["codex-acp".to_string()]]);
    // Section retirée de la config → le custom disparaît, le
    // built-in revient à sa définition d'origine.
    let m2 = merged_agent_profiles(HashMap::new());
    assert!(!m2.contains_key("codex"));
    assert_ne!(
        m2["cursor"].commands,
        vec![vec!["my-cursor".to_string(), "acp".to_string()]]
    );
    assert_eq!(
        m2["cursor"]
            .commands
            .last()
            .unwrap()
            .last()
            .map(String::as_str),
        Some("acp")
    );
}

/// Une ligne de log par changement : ajout, retrait, modification.
#[test]
fn diff_agent_maps_une_ligne_par_changement() {
    let mut old = HashMap::new();
    old.insert("a".to_string(), profile(&["a"]));
    old.insert("b".to_string(), profile(&["b"]));
    let mut new = old.clone();
    new.insert("c".to_string(), profile(&["c"]));
    new.get_mut("b").unwrap().commands = vec![vec!["b2".to_string()]];
    new.remove("a");
    let lines = diff_agent_maps(&old, &new);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("« a » removed")));
    assert!(lines.iter().any(|l| l.contains("« b » updated")));
    assert!(lines.iter().any(|l| l.contains("« c » added")));
    // Identique → silencieux.
    assert!(diff_agent_maps(&old, &old).is_empty());
}

/// `comp set` persiste la section PUIS hot-applique : le profil
/// relu via agent_confs + profile_from_conf doit être IDENTIQUE —
/// sinon chaque set déclencherait un replace + log au reload.
#[test]
fn persist_puis_merged_est_idempotent() {
    let dir = std::env::temp_dir().join(format!("ac-agents-idem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut p = profile(&["agent", "acp"]);
    p.name = "Cursor CLI".into();
    p.env.insert("FOO".into(), "bar".into());
    // Persisté en [agents.*] → relu via:config.
    p.via = super::super::AgentVia::Config;
    persist(&dir, &[("cursor".to_string(), p.clone())]).unwrap();
    let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    let merged = merged_agent_profiles(agent_confs(&text).unwrap());
    assert_eq!(merged["cursor"], p);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un profil multi-commandes (fallbacks) est persisté en
/// `command = [[…], […]]` et relu tel quel par AgentConf.
#[test]
fn persist_command_fallbacks() {
    let dir = std::env::temp_dir().join(format!("ac-agents-fb-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut p = profile(&["claude-code-acp"]);
    p.commands.push(vec!["claude-agent-acp".to_string()]);
    persist(&dir, &[("claude".to_string(), p)]).unwrap();
    let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(
        text.contains("[[\"claude-code-acp\"], [\"claude-agent-acp\"]]")
            || text.contains("[[ \"claude-code-acp\" ], [ \"claude-agent-acp\" ]]")
    );
    // Relisible : AgentConf::command → deux candidates dans l'ordre.
    let conf = agent_confs(&text).unwrap();
    assert_eq!(
        conf["claude"].command.argvs(),
        vec![vec!["claude-code-acp"], vec!["claude-agent-acp"]]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persist_cree_la_section_absente() {
    let dir = std::env::temp_dir().join(format!("ac-agents-new-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    persist(&dir, &[("cursor".to_string(), profile(&["agent", "acp"]))]).unwrap();
    let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(text.contains("[agents.cursor]"));
    assert!(text.contains("\"agent\""));
    // Relisible par le loader de config (AgentConf::command requis).
    #[derive(serde::Deserialize)]
    struct C {
        agents: HashMap<String, AgentConfShim>,
    }
    #[derive(serde::Deserialize)]
    struct AgentConfShim {
        command: Vec<String>,
    }
    let c: C = toml::from_str(&text).unwrap();
    assert_eq!(c.agents["cursor"].command, vec!["agent", "acp"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #480 : les env `[agents.*.env]` sont exposées comme params
/// `<id>.env.<NAME>` — les clés ressemblant à des secrets sont
/// `secret:true` et leurs valeurs MASQUÉES dans params_values ;
/// les autres passent en clair.
#[test]
fn env_params_masquent_les_secrets() {
    let mut agents = HashMap::new();
    let mut p = profile(&["acp-claude"]);
    p.env
        .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "sk-ant-oat-secret".into());
    p.env
        .insert("ANTHROPIC_API_KEY".into(), "sk-ant-api".into());
    p.env
        .insert("CLAUDE_CONFIG_DIR".into(), "/tmp/claude".into());
    agents.insert("claude".to_string(), p);
    let schema = params_schema(&agents);
    let by_key: HashMap<_, _> = schema.iter().map(|s| (s.key.as_str(), s)).collect();
    assert!(by_key["claude.env.CLAUDE_CODE_OAUTH_TOKEN"].secret);
    assert!(by_key["claude.env.ANTHROPIC_API_KEY"].secret);
    assert!(!by_key["claude.env.CLAUDE_CONFIG_DIR"].secret);
    let vals = params_values(&agents);
    assert_eq!(
        vals["claude.env.CLAUDE_CODE_OAUTH_TOKEN"],
        proto::PARAM_SECRET_MASK
    );
    assert_eq!(
        vals["claude.env.ANTHROPIC_API_KEY"],
        proto::PARAM_SECRET_MASK
    );
    assert_eq!(vals["claude.env.CLAUDE_CONFIG_DIR"], "/tmp/claude");
    // La valeur réelle n'apparaît NULLE PART dans params_values.
    assert!(!vals.values().any(|v| v.contains("sk-ant")));
}

/// apply_edits : `<id>.env.<NAME>` ajoute/modifie/supprime une
/// variable ; le masque « •••••• » conserve l'existante ; les
/// patchs env et commande du même profil fusionnent en UN edit.
#[test]
fn apply_edits_env_add_update_remove_masked() {
    let mut agents = HashMap::new();
    let mut p = profile(&["acp-claude"]);
    p.env.insert("KEEP_ME".into(), "v1".into());
    p.env.insert("DROP_ME".into(), "v2".into());
    agents.insert("claude".to_string(), p);
    let params = HashMap::from([
        ("claude.env.NEW_VAR".to_string(), "new".to_string()),
        ("claude.env.KEEP_ME".to_string(), "v1b".to_string()),
        ("claude.env.DROP_ME".to_string(), " ".to_string()),
        // Masque renvoyé tel quel = conserver (ne doit rien changer).
        (
            "claude.env.CLAUDE_CODE_OAUTH_TOKEN".to_string(),
            proto::PARAM_SECRET_MASK.to_string(),
        ),
        ("claude".to_string(), "agent,acp".to_string()),
    ]);
    let edits = apply_edits(&agents, &params).unwrap();
    assert_eq!(edits.len(), 1);
    let (id, p) = &edits[0];
    assert_eq!(id, "claude");
    // Commande ET env dans le même edit.
    assert_eq!(
        p.commands,
        vec![vec!["agent".to_string(), "acp".to_string()]]
    );
    assert_eq!(p.env.get("NEW_VAR").map(String::as_str), Some("new"));
    assert_eq!(p.env.get("KEEP_ME").map(String::as_str), Some("v1b"));
    assert!(!p.env.contains_key("DROP_ME"));
    // Le masque n'a rien écrit.
    assert!(!p.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
    // L'original n'est pas muté.
    assert!(agents["claude"].env.contains_key("DROP_ME"));
}

/// Une clé env sur un profil inconnu est refusée comme une
/// commande inconnue — jamais de création implicite.
#[test]
fn apply_edits_env_refuse_inconnu() {
    let agents = HashMap::from([("devin".to_string(), profile(&["devin", "acp"]))]);
    assert!(apply_edits(
        &agents,
        &HashMap::from([("nope.env.FOO".to_string(), "x".to_string())])
    )
    .is_err());
}

/// caps_stale_at (sweep #268) : absent → epoch (priorité max),
/// frais → None, périmé → son timestamp, illisible → None.
#[test]
fn caps_stale_at_classes_les_profils() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-17T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    // Jamais sondé : epoch → toujours stale.
    let never = caps_stale_at(None, now).unwrap();
    assert_eq!(never.timestamp(), 0);
    // Frais (< CAPS_STALE_AFTER) : rien à faire.
    let fresh = (now - chrono::Duration::hours(1)).to_rfc3339();
    assert_eq!(caps_stale_at(Some(&fresh), now), None);
    // Périmé (> CAPS_STALE_AFTER) : stale au timestamp lu.
    let old = (now - chrono::Duration::hours(25)).to_rfc3339();
    let t = caps_stale_at(Some(&old), now).unwrap();
    assert!(now - t >= CAPS_STALE_AFTER);
    // Illisible : None — pas de re-probe en boucle sur corruption.
    assert_eq!(caps_stale_at(Some("pas-une-date"), now), None);
    // Frontière : pile CAPS_STALE_AFTER → stale (>=).
    let edge = (now - CAPS_STALE_AFTER).to_rfc3339();
    assert!(caps_stale_at(Some(&edge), now).is_some());
}

/// Le preset devin déclare le catalogue modèles complet : sonde
/// `devin models list` + override side-channel `devin -r` (tolérance
/// exit 1 non-TTY) + repli statique extra_models + env DEVIN_MODEL.
/// Un profil sans `model_override_cmd` ne sert aucune valeur
/// catalogue (h_model_catalog l'exige).
#[test]
fn preset_devin_catalogue_complet() {
    let d = &default_agents()["devin"];
    assert_eq!(d.catalogue_cmd.as_deref(), Some("devin models list"));
    let ov = d.model_override_cmd.as_deref().unwrap();
    assert!(ov.contains("{native_sid}") && ov.contains("{model}"));
    assert_eq!(
        d.env.get("DEVIN_MODEL").map(String::as_str),
        Some("{model}")
    );
    // Repli statique : valeurs coeur du catalogue (uids réels) —
    // au moins adaptive + une variante swe-2 et flash.
    for v in ["adaptive", "swe-2-high", "swe-2-flash-max"] {
        assert!(
            d.extra_models.iter().any(|e| e.value == v),
            "extra_models missing {v}"
        );
    }
    // Pas de doublons de valeur.
    let mut seen = std::collections::HashSet::new();
    assert!(d.extra_models.iter().all(|e| seen.insert(&e.value)));
    assert_eq!(d.commands, vec![vec!["devin", "acp"]]);
}

/// caps_retry_after (sweep #268) : backoff ×2 par échec, plafonné —
/// un profil en échec permanent ne doit pas affamer les autres.
#[test]
fn caps_retry_after_backoff() {
    assert_eq!(caps_retry_after(1), CAPS_SWEEP_EVERY);
    assert_eq!(caps_retry_after(2), CAPS_SWEEP_EVERY * 2);
    assert_eq!(caps_retry_after(4), CAPS_SWEEP_EVERY * 8);
    // Plafond 24 h quel que soit le nombre d'échecs.
    assert_eq!(caps_retry_after(100), CAPS_RETRY_MAX);
    assert!(caps_retry_after(u32::MAX) <= CAPS_RETRY_MAX);
}
