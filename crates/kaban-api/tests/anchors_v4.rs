//! The API half of v4 stage1-plan CG5.3: `anchor_conformance_v4` (cg-join-v1 §5, §11; SO-2) reads
//! the `node_anchor` rows the engine writes for a `CodeRef` remembered through `remember`'s
//! `refs` on a second read-only connection and asserts them byte for byte, including the SO-2
//! canonicalisation of a short `snapshot_commit`; and the RU3-7 cases of `derive_symbol` (two
//! rows of one file named alike; one name another file also defines). The rows are one code
//! layer written with `apply_batch` (spec 11 T16; the `remember_symbol.rs` pattern, smaller).
//! Invented data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::Scratch;
use kaban_api::{ApiConfig, ApiError, CodeRefWire, KabanApi, RememberRequest};
use kaban_core::{
    Actor, CodeKind, CodeLayerInput, CodeNode, CommitSha, IngestStore, MemoryStore, TraverseQuery,
    WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_policy::Policy;
use kaban_storage_engine::SqliteStore;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

/// The join's repository identity (`ApiConfig.repo`).
const REPO: &str = "kaban";
/// Keys of the fixture (stage1-spec §4.2 normalised form).
const OPEN_KEY: &str = "scip-go gomod example.com/m . store/Store#Open().";
const OPEN_POOL_KEY: &str = "scip-go gomod example.com/m . store/Pool#Open().";
const CLOSE_KEY: &str = "scip-go gomod example.com/m . store/Pool#Close().";
const CLOSE_OTHER_KEY: &str = "scip-go gomod example.com/m . other/Pool#Close().";
/// Keys a conforming indexer never stores (RW1-3: the import checks key uniqueness, not key
/// form): a versioned form and a document-local form, each the one key of its name.
const VERSIONED_KEY: &str = "scip-go gomod example.com/m v1.0.0 store/Pool#Flush().";
const LOCAL_KEY: &str = "local 3";

/// `(anchor_kind, key, repo, snapshot_scope)` of one `node_anchor` row.
type AnchorRow = (String, String, Option<String>, Option<String>);

/// Import into the default workspace `src/store.go` (`Open` under two keys, `Close` with
/// `CLOSE_KEY`, `Flush` with the nonconforming `VERSIONED_KEY` and `Drain` with the
/// nonconforming `LOCAL_KEY`) and `src/other.go` (a second `Close`, under its own key: a key
/// is one row of its workspace, so two files never share one).
fn import_code(store: &SqliteStore, commit: &str) {
    const STORE: &str = "src/store.go";
    let file = |path: &str| CodeNode {
        key: path.into(),
        kind: CodeKind::File,
        name: path.into(),
        label: "Method".into(),
        path: Some(path.into()),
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
        language: None,
        is_test: false,
    };
    let symbol = |path: &str, key: &str, name: &str| CodeNode {
        key: key.into(),
        kind: CodeKind::Symbol,
        name: name.into(),
        file: Some(path.into()),
        raw: Some(key.into()),
        ..file(path)
    };
    let nodes = vec![
        file("src/other.go"),
        file(STORE),
        symbol(STORE, OPEN_KEY, "Open"),
        symbol(STORE, OPEN_POOL_KEY, "Open"),
        symbol(STORE, CLOSE_KEY, "Close"),
        symbol("src/other.go", CLOSE_OTHER_KEY, "Close"),
        symbol(STORE, VERSIONED_KEY, "Flush"),
        symbol(STORE, LOCAL_KEY, "Drain"),
    ];
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: REPO.into(),
        commit: CommitSha::parse(commit).unwrap(),
        parent: None,
        committed_at_ms: 1_700_000_000_000,
        nodes,
        edges: Vec::new(),
        meta: Vec::new(),
    });
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A repository with one commit (the head a short `snapshot_commit` is canonicalised
/// against); its root and head.
fn repo_with_commit(dir: &Path) -> (PathBuf, String) {
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("a.txt"), "one").unwrap();
    git(&root, &["add", "a.txt"]);
    git(&root, &["commit", "-q", "-m", "one"]);
    let head = git(&root, &["rev-parse", "HEAD"]);
    (root, head)
}

/// The service bound to repository `kaban`; with `code`, the imported rows and a head
/// repository (its head returned). The shipped builtin policy.
fn service(s: &Scratch, code: bool) -> (Arc<SqliteStore>, KabanApi, Option<String>) {
    let store = Arc::new(SqliteStore::open(&s.db(), &s.keys()).unwrap());
    let policy = Policy::from_file(Policy::parse(b"").unwrap(), "test".into()).unwrap();
    let repo = code.then(|| repo_with_commit(&s.0));
    // the rows are the head's code view, the one `remember` derives a key at
    if let Some((_, head)) = &repo {
        import_code(&store, head);
    }
    let api = KabanApi::with_config(
        store.clone(),
        policy,
        store.signer(),
        ApiConfig {
            repo: Some(REPO.into()),
            repo_root: repo.as_ref().map(|(root, _)| root.clone()),
            ..Default::default()
        },
    );
    (store, api, repo.map(|(_, head)| head))
}

