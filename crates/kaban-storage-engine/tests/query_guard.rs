//! The public query connection permits model reads and refuses other statement classes.
#![allow(clippy::unwrap_used, clippy::panic)]
mod common;
use common::{Scratch, created, ctx};
use kaban_core::{
    ForgetMode, MemoryStore, QueryLimits, SchemaStore, SqlValue, Statement, StoreError, ViewName,
};
use kaban_storage_engine::SqliteStore;
use sha2::Digest as _;

fn statement(sql: &str) -> Statement {
    Statement {
        view: ViewName::Main,
        sql: sql.into(),
        params: vec![],
    }
}

#[test]
fn the_indexed_public_projection_is_readable_and_the_backing_tables_are_private() {
    let scratch = Scratch::new("query", "guard");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let id = created(&store, "Fact", "seaglass").id;
    let mut select = statement("SELECT id, label FROM nodes WHERE id = ?1");
    select.params.push(SqlValue::Text(id.clone()));
    let limits = QueryLimits::default();
    assert_eq!(
        store.query(&select, &limits).unwrap().rows,
        vec![vec![SqlValue::Text(id), SqlValue::Text("Fact".into())]]
    );
    assert_eq!(
        store
            .query(&statement("SELECT count(*) FROM nodes"), &limits)
            .unwrap()
            .rows,
        vec![vec![SqlValue::Integer(1)]]
    );
    assert_eq!(
        store
            .query(&statement("SELECT count(*) FROM Fact"), &limits)
            .unwrap()
            .rows,
        vec![vec![SqlValue::Integer(1)]]
    );
    // A CTE read without naming a column reaches no stored value of its own.
    assert_eq!(
        store
            .query(
                &statement("WITH t AS (SELECT id FROM nodes) SELECT count(*) FROM t"),
                &limits
            )
            .unwrap()
            .rows,
        vec![vec![SqlValue::Integer(1)]]
    );
    select.sql.insert_str(0, "EXPLAIN QUERY PLAN ");
    let plan = store.query(&select, &limits).unwrap();
    assert!(plan.rows.iter().flatten().any(|v| matches!(v,SqlValue::Text(detail) if detail.contains("SEARCH") && detail.contains("id=?"))),"{plan:?}");
    // QRY-04, PC-11: one row per refused class, each named by the construct it used.
    let other = Scratch::new("query", "guard-other");
    drop(SqliteStore::open(&other.db(), &other.keys()).unwrap());
    let digest = || sha2::Sha256::digest(std::fs::read(other.db()).unwrap());
    let before = digest();
    let attach = format!("ATTACH '{}' AS o", other.db().display());
    let wrong = [
        ("SELECT id FROM main.node", "node"),
        ("SELECT * FROM node", "node"),
        // An unqualified table read for no column is a private count, not a CTE.
        ("SELECT count(*) FROM node", "node"),
        ("SELECT 1 FROM cat_generation", "cat_generation"),
        ("SELECT count(*) FROM sqlite_schema", "sqlite_schema"),
        ("SELECT * FROM main.rollup", "table or column"),
        ("SELECT rid FROM Fact", "statement"),
        ("SELECT * FROM cat_generation", "cat_generation"),
        ("SELECT * FROM cat_extent", "cat_extent"),
        ("SELECT * FROM sqlite_schema", "sqlite_schema"),
        (
            "SELECT * FROM pragma_table_info('node')",
            "pragma_table_info",
        ),
        ("PRAGMA user_version", "PRAGMA"),
        (&attach, "ATTACH"),
        ("SELECT load_extension('x')", "load_extension"),
        ("SELECT 1; SELECT 2", "statements"),
        ("INSERT INTO main.node(id) VALUES ('x')", "INSERT"),
        ("UPDATE main.node SET status = 'x'", "UPDATE"),
        ("DELETE FROM main.node", "DELETE"),
        ("CREATE TABLE t(x)", "CREATE"),
        (
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3) \
             SELECT count(*) FROM r",
            "WITH RECURSIVE",
        ),
        ("SELECT * FROM GRAPH_TABLE (g MATCH (a))", "GRAPH_TABLE"),
    ]
    .into_iter()
    .filter_map(|(sql, name)| {
        let result = store.query(&statement(sql), &limits);
        let named =
            matches!(&result,Err(StoreError::QueryRefused{construct,..}) if construct==name);
        (!named).then(|| format!("{name}: {result:?}"))
    })
    .collect::<Vec<_>>();
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(digest(), before, "ATTACH must not touch the other project");
    assert!(matches!(
        store.query(&statement("DELETE FROM nodes"), &limits),
        Err(StoreError::QueryRefused { .. })
    ));
}

