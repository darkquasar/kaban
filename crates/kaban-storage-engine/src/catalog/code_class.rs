//! The code graph's class on the catalog (spec 11 T16; COD-01, PC-1, PC-12, Wave 2 7.8): one
//! commit's code graph imports in the commit of its batch as the view `code@<commit>`, a layer
//! over its parent's view, or a base when no ancestor is imported. Code views carry no
//! pending sediment (Wave 3 2.2.3): `stage` writes nothing and nothing is due to seal.
//!
//! ```text
//!   apply_batch(code_layer) [writer txn]
//!     => repo binding (cat_meta code_repo: one repository per project)
//!     => rows: (kind, stable key) -> existing id, else a fresh NodeId; upserted, first-seen kept
//!     => reader snapshot: parent view P (live) or none
//!          diff(P, input) -> Records: node adds and removals, changed or cleared facts,
//!                            new, reweighted and vanished edges
//!          P? seal(P, records) as CodeLayer : build_base(records) as CodeBase
//!     => P's chain unchanged in the writer txn, else refused
//!     => cat_view code@C (parent P) = P's chain + the new extent, published in this commit
//!     => cat_meta code_meta:C = the producer's meta + the import report (COD-04: new,
//!        rekeyed and removed keys from the records, a removed symbol's name and label from
//!        P's SYMBOL fact, locals excluded)
//! ```
//!
//! Mapping, fixed here: a node's local id is its row's `rid` (PC-1), as on `main`. Facts:
//! [`DEFINITION`] (file, definition and enclosing range, roles, test flag), [`OCCURRENCES`],
//! [`SNIPPET`], [`SYMBOL`] (a symbol's name and label), [`RAW`] (the raw SCIP symbol),
//! [`LANGUAGE`] (a file's) and [`MEMBERS`] (a file's nodes), each in the one versioned
//! encoding of this module ([`FACT_VERSION`], Wave 2 7.7: a change bumps it, no reader for an
//! old one). A row holds a node's latest columns; these facts are the view's own, so an older
//! view answers its commit's raw symbol, language and test flag after a newer import. An edge carries `Attr::weight` = the site
//! count times 1e6 and `Attr::ts` = 0 in storage: a layered and a standalone view of one commit
//! agree, and a layer rewrites no unchanged edge. A query reads a code edge's time as its view's
//! commit time ([`view_info`], Q4).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::{
    BackendSource, CodeKind, CodeLayerInput, CodeNode, CodeRange, Durability, NewNode, NodeId,
    Result, StoreError, ViewName,
};
use kaban_index_graph::{
    Attr, Base, Direction, EdgeOp, FactOp, Layer, LocalId, NodeOp, OpKind, PreparedSediment,
    Records, RelId, RelSelection, View, build_base, fold, seal,
};
use rusqlite::{Connection, OptionalExtension};
use tantivy::directory::OwnedBytes;

use super::Catalog;
use super::capture::BatchChanges;
use super::class::{ExtentClass, IndexClass};
use super::commit::{Stage, Txn};
use super::graph_class::{fold_run, graph_error, load_view, reserve_engine};
use super::pin::Pin;
use super::pins::MaintenanceHold;
use super::tables::{ExtentId, ExtentRef, SedimentRow, uint};
use crate::query::charge;
use crate::sql_error::SqlResultExt;

/// The classes of the code graph's extents, layer first (`IndexClass::classes`).
pub(crate) const CLASSES: &[ExtentClass] = &[ExtentClass::CodeLayer, ExtentClass::CodeBase];

/// The version byte every code fact starts with.
const FACT_VERSION: u8 = 3;
/// Fact key: the defining file, the definition and enclosing ranges, the roles and whether
/// the item is a test.
pub(crate) const DEFINITION: u8 = 1;
/// Fact key: the occurrences.
pub(crate) const OCCURRENCES: u8 = 2;
/// Fact key: the snippet.
pub(crate) const SNIPPET: u8 = 3;
/// Fact key: a symbol's name and label (files and locals have none), what the import report
/// pairs a removed symbol by at a later child.
pub(crate) const SYMBOL: u8 = 4;
/// Fact key: a symbol's or a local's raw SCIP symbol, as the view's producer wrote it.
pub(crate) const RAW: u8 = 5;
/// Fact key: a file's language.
pub(crate) const LANGUAGE: u8 = 6;
/// Fact key: a file's members, the nodes the input defines in it (`CodeNode::file`), in local
/// id order: what the file and range functions enumerate.
pub(crate) const MEMBERS: u8 = 7;
const FACT_KEYS: [u8; 7] = [
    DEFINITION,
    OCCURRENCES,
    SNIPPET,
    SYMBOL,
    RAW,
    LANGUAGE,
    MEMBERS,
];

/// The code graph's class.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CodeClass;

/// A code import or read the store refuses, by its fixed class (`StoreError::CodeRefused`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodeRefused {
    /// The project's code views come from another repository (one repository per project).
    ForeignRepository,
    /// A store without a file (in memory) holds no code views.
    NoContainer,
    /// Two nodes of the input share a stable key.
    DuplicateKey,
    /// An edge or occurrence names a key no node of the input has.
    Dangling,
    /// The parent view changed between the delta's read and its publication.
    ParentChanged,
    /// A row id outside the graph's local id range.
    LocalIdRange,
    /// A stored code fact this build does not read.
    FactFormat,
    /// The input names its own commit as its parent.
    SelfParent,
    /// A node has more occurrences than one fact counts.
    TooLarge,
    /// A row edge on a per-commit relation: code relations exist only in code views.
    PerCommitRel,
    /// A producer meta key under the import report's reserved `import:` prefix.
    ReservedMeta,
    /// The view or its parent predates this build's fact format (no stored
    /// [`FACT_VERSION`], or a removed symbol without a [`SYMBOL`] fact): re-import it.
    Reimport,
    /// The commit's view is live from another workspace's import: its rows are that
    /// workspace's, so a replay here would give this workspace none.
    WorkspaceMismatch,
}

impl From<CodeRefused> for StoreError {
    fn from(e: CodeRefused) -> Self {
        Self::CodeRefused(match e {
            CodeRefused::ForeignRepository => "foreign_repository",
            CodeRefused::NoContainer => "no_container",
            CodeRefused::DuplicateKey => "duplicate_key",
            CodeRefused::Dangling => "unresolved_endpoint",
            CodeRefused::ParentChanged => "parent_changed",
            CodeRefused::LocalIdRange => "local_id_range",
            CodeRefused::FactFormat => "fact_format",
            CodeRefused::SelfParent => "self_parent",
            CodeRefused::TooLarge => "too_large",
            CodeRefused::PerCommitRel => "per_commit_rel",
            CodeRefused::ReservedMeta => "reserved_meta_key",
            CodeRefused::Reimport => "parent_needs_reimport",
            CodeRefused::WorkspaceMismatch => "workspace_mismatch",
        })
    }
}

/// The [`DEFINITION`] fact of a node: an external symbol has no file and no ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Definition {
    /// The defining file's node.
    pub(crate) file: Option<LocalId>,
    /// The definition range.
    pub(crate) def: Option<CodeRange>,
    /// The enclosing range.
    pub(crate) enclosing: Option<CodeRange>,
    /// The definition occurrence's roles.
    pub(crate) roles: u32,
    /// Defined in a test file, or a test item.
    pub(crate) is_test: bool,
}

impl Definition {
    /// Version, flags, file, two ranges, roles.
    const BYTES: usize = 2 + 4 + 16 + 16 + 4;

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::BYTES);
        out.push(FACT_VERSION);
        out.push(
            u8::from(self.file.is_some())
                | (u8::from(self.def.is_some()) << 1)
                | (u8::from(self.enclosing.is_some()) << 2)
                | (u8::from(self.is_test) << 3),
        );
        out.extend_from_slice(&self.file.map_or(0, |f| f.0).to_le_bytes());
        put_range(&mut out, self.def);
        put_range(&mut out, self.enclosing);
        out.extend_from_slice(&self.roles.to_le_bytes());
        out
    }

    /// Decode a [`DEFINITION`] fact.
    ///
    /// # Errors
    /// [`CodeRefused::FactFormat`] for another version or length.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let [FACT_VERSION, flags, rest @ ..] = bytes else {
            return Err(CodeRefused::FactFormat.into());
        };
        if rest.len() != Self::BYTES - 2 {
            return Err(CodeRefused::FactFormat.into());
        }
        Ok(Self {
            file: (flags & 1 != 0).then(|| LocalId(word(rest, 0))),
            def: (flags & 2 != 0).then(|| range_at(rest, 4)),
            enclosing: (flags & 4 != 0).then(|| range_at(rest, 20)),
            roles: word(rest, 36),
            is_test: flags & 8 != 0,
        })
    }
}

/// One entry of an [`OCCURRENCES`] fact: the file, the range, the roles and the enclosing
/// node (none for an occurrence outside every symbol).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Occurrence {
    /// The file's node.
    pub(crate) file: LocalId,
    /// The occurrence's range.
    pub(crate) range: CodeRange,
    /// The occurrence's roles.
    pub(crate) roles: u32,
    /// The enclosing node.
    pub(crate) enclosing: Option<LocalId>,
}

impl Occurrence {
    /// File, range, roles, enclosing (0: none; a row id is never 0).
    const BYTES: usize = 4 + 16 + 4 + 4;

    /// Decode an [`OCCURRENCES`] fact lazily, entry by entry, once its length is validated.
    ///
    /// # Errors
    /// [`CodeRefused::FactFormat`] for another version or a length its count does not match.
    pub(crate) fn decode_all(bytes: &[u8]) -> Result<impl Iterator<Item = Self> + '_> {
        let [FACT_VERSION, rest @ ..] = bytes else {
            return Err(CodeRefused::FactFormat.into());
        };
        let (count, body) = rest.split_at_checked(4).ok_or(CodeRefused::FactFormat)?;
        let count = word(count, 0);
        if usize::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(Self::BYTES))
            != Some(body.len())
        {
            return Err(CodeRefused::FactFormat.into());
        }
        Ok(body.as_chunks::<{ Self::BYTES }>().0.iter().map(|o| Self {
            file: LocalId(word(o, 0)),
            range: range_at(o, 4),
            roles: word(o, 20),
            enclosing: Some(word(o, 24)).filter(|&e| e != 0).map(LocalId),
        }))
    }
}

/// A text fact ([`SNIPPET`], [`RAW`], [`LANGUAGE`]): the version, the text.
fn encode_text(text: &str) -> Result<Vec<u8>> {
    let mut out = buffer((text.len() as u64).checked_add(1))?;
    out.push(FACT_VERSION);
    out.extend_from_slice(text.as_bytes());
    Ok(out)
}

/// An empty buffer of exactly `len` bytes' capacity: a length that overflows (`None`) or
/// that this platform cannot allocate is the memory refusal, never a panic.
fn buffer(len: Option<u64>) -> Result<Vec<u8>> {
    let refused = || {
        StoreError::BudgetExceeded(kaban_core::query_budget::BudgetExceeded {
            limit: kaban_core::query_budget::Limit::Memory,
            value: len.unwrap_or(u64::MAX),
        })
    };
    let mut out = Vec::new();
    out.try_reserve_exact(
        len.and_then(|l| usize::try_from(l).ok())
            .ok_or_else(refused)?,
    )
    .map_err(|_| refused())?;
    Ok(out)
}

/// Decode a text fact ([`SNIPPET`], [`RAW`], [`LANGUAGE`]).
///
/// # Errors
/// [`CodeRefused::FactFormat`] for another version or text that is not UTF-8.
pub(crate) fn decode_text(bytes: &[u8]) -> Result<&str> {
    let [FACT_VERSION, text @ ..] = bytes else {
        return Err(CodeRefused::FactFormat.into());
    };
    std::str::from_utf8(text).map_err(|_| CodeRefused::FactFormat.into())
}

/// A [`MEMBERS`] fact: the version, the count, the local ids in order; `budget` is polled
/// every 1024 ids.
fn encode_members(members: &BTreeSet<LocalId>, budget: &QueryBudget) -> Result<Vec<u8>> {
    let count = u32::try_from(members.len()).map_err(|_| CodeRefused::TooLarge)?;
    let mut out = buffer(
        u64::from(count)
            .checked_mul(4)
            .and_then(|b| b.checked_add(5)),
    )?;
    out.push(FACT_VERSION);
    out.extend_from_slice(&count.to_le_bytes());
    for (i, m) in members.iter().enumerate() {
        if i % 1024 == 1023 {
            budget.check()?;
        }
        out.extend_from_slice(&m.0.to_le_bytes());
    }
    Ok(out)
}

/// Decode a [`MEMBERS`] fact lazily, once its length is validated.
///
/// # Errors
/// [`CodeRefused::FactFormat`] for another version or a length its count does not match.
pub(crate) fn decode_members(bytes: &[u8]) -> Result<impl Iterator<Item = LocalId> + '_> {
    let [FACT_VERSION, rest @ ..] = bytes else {
        return Err(CodeRefused::FactFormat.into());
    };
    let (count, body) = rest.split_at_checked(4).ok_or(CodeRefused::FactFormat)?;
    if usize::try_from(word(count, 0))
        .ok()
        .and_then(|c| c.checked_mul(4))
        != Some(body.len())
    {
        return Err(CodeRefused::FactFormat.into());
    }
    Ok(body
        .as_chunks::<4>()
        .0
        .iter()
        .map(|m| LocalId(u32::from_le_bytes(*m))))
}

