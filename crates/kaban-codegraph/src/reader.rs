//! The reader contract (stage1-spec §6 method set plus `nodes_in_file` and `symbol_unique` for
//! the join; cg-join-v1 §6, §9; stage1-plan CG2.2). Every list method returns the **complete**
//! candidate set ordered by `(path, ref)` with no `LIMIT` inside the reader (RV-7): the list
//! limit, `truncated` and the ranking of G1-F16 are the caller's step. Nodes and files are
//! named by their rows' public ids ([`RowId`]); the one implementation runs named statements
//! at a code view (`queries::SqliteCodeReader`, spec 11 T17).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::ReadError;
use crate::limits::Depth;
use crate::{EdgeType, NodeKind, Range};

/// The public id of a code row (`Symbol`, `CodeLocal` or `CodeFile`): how the reader names a
/// node and a file (spec 11 T17 Q2).
pub use kaban_core::NodeId as RowId;

/// A producer-local node id of `kaban-index`'s rows: every edge endpoint, occurrence symbol and
/// enclosing node (RS-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub i64);

/// A producer-local file id of `kaban-index`'s rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub i64);

/// Whether the snapshot was built under the live policy (G1-F8 `policy: current | stale | off`;
/// RV-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Policy {
    /// `meta.policy_version` equals the live policy version.
    Current,
    /// It differs or is absent: the snapshot's gate verdicts predate the live policy.
    Stale,
    /// The content scan was off when the snapshot was built (`meta.policy_version` is
    /// [`Policy::OFF`], DF-3): nothing was gated, so nothing is current or stale.
    Off,
}

impl Policy {
    /// The `policy_version` a snapshot carries when the content scan was disabled (the live
    /// policy's effective hash under the same setting).
    pub const OFF: &'static str = "off";

    /// The wire value (`ctl Enum`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Stale => "stale",
            Self::Off => "off",
        }
    }

    /// The contract §4 projection rule in one place: `Off` when the snapshot's version says
    /// the scan was off, `Current` when it equals `live_policy_version`, else `Stale` (an
    /// absent version included).
    #[must_use]
    pub fn of(snapshot_policy_version: Option<&str>, live_policy_version: &str) -> Self {
        match snapshot_policy_version {
            Some(v) if v == Self::OFF => Self::Off,
            Some(v) if v == live_policy_version => Self::Current,
            _ => Self::Stale,
        }
    }
}

/// [`Policy::of`] over `meta.policy_version` (cg-join-v1 §4: the caller compares the
/// snapshot's version with the live one).
#[must_use]
pub fn reader_policy_flag(meta: &Meta, live_policy_version: &str) -> Policy {
    Policy::of(
        meta.get("policy_version").map(String::as_str),
        live_policy_version,
    )
}

/// The `meta` table as a map; the keys of stage1-spec §4.1.
pub type Meta = BTreeMap<String, String>;

/// One code row at a view with its per-commit facts and its file's path (a `CodeNode` card
/// before projection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRow {
    /// The row's public id.
    pub id: RowId,
    /// `symbol | local | file`.
    pub kind: NodeKind,
    /// Exact row identity.
    pub r#ref: String,
    /// The raw SCIP symbol (`None` for a file node).
    pub scip: Option<String>,
    /// The normalised cross-commit key (`kind = symbol` only).
    pub key: Option<String>,
    /// SCIP kind name or `File`.
    pub label: String,
    /// Display name.
    pub name: String,
    /// The defining file's row (a file node's own id).
    pub file_id: Option<RowId>,
    /// The defining file's path (`None` for an external placeholder).
    pub path: Option<String>,
    /// The defining file's language at the view (`None` for an external placeholder or an
    /// empty value); the `CodeNode.language` card field (stage1-spec §6, CG7.1).
    pub language: Option<String>,
    /// Definition range.
    pub def: Option<Range>,
    /// Enclosing range.
    pub enc: Option<Range>,
    /// Signature text.
    pub signature: Option<String>,
    /// Documentation text.
    pub doc: Option<String>,
    /// The `snippets.text` of this symbol (G1-F17; `None` when none was stored).
    pub snippet: Option<String>,
    /// Defined outside the repository.
    pub external: bool,
    /// A test item, or defined in a test file, at the view.
    pub is_test: bool,
}

