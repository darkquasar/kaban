//! The one code-graph reader (spec 11 T17, DEL-06, DEL-08): [`SqliteCodeReader`] runs the named
//! statements of this module at one `code@<sha>` view through the store's `query`, so a code
//! tool's rows are what `query` returns for the same statement at that view (PC-3).
//!
//! ```text
//!   SqliteCodeReader::at(store, code@<sha>)  ==> META (the view is live, its schema is read)
//!   reader.node(..) / by_name(..) / ..       ==> nodes::* pages of PAGE_ROWS, complete sets
//! ```
//!
//! A list is the complete candidate set (RV-7): a statement cut by the row ceiling is paged
//! with its offset until a page is not cut. One reader is one request (M5): its pages share
//! one deadline and one memory allowance (the rows already read are charged against it), and
//! it reads one state of the database or is refused (`generation`): the store's change head
//! (`changes_head`, which a child import's row upserts advance though the view's extents stay)
//! is pinned before the reader opens and compared after every read but the request's first
//! single-page one, and a read of more than one page also compares the view's generation
//! (`code_meta().generation`, which a purge or fold of the view changes).

/// Project the rows whose ids `$source` selects (one column, `id`), present at the view, in
/// `(path, ref, id, $extra..)` order (total, so pages never overlap or skip a tie) from the
/// page offset `?1`; `$filter` narrows the projected rows further (`c` is the node's
/// `code_node` row, `src.s_label` its symbol label, `TRUE` for none); `$extra`, when given,
/// appends columns of the source after the projection (`, src.<column>, ..`).
///
/// Each label fact is a scalar lookup by id ([`label_fact!`]): a label view is a join, and
/// SQLite cannot flatten a join on the right of a LEFT JOIN, so it would materialize every
/// row of the label once per statement.
macro_rules! node_rows {
    ($source:literal, $filter:literal) => {
        node_rows!($source, $filter, "")
    };
    ($source:literal, $filter:literal, $extra:literal) => {
        concat!(
            "SELECT src.id, ",
            "CASE WHEN src.s_id IS NOT NULL THEN 'symbol' WHEN src.l_id IS NOT NULL THEN 'local' ",
            "ELSE 'file' END AS kind, ",
            "coalesce(src.s_key, src.l_key, ",
            label_fact!("CodeFile", "key", "coalesce(c.file, src.id)"),
            ") AS key, ",
            "CASE WHEN src.s_id IS NOT NULL THEN src.s_label ",
            "WHEN src.l_id IS NOT NULL THEN src.l_label ELSE 'File' END AS label, ",
            "coalesce(src.s_name, src.l_name, ",
            label_fact!("CodeFile", "name", "coalesce(c.file, src.id)"),
            ") AS name, src.s_signature AS signature, src.s_doc AS doc, ",
            "CASE WHEN src.s_id IS NOT NULL AND c.file IS NULL THEN 1 ELSE 0 END AS external, ",
            label_fact!("CodeFile", "id", "coalesce(c.file, src.id)"),
            " AS file_id, ",
            label_fact!("CodeFile", "path", "coalesce(c.file, src.id)"),
            " AS path, ",
            "c.def_start_line, c.def_start_col, c.def_end_line, c.def_end_col, ",
            "c.enc_start_line, c.enc_start_col, c.enc_end_line, c.enc_end_col, ",
            "c.raw, fc.language, c.is_test, sn.snippet, ",
            "CASE WHEN src.s_id IS NOT NULL THEN 'scip:' || c.raw ",
            "WHEN src.l_id IS NOT NULL THEN 'local:' || ",
            label_fact!("CodeFile", "path", "coalesce(c.file, src.id)"),
            " || ':' || c.raw ",
            "ELSE 'file:' || ",
            label_fact!("CodeFile", "path", "coalesce(c.file, src.id)"),
            " END AS ref",
            $extra,
            " FROM (SELECT src.*, ",
            label_fact!("Symbol", "id", "src.id"),
            " AS s_id, ",
            label_fact!("Symbol", "key", "src.id"),
            " AS s_key, ",
            label_fact!("Symbol", "label", "src.id"),
            " AS s_label, ",
            label_fact!("Symbol", "name", "src.id"),
            " AS s_name, ",
            label_fact!("Symbol", "signature", "src.id"),
            " AS s_signature, ",
            label_fact!("Symbol", "doc", "src.id"),
            " AS s_doc, ",
            label_fact!("CodeLocal", "id", "src.id"),
            " AS l_id, ",
            label_fact!("CodeLocal", "key", "src.id"),
            " AS l_key, ",
            label_fact!("CodeLocal", "label", "src.id"),
            " AS l_label, ",
            label_fact!("CodeLocal", "name", "src.id"),
            " AS l_name FROM (",
            $source,
            ") AS src) AS src ",
            "JOIN code_node(src.id) AS c ",
            "LEFT JOIN code_node(coalesce(c.file, src.id)) AS fc ",
            "LEFT JOIN code_snippet(src.id) AS sn ",
            "WHERE c.present = 1 AND (",
            $filter,
            ") ORDER BY path, ref, src.id",
            $extra,
            " LIMIT -1 OFFSET ?1"
        )
    };
}

