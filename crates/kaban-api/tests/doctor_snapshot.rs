//! `doctor`'s `stale_anchors` check (engine-plan E3.11 Step 6; walkthrough-example Step 6; spec
//! 11 T16): after a rename the imported `Symbol` rows no longer hold a `CodeRef`'s `symbol`,
//! and the report names that anchor with `code: snapshot_mismatch`. An intact symbol, a `CodeRef`
//! of another workspace and one of another repository are not listed; without imported code
//! the check says it cannot inspect and names nothing; the report writes no `changes` row.
//! Membership is the head's code view (spec 11 T17): a symbol removed at C2 is stale at a
//! head of C2 although C1's view still holds its row, and `remember` derives no key from it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use common::Scratch;
use kaban_api::{
    ApiConfig, ApiError, CodeRefWire, DoctorCheck, DoctorContext, KabanApi, RememberRequest,
};
use kaban_core::{
    Actor, CodeKind, CodeLayerInput, CodeNode, CommitSha, DatabaseFileModes, GraphStore,
    IngestStore, WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_policy::Policy;
use kaban_storage_engine::{LATEST_SCHEMA_VERSION, SqliteStore};
use serde_json::json;
use std::sync::Arc;

const REPO: &str = "kaban";
const COMMIT: &str = "1111111111111111111111111111111111111111";
/// The commit after [`COMMIT`] in the removal case.
const C2: &str = "2222222222222222222222222222222222222222";
const PATH: &str = "memmap.go";
const RENAMED_KEY: &str = "scip-go gomod github.com/spf13/afero . MemMapFs#Create().";
const INTACT_KEY: &str = "scip-go gomod github.com/spf13/afero . MemMapFs#OpenFile().";

fn context(s: &Scratch) -> DoctorContext {
    DoctorContext {
        files: DatabaseFileModes {
            db: DatabaseFileModes::OWNER_ONLY,
            wal: None,
            shm: None,
        },
        schema_version: LATEST_SCHEMA_VERSION,
        keys_dir: s.keys(),
        vacuum: false,
        allocator_adapter: None,
    }
}

/// The service over `store` bound to repository `repo`, its head pinned at [`COMMIT`].
fn api(store: &Arc<SqliteStore>, s: &Scratch, repo: &str) -> KabanApi {
    at_head(store, s, repo, COMMIT)
}

/// The service over `store` bound to repository `repo` with its head pinned at `head`.
fn at_head(store: &Arc<SqliteStore>, s: &Scratch, repo: &str, head: &str) -> KabanApi {
    KabanApi::with_config(
        Arc::clone(store) as Arc<dyn GraphStore>,
        Policy::from_file(Policy::parse(b"").unwrap(), "test".into()).unwrap(),
        store.signer(),
        ApiConfig {
            repo: Some(repo.into()),
            repo_root: Some(s.0.clone()),
            ..Default::default()
        },
    )
    .with_pinned_head(head)
}

/// Import [`COMMIT`] of `PATH` holding the symbols `keys` into the default workspace.
fn import(store: &SqliteStore, keys: &[&str]) {
    import_at(store, COMMIT, None, keys);
}

/// Import `commit` over `parent`'s view: `PATH` holding exactly the symbols `keys`, each
/// named by its key's last segment (`MemMapFs#Create().` is `Create`).
fn import_at(store: &SqliteStore, commit: &str, parent: Option<&str>, keys: &[&str]) {
    let node = |key: &str, kind: CodeKind| CodeNode {
        key: key.into(),
        kind,
        name: key
            .rsplit(['#', '.'])
            .find(|p| !p.is_empty())
            .unwrap_or(key)
            .trim_end_matches("()")
            .into(),
        label: "Method".into(),
        path: Some(PATH.into()),
        signature: None,
        doc: None,
        external: false,
        file: (kind != CodeKind::File).then(|| PATH.to_owned()),
        def: None,
        enclosing: None,
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        // a symbol's raw SCIP symbol at the view (its `scip:` ref)
        raw: (kind == CodeKind::Symbol).then(|| key.to_owned()),
        language: None,
        is_test: false,
    };
    let mut nodes = vec![node(PATH, CodeKind::File)];
    nodes.extend(keys.iter().map(|k| node(k, CodeKind::Symbol)));
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: REPO.into(),
        commit: CommitSha::parse(commit).unwrap(),
        parent: parent.map(|p| CommitSha::parse(p).unwrap()),
        committed_at_ms: 1_700_000_000_000,
        nodes,
        edges: Vec::new(),
        meta: Vec::new(),
    });
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

