//! KER-01 visible at commit, memory producers (spec 11 T20 Step 1a): one long-lived `kaban serve`
//! reader is started before the first write and kept open; every write runs in its own process
//! (an API `kaban serve` that exits, `kaban ingest`, `kaban hook`), and every read begins after
//! that process returned, with no wait or retry. Each producer's write is seen by search
//! (`recall`), expansion (`traverse`) and a row read (`query`), and a delete stops all three
//! from seeing the node, also from a surviving neighbour.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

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
        read(&mut reader, OUT_EDGES, &kestrel),
        json!([[kestrel, "RELATES_TO", heron]])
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
