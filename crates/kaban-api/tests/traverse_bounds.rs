//! `traverse` bounds and cuts (spec 11 T18, QRY-09, GRA-04): `limit` counts returned nodes, the
//! starts among them (default 50, at most 1500), `max_depth` is 1 to 4, a bound outside them is
//! refused naming it, and a cut keeps the lowest row ids of the cut depth and sets `truncated`.
//! Fixture nodes are written in one batch, so their row ids follow the order they are listed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use kaban_api::{ApiError, KabanApi, LinkRequest, TraverseRequest, TraverseResponse};
use kaban_core::{
    Actor, EdgeDiff, GraphStore, IngestStore, NewNode, NodeId, Op, Producer, WorkspaceId,
    WriteBatch, WriteCtx,
};
use kaban_policy::Policy;
use kaban_storage_engine::SqliteStore;
use serde_json::{Value, json};
use std::sync::Arc;

struct Fixture {
    api: KabanApi,
    store: Arc<SqliteStore>,
}

impl Fixture {
    fn new() -> Self {
        let policy = Policy::from_file(Policy::parse(b"").unwrap(), "test".into()).unwrap();
        let store = Arc::new(SqliteStore::open_memory().unwrap());
        let signer = store.signer();
        let api = KabanApi::new(Arc::clone(&store) as Arc<dyn GraphStore>, policy, signer);
        Self { api, store }
    }

    fn ctx() -> WriteCtx {
        WriteCtx::new(WorkspaceId::default(), Actor::Agent)
    }

    /// `n` fresh nodes in one batch, in row id order.
    fn nodes(&self, n: usize) -> Vec<NodeId> {
        let ids: Vec<NodeId> = (0..n).map(|_| NodeId::new()).collect();
        let ops = ids
            .iter()
            .map(|id| Op::UpsertNode {
                id: id.clone(),
                node: NewNode {
                    kind: "Fact".into(),
                    text: format!("bounds node {id}"),
                    ..Default::default()
                },
            })
            .collect();
        self.store
            .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &Self::ctx())
            .unwrap();
        ids
    }

    /// Ingested `RELATES_TO` edges, all in one batch.
    fn edges(&self, pairs: &[(&NodeId, &NodeId)]) {
        let ops = pairs
            .iter()
            .map(|(src, dst)| Op::UpsertEdge {
                src: (*src).clone(),
                dst: (*dst).clone(),
                rel: "RELATES_TO".into(),
                props: None,
            })
            .collect();
        let mut b = WriteBatch::new(WorkspaceId::default(), ops);
        b.edge_diff = EdgeDiff::Owned {
            producer: Producer::DocumentIngest,
        };
        self.store.apply_batch(b, &Self::ctx()).unwrap();
    }

    fn traverse(&self, request: &Value) -> Result<TraverseResponse, ApiError> {
        self.api
            .traverse(serde_json::from_value::<TraverseRequest>(request.clone()).unwrap())
    }
}

fn ids(r: &TraverseResponse) -> Vec<String> {
    r.nodes.iter().map(|n| n.id.clone()).collect()
}

fn strings(ids: &[&NodeId]) -> Vec<String> {
    ids.iter().map(ToString::to_string).collect()
}

/// A start with `n` out-neighbours: `[start, leaves..]`.
fn star(f: &Fixture, n: usize) -> Vec<NodeId> {
    let all = f.nodes(n + 1);
    let pairs: Vec<_> = all[1..].iter().map(|leaf| (&all[0], leaf)).collect();
    f.edges(&pairs);
    all
}

