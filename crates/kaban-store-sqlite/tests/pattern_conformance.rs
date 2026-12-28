//! Each `GRAPH_TABLE` pattern returns the rows of an independently hand-written SQL statement
//! over the same views and functions, and both equal the rows written here by hand (QRY-03).
#![allow(clippy::unwrap_used, clippy::panic)] // test assertions

mod common;

use common::{Scratch, pattern_store};
use kaban_core::{MemoryStore, QueryLimits, SqlValue, Statement, StoreError, ViewName};

struct Case {
    name: &'static str,
    pattern_sql: &'static str,
    hand_sql: &'static str,
    params: &'static [&'static str],
    expected: &'static [&'static [&'static str]],
}

/// Rows as text (NULL as `-`), sorted: every case here is order-free.
fn rows(
    store: &kaban_store_sqlite::SqliteStore,
    sql: &str,
    params: &[&str],
) -> Result<Vec<Vec<String>>, StoreError> {
    let statement = Statement {
        view: ViewName::Main,
        sql: sql.into(),
        params: params.iter().map(|p| SqlValue::Text((*p).into())).collect(),
    };
    let result = store.query(&statement, &QueryLimits::default())?;
    let mut rows: Vec<Vec<String>> = result
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| match v {
                    SqlValue::Null => "-".into(),
                    SqlValue::Integer(n) => n.to_string(),
                    SqlValue::Real(n) => n.to_string(),
                    SqlValue::Text(s) => s,
                    SqlValue::Blob(b) => format!("{b:?}"),
                })
                .collect()
        })
        .collect();
    rows.sort();
    Ok(rows)
}

