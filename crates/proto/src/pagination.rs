//! Contrat partagé des listes paginées `*_page` : forme des pages,
//! curseur `next_offset` et détection « variante inconnue » pour le
//! repli sur la variante unitaire — commun à acctl, au pont MCP et au
//! client Tauri. Le démon émet toujours `next_offset: null` (fin) ou
//! un u64 strictement croissant ; tout le reste est une erreur.

use serde_json::Value;

/// Vrai si `msg` est le refus de parse « variante inconnue » pour
/// EXACTEMENT `method` — « response too large: <method>… » et la
/// citation du nom dans les variantes attendues ne comptent pas.
pub fn unsupported(msg: &str, method: &str) -> bool {
    let msg = msg.strip_prefix("parse: ").unwrap_or(msg);
    [
        "unknown variant",
        "unrecognized variant",
        "unrecognized method",
        "unknown method",
        "unsupported method",
        "unrecognized",
    ]
    .iter()
    .any(|prefix| {
        msg.strip_prefix(prefix)
            .filter(|s| s.starts_with([' ', ':']))
            .and_then(|s| {
                s.trim_start_matches([' ', ':'])
                    .split([',', ' ', ':'])
                    .next()
            })
            .is_some_and(|name| name.trim_matches(['`', '\'', '"']) == method)
    })
}

/// Tableau de lignes-objets exigé par les variantes unitaires —
/// toute autre forme est une réponse malformée.
pub fn rows<'a>(v: &'a Value, method: &str) -> Result<&'a [Value], String> {
    v.as_array()
        .filter(|items| items.iter().all(Value::is_object))
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{method}: malformed response"))
}

/// Page `*_page` validée : `(lignes, curseur)` — `next_offset: null`
/// termine la liste, un u64 > `offset` la poursuit. `unchanged` est
/// refusé ici : seul `pr_list_page` avec `if_version` peut le porter,
/// et l'appelant Tauri le traite AVANT d'invoquer cette validation.
pub fn page<'a>(
    v: &'a Value,
    field: &str,
    method: &str,
    offset: u64,
) -> Result<(&'a [Value], Option<u64>), String> {
    if v.get("unchanged").and_then(Value::as_bool) == Some(true) {
        return Err(format!("{method}: unexpected unchanged"));
    }
    let items = rows(&v[field], method)?;
    let next = match v.get("next_offset") {
        Some(Value::Null) => None,
        Some(n) if !items.is_empty() => Some(
            n.as_u64()
                .filter(|&n| n > offset)
                .ok_or_else(|| format!("{method}: invalid next_offset"))?,
        ),
        _ => return Err(format!("{method}: invalid next_offset")),
    };
    Ok((items, next))
}