/// A `CodeRef` on `symbol` (`label` keeps the texts, and so the dedup keys, apart).
fn coderef(api: &KabanApi, label: &str, symbol: &str, workspace: Option<&str>) -> String {
    api.remember(RememberRequest {
        kind: "CodeRef".into(),
        text: format!("{label} {PATH} {symbol}"),
        workspace_id: workspace.map(str::to_owned),
        props: Some(json!({
            "repo": REPO, "commit": COMMIT, "tool": "fixture", "relative_path": PATH,
            "name_path": "MemMapFs/Create", "kind": "Method", "line": 7, "symbol": symbol,
            "snapshot_commit": COMMIT,
        })),
        ..Default::default()
    })
    .unwrap()
    .id
}

fn stale_check(api: &KabanApi, s: &Scratch) -> DoctorCheck {
    api.doctor(&context(s))
        .checks
        .into_iter()
        .find(|c| c.name == "stale_anchors")
        .expect("a stale_anchors check")
}

/// Rows of the tables a write would touch.
fn write_counts(s: &Scratch) -> [i64; 1] {
    let conn = rusqlite::Connection::open(s.db()).unwrap();
    ["changes"].map(|t| {
        conn.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
            .unwrap()
    })
}

#[test]
fn renamed_symbol_is_listed_stale_and_nothing_else_is() {
    let s = Scratch::new("doctor-snapshot", "renamed");
    let store = Arc::new(SqliteStore::open(&s.db(), &s.keys()).unwrap());
    let bound = api(&store, &s, REPO);
    let renamed = coderef(&bound, "renamed", RENAMED_KEY, None);
    let intact = coderef(&bound, "intact", INTACT_KEY, None);
    let foreign_ws = coderef(&bound, "foreign-ws", RENAMED_KEY, Some("elsewhere"));
    let foreign_repo = coderef(
        &api(&store, &s, "other-repo"),
        "foreign-repo",
        RENAMED_KEY,
        None,
    );

    // without imported code nothing is called renamed
    let before = write_counts(&s);
    let check = stale_check(&bound, &s);
    assert!(check.ok, "{check:?}");
    assert_eq!(
        check.detail, "cannot inspect: no code imported",
        "{check:?}"
    );
    assert_eq!(write_counts(&s), before, "doctor writes nothing");

    // the import after the rename holds the intact symbol only
    import(&store, &[INTACT_KEY]);
    let before = write_counts(&s);
    let check = stale_check(&bound, &s);
    assert!(check.ok, "a stale anchor is a fact, not damage: {check:?}");
    assert_eq!(
        check.detail,
        format!(
            "n: 1; snapshot: {COMMIT}; anchors: {renamed} code: snapshot_mismatch symbol: \
             {RENAMED_KEY}"
        ),
        "{check:?}"
    );
    for absent in [&intact, &foreign_ws, &foreign_repo] {
        assert!(
            !check.detail.contains(absent.as_str()),
            "{absent}: {check:?}"
        );
    }
    assert_eq!(write_counts(&s), before, "doctor writes nothing");
}

#[test]
fn symbol_removed_at_head_is_stale_and_not_derived() {
    let s = Scratch::new("doctor-snapshot", "removed");
    let store = Arc::new(SqliteStore::open(&s.db(), &s.keys()).unwrap());
    import_at(&store, COMMIT, None, &[RENAMED_KEY, INTACT_KEY]);
    import_at(&store, C2, Some(COMMIT), &[INTACT_KEY]);
    let at_c1 = at_head(&store, &s, REPO, COMMIT);
    let at_c2 = at_head(&store, &s, REPO, C2);
    let removed = coderef(&at_c2, "removed", RENAMED_KEY, None);
    coderef(&at_c2, "intact", INTACT_KEY, None);

    // C1's view still holds the symbol: nothing is stale at a head of C1
    assert_eq!(
        stale_check(&at_c1, &s).detail,
        format!("n: 0; snapshot: {COMMIT}")
    );
    // the head's view does not: the anchor is stale although C1's row remains
    let check = stale_check(&at_c2, &s);
    assert_eq!(
        check.detail,
        format!(
            "n: 1; snapshot: {C2}; anchors: {removed} code: snapshot_mismatch symbol: \
             {RENAMED_KEY}"
        ),
        "{check:?}"
    );

    // a name the head's view no longer defines derives no key
    let derive = |api: &KabanApi, name_path: &str| {
        api.remember(RememberRequest {
            kind: "Fact".into(),
            text: format!("a note on {name_path}"),
            refs: vec![CodeRefWire {
                repo: REPO.into(),
                commit: COMMIT.into(),
                tool: "manual".into(),
                relative_path: PATH.into(),
                name_path: Some(name_path.into()),
                kind: Some("Method".into()),
                ..Default::default()
            }],
            ..Default::default()
        })
    };
    match derive(&at_c2, "MemMapFs/Create") {
        Err(ApiError::Invalid(msg)) => assert_eq!(msg, "refs[].name_path: ambiguous_symbol"),
        other => panic!("a removed symbol must not resolve: {other:?}"),
    }
    assert!(derive(&at_c2, "MemMapFs/OpenFile").is_ok());
    assert!(derive(&at_c1, "MemMapFs/Create").is_ok());
}

