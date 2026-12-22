//! Coûts des modèles par profil agent : sonde la commande catalogue du
//! provider (`devin models`…) avec cache TTL, exposée via
//! `ReqKind::ModelCosts` pour les suffixes de prix des selects du client.
//! Provider sans source connue → map vide (le client n'affiche rien,
//! comportement inchangé).

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Prix d'un modèle : `label` compact pour le libellé d'option
/// (« Free », « $1/$5 »), `detail` = texte catalogue brut pour le
/// tooltip. `name` = nom humain du catalogue (« SWE-2.1 Max ») —
/// permet au client de mapper le nom affiché par `/session-stats`
/// vers l'UID. Les `*_per_mtok` sont les tarifs structurés USD/1M
/// tokens (None = classe absente du bracket ou modèle Free) — base
/// du calcul d'estimation de coût des stats de session (#556) ;
/// `free` distingue « gratuit au catalogue » d'un prix manquant.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelCost {
    pub label: String,
    pub detail: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_per_mtok: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_per_mtok: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_per_mtok: Option<f64>,
    pub free: bool,
}

pub type CostMap = HashMap<String, ModelCost>;

const TTL: Duration = Duration::from_secs(3600);
const PROBE_TIMEOUT: Duration = Duration::from_secs(25);

struct Entry {
    at: Instant,
    costs: CostMap,
}

/// Cache paresseux par profil agent — la sonde (process externe) n'a
/// lieu qu'à expiration, jamais à chaque rendu côté client. Les échecs
/// de sonde ne sont pas mis en cache : l'appel suivant réessaie.
#[derive(Default)]
pub struct CostCache {
    inner: Mutex<HashMap<String, Entry>>,
}

impl CostCache {
    /// Coûts du profil `agent` (commande `command`) — map vide si le
    /// provider n'a pas de source de coût connue ou si la sonde échoue.
    pub async fn get(&self, agent: &str, command: &[String]) -> CostMap {
        if let Some(c) = self.cached(agent) {
            return c;
        }
        let Some(argv) = catalog_argv(command) else {
            return CostMap::new();
        };
        let costs = tokio::task::spawn_blocking(move || probe(&argv))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if !costs.is_empty() {
            self.inner.lock().unwrap().insert(
                agent.into(),
                Entry {
                    at: Instant::now(),
                    costs: costs.clone(),
                },
            );
        }
        costs
    }

    fn cached(&self, agent: &str) -> Option<CostMap> {
        let m = self.inner.lock().unwrap();
        m.get(agent)
            .filter(|e| e.at.elapsed() < TTL)
            .map(|e| e.costs.clone())
    }
}

/// Commande catalogue tarifé d'un profil : le binaire du profil + ses
/// arguments de listing (`devin models`). None = provider sans source
/// de coût connue → comportement inchangé.
fn catalog_argv(command: &[String]) -> Option<Vec<String>> {
    let bin = command.first()?;
    let base = Path::new(bin).file_name()?.to_string_lossy().to_lowercase();
    match base.as_str() {
        "devin" => Some(vec![bin.clone(), "models".into()]),
        _ => None,
    }
}

