//! Infos système/client : plateforme, clé SSH générée, stats process,
//! tail du log client, icône fenêtre dynamique.

use anyhow::Result;
use client_core::Level;
use serde_json::{json, Value};
use tauri::State;

use crate::state::AppState;

/// Version « identité » du client : `X.Y.Z` du manifeste, suffixée
/// `-rc.K` quand le binaire a été compilé pour un tag rc (env
/// AGENTCONTROL_RC=K posé par build.yml — l'injection fichier de
/// bump_version.py est impossible sur Windows/macOS : MSI et
/// CFBundleVersion exigent du numérique). Linux/Android ont déjà le
/// suffixe dans Cargo.toml → pas de double suffixe. Sans ce suffixe
/// l'updater restait « à jour » à vie : « X.Y.Z » local > « -rc.K »
/// distant (prerelease < stable à X.Y.Z égal). Le gate mineur
/// démon↔client reste sain : minorOf() masque le suffixe.
#[tauri::command]
pub(crate) fn app_version() -> String {
    const V: &str = env!("CARGO_PKG_VERSION");
    // Re-validation ici et pas seulement à l'émission (build.rs) :
    // option_env! lit aussi l'env AMBIANTE de rustc — un
    // `AGENTCONTROL_RC=abc cargo build` passerait sinon tel quel.
    match option_env!("AGENTCONTROL_RC") {
        Some(k) if !V.contains('-') && k.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{V}-rc.{k}")
        }
        _ => V.to_string(),
    }
}

/// "android" | "windows" | "macos" | "linux" — pour les gates frontend.
#[tauri::command]
pub(crate) fn platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Connexion demandée à cette instance (`--conn` / AGENTCONTROL_CONN au
/// lancement). `None` = comportement par défaut : la dernière connexion
/// utilisée (première entrée de connections.json).
#[tauri::command]
pub(crate) fn cli_conn(state: State<'_, AppState>) -> Option<String> {
    state.cli_conn.clone()
}

/// Instances client vivantes autres que celle-ci (registre pid
/// `~/.agentcontrol/instances`, même détection que le log de boot).
/// Le frontend s'en sert pour suspendre l'auto-connexion quand une
/// seconde instance tourne déjà — deux clients passifs sur la même
/// connexion se concurrencent (flap de transport, notifications
/// doublées). `--conn` explicite reste honoré : c'est le spawn
/// délibéré de la multi-instance.
#[tauri::command]
pub(crate) fn other_instances() -> Vec<serde_json::Value> {
    crate::instance::live_others()
}

/// Lance une AUTRE instance du client liée à `conn` (clé connKey —
/// `ssh{,-native}:h:p` | `tcp:addr` | `local`) : le modèle multi-instances
/// est « 1 processus = 1 connexion », plusieurs instances en parallèle
/// chacune sur son démon, distinguée par sa couleur. L'instance courante
/// n'est pas modifiée ; la nouvelle hérite de --conn <clé>.
/// Limites : Android exclu (pas de multi-processus applicatif) ; macOS ok
/// (exec direct du binaire dans le .app, indépendant de LaunchServices).
#[tauri::command]
#[allow(unused_variables)]
pub(crate) fn spawn_instance(conn: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        return Err("multi-instance unavailable on Android".to_string());
    }
    #[cfg(not(target_os = "android"))]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = tokio::process::Command::new(exe);
        cmd.arg("--conn")
            .arg(&conn)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        client_core::hide_console(&mut cmd);
        // Détaché : l'enfant survit à la fermeture de cette instance.
        cmd.spawn().map_err(|e| format!("{e}"))?;
        client_core::log(Level::Info, format!("spawn_instance conn={conn}"));
        Ok(())
    }
}

/// Ligne authorized_keys de la clé SSH générée par l'app (SSH natif).
#[tauri::command]
pub(crate) fn ssh_pubkey() -> Result<String, String> {
    client_core::ssh_native::pubkey_line().map_err(|e| format!("{e:#}"))
}

