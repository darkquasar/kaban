//! KER-01 visible at commit (spec 11 T20 Steps 1a and 1b): one long-lived `kaban serve` reader
//! is started before the first write and kept open; every write runs in its own process (an API
//! `kaban serve` that exits, `kaban ingest`, `kaban hook`, `kaban-index index --db`, `kaban
//! git-index`), and every read begins after that process returned, with no wait or retry. Each
//! memory producer's write is seen by search (`recall`), expansion (`traverse`) and a row read
//! (`query`), and a delete stops all three from seeing the node, also from a surviving
//! neighbour. The code producers run on the go-drivers fixture: a SCIP import is seen by an
//! exact-key and a by-name `code_definition`, `code_neighbours` and a `query` at
//! `code@<head>`; a history index by `recall` of a subject, `traverse` of the commit, `intro`
//! and the hunk's edge rows.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

#[cfg(feature = "code-graph")]
#[path = "common/go_drivers.rs"]
mod go_drivers;
mod hook_common;
#[path = "common/mcp_client.rs"]
mod mcp_client;

use hook_common::{HookScratch, REPO, fixture, hook, set};
use mcp_client::{McpClient, Spawn};
use serde_json::{Value, json};

/// A `kaban serve` on the scratch, bound to the repository's workspace like the hooks.
fn serve(s: &HookScratch) -> McpClient {
    McpClient::start(&Spawn {
        home: &s.home(),
        db: &s.db(),
        cwd: &s.repo(),
        policy: None,
        workspace: REPO,
    })
}

/// One API write in its own `kaban serve` process, which has exited when this returns.
fn write(s: &HookScratch, tool: &str, args: &Value) -> Value {
    let mut writer = serve(s);
    let out = writer.call(tool, args);
    let done = writer.finish();
    assert!(done.status.success(), "{tool}: {}", done.stderr);
    out
}

/// Search: the full cards `recall` returns for `query` (no hop expansion), in rank order.
fn search(reader: &mut McpClient, query: &str, kinds: &[&str]) -> Vec<Value> {
    let found = reader.call(
        "recall",
        &json!({"query": query, "kinds": kinds, "hops": 0, "full_text": true}),
    );
    found["results"].as_array().unwrap().clone()
}

fn ids(cards: &[Value]) -> Vec<&str> {
    cards.iter().map(|c| c["id"].as_str().unwrap()).collect()
}

/// Expand: `traverse` one hop both ways from `start`; the reached nodes and the edges as
/// `(from, rel, to)`.
fn expand(reader: &mut McpClient, start: &str) -> (Vec<Value>, Vec<(String, String, String)>) {
    let reached = reader.call(
        "traverse",
        &json!({"start_ids": [start], "direction": "both", "max_depth": 1}),
    );
    let edges = reached["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let field = |k: &str| e[k].as_str().unwrap().to_owned();
            (field("from"), field("rel"), field("to"))
        })
        .collect();
    (reached["nodes"].as_array().unwrap().clone(), edges)
}

/// Read: the rows of `sql` with `?1` bound to `id`.
fn read(reader: &mut McpClient, sql: &str, id: &str) -> Value {
    reader.call("query", &json!({"sql": sql, "params": [id]}))["rows"].clone()
}

const NODE: &str = "SELECT n.id, n.label FROM nodes n WHERE n.id = ?1";
const OUT_EDGES: &str = "SELECT e.src, e.rel, e.dst FROM edges e WHERE e.src = ?1";
/// The edges `expand` meets one hop both ways at `main`: read from the graph index, not the
/// edge rows `traverse` and `edges` read.
const EXPANDED: &str =
    "SELECT from_id, rel, id FROM expand(?1, 'RELATES_TO', 1, 10, 'both') WHERE kind = 'edge'";

fn triple(from: &str, rel: &str, to: &str) -> (String, String, String) {
    (from.to_owned(), rel.to_owned(), to.to_owned())
}

