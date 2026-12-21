//! Catalogue complet des modèles d'un profil agent : exécute la commande
//! `catalogue_cmd` de `[agents.*]` (ex. "devin models list") avec cache
//! TTL — la liste des variantes que l'agent n'annonce pas en ACP.
//! Provider sans `catalogue_cmd` → liste vide (comportement inchangé).

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Une entrée catalogue : uid persisté côté provider + nom affiché.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogEntry {
    pub value: String,
    pub label: String,
}

pub type CatalogList = Vec<CatalogEntry>;

const TTL: Duration = Duration::from_secs(3600);
/// Échec ou catalogue vide : retenté vite (60 s) sans marteler le
/// provider à chaque set_model — une sonde cassée ne doit pas faire
/// patienter chaque changement de modèle jusqu'au timeout.
const FAIL_TTL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(25);

struct Entry {
    at: Instant,
    ok: bool,
    models: CatalogList,
}

/// Cache paresseux par profil — la sonde n'a lieu qu'à expiration.
/// Succès → TTL 1 h ; échec/vide → FAIL_TTL 60 s.
#[derive(Default)]
pub struct CatalogueCache {
    inner: Mutex<std::collections::HashMap<String, Entry>>,
}

impl CatalogueCache {
    /// Modèles du profil — vide si `cmd` est None, si la sonde échoue
    /// ou si la sortie ne contient aucune ligne modèle parsable.
    pub async fn get(&self, agent: &str, cmd: Option<&str>) -> CatalogList {
        if let Some(c) = self.cached(agent) {
            return c;
        }
        let Some(argv) = cmd.and_then(argv_of) else {
            return CatalogList::new();
        };
        let models = tokio::task::spawn_blocking(move || probe(&argv))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        // Le résultat (même vide = sonde en échec ou provider sans
        // catalogue) est mis en cache : ok=false → FAIL_TTL.
        let ok = !models.is_empty();
        self.inner.lock().unwrap().insert(
            agent.into(),
            Entry {
                at: Instant::now(),
                ok,
                models: models.clone(),
            },
        );
        models
    }

    fn cached(&self, agent: &str) -> Option<CatalogList> {
        let m = self.inner.lock().unwrap();
        m.get(agent)
            .filter(|e| e.at.elapsed() < if e.ok { TTL } else { FAIL_TTL })
            .map(|e| e.models.clone())
    }
}

/// Page bornée d'un `CatalogList` pour `model_catalog` (proto ≥
/// CLIENT_PROTO_COMPONENTS_LITE, #465) : fenêtre `offset`/`limit`
/// dans l'ordre du catalogue SONDÉ (stable tant que le cache vit) ET
/// budget octets — un catalogue large (1000+ modèles) dépassait le
/// cap de frame. `next_offset` = rang de la prochaine entrée, null =
/// fin. Même contrat que `costs::page_costs`.
pub fn page_catalog(
    list: &[CatalogEntry],
    offset: Option<u64>,
    limit: Option<u32>,
) -> serde_json::Value {
    /// Budget OCTETS d'une page — même marge que les pages sessions
    /// (~44 Kio, enveloppe incluse sous le cap de frame).
    const PAGE_BYTES: usize = 44 * 1024;
    const DEFAULT_LIMIT: u64 = 500;
    const MAX_LIMIT: u64 = 5000;
    let total = list.len() as u64;
    let start = offset.unwrap_or(0).min(total) as usize;
    let maxn = limit
        .map(|l| l as u64)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT);
    let mut models = Vec::new();
    let mut bytes = 0usize;
    let mut end = start;
    while end < list.len() && (end - start) < maxn as usize {
        let e = &list[end];
        // Mesure exacte de la forme sérialisée — l'échappement JSON
        // gonfle jusqu'à ~6× les chaînes à contrôles/guillemets
        // (#465 revue : len() brut laissait passer des frames > cap).
        let sz = crate::jsonutil::json_str_cost(&e.value)
            + crate::jsonutil::json_str_cost(&e.label)
            + 16;
        if end > start && bytes + sz > PAGE_BYTES {
            break;
        }
        if sz > PAGE_BYTES {
            // Entrée indivisible > budget : forme dégradée bornée —
            // value/label tronqués plutôt qu'une frame > cap (#465
            // revue). `value` tronqué ne matchera aucun modèle :
            // cas pathologique (un nom de modèle > ~40 Kio).
            let entry = serde_json::json!({
                "value": crate::jsonutil::json_budget_truncate(&e.value, PAGE_BYTES / 2),
                "label": crate::jsonutil::json_budget_truncate(&e.label, 4 * 1024),
            });
            bytes += serde_json::to_string(&entry)
                .map(|s| s.len())
                .unwrap_or(PAGE_BYTES);
            models.push(entry);
            end += 1;
            continue;
        }
        bytes += sz;
        models.push(serde_json::json!({ "value": e.value, "label": e.label }));
        end += 1;
    }
    let next = (end < list.len()).then_some(end as u64);
    serde_json::json!({
        "models": models,
        "next_offset": next,
        "total": total,
    })
}

