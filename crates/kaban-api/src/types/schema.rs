//! `schema_describe` and `schema_extend`.

use kaban_core::TypeDef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `schema_extend` input.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SchemaExtendRequest {
    /// Typed columns projected from this label's properties.
    #[serde(default)]
    pub columns: Vec<kaban_core::ontology::ColumnDecl>,
    /// Named counts and sums over the label's active rows.
    #[serde(default)]
    pub rollups: Vec<kaban_core::ontology::RollupDecl>,
    /// Extra property paths searchable through the text index.
    #[serde(default)]
    pub fts_fields: Vec<String>,
    /// "label" (node kind) or "rel" (relationship type)
    pub kind: String,
    /// `PascalCase` for labels, `UPPER_SNAKE_CASE` for rels.
    pub name: String,
    /// Human description (required).
    pub description: String,
    /// For rels: allowed source kinds (empty = any).
    #[serde(default)]
    pub from_kinds: Vec<String>,
    /// For rels: allowed destination kinds (empty = any).
    #[serde(default)]
    pub to_kinds: Vec<String>,
    /// Directed relationship (default true).
    pub directed: Option<bool>,
    /// Optional JSON schema for props.
    pub props_schema: Option<Value>,
}

/// Naming conventions echoed by `schema_describe`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Naming {
    /// Label convention.
    pub label: String,
    /// Relationship type convention.
    pub rel: String,
}

/// `schema_describe` output (also the `kaban://schema` resource).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SchemaResponse {
    /// Node kinds.
    pub labels: Vec<TypeDef>,
    /// Relationship types.
    pub relationships: Vec<TypeDef>,
    /// Naming conventions.
    pub naming: Naming,
    /// The query model: one object per name a `query` statement may use (each view column,
    /// function column and function argument, and each per-commit relation), with `kind`,
    /// `ontology`, `declared_name`, `sql_name`, `column_name`, `sql_column`, `role`,
    /// `per_commit`, `description` and, for a relation, `from_kinds` and `to_kinds`
    /// (comma-separated; empty for any).
    #[serde(default)]
    pub model: Vec<serde_json::Map<String, Value>>,
}
