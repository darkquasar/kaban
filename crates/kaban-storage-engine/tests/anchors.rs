//! `node_anchor` maintained on write (engine-spec EN-F10; engine-plan E2.2; CG-JOIN v1 §5):
//! a remembered `CodeRef` produces the rows the 0004 backfill derives; a `Decision` with a
//! `path_scope` produces none (path scoping is gone, PC-20); `coderefs_by_symbol` applies
//! every predicate and drives from the anchor index (G1-F10). Invented data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use common::{Scratch, ctx};
use kaban_core::{
    Actor, AnchorPredicates, MemoryStore, NewNode, RememberOutcome, WorkspaceFilter, WorkspaceId,
    WriteCtx,
};
use kaban_storage_engine::SqliteStore;
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

type Row = (String, String, Option<String>, Option<String>);

fn anchors(db: &std::path::Path, id: &str) -> Vec<Row> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.prepare(
        "SELECT a.anchor_kind, a.key, a.repo, a.snapshot_scope FROM node_anchor a JOIN node n ON n.rid = a.rid
         WHERE n.id = ?1 ORDER BY a.anchor_kind, a.key",
    )
    .unwrap()
    .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn created(store: &SqliteStore, n: NewNode) -> String {
    match store.remember(n, &[], &ctx()).unwrap() {
        RememberOutcome::Created(n) => n.id,
        RememberOutcome::Existing { node, .. } => panic!("fresh store: {node:?}"),
    }
}

#[test]
fn a_remembered_coderef_produces_the_backfill_rows_and_a_scoped_decision_none() {
    let s = Scratch::new("e22-anchors", "rows");
    let store = SqliteStore::open(&s.db(), &s.keys()).unwrap();
    let scope40 = "0123456789ABCDEF0123456789abcdef01234567";
    let coderef = created(
        &store,
        NewNode {
            kind: "CodeRef".into(),
            text: "repo src/api/recall.rs recall".into(),
            repo: Some("repo".into()),
            props: Some(json!({
                "relative_path": "src/api/recall.rs", "name_path": "recall",
                "symbol": "crate::api::recall", "snapshot_commit": scope40,
            })),
            ..Default::default()
        },
    );
    let scope = Some(scope40.to_ascii_lowercase());
    assert_eq!(
        anchors(&s.db(), &coderef),
        vec![
            (
                "path".into(),
                "src/api/recall.rs".into(),
                Some("repo".into()),
                scope.clone()
            ),
            (
                "symbol".into(),
                "crate::api::recall".into(),
                Some("repo".into()),
                scope
            ),
        ]
    );
    let decision = created(
        &store,
        NewNode {
            kind: "Decision".into(),
            text: "every Rust file follows the budget".into(),
            repo: Some("repo".into()),
            path_scope: vec!["src/api/**".into(), "**/*.rs".into()],
            props: Some(json!({"decision": "budget", "rationale": "fixture"})),
            ..Default::default()
        },
    );
    assert_eq!(
        anchors(&s.db(), &decision),
        Vec::<Row>::new(),
        "a path scope anchors nothing"
    );
    // a plain fact anchors nothing
    let fact = created(
        &store,
        NewNode {
            kind: "Fact".into(),
            text: "a fact without pointers".into(),
            ..Default::default()
        },
    );
    assert_eq!(anchors(&s.db(), &fact).len(), 0);
}

/// The commit the scoped `CodeRef` rows name, and a second one they must not match.
const AFERO_COMMIT: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const OTHER_COMMIT: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";
/// A SCIP symbol key, compared byte for byte.
const AFERO_KEY: &str = "scip-go gomod github.com/spf13/afero . MemMapFs#Create().";