/// The `$column` of the row of the code label view `code:$label` whose id is `$id`, as a
/// scalar subquery (`NULL` when the row is not of that label).
macro_rules! label_fact {
    ($label:literal, $column:literal, $id:literal) => {
        concat!(
            "(SELECT ",
            $column,
            " FROM \"code:",
            $label,
            "\" WHERE id = ",
            $id,
            ")"
        )
    };
}

pub mod edges;
pub mod history;
pub mod neighbours;
pub mod nodes;
pub mod references;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use kaban_core::query_budget::{BudgetExceeded, Limit};
use kaban_core::{GraphStore, QueryLimits, RowSet, SqlValue, Statement, StoreError, ViewName};

use crate::error::ReadError;
use crate::limits::Depth;
use crate::reader::{
    CodeGraphReader, How, IsolationTier, MatchedBy, Meta, NeighbourGraph, NodeRow, ReferenceGroup,
    RowId, SnapshotRef, TestLink, TestsTarget,
};
use crate::r#ref::{Ref, parse_ref};
use crate::{EdgeType, NodeKind, Range};

/// The rows one statement page holds: `query`'s ceiling (owner 2026-11-17).
const PAGE_ROWS: u32 = 1500;

/// The time one request (one reader) has for all its statements: five of the store's default
/// statement times, so a hub read in several pages fits while the whole request stays bounded.
const REQUEST_TIME: Duration = Duration::from_secs(10);

/// The code-layer meta schema this reader reads (`kaban-index` writes `schema_version` 1); a
/// view without the key is read as this one.
pub const SCHEMA_VERSION: u32 = 1;

/// The reader over one code view of a project database.
pub struct SqliteCodeReader {
    store: Arc<dyn GraphStore>,
    view: ViewName,
    meta: Meta,
    /// The meta's schema major version, validated once at [`SqliteCodeReader::at`].
    schema_version: u32,
    /// The meta's isolation tier, validated once at [`SqliteCodeReader::at`].
    isolation_tier: IsolationTier,
    /// The request's deadline: [`REQUEST_TIME`] from [`SqliteCodeReader::at`].
    deadline: Instant,
    /// The bytes of the rows this request has read, charged against its memory allowance.
    retained: AtomicU64,
    /// The view's generation when the reader opened it: every page of the request reads it.
    generation: Option<i64>,
    /// The store's change head before the reader opened: every read of the request reads it.
    head: u64,
    /// The reads this request has finished.
    reads: AtomicUsize,
}

impl std::fmt::Debug for SqliteCodeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteCodeReader")
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

