//! Windows : réparation des pins/raccourcis liés à l'AppUserModelID.
//!
//! Les pins taskbar créés avant l'AUMID explicite (#214 process, #253
//! installateurs) sont des .lnk SANS la propriété `System.AppUserModel.ID` :
//! Windows dérive alors leur identité du chemin de l'exe → après chaque
//! update l'icône épinglée ne groupe plus avec la fenêtre et « saute » en
//! doublon, indéfiniment. Aucun changement côté app ne peut réparer un
//! .lnk déjà épinglé — on le fait ici, une fois par démarrage, en posant
//! la propriété sur les .lnk qui ciblent notre exe : pins taskbar +
//! raccourcis bureau/menu Démarrer (utilisateur ET commun — le MSI
//! per-machine pose le sien dans `%ProgramData%`) hérités
//! d'installateurs anciens. Le match par nom de binaire peut aussi
//! toucher un raccourci vers une autre installation du même exe —
//! idempotent, sans conséquence.
//!
//! Repair v2 (#392) — le pinfix AUMID seul ne suffit PAS : le pin
//! taskbar affiche une icône figée tant que l'explorateur n'a pas
//! re-résolu le .lnk. Le script couvre donc en plus :
//!   - `IconLocation` des .lnk épinglés → forcé sur leur `TargetPath`
//!     (index 0) quand il diffère — un pin dont l'icône pointait un
//!     chemin disparu affiche sinon le glyphe générique ;
//!   - détection des pins « tombstonés » (`TaskBar\Tombstones\*.lnk`
//!     ciblant notre exe) : Windows a tué le pin (cible introuvable à
//!     un moment) — la position/le pin ne peut pas être ressuscité
//!     proprement par fichier, seule la re-création (unpin/repin)
//!     répare ;
//!   - rafraîchissement shell : `SHChangeNotify` (ASSOCCHANGED) +
//!     `ie4uinit.exe -show` + UPDATEIMAGE par .lnk seulement si mutation
//!     locale ou première passe de la version (fichier stamp dans la
//!     base client) ; sans mutation, seul UPDATEIMAGE accompagne les
//!     .lnk touchés — ASSOCCHANGED viderait les caches d'icônes du shell
//!     et forcerait un redraw global à chaque lancement.
//! L'état est publié dans `pinfix-state.json` (base client) — lu par la
//! commande `pinfix_status` qui alimente la ligne « Icône épinglée »
//! des Réglages, et `pinfix_repair` qui tente un unpin/repin complet
//! via les verbes `taskbarunpin`/`taskbarpin` du shell. Les verbes sont
//! non documentés et simplement ignorés (sans exception) sur certaines
//! builds Windows 11 → le script VÉRIFIE que le pin a disparu avant de
//! déclarer `unsupported`, et qu'un `.lnk` est bien revenu après
//! repin (`ok`/`partial`/`fail`). La source de repin est toujours un
//! raccourci indépendant (menu Démarrer utilisateur/commun, bureau) —
//! à défaut, une copie %TEMP% du .lnk épinglé réparé.
//!
//! `WScript.Shell` ne sait pas écrire cette propriété (property store du
//! fichier, pas un champ IShellLink) — il faut `IPropertyStore` en COM,
//! sans equivalent typé dans windows-sys. On délègue donc à un script
//! PowerShell + `Add-Type` C# lancé en thread détaché : invisible pour
//! l'utilisateur, idempotent, journalisé dans client.log. Le C# suit la
//! même voie que le macro NSIS `SetLnkAppUserModelId` de tauri-bundler :
//! `CoCreateInstance(CLSID_ShellLink)` → `IPersistFile::Load` →
//! `QueryInterface(IPropertyStore)` → `SetValue`/`Commit` →
//! `IPersistFile::Save`.
//!
//! Les paramètres (exe, AUMID, dossier d'état, version) passent par
//! variables d'environnement `AGENTCONTROL_PINFIX_*` — jamais en
//! littéral PowerShell : un chemin accentué ou à quote (y compris les
//! smart quotes que le tokenizer PS accepte comme délimiteurs) ne peut
//! ni corrompre le script ni changer la valeur lue.

#![cfg(target_os = "windows")]

use serde_json::{json, Value};
use std::path::PathBuf;

/// Dossier de l'état pinfix (~/.agentcontrol — racine des fichiers
/// client, même que connections.json).
fn state_dir() -> PathBuf {
    client_core::config_path()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf()
}