#[test]
fn explain_costs_search_from_the_selected_snapshot_before_any_scan() {
    let scratch = Scratch::new("query", "explain-snapshot");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let explain = statement("EXPLAIN QUERY PLAN SELECT id FROM search('seaglass', 5)");
    let detail = || {
        let plan = store.query(&explain, &QueryLimits::default()).unwrap();
        plan.rows
            .into_iter()
            .flatten()
            .find_map(|v| match v {
                SqlValue::Text(s) if s.contains("VIRTUAL TABLE INDEX") => Some(s),
                _ => None,
            })
            .unwrap()
    };
    let empty = detail();
    let search = statement("SELECT id FROM search('seaglass',5)");
    assert_eq!(
        store.query(&search, &QueryLimits::default()).unwrap().rows,
        Vec::<Vec<SqlValue>>::new()
    );
    let id = created(&store, "Fact", "seaglass").id;
    let populated = detail();
    assert_ne!(
        empty, populated,
        "the empty snapshot must select the known-empty scan"
    );
    assert!(empty.ends_with(":1"), "{empty}");
    assert!(populated.ends_with(':'), "{populated}");
    assert_eq!(
        store.query(&search, &QueryLimits::default()).unwrap().rows,
        vec![vec![SqlValue::Text(id)]]
    );
}

#[test]
fn the_final_result_reports_truncation_and_enforces_query_limits() {
    let scratch = Scratch::new("query", "limits");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let sql = statement("VALUES (1),(2)");
    let mut limits = QueryLimits {
        rows: 1,
        ..Default::default()
    };
    let set = store.query(&sql, &limits).unwrap();
    assert_eq!(set.rows, vec![vec![SqlValue::Integer(1)]]);
    assert!(set.truncated);
    // QRY-09: 50 rows by default, 1500 admitted, 1501 refused by name.
    let values = |n: i64| {
        let rows: Vec<_> = (1..=n).map(|i| format!("({i})")).collect();
        statement(&format!("VALUES {}", rows.join(",")))
    };
    let set = store.query(&values(51), &QueryLimits::default()).unwrap();
    assert_eq!(set.rows.len(), 50);
    assert!(set.truncated);
    limits.rows = 1500;
    let set = store.query(&values(1501), &limits).unwrap();
    assert_eq!(set.rows.len(), 1500);
    assert!(set.truncated);
    limits.rows = 1501;
    assert!(matches!(
        store.query(&sql, &limits),
        Err(StoreError::QueryLimit { limit: "rows", .. })
    ));
    // A search's k is a row count like any other: 1501 is refused by name, even over an empty
    // corpus. A value SQLite would build past value_bytes is refused by that name.
    let wrong = [
        ("SELECT id FROM search('seaglass', 1501)", "k"),
        ("SELECT length(zeroblob(1000000000))", "value_bytes"),
    ]
    .into_iter()
    .filter_map(|(sql, name)| {
        let result = store.query(&statement(sql), &QueryLimits::default());
        let named = matches!(&result, Err(StoreError::QueryLimit { limit, .. }) if *limit == name);
        (!named).then(|| format!("{name}: {result:?}"))
    })
    .collect::<Vec<_>>();
    assert!(wrong.is_empty(), "{wrong:#?}");
    limits = QueryLimits {
        value_bytes: 16,
        ..Default::default()
    };
    let mut bound = statement("SELECT ?1");
    bound.params.push(SqlValue::Blob(vec![0; 17]));
    assert!(matches!(
        store.query(&bound, &limits),
        Err(StoreError::QueryLimit {
            limit: "value_bytes",
            ..
        })
    ));
    limits = QueryLimits {
        memory_bytes: 16,
        ..Default::default()
    };
    assert!(matches!(
        store.query(&sql, &limits),
        Err(StoreError::QueryLimit {
            limit: "memory_bytes",
            ..
        })
    ));
}

#[test]
fn unused_ontology_descriptions_do_not_consume_the_query_working_set() {
    let scratch = Scratch::new("query", "schema-size");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let mut def = store
        .schema()
        .unwrap()
        .into_iter()
        .find(|d| d.name == "Entity")
        .unwrap();
    def.name = "Documented".into();
    def.ns = None;
    def.builtin = false;
    def.description = "x".repeat(640 * 1024);
    def.declaration = kaban_core::TypeDeclaration::default();
    store.schema_extend(def).unwrap();
    let id = created(&store, "Documented", "seaglass").id;
    let mut sql = statement("SELECT label FROM nodes WHERE id=?1");
    sql.params.push(SqlValue::Text(id));
    assert_eq!(
        store.query(&sql, &QueryLimits::default()).unwrap().rows,
        vec![vec![SqlValue::Text("Documented".into())]]
    );
}

