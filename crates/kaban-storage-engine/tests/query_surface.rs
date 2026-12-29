//! One main-view statement reads rows, text and graph at the same generation (QRY-01).

#![cfg(feature = "failpoints")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions

mod common;

use common::{Scratch, created, ctx, nid};
use kaban_core::{
    ForgetMode, IngestStore, MemoryStore, NewNode, NodeId, Op, QueryLimits, SchemaStore, SqlValue,
    Statement, ViewName, WorkspaceId, WriteBatch,
};
use kaban_storage_engine::SqliteStore;
use kaban_storage_engine::catalog_testing::{self, Window};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WRITER_DB: &str = "KABAN_QUERY_TEST_DB";
const WRITER_SOURCE: &str = "KABAN_QUERY_TEST_SOURCE";
const WRITER_TARGET: &str = "KABAN_QUERY_TEST_TARGET";
const WAIT: Duration = Duration::from_secs(10);
const CODE: &str = "code@0123456789abcdef0123456789abcdef01234567";

#[test]
fn the_ontology_used_at_prepare_time_belongs_to_the_pinned_transaction() {
    let scratch = Scratch::new("kaban-query", "ontology-pin");
    let reader = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let writer = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let fact = created(&reader, "Fact", "a quiet harbor").id;
    let mut def = reader
        .schema()
        .unwrap()
        .into_iter()
        .find(|d| d.name == "Entity")
        .unwrap();
    def.name = "Milestone".into();
    def.ns = None;
    def.builtin = false;
    def.declaration = kaban_core::TypeDeclaration::default();
    catalog_testing::set_failpoint(
        &reader,
        Window::ReaderInTransaction,
        Some(Arc::new(move || {
            writer.schema_extend(def.clone()).unwrap();
        })),
    );
    let statement = Statement {
        view: ViewName::Main,
        params: vec![SqlValue::Text(fact.clone())],
        sql: "SELECT f.id,m.declared_name FROM Fact f CROSS JOIN model() m WHERE f.id=?1
         AND m.kind='label' AND m.declared_name IN ('Fact','Milestone') AND m.column_name='id'
         ORDER BY m.declared_name"
            .into(),
    };
    let limits = QueryLimits::default();
    let held = reader.query(&statement, &limits);
    catalog_testing::set_failpoint(&reader, Window::ReaderInTransaction, None);
    let old = vec![SqlValue::Text(fact.clone()), SqlValue::Text("Fact".into())];
    assert_eq!(held.unwrap().rows, vec![old.clone()]);
    assert_eq!(
        reader.query(&statement, &limits).unwrap().rows,
        vec![
            old,
            vec![SqlValue::Text(fact), SqlValue::Text("Milestone".into())]
        ]
    );
}

const GROUPS: usize = 20;
const WRITES: usize = 3;
const READS: usize = 1000 / GROUPS;

fn stress_id(i: usize) -> NodeId {
    nid(&format!("018abcde-f012-7abc-8def-{i:012x}"))
}

fn stress_batch(store: &SqliteStore, db: &Path, view: &ViewName, source: &NodeId, i: usize) {
    let target = stress_id(i);
    let batch = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            Op::UpsertNode {
                id: target.clone(),
                node: NewNode {
                    kind: "Fact".into(),
                    text: format!("sandpiper{i}"),
                    ..Default::default()
                },
            },
            Op::UpsertEdge {
                src: source.clone(),
                dst: target.clone(),
                rel: "RELATES_TO".into(),
                props: None,
            },
        ],
    );
    catalog_testing::publish_code_batch(store, db, view, batch, source, &target, "RELATES_TO")
        .unwrap();
}

fn await_file(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < WAIT,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "child process for repeated snapshot comparisons"]
fn publish_overlapping_generations() {
    let Some(db) = std::env::var_os(WRITER_DB) else {
        return;
    };
    let db = Path::new(&db);
    let store = SqliteStore::open(db, &db.with_file_name("keys")).unwrap();
    let source = nid(&std::env::var(WRITER_SOURCE).unwrap());
    let code = CODE.parse().unwrap();
    for group in 0..GROUPS {
        await_file(&db.with_file_name(format!("start-{group}")));
        for offset in 1..=WRITES {
            std::thread::sleep(Duration::from_millis(1));
            let i = group * WRITES + offset;
            stress_batch(&store, db, &code, &source, i);
            std::fs::write(db.with_file_name(format!("committed-{i}")), []).unwrap();
        }
    }
}

