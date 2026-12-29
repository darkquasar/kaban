//! The git history producer (spec 11 T19 steps 2a and 2b): Commit and Hunk rows with
//! `IN_COMMIT`, `PARENT` and `TOUCHES`, and the Markdown hunks' history documents with
//! `CHANGES`, chunk `TOUCHES` and `MENTIONS`, on the three-commit fixture `fixtures/git/make.sh`,
//! with the code views built by hand (no SCIP): `alpha_fn` and `BetaFn` at lines 0-2 and 4-6, one
//! line lower at the third commit, and `returns`, a plain word no Markdown mention may name.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::Scratch;
use kaban_core::config::Gazetteer;
use kaban_core::git::GIT_CANDIDATES;
use kaban_core::process::{Exec, InheritedFds};
use kaban_core::{
    Actor, ChangeLogStore, CodeKind, CodeLayerInput, CodeNode, CodeRange, CommitSha, ForgetMode,
    GraphStore, IngestStore, Lifecycle, MemoryStore, NewNode, NodeId, Op, QueryLimits, RecallQuery,
    SqlValue, Statement, TraverseDirection, TraverseQuery, ViewName, WorkspaceId, WriteBatch,
    WriteCtx,
};
use kaban_ingest::{
    HistoryRepo, HistoryReport, IngestError, SourceId, WalkConfig, build_dictionary, document_id,
    documents_resource, gate_path, index_history, index_status,
};
use kaban_policy::Policy;
use kaban_storage_engine::SqliteStore;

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

/// Import the hand-built code view of `sha`: `alpha_fn` and `BetaFn` in `src/lib.rs`, shifted down
/// by `shift` lines, `BetaFn` ending at `beta_end` (before the shift), and `returns` far below.
fn import_view(store: &SqliteStore, sha: &str, shift: u32, beta_end: u32) {
    import_view_with(store, sha, shift, beta_end, &[]);
}

/// [`import_view`] plus a symbol named `alpha_fn` under each key of `homonyms`.
fn import_view_with(store: &SqliteStore, sha: &str, shift: u32, beta_end: u32, homonyms: &[&str]) {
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
        nodes: [
            node("src/lib.rs", None),
            node("alpha_fn", Some((0, 2))),
            node("BetaFn", Some((4, beta_end))),
            node("returns", Some((100, 101))),
        ]
        .into_iter()
        .chain(homonyms.iter().map(|key| CodeNode {
            name: "alpha_fn".into(),
            ..node(key, Some((200, 201)))
        }))
        .collect(),
        edges: Vec::new(),
        meta: Vec::new(),
    });
    store.apply_batch(batch, &ctx()).unwrap();
}

fn index(store: &Arc<SqliteStore>, repo: &Path, range: &str) -> HistoryReport {
    try_index(store, repo, REPO, range).unwrap()
}

/// [`index`] as the repository `repo_id`.
fn try_index(
    store: &Arc<SqliteStore>,
    repo: &Path,
    repo_id: &str,
    range: &str,
) -> Result<HistoryReport, IngestError> {
    index_in(store, repo, repo_id, range, &ctx())
}

/// [`try_index`] writing under `ctx`.
fn index_in(
    store: &Arc<SqliteStore>,
    repo: &Path,
    repo_id: &str,
    range: &str,
    ctx: &WriteCtx,
) -> Result<HistoryReport, IngestError> {
    let git = git();
    let admit = move || Some(Exec::Path(git.clone()));
    let repo = HistoryRepo {
        root: repo,
        repo_id,
        admit: &admit,
        inherited_fds: InheritedFds::Tolerate,
        // as the CLI reads it: the catalog's one-repository binding
        code_bound: store.code_repository_is(repo_id).unwrap() == Some(true),
    };
    let signer = store.signer();
    let store: Arc<dyn GraphStore> = store.clone();
    index_history(&store, &policy(), signer.as_ref(), &repo, range, ctx)
}

