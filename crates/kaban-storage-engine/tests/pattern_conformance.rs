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

/// Rows as text (NULL as `-`), in arrival order when the statement says ORDER BY, else sorted.
fn rows(
    store: &kaban_storage_engine::SqliteStore,
    view: &ViewName,
    sql: &str,
    params: &[&str],
) -> Result<Vec<Vec<String>>, StoreError> {
    let statement = Statement {
        view: view.clone(),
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
    if !sql.contains("ORDER BY") {
        rows.sort();
    }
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
        name: "an outer CTE named like a public view does not shadow the pattern's source",
        pattern_sql: "WITH nodes AS (SELECT 'x' AS id, 'fake' AS summary), \
                      Entity AS (SELECT 'x' AS id) \
                      SELECT x FROM GRAPH_TABLE(kaban MATCH (a:Entity) COLUMNS (a.summary AS x)) \
                      UNION ALL SELECT y FROM GRAPH_TABLE(kaban MATCH (b {summary: 'harbor'}) \
                      COLUMNS (b.summary AS y))",
        hand_sql: "SELECT summary FROM nodes WHERE label = 'Entity' OR summary = 'harbor'",
        params: &[],
        expected: &[&["harbor"], &["log"], &["parse"]],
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
        name: "a label with declared columns is read through core fields alone",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:ToolCall) COLUMNS (a.summary AS x))",
        hand_sql: "SELECT n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id",
        params: &[],
        expected: &[&["grep call"], &["sed call"]],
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

/// Every case's pattern rows equal its hand-written rows, and both equal the expected rows.
fn check(store: &kaban_storage_engine::SqliteStore, view: &ViewName, cases: &[Case]) {
    let mut wrong = Vec::new();
    for case in cases {
        let expected: Vec<Vec<String>> = case
            .expected
            .iter()
            .map(|row| row.iter().map(|v| (*v).to_owned()).collect())
            .collect();
        match rows(store, view, case.hand_sql, case.params) {
            Ok(hand) if hand == expected => {}
            other => wrong.push(format!("oracle {}: {other:?}", case.name)),
        }
        match rows(store, view, case.pattern_sql, case.params) {
            Ok(got) if got == expected => {}
            other => wrong.push(format!("{}: {other:?}", case.name)),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn class_a_path_patterns_return_the_rows_of_hand_written_sql() {
    let scratch = Scratch::new("pattern", "paths");
    check(&pattern_store(&scratch), &ViewName::Main, PATHS);
}

/// The GRA-08 fixture: `Entity` nodes `main`, `parse`, `log` and `tail`; edges
/// `main-RELATES_TO->parse`, `parse-RELATES_TO->log`, `log-RELATES_TO->parse` and
/// `tail-MENTIONS->main`; and the diamond `top-RELATES_TO->left`, `top-RELATES_TO->right`,
/// `left-RELATES_TO->bottom`, `right-RELATES_TO->bottom` (two equally short routes).
fn traversal_store(scratch: &Scratch) -> kaban_storage_engine::SqliteStore {
    use kaban_core::{IngestStore, NewNode, Op, WorkspaceId, WriteBatch};
    let store = kaban_storage_engine::SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let mut ops = Vec::new();
    let mut id = |summary: &str| {
        let id = kaban_core::NodeId::new();
        ops.push(Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: "Entity".into(),
                text: format!("the {summary} node"),
                summary: Some(summary.into()),
                ..Default::default()
            },
        });
        id
    };
    let (main, parse, log, tail) = (id("main"), id("parse"), id("log"), id("tail"));
    let (top, left, right, bottom) = (id("top"), id("left"), id("right"), id("bottom"));
    for (src, dst, rel) in [
        (&main, &parse, "RELATES_TO"),
        (&parse, &log, "RELATES_TO"),
        (&log, &parse, "RELATES_TO"),
        (&tail, &main, "MENTIONS"),
        (&top, &left, "RELATES_TO"),
        (&top, &right, "RELATES_TO"),
        (&left, &bottom, "RELATES_TO"),
        (&right, &bottom, "RELATES_TO"),
    ] {
        ops.push(Op::UpsertEdge {
            src: src.clone(),
            dst: dst.clone(),
            rel: rel.into(),
            props: None,
        });
    }
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &common::ctx())
        .unwrap();
    store
}

