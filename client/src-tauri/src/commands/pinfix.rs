//! Réparation de l'icône épinglée taskbar (Windows, #392).
//!
//! `pinfix_status` lit l'état publié par la passe pinfix de démarrage
//! (`~/.agentcontrol/pinfix-state.json`) — `available:false` sur les
//! autres plateformes ou avant la première passe. `pinfix_repair`
//! relance une réparation complète (unpin/repin via verbes shell) et
//! renvoie le résultat ; l'appelant a besoin de l'AUMID = identifier
//! du bundle, relu depuis la config Tauri.

use serde_json::{json, Value};

/// État du pinfix : `{available, state?}` — `state` = JSON persisté
/// par windows_pin (champs scanned/ours/taskbar/tombstones/ok/fixed/
/// iconfix/err/attention/repair/ts/kind).
#[tauri::command]
pub(crate) fn pinfix_status() -> Value {
    #[cfg(target_os = "windows")]
    {
        match crate::windows_pin::status() {
            Some(s) => json!({ "available": true, "state": s }),
            None => json!({ "available": true, "state": null }),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        json!({ "available": false })
    }
}

/// Réparation guidée : unpin/repin complet + refresh shell. Renvoie
/// `{state, repair}` — `repair.result` = ok|partial|fail|none.
/// `Err` = le script n'a pas pu aboutir (powershell absent, .ps1
/// inscriptible, exit≠0).
#[tauri::command]
#[allow(unused_variables)]
pub(crate) async fn pinfix_repair(app: tauri::AppHandle) -> Result<Value, String> {
    #[cfg(target_os = "windows")]
    {
        let aumid = app.config().identifier.clone();
        // Le script dure quelques secondes (compile Add-Type + sleeps
        // shell) — hors du thread IPC.
        tauri::async_runtime::spawn_blocking(move || crate::windows_pin::run_repair(&aumid))
            .await
            .map_err(|e| format!("spawn_blocking: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("pinfix_repair: Windows uniquement".to_string())
    }
}