/// `git <args>` in `repo` with the fixture's identity and no user or system configuration.
fn git_in(repo: &Path, args: &[&str]) {
    let status = Command::new(git())
        .current_dir(repo)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// The sha of `HEAD` in `repo`.
fn head(repo: &Path) -> String {
    let out = Command::new(git())
        .current_dir(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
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
        third.starts_with("Empty BetaFn") && !third.contains("redactme"),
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
    // the root's hunk holds alpha_fn and BetaFn, the second commit's touches alpha_fn once
    let touches: Vec<_> = first
        .edges
        .iter()
        .filter(|e| e.1 == "git:TOUCHES" && e.2 != "Chunk")
        .map(|e| e.2.as_str())
        .collect();
    assert_eq!(touches, ["BetaFn", "alpha_fn", "alpha_fn"]);

    // a rerun writes nothing
    let head = store.changes_head().unwrap();
    assert_eq!(index(&store, &repo, "HEAD"), report);
    assert_eq!(store.changes_head().unwrap(), head, "a rerun is a no-op");

    // the third commit's view arrives later: the pure deletion anchors on BetaFn's surviving
    // lines, the header line outside any symbol touches nothing, no older fact is lost
    import_view(&store, &shas[2], 1, 5);
    let again = index(&store, &repo, "HEAD");
    assert_eq!(again.without_view, Vec::<String>::new());
    let second = facts(store.as_ref());
    let touches: Vec<_> = second
        .edges
        .iter()
        .filter(|e| e.1 == "git:TOUCHES" && e.2 != "Chunk")
        .map(|e| e.2.as_str())
        .collect();
    assert_eq!(touches, ["BetaFn", "BetaFn", "alpha_fn", "alpha_fn"]);
    assert!(first.edges.iter().all(|e| second.edges.contains(e)));
}

/// The texts of the chunks the `docs/notes.md` hunk starting at new-side line `new_start`
/// touches.
fn touched_chunks(store: &dyn GraphStore, new_start: u64) -> Vec<String> {
    let ws = WorkspaceId::default();
    let hunks = store.list_nodes("git:Hunk", ws.as_str(), 0, 500).unwrap();
    let hunk = hunks
        .iter()
        .find(|h| h.props["path"] == "docs/notes.md" && h.props["new_start"] == new_start)
        .expect("the Markdown hunk");
    let graph = store
        .traverse(&TraverseQuery {
            start_ids: vec![NodeId::parse(&hunk.id).unwrap()],
            rels: vec!["git:TOUCHES".into()],
            direction: TraverseDirection::Out,
            ..TraverseQuery::default()
        })
        .unwrap();
    let mut texts: Vec<_> = graph
        .nodes
        .iter()
        .filter(|n| n.kind == "Chunk")
        .map(|n| n.text.clone())
        .collect();
    texts.sort();
    texts
}

/// Every `MENTIONS` edge as `(chunk text, symbol name, producer, method, score)`, sorted.
fn mentions(store: &SqliteStore) -> Vec<(String, String, String, String, String)> {
    let statement = Statement {
        sql: "SELECT src, dst, producer, method, score FROM edges WHERE rel = 'MENTIONS'".into(),
        params: Vec::new(),
        view: ViewName::Main,
    };
    let set = store.query(&statement, &QueryLimits::default()).unwrap();
    let cell = |c: &SqlValue| match c {
        SqlValue::Text(t) => t.clone(),
        other => format!("{other:?}"),
    };
    let text = |id: &SqlValue| {
        let id = NodeId::parse(&cell(id)).unwrap();
        store.get(&id, false).unwrap().unwrap().text
    };
    let mut out: Vec<_> = set
        .rows
        .iter()
        .map(|r| {
            (
                text(&r[0]),
                text(&r[1]),
                cell(&r[2]),
                cell(&r[3]),
                cell(&r[4]),
            )
        })
        .collect();
    out.sort();
    out
}

/// Each Markdown version is prepared and chunked under the path's one history document: the
/// commit `CHANGES` it, each hunk `TOUCHES` the chunks its new-side lines fall in, and each
/// chunk `MENTIONS` the view's symbols it names by an identifier-like word (step 2b).
#[test]
fn markdown_hunks_write_history_chunks_changes_touches_and_mentions() {
    let s = Scratch::new("kaban-git-history", "docs");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    import_view(&store, &shas[0], 0, 6);
    import_view(&store, &shas[1], 0, 6);
    import_view(&store, &shas[2], 1, 5);

    let report = index(&store, &repo, "HEAD");
    assert_eq!(report.documents_skipped, 0);
    let ws = WorkspaceId::default();
    let history_docs = store
        .query(
            &Statement {
                sql: "SELECT DISTINCT dst FROM \"git:CHANGES\"".into(),
                params: Vec::new(),
                view: ViewName::Main,
            },
            &QueryLimits::default(),
        )
        .unwrap();
    let paths: Vec<_> = history_docs
        .rows
        .iter()
        .map(|r| match &r[0] {
            SqlValue::Text(id) => store.get(&NodeId::parse(id).unwrap(), false).unwrap(),
            other => panic!("{other:?}"),
        })
        .map(|d| d.unwrap().text)
        .collect();
    assert_eq!(
        paths,
        ["docs/notes.md"],
        "one history document, the refused path none"
    );
    let f = facts(store.as_ref());
    let changes: Vec<_> = f.edges.iter().filter(|e| e.1 == "git:CHANGES").collect();
    assert_eq!(
        changes.len(),
        2,
        "both Markdown commits change it: {changes:?}"
    );
    assert!(
        changes
            .iter()
            .all(|e| e.0 == "git:Commit" && e.2 == "Document")
    );

    // one chunk per version: the first version's, then the second's with the added line
    let mut chunks: Vec<_> = store
        .list_nodes("Chunk", ws.as_str(), 0, 50)
        .unwrap()
        .into_iter()
        .map(|c| c.text)
        .collect();
    chunks.sort();
    let (k2, k3) = (
        "alpha_fn returns ten.".to_owned(),
        "alpha_fn returns ten.\nBetaFn returns nothing.".to_owned(),
    );
    assert_eq!(chunks, [k2.clone(), k3.clone()]);
    assert_eq!(touched_chunks(store.as_ref(), 1), std::slice::from_ref(&k2));
    assert_eq!(touched_chunks(store.as_ref(), 4), std::slice::from_ref(&k3));

    // S5's names only, snake `alpha_fn` and camel `BetaFn` (a separator or capital makes the
    // pattern specific: score 6000 over one target), never the plain word `returns` the chunks
    // also hold
    let m = |chunk: &str, symbol: &str, score: &str| {
        let (producer, method) = ("git_history".to_owned(), "symbol".to_owned());
        (
            chunk.to_owned(),
            symbol.to_owned(),
            producer,
            method,
            format!("Real({score})"),
        )
    };
    assert_eq!(
        mentions(&store),
        [
            m(&k2, "alpha_fn", "0.6"),
            m(&k3, "BetaFn", "0.6"),
            m(&k3, "alpha_fn", "0.6")
        ]
    );

    // a rerun writes nothing
    let head = store.changes_head().unwrap();
    assert_eq!(index(&store, &repo, "HEAD"), report);
    assert_eq!(store.changes_head().unwrap(), head, "a rerun is a no-op");
    let docs = store.list_nodes("Document", ws.as_str(), 0, 50).unwrap();
    assert!(docs.is_empty(), "a history version is not a live document");
}

/// A history run writes its documents under their own source: the live Document of the same
/// path, ingested from the working tree, keeps its row and its chunks (Q5), and the live reads
/// (status, document listing, gazetteer dictionary) see no history row.
#[test]
fn history_documents_leave_the_live_document_untouched() {
    let rig = common::real::rig("kaban-git-history", "live");
    let (repo, _) = fixture(&rig.root);
    let mut cfg = WalkConfig::new(repo.clone());
    cfg.roots = vec![repo.join("docs")];
    rig.run_with(&cfg);
    let path = gate_path(&Policy::empty(), "docs/notes.md").unwrap();
    let live = document_id(&SourceId::new(&WorkspaceId::default(), &path));
    let row = |id: &NodeId| {
        let node = rig.store.get(id, false).unwrap();
        node.map(|n| serde_json::to_value(n).unwrap())
    };
    let before = row(&live).expect("the live document");
    let ws = WorkspaceId::default();
    let live_reads = || {
        let store = rig.store.as_ref();
        let dictionary =
            build_dictionary(store, &ws, &Policy::empty(), &Gazetteer::default()).unwrap();
        (
            index_status(store, &ws).unwrap(),
            documents_resource(store, &ws, 0, 50).unwrap(),
            dictionary.fingerprint().to_owned(),
        )
    };
    let reads = live_reads();

    index(&rig.store, &repo, "HEAD");

    assert_eq!(live_reads(), reads, "the live reads count no history row");

    assert_eq!(
        row(&live).as_ref(),
        Some(&before),
        "the live Document is untouched"
    );
    for chunk in before["props"]["chunk_ids"].as_array().unwrap() {
        let chunk = NodeId::parse(chunk.as_str().unwrap()).unwrap();
        assert!(row(&chunk).is_some(), "a live chunk stays live");
    }
    let notes = rig
        .store
        .list_nodes("Document", ws.as_str(), 0, 50)
        .unwrap()
        .into_iter()
        .filter(|d| d.text == "docs/notes.md")
        .count();
    assert_eq!(notes, 1, "the live document only");
}

/// What a reader can still find of `docs/notes.md`: the history documents a commit `CHANGES`,
/// the path's chunk texts, the `MENTIONS` edges, the hunks' chunk `TOUCHES` and the recall hits
/// carrying its first version's text.
fn notes_readable(store: &SqliteStore) -> (usize, Vec<String>, usize, usize, usize) {
    let ws = WorkspaceId::default();
    let changed = store
        .query(
            &Statement {
                sql: "SELECT DISTINCT dst FROM \"git:CHANGES\"".into(),
                params: Vec::new(),
                view: ViewName::Main,
            },
            &QueryLimits::default(),
        )
        .unwrap()
        .rows
        .len();
    let mut chunks: Vec<_> = store
        .list_nodes("Chunk", ws.as_str(), 0, 500)
        .unwrap()
        .into_iter()
        .filter(|c| c.props["path"] == "docs/notes.md")
        .map(|c| c.text)
        .collect();
    chunks.sort();
    let touches = facts(store)
        .edges
        .iter()
        .filter(|e| e.1 == "git:TOUCHES" && e.2 == "Chunk")
        .count();
    let recalled = store
        .recall(&RecallQuery {
            query: "returns ten".to_owned(),
            limit: 50,
            ..RecallQuery::default()
        })
        .unwrap()
        .iter()
        .filter(|h| h.node.text.contains("returns ten"))
        .count();
    (changed, chunks, mentions(store).len(), touches, recalled)
}

/// The ids in the first column of `sql`'s rows.
fn ids(store: &SqliteStore, sql: &str) -> Vec<String> {
    let statement = Statement {
        sql: sql.into(),
        params: Vec::new(),
        view: ViewName::Main,
    };
    let set = store.query(&statement, &QueryLimits::default()).unwrap();
    set.rows
        .iter()
        .map(|r| match &r[0] {
            SqlValue::Text(t) => t.clone(),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// The ids of the nodes `PART_OF` `dst`.
fn parts(store: &SqliteStore, dst: &str) -> Vec<String> {
    ids(
        store,
        &format!("SELECT src FROM edges WHERE rel = 'PART_OF' AND dst = '{dst}'"),
    )
}

/// Forgetting a path removes every history version of it with its live Document (owner
/// decision 2026-12-29), in every repository of the workspace: no history document, chunk
/// (later versions' and archived ones too), chunk `TOUCHES`, `MENTIONS` or recall hit of the path
/// is readable, and no later history run writes them again, neither over the same range, nor
/// over a range with a newer version of the path, nor a first run of another repository. A
/// history batch that `CHANGES` the forgotten path writes nothing. Another path's live Document
/// and a node with an authored `PART_OF` to a history Section are untouched.
#[test]
fn forgetting_a_path_removes_its_history_and_later_runs_do_not_restore_it() {
    let rig = common::real::rig_on_disk("kaban-git-history", "forget", Policy::empty());
    let (repo, shas) = fixture(&rig.root);
    std::fs::write(repo.join("docs/other.md"), "# Other\n\nkept as it is.\n").unwrap();
    let mut cfg = WalkConfig::new(repo.clone());
    cfg.roots = vec![repo.join("docs")];
    rig.run_with(&cfg);
    import_view(&rig.store, &shas[0], 0, 6);
    import_view(&rig.store, &shas[1], 0, 6);
    import_view(&rig.store, &shas[2], 1, 5);
    let other = document_id(&SourceId::new(
        &WorkspaceId::default(),
        &gate_path(&Policy::empty(), "docs/other.md").unwrap(),
    ));
    let other_row = || serde_json::to_value(rig.store.get(&other, false).unwrap()).unwrap();
    let other_before = other_row();
    assert!(!other_before.is_null(), "the other live document");

    // the first version only: the third commit's newer version comes later
    index(&rig.store, &repo, &shas[1]);
    let (changed, chunks, mentions, touches, recalled) = notes_readable(&rig.store);
    assert_eq!(changed, 1, "the history document before the forget");
    assert_eq!(
        chunks,
        [
            "alpha_fn returns ten.",
            "alpha_fn returns ten.\nBetaFn returns nothing."
        ],
        "the history chunk and the live chunk before the forget"
    );
    assert!(mentions > 0 && touches > 0 && recalled > 0);
    // a second repository holds both versions, the later one's chunk under new ids
    let second = try_index(&rig.store, &repo, "second-repo", "HEAD").unwrap();
    assert!(second.failed.is_empty(), "{:?}", second.failed);
    let (changed, chunks, ..) = notes_readable(&rig.store);
    assert_eq!(changed, 2, "one history document per repository");
    assert_eq!(chunks.len(), 4, "{chunks:?}");
    let sections: Vec<String> = ids(&rig.store, "SELECT DISTINCT dst FROM \"git:CHANGES\"")
        .iter()
        .flat_map(|d| parts(&rig.store, d))
        .collect();
    let later = sections
        .iter()
        .flat_map(|s| parts(&rig.store, s))
        .map(|c| NodeId::parse(&c).unwrap())
        .find(|c| {
            let text = rig.store.get(c, false).unwrap().unwrap().text;
            text.contains("BetaFn")
        })
        .expect("the later version's history chunk");
    // an archived history chunk stays readable by id until the forget
    rig.store
        .forget(&later, ForgetMode::Archive, &ctx())
        .unwrap();
    assert!(rig.store.get(&later, false).unwrap().is_some());
    // an unrelated node with an authored PART_OF to a history Section
    let unrelated = NodeId::new();
    let authored = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            Op::UpsertNode {
                id: unrelated.clone(),
                node: NewNode {
                    kind: "Fact".into(),
                    text: "an unrelated fact".into(),
                    ..NewNode::default()
                },
            },
            Op::UpsertEdge {
                src: unrelated.clone(),
                dst: NodeId::parse(&sections[0]).unwrap(),
                rel: "PART_OF".into(),
                props: None,
            },
        ],
    );
    rig.store.apply_batch(authored, &ctx()).unwrap();

    kaban_ingest::forget_document(
        rig.store.as_ref(),
        &Policy::empty(),
        &ctx(),
        "docs/notes.md",
    )
    .unwrap();
    assert!(
        rig.store
            .get(&unrelated, false)
            .unwrap()
            .is_some_and(|n| n.lifecycle == Lifecycle::Active),
        "a node with an authored PART_OF to a history Section is not forgotten"
    );
    assert!(
        rig.store.get(&later, false).unwrap().is_none(),
        "the archived history chunk is not readable after the forget"
    );
    let gone = (0, Vec::<String>::new(), 0, 0, 0);
    assert_eq!(
        notes_readable(&rig.store),
        gone,
        "no version of the forgotten path is readable"
    );

    index(&rig.store, &repo, &shas[1]);
    assert_eq!(notes_readable(&rig.store), gone, "a rerun restores nothing");
    let report = index(&rig.store, &repo, "HEAD");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(
        notes_readable(&rig.store),
        gone,
        "a newer version of the forgotten path is not written"
    );
    let third = try_index(&rig.store, &repo, "third-repo", "HEAD").unwrap();
    assert!(third.failed.is_empty(), "{:?}", third.failed);
    assert_eq!(
        notes_readable(&rig.store),
        gone,
        "a first run of another repository does not restore the forgotten path"
    );
    // a history batch checked before the forget and written after it writes nothing
    let (commit, version) = (NodeId::new(), NodeId::new());
    let late = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            Op::UpsertNode {
                id: commit.clone(),
                node: NewNode {
                    kind: "git:Commit".into(),
                    text: "late".into(),
                    ..NewNode::default()
                },
            },
            Op::UpsertNode {
                id: version.clone(),
                node: NewNode {
                    kind: "Document".into(),
                    text: "docs/notes.md".into(),
                    props: Some(serde_json::json!({"path": "docs/notes.md"})),
                    ..NewNode::default()
                },
            },
            Op::UpsertEdge {
                src: commit,
                dst: version.clone(),
                rel: "git:CHANGES".into(),
                props: Some(serde_json::json!({"producer": "git_history"})),
            },
        ],
    );
    let report = rig.store.apply_history_batch(late, &ctx()).unwrap();
    assert_eq!(report.stale_source, 1, "{report:?}");
    assert!(rig.store.get(&version, true).unwrap().is_none());
    // the last upsert of a version decides its path (review CF-Md4)
    let (commit, version) = (NodeId::new(), NodeId::new());
    let document = |path: &str| Op::UpsertNode {
        id: version.clone(),
        node: NewNode {
            kind: "Document".into(),
            text: path.into(),
            props: Some(serde_json::json!({ "path": path })),
            ..NewNode::default()
        },
    };
    let commit_node = |id: &NodeId| Op::UpsertNode {
        id: id.clone(),
        node: NewNode {
            kind: "git:Commit".into(),
            text: "late".into(),
            ..NewNode::default()
        },
    };
    let renamed = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            commit_node(&commit),
            document("docs/other.md"),
            document("docs/notes.md"),
            Op::UpsertEdge {
                src: commit,
                dst: version.clone(),
                rel: "git:CHANGES".into(),
                props: Some(serde_json::json!({"producer": "git_history"})),
            },
        ],
    );
    let last_path = rig
        .store
        .apply_history_batch(renamed, &ctx())
        .unwrap()
        .stale_source;
    // an authored CHANGES is no history version: not refused (review CF-Md3)
    let commit = NodeId::new();
    let authored = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            commit_node(&commit),
            document("docs/notes.md"),
            Op::UpsertEdge {
                src: commit,
                dst: version.clone(),
                rel: "git:CHANGES".into(),
                props: None,
            },
        ],
    );
    let authored = rig
        .store
        .apply_batch(authored, &ctx())
        .unwrap()
        .stale_source;
    assert_eq!(
        (last_path, authored),
        (1, 0),
        "(refused for its last path, refused as authored)"
    );
    assert!(rig.store.get(&version, false).unwrap().is_some());
    assert_eq!(
        other_row(),
        other_before,
        "the other live Document is untouched"
    );
}