impl SqliteCodeReader {
    /// The reader at `view`, its meta read once.
    ///
    /// # Errors
    /// [`ReadError::Unavailable`] when the view is not live; [`ReadError::TooNew`] when its
    /// meta names a newer schema; [`ReadError::Malformed`] for a schema version that is not
    /// dot-separated digits (`schema_version`) or an isolation tier outside its closed set
    /// (`isolation`); [`ReadError::Store`] otherwise (an older fact format among them).
    pub fn at(store: Arc<dyn GraphStore>, view: ViewName) -> Result<Self, ReadError> {
        let head = store.changes_head().map_err(ReadError::Store)?;
        let mut reader = Self {
            store,
            view,
            meta: Meta::new(),
            schema_version: SCHEMA_VERSION,
            isolation_tier: IsolationTier::None,
            deadline: Instant::now() + REQUEST_TIME,
            retained: AtomicU64::new(0),
            generation: None,
            head,
            reads: AtomicUsize::new(0),
        };
        let rows = reader.run(nodes::META, Vec::new())?;
        if let Some(SqlValue::Text(json)) = rows.rows.first().and_then(|row| row.first()) {
            reader.meta = parse_meta(json)?;
        }
        if let Some(version) = reader.meta.get("schema_version") {
            reader.schema_version = schema_major(version)?;
        }
        reader.isolation_tier = match reader.meta.get("isolation").map(String::as_str) {
            None | Some("none") => IsolationTier::None,
            Some("namespaces") => IsolationTier::Namespaces,
            Some("container") => IsolationTier::Container,
            Some(_) => {
                return Err(ReadError::Malformed {
                    column: "isolation",
                });
            }
        };
        if reader.schema_version > SCHEMA_VERSION {
            return Err(ReadError::TooNew);
        }
        reader.generation = reader.current_generation()?;
        Ok(reader)
    }

    /// Whether `store` holds any code row at all (one statement at `main`).
    ///
    /// # Errors
    /// [`ReadError::Store`].
    pub fn any_code(store: &dyn GraphStore) -> Result<bool, ReadError> {
        let limits = QueryLimits {
            rows: 1,
            ..QueryLimits::default()
        };
        let rows = query(store, nodes::ANY_CODE, Vec::new(), ViewName::Main, limits)?;
        Ok(!rows.rows.is_empty())
    }

    /// The view's identity for a response: its commit, `exact` as the caller says, and the
    /// validated meta fields (an absent isolation reads as `none`).
    #[must_use]
    pub fn snapshot_ref(&self, exact: bool) -> SnapshotRef {
        let commit = match &self.view {
            ViewName::Code(sha) => sha.to_string(),
            other => other.to_string(),
        };
        SnapshotRef {
            commit,
            exact,
            isolation_tier: self.isolation_tier,
            schema_version: self.schema_version,
            policy_version: self.meta.get("policy_version").cloned().unwrap_or_default(),
        }
    }

    /// One statement at the view, at most [`PAGE_ROWS`] rows, under what is left of the
    /// request's deadline and memory allowance (none left: the store's own budget refusal).
    fn run(&self, sql: &str, params: Vec<SqlValue>) -> Result<RowSet, ReadError> {
        self.run_at(&self.view, sql, params)
    }

    /// [`Self::run`] at `view` (`main` for the history statements): the same request.
    fn run_at(
        &self,
        view: &ViewName,
        sql: &str,
        params: Vec<SqlValue>,
    ) -> Result<RowSet, ReadError> {
        let limits = QueryLimits {
            rows: PAGE_ROWS,
            time: self.deadline.saturating_duration_since(Instant::now()),
            memory_bytes: QueryLimits::default()
                .memory_bytes
                .saturating_sub(self.retained.load(Ordering::Relaxed)),
            ..QueryLimits::default()
        };
        query(self.store.as_ref(), sql, params, view.clone(), limits)
    }

    /// Whether the request's deadline is still ahead, for Rust-side work after its statements:
    /// past it, the store's own time refusal.
    fn within_deadline(&self) -> Result<(), ReadError> {
        let now = Instant::now();
        if now < self.deadline {
            return Ok(());
        }
        let elapsed = REQUEST_TIME + now.saturating_duration_since(self.deadline);
        Err(ReadError::Store(StoreError::BudgetExceeded(
            BudgetExceeded {
                limit: Limit::Time,
                value: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            },
        )))
    }

    /// The view's generation now (`None` for a view without meta).
    fn current_generation(&self) -> Result<Option<i64>, ReadError> {
        let rows = self.run(GENERATION, Vec::new())?;
        Ok(rows.rows.first().and_then(|row| row.first()).and_then(int))
    }