/// État publié par la dernière passe pinfix (démarrage ou réparation
/// manuelle). `None` = jamais exécuté / illisible.
pub fn status() -> Option<Value> {
    let text = std::fs::read_to_string(state_dir().join("pinfix-state.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Lance la réparation de démarrage en arrière-plan. `aumid` =
/// `identifier` du bundle, la même valeur que `set_app_user_model_id`
/// et que les raccourcis posés par les installateurs.
pub fn spawn_fix(aumid: &str) {
    let aumid = aumid.to_string();
    std::thread::spawn(move || {
        if let Err(e) = run_script(SCRIPT, &aumid, "fix") {
            client_core::log(client_core::Level::Warn, format!("pinfix: {e}"));
        }
    });
}

/// Réparation guidée (bouton « Réparer » des Réglages) : unpin/repin
/// complet via les verbes shell + refresh. Synchrone côté appelant —
/// le script dure quelques secondes (compile Add-Type + sleeps shell).
pub fn run_repair(aumid: &str) -> Result<Value, String> {
    run_script(REPAIR_SCRIPT, aumid, "repair")
}

/// Exécute un script pinfix : agrège les includes (`__PS_HEAD__`,
/// `__HELPER_CS__`), passe les paramètres par env, écriture du .ps1
/// (BOM UTF-8 — PS 5.1 lit l'ANSI sans), spawn `powershell -File` en
/// CREATE_NO_WINDOW, chaque ligne de sortie journalisée `pinfix:` dans
/// client.log. Les lignes `pinfix-state …` / `pinfix-tomb …` /
/// `pinfix-repair …` sont relevées pour produire le JSON d'état
/// persisté dans pinfix-state.json.
fn run_script(script: &str, aumid: &str, kind: &str) -> Result<Value, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let script = assemble(script);
    // -File plutôt que -Command : pas de quoting à doubler, et le script
    // peut être relu dans %TEMP% pour debug si besoin.
    let ps1 = std::env::temp_dir().join(format!(
        "agentcontrol-pinfix-{}-{kind}.ps1",
        std::process::id()
    ));
    // BOM UTF-8 : Windows PowerShell 5.1 lit un .ps1 sans BOM en ANSI —
    // un chemin utilisateur accentué (ex. LOCALAPPDATA d'un compte
    // « René ») serait corrompu. Le BOM couvre aussi les rares
    // caractères accentués présents dans le script (« échoué »).
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend_from_slice(script.as_bytes());
    if let Err(e) = std::fs::write(&ps1, &bytes) {
        persist_state(kind, None, &[], None, Some(format!("write {ps1:?}: {e}")));
        return Err(format!("write {ps1:?}: {e}"));
    }
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ])
    .arg(&ps1)
    // Paramètres hors du script : env, pas littéraux — aux
    // chemins exotiques (accents, quotes, smart quotes PS).
    .env("AGENTCONTROL_PINFIX_EXE", exe.to_string_lossy().as_ref())
    .env("AGENTCONTROL_PINFIX_AUMID", aumid)
    .env("AGENTCONTROL_PINFIX_DIR", state_dir())
    .env("AGENTCONTROL_PINFIX_VERSION", env!("CARGO_PKG_VERSION"));
    // App GUI : sans CREATE_NO_WINDOW une console cmd clignote à chaque
    // démarrage (-WindowStyle Hidden n'agit qu'après sa création).
    // client_core::hide_console n'accepte que tokio::process::Command —
    // d'où creation_flags direct ici.
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = cmd.output();
    let _ = std::fs::remove_file(&ps1);
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            persist_state(
                kind,
                None,
                &[],
                None,
                Some(format!("spawn powershell: {e}")),
            );
            return Err(format!("spawn powershell: {e}"));
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut state: Option<Value> = None;
    let mut repair: Option<Value> = None;
    let mut tombs: Vec<String> = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        client_core::log(client_core::Level::Info, format!("pinfix: {line}"));
        if let Some(rest) = line.strip_prefix("pinfix-state ") {
            state = Some(parse_kv(rest));
        } else if let Some(name) = line.strip_prefix("pinfix-tomb ") {
            tombs.push(name.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("pinfix-repair ") {
            repair = Some(parse_kv(rest));
        }
    }
    let failed = if out.status.success() {
        None
    } else {
        Some(format!("powershell exit {:?}", out.status.code()))
    };
    // Persiste l'état pour pinfix_status — même en cas d'échec du
    // script : l'UI voit alors `attention` + `error` au lieu de
    // garder silencieusement la passe précédente.
    let st = persist_state(kind, state, &tombs, repair.clone(), failed.clone());
    if let Some(e) = failed {
        return Err(e);
    }
    Ok(json!({ "state": st, "repair": repair }))
}

/// Écrit pinfix-state.json (base client) et retourne l'objet état.
/// `attention` = pin vivant tombstoné (tombstone SANS pin vivant —
/// Windows l'a tué), erreur de passe, erreur globale, ou réparation
/// ayant échoué (`repair.result` fail/partial/unsupported) — l'UI
/// propose alors la réparation guidée / les étapes manuelles.
/// Un tombstone coexistant avec un pin vivant n'est que le résidu
/// d'un ancien pin : les .lnk de Tombstones ne sont jamais supprimés,
/// le compter garderait `attention` actif à jamais même après une
/// réparation réussie.
fn persist_state(
    kind: &str,
    state: Option<Value>,
    tombs: &[String],
    repair: Option<Value>,
    error: Option<String>,
) -> Value {
    let mut st = state.unwrap_or_else(|| json!({}));
    st["v"] = json!(2);
    st["kind"] = json!(kind);
    st["ts"] = json!(proto::now_iso());
    if !tombs.is_empty() {
        st["tombstones"] = json!(tombs);
    }
    let rep_bad = repair
        .as_ref()
        .and_then(|r| r["result"].as_str())
        .map(|s| matches!(s, "fail" | "partial" | "unsupported"))
        .unwrap_or(false);
    if let Some(r) = repair {
        st["repair"] = r;
    }
    let err = st["err"].as_u64().unwrap_or(0);
    let taskbar = st["taskbar"].as_u64().unwrap_or(0);
    let dead_pin = !tombs.is_empty() && taskbar == 0;
    st["attention"] = json!(err > 0 || dead_pin || error.is_some() || rep_bad);
    if let Some(e) = error {
        st["error"] = json!(e);
    }
    if let Ok(json) = serde_json::to_string(&st) {
        let _ = std::fs::write(state_dir().join("pinfix-state.json"), json);
    }
    st
}

/// `k=v k=v …` → objet JSON (valeurs numériques converties, le reste en
/// string). Utilisé pour les lignes `pinfix-state`/`pinfix-repair`.
fn parse_kv(s: &str) -> Value {
    let mut m = serde_json::Map::new();
    for kv in s.split_whitespace() {
        if let Some((k, v)) = kv.split_once('=') {
            let v = v.trim_matches(|c| c == '"' || c == '\'');
            m.insert(
                k.to_string(),
                v.parse::<u64>()
                    .map(Value::from)
                    .unwrap_or_else(|_| Value::String(v.to_string())),
            );
        }
    }
    Value::Object(m)
}

/// Corps C# partagé par les deux scripts : IPropertyStore (AUMID) +
/// SHChangeNotify (refresh). Injecté tel quel dans Add-Type.
const HELPER_CS: &str = r##"
using System;
using System.Runtime.InteropServices;

public static class LnkAumid
{
    [StructLayout(LayoutKind.Sequential, Pack = 4)]
    public struct PROPERTYKEY
    {
        public Guid fmtid;
        public uint pid;
    }

    // PROPVARIANT : vt(2) + reserved(6) + union. L'union fait 8 octets
    // sur x86 et 16 sur x64/arm64 (membres BLOB = cbSize + pointeur,
    // CA*, etc.) — d'où le second IntPtr de padding : le struct fait
    // 16 octets sur x86 et 24 sur x64, comme le vrai type. Sans lui,
    // GetValue écrirait au-delà du buffer marshalé. On n'utilise que
    // VT_LPWSTR (31) : pwszVal est le premier membre de l'union, à
    // l'offset 8 — stable sur toutes les cibles.
    [StructLayout(LayoutKind.Sequential)]
    public struct PROPVARIANT
    {
        public ushort vt;
        public ushort wReserved1;
        public ushort wReserved2;
        public ushort wReserved3;
        public IntPtr pwszVal;
        public IntPtr pad;
    }

    // IPersistFile complet (IUnknown + IPersist::GetClassID + les 5
    // méthodes) — l'ordre de la vtable doit être exact pour Load/Save.
    [ComImport, Guid("0000010B-0000-0000-C000-000000000046"),
     InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPersistFile
    {
        [PreserveSig] int GetClassID(out Guid pClassID);
        [PreserveSig] int IsDirty();
        [PreserveSig] int Load(
            [MarshalAs(UnmanagedType.LPWStr)] string pszFileName,
            uint dwMode);
        [PreserveSig] int Save(
            [MarshalAs(UnmanagedType.LPWStr)] string pszFileName,
            [MarshalAs(UnmanagedType.Bool)] bool fRemember);
        [PreserveSig] int SaveCompleted(
            [MarshalAs(UnmanagedType.LPWStr)] string pszFileName);
        [PreserveSig] int GetCurFile(
            [MarshalAs(UnmanagedType.LPWStr)] out string ppszFileName);
    }

    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"),
     InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore
    {
        [PreserveSig] int GetCount(out uint count);
        [PreserveSig] int GetAt(uint i, out PROPERTYKEY pkey);
        [PreserveSig] int GetValue(ref PROPERTYKEY pkey, out PROPVARIANT ppropvar);
        [PreserveSig] int SetValue(ref PROPERTYKEY pkey, ref PROPVARIANT ppropvar);
        [PreserveSig] int Commit();
    }

    [DllImport("ole32.dll")]
    static extern int CoCreateInstance(
        ref Guid rclsid, IntPtr pUnkOuter, uint dwClsContext,
        ref Guid riid, out IntPtr ppv);

    [DllImport("ole32.dll")]
    static extern void PropVariantClear(ref PROPVARIANT pvar);

    [DllImport("ole32.dll")]
    static extern int CoInitializeEx(IntPtr pvReserved, uint dwCoInit);

    [DllImport("shell32.dll")]
    static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);

    // PKEY_AppUserModel_ID = {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, pid 5
    // (System.AppUserModel.ID — la propriété écrite par ShortcutProperty
    // des .wxs et SetLnkAppUserModelId du template NSIS).
    static readonly PROPERTYKEY PKEY_AppUserModel_ID = new PROPERTYKEY
    {
        fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"),
        pid = 5
    };

    // SHCNE_ASSOCCHANGED : les apps écoutant le shell re-résolvent les
    // associations/icônes — nécessaire après mutation d'un .lnk pour
    // que l'explorateur ré-affiche la bonne icône sans restart.
    public static void NotifyAssocChanged()
    {
        SHChangeNotify(0x08000000, 0x0000, IntPtr.Zero, IntPtr.Zero);
    }

    // SHCNE_UPDATEIMAGE (0x00008000) + SHCNF_PATHW (0x0005) : demande
    // ciblée « re-résous l'icône de ce fichier » — les pins taskbar en
    // bénéficient quand l'explorateur n'a pas déjà l'image en cache.
    public static void NotifyUpdateImage(string path)
    {
        IntPtr p = Marshal.StringToCoTaskMemUni(path);
        SHChangeNotify(0x00008000, 0x0005, p, IntPtr.Zero);
        Marshal.FreeCoTaskMem(p);
    }

    // Même voie que le macro NSIS SetLnkAppUserModelId de tauri-bundler :
    // CoCreateInstance(CLSID_ShellLink) → IPersistFile::Load en
    // STGM_READWRITE → QueryInterface(IPropertyStore) → SetValue +
    // Commit → IPersistFile::Save. Le store vit sur l'objet lien et ne
    // persiste dans le .lnk qu'au Save.
    // Retour : "ok" (déjà bon), "fixed" (propriété posée), "err:<raison>".
    public static string Ensure(string lnkPath, string aumid)
    {
        try
        {
            CoInitializeEx(IntPtr.Zero, 0x2); // COINIT_APARTMENTTHREADED

            Guid clsid = new Guid("00021401-0000-0000-C000-000000000046"); // CLSID_ShellLink
            Guid iidUnk = new Guid("00000000-0000-0000-C000-000000000046"); // IID_IUnknown
            IntPtr pUnk;
            int hr = CoCreateInstance(
                ref clsid, IntPtr.Zero, 0x17 /* CLSCTX_ALL */,
                ref iidUnk, out pUnk);
            if (hr != 0 || pUnk == IntPtr.Zero)
                return "err:CoCreate 0x" + hr.ToString("x8");
            // Le RCW prend possession de la référence rendue par
            // CoCreateInstance — ne pas Release pUnk.
            object link = Marshal.GetObjectForIUnknown(pUnk);

            IPersistFile pf = (IPersistFile)link; // QueryInterface
            hr = pf.Load(lnkPath, 0x2); // STGM_READWRITE
            if (hr != 0)
                return "err:Load 0x" + hr.ToString("x8");

            IPropertyStore store = (IPropertyStore)link; // QueryInterface
            PROPERTYKEY key = PKEY_AppUserModel_ID;

            // Lecture : la propriété est absente (TYPE_E_ELEMENTNOTFOUND
            // = 0x8002802B) ou d'un autre type → on (ré)écrit.
            PROPVARIANT cur;
            hr = store.GetValue(ref key, out cur);
            if (hr == 0)
            {
                string s = null;
                if ((cur.vt == 31 || cur.vt == 8) && cur.pwszVal != IntPtr.Zero)
                    s = Marshal.PtrToStringUni(cur.pwszVal);
                PropVariantClear(ref cur);
                if (string.Equals(s, aumid, StringComparison.OrdinalIgnoreCase))
                    return "ok";
            }
            else if (hr != unchecked((int)0x8002802B))
            {
                return "err:GetValue 0x" + hr.ToString("x8");
            }

            IntPtr pstr = Marshal.StringToCoTaskMemUni(aumid);
            PROPVARIANT pv = new PROPVARIANT
            {
                vt = 31, // VT_LPWSTR
                pwszVal = pstr
            };
            hr = store.SetValue(ref key, ref pv);
            if (hr == 0)
                hr = store.Commit();
            Marshal.FreeCoTaskMem(pstr);
            if (hr != 0)
                return "err:SetValue 0x" + hr.ToString("x8");

            // Sans Save, Commit n'a modifié que l'objet lien en mémoire.
            hr = pf.Save(lnkPath, true); // fRemember
            return hr == 0 ? "fixed" : "err:Save 0x" + hr.ToString("x8");
        }
        catch (Exception e)
        {
            return "err:" + e.GetType().Name;
        }
    }
}
"##;

/// En-tête PowerShell commun : paramètres (env), chemins, helpers de
/// scan et de notification shell.
const PS_HEAD: &str = r##"
$ErrorActionPreference = 'SilentlyContinue'
$ExePath = $env:AGENTCONTROL_PINFIX_EXE
$Aumid   = $env:AGENTCONTROL_PINFIX_AUMID
$StateDir = $env:AGENTCONTROL_PINFIX_DIR
$Version = $env:AGENTCONTROL_PINFIX_VERSION
$ExeName = [IO.Path]::GetFileName($ExePath)
$TaskBarDir = Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar'
$TombDir    = Join-Path $TaskBarDir 'Tombstones'
$StartUser    = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::StartMenu)) 'Programs'
$StartCommon  = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::CommonStartMenu)) 'Programs'
$DesktopUser  = [Environment]::GetFolderPath([Environment+SpecialFolder]::Desktop)
$DesktopPublic = Join-Path $env:PUBLIC 'Desktop'

