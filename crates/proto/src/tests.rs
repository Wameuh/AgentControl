use super::*;

/// `group` sur `new_session` : présent il traverse le fil, absent il
/// désérialise à None (dégradation douce côté vieux clients/démons).
#[test]
fn new_session_group_wire() {
    let req = Request {
        id: 1,
        req: ReqKind::NewSession {
            agent: "devin".into(),
            cwd: "/w".into(),
            title: None,
            model: None,
            mode: None,
            prompt: None,
            origin: Some("component:acme-watcher".into()),
            group: Some("AcmeWatch".into()),
        },
        client: None,
    };
    let txt = serde_json::to_string(&req).unwrap();
    let back: Request = serde_json::from_str(&txt).unwrap();
    let ReqKind::NewSession { group, origin, .. } = back.req else {
        panic!("variant inattendue");
    };
    assert_eq!(group.as_deref(), Some("AcmeWatch"));
    assert_eq!(origin.as_deref(), Some("component:acme-watcher"));

    // Un client ancien n'envoie pas `group` → None, pas d'erreur.
    let legacy = r#"{"id":2,"req":"new_session","agent":"devin","cwd":"/w"}"#;
    let back: Request = serde_json::from_str(legacy).unwrap();
    let ReqKind::NewSession { group, .. } = back.req else {
        panic!("variant inattendue");
    };
    assert!(group.is_none());
}

/// Étapes : session_set_steps / event steps traversent le fil en
/// snake_case, et le type_tag de l'event est bien "steps" (routage
/// client + acctl print_event).
#[test]
fn steps_wire() {
    let req = Request {
        id: 1,
        req: ReqKind::SessionSetSteps {
            session: "s-1".into(),
            steps: vec![
                SessionStep {
                    name: "Analyser".into(),
                    status: StepStatus::Done,
                },
                SessionStep {
                    name: "Implement".into(),
                    status: StepStatus::InProgress,
                },
            ],
        },
        client: None,
    };
    let txt = serde_json::to_string(&req).unwrap();
    assert!(txt.contains("session_set_steps"));
    assert!(txt.contains("in_progress"));
    let back: Request = serde_json::from_str(&txt).unwrap();
    let ReqKind::SessionSetSteps { steps, .. } = back.req else {
        panic!("variant inattendue");
    };
    assert_eq!(steps[1].status, StepStatus::InProgress);
    assert_eq!(req.req.kind_name(), "session_set_steps");

    let ev = EventKind::Steps {
        steps: vec![SessionStep {
            name: "PR".into(),
            status: StepStatus::Todo,
        }],
    };
    assert_eq!(ev.type_tag(), "steps");
    let evj = serde_json::to_value(&ev).unwrap();
    assert_eq!(evj["type"], "steps");
    assert_eq!(evj["steps"][0]["status"], "todo");
}

/// Event `rate_limit` (#460) : état provider sérialisé à plat —
/// additif, les anciens clients ignoraient le type inconnu.
#[test]
fn rate_limit_event_wire() {
    let ev = EventKind::RateLimit {
        info: RateLimitInfo {
            status: "allowed".into(),
            rate_limit_type: Some("five_hour".into()),
            resets_at: Some(1796645400),
            windows: vec![RateLimitWindow {
                name: "five_hour".into(),
                status: "allowed".into(),
                utilization: 0.05,
                resets_at: Some(1796645400),
            }],
            is_using_overage: Some(false),
            overage_status: Some("rejected".into()),
            overage_disabled_reason: Some("org_level_disabled".into()),
        },
    };
    assert_eq!(ev.type_tag(), "rate_limit");
    let evj = serde_json::to_value(&ev).unwrap();
    assert_eq!(evj["type"], "rate_limit");
    assert_eq!(evj["info"]["status"], "allowed");
    assert_eq!(evj["info"]["windows"][0]["utilization"], 0.05);
    // searchable_text vide : métadonnée technique, pas du contenu.
    assert_eq!(ev.searchable_text(), "");
}

/// `Request.client` : un client récent l'envoie (y compris sur la ligne
/// `auth` TCP), un client ancien reste `None` — jamais une rupture.
#[test]
fn request_client_wire() {
    let req = Request {
        id: 1,
        req: ReqKind::Auth {
            token: "secret".into(),
        },
        client: Some(ClientIdentity {
            kind: Some("desktop".into()),
            version: Some("0.11.0-rc.2".into()),
            platform: Some("linux".into()),
            proto: None,
        }),
    };
    let txt = serde_json::to_string(&req).unwrap();
    assert!(txt.contains("\"client\":{\"kind\":\"desktop\""));
    let back: Request = serde_json::from_str(&txt).unwrap();
    let ReqKind::Auth { token } = back.req else {
        panic!("variant inattendue");
    };
    assert_eq!(token, "secret");
    assert_eq!(
        back.client,
        Some(ClientIdentity {
            kind: Some("desktop".into()),
            version: Some("0.11.0-rc.2".into()),
            platform: Some("linux".into()),
            proto: None,
        })
    );

    // Vieux client : pas de champ `client` → None, pas d'erreur.
    let legacy = r#"{"id":2,"req":"auth","token":"t"}"#;
    let back: Request = serde_json::from_str(legacy).unwrap();
    assert!(back.client.is_none());

    // Assainissement log : espaces/contrôle retirés, libellé stable.
    let dirty = ClientIdentity {
        kind: Some("desk top\n".into()),
        version: Some("1.2.3".into()),
        platform: None,
        proto: None,
    };
    let clean = dirty.sanitized();
    assert_eq!(clean.kind.as_deref(), Some("desktop"));
    assert_eq!(clean.describe(), "client=desktop v1.2.3 os=unknown");
    assert_eq!(
        ClientIdentity::default().describe(),
        "client=unknown vunknown os=unknown"
    );
}

/// `RPC_METHODS` (annoncé par `daemon_status.methods`, #459) doit être
/// exactement l'ensemble des variants `ReqKind` : serde énumère les
/// variants attendus dans l'erreur « unknown variant » — on les en
/// extrait et on compare aux deux sens. Un variant ajouté sans mettre
/// la liste à jour (ou inversement) fait échouer ce test.
#[test]
fn rpc_methods_wire() {
    let err = serde_json::from_str::<Request>(r#"{"id":1,"req":"__probe__"}"#)
        .expect_err("variant inconnu doit être rejeté");
    let msg = err.to_string();
    assert!(msg.contains("unknown variant"), "{msg}");
    let expected_at = msg.find("expected").expect("liste des variants");
    let mut serde_names: Vec<&str> = msg[expected_at..].split('`').skip(1).step_by(2).collect();
    serde_names.sort_unstable();
    let mut listed: Vec<&str> = RPC_METHODS.to_vec();
    listed.sort_unstable();
    listed.dedup();
    assert_eq!(listed, serde_names, "RPC_METHODS ≠ variants ReqKind");
    // Pas de doublon dans la liste annoncée.
    assert_eq!(RPC_METHODS.len(), listed.len());
}