/// A [`SYMBOL`] fact: the name's length, the name, the label.
fn encode_symbol(name: &str, label: &str) -> Result<Vec<u8>> {
    let len = u32::try_from(name.len()).map_err(|_| CodeRefused::TooLarge)?;
    let mut out = buffer(
        5_u64
            .checked_add(name.len() as u64)
            .and_then(|n| n.checked_add(label.len() as u64)),
    )?;
    out.push(FACT_VERSION);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(label.as_bytes());
    Ok(out)
}

/// Decode a [`SYMBOL`] fact: the name and the label.
///
/// # Errors
/// [`CodeRefused::FactFormat`] for another version, a short fact or text that is not UTF-8.
pub(crate) fn decode_symbol(bytes: &[u8]) -> Result<(&str, &str)> {
    let [FACT_VERSION, rest @ ..] = bytes else {
        return Err(CodeRefused::FactFormat.into());
    };
    let (len, text) = rest.split_at_checked(4).ok_or(CodeRefused::FactFormat)?;
    let len = usize::try_from(word(len, 0)).map_err(|_| CodeRefused::FactFormat)?;
    let (name, label) = text.split_at_checked(len).ok_or(CodeRefused::FactFormat)?;
    match (std::str::from_utf8(name), std::str::from_utf8(label)) {
        (Ok(name), Ok(label)) => Ok((name, label)),
        _ => Err(CodeRefused::FactFormat.into()),
    }
}

/// The little-endian word at `at` (0 past the end: callers check the length first).
fn word(bytes: &[u8], at: usize) -> u32 {
    bytes
        .get(at..at + 4)
        .and_then(|w| <[u8; 4]>::try_from(w).ok())
        .map_or(0, u32::from_le_bytes)
}

/// The range at `at`: four words.
fn range_at(bytes: &[u8], at: usize) -> CodeRange {
    CodeRange {
        sl: word(bytes, at),
        sc: word(bytes, at + 4),
        el: word(bytes, at + 8),
        ec: word(bytes, at + 12),
    }
}

/// A range's four words; an absent range writes zeros (its flag says so).
fn put_range(out: &mut Vec<u8>, r: Option<CodeRange>) {
    let r = r.map_or([0; 4], |r| [r.sl, r.sc, r.el, r.ec]);
    for v in r {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// One node of the input in local ids, with its facts encoded (by [`FACT_KEYS`]).
struct Resolved {
    node: LocalId,
    facts: [Option<Vec<u8>>; FACT_KEYS.len()],
}

/// A removed node: its row's kind and stable key, and a symbol's name and label at the
/// parent view.
struct Prior {
    kind: String,
    key: String,
    symbol: Option<(String, String)>,
}

/// The input in local ids: what `code@C` holds.
struct Child {
    nodes: Vec<Resolved>,
    edges: BTreeMap<(LocalId, RelId, LocalId), i64>,
}

impl CodeClass {
    /// The class every writer catalog registers (`super::classes`).
    pub(crate) fn new() -> Self {
        Self
    }

    /// Import `input` in the writer transaction `txn` (workspace `ws`, database file `db`):
    /// bind the project to the input's repository, upsert every node's row through `upsert`
    /// (keyed by kind and stable key), then publish `code@<commit>` over the parent's live view,
    /// leaving the parent's chain as it was, with the input's meta stored for the view. A
    /// commit whose view is live is a no-op (no row is written: a replay never moves a row
    /// back) that returns the view's stored meta, refused from another workspace than the one
    /// that imported it; one marked `needs_reimport` is published afresh. A live view or parent of an older fact format is refused ([`current_facts`]).
    ///
    /// # Errors
    /// [`CodeRefused`] by name; the upsert's, the budget's, the container's and SQLite's errors.
    pub(crate) fn import(
        catalog: &Catalog,
        db: &Path,
        txn: &mut Txn<'_>,
        ws: &str,
        input: &CodeLayerInput,
        upsert: &mut dyn FnMut(&Connection, &NodeId, &NewNode, &QueryBudget) -> Result<i64>,
        hold: Option<Arc<MaintenanceHold>>,
    ) -> Result<Option<BTreeMap<String, String>>> {
        if catalog.container.is_none() {
            return Err(CodeRefused::NoContainer.into());
        }
        if input.parent.as_ref() == Some(&input.commit) {
            return Err(CodeRefused::SelfParent.into());
        }
        // the maintenance memory, under the import's own deadline (`code_import_deadline_ms`)
        let deadline = Duration::from_millis(catalog.config().code_import_deadline_ms);
        let budget = QueryBudget::new(catalog.maintenance_budget().memory_bytes, Some(deadline));
        // held until the view is published; taken before any copy of the input
        let mut lease = budget.reserve(import_bytes(input, ws, &budget)?)?;
        for (k, _) in &input.meta {
            budget.check()?;
            if k.starts_with("import:") {
                return Err(CodeRefused::ReservedMeta.into());
            }
        }
        bind_repository(txn.conn(), &input.repo)?;
        let view = ViewName::Code(input.commit.clone());
        if view_state(txn.conn(), &view)?.as_deref() == Some("live") {
            current_facts(txn.conn(), &view)?;
            if view_info(txn.conn(), &view, |_, by| Ok(by == ws))? == Some(false) {
                return Err(CodeRefused::WorkspaceMismatch.into());
            }
            return stored_meta(txn.conn(), &view, &budget).map(Some);
        }
        // a parent that is not imported (or not live) makes the commit a base
        let parent = match &input.parent {
            Some(p) => {
                let p = ViewName::Code(p.clone());
                if view_state(txn.conn(), &p)?.as_deref() == Some("live") {
                    current_facts(txn.conn(), &p)?;
                    Some(p)
                } else {
                    None
                }
            }
            None => None,
        };
        let reader =
            Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).sql()?;
        let (class, bytes, chain, report) =
            catalog.with_snapshot(&reader, &budget, |tx, pin| {
                // a view not yet published loads empty: its relation dictionary serves a base
                let source = parent.as_ref().unwrap_or(&view);
                let loaded = load_view(tx, pin, source, CLASSES, &budget)?;
                let graph = parent.as_ref().map(|_| loaded.view(&budget)).transpose()?;
                // the snapshot predates the rows written here
                let in_parent = |n: LocalId| graph.as_ref().is_some_and(|g| g.contains(n));
                let rids = upsert_rows(txn.conn(), ws, input, upsert, in_parent, &budget)?;
                let child = resolve(input, &rids, |rel| loaded.rel_id(rel), &budget)?;
                let chain = chain_ids(pin, tx, source, &mut lease)?;
                let Some(graph) = graph else {
                    let records = base_records(child, &budget)?;
                    let report = report(input, &rids, None, |_| Ok(None), &budget)?;
                    budget.check()?;
                    let bytes = build_base(&records, 0, &budget).map_err(graph_error)?;
                    budget.check()?;
                    return Ok((ExtentClass::CodeBase, bytes, chain, report));
                };
                let records = diff(&graph, child, &mut lease, &budget)?;
                // a removed node's kind and key from its row (both fixed per row), a symbol's
                // name and label from the parent view (a row holds only its latest ones); the
                // row's byte lengths (read without its values) are reserved before SQLite
                // reads the values
                let mut sized = tx
                    .prepare(
                        "SELECT octet_length(kind) + octet_length(dup_key) FROM node
                         WHERE rid = ?1 AND workspace_id = ?2 AND dup_key IS NOT NULL
                           AND lifecycle <> 'purged'",
                    )
                    .sql()?;
                let mut stmt = tx
                    .prepare("SELECT kind, dup_key FROM node WHERE rid = ?1")
                    .sql()?;
                let symbol = CodeKind::Symbol.stored();
                let removed = |node: LocalId| {
                    let Some(stored) = sized
                        .query_row(rusqlite::params![node.0, ws], |r| r.get::<_, i64>(0))
                        .optional()
                        .sql()?
                    else {
                        return Ok(None);
                    };
                    let _read = budget.reserve(u64::try_from(stored).unwrap_or(u64::MAX))?;
                    let mut rows = stmt.query([node.0]).sql()?;
                    let Some(r) = rows.next().sql()? else {
                        return Ok(None);
                    };
                    let text = |i: usize| -> Result<&str> {
                        r.get_ref(i)
                            .sql()?
                            .as_str()
                            .map_err(|e| StoreError::Backend {
                                source: BackendSource::new(e),
                            })
                    };
                    let (kind, key) = (text(0)?, text(1)?);
                    let named = if kind == symbol {
                        let fact = graph.fact(node, SYMBOL).ok_or(CodeRefused::Reimport)?;
                        Some(decode_symbol(fact)?)
                    } else {
                        None
                    };
                    // the parent's side, charged before the copies (its node in `diff`)
                    let (name, label) = named.unwrap_or_default();
                    let mut prior_bytes = 0_u64;
                    for text in [kind, key, name, label] {
                        prior_bytes =
                            prior_bytes.saturating_add(text_bytes(text, &budget)?.total());
                    }
                    charge(&mut lease, prior_bytes)?;
                    Ok(Some(Prior {
                        kind: kind.to_owned(),
                        key: key.to_owned(),
                        symbol: named.map(|(n, l)| (n.to_owned(), l.to_owned())),
                    }))
                };
                let report = report(input, &rids, Some(&records), removed, &budget)?;
                budget.check()?;
                let bytes = seal(&graph, &records, &budget).map_err(graph_error)?;
                budget.check()?;
                Ok((ExtentClass::CodeLayer, bytes, chain, report))
            })?;
        let conn = txn.conn();
        let name = view.to_string();
        conn.execute("DELETE FROM cat_view_extent WHERE view = ?1", [&name])
            .sql()?;
        conn.execute(
            "INSERT INTO cat_view(name, parent, state) VALUES (?1, ?2, 'live')
             ON CONFLICT(name) DO UPDATE SET parent = excluded.parent, state = 'live'",
            rusqlite::params![name, parent.as_ref().map(ToString::to_string)],
        )
        .sql()?;
        if let Some(p) = &parent {
            if !same_chain(conn, p, &chain, &budget)? {
                return Err(CodeRefused::ParentChanged.into());
            }
            conn.execute(
                "INSERT INTO cat_view_extent(view, position, extent_id)
                 SELECT ?1, position, extent_id FROM cat_view_extent WHERE view = ?2",
                rusqlite::params![name, p.to_string()],
            )
            .sql()?;
        }
        // the producer's keys never collide with the report's (`import:` is refused above)
        let mut meta = BTreeMap::new();
        for (k, v) in input.meta.iter().chain(&report) {
            budget.check()?;
            meta.insert(k.as_str(), v.as_str());
        }
        let meta = json(Some(&budget), |out| serde_json::to_writer(out, &meta))?;
        conn.execute(
            "INSERT INTO cat_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![meta_key(&view), meta],
        )
        .sql()?;
        conn.execute(
            "INSERT INTO cat_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![view_key(&view), format!("{}:{ws}", input.committed_at_ms)],
        )
        .sql()?;
        conn.execute(
            "INSERT INTO cat_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![facts_key(&view), FACT_VERSION],
        )
        .sql()?;
        let extent = super::kbx::append(&catalog.kbx, class, &bytes, hold)?;
        // a refusal here leaves the appended extent unpublished, as a crash would
        budget.check()?;
        txn.publish(extent, std::slice::from_ref(&view))?;
        drop(lease);
        Ok(None)
    }
}

/// The meta stored for the live code view `view` ([`meta_key`]; empty when none), its stored
/// length reserved on `budget` twice (the read text and its parse) before either copy.
fn stored_meta(
    conn: &Connection,
    view: &ViewName,
    budget: &QueryBudget,
) -> Result<BTreeMap<String, String>> {
    let key = meta_key(view);
    let len: Option<i64> = conn
        .query_row(
            "SELECT octet_length(value) FROM cat_meta WHERE key = ?1",
            [&key],
            |r| r.get(0),
        )
        .optional()
        .sql()?;
    let Some(len) = len else {
        return Ok(BTreeMap::new());
    };
    let _held = budget.reserve(u64::try_from(len).unwrap_or(u64::MAX).saturating_mul(2))?;
    let stored: String = conn
        .query_row("SELECT value FROM cat_meta WHERE key = ?1", [&key], |r| {
            r.get(0)
        })
        .sql()?;
    serde_json::from_str(&stored).map_err(|e| StoreError::Backend {
        source: BackendSource::new(e),
    })
}

/// How many raw copies of an input text an import holds to its end (see [`text_bytes`]).
const RAW_COPIES: u64 = 4;
/// How many raw copies of an input text its row holds while it is written (see
/// [`text_bytes`]).
const ROW_RAW_COPIES: u64 = 8;
/// How many copies of a text as a JSON string an import holds to its end (see
/// [`text_bytes`]).
const ESCAPED_COPIES: u64 = 1;
/// How many copies of a text as a JSON string its row holds while it is written (see
/// [`text_bytes`]).
const ROW_ESCAPED_COPIES: u64 = 4;
/// How many copies of a text's JSON string escaped again an import can hold (see
/// [`text_bytes`]).
const ESCAPED_TWICE_COPIES: u64 = 3;
/// How many copies of a snippet an import holds: its fact, the extent encoder's section (its
/// capacity twice) and the extent bytes.
const SNIPPET_COPIES: u64 = 4;
/// Bytes per node of an import: its lookup tables, records and report entries, its seven
/// fact buffers' allocations, its entry in its file's member set and [`MEMBERS`] (the fact,
/// the encoder's section twice and the extent), and the extent encoder's working set for a
/// node and seven facts (the graph's measured 300 B a record). With [`EDGE_BYTES`] this keeps
/// a measured base import (73,421 nodes, 398,006 edges, 305 MiB of growth) at about twice its
/// growth.
const NODE_BYTES: u64 = 1536;
/// How many copies of a kept row's stored props reading its first-seen commit holds, reserved
/// before the read: the stored JSON, SQLite's parse, the extracted text and its copy into Rust
/// (each at most the props' length).
const PROPS_READ_COPIES: u64 = 4;
/// Bytes per edge of an import, and per tombstone of a removed node's edge: its lookup
/// tables, records, the seal's tombstone vectors and encoder working set.
const EDGE_BYTES: u64 = 256;
/// Bytes per occurrence of an import: its encoded fact, the encoder's section (its capacity
/// twice) and the extent bytes.
const OCCURRENCE_BYTES: u64 = 4 * Occurrence::BYTES as u64;
/// Bytes of every import whatever its size: the report, the meta map, statements and an
/// empty extent.
const IMPORT_BYTES: u64 = 64 << 10;

/// What an import of `input` by workspace `ws` holds live at its peak, reserved on the
/// maintenance budget before any copy of the input and held through append and publish:
/// [`text_bytes`] of every text but a snippet (repository, workspace, meta, and each node's
/// key, name, label, path, signature, doc, raw symbol and language; of the nodes' row copies
/// only the largest row's, as rows are written one at a time), [`SNIPPET_COPIES`] times
/// every snippet, [`NODE_BYTES`] a node, [`OCCURRENCE_BYTES`] an occurrence, [`EDGE_BYTES`] an
/// edge and [`IMPORT_BYTES`].
///
/// The parent's side grows with the parent and is charged before it is copied: a removed
/// node [`NODE_BYTES`], [`EDGE_BYTES`] per incident edge and [`text_bytes`] of its kind, key,
/// name and label (its stored bytes reserved before they are read); the chain's ids; a kept
/// row's stored props [`PROPS_READ_COPIES`] times while its first-seen commit is read. The
/// seal reserves the chain's unions of touched nodes itself.
///
/// # Errors
/// The budget's refusal (polled per text and every 64 KiB of its JSON).
fn import_bytes(input: &CodeLayerInput, ws: &str, budget: &QueryBudget) -> Result<u64> {
    let mut text = text_bytes(&input.repo, budget)?
        .total()
        .saturating_add(text_bytes(ws, budget)?.total());
    let (mut snippets, mut occurrences, mut largest_row) = (0_u64, 0_u64, 0_u64);
    for (k, v) in &input.meta {
        text = text
            .saturating_add(text_bytes(k, budget)?.total())
            .saturating_add(text_bytes(v, budget)?.total());
    }
    for n in &input.nodes {
        let fields = [Some(&n.key), Some(&n.name), Some(&n.label), n.path.as_ref()];
        let more = [
            n.signature.as_ref(),
            n.doc.as_ref(),
            n.raw.as_ref(),
            n.language.as_ref(),
        ];
        let mut row = 0_u64;
        for field in fields.into_iter().chain(more).flatten() {
            let bytes = text_bytes(field, budget)?;
            text = text.saturating_add(bytes.held);
            row = row.saturating_add(bytes.row);
        }
        largest_row = largest_row.max(row);
        snippets = snippets.saturating_add(n.snippet.as_deref().map_or(0, |s| s.len() as u64));
        occurrences = occurrences.saturating_add(n.occurrences.len() as u64);
    }
    Ok(text
        .saturating_add(largest_row)
        .saturating_add(SNIPPET_COPIES.saturating_mul(snippets))
        .saturating_add(NODE_BYTES.saturating_mul(input.nodes.len() as u64))
        .saturating_add(OCCURRENCE_BYTES.saturating_mul(occurrences))
        .saturating_add(EDGE_BYTES.saturating_mul(input.edges.len() as u64))
        .saturating_add(IMPORT_BYTES))
}

/// The bytes an import can hold of one input text.
#[derive(Clone, Copy)]
struct TextBytes {
    /// Held to the import's end.
    held: u64,
    /// Held by the text's row while it is written, freed before the next row.
    row: u64,
}

impl TextBytes {
    fn total(self) -> u64 {
        self.held.saturating_add(self.row)
    }
}

/// The bytes an import can hold of `text`, from its exact lengths raw, as a JSON string
/// (the writer's escaping) and as that string escaped again:
/// - [`ROW_RAW_COPIES`]: a row's props value, text and `dup_key`, the content hash's input,
///   the stored body, SQLite's bound, record and index copies;
/// - [`RAW_COPIES`]: a name's or label's fact, the encoder's section (its capacity twice) and
///   the extent;
/// - [`ROW_ESCAPED_COPIES`]: the props JSON, the hash input and SQLite's bound and record
///   copies of it;
/// - [`ESCAPED_COPIES`]: a key in the report's lists, a meta pair in the meta JSON;
/// - [`ESCAPED_TWICE_COPIES`]: a reported key inside the meta JSON and SQLite's bound and
///   record copies of it.
///
/// # Errors
/// The budget's refusal (polled before the text and every 64 KiB of the text and its JSON).
fn text_bytes(text: &str, budget: &QueryBudget) -> Result<TextBytes> {
    budget.check()?;
    let once = written(Some(budget), None, |out| serde_json::to_writer(out, text))?.len;
    // the JSON has no control character left: escaped again, each quote and backslash doubles
    let mut doubled = 2_u64;
    for chunk in text.as_bytes().chunks(POLL_BYTES) {
        budget.check()?;
        for &b in chunk {
            doubled = doubled.saturating_add(match b {
                b'"' | b'\\' => 2,
                0..0x20 => 1,
                _ => 0,
            });
        }
    }
    let raw = text.len() as u64;
    Ok(TextBytes {
        held: RAW_COPIES
            .saturating_mul(raw)
            .saturating_add(ESCAPED_COPIES.saturating_mul(once))
            .saturating_add(ESCAPED_TWICE_COPIES.saturating_mul(once.saturating_add(doubled))),
        row: ROW_RAW_COPIES
            .saturating_mul(raw)
            .saturating_add(ROW_ESCAPED_COPIES.saturating_mul(once)),
    })
}

/// The `cat_meta` key of a code view's meta (Q4: the producer's policy, coverage and counts,
/// and the import report), a JSON object of text values.
pub(crate) fn meta_key(view: &(impl std::fmt::Display + ?Sized)) -> String {
    format!("code_meta:{view}")
}

/// The `cat_meta` key of the fact version ([`FACT_VERSION`]) a code view was written in: a
/// fold copies the facts, so the version holds for the folded view too.
fn facts_key(view: &(impl std::fmt::Display + ?Sized)) -> String {
    format!("code_facts:{view}")
}

/// Refuse `view` ([`CodeRefused::Reimport`]) unless it was written in this build's
/// [`FACT_VERSION`] (a view of an older build stored none): a replay never rebuilds a live
/// view, a child never layers over an older one, and a file query never reads an older
/// view's missing membership as none.
pub(crate) fn current_facts(conn: &Connection, view: &ViewName) -> Result<()> {
    let current: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM cat_meta WHERE key = ?1 AND value = ?2)",
            rusqlite::params![facts_key(view), FACT_VERSION],
            |r| r.get(0),
        )
        .sql()?;
    if current {
        Ok(())
    } else {
        Err(CodeRefused::Reimport.into())
    }
}