$ws = New-Object -ComObject WScript.Shell
$scanned = 0

# Candidats : .lnk dont la cible est notre exe (chemin exact ou même
# nom de binaire — un exe déplacé reste couvert). kind = taskbar |
# tombstone | other.
function Find-Ours([string]$dir, [string]$kind) {
    $found = New-Object System.Collections.Generic.List[object]
    Get-ChildItem -LiteralPath $dir -Filter *.lnk -Recurse -File -ErrorAction SilentlyContinue |
        ForEach-Object {
            $name = $_.FullName
            # Le scan récursif de TaskBar descend dans Tombstones — ces
            # .lnk sont classés 'tombstone' par leur propre passe, pas
            # 'taskbar' : un pin mort ne doit ni être réparé comme vivant
            # ni compté deux fois. L'exclusion ne s'applique PAS quand on
            # scanne TombDir elle-même (sinon elle viderait le résultat).
            # (if plutôt qu'un early-exit : la sémantique de return/
            # continue/break dans un ForEach-Object prête à confusion.)
            if (-not ($kind -ne 'tombstone' -and $name.StartsWith($TombDir))) {
            try {
                $script:scanned++
                $lnk = $ws.CreateShortcut($name)
                $target = $lnk.TargetPath
                if ($target -and
                    (($target -ieq $ExePath) -or
                     ([IO.Path]::GetFileName($target) -ieq $ExeName))) {
                    $found.Add([pscustomobject]@{ Path = $name; Kind = $kind; Target = $target })
                }
            } catch { Write-Output ("pinfix-err scan " + $name + " -> " + $_.Exception.Message) }
            }
        }
    return $found
}

