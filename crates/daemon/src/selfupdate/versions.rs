//! Rollback (#422) : cache local des N dernières versions du binaire
//! démon + retour arrière sans réseau. Voir `selfupdate.rs` pour le
//! flux d'update dont ce module partage le verrou `UPDATING`, la
//! garde `UpdateGuard` et le chemin de restart (`arm_restart` /
//! `deferred_exit`).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;

use super::{
    arm_restart, deferred_exit, probe_dir_writable, semver_cmp, stage_executable, valid_version,
    UpdateGuard, UPDATING,
};

/// Rollback (item #422) : chaque update conserve les N dernières
/// versions du binaire démon dans `<dir>/agentcontrol-versions/<ver>/`
/// — de quoi revenir en arrière sans réseau quand une release est
/// cassée. 3 suffisent pour le cas d'usage « la dernière RC est cassée,
/// je veux rc.(n-1) » ; le prune trie par semver, pas par date.
const VERSIONS_KEEP: usize = 3;
const VERSIONS_DIR: &str = "agentcontrol-versions";

/// Rollback vers un binaire mis en cache par les updates précédentes
/// (#422) : `version` vide = la plus récente version cachée
/// strictement inférieure à la courante ; version explicite = elle
/// doit figurer dans `agentcontrol-versions/` (sinon erreur listant le
/// cache — pour une release jamais vue localement, `update_daemon`
/// avec le tag explicite télécharge l'artefact publié). Zéro réseau.
/// Le binaire courant est ré-archivé avant le swap → le rollback est
/// lui-même réversible. Même issue que l'update : sortie supervisée
/// ou restarter détaché.
///
/// Portée : seul `agentcontrol-daemon` est restauré — `acctl`, les
/// adaptateurs `acp-*` et `ac-wait` restent à leur version la plus
/// récente (un démon ancien peut tourner avec des outils plus récents ;
/// le bootstrap au boot rattrape les absents mais ne downgrade pas).
pub fn rollback(version: &str, pre_exit: Option<std::sync::mpsc::Receiver<()>>) -> Result<Value> {
    if UPDATING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        bail!("update already in progress");
    }
    let _guard = UpdateGuard;

    let exe = std::env::current_exe().context("current_exe")?;
    if !exe.exists() {
        bail!("current binary already replaced — restart the daemon before a rollback");
    }
    let dir = exe
        .parent()
        .context("binary has no parent dir")?
        .to_path_buf();
    probe_dir_writable(&dir)
        .with_context(|| format!("binary not writable ({}) — system-managed?", exe.display()))?;

    let versions = cached_versions_in(&dir);
    let current = env!("CARGO_PKG_VERSION");
    let arg = version.trim().trim_start_matches('v');
    let target = if arg.is_empty() {
        versions
            .iter()
            .find(|v| semver_cmp(v, current) == std::cmp::Ordering::Less)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no cached older version (cache: {})",
                    if versions.is_empty() {
                        "empty".to_string()
                    } else {
                        versions.join(", ")
                    }
                )
            })?
    } else {
        if !valid_version(arg) {
            bail!("invalid target version (semver expected, e.g. \"0.5.0\")");
        }
        if !versions.iter().any(|v| v == arg) {
            bail!(
                "version {arg} not in the local cache ({}) — use update_daemon with its tag to fetch the published release",
                if versions.is_empty() {
                    "empty".to_string()
                } else {
                    versions.join(", ")
                }
            );
        }
        arg.to_string()
    };

    // La cible est stagée AVANT d'archiver le binaire courant :
    // `cache_binary` → `prune_versions` ne garde que VERSIONS_KEEP
    // versions — si la cible est la plus ancienne du cache plein et
    // que la version courante n'y figure pas encore (install ssh,
    // manuel), le prune la détruirait avant le swap (ENOENT).
    let src = dir
        .join(VERSIONS_DIR)
        .join(&target)
        .join("agentcontrol-daemon");
    let staged = stage_executable(&src, &dir, "agentcontrol-daemon")?;
    // Le binaire courant est ré-archivé AVANT d'être écrasé : le
    // rollback est réversible (on peut re-rollback vers l'avant).
    if let Err(e) = cache_binary(&dir, current, &exe) {
        tracing::warn!("self-update: version cache of current failed: {e:#}");
    }
    if let Err(e) =
        std::fs::rename(&staged, &exe).with_context(|| format!("replacing {}", exe.display()))
    {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    tracing::info!("self-update: rolled back to v{target} ({})", exe.display());
    let _ = prune_versions(&dir);
    // Même état « restart en attente » que l'update (#432) : le
    // binaire au chemin de l'exe est remplacé, le process tourne
    // encore l'ancien code.
    super::write_pending_restart(&dir, &target, current);

    let restart = arm_restart(&exe);
    let restarting = restart != "manual";
    if restarting {
        deferred_exit(pre_exit);
    }
    Ok(json!({
        "rolled_back": target,
        "path": exe.display().to_string(),
        "restarting": restarting,
        "restart": restart,
    }))
}