#[test]
fn main_can_query_a_relationship_named_code_symbol_names() {
    let scratch = Scratch::new("query", "code-symbol-names");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let rel = serde_json::json!({
        "kind": "rel", "name": "CODE_SYMBOL_NAMES", "description": "A symbol names a fact"
    });
    store
        .schema_extend(serde_json::from_value(rel).unwrap())
        .unwrap();
    let src = created(&store, "Entity", "symbol").id;
    let dst = created(&store, "Fact", "named fact").id;
    store
        .link(
            &common::nid(&src),
            &common::nid(&dst),
            "CODE_SYMBOL_NAMES",
            None,
            None,
            &ctx(),
        )
        .unwrap();

    let sql = statement("SELECT src, dst FROM CODE_SYMBOL_NAMES");
    let rows = store.query(&sql, &QueryLimits::default()).unwrap().rows;
    assert_eq!(rows, vec![vec![SqlValue::Text(src), SqlValue::Text(dst)]]);
}

#[test]
fn earlier_format_14_relationships_have_row_views_without_a_per_commit_flag() {
    let scratch = Scratch::new("query", "early-model");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let id = created(&store, "Fact", "legacy row").id;
    drop(store);
    let conn = rusqlite::Connection::open(scratch.db()).unwrap();
    conn.execute_batch("ALTER TABLE schema_type DROP COLUMN per_commit")
        .unwrap();
    drop(conn);
    let actor = kaban_core::ActorId::parse("local").unwrap();
    let (reader, _) = SqliteStore::open_diagnostic(&scratch.db(), &scratch.keys(), &actor).unwrap();
    {
        let rows=reader.query(&statement("SELECT sql_name,per_commit FROM model() WHERE declared_name='PART_OF' AND column_name='src'"),&QueryLimits::default()).unwrap().rows;
        assert_eq!(
            rows,
            vec![vec![SqlValue::Text("PART_OF".into()), SqlValue::Integer(0)]]
        );
    }
    drop(reader);
    let writer = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let mut select = statement("SELECT id FROM Fact WHERE id=?1");
    select.params.push(SqlValue::Text(id.clone()));
    assert_eq!(
        writer.query(&select, &QueryLimits::default()).unwrap().rows,
        vec![vec![SqlValue::Text(id)]]
    );
}