/// A path with history versions only (no live Document): its forget returns the id of a
/// history Document it forgot, also when that Document was tombstoned by id first (its
/// children are found all the same), and a repeat forgets nothing new and is no `NotFound`.
#[test]
fn a_history_only_forget_returns_a_forgotten_document_and_repeats() {
    let s = Scratch::new("kaban-git-history", "forget-history-only");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let root = ids(&store, "SELECT DISTINCT dst FROM \"git:CHANGES\"");
    assert_eq!(root.len(), 1);
    let root = NodeId::parse(&root[0]).unwrap();
    store.forget(&root, ForgetMode::Tombstone, &ctx()).unwrap();
    let chunks = || {
        store
            .list_nodes("Chunk", WorkspaceId::default().as_str(), 0, 500)
            .unwrap()
            .into_iter()
            .filter(|c| c.props["path"] == "docs/notes.md")
            .count()
    };
    assert_eq!(
        chunks(),
        2,
        "the children of the tombstoned history Document"
    );

    let forget =
        || kaban_ingest::forget_document(store.as_ref(), &Policy::empty(), &ctx(), "docs/notes.md");
    let first = forget().unwrap();
    assert_eq!(
        first.document_id,
        root.to_string(),
        "a forgotten Document's id"
    );
    assert_eq!(chunks(), 0, "no chunk of the path is readable");
    assert!(first.tombstoned > 0);
    let again = forget().unwrap();
    assert_eq!(
        (again.document_id, again.tombstoned),
        (root.to_string(), 0),
        "a repeat forgets nothing new"
    );
}

