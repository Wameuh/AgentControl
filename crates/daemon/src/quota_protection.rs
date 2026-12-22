//! Protection quota Devin par session — logique pure du toggle UI
//! (#544) au-dessus du composant `devin-quota-autopilot`.
//!
//! Le composant (process managé, script Python stdlib dans
//! `components/devin-quota-autopilot/`) conserve l'état des chaînes
//! dans `~/.config/devin-quota-autopilot/config.json` et le RELIT à
//! chaque tick : une écriture directe du démon est prise en compte au
//! prochain poll, sans restart — même garantie que la CLI
//! `chain set/rm` (save atomique `.part`+rename, 0600).
//!
//! Les chaînes pilotées par cet RPC portent `"managed_by": "ui"` dans
//! leur enregistrement : une chaîne configurée à la main (panneau
//! composants, CLI) n'a pas ce marqueur et n'est JAMAIS écrasée ni
//! retirée par le toggle — `Set` sur une chaîne étrangère est refusé.
//!
//! `action = "stop"` exige un script autopilot ≥ 0.2.0 (le `--action
//! stop` + `session_notice`/`sleep_session cancel_waiters` de #534/#597)
//! ET un démon ≥ ce change (les RPC sont additifs — un démon qui
//! répond `quota_protection` connaît par construction `session_notice`).
//! La version du script est sondée par `<cli> --version` (ajouté en
//! 0.2.0) avec un cache court — un script trop vieux ou sans sonde →
//! stop indisponible, honnêtement remonté au client.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use proto::ComponentSpec;
use serde_json::{json, Value};

/// Nom du composant managé — clé components.toml / RPC.
pub(crate) const COMPONENT_NAME: &str = "devin-quota-autopilot";
/// Marqueur `managed_by` des chaînes posées par le toggle UI —
/// distingue la chaîne pilotée des chaînes manuelles (panneau
/// composants / CLI `chain set`).
pub(crate) const MANAGED_BY: &str = "ui";
/// Version script minimale pour `action = "stop"` — #534 a ajouté le
/// mode stop ; `--version` (requis par la sonde) arrive avec 0.2.0.
const MIN_STOP_VERSION: [u64; 3] = [0, 2, 0];
/// Modèle de repli par défaut du mode `fallback` — le « Free » du
/// catalogue devin (`swe-2-high`, même modèle que le défaut
/// orchestrateur). Toujours croisé avec les valeurs annoncées par la
/// session ET le cost-map « Free » : jamais de repli payant deviné.
const PREFERRED_FALLBACK: &str = "swe-2-high";
/// Seuil par défaut — identique à `threshold_pct` du script.
const DEFAULT_AT_PCT: f64 = 90.0;
/// TTL du cache de sonde `--version` du script.
const VERSION_CACHE_TTL: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Config file — miroir de quota_autopilot.py (default_config_path /
// load_config / save_config). Chemin résolu dans l'ordre du script :
// `--config` de la commande, QUOTA_AUTOPILOT_CONFIG (spec.env puis env
// héritée), XDG_CONFIG_HOME, HOME/.config — spec.env et cwd reflètent
// l'env réelle du process composant (spawn_child : envs(spec.env) sur
// l'héritage, current_dir = spec.cwd ou root des composants).
// ---------------------------------------------------------------------------

/// Chemin de la config autopilot pour une spec de composant —
/// miroir EXACT de `default_config_path()` + `args.config or …` du
/// script : `--config` explicite de la commande prime (relatif → cwd
/// du composant, même repli que `spawn_child`), puis
/// `QUOTA_AUTOPILOT_CONFIG`, `XDG_CONFIG_HOME`, `HOME/.config`. Les
/// variables sont lues dans `spec.env` d'abord (env du composant)
/// puis dans l'env héritée du démon — même ordre que le spawn.
pub(crate) fn config_path(spec: &ComponentSpec, comp_root: &Path) -> PathBuf {
    let env =
        |k: &str| -> Option<String> { spec.env.get(k).cloned().or_else(|| std::env::var(k).ok()) };
    // `--config <path>` / `--config=<path>` — argument global du
    // parser, placé avant le sous-commande « serve ».
    for (i, a) in spec.command.iter().enumerate() {
        let v = if a == "--config" {
            spec.command.get(i + 1).map(String::as_str)
        } else {
            a.strip_prefix("--config=")
        };
        if let Some(v) = v {
            let p = PathBuf::from(crate::components::catalog::expand_home_str(v));
            if p.is_absolute() {
                return p;
            }
            let cwd = spec
                .cwd
                .as_deref()
                .map(crate::components::catalog::expand_home_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| comp_root.to_path_buf());
            return cwd.join(p);
        }
    }
    if let Some(p) = env("QUOTA_AUTOPILOT_CONFIG") {
        return PathBuf::from(crate::components::catalog::expand_home_str(&p));
    }
    if let Some(x) = env("XDG_CONFIG_HOME") {
        return PathBuf::from(crate::components::catalog::expand_home_str(&x))
            .join("devin-quota-autopilot")
            .join("config.json");
    }
    if let Some(h) = env("HOME") {
        return PathBuf::from(crate::components::catalog::expand_home_str(&h))
            .join(".config")
            .join("devin-quota-autopilot")
            .join("config.json");
    }
    PathBuf::from(".config")
        .join("devin-quota-autopilot")
        .join("config.json")
}

/// Lit `config.json` — absent/invalide → `chains` vide (ne jamais
/// faire échouer la lecture d'état sur un fichier partiel ; un JSON
/// cassé est traité comme « pas de chaîne » plutôt qu'une erreur —
/// le prochain tick du composant reste maître de son fichier).
pub(crate) fn read_chains(path: &Path) -> HashMap<String, Value> {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(cfg) = serde_json::from_str::<Value>(&txt) else {
        return HashMap::new();
    };
    cfg.get("chains")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// Lit `threshold_pct` global (défaut 90) — utilisé quand la chaîne
/// n'a pas de `at_pct` propre.
pub(crate) fn read_threshold(path: &Path) -> f64 {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return DEFAULT_AT_PCT;
    };
    let Ok(cfg) = serde_json::from_str::<Value>(&txt) else {
        return DEFAULT_AT_PCT;
    };
    cfg.get("threshold_pct")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_AT_PCT)
}

