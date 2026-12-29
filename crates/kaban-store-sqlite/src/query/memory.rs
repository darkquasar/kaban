//! The memory tools as named statements on the query surface (spec 11 T18, QRY-05, DEL-06).
//!
//! ```text
//!   MemoryStore::traverse  ==> starts checked (active, in scope) on the store's rows
//!     per hop  ==> hop at `main`, paged by (src, rel, dst), filters before any cut
//!              ==> far ends kept when active and in scope; lowest row ids at the cut depth
//!   end        ==> edges hydrated by (src, rel, dst); the change head still the one read first
//! ```
//!
//! One walk is one request: every statement runs under one [`QueryBudget`] (the rows already
//! read are charged against it), and the walk reads one state of the database or is refused
//! (`generation`): the store's change head is read before the first statement and compared
//! after the last row read, and no write ever moves it back.

use super::{ROW_CEILING, charge, execute, refused};
use crate::ontology;
use crate::rows::{NODE_COLS, row_edge, row_node_at};
use crate::sql_error::SqlResultExt;
use crate::sqlite::{SqliteStore, in_workspace};
use kaban_core::query_budget::QueryBudget;
use kaban_core::{
    ChangeLogStore, Lifecycle, Node, QueryLimits, Result, SqlValue, Statement, StoreError,
    TraverseQuery, TraverseResult, ViewName,
};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

/// One hop of `traverse`: the edges leaving (`out`) and entering (`in`) the `frontier` ids that
/// pass the relation and edge filter of `q`, each once, in `(src, rel, dst)` order (unique, so
/// pages never overlap or skip). Its parameters are the frontier ids, then the filter values; the
/// page offset is the one after them. Only the `edges` view and `IN` lists of bound values: the
/// declared read model has no JSON table functions.
fn hop(q: &TraverseQuery, frontier: &[String]) -> (String, Vec<SqlValue>) {
    let mut params: Vec<SqlValue> = frontier.iter().cloned().map(SqlValue::Text).collect();
    let ids = placeholders(1, frontier.len());
    let mut filter = String::new();
    let edge_filter = q.edge_filter.as_ref();
    let mut keep = |column: &str, values: Vec<String>| {
        if !values.is_empty() {
            let list = placeholders(params.len() + 1, values.len());
            let _ = write!(filter, " AND {column} IN ({list})");
            params.extend(values.into_iter().map(SqlValue::Text));
        }
    };
    keep("rel", q.rels.clone());
    keep(
        "producer",
        edge_filter
            .into_iter()
            .flat_map(|f| &f.producers)
            .map(|p| p.as_str().to_owned())
            .collect(),
    );
    keep(
        "method",
        edge_filter
            .into_iter()
            .flat_map(|f| &f.methods)
            .map(|m| m.as_str().to_owned())
            .collect(),
    );
    if let Some(min) = edge_filter.and_then(|f| f.min_score) {
        params.push(SqlValue::Real(f64::from(min.0) / 10_000.0));
        let _ = write!(filter, " AND score >= ?{}", params.len());
    }
    let sides: Vec<String> = [
        (q.direction.follows_out(), "src"),
        (q.direction.follows_in(), "dst"),
    ]
    .into_iter()
    .filter(|(follows, _)| *follows)
    .map(|(_, end)| format!("SELECT src, rel, dst FROM edges WHERE {end} IN ({ids}){filter}"))
    .collect();
    let sql = format!(
        "{} ORDER BY 1, 2, 3 LIMIT -1 OFFSET ?{}",
        sides.join(" UNION "),
        params.len() + 1
    );
    (sql, params)
}

