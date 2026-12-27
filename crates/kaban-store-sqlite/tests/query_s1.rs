//! The S1 query set returns the rows of a hand-written pipeline over the store API, with public
//! `NodeId`s on both sides (QRY-01): a) search and fetch, b) search, expand and fetch, c) edges by
//! source label, counted per relation.

#![cfg(feature = "failpoints")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions

mod common;

use common::{Scratch, ctx};
use kaban_core::query_budget::QueryBudget;
use kaban_core::text_index::{MatchMode, Searched, SeedFilter, TextQuery};
use kaban_core::{
    IngestStore, MemoryStore, NewNode, NodeId, Op, QueryLimits, SqlValue, Statement,
    TraverseDirection, TraverseQuery, ViewName, WorkspaceId, WriteBatch,
};
use kaban_index_graph::{Caps, Direction, LocalId, RelSelection, expand};
use kaban_store_sqlite::SqliteStore;
use kaban_store_sqlite::catalog_testing;
use std::collections::BTreeMap;
use std::time::Duration;

const TERM: &str = "football";
const HITS: usize = 20;
const CAP: u32 = 50;
const ROWS: u32 = 200;
const TOP: usize = 20;
const RELS: [&str; 8] = [
    "MENTIONS",
    "ABOUT",
    "EVIDENCE_FOR",
    "DERIVED_FROM",
    "PART_OF",
    "NEXT",
    "LINKS_TO",
    "RELATES_TO",
];
/// The label query c excludes by its edges' source.
const OTHER: &str = "Entity";
const WAIT: Duration = Duration::from_secs(10);

type Row = Vec<SqlValue>;

fn text(s: impl Into<String>) -> SqlValue {
    SqlValue::Text(s.into())
}

/// 25 search hits, 70 targets and 5 excluded sources in one batch. Fewer filler words rank a hit
/// higher; the best hit has 60 `RELATES_TO` targets, past the cap. Hits fan out 0 to 3 targets
/// per other relation, so relation counts tie in pairs. The excluded sources would otherwise put
/// `MENTIONS` second.
fn seed(store: &SqliteStore) -> Vec<NodeId> {
    let mut ops = Vec::new();
    let mut ids = Vec::new();
    let mut node = |ops: &mut Vec<Op>, kind: &str, text: String, summary: String| {
        let id = NodeId::new();
        ops.push(Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: kind.into(),
                text,
                summary: Some(summary),
                ..Default::default()
            },
        });
        ids.push(id.clone());
        id
    };
    let edge = |ops: &mut Vec<Op>, src: &NodeId, dst: &NodeId, rel: &str| {
        ops.push(Op::UpsertEdge {
            src: src.clone(),
            dst: dst.clone(),
            rel: rel.into(),
            props: None,
        });
    };
    let targets: Vec<_> = (0..70)
        .map(|j| {
            node(
                &mut ops,
                "Document",
                format!("harbor target {j}"),
                format!("target {j}"),
            )
        })
        .collect();
    for i in 0..25 {
        let hit = node(
            &mut ops,
            "Fact",
            format!("{TERM} {}", "harbor ".repeat(i)),
            format!("hit {i}"),
        );
        for (r, rel) in RELS.into_iter().enumerate() {
            let fanout = if i == 0 && rel == "RELATES_TO" {
                60
            } else {
                (i + r) % 4
            };
            for k in 0..fanout {
                edge(&mut ops, &hit, &targets[(i * 7 + r * 3 + k) % 70], rel);
            }
        }
    }
    for j in 0..5 {
        let source = node(
            &mut ops,
            OTHER,
            format!("excluded source {j}"),
            format!("other {j}"),
        );
        for k in 0..10 {
            edge(&mut ops, &source, &targets[j * 10 + k], "MENTIONS");
        }
    }
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
    ids
}

fn summary(store: &SqliteStore, id: &NodeId) -> SqlValue {
    store
        .get(id, false)
        .unwrap()
        .expect("a fetched node")
        .summary
        .map_or(SqlValue::Null, SqlValue::Text)
}

