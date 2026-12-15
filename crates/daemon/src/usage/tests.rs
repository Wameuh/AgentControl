use super::*;
use std::fs::OpenOptions;

fn store() -> (UsageStore, PathBuf) {
    // Compteur : les tests tournent en parallèle — chacun son dossier.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ac-usage-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("root/sessions")).unwrap();
    (UsageStore::open(&dir.join("root")), dir)
}

fn sdir(dir: &Path) -> PathBuf {
    let d = dir.join("root/sessions/s-1");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write_events(dir: &Path, lines: &[String]) {
    let mut f = File::create(dir.join("events.jsonl")).unwrap();
    for l in lines {
        writeln!(f, "{l}").unwrap();
    }
}

fn append_event(dir: &Path, line: &str) {
    let mut f = OpenOptions::new()
        .append(true)
        .open(dir.join("events.jsonl"))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

/// Ligne status_changed complète : `{"seq":N,"ts":"…","type":
/// "status_changed","state":"…"}`.
fn status(seq: u64, ts: &str, state: &str) -> String {
    format!("{{\"seq\":{seq},\"ts\":\"{ts}\",\"type\":\"status_changed\",\"state\":\"{state}\"}}")
}

fn usage(seq: u64, ts: &str, cost: f64, currency: &str) -> String {
    format!(
        "{{\"seq\":{seq},\"ts\":\"{ts}\",\"type\":\"usage_update\",\"used\":10,\"size\":100,\"cost\":{cost},\"currency\":\"{currency}\"}}"
    )
}

#[test]
fn active_seconds_split_across_days() {
    let (st, dir) = store();
    let s = sdir(&dir);
    // working 2026-12-05T23:00 → 2026-12-06T01:00 = 2h, dont
    // 1h le 05 et 1h le 06.
    write_events(
        &s,
        &[
            status(1, "2026-12-05T23:00:00.000Z", "working"),
            status(2, "2026-12-06T01:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", Some("m1")).unwrap();
    let g = st.inner.lock().unwrap();
    let d5 = &g.days["2026-12-05"]["s-1"].models["m1"];
    let d6 = &g.days["2026-12-06"]["s-1"].models["m1"];
    assert_eq!(d5.active_secs, 3600.0);
    assert_eq!(d6.active_secs, 3600.0);
}

#[test]
fn incremental_scan_no_double_count() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(&s, &[status(1, "2026-12-05T10:00:00.000Z", "working")]);
    st.scan_session("s-1", &s, "devin", None).unwrap();
    append_event(&s, &status(2, "2026-12-05T11:00:00.000Z", "idle"));
    st.scan_session("s-1", &s, "devin", None).unwrap();
    // Re-scan complet (compaction simulée : fichier réécrit plus
    // court, queue conservée = dernier event seul) → les events
    // déjà comptés ne doivent pas l'être une seconde fois.
    write_events(&s, &[status(2, "2026-12-05T11:00:00.000Z", "idle")]);
    st.scan_session("s-1", &s, "devin", None).unwrap();
    let g = st.inner.lock().unwrap();
    // working [10:00,11:00) = 3600 exactement, une seule fois.
    let closed = g.days["2026-12-05"]["s-1"].models[""].active_secs;
    assert!((closed - 3600.0).abs() < 1.0, "closed={closed}");
}

#[test]
fn cost_deltas_per_currency() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            // cumul 2.0 puis 3.5 → delta 1.5 ; reset à 0.4 → +0.4
            usage(1, "2026-12-05T10:00:00.000Z", 2.0, "USD"),
            usage(2, "2026-12-05T11:00:00.000Z", 3.5, "USD"),
            usage(3, "2026-12-05T12:00:00.000Z", 0.4, "USD"),
        ],
    );
    st.scan_session("s-1", &s, "claude", None).unwrap();
    let g = st.inner.lock().unwrap();
    let costs = &g.days["2026-12-05"]["s-1"].models[""].costs;
    assert!((costs["USD"] - 1.9).abs() < 0.001, "costs={costs:?}");
}

#[test]
fn first_cost_is_baseline_then_deltas_count() {
    let (st, dir) = store();
    let s = sdir(&dir);
    // Journal « pré-compaction » : commence à seq 7 — le premier
    // coût vu (cumul 9.0) est une baseline, pas un usage du jour.
    write_events(&s, &[usage(7, "2026-12-05T10:00:00.000Z", 9.0, "USD")]);
    st.scan_session("s-1", &s, "claude", None).unwrap();
    {
        let g = st.inner.lock().unwrap();
        // Baseline seule → aucun jour créé (rien de mesurable).
        assert!(!g.days.contains_key("2026-12-05"));
    }
    // …puis le delta suivant compte normalement.
    append_event(&s, &usage(8, "2026-12-05T11:00:00.000Z", 9.5, "USD"));
    st.scan_session("s-1", &s, "claude", None).unwrap();
    let g = st.inner.lock().unwrap();
    let costs = &g.days["2026-12-05"]["s-1"].models[""].costs;
    assert!((costs["USD"] - 0.5).abs() < 0.001, "costs={costs:?}");
}