/// A `CodeRef` with `symbol = key` in `workspace` and `repo`, scoped to `scope`; its id.
fn coderef(
    store: &SqliteStore,
    workspace: &str,
    repo: &str,
    key: &str,
    scope: Option<&str>,
) -> String {
    let mut props = json!({
        "repo": repo, "commit": AFERO_COMMIT, "tool": "fixture", "relative_path": "memmap.go",
        "name_path": "MemMapFs/Create", "kind": "Method", "line": 7, "symbol": key,
    });
    if let Some(scope) = scope {
        props["snapshot_commit"] = json!(scope);
    }
    let ctx = WriteCtx::new(WorkspaceId::new(workspace), Actor::Agent);
    match store
        .remember(
            NewNode {
                kind: "CodeRef".into(),
                text: format!("{workspace} {repo} {key} {scope:?}"),
                props: Some(props),
                repo: Some(repo.into()),
                workspace_id: Some(workspace.into()),
                ..Default::default()
            },
            &[],
            &ctx,
        )
        .unwrap()
    {
        RememberOutcome::Created(n) | RememberOutcome::Existing { node: n, .. } => n.id,
    }
}

/// CG-JOIN v1 §3 and §5 at the store seam: `coderefs_by_symbol` applies every predicate of
/// the set (workspace, `repo`, the scope half) and compares the key byte for byte.
#[test]
fn coderefs_by_symbol_applies_every_predicate() {
    let s = Scratch::new("anchors", "predicates");
    let store = SqliteStore::open(&s.db(), &s.keys()).unwrap();
    let ws = WorkspaceId::default();
    let mine = coderef(&store, ws.as_str(), "kaban", AFERO_KEY, None);
    let scoped = coderef(&store, ws.as_str(), "kaban", AFERO_KEY, Some(AFERO_COMMIT));
    let other_scope = coderef(&store, ws.as_str(), "kaban", AFERO_KEY, Some(OTHER_COMMIT));
    let other_repo = coderef(&store, ws.as_str(), "other", AFERO_KEY, None);
    let other_ws = coderef(&store, "ws2", "kaban", AFERO_KEY, None);
    let off_by_case = coderef(
        &store,
        ws.as_str(),
        "kaban",
        &AFERO_KEY.replace("MemMapFs#", "memmapfs#"),
        None,
    );
    let ids = |p: &AnchorPredicates<'_>, key: &str| -> Vec<String> {
        store
            .coderefs_by_symbol(p, key)
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect()
    };
    let only = WorkspaceFilter::Only(ws.as_str().to_owned());
    // resolved commit: the NULL rows and the rows scoped to it
    let with_commit = AnchorPredicates {
        workspace: &only,
        repo: "kaban",
        commit: Some(AFERO_COMMIT),
    };
    let mut got = ids(&with_commit, AFERO_KEY);
    got.sort();
    let mut want = vec![mine.clone(), scoped.clone()];
    want.sort();
    assert_eq!(
        got, want,
        "other scope, other repo, other workspace, other bytes are out"
    );
    // no snapshot: every scope (OWN-83 (1), cg-join §3; the card signals `anchor_commit`)
    let without = AnchorPredicates {
        workspace: &only,
        repo: "kaban",
        commit: None,
    };
    let mut got = ids(&without, AFERO_KEY);
    got.sort();
    let mut want = vec![mine.clone(), scoped.clone(), other_scope.clone()];
    want.sort();
    assert_eq!(got, want);
    // every workspace: the ws2 row joins too, the other repository still does not
    let all = AnchorPredicates {
        workspace: &WorkspaceFilter::All,
        repo: "kaban",
        commit: None,
    };
    let mut got = ids(&all, AFERO_KEY);
    got.sort();
    let mut want = vec![
        mine.clone(),
        scoped.clone(),
        other_scope.clone(),
        other_ws.clone(),
    ];
    want.sort();
    assert_eq!(got, want);
    // the other repository's identity selects its own row only
    assert_eq!(
        ids(
            &AnchorPredicates {
                workspace: &only,
                repo: "other",
                commit: None
            },
            AFERO_KEY
        ),
        vec![other_repo.clone()]
    );
    // byte equality: the case-different key finds its own row and nothing else
    let lower = AFERO_KEY.replace("MemMapFs#", "memmapfs#");
    assert_eq!(ids(&without, &lower), vec![off_by_case.clone()]);
    let _ = other_scope;
}