#[test]
#[expect(
    clippy::print_stderr,
    reason = "record the two observed presence distributions"
)]
fn a_thousand_statements_per_view_agree_during_cross_process_publication() {
    let scratch = Scratch::new("kaban-query", "overlap");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let source = nid(&created(&store, "Fact", "a quiet harbor").id);
    let code: ViewName = CODE.parse().unwrap();
    stress_batch(&store, &scratch.db(), &code, &source, 0);
    let mut child = Writer(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "publish_overlapping_generations", "--ignored"])
            .env(WRITER_DB, scratch.db())
            .env(WRITER_SOURCE, source.as_str())
            .spawn()
            .unwrap(),
    );
    let limits = QueryLimits {
        time: WAIT,
        ..Default::default()
    };
    let mut commits_inside = [0; 2];
    let mut seen = [[0; 2]; 2];
    let mut sql = Statement {
        view: ViewName::Main,
        sql: "SELECT
       (SELECT id FROM nodes WHERE id=?1),
       (SELECT id FROM search(?2,1) WHERE id=?1),
       (SELECT id FROM expand(?3,'RELATES_TO',1,100) WHERE id=?1)"
            .into(),
        params: vec![],
    };
    for group in 0..GROUPS {
        let first = group * WRITES + 1;
        for step in 0..READS {
            // Alternate which view holds h while the child commits the first publication
            // of each group. The remaining publications race the following ordinary reads.
            for view in [group % 2, 1 - group % 2] {
                let held = step == 0 && view == group % 2;
                if held {
                    let start = scratch.db().with_file_name(format!("start-{group}"));
                    let published = scratch.db().with_file_name(format!("committed-{first}"));
                    catalog_testing::set_failpoint(
                        &store,
                        Window::ReaderInTransaction,
                        Some(Arc::new(move || {
                            std::fs::write(&start, []).unwrap();
                            await_file(&published);
                        })),
                    );
                }
                let target = match step % 5 {
                    0 => first,
                    1 => first + 1,
                    2 => first + 2,
                    3 => first - 1,
                    _ => first + WRITES,
                };
                sql.view = if view == 0 {
                    ViewName::Main
                } else {
                    code.clone()
                };
                let id = SqlValue::Text(stress_id(target).to_string());
                sql.params = vec![
                    id.clone(),
                    SqlValue::Text(format!("sandpiper{target}")),
                    SqlValue::Text(source.to_string()),
                ];
                let rows = store.query(&sql, &limits).unwrap().rows;
                if held {
                    catalog_testing::set_failpoint(&store, Window::ReaderInTransaction, None);
                    assert_eq!(
                        rows,
                        vec![vec![SqlValue::Null; 3]],
                        "view held before commit"
                    );
                    commits_inside[view] += 1;
                }
                let present = rows == vec![vec![id; 3]];
                assert!(
                    present || rows == vec![vec![SqlValue::Null; 3]],
                    "mixed generation {group}/{step}/{view}: {rows:?}"
                );
                if step == 0 && !held {
                    assert!(present, "the next snapshot must see the publication");
                }
                seen[view][usize::from(present)] += 1;
            }
        }
        await_file(
            &scratch
                .db()
                .with_file_name(format!("committed-{}", first + WRITES - 1)),
        );
    }
    let start = Instant::now();
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(start.elapsed() < WAIT);
        std::thread::sleep(Duration::from_millis(1));
    }
    eprintln!(
        "main and code [absent,present] {seen:?}, publications inside held statements {commits_inside:?}"
    );
    for (counts, commits) in seen.into_iter().zip(commits_inside) {
        assert_eq!(counts.iter().sum::<usize>(), 1000);
        assert!(counts.into_iter().all(|n| n > 0));
        assert_eq!(commits, GROUPS / 2);
    }
}

/// Keep a one-hit Rust search busy inside xFilter. Each pass reads the real pinned Tantivy
/// snapshot and checks the TVF's budget. The fixture signals only after a real hit is found.
struct RepeatedSearch {
    index: kaban_index_tantivy::TantivyIndex,
    entered: std::sync::mpsc::SyncSender<kaban_core::query_budget::QueryBudget>,
}
impl kaban_core::text_index::TextIndex for RepeatedSearch {
    fn search(
        &self,
        at: &kaban_core::text_index::TextSnapshot<'_>,
        q: &kaban_core::text_index::TextQuery<'_>,
        budget: &kaban_core::query_budget::QueryBudget,
    ) -> kaban_core::Result<kaban_core::text_index::Searched> {
        use kaban_core::text_index::{Searched, TextIndex};
        let mut answer = TextIndex::search(&self.index, at, q, budget)?;
        assert!(matches!(&answer,Searched::Hits{hits,..} if hits.len()==1));
        self.entered.send(budget.clone()).unwrap();
        // Only the request's budget ends the loop; the bound keeps a broken check from hanging.
        let start = Instant::now();
        while start.elapsed() < WAIT * 3 {
            budget.check()?;
            answer = TextIndex::search(&self.index, at, q, budget)?;
        }
        Ok(answer)
    }
}