/// Variable-length hops read one `expand` stream (GRA-08): each reached node once at its first
/// depth, each edge met once, the endpoint bound to the row's `id`.
const TRAVERSAL: &[Case] = &[
    Case {
        name: "GRA-08: an anonymous *1..3 returns both nodes and all three edges once each",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (m {summary: 'main'})-[*1..3]->(x) \
                      COLUMNS (x.summary AS x))",
        hand_sql: "SELECT n.summary FROM nodes m JOIN expand(m.id, 'RELATES_TO,MENTIONS', 3, 1500) e \
                   JOIN nodes n ON n.id = e.id WHERE m.summary = 'main'",
        params: &[],
        expected: &[&["log"], &["log"], &["parse"], &["parse"], &["parse"]],
    },
    Case {
        name: "GRA-08: a named *1..3 reads first-reach depths and every edge, back-edge included",
        pattern_sql: "SELECT g.kind, g.depth, f.summary, g.rel, g.x FROM GRAPH_TABLE(kaban \
                      MATCH (m {summary: 'main'})-[r*1..3]->(x) COLUMNS (r.kind AS kind, \
                      r.depth AS depth, r.from_id AS f, r.rel AS rel, x.summary AS x)) g \
                      LEFT JOIN nodes f ON f.id = g.f",
        hand_sql: "SELECT e.kind, e.depth, f.summary, e.rel, n.summary FROM nodes m \
                   JOIN expand(m.id, 'RELATES_TO,MENTIONS', 3, 1500) e JOIN nodes n ON n.id = e.id \
                   LEFT JOIN nodes f ON f.id = e.from_id WHERE m.summary = 'main'",
        params: &[],
        expected: &[
            &["edge", "-", "log", "RELATES_TO", "parse"],
            &["edge", "-", "main", "RELATES_TO", "parse"],
            &["edge", "-", "parse", "RELATES_TO", "log"],
            &["node", "1", "-", "-", "parse"],
            &["node", "2", "-", "-", "log"],
        ],
    },
    Case {
        name: "a typed *..2 stops at its depth bound",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (m {summary: 'main'})-[r:RELATES_TO*..2]->(x) \
                      COLUMNS (r.kind AS k, x.summary AS x))",
        hand_sql: "SELECT e.kind, n.summary FROM nodes m JOIN expand(m.id, 'RELATES_TO', 2, 1500) e \
                   JOIN nodes n ON n.id = e.id WHERE m.summary = 'main'",
        params: &[],
        expected: &[
            &["edge", "log"],
            &["edge", "parse"],
            &["node", "log"],
            &["node", "parse"],
        ],
    },
    Case {
        name: "a fixed *2 keeps nodes at depth 2 and every edge met",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (m {summary: 'main'})-[r:RELATES_TO*2]->(x) \
                      COLUMNS (r.kind AS k, x.summary AS x))",
        hand_sql: "SELECT e.kind, n.summary FROM nodes m JOIN expand(m.id, 'RELATES_TO', 2, 1500) e \
                   JOIN nodes n ON n.id = e.id WHERE m.summary = 'main' \
                   AND (e.kind = 'edge' OR e.depth >= 2)",
        params: &[],
        expected: &[&["edge", "log"], &["edge", "parse"], &["node", "log"]],
    },
    Case {
        name: "an incoming variable-length hop follows edges backwards",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (p {summary: 'parse'})<-[r:RELATES_TO*1..2]-(x) \
                      COLUMNS (r.kind AS k, r.depth AS d, x.summary AS x))",
        hand_sql: "SELECT e.kind, e.depth, n.summary FROM nodes p \
                   JOIN reverse_closure(p.id, 'RELATES_TO', 2, 1500) e JOIN nodes n ON n.id = e.id \
                   WHERE p.summary = 'parse'",
        params: &[],
        expected: &[
            &["edge", "-", "log"],
            &["edge", "-", "parse"],
            &["edge", "-", "parse"],
            &["node", "1", "log"],
            &["node", "1", "main"],
        ],
    },
    Case {
        name: "an untyped incoming variable-length hop follows every relationship",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (m {summary: 'main'})<-[r*1..2]-(x) \
                      COLUMNS (r.kind AS k, r.rel AS rel, x.summary AS x))",
        hand_sql: "SELECT e.kind, e.rel, n.summary FROM nodes m \
                   JOIN reverse_closure(m.id, 'RELATES_TO,MENTIONS', 2, 1500) e \
                   JOIN nodes n ON n.id = e.id WHERE m.summary = 'main'",
        params: &[],
        expected: &[&["edge", "MENTIONS", "main"], &["node", "-", "tail"]],
    },
    Case {
        name: "an undirected bounded hop follows edges both ways, each once",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t {summary: 'tail'})-[r*1..2]-(x) \
                      COLUMNS (r.kind AS k, r.depth AS d, x.summary AS x))",
        hand_sql: "SELECT e.kind, e.depth, n.summary FROM nodes t \
                   JOIN expand(t.id, 'RELATES_TO,MENTIONS', 2, 1500, 'both') e \
                   JOIN nodes n ON n.id = e.id WHERE t.summary = 'tail'",
        params: &[],
        expected: &[
            &["edge", "-", "main"],
            &["edge", "-", "parse"],
            &["node", "1", "main"],
            &["node", "2", "parse"],
        ],
    },
    Case {
        name: "a variable-length hop starts from a node bound by an earlier edge",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t)-[:MENTIONS]->(m)-[r:RELATES_TO*1..1]->(y) \
                      COLUMNS (t.summary AS t, r.kind AS k, y.summary AS y))",
        hand_sql: "SELECT t.summary, e.kind, y.summary FROM MENTIONS c JOIN nodes t ON t.id = c.src \
                   JOIN expand(c.dst, 'RELATES_TO', 1, 1500) e JOIN nodes y ON y.id = e.id",
        params: &[],
        expected: &[&["tail", "edge", "parse"], &["tail", "node", "parse"]],
    },
    Case {
        name: "shortestPath binds each connected pair once",
        pattern_sql: "SELECT b FROM GRAPH_TABLE(kaban MATCH shortestPath((a {summary: 'main'})\
                      -[:RELATES_TO*..3]->(b)) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT b.summary FROM nodes a JOIN nodes b ON b.id <> a.id \
                   WHERE a.summary = 'main' AND EXISTS \
                   (SELECT 1 FROM shortest_path(a.id, b.id, 'RELATES_TO', 3, 1500))",
        params: &[],
        expected: &[&["log"], &["parse"]],
    },
    Case {
        name: "an incoming untyped shortestPath reads paths into its first node",
        pattern_sql: "SELECT b FROM GRAPH_TABLE(kaban MATCH shortestPath((a {summary: 'main'})\
                      <-[*..2]-(b)) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT b.summary FROM nodes a JOIN nodes b ON b.id <> a.id \
                   WHERE a.summary = 'main' AND EXISTS \
                   (SELECT 1 FROM shortest_path(b.id, a.id, 'RELATES_TO,MENTIONS', 2, 1500))",
        params: &[],
        expected: &[&["tail"]],
    },
    // A shortestPath follows its quantifier: from 1 hop, a node is never paired with itself,
    // not even through a cycle, while `shortest_path(a, a, ...)` answers a zero-length path.
    Case {
        name: "shortestPath from one hop never pairs a node with itself",
        pattern_sql: "SELECT b FROM GRAPH_TABLE(kaban MATCH shortestPath((a {summary: 'parse'})\
                      -[:RELATES_TO*..3]->(b)) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT b.summary FROM nodes a JOIN nodes b ON b.id <> a.id \
                   WHERE a.summary = 'parse' AND EXISTS \
                   (SELECT 1 FROM shortest_path(a.id, b.id, 'RELATES_TO', 3, 1500))",
        params: &[],
        expected: &[&["log"]],
    },
    Case {
        name: "shortestPath binds a pair once when two routes tie",
        pattern_sql: "SELECT b FROM GRAPH_TABLE(kaban MATCH shortestPath((a {summary: 'top'})\
                      -[:RELATES_TO*..3]->(b)) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT b.summary FROM nodes a JOIN nodes b ON b.id <> a.id \
                   WHERE a.summary = 'top' AND EXISTS \
                   (SELECT 1 FROM shortest_path(a.id, b.id, 'RELATES_TO', 3, 1500))",
        params: &[],
        expected: &[&["bottom"], &["left"], &["right"]],
    },
];