#[test]
fn model_switch_splits_active_time() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            status(1, "2026-12-05T10:00:00.000Z", "working"),
            "{\"seq\":2,\"ts\":\"2026-12-05T10:30:00.000Z\",\"type\":\"config_options\",\"options\":[{\"id\":\"model\",\"name\":\"Model\",\"currentValue\":\"m2\",\"options\":[]}]}".to_string(),
            status(3, "2026-12-05T11:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", Some("m1")).unwrap();
    let g = st.inner.lock().unwrap();
    let d = &g.days["2026-12-05"]["s-1"];
    // m1 : 10:00→10:30 = 1800 ; m2 : 10:30→11:00 = 1800.
    assert_eq!(d.models["m1"].active_secs, 1800.0);
    assert_eq!(d.models["m2"].active_secs, 1800.0);
}

/// #523 : le journal ne porte plus `config_options` en clair — la
/// sysline compacte `config_snapshot` (params.model) sert la même
/// timeline de coûts qu'un event config_options historique.
#[test]
fn model_switch_via_config_snapshot() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            status(1, "2026-12-05T10:00:00.000Z", "working"),
            "{\"seq\":2,\"ts\":\"2026-12-05T10:30:00.000Z\",\"type\":\"system\",\"text\":\"2 config options\",\"code\":\"config_snapshot\",\"params\":{\"options\":2,\"models\":5,\"model\":\"m2\"}}".to_string(),
            status(3, "2026-12-05T11:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", Some("m1")).unwrap();
    let g = st.inner.lock().unwrap();
    let d = &g.days["2026-12-05"]["s-1"];
    assert_eq!(d.models["m1"].active_secs, 1800.0);
    assert_eq!(d.models["m2"].active_secs, 1800.0);
}

#[test]
fn query_paginates_and_never_sums_currencies() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            status(1, "2026-12-05T10:00:00.000Z", "working"),
            "{\"seq\":2,\"ts\":\"2026-12-05T10:05:00.000Z\",\"type\":\"user_message\",\"text\":\"bonjour\"}".to_string(),
            // 1er coût par devise = baseline ; les suivants = deltas.
            usage(3, "2026-12-05T10:06:00.000Z", 1.0, "USD"),
            usage(4, "2026-12-05T10:07:00.000Z", 2.0, "ACU"),
            usage(5, "2026-12-05T10:08:00.000Z", 1.5, "USD"),
            usage(6, "2026-12-05T10:09:00.000Z", 3.0, "ACU"),
            status(7, "2026-12-05T10:10:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", None).unwrap();
    let v = st.query(Some(30), None, Some(10)).unwrap();
    let days = v["days"].as_array().unwrap();
    let d = days.iter().find(|d| d["date"] == "2026-12-05").unwrap();
    assert_eq!(d["sessions"], 1);
    assert_eq!(d["user_messages"], 1);
    // Deux devises distinctes : USD=0.5 (1.5-1.0), ACU=1.0 (3.0-2.0)
    // — jamais fusionnées.
    assert_eq!(d["costs"]["USD"], 0.5);
    assert_eq!(d["costs"]["ACU"], 1.0);
    assert!(d["costs"].get("TOTAL").is_none());
    assert_eq!(d["by_agent"][0]["agent"], "devin");
    assert_eq!(d["active_secs"].as_f64().unwrap(), 600.0);
    assert_eq!(v["next_before"], Value::Null);
}

#[test]
fn aggregates_survive_session_deletion() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            status(1, "2026-12-05T10:00:00.000Z", "working"),
            status(2, "2026-12-05T11:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", None).unwrap();
    st.flush().unwrap();
    // Session supprimée (dossier effacé) → les agrégats persistent.
    std::fs::remove_dir_all(&s).unwrap();
    let valid = HashSet::new();
    st.prune_scans(&valid);
    let v = st.query(Some(30), None, None).unwrap();
    let days = v["days"].as_array().unwrap();
    let d = days.iter().find(|d| d["date"] == "2026-12-05").unwrap();
    assert_eq!(d["active_secs"].as_f64().unwrap(), 3600.0);
    assert!(st.inner.lock().unwrap().scans.is_empty());
}

