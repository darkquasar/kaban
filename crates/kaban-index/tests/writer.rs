//! Symbol and file rows, structural edges and deterministic publication (stage1-plan CG3.2
//! slices; stage1-spec G1-F1, F2, F5, G1-N5, G1-S1 inventory, §4.1 file protocol).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use kaban_codegraph::EdgeType;
use kaban_index::RelationshipFlags;
use kaban_index::derive::derive_edge_type;
use protobuf::Enum;
use scip::types::symbol_information::Kind;

/// Every `Kind` of the pinned schema, from the enum descriptor (the schema, not a hand list).
fn every_kind() -> Vec<Kind> {
    use protobuf::EnumFull;
    Kind::enum_descriptor()
        .values()
        .map(|v| Kind::from_i32(v.value()).unwrap())
        .collect()
}

fn is_member(k: Kind) -> bool {
    is_method_like(k) || k == Kind::Field
}

fn is_method_like(k: Kind) -> bool {
    matches!(
        k,
        Kind::Method | Kind::MethodSpecification | Kind::TraitMethod | Kind::StaticMethod
    )
}

#[test]
fn derive_edge_type_table() {
    let kinds = every_kind();
    assert!(kinds.len() > 80, "the pinned schema has many kinds");
    let mut implements = 0;
    let mut implements_member = 0;
    let mut type_of = 0;
    for &src in &kinds {
        for &dst in &kinds {
            for bits in 0u8..16 {
                let flags = RelationshipFlags::from_bits(bits);
                let got = derive_edge_type(src, dst, flags);
                let expected = if flags.is_implementation() {
                    if is_method_like(src) && is_method_like(dst) {
                        Some(EdgeType::ImplementsMember)
                    } else if is_member(src) && is_member(dst) {
                        None
                    } else {
                        Some(EdgeType::Implements)
                    }
                } else if flags.is_type_definition() {
                    Some(EdgeType::TypeOf)
                } else {
                    None
                };
                assert_eq!(got, expected, "({src:?}, {dst:?}, {flags:?})");
                match got {
                    Some(EdgeType::Implements) => implements += 1,
                    Some(EdgeType::ImplementsMember) => implements_member += 1,
                    Some(EdgeType::TypeOf) => type_of += 1,
                    _ => {}
                }
            }
        }
    }
    // the table never yields the edge types that are not relationship-derived
    assert!(implements > 0 && implements_member > 0 && type_of > 0);
    // no EXTENDS, no OVERRIDES (OD-4): the only outputs are the three above
    for &src in &kinds {
        for &dst in &kinds {
            for bits in 0u8..16 {
                let got = derive_edge_type(src, dst, RelationshipFlags::from_bits(bits));
                assert!(
                    matches!(
                        got,
                        None | Some(
                            EdgeType::Implements | EdgeType::ImplementsMember | EdgeType::TypeOf
                        )
                    ),
                    "unexpected {got:?}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// publication over the committed go-drivers fixture (G1-N5, §4.1 file protocol)

use kaban_index::admit_index;
use kaban_index::derive::{self, ProjectRoot, check_project_root};
use kaban_index::writer::{Rows, SnippetRow, SymbolRow};

fn go_bytes() -> (Vec<u8>, Vec<u8>) {
    (
        common::fixture_bytes("go-drivers/index.scip"),
        common::fixture_bytes("go-drivers/index-notest.scip"),
    )
}

fn rows_of(bytes: &[u8]) -> Rows {
    common::derive(bytes, None, &common::test_policy())
}

fn named<'r>(rows: &'r Rows, name: &str) -> Vec<&'r kaban_index::writer::SymbolRow> {
    rows.symbols().iter().filter(|s| s.name == name).collect()
}

#[test]
fn determinism_index_twice_go_drivers() {
    let policy = common::test_policy();
    let (a, b) = go_bytes();
    let r1 = common::derive(&a, Some(&b), &policy);
    let r2 = common::derive(&a, Some(&b), &policy);
    assert_eq!(r1.files(), r2.files());
    assert_eq!(r1.symbols(), r2.symbols());
    assert_eq!(r1.edges(), r2.edges());
    assert_eq!(r1.occurrences(), r2.occurrences());
    let meta = common::meta_map(&r1, common::GO_DRIVERS_COMMIT, &policy);
    assert_eq!(
        meta,
        common::meta_map(&r2, common::GO_DRIVERS_COMMIT, &policy),
        "two derivations from the same inputs differ"
    );
    // the meta dump has no timestamp-like key and the §4.1 required keys
    for key in meta.keys() {
        let k = key.to_ascii_lowercase();
        assert!(
            !(k.contains("time") || k.contains("date") || k.contains("stamp")),
            "timestamp-like meta key {key}"
        );
    }
    for required in [
        "schema_version",
        "commit",
        "repo_id",
        "languages",
        "indexer:go",
        "kaban_index_version",
        "scip_version",
        "policy_version",
        "isolation",
        "isolation_detail",
        "resources",
        "scip_range_form",
        "symbols_fts_version",
        "union_reason",
        "counts:files",
        "counts:symbols",
        "counts:edges",
    ] {
        assert!(meta.contains_key(required), "meta lacks {required}");
    }
    assert_eq!(meta["commit"], common::GO_DRIVERS_COMMIT);
    assert_eq!(meta["languages"], "go");
    assert!(meta["indexer:go"].starts_with("scip-go 0.2.7 index"));
    assert!(!meta.contains_key("container_image_digest"));
    assert_eq!(r1.snippets(), &[] as &[SnippetRow]);
}

#[test]
fn writer_duplicates_counted() {
    let policy = common::test_policy();
    let rows = rows_of(&common::synthetic_bytes("duplicate"));
    let labels: Vec<_> = named(&rows, "Dup")
        .iter()
        .map(|s| s.label.as_str())
        .collect();
    assert_eq!(labels, ["Struct"], "the first in document order stays");
    let meta = common::meta_map(&rows, &common::commit(1), &policy);
    assert_eq!(meta["counts:duplicates_skipped"], "1");
}

#[test]
fn writer_grammar_failure_skips_row() {
    let policy = common::test_policy();
    let rows = rows_of(&common::synthetic_bytes("malformed"));
    assert!(
        !format!("{rows:?}").contains("unterminated"),
        "nothing of the malformed value is in the rows"
    );
    assert_eq!(named(&rows, "Bad"), Vec::<&SymbolRow>::new());
    assert_eq!(
        rows.occurrences().len(),
        1,
        "the skipped row's sites are absent, Good's definition site stays"
    );
    let edges = rows
        .edges()
        .iter()
        .filter(|e| {
            matches!(
                e.r#type,
                kaban_codegraph::EdgeType::Implements | kaban_codegraph::EdgeType::ImplementsMember
            )
        })
        .count();
    assert_eq!(
        edges, 0,
        "the relationship of a skipped row creates no edge"
    );
    let meta = common::meta_map(&rows, &common::commit(2), &policy);
    assert_eq!(meta["counts:grammar_skipped_rows"], "1");
    for v in meta.values() {
        assert!(
            !v.contains("unterminated"),
            "the value is not echoed in meta"
        );
    }
}

#[test]
fn writer_signature_doc_bounds() {
    let policy = common::test_policy();
    let rows = common::derive(&common::synthetic_bytes("big-doc"), None, &policy);
    let big = named(&rows, "Big").pop().unwrap();
    let (sig, doc) = (big.signature.clone().unwrap(), big.doc.clone().unwrap());
    assert_eq!(sig.len(), derive::MAX_SIGNATURE_BYTES);
    assert!(sig.ends_with(derive::TRUNCATION_MARKER));
    assert_eq!(doc.len(), derive::MAX_DOC_BYTES);
    assert!(doc.ends_with(derive::TRUNCATION_MARKER));
}

/// Writes every synthetic index of `common::synthetic_index` into `fixtures/codegraph/synthetic/`
/// (committed; stage1-plan CG3.2). Run on purpose only: `-- --ignored regen_synthetic_fixtures`.
#[test]
#[ignore = "regenerates committed fixture bytes"]
fn regen_synthetic_fixtures() {
    let dir = common::fixtures_dir().join("synthetic");
    for stem in common::SYNTHETIC_STEMS {
        let bytes = common::bytes(&common::synthetic_index(stem));
        std::fs::write(dir.join(format!("{stem}.scip")), bytes).unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// negative paths

/// `Rows` cannot be mutated outside the crate any more (RU1-2), so the dangling check is
/// exercised on its own over the derived rows plus one invented edge; the derivation
/// debug-asserts it.
#[test]
fn dangling_edge_endpoint_is_detected() {
    let policy = common::test_policy();
    let (a, _) = go_bytes();
    let gated = common::gated(&a, &policy);
    let admitted = admit_index(&gated);
    let rows = Rows::derive(&admitted, None, &policy);
    assert!(derive::check_no_dangling(rows.symbols(), rows.edges()).is_ok());
    let beyond = kaban_codegraph::NodeId(i64::try_from(rows.symbols().len()).unwrap() + 1);
    let mut edges = rows.edges().to_vec();
    edges.push(kaban_index::writer::EdgeRow {
        src: beyond,
        dst: kaban_codegraph::NodeId(1),
        r#type: kaban_codegraph::EdgeType::Contains,
        weight: 1,
    });
    let check = derive::check_no_dangling(rows.symbols(), &edges);
    assert!(matches!(check, Err(derive::Dangling { id, .. }) if id == beyond));
}

#[test]
fn project_root_outside_repository_is_project_root_mismatch() {
    let repo = std::path::Path::new("/tmp/kaban-fixture-go-drivers/go-drivers");
    assert!(
        check_project_root(
            &ProjectRoot::parse("file:///tmp/kaban-fixture-go-drivers/go-drivers"),
            repo
        )
        .is_ok()
    );
    assert!(
        check_project_root(
            &ProjectRoot::parse("file:///tmp/kaban-fixture-go-drivers/go-drivers/"),
            repo
        )
        .is_ok()
    );
    assert!(
        check_project_root(
            &ProjectRoot::parse("/tmp/kaban-fixture-go-drivers/go-drivers"),
            repo
        )
        .is_ok()
    );
    let err = check_project_root(&ProjectRoot::parse("file:///work"), repo).unwrap_err();
    assert_eq!(err.to_string(), "project_root_mismatch");
    assert!(
        check_project_root(&ProjectRoot::parse("file:///tmp/other/go-drivers-2"), repo).is_err()
    );
    assert!(check_project_root(&ProjectRoot::parse(""), repo).is_err());
}

/// The nested Cargo roots the run did not index (backlog 17, NEST-1) land in `meta` as the
/// counter `coverage:nested_workspaces_not_indexed` and the JSON list
/// `coverage:nested_workspace_paths`, next to the producer's coverage rows; a run that named
/// none publishes neither row.
#[test]
fn nested_workspaces_land_as_coverage_meta_rows_and_are_absent_without_them() {
    let policy = common::test_policy();
    let (a, _) = go_bytes();
    let gated = common::gated(&a, &policy);
    let admitted = admit_index(&gated);
    let meta = common::meta(&common::commit(0x71));

    let plain = Rows::derive(&admitted, None, &policy);
    let rows = plain.meta_rows(&meta, &policy).rows;
    assert!(
        !rows.iter().any(|(k, _)| k.starts_with("coverage:nested")),
        "no nested rows unless set: {rows:?}"
    );

    let mut named = Rows::derive(&admitted, None, &policy);
    named.set_nested_workspaces(vec![
        "fixtures/rust/minimal".to_owned(),
        "tools/producer".to_owned(),
    ]);
    let meta_rows: std::collections::BTreeMap<_, _> =
        named.meta_rows(&meta, &policy).rows.into_iter().collect();
    assert_eq!(meta_rows["coverage:nested_workspaces_not_indexed"], "2");
    assert_eq!(
        meta_rows["coverage:nested_workspace_paths"],
        r#"["fixtures/rust/minimal","tools/producer"]"#
    );
}
