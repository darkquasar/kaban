//! Code DB snapshots are gone (spec 11 T16, DEL-06): `kaban-index index --db` imports the
//! go-drivers commit into the project database, no `*.cg.db` file appears anywhere, and the
//! `kaban-codegraph` sources hold no table writes.

#![allow(clippy::unwrap_used)] // test code: failures are the assertion

#[path = "common/go_drivers.rs"]
mod go_drivers;

use go_drivers::{Fixture, OPEN_KEY, ROOT, kaban};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
