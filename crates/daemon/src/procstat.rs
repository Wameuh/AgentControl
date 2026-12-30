//! `daemon_status` — rss_mb / daemon_cpu du process démon sans le
//! scan complet de `/proc` que sysinfo effectue même avec
//! `ProcessesToUpdate::Some` (il liste et recurse dans `task/` de
//! chaque pid avant de filtrer — ~25 ms sur un hôte à ~300 pids,
//! cf. docs/internal/perf-analysis.md C6). Sous Linux on lit directement
//! `/proc/self/stat` + `/proc/self/status` ; l'appelant retombe sur
//! sysinfo si un fichier est illisible.

use std::sync::Mutex;

/// (jiffies proc, jiffies cpu agrégé) de l'appel précédent — base du
/// delta CPU entre deux `daemon_status` (~10 s côté client).
static CPU_BASELINE: Mutex<Option<(u64, u64)>> = Mutex::new(None);

/// `(rss_mb, daemon_cpu%)` du process courant, `None` si `/proc`
/// est illisible. `daemon_cpu` vaut 0 au premier appel (pas de
/// référence) — même convention que sysinfo.
pub fn self_stats() -> Option<(u64, f64)> {
    Some((rss_mb()?, cpu_pct()?))
}

/// VmRSS de `/proc/self/status` (kB) → Mo, entier comme
/// `Process::memory() / 1_048_576` côté sysinfo.
fn rss_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line
        .trim_start_matches("VmRSS:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kb / 1024)
}

/// Parse du contenu de `/proc/<pid>/stat` → (pgrp, utime + stime en
/// jiffies). Le nom du process entre parenthèses peut contenir espaces
/// et `)` : on coupe après la DERNIÈRE `)`, puis l'index 0 est le
/// champ 3 (state) → pgrp = index 2, utime = index 11, stime = index 12.
fn parse_stat_jiffies_pgrp(stat: &str) -> Option<(i64, u64)> {
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let pgrp: i64 = fields.get(2)?.parse().ok()?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((pgrp, utime + stime))
}

/// Parse de `/proc/self/stat` → utime + stime (champs 14-15, jiffies).
fn parse_stat_jiffies(stat: &str) -> Option<u64> {
    parse_stat_jiffies_pgrp(stat).map(|(_, j)| j)
}

fn proc_jiffies() -> Option<u64> {
    parse_stat_jiffies(&std::fs::read_to_string("/proc/self/stat").ok()?)
}

/// Jiffies CPU cumulées de TOUS les process du groupe `pgid` — le
/// signal de vie « muet mais qui calcule » du handshake session/load
/// (#575) : un agent qui parse un gros journal natif sans émettre de
/// ligne ACP reste vivant si son arbre (wrapper + natif) consomme du
/// CPU. `None` hors Linux/proc lisible ou groupe vide — l'appelant
/// retombe alors sur les seules lignes émises. Scan `/proc/*/stat`
/// réservé à la fenêtre de load (quelques lectures/seconde max), pas
/// au chemin chaud `daemon_status`.
#[cfg(target_os = "linux")]
pub fn group_jiffies(pgid: u32) -> Option<u64> {
    let want = pgid as i64;
    let mut total = 0u64;
    let mut found = false;
    for e in std::fs::read_dir("/proc").ok()? {
        let Ok(e) = e else { continue };
        if !e
            .file_name()
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        if let Some((g, j)) = parse_stat_jiffies_pgrp(&stat) {
            if g == want {
                total += j;
                found = true;
            }
        }
    }
    found.then_some(total)
}

#[cfg(not(target_os = "linux"))]
pub fn group_jiffies(_pgid: u32) -> Option<u64> {
    None
}

/// Parse de `/proc/stat` → (total jiffies user..steal de la ligne
/// agrégée `cpu `, nombre de lignes `cpuN`). Les champs guest /
/// guest_nice sont déjà comptés dans user/nice — même somme que
/// `CpuValues::total_time` de sysinfo. Le nombre de CPU vient des
/// lignes `cpuN` du même fichier, comme `CpusWrapper::len` de
/// sysinfo : `available_parallelism` serait faux en conteneur avec
/// cpuset/cgroup restreint (dénominateur trop petit → cpu % quasis
/// nul exactement là où le daemon est contraint).
fn parse_global_stat(stat: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut ncpu = 0u64;
    for line in stat.lines() {
        if line.starts_with("cpu ") {
            let mut sum = 0u64;
            for (i, tok) in line.split_whitespace().skip(1).enumerate() {
                if i >= 8 {
                    break;
                }
                sum += tok.parse::<u64>().ok()?;
            }
            total = Some(sum);
        } else if line
            .strip_prefix("cpu")
            .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
        {
            ncpu += 1;
        }
    }
    Some((total?, ncpu.max(1)))
}