/// Page bornée d'une `CostMap` pour `model_costs` (proto ≥
/// CLIENT_PROTO_COMPONENTS, #429) : entrées triées par id, fenêtre
/// `offset`/`limit` ET budget octets — la frame reste sous
/// `MAX_FRAME_BYTES` quel que soit le catalogue (1051 modèles devin
/// ≈ 200 Ko). `next_offset` = rang de la prochaine entrée, null = fin.
pub fn page_costs(costs: &CostMap, offset: Option<u64>, limit: Option<u32>) -> serde_json::Value {
    /// Budget OCTETS d'une page — même marge que les pages sessions
    /// (~44 Kio, enveloppe incluse sous le cap de frame).
    const PAGE_BYTES: usize = 44 * 1024;
    const DEFAULT_LIMIT: u64 = 400;
    const MAX_LIMIT: u64 = 2000;
    let mut keys: Vec<&String> = costs.keys().collect();
    keys.sort();
    let total = keys.len() as u64;
    let start = offset.unwrap_or(0).min(total) as usize;
    let maxn = limit
        .map(|l| l as u64)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT);
    let mut models = serde_json::Map::new();
    let mut bytes = 0usize;
    let mut end = start;
    while end < keys.len() && (end - start) < maxn as usize {
        let k = keys[end];
        // Estimation par entrée : clé + valeur sérialisée + guillemets/
        // séparateurs — la borne est approchée, jamais dépassée de
        // plus d'une entrée.
        let sz = k.len()
            + serde_json::to_string(&costs[k])
                .map(|s| s.len())
                .unwrap_or(0)
            + 16;
        if end > start && bytes + sz > PAGE_BYTES {
            break;
        }
        bytes += sz;
        if let Ok(v) = serde_json::to_value(&costs[k]) {
            models.insert(k.clone(), v);
        }
        end += 1;
    }
    let next = (end < keys.len()).then_some(end as u64);
    serde_json::json!({
        "models": serde_json::Value::Object(models),
        "next_offset": next,
        "total": total,
    })
}

/// Exécute la commande catalogue avec une borne de temps (une CLI qui
/// attend une auth interactive ne doit pas pendre le handler RPC).
fn probe(argv: &[String]) -> Option<CostMap> {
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
    // stdout lu sur un thread dédié : sans ça un catalogue plus gros
    // que le buffer du pipe bloquerait l'enfant avant sa sortie.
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
    Some(parse_devin_models(&String::from_utf8_lossy(&bytes)))
}

/// `devin models` : lignes « <uid>  <Nom>  [<contexte>, <prix>…] »
/// indentées ; les titres de famille et le mode d'emploi ne le sont
/// pas. Le bracket final porte contexte/prix/free — parsé par `price_of`.
fn parse_devin_models(out: &str) -> CostMap {
    let mut map = CostMap::new();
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
            continue; // « aliases: », « Pass a family slug… » & co.
        }
        let Some(lb) = t.rfind('[') else { continue };
        let Some(rb) = t[lb..].rfind(']') else {
            continue;
        };
        let detail = t[lb + 1..lb + rb].trim().to_string();
        let Some(price) = price_of(&detail) else {
            continue;
        };
        // Nom humain = entre l'UID et le bracket (« SWE-2.1 Max  […»).
        let name = t[uid.len()..lb].trim().to_string();
        map.insert(
            uid.to_string(),
            ModelCost {
                label: price.label,
                detail,
                name,
                input_per_mtok: price.input,
                cached_input_per_mtok: price.cached,
                output_per_mtok: price.output,
                free: price.free,
            },
        );
    }
    map
}

/// Prix parsé d'un bracket catalogue : `label` compact + tarifs
/// structurés USD/1M tokens (`None` = classe absente) + `free`.
struct Price {
    label: String,
    input: Option<f64>,
    cached: Option<f64>,
    output: Option<f64>,
    free: bool,
}

/// Extrait le prix d'un bracket catalogue : « $X / 1M Input ·
/// $Y / 1M Cached input · $Z / 1M Output » → label « $X/$Z » +
/// tarifs par classe ; « Free » seul → free=true. None =
/// format inconnu → pas d'affichage plutôt qu'un prix inventé.
/// Le contexte est un item à virgules du même segment que le premier
/// prix (« 262K context, $1 / 1M Input ») → recherche par motif, pas
/// par position d'item.
fn price_of(detail: &str) -> Option<Price> {
    let input = price_num(detail, "Input");
    let output = price_num(detail, "Output");
    let cached = price_num(detail, "Cached input");
    // « Free » n'est reconnu que comme token entier (virgule ou ·) —
    // « Sidekick: Free » ne doit PAS le déclencher.
    let free = detail.split(['·', ',']).any(|t| t.trim() == "Free");
    let (Some(i), Some(o)) = (&input, &output) else {
        return free.then(|| Price {
            label: "Free".to_string(),
            input: None,
            cached: None,
            output: None,
            free: true,
        });
    };
    Some(Price {
        label: format!("${}/${o}", fmt_num(*i)),
        input: Some(*i),
        cached,
        output: Some(*o),
        free,
    })
}

