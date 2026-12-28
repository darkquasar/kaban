//! A pattern outside the supported scope fails with an error naming the construct, and the same
//! words in strings, comments and plain SQL names run as ordinary SQL (QRY-03, PC-17).
#![allow(clippy::unwrap_used, clippy::panic)] // test assertions

mod common;

use common::{Scratch, pattern_store};
use kaban_core::{MemoryStore, QueryLimits, SqlValue, Statement, StoreError, ViewName};

enum Outcome {
    /// `QueryRefused` naming this construct.
    Refused(&'static str),
    /// `QueryLimit` naming this limit.
    Limit(&'static str),
    /// These rows, in order.
    Rows(&'static [&'static str]),
}
use Outcome::{Limit, Refused, Rows};

struct Case {
    statement: String,
    memory_bytes: Option<u64>,
    outcome: Outcome,
}

fn case(statement: &str, outcome: Outcome) -> Case {
    Case {
        statement: statement.into(),
        memory_bytes: None,
        outcome,
    }
}

fn verdict(store: &kaban_store_sqlite::SqliteStore, case: &Case) -> Option<String> {
    let mut limits = QueryLimits::default();
    if let Some(bytes) = case.memory_bytes {
        limits.memory_bytes = bytes;
    }
    let statement = Statement {
        view: ViewName::Main,
        sql: case.statement.clone(),
        params: vec![],
    };
    let result = store.query(&statement, &limits);
    let ok = match (&case.outcome, &result) {
        (Refused(name), Err(StoreError::QueryRefused { construct, .. })) => construct == name,
        (Limit(name), Err(StoreError::QueryLimit { limit, .. })) => limit == name,
        (Rows(expected), Ok(rows)) => {
            let got: Vec<String> = rows
                .rows
                .iter()
                .map(|row| match row.as_slice() {
                    [SqlValue::Text(s)] => s.clone(),
                    [SqlValue::Integer(n)] => n.to_string(),
                    other => format!("{other:?}"),
                })
                .collect();
            got == *expected
        }
        _ => false,
    };
    let shown: String = case.statement.chars().take(160).collect();
    let result: String = format!("{result:?}").chars().take(400).collect();
    (!ok).then(|| format!("{shown}: {result}"))
}

#[test]
fn unsupported_patterns_and_scanner_limits_are_refused_by_name_beside_plain_sql_controls() {
    let scratch = Scratch::new("pattern", "negative");
    let store = pattern_store(&scratch);
    let nested = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE {}a.summary = 'log'{} \
         COLUMNS (a.summary AS x))",
        "(".repeat(70),
        ")".repeat(70)
    );
    let shallow = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE {}a.summary = 'log'{} \
         COLUMNS (a.summary AS x))",
        "(".repeat(60),
        ")".repeat(60)
    );
    let tokens = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE a.summary IN [{}] \
         COLUMNS (a.summary AS x))",
        vec!["'log'"; 5000].join(",")
    );
    let long = |n: usize| {
        format!(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE a.summary <> '{}' \
             COLUMNS (a.summary AS x)) WHERE x = 'log'",
            "z".repeat(n)
        )
    };
    let cases = vec![
        // Scanner controls: the same words outside a pattern stay plain SQL.
        case(
            "SELECT 'GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.id AS x))'",
            Rows(&["GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.id AS x))"]),
        ),
        case(
            "SELECT 1 -- GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.id AS x))",
            Rows(&["1"]),
        ),
        case("SELECT /* GRAPH_TABLE(kaban MATCH (a) */ 2", Rows(&["2"])),
        case(
            "SELECT \"graph_table\" FROM (SELECT 3 AS graph_table)",
            Rows(&["3"]),
        ),
        case(
            "SELECT graph_table FROM (SELECT 4 AS graph_table)",
            Rows(&["4"]),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:Fact) // COLUMNS (a.id AS x))\n\
             COLUMNS (a.summary AS x))",
            Rows(&["harbor"]),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a {summary: ')COLUMNS('}) \
             COLUMNS (a.summary AS x)) UNION ALL SELECT 'none'",
            Rows(&["none"]),
        ),
        // Names resolve through the declared model.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Nope) COLUMNS (a.id AS x))",
            Refused("Nope"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:NOPE_REL]->(b) COLUMNS (a.id AS x))",
            Refused("NOPE_REL"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) COLUMNS (a.nope AS x))",
            Refused("nope"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity:Fact) COLUMNS (a.id AS x))",
            Refused("multiple labels"),
        ),
        // Clause shape.
        case(
            "SELECT * FROM GRAPH_TABLE(other MATCH (a) COLUMNS (a.id AS x))",
            Refused("GRAPH_TABLE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a))",
            Refused("COLUMNS"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.id))",
            Refused("COLUMNS"),
        ),
        // Parameters: only numbered ones, from 1.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE a.id = $who COLUMNS (a.id AS x))",
            Refused("named parameter"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE a.id = $0 COLUMNS (a.id AS x))",
            Refused("parameter $0"),
        ),
        // PC-17: bracket depth, token count and memory are bounded before parsing.
        case(&nested, Limit("pattern_depth")),
        case(&shallow, Rows(&["log"])),
        case(&tokens, Limit("pattern_tokens")),
        Case {
            statement: long(200_000),
            memory_bytes: Some(4 << 20),
            outcome: Limit("memory_bytes"),
        },
        Case {
            statement: long(10),
            memory_bytes: Some(4 << 20),
            outcome: Rows(&["log"]),
        },
    ];
    let wrong: Vec<String> = cases.iter().filter_map(|c| verdict(&store, c)).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
