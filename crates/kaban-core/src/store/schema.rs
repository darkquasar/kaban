//! [`SchemaStore`]: the label and relationship-type registry role trait.

use crate::error::Result;
use crate::lifecycle::RuleSet;
use crate::model::TypeDef;
use std::sync::Arc;

/// The label and relationship-type registry (core-spec F5): read it, extend it. Used by the
/// service layer's schema path and the MCP adapter.
pub trait SchemaStore: Send + Sync {
    /// All schema entries (labels first, builtin first, then by name).
    ///
    /// # Errors
    /// Backend errors.
    fn schema(&self) -> Result<Vec<TypeDef>>;
    /// Register or update a non-builtin schema entry.
    ///
    /// # Errors
    /// `InvalidName`, `UnknownKind` (endpoint kinds), `Builtin` or a backend error.
    fn schema_extend(&self, def: TypeDef) -> Result<TypeDef>;
    /// Every row of the query model (`model()` at `main`, QRY-05): each SQL view and its
    /// columns, each table function with its columns and arguments, and each per-commit
    /// relation, complete in one snapshot. `schema_describe` publishes them.
    ///
    /// # Errors
    /// A query limit or refusal, or a backend error.
    fn query_model(&self) -> Result<super::RowSet>;
    /// Decide the archive-on-link rels of later writes by `rules` (the service's loaded
    /// ontology, published on every load). A store that decides by no ontology ignores it.
    fn adopt_rules(&self, rules: Arc<RuleSet>) {
        let _ = rules;
    }
}