/// Versions de démon disponibles dans le cache local (triées semver
/// décroissante) — `daemon_status` les expose pour l'UI rollback.
/// `None`/vide = pas de cache (jamais updaté par cette version du
/// démon, ou dossier non listable).
pub fn cached_versions() -> Vec<String> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    let Some(dir) = exe.parent() else {
        return Vec::new();
    };
    cached_versions_in(dir)
}

pub(super) fn cached_versions_in(dir: &Path) -> Vec<String> {
    let mut vs: Vec<String> = std::fs::read_dir(dir.join(VERSIONS_DIR))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().join("agentcontrol-daemon").is_file())
                .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                .filter(|n| valid_version(n))
                .collect()
        })
        .unwrap_or_default();
    vs.sort_by(|a, b| semver_cmp(b, a));
    vs
}

/// Version du cache dont le binaire a la même taille que `bin`
/// (repli de `pending_restart` #432 quand le marqueur
/// `.ac-update-pending` est absent — update opérée par un démon
/// antérieur). Appariement par taille uniquement : collision
/// improbable entre builds distincts, et la version affichée est
/// indicative — le restart est le même quel que soit le label.
/// `None` si rien ne correspond (binaire hors cache : install manuelle).
pub(super) fn cached_version_for(dir: &Path, bin: &Path) -> Option<String> {
    let size = std::fs::metadata(bin).ok()?.len();
    let mut hits: Vec<String> = cached_versions_in(dir)
        .into_iter()
        .filter(|v| {
            std::fs::metadata(dir.join(VERSIONS_DIR).join(v).join("agentcontrol-daemon"))
                .map(|m| m.len() == size)
                .unwrap_or(false)
        })
        .collect();
    // Plusieurs versions de même taille : la plus récente est
    // l'hypothèse la plus probable (le cache garde les derniers swaps).
    hits.sort_by(|a, b| semver_cmp(b, a));
    hits.into_iter().next()
}