# Icône d'un .lnk épinglé : forcée sur SA cible (index 0) quand
# IconLocation diffère — un pin dont l'icône pointait un chemin disparu
# (ancienne install, %TEMP%, version précédente) affiche sinon le glyphe
# générique ou une icône périmée même après update de l'exe. On utilise
# la cible du .lnk, pas l'exe courant : un pin peut viser une autre
# installation du même binaire (nom identique).
function Fix-IconLocation($lnkPath, [string]$target) {
    if (-not $target) { return 'err' }
    try {
        $lnk = $ws.CreateShortcut($lnkPath)
        $want = "$target,0"
        if ($lnk.IconLocation -ne $want) {
            $lnk.IconLocation = $want
            $lnk.Save()
            return 'fixed'
        }
        return 'ok'
    } catch { return 'err' }
}

# Rafraîchit le shell après mutation. UPDATEIMAGE par .lnk touché est
# ciblé et quasi gratuit → toujours. Le refresh COMPLET (ie4uinit
# rebuild partiel du cache + SHCNE_ASSOCCHANGED qui vide les caches
# d'icônes du shell et force un redraw global) n'a lieu que si
# $full = $true : mutation locale ou 1re passe de la version — le
# relancer à chaque démarrage serait intrusif (bureau/Explorer
# redessinés à chaque lancement de l'app).
function Refresh-Shell([string[]]$changed, [bool]$full) {
    if ($full) {
        try { Start-Process -FilePath 'ie4uinit.exe' -ArgumentList '-show' -WindowStyle Hidden } catch {}
        try { [LnkAumid]::NotifyAssocChanged() } catch {}
    }
    foreach ($p in $changed) {
        try { [LnkAumid]::NotifyUpdateImage($p) } catch {}
    }
}

