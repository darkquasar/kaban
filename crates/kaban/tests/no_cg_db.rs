//! Code DB snapshots are gone (spec 11 T16, DEL-06): `kaban-index index --db` imports the
//! go-drivers commit into the project database, no `*.cg.db` file appears anywhere, and the
//! `kaban-codegraph` sources hold no table writes.

#![allow(clippy::unwrap_used)] // test code: failures are the assertion

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// The project root the committed go-drivers SCIP names (`mkfixture.sh`).
const FIXTURE_ROOT: &str = "/tmp/kaban-fixture-go-drivers/go-drivers";

/// A scratch directory removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    /// A directory under `/tmp` whose `go-drivers` child has the fixture root's length, so the
    /// SCIP's project root can be rewritten in place (every protobuf length stays valid).
    fn new() -> Self {
        let base = fs::canonicalize("/tmp").unwrap();
        let prefix = format!("kbnocg{}", std::process::id());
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

fn kaban_index(home: &Path, args: &[&str]) -> Output {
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
        .output()
        .unwrap()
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
    let s = Scratch::new();
    let repo = s.0.join("go-drivers");
    go_drivers_repo(&repo);
    let (home, project, fakes) = (s.0.join("home"), s.0.join("project"), s.0.join("fakes"));
    for d in [&home, &project, &fakes] {
        fs::create_dir_all(d).unwrap();
    }
    let indexer = fake_scip_go(&fakes, &repo);
    let repo_arg = repo.to_str().unwrap();
    let out = kaban_index(&home, &["trust", "--repo", repo_arg]);
    assert!(
        out.status.success(),
        "trust: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let db = project.join("kaban.db");
    let out = kaban_index(
        &home,
        &[
            "index",
            "--repo",
            repo_arg,
            "--db",
            db.to_str().unwrap(),
            "--indexer",
            &format!("go={}", indexer.display()),
            "--isolation",
            "off",
        ],
    );
    assert!(
        out.status.success(),
        "index: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        db.is_file(),
        "the commit is imported into the project database"
    );
    let mut found = Vec::new();
    cg_dbs(&s.0, &mut found);
    assert!(
        found.is_empty(),
        "no code DB snapshot is written: {found:?}"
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