/// One reference site of `references` (stage1-spec §6 `ReferenceSite`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceSite {
    /// The occurrence range.
    pub site: Range,
    /// The document path.
    pub path: String,
    /// SCIP `SymbolRole` bits of the occurrence.
    pub roles: u32,
}

/// The sites of one enclosing node (the file node when the occurrence has no enclosing symbol).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceGroup {
    /// The enclosing node.
    pub enclosing: NodeRow,
    /// Its sites, in `(sl, sc, el, ec)` order.
    pub sites: Vec<ReferenceSite>,
}

/// How a `TESTED_BY` edge was derived (stage1-spec §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatchedBy {
    /// Reference form: the test's enclosing range contains a reference to the symbol.
    Reference,
    /// Naming form: file stems match the language rule (heuristic).
    Naming,
}

impl MatchedBy {
    /// The wire value (`ctl Enum`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Naming => "naming",
        }
    }
}

/// Which tier of `tests_for` a link comes from (TESTS-1, backlog 20/24).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum How {
    /// A `TESTED_BY` edge of the target itself.
    Direct,
    /// A `TESTED_BY` edge of a caller of the target (one `REFERENCES` hop); `via` names it.
    Via,
    /// A test function whose path or snippet spells every word of the target's name; a
    /// heuristic answered only when the graph has nothing.
    Textual,
}

impl How {
    /// The wire value (`ctl Enum`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Via => "via",
            Self::Textual => "textual",
        }
    }
}

/// One test link of `tests_for` (stage1-spec §6 `TestLink`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestLink {
    /// The test function, method or test file node.
    pub test: NodeRow,
    /// The derivation form.
    pub matched_by: MatchedBy,
    /// `true` for the naming form.
    pub heuristic: bool,
    /// The tier.
    pub how: How,
    /// The caller the test reaches the target through (`How::Via` only).
    pub via: Option<NodeRow>,
}

/// The target of `tests_for`: a symbol (reference form) or a file (naming form).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TestsTarget {
    /// `code_tests_for(symbol)`.
    Symbol(RowId),
    /// `code_tests_for(path)`.
    File(RowId),
}

/// One edge of a `neighbours` result, by node refs (stage1-spec §6 `Edge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeighbourEdge {
    /// Source ref.
    pub from: String,
    /// The edge type.
    pub r#type: EdgeType,
    /// Target ref.
    pub to: String,
}

/// The bounded BFS result of `neighbours`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NeighbourGraph {
    /// Every node reached, the start node first, then by `(depth, ref)`.
    pub nodes: Vec<NodeRow>,
    /// Every edge expanded, in expansion order.
    pub edges: Vec<NeighbourEdge>,
    /// A per-hub or total traversal bound cut the expansion.
    pub truncated: bool,
    /// Edges to document-local symbols (`kind = local`) left out because locals were not asked
    /// for (G4); 0 when they were.
    pub locals_hidden: usize,
}

/// The reader methods of stage1-spec §6 and cg-join-v1 §9.
pub trait CodeGraphReader {
    /// The `meta` table.
    ///
    /// # Errors
    /// [`ReadError::Store`].
    fn meta(&self) -> Result<Meta, ReadError>;

    /// The node with this exact `ref`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn node(&self, r#ref: &str) -> Result<Option<NodeRow>, ReadError>;

    /// The node with this id.
    ///
    /// # Errors
    /// [`ReadError`].
    fn node_by_id(&self, id: &RowId) -> Result<Option<NodeRow>, ReadError>;

    /// The one `kind = 'symbol' AND external = 0` row with this key; `Ambiguous` when several
    /// share it (cg-join-v1 §6).
    ///
    /// # Errors
    /// [`ReadError::Ambiguous`], [`ReadError::Store`].
    fn symbol_unique(&self, key: &str) -> Result<Option<NodeRow>, ReadError>;

    /// Every node defined in the file at `path`, by `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn nodes_in_file(&self, path: &str) -> Result<Vec<NodeRow>, ReadError>;

    /// Exact, case-sensitive `(label, name)` matches, by `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn by_label_name(&self, label: &str, name: &str) -> Result<Vec<NodeRow>, ReadError>;

    /// Every row with the exact, case-sensitive display `name`, whatever its label, kind or
    /// `external` flag, by `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn by_name(&self, name: &str) -> Result<Vec<NodeRow>, ReadError>;