#[test]
fn reset_then_compaction_no_double_count() {
    let (st, dir) = store();
    let s = sdir(&dir);
    // Cycle 1 : journal long — le HWM monte à seq 50, bien au-
    // delà des seqs du cycle 2 (repartis à 1).
    let mut l1 = vec![status(1, "2026-12-05T10:00:00.000Z", "working")];
    for i in 2..50u64 {
        l1.push(format!(
            "{{\"seq\":{i},\"ts\":\"2026-12-05T10:{:02}.000Z\",\"type\":\"noop\"}}",
            i % 60
        ));
    }
    l1.push(status(50, "2026-12-05T11:00:00.000Z", "idle"));
    write_events(&s, &l1);
    st.scan_session("s-1", &s, "devin", None).unwrap();

    // Reset (/clear, rebind) : journal réécrit, seqs repartent à 1.
    write_events(
        &s,
        &[
            status(1, "2026-12-06T09:00:00.000Z", "working"),
            "{\"seq\":2,\"ts\":\"2026-12-06T09:05:00.000Z\",\"type\":\"user_message\",\"text\":\"salut\"}".to_string(),
            status(3, "2026-12-06T10:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", None).unwrap();

    // Compaction : la queue conservée (seqs 2..3) déclenche un
    // re-scan complet — elle a déjà été comptée, ne doit pas
    // l'être une seconde fois (le HWM a été remis à zéro au
    // reset, sinon il restait gelé sur seq 50 et le filtre ts
    // laissait tout repasser).
    write_events(
        &s,
        &[
            "{\"seq\":2,\"ts\":\"2026-12-06T09:05:00.000Z\",\"type\":\"user_message\",\"text\":\"salut\"}".to_string(),
            status(3, "2026-12-06T10:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", None).unwrap();

    let g = st.inner.lock().unwrap();
    let d6 = &g.days["2026-12-06"]["s-1"].models[""];
    assert_eq!(d6.active_secs, 3600.0, "double comptage actif");
    assert_eq!(d6.user_msgs, 1, "double comptage messages");
    // Cycle 1 intact.
    let d5 = &g.days["2026-12-05"]["s-1"].models[""];
    assert_eq!(d5.active_secs, 3600.0);
}

#[test]
fn flush_failure_keeps_dirty_and_survives_reopen() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            status(1, "2026-12-05T10:00:00.000Z", "working"),
            status(2, "2026-12-05T11:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", None).unwrap();
    // Cible impossible : usage_stats.json est un dossier → le
    // rename du .tmp échoue.
    let target = dir.join("root/usage_stats.json");
    std::fs::create_dir_all(&target).unwrap();
    assert!(st.flush().is_err());
    // dirty conservé : une fois la cible réparée, le flush
    // persiste bien les agrégats.
    std::fs::remove_dir(&target).unwrap();
    st.flush().unwrap();
    // Réouverture du store : les agrégats sont relus du fichier.
    let st2 = UsageStore::open(&dir.join("root"));
    let v = st2.query(Some(30), None, None).unwrap();
    let days = v["days"].as_array().unwrap();
    let d = days.iter().find(|d| d["date"] == "2026-12-05").unwrap();
    assert_eq!(d["active_secs"].as_f64().unwrap(), 3600.0);
}

#[test]
fn concurrent_flushes_stay_consistent() {
    let (st, dir) = store();
    let s = sdir(&dir);
    write_events(
        &s,
        &[
            status(1, "2026-12-05T10:00:00.000Z", "working"),
            status(2, "2026-12-05T11:00:00.000Z", "idle"),
        ],
    );
    st.scan_session("s-1", &s, "devin", None).unwrap();
    // Plusieurs flush concurrents sur le même .tmp : la
    // sérialisation dédiée doit produire un fichier final valide.
    let mut hs = Vec::new();
    for _ in 0..4 {
        let st = st.clone();
        hs.push(std::thread::spawn(move || {
            for _ in 0..5 {
                st.flush().unwrap();
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let raw = std::fs::read_to_string(dir.join("root/usage_stats.json")).unwrap();
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert!(v["days"]["2026-12-05"]["s-1"].is_object());
}

#[test]
fn day_detail_is_bounded() {
    // 20 agents × 20 modèles sur UN jour : le détail doit rester
    // très en dessous du budget de frame, totaux exacts, le
    // reste compté dans *_omitted.
    let mut sessions = BTreeMap::new();
    for a in 0..20 {
        let mut models = BTreeMap::new();
        for m in 0..20u64 {
            models.insert(
                format!("m{m}"),
                ModelUse {
                    active_secs: (m + 1) as f64,
                    ..Default::default()
                },
            );
        }
        sessions.insert(
            format!("s-{a}"),
            DaySession {
                agent: format!("agent-{a:02}"),
                models,
            },
        );
    }
    let v = day_json("2026-12-05", &sessions);
    let sz = serde_json::to_string(&v).unwrap().len();
    assert!(sz < 40 * 1024, "day json {sz} bytes");
    assert_eq!(v["agents_omitted"], 4);
    let agents = v["by_agent"].as_array().unwrap();
    assert_eq!(agents.len(), 16);
    // Top modèles par temps actif : m19..m12 (secs 20..13), 12 omis.
    assert_eq!(agents[0]["models_omitted"], 12);
    assert_eq!(agents[0]["models"].as_array().unwrap().len(), 8);
    assert_eq!(agents[0]["models"][0]["model"], "m19");
    // Totaux exacts malgré la troncature : 20 agents × 210 s.
    assert_eq!(v["active_secs"].as_f64().unwrap(), 4200.0);
}