/// Real store operations used by doctor and reindex, without the CLI adapter dependency.
struct TestCatalog(Arc<SqliteStore>);

impl kaban_api::CatalogMaintenance for TestCatalog {
    fn compact(
        &self,
        _: Option<&[kaban_core::CommitSha]>,
    ) -> Result<kaban_api::CompactReport, kaban_core::StoreError> {
        panic!("these tests inspect the store's complete compaction report directly")
    }
    fn recover(&self) -> Result<String, kaban_core::StoreError> {
        Ok(format!("{:?}", self.0.recover_catalog()?))
    }
    fn verify(&self) -> Result<kaban_api::CatalogVerify, kaban_core::StoreError> {
        let found = self.0.verify_catalog()?;
        Ok(kaban_api::CatalogVerify {
            inconsistencies: if found.inconsistencies() == 0 {
                Vec::new()
            } else {
                vec![format!("{found:?}")]
            },
            needs_reimport: found.needs_reimport,
            ..Default::default()
        })
    }
    fn status(&self) -> Result<kaban_api::CatalogStatus, kaban_core::StoreError> {
        Ok(kaban_api::CatalogStatus {
            refused_units: self.0.catalog_status()?.refused_units,
            ..Default::default()
        })
    }
    fn checkpoint_if_due(&self) -> Result<bool, kaban_core::StoreError> {
        Ok(self.0.checkpoint_if_due()?.is_some())
    }
    fn reindex_graph(&self) -> Result<(), kaban_core::StoreError> {
        self.0.reindex_graph()
    }
}

