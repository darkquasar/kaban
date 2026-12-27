//! Statement-local search and graph scans.
use super::{guard::Guard, refused};
use crate::SqliteStore;
use crate::catalog::class::ExtentClass;
use crate::catalog::{graph_class, pin::Pin, text_class::TextInputs};
use crate::sql_error::SqlResultExt;
use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::text_index::{MatchMode, Searched, SeedFilter, TextHit, TextQuery};
use kaban_core::{NodeId, Result, StoreError, ViewName};
use kaban_index_graph::{Caps, Charged, Direction, LocalId, Reached, RelId, RelSelection};
use kaban_vtab::{
    Arg, ColumnDef, ColumnKind, ConstraintOp, ExecutionPayload, FnError, Plan, PlanInput,
    QueryConnection, Scan, Value,
};
use rusqlite::Transaction;
use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Range;
use std::rc::Rc;

/// The scan strategies a plan hands its scan ([`Plan::strategy`]).
const FULL: i32 = 0;
/// The pinned corpus holds no node: no index to open.
const KNOWN_EMPTY: i32 = 1;
/// `search` with its `id` bound: at most that one hit, with its score.
const POINT_LOOKUP: i32 = 2;

const fn column(name: &'static str, kind: ColumnKind, hidden: bool) -> ColumnDef {
    ColumnDef {
        name,
        kind,
        argument: if hidden {
            Some(Arg { required: true })
        } else {
            None
        },
    }
}

