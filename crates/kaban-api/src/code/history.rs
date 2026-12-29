//! `intro` and `blame` (spec 11 T19, GIT-02, GIT-05; QRY-09 row limits): the commits whose
//! hunks touch a symbol, earliest first, and for `blame` the document chunks that explain
//! each. The target resolves at a code view like every `code_*` tool's; its history is read
//! at `main` by the same reader, so both reads are one request.
//!
//! ```text
//!   HistoryRequest
//!     | a limit above 1500 is refused (`QueryLimit` naming `limit`); gate selector, `commit`
//!     v
//!   resolve_at(commit) ==> Resolved { SqliteCodeReader }
//!     | {path, line}: the innermost symbols whose enclosing range holds the line (GIT-04)
//!     | any other form: the selector (nothing matching: no rows; several: ambiguous_symbol)
//!     v
//!   reader.history(symbol, blame, limit + 1)  (queries/history.rs, at main)  ==> rows
//!     v
//!   union over the symbols: each (commit, chunk) once at its best rank, a chunkless row only
//!   for a commit no chunk explains; cut to the limit, `truncated` on any cut
//! ```

use std::collections::BTreeSet;

use kaban_codegraph::queries::history::HistoryRow as Read;
use kaban_codegraph::{CodeGraphReader, Limits, NodeRow, ReadError, check_repo_relative_path};
use kaban_core::StoreError;

use crate::api::KabanApi;
use crate::error::ApiError;

use super::{
    CodeError, HistoryChunk, HistoryRequest, HistoryResponse, HistoryRow, SymbolSelector, ranking,
    selector,
};

impl KabanApi {
    /// The commits whose hunks touch the target symbol, earliest first (first touch within
    /// the indexed history, not necessarily birth).
    ///
    /// # Errors
    /// As [`Self::blame`].
    #[allow(clippy::needless_pass_by_value)] // core-plan §6 interface: requests are taken by value
    pub fn intro(&self, req: HistoryRequest) -> Result<HistoryResponse, ApiError> {
        self.history("intro", &req, false)
    }

    /// [`Self::intro`]'s commits, each paired with the document chunks that mention the
    /// symbol and that a hunk of that commit or of a parent or child commit touched.
    ///
    /// # Errors
    /// `Rejected` (a content string hits the denylist); `Store` with the typed refusal: a
    /// limit above 1500 (`QueryLimit` naming `limit`, before any lookup) or the history read's
    /// own (`QueryLimit` for its budget, `QueryRefused` for a code view that changed under it);
    /// `Invalid` with a fixed `CodeError` class (an ambiguous or malformed selector, no code
    /// view, another read failure).
    #[allow(clippy::needless_pass_by_value)] // core-plan §6 interface: requests are taken by value
    pub fn blame(&self, req: HistoryRequest) -> Result<HistoryResponse, ApiError> {
        self.history("blame", &req, true)
    }