# Refresh complet à faire ? Oui si mutation locale (.lnk modifié),
# sinon une fois par version (stamp dans la base client). Un pin
# tombstoné n'est PAS une mutation : Windows l'a tué, pas nous — il
# n'a rien à re-résoudre tant qu'aucun pin vivant n'existe.
function Test-NeedFull([bool]$mutated) {
    if ($mutated) { return $true }
    $stamp = Join-Path $StateDir 'pinfix-refresh.stamp'
    $old = ''
    if (Test-Path $stamp) { $old = (Get-Content $stamp -Raw -ErrorAction SilentlyContinue) }
    if ("$old".Trim() -ne $Version) {
        try { Set-Content -LiteralPath $stamp -Value $Version -NoNewline -ErrorAction Stop } catch {}
        return $true
    }
    return $false
}
"##;

/// Script de démarrage : scan + IconLocation + AUMID + refresh + état.
const SCRIPT: &str = r##"
__PS_HEAD__

$candidates = New-Object System.Collections.Generic.List[object]
foreach ($d in @($TaskBarDir, $TombDir, $DesktopUser, $DesktopPublic,
                 $StartUser, $StartCommon)) {
    $kind = if ($d -eq $TombDir) { 'tombstone' } elseif ($d -eq $TaskBarDir) { 'taskbar' } else { 'other' }
    foreach ($f in (Find-Ours $d $kind)) { $candidates.Add($f) }
}

