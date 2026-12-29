//! A commit imports as a `code@C` layer through `apply_batch` (spec 11 T16, COD-01): a chain
//! P (each commit over its parent) and a standalone `Q_k` (commit k alone) answer the same code
//! functions and `expand` at `code@C_k`, compared by stable key; removed keys are absent; a
//! re-import leaves the views as they were; another repository is refused.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use kaban_core::config::CatalogCfg;
use kaban_core::{
    Actor, CodeEdge, CodeKind, CodeLayerInput, CodeNode, CodeOccurrence, CodeRange, CodeRel,
    CommitSha, IngestStore, MemoryStore, NewNode, QueryLimits, SqlValue, Statement, ViewName,
    WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_index::admit_index;
use kaban_storage_engine::SqliteStore;

const REPO: &str = "repo-under-test";

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("kaban-code-layers-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
    fn open(&self) -> SqliteStore {
        SqliteStore::open(&self.0.join("kaban.db"), &self.0.join("keys")).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sha(i: u8) -> CommitSha {
    format!("{:040x}", u128::from(i) + 0xc0de).parse().unwrap()
}

fn range(line: u32) -> CodeRange {
    CodeRange {
        sl: line,
        sc: 0,
        el: line + 2,
        ec: 1,
    }
}

fn file(path: &str) -> CodeNode {
    node(path, CodeKind::File, path, None, None)
}

fn node(key: &str, kind: CodeKind, name: &str, file: Option<&str>, def: Option<u32>) -> CodeNode {
    CodeNode {
        key: key.into(),
        kind,
        name: name.into(),
        label: if kind == CodeKind::File {
            "File"
        } else {
            "Function"
        }
        .into(),
        path: file.map(Into::into),
        signature: None,
        doc: None,
        external: file.is_none() && kind == CodeKind::Symbol,
        file: file.map(Into::into),
        def: def.map(range),
        enclosing: def.map(|l| range(l + 1)),
        roles: u32::from(def.is_some()),
        occurrences: file
            .zip(def)
            .map(|(f, l)| CodeOccurrence {
                file: f.into(),
                range: range(l),
                roles: 1,
                enclosing: None,
            })
            .into_iter()
            .collect(),
        snippet: def.map(|l| format!("func {name}() // line {l}")),
        raw: None,
        language: None,
        is_test: false,
    }
}

fn edge(src: &str, rel: CodeRel, dst: &str) -> CodeEdge {
    CodeEdge {
        src: src.into(),
        rel,
        dst: dst.into(),
        weight: 1,
    }
}

/// Three scripted commits: `b` vanishes at 2 and returns at 3, `c` arrives at 2 and moves
/// file at 3, `a`'s definition line and references change, the external `fmt` stays.
fn commits() -> Vec<CodeLayerInput> {
    let sym = |k: &str, f: &str, l: u32| node(k, CodeKind::Symbol, k, Some(f), Some(l));
    let ext = node("fmt Println", CodeKind::Symbol, "Println", None, None);
    let local = |f: &str, l: u32| {
        node(
            &format!("{f}:{l}:0"),
            CodeKind::Local,
            "x",
            Some(f),
            Some(l),
        )
    };
    let one = (
        vec![
            file("a.go"),
            sym("a", "a.go", 1),
            sym("b", "a.go", 9),
            ext.clone(),
            local("a.go", 3),
        ],
        vec![
            edge("a", CodeRel::References, "b"),
            edge("a", CodeRel::References, "fmt Println"),
            edge("a.go", CodeRel::Contains, "a"),
            edge("a.go", CodeRel::Contains, "b"),
            edge("a", CodeRel::DefinedIn, "a.go"),
        ],
    );
    let two = (
        vec![
            file("a.go"),
            file("c.go"),
            sym("a", "a.go", 4),
            sym("c", "c.go", 1),
            ext.clone(),
        ],
        vec![
            edge("a", CodeRel::References, "c"),
            edge("a.go", CodeRel::Contains, "a"),
            edge("c.go", CodeRel::Contains, "c"),
            edge("a", CodeRel::DefinedIn, "a.go"),
        ],
    );
    let three = (
        vec![
            file("a.go"),
            sym("a", "a.go", 4),
            sym("b", "a.go", 9),
            // c moves file and loses its ranges, occurrences and snippet (facts cleared)
            node("c", CodeKind::Symbol, "c", Some("a.go"), None),
            ext,
        ],
        vec![
            edge("a", CodeRel::References, "b"),
            edge("a", CodeRel::References, "c"),
            edge("a.go", CodeRel::Contains, "a"),
            edge("a.go", CodeRel::Contains, "b"),
            edge("a.go", CodeRel::Contains, "c"),
            CodeEdge {
                weight: 3,
                ..edge("a", CodeRel::References, "fmt Println")
            },
        ],
    );
    [one, two, three]
        .into_iter()
        .zip(1_u8..)
        .map(|((nodes, edges), i)| CodeLayerInput {
            repo: REPO.into(),
            commit: sha(i),
            parent: (i > 1).then(|| sha(i - 1)),
            committed_at_ms: 1_700_000_000_000 + i64::from(i),
            nodes,
            edges,
            meta: vec![
                ("coverage:files".into(), format!("{i}")),
                ("policy_version".into(), "test".into()),
            ],
        })
        .collect()
}

fn import(store: &SqliteStore, input: CodeLayerInput) -> kaban_core::Result<()> {
    import_report(store, input).map(|_| ())
}

fn import_report(
    store: &SqliteStore,
    input: CodeLayerInput,
) -> kaban_core::Result<kaban_core::BatchReport> {
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(input);
    store.apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
}

fn every_key() -> BTreeSet<String> {
    commits()
        .into_iter()
        .flat_map(|c| c.nodes.into_iter().map(|n| n.key))
        .collect()
}

/// Stable key to public id, and back, of `store`'s code rows.
fn ids(store: &SqliteStore) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    ids_of(store, &every_key())
}

/// [`ids`] over `keys`.
fn ids_of(
    store: &SqliteStore,
    keys: &BTreeSet<String>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut to_id = BTreeMap::new();
    for key in keys.iter().cloned() {
        let rows = store
            .find_dup_key(WorkspaceId::default().as_str(), &key)
            .unwrap();
        assert!(rows.len() <= 1, "one row per stable key: {key}");
        if let Some(row) = rows.first() {
            to_id.insert(key, row.id.clone());
        }
    }
    let to_key = to_id.iter().map(|(k, v)| (v.clone(), k.clone())).collect();
    (to_id, to_key)
}

fn query(store: &SqliteStore, view: &ViewName, sql: &str, params: &[&str]) -> Vec<Vec<SqlValue>> {
    let statement = Statement {
        view: view.clone(),
        sql: sql.into(),
        params: params.iter().map(|p| SqlValue::Text((*p).into())).collect(),
    };
    store
        .query(&statement, &QueryLimits::default())
        .unwrap_or_else(|e| panic!("{sql} at {view}: {e}"))
        .rows
}

/// Every code rel, for the `expand` probes.
const RELS: &str = "code:REFERENCES,code:CONTAINS,code:DEFINED_IN,code:IMPLEMENTS,\
                    code:IMPLEMENTS_MEMBER,code:TESTED_BY,code:TYPE_OF";

/// What `store` answers at `code@C` (committed at `at`), every id read back as its stable key.
fn observe(store: &SqliteStore, commit: &CommitSha, at: i64) -> BTreeMap<String, String> {
    observe_at(store, commit, at, &every_key(), &["a.go", "c.go"])
}

/// [`observe`] for the rows of `keys` and the files at `paths`.
fn observe_at(
    store: &SqliteStore,
    commit: &CommitSha,
    at: i64,
    keys: &BTreeSet<String>,
    paths: &[&str],
) -> BTreeMap<String, String> {
    let view = ViewName::Code(commit.clone());
    let (to_id, to_key) = ids_of(store, keys);
    let keyed = |v: &SqlValue| match v {
        SqlValue::Text(id) => to_key.get(id).cloned().unwrap_or_else(|| format!("?{id}")),
        other => format!("{other:?}"),
    };
    let mut seen = BTreeMap::new();
    for (key, id) in &to_id {
        let row = query(store, &view, "SELECT * FROM code_node(?1)", &[id]);
        let cells: Vec<String> = row[0].iter().map(keyed).collect();
        seen.insert(format!("node {key}"), cells.join(" "));
        let expanded = query(
            store,
            &view,
            &format!("SELECT id, kind, from_id, rel FROM expand(?1, '{RELS}', 1, 1000)"),
            &[id],
        );
        let mut reached: Vec<String> = expanded.iter().map(|r| keyed(&r[0])).collect();
        reached.sort();
        let mut edges: Vec<String> = expanded
            .iter()
            .filter(|r| r[1] == SqlValue::Text("edge".into()))
            .map(|r| format!("{} {} {}", keyed(&r[2]), keyed(&r[3]), keyed(&r[0])))
            .collect();
        edges.sort();
        seen.insert(format!("edges {key}"), edges.join(";"));
        // a code edge is created at its view's commit time (Q4): a window holding it reaches
        // what expand does, one past it reaches no edge
        let window = |since: i64, until: i64| {
            let sql = format!(
                "SELECT id FROM time_window_expand(?1, '{RELS}', {since}, {until}, 1, 1000)"
            );
            let mut ids: Vec<String> = query(store, &view, &sql, &[id])
                .iter()
                .map(|r| keyed(&r[0]))
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(window(at - 1, at), reached, "window over {key} at {commit}");
        assert!(
            window(at + 1, at + 1000).iter().all(|k| k == key),
            "no edge of {key} after {commit}"
        );
        seen.insert(format!("expand {key}"), reached.join(","));
        let snippet = query(store, &view, "SELECT snippet FROM code_snippet(?1)", &[id]);
        seen.insert(format!("snippet {key}"), format!("{snippet:?}"));
        let occurrences: Vec<String> = query(
            store,
            &view,
            "SELECT file, start_line, start_col, end_line, end_col, roles, enclosing FROM code_occurrences(?1)",
            &[id],
        )
        .iter()
        .map(|r| r.iter().map(keyed).collect::<Vec<_>>().join(" "))
        .collect();
        seen.insert(format!("occurrences {key}"), occurrences.join(";"));
    }
    for &path in paths {
        let mut keys: Vec<String> = query(
            store,
            &view,
            "SELECT id FROM code_nodes_in_file(?1)",
            &[path],
        )
        .iter()
        .map(|r| keyed(&r[0]))
        .collect();
        keys.sort();
        seen.insert(format!("file {path}"), keys.join(","));
        for f in [
            "code_nodes_in_ranges(?1, 0, 100)",
            "code_nodes_enclosing(?1, 0, 100)",
            "code_occurrences_in_file(?1)",
        ] {
            let mut rows: Vec<String> = query(store, &view, &format!("SELECT * FROM {f}"), &[path])
                .iter()
                .map(|r| r.iter().map(keyed).collect::<Vec<_>>().join(" "))
                .collect();
            rows.sort();
            seen.insert(format!("{f} {path}"), rows.join(";"));
        }
    }
    seen
}

#[test]
fn a_chained_code_view_answers_as_the_commit_imported_alone() {
    let chain = Scratch::new("chain");
    let p = chain.open();
    let commits = commits();
    for input in &commits {
        import(&p, input.clone()).unwrap();
    }
    // commit 3 clears c's occurrences and snippet (Q6): stored at 2, gone at 3
    let (to_id, _) = ids(&p);
    let facts = |i: u8| {
        let view = ViewName::Code(sha(i));
        let c = [to_id["c"].as_str()];
        (
            query(&p, &view, "SELECT snippet FROM code_snippet(?1)", &c).len(),
            query(&p, &view, "SELECT roles FROM code_occurrences(?1)", &c).len(),
        )
    };
    assert_eq!(facts(2), (1, 1), "c's snippet and occurrence at commit 2");
    assert_eq!(
        facts(3),
        (0, 0),
        "c's snippet and occurrences cleared at commit 3"
    );
    for input in &commits {
        let alone = Scratch::new(&format!("alone-{}", input.commit));
        let q = alone.open();
        import(
            &q,
            CodeLayerInput {
                parent: None,
                ..input.clone()
            },
        )
        .unwrap();
        let at = input.committed_at_ms;
        let (layered, standalone) = (
            observe(&p, &input.commit, at),
            observe(&q, &input.commit, at),
        );
        // the input itself is the oracle for presence: removed keys are absent
        let present: BTreeSet<&str> = input.nodes.iter().map(|n| n.key.as_str()).collect();
        for key in every_key() {
            let cells = layered
                .get(&format!("node {key}"))
                .cloned()
                .unwrap_or_default();
            assert_eq!(
                cells.starts_with("Integer(1)"),
                present.contains(key.as_str()),
                "presence of {key} at {}: {cells}",
                input.commit
            );
        }
        let common: BTreeMap<_, _> = layered
            .iter()
            .filter(|(k, _)| standalone.contains_key(*k))
            .collect();
        let alone_common: BTreeMap<_, _> = standalone
            .iter()
            .filter(|(k, _)| layered.contains_key(*k))
            .collect();
        assert_eq!(
            common, alone_common,
            "chain and standalone at {}",
            input.commit
        );
        // the view's meta is the producer's, as imported (Q4)
        let view = ViewName::Code(input.commit.clone());
        let rows = query(&p, &view, "SELECT meta FROM code_meta()", &[]);
        let [row] = rows.as_slice() else {
            panic!("one meta row at {}: {rows:?}", input.commit)
        };
        let SqlValue::Text(json) = &row[0] else {
            panic!("meta text at {}: {row:?}", input.commit)
        };
        let meta: serde_json::Value = serde_json::from_str(json).unwrap();
        for (k, v) in &input.meta {
            assert_eq!(meta[k], *v, "meta {k} at {}", input.commit);
        }
        // the meta is a value like a body: one larger than value_bytes is refused by that limit
        let small = QueryLimits {
            value_bytes: 8,
            ..QueryLimits::default()
        };
        let statement = Statement {
            view: view.clone(),
            sql: "SELECT meta FROM code_meta()".into(),
            params: Vec::new(),
        };
        let e = p.query(&statement, &small).unwrap_err();
        assert!(refusal(&e).contains("value_bytes"), "{}", refusal(&e));
    }
}

#[test]
fn a_reimport_keeps_every_view_and_another_repository_is_refused() {
    let chain = Scratch::new("reimport");
    let p = chain.open();
    let commits = commits();
    for input in &commits {
        import(&p, input.clone()).unwrap();
    }
    let before: Vec<_> = commits
        .iter()
        .map(|c| observe(&p, &c.commit, c.committed_at_ms))
        .collect();
    import(&p, commits[1].clone()).unwrap();
    let after: Vec<_> = commits
        .iter()
        .map(|c| observe(&p, &c.commit, c.committed_at_ms))
        .collect();
    assert_eq!(before, after, "re-importing a commit changes no view");
    let foreign = CodeLayerInput {
        repo: "another-repo".into(),
        commit: sha(9),
        parent: Some(sha(3)),
        ..commits[2].clone()
    };
    let refused = import(&p, foreign).unwrap_err();
    let refused = std::iter::successors(Some(&refused as &dyn std::error::Error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
    assert!(refused.contains("foreign_repository"), "{refused}");
}

/// Every code row's id, kind, text and props, by stable key.
fn rows(store: &SqliteStore) -> BTreeMap<String, (String, String, String, serde_json::Value)> {
    every_key()
        .into_iter()
        .filter_map(|key| {
            let rows = store
                .find_dup_key(WorkspaceId::default().as_str(), &key)
                .unwrap();
            rows.into_iter()
                .next()
                .map(|n| (key, (n.id, n.kind, n.text, n.props)))
        })
        .collect()
}

fn refusal(e: &kaban_core::StoreError) -> String {
    std::iter::successors(Some(e as &dyn std::error::Error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

#[test]
fn rows_keep_their_id_and_first_seen_and_a_replay_writes_no_row() {
    let chain = Scratch::new("rows");
    let p = chain.open();
    let commits = commits();
    let mut seen = Vec::new();
    for input in &commits {
        let report = import_report(&p, input.clone()).unwrap();
        // the code rows' changes are the batch's `changes` seq range
        assert!(report.outbox_first_seq.is_some() && report.outbox_last_seq.is_some());
        seen.push(rows(&p));
    }
    // a per-commit relation is never a row edge: code relations live in code views only
    let id = |k: &str| kaban_core::NodeId::parse(&seen[2][k].0).unwrap();
    let ctx = WriteCtx::new(WorkspaceId::default(), Actor::Agent);
    let e = p
        .link(
            &id("a"),
            &id("b"),
            CodeRel::References.stored(),
            None,
            None,
            &ctx,
        )
        .unwrap_err();
    assert!(refusal(&e).contains("per_commit_rel"), "{}", refusal(&e));
    let first_seen =
        |at: usize, key: &str| seen[at][key].3["first_seen"].as_str().unwrap().to_owned();
    // one id per stable key across commits, first-seen kept (Q5)
    for key in ["a", "a.go", "fmt Println"] {
        assert_eq!(seen[0][key].0, seen[2][key].0, "id of {key}");
        assert_eq!(
            first_seen(2, key),
            sha(1).to_string(),
            "first_seen of {key}"
        );
    }
    assert_eq!(first_seen(1, "c"), sha(2).to_string());
    assert_eq!(
        seen[0]["b"].0, seen[2]["b"].0,
        "a returning key keeps its id"
    );
    assert_eq!(first_seen(2, "b"), sha(1).to_string());
    assert_eq!(seen[2]["c"].3["path"], "a.go", "c moved at commit 3");
    // replaying commit 2 (c in c.go) leaves every row as commit 3 left it (F1)
    import(&p, commits[1].clone()).unwrap();
    assert_eq!(rows(&p), seen[2], "a replay of a live commit writes no row");
}

#[test]
fn a_self_parent_and_a_dangling_endpoint_are_refused_and_leave_nothing() {
    let s = Scratch::new("refused");
    let p = s.open();
    let mut own = commits()[0].clone();
    own.parent = Some(own.commit.clone());
    let e = import(&p, own).unwrap_err();
    assert!(refusal(&e).contains("self_parent"), "{}", refusal(&e));
    let mut dangling = commits()[0].clone();
    dangling
        .edges
        .push(edge("a", CodeRel::References, "nowhere"));
    let e = import(&p, dangling.clone()).unwrap_err();
    assert!(
        refusal(&e).contains("unresolved_endpoint"),
        "{}",
        refusal(&e)
    );
    // the refused import rolled back whole: no row, no view, no repository binding
    assert!(rows(&p).is_empty(), "no code row survives a refused import");
    let statement = Statement {
        view: ViewName::Code(dangling.commit.clone()),
        sql: "SELECT 1".into(),
        params: Vec::new(),
    };
    let e = p.query(&statement, &QueryLimits::default()).unwrap_err();
    assert!(
        refusal(&e).contains("code view unavailable"),
        "no view: {}",
        refusal(&e)
    );
    let other = CodeLayerInput {
        repo: "another-repo".into(),
        ..commits()[0].clone()
    };
    import(&p, other).unwrap();
}

/// The view's meta at `code@<commit>`, as JSON.
fn meta(store: &SqliteStore, commit: &CommitSha) -> serde_json::Value {
    let rows = query(
        store,
        &ViewName::Code(commit.clone()),
        "SELECT meta FROM code_meta()",
        &[],
    );
    let [row] = rows.as_slice() else {
        panic!("one meta row at {commit}: {rows:?}")
    };
    let SqlValue::Text(json) = &row[0] else {
        panic!("meta text at {commit}: {row:?}")
    };
    serde_json::from_str(json).unwrap()
}

#[test]
fn the_import_report_lists_new_rekeyed_and_removed_keys_without_locals() {
    let s = Scratch::new("report");
    let p = s.open();
    let sym = |k: &str, name: &str, l: u32| node(k, CodeKind::Symbol, name, Some("a.go"), Some(l));
    let local = |l: u32| {
        node(
            &format!("a.go:{l}:0"),
            CodeKind::Local,
            "x",
            Some("a.go"),
            Some(l),
        )
    };
    let input = |i: u8, nodes: Vec<CodeNode>| CodeLayerInput {
        repo: REPO.into(),
        commit: sha(i),
        parent: (i > 1).then(|| sha(i - 1)),
        committed_at_ms: 1_700_000_000_000 + i64::from(i),
        nodes,
        edges: Vec::new(),
        meta: vec![("policy_version".into(), "test".into())],
    };
    let one = vec![
        file("a.go"),
        file("b.go"),
        sym("old f", "f", 1),
        sym("h", "h", 5),
        sym("d one", "d", 7),
        local(2),
    ];
    // f moves (a new key of the same kind, name and label), g and c.go are new; `d one` and
    // its two successors share a name and label (ambiguous: no pair); h, b.go and the local go
    let two = vec![
        file("a.go"),
        file("c.go"),
        sym("new f", "f", 1),
        sym("g", "g", 9),
        sym("d two", "d", 7),
        sym("d three", "d", 8),
        local(3),
    ];
    import(&p, input(1, one)).unwrap();
    import(&p, input(2, two)).unwrap();
    let base = meta(&p, &sha(1));
    assert_eq!(
        base["import:new"], "5",
        "a base reports its keys as new: {base}"
    );
    assert_eq!(base["import:rekeyed"], "0", "{base}");
    assert_eq!(
        base["import:new_keys"], r#"["a.go","b.go","old f","h","d one"]"#,
        "a base lists its new keys, locals excluded: {base}"
    );
    assert_eq!(base["import:rekeyed_keys"], "[]", "{base}");
    // the report's keys are reserved: a producer meta key under `import:` is refused
    let mut taken = input(3, vec![file("a.go")]);
    taken.meta.push(("import:new".into(), "9".into()));
    let e = import(&p, taken).unwrap_err();
    assert!(refusal(&e).contains("reserved"), "{}", refusal(&e));
    assert_eq!(
        base["policy_version"], "test",
        "the producer's meta is kept: {base}"
    );
    let layer = meta(&p, &sha(2));
    assert_eq!(layer["import:new"], "4", "{layer}");
    assert_eq!(
        layer["import:new_keys"], r#"["c.go","d two","d three","g"]"#,
        "files are new, never paired; an ambiguous group is new: {layer}"
    );
    assert_eq!(layer["import:rekeyed"], "1", "{layer}");
    assert_eq!(
        layer["import:rekeyed_keys"], r#"[["old f","new f"]]"#,
        "{layer}"
    );
    assert_eq!(
        layer["import:removed"], "3",
        "h, b.go and `d one`; locals are not counted: {layer}"
    );
    assert_eq!(layer["policy_version"], "test", "{layer}");
}

#[test]
fn hunk_ranges_resolve_to_defined_and_innermost_enclosing_nodes_and_file_occurrences() {
    let s = Scratch::new("ranges");
    let p = s.open();
    let span = |sl: u32, el: u32| CodeRange {
        sl,
        sc: 0,
        el,
        ec: 1,
    };
    let sym = |k: &str, def: u32, enc: (u32, u32)| CodeNode {
        enclosing: Some(span(enc.0, enc.1)),
        ..node(k, CodeKind::Symbol, k, Some("m.go"), Some(def))
    };
    let mut inner = sym("inner", 5, (5, 10));
    inner.occurrences.push(CodeOccurrence {
        file: "n.go".into(),
        range: range(12),
        roles: 0,
        enclosing: None,
    });
    let local = CodeNode {
        enclosing: Some(span(6, 7)),
        ..node("m.go:6:0", CodeKind::Local, "x", Some("m.go"), Some(6))
    };
    let nodes = vec![
        file("m.go"),
        file("n.go"),
        sym("outer", 0, (0, 20)),
        inner,
        sym("other", 30, (30, 40)),
        local,
    ];
    let keys: Vec<String> = nodes.iter().map(|n| n.key.clone()).collect();
    import(
        &p,
        CodeLayerInput {
            repo: REPO.into(),
            commit: sha(1),
            parent: None,
            committed_at_ms: 1_700_000_000_001,
            nodes,
            edges: Vec::new(),
            meta: Vec::new(),
        },
    )
    .unwrap();
    let to_key: BTreeMap<String, String> = keys
        .iter()
        .map(|k| {
            let rows = p.find_dup_key(WorkspaceId::default().as_str(), k).unwrap();
            (rows[0].id.clone(), k.clone())
        })
        .collect();
    let view = ViewName::Code(sha(1));
    let keyed = |sql: &str, args: &[&str]| -> Vec<String> {
        let mut out: Vec<String> = query(&p, &view, sql, args)
            .iter()
            .map(|r| match (&r[0], r.get(1)) {
                (SqlValue::Text(id), Some(SqlValue::Integer(line))) => {
                    format!("{} {line}", to_key[id])
                }
                (SqlValue::Text(id), _) => to_key[id].clone(),
                other => panic!("{sql}: {other:?}"),
            })
            .collect();
        out.sort();
        out
    };
    let in_ranges = |from: &str, to: &str| {
        let sql = format!("SELECT id FROM code_nodes_in_ranges('m.go', {from}, {to})");
        keyed(&sql, &[])
    };
    let enclosing = |from: &str, to: &str| {
        let sql = format!("SELECT id FROM code_nodes_enclosing('m.go', {from}, {to})");
        keyed(&sql, &[])
    };
    // definition ranges touching the inclusive lines, locals included
    assert_eq!(in_ranges("5", "5"), ["inner"]);
    assert_eq!(in_ranges("6", "6"), ["inner", "m.go:6:0"]);
    assert_eq!(
        in_ranges("7", "5"),
        Vec::<String>::new(),
        "an inverted range"
    );
    // the innermost enclosing symbols (GIT-04): a nested overlap drops its parent, no local
    assert_eq!(enclosing("6", "6"), ["inner"]);
    assert_eq!(enclosing("0", "1"), ["outer"]);
    assert_eq!(enclosing("8", "32"), ["inner", "other"]);
    assert_eq!(enclosing("50", "60"), Vec::<String>::new());
    let occurrences = |path: &str| {
        keyed(
            "SELECT id, start_line FROM code_occurrences_in_file(?1)",
            &[path],
        )
    };
    assert_eq!(
        occurrences("m.go"),
        ["inner 5", "m.go:6:0 6", "other 30", "outer 0"]
    );
    assert_eq!(occurrences("n.go"), ["inner 12"]);
    assert_eq!(occurrences("none.go"), Vec::<String>::new());
}

#[test]
fn view_keys_sit_outside_value_bytes_a_shared_file_key_finds_the_viewed_row_and_reversed_windows_refuse()
 {
    let s = Scratch::new("limits");
    let p = s.open();
    let commits = commits();
    import(&p, commits[0].clone()).unwrap();
    // a second file row of the same path, in no view: the next import keeps the parent's row
    // (a lookup must answer with the row the view holds)
    let write = WriteCtx::new(WorkspaceId::default(), Actor::Agent);
    p.remember(
        NewNode {
            kind: CodeKind::File.stored().into(),
            text: "a.go".into(),
            workspace_id: Some(WorkspaceId::default().as_str().into()),
            dup_key: Some("a.go".into()),
            ..Default::default()
        },
        &[],
        &write,
    )
    .unwrap();
    import(&p, commits[1].clone()).unwrap();
    let view = ViewName::Code(sha(2));
    let run = |sql: &str, params: &[&str], limits: &QueryLimits| {
        let statement = Statement {
            view: view.clone(),
            sql: sql.into(),
            params: params.iter().map(|p| SqlValue::Text((*p).into())).collect(),
        };
        p.query(&statement, limits).map(|r| r.rows)
    };
    let a = p
        .find_dup_key(WorkspaceId::default().as_str(), "a")
        .unwrap()[0]
        .id
        .clone();
    let at = commits[1].committed_at_ms;
    let probes = [
        ("SELECT id FROM code_nodes_in_file(?1)".to_owned(), "a.go"),
        (
            format!(
                "SELECT id FROM time_window_expand(?1, 'code:REFERENCES,code:CONTAINS', {}, {at}, 1, 100)",
                at - 1
            ),
            a.as_str(),
        ),
    ];
    for (sql, arg) in &probes {
        let rows = run(sql, &[arg], &QueryLimits::default()).unwrap();
        assert!(!rows.is_empty(), "{sql} answers at code@2");
        // the longest value returned bounds value_bytes; the view's own keys are longer
        let longest = rows
            .iter()
            .flatten()
            .map(|v| match v {
                SqlValue::Text(t) => t.len(),
                _ => 8,
            })
            .max()
            .unwrap();
        let small = QueryLimits {
            value_bytes: u32::try_from(longest).unwrap(),
            ..QueryLimits::default()
        };
        assert_eq!(
            run(sql, &[arg], &small).unwrap(),
            rows,
            "{sql} under value_bytes {longest}"
        );
    }
    // reversed bounds refuse even where both would saturate past the commit time
    let reversed = "SELECT id FROM time_window_expand(?1, 'code:REFERENCES', \
                    -9223372036854775807, -9223372036854775807 - 1, 1, 100)";
    let e = run(reversed, &[&a], &QueryLimits::default()).unwrap_err();
    assert!(refusal(&e).contains("window"), "{}", refusal(&e));
}

#[test]
fn a_negative_line_is_refused_by_both_range_functions() {
    let s = Scratch::new("negative");
    let p = s.open();
    import(&p, commits()[0].clone()).unwrap();
    let view = ViewName::Code(sha(1));
    for f in ["code_nodes_in_ranges", "code_nodes_enclosing"] {
        for (from, to, arg) in [(-1, 0, "start_line"), (0, -1, "end_line")] {
            let statement = Statement {
                view: view.clone(),
                sql: format!("SELECT id FROM {f}('a.go', {from}, {to})"),
                params: Vec::new(),
            };
            let e = p.query(&statement, &QueryLimits::default()).unwrap_err();
            assert!(
                refusal(&e).contains(arg),
                "{f}({from}, {to}): {}",
                refusal(&e)
            );
        }
    }
}

/// A file's language, a symbol's and a local's raw SCIP symbol and an item's test flag are
/// facts of the view (amendment 1): after a child changes all of them, the parent's view still
/// answers its own, by `code_node` and the file functions; a file's row carries its basename.
#[test]
fn an_older_view_keeps_its_raw_symbol_language_and_test_flag_after_a_newer_import() {
    let s = Scratch::new("historical");
    let p = s.open();
    let at = |i: u8, raw: &str, local: &str, language: &str, is_test: bool| {
        let dir_file = CodeNode {
            name: "a.go".into(),
            language: Some(language.into()),
            ..file("src/a.go")
        };
        let sym = CodeNode {
            raw: Some(raw.into()),
            is_test,
            ..node("a", CodeKind::Symbol, "a", Some("src/a.go"), Some(1))
        };
        let x = CodeNode {
            raw: Some(local.into()),
            ..node(
                "src/a.go:3:0",
                CodeKind::Local,
                "x",
                Some("src/a.go"),
                Some(3),
            )
        };
        CodeLayerInput {
            repo: REPO.into(),
            commit: sha(i),
            parent: (i > 1).then(|| sha(i - 1)),
            committed_at_ms: 1_700_000_000_000 + i64::from(i),
            nodes: vec![dir_file, sym, x],
            edges: Vec::new(),
            meta: Vec::new(),
        }
    };
    import(
        &p,
        at(1, "scip-go gomod m v1 `m`/a().", "local 0", "go", false),
    )
    .unwrap();
    import(
        &p,
        at(2, "scip-go gomod m v2 `m`/a().", "local 7", "Go", true),
    )
    .unwrap();
    let id = |key: &str| {
        p.find_dup_key(WorkspaceId::default().as_str(), key)
            .unwrap()[0]
            .id
            .clone()
    };
    let file_row = &p
        .find_dup_key(WorkspaceId::default().as_str(), "src/a.go")
        .unwrap()[0];
    assert_eq!(file_row.props["name"], "a.go", "a file row's basename");
    assert_eq!(
        query(
            &p,
            &ViewName::Code(sha(2)),
            "SELECT key FROM \"code:CodeFile\" WHERE name = ?1",
            &["a.go"],
        ),
        [vec![SqlValue::Text("src/a.go".into())]],
        "a file found by its basename"
    );
    let facts = |i: u8, key: &str| {
        let view = ViewName::Code(sha(i));
        query(
            &p,
            &view,
            "SELECT raw, language, is_test FROM code_node(?1)",
            &[&id(key)],
        )
    };
    let text = |t: &str| SqlValue::Text(t.into());
    for (i, raw, local, language, is_test) in
        [(1, "v1", "local 0", "go", 0), (2, "v2", "local 7", "Go", 1)]
    {
        let raw = format!("scip-go gomod m {raw} `m`/a().");
        assert_eq!(
            facts(i, "a"),
            [vec![text(&raw), SqlValue::Null, SqlValue::Integer(is_test)]],
            "symbol at {i}"
        );
        assert_eq!(
            facts(i, "src/a.go:3:0"),
            [vec![text(local), SqlValue::Null, SqlValue::Integer(0)]],
            "local at {i}"
        );
        assert_eq!(
            facts(i, "src/a.go"),
            [vec![SqlValue::Null, text(language), SqlValue::Integer(0)]],
            "file at {i}"
        );
        let in_file = query(
            &p,
            &ViewName::Code(sha(i)),
            "SELECT raw FROM code_nodes_in_file('src/a.go') ORDER BY raw",
            &[],
        );
        assert_eq!(
            in_file,
            [vec![text(local)], vec![text(&raw)]],
            "file at {i}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// the go-drivers chain (`tests/fixtures/chain`, produced once by its `mkchain.sh`)

/// The bytes of `tests/fixtures/chain/<rel>`.
fn chain_bytes(rel: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/chain")
        .join(rel);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The six chain commits as layer inputs, each over its parent: rows from both runs under the
/// goldens' policy, C2's runs being the go-drivers index the goldens are published from. Commit
/// times are an hour apart (not under test). The snippet is a stand-in, the symbol's signature:
/// no git history is committed for a blob read to slice.
fn chain() -> Vec<CodeLayerInput> {
    let commits: Vec<CommitSha> = String::from_utf8(chain_bytes("COMMITS"))
        .unwrap()
        .lines()
        .map(|l| l.split_once(' ').unwrap().1.parse().unwrap())
        .collect();
    assert_eq!(commits[1].as_str(), common::GO_DRIVERS_COMMIT);
    let policy = common::canary_policy();
    let runs = |k: usize| {
        if k == 2 {
            (
                common::fixture_bytes("go-drivers/index.scip"),
                common::fixture_bytes("go-drivers/index-notest.scip"),
            )
        } else {
            (
                chain_bytes(&format!("C{k}/index.scip")),
                chain_bytes(&format!("C{k}/index-notest.scip")),
            )
        }
    };
    let mut at = 1_761_466_562_000;
    let mut inputs = Vec::new();
    for (i, commit) in commits.iter().enumerate() {
        let (a, b) = runs(i + 1);
        let (a, b) = (common::gated(&a, &policy), common::gated(&b, &policy));
        let rows = common::rows(&admit_index(&a), Some(&admit_index(&b)), &policy);
        let parent = i.checked_sub(1).map(|p| &commits[p]);
        let meta = vec![("policy_version".into(), "test".into())];
        let mut input = rows.code_layer(REPO, commit, parent, at, meta);
        for n in &mut input.nodes {
            if n.kind == CodeKind::Symbol && n.def.is_some() {
                n.snippet.clone_from(&n.signature);
            }
        }
        inputs.push(input);
        at += 3_600_000;
    }
    inputs
}

/// Every stable key of `inputs`, and every file path.
fn chain_keys(inputs: &[CodeLayerInput]) -> (BTreeSet<String>, Vec<String>) {
    let nodes = || inputs.iter().flat_map(|c| &c.nodes);
    let keys = nodes().map(|n| n.key.clone()).collect();
    let files: BTreeSet<String> = nodes()
        .filter(|n| n.kind == CodeKind::File)
        .map(|n| n.key.clone())
        .collect();
    (keys, files.into_iter().collect())
}

fn observe_chain(
    store: &SqliteStore,
    input: &CodeLayerInput,
    keys: &BTreeSet<String>,
    files: &[String],
) -> BTreeMap<String, String> {
    let paths: Vec<&str> = files.iter().map(String::as_str).collect();
    observe_at(store, &input.commit, input.committed_at_ms, keys, &paths)
}

#[test]
fn the_go_drivers_chain_answers_as_each_commit_imported_alone() {
    let commits = chain();
    let (keys, files) = chain_keys(&commits);
    let chain_dir = Scratch::new("go-chain");
    let p = chain_dir.open();
    for input in &commits {
        import(&p, input.clone()).unwrap();
    }
    for input in &commits {
        let alone = Scratch::new(&format!("go-alone-{}", input.commit));
        let q = alone.open();
        import(
            &q,
            CodeLayerInput {
                parent: None,
                ..input.clone()
            },
        )
        .unwrap();
        let layered = observe_chain(&p, input, &keys, &files);
        let standalone = observe_chain(&q, input, &keys, &files);
        // the input is the oracle for presence: removed keys are absent
        let present: BTreeSet<&str> = input.nodes.iter().map(|n| n.key.as_str()).collect();
        for key in &keys {
            let cells = layered[&format!("node {key}")].as_str();
            assert_eq!(
                cells.starts_with("Integer(1)"),
                present.contains(key.as_str()),
                "presence of {key} at {}: {cells}",
                input.commit
            );
            assert_eq!(
                standalone.contains_key(&format!("node {key}")),
                present.contains(key.as_str()),
                "{key} stored alone at {}",
                input.commit
            );
        }
        let common: BTreeMap<_, _> = layered
            .iter()
            .filter(|(k, _)| standalone.contains_key(*k))
            .collect();
        assert_eq!(
            common.len(),
            standalone.len(),
            "every standalone answer has a chained one at {}",
            input.commit
        );
        let alone_common: BTreeMap<_, _> = standalone.iter().collect();
        assert_eq!(
            common, alone_common,
            "chain and standalone at {}",
            input.commit
        );
    }
}

#[test]
fn the_go_drivers_chain_folded_at_every_depth_answers_as_merged() {
    let commits = chain();
    let (keys, files) = chain_keys(&commits);
    let chain_dir = Scratch::new("go-merged");
    let p = chain_dir.open();
    for input in &commits {
        import(&p, input.clone()).unwrap();
    }
    // the view of commit k holds k - 1 layers: past `fold_depth` of them, compaction folds it
    let merged: Vec<_> = commits
        .iter()
        .map(|input| observe_chain(&p, input, &keys, &files))
        .collect();
    for depth in 1..=5 {
        let dir = Scratch::new(&format!("go-fold-{depth}"));
        let f = dir
            .open()
            .with_catalog_config(CatalogCfg {
                fold_depth: depth,
                fold_delta_ratio: 1000.0,
                view_retention: 100,
                ..CatalogCfg::default()
            })
            .unwrap();
        for input in &commits {
            import(&f, input.clone()).unwrap();
        }
        let report = f.compact().unwrap();
        assert!(!report.published.is_empty(), "a fold at depth {depth}");
        let folded = usize::try_from(depth).unwrap();
        for (input, merged) in commits.iter().zip(&merged).skip(folded) {
            assert_eq!(
                &observe_chain(&f, input, &keys, &files),
                merged,
                "folded at depth {depth} and merged at {}",
                input.commit
            );
        }
    }
}

/// A cell as the goldens print it.
fn cell(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => "NULL".into(),
        SqlValue::Integer(n) => n.to_string(),
        SqlValue::Text(t) => t.clone(),
        other => format!("{other:?}"),
    }
}

/// `expected` and `observed` hold the same lines.
fn same(what: &str, expected: &BTreeSet<String>, observed: &BTreeSet<String>) {
    let missing: Vec<_> = expected.difference(observed).collect();
    let extra: Vec<_> = observed.difference(expected).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{what}: missing {missing:#?}\nextra {extra:#?}"
    );
}

#[test]
fn the_go_drivers_commit_imported_alone_answers_its_goldens() {
    let commits = chain();
    let input = CodeLayerInput {
        parent: None,
        ..commits[1].clone()
    };
    let dir = Scratch::new("go-golden");
    let q = dir.open();
    import(&q, input.clone()).unwrap();
    let golden = |name: &str| {
        let path = common::fixtures_dir().join(format!("go-drivers/goldens/{name}.txt"));
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| l.split('\t').map(str::to_owned).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    let paths: BTreeMap<String, String> = golden("files")
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect();
    // a golden row's stable key: a symbol's normalised key, a file's path, a local's position
    let mut key_of = BTreeMap::from([("NULL".to_owned(), "NULL".to_owned())]);
    let mut symbols = BTreeSet::new();
    for r in golden("symbols") {
        let file = paths.get(&r[6]).cloned().unwrap_or_else(|| "NULL".into());
        let key = match r[1].as_str() {
            "file" => file.clone(),
            "local" => format!("{file}:{}:{}", r[7], r[8]),
            _ if r[3] == "NULL" => r[2].clone(),
            _ => r[3].clone(),
        };
        let file = if r[1] == "file" { "NULL".into() } else { file };
        // a Symbol exposes its name, label and external flag; a file or a local its name
        let (label, external) = if r[1] == "symbol" {
            (r[4].as_str(), r[15].as_str())
        } else {
            ("NULL", "NULL")
        };
        symbols.insert(format!(
            "{key}\t{file}\t{}\t{}\t{}\t{}\t{label}\t{external}",
            r[7..15].join("\t"),
            r[16],
            r[1],
            r[5]
        ));
        key_of.insert(r[2].clone(), key);
    }
    let edges: BTreeSet<String> = golden("edges")
        .into_iter()
        .map(|r| format!("{}\tcode:{}\t{}", key_of[&r[0]], r[1], key_of[&r[2]]))
        .collect();
    let mut occurrences: Vec<String> = golden("occurrences")
        .into_iter()
        .map(|r| {
            let at = r[..5].join("\t");
            format!("{at}\t{}\t{}\t{}", key_of[&r[5]], r[6], key_of[&r[7]])
        })
        .collect();
    occurrences.sort();
    let keys: BTreeSet<String> = input.nodes.iter().map(|n| n.key.clone()).collect();
    let (to_id, to_key) = ids_of(&q, &keys);
    let key = |v: &SqlValue| match v {
        SqlValue::Text(id) => to_key.get(id).cloned().unwrap_or_else(|| id.clone()),
        other => cell(other),
    };
    let view = ViewName::Code(input.commit.clone());
    // the key's row in its code class: kind, then the class's exposed columns
    let exposed = |k: &str| {
        let classes = [
            (
                "symbol",
                "SELECT name, label, external FROM \"code:Symbol\" WHERE key = ?1",
            ),
            ("file", "SELECT name FROM \"code:CodeFile\" WHERE key = ?1"),
            (
                "local",
                "SELECT name FROM \"code:CodeLocal\" WHERE key = ?1",
            ),
        ];
        let found: Vec<String> = classes
            .iter()
            .flat_map(|&(kind, sql)| {
                query(&q, &view, sql, &[k]).into_iter().map(move |r| {
                    let mut cells: Vec<String> = r.iter().map(cell).collect();
                    cells.resize(3, "NULL".into());
                    format!("{kind}\t{}", cells.join("\t"))
                })
            })
            .collect();
        assert_eq!(found.len(), 1, "one code row for {k}: {found:?}");
        found[0].clone()
    };
    let (mut seen_symbols, mut seen_edges, mut seen_occurrences) =
        (BTreeSet::new(), BTreeSet::new(), Vec::new());
    for (k, id) in &to_id {
        let row = &query(&q, &view, "SELECT * FROM code_node(?1)", &[id])[0];
        let facts: Vec<String> = row[1..10].iter().map(key).collect();
        seen_symbols.insert(format!(
            "{k}\t{}\t{}\t{}",
            facts.join("\t"),
            cell(&row[13]),
            exposed(k)
        ));
        for r in query(
            &q,
            &view,
            &format!("SELECT kind, from_id, rel, id FROM expand(?1, '{RELS}', 1, 1000)"),
            &[id],
        ) {
            if r[0] == SqlValue::Text("edge".into()) && key(&r[1]) == *k {
                seen_edges.insert(format!("{k}\t{}\t{}", cell(&r[2]), key(&r[3])));
            }
        }
        for r in query(&q, &view, "SELECT * FROM code_occurrences(?1)", &[id]) {
            let at: Vec<String> = r[..5].iter().map(key).collect();
            let line = format!("{}\t{k}\t{}\t{}", at.join("\t"), cell(&r[5]), key(&r[6]));
            seen_occurrences.push(line);
        }
    }
    same("symbols", &symbols, &seen_symbols);
    same("edges", &edges, &seen_edges);
    // occurrences with their multiplicity: a duplicated row is a defect
    seen_occurrences.sort();
    assert_eq!(seen_occurrences, occurrences, "occurrences");
}

#[test]
fn the_import_report_names_a_renamed_file_new_and_a_renamed_symbol_rekeyed() {
    let commits = chain();
    let dir = Scratch::new("go-report");
    let p = dir.open();
    for input in &commits[..3] {
        import(&p, input.clone()).unwrap();
    }
    let sym =
        |d: &str| format!("scip-go gomod example.com/drivers . `example.com/drivers/drivers`/{d}");
    let json = |v: serde_json::Value| v.to_string();
    // C2 renames drivers/mem.go: a file is never paired, its symbols keep their keys
    let two = meta(&p, &commits[1].commit);
    assert_eq!(
        two["import:new_keys"],
        json(serde_json::json!(["drivers/memory.go"])),
        "{two}"
    );
    assert_eq!(two["import:rekeyed_keys"], "[]", "{two}");
    // C3 renames MemDriver to MemoryDriver: its methods pair, the type (another name) is new
    let three = meta(&p, &commits[2].commit);
    assert_eq!(
        three["import:new_keys"],
        json(serde_json::json!([sym("MemoryDriver#")])),
        "{three}"
    );
    assert_eq!(
        three["import:rekeyed_keys"],
        json(serde_json::json!([
            [sym("MemDriver#Close()."), sym("MemoryDriver#Close().")],
            [sym("MemDriver#Open()."), sym("MemoryDriver#Open().")],
        ])),
        "{three}"
    );
}

/// What `store` answers at `main`: the recall hits of "zebra" and what `expand` reaches from `a`.
fn observe_main(store: &SqliteStore, a: &str) -> (Vec<String>, Vec<String>) {
    let mut hits: Vec<String> = store
        .recall(&kaban_core::RecallQuery {
            query: "zebra".into(),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|h| h.node.id)
        .collect();
    hits.sort();
    let mut reached: Vec<String> = query(
        store,
        &ViewName::Main,
        "SELECT id, kind, from_id, rel FROM expand(?1, 'RELATES_TO', 1, 10)",
        &[a],
    )
    .iter()
    .map(|r| format!("{r:?}"))
    .collect();
    reached.sort();
    (hits, reached)
}

#[test]
fn a_lost_container_keeps_main_lists_every_code_view_and_a_reimport_restores_them() {
    let commits = chain();
    let (keys, files) = chain_keys(&commits);
    let dir = Scratch::new("go-rebuild");
    let p = dir.open();
    let write = WriteCtx::new(WorkspaceId::default(), Actor::Agent);
    let fact = |text: &str| {
        let outcome = p
            .remember(
                NewNode {
                    kind: "Fact".into(),
                    text: text.into(),
                    ..Default::default()
                },
                &[],
                &write,
            )
            .unwrap();
        let kaban_core::RememberOutcome::Created(node) = outcome else {
            panic!("{text} is new")
        };
        node.id
    };
    let (a, b) = (fact("zebra alpha"), fact("zebra beta"));
    let nid = |id: &str| kaban_core::NodeId::parse(id).unwrap();
    p.link(&nid(&a), &nid(&b), "RELATES_TO", None, None, &write)
        .unwrap();
    for input in &commits {
        import(&p, input.clone()).unwrap();
    }
    let main = observe_main(&p, &a);
    let code: Vec<_> = commits
        .iter()
        .map(|input| observe_chain(&p, input, &keys, &files))
        .collect();
    drop(p);
    std::fs::remove_file(dir.0.join("kaban.kbx")).unwrap();
    let p = dir.open();
    assert_eq!(observe_main(&p, &a), main, "main after the rebuild");
    let views: Vec<String> = commits
        .iter()
        .map(|c| ViewName::Code(c.commit.clone()).to_string())
        .collect();
    let mut sorted = views.clone();
    sorted.sort();
    assert_eq!(p.verify_catalog().unwrap().needs_reimport, sorted);
    let rows = rusqlite::Connection::open(dir.0.join("kaban.db")).unwrap();
    for view in &views {
        let left: i64 = rows
            .query_row(
                "SELECT count(*) FROM cat_meta WHERE key IN (?1, ?2, ?3)",
                [
                    format!("code_meta:{view}"),
                    format!("code_view:{view}"),
                    format!("code_facts:{view}"),
                ],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "no meta of the dropped {view}");
    }
    drop(rows);
    for input in &commits {
        import(&p, input.clone()).unwrap();
    }
    assert_eq!(
        p.verify_catalog().unwrap().needs_reimport,
        Vec::<String>::new()
    );
    for (input, before) in commits.iter().zip(&code) {
        assert_eq!(
            &observe_chain(&p, input, &keys, &files),
            before,
            "re-imported {}",
            input.commit
        );
    }
}