    /// Every row of a statement with `args` from `?2`, paged by its `?1` offset, each read by
    /// `read` and charged to the request; the flag says a bound inside the statement (an
    /// `expand` cap) cut it, a cut the paging cannot recover. After the last page of a read of
    /// more than one, or of any read but the request's first, the store's change head (and for
    /// more than one page the view's generation) is compared with the one the reader opened:
    /// the request read one state (neither ever comes back), or the read is refused.
    fn page<T>(
        &self,
        sql: &str,
        args: &[SqlValue],
        read: impl Fn(&[SqlValue]) -> Result<T, ReadError>,
    ) -> Result<(Vec<T>, bool), ReadError> {
        self.page_at(&self.view, sql, args, usize::MAX, read)
    }

    /// [`Self::page`] at `view`, no further page read once `max_rows` rows are in: the pages
    /// are charged and checked as the request's own.
    fn page_at<T>(
        &self,
        view: &ViewName,
        sql: &str,
        args: &[SqlValue],
        max_rows: usize,
        read: impl Fn(&[SqlValue]) -> Result<T, ReadError>,
    ) -> Result<(Vec<T>, bool), ReadError> {
        let mut out = Vec::new();
        let mut pages = 0_usize;
        loop {
            pages += 1;
            let offset = i64::try_from(out.len()).unwrap_or(i64::MAX);
            let mut params = vec![SqlValue::Integer(offset)];
            params.extend_from_slice(args);
            let page = self.run_at(view, sql, params)?;
            let bytes: usize = page.rows.iter().flatten().map(cell_bytes).sum();
            self.retained
                .fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
            for row in &page.rows {
                out.push(read(row)?);
            }
            let last =
                !page.truncated || page.rows.len() < PAGE_ROWS as usize || out.len() >= max_rows;
            if !last {
                #[cfg(any(test, feature = "instrumented"))]
                testing::page_read();
            }
            if last {
                let composed = self.reads.fetch_add(1, Ordering::Relaxed) > 0;
                let head_moved = (pages > 1 || composed)
                    && self.store.changes_head().map_err(ReadError::Store)? != self.head;
                if head_moved || (pages > 1 && self.current_generation()? != self.generation) {
                    return Err(ReadError::Store(StoreError::QueryRefused {
                        construct: "generation".to_owned(),
                        reason: "the code view changed while it was read".to_owned(),
                    }));
                }
                return Ok((out, page.truncated));
            }
        }
    }

    /// Every row of a `node_rows!` statement with `args` from `?2`.
    ///
    /// # Errors
    /// [`ReadError::OutOfRange`] (`rows`) when a bound inside the statement cut it: a one-step
    /// walk reaching more than 1500 nodes is refused, never answered in part (RV-7).
    fn rows(&self, sql: &str, args: &[SqlValue]) -> Result<Vec<NodeRow>, ReadError> {
        match self.page(sql, args, node_row)? {
            (_, true) => Err(ReadError::OutOfRange { argument: "rows" }),
            (rows, false) => Ok(rows),
        }
    }

    fn one(&self, sql: &str, args: &[SqlValue]) -> Result<Option<NodeRow>, ReadError> {
        Ok(self.rows(sql, args)?.into_iter().next())
    }
}

/// Test-only interleaving of a write between the pages of a read: the hook runs on this
/// thread after each page that is not a read's last, until its guard drops.
#[cfg(any(test, feature = "instrumented"))]
pub mod testing {
    use std::cell::RefCell;