/// « $<num> / 1M <kind> » → <num> en USD/1M tokens — kind =
/// Input|Cached input|Output. La recherche est insensible à la
/// casse (« Cached input » en minuscules dans le catalogue réel) et
/// « / 1M Input » ne matche pas « / 1M Cached input » (le « C » de
/// Cached occupe la position où Input attend son « I »).
fn price_num(detail: &str, kind: &str) -> Option<f64> {
    let hay = detail.to_lowercase();
    let needle = format!("/ 1m {}", kind.to_lowercase());
    let pos = hay.find(&needle)?;
    // `before`/`num` sont inspectés dans `hay` (minuscules) : les
    // offsets restent valides même si `to_lowercase` a décalé des
    // octets non-ASCII en amont — les caractères lus ($, chiffres,
    // ./-) sont ASCII et identiques dans les deux chaînes.
    let before = &hay[..pos];
    let dollar = before.rfind('$')?;
    let num = before[dollar + 1..].trim();
    if num.is_empty()
        || !num
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
    {
        return None;
    }
    num.parse().ok()
}

/// Format d'un tarif pour le label compact — Display f64 suffit :
/// « 10 » reste « 10 » (un trim des zéros finals transformerait 10
/// en 1) et « 1.0 » s'affiche déjà « 1 ».
fn fmt_num(v: f64) -> String {
    format!("{v}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"Available models (2 families)

SWE-2 (swe-2)
  aliases: swe
  swe-2-high          SWE-2 High  [262K context, Free]
  swe-2-medium-lightning  SWE-2 Medium Lightning  [262K context, $1 / 1M Input · $0.1 / 1M Cached input · $5 / 1M Output]
  fusion-a-sidekick-b  Fusion (A + B)  [1M context, $4 / 1M Input · $0.2 / 1M Cached input · $20 / 1M Output · Sidekick: Free]

Pass a family slug, alias, or model UID to `--model`.
"#;

    #[test]
    fn parse_labels() {
        let m = parse_devin_models(SAMPLE);
        assert_eq!(m["swe-2-high"].label, "Free");
        assert!(m["swe-2-high"].free);
        assert_eq!(m["swe-2-medium-lightning"].label, "$1/$5");
        assert_eq!(m["fusion-a-sidekick-b"].label, "$4/$20");
        assert_eq!(m.len(), 3);
        assert!(m["swe-2-medium-lightning"].detail.contains("Cached input"));
    }

    /// #556 : tarifs structurés USD/1M + nom humain exposés pour
    /// l'estimation de coût des `/session-stats`.
    #[test]
    fn parse_structured_prices() {
        let m = parse_devin_models(SAMPLE);
        let paid = &m["swe-2-medium-lightning"];
        assert_eq!(paid.name, "SWE-2 Medium Lightning");
        assert_eq!(paid.input_per_mtok, Some(1.0));
        assert_eq!(paid.cached_input_per_mtok, Some(0.1));
        assert_eq!(paid.output_per_mtok, Some(5.0));
        assert!(!paid.free);
        let fusion = &m["fusion-a-sidekick-b"];
        assert_eq!(fusion.input_per_mtok, Some(4.0));
        assert_eq!(fusion.cached_input_per_mtok, Some(0.2));
        assert_eq!(fusion.output_per_mtok, Some(20.0));
        let free = &m["swe-2-high"];
        assert_eq!(free.name, "SWE-2 High");
        assert!(free.free);
        assert_eq!(free.input_per_mtok, None);
    }

    /// Format réel `devin models` (2026-12) : « Cached input » en
    /// minuscules, prix décimaux, variantes -lightning/-priority.
    #[test]
    fn parse_real_catalog_sample() {
        let out = "SWE-2.1 (swe-2.1)\n  swe-2-1-max               SWE-2.1 Max               [262K context, Free]\n  swe-2-1-max-lightning     SWE-2.1 Ultrafast Max     [262K context, $5 / 1M Input · $0.5 / 1M Cached input · $25 / 1M Output]\n  swe-2-1-max-priority      SWE-2.1 Max Priority      [262K context, $0.5 / 1M Input · $0.05 / 1M Cached input · $2.5 / 1M Output]\n";
        let m = parse_devin_models(out);
        assert_eq!(m.len(), 3);
        assert!(m["swe-2-1-max"].free);
        let li = &m["swe-2-1-max-lightning"];
        assert_eq!(li.name, "SWE-2.1 Ultrafast Max");
        assert_eq!(li.input_per_mtok, Some(5.0));
        assert_eq!(li.cached_input_per_mtok, Some(0.5));
        assert_eq!(li.output_per_mtok, Some(25.0));
        assert_eq!(li.label, "$5/$25");
        let pr = &m["swe-2-1-max-priority"];
        assert_eq!(pr.cached_input_per_mtok, Some(0.05));
        assert_eq!(pr.output_per_mtok, Some(2.5));
        assert_eq!(pr.label, "$0.5/$2.5");
    }

    /// Régression revue #620 : un tarif entier (« $10 / 1M Input »)
    /// ne doit pas être tronqué par le formateur du label compact.
    #[test]
    fn price_label_keeps_trailing_zero() {
        let out = "Famille (fam)\n  m-10    Modèle Dix    [262K context, $10 / 1M Input · $1 / 1M Cached input · $50 / 1M Output]\n";
        let m = parse_devin_models(out);
        assert_eq!(m["m-10"].label, "$10/$50");
        assert_eq!(m["m-10"].input_per_mtok, Some(10.0));
        assert_eq!(m["m-10"].output_per_mtok, Some(50.0));
    }

    /// #429 : `model_costs` paginé (proto ≥ COMPONENTS) — chaque page
    /// reste sous le cap de frame quelle que soit la taille du
    /// catalogue (1051 modèles devin ≈ 200 Ko non paginé), `next_offset`
    /// énumère tout sans trou ni doublon.
    #[test]
    fn page_costs_pagine_sous_le_cap() {
        let mut costs = CostMap::new();
        for i in 0..3000 {
            costs.insert(
                format!("model-{i:04}"),
                ModelCost {
                    label: "$1/$2".into(),
                    detail: "d".repeat(200),
                    name: String::new(),
                    input_per_mtok: None,
                    cached_input_per_mtok: None,
                    output_per_mtok: None,
                    free: false,
                },
            );
        }
        let mut offset = None;
        let mut seen = 0usize;
        let mut pages = 0usize;
        loop {
            let v = page_costs(&costs, offset, Some(400));
            let models = v["models"].as_object().unwrap();
            let bytes = serde_json::to_string(&v).unwrap().len();
            assert!(bytes < proto::MAX_FRAME_BYTES, "page {pages} = {bytes} o");
            seen += models.len();
            pages += 1;
            assert!(pages < 100, "pagination ne termine pas");
            match v["next_offset"].as_u64() {
                Some(n) => offset = Some(n),
                None => break,
            }
        }
        assert_eq!(seen, 3000);
        // Tri stable + total + fin de pagination.
        let last = page_costs(&costs, Some(2999), Some(400));
        assert_eq!(last["total"], 3000);
        assert!(last["next_offset"].is_null());
        assert!(last["models"]
            .as_object()
            .unwrap()
            .contains_key("model-2999"));
        // offset au-delà → page vide, next_offset null.
        let past = page_costs(&costs, Some(9999), Some(400));
        assert!(past["models"].as_object().unwrap().is_empty());
        assert!(past["next_offset"].is_null());
    }
}
