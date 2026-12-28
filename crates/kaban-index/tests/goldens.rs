//! Goldens, the §8.2 row-level expectations through the CG2.3 queries, and the writer half of
//! the canary sweep (stage1-spec §8.2, §8.3 step 7, G1-F1 verify; stage1-plan CG3.4,
//! `focused-postcheck` with the golden review rule: the goldens were written from the first run
//! by `regen_goldens` and reviewed against §8.2 in the GM3 report; a mismatch with §8.2 is a
//! spec correction request, never a golden edit).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;

use kaban_codegraph::EdgeType;
use kaban_index::admit_index;
use kaban_index::writer::Rows;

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
// §8.2 at the row level, through the CG2.3 queries

/// The rows with a `ty` edge into the row whose ref is `r`, non-external ones only, ordered
/// by path then ref.
fn sources_into(rows: &Rows, r: &str, ty: EdgeType) -> Vec<String> {
    let dst = common::node(rows, r).unwrap().id;
    let path_of = |s: &kaban_index::writer::SymbolRow| {
        let f = rows.files().iter().find(|f| Some(f.id) == s.file_id);
        f.map(|f| f.path.clone())
    };
    let mut found: Vec<(Option<String>, String)> = rows
        .edges()
        .iter()
        .filter(|e| e.dst == dst && e.r#type == ty)
        .filter_map(|e| rows.symbols().iter().find(|s| s.id == e.src))
        .filter(|s| !s.external)
        .map(|s| (path_of(s), s.r#ref.clone()))
        .collect();
    found.sort();
    found.into_iter().map(|(_, r)| r).collect()
}

/// The `CONTAINS` children of the row whose ref is `r`, with a label in `labels` (any when
/// empty), sorted by ref.
fn members<'r>(
    rows: &'r Rows,
    r: &str,
    labels: &[&str],
) -> Vec<&'r kaban_index::writer::SymbolRow> {
    let src = common::node(rows, r).unwrap().id;
    let mut found: Vec<_> = rows
        .edges()
        .iter()
        .filter(|e| e.src == src && e.r#type == EdgeType::Contains)
        .filter_map(|e| rows.symbols().iter().find(|s| s.id == e.dst))
        .filter(|s| labels.is_empty() || labels.contains(&s.label.as_str()))
        .collect();
    found.sort_by(|x, y| x.r#ref.cmp(&y.r#ref));
    found
}

fn refs(rows: &[&kaban_index::writer::SymbolRow]) -> Vec<String> {
    rows.iter().map(|r| r.r#ref.clone()).collect()
}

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
    let snap = publish_go();
    // code_implementers({label: Interface, name: DatabaseDriver}), include_external: false
    let iface = by_label_name(&snap, "Interface", "DatabaseDriver")
        .pop()
        .expect("one Interface named DatabaseDriver");
    assert_eq!(
        sources_into(&snap, &iface.r#ref, EdgeType::Implements),
        vec![
            format!("{GO}MemDriver#"),
            format!("{GO}PostgresDriver#"),
            format!("{GO}Wrapped#"),
            format!("{GO_SQLITE}Driver#"),
        ],
        "4 rows ordered by path then ref; HttpDriver absent"
    );
    // code_members(PostgresDriver#, labels: [Method]): Open(). and Close(). (2 rows)
    assert_eq!(
        refs(&members(
            &snap,
            &format!("{GO}PostgresDriver#"),
            &["Method"]
        )),
        vec![
            format!("{GO}PostgresDriver#Close()."),
            format!("{GO}PostgresDriver#Open().")
        ]
    );
    // code_members(Wrapped#): one row, the embedded field DatabaseDriver with label Field
    let members = members(&snap, &format!("{GO}Wrapped#"), &[]);
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].label, "Field");
    assert_eq!(members[0].name, "DatabaseDriver");
    // IMPLEMENTS_MEMBER: Open and Close of PostgresDriver, MemDriver, sqlite.Driver towards the
    // DatabaseDriver members (6 edges); 0 for Wrapped
    let mut member_edges = BTreeSet::new();
    for m in ["Open", "Close"] {
        let spec = format!("{GO}DatabaseDriver#{m}.");
        member_edges.extend(sources_into(&snap, &spec, EdgeType::ImplementsMember));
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
    let snap = publish_ts();
    // expected per §8.2: selection by {label: Interface, name: DatabaseDriver}; observed:
    // scip-typescript 0.4.0 emits UnspecifiedKind for every symbol, so the by-label lookup is
    // empty and the row is selected by key (spec correction requested)
    assert_eq!(by_label_name(&snap, "Interface", "DatabaseDriver").len(), 0);
    let key = "scip-typescript npm @example/drivers . src/`driver.ts`/DatabaseDriver#";
    let iface = snap
        .symbols()
        .iter()
        .find(|s| s.key.as_deref() == Some(key))
        .expect("DatabaseDriver by key");
    assert_eq!(iface.label, "UnspecifiedKind");
    assert_eq!(
        sources_into(&snap, &iface.r#ref, EdgeType::Implements),
        vec![
            format!("{TS}`mem.ts`/MemDriver#"),
            format!("{TS}`postgres.ts`/PostgresDriver#")
        ],
        "exactly PostgresDriver and MemDriver; MockDriver absent (no `implements`)"
    );
    // code_members(PostgresDriver#, labels: [Method]) expected open(). and close().; observed by
    // label: nothing (UnspecifiedKind); without the label filter: the two methods
    let pg = format!("{TS}`postgres.ts`/PostgresDriver#");
    assert_eq!(members(&snap, &pg, &["Method"]).len(), 0);
    assert_eq!(
        refs(&members(&snap, &pg, &[])),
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
        member_edges.extend(sources_into(&snap, &spec, EdgeType::ImplementsMember));
    }
    assert_eq!(member_edges.len(), 4, "{member_edges:?}");
    let meta = common::meta_map(&snap, &commit_of("ts-drivers"), &common::canary_policy());
    assert!(meta["counts:label_from_descriptor"].parse::<u32>().unwrap() >= 10);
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
