//! The per-commit code facts as table functions (spec 11 T16, COD-02): each reads the code
//! graph of the statement's `code@` view through its pinned graph, so a node's facts are those
//! of that commit. Rows share one shape: a leading `present` or `id` cell, the defining file,
//! the definition range, the enclosing range, the roles, the raw SCIP symbol, the file's
//! language, the test flag and a symbol's name and label at the view (an absent range or text
//! is null). The file and range functions
//! enumerate the file's members in the view (its `MEMBERS` fact), never every node.
//!
//! ```text
//!   code_node(id)            => one row: present (0/1), file, def range, enclosing range, roles,
//!                               raw, language, is_test, name, label
//!   code_nodes_in_file(path) => every present node defined in the file `path`, in id order
//!   code_nodes_in_ranges(path, start_line, end_line)
//!                            => those whose definition range touches the inclusive lines
//!   code_nodes_enclosing(path, start_line, end_line)
//!                            => the innermost non-local nodes whose enclosing range touches
//!                               the lines: one holding another such range is dropped (GIT-04)
//!   code_occurrences(id)     => each occurrence of the node: file, range, roles, enclosing node
//!   code_occurrences_in_file(path)
//!                            => each occurrence in the file: node, range, roles, enclosing node
//!   code_snippet(id)         => one row: the node's snippet, none without one
//!   code_meta()              => one row: the view's meta as a JSON object (Q4) and the view's
//!                               generation (its newest extent's id), none if absent
//!   code_edges(n, rels)      => every edge of `rels` with `n` at one end: from, rel, to; the
//!                               complete incident edges a hub's walk ranks (T17 Q5), no cap
//! ```
//!
//! `code_edges` runs on the graph engine beside `expand` (its relations are checked there);
//! its rows come from [`incident`].
//!
//! A path names the file row of the workspace that imported the view (`view_info`), and every
//! row's allocation is charged on the statement's budget before it grows. Lines are 0-based as stored and
//! a range is end-exclusive: `[sl:sc, el:ec)` touches `sl..=el` when `ec > 0`, else `sl..el`;
//! an inverted line interval touches nothing.

use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::{CodeKind, CodeRange, Result, ViewName};
use kaban_index_graph::{Direction, LocalId, RelSelection, View};
use kaban_vtab::{Arg, ColumnDef, ColumnKind, Value};
use rusqlite::{Connection, OptionalExtension};

use super::functions::Out;
use super::refused;
use crate::catalog::code_class::{
    DEFINITION, Definition, LANGUAGE, MEMBERS, OCCURRENCES, Occurrence, RAW, SNIPPET, SYMBOL,
    current_facts, decode_members, decode_symbol, decode_text, view_info,
};
use crate::catalog::graph_class::graph_error;
use crate::sql_error::SqlResultExt;

/// The cells of one row.
pub(super) const WIDTH: usize = 16;

const fn column(name: &'static str, kind: ColumnKind, argument: bool) -> ColumnDef {
    ColumnDef {
        name,
        kind,
        argument: if argument {
            Some(Arg { required: true })
        } else {
            None
        },
    }
}

use ColumnKind::{Integer, Text};

/// The leading cell, the fifteen fact cells, then the arguments.
macro_rules! fact_columns {
    ($first:expr, $($argument:expr),+) => {
        &[
            $first,
            column("file", Text, false),
            column("def_start_line", Integer, false),
            column("def_start_col", Integer, false),
            column("def_end_line", Integer, false),
            column("def_end_col", Integer, false),
            column("enc_start_line", Integer, false),
            column("enc_start_col", Integer, false),
            column("enc_end_line", Integer, false),
            column("enc_end_col", Integer, false),
            column("roles", Integer, false),
            column("raw", Text, false),
            column("language", Text, false),
            column("is_test", Integer, false),
            column("name", Text, false),
            column("label", Text, false),
            $($argument),+
        ]
    };
}

/// `code_node(id)`.
pub(super) const CODE_NODE: &[ColumnDef] =
    fact_columns!(column("present", Integer, false), column("n", Text, true));