    /// Nodes whose definition range touches `line` (0-based) in the file at `path`, by
    /// `(path, ref)`. Ranges are end-exclusive: `[sl:sc, el:ec)` touches `sl..=el` when `ec > 0`
    /// and `sl..el` when `ec == 0`; an empty range at column 0 touches nothing (RG2-5).
    ///
    /// # Errors
    /// [`ReadError`].
    fn by_path_line(&self, path: &str, line: u32) -> Result<Vec<NodeRow>, ReadError>;

    /// Nodes of `file` whose definition range touches any `(from, to)` line interval (inclusive,
    /// 0-based; `from > to` is empty and matches nothing), by `(path, ref)`, under the same
    /// half-open rule as `by_path_line`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn nodes_in_ranges(
        &self,
        file: &RowId,
        ranges: &[(u32, u32)],
    ) -> Result<Vec<NodeRow>, ReadError>;

    /// The innermost non-local nodes of `file` whose enclosing range touches each `(from, to)`
    /// line interval (inclusive, 0-based; `from > to` matches nothing), under the same
    /// half-open rule: per interval a node whose enclosing range holds another candidate's is
    /// its parent and dropped (GIT-04). The intervals' answers are concatenated in input order,
    /// each by `(path, ref)`, so a node enclosing two intervals appears once per interval.
    ///
    /// # Errors
    /// [`ReadError`].
    fn nodes_in_enclosing_ranges(
        &self,
        file: &RowId,
        ranges: &[(u32, u32)],
    ) -> Result<Vec<NodeRow>, ReadError>;

    /// `IMPLEMENTS` sources of `id`, external rows only when asked, by `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn implementers(&self, id: &RowId, include_external: bool) -> Result<Vec<NodeRow>, ReadError>;

    /// Direct `CONTAINS` children of `id`, restricted to `labels` when non-empty, by `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn members(&self, id: &RowId, labels: &[&str]) -> Result<Vec<NodeRow>, ReadError>;

    /// The top-level symbols of `file` (G3): `kind = 'symbol'` rows defined in it with no
    /// `CONTAINS` parent among the other symbols of the same file, restricted to `labels` when
    /// non-empty, in definition range order.
    ///
    /// # Errors
    /// [`ReadError`].
    fn file_members(&self, file: &RowId, labels: &[&str]) -> Result<Vec<NodeRow>, ReadError>;

    /// Reference sites of `id` (occurrences without the definition role) grouped by enclosing
    /// node, groups by `(path, ref)`; sites in test files only when asked.
    ///
    /// # Errors
    /// [`ReadError`].
    fn references(&self, id: &RowId, include_tests: bool)
    -> Result<Vec<ReferenceGroup>, ReadError>;

    /// `TESTED_BY` targets of a symbol (reference form) or a file (naming form), by `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn tests_for(&self, target: &TestsTarget) -> Result<Vec<TestLink>, ReadError>;

    /// The `via` tier (TESTS-1): the `TESTED_BY` targets of the first `intermediates` callers
    /// of `id` (non-test, non-external functions or methods with a `REFERENCES` edge to it, by
    /// `(path, ref)`; a re-exporting module is not a caller), each link naming its caller in
    /// `via`; by caller, then `(path, ref)`.
    ///
    /// # Errors
    /// [`ReadError`].
    fn tests_via(&self, id: &RowId, intermediates: usize) -> Result<Vec<TestLink>, ReadError>;

    /// The `textual` tier (TESTS-1): test functions and methods whose path or stored snippet
    /// contain every one of `words` (ASCII case-insensitive), by `(path, ref)`; `matched_by:
    /// naming`, heuristic. Empty when `words` is empty.
    ///
    /// # Errors
    /// [`ReadError`].
    fn tests_textual(&self, words: &[&str]) -> Result<Vec<TestLink>, ReadError>;

    /// Bounded BFS from `id` over `edge_types` (every type when empty) in both directions, up to
    /// `depth`, with the `Limits` traversal bounds; deterministic by `(depth, ref)`. Each distinct
    /// `(src, type, dst)` edge is returned once (RG2-3). Edges to document-local symbols
    /// (`kind = local`: scip-go's and rust-analyzer's `local N`, named by the id) are left out
    /// and counted in `locals_hidden` unless `include_locals` (G4); hidden edges never count
    /// against the bounds.
    ///
    /// # Errors
    /// [`ReadError::OutOfRange`] (`depth`) when `depth` exceeds this reader's own
    /// `Limits::depth_max` (RG2-4); [`ReadError`] otherwise.
    fn neighbours_with(
        &self,
        id: &RowId,
        depth: Depth,
        edge_types: &[EdgeType],
        include_locals: bool,
    ) -> Result<NeighbourGraph, ReadError>;

    /// [`neighbours_with`](Self::neighbours_with) over every node, locals included (the
    /// complete graph the goldens check).
    ///
    /// # Errors
    /// As `neighbours_with`.
    fn neighbours(
        &self,
        id: &RowId,
        depth: Depth,
        edge_types: &[EdgeType],
    ) -> Result<NeighbourGraph, ReadError> {
        self.neighbours_with(id, depth, edge_types, true)
    }
}