/// A ref in `src/store.go` with no `symbol`, no `name_path` and no `snapshot_commit`.
fn wire() -> CodeRefWire {
    CodeRefWire {
        repo: REPO.into(),
        commit: "8d10f88".into(),
        tool: "manual".into(),
        relative_path: "src/store.go".into(),
        kind: Some("Method".into()),
        ..Default::default()
    }
}

/// A `Fact` with a text of its own, so each call links its refs from a new node.
fn note(refs: Vec<CodeRefWire>) -> RememberRequest {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    RememberRequest {
        kind: "Fact".into(),
        text: format!("note {n} about the store"),
        refs,
        ..Default::default()
    }
}

/// The one `CodeRef` linked ABOUT from the note that remembered `w`.
fn one_ref(store: &SqliteStore, api: &KabanApi, w: CodeRefWire) -> kaban_core::Node {
    let r = api.remember(note(vec![w])).unwrap();
    let t = store
        .traverse(&TraverseQuery {
            start_ids: vec![kaban_core::NodeId::parse(&r.id).unwrap()],
            rels: vec!["ABOUT".into()],
            direction: kaban_core::TraverseDirection::Out,
            max_depth: 1,
            node_kinds: vec!["CodeRef".into()],
            limit: 100,
            workspace_id: None,
            ..Default::default()
        })
        .unwrap();
    let refs: Vec<_> = t
        .nodes
        .into_iter()
        .filter(|n| n.kind == "CodeRef")
        .collect();
    assert_eq!(refs.len(), 1);
    refs.into_iter().next().unwrap()
}

fn invalid_text(r: Result<kaban_api::RememberResponse, ApiError>) -> String {
    match r {
        Err(ApiError::Invalid(msg)) => msg,
        other => panic!("expected Invalid, got {other:?}"),
    }
}

