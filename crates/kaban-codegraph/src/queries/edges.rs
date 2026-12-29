//! The edge reads as named statements (spec 11 T17, DEL-08, PC-3): each walks one code relation
//! one step from the node `?2` with `expand` at the statement's code view and projects the
//! nodes it reaches as `node_rows!` does. `?1` is the page offset.
//!
//! ```text
//!   implementers(id)  <== IMPLEMENTS sources        members(id)   ==> CONTAINS targets
//!   tests_for(id)     ==> TESTED_BY targets         tests_via(id) <== REFERENCES callers,
//!                                                     then their TESTED_BY targets at once
//!   file_members(file) = the file's symbols with no enclosing or containing symbol in it
//! ```
//!
//! One step reaches at most 1500 distinct nodes (`expand`'s cap, the row ceiling); a step cut
//! by it is refused (`SqliteCodeReader::rows`).

use std::collections::HashSet;

use super::{SqliteCodeReader, labelled, text, text_arg};
use crate::error::ReadError;
use crate::reader::{NodeRow, RowId};
use crate::{NodeKind, Range};

/// The `IMPLEMENTS` sources of `?2`.
pub const IMPLEMENTERS: &str = node_rows!(
    "SELECT id FROM expand(?2, 'code:IMPLEMENTS', 1, 1500, 'in') \
     WHERE kind = 'node' AND depth = 1",
    "TRUE"
);

/// The `CONTAINS` targets of `?2` (its direct members).
pub const MEMBERS: &str = node_rows!(
    "SELECT id FROM expand(?2, 'code:CONTAINS', 1, 1500) WHERE kind = 'node' AND depth = 1",
    "TRUE"
);

/// The `TESTED_BY` targets of the symbol or file `?2`.
pub const TESTED_BY: &str = node_rows!(
    "SELECT id FROM expand(?2, 'code:TESTED_BY', 1, 1500) WHERE kind = 'node' AND depth = 1",
    "TRUE"
);

/// The `TESTED_BY` targets of each of the comma-separated sources `?2` (`tests_via`'s callers),
/// each row with the source it was reached from (`via`).
pub const TESTED_BY_EACH: &str = node_rows!(
    "SELECT e.id AS id, e.from_id AS via FROM expand(?2, 'code:TESTED_BY', 1, 1500) AS e \
     WHERE e.kind = 'edge'",
    "TRUE",
    ", src.via"
);

/// The callers of `?2` for `tests_via`: the non-test functions and methods with a `REFERENCES`
/// edge to it that the view defines in a file (an external placeholder has none at the view).
pub const CALLERS: &str = node_rows!(
    "SELECT id FROM expand(?2, 'code:REFERENCES', 1, 1500, 'in') \
     WHERE kind = 'node' AND depth = 1",
    "c.is_test = 0 AND c.file IS NOT NULL AND src.s_label IN ('Function', 'Method')"
);

/// The test functions and methods of the view, each with its snippet (`tests_textual`).
pub const TEST_CALLABLES: &str = node_rows!(
    "SELECT id FROM \"code:Symbol\" WHERE label IN ('Function', 'Method')",
    "c.is_test = 1"
);

/// Every node defined in the file row with the public id `?2`.
pub const FILE_NODES: &str = node_rows!(
    "SELECT n.id FROM \"code:CodeFile\" AS cf JOIN code_nodes_in_file(cf.path) AS n \
     WHERE cf.id = ?2",
    "TRUE"
);

/// Every `CONTAINS` edge leaving a node of the file row `?2`: its source and its target.
pub const FILE_CONTAINS: &str = "SELECT e.from_id, e.id FROM \"code:CodeFile\" AS cf \
     JOIN code_nodes_in_file(cf.path) AS n JOIN expand(n.id, 'code:CONTAINS', 1, 1500) AS e \
     WHERE cf.id = ?2 AND e.kind = 'edge' AND e.from_id = n.id LIMIT -1 OFFSET ?1";

/// The labels whose `CONTAINS` edges without an enclosing range do not make a member nested.
const NAMESPACES: [&str; 3] = ["Package", "Module", "Namespace"];

/// The top-level symbols of `file` (G3): its symbols with no other symbol of the file whose
/// enclosing range holds their definition (and whose definition does not), and no
/// `CONTAINS` parent in the file without an enclosing range but a namespace; in definition
/// range order. A `CONTAINS` walk cut by its cap is [`ReadError::OutOfRange`] (`rows`).
pub(super) fn file_members(
    reader: &SqliteCodeReader,
    file: &RowId,
    labels: &[&str],
) -> Result<Vec<NodeRow>, ReadError> {
    let args = [text_arg(file.as_str())];
    let symbols: Vec<NodeRow> = reader
        .rows(FILE_NODES, &args)?
        .into_iter()
        .filter(|r| r.kind == NodeKind::Symbol)
        .collect();
    let (contains, cut) = reader.page(FILE_CONTAINS, &args, |row| match row {
        [from, to, ..] => Ok((text(from), text(to))),
        _ => Err(ReadError::Malformed { column: "row" }),
    })?;
    // an edge the walk left out could hide a nested member as top-level: refused (RV-7)
    if cut {
        return Err(ReadError::OutOfRange { argument: "rows" });
    }
    let contains: HashSet<(String, String)> = contains
        .into_iter()
        .filter_map(|(from, to)| Some((from?, to?)))
        .collect();
    let nested = |s: &NodeRow| {
        symbols.iter().any(|p| match (p.enc, s.def) {
            (Some(enc), Some(def)) => {
                encloses(enc, def) && p.def.is_some_and(|d| !encloses(d, def))
            }
            (None, _) => {
                !NAMESPACES.contains(&p.label.as_str())
                    && contains.contains(&(p.id.as_str().to_owned(), s.id.as_str().to_owned()))
            }
            (Some(_), None) => false,
        })
    };
    // the scan is quadratic in the file's symbols: it polls the request's deadline as it goes
    let mut out = Vec::new();
    for s in &symbols {
        reader.within_deadline()?;
        if labelled(s, labels) && !nested(s) {
            out.push(s.clone());
        }
    }
    out.sort_by(|a, b| {
        let at = |r: &NodeRow| r.def.map(|d| (d.sl, d.sc));
        at(a).cmp(&at(b)).then_with(|| a.r#ref.cmp(&b.r#ref))
    });
    Ok(out)
}

/// Whether `outer` holds `inner`, ends included.
fn encloses(outer: Range, inner: Range) -> bool {
    (outer.sl, outer.sc) <= (inner.sl, inner.sc) && (inner.el, inner.ec) <= (outer.el, outer.ec)
}
