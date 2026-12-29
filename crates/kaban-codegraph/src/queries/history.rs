//! The `intro` and `blame` statements (spec 11 T19, GIT-02, GIT-05): the commits whose hunks
//! touch a symbol, read at `main` (the git rows are ordinary rows, Symbol rows cross-commit)
//! by the reader that resolved the symbol at its code view, so both reads are one request.
//!
//! ```text
//!   symbol <-TOUCHES- Hunk -IN_COMMIT-> Commit                       intro: earliest first
//!   symbol <-MENTIONS- Chunk <-TOUCHES- Hunk -IN_COMMIT-> Commit'    blame: paired with each
//!     Commit' = Commit (distance 0) or a PARENT neighbour of it (distance 1)
//! ```
//!
//! Commits come by `(committed_at, sha)`; a blame commit's chunks by `(distance, score desc,
//! chunk id)`, each pair once; a touched commit with no explaining chunk is one row without
//! a chunk. `?1` is the page offset, `?2` the symbol's row id, `?3` the rows the request
//! takes in all (more than `?1`): a page fetches only the rows still needed.

use std::sync::atomic::Ordering;

use kaban_core::{SqlValue, StoreError, ViewName};

use super::{PAGE_ROWS, SqliteCodeReader, cell_bytes, int, row_id, text, text_arg};
use crate::error::ReadError;
use crate::reader::RowId;

/// The commits whose hunks touch the symbol `?2`, each once, earliest first.
pub const INTRO: &str = "SELECT c.sha, c.committed_at, \
     (SELECT b.body FROM body(c.id) AS b) AS subject, NULL, NULL, NULL \
     FROM \"git:Commit\" AS c WHERE c.id IN (SELECT ic.dst FROM \"git:TOUCHES\" AS t \
     JOIN \"git:IN_COMMIT\" AS ic ON ic.src = t.src WHERE t.dst = ?2) \
     ORDER BY c.committed_at, c.sha LIMIT ?3 - ?1 OFFSET ?1";

/// [`INTRO`]'s commits, each paired with the chunks that mention the symbol `?2` and that a
/// hunk of the same commit (distance 0) or of a parent or child commit (distance 1) touched;
/// a pair keeps its nearest distance and best score.
pub const BLAME: &str = "WITH touched AS (SELECT DISTINCT ic.dst AS commit_id \
     FROM \"git:TOUCHES\" AS t JOIN \"git:IN_COMMIT\" AS ic ON ic.src = t.src WHERE t.dst = ?2), \
     explained AS (SELECT m.src AS chunk, ic.dst AS commit_id, m.score AS score FROM edges AS m \
     JOIN \"git:TOUCHES\" AS t ON t.dst = m.src JOIN \"git:IN_COMMIT\" AS ic ON ic.src = t.src \
     WHERE m.dst = ?2 AND m.rel = 'MENTIONS'), \
     paired AS (SELECT tc.commit_id AS commit_id, e.chunk AS chunk, \
     min(CASE WHEN e.commit_id = tc.commit_id THEN 0 ELSE 1 END) AS distance, \
     max(e.score) AS score FROM touched AS tc JOIN explained AS e \
     ON e.commit_id = tc.commit_id OR EXISTS (SELECT 1 FROM \"git:PARENT\" AS p \
     WHERE (p.src = tc.commit_id AND p.dst = e.commit_id) \
     OR (p.src = e.commit_id AND p.dst = tc.commit_id)) \
     GROUP BY tc.commit_id, e.chunk) \
     SELECT c.sha, c.committed_at, (SELECT b.body FROM body(c.id) AS b) AS subject, \
     pr.chunk, pr.distance, pr.score FROM touched AS tc \
     JOIN \"git:Commit\" AS c ON c.id = tc.commit_id \
     LEFT JOIN paired AS pr ON pr.commit_id = tc.commit_id \
     ORDER BY c.committed_at, c.sha, pr.distance, pr.score DESC, pr.chunk \
     LIMIT ?3 - ?1 OFFSET ?1";

/// The symbols after the row id `?1`, one page of them in id order, each with its name as the
/// view recorded it (a row holds only the latest import's) when the view defines it in a file
/// (present, not external) under a name that can be identifier-like, else a null name: the
/// ids are paged before the join, so a page evaluates `code_node` for its own rows only and
/// holds one row per id. The name prefilter is a superset of the producer's exact test (4 or
/// more bytes, and an `_`, an ASCII capital or a non-ASCII character), which the caller still
/// applies. The `LIMIT` is [`PAGE_ROWS`].
pub const SYMBOL_NAMES: &str = "SELECT s.id, CASE WHEN c.present = 1 AND c.file IS NOT NULL \
     AND length(CAST(c.name AS BLOB)) >= 4 AND (c.name LIKE '%\\_%' ESCAPE '\\' \
     OR c.name <> lower(c.name) OR length(CAST(c.name AS BLOB)) > length(c.name)) \
     THEN c.name END \
     FROM (SELECT id FROM \"code:Symbol\" WHERE id > ?1 ORDER BY id LIMIT 1500) AS s \
     JOIN code_node(s.id) AS c ORDER BY s.id";