const PATHS: &[Case] = &[
    Case {
        name: "a labelled node reads its label's rows",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:Entity) COLUMNS (a.summary AS x))",
        hand_sql: "SELECT summary FROM nodes WHERE label = 'Entity'",
        params: &[],
        expected: &[&["log"], &["parse"]],
    },
    Case {
        name: "an unlabelled node reads every node",
        pattern_sql: "SELECT * FROM graph_table ( kaban MATCH (a) COLUMNS (a.summary AS x, a.label AS l) )",
        hand_sql: "SELECT summary, label FROM nodes",
        params: &[],
        expected: &[
            &["grep call", "ToolCall"],
            &["harbor", "Fact"],
            &["log", "Entity"],
            &["parse", "Entity"],
            &["sed call", "ToolCall"],
        ],
    },
    Case {
        name: "a declared label column and a core field filter one label",
        pattern_sql: "SELECT tool, s FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) WHERE t.ms > 6 \
                      COLUMNS (t.tool AS tool, t.summary AS s))",
        hand_sql: "SELECT t.tool, n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id WHERE t.ms > 6",
        params: &[],
        expected: &[&["sed", "sed call"]],
    },
    Case {
        name: "a typed one-step edge joins its relationship view",
        pattern_sql: "SELECT a, b FROM GRAPH_TABLE(kaban MATCH (a)-[:RELATES_TO]->(b) \
                      COLUMNS (a.summary AS a, b.summary AS b))",
        hand_sql: "SELECT s.summary, d.summary FROM RELATES_TO r JOIN nodes s ON s.id = r.src \
                   JOIN nodes d ON d.id = r.dst",
        params: &[],
        expected: &[&["harbor", "parse"], &["parse", "log"]],
    },
    Case {
        name: "an untyped edge reads every relationship and its type",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Fact)-[r]->(b) \
                      COLUMNS (b.summary AS b, r.rel AS rel))",
        hand_sql: "SELECT d.summary, e.rel FROM edges e JOIN nodes s ON s.id = e.src \
                   JOIN nodes d ON d.id = e.dst WHERE s.label = 'Fact'",
        params: &[],
        expected: &[&["log", "MENTIONS"], &["parse", "RELATES_TO"]],
    },
    Case {
        name: "an anonymous arrow is not a SQL comment",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Fact)-->(b) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT d.summary FROM edges e JOIN nodes s ON s.id = e.src \
                   JOIN nodes d ON d.id = e.dst WHERE s.label = 'Fact'",
        params: &[],
        expected: &[&["log"], &["parse"]],
    },
    Case {
        name: "a type alternation reads the listed relationships only",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[r:MENTIONS|INVOKES]->(b) \
                      COLUMNS (a.summary AS a, b.summary AS b, r.rel AS rel))",
        hand_sql: "SELECT s.summary, d.summary, e.rel FROM edges e JOIN nodes s ON s.id = e.src \
                   JOIN nodes d ON d.id = e.dst WHERE e.rel IN ('MENTIONS', 'INVOKES')",
        params: &[],
        expected: &[
            &["grep call", "parse", "INVOKES"],
            &["harbor", "log", "MENTIONS"],
            &["sed call", "log", "INVOKES"],
        ],
    },
    Case {
        name: "an incoming edge swaps its endpoints",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (b:Entity)<-[:INVOKES]-(t) \
                      COLUMNS (b.summary AS b, t.summary AS t))",
        hand_sql: "SELECT d.summary, s.summary FROM INVOKES c JOIN nodes s ON s.id = c.src \
                   JOIN nodes d ON d.id = c.dst",
        params: &[],
        expected: &[&["log", "sed call"], &["parse", "grep call"]],
    },
    Case {
        name: "an undirected edge matches both directions",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a {summary: 'parse'})-[:RELATES_TO]-(b) \
                      COLUMNS (b.summary AS b))",
        hand_sql: "SELECT s.summary FROM RELATES_TO r JOIN nodes s ON s.id = r.src \
                   JOIN nodes d ON d.id = r.dst WHERE d.summary = 'parse' \
                   UNION ALL SELECT d.summary FROM RELATES_TO r JOIN nodes s ON s.id = r.src \
                   JOIN nodes d ON d.id = r.dst WHERE s.summary = 'parse'",
        params: &[],
        expected: &[&["harbor"], &["log"]],
    },
    Case {
        name: "an inline edge property filters on a declared relationship property",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t)-[c:INVOKES {weight: 7}]->(b) \
                      COLUMNS (b.summary AS b, c.weight AS w))",
        hand_sql: "SELECT d.summary, c.weight FROM INVOKES c JOIN nodes d ON d.id = c.dst \
                   WHERE c.weight = 7",
        params: &[],
        expected: &[&["log", "7"]],
    },
    Case {
        name: "a WHERE filter reads edge, node and core properties",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall)-[c:INVOKES]->(b) \
                      WHERE c.weight < 5 AND NOT t.tool = 'sed' AND b.summary IS NOT NULL \
                      COLUMNS (t.tool AS tool, b.summary AS b))",
        hand_sql: "SELECT t.tool, d.summary FROM INVOKES c JOIN ToolCall t ON t.id = c.src \
                   JOIN nodes d ON d.id = c.dst WHERE c.weight < 5 AND t.tool <> 'sed' \
                   AND d.summary IS NOT NULL",
        params: &[],
        expected: &[&["grep", "parse"]],
    },
    Case {
        name: "an inline node property and a node pattern WHERE filter",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity {summary: 'parse'})\
                      -[r]->(b WHERE b.label IN ['Entity', 'Fact']) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT d.summary FROM edges e JOIN nodes s ON s.id = e.src \
                   JOIN nodes d ON d.id = e.dst WHERE s.summary = 'parse' \
                   AND d.label IN ('Entity', 'Fact')",
        params: &[],
        expected: &[&["log"]],
    },
    Case {
        name: "a repeated $1 shares the statement's slot with the outer ?1",
        pattern_sql: "SELECT b FROM GRAPH_TABLE(kaban MATCH (a)-[:RELATES_TO]->(b) \
                      WHERE a.summary = $1 OR b.summary = $1 \
                      COLUMNS (a.summary AS a, b.summary AS b)) WHERE a = ?1",
        hand_sql: "SELECT d.summary FROM RELATES_TO r JOIN nodes s ON s.id = r.src \
                   JOIN nodes d ON d.id = r.dst WHERE s.summary = ?1",
        params: &["parse"],
        expected: &[&["log"]],
    },
    Case {
        name: "an undirected two-hop chain never binds one edge twice",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:RELATES_TO]-(b)-[:RELATES_TO]-(c) \
                      COLUMNS (a.summary AS a, b.summary AS b, c.summary AS c))",
        hand_sql: "SELECT a.summary, b.summary, c.summary FROM \
                   (SELECT src AS x, dst AS y, src || dst AS k FROM RELATES_TO \
                    UNION ALL SELECT dst, src, src || dst FROM RELATES_TO) h1 \
                   JOIN (SELECT src AS x, dst AS y, src || dst AS k FROM RELATES_TO \
                    UNION ALL SELECT dst, src, src || dst FROM RELATES_TO) h2 \
                   ON h2.x = h1.y AND h2.k <> h1.k \
                   JOIN nodes a ON a.id = h1.x JOIN nodes b ON b.id = h1.y \
                   JOIN nodes c ON c.id = h2.y",
        params: &[],
        expected: &[&["harbor", "parse", "log"], &["log", "parse", "harbor"]],
    },
    Case {
        name: "a node variable stands for its id and two patterns join in one statement",
        pattern_sql: "SELECT p.b FROM GRAPH_TABLE(kaban MATCH (a:Fact)-[:MENTIONS]->(b) \
                      COLUMNS (b AS id, b.summary AS b)) p JOIN GRAPH_TABLE(kaban MATCH (x:Entity) \
                      COLUMNS (x.id AS id)) q ON q.id = p.id",
        hand_sql: "SELECT d.summary FROM MENTIONS m JOIN nodes d ON d.id = m.dst \
                   WHERE d.label = 'Entity'",
        params: &[],
        expected: &[&["log"]],
    },
];

#[test]
fn class_a_path_patterns_return_the_rows_of_hand_written_sql() {
    let scratch = Scratch::new("pattern", "paths");
    let store = pattern_store(&scratch);
    let mut wrong = Vec::new();
    for case in PATHS {
        let expected: Vec<Vec<String>> = case
            .expected
            .iter()
            .map(|row| row.iter().map(|v| (*v).to_owned()).collect())
            .collect();
        let hand = rows(&store, case.hand_sql, case.params)
            .unwrap_or_else(|e| panic!("oracle {}: {e:?}", case.name));
        assert_eq!(hand, expected, "oracle: {}", case.name);
        match rows(&store, case.pattern_sql, case.params) {
            Ok(got) if got == expected => {}
            other => wrong.push(format!("{}: {other:?}", case.name)),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