/// Drop the `cat_meta` keys of the code view named `view` (its meta, commit time and fact
/// version) in the writer transaction on `conn`: a dropped view keeps none of them.
///
/// # Errors
/// SQLite errors.
pub(super) fn drop_meta(conn: &Connection, view: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM cat_meta WHERE key IN (?1, ?2, ?3)",
        [meta_key(view), view_key(view), facts_key(view)],
    )
    .sql()
    .map(|_| ())
}

/// Drop the stable key of the purged row `rid` from every code view's import report
/// (`import:new_keys` and `import:rekeyed_keys`, a pair naming it dropped whole, and their
/// counts) in the purge's transaction on `conn`, before the row loses its key: a purge leaves
/// no key a view reports (KER-05). A row that is no symbol or file changes nothing.
///
/// # Errors
/// SQLite errors.
pub(crate) fn scrub_reports(conn: &Connection, rid: i64) -> Result<()> {
    let key: Option<Option<String>> = conn
        .query_row(
            "SELECT dup_key FROM node WHERE rid = ?1 AND kind IN (?2, ?3)",
            rusqlite::params![rid, CodeKind::Symbol.stored(), CodeKind::File.stored()],
            |r| r.get(0),
        )
        .optional()
        .sql()?;
    let Some(key) = key.flatten() else {
        return Ok(());
    };
    // a list is text holding a JSON array: `'' ||` keeps the rewrite a JSON string
    conn.execute(
        r#"UPDATE cat_meta SET value = json_set(value,
             '$."import:new_keys"', '' || (SELECT json_group_array(j.value ORDER BY j.key)
               FROM json_each(cat_meta.value ->> '$."import:new_keys"') AS j
               WHERE j.value IS NOT ?1),
             '$."import:new"', '' || (SELECT count(*)
               FROM json_each(cat_meta.value ->> '$."import:new_keys"') AS j
               WHERE j.value IS NOT ?1))
           WHERE substr(key, 1, 10) = 'code_meta:'
             AND EXISTS (SELECT 1 FROM json_each(cat_meta.value ->> '$."import:new_keys"') AS j
                         WHERE j.value = ?1)"#,
        [&key],
    )
    .sql()?;
    conn.execute(
        r#"UPDATE cat_meta SET value = json_set(value,
             '$."import:rekeyed_keys"', '' || (SELECT json_group_array(json(j.value) ORDER BY j.key)
               FROM json_each(cat_meta.value ->> '$."import:rekeyed_keys"') AS j
               WHERE ?1 NOT IN (j.value ->> 0, j.value ->> 1)),
             '$."import:rekeyed"', '' || (SELECT count(*)
               FROM json_each(cat_meta.value ->> '$."import:rekeyed_keys"') AS j
               WHERE ?1 NOT IN (j.value ->> 0, j.value ->> 1)))
           WHERE substr(key, 1, 10) = 'code_meta:'
             AND EXISTS (SELECT 1 FROM json_each(cat_meta.value ->> '$."import:rekeyed_keys"') AS j
                         WHERE ?1 IN (j.value ->> 0, j.value ->> 1))"#,
        [&key],
    )
    .sql()?;
    Ok(())
}

/// Drop every live code view in `txn` ([`super::views::drop_view`], PC-6): its facts are not in
/// the rows, so a rebuild cannot restore it, whatever its fact version; `doctor` lists it for
/// re-import.
///
/// # Errors
/// SQLite errors.
pub(super) fn drop_views(txn: &mut Txn<'_>) -> Result<()> {
    let views: Vec<String> = {
        let mut stmt = txn
            .conn()
            .prepare("SELECT name FROM cat_view WHERE state = 'live' AND name != 'main'")
            .sql()?;
        let rows = stmt.query_map([], |r| r.get(0)).sql()?;
        rows.collect::<rusqlite::Result<_>>().sql()?
    };
    views
        .iter()
        .try_for_each(|view| super::views::drop_view(txn, view))
}

/// The `cat_meta` key of a code view's commit time and importing workspace, stored as
/// `<committed_at_ms>:<workspace>` (text whatever the workspace id looks like).
pub(crate) fn view_key(view: &(impl std::fmt::Display + ?Sized)) -> String {
    format!("code_view:{view}")
}

/// `f` of the commit time (epoch milliseconds) and the importing workspace of `view`, read in
/// the pin's transaction `rows` and borrowed from the stored value (no copy); `None` for a
/// view without them.
///
/// # Errors
/// SQLite errors and `f`'s.
pub(crate) fn view_info<T>(
    rows: &Connection,
    view: &ViewName,
    f: impl FnOnce(i64, &str) -> Result<T>,
) -> Result<Option<T>> {
    let mut stmt = rows
        .prepare_cached("SELECT value FROM main.cat_meta WHERE key = ?1")
        .sql()?;
    let mut found = stmt.query([view_key(view)]).sql()?;
    let Some(row) = found.next().sql()? else {
        return Ok(None);
    };
    let value = row.get_ref(0).sql()?.as_str().ok();
    let Some((at, ws)) = value.and_then(|v| v.split_once(':')) else {
        return Ok(None);
    };
    at.parse().ok().map(|at| f(at, ws)).transpose()
}

