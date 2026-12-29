//! `intro` and `blame` (spec 11 T19, GIT-02, GIT-05, QRY-09) on the three-commit fixture of
//! `kaban-ingest/tests/fixtures/git/make.sh`, checked against real `git log -S`, `git log -L`
//! and `git blame`. The code views are built by hand (no SCIP): `alpha` and `beta` in
//! `src/lib.rs`, one line lower at the third commit. The two `docs/notes.md` chunks and their
//! `MENTIONS` are written by hand as the history producer's document step will write them:
//! the second commit's chunk names `alpha`, the third commit's names `alpha` and `beta`.
//!
//! ```text
//!   c1 Add alpha and beta        alpha, beta           (no doc)
//!   c2 Return ten from alpha     alpha                 notes.md chunk K2: alpha
//!   c3 Empty beta redactme       beta (a deletion)     notes.md chunk K3: alpha, beta
//! ```

#![cfg(feature = "ingest")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::Scratch;
use kaban_api::{ApiConfig, ApiError, HistoryRequest, HistoryResponse, KabanApi, SymbolSelector};
use kaban_core::git::GIT_CANDIDATES;
use kaban_core::process::{Exec, InheritedFds};
use kaban_core::{
    Actor, CodeKind, CodeLayerInput, CodeNode, CodeRange, CommitSha, GraphStore, IngestStore,
    MemoryStore, NewNode, NodeId, Op, QueryLimits, SqlValue, Statement, ViewName, WorkspaceId,
    WriteBatch, WriteCtx,
};
use kaban_ingest::{HistoryRepo, index_history};
use kaban_policy::Policy;
use kaban_store_sqlite::SqliteStore;
use serde_json::json;

const REPO: &str = "fixture-repo";

fn git() -> PathBuf {
    GIT_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .expect("a git at a fixed location")
}

/// `git -C <repo> <args>`, its stdout.
fn git_out(repo: &Path, args: &[&str]) -> String {
    let out = Command::new(git())
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The 40-hex lines of git output, in order.
fn shas(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| l.len() == 40 && l.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .collect()
}

/// The commits `git log -L <from>,<to>:src/lib.rs` (1-based) names: every commit that changed
/// those lines of the head's file, deletions inside them included.
fn log_lines(repo: &Path, from: u32, to: u32) -> BTreeSet<String> {
    let range = format!("{from},{to}:src/lib.rs");
    shas(&git_out(repo, &["log", "--format=%H", "-L", &range]))
        .into_iter()
        .collect()
}

/// The commit `git blame` names for the 1-based line of the head's `src/lib.rs`.
fn blame_line(repo: &Path, line: u32) -> String {
    let range = format!("{line},{line}");
    let out = git_out(
        repo,
        &[
            "blame",
            "--porcelain",
            "-L",
            &range,
            "HEAD",
            "--",
            "src/lib.rs",
        ],
    );
    out.split_whitespace().next().unwrap().to_owned()
}

/// The first commit `git log -S'<needle>'` names in `src/lib.rs`, oldest first.
fn log_pickaxe_first(repo: &Path, needle: &str) -> Option<String> {
    let s = format!("-S{needle}");
    let out = git_out(
        repo,
        &["log", "--reverse", "--format=%H", &s, "--", "src/lib.rs"],
    );
    shas(&out).into_iter().next()
}

fn ctx() -> WriteCtx {
    WriteCtx::new(WorkspaceId::default(), Actor::Agent)
}

/// Refuses paths naming `secretword`, masks `redactme` (as the producer's own test).
fn policy() -> Policy {
    let rules = b"words:\n  - {term: secretword, action: reject, id: path-word}\n  - {term: redactme, action: redact, id: subject-word}\n";
    Policy::from_file(Policy::parse(rules).unwrap(), "history".into()).unwrap()
}

/// Import the hand-built view of `sha`: `alpha` at lines 0-2 and (when the host sees it)
/// `beta` at 4-`beta_end`, both shifted down by `shift`.
fn import_view(store: &SqliteStore, sha: &str, shift: u32, beta_end: Option<u32>) {
    let range = |sl: u32, el: u32| CodeRange {
        sl: sl + shift,
        sc: 0,
        el: el + shift,
        ec: 1,
    };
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
        def: enclosing.map(|(sl, _)| range(sl, sl)),
        enclosing: enclosing.map(|(sl, el)| range(sl, el)),
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        raw: enclosing.map(|_| format!("raw {key}")),
        language: None,
        is_test: false,
    };
    let mut nodes = vec![node("src/lib.rs", None), node("alpha", Some((0, 2)))];
    nodes.extend(beta_end.map(|end| node("beta", Some((4, end)))));
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: REPO.into(),
        commit: CommitSha::parse(sha).unwrap(),
        parent: None,
        committed_at_ms: 1_700_000_000_000,
        nodes,
        edges: Vec::new(),
        meta: Vec::new(),
    });
    store.apply_batch(batch, &ctx()).unwrap();
}