/// `code_nodes_in_file(path)`.
pub(super) const CODE_NODES_IN_FILE: &[ColumnDef] =
    fact_columns!(column("id", Text, false), column("path", Text, true));
/// `code_nodes_in_ranges(path, start_line, end_line)`, and `code_nodes_enclosing` alike.
pub(super) const CODE_NODES_IN_RANGES: &[ColumnDef] = fact_columns!(
    column("id", Text, false),
    column("path", Text, true),
    column("start_line", Integer, true),
    column("end_line", Integer, true)
);

/// `code_occurrences(id)`: file, range, roles, enclosing node, then the argument.
pub(super) const CODE_OCCURRENCES: &[ColumnDef] = &[
    column("file", Text, false),
    column("start_line", Integer, false),
    column("start_col", Integer, false),
    column("end_line", Integer, false),
    column("end_col", Integer, false),
    column("roles", Integer, false),
    column("enclosing", Text, false),
    column("n", Text, true),
];
/// `code_occurrences_in_file(path)`: the occurring node, range, roles, enclosing node, then the
/// argument.
pub(super) const CODE_OCCURRENCES_IN_FILE: &[ColumnDef] = &[
    column("id", Text, false),
    column("start_line", Integer, false),
    column("start_col", Integer, false),
    column("end_line", Integer, false),
    column("end_col", Integer, false),
    column("roles", Integer, false),
    column("enclosing", Text, false),
    column("path", Text, true),
];
/// The cells of one occurrence row.
pub(super) const OCCURRENCE_WIDTH: usize = 7;

/// `code_snippet(id)`.
pub(super) const CODE_SNIPPET: &[ColumnDef] =
    &[column("snippet", Text, false), column("n", Text, true)];

/// `code_meta()`: the meta, then the view's generation (a purge or a fold replaces the view's
/// extents, so the id changes; an extent id is never reused).
pub(super) const CODE_META: &[ColumnDef] = &[
    column("meta", Text, false),
    column("generation", Integer, false),
];

/// `code_edges(n, rels)`: an edge's source, relation and target, then the arguments.
pub(super) const CODE_EDGES: &[ColumnDef] = &[
    column("from_id", Text, false),
    column("rel", Text, false),
    column("to_id", Text, false),
    column("n", Text, true),
    column("rels", Text, true),
];
/// The cells of one edge row.
pub(super) const EDGE_WIDTH: usize = 3;

/// Whether `name` is a code function.
pub(super) fn is_code(name: &str) -> bool {
    matches!(
        name,
        "code_node"
            | "code_nodes_in_file"
            | "code_nodes_in_ranges"
            | "code_nodes_enclosing"
            | "code_occurrences"
            | "code_occurrences_in_file"
            | "code_snippet"
            | "code_meta"
    )
}

/// What a code function over the graph returns.
pub(super) enum Rows<'v> {
    /// Fact rows, each charged on the lease.
    Facts(Vec<[Out; WIDTH]>, BudgetLease),
    /// Occurrence rows, each charged on the lease.
    Occurrences(Vec<[Out; OCCURRENCE_WIDTH]>, BudgetLease),
    /// The snippet's text in the view, not yet copied or charged (the caller checks it
    /// against `value_bytes` first).
    Snippet(Option<&'v str>),
}