/// QRY-06, PC-17: SQLite's own sort and group storage is charged to the request. A grouping of
/// every pair of nodes fails by name under a budget smaller than SQLite's in-memory sort area,
/// and under one smaller than the sorted rows (which the default FILE temp store spills) it
/// returns the exact count.
#[test]
fn a_grouping_beyond_the_memory_budget_is_refused_and_a_spilling_one_within_it_is_exact() {
    const NODES: i64 = 400;
    // MiB: the plain count fits in SMALL, the grouping does not; SPILL is under half the rows.
    const SMALL: u64 = 2;
    const SPILL: u64 = 6;
    let scratch = Scratch::new("query", "spill");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let ops = (0..NODES)
        .map(|i| kaban_core::Op::UpsertNode {
            id: kaban_core::NodeId::new(),
            node: kaban_core::NewNode {
                kind: "Fact".into(),
                text: format!("pair {i}"),
                ..Default::default()
            },
        })
        .collect();
    kaban_core::IngestStore::apply_batch(
        &store,
        kaban_core::WriteBatch::new(kaban_core::WorkspaceId::default(), ops),
        &common::ctx(),
    )
    .unwrap();
    // 160,000 keys of 72 bytes: over 11 MiB of sorted rows held in memory.
    let pairs = statement(
        "SELECT count(*) FROM (SELECT a.id || b.id AS k FROM nodes a, nodes b GROUP BY k)",
    );
    let with = |mib: u64| QueryLimits {
        memory_bytes: mib << 20,
        time: std::time::Duration::from_secs(60),
        ..Default::default()
    };
    let count = statement("SELECT count(*) FROM nodes");
    assert_eq!(
        store.query(&count, &with(SMALL)).unwrap().rows,
        vec![vec![SqlValue::Integer(NODES)]]
    );
    let refused = store.query(&pairs, &with(SMALL));
    assert!(
        matches!(
            refused,
            Err(StoreError::QueryLimit {
                limit: "memory_bytes",
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(
        store.query(&pairs, &with(SPILL)).unwrap().rows,
        vec![vec![SqlValue::Integer(NODES * NODES)]]
    );
}

/// `body(id)` returns the stored body exactly as the row reads return it, decoded from the
/// codec, one row for a present node and none for an unknown id; a body larger than
/// `value_bytes` is refused by that name before it is decoded.
#[test]
fn a_body_reads_back_exactly_and_a_large_one_is_refused_by_value_bytes() {
    let scratch = Scratch::new("query", "body");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let text = "a lighthouse keeper's log, line after line. ".repeat(40);
    let id = created(&store, "Fact", &text).id;
    let stored = store
        .get(&kaban_core::NodeId::parse(&id).unwrap(), false)
        .unwrap()
        .unwrap()
        .text;
    assert_eq!(stored, text);
    let mut read = statement("SELECT b.body FROM nodes n, body(n.id) b WHERE n.id = ?1");
    read.params.push(SqlValue::Text(id));
    assert_eq!(
        store.query(&read, &QueryLimits::default()).unwrap().rows,
        vec![vec![SqlValue::Text(stored)]]
    );
    let mut unknown = statement("SELECT body FROM body(?1)");
    unknown
        .params
        .push(SqlValue::Text(kaban_core::NodeId::new().to_string()));
    assert_eq!(
        store.query(&unknown, &QueryLimits::default()).unwrap().rows,
        Vec::<Vec<SqlValue>>::new()
    );
    // A forgotten node keeps its text in storage, but neither its body nor its projection
    // rows (`nodes`, its label view, `edges` at either endpoint) are read back.
    let keeper = kaban_core::NodeId::parse(&created(&store, "Fact", "a keeper").id).unwrap();
    for mode in [ForgetMode::Tombstone, ForgetMode::Invalidate] {
        let gone = created(&store, "Fact", "a note left behind").id;
        let gone_id = kaban_core::NodeId::parse(&gone).unwrap();
        store
            .link(&keeper, &gone_id, "RELATES_TO", None, None, &ctx())
            .unwrap();
        store
            .link(&gone_id, &keeper, "RELATES_TO", None, None, &ctx())
            .unwrap();
        store.forget(&gone_id, mode, &ctx()).unwrap();
        for sql in [
            "SELECT body FROM body(?1)",
            "SELECT summary, tags FROM nodes WHERE id = ?1",
            "SELECT id FROM Fact WHERE id = ?1",
            "SELECT src, dst FROM edges WHERE src = ?1 OR dst = ?1",
        ] {
            let mut forgotten = statement(sql);
            forgotten.params.push(SqlValue::Text(gone.clone()));
            assert_eq!(
                store
                    .query(&forgotten, &QueryLimits::default())
                    .unwrap()
                    .rows,
                Vec::<Vec<SqlValue>>::new(),
                "{mode:?} {sql}"
            );
        }
    }
    let small = QueryLimits {
        value_bytes: 100,
        ..Default::default()
    };
    let refused = store.query(&read, &small);
    assert!(
        matches!(
            refused,
            Err(StoreError::QueryLimit {
                limit: "value_bytes",
                ..
            })
        ),
        "{refused:?}"
    );
    // An incompressible body is stored past the public length limit itself, and is refused by
    // the same name rather than as a backend failure.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: String = (0..4000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(
                b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
                    [(state % 62) as usize],
            )
        })
        .collect();
    let mut wide = statement("SELECT body FROM body(?1)");
    wide.params
        .push(SqlValue::Text(created(&store, "Fact", &noise).id));
    let small = QueryLimits {
        value_bytes: 1000,
        ..Default::default()
    };
    let refused = store.query(&wide, &small);
    assert!(
        matches!(
            refused,
            Err(StoreError::QueryLimit {
                limit: "value_bytes",
                ..
            })
        ),
        "{refused:?}"
    );
}

/// QRY-05: `model()` names exactly the declared model, the two fixed views and the table
/// functions the surface accepts.
#[test]
fn the_model_names_the_declared_model_the_fixed_views_and_every_function() {
    let scratch = Scratch::new("query", "model-names");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let all = QueryLimits {
        rows: 1500,
        ..Default::default()
    };
    let names = store
        .query(
            &statement("SELECT DISTINCT kind, declared_name FROM model()"),
            &all,
        )
        .unwrap();
    assert!(!names.truncated);
    let mut found: Vec<(String, String)> = names
        .rows
        .into_iter()
        .map(|row| match &row[..] {
            [SqlValue::Text(kind), SqlValue::Text(name)] => (kind.clone(), name.clone()),
            other => panic!("{other:?}"),
        })
        .collect();
    found.sort();
    let mut want: Vec<(String, String)> = store
        .schema()
        .unwrap()
        .into_iter()
        .map(|d| (d.kind, d.name))
        .chain(["nodes", "edges"].map(|v| ("view".into(), v.into())))
        .chain(
            [
                "adamic_adar",
                "body",
                "closure",
                "clustering",
                "code_edges",
                "code_meta",
                "code_node",
                "code_nodes_enclosing",
                "code_nodes_in_file",
                "code_nodes_in_ranges",
                "code_occurrences",
                "code_occurrences_in_file",
                "code_snippet",
                "common_neighbours",
                "degree",
                "expand",
                "jaccard",
                "meet",
                "model",
                "pagerank",
                "ppr",
                "reachable",
                "reverse_closure",
                "search",
                "shortest_path",
                "time_window_expand",
                "topo_order",
                "triangle_count",
                "wcc",
                "weighted_shortest_path",
            ]
            .map(|f| ("function".into(), f.into())),
        )
        .collect();
    want.sort();
    assert_eq!(found, want);
}

/// QRY-06, PC-17: a whole-graph function's working storage is charged to the request even when
/// it returns one row. At the smallest memory budget that loads the graph and answers `degree`,
/// `pagerank` with cap 1 is refused by name.
#[test]
fn pagerank_with_cap_one_is_refused_when_its_working_storage_does_not_fit() {
    let scratch = Scratch::new("query", "pagerank-memory");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    let ops = (0..4000)
        .map(|i| kaban_core::Op::UpsertNode {
            id: kaban_core::NodeId::new(),
            node: kaban_core::NewNode {
                kind: "Fact".into(),
                text: format!("node {i}"),
                ..Default::default()
            },
        })
        .collect();
    kaban_core::IngestStore::apply_batch(
        &store,
        kaban_core::WriteBatch::new(kaban_core::WorkspaceId::default(), ops),
        &common::ctx(),
    )
    .unwrap();
    let mut degree = statement("SELECT degree FROM degree(?1, 'RELATES_TO', 'out')");
    degree.params = store
        .query(
            &statement("SELECT id FROM nodes LIMIT 1"),
            &QueryLimits::default(),
        )
        .unwrap()
        .rows
        .swap_remove(0);
    let with = |memory_bytes| QueryLimits {
        memory_bytes,
        ..Default::default()
    };
    // The least budget (to 1 KiB) under which the graph loads.
    let (mut short, mut enough) = (1_u64 << 10, 1_u64 << 30);
    while enough - short > 1 << 10 {
        let mid = short.midpoint(enough);
        if store.query(&degree, &with(mid)).is_ok() {
            enough = mid;
        } else {
            short = mid;
        }
    }
    let ranked = store.query(
        &statement("SELECT id FROM pagerank('RELATES_TO', 1)"),
        &with(enough),
    );
    assert!(
        matches!(
            ranked,
            Err(StoreError::QueryLimit {
                limit: "memory_bytes",
                ..
            })
        ),
        "{enough}: {ranked:?}"
    );
    assert_eq!(
        store
            .query(
                &statement("SELECT count(*) FROM pagerank('RELATES_TO', 1)"),
                &with(1 << 30)
            )
            .unwrap()
            .rows,
        vec![vec![SqlValue::Integer(1)]]
    );
}

/// A zero `k` and a zero row limit are refused by name, never answered as an empty result
/// that claims to be complete.
#[test]
fn a_zero_search_k_and_a_zero_row_limit_are_refused_by_name() {
    let scratch = Scratch::new("query", "zero-limits");
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    created(&store, "Fact", "a quiet harbor");
    let search = store.query(
        &statement("SELECT id FROM search('harbor', 0)"),
        &QueryLimits::default(),
    );
    assert!(
        matches!(search, Err(StoreError::QueryLimit { limit: "k", .. })),
        "{search:?}"
    );
    let none = QueryLimits {
        rows: 0,
        ..Default::default()
    };
    let rows = store.query(&statement("SELECT id FROM nodes"), &none);
    assert!(
        matches!(rows, Err(StoreError::QueryLimit { limit: "rows", .. })),
        "{rows:?}"
    );
}
