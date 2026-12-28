//! S4 parity (TXT-01, plan Task 17 Step 4): the 36 exact-class `code_definition` selectors of
//! `kaban-index-tantivy/tests/fixtures/s4-parity-queries.jsonl` answer through the public MCP
//! tool exactly as kaban's own snapshot of `c15cd88` answered them. The oracle is the fixture's
//! `kq_output_summary`; the code rows come from a real Rust SCIP run of that commit, so the
//! test is `#[ignore]` and prints a visible `NOT RUN` marker without the producer, the real
//! toolchain, a built `kaban-index` or the baseline commit in this clone.
//!
//! ```text
//!   git archive c15cd88 --> <scratch>/kaban (one fresh commit)
//!   kaban-index trust / index --lang rust --indexer rust=<producer> --isolation off --db
//!     ==> code rows in <scratch>/kaban.db                 (KABAN_HOME = <scratch>/home)
//!   kaban serve (cwd = <scratch>/kaban) <== stdio: code_definition(target) per fixture row
//! ```
//!
//! The exact class is fixture rows 0-34 and 38 (zero-based): exact, ambiguous, path-qualified
//! and label-corrected names, and the one fragment (`Function configure`) whose answer is a
//! label correction. Every row is logged with its request and verdict; any miss fails.

#![cfg(feature = "code-graph")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion
#![allow(clippy::print_stderr)] // the visible `NOT RUN` marker and the per-row log

mod common;
#[path = "common/mcp_client.rs"]
mod mcp_client;

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::Scratch;
use mcp_client::{McpClient, Spawn};
use serde_json::{Value, json};

/// The commit whose snapshot answered the fixture.
const BASELINE: &str = "c15cd8805eff75509575deb8da8e7229f79efd99";

/// The zero-based fixture rows of the exact class.
const EXACT_ROWS: [usize; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31, 32, 33, 34, 38,
];

