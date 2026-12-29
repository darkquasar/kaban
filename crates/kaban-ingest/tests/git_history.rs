//! The git history producer (spec 11 T19 step 2a): Commit and Hunk rows with `IN_COMMIT`,
//! `PARENT` and `TOUCHES`, on the three-commit fixture `fixtures/git/make.sh`, with the code
//! views built by hand (no SCIP): `alpha` and `beta` at lines 0-2 and 4-6, one line lower at
//! the third commit.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::Scratch;
use kaban_core::git::GIT_CANDIDATES;
use kaban_core::process::{Exec, InheritedFds};
use kaban_core::{
    Actor, ChangeLogStore, CodeKind, CodeLayerInput, CodeNode, CodeRange, CommitSha, GraphStore,
    IngestStore, NodeId, TraverseDirection, TraverseQuery, WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_ingest::{HistoryRepo, HistoryReport, index_history};
use kaban_policy::Policy;
use kaban_store_sqlite::SqliteStore;

const REPO: &str = "fixture-repo";
const DB_ENV: &str = "KABAN_GIT_HISTORY_DB";

fn git() -> PathBuf {
    GIT_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .expect("a git at a fixed location")
}

/// The fixture repository in `s` and its three commits, oldest first.
fn fixture(s: &Scratch) -> (PathBuf, Vec<String>) {
    let repo = s.path().join("repo");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/git/make.sh");
    let status = Command::new("/bin/sh")
        .arg(script)
        .arg(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    let out = Command::new(git())
        .args([
            "-C",
            repo.to_str().unwrap(),
            "rev-list",
            "--reverse",
            "HEAD",
        ])
        .output()
        .unwrap();
    let shas = String::from_utf8(out.stdout).unwrap();
    (repo, shas.lines().map(str::to_owned).collect())
}

/// Refuses paths naming `secretword`, masks `redactme`.
fn policy() -> Policy {
    let rules = b"words:\n  - {term: secretword, action: reject, id: path-word}\n  - {term: redactme, action: redact, id: subject-word}\n";
    Policy::from_file(Policy::parse(rules).unwrap(), "history".into()).unwrap()
}

fn ctx() -> WriteCtx {
    WriteCtx::new(WorkspaceId::default(), Actor::Agent)
}

fn open(db: &Path) -> Arc<SqliteStore> {
    Arc::new(SqliteStore::open(db, &db.with_extension("keys")).unwrap())
}

/// Import the hand-built code view of `sha`: `alpha` and `beta` in `src/lib.rs`, shifted down
/// by `shift` lines, `beta` ending at `beta_end` (before the shift).
fn import_view(store: &SqliteStore, sha: &str, shift: u32, beta_end: u32) {
    let node = |key: &str, enclosing: Option<(u32, u32)>| CodeNode {
        key: key.into(),
        kind: if enclosing.is_some() {
            CodeKind::Symbol
        } else {
            CodeKind::File
        },
        name: key.into(),
        label: if enclosing.is_some() {
            "Function"
        } else {
            "File"
        }
        .into(),
        path: Some("src/lib.rs".into()),
        signature: None,
        doc: None,
        external: false,
        file: enclosing.map(|_| "src/lib.rs".to_owned()),
        def: enclosing.map(|(sl, _)| CodeRange {
            sl: sl + shift,
            sc: 0,
            el: sl + shift,
            ec: 1,
        }),
        enclosing: enclosing.map(|(sl, el)| CodeRange {
            sl: sl + shift,
            sc: 0,
            el: el + shift,
            ec: 1,
        }),
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        raw: enclosing.map(|_| format!("raw {key}")),
        language: None,
        is_test: false,
    };
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: REPO.into(),
        commit: CommitSha::parse(sha).unwrap(),
        parent: None,
        committed_at_ms: 1_700_000_000_000,
        nodes: vec![
            node("src/lib.rs", None),
            node("alpha", Some((0, 2))),
            node("beta", Some((4, beta_end))),
        ],
        edges: Vec::new(),
        meta: Vec::new(),
    });
    store.apply_batch(batch, &ctx()).unwrap();
}

fn index(store: &Arc<SqliteStore>, repo: &Path, range: &str) -> HistoryReport {
    let git = git();
    let admit = move || Some(Exec::Path(git.clone()));
    let repo = HistoryRepo {
        root: repo,
        repo_id: REPO,
        admit: &admit,
        inherited_fds: InheritedFds::Tolerate,
    };
    let store: Arc<dyn GraphStore> = store.clone();
    index_history(&store, &policy(), &repo, range, &ctx()).unwrap()
}

/// What the store holds: commit subjects by sha, hunk paths, and `(src kind, rel, dst name)`
/// for every edge out of a commit or hunk (`dst name`: a symbol's name, else the dst kind).
struct Facts {
    commits: Vec<(String, String)>,
    hunks: Vec<String>,
    edges: Vec<(String, String, String)>,
}