fn catalog_api(store: &Arc<SqliteStore>, catalog: kaban_core::config::CatalogCfg) -> KabanApi {
    KabanApi::with_config(
        store.clone(),
        Policy::empty(),
        store.signer(),
        ApiConfig {
            engine: Arc::new(kaban_core::config::EngineConfig {
                catalog,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .with_catalog(Arc::new(TestCatalog(store.clone())))
}

#[test]
fn doctor_retains_a_real_three_extent_fold_refusal_until_a_larger_budget_succeeds() {
    use kaban_core::config::{CatalogCfg, SealOps};
    use kaban_core::{Actor, IngestStore, NewNode, NodeId, Op, WorkspaceId, WriteBatch, WriteCtx};
    use kaban_storage_engine::{SkipReason, WorkKind};

    let s = Scratch::new("doctor-budget", "fold-retry");
    let policy = CatalogCfg {
        seal_ops: SealOps {
            graph: 1,
            ..Default::default()
        },
        fold_depth: 100,
        fold_delta_ratio: 100.0,
        checkpoint_interval_ms: 60_000,
        ..Default::default()
    };
    let store = SqliteStore::open(&s.db(), &s.keys())
        .unwrap()
        .with_catalog_config(policy.clone())
        .unwrap();
    let ids: Vec<_> = (0..300).map(|_| NodeId::new()).collect();
    let mut ops: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: "Fact".into(),
                text: format!("budget node {i}"),
                ..Default::default()
            },
        })
        .collect();
    for source in 0..300 {
        for offset in 1..=200 {
            ops.push(Op::UpsertEdge {
                src: ids[source].clone(),
                dst: ids[(source + offset) % 300].clone(),
                rel: "RELATES_TO".into(),
                props: None,
            });
        }
    }
    let write = |ops| {
        store
            .apply_batch(
                WriteBatch::new(WorkspaceId::default(), ops),
                &WriteCtx::new(WorkspaceId::default(), Actor::Agent),
            )
            .unwrap();
    };
    write(ops);
    store.reindex_graph().unwrap();
    for source in [0, 1] {
        write(vec![Op::UpsertEdge {
            src: ids[source].clone(),
            dst: ids[299].clone(),
            rel: "RELATES_TO".into(),
            props: None,
        }]);
        let sealed = store.compact().unwrap();
        assert!(
            sealed.published.iter().any(|u| u.kind == WorkKind::Seal),
            "{sealed:?}"
        );
    }
    let before = store.catalog_status().unwrap().classes;
    assert_eq!(
        before
            .iter()
            .filter(|c| c.class.starts_with("graph_"))
            .map(|c| c.live)
            .sum::<u64>(),
        3
    );
    let tight = CatalogCfg {
        maintenance_memory_mib: 16,
        fold_depth: 1,
        ..policy
    };
    let store = Arc::new(store.with_catalog_config(tight.clone()).unwrap());
    let api = catalog_api(&store, tight.clone());
    let refused = store.compact().unwrap();
    assert!(
        refused.pass_skipped.is_none(),
        "must reach the fold: {refused:?}"
    );
    assert_eq!(refused.refused_units, 1, "{refused:?}");
    assert!(refused.published.is_empty(), "{refused:?}");
    assert!(refused.skipped.iter().any(|u| u.kind == WorkKind::Fold
        && matches!(u.reason, SkipReason::Budget(e) if e.limit == kaban_core::query_budget::Limit::Memory)), "{refused:?}");
    assert_eq!(store.catalog_status().unwrap().classes, before);
    let check = api
        .doctor(&context(&s))
        .checks
        .into_iter()
        .find(|c| c.name == "catalog_budget")
        .unwrap();
    assert!(!check.ok, "{check:?}");
    assert!(
        check
            .detail
            .contains("1 units refused at the smallest size"),
        "{check:?}"
    );
    assert!(
        check.detail.contains("maintenance_memory_mib 16"),
        "{check:?}"
    );
    drop(api);
    drop(store);

    let ample = CatalogCfg {
        maintenance_memory_mib: 128,
        ..tight
    };
    let store = Arc::new(
        SqliteStore::open(&s.db(), &s.keys())
            .unwrap()
            .with_catalog_config(ample.clone())
            .unwrap(),
    );
    let api = catalog_api(&store, ample);
    let folded = store.compact().unwrap();
    assert!(
        folded.published.iter().any(|u| u.kind == WorkKind::Fold),
        "{folded:?}"
    );
    assert_eq!(store.catalog_status().unwrap().refused_units, 0);
    let check = api
        .doctor(&context(&s))
        .checks
        .into_iter()
        .find(|c| c.name == "catalog_budget")
        .unwrap();
    assert!(check.ok, "{check:?}");
    assert!(
        check.detail.contains("maintenance_memory_mib 128"),
        "{check:?}"
    );
}

#[test]
fn reindex_all_reports_both_classes_after_a_mixed_container_is_lost() {
    use kaban_api::{LinkRequest, ReindexTarget};
    use kaban_core::MemoryStore;
    use kaban_core::config::CatalogCfg;

    let s = Scratch::new("api-reindex", "lost-mixed");
    let store = Arc::new(SqliteStore::open(&s.db(), &s.keys()).unwrap());
    let api = catalog_api(&store, CatalogCfg::default());
    let alpha = api.remember(common::fact("zebra alpha")).unwrap().id;
    let beta = api.remember(common::fact("zebra beta")).unwrap().id;
    let link = |from, to| LinkRequest {
        from,
        to,
        rel: "RELATES_TO".into(),
        confidence: None,
        props: None,
    };
    api.link(link(alpha, beta.clone())).unwrap();
    assert!(api.reindex(ReindexTarget::Graph).unwrap().graph_rebuilt);
    assert_eq!(api.reindex(ReindexTarget::Text).unwrap().rows, Some(2));
    let pending = api.remember(common::fact("zebra pending")).unwrap().id;
    api.link(link(beta, pending)).unwrap();
    let rows = rusqlite::Connection::open(s.db()).unwrap();
    assert_eq!(
        rows.query_row(
            "SELECT class FROM cat_extent WHERE kbx_offset = 0",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "graph_base"
    );
    let hits = |store: &SqliteStore| {
        let mut ids: Vec<_> = store
            .recall(&kaban_core::RecallQuery {
                query: "zebra".into(),
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .map(|hit| hit.node.id)
            .collect();
        ids.sort();
        ids
    };
    let expected = hits(&store);
    assert_eq!(expected.len(), 3);
    drop(rows);
    drop(api);
    drop(store);
    std::fs::remove_file(s.0.join("kaban.kbx")).unwrap();
    let store = Arc::new(SqliteStore::open(&s.db(), &s.keys()).unwrap());
    let api = catalog_api(&store, CatalogCfg::default());
    let report = api.reindex(ReindexTarget::All).unwrap();
    assert_eq!(report.rows, Some(3));
    assert!(report.graph_rebuilt);
    assert_eq!(hits(&store), expected);
    let verified = store.verify_catalog().unwrap();
    assert_eq!(verified.inconsistencies(), 0, "{verified:?}");
}