/// Stats process client : RSS Mo + CPU % (delta depuis l'appel précédent).
#[tauri::command]
pub(crate) async fn sys_stats(state: State<'_, AppState>) -> Result<Value, String> {
    let pid = sysinfo::get_current_pid().map_err(|e| e.to_string())?;
    let mut sys = state.sys.lock().await;
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    let p = sys.process(pid).ok_or("process not found")?;
    // Débit : fenêtre glissante des 5 dernières secondes sur les compteurs
    // cumulés de client-core (toutes connexions confondues).
    let now = std::time::Instant::now();
    let rx = client_core::RX_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
    let tx = client_core::TX_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
    let mut q = state.net.lock().await;
    q.push_back((now, rx, tx));
    while q.front().map(|(t, _, _)| now.duration_since(*t).as_secs_f64() > 5.5).unwrap_or(false) {
        q.pop_front();
    }
    let (t0, rx0, tx0) = *q.front().unwrap();
    let dt = now.duration_since(t0).as_secs_f64().max(0.001);
    Ok(json!({
        "rss_mb": (p.memory() as f64 / 1_048_576.0).round(),
        "cpu": ((p.cpu_usage() as f64) * 10.0).round() / 10.0,
        "rx_bps": ((rx - rx0) as f64 / dt).round(),
        "tx_bps": ((tx - tx0) as f64 / dt).round(),
    }))
}

/// Rôle d'un process enfant du client, deviné du nom + cmdline.
/// WebKitGTK : `WebKitWebProcess` / `WebKitNetworkProcess` /
/// `WebKitGPUProcess` ; WKWebView (macOS) : `com.apple.WebKit.*` ;
/// WebView2 (Windows) : tous les enfants partagent l'exe
/// `msedgewebview2.exe`, le rôle est dans `--type=`/`--utility-sub-type`.
fn mem_role(name: &str, cmdline: &str) -> &'static str {
    let n = name.to_lowercase();
    let c = cmdline.to_lowercase();
    if n.contains("webkitwebprocess")
        || n.contains("webkit.webcontent")
        || c.contains("--type=renderer")
    {
        return "web";
    }
    if n.contains("webkitnetworkprocess")
        || n.contains("webkit.network")
        || c.contains("networkservice")
        || c.contains("network.mojom")
    {
        return "network";
    }
    if n.contains("webkitgpuprocess")
        || n.contains("webkit.gpu")
        || c.contains("gpu-process")
        || c.contains("--type=gpu")
    {
        return "gpu";
    }
    "other"
}

/// `/proc/<pid>/smaps_rollup` → champs kB (bruts, non convertis).
/// `None` hors Linux, si le fichier est illisible (permissions, noyau
/// sans CONFIG_*) ou si le process a disparu entre-temps.
fn smaps_rollup_kb(pid: u32) -> Option<std::collections::HashMap<String, f64>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let mut m = std::collections::HashMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let Ok(kb) = v
            .trim()
            .trim_end_matches("kB")
            .trim()
            .parse::<f64>()
        else {
            continue;
        };
        m.insert(k.trim().to_string(), kb);
    }
    if m.is_empty() {
        return None;
    }
    Some(m)
}

/// `/proc/<pid>/smaps_rollup` → champs kB convertis en Mo (1 décimale).
/// `None` hors Linux, si le fichier est illisible (permissions, noyau
/// sans CONFIG_*) ou si le process a disparu entre-temps.
fn smaps_rollup(pid: u32) -> Option<Value> {
    let m = smaps_rollup_kb(pid)?;
    let mb = |k: &str| {
        m.get(k).map(|kb| ((kb / 1024.0) * 10.0).round() / 10.0)
    };
    let pair = |a: &str, b: &str| match (mb(a), mb(b)) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        _ => None,
    };
    Some(json!({
        "rss_mb": mb("Rss"),
        "pss_mb": mb("Pss"),
        "anon_mb": mb("Anonymous"),
        "shared_mb": pair("Shared_Clean", "Shared_Dirty"),
        "private_mb": pair("Private_Clean", "Private_Dirty"),
        "swap_mb": mb("Swap"),
    }))
}

