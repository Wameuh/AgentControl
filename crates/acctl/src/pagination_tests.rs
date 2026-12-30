//! Tests des boucles `*_all` sur une `Conn` factice : le writer est
//! un puits et `lines` rejoue les réponses NDJSON. `next_id` trahit
//! tout appel de repli non attendu.

use super::*;
use serde_json::json;

#[derive(Clone, Copy)]
enum Kind {
    Sessions,
    Prs,
}

impl Kind {
    fn page(self) -> &'static str {
        match self {
            Self::Sessions => "list_sessions_page",
            Self::Prs => "pr_list_page",
        }
    }
    fn field(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Prs => "prs",
        }
    }
    async fn all(self, c: &mut Conn) -> Result<Vec<Value>> {
        match self {
            Self::Sessions => list_sessions_all(c).await,
            Self::Prs => pr_list_all(c, Some("s1".into())).await,
        }
    }
}

/// `Ok(v)` → `{"id":N,"ok":true,"result":v}`, `Err(e)` → erreur.
fn conn(replies: Vec<Result<Value, String>>) -> Conn {
    let ndjson = replies
        .iter()
        .enumerate()
        .map(|(i, r)| match r {
            Ok(v) => json!({"id": i + 1, "ok": true, "result": v}).to_string(),
            Err(e) => json!({"id": i + 1, "ok": false, "error": e}).to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    Conn {
        w: Box::new(tokio::io::sink()),
        lines: BufReader::new(
            Box::new(std::io::Cursor::new(ndjson)) as Box<dyn tokio::io::AsyncRead + Unpin + Send>
        )
        .lines(),
        next_id: 1,
    }
}

/// Page `*_page` : `next` = curseur, `None` → `next_offset: null`.
fn page_reply(kind: Kind, rows: Vec<Value>, next: Option<u64>) -> Value {
    json!({ (kind.field()): rows, "next_offset": next })
}

fn unknown_variant(kind: Kind) -> String {
    format!(
        "parse: unknown variant `{}`, expected one of `foo`",
        kind.page()
    )
}

/// Agrégation dans l'ordre, fin sur `next_offset: null`.
#[tokio::test]
async fn two_pages_then_terminal() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let mut c = conn(vec![
            Ok(page_reply(
                kind,
                vec![json!({"id": "a"}), json!({"id": "b"})],
                Some(2),
            )),
            Ok(page_reply(kind, vec![json!({"id": "c"})], None)),
        ]);
        let all = kind.all(&mut c).await.unwrap();
        assert_eq!(
            all,
            vec![json!({"id": "a"}), json!({"id": "b"}), json!({"id": "c"})]
        );
        assert_eq!(c.next_id, 3);
    }
}

/// Page terminale vide = liste vide, pas une erreur.
#[tokio::test]
async fn empty_terminal_page() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let mut c = conn(vec![Ok(page_reply(kind, vec![], None))]);
        assert!(kind.all(&mut c).await.unwrap().is_empty());
        assert_eq!(c.next_id, 2);
    }
}

/// Page malformée = erreur franche, jamais de partiel ni de repli.
#[tokio::test]
async fn malformed_pages_are_errors() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let f = kind.field();
        // En 2e page l'offset vaut 1 : « next_offset:1 » y est bloqué.
        let bad: Vec<Value> = vec![
            json!({"next_offset": null}),              // champ absent
            json!({(f): [null], "next_offset": null}), // ligne non-objet
            json!({(f): ["x"], "next_offset": null}),
            json!({(f): [{"id": "b"}]}), // next_offset absent
            json!({(f): [{"id": "b"}], "next_offset": "1"}),
            json!({(f): [{"id": "b"}], "next_offset": -1}),
            json!({(f): [{"id": "b"}], "next_offset": 1.5}),
            json!({(f): [{"id": "b"}], "next_offset": 1}),
            json!({(f): [{"id": "b"}], "next_offset": 0}),
            json!({(f): [], "next_offset": 3}), // vide qui continue
        ];
        for v in &bad {
            let mut c = conn(vec![
                Ok(page_reply(kind, vec![json!({"id": "a"})], Some(1))),
                Ok(v.clone()),
            ]);
            assert!(kind.all(&mut c).await.is_err(), "bad page: {v}");
            assert_eq!(c.next_id, 3, "bad page: {v}");
        }
        // 1re page : même verdict, un seul appel.
        let mut c = conn(vec![Ok(json!({(f): [null], "next_offset": null}))]);
        assert!(kind.all(&mut c).await.is_err());
        assert_eq!(c.next_id, 2);
    }
}

