//! The S1 query set (spec 11 QRY-01, QRY-02; S1 report section 1), its one SQL copy, and the
//! hand-written store pipeline it is compared with, `NodeId` in and `NodeId` out on both sides:
//! a) search and fetch, b) search, expand and fetch, c) edges by source label, counted per
//! relation. The equality suite and `kaban bench query` share it.

use std::collections::BTreeMap;

use kaban_core::query_budget::QueryBudget;
use kaban_core::text_index::{MatchMode, Searched, SeedFilter, TextHit, TextQuery};
use kaban_core::{
    MemoryStore, NodeId, Result, SqlValue, Statement, StoreError, TraverseDirection, TraverseQuery,
    ViewName,
};
use kaban_index_graph::{Caps, Direction, LocalId, RelSelection, expand};

use super::{MainGraph, with_main_graph};
use crate::SqliteStore;
use crate::catalog::graph_class::graph_error;

/// The searched term.
pub const TERM: &str = "football";
/// Search hits kept by a and b.
pub const HITS: usize = 20;
/// Targets one hit's expansion reaches at most, across all of [`RELS`].
pub const CAP: u32 = 50;
/// Rows b returns at most (its `LIMIT`, and the row limit its caller sets).
pub const ROWS: u32 = 200;
/// Relations c ranks at most.
pub const TOP: usize = 20;
/// The relations b expands over.
pub const RELS: [&str; 8] = [
    "MENTIONS",
    "ABOUT",
    "EVIDENCE_FOR",
    "DERIVED_FROM",
    "PART_OF",
    "NEXT",
    "LINKS_TO",
    "RELATES_TO",
];
/// The label c excludes by its edges' source.
pub const OTHER: &str = "Entity";

/// One result row.
pub type Row = Vec<SqlValue>;

fn text(s: impl Into<String>) -> SqlValue {
    SqlValue::Text(s.into())
}

fn statement(sql: String, params: Vec<SqlValue>) -> Statement {
    Statement {
        sql,
        params,
        view: ViewName::Main,
    }
}

/// a) the top [`HITS`] hits of [`TERM`] with each hit's summary and score.
#[must_use]
pub fn search_and_fetch() -> Statement {
    statement(
        format!(
            "SELECT s.id, n.summary, s.score FROM search(?1, {HITS}) s
             CROSS JOIN nodes n ON n.id = s.id"
        ),
        vec![text(TERM)],
    )
}

/// b) every hit of a, expanded one hop over [`RELS`] up to [`CAP`] targets, with each target's
/// summary, at most [`ROWS`] rows.
#[must_use]
pub fn search_expand_fetch() -> Statement {
    statement(
        format!(
            "SELECT s.id, e.id, n.summary FROM search(?1, {HITS}) s
             CROSS JOIN expand(s.id, ?2, 1, {CAP}) e
             CROSS JOIN nodes n ON n.id = e.id WHERE e.kind = 'node' LIMIT {ROWS}"
        ),
        vec![text(TERM), text(RELS.join(","))],
    )
}

/// c) edges whose source is not an [`OTHER`], counted per relation, by descending count then
/// relation, at most [`TOP`] rows.
#[must_use]
pub fn counts_by_rel() -> Statement {
    statement(
        format!(
            "SELECT e.rel, count(*) AS c FROM edges e JOIN nodes n ON n.id = e.src
             WHERE n.label <> '{OTHER}' GROUP BY e.rel ORDER BY c DESC, e.rel LIMIT {TOP}"
        ),
        vec![],
    )
}

fn summary(store: &SqliteStore, id: &NodeId) -> Result<SqlValue> {
    let node = store
        .get(id, false)?
        .ok_or_else(|| StoreError::NotFound(id.as_str().to_owned()))?;
    Ok(node.summary.map_or(SqlValue::Null, SqlValue::Text))
}

/// The text search behind a and b, in search order, read through the tie group of the
/// [`HITS`]th score (the reader orders a tie by local id, not by public id). It takes the
/// store's connection, so it runs before the graph snapshot that converts its row ids.
fn search(store: &SqliteStore) -> Result<Vec<TextHit>> {
    let mut limit = HITS;
    loop {
        let query = TextQuery {
            text: TERM,
            mode: MatchMode::Lexical,
            filter: SeedFilter {
                kinds: &[],
                tags: &[],
                workspace_id: None,
                code_ref: None,
            },
            limit,
            sufficient: limit,
            skip: 0,
        };
        let Searched::Hits { hits, .. } = store.search_text(&query)? else {
            return Err(StoreError::TextIndexUnavailable);
        };
        let past_tie = match (hits.get(HITS - 1), hits.last()) {
            (Some(cut), Some(last)) => last.score < cut.score,
            _ => true,
        };
        if hits.len() < limit || past_tie {
            return Ok(hits);
        }
        limit *= 2;
    }
}