/// The import report (COD-04), locals excluded: the keys new at the commit and the rekeyed
/// pairs (a removed and a new symbol of one name and label, each the only one with them among
/// the removed and the new; a file is new or removed, never paired), then the other removed
/// keys by count. A base (no imported parent) reports every key as new, in input order, and
/// none rekeyed (`import:new_keys`, `import:rekeyed_keys`: JSON arrays). A removed node comes
/// from `removed_row` (one call per removed node). Its copies are in the import's reservation
/// ([`import_bytes`]).
fn report<'a>(
    input: &'a CodeLayerInput,
    rids: &HashMap<&'a str, LocalId>,
    records: Option<&Records>,
    mut removed_row: impl FnMut(LocalId) -> Result<Option<Prior>>,
    budget: &QueryBudget,
) -> Result<Vec<(String, String)>> {
    /// A key's kind, and a symbol's name and label.
    type Group<'a> = (&'a str, Option<(&'a str, &'a str)>);
    let counted = |k: &str, n: usize| (k.to_owned(), n.to_string());
    let Some(records) = records else {
        let mut keys = Vec::with_capacity(input.nodes.len());
        for n in &input.nodes {
            budget.check()?;
            if n.kind != CodeKind::Local {
                keys.push(n.key.as_str());
            }
        }
        let new_keys = json(Some(budget), |out| serde_json::to_writer(out, &keys))?;
        let report = vec![
            counted("import:new", keys.len()),
            ("import:new_keys".into(), new_keys),
            counted("import:rekeyed", 0),
            ("import:rekeyed_keys".into(), "[]".into()),
            counted("import:removed", 0),
        ];
        return Ok(report);
    };
    let mut by_rid: HashMap<LocalId, &CodeNode> = HashMap::with_capacity(input.nodes.len());
    for n in &input.nodes {
        budget.check()?;
        if let Some(&r) = rids.get(n.key.as_str()) {
            by_rid.insert(r, n);
        }
    }
    let (mut adds, mut removals) = (0_usize, 0_usize);
    for op in &records.nodes {
        budget.check()?;
        match op.kind {
            OpKind::Add => adds = adds.saturating_add(1),
            OpKind::Remove => removals = removals.saturating_add(1),
        }
    }
    let mut gone = Vec::with_capacity(removals);
    for op in &records.nodes {
        budget.check()?;
        if op.kind == OpKind::Remove
            && let Some(p) = removed_row(op.node)?
        {
            gone.push(p);
        }
    }
    let mut added: BTreeMap<Group<'_>, Vec<&str>> = BTreeMap::new();
    let mut removed: BTreeMap<Group<'_>, Vec<&str>> = BTreeMap::new();
    let local = CodeKind::Local.stored();
    for op in &records.nodes {
        budget.check()?;
        if op.kind != OpKind::Add {
            continue;
        }
        if let Some(n) = by_rid.get(&op.node).filter(|n| n.kind != CodeKind::Local) {
            let symbol =
                (n.kind == CodeKind::Symbol).then_some((n.name.as_str(), n.label.as_str()));
            added
                .entry((n.kind.stored(), symbol))
                .or_default()
                .push(&n.key);
        }
    }
    for p in &gone {
        budget.check()?;
        if p.kind == local {
            continue;
        }
        let symbol = p.symbol.as_ref().map(|(n, l)| (n.as_str(), l.as_str()));
        removed
            .entry((p.kind.as_str(), symbol))
            .or_default()
            .push(&p.key);
    }
    let mut new_keys = Vec::with_capacity(adds);
    let mut rekeyed = Vec::with_capacity(adds.min(gone.len()));
    for (group, keys) in &added {
        budget.check()?;
        match (keys.as_slice(), removed.get(group).map(Vec::as_slice)) {
            ([new], Some([old])) if group.1.is_some() => rekeyed.push([*old, *new]),
            _ => {
                for k in keys {
                    budget.check()?;
                    new_keys.push(*k);
                }
            }
        }
    }
    let mut listed = 0_usize;
    for keys in removed.values() {
        budget.check()?;
        listed = listed.saturating_add(keys.len());
    }
    let removed = listed.saturating_sub(rekeyed.len());
    let new_list = json(Some(budget), |out| serde_json::to_writer(out, &new_keys))?;
    let rekeyed_list = json(Some(budget), |out| serde_json::to_writer(out, &rekeyed))?;
    let report = vec![
        counted("import:new", new_keys.len()),
        ("import:new_keys".into(), new_list),
        counted("import:rekeyed", rekeyed.len()),
        ("import:rekeyed_keys".into(), rekeyed_list),
        counted("import:removed", removed),
    ];
    Ok(report)
}

/// How many bytes a JSON write produces between two budget polls.
const POLL_BYTES: usize = 1 << 16;

/// A JSON output (`None`: only its length counted) that polls `budget` (if any) every
/// [`POLL_BYTES`]; the first refusal is kept for the caller.
pub(crate) struct Polled<'b> {
    out: Option<Vec<u8>>,
    len: u64,
    budget: Option<&'b QueryBudget>,
    refused: Option<StoreError>,
}

impl std::io::Write for Polled<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // up to the next poll (`write_all` writes the rest)
        let into = usize::try_from(self.len % POLL_BYTES as u64).unwrap_or_default();
        let n = buf.len().min(POLL_BYTES - into);
        if let Some(out) = &mut self.out {
            out.extend_from_slice(&buf[..n]);
        }
        self.len = self
            .len
            .checked_add(n as u64)
            .ok_or_else(|| std::io::Error::other("the output length overflows"))?;
        if self.len.is_multiple_of(POLL_BYTES as u64)
            && let Some(Err(e)) = self.budget.map(QueryBudget::check)
        {
            self.refused = Some(e.into());
            return Err(std::io::Error::other("the budget refused the output"));
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The JSON `write` produces, polling `budget` (if any) as it is written: sized by a first
/// pass, then written into a buffer of exactly that length (a written-once text never grows
/// by doubling; an import's JSON is in its reservation, [`import_bytes`]). A single string's
/// scan for escapes runs between two polls: an import's longest is bounded by its
/// reservation.
///
/// # Errors
/// The budget's refusal; `write`'s.
pub(crate) fn json(
    budget: Option<&QueryBudget>,
    write: impl Fn(&mut Polled<'_>) -> serde_json::Result<()>,
) -> Result<String> {
    let len = written(budget, None, &write)?.len;
    // a length this platform cannot allocate is refused before any allocation
    let out = written(budget, Some(buffer(Some(len))?), &write)?
        .out
        .unwrap_or_default();
    // serde_json writes UTF-8
    String::from_utf8(out).map_err(|e| StoreError::Backend {
        source: BackendSource::new(e),
    })
}

/// One pass of `write` into `out` (`None`: only its length counted), polling `budget`.
fn written<'b>(
    budget: Option<&'b QueryBudget>,
    out: Option<Vec<u8>>,
    write: impl Fn(&mut Polled<'b>) -> serde_json::Result<()>,
) -> Result<Polled<'b>> {
    let mut w = Polled {
        out,
        len: 0,
        budget,
        refused: None,
    };
    match write(&mut w) {
        Ok(()) => Ok(w),
        Err(e) => Err(w.refused.take().unwrap_or_else(|| StoreError::Backend {
            source: BackendSource::new(e),
        })),
    }
}

fn view_state(conn: &Connection, view: &ViewName) -> Result<Option<String>> {
    conn.query_row(
        "SELECT state FROM cat_view WHERE name = ?1",
        [view.to_string()],
        |r| r.get(0),
    )
    .optional()
    .sql()
}

/// Record the project's repository on its first code import; refuse another one.
/// The value is stored as `repo:<repo>`, text whatever the repository id looks like (the
/// column's affinity would read a numeric id back as an integer). The stored value is never
/// copied out: SQLite compares it only when its byte length (read without the value) equals
/// the input's, which the import's reservation holds.
fn bind_repository(conn: &Connection, repo: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO cat_meta(key, value) VALUES ('code_repo', ?1) ON CONFLICT(key) DO NOTHING",
        [format!("repo:{repo}")],
    )
    .sql()?;
    if repository_is(conn, repo)? != Some(true) {
        return Err(CodeRefused::ForeignRepository.into());
    }
    Ok(())
}

/// Whether the project's repository (`cat_meta` `code_repo`) is `repo`; `None` before its first
/// code import. Compared in SQLite as [`bind_repository`] does, never copied out.
pub(crate) fn repository_is(conn: &Connection, repo: &str) -> Result<Option<bool>> {
    let repo = format!("repo:{repo}");
    conn.query_row(
        "SELECT CASE WHEN octet_length(value) = ?2 THEN value = ?1 ELSE 0 END
         FROM cat_meta WHERE key = 'code_repo'",
        rusqlite::params![repo, i64::try_from(repo.len()).unwrap_or(i64::MAX)],
        |r| r.get(0),
    )
    .optional()
    .sql()
}

/// Upsert every node's row: an existing row of the same kind and stable key keeps its id and
/// its first-seen commit, a new key gets a fresh id. Of several rows of a key, the one in the
/// parent view (`in_parent`) wins, else the lowest row id: a sibling's row would remove and
/// re-add the parent's node. Returns the local id of every key.
fn upsert_rows<'a>(
    conn: &Connection,
    ws: &str,
    input: &'a CodeLayerInput,
    upsert: &mut dyn FnMut(&Connection, &NodeId, &NewNode, &QueryBudget) -> Result<i64>,
    in_parent: impl Fn(LocalId) -> bool,
    budget: &QueryBudget,
) -> Result<HashMap<&'a str, LocalId>> {
    // the active rows (the partial dup_key index), then the archived or tombstoned ones, with
    // their props' byte length (read without the props). Without statistics SQLite prefers
    // node_scope (kind, lifecycle, workspace) for the active arm, a scan of every active row of
    // the kind per key: a base import turns quadratic. `+kind` keeps the kind off every index,
    // so the active arm takes the dup_key index without naming it (a database lacking it still
    // prepares). The few inactive rows keep node_scope.
    let mut known = conn
        .prepare(
            "SELECT rid, id, octet_length(props) FROM node
             WHERE workspace_id = ?1 AND dup_key = ?2 AND +kind = ?3 AND lifecycle = 'active'
             UNION ALL
             SELECT rid, id, octet_length(props) FROM node
             WHERE kind = ?3 AND lifecycle IN ('archived', 'tombstoned') AND workspace_id = ?1
               AND dup_key = ?2",
        )
        .sql()?;
    let mut first_of = conn
        .prepare("SELECT json_extract(props, '$.first_seen') FROM node WHERE rid = ?1")
        .sql()?;
    let view = ViewName::Code(input.commit.clone()).to_string();
    let mut index_name = conn
        .prepare("INSERT INTO cat_code_symbol(view, rid, name) VALUES (?1, ?2, ?3)")
        .sql()?;
    let mut rids = HashMap::with_capacity(input.nodes.len());
    for node in &input.nodes {
        budget.check()?;
        let mut found: Option<((bool, i64), NodeId, u64)> = None;
        let mut rows = known
            .query(rusqlite::params![ws, node.key, node.kind.stored()])
            .sql()?;
        while let Some(r) = rows.next().sql()? {
            budget.check()?;
            let rid: i64 = r.get(0).sql()?;
            let parents = local(rid).is_ok_and(&in_parent);
            let rank = (!parents, rid);
            if found.as_ref().is_none_or(|(best, _, _)| rank < *best) {
                let text = |i: usize| -> Result<Option<&str>> {
                    let v = r.get_ref(i).sql()?;
                    v.as_str_or_null().map_err(|e| StoreError::Backend {
                        source: BackendSource::new(e),
                    })
                };
                let id = NodeId::parse(text(1)?.unwrap_or_default()).map_err(|e| {
                    StoreError::Backend {
                        source: BackendSource::new(e),
                    }
                })?;
                let props = r.get::<_, Option<i64>>(2).sql()?.unwrap_or_default();
                found = Some((rank, id, u64::try_from(props).unwrap_or(u64::MAX)));
            }
            // a view holds one row of a key: none ranks above the parent's
            if parents {
                break;
            }
        }
        drop(rows);
        // a kept row's props are reserved before SQLite reads them, and the first-seen commit
        // read from them is charged as a text while it is written back
        let (id, first_seen, _read) = if let Some(((_, rid), id, props)) = found {
            let mut read = budget.reserve(PROPS_READ_COPIES.saturating_mul(props))?;
            let first: Option<String> = first_of.query_row([rid], |r| r.get(0)).sql()?;
            if let Some(first) = &first {
                charge(&mut read, text_bytes(first, budget)?.total())?;
            }
            (
                id,
                first.unwrap_or_else(|| input.commit.to_string()),
                Some(read),
            )
        } else {
            (NodeId::new(), input.commit.to_string(), None)
        };
        let rid = upsert(conn, &id, &row(node, &first_seen), budget)?;
        if rids.insert(node.key.as_str(), local(rid)?).is_some() {
            return Err(CodeRefused::DuplicateKey.into());
        }
        if node.kind == CodeKind::Symbol {
            index_name
                .execute(rusqlite::params![view, rid, node.name])
                .sql()?;
        }
    }
    Ok(rids)
}

/// The row of `node`: its text is its name, its props the kind's declared columns.
fn row(node: &CodeNode, first_seen: &str) -> NewNode {
    let mut props = serde_json::Map::new();
    let mut put = |k: &str, v: Option<&str>| {
        if let Some(v) = v {
            props.insert(k.to_owned(), serde_json::Value::String(v.to_owned()));
        }
    };
    put("key", Some(&node.key));
    put("path", node.path.as_deref());
    put("first_seen", Some(first_seen));
    put("name", Some(&node.name));
    if node.kind != CodeKind::File {
        put("label", Some(&node.label));
    }
    if node.kind == CodeKind::Symbol {
        put("signature", node.signature.as_deref());
        put("doc", node.doc.as_deref());
        props.insert("external".into(), i64::from(node.external).into());
    }
    let text = if node.name.is_empty() {
        node.key.clone()
    } else {
        node.name.clone()
    };
    NewNode {
        kind: node.kind.stored().to_owned(),
        text,
        props: Some(serde_json::Value::Object(props)),
        dup_key: Some(node.key.clone()),
        ..NewNode::default()
    }
}

fn local(rid: i64) -> Result<LocalId> {
    u32::try_from(rid)
        .map(LocalId)
        .map_err(|_| CodeRefused::LocalIdRange.into())
}