/// The `coderefs_by_symbol` shape after its `SELECT` list (the `commit: None`, `Only(ws)`
/// case: no scope clause, OWN-83 (1)), mirrored from `anchors.rs` `coderefs_by_symbol` (the
/// `format!` at the `let sql`; the comment above it names this constant). The production
/// statement is `pub(crate)` and builds its clauses from the predicates, so an integration
/// test cannot share it; the two change together.
const CODEREFS_BY_SYMBOL_SHAPE: &str = "FROM node_anchor a CROSS JOIN node c ON c.rid = a.rid \
     WHERE a.anchor_kind = 'symbol' AND a.key = ?1 AND a.repo = ?2 \
     AND a.workspace_id = ?3 AND c.kind = 'CodeRef' AND c.lifecycle = 'active' ORDER BY c.rid";

/// The `EXPLAIN QUERY PLAN` detail rows of `SELECT c.id {shape}` on a read-only second
/// connection (the projection does not move the plan: `node` is reached by rowid either way).
fn plan_of(s: &Scratch, shape: &str, ws: &str) -> Vec<String> {
    let conn =
        rusqlite::Connection::open_with_flags(s.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut st = conn
        .prepare(&format!("EXPLAIN QUERY PLAN SELECT c.id {shape}"))
        .unwrap();
    st.query_map(rusqlite::params![AFERO_KEY, "kaban", ws], |r| {
        r.get::<_, String>(3)
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// G1-F10 verify (E2.6c): the plan of the `coderefs_by_symbol` shape names the
/// `node_anchor_key` index on an empty store and on one holding 100 symbol anchors; the
/// assertion is on the plan, not on the SQL text. The store never runs `ANALYZE`, so the
/// planner has no `sqlite_stat1` to go on and the statement itself has to drive from
/// `node_anchor` (`CROSS JOIN`).
///
/// The negative case is the pre-E2.6c shape, a plain `JOIN`: on the same store the planner
/// drives it from `node_kind` and never reaches `node_anchor_key`, which is the defect the
/// `CROSS JOIN` removes. Should a later bundled SQLite plan the plain `JOIN` from the index
/// too, that assertion is the one to drop: the pin would then be belt and braces. The rows
/// are unchanged by the join order: the store returns the one wanted row among the 100.
#[test]
fn coderefs_by_symbol_uses_the_anchor_index() {
    let s = Scratch::new("anchors", "anchor-index");
    let store = SqliteStore::open(&s.db(), &s.keys()).unwrap();
    let ws = WorkspaceId::default();
    let plain_join = CODEREFS_BY_SYMBOL_SHAPE.replacen("CROSS JOIN", "JOIN", 1);

    // 0 rows: the empty store is where a plain `JOIN` has nothing to guide it
    let plan = plan_of(&s, CODEREFS_BY_SYMBOL_SHAPE, ws.as_str());
    assert!(
        plan.iter().any(|row| row.contains("node_anchor_key")),
        "empty store: the plan does not use the anchor index: {plan:?}"
    );
    let old = plan_of(&s, &plain_join, ws.as_str());
    assert!(
        !old.iter().any(|row| row.contains("node_anchor_key")),
        "empty store: the plain JOIN shape now uses the anchor index; the CROSS JOIN pin can be revisited: {old:?}"
    );

    // 100 rows: 99 other symbols and the one under test; still no statistics
    for i in 0..99 {
        coderef(
            &store,
            ws.as_str(),
            "kaban",
            &format!("{AFERO_KEY}{i}"),
            None,
        );
    }
    let wanted = coderef(&store, ws.as_str(), "kaban", AFERO_KEY, None);
    let plan = plan_of(&s, CODEREFS_BY_SYMBOL_SHAPE, ws.as_str());
    assert!(
        plan.iter().any(|row| row.contains("node_anchor_key")),
        "100 rows: the plan does not use the anchor index: {plan:?}"
    );
    let old = plan_of(&s, &plain_join, ws.as_str());
    assert!(
        !old.iter().any(|row| row.contains("node_anchor_key")),
        "100 rows: the plain JOIN shape now uses the anchor index; the CROSS JOIN pin can be revisited: {old:?}"
    );

    // the same rows through the store
    let only = WorkspaceFilter::Only(ws.as_str().to_owned());
    let p = AnchorPredicates {
        workspace: &only,
        repo: "kaban",
        commit: None,
    };
    let got: Vec<String> = store
        .coderefs_by_symbol(&p, AFERO_KEY)
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .collect();
    assert_eq!(got, vec![wanted]);
}