#[test]
fn api_put_link_and_delete_are_seen_by_a_long_lived_reader_at_return() {
    // Arrange: the reader exists before the first write
    let s = HookScratch::new("visible-api");
    let mut reader = serve(&s);

    // put: search, expand and read see the node
    let kestrel = write(
        &s,
        "remember",
        &json!({"kind": "Fact", "text": "Kestrel ledger reconciles every night"}),
    )["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        ids(&search(&mut reader, "Kestrel ledger", &[])),
        [kestrel.as_str()]
    );
    let (nodes, edges) = expand(&mut reader, &kestrel);
    assert_eq!(ids(&nodes), [kestrel.as_str()]);
    assert!(edges.is_empty(), "{edges:?}");
    assert_eq!(
        read(&mut reader, NODE, &kestrel),
        json!([[kestrel, "Fact"]])
    );

    // a second put, then link: the edge is expanded and read from either end
    let heron = write(
        &s,
        "remember",
        &json!({"kind": "Fact", "text": "Heron archive keeps the receipts"}),
    )["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        ids(&search(&mut reader, "Heron archive", &[])),
        [heron.as_str()]
    );
    write(
        &s,
        "link",
        &json!({"from": kestrel, "to": heron, "rel": "RELATES_TO"}),
    );
    let (nodes, edges) = expand(&mut reader, &kestrel);
    assert_eq!(ids(&nodes), [kestrel.as_str(), heron.as_str()]);
    assert_eq!(edges, [triple(&kestrel, "RELATES_TO", &heron)]);
    let (_, from_heron) = expand(&mut reader, &heron);
    assert_eq!(from_heron, [triple(&kestrel, "RELATES_TO", &heron)]);
    assert_eq!(
        read(&mut reader, EXPANDED, &kestrel),
        json!([[kestrel, "RELATES_TO", heron]])
    );
    assert_eq!(
        read(&mut reader, EXPANDED, &heron),
        json!([[kestrel, "RELATES_TO", heron]])
    );
    assert_eq!(
        read(&mut reader, OUT_EDGES, &kestrel),
        json!([[kestrel, "RELATES_TO", heron]])
    );
    let recalled = reader.call("recall", &json!({"query": "Kestrel ledger", "hops": 1}));
    assert_eq!(
        ids(recalled["results"].as_array().unwrap()),
        [kestrel.as_str(), heron.as_str()],
        "one hop from the kestrel reaches the heron: {recalled}"
    );

    // delete: gone from search, from the surviving neighbour's expansion and from rows
    write(&s, "forget", &json!({"id": kestrel}));
    assert_eq!(
        ids(&search(&mut reader, "Kestrel ledger", &[])),
        Vec::<&str>::new()
    );
    let (nodes, edges) = expand(&mut reader, &heron);
    assert_eq!(ids(&nodes), [heron.as_str()]);
    assert!(edges.is_empty(), "{edges:?}");
    assert_eq!(read(&mut reader, NODE, &kestrel), json!([]));
    assert_eq!(read(&mut reader, OUT_EDGES, &kestrel), json!([]));
    assert_eq!(read(&mut reader, EXPANDED, &heron), json!([]));
    assert!(reader.finish().status.success());
}

