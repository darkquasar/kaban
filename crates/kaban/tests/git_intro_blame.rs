//! `intro` and `blame` (spec 11 T19, GIT-02, GIT-05, QRY-09) on the three-commit fixture of
//! `kaban-ingest/tests/fixtures/git/make.sh`, checked against real `git log -S`, `git log -L`
//! and `git blame`. The code views are built by hand (no SCIP): `alpha_fn` and `BetaFn` in
//! `src/lib.rs`, one line lower at the third commit. The history producer writes the two
//! `docs/notes.md` chunks and their `MENTIONS`: the second commit's chunk names `alpha_fn`, the
//! third commit's names `alpha_fn` and `BetaFn` (`BetaFn` only when the views hold it).
//!
//! ```text
//!   c1 Add alpha_fn and BetaFn        alpha_fn, BetaFn           (no doc)
//!   c2 Return ten from alpha_fn     alpha_fn                 notes.md chunk K2: alpha_fn
//!   c3 Empty BetaFn redactme       BetaFn (a deletion)     notes.md chunk K3: alpha_fn, BetaFn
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
    StoreError, WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_ingest::{HistoryRepo, index_history};
use kaban_policy::Policy;
use kaban_storage_engine::SqliteStore;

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

/// Import the hand-built view of `sha`: `alpha_fn` at lines 0-2 and (when the host sees it)
/// `BetaFn` at 4-`beta_end`, both shifted down by `shift`.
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
    let mut nodes = vec![node("src/lib.rs", None), node("alpha_fn", Some((0, 2)))];
    nodes.extend(beta_end.map(|end| node("BetaFn", Some((4, end)))));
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

/// The fixture indexed into a store under `s`: views of every commit (with `BetaFn` only when
/// `host_sees_beta`), the history with its document rows; the service pinned to the head.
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
    let report = index_history(
        &dyn_store,
        &policy(),
        store.signer().as_ref(),
        &history,
        "HEAD",
        &ctx(),
    )
    .unwrap();
    assert_eq!(report.commits, commits);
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

    // 1. intro alpha_fn: c1 then c2, the introducer first as `git log -S`, the set as `git log -L`
    let alpha_fn = api.intro(named("alpha_fn")).unwrap();
    assert_eq!(commits_of(&alpha_fn), [c(0), c(1)], "{alpha_fn:?}");
    assert_eq!(log_pickaxe_first(&repo, "fn alpha_fn"), Some(c(0)));
    assert_eq!(log_lines(&repo, 2, 4), BTreeSet::from([c(0), c(1)]));
    assert!(alpha_fn.results.iter().all(|r| r.chunk.is_none()));
    assert_eq!(alpha_fn.results[1].subject, "Return ten from alpha_fn");

    // 2. intro BetaFn: c1 then c3 (the deletion inside it), as `git log -S` and `git log -L`
    let beta = api.intro(named("BetaFn")).unwrap();
    assert_eq!(commits_of(&beta), [c(0), c(2)], "{beta:?}");
    assert_eq!(log_pickaxe_first(&repo, "fn BetaFn"), Some(c(0)));
    assert_eq!(log_lines(&repo, 6, 7), BTreeSet::from([c(0), c(2)]));

    // 3. blame alpha_fn: c2's explainer K2 first, then K3 touched only by the child commit c3;
    // c1 is explained by K2 of its child c2
    let blame = api.blame(named("alpha_fn")).unwrap();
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
    // a snake-case name: 6000 over one target (the separator makes it specific)
    assert!(score.is_some_and(|s| (s - 0.6).abs() < 1e-9), "{score:?}");

    // 4. blame src/lib.rs:2 (0-based, alpha_fn's `10` at the head) by enclosing range: alpha_fn's
    // answer, and `git blame` names c2 for that line
    let line = api.blame(at_line(2)).unwrap();
    assert_eq!(line.results, blame.results);
    assert!(
        line.symbols.iter().any(|r| r.contains("alpha_fn")),
        "{line:?}"
    );
    assert_eq!(blame_line(&repo, 3), c(1));

    // 5. blame src/lib.rs:5 (BetaFn's signature at the head): c1 with no explaining chunk (no
    // document of c1 or c2 names BetaFn), c3 with K3; `git blame` names c1 for that line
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
    // git finds BetaFn, but this host's views never held it (as cfg-gated code): no rows
    assert_eq!(
        log_pickaxe_first(&repo, "fn BetaFn"),
        Some(commits[0].clone())
    );
    for r in [
        api.intro(named("BetaFn")).unwrap(),
        api.blame(named("BetaFn")).unwrap(),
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
        ..named("alpha_fn")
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
    // the typed limit refusal, not its text (end review Md10)
    for refused in [api.intro(with(Some(1501))), api.blame(with(Some(1501)))] {
        match refused {
            Err(ApiError::Store(StoreError::QueryLimit {
                limit: "limit",
                value: 1501,
            })) => {}
            other => panic!("1501 is refused naming limit: {other:?}"),
        }
    }
}

/// The history statements bind the rows the caller still needs (`?3`, counted from the offset
/// `?1`): a request fetches and decodes no more of `alpha_fn`'s rows than it takes, never a
/// whole page (a one-row request, `limit + 1`, at most 2; review R-Md10).
#[test]
fn history_statements_fetch_only_the_rows_still_needed() {
    use kaban_codegraph::queries::history::{BLAME, INTRO};
    use kaban_core::{QueryLimits, SqlValue, Statement, ViewName};
    let s = Scratch::new("kaban-git-intro", "bound");
    let Indexed { api, .. } = indexed(&s, true);
    let store = api.store();
    let ask = |sql: &str, params: Vec<SqlValue>| {
        let statement = Statement {
            sql: sql.to_owned(),
            params,
            view: ViewName::Main,
        };
        store
            .query(&statement, &QueryLimits::default())
            .unwrap()
            .rows
    };
    let alpha = match ask(
        "SELECT id FROM \"code:Symbol\" WHERE name = 'alpha_fn'",
        vec![],
    )
    .as_slice()
    {
        [row] => row[0].clone(),
        other => panic!("one alpha_fn row: {other:?}"),
    };
    let at = |offset: i64, rows: i64| {
        vec![
            SqlValue::Integer(offset),
            alpha.clone(),
            SqlValue::Integer(rows),
        ]
    };
    for sql in [INTRO, BLAME] {
        assert!(
            ask(sql, at(0, 1500)).len() >= 2,
            "the control reads every row"
        );
        assert_eq!(ask(sql, at(0, 1)).len(), 1, "only the rows still needed");
        assert_eq!(ask(sql, at(1, 2)).len(), 1, "counted from the offset");
    }
}
