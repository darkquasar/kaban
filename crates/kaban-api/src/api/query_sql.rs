//! `KabanApi::query`: one read-only statement over the store's query model (QRY-01), every
//! request string gated before the store sees it and every row projected on the way out.

use super::KabanApi;
use crate::error::ApiError;
use crate::types::{QueryRequest, QueryResponse};
use kaban_core::query_budget::QueryBudget;
use kaban_core::{QueryExecution, QueryLimits, RowSet, SqlValue, Statement, StoreError, ViewName};
use serde_json::Value;
use std::fmt::Write;
use std::time::Duration;

/// The most rows one request may ask for (QRY-09).
const ROW_CEILING: u32 = 1500;

impl KabanApi {
    /// Run one read-only statement under the ordinary limits, or the project's long-running
    /// ceilings when the request opts in (QRY-10).
    ///
    /// # Errors
    /// As [`Self::query_with`].
    pub fn query(&self, r: QueryRequest) -> Result<QueryResponse, ApiError> {
        self.query_with(r, |_| {})
    }

    /// [`Self::query`], first handing `on_start` a clone of the request's budget, so a caller
    /// can cancel it from another thread before or during execution. The limits come only
    /// from the request and the project's `[query]` configuration.
    ///
    /// # Errors
    /// `Rejected` when a request string hits the denylist; `Invalid` for a parameter that is
    /// an array or object, an unknown view, a refused construct or an exceeded limit (the
    /// message names the limit and how to raise it); store errors otherwise.
    #[allow(clippy::needless_pass_by_value)] // core-plan §6 interface: requests are taken by value
    pub fn query_with(
        &self,
        r: QueryRequest,
        on_start: impl FnOnce(QueryBudget),
    ) -> Result<QueryResponse, ApiError> {
        let t = "query";
        let mut red = Vec::new();
        let sql = self.gate(t, "sql", &r.sql, &mut red)?;
        let view = match self.gate_opt(t, "view", r.view.as_deref(), &mut red)? {
            Some(v) => v
                .parse::<ViewName>()
                .map_err(|e| ApiError::Invalid(e.to_string()))?,
            None => ViewName::Main,
        };
        let mut params = Vec::with_capacity(r.params.len());
        for p in &r.params {
            params.push(match p {
                Value::Null => SqlValue::Null,
                Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
                Value::Number(n) => match n.as_i64() {
                    Some(i) => SqlValue::Integer(i),
                    None if n.is_u64() => {
                        return Err(ApiError::Invalid(
                            "a query integer parameter is at most 9223372036854775807".into(),
                        ));
                    }
                    None => SqlValue::Real(n.as_f64().unwrap_or(f64::NAN)),
                },
                Value::String(s) => SqlValue::Text(self.gate(t, "params", s, &mut red)?),
                Value::Array(_) | Value::Object(_) => {
                    return Err(ApiError::Invalid(
                        "a query parameter is null, a boolean, a number or a string".into(),
                    ));
                }
            });
        }
        if r.rows == Some(0) {
            return Err(ApiError::Invalid("rows is 1 to 1500".into()));
        }
        let cfg = self.engine().query;
        let (time_ms, memory_mib) = if r.long_running {
            (cfg.long_time_ms, cfg.long_memory_mib)
        } else {
            (cfg.time_ms, cfg.memory_mib)
        };
        let defaults = QueryLimits::default();
        let execution = QueryExecution::new(QueryLimits {
            time: Duration::from_millis(time_ms),
            rows: r.rows.unwrap_or(defaults.rows),
            memory_bytes: memory_mib.saturating_mul(1 << 20),
            value_bytes: defaults.value_bytes,
        });
        on_start(execution.budget().clone());
        let statement = Statement { sql, params, view };
        let set = self
            .store
            .query_with_execution(&statement, execution)
            .map_err(|e| self.refusal(e, r.long_running))?;
        self.project_rows(set)
    }

    /// The rows of `set` as JSON, through the read gate: each cell is read under its original
    /// column name (a masked heading cannot change the rule its value meets), a redact hit
    /// masks a string, a reject hit drops its row (a column name hit refuses the result).
    pub(super) fn project_rows(&self, set: RowSet) -> Result<QueryResponse, ApiError> {
        let headings = Value::Array(set.columns.iter().cloned().map(Value::String).collect());
        let headings: Vec<String> = match self.project_row(headings) {
            Some(Value::Array(names)) => names
                .into_iter()
                .map(|n| match n {
                    Value::String(s) => s,
                    other => other.to_string(),
                })
                .collect(),
            _ => {
                return Err(ApiError::Invalid(
                    "a column name is withheld by the read policy".into(),
                ));
            }
        };
        let rows = set
            .rows
            .into_iter()
            .filter_map(|row| {
                set.columns
                    .iter()
                    .zip(row)
                    .map(|(column, value)| self.project_cell(column, &cell(value)))
                    .collect::<Option<Vec<_>>>()
            })
            .collect();
        Ok(QueryResponse {
            columns: headings,
            rows,
            truncated: set.truncated,
        })
    }

    /// A store refusal as the request's error: a refused construct or exceeded limit is the
    /// caller's to change, so the message says how.
    fn refusal(&self, e: StoreError, long_running: bool) -> ApiError {
        let raise = match &e {
            StoreError::QueryRefused { .. } => return ApiError::Invalid(e.to_string()),
            StoreError::QueryLimit { limit, .. } => match *limit {
                "rows" => format!("rows is at most {ROW_CEILING}"),
                "k" => format!("k is 1 to {ROW_CEILING}"),
                "cap" => format!("cap is at most {ROW_CEILING}"),
                "time" | "memory_bytes" if !long_running => {
                    let cfg = self.engine().query;
                    format!(
                        "set long_running for up to {} ms and {} MiB",
                        cfg.long_time_ms, cfg.long_memory_mib
                    )
                }
                "time" | "memory_bytes" => "raise query.long_time_ms or query.long_memory_mib \
                                            in the project configuration"
                    .into(),
                "cancelled" => "the request was cancelled".into(),
                _ => "narrow the statement".into(),
            },
            _ => return e.into(),
        };
        ApiError::Invalid(format!("{e}: {raise}"))
    }
}

/// One SQL value as JSON: text and numbers as themselves, a blob as lowercase hex, a real that
/// JSON cannot hold as null.
pub(super) fn cell(v: SqlValue) -> Value {
    match v {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(n) => Value::from(n),
        SqlValue::Real(x) => serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number),
        SqlValue::Text(s) => Value::String(s),
        SqlValue::Blob(b) => {
            let mut hex = String::with_capacity(b.len() * 2);
            for byte in b {
                let _ = write!(hex, "{byte:02x}");
            }
            Value::String(hex)
        }
    }
}
