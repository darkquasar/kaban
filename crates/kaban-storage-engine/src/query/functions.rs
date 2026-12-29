//! Statement-local search and graph scans.
use super::{guard::Guard, refused};
use crate::SqliteStore;
use crate::body_codec;
use crate::catalog::class::ExtentClass;
use crate::catalog::{code_class, graph_class, pin::Pin, text_class::TextInputs};
use crate::sql_error::SqlResultExt;
use kaban_core::BackendSource;
use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::text_index::{MatchMode, Searched, SeedFilter, TextHit, TextQuery};
use kaban_core::{NodeId, Result, StoreError, ViewName};
use kaban_index_graph::{
    self as g, Caps, Direction, GraphError, Hold, LocalId, RelId, RelSelection, RowCap,
};
use kaban_vtab::{
    Arg, ColumnDef, ColumnKind, ConstraintOp, ExecutionPayload, FnError, Plan, PlanInput,
    QueryConnection, Scan, Value,
};
use rusqlite::{ErrorCode, OptionalExtension, Transaction, limits::Limit, types::ValueRef};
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

/// An argument column a call may leave out.
const fn optional(name: &'static str, kind: ColumnKind) -> ColumnDef {
    ColumnDef {
        name,
        kind,
        argument: Some(Arg { required: false }),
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
/// `expand(src, rels, depth, cap[, dir])`: `src` is one or more comma-separated `NodeId`s, `rels`
/// a comma-separated list of relation names and `cap` bounds the distinct nodes reached across
/// all of them (GRA-01, GRA-04); the optional `dir` (`out`, the default, `in` or `both`) picks
/// the edges followed. Each reached node is one `kind = 'node'` row with its first depth; each
/// edge met, back-edges included, is one `kind = 'edge'` row from `from_id` along `rel` to `id`
/// in the edge's own direction (GRA-08). A cut reports `truncated`; a NULL `src` reaches nothing.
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
    optional("dir", Text),
];
/// `closure(src, rels, depth, cap)` follows outgoing edges and `reverse_closure` incoming ones:
/// `expand` without its `dir`.
const CLOSURE: &[ColumnDef] = EXPAND.split_at(EXPAND.len() - 1).0;
/// `time_window_expand(src, rels, since, until, depth, cap)`: `closure` along edges created
/// within the inclusive window of epoch milliseconds.
const TIME_WINDOW: &[ColumnDef] = &[
    column("id", Text, false),
    column("depth", Integer, false),
    column("kind", Text, false),
    column("from_id", Text, false),
    column("rel", Text, false),
    column("src", Text, true),
    column("rels", Text, true),
    column("since", Integer, true),
    column("until", Integer, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
/// `reachable(src, dst, rels, depth, cap)`: one row, 1 when `dst` is reached along outgoing
/// edges and 0 when the search saw everything `src` reaches; a cap that cuts first refuses.
const REACHABLE: &[ColumnDef] = &[
    column("reachable", Integer, false),
    column("src", Text, true),
    column("dst", Text, true),
    column("rels", Text, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
/// `shortest_path(src, dst, rels, depth, cap)`: the path's nodes from `src` (step 0) to `dst`.
const PATH: &[ColumnDef] = &[
    column("id", Text, false),
    column("step", Integer, false),
    column("src", Text, true),
    column("dst", Text, true),
    column("rels", Text, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
/// `weighted_shortest_path(src, dst, rels, depth, cap)`: the cheapest path by edge confidence,
/// its total `cost` on every row.
const WEIGHTED: &[ColumnDef] = &[
    column("id", Text, false),
    column("step", Integer, false),
    column("cost", Real, false),
    column("src", Text, true),
    column("dst", Text, true),
    column("rels", Text, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
/// `meet(a, b, rels, depth, cap)`: the nodes both reach at the least combined depth.
const MEET: &[ColumnDef] = &[
    column("id", Text, false),
    column("a", Text, true),
    column("b", Text, true),
    column("rels", Text, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
/// `common_neighbours(a, b, rels, dir)`: `dir` is `out`, `in` or `both`.
const COMMON: &[ColumnDef] = &[
    column("id", Text, false),
    column("a", Text, true),
    column("b", Text, true),
    column("rels", Text, true),
    column("dir", Text, true),
];
/// `degree(n, rels, dir)`: one row, the number of edges.
const DEGREE: &[ColumnDef] = &[
    column("degree", Integer, false),
    column("n", Text, true),
    column("rels", Text, true),
    column("dir", Text, true),
];
/// `topo_order(nodes, rels, depth, cap)`: what `nodes` reach, themselves included, in order.
const TOPO: &[ColumnDef] = &[
    column("id", Text, false),
    column("position", Integer, false),
    column("nodes", Text, true),
    column("rels", Text, true),
    column("max_depth", Integer, true),
    column("cap", Integer, true),
];
/// `wcc(rels, cap)`: each node with a member `NodeId` naming its weakly connected component.
const WCC: &[ColumnDef] = &[
    column("id", Text, false),
    column("component", Text, false),
    column("rels", Text, true),
    column("cap", Integer, true),
];
/// `pagerank(rels, cap)`: the top `cap` nodes by score, ties by public `NodeId` (GRA-07).
const PAGERANK: &[ColumnDef] = &[
    column("id", Text, false),
    column("score", Real, false),
    column("rels", Text, true),
    column("cap", Integer, true),
];
/// `ppr(seeds, rels, cap)`: `pagerank` personalised to the comma-separated `seeds`.
const PPR: &[ColumnDef] = &[
    column("id", Text, false),
    column("score", Real, false),
    column("seeds", Text, true),
    column("rels", Text, true),
    column("cap", Integer, true),
];
/// `jaccard(a, b, rels)` and `adamic_adar(a, b, rels)`: one row, the pair's score.
const PAIR: &[ColumnDef] = &[
    column("score", Real, false),
    column("a", Text, true),
    column("b", Text, true),
    column("rels", Text, true),
];
/// `triangle_count(rels, cap)`: one row; a graph of more than `cap` nodes is refused.
const TRIANGLES: &[ColumnDef] = &[
    column("count", Integer, false),
    column("rels", Text, true),
    column("cap", Integer, true),
];
/// `clustering(n, rels)`: one row, the local clustering coefficient.
const CLUSTERING: &[ColumnDef] = &[
    column("score", Real, false),
    column("n", Text, true),
    column("rels", Text, true),
];
/// `body(id)`: one row holding the node's body, none for an id with no present node.
const BODY: &[ColumnDef] = &[column("body", Text, false), column("id", Text, true)];
/// `model()`: one row per view or function column, per function argument and per per-commit
/// relation. `description` is the object's text (an argument row: the argument's syntax);
/// `from_kinds` and `to_kinds` are a relation's comma-separated endpoint labels, empty for any.
const MODEL: &[ColumnDef] = &[
    column("kind", Text, false),
    column("ontology", Text, false),
    column("declared_name", Text, false),
    column("sql_name", Text, false),
    column("column_name", Text, false),
    column("sql_column", Text, false),
    column("role", Text, false),
    column("per_commit", Integer, false),
    column("description", Text, false),
    column("from_kinds", Text, false),
    column("to_kinds", Text, false),
];
/// Every table function; all but `search`, `model` and `body` run on the graph engine.
pub(super) const FUNCTIONS: &[(&str, &[ColumnDef])] = &[
    ("search", SEARCH),
    ("model", MODEL),
    ("body", BODY),
    ("expand", EXPAND),
    ("closure", CLOSURE),
    ("reverse_closure", CLOSURE),
    ("time_window_expand", TIME_WINDOW),
    ("reachable", REACHABLE),
    ("shortest_path", PATH),
    ("weighted_shortest_path", WEIGHTED),
    ("meet", MEET),
    ("common_neighbours", COMMON),
    ("degree", DEGREE),
    ("topo_order", TOPO),
    ("wcc", WCC),
    ("pagerank", PAGERANK),
    ("ppr", PPR),
    ("jaccard", PAIR),
    ("adamic_adar", PAIR),
    ("triangle_count", TRIANGLES),
    ("clustering", CLUSTERING),
    ("code_node", super::code_functions::CODE_NODE),
    (
        "code_nodes_in_file",
        super::code_functions::CODE_NODES_IN_FILE,
    ),
    (
        "code_nodes_in_ranges",
        super::code_functions::CODE_NODES_IN_RANGES,
    ),
    (
        "code_nodes_enclosing",
        super::code_functions::CODE_NODES_IN_RANGES,
    ),
    ("code_occurrences", super::code_functions::CODE_OCCURRENCES),
    (
        "code_occurrences_in_file",
        super::code_functions::CODE_OCCURRENCES_IN_FILE,
    ),
    ("code_snippet", super::code_functions::CODE_SNIPPET),
    ("code_meta", super::code_functions::CODE_META),
    ("code_edges", super::code_functions::CODE_EDGES),
];
/// What each table function returns, published as the `description` of its `model()` column
/// rows (QRY-05). A response's `truncated` reports any cut: the final row cap, `k` or a `cap`.
pub(super) const DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "search",
        "The top k text matches by score, ties by id, in that order. Bind id to read one node's score. A cut by k sets truncated.",
    ),
    (
        "model",
        "Every name a statement may use: views, their columns, functions, their arguments and per-commit relations.",
    ),
    (
        "body",
        "One row holding the node's body; no row for an id with no present node. Call it as body(n.id) beside nodes.",
    ),
    (
        "expand",
        "Every node reached from src along rels edges in dir (out, the default; in; both) once (kind node, with its first depth), then every edge met, back-edges included (kind edge, from from_id along rel to id). cap bounds the distinct nodes reached from all sources; a cut sets truncated.",
    ),
    (
        "closure",
        "As expand: the nodes and edges reached along outgoing edges.",
    ),
    ("reverse_closure", "As expand, along incoming edges."),
    (
        "time_window_expand",
        "As closure, along edges created from since to until (epoch milliseconds, inclusive).",
    ),
    (
        "reachable",
        "One row: 1 when dst is reached from src along outgoing edges, 0 when everything src reaches was seen. A cap that cuts first is refused.",
    ),
    (
        "shortest_path",
        "The nodes of a shortest path from src (step 0) to dst; no rows when dst is not reached.",
    ),
    (
        "weighted_shortest_path",
        "The cheapest path from src to dst by edge confidence, its total cost on every row.",
    ),
    (
        "meet",
        "The nodes both a and b reach at the least combined depth.",
    ),
    (
        "common_neighbours",
        "The neighbours a and b share along rels in direction dir.",
    ),
    (
        "degree",
        "One row: the number of n's rels edges in direction dir.",
    ),
    (
        "topo_order",
        "What nodes reach, themselves included, in topological order; a cycle is refused naming one of its nodes.",
    ),
    (
        "wcc",
        "Each node with a member id naming its weakly connected component; a cut by cap sets truncated.",
    ),
    (
        "pagerank",
        "The top cap nodes by score, ties by id; a cut sets truncated.",
    ),
    ("ppr", "As pagerank, personalised to seeds."),
    (
        "jaccard",
        "One row: the Jaccard similarity of the neighbours of a and b.",
    ),
    (
        "adamic_adar",
        "One row: the Adamic-Adar score of the neighbours of a and b.",
    ),
    (
        "triangle_count",
        "One row: the number of triangles; a graph of more than cap nodes is refused.",
    ),
    ("clustering", "One row: n's local clustering coefficient."),
    (
        "code_node",
        "One row at the statement's code view: whether n is present, its file, definition and enclosing ranges, roles, raw SCIP symbol, file language and test flag.",
    ),
    (
        "code_nodes_in_file",
        "The nodes defined in the file path at the statement's code view, with code_node's facts.",
    ),
    (
        "code_nodes_in_ranges",
        "As code_nodes_in_file, only the nodes whose definition range touches a line from start_line to end_line.",
    ),
    (
        "code_nodes_enclosing",
        "As code_nodes_in_file, only the innermost non-local nodes whose enclosing range touches a line from start_line to end_line: one whose range holds another's is dropped.",
    ),
    (
        "code_occurrences",
        "Each occurrence of n at the statement's code view: its file, range, roles and enclosing node.",
    ),
    (
        "code_occurrences_in_file",
        "Each occurrence in the file path at the statement's code view: the occurring node, range, roles and enclosing node.",
    ),
    (
        "code_snippet",
        "One row at the statement's code view: n's snippet; none without one.",
    ),
    (
        "code_meta",
        "One row: the statement's code view's meta (the producer's policy, coverage and counts) as a JSON object, and the view's generation, which changes when its extents are replaced.",
    ),
    (
        "code_edges",
        "Every edge of rels with n at one end, uncapped: outgoing edges, then incoming ones (from_id along rel to to_id).",
    ),
];
/// The syntax of each argument name, published as the `description` of its `model()` row.
pub(super) const ARGUMENTS: &[(&str, &str)] = &[
    ("q", "Search text."),
    ("k", "Required: the most hits, at most 1500."),
    ("id", "One node id."),
    (
        "src",
        "The start node id. expand, closure, reverse_closure and time_window_expand take several, comma-separated with no whitespace and no empty entries.",
    ),
    ("dst", "One node id."),
    ("a", "One node id."),
    ("b", "One node id."),
    ("n", "One node id."),
    (
        "nodes",
        "Node ids, comma-separated with no whitespace and no empty entries; an unknown id is skipped.",
    ),
    (
        "seeds",
        "Node ids, comma-separated with no whitespace and no empty entries; an unknown id is skipped.",
    ),
    (
        "rels",
        "Relation names, comma-separated with no whitespace and no empty entries; an unknown name is refused.",
    ),
    ("max_depth", "Required: the most hops, 1 to 255."),
    (
        "cap",
        "Required: 1 to 1500. The function's description says what it bounds.",
    ),
    ("dir", "out, in or both."),
    ("since", "Epoch milliseconds, inclusive."),
    ("until", "Epoch milliseconds, inclusive."),
    ("path", "A repository-relative file path."),
    ("start_line", "A 0-based line, inclusive."),
    (
        "end_line",
        "A 0-based line, inclusive; below start_line touches nothing.",
    ),
];
/// Whether `name` is a graph function.
fn on_graph(name: &str) -> bool {
    !matches!(name, "search" | "model" | "body")
}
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
    /// The largest value a statement may produce (QRY-06): a body above it is not decoded.
    value_bytes: u64,
    /// The catalog's SQLite length limit, read before the public one (`value_bytes`) is set.
    catalog_length: i32,
    uses_search: Cell<bool>,
    uses_graph: Cell<bool>,
    /// Each `search(q, k)` ranking this statement computed, kept for its point lookups.
    ranked: RefCell<Vec<(String, usize, Rc<Ranked>)>>,
    pub(super) truncated: Cell<bool>,
    /// The largest cap of a traversal (`expand`, `closure`, `reverse_closure`,
    /// `time_window_expand`) that cut its reached nodes, kept apart from search top-k and
    /// whole-graph ranking cuts: a pattern statement refuses a cut at the lowered cap rather
    /// than read it as complete (QRY-03).
    pub(super) traversal_cut: Cell<Option<u32>>,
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
        value_bytes: u32,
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
        let catalog_length = tx.limit(Limit::SQLITE_LIMIT_LENGTH).sql()?;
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
            value_bytes: u64::from(value_bytes),
            catalog_length,
            uses_search: Cell::new(false),
            uses_graph: Cell::new(false),
            ranked: RefCell::new(Vec::new()),
            truncated: Cell::new(false),
            traversal_cut: Cell::new(None),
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
            // one-row lookups that load no graph
            "body" | "code_meta" => estimate(1),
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
            _ if !FUNCTIONS
                .iter()
                .any(|(f, cols)| *f == name && cols.iter().any(|c| c.name == "max_depth")) =>
            {
                // A whole-graph function returns up to `cap` rows, a pair or node function one.
                self.uses_graph.set(true);
                estimate(bound("cap").map_or(1, |cap| cap.clamp(1, ceiling).min(self.node_ceiling)))
            }
            _ => {
                self.uses_graph.set(true);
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
        if self.uses_graph.get() {
            let classes = match self.view {
                ViewName::Main => graph_class::CLASSES,
                ViewName::Code(_) => &[ExtentClass::CodeLayer, ExtentClass::CodeBase],
                _ => return Err(refused("view", "unsupported graph view")),
            };
            let graph = graph_class::load_view(self.tx, self.pin, self.view, classes, budget)?;
            self.graph
                .set(graph)
                .map_err(|_| refused("graph", "graph was already loaded"))?;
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
                if *k < 1 || *k > i64::from(super::ROW_CEILING) {
                    return Err(super::limit("k", k.unsigned_abs()));
                }
                let k = usize::try_from(*k).map_err(|_| refused("search", "invalid k"))?;
                if scan.strategy == KNOWN_EMPTY {
                    Data::Empty
                } else {
                    let (slot, ranked) = self.ranked(q, k, budget)?;
                    let next = match (scan.strategy, scan.bound) {
                        (POINT_LOOKUP, [id]) => {
                            let at = ranked.hits.iter().position(
                                |(hit, _)| matches!(&id.value, Value::Text(id) if id == hit),
                            );
                            at.map_or(0..0, |at| at..at + 1)
                        }
                        _ => 0..ranked.hits.len(),
                    };
                    Data::Search { ranked, next, slot }
                }
            }
            ("body", [Value::Text(id)]) => Data::Body(self.body(id, budget)?),
            (name, args) if super::code_functions::is_code(name) => {
                self.code(name, args, budget)?
            }
            (name, args) if on_graph(name) => self.graph(name, args, &mut storage, budget)?,
            _ => return Err(refused("arguments", "invalid table function arguments")),
        };
        Ok(Cursor {
            data,
            held: None,
            _storage: storage,
        })
    }
    /// The ranking of `search(q, k)` with its slot in the statement's cache, computed once per
    /// statement and shared by its scans.
    fn ranked(&self, q: &str, k: usize, budget: &QueryBudget) -> Result<(usize, Rc<Ranked>)> {
        let known =
            self.ranked
                .borrow()
                .iter()
                .enumerate()
                .find_map(|(slot, (text, n, ranked))| {
                    (text == q && *n == k).then(|| (slot, Rc::clone(ranked)))
                });
        if let Some(known) = known {
            return Ok(known);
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
        let mut cache = self.ranked.borrow_mut();
        cache.push((q.to_owned(), k, Rc::clone(&ranked)));
        Ok((cache.len() - 1, ranked))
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
    /// One graph function's scan: its arguments checked (bounds and relations before any node
    /// lookup), the engine called at the pinned view and its result kept as rows of cells.
    fn graph(
        &self,
        name: &str,
        values: &[Value],
        storage: &mut BudgetLease,
        budget: &QueryBudget,
    ) -> Result<Data> {
        let columns = FUNCTIONS
            .iter()
            .find_map(|(f, cols)| (*f == name).then_some(*cols))
            .ok_or_else(|| refused(name, "unknown function"))?;
        let arguments: Vec<_> = columns
            .iter()
            .filter(|c| c.argument.is_some())
            .map(|c| c.name)
            .zip(values)
            .collect();
        let graph = self
            .graph
            .get()
            .ok_or_else(|| refused(name, "no pinned graph inputs"))?;
        let mut a = Args {
            arguments,
            caps: Caps { depth: 0, rows: 0 },
            dir: Direction::Out,
            window: (0, 0),
            rels: RelSelection::All,
            names: Vec::new(),
        };
        let mut rels = None;
        for &(argument, value) in &a.arguments {
            match (argument, value) {
                ("cap", Value::Integer(cap)) => {
                    // The request's own bounds come first: no graph lookup can hide a bad one.
                    if *cap > i64::from(super::ROW_CEILING) {
                        return Err(super::limit("cap", cap.unsigned_abs()));
                    }
                    a.caps.rows = u32::try_from(*cap)
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| refused("cap", "cap must be at least 1"))?;
                }
                ("max_depth", Value::Integer(depth)) => {
                    a.caps.depth = u8::try_from(*depth)
                        .ok()
                        .filter(|d| *d > 0)
                        .ok_or_else(|| refused("depth", "depth must be 1 to 255"))?;
                }
                ("since", Value::Integer(t)) => a.window.0 = *t,
                ("until", Value::Integer(t)) => a.window.1 = *t,
                ("dir", Value::Text(dir)) => {
                    a.dir = match dir.as_str() {
                        "out" => Direction::Out,
                        "in" => Direction::In,
                        "both" => Direction::Both,
                        _ => return Err(refused("dir", "dir must be out, in or both")),
                    };
                }
                ("rels", Value::Text(names)) => rels = Some(names),
                // NodeId arguments, looked up when the function reads them; `expand` called
                // without its optional `dir` follows outgoing edges.
                ("src" | "dst" | "a" | "b" | "n" | "nodes" | "seeds", Value::Text(_)) => {}
                // A NULL `src` (a pattern start an OPTIONAL MATCH left null) reaches nothing.
                ("dir" | "src", Value::Null) if name == "expand" => {}
                (argument, _) => return Err(refused(argument, "wrong argument type")),
            }
        }
        let rels = rels.ok_or_else(|| refused("rels", "relations required"))?;
        // At most one name per input byte, each held with its id.
        super::charge(
            storage,
            (rels.len() as u64).saturating_mul(1 + size_of::<(RelId, String)>() as u64),
        )?;
        for rel in rels.split(',') {
            budget.check()?;
            if *self.view == ViewName::Main && self.model.per_commit.contains(rel) {
                return Err(refused(
                    "rels",
                    &format!("per_commit relation {rel} is reached at a code@ view"),
                ));
            }
            let id = graph
                .rel_id(rel)
                .ok_or_else(|| refused("rels", &format!("unknown relation {rel}")))?;
            a.names.push((id, rel.to_owned()));
        }
        a.rels = RelSelection::only(a.names.iter().map(|(id, _)| *id).collect());
        let view = graph.view(budget)?;
        let v = &view;
        let fail = |e| self.graph_refusal(name, e);
        let (rels, caps, cap) = (&a.rels, a.caps, RowCap(a.caps.rows));
        let names = std::mem::take(&mut a.names);
        let table = match name {
            "expand" | "closure" | "reverse_closure" | "time_window_expand" => {
                let src = match a.arguments.iter().find(|(argument, _)| *argument == "src") {
                    Some((_, Value::Null)) => Vec::new(),
                    _ => self.nodes(graph, v, a.text("src")?, "src", budget)?,
                };
                let reached = match name {
                    "expand" => g::expand(v, &src, rels, a.dir, caps, budget),
                    "reverse_closure" => g::reverse_closure(v, &src, rels, caps, budget),
                    "time_window_expand" => {
                        // a code edge's time is its view's commit time (Q4); stored as 0, so
                        // the window moves by that time
                        let at = match self.view {
                            ViewName::Code(_) => self
                                .internal(|| {
                                    code_class::view_info(self.tx, self.view, |at, _| Ok(at))
                                })?
                                .unwrap_or(0),
                            _ => 0,
                        };
                        // bounds are checked as given: a reversed window goes through unshifted
                        // (saturation could equalise it) and is refused as such
                        let (since, until) = a.window;
                        let window = if since > until {
                            a.window
                        } else {
                            (since.saturating_sub(at), until.saturating_sub(at))
                        };
                        g::time_window_expand(v, &src, rels, window, caps, budget)
                    }
                    _ => g::closure(v, &src, rels, caps, budget),
                }
                .map_err(fail)?;
                let (r, hold) = reached.into_parts();
                self.truncated.set(self.truncated.get() || r.truncated);
                if r.truncated {
                    let cut = self.traversal_cut.get().max(Some(caps.rows));
                    self.traversal_cut.set(cut);
                }
                let nodes = r.nodes.iter().map(|&(n, depth)| {
                    [
                        Out::Node(n),
                        Out::Integer(depth.into()),
                        Out::Kind("node"),
                        Out::Null,
                        Out::Null,
                    ]
                });
                let edges = r.edges.iter().map(|&(from, rel, to)| {
                    [
                        Out::Node(to),
                        Out::Null,
                        Out::Kind("edge"),
                        Out::Node(from),
                        Out::Rel(rel),
                    ]
                });
                Table::new(
                    r.nodes.len() + r.edges.len(),
                    nodes.chain(edges),
                    Some(hold),
                    names,
                    budget,
                )?
            }
            "code_edges" => {
                let Some(n) = self.node(graph, v, a.text("n")?, "n", budget)? else {
                    return Ok(Data::Empty);
                };
                let (rows, _lease) = super::code_functions::incident(v, n, rels, budget)?;
                Table::new(rows.len(), rows.into_iter(), None, names, budget)?
            }
            "reachable" | "shortest_path" | "weighted_shortest_path" => {
                let (Some(src), Some(dst)) = (
                    self.node(graph, v, a.text("src")?, "src", budget)?,
                    self.node(graph, v, a.text("dst")?, "dst", budget)?,
                ) else {
                    return Ok(Data::Empty);
                };
                match name {
                    "reachable" => {
                        let found = g::reachable(v, src, dst, rels, caps, budget).map_err(fail)?;
                        Table::new(
                            1,
                            [[Out::Integer(found.into())]].into_iter(),
                            None,
                            names,
                            budget,
                        )?
                    }
                    "shortest_path" => {
                        let Some(path) =
                            g::shortest_path(v, src, dst, rels, caps, budget).map_err(fail)?
                        else {
                            return Ok(Data::Empty);
                        };
                        let (path, hold) = path.into_parts();
                        Table::new(path.len(), steps(&path), Some(hold), names, budget)?
                    }
                    _ => {
                        let order = self.guard.catalog(|| graph.stable_order(budget))?;
                        let Some(path) =
                            g::weighted_shortest_path(v, src, dst, rels, caps, &*order, budget)
                                .map_err(fail)?
                        else {
                            return Ok(Data::Empty);
                        };
                        let ((cost, path), hold) = path.into_parts();
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "a cost in millionths, shown as the confidences it sums"
                        )]
                        let cost = cost as f64 / 1e6;
                        let rows = steps(&path).map(|[n, step]| [n, step, Out::Real(cost)]);
                        Table::new(path.len(), rows, Some(hold), names, budget)?
                    }
                }
            }
            "meet" | "common_neighbours" | "jaccard" | "adamic_adar" => {
                let (Some(x), Some(y)) = (
                    self.node(graph, v, a.text("a")?, "a", budget)?,
                    self.node(graph, v, a.text("b")?, "b", budget)?,
                ) else {
                    return Ok(Data::Empty);
                };
                let score =
                    |s: f64| Table::new(1, [[Out::Real(s)]].into_iter(), None, Vec::new(), budget);
                match name {
                    "jaccard" => score(g::jaccard(v, x, y, rels, budget).map_err(fail)?)?,
                    "adamic_adar" => score(g::adamic_adar(v, x, y, rels, budget).map_err(fail)?)?,
                    _ => {
                        let found = if name == "meet" {
                            g::meet(v, x, y, rels, caps, budget)
                        } else {
                            g::common_neighbours(v, x, y, rels, a.dir, budget)
                        };
                        let (ids, hold) = found.map_err(fail)?.into_parts();
                        let rows = ids.iter().map(|&n| [Out::Node(n)]);
                        Table::new(ids.len(), rows, Some(hold), names, budget)?
                    }
                }
            }
            "degree" | "clustering" => {
                let Some(n) = self.node(graph, v, a.text("n")?, "n", budget)? else {
                    return Ok(Data::Empty);
                };
                let cell = if name == "degree" {
                    Out::Integer(g::degree(v, n, rels, a.dir, budget).map_err(fail)?.into())
                } else {
                    Out::Real(g::clustering(v, n, rels, budget).map_err(fail)?)
                };
                Table::new(1, [[cell]].into_iter(), None, names, budget)?
            }
            "topo_order" => {
                let nodes = self.nodes(graph, v, a.text("nodes")?, "nodes", budget)?;
                let (order, hold) = g::topo_order(v, &nodes, rels, caps, budget)
                    .map_err(fail)?
                    .into_parts();
                Table::new(order.len(), steps(&order), Some(hold), names, budget)?
            }
            "wcc" => {
                let (c, hold) = g::wcc(v, rels, cap, budget).map_err(fail)?.into_parts();
                self.truncated.set(self.truncated.get() || c.truncated);
                let rows = c
                    .rows
                    .iter()
                    .map(|&(n, root)| [Out::Node(n), Out::Node(root)]);
                Table::new(c.rows.len(), rows, Some(hold), names, budget)?
            }
            "pagerank" | "ppr" => {
                let order = self.guard.catalog(|| graph.stable_order(budget))?;
                let p = g::RankParams::default();
                let ranked = if name == "ppr" {
                    let seeds = self.nodes(graph, v, a.text("seeds")?, "seeds", budget)?;
                    g::ppr(v, &seeds, rels, p, &*order, cap, budget)
                } else {
                    g::pagerank(v, rels, p, &*order, cap, budget)
                };
                let (r, hold) = ranked.map_err(fail)?.into_parts();
                self.truncated.set(self.truncated.get() || r.truncated);
                let rows = r
                    .rows
                    .iter()
                    .map(|&(n, score)| [Out::Node(n), Out::Real(score)]);
                Table::new(r.rows.len(), rows, Some(hold), names, budget)?
            }
            "triangle_count" => {
                let count = g::triangle_count(v, rels, cap, budget).map_err(fail)?;
                let count = i64::try_from(count).unwrap_or(i64::MAX);
                Table::new(1, [[Out::Integer(count)]].into_iter(), None, names, budget)?
            }
            _ => return Err(refused(name, "unknown function")),
        };
        Ok(Data::Table(table))
    }
    /// A code function's rows at the statement's code view (`code_functions`).
    fn code(&self, name: &str, args: &[Value], budget: &QueryBudget) -> Result<Data> {
        if !matches!(self.view, ViewName::Code(_)) {
            return Err(refused(name, "code functions read a code@ view"));
        }
        if name == "code_meta" {
            let key = code_class::meta_key(self.view);
            let meta = self.internal(|| {
                self.value(
                    "SELECT value FROM main.cat_meta WHERE key = ?1",
                    &key,
                    budget,
                )
            })?;
            let Some((meta, _lease)) = meta else {
                return Ok(Data::Empty);
            };
            // the newest extent of the view's chain (no function: a lookup calls none)
            let generation: i64 = self
                .internal(|| {
                    self.tx
                        .query_row(
                            "SELECT extent_id FROM main.cat_view_extent WHERE view = ?1
                          ORDER BY extent_id DESC LIMIT 1",
                            [self.view.to_string()],
                            |r| r.get(0),
                        )
                        .optional()
                        .sql()
                })?
                .unwrap_or(0);
            let row = [Out::Text(meta.into_boxed_str()), Out::Integer(generation)];
            let table = Table::new(1, [row].into_iter(), None, Vec::new(), budget)?;
            return Ok(Data::Table(table));
        }
        let graph = self
            .graph
            .get()
            .ok_or_else(|| refused(name, "no pinned graph inputs"))?;
        let view = graph.view(budget)?;
        let rows = super::code_functions::rows(
            name,
            args,
            |path, viewed| {
                self.internal(|| super::code_functions::file_rid(self.tx, self.view, path, viewed))
            },
            &view,
            |id| self.node(graph, &view, id, "n", budget),
            |n| {
                self.guard
                    .id_lookup(|| super::code_functions::is_local(self.tx, n))
            },
            budget,
        )?;
        // the rows' lease is held until the table holds its own charge for them
        let table = match rows {
            super::code_functions::Rows::Facts(rows, _lease) => {
                Table::new(rows.len(), rows.into_iter(), None, Vec::new(), budget)?
            }
            super::code_functions::Rows::Occurrences(rows, _lease) => {
                Table::new(rows.len(), rows.into_iter(), None, Vec::new(), budget)?
            }
            super::code_functions::Rows::Snippet(text) => {
                return text
                    .map(|t| {
                        self.sized(t.len() as u64, budget)
                            .map(|l| (t.to_owned(), l))
                    })
                    .transpose()
                    .map(Data::Body);
            }
        };
        Ok(Data::Table(table))
    }
    /// `f`, the fixed lookup of a code view's internal keys, under the catalog's length limit:
    /// `value_bytes` bounds what a statement returns (the caller checks it), not those keys.
    fn internal<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let length = Limit::SQLITE_LIMIT_LENGTH;
        let public = self.tx.set_limit(length, self.catalog_length).sql()?;
        let out = self.guard.id_lookup(f);
        self.tx.set_limit(length, public).sql()?;
        out
    }
    /// The present nodes the comma-separated `NodeId`s of `argument` name; others are left out.
    fn nodes(
        &self,
        graph: &graph_class::LoadedView<'_>,
        view: &g::View<'_>,
        ids: &str,
        argument: &str,
        budget: &QueryBudget,
    ) -> Result<Vec<LocalId>> {
        // At most one id per 36 input bytes, and one past them.
        let mut lease = budget.reserve(0)?;
        super::charge(
            &mut lease,
            (ids.len() as u64 / 36 + 1).saturating_mul(size_of::<LocalId>() as u64),
        )?;
        let mut out = Vec::new();
        for id in ids.split(',') {
            let id = NodeId::parse(id.trim()).map_err(|_| refused(argument, "invalid NodeId"))?;
            if let Some(n) = self.guard.id_lookup(|| graph.node_id_to_rid(&id))?
                && view.contains(n)
            {
                out.push(n);
            }
        }
        Ok(out)
    }
    /// The present node `argument` names, which takes exactly one `NodeId`.
    fn node(
        &self,
        graph: &graph_class::LoadedView<'_>,
        view: &g::View<'_>,
        id: &str,
        argument: &str,
        budget: &QueryBudget,
    ) -> Result<Option<LocalId>> {
        if id.contains(',') {
            return Err(refused(argument, "takes one NodeId"));
        }
        Ok(self
            .nodes(graph, view, id, argument, budget)?
            .first()
            .copied())
    }
    /// A graph refusal named by the argument or function it concerns; a local id never leaves.
    fn graph_refusal(&self, function: &str, e: GraphError) -> StoreError {
        match e {
            GraphError::CapMissing { limit } | GraphError::CapExceeded { limit, .. } => {
                let argument = match limit {
                    "rows" => "cap",
                    other => other,
                };
                refused(argument, &e.to_string())
            }
            GraphError::InvalidParam { name } => refused(name, &e.to_string()),
            GraphError::Cycle { node } => {
                let at = self.public_graph_id(node).unwrap_or_default();
                refused(function, &format!("a cycle runs through {at}"))
            }
            GraphError::NegativeWeight { .. } => refused(function, "a negative edge weight"),
            GraphError::NotPlanned { .. } => refused(function, "not planned"),
            other => graph_class::graph_error(other),
        }
    }
    /// The body of the present node `id`: its size checked against `value_bytes` and charged
    /// before it is decoded, through a lookup that reads only the node's id, lifecycle and body.
    fn body(&self, id: &str, budget: &QueryBudget) -> Result<Option<(String, BudgetLease)>> {
        self.guard.body_lookup(|| {
            self.value(
                "SELECT text FROM main.node WHERE id=?1 AND lifecycle IN ('active','archived')",
                id,
                budget,
            )
        })
    }
    /// The one stored value `sql` selects for `key` (a body or a code view's meta), decoded
    /// as [`Self::decode_body`] does: checked against `value_bytes` and charged first.
    fn value(
        &self,
        sql: &str,
        key: &str,
        budget: &QueryBudget,
    ) -> Result<Option<(String, BudgetLease)>> {
        let mut value = None;
        let found = self
            .tx
            .query_row(sql, [key], |row| {
                value = Some(self.decode_body(row.get_ref(0)?, budget));
                Ok(())
            })
            .optional();
        match found {
            // A stored value past the public length limit is that limit's refusal.
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::TooBig) => {
                return Err(super::limit(
                    "value_bytes",
                    self.value_bytes.saturating_add(1),
                ));
            }
            other => other.sql()?,
        };
        value.transpose()
    }
    /// A lease for a value of `size` bytes, refused past `value_bytes`.
    fn sized(&self, size: u64, budget: &QueryBudget) -> Result<BudgetLease> {
        if size > self.value_bytes {
            return Err(super::limit("value_bytes", size));
        }
        let mut lease = budget.reserve(0)?;
        super::charge(&mut lease, size)?;
        Ok(lease)
    }
    fn decode_body(
        &self,
        stored: ValueRef<'_>,
        budget: &QueryBudget,
    ) -> Result<(String, BudgetLease)> {
        let corrupt = |e: body_codec::CodecError| match e {
            body_codec::CodecError::ColdReference => StoreError::ColdTierAbsent,
            other => StoreError::Backend {
                source: BackendSource::new(other),
            },
        };
        let size = match stored {
            ValueRef::Text(text) => text.len() as u64,
            // A header that gives no size is a cold reference or a corrupt body: decode names it.
            ValueRef::Blob(blob) => match body_codec::decoded_len(blob) {
                Some(size) => size,
                None => {
                    return Err(body_codec::decode(blob)
                        .err()
                        .map_or_else(|| refused("body", "unsized body"), corrupt));
                }
            },
            _ => 0,
        };
        let lease = self.sized(size, budget)?;
        let plain = match stored {
            ValueRef::Text(text) => text.to_vec(),
            ValueRef::Blob(blob) => body_codec::decode(blob).map_err(corrupt)?,
            _ => Vec::new(),
        };
        let body = String::from_utf8(plain).map_err(|_| refused("body", "invalid UTF-8"))?;
        Ok((body, lease))
    }
    /// One row of a graph table as SQL values: `NodeId`s and relation names looked up. A text
    /// moves out of the table, whose charge for it holds until the cursor is released.
    fn table_row(&self, table: &mut Table, at: usize) -> Option<Result<Vec<Value>>> {
        let names = &table.names;
        let cells = table
            .cells
            .get_mut(at * table.width..(at + 1) * table.width)?;
        Some(
            cells
                .iter_mut()
                .map(|cell| {
                    Ok(match cell {
                        Out::Node(n) => Value::Text(self.public_graph_id(*n)?),
                        Out::Integer(n) => Value::Integer(*n),
                        Out::Real(x) => Value::Real(*x),
                        Out::Kind(kind) => Value::Text((*kind).into()),
                        Out::Text(text) => Value::Text(std::mem::take(text).into_string()),
                        Out::Rel(rel) => names
                            .iter()
                            .find(|(id, _)| id == &*rel)
                            .map(|(_, name)| Value::Text(name.clone()))
                            .ok_or_else(|| {
                                refused("rels", "edge outside the selected relations")
                            })?,
                        Out::Null => Value::Null,
                    })
                })
                .collect(),
        )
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
    /// The charge of the row last handed to SQLite, held until the next row or the close.
    held: Option<BudgetLease>,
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
        /// The ranking's slot in the statement's cache, which sets its rowid range.
        slot: usize,
    },
    Body(Option<(String, BudgetLease)>),
    Table(Table),
}
/// One graph scan's arguments by name, with the bounds, direction, window and relations read.
struct Args<'s> {
    arguments: Vec<(&'static str, &'s Value)>,
    caps: Caps,
    dir: Direction,
    window: (i64, i64),
    rels: RelSelection,
    names: Vec<(RelId, String)>,
}
impl Args<'_> {
    /// The text of the argument `name`.
    fn text(&self, name: &str) -> Result<&str> {
        self.arguments
            .iter()
            .find_map(|(argument, value)| match value {
                Value::Text(text) if *argument == name => Some(text.as_str()),
                _ => None,
            })
            .ok_or_else(|| refused(name, "NodeId text required"))
    }
}
/// One value of a graph function's row; local ids and relation ids become public names only
/// as the row is handed to SQLite.
#[derive(Clone)]
pub(super) enum Out {
    Node(LocalId),
    Integer(i64),
    Real(f64),
    Kind(&'static str),
    /// A code fact's text, charged where it is copied.
    Text(Box<str>),
    Rel(RelId),
    Null,
}
/// A graph function's rows, `width` cells each, charged to the request; the engine's charge
/// for its result is held until the rows are released (wave 2 item 2.1.2).
struct Table {
    width: usize,
    cells: Vec<Out>,
    at: usize,
    names: Vec<(RelId, String)>,
    _hold: Option<Hold>,
    _charge: BudgetLease,
}
impl Table {
    fn new<const W: usize>(
        rows: usize,
        cells: impl Iterator<Item = [Out; W]>,
        hold: Option<Hold>,
        names: Vec<(RelId, String)>,
        budget: &QueryBudget,
    ) -> Result<Self> {
        let mut charge = budget.reserve(0)?;
        super::charge(
            &mut charge,
            (rows.saturating_mul(W) as u64).saturating_mul(size_of::<Out>() as u64),
        )?;
        let mut flat = Vec::with_capacity(rows * W);
        for row in cells.take(rows) {
            for cell in &row {
                if let Out::Text(text) = cell {
                    super::charge(&mut charge, text.len() as u64)?;
                }
            }
            flat.extend(row);
        }
        Ok(Self {
            width: W,
            cells: flat,
            at: 0,
            names,
            _hold: hold,
            _charge: charge,
        })
    }
}
/// A node sequence as (node, position from 0) rows.
fn steps(nodes: &[LocalId]) -> impl Iterator<Item = [Out; 2]> + '_ {
    (0..)
        .zip(nodes)
        .map(|(i, &n)| [Out::Node(n), Out::Integer(i)])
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
        // SQLite has moved past the previous row by the time it asks for the next one.
        let _previous = cursor.held.take();
        let row = match &mut cursor.data {
            Data::Empty => return None,
            Data::Model(at) => {
                let row = self.model.rows.get(*at)?;
                *at += 1;
                return Some(Ok(row.clone()));
            }
            Data::Search { ranked, next, slot } => {
                // A hit's rowid is its rank within its ranking's own range of 1501 (k is at most
                // 1500), in every scan of the statement, point lookups included.
                let at = next.next()?;
                let (id, score) = ranked.hits.get(at)?;
                let rowid = i64::try_from(slot.saturating_mul(1501).saturating_add(at + 1))
                    .unwrap_or(i64::MAX);
                Ok(vec![
                    Value::Text(id.clone()),
                    Value::Real(*score),
                    Value::Integer(rowid),
                ])
            }
            Data::Body(body) => {
                let (body, charge) = body.take()?;
                cursor.held = Some(charge);
                Ok(vec![Value::Text(body)])
            }
            Data::Table(table) => {
                let at = table.at;
                let row = self.table_row(table, at)?;
                table.at += 1;
                row
            }
        };
        Some(row.map_err(|e| self.record(e)))
    }
}