/// The explicit trusted inputs (the `mcp_rust_acceptance.rs` env names).
struct Inputs {
    producer: PathBuf,
    sysroot: PathBuf,
    index_bin: PathBuf,
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn inputs() -> Option<Inputs> {
    // `probe` is the executable relative to the variable's path (`None`: the path itself)
    let from_env = |var: &str, probe: Option<&str>| {
        let path = std::env::var_os(var).map(PathBuf::from)?;
        executable(&probe.map_or_else(|| path.clone(), |p| path.join(p))).then_some(path)
    };
    let Some(producer) = from_env("KABAN_TEST_RUST_PRODUCER", None) else {
        eprintln!(
            "NOT RUN: KABAN_TEST_RUST_PRODUCER is unset or not the installed kaban-rust-scip"
        );
        return None;
    };
    let Some(sysroot) = from_env("KABAN_TEST_RUST_SYSROOT", Some("bin/rustc")) else {
        eprintln!(
            "NOT RUN: KABAN_TEST_RUST_SYSROOT is unset or not the real 1.99.0 toolchain root"
        );
        return None;
    };
    let index_bin = std::env::var_os("KABAN_TEST_INDEX_BIN").map_or_else(
        || Path::new(env!("CARGO_BIN_EXE_kaban")).with_file_name("kaban-index"),
        PathBuf::from,
    );
    if !executable(&index_bin) {
        eprintln!(
            "NOT RUN: no kaban-index binary at {} (build it, or set KABAN_TEST_INDEX_BIN)",
            index_bin.display()
        );
        return None;
    }
    let known = Command::new("git")
        .current_dir(repo_root())
        .args(["cat-file", "-e", &format!("{BASELINE}^{{commit}}")])
        .status()
        .is_ok_and(|s| s.success());
    if !known {
        eprintln!("NOT RUN: the baseline commit {BASELINE} is not in this clone");
        return None;
    }
    Some(Inputs {
        producer,
        sysroot,
        index_bin,
    })
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "kaban fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@kaban.invalid")
        .env("GIT_COMMITTER_NAME", "kaban fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@kaban.invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// `kaban-index <args>` with the real toolchain first on `PATH`, in a child holding only the
/// standard descriptors (its `Refuse` descriptor policy, as in `mcp_rust_acceptance.rs`).
fn kaban_index(inputs: &Inputs, home: &Path, args: &[&str]) -> Value {
    let path = format!("{}:/usr/bin:/bin", inputs.sysroot.join("bin").display());
    let closes = kaban_core::process::inheritable_fds()
        .expect("descriptor observation is required")
        .iter()
        .fold(String::new(), |mut acc, n| {
            let _ = write!(acc, " {n}>&-");
            acc
        });
    let out: Output = Command::new("/bin/bash")
        .arg("-c")
        .arg(format!("exec{closes}\nexec \"$0\" \"$@\"\n"))
        .arg(&inputs.index_bin)
        .args(args)
        .env("KABAN_HOME", home)
        .env("PATH", path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "kaban-index {args:?}: {}\n--- stderr\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The baseline tree as a fresh one-commit repository, trusted and imported (Rust only).
fn publish(inputs: &Inputs, s: &Scratch) -> PathBuf {
    let home = s.home();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let repo = s.0.join("kaban");
    std::fs::create_dir_all(&repo).unwrap();
    let archived = Command::new("/bin/bash")
        .arg("-c")
        .arg("git -C \"$0\" archive --format=tar \"$1\" | tar -x -C \"$2\"")
        .arg(repo_root())
        .arg(BASELINE)
        .arg(&repo)
        .status()
        .unwrap();
    assert!(archived.success(), "git archive {BASELINE}");
    let repo = std::fs::canonicalize(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "baseline"]);
    let repo_s = repo.to_str().unwrap();
    kaban_index(inputs, &home, &["trust", "--repo", repo_s]);
    let indexer = format!("rust={}", inputs.producer.display());
    let report = kaban_index(
        inputs,
        &home,
        &[
            "index",
            "--repo",
            repo_s,
            "--lang",
            "rust",
            "--indexer",
            &indexer,
            "--isolation",
            "off",
            "--db",
            s.db().to_str().unwrap(),
        ],
    );
    eprintln!("parity: index report {report}");
    repo
}

/// The fields the oracle summarises, read from one `code_definition` response: `ok` with the
/// card's label, name, path, first definition line, ref and target note, or the ambiguity
/// with its total and first three candidates (`(path, line)`), or any other error's text.
fn summary(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    if resp["result"]["isError"] != json!(true) {
        let out: Value = serde_json::from_str(text).unwrap();
        let d = &out["definition"];
        return json!({
            "status": "ok",
            "label": d["label"],
            "name": d["name"],
            "path": d["path"],
            "line": d["range"]["start_line"],
            "ref": d["ref"],
            "note": out.get("target_note").cloned().unwrap_or(Value::Null),
        });
    }
    let mut lines = text.lines();
    let class = lines.next().unwrap_or("");
    if !class.starts_with("ambiguous_symbol:") {
        return json!({"status": "error", "text": text});
    }
    let mut candidates = Vec::new();
    let mut total = None;
    for line in lines {
        if let Some(rows) = line.strip_prefix("candidates: ") {
            candidates = serde_json::from_str::<Vec<Value>>(rows).unwrap();
        } else if let Some(n) = line.strip_prefix("candidates_total: ") {
            total = Some(n.parse::<usize>().unwrap());
        }
    }
    let first: Vec<Value> = candidates
        .iter()
        .take(3)
        .map(|c| json!([c["path"], c["line"]]))
        .collect();
    json!({
        "status": "error",
        "class": "ambiguous_symbol",
        "total": total.unwrap_or(candidates.len()),
        "shown": candidates.len(),
        "first_candidates": first,
    })
}

/// The oracle's summary in the shape [`summary`] produces.
fn expected(row: &Value) -> Value {
    let kq = &row["kq_output_summary"];
    if kq["status"] == "ok" {
        return json!({
            "status": "ok",
            "label": kq["label"],
            "name": kq["name"],
            "path": kq["path"],
            "line": kq["line"],
            "ref": kq["ref"],
            "note": kq["note"],
        });
    }
    let shown = kq["candidates_shown"].clone();
    json!({
        "status": "error",
        "class": "ambiguous_symbol",
        "total": kq.get("candidates_total").cloned().unwrap_or_else(|| shown.clone()),
        "shown": shown,
        "first_candidates": kq["first_candidates"],
    })
}

#[test]
#[ignore = "requires the installed Rust producer, the real toolchain, a built kaban-index and c15cd88"]
fn s4_exact_class_matches_the_c15cd88_answers() {
    let Some(inputs) = inputs() else {
        return;
    };
    let fixture =
        repo_root().join("crates/kaban-index-tantivy/tests/fixtures/s4-parity-queries.jsonl");
    let rows: Vec<Value> = std::fs::read_to_string(&fixture)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let head = git(&repo_root(), &["rev-parse", "HEAD"]);
    let dirty = !git(
        &repo_root(),
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .is_empty();
    eprintln!(
        "parity: oracle {BASELINE} (s4-parity-queries.jsonl, rows {EXACT_ROWS:?}); binary under test built from {head}{}",
        if dirty { " (tracked changes)" } else { "" }
    );

    let s = Scratch::new("kaban-s4-parity", "c15cd88");
    let repo = publish(&inputs, &s);
    let mut c = McpClient::start(&Spawn {
        home: &s.home(),
        db: &s.db(),
        cwd: &repo,
        policy: None,
        workspace: "default",
    });
    let mut misses = Vec::new();
    for &i in &EXACT_ROWS {
        let row = &rows[i];
        let request = json!({"target": row["selector"]});
        let actual = summary(&c.call_raw("code_definition", &request));
        let want = expected(row);
        let verdict = if actual == want { "PASS" } else { "MISS" };
        eprintln!(
            "parity q{i:02} {} {verdict} request={request} expected={want} actual={actual}",
            row["category"].as_str().unwrap()
        );
        if actual != want {
            misses.push(i);
        }
    }
    let finished = c.finish();
    assert!(finished.status.success(), "{}", finished.stderr);
    eprintln!(
        "parity: {}/{} (misses {misses:?})",
        EXACT_ROWS.len() - misses.len(),
        EXACT_ROWS.len()
    );
    assert!(
        misses.is_empty(),
        "S4 parity misses at fixture rows {misses:?}"
    );
}