/// `(anchor_kind, key, repo, snapshot_scope)` of the node's rows, on a second read-only
/// connection, by kind then key.
fn anchors(s: &Scratch, id: &str) -> Vec<AnchorRow> {
    let conn = Connection::open_with_flags(s.db(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.prepare(
        "SELECT a.anchor_kind, a.key, a.repo, a.snapshot_scope FROM node_anchor a
         JOIN node n ON n.rid = a.rid WHERE n.id = ?1 ORDER BY a.anchor_kind, a.key",
    )
    .unwrap()
    .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn anchor_rows(s: &Scratch) -> i64 {
    let conn = Connection::open_with_flags(s.db(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.query_row("SELECT count(*) FROM node_anchor", [], |r| r.get(0))
        .unwrap()
}

/// cg-join-v1 §5, §11 (SO-2; brief default 5: the API half lives here because the store crate
/// has no `kaban-api` dev-dependency): a `CodeRef` with `symbol` and `snapshot_commit`
/// remembered through `refs` has a `symbol` row whose `key` is byte-equal to the stored
/// `props.symbol` and a `path` row keyed by `relative_path`, both with `repo = ApiConfig.repo`
/// and `snapshot_scope = props.snapshot_commit`; without `symbol` the `path` row stands alone
/// with the scope kept; a short `snapshot_commit` arrives as the head's 40 hex in
/// `snapshot_scope`; a non-matching short value is refused before any row.
#[test]
fn anchor_conformance_v4() {
    // --- explicit symbol and 40-hex commit, no snapshot needed
    let s = Scratch::new("kaban-cg53", "conformance");
    let (store, api, _) = service(&s, false);
    let full = "cd".repeat(20);
    let mut w = wire();
    w.symbol = Some(OPEN_KEY.into());
    w.snapshot_commit = Some(full.clone());
    let n = one_ref(&store, &api, w);
    let stored_symbol = n.props["symbol"].as_str().unwrap().to_owned();
    let stored_commit = n.props["snapshot_commit"].as_str().unwrap().to_owned();
    assert_eq!(stored_commit, full);
    let rows = anchors(&s, &n.id);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let path = &rows[0];
    let symbol = &rows[1];
    assert_eq!(symbol.0, "symbol");
    assert_eq!(
        symbol.1.as_bytes(),
        stored_symbol.as_bytes(),
        "key byte-equal to props.symbol"
    );
    assert_eq!((path.0.as_str(), path.1.as_str()), ("path", "src/store.go"));
    for row in &rows {
        assert_eq!(
            row.2.as_deref(),
            Some(REPO),
            "repo = ApiConfig.repo: {row:?}"
        );
        assert_eq!(
            row.3.as_deref(),
            Some(stored_commit.as_str()),
            "scope on both rows: {row:?}"
        );
    }
    // --- no symbol: the path row only, the scope kept
    let mut w = wire();
    w.relative_path = "src/other.go".into();
    w.snapshot_commit = Some(full.clone());
    let n = one_ref(&store, &api, w);
    assert!(n.props.get("symbol").is_none());
    assert_eq!(
        anchors(&s, &n.id),
        vec![(
            "path".to_owned(),
            "src/other.go".to_owned(),
            Some(REPO.to_owned()),
            Some(full.clone())
        )]
    );
    // --- no snapshot_commit either: NULL scope on the row
    let n = one_ref(&store, &api, wire());
    assert_eq!(
        anchors(&s, &n.id),
        vec![(
            "path".to_owned(),
            "src/store.go".to_owned(),
            Some(REPO.to_owned()),
            None
        )]
    );

    // --- a short prefix of the head: 40 hex in snapshot_scope (SO-2)
    let s2 = Scratch::new("kaban-cg53", "conformance-short");
    let (store2, api2, head) = service(&s2, true);
    let head = head.unwrap();
    let mut w = wire();
    w.snapshot_commit = Some(head[..7].into());
    let n = one_ref(&store2, &api2, w);
    assert_eq!(n.props["snapshot_commit"], json!(head));
    assert_eq!(
        anchors(&s2, &n.id),
        vec![(
            "path".to_owned(),
            "src/store.go".to_owned(),
            Some(REPO.to_owned()),
            Some(head.clone())
        )]
    );
    // --- a non-matching short value is refused before any row
    let before = (
        anchor_rows(&s2),
        store2.stats(None).unwrap()["nodes"].clone(),
    );
    let mut w = wire();
    w.snapshot_commit = Some("0000000".into());
    assert_eq!(
        invalid_text(api2.remember(note(vec![w]))),
        "refs[].snapshot_commit"
    );
    let after = (
        anchor_rows(&s2),
        store2.stats(None).unwrap()["nodes"].clone(),
    );
    assert_eq!(after, before, "no row and no node from a refused ref");
}

/// RU3-7 (cg-join-v1 §6): exactly one non-external `Symbol` row of the file named like the
/// path's last segment is the candidate. A key is one row of its workspace (the import refuses
/// a second), so the old same-key cases reduce to names: two rows of one file named alike are
/// `ambiguous_symbol`; a name the file defines once is derived though another file defines
/// it too.
#[test]
fn remember_symbol_two_rows_one_key_ambiguous() {
    let s = Scratch::new("kaban-cg53", "two-rows-one-key");
    let (store, api, _) = service(&s, true);
    let imported = store.stats(None).unwrap()["nodes"].clone();
    // two rows in src/store.go are named `Open`
    let mut w = wire();
    w.name_path = Some("Store/Open".into());
    assert_eq!(
        invalid_text(api.remember(note(vec![w]))),
        "refs[].name_path: ambiguous_symbol"
    );
    assert_eq!(
        store.stats(None).unwrap()["nodes"],
        imported,
        "nothing stored"
    );
    // one `Close` in src/store.go, another in src/other.go: the file's own is derived
    let mut w = wire();
    w.name_path = Some("Pool/Close".into());
    let n = one_ref(&store, &api, w);
    assert_eq!(n.props["symbol"], json!(CLOSE_KEY));
    let rows = anchors(&s, &n.id);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].1, CLOSE_KEY);
}

/// RW1-3 (stage1-spec §4.2; RU3-6; the kept red `e25d-red-derived-form.log`): a key derived
/// from an imported row passes the key-form rule an explicit `symbol` passes. The unique
/// row for `Pool/Flush` carries a versioned key and the one for `Pool/Drain` a document-local
/// key: `remember` without an explicit `symbol` is refused with the fixed class
/// `symbol_invalid` (the key never echoed), and no node and no anchor row is stored.
#[test]
fn remember_derived_symbol_of_a_nonconforming_key_form_refused() {
    // Arrange
    let s = Scratch::new("kaban-cg53", "derived-form");
    let (store, api, _) = service(&s, true);
    let imported = store.stats(None).unwrap()["nodes"].clone();

    for name_path in ["Pool/Flush", "Pool/Drain"] {
        let mut w = wire();
        w.name_path = Some(name_path.into());

        // Act
        let r = api.remember(note(vec![w]));

        // Assert
        assert!(
            matches!(&r, Err(ApiError::Invalid(msg)) if msg == "refs[].symbol: symbol_invalid"),
            "{name_path}: a derived key of a nonconforming form is refused with the fixed class, got {r:?}"
        );
    }
    assert_eq!(anchor_rows(&s), 0, "no anchor row from a refused ref");
    assert_eq!(
        store.stats(None).unwrap()["nodes"],
        imported,
        "no node from a refused ref"
    );
}