/// Mémoire « comptable » d'un process pour les totaux de groupe :
/// `Pss` de smaps_rollup quand lisible — les pages partagées y sont
/// comptées proportionnellement entre les processus qui les
/// mappent, donc la somme des groupes ne double-compte plus les
/// bibliothèques communes (WebKit, polices, cache…) ; RSS sinon
/// (plateforme sans /proc, process disparu, permissions).
fn accounted_mb(rss_mb: f64, pss_mb: Option<f64>) -> f64 {
    pss_mb.unwrap_or(rss_mb)
}

/// Somme des mémoires comptables d'un groupe — helper pur, testé.
fn group_accounted_mb(members: &[(f64, Option<f64>)]) -> f64 {
    members
        .iter()
        .map(|&(rss, pss)| accounted_mb(rss, pss))
        .sum()
}

/// Répartition mémoire du client, calculée À L'APPEL (clic sur
/// l'indicateur `mem` de la barre d'état — aucun polling) : RSS du
/// process hôte + descendants directs/indirects classés par rôle
/// (web content / network / gpu / autres), avec `smaps_rollup` par
/// groupe quand lisible (Linux — `/proc/<pid>/smaps_rollup`). Le web
/// process est typiquement le plus gros : c'est LA réponse au « 400
/// MB » de la barre, qui n'affiche que le RSS du process hôte.
/// Chaque groupe expose `rss_mb` (somme brute) et `pss_mb` (total
/// comptable — Pss de smaps_rollup : les pages partagées sont
/// réparties entre les processus, plus de double comptage) ; les
/// threads du process ne sont pas des membres (leur RSS serait
/// celle du process entier, répétée).
/// Hors Linux ou sans enfant identifiable : `procs` ne contient que
/// `app` — dégradé gracieux, jamais d'erreur.
#[tauri::command]
pub(crate) async fn mem_breakdown(state: State<'_, AppState>) -> Result<Value, String> {
    let pid = sysinfo::get_current_pid().map_err(|e| e.to_string())?;
    let mut sys = state.sys.lock().await;
    // Refresh `All` à la demande : la barre sonde déjà le pid hôte
    // toutes les 3 s ; ici on veut l'arbre complet — un refresh global
    // reste <50 ms et ne part qu'au clic.
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

    // Descendants du pid courant via parent() (sysinfo 0.32 n'expose
    // pas children() — on reconstruit l'arbre depuis la map complète).
    // Les threads sont exclus : sysinfo énumère /proc/<pid>/task/<tid>
    // comme des « process » enfants du leader (thread_kind = Userland),
    // avec la RSS du process ENTIER — les compter en membres et en
    // somme de groupe multipliait la mémoire affichée (~87 lignes à
    // valeur identique dans le panneau).
    let mut kids: std::collections::HashMap<u32, Vec<u32>> = Default::default();
    for (p, pr) in sys.processes() {
        if pr.thread_kind().is_some() {
            continue;
        }
        if let Some(pp) = pr.parent() {
            kids.entry(pp.as_u32()).or_default().push(p.as_u32());
        }
    }
    let mut desc = Vec::new();
    let mut stack = vec![pid.as_u32()];
    while let Some(p) = stack.pop() {
        if let Some(cs) = kids.get(&p) {
            for &c in cs {
                desc.push(c);
                stack.push(c);
            }
        }
    }

    #[derive(Default)]
    struct Group {
        count: usize,
        rss: u64,
        // (rss_mb, pss_mb) par membre — la somme « comptable » (Pss
        // quand lisible) évite de compter les pages partagées en
        // double entre les groupes.
        mem: Vec<(f64, Option<f64>)>,
        biggest: Option<(u32, String, u64)>,
        members: Vec<Value>,
    }
    let mut groups: std::collections::HashMap<&'static str, Group> = Default::default();
    for dp in desc {
        let Some(pr) = sys.process(sysinfo::Pid::from_u32(dp)) else {
            continue;
        };
        let name = pr.name().to_string_lossy().into_owned();
        let cmdline = pr
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let role = mem_role(&name, &cmdline);
        let rss = pr.memory();
        let rss_mb = rss as f64 / 1_048_576.0;
        let pss_mb = smaps_rollup_kb(dp)
            .and_then(|m| m.get("Pss").copied())
            .map(|kb| kb / 1024.0);
        let g = groups.entry(role).or_default();
        g.count += 1;
        g.rss += rss;
        g.mem.push((rss_mb, pss_mb));
        if g.biggest.as_ref().map(|&(_, _, r)| rss > r).unwrap_or(true) {
            g.biggest = Some((dp, name.clone(), rss));
        }
        g.members.push(json!({
            "pid": dp,
            "name": name,
            "rss_mb": (rss_mb * 10.0).round() / 10.0,
        }));
    }

    // Une ligne par groupe, triée par mémoire comptable décroissante —
    // le plus gros process (typiquement le web content) est lu en
    // premier.
    let host = sys.process(pid).ok_or("process not found")?;
    let mut procs = vec![json!({
        "role": "app",
        "count": 1,
        "rss_mb": (host.memory() as f64 / 1_048_576.0 * 10.0).round() / 10.0,
        "name": host.name().to_string_lossy(),
        "smaps": smaps_rollup(pid.as_u32()),
        "members": [],
    })];
    let mut rest: Vec<(&'static str, Group)> = groups.into_iter().collect();
    for (role, mut g) in rest {
        let (big_pid, big_name, _) = g.biggest.take().unwrap_or((0, String::new(), 0));
        g.members.sort_by(|a, b| {
            b["rss_mb"]
                .as_f64()
                .partial_cmp(&a["rss_mb"].as_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // `rss_mb` = somme brute (informe), `pss_mb` = total comptable
        // quand au moins un membre a exposé Pss — le frontend affiche
        // pss_mb en priorité : les pages partagées ne sont plus
        // additionnées en double.
        let pss_seen = g.mem.iter().any(|(_, p)| p.is_some());
        procs.push(json!({
            "role": role,
            "count": g.count,
            "rss_mb": (g.rss as f64 / 1_048_576.0 * 10.0).round() / 10.0,
            "pss_mb": if pss_seen {
                Some((group_accounted_mb(&g.mem) * 10.0).round() / 10.0)
            } else {
                None
            },
            "name": big_name,
            "smaps": if big_pid != 0 { smaps_rollup(big_pid) } else { None },
            "members": g.members,
        }));
    }
    procs.sort_by(|a, b| {
        let key = |v: &Value| v["pss_mb"].as_f64().or_else(|| v["rss_mb"].as_f64());
        key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(json!({ "procs": procs }))
}

/// Les N dernières lignes du log client — `scope` : absent/"self" =
/// cette instance, "all" = toutes les bases fusionnées, ou une base
/// `client-<pid>-<ms>` explicite (sélecteur du panneau Logs).
#[tauri::command]
pub(crate) fn log_tail(n: Option<usize>, scope: Option<String>) -> String {
    client_core::log_tail(n.unwrap_or(200), scope.as_deref())
}

/// Tranche incrémentale des logs pour le suiveur live du panneau Logs :
/// {offset, data, size} — scope "self"/absent → fichier de cette
/// instance ; "all" → offset = map {base: pos} fusionnée ; base
/// explicite → ce flux. offset absent/invalide → dernière page.
#[tauri::command]
pub(crate) fn log_read(
    offset: Option<Value>,
    limit: Option<u64>,
    scope: Option<String>,
) -> Value {
    client_core::log_read(offset, limit, scope.as_deref())
}

/// Instances à scope de log : cette instance (self) puis les autres
/// vivantes avec flux dédié — alimente le sélecteur du panneau Logs.
#[tauri::command]
pub(crate) fn log_scopes(state: State<'_, AppState>) -> Vec<Value> {
    crate::instance::log_scopes(state.cli_conn.as_deref())
}

/// Écrit une ligne dans client.log depuis le frontend (erreurs UI,
/// diagnostics webview — préfixées `ui:`). Niveau tolérant, info si inconnu.
/// file vide : la callsite Rust ne dirait rien d'utile sur la source TS.
#[tauri::command]
pub(crate) fn log_write(level: &str, msg: &str) {
    let lv = client_core::Level::parse(level).unwrap_or(client_core::Level::Info);
    client_core::log_at(lv, "", 0, format!("ui: {msg}"));
}

/// Icône fenêtre dynamique selon l'état agrégé des agents :
/// "base" (sauge), "gold" (agent actif), "violet" (compaction),
/// "red" (question en attente), "grey" (aucun agent).
/// No-op sur Android (icône launcher fixe).
#[tauri::command]
#[allow(unused_variables)]
pub(crate) fn set_app_icon(window: tauri::WebviewWindow, state: &str) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    {
        let bytes: &[u8] = match state {
            "gold" => include_bytes!("../../icons/icon-gold.rgba"),
            "violet" => include_bytes!("../../icons/icon-violet.rgba"),
            "red" => include_bytes!("../../icons/icon-red.rgba"),
            "grey" => include_bytes!("../../icons/icon-grey.rgba"),
            _ => include_bytes!("../../icons/icon.rgba"),
        };
        // Contrat avec tools/gem_icon.py : RGBA brut 512×512.
        debug_assert_eq!(bytes.len(), 512 * 512 * 4);
        window
            .set_icon(tauri::image::Image::new_owned(bytes.to_vec(), 512, 512))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Verdict « update in-place possible » de l'APK Android installé
/// (plugin ac-device → PackageManager : FLAG_DEBUGGABLE + empreinte du
/// certificat signataire comparée à celle de la release, injectée au
/// build par AGENTCONTROL_ANDROID_CERT_SHA256). `"impossible"` = build
/// debug-signé ou clé étrangère → le frontend affiche le garde-fou
/// « réinstall = perte des accès » avant de télécharger l'APK.
/// Hors Android : update in-place géré par l'updater desktop, la
/// question ne se pose pas → "unknown".
#[cfg(target_os = "android")]
#[tauri::command]
pub(crate) fn app_signing(app: tauri::AppHandle) -> Result<Value, String> {
    // Manager requis pour app.state() — import local : le crate n'est
    // de toute façon pas compilé sur les autres cibles.
    use tauri::Manager;
    let dev = app.state::<tauri_plugin_ac_device::Device<tauri::Wry>>();
    let info = dev
        .signing_info(option_env!("AGENTCONTROL_ANDROID_CERT_SHA256"))
        .map_err(|e| e.to_string())?;
    serde_json::to_value(info).map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub(crate) fn app_signing() -> Result<Value, String> {
    Ok(json!({ "platform": "desktop", "update_in_place": "unknown" }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// `sysinfo::cpu_usage()` est f32 : si l'arrondi reste en f32,
    /// l'élargissement f32→f64 de serde_json expose la queue binaire
    /// (`33.3_f32` → `33.29999923706055`). Le cast AVANT l'arrondi
    /// produit un f64 propre que ryu imprime « 33.3 ».
    #[test]
    fn cpu_rounds_in_f64_not_f32() {
        let cpu_f32: f32 = 33.3;
        let v = json!({ "cpu": ((cpu_f32 as f64) * 10.0).round() / 10.0 });
        assert_eq!(v["cpu"].to_string(), "33.3");
        // Contre-exemple : la version f32 sérialise la queue binaire.
        let bad = json!({ "cpu": (cpu_f32 * 10.0).round() / 10.0 });
        assert_ne!(bad["cpu"].to_string(), "33.3");
    }

    /// Pages partagées : deux process qui mappent la même lib ont une
    /// RSS qui la compte chacun ; leur Pss la répartit. Le total de
    /// groupe doit suivre le Pss quand il existe, pas la somme des RSS.
    #[test]
    fn group_total_prefers_pss_over_rss() {
        // Process A : 400 RSS / 300 Pss ; B : 200 RSS / 150 Pss
        // (50 Mo de pages communes partagées entre les deux).
        let members = [(400.0, Some(300.0)), (200.0, Some(150.0))];
        assert_eq!(group_accounted_mb(&members), 450.0);
        // Sans Pss lisible (non-Linux, process disparu) : repli RSS.
        let members = [(400.0, None), (200.0, None)];
        assert_eq!(group_accounted_mb(&members), 600.0);
        // Mixte : chaque membre contribue par sa meilleure mesure.
        let members = [(400.0, Some(300.0)), (200.0, None)];
        assert_eq!(group_accounted_mb(&members), 500.0);
    }
}