const SHAPING: &[Case] = &[
    Case {
        name: "an optional partner counts two for one node and zero for another",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) OPTIONAL MATCH (a)-->(b) \
                      COLUMNS (a.summary AS a, count(b) AS n))",
        hand_sql: "SELECT s.summary, count(e.dst) FROM nodes s LEFT JOIN edges e ON e.src = s.id \
                   GROUP BY s.id",
        params: &[],
        expected: &[
            &["grep call", "1"],
            &["harbor", "2"],
            &["log", "0"],
            &["parse", "1"],
            &["sed call", "1"],
        ],
    },
    Case {
        name: "an optional branch matches whole or leaves every variable of it null",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) OPTIONAL MATCH (a)-->(b:Entity) \
                      WHERE b.summary = 'log' COLUMNS (a.summary AS a, b.summary AS b))",
        hand_sql: "SELECT s.summary, (SELECT d.summary FROM edges e JOIN nodes d ON d.id = e.dst \
                   WHERE e.src = s.id AND d.label = 'Entity' AND d.summary = 'log') FROM nodes s",
        params: &[],
        expected: &[
            &["grep call", "-"],
            &["harbor", "log"],
            &["log", "-"],
            &["parse", "log"],
            &["sed call", "log"],
        ],
    },
    Case {
        name: "an optional two-hop branch is null when its second hop is missing",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) \
                      OPTIONAL MATCH (t)-[:INVOKES]->(m)-[:RELATES_TO]->(b) \
                      COLUMNS (t.tool AS t, m.summary AS m, b.summary AS b))",
        hand_sql: "SELECT t.tool, (SELECT d.summary FROM INVOKES i JOIN RELATES_TO r \
                   ON r.src = i.dst JOIN nodes d ON d.id = i.dst WHERE i.src = t.id), \
                   (SELECT d.summary FROM INVOKES i JOIN RELATES_TO r ON r.src = i.dst \
                   JOIN nodes d ON d.id = r.dst WHERE i.src = t.id) FROM ToolCall t",
        params: &[],
        expected: &[&["grep", "parse", "log"], &["sed", "-", "-"]],
    },
    Case {
        name: "an optional shortest path reads its traversal per bound node",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) \
                      OPTIONAL MATCH shortestPath((a)-[:RELATES_TO*..2]->(b {summary: 'log'})) \
                      COLUMNS (a.summary AS a, b.summary AS b))",
        hand_sql: "SELECT s.summary, (SELECT d.summary FROM expand(s.id, 'RELATES_TO', 2, 1500) x \
                   JOIN nodes d ON d.id = x.id WHERE x.kind = 'node' AND d.summary = 'log') \
                   FROM nodes s WHERE s.label = 'Entity'",
        params: &[],
        expected: &[&["log", "-"], &["parse", "log"]],
    },
    Case {
        name: "WITH carries a node and a count, filters on it and matches the node again",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-->(b) WITH a, count(b) AS n \
                      WHERE n > 1 MATCH (a)-[:MENTIONS]->(c) \
                      COLUMNS (a.summary AS a, n AS n, c.summary AS c))",
        hand_sql: "SELECT s.summary, k.n, d.summary FROM (SELECT src, count(*) AS n FROM edges \
                   GROUP BY src HAVING count(*) > 1) k JOIN nodes s ON s.id = k.src \
                   JOIN MENTIONS m ON m.src = k.src JOIN nodes d ON d.id = m.dst",
        params: &[],
        expected: &[&["harbor", "2", "log"]],
    },
    Case {
        name: "WITH projects a value and a labelled node reads its label column after it",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) WITH t, t.ms AS ms \
                      WHERE ms > 6 COLUMNS (t.tool AS tool, ms AS ms))",
        hand_sql: "SELECT tool, ms FROM ToolCall WHERE ms > 6",
        params: &[],
        expected: &[&["sed", "9"]],
    },
    Case {
        name: "aggregates over one implicit group",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall)-[r:INVOKES]->(e) \
                      COLUMNS (count(*) AS n, sum(t.ms) AS s, min(t.ms) AS lo, max(t.ms) AS hi, \
                      avg(r.weight) AS w))",
        hand_sql: "SELECT count(*), sum(t.ms), min(t.ms), max(t.ms), avg(i.weight) \
                   FROM INVOKES i JOIN ToolCall t ON t.id = i.src",
        params: &[],
        expected: &[&["2", "14", "5", "9", "4.5"]],
    },
    Case {
        name: "non-aggregate items group the rows and DISTINCT counts distinct values",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-->(b) \
                      COLUMNS (a.label AS l, count(DISTINCT b.label) AS d, count(b) AS n))",
        hand_sql: "SELECT s.label, count(DISTINCT d.label), count(*) FROM edges e \
                   JOIN nodes s ON s.id = e.src JOIN nodes d ON d.id = e.dst GROUP BY s.label",
        params: &[],
        expected: &[
            &["Entity", "1", "1"],
            &["Fact", "1", "2"],
            &["ToolCall", "1", "2"],
        ],
    },
    Case {
        name: "collect gathers present partners and leaves an absent one empty",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
                      OPTIONAL MATCH (a)-[:RELATES_TO]->(b) \
                      COLUMNS (a.summary AS a, collect(b.summary) AS bs))",
        hand_sql: "SELECT s.summary, (SELECT json_group_array(d.summary) FROM RELATES_TO r \
                   JOIN nodes d ON d.id = r.dst WHERE r.src = s.id) FROM nodes s",
        params: &[],
        expected: &[
            &["grep call", "[]"],
            &["harbor", "[\"parse\"]"],
            &["log", "[]"],
            &["parse", "[\"log\"]"],
            &["sed call", "[]"],
        ],
    },
    Case {
        name: "DISTINCT drops repeated rows",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-->(b) \
                      COLUMNS (DISTINCT b.summary AS b))",
        hand_sql: "SELECT DISTINCT d.summary FROM edges e JOIN nodes d ON d.id = e.dst",
        params: &[],
        expected: &[&["log"], &["parse"]],
    },
    Case {
        name: "ORDER BY and LIMIT keep the first rows in order",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
                      COLUMNS (a.summary AS s ORDER BY s DESC LIMIT 2))",
        hand_sql: "SELECT summary FROM nodes ORDER BY summary DESC LIMIT 2",
        params: &[],
        expected: &[&["sed call"], &["parse"]],
    },
    Case {
        name: "WITH orders, skips and limits before the next clause",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
                      WITH a ORDER BY a.summary SKIP 1 LIMIT 2 COLUMNS (a.summary AS s))",
        hand_sql: "SELECT summary FROM nodes ORDER BY summary LIMIT 2 OFFSET 1",
        params: &[],
        expected: &[&["harbor"], &["log"]],
    },
    Case {
        name: "a later MATCH adds a label to a variable bound without one",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t) WHERE t.summary <> 'harbor' \
                      MATCH (t:ToolCall) COLUMNS (t.tool AS tool, t.summary AS s))",
        hand_sql: "SELECT tool, n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id",
        params: &[],
        expected: &[&["grep", "grep call"], &["sed", "sed call"]],
    },
    Case {
        name: "a mandatory MATCH of a node an OPTIONAL MATCH left null drops the row",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) \
                      OPTIONAL MATCH (a)-[:RELATES_TO]->(b) WITH b MATCH (b) COLUMNS (b.summary AS b)) \
                      UNION ALL SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) \
                      OPTIONAL MATCH (a)-[:RELATES_TO]->(b) MATCH (b) COLUMNS (b.summary AS b))",
        hand_sql: "SELECT d.summary FROM RELATES_TO r JOIN nodes s ON s.id = r.src \
                   JOIN nodes d ON d.id = r.dst, (SELECT 1 UNION ALL SELECT 2) WHERE s.label = 'Entity'",
        params: &[],
        expected: &[&["log"], &["log"]],
    },
    Case {
        name: "a traversal from a node an earlier OPTIONAL MATCH left null is null",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) OPTIONAL MATCH (a)-[:RELATES_TO]->(b) \
                      OPTIONAL MATCH shortestPath((b)-[:RELATES_TO*..2]->(c)) \
                      COLUMNS (a.summary AS a, c.summary AS c))",
        hand_sql: "SELECT s.summary, (SELECT d.summary FROM RELATES_TO r, \
                   expand(r.dst, 'RELATES_TO', 2, 1500) x JOIN nodes d ON d.id = x.id \
                   WHERE r.src = s.id AND x.kind = 'node') FROM nodes s",
        params: &[],
        expected: &[
            &["grep call", "-"],
            &["harbor", "log"],
            &["log", "-"],
            &["parse", "-"],
            &["sed call", "-"],
        ],
    },
    Case {
        name: "an OPTIONAL MATCH adding a label reads the label's columns in its WHERE",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t) OPTIONAL MATCH (t:ToolCall)-->(b) \
                      WHERE t.tool = 'grep' COLUMNS (t.summary AS t, b.summary AS b))",
        hand_sql: "SELECT s.summary, (SELECT d.summary FROM ToolCall c JOIN edges e ON e.src = c.id \
                   JOIN nodes d ON d.id = e.dst WHERE c.id = s.id AND c.tool = 'grep') FROM nodes s",
        params: &[],
        expected: &[
            &["grep call", "parse"],
            &["harbor", "-"],
            &["log", "-"],
            &["parse", "-"],
            &["sed call", "-"],
        ],
    },
    Case {
        name: "sum over no rows is 0 and a literal item groups as one value",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) WHERE t.ms > 100 \
                      COLUMNS (sum(t.ms) AS s, count(*) AS n)) UNION ALL SELECT * FROM \
                      GRAPH_TABLE(kaban MATCH (a:Entity) COLUMNS (42 AS k, count(*) AS n))",
        hand_sql: "SELECT 0, 0 UNION ALL SELECT 42, count(*) FROM nodes WHERE label = 'Entity'",
        params: &[],
        expected: &[&["0", "0"], &["42", "2"]],
    },
    Case {
        name: "ORDER BY after WITH reads a renamed node",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) WITH t AS n \
                      ORDER BY n.tool DESC LIMIT 1 COLUMNS (n.tool AS a, n.summary AS b))",
        hand_sql: "SELECT t.tool, n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id \
                   ORDER BY t.tool DESC LIMIT 1",
        params: &[],
        expected: &[&["sed", "sed call"]],
    },
    Case {
        name: "absent values sort last ascending and first descending",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
                      OPTIONAL MATCH (a)-[:RELATES_TO]->(b) \
                      COLUMNS (b.summary AS b, a.summary AS a ORDER BY b, a DESC))",
        hand_sql: "SELECT d.summary AS b, s.summary AS a FROM nodes s \
                   LEFT JOIN RELATES_TO r ON r.src = s.id LEFT JOIN nodes d ON d.id = r.dst \
                   ORDER BY b NULLS LAST, a DESC",
        params: &[],
        expected: &[
            &["log", "parse"],
            &["parse", "harbor"],
            &["-", "sed call"],
            &["-", "log"],
            &["-", "grep call"],
        ],
    },
];