fn global_stats() -> Option<(u64, u64)> {
    parse_global_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// Formule sysinfo (`compute_cpu_usage` + `update_procs_cpu`) :
/// Δjiffies proc / (Δjiffies cpu global / nb_cpus) × 100, plafonné
/// à nb_cpus × 100 — 100 % = un cœur saturé.
fn cpu_pct_from_delta(dp: u64, dg: u64, ncpu: u64) -> f64 {
    if dg == 0 {
        return 0.0;
    }
    (dp as f64 / (dg as f64 / ncpu as f64) * 100.0).min(ncpu as f64 * 100.0)
}

/// CPU % du process entre deux appels, arrondi à 1 décimale comme
/// `daemon_cpu` l'expose déjà.
fn cpu_pct() -> Option<f64> {
    let proc = proc_jiffies()?;
    let (global, ncpu) = global_stats()?;
    // Même tolérance au mutex empoisonné que host_sys dans misc.rs.
    let mut baseline = CPU_BASELINE.lock().unwrap_or_else(|e| e.into_inner());
    let pct = match *baseline {
        Some((p0, g0)) => {
            cpu_pct_from_delta(proc.saturating_sub(p0), global.saturating_sub(g0), ncpu)
        }
        None => 0.0,
    };
    *baseline = Some((proc, global));
    Some((pct * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_stats_is_available_on_linux() {
        let (rss_mb, cpu) = self_stats().expect("/proc must be readable on Linux");
        assert!(rss_mb > 0);
        assert!(cpu.is_finite() && cpu >= 0.0);
    }

    #[test]
    fn stat_parsing_handles_parenthesized_comm() {
        // comm peut contenir espaces et ')'.
        let stat = "1234 (weird ) name) S 1 2 3 4 5 6 7 8 9 10 100 50 0 0";
        assert_eq!(parse_stat_jiffies(stat), Some(150));
        assert_eq!(parse_stat_jiffies_pgrp(stat), Some((2, 150)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_jiffies_finds_own_process_group() {
        // Le groupe du process de test (pgid propre ou celui du
        // harnais) doit être visible dans /proc — preuve que le scan
        // somme bien les membres du pgid demandé.
        let pgid = unsafe { libc::getpgid(0) };
        assert!(pgid > 0);
        let j = group_jiffies(pgid as u32).expect("process group must be visible in /proc");
        assert!(j > 0);
        assert_eq!(group_jiffies(u32::MAX), None);
    }

    #[test]
    fn global_stat_sums_first_8_fields_and_counts_cpus() {
        let stat = "cpu  10 20 30 40 50 60 70 80 90 100\n\
                    cpu0 1 2 3 4 5 6 7 8 9 10\n\
                    cpu1 1 2 3 4 5 6 7 8 9 10\n\
                    cpu2 1 2 3 4 5 6 7 8 9 10\n";
        // user..steal = 10+20+30+40+50+60+70+80 (guest/guest_nice exclus)
        assert_eq!(parse_global_stat(stat), Some((360, 3)));
    }

    #[test]
    fn cpu_pct_matches_sysinfo_formula() {
        // Dénominateur = jiffies cpu globaux / nb de lignes cpuN —
        // pas le cpuset : hôte 64 cpu, 2 cores du process saturés
        // pendant que le reste idle → ~200 %, pas ~6 %.
        assert_eq!(cpu_pct_from_delta(200, 6400, 64), 200.0);
        // Une seule des 4 lignes cpuN saturée → 100 %.
        assert_eq!(cpu_pct_from_delta(100, 400, 4), 100.0);
        // Plafond nb_cpus × 100.
        assert_eq!(cpu_pct_from_delta(1000, 100, 4), 400.0);
        // Pas de temps écoulé → 0.
        assert_eq!(cpu_pct_from_delta(50, 0, 4), 0.0);
    }
}
