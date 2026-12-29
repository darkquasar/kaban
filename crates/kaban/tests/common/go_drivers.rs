//! The go-drivers code producer for black-box tests (spec 11 T20): the committed go-drivers
//! history replayed into a scratch repository, a fake `scip-go` that copies the committed SCIP
//! (its project root rewritten in place), and the real `kaban-index index --db` importing the
//! checked-out commit into a project database.
//!
//! Included from a test file with `#[path = "common/go_drivers.rs"] mod go_drivers;`.

#![allow(dead_code)] // each test binary uses a subset
#![allow(clippy::unwrap_used)] // test code: failures are the assertion

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// The project root the committed go-drivers SCIP names (`mkfixture.sh`).
pub(crate) const FIXTURE_ROOT: &str = "/tmp/kaban-fixture-go-drivers/go-drivers";

/// A scratch directory removed on drop (one per test, also when tests share a process).
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    /// A directory under `/tmp` whose `go-drivers` child has the fixture root's length, so the
    /// SCIP's project root can be rewritten in place (every protobuf length stays valid).
    pub(crate) fn new() -> Self {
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

pub(crate) fn fixtures() -> PathBuf {
    Path::new(ROOT).join("../../fixtures/codegraph/go-drivers")
}

pub(crate) fn git(dir: &Path, args: &[&str], date: &str) {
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
pub(crate) fn go_drivers_repo(dir: &Path) {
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
pub(crate) fn fake_scip_go(dir: &Path, repo: &Path) -> PathBuf {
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

/// `bin` started through `/bin/bash` with every descriptor above stderr closed first: the
/// binaries admitting git refuse inherited descriptors.
pub(crate) fn without_inherited_fds(bin: &Path) -> Command {
    let close = "for fd in /dev/fd/*; do n=${fd##*/}; [ \"$n\" -gt 2 ] && eval \"exec $n>&-\"; done 2>/dev/null; exec \"$0\" \"$@\"";
    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c").arg(close).arg(bin);
    cmd
}

pub(crate) fn kaban_index(home: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let bin = Path::new(env!("CARGO_BIN_EXE_kaban")).with_file_name("kaban-index");
    assert!(bin.is_file(), "build kaban-index first: {}", bin.display());
    without_inherited_fds(&bin)
        .args(args)
        .env("KABAN_HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(envs.iter().copied())
        .output()
        .unwrap()
}

/// The `kaban` binary run in `cwd` (its bound workspace is the enclosing repository's name).
pub(crate) fn kaban(home: &Path, cwd: &Path, args: &[&str]) -> Output {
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
pub(crate) struct Fixture {
    pub(crate) s: Scratch,
    pub(crate) repo: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) db: PathBuf,
    pub(crate) indexer: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Self {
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

    pub(crate) fn trust(&self) {
        let out = kaban_index(&self.home, &["trust", "--repo", self.repo_arg()], &[]);
        assert!(
            out.status.success(),
            "trust: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub(crate) fn repo_arg(&self) -> &str {
        self.repo.to_str().unwrap()
    }

    /// `kaban-index index --db` of the checked-out commit.
    pub(crate) fn index(&self, envs: &[(&str, &str)]) -> Output {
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

    pub(crate) fn index_ok(&self, envs: &[(&str, &str)]) {
        let out = self.index(envs);
        assert!(
            out.status.success(),
            "index: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// The `Open` method's key in the go-drivers index.
pub(crate) const OPEN_KEY: &str =
    "scip-go gomod example.com/drivers . `example.com/drivers/drivers`/PostgresDriver#Open().";