#[cfg(feature = "ingest")]
#[test]
fn a_document_ingest_is_seen_by_a_long_lived_reader_at_return() {
    // Arrange
    let s = HookScratch::new("visible-ingest");
    std::fs::write(
        s.repo().join("runbook.md"),
        "# Osprey\n\n## Failover\n\nThe osprey runbook covers the quarterly failover drill.\n",
    )
    .unwrap();
    let mut reader = serve(&s);

    // Act: `kaban ingest` in its own process
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kaban"))
        .env("KABAN_HOME", s.home())
        .env("RUST_LOG", "warn")
        .env_remove("KABAN_WORKSPACE")
        .current_dir(s.repo())
        .args([
            "--db",
            s.db().to_str().unwrap(),
            "--json",
            "ingest",
            "runbook.md",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["documents"], 1, "{report}");

    // Assert: the chunk is found, expanded to its section and read
    let chunks = search(&mut reader, "quarterly failover drill", &["Chunk"]);
    assert_eq!(chunks.len(), 1, "{chunks:?}");
    assert_eq!(chunks[0]["summary"], "runbook.md > Osprey > Failover");
    let chunk = chunks[0]["id"].as_str().unwrap();
    let (nodes, edges) = expand(&mut reader, chunk);
    let section = nodes
        .iter()
        .find(|n| n["kind"] == "Section")
        .unwrap_or_else(|| panic!("the parent Section: {nodes:?}"));
    let section = section["id"].as_str().unwrap();
    assert_eq!(edges, [triple(chunk, "PART_OF", section)]);
    assert_eq!(read(&mut reader, NODE, chunk), json!([[chunk, "Chunk"]]));
    assert_eq!(
        read(&mut reader, OUT_EDGES, chunk),
        json!([[chunk, "PART_OF", section]])
    );
    assert!(reader.finish().status.success());
}

#[test]
fn hook_writes_are_seen_by_a_long_lived_reader_at_return() {
    // Arrange
    let s = HookScratch::new("visible-hook");
    let mut reader = serve(&s);
    let session = "sess-visible-at-commit";
    let mut failed = fixture("claude-code", "post-tool-use-failure-bash");
    set(&mut failed, "/cwd", json!(s.repo().to_str().unwrap()));
    set(&mut failed, "/session_id", json!(session));

    // the failure event records a pending Failure
    let run = hook(&s, "post-tool-use-failure", Some("claude-code"), &failed);
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let failures = search(&mut reader, "nightjar-store FAILED", &["Failure"]);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0]["props"]["pending_fix"], true, "{failures:?}");
    assert_eq!(failures[0]["provenance"]["session_id"], session);
    let failure = failures[0]["id"].as_str().unwrap().to_owned();
    let (nodes, edges) = expand(&mut reader, &failure);
    assert_eq!(ids(&nodes), [failure.as_str()]);
    assert!(edges.is_empty(), "{edges:?}");
    assert_eq!(
        read(&mut reader, NODE, &failure),
        json!([[failure, "Failure"]])
    );

    // `hook fix` pairs it with an Improvement through FIXED_BY
    let fix = "renamed open_v2 back to open; the method was never added";
    let reply = json!({"session_id": session, "failure_id": failure, "fix": fix});
    let run = hook(&s, "fix", Some("claude-code"), &reply);
    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(run.json()["status"], "fixed");
    let fixes = search(&mut reader, "renamed open_v2 back", &["Improvement"]);
    assert_eq!(fixes.len(), 1, "{fixes:?}");
    let improvement = fixes[0]["id"].as_str().unwrap().to_owned();
    let failures = search(&mut reader, "nightjar-store FAILED", &["Failure"]);
    assert_eq!(failures[0]["props"]["pending_fix"], false, "{failures:?}");
    let (_, edges) = expand(&mut reader, &failure);
    assert_eq!(edges, [triple(&failure, "FIXED_BY", &improvement)]);
    assert_eq!(
        read(&mut reader, NODE, &improvement),
        json!([[improvement, "Improvement"]])
    );
    assert!(reader.finish().status.success());
}

/// A `kaban serve` in the go-drivers repository: its bound workspace is the repository's
/// directory name, which the import and `git-index` write to as well.
#[cfg(feature = "code-graph")]
fn serve_go(fx: &go_drivers::Fixture) -> McpClient {
    McpClient::start(&Spawn {
        home: &fx.home,
        db: &fx.db,
        cwd: &fx.repo,
        policy: None,
        workspace: "go-drivers",
    })
}

/// The commit `rev` names in the go-drivers repository.
#[cfg(feature = "code-graph")]
fn rev(fx: &go_drivers::Fixture, rev: &str) -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(&fx.repo)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The go-drivers symbol `name` (`Type#member().`) as the SCIP of `commit` names it.
#[cfg(feature = "code-graph")]
fn raw(commit: &str, name: &str) -> String {
    format!("scip-go gomod example.com/drivers {commit} `example.com/drivers/drivers`/{name}")
}

