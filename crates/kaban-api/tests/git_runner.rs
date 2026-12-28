//! `GitRunner` deadline (core-plan C3.3, R-C3.2-4; the surviving oracle of the deleted
//! currency goldens, DEL-08): a git that hangs with a grandchild holding its stdout pipe is
//! answered `GitError::Timeout` within the slice budget, and the process-group kill reaches
//! the grandchild. Compaction's retention keeps the git-live commits (Q7): ref tips, annotated
//! tags peeled to their commit and worktree heads; refs it cannot read skip retention, with the
//! reason in the report. Invented data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use kaban_api::{
    ApiConfig, CatalogMaintenance, CatalogStatus, CatalogVerify, CompactReport, GitError,
    GitRunner, KabanApi,
};
use kaban_core::{CommitSha, StoreError};
use kaban_store_sqlite::SqliteStore;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Whether `pid` is still a live process (a reaped or zombie process is not).
fn alive(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            // "<pid> (<comm>) <state> ..."; comm may contain spaces, so split after ')'
            let after = s.rsplit(')').next()?.trim_start();
            after.chars().next()
        })
        .is_some_and(|state| state != 'Z' && state != 'X')
}

#[test]
fn a_hanging_git_with_a_grandchild_holding_the_pipe_times_out_within_the_budget() {
    let scratch = common::Scratch::new("kaban-git-runner", "timeout");
    let root = scratch.0.clone();
    let pidfile = root.join("grandchild.pid");
    let wrapper = root.join("slow-git.sh");
    // the wrapper forks a grandchild that inherits the stdout pipe, then hangs itself
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexec sleep 30\n",
            pidfile.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let git = GitRunner {
        program: wrapper,
        timeout: Duration::from_millis(200),
    };
    let started = std::time::Instant::now();
    let result = git.run(&root, &["log", "--format="]);
    let took = started.elapsed();
    assert!(matches!(result, Err(GitError::Timeout(_))), "{result:?}");
    // the product deadline is 200 ms; the slice budget (core-plan C3.3) is 250 ms
    assert!(took < Duration::from_millis(250), "took {took:?}");
    // the grandchild inherited the pipe; the group kill reached it (R-C3.2-4)
    let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_owned();
    assert_ne!(pid, "");
    let deadline = std::time::Instant::now() + Duration::from_millis(200);
    while alive(&pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!alive(&pid), "grandchild {pid} survived the group kill");
}

/// A catalog port that records the git-live set of each compaction.
#[derive(Default)]
struct Recorder(Mutex<Vec<Option<Vec<CommitSha>>>>);

impl CatalogMaintenance for Recorder {
    fn compact(&self, git_live: Option<&[CommitSha]>) -> Result<CompactReport, StoreError> {
        self.0.lock().unwrap().push(git_live.map(<[_]>::to_vec));
        Ok(CompactReport::default())
    }
    fn recover(&self) -> Result<String, StoreError> {
        Ok(String::new())
    }
    fn verify(&self) -> Result<CatalogVerify, StoreError> {
        Ok(CatalogVerify::default())
    }
    fn status(&self) -> Result<CatalogStatus, StoreError> {
        Ok(CatalogStatus::default())
    }
    fn checkpoint_if_due(&self) -> Result<bool, StoreError> {
        Ok(false)
    }
    fn reindex_graph(&self) -> Result<(), StoreError> {
        Ok(())
    }
}

/// `git <args>` in `root` under a fixed identity and no user or system config; its stdout.
fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "kaban fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@kaban.invalid")
        .env("GIT_COMMITTER_NAME", "kaban fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@kaban.invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The service over `catalog`, bound to `repo_root`, with a git deadline no loaded host misses.
fn service(catalog: Arc<Recorder>, repo_root: Option<&Path>) -> KabanApi {
    service_with(
        catalog,
        repo_root,
        GitRunner {
            timeout: Duration::from_secs(10),
            ..GitRunner::default()
        },
    )
}

/// [`service`] running `git` as given.
fn service_with(catalog: Arc<Recorder>, repo_root: Option<&Path>, git: GitRunner) -> KabanApi {
    let store = Arc::new(SqliteStore::open_memory().unwrap());
    let signer = store.signer();
    let config = ApiConfig {
        repo_root: repo_root.map(Path::to_path_buf),
        ..ApiConfig::default()
    };
    KabanApi::with_config(store, kaban_policy::Policy::empty(), signer, config)
        .with_git(git)
        .with_catalog(catalog)
}

#[test]
fn compaction_keeps_the_git_live_commits_and_skips_retention_when_the_refs_cannot_be_read() {
    // c0 <- c1 (annotated tag v1) <- c2 (main) <- c3 (the detached worktree HEAD)
    let scratch = common::Scratch::new("kaban-git-live", "refs");
    let repo = scratch.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let commit = |message: &str| {
        git(&repo, &["commit", "-q", "--allow-empty", "-m", message]);
        git(&repo, &["rev-parse", "HEAD"])
    };
    let _c0 = commit("c0");
    let c1 = commit("c1");
    git(&repo, &["tag", "-a", "v1", "-m", "release"]);
    let c2 = commit("c2");
    git(&repo, &["checkout", "-q", "--detach"]);
    let c3 = commit("c3");
    let tag_object = git(&repo, &["rev-parse", "v1"]);
    assert_ne!(tag_object, c1, "v1 is an annotated tag object");

    let catalog = Arc::new(Recorder::default());
    let report = service(Arc::clone(&catalog), Some(&repo))
        .compact()
        .unwrap();
    assert_eq!(report.retention_skipped, None, "{report:?}");
    let mut expected: Vec<CommitSha> = [c1, c2, c3].iter().map(|c| c.parse().unwrap()).collect();
    expected.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    assert_eq!(catalog.0.lock().unwrap().pop(), Some(Some(expected)));

    // not a repository: retention is skipped for the pass, and the report says why
    let plain = scratch.0.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    for root in [Some(plain.as_path()), None] {
        let report = service(Arc::clone(&catalog), root).compact().unwrap();
        assert!(report.retention_skipped.is_some(), "{root:?}: {report:?}");
        assert_eq!(catalog.0.lock().unwrap().pop(), Some(None), "{root:?}");
    }
}

#[test]
fn an_incomplete_worktree_enumeration_skips_retention() {
    let scratch = common::Scratch::new("kaban-git-live", "incomplete");
    let sha = "1111111111111111111111111111111111111111";
    // a record without its `HEAD`, one without its `worktree` line, and no record at all: each
    // is an enumeration git did not finish, never a smaller live set
    let listings = [
        format!("worktree /a\nHEAD {sha}\nbranch refs/heads/main\n\nworktree /b\ndetached\n"),
        format!("worktree /a\nHEAD {sha}\n\nHEAD {sha}\n"),
        String::new(),
    ];
    for (i, listing) in listings.iter().enumerate() {
        let wrapper = scratch.0.join(format!("git-{i}.sh"));
        // `$6` is the subcommand after `--no-pager -C <root> -c core.fsmonitor=false`
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"$6\" in\n  for-each-ref) echo '{sha} ' ;;\n  worktree) printf '{listing}' ;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let git = GitRunner {
            program: wrapper,
            timeout: Duration::from_secs(10),
        };
        let catalog = Arc::new(Recorder::default());
        let report = service_with(Arc::clone(&catalog), Some(&scratch.0), git)
            .compact()
            .unwrap();
        assert!(
            report.retention_skipped.is_some(),
            "{listing:?}: {report:?}"
        );
        assert_eq!(catalog.0.lock().unwrap().pop(), Some(None), "{listing:?}");
    }
}
