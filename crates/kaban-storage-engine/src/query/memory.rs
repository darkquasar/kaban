//! The memory tools as named statements on the query surface (spec 11 T18, QRY-05, DEL-06).
//!
//! ```text
//!   MemoryStore::traverse  ==> bounds, change head, starts checked (active, in scope)
//!     per hop  ==> hop at `main`, paged by (src, rel, dst), filters before any cut
//!              ==> far ends kept when active and in scope (row id, kind only), at most
//!                  1500 new ones (the graph cap); `node_kinds` matches take the lowest
//!                  row ids at the cut depth
//!   end        ==> kept nodes and their edges read whole; the change head still the first
//!
//!   recall hop  ==> one `edges` statement per relation set, both directions, far ends
//!                   active (or archived on request) and in scope, the new ones capped
//!   duplicates  ==> one `nodes` statement (workspace, `dup_key`, active), rows read by id,
//!                   the change head still the first
//!   stats       ==> physical counts by kind and relation, one aggregate statement each,
//!                   both in the caller's one read transaction
//! ```
//!
//! One walk is one request: every statement runs under one [`QueryBudget`] (the rows already
//! read are charged against it while they are read, what the walk keeps before it is built,
//! and the deadline checked through hydration), and the walk reads one state of the database or is refused
//! (`generation`): the store's change head is read before the first statement and compared
//! after the last row read, and no write ever moves it back.

use super::{ROW_CEILING, charge, execute, refused};
use crate::ontology;
use crate::rows::{NODE_BODY, NODE_COLS, decoded_size, row_edge, row_node_at};
use crate::sql_error::SqlResultExt;
use crate::sqlite::SqliteStore;
use kaban_core::query_budget::QueryBudget;
use kaban_core::{
    ChangeLogStore, Node, QueryLimits, Result, SqlValue, Statement, StoreError, TraverseQuery,
    TraverseResult, ViewName,
};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

/// The graph cap: the distinct new nodes one hop statement of `traverse` may reach (QRY-09).
const GRAPH_CAP: usize = ROW_CEILING as usize;

/// SQLite's bound on the parameters of one statement (`SQLITE_MAX_VARIABLE_NUMBER`).
pub(crate) const MAX_BINDS: usize = 32_766;

