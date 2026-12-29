//! Gazetteer CLI control acceptance and rejection through the public binary.
#![cfg(feature = "ingest")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::Scratch;
use std::process::Command;

/// Import one commit of `path` holding one non-external `Symbol` row (`key`, `name`, `label`)
/// into the default workspace: the rows the gazetteer reads (spec 11 T16).
fn import_symbol(
    store: &kaban_storage_engine::SqliteStore,
    commit: &str,
    (key, name, label, path): (&str, &str, &str, &str),
) {
    use kaban_core::{
        Actor, CodeKind, CodeLayerInput, CodeNode, CommitSha, IngestStore, WorkspaceId, WriteBatch,
        WriteCtx,
    };
    let node = |key: &str, kind: CodeKind, name: &str| CodeNode {
        key: key.into(),
        kind,
        name: name.into(),
        label: label.into(),
        path: Some(path.into()),
        signature: None,
        doc: None,
        external: false,
        file: (kind != CodeKind::File).then(|| path.to_owned()),
        def: None,
        enclosing: None,
        roles: 0,
        occurrences: Vec::new(),
        snippet: None,
        // an imported symbol carries its SCIP text, which the head view's key reads
        raw: (kind == CodeKind::Symbol).then(|| key.to_owned()),
        language: None,
        is_test: false,
    };
    let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
    batch.code_layer = Some(CodeLayerInput {
        repo: "fixture".into(),
        commit: CommitSha::parse(commit).unwrap(),
        parent: None,
        committed_at_ms: 1_700_000_000_000,
        nodes: vec![
            node(path, CodeKind::File, path),
            node(key, CodeKind::Symbol, name),
        ],
        edges: Vec::new(),
        meta: Vec::new(),
    });
    store
        .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
        .unwrap();
}

#[test]
fn admitted_symbol_source_drops_once_over_budget_and_forced_run_keeps_it() {
    use kaban_api::{ApiConfig, KabanApi};
    use kaban_core::{
        Actor, MemoryStore, NewNode, RememberOutcome, TraverseQuery, WorkspaceId, WriteCtx,
    };
    use kaban_ingest::{
        ChunkConfig, DocumentPreparer, IngestConfig, Ingestor, WalkConfig, run_blocking,
    };
    use kaban_policy::Policy;
    use kaban_storage_engine::SqliteStore;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let scratch = Scratch::new("symbol-gazetteer", "budget");
    let root = scratch.0.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap()
                .success()
        );
    }
    let head = Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let commit = String::from_utf8(head.stdout).unwrap().trim().to_owned();
    let key = "scip-go gomod example.com/budget . Public#BudgetSymbol().";
    let store = Arc::new(SqliteStore::open(&scratch.db(), &scratch.home().join("keys")).unwrap());
    let name = "architecture".repeat(20_000);
    import_symbol(&store, &commit, (key, &name, "BudgetSymbol", "budget.go"));
    let ctx = WriteCtx::new(WorkspaceId::default(), Actor::Agent);
    let remembered = |node| match store.remember(node, &[], &ctx).unwrap() {
        RememberOutcome::Created(node) | RememberOutcome::Existing { node, .. } => {
            kaban_core::NodeId::parse(&node.id).unwrap()
        }
    };
    let title = remembered(NewNode {
        kind: "Fact".into(),
        text: "Public Cart Architecture".into(),
        ..Default::default()
    });
    let symbol = remembered(NewNode {
        kind: "CodeRef".into(),
        text: "Symbol anchor".into(),
        props: Some(serde_json::json!({"symbol": key})),
        ..Default::default()
    });
    let mut engine = kaban_core::config::EngineConfig::default();
    engine.link.default = "gazetteer".into();
    engine.gazetteer.max_automaton_mb = 1;
    let api = Arc::new(KabanApi::with_config(
        store.clone(),
        Policy::from_file(
            Policy::parse(b"defaults: {max_field_chars: 1000000}\n").unwrap(),
            "symbol-budget".into(),
        )
        .unwrap(),
        store.signer(),
        ApiConfig {
            engine: Arc::new(engine),
            repo: Some("fixture".into()),
            repo_root: Some(root.clone()),
            ..Default::default()
        },
    ));
    std::fs::write(
        root.join("note.md"),
        "Public Cart Architecture uses BudgetSymbol.",
    )
    .unwrap();
    for forced in [false, true] {
        let cfg = IngestConfig {
            symbols: forced,
            ..Default::default()
        };
        let preparer = Arc::new(DocumentPreparer::new(
            &api,
            store.clone(),
            store.signer(),
            ChunkConfig::default(),
            cfg.clone(),
        ));
        let ingestor = Ingestor::new(api.clone(), store.clone(), store.signer(), preparer, cfg);
        let report = run_blocking(
            &ingestor,
            &WalkConfig::new(root.clone()),
            CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(report.documents, 1);
        let telemetry = report.gazetteer.unwrap();
        assert_eq!(telemetry.outcome, "ok");
        if forced {
            assert_eq!(telemetry.dropped, Vec::<String>::new());
            assert_eq!(telemetry.budget_lifted_by.as_deref(), Some("--symbols"));
        } else {
            assert_eq!(telemetry.dropped, ["v4_symbols"]);
            assert_eq!(telemetry.budget_lifted_by, None);
        }
        let chunks = kaban_core::IngestStore::list_nodes(
            store.as_ref(),
            "Chunk",
            WorkspaceId::default().as_str(),
            0,
            500,
        )
        .unwrap();
        let edges = store
            .traverse(&TraverseQuery {
                start_ids: chunks
                    .iter()
                    .map(|node| kaban_core::NodeId::parse(&node.id).unwrap())
                    .collect(),
                rels: vec!["MENTIONS".into()],
                max_depth: 1,
                ..Default::default()
            })
            .unwrap()
            .edges;
        assert!(edges.iter().any(|edge| edge.dst == title.as_str()));
        assert_eq!(edges.iter().any(|edge| edge.dst == symbol.as_str()), forced);
    }
}

