use super::*;
use std::path::Path;

/// CompactSrc de test : auto-compact armé, aucun override agent —
/// les tests du mécanisme optent explicitement pour `enabled`
/// (#504 : le défaut global `CompactCfg::default()` est OFF).
pub(super) fn test_compact_src() -> CompactSrc {
    CompactSrc {
        global: crate::server::CompactCfg {
            enabled: true,
            ..crate::server::CompactCfg::default()
        },
        by_agent: Default::default(),
    }
}

pub(super) fn tmp_session(tag: &str) -> (Arc<Session>, PathBuf) {
    tmp_session_src(tag, &test_compact_src())
}

/// `tmp_session` avec une source de politique explicite — pour les
/// tests qui vérifient le DÉFAUT (`CompactCfg::default()` = off).
pub(super) fn tmp_session_src(tag: &str, src: &CompactSrc) -> (Arc<Session>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ac-dedup-test-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let meta = SessionMeta {
        id: "s-test".into(),
        agent: "test".into(),
        title: "t".into(),
        cwd: "/tmp".into(),
        reported_cwd: None,
        created_at: proto::now_iso(),
        native_session_id: None,
        mode: None,
        model: None,
        model_source: None,
        model_override_sid: None,
        supports_load: None,
        available_modes: vec![],
        available_commands: vec![],
        available_models: vec![],
        advisor: None,
        advisor_models: vec![],
        config_options: vec![],
        pending_config: Default::default(),
        desired_config: Default::default(),
        state: "idle".into(),
        group: None,
        spawned_by: None,
        display_parent: None,
        origin: None,
        context_used: None,
        context_size: None,
        consumption: None,
        last_error: None,
        wait: None,
        state_since: None,
    };
    std::fs::write(
        dir.join("meta.json"),
        serde_json::to_string_pretty(&meta).unwrap(),
    )
    .unwrap();
    (
        Session::open(dir.clone(), src, CapsRegistry::in_memory()).unwrap(),
        dir,
    )
}

pub(super) fn kinds(dir: &Path) -> Vec<&'static str> {
    let j = Journal::open(dir).unwrap();
    j.read_page(dir, None, 100)
        .unwrap()
        .iter()
        .map(|e| e.kind.type_tag())
        .collect()
}