$taskbar    = @($candidates | Where-Object { $_.Kind -eq 'taskbar' })
$tombstones = @($candidates | Where-Object { $_.Kind -eq 'tombstone' })

foreach ($t in $tombstones) { Write-Output ("pinfix-tomb " + (Split-Path $t.Path -Leaf)) }

if ($candidates.Count -eq 0) {
    Write-Output ("pinfix-state scanned=" + $scanned + " ours=0 taskbar=0 tomb=0 ok=0 fixed=0 iconfix=0 err=0")
    exit 0
}

Add-Type -TypeDefinition @'
__HELPER_CS__
'@

if (-not ('LnkAumid' -as [type])) {
    Write-Output 'pinfix-err Add-Type a échoué à compiler le helper COM'
    exit 1
}

$ok = 0; $fixed = 0; $iconfix = 0; $err = 0
$changed = New-Object System.Collections.Generic.List[string]
foreach ($c in $candidates) {
    $p = $c.Path
    # IconLocation AVANT l'AUMID : WScript.Shell.Save() réécrit le .lnk
    # par la voie IShellLink seule et peut perdre le property store —
    # la propriété System.AppUserModel.ID (posée par Ensure juste
    # après) survivrait mal à l'inverse. Uniquement sur les pins
    # taskbar : sur les raccourcis bureau/démarrer, l'icône suit déjà
    # la cible et la réécrire masquerait une icône .ico d'installateur.
    if ($c.Kind -eq 'taskbar') {
        $ir = Fix-IconLocation $p $c.Target
        if ($ir -eq 'fixed') { $iconfix++; $changed.Add($p) }
        elseif ($ir -eq 'err') { $err++ }
    }
    $r = [LnkAumid]::Ensure($p, $Aumid)
    switch -Wildcard ($r) {
        'ok'    { $ok++ }
        'fixed' { $fixed++; $changed.Add($p) }
        default { $err++; Write-Output ("pinfix-err " + $p + " -> " + $r) }
    }
}

# Refresh même sans mutation locale : un pin créé avant les fixes peut
# porter une icône que seul un re-notify shell débloque (icônes figées
# par l'explorateur — #392). Le refresh complet (ie4uinit +
# ASSOCCHANGED) part une fois par version ou sur mutation ; les
# UPDATEIMAGE ciblés accompagnent toujours les .lnk touchés.
if ($taskbar.Count -gt 0 -or $changed.Count -gt 0) {
    Refresh-Shell -changed ([string[]]$changed) -full (Test-NeedFull ($changed.Count -gt 0))
}

Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + $candidates.Count +
              " taskbar=" + $taskbar.Count + " tomb=" + $tombstones.Count +
              " ok=" + $ok + " fixed=" + $fixed + " iconfix=" + $iconfix +
              " err=" + $err)
"##;

/// Script de réparation guidée : après avoir re-posée IconLocation +
/// AUMID sur les pins existants, dépose le pin (taskbarunpin) puis le
/// recrée depuis le meilleur raccourci source (menu Démarrer
/// utilisateur > commun > bureau > copie %TEMP% du pin réparé) via
/// taskbarpin — les verbes passent par l'explorateur, donc le pin
/// recréé a l'icône fraîche. Windows ne préserve pas la position du
/// pin (ordre non exposé) — il part en fin de barre. Les verbes sont
/// ignorés SANS exception sur les builds qui les ont retirés : on
/// vérifie la disparition effective du .lnk épinglé avant de conclure
/// (`unsupported`), puis la réapparition d'un pin après repin.
const REPAIR_SCRIPT: &str = r##"
__PS_HEAD__

$pinned = @(Find-Ours $TaskBarDir 'taskbar')
$tombstones = @(Find-Ours $TombDir 'tombstone')
foreach ($t in $tombstones) { Write-Output ("pinfix-tomb " + (Split-Path $t.Path -Leaf)) }

