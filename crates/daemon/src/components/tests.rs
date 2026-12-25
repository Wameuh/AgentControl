use super::*;

fn base_spec() -> ComponentSpec {
    ComponentSpec {
        name: "widget".into(),
        kind: ComponentKind::Process,
        command: vec!["widget".into(), "--watch".into()],
        version_argv: Some(vec!["widget".into(), "--version".into()]),
        min_version: Some("0.3".into()),
        env: HashMap::new(),
        cwd: None,
        autostart: false,
        restart: RestartPolicy::OnFailure,
        restart_sec: 5,
        healthcheck: Healthcheck::None,
        description: Some("desc".into()),
        queries: HashMap::new(),
        catalog: Some("widgetcat".into()),
        params_schema: Vec::new(),
        params: HashMap::new(),
        render: None,
        view_dir: None,
    }
}

/// La surface utilisateur ne peut toucher qu'autostart/description
/// — toute divergence de champ interne est rapportée scellée.
#[test]
fn champs_scelles_detectes() {
    let cur = base_spec();
    // Champs utilisateurs → jamais rapportés.
    let mut user = cur.clone();
    user.autostart = !cur.autostart;
    user.description = Some("autre".into());
    assert!(sealed_fields_changed(&user, &cur).is_empty());
    // Chaque champ interne divergé est listé.
    let mut cmd = cur.clone();
    cmd.command = vec!["autre".into()];
    assert_eq!(sealed_fields_changed(&cmd, &cur), ["command"]);
    let mut k = cur.clone();
    k.kind = ComponentKind::External;
    assert_eq!(sealed_fields_changed(&k, &cur), ["kind"]);
    let mut hc = cur.clone();
    hc.healthcheck = Healthcheck::Tcp {
        addr: "127.0.0.1:1".into(),
    };
    assert_eq!(sealed_fields_changed(&hc, &cur), ["healthcheck"]);
    let mut env = cur.clone();
    env.env.insert("FOO".into(), "bar".into());
    assert_eq!(sealed_fields_changed(&env, &cur), ["env"]);
    let mut rs = cur.clone();
    rs.restart = RestartPolicy::Always;
    rs.restart_sec = 9;
    assert_eq!(sealed_fields_changed(&rs, &cur), ["restart", "restart_sec"]);
    let mut q = cur.clone();
    q.queries.insert("state".into(), vec!["cat".into()]);
    assert_eq!(sealed_fields_changed(&q, &cur), ["queries"]);
    let mut va = cur.clone();
    va.version_argv = Some(vec!["autre".into()]);
    assert_eq!(sealed_fields_changed(&va, &cur), ["version_argv"]);
    let mut mv = cur.clone();
    mv.min_version = Some("9.9".into());
    assert_eq!(sealed_fields_changed(&mv, &cur), ["min_version"]);
    // Spec identique → rien.
    assert!(sealed_fields_changed(&cur, &cur).is_empty());
    // preserve_catalog_meta : les métas de la spec entrante (omises
    // ou forgées) sont recopiées de la courante — ni effacées ni
    // forgées par un upsert.
    let mut cur = base_spec();
    cur.params.insert("repo".into(), "acme/widget".into());
    cur.params_schema.push(proto::ParamSpec {
        choice_set: None,
        key: "repo".into(),
        label: "Repo".into(),
        description: None,
        required: true,
        kind: proto::ParamKind::String,
        default: None,
        secret: false,
        validation: None,
        choices: Vec::new(),
        choice_labels: Vec::new(),
        open_enum: false,
        group: None,
    });
    cur.render = Some(proto::ConfigRender {
        path: "~/x.toml".into(),
        template: "repo={{repo}}".into(),
    });
    let mut forged = cur.clone();
    forged.catalog = Some("autre".into());
    forged.params.insert("repo".into(), "evil/x".into());
    forged.render = None;
    forged.params_schema = Vec::new();
    preserve_catalog_meta(&cur, &mut forged).unwrap();
    assert_eq!(forged.catalog.as_deref(), Some("widgetcat"));
    assert_eq!(forged.params["repo"], "acme/widget");
    assert!(forged.render.is_some());
    assert_eq!(forged.params_schema.len(), 1);
    assert!(sealed_fields_changed(&forged, &cur).is_empty());
}