    fn history(
        &self,
        tool: &'static str,
        req: &HistoryRequest,
        chunks: bool,
    ) -> Result<HistoryResponse, ApiError> {
        // QRY-09: a limit above the ceiling is refused naming it, before any lookup
        let max = Limits::DEFAULT.max;
        if let Some(n) = req.limit.filter(|&n| n > max) {
            return Err(ApiError::Store(StoreError::QueryLimit {
                limit: "limit",
                value: u64::try_from(n).unwrap_or(u64::MAX),
            }));
        }
        let mut red = Vec::new();
        let target = self.gate_selector(tool, &req.target, &mut red)?;
        let commit = self.gate_opt(tool, "commit", req.commit.as_deref(), &mut red)?;
        let resolved = self.resolve_at(commit.as_deref())?;
        let reader = resolved.reader.as_ref();
        let (symbols, target_note) = match enclosing_target(&target) {
            Some((path, line)) => (enclosing(reader, path, line)?, None),
            None => match selector::resolve(&target, reader) {
                Ok(found) => (vec![self.select_one(tool, found.selection)?], found.note),
                // code the indexing host cannot see has no symbol, so no history (GIT-02)
                Err(CodeError::UnknownSymbol { .. }) => (Vec::new(), None),
                Err(e) => return Err(self.code_error(tool, e)),
            },
        };
        let limit = ranking::effective_limit(req.limit);
        // each symbol's first `limit + 1` rows hold the union's first `limit + 1`: a row the
        // union drops (a pair again, a chunkless row) gives way to one it keeps
        let mut reads = Vec::new();
        for symbol in &symbols {
            let symbol_rows = reader.history(&symbol.id, chunks, limit + 1);
            reads.push(symbol_rows.map_err(|e| match e {
                ReadError::Store(
                    e @ (StoreError::QueryLimit { .. } | StoreError::QueryRefused { .. }),
                ) => ApiError::Store(e),
                e => ApiError::from(CodeError::from(e)),
            })?);
        }
        let mut rows = union(reads);
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        let results: Vec<HistoryRow> = rows
            .into_iter()
            .map(|r| HistoryRow {
                commit: r.commit,
                committed_at: r.committed_at,
                subject: r.subject,
                chunk: r.chunk.map(|c| HistoryChunk {
                    id: c.id,
                    distance: c.distance,
                    score: c.score,
                }),
            })
            .collect();
        Ok(HistoryResponse {
            snapshot: self.snapshot_wire(&resolved.r#ref),
            target_note,
            symbols: symbols.into_iter().map(|s| s.r#ref).collect(),
            count: results.len(),
            results,
            truncated,
        })
    }
}

/// The rows of each symbol's read as one answer: a single read as it is; the union over several
/// innermost symbols in one order, each `(commit, chunk)` once at its best rank, and a row
/// without a chunk only for a commit no symbol's chunk explains.
fn union(mut reads: Vec<Vec<Read>>) -> Vec<Read> {
    if reads.len() <= 1 {
        return reads.pop().unwrap_or_default();
    }
    let mut rows: Vec<Read> = reads.into_iter().flatten().collect();
    rows.sort_by(|a, b| {
        (a.committed_at, &a.commit)
            .cmp(&(b.committed_at, &b.commit))
            .then_with(|| rank(a).cmp(&rank(b)))
    });
    // the sort put each pair's best rank first
    let mut seen = BTreeSet::new();
    rows.retain(|r| seen.insert((r.commit.clone(), r.chunk.as_ref().map(|c| c.id.clone()))));
    let explained: BTreeSet<String> = rows
        .iter()
        .filter(|r| r.chunk.is_some())
        .map(|r| r.commit.clone())
        .collect();
    rows.retain(|r| r.chunk.is_some() || !explained.contains(&r.commit));
    rows
}

/// A chunk row's place among its commit's: no chunk, then distance, score descending, id.
fn rank(row: &Read) -> (u8, std::cmp::Reverse<i64>, &str) {
    row.chunk
        .as_ref()
        .map_or((0, std::cmp::Reverse(0), ""), |c| {
            // scores are stored to four decimals, so this order is exact
            #[allow(clippy::cast_possible_truncation)]
            let score = c.score.map_or(i64::MIN, |s| (s * 10_000.0).round() as i64);
            (c.distance, std::cmp::Reverse(score), c.id.as_str())
        })
}

/// The `{path, line}` form: history reads it by enclosing range (GIT-04), not as the symbol
/// defined at that line.
fn enclosing_target(sel: &SymbolSelector) -> Option<(&str, u32)> {
    match (sel, sel.path.as_deref(), sel.line) {
        (
            SymbolSelector {
                symbol: None,
                r#ref: None,
                label: None,
                name: None,
                ..
            },
            Some(path),
            Some(line),
        ) => Some((path, line)),
        _ => None,
    }
}

/// The innermost symbols of `path` whose enclosing range holds `line` (none: an unknown file
/// or a line outside every symbol).
fn enclosing(
    reader: &dyn CodeGraphReader,
    path: &str,
    line: u32,
) -> Result<Vec<NodeRow>, CodeError> {
    check_repo_relative_path(path).map_err(|_| CodeError::SelectorInvalid)?;
    let Some(file) = reader.node(&format!("file:{path}"))? else {
        return Ok(Vec::new());
    };
    Ok(reader.nodes_in_enclosing_ranges(&file.id, &[(line, line)])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaban_codegraph::queries::history::ChunkLink;

    fn row(commit: &str, chunk: Option<(&str, f64)>) -> Read {
        Read {
            commit: commit.to_owned(),
            committed_at: 1,
            subject: String::new(),
            chunk: chunk.map(|(id, score)| ChunkLink {
                id: id.to_owned(),
                distance: 1,
                score: Some(score),
            }),
        }
    }

    /// Two symbols name the same commit and chunk with different scores, a third chunk ranking
    /// between them; one symbol has no explainer for a commit the other explains (review M4).
    #[test]
    fn the_union_keeps_each_pair_once_at_its_best_rank_and_no_false_null() {
        let first = vec![row("c", Some(("k", 0.6))), row("c", Some(("m", 0.5)))];
        let second = vec![row("c", None), row("c", Some(("k", 0.3)))];
        let rows = union(vec![first, second]);
        let pairs: Vec<_> = rows
            .iter()
            .map(|r| r.chunk.as_ref().map(|c| (c.id.as_str(), c.score)))
            .collect();
        assert_eq!(pairs, [Some(("k", Some(0.6))), Some(("m", Some(0.5)))]);
    }

    /// A commit no symbol's chunk explains stays one row without a chunk.
    #[test]
    fn the_union_keeps_one_null_row_for_an_unexplained_commit() {
        let rows = union(vec![vec![row("c", None)], vec![row("c", None)]]);
        assert_eq!(rows, [row("c", None)]);
    }

    use kaban_codegraph::reader::{NeighbourGraph, ReferenceGroup, TestLink, TestsTarget};
    use kaban_codegraph::{Depth, EdgeType, Meta, RowId};

    /// A reader whose code view changes under every read (the paging check's refusal).
    struct Changing;

    fn changed<T>() -> Result<T, ReadError> {
        Err(ReadError::Store(StoreError::QueryRefused {
            construct: "generation".to_owned(),
            reason: "the code view changed while it was read".to_owned(),
        }))
    }

    impl CodeGraphReader for Changing {
        fn meta(&self) -> Result<Meta, ReadError> {
            changed()
        }
        fn node(&self, _: &str) -> Result<Option<NodeRow>, ReadError> {
            changed()
        }
        fn node_by_id(&self, _: &RowId) -> Result<Option<NodeRow>, ReadError> {
            changed()
        }
        fn symbol_unique(&self, _: &str) -> Result<Option<NodeRow>, ReadError> {
            changed()
        }
        fn nodes_in_file(&self, _: &str) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn by_label_name(&self, _: &str, _: &str) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn by_name(&self, _: &str) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn by_path_line(&self, _: &str, _: u32) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn nodes_in_enclosing_ranges(
            &self,
            _: &RowId,
            _: &[(u32, u32)],
        ) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn implementers(&self, _: &RowId, _: bool) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn members(&self, _: &RowId, _: &[&str]) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn file_members(&self, _: &RowId, _: &[&str]) -> Result<Vec<NodeRow>, ReadError> {
            changed()
        }
        fn references(&self, _: &RowId, _: bool) -> Result<Vec<ReferenceGroup>, ReadError> {
            changed()
        }
        fn tests_for(&self, _: &TestsTarget) -> Result<Vec<TestLink>, ReadError> {
            changed()
        }
        fn tests_via(&self, _: &RowId, _: usize) -> Result<Vec<TestLink>, ReadError> {
            changed()
        }
        fn tests_textual(&self, _: &[&str]) -> Result<Vec<TestLink>, ReadError> {
            changed()
        }
        fn neighbours_with(
            &self,
            _: &RowId,
            _: Depth,
            _: &[EdgeType],
            _: bool,
        ) -> Result<NeighbourGraph, ReadError> {
            changed()
        }
    }

    fn refused_by_generation(e: CodeError) -> bool {
        matches!(
            ApiError::from(e),
            ApiError::Store(StoreError::QueryRefused { construct, .. }) if construct == "generation"
        )
    }

    /// A code view that changes while the target resolves is the typed `generation` refusal,
    /// as when it changes during the history read, never the generic `store` read class.
    #[test]
    fn a_view_change_during_target_resolution_keeps_the_generation_refusal() {
        let by_name = SymbolSelector {
            label: Some("Function".to_owned()),
            name: Some("open".to_owned()),
            ..SymbolSelector::default()
        };
        let selected = selector::resolve(&by_name, &Changing).map(|_| ());
        assert!(
            matches!(&selected, Err(e) if refused_by_generation(e.clone())),
            "{selected:?}"
        );

        let enclosed = enclosing(&Changing, "a.go", 3);
        assert!(
            matches!(&enclosed, Err(e) if refused_by_generation(e.clone())),
            "{enclosed:?}"
        );
    }
}