/// Queries a and b by hand: text search, local-to-public conversion, one-hop expansion per
/// relation in search order, then a row fetch per result. Returns both row sets and whether an
/// expansion reached its cap.
fn direct_search_and_expand(store: &SqliteStore) -> (Vec<Row>, Vec<Row>, bool) {
    let query = TextQuery {
        text: TERM,
        mode: MatchMode::Lexical,
        filter: SeedFilter {
            kinds: &[],
            tags: &[],
            workspace_id: None,
            code_ref: None,
        },
        limit: HITS,
        sufficient: HITS,
        skip: 0,
    };
    let Searched::Hits { hits, .. } = store.search_text(&query).unwrap() else {
        panic!("text index unavailable");
    };
    let budget = QueryBudget::new(u64::MAX, Some(WAIT));
    let caps = Caps {
        depth: 1,
        rows: CAP,
    };
    let (scored, pairs, capped) = catalog_testing::with_main_graph(store, &budget, |g| {
        let mut scored = Vec::new();
        let mut pairs = Vec::new();
        let mut capped = false;
        for hit in &hits {
            let local = LocalId(u32::try_from(hit.rid).unwrap());
            scored.push((local, g.node_id(local)?.expect("a present hit"), hit.score));
        }
        'hits: for (src, id, _) in &scored {
            for rel in RELS {
                let only = RelSelection::only(vec![g.rel(rel).expect("a declared rel")]);
                let reached =
                    expand(g.view(), &[*src], &only, Direction::Out, caps, &budget).unwrap();
                capped |= reached.truncated;
                for &(dst, _) in &reached.nodes {
                    pairs.push((id.clone(), g.node_id(dst)?.expect("a present target"), rel));
                    if pairs.len() == ROWS as usize {
                        break 'hits;
                    }
                }
            }
        }
        Ok((scored, pairs, capped))
    })
    .unwrap();
    let a = scored
        .iter()
        .map(|(_, id, score)| {
            vec![
                text(id.as_str()),
                summary(store, id),
                SqlValue::Real(*score),
            ]
        })
        .collect();
    let b = pairs
        .iter()
        .map(|(src, dst, rel)| {
            vec![
                text(src.as_str()),
                text(dst.as_str()),
                summary(store, dst),
                text(*rel),
            ]
        })
        .collect();
    (a, b, capped)
}

/// Query c by hand: every seeded source outside [`OTHER`], its outgoing edges by traversal,
/// counted per relation, by descending count then relation.
fn direct_counts(store: &SqliteStore, ids: &[NodeId]) -> Vec<Row> {
    let mut counts = BTreeMap::<String, i64>::new();
    for id in ids {
        if store.get(id, false).unwrap().unwrap().kind == OTHER {
            continue;
        }
        let reached = store
            .traverse(&TraverseQuery {
                start_ids: vec![id.clone()],
                direction: TraverseDirection::Out,
                max_depth: 1,
                limit: 500,
                ..Default::default()
            })
            .unwrap();
        for e in reached.edges.iter().filter(|e| e.src == id.as_str()) {
            *counts.entry(e.rel.clone()).or_default() += 1;
        }
    }
    let mut ranked: Vec<_> = counts.into_iter().collect();
    ranked.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
    ranked.truncate(TOP);
    ranked
        .into_iter()
        .map(|(rel, n)| vec![text(rel), SqlValue::Integer(n)])
        .collect()
}

fn sql(store: &SqliteStore, sql: String, params: Vec<SqlValue>, rows: u32) -> kaban_core::RowSet {
    let statement = Statement {
        sql,
        params,
        view: ViewName::Main,
    };
    let limits = QueryLimits {
        time: WAIT,
        rows,
        ..Default::default()
    };
    store.query(&statement, &limits).unwrap()
}

#[test]
#[expect(clippy::print_stderr, reason = "record the compared row counts")]
fn the_s1_queries_return_the_rows_of_a_direct_store_pipeline() {
    // Arrange
    let scratch = Scratch::new("kaban-query", "s1");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let ids = seed(&store);
    let rels = RELS
        .iter()
        .enumerate()
        .map(|(i, rel)| format!("({i},'{rel}')"))
        .collect::<Vec<_>>()
        .join(",");

    // Act
    let (want_a, want_b, capped) = direct_search_and_expand(&store);
    let want_c = direct_counts(&store, &ids);
    let a = sql(
        &store,
        format!(
            "SELECT s.id, n.summary, s.score FROM search(?1, {HITS}) s
             CROSS JOIN nodes n ON n.id = s.id"
        ),
        vec![text(TERM)],
        QueryLimits::default().rows,
    );
    let b = sql(
        &store,
        format!(
            "WITH rels(ord, rel) AS (VALUES {rels})
             SELECT s.id, e.id, n.summary, r.rel FROM search(?1, {HITS}) s
             CROSS JOIN rels r CROSS JOIN expand(s.id, r.rel, 1, {CAP}) e
             CROSS JOIN nodes n ON n.id = e.id LIMIT {ROWS}"
        ),
        vec![text(TERM)],
        ROWS,
    );
    let c = sql(
        &store,
        format!(
            "SELECT e.rel, count(*) AS c FROM edges e JOIN nodes n ON n.id = e.src
             WHERE n.label <> '{OTHER}' GROUP BY e.rel ORDER BY c DESC, e.rel LIMIT {TOP}"
        ),
        vec![],
        QueryLimits::default().rows,
    );

    // Assert
    eprintln!(
        "rows a {}, b {} (capped expansion {capped}), c {}",
        want_a.len(),
        want_b.len(),
        want_c.len()
    );
    assert_eq!((a.rows, a.truncated), (want_a, false), "query a");
    assert_eq!((b.rows, b.truncated), (want_b, capped), "query b");
    assert_eq!((c.rows, c.truncated), (want_c, false), "query c");
}