if ($pinned.Count -eq 0 -and $tombstones.Count -eq 0) {
    Write-Output ("pinfix-repair result=none detail=no_pin")
    Write-Output ("pinfix-state scanned=" + $scanned + " ours=0 taskbar=0 tomb=0 ok=0 fixed=0 iconfix=0 err=0")
    exit 0
}

Add-Type -TypeDefinition @'
__HELPER_CS__
'@
if (-not ('LnkAumid' -as [type])) {
    Write-Output 'pinfix-repair result=fail detail=addtype'
    Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + ($pinned.Count + $tombstones.Count) +
                  " taskbar=" + $pinned.Count + " tomb=" + $tombstones.Count +
                  " ok=0 fixed=0 iconfix=0 err=1")
    exit 1
}

# 1) Remettre les .lnk épinglés en état propre AVANT de les déposer :
#    la copie %TEMP% de secours (section 3) et un éventuel pin recréé
#    depuis eux doivent porter IconLocation + AUMID.
$changed = New-Object System.Collections.Generic.List[string]
$ok = 0; $fixed = 0; $iconfix = 0; $err = 0
foreach ($c in $pinned) {
    $p = $c.Path
    # IconLocation avant Ensure : WScript.Shell.Save() peut perdre le
    # property store — voir la passe de démarrage.
    $ir = Fix-IconLocation $p $c.Target
    if ($ir -eq 'fixed') { $iconfix++; $changed.Add($p) }
    elseif ($ir -eq 'err') { $err++ }
    $r = [LnkAumid]::Ensure($p, $Aumid)
    switch -Wildcard ($r) {
        'ok'    { $ok++ }
        'fixed' { $fixed++; $changed.Add($p) }
        default { $err++; Write-Output ("pinfix-err " + $p + " -> " + $r) }
    }
}

# 2) Source de repin : le raccourci le plus « officiel » — menu
#    Démarrer utilisateur > commun (MSI per-machine) > bureau > bureau
#    public. JAMAIS le .lnk épinglé lui-même : il va être déposé ; à
#    défaut de source indépendante, on copie le pin (ou le tombstone
#    si plus aucun pin vivant) dans %TEMP% et on remet la copie en
#    état propre (IconLocation sur sa propre cible + AUMID) — le
#    property store survit à la copie binaire mais les props écrites
#    via WScript peuvent être perdues.
$source = $null
foreach ($d in @($StartUser, $StartCommon, $DesktopUser, $DesktopPublic)) {
    $hits = @(Find-Ours $d 'other')
    if ($hits.Count -gt 0) { $source = $hits[0].Path; break }
}
$tmpCopy = $null
if (-not $source) {
    $fallback = if ($pinned.Count -gt 0) { $pinned[0] } else { $tombstones[0] }
    $tmpCopy = Join-Path $env:TEMP 'AgentControl.lnk'
    try {
        Copy-Item -LiteralPath $fallback.Path -Destination $tmpCopy -Force -ErrorAction Stop
        [void](Fix-IconLocation $tmpCopy $fallback.Target)
        [void]([LnkAumid]::Ensure($tmpCopy, $Aumid))
        $source = $tmpCopy
    } catch {
        Refresh-Shell -changed ([string[]]$changed) -full $true
        Write-Output ("pinfix-repair result=fail detail=no_source")
        Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + ($pinned.Count + $tombstones.Count) +
                      " taskbar=" + $pinned.Count + " tomb=" + $tombstones.Count +
                      " ok=" + $ok + " fixed=" + $fixed + " iconfix=" + $iconfix +
                      " err=" + ($err + 1))
        exit 1
    }
}

# 3) Déposer puis repiner via les verbes shell — ou repiner directement
#    quand le pin est mort (tombstone sans pin vivant : Windows l'a
#    supprimé, il n'y a rien à déposer). taskbarunpin/taskbarpin sont
#    des verbes de shell sur *.lnk — non documentés, retirés de l'UI
#    mais encore invoquables sur la plupart des builds ; sur les builds
#    qui les ignorent (aucune exception, juste no-op), InvokeVerb ne
#    fait rien → on le DÉTECTE en vérifiant que les .lnk épinglés ont
#    réellement disparu avant de repiner.
$shell = New-Object -ComObject Shell.Application
$verbErr = $false
foreach ($c in $pinned) {
    try {
        $item = $shell.Namespace([IO.Path]::GetDirectoryName($c.Path)).ParseName([IO.Path]::GetFileName($c.Path))
        if ($item) { $item.InvokeVerb('taskbarunpin') }
        else { $verbErr = $true }
    } catch { $verbErr = $true; Write-Output ("pinfix-err unpin " + $c.Path + " -> " + $_.Exception.Message) }
}
if ($pinned.Count -gt 0) { Start-Sleep -Milliseconds 1500 }

