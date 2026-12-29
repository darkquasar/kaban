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

fn verdict(store: &kaban_storage_engine::SqliteStore, case: &Case) -> Option<String> {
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
    // The parser ends a `//` comment at CR: the brackets after it count toward the depth.
    let cr_nested = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE // depth\r{}a.summary = 'log'{}\n\
         COLUMNS (a.summary AS x))",
        "(".repeat(70),
        ")".repeat(70)
    );
    // Edge uniqueness compares every pair of hops: a long chain is charged as it grows.
    let chain = format!(
        "SELECT count(*) FROM GRAPH_TABLE(kaban MATCH (a){} COLUMNS (a.id AS x))",
        "-[:RELATES_TO]->()".repeat(400)
    );
    // A nonbreaking space separates Cypher tokens as any other whitespace does.
    let spaced = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE {} COLUMNS (a.summary AS x))",
        vec!["true"; 3000].join("\u{a0}OR\u{a0}")
    );
    // A same-type OPTIONAL chain copies its uniqueness filters a fixed number of times, each
    // copy charged before it is built.
    let optional_chain = |hops: usize| {
        format!(
            "SELECT count(*) FROM GRAPH_TABLE(kaban MATCH (a) OPTIONAL MATCH (a){} \
             COLUMNS (a.id AS x))",
            "-[:RELATES_TO]->()".repeat(hops)
        )
    };
    // A simple CASE copies its THEN once per WHEN operand: nested ones are charged per copy.
    let mut cases_nested = "a.summary".to_owned();
    for _ in 0..6 {
        cases_nested = format!(
            "CASE a.summary WHEN {} THEN {cases_nested} END",
            ["'q'"; 10].join(", ")
        );
    }
    let cases_nested =
        format!("SELECT x FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS ({cases_nested} AS x))");
    let long = |n: usize| {
        format!(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE a.summary <> '{}' \
             COLUMNS (a.summary AS x)) WHERE x = 'log'",
            "z".repeat(n)
        )
    };
    let big_case_ordered = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (CASE WHEN a.summary = '{}' THEN 1 END \
         AS x ORDER BY {}))",
        "z".repeat(16_000),
        vec!["(x)"; 900].join(",")
    );
    let dollar = format!(
        "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WHERE true{} COLUMNS (a.summary AS x))",
        " OR$1".repeat(2100)
    );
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
        // The scanner reads comments, strings and names as the pinned parser does: a `//`
        // comment ends at CR, block comments nest, a backslash escapes inside a name.
        case(&cr_nested, Limit("pattern_depth")),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) /* outer /* inner */ ( */ \
             WHERE a.summary = 'log' COLUMNS (a.summary AS x))",
            Rows(&["log"]),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) \
             COLUMNS (a.summary AS `x\\`(`))",
            Rows(&["log"]),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) \
             COLUMNS (a.summary AS x]) WHERE x = 'log'",
            Refused("GRAPH_TABLE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.id AS x, a.label AS X))",
            Refused("COLUMNS"),
        ),
        // `dir` defaults to out for `expand` only; the other traversals still require it.
        case(
            "SELECT degree FROM degree((SELECT id FROM nodes WHERE summary = 'parse'), \
             'RELATES_TO', NULL)",
            Refused("dir"),
        ),
        case(
            "SELECT count(*) FROM common_neighbours((SELECT id FROM nodes WHERE summary = 'parse'), \
             (SELECT id FROM nodes WHERE summary = 'log'), 'RELATES_TO', NULL)",
            Refused("dir"),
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
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a:Entity) MATCH (a:Fact) COLUMNS (a.id AS x))",
            Refused("multiple labels"),
        ),
        // Shaping: WITH carries only what it projects; aggregates sit in projections.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-->(b) WITH a COLUMNS (b.summary AS x))",
            Refused("b"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[r]->(b) WITH r COLUMNS (r.rel AS x))",
            Refused("r"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WITH a.summary AS s MATCH (s)-->(b) \
             COLUMNS (b.id AS x))",
            Refused("s"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WITH * COLUMNS (a.id AS x))",
            Refused("WITH *"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban OPTIONAL MATCH (a) COLUMNS (a.id AS x))",
            Refused("OPTIONAL MATCH"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) OPTIONAL MATCH (a) WHERE a.summary = 'x' \
             COLUMNS (a.id AS x))",
            Refused("OPTIONAL MATCH"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE count(a) > 1 COLUMNS (a.id AS x))",
            Refused("count"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (max(count(a)) AS x))",
            Refused("count"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (stdev(a.id) AS x))",
            Refused("stdev"),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WITH count(a) AS n COLUMNS (n AS x))",
            Rows(&["5"]),
        ),
        // Composition: each UNION arm and EXISTS subquery binds its own variables.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) RETURN a.id AS x \
             UNION MATCH (b) COLUMNS (a.id AS x))",
            Refused("a"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) RETURN a.id AS x \
             UNION ALL MATCH (b) COLUMNS (b.id AS y))",
            Refused("UNION"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE EXISTS { MATCH (a)-->(b) } \
             COLUMNS (b.id AS x))",
            Refused("b"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE NOT EXISTS { MATCH (a)-->(b) } \
             COLUMNS (a.id AS x))",
            Refused("negated pattern predicate"),
        ),
        // UNION and UNION ALL never mix in one statement, in either order.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) RETURN 1 AS x \
             UNION MATCH (a {summary: 'log'}) RETURN 2 AS x \
             UNION ALL MATCH (a {summary: 'log'}) COLUMNS (3 AS x))",
            Refused("UNION"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) RETURN 1 AS x \
             UNION ALL MATCH (a {summary: 'log'}) RETURN 2 AS x \
             UNION MATCH (a {summary: 'log'}) COLUMNS (3 AS x))",
            Refused("UNION"),
        ),
        // Functions: a multi-row one only as `x IN fn(...)`, a one-row one never there.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
             COLUMNS (expand(a, 'RELATES_TO', 1, 10) AS x))",
            Refused("table function in expression"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
             WHERE a IN degree(a, 'RELATES_TO', 'out') COLUMNS (a.id AS x))",
            Refused("degree"),
        ),
        // A call takes its function's argument count, the ranked node and optional `dir` included.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) \
             COLUMNS (degree(a, 'RELATES_TO', 'out', 0) AS x))",
            Refused("degree"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (pagerank(a, 'RELATES_TO') AS x))",
            Refused("pagerank"),
        ),
        case(
            "SELECT count(*) >= 0 FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) MATCH (b) \
             WHERE b IN expand(a, 'RELATES_TO', 1, 10, 'both') COLUMNS (b.id AS x))",
            Rows(&["1"]),
        ),
        // An outer CTE named like a function never stands in for the call.
        case(
            "WITH degree AS (SELECT 1 AS degree), expand AS (SELECT 'none' AS id) \
             SELECT count(*) >= 0 FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) MATCH (b) \
             WHERE b IN expand(a, 'RELATES_TO', 1, 10) \
             COLUMNS (degree(a, 'RELATES_TO', 'out') AS x))",
            Rows(&["1"]),
        ),
        // Refusal inventory (research section 8): writes, procedures, schema commands, path
        // modes and bindings, list forms and the six excluded algorithms.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) DELETE a COLUMNS (a.id AS x))",
            Refused("DELETE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) DETACH DELETE a COLUMNS (a.id AS x))",
            Refused("DELETE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) SET a.summary = 'x' COLUMNS (a.id AS x))",
            Refused("SET"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) REMOVE a:Fact COLUMNS (a.id AS x))",
            Refused("REMOVE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban CREATE (a) COLUMNS (a.id AS x))",
            Refused("CREATE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MERGE (a) COLUMNS (a.id AS x))",
            Refused("MERGE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) FOREACH (v IN [1] | SET a.p = v) COLUMNS (a.id AS x))",
            Refused("FOREACH"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban CALL db.labels() YIELD label COLUMNS (label AS x))",
            Refused("CALL"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) CALL { MATCH (b) RETURN b } COLUMNS (a.id AS x))",
            Refused("CALL"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban LOAD CSV FROM 'file:///x' AS row COLUMNS (row AS x))",
            Refused("LOAD CSV"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban CREATE INDEX FOR (a:Fact) ON (a.summary) COLUMNS (1 AS x))",
            Refused("CREATE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[*]-(b) COLUMNS (b.id AS x))",
            Refused("unbounded [*]"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH TRAIL (a)-[*1..2]->(b) COLUMNS (b.id AS x))",
            Refused("TRAIL"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH ACYCLIC (a)-[*1..2]->(b) COLUMNS (b.id AS x))",
            Refused("ACYCLIC"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH SIMPLE (a)-[*1..2]->(b) COLUMNS (b.id AS x))",
            Refused("SIMPLE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (date('2026-01-01') AS x))",
            Refused("date"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (point({x: 1, y: 2}) AS x))",
            Refused("point"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS ([v IN [1, 2] | v] AS x))",
            Refused("list comprehension"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (reduce(t = 0, v IN [1, 2] | t + v) AS x))",
            Refused("reduce"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH p = (a)-->(b) COLUMNS (length(p) AS x))",
            Refused("path binding"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH p = (a)-->(b) COLUMNS (nodes(p) AS x))",
            Refused("path binding"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (relationships(a) AS x))",
            Refused("relationships"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE NOT (a)-->() COLUMNS (a.id AS x))",
            Refused("negated pattern predicate"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE NOT exists((a)-->()) COLUMNS (a.id AS x))",
            Refused("negated pattern predicate"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a), (b) COLUMNS (a.id AS x))",
            Refused("multi-pattern MATCH"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (betweenness(a, 'RELATES_TO', 10) AS x))",
            Refused("betweenness"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (louvain(a, 'RELATES_TO', 10) AS x))",
            Refused("louvain"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (k_core(a, 'RELATES_TO', 10) AS x))",
            Refused("k_core"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (articulation_points(a, 'RELATES_TO', 10) AS x))",
            Refused("articulation_points"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (label_propagation(a, 'RELATES_TO', 10) AS x))",
            Refused("label_propagation"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE a.id IN all_paths(a, 'RELATES_TO') COLUMNS (a.id AS x))",
            Refused("all_paths"),
        ),
        // Named refusals where openCypher would answer (listed in the query guide).
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) RETURN a.id AS x, a.label AS y UNION MATCH (a) COLUMNS (a.label AS y, a.id AS x))",
            Refused("UNION"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[r]->(b) WHERE EXISTS { MATCH (a)-[r]->(b) } COLUMNS (a.id AS x))",
            Refused("r"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WITH a AS x, a AS X COLUMNS (x.id AS x))",
            Refused("WITH"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) WHERE EXISTS { MATCH (a)-->() RETURN true } COLUMNS (a.id AS x))",
            Refused("RETURN"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (CASE WHEN exists((a)-->()) THEN 1 ELSE 0 END AS x))",
            Refused("pattern syntax"),
        ),
        // An excluded suffix after a valid query is refused, never dropped.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) RETURN a.id AS x DELETE a COLUMNS (x AS y))",
            Refused("DELETE"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.id AS x) DELETE a)",
            Refused("COLUMNS"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) DROP INDEX i COLUMNS (a.id AS x))",
            Refused("DROP"),
        ),
        // Controls: the same words in strings and comments, beside supported EXISTS and NOT.
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) \
             WHERE a.summary <> 'DELETE a CALL louvain()' // SET a.x = 1\n\
             AND NOT a.summary = 'x' AND EXISTS { MATCH (a)<--() } COLUMNS (a.summary AS x))",
            Rows(&["log"]),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a {summary: 'log'}) \
             WHERE NOT EXISTS { MATCH (a)<--() } OR true COLUMNS ('reduce(p)' AS x))",
            Refused("negated pattern predicate"),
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
        // Traversal: bounded hops only; a per-commit relationship is reached at a code@ view.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[*]->(b) COLUMNS (b.id AS x))",
            Refused("unbounded [*]"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:RELATES_TO*2..]->(b) COLUMNS (b.id AS x))",
            Refused("unbounded [*]"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[*0..2]->(b) COLUMNS (b.id AS x))",
            Refused("zero-length relationship"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[*3..1]->(b) COLUMNS (b.id AS x))",
            Refused("variable-length bounds"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[*1..256]->(b) COLUMNS (b.id AS x))",
            Refused("variable-length bounds"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:HISTORY]->(b) COLUMNS (b.id AS x))",
            Refused("HISTORY"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[:HISTORY*1..2]->(b) COLUMNS (b.id AS x))",
            Refused("HISTORY"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[r*1..2]->(b) COLUMNS (r AS x))",
            Refused("r"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a)-[r*1..2]->(b) COLUMNS (r.weight AS x))",
            Refused("weight"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH shortestPath((a)-[r:RELATES_TO*..2]->(b)) \
             COLUMNS (b.id AS x))",
            Refused("shortestPath"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH shortestPath((a)-[:RELATES_TO*2..3]->(b)) \
             COLUMNS (b.id AS x))",
            Refused("shortestPath"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH p = shortestPath((a)-[:RELATES_TO*..2]->(b)) \
             COLUMNS (b.id AS x))",
            Refused("path binding"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH allShortestPaths((a)-[:RELATES_TO*..2]->(b)) \
             COLUMNS (b.id AS x))",
            Refused("allShortestPaths"),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a {summary: 'harbor'})-[*1..2]->(b:Entity) \
             COLUMNS (b.summary AS x)) WHERE x = 'nothing'",
            Rows(&[]),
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
        Case {
            statement: chain,
            memory_bytes: Some(4 << 20),
            outcome: Limit("memory_bytes"),
        },
        case(&spaced, Limit("pattern_tokens")),
        Case {
            statement: cases_nested,
            memory_bytes: Some(4 << 20),
            outcome: Limit("memory_bytes"),
        },
        Case {
            statement: optional_chain(10),
            memory_bytes: Some(4 << 20),
            outcome: Rows(&["5"]),
        },
        Case {
            statement: optional_chain(400),
            memory_bytes: Some(4 << 20),
            outcome: Limit("memory_bytes"),
        },
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS (a.summary AS x LIMIT -1))",
            Refused("LIMIT"),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) WITH a SKIP -1 COLUMNS (a.summary AS x))",
            Refused("SKIP"),
        ),
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) COLUMNS (count(*) > t.ms AS x))",
            Refused("COLUMNS"),
        ),
        // An outer node used as an EXISTS endpoint is a read of it beside the aggregate.
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (a) COLUMNS \
             (CASE WHEN EXISTS { MATCH (a)-->() } THEN count(*) ELSE 0 END AS x))",
            Refused("COLUMNS"),
        ),
        // A node bound inside the EXISTS is its own, not a read beside the aggregate.
        case(
            "SELECT x FROM GRAPH_TABLE(kaban MATCH (t:ToolCall) COLUMNS \
             (CASE WHEN EXISTS { MATCH (b)-->() WHERE b.summary = 'none' } THEN 1 \
             ELSE count(*) END AS x))",
            Rows(&["2"]),
        ),
        // Every copy of a projected CASE is charged: ORDER BY reads it once per term.
        Case {
            statement: big_case_ordered,
            memory_bytes: Some(4 << 20),
            outcome: Limit("memory_bytes"),
        },
        // `$` starts a parameter token: `OR$1` is two tokens toward the bound.
        case(&dollar, Limit("pattern_tokens")),
        // Administrative commands are refused by name, alone or after a valid prefix.
        case(
            "SELECT * FROM GRAPH_TABLE(kaban SHOW USERS COLUMNS (1 AS x))",
            Refused("SHOW"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban MATCH (a) SHOW DATABASES COLUMNS (a.id AS x))",
            Refused("SHOW"),
        ),
        case(
            "SELECT * FROM GRAPH_TABLE(kaban GRANT ROLE reader TO bob COLUMNS (1 AS x))",
            Refused("GRANT"),
        ),
    ];
    let mut wrong: Vec<String> = cases.iter().filter_map(|c| verdict(&store, c)).collect();
    // A bound SKIP or LIMIT below zero is refused, never read as no limit.
    for (sql, param, rows) in [
        ("COLUMNS (a.summary AS x LIMIT $1)", "-1", None),
        ("COLUMNS (a.summary AS x SKIP $1)", "-1", None),
        ("COLUMNS (a.summary AS x LIMIT $1)", "1", Some(1)),
    ] {
        let statement = Statement {
            view: ViewName::Main,
            sql: format!("SELECT x FROM GRAPH_TABLE(kaban MATCH (a) {sql})"),
            params: vec![SqlValue::Text(param.into())],
        };
        let result = store.query(&statement, &QueryLimits::default());
        if result.as_ref().ok().map(|r| r.rows.len()) != rows {
            wrong.push(format!("{sql} with {param}: {result:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// QRY-03 and wave 2 item 2.1.4: a traversal its cap of 1500 cut never reads as complete, while
/// exactly 1500 reached nodes are a complete answer.
#[test]
fn a_traversal_cut_by_its_cap_is_refused_and_a_complete_one_at_the_cap_answers() {
    use kaban_core::{IngestStore, NewNode, NodeId, Op, WorkspaceId, WriteBatch};
    let scratch = Scratch::new("pattern", "cap");
    let store = kaban_storage_engine::SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let node = |summary: &str| {
        let id = NodeId::new();
        let op = Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: "Fact".into(),
                text: format!("the {summary} node"),
                summary: Some(summary.into()),
                ..Default::default()
            },
        };
        (id, op)
    };
    let (wide, wide_op) = node("wide");
    let (full, full_op) = node("full");
    let mut ops = vec![wide_op, full_op];
    for i in 0..1501 {
        let (leaf, op) = node(&format!("leaf {i}"));
        ops.push(op);
        let hubs: &[&NodeId] = if i < 1500 { &[&wide, &full] } else { &[&wide] };
        for hub in hubs {
            ops.push(Op::UpsertEdge {
                src: (*hub).clone(),
                dst: leaf.clone(),
                rel: "RELATES_TO".into(),
                props: None,
            });
        }
    }
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &common::ctx())
        .unwrap();
    let count = |hub: &str| {
        format!(
            "SELECT count(*) FROM GRAPH_TABLE(kaban MATCH (h {{summary: '{hub}'}})-[*1..2]->(x) \
             COLUMNS (x.id AS x))"
        )
    };
    let cases = [
        case(&count("wide"), Limit("cap")),
        case(&count("full"), Rows(&["3000"])),
        case(
            "SELECT count(*) FROM GRAPH_TABLE(kaban MATCH shortestPath((h {summary: 'wide'})\
             -[:RELATES_TO*..1]->(x)) COLUMNS (x.id AS x))",
            Limit("cap"),
        ),
        // An outer SQL traversal's own cap still truncates; only a lowered one refuses.
        case(
            "SELECT count(DISTINCT g.h) FROM GRAPH_TABLE(kaban MATCH (h {summary: 'full'}) \
             COLUMNS (h.id AS h)) g JOIN expand(g.h, 'RELATES_TO', 1, 1) e",
            Rows(&["1"]),
        ),
        case(
            "SELECT count(*) FROM GRAPH_TABLE(kaban MATCH (h {summary: 'wide'})-[*1..1]->(x) \
             COLUMNS (h.id AS h)) g JOIN expand(g.h, 'RELATES_TO', 1, 1) e",
            Limit("cap"),
        ),
    ];
    let wrong: Vec<String> = cases.iter().filter_map(|c| verdict(&store, c)).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
