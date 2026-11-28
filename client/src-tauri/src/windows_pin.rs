//! Windows : réparation des pins/raccourcis liés à l'AppUserModelID.
//!
//! Les pins taskbar créés avant l'AUMID explicite (#214 process, #253
//! installateurs) sont des .lnk SANS la propriété `System.AppUserModel.ID` :
//! Windows dérive alors leur identité du chemin de l'exe → après chaque
//! update l'icône épinglée ne groupe plus avec la fenêtre et « saute » en
//! doublon, indéfiniment. Aucun changement côté app ne peut réparer un
//! .lnk déjà épinglé — on le fait ici, une fois par démarrage, en posant
//! la propriété sur les .lnk qui ciblent notre exe : pins taskbar +
//! raccourcis bureau/menu Démarrer hérités d'installateurs anciens (un pin
//! créé depuis eux resterait cassé sinon ; le match par nom de binaire
//! peut aussi toucher un raccourci vers une autre installation du même
//! exe — idempotent, sans conséquence).
//!
//! Repair v2 (#392) — le pinfix AUMID seul ne suffit PAS : le pin
//! taskbar affiche une icône figée tant que l'explorateur n'a pas
//! re-résolu le .lnk. Le script couvre donc en plus :
//!   - `IconLocation` des .lnk épinglés → forcé sur notre exe (icône
//!     embarquée, index 0) quand il diffère — un pin dont l'icône
//!     pointait un chemin disparu affiche sinon le glyphe générique ;
//!   - détection des pins « tombstonés » (`TaskBar\Tombstones\*.lnk`
//!     ciblant notre exe) : Windows a tué le pin (cible introuvable à
//!     un moment) — la position/le pin ne peut pas être ressuscité
//!     proprement par fichier, seule la re-création (unpin/repin)
//!     répare ;
//!   - rafraîchissement shell après toute mutation : `ie4uinit.exe
//!     -show` (cache d'icônes) + `SHChangeNotify` (ASSOCCHANGED global,
//!     UPDATEIMAGE par .lnk modifié).
//! L'état est publié dans `pinfix-state.json` (base client) — lu par la
//! commande `pinfix_status` qui alimente la ligne « Icône épinglée »
//! des Réglages, et `pinfix_repair` qui tente un unpin/repin complet
//! via les verbes `taskbarunpin`/`taskbarpin` du shell (best-effort :
//! Windows 11 peut refuser le verbe — l'UI affiche alors la marche à
//! suivre manuelle).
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

#![cfg(target_os = "windows")]

use serde_json::{json, Value};
use std::path::PathBuf;

/// Fichier d'état lu par `pinfix_status` (commande Tauri) — dans la
/// racine client (~/.agentcontrol), à côté de connections.json.
fn state_path() -> PathBuf {
    client_core::config_path()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("pinfix-state.json")
}

/// État publié par la dernière passe pinfix (démarrage ou réparation
/// manuelle). `None` = jamais exécuté / illisible.
pub fn status() -> Option<Value> {
    let text = std::fs::read_to_string(state_path()).ok()?;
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

/// Quote une valeur pour une chaîne littérale PowerShell ('...' avec ''
/// pour échapper une quote).
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Exécute un script pinfix : écriture du .ps1 (BOM UTF-8 — PS 5.1 lit
/// l'ANSI sans), spawn `powershell -File` en CREATE_NO_WINDOW, chaque
/// ligne de sortie journalisée `pinfix:` dans client.log. Les lignes
/// `pinfix-state …` / `pinfix-tomb …` / `pinfix-repair …` sont relevées
/// pour produire le JSON d'état persisté dans pinfix-state.json.
fn run_script(script: &str, aumid: &str, kind: &str) -> Result<Value, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let script = assemble(script)
        .replace("__EXE_PATH__", &ps_quote(&exe.to_string_lossy()))
        .replace("__AUMID__", &ps_quote(aumid));
    // -File plutôt que -Command : pas de quoting à doubler, et le script
    // peut être relu dans %TEMP% pour debug si besoin.
    let ps1 = std::env::temp_dir().join(format!(
        "agentcontrol-pinfix-{}-{kind}.ps1",
        std::process::id()
    ));
    // BOM UTF-8 : Windows PowerShell 5.1 lit un .ps1 sans BOM en ANSI —
    // un chemin utilisateur accentué (ex. LOCALAPPDATA d'un compte
    // « René ») serait corrompu. Le script lui-même reste ASCII.
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend_from_slice(script.as_bytes());
    std::fs::write(&ps1, &bytes).map_err(|e| format!("write {ps1:?}: {e}"))?;
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ])
    .arg(&ps1);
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
/// `attention` = pin tombstoné, erreur de passe, ou erreur globale —
/// l'UI propose alors la réparation guidée. Un simple « fixed » du run
/// courant ne l'est pas : le refresh shell a suivi.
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
    if let Some(r) = repair {
        st["repair"] = r;
    }
    let err = st["err"].as_u64().unwrap_or(0);
    st["attention"] = json!(err > 0 || !tombs.is_empty() || error.is_some());
    if let Some(e) = error {
        st["error"] = json!(e);
    }
    if let Some(dir) = client_core::config_path().parent() {
        let _ = std::fs::write(
            dir.join("pinfix-state.json"),
            serde_json::to_string(&st).unwrap_or_else(|_| "{}".into()),
        );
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
/// SHChangeNotify/ie4uinit (refresh). Injecté tel quel dans Add-Type.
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

/// En-tête PowerShell commun : params, chemins, helpers de scan et de
/// notification shell. `__EXE_PATH__` / `__AUMID__` substitués en Rust.
const PS_HEAD: &str = r##"
$ErrorActionPreference = 'SilentlyContinue'
$ExePath = __EXE_PATH__
$Aumid   = __AUMID__
$ExeName = [IO.Path]::GetFileName($ExePath)
$TaskBarDir = Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar'
$TombDir    = Join-Path $TaskBarDir 'Tombstones'
$StartPrograms = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::StartMenu)) 'Programs'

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
            # Le scan récursif de TaskBar descend dans Tombstones —
            # ces .lnk sont classés 'tombstone' par leur propre passe,
            # pas 'taskbar' : sinon un pin mort serait réparé comme
            # vivant et compté deux fois. (if plutôt que return : dans
            # un ForEach-Object, return quitterait la fonction.)
            if (-not $name.StartsWith($TombDir)) {
            try {
                $script:scanned++
                $lnk = $ws.CreateShortcut($name)
                $target = $lnk.TargetPath
                if ($target -and
                    (($target -ieq $ExePath) -or
                     ([IO.Path]::GetFileName($target) -ieq $ExeName))) {
                    $found.Add([pscustomobject]@{ Path = $name; Kind = $kind })
                }
            } catch { Write-Output ("pinfix-err scan " + $name + " -> " + $_.Exception.Message) }
            }
        }
    return $found
}