use ColumnKind::{Integer, Real, Text};
/// `search(q, k)`: the top `k` (at most 1500) matches by score, ties by public `NodeId`, emitted
/// in that order; a statement whose matches `k` cut reports `truncated`, as for its final row
/// cap. With `id` bound it answers "is this id a hit, with what score" from the same ranking.
const SEARCH: &[ColumnDef] = &[
    column("id", Text, false),
    column("score", Real, false),
    column("q", Text, true),
    column("k", Integer, true),
];
/// `expand(src, rels, depth, cap)`: `rels` is a comma-separated list of relation names and
/// `cap` bounds the distinct nodes reached from `src` across all of them (GRA-01, GRA-04). Each
/// reached node is one `kind = 'node'` row with its first depth; each edge met, back-edges
/// included, is one `kind = 'edge'` row from `from_id` along `rel` to `id` (GRA-08). A cut
/// reports `truncated`.
const EXPAND: &[ColumnDef] = &[
    column("id", Text, false),
    column("depth", Integer, false),
    column("kind", Text, false),
    column("from_id", Text, false),
    column("rel", Text, false),
    column("src", Text, true),
    column("rels", Text, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
const MODEL: &[ColumnDef] = &[
    column("kind", Text, false),
    column("ontology", Text, false),
    column("declared_name", Text, false),
    column("sql_name", Text, false),
    column("column_name", Text, false),
    column("sql_column", Text, false),
    column("role", Text, false),
    column("per_commit", Integer, false),
];
pub(super) const FUNCTIONS: &[(&str, &[ColumnDef])] =
    &[("search", SEARCH), ("expand", EXPAND), ("model", MODEL)];
pub(super) fn register(conn: &QueryConnection<'_>) -> rusqlite::Result<()> {
    for &(name, columns) in FUNCTIONS {
        kaban_vtab::register_execution(conn, name, columns)?;
    }
    Ok(())
}

pub(super) struct Payload<'a, 'conn> {
    tx: &'a Transaction<'conn>,
    pin: &'a Pin,
    view: &'a ViewName,
    node_ceiling: i64,
    edge_ceiling: i64,
    store: &'a SqliteStore,
    guard: &'a Guard,
    model: &'a super::model::Model,
    text: OnceCell<TextInputs>,
    graph: OnceCell<graph_class::LoadedView<'a>>,
    uses_search: Cell<bool>,
    uses_expand: Cell<bool>,
    /// Each `search(q, k)` ranking this statement computed, kept for its point lookups.
    ranked: RefCell<Vec<(String, usize, Rc<Ranked>)>>,
    pub(super) truncated: Cell<bool>,
    pub(super) error: RefCell<Option<StoreError>>,
}

impl<'a, 'conn> Payload<'a, 'conn> {
    pub(super) fn new(
        tx: &'a Transaction<'conn>,
        pin: &'a Pin,
        view: &'a ViewName,
        store: &'a SqliteStore,
        guard: &'a Guard,
        model: &'a super::model::Model,
    ) -> Result<Self> {
        if *view != ViewName::Main {
            if !matches!(view, ViewName::Code(_)) {
                return Err(refused("view", "unsupported graph view"));
            }
            let live: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.cat_view WHERE name=?1 AND state='live')",
                    [view.to_string()],
                    |row| row.get(0),
                )
                .sql()?;
            if !live {
                return Err(refused("view", "code view unavailable"));
            }
        }
        // The rightmost rowid entries bound the numbers of public node IDs and edges. Capture
        // these statistics in the pin's transaction before SQLite invokes xBestIndex.
        let (node_ceiling, edge_ceiling) = tx
            .query_row(
                "SELECT (SELECT coalesce(max(rid),0) FROM main.node), \
                        (SELECT coalesce(max(rowid),0) FROM main.edge)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .sql()?;
        Ok(Self {
            tx,
            pin,
            view,
            node_ceiling,
            edge_ceiling,
            store,
            guard,
            model,
            text: OnceCell::new(),
            graph: OnceCell::new(),
            uses_search: Cell::new(false),
            uses_expand: Cell::new(false),
            ranked: RefCell::new(Vec::new()),
            truncated: Cell::new(false),
            error: RefCell::new(None),
        })
    }
    /// Costs from the arguments and the pin's statistics, never from SQL (wave 2 item 7.1).
    pub(super) fn plan(&self, name: &'static str, input: &PlanInput<'_>) -> Plan {
        let bound = |arg: &str| {
            input.bound.iter().find_map(|b| match &b.value {
                Some(Value::Integer(n)) if b.name == arg => Some(*n),
                _ => None,
            })
        };
        let estimate = |rows: i64| Plan {
            rows: rows.max(1),
            cost: 10.0 + f64::from(u32::try_from(rows.max(1)).unwrap_or(u32::MAX)),
            ..Default::default()
        };
        let ceiling = i64::from(super::ROW_CEILING);
        match name {
            "model" => Plan {
                rows: i64::try_from(self.model.rows.len()).unwrap_or(i64::MAX),
                ..Default::default()
            },
            "search" => {
                self.uses_search.set(true);
                let strategy = if self.node_ceiling == 0 {
                    KNOWN_EMPTY
                } else {
                    FULL
                };
                // Rows come out by (score desc, id asc); a prefix of that order is satisfied.
                let emitted = [("score", true), ("id", false)];
                let consumes_order = input.order_by.len() <= emitted.len()
                    && input
                        .order_by
                        .iter()
                        .zip(emitted)
                        .all(|(term, (name, desc))| term.name == name && term.desc == desc);
                let lookup = input
                    .constraints
                    .iter()
                    .position(|c| c.column == "id" && c.op == ConstraintOp::Eq && c.binary);
                if let Some(bit) = lookup {
                    // One ranking per statement serves every lookup: each is a probe of it.
                    return Plan {
                        rows: 1,
                        cost: 2.0,
                        point_lookup: true,
                        consumes: 1 << bit,
                        consumes_order: true,
                        strategy: if strategy == FULL {
                            POINT_LOOKUP
                        } else {
                            strategy
                        },
                        ..Default::default()
                    };
                }
                let k = bound("k").unwrap_or(50).clamp(1, ceiling);
                Plan {
                    strategy,
                    consumes_order,
                    ..estimate(k.min(self.node_ceiling))
                }
            }
            _ => {
                self.uses_expand.set(true);
                // The average out-degree (rounded up, at least 1) over every relation of the
                // main graph stands in for the requested ones: the pin holds no per-relation
                // counts. Reached nodes grow by that factor per hop until `cap` stops them.
                let nodes_seen = self.node_ceiling.max(1);
                let degree = (self.edge_ceiling.max(1) + nodes_seen - 1) / nodes_seen;
                let cap = bound("cap").unwrap_or(50).clamp(1, ceiling);
                let depth = bound("max_depth").unwrap_or(1).clamp(1, 255);
                let (mut nodes, mut ring) = (0_i64, 1_i64);
                for _ in 0..depth {
                    ring = ring.saturating_mul(degree);
                    nodes = nodes.saturating_add(ring).min(cap);
                }
                // Each reached node is one row, and so is each edge met from it.
                estimate(nodes.saturating_mul(1 + degree))
            }
        }
    }
    /// Only the classes requested by the prepared statement, through its held transaction.
    pub(super) fn load(&self, budget: &QueryBudget) -> Result<()> {
        if self.uses_search.get() && self.node_ceiling != 0 {
            let text = self.store.catalog().pinned_text(self.pin, self.tx)?;
            self.text
                .set(text)
                .map_err(|_| refused("search", "text was already loaded"))?;
        }
        if self.uses_expand.get() {
            let classes = match self.view {
                ViewName::Main => graph_class::CLASSES,
                ViewName::Code(_) => &[ExtentClass::CodeLayer, ExtentClass::CodeBase],
                _ => return Err(refused("view", "unsupported graph view")),
            };
            let graph = graph_class::load_view(self.tx, self.pin, self.view, classes, budget)?;
            self.graph
                .set(graph)
                .map_err(|_| refused("expand", "graph was already loaded"))?;
        }
        Ok(())
    }
    fn scan(&self, name: &str, scan: &Scan<'_>, budget: &QueryBudget) -> Result<Cursor> {
        // The next row holds two Values and a public UUID string during transfer to SQLite.
        let mut storage = budget.reserve(256)?;
        let data = match (name, scan.args) {
            ("model", []) => {
                super::charge(&mut storage, self.model.max_row_bytes)?;
                Data::Model(0)
            }
            ("search", [Value::Text(q), Value::Integer(k)]) => {
                // The request's own bound comes first: an empty corpus cannot hide a bad one.
                if *k > i64::from(super::ROW_CEILING) {
                    return Err(super::limit("k", k.unsigned_abs()));
                }
                let k = usize::try_from(*k).map_err(|_| refused("search", "invalid k"))?;
                if scan.strategy == KNOWN_EMPTY || k == 0 {
                    Data::Empty
                } else {
                    let ranked = self.ranked(q, k, budget)?;
                    let next = match (scan.strategy, scan.bound) {
                        (POINT_LOOKUP, [id]) => {
                            let at = ranked.hits.iter().position(
                                |(hit, _)| matches!(&id.value, Value::Text(id) if id == hit),
                            );
                            at.map_or(0..0, |at| at..at + 1)
                        }
                        _ => 0..ranked.hits.len(),
                    };
                    Data::Search { ranked, next }
                }
            }
            (
                "expand",
                [
                    Value::Text(src),
                    Value::Text(rels),
                    Value::Integer(depth),
                    Value::Integer(cap),
                ],
            ) => {
                // The request's own bounds come first: no graph lookup can hide a bad one.
                if *cap > i64::from(super::ROW_CEILING) {
                    return Err(super::limit("cap", cap.unsigned_abs()));
                }
                let caps = Caps {
                    depth: u8::try_from(*depth)
                        .ok()
                        .filter(|d| *d > 0)
                        .ok_or_else(|| refused("depth", "expand depth must be 1 to 255"))?,
                    rows: u32::try_from(*cap)
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| refused("cap", "expand cap must be at least 1"))?,
                };
                let graph = self
                    .graph
                    .get()
                    .ok_or_else(|| refused("expand", "no pinned graph inputs"))?;
                // At most one name per input byte, each held with its id.
                super::charge(
                    &mut storage,
                    (rels.len() as u64).saturating_mul(1 + size_of::<(RelId, String)>() as u64),
                )?;
                let mut names = Vec::new();
                for name in rels.split(',') {
                    if *self.view == ViewName::Main && self.model.per_commit.contains(name) {
                        return Err(refused(
                            "rels",
                            &format!("per_commit relation {name} is reached at a code@ view"),
                        ));
                    }
                    let id = graph
                        .rel_id(name)
                        .ok_or_else(|| refused("rels", &format!("unknown relation {name}")))?;
                    names.push((id, name.to_owned()));
                }
                let source =
                    NodeId::parse(src).map_err(|_| refused("expand", "invalid source NodeId"))?;
                match self.guard.id_lookup(|| graph.node_id_to_rid(&source))? {
                    Some(source) => {
                        let reached = kaban_index_graph::expand(
                            &graph.view(budget)?,
                            &[source],
                            &RelSelection::only(names.iter().map(|(id, _)| *id).collect()),
                            Direction::Out,
                            caps,
                            budget,
                        )
                        .map_err(graph_class::graph_error)?;
                        if reached.truncated {
                            self.truncated.set(true);
                        }
                        Data::Expand {
                            reached,
                            names,
                            at: 0,
                        }
                    }
                    None => Data::Empty,
                }
            }
            _ => return Err(refused("arguments", "invalid table function arguments")),
        };
        Ok(Cursor {
            data,
            _storage: storage,
        })
    }
    /// The ranking of `search(q, k)`, computed once per statement and shared by its scans.
    fn ranked(&self, q: &str, k: usize, budget: &QueryBudget) -> Result<Rc<Ranked>> {
        let known = self
            .ranked
            .borrow()
            .iter()
            .find_map(|(text, n, ranked)| (text == q && *n == k).then(|| Rc::clone(ranked)));
        if let Some(ranked) = known {
            return Ok(ranked);
        }
        let mut charge = budget.reserve(0)?;
        super::charge(
            &mut charge,
            (q.len() + size_of::<(String, usize, Rc<Ranked>)>()) as u64,
        )?;
        let hits = self.top(q, k, &mut charge, budget)?;
        let ranked = Rc::new(Ranked {
            hits,
            _charge: charge,
        });
        self.ranked
            .borrow_mut()
            .push((q.to_owned(), k, Rc::clone(&ranked)));
        Ok(ranked)
    }
    /// The top `k` matches of `q` by (score desc, public `NodeId` asc) as (id, score) (GRA-07,
    /// REC-02). The reader breaks ties by local id, so its pages are read until a score below
    /// the k-th winner's, keeping at most `k` winners by the public key; a cut of the matches
    /// sets `truncated`.
    fn top(
        &self,
        q: &str,
        k: usize,
        storage: &mut BudgetLease,
        budget: &QueryBudget,
    ) -> Result<Vec<(String, f64)>> {
        let inputs = self
            .text
            .get()
            .ok_or_else(|| refused("search", "no pinned text inputs"))?;
        let index = &self.store.text_index;
        // One past k shows whether the k-th match is tied with the next.
        let page = k + 1;
        // The winners, each with its public id.
        let winner = (size_of::<(String, f64)>() + 36) as u64;
        let hit = size_of::<TextHit>() as u64;
        super::charge(storage, (k as u64 + 1) * winner)?;
        let mut winners: Vec<(String, f64)> = Vec::with_capacity(k + 1);
        let mut skip = 0;
        // The reader collects every hit up to the page's end on each pass (skip included), so
        // its window grows with a tie group: charged pass by pass, released once collection ends.
        let mut window = budget.reserve(0)?;
        let mut charged = 0_u64;
        loop {
            budget.check()?;
            let collected = ((skip + page + 1) as u64).saturating_mul(hit);
            super::charge(&mut window, collected.saturating_sub(charged))?;
            charged = charged.max(collected);
            let query = TextQuery {
                text: q,
                mode: MatchMode::Lexical,
                filter: SeedFilter {
                    kinds: &[],
                    tags: &[],
                    workspace_id: None,
                    code_ref: None,
                },
                limit: page,
                sufficient: k,
                skip,
            };
            let Searched::Hits { hits, exhausted } =
                inputs.with_reader(index, inputs.select(index), budget, |reader, snapshot| {
                    reader.search(snapshot, &query, budget)
                })?
            else {
                return Err(refused("search", "text index unavailable"));
            };
            for h in &hits {
                let full = winners.len() == k;
                if full
                    && winners
                        .last()
                        .is_some_and(|w| h.score.total_cmp(&w.1).is_lt())
                {
                    // Every later match scores lower still.
                    self.truncated.set(true);
                    return Ok(winners);
                }
                let id = self.public_text_id(h.rid)?;
                let at = winners.partition_point(|(other, score)| {
                    score
                        .total_cmp(&h.score)
                        .then_with(|| id.cmp(other))
                        .is_gt()
                });
                winners.insert(at, (id, h.score));
                if winners.len() > k {
                    winners.pop();
                    self.truncated.set(true);
                }
            }
            if exhausted || hits.is_empty() {
                return Ok(winners);
            }
            skip += hits.len();
        }
    }
    /// The public id of a text hit's node row.
    fn public_text_id(&self, rid: i64) -> Result<String> {
        self.guard.id_lookup(|| {
            self.tx
                .query_row(
                    "SELECT id FROM main.node WHERE rid=?1 AND lifecycle <> 'purged'",
                    [rid],
                    |r| r.get(0),
                )
                .sql()
        })
    }
    /// The public id of a graph node.
    fn public_graph_id(&self, n: LocalId) -> Result<String> {
        let graph = self
            .graph
            .get()
            .ok_or_else(|| refused("expand", "missing graph"))?;
        self.guard
            .id_lookup(|| graph.rid_to_node_id(n))?
            .map(|id| id.to_string())
            .ok_or_else(|| refused("expand", "missing public identity"))
    }
    /// The next `expand` row: the reached nodes, then the edges met.
    fn expand_row(
        &self,
        reached: &Reached,
        names: &[(RelId, String)],
        at: usize,
    ) -> Option<Result<Vec<Value>>> {
        let text = |s: &str| Value::Text(s.into());
        if let Some(&(n, depth)) = reached.nodes.get(at) {
            return Some(self.public_graph_id(n).map(|id| {
                let depth = Value::Integer(i64::from(depth));
                vec![
                    Value::Text(id),
                    depth,
                    text("node"),
                    Value::Null,
                    Value::Null,
                ]
            }));
        }
        let &(from, rel, to) = reached.edges.get(at - reached.nodes.len())?;
        let rel = names
            .iter()
            .find(|(id, _)| *id == rel)
            .map(|(_, name)| text(name))
            .ok_or_else(|| refused("expand", "edge outside the selected relations"));
        Some(rel.and_then(|rel| {
            Ok(vec![
                Value::Text(self.public_graph_id(to)?),
                Value::Null,
                text("edge"),
                Value::Text(self.public_graph_id(from)?),
                rel,
            ])
        }))
    }
    fn record(&self, error: StoreError) -> FnError {
        *self.error.borrow_mut() = Some(error);
        FnError {
            construct: "query".into(),
            reason: "table function failed".into(),
        }
    }
}

