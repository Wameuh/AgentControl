use serde::de::DeserializeOwned;
use tauri::{plugin::PluginApi, AppHandle, Runtime};

/// Stub desktop : MediaStore n'existe que côté Kotlin (Android). Le
/// plugin n'est de toute façon enregistré que sous cfg(mobile) dans
/// l'app — ce stub ne sert qu'à compiler la crate ailleurs.
pub struct Download<R: Runtime>(#[allow(dead_code)] AppHandle<R>);

impl<R: Runtime> Download<R> {
    pub async fn download_open(&self, _name: &str) -> crate::Result<serde_json::Value> {
        Err(crate::Error::AndroidOnly)
    }

    pub async fn download_write(&self, _id: i64, _data: &str) -> crate::Result<serde_json::Value> {
        Err(crate::Error::AndroidOnly)
    }

    pub async fn download_close(&self, _id: i64) -> crate::Result<serde_json::Value> {
        Err(crate::Error::AndroidOnly)
    }

    pub async fn download_abort(&self, _id: i64) -> crate::Result<serde_json::Value> {
        Err(crate::Error::AndroidOnly)
    }
}

/// Initializes the desktop implementation of the plugin.
pub fn init<R: Runtime, C: DeserializeOwned>(
    app: &AppHandle<R>,
    _api: PluginApi<R, C>,
) -> crate::Result<Download<R>> {
    Ok(Download(app.clone()))
}