/// The top [`HITS`] hits' public ids and scores, by score then public id.
fn public(g: &MainGraph<'_>, hits: &[TextHit]) -> Result<Vec<(NodeId, f64)>> {
    let mut scored = hits
        .iter()
        .map(|hit| {
            let local = u32::try_from(hit.rid)
                .map(LocalId)
                .map_err(|_| StoreError::NotFound(hit.rid.to_string()))?;
            let id = g
                .node_id(local)?
                .ok_or_else(|| StoreError::NotFound(hit.rid.to_string()))?;
            Ok((id, hit.score))
        })
        .collect::<Result<Vec<_>>>()?;
    scored.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
    scored.truncate(HITS);
    Ok(scored)
}

/// a by hand: text search, local-to-public conversion, then a row fetch per hit.
///
/// # Errors
/// The store's errors, or a hit or node that is not present.
pub fn direct_search_and_fetch(store: &SqliteStore, budget: &QueryBudget) -> Result<Vec<Row>> {
    let hits = search(store)?;
    let scored = with_main_graph(store, budget, |g| public(g, &hits))?;
    scored
        .into_iter()
        .map(|(id, score)| {
            Ok(vec![
                text(id.as_str()),
                summary(store, &id)?,
                SqlValue::Real(score),
            ])
        })
        .collect()
}

/// b by hand: the hits of a, one one-hop expansion per hit's `NodeId` over all of [`RELS`] in
/// search order, stopping at [`ROWS`] pairs, then a row fetch per target. Returns the rows and
/// whether an expansion reached its cap.
///
/// # Errors
/// The store's and the graph's errors, or a hit, node or relation that is not present.
pub fn direct_search_expand_fetch(
    store: &SqliteStore,
    budget: &QueryBudget,
) -> Result<(Vec<Row>, bool)> {
    let caps = Caps {
        depth: 1,
        rows: CAP,
    };
    let hits = search(store)?;
    let (pairs, capped) = with_main_graph(store, budget, |g| {
        let rels = RELS
            .iter()
            .map(|rel| {
                g.rel(rel)
                    .ok_or_else(|| StoreError::UnknownRel((*rel).into()))
            })
            .collect::<Result<Vec<_>>>()?;
        let only = RelSelection::only(rels);
        let mut pairs = Vec::new();
        let mut capped = false;
        'hits: for (id, _) in public(g, &hits)? {
            let src = g
                .local(&id)?
                .ok_or_else(|| StoreError::NotFound(id.as_str().to_owned()))?;
            let reached = expand(g.view(), &[src], &only, Direction::Out, caps, budget)
                .map_err(graph_error)?;
            capped |= reached.truncated;
            for &(dst, _) in &reached.nodes {
                let dst = g
                    .node_id(dst)?
                    .ok_or_else(|| StoreError::NotFound(dst.0.to_string()))?;
                pairs.push((id.clone(), dst));
                if pairs.len() == ROWS as usize {
                    break 'hits;
                }
            }
        }
        Ok((pairs, capped))
    })?;
    let rows = pairs
        .iter()
        .map(|(src, dst)| {
            Ok(vec![
                text(src.as_str()),
                text(dst.as_str()),
                summary(store, dst)?,
            ])
        })
        .collect::<Result<_>>()?;
    Ok((rows, capped))
}

/// c by hand: every node of `ids` outside [`OTHER`], its outgoing edges by traversal, counted
/// per relation, by descending count then relation.
///
/// # Errors
/// The store's errors, or a node of `ids` that is not present.
pub fn direct_counts_by_rel(store: &SqliteStore, ids: &[NodeId]) -> Result<Vec<Row>> {
    let mut counts = BTreeMap::<String, i64>::new();
    for id in ids {
        let node = store
            .get(id, false)?
            .ok_or_else(|| StoreError::NotFound(id.as_str().to_owned()))?;
        if node.kind == OTHER {
            continue;
        }
        let reached = store.traverse(&TraverseQuery {
            start_ids: vec![id.clone()],
            direction: TraverseDirection::Out,
            max_depth: 1,
            limit: 500,
            ..Default::default()
        })?;
        for e in reached.edges.iter().filter(|e| e.src == id.as_str()) {
            *counts.entry(e.rel.clone()).or_default() += 1;
        }
    }
    let mut ranked: Vec<_> = counts.into_iter().collect();
    ranked.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
    ranked.truncate(TOP);
    Ok(ranked
        .into_iter()
        .map(|(rel, n)| vec![text(rel), SqlValue::Integer(n)])
        .collect())
}
