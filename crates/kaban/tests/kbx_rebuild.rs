//! KER-08, hot half (spec 11 T20 Step 1c): a lost `kaban.kbx` rebuilds on an ordinary reopen.
//! One project holds notes and a link, an ingested document and one commit imported by the real
//! `kaban-index index --db`; `kaban reindex graph` and a compaction put its code base, graph
//! base and layer and text tier into `kaban.kbx`.
//! The query set (search, expansion by `traverse` and by `expand` at `main`, row reads and
//! `code_definition` at the commit) is recorded,
//! every reader closes and the container is deleted. A plain reopen answers the non-code set
//! identically with no `kaban reindex`; the dropped code view is named by `kaban doctor` as
//! `code@<sha>`, and re-importing the commit answers the code set identically. The cold half
//! (`kaban-parquet/`) has no subject until ANA-02.
//!
//! ```text
//!   writes => compact => record => close readers => rm kaban.kbx
//!     => reopen: same non-code answers => doctor names code@<sha> => re-import: same code answers
//! ```

#![cfg(all(feature = "ingest", feature = "code-graph"))] // `kaban ingest` and `code_definition`
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

#[path = "common/go_drivers.rs"]
mod go_drivers;
#[path = "common/mcp_client.rs"]
mod mcp_client;

use go_drivers::{Fixture, OPEN_KEY, kaban};
use mcp_client::{McpClient, Spawn};
use serde_json::{Value, json};
use std::process::Command;

/// The workspace `kaban` binds in the fixture repository (its directory name), which the
/// import writes to as well.
const WORKSPACE: &str = "go-drivers";

/// Seal every pending text segment and graph operation, so one compaction puts the pending
/// text and graph rows into `kaban.kbx`.
const CONFIG: &str = "catalog:\n  seal_ops: {text: 1, graph: 1}\n";

/// A `kaban serve` in the fixture repository.
fn serve(fx: &Fixture) -> McpClient {
    McpClient::start(&Spawn {
        home: &fx.home,
        db: &fx.db,
        cwd: &fx.repo,
        policy: None,
        workspace: WORKSPACE,
    })
}

/// `kaban --json <args>` in the fixture repository: its exit code and its JSON document.
fn cli(fx: &Fixture, args: &[&str]) -> (Option<i32>, Value) {
    let db = fx.db.to_str().unwrap();
    let out = kaban(
        &fx.home,
        &fx.repo,
        &[&["--json", "--db", db][..], args].concat(),
    );
    let doc = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{args:?}: {e}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code(), doc)
}

/// The ids `recall` finds for `query` (no hop expansion), in rank order.
fn search(reader: &mut McpClient, query: &str, kinds: &[&str]) -> Vec<String> {
    let found = reader.call(
        "recall",
        &json!({"query": query, "kinds": kinds, "hops": 0}),
    );
    found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect()
}