/// A path forgotten while only its live Document was stored stays forgotten for history after
/// the file is ingested again (review CF-M1): the live Document comes back, and a first history
/// run writes no version of the path.
#[test]
fn a_live_reingest_after_a_forget_lets_no_history_version_back() {
    let rig = common::real::rig_on_disk("kaban-git-history", "reingest", Policy::empty());
    let (repo, _) = fixture(&rig.root);
    let mut cfg = WalkConfig::new(repo.clone());
    cfg.roots = vec![repo.join("docs")];
    rig.run_with(&cfg);
    kaban_ingest::forget_document(
        rig.store.as_ref(),
        &Policy::empty(),
        &ctx(),
        "docs/notes.md",
    )
    .unwrap();
    // a changed file, named back in: the live Document is written again without its mark
    std::fs::write(repo.join("docs/notes.md"), "# Notes\n\nwritten again\n").unwrap();
    cfg.include_forgotten = true;
    rig.run_with(&cfg);
    let live = document_id(&SourceId::new(
        &WorkspaceId::default(),
        &gate_path(&Policy::empty(), "docs/notes.md").unwrap(),
    ));
    let back = rig.store.get(&live, false).unwrap();
    assert!(
        back.is_some_and(|n| n.lifecycle == Lifecycle::Active),
        "the live document is ingested again"
    );

    let report = index(&rig.store, &repo, "HEAD");

    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(
        ids(&rig.store, "SELECT DISTINCT dst FROM \"git:CHANGES\""),
        Vec::<String>::new(),
        "no history version of the forgotten path"
    );
}

