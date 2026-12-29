//! Goldens, the §8.2 expectations through the reader at an imported code view, and the writer
//! half of the canary sweep (stage1-spec §8.2, §8.3 step 7, G1-F1 verify; stage1-plan CG3.4,
//! `focused-postcheck` with the golden review rule: the goldens were written from the first run
//! by `regen_goldens` and reviewed against §8.2 in the GM3 report; a mismatch with §8.2 is a
//! spec correction request, never a golden edit).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use kaban_codegraph::{CodeGraphReader, Depth, EdgeType, Limits, NodeRow, SqliteCodeReader};
use kaban_core::{
    Actor, CodeKind, CodeLayerInput, CodeNode, CodeRange, CommitSha, IngestStore, ViewName,
    WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_index::admit_index;
use kaban_index::writer::Rows;
use kaban_storage_engine::SqliteStore;

const GO: &str = "scip:scip-go gomod example.com/drivers 730da842221a844e8c2c82891dda9094f6428858 `example.com/drivers/drivers`/";
const GO_SQLITE: &str = "scip:scip-go gomod example.com/drivers 730da842221a844e8c2c82891dda9094f6428858 `example.com/drivers/sqlite`/";
const TS: &str = "scip:scip-typescript npm @example/drivers 1.0.0 src/";

/// The derived go-drivers rows (run A + run B) under the canary policy.
fn publish_go() -> Rows {
    let a = common::fixture_bytes("go-drivers/index.scip");
    let b = common::fixture_bytes("go-drivers/index-notest.scip");
    common::derive(&a, Some(&b), &common::canary_policy())
}

fn publish_ts() -> Rows {
    let a = common::fixture_bytes("ts-drivers/index.scip");
    common::derive(&a, None, &common::canary_policy())
}

fn commit_of(fixture: &str) -> String {
    if fixture == "go-drivers" {
        common::GO_DRIVERS_COMMIT.to_owned()
    } else {
        common::commit(0xab)
    }
}

// ---------------------------------------------------------------------------------------------
// sorted row dumps

/// One dumped cell: `NULL` when absent, text with tabs and newlines flattened.
fn cell(v: Option<impl ToString>) -> String {
    v.map_or_else(
        || "NULL".to_owned(),
        |v| v.to_string().replace(['\t', '\n'], " "),
    )
}

/// `(name, text)` dumps of every row table in the §4.1 order, one row per line, tab separated,
/// in the committed golden format (booleans as `0`/`1`, absent values as `NULL`).
fn dumps(rows: &Rows, commit: &str) -> Vec<(&'static str, String)> {
    let ref_of = |id| -> &str {
        let s = rows.symbols().iter().find(|s| s.id == id).unwrap();
        s.r#ref.as_str()
    };
    let path_of = |id| -> &str {
        let f = rows.files().iter().find(|f| f.id == id).unwrap();
        f.path.as_str()
    };
    let bit = |b: bool| u8::from(b).to_string();
    let lines = |cells: Vec<Vec<String>>| -> String {
        let mut out = String::new();
        for c in cells {
            let _ = writeln!(out, "{}", c.join("\t"));
        }
        out
    };
    let files = rows
        .files()
        .iter()
        .map(|f| {
            vec![
                f.id.0.to_string(),
                cell(Some(&f.path)),
                cell(Some(&f.language)),
                bit(f.is_test),
                f.lines.to_string(),
            ]
        })
        .collect();
    let range = |r: Option<kaban_codegraph::Range>| {
        [
            cell(r.map(|r| r.sl)),
            cell(r.map(|r| r.sc)),
            cell(r.map(|r| r.el)),
            cell(r.map(|r| r.ec)),
        ]
    };
    let symbols = rows
        .symbols()
        .iter()
        .map(|s| {
            let mut c = vec![
                s.id.0.to_string(),
                s.kind.as_str().to_owned(),
                cell(Some(&s.r#ref)),
                cell(s.key.as_ref()),
                cell(Some(&s.label)),
                cell(Some(&s.name)),
                cell(s.file_id.map(|f| f.0)),
            ];
            c.extend(range(s.def));
            c.extend(range(s.enc));
            c.extend([
                bit(s.external),
                bit(s.is_test),
                cell(Some(&s.ident_terms)),
                cell(s.signature.as_ref().map(|t| t.chars().count())),
                cell(s.doc.as_ref().map(|t| t.chars().count())),
            ]);
            c
        })
        .collect();
    let mut edges: Vec<_> = rows.edges().to_vec();
    edges.sort_by_key(|e| (e.src.0, e.r#type.as_str(), e.dst.0));
    let edges = edges
        .iter()
        .map(|e| {
            vec![
                cell(Some(ref_of(e.src))),
                e.r#type.as_str().to_owned(),
                cell(Some(ref_of(e.dst))),
                e.weight.to_string(),
            ]
        })
        .collect();
    let occurrences = rows
        .occurrences()
        .iter()
        .map(|o| {
            vec![
                cell(Some(path_of(o.file_id))),
                o.range.sl.to_string(),
                o.range.sc.to_string(),
                o.range.el.to_string(),
                o.range.ec.to_string(),
                cell(Some(ref_of(o.symbol_id))),
                o.roles.to_string(),
                cell(o.enclosing_id.map(ref_of)),
            ]
        })
        .collect();
    let meta = common::meta_map(rows, commit, &common::canary_policy())
        .into_iter()
        .map(|(k, v)| vec![cell(Some(k)), cell(Some(v))])
        .collect();
    vec![
        ("files", lines(files)),
        ("symbols", lines(symbols)),
        ("edges", lines(edges)),
        ("occurrences", lines(occurrences)),
        ("meta", lines(meta)),
    ]
}

fn goldens_dir(fixture: &str) -> PathBuf {
    common::fixtures_dir().join(fixture).join("goldens")
}

fn assert_goldens(fixture: &str, rows: &Rows) {
    for (name, text) in dumps(rows, &commit_of(fixture)) {
        let golden = goldens_dir(fixture).join(format!("{name}.txt"));
        let committed = std::fs::read(&golden).unwrap_or_else(|e| {
            panic!(
                "{} missing ({e}); run the ignored regen_goldens test",
                golden.display()
            )
        });
        assert!(
            committed == text.as_bytes(),
            "{} differs from the derived rows (a defect or a producer change; never edit the \
             golden by hand, see the GM3 report)\n--- committed\n{}\n--- observed\n{text}",
            golden.display(),
            String::from_utf8_lossy(&committed)
        );
    }
}

#[test]
fn writer_golden_symbols_go_drivers() {
    assert_goldens("go-drivers", &publish_go());
}

#[test]
fn writer_golden_symbols_ts_drivers() {
    assert_goldens("ts-drivers", &publish_ts());
}

/// Writes the goldens of both fixtures from a fresh derivation (committed; stage1-plan CG3.4).
/// Run on purpose only: `-- --ignored regen_goldens`; review the diff against §8.2.
#[test]
#[ignore = "regenerates committed golden bytes"]
fn regen_goldens() {
    for (fixture, derive) in [
        ("go-drivers", publish_go as fn() -> Rows),
        ("ts-drivers", publish_ts as fn() -> Rows),
    ] {
        let out = goldens_dir(fixture);
        std::fs::create_dir_all(&out).unwrap();
        for (name, text) in dumps(&derive(), &commit_of(fixture)) {
            std::fs::write(out.join(format!("{name}.txt")), text).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// §8.2 through the reader at an imported code view (spec 11 T17)

/// The reader at the code view of `input`, imported into a fresh project database in `s`.
fn reader_at(s: &common::Scratch, input: CodeLayerInput) -> SqliteCodeReader {
    let store = SqliteStore::open(&s.path().join("kaban.db"), &s.path().join("keys")).unwrap();
    let view = ViewName::Code(input.commit.clone());
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(input);
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
    SqliteCodeReader::at(Arc::new(store), view).unwrap()
}

/// The reader at `fixture`'s commit with `rows` imported as a base layer.
fn imported(s: &common::Scratch, rows: &Rows, fixture: &str) -> SqliteCodeReader {
    let commit = CommitSha::parse(&commit_of(fixture)).unwrap();
    let input = rows.code_layer("drivers", &commit, None, 1_700_000_000_000, Vec::new());
    reader_at(s, input)
}

/// The node whose ref is `r` at the reader's view.
fn node(reader: &SqliteCodeReader, r: &str) -> NodeRow {
    reader.node(r).unwrap().unwrap_or_else(|| panic!("{r}"))
}

fn refs(rows: &[NodeRow]) -> Vec<String> {
    rows.iter().map(|r| r.r#ref.clone()).collect()
}

/// The non-external sources of the `IMPLEMENTS_MEMBER` edges into the node whose ref is `r`
/// (one step of `neighbours_with` over that type).
fn implementing_members(reader: &SqliteCodeReader, r: &str) -> Vec<String> {
    let start = node(reader, r);
    let depth = Depth::new(1, &Limits::DEFAULT).unwrap();
    let graph = reader
        .neighbours_with(&start.id, depth, &[EdgeType::ImplementsMember], false)
        .unwrap();
    graph
        .edges
        .iter()
        .filter(|e| e.to == r && e.r#type == EdgeType::ImplementsMember)
        .filter(|e| graph.nodes.iter().any(|n| n.r#ref == e.from && !n.external))
        .map(|e| e.from.clone())
        .collect()
}

/// The producer rows labelled `label` and named `name` (the writer half, before an import).
fn by_label_name<'r>(
    rows: &'r Rows,
    label: &str,
    name: &str,
) -> Vec<&'r kaban_index::writer::SymbolRow> {
    rows.symbols()
        .iter()
        .filter(|s| s.label == label && s.name == name)
        .collect()
}

#[test]
fn go_drivers_expected_rows_of_section_8_2() {
    let s = common::Scratch::new();
    let reader = imported(&s, &publish_go(), "go-drivers");
    // code_implementers({label: Interface, name: DatabaseDriver}), include_external: false
    let ifaces = reader.by_label_name("Interface", "DatabaseDriver").unwrap();
    let [iface] = ifaces.as_slice() else {
        panic!("one Interface named DatabaseDriver: {ifaces:?}");
    };
    assert_eq!(
        refs(&reader.implementers(&iface.id, false).unwrap()),
        vec![
            format!("{GO}MemDriver#"),
            format!("{GO}PostgresDriver#"),
            format!("{GO}Wrapped#"),
            format!("{GO_SQLITE}Driver#"),
        ],
        "4 rows ordered by path then ref; HttpDriver absent"
    );
    // code_members(PostgresDriver#, labels: [Method]): Open(). and Close(). (2 rows)
    let pg = node(&reader, &format!("{GO}PostgresDriver#"));
    assert_eq!(
        refs(&reader.members(&pg.id, &["Method"]).unwrap()),
        vec![
            format!("{GO}PostgresDriver#Close()."),
            format!("{GO}PostgresDriver#Open().")
        ]
    );
    // code_members(Wrapped#): one row, the embedded field DatabaseDriver with label Field
    let wrapped = node(&reader, &format!("{GO}Wrapped#"));
    let members = reader.members(&wrapped.id, &[]).unwrap();
    assert_eq!(members.len(), 1, "{members:?}");
    assert_eq!(members[0].label, "Field");
    assert_eq!(members[0].name, "DatabaseDriver");
    // IMPLEMENTS_MEMBER: Open and Close of PostgresDriver, MemDriver, sqlite.Driver towards the
    // DatabaseDriver members (6 edges); 0 for Wrapped
    let mut member_edges = BTreeSet::new();
    for m in ["Open", "Close"] {
        let spec = format!("{GO}DatabaseDriver#{m}.");
        member_edges.extend(implementing_members(&reader, &spec));
    }
    let expected: BTreeSet<String> = [
        format!("{GO}PostgresDriver#Open()."),
        format!("{GO}PostgresDriver#Close()."),
        format!("{GO}MemDriver#Open()."),
        format!("{GO}MemDriver#Close()."),
        format!("{GO_SQLITE}Driver#Open()."),
        format!("{GO_SQLITE}Driver#Close()."),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        member_edges, expected,
        "6 IMPLEMENTS_MEMBER edges, none from Wrapped"
    );
    assert!(!member_edges.iter().any(|r| r.contains("Wrapped")));
}

#[test]
fn ts_drivers_expected_rows_of_section_8_2() {
    let rows = publish_ts();
    let s = common::Scratch::new();
    let reader = imported(&s, &rows, "ts-drivers");
    // expected per §8.2: selection by {label: Interface, name: DatabaseDriver}; observed:
    // scip-typescript 0.4.0 emits UnspecifiedKind for every symbol, so the by-label lookup is
    // empty and the row is selected by key (spec correction requested)
    assert_eq!(
        reader
            .by_label_name("Interface", "DatabaseDriver")
            .unwrap()
            .len(),
        0
    );
    let key = "scip-typescript npm @example/drivers . src/`driver.ts`/DatabaseDriver#";
    let iface = reader
        .symbol_unique(key)
        .unwrap()
        .expect("DatabaseDriver by key");
    assert_eq!(iface.label, "UnspecifiedKind");
    assert_eq!(
        refs(&reader.implementers(&iface.id, false).unwrap()),
        vec![
            format!("{TS}`mem.ts`/MemDriver#"),
            format!("{TS}`postgres.ts`/PostgresDriver#")
        ],
        "exactly PostgresDriver and MemDriver; MockDriver absent (no `implements`)"
    );
    // code_members(PostgresDriver#, labels: [Method]) expected open(). and close().; observed by
    // label: nothing (UnspecifiedKind); without the label filter: the two methods
    let pg = node(&reader, &format!("{TS}`postgres.ts`/PostgresDriver#"));
    assert_eq!(reader.members(&pg.id, &["Method"]).unwrap().len(), 0);
    assert_eq!(
        refs(&reader.members(&pg.id, &[]).unwrap()),
        vec![
            format!("{TS}`postgres.ts`/PostgresDriver#close()."),
            format!("{TS}`postgres.ts`/PostgresDriver#open().")
        ]
    );
    // IMPLEMENTS_MEMBER: 4 edges (open/close of PostgresDriver and MemDriver), through the
    // descriptor fallback of `effective_label` (counted in meta)
    let mut member_edges = BTreeSet::new();
    for m in ["open", "close"] {
        let spec = format!("{TS}`driver.ts`/DatabaseDriver#{m}().");
        member_edges.extend(implementing_members(&reader, &spec));
    }
    assert_eq!(member_edges.len(), 4, "{member_edges:?}");
    let meta = common::meta_map(&rows, &commit_of("ts-drivers"), &common::canary_policy());
    assert!(meta["counts:label_from_descriptor"].parse::<u32>().unwrap() >= 10);
}

/// `nodes_in_enclosing_ranges` (T17 Q6) at an imported view: one statement per interval, the
/// answers in input order. `m.go` holds `outer` (enclosing lines 0-20) around `inner` (5-10),
/// `other` (30-40) and a local in `inner` (6-7).
#[test]
fn enclosing_ranges_answer_each_interval_in_input_order() {
    let span = |sl: u32, el: u32| CodeRange {
        sl,
        sc: 0,
        el,
        ec: 1,
    };
    let node = |key: &str, kind: CodeKind, enclosing: Option<(u32, u32)>| CodeNode {
        key: key.into(),
        kind,
        name: key.into(),
        label: if kind == CodeKind::File {
            "File"
        } else {
            "Function"
        }
        .into(),
        path: Some("m.go".into()),
        signature: None,
        doc: None,
        external: false,
        file: (kind != CodeKind::File).then(|| "m.go".to_owned()),
        def: enclosing.map(|(sl, _)| span(sl, sl)),
        enclosing: enclosing.map(|(sl, el)| span(sl, el)),
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        raw: (kind != CodeKind::File).then(|| format!("raw {key}")),
        language: None,
        is_test: false,
    };
    let s = common::Scratch::new();
    let reader = reader_at(
        &s,
        CodeLayerInput {
            repo: "drivers".into(),
            commit: CommitSha::parse(&common::commit(0x51)).unwrap(),
            parent: None,
            committed_at_ms: 1_700_000_000_000,
            nodes: vec![
                node("m.go", CodeKind::File, None),
                node("outer", CodeKind::Symbol, Some((0, 20))),
                node("inner", CodeKind::Symbol, Some((5, 10))),
                node("other", CodeKind::Symbol, Some((30, 40))),
                node("m.go:6:0", CodeKind::Local, Some((6, 7))),
            ],
            edges: Vec::new(),
            meta: Vec::new(),
        },
    );
    let file = reader.node("file:m.go").unwrap().expect("the file row");
    let names = |ranges: &[(u32, u32)]| -> Vec<String> {
        let rows = reader.nodes_in_enclosing_ranges(&file.id, ranges).unwrap();
        rows.into_iter().map(|n| n.name).collect()
    };
    // a nested overlap drops its parent, no local; a node enclosing two intervals is listed
    // for each; an inverted interval adds nothing
    assert_eq!(
        names(&[(8, 32), (0, 1), (7, 5), (6, 6)]),
        ["inner", "other", "outer", "inner"]
    );
    assert_eq!(names(&[(50, 60)]), Vec::<String>::new());
}

// ---------------------------------------------------------------------------------------------
// the writer half of the canary sweep (§8.3 step 7)

/// The JSON report the writer half can produce before CG4.6: `meta` and the warning classes.
fn writer_report(rows: &Rows, commit: &str, policy: &kaban_policy::Policy) -> String {
    let meta: std::collections::BTreeMap<String, String> = rows
        .meta_rows(&common::meta(commit), policy)
        .rows
        .into_iter()
        .collect();
    serde_json::json!({
        "meta": meta,
        "warnings": rows.warnings(),
        "counts": rows.counts().entries(),
    })
    .to_string()
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn canary_sweep_writer_half_go_drivers() {
    let policy = common::canary_policy();
    let a = common::fixture_bytes("go-drivers/index.scip");
    let b = common::fixture_bytes("go-drivers/index-notest.scip");
    // the canaries are in the producer's output (CANARY_DOC in a doc comment); CANARY_SNIPPET
    // is a string literal in a body and never reaches a SCIP index
    assert!(
        contains(&a, "CANARY_DOC"),
        "the fixture carries the doc canary"
    );
    let derived = format!("{:?}", publish_go());
    for canary in ["CANARY_DOC", "CANARY_SNIPPET", "CANARY_SYM"] {
        assert!(!derived.contains(canary), "{canary} in the derived rows");
    }
    let (ga, gb) = (common::gated(&a, &policy), common::gated(&b, &policy));
    let (aa, ab) = (admit_index(&ga), admit_index(&gb));
    let rows = Rows::derive(&aa, Some(&ab), &policy);
    let report = writer_report(&rows, common::GO_DRIVERS_COMMIT, &policy);
    for canary in ["CANARY_DOC", "CANARY_SNIPPET", "CANARY_SYM"] {
        assert!(!report.contains(canary), "{canary} in the JSON report");
    }
    assert!(
        report.contains("\"policy_dropped\""),
        "the doc drop is reported as a class"
    );
    let iface = common::node(&rows, &format!("{GO}DatabaseDriver#")).unwrap();
    assert_eq!(iface.doc, None, "the doc field is dropped, the row stays");
    let meta = common::meta_map(&rows, common::GO_DRIVERS_COMMIT, &policy);
    assert_eq!(meta["counts:policy_dropped"], "1");
}

#[test]
fn writer_structural_hit_skips_row() {
    let policy = common::canary_policy();
    let bytes = common::synthetic_bytes("canary-sym");
    let g = common::gated(&bytes, &policy);
    let admitted = admit_index(&g);
    let rows = Rows::derive(&admitted, None, &policy);
    assert!(
        !format!("{rows:?}").contains("CANARY_SYM"),
        "the identifier is in no derived row"
    );
    let report = writer_report(&rows, &common::commit(0x51), &policy);
    assert!(!report.contains("CANARY_SYM"), "nor of the report");
    assert!(report.contains("\"policy_skipped_row\""));
    let meta = common::meta_map(&rows, &common::commit(0x51), &policy);
    // the struct row, its method row and their two definition sites: 4 under the class
    assert_eq!(meta["counts:policy_skipped_row"], "4");
    assert_eq!(
        meta["counts:symbols"], "3",
        "Plain#, its package placeholder and the file node"
    );
    assert_eq!(by_label_name(&rows, "Struct", "Plain").len(), 1);
    assert!(rows.symbols().iter().all(|n| !n.name.contains("CANARY")));
}