#[test]
fn class_c_shaping_patterns_return_the_rows_of_hand_written_sql() {
    let scratch = Scratch::new("pattern", "shaping");
    check(&pattern_store(&scratch), &ViewName::Main, SHAPING);
}

#[test]
fn class_b_traversal_patterns_return_the_rows_of_hand_written_sql() {
    let scratch = Scratch::new("pattern", "traversal");
    check(&traversal_store(&scratch), &ViewName::Main, TRAVERSAL);
}

/// A traversal from a start an OPTIONAL MATCH left null reaches nothing, even when a node holds
/// the all-zero version 7 id.
#[test]
fn a_traversal_from_a_null_start_reaches_no_stored_node() {
    use kaban_core::{IngestStore, NewNode, NodeId, Op, WorkspaceId, WriteBatch};
    let scratch = Scratch::new("pattern", "null-start");
    let store = kaban_storage_engine::SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let node = |id: &NodeId, summary: &str| Op::UpsertNode {
        id: id.clone(),
        node: NewNode {
            kind: "Entity".into(),
            text: format!("the {summary} node"),
            summary: Some(summary.into()),
            ..Default::default()
        },
    };
    let zero = NodeId::parse("00000000-0000-7000-8000-000000000000").unwrap();
    let (leak, lone) = (NodeId::new(), NodeId::new());
    let ops = vec![
        node(&zero, "zero"),
        node(&leak, "leak"),
        node(&lone, "lone"),
        Op::UpsertEdge {
            src: zero,
            dst: leak,
            rel: "RELATES_TO".into(),
            props: None,
        },
    ];
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &common::ctx())
        .unwrap();
    let cases = [Case {
        name: "a null start reaches nothing",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a {summary: 'lone'}) \
                      OPTIONAL MATCH (a)-[:RELATES_TO]->(b) \
                      OPTIONAL MATCH (b)-[:RELATES_TO*1..2]->(c) \
                      COLUMNS (a.summary AS a, c.summary AS c))",
        hand_sql: "SELECT s.summary, (SELECT d.summary FROM RELATES_TO r, \
                   expand(r.dst, 'RELATES_TO', 2, 1500) x JOIN nodes d ON d.id = x.id \
                   WHERE r.src = s.id) FROM nodes s WHERE s.summary = 'lone'",
        params: &[],
        expected: &[&["lone", "-"]],
    }];
    check(&store, &ViewName::Main, &cases);
}