#[test]
fn link_modes_are_accepted_and_invalid_mode_is_refused() {
    let scratch = Scratch::new("cli-gazetteer", "controls");
    let root = scratch.0.join("repo");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(
        root.join("note.md"),
        "# Public Architecture\n\nSafe text.\n",
    )
    .unwrap();
    for mode in ["gazetteer", "none"] {
        let out = Command::new(env!("CARGO_BIN_EXE_kaban"))
            .current_dir(&root)
            .env("KABAN_HOME", scratch.home())
            .args([
                "--db",
                scratch.db().to_str().unwrap(),
                "--json",
                "ingest",
                "note.md",
                "--link",
                mode,
                "--dry-run",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["outbox_rows"], 0);
    }
    let out = Command::new(env!("CARGO_BIN_EXE_kaban"))
        .current_dir(&root)
        .env("KABAN_HOME", scratch.home())
        .args([
            "--db",
            scratch.db().to_str().unwrap(),
            "ingest",
            "note.md",
            "--link",
            "unknown",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stdout.len(), 0);
    let marker = format!("{}{}", "AKIA", "QWERTYUIOPASDFGH");
    let out = Command::new(env!("CARGO_BIN_EXE_kaban"))
        .current_dir(&root)
        .env("KABAN_HOME", scratch.home())
        .args([
            "--db",
            scratch.db().to_str().unwrap(),
            "ingest",
            "note.md",
            "--link",
            &marker,
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&marker));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(&marker));
}

#[test]
fn split_symbol_alias_requires_a_distinctive_part_in_the_document_corpus() {
    use kaban_core::config::Gazetteer;
    use kaban_core::{
        Actor, MemoryStore, Method, NewNode, NodeId, RememberOutcome, WorkspaceId, WriteCtx,
    };
    use kaban_ingest::{build_dictionary, find_mentions};
    use kaban_policy::Policy;
    use kaban_storage_engine::SqliteStore;
    use serde_json::json;
    const RENAMED_KEY: &str = "scip-go gomod github.com/spf13/afero . MemMapFs#CreateFile().";

    let scratch = Scratch::new("symbol-gazetteer", "frequency");
    let store = SqliteStore::open(&scratch.db(), &scratch.home().join("keys")).unwrap();
    import_symbol(
        &store,
        "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        (RENAMED_KEY, "CreateFile", "Method", "memmap.go"),
    );
    let workspace = WorkspaceId::default();
    let ctx = WriteCtx::new(workspace.clone(), Actor::Agent);
    let remember = |kind: &str, text: &str, props| {
        let node = NewNode {
            kind: kind.into(),
            text: text.into(),
            props: Some(props),
            ..Default::default()
        };
        match store.remember(node, &[], &ctx).unwrap() {
            RememberOutcome::Created(n) | RememberOutcome::Existing { node: n, .. } => {
                NodeId::parse(&n.id).unwrap()
            }
        }
    };
    // Both documents contain "create"; just one contains "file".
    for (title, text) in [
        ("Setup", "Create a file for the test"),
        ("Usage", "Create a fresh directory"),
    ] {
        let chunk = remember("Chunk", text, json!({}));
        remember(
            "Document",
            title,
            json!({"status": "ok", "chunk_ids": [chunk.as_str()]}),
        );
    }
    let symbol = remember("CodeRef", "Source anchor", json!({"symbol": RENAMED_KEY}));
    let authored = remember("Fact", "Editor action", json!({"aliases": ["Create File"]}));
    let dictionary = |cutoff| {
        build_dictionary(
            &store,
            &workspace,
            &Policy::empty(),
            &Gazetteer {
                corpus_freq_cutoff: cutoff,
                max_targets: 1,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let chunk = NodeId::new();
    let common = dictionary(0.25);
    let hits = find_mentions(&common, &chunk, "Select create file in the editor");
    assert_eq!(
        hits.len(),
        1,
        "only the authored alias may match a common phrase"
    );
    assert_eq!(
        (&hits[0].target, hits[0].method, hits[0].ambiguous),
        (&authored, Method::Alias, false)
    );
    assert_eq!(
        find_mentions(&common, &chunk, "Call CreateFile")[0].target,
        symbol
    );

    let distinctive = dictionary(0.5);
    let hits = find_mentions(&distinctive, &chunk, "Select create file in the editor");
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.ambiguous));
    assert!(
        hits.iter()
            .any(|hit| hit.target == symbol && hit.method == Method::Symbol)
    );
}

/// The ingest pipeline aliases a symbol only when the head's code view holds it (spec 11 T17
/// N2, the membership `doctor` checks): a symbol an older import keeps but the head's view
/// removed adds no alias, while the head's own symbol does.
#[test]
fn a_symbol_removed_at_the_head_adds_no_alias() {
    use kaban_api::{ApiConfig, KabanApi};
    use kaban_core::config::Gazetteer;
    use kaban_core::{Actor, MemoryStore, NewNode, NodeId, RememberOutcome, WorkspaceId, WriteCtx};
    use kaban_ingest::{build_dictionary_at, find_mentions};
    use kaban_policy::Policy;
    use kaban_storage_engine::SqliteStore;
    use std::sync::Arc;
    const OLD: (&str, &str) = (
        "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        "scip-go gomod m . Fs#CreateFile().",
    );
    const HEAD: (&str, &str) = (
        "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2",
        "scip-go gomod m . Fs#OpenFile().",
    );

    let scratch = Scratch::new("symbol-gazetteer", "head");
    let store = Arc::new(SqliteStore::open(&scratch.db(), &scratch.home().join("keys")).unwrap());
    import_symbol(&store, OLD.0, (OLD.1, "CreateFile", "Method", "memmap.go"));
    import_symbol(&store, HEAD.0, (HEAD.1, "OpenFile", "Method", "memmap.go"));
    let workspace = WorkspaceId::default();
    let ctx = WriteCtx::new(workspace.clone(), Actor::Agent);
    let anchor = |key: &str| {
        let node = NewNode {
            kind: "CodeRef".into(),
            text: format!("Source anchor {key}"),
            props: Some(serde_json::json!({ "symbol": key })),
            ..Default::default()
        };
        match store.remember(node, &[], &ctx).unwrap() {
            RememberOutcome::Created(n) | RememberOutcome::Existing { node: n, .. } => {
                NodeId::parse(&n.id).unwrap()
            }
        }
    };
    let (removed, kept) = (anchor(OLD.1), anchor(HEAD.1));
    let api = KabanApi::with_config(
        store.clone(),
        Policy::empty(),
        store.signer(),
        ApiConfig {
            repo_root: Some(scratch.0.clone()),
            ..Default::default()
        },
    )
    .with_pinned_head(HEAD.0);
    let dictionary = build_dictionary_at(
        store.as_ref(),
        &workspace,
        &Policy::empty(),
        &Gazetteer::default(),
        Some(&api),
    )
    .unwrap();
    let chunk = NodeId::new();
    let targets = |text: &str| -> Vec<NodeId> {
        find_mentions(&dictionary, &chunk, text)
            .into_iter()
            .map(|hit| hit.target)
            .collect()
    };
    assert!(!targets("Call CreateFile").contains(&removed));
    assert!(targets("Call OpenFile").contains(&kept));
}