/// Écriture atomique `.part` + rename, 0600 — miroir de
/// `save_config` du script (même dossier, même protocole).
pub(crate) fn write_chains(
    path: &Path,
    chains: &HashMap<String, Value>,
    threshold: Option<f64>,
) -> std::io::Result<()> {
    // Préserve les autres clés top-level (interval_sec, credentials,
    // api_base, state…) en repartant de la config existante.
    let mut cfg: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(t) = threshold {
        if let Some(o) = cfg.as_object_mut() {
            o.insert("threshold_pct".into(), json!(t));
        }
    }
    if !cfg.is_object() {
        cfg = json!({});
    }
    cfg["chains"] = json!(chains);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.part");
    std::fs::write(&tmp, serde_json::to_string_pretty(&cfg)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
}

// ---------------------------------------------------------------------------
// Chaîne de session — lecture de l'état pour le RPC.
// ---------------------------------------------------------------------------

/// Résumé d'une chaîne lue dans la config.
pub(crate) struct ChainInfo {
    /// Action configurée : "fallback" | "stop" ("" = héritée/ancienne).
    pub action: String,
    /// État machine : armed | fired | stopped | manual.
    pub state: String,
    /// `at_pct` effectif.
    pub at_pct: f64,
    /// `managed_by == "ui"` — posée par ce RPC (mutations autorisées).
    pub managed: bool,
    pub premium: String,
    pub fallback: Option<String>,
}

/// Extrait la chaîne d'une session depuis la map `chains`.
pub(crate) fn chain_info(chains: &HashMap<String, Value>, session: &str) -> Option<ChainInfo> {
    let c = chains.get(session)?;
    let action = c
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("fallback")
        .to_string();
    Some(ChainInfo {
        action,
        state: c
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("armed")
            .to_string(),
        at_pct: c
            .get("at_pct")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_AT_PCT),
        managed: c.get("managed_by").and_then(Value::as_str) == Some(MANAGED_BY),
        premium: c
            .get("premium")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        fallback: c.get("fallback").and_then(Value::as_str).map(String::from),
    })
}

