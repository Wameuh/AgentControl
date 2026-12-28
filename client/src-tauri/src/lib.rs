//! AgentControl — shell Tauri au-dessus de client-core.
//! Toutes les commandes délèguent au démon via le protocole NDJSON.
//! Le bin (desktop) ne fait qu'appeler `run()` ; Android entre par
//! `tauri::mobile_entry_point`.

mod commands;
mod instance;
mod state;
mod stream;
#[cfg(target_os = "windows")]
mod windows_pin;

use state::AppState;
use tauri::Manager;
use tokio::sync::Mutex;

/// Connexion cible passée à l'instance : `--conn <clé>` / `--conn=<clé>`
/// (clé `ssh{,-native}:h:p` | `tcp:addr` | `local`), repli env
/// AGENTCONTROL_CONN. Le frontend résout la cfg complète dans
/// connections.json ; une clé inconnue retombe sur la dernière connexion.
fn cli_conn_arg() -> Option<String> {
    let mut it = std::env::args().skip(1);
    let mut arg = None;
    while let Some(a) = it.next() {
        if a == "--conn" {
            arg = it.next();
            break;
        }
        if let Some(v) = a.strip_prefix("--conn=") {
            arg = Some(v.to_string());
            break;
        }
    }
    // Valeur vide (« --conn "" », « --conn= ») = directive absente — comme
    // côté env : sans ce filtre, willConnect teinterait pour un bind qui
    // ne suivra pas (autoconnect off).
    arg.filter(|v| !v.is_empty())
        .or_else(|| std::env::var("AGENTCONTROL_CONN").ok().filter(|v| !v.is_empty()))
}

/// Windows : AppUserModelID explicite = identifier du bundle. Sans cet
/// appel, Windows dérive l'AUMID du processus depuis le chemin/ressources
/// de l'exe — différent de celui posé par les installateurs sur leurs
/// raccourcis (NSIS `SetLnkAppUserModelId`, WiX `ShortcutProperty
/// System.AppUserModel.ID`, tous deux = `{{bundle_id}}`) → le pin
/// taskbar ne groupe pas avec la fenêtre et l'icône épinglée se perd
/// quand l'exe est remplacé/déplacé par une update. À poser avant toute
/// création de fenêtre.
#[cfg(target_os = "windows")]
fn set_app_user_model_id(id: &str) {
    let aumid: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    let hr = unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
            aumid.as_ptr(),
        )
    };
    if hr != 0 {
        client_core::log(
            client_core::Level::Warn,
            format!("SetCurrentProcessExplicitAppUserModelID a échoué (HRESULT {hr:#010x})"),
        );
    }
}

/// Bridge `SecretBox` (client-core) → plugin `ac-keystore` : les
/// fichiers secrets du core passent par AES/GCM du keystore Android.
/// Résolution paresseuse via `app.state` — la state est managée par le
/// plugin à l'init, avant le premier accès fichier.
#[cfg(target_os = "android")]
struct KeystoreBox(tauri::AppHandle);

