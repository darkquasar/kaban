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
//! ```
//!
//! Mapping, fixed here: a node's local id is its row's `rid` (PC-1), as on `main`. Facts:
//! [`DEFINITION`] (file, definition and enclosing range, roles), [`OCCURRENCES`] and
//! [`SNIPPET`], each in the one versioned encoding of this module ([`FACT_VERSION`], Wave 2
//! 7.7: a change bumps it, no reader for an old one). An edge carries `Attr::weight` = the site
//! count times 1e6 and `Attr::ts` = 0 in storage: a layered and a standalone view of one commit
//! agree, and a layer rewrites no unchanged edge. A query reads a code edge's time as its view's
//! commit time ([`view_info`], Q4).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use kaban_core::query_budget::QueryBudget;
use kaban_core::{
    BackendSource, CodeKind, CodeLayerInput, CodeNode, CodeRange, NewNode, NodeId, Result,
    StoreError, ViewName,
};
use kaban_index_graph::{
    Attr, Direction, EdgeOp, FactOp, LocalId, NodeOp, OpKind, Records, RelId, RelSelection, View,
    build_base, seal,
};
use rusqlite::{Connection, OptionalExtension};

use super::Catalog;
use super::capture::BatchChanges;
use super::class::{ExtentClass, IndexClass};
use super::commit::{Stage, Txn};
use super::graph_class::{graph_error, load_view};
use super::pin::Pin;
use super::pins::MaintenanceHold;
use super::tables::{ExtentId, ExtentRef, SedimentRow, uint};
use crate::sql_error::SqlResultExt;

/// The classes of the code graph's extents, layer first (`IndexClass::classes`).
pub(crate) const CLASSES: &[ExtentClass] = &[ExtentClass::CodeLayer, ExtentClass::CodeBase];

/// The version byte every code fact starts with.
const FACT_VERSION: u8 = 1;
/// Fact key: the defining file, the definition and enclosing ranges and the roles.
pub(crate) const DEFINITION: u8 = 1;
/// Fact key: the occurrences.
pub(crate) const OCCURRENCES: u8 = 2;
/// Fact key: the snippet.
pub(crate) const SNIPPET: u8 = 3;
const FACT_KEYS: [u8; 3] = [DEFINITION, OCCURRENCES, SNIPPET];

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
                | (u8::from(self.enclosing.is_some()) << 2),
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

    /// Decode an [`OCCURRENCES`] fact.
    ///
    /// # Errors
    /// [`CodeRefused::FactFormat`] for another version or a length its count does not match.
    pub(crate) fn decode_all(bytes: &[u8]) -> Result<Vec<Self>> {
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
        Ok(body
            .as_chunks::<{ Self::BYTES }>()
            .0
            .iter()
            .map(|o| Self {
                file: LocalId(word(o, 0)),
                range: range_at(o, 4),
                roles: word(o, 20),
                enclosing: Some(word(o, 24)).filter(|&e| e != 0).map(LocalId),
            })
            .collect())
    }
}

