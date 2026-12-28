//! The CG-JOIN v1 anchor predicates (engine-plan E2.6) that cross into the store.

use crate::model::WorkspaceFilter;

/// The CG-JOIN v1 §3 predicate set of every anchor join, resolved by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorPredicates<'a> {
    /// The read workspace (S6).
    pub workspace: &'a WorkspaceFilter,
    /// `ApiConfig.repo`, the join's repository identity (SD-5; never the keyed `<repo-id>`).
    pub repo: &'a str,
    /// The resolved snapshot commit, 40 hex; `None` when no snapshot resolved (the scope
    /// predicate then keeps the `NULL` rows only).
    pub commit: Option<&'a str>,
}
