//! The `query` surface (spec 11 T14 Step 4; QRY-01, QRY-05, QRY-09, QRY-10, REC-02): one read
//! statement through the API, the CLI and the MCP tool, its strings through the read policy,
//! its limits chosen by the request and the project, and `schema_describe` publishing the
//! complete query model.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use common::{Scratch, Server};
use kaban_api::{ApiConfig, KabanApi, QueryRequest, RecallRequest, RememberRequest};
use kaban_core::config::{EngineConfig, QueryCfg};
use kaban_policy::Policy;
use kaban_storage_engine::SqliteStore;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

const MASK: &str = "[REDACTED:old-password]";
const STRICT: &str = "words:\n  - { term: hunter2, action: redact, id: old-password }\n";

fn store(s: &Scratch) -> Arc<SqliteStore> {
    Arc::new(SqliteStore::open(&s.db(), &s.home().join("keys")).unwrap())
}

fn api(store: &Arc<SqliteStore>, policy: &str, query: QueryCfg) -> KabanApi {
    let policy = Policy::from_file(Policy::parse(policy.as_bytes()).unwrap(), "t".into()).unwrap();
    KabanApi::with_config(
        Arc::clone(store) as Arc<dyn kaban_core::GraphStore>,
        policy,
        store.signer(),
        ApiConfig {
            engine: Arc::new(EngineConfig {
                query,
                ..EngineConfig::default()
            }),
            ..Default::default()
        },
    )
}

fn sql(text: &str) -> QueryRequest {
    QueryRequest {
        sql: text.into(),
        ..Default::default()
    }
}

/// S4, REC-02: a body stored before the policy grew comes back masked through `body(id)`
/// exactly as `recall` shows it in full text.
#[test]
fn recall_and_query_mask_a_secret_bearing_body_identically() {
    let s = Scratch::new("kaban-query", "redaction");
    let store = store(&s);
    let lax = api(&store, "", QueryCfg::default());
    let id = lax
        .remember(RememberRequest {
            kind: "Fact".into(),
            text: "the ducks migrate past hunter2 lake".into(),
            ..Default::default()
        })
        .unwrap()
        .id;
    let strict = api(&store, STRICT, QueryCfg::default());

    let recalled = strict
        .recall(RecallRequest {
            query: "ducks migrate".into(),
            full_text: true,
            ..Default::default()
        })
        .unwrap();
    let card = recalled.results.iter().find(|c| c.id == id).unwrap();
    let queried = strict
        .query(QueryRequest {
            sql: "SELECT b.body FROM nodes n, body(n.id) b WHERE n.id = ?1".into(),
            params: vec![json!(id)],
            ..Default::default()
        })
        .unwrap();

    let text = card.text.clone().unwrap();
    assert!(text.contains(MASK) && !text.contains("hunter2"), "{text}");
    assert_eq!(queried.rows, vec![vec![json!(text)]]);
}

/// S1: a cell is read under its column name, as a props value is read under its key, so a
/// stored value that is harmless alone is withheld when the statement names it a credential.
#[test]
fn a_cell_under_a_credential_column_name_is_withheld() {
    let s = Scratch::new("kaban-query", "credential-column");
    let store = store(&s);
    let api = api(&store, "", QueryCfg::default());
    let id = api
        .remember(RememberRequest {
            kind: "Fact".into(),
            text: "Qx9vLm2pRt7wZk".into(),
            ..Default::default()
        })
        .unwrap()
        .id;
    let read = |column: &str| {
        api.query(QueryRequest {
            sql: format!("SELECT b.body AS {column} FROM nodes n, body(n.id) b WHERE n.id = ?1"),
            params: vec![json!(id)],
            ..Default::default()
        })
        .unwrap()
        .rows
    };

    assert_eq!(read("note"), vec![vec![json!("Qx9vLm2pRt7wZk")]]);
    assert_eq!(read("password"), Vec::<Vec<Value>>::new());
}

