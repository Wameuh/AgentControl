// Plugin ac-download — écriture des téléchargements utilisateur dans un
// dossier de téléchargement visible : MediaStore.Downloads (API 29+,
// scoped storage) ou répertoire externe de l'app (API 24-28). L'écriture
// est déléguée au Kotlin (`DownloadPlugin.kt`). Le consommateur est la
// commande `media_store_download_*` de client/src-tauri — aucune
// commande n'est exposée à la webview.

#[cfg(desktop)]
mod desktop;
mod error;
#[cfg(mobile)]
mod mobile;

pub use error::{Error, Result};
use tauri::Manager;

#[cfg(desktop)]
pub use desktop::Download;
#[cfg(mobile)]
pub use mobile::Download;

/// Initializes the plugin.
pub fn init<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("ac-download")
        .setup(|app, api| {
            #[cfg(mobile)]
            let dl = mobile::init(app, api)?;
            #[cfg(desktop)]
            let dl = desktop::init(app, api)?;
            app.manage(dl);
            Ok(())
        })
        .build()
}
