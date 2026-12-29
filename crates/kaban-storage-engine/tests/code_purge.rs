//! Purge on code views (spec 11 T16 Step 5, KER-05): a symbol with a large snippet, held by a
//! base other views share and by their layers, is purged through the public `forget` path while
//! a reader pin is held. No code query at any view that held it finds the symbol or its facts,
//! a kept symbol's occurrence no longer names it as its enclosing node, compaction brings none
//! of it back, and once the pin is released the container's allocated bytes fall.
//!
//! ```text
//!   c1 [base] <- c2 [base, layer] <- c3 [base, layer, layer]   (doomed in every extent)
//!   pin => forget(doomed, Purge) => compact => drop pins => compact => allocated bytes fall
//! ```
//!
//! Runs with the `failpoints` feature (the catalog's test access lives behind it).

#![cfg(feature = "failpoints")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Scratch, ctx, nid};
use kaban_core::config::CatalogCfg;
use kaban_core::query_budget::QueryBudget;
use kaban_core::{
    Actor, CodeEdge, CodeKind, CodeLayerInput, CodeNode, CodeOccurrence, CodeRange, CodeRel,
    CommitSha, ForgetMode, IngestStore, MemoryStore, QueryLimits, SqlValue, Statement, ViewName,
    WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_index_graph::{Base, Layer, LocalId};
use kaban_storage_engine::SqliteStore;
use kaban_storage_engine::catalog_testing::{self, Window};
use tantivy::directory::OwnedBytes;

fn sha(i: u8) -> CommitSha {
    format!("{:040x}", u128::from(i) + 0xc0de).parse().unwrap()
}

fn range(l: u32) -> CodeRange {
    CodeRange {
        sl: l,
        sc: 0,
        el: l + 1,
        ec: 1,
    }
}

/// A symbol of `a.go` defined at `line` with `snippet`; its one occurrence is enclosed by
/// `enclosing` when given.
fn symbol(key: &str, line: u32, snippet: String, enclosing: Option<&str>) -> CodeNode {
    CodeNode {
        key: key.into(),
        kind: CodeKind::Symbol,
        name: key.into(),
        label: "Function".into(),
        path: Some("a.go".into()),
        signature: None,
        doc: None,
        external: false,
        file: Some("a.go".into()),
        def: Some(range(line)),
        enclosing: Some(range(line)),
        roles: 1,
        occurrences: vec![CodeOccurrence {
            file: "a.go".into(),
            range: range(line),
            roles: 1,
            enclosing: enclosing.map(Into::into),
        }],
        snippet: Some(snippet),
        raw: None,
        language: None,
        is_test: false,
    }
}

fn file() -> CodeNode {
    CodeNode {
        key: "a.go".into(),
        kind: CodeKind::File,
        name: "a.go".into(),
        label: "File".into(),
        path: Some("a.go".into()),
        signature: None,
        doc: None,
        external: false,
        file: None,
        def: None,
        enclosing: None,
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        raw: None,
        language: Some("go".into()),
        is_test: false,
    }
}

/// Commit `i` over `parent`: `doomed` (a large snippet that changes per commit, so each
/// extent holds a copy) enclosing `keep`, plus `extra` kept symbols.
fn commit(i: u8, parent: Option<u8>, extra: &[&str]) -> CodeLayerInput {
    let big = format!("{i}").repeat(256 << 10);
    let mut nodes = vec![
        file(),
        symbol("doomed", 1, big, None),
        symbol("keep", 3, format!("keep {i}"), Some("doomed")),
    ];
    let mut edges = vec![
        CodeEdge {
            src: "keep".into(),
            rel: CodeRel::References,
            dst: "doomed".into(),
            weight: 1,
        },
        CodeEdge {
            src: "a.go".into(),
            rel: CodeRel::Contains,
            dst: "doomed".into(),
            weight: 1,
        },
    ];
    for (at, key) in extra.iter().enumerate() {
        let line = 10 + u32::try_from(at).unwrap();
        nodes.push(symbol(key, line, format!("{key} body"), None));
        edges.push(CodeEdge {
            src: (*key).into(),
            rel: CodeRel::References,
            dst: "keep".into(),
            weight: 1,
        });
    }
    CodeLayerInput {
        repo: "purge-repo".into(),
        commit: sha(i),
        parent: parent.map(sha),
        committed_at_ms: 1_700_000_000_000 + i64::from(i),
        nodes,
        edges,
        meta: Vec::new(),
    }
}

fn open(s: &Scratch) -> SqliteStore {
    SqliteStore::open(&s.db(), &s.keys())
        .unwrap()
        .with_catalog_config(CatalogCfg {
            fold_depth: 100,
            fold_delta_ratio: 1e9,
            view_retention: 100,
            checkpoint_interval_ms: 60_000,
            ..CatalogCfg::default()
        })
        .unwrap()
}

fn import(store: &SqliteStore, input: CodeLayerInput) {
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(input);
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

/// The ids of `a.go`'s nodes at `code@<sha(i)>`, in local id (import) order.
fn file_nodes(store: &SqliteStore, i: u8) -> Vec<String> {
    let statement = Statement {
        view: ViewName::Code(sha(i)),
        sql: "SELECT id FROM code_nodes_in_file('a.go')".into(),
        params: Vec::new(),
    };
    store
        .query(&statement, &QueryLimits::default())
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r.first() {
            Some(SqlValue::Text(id)) => id.clone(),
            other => panic!("not an id: {other:?}"),
        })
        .collect()
}

/// Every answer about `id` at `code@<sha(i)>`: its node, occurrences, snippet and neighbours.
fn answers(store: &SqliteStore, i: u8, id: &str) -> Vec<Vec<SqlValue>> {
    let ask = |sql: &str, params: Vec<SqlValue>| {
        let statement = Statement {
            view: ViewName::Code(sha(i)),
            sql: sql.into(),
            params,
        };
        store
            .query(&statement, &QueryLimits::default())
            .unwrap_or_else(|e| panic!("{sql} at c{i}: {e}"))
            .rows
    };
    let p = || vec![SqlValue::Text(id.to_owned())];
    // the node's row only when it is present
    let mut out: Vec<Vec<SqlValue>> = ask("SELECT * FROM code_node(?1)", p())
        .into_iter()
        .filter(|r| r.first() == Some(&SqlValue::Integer(1)))
        .collect();
    out.extend(ask("SELECT * FROM code_occurrences(?1)", p()));
    out.extend(ask("SELECT * FROM code_snippet(?1)", p()));
    out.extend(ask(
        "SELECT id FROM expand(?1, 'code:CONTAINS,code:REFERENCES', 1, 100)",
        p(),
    ));
    out
}

/// Whether any value of `rows` is the text `id`.
fn names(rows: &[Vec<SqlValue>], id: &str) -> bool {
    rows.iter()
        .flatten()
        .any(|v| matches!(v, SqlValue::Text(t) if t == id))
}

/// The meta of `code@<sha(i)>` (its import report among it), as stored JSON.
fn meta(store: &SqliteStore, i: u8) -> String {
    let statement = Statement {
        view: ViewName::Code(sha(i)),
        sql: catalog_testing::CODE_META.into(),
        params: Vec::new(),
    };
    let rows = store
        .query(&statement, &QueryLimits::default())
        .unwrap()
        .rows;
    match rows.first().and_then(|r| r.first()) {
        Some(SqlValue::Text(meta)) => meta.clone(),
        other => panic!("no meta at c{i}: {other:?}"),
    }
}

/// The live code extents that name `rid` (a removal included), read on `side` and from the
/// container beside `db`.
fn extents_naming(side: &rusqlite::Connection, db: &Path, rid: i64) -> Vec<i64> {
    let live: Vec<(i64, String, i64, i64)> = side
        .prepare(
            "SELECT id, class, kbx_offset, kbx_len FROM cat_extent
             WHERE class IN ('code_base', 'code_layer') AND dead_since IS NULL",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let kbx = std::fs::read(db.with_file_name("kaban.kbx")).unwrap();
    let budget = QueryBudget::new(u64::MAX, Some(Duration::from_secs(30)));
    let n = LocalId(u32::try_from(rid).unwrap());
    live.into_iter()
        .filter(|(_, class, offset, len)| {
            let at = usize::try_from(*offset).unwrap();
            let bytes = OwnedBytes::new(kbx[at..at + usize::try_from(*len).unwrap()].to_vec());
            if class == "code_base" {
                Base::open(bytes, &budget).unwrap().mentions(n)
            } else {
                Layer::open(bytes, &budget).unwrap().mentions(n)
            }
        })
        .map(|(id, ..)| id)
        .collect()
}

/// The allocated bytes (`st_blocks`) of the container beside `db`.
fn container_bytes(db: &Path) -> u64 {
    std::fs::metadata(db.with_file_name("kaban.kbx")).map_or(0, |m| m.blocks() * 512)
}

/// Compact until a pass publishes nothing and leaves nothing pending, bounded.
fn compact_to_completion(store: &SqliteStore) {
    let mut last = None;
    for _ in 0..16 {
        let report = store.compact().unwrap();
        if report.reclaim.pending.is_empty() && report.published.is_empty() {
            return;
        }
        last = Some(report);
    }
    panic!("compaction never completed: {last:?}");
}

#[test]
fn a_purged_symbol_leaves_no_trace_at_any_code_view_and_its_bytes_return_once_pins_release() {
    // Arrange: c1 <- c2 <- c3, the doomed symbol in the shared base and in each layer
    let s = Scratch::new("kaban-t16-code-purge", "purge");
    let db = s.db();
    let store = open(&s);
    import(&store, commit(1, None, &[]));
    import(&store, commit(2, Some(1), &["two"]));
    import(&store, commit(3, Some(2), &["two", "three"]));
    let [doomed, keep] = <[String; 2]>::try_from(file_nodes(&store, 1)).unwrap();
    for i in 1..=3 {
        assert!(!answers(&store, i, &doomed).is_empty(), "c{i} holds doomed");
        let kept = answers(&store, i, &keep);
        assert!(names(&kept, &doomed), "c{i}: keep reaches doomed: {kept:?}");
    }
    assert!(meta(&store, 1).contains("doomed"), "c1 reports doomed new");
    catalog_testing::checkpoint_tick(&store).unwrap();
    let before = container_bytes(&db);

    // Act: purge doomed while an old reader pin is held, compact; release it, compact again
    let budget = QueryBudget::new(u64::MAX, Some(Duration::from_secs(30)));
    let held = catalog_testing::pin(&store, &budget).unwrap();
    store
        .forget(&nid(&doomed), ForgetMode::Purge, &ctx())
        .unwrap();
    // reclamation waits for the pin
    store.compact().unwrap();
    drop(held);
    // the read cache lets go of the views the queries above loaded once they idle
    catalog_testing::advance_graph_cache_clock(Duration::from_secs(3600));
    compact_to_completion(&store);
    catalog_testing::checkpoint_tick(&store).unwrap();
    catalog_testing::reclaim_retired(&store).unwrap();

    // Assert: no view finds doomed or its facts, the kept symbols answer, no live extent names
    // doomed, and the container holds less
    for i in 1..=3 {
        let rows = answers(&store, i, &doomed);
        assert!(rows.is_empty(), "c{i} still answers for doomed: {rows:?}");
        let in_file = file_nodes(&store, i);
        assert!(
            in_file.contains(&keep) && !in_file.contains(&doomed),
            "c{i}: a.go holds {in_file:?}"
        );
        let kept = answers(&store, i, &keep);
        assert!(!kept.is_empty(), "c{i} lost keep");
        assert!(
            !names(&kept, &doomed),
            "c{i}: keep still names doomed: {kept:?}"
        );
        let report = meta(&store, i);
        assert!(
            !report.contains("doomed"),
            "c{i} still reports doomed: {report}"
        );
    }
    // read beside the store once its queries are done
    let side =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let rid: i64 = side
        .query_row("SELECT rid FROM node WHERE id = ?1", [&doomed], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        extents_naming(&side, &db, rid),
        Vec::<i64>::new(),
        "no live code extent names doomed"
    );
    // the bytes return where reclamation punches holes; elsewhere (Darwin) it zero-fills
    let after = container_bytes(&db);
    if cfg!(any(target_os = "linux", target_os = "android")) {
        assert!(after < before, "container: {before} -> {after}");
    } else {
        assert!(
            catalog_testing::degraded_reclamation(&store),
            "reclamation punches holes off Linux"
        );
    }
}

/// The public id of the file that defines `id` at `code@<sha(i)>` (`code_node`'s file).
fn defining_file(store: &SqliteStore, i: u8, id: &str) -> String {
    let statement = Statement {
        view: ViewName::Code(sha(i)),
        sql: "SELECT * FROM code_node(?1)".into(),
        params: vec![SqlValue::Text(id.to_owned())],
    };
    let rows = store
        .query(&statement, &QueryLimits::default())
        .unwrap()
        .rows;
    match rows.first().and_then(|r| r.get(1)) {
        Some(SqlValue::Text(file)) => file.clone(),
        other => panic!("no file for {id} at c{i}: {other:?}"),
    }
}

#[test]
fn a_purged_file_leaves_its_symbols_answering_without_it_before_and_after_compaction() {
    // Arrange: c1 <- c2, both symbols of a.go in each
    let s = Scratch::new("kaban-t16-code-purge", "purge-file");
    let store = open(&s);
    import(&store, commit(1, None, &[]));
    import(&store, commit(2, Some(1), &["two"]));
    let [_, keep] = <[String; 2]>::try_from(file_nodes(&store, 1)).unwrap();
    let file = defining_file(&store, 1, &keep);

    // Act: purge the file
    store
        .forget(&nid(&file), ForgetMode::Purge, &ctx())
        .unwrap();

    // Assert: keep answers and names no file, at once and once compaction ran
    let check = |when: &str| {
        for i in 1..=2 {
            let kept = answers(&store, i, &keep);
            assert!(!kept.is_empty(), "{when}: c{i} lost keep");
            assert!(
                !names(&kept, &file),
                "{when}: c{i}: keep still names its file: {kept:?}"
            );
        }
    };
    check("purged");
    compact_to_completion(&store);
    check("compacted");
}

#[test]
fn a_view_imported_while_a_purge_runs_holds_no_extent_naming_the_purged_symbol() {
    // Arrange: c1 <- c2 <- c3; c4 over c3 (without doomed) is imported by another writer once
    // the purge has pinned the views it rewrites
    let s = Scratch::new("kaban-t16-code-purge", "purge-late-child");
    let db = s.db();
    let store = open(&s);
    import(&store, commit(1, None, &[]));
    import(&store, commit(2, Some(1), &["two"]));
    import(&store, commit(3, Some(2), &["two", "three"]));
    let [doomed, _] = <[String; 2]>::try_from(file_nodes(&store, 1)).unwrap();
    let mut late = commit(4, Some(3), &["two"]);
    late.nodes.retain(|n| n.key != "doomed");
    late.edges.retain(|e| e.dst != "doomed");
    for n in &mut late.nodes {
        for o in &mut n.occurrences {
            o.enclosing = None;
        }
    }
    let pending = Arc::new(Mutex::new(Some((open(&s), late))));
    catalog_testing::set_failpoint(
        &store,
        Window::CompactClaimed,
        Some(Arc::new(move || {
            if let Some((writer, input)) = pending.lock().unwrap().take() {
                import(&writer, input);
            }
        })),
    );

    // Act
    store
        .forget(&nid(&doomed), ForgetMode::Purge, &ctx())
        .unwrap();
    catalog_testing::set_failpoint(&store, Window::CompactClaimed, None);
    catalog_testing::advance_graph_cache_clock(Duration::from_secs(3600));
    compact_to_completion(&store);
    catalog_testing::checkpoint_tick(&store).unwrap();
    catalog_testing::reclaim_retired(&store).unwrap();

    // Assert: no view answers for doomed and no live extent names it, c4's included
    for i in 1..=4 {
        let rows = answers(&store, i, &doomed);
        assert!(rows.is_empty(), "c{i} still answers for doomed: {rows:?}");
    }
    let side =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let rid: i64 = side
        .query_row("SELECT rid FROM node WHERE id = ?1", [&doomed], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        extents_naming(&side, &db, rid),
        Vec::<i64>::new(),
        "no live code extent names doomed"
    );
}
