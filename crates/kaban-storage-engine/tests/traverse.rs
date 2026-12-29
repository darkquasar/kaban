//! `traverse` over hubs in the store (spec 11 T18, QRY-09; DEL-08 survivors of the claim-era
//! file): a hub contributes every matching edge within the node limit, and the relationship
//! filter applies before any cut.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use common::{Scratch, created, ctx, nid};
use kaban_core::{
    ForgetMode, MemoryStore, NewNode, RememberOutcome, SchemaStore, StoreError, TraverseDirection,
    TraverseQuery, TraverseResult, TypeDef,
};
use kaban_storage_engine::SqliteStore;
use kaban_storage_engine::catalog_testing::{self, Window};
use std::sync::Arc;

fn fact(store: &SqliteStore, text: &str) -> String {
    match store
        .remember(
            NewNode {
                kind: "Fact".into(),
                text: text.into(),
                ..Default::default()
            },
            &[],
            &ctx(),
        )
        .unwrap()
    {
        RememberOutcome::Created(n) => n.id,
        RememberOutcome::Existing { node, .. } => panic!("fresh store: {node:?}"),
    }
}

/// QRY-09 (the per-node cut of 200 is gone, PC-2): a node with 1,000 outgoing edges contributes
/// all of them within a limit of 1500, the edges by id.
#[test]
fn a_hub_with_a_thousand_edges_yields_all_of_them_within_the_limit() {
    let store = SqliteStore::open_memory().unwrap();
    let hub = fact(&store, "quokka hub");
    let mut edge_ids = Vec::with_capacity(1000);
    for i in 0..1000 {
        let leaf = fact(&store, &format!("quokka leaf {i}"));
        let e = store
            .link(&nid(&hub), &nid(&leaf), "RELATES_TO", None, None, &ctx())
            .unwrap();
        edge_ids.push(e.id);
    }
    let r = store
        .traverse(&TraverseQuery {
            start_ids: vec![nid(&hub)],
            rels: vec![],
            direction: TraverseDirection::Out,
            max_depth: 1,
            node_kinds: vec![],

            limit: 1500,
            workspace_id: None,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.nodes.len(), 1001, "hub plus 1000 leaves");
    assert!(!r.truncated);
    edge_ids.sort();
    let returned: Vec<&str> = r.edges.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        returned,
        edge_ids.iter().map(String::as_str).collect::<Vec<_>>(),
        "every edge, by id (N5)"
    );
}

/// M3 review R3-7: the relationship filter applies before any cut, so a hub whose 200 oldest
/// edges use another relationship still yields its matching neighbours (and only those).
#[test]
fn a_relationship_filter_sees_past_two_hundred_older_edges_of_another_relationship() {
    let store = SqliteStore::open_memory().unwrap();
    let hub = fact(&store, "wombat hub");
    for i in 0..200 {
        let leaf = fact(&store, &format!("wombat related leaf {i}"));
        store
            .link(&nid(&hub), &nid(&leaf), "RELATES_TO", None, None, &ctx())
            .unwrap();
    }
    // two rels, one filtered (the hub-cut intent): the filtered rel is the unconstrained core
    // `LINKS_TO`, since `FIXED_BY` is `from: [Failure]` and enforced as data since E1.8 (E1.7 R1)
    let mut fixes = Vec::new();
    for i in 0..3 {
        let fix = fact(&store, &format!("wombat fix {i}"));
        store
            .link(&nid(&hub), &nid(&fix), "LINKS_TO", None, None, &ctx())
            .unwrap();
        fixes.push(fix);
    }
    let r = store
        .traverse(&TraverseQuery {
            start_ids: vec![nid(&hub)],
            rels: vec!["LINKS_TO".into()],
            direction: TraverseDirection::Out,
            max_depth: 1,
            node_kinds: vec![],

            limit: 500,
            workspace_id: None,
            ..Default::default()
        })
        .unwrap();
    let mut reached: Vec<String> = r
        .nodes
        .iter()
        .filter(|n| n.id != hub)
        .map(|n| n.id.clone())
        .collect();
    reached.sort();
    fixes.sort();
    assert_eq!(
        reached, fixes,
        "the LINKS_TO neighbours beyond the 200 older edges"
    );
    assert_eq!(r.edges.len(), 3, "{:?}", r.edges);
    assert!(r.edges.iter().all(|e| e.rel == "LINKS_TO"), "{:?}", r.edges);
}

