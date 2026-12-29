//! Shared helpers for the `kaban-storage-engine` integration suites: a private scratch directory
//! (db + keys) removed on drop (`test-fixture-raii`; the sibling crates' pattern, no `tempfile`
//! dev-dependency) and the small write helpers several suites used to duplicate.

#![allow(dead_code)] // each test binary uses a subset
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use kaban_core::{
    Actor, MemoryStore, NewNode, Node, NodeId, RememberOutcome, WorkspaceId, WriteCtx,
};
use kaban_storage_engine::SqliteStore;
use std::path::PathBuf;

/// Private scratch directory `<temp>/<prefix>-<pid>-<name>` (db + keys), removed on drop (also
/// when the test panics).
pub(crate) struct Scratch(pub(crate) PathBuf);
impl Scratch {
    pub(crate) fn new(prefix: &str, name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("{prefix}-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
    pub(crate) fn db(&self) -> PathBuf {
        self.0.join("kaban.db")
    }
    pub(crate) fn keys(&self) -> PathBuf {
        self.0.join("keys")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An agent write context in the default workspace under policy version `pv`.
pub(crate) fn ctx() -> WriteCtx {
    WriteCtx::new(WorkspaceId::default(), Actor::Agent)
}

pub(crate) fn nid(id: &str) -> NodeId {
    NodeId::parse(id).unwrap()
}

/// Remember a fresh `kind` node with `text` under [`ctx`] and return it (a fresh store never
/// reports an existing node).
pub(crate) fn created(store: &SqliteStore, kind: &str, text: &str) -> Node {
    match store
        .remember(
            NewNode {
                kind: kind.into(),
                text: text.into(),
                ..Default::default()
            },
            &[],
            &ctx(),
        )
        .unwrap()
    {
        RememberOutcome::Created(n) => n,
        RememberOutcome::Existing { node, .. } => panic!("fresh store: {node:?}"),
    }
}

/// The small graph both pattern suites read (QRY-03): a declared label `ToolCall` (columns
/// `tool`, `ms`), a declared rel `INVOKES` (property `weight`), a per-commit rel `HISTORY` (no
/// edges at `main`); five nodes named by their
/// summary (`harbor` a `Fact`, `parse` and `log` each an `Entity`, `grep call` and `sed call`
/// each a `ToolCall`) and the edges `harbor-RELATES_TO->parse`, `parse-RELATES_TO->log`,
/// `harbor-MENTIONS->log`, `grep call-INVOKES{weight 2}->parse` and
/// `sed call-INVOKES{weight 7}->log`.
pub(crate) fn pattern_store(scratch: &Scratch) -> SqliteStore {
    use kaban_core::{IngestStore, Op, SchemaStore, TypeDef, WriteBatch};
    use serde_json::json;
    let store = SqliteStore::open(&scratch.db(), &scratch.keys()).unwrap();
    for definition in [
        json!({"kind": "label", "name": "ToolCall", "description": "A tool invocation",
               "columns": [{"name": "tool", "ty": "text", "indexed": false},
                           {"name": "ms", "ty": "integer", "indexed": false}]}),
        json!({"kind": "rel", "name": "INVOKES", "description": "A call reaches an entity",
               "props_schema": {"type": "object", "properties": {"weight": {"type": "integer"}}}}),
        json!({"kind": "rel", "name": "HISTORY", "description": "A commit's parent",
               "per_commit": true}),
    ] {
        store
            .schema_extend(serde_json::from_value::<TypeDef>(definition).unwrap())
            .unwrap();
    }
    let node = |kind: &str, summary: &str, props: Option<serde_json::Value>| match store
        .remember(
            NewNode {
                kind: kind.into(),
                text: format!("the {summary} node"),
                summary: Some(summary.into()),
                props,
                ..Default::default()
            },
            &[],
            &ctx(),
        )
        .unwrap()
    {
        RememberOutcome::Created(n) => nid(&n.id),
        RememberOutcome::Existing { node, .. } => panic!("fresh store: {node:?}"),
    };
    let harbor = node("Fact", "harbor", None);
    let parse = node("Entity", "parse", None);
    let log = node("Entity", "log", None);
    let grep = node(
        "ToolCall",
        "grep call",
        Some(json!({"tool": "grep", "ms": 5})),
    );
    let sed = node(
        "ToolCall",
        "sed call",
        Some(json!({"tool": "sed", "ms": 9})),
    );
    let edge =
        |src: &NodeId, dst: &NodeId, rel: &str, props: Option<serde_json::Value>| Op::UpsertEdge {
            src: src.clone(),
            dst: dst.clone(),
            rel: rel.into(),
            props,
        };
    let ops = vec![
        edge(&harbor, &parse, "RELATES_TO", None),
        edge(&parse, &log, "RELATES_TO", None),
        edge(&harbor, &log, "MENTIONS", None),
        edge(&grep, &parse, "INVOKES", Some(json!({"weight": 2}))),
        edge(&sed, &log, "INVOKES", Some(json!({"weight": 7}))),
    ];
    store
        .apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx())
        .unwrap();
    store
}
