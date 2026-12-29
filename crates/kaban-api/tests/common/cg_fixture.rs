//! The CG-JOIN v1 §10 fixture rows (engine-plan E2.6; SO-1) imported as one code layer of the
//! project database through `apply_batch` (spec 11 T16: no code DB file, the
//! `remember_symbol.rs` pattern), from Rust literals, never a JSON description. Reused by
//! `crates/kaban/tests/walkthrough.rs` through `#[path]` (contract §10), so it depends on
//! nothing else under `tests/common`.
//!
//! Variants: `afero` (the `MemMapFs#Create().` key of G1-F9), `afero-renamed` (that key absent, a
//! new one present), `afero-ambiguous` (two package versions normalising to one key, both
//! non-external), `many(total, external, local)` (the `snapshot_symbols` paging fixture).
//! Parity with a real `kaban-index` output is OD-P-4's residual.

#![allow(dead_code)] // each test binary uses a subset
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use kaban_codegraph::{FileId, NodeId, NodeKind, Range};
use kaban_core::{
    Actor, CodeLayerInput, CodeNode, CommitSha, IngestStore, WorkspaceId, WriteBatch, WriteCtx,
};
use kaban_index::writer::{FileRow, SymbolRow};
use kaban_storage_engine::SqliteStore;

/// The `repo_id` meta value (`hmac_hex(..)[0..32]` in production): deliberately not the
/// process repository identity `ApiConfig.repo` the join compares (SD-5 identity test).
pub(crate) const REPO_ID: &str = "4d2a9f0c7b1e6a3d8c5f2e9b0a7d4c1f";
/// The `afero` fixture's commit (40 hex).
pub(crate) const AFERO_COMMIT: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
/// A second commit for the switch tests.
pub(crate) const OTHER_COMMIT: &str = "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";
/// The G1-F9 key: `MemMapFs.Create` of `github.com/spf13/afero`, versions normalised to `.`.
pub(crate) const AFERO_KEY: &str = "scip-go gomod github.com/spf13/afero . MemMapFs#Create().";
/// The key the `afero-renamed` variant holds instead of [`AFERO_KEY`].
pub(crate) const AFERO_RENAMED_KEY: &str =
    "scip-go gomod github.com/spf13/afero . MemMapFs#CreateFile().";
/// The defining file of [`AFERO_KEY`] (`files.path`).
pub(crate) const AFERO_PATH: &str = "memmap.go";
/// The second file of the `afero` variants.
pub(crate) const AFERO_OTHER_PATH: &str = "mem/file.go";
/// The `many` variant's one file.
pub(crate) const MANY_PATH: &str = "many.go";
/// `policy_version` unless the caller passes its own (the `policy: current | stale` tests).
pub(crate) const POLICY_VERSION: &str = "pv-e26";

/// Which rows the layer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Variant {
    /// [`AFERO_KEY`] once, non-external, defined in [`AFERO_PATH`]; a struct row per file and
    /// one external placeholder with another key.
    Afero,
    /// As [`Variant::Afero`] with [`AFERO_RENAMED_KEY`] in place of [`AFERO_KEY`].
    AferoRenamed,
    /// As [`Variant::Afero`] plus a second package version of the same method: two
    /// non-external `symbol` rows share [`AFERO_KEY`].
    AferoAmbiguous,
    /// `total` symbol rows in [`MANY_PATH`]: `local` of them `kind = 'local'`, `external` of the
    /// rest `external = 1`, every row with a non-empty `ident_terms`.
    Many {
        total: usize,
        external: usize,
        local: usize,
    },
}

/// Import `variant` as the code layer of `commit` of repository `repo` with [`POLICY_VERSION`].
pub(crate) fn build(store: &SqliteStore, repo: &str, variant: Variant, commit: &str) {
    build_with_policy(store, repo, variant, commit, POLICY_VERSION);
}