/// A forget built from a Document read before a re-ingest changed it writes nothing (review
/// R-M2): the store refuses it as stale in its transaction, the live Document stays active and
/// unmarked, and `forget_document` reads it again and forgets the current version.
#[test]
fn a_forget_of_a_document_changed_since_it_was_read_is_refused_and_retried() {
    let rig = common::real::rig_on_disk("kaban-git-history", "stale-forget", Policy::empty());
    let (repo, _) = fixture(&rig.root);
    let mut cfg = WalkConfig::new(repo.clone());
    cfg.roots = vec![repo.join("docs")];
    rig.run_with(&cfg);
    let live = document_id(&SourceId::new(
        &WorkspaceId::default(),
        &gate_path(&Policy::empty(), "docs/notes.md").unwrap(),
    ));
    let read = rig.store.get(&live, false).unwrap().unwrap();
    let stale = kaban_ingest::forget_document_batch(
        &kaban_ingest::ExistingDocument::from_node(&read),
        &read,
        &WorkspaceId::default(),
    );
    std::fs::write(repo.join("docs/notes.md"), "# Notes\n\nchanged meanwhile\n").unwrap();
    rig.run_with(&cfg);

    let result = rig
        .store
        .forget_path(stale, "docs/notes.md", &live, Some(read.rev), &ctx());
    assert!(
        matches!(result, Err(kaban_core::StoreError::InvalidName(ref field, "stale")) if field == "document")
    );

    let now = rig.store.get(&live, false).unwrap();
    assert_eq!(
        (
            now.as_ref().map(|n| n.lifecycle),
            now.as_ref().map(|n| n.props.get("forgotten").is_some()),
        ),
        (Some(Lifecycle::Active), Some(false)),
        "(live lifecycle, marked)"
    );
    kaban_ingest::forget_document(
        rig.store.as_ref(),
        &Policy::empty(),
        &ctx(),
        "docs/notes.md",
    )
    .unwrap();
    assert!(rig.store.get(&live, false).unwrap().is_none());
}

/// Path membership outlives the edges (review R-M1): with a history Section purged in one
/// repository and every commit of another repository's version purged, that version is not
/// listed as a live document, and forgetting the path leaves no chunk of it readable.
#[test]
fn a_purged_section_or_commit_neither_hides_a_version_from_forget_nor_lists_it_live() {
    let s = Scratch::new("kaban-git-history", "forget-purged");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let first = ids(&store, "SELECT DISTINCT dst FROM \"git:CHANGES\"");
    try_index(&store, &repo, "second-repo", "HEAD").unwrap();
    let both = ids(&store, "SELECT DISTINCT dst FROM \"git:CHANGES\"");
    let second: Vec<_> = both.iter().filter(|d| !first.contains(d)).collect();
    assert_eq!((first.len(), second.len()), (1, 1));
    let purge = |id: &str| {
        let id = NodeId::parse(id).unwrap();
        store.forget(&id, ForgetMode::Purge, &ctx()).unwrap();
    };
    purge(&parts(&store, &first[0])[0]);
    let commits = ids(
        &store,
        &format!(
            "SELECT src FROM \"git:CHANGES\" WHERE dst = '{}'",
            second[0]
        ),
    );
    for c in &commits {
        purge(c);
    }
    let ws = WorkspaceId::default();
    let listed = store
        .list_nodes("Document", ws.as_str(), 0, 500)
        .unwrap()
        .iter()
        .any(|d| d.id == *second[0]);

    kaban_ingest::forget_document(store.as_ref(), &Policy::empty(), &ctx(), "docs/notes.md")
        .unwrap();

    let chunks = store
        .list_nodes("Chunk", ws.as_str(), 0, 500)
        .unwrap()
        .into_iter()
        .filter(|c| c.props["path"] == "docs/notes.md")
        .count();
    assert_eq!(
        (listed, chunks),
        (false, 0),
        "(a version no commit changes listed live, chunks of the path readable after the forget)"
    );
}

/// A history Document is no pending structured-ingest job (review R-M3): its path need not be
/// in the checkout, so it would fail every claim it led.
#[test]
fn history_documents_are_no_pending_jobs() {
    let s = Scratch::new("kaban-git-history", "pending");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");

    let pending = store
        .jobs_pending(&WorkspaceId::default(), "script", None, 10)
        .unwrap();

    assert_eq!(pending.len(), 0, "{pending:?}");
}

/// A code view imported by another workspace is no view (review R-M6): every commit is
/// indexed without symbol `TOUCHES` or `MENTIONS`, and the range is not aborted.
#[test]
fn a_view_imported_by_another_workspace_is_no_view() {
    let s = Scratch::new("kaban-git-history", "foreign-workspace");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    import_view(&store, &shas[0], 0, 6);
    import_view(&store, &shas[1], 0, 6);
    import_view(&store, &shas[2], 1, 5);
    let other = WriteCtx::new(WorkspaceId::new("other"), Actor::Agent);

    let report = index_in(&store, &repo, REPO, "HEAD", &other).unwrap();

    assert_eq!(report.without_view, shas, "counted, every commit");
    assert_eq!(report.commits, shas);
}

/// An archived or purged history Document of the repository gets no chunk of a later version,
/// and a rerun over it does not abort the range (review CF-M2).
#[test]
fn an_archived_or_purged_history_document_takes_no_version_and_the_range_goes_on() {
    let s = Scratch::new("kaban-git-history", "archived-version");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, &shas[1]);
    let root = ids(&store, "SELECT DISTINCT dst FROM \"git:CHANGES\"");
    let root = NodeId::parse(&root[0]).unwrap();
    let chunks = || {
        let ws = WorkspaceId::default();
        let rows = store.list_nodes("Chunk", ws.as_str(), 0, 500).unwrap();
        rows.iter()
            .filter(|c| c.props["path"] == "docs/notes.md")
            .count()
    };
    let before = chunks();
    store.forget(&root, ForgetMode::Archive, &ctx()).unwrap();

    let report = index(&store, &repo, "HEAD");

    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(
        chunks(),
        before,
        "no chunk added under the archived document"
    );
    store.forget(&root, ForgetMode::Purge, &ctx()).unwrap();
    let rerun = try_index(&store, &repo, REPO, "HEAD");
    assert!(
        rerun.as_ref().is_ok_and(|r| r.failed.is_empty()),
        "a purged document aborts nothing: {rerun:?}"
    );
}

/// A later view naming a mentioned symbol twice changes no stored mention: the unchanged chunk
/// keeps the score its first view gave, and a rerun of the range writes nothing.
#[test]
fn a_later_homonym_keeps_the_first_mention_and_reruns_stay_no_ops() {
    let s = Scratch::new("kaban-git-history", "homonym");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    import_view(&store, &shas[0], 0, 6);
    import_view(&store, &shas[1], 0, 6);
    import_view(&store, &shas[2], 1, 5);
    // a fourth commit adds a section: the first section's chunk is unchanged, and its view
    // holds a second `alpha_fn`
    let notes = repo.join("docs/notes.md");
    let mut text = std::fs::read_to_string(&notes).unwrap();
    text.push_str("\n# Later\n\nNothing here.\n");
    std::fs::write(&notes, text).unwrap();
    git_in(&repo, &["add", "-A"]);
    git_in(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "Add a section",
        ],
    );
    import_view_with(&store, &head(&repo), 1, 5, &["other_alpha"]);

    index(&store, &repo, "HEAD");
    let k3 = "alpha_fn returns ten.\nBetaFn returns nothing.";
    let scores: Vec<_> = mentions(&store)
        .into_iter()
        .filter(|m| m.0 == k3 && m.1 == "alpha_fn")
        .map(|m| m.4)
        .collect();
    assert_eq!(
        scores,
        ["Real(0.3)", "Real(0.6)"],
        "the first view's mention kept, the homonym's added: {:?}",
        mentions(&store)
    );

    let head = store.changes_head().unwrap();
    index(&store, &repo, "HEAD");
    assert_eq!(store.changes_head().unwrap(), head, "a rerun is a no-op");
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