$stillThere = @($pinned | Where-Object { Test-Path -LiteralPath $_.Path })
$result = $null; $detail = ''
if ($pinned.Count -gt 0 -and $stillThere.Count -eq $pinned.Count) {
    # Aucun pin n'a bougé → verbes non supportés par cette build :
    # repiner maintenant créerait un doublon. On garde le pin existant
    # (déjà remis en état propre en section 1) et on invite à la
    # marche manuelle.
    $result = 'unsupported'
    $detail = 'verbs_ignored source=' + (Split-Path $source -Leaf)
} elseif ($pinned.Count -gt 0 -and $stillThere.Count -gt 0) {
    # Unpin partiel : repiner ajouterait un doublon à côté des pins
    # restants — on s'arrête là, l'état reste `attention`.
    $result = 'partial'
    $detail = 'unpin_incomplete left=' + $stillThere.Count
} else {
    $pinErr = $false
    try {
        $item = $shell.Namespace([IO.Path]::GetDirectoryName($source)).ParseName([IO.Path]::GetFileName($source))
        if ($item) { $item.InvokeVerb('taskbarpin') } else { $pinErr = $true }
    } catch { $pinErr = $true; Write-Output ("pinfix-err pin " + $source + " -> " + $_.Exception.Message) }
    Start-Sleep -Seconds 2
    $after = @(Find-Ours $TaskBarDir 'taskbar')
    if ($after.Count -gt 0) { $result = 'ok' } else { $result = 'fail'; $pinErr = $true }
    $detail = 'source=' + (Split-Path $source -Leaf) + ' pin_err=' + $pinErr +
              ' repinned=' + $after.Count + ' verb_err=' + $verbErr
}
if ($tmpCopy -and (Test-Path -LiteralPath $tmpCopy)) { Remove-Item -LiteralPath $tmpCopy -Force -ErrorAction SilentlyContinue }

Write-Output ("pinfix-repair result=" + $result + " " + $detail)
Refresh-Shell -changed ([string[]]$changed) -full $true

# Bilan : tous les .lnk « à nous » vus cette passe (pins d'origine
# déposés + tombstones + pins recréés) — chemins distincts, pas de
# double comptage.
$ours = @{}
foreach ($c in $pinned) { $ours[$c.Path] = $true }
foreach ($t in $tombstones) { $ours[$t.Path] = $true }
if ($result -eq 'ok' -or $result -eq 'fail') {
    foreach ($a in @(Find-Ours $TaskBarDir 'taskbar')) { $ours[$a.Path] = $true }
}
Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + $ours.Count +
              " taskbar=" + (@(Find-Ours $TaskBarDir 'taskbar')).Count +
              " tomb=" + $tombstones.Count +
              " ok=" + $ok + " fixed=" + $fixed + " iconfix=" + $iconfix +
              " err=" + $err)
"##;

// Assemble les scripts en remplaçant les marqueurs d'inclusion.
fn assemble(tmpl: &str) -> String {
    tmpl.replace("__PS_HEAD__", PS_HEAD)
        .replace("__HELPER_CS__", HELPER_CS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les scripts assemblés ne doivent garder aucun marqueur et
    /// rester des here-string PowerShell valides : `'@` en début de
    /// ligne termine l'Add-Type — on vérifie qu'il n'apparaît qu'une
    /// fois par script.
    #[test]
    fn scripts_shape() {
        for (name, s) in [("fix", SCRIPT), ("repair", REPAIR_SCRIPT)] {
            let s = assemble(s);
            assert!(!s.contains("__PS_HEAD__"), "{name}: marqueur PS_HEAD");
            assert!(!s.contains("__HELPER_CS__"), "{name}: marqueur HELPER_CS");
            assert_eq!(
                s.matches("\n'@\n").count(),
                1,
                "{name}: here-string Add-Type déséquilibré"
            );
            assert!(s.contains("pinfix-state scanned="), "{name}: état manquant");
            // Les paramètres passent par env — aucun littéral de chemin
            // ne doit rester en placeholder.
            assert!(
                s.contains("$env:AGENTCONTROL_PINFIX_EXE"),
                "{name}: EXE env"
            );
            assert!(
                s.contains("$env:AGENTCONTROL_PINFIX_AUMID"),
                "{name}: AUMID env"
            );
        }
        let repair = assemble(REPAIR_SCRIPT);
        assert!(repair.contains("taskbarunpin"));
        assert!(repair.contains("taskbarpin"));
        assert!(repair.contains("CommonStartMenu"));
    }

    #[test]
    fn parse_kv_numbers_and_strings() {
        let v = parse_kv("scanned=42 ours=2 taskbar=1 tomb=0 err=0");
        assert_eq!(v["scanned"], 42);
        assert_eq!(v["taskbar"], 1);
        let v = parse_kv("result=ok detail=no_pin");
        assert_eq!(v["result"], "ok");
        assert_eq!(v["detail"], "no_pin");
    }
}