#[cfg(feature = "code-graph")]
#[test]
fn a_scip_import_is_seen_by_a_long_lived_reader_at_return() {
    // Arrange: the reader exists before the import and sees no code view yet
    let fx = go_drivers::Fixture::new();
    let mut reader = serve_go(&fx);
    let open = json!({"target": {"symbol": go_drivers::OPEN_KEY}});
    let before = reader.call_raw("code_definition", &open);
    assert_eq!(before["result"]["isError"], json!(true), "{before}");

    // Act: `kaban-index index --db` of the head in its own process
    fx.index_ok(&[]);

    // Assert: search by the exact key finds `PostgresDriver.Open` at the head
    let head = rev(&fx, "HEAD");
    let scip = |name: &str| format!("scip:{}", raw(&head, name));
    let found = reader.call("code_definition", &open);
    let definition = &found["definition"];
    assert_eq!(found["snapshot"]["commit"], head, "{found}");
    assert_eq!(definition["ref"], scip("PostgresDriver#Open()."), "{found}");
    assert_eq!(definition["path"], "drivers/postgres.go", "{found}");
    assert_eq!(definition["label"], "Method", "{found}");

    // search by name: the struct `pgConn` is the fixture's, defined in the same file
    let named = reader.call(
        "code_definition",
        &json!({"target": {"label": "Struct", "name": "pgConn"}}),
    );
    assert_eq!(
        (&named["definition"]["ref"], &named["definition"]["path"]),
        (&json!(scip("pgConn#")), &json!("drivers/postgres.go")),
        "{named}"
    );

    // expand: every edge at `Open` one hop out, as the fixture's goldens list them
    let around = reader.call("code_neighbours", &open);
    let at = scip("PostgresDriver#Open().");
    let mut edges: Vec<(String, String, String)> = around["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let field = |k: &str| e[k].as_str().unwrap().to_owned();
            (field("from"), field("type"), field("to"))
        })
        .filter(|(from, _, to)| *from == at || *to == at)
        .collect();
    edges.sort();
    let mut expected = vec![
        triple(&scip("PostgresDriver#"), "CONTAINS", &at),
        triple(&at, "DEFINED_IN", "file:drivers/postgres.go"),
        triple(&at, "IMPLEMENTS_MEMBER", &scip("DatabaseDriver#Open.")),
        triple(&at, "REFERENCES", &scip("Conn#")),
        triple(&at, "REFERENCES", &scip("PostgresDriver#")),
        triple(&at, "REFERENCES", &scip("pgConn#")),
        triple(&at, "TESTED_BY", &scip("TestPostgresOpen().")),
        triple(&scip("TestPostgresOpen()."), "REFERENCES", &at),
    ];
    expected.sort();
    assert_eq!(edges, expected, "{around}");

    // read: the innermost symbol enclosing `_ = marker` in the head's view is `Open`
    let rows = reader.call(
        "query",
        &json!({
            "sql": "SELECT enc_start_line, enc_end_line, raw FROM code_nodes_enclosing(?1, 12, 12)",
            "params": ["drivers/postgres.go"],
            "view": format!("code@{head}"),
        }),
    )["rows"]
        .clone();
    assert_eq!(
        rows,
        json!([[10, 15, raw(&head, "PostgresDriver#Open().")]])
    );
    assert!(reader.finish().status.success());
}

