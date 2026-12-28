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
//! with its offset until a page is not cut.

pub mod nodes;

use std::sync::Arc;

use kaban_core::{GraphStore, QueryLimits, RowSet, SqlValue, Statement, StoreError, ViewName};

use crate::error::ReadError;
use crate::limits::Depth;
use crate::provider::{IsolationTier, SnapshotRef};
use crate::reader::{
    CodeGraphReader, Meta, NeighbourGraph, NodeRow, ReferenceGroup, RowId, TestLink, TestsTarget,
};
use crate::r#ref::{Ref, parse_ref};
use crate::{EdgeType, NodeKind, Range};

/// The rows one statement page holds: `query`'s ceiling (owner 2026-11-17).
const PAGE_ROWS: u32 = 1500;

/// The code-layer meta schema this reader reads (`kaban-index` writes `schema_version` 1); a
/// view without the key is read as this one.
pub const SCHEMA_VERSION: u32 = 1;

/// The reader over one code view of a project database.
pub struct SqliteCodeReader {
    store: Arc<dyn GraphStore>,
    view: ViewName,
    meta: Meta,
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
    /// meta names a newer schema; [`ReadError::Malformed`] for an unreadable schema version;
    /// [`ReadError::Store`] otherwise (an older fact format among them).
    pub fn at(store: Arc<dyn GraphStore>, view: ViewName) -> Result<Self, ReadError> {
        let mut reader = Self {
            store,
            view,
            meta: Meta::new(),
        };
        let rows = reader.run(nodes::META, Vec::new())?;
        if let Some(SqlValue::Text(json)) = rows.rows.first().and_then(|row| row.first()) {
            reader.meta = parse_meta(json)?;
        }
        if reader.schema_version()? > SCHEMA_VERSION {
            return Err(ReadError::TooNew);
        }
        Ok(reader)
    }

    /// Whether `store` holds any code row at all (one statement at `main`).
    ///
    /// # Errors
    /// [`ReadError::Store`].
    pub fn any_code(store: &dyn GraphStore) -> Result<bool, ReadError> {
        let rows = query(store, nodes::ANY_CODE, Vec::new(), ViewName::Main, 1)?;
        Ok(!rows.rows.is_empty())
    }

    /// The view's identity for a response: its commit, `exact` as the caller says, and the
    /// meta fields (an absent isolation reads as `none`).
    #[must_use]
    pub fn snapshot_ref(&self, exact: bool) -> SnapshotRef {
        let commit = match &self.view {
            ViewName::Code(sha) => sha.to_string(),
            other => other.to_string(),
        };
        let isolation_tier = match self.meta.get("isolation").map(String::as_str) {
            Some("namespaces") => IsolationTier::Namespaces,
            Some("container") => IsolationTier::Container,
            _ => IsolationTier::None,
        };
        SnapshotRef {
            commit,
            exact,
            isolation_tier,
            schema_version: self.schema_version().unwrap_or(SCHEMA_VERSION),
            policy_version: self.meta.get("policy_version").cloned().unwrap_or_default(),
        }
    }

    fn schema_version(&self) -> Result<u32, ReadError> {
        self.meta
            .get("schema_version")
            .map_or(Ok(SCHEMA_VERSION), |v| {
                v.split('.')
                    .next()
                    .and_then(|major| major.parse().ok())
                    .ok_or(ReadError::Malformed {
                        column: "schema_version",
                    })
            })
    }

    /// One statement at the view, at most [`PAGE_ROWS`] rows.
    fn run(&self, sql: &str, params: Vec<SqlValue>) -> Result<RowSet, ReadError> {
        query(
            self.store.as_ref(),
            sql,
            params,
            self.view.clone(),
            PAGE_ROWS,
        )
    }

    /// Every row of a `nodes::*` statement with `args` from `?2`, paged by its `?1` offset.
    fn rows(&self, sql: &str, args: &[SqlValue]) -> Result<Vec<NodeRow>, ReadError> {
        let mut out = Vec::new();
        loop {
            let offset = i64::try_from(out.len()).unwrap_or(i64::MAX);
            let mut params = vec![SqlValue::Integer(offset)];
            params.extend_from_slice(args);
            let page = self.run(sql, params)?;
            for row in &page.rows {
                out.push(node_row(row)?);
            }
            if !page.truncated || page.rows.is_empty() {
                return Ok(out);
            }
        }
    }

    fn one(&self, sql: &str, args: &[SqlValue]) -> Result<Option<NodeRow>, ReadError> {
        Ok(self.rows(sql, args)?.into_iter().next())
    }
}

/// `statement` at `view` under the default bounds and `rows` final rows; a view that is not live
/// is [`ReadError::Unavailable`].
fn query(
    store: &dyn GraphStore,
    sql: &str,
    params: Vec<SqlValue>,
    view: ViewName,
    rows: u32,
) -> Result<RowSet, ReadError> {
    let statement = Statement {
        sql: sql.to_owned(),
        params,
        view,
    };
    let limits = QueryLimits {
        rows,
        ..QueryLimits::default()
    };
    store.query(&statement, &limits).map_err(|e| match e {
        StoreError::QueryRefused { ref construct, .. } if construct == "view" => {
            ReadError::Unavailable
        }
        other => ReadError::Store(other),
    })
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

/// One row of a `nodes::*` projection (its column order).
fn node_row(row: &[SqlValue]) -> Result<NodeRow, ReadError> {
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

/// What a method T17's later allocations turn into named statements answers until then.
fn pending() -> ReadError {
    ReadError::Malformed {
        column: "pending_named_statement",
    }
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

    fn implementers(
        &self,
        _id: &RowId,
        _include_external: bool,
    ) -> Result<Vec<NodeRow>, ReadError> {
        Err(pending())
    }

    fn members(&self, _id: &RowId, _labels: &[&str]) -> Result<Vec<NodeRow>, ReadError> {
        Err(pending())
    }

    fn file_members(&self, _file: &RowId, _labels: &[&str]) -> Result<Vec<NodeRow>, ReadError> {
        Err(pending())
    }

    fn references(
        &self,
        _id: &RowId,
        _include_tests: bool,
    ) -> Result<Vec<ReferenceGroup>, ReadError> {
        Err(pending())
    }

    fn tests_for(&self, _target: &TestsTarget) -> Result<Vec<TestLink>, ReadError> {
        Err(pending())
    }

    fn tests_via(&self, _id: &RowId, _intermediates: usize) -> Result<Vec<TestLink>, ReadError> {
        Err(pending())
    }

    fn tests_textual(&self, _words: &[&str]) -> Result<Vec<TestLink>, ReadError> {
        Err(pending())
    }

    fn neighbours_with(
        &self,
        _id: &RowId,
        _depth: Depth,
        _edge_types: &[EdgeType],
        _include_locals: bool,
    ) -> Result<NeighbourGraph, ReadError> {
        Err(pending())
    }
}