    thread_local! {
        static BETWEEN_PAGES: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    /// Runs the hook between pages on the current thread until dropped.
    #[derive(Debug)]
    pub struct Hook(());

    /// Run `f` after every page of a read on this thread that is not its last.
    #[must_use]
    pub fn between_pages(f: impl FnMut() + 'static) -> Hook {
        BETWEEN_PAGES.with(|h| *h.borrow_mut() = Some(Box::new(f)));
        Hook(())
    }

    impl Drop for Hook {
        fn drop(&mut self) {
            BETWEEN_PAGES.with(|h| *h.borrow_mut() = None);
        }
    }

    pub(super) fn page_read() {
        BETWEEN_PAGES.with(|h| {
            if let Some(f) = h.borrow_mut().as_mut() {
                f();
            }
        });
    }
}

/// The view's generation (`code_meta`'s second column).
const GENERATION: &str = "SELECT generation FROM code_meta()";

/// What a read cell holds in memory: the value and its text or bytes.
fn cell_bytes(cell: &SqlValue) -> usize {
    size_of::<SqlValue>()
        + match cell {
            SqlValue::Text(s) => s.len(),
            SqlValue::Blob(b) => b.len(),
            _ => 0,
        }
}

/// `statement` at `view` under `limits`; a view that is not live is [`ReadError::Unavailable`].
fn query(
    store: &dyn GraphStore,
    sql: &str,
    params: Vec<SqlValue>,
    view: ViewName,
    limits: QueryLimits,
) -> Result<RowSet, ReadError> {
    let statement = Statement {
        sql: sql.to_owned(),
        params,
        view,
    };
    store.query(&statement, &limits).map_err(|e| match e {
        StoreError::QueryRefused { ref construct, .. } if construct == "view" => {
            ReadError::Unavailable
        }
        other => ReadError::Store(other),
    })
}

/// The major of a schema version: dot-separated runs of ASCII digits (`1`, `1.2`), anything
/// else (`1.bad`, `2.`, an overflowing major) [`ReadError::Malformed`] (`schema_version`).
fn schema_major(version: &str) -> Result<u32, ReadError> {
    let malformed = ReadError::Malformed {
        column: "schema_version",
    };
    if !version
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(malformed);
    }
    version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .ok_or(malformed)
}

/// The meta object's fields as text: a JSON string as itself, any other value as its JSON.
fn parse_meta(json: &str) -> Result<Meta, ReadError> {
    let serde_json::Value::Object(fields) =
        serde_json::from_str(json).map_err(|_| ReadError::Malformed { column: "meta" })?
    else {
        return Err(ReadError::Malformed { column: "meta" });
    };
    Ok(fields
        .into_iter()
        .map(|(k, v)| match v {
            serde_json::Value::String(s) => (k, s),
            other => (k, other.to_string()),
        })
        .collect())
}

fn text(v: &SqlValue) -> Option<String> {
    match v {
        SqlValue::Text(t) => Some(t.clone()),
        _ => None,
    }
}

fn int(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::Integer(i) => Some(*i),
        _ => None,
    }
}

fn range(cells: &[SqlValue]) -> Result<Option<Range>, ReadError> {
    let mut parts = [0u32; 4];
    for (part, cell) in parts.iter_mut().zip(cells) {
        let Some(v) = int(cell) else {
            return Ok(None);
        };
        *part = u32::try_from(v).map_err(|_| ReadError::Malformed { column: "range" })?;
    }
    let [sl, sc, el, ec] = parts;
    Ok(Some(Range { sl, sc, el, ec }))
}

fn row_id(v: &SqlValue, column: &'static str) -> Result<RowId, ReadError> {
    text(v)
        .and_then(|t| RowId::parse(&t).ok())
        .ok_or(ReadError::Malformed { column })
}

/// The cells of a `node_rows!` projection before its extra columns.
const NODE_CELLS: usize = 23;

/// One row of a `node_rows!` projection (its column order); extra columns after it are left
/// to the caller.
fn node_row(row: &[SqlValue]) -> Result<NodeRow, ReadError> {
    let Some((row, _)) = row.split_at_checked(NODE_CELLS) else {
        return Err(ReadError::Malformed { column: "row" });
    };
    let [
        id,
        kind,
        key,
        label,
        name,
        signature,
        doc,
        external,
        file_id,
        path,
        def @ ..,
    ] = row
    else {
        return Err(ReadError::Malformed { column: "row" });
    };
    let [
        ds,
        dc,
        de,
        dd,
        es,
        ec,
        ee,
        ed,
        raw,
        language,
        is_test,
        snippet,
        r#ref,
    ] = def
    else {
        return Err(ReadError::Malformed { column: "row" });
    };
    let kind = match text(kind).as_deref() {
        Some("symbol") => NodeKind::Symbol,
        Some("local") => NodeKind::Local,
        Some("file") => NodeKind::File,
        _ => return Err(ReadError::Malformed { column: "kind" }),
    };
    let file_id = match file_id {
        SqlValue::Null => None,
        v => Some(row_id(v, "file_id")?),
    };
    Ok(NodeRow {
        id: row_id(id, "id")?,
        kind,
        r#ref: text(r#ref).ok_or(ReadError::Malformed { column: "ref" })?,
        scip: text(raw),
        key: (kind == NodeKind::Symbol).then(|| text(key)).flatten(),
        label: text(label).unwrap_or_default(),
        name: text(name).unwrap_or_default(),
        file_id,
        path: text(path),
        language: text(language).filter(|l| !l.is_empty()),
        def: range(&[ds.clone(), dc.clone(), de.clone(), dd.clone()])?,
        enc: range(&[es.clone(), ec.clone(), ee.clone(), ed.clone()])?,
        signature: text(signature),
        doc: text(doc),
        snippet: text(snippet),
        external: int(external).unwrap_or(0) != 0,
        is_test: int(is_test).unwrap_or(0) != 0,
    })
}

