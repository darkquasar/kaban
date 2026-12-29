//! `intro` and `blame` (spec 11 T19, GIT-02, GIT-05; QRY-09 row limits): the commits whose
//! hunks touch a symbol, earliest first, and for `blame` the document chunks that explain
//! each. The target resolves at a code view like every `code_*` tool's; its history is read
//! at `main` by the same reader, so both reads are one request.
//!
//! ```text
//!   HistoryRequest
//!     | gate the selector and `commit`; a limit above 1500 is refused naming `limit`
//!     v
//!   resolve_at(commit) ==> Resolved { SqliteCodeReader }
//!     | {path, line}: the innermost symbols whose enclosing range holds the line (GIT-04)
//!     | any other form: the selector (nothing matching: no rows; several: ambiguous_symbol)
//!     v
//!   reader.history(symbol, blame)  (queries/history.rs, at main)  ==> rows, each pair once
//!     v
//!   cut to the limit, `truncated` on any cut
//! ```

use kaban_codegraph::queries::history::HistoryRow as Read;
use kaban_codegraph::{CodeGraphReader, Limits, NodeRow, check_repo_relative_path};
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
    /// `Rejected` (a content string hits the denylist); `Invalid` for a limit above 1500
    /// (`QueryLimit` naming `limit`, before any lookup) or with a fixed `CodeError` class (an
    /// ambiguous or malformed selector, no code view, a read failure).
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
            let e = StoreError::QueryLimit {
                limit: "limit",
                value: u64::try_from(n).unwrap_or(u64::MAX),
            };
            return Err(ApiError::Invalid(format!("{e}: limit is 1 to {max}")));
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
        let mut rows: Vec<Read> = Vec::new();
        for symbol in &symbols {
            rows.extend(
                reader
                    .history(&symbol.id, chunks)
                    .map_err(CodeError::from)?,
            );
        }
        if symbols.len() > 1 {
            // the union over several innermost symbols: one order, every pair once
            rows.sort_by(|a, b| {
                (a.committed_at, &a.commit)
                    .cmp(&(b.committed_at, &b.commit))
                    .then_with(|| rank(a).cmp(&rank(b)))
            });
            rows.dedup_by(|a, b| {
                a.commit == b.commit
                    && a.chunk.as_ref().map(|c| &c.id) == b.chunk.as_ref().map(|c| &c.id)
            });
        }
        let limit = ranking::effective_limit(req.limit);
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