/// QRY-09 and GRA-04: 1500 nodes are admitted and 1501 refused, depth 0 and 5 are refused,
/// each naming its limit and the maximum; an omitted limit is 50.
#[test]
fn bounds_outside_the_traverse_limits_are_refused_by_name() {
    let f = Fixture::new();
    let star = star(&f, 60);
    let start = star[0].to_string();
    let refused = |request: Value| match f.traverse(&request) {
        Err(ApiError::Invalid(message)) => message,
        other => panic!("{request}: expected a refusal, got {other:?}"),
    };
    assert_eq!(
        refused(json!({"start_ids": [start], "limit": 1501})),
        "query limit limit exceeded (1501): limit is 1 to 1500"
    );
    assert_eq!(
        refused(json!({"start_ids": [start], "limit": 0})),
        "query limit limit exceeded (0): limit is 1 to 1500"
    );
    assert_eq!(
        refused(json!({"start_ids": [start], "max_depth": 5})),
        "query limit max_depth exceeded (5): max_depth is 1 to 4"
    );
    assert_eq!(
        refused(json!({"start_ids": [start], "max_depth": 0})),
        "query limit max_depth exceeded (0): max_depth is 1 to 4"
    );
    let admitted = f
        .traverse(&json!({"start_ids": [start], "limit": 1500, "max_depth": 4}))
        .unwrap();
    assert_eq!(admitted.nodes.len(), 61);
    assert!(!admitted.truncated);
    let omitted = f.traverse(&json!({"start_ids": [start]})).unwrap();
    assert_eq!(
        ids(&omitted),
        strings(&star[..50].iter().collect::<Vec<_>>())
    );
    assert!(omitted.truncated, "the default limit of 50 cut 61 nodes");
}

/// Plan Step 1: N with 350 neighbours and S with 3 (no overlap), a depth-1 traverse from both:
/// limit 500 returns all 355 (2 starts and 353 neighbours); limit 100 returns the 2 starts and
/// the 98 lowest-row-id neighbours, in (depth, row id) order, truncated.
#[test]
fn a_cut_keeps_the_starts_and_the_lowest_row_ids_of_the_cut_depth() {
    let f = Fixture::new();
    let all = f.nodes(355);
    let (n, s) = (&all[0], &all[1]);
    let mut pairs: Vec<_> = all[2..352].iter().map(|leaf| (n, leaf)).collect();
    pairs.extend(all[352..].iter().map(|leaf| (s, leaf)));
    f.edges(&pairs);
    let request =
        |limit: usize| json!({"start_ids": [s.to_string(), n.to_string()], "limit": limit});
    let whole = f.traverse(&request(500)).unwrap();
    assert_eq!(whole.nodes.len(), 355);
    assert_eq!(whole.edges.len(), 353);
    assert!(!whole.truncated);
    let cut = f.traverse(&request(100)).unwrap();
    assert_eq!(ids(&cut), strings(&all[..100].iter().collect::<Vec<_>>()));
    assert!(cut.truncated);
    assert_eq!(cut.edges.len(), 98, "the edges among the kept nodes");
}

/// A cut that falls on an exact fit still reports the nodes it left out, and one among the
/// starts keeps the lowest row ids of the starts; a walk that ends inside the limit is whole.
#[test]
fn exact_fit_and_start_cuts_are_truncated() {
    let f = Fixture::new();
    let chain = f.nodes(3);
    f.edges(&[(&chain[0], &chain[1]), (&chain[1], &chain[2])]);
    let walk = |starts: &[&NodeId], limit: usize| {
        f.traverse(&json!({
            "start_ids": strings(starts),
            "direction": "out",
            "max_depth": 2,
            "limit": limit,
        }))
        .unwrap()
    };
    let fit = walk(&[&chain[0]], 2);
    assert_eq!(ids(&fit), strings(&[&chain[0], &chain[1]]));
    assert!(fit.truncated, "depth 2 reaches a third node past the limit");
    let whole = walk(&[&chain[0]], 3);
    assert_eq!(whole.nodes.len(), 3);
    assert!(!whole.truncated);
    let starts = walk(&[&chain[2], &chain[0], &chain[1]], 2);
    assert_eq!(ids(&starts), strings(&[&chain[0], &chain[1]]));
    assert!(starts.truncated, "the cut fell among the starts");
}

/// Q2: the edge filter applies before the node limit and before any statement cut, so a hub
/// whose 1500 lower edges fail the filter still reaches its one passing neighbour.
#[test]
fn a_hub_of_filtered_edges_still_reaches_its_one_passing_neighbour() {
    let f = Fixture::new();
    let star = star(&f, 1500);
    let passing = f.nodes(1).remove(0);
    f.api
        .link(LinkRequest {
            from: star[0].to_string(),
            rel: "RELATES_TO".into(),
            to: passing.to_string(),
            confidence: None,
            props: None,
        })
        .unwrap();
    let r = f
        .traverse(&json!({
            "start_ids": [star[0].to_string()],
            "limit": 2,
            "edge_filter": {"producers": ["authored"]},
        }))
        .unwrap();
    assert_eq!(ids(&r), strings(&[&star[0], &passing]));
    assert!(!r.truncated);
    assert_eq!(r.edges.len(), 1);
}