fn text_arg(s: &str) -> SqlValue {
    SqlValue::Text(s.to_owned())
}

impl CodeGraphReader for SqliteCodeReader {
    fn meta(&self) -> Result<Meta, ReadError> {
        Ok(self.meta.clone())
    }

    fn node(&self, r#ref: &str) -> Result<Option<NodeRow>, ReadError> {
        let Ok(parsed) = parse_ref(r#ref) else {
            return Ok(None);
        };
        match parsed {
            Ref::Scip(raw) => {
                let Ok(key) = crate::normalise_version(raw) else {
                    return Ok(None);
                };
                self.one(nodes::NODE_BY_SCIP, &[text_arg(&key), text_arg(raw)])
            }
            Ref::Local { path, scip } => {
                self.one(nodes::NODE_BY_LOCAL, &[text_arg(path), text_arg(scip)])
            }
            Ref::File(path) => self.one(nodes::NODE_BY_FILE, &[text_arg(path)]),
        }
    }

    fn node_by_id(&self, id: &RowId) -> Result<Option<NodeRow>, ReadError> {
        self.one(nodes::NODE_BY_ID, &[text_arg(id.as_str())])
    }

    fn symbol_unique(&self, key: &str) -> Result<Option<NodeRow>, ReadError> {
        let mut rows = self.rows(nodes::SYMBOL_BY_KEY, &[text_arg(key)])?;
        if rows.len() > 1 {
            return Err(ReadError::Ambiguous);
        }
        Ok(rows.pop())
    }

    fn nodes_in_file(&self, path: &str) -> Result<Vec<NodeRow>, ReadError> {
        self.rows(nodes::NODES_IN_FILE, &[text_arg(path)])
    }

    fn by_label_name(&self, label: &str, name: &str) -> Result<Vec<NodeRow>, ReadError> {
        self.rows(nodes::BY_LABEL_NAME, &[text_arg(label), text_arg(name)])
    }

    fn by_name(&self, name: &str) -> Result<Vec<NodeRow>, ReadError> {
        self.rows(nodes::BY_NAME, &[text_arg(name)])
    }

    fn by_path_line(&self, path: &str, line: u32) -> Result<Vec<NodeRow>, ReadError> {
        let line = SqlValue::Integer(i64::from(line));
        self.rows(nodes::NODES_IN_LINES, &[text_arg(path), line.clone(), line])
    }