pub(super) struct Cursor {
    data: Data,
    _storage: BudgetLease,
}
/// One statement's ranking of a `search(q, k)`, with its charge.
struct Ranked {
    hits: Vec<(String, f64)>,
    _charge: BudgetLease,
}
enum Data {
    Model(usize),
    Empty,
    Search {
        ranked: Rc<Ranked>,
        next: Range<usize>,
    },
    Expand {
        reached: Charged<Reached>,
        names: Vec<(RelId, String)>,
        at: usize,
    },
}
impl ExecutionPayload for Payload<'_, '_> {
    type Cursor = Cursor;
    fn open(
        &self,
        name: &'static str,
        scan: &Scan<'_>,
        budget: &QueryBudget,
    ) -> std::result::Result<Cursor, FnError> {
        self.scan(name, scan, budget).map_err(|e| self.record(e))
    }
    fn next(
        &self,
        cursor: &mut Cursor,
        _budget: &QueryBudget,
    ) -> Option<std::result::Result<Vec<Value>, FnError>> {
        let row = match &mut cursor.data {
            Data::Empty => return None,
            Data::Model(at) => {
                let row = self.model.rows.get(*at)?;
                *at += 1;
                return Some(Ok(row.clone()));
            }
            Data::Search { ranked, next } => {
                // Its rank is a hit's rowid in every scan, point lookups included.
                let at = next.next()?;
                let (id, score) = ranked.hits.get(at)?;
                let rowid = i64::try_from(at + 1).unwrap_or(i64::MAX);
                Ok(vec![
                    Value::Text(id.clone()),
                    Value::Real(*score),
                    Value::Integer(rowid),
                ])
            }
            Data::Expand { reached, names, at } => {
                let row = self.expand_row(reached, names, *at)?;
                *at += 1;
                row
            }
        };
        Some(row.map_err(|e| self.record(e)))
    }
}