/// Two clones share commits but not a repository id: a code view imported from one is no view
/// for the other, so no hunk of the other touches its symbols (review M1).
#[test]
fn a_view_bound_to_another_repository_is_no_view() {
    let s = Scratch::new("kaban-git-history", "foreign");
    let (repo, shas) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    import_view(&store, &shas[0], 0, 6);
    import_view(&store, &shas[1], 0, 6);

    let report = try_index(&store, &repo, "another-clone", "HEAD").unwrap();
    assert_eq!(report.without_view, shas, "counted, every commit");
    let f = facts(store.as_ref());
    let symbols = f
        .edges
        .iter()
        .filter(|e| e.1 == "git:TOUCHES" && e.2 != "Chunk");
    assert_eq!(symbols.count(), 0, "chunks only: {:?}", f.edges);
}

/// Paths git writes unquoted with a separator tab, quoted, or not as UTF-8; a hunk header with
/// non-UTF-8 function context; one commit whose metadata is over git's output cap: each path
/// is stored as named or counted as refused, the over-cap commit fails by name and the others
/// are indexed (review M3, M4, Md5).
#[test]
fn odd_paths_and_an_over_cap_commit_are_named_never_silent() {
    use std::os::unix::ffi::OsStrExt as _;
    let s = Scratch::new("kaban-git-history", "odd");
    let (repo, mut shas) = fixture(&s);
    let docs = repo.join("docs");
    std::fs::write(docs.join("with space.md"), "a\n").unwrap();
    std::fs::write(docs.join("na\u{ef}ve \"q\".md"), "b\n").unwrap();
    let not_utf8 = std::ffi::OsStr::from_bytes(b"\xff.md");
    std::fs::write(docs.join(not_utf8), "c\n").unwrap();
    std::fs::write(docs.join("latin.txt"), b"caf\xe9 heading\n\nold\n").unwrap();
    git_in(&repo, &["add", "-A"]);
    git_in(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "Add odd paths",
        ],
    );
    shas.push(head(&repo));
    std::fs::write(docs.join("latin.txt"), b"caf\xe9 heading\n\nnew\n").unwrap();
    git_in(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qam",
            "Change latin",
        ],
    );
    shas.push(head(&repo));
    let message = s.path().join("message");
    std::fs::write(&message, "x".repeat(1_100_000)).unwrap();
    let message = message.to_str().unwrap();
    git_in(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            message,
        ],
    );
    let over_cap = head(&repo);
    let store = open(&s.path().join("kaban.db"));

    let report = index(&store, &repo, "HEAD");
    assert_eq!(report.commits, shas, "every other commit, oldest first");
    let failed: Vec<_> = report.failed.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(failed, [over_cap.as_str()], "the over-cap commit, by name");
    assert_eq!(
        report.paths_refused, 2,
        "the refused word and the non-UTF-8 name"
    );
    let hunks = facts(store.as_ref()).hunks;
    for path in [
        "docs/with space.md",
        "docs/na\u{ef}ve \"q\".md",
        "docs/latin.txt",
    ] {
        assert!(hunks.iter().any(|h| h == path), "{path:?} in {hunks:?}");
    }
    assert_eq!(
        hunks.iter().filter(|h| *h == "docs/latin.txt").count(),
        2,
        "the change under non-UTF-8 function context is a hunk: {hunks:?}"
    );
}

/// A small edit to a Markdown file over git's output cap: the diff fits, the blob does not.
/// That commit fails by name with its class and writes nothing (no partial commit); the range
/// goes on to the next commit (end review M2).
#[test]
fn an_over_cap_blob_fails_its_commit_and_the_range_continues() {
    let s = Scratch::new("kaban-git-history", "blob-cap");
    let (repo, mut shas) = fixture(&s);
    let commit = |message: &str| {
        git_in(&repo, &["add", "-A"]);
        let args = ["-c", "commit.gpgsign=false", "commit", "-qm", message];
        git_in(&repo, &args);
        head(&repo)
    };
    let big = repo.join("docs/big.md");
    let lines = "alpha_fn line\n".repeat(80_000);
    std::fs::write(&big, format!("# Big\n\n{lines}")).unwrap();
    // its whole-file diff is over the cap too: that commit fails at the diff
    let added = commit("Add a big document");
    std::fs::write(&big, format!("# Big\n\nchanged\n{lines}")).unwrap();
    let edited = commit("Edit the big document");
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn alpha_fn() -> u32 {\n    11\n}\n",
    )
    .unwrap();
    shas.push(commit("Return eleven"));
    let store = open(&s.path().join("kaban.db"));

    let report = index(&store, &repo, "HEAD");
    let failed: Vec<_> = report.failed.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(failed, [added.as_str(), edited.as_str()], "{report:?}");
    assert!(
        report.failed.iter().all(|f| f.1 == "git output unusable"),
        "the failure class: {report:?}"
    );
    assert_eq!(
        report.commits, shas,
        "the range continues past the failed commit"
    );
    let stored = facts(store.as_ref()).commits;
    assert!(
        stored.iter().all(|(sha, _)| *sha != edited),
        "nothing of the failed commit is written: {stored:?}"
    );
}