    fn nodes_in_ranges(
        &self,
        file: &RowId,
        ranges: &[(u32, u32)],
    ) -> Result<Vec<NodeRow>, ReadError> {
        let mut out: Vec<NodeRow> = Vec::new();
        for &(from, to) in ranges.iter().filter(|(from, to)| from <= to) {
            let args = [
                text_arg(file.as_str()),
                SqlValue::Integer(i64::from(from)),
                SqlValue::Integer(i64::from(to)),
            ];
            for row in self.rows(nodes::NODES_IN_FILE_LINES, &args)? {
                if !out.iter().any(|r| r.id == row.id) {
                    out.push(row);
                }
            }
        }
        out.sort_by(|a, b| (&a.path, &a.r#ref).cmp(&(&b.path, &b.r#ref)));
        Ok(out)
    }

    fn nodes_in_enclosing_ranges(
        &self,
        file: &RowId,
        ranges: &[(u32, u32)],
    ) -> Result<Vec<NodeRow>, ReadError> {
        let mut out = Vec::new();
        for &(from, to) in ranges.iter().filter(|(from, to)| from <= to) {
            let args = [
                text_arg(file.as_str()),
                SqlValue::Integer(i64::from(from)),
                SqlValue::Integer(i64::from(to)),
            ];
            out.extend(self.rows(nodes::NODES_ENCLOSING_FILE_LINES, &args)?);
        }
        Ok(out)
    }

    fn implementers(&self, id: &RowId, include_external: bool) -> Result<Vec<NodeRow>, ReadError> {
        let mut rows = self.rows(edges::IMPLEMENTERS, &[text_arg(id.as_str())])?;
        rows.retain(|r| include_external || !r.external);
        Ok(rows)
    }

    fn members(&self, id: &RowId, labels: &[&str]) -> Result<Vec<NodeRow>, ReadError> {
        let mut rows = self.rows(edges::MEMBERS, &[text_arg(id.as_str())])?;
        rows.retain(|r| labelled(r, labels));
        Ok(rows)
    }

    fn file_members(&self, file: &RowId, labels: &[&str]) -> Result<Vec<NodeRow>, ReadError> {
        edges::file_members(self, file, labels)
    }

    fn references(
        &self,
        id: &RowId,
        include_tests: bool,
    ) -> Result<Vec<ReferenceGroup>, ReadError> {
        references::references(self, id, include_tests)
    }

    fn tests_for(&self, target: &TestsTarget) -> Result<Vec<TestLink>, ReadError> {
        let (id, matched_by) = match target {
            TestsTarget::Symbol(id) => (id, MatchedBy::Reference),
            TestsTarget::File(id) => (id, MatchedBy::Naming),
        };
        let rows = self.rows(edges::TESTED_BY, &[text_arg(id.as_str())])?;
        Ok(rows
            .into_iter()
            .map(|test| TestLink {
                test,
                matched_by,
                heuristic: matched_by == MatchedBy::Naming,
                how: How::Direct,
                via: None,
            })
            .collect())
    }

    fn tests_via(&self, id: &RowId, intermediates: usize) -> Result<Vec<TestLink>, ReadError> {
        let mut callers = self.rows(edges::CALLERS, &[text_arg(id.as_str())])?;
        callers.truncate(intermediates);
        if callers.is_empty() {
            return Ok(Vec::new());
        }
        // every caller's tests in one statement, each row naming the caller it came from
        let sources: Vec<&str> = callers.iter().map(|c| c.id.as_str()).collect();
        let (tests, cut) = self.page(
            edges::TESTED_BY_EACH,
            &[text_arg(&sources.join(","))],
            |row| {
                let via = row.get(NODE_CELLS).and_then(text);
                Ok((
                    node_row(row)?,
                    via.ok_or(ReadError::Malformed { column: "via" })?,
                ))
            },
        )?;
        if cut {
            return Err(ReadError::OutOfRange { argument: "rows" });
        }
        let mut links = Vec::new();
        for caller in callers {
            for (test, _) in tests.iter().filter(|(_, via)| via == caller.id.as_str()) {
                links.push(TestLink {
                    test: test.clone(),
                    matched_by: MatchedBy::Reference,
                    heuristic: false,
                    how: How::Via,
                    via: Some(caller.clone()),
                });
            }
        }
        Ok(links)
    }

    fn tests_textual(&self, words: &[&str]) -> Result<Vec<TestLink>, ReadError> {
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let words: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
        let mut rows = self.rows(edges::TEST_CALLABLES, &[])?;
        rows.retain(|r| {
            let text = format!(
                "{} {}",
                r.path.as_deref().unwrap_or_default(),
                r.snippet.as_deref().unwrap_or_default()
            )
            .to_ascii_lowercase();
            words.iter().all(|w| text.contains(w.as_str()))
        });
        Ok(rows
            .into_iter()
            .map(|test| TestLink {
                test,
                matched_by: MatchedBy::Naming,
                heuristic: true,
                how: How::Textual,
                via: None,
            })
            .collect())
    }

    fn neighbours_with(
        &self,
        id: &RowId,
        depth: Depth,
        edge_types: &[EdgeType],
        include_locals: bool,
    ) -> Result<NeighbourGraph, ReadError> {
        neighbours::neighbours(self, id, depth, edge_types, include_locals)
    }
}

/// Whether `row`'s label is one of `labels` (any label when empty).
fn labelled(row: &NodeRow, labels: &[&str]) -> bool {
    labels.is_empty() || labels.contains(&row.label.as_str())
}
