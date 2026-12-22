//! Fichiers locaux : écriture des tranches de téléchargement (base64)
//! reçues du démon vers le fichier choisi par l'utilisateur.

use anyhow::Result;
use std::path::PathBuf;

/// Écrit une tranche de téléchargement (base64) dans `path` — flux du
/// fichier workspace démon → fichier local choisi par l'utilisateur.
/// Retourne le nombre d'octets écrits.
#[tauri::command]
pub(crate) fn write_download(path: String, data: String, append: bool) -> Result<u64, String> {
    use base64::Engine;
    use std::io::Write;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| e.to_string())?;
    let p = PathBuf::from(&path);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true);
    if append {
        o.append(true);
    } else {
        o.truncate(true);
    }
    let mut f = o.open(&p).map_err(|e| e.to_string())?;
    f.write_all(&bytes).map_err(|e| e.to_string())?;
    Ok(bytes.len() as u64)
}

// ---- Téléchargement Android : MediaStore / legacy ---------------------
// write_download reste la voie desktop (chemin choisi par l'utilisateur).
// Sur Android, le scoped storage interdit l'écriture directe dans
// Download/ : le plugin ac-download passe par MediaStore (entrée
// IS_PENDING puis publication) sur API 29+, avec repli sur le
// répertoire externe de l'app en dessous — visible dans l'app Fichiers
// sans MANAGE_EXTERNAL_STORAGE. Ce sont des wrappers Rust-only : la
// webview n'appelle jamais le plugin directement.

#[cfg(target_os = "android")]
#[tauri::command]
pub(crate) async fn media_store_download_open(
    app: tauri::AppHandle,
    name: String,
) -> Result<serde_json::Value, String> {
    use tauri::Manager;
    app.state::<tauri_plugin_ac_download::Download<tauri::Wry>>()
        .download_open(&name)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub(crate) async fn media_store_download_open(_name: String) -> Result<serde_json::Value, String> {
    Err("media_store_download_open is Android-only".into())
}

#[cfg(target_os = "android")]
#[tauri::command]
pub(crate) async fn media_store_download_write(
    app: tauri::AppHandle,
    id: i64,
    data: String,
) -> Result<u64, String> {
    use tauri::Manager;
    let v = app
        .state::<tauri_plugin_ac_download::Download<tauri::Wry>>()
        .download_write(id, &data)
        .await
        .map_err(|e| e.to_string())?;
    v.get("written")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "réponse ac-download invalide".to_string())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub(crate) async fn media_store_download_write(_id: i64, _data: String) -> Result<u64, String> {
    Err("media_store_download_write is Android-only".into())
}

#[cfg(target_os = "android")]
#[tauri::command]
pub(crate) async fn media_store_download_close(
    app: tauri::AppHandle,
    id: i64,
) -> Result<serde_json::Value, String> {
    use tauri::Manager;
    app.state::<tauri_plugin_ac_download::Download<tauri::Wry>>()
        .download_close(id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub(crate) async fn media_store_download_close(_id: i64) -> Result<serde_json::Value, String> {
    Err("media_store_download_close is Android-only".into())
}

#[cfg(target_os = "android")]
#[tauri::command]
pub(crate) async fn media_store_download_abort(
    app: tauri::AppHandle,
    id: i64,
) -> Result<(), String> {
    use tauri::Manager;
    app.state::<tauri_plugin_ac_download::Download<tauri::Wry>>()
        .download_abort(id)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub(crate) async fn media_store_download_abort(_id: i64) -> Result<(), String> {
    Err("media_store_download_abort is Android-only".into())
}

// ---- Collage presse-papier : fichiers copiés depuis un gestionnaire --
// Linux/WebKitGTK n'expose pas de File object au paste d'un fichier
// copié — le clipboard porte des URI `file://` (text/uri-list,
// x-special/gnome-copied-files, parfois text/plain « copy\nfile://… »).
// Ces commandes ne servent QUE ce flux : bornées au scheme `file:` et
// aux fichiers réguliers existants — pas de lecture de chemins
// arbitraires fournis par d'autres callers.

/// Taille max d'une tranche lue par clipboard_file_read — le client
/// découpe déjà à 4 Mio ; la borne protège d'un appel déraisonnable.
const CLIP_READ_CAP: u64 = 8 * 1024 * 1024;

/// URI `file://` → chemin local. Refuse tout autre scheme.
fn clipboard_path(uri: &str) -> Result<PathBuf, String> {
    let u = url::Url::parse(uri).map_err(|e| format!("invalid URI: {e}"))?;
    if u.scheme() != "file" {
        return Err("non-file:// URI refused".into());
    }
    u.to_file_path()
        .map_err(|_| "invalid file:// URI".to_string())
}

/// Métadonnées (nom, taille) du fichier visé par une URI clipboard —
/// alimente la pipeline d'upload existante (cap 256 Mio côté TS).
#[derive(serde::Serialize)]
pub(crate) struct ClipFileStat {
    name: String,
    size: u64,
}

#[tauri::command]
pub(crate) fn clipboard_file_stat(uri: String) -> Result<ClipFileStat, String> {
    let p = clipboard_path(&uri)?;
    let md = std::fs::metadata(&p).map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err("not a regular file".into());
    }
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "file".into());
    Ok(ClipFileStat {
        name,
        size: md.len(),
    })
}

/// Tranche [offset, offset+limit) du fichier clipboard en base64 —
/// même contrat que les tranches write_file côté upload.
#[tauri::command]
pub(crate) fn clipboard_file_read(uri: String, offset: u64, limit: u64) -> Result<String, String> {
    use base64::Engine;
    use std::io::{Read, Seek, SeekFrom};
    let p = clipboard_path(&uri)?;
    // is_file comme stat : une URI vers une FIFO bloquerait open() en
    // attente d'un writer — le check avant open évite le blocage.
    if !std::fs::metadata(&p).map(|m| m.is_file()).unwrap_or(false) {
        return Err("not a regular file".into());
    }
    let mut f = std::fs::File::open(&p).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.take(limit.min(CLIP_READ_CAP))
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&buf))
}