/// 64 pages non terminales → erreur, jamais l'accumulé partiel.
#[tokio::test]
async fn page_limit_is_hard_error() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let replies = (0..64)
            .map(|i| Ok(page_reply(kind, vec![json!({"i": i})], Some(i as u64 + 1))))
            .collect();
        let mut c = conn(replies);
        let e = kind.all(&mut c).await.unwrap_err();
        assert!(format!("{e:#}").contains("page limit"), "{e:#}");
        assert_eq!(c.next_id, 65);
    }
}

/// « Variante inconnue » exacte en 1re page → repli unitaire validé.
#[tokio::test]
async fn unknown_variant_falls_back_to_legacy() {
    for kind in [Kind::Sessions, Kind::Prs] {
        for err in [
            unknown_variant(kind),
            format!("unknown variant `{}`", kind.page()),
            format!("unrecognized method `{}`", kind.page()),
            format!("unknown method: {}", kind.page()),
        ] {
            let mut c = conn(vec![Err(err.clone()), Ok(json!([{"id": "x"}]))]);
            assert_eq!(kind.all(&mut c).await.unwrap(), vec![json!({"id": "x"})]);
            assert_eq!(c.next_id, 3, "err: {err}");
        }
    }
}

/// Repli refusé : autre variante (même citant la méthode dans les
/// attendues), frame trop grande, malformed — un seul appel.
#[tokio::test]
async fn no_spurious_fallback() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let page = kind.page();
        for e in [
            format!("parse: unknown variant `other_thing`, expected one of `{page}`, `foo`"),
            format!("parse: unrecognized variant `{page}_typo`, expected one of `x`"),
            format!("response too large: {page} frame"),
            format!("{page}: malformed response"),
            "parse: malformed response".to_string(),
        ] {
            let mut c = conn(vec![Err(e.clone()), Ok(json!([]))]);
            assert!(kind.all(&mut c).await.is_err(), "case: {e}");
            assert_eq!(c.next_id, 2, "case: {e}");
        }
    }
}

/// Pas de repli au-delà de la 1re page.
#[tokio::test]
async fn no_fallback_after_first_page() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let mut c = conn(vec![
            Ok(page_reply(kind, vec![json!({"id": "a"})], Some(1))),
            Err(unknown_variant(kind)),
            Ok(json!([])),
        ]);
        assert!(kind.all(&mut c).await.is_err());
        assert_eq!(c.next_id, 3);
    }
}

/// La variante unitaire doit rendre un tableau de lignes objets.
#[tokio::test]
async fn legacy_response_must_be_row_array() {
    for kind in [Kind::Sessions, Kind::Prs] {
        for legacy in [
            json!({"not": "an array"}),
            json!([null]),
            json!(["row"]),
            json!(42),
        ] {
            let mut c = conn(vec![Err(unknown_variant(kind)), Ok(legacy)]);
            assert!(kind.all(&mut c).await.is_err());
            assert_eq!(c.next_id, 3);
        }
    }
}

/// `unchanged` sans `if_version` (acctl) = erreur, pas fin de liste.
#[tokio::test]
async fn unexpected_unchanged_is_error() {
    for kind in [Kind::Sessions, Kind::Prs] {
        let mut v = page_reply(kind, vec![], None);
        v["unchanged"] = json!(true);
        let mut c = conn(vec![Ok(v)]);
        assert!(kind.all(&mut c).await.is_err());
        assert_eq!(c.next_id, 2);
    }
}