/// `?first, ..` for `count` numbered parameters.
fn placeholders(first: usize, count: usize) -> String {
    (first..first + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One request of named memory statements: its budget, the rows it holds charged to it, and
/// the change head it reads.
struct Request<'s> {
    store: &'s SqliteStore,
    limits: QueryLimits,
    budget: QueryBudget,
    retained: kaban_core::query_budget::BudgetLease,
    head: u64,
}

impl<'s> Request<'s> {
    fn new(store: &'s SqliteStore) -> Result<Self> {
        let limits = QueryLimits {
            rows: ROW_CEILING,
            ..QueryLimits::default()
        };
        let budget = QueryBudget::new(limits.memory_bytes, Some(limits.time));
        let retained = budget.reserve(0)?;
        Ok(Self {
            head: store.changes_head()?,
            store,
            limits,
            budget,
            retained,
        })
    }

    /// Every row of `sql` at `main` with `params` and the page offset as the last parameter,
    /// page by page until a page is not cut.
    fn rows(&mut self, sql: &str, params: &[SqlValue]) -> Result<Vec<Vec<SqlValue>>> {
        let mut out: Vec<Vec<SqlValue>> = Vec::new();
        loop {
            let mut page_params = params.to_vec();
            page_params.push(SqlValue::Integer(
                i64::try_from(out.len()).unwrap_or(i64::MAX),
            ));
            let statement = Statement {
                sql: sql.into(),
                params: page_params,
                view: ViewName::Main,
            };
            let page = execute(
                self.store,
                self.store.statement_db(),
                &statement,
                &self.limits,
                &self.budget,
            )?;
            let bytes: usize = page.rows.iter().flatten().map(cell_bytes).sum();
            charge(&mut self.retained, bytes as u64)?;
            out.extend(page.rows);
            if !page.truncated {
                return Ok(out);
            }
        }
    }

    /// Refuse the request when a write moved the change head since it began.
    fn finish(self) -> Result<()> {
        if self.store.changes_head()? != self.head {
            return Err(refused(
                "generation",
                "the memory graph changed while it was read",
            ));
        }
        Ok(())
    }
}

fn cell_bytes(v: &SqlValue) -> usize {
    match v {
        SqlValue::Text(s) => s.len(),
        SqlValue::Blob(b) => b.len(),
        SqlValue::Null | SqlValue::Integer(_) | SqlValue::Real(_) => 8,
    }
}

fn text(v: &SqlValue) -> Result<&str> {
    match v {
        SqlValue::Text(s) => Ok(s),
        _ => Err(refused("edges", "unexpected cell")),
    }
}

/// EN-F46: every `node_kinds` entry is a declared label and every `rels` entry a declared
/// relationship type of the loaded ontology; the first undeclared name is the error, rendered
/// as its class alone (RW3-6). Runs before the walk, so a filter never matches nothing silently.
fn validate_filters(conn: &Connection, q: &TraverseQuery) -> Result<()> {
    for kind in &q.node_kinds {
        if !ontology::kind_exists(conn, kind)? {
            return Err(StoreError::UnknownKind(kind.clone()));
        }
    }
    for rel in &q.rels {
        if ontology::rel_def(conn, rel)?.is_none() {
            return Err(StoreError::UnknownRel(rel.clone()));
        }
    }
    Ok(())
}

/// The row id and row of the node `id` when it is active in the workspace `ws`.
fn visible(conn: &Connection, id: &str, ws: Option<&str>) -> Result<Option<(i64, Node)>> {
    let row = conn
        .prepare_cached(&format!(
            "SELECT rid, {NODE_COLS} FROM node WHERE id=?1 AND lifecycle <> 'purged'"
        ))
        .sql()?
        .query_row([id], |r| Ok((r.get::<_, i64>(0)?, row_node_at(r, 1)?)))
        .optional()
        .sql()?;
    Ok(row.filter(|(_, n)| n.lifecycle == Lifecycle::Active && in_workspace(n, ws)))
}

/// Bounded traversal (core-spec F6, QRY-09): the active nodes of the queried workspace within
/// `max_depth` hops of the starts, in (depth, row id) order, and the edges among them by id.
/// Every start must be active and in scope (`NotFound` otherwise). Each hop follows only the
/// edges passing the relation and edge filter, to active far ends in scope, so a hidden node
/// never bridges two visible ones; `limit` counts the returned nodes, the starts among them,
/// and a cut keeps the lowest row ids of its depth and sets `truncated`, an exact fit among
/// them when a further hop reaches more. `node_kinds` filters the output only.
pub(crate) fn traverse(store: &SqliteStore, q: &TraverseQuery) -> Result<TraverseResult> {
    let ws = q.workspace_id.as_deref();
    let mut starts = BTreeMap::new();
    {
        let conn = store.lock();
        validate_filters(&conn, q)?;
        for id in &q.start_ids {
            let (rid, node) = visible(&conn, id.as_str(), ws)?
                .ok_or_else(|| StoreError::NotFound(id.to_string()))?;
            starts.insert(rid, node);
        }
    }
    let mut request = Request::new(store)?;
    let mut truncated = starts.len() > q.limit;
    let mut kept: Vec<Node> = starts.into_values().take(q.limit).collect();
    let mut seen: HashSet<String> = kept.iter().map(|n| n.id.clone()).collect();
    let mut frontier: Vec<String> = kept.iter().map(|n| n.id.clone()).collect();
    let mut walked: HashSet<(String, String, String)> = HashSet::new();
    let mut far_ends: HashMap<String, Option<(i64, Node)>> = HashMap::new();
    for _ in 0..q.max_depth {
        if truncated || frontier.is_empty() {
            break;
        }
        let (sql, params) = hop(q, &frontier);
        let rows = request.rows(&sql, &params)?;
        let near: HashSet<&str> = frontier.iter().map(String::as_str).collect();
        let mut reached: BTreeMap<i64, Node> = BTreeMap::new();
        let conn = store.lock();
        for row in &rows {
            let [src, rel, dst] = row.as_slice() else {
                return Err(refused("edges", "unexpected row"));
            };
            let (src, rel, dst) = (text(src)?, text(rel)?, text(dst)?);
            let ends = [
                (q.direction.follows_out() && near.contains(src)).then_some(dst),
                (q.direction.follows_in() && near.contains(dst)).then_some(src),
            ];
            for far in ends.into_iter().flatten() {
                if !far_ends.contains_key(far) {
                    far_ends.insert(far.to_owned(), visible(&conn, far, ws)?);
                }
                let Some((rid, node)) = &far_ends[far] else {
                    continue;
                };
                walked.insert((src.to_owned(), rel.to_owned(), dst.to_owned()));
                if !seen.contains(far) {
                    reached.insert(*rid, node.clone());
                }
            }
        }
        drop(conn);
        let room = q.limit - kept.len();
        truncated = reached.len() > room;
        frontier = reached.values().take(room).map(|n| n.id.clone()).collect();
        seen.extend(frontier.iter().cloned());
        kept.extend(reached.into_values().take(room));
    }
    let mut edges = Vec::new();
    {
        let conn = store.lock();
        let mut st = conn
            .prepare_cached(
                "SELECT e.id, s.id, d.id, e.rel, e.confidence, e.created_at, e.props FROM edge e \
                 JOIN node s ON s.rid=e.src JOIN node d ON d.rid=e.dst \
                 WHERE s.id=?1 AND e.rel=?2 AND d.id=?3",
            )
            .sql()?;
        for (src, rel, dst) in &walked {
            if seen.contains(src) && seen.contains(dst) {
                edges.extend(st.query_row([src, rel, dst], row_edge).optional().sql()?);
            }
        }
    }
    request.finish()?;
    kept.retain(|n| q.node_kinds.is_empty() || q.node_kinds.contains(&n.kind));
    let ids: HashSet<&str> = kept.iter().map(|n| n.id.as_str()).collect();
    edges.retain(|e| ids.contains(e.src.as_str()) && ids.contains(e.dst.as_str()));
    edges.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(TraverseResult {
        nodes: kept,
        edges,
        truncated,
    })
}