/// One-step hops over a per-commit relationship read the `code@` view's graph through `expand`.
#[cfg(feature = "failpoints")]
#[test]
fn per_commit_one_step_hops_read_the_code_view_graph() {
    use kaban_core::{WorkspaceId, WriteBatch};
    let scratch = Scratch::new("pattern", "per-commit");
    let store = pattern_store(&scratch);
    let summary = |s: &str| {
        let sql = format!("SELECT id FROM nodes WHERE summary = '{s}'");
        let id = rows(&store, &ViewName::Main, &sql, &[]).unwrap();
        common::nid(&id[0][0])
    };
    let (parse, log) = (summary("parse"), summary("log"));
    let view: ViewName = "code@0123456789abcdef0123456789abcdef01234567"
        .parse()
        .unwrap();
    kaban_storage_engine::catalog_testing::publish_code_batch(
        &store,
        &scratch.db(),
        &view,
        WriteBatch::new(WorkspaceId::default(), vec![]),
        &log,
        &parse,
        "HISTORY",
    )
    .unwrap();
    let cases = [
        Case {
            name: "an outgoing per-commit hop",
            pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[r:HISTORY]->(b) \
                          COLUMNS (a.summary AS a, b.summary AS b, r.rel AS rel))",
            hand_sql: "SELECT a.summary, b.summary, e.rel FROM nodes a \
                       JOIN expand(a.id, 'HISTORY', 1, 1500) e JOIN nodes b ON b.id = e.id \
                       WHERE e.kind = 'edge'",
            params: &[],
            expected: &[&["log", "parse", "HISTORY"]],
        },
        Case {
            name: "an incoming per-commit hop",
            pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (b:Entity)<-[:HISTORY]-(a) \
                          COLUMNS (b.summary AS b, a.summary AS a))",
            hand_sql: "SELECT b.summary, a.summary FROM nodes b \
                       JOIN reverse_closure(b.id, 'HISTORY', 1, 1500) e \
                       JOIN nodes a ON a.id = e.from_id WHERE e.kind = 'edge'",
            params: &[],
            expected: &[&["parse", "log"]],
        },
        Case {
            name: "an undirected per-commit hop",
            pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:HISTORY]-(b) \
                          COLUMNS (a.summary AS a, b.summary AS b))",
            hand_sql: "SELECT a.summary, b.summary FROM nodes a \
                       JOIN expand(a.id, 'HISTORY', 1, 1500) e JOIN nodes b ON b.id = e.id \
                       WHERE e.kind = 'edge' UNION ALL SELECT b.summary, a.summary FROM nodes a \
                       JOIN expand(a.id, 'HISTORY', 1, 1500) e JOIN nodes b ON b.id = e.id \
                       WHERE e.kind = 'edge'",
            params: &[],
            expected: &[&["log", "parse"], &["parse", "log"]],
        },
        Case {
            name: "two undirected per-commit hops never walk one edge out and back",
            pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:HISTORY]-(b)-[:HISTORY]-(c) \
                          COLUMNS (a.summary AS a, c.summary AS c))",
            hand_sql: "SELECT a.summary, c.summary FROM nodes a \
                       JOIN expand(a.id, 'HISTORY', 1, 1500, 'both') e1 JOIN nodes b ON b.id = \
                       CASE WHEN e1.from_id = a.id THEN e1.id ELSE e1.from_id END \
                       JOIN expand(b.id, 'HISTORY', 1, 1500, 'both') e2 JOIN nodes c ON c.id = \
                       CASE WHEN e2.from_id = b.id THEN e2.id ELSE e2.from_id END \
                       WHERE e1.kind = 'edge' AND e2.kind = 'edge' \
                       AND NOT (e1.from_id = e2.from_id AND e1.id = e2.id AND e1.rel = e2.rel)",
            params: &[],
            expected: &[],
        },
    ];
    check(&store, &view, &cases);
    // A per-commit type alternates only with per-commit ones, whatever the hop's form.
    for mixed in [
        "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:HISTORY|RELATES_TO*1..2]->(b) \
         COLUMNS (b.id AS x))",
        "SELECT * FROM GRAPH_TABLE(kaban MATCH shortestPath((a)-[:HISTORY|RELATES_TO*..2]->(b)) \
         COLUMNS (b.id AS x))",
    ] {
        match rows(&store, &view, mixed, &[]) {
            Err(StoreError::QueryRefused { construct, .. }) if construct == "HISTORY" => {}
            other => panic!("{mixed}: {other:?}"),
        }
    }
}