/// One statement at `main`, its rows as text cells.
fn rows(store: &SqliteStore, sql: &str) -> Vec<Vec<String>> {
    let statement = Statement {
        sql: sql.to_owned(),
        params: Vec::new(),
        view: ViewName::Main,
    };
    let set = store.query(&statement, &QueryLimits::default()).unwrap();
    set.rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|c| match c {
                    SqlValue::Text(t) => t.clone(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect()
}

/// The document step's rows for `docs/notes.md`: chunk K2 (touched at c2) names `alpha`,
/// chunk K3 (touched at c3) names `alpha` and `beta`.
fn write_chunks(store: &SqliteStore, c: &[String]) {
    let hunk = |sha: &str| {
        rows(
            store,
            &format!(
                "SELECT h.id FROM \"git:Hunk\" AS h JOIN \"git:IN_COMMIT\" AS ic ON ic.src = h.id \
                 JOIN \"git:Commit\" AS k ON k.id = ic.dst \
                 WHERE h.path = 'docs/notes.md' AND k.sha = '{sha}'"
            ),
        )[0][0]
            .clone()
    };
    let symbol = |name: &str| {
        rows(
            store,
            &format!("SELECT id FROM \"code:Symbol\" WHERE name = '{name}'"),
        )[0][0]
            .clone()
    };
    let id = |s: &str| NodeId::parse(s).unwrap();
    let (k2, k3) = (NodeId::new(), NodeId::new());
    let chunk = |id: &NodeId, text: &str| Op::UpsertNode {
        id: id.clone(),
        node: NewNode {
            kind: "Chunk".into(),
            text: text.into(),
            ..NewNode::default()
        },
    };
    let edge = |src: NodeId, dst: NodeId, rel: &str, rank: Option<u32>| Op::UpsertEdge {
        src,
        dst,
        rel: rel.into(),
        props: Some(match rank {
            Some(rank) => json!({"producer": "git_history", "method": "symbol", "score": rank}),
            None => json!({"producer": "git_history"}),
        }),
    };
    let ops = vec![
        chunk(&k2, "# Notes\n\nalpha returns ten."),
        chunk(&k3, "# Notes\n\nalpha returns ten.\nbeta returns nothing."),
        edge(id(&hunk(&c[1])), k2.clone(), "git:TOUCHES", None),
        edge(id(&hunk(&c[2])), k3.clone(), "git:TOUCHES", None),
        edge(k2.clone(), id(&symbol("alpha")), "MENTIONS", Some(6000)),
        edge(k3.clone(), id(&symbol("alpha")), "MENTIONS", Some(3000)),
        edge(k3, id(&symbol("beta")), "MENTIONS", Some(3000)),
    ];
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
}

/// The fixture indexed into a store under `s`: views of every commit (with `beta` only when
/// `host_sees_beta`), the history, the document rows; the service pinned to the head.
struct Indexed {
    repo: PathBuf,
    commits: Vec<String>,
    api: KabanApi,
}

fn indexed(s: &Scratch, host_sees_beta: bool) -> Indexed {
    let repo = s.0.join("repo");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../kaban-ingest/tests/fixtures/git/make.sh");
    let status = Command::new("/bin/sh")
        .arg(script)
        .arg(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    let commits = shas(&git_out(&repo, &["rev-list", "--reverse", "HEAD"]));
    assert_eq!(commits.len(), 3);
    let store = Arc::new(SqliteStore::open(&s.db(), &s.0.join("keys")).unwrap());
    let beta = |end| host_sees_beta.then_some(end);
    import_view(&store, &commits[0], 0, beta(6));
    import_view(&store, &commits[1], 0, beta(6));
    import_view(&store, &commits[2], 1, beta(5));
    let git = git();
    let admit = move || Some(Exec::Path(git.clone()));
    let history = HistoryRepo {
        root: &repo,
        repo_id: REPO,
        admit: &admit,
        inherited_fds: InheritedFds::Tolerate,
        code_bound: true,
    };
    let dyn_store: Arc<dyn GraphStore> = store.clone();
    let report = index_history(&dyn_store, &policy(), &history, "HEAD", &ctx()).unwrap();
    assert_eq!(report.commits, commits);
    if host_sees_beta {
        write_chunks(&store, &commits);
    }
    let api = KabanApi::with_config(
        store.clone(),
        policy(),
        store.signer(),
        ApiConfig {
            repo_root: Some(repo.clone()),
            repo: Some(REPO.to_owned()),
            ..Default::default()
        },
    )
    .with_pinned_head(&commits[2]);
    Indexed { repo, commits, api }
}

fn named(name: &str) -> HistoryRequest {
    HistoryRequest {
        target: SymbolSelector {
            label: Some("Function".into()),
            name: Some(name.into()),
            ..SymbolSelector::default()
        },
        ..HistoryRequest::default()
    }
}

fn at_line(line: u32) -> HistoryRequest {
    HistoryRequest {
        target: SymbolSelector {
            path: Some("src/lib.rs".into()),
            line: Some(line),
            ..SymbolSelector::default()
        },
        ..HistoryRequest::default()
    }
}

/// The commits of the rows, each once, in row order.
fn commits_of(r: &HistoryResponse) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for row in &r.results {
        if out.last() != Some(&row.commit) {
            out.push(row.commit.clone());
        }
    }
    out
}

#[test]
fn intro_and_blame_answer_like_git_log_and_git_blame() {
    let s = Scratch::new("kaban-git-intro", "answers");
    let Indexed { repo, commits, api } = indexed(&s, true);
    let c = |i: usize| commits[i].clone();

    // 1. intro alpha: c1 then c2, the introducer first as `git log -S`, the set as `git log -L`
    let alpha = api.intro(named("alpha")).unwrap();
    assert_eq!(commits_of(&alpha), [c(0), c(1)], "{alpha:?}");
    assert_eq!(log_pickaxe_first(&repo, "fn alpha"), Some(c(0)));
    assert_eq!(log_lines(&repo, 2, 4), BTreeSet::from([c(0), c(1)]));
    assert!(alpha.results.iter().all(|r| r.chunk.is_none()));
    assert_eq!(alpha.results[1].subject, "Return ten from alpha");

    // 2. intro beta: c1 then c3 (the deletion inside it), as `git log -S` and `git log -L`
    let beta = api.intro(named("beta")).unwrap();
    assert_eq!(commits_of(&beta), [c(0), c(2)], "{beta:?}");
    assert_eq!(log_pickaxe_first(&repo, "fn beta"), Some(c(0)));
    assert_eq!(log_lines(&repo, 6, 7), BTreeSet::from([c(0), c(2)]));

    // 3. blame alpha: c2's explainer K2 first, then K3 touched only by the child commit c3;
    // c1 is explained by K2 of its child c2
    let blame = api.blame(named("alpha")).unwrap();
    let pairs: Vec<(String, u8)> = blame
        .results
        .iter()
        .map(|r| {
            let chunk = r.chunk.as_ref().unwrap();
            (r.commit.clone(), chunk.distance)
        })
        .collect();
    assert_eq!(pairs, [(c(0), 1), (c(1), 0), (c(1), 1)], "{blame:?}");
    let (k2, k3) = (&blame.results[1], &blame.results[2]);
    assert_eq!(
        blame.results[0].chunk.as_ref().unwrap().id,
        k2.chunk.as_ref().unwrap().id
    );
    assert_ne!(k2.chunk.as_ref().unwrap().id, k3.chunk.as_ref().unwrap().id);
    let score = k2.chunk.as_ref().unwrap().score;
    assert!(score.is_some_and(|s| (s - 0.6).abs() < 1e-9), "{score:?}");

    // 4. blame src/lib.rs:2 (0-based, alpha's `10` at the head) by enclosing range: alpha's
    // answer, and `git blame` names c2 for that line
    let line = api.blame(at_line(2)).unwrap();
    assert_eq!(line.results, blame.results);
    assert!(line.symbols.iter().any(|r| r.contains("alpha")), "{line:?}");
    assert_eq!(blame_line(&repo, 3), c(1));

    // 5. blame src/lib.rs:5 (beta's signature at the head): c1 with no explaining chunk (no
    // document of c1 or c2 names beta), c3 with K3; `git blame` names c1 for that line
    let beta = api.blame(at_line(5)).unwrap();
    assert_eq!(commits_of(&beta), [c(0), c(2)], "{beta:?}");
    assert_eq!(beta.results[0].chunk, None);
    assert_eq!(beta.results[1].chunk.as_ref().unwrap().distance, 0);
    assert_eq!(
        beta.results[1].chunk.as_ref().unwrap().id,
        k3.chunk.as_ref().unwrap().id
    );
    assert_eq!(blame_line(&repo, 6), c(0));
    // the subject's redacted word stays masked
    assert!(!beta.results[1].subject.contains("redactme"), "{beta:?}");
}

#[test]
fn code_the_host_cannot_see_has_no_history() {
    let s = Scratch::new("kaban-git-intro", "unseen");
    let Indexed { repo, commits, api } = indexed(&s, false);
    // git finds beta, but this host's views never held it (as cfg-gated code): no rows
    assert_eq!(
        log_pickaxe_first(&repo, "fn beta"),
        Some(commits[0].clone())
    );
    for r in [
        api.intro(named("beta")).unwrap(),
        api.blame(named("beta")).unwrap(),
    ] {
        assert_eq!(
            (r.count, r.results.len(), r.truncated),
            (0, 0, false),
            "{r:?}"
        );
        assert_eq!(r.symbols, Vec::<String>::new());
    }
    // an ambiguous or malformed selector is still refused
    let malformed = HistoryRequest {
        target: SymbolSelector::default(),
        ..HistoryRequest::default()
    };
    let err = api.intro(malformed).unwrap_err().to_string();
    assert!(err.contains("selector_invalid"), "{err}");
}

#[test]
fn history_rows_are_cut_at_the_limit_and_a_limit_above_1500_is_refused() {
    let s = Scratch::new("kaban-git-intro", "limits");
    let Indexed { api, .. } = indexed(&s, true);
    let with = |limit| HistoryRequest {
        limit,
        ..named("alpha")
    };
    let omitted = api.blame(with(None)).unwrap();
    assert_eq!((omitted.count, omitted.truncated), (3, false));
    let one = api.blame(with(Some(1))).unwrap();
    assert_eq!((one.count, one.truncated), (1, true));
    assert_eq!(one.results[0], omitted.results[0]);
    let intro_one = api.intro(with(Some(1))).unwrap();
    assert_eq!((intro_one.count, intro_one.truncated), (1, true));
    let ceiling = api.blame(with(Some(1500))).unwrap();
    assert_eq!(ceiling.results, omitted.results);
    for refused in [api.intro(with(Some(1501))), api.blame(with(Some(1501)))] {
        match refused {
            Err(ApiError::Invalid(text)) => assert!(text.contains("limit"), "{text}"),
            other => panic!("1501 is refused naming limit: {other:?}"),
        }
    }
}