#[test]
#[expect(
    clippy::print_stderr,
    reason = "record live per-request charges before and after the final store handle closes"
)]
fn stopping_a_one_row_rust_scan_by_any_limit_releases_a_waiting_checkpoint() {
    let scratch = Scratch::new("kaban-query", "cancel-checkpoint");
    let writer = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let target = created(&writer, "Fact", "orangelark").id;
    let (entered, started) = std::sync::mpsc::sync_channel(1);
    let index = kaban_index_tantivy::TantivyIndex::new(
        &kaban_core::shipped::resolved().unwrap(),
        &kaban_core::config::Recall::default(),
    );
    let reader = SqliteStore::open(&scratch.db(), &scratch.keys())
        .unwrap()
        .with_text_index(Box::new(RepeatedSearch { index, entered }));
    let sql = Statement {
        view: ViewName::Main,
        sql: "SELECT id FROM search('orangelark',1) LIMIT 1".into(),
        params: vec![],
    };
    let limits = QueryLimits {
        time: WAIT * 2,
        ..Default::default()
    };
    // QRY-06, C8: each way a request is stopped inside the Rust loop, the limit it names, the
    // request's own deadline, and whether it stops within the waiting checkpoint's short tick.
    // The deadline row leaves time to reach the checkpoint wait, so its tick gives up first;
    // every row then needs a fresh checkpoint to drain the whole WAL.
    let stops = [
        ("cancelled", WAIT * 2, true),
        ("time", WAIT / 2, false),
        ("memory_bytes", WAIT * 2, true),
        ("cancelled", WAIT * 2, true),
    ];
    let neighbor = Statement {
        sql: "SELECT id FROM nodes WHERE id=?1".into(),
        params: vec![SqlValue::Text(target.clone())],
        view: ViewName::Main,
    };
    let mut closed = Vec::new();
    let mut maximum_pending = None;
    for (stop, time, prompt) in stops {
        let execution = kaban_core::QueryExecution::new(QueryLimits { time, ..limits });
        let cancel = execution.budget().clone();
        std::thread::scope(|threads| {
            let read = threads.spawn(|| reader.query_with_execution(&sql, execution));
            let inside = started.recv_timeout(WAIT).unwrap();
            let tick = threads.spawn(|| catalog_testing::checkpoint_tick(&writer).unwrap());
            let marker = scratch.0.join("kaban.kbx.pins").join("admission.pending");
            let start = Instant::now();
            while !marker.exists() {
                assert!(
                    !tick.is_finished() && start.elapsed() < WAIT,
                    "checkpoint never waited behind the query"
                );
                std::thread::yield_now();
            }
            assert!(inside.live_bytes() > 0);
            match stop {
                "cancelled" => cancel.cancel(),
                // Any charge past the ceiling is the request's memory refusal.
                "memory_bytes" => assert!(inside.reserve(u64::MAX).is_err()),
                _ => {}
            }
            let result = read.join().unwrap();
            let checkpoint = tick.join().unwrap();
            assert!(
                matches!(
                    &result,
                    Err(kaban_core::StoreError::QueryLimit { limit, .. }) if *limit == stop
                ),
                "{stop}: {result:?}"
            );
            let after = catalog_testing::checkpoint_tick(&writer).unwrap();
            let checked = if prompt {
                vec![checkpoint, after]
            } else {
                vec![after]
            };
            for checkpoint in checked {
                assert!(
                    checkpoint.drained && checkpoint.backfilled,
                    "{stop}: {checkpoint:?}"
                );
                assert_eq!(checkpoint.checkpointed_frames, checkpoint.wal_frames);
            }
            assert_eq!(inside.live_bytes(), cancel.live_bytes());
        });
        closed.push(cancel);
        let execution = kaban_core::QueryExecution::new(limits);
        let success = execution.budget().clone();
        let watch = success.clone();
        catalog_testing::set_failpoint(
            &reader,
            Window::ReaderInTransaction,
            Some(Arc::new(move || {
                assert!(watch.live_bytes() > 0);
                watch.check().unwrap();
            })),
        );
        assert_eq!(
            reader
                .query_with_execution(&neighbor, execution)
                .unwrap()
                .rows,
            vec![vec![SqlValue::Text(target.clone())]]
        );
        catalog_testing::set_failpoint(&reader, Window::ReaderInTransaction, None);
        success.check().unwrap();
        closed.push(success);
        let live: Vec<_> = closed
            .iter()
            .map(kaban_core::query_budget::QueryBudget::live_bytes)
            .collect();
        let total = live.iter().sum::<u64>();
        eprintln!("closed request budgets with store handles open: {live:?}");
        assert!(
            total <= *maximum_pending.get_or_insert(total),
            "closed requests accumulated live bytes: {live:?}"
        );
    }
    let request = kaban_core::QueryExecution::new(limits);
    request.budget().cancel();
    assert!(matches!(
        reader.query_with_execution(&sql, request),
        Err(kaban_core::StoreError::QueryLimit {
            limit: "cancelled",
            ..
        })
    ));
    // SQLite's Unix VFS may retain a deferred fd while other handles on the inode hold
    // locks. The allocation stays charged to its creator until the final handle releases it.
    drop(reader);
    drop(writer);
    let live: Vec<_> = closed
        .iter()
        .map(kaban_core::query_budget::QueryBudget::live_bytes)
        .collect();
    eprintln!("closed request budgets after last store handle: {live:?}");
    assert_eq!(live, vec![0; closed.len()]);
}

struct Writer(Child);

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Both publications use the same process entry point and atomic node/text/edge batch.
fn publish(db: &Path, source: &NodeId, target: &NodeId) {
    publish_in(db, source, target, "main", true);
}

