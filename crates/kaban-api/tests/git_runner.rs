//! `GitRunner` deadline (core-plan C3.3, R-C3.2-4; the surviving oracle of the deleted
//! currency goldens, DEL-08): a git that hangs with a grandchild holding its stdout pipe is
//! answered `GitError::Timeout` within the slice budget, and the process-group kill reaches
//! the grandchild. Compaction's retention keeps the git-live commits (Q7): ref tips, annotated
//! tags peeled to their commit and worktree heads; refs it cannot read, or a database whose code
//! was imported from another repository, skip retention, with the reason in the report.
//! Invented data.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use kaban_api::{
    ApiConfig, CatalogMaintenance, CatalogStatus, CatalogVerify, CodeError, CompactReport,
    GitError, GitRunner, KabanApi,
};
use kaban_codegraph::ReadError;
use kaban_core::{
    Actor, CodeLayerInput, CommitSha, IngestStore, StoreError, WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_index::identity_cli;
use kaban_storage_engine::SqliteStore;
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

/// A catalog port that records the git-live set of each compaction, holding the code of the
/// repository its second field names.
#[derive(Default)]
struct Recorder(Mutex<Vec<Option<Vec<CommitSha>>>>, Option<String>);

impl Recorder {
    /// A catalog holding the code of the repository `repo_id`.
    fn of(repo_id: String) -> Arc<Self> {
        Arc::new(Self(Mutex::default(), Some(repo_id)))
    }
}

impl CatalogMaintenance for Recorder {
    fn compact(&self, git_live: Option<&[CommitSha]>) -> Result<CompactReport, StoreError> {
        self.0.lock().unwrap().push(git_live.map(<[_]>::to_vec));
        Ok(CompactReport::default())
    }
    fn code_repository_is(&self, repo_id: &str) -> Result<Option<bool>, StoreError> {
        Ok(self.1.as_ref().map(|held| held == repo_id))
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

/// The id `kaban-index` imports the code of the git common directory `common_dir` under, with
/// the key of `<home>/keys`.
fn repo_id(home: &Path, common_dir: &Path) -> String {
    let key = identity_cli::open_key(home).unwrap();
    let common = std::fs::canonicalize(common_dir).unwrap();
    identity_cli::repo_id_gated(
        &kaban_policy::Policy::empty(),
        &key,
        common.to_str().unwrap(),
    )
    .unwrap()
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

    let catalog = Recorder::of(repo_id(&scratch.0, &repo.join(".git")));
    let report = service(Arc::clone(&catalog), Some(&repo))
        .compact(&scratch.keys())
        .unwrap();
    assert_eq!(report.retention_skipped, None, "{report:?}");
    let mut expected: Vec<CommitSha> = [c1, c2, c3].iter().map(|c| c.parse().unwrap()).collect();
    expected.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    assert_eq!(catalog.0.lock().unwrap().pop(), Some(Some(expected)));

    // not a repository: retention is skipped for the pass, and the report says why
    let plain = scratch.0.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    for root in [Some(plain.as_path()), None] {
        let report = service(Arc::clone(&catalog), root)
            .compact(&scratch.keys())
            .unwrap();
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
        // `${10}` is the subcommand after `--no-pager`, the three `-c` overrides and `-C <root>`
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"${{10}}\" in\n  rev-parse) echo . ;;\n  for-each-ref) echo '{sha} ' ;;\n  worktree) printf '{listing}' ;;\nesac\n"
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
        // the catalog holds this repository's code: only the listing can skip retention
        let catalog = Recorder::of(repo_id(&scratch.0, &scratch.0));
        let report = service_with(Arc::clone(&catalog), Some(&scratch.0), git)
            .compact(&scratch.keys())
            .unwrap();
        assert!(
            report.retention_skipped.is_some(),
            "{listing:?}: {report:?}"
        );
        assert_eq!(catalog.0.lock().unwrap().pop(), Some(None), "{listing:?}");
    }
}

#[test]
fn compaction_keeps_the_refs_of_the_repository_its_code_came_from_only() {
    // `kaban --db <A>/kaban.db compact` run inside B must not keep B's refs for A
    let scratch = common::Scratch::new("kaban-git-live", "foreign");
    let repo = |name: &str| {
        let root = scratch.0.join(name);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", name]);
        root
    };
    let (a, b) = (repo("a"), repo("b"));
    let catalog = Recorder::of(repo_id(&scratch.0, &a.join(".git")));

    let report = service(Arc::clone(&catalog), Some(&b))
        .compact(&scratch.keys())
        .unwrap();
    assert!(report.retention_skipped.is_some(), "{report:?}");
    assert_eq!(catalog.0.lock().unwrap().pop(), Some(None));

    // the same database compacted inside A keeps A's refs
    let report = service(Arc::clone(&catalog), Some(&a))
        .compact(&scratch.keys())
        .unwrap();
    assert_eq!(report.retention_skipped, None, "{report:?}");
    let head: CommitSha = git(&a, &["rev-parse", "HEAD"]).parse().unwrap();
    assert_eq!(catalog.0.lock().unwrap().pop(), Some(Some(vec![head])));

    // a database without code keeps nothing live
    let report = service(Arc::new(Recorder::default()), Some(&a))
        .compact(&scratch.keys())
        .unwrap();
    assert!(report.retention_skipped.is_some(), "{report:?}");
}

/// Import an empty code layer of `commit` over `parent` with the producer `meta` (spec 11 T16:
/// `kaban-index index --db` ends in the same `apply_batch`).
fn import_empty(store: &SqliteStore, commit: &str, parent: Option<&str>, meta: &[(&str, &str)]) {
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: "fixture".into(),
        commit: commit.parse().unwrap(),
        parent: parent.map(|p| p.parse().unwrap()),
        committed_at_ms: 0,
        nodes: Vec::new(),
        edges: Vec::new(),
        meta: meta
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    });
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

/// The service over `store` at `root`, bound to the repository whose code `catalog` holds
/// (the key under `keys`).
fn bound_service(
    store: &Arc<SqliteStore>,
    root: &Path,
    catalog: Arc<Recorder>,
    keys: &Path,
) -> KabanApi {
    let config = ApiConfig {
        repo_root: Some(root.to_path_buf()),
        ..ApiConfig::default()
    };
    KabanApi::with_config(
        store.clone(),
        kaban_policy::Policy::empty(),
        store.signer(),
        config,
    )
    .with_git(GitRunner {
        timeout: Duration::from_secs(10),
        ..GitRunner::default()
    })
    .with_catalog(catalog)
    .with_code_binding(keys)
}

/// A repository with one commit and a clone of it at the same commit, in `scratch`.
fn repository_and_clone(
    scratch: &common::Scratch,
) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let repo = scratch.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "c0"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let clone = scratch.0.join("clone");
    git(
        &scratch.0,
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), head);
    (repo, clone, head)
}

