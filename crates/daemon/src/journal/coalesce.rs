//! Coalescence sémantique des `tool_call_update` pour le replay
//! (subscribe) — #552 / docs/internal/perf-analysis.md C2.

use proto::{Event, EventKind};
use std::collections::{HashMap, HashSet};

/// Ces events sont des snapshots CUMULATIFS de la sortie (79 % du
/// volume journal sur les longues sessions). Le renderer n'affiche
/// que l'état final par `call_id` (event-renderers.ts : excerpt
/// cumulatif à delta préfixe, badge = dernier statut) — rejouer
/// chaque snapshot intermédiaire coûte des Ko sur le fil sans rien
/// changer au rendu.
///
/// Par `call_id`, on ne garde que :
/// - le DERNIER update du canal SORTIE (`excerpt`/`blob`/`size`) —
///   sans lui le texte accumulé final serait perdu ;
/// - le DERNIER update du canal DIFF (`diff`/`diff_blob`/`diff_size`)
///   — canal INDÉPENDANT de la sortie : un update diff-only ne doit
///   JAMAIS supplanter le dernier porteur d'excerpt (revue #615 —
///   l'updateToolBlock web ignore `diff`, mais `acctl tail` et les
///   autres consommateurs du flux subscribe verraient la sortie
///   disparaître) ;
/// - le DERNIER update tout court s'il est distinct (transition de
///   statut terminale, souvent SANS contenu — le piège classique :
///   garder seulement « le dernier update » ou « le dernier porteur »
///   seuls casserait soit le statut, soit la sortie/le diff).
///
/// Les indices recouvrants sont dédupliqués ; les updates de statut
/// transitoires et les snapshots intermédiaires sont omis. Les autres
/// kinds passent intacts, l'ordre est préservé.
///
/// Ne s'applique QU'au rattrapage subscribe (`Server::replay_tail`) :
/// la pagination `events` et `search_events` gardent le journal
/// intégral — les seqs omis ici restent des trous tolérés (un update
/// n'a pas de nœud propre, dédup par `updSeq` côté client), jamais
/// une perte d'event rendable.
pub fn coalesce_tool_updates(events: Vec<Event>) -> Vec<Event> {
    // call_id → derniers index par canal. `last` est toujours posé
    // dès qu'un update existe pour le call_id.
    #[derive(Default)]
    struct Marks {
        last: usize,
        out: Option<usize>,
        diff: Option<usize>,
    }
    let mut marks: HashMap<&str, Marks> = HashMap::new();
    for (i, ev) in events.iter().enumerate() {
        if let EventKind::ToolCallUpdate {
            call_id,
            excerpt,
            blob,
            size,
            diff,
            diff_blob,
            diff_size,
            ..
        } = &ev.kind
        {
            let m = marks.entry(call_id.as_str()).or_default();
            m.last = i;
            if excerpt.is_some() || blob.is_some() || size.is_some() {
                m.out = Some(i);
            }
            if diff.is_some() || diff_blob.is_some() || diff_size.is_some() {
                m.diff = Some(i);
            }
        }
    }
    if marks.is_empty() {
        return events;
    }
    // Les maps empruntent `events` — on fige les indices à garder
    // avant de consommer le Vec.
    let mut keep: HashSet<usize> = HashSet::new();
    for m in marks.values() {
        keep.insert(m.last);
        keep.extend(m.out);
        keep.extend(m.diff);
    }
    events
        .into_iter()
        .enumerate()
        .filter(|(i, ev)| !matches!(ev.kind, EventKind::ToolCallUpdate { .. }) || keep.contains(i))
        .map(|(_, ev)| ev)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::ToolStatus;
    use std::collections::HashMap as Map;

    fn ev(seq: u64, kind: EventKind) -> Event {
        Event {
            seq,
            ts: "t".into(),
            externalized: None,
            kind,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upd(
        seq: u64,
        cid: &str,
        status: ToolStatus,
        excerpt: Option<&str>,
        diff: Option<&str>,
    ) -> Event {
        ev(
            seq,
            EventKind::ToolCallUpdate {
                call_id: cid.into(),
                status,
                excerpt: excerpt.map(str::to_string),
                blob: None,
                size: None,
                diff: diff.map(str::to_string),
                diff_blob: None,
                diff_size: None,
            },
        )
    }

    /// Pli « rendu » : par call_id, dernier excerpt et dernier diff
    /// vus + dernier statut — ce que le flux complet laisse à
    /// l'écran / aux consommateurs (acctl tail lit le même flux).
    fn fold(evs: &[Event]) -> Map<String, (Option<String>, Option<String>, ToolStatus)> {
        let mut m = Map::new();
        for e in evs {
            if let EventKind::ToolCallUpdate {
                call_id,
                status,
                excerpt,
                diff,
                ..
            } = &e.kind
            {
                let en = m
                    .entry(call_id.clone())
                    .or_insert((None, None, ToolStatus::Pending));
                if excerpt.is_some() {
                    en.0 = excerpt.clone();
                }
                if diff.is_some() {
                    en.1 = diff.clone();
                }
                en.2 = *status;
            }
        }
        m
    }

    fn kept_seqs(evs: &[Event]) -> Vec<u64> {
        evs.iter().map(|e| e.seq).collect()
    }

    /// #552 — par call_id : dernier porteur de SORTIE + dernier
    /// porteur de DIFF + transition terminale ; le pli « état final »
    /// (dernier excerpt, dernier diff, dernier statut) est identique
    /// avant/après, comme le rendu client.
    #[test]
    fn coalesce_tool_updates_final_state() {
        let journal_evs = vec![
            // call a : 3 snapshots cumulés puis done SANS contenu
            // (le piège : le dernier update n'a ni excerpt ni diff).
            upd(1, "a", ToolStatus::Running, Some("l1"), None),
            ev(
                2,
                EventKind::AgentText {
                    text: "entre".into(),
                },
            ),
            upd(3, "a", ToolStatus::Running, Some("l1\nl2"), None),
            upd(4, "a", ToolStatus::Done, None, None),
            // call b : statuts seuls, jamais de contenu.
            upd(5, "b", ToolStatus::Pending, None, None),
            upd(6, "b", ToolStatus::Running, None, None),
            upd(7, "b", ToolStatus::Failed, None, None),
            // call c : un seul update porteur, déjà terminal.
            upd(8, "c", ToolStatus::Done, Some("out-c"), None),
            // call d : contenu puis transition terminale sans contenu,
            // entrelacé avec a.
            upd(9, "a", ToolStatus::Running, Some("l1\nl2\nl3"), None),
            upd(10, "d", ToolStatus::Running, Some("d1"), None),
            upd(11, "d", ToolStatus::Done, None, None),
        ];
        // a seq9 (dernier ET porteur des deux canaux) ; b seq7 ; c seq8 ;
        // d seq10 (porteur sortie) + seq11 (terminal sans contenu).
        let full = fold(&journal_evs);
        let coalesced = coalesce_tool_updates(journal_evs.clone());
        assert_eq!(kept_seqs(&coalesced), vec![2, 7, 8, 9, 10, 11]);
        assert_eq!(fold(&coalesced), full);
        assert_eq!(
            full["a"],
            (Some("l1\nl2\nl3".into()), None, ToolStatus::Running)
        );
        assert_eq!(full["b"].2, ToolStatus::Failed);
        assert_eq!(full["d"], (Some("d1".into()), None, ToolStatus::Done));

        // Sans update : vecteur rendu tel quel.
        let plain = vec![ev(1, EventKind::AgentText { text: "x".into() })];
        assert_eq!(coalesce_tool_updates(plain).len(), 1);

        // Piège done-sans-contenu isolé : porteur + terminal tous deux
        // conservés, dans l'ordre.
        let solo = vec![
            upd(1, "a", ToolStatus::Running, Some("o"), None),
            upd(2, "a", ToolStatus::Done, None, None),
        ];
        let out = coalesce_tool_updates(solo);
        assert_eq!(kept_seqs(&out), vec![1, 2]);
    }

    /// Régression revue #615 : un update DIFF-ONLY plus récent ne doit
    /// pas supplanter le dernier porteur de sortie — les deux canaux
    /// sont suivis séparément. Séquence réelle observée sur
    /// s-c74a7404 : excerpt… → diff-only → done sans contenu.
    #[test]
    fn coalesce_keeps_output_and_diff_channels() {
        let evs = vec![
            upd(1, "a", ToolStatus::Running, Some("init ok"), None),
            upd(2, "a", ToolStatus::Running, Some("init ok\nsuite"), None),
            upd(3, "a", ToolStatus::Running, None, Some("--- f\n+new")),
            upd(4, "a", ToolStatus::Done, None, None),
        ];
        let full = fold(&evs);
        let out = coalesce_tool_updates(evs);
        // seq2 (dernier porteur sortie) + seq3 (seul porteur diff) +
        // seq4 (terminal) — seq1 supprimé.
        assert_eq!(kept_seqs(&out), vec![2, 3, 4]);
        assert_eq!(fold(&out), full);
        assert_eq!(
            full["a"],
            (
                Some("init ok\nsuite".into()),
                Some("--- f\n+new".into()),
                ToolStatus::Done
            )
        );

        // Diff-only SANS excerpt préalable : le porteur diff est gardé
        // même s'il n'y a jamais eu de sortie.
        let evs2 = vec![
            upd(1, "b", ToolStatus::Running, None, None),
            upd(2, "b", ToolStatus::Running, None, Some("d")),
            upd(3, "b", ToolStatus::Done, None, None),
        ];
        let full2 = fold(&evs2);
        let out2 = coalesce_tool_updates(evs2);
        assert_eq!(kept_seqs(&out2), vec![2, 3]);
        assert_eq!(fold(&out2), full2);
        assert_eq!(full2["b"], (None, Some("d".into()), ToolStatus::Done));
    }
}