/// `traverse` one hop both ways from `start`: the reached ids and the edges `from rel to`.
fn expand(reader: &mut McpClient, start: &str) -> Value {
    let reached = reader.call(
        "traverse",
        &json!({"start_ids": [start], "direction": "both", "max_depth": 1}),
    );
    let nodes: Vec<&Value> = reached["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| &n["id"])
        .collect();
    let edges: Vec<String> = reached["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| format!("{} {} {}", e["from"], e["rel"], e["to"]))
        .collect();
    json!({"nodes": nodes, "edges": edges})
}

/// The node row and the outgoing edge rows of `id`.
fn rows(reader: &mut McpClient, id: &str) -> Value {
    let mut read =
        |sql: &str| reader.call("query", &json!({"sql": sql, "params": [id]}))["rows"].clone();
    json!({
        "node": read("SELECT n.id, n.label FROM nodes n WHERE n.id = ?1"),
        "out": read("SELECT e.src, e.rel, e.dst FROM edges e WHERE e.src = ?1 ORDER BY e.rel, e.dst"),
    })
}

/// The edges `expand` meets one hop both ways from `id` at `main`: read from the graph index,
/// not the edge rows `traverse` and `edges` read.
fn graph(reader: &mut McpClient, id: &str) -> Value {
    let sql =
        "SELECT from_id, rel, id FROM expand(?1, 'RELATES_TO', 1, 10, 'both') WHERE kind = 'edge'";
    reader.call("query", &json!({"sql": sql, "params": [id]}))["rows"].clone()
}

/// The non-code query set: search, expansion and rows of the note, its neighbour and the chunk.
fn memory_answers(reader: &mut McpClient, notes: &[&str; 2], chunk: &str) -> Value {
    json!({
        "graph": [graph(reader, notes[0]), graph(reader, notes[1])],
        "kestrel": search(reader, "Kestrel ledger", &[]),
        "heron": search(reader, "Heron archive", &[]),
        "chunk": search(reader, "quarterly failover drill", &["Chunk"]),
        "expand": [expand(reader, notes[0]), expand(reader, notes[1]), expand(reader, chunk)],
        "rows": [rows(reader, notes[0]), rows(reader, notes[1]), rows(reader, chunk)],
    })
}

/// `code_definition` of `PostgresDriver.Open` at the imported commit: the whole tool response.
fn code_answer(reader: &mut McpClient) -> Value {
    reader.call_raw("code_definition", &json!({"target": {"symbol": OPEN_KEY}}))["result"].clone()
}

#[test]
fn a_lost_container_rebuilds_on_reopen_and_a_reimport_restores_the_code_view() {
    // Arrange: notes and a link (rebuilt into a graph base), an ingested document and one
    // imported commit, then a compaction
    let fx = Fixture::new();
    std::fs::write(fx.home.join("config.yaml"), CONFIG).unwrap();
    let mut writer = serve(&fx);
    let mut note = |text: &str| {
        writer.call("remember", &json!({"kind": "Fact", "text": text}))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let kestrel = note("Kestrel ledger reconciles every night");
    let heron = note("Heron archive keeps the receipts");
    writer.call(
        "link",
        &json!({"from": kestrel, "to": heron, "rel": "RELATES_TO"}),
    );
    assert!(writer.finish().status.success());
    let (exit, rebuilt) = cli(&fx, &["reindex", "graph"]);
    assert_eq!(exit, Some(0), "{rebuilt}");
    std::fs::write(
        fx.repo.join("runbook.md"),
        "# Osprey\n\n## Failover\n\nThe osprey runbook covers the quarterly failover drill.\n",
    )
    .unwrap();
    let (exit, ingested) = cli(&fx, &["ingest", "runbook.md"]);
    assert_eq!(
        (exit, &ingested["documents"]),
        (Some(0), &json!(1)),
        "{ingested}"
    );
    fx.index_ok(&[]);
    let (exit, compacted) = cli(&fx, &["compact"]);
    assert_eq!(exit, Some(0), "{compacted}");
    let sealed: Vec<String> = {
        let conn = rusqlite::Connection::open(&fx.db).unwrap();
        let mut stmt = conn
            .prepare("SELECT DISTINCT class FROM cat_extent ORDER BY 1")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    for class in ["code_base", "graph_base", "graph_layer", "text_tier"] {
        assert!(
            sealed.iter().any(|c| c == class),
            "{class} in {sealed:?} after {compacted}"
        );
    }
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&fx.repo)
        .output()
        .unwrap();
    let head = String::from_utf8(head.stdout).unwrap().trim().to_owned();

    // the query set before the loss
    let mut reader = serve(&fx);
    let chunks = search(&mut reader, "quarterly failover drill", &["Chunk"]);
    assert_eq!(chunks.len(), 1, "{chunks:?}");
    let chunk = chunks[0].clone();
    let notes = [kestrel.as_str(), heron.as_str()];
    let memory = memory_answers(&mut reader, &notes, &chunk);
    assert_eq!(memory["kestrel"], json!([kestrel]), "{memory}");
    assert_eq!(memory["heron"], json!([heron]), "{memory}");
    assert_eq!(
        memory["rows"][0]["out"],
        json!([[kestrel, "RELATES_TO", heron]]),
        "{memory}"
    );
    let edge = json!([[kestrel, "RELATES_TO", heron]]);
    assert_eq!(memory["graph"], json!([edge, edge]), "{memory}");
    assert_eq!(
        memory["expand"][0],
        json!({
            "nodes": [kestrel, heron],
            "edges": [format!("{} \"RELATES_TO\" {}", json!(kestrel), json!(heron))],
        }),
        "{memory}"
    );
    let code = code_answer(&mut reader);
    assert_ne!(code["isError"], json!(true), "{code}");
    let found: Value = serde_json::from_str(code["content"][0]["text"].as_str().unwrap()).unwrap();
    let open = format!(
        "scip:scip-go gomod example.com/drivers {head} `example.com/drivers/drivers`/PostgresDriver#Open()."
    );
    assert_eq!(
        (
            &found["snapshot"]["commit"],
            &found["definition"]["ref"],
            &found["definition"]["path"]
        ),
        (&json!(head), &json!(open), &json!("drivers/postgres.go")),
        "{found}"
    );
    assert!(reader.finish().status.success());

    // Act: the container is lost while no process holds it, then an ordinary reopen
    let container = fx.db.with_file_name("kaban.kbx");
    assert!(container.is_file(), "{}", container.display());
    std::fs::remove_file(&container).unwrap();
    let mut reopened = serve(&fx);

    // Assert: the non-code answers are identical without `kaban reindex`
    assert_eq!(
        memory_answers(&mut reopened, &notes, &chunk),
        memory,
        "ordinary reopen"
    );
    let lost = code_answer(&mut reopened);
    assert_eq!(
        lost["isError"],
        json!(true),
        "the code view is dropped: {lost}"
    );
    assert!(reopened.finish().status.success());

    // doctor names the dropped view; a re-import restores the code answers
    let (exit, doctor) = cli(&fx, &["doctor"]);
    let verify = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "catalog_verify")
        .unwrap();
    assert_eq!(
        (exit, &verify["detail"]),
        (Some(5), &json!(format!("views need reimport: code@{head}"))),
        "{verify}"
    );
    fx.index_ok(&[]);
    let mut reimported = serve(&fx);
    assert_eq!(
        code_answer(&mut reimported),
        code,
        "re-imported code@{head}"
    );
    assert_eq!(
        memory_answers(&mut reimported, &notes, &chunk),
        memory,
        "after the re-import"
    );
    assert!(reimported.finish().status.success());
    let (exit, doctor) = cli(&fx, &["doctor"]);
    assert_eq!(exit, Some(0), "{doctor}");
}
