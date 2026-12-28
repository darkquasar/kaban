//! `neighbours` (spec 11 T17 Q5): the bounded BFS in Rust over one named statement per hub,
//! the hub's incident edges of the asked relations with each far node's row.
//!
//! ```text
//!   frontier hub ==> TOUCHING (expand both, 1 step) ==> locals hidden, (far ref, type) order,
//!                    per-hub bound ==> distinct (src, type, dst) edges, total bound ==> next hub
//! ```

use std::collections::HashSet;

use kaban_core::SqlValue;

use super::{NODE_CELLS, SqliteCodeReader, node_row, text, text_arg};
use crate::EdgeType;
use crate::NodeKind;
use crate::error::ReadError;
use crate::limits::{Depth, Limits};
use crate::reader::{NeighbourEdge, NeighbourGraph, NodeRow, RowId};

/// Every edge of the relations `?3` (comma-separated stored names) with the node `?2` at one end:
/// the far node's row, then the edge's source and relation.
pub const TOUCHING: &str = node_rows!(
    "SELECT CASE WHEN e.from_id = ?2 THEN e.id ELSE e.from_id END AS id, \
     e.from_id AS from_id, e.rel AS rel FROM expand(?2, ?3, 1, 1500, 'both') AS e \
     WHERE e.kind = 'edge' AND (e.from_id = ?2 OR e.id = ?2)",
    "TRUE",
    ", src.from_id, src.rel"
);

/// One edge touching a hub: the far node, the edge type and whether the hub is its source.
struct Touch {
    far: NodeRow,
    r#type: EdgeType,
    outgoing: bool,
}

/// The edges touching `hub` and whether `expand`'s cap cut them.
fn touching(
    reader: &SqliteCodeReader,
    hub: &RowId,
    rels: &str,
) -> Result<(Vec<Touch>, bool), ReadError> {
    let args = [text_arg(hub.as_str()), text_arg(rels)];
    reader.page(TOUCHING, &args, |row: &[SqlValue]| {
        let far = node_row(row)?;
        let [from, rel] = row.get(NODE_CELLS..).unwrap_or_default() else {
            return Err(ReadError::Malformed { column: "edge" });
        };
        let r#type = text(rel)
            .and_then(|rel| EdgeType::ALL.into_iter().find(|t| t.stored() == rel))
            .ok_or(ReadError::Malformed { column: "rel" })?;
        Ok(Touch {
            far,
            r#type,
            outgoing: text(from).as_deref() == Some(hub.as_str()),
        })
    })
}

/// The BFS of `CodeGraphReader::neighbours_with` under [`Limits::DEFAULT`].
pub(super) fn neighbours(
    reader: &SqliteCodeReader,
    start: &RowId,
    depth: Depth,
    edge_types: &[EdgeType],
    include_locals: bool,
) -> Result<NeighbourGraph, ReadError> {
    let limits = Limits::DEFAULT;
    // a `Depth` is valid relative to the `Limits` it was built under; this reader's own
    // ceiling is checked here, at the boundary (RG2-4)
    if depth.get() > limits.depth_max {
        return Err(ReadError::OutOfRange { argument: "depth" });
    }
    let Some(start_row) = reader.one(super::nodes::NODE_BY_ID, &[text_arg(start.as_str())])? else {
        return Ok(NeighbourGraph::default());
    };
    let types = if edge_types.is_empty() {
        &EdgeType::ALL[..]
    } else {
        edge_types
    };
    let rels = types
        .iter()
        .map(|t| t.stored())
        .collect::<Vec<_>>()
        .join(",");
    let mut frontier = vec![(start.clone(), start_row.r#ref.clone())];
    let mut graph = NeighbourGraph {
        nodes: vec![start_row],
        ..NeighbourGraph::default()
    };
    let mut visited: HashSet<RowId> = HashSet::from([start.clone()]);
    // an edge touches both of its ends: it is emitted and counted once, by its identity (RG2-3)
    let mut emitted: HashSet<(RowId, EdgeType, RowId)> = HashSet::new();
    for _ in 0..depth.get() {
        let mut next: Vec<NodeRow> = Vec::new();
        for (hub, hub_ref) in &frontier {
            let (mut touches, cut) = touching(reader, hub, &rels)?;
            graph.truncated |= cut;
            if !include_locals {
                let before = touches.len();
                touches.retain(|t| t.far.kind != NodeKind::Local);
                graph.locals_hidden += before - touches.len();
            }
            touches.sort_by(|a, b| {
                (&a.far.r#ref, a.r#type.as_str(), !a.outgoing).cmp(&(
                    &b.far.r#ref,
                    b.r#type.as_str(),
                    !b.outgoing,
                ))
            });
            if touches.len() > limits.neighbours_per_hub {
                graph.truncated = true;
            }
            for t in touches.into_iter().take(limits.neighbours_per_hub) {
                let identity = if t.outgoing {
                    (hub.clone(), t.r#type, t.far.id.clone())
                } else {
                    (t.far.id.clone(), t.r#type, hub.clone())
                };
                if !emitted.insert(identity) {
                    continue;
                }
                if graph.edges.len() >= limits.neighbours_total {
                    graph.truncated = true;
                    break;
                }
                let (from, to) = if t.outgoing {
                    (hub_ref.clone(), t.far.r#ref.clone())
                } else {
                    (t.far.r#ref.clone(), hub_ref.clone())
                };
                graph.edges.push(NeighbourEdge {
                    from,
                    r#type: t.r#type,
                    to,
                });
                if visited.insert(t.far.id.clone()) {
                    next.push(t.far);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        next.sort_by(|a, b| a.r#ref.cmp(&b.r#ref));
        frontier = next
            .iter()
            .map(|n| (n.id.clone(), n.r#ref.clone()))
            .collect();
        graph.nodes.extend(next);
    }
    Ok(graph)
}
