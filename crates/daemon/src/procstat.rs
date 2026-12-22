//! `daemon_status` — rss_mb / daemon_cpu du process démon sans le
//! scan complet de `/proc` que sysinfo effectue même avec
//! `ProcessesToUpdate::Some` (il liste et recurse dans `task/` de
//! chaque pid avant de filtrer — ~25 ms sur un hôte à ~300 pids,
//! cf. perf-analysis C6). Sous Linux on lit directement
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

/// `/proc/self/stat` → utime + stime (champs 14-15, jiffies). Le nom
/// du process entre parenthèses peut contenir espaces et `)` : on
/// coupe après la DERNIÈRE `)`, puis l'index 0 est le champ 3
/// (state) → utime = index 11, stime = index 12.
fn proc_jiffies() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// `/proc/stat` ligne agrégée `cpu ` → total des jiffies user..steal
/// (champs 1-8 ; guest/guest_nice sont déjà inclus dans user/nice —
/// même somme que `CpuValues::total_time` de sysinfo).
fn global_jiffies() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let mut sum = 0u64;
    for (i, tok) in line.split_whitespace().skip(1).enumerate() {
        if i >= 8 {
            break;
        }
        sum += tok.parse::<u64>().ok()?;
    }
    Some(sum)
}

/// CPU % du process entre deux appels, même formule que sysinfo
/// (`compute_cpu_usage` + `update_procs_cpu`) : Δjiffies proc /
/// (Δjiffies cpu global / nb_cpus) × 100, plafonné à nb_cpus × 100,
/// arrondi à 1 décimale comme `daemon_cpu` l'expose déjà.
fn cpu_pct() -> Option<f64> {
    let proc = proc_jiffies()?;
    let global = global_jiffies()?;
    let ncpu = std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1);
    // Même tolérance au mutex empoisonné que host_sys dans misc.rs.
    let mut baseline = CPU_BASELINE.lock().unwrap_or_else(|e| e.into_inner());
    let pct = match *baseline {
        Some((p0, g0)) => {
            let dp = proc.saturating_sub(p0);
            let dg = global.saturating_sub(g0);
            if dg == 0 {
                0.0
            } else {
                (dp as f64 / (dg as f64 / ncpu as f64) * 100.0).min(ncpu as f64 * 100.0)
            }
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
        let ncpu = std::thread::available_parallelism().unwrap().get() as f64;
        assert!((0.0..=ncpu * 100.0).contains(&cpu));
    }

    #[test]
    fn stat_parsing_handles_parenthesized_comm() {
        // comm peut contenir espaces et ')'.
        let stat = "1234 (weird ) name) S 1 2 3 4 5 6 7 8 9 10 100 50 0 0";
        let rest = stat.rsplit_once(')').unwrap().1;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        assert_eq!(fields[11], "100"); // utime (champ 14)
        assert_eq!(fields[12], "50"); // stime (champ 15)
    }
}
