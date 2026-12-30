use serde::de::DeserializeOwned;
use tauri::{
    plugin::{PluginApi, PluginHandle},
    AppHandle, Runtime,
};

/// Accès au téléchargement public depuis le Rust : chaque étape
/// (open/write/close/abort) est poussée au Kotlin via
/// `run_mobile_plugin_async` — jamais de commande webview.
pub struct Download<R: Runtime>(PluginHandle<R>);

impl<R: Runtime> Download<R> {
    /// Ouvre une session de téléchargement (MediaStore `IS_PENDING`
    /// sur API 29+, fichier legacy sinon) — `@Command downloadOpen`
    /// Kotlin. Retour `{"id", "path"}`.
    pub async fn download_open(&self, name: &str) -> crate::Result<serde_json::Value> {
        self.0
            .run_mobile_plugin_async("downloadOpen", serde_json::json!({ "name": name }))
            .await
            .map_err(Into::into)
    }

    /// Écrit une tranche base64 dans la session `id` — `@Command
    /// downloadWrite` Kotlin. Retour `{"written": <octets>}`.
    pub async fn download_write(&self, id: i64, data: &str) -> crate::Result<serde_json::Value> {
        self.0
            .run_mobile_plugin_async(
                "downloadWrite",
                serde_json::json!({ "id": id, "data": data }),
            )
            .await
            .map_err(Into::into)
    }

    /// Ferme le flux et publie l'entrée MediaStore (`IS_PENDING=0`) —
    /// `@Command downloadClose` Kotlin. Retour `{"path"}`.
    pub async fn download_close(&self, id: i64) -> crate::Result<serde_json::Value> {
        self.0
            .run_mobile_plugin_async("downloadClose", serde_json::json!({ "id": id }))
            .await
            .map_err(Into::into)
    }

    /// Annule une session en gardant le dossier propre — `@Command
    /// downloadAbort` Kotlin (supprime l'entrée pending).
    pub async fn download_abort(&self, id: i64) -> crate::Result<serde_json::Value> {
        self.0
            .run_mobile_plugin_async("downloadAbort", serde_json::json!({ "id": id }))
            .await
            .map_err(Into::into)
    }
}

/// Enregistre la classe Kotlin auprès du runtime Android.
#[cfg(target_os = "android")]
pub fn init<R: Runtime, C: DeserializeOwned>(
    _app: &AppHandle<R>,
    api: PluginApi<R, C>,
) -> crate::Result<Download<R>> {
    let handle = api.register_android_plugin("dev.agentcontrol.download", "DownloadPlugin")?;
    Ok(Download(handle))
}

/// Pas d'implémentation iOS : un build iOS doit échouer à la
/// compilation plutôt que paniquer au lancement.
#[cfg(not(target_os = "android"))]
pub fn init<R: Runtime, C: DeserializeOwned>(
    _app: &AppHandle<R>,
    _api: PluginApi<R, C>,
) -> crate::Result<Download<R>> {
    compile_error!("ac-download : seul Android est supporté")
}