/// Anti-doublon pensée/message : la même charge textuelle n'est
/// journalisée qu'une fois, sauf le message canonique qui suit une
/// pensée identique ; un message user rouvre un tour légitime.
#[test]
fn text_dedup() {
    let (s, dir) = tmp_session("dedup");
    // Message puis pensée identique → la pensée n'est pas journalisée.
    s.emit(EventKind::AgentText {
        text: "final response".into(),
    });
    s.emit(EventKind::AgentThought {
        text: "final response".into(),
    });
    // Message répété dans le même rôle → pas de copie non plus.
    s.emit(EventKind::AgentText {
        text: "final response".into(),
    });
    assert_eq!(kinds(&dir), ["agent_text"]);
    // Pensée puis message identique → les DEUX : le message est
    // canonique, la pensée est masquée au rendu.
    s.emit(EventKind::AgentThought {
        text: "other".into(),
    });
    s.emit(EventKind::AgentText {
        text: "other".into(),
    });
    assert_eq!(kinds(&dir), ["agent_text", "agent_thought", "agent_text"]);
    // Message user → nouveau tour : répéter le texte est légitime.
    s.emit(EventKind::UserMessage {
        text: "other".into(),
        steer: false,
        origin: None,
        spawn_prompt: false,
    });
    s.emit(EventKind::AgentText {
        text: "other".into(),
    });
    assert_eq!(kinds(&dir).len(), 5);
    // Comparaison insensible aux espaces/retours.
    s.emit(EventKind::AgentThought {
        text: "multiple   spaces\n\nhere".into(),
    });
    s.emit(EventKind::AgentThought {
        text: "multiple spaces here".into(),
    });
    assert_eq!(
        kinds(&dir)
            .iter()
            .filter(|k| **k == "agent_thought")
            .count(),
        2
    );
    // Réouverture : l'ancre est amorcée depuis la queue du journal,
    // un écho post-restart reste dédupliqué.
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    s2.emit(EventKind::AgentThought {
        text: "multiple spaces here".into(),
    });
    assert_eq!(
        kinds(&dir)
            .iter()
            .filter(|k| **k == "agent_thought")
            .count(),
        2
    );
    // Reset du journal (/clear, rebind) : le même texte redevient
    // journalisable — le nouveau cycle n'hérite d'aucune ancre.
    s2.reset_text_anchor();
    s2.emit(EventKind::AgentThought {
        text: "multiple spaces here".into(),
    });
    assert_eq!(
        kinds(&dir)
            .iter()
            .filter(|k| **k == "agent_thought")
            .count(),
        3
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Épinglés : persistés dans pinned.json, ancrés (seq, ts) — un reset
/// de journal les conserve mais les passe `live:false`, et un event
/// du nouveau cycle au même seq ne les fait pas revivre (ts différent).
#[test]
fn pins() {
    let (s, dir) = tmp_session("pins");
    s.emit(EventKind::UserMessage {
        text: "pin moi".into(),
        steer: false,
        origin: None,
        spawn_prompt: false,
    });
    s.emit(EventKind::AgentText {
        text: "response".into(),
    });
    // Pin valide + idempotent (même entrée, pas de doublon).
    let e = s.pin(1).unwrap();
    assert_eq!(e.kind, "user_message");
    assert!(e.text.contains("pin moi"));
    let e2 = s.pin(1).unwrap();
    assert_eq!(e2.pinned_at, e.pinned_at);
    // Hors journal / sans contenu → erreurs.
    assert!(s.pin(99).is_err());
    s.emit(EventKind::StatusChanged {
        state: "working".into(),
    });
    assert!(s.pin(3).is_err()); // status_changed : pas de texte
    let list = s.pins_snapshot();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["live"], true);
    // Persisté : la réouverture recharge pinned.json.
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    assert_eq!(s2.pins_snapshot().len(), 1);
    // Journal vidé (/clear, rebind) : épinglé conservé mais mort.
    s2.journal.reset(&dir).unwrap();
    let dead = s2.pins_snapshot();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0]["live"], false);
    assert!(dead[0]["text"].as_str().unwrap().contains("pin moi"));
    // Collision : un event du NOUVEAU cycle prend le seq 1 — le ts
    // diffère → l'épinglé ne doit pas revenir « live ».
    std::thread::sleep(std::time::Duration::from_millis(2));
    s2.emit(EventKind::UserMessage {
        text: "other cycle".into(),
        steer: false,
        origin: None,
        spawn_prompt: false,
    });
    assert_eq!(s2.pins_snapshot()[0]["live"], false);
    // Re-pin du même seq = nouvel event : l'entrée morte est
    // REMPLACÉE (pas de no-op silencieux, pas de doublon).
    let e3 = s2.pin(1).unwrap();
    assert!(e3.text.contains("other cycle"));
    assert_ne!(e3.ts, e.ts);
    let relist = s2.pins_snapshot();
    assert_eq!(relist.len(), 1);
    assert_eq!(relist[0]["live"], true);
    // Unpin : true puis false (déjà retiré), liste vidée et
    // suppression persistée à la réouverture.
    assert!(s2.unpin(1));
    assert!(!s2.unpin(1));
    let s3 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    assert!(s3.pins_snapshot().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Étapes : remplacement complet persisté dans steps.json, event
/// `steps` journalisé à chaque changement (sauf no-op identique),
/// bornes (cap, nom vide) et clear_steps au reset de cycle.
#[test]
fn steps() {
    use proto::{SessionStep, StepStatus};
    let step = |name: &str, status: StepStatus| SessionStep {
        name: name.into(),
        status,
    };
    let (s, dir) = tmp_session("steps");
    assert!(s.steps_snapshot().is_empty());
    // Set initial : liste stockée + event `steps` journalisé.
    let stored = s
        .set_steps(vec![
            step("Analyser", StepStatus::Done),
            step("Implement", StepStatus::InProgress),
        ])
        .unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(s.steps_snapshot()[1].status, StepStatus::InProgress);
    assert!(kinds(&dir).contains(&"steps"));
    // Remplacement complet : la liste entière est repousée.
    s.set_steps(vec![
        step("Analyser", StepStatus::Done),
        step("Implement", StepStatus::Done),
        step("Tests", StepStatus::InProgress),
    ])
    .unwrap();
    assert_eq!(s.steps_snapshot().len(), 3);
    // Liste identique → no-op silencieux (pas d'event en double).
    let n = kinds(&dir).iter().filter(|k| **k == "steps").count();
    s.set_steps(s.steps_snapshot()).unwrap();
    assert_eq!(kinds(&dir).iter().filter(|k| **k == "steps").count(), n);
    // Nom vide → erreur ; nom trop long → tronqué à la borne.
    assert!(s.set_steps(vec![step("  ", StepStatus::Todo)]).is_err());
    let long = "x".repeat(steps::STEP_NAME_MAX + 50);
    s.set_steps(vec![step(&long, StepStatus::Todo)]).unwrap();
    assert_eq!(
        s.steps_snapshot()[0].name.chars().count(),
        steps::STEP_NAME_MAX
    );
    // Cap : > STEPS_MAX étapes → refus.
    let too_many: Vec<_> = (0..=steps::STEPS_MAX)
        .map(|i| step(&format!("e{i}"), StepStatus::Todo))
        .collect();
    assert!(s.set_steps(too_many).is_err());
    // Persisté : la réouverture recharge steps.json.
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    assert_eq!(s2.steps_snapshot().len(), 1);
    // Clear : liste vidée + event `steps` vide (resync clients).
    assert!(s2.clear_steps());
    assert!(s2.steps_snapshot().is_empty());
    assert!(!s2.clear_steps()); // déjà vide → pas d'event en double
    let s3 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    assert!(s3.steps_snapshot().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Cwd effectif déclaré par l'agent (session_set_cwd / acctl cwd) :
/// validé (absolu + dossier existant, canonicalisé), persisté dans
/// meta.json, consommé par term_cwd avec repli sur meta.cwd quand la
/// déclaration est absente ou devenue invalide (worktree supprimé).
#[test]
fn reported_cwd() {
    let (s, dir) = tmp_session("cwd");
    // Défaut : pas de déclaration → cwd de session.
    assert_eq!(s.term_cwd(), "/tmp");
    // Worktree factice hors du cwd de session.
    let wt = dir.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let wt_str = wt.display().to_string();
    let stored = s.set_reported_cwd(Some(wt_str.clone())).unwrap();
    assert_eq!(
        stored.as_deref(),
        Some(std::fs::canonicalize(&wt).unwrap().to_str().unwrap())
    );
    assert_eq!(s.term_cwd(), stored.clone().unwrap());
    // Persisté dans meta.json : la réouverture garde la déclaration.
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    assert_eq!(s2.term_cwd(), stored.unwrap());
    // Relatif / inexistant / non-dossier → refus.
    assert!(s2.set_reported_cwd(Some("relative/path".into())).is_err());
    assert!(s2
        .set_reported_cwd(Some(dir.join("nope").display().to_string()))
        .is_err());
    let f = dir.join("file");
    std::fs::write(&f, b"x").unwrap();
    assert!(s2.set_reported_cwd(Some(f.display().to_string())).is_err());
    // Worktree supprimé après déclaration → repli sur meta.cwd.
    std::fs::remove_dir_all(&wt).unwrap();
    assert_eq!(s2.term_cwd(), "/tmp");
    // Effacement explicite.
    assert!(s2.set_reported_cwd(None).unwrap().is_none());
    assert_eq!(s2.term_cwd(), "/tmp");
    let _ = std::fs::remove_dir_all(&dir);
}

/// usage_update qui franchit le seuil (90 % de 100k) → « /compact »
/// en tête de file en provenance Auto + event système, sans
/// user_message ; un update qui RESTE au-dessus ne re-déclenche pas
/// (croisement, pas niveau), et la retenue armée bloque le doublon.
#[tokio::test]
async fn compact_auto_crossing() {
    let (s, dir) = tmp_session("compact-auto");
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 100_000}});
    s.handle_session_update(&usage(50_000)).await;
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    s.handle_session_update(&usage(91_000)).await;
    {
        let q = s.prompt_queue.lock().unwrap();
        let item = q.front().unwrap();
        assert_eq!(item.text, "/compact");
        assert_eq!(item.src, PromptSrc::Auto);
        assert_eq!(q.len(), 1);
    }
    // Toujours au-dessus (croissance 91k→95k) → pas de second /compact.
    s.handle_session_update(&usage(95_000)).await;
    assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
    assert!(kinds(&dir).contains(&"system"));
    assert!(!kinds(&dir).contains(&"user_message"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Session « reprise à chaud » : pas de baseline live au premier
/// usage_update → déjà au-dessus du seuil = franchissement, le
/// compact part tout de suite (usage_seen reset à chaque spawn).
#[tokio::test]
async fn compact_auto_resumed_hot() {
    let (s, dir) = tmp_session("compact-hot");
    s.handle_session_update(&serde_json::json!({
        "update": {"sessionUpdate": "usage_update", "used": 95_000, "size": 100_000}
    }))
    .await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    // Le suivant au-dessus ne redéclenche pas (baseline posée).
    s.handle_session_update(&serde_json::json!({
        "update": {"sessionUpdate": "usage_update", "used": 96_000, "size": 100_000}
    }))
    .await;
    assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
    // Dédup : un second déclencheur direct ne double pas la file.
    s.request_auto_compact(96_000, 100_000);
    assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Agent qui annonce des commandes SANS /compact : le déclencheur
/// court-circuite (rien en file) — un agent muet (liste vide) tente
/// quand même, le timeout borne l'échec.
#[tokio::test]
async fn compact_auto_unsupported() {
    let (s, dir) = tmp_session("compact-nosup");
    {
        let mut m = s.meta.lock().unwrap();
        m.available_commands = vec![proto::CmdInfo::Name("clear".into())];
    }
    s.handle_session_update(&serde_json::json!({
        "update": {"sessionUpdate": "usage_update", "used": 91_000, "size": 100_000}
    }))
    .await;
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    assert!(kinds(&dir).contains(&"system"));
    // /compact déclaré → le déclencheur enfile bien.
    {
        let mut m = s.meta.lock().unwrap();
        m.available_commands = vec![proto::CmdInfo::Name("compact".into())];
        m.context_used = None; // re-simule un franchissement propre
        m.context_size = None;
    }
    s.handle_session_update(&serde_json::json!({
        "update": {"sessionUpdate": "usage_update", "used": 91_000, "size": 100_000}
    }))
    .await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// La relance « continue your task » n'est posée que pour un hold
/// auto terminé normalement — ni pour un compact manuel, ni quand
/// l'utilisateur a annulé la retenue.
#[tokio::test]
async fn compact_auto_continue() {
    let (s, dir) = tmp_session("compact-cont");
    s.arm_compact(true);
    s.end_compact("context compacted", false);
    {
        let q = s.prompt_queue.lock().unwrap();
        assert_eq!(q.front().unwrap().text, "continue your task");
        assert_eq!(q.front().unwrap().src, PromptSrc::Auto);
    }
    s.prompt_queue.lock().unwrap().clear();
    // Hold manuel → pas de relance.
    s.arm_compact(false);
    s.end_compact("context compacted", false);
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    // Hold auto + cancel utilisateur → pas de relance non plus.
    s.arm_compact(true);
    s.end_compact("cancelled", true);
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// compaction_update terminal (capacité "compaction" de l'agent) :
/// solde la retenue compact immédiatement — ni usage réduit ni
/// message « compacted » ni timeout nécessaires (#412). completed →
/// relance auto ; cancelled → pas de relance ; sans hold → simple
/// event System, end_compact no-op.
#[tokio::test]
async fn compact_update_ends_hold() {
    let (s, dir) = tmp_session("compact-upd");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    // Hold auto + completed → « continue your task » en file.
    s.arm_compact(true);
    s.handle_session_update(&cu("completed")).await;
    {
        let q = s.prompt_queue.lock().unwrap();
        assert_eq!(q.front().unwrap().text, "continue your task");
    }
    s.prompt_queue.lock().unwrap().clear();
    assert!(s.compacting.lock().unwrap().is_none());
    // Hold auto + cancelled → retenue soldée, PAS de relance.
    s.arm_compact(true);
    s.handle_session_update(&cu("cancelled")).await;
    assert!(s.compacting.lock().unwrap().is_none());
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    // Sans hold : event System seul, rien ne casse.
    s.handle_session_update(&cu("completed")).await;
    assert!(kinds(&dir).contains(&"system"));
    // Échec franc → relance quand même (comme le timeout), raison
    // « compaction failed ».
    s.arm_compact(true);
    s.handle_session_update(&cu("failed")).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "continue your task"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Garde anti-boucle (#412) : deux auto-compacts dont la jauge ne
/// tombe jamais sous la moitié du départ → déclenchement suspendu
/// (muted) ; une action utilisateur le réarme.
#[tokio::test]
async fn compact_auto_guard_mutes() {
    let (s, dir) = tmp_session("compact-guard");
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 200_000}});
    // Seuil = 90 % de 200k = 180k.
    s.handle_session_update(&usage(100_000)).await;
    // 1er franchissement → /compact en file ; le drain l'armerait —
    // on arme à la main (pas d'agent dans le test).
    s.handle_session_update(&usage(190_000)).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    s.prompt_queue.lock().unwrap().clear();
    // Compact « cosmétique » : la jauge reste haute (190k→170k, bien
    // au-dessus de la moitié de 190k) puis re-franchit le seuil.
    s.arm_compact(true); // used_at_start = 190_000
    s.end_compact("signal agent", false);
    s.prompt_queue.lock().unwrap().clear(); // « continue your task »
    s.handle_session_update(&usage(170_000)).await; // sous le seuil, pas sous 95k
    s.handle_session_update(&usage(190_000)).await; // re-franchit → fails=1
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    s.prompt_queue.lock().unwrap().clear();
    // 2e compact aussi inefficace → muted : plus de /compact en file,
    // event système d'annonce une seule fois.
    s.arm_compact(true);
    s.end_compact("signal agent", false);
    s.prompt_queue.lock().unwrap().clear();
    s.handle_session_update(&usage(170_000)).await;
    s.handle_session_update(&usage(190_000)).await;
    {
        let q = s.prompt_queue.lock().unwrap();
        assert!(!q.iter().any(|i| i.text == "/compact"));
    }
    let sys: Vec<String> = std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "system")
        .filter_map(|v| v["text"].as_str().map(String::from))
        .collect();
    assert_eq!(
        sys.iter()
            .filter(|t| t.contains("auto compact suspended"))
            .count(),
        1
    );
    // Un nouvel essai de franchissement reste muet (pas de spam).
    s.handle_session_update(&usage(170_000)).await;
    s.handle_session_update(&usage(190_000)).await;
    assert!(!s
        .prompt_queue
        .lock()
        .unwrap()
        .iter()
        .any(|i| i.text == "/compact"));
    // Message utilisateur → reprise en main : le budget repart.
    s.note_user_turn();
    s.handle_session_update(&usage(170_000)).await;
    s.handle_session_update(&usage(190_000)).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Garde anti-boucle — verdict « efficace » : la jauge descend sous
/// la moitié du départ pendant le compact → le budget d'échecs est
/// soldé et le déclenchement reste armé.
#[tokio::test]
async fn compact_auto_guard_effective() {
    let (s, dir) = tmp_session("compact-guard-ok");
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 200_000}});
    s.handle_session_update(&usage(100_000)).await;
    s.handle_session_update(&usage(190_000)).await;
    s.prompt_queue.lock().unwrap().clear();
    s.arm_compact(true); // u0 = 190_000
    s.end_compact("context compacted", false);
    s.prompt_queue.lock().unwrap().clear();
    // Vraie compaction : la jauge tombe à 30k (< 95k) puis remonte.
    s.handle_session_update(&usage(30_000)).await;
    s.handle_session_update(&usage(190_000)).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ordre « /compact forcé → brief en file » du verdict approved
/// (orch_plan::plan_apply_verdict) : le /compact envoyé en force
/// passe devant les prompts déjà en attente, le brief normal reste
/// derrière — miroir de plan_send sur session non prête (h_send →
/// enqueue_prompt(force) quand !accepting_prompts).
#[tokio::test]
async fn compact_force_front() {
    let (s, dir) = tmp_session("compact-force");
    s.send_prompt("m1", false, false).await.unwrap();
    s.send_prompt("m2", false, false).await.unwrap();
    s.send_prompt("/compact", true, false).await.unwrap();
    s.send_prompt("brief", false, false).await.unwrap();
    {
        let q = s.prompt_queue.lock().unwrap();
        let texts: Vec<&str> = q.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["/compact", "m1", "m2", "brief"]);
        // Le /compact forcé garde PromptSrc::User → arm_compact
        // (auto=false) au drain → pas de « continue your task » en
        // double du brief.
        assert_eq!(q.front().unwrap().src, PromptSrc::User);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Retenue compact armée sur session non prête : le non forcé est
/// retenu en file, le forcé s'enfile en tête. Couvre l'ORDRE de
/// file seulement — la branche « pas prêt » ne consulte pas la
/// retenue (ni désarmement ni cancel : take_compact_hold n'est
/// atteint que si accepting_prompts).
#[tokio::test]
async fn compact_force_front_with_hold() {
    let (s, dir) = tmp_session("compact-hold");
    s.arm_compact(false);
    s.send_prompt("retenu", false, false).await.unwrap();
    s.send_prompt("/compact", true, false).await.unwrap();
    {
        let q = s.prompt_queue.lock().unwrap();
        let texts: Vec<&str> = q.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["/compact", "retenu"]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Heuristique de refus métier de compact (#461) : le message exact
/// observé chez devin + variantes ; un texte sans refus ne matche pas.
#[test]
fn compact_reject_text() {
    use super::compact::compact_reject_text;
    assert!(compact_reject_text(
        "Cannot compact while the agent is working."
    ));
    assert!(compact_reject_text("I can't compact right now"));
    assert!(compact_reject_text("unable to compact the context"));
    assert!(compact_reject_text("Impossible de compacter le contexte"));
    assert!(compact_reject_text("La compaction n'est pas possible"));
    // Pas un refus.
    assert!(!compact_reject_text(
        "Compaction terminée — contexte compacté"
    ));
    assert!(!compact_reject_text("Je continue la tâche"));
    assert!(!compact_reject_text("compacte le fichier en deux"));
}

/// Refus textuel de démarrage pendant une retenue armée (#461) : le
/// message agent « Cannot compact while the agent is working. » solde
/// la retenue IMMÉDIATEMENT (raison « command rejected »), sans
/// attendre le timeout — et sans relance « continue your task » (rien
/// n'a été compacté).
#[tokio::test]
async fn compact_reject_ends_hold() {
    let (s, dir) = tmp_session("compact-reject");
    let chunk = |text: &str| {
        serde_json::json!({
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": text}}
        })
    };
    // Hold AUTO : le rejet ne doit PAS enfiler « continue your task ».
    s.arm_compact(true);
    s.handle_session_update(&chunk("Cannot compact while the agent is working."))
        .await;
    assert!(s.compacting.lock().unwrap().is_none());
    assert!(!s
        .prompt_queue
        .lock()
        .unwrap()
        .iter()
        .any(|i| i.text == "continue your task"));
    // Le compact_done porte la raison distincte.
    let sys: Vec<serde_json::Value> = std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "system" && v["code"] == "compact_done")
        .collect();
    assert_eq!(sys.len(), 1);
    assert_eq!(sys[0]["params"]["reason"], "command rejected");
    // Sans hold : le même texte ne fait rien de spécial.
    s.handle_session_update(&chunk("Cannot compact while the agent is working."))
        .await;
    assert!(s.compacting.lock().unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// /compact envoyé en steer pendant un tour occupé : JAMAIS injecté —
/// enfilé pour la fin de tour avec sysline dédiée, aucune retenue armée
/// (#461 : l'armement avant prompt_rpc + refus textuel de l'agent
/// produisait un timeout fantôme à 180 s).
#[tokio::test]
async fn compact_steer_busy_queues() {
    let (s, dir) = tmp_session("compact-steer");
    // Agent « vivant » (stdin factice — le RPC steer resterait en vol
    // sans jamais répondre) + session native connue + tour en vol :
    // le chemin steer de send_prompt est atteignable.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<agent::StdinLine>();
    *s.stdin_tx.lock().unwrap() = Some(tx);
    s.meta.lock().unwrap().native_session_id = Some("n1".into());
    s.busy.store(true, std::sync::atomic::Ordering::SeqCst);
    s.send_prompt("/compact", false, true).await.unwrap();
    assert!(s.compacting.lock().unwrap().is_none());
    {
        let q = s.prompt_queue.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q.front().unwrap().text, "/compact");
    }
    // Laisse la place à d'éventuelles tâches spawnées — aucune ne doit
    // armer la retenue (le steer n'a jamais été tenté).
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(s.compacting.lock().unwrap().is_none());
    let sys: Vec<String> = std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "system")
        .filter_map(|v| v["text"].as_str().map(String::from))
        .collect();
    assert!(
        sys.iter()
            .any(|t| t.contains("compact requested — queued for end of turn")),
        "{sys:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Promotion steer d'une entrée /compact en file pendant un tour
/// occupé : refusée (Held "busy"), remise à sa place — le drain la
/// livrera en fin de tour (#461).
#[tokio::test]
async fn compact_steer_queued_busy_held() {
    let (s, dir) = tmp_session("compact-qsteer");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<agent::StdinLine>();
    *s.stdin_tx.lock().unwrap() = Some(tx);
    s.meta.lock().unwrap().native_session_id = Some("n1".into());
    s.busy.store(true, std::sync::atomic::Ordering::SeqCst);
    s.enqueue_prompt("/compact", false, PromptSrc::User);
    match s.steer_queued(0).await {
        SteerOutcome::Held("busy") => {}
        other => panic!("expected Held(\"busy\"), got {other:?}"),
    }
    assert_eq!(s.prompt_queue.lock().unwrap().len(), 1);
    assert!(s.compacting.lock().unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `ac.compact_timeout_secs` : borne du garde-fou configurable par
/// session (persistée dans compact.json) — #461.
#[tokio::test]
async fn compact_timeout_override() {
    let (s, dir) = tmp_session("compact-timeout");
    assert_eq!(
        s.compact_policy().effective_timeout_secs(),
        crate::server::CompactPolicy::DEFAULT_TIMEOUT_SECS
    );
    s.set_config_option("ac.compact_timeout_secs", "300")
        .await
        .unwrap();
    assert_eq!(s.compact_policy().effective_timeout_secs(), 300);
    // « off » = hérité (pas « défaut ») : avec une borne globale posée,
    // off retombe sur elle ; « 0 » force la borne par défaut. L'off
    // efface d'abord l'override persisté pour que la session rouverte
    // parte de la seule source globale.
    s.set_config_option("ac.compact_timeout_secs", "off")
        .await
        .unwrap();
    assert_eq!(
        s.compact_policy().effective_timeout_secs(),
        crate::server::CompactPolicy::DEFAULT_TIMEOUT_SECS
    );
    let src900 = CompactSrc {
        global: crate::server::CompactCfg {
            timeout_secs: Some(900),
            ..crate::server::CompactCfg::default()
        },
        by_agent: Default::default(),
    };
    let s_g = Session::open(dir.clone(), &src900, CapsRegistry::in_memory()).unwrap();
    assert_eq!(s_g.compact_policy().effective_timeout_secs(), 900);
    s_g.set_config_option("ac.compact_timeout_secs", "off")
        .await
        .unwrap();
    assert_eq!(s_g.compact_policy().effective_timeout_secs(), 900);
    s_g.set_config_option("ac.compact_timeout_secs", "0")
        .await
        .unwrap();
    assert_eq!(
        s_g.compact_policy().effective_timeout_secs(),
        crate::server::CompactPolicy::DEFAULT_TIMEOUT_SECS
    );
    // Persisté : la réouverture relit compact.json.
    s.set_config_option("ac.compact_timeout_secs", "120")
        .await
        .unwrap();
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    assert_eq!(s2.compact_policy().effective_timeout_secs(), 120);
    let _ = std::fs::remove_dir_all(&dir);
}

/// setcfg `ac.compact_*` : override session effectif immédiatement
/// et persisté en compact.json (réouverture → toujours actif) ;
/// « off » sur un seuil = retour à la valeur héritée ; clés et
/// valeurs invalides rejetées.
#[tokio::test]
async fn compact_session_override() {
    let (s, dir) = tmp_session("compact-cfg");
    assert!(s.compact_policy().enabled); // hérité : src de test armée
    s.set_config_option("ac.compact_enabled", "off")
        .await
        .unwrap();
    assert!(!s.compact_policy().enabled);
    s.set_config_option("ac.compact_at_tokens", "50000")
        .await
        .unwrap();
    assert_eq!(s.compact_policy().at_tokens, Some(50_000));
    s.set_config_option("ac.compact_at_pct", "0.5")
        .await
        .unwrap();
    assert_eq!(s.compact_policy().at_pct, Some(0.5));
    // off → retour à l'hérité global (0.9), pas « pas de règle ».
    s.set_config_option("ac.compact_at_pct", "off")
        .await
        .unwrap();
    assert_eq!(s.compact_policy().at_pct, Some(0.9));
    // Persisté : la réouverture relit compact.json.
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    let p = s2.compact_policy();
    assert!(!p.enabled && p.at_tokens == Some(50_000) && p.at_pct == Some(0.9));
    // « inherit » = retrait de l'override enabled → retour à l'hérité
    // (alors que « off » = désactivé explicite, Some(false)).
    s.set_config_option("ac.compact_enabled", "inherit")
        .await
        .unwrap();
    assert!(s.compact_policy().enabled);
    // Rejets : clé inconnue, booléen, borne %.
    assert!(s2.set_config_option("ac.nope", "1").await.is_err());
    assert!(s2
        .set_config_option("ac.compact_enabled", "maybe")
        .await
        .is_err());
    assert!(s2
        .set_config_option("ac.compact_at_pct", "1.5")
        .await
        .is_err());
    // « 0 » ≠ « off » : 0 décoche la règle héritée (at_tokens Some(0)
    // → effectif None), off rend None = retour à l'hérité. Source
    // globale à at_tokens posé pour distinguer les deux.
    let src = CompactSrc {
        global: crate::server::CompactCfg {
            enabled: true,
            at_tokens: Some(80_000),
            at_pct: Some(0.9),
            timeout_secs: None,
        },
        by_agent: Default::default(),
    };
    let s3 = Session::open(dir.clone(), &src, CapsRegistry::in_memory()).unwrap();
    assert_eq!(s3.compact_policy().at_tokens, Some(50_000)); // override persistant
    s3.set_config_option("ac.compact_at_tokens", "0")
        .await
        .unwrap();
    assert!(s3.compact_policy().at_tokens.is_none()); // règle décochée
    s3.set_config_option("ac.compact_at_tokens", "off")
        .await
        .unwrap();
    assert_eq!(s3.compact_policy().at_tokens, Some(80_000)); // hérité global
    let _ = std::fs::remove_dir_all(&dir);
}

/// Setcfg à chaud : le seuil durci/réarmé alors que l'usage est
/// déjà au-dessus déclenche au prochain update — le reset de la
/// baseline (usage_seen) empêche `was` de rester vrai indéfiniment.
#[tokio::test]
async fn compact_setcfg_hot() {
    let (s, dir) = tmp_session("compact-hot-cfg");
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 100_000}});
    // Compact coupé pendant le dépassement → rien, mais la baseline
    // s'est posée sur cette valeur déjà haute.
    s.set_config_option("ac.compact_enabled", "off")
        .await
        .unwrap();
    s.handle_session_update(&usage(95_000)).await;
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    // Réarmé à chaud : sans le reset, was(exceeds(95k)) resterait
    // vrai → le déclencheur serait muet indéfiniment.
    s.set_config_option("ac.compact_enabled", "on")
        .await
        .unwrap();
    s.handle_session_update(&usage(95_500)).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Défaut #504 : `CompactCfg::default()` a `enabled = false` — une
/// session sans aucun override ne se fait JAMAIS compacter
/// automatiquement ; le franchissement du seuil émet le sysline
/// « zone à risque » une fois (#423) et l'utilisateur garde la main.
/// L'opt-in explicite (`ac.compact_enabled=on`, `[compact] enabled =
/// true`, override agent) réarme le déclencheur.
#[tokio::test]
async fn compact_default_disabled() {
    let src = CompactSrc {
        global: crate::server::CompactCfg::default(),
        by_agent: Default::default(),
    };
    let (s, dir) = tmp_session_src("compact-def-off", &src);
    assert!(!s.compact_policy().enabled);
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 100_000}});
    let sys_count = || -> usize {
        Journal::open(&dir)
            .unwrap()
            .read_page(&dir, None, 200)
            .unwrap()
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::System { text, .. } if text.contains("auto compact disabled") => {
                    Some(())
                }
                _ => None,
            })
            .count()
    };
    // Franchissement à 95 % : rien en file, un seul avertissement.
    s.handle_session_update(&usage(95_000)).await;
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    assert_eq!(sys_count(), 1);
    s.handle_session_update(&usage(96_000)).await;
    assert_eq!(sys_count(), 1);
    // Opt-in session → le prochain update au-dessus enrôle /compact.
    s.set_config_option("ac.compact_enabled", "on")
        .await
        .unwrap();
    s.handle_session_update(&usage(97_000)).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Auto-compact désactivé (#423) : le franchissement du seuil ne
/// enrôle JAMAIS /compact, mais reste signalé une fois par
/// franchissement — le sysline « auto compact disabled » garde
/// l'utilisateur informé de la zone à risque. « inherit » rend le
/// réglage à la config agent/global.
#[tokio::test]
async fn compact_disabled_warns_on_crossing() {
    let (s, dir) = tmp_session("compact-off-warn");
    let sys_texts = || -> Vec<String> {
        Journal::open(&dir)
            .unwrap()
            .read_page(&dir, None, 200)
            .unwrap()
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::System { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 100_000}});
    s.set_config_option("ac.compact_enabled", "off")
        .await
        .unwrap();
    s.handle_session_update(&usage(95_000)).await;
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    assert_eq!(
        sys_texts()
            .iter()
            .filter(|t| t.contains("auto compact disabled"))
            .count(),
        1
    );
    // Jauge toujours au-dessus → pas de rappel à chaque update.
    s.handle_session_update(&usage(96_000)).await;
    assert_eq!(
        sys_texts()
            .iter()
            .filter(|t| t.contains("auto compact disabled"))
            .count(),
        1
    );
    // Redescente puis nouveau franchissement → nouveau signal.
    s.handle_session_update(&usage(50_000)).await;
    s.handle_session_update(&usage(95_000)).await;
    assert_eq!(
        sys_texts()
            .iter()
            .filter(|t| t.contains("auto compact disabled"))
            .count(),
        2
    );
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    // inherit → politique héritée (enabled) : le prochain update
    // franchissant enrôle /compact normalement.
    s.set_config_option("ac.compact_enabled", "inherit")
        .await
        .unwrap();
    s.handle_session_update(&usage(97_000)).await;
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "/compact"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #403 : chaque mutation de la file émet `queue_changed` — le client
/// rafraîchit le bandeau/panneau sur ce signal, sans dépendre d'une
/// transition d'état qui peut ne jamais venir (pop suivi d'un tour
/// enchaîné, steer en vol…). Couvre enqueue, edit, promote, remove,
/// clear ; les index invalides n'émettent rien.
#[test]
fn queue_changed_on_mutations() {
    let (s, dir) = tmp_session("qchanged");
    s.enqueue_prompt("m1", false, PromptSrc::User);
    s.enqueue_prompt("m2", false, PromptSrc::User);
    // Index invalides → pas de mutation, pas de signal.
    assert!(!s.queue_edit(9, "x"));
    assert!(!s.queue_remove(9));
    assert!(!s.queue_promote(9));
    assert_eq!(s.clear_queue(), 2); // vidé → 1 signal de plus
                                    // clear sur file vide → rien à signaler.
    assert_eq!(s.clear_queue(), 0);
    let count = || {
        kinds(&dir)
            .iter()
            .filter(|k| **k == "queue_changed")
            .count()
    };
    assert_eq!(count(), 3, "{:?}", kinds(&dir));
    s.enqueue_prompt("m3", false, PromptSrc::User);
    assert!(s.queue_edit(0, "m3-edit"));
    assert!(s.queue_promote(0));
    assert!(s.queue_remove(0));
    // 2 enqueue + clear + m3 + edit + promote + remove = 7
    assert_eq!(count(), 7, "{:?}", kinds(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Classification des échecs session/prompt — pilote le retry :
/// auth > quota > rate_limit > model > other.
#[test]
fn error_classify() {
    use prompt::classify_error;
    // Message RÉEL Devin (modèle gratuit) : fenêtre avec reset
    // annoncé → throttle transitoire, JAMAIS quota de forfait.
    assert_eq!(
        classify_error(
            "acp session/prompt: Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. Your limit will reset in 4 hours 20 minutes (at 18:01 UTC)."
        ),
        "rate_limit"
    );
    assert_eq!(
        classify_error("Reached free model rate limit. Upgrade to a paid plan"),
        "rate_limit"
    );
    assert_eq!(classify_error("HTTP 429 too many requests"), "rate_limit");
    assert_eq!(classify_error("resource exhausted"), "rate_limit");
    // « quota » générique sans signal de forfait → rate_limit
    // (throttle transitoire, ex. quota par minute).
    assert_eq!(
        classify_error("quota exceeded for this account"),
        "rate_limit"
    );
    // Forfait épuisé — messages réels Cursor : quota mensuel /
    // crédits, pas de reset à la minute → état bloqué `quota`.
    assert_eq!(
        classify_error(
            "Error: You've hit your usage limit\nYou've saved $12.30 on API model usage this month with Pro. Switch to Auto for more usage or set a Spend Limit to continue with Sonnet. Your usage limits will reset when your monthly cycle ends on 12/1/2025."
        ),
        "quota"
    );
    assert_eq!(classify_error("Upgrade your plan to continue"), "quota");
    assert_eq!(classify_error("usage_limit_exceeded"), "quota");
    assert_eq!(
        classify_error("Your monthly cycle ends on 12/1/2025 — upgrade your plan"),
        "quota"
    );
    // Autres formes de forfait : crédits OpenAI/Anthropic.
    assert_eq!(classify_error("insufficient_quota"), "quota");
    assert_eq!(classify_error("You have run out of credits"), "quota");
    assert_eq!(classify_error("credit balance is too low"), "quota");
    // Fenêtre glissante (Codex : « usage limit … try again in … ») :
    // une échéance de reset exploitable → throttle `rate_limit`,
    // JAMAIS `quota` — la panne se lève seule à l'heure annoncée.
    assert_eq!(
        classify_error(
            "You've hit your usage limit. Try again in 3 hours 12 minutes (at 3:05 PM)."
        ),
        "rate_limit"
    );
    assert_eq!(
        classify_error("usage limit reached — resets in 45 minutes"),
        "rate_limit"
    );
    // « usage limit » SANS échéance parsable → forfait, bloqué.
    assert_eq!(classify_error("You've hit your usage limit"), "quota");
    // Claude : fenêtres 5 h / 7 j — « resets 11:50am (UTC) » et
    // « resets 3pm UTC » portent l'échéance en 12 h sans « in » →
    // throttle `rate_limit` avec reprise, JAMAIS quota de forfait.
    assert_eq!(
        classify_error(
            "claude result error_during_execution (type=rate_limit_error http=429 api_error=usage_limit_reached): You've hit your 5-hour limit · resets 11:50am (UTC)"
        ),
        "rate_limit"
    );
    assert_eq!(
        classify_error(
            "claude result error_during_execution (type=rate_limit_error http=429 api_error=usage_limit_reached): You've hit your 7-day limit · resets 3pm UTC"
        ),
        "rate_limit"
    );
    assert_eq!(classify_error("Invalid params: model foo"), "model");
    assert_eq!(classify_error("model not found"), "model");
    // codex-acp : refus de modèle ChatGPT-account (backend 400).
    assert_eq!(
            classify_error(
                "acp session/prompt: Internal error: The 'gpt-5.5' model is not supported when using Codex with a ChatGPT account."
            ),
            "model"
        );
    assert_eq!(classify_error("401 unauthorized"), "auth");
    assert_eq!(classify_error("invalid api key"), "auth");
    // auth prime sur les mots « quota »/« limit ».
    assert_eq!(classify_error("403 quota exceeded"), "auth");
    assert_eq!(classify_error("connection reset by peer"), "other");
    // Forme snake_case des erreurs API.
    assert_eq!(classify_error("error: rate_limit_error"), "rate_limit");
    // Codes nus = mot entier : timestamps/ids/ports ne matchent pas.
    assert_eq!(classify_error("ts=1704290000 port=4031"), "other");
    // acp-claude #380 : `result` subtype=success + is_error — le tour
    // s'est clos sur une erreur (API/auth), message explicite de
    // l'adaptateur. Auth et surcharge transitoire restent classés
    // pour le retry borné ; le reste → other, pas de retry auto.
    assert_eq!(
        classify_error(
            "acp session/prompt: claude reported error despite success subtype: Failed to authenticate: OAuth session expired and could not be refreshed [stop_reason=stop_sequence terminal_reason=api_error turns=1]"
        ),
        "auth"
    );
    assert_eq!(
        classify_error(
            "acp session/prompt: claude result error_during_execution (type=overloaded_error http=529 code=overloaded): Overloaded [terminal_reason=api_error turns=2]"
        ),
        "rate_limit"
    );
    assert_eq!(
        classify_error(
            "acp session/prompt: claude result error_during_execution (type=rate_limit_error http=429): Rate limit [terminal_reason=api_error]"
        ),
        "rate_limit"
    );
    assert_eq!(
        classify_error(
            "acp session/prompt: claude reported error despite success subtype (api_error=safety_monitor_blocked): blocked [terminal_reason=api_error]"
        ),
        "other"
    );
    // « upgrade » seul n'est pas une limite de débit.
    assert_eq!(
        classify_error("please upgrade your daemon to continue"),
        "other"
    );
    // #518 : backend agent mort — kind dédié `dead`, réparé par le
    // respawn watchdog, JAMAIS « other » terminal. « killed »
    // (cancel→kill volontaire du watchdog #501) n'est PAS un mort
    // interne : il garde son chemin respawn_req existant.
    assert_eq!(
        classify_error("acp session/prompt: claude process not running"),
        "dead"
    );
    assert_eq!(
        classify_error("acp session/prompt: claude process exited"),
        "dead"
    );
    assert_eq!(
        classify_error("Steer refused: agent process exited"),
        "dead"
    );
    assert_eq!(classify_error("agent exited unexpectedly"), "dead");
    assert_eq!(classify_error("claude process killed"), "other");
}

/// Backoff rate_limit : 60 s puis exponentiel, plafonné à 1 h ;
/// backoff long (8 h) pour les fenêtres de quota sans échéance.
#[test]
fn error_backoff() {
    assert_eq!(prompt::backoff_for(1), std::time::Duration::from_secs(60));
    assert_eq!(prompt::backoff_for(2), std::time::Duration::from_secs(120));
    assert_eq!(prompt::backoff_for(7), std::time::Duration::from_secs(3600));
    assert_eq!(
        prompt::backoff_for(30),
        std::time::Duration::from_secs(3600)
    );
    // Fenêtre de quota : même exponentiel, plafond 8 h.
    let cap = prompt::QUOTA_WINDOW_BACKOFF_CAP;
    assert_eq!(
        prompt::backoff_for_capped(1, cap),
        std::time::Duration::from_secs(60)
    );
    assert_eq!(
        prompt::backoff_for_capped(10, cap),
        std::time::Duration::from_secs(cap)
    );
    // quota_window : modèles gratuits / limites à horizon long.
    assert!(prompt::quota_window(
        "Reached free model rate limit. Upgrade to Max"
    ));
    assert!(prompt::quota_window(
        "rate limit — your limit will reset soon"
    ));
    assert!(!prompt::quota_window("HTTP 429 too many requests"));
    assert!(!prompt::quota_window("resource exhausted"));
}

/// parse_reset_at : durée relative (composée incluse), retry-after
/// nu, heure UTC absolue (jour J ou J+1) ; et les échéances
/// absurdes rejetées (> 24 h, > 5 min dans le passé) → backoff.
#[test]
fn reset_at_parsing() {
    let now = std::time::SystemTime::now();
    let at = |d: i64| prompt::unix_secs(now) + d;
    // « reset in 15 minutes » — le message réel du provider.
    let t = prompt::parse_reset_at(
        "Reached free model rate limit. Your limit will reset in 15 minutes (at 13:56 UTC)",
        now,
    )
    .unwrap();
    let d = prompt::unix_secs(t) - at(0);
    assert!((890..=910).contains(&d), "reset in 15min → ~900s, got {d}");
    // Durée COMPOSÉE réelle Devin : « 4 hours 20 minutes » = 15600 s.
    let t = prompt::parse_reset_at(
        "Reached free model rate limit. Your limit will reset in 4 hours 20 minutes (at 18:01 UTC).",
        now,
    )
    .unwrap();
    let d = prompt::unix_secs(t) - at(0);
    assert!(
        (15500..=15720).contains(&d),
        "reset in 4h20m → ~15600s, got {d}"
    );
    // « try again in 2 hours » → horizon 24 h → accepté (~7200 s).
    let t = prompt::parse_reset_at("try again in 2 hours", now).unwrap();
    let d = prompt::unix_secs(t) - at(0);
    assert!(
        (7100..=7300).contains(&d),
        "try again in 2h → ~7200s, got {d}"
    );
    // « retry-after: 120 » → secondes nues (convention HTTP).
    let t = prompt::parse_reset_at("HTTP 429 — retry-after: 120", now).unwrap();
    assert_eq!(prompt::unix_secs(t) - at(0), 120);
    // Heure absolue UTC : « at HH:MM UTC » — calcule l'écart réel.
    // Le rollover J+1 est géré : une heure déjà passée ce jour vise
    // le lendemain (reset de quota quotidien annoncé le soir).
    let hhmm = {
        let dt = chrono::DateTime::<chrono::Utc>::from(now);
        use chrono::Timelike;
        let target = dt + chrono::Duration::minutes(10);
        format!("{:02}:{:02}", target.hour(), target.minute())
    };
    let msg = format!("quota exceeded (at {hhmm} UTC)");
    let t = prompt::parse_reset_at(&msg, now).unwrap();
    let d = prompt::unix_secs(t) - at(0);
    // +10 min → ~600 s ; si l'heure construite appartient au jour
    // suivant (bascule de minuit), le candidat J+1 la ramène à ~600.
    assert!((530..=610).contains(&d), "at HH:MM UTC → ~600s, got {d}");
    // Sans fuseau → pas d'heure absolue (« meet at 5:30 » ignoré).
    assert!(prompt::parse_reset_at("meet at 5:30", now).is_none());
    // « reset in 3 days » → > 24 h → None.
    assert!(prompt::parse_reset_at("reset in 3 days", now).is_none());
    // Message sans échéance → None.
    assert!(prompt::parse_reset_at("429 too many requests", now).is_none());
}

/// Formes horloge 12 h de claude : « resets 11:50am (UTC) »,
/// « reset at 3pm UTC », « resets 6:30 PM UTC » — suffixe am/pm +
/// fuseau explicite, sans « in ». Sans fuseau → pas d'échéance
/// (heure locale ambigue).
#[test]
fn reset_at_claude_clock() {
    let now = std::time::SystemTime::now();
    let at = prompt::unix_secs(now);
    // « resets H:MMam/pm (UTC) » où H:MM est now+10 min en UTC.
    let t12 = {
        let dt = chrono::DateTime::<chrono::Utc>::from(now) + chrono::Duration::minutes(10);
        use chrono::Timelike;
        let h12 = dt.hour() % 12;
        let h12 = if h12 == 0 { 12 } else { h12 };
        format!(
            "{}:{:02}{}",
            h12,
            dt.minute(),
            if dt.hour() < 12 { "am" } else { "pm" }
        )
    };
    for msg in [
        format!("You've hit your 5-hour limit · resets {t12} (UTC)"),
        format!("reset at {t12} UTC"),
        format!("usage_limit_reached — resets {t12} (utc)."),
    ] {
        let t =
            prompt::parse_reset_at(&msg, now).unwrap_or_else(|| panic!("parse_reset_at({msg:?})"));
        let d = prompt::unix_secs(t) - at;
        assert!((530..=610).contains(&d), "{msg:?} → ~600s, got {d}");
    }
    // Heure pleine « 3pm » : candidat jour J puis J+1 — l'heure UTC
    // du reset est toujours 15:00, jamais une heure locale devinée.
    let t = prompt::parse_reset_at("You've hit your 7-day limit · resets 3pm UTC", now)
        .expect("resets 3pm UTC");
    let dt = chrono::DateTime::<chrono::Utc>::from(t);
    use chrono::Timelike;
    assert_eq!((dt.hour(), dt.minute()), (15, 0));
    // « resets 5:30 » sans fuseau → None (pas d'heure absolue sûre).
    assert!(prompt::parse_reset_at("resets 5:30", now).is_none());
    // « resetting » ne matche pas le mot-clé reset + espace.
    assert!(prompt::parse_reset_at("resetting at 3pm UTC", now).is_none());
}

/// hold_error calé sur l'échéance annoncée : retry_at persisté
/// ≈ now + délai annoncé (+ jitter), et un second échec DANS la
/// fenêtre n'incrémente pas le count ni ne repousse l'échéance.
#[tokio::test]
async fn rate_limit_announced_window() {
    let (s, dir) = tmp_session("rl-window");
    s.hold_error(
        "rate_limit",
        "rate limit — your limit will reset in 15 minutes",
    );
    let le = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le.count, 1);
    let retry1 = le.retry_at.expect("retry_at set");
    let now = prompt::unix_secs(std::time::SystemTime::now());
    let d = retry1 - now;
    assert!((870..=930).contains(&d), "retry ~15min+jitter, got {d}");
    // Second échec immédiat (même fenêtre) : count figé, échéance
    // recalée sur la même fenêtre — pas de backoff doublé.
    s.hold_error(
        "rate_limit",
        "rate limit — your limit will reset in 15 minutes",
    );
    let le2 = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le2.count, 1, "in-window failure: count not incremented");
    assert!(le2.retry_at.unwrap() > now, "deadline kept");
    // Un kind différent repart à 1.
    s.hold_error("model", "model not found");
    assert_eq!(s.meta_snapshot().last_error.unwrap().count, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reset annoncé LOINTAIN (fenêtre de quota quotidienne, message
/// réel Devin « 4 hours 20 minutes ») : retry_at calé sur l'heure
/// du reset — pas de clamp à 1 h qui réessaierait avant l'échéance.
#[tokio::test]
async fn rate_limit_far_reset_window() {
    let (s, dir) = tmp_session("rl-far");
    s.hold_error(
        "rate_limit",
        "acp session/prompt: Reached free model rate limit. Your limit will reset in 4 hours 20 minutes (at 18:01 UTC).",
    );
    let le = s.meta_snapshot().last_error.unwrap();
    let retry = le.retry_at.expect("retry_at set");
    let now = prompt::unix_secs(std::time::SystemTime::now());
    let d = retry - now;
    // ~4 h 20 min + jitter 5-15 s — bien au-delà de l'ancien clamp 1 h.
    assert!(
        (15400..=15800).contains(&d),
        "retry ~4h20m+jitter, got {d}s"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Le `resetsAt` epoch de l'instantané rate_limit (machine-exact)
/// prime sur le parsing du texte d'erreur : « reset in 15 minutes »
/// ne doit PAS recalculer l'échéance quand le provider a annoncé un
/// reset différent.
#[tokio::test]
async fn rate_limit_structured_reset_priority() {
    let (s, dir) = tmp_session("rl-struct-prio");
    let now = prompt::unix_secs(std::time::SystemTime::now()) as u64;
    let reset = now + 7200;
    s.note_rate_limit(proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: Some(reset),
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: Some(reset),
        }],
        ..Default::default()
    });
    s.hold_error("rate_limit", "rate limit — reset in 15 minutes");
    let le = s.meta_snapshot().last_error.unwrap();
    let retry = le.retry_at.expect("retry_at set");
    let d = retry - prompt::unix_secs(std::time::SystemTime::now());
    assert!(
        (7000..=7300).contains(&d),
        "retry calé sur resetsAt structuré ~2h, got {d}s"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `classify_turn_error` : un `quota` texte alors qu'un snapshot
/// limited avec `resetsAt` exact est DÉJÀ connu (rate_limit_event
/// arrivé avant le result — ordre normal claude) est reclassé
/// `rate_limit` : throttle à échéance, pas forfait bloqué.
#[test]
fn rate_limit_structured_classifies_quota_as_throttle() {
    let (s, dir) = tmp_session("rl-classify");
    // Sans snapshot : le texte seul décide — quota bloqué.
    assert_eq!(
        s.classify_turn_error("You've hit your usage limit"),
        "quota"
    );
    let now = prompt::unix_secs(std::time::SystemTime::now()) as u64;
    let reset = now + 3600;
    s.note_rate_limit(proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: Some(reset),
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: Some(reset),
        }],
        ..Default::default()
    });
    assert_eq!(
        s.classify_turn_error("You've hit your usage limit"),
        "rate_limit"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fenêtre 7 j : le resetsAt structuré (~3 j, au-delà de l'horizon
/// texte de 24 h) programme quand même UNE reprise à l'échéance —
/// et un quota mal classé (texte sans échéance) est converti en
/// rate_limit dès que l'event limited arrive, AVEC la livraison
/// fautive re-enfilée pour que la reprise rejoue réellement un tour.
#[tokio::test]
async fn rate_limit_structured_seven_day_and_quota_conversion() {
    let (s, dir) = tmp_session("rl-7d");
    let now = prompt::unix_secs(std::time::SystemTime::now()) as u64;
    let reset = now + 3 * 86400;
    // D'abord l'erreur classée quota (aucun timer, retry_at absent) et
    // la livraison fautive conservée par le drain.
    s.hold_error("quota", "You've hit your usage limit");
    *s.last_failed_prompt.lock().unwrap() = Some(QueuedPrompt {
        text: "reprends là où on en était".into(),
        src: PromptSrc::UserJournaled,
        peer: None,
    });
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_none());
    // Puis l'event structuré limited arrive : conversion + reprise
    // programmée à l'échéance seven_day + prompt fautif re-enfilé.
    s.note_rate_limit(proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("seven_day".into()),
        resets_at: Some(reset),
        windows: vec![proto::RateLimitWindow {
            name: "seven_day".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: Some(reset),
        }],
        ..Default::default()
    });
    let le = s.meta_snapshot().last_error.unwrap();
    assert_eq!(
        le.kind, "rate_limit",
        "quota converti par l'event structuré"
    );
    let retry = le.retry_at.expect("retry_at set");
    let d = retry - prompt::unix_secs(std::time::SystemTime::now());
    assert!(
        (3 * 86400 - 120..=3 * 86400 + 120).contains(&d),
        "retry ~3j sur resetsAt seven_day, got {d}s"
    );
    assert!(s.error_held());
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_some());
    // Le prompt fautif est de retour en tête de file : la reprise
    // programmée rejouera un vrai tour au lieu de tirer à vide.
    let q = s.prompt_queue.lock().unwrap();
    assert_eq!(q.front().unwrap().text, "reprends là où on en était");
    drop(q);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Course ACP : le snapshot limited arrive APRÈS la classification
/// `quota` du tour mais AVANT l'installation du hold — le
/// réarmement de note_rate_limit est alors sans effet (error_held
/// faux). hold_error doit réévaluer à l'installation : conversion +
/// re-enfilement du prompt fautif.
#[tokio::test]
async fn rate_limit_structured_hold_install_reclassifies() {
    let (s, dir) = tmp_session("rl-race");
    // 1. Classification quota : aucun snapshot encore visible.
    assert_eq!(
        s.classify_turn_error("You've hit your usage limit"),
        "quota"
    );
    // 2. Le rate_limit_event limited arrive entre-temps — la
    //    conversion de note_rate_limit sort sans effet (pas de hold).
    let now = prompt::unix_secs(std::time::SystemTime::now()) as u64;
    let reset = now + 3600;
    s.note_rate_limit(proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: Some(reset),
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: Some(reset),
        }],
        ..Default::default()
    });
    // 3. Le drain installe le hold avec le kind quota classé — il
    //    doit reclasser rate_limit, armer le timer ET re-enfiler la
    //    livraison fautive conservée.
    *s.last_failed_prompt.lock().unwrap() = Some(QueuedPrompt {
        text: "continue".into(),
        src: PromptSrc::UserJournaled,
        peer: None,
    });
    s.hold_error("quota", "You've hit your usage limit");
    let le = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le.kind, "rate_limit", "quota reclassé à l'install du hold");
    let retry = le.retry_at.expect("retry_at set");
    let d = retry - prompt::unix_secs(std::time::SystemTime::now());
    assert!(
        (3400..=3700).contains(&d),
        "retry ~1h sur resetsAt, got {d}s"
    );
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_some());
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "continue"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un premier snapshot Limited SANS reset peut être enrichi du
/// resetsAt par l'event suivant : même classe (pas de transition,
/// pas de sysline) mais l'échéance armée est recalée sur la valeur
/// structurée exacte.
#[tokio::test]
async fn rate_limit_structured_enriches_held_window() {
    let (s, dir) = tmp_session("rl-enrich");
    let now = prompt::unix_secs(std::time::SystemTime::now()) as u64;
    // Snapshot limited sans aucune échéance : hold_error retombe sur
    // le parsing texte (« reset in 15 minutes » → ~900 s).
    s.note_rate_limit(proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: None,
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: None,
        }],
        ..Default::default()
    });
    s.hold_error("rate_limit", "rate limit — reset in 15 minutes");
    let retry1 = s.meta_snapshot().last_error.unwrap().retry_at.unwrap();
    let d1 = retry1 - prompt::unix_secs(std::time::SystemTime::now());
    assert!((800..=1000).contains(&d1), "retry texte ~15min, got {d1}");
    // L'event suivant enrichit le même état limited du resetsAt
    // structuré (~2 h) : recalage sans transition de classe.
    let reset = now + 7200;
    s.note_rate_limit(proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: Some(reset),
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: Some(reset),
        }],
        ..Default::default()
    });
    let retry2 = s.meta_snapshot().last_error.unwrap().retry_at.unwrap();
    let d2 = retry2 - prompt::unix_secs(std::time::SystemTime::now());
    assert!(
        (7000..=7300).contains(&d2),
        "retry recalé sur resetsAt structuré ~2h, got {d2}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Forfait épuisé (kind=quota, message réel Cursor) : état error
/// SANS timer de retry et retry_at absent — bloqué jusqu'à action
/// humaine, jamais de boucle.
#[tokio::test]
async fn quota_hold_blocked() {
    let (s, dir) = tmp_session("quota-hold");
    s.hold_error(
        "quota",
        "acp session/prompt: Error: You've hit your usage limit. Your usage limits will reset when your monthly cycle ends on 12/1/2025.",
    );
    let m = s.meta_snapshot();
    assert_eq!(m.state, "error");
    let le = m.last_error.unwrap();
    assert_eq!(le.kind, "quota");
    assert_eq!(le.count, 1);
    assert!(le.retry_at.is_none(), "quota: no scheduled retry");
    assert!(s.error_held());
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_none());
    // clear_error reste la sortie (action explicite).
    s.clear_error();
    assert!(!s.error_held());
    assert!(s.meta_snapshot().last_error.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// hold_error pose l'état « error », la trace persistée (count
/// incrémenté tant que le kind se répète) et la retenue ;
/// clear_error lève le tout. rate_limit → timer armé, autres kinds
/// → jamais de retry automatique.
#[tokio::test]
async fn error_hold_cycle() {
    let (s, dir) = tmp_session("error-hold");
    s.hold_error("model", "model not found");
    let m = s.meta_snapshot();
    assert_eq!(m.state, "error");
    let le = m.last_error.unwrap();
    assert_eq!(le.kind, "model");
    assert_eq!(le.count, 1);
    assert!(!le.message.is_empty());
    assert!(s.error_held());
    // Timer absent pour model (jamais de retry auto).
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_none());

    // Re-échec même kind → count++, hold ré-armé.
    s.hold_error("model", "still missing");
    assert_eq!(s.meta_snapshot().last_error.unwrap().count, 2);
    assert!(s.error_held());

    // rate_limit → timer armé (retry programmé).
    s.hold_error("rate_limit", "429");
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_some());
    // count repart à 1 : kind différent = nouvelle série.
    assert_eq!(s.meta_snapshot().last_error.unwrap().count, 1);

    // Action explicite : tout tombe. L'état repasse « idle »
    // seulement si l'agent vit — ici pas de process, « error »
    // reste (un dead/on_agent_exit fera foi de l'état final).
    s.clear_error();
    assert!(!s.error_held());
    let m = s.meta_snapshot();
    assert!(m.last_error.is_none());
    assert_eq!(m.state, "error");

    // Persisté dans meta.json : la trace écrite est relue à l'open.
    s.hold_error("auth", "401");
    let s2 = Session::open(dir.clone(), &test_compact_src(), CapsRegistry::in_memory()).unwrap();
    let le2 = s2.meta_snapshot().last_error.unwrap();
    assert_eq!(le2.kind, "auth");
    assert_eq!(s2.meta_snapshot().state, "error");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #502 : `other` transitoire (« ended its turn without output »,
/// coupure provider/transport) a sa reprise bornée — même mécanique
/// que rate_limit (timer + retry_at + drain) mais plafonnée à
/// TRANSIENT_MAX_RETRIES ; au-delà la retenue devient définitive.
/// Un `other` non transitoire reste sans retry.
#[tokio::test]
async fn transient_other_bounded_retry() {
    let (s, dir) = tmp_session("transient-other");
    let msg = "acp session/prompt: The model ended its turn without \
               producing any output";
    s.hold_error("other", msg);
    let le = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le.kind, "other");
    assert_eq!(le.count, 1);
    assert!(le.retry_at.is_some(), "transient: retry scheduled");
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_some());
    // Échecs répétés du même transitoire : le count avance, le retry
    // reste armé jusqu'au budget.
    for want in 2..=prompt::TRANSIENT_MAX_RETRIES {
        s.hold_error("other", msg);
        let le = s.meta_snapshot().last_error.unwrap();
        assert_eq!(le.count, want);
        assert!(le.retry_at.is_some(), "attempt {want}: still retrying");
    }
    // Budget épuisé : hold définitif, plus de timer ni d'échéance.
    s.hold_error("other", msg);
    let le = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le.count, prompt::TRANSIENT_MAX_RETRIES + 1);
    assert!(le.retry_at.is_none(), "budget exhausted: permanent hold");
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_none());
    // Un `other` sans marqueur transitoire : jamais de retry.
    s.clear_error();
    s.hold_error("other", "internal compiler panic in agent runtime");
    let le = s.meta_snapshot().last_error.unwrap();
    assert!(le.retry_at.is_none());
    assert!(s
        .error_hold
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .timer
        .is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #500 : `at` = premier échec de la série — conservé tant que le
/// kind ne change pas. Les retries auto rate_limit repassent par
/// working→error (state_since repart à zéro à chaque tentative) :
/// sans cette sémantique l'âge « en erreur depuis … » du client
/// ne dirait que le temps depuis le dernier essai.
#[tokio::test]
async fn error_series_at_preserved() {
    let (s, dir) = tmp_session("error-series-at");
    s.hold_error("rate_limit", "429");
    let at1 = s.meta_snapshot().last_error.unwrap().at.clone();
    // Cycle de retry : working entre deux holds — la série continue.
    s.set_state("working");
    s.set_state("error");
    s.hold_error("rate_limit", "429 again");
    let le = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le.at, at1);
    // Dans la fenêtre de retry (retry_at pas échu) le count ne
    // s'incrémente pas — seule la série compte pour `at`.
    assert_eq!(le.count, 1);
    // Kind différent = nouvelle série → nouvel horodatage.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    s.hold_error("quota", "quota exhausted");
    let le2 = s.meta_snapshot().last_error.unwrap();
    assert_eq!(le2.kind, "quota");
    assert_eq!(le2.count, 1);
    assert_ne!(le2.at, at1);
    // Trace effacée (succès/clear) → la prochaine erreur repart à zéro.
    // now_iso est à la milliseconde : dormir pour garantir un `at`
    // distinct (assert_ne serait flaky sinon).
    s.clear_last_error();
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    s.hold_error("rate_limit", "429");
    assert_ne!(s.meta_snapshot().last_error.unwrap().at, le2.at);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Succès de tour : la trace d'erreur s'efface (clear_last_error
/// est le no-op bon marché du chemin nominal).
#[test]
fn error_clear_on_success() {
    let (s, dir) = tmp_session("error-clear");
    s.set_last_error("other", "boom", 1, None);
    assert!(s.meta_snapshot().last_error.is_some());
    s.clear_last_error();
    assert!(s.meta_snapshot().last_error.is_none());
    // Appel répété : no-op, pas de réécriture.
    s.clear_last_error();
    let _ = std::fs::remove_dir_all(&dir);
}

/// #183 : rename pendant un tour — l'appel ACP est retenu jusqu'au
/// prochain point ordonné (un RPC pendant session/prompt pouvait
/// avorter le tour en silence) ; la meta locale est posée d'office.
#[tokio::test]
async fn rename_defere_pendant_tour() {
    let (s, dir) = tmp_session("rename-defer");
    // Idle : rien de retenu — l'envoi part directement (no-op ici
    // sans native_session_id, le pending reste vide).
    s.rename("idle-title").await;
    assert_eq!(s.meta_snapshot().title, "idle-title");
    assert!(s.pending_rename.lock().unwrap().is_none());
    // Tour en vol : meta posée d'office, envoi ACP différé.
    s.busy.store(true, Ordering::SeqCst);
    s.rename("mid-turn").await;
    assert_eq!(s.meta_snapshot().title, "mid-turn");
    assert_eq!(
        s.pending_rename.lock().unwrap().as_deref(),
        Some("mid-turn")
    );
    // Rafale : seul le dernier titre est retenu.
    s.rename("mid-turn-2").await;
    assert_eq!(
        s.pending_rename.lock().unwrap().as_deref(),
        Some("mid-turn-2")
    );
    // Fin de tour : le pending est consommé (send no-op sans agent).
    s.busy.store(false, Ordering::SeqCst);
    s.flush_pending_rename().await;
    assert!(s.pending_rename.lock().unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #183 : texte/pensée/tool call comptent comme sorties de tour —
/// la détection « end_turn sans rien produit » raisonne dessus.
#[test]
fn is_agent_output_kinds() {
    assert!(Session::is_agent_output(&EventKind::AgentText {
        text: "x".into()
    }));
    assert!(Session::is_agent_output(&EventKind::ToolCallUpdate {
        call_id: "c".into(),
        status: proto::ToolStatus::Running,
        excerpt: None,
        blob: None,
        size: None,
        diff: None,
        diff_blob: None,
        diff_size: None,
    }));
    for k in [
        EventKind::System {
            text: "s".into(),
            code: None,
            params: None,
        },
        EventKind::Error {
            message: "e".into(),
        },
        EventKind::UserMessage {
            text: "u".into(),
            steer: false,
            origin: None,
            spawn_prompt: false,
        },
    ] {
        assert!(!Session::is_agent_output(&k));
    }
}

/// Replay « refill » (session/load skip_replay=false — fork,
/// rebind) : les events rejoués sont journalisés
/// pour compléter le journal (paging `events`, recherche) mais
/// PAS broadcastés aux abonnés — le client recharge sa queue au
/// marqueur `history_replayed` de fin de load (#300). Ni le
/// resume normal (loading_replay, skip_replay=true) ni le live
/// ne sont concernés.
#[tokio::test]
async fn replay_refill_journal_only() {
    let (s, dir) = tmp_session("replay-refill");
    let mut rx = s.events_tx.subscribe();
    // Load refill en vol : load actif SANS loading_replay
    // (skip_replay=false — journal à reconstruire).
    s.load_active.store(true, Ordering::SeqCst);
    s.loading_replay.store(false, Ordering::SeqCst);
    s.handle_session_update(&serde_json::json!({
        "update": {"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "historique rejoué"}}
    }))
    .await;
    // L'update non-chunk flush le texte accumulé puis s'auto-émet.
    s.handle_session_update(&serde_json::json!({
        "update": {"sessionUpdate": "usage_update", "used": 10, "size": 100}
    }))
    .await;
    // Journal complet…
    assert!(kinds(&dir).contains(&"agent_text"));
    assert!(kinds(&dir).contains(&"usage_update"));
    // …mais rien n'a été poussé aux abonnés.
    assert!(rx.try_recv().is_err());
    // Les syslines de progression passent quand même (emit_live).
    *s.replay_report_at.lock().unwrap() =
        std::time::Instant::now() - std::time::Duration::from_secs(11);
    s.note_load_progress();
    assert!(matches!(
        rx.try_recv().map(|e| e.kind),
        Ok(EventKind::System { .. })
    ));
    // Fin du load : le marqueur est journalisé ET broadcasté.
    s.end_load_replay();
    assert!(kinds(&dir).contains(&"history_replayed"));
    assert!(matches!(
        rx.try_recv().map(|e| e.kind),
        Ok(EventKind::HistoryReplayed { events: _ })
    ));
    // Après le load, le live repasse normalement.
    s.emit(EventKind::System {
        text: "live".into(),
        code: None,
        params: None,
    });
    assert!(matches!(
        rx.try_recv().map(|e| e.kind),
        Ok(EventKind::System { .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Timeline des changements de config (#447) : `note_config_timeline`
/// n'émet un sysline `config_changed` que pour les écarts de valeur
/// effective — première occurrence sans `old`, re-pass à l'identique
/// sans doublon, meta.model/meta.mode font foi pour les clés
/// canoniques (uid catalogue, agents sans config_options).
#[test]
fn config_timeline_diffs() {
    let (s, dir) = tmp_session("cfg-timeline");
    let events = |dir: &Path| -> Vec<serde_json::Value> {
        Journal::open(dir)
            .unwrap()
            .read_page(dir, None, 500)
            .unwrap()
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::System {
                    code: Some(c),
                    params: Some(p),
                    ..
                } if c == "config_changed" => Some(p.clone()),
                _ => None,
            })
            .collect()
    };
    {
        let mut m = s.meta.lock().unwrap();
        m.model = Some("alpha".into());
        m.mode = Some("plan".into());
        m.config_options = vec![
            proto::ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                current_value: "alpha".into(),
                ..Default::default()
            },
            proto::ConfigOption {
                id: "thought_level".into(),
                name: "Effort".into(),
                current_value: "low".into(),
                ..Default::default()
            },
            // Alias category=mode/id autre : meta.mode ne le
            // synchronise pas — il doit rester visible sous son id.
            proto::ConfigOption {
                id: "mode_alias".into(),
                category: "mode".into(),
                name: "Mode alias".into(),
                current_value: "subtle".into(),
                ..Default::default()
            },
        ];
    }
    s.note_config_timeline();
    // Clés triées : mode, mode_alias (« _ » < « l »), model (label de
    // l'option), puis l'option tierce — sans `old` (1res occurrences).
    let evs = events(&dir);
    assert_eq!(evs.len(), 4, "{evs:?}");
    assert_eq!(evs[0]["id"], "mode");
    assert_eq!(evs[0]["new"], "plan");
    assert!(evs[0].get("old").is_none());
    assert_eq!(evs[1]["id"], "mode_alias");
    assert_eq!(evs[1]["new"], "subtle");
    assert_eq!(evs[1]["label"], "Mode alias");
    assert_eq!(evs[2]["id"], "model");
    assert_eq!(evs[2]["new"], "alpha");
    assert_eq!(evs[2]["label"], "Model");
    assert_eq!(evs[3]["id"], "thought_level");
    assert_eq!(evs[3]["new"], "low");
    assert_eq!(evs[3]["label"], "Effort");
    // Re-pass à l'identique : aucun doublon.
    s.note_config_timeline();
    assert_eq!(events(&dir).len(), 4);
    // Changement partiel : model + effort bougent, mode reste.
    {
        let mut m = s.meta.lock().unwrap();
        m.model = Some("beta".into());
        if let Some(o) = m
            .config_options
            .iter_mut()
            .find(|o| o.id == "thought_level")
        {
            o.current_value = "high".into();
        }
    }
    s.note_config_timeline();
    let evs = events(&dir);
    assert_eq!(evs.len(), 6, "{evs:?}");
    assert_eq!(evs[4]["id"], "model");
    assert_eq!(evs[4]["old"], "alpha");
    assert_eq!(evs[4]["new"], "beta");
    assert_eq!(evs[5]["id"], "thought_level");
    assert_eq!(evs[5]["old"], "low");
    assert_eq!(evs[5]["new"], "high");
    // set_model_meta (voie catalogue) : même funnel, uid catalogue
    // journalisé tel quel.
    s.set_model_meta(Some("catalogue-uid".into()), Some("catalogue".into()));
    let evs = events(&dir);
    assert_eq!(evs.len(), 7, "{evs:?}");
    assert_eq!(evs[6]["id"], "model");
    assert_eq!(evs[6]["old"], "beta");
    assert_eq!(evs[6]["new"], "catalogue-uid");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #460 : rate_limit_update — l'instantané est toujours stocké
/// (session_info frais) mais l'event `rate_limit` n'est journalisé
/// qu'au changement significatif ; les transitions ok ↔ limited
/// laissent une sysline i18n, le reste reste silencieux.
#[test]
fn rate_limit_dedup_and_transition_syslines() {
    let (s, dir) = tmp_session("ratelimit");
    let mk = |status: &str, util: f64| proto::RateLimitInfo {
        status: status.into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: Some(4_000_000_000),
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: status.into(),
            utilization: util,
            resets_at: Some(4_000_000_000),
        }],
        ..Default::default()
    };
    // État initial allowed : event rate_limit, pas de sysline.
    s.note_rate_limit(mk("allowed", 0.05));
    // Dérive dans le même palier 5 % : rien d'émis, mais l'instantané
    // stocké suit (session_info).
    s.note_rate_limit(mk("allowed", 0.07));
    assert_eq!(
        s.rate_limit_snapshot().unwrap().windows[0].utilization,
        0.07
    );
    // Palier franchi : nouvel event, toujours pas de sysline.
    s.note_rate_limit(mk("allowed", 0.12));
    // Transition limited : event + sysline rate_limited.
    s.note_rate_limit(mk("rejected", 1.0));
    // Identique à l'identique : dédupliqué.
    s.note_rate_limit(mk("rejected", 1.0));
    // Retour allowed : event + sysline rate_limit_cleared.
    s.note_rate_limit(mk("allowed", 0.0));

    let j = Journal::open(&dir).unwrap();
    let page = j.read_page(&dir, None, 100).unwrap();
    let tags: Vec<&str> = page.iter().map(|e| e.kind.type_tag()).collect();
    assert_eq!(
        tags,
        [
            "rate_limit",
            "rate_limit",
            "rate_limit",
            "system",
            "rate_limit",
            "system"
        ],
        "{tags:?}"
    );
    let codes: Vec<Option<&str>> = page
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::System { code, .. } => Some(code.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(codes, [Some("rate_limited"), Some("rate_limit_cleared")]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #460 revue : `allowed_warning` n'est PAS une limitation — ni
/// sysline « atteint », ni masquage de la transition rejected qui
/// suit. Et le délai de la sysline vient de la fenêtre BLOQUANTE
/// (seven_day), pas du reset five_hour plus proche.
#[test]
fn rate_limit_warning_not_limited_and_blocking_reset() {
    let (s, dir) = tmp_session("ratelimit-warn");
    let now = prompt::unix_secs(std::time::SystemTime::now()) as u64;
    let mk = |status: &str, wins: Vec<proto::RateLimitWindow>| proto::RateLimitInfo {
        status: status.into(),
        rate_limit_type: Some("seven_day".into()),
        resets_at: None,
        windows: wins,
        ..Default::default()
    };
    let five = |status: &str| proto::RateLimitWindow {
        name: "five_hour".into(),
        status: status.into(),
        utilization: 0.4,
        resets_at: Some(now + 3600),
    };
    let seven = |status: &str| proto::RateLimitWindow {
        name: "seven_day".into(),
        status: status.into(),
        utilization: 0.95,
        resets_at: Some(now + 3 * 86400),
    };

    // allowed → allowed_warning : event (jauge warn) mais AUCUNE
    // sysline — le quota n'est pas atteint.
    s.note_rate_limit(mk("allowed", vec![five("allowed"), seven("allowed")]));
    s.note_rate_limit(mk(
        "allowed_warning",
        vec![five("allowed_warning"), seven("allowed_warning")],
    ));
    // allowed_warning → rejected : la VRAIE transition doit émettre
    // rate_limited (le warn ne doit pas l'avoir masquée), avec le
    // reset seven_day (~3 j), pas five_hour (~1 h).
    s.note_rate_limit(mk("rejected", vec![five("allowed"), seven("rejected")]));
    // rejected → allowed : sysline cleared.
    s.note_rate_limit(mk("allowed", vec![five("allowed"), seven("allowed")]));

    let j = Journal::open(&dir).unwrap();
    let page = j.read_page(&dir, None, 100).unwrap();
    let sysl: Vec<(&str, &serde_json::Value)> = page
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::System {
                code,
                params: Some(p),
                ..
            } => Some((code.as_deref().unwrap_or(""), p)),
            _ => None,
        })
        .collect();
    assert_eq!(sysl.len(), 2, "warn silencieux, limited+cleared : {sysl:?}");
    assert_eq!(sysl[0].0, "rate_limited");
    assert_eq!(sysl[0].1["window"], "seven_day");
    let secs = sysl[0].1["secs"].as_u64().unwrap();
    assert!(
        (3 * 86400 - 60..=3 * 86400).contains(&secs),
        "reset de la fenêtre bloquante seven_day (~3j), got {secs}s"
    );
    assert_eq!(sysl[1].0, "rate_limit_cleared");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #460 revue round 3 : `status: rejected` + `isUsingOverage: true`
/// = quota nominal dépassé mais servi par l'extra usage — l'agent
/// répond encore → Warn, pas de sysline « atteint ». Le Limited ne
/// revient que quand l'overage est lui-même rejeté.
#[test]
fn rate_limit_overage_covered_is_warn() {
    let (s, dir) = tmp_session("ratelimit-overage");
    let mk = |using: bool, over: &str| proto::RateLimitInfo {
        status: "rejected".into(),
        rate_limit_type: Some("five_hour".into()),
        resets_at: Some(4_000_000_000),
        is_using_overage: Some(using),
        overage_status: Some(over.into()),
        windows: vec![proto::RateLimitWindow {
            name: "five_hour".into(),
            status: "rejected".into(),
            utilization: 1.0,
            resets_at: Some(4_000_000_000),
        }],
        ..Default::default()
    };
    // rejected couvert par l'overage (status allowed) : event mais
    // aucune sysline — l'agent est toujours servi.
    s.note_rate_limit(mk(true, "allowed"));
    // Overage lui-même rejeté : le blocage devient réel → sysline.
    s.note_rate_limit(mk(true, "rejected"));
    // Retour allowed : cleared.
    s.note_rate_limit(proto::RateLimitInfo {
        status: "allowed".into(),
        ..Default::default()
    });

    let j = Journal::open(&dir).unwrap();
    let page = j.read_page(&dir, None, 100).unwrap();
    let codes: Vec<Option<&str>> = page
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::System { code, .. } => Some(code.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        codes,
        [Some("rate_limited"), Some("rate_limit_cleared")],
        "warn overage silencieux, limited+cleared : {codes:?}"
    );
    // Les trois snapshots ont quand même produit des events
    // rate_limit (signature change à chaque étape).
    let rl_events = page
        .iter()
        .filter(|e| e.kind.type_tag() == "rate_limit")
        .count();
    assert_eq!(rl_events, 3, "{rl_events}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Le quota de COMPTE devin arrive par une sonde externe, pas
/// par le flux agent — `note_rate_limit_polled` stocke toujours le
/// snapshot (session_info frais) mais ne journalise RIEN pour une
/// session sans agent vivant : un quota global ne doit pas passer
/// pour une activité locale (mtime events.jsonl → purge, last_event_ts
/// → LRU). tmp_session n'a pas de stdin → is_alive() == false.
#[test]
fn rate_limit_polled_snapshot_without_agent_is_silent() {
    let (s, dir) = tmp_session("ratelimit-polled");
    assert!(!s.is_alive());
    let mk = |util: f64| proto::RateLimitInfo {
        status: "allowed".into(),
        windows: vec![proto::RateLimitWindow {
            name: "weekly".into(),
            status: "allowed".into(),
            utilization: util,
            resets_at: Some(4_000_086_400),
        }],
        ..Default::default()
    };
    s.note_rate_limit_polled(mk(0.10));
    s.note_rate_limit_polled(mk(0.63));
    // Snapshot bien à jour malgré l'absence d'events.
    assert_eq!(
        s.rate_limit_snapshot().unwrap().windows[0].utilization,
        0.63
    );
    let j = Journal::open(&dir).unwrap();
    let page = j.read_page(&dir, None, 100).unwrap();
    assert!(
        page.iter().all(|e| e.kind.type_tag() != "rate_limit"),
        "aucun event rate_limit journalisé pour une session sans agent"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #507 : un envoi sur session interrompue/en erreur est relançable —
/// il enfile ET signale le wake (Ok(true)) ; pendant un spawn déjà en
/// vol il enfile seul (Ok(false) — pas de second respawn, le drain
/// post-spawn livrera) ; « dead » (kill volontaire) n'est jamais
/// relancé par un envoi.
#[tokio::test]
async fn send_resumable_states() {
    let (s, dir) = tmp_session("send-resumable");
    s.set_state("interrupted");
    // Pas de stdin en test → !accepting_prompts : la branche
    // « pas prêt » de send_prompt est exercée.
    assert!(s.send_prompt("reprends", false, false).await.unwrap());
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "reprends"
    );
    // Spawn déjà en vol (init/resume/clear) : enfile sans signaler de
    // second wake — sinon h_send/peer appellerait spawn_wake en double.
    s.spawning.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!s.send_prompt("encore", false, false).await.unwrap());
    {
        let q = s.prompt_queue.lock().unwrap();
        let texts: Vec<&str> = q.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["reprends", "encore"]);
    }
    s.spawning.store(false, std::sync::atomic::Ordering::SeqCst);
    // Réveil pair déjà en cours : idem, pas de second wake.
    s.wake_begin();
    assert!(!s.send_prompt("pair", false, false).await.unwrap());
    s.wake_done();
    // dead = kill volontaire : jamais relancé par un envoi.
    s.set_state("dead");
    assert!(!s.send_prompt("non", false, false).await.unwrap());
    {
        let q = s.prompt_queue.lock().unwrap();
        let texts: Vec<&str> = q.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["reprends", "encore", "pair", "non"]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// #523 : commands_available/config_options sont des snapshots
/// d'état non bornés — journalisés ET poussés sous forme compacte
/// (sysline de dénombrement), le catalogue vivant dans meta
/// (session_info/session_catalogs). `model` reste dans params pour
/// la timeline de coûts (usage.rs).
#[test]
fn catalog_snapshots_compact() {
    let (s, dir) = tmp_session("catalog-snap");
    let mut rx = s.events_tx.subscribe();
    s.emit(EventKind::CommandsAvailable {
        commands: vec![
            proto::CmdInfo::Full {
                name: "/a".into(),
                description: "x".repeat(10_000),
                hint: String::new(),
            },
            proto::CmdInfo::Name("/b".into()),
        ],
    });
    s.emit(EventKind::ConfigOptions {
        options: vec![
            proto::ConfigOption {
                id: "model".into(),
                category: "model".into(),
                current_value: "swe-2".into(),
                options: vec![
                    proto::ConfigOpt {
                        value: "a".into(),
                        ..Default::default()
                    },
                    proto::ConfigOpt {
                        value: "b".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            proto::ConfigOption {
                id: "thought_level".into(),
                current_value: "high".into(),
                ..Default::default()
            },
        ],
    });
    // Journal : deux syslines compactes, aucun payload catalogue.
    let page = Journal::open(&dir)
        .unwrap()
        .read_page(&dir, None, 100)
        .unwrap();
    let systems: Vec<(String, serde_json::Value)> = page
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::System {
                code: Some(c),
                params: Some(p),
                ..
            } => Some((c.clone(), p.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(systems.len(), 2, "journal: {systems:?}");
    assert_eq!(systems[0].0, "commands_snapshot");
    assert_eq!(systems[0].1["commands"], 2);
    assert_eq!(systems[1].0, "config_snapshot");
    assert_eq!(systems[1].1["options"], 2);
    assert_eq!(systems[1].1["models"], 2);
    assert_eq!(systems[1].1["model"], "swe-2");
    // Broadcast : même forme compacte (live == journal).
    for expected in ["commands_snapshot", "config_snapshot"] {
        match rx.try_recv().map(|e| e.kind) {
            Ok(EventKind::System { code: Some(c), .. }) => assert_eq!(c, expected),
            other => panic!("expected {expected} sysline, got {other:?}"),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// #520 review : la consommation de session est remise à zéro par
/// /clear — sinon la pastille garderait le coût de l'ancienne
/// conversation tant que la nouvelle ne rapporte rien. Rebind,
/// « resume --fresh » et fallback load→new passent par le même
/// `reset_consumption`.
#[test]
fn consumption_reset_on_clear() {
    let (s, dir) = tmp_session("conso-clear");
    s.note_acp_consumption(Some(&13.61), Some("USD"), false);
    assert_eq!(
        s.meta_snapshot().consumption,
        Some(proto::SessionConsumption {
            amount: 13.61,
            unit: "USD".into()
        })
    );
    s.clear_context().unwrap();
    assert!(s.meta_snapshot().consumption.is_none());
    // Seconde pose puis nouveau clear : le reset reste idempotent.
    s.note_acp_consumption(Some(&2.0), Some("USD"), false);
    s.clear_context().unwrap();
    assert!(s.meta_snapshot().consumption.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #520 review : cadence de la sonde devin — le TTL cadence les
/// lectures usage_update/post-handshake, la fin de tour force une
/// lecture (le coût final peut postdater le dernier usage_update et
/// ne doit pas attendre le TTL) et reset_consumption réarme le TTL.
/// La base est détournée via XDG_DATA_HOME vers un dossier vide :
/// probe_devin_consumption rend None sans écrire ni toucher le vrai
/// store.
#[tokio::test]
async fn devin_probe_ttl_and_turn_end_force() {
    let (s, dir) = tmp_session("conso-probe");
    let xdg = std::env::temp_dir().join(format!("ac-conso-xdg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&xdg);
    std::fs::create_dir_all(&xdg).unwrap();
    let prev_xdg = std::env::var_os("XDG_DATA_HOME");
    std::env::set_var("XDG_DATA_HOME", &xdg);
    s.arm_consumption_probe_for_test("n-test");
    // maybe_probe (chemin cadencé) : 1re lecture dispatchée.
    s.maybe_probe_consumption(false);
    assert_eq!(s.consumption_probe_reads(), 1);
    // Dans le TTL : un autre usage_update ne relit pas.
    s.maybe_probe_consumption(false);
    assert_eq!(s.consumption_probe_reads(), 1);
    // Fin de tour : lecture forcée malgré le TTL.
    s.probe_consumption_turn_end();
    assert_eq!(s.consumption_probe_reads(), 2);
    // reset_consumption réarme le TTL → prochaine lecture cadencée.
    s.reset_consumption();
    s.maybe_probe_consumption(false);
    assert_eq!(s.consumption_probe_reads(), 3);
    match prev_xdg {
        Some(v) => std::env::set_var("XDG_DATA_HOME", v),
        None => std::env::remove_var("XDG_DATA_HOME"),
    }
    let _ = std::fs::remove_dir_all(&xdg);
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 : la politique compact résolue est exposée à l'adaptateur
/// acp-claude via ACPD_AUTO_COMPACT — uniquement pour cet argv[0],
/// "on"/"off" selon `enabled`.
#[test]
fn native_compact_env_injection() {
    use super::compact::native_compact_env;
    let claude = "acp-claude".to_string();
    let other = "devin".to_string();
    assert_eq!(
        native_compact_env(Some(&claude), false),
        Some(("ACPD_AUTO_COMPACT", "off"))
    );
    assert_eq!(
        native_compact_env(Some(&claude), true),
        Some(("ACPD_AUTO_COMPACT", "on"))
    );
    assert_eq!(native_compact_env(Some(&other), false), None);
    assert_eq!(native_compact_env(None, false), None);
    // Chemin absolu : file_stem suffit.
    let path = "/usr/local/bin/acp-claude".to_string();
    assert_eq!(
        native_compact_env(Some(&path), true),
        Some(("ACPD_AUTO_COMPACT", "on"))
    );
}

/// #525 : compaction_update in_progress (compaction native de
/// l'agent, ex. claude en plein tour) pose l'état « compacting » —
/// la gemme violette s'allume — et le terminal le rend à idle.
/// Aucun hold daemon : pas de file, pas de « continue your task ».
#[tokio::test]
async fn native_compact_state_visible() {
    let (s, dir) = tmp_session("compact-native");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    s.handle_session_update(&cu("in_progress")).await;
    assert_eq!(s.meta_snapshot().state, "compacting");
    // pending/start ignorés sans effet d'état.
    s.handle_session_update(&cu("pending")).await;
    assert_eq!(s.meta_snapshot().state, "compacting");
    s.handle_session_update(&cu("completed")).await;
    assert_eq!(s.meta_snapshot().state, "idle");
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 : la compaction native a lieu EN PLEIN TOUR — à la fin du
/// compact l'état revient à « working » tant qu'un tour est en vol,
/// pas à idle.
#[tokio::test]
async fn native_compact_midturn_restores_working() {
    let (s, dir) = tmp_session("compact-native-turn");
    // Un tour session/prompt réellement en vol (active_prompts, pas
    // le drapeau busy du runner).
    s.active_prompts.store(1, Ordering::SeqCst);
    s.set_state("working");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    s.handle_session_update(&cu("in_progress")).await;
    assert_eq!(s.meta_snapshot().state, "compacting");
    s.handle_session_update(&cu("completed")).await;
    assert_eq!(s.meta_snapshot().state, "working");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 : un hold daemon (/compact) prime — l'in_progress natif ne
/// pose pas de second état ni de drapeau : le terminal solde le hold
/// seul, sans « continue your task » pour un compact manuel.
#[tokio::test]
async fn native_compact_progress_respects_hold() {
    let (s, dir) = tmp_session("compact-native-hold");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    s.arm_compact(false);
    s.handle_session_update(&cu("in_progress")).await;
    assert!(!s.agent_compacting.load(Ordering::SeqCst));
    s.handle_session_update(&cu("completed")).await;
    assert!(s.compacting.lock().unwrap().is_none());
    assert!(s.prompt_queue.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 : filet — une chute de jauge pendant une compaction native
/// solde l'épisode même sans compaction_update terminal (ancien
/// adaptateur, frame perdue) : l'état « compacting » ne reste pas
/// collé.
#[tokio::test]
async fn native_compact_usage_drop_ends_episode() {
    let (s, dir) = tmp_session("compact-native-drop");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    let usage = |used: u64| serde_json::json!({"update": {"sessionUpdate": "usage_update", "used": used, "size": 200_000}});
    s.handle_session_update(&usage(150_000)).await;
    s.handle_session_update(&cu("in_progress")).await;
    assert_eq!(s.meta_snapshot().state, "compacting");
    // Jauge qui chute sans terminal : le contexte a réellement été
    // compacté → l'épisode est soldé.
    s.handle_session_update(&usage(20_000)).await;
    assert!(!s.agent_compacting.load(Ordering::SeqCst));
    assert_eq!(s.meta_snapshot().state, "idle");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 (revue) : une compaction native RÉUSSIE purge les /compact
/// auto encore en file — sinon le drain enchaînerait une seconde
/// compaction derrière celle de l'agent. Sur échec/annulation ils
/// restent (filet daemon) ; les /compact manuels ne sont jamais
/// purgés.
#[tokio::test]
async fn native_compact_success_purges_queued_auto() {
    let (s, dir) = tmp_session("compact-native-purge");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    let auto_compacts = || {
        s.prompt_queue
            .lock()
            .unwrap()
            .iter()
            .filter(|i| i.text == "/compact" && i.src == PromptSrc::Auto)
            .count()
    };
    s.enqueue_prompt("/compact", true, PromptSrc::Auto);
    s.enqueue_prompt("/compact --keep", true, PromptSrc::User);
    s.handle_session_update(&cu("in_progress")).await;
    s.handle_session_update(&cu("completed")).await;
    assert_eq!(auto_compacts(), 0, "auto /compact non purgé après succès");
    assert!(s
        .prompt_queue
        .lock()
        .unwrap()
        .iter()
        .any(|i| i.text == "/compact --keep"));
    // Échec : le /compact auto reste — c'est le filet daemon.
    s.enqueue_prompt("/compact", true, PromptSrc::Auto);
    s.handle_session_update(&cu("in_progress")).await;
    s.handle_session_update(&cu("failed")).await;
    assert_eq!(auto_compacts(), 1, "/compact auto perdu après échec");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 (revue r5) : file vidée pendant une retenue → busy ne doit pas
/// rester collé sans runner (le prochain enqueue verrait already==true
/// et ne drainerait jamais). release_idle_busy ne libère QUE le cas
/// « file vide, aucun tour, aucun runner, aucune retenue ».
#[tokio::test]
async fn release_idle_busy_only_when_nothing_held() {
    let (s, dir) = tmp_session("compact-idle-busy");
    let busy = || s.busy.load(Ordering::SeqCst);
    // Cas nominal : file vide, rien ne retient → busy retombe.
    s.busy.store(true, Ordering::SeqCst);
    s.release_idle_busy();
    assert!(!busy(), "busy collé sur file vide sans retenue");
    // Un tour en vol retient busy.
    s.busy.store(true, Ordering::SeqCst);
    s.active_prompts.store(1, Ordering::SeqCst);
    s.release_idle_busy();
    assert!(busy(), "busy libéré pendant un tour en vol");
    s.active_prompts.store(0, Ordering::SeqCst);
    // Une compaction native en cours retient busy.
    s.agent_compacting.store(true, Ordering::SeqCst);
    s.release_idle_busy();
    assert!(busy(), "busy libéré pendant une compaction native");
    s.agent_compacting.store(false, Ordering::SeqCst);
    // Une retenue compact daemon retient busy.
    s.arm_compact(false);
    s.release_idle_busy();
    assert!(busy(), "busy libéré pendant une retenue compact");
    s.end_compact("done", false);
    // File non vide : busy reste (les items attendent le drain).
    s.busy.store(true, Ordering::SeqCst);
    s.enqueue_prompt("hello", false, PromptSrc::User);
    s.release_idle_busy();
    assert!(busy(), "busy libéré avec des prompts en file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 (revue r4) : séquence complète hold auto + compaction native
/// — l'in_progress ne pose pas le drapeau (le hold prime) et le
/// terminal « failed » (ce que l'adaptateur émet pour un status:null
/// ambigu, JAMAIS cancelled) solde le hold AVEC la relance « continue
/// your task » : un skip PreCompact ne doit pas passer pour une
/// annulation utilisateur.
#[tokio::test]
async fn native_compact_failed_during_hold_still_resumes() {
    let (s, dir) = tmp_session("compact-native-hold-fail");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    s.arm_compact(true);
    s.handle_session_update(&cu("in_progress")).await;
    assert!(!s.agent_compacting.load(Ordering::SeqCst));
    s.handle_session_update(&cu("failed")).await;
    assert!(s.compacting.lock().unwrap().is_none());
    assert_eq!(
        s.prompt_queue.lock().unwrap().front().unwrap().text,
        "continue your task"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #525 (revue r3/r4) : un terminal « cancelled » (compact_result
/// cancelled explicite côté adaptateur — le status:null ambigu
/// n'émet plus que « failed ») solde l'épisode sans purge : état
/// rendu, /compact auto conservé.
/// Et un « completed » SANS in_progress préalable (annonce perdue)
/// purge quand même le /compact auto en file.
#[tokio::test]
async fn native_compact_cancelled_and_late_success() {
    let (s, dir) = tmp_session("compact-native-cancel");
    let cu = |status: &str| serde_json::json!({"update": {"sessionUpdate": "compaction_update", "status": status}});
    let auto_compacts = || {
        s.prompt_queue
            .lock()
            .unwrap()
            .iter()
            .filter(|i| i.text == "/compact" && i.src == PromptSrc::Auto)
            .count()
    };
    s.enqueue_prompt("/compact", true, PromptSrc::Auto);
    s.handle_session_update(&cu("in_progress")).await;
    s.handle_session_update(&cu("cancelled")).await;
    assert!(!s.agent_compacting.load(Ordering::SeqCst));
    assert_eq!(s.meta_snapshot().state, "idle");
    assert_eq!(auto_compacts(), 1, "/compact auto perdu après annulation");
    // Succès tardif sans in_progress : la purge ne dépend pas du
    // drapeau — la compaction a réussi, le /compact auto est purgé.
    s.handle_session_update(&cu("completed")).await;
    assert_eq!(
        auto_compacts(),
        0,
        "/compact auto non purgé après succès tardif"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #587 : devin n'envoie que `toolCallId` dans request_permission —
/// titre, kind et commande/plan viennent du `tool_call` qui précède
/// (payloads capturés). La demande journalisée doit les porter.
#[tokio::test]
async fn permission_reprend_le_tool_call_annonce() {
    for (tag, fixture, title, kind, needle) in [
        (
            "perm-shell",
            include_str!("../../../../client/tests/fixtures/perm/devin-shell.json"),
            "Ran touch",
            "execute",
            "touch marker.txt",
        ),
        (
            "perm-plan",
            include_str!("../../../../client/tests/fixtures/perm/devin-plan.json"),
            "Exit plan mode",
            "switch_mode",
            "hello.txt",
        ),
    ] {
        let v: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let (s, dir) = tmp_session(tag);
        let gen = s.spawn_gen.load(std::sync::atomic::Ordering::SeqCst);
        let update = serde_json::json!({"jsonrpc": "2.0", "method": "session/update",
            "params": {"sessionId": "n", "update": v["tool_call"]}});
        let request = serde_json::json!({"jsonrpc": "2.0", "id": "rq-1",
            "method": "session/request_permission", "params": v["request"]});
        s.handle_agent_line(&update.to_string(), gen).await;
        s.handle_agent_line(&request.to_string(), gen).await;

        let events = Journal::open(&dir)
            .unwrap()
            .read_page(&dir, None, 100)
            .unwrap();
        let (t, k, detail, options) = events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::PermissionRequest {
                    title,
                    kind,
                    detail,
                    options,
                    ..
                } => Some((title, kind, detail, options)),
                _ => None,
            })
            .expect("permission journalisée");
        assert_eq!((t.as_str(), k.as_str()), (title, kind));
        let detail = detail.clone().unwrap_or_default();
        assert!(detail.contains(needle), "detail: {detail:?}");
        assert_eq!(
            options.len(),
            v["request"]["options"].as_array().unwrap().len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