fn enum_param(key: &str, choices: &[String], labels: &[String]) -> proto::ParamSpec {
    proto::ParamSpec {
        key: key.into(),
        label: key.into(),
        description: None,
        required: false,
        kind: proto::ParamKind::Enum,
        default: None,
        secret: false,
        validation: None,
        choices: choices.to_vec(),
        choice_labels: labels.to_vec(),
        open_enum: false,
        group: None,
        choice_set: None,
    }
}

/// #429 : les enums `choices`/`choice_labels` strictement identiques
/// portés par ≥2 params sont factorisés en `choice_sets` — le schéma
/// orchestrateur dupliquait ~12 fois les mêmes listes (~50 Ko → ~5 Ko).
/// Un enum unique ou divergent reste à plat.
#[test]
fn choice_sets_factorisent_les_enums_dupliques() {
    let choices: Vec<String> = (0..60).map(|i| format!("model-{i}")).collect();
    let labels: Vec<String> = (0..60).map(|i| format!("Modèle {i}")).collect();
    let other: Vec<String> = vec!["x".into(), "y".into()];
    let mut spec = base_spec();
    spec.params_schema = vec![
        enum_param("a", &choices, &labels),
        enum_param("b", &choices, &labels),
        enum_param("c", &choices, &labels),
        enum_param("d", &other, &[]),
    ];
    let sets = share_spec_choices(&mut spec, false);
    // Un seul set pour les trois params identiques ; « d » intact.
    assert_eq!(sets.as_object().unwrap().len(), 1);
    assert_eq!(sets["cs0"]["choices"].as_array().unwrap().len(), 60);
    assert_eq!(sets["cs0"]["choice_labels"].as_array().unwrap().len(), 60);
    for p in &spec.params_schema[..3] {
        assert_eq!(p.choice_set.as_deref(), Some("cs0"));
        assert!(p.choices.is_empty() && p.choice_labels.is_empty());
    }
    assert!(spec.params_schema[3].choice_set.is_none());
    assert_eq!(spec.params_schema[3].choices, other);
    // Rien à factoriser → objet vide (item_json_opt n'émet pas la clé).
    let mut solo = base_spec();
    solo.params_schema = vec![enum_param("a", &choices, &labels)];
    assert!(share_spec_choices(&mut solo, false)
        .as_object()
        .unwrap()
        .is_empty());
    assert!(solo.params_schema[0].choice_set.is_none());
}