/// The input in local ids, with its facts encoded; an unknown endpoint refuses it.
fn resolve(
    input: &CodeLayerInput,
    rids: &HashMap<&str, LocalId>,
    rel: impl Fn(&str) -> Option<RelId>,
    budget: &QueryBudget,
) -> Result<Child> {
    let id = |key: &str| {
        rids.get(key)
            .copied()
            .ok_or_else(|| StoreError::from(CodeRefused::Dangling))
    };
    // each file's members in local id order, from the nodes' files (a file is not its own
    // member): ordered as they are collected, under the per-node poll
    let mut members: HashMap<LocalId, BTreeSet<LocalId>> = HashMap::new();
    for n in &input.nodes {
        budget.check()?;
        if let Some(file) = n.file.as_deref().filter(|f| *f != n.key) {
            members.entry(id(file)?).or_default().insert(id(&n.key)?);
        }
    }
    let mut nodes = Vec::with_capacity(input.nodes.len());
    for n in &input.nodes {
        budget.check()?;
        let node = id(&n.key)?;
        let definition = Definition {
            file: n.file.as_deref().map(id).transpose()?,
            def: n.def,
            enclosing: n.enclosing,
            roles: n.roles,
            is_test: n.is_test,
        };
        let occurrences = if n.occurrences.is_empty() {
            None
        } else {
            let count = u32::try_from(n.occurrences.len()).map_err(|_| CodeRefused::TooLarge)?;
            let bytes = n.occurrences.len().checked_mul(Occurrence::BYTES);
            let mut out = Vec::with_capacity(
                bytes
                    .and_then(|b| b.checked_add(5))
                    .ok_or(CodeRefused::TooLarge)?,
            );
            out.push(FACT_VERSION);
            out.extend_from_slice(&count.to_le_bytes());
            for (i, o) in n.occurrences.iter().enumerate() {
                if i % 1024 == 1023 {
                    budget.check()?;
                }
                out.extend_from_slice(&id(&o.file)?.0.to_le_bytes());
                put_range(&mut out, Some(o.range));
                out.extend_from_slice(&o.roles.to_le_bytes());
                let enclosing = o.enclosing.as_deref().map(id).transpose()?;
                out.extend_from_slice(&enclosing.map_or(0, |e| e.0).to_le_bytes());
            }
            Some(out)
        };
        let symbol = (n.kind == CodeKind::Symbol)
            .then(|| encode_symbol(&n.name, &n.label))
            .transpose()?;
        let in_file = members
            .remove(&node)
            .map(|m| encode_members(&m, budget))
            .transpose()?;
        nodes.push(Resolved {
            node,
            facts: [
                Some(definition.encode()),
                occurrences,
                n.snippet.as_deref().map(encode_text).transpose()?,
                symbol,
                n.raw.as_deref().map(encode_text).transpose()?,
                n.language.as_deref().map(encode_text).transpose()?,
                in_file,
            ],
        });
    }
    let mut edges = BTreeMap::new();
    for e in &input.edges {
        budget.check()?;
        let rel =
            rel(e.rel.stored()).ok_or_else(|| StoreError::UnknownRel(e.rel.stored().to_owned()))?;
        let weight = i64::from(e.weight).saturating_mul(1_000_000);
        edges.insert((id(&e.src)?, rel, id(&e.dst)?), weight);
    }
    Ok(Child { nodes, edges })
}

/// Every node, fact and edge of `child` added: a base's records (the facts moved, not copied).
///
/// # Errors
/// The budget's refusal.
fn base_records(child: Child, budget: &QueryBudget) -> Result<Records> {
    let mut r = Records::default();
    for n in child.nodes {
        budget.check()?;
        r.nodes.push(NodeOp {
            node: n.node,
            kind: OpKind::Add,
        });
        for (key, fact) in FACT_KEYS.iter().zip(n.facts) {
            if let Some(payload) = fact {
                r.facts.push(FactOp {
                    node: n.node,
                    key: *key,
                    kind: OpKind::Add,
                    payload,
                });
            }
        }
    }
    for (&(src, rel, dst), &weight) in &child.edges {
        budget.check()?;
        r.edges.push(EdgeOp {
            src,
            rel,
            dst,
            kind: OpKind::Add,
            attr: Attr { weight, ts: 0 },
        });
    }
    Ok(r)
}

/// The records that turn the parent's view into `child` (Wave 2 7.8, explicit removals): a
/// vanished node is removed (its edges and facts go with it), a cleared fact and a vanished
/// edge between surviving nodes are removed, a new or changed one is added; an edge whose
/// weight is unchanged keeps the parent's attributes. A fact is moved out of `child`, not
/// copied. The input's side is in the import's reservation ([`import_bytes`]); a removed
/// node with its incident edges, or a removed edge (the parent's side), is charged on
/// `lease` as it is found, before the seal.
///
/// # Errors
/// The budget's refusal; the parent view's errors.
fn diff(
    parent: &View<'_>,
    child: Child,
    lease: &mut BudgetLease,
    budget: &QueryBudget,
) -> Result<Records> {
    let mut r = Records::default();
    let mut present = HashSet::with_capacity(child.nodes.len());
    for n in &child.nodes {
        budget.check()?;
        present.insert(n.node);
    }
    for n in parent.nodes(budget) {
        let n = n.map_err(graph_error)?;
        if !present.contains(&n) {
            // the seal's tombstones: one per incident edge, both directions (a code view's
            // live edges join present nodes: a removal tombstones its edges)
            let mut incident = 0_u64;
            for e in parent.neighbours(n, &RelSelection::All, Direction::Both, budget) {
                e.map_err(graph_error)?;
                incident = incident.saturating_add(1);
            }
            charge(
                lease,
                EDGE_BYTES
                    .saturating_mul(incident)
                    .saturating_add(NODE_BYTES),
            )?;
            r.nodes.push(NodeOp {
                node: n,
                kind: OpKind::Remove,
            });
        }
    }
    let mut kept: HashMap<(LocalId, RelId, LocalId), i64> = HashMap::new();
    for n in child.nodes {
        budget.check()?;
        let had = parent.contains(n.node);
        if !had {
            r.nodes.push(NodeOp {
                node: n.node,
                kind: OpKind::Add,
            });
        }
        for (key, fact) in FACT_KEYS.iter().zip(n.facts) {
            let old = if had { parent.fact(n.node, *key) } else { None };
            let kind = match (old, &fact) {
                (Some(old), Some(new)) if old == new.as_slice() => continue,
                (_, Some(_)) => OpKind::Add,
                (Some(_), None) => OpKind::Remove,
                (None, None) => continue,
            };
            r.facts.push(FactOp {
                node: n.node,
                key: *key,
                kind,
                payload: fact.unwrap_or_default(),
            });
        }
        if !had {
            continue;
        }
        for e in parent.neighbours(n.node, &RelSelection::All, Direction::Out, budget) {
            let (dst, rel, attr) = e.map_err(graph_error)?;
            if !present.contains(&dst) {
                continue;
            }
            let edge = (n.node, rel, dst);
            if child.edges.contains_key(&edge) {
                kept.insert(edge, attr.weight);
            } else {
                charge(lease, EDGE_BYTES)?;
                r.edges.push(EdgeOp {
                    src: n.node,
                    rel,
                    dst,
                    kind: OpKind::Remove,
                    attr: Attr::default(),
                });
            }
        }
    }
    for (&(src, rel, dst), &weight) in &child.edges {
        budget.check()?;
        if kept.get(&(src, rel, dst)) != Some(&weight) {
            r.edges.push(EdgeOp {
                src,
                rel,
                dst,
                kind: OpKind::Add,
                attr: Attr { weight, ts: 0 },
            });
        }
    }
    Ok(r)
}

/// The fact rewrites that scrub the purged nodes `omit` (sorted) from the kept nodes of `view`
/// (Q10): each [`DEFINITION`], [`OCCURRENCES`] and [`MEMBERS`] fact that names one, rewritten
/// by [`scrub_fact`], its bytes held on `budget` (the leases) until the fold has run.
fn scrub(
    view: &View<'_>,
    omit: &[LocalId],
    budget: &QueryBudget,
) -> Result<(Records, Vec<BudgetLease>)> {
    let mut records = Records::default();
    let mut held = Vec::new();
    for n in view.nodes(budget) {
        let n = n.map_err(graph_error)?;
        if omit.binary_search(&n).is_ok() {
            continue;
        }
        for key in [DEFINITION, OCCURRENCES, MEMBERS] {
            let Some(fact) = view.fact(n, key) else {
                continue;
            };
            if let Some(payload) = scrub_fact(key, fact, omit, budget)? {
                held.push(budget.reserve(payload.len() as u64)?);
                records.facts.push(FactOp {
                    node: n,
                    key,
                    kind: OpKind::Add,
                    payload,
                });
            }
        }
    }
    Ok((records, held))
}

/// `fact`, a [`DEFINITION`], an [`OCCURRENCES`] or a [`MEMBERS`] fact, without the purged
/// nodes `omit` (sorted): a definition in a purged file loses the file and its ranges, an
/// occurrence in a purged file is dropped and one a purged node encloses loses its enclosing
/// node; a purged member is dropped. `None` when it names none of them. `budget` is polled
/// every [`SCRUB_POLL`] entries.
///
/// # Errors
/// [`CodeRefused::FactFormat`] for a fact of another version or length; the budget's refusal.
fn scrub_fact(
    key: u8,
    fact: &[u8],
    omit: &[LocalId],
    budget: &QueryBudget,
) -> Result<Option<Vec<u8>>> {
    let purged = |n: LocalId| omit.binary_search(&n).is_ok();
    if key == DEFINITION {
        let d = Definition::decode(fact)?;
        return Ok(d.file.is_some_and(purged).then(|| {
            Definition {
                file: None,
                def: None,
                enclosing: None,
                ..d
            }
            .encode()
        }));
    }
    // the fact validated: its version, its count, then `width` bytes an entry
    let (width, enclosing) = if key == OCCURRENCES {
        let _valid = Occurrence::decode_all(fact)?;
        (Occurrence::BYTES, Some(24))
    } else {
        let _valid = decode_members(fact)?;
        (4, None)
    };
    let entries = fact.get(5..).unwrap_or_default().chunks_exact(width);
    let gone = |entry: &[u8], at: usize| purged(LocalId(word(entry, at)));
    let mut named = false;
    for (i, e) in entries.clone().enumerate() {
        if i % SCRUB_POLL == 0 {
            budget.check()?;
        }
        if gone(e, 0) || enclosing.is_some_and(|at| gone(e, at)) {
            named = true;
            break;
        }
    }
    if !named {
        return Ok(None);
    }
    let mut out = buffer(Some(fact.len() as u64))?;
    out.push(FACT_VERSION);
    out.extend_from_slice(&[0; 4]);
    let mut count = 0_u32;
    for (i, e) in entries.enumerate() {
        if i % SCRUB_POLL == 0 {
            budget.check()?;
        }
        if gone(e, 0) {
            continue;
        }
        let start = out.len();
        out.extend_from_slice(e);
        if let Some(at) = enclosing.filter(|&at| gone(e, at))
            && let Some(slot) = out.get_mut(start + at..start + at + 4)
        {
            slot.fill(0);
        }
        count += 1;
    }
    if let Some(slot) = out.get_mut(1..5) {
        slot.copy_from_slice(&count.to_le_bytes());
    }
    Ok(Some(out))
}

/// How many entries of one fact [`scrub_fact`] walks between two budget polls.
const SCRUB_POLL: usize = 4096;

/// The chain of `view` at the pin, as extent ids in order, charged on `lease` before the copy.
fn chain_ids(
    pin: &Pin,
    tx: &Connection,
    view: &ViewName,
    lease: &mut BudgetLease,
) -> Result<Vec<ExtentId>> {
    let loaded = pin.load_view(tx, view, &CLASSES[1..])?;
    let chain = loaded.chain();
    let id = size_of::<ExtentId>() as u64;
    charge(lease, id.saturating_mul(chain.len() as u64))?;
    Ok(chain.iter().map(|e| e.id).collect())
}

/// Whether the writer transaction sees `chain` as the chain of `view` (read row by row,
/// polling `budget`, no copy).
fn same_chain(
    conn: &Connection,
    view: &ViewName,
    chain: &[ExtentId],
    budget: &QueryBudget,
) -> Result<bool> {
    let mut stmt = conn
        .prepare("SELECT extent_id FROM cat_view_extent WHERE view = ?1 ORDER BY position")
        .sql()?;
    let mut rows = stmt.query([view.to_string()]).sql()?;
    let mut expected = chain.iter();
    while let Some(r) = rows.next().sql()? {
        budget.check()?;
        if expected.next() != Some(&ExtentId(uint(r, 0).sql()?)) {
            return Ok(false);
        }
    }
    Ok(expected.next().is_none())
}