/// A cell is gated under its original column name even when the heading itself is masked, so
/// a secret-shaped alias cannot strip the credential rule that applies to the value.
#[test]
fn a_masked_credential_heading_still_withholds_its_cell() {
    let s = Scratch::new("kaban-query", "masked-heading");
    let store = store(&s);
    // The rule masks the heading alone, never the statement text that names it.
    let policy = "rules:\n  - id: harbor\n    regex: '^password$'\n    action: redact\n";
    let api = api(&store, policy, QueryCfg::default());
    let id = api
        .remember(RememberRequest {
            kind: "Fact".into(),
            text: "Qx9vLm2pRt7wZk".into(),
            ..Default::default()
        })
        .unwrap()
        .id;
    let read = api
        .query(QueryRequest {
            sql: "SELECT b.body AS password FROM nodes n, body(n.id) b WHERE n.id = ?1".into(),
            params: vec![json!(id)],
            ..Default::default()
        })
        .unwrap();

    assert_eq!(read.rows, Vec::<Vec<Value>>::new());
    assert_eq!(read.columns, vec!["[REDACTED:harbor]".to_owned()]);
}

/// QRY-05: `schema_describe` carries every `model()` row, past the 50-row default, with each
/// declared kind's description and each relation's endpoints, and names no refused object.
#[test]
fn schema_describe_publishes_the_complete_query_model() {
    let s = Scratch::new("kaban-query", "model");
    let store = store(&s);
    let api = api(&store, "", QueryCfg::default());
    let schema = api.schema_describe().unwrap();
    let model = api
        .query(QueryRequest {
            rows: Some(1500),
            ..sql("SELECT * FROM model()")
        })
        .unwrap();
    assert!(!model.truncated);
    assert!(model.rows.len() > 50, "{} rows", model.rows.len());
    let described: Vec<Vec<Value>> = schema
        .model
        .iter()
        .map(|row| model.columns.iter().map(|c| row[c].clone()).collect())
        .collect();
    assert_eq!(described, model.rows);

    let field = |row: &serde_json::Map<String, Value>, key: &str| {
        row[key].as_str().unwrap_or_default().to_owned()
    };
    let functions: BTreeSet<String> = schema
        .model
        .iter()
        .filter(|r| r["kind"] == "function")
        .map(|r| field(r, "declared_name"))
        .collect();
    for name in ["search", "body", "expand", "pagerank", "model"] {
        assert!(functions.contains(name), "{name}: {functions:?}");
    }
    let names: BTreeSet<String> = schema
        .model
        .iter()
        .map(|r| field(r, "sql_name").to_lowercase())
        .collect();
    for refused in [
        "node",
        "edge",
        "sqlite_schema",
        "sqlite_master",
        "cat_generation",
        "load_extension",
        "pragma_table_info",
    ] {
        assert!(!names.contains(refused), "{refused} is published");
    }
    for row in schema.model.iter().filter(|r| r["kind"] == "function") {
        assert!(!field(row, "description").is_empty(), "{row:?}");
    }
    let rels = schema
        .model
        .iter()
        .find(|r| r["declared_name"] == "expand" && r["column_name"] == "rels")
        .unwrap();
    assert!(field(rels, "description").contains("comma-separated with no whitespace"));

    for def in schema.labels.iter().chain(&schema.relationships) {
        let row = schema
            .model
            .iter()
            .find(|r| field(r, "kind") == def.kind && field(r, "declared_name") == def.name)
            .unwrap_or_else(|| panic!("{} {} has no model row", def.kind, def.name));
        assert_eq!(field(row, "description"), def.description, "{}", def.name);
        if def.kind == "rel" {
            assert_eq!(field(row, "from_kinds"), def.from_kinds.join(","));
            assert_eq!(field(row, "to_kinds"), def.to_kinds.join(","));
        }
    }
}

/// REC-02: no tool's output schema has a key for a store-local id. `ingest_submit` echoes
/// `local_id`, the extractor's own record key from its request, which is no store id.
#[test]
fn no_tool_output_schema_names_a_local_id() {
    fn keys(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    out.insert(k.clone());
                    keys(child, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|i| keys(i, out)),
            _ => {}
        }
    }
    let tools = kaban_api::control::tool_schemas();
    assert!(tools.iter().any(|t| t.tool == "query"));
    for t in tools {
        let mut found = BTreeSet::new();
        keys(&serde_json::to_value(&t.output).unwrap(), &mut found);
        assert!(!found.contains("rid"), "{}: rid", t.tool);
        if t.tool != "ingest_submit" {
            assert!(!found.contains("local_id"), "{}: local_id", t.tool);
        }
    }
}