/// Pose (ou remplace, si déjà `managed_by=ui`) la chaîne d'une session.
/// `premium` = modèle courant ; `fallback` requis seulement pour
/// action="fallback". Retourne la map `chains` complète mise à jour —
/// l'appelant l'écrit via `write_chains`.
pub(crate) fn upsert_chain(
    chains: &mut HashMap<String, Value>,
    session: &str,
    premium: &str,
    action: &str,
    fallback: Option<&str>,
    at_pct: f64,
) {
    chains.insert(
        session.to_string(),
        json!({
            "premium": premium,
            "fallback": fallback,
            "action": action,
            "at_pct": at_pct,
            "state": "armed",
            "since": now_unix_f(),
            "managed_by": MANAGED_BY,
        }),
    );
}

/// Retire la chaîne d'une session — retourne true si elle existait.
pub(crate) fn remove_chain(chains: &mut HashMap<String, Value>, session: &str) -> bool {
    chains.remove(session).is_some()
}

fn now_unix_f() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// Sonde `--version` du script — support de `action="stop"`.
// ---------------------------------------------------------------------------

/// Base argv du CLI autopilot dérivée de `spec.command` : la commande
/// `serve` se termine par le sous-commande « serve » — on la retire ;
/// `python3 /path/script.py serve` donne `[python3, /path/script.py]`,
/// `/path/bin serve` donne `[/path/bin]`, `devin-quota-autopilot serve`
/// donne `[devin-quota-autopilot]` (PATH du démon). None = spec sans
/// « serve » terminal → CLI sous un autre nommage, non gérable.
pub(crate) fn cli_base(command: &[String]) -> Option<Vec<String>> {
    let mut c = command.to_vec();
    if c.last().map(String::as_str) != Some("serve") {
        return None;
    }
    c.pop();
    if c.is_empty() {
        return None;
    }
    // Forme `python3 script.py` : l'exécutable est l'interpréteur, le
    // script est le 2e argument — les deux restent dans la base.
    Some(
        c.iter()
            .map(|a| crate::components::catalog::expand_home_str(a))
            .collect(),
    )
}

/// Cache de la sonde `--version` (clé = nom de composant, TTL 60 s).
static VERSION_CACHE: Mutex<Option<(String, Instant, Option<String>)>> = Mutex::new(None);

/// Invalide le cache de sonde `--version` — appelé par la recette
/// catalogue après une (ré)installation : le script sur disque a pu
/// changer, la version sondée doit être re-lue au prochain appel.
pub(crate) fn invalidate_version_cache() {
    if let Ok(mut g) = VERSION_CACHE.lock() {
        *g = None;
    }
}

/// Version sondée du script (`<cli> --version`), cache 60 s par nom de
/// composant — None = sonde impossible (ancien script sans --version,
/// binaire absent…).
pub(crate) async fn script_version(spec: &ComponentSpec) -> Option<String> {
    let key = spec.name.clone();
    {
        let g = VERSION_CACHE.lock().unwrap();
        if let Some((k, at, v)) = g.as_ref() {
            if *k == key && at.elapsed() < VERSION_CACHE_TTL {
                return v.clone();
            }
        }
    }
    let v = match cli_base(&spec.command) {
        Some(base) => {
            let mut argv = base;
            argv.push("--version".into());
            crate::components::catalog::run_version_probe(&argv).await
        }
        None => None,
    };
    *VERSION_CACHE.lock().unwrap() = Some((key, Instant::now(), v.clone()));
    v
}