fn walk(store: &SqliteStore, q: &TraverseQuery) -> kaban_core::Result<TraverseResult> {
    store.traverse(q)
}

/// The node limit spends its slots on the nodes `node_kinds` keeps (review M2): an `Entity`
/// between two `Fact`s is walked through without taking a slot.
#[test]
fn a_kind_filter_walks_through_other_kinds_without_spending_the_limit() {
    let store = SqliteStore::open_memory().unwrap();
    let a = fact(&store, "heron start");
    let task = created(&store, "Entity", "heron bridge").id;
    let b = fact(&store, "heron far");
    for (s, d) in [(&a, &task), (&task, &b)] {
        store
            .link(&nid(s), &nid(d), "RELATES_TO", None, None, &ctx())
            .unwrap();
    }
    let r = walk(
        &store,
        &TraverseQuery {
            start_ids: vec![nid(&a)],
            direction: TraverseDirection::Out,
            max_depth: 2,
            node_kinds: vec!["Fact".into()],
            limit: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let ids: Vec<&str> = r.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(
        ids,
        [a.as_str(), b.as_str()],
        "both Facts, the Entity walked through"
    );
    assert!(!r.truncated, "every matching node fits the limit");
}

/// A cut among the starts still returns the edges among the kept starts (review M4).
#[test]
fn a_cut_among_the_starts_keeps_the_edges_among_the_kept_starts() {
    let store = SqliteStore::open_memory().unwrap();
    let one = fact(&store, "ibis one");
    let two = fact(&store, "ibis two");
    let three = fact(&store, "ibis three");
    let edge = store
        .link(&nid(&one), &nid(&two), "RELATES_TO", None, None, &ctx())
        .unwrap();
    let r = walk(
        &store,
        &TraverseQuery {
            start_ids: vec![nid(&three), nid(&two), nid(&one)],
            limit: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let ids: Vec<&str> = r.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, [one.as_str(), two.as_str()], "the two lowest row ids");
    assert!(r.truncated);
    let edges: Vec<&str> = r.edges.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        edges,
        [edge.id.as_str()],
        "the edge between the kept starts"
    );
}

/// A direct store call refuses a bound outside the shipped ceilings before reading a start
/// (review Medium): `limit` 1 to 1500, `max_depth` 1 to 4.
#[test]
fn the_store_refuses_bounds_outside_the_ceilings() {
    let store = SqliteStore::open_memory().unwrap();
    let a = fact(&store, "jacana");
    for (limit, max_depth, name, value) in [
        (0, 1, "limit", 0),
        (1501, 1, "limit", 1501),
        (1, 0, "max_depth", 0),
        (1, 5, "max_depth", 5),
    ] {
        let e = walk(
            &store,
            &TraverseQuery {
                start_ids: vec![nid(&a)],
                limit,
                max_depth,
                ..Default::default()
            },
        );
        assert!(
            matches!(e, Err(StoreError::QueryLimit { limit: l, value: v }) if l == name && v == value),
            "{limit}/{max_depth}: {e:?}"
        );
    }
}

/// QRY-09 paging: more than one page (1500 rows) of matching edges, every one returned, so the
/// last page is read.
#[test]
fn more_than_a_page_of_matching_edges_is_read_to_the_last_page() {
    let store = SqliteStore::open_memory().unwrap();
    let hub = fact(&store, "kiwi hub");
    let mut edge_ids = Vec::with_capacity(1600);
    for i in 0..800 {
        let leaf = fact(&store, &format!("kiwi leaf {i}"));
        for rel in ["RELATES_TO", "LINKS_TO"] {
            let e = store
                .link(&nid(&hub), &nid(&leaf), rel, None, None, &ctx())
                .unwrap();
            edge_ids.push(e.id);
        }
    }
    let r = walk(
        &store,
        &TraverseQuery {
            start_ids: vec![nid(&hub)],
            direction: TraverseDirection::Out,
            limit: 1500,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.nodes.len(), 801);
    assert!(!r.truncated);
    edge_ids.sort();
    let returned: Vec<&str> = r.edges.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(returned.len(), 1600);
    assert_eq!(
        returned,
        edge_ids.iter().map(String::as_str).collect::<Vec<_>>()
    );
}

/// A relationship with edge rows cannot become per-commit (review Medium): its edges would
/// silently leave `edges`, so the redeclaration is refused by name and the edges stay.
#[test]
fn a_relation_with_edges_cannot_be_redeclared_per_commit() {
    let store = SqliteStore::open_memory().unwrap();
    let declare = |per_commit: bool| {
        store.schema_extend(
            serde_json::from_value::<TypeDef>(serde_json::json!({
                "kind": "rel", "name": "PERCHES_ON", "description": "A perch",
                "per_commit": per_commit,
            }))
            .unwrap(),
        )
    };
    declare(false).unwrap();
    let a = fact(&store, "lark");
    let b = fact(&store, "branch");
    store
        .link(&nid(&a), &nid(&b), "PERCHES_ON", None, None, &ctx())
        .unwrap();
    let e = declare(true);
    assert!(
        matches!(&e, Err(StoreError::InvalidName(name, _)) if name == "PERCHES_ON"),
        "{e:?}"
    );
    let r = walk(
        &store,
        &TraverseQuery {
            start_ids: vec![nid(&a)],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.edges.len(), 1, "the edge is still walked");
}

/// One walk reads one state (review M1): a start archived after it was checked and before the
/// first hop refuses the walk (`generation`) instead of returning its stale active row.
#[test]
fn a_start_archived_after_its_check_refuses_the_walk() {
    let scratch = Scratch::new("kaban-traverse", "start-race");
    let reader = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let writer = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let a = fact(&reader, "magpie start");
    let b = fact(&reader, "magpie far");
    reader
        .link(&nid(&a), &nid(&b), "RELATES_TO", None, None, &ctx())
        .unwrap();
    let archived = a.clone();
    catalog_testing::set_failpoint(
        &reader,
        Window::TraverseStarts,
        Some(Arc::new(move || {
            writer
                .forget(&nid(&archived), ForgetMode::Archive, &ctx())
                .unwrap();
        })),
    );
    let r = walk(
        &reader,
        &TraverseQuery {
            start_ids: vec![nid(&a)],
            ..Default::default()
        },
    );
    catalog_testing::set_failpoint(&reader, Window::TraverseStarts, None);
    assert!(
        matches!(&r, Err(StoreError::QueryRefused { construct, .. }) if construct == "generation"),
        "{r:?}"
    );
}

/// The graph cap bounds every hop (review T18 end): a hop reaching more than 1500 new nodes
/// cuts past the lowest 1500 row ids and says so, even when the nodes it reaches are ones
/// `node_kinds` walks through.
#[test]
fn a_hop_past_1500_new_nodes_is_cut_even_through_other_kinds() {
    let store = SqliteStore::open_memory().unwrap();
    let hub = fact(&store, "plover hub");
    let mut last = String::new();
    for i in 0..1501 {
        last = created(&store, "Entity", &format!("plover bridge {i}")).id;
        store
            .link(&nid(&hub), &nid(&last), "RELATES_TO", None, None, &ctx())
            .unwrap();
    }
    let far = fact(&store, "plover far");
    store
        .link(&nid(&last), &nid(&far), "RELATES_TO", None, None, &ctx())
        .unwrap();
    let r = walk(
        &store,
        &TraverseQuery {
            start_ids: vec![nid(&hub)],
            direction: TraverseDirection::Out,
            max_depth: 2,
            node_kinds: vec!["Fact".into()],
            limit: 10,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(r.truncated, "1501 new nodes in one hop pass the graph cap");
}