/// QRY-09, QRY-10: a statement past the ordinary memory fails by name and says how to opt in;
/// the same request with `long_running` runs; 1500 rows are admitted, 1501 refused; a request
/// cancelled before admission is refused as cancelled.
#[test]
fn the_request_selects_its_limits_within_the_project_ceilings() {
    let s = Scratch::new("kaban-query", "limits");
    let store = store(&s);
    let api = api(
        &store,
        "",
        QueryCfg {
            memory_mib: 2,
            long_memory_mib: 64,
            ..QueryCfg::default()
        },
    );
    // 400 values of 9000 bytes: past 2 MiB, and each one's hex under the policy's field cap
    let heavy = QueryRequest {
        rows: Some(400),
        ..sql("SELECT zeroblob(9000) FROM model() a, model() b LIMIT 400")
    };

    let ordinary = api.query(heavy.clone()).unwrap_err().to_string();
    let long = api.query(QueryRequest {
        long_running: true,
        ..heavy
    });
    let most = api.query(QueryRequest {
        rows: Some(1500),
        ..sql("SELECT 1")
    });
    let over = api
        .query(QueryRequest {
            rows: Some(1501),
            ..sql("SELECT 1")
        })
        .unwrap_err()
        .to_string();
    let cancelled = api
        .query_with(sql("SELECT 1"), |budget| budget.cancel())
        .unwrap_err()
        .to_string();
    let zero = api
        .query(QueryRequest {
            rows: Some(0),
            ..sql("SELECT 1")
        })
        .unwrap_err()
        .to_string();
    let huge = api
        .query(QueryRequest {
            params: vec![json!(u64::MAX)],
            ..sql("SELECT ?1")
        })
        .unwrap_err()
        .to_string();

    assert!(
        ordinary.contains("memory_bytes") && ordinary.contains("long_running"),
        "{ordinary}"
    );
    assert_eq!(long.unwrap().rows.len(), 400);
    assert_eq!(most.unwrap().rows, vec![vec![json!(1)]]);
    assert!(over.contains("rows") && over.contains("1500"), "{over}");
    assert!(cancelled.contains("cancelled"), "{cancelled}");
    assert!(zero.contains("rows is 1 to 1500"), "{zero}");
    assert!(huge.contains("9223372036854775807"), "{huge}");
}

/// The CLI and the MCP tool surface rows and refusals: exit 0 and 4, a reply and a tool error.
#[test]
fn the_cli_and_the_tool_return_rows_and_name_a_refusal() {
    let s = Scratch::new("kaban-query", "surfaces");
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_kaban"))
            .env("KABAN_HOME", s.home())
            .env("RUST_LOG", "warn")
            .args(["--db", s.db().to_str().unwrap(), "query"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let ok = cli(&["SELECT ?1 AS x", "--param", "\"hi\""]);
    let refused = cli(&["SELECT * FROM sqlite_schema"]);
    let mut srv = Server::start(&s);
    let call = |srv: &mut Server, statement: &str| {
        let id = srv.request(
            "tools/call",
            &json!({"name": "query", "arguments": {"sql": statement}}),
        );
        srv.response(id, Duration::from_secs(10)).unwrap()
    };
    let rows = call(&mut srv, "SELECT 2 AS y");
    let error = call(&mut srv, "SELECT * FROM node");
    srv.finish();

    assert_eq!(ok.status.code(), Some(0), "{ok:?}");
    let printed: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(printed["rows"], json!([["hi"]]));
    assert_eq!(refused.status.code(), Some(4), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("sqlite_schema"));
    assert_eq!(
        rows["result"]["structuredContent"]["rows"],
        json!([[2]]),
        "{rows}"
    );
    assert_eq!(error["result"]["isError"], json!(true), "{error}");
    assert!(
        error["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("node"),
        "{error}"
    );
}
