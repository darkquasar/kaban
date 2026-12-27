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
    Arg, ColumnDef, ColumnKind, ExecutionPayload, FnError, Plan, PlanInput, QueryConnection, Scan,
    Value,
};
use rusqlite::Transaction;
use std::cell::{Cell, OnceCell, RefCell};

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
/// `search(q, k)`: the top `k` matches by score, ties by public `NodeId`; a statement whose
/// matches `k` cut reports `truncated`, as for its final row cap.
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
    store: &'a SqliteStore,
    guard: &'a Guard,
    model: &'a super::model::Model,
    text: OnceCell<TextInputs>,
    graph: OnceCell<graph_class::LoadedView<'a>>,
    uses_search: Cell<bool>,
    uses_expand: Cell<bool>,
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
        // The INTEGER PRIMARY KEY's rightmost entry bounds the number of public node IDs.
        // Capture this statistic in the pin's transaction before SQLite invokes xBestIndex.
        let node_ceiling = tx
            .query_row("SELECT coalesce(max(rid),0) FROM main.node", [], |row| {
                row.get(0)
            })
            .sql()?;
        Ok(Self {
            tx,
            pin,
            view,
            node_ceiling,
            store,
            guard,
            model,
            text: OnceCell::new(),
            graph: OnceCell::new(),
            uses_search: Cell::new(false),
            uses_expand: Cell::new(false),
            truncated: Cell::new(false),
            error: RefCell::new(None),
        })
    }
    pub(super) fn plan(&self, name: &'static str, input: &PlanInput<'_>) -> Plan {
        if name == "model" {
            return Plan {
                rows: i64::try_from(self.model.rows.len()).unwrap_or(i64::MAX),
                ..Default::default()
            };
        }
        let cap = if name == "search" {
            self.uses_search.set(true);
            "k"
        } else {
            self.uses_expand.set(true);
            "cap"
        };
        let rows = input
            .bound
            .iter()
            .find_map(|b| match (&b.value, b.name) {
                (Some(Value::Integer(n)), key) if key == cap => Some((*n).max(1)),
                _ => None,
            })
            .unwrap_or(50)
            .min(self.node_ceiling);
        Plan {
            rows,
            strategy: i32::from(name == "search" && self.node_ceiling == 0),
            cost: 10.0 + f64::from(u32::try_from(rows).unwrap_or(u32::MAX)),
            ..Default::default()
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
                let limit = usize::try_from(*k).map_err(|_| refused("search", "invalid k"))?;
                if scan.strategy == 1 || limit == 0 {
                    Data::Empty
                } else {
                    Data::Search(self.top(q, limit, &mut storage, budget)?.into_iter())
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
    /// The top `k` matches of `q` by (score desc, public `NodeId` asc) as (id, score) (GRA-07,
    /// REC-02). The reader breaks ties by local id, so its window grows until every match tied
    /// with the k-th is in it; a cut of the matches sets `truncated`.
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
        // A hit, then its public id string and score.
        let per_hit = (size_of::<TextHit>() + size_of::<(String, f64)>() + 36) as u64;
        let mut window = k;
        let mut charged = 0;
        loop {
            super::charge(storage, (window - charged) as u64 * per_hit)?;
            charged = window;
            let query = TextQuery {
                text: q,
                mode: MatchMode::Lexical,
                filter: SeedFilter {
                    kinds: &[],
                    tags: &[],
                    workspace_id: None,
                    code_ref: None,
                },
                limit: window,
                sufficient: k,
                skip: 0,
            };
            let Searched::Hits { hits, exhausted } =
                inputs.with_reader(index, inputs.select(index), budget, |reader, snapshot| {
                    reader.search(snapshot, &query, budget)
                })?
            else {
                return Err(refused("search", "text index unavailable"));
            };
            let kth = hits.get(k - 1).map(|h| h.score);
            let last = hits.last().map(|h| h.score);
            if !exhausted && kth.is_some() && last.map(f64::to_bits) == kth.map(f64::to_bits) {
                window = window.saturating_mul(2);
                continue;
            }
            if !exhausted || hits.len() > k {
                self.truncated.set(true);
            }
            let mut ranked = hits
                .into_iter()
                .filter(|h| kth.is_none_or(|kth| h.score.total_cmp(&kth).is_ge()))
                .map(|h| Ok((self.public_text_id(h.rid)?, h.score)))
                .collect::<Result<Vec<_>>>()?;
            ranked.sort_by(|x, y| y.1.total_cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
            ranked.truncate(k);
            return Ok(ranked);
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
enum Data {
    Model(usize),
    Empty,
    Search(std::vec::IntoIter<(String, f64)>),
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
            Data::Search(hits) => {
                let (id, score) = hits.next()?;
                Ok(vec![Value::Text(id), Value::Real(score)])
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