fn facts(store: &dyn GraphStore) -> Facts {
    let ws = WorkspaceId::default();
    let list = |kind| store.list_nodes(kind, ws.as_str(), 0, 500).unwrap();
    let (commit_rows, hunk_rows) = (list("git:Commit"), list("git:Hunk"));
    let mut commits: Vec<_> = commit_rows
        .iter()
        .map(|n| (n.props["sha"].as_str().unwrap().to_owned(), n.text.clone()))
        .collect();
    commits.sort();
    let mut hunks: Vec<_> = hunk_rows
        .iter()
        .map(|n| n.props["path"].as_str().unwrap().to_owned())
        .collect();
    hunks.sort();
    let starts: Vec<NodeId> = commit_rows
        .iter()
        .chain(&hunk_rows)
        .map(|n| NodeId::parse(&n.id).unwrap())
        .collect();
    let mut edges = Vec::new();
    if !starts.is_empty() {
        let graph = store
            .traverse(&TraverseQuery {
                start_ids: starts,
                direction: TraverseDirection::Out,
                limit: 500,
                ..TraverseQuery::default()
            })
            .unwrap();
        let kind = |id: &str| {
            graph
                .nodes
                .iter()
                .find(|n| n.id == id)
                .map(|n| (n.kind.clone(), n.text.clone()))
        };
        for e in &graph.edges {
            let (src_kind, _) = kind(&e.src).unwrap();
            let (dst_kind, dst_text) = kind(&e.dst).unwrap();
            let dst = if dst_kind == "code:Symbol" {
                dst_text
            } else {
                dst_kind
            };
            edges.push((src_kind, e.rel.clone(), dst));
        }
    }
    edges.sort();
    Facts {
        commits,
        hunks,
        edges,
    }
}

fn count(f: &Facts, rel: &str) -> usize {
    f.edges
        .iter()
        .filter(|e| e.1 == format!("git:{rel}"))
        .count()
}

#[test]
fn history_writes_gated_commits_hunks_and_innermost_touches_and_reruns_add_only() {
    let s = Scratch::new("kaban-git-history", "records");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    import_view(&store, &shas[0], 0, 6);
    import_view(&store, &shas[1], 0, 6);

    let report = index(&store, &repo, "HEAD");
    assert_eq!(report.commits, shas, "every commit, oldest first");
    assert_eq!(
        report.without_view,
        [shas[2].clone()],
        "reported, not an error"
    );
    assert_eq!((report.hunks, report.paths_refused), (6, 1));
    assert_eq!(report.failed, Vec::<(String, String)>::new());

    let first = facts(store.as_ref());
    // the redacted word is masked, the refused path never stored
    assert_eq!(first.commits.len(), 3);
    let third = &first.commits.iter().find(|c| c.0 == shas[2]).unwrap().1;
    assert!(
        third.starts_with("Empty beta") && !third.contains("redactme"),
        "{third}"
    );
    assert_eq!(
        first.hunks,
        [
            "docs/notes.md",
            "docs/notes.md",
            "src/lib.rs",
            "src/lib.rs",
            "src/lib.rs",
            "src/lib.rs"
        ]
    );
    assert_eq!(count(&first, "IN_COMMIT"), 6);
    assert_eq!(count(&first, "PARENT"), 2);
    // the root's hunk holds alpha and beta, the second commit's touches alpha once
    let touches: Vec<_> = first
        .edges
        .iter()
        .filter(|e| e.1 == "git:TOUCHES")
        .map(|e| e.2.as_str())
        .collect();
    assert_eq!(touches, ["alpha", "alpha", "beta"]);

    // a rerun writes nothing
    let head = store.changes_head().unwrap();
    assert_eq!(index(&store, &repo, "HEAD"), report);
    assert_eq!(store.changes_head().unwrap(), head, "a rerun is a no-op");

    // the third commit's view arrives later: the pure deletion anchors on beta's surviving
    // lines, the header line outside any symbol touches nothing, no older fact is lost
    import_view(&store, &shas[2], 1, 5);
    let again = index(&store, &repo, "HEAD");
    assert_eq!(again.without_view, Vec::<String>::new());
    let second = facts(store.as_ref());
    let touches: Vec<_> = second
        .edges
        .iter()
        .filter(|e| e.1 == "git:TOUCHES")
        .map(|e| e.2.as_str())
        .collect();
    assert_eq!(touches, ["alpha", "alpha", "beta", "beta"]);
    assert!(first.edges.iter().all(|e| second.edges.contains(e)));
}

#[test]
fn parent_joins_two_commits_whichever_arrives_second() {
    let s = Scratch::new("kaban-git-history", "parent");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));

    let only_second = format!("{}..{}", shas[0], shas[1]);
    assert_eq!(
        index(&store, &repo, &only_second).commits,
        [shas[1].clone()]
    );
    assert_eq!(
        count(&facts(store.as_ref()), "PARENT"),
        0,
        "the parent is not stored yet"
    );

    assert_eq!(index(&store, &repo, &shas[0]).commits, [shas[0].clone()]);
    let f = facts(store.as_ref());
    assert_eq!(f.commits.len(), 2);
    assert_eq!(
        count(&f, "PARENT"),
        1,
        "the child stored first is joined when its parent arrives"
    );
}

/// Another process opening the database sees a finished run's rows at once (amendment 5).
#[test]
fn another_process_sees_the_history_at_once() {
    let s = Scratch::new("kaban-git-history", "process");
    let (repo, _) = fixture(&s);
    let db = s.path().join("kaban.db");
    let store = open(&db);
    index(&store, &repo, "HEAD");

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "history_reader_role", "--ignored", "--nocapture"])
        .env(DB_ENV, &db)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the reader process ran past 60 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "the reader process saw {status}");
}

/// Role of [`another_process_sees_the_history_at_once`]: run only as its child.
#[test]
#[ignore = "child role of another_process_sees_the_history_at_once"]
fn history_reader_role() {
    let db = PathBuf::from(std::env::var_os(DB_ENV).expect("run as a child role"));
    let f = facts(open(&db).as_ref());
    assert_eq!(
        (f.commits.len(), f.hunks.len(), count(&f, "PARENT")),
        (3, 6, 2)
    );
}