#[cfg(target_os = "android")]
impl client_core::SecretBox for KeystoreBox {
    fn seal(&self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.0
            .state::<tauri_plugin_ac_keystore::Keystore<tauri::Wry>>()
            .seal(data)
            .map_err(|e| anyhow::anyhow!("keystore seal: {e}"))
    }
    fn open(&self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.0
            .state::<tauri_plugin_ac_keystore::Keystore<tauri::Wry>>()
            .open(data)
            .map_err(|e| anyhow::anyhow!("keystore open: {e}"))
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Un fichier de log par instance (« client-<pid>-<ms>.log ») :
    // les fenêtres multi-instances ne partagent plus client.log —
    // rotation isolée, vue « self » propre au panneau Logs. À poser
    // avant la première ligne écrite (writer paresseux mais unique).
    // Le ms évite la confusion si l'OS réutilise le pid.
    client_core::init_log_base(&format!(
        "client-{}-{}",
        std::process::id(),
        client_core::unix_ms()
    ));
    // Workaround WebKitGTK : webview blanche/noire après unfocus ou au boot
    // (compositing GPU — bug connu Tauri sur Linux/Wayland/Nvidia).
    #[cfg(not(target_os = "android"))]
    {
        if std::env::var("WEBKIT_DISABLE_COMPOSITING_MODE").is_err() {
            unsafe { std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1") };
        }
        // Rendu figé / input sourd après unfocus (DMA-BUF renderer, Nvidia/Wayland)
        if std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER").is_err() {
            unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
        }
    }
    // IM Linux (AppImage) : le hook gtk de linuxdeploy exporte
    // GTK_IM_MODULE_FILE vers l'immodules.cache EMBARQUÉ, régénéré au
    // build sur l'hôte de CI — sans les modules IM de l'utilisateur
    // (im-ibus, im-fcitx…) → GTK ne charge aucun moteur : dead keys,
    // compose et IME semblent inertes dans la webview (diagnostic
    // block/buzz-app#2781). On repart sur le cache de la GTK3 **hôte** :
    // ses entrées sont des chemins absolus vers les .so système, donc
    // GTK charge les modules de l'utilisateur même depuis l'AppDir.
    // Retirer la variable ne suffirait pas : GTK_EXE_PREFIX pointe
    // aussi dans l'AppDir et le cache par défaut y serait identique.
    // Sans cache hôte couvrant le moteur demandé, on garde l'embarqué.
    #[cfg(target_os = "linux")]
    if std::env::var_os("APPDIR").is_some() {
        // GTK_IM_MODULE peut être une liste de repli « a:b:c » (ex.
        // « wayland:ibus » sur Fedora) — on ne retient que les modules
        // chargeables : « simple »/« wayland »/« none » sont builtin
        // GTK ou backend, pas des entrées du cache.
        let want: Vec<String> = std::env::var("GTK_IM_MODULE")
            .map(|v| {
                v.split(':')
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "simple" && *s != "wayland" && *s != "none")
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // Un cache « couvre » le besoin si un moteur demandé y figure,
        // ou — GTK_IM_MODULE absent — s'il connaît ibus/fcitx.
        let covers = |cache: &str| {
            if want.is_empty() {
                cache.contains("\"ibus\"") || cache.contains("\"fcitx\"")
            } else {
                want.iter().any(|m| cache.contains(&format!("\"{m}\"")))
            }
        };
        let bundled = std::env::var("GTK_IM_MODULE_FILE")
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        if !covers(&bundled) {
            // immodules.cache hôte : <libdir>/gtk-3.0/3.0.0/, libdir
            // pouvant être multiarch. Triplets natifs d'abord — un
            // cache 32 bits sur un processus 64 bits ne charge pas.
            let arch = std::env::consts::ARCH;
            let mut libdirs: Vec<std::path::PathBuf> = Vec::new();
            for t in [
                format!("{arch}-linux-gnu"),
                format!("{arch}-pc-linux-gnu"),
                format!("{arch}-linux-musl"),
            ] {
                libdirs.push(std::path::Path::new("/usr/lib").join(&t));
                libdirs.push(std::path::Path::new("/usr/local/lib").join(&t));
            }
            for base in ["/usr/lib", "/usr/local/lib", "/usr/lib64", "/lib", "/lib64"] {
                let b = std::path::Path::new(base);
                libdirs.push(b.to_path_buf());
                if let Ok(rd) = std::fs::read_dir(b) {
                    for e in rd.flatten() {
                        libdirs.push(e.path());
                    }
                }
            }
            let mut repointed = false;
            for d in libdirs {
                let c = d.join("gtk-3.0/3.0.0/immodules.cache");
                if let Ok(host) = std::fs::read_to_string(&c) {
                    if covers(&host) {
                        unsafe { std::env::set_var("GTK_IM_MODULE_FILE", &c) };
                        client_core::log(
                            client_core::Level::Info,
                            format!("GTK_IM_MODULE_FILE → cache hôte {}", c.display()),
                        );
                        repointed = true;
                        break;
                    }
                }
            }
            if !repointed {
                client_core::log(
                    client_core::Level::Warn,
                    "AppImage : aucun immodules.cache hôte ne couvre le moteur IM demandé — cache embarqué conservé",
                );
            }
        }
    }
    let context = tauri::generate_context!();
    // AUMID posé avant le Builder (donc avant toute fenêtre) : la valeur
    // suit `identifier` de tauri.conf.json — source unique partagée avec
    // les raccourcis des installateurs.
    #[cfg(target_os = "windows")]
    set_app_user_model_id(context.config().identifier.as_str());
    // Pins taskbar créés avant l'AUMID explicite : .lnk sans
    // System.AppUserModel.ID → icône « sautée » à chaque update.
    // Réparation one-shot en arrière-plan (PowerShell + IPropertyStore,
    // + IconLocation/refresh shell depuis #392) — l'état alimente la
    // ligne « Icône épinglée » des Réglages (pinfix_status/repair).
    #[cfg(target_os = "windows")]
    windows_pin::spawn_fix(context.config().identifier.as_str());
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        // Spike STT : squelette Kotlin — commande bidon `stt_ping`,
        // RECORD_AUDIO mergé depuis le manifest du module (backlog #131).
        .plugin(tauri_plugin_ac_stt::init())
        // Lecteur vidéo du panneau fichiers : ranges HTTP → tranches
        // read_file RPC (jamais le fichier entier en mémoire).
        .register_asynchronous_uri_scheme_protocol("acvideo", stream::handler)
        .setup(|app| {
            // Android : pas de HOME — les chemins client-core (clé SSH,
            // connexions, logs) racinent dans le app_data_dir.
            #[cfg(target_os = "android")]
            {
                if let Ok(d) = app.path().app_data_dir() {
                    client_core::init_paths(d.join("agentcontrol"));
                }
                // Box installée même si app_data_dir a échoué : un secret
                // sans keystore échoue plutôt que d'être écrit en clair.
                client_core::init_secret_box(KeystoreBox(app.handle().clone()));
            }
            // Cycle de vie : pid/ppid/version/exe/conn + instances
            // concurrentes — indispensable pour corréler un flap transport
            // à un relaunch post-update ou à un spawn_instance.
            instance::init(cli_conn_arg().as_deref());
            // Icône fenêtre = gemme générée (marche aussi avec --no-bundle,
            // là où les icônes de bundle ne sont pas installées).
            #[cfg(not(target_os = "android"))]
            if let Some(w) = app.get_webview_window("main") {
                let img = tauri::image::Image::new_owned(
                    include_bytes!("../icons/icon.rgba").to_vec(),
                    512,
                    512,
                );
                let _ = w.set_icon(img);
            }
            // IME Linux : wry force `enable_preedit(false)` sur webkitgtk
            // (contournement du bug de positionnement fcitx tauri#5986,
            // posé en wry 0.29) sans opt-out — tauri-apps/wry#1724
            // n'est pas encore mergé. Sans preedit, les IME à composition
            // (CJK, dead keys/compose affichés en preedit) semblent
            // inertes dans le composer. On le réactive quand le webkit
            // lié est assez récent pour le fix upstream du positionnement
            // (WebKitGTK ≥ 2.44.2 — « Avoid notifying an empty cursor
            // rectangle to input methods » n'arrive qu'en 2.44.2 ; en
            // dessous on garde le comportement wry pour ne pas
            // réintroduire tauri#5986).
            #[cfg(target_os = "linux")]
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.with_webview(|wv| {
                    use webkit2gtk::{InputMethodContextExt, WebViewExt};
                    let (major, minor, micro) = unsafe {
                        (
                            webkit2gtk::ffi::webkit_get_major_version(),
                            webkit2gtk::ffi::webkit_get_minor_version(),
                            webkit2gtk::ffi::webkit_get_micro_version(),
                        )
                    };
                    // Plancher ≥ (2, 44, 2) — comparaison lexicographique.
                    if (major, minor, micro) >= (2, 44, 2) {
                        if let Some(im) = wv.inner().input_method_context() {
                            im.set_enable_preedit(true);
                        }
                    }
                });
            }
            Ok(())
        })
        .manage(AppState {
            conns: Mutex::new(std::collections::HashMap::new()),
            default_conn: Mutex::new(None),
            subs: Mutex::new(std::collections::HashMap::new()),
            sys: Mutex::new(sysinfo::System::new()),
            net: Mutex::new(std::collections::VecDeque::new()),
            cli_conn: cli_conn_arg(),
            next_gen: std::sync::atomic::AtomicU64::new(0),
            list_page: Mutex::new(std::collections::HashMap::new()),
            pr_page: Mutex::new(std::collections::HashMap::new()),
            sessions_delta: Mutex::new(std::collections::HashMap::new()),
            sessions_cache: Mutex::new(std::collections::HashMap::new()),
            pr_cache: Mutex::new(std::collections::HashMap::new()),
            catalogs_cache: Mutex::new(std::collections::HashMap::new()),
        })
        .invoke_handler(tauri::generate_handler![
            commands::connect::connect,
            commands::connect::disconnect,
            commands::connect::subscribe,
            commands::ensure_daemon::ensure_daemon,
            commands::session::call,
            commands::files::write_download,
            commands::files::media_store_download_open,
            commands::files::media_store_download_write,
            commands::files::media_store_download_close,
            commands::files::media_store_download_abort,
            commands::files::clipboard_file_stat,
            commands::files::clipboard_file_read,
            commands::files::clipboard_image_read,
            commands::saved::saved_connections,
            commands::saved::save_connection,
            commands::saved::remove_connection,
            commands::saved::ssh_hosts,
            commands::pair::pair_payload,
            commands::pair::pair_import_key,
            commands::pair::pair_resolve,
            commands::pair::pair_begin,
            commands::pair::pair_poll,
            commands::pair::pair_cleanup,
            commands::pair::pair_devices,
            commands::pair::pair_revoke,
            commands::pair::pair_attempt,
            commands::open_url::open_url_ext,
            commands::system::app_version,
            commands::system::platform,
            commands::system::cli_conn,
            commands::system::other_instances,
            commands::system::spawn_instance,
            commands::system::ssh_pubkey,
            commands::system::sys_stats,
            commands::system::mem_breakdown,
            commands::system::log_tail,
            commands::system::log_read,
            commands::system::log_scopes,
            commands::system::log_write,
            commands::system::set_app_icon,
            commands::system::app_signing,
            commands::update::check_update,
            commands::update::update_client,
            commands::update::update_last_status,
            commands::pinfix::pinfix_status,
            commands::pinfix::pinfix_repair,
        ]);
    // Chiffrement au repos des secrets (clé app ed25519, clés appairées,
    // connections.json) via Android Keystore — desktop inchangé.
    #[cfg(target_os = "android")]
    let builder = builder
        .plugin(tauri_plugin_ac_keystore::init())
        // Verdict « update in-place possible » (signature de l'APK
        // installé vs certificat release) — garde-fou uninstall Android
        // (+ barres système lisibles dans les deux thèmes, Y4).
        .plugin(tauri_plugin_ac_device::init())
        // Téléchargements workspace → Download/AgentControl via
        // MediaStore (API 29+, scoped storage) ou dossier externe app.
        .plugin(tauri_plugin_ac_download::init())
        // Retour haptique : envoi, réponse à une demande, question au
        // premier plan — coupé avec les sons côté webview.
        .plugin(tauri_plugin_haptics::init());
    builder
        .run(context)
        .expect("error while running tauri application");
}