# Icône d'un .lnk épinglé : forcée sur notre exe (index 0) quand
# IconLocation diffère — un pin dont l'icône pointait un chemin disparu
# (ancienne install, %TEMP%, version précédente) affiche sinon le glyphe
# générique ou une icône périmée même après update de l'exe.
function Fix-IconLocation([string]$lnkPath) {
    try {
        $lnk = $ws.CreateShortcut($lnkPath)
        $want = "$ExePath,0"
        if ($lnk.IconLocation -ne $want) {
            $lnk.IconLocation = $want
            $lnk.Save()
            return 'fixed'
        }
        return 'ok'
    } catch { return 'err' }
}

# Rafraîchit le cache d'icônes shell après mutation — sans lui,
# l'explorateur continue d'afficher l'ancienne image.
function Refresh-Shell([string[]]$changed) {
    try { Start-Process -FilePath 'ie4uinit.exe' -ArgumentList '-show' -WindowStyle Hidden } catch {}
    try { [LnkAumid]::NotifyAssocChanged() } catch {}
    foreach ($p in $changed) {
        try { [LnkAumid]::NotifyUpdateImage($p) } catch {}
    }
}
"##;

/// Script de démarrage : scan + AUMID + IconLocation + refresh + état.
const SCRIPT: &str = r##"
__PS_HEAD__

$candidates = New-Object System.Collections.Generic.List[object]
foreach ($d in @($TaskBarDir, $TombDir,
                 ([Environment]::GetFolderPath([Environment+SpecialFolder]::Desktop)),
                 (Join-Path $env:PUBLIC 'Desktop'),
                 $StartPrograms)) {
    $kind = if ($d -eq $TombDir) { 'tombstone' } elseif ($d -eq $TaskBarDir) { 'taskbar' } else { 'other' }
    foreach ($f in (Find-Ours $d $kind)) { $candidates.Add($f) }
}

$taskbar  = @($candidates | Where-Object { $_.Kind -eq 'taskbar' })
$tombstones = @($candidates | Where-Object { $_.Kind -eq 'tombstone' })
$others   = @($candidates | Where-Object { $_.Kind -eq 'other' })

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
    # après) survivrait mal à l'inverse.
    if ($c.Kind -eq 'taskbar') {
        $ir = Fix-IconLocation $p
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
# par l'explorateur — #392). Coût : ie4uinit + SHChangeNotify à chaque
# démarrage, invisible pour l'utilisateur.
if ($taskbar.Count -gt 0 -or $changed.Count -gt 0) { Refresh-Shell $changed }

Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + $candidates.Count +
              " taskbar=" + $taskbar.Count + " tomb=" + $tombstones.Count +
              " ok=" + $ok + " fixed=" + $fixed + " iconfix=" + $iconfix +
              " err=" + $err)
"##;