/// The rows of the code function `name` over `graph` (the statement's code view), with `file`
/// for a path's file row ([`file_rid`] under the guard), `node` for a `NodeId` argument and
/// `local` for whether a node's row is a local ([`is_local`] under the guard).
///
/// # Errors
/// Wrong arguments refuse by name; the graph's, the budget's, the fact format's and SQLite's
/// errors.
pub(super) fn rows<'v>(
    name: &str,
    args: &[Value],
    file: impl Fn(&str, &dyn Fn(LocalId) -> bool) -> Result<Option<LocalId>>,
    graph: &'v View<'_>,
    node: impl Fn(&str) -> Result<Option<LocalId>>,
    local: impl Fn(LocalId) -> Result<bool>,
    budget: &QueryBudget,
) -> Result<Rows<'v>> {
    let mut lease = budget.reserve(0)?;
    let present =
        |id: &str| Ok::<_, kaban_core::StoreError>(node(id)?.filter(|n| graph.contains(*n)));
    match (name, args) {
        ("code_node", [Value::Text(id)]) => {
            super::charge(&mut lease, size_of::<[Out; WIDTH]>() as u64)?;
            let Some(n) = present(id)? else {
                let mut row = [const { Out::Null }; WIDTH];
                row[0] = Out::Integer(0);
                return Ok(Rows::Facts(vec![row], lease));
            };
            let row = row(graph, Out::Integer(1), n, definition(graph, n)?, &mut lease)?;
            Ok(Rows::Facts(vec![row], lease))
        }
        ("code_nodes_in_file", [Value::Text(path)]) => {
            let mut out = Vec::new();
            let Some(file) = file(path, &|f| graph.contains(f))? else {
                return Ok(Rows::Facts(out, lease));
            };
            for n in members(graph, file)? {
                budget.check()?;
                let row = row(graph, Out::Node(n), n, definition(graph, n)?, &mut lease)?;
                push(&mut out, row, &mut lease)?;
            }
            Ok(Rows::Facts(out, lease))
        }
        (
            "code_nodes_in_ranges" | "code_nodes_enclosing",
            [Value::Text(path), Value::Integer(from), Value::Integer(to)],
        ) => {
            let enclosing = name == "code_nodes_enclosing";
            if *from < 0 || *to < 0 {
                let arg = if *from < 0 { "start_line" } else { "end_line" };
                return Err(refused(arg, "a line is 0 or more"));
            }
            let mut out = Vec::new();
            let Some(file) = file(path, &|f| graph.contains(f))? else {
                return Ok(Rows::Facts(out, lease));
            };
            let mut spans = Vec::new();
            for n in members(graph, file)? {
                budget.check()?;
                let d = definition(graph, n)?;
                let span = if enclosing { d.enclosing } else { d.def };
                let Some(span) = span.filter(|r| touches(*r, *from, *to)) else {
                    continue;
                };
                if enclosing && local(n)? {
                    continue;
                }
                if enclosing {
                    push(&mut spans, span, &mut lease)?;
                }
                let row = row(graph, Out::Node(n), n, d, &mut lease)?;
                push(&mut out, row, &mut lease)?;
            }
            if enclosing {
                // a span holding another candidate's is its parent: dropped (kept rows keep
                // their order); the comparisons poll the budget every POLL_EVERY of them
                let mut kept = 0;
                for (i, s) in spans.iter().enumerate() {
                    let mut parent = false;
                    for (j, o) in spans.iter().enumerate() {
                        if j % POLL_EVERY == 0 {
                            budget.check()?;
                        }
                        if o != s && holds(*s, *o) {
                            parent = true;
                            break;
                        }
                    }
                    if !parent {
                        out.swap(kept, i);
                        kept += 1;
                    }
                }
                out.truncate(kept);
            }
            Ok(Rows::Facts(out, lease))
        }
        ("code_occurrences_in_file", [Value::Text(path)]) => {
            let mut out = Vec::new();
            let Some(file) = file(path, &|f| graph.contains(f))? else {
                return Ok(Rows::Occurrences(out, lease));
            };
            for n in graph.nodes(budget) {
                let n = n.map_err(graph_error)?;
                let Some(fact) = graph.fact(n, OCCURRENCES) else {
                    continue;
                };
                for o in Occurrence::decode_all(fact)? {
                    // an occurrence in another file is skipped, the budget polled all the same
                    budget.check()?;
                    if o.file == file {
                        push(&mut out, occurrence(Out::Node(n), &o), &mut lease)?;
                    }
                }
            }
            Ok(Rows::Occurrences(out, lease))
        }
        ("code_occurrences", [Value::Text(id)]) => {
            let mut out = Vec::new();
            let Some(fact) = present(id)?.and_then(|n| graph.fact(n, OCCURRENCES)) else {
                return Ok(Rows::Occurrences(out, lease));
            };
            for o in Occurrence::decode_all(fact)? {
                budget.check()?;
                push(&mut out, occurrence(Out::Node(o.file), &o), &mut lease)?;
            }
            Ok(Rows::Occurrences(out, lease))
        }
        ("code_snippet", [Value::Text(id)]) => {
            let fact = present(id)?.and_then(|n| graph.fact(n, SNIPPET));
            Ok(Rows::Snippet(fact.map(decode_text).transpose()?))
        }
        _ => Err(refused("arguments", "invalid table function arguments")),
    }
}