/// Decode a [`SNIPPET`] fact.
///
/// # Errors
/// [`CodeRefused::FactFormat`] for another version or text that is not UTF-8.
pub(crate) fn decode_snippet(bytes: &[u8]) -> Result<&str> {
    let [FACT_VERSION, text @ ..] = bytes else {
        return Err(CodeRefused::FactFormat.into());
    };
    std::str::from_utf8(text).map_err(|_| CodeRefused::FactFormat.into())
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

/// One node of the input in local ids, with its three facts encoded.
struct Resolved {
    node: LocalId,
    facts: [Option<Vec<u8>>; 3],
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
    /// back); one marked `needs_reimport` is published afresh.
    ///
    /// # Errors
    /// [`CodeRefused`] by name; the upsert's, the budget's, the container's and SQLite's errors.
    pub(crate) fn import(
        catalog: &Catalog,
        db: &Path,
        txn: &mut Txn<'_>,
        ws: &str,
        input: &CodeLayerInput,
        upsert: &mut dyn FnMut(&Connection, &NodeId, &NewNode) -> Result<i64>,
        hold: Option<Arc<MaintenanceHold>>,
    ) -> Result<()> {
        if catalog.container.is_none() {
            return Err(CodeRefused::NoContainer.into());
        }
        if input.parent.as_ref() == Some(&input.commit) {
            return Err(CodeRefused::SelfParent.into());
        }
        bind_repository(txn.conn(), &input.repo)?;
        let view = ViewName::Code(input.commit.clone());
        if view_state(txn.conn(), &view)?.as_deref() == Some("live") {
            return Ok(());
        }
        // a parent that is not imported (or not live) makes the commit a base
        let parent = match &input.parent {
            Some(p) => {
                let p = ViewName::Code(p.clone());
                (view_state(txn.conn(), &p)?.as_deref() == Some("live")).then_some(p)
            }
            None => None,
        };
        let rids = upsert_rows(txn.conn(), ws, input, upsert)?;
        let maintenance = catalog.maintenance_budget();
        let budget = QueryBudget::new(maintenance.memory_bytes, Some(maintenance.deadline));
        let reader =
            Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).sql()?;
        let (class, bytes, chain) = catalog.with_snapshot(&reader, &budget, |tx, pin| {
            // a view not yet published loads empty: its relation dictionary serves a base
            let source = parent.as_ref().unwrap_or(&view);
            let loaded = load_view(tx, pin, source, CLASSES, &budget)?;
            let child = resolve(input, &rids, |rel| loaded.rel_id(rel))?;
            let chain = chain_ids(pin, tx, source)?;
            if parent.is_none() {
                let records = base_records(&child);
                return Ok((ExtentClass::CodeBase, build_base(&records, 0), chain));
            }
            let graph = loaded.view(&budget)?;
            let records = diff(&graph, &child, &budget)?;
            Ok((ExtentClass::CodeLayer, seal(&graph, &records), chain))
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
            if writer_chain(conn, p)? != chain {
                return Err(CodeRefused::ParentChanged.into());
            }
            conn.execute(
                "INSERT INTO cat_view_extent(view, position, extent_id)
                 SELECT ?1, position, extent_id FROM cat_view_extent WHERE view = ?2",
                rusqlite::params![name, p.to_string()],
            )
            .sql()?;
        }
        let meta: BTreeMap<&str, &str> = input
            .meta
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let meta = serde_json::to_string(&meta).map_err(|e| StoreError::Backend {
            source: BackendSource::new(e),
        })?;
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
        let extent = super::kbx::append(&catalog.kbx, class, &bytes, hold)?;
        txn.publish(extent, std::slice::from_ref(&view))?;
        Ok(())
    }
}

/// The `cat_meta` key of a code view's meta (Q4: the producer's policy, coverage and counts),
/// a JSON object of text values.
pub(crate) fn meta_key(view: &ViewName) -> String {
    format!("code_meta:{view}")
}

/// The `cat_meta` key of a code view's commit time and importing workspace, stored as
/// `<committed_at_ms>:<workspace>` (text whatever the workspace id looks like).
pub(crate) fn view_key(view: &ViewName) -> String {
    format!("code_view:{view}")
}

/// The commit time (epoch milliseconds) and the importing workspace of `view`, read in the
/// pin's transaction `rows`; `None` for a view without them.
///
/// # Errors
/// SQLite errors.
pub(crate) fn view_info(rows: &Connection, view: &ViewName) -> Result<Option<(i64, String)>> {
    let value: Option<String> = rows
        .query_row(
            "SELECT value FROM main.cat_meta WHERE key = ?1",
            [view_key(view)],
            |r| r.get(0),
        )
        .optional()
        .sql()?;
    Ok(value.and_then(|v| {
        let (at, ws) = v.split_once(':')?;
        Some((at.parse().ok()?, ws.to_owned()))
    }))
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
/// column's affinity would read a numeric id back as an integer).
fn bind_repository(conn: &Connection, repo: &str) -> Result<()> {
    let repo = format!("repo:{repo}");
    conn.execute(
        "INSERT INTO cat_meta(key, value) VALUES ('code_repo', ?1) ON CONFLICT(key) DO NOTHING",
        [&repo],
    )
    .sql()?;
    let bound: String = conn
        .query_row(
            "SELECT value FROM cat_meta WHERE key = 'code_repo'",
            [],
            |r| r.get(0),
        )
        .sql()?;
    if bound != repo {
        return Err(CodeRefused::ForeignRepository.into());
    }
    Ok(())
}

/// Upsert every node's row: an existing row of the same kind and stable key keeps its id and
/// its first-seen commit, a new key gets a fresh id. Returns the local id of every key.
fn upsert_rows(
    conn: &Connection,
    ws: &str,
    input: &CodeLayerInput,
    upsert: &mut dyn FnMut(&Connection, &NodeId, &NewNode) -> Result<i64>,
) -> Result<HashMap<String, LocalId>> {
    let mut known: HashMap<(String, String), (String, Option<String>)> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT kind, dup_key, id, json_extract(props, '$.first_seen') FROM node
                 WHERE workspace_id = ?1 AND kind IN (?2, ?3, ?4) AND dup_key IS NOT NULL
                   AND lifecycle <> 'purged'",
            )
            .sql()?;
        let kinds = [CodeKind::Symbol, CodeKind::File, CodeKind::Local].map(CodeKind::stored);
        let rows = stmt
            .query_map(rusqlite::params![ws, kinds[0], kinds[1], kinds[2]], |r| {
                Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?)))
            })
            .sql()?;
        for row in rows {
            let (k, v) = row.sql()?;
            known.insert(k, v);
        }
    }
    let mut rids = HashMap::with_capacity(input.nodes.len());
    for node in &input.nodes {
        let found = known.get(&(node.kind.stored().to_owned(), node.key.clone()));
        let (id, first_seen) = match found {
            Some((id, first)) => (
                NodeId::parse(id).map_err(|e| StoreError::Backend {
                    source: BackendSource::new(e),
                })?,
                first.clone().unwrap_or_else(|| input.commit.to_string()),
            ),
            None => (NodeId::new(), input.commit.to_string()),
        };
        let rid = upsert(conn, &id, &row(node, &first_seen))?;
        if rids.insert(node.key.clone(), local(rid)?).is_some() {
            return Err(CodeRefused::DuplicateKey.into());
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
    if node.kind != CodeKind::File {
        put("name", Some(&node.name));
    }
    if node.kind == CodeKind::Symbol {
        put("label", Some(&node.label));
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
    rids: &HashMap<String, LocalId>,
    rel: impl Fn(&str) -> Option<RelId>,
) -> Result<Child> {
    let id = |key: &str| {
        rids.get(key)
            .copied()
            .ok_or_else(|| StoreError::from(CodeRefused::Dangling))
    };
    let mut nodes = Vec::with_capacity(input.nodes.len());
    for n in &input.nodes {
        let definition = Definition {
            file: n.file.as_deref().map(id).transpose()?,
            def: n.def,
            enclosing: n.enclosing,
            roles: n.roles,
        };
        let occurrences = if n.occurrences.is_empty() {
            None
        } else {
            let count = u32::try_from(n.occurrences.len()).map_err(|_| CodeRefused::TooLarge)?;
            let mut out = Vec::with_capacity(5 + n.occurrences.len() * Occurrence::BYTES);
            out.push(FACT_VERSION);
            out.extend_from_slice(&count.to_le_bytes());
            for o in &n.occurrences {
                out.extend_from_slice(&id(&o.file)?.0.to_le_bytes());
                put_range(&mut out, Some(o.range));
                out.extend_from_slice(&o.roles.to_le_bytes());
                let enclosing = o.enclosing.as_deref().map(id).transpose()?;
                out.extend_from_slice(&enclosing.map_or(0, |e| e.0).to_le_bytes());
            }
            Some(out)
        };
        let snippet = n.snippet.as_ref().map(|s| {
            let mut out = Vec::with_capacity(1 + s.len());
            out.push(FACT_VERSION);
            out.extend_from_slice(s.as_bytes());
            out
        });
        nodes.push(Resolved {
            node: id(&n.key)?,
            facts: [Some(definition.encode()), occurrences, snippet],
        });
    }
    let mut edges = BTreeMap::new();
    for e in &input.edges {
        let rel =
            rel(e.rel.stored()).ok_or_else(|| StoreError::UnknownRel(e.rel.stored().to_owned()))?;
        let weight = i64::from(e.weight).saturating_mul(1_000_000);
        edges.insert((id(&e.src)?, rel, id(&e.dst)?), weight);
    }
    Ok(Child { nodes, edges })
}

/// Every node, fact and edge of `child` added: a base's records.
fn base_records(child: &Child) -> Records {
    let mut r = Records::default();
    for n in &child.nodes {
        r.nodes.push(NodeOp {
            node: n.node,
            kind: OpKind::Add,
        });
        for (key, fact) in FACT_KEYS.iter().zip(&n.facts) {
            if let Some(payload) = fact {
                r.facts.push(FactOp {
                    node: n.node,
                    key: *key,
                    kind: OpKind::Add,
                    payload: payload.clone(),
                });
            }
        }
    }
    for (&(src, rel, dst), &weight) in &child.edges {
        r.edges.push(EdgeOp {
            src,
            rel,
            dst,
            kind: OpKind::Add,
            attr: Attr { weight, ts: 0 },
        });
    }
    r
}

/// The records that turn the parent's view into `child` (Wave 2 7.8, explicit removals): a
/// vanished node is removed (its edges and facts go with it), a cleared fact and a vanished
/// edge between surviving nodes are removed, a new or changed one is added; an edge whose
/// weight is unchanged keeps the parent's attributes.
fn diff(parent: &View<'_>, child: &Child, budget: &QueryBudget) -> Result<Records> {
    let mut r = Records::default();
    let present: HashSet<LocalId> = child.nodes.iter().map(|n| n.node).collect();
    for n in parent.nodes(budget) {
        let n = n.map_err(graph_error)?;
        if !present.contains(&n) {
            r.nodes.push(NodeOp {
                node: n,
                kind: OpKind::Remove,
            });
        }
    }
    let mut kept: HashMap<(LocalId, RelId, LocalId), i64> = HashMap::new();
    for n in &child.nodes {
        let had = parent.contains(n.node);
        if !had {
            r.nodes.push(NodeOp {
                node: n.node,
                kind: OpKind::Add,
            });
        }
        for (key, fact) in FACT_KEYS.iter().zip(&n.facts) {
            let old = if had { parent.fact(n.node, *key) } else { None };
            let kind = match (old, fact) {
                (Some(old), Some(new)) if old == new.as_slice() => continue,
                (_, Some(_)) => OpKind::Add,
                (Some(_), None) => OpKind::Remove,
                (None, None) => continue,
            };
            r.facts.push(FactOp {
                node: n.node,
                key: *key,
                kind,
                payload: fact.clone().unwrap_or_default(),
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

/// The chain of `view` at the pin, as extent ids in order.
fn chain_ids(pin: &Pin, tx: &Connection, view: &ViewName) -> Result<Vec<ExtentId>> {
    Ok(pin
        .load_view(tx, view, &CLASSES[1..])?
        .chain()
        .iter()
        .map(|e| e.id)
        .collect())
}

/// The chain of `view` the writer transaction sees.
fn writer_chain(conn: &Connection, view: &ViewName) -> Result<Vec<ExtentId>> {
    let mut stmt = conn
        .prepare("SELECT extent_id FROM cat_view_extent WHERE view = ?1 ORDER BY position")
        .sql()?;
    let ids = stmt
        .query_map([view.to_string()], |r| uint(r, 0).map(ExtentId))
        .sql()?;
    ids.collect::<rusqlite::Result<_>>().sql()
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
    fn fold(
        &self,
        _pin: &Pin,
        _extents: &[ExtentRef],
        _budget: &QueryBudget,
    ) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Purges nothing yet (the purge work folds the views holding a purged rid).
    fn purge(
        &self,
        _pin: &Pin,
        _extent: &ExtentRef,
        _rids: &[i64],
        _budget: &QueryBudget,
    ) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Rebuilds nothing yet (the rebuild work marks code views `needs_reimport`).
    fn rebuild(&self, _catalog: &Catalog, _rows: &mut Connection) -> Result<()> {
        Ok(())
    }
}
