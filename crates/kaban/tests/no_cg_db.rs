//! Code DB snapshots are gone (spec 11 T16, DEL-06): `kaban-index index --db` imports the
//! go-drivers commit into the project database, no `*.cg.db` file appears anywhere, and the
//! `kaban-codegraph` sources hold no table writes.

#![allow(clippy::unwrap_used)] // test code: failures are the assertion

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// The project root the committed go-drivers SCIP names (`mkfixture.sh`).
const FIXTURE_ROOT: &str = "/tmp/kaban-fixture-go-drivers/go-drivers";

/// A scratch directory removed on drop (one per test, also when tests share a process).
struct Scratch(PathBuf);

impl Scratch {
    /// A directory under `/tmp` whose `go-drivers` child has the fixture root's length, so the
    /// SCIP's project root can be rewritten in place (every protobuf length stays valid).
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = fs::canonicalize("/tmp").unwrap();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let prefix = format!("kbnocg{}-{n}", std::process::id());
        let width = FIXTURE_ROOT.len() - base.as_os_str().len() - "//go-drivers".len();
        assert!(width >= prefix.len(), "the temp base is too long");
        let dir = base.join(format!("{prefix:x<width$}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixtures() -> PathBuf {
    Path::new(ROOT).join("../../fixtures/codegraph/go-drivers")
}

fn git(dir: &Path, args: &[&str], date: &str) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "kaban fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@kaban.invalid")
        .env("GIT_COMMITTER_NAME", "kaban fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@kaban.invalid")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

/// The scripted go-drivers history (C1, C2) as `mkfixture.sh` builds it.
fn go_drivers_repo(dir: &Path) {
    let st = Command::new("cp")
        .arg("-R")
        .arg(fixtures().join("repo"))
        .arg(dir)
        .status()
        .unwrap();
    assert!(st.success());
    let (d1, d2) = ("2026-10-26T08:16:02Z", "2026-10-26T09:04:36Z");
    git(dir, &["init", "-q", "-b", "main"], d1);
    git(dir, &["add", "-A"], d1);
    git(dir, &["commit", "-q", "-m", "C1: drivers fixture"], d1);
    git(dir, &["mv", "drivers/mem.go", "drivers/memory.go"], d2);
    let pg = dir.join("drivers/postgres.go");
    let text = fs::read_to_string(&pg).unwrap();
    fs::write(
        &pg,
        text.replace("\t_ = marker\n", "\t_ = marker\n\t_ = dsn\n"),
    )
    .unwrap();
    git(dir, &["add", "-A"], d2);
    git(
        dir,
        &[
            "commit",
            "-q",
            "-m",
            "C2: rename mem.go, extend PostgresDriver.Open",
        ],
        d2,
    );
}

/// A fake `scip-go` copying the committed go-drivers index (with or without tests), its
/// project root rewritten to `repo`.
fn fake_scip_go(dir: &Path, repo: &Path) -> PathBuf {
    let root = repo.to_str().unwrap();
    assert_eq!(root.len(), FIXTURE_ROOT.len());
    for name in ["index.scip", "index-notest.scip"] {
        let bytes = fs::read(fixtures().join(name)).unwrap();
        let (from, to) = (FIXTURE_ROOT.as_bytes(), root.as_bytes());
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i..].starts_with(from) {
                out.extend_from_slice(to);
                i += from.len();
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        fs::write(dir.join(name), out).unwrap();
    }
    let script = dir.join("scip-go");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nout=\"\"; src=index.scip; prev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"--output\" ]; then out=\"$a\"; fi\n  if [ \"$a\" = \"--skip-tests\" ]; then src=index-notest.scip; fi\n  prev=\"$a\"\ndone\ncp '{}'/\"$src\" \"$out\"\n",
            dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn kaban_index(home: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let bin = Path::new(env!("CARGO_BIN_EXE_kaban")).with_file_name("kaban-index");
    assert!(bin.is_file(), "build kaban-index first: {}", bin.display());
    // the binary refuses inherited descriptors: close every one above stderr first
    let close = "for fd in /dev/fd/*; do n=${fd##*/}; [ \"$n\" -gt 2 ] && eval \"exec $n>&-\"; done 2>/dev/null; exec \"$0\" \"$@\"";
    Command::new("/bin/bash")
        .arg("-c")
        .arg(close)
        .arg(bin)
        .args(args)
        .env("KABAN_HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(envs.iter().copied())
        .output()
        .unwrap()
}

/// The `kaban` binary run in `cwd` (its bound workspace is the enclosing repository's name).
fn kaban(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kaban"))
        .args(args)
        .current_dir(cwd)
        .env("KABAN_HOME", home)
        .env_remove("KABAN_WORKSPACE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

/// A trusted go-drivers repository at C2, its fake indexer and an empty project directory.
struct Fixture {
    s: Scratch,
    repo: PathBuf,
    home: PathBuf,
    db: PathBuf,
    indexer: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let s = Scratch::new();
        let repo = s.0.join("go-drivers");
        go_drivers_repo(&repo);
        let (home, project, fakes) = (s.0.join("home"), s.0.join("project"), s.0.join("fakes"));
        for d in [&home, &project, &fakes] {
            fs::create_dir_all(d).unwrap();
        }
        let indexer = fake_scip_go(&fakes, &repo);
        let fx = Self {
            db: project.join("kaban.db"),
            s,
            repo,
            home,
            indexer,
        };
        fx.trust();
        fx
    }

    fn trust(&self) {
        let out = kaban_index(&self.home, &["trust", "--repo", self.repo_arg()], &[]);
        assert!(
            out.status.success(),
            "trust: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo_arg(&self) -> &str {
        self.repo.to_str().unwrap()
    }

    /// `kaban-index index --db` of the checked-out commit.
    fn index(&self, envs: &[(&str, &str)]) -> Output {
        kaban_index(
            &self.home,
            &[
                "index",
                "--repo",
                self.repo_arg(),
                "--db",
                self.db.to_str().unwrap(),
                "--indexer",
                &format!("go={}", self.indexer.display()),
                "--isolation",
                "off",
            ],
            envs,
        )
    }

    fn index_ok(&self, envs: &[(&str, &str)]) {
        let out = self.index(envs);
        assert!(
            out.status.success(),
            "index: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Every `*.cg.db` path under `dir`.
fn cg_dbs(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            cg_dbs(&path, found);
        } else if path.to_string_lossy().ends_with(".cg.db") {
            found.push(path);
        }
    }
}

#[test]
fn indexing_go_drivers_into_a_project_leaves_no_code_db_file() {
    let fx = Fixture::new();
    fx.index_ok(&[]);
    assert!(
        fx.db.is_file(),
        "the commit is imported into the project database"
    );
    let mut found = Vec::new();
    cg_dbs(&fx.s.0, &mut found);
    assert!(
        found.is_empty(),
        "no code DB snapshot is written: {found:?}"
    );
}

/// The `Open` method's key in the go-drivers index.
const OPEN_KEY: &str =
    "scip-go gomod example.com/drivers . `example.com/drivers/drivers`/PostgresDriver#Open().";

#[test]
fn kaban_finds_an_indexed_symbol_in_the_repository_workspace() {
    let fx = Fixture::new();
    fx.index_ok(&[]);
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&fx.repo)
        .output()
        .unwrap();
    let head = String::from_utf8(head.stdout).unwrap();
    let gone = OPEN_KEY.replace("#Open().", "#Gone().");
    let db = fx.db.to_str().unwrap();
    for key in [OPEN_KEY, gone.as_str()] {
        let anchor = serde_json::json!({
            "repo": "go-drivers", "commit": head.trim(), "tool": "manual",
            "relative_path": "drivers/postgres.go", "symbol": key,
        });
        let out = kaban(
            &fx.home,
            &fx.repo,
            &[
                "--db",
                db,
                "remember",
                "Fact",
                &format!("anchored at {key}"),
                "--ref",
                &anchor.to_string(),
            ],
        );
        assert!(
            out.status.success(),
            "remember: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = kaban(&fx.home, &fx.repo, &["--db", db, "doctor"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "stale_anchors")
        .unwrap();
    let detail = check["detail"].as_str().unwrap();
    // the imported Symbol rows are in the workspace kaban binds: only the missing key is stale
    assert!(
        detail.starts_with("n: 1;") && detail.contains("#Gone().") && !detail.contains("#Open()."),
        "the anchors are checked against the imported rows: {detail}"
    );
}

#[test]
fn remember_derives_a_symbol_from_the_workspace_it_writes_to() {
    let fx = Fixture::new();
    fx.index_ok(&[("KABAN_WORKSPACE", "drivers-team")]);
    let anchor = serde_json::json!({
        "repo": "go-drivers", "commit": "730da84", "tool": "manual",
        "relative_path": "drivers/postgres.go", "name_path": "PostgresDriver/Open",
    });
    let db = fx.db.to_str().unwrap();
    let out = kaban(
        &fx.home,
        &fx.repo,
        &[
            "--db",
            db,
            "remember",
            "Fact",
            "the postgres driver opens a pool",
            "--workspace-id",
            "drivers-team",
            "--ref",
            &anchor.to_string(),
        ],
    );
    assert!(
        out.status.success(),
        "remember: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let conn = rusqlite::Connection::open(&fx.db).unwrap();
    let symbol: Option<String> = conn
        .query_row(
            "SELECT json_extract(props, '$.symbol') FROM node \
             WHERE kind = 'CodeRef' AND workspace_id = 'drivers-team'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        symbol.as_deref(),
        Some(OPEN_KEY),
        "the key comes from the rows of the request's workspace"
    );
}

#[test]
fn the_import_is_written_as_the_configured_actor() {
    let fx = Fixture::new();
    fx.index_ok(&[("KABAN_ACTOR_ID", "indexer-ci")]);
    let conn = rusqlite::Connection::open(&fx.db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT w.actor_id FROM changes c JOIN writer w ON w.id = c.writer_id \
             ORDER BY 1",
        )
        .unwrap();
    let actors: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        actors,
        ["indexer-ci"],
        "every change names the indexer's actor"
    );
}

#[test]
fn an_import_from_another_repository_is_refused_by_its_reason() {
    let fx = Fixture::new();
    fx.index_ok(&[]);
    // a new repository-id key gives the same checkout another repository identity
    fs::remove_file(fx.home.join("keys/codegraph.key")).unwrap();
    fs::remove_dir_all(fx.home.join("codegraph")).unwrap();
    fx.trust();
    let out = fx.index(&[]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (out.status.code(), &report["class"], &report["reason"]),
        (
            Some(4),
            &serde_json::json!("import_refused"),
            &serde_json::json!("foreign_repository")
        ),
        "{report}"
    );
}

#[test]
fn the_codegraph_sources_carry_no_table_writes() {
    let mut files = vec![Path::new(ROOT).join("../kaban-codegraph/src")];
    let mut hits = Vec::new();
    while let Some(path) = files.pop() {
        if path.is_dir() {
            files.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = fs::read_to_string(&path).unwrap();
            for needle in ["CREATE TABLE", "INSERT"] {
                if text.contains(needle) {
                    hits.push(format!("{}: {needle}", path.display()));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "kaban-codegraph writes no tables: {hits:?}"
    );
}
