//! `recall` v3 in the store (core-spec F3; core-plan C3.5): filters run inside the FTS join so
//! `LIMIT` never starves a filtered recall; the `ref` filter restricts seeds to notes about one
//! `CodeRef`; `include_archived` opts archived rows into the hop frontier (M3-12).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use common::{Scratch, created, ctx, nid};
use kaban_core::{ForgetMode, MemoryStore, NewNode, RecallQuery, RememberOutcome, StoreError};
use kaban_store_sqlite::SqliteStore;
use kaban_store_sqlite::catalog_testing::{self, Window};
use std::sync::Arc;

fn tagged(store: &SqliteStore, text: &str, tag: &str) -> String {
    match store
        .remember(
            NewNode {
                kind: "Fact".into(),
                text: text.into(),
                tags: vec![tag.into()],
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

/// Plan slice 1: sixty short notes carry the tag `noise`; one long note (ranked last by BM25)
/// carries `wanted`. With `tags: ["wanted"]` and `limit: 5` the target must be returned: the
/// tag filter runs before `LIMIT`, not over the top-k seeds.
#[test]
fn tag_filter_runs_before_limit_so_a_low_ranked_tagged_note_is_still_found() {
    let store = SqliteStore::open_memory().unwrap();
    for i in 0..60 {
        tagged(&store, &format!("quokka note {i}"), "noise");
    }
    let target = tagged(
        &store,
        "quokka sighting recorded after a long walk along the shore of rottnest island where the \
         whole colony gathered under the trees near the settlement and the visitor centre",
        "wanted",
    );
    let hits = store
        .recall(&RecallQuery {
            query: "quokka".into(),
            tags: vec!["wanted".into()],
            limit: 5,
            hops: 0,
            ..Default::default()
        })
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.node.id.as_str()).collect();
    assert_eq!(ids, vec![target.as_str()], "{ids:?}");
    // negative: tags match exactly, never by prefix or substring
    let none = store
        .recall(&RecallQuery {
            query: "quokka".into(),
            tags: vec!["want".into(), "ois".into()],
            limit: 5,
            hops: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(none.len(), 0, "{none:?}");
}

/// M3-12 (MD-20): `include_archived` opts archived rows into the hop frontier; a tombstoned
/// row stays unreachable either way.
#[test]
fn include_archived_reaches_an_archived_fact_through_expansion_but_never_a_tombstoned_one() {
    let ids = |mode: ForgetMode, include_archived: bool| {
        let store = SqliteStore::open_memory().unwrap();
        let a = created(&store, "Fact", "quokka alpha anchors the chain");
        let b = created(&store, "Fact", "quokka bravo is the archived neighbour");
        // `RELATES_TO` is unconstrained; `CAUSED_BY` is `from: [Failure]`, enforced as data
        // since E1.8 (E1.7 R1)
        store
            .link(&nid(&a.id), &nid(&b.id), "RELATES_TO", None, None, &ctx())
            .unwrap();
        store.forget(&nid(&b.id), mode, &ctx()).unwrap();
        let hits = store
            .recall(&RecallQuery {
                query: "alpha anchors".into(),
                hops: 1,
                limit: 10,
                include_archived,
                ..Default::default()
            })
            .unwrap();
        let found: Vec<String> = hits.into_iter().map(|h| h.node.id).collect();
        (a.id, b.id, found)
    };
    let (a, b, found) = ids(ForgetMode::Archive, true);
    assert_eq!(found, vec![a, b], "archived B is reachable on request");
    let (a, _, found) = ids(ForgetMode::Archive, false);
    assert_eq!(found, vec![a], "archived B stays hidden by default");
    let (a, _, found) = ids(ForgetMode::Tombstone, true);
    assert_eq!(found, vec![a], "a tombstoned B is reachable nowhere");
}

/// QRY-09: a recall `limit` above the shipped ceiling of 1500 is refused by name, never
/// clamped; 1500 itself is admitted.
#[test]
fn a_limit_above_the_ceiling_is_refused_by_name_and_the_ceiling_is_admitted() {
    let store = SqliteStore::open_memory().unwrap();
    created(&store, "Fact", "quokka at the ceiling");
    let query = |limit| RecallQuery {
        query: "quokka".into(),
        limit,
        hops: 1,
        ..Default::default()
    };
    assert_eq!(store.recall(&query(1500)).unwrap().len(), 1);
    match store.recall(&query(1501)) {
        Err(StoreError::QueryLimit {
            limit: "limit",
            value: 1501,
        }) => {}
        other => panic!("1501 must be refused by name: {other:?}"),
    }
}

/// QRY-09: `truncated` says a cut dropped a deliverable result; a page that holds every
/// result is not cut.
#[test]
fn a_recall_cut_by_its_limit_is_truncated_and_a_complete_one_is_not() {
    let store = SqliteStore::open_memory().unwrap();
    for i in 0..3 {
        created(&store, "Fact", &format!("quokka number {i}"));
    }
    let recall = |limit| {
        let q = RecallQuery {
            query: "quokka".into(),
            limit,
            hops: 0,
            ..Default::default()
        };
        let (hits, truncated) = store.recall_eligible(&q, &|_| true).unwrap();
        (hits.len(), truncated)
    };
    assert_eq!(recall(2), (2, true));
    assert_eq!(recall(3), (3, false));
}

/// Graph expansion keeps every path's contribution (Q6): each edge met adds to its far end's
/// score and `why`, so two edges between the same nodes count twice.
#[test]
fn expansion_counts_each_edge_between_the_same_nodes() {
    let store = SqliteStore::open_memory().unwrap();
    let a = created(&store, "Fact", "quokka alpha anchors the loop");
    let b = created(&store, "Fact", "bravo is reached twice");
    let c = created(&store, "Fact", "charlie is reached once");
    for (src, dst) in [(&a, &b), (&b, &a), (&a, &c)] {
        store
            .link(
                &nid(&src.id),
                &nid(&dst.id),
                "RELATES_TO",
                None,
                None,
                &ctx(),
            )
            .unwrap();
    }
    let hits = store
        .recall(&RecallQuery {
            query: "alpha anchors".into(),
            hops: 1,
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    let why = |id: &str| {
        let hit = hits.iter().find(|h| h.node.id == id).unwrap();
        (hit.why.clone(), hit.score)
    };
    let (why_a, _) = why(&a.id);
    let (why_b, score_b) = why(&b.id);
    let (why_c, score_c) = why(&c.id);
    assert_eq!(why_a, ["bm25:1"]);
    assert_eq!(why_b, ["hop1:RELATES_TO", "hop1:RELATES_TO"]);
    assert_eq!(why_c, ["hop1:RELATES_TO"]);
    assert!(
        (score_b - 2.0 * score_c).abs() < 1e-12,
        "{score_b} {score_c}"
    );
}

/// The graph cap counts the new nodes a hop reaches (review T18 end): an edge between two seeds
/// counts for each seed's score, never against `expand_cap`, so it does not displace a new
/// neighbour and does not cut the recall.
#[test]
fn an_edge_between_two_seeds_does_not_spend_the_graph_cap() {
    let config = kaban_core::config::Recall {
        expand_cap: 1,
        ..Default::default()
    };
    let store = SqliteStore::open_memory()
        .unwrap()
        .with_recall_config(config)
        .unwrap();
    let a = created(&store, "Fact", "quokka one");
    let b = created(&store, "Fact", "quokka two");
    let c = created(&store, "Fact", "charlie far");
    for dst in [&b, &c] {
        store
            .link(&nid(&a.id), &nid(&dst.id), "RELATES_TO", None, None, &ctx())
            .unwrap();
    }
    let q = RecallQuery {
        query: "quokka".into(),
        hops: 1,
        limit: 10,
        ..Default::default()
    };
    let (hits, truncated) = store.recall_eligible(&q, &|_| true).unwrap();
    assert!(
        hits.iter().any(|h| h.node.id == c.id),
        "the one new neighbour fits a cap of 1: {hits:?}"
    );
    assert!(!truncated, "nothing was cut");
}

/// A programmatic recall configuration takes the loader's graph cap bounds (1 to 1500).
#[test]
fn a_graph_cap_outside_one_to_1500_is_refused() {
    for expand_cap in [0, 1501] {
        let config = kaban_core::config::Recall {
            expand_cap,
            ..Default::default()
        };
        let e = SqliteStore::open_memory()
            .unwrap()
            .with_recall_config(config);
        assert!(
            matches!(&e, Err(StoreError::InvalidName(key, "invalid_configuration")) if key == "recall.expand_cap"),
            "{expand_cap}: {:?}",
            e.err()
        );
    }
}

/// One recall reads one state (review M1): a seed archived after its revalidation and before
/// the graph expansion refuses the recall (`generation`) instead of bridging to its neighbour.
#[test]
fn a_seed_archived_after_its_check_refuses_the_recall() {
    let scratch = Scratch::new("kaban-recall", "seed-race");
    let reader = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let writer = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let seed = created(&reader, "Fact", "magpie seed");
    let far = created(&reader, "Fact", "far neighbour");
    reader
        .link(
            &nid(&seed.id),
            &nid(&far.id),
            "RELATES_TO",
            None,
            None,
            &ctx(),
        )
        .unwrap();
    let archived = seed.id.clone();
    catalog_testing::set_failpoint(
        &reader,
        Window::TraverseStarts,
        Some(Arc::new(move || {
            writer
                .forget(&nid(&archived), ForgetMode::Archive, &ctx())
                .unwrap();
        })),
    );
    let r = reader.recall(&RecallQuery {
        query: "magpie".into(),
        hops: 1,
        limit: 10,
        ..Default::default()
    });
    catalog_testing::set_failpoint(&reader, Window::TraverseStarts, None);
    assert!(
        matches!(&r, Err(StoreError::QueryRefused { construct, .. }) if construct == "generation"),
        "{r:?}"
    );
}

/// `truncated` accounts for unread candidates (review M2): 101 matches at `limit` 100 and no
/// hops fill the page from the first 100 and say a further one exists; exactly 100 do not.
#[test]
fn a_page_filled_before_the_last_match_is_truncated() {
    let store = SqliteStore::open_memory().unwrap();
    for i in 0..100 {
        created(&store, "Fact", &format!("quokka number {i}"));
    }
    let recall = || {
        let q = RecallQuery {
            query: "quokka".into(),
            limit: 100,
            hops: 0,
            ..Default::default()
        };
        let (hits, truncated) = store.recall_eligible(&q, &|_| true).unwrap();
        (hits.len(), truncated)
    };
    assert_eq!(recall(), (100, false), "an exact fit");
    created(&store, "Fact", "quokka number 100");
    assert_eq!(recall(), (100, true), "one match left unread");
}

/// `truncated` accounts for the frontier cut (review M2): a seed with 51 neighbours keeps 50
/// of them in the frontier of hop two, so the paths through the 51st are dropped and said so.
#[test]
fn a_frontier_cut_before_the_second_hop_is_truncated() {
    let store = SqliteStore::open_memory().unwrap();
    let seed = created(&store, "Fact", "heron seed");
    for i in 0..51 {
        let bridge = created(&store, "Entity", &format!("bridge {i}"));
        store
            .link(
                &nid(&seed.id),
                &nid(&bridge.id),
                "RELATES_TO",
                None,
                None,
                &ctx(),
            )
            .unwrap();
    }
    let q = RecallQuery {
        query: "heron".into(),
        limit: 100,
        hops: 2,
        ..Default::default()
    };
    let (hits, truncated) = store.recall_eligible(&q, &|_| true).unwrap();
    assert_eq!(hits.len(), 52, "the seed and its neighbours");
    assert!(truncated, "the 51st neighbour never expanded");
}

/// Seed filters bind each distinct value once (review T18 end): a tag repeated past SQLite's
/// bind limit still recalls, and more distinct tags than it binds are refused by name.
#[test]
fn repeated_seed_tags_bind_once_and_too_many_are_refused_as_binds() {
    let store = SqliteStore::open_memory().unwrap();
    let id = tagged(&store, "quokka with a tag", "wanted");
    let recall = |tags: Vec<String>| {
        store.recall(&RecallQuery {
            query: "quokka".into(),
            tags,
            ..Default::default()
        })
    };
    let hits = recall(vec!["wanted".into(); 33_000]).unwrap();
    assert_eq!(hits.iter().map(|h| &h.node.id).collect::<Vec<_>>(), [&id]);
    match recall((0..33_000).map(|i| format!("tag{i}")).collect()) {
        Err(StoreError::QueryLimit { limit: "binds", .. }) => {}
        other => panic!("33,000 distinct tags must be refused as binds: {other:?}"),
    }
}