/// Spec 11 T17 (midpoint M1): the head's view answers only for the repository the store's
/// code was imported from, probed directly: a live import with no rows resolves exactly, and
/// another clone at the same commit (another repository id) has no snapshot.
#[test]
fn a_bound_head_resolves_its_own_repositorys_live_view_and_no_other_clones() {
    let scratch = common::Scratch::new("kaban-git-bound", "clone");
    let (repo, clone, head) = repository_and_clone(&scratch);
    let store = Arc::new(SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap());
    import_empty(&store, &head, None, &[]);
    let catalog = Recorder::of(repo_id(&scratch.0, &repo.join(".git")));

    let own = bound_service(&store, &repo, Arc::clone(&catalog), &scratch.keys())
        .resolve_current()
        .unwrap();
    assert_eq!(
        (own.r#ref.commit.as_str(), own.r#ref.exact),
        (head.as_str(), true)
    );

    let other = bound_service(&store, &clone, catalog, &scratch.keys()).resolve_current();
    assert_eq!(other.unwrap_err(), CodeError::NoSnapshot);
}

/// Spec 11 T17 (midpoint M7, amendment 6): a live head view the reader cannot admit keeps its
/// named failure instead of answering from an ancestor, and later reads name the two format
/// refusals apart.
#[test]
fn a_live_head_view_that_cannot_be_admitted_keeps_its_failure() {
    let scratch = common::Scratch::new("kaban-git-bound", "admit");
    let (repo, _clone, _) = repository_and_clone(&scratch);
    let parent = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "c1"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let store = Arc::new(SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap());
    import_empty(&store, &parent, None, &[]);
    import_empty(&store, &head, Some(&parent), &[("schema_version", "one")]);
    let catalog = Recorder::of(repo_id(&scratch.0, &repo.join(".git")));

    let resolved = bound_service(&store, &repo, catalog, &scratch.keys()).resolve_current();
    assert_eq!(
        resolved.unwrap_err().to_string(),
        "code graph read failed (malformed)"
    );

    let class = |e: StoreError| CodeError::from(ReadError::Store(e)).to_string();
    assert_eq!(
        class(StoreError::CodeRefused("parent_needs_reimport")),
        "code graph read failed (parent_needs_reimport)"
    );
    assert_eq!(
        class(StoreError::CodeRefused("fact_format")),
        "code graph read failed (fact_format)"
    );
    assert_eq!(
        class(StoreError::QueryLimit {
            limit: "value_bytes",
            value: 1
        }),
        "code graph read failed (value_bytes)"
    );
    assert_eq!(
        CodeError::from(ReadError::OutOfRange { argument: "rows" }).to_string(),
        "out_of_range: the request exceeds the rows bound; narrow it"
    );
}

/// Spec 11 T17 END (M1): a bound service reads `codegraph.key` only through the private-file
/// checks and never creates it. No key resolves no snapshot and leaves none behind; a key with
/// a group or other bit, or a symbolic link to a private key, is refused by name; a refusal is
/// not kept, so the same service resolves once the key is private again.
#[test]
fn a_bound_service_reads_the_codegraph_key_privately_and_never_creates_it() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = common::Scratch::new("kaban-git-bound", "key");
    let (repo, _clone, head) = repository_and_clone(&scratch);
    let store = Arc::new(SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap());
    import_empty(&store, &head, None, &[]);
    let key = scratch.keys().join("codegraph.key");
    let mode = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    let missing = bound_service(&store, &repo, Recorder::of("x".into()), &scratch.keys());
    assert_eq!(
        missing.resolve_current().unwrap_err(),
        CodeError::NoSnapshot
    );
    assert!(!key.exists(), "the server never creates the key");

    let catalog = Recorder::of(repo_id(&scratch.0, &repo.join(".git")));
    let api = bound_service(&store, &repo, catalog, &scratch.keys());
    let refused = "code graph read failed (codegraph_key)";
    mode(&key, 0o644);
    assert_eq!(api.resolve_current().unwrap_err().to_string(), refused);
    let real = scratch.keys().join("real.key");
    std::fs::rename(&key, &real).unwrap();
    mode(&real, 0o600);
    std::os::unix::fs::symlink(&real, &key).unwrap();
    assert_eq!(api.resolve_current().unwrap_err().to_string(), refused);
    std::fs::remove_file(&key).unwrap();
    std::fs::rename(&real, &key).unwrap();
    assert!(api.resolve_current().unwrap().r#ref.exact);
}

/// Spec 11 T17 END: an explicit commit git knows is `commit_not_indexed` on a database that
/// holds no code yet; another clone at the same commit stays `no_snapshot` once code is in.
#[test]
fn an_explicit_commit_on_a_fresh_database_is_not_indexed() {
    let scratch = common::Scratch::new("kaban-git-bound", "fresh");
    let (repo, clone, head) = repository_and_clone(&scratch);
    let store = Arc::new(SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap());
    let id = repo_id(&scratch.0, &repo.join(".git"));
    let fresh = bound_service(
        &store,
        &repo,
        Arc::new(Recorder::default()),
        &scratch.keys(),
    );
    assert_eq!(
        fresh.resolve_at(Some(&head)).unwrap_err(),
        CodeError::CommitNotIndexed
    );
    import_empty(&store, &head, None, &[]);
    let other = bound_service(&store, &clone, Recorder::of(id), &scratch.keys());
    assert_eq!(
        other.resolve_at(Some(&head)).unwrap_err(),
        CodeError::NoSnapshot
    );
}