/// The rows of `code_edges`: every edge of `rels` with the present node `n` at one end in
/// `graph`, its outgoing edges then its incoming ones (a self-loop once), each charged on the
/// lease. Nothing is capped: the statement's row ceiling and budget bound the read.
///
/// # Errors
/// The graph's and the budget's errors.
pub(super) fn incident(
    graph: &View<'_>,
    n: LocalId,
    rels: &RelSelection,
    budget: &QueryBudget,
) -> Result<(Vec<[Out; EDGE_WIDTH]>, BudgetLease)> {
    let mut lease = budget.reserve(0)?;
    let mut out = Vec::new();
    for outgoing in [true, false] {
        let dir = if outgoing {
            Direction::Out
        } else {
            Direction::In
        };
        for edge in graph.neighbours(n, rels, dir, budget) {
            let (far, rel, _) = edge.map_err(graph_error)?;
            let row = match (outgoing, far == n) {
                (true, _) => [Out::Node(n), Out::Rel(rel), Out::Node(far)],
                (false, false) => [Out::Node(far), Out::Rel(rel), Out::Node(n)],
                (false, true) => continue,
            };
            push(&mut out, row, &mut lease)?;
        }
    }
    Ok((out, lease))
}

/// The local id of the first file row of `path` that the workspace importing `view` holds and
/// `viewed` accepts (the view's graph holds it), in the pin's transaction `rows`: rows of one
/// path can share a workspace, and only the view's own one answers.
///
/// # Errors
/// `CodeRefused("parent_needs_reimport")` for a view of an older fact format (its files have
/// no membership to enumerate); SQLite errors.
pub(super) fn file_rid(
    rows: &Connection,
    view: &ViewName,
    path: &str,
    viewed: &dyn Fn(LocalId) -> bool,
) -> Result<Option<LocalId>> {
    current_facts(rows, view)?;
    view_info(rows, view, |_, ws| {
        // the active row by its key's index (`+kind` keeps the kind off node_scope, which
        // would scan the workspace's active files), then the archived or tombstoned ones
        let mut stmt = rows
            .prepare_cached(
                "SELECT rid FROM main.node
                   WHERE workspace_id = ?1 AND dup_key = ?3 AND +kind = ?2 AND lifecycle = 'active'
                 UNION ALL
                 SELECT rid FROM main.node WHERE kind = ?2 AND lifecycle IN ('archived', 'tombstoned')
                   AND workspace_id = ?1 AND dup_key = ?3",
            )
            .sql()?;
        let mut found = stmt.query([ws, CodeKind::File.stored(), path]).sql()?;
        while let Some(row) = found.next().sql()? {
            let rid = u32::try_from(row.get::<_, i64>(0).sql()?).ok().map(LocalId);
            if let Some(rid) = rid.filter(|r| viewed(*r)) {
                return Ok(Some(rid));
            }
        }
        Ok(None)
    })
    .map(Option::flatten)
}

/// Whether the row of `n` is a code local, in the pin's transaction `rows`.
///
/// # Errors
/// SQLite errors.
pub(super) fn is_local(rows: &Connection, n: LocalId) -> Result<bool> {
    let kind: Option<String> = rows
        .prepare_cached("SELECT kind FROM main.node WHERE rid = ?1")
        .sql()?
        .query_row([i64::from(n.0)], |r| r.get(0))
        .optional()
        .sql()?;
    Ok(kind.as_deref() == Some(CodeKind::Local.stored()))
}