/// Migration douce : une spec persistée adossée à une entrée catalogue
/// disparue du binaire (ex. `agentreviewer`, retiré du catalogue — la
/// review PR est désormais interne via `orch_review`) est conservée
/// comme composant ordinaire : pas de resync, pas de crash ; les params
/// et le schéma hérités de l'époque survivent, seule l'origine
/// `catalog` est purgée.
#[tokio::test]
async fn spec_d_un_catalogue_disparu_reste_un_composant() {
    let root = std::env::temp_dir().join(format!(
        "ac-orphancat-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let mut spec = base_spec();
    spec.name = "agentreviewer".into();
    spec.catalog = Some("agentreviewer".into());
    spec.params_schema = vec![enum_param("repo", &["o/r".into()], &[])];
    spec.params = HashMap::from([
        ("repo".to_string(), "o/r".to_string()),
        ("zombie".to_string(), "x".to_string()),
    ]);
    spec.render = Some(proto::ConfigRender {
        path: "~/.config/agentreviewer/config.toml".into(),
        template: "repo = {{repo}}".into(),
    });
    let txt = toml::to_string_pretty(&proto::ComponentsFile {
        components: vec![spec],
    })
    .unwrap();
    std::fs::write(root.join("components.toml"), txt).unwrap();

    let web: Arc<tokio::sync::RwLock<Option<serde_json::Value>>> =
        Arc::new(tokio::sync::RwLock::new(None));
    let c = Components::open(
        &root,
        "127.0.0.1:0".into(),
        Arc::new(std::sync::RwLock::new(crate::server::A2aCfg::default())),
        web,
        Arc::new(crate::server::OrchProbe::open(
            crate::server::OrchCfg::default(),
        )),
        Arc::new(crate::server::RqProbe::open(
            crate::server::ReviewQueueCfg::default(),
            std::env::temp_dir(),
        )),
        Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        Arc::new(std::sync::RwLock::new(crate::forges::ForgeLive::new(
            vec![],
        ))),
        crate::caps::CapsRegistry::in_memory(),
        Arc::new(crate::catalogue::CatalogueCache::default()),
        std::collections::HashMap::new(),
    );
    let specs = c.specs.read().await;
    let s = specs
        .get("agentreviewer")
        .expect("spec d'un catalogue disparu doit être conservée");
    // Origine catalogue purgée ; contenu de la spec intact (pas de
    // resync → pas de purge de params, schéma et rendu préservés).
    assert!(s.catalog.is_none());
    assert_eq!(s.params["repo"], "o/r");
    assert_eq!(s.params["zombie"], "x");
    assert_eq!(s.params_schema.len(), 1);
    assert!(s.render.is_some());
    drop(specs);
    let _ = std::fs::remove_dir_all(&root);
}

/// Revue #465 : le second passage d'externalisation ne doit pas
/// retraiter les sets déjà `{external:true}` — sinon `total` était
/// réécrit à 0 et les clients perdaient le compte dans le chemin
/// dégradé.
#[test]
fn externalize_sets_preserve_total_des_sets_deja_externes() {
    let mut item = json!({
        "choice_sets": {
            "cs0": { "external": true, "key": "model", "total": 42 },
            "cs1": { "choices": ["a".repeat(9000)], "choice_labels": [] },
        }
    });
    externalize_sets(&mut item, &HashMap::new(), 0);
    let sets = item["choice_sets"].as_object().unwrap();
    assert_eq!(sets["cs0"]["total"], 42);
    assert_eq!(sets["cs0"]["key"], "model");
    // cs1 (non externe) est externalisé avec son vrai total.
    assert_eq!(sets["cs1"]["external"], true);
    assert_eq!(sets["cs1"]["total"], 1);
}

/// Revue #465 : une spec tronquée par `fit_json_budget` doit poser
/// `bounded_degraded` — acctl/l'UI refusent alors le round-trip.
#[test]
fn bound_component_item_marque_la_troncature() {
    let mut spec = base_spec();
    spec.description = Some("d".repeat(200_000));
    let mut item = json!({
        "name": "widget",
        "kind": "process",
        "status": "running",
        "spec": serde_json::to_value(&spec).unwrap(),
    });
    bound_component_item(&mut item, &spec);
    let s = serde_json::to_string(&item).unwrap();
    assert!(s.len() < INFO_BUDGET + 4096, "item {} o", s.len());
    assert_eq!(item["bounded_degraded"], true);
}

/// Revue #465 : forme terminale — si même après retrait de `spec`
/// la valeur ne tient pas (clés/objets non bornés), l'item est
/// remplacé par une forme minimale garantie sous le cap.
#[test]
fn bound_component_item_forme_terminale_minimale() {
    let spec = base_spec();
    // Objet à milliers de clés courtes : cap_json_strings ne borne ni
    // les clés ni les objets → fit_json_budget échoue → terminal.
    let mut blob = serde_json::Map::new();
    for i in 0..5000 {
        blob.insert(format!("k{i:05}"), json!("v"));
    }
    let mut item = json!({
        "name": "widget",
        "kind": "process",
        "status": "running",
        "extra": Value::Object(blob),
        "spec": serde_json::to_value(&spec).unwrap(),
    });
    bound_component_item(&mut item, &spec);
    let s = serde_json::to_string(&item).unwrap();
    assert!(s.len() < INFO_BUDGET, "item terminal {} o", s.len());
    assert_eq!(item["name"], "widget");
    assert_eq!(item["status"], "running");
    assert_eq!(item["bounded_degraded"], true);
    assert!(item.get("extra").is_none());
}

/// Revue #465 : les extras internes (`orchestrator`, `review_queue`)
/// sont insérés APRÈS `item_json_opt` — `bound_item_final` re-borne
/// l'item complet : un instantané volumineux ne doit plus faire
/// sauter la frame `component_info`.
#[test]
fn bound_item_final_borne_les_extras_internes() {
    let mut spec = base_spec();
    spec.params_schema = vec![enum_param("m", &["a".into(), "b".into()], &[])];
    // Simule l'item déjà factorisé + borné par item_json_opt, puis
    // l'extra interne géant inséré ensuite.
    let mut s = spec.clone();
    share_spec_choices(&mut s, true);
    let mut item = json!({
        "name": "backlog-orchestrator",
        "kind": "internal",
        "status": "running",
        "spec": serde_json::to_value(&s).unwrap(),
        "orchestrator": {
            "assignments": (0..400).map(|i| format!("worker-{i}-{}", "x".repeat(200))).collect::<Vec<_>>(),
            "stalled_plans": (0..50).map(|i| format!("plan-{i}-{}", "y".repeat(500))).collect::<Vec<_>>(),
        },
    });
    bound_item_final(&mut item);
    let sz = serde_json::to_string(&item).unwrap().len();
    assert!(sz < INFO_BUDGET + 4096, "item final = {sz} o");
    // La troncature est marquée au niveau item — pas de frame > cap.
    assert_eq!(item["bounded_degraded"].as_bool(), Some(true), "{item}");
}

/// Revue #465 (2e tour) : la forme terminale recopiait `status`
/// brut — `config_required` non borné (clés de params required)
/// pouvait la faire échouer. `bound_status` borne la liste et
/// préserve le total.
#[test]
fn bound_item_final_status_config_required_borne() {
    let huge_status = json!({
        "state": "stopped",
        "config_required": (0..5000)
            .map(|i| format!("param_{i}_{}", "k".repeat(300)))
            .collect::<Vec<_>>(),
        "version": "1.2.3",
    });
    let mut item = json!({
        "name": "widget",
        "kind": "process",
        "status": huge_status,
        "spec": {"params_schema": [{"name": "p", "kind": "enum",
            "choices": ["x".repeat(100_000)]}]},
    });
    bound_item_final(&mut item);
    let s = serde_json::to_string(&item).unwrap();
    assert!(s.len() < INFO_BUDGET, "item terminal {} o", s.len());
    assert_eq!(item["status"]["state"], "stopped");
    assert_eq!(item["status"]["config_required_total"], 5000);
    assert_eq!(
        item["status"]["config_required"].as_array().unwrap().len(),
        32
    );
    assert_eq!(item["status"]["config_required_truncated"], true);
    assert_eq!(item["status"]["version"], "1.2.3");
    assert_eq!(item["bounded_degraded"], true);
}

/// `page_str_lists` : une seule choice > budget est tronquée plutôt
/// que de laisser la frame `component_choices` exploser (#465 revue).
#[test]
fn page_str_lists_entree_geante_bornee() {
    let choices = json!(["x".repeat(200_000), "ok"]);
    let labels = json!([null, null]);
    let page = page_str_lists(&choices, &labels, None, None);
    let s = serde_json::to_string(&page).unwrap();
    assert!(s.len() < 44 * 1024, "page {} o", s.len());
    assert_eq!(page["total"], 2);
    assert!(page["choices"][0].as_str().unwrap().ends_with('…'));
    // Marqueur exploitable : les clients qui réinjectent ces choix
    // (acctl comp edit, UI) refusent le round-trip plutôt que de
    // persister une valeur amputée (#465 revue).
    assert_eq!(page["truncated"], json!(true));
    // Page saine : pas de marqueur.
    let clean = page_str_lists(&json!(["a", "b"]), &json!([]), None, None);
    assert!(clean.get("truncated").is_none());
}