/// The isolation tier recorded in `meta.isolation` (stage1-spec G1-S5, OWN-29).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IsolationTier {
    /// Linux user, network and mount namespaces.
    Namespaces,
    /// A container runtime.
    Container,
    /// Native, no isolation.
    None,
}

impl IsolationTier {
    /// The `meta.isolation` value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Namespaces => "namespaces",
            Self::Container => "container",
            Self::None => "none",
        }
    }
}

/// The resolved snapshot's identity (cg-join-v1 §4, SD-4), read from `meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRef {
    /// 40 lowercase hex, the file's commit.
    pub commit: String,
    /// `commit == head.commit`.
    pub exact: bool,
    /// `meta.isolation`.
    pub isolation_tier: IsolationTier,
    /// `meta.schema_version` major.
    pub schema_version: u32,
    /// `meta.policy_version`; the caller compares it with the live policy (`current | stale`).
    pub policy_version: String,
}

/// What the caller learned from git (cg-join-v1 §4): `kaban-codegraph` spawns nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadInput {
    /// `rev-parse HEAD`, 40 lowercase hex.
    pub commit: String,
    /// `rev-list --max-count=200 <commit>` (the sha above, so a checkout between the two git
    /// calls cannot mix two heads; RU3-5), head excluded, nearest first, 40 lowercase hex each.
    pub ancestors: Vec<String>,
}

/// A resolved code view (cg-join-v1 §4): the reader as a
/// request-scoped lease (RG2-6: drop it with the request, never keep it across requests) and
/// its identity.
pub struct Resolved {
    /// The resolved code graph.
    pub snapshot: Arc<dyn CodeGraphReader + Send + Sync>,
    /// The same reader, concrete: a request's history reads at `main` run under its deadline,
    /// memory allowance and change-head check (spec 11 T19).
    pub reader: Arc<crate::SqliteCodeReader>,
    /// The resolved commit and the `meta` fields the responses project.
    pub r#ref: SnapshotRef,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved")
            .field("ref", &self.r#ref)
            .finish_non_exhaustive()
    }
}

/// One cached [`HeadInput`] per process (G1-F8: the ancestors of one head sha, keyed by that
/// sha). The caller resolves the current sha on every call (`rev-parse HEAD`, about 1 ms) and
/// supplies the ancestor fetch; a commit's ancestors never change, so a hit on the same sha is
/// always current. The fetch's error type is the caller's (this crate does not know
/// `GitError`, cg-join-v1 §2).
#[derive(Debug, Default)]
pub struct HeadCache {
    inner: Mutex<Option<Arc<HeadInput>>>,
}

impl HeadCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The cached head when its commit is `commit`, else run `ancestors` once and cache the
    /// new head under `commit` (any other sha refetches, an earlier one too: the cache holds
    /// one). A failed fetch leaves the cache unchanged. Concurrent callers serialise on the
    /// fetch, so a head change costs one `rev-list`, not one per request.
    ///
    /// # Errors
    /// The fetch's error, unchanged.
    pub fn get_or_refresh<E>(
        &self,
        commit: &str,
        ancestors: impl FnOnce() -> Result<Vec<String>, E>,
    ) -> Result<Arc<HeadInput>, E> {
        let mut slot = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(head) = slot.as_ref()
            && head.commit == commit
        {
            return Ok(Arc::clone(head));
        }
        let head = Arc::new(HeadInput {
            commit: commit.to_owned(),
            ancestors: ancestors()?,
        });
        *slot = Some(Arc::clone(&head));
        Ok(head)
    }
}