/// Script de réparation guidée : après avoir re-posée AUMID +
/// IconLocation, dépose le pin existant (taskbarunpin) puis le recrée
/// depuis le meilleur raccourci source (menu Démarrer > bureau > le
/// .lnk épinglé réparé) via taskbarpin — les verbes passent par
/// l'explorateur, donc le pin recréé a la position « fin de barre »
/// (Windows ne expose pas la position otherwise) et l'icône fraîche.
/// Le résultat est vérifié par re-scan du dossier TaskBar.
const REPAIR_SCRIPT: &str = r##"
__PS_HEAD__

$pinned = @(Find-Ours $TaskBarDir 'taskbar')
$tombstones = @(Find-Ours $TombDir 'tombstone')
foreach ($t in $tombstones) { Write-Output ("pinfix-tomb " + (Split-Path $t.Path -Leaf)) }

if ($pinned.Count -eq 0) {
    Write-Output ("pinfix-repair result=none detail=no_pin")
    Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + $tombstones.Count +
                  " taskbar=0 tomb=" + $tombstones.Count + " ok=0 fixed=0 iconfix=0 err=0")
    exit 0
}

Add-Type -TypeDefinition @'
__HELPER_CS__
'@
if (-not ('LnkAumid' -as [type])) {
    Write-Output 'pinfix-repair result=fail detail=addtype'
    exit 1
}

# 1) Remettre le .lnk épinglé en état propre AVANT de le déposer :
#    s'il servait de source de repin (dernier recours), il doit porter
#    AUMID + la bonne icône.
$changed = New-Object System.Collections.Generic.List[string]
$ok = 0; $fixed = 0; $iconfix = 0; $err = 0
foreach ($c in $pinned) {
    $p = $c.Path
    # IconLocation avant Ensure : WScript.Shell.Save() peut perdre le
    # property store — voir la passe de démarrage.
    $ir = Fix-IconLocation $p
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
#    Démarrer (installateur, AUMID déjà posé) > bureau utilisateur >
#    bureau public > le .lnk épinglé réparé.
$source = $null
foreach ($d in @($StartPrograms,
                 ([Environment]::GetFolderPath([Environment+SpecialFolder]::Desktop)),
                 (Join-Path $env:PUBLIC 'Desktop'))) {
    $hits = @(Find-Ours $d 'other')
    if ($hits.Count -gt 0) { $source = $hits[0].Path; break }
}
if (-not $source) { $source = $pinned[0].Path }

# 3) Déposer puis repiner via les verbes shell. taskbarunpin/
#    taskbarpin sont des verbes de shell sur *.lnk — ils restent
#    exposés par l'explorateur même si le menu contextuel « épingler »
#    a été retiré de l'UI ; certaines builds Windows 11 récentes les
#    refusent → on le détecte par le re-scan final.
$shell = New-Object -ComObject Shell.Application
$unpinErr = $false
foreach ($c in $pinned) {
    try {
        $item = $shell.Namespace([IO.Path]::GetDirectoryName($c.Path)).ParseName([IO.Path]::GetFileName($c.Path))
        if ($item) { $item.InvokeVerb('taskbarunpin') }
    } catch { $unpinErr = $true; Write-Output ("pinfix-err unpin " + $c.Path + " -> " + $_.Exception.Message) }
}
Start-Sleep -Milliseconds 800
$pinErr = $false
try {
    $item = $shell.Namespace([IO.Path]::GetDirectoryName($source)).ParseName([IO.Path]::GetFileName($source))
    if ($item) { $item.InvokeVerb('taskbarpin') } else { $pinErr = $true }
} catch { $pinErr = $true; Write-Output ("pinfix-err pin " + $source + " -> " + $_.Exception.Message) }
Start-Sleep -Seconds 2

# 4) Vérification : un .lnk à nous doit être de retour dans TaskBar.
$after = @(Find-Ours $TaskBarDir 'taskbar')
$result = if ($after.Count -gt 0) { 'ok' } elseif ($pinErr) { 'fail' } else { 'partial' }
$detail = "source=" + (Split-Path $source -Leaf) + " unpin_err=" + $unpinErr + " pin_err=" + $pinErr + " repinned=" + $after.Count
Write-Output ("pinfix-repair result=" + $result + " " + $detail)

Refresh-Shell $changed
Write-Output ("pinfix-state scanned=" + $scanned + " ours=" + ($pinned.Count + $after.Count) +
              " taskbar=" + $after.Count + " tomb=" + $tombstones.Count +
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
        }
        let fix = assemble(SCRIPT);
        // Les placeholders __EXE_PATH__/__AUMID__ restent dans le
        // script assemblé — run_script les substitue à l'exécution.
        assert!(fix.contains("__EXE_PATH__"));
        assert!(fix.contains("__AUMID__"));
        let repair = assemble(REPAIR_SCRIPT);
        assert!(repair.contains("taskbarunpin"));
        assert!(repair.contains("taskbarpin"));
    }

    #[test]
    fn ps_quote_escapes_single_quotes() {
        assert_eq!(ps_quote("l’école"), "'l''école'");
        assert_eq!(ps_quote("simple"), "'simple'");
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
