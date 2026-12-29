//! One reader is one request read at one state of the project database (spec 11 T17, M5, RV-7):
//! a child import that renames a shared row between two pages of a read, or between two reads
//! of one request, leaves the view's extents alone, so the reader refuses the read by name
//! (`generation`) rather than answer a page cut at a moved offset.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions

use std::path::PathBuf;
use std::sync::Arc;

use kaban_codegraph::queries::testing;
use kaban_codegraph::{CodeGraphReader, ReadError, SqliteCodeReader};
use kaban_core::{
    Actor, CodeKind, CodeLayerInput, CodeNode, CommitSha, IngestStore, StoreError, ViewName,
    WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_storage_engine::SqliteStore;

/// More same-name symbols than one 1500-row page holds.
const SAME_NAME: usize = 1600;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("kaban-reader-paging-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
    fn open(&self) -> Arc<SqliteStore> {
        Arc::new(SqliteStore::open(&self.0.join("kaban.db"), &self.0.join("keys")).unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sha(i: u8) -> CommitSha {
    format!("{:040x}", u128::from(i) + 0xbeef).parse().unwrap()
}

fn symbol(key: &str, name: &str) -> CodeNode {
    CodeNode {
        key: key.into(),
        kind: CodeKind::Symbol,
        name: name.into(),
        label: "Function".into(),
        path: Some("a.go".into()),
        signature: None,
        doc: None,
        external: false,
        file: Some("a.go".into()),
        def: None,
        enclosing: None,
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        raw: Some(key.into()),
        language: None,
        is_test: false,
    }
}

/// Commit `i` over `parent`: the file `a.go` and [`SAME_NAME`] symbols named `x`, in key
/// order the order a name read pages them in, the first named `first`.
fn import(store: &SqliteStore, i: u8, parent: Option<u8>, first: &str) {
    let mut nodes = vec![CodeNode {
        kind: CodeKind::File,
        label: "File".into(),
        file: None,
        raw: None,
        language: Some("go".into()),
        ..symbol("a.go", "a.go")
    }];
    for n in 0..SAME_NAME {
        let name = if n == 0 { first } else { "x" };
        nodes.push(symbol(&format!("s{n:05}"), name));
    }
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: "repo".into(),
        commit: sha(i),
        parent: parent.map(sha),
        committed_at_ms: 0,
        nodes,
        edges: Vec::new(),
        meta: [("repo_id".to_owned(), "r".to_owned())].into(),
    });
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

fn refused_by_generation(e: &ReadError) -> bool {
    matches!(e, ReadError::Store(StoreError::QueryRefused { construct, .. }) if construct == "generation")
}

#[test]
fn a_rename_between_pages_refuses_the_read_and_an_unchanged_store_returns_every_row() {
    // Arrange: commit 1's view holds 1600 symbols named `x`
    let s = Scratch::new("pages");
    let store = s.open();
    import(&store, 1, None, "x");
    let view = ViewName::Code(sha(1));

    // Act + Assert (control): nothing writes between the pages, every row comes back once
    let reader = SqliteCodeReader::at(store.clone(), view.clone()).unwrap();
    let mut ids: Vec<String> = reader
        .by_name("x")
        .unwrap()
        .into_iter()
        .map(|r| r.id.as_str().to_owned())
        .collect();
    assert_eq!(ids.len(), SAME_NAME, "every same-name row, over two pages");
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), SAME_NAME, "no row read twice");

    // Act: between the first and the second page, commit 2 (a child of 1) renames the
    // first-ordered row; commit 1's view keeps its extents
    let reader = SqliteCodeReader::at(store.clone(), view.clone()).unwrap();
    let child = store.clone();
    let _hook = testing::between_pages(move || import(&child, 2, Some(1), "y"));
    let read = reader.by_name("x");

    // Assert: refused by name, never a page cut at a moved offset
    match read {
        Err(e) => assert!(refused_by_generation(&e), "refused by generation: {e:?}"),
        Ok(rows) => panic!(
            "a read across a child import answered {} of {SAME_NAME} rows",
            rows.len()
        ),
    }
}

#[test]
fn a_rename_between_two_reads_of_one_request_refuses_the_second() {
    // Arrange: commit 1's view, one reader, a first single-page read
    let s = Scratch::new("composed");
    let store = s.open();
    import(&store, 1, None, "x");
    let reader = SqliteCodeReader::at(store.clone(), ViewName::Code(sha(1))).unwrap();
    let first = reader.node("file:a.go").unwrap().expect("the file row");

    // Act: a child import renames a shared row before the request's second read
    import(&store, 2, Some(1), "y");
    let second = reader.node_by_id(&first.id);

    // Assert
    let e = second.expect_err("the second read of the request after a child import");
    assert!(refused_by_generation(&e), "refused by generation: {e:?}");
}

#[test]
fn a_fresh_read_after_a_rename_matches_the_name_the_older_view_recorded() {
    // Arrange: commit 1 names the first symbol `Old_x`, its child commit 2 renames it `New_x`
    // at the same stable key; the row now holds the latest name only
    let s = Scratch::new("renamed");
    let store = s.open();
    import(&store, 1, None, "Old_x");
    import(&store, 2, Some(1), "New_x");

    // Act: fresh readers after commit 2, at each view
    let old = SqliteCodeReader::at(store.clone(), ViewName::Code(sha(1))).unwrap();
    let new = SqliteCodeReader::at(store.clone(), ViewName::Code(sha(2))).unwrap();
    let names = |rows: Vec<kaban_codegraph::NodeRow>| -> Vec<String> {
        rows.into_iter().map(|r| r.name).collect()
    };

    // Assert: each view's exact-name lookups and mention dictionary use its own recorded name
    assert_eq!(names(old.by_name("Old_x").unwrap()), ["Old_x"]);
    assert_eq!(names(old.by_name("New_x").unwrap()), [] as [String; 0]);
    assert_eq!(
        names(old.by_label_name("Function", "Old_x").unwrap()),
        ["Old_x"]
    );
    assert_eq!(names(new.by_name("New_x").unwrap()), ["New_x"]);
    assert_eq!(names(new.by_name("Old_x").unwrap()), [] as [String; 0]);
    let dictionary = |r: &SqliteCodeReader| -> Vec<String> {
        r.symbol_names()
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    };
    assert_eq!(dictionary(&old), ["Old_x"]);
    assert_eq!(dictionary(&new), ["New_x"]);
}