/// `catalogue_cmd` est une ligne de commande simple (« devin models
/// list ») : split whitespace, pas de shell — la config est de
/// confiance mais rester argv-vec évite toute injection par valeur.
fn argv_of(cmd: &str) -> Option<Vec<String>> {
    let argv: Vec<String> = cmd.split_whitespace().map(String::from).collect();
    (!argv.is_empty()).then_some(argv)
}

/// Exécute la commande catalogue avec borne de temps ; stdout lu sur un
/// thread dédié (un catalogue plus gros que le buffer du pipe bloquerait
/// l'enfant). stdin null : jamais de session/création implicite.
fn probe(argv: &[String]) -> Option<CatalogList> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Groupe dédié + marqueur : un timeout ne doit pas laisser
    // d'orphelin (même classe de fuite que les adaptateurs, #546).
    crate::procgroup::isolate_std(&mut command);
    let (mk, mv) = crate::procgroup::marker();
    command.env(mk, mv);
    let mut child = command.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                crate::procgroup::kill_tree_std(&mut child);
                let _ = reader.join();
                return None;
            }
        }
    };
    // Leader sorti mais des descendants peuvent tenir le pipe
    // (reader.join() pendrait) et survivre dans le groupe isolé —
    // même purge qu'au timeout (#546).
    crate::procgroup::kill_tree_std(&mut child);
    let bytes = reader.join().unwrap_or_default();
    if !status.success() {
        return None;
    }
    Some(parse_catalog(&String::from_utf8_lossy(&bytes)))
}

/// Lignes « <uid>  <Nom>  [<détails>] » indentées (format `devin
/// models`) ; titres de famille, alias et mode d'emploi ne le sont
/// pas. Un uid = token [a-z0-9._-]+ en tête de ligne indentée.
fn parse_catalog(out: &str) -> CatalogList {
    let mut list = CatalogList::new();
    for line in out.lines() {
        if !line.starts_with(' ') && !line.starts_with('\t') {
            continue;
        }
        let t = line.trim();
        let mut it = t.split_whitespace();
        let Some(uid) = it.next() else { continue };
        if !uid
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        {
            continue;
        }
        // Nom affiché = reste avant le bracket de détails, sinon le
        // reste brut ; jamais vide (uid seul → label=uid).
        let rest = t[uid.len()..].trim();
        let label = rest
            .find('[')
            .map(|i| rest[..i].trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(if rest.is_empty() { uid } else { rest })
            .to_string();
        list.push(CatalogEntry {
            value: uid.to_string(),
            label,
        });
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_catalog_entries() {
        let out = r#"Available models (2 families)

SWE-2 (swe-2)
  aliases: swe
  swe-2-high          SWE-2 High  [262K context, Free]
  swe-2-flash-max     SWE-2 Flash Max  [262K context, $1 / 1M Input]

Pass a family slug to `--model`.
"#;
        let m = parse_catalog(out);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].value, "swe-2-high");
        assert_eq!(m[0].label, "SWE-2 High");
        assert_eq!(m[1].value, "swe-2-flash-max");
        assert_eq!(m[1].label, "SWE-2 Flash Max");
    }

    #[test]
    fn page_catalog_bornee_meme_pire_cas() {
        // 1000 entrées ordinaires : pages énumérées sans trou, chaque
        // page sous le cap.
        let list: Vec<CatalogEntry> = (0..1000)
            .map(|i| CatalogEntry {
                value: format!("model-{i}-{}", "v".repeat(30)),
                label: format!("Model {i} {}", "L".repeat(60)),
            })
            .collect();
        let mut seen = 0u64;
        let mut off = None;
        loop {
            let page = page_catalog(&list, off, Some(200));
            let s = serde_json::to_string(&page).unwrap();
            assert!(s.len() < proto::MAX_FRAME_BYTES, "page {} o", s.len());
            let n = page["models"].as_array().unwrap().len() as u64;
            assert!(n > 0);
            seen += n;
            off = page["next_offset"].as_u64();
            if off.is_none() {
                break;
            }
        }
        assert_eq!(seen, 1000);
    }

    #[test]
    fn page_catalog_entree_geante_et_echappee() {
        use serde_json::Value;
        // Revue #465 : une SEULE entrée > budget ne doit plus faire
        // sauter la frame — value/label sont tronqués (forme dégradée).
        let giant = vec![
            CatalogEntry {
                value: "g".repeat(200_000),
                label: "huge".into(),
            },
            CatalogEntry {
                value: "ok".into(),
                label: "fine".into(),
            },
        ];
        let page = page_catalog(&giant, None, None);
        let s = serde_json::to_string(&page).unwrap();
        assert!(s.len() < proto::MAX_FRAME_BYTES, "page {} o", s.len());
        let models = page["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert!(models[0]["value"].as_str().unwrap().ends_with('…'));
        assert_eq!(page["total"], 2);
        // Entrée massivement échappée : len() brut ≈ 40 o, forme
        // sérialisée ~240 Ko — la mesure json_str_cost la voit.
        let esc = vec![CatalogEntry {
            value: "e".repeat(40_000),
            label: "\\\"".repeat(30_000),
        }];
        let page = page_catalog(&esc, None, None);
        let s = serde_json::to_string(&page).unwrap();
        assert!(s.len() < proto::MAX_FRAME_BYTES, "page {} o", s.len());
        assert_eq!(page["next_offset"], Value::Null);
    }
}