impl IndexClass for CodeClass {
    fn classes(&self) -> &[ExtentClass] {
        CLASSES
    }
    /// Code views carry no sediment: an import publishes its layer in its own commit.
    fn stage(&self, _txn: &mut Stage<'_>, _changes: &BatchChanges) -> Result<()> {
        Ok(())
    }
    /// Never due: the class stages no rows.
    fn seal_due(&self, _rows: &[&SedimentRow], _ops: u32) -> Result<bool> {
        Ok(false)
    }
    /// Seals nothing: the class stages no rows.
    fn seal(
        &self,
        _pin: &Pin,
        _rows: &[&SedimentRow],
        _budget: &QueryBudget,
    ) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Folds nothing yet (the depth and ratio policy comes with the fold work).
    /// A code view's run from its base folded into one base (the merged view, exactly);
    /// `None` for a run that does not start at a base (a layer is never folded alone).
    /// Compaction chooses the run (`fold_view`: from the base, by the depth and ratio policy).
    fn fold(
        &self,
        pin: &Pin,
        extents: &[ExtentRef],
        budget: &QueryBudget,
    ) -> Result<Option<Vec<u8>>> {
        if extents.len() < 2 || extents[0].class != ExtentClass::CodeBase {
            return Ok(None);
        }
        fold_run(pin, extents, budget).map(Some)
    }
    /// A code view's run from its base folded into one base with `omit` = the purged `rids`
    /// (wave 2 2.3.2), its kept nodes' occurrences and members scrubbed of them first (Q10);
    /// `None` for a run that is not a view's from its base or names none of them.
    fn purge(
        &self,
        pin: &Pin,
        extents: &[ExtentRef],
        rids: &[i64],
        budget: &QueryBudget,
    ) -> Result<Option<Vec<u8>>> {
        let Some((first, rest)) = extents.split_first() else {
            return Ok(None);
        };
        if first.class != ExtentClass::CodeBase {
            return Ok(None);
        }
        let mut omit: Vec<LocalId> = rids
            .iter()
            .filter_map(|&r| u32::try_from(r).ok().map(LocalId))
            .collect();
        omit.sort_unstable();
        let mut bytes = 0_u64;
        let mut open = |e: &ExtentRef| {
            let b = pin.bytes(e)?;
            bytes = bytes.saturating_add(b.len() as u64);
            Ok::<_, StoreError>(b)
        };
        let base = Base::open(open(first)?, budget).map_err(graph_error)?;
        let mut layers = rest
            .iter()
            .map(|e| Layer::open(open(e)?, budget).map_err(graph_error))
            .collect::<Result<Vec<_>>>()?;
        if !omit
            .iter()
            .any(|&n| base.mentions(n) || layers.iter().any(|l| l.mentions(n)))
        {
            return Ok(None);
        }
        let records = base.records() + layers.iter().map(Layer::records).sum::<u64>();
        let _engine = reserve_engine(budget, records)?;
        let _payload = budget.reserve(bytes.saturating_mul(3))?;
        let empty = PreparedSediment::empty();
        let scrubbed = {
            let view = View::new(Some(&base), &layers, &empty, budget).map_err(graph_error)?;
            let (scrubs, _scrubbed) = scrub(&view, &omit, budget)?;
            if scrubs.facts.is_empty() {
                None
            } else {
                Some(seal(&view, &scrubs, budget).map_err(graph_error)?)
            }
        };
        if let Some(layer) = scrubbed {
            layers.push(Layer::open(OwnedBytes::new(layer), budget).map_err(graph_error)?);
        }
        let view = View::new(Some(&base), &layers, &empty, budget).map_err(graph_error)?;
        budget.check()?;
        let folded = fold(&view, &omit, Some(budget)).map_err(graph_error)?;
        budget.check()?;
        Ok(Some(folded))
    }
    /// Drops every live code view ([`drop_views`], PC-6): the rows hold no code facts, so each
    /// view is marked `needs_reimport` and its extents retire.
    fn rebuild(&self, catalog: &Catalog, rows: &mut Connection) -> Result<()> {
        catalog.commit(rows, Durability::Normal, drop_views)
    }
}

#[cfg(test)]
mod tests {
    //! Folding code views (COD-03): a folded view answers as the merged view it replaces, a
    //! fold starts at the view's base whatever other views share, an extent another view
    //! holds stays live, and a reader pinned before the fold keeps its graph.
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test assertions

    use kaban_core::config::CatalogCfg;
    use kaban_core::{
        Actor, CodeEdge, CodeOccurrence, CodeRel, CommitSha, IngestStore, MemoryStore, QueryLimits,
        SqlValue, Statement, WorkspaceId, WriteBatch, WriteCtx,
    };

    use super::*;
    use crate::SqliteStore;
    use kaban_core::query_budget::Limit;

    fn sha(i: u8) -> CommitSha {
        format!("{:040x}", u128::from(i) + 0xf01d).parse().unwrap()
    }

    fn range(l: u32) -> CodeRange {
        CodeRange {
            sl: l,
            sc: 0,
            el: l + 1,
            ec: 1,
        }
    }

    fn node(key: &str, kind: CodeKind, def: Option<u32>) -> CodeNode {
        let file = (kind != CodeKind::File).then(|| "a.go".to_owned());
        CodeNode {
            key: key.into(),
            kind,
            name: key.into(),
            label: "Function".into(),
            path: Some("a.go".into()),
            signature: None,
            doc: None,
            external: false,
            file: file.clone(),
            def: def.map(range),
            enclosing: def.map(range),
            roles: 1,
            occurrences: file
                .zip(def)
                .map(|(f, l)| CodeOccurrence {
                    file: f,
                    range: range(l),
                    roles: 1,
                    enclosing: None,
                })
                .into_iter()
                .collect(),
            snippet: def.map(|l| format!("{key} at {l}")),
            raw: None,
            language: None,
            is_test: false,
        }
    }

    /// Commit `i` over `parent`: the file and the symbols `(key, definition line)`, each
    /// contained in the file and referencing the next.
    fn commit(i: u8, parent: Option<u8>, symbols: &[(&str, Option<u32>)]) -> CodeLayerInput {
        let mut nodes = vec![node("a.go", CodeKind::File, None)];
        let mut edges = Vec::new();
        for (at, &(key, def)) in symbols.iter().enumerate() {
            nodes.push(node(key, CodeKind::Symbol, def));
            edges.push(CodeEdge {
                src: "a.go".into(),
                rel: CodeRel::Contains,
                dst: key.into(),
                weight: 1,
            });
            if let Some(&(next, _)) = symbols.get(at + 1) {
                edges.push(CodeEdge {
                    src: key.into(),
                    rel: CodeRel::References,
                    dst: next.into(),
                    weight: u32::from(i),
                });
            }
        }
        CodeLayerInput {
            repo: "fold-repo".into(),
            commit: sha(i),
            parent: parent.map(sha),
            committed_at_ms: 1_700_000_000_000 + i64::from(i),
            nodes,
            edges,
            meta: vec![("commit".into(), i.to_string())],
        }
    }