fn publish_in(db: &Path, source: &NodeId, target: &NodeId, view: &str, reclaim: bool) {
    let mut child = Writer(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "publish_query_target",
                "--ignored",
                "--nocapture",
            ])
            .env(WRITER_DB, db)
            .env(WRITER_SOURCE, source.as_str())
            .env(WRITER_TARGET, target.as_str())
            .env("KABAN_QUERY_TEST_VIEW", view)
            .env("KABAN_QUERY_TEST_RECLAIM", if reclaim { "1" } else { "0" })
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success(), "query fixture writer exited {status}");
            return;
        }
        assert!(started.elapsed() < WAIT, "query fixture writer timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "child process for the query snapshot regression"]
fn publish_query_target() {
    let Some(db) = std::env::var_os(WRITER_DB) else {
        return;
    };
    let db = Path::new(&db);
    let store = SqliteStore::open(db, &db.with_file_name("keys")).unwrap();
    let source = nid(&std::env::var(WRITER_SOURCE).unwrap());
    let target = nid(&std::env::var(WRITER_TARGET).unwrap());
    let mut ops = vec![Op::UpsertNode {
        id: target.clone(),
        node: NewNode {
            kind: "Fact".into(),
            text: format!("amberfinch {target}"),
            ..Default::default()
        },
    }];
    let view = std::env::var("KABAN_QUERY_TEST_VIEW")
        .unwrap()
        .parse()
        .unwrap();
    if view == ViewName::Main {
        ops.push(Op::UpsertEdge {
            src: source,
            dst: target,
            rel: "RELATES_TO".into(),
            props: None,
        });
        store
            .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
            .unwrap();
    } else {
        let generation = catalog_testing::publish_code_batch(
            &store,
            db,
            &view,
            WriteBatch::new(WorkspaceId::default(), ops),
            &source,
            &target,
            "RELATES_TO",
        )
        .unwrap();
        std::fs::write(
            db.with_file_name(format!("generation-{target}")),
            generation.to_string(),
        )
        .unwrap();
    }
    if std::env::var("KABAN_QUERY_TEST_RECLAIM").unwrap() == "1" {
        catalog_testing::reclaim(&store).unwrap();
    }
}

#[test]
fn a_main_statement_keeps_rows_search_and_expand_at_its_snapshot() {
    let scratch = Scratch::new("kaban-query", "main-snapshot");
    let reader = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let source = nid(&created(&reader, "Fact", "a quiet harbor").id);
    let known = NodeId::new();
    let late = NodeId::new();
    publish(&scratch.db(), &source, &known);
    assert!(reader.get(&known, false).unwrap().is_some());
    assert!(reader.get(&late, false).unwrap().is_none());

    let statement = triple(ViewName::Main, &source, &known, &late);
    let limits = QueryLimits {
        time: WAIT * 2,
        ..Default::default()
    };
    let db = scratch.db();
    let late_id = late.clone();
    catalog_testing::set_failpoint(
        &reader,
        Window::ReaderInTransaction,
        Some(Arc::new(move || publish(&db, &source, &late_id))),
    );
    let pinned = reader.query(&statement, &limits);
    catalog_testing::set_failpoint(&reader, Window::ReaderInTransaction, None);
    assert_presence(pinned, &reader, &statement, &limits, &known, &late);
}

fn triple(view: ViewName, source: &NodeId, known: &NodeId, late: &NodeId) -> Statement {
    Statement {
        view,
        sql: "WITH targets(ord, target) AS (VALUES (1, ?2), (2, ?3))
              SELECT (SELECT n.id FROM nodes n WHERE n.id = targets.target),
                     (SELECT s.id FROM search('amberfinch', 10) s WHERE s.id = targets.target),
                     (SELECT e.id FROM expand(?1, 'RELATES_TO', 1, 10) e WHERE e.id = targets.target)
              FROM targets ORDER BY ord"
            .into(),
        params: [source, known, late]
            .map(|id| SqlValue::Text(id.to_string()))
            .into(),
    }
}

fn assert_presence(
    pinned: kaban_core::Result<kaban_core::RowSet>,
    reader: &SqliteStore,
    statement: &Statement,
    limits: &QueryLimits,
    known: &NodeId,
    late: &NodeId,
) {
    let present = |id: &NodeId| vec![SqlValue::Text(id.to_string()); 3];
    assert_eq!(
        pinned
            .map(|result| result.rows)
            .map_err(|err| err.to_string()),
        Ok(vec![present(known), vec![SqlValue::Null; 3]]),
        "the held main statement must return the known node only across rows, search and expand"
    );
    assert_eq!(
        reader.query(statement, limits).unwrap().rows,
        vec![present(known), present(late)],
        "the next main statement must see the committed node through all three paths"
    );
}

#[test]
#[expect(
    clippy::print_stderr,
    reason = "record the candidate and both child commit generations"
)]
fn a_named_code_view_uses_h_after_locking_g_and_ignores_h_plus_one() {
    let scratch = Scratch::new("kaban-query", "code-snapshot");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let source = nid(&created(&store, "Fact", "a quiet harbor").id);
    let g = catalog_testing::with_snapshot(
        &store,
        &kaban_core::query_budget::QueryBudget::new(1 << 20, Some(WAIT)),
        |view| Ok(view.generation()),
    )
    .unwrap();
    let known = NodeId::new();
    let late = NodeId::new();
    for (window, target, reclaim) in [
        (Window::ReaderLocked, known.clone(), false),
        (Window::ReaderInTransaction, late.clone(), true),
    ] {
        let db = scratch.db();
        let src = source.clone();
        catalog_testing::set_failpoint(
            &store,
            window,
            Some(Arc::new(move || {
                publish_in(&db, &src, &target, CODE, reclaim);
            })),
        );
    }
    let limits = QueryLimits {
        time: WAIT * 2,
        ..Default::default()
    };
    let mut sql = triple(CODE.parse().unwrap(), &source, &known, &late);
    let pinned = store.query(&sql, &limits);
    catalog_testing::set_failpoint(&store, Window::ReaderLocked, None);
    catalog_testing::set_failpoint(&store, Window::ReaderInTransaction, None);
    assert_eq!(catalog_testing::pin_retries(&store), 0);
    assert_presence(pinned, &store, &sql, &limits, &known, &late);
    let committed = |target: &NodeId| {
        std::fs::read_to_string(scratch.0.join(format!("generation-{target}")))
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let h = committed(&known);
    let later = committed(&late);
    assert!(g < h);
    assert_eq!(h + 1, later);
    eprintln!("candidate {g}, snapshot {h}, later commit {later}");
    sql.view = ViewName::Main;
    let rows = store.query(&sql, &limits).unwrap().rows;
    assert_eq!(rows.len(), 2);
    for (row, target) in rows.into_iter().zip([known, late]) {
        let id = SqlValue::Text(target.to_string());
        assert_eq!(row, vec![id.clone(), id, SqlValue::Null]);
    }
    sql.sql = "EXPLAIN QUERY PLAN SELECT id FROM expand(?1,'RELATES_TO',1,10)".into();
    sql.params.truncate(1);
    sql.view = CODE.parse().unwrap();
    let plan = store.query(&sql, &limits).unwrap();
    assert!(
        plan.rows
            .iter()
            .flatten()
            .any(|v| matches!(v,SqlValue::Text(s) if s.contains("VIRTUAL TABLE INDEX"))),
        "{plan:?}"
    );
    sql.view = "code@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        .parse()
        .unwrap();
    assert!(
        matches!(store.query(&sql,&limits),Err(kaban_core::StoreError::QueryRefused{construct,..}) if construct=="view")
    );
}

fn main_query(
    store: &SqliteStore,
    sql: &str,
    params: Vec<SqlValue>,
) -> kaban_core::Result<kaban_core::RowSet> {
    let statement = Statement {
        view: ViewName::Main,
        sql: sql.into(),
        params,
    };
    let limits = QueryLimits {
        time: WAIT,
        ..Default::default()
    };
    store.query(&statement, &limits)
}

/// GRA-04, QRY-09: `expand` checks its cap and depth before it looks at the graph, so an
/// unknown source cannot turn a bad request into an empty success; an unknown relation is
/// refused by name.
#[test]
fn expand_refuses_bad_caps_depths_and_unknown_relations_before_graph_lookups() {
    let scratch = Scratch::new("kaban-query", "expand-bounds");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let known = nid(&created(&store, "Fact", "a quiet harbor").id);
    let unknown = SqlValue::Text(NodeId::new().to_string());
    let run = |src: &SqlValue, rels: &str, depth: i64, cap: i64| {
        main_query(
            &store,
            &format!("SELECT id FROM expand(?1,'{rels}',{depth},{cap})"),
            vec![src.clone()],
        )
    };

    let over = run(&unknown, "RELATES_TO", 1, 1501);
    assert!(
        matches!(
            over,
            Err(kaban_core::StoreError::QueryLimit {
                limit: "cap",
                value: 1501
            })
        ),
        "{over:?}"
    );
    assert_eq!(
        run(&unknown, "RELATES_TO", 1, 1500).unwrap().rows,
        Vec::<Vec<SqlValue>>::new()
    );
    for (depth, cap, construct) in [(1, 0, "cap"), (1, -1, "cap"), (0, 10, "depth")] {
        let refused = run(&unknown, "RELATES_TO", depth, cap);
        assert!(
            matches!(&refused, Err(kaban_core::StoreError::QueryRefused { construct: c, .. }) if c == construct),
            "depth {depth} cap {cap}: {refused:?}"
        );
    }
    let src = SqlValue::Text(known.to_string());
    let unknown_rel = run(&src, "RELATES_TO,NO_SUCH_REL", 1, 10);
    assert!(
        matches!(&unknown_rel, Err(kaban_core::StoreError::QueryRefused { reason, .. }) if reason.contains("NO_SUCH_REL")),
        "{unknown_rel:?}"
    );
}

/// GRA-07, REC-02: `search` cuts its top k among tied scores by public `NodeId`, so two stores
/// holding the same public records in different local orders return the same rows, also when
/// the ties run past the 1500-row ceiling (QRY-09).
#[test]
fn search_breaks_score_ties_by_public_node_id_whatever_the_local_order() {
    for (name, reversed, matches, k) in [
        ("ties-reverse", true, 6, 3),
        ("ties-forward", false, 6, 3),
        ("ties-ceiling", true, 1501, 1500),
    ] {
        let ids: Vec<NodeId> = (0..matches).map(|_| NodeId::new()).collect();
        let mut want: Vec<_> = ids.iter().map(ToString::to_string).collect();
        want.sort();
        want.truncate(k);
        let want: Vec<_> = want
            .into_iter()
            .map(|id| vec![SqlValue::Text(id)])
            .collect();
        let scratch = Scratch::new("kaban-query", name);
        let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
        // New ids sort by creation, so the reverse insertion gives local ids the opposite order.
        let mut order = ids;
        if reversed {
            order.reverse();
        }
        let ops = order
            .into_iter()
            .map(|id| Op::UpsertNode {
                id,
                node: NewNode {
                    kind: "Fact".into(),
                    text: "lanternfly".into(),
                    ..Default::default()
                },
            })
            .collect();
        store
            .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
            .unwrap();
        let statement = Statement {
            view: ViewName::Main,
            sql: format!("SELECT id FROM search('lanternfly', {k})"),
            params: vec![],
        };
        let limits = QueryLimits {
            time: WAIT,
            rows: 1500,
            ..Default::default()
        };
        let found = store.query(&statement, &limits).unwrap();
        assert_eq!(found.rows, want, "{name}");
        assert!(found.truncated, "{name}: {matches} matches cut to {k}");
    }
}

/// QRY-06: a tie group longer than one page is read pass by pass, and that reading is charged
/// to the request: at the least budget (to 1 KiB) that answers a one-page search of the same
/// store, the tied search is refused by `memory_bytes`; a sufficient budget gets its winners.
#[test]
fn a_tie_group_read_over_many_pages_is_charged_to_the_memory_budget() {
    let scratch = Scratch::new("kaban-query", "ties-memory");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let (ties, k) = (200, 3);
    let ids: Vec<NodeId> = (0..ties).map(|_| NodeId::new()).collect();
    let texts = ids.iter().map(|_| "lanternfly").chain(["mothwing"; 2]);
    let ops = ids
        .iter()
        .cloned()
        .chain([NodeId::new(), NodeId::new()])
        .zip(texts)
        .map(|(id, text)| Op::UpsertNode {
            id,
            node: NewNode {
                kind: "Fact".into(),
                text: text.into(),
                ..Default::default()
            },
        })
        .collect();
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
    let search = |q: &str, memory_bytes: u64| {
        let statement = Statement {
            view: ViewName::Main,
            sql: format!("SELECT id FROM search('{q}', {k})"),
            params: vec![],
        };
        let limits = QueryLimits {
            time: WAIT,
            memory_bytes,
            ..Default::default()
        };
        store.query(&statement, &limits)
    };
    let (mut short, mut enough) = (1_u64 << 10, 1_u64 << 30);
    while enough - short > 1 << 10 {
        let mid = short.midpoint(enough);
        if search("mothwing", mid).is_ok() {
            enough = mid;
        } else {
            short = mid;
        }
    }
    let tight = search("lanternfly", enough);
    assert!(
        matches!(
            tight,
            Err(kaban_core::StoreError::QueryLimit {
                limit: "memory_bytes",
                ..
            })
        ),
        "{enough}: {tight:?}"
    );
    let mut want: Vec<_> = ids.iter().map(ToString::to_string).collect();
    want.sort();
    let want: Vec<_> = want
        .into_iter()
        .take(k)
        .map(|id| vec![SqlValue::Text(id)])
        .collect();
    assert_eq!(search("lanternfly", 1 << 30).unwrap().rows, want);
}

/// GRA-08: `expand` reports every edge it met next to the nodes, a cycle's back-edge included,
/// at a `code@` view where per-commit relations have no row view.
#[test]
fn expand_reports_a_cycle_back_edge_at_a_code_view() {
    let scratch = Scratch::new("kaban-query", "code-cycle");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let a = nid(&created(&store, "Fact", "cycle start").id);
    let b = nid(&created(&store, "Fact", "cycle end").id);
    let view: ViewName = CODE.parse().unwrap();
    for (src, dst) in [(&a, &b), (&b, &a)] {
        catalog_testing::publish_code_batch(
            &store,
            &scratch.db(),
            &view,
            WriteBatch::new(WorkspaceId::default(), vec![]),
            src,
            dst,
            "RELATES_TO",
        )
        .unwrap();
    }
    store.forget(&a, ForgetMode::Tombstone, &ctx()).unwrap();
    let statement = Statement {
        view,
        sql: "SELECT kind, from_id, id, rel, depth FROM expand(?1,'RELATES_TO',2,10)".into(),
        params: vec![SqlValue::Text(a.to_string())],
    };
    let limits = QueryLimits {
        time: WAIT,
        ..Default::default()
    };
    let text = |s: &str| SqlValue::Text(s.into());
    let rows = store
        .query(&statement, &limits)
        .map(|r| r.rows)
        .map_err(|e| e.to_string());
    assert_eq!(
        rows,
        Ok(vec![
            vec![
                text("node"),
                SqlValue::Null,
                text(b.as_str()),
                SqlValue::Null,
                SqlValue::Integer(1)
            ],
            vec![
                text("edge"),
                text(a.as_str()),
                text(b.as_str()),
                text("RELATES_TO"),
                SqlValue::Null
            ],
            vec![
                text("edge"),
                text(b.as_str()),
                text(a.as_str()),
                text("RELATES_TO"),
                SqlValue::Null
            ],
        ])
    );
}

#[test]
fn scalar_graph_functions_treat_a_tombstone_as_an_unknown_node_at_main() {
    let scratch = Scratch::new("kaban-query", "graph-tombstone");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let src = nid(&created(&store, "Fact", "source").id);
    let dst = nid(&created(&store, "Fact", "destination").id);
    store
        .link(&src, &dst, "RELATES_TO", None, None, &ctx())
        .unwrap();
    store.forget(&src, ForgetMode::Tombstone, &ctx()).unwrap();

    let unknown = NodeId::new();
    for sql in [
        "SELECT degree FROM degree(?1, 'RELATES_TO', 'out')",
        "SELECT score FROM clustering(?1, 'RELATES_TO')",
    ] {
        let rows = |id: &NodeId| {
            main_query(&store, sql, vec![SqlValue::Text(id.to_string())])
                .unwrap()
                .rows
        };
        let absent = rows(&unknown);
        assert!(absent.is_empty(), "{sql}");
        assert_eq!(rows(&src), absent, "{sql}");
    }
}

/// GRA-01, REC-02, GRA-07: every graph function is a table function taking and returning
/// public `NodeId`s. Each row is one SQL call and the same call made on the graph engine
/// directly at the same snapshot, its local ids mapped to `NodeId`s. The fixture's local ids run
/// opposite to its `NodeId`s, so a tie broken by local id would show. Caps that cut, parameters
/// out of range and missing arguments are refused by name, never answered with empty rows.
#[test]
#[allow(clippy::many_single_char_names, clippy::float_cmp)] // fixture names; same-engine scores
fn every_graph_function_answers_as_the_engine_does_in_public_node_ids() {
    use kaban_index_graph as g;
    type Rows = Vec<Vec<SqlValue>>;
    let scratch = Scratch::new("kaban-query", "graph-functions");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let mut ids: Vec<NodeId> = (0..6).map(|_| NodeId::new()).collect();
    ids.sort();
    let ops = ids
        .iter()
        .rev()
        .map(|id| Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: "Fact".into(),
                text: "graph fixture".into(),
                ..Default::default()
            },
        })
        .collect();
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
    // a -> b -> c -> d with a cheaper a -> b -> c than a -> c; e -> f apart.
    let [a, b, c, d, e, f] = <[NodeId; 6]>::try_from(ids).unwrap();
    for (src, dst, confidence) in [
        (&a, &b, 0.5),
        (&a, &c, 2.0),
        (&b, &c, 0.5),
        (&c, &d, 1.0),
        (&e, &f, 1.0),
    ] {
        store
            .link(src, dst, "RELATES_TO", Some(confidence), None, &ctx())
            .unwrap();
    }
    let rels = "'RELATES_TO'";
    let caps = g::Caps { depth: 3, rows: 10 };
    let (a, b, c, d, e) = (a.as_str(), b.as_str(), c.as_str(), d.as_str(), e.as_str());
    let budget = || kaban_core::query_budget::QueryBudget::new(u64::MAX, Some(WAIT));
    let cases: Vec<(String, Rows)> = catalog_testing::with_main_graph(&store, &budget(), |m| {
        let v = m.view();
        let sel = g::RelSelection::only(vec![m.rel("RELATES_TO").unwrap()]);
        let order = m.order()?;
        let at = |id: &str| m.local(&nid(id)).unwrap().unwrap();
        let id = |n: g::LocalId| SqlValue::Text(m.node_id(n).unwrap().unwrap().to_string());
        let int = |n: u64| SqlValue::Integer(i64::try_from(n).unwrap());
        let reached = |r: g::Charged<g::Reached>| -> Rows {
            let r = r.value();
            r.nodes
                .iter()
                .map(|&(n, depth)| vec![id(n), int(u64::from(depth))])
                .collect()
        };
        let ids = |ns: &[g::LocalId]| -> Rows { ns.iter().map(|&n| vec![id(n)]).collect() };
        let steps = |ns: &[g::LocalId]| -> Rows {
            (0..).zip(ns).map(|(i, &n)| vec![id(n), int(i)]).collect()
        };
        let ranked = |r: g::Charged<g::Ranked>| -> Rows {
            r.value()
                .rows
                .iter()
                .map(|&(n, s)| vec![id(n), SqlValue::Real(s)])
                .collect()
        };
        let b0 = budget();
        let p = g::RankParams::default();
        let w = g::weighted_shortest_path(v, at(a), at(c), &sel, caps, &*order, &b0)
            .unwrap()
            .unwrap();
        let (cost, path) = w.value();
        #[allow(clippy::cast_precision_loss)] // a small fixture cost
        let cost = SqlValue::Real(*cost as f64 / 1e6);
        let weighted: Rows = steps(path)
            .into_iter()
            .map(|mut row| {
                row.push(cost.clone());
                row
            })
            .collect();
        let nodes = "WHERE kind = 'node'";
        Ok(vec![
            (
                format!("SELECT id, depth FROM expand('{a}', {rels}, 3, 10) {nodes}"),
                reached(g::expand(v, &[at(a)], &sel, g::Direction::Out, caps, &b0).unwrap()),
            ),
            (
                format!("SELECT id, depth FROM expand('{a},{e}', {rels}, 1, 10) {nodes}"),
                reached(
                    g::expand(
                        v,
                        &[at(a), at(e)],
                        &sel,
                        g::Direction::Out,
                        g::Caps { depth: 1, rows: 10 },
                        &b0,
                    )
                    .unwrap(),
                ),
            ),
            (
                format!("SELECT id, depth FROM closure('{a}', {rels}, 3, 10) {nodes}"),
                reached(g::closure(v, &[at(a)], &sel, caps, &b0).unwrap()),
            ),
            (
                format!("SELECT id, depth FROM reverse_closure('{d}', {rels}, 3, 10) {nodes}"),
                reached(g::reverse_closure(v, &[at(d)], &sel, caps, &b0).unwrap()),
            ),
            (
                format!(
                    "SELECT id, depth FROM time_window_expand('{a}', {rels}, 0, {}, 3, 10) {nodes}",
                    i64::MAX
                ),
                reached(
                    g::time_window_expand(v, &[at(a)], &sel, (0, i64::MAX), caps, &b0).unwrap(),
                ),
            ),
            (
                format!("SELECT reachable FROM reachable('{a}', '{d}', {rels}, 3, 10)"),
                vec![vec![int(u64::from(
                    g::reachable(v, at(a), at(d), &sel, caps, &b0).unwrap(),
                ))]],
            ),
            (
                format!("SELECT id, step FROM shortest_path('{a}', '{d}', {rels}, 3, 10)"),
                steps(
                    g::shortest_path(v, at(a), at(d), &sel, caps, &b0)
                        .unwrap()
                        .unwrap()
                        .value(),
                ),
            ),
            (
                format!(
                    "SELECT id, step, cost FROM weighted_shortest_path('{a}', '{c}', {rels}, 3, 10)"
                ),
                weighted,
            ),
            (
                format!("SELECT id FROM meet('{a}', '{b}', {rels}, 3, 10)"),
                ids(g::meet(v, at(a), at(b), &sel, caps, &b0).unwrap().value()),
            ),
            (
                format!("SELECT id FROM common_neighbours('{a}', '{b}', {rels}, 'both')"),
                ids(
                    g::common_neighbours(v, at(a), at(b), &sel, g::Direction::Both, &b0)
                        .unwrap()
                        .value(),
                ),
            ),
            (
                format!("SELECT degree FROM degree('{c}', {rels}, 'in')"),
                vec![vec![int(u64::from(
                    g::degree(v, at(c), &sel, g::Direction::In, &b0).unwrap(),
                ))]],
            ),
            (
                format!("SELECT id, position FROM topo_order('{a}', {rels}, 3, 10)"),
                steps(g::topo_order(v, &[at(a)], &sel, caps, &b0).unwrap().value()),
            ),
            (
                format!("SELECT id, component FROM wcc({rels}, 10)"),
                g::wcc(v, &sel, g::RowCap(10), &b0)
                    .unwrap()
                    .value()
                    .rows
                    .iter()
                    .map(|&(n, root)| vec![id(n), id(root)])
                    .collect(),
            ),
            (
                format!("SELECT id, score FROM pagerank({rels}, 10)"),
                ranked(g::pagerank(v, &sel, p, &*order, g::RowCap(10), &b0).unwrap()),
            ),
            (
                format!("SELECT id, score FROM ppr('{a}', {rels}, 10)"),
                ranked(g::ppr(v, &[at(a)], &sel, p, &*order, g::RowCap(10), &b0).unwrap()),
            ),
            (
                format!("SELECT score FROM jaccard('{a}', '{b}', {rels})"),
                vec![vec![SqlValue::Real(
                    g::jaccard(v, at(a), at(b), &sel, &b0).unwrap(),
                )]],
            ),
            (
                format!("SELECT score FROM adamic_adar('{a}', '{b}', {rels})"),
                vec![vec![SqlValue::Real(
                    g::adamic_adar(v, at(a), at(b), &sel, &b0).unwrap(),
                )]],
            ),
            (
                format!("SELECT count FROM triangle_count({rels}, 10)"),
                vec![vec![int(
                    g::triangle_count(v, &sel, g::RowCap(10), &b0).unwrap()
                )]],
            ),
            (
                format!("SELECT score FROM clustering('{a}', {rels})"),
                vec![vec![SqlValue::Real(
                    g::clustering(v, at(a), &sel, &b0).unwrap(),
                )]],
            ),
        ])
    })
    .unwrap();
    let mut wrong = Vec::new();
    for (sql, want) in &cases {
        let got = main_query(&store, sql, vec![]).map(|r| r.rows);
        if !matches!(&got, Ok(rows) if rows == want) || want.is_empty() {
            wrong.push(format!("{sql}\n  want {want:?}\n  got  {got:?}"));
        }
    }
    // Equal PageRank scores come out by ascending public NodeId.
    let pagerank = &cases
        .iter()
        .find(|(sql, _)| sql.contains("pagerank"))
        .unwrap()
        .1;
    for pair in pagerank.windows(2) {
        if let ([SqlValue::Text(x), SqlValue::Real(s)], [SqlValue::Text(y), SqlValue::Real(t)]) =
            (&pair[0][..], &pair[1][..])
            && s == t
        {
            assert!(x < y, "tie {x} {y}");
        }
    }
    // A cap that cuts the answer, a parameter out of range, a direction and a missing cap.
    for (sql, construct) in [
        (
            format!("SELECT id FROM shortest_path('{a}', '{d}', {rels}, 1, 10)"),
            "depth",
        ),
        (
            format!("SELECT count FROM triangle_count({rels}, 2)"),
            "cap",
        ),
        (
            format!("SELECT id FROM time_window_expand('{a}', {rels}, 5, 4, 3, 10)"),
            "window",
        ),
        (
            format!("SELECT degree FROM degree('{c}', {rels}, 'sideways')"),
            "dir",
        ),
        (
            format!("SELECT id FROM time_window_expand('{a}', {rels}, 'x', 4, 3, 10)"),
            "since",
        ),
        (format!("SELECT id FROM pagerank({rels})"), "cap"),
    ] {
        let got = main_query(&store, &sql, vec![]);
        if !matches!(&got, Err(kaban_core::StoreError::QueryRefused { construct: c, .. }) if c == construct)
        {
            wrong.push(format!("{sql}\n  want refused {construct}\n  got  {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Declared labels named `Node` and `Edge` are legal and their views must not shadow the
/// stored tables the graph functions read for the public tie order.
#[test]
fn a_scored_graph_query_answers_with_labels_named_node_and_edge_declared() {
    let scratch = Scratch::new("kaban-query", "graph-shadow");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let entity = store
        .schema()
        .unwrap()
        .into_iter()
        .find(|d| d.name == "Entity")
        .unwrap();
    for name in ["Node", "Edge"] {
        let mut def = entity.clone();
        def.name = name.into();
        def.ns = None;
        def.builtin = false;
        def.declaration = kaban_core::TypeDeclaration::default();
        store.schema_extend(def).unwrap();
    }
    let a = nid(&created(&store, "Fact", "a quiet harbor").id);
    let b = nid(&created(&store, "Fact", "a far lighthouse").id);
    store
        .link(&a, &b, "RELATES_TO", None, None, &ctx())
        .unwrap();
    let ranked = main_query(&store, "SELECT id FROM pagerank('RELATES_TO', 10)", vec![]);
    assert!(matches!(&ranked, Ok(r) if r.rows.len() == 2), "{ranked:?}");
}
