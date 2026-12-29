//! QRY-08: the table functions give SQLite estimates that depend on their arguments, so each
//! statement shape below gets the loop order its comment states.
#![allow(clippy::unwrap_used, clippy::panic)]
mod common;
use common::{Scratch, created, ctx};
use kaban_core::{
    IngestStore, MemoryStore, NodeId, Op, QueryLimits, RowSet, SqlValue, Statement, ViewName,
    WorkspaceId, WriteBatch,
};
use kaban_storage_engine::SqliteStore;

fn run(store: &SqliteStore, sql: &str, params: Vec<SqlValue>) -> RowSet {
    let statement = Statement {
        view: ViewName::Main,
        sql: sql.into(),
        params,
    };
    store.query(&statement, &QueryLimits::default()).unwrap()
}

/// The loops of `sql`'s plan, outermost first: each `SCAN` or `SEARCH` detail.
fn loops(store: &SqliteStore, sql: &str, params: Vec<SqlValue>) -> Vec<String> {
    run(store, &format!("EXPLAIN QUERY PLAN {sql}"), params)
        .rows
        .into_iter()
        .flatten()
        .filter_map(|v| match v {
            SqlValue::Text(d) if d.starts_with("SCAN ") || d.starts_with("SEARCH ") => Some(d),
            _ => None,
        })
        .collect()
}

/// Which loop a plan detail is, by alias.
fn search(d: &str) -> bool {
    d.contains(" s VIRTUAL TABLE")
}
fn expand(d: &str) -> bool {
    d.contains(" e VIRTUAL TABLE")
}
fn node(d: &str) -> bool {
    !d.contains("VIRTUAL TABLE")
}
// The point-lookup plan consumes `search.id = ?` (descriptor column 0, operator 0).
fn lookup(d: &str) -> bool {
    search(d) && d.ends_with(" 0:0")
}
type Loop = fn(&str) -> bool;

#[test]
fn each_statement_shape_gets_the_loop_order_its_estimates_imply() {
    let scratch = Scratch::new("query", "plan");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let hub = NodeId::parse(&created(&store, "Fact", "seaglass hub").id).unwrap();
    let mut ops = Vec::new();
    for i in 0..20 {
        let id = NodeId::new();
        ops.push(Op::UpsertNode {
            id: id.clone(),
            node: kaban_core::NewNode {
                kind: "Fact".into(),
                text: format!("seaglass {i}"),
                ..Default::default()
            },
        });
        ops.push(Op::UpsertEdge {
            src: hub.clone(),
            dst: id,
            rel: "RELATES_TO".into(),
            props: None,
        });
    }
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
    let cases: [(&str, &str, Vec<SqlValue>, Vec<Loop>); 5] = [
        (
            // A plain join: search's 10 hits drive one node lookup each, never a node scan.
            "plain join",
            "SELECT n.label FROM search('seaglass', 10) AS s JOIN nodes AS n ON n.id = s.id",
            vec![],
            vec![search as Loop, node],
        ),
        (
            // A selective node predicate first: one node row, then search asked "is this id a
            // hit, with what score" through its point lookup.
            "selective node first",
            "SELECT s.score FROM search('seaglass', 10) AS s JOIN nodes AS n ON n.id = s.id \
             WHERE n.id = ?1",
            vec![SqlValue::Text(hub.to_string())],
            vec![node as Loop, lookup],
        ),
        (
            // Two functions joined: expand needs search's id, then each reached id is looked up.
            "search then expand",
            "SELECT n.label FROM search('seaglass', 5) AS s, \
             expand(s.id, 'RELATES_TO', 1, 10) AS e JOIN nodes AS n ON n.id = e.id",
            vec![],
            vec![search as Loop, expand, node],
        ),
        (
            // search emits descending score: SQLite adds no sort of its own.
            "order by score desc",
            "SELECT id FROM search('seaglass', 50) AS s ORDER BY score DESC LIMIT 10",
            vec![],
            vec![search as Loop],
        ),
        (
            // Ascending score is not the order search emits: SQLite sorts.
            "order by score",
            "SELECT id FROM search('seaglass', 50) AS s ORDER BY score LIMIT 10",
            vec![],
            vec![search as Loop],
        ),
    ];
    for (name, sql, params, expected) in cases {
        let found = loops(&store, sql, params.clone());
        assert!(
            found.len() == expected.len()
                && found
                    .iter()
                    .zip(&expected)
                    .all(|(detail, want)| want(detail)),
            "{name}: {found:?}"
        );
        let plan = run(&store, &format!("EXPLAIN QUERY PLAN {sql}"), params);
        let sorts = plan
            .rows
            .iter()
            .flatten()
            .any(|v| matches!(v, SqlValue::Text(d) if d.contains("TEMP B-TREE FOR ORDER BY")));
        assert_eq!(sorts, name == "order by score", "{name}: {plan:?}");
    }
    // The point lookup answers with the same row and score as the full scan (`+id` keeps the
    // comparison out of the function).
    let full = run(
        &store,
        "SELECT score FROM search('seaglass', 10) WHERE +id = ?1",
        vec![SqlValue::Text(hub.to_string())],
    );
    let point = run(
        &store,
        "SELECT s.score FROM search('seaglass', 10) AS s JOIN nodes AS n ON n.id = s.id \
         WHERE n.id = ?1",
        vec![SqlValue::Text(hub.to_string())],
    );
    assert_eq!(point.rows.len(), 1, "{point:?}");
    assert_eq!(point.rows, full.rows);
    // Two point probes in one OR plan keep both hits: each row keeps its ranking's rowid.
    let other = run(
        &store,
        "SELECT id FROM search('seaglass', 10) WHERE +id <> ?1",
        vec![SqlValue::Text(hub.to_string())],
    )
    .rows
    .swap_remove(0)
    .swap_remove(0);
    let either = run(
        &store,
        "SELECT id FROM search('seaglass', 10) \
         WHERE (id = ?1 AND score > -1) OR (id = ?2 AND score < 1e9) ORDER BY id",
        vec![SqlValue::Text(hub.to_string()), other.clone()],
    );
    let mut both = vec![vec![SqlValue::Text(hub.to_string())], vec![other]];
    both.sort_by_key(|row| format!("{row:?}"));
    assert_eq!(either.rows, both);
    // Only a byte comparison is answered by the lookup: NOCASE matches an uppercased id.
    let nocase = run(
        &store,
        "SELECT id FROM search('seaglass', 10) WHERE id = ?1 COLLATE NOCASE",
        vec![SqlValue::Text(hub.to_string().to_uppercase())],
    );
    assert_eq!(nocase.rows, vec![vec![SqlValue::Text(hub.to_string())]]);
}