/// [`build`] with an explicit `policy_version`.
pub(crate) fn build_with_policy(
    store: &SqliteStore,
    repo: &str,
    variant: Variant,
    commit: &str,
    policy_version: &str,
) {
    let (files, symbols) = rows(variant);
    build_rows(
        store,
        repo,
        commit,
        None,
        policy_version,
        "go",
        &files,
        &symbols,
    );
}

/// Import caller-owned typed rows as the code layer of `commit` (over `parent`) of repository
/// `repo` in the default workspace. The walkthrough uses this seam without decoding its
/// synthetic provenance `index.scip`.
#[allow(clippy::too_many_arguments)] // mirrors the independent layer fields
pub(crate) fn build_rows(
    store: &SqliteStore,
    repo: &str,
    commit: &str,
    parent: Option<&str>,
    policy_version: &str,
    languages: &str,
    files: &[FileRow],
    symbols: &[SymbolRow],
) {
    let path = |id: Option<FileId>| {
        id.and_then(|id| files.iter().find(|f| f.id == id))
            .map(|f| f.path.clone())
    };
    // a file node is keyed by its path, as `kaban-index` writes it
    let key = |s: &SymbolRow| match (s.kind, path(s.file_id)) {
        (NodeKind::File, Some(p)) => p,
        _ => s.key.clone().unwrap_or_else(|| s.r#ref.clone()),
    };
    let mut nodes: Vec<CodeNode> = symbols
        .iter()
        .map(|s| CodeNode {
            key: key(s),
            kind: s.kind,
            name: s.name.clone(),
            label: s.label.clone(),
            path: path(s.file_id),
            signature: s.signature.clone(),
            doc: s.doc.clone(),
            external: s.external,
            file: if s.kind == NodeKind::File {
                None
            } else {
                path(s.file_id)
            },
            def: s.def,
            enclosing: s.enc,
            roles: 0,
            occurrences: Vec::new(),
            snippet: None,
            raw: s.scip.clone(),
            language: None,
            is_test: s.is_test,
        })
        .collect();
    // every file row without a file symbol still is a node members can name
    for f in files {
        if !nodes
            .iter()
            .any(|n| n.kind == NodeKind::File && n.key == f.path)
        {
            nodes.push(CodeNode {
                key: f.path.clone(),
                kind: NodeKind::File,
                name: f.path.rsplit('/').next().unwrap_or(&f.path).to_owned(),
                label: "File".to_owned(),
                path: Some(f.path.clone()),
                signature: None,
                doc: None,
                external: false,
                file: None,
                def: None,
                enclosing: None,
                roles: 0,
                occurrences: Vec::new(),
                snippet: None,
                raw: None,
                language: Some(f.language.clone()),
                is_test: f.is_test,
            });
        }
    }
    let meta = [
        ("languages", languages),
        ("policy_version", policy_version),
        ("repo_id", REPO_ID),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: repo.to_owned(),
        commit: CommitSha::parse(commit).unwrap(),
        parent: parent.map(|p| CommitSha::parse(p).unwrap()),
        committed_at_ms: 0,
        nodes,
        edges: Vec::new(),
        meta,
    });
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

fn file(id: i64, path: &str) -> FileRow {
    FileRow {
        id: FileId(id),
        path: path.into(),
        language: "go".into(),
        is_test: false,
        lines: 40,
    }
}

fn symbol(scip: &str, key: &str, label: &str, name: &str, file: Option<i64>) -> SymbolRow {
    SymbolRow {
        id: NodeId(0),
        kind: NodeKind::Symbol,
        r#ref: format!("scip:{scip}"),
        scip: Some(scip.to_owned()),
        key: Some(key.to_owned()),
        label: label.into(),
        name: name.into(),
        file_id: file.map(FileId),
        def: Some(Range {
            sl: 1,
            sc: 0,
            el: 1,
            ec: 4,
        }),
        enc: None,
        signature: None,
        doc: None,
        external: file.is_none(),
        is_test: false,
        ident_terms: name.to_lowercase(),
    }
}

/// The rows of a variant, sorted by their byte-order keys with ids as positions.
fn rows(variant: Variant) -> (Vec<FileRow>, Vec<SymbolRow>) {
    let mut symbols = match variant {
        Variant::Many {
            total,
            external,
            local,
        } => return many(total, external, local),
        Variant::Afero | Variant::AferoAmbiguous | Variant::AferoRenamed => afero(variant),
    };
    // `mem/file.go` < `memmap.go` in byte order (`/` before `m`)
    let files = vec![file(1, AFERO_OTHER_PATH), file(2, AFERO_PATH)];
    finish_ids(&mut symbols);
    (files, symbols)
}

fn afero(variant: Variant) -> Vec<SymbolRow> {
    const PKG: &str = "scip-go gomod github.com/spf13/afero";
    let (method, key) = match variant {
        Variant::AferoRenamed => ("MemMapFs#CreateFile().", AFERO_RENAMED_KEY),
        _ => ("MemMapFs#Create().", AFERO_KEY),
    };
    let name = if variant == Variant::AferoRenamed {
        "CreateFile"
    } else {
        "Create"
    };
    let mut rows = vec![
        symbol(
            &format!("{PKG} v1.11.0 MemMapFs#"),
            &format!("{PKG} . MemMapFs#"),
            "Struct",
            "MemMapFs",
            Some(2),
        ),
        symbol(
            &format!("{PKG} v1.11.0 {method}"),
            key,
            "Method",
            name,
            Some(2),
        ),
        symbol(
            &format!("{PKG} v1.11.0 mem/File#"),
            &format!("{PKG} . mem/File#"),
            "Struct",
            "File",
            Some(1),
        ),
        // an external placeholder: another package's method, no defining file
        symbol(
            "scip-go gomod github.com/other v1.0.0 Other#Create().",
            "scip-go gomod github.com/other . Other#Create().",
            "Method",
            "Create",
            None,
        ),
    ];
    if variant == Variant::AferoAmbiguous {
        rows.push(symbol(
            &format!("{PKG} v1.12.0 {method}"),
            key,
            "Method",
            name,
            Some(2),
        ));
    }
    rows
}

fn many(total: usize, external: usize, local: usize) -> (Vec<FileRow>, Vec<SymbolRow>) {
    assert!(local + external <= total);
    let mut rows = Vec::with_capacity(total);
    // `local:` sorts before `scip:`; zero-padded indexes keep byte order numeric
    for i in 0..local {
        let mut r = symbol("", "", "Local", &format!("l{i}"), Some(1));
        r.kind = NodeKind::Local;
        r.r#ref = format!("local:{i:05}");
        r.scip = None;
        r.key = None;
        rows.push(r);
    }
    let scip_rows = total - local;
    let first_external = scip_rows - external;
    for i in 0..scip_rows {
        let scip = format!("scip-go gomod example.com/many v1.0.0 p/S{i:05}#M().");
        let key = format!("scip-go gomod example.com/many . p/S{i:05}#M().");
        let mut r = symbol(&scip, &key, "Method", "M", Some(1));
        r.ident_terms = format!("m s{i:05}");
        if i >= first_external {
            r.external = true;
            r.file_id = None;
        }
        rows.push(r);
    }
    finish_ids(&mut rows);
    (vec![file(1, MANY_PATH)], rows)
}

/// Sort by `ref` bytes and assign the 1-based positions (the writer's id rule).
fn finish_ids(rows: &mut [SymbolRow]) {
    rows.sort_by(|a, b| a.r#ref.as_bytes().cmp(b.r#ref.as_bytes()));
    for (i, r) in rows.iter_mut().enumerate() {
        r.id = NodeId(i64::try_from(i + 1).unwrap());
    }
}
