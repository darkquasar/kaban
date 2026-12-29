//! `query`: one read-only statement over the query model.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `query` input.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    /// One read-only statement over the views and functions that `schema_describe` lists in
    /// `model`.
    pub sql: String,
    /// Values for the statement's placeholders, in order: null, a boolean (bound as 1 or 0), a
    /// number or a string.
    #[serde(default)]
    pub params: Vec<Value>,
    /// The view every read uses: `main` (default) or `code@<40 lowercase hex commit>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// The most rows to return: 50 by default, at most 1500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1500))]
    pub rows: Option<u32>,
    /// Run under the project's long-running time and memory ceilings (`query.long_time_ms`,
    /// `query.long_memory_mib`) instead of the ordinary ones. Default false.
    #[serde(default)]
    pub long_running: bool,
}

/// `query` output: the rows as read, each string through the read policy.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct QueryResponse {
    /// Column names in projection order.
    pub columns: Vec<String>,
    /// Rows in the statement's order. A node id is its text, a blob lowercase hex, a real that
    /// is not finite null; a row the read policy hides is omitted.
    pub rows: Vec<Vec<Value>>,
    /// Whether a cut omitted results: the row cap, a search `k` or a graph function's `cap`.
    pub truncated: bool,
}