/// Whether `r` touches a line of the inclusive interval `from..=to` (module doc's rule).
fn touches(r: CodeRange, from: i64, to: i64) -> bool {
    let last = if r.ec > 0 {
        Some(r.el)
    } else {
        r.el.checked_sub(1)
    };
    from <= to
        && last.is_some_and(|last| last >= r.sl && i64::from(r.sl) <= to && i64::from(last) >= from)
}

/// How many span comparisons run between two budget polls.
const POLL_EVERY: usize = 1024;

/// Whether the range `outer` holds `inner` (positions compared as (line, column)).
fn holds(outer: CodeRange, inner: CodeRange) -> bool {
    (outer.sl, outer.sc) <= (inner.sl, inner.sc) && (inner.el, inner.ec) <= (outer.el, outer.ec)
}

/// Push `row` onto `out`, its allocation's growth charged on `lease` before it happens.
fn push<T>(out: &mut Vec<T>, row: T, lease: &mut BudgetLease) -> Result<()> {
    if out.len() == out.capacity() {
        let more = out.capacity().max(4);
        super::charge(lease, (more * size_of::<T>()) as u64)?;
        out.reserve_exact(more);
    }
    out.push(row);
    Ok(())
}

/// An occurrence row led by `first`: range, roles and enclosing node.
fn occurrence(first: Out, o: &Occurrence) -> [Out; OCCURRENCE_WIDTH] {
    let [sl, sc, el, ec] =
        [o.range.sl, o.range.sc, o.range.el, o.range.ec].map(|v| Out::Integer(v.into()));
    [
        first,
        sl,
        sc,
        el,
        ec,
        Out::Integer(o.roles.into()),
        o.enclosing.map_or(Out::Null, Out::Node),
    ]
}

fn definition(graph: &View<'_>, n: LocalId) -> Result<Definition> {
    graph
        .fact(n, DEFINITION)
        .map_or(Ok(Definition::default()), Definition::decode)
}

/// The nodes `file` defines in `graph` (its [`MEMBERS`] fact), in local id order.
fn members<'v>(graph: &'v View<'_>, file: LocalId) -> Result<impl Iterator<Item = LocalId> + 'v> {
    let members = graph.fact(file, MEMBERS).map(decode_members).transpose()?;
    Ok(members.into_iter().flatten())
}

/// The fact row of `n` led by `first`, its definition `d` and its text facts read from `graph`;
/// a text's copy is charged on `lease` before it is made.
fn row(
    graph: &View<'_>,
    first: Out,
    n: LocalId,
    d: Definition,
    lease: &mut BudgetLease,
) -> Result<[Out; WIDTH]> {
    // a symbol's name and label as this view recorded them (its row holds only the latest)
    let (name, label) = match graph.fact(n, SYMBOL).map(decode_symbol).transpose()? {
        Some((name, label)) => {
            super::charge(lease, (name.len() + label.len()) as u64)?;
            (Out::Text(name.into()), Out::Text(label.into()))
        }
        None => (Out::Null, Out::Null),
    };
    let mut text = |key: u8| -> Result<Out> {
        let Some(t) = graph.fact(n, key).map(decode_text).transpose()? else {
            return Ok(Out::Null);
        };
        super::charge(lease, t.len() as u64)?;
        Ok(Out::Text(t.into()))
    };
    let range = |r: Option<CodeRange>| {
        r.map_or([const { Out::Null }; 4], |r| {
            [r.sl, r.sc, r.el, r.ec].map(|v| Out::Integer(i64::from(v)))
        })
    };
    let [ds, dc, de, dd] = range(d.def);
    let [es, ec, ee, ed] = range(d.enclosing);
    Ok([
        first,
        d.file.map_or(Out::Null, Out::Node),
        ds,
        dc,
        de,
        dd,
        es,
        ec,
        ee,
        ed,
        Out::Integer(i64::from(d.roles)),
        text(RAW)?,
        text(LANGUAGE)?,
        Out::Integer(i64::from(d.is_test)),
        name,
        label,
    ])
}
