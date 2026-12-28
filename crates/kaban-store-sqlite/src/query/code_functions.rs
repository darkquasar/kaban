//! The per-commit code facts as table functions (spec 11 T16, COD-02): each reads the code
//! graph of the statement's `code@` view through its pinned graph, so a node's facts are those
//! of that commit. Rows share one shape: a leading `present` or `id` cell, the defining file,
//! the definition range, the enclosing range and the roles (an absent range is null).
//!
//! ```text
//!   code_node(id)            => one row: present (0/1), file, def range, enclosing range, roles
//!   code_nodes_in_file(path) => every present node defined in the file `path`, in id order
//! ```

use kaban_core::query_budget::QueryBudget;
use kaban_core::{CodeKind, CodeRange, Result};
use kaban_index_graph::{LocalId, View};
use kaban_vtab::{Arg, ColumnDef, ColumnKind, Value};
use rusqlite::{Connection, OptionalExtension};

use super::functions::Out;
use super::refused;
use crate::catalog::code_class::{DEFINITION, Definition};
use crate::catalog::graph_class::graph_error;
use crate::sql_error::SqlResultExt;

/// The cells of one row.
pub(super) const WIDTH: usize = 11;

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

/// The leading cell, the ten fact cells, then the one argument.
macro_rules! fact_columns {
    ($first:expr, $argument:expr) => {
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
            $argument,
        ]
    };
}

/// `code_node(id)`.
pub(super) const CODE_NODE: &[ColumnDef] =
    fact_columns!(column("present", Integer, false), column("n", Text, true));
/// `code_nodes_in_file(path)`.
pub(super) const CODE_NODES_IN_FILE: &[ColumnDef] =
    fact_columns!(column("id", Text, false), column("path", Text, true));

/// Whether `name` is a code function.
pub(super) fn is_code(name: &str) -> bool {
    matches!(name, "code_node" | "code_nodes_in_file")
}

/// The rows of the code function `name` over `graph` (the statement's code view), with `file`
/// for a path's file node ([`file_rid`] under the guard) and `node` for a `NodeId` argument.
///
/// # Errors
/// Wrong arguments refuse by name; the graph's, the fact format's and SQLite's errors.
pub(super) fn rows(
    name: &str,
    args: &[Value],
    file: impl Fn(&str) -> Result<Option<LocalId>>,
    graph: &View<'_>,
    node: impl Fn(&str) -> Result<Option<LocalId>>,
    budget: &QueryBudget,
) -> Result<Vec<[Out; WIDTH]>> {
    match (name, args) {
        ("code_node", [Value::Text(id)]) => {
            let n = node(id)?.filter(|n| graph.contains(*n));
            let Some(n) = n else {
                let mut row = [Out::Null; WIDTH];
                row[0] = Out::Integer(0);
                return Ok(vec![row]);
            };
            Ok(vec![row(Out::Integer(1), definition(graph, n)?)])
        }
        ("code_nodes_in_file", [Value::Text(path)]) => {
            let Some(file) = file(path)? else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for n in graph.nodes(budget) {
                let n = n.map_err(graph_error)?;
                let d = definition(graph, n)?;
                if d.file == Some(file) && n != file {
                    out.push(row(Out::Node(n), d));
                }
            }
            Ok(out)
        }
        _ => Err(refused("arguments", "invalid table function arguments")),
    }
}

/// The local id of the file row of `path` in the pin's transaction `rows`.
///
/// # Errors
/// SQLite errors.
pub(super) fn file_rid(rows: &Connection, path: &str) -> Result<Option<LocalId>> {
    let rid: Option<i64> = rows
        .query_row(
            "SELECT rid FROM main.node WHERE kind = ?1 AND dup_key = ?2 AND lifecycle <> 'purged'",
            [CodeKind::File.stored(), path],
            |r| r.get(0),
        )
        .optional()
        .sql()?;
    Ok(rid.and_then(|r| u32::try_from(r).ok()).map(LocalId))
}

fn definition(graph: &View<'_>, n: LocalId) -> Result<Definition> {
    graph
        .fact(n, DEFINITION)
        .map_or(Ok(Definition::default()), Definition::decode)
}

fn row(first: Out, d: Definition) -> [Out; WIDTH] {
    let range = |r: Option<CodeRange>| {
        r.map_or([Out::Null; 4], |r| {
            [r.sl, r.sc, r.el, r.ec].map(|v| Out::Integer(i64::from(v)))
        })
    };
    let mut row = [Out::Null; WIDTH];
    row[0] = first;
    row[1] = d.file.map_or(Out::Null, Out::Node);
    row[2..6].copy_from_slice(&range(d.def));
    row[6..10].copy_from_slice(&range(d.enclosing));
    row[10] = Out::Integer(i64::from(d.roles));
    row
}