/// Class (d): `UNION` arms, `EXISTS` subqueries and `CASE` each keep their own binding scope.
const COMPOSITION: &[Case] = &[
    Case {
        name: "UNION ALL keeps the rows of both arms",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:Entity) RETURN a.summary AS x \
                      UNION ALL MATCH (b)-[:RELATES_TO]->(:Entity) COLUMNS (b.summary AS x))",
        hand_sql: "SELECT summary FROM nodes WHERE label = 'Entity' UNION ALL SELECT s.summary \
                   FROM edges e JOIN nodes s ON s.id = e.src JOIN nodes d ON d.id = e.dst \
                   WHERE e.rel = 'RELATES_TO' AND d.label = 'Entity'",
        params: &[],
        expected: &[&["harbor"], &["log"], &["parse"], &["parse"]],
    },
    Case {
        name: "UNION drops duplicate rows",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:Entity) RETURN a.summary AS x \
                      UNION MATCH (b)-[:RELATES_TO]->(:Entity) COLUMNS (b.summary AS x))",
        hand_sql: "SELECT summary FROM nodes WHERE label = 'Entity' UNION SELECT s.summary \
                   FROM edges e JOIN nodes s ON s.id = e.src JOIN nodes d ON d.id = e.dst \
                   WHERE e.rel = 'RELATES_TO' AND d.label = 'Entity'",
        params: &[],
        expected: &[&["harbor"], &["log"], &["parse"]],
    },
    Case {
        name: "each UNION arm binds its variables afresh",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:ToolCall) RETURN a.tool AS x \
                      UNION MATCH (a:Fact) COLUMNS (a.summary AS x))",
        hand_sql: "SELECT tool FROM ToolCall UNION SELECT summary FROM nodes WHERE label = 'Fact'",
        params: &[],
        expected: &[&["grep"], &["harbor"], &["sed"]],
    },
    Case {
        name: "EXISTS { MATCH } reads the outer variable and binds its own",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE EXISTS { \
                      MATCH (a)-[:INVOKES]->(b:Entity) WHERE b.summary = 'log' } \
                      COLUMNS (a.summary AS x))",
        hand_sql: "SELECT a.summary FROM nodes a WHERE EXISTS (SELECT 1 FROM edges e \
                   JOIN nodes b ON b.id = e.dst WHERE e.src = a.id AND e.rel = 'INVOKES' \
                   AND b.label = 'Entity' AND b.summary = 'log')",
        params: &[],
        expected: &[&["sed call"]],
    },
    Case {
        name: "EXISTS reads a core field of an outer labelled node",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) WHERE EXISTS { \
                      MATCH (t)-->(e) WHERE t.summary = 'grep call' } COLUMNS (t.tool AS x))",
        hand_sql: "SELECT t.tool FROM ToolCall t JOIN nodes n ON n.id = t.id \
                   WHERE n.summary = 'grep call' AND EXISTS (SELECT 1 FROM edges e WHERE e.src = t.id)",
        params: &[],
        expected: &[&["grep"]],
    },
    Case {
        name: "exists(pattern) filters on a correlated pattern",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) \
                      WHERE exists((a)-[:RELATES_TO]->(:Entity)) COLUMNS (a.summary AS x))",
        hand_sql: "SELECT a.summary FROM nodes a WHERE EXISTS (SELECT 1 FROM edges e \
                   JOIN nodes d ON d.id = e.dst WHERE e.src = a.id AND e.rel = 'RELATES_TO' \
                   AND d.label = 'Entity')",
        params: &[],
        expected: &[&["harbor"], &["parse"]],
    },
    Case {
        name: "EXISTS as a projected value, its new variable left of the outer one",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) \
                      COLUMNS (a.summary AS x, EXISTS { MATCH (b)-[:MENTIONS]->(a) } AS m))",
        hand_sql: "SELECT a.summary, EXISTS (SELECT 1 FROM edges e WHERE e.dst = a.id \
                   AND e.rel = 'MENTIONS') FROM nodes a WHERE a.label = 'Entity'",
        params: &[],
        expected: &[&["log", "1"], &["parse", "0"]],
    },
    Case {
        name: "a simple CASE compares its operand",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) \
                      COLUMNS (CASE t.tool WHEN 'grep' THEN 'search' ELSE 'edit' END AS x))",
        hand_sql: "SELECT CASE tool WHEN 'grep' THEN 'search' ELSE 'edit' END FROM ToolCall",
        params: &[],
        expected: &[&["edit"], &["search"]],
    },
    Case {
        name: "a searched CASE takes the first true branch, null without ELSE",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) COLUMNS (t.tool AS t, \
                      CASE WHEN t.ms > 6 THEN 'slow' WHEN t.ms > 5 THEN 'ok' END AS s))",
        hand_sql: "SELECT tool, CASE WHEN ms > 6 THEN 'slow' WHEN ms > 5 THEN 'ok' END \
                   FROM ToolCall",
        params: &[],
        expected: &[&["grep", "-"], &["sed", "slow"]],
    },
    Case {
        name: "a CASE branch holding EXISTS reads the row's own variable",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.summary AS a, \
                      CASE WHEN EXISTS { MATCH (a)-[:INVOKES]->() } THEN 'caller' ELSE 'other' END \
                      AS k))",
        hand_sql: "SELECT summary, CASE WHEN EXISTS (SELECT 1 FROM edges e WHERE e.src = n.id \
                   AND e.rel = 'INVOKES') THEN 'caller' ELSE 'other' END FROM nodes n",
        params: &[],
        expected: &[
            &["grep call", "caller"],
            &["harbor", "other"],
            &["log", "other"],
            &["parse", "other"],
            &["sed call", "caller"],
        ],
    },
    Case {
        name: "scalar NOT negates a property comparison",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) \
                      WHERE NOT t.tool = 'grep' COLUMNS (t.tool AS x))",
        hand_sql: "SELECT tool FROM ToolCall WHERE NOT tool = 'grep'",
        params: &[],
        expected: &[&["sed"]],
    },
];

#[test]
fn class_d_composition_patterns_return_the_rows_of_hand_written_sql() {
    let scratch = Scratch::new("pattern", "composition");
    check(&pattern_store(&scratch), &ViewName::Main, COMPOSITION);
}

