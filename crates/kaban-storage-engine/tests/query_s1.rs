//! The S1 query set returns the rows of a hand-written pipeline over the store API, with public
//! `NodeId`s on both sides (QRY-01): a) search and fetch, b) search, expand and fetch, c) edges by
//! source label, counted per relation.

#![cfg(feature = "failpoints")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions

mod common;

use common::{Scratch, ctx};
use kaban_core::query_budget::QueryBudget;
use kaban_core::{
    IngestStore, MemoryStore, NewNode, NodeId, Op, QueryLimits, SqlValue, Statement, WorkspaceId,
    WriteBatch,
};
use kaban_storage_engine::SqliteStore;
use kaban_storage_engine::catalog_testing::s1::{
    self, CAP, OTHER, RELS, ROWS, counts_by_rel, direct_counts_by_rel, direct_search_and_fetch,
    direct_search_expand_fetch, search_and_fetch, search_expand_fetch,
};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// 25 search hits, 70 targets and 5 excluded sources in one batch. Fewer filler words rank a hit
/// higher; the best hit has 10 targets per relation, overlapping into 59 distinct targets, so
/// each relation stays under the cap while the hit's union passes it. Other hits fan out 0 to 3
/// targets per relation, so relation counts tie in pairs. The excluded sources would otherwise
/// put `MENTIONS` second.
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
            format!("{} {}", s1::TERM, "harbor ".repeat(i)),
            format!("hit {i}"),
        );
        for (r, rel) in RELS.into_iter().enumerate() {
            if i == 0 {
                for k in 0..10 {
                    edge(&mut ops, &hit, &targets[r * 7 + k], rel);
                }
                continue;
            }
            for k in 0..(i + r) % 4 {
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

fn sql(store: &SqliteStore, statement: &Statement, rows: u32) -> kaban_core::RowSet {
    let limits = QueryLimits {
        time: WAIT,
        rows,
        ..Default::default()
    };
    store.query(statement, &limits).unwrap()
}

#[test]
#[expect(clippy::print_stderr, reason = "record the compared row counts")]
fn the_s1_queries_return_the_rows_of_a_direct_store_pipeline() {
    // Arrange
    let scratch = Scratch::new("kaban-query", "s1");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let ids = seed(&store);

    // Act
    let budget = QueryBudget::new(u64::MAX, Some(WAIT));
    let want_a = direct_search_and_fetch(&store, &budget).unwrap();
    let (want_b, capped) = direct_search_expand_fetch(&store, &budget).unwrap();
    let want_c = direct_counts_by_rel(&store, &ids).unwrap();
    let a = sql(&store, &search_and_fetch(), QueryLimits::default().rows);
    let b = sql(&store, &search_expand_fetch(), ROWS);
    let c = sql(&store, &counts_by_rel(), QueryLimits::default().rows);

    // Assert
    eprintln!(
        "rows a {}, b {} (capped expansion {capped}), c {}",
        want_a.len(),
        want_b.len(),
        want_c.len()
    );
    // 25 matches cut to 20 and the best hit's union cut to the cap both report truncation.
    assert!(capped, "the best hit's expansion reaches the cap");
    // One cap per hit across all relations, each target once, in search order.
    let mut per_hit: Vec<(&SqlValue, Vec<&SqlValue>)> = Vec::new();
    for row in &b.rows {
        match per_hit.iter_mut().find(|(hit, _)| *hit == &row[0]) {
            Some((_, targets)) => targets.push(&row[1]),
            None => per_hit.push((&row[0], vec![&row[1]])),
        }
    }
    for (hit, targets) in &per_hit {
        assert!(targets.len() <= CAP as usize, "{hit:?} passes the cap");
        for (i, target) in targets.iter().enumerate() {
            assert!(!targets[..i].contains(target), "{hit:?} repeats {target:?}");
        }
    }
    assert_eq!(
        per_hit.first().map(|(hit, targets)| (*hit, targets.len())),
        Some((&want_a[0][0], CAP as usize)),
        "the best hit fills its cap"
    );
    assert_eq!((b.rows, b.truncated), (want_b, true), "query b");
    assert_eq!((a.rows, a.truncated), (want_a, true), "query a");
    assert_eq!((c.rows, c.truncated), (want_c, false), "query c");
}

/// 25 equal-scoring hits, stored in descending `NodeId` order: the tie crosses twentieth
/// place, so both sides must keep the 20 lowest public ids, not the first 20 stored.
#[test]
fn the_s1_search_agrees_with_the_direct_pipeline_at_a_tie_across_the_cut() {
    let scratch = Scratch::new("kaban-query", "s1-tie");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let mut ids: Vec<NodeId> = (0..25).map(|_| NodeId::new()).collect();
    ids.sort();
    let ops = ids
        .iter()
        .rev()
        .map(|id| Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: "Fact".into(),
                text: s1::TERM.into(),
                ..Default::default()
            },
        })
        .collect();
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
    let budget = QueryBudget::new(u64::MAX, Some(WAIT));
    let want = direct_search_and_fetch(&store, &budget).unwrap();
    let got = sql(&store, &search_and_fetch(), QueryLimits::default().rows);
    let lowest: Vec<SqlValue> = ids[..20]
        .iter()
        .map(|id| SqlValue::Text(id.to_string()))
        .collect();
    assert_eq!(
        want.iter().map(|row| row[0].clone()).collect::<Vec<_>>(),
        lowest
    );
    assert_eq!(got.rows, want);
}