/// The reads `kaban bench git` records after a range (S5's store table and GIT-04), at `main`,
/// their one SQL copy beside the history statements: rows by label, edges by relation, every
/// hunk with its commit and path, every `TOUCHES` edge and the distinct `MENTIONS` targets.
pub mod bench {
    /// `(label, count)` for every node label.
    pub const NODE_COUNTS: &str = "SELECT label, count(*) FROM nodes GROUP BY label";
    /// `(rel, count)` for every edge relation.
    pub const EDGE_COUNTS: &str = "SELECT rel, count(*) FROM edges GROUP BY rel";
    /// `(commit sha, hunk id, path)` for every hunk.
    pub const HUNKS: &str = "SELECT c.sha, h.id, h.path FROM \"git:Hunk\" AS h \
        JOIN \"git:IN_COMMIT\" AS ic ON ic.src = h.id \
        JOIN \"git:Commit\" AS c ON c.id = ic.dst";
    /// `(hunk id, touched id)` for every `TOUCHES` edge.
    pub const TOUCHES: &str = "SELECT src, dst FROM \"git:TOUCHES\"";
    /// Every node a chunk `MENTIONS`, once.
    pub const MENTIONED: &str = "SELECT DISTINCT dst FROM edges WHERE rel = 'MENTIONS'";
}

/// One commit touching a symbol, with the chunk a `blame` pairs it with.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    /// The commit, 40 lowercase hex.
    pub commit: String,
    /// The committer time, seconds since the epoch.
    pub committed_at: i64,
    /// The gated subject (empty when the policy dropped it).
    pub subject: String,
    /// The explaining chunk (`blame` only; `None` when no chunk explains the commit).
    pub chunk: Option<ChunkLink>,
}

/// A chunk that mentions the symbol, touched by the commit or a neighbour of it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkLink {
    /// The chunk's row id.
    pub id: String,
    /// 0: a hunk of the same commit touched it; 1: a hunk of a parent or child commit.
    pub distance: u8,
    /// The `MENTIONS` score.
    pub score: Option<f64>,
}

impl SqliteCodeReader {
    /// The commits whose hunks touch `symbol`, earliest first, each paired with its explaining
    /// chunks when `chunks` (`blame`), read at `main` under this request: the first `max_rows`
    /// rows of the ordered set (no further page is read), every pair once.
    ///
    /// # Errors
    /// [`ReadError::Store`] for a store refusal (the request's own budget or a changed head
    /// among them); [`ReadError::Malformed`] for a row outside the statement's shape.
    pub fn history(
        &self,
        symbol: &RowId,
        chunks: bool,
        max_rows: usize,
    ) -> Result<Vec<HistoryRow>, ReadError> {
        let sql = if chunks { BLAME } else { INTRO };
        let rows = i64::try_from(max_rows).unwrap_or(i64::MAX);
        let args = [text_arg(symbol.as_str()), SqlValue::Integer(rows)];
        let (mut rows, _) = self.page_at(&ViewName::Main, sql, &args, max_rows, row)?;
        rows.truncate(max_rows);
        Ok(rows)
    }
}

impl SqliteCodeReader {
    /// The `(name, id)` of every symbol the view defines in a file whose name at the view
    /// passes [`SYMBOL_NAMES`]' prefilter, in id order: the names a history document's mentions
    /// match (spec 11 T19), read once per view in pages of
    /// [`PAGE_ROWS`] ids under this request, which refuses a read the view changed under.
    ///
    /// # Errors
    /// As [`Self::history`].
    pub fn symbol_names(&self) -> Result<Vec<(String, RowId)>, ReadError> {
        let mut names = Vec::new();
        let mut after = String::new();
        loop {
            let page = self.run(SYMBOL_NAMES, vec![text_arg(&after)])?;
            let bytes: usize = page.rows.iter().flatten().map(cell_bytes).sum();
            self.retained
                .fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
            for cells in &page.rows {
                let [id, name] = cells.as_slice() else {
                    return Err(ReadError::Malformed { column: "row" });
                };
                after = text(id).ok_or(ReadError::Malformed { column: "id" })?;
                if let Some(name) = text(name) {
                    names.push((name, row_id(id, "id")?));
                }
            }
            if page.rows.len() < PAGE_ROWS as usize {
                break;
            }
        }
        if self.store.changes_head().map_err(ReadError::Store)? != self.head
            || self.current_generation()? != self.generation
        {
            return Err(ReadError::Store(StoreError::QueryRefused {
                construct: "generation".to_owned(),
                reason: "the code view changed while it was read".to_owned(),
            }));
        }
        Ok(names)
    }
}

/// One row of [`INTRO`] or [`BLAME`].
fn row(cells: &[SqlValue]) -> Result<HistoryRow, ReadError> {
    let [sha, at, subject, chunk, distance, score] = cells else {
        return Err(ReadError::Malformed { column: "row" });
    };
    let chunk = match text(chunk) {
        None => None,
        Some(id) => Some(ChunkLink {
            id,
            distance: int(distance)
                .and_then(|d| u8::try_from(d).ok())
                .ok_or(ReadError::Malformed { column: "distance" })?,
            score: match score {
                SqlValue::Real(s) => Some(*s),
                SqlValue::Integer(s) => i32::try_from(*s).ok().map(f64::from),
                _ => None,
            },
        }),
    };
    Ok(HistoryRow {
        commit: text(sha).ok_or(ReadError::Malformed { column: "sha" })?,
        committed_at: int(at).ok_or(ReadError::Malformed {
            column: "committed_at",
        })?,
        subject: text(subject).unwrap_or_default(),
        chunk,
    })
}