    /// A scratch directory, removed however the test ends.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        store: SqliteStore,
        dir: Scratch,
    }

    impl Fixture {
        /// Close the store, then open it again under `cfg`.
        fn reopen(self, cfg: CatalogCfg) -> Self {
            let Self { store, dir } = self;
            drop(store);
            Self {
                store: open(&dir.0, cfg),
                dir,
            }
        }
    }

    fn open(dir: &std::path::Path, cfg: CatalogCfg) -> SqliteStore {
        SqliteStore::open(&dir.join("kaban.db"), &dir.join("keys"))
            .unwrap()
            .with_catalog_config(cfg)
            .unwrap()
    }

    /// Folding at depth 2, never by the delta ratio.
    fn fold_cfg() -> CatalogCfg {
        CatalogCfg {
            fold_depth: 2,
            fold_delta_ratio: 1000.0,
            view_retention: 100,
            ..CatalogCfg::default()
        }
    }

    /// c1 <- c2 <- c3 <- c4 and the fork c2 <- c5, folding by `cfg` (at depth 2 c3, c4 and c5
    /// each hold a base and a layer other views share under their own deltas).
    fn fixture(name: &str, cfg: CatalogCfg) -> Fixture {
        let dir =
            std::env::temp_dir().join(format!("kaban-code-fold-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = open(&dir, cfg);
        let commits = [
            commit(1, None, &[("s1", Some(1)), ("s2", Some(5))]),
            // s2 vanishes, s3 arrives, s1 moves
            commit(2, Some(1), &[("s1", Some(2)), ("s3", Some(9))]),
            // s2 returns, s1 loses its ranges, occurrences and snippet
            commit(
                3,
                Some(2),
                &[("s1", None), ("s3", Some(9)), ("s2", Some(6))],
            ),
            commit(4, Some(3), &[("s3", Some(8)), ("s2", Some(6))]),
            commit(5, Some(2), &[("s1", Some(2)), ("s4", Some(3))]),
        ];
        for input in commits {
            let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
            batch.code_layer = Some(input);
            store
                .apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))
                .unwrap();
        }
        Fixture {
            store,
            dir: Scratch(dir),
        }
    }

    const LIVE: [u8; 5] = [1, 2, 3, 4, 5];

    /// Every code function's and `expand`'s answer at each live view, for every code row.
    fn answers(store: &SqliteStore) -> Vec<Vec<Vec<SqlValue>>> {
        let ids: Vec<String> = {
            let conn = store.lock();
            let mut stmt = conn
                .prepare("SELECT id FROM node WHERE kind IN (?1, ?2) ORDER BY id")
                .unwrap();
            stmt.query_map([CodeKind::Symbol.stored(), CodeKind::File.stored()], |r| {
                r.get(0)
            })
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
        };
        let mut out = Vec::new();
        for i in LIVE {
            let view = ViewName::Code(sha(i));
            let ask = |sql: &str, params: Vec<SqlValue>| {
                let statement = Statement {
                    view: view.clone(),
                    sql: sql.into(),
                    params,
                };
                store
                    .query(&statement, &QueryLimits::default())
                    .unwrap_or_else(|e| panic!("{sql} at {view}: {e}"))
                    .rows
            };
            out.push(ask("SELECT meta FROM code_meta()", Vec::new()));
            out.push(ask(
                "SELECT id FROM code_nodes_in_file('a.go') ORDER BY id",
                Vec::new(),
            ));
            for id in &ids {
                let p = || vec![SqlValue::Text(id.clone())];
                out.push(ask("SELECT * FROM code_node(?1)", p()));
                out.push(ask("SELECT * FROM code_occurrences(?1)", p()));
                out.push(ask("SELECT * FROM code_snippet(?1)", p()));
                out.push(ask(
                    "SELECT id, kind, from_id, rel FROM expand(?1, 'code:CONTAINS,code:REFERENCES', 2, 100) ORDER BY 1, 2, 3, 4",
                    p(),
                ));
            }
        }
        out
    }

    /// `view`'s chain as (extent id, class), and whether each extent is dead.
    fn chain(store: &SqliteStore, i: u8) -> Vec<(i64, String, bool)> {
        let conn = store.lock();
        let mut stmt = conn
            .prepare(
                "SELECT e.id, e.class, e.dead_since IS NOT NULL FROM cat_view_extent v
                 JOIN cat_extent e ON e.id = v.extent_id WHERE v.view = ?1 ORDER BY v.position",
            )
            .unwrap();
        stmt.query_map([format!("code@{}", sha(i))], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .map(std::result::Result::unwrap)
        .collect()
    }

    fn dead(store: &SqliteStore, id: i64) -> bool {
        store
            .lock()
            .query_row(
                "SELECT dead_since IS NOT NULL FROM cat_extent WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// A store in a scratch directory under a `mib` maintenance memory.
    fn budgeted(name: &str, mib: u64) -> Fixture {
        let dir = std::env::temp_dir().join(format!("kaban-code-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Fixture {
            store: open(&dir, mem(mib)),
            dir: Scratch(dir),
        }
    }

    fn mem(mib: u64) -> CatalogCfg {
        CatalogCfg {
            maintenance_memory_mib: mib,
            ..CatalogCfg::default()
        }
    }

    /// Whether `result` is the maintenance memory's refusal.
    fn memory_refused(result: &Result<()>) -> bool {
        matches!(result, Err(StoreError::BudgetExceeded(e)) if e.limit == Limit::Memory)
    }

    /// An import is sized by the copies of its texts, not a worst-case multiple of them: 512 KiB
    /// of plain docs imports under a 16 MiB maintenance memory.
    #[test]
    fn an_import_of_plain_text_well_under_the_maintenance_memory_is_admitted() {
        let f = budgeted("plain", 16);
        let nodes = (0..64)
            .map(|i| CodeNode {
                doc: Some("d".repeat(8 << 10)),
                snippet: None,
                ..described(&format!("s{i:02}"), "f", "A", 1)
            })
            .collect();
        import(&f.store, symbols(1, None, nodes)).unwrap();
    }

    #[test]
    fn an_import_whose_report_passes_the_maintenance_memory_refuses() {
        let f = budgeted("report", 16);
        // twenty keys of 1 MiB under short names and no snippet: the report's key list
        // alone passes 16 MiB
        let keys: Vec<CodeNode> = (0..20)
            .map(|i| CodeNode {
                snippet: None,
                ..described(&format!("{i:02}{}", "k".repeat(1 << 20)), "f", "A", 1)
            })
            .collect();
        let before = stored(&f.store);
        let result = import(&f.store, symbols(1, None, keys));
        assert!(memory_refused(&result), "{result:?}");
        assert_eq!(stored(&f.store), before, "nothing written");
    }

    /// A code import runs under `catalog.code_import_deadline_ms`, not the maintenance
    /// deadline: a deadline of 0 ms refuses it before anything is written while the
    /// maintenance deadline stays at its default.
    #[test]
    fn a_code_import_runs_under_its_own_configured_deadline() {
        let mut f = budgeted("deadline", CatalogCfg::default().maintenance_memory_mib);
        f.store.set_catalog_config_unchecked(CatalogCfg {
            code_import_deadline_ms: 0,
            ..CatalogCfg::default()
        });
        let before = stored(&f.store);
        let result = import(
            &f.store,
            symbols(1, None, vec![described("s", "f", "A", 1)]),
        );
        assert!(
            matches!(&result, Err(StoreError::BudgetExceeded(e)) if e.limit == Limit::Time),
            "{result:?}"
        );
        assert_eq!(stored(&f.store), before, "nothing written");
    }

    /// An import whose live copies of one input text pass the maintenance memory, while that
    /// text is far below it, refuses before it writes anything. One case per text: a 6 MiB
    /// snippet (its fact, the encoder's section and the extent), a 3 MiB key of a symbol
    /// without a name (its row's three copies, the props as JSON, the content hash's input
    /// and SQLite's bound copies), a 1.4 MB doc of control characters (six bytes a character
    /// in the props JSON, the hash input and SQLite's copies: 48 MiB admits it unless the
    /// escaped copies are counted), a 5 MiB
    /// repository id (bound, stored and read back) and a 2 MiB meta value of control
    /// characters (12 MiB of JSON, then SQLite's bound copy).
    #[test]
    fn an_import_whose_copies_pass_the_maintenance_memory_refuses_and_writes_nothing() {
        let named = |key: &str| CodeNode {
            snippet: None,
            ..described(key, "f", "A", 1)
        };
        let snippet = CodeNode {
            snippet: Some("s".repeat(6 << 20)),
            ..named("snippet")
        };
        let unnamed = CodeNode {
            name: String::new(),
            ..named(&"k".repeat(3 << 20))
        };
        let doc = CodeNode {
            doc: Some("\u{1}".repeat(1_400_000)),
            ..named("doc")
        };
        let mut repo = symbols(4, None, vec![named("repo")]);
        repo.repo = "r".repeat(5 << 20);
        let mut meta = symbols(5, None, vec![named("meta")]);
        meta.meta.push(("m".into(), "\u{1}".repeat(2 << 20)));
        let cases = [
            ("snippet", 16, symbols(1, None, vec![snippet])),
            ("unnamed key", 16, symbols(2, None, vec![unnamed])),
            ("escaped doc", 48, symbols(3, None, vec![doc])),
            ("repository", 16, repo),
            ("escaped meta", 16, meta),
        ];
        let mut admitted = Vec::new();
        for (case, mib, input) in cases {
            let f = budgeted("copies", mib);
            let before = stored(&f.store);
            let result = import(&f.store, input);
            if !memory_refused(&result) || stored(&f.store) != before {
                admitted.push((case, result));
            }
        }
        assert!(admitted.is_empty(), "not refused, or wrote: {admitted:?}");
    }

    /// A layer removing every node of a densely connected parent refuses past the
    /// maintenance memory and writes nothing: its tombstones, one per incident edge, pass
    /// 16 MiB while its input is a single file.
    #[test]
    fn a_layer_removing_a_dense_parent_refuses_past_the_memory_and_writes_nothing() {
        let f = budgeted("dense", 256);
        let keys: Vec<String> = (0..300).map(|i| format!("s{i:03}")).collect();
        let nodes = keys.iter().map(|k| described(k, "f", "A", 1)).collect();
        let mut parent = symbols(1, None, nodes);
        for src in &keys {
            for dst in keys.iter().filter(|d| *d != src) {
                parent.edges.push(CodeEdge {
                    src: src.clone(),
                    rel: CodeRel::References,
                    dst: dst.clone(),
                    weight: 1,
                });
            }
        }
        import(&f.store, parent).unwrap();
        let f = f.reopen(mem(16));
        let before = stored(&f.store);
        let result = import(&f.store, symbols(2, Some(1), Vec::new()));
        assert!(memory_refused(&result), "{result:?}");
        assert_eq!(stored(&f.store), before, "nothing written");
    }

    /// A child keeping a key whose stored row passes the maintenance memory refuses before it
    /// reads the row back (its first-seen commit is in the row's 8 MiB props) and writes
    /// nothing, while the child's own input is tiny.
    #[test]
    fn a_child_over_a_stored_row_past_the_memory_refuses_and_writes_nothing() {
        let f = budgeted("stored", 256);
        let doc = CodeNode {
            doc: Some("d".repeat(8 << 20)),
            snippet: None,
            ..described("s", "f", "A", 1)
        };
        import(&f.store, symbols(1, None, vec![doc])).unwrap();
        let f = f.reopen(mem(16));
        let before = stored(&f.store);
        let plain = CodeNode {
            snippet: None,
            ..described("s", "f", "A", 1)
        };
        let result = import(&f.store, symbols(2, Some(1), vec![plain]));
        assert!(memory_refused(&result), "{result:?}");
        assert_eq!(stored(&f.store), before, "nothing written");
    }

    /// A kept row's first-seen commit is read out of its stored props: the stored JSON, its
    /// parse, the extracted text and its copy (4 x 8 MiB) are reserved before the read, then
    /// the text's write-back copies (20 x 8 MiB), which 184 MiB does not hold.
    #[test]
    fn a_child_over_a_long_stored_first_seen_past_the_memory_refuses_and_writes_nothing() {
        let f = budgeted("first-seen", 256);
        let plain = || CodeNode {
            snippet: None,
            ..described("s", "f", "A", 1)
        };
        import(&f.store, symbols(1, None, vec![plain()])).unwrap();
        // a raw connection: the store's writer refuses a commit it did not open
        let raw = Connection::open(f.dir.0.join("kaban.db")).unwrap();
        crate::stamp::bind(&raw, &kaban_core::ActorId::default()).unwrap();
        raw.execute(
            "UPDATE node SET props = json_set(props, '$.first_seen', ?1) WHERE dup_key = 's'",
            ["f".repeat(8 << 20)],
        )
        .unwrap();
        drop(raw);
        let f = f.reopen(mem(184));
        let before = stored(&f.store);
        let result = import(&f.store, symbols(2, Some(1), vec![plain()]));
        assert!(memory_refused(&result), "{result:?}");
        assert_eq!(stored(&f.store), before, "nothing written");
    }

    /// Symbol `key` named `name` with `label`, defined at line `def`.
    fn described(key: &str, name: &str, label: &str, def: u32) -> CodeNode {
        CodeNode {
            name: name.into(),
            label: label.into(),
            ..node(key, CodeKind::Symbol, Some(def))
        }
    }

    /// Commit `i` over `parent`: the file and `symbols`, no edges.
    fn symbols(i: u8, parent: Option<u8>, symbols: Vec<CodeNode>) -> CodeLayerInput {
        let mut input = commit(i, parent, &[]);
        input.nodes.extend(symbols);
        input
    }

    fn import(store: &SqliteStore, input: CodeLayerInput) -> Result<()> {
        let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
        batch.code_layer = Some(input);
        store.apply_batch(batch, &WriteCtx::new(WorkspaceId::default(), Actor::Agent))?;
        Ok(())
    }

    /// The import report of `code@<commit i>` as stored (a query's value limit would refuse
    /// a long one): its new keys, rekeyed count, rekeyed pairs and removed count.
    fn report_of(store: &SqliteStore, i: u8) -> [String; 4] {
        let meta: String = store
            .lock()
            .query_row(
                "SELECT value FROM cat_meta WHERE key = ?1",
                [meta_key(&ViewName::Code(sha(i)))],
                |r| r.get(0),
            )
            .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
        ["new_keys", "rekeyed", "rekeyed_keys", "removed"]
            .map(|k| meta[format!("import:{k}")].as_str().unwrap().to_owned())
    }

    /// P = c3 (over c2 over the base c1, where `old` is labelled Z) holds `old` labelled A and
    /// `x`; `x` gets a second, active row of a lower rid than P's; the sibling c4 relabels
    /// `old` B (its row now says B) and P replays live; then c5 replaces `old` by `new`
    /// labelled A and c6 by `new` labelled B, both over P.
    fn rekeyed_over_a_relabelled_parent(name: &str, folded: bool) {
        let dir =
            std::env::temp_dir().join(format!("kaban-code-rekey-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = Fixture {
            store: open(&dir, fold_cfg()),
            dir: Scratch(dir),
        };
        let at = |i: u8, parent: Option<u8>, key: &str, label: &str| {
            symbols(
                i,
                parent,
                vec![
                    described(key, "f", label, 1),
                    described("x", "x", "Function", 3 + u32::from(i)),
                ],
            )
        };
        // the base's `pad` row (a lower rid than `x`'s) becomes the competing row of `x`
        let mut base = at(1, None, "old", "Z");
        base.nodes.insert(1, described("pad", "pad", "Function", 2));
        import(&f.store, base).unwrap();
        import(&f.store, at(2, Some(1), "old", "A")).unwrap();
        import(&f.store, at(3, Some(2), "old", "A")).unwrap();
        if folded {
            f.store.compact().unwrap();
            assert_eq!(chain(&f.store, 3).len(), 1, "P folded to one extent");
        }
        // P's row of `x` archived and another active row of its key (a sibling's): P's stays
        // (a raw connection: the store's writer refuses a commit it did not open)
        let raw = Connection::open(f.dir.0.join("kaban.db")).unwrap();
        crate::stamp::bind(&raw, &kaban_core::ActorId::default()).unwrap();
        raw.execute_batch(
            "UPDATE node SET lifecycle = 'archived' WHERE dup_key = 'x';
             UPDATE node SET (text, props, content_hash, dup_key) =
                 (SELECT text, props, content_hash || '-sibling', dup_key FROM node
                  WHERE dup_key = 'x')
             WHERE dup_key = 'pad';",
        )
        .unwrap();
        import(&f.store, at(4, Some(3), "old", "B")).unwrap();
        import(&f.store, at(3, Some(2), "old", "A")).unwrap();
        import(&f.store, at(5, Some(3), "new", "A")).unwrap();
        import(&f.store, at(6, Some(3), "new", "B")).unwrap();
        assert_eq!(
            report_of(&f.store, 5),
            ["[]", "1", r#"[["old","new"]]"#, "0"].map(String::from),
            "P's `old` is labelled A: one rekey"
        );
        assert_eq!(
            report_of(&f.store, 6),
            [r#"["new"]"#, "0", "[]", "1"].map(String::from),
            "P's `old` is labelled A, `new` B: one new, one removed, no pair"
        );
    }

    #[test]
    fn a_rekey_pairs_against_the_parent_view_not_a_sibling_relabelled_row() {
        rekeyed_over_a_relabelled_parent("layered", false);
    }

    #[test]
    fn a_rekey_pairs_against_a_folded_parent_view() {
        rekeyed_over_a_relabelled_parent("folded", true);
    }

    #[test]
    fn a_view_of_an_older_fact_format_refuses_its_replay_its_file_queries_and_a_child() {
        let dir = std::env::temp_dir().join(format!("kaban-code-format-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = Fixture {
            store: open(&dir, fold_cfg()),
            dir: Scratch(dir),
        };
        import(&f.store, commit(1, None, &[("s1", Some(1))])).unwrap();
        // an older build stored no fact version for its views (a raw connection: the store's
        // writer refuses a commit it did not open)
        Connection::open(f.dir.0.join("kaban.db"))
            .unwrap()
            .execute(
                "DELETE FROM cat_meta WHERE key = ?1",
                [format!("code_facts:{}", ViewName::Code(sha(1)))],
            )
            .unwrap();
        let reimport = |r: Result<()>| match r {
            Err(StoreError::CodeRefused(name)) => name == "parent_needs_reimport",
            other => panic!("not refused: {other:?}"),
        };
        // a file with no members answers no rows in a current view; an older view's file has
        // no membership fact to read, so it refuses rather than answering none
        import(&f.store, commit(3, None, &[])).unwrap();
        for sql in [
            "SELECT id FROM code_nodes_in_file('a.go')",
            "SELECT id FROM code_nodes_in_ranges('a.go', 0, 9)",
            "SELECT id FROM code_nodes_enclosing('a.go', 0, 9)",
        ] {
            let ask = |i: u8| {
                let statement = Statement {
                    view: ViewName::Code(sha(i)),
                    sql: sql.into(),
                    params: Vec::new(),
                };
                f.store.query(&statement, &QueryLimits::default())
            };
            assert_eq!(ask(3).unwrap().rows.len(), 0, "{sql} at an empty file");
            assert!(reimport(ask(1).map(|_| ())), "{sql} at the older view");
        }
        let replay = import(&f.store, commit(1, None, &[("s1", Some(1))]));
        assert!(reimport(replay), "replay");
        let child = import(
            &f.store,
            commit(2, Some(1), &[("s1", Some(1)), ("s2", Some(2))]),
        );
        assert!(reimport(child), "an additions-only child");
        // a rebuild drops every code view, the older one too: each is re-imported afresh
        CodeClass::new()
            .rebuild(f.store.catalog(), &mut f.store.lock())
            .unwrap();
        let older = [sha(1), sha(3)].map(|c| ViewName::Code(c).to_string());
        assert_eq!(f.store.verify_catalog().unwrap().needs_reimport, older);
        import(&f.store, commit(1, None, &[("s1", Some(1))])).unwrap();
        let statement = Statement {
            view: ViewName::Code(sha(1)),
            sql: "SELECT id FROM code_nodes_in_file('a.go')".into(),
            params: Vec::new(),
        };
        let rows = f.store.query(&statement, &QueryLimits::default()).unwrap();
        assert!(!rows.rows.is_empty(), "the re-imported view answers");
    }

    #[test]
    fn a_replay_of_a_live_view_from_another_workspace_refuses() {
        let dir = std::env::temp_dir().join(format!("kaban-code-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = Fixture {
            store: open(&dir, fold_cfg()),
            dir: Scratch(dir),
        };
        let input = commit(1, None, &[("s1", Some(1))]);
        import(&f.store, input.clone()).unwrap();
        // the view's rows are the first workspace's: the second gets none of them
        let other = WorkspaceId::new("other");
        let mut batch = WriteBatch::new(other.clone(), Vec::new());
        batch.code_layer = Some(input.clone());
        let replay = f
            .store
            .apply_batch(batch, &WriteCtx::new(other, Actor::Agent));
        assert!(
            matches!(replay, Err(StoreError::CodeRefused("workspace_mismatch"))),
            "{replay:?}"
        );
        import(&f.store, input).unwrap();
    }

    /// The rows, the catalog meta and the views, as text.
    fn stored(store: &SqliteStore) -> Vec<String> {
        let conn = store.lock();
        let mut out = Vec::new();
        for sql in [
            "SELECT rid || id || kind || dup_key || props || lifecycle FROM node ORDER BY rid",
            "SELECT key || value FROM cat_meta ORDER BY key",
            "SELECT name || coalesce(parent, '') || state FROM cat_view ORDER BY name",
        ] {
            let mut stmt = conn.prepare(sql).unwrap();
            out.extend(
                stmt.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .map(std::result::Result::unwrap),
            );
        }
        out
    }

    #[test]
    fn a_layer_whose_escaped_report_passes_the_memory_refuses_and_a_retry_reports_it() {
        let dir = std::env::temp_dir().join(format!("kaban-code-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = |mib: u64| CatalogCfg {
            maintenance_memory_mib: mib,
            ..CatalogCfg::default()
        };
        let f = Fixture {
            store: open(&dir, cfg(16)),
            dir: Scratch(dir),
        };
        import(
            &f.store,
            symbols(1, None, vec![described("old", "f", "A", 1)]),
        )
        .unwrap();
        // three keys of 1 Mi control characters: 3 MiB raw, six times that escaped
        let long = |p: &str| format!("{p}{}", "\u{1}".repeat(1 << 20));
        let child = || {
            symbols(
                2,
                Some(1),
                vec![
                    described(&long("n"), "f", "A", 1),
                    described(&long("b"), "g2", "A", 2),
                    described(&long("a"), "g1", "A", 3),
                ],
            )
        };
        let before = stored(&f.store);
        let err = import(&f.store, child()).unwrap_err();
        assert!(
            matches!(&err, StoreError::BudgetExceeded(e) if e.limit == Limit::Memory),
            "{err}"
        );
        assert_eq!(stored(&f.store), before, "rows, meta and views unchanged");
        let child_view = format!("code@{}", sha(2));
        assert!(
            !before.iter().any(|v| v.starts_with(&child_view)),
            "no child view"
        );
        let f = f.reopen(cfg(256));
        import(&f.store, child()).unwrap();
        let escaped = |p: &str| format!("{p}{}", r"\u0001".repeat(1 << 20));
        assert_eq!(
            report_of(&f.store, 2),
            [
                format!(r#"["{}","{}"]"#, escaped("a"), escaped("b")),
                "1".into(),
                format!(r#"[["old","{}"]]"#, escaped("n")),
                "0".into(),
            ]
        );
    }

    #[test]
    fn a_folded_code_view_answers_as_the_merged_view_and_keeps_held_extents() {
        let f = fixture("fold", fold_cfg());
        let merged = answers(&f.store);
        let before: Vec<_> = (1..=5).map(|i| chain(&f.store, i)).collect();
        assert_eq!(before[3].len(), 4, "c4: a base and three layers");
        f.store.compact().unwrap();
        assert_eq!(answers(&f.store), merged, "folded = merged at every view");
        // c3, c4 and the fork c5 are one base each; c1 and c2 keep their chains
        for i in [3, 4, 5] {
            let c = chain(&f.store, i);
            assert_eq!(c.len(), 1, "c{i} folded to one extent: {c:?}");
            assert!(!c[0].2, "c{i}'s base is live");
        }
        assert_eq!(chain(&f.store, 1), before[0]);
        assert_eq!(chain(&f.store, 2), before[1]);
        // the base and layer c1 and c2 hold stay live; the layers no view holds any more die
        // (c3's layer only once c4 switched too)
        for (id, _, _) in &before[1] {
            assert!(!dead(&f.store, *id), "extent {id} another view holds");
        }
        for (id, _, _) in before[3][2..].iter().chain(&before[4][2..]) {
            assert!(dead(&f.store, *id), "extent {id} no view holds");
        }
    }

    #[test]
    fn a_reader_pinned_before_a_fold_keeps_its_graph() {
        let f = fixture("pinned", fold_cfg());
        let view = ViewName::Code(sha(4));
        let budget = QueryBudget::new(64 << 20, None);
        let nodes = |pin: &Pin| {
            let conn = f.store.lock();
            let tx = conn.unchecked_transaction().unwrap();
            let loaded = load_view(&tx, pin, &view, CLASSES, &budget).unwrap();
            let graph = loaded.view(&budget).unwrap();
            graph
                .nodes(&budget)
                .map(|n| {
                    let n = n.unwrap();
                    (n, graph.fact(n, DEFINITION).map(<[u8]>::to_vec))
                })
                .collect::<Vec<_>>()
        };
        let pin = {
            let conn = f.store.lock();
            f.store
                .catalog()
                .pin(&conn, &budget, &[(view.clone(), CLASSES)])
                .unwrap()
        };
        let held = nodes(&pin);
        assert_ne!(held, Vec::new(), "the pinned view holds nodes");
        f.store.compact().unwrap();
        assert_eq!(chain(&f.store, 4).len(), 1, "c4 folded under the pin");
        assert_eq!(
            nodes(&pin),
            held,
            "the pinned reader's graph after the fold"
        );
    }

    /// Folding by the delta ratio `ratio` only.
    fn ratio_cfg(ratio: f64) -> CatalogCfg {
        CatalogCfg {
            fold_depth: 1000,
            fold_delta_ratio: ratio,
            view_retention: 100,
            ..CatalogCfg::default()
        }
    }

    #[test]
    fn a_code_view_folds_only_once_its_layers_pass_the_delta_ratio() {
        let f = fixture("ratio", ratio_cfg(1000.0));
        let before = chain(&f.store, 4);
        let len = |id: i64| -> f64 {
            f.store
                .lock()
                .query_row("SELECT kbx_len FROM cat_extent WHERE id = ?1", [id], |r| {
                    r.get::<_, u32>(0)
                })
                .map(f64::from)
                .unwrap()
        };
        let base = len(before[0].0);
        let layers: f64 = before[1..].iter().map(|e| len(e.0)).sum();
        // the smallest ratio c4's layers do not pass
        let mut at = layers / base;
        while layers > at * base {
            at = at.next_up();
        }
        let f = f.reopen(ratio_cfg(at));
        f.store.compact().unwrap();
        assert_eq!(chain(&f.store, 4), before, "layers at the ratio stay");
        let f = f.reopen(ratio_cfg(at * (1.0 - 1e-9)));
        f.store.compact().unwrap();
        assert_eq!(chain(&f.store, 4).len(), 1, "layers past the ratio fold");
    }

    /// Where [`crash_role`] finds the store it compacts.
    #[cfg(feature = "failpoints")]
    const CRASH_DIR: &str = "KABAN_TEST_CODE_CRASH_DIR";

    /// The child of [`crash_at`]: compact the store at `CRASH_DIR` folding at depth 2 (for a
    /// reclamation point, reclaim what is retired), dying at the armed point; a child that
    /// survives exits with status 3.
    #[cfg(feature = "failpoints")]
    #[test]
    #[ignore = "the crashing role of the code crash-point cases"]
    fn crash_role() {
        let Ok(dir) = std::env::var(CRASH_DIR) else {
            return;
        };
        let store = open(std::path::Path::new(&dir), fold_cfg());
        if std::env::var(super::super::fail::ARM).is_ok_and(|p| p.starts_with("reclaim.")) {
            super::super::testing::reclaim_retired(&store).unwrap();
        } else {
            store.compact().unwrap();
        }
        std::process::exit(3);
    }

    /// Every live view's chain.
    #[cfg(feature = "failpoints")]
    fn chains(store: &SqliteStore) -> Vec<Vec<(i64, String, bool)>> {
        LIVE.iter().map(|&i| chain(store, i)).collect()
    }

    /// The container bytes of extent `id` (its row's range).
    #[cfg(feature = "failpoints")]
    fn extent_bytes(store: &SqliteStore, dir: &std::path::Path, id: i64) -> Vec<u8> {
        use std::os::unix::fs::FileExt;
        let (offset, len): (i64, i64) = store
            .lock()
            .query_row(
                "SELECT kbx_offset, kbx_len FROM cat_extent WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let mut out = vec![0; usize::try_from(len).unwrap()];
        std::fs::File::open(dir.join(super::super::kbx::KBX_FILE))
            .unwrap()
            .read_exact_at(&mut out, u64::try_from(offset).unwrap())
            .unwrap();
        out
    }

    /// What [`crash_at`] saw: every live view's chain before the child and after recovery,
    /// and each extent the views held before but none holds after, with whether its range read
    /// nonzero before the child and all zero after the kill, and what recovery did.
    #[cfg(feature = "failpoints")]
    struct Crash {
        before: Vec<Vec<(i64, String, bool)>>,
        after: Vec<Vec<(i64, String, bool)>>,
        retired: Vec<(i64, bool, bool)>,
        recovered: crate::RecoverReport,
    }

    /// Kill a child folding the code views at `point` (for a reclamation point, reclaiming
    /// after this process folded them), reopen and recover: every view answers as before, no
    /// extent a view holds is dead, and the catalog verifies.
    #[cfg(feature = "failpoints")]
    fn crash_at(point: &str) -> Crash {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        // the other classes compact first: the child's work is the code fold alone
        let f = fixture(&point.replace('.', "-"), ratio_cfg(1000.0));
        f.store.compact().unwrap();
        let merged = answers(&f.store);
        let mut held: Vec<i64> = chains(&f.store)
            .iter()
            .flatten()
            .map(|(id, _, _)| *id)
            .collect();
        held.sort_unstable();
        held.dedup();
        let written: Vec<(i64, bool)> = held
            .iter()
            .map(|&id| {
                (
                    id,
                    extent_bytes(&f.store, &f.dir.0, id).iter().any(|&b| b != 0),
                )
            })
            .collect();
        // a reclamation's child destroys what an earlier fold retired: the fold runs here
        let f = if point.starts_with("reclaim.") {
            let f = f.reopen(fold_cfg());
            f.store.compact().unwrap();
            // this process's graph cache still pins the generation the loads above read, which
            // keeps the fold's retired extents from the child: loading the folded views again
            // replaces those entries
            assert_eq!(
                answers(&f.store),
                merged,
                "{point}: the folded views as before"
            );
            f
        } else {
            f
        };
        let before = chains(&f.store);
        let Fixture { store, dir } = f;
        drop(store);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "catalog::code_class::tests::crash_role",
                "--ignored",
                "--nocapture",
            ])
            .env(CRASH_DIR, &dir.0)
            .env(super::super::fail::ARM, point)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > Duration::from_secs(120) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{point}: the child did not die in time");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.signal(), Some(9), "{point}: {status:?}");
        let f = Fixture {
            store: open(&dir.0, fold_cfg()),
            dir,
        };
        // the rows of extents the kill left retired, read before recovery touches them
        let retired: Vec<(i64, bool, bool)> = written
            .iter()
            .filter(|&&(id, _)| dead(&f.store, id))
            .map(|&(id, nonzero)| {
                let zeroed = extent_bytes(&f.store, &f.dir.0, id).iter().all(|&b| b == 0);
                (id, nonzero, zeroed)
            })
            .collect();
        let recovered = f.store.recover_catalog().unwrap();
        let report = f.store.verify_catalog().unwrap();
        assert_eq!(report.inconsistencies(), 0, "{point}: {report:?}");
        assert_eq!(answers(&f.store), merged, "{point}: every view as before");
        let after = chains(&f.store);
        for (i, chain) in LIVE.iter().zip(&after) {
            for (id, _, dead) in chain {
                assert!(!dead, "{point}: c{i} holds the dead extent {id}");
            }
        }
        Crash {
            before,
            after,
            retired,
            recovered,
        }
    }

    #[cfg(feature = "failpoints")]
    #[test]
    fn a_code_fold_killed_after_its_append_leaves_every_view_as_it_was() {
        let c = crash_at("publish.after_append");
        assert_eq!(c.after, c.before, "every view's chain as before");
        assert_eq!(c.retired, [], "nothing retired");
        let r = &c.recovered;
        assert!(!r.maintenance_live, "recovery ran: {r:?}");
        assert!(r.claims_cleared >= 1, "the fold's claim cleared: {r:?}");
        assert_eq!(
            r.ranges_reclaimed.len(),
            1,
            "the appended range reclaimed: {r:?}"
        );
    }

    #[cfg(feature = "failpoints")]
    #[test]
    fn a_code_fold_killed_before_its_commit_leaves_every_view_as_it_was() {
        let c = crash_at("publish.before_commit");
        assert_eq!(c.after, c.before, "every view's chain as before");
        assert_eq!(c.retired, [], "nothing retired");
        let r = &c.recovered;
        assert!(!r.maintenance_live, "recovery ran: {r:?}");
        assert!(r.claims_cleared >= 1, "the fold's claim cleared: {r:?}");
        assert_eq!(
            r.ranges_reclaimed.len(),
            1,
            "the appended range reclaimed: {r:?}"
        );
    }

    #[cfg(feature = "failpoints")]
    #[test]
    fn a_reclamation_killed_mid_punch_after_a_code_fold_keeps_every_held_extent() {
        let c = crash_at("reclaim.mid_punch");
        assert_eq!(c.after, c.before, "every view's chain as the fold left it");
        assert_eq!(c.after[3].len(), 1, "c4 folded: {:?}", c.after);
        assert!(!c.retired.is_empty(), "the fold retired an extent");
        for &(id, nonzero, zeroed) in &c.retired {
            assert!(
                nonzero && zeroed,
                "extent {id}: written {nonzero}, released {zeroed}"
            );
        }
    }
}
