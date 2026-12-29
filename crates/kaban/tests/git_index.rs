//! `kaban git-index` (spec 11 T19, GIT-01) through the binary on the three-commit fixture of
//! `kaban-ingest/tests/fixtures/git/make.sh`: the whole history is indexed (no code view is
//! imported, so every commit is reported without one), and a process that git's strict
//! admission refuses (an inherited descriptor) is refused before anything is written. The
//! binary starts through `/bin/bash` closing the descriptors this test inherited without
//! `FD_CLOEXEC` (nextest under `flock(1)`), so the production `Refuse` policy holds.

#![cfg(feature = "ingest")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use common::Scratch;
use serde_json::Value;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The fixture repository under `s`.
fn fixture(s: &Scratch) -> PathBuf {
    let repo = s.0.join("repo");
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../kaban-ingest/tests/fixtures/git/make.sh");
    let status = Command::new("/bin/sh")
        .arg(script)
        .arg(&repo)
        .status()
        .unwrap();
    assert!(status.success());
    repo
}

/// `kaban --json --db <scratch> git-index --repo <repo> <range>` in a child holding only the
/// standard descriptors, plus whatever `prelude` opens first.
fn git_index(s: &Scratch, repo: &Path, range: &str, prelude: &str) -> Output {
    let closes = kaban_core::process::inheritable_fds()
        .expect("descriptor observation is required")
        .iter()
        .fold(String::new(), |mut acc, n| {
            let _ = write!(acc, " {n}>&-");
            acc
        });
    Command::new("/bin/bash")
        .arg("-c")
        .arg(format!("exec{closes}\n{prelude}exec \"$0\" \"$@\"\n"))
        .arg(env!("CARGO_BIN_EXE_kaban"))
        .current_dir(&s.0)
        .args(["--json", "--db", s.db().to_str().unwrap(), "git-index"])
        .args(["--repo", repo.to_str().unwrap(), range])
        .env("KABAN_HOME", s.home())
        .env_remove("KABAN_DB")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn git_index_writes_the_fixture_history_and_reports_it() {
    let s = Scratch::new("kaban-git-index", "fixture");
    let repo = fixture(&s);
    let out = git_index(&s, &repo, "HEAD", "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git-index failed:\n{stderr}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["commits"].as_array().unwrap().len(), 3, "{report}");
    assert_eq!(report["hunks"], 7, "{report}");
    assert_eq!(report["without_view"], report["commits"], "{report}");
    assert_eq!(report["failed"], serde_json::json!([]), "{report}");
    // the rows are stored, visible to another process, in the workspace kaban-index derives
    // from the target repository (its root's name), not the caller's directory's
    let stats = Command::new(env!("CARGO_BIN_EXE_kaban"))
        .current_dir(&s.0)
        .args(["--json", "--db", s.db().to_str().unwrap()])
        .args(["--workspace", "repo", "stats"])
        .env("KABAN_HOME", s.home())
        .env_remove("KABAN_DB")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(stats.status.success());
    let stats: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(stats["by_kind"]["git:Commit"], 3, "{stats}");
    assert_eq!(stats["by_kind"]["git:Hunk"], 7, "{stats}");
}

/// A commit whose metadata is over git's output cap fails by name, and the run exits 1 with the
/// report on stdout (review Md3).
#[test]
fn git_index_exits_nonzero_when_a_commit_failed() {
    let s = Scratch::new("kaban-git-index", "failed");
    let repo = fixture(&s);
    let message = s.0.join("message");
    std::fs::write(&message, "x".repeat(1_100_000)).unwrap();
    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg("git -c commit.gpgsign=false commit -q --allow-empty -F \"$0\"")
        .arg(&message)
        .current_dir(&repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .status()
        .unwrap();
    assert!(status.success());
    let out = git_index(&s, &repo, "HEAD", "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["commits"].as_array().unwrap().len(), 3, "{report}");
    assert_eq!(report["failed"].as_array().unwrap().len(), 1, "{report}");
}

/// A linked worktree whose directory name the policy refuses: the common git directory passes
/// the gate, but the workspace derived from the checkout's name would carry the refused word
/// into stored rows. It is refused before the store opens, the diagnostic naming no content
/// (end review M3).
#[test]
fn git_index_refuses_a_derived_workspace_the_policy_refuses() {
    let s = Scratch::new("kaban-git-index", "workspace");
    let repo = fixture(&s);
    let linked = s.0.join("secretword");
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&linked)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success());
    let policy = s.0.join("policy.yaml");
    std::fs::write(
        &policy,
        "words:\n  - {term: secretword, action: reject, id: path-word}\n",
    )
    .unwrap();
    let prelude = format!(
        "unset KABAN_WORKSPACE\nexport KABAN_POLICY='{}'\n",
        policy.display()
    );
    let out = git_index(&s, &linked, "HEAD", &prelude);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    assert_eq!(out.stdout, [] as [u8; 0]);
    assert!(!stderr.contains("secretword"), "content-free:\n{stderr}");
    assert!(!s.db().exists(), "refused before the store opens");
}

/// The service binds the same derived workspace when none is named: inside that worktree a
/// write is refused at bind time, content-free, and nothing reaches the store (R-M4).
#[test]
fn service_refuses_a_derived_workspace_the_policy_refuses() {
    let s = Scratch::new("kaban-git-index", "service-ws");
    let repo = fixture(&s);
    let linked = s.0.join("secretword");
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&linked)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success());
    let policy = s.0.join("policy.yaml");
    std::fs::write(
        &policy,
        "words:\n  - {term: secretword, action: reject, id: path-word}\n",
    )
    .unwrap();
    let kaban = |dir: &Path, args: &[&str], policy: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kaban"));
        cmd.current_dir(dir)
            .args(["--json", "--db", s.db().to_str().unwrap()])
            .args(args)
            .env("KABAN_HOME", s.home())
            .env_remove("KABAN_DB")
            .env_remove("KABAN_WORKSPACE")
            .env_remove("KABAN_POLICY")
            .stdin(Stdio::null());
        if let Some(p) = policy {
            cmd.env("KABAN_POLICY", p);
        }
        cmd.output().unwrap()
    };
    let out = kaban(
        &linked,
        &["remember", "Fact", "never stored"],
        Some(&policy),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    assert_eq!(out.stdout, [] as [u8; 0]);
    assert!(!stderr.contains("secretword"), "content-free:\n{stderr}");
    // nothing was written under the derived name
    let read = kaban(&s.0, &["--workspace", "secretword", "stats"], None);
    assert!(read.status.success());
    let counts: Value = serde_json::from_slice(&read.stdout).unwrap();
    assert_eq!(counts["by_kind"]["Fact"], Value::Null, "{counts}");
}

#[test]
fn git_index_refuses_a_process_git_admission_refuses() {
    let s = Scratch::new("kaban-git-index", "refused");
    let repo = fixture(&s);
    let out = git_index(&s, &repo, "HEAD", "exec 9>/dev/null\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    assert_eq!(out.stdout, [] as [u8; 0]);
    assert!(
        stderr.contains("inherited an open file descriptor (fd 9)"),
        "the refusal names the descriptor:\n{stderr}"
    );
    assert!(
        !s.db().exists(),
        "nothing is written before git is admitted"
    );
}