/// A shallow clone's boundary commit lists no parent: indexing it would store false root
/// ancestry, so the repository is refused before anything is written (review M5).
#[test]
fn a_shallow_repository_is_refused() {
    let s = Scratch::new("kaban-git-history", "shallow");
    let (repo, _) = fixture(&s);
    let url = format!("file://{}", repo.display());
    git_in(s.path(), &["clone", "-q", "--depth", "1", &url, "shallow"]);
    let store = open(&s.path().join("kaban.db"));

    let err = try_index(&store, &s.path().join("shallow"), REPO, "HEAD").unwrap_err();
    assert!(err.to_string().contains("shallow"), "{err}");
    assert_eq!(facts(store.as_ref()).commits.len(), 0, "nothing written");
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

#[test]
fn first_live_ingest_invalidates_an_empty_forget_batch() {
    let rig = common::real::rig_on_disk("kaban-git-history", "first-live", Policy::empty());
    let (repo, _) = fixture(&rig.root);
    index(&rig.store, &repo, "HEAD");
    let path = "docs/notes.md";
    let ws = WorkspaceId::default();
    let live = document_id(&SourceId::new(
        &ws,
        &gate_path(&Policy::empty(), path).unwrap(),
    ));
    assert!(rig.store.get(&live, true).unwrap().is_none());
    let batch = WriteBatch::new(ws.clone(), Vec::new());
    let mut cfg = WalkConfig::new(repo.clone());
    cfg.roots = vec![repo.join("docs")];
    rig.run_with(&cfg);
    let before = rig.store.changes_head().unwrap();

    let result = rig.store.forget_path(batch, path, &live, None, &ctx());
    assert!(
        matches!(result, Err(kaban_core::StoreError::InvalidName(ref field, "stale")) if field == "document"),
        "expected stale document"
    );
    assert_eq!(rig.store.changes_head().unwrap(), before);
    assert!(!rig.store.path_forgotten(ws.as_str(), path).unwrap());
}

fn history_upsert(id: &NodeId, kind: &str, path: &str) -> Op {
    Op::UpsertNode {
        id: id.clone(),
        node: NewNode {
            kind: kind.into(),
            text: path.into(),
            props: Some(
                serde_json::json!({"path": path, "history": true, "owner": kaban_core::INGEST_OWNER}),
            ),
            ..NewNode::default()
        },
    }
}

fn history_change(commit: &NodeId, version: &NodeId) -> Op {
    Op::UpsertEdge {
        src: commit.clone(),
        dst: version.clone(),
        rel: "git:CHANGES".into(),
        props: Some(serde_json::json!({"producer": "git_history"})),
    }
}

#[test]
fn retained_version_path_guards_the_entire_batch() {
    let s = Scratch::new("kaban-git-history", "retained-path");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let commit = NodeId::parse(&ids(&store, "SELECT src FROM \"git:CHANGES\"")[0]).unwrap();
    let path = "docs/notes.md";
    kaban_ingest::forget_document(store.as_ref(), &Policy::empty(), &ctx(), path).unwrap();
    let version = NodeId::new();
    let before = store.changes_head().unwrap();
    let batch = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            history_upsert(&version, "Document", path),
            history_upsert(&version, "Document", "allowed.md"),
            history_change(&commit, &version),
        ],
    );

    let report = store.apply_history_batch(batch, &ctx()).unwrap();
    assert_eq!(report.stale_source, 1, "retained path is forgotten");
    assert_eq!(store.changes_head().unwrap(), before);
    assert!(store.get(&version, true).unwrap().is_none());
}

#[test]
fn authored_writes_cannot_set_the_history_mark() {
    let s = Scratch::new("kaban-git-history", "authored-mark");
    let store = open(&s.path().join("kaban.db"));
    for kind in ["Document", "Section", "Chunk"] {
        for mark in [
            serde_json::json!(true),
            serde_json::json!(1),
            serde_json::json!(false),
        ] {
            let node = NewNode {
                kind: kind.into(),
                text: "authored".into(),
                props: Some(serde_json::json!({"history": mark, "path": "notes.md"})),
                ..NewNode::default()
            };
            assert!(
                store.remember(node.clone(), &[], &ctx()).is_err(),
                "remember accepted the reserved history property"
            );
            let batch = WriteBatch::new(
                WorkspaceId::default(),
                vec![Op::UpsertNode {
                    id: NodeId::new(),
                    node,
                }],
            );
            assert!(
                store.apply_batch(batch, &ctx()).is_err(),
                "authored batch accepted the reserved history property"
            );
        }
    }
}