/// Class (e): GRA-01 functions and `search` in their three lowered forms: one-row calls as
/// values, per-node ranked calls selecting the node's row, multi-row calls as `x IN fn(...)`.
const FUNCTIONS: &[Case] = &[
    Case {
        name: "degree is a one-row value",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) \
                      COLUMNS (a.summary AS a, degree(a, 'RELATES_TO', 'in') AS d))",
        hand_sql: "SELECT n.summary, (SELECT degree FROM degree(n.id, 'RELATES_TO', 'in')) \
                   FROM nodes n WHERE n.label = 'Entity'",
        params: &[],
        expected: &[&["log", "1"], &["parse", "1"]],
    },
    Case {
        name: "reachable takes two node variables",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (h {summary: 'harbor'}) \
                      MATCH (b) WHERE b.summary IN ['log', 'sed call'] COLUMNS (b.summary AS b, \
                      reachable(h, b, 'RELATES_TO', 3, 1500) AS r))",
        hand_sql: "SELECT b.summary, (SELECT reachable FROM reachable(h.id, b.id, 'RELATES_TO', \
                   3, 1500)) FROM nodes h JOIN nodes b WHERE h.summary = 'harbor' \
                   AND b.summary IN ('log', 'sed call')",
        params: &[],
        expected: &[&["log", "1"], &["sed call", "0"]],
    },
    Case {
        name: "jaccard, adamic_adar and clustering are one-row scores",
        pattern_sql: "SELECT abs(j - 0.3333) < 0.001, abs(aa - 1.4427) < 0.001, c FROM GRAPH_TABLE(kaban \
                      MATCH (h {summary: 'harbor'}) MATCH (p {summary: 'parse'}) COLUMNS ( \
                      jaccard(h, p, 'RELATES_TO,MENTIONS') AS j, \
                      adamic_adar(h, p, 'RELATES_TO,MENTIONS') AS aa, \
                      clustering(h, 'RELATES_TO,MENTIONS') AS c))",
        hand_sql: "SELECT abs(j.score - 0.3333) < 0.001, abs(aa.score - 1.4427) < 0.001, c.score \
                   FROM nodes h JOIN nodes p \
                   JOIN jaccard(h.id, p.id, 'RELATES_TO,MENTIONS') j \
                   JOIN adamic_adar(h.id, p.id, 'RELATES_TO,MENTIONS') aa \
                   JOIN clustering(h.id, 'RELATES_TO,MENTIONS') c \
                   WHERE h.summary = 'harbor' AND p.summary = 'parse'",
        params: &[],
        // Neighbours either way: harbor {parse, log}, parse {harbor, log}; log has two.
        expected: &[&["1", "1", "1"]],
    },
    Case {
        name: "triangle_count takes no node",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (h {summary: 'harbor'}) \
                      COLUMNS (triangle_count('RELATES_TO,MENTIONS', 100) AS t))",
        hand_sql: "SELECT count FROM triangle_count('RELATES_TO,MENTIONS', 100)",
        params: &[],
        expected: &[&["1"]],
    },
    Case {
        name: "pagerank selects the node's score",
        pattern_sql: "SELECT a FROM GRAPH_TABLE(kaban MATCH (a:Entity) COLUMNS (a.summary AS a, \
                      pagerank(a, 'RELATES_TO,MENTIONS', 10) AS s)) ORDER BY s DESC LIMIT 1",
        hand_sql: "SELECT n.summary FROM nodes n JOIN pagerank('RELATES_TO,MENTIONS', 10) p \
                   ON p.id = n.id WHERE n.label = 'Entity' ORDER BY p.score DESC LIMIT 1",
        params: &[],
        expected: &[&["log"]],
    },
    Case {
        name: "ppr takes the node, then its seeds",
        pattern_sql: "SELECT a FROM GRAPH_TABLE(kaban MATCH (g {summary: 'grep call'}) \
                      MATCH (a:Entity) COLUMNS (a.summary AS a, \
                      ppr(a, g, 'INVOKES,RELATES_TO', 10) AS s)) ORDER BY s DESC LIMIT 1",
        hand_sql: "SELECT n.summary FROM nodes g JOIN ppr(g.id, 'INVOKES,RELATES_TO', 10) p \
                   JOIN nodes n ON n.id = p.id WHERE g.summary = 'grep call' \
                   AND n.label = 'Entity' ORDER BY p.score DESC LIMIT 1",
        params: &[],
        // `log` is the only dangling node: its mass, spread over all five, flows back to it
        // through `sed call` and `parse` (about 0.37 against parse's 0.30).
        expected: &[&["log"]],
    },
    Case {
        name: "wcc selects the node's component",
        pattern_sql: "SELECT x.a, y.a FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.summary AS a, \
                      wcc(a, 'INVOKES', 10) AS c)) x JOIN GRAPH_TABLE(kaban MATCH (a) \
                      COLUMNS (a.summary AS a, wcc(a, 'INVOKES', 10) AS c)) y \
                      ON x.c = y.c AND x.a < y.a",
        hand_sql: "SELECT x.summary, y.summary FROM wcc('INVOKES', 10) a \
                   JOIN wcc('INVOKES', 10) b ON a.component = b.component \
                   JOIN nodes x ON x.id = a.id JOIN nodes y ON y.id = b.id \
                   WHERE x.summary < y.summary",
        params: &[],
        expected: &[&["grep call", "parse"], &["log", "sed call"]],
    },
    Case {
        name: "x.id IN expand(...) reads the reached nodes",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (h {summary: 'harbor'}) MATCH (x) \
                      WHERE x.id IN expand(h, 'RELATES_TO', 2, 1500) COLUMNS (x.summary AS x))",
        hand_sql: "SELECT n.summary FROM nodes h JOIN expand(h.id, 'RELATES_TO', 2, 1500) e \
                   JOIN nodes n ON n.id = e.id WHERE h.summary = 'harbor' AND e.kind = 'node'",
        params: &[],
        expected: &[&["log"], &["parse"]],
    },
    Case {
        name: "closure, reverse_closure and time_window_expand read the reached nodes",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (h {summary: 'harbor'}) \
                      MATCH (l {summary: 'log'}) MATCH (x) \
                      COLUMNS (x.summary AS x, x IN closure(h, 'RELATES_TO', 1, 1500) AS c, \
                      x IN reverse_closure(l, 'RELATES_TO', 2, 1500) AS r, \
                      x IN time_window_expand(h, 'RELATES_TO', 0, 4102444800000, 2, 1500) AS t))",
        hand_sql: "SELECT n.summary, \
                   n.id IN (SELECT id FROM closure(h.id, 'RELATES_TO', 1, 1500) \
                   WHERE kind = 'node'), \
                   n.id IN (SELECT id FROM reverse_closure(l.id, 'RELATES_TO', 2, 1500) \
                   WHERE kind = 'node'), \
                   n.id IN (SELECT id FROM time_window_expand(h.id, 'RELATES_TO', 0, \
                   4102444800000, 2, 1500) WHERE kind = 'node') \
                   FROM nodes h JOIN nodes l JOIN nodes n \
                   WHERE h.summary = 'harbor' AND l.summary = 'log'",
        params: &[],
        expected: &[
            &["grep call", "0", "0", "0"],
            &["harbor", "0", "1", "0"],
            &["log", "0", "0", "1"],
            &["parse", "1", "1", "1"],
            &["sed call", "0", "0", "0"],
        ],
    },
    Case {
        name: "shortest_path and weighted_shortest_path read the path's nodes",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (h {summary: 'harbor'}) \
                      MATCH (l {summary: 'log'}) MATCH (x) \
                      COLUMNS (x.summary AS x, x IN shortest_path(h, l, 'RELATES_TO', 3, 1500) AS s, \
                      x IN weighted_shortest_path(h, l, 'RELATES_TO', 3, 1500) AS w))",
        hand_sql: "SELECT n.summary, \
                   n.id IN (SELECT id FROM shortest_path(h.id, l.id, 'RELATES_TO', 3, 1500)), \
                   n.id IN (SELECT id FROM weighted_shortest_path(h.id, l.id, 'RELATES_TO', 3, \
                   1500)) FROM nodes h JOIN nodes l JOIN nodes n \
                   WHERE h.summary = 'harbor' AND l.summary = 'log'",
        params: &[],
        expected: &[
            &["grep call", "0", "0"],
            &["harbor", "1", "1"],
            &["log", "1", "1"],
            &["parse", "1", "1"],
            &["sed call", "0", "0"],
        ],
    },
    Case {
        name: "meet, common_neighbours and topo_order read their node rows",
        pattern_sql: "SELECT * FROM GRAPH_TABLE(kaban MATCH (h {summary: 'harbor'}) \
                      MATCH (p {summary: 'parse'}) MATCH (g {summary: 'grep call'}) \
                      MATCH (s {summary: 'sed call'}) MATCH (x) COLUMNS (x.summary AS x, \
                      x IN meet(g, s, 'INVOKES,RELATES_TO', 3, 1500) AS m, \
                      x IN common_neighbours(h, p, 'RELATES_TO,MENTIONS', 'out') AS c, \
                      x IN topo_order(h, 'RELATES_TO', 3, 1500) AS o))",
        hand_sql: "SELECT n.summary, \
                   n.id IN (SELECT id FROM meet(g.id, s.id, 'INVOKES,RELATES_TO', 3, 1500)), \
                   n.id IN (SELECT id FROM common_neighbours(h.id, p.id, 'RELATES_TO,MENTIONS', \
                   'out')), n.id IN (SELECT id FROM topo_order(h.id, 'RELATES_TO', 3, 1500)) \
                   FROM nodes h JOIN nodes p JOIN nodes g JOIN nodes s JOIN nodes n \
                   WHERE h.summary = 'harbor' AND p.summary = 'parse' \
                   AND g.summary = 'grep call' AND s.summary = 'sed call'",
        params: &[],
        expected: &[
            &["grep call", "0", "0", "0"],
            &["harbor", "0", "0", "1"],
            &["log", "1", "1", "1"],
            &["parse", "0", "0", "1"],
            &["sed call", "0", "0", "0"],
        ],
    },
    Case {
        name: "x IN search(q, k) reads the hits",
        pattern_sql: "SELECT x FROM GRAPH_TABLE(kaban MATCH (x) WHERE x IN search('parse', 5) \
                      COLUMNS (x.summary AS x))",
        hand_sql: "SELECT n.summary FROM search('parse', 5) s JOIN nodes n ON n.id = s.id",
        params: &[],
        expected: &[&["parse"]],
    },
];