/// `action = "stop"` disponible ? — script ≥ MIN_STOP_VERSION (comparaison
/// sémantique par composantes numériques, padding à 0). Une version
/// indéchiffrable/absente → false (honnêteté : ne jamais promettre un
/// arrêt que le composant ne sait pas faire).
pub(crate) fn stop_supported(version: Option<&str>) -> bool {
    let Some(v) = version else { return false };
    let Some(nums) = crate::components::version::nums(v) else {
        return false;
    };
    let n = nums.len().max(MIN_STOP_VERSION.len());
    for i in 0..n {
        let a = nums.get(i).copied().unwrap_or(0);
        let b = MIN_STOP_VERSION.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    true
}

/// Modèle de repli pour `action="fallback"` : première valeur « Free »
/// du cost-map devin présente dans les valeurs connues de la session
/// (options ACP ∪ available_models). `swe-2-high` est préféré quand
/// disponible — tri déterministe sinon. None = aucun repli gratuit
/// vérifiable → le mode fallback est indisponible (honnêteté : pas de
/// bascule vers un modèle payant deviné).
pub(crate) fn pick_fallback(
    known_values: &[(String, String)],
    costs: &HashMap<String, crate::costs::ModelCost>,
) -> Option<String> {
    let mut free: Vec<&String> = costs
        .iter()
        .filter(|(_, c)| c.label == "Free")
        .map(|(k, _)| k)
        .filter(|k| known_values.iter().any(|(v, _)| v == *k))
        .collect();
    free.sort();
    if let Some(pos) = free.iter().position(|k| k.as_str() == PREFERRED_FALLBACK) {
        return Some(free.remove(pos).clone());
    }
    free.first().map(|k| (*k).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chains_json() -> HashMap<String, Value> {
        serde_json::from_value(json!({
            "s-1": {"premium":"a","fallback":"b","action":"stop","at_pct":90,
                    "state":"armed","since":1.0,"managed_by":"ui"},
            "s-2": {"premium":"a","fallback":"b","state":"fired","since":1.0}
        }))
        .unwrap()
    }

    #[test]
    fn chain_info_managed_flag() {
        let c = chains_json();
        let ui = chain_info(&c, "s-1").unwrap();
        assert!(ui.managed && ui.action == "stop" && ui.state == "armed");
        let manual = chain_info(&c, "s-2").unwrap();
        assert!(!manual.managed && manual.action == "fallback" && manual.state == "fired");
        assert!(chain_info(&c, "s-x").is_none());
    }

    #[test]
    fn upsert_puis_remove_ne_touche_que_sa_cle() {
        let mut c = chains_json();
        upsert_chain(&mut c, "s-1", "p", "fallback", Some("f"), 80.0);
        let ui = chain_info(&c, "s-1").unwrap();
        assert!(ui.managed && ui.action == "fallback" && ui.fallback.as_deref() == Some("f"));
        assert!(remove_chain(&mut c, "s-1"));
        assert!(chain_info(&c, "s-1").is_none());
        // s-2 (manuelle) intacte.
        assert!(chain_info(&c, "s-2").is_some());
    }

    fn spec_with(command: &[&str], env: &[(&str, &str)], cwd: Option<&str>) -> ComponentSpec {
        serde_json::from_value(json!({
            "name": "devin-quota-autopilot",
            "kind": "process",
            "command": command,
            "env": env.iter().cloned().collect::<HashMap<_, _>>(),
            "cwd": cwd,
        }))
        .unwrap()
    }

    #[test]
    fn config_path_priorite() {
        let root = Path::new("/comp-root");
        // QUOTA_AUTOPILOT_CONFIG (spec.env) — même clé que le script.
        let sp = spec_with(
            &["b", "serve"],
            &[("QUOTA_AUTOPILOT_CONFIG", "~/custom.json")],
            None,
        );
        let p = config_path(&sp, root);
        assert!(p.ends_with("custom.json"), "{p:?}");
        // `--config` explicite prime sur l'env — comme `args.config or …`.
        let sp2 = spec_with(
            &["b", "--config", "/tmp/cfg.json", "serve"],
            &[("QUOTA_AUTOPILOT_CONFIG", "~/custom.json")],
            None,
        );
        assert_eq!(config_path(&sp2, root), PathBuf::from("/tmp/cfg.json"));
        // `--config` relatif → cwd du composant (spec.cwd, sinon root).
        let sp3 = spec_with(&["b", "--config=rel/c.json", "serve"], &[], Some("/work"));
        assert_eq!(config_path(&sp3, root), PathBuf::from("/work/rel/c.json"));
        let sp4 = spec_with(&["b", "--config", "rel/c.json", "serve"], &[], None);
        assert_eq!(
            config_path(&sp4, root),
            PathBuf::from("/comp-root/rel/c.json")
        );
        // XDG_CONFIG_HOME de spec.env avant l'héritée.
        let sp5 = spec_with(&["b", "serve"], &[("XDG_CONFIG_HOME", "/xdg")], None);
        assert_eq!(
            config_path(&sp5, root),
            PathBuf::from("/xdg/devin-quota-autopilot/config.json")
        );
    }

    #[test]
    fn cli_base_formes() {
        assert_eq!(
            cli_base(&["~/.local/bin/devin-quota-autopilot".into(), "serve".into()]),
            Some(vec![format!(
                "{}/.local/bin/devin-quota-autopilot",
                std::env::var("HOME").unwrap_or_default()
            )])
        );
        assert_eq!(
            cli_base(&["python3".into(), "/x/y.py".into(), "serve".into()])
                .unwrap()
                .len(),
            2
        );
        assert!(cli_base(&["devin-quota-autopilot".into()]).is_none());
    }

    #[test]
    fn stop_supported_semver() {
        assert!(stop_supported(Some("devin-quota-autopilot 0.2.0")));
        assert!(stop_supported(Some("0.3.1")));
        assert!(stop_supported(Some("0.2.9")));
        assert!(!stop_supported(Some("0.1.9")));
        assert!(stop_supported(Some("0.2.0-rc"))); // nums [0,2,0] ≥ min
        assert!(stop_supported(Some("1.0")));
        assert!(!stop_supported(None));
        assert!(!stop_supported(Some("no version")));
    }

    #[test]
    fn pick_fallback_free_and_known() {
        let known = vec![
            ("claude-fable-5-2-high".into(), "Fable".into()),
            ("swe-2-high".into(), "SWE-2 High".into()),
            ("swe-2-medium".into(), "SWE-2 Medium".into()),
        ];
        let mut costs = HashMap::new();
        costs.insert(
            "swe-2-high".into(),
            crate::costs::ModelCost {
                label: "Free".into(),
                detail: "d".into(),
                name: String::new(),
                input_per_mtok: None,
                cached_input_per_mtok: None,
                output_per_mtok: None,
                free: true,
            },
        );
        costs.insert(
            "swe-2-medium".into(),
            crate::costs::ModelCost {
                label: "$1/$5".into(),
                detail: "d".into(),
                name: String::new(),
                input_per_mtok: None,
                cached_input_per_mtok: None,
                output_per_mtok: None,
                free: false,
            },
        );
        assert_eq!(pick_fallback(&known, &costs).as_deref(), Some("swe-2-high"));
        // swe-2-high absent des valeurs connues → swe-2-medium payant
        // exclu, aucun autre Free → None.
        let known2 = vec![("claude-fable-5-2-high".into(), "F".into())];
        assert_eq!(pick_fallback(&known2, &costs), None);
        // Tri déterministe sans preferred.
        let mut costs2 = HashMap::new();
        for k in ["aaa-free", "zzz-free"] {
            costs2.insert(
                k.into(),
                crate::costs::ModelCost {
                    label: "Free".into(),
                    detail: "d".into(),
                    name: String::new(),
                    input_per_mtok: None,
                    cached_input_per_mtok: None,
                    output_per_mtok: None,
                    free: true,
                },
            );
        }
        let known3: Vec<(String, String)> = ["aaa-free", "zzz-free"]
            .iter()
            .map(|k| (k.to_string(), k.to_string()))
            .collect();
        assert_eq!(pick_fallback(&known3, &costs2).as_deref(), Some("aaa-free"));
    }
}
