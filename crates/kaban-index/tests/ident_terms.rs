//! `symbols.ident_terms` and `symbols_fts` (cg-join-v1 §8, SD-7; stage1-plan CG3.3 slices
//! `ident_terms_table`, `ident_terms_is_gated_and_deterministic`, `symbols_fts_matches_ident_terms`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use kaban_index::writer::snapshot_terms;

#[test]
fn ident_terms_table() {
    let cases: &[((&str, &str, &str), &str)] = &[
        (("PostgresDriver", "", ""), "postgres driver"),
        (("Close", "open_db#Close().", ""), "close open db"),
        (("open_db", "open_db#Close().", ""), "open db close"),
        (("HTTPServer", "", ""), "http server"),
        (
            ("PostgresDriver", "PostgresDriver#", "Struct"),
            "postgres driver struct",
        ),
        (("driver.go", "", "File"), "driver go file"),
        (("dsn", "local 0", "Variable"), "dsn local 0 variable"),
        (("", "", ""), ""),
        (("__", "..", "//"), ""),
        (("parseURLToID", "", ""), "parse url to id"),
        (("snake_case_name", "", ""), "snake case name"),
        (("Ünïcode", "", ""), "ünïcode"),
        (("a", "a", "A"), "a"),
    ];
    for ((name, last, label), expected) in cases {
        assert_eq!(
            snapshot_terms(name, last, label),
            *expected,
            "build({name:?}, {last:?}, {label:?})"
        );
    }
    // total: arbitrary bytes never panic and the result is always lowercase
    let weird = "\u{0}\u{7f}🙂\u{301}A\u{301}b";
    let out = snapshot_terms(weird, weird, weird);
    assert_eq!(out, out.to_lowercase());
}

/// A canary that exists in no single gated field and appears only once `name` and the key's
/// last descriptor are split and joined: the method `Canary(joined).` has `name` `Canary` and
/// the disambiguator `joined`, so the terms read `canary joined`, which the test policy's
/// `joined-canary` credential rule matches (G1-S1 step 3: the formed-string scan).
#[test]
fn ident_terms_is_gated_and_deterministic() {
    use scip::types::symbol_information::Kind;
    let policy = common::test_policy();
    let v = common::GO_DRIVERS_COMMIT;
    let sym = common::go_sym(v, "T#Canary(joined).");
    let ok = common::go_sym(v, "Plain#");
    let idx = common::index(vec![common::document(
        "drivers/c.go",
        vec![
            common::sym_info_kind(&sym, Kind::Method),
            common::sym_info_kind(&ok, Kind::Struct),
        ],
        vec![
            common::definition(&sym, &[1, 5, 11]),
            common::definition(&ok, &[3, 5, 10]),
        ],
    )]);
    // neither field alone hits the gate: the symbol row survives
    assert!(!policy.scan("Canary").rejected && !policy.scan(&sym).rejected);
    let bytes = common::bytes(&idx);
    let r1 = common::derive(&bytes, None, &policy);
    let r2 = common::derive(&bytes, None, &policy);
    assert_eq!(r1.symbols(), r2.symbols(), "two runs, equal rows");
    let row = common::node(&r1, &format!("scip:{sym}")).expect("the row itself survives");
    assert_eq!(row.ident_terms, "", "the field is emptied");
    assert!(
        r1.symbols()
            .iter()
            .all(|s| !s.ident_terms.contains("canary joined")),
        "the canary is on no row"
    );
    let plain = common::node(&r1, &format!("scip:{ok}")).unwrap();
    assert_eq!(plain.ident_terms, "plain struct");
    let meta = common::meta_map(&r1, &common::commit(0x11), &policy);
    assert_eq!(meta["counts:policy_dropped"], "1");
}

#[test]
fn ident_terms_of_a_derived_struct_split_its_name_and_label() {
    let policy = common::test_policy();
    let a = common::fixture_bytes("go-drivers/index.scip");
    let rows = common::derive(&a, None, &policy);
    let pg = rows
        .symbols()
        .iter()
        .find(|s| s.label == "Struct" && s.name == "PostgresDriver")
        .unwrap();
    assert_eq!(pg.ident_terms, "postgres driver struct");
}