/// One hop of `traverse`: the edges leaving (`out`) and entering (`in`) the `frontier` ids that
/// pass the relation and edge filter of `q`, each once, in `(src, rel, dst)` order (unique, so
/// pages never overlap or skip). Its parameters are the frontier ids, then the filter values
/// (each once); the page offset is the one after them, and a statement needing more than
/// SQLite binds is refused (`binds`). Only the `edges` view and `IN` lists of bound values: the
/// declared read model has no JSON table functions.
fn hop(q: &TraverseQuery, frontier: &[String]) -> Result<(String, Vec<SqlValue>)> {
    let mut params: Vec<SqlValue> = frontier.iter().cloned().map(SqlValue::Text).collect();
    let ids = placeholders(1, frontier.len());
    let mut filter = String::new();
    let edge_filter = q.edge_filter.as_ref();
    let mut keep = |column: &str, values: BTreeSet<String>| {
        if !values.is_empty() {
            let list = placeholders(params.len() + 1, values.len());
            let _ = write!(filter, " AND {column} IN ({list})");
            params.extend(values.into_iter().map(SqlValue::Text));
        }
    };
    keep("rel", q.rels.iter().cloned().collect());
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
    if params.len() + 1 > MAX_BINDS {
        return Err(super::limit("binds", (params.len() + 1) as u64));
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
    Ok((sql, params))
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
pub(crate) struct Request<'s> {
    store: &'s SqliteStore,
    limits: QueryLimits,
    budget: QueryBudget,
    retained: kaban_core::query_budget::BudgetLease,
    head: u64,
}

impl<'s> Request<'s> {
    pub(crate) fn new(store: &'s SqliteStore) -> Result<Self> {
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
    /// page by page until a page is not cut, each page handed to `each`: a page is charged
    /// while `each` reads it and released after, so only what `each` keeps (charged through
    /// [`Self::hold`] before it is built) outlives its page.
    fn pages(
        &mut self,
        sql: &str,
        params: &[SqlValue],
        mut each: impl FnMut(&mut Self, &[Vec<SqlValue>]) -> Result<()>,
    ) -> Result<()> {
        let mut offset = 0usize;
        loop {
            let mut page_params = params.to_vec();
            page_params.push(SqlValue::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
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
            let mut held = self.budget.reserve(0)?;
            let bytes: usize = page.rows.iter().flatten().map(cell_bytes).sum();
            charge(&mut held, bytes as u64)?;
            each(self, &page.rows)?;
            if !page.truncated {
                return Ok(());
            }
            offset += page.rows.len();
        }
    }

    /// Hold `bytes` the request returns or keeps until its end: charged to its budget, and
    /// the deadline checked.
    fn hold(&mut self, bytes: usize) -> Result<()> {
        self.budget.check()?;
        charge(&mut self.retained, bytes as u64)
    }

    /// Read the change head again: [`Self::finish`] compares against it from here on.
    pub(crate) fn rebase(&mut self) -> Result<()> {
        self.head = self.store.changes_head()?;
        Ok(())
    }

    /// Refuse the request when a write moved the change head since it began (or was rebased).
    pub(crate) fn finish(self) -> Result<()> {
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

/// The row id and kind of the node `id` when it is active (or archived, when `archived` opts
/// in) in the workspace `ws`: what a walk needs to keep or cut it, without its body.
fn eligible(
    conn: &Connection,
    id: &str,
    ws: Option<&str>,
    archived: bool,
) -> Result<Option<(i64, String)>> {
    conn.prepare_cached(
        "SELECT rid, kind FROM node WHERE id=?1 \
         AND (lifecycle='active' OR (?3 AND lifecycle='archived')) \
         AND (?2 IS NULL OR workspace_id=?2)",
    )
    .sql()?
    .query_row(rusqlite::params![id, ws, archived], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .optional()
    .sql()
}

/// A request's bound outside the shipped ceilings (`QueryLimit` naming it): `limit` 1 to 1500,
/// `max_depth` 1 to 4. A server's `[traverse]` may set lower ones; its caller refuses those.
fn check_bounds(q: &TraverseQuery) -> Result<()> {
    let ceiling = kaban_core::config::Traverse::default();
    for (name, value, max) in [
        ("limit", q.limit, ceiling.max_limit as usize),
        (
            "max_depth",
            usize::from(q.max_depth),
            usize::from(ceiling.max_depth),
        ),
    ] {
        if value == 0 || value > max {
            return Err(super::limit(name, value as u64));
        }
    }
    Ok(())
}

/// The walk's state: the kept nodes by row id in (depth, row id) order, every node walked
/// (kept or passed through) and the next frontier.
#[derive(Default)]
struct Walk {
    kept: Vec<(i64, String)>,
    seen: HashSet<String>,
    frontier: Vec<String>,
}

impl Walk {
    /// Take one depth, `reached` (row id to id and kind): the lowest [`GRAPH_CAP`] row ids join
    /// the frontier, those `node_kinds` keeps take the free slots of `limit` in row id order;
    /// `true` when one found no slot or passed the cap (it is left out, walked no further).
    fn take(&mut self, q: &TraverseQuery, reached: BTreeMap<i64, (String, String)>) -> bool {
        let mut cut = false;
        self.frontier.clear();
        for (rid, (id, kind)) in reached {
            if self.frontier.len() == GRAPH_CAP {
                return true;
            }
            if q.node_kinds.is_empty() || q.node_kinds.contains(&kind) {
                if self.kept.len() == q.limit {
                    cut = true;
                    continue;
                }
                self.kept.push((rid, id.clone()));
            }
            self.seen.insert(id.clone());
            self.frontier.push(id);
        }
        cut
    }
}

/// Bounded traversal (core-spec F6, QRY-09): the active nodes of the queried workspace within
/// `max_depth` hops of the starts, in (depth, row id) order, and the edges among them by id.
/// Every start must be active and in scope (`NotFound` otherwise). Each hop follows only the
/// edges passing the relation and edge filter, to active far ends in scope, so a hidden node
/// never bridges two visible ones. `limit` counts the returned nodes, the starts among them;
/// a node `node_kinds` leaves out is walked through without taking a slot. A hop reaching more
/// than [`GRAPH_CAP`] new nodes, kept or walked through, is cut past the lowest row ids. A cut
/// keeps the lowest row ids of its depth and sets `truncated` (an exact fit when a further hop reaches
/// more); the hop after a cut, within `max_depth`, still reads the edges among the kept nodes.
/// A walk holds row ids, ids and kinds; only the kept nodes and edges are read whole.
///
/// The change head is read before the starts and compared after the last row, so a write in
/// between refuses the walk (`generation`). An ontology change cannot alter `edges` meanwhile:
/// a relation with edge rows never becomes per-commit ([`ontology::extend`]).
pub(crate) fn traverse(store: &SqliteStore, q: &TraverseQuery) -> Result<TraverseResult> {
    check_bounds(q)?;
    let ws = q.workspace_id.as_deref();
    let mut request = Request::new(store)?;
    let mut starts = BTreeMap::new();
    {
        let conn = store.lock();
        validate_filters(&conn, q)?;
        for id in &q.start_ids {
            let (rid, kind) = eligible(&conn, id.as_str(), ws, false)?
                .ok_or_else(|| StoreError::NotFound(id.to_string()))?;
            starts.insert(rid, (id.to_string(), kind));
        }
    }
    store
        .catalog()
        .failpoint(crate::catalog::failpoint::Window::TraverseStarts);
    let mut walk = Walk::default();
    let mut truncated = walk.take(q, starts);
    let mut walked: HashSet<(String, String, String)> = HashSet::new();
    let mut far_ends: HashMap<String, Option<(i64, String)>> = HashMap::new();
    for _ in 0..q.max_depth {
        if walk.frontier.is_empty() {
            break;
        }
        let (sql, params) = hop(q, &walk.frontier)?;
        let near: HashSet<&str> = walk.frontier.iter().map(String::as_str).collect();
        let mut reached: BTreeMap<i64, (String, String)> = BTreeMap::new();
        request.pages(&sql, &params, |request, rows| {
            let conn = store.lock();
            for row in rows {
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
                        let end = eligible(&conn, far, ws, false)?;
                        request.hold(far.len() + end.as_ref().map_or(0, |(_, k)| 8 + k.len()))?;
                        far_ends.insert(far.to_owned(), end);
                    }
                    let Some((rid, kind)) = &far_ends[far] else {
                        continue;
                    };
                    request.hold(src.len() + rel.len() + dst.len())?;
                    walked.insert((src.to_owned(), rel.to_owned(), dst.to_owned()));
                    if !walk.seen.contains(far) && !reached.contains_key(rid) {
                        request.hold(8 + far.len() + kind.len())?;
                        reached.insert(*rid, (far.to_owned(), kind.clone()));
                    }
                }
            }
            Ok(())
        })?;
        if truncated {
            break;
        }
        truncated = walk.take(q, reached);
    }
    let ids: HashSet<&str> = walk.kept.iter().map(|(_, id)| id.as_str()).collect();
    let conn = store.lock();
    let mut nodes = Vec::with_capacity(walk.kept.len());
    {
        let mut st = conn
            .prepare_cached(&format!("SELECT {NODE_COLS} FROM node WHERE rid=?1"))
            .sql()?;
        for (rid, _) in &walk.kept {
            request.budget.check()?;
            let mut rows = st.query([rid]).sql()?;
            let row = rows
                .next()
                .sql()?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)
                .sql()?;
            // charged at its decoded size before the body is decoded
            request.hold(decoded_size::<Node>(row, Some(NODE_BODY)).sql()?)?;
            nodes.push(row_node_at(row, 0).sql()?);
        }
    }
    let mut edges = Vec::new();
    {
        let mut st = conn
            .prepare_cached(
                "SELECT e.id, s.id, d.id, e.rel, e.confidence, e.created_at, e.props FROM edge e \
                 JOIN node s ON s.rid=e.src JOIN node d ON d.rid=e.dst \
                 WHERE s.id=?1 AND e.rel=?2 AND d.id=?3",
            )
            .sql()?;
        for (src, rel, dst) in &walked {
            request.budget.check()?;
            if !(ids.contains(src.as_str()) && ids.contains(dst.as_str())) {
                continue;
            }
            let mut rows = st.query([src, rel, dst]).sql()?;
            if let Some(row) = rows.next().sql()? {
                request.hold(decoded_size::<kaban_core::Edge>(row, None).sql()?)?;
                edges.push(row_edge(row).sql()?);
            }
        }
    }
    drop(conn);
    request.finish()?;
    edges.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(TraverseResult {
        nodes,
        edges,
        truncated,
    })
}

/// A recall `limit` above the shipped ceiling of 1500 (`QueryLimit` naming it, QRY-09); 0
/// asks for the default.
pub(crate) fn check_recall_limit(limit: usize) -> Result<()> {
    if limit > ROW_CEILING as usize {
        return Err(super::limit("limit", limit as u64));
    }
    Ok(())
}

/// A neighbour one recall hop reached: its row id, id and the relation of the edge met.
pub(crate) type Neighbour = (i64, String, String);

/// One recall hop group's result: each frontier id's neighbours.
pub(crate) type HopGroup = HashMap<String, Vec<Neighbour>>;

/// One hop of recall's graph expansion (core-spec F3, QRY-09) under `request`: each group is a
/// relation set (`None`: every relation) and the frontier ids expanding along it, read as one
/// statement over `edges` in both directions, paged in `(src, rel, dst)` order. A far end
/// counts when it is active in `ws`, or archived and `archived` opts in. Per group, each
/// frontier id's neighbours in (row id, outgoing first, relation) order, one per edge end: a
/// self-loop yields its node twice, each parallel edge once. `expand_cap` counts the distinct
/// new nodes a group reaches (an edge back to one of its own frontier ids never counts and is
/// never cut); past it the lowest row ids are kept and the hop reports the cut (`true`).
pub(crate) fn recall_hop(
    request: &mut Request<'_>,
    groups: &[(Option<BTreeSet<String>>, BTreeSet<String>)],
    ws: Option<&str>,
    archived: bool,
    expand_cap: u32,
) -> Result<(Vec<HopGroup>, bool)> {
    let mut cut = false;
    let mut far_ends: HashMap<String, Option<i64>> = HashMap::new();
    let mut out = Vec::with_capacity(groups.len());
    for (rels, ids) in groups {
        let q = TraverseQuery {
            rels: rels.iter().flatten().cloned().collect(),
            ..TraverseQuery::default()
        };
        let frontier: Vec<String> = ids.iter().cloned().collect();
        let (sql, params) = hop(&q, &frontier)?;
        let mut adjacent: HashMap<String, Vec<(i64, bool, String, String)>> = HashMap::new();
        let store = request.store;
        request.pages(&sql, &params, |request, rows| {
            let conn = store.lock();
            for row in rows {
                let [src, rel, dst] = row.as_slice() else {
                    return Err(refused("edges", "unexpected row"));
                };
                let (src, rel, dst) = (text(src)?, text(rel)?, text(dst)?);
                for (near, far, outgoing) in [(src, dst, true), (dst, src, false)] {
                    if !ids.contains(near) {
                        continue;
                    }
                    if !far_ends.contains_key(far) {
                        let end = eligible(&conn, far, ws, archived)?.map(|(rid, _)| rid);
                        request.hold(far.len() + 8)?;
                        far_ends.insert(far.to_owned(), end);
                    }
                    if let Some(rid) = far_ends[far] {
                        request.hold(16 + near.len() + rel.len() + far.len())?;
                        adjacent.entry(near.to_owned()).or_default().push((
                            rid,
                            !outgoing,
                            rel.to_owned(),
                            far.to_owned(),
                        ));
                    }
                }
            }
            Ok(())
        })?;
        // the new nodes the group reaches: an edge back to one of its own sources adds to that
        // source's score and is never cut, nor counted against `expand_cap`
        let reached: BTreeSet<i64> = adjacent
            .values()
            .flatten()
            .filter(|n| !ids.contains(&n.3))
            .map(|n| n.0)
            .collect();
        // the first row id past the cap, when the group reaches more than `expand_cap` nodes
        let past = reached.iter().nth(expand_cap as usize).copied();
        cut |= past.is_some();
        out.push(
            adjacent
                .into_iter()
                .map(|(near, mut ends)| {
                    ends.retain(|end| ids.contains(&end.3) || past.is_none_or(|past| end.0 < past));
                    ends.sort();
                    let ends = ends.into_iter().map(|(rid, _, rel, far)| (rid, far, rel));
                    (near, ends.collect())
                })
                .collect(),
        );
    }
    Ok((out, cut))
}

/// `stats`' physical counts (QRY-05: unchanged numbers): every `node` row of the workspace by
/// kind, and every `edge` row with both endpoints in it by relation (`ws` `None`: all). They
/// count rows the `nodes` and `edges` views hide (tombstoned and purged ones), so they read
/// the tables, one aggregate statement each; `conn` holds the read transaction that makes
/// them (and the caller's other reads) one state.
pub(crate) fn stats_counts(
    conn: &Connection,
    ws: Option<&str>,
) -> Result<(HashMap<String, i64>, HashMap<String, i64>)> {
    const BY_KIND: &str = "SELECT n.kind, count(*) FROM node n \
        WHERE (?1 IS NULL OR n.workspace_id = ?1) GROUP BY n.kind";
    const BY_REL: &str = "SELECT e.rel, count(*) FROM edge e \
        JOIN node s ON s.rid=e.src JOIN node d ON d.rid=e.dst \
        WHERE (?1 IS NULL OR (s.workspace_id = ?1 AND d.workspace_id = ?1)) GROUP BY e.rel";
    let count = |sql: &str| -> Result<HashMap<String, i64>> {
        conn.prepare_cached(sql)
            .sql()?
            .query_map([ws], |r| Ok((r.get(0)?, r.get(1)?)))
            .sql()?
            .collect::<rusqlite::Result<_>>()
            .sql()
    };
    Ok((count(BY_KIND)?, count(BY_REL)?))
}

/// The near-duplicate read of `remember` (QRY-05): the active nodes of workspace `ws` carrying
/// `dup_key`, oldest first by (`created_at`, id), found through one `nodes` statement (the
/// indexed workspace and key lookup) and read whole by id, page by page. A node that stops
/// being active between the two is left out, and a write anywhere in the store meanwhile
/// refuses the read (`generation`): an insert could have shifted a page.
pub(crate) fn duplicates(store: &SqliteStore, ws: &str, dup_key: &str) -> Result<Vec<Node>> {
    const SQL: &str = "SELECT id FROM nodes WHERE lifecycle='active' AND workspace=?1 \
        AND dup_key=?2 ORDER BY created_at, id LIMIT -1 OFFSET ?3";
    let mut request = Request::new(store)?;
    let mut nodes = Vec::new();
    request.pages(
        SQL,
        &[SqlValue::Text(ws.into()), SqlValue::Text(dup_key.into())],
        |request, rows| {
            let conn = store.lock();
            let mut st = conn
                .prepare_cached(&format!(
                    "SELECT {NODE_COLS} FROM node WHERE id=?1 AND lifecycle='active'"
                ))
                .sql()?;
            for row in rows {
                let [id] = row.as_slice() else {
                    return Err(refused("nodes", "unexpected row"));
                };
                request.budget.check()?;
                let mut found = st.query([text(id)?]).sql()?;
                if let Some(row) = found.next().sql()? {
                    request.hold(decoded_size::<Node>(row, Some(NODE_BODY)).sql()?)?;
                    nodes.push(row_node_at(row, 0).sql()?);
                }
            }
            Ok(())
        },
    )?;
    request.finish()?;
    Ok(nodes)
}