/// Archive `src` (binaire exécutable) sous
/// `<dir>/agentcontrol-versions/<ver>/agentcontrol-daemon` — copie +
/// chmod 0755, puis prune au-delà de VERSIONS_KEEP. Best effort de
/// l'appelant : toute erreur est remontée en Err à logger, jamais fatale.
pub(super) fn cache_binary(dir: &Path, ver: &str, src: &Path) -> Result<()> {
    if !valid_version(ver) {
        return Ok(());
    }
    let vdir = dir.join(VERSIONS_DIR).join(ver);
    std::fs::create_dir_all(&vdir)?;
    let dst = vdir.join("agentcontrol-daemon");
    // Écrasement assumé : une réinstall de la même version (tag
    // explicite) peut livrer un binaire différent (build de branche) —
    // le cache doit refléter le DERNIER binaire vu sous ce label.
    // Publication atomique : copie vers un temporaire + chmod + fsync,
    // PUIS rename — une copie interrompue (disque plein, kill) ne doit
    // jamais laisser un fichier tronqué listé par `cached_versions_in`
    // puis restauré par `rollback` comme s'il était valide. En cas
    // d'erreur l'ancienne entrée (le cas échéant) est préservée.
    let tmp = vdir.join(format!(".agentcontrol-daemon.tmp-{}", std::process::id()));
    let res = (|| -> Result<()> {
        std::fs::copy(src, &tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::File::open(&tmp)?.sync_data()?;
        std::fs::rename(&tmp, &dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res?;
    let _ = prune_versions(dir);
    Ok(())
}

/// Ne conserve que les VERSIONS_KEEP plus récentes versions cachées.
fn prune_versions(dir: &Path) -> Result<()> {
    let vroot = dir.join(VERSIONS_DIR);
    let mut vs = cached_versions_in(dir);
    for v in vs.split_off(VERSIONS_KEEP.min(vs.len())) {
        let _ = std::fs::remove_dir_all(vroot.join(v));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "ac-versions-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        (root, dir)
    }

    /// Cache rollback (#422) : cache_binary pose le binaire sous
    /// versions/<ver>/, cached_versions_in trie semver décroissant,
    /// prune garde les VERSIONS_KEEP plus récentes.
    #[test]
    fn version_cache_archive_et_prune() {
        let (root, dir) = fixture("cache");
        let src = root.join("src-daemon");
        std::fs::write(&src, b"bin").unwrap();

        for v in [
            "0.10.0-rc.18",
            "0.10.0-rc.19",
            "0.10.0-rc.20",
            "0.10.0-rc.21",
        ] {
            cache_binary(&dir, v, &src).unwrap();
        }
        // Version invalide ignorée silencieusement.
        cache_binary(&dir, "../evil", &src).unwrap();

        let vs = cached_versions_in(&dir);
        assert_eq!(
            vs,
            vec![
                "0.10.0-rc.21".to_string(),
                "0.10.0-rc.20".to_string(),
                "0.10.0-rc.19".to_string()
            ]
        );
        // rc.18 élagué au-delà de VERSIONS_KEEP.
        assert!(!dir.join(VERSIONS_DIR).join("0.10.0-rc.18").exists());
        assert!(dir
            .join(VERSIONS_DIR)
            .join("0.10.0-rc.21")
            .join("agentcontrol-daemon")
            .is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(
                    dir.join(VERSIONS_DIR)
                        .join("0.10.0-rc.21")
                        .join("agentcontrol-daemon")
                )
                .unwrap()
                .permissions()
                .mode()
                    & 0o777,
                0o755
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `cache_binary` réécrit une version existante : une réinstall du
    /// même tag avec un binaire différent doit rafraîchir le cache.
    #[test]
    fn version_cache_reecrit_version_existante() {
        let (root, dir) = fixture("cache2");
        let src = root.join("src-daemon");
        std::fs::write(&src, b"v1").unwrap();
        cache_binary(&dir, "0.10.0", &src).unwrap();
        std::fs::write(&src, b"v2").unwrap();
        cache_binary(&dir, "0.10.0", &src).unwrap();

        assert_eq!(
            std::fs::read(
                dir.join(VERSIONS_DIR)
                    .join("0.10.0")
                    .join("agentcontrol-daemon")
            )
            .unwrap(),
            b"v2"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Un archivage qui échoue (source absente, disque plein) ne doit
    /// publier aucune entrée : pas de fichier tronqué listé par
    /// `cached_versions_in`, pas de version visible pour `rollback`,
    /// et une éventuelle entrée précédente est préservée.
    #[test]
    fn version_cache_echec_ne_publie_rien() {
        let (root, dir) = fixture("cache-fail");
        let src = root.join("src-daemon");
        std::fs::write(&src, b"ok").unwrap();
        cache_binary(&dir, "0.10.0", &src).unwrap();

        // Réécriture sur source disparue → Err, entrée d'origine intacte.
        std::fs::remove_file(&src).unwrap();
        assert!(cache_binary(&dir, "0.10.0", &src).is_err());
        assert_eq!(
            std::fs::read(
                dir.join(VERSIONS_DIR)
                    .join("0.10.0")
                    .join("agentcontrol-daemon")
            )
            .unwrap(),
            b"ok"
        );
        // Nouvelle version en échec → absente du listing.
        assert!(cache_binary(&dir, "0.10.1", &src).is_err());
        assert!(!cached_versions_in(&dir).contains(&"0.10.1".to_string()));
        // Pas de temporaire orphelin.
        assert!(!dir
            .join(VERSIONS_DIR)
            .join("0.10.1")
            .read_dir()
            .map(|mut rd| rd.any(|e| e.unwrap().file_name().to_string_lossy().contains(".tmp-")))
            .unwrap_or(false));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Repli de `pending_restart` (#432) : `cached_version_for`
    /// identifie la version du cache dont le binaire a la taille de
    /// `bin` — départage au plus récent en cas d'égalité.
    #[test]
    fn cached_version_for_appaire_par_taille() {
        let (root, dir) = fixture("match");
        let src = root.join("src-daemon");
        std::fs::write(&src, b"court").unwrap();
        cache_binary(&dir, "0.10.0-rc.20", &src).unwrap();
        std::fs::write(&src, b"beaucoup-plus-long").unwrap();
        cache_binary(&dir, "0.10.0-rc.21", &src).unwrap();

        // Binaire « sur disque » de la taille de rc.21 → rc.21.
        let disk = root.join("agentcontrol-daemon");
        std::fs::write(&disk, b"beaucoup-plus-long").unwrap();
        assert_eq!(
            cached_version_for(&dir, &disk).as_deref(),
            Some("0.10.0-rc.21")
        );
        // Taille inconnue → None.
        std::fs::write(&disk, b"x").unwrap();
        assert_eq!(cached_version_for(&dir, &disk), None);
        // Binaire absent → None.
        assert_eq!(cached_version_for(&dir, &root.join("nope")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rollback (#422) : la cible est stagée AVANT `cache_binary` de la
    /// version courante — sinon `prune_versions` détruirait la plus
    /// ancienne entrée d'un cache plein quand la version courante
    /// n'y figure pas encore (install ssh/manuel) et la cible est
    /// justement la plus ancienne.
    #[test]
    fn rollback_stage_survit_au_prune() {
        let (root, dir) = fixture("rollback-prune");
        let src = root.join("src-daemon");
        for (v, body) in [
            ("0.10.0-rc.18", &b"rc18"[..]),
            ("0.10.0-rc.19", &b"rc19"[..]),
            ("0.10.0-rc.20", &b"rc20"[..]),
        ] {
            std::fs::write(&src, body).unwrap();
            cache_binary(&dir, v, &src).unwrap();
        }
        // Cible = plus ancienne du cache, archivée comme « binaire ».
        let target_src = dir
            .join(VERSIONS_DIR)
            .join("0.10.0-rc.18")
            .join("agentcontrol-daemon");
        let staged = stage_executable(&target_src, &dir, "agentcontrol-daemon").unwrap();
        // La version courante (rc.21, installée hors self-update) est
        // archivée → cache plein {rc.18..rc.20} + rc.21 → rc.18 élagué.
        std::fs::write(&src, b"rc21").unwrap();
        cache_binary(&dir, "0.10.0-rc.21", &src).unwrap();
        assert!(!dir.join(VERSIONS_DIR).join("0.10.0-rc.18").exists());
        // Le staged a survécu : le swap peut procéder sans réseau.
        assert_eq!(std::fs::read(&staged).unwrap(), b"rc18");
        let _ = std::fs::remove_file(&staged);
        let _ = std::fs::remove_dir_all(&root);
    }
}
