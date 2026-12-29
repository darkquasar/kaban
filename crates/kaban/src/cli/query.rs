//! `kaban query <SQL>`: one read-only statement over the memory graph from the command line
//! (QRY-01). The flags mirror the `query` tool's fields (no `--stdin-json`); the command goes
//! through the seam like the MCP adapter (core-spec S1, S4; OWN-10; M4-3). Exit 0 ok, 2
//! rejected by policy, 4 invalid request, refused construct or exceeded limit, 5 store error.

use crate::cli::ToolArgs;
use crate::cli::output::{EXIT_INVALID, Format, print_error};
use crate::cli::seam::run_tool;
use kaban_api::{KabanApi, QueryRequest};
use serde_json::{Map, Value};
use std::process::ExitCode;

/// The command's arguments as parsed by clap (caller data, not judged yet).
#[derive(clap::Args)]
pub(crate) struct Flags {
    /// One read-only statement; the `schema_describe` tool lists every usable name in its model
    sql: Option<String>,
    /// The view every read uses: main (default) or code@<commit>
    #[arg(long)]
    view: Option<String>,
    /// The most rows to return (default 50, at most 1500)
    #[arg(long)]
    rows: Option<u32>,
    /// Run under the project's long-running time and memory ceilings
    #[arg(long, default_value_t = false)]
    long_running: bool,
    /// A placeholder value as JSON (null, true, 3, "text"); repeat in placeholder order
    #[arg(long = "param", value_name = "JSON")]
    params: Vec<String>,
}

impl ToolArgs for Flags {
    const NAME: &'static str = "query";

    fn any_given(&self) -> bool {
        self.sql.is_some()
            || self.view.is_some()
            || self.rows.is_some()
            || self.long_running
            || !self.params.is_empty()
    }

    fn into_raw(self) -> Result<Value, ExitCode> {
        let Some(sql) = self.sql else {
            print_error("error: query needs the statement");
            return Err(ExitCode::from(EXIT_INVALID));
        };
        let mut params = Vec::with_capacity(self.params.len());
        for p in &self.params {
            let Ok(value) = serde_json::from_str::<Value>(p) else {
                print_error("error: query --param takes one JSON value");
                return Err(ExitCode::from(EXIT_INVALID));
            };
            params.push(value);
        }
        let mut args = Map::new();
        args.insert("sql".into(), Value::String(sql));
        args.insert("params".into(), Value::Array(params));
        if let Some(view) = self.view {
            args.insert("view".into(), Value::String(view));
        }
        if let Some(rows) = self.rows {
            args.insert("rows".into(), Value::from(rows));
        }
        args.insert("long_running".into(), Value::Bool(self.long_running));
        Ok(Value::Object(args))
    }
}

/// Run the raw request (flags or `--stdin-json`) through the seam and print the result as
/// JSON.
pub(crate) fn run(api: &KabanApi, raw: Value, format: Format) -> ExitCode {
    run_tool(api, "query", raw, format, |api, request: QueryRequest| {
        api.query(request)
    })
}