#[test]
fn surviving_parts_can_be_forgotten_after_their_document_is_purged() {
    let s = Scratch::new("kaban-git-history", "purged-root");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let root = NodeId::parse(&ids(&store, "SELECT dst FROM \"git:CHANGES\"")[0]).unwrap();
    let sections = parts(&store, root.as_str());
    let chunks: Vec<_> = sections.iter().flat_map(|id| parts(&store, id)).collect();
    assert_ne!(chunks, Vec::<String>::new(), "history chunks before purge");
    store.forget(&root, ForgetMode::Purge, &ctx()).unwrap();
    let path = "docs/notes.md";

    let forgotten = kaban_ingest::forget_document(store.as_ref(), &Policy::empty(), &ctx(), path)
        .expect("surviving parts establish path existence");
    assert_eq!(forgotten.document_id, root.as_str());
    assert!(
        store
            .path_forgotten(ctx().workspace_id.as_str(), path)
            .unwrap()
    );
    for id in sections.iter().chain(&chunks) {
        assert!(
            store
                .get(&NodeId::parse(id).unwrap(), false)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn a_prepared_history_commit_goes_stale_when_its_target_is_hidden() {
    let s = Scratch::new("kaban-git-history", "stale-lifecycle");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let version = NodeId::parse(&ids(&store, "SELECT dst FROM \"git:CHANGES\"")[0]).unwrap();
    let commit = NodeId::parse(&ids(&store, "SELECT src FROM \"git:CHANGES\"")[0]).unwrap();
    assert_eq!(
        store.get(&version, true).unwrap().unwrap().lifecycle,
        Lifecycle::Active
    );
    let chunk = NodeId::new();
    let prepared = WriteBatch::new(
        WorkspaceId::default(),
        vec![
            Op::UpsertNode {
                id: chunk.clone(),
                node: NewNode {
                    kind: "Chunk".into(),
                    text: "later version".into(),
                    ..NewNode::default()
                },
            },
            history_change(&commit, &version),
        ],
    );

    for mode in [ForgetMode::Archive, ForgetMode::Purge] {
        store.forget(&version, mode, &ctx()).unwrap();
        let before = store.changes_head().unwrap();
        let result = store.apply_history_batch(prepared.clone(), &ctx());
        assert!(
            result.is_ok_and(|r| r.stale_source == 1),
            "inactive target must report a stale commit"
        );
        assert_eq!(store.changes_head().unwrap(), before);
        assert!(store.get(&chunk, true).unwrap().is_none());
    }
}

#[test]
fn reactivation_cannot_restore_a_forgotten_history_chunk() {
    let s = Scratch::new("kaban-git-history", "reactivate-history");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let root = &ids(&store, "SELECT dst FROM \"git:CHANGES\"")[0];
    let section = &parts(&store, root)[0];
    let chunk = NodeId::parse(&parts(&store, section)[0]).unwrap();
    kaban_ingest::forget_document(store.as_ref(), &Policy::empty(), &ctx(), "docs/notes.md")
        .unwrap();
    let batch = WriteBatch::new(
        WorkspaceId::default(),
        vec![Op::Reactivate { id: chunk.clone() }],
    );

    assert!(
        store.apply_batch(batch, &ctx()).is_err(),
        "forgotten chunk reactivation succeeded"
    );
    assert!(store.get(&chunk, false).unwrap().is_none());
}

#[test]
fn retained_versions_obey_upsert_identity_checks() {
    let s = Scratch::new("kaban-git-history", "retained-identity");
    let (repo, _) = fixture(&s);
    let store = open(&s.path().join("kaban.db"));
    index(&store, &repo, "HEAD");
    let version = NodeId::parse(&ids(&store, "SELECT dst FROM \"git:CHANGES\"")[0]).unwrap();
    let path = "docs/notes.md";
    let write = |ctx: &WriteCtx, id: &NodeId| {
        let mut batch = WriteBatch::new(
            ctx.workspace_id.clone(),
            vec![history_upsert(id, "Document", path)],
        );
        batch.edge_diff = kaban_core::EdgeDiff::Owned {
            producer: kaban_core::Producer::GitHistory,
        };
        store.apply_history_batch(batch, ctx)
    };
    let other = WriteCtx::new(WorkspaceId::new("other"), Actor::Agent);
    let invisible = |result| matches!(result, Err(kaban_core::StoreError::NotFound(id)) if id == version.as_str());
    assert!(
        invisible(write(&other, &version)),
        "foreign retained ID must be NotFound"
    );

    let commit = NodeId::parse(&ids(&store, "SELECT src FROM \"git:CHANGES\"")[0]).unwrap();
    assert!(matches!(
        write(&ctx(), &commit),
        Err(kaban_core::StoreError::KindMismatch { .. })
    ));
    store.forget(&version, ForgetMode::Purge, &ctx()).unwrap();
    assert!(invisible(write(&ctx(), &version)));
}

#[test]
fn ordinary_batches_cannot_claim_history_production() {
    let store = SqliteStore::open_memory().unwrap();
    let version = NodeId::new();
    let commit = NodeId::new();
    let mut named = WriteBatch::new(
        ctx().workspace_id,
        vec![history_upsert(&version, "Document", "notes.md")],
    );
    named.edge_diff = kaban_core::EdgeDiff::Owned {
        producer: kaban_core::Producer::GitHistory,
    };
    let stamped = WriteBatch::new(
        ctx().workspace_id,
        vec![
            Op::UpsertNode {
                id: commit.clone(),
                node: NewNode {
                    kind: "git:Commit".into(),
                    ..NewNode::default()
                },
            },
            history_upsert(&version, "Document", "notes.md"),
            history_change(&commit, &version),
        ],
    );
    for batch in [named, stamped] {
        assert!(
            matches!(store.apply_batch(batch, &ctx()), Err(kaban_core::StoreError::InvalidName(field, "reserved")) if field == "history"),
            "ordinary batch claimed the history mark"
        );
        assert!(store.get(&version, true).unwrap().is_none());
    }
}

#[test]
fn forgotten_path_blocks_marked_rows_without_edges() {
    let store = SqliteStore::open_memory().unwrap();
    let path = "journal/draft.md";
    let ws = ctx().workspace_id;
    let seed = WriteBatch::new(
        ws.clone(),
        vec![history_upsert(&NodeId::new(), "Document", path)],
    );
    store.apply_history_batch(seed, &ctx()).unwrap();
    kaban_ingest::forget_document(&store, &Policy::empty(), &ctx(), path).unwrap();
    let head = store.changes_head().unwrap();

    for kind in ["Chunk", "Section", "Document"] {
        let id = NodeId::new();
        let other = NodeId::new();
        let batch = WriteBatch::new(
            ws.clone(),
            vec![
                history_upsert(&other, "Document", "allowed.md"),
                history_upsert(&id, kind, path),
            ],
        );
        let report = store.apply_history_batch(batch, &ctx()).unwrap();
        assert_eq!(
            report.stale_source, 1,
            "accepted a marked {kind} of the forgotten path"
        );
        assert!(store.get(&id, true).unwrap().is_none());
        assert!(store.get(&other, true).unwrap().is_none());
        assert_eq!(store.changes_head().unwrap(), head);
    }
}

#[test]
fn redacting_a_forgotten_chunks_path_cannot_enable_reactivation() {
    let store = Arc::new(SqliteStore::open_memory().unwrap());
    let ws = ctx().workspace_id;
    let path = "journal/redactme.md";
    let chunk = NodeId::new();
    let seed = WriteBatch::new(
        ws.clone(),
        vec![
            history_upsert(&NodeId::new(), "Document", path),
            history_upsert(&chunk, "Chunk", path),
        ],
    );
    store.apply_history_batch(seed, &ctx()).unwrap();
    // A row already hidden at forget time belongs to the forgotten path too.
    store.forget(&chunk, ForgetMode::Tombstone, &ctx()).unwrap();
    kaban_ingest::forget_document(store.as_ref(), &Policy::empty(), &ctx(), path).unwrap();

    let api = kaban_api::KabanApi::new(store.clone(), policy(), store.signer());
    api.rescan_if_policy_changed(&tokio_util::sync::CancellationToken::new())
        .unwrap();
    let masked = store.get(&chunk, true).unwrap().unwrap();
    assert_ne!(masked.props["path"], path);
    let batch = WriteBatch::new(ws, vec![Op::Reactivate { id: chunk.clone() }]);
    assert!(
        matches!(store.apply_batch(batch, &ctx()), Err(kaban_core::StoreError::InvalidName(field, "forgotten")) if field == "document"),
        "rescan enabled forgotten chunk reactivation"
    );
    assert!(store.get(&chunk, false).unwrap().is_none());
}

#[test]
fn foreign_live_id_does_not_block_a_history_only_forget() {
    let store = SqliteStore::open_memory().unwrap();
    let path = "journal/old.md";
    let ws = ctx().workspace_id;
    let version = NodeId::new();
    let seed = WriteBatch::new(ws.clone(), vec![history_upsert(&version, "Document", path)]);
    store.apply_history_batch(seed, &ctx()).unwrap();

    let live = document_id(&SourceId::new(
        &ws,
        &gate_path(&Policy::empty(), path).unwrap(),
    ));
    let foreign = WriteCtx::new(WorkspaceId::new("other"), Actor::Agent);
    let collision = WriteBatch::new(
        foreign.workspace_id.clone(),
        vec![Op::UpsertNode {
            id: live.clone(),
            node: NewNode {
                kind: "Document".into(),
                text: "foreign document".into(),
                ..NewNode::default()
            },
        }],
    );
    store.apply_batch(collision, &foreign).unwrap();
    let rev = store.get(&live, false).unwrap().unwrap().rev;

    let result = kaban_ingest::forget_document(&store, &Policy::empty(), &ctx(), path);
    assert!(
        result.is_ok_and(|r| r.document_id == version.as_str()),
        "foreign row blocked history-only forget"
    );
    assert!(store.get(&version, false).unwrap().is_none());
    assert_eq!(store.get(&live, false).unwrap().unwrap().rev, rev);
}