#[cfg(all(feature = "ingest", feature = "code-graph"))]
#[test]
fn a_git_history_index_is_seen_by_a_long_lived_reader_at_return() {
    // Arrange: the reader exists first; the head's code view is imported so the head's hunks
    // resolve to the symbols they touch
    let fx = go_drivers::Fixture::new();
    let mut reader = serve_go(&fx);
    fx.index_ok(&[]);
    let open = json!({"target": {"symbol": go_drivers::OPEN_KEY}});
    let before = reader.call("intro", &open);
    assert_eq!(before["results"], json!([]), "{before}");
    let (first, head) = (rev(&fx, "HEAD~1"), rev(&fx, "HEAD"));

    // Act: `kaban git-index HEAD` in its own process
    let db = fx.db.to_str().unwrap();
    let out = go_drivers::without_inherited_fds(std::path::Path::new(env!("CARGO_BIN_EXE_kaban")))
        .args([
            "--json",
            "--db",
            db,
            "git-index",
            "--repo",
            fx.repo_arg(),
            "HEAD",
        ])
        .current_dir(&fx.repo)
        .env("KABAN_HOME", &fx.home)
        .env_remove("KABAN_WORKSPACE")
        .env_remove("KABAN_DB")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["commits"], json!([first, head]), "{report}");
    assert_eq!(report["without_view"], json!([first]), "{report}");
    assert_eq!(report["failed"], json!([]), "{report}");

    // Assert: search finds each commit by its subject
    let commits = search(&mut reader, "rename mem.go", &["git:Commit"]);
    assert_eq!(commits.len(), 1, "{commits:?}");
    assert_eq!(commits[0]["props"]["sha"], head, "{commits:?}");
    let commit = commits[0]["id"].as_str().unwrap().to_owned();
    let parents = search(&mut reader, "drivers fixture", &["git:Commit"]);
    assert_eq!(parents.len(), 1, "{parents:?}");
    assert_eq!(parents[0]["props"]["sha"], first, "{parents:?}");
    let parent = parents[0]["id"].as_str().unwrap().to_owned();

    // expand: the head reaches its parent and its hunks, one per changed file
    let (nodes, edges) = expand(&mut reader, &commit);
    let mut hunks: Vec<(String, String)> = nodes
        .iter()
        .filter(|n| n["kind"] == "git:Hunk")
        .map(|n| {
            let field = |k: &str| n[k].as_str().unwrap().to_owned();
            (field("text"), field("id"))
        })
        .collect();
    hunks.sort();
    let paths: Vec<&str> = hunks.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        ["drivers/mem.go", "drivers/memory.go", "drivers/postgres.go"],
        "{nodes:?}"
    );
    let mut expected: Vec<_> = hunks
        .iter()
        .map(|(_, id)| triple(id, "git:IN_COMMIT", &commit))
        .collect();
    expected.push(triple(&commit, "git:PARENT", &parent));
    expected.sort();
    let mut edges = edges;
    edges.sort();
    assert_eq!(edges, expected);

    // intro: the head's hunk in `Open` makes it the one commit touching `Open` (the first
    // commit has no view, so its hunks touch no symbol)
    let intro = reader.call("intro", &open);
    let rows: Vec<(&Value, &Value)> = intro["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (&r["commit"], &r["subject"]))
        .collect();
    assert_eq!(
        rows,
        [(
            &json!(head),
            &json!("C2: rename mem.go, extend PostgresDriver.Open")
        )],
        "{intro}"
    );

    // read: the postgres hunk's rows are its commit and the symbol it touches, `Open` at the head
    let postgres = &hunks[2].1;
    let out_edges = "SELECT e.src, e.rel, e.dst FROM edges e WHERE e.src = ?1 ORDER BY e.rel";
    let rows = read(&mut reader, out_edges, postgres);
    let touched = rows[1][2].as_str().unwrap_or_default().to_owned();
    assert_eq!(
        rows,
        json!([
            [postgres, "git:IN_COMMIT", commit],
            [postgres, "git:TOUCHES", touched]
        ])
    );
    let symbol = reader.call(
        "query",
        &json!({
            "sql": "SELECT present, raw FROM code_node(?1)",
            "params": [touched],
            "view": format!("code@{head}"),
        }),
    )["rows"]
        .clone();
    assert_eq!(symbol, json!([[1, raw(&head, "PostgresDriver#Open().")]]));
    assert_eq!(
        read(&mut reader, NODE, &commit),
        json!([[commit, "git:Commit"]])
    );
    assert!(reader.finish().status.success());
}