#[test]
fn class_e_function_calls_return_the_rows_of_hand_written_sql() {
    let scratch = Scratch::new("pattern", "functions");
    check(&pattern_store(&scratch), &ViewName::Main, FUNCTIONS);
}

/// A declared label's view reads its column table for the label's own rows, archived ones
/// included, with the multiplicities of a query that also reads a declared column; the column
/// table itself stays private however it is spelled.
#[test]
fn a_declared_label_reads_core_fields_alone_and_its_column_table_stays_private() {
    use kaban_core::{ForgetMode, SchemaStore, TypeDef};
    let scratch = Scratch::new("pattern", "label-core");
    let store = pattern_store(&scratch);
    let view = ViewName::Main;
    let sed = rows(
        &store,
        &view,
        "SELECT id FROM nodes WHERE summary = 'sed call'",
        &[],
    )
    .unwrap();
    store
        .forget(
            &common::nid(&sed[0][0]),
            ForgetMode::Archive,
            &common::ctx(),
        )
        .unwrap();
    let calls = vec![vec!["grep call".to_owned()], vec!["sed call".to_owned()]];
    for (sql, oracle) in [
        (
            "SELECT n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id",
            "SELECT n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id WHERE t.tool IS t.tool",
        ),
        (
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:ToolCall) COLUMNS (a.summary AS x))",
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a:ToolCall) WHERE a.tool = a.tool \
             COLUMNS (a.summary AS x))",
        ),
    ] {
        assert_eq!(rows(&store, &view, oracle, &[]).unwrap(), calls, "{oracle}");
        let got = rows(&store, &view, sql, &[]).map_err(|e| format!("{e:?}"));
        assert_eq!(got, Ok(calls.clone()), "{sql}");
    }
    let two = vec![vec!["2".to_owned()]];
    assert_eq!(
        rows(&store, &view, "SELECT count(tool) FROM ToolCall", &[]).unwrap(),
        two
    );
    let count = rows(&store, &view, "SELECT count(*) FROM ToolCall", &[]);
    assert_eq!(count.map_err(|e| format!("{e:?}")), Ok(two));

    // A bound id and a selective indexed column each reach their rows by index.
    store
        .schema_extend(
            serde_json::from_value::<TypeDef>(serde_json::json!({"kind": "label",
                "name": "Probe", "description": "A probe",
                "columns": [{"name": "tag", "ty": "text", "indexed": true}]}))
            .unwrap(),
        )
        .unwrap();
    // A lookup by an indexed column searches the column's own index, not the label's kind.
    for (sql, param, index) in [
        (
            "SELECT n.summary FROM ToolCall t JOIN nodes n ON n.id = t.id WHERE t.id = ?1",
            sed[0][0].as_str(),
            None,
        ),
        (
            "SELECT p.id FROM Probe p WHERE p.tag = ?1",
            "rare",
            Some("col_idx_5_Probe_tag (tag=?)"),
        ),
    ] {
        let plan = rows(
            &store,
            &view,
            &format!("EXPLAIN QUERY PLAN {sql}"),
            &[param],
        )
        .unwrap();
        let loops: Vec<&String> = plan
            .iter()
            .flatten()
            .filter(|d| d.starts_with("SCAN ") || d.starts_with("SEARCH "))
            .collect();
        assert!(
            !loops.is_empty()
                && loops.iter().all(|d| d.starts_with("SEARCH "))
                && index.is_none_or(|i| loops.iter().any(|d| d.contains(i))),
            "{sql}: {plan:?}"
        );
    }

    for sql in [
        "SELECT count(*) FROM col_ToolCall",
        "SELECT count(*) FROM main.col_ToolCall",
        "SELECT count(*) FROM \"COL_toolcall\"",
        "SELECT count(*) FROM main.\"Col_ToolCall\"",
        "SELECT count(_active) FROM col_ToolCall",
        "SELECT count(*) FROM col_ToolCall c WHERE c._active IS c._active",
        "SELECT count(*) FROM col_ToolCall AS t",
        "WITH x AS (SELECT * FROM main.col_ToolCall) SELECT count(*) FROM x",
        "WITH x AS (SELECT _active FROM col_ToolCall) SELECT count(*) FROM x",
        "WITH col_ToolCall AS (SELECT 1 AS a) SELECT count(*) FROM col_ToolCall",
        "WITH col_ToolCall AS (SELECT * FROM main.col_ToolCall) SELECT count(*) FROM col_ToolCall",
    ] {
        assert!(
            matches!(
                rows(&store, &view, sql, &[]),
                Err(StoreError::QueryRefused { .. })
            ),
            "{sql}"
        );
    }
}