// ---- Image du presse-papier : repli WebKitGTK/Linux -------------------
// Sous Linux/WebKitGTK, une image copiée (capture d'écran, copie depuis
// une app) n'arrive pas en File dans l'event paste — la webview ne
// voit ni items ni files exploitables. Ce repli lit le presse-papier
// système directement (arboard : X11/Wayland, Wayland ET X11 couverts
// par le backend choisi selon la session) et ré-encode en PNG.

/// Image lue dans le presse-papier — `data` = PNG base64, `mime`
/// toujours « image/png » (ré-encodage uniforme quel que soit le
/// format source).
#[derive(serde::Serialize)]
pub(crate) struct ClipImage {
    mime: String,
    data: String,
}

/// `None` = pas d'image dans le presse-papier (collage texte ou
/// clipboard vide) — le client laisse alors le défaut webview.
/// Async + spawn_blocking : la lecture clipboard X11/Wayland attend le
/// process propriétaire de la sélection (secondes possibles) et
/// l'encodage PNG d'une capture est coûteux — hors thread principal.
#[tauri::command]
pub(crate) async fn clipboard_image_read() -> Result<Option<ClipImage>, String> {
    tauri::async_runtime::spawn_blocking(clipboard_image_read_impl)
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(target_os = "linux")]
fn clipboard_image_read_impl() -> Result<Option<ClipImage>, String> {
    use base64::Engine;
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    // ContentNotAvailable = clipboard vide ou contenu non-image
    // (collage texte) → None, le client laisse le défaut webview.
    let img = match cb.get_image() {
        Ok(i) => i,
        Err(arboard::Error::ContentNotAvailable) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    // Borne mémoire : le PNG/base64 complet transite en une réponse
    // IPC avant le contrôle MAX_BYTES côté client — même plafond que
    // l'upload (256 Mio) sur les pixels bruts RGBA.
    if img.bytes.len() > 256 * 1024 * 1024 {
        return Err("clipboard image too large".into());
    }
    // arboard rend du RGBA8 brut — PNG via le crate `png` (0.18,
    // partagé avec la chaîne `image` d'arboard), format unique pour
    // la suite côté client.
    let mut png = Vec::new();
    {
        let mut enc =
            png::Encoder::new(&mut png, img.width as u32, img.height as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(img.bytes.as_ref())
            .map_err(|e| e.to_string())?;
    }
    Ok(Some(ClipImage {
        mime: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(&png),
    }))
}

/// Hors Linux le chemin File de la webview couvre le collage image —
/// la commande reste enregistrée (le handler Tauri est commun) mais
/// refuse proprement.
#[cfg(not(target_os = "linux"))]
fn clipboard_image_read_impl() -> Result<Option<ClipImage>, String> {
    Err("clipboard image read is linux-only".into())
}
