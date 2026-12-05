//! Bornes de taille exprimées en OCTETS SÉRISÉS JSON : `str::len()` ne
//! voit pas l'échappement — `"`/`\`/contrôles gonflent jusqu'à ~6×
//! (`\u00XX`), une borne « 40 Kio de texte » peut produire une frame
//! > proto::MAX_FRAME_BYTES (#429, revue). serde_json échappe `"` `\`
//! `\n` `\r` `\t` `\b` `\f` en 2 octets et les autres < 0x20 en 6 ;
//! le reste tient en UTF-8 brut.

/// Largeur sérialisée d'un char (hors guillemets englobants).
pub(crate) fn json_char_width(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Coût `serde_json::to_string(s)` en octets (guillemets inclus) — la
/// mesure exacte, utilisée pour cumuler des budgets.
pub(crate) fn json_str_cost(s: &str) -> usize {
    serde_json::to_string(s)
        .map(|x| x.len())
        .unwrap_or(s.len() + 2)
}

/// Préfixe de `s` (frontière UTF-8) + '…' dont la forme JSON tient dans
/// `budget` octets guillemets inclus. `s` est renvoyé tel quel s'il
/// tient déjà — le résultat n'est donc pas tronqué seulement quand il
/// diffère de l'entrée.
pub(crate) fn json_budget_truncate(s: &str, budget: usize) -> String {
    if json_str_cost(s) <= budget {
        return s.to_string();
    }
    // 2 guillemets + 3 octets pour '…' (non échappé par serde_json).
    let mut cost = 2 + '…'.len_utf8();
    let mut end = 0;
    for (i, c) in s.char_indices() {
        let w = json_char_width(c);
        if cost + w > budget {
            break;
        }
        cost += w;
        end = i + c.len_utf8();
    }
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(&s[..end]);
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_budget_truncate_tient_le_budget() {
        // Tous les chars échappés au maximum (\u0001 → 6 octets) :
        // une borne sur len() brut laisserait passer ~6× le budget.
        let nasty: String = std::iter::repeat('\u{1}').take(20_000).collect();
        let out = json_budget_truncate(&nasty, 40 * 1024);
        assert!(json_str_cost(&out) <= 40 * 1024);
        assert!(out.ends_with('…'));
        // ASCII simple : inchangée sous le budget.
        let plain = "a".repeat(1_000);
        assert_eq!(json_budget_truncate(&plain, 40 * 1024), plain);
        // Frontière UTF-8 : jamais de panic sur coupe multi-octets.
        let uni: String = std::iter::repeat('é').take(10_000).collect();
        let out = json_budget_truncate(&uni, 1_000);
        assert!(json_str_cost(&out) <= 1_000);
        let _ = serde_json::to_string(&out).unwrap();
    }
}
