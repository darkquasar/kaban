//! Code-graph resolution behind one trait (cg-join-v1 §4, SD-4; stage1-plan CG5.2):
//! [`SnapshotProvider`] is what the engine's adapter calls with what it learned from git
//! ([`HeadInput`]); [`HeadCache`] memoises one [`HeadInput`] per head sha so `rev-list` runs once
//! per head change (`rev-parse HEAD` runs on every call). This crate spawns nothing (G1-S3): the
//! sha and the fetch are the caller's.
//!
//! ```text
//!   provider.resolve(repo, head)  ==> Resolved { snapshot (request-scoped reader), ref }
//!                                 --no view--> NoSnapshot (closed reason)
//! ```
//!
//! The trait is deliberately not sealed (`api-sealed-trait` weighed): the engine's tests
//! implement it, and its one method is the whole contract.

use std::sync::{Arc, Mutex, PoisonError};

use crate::reader::CodeGraphReader;

/// The isolation tier recorded in `meta.isolation` (stage1-spec G1-S5, OWN-29).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IsolationTier {
    /// Linux user, network and mount namespaces.
    Namespaces,
    /// A container runtime.
    Container,
    /// Native, no isolation.
    None,
}

impl IsolationTier {
    /// The `meta.isolation` value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Namespaces => "namespaces",
            Self::Container => "container",
            Self::None => "none",
        }
    }
}

/// The resolved snapshot's identity (cg-join-v1 §4, SD-4), read from `meta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRef {
    /// 40 lowercase hex, the file's commit.
    pub commit: String,
    /// `commit == head.commit`.
    pub exact: bool,
    /// `meta.isolation`.
    pub isolation_tier: IsolationTier,
    /// `meta.schema_version` major.
    pub schema_version: u32,
    /// `meta.policy_version`; the caller compares it with the live policy (`current | stale`).
    pub policy_version: String,
}

/// What the caller learned from git (cg-join-v1 §4): `kaban-codegraph` spawns nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadInput {
    /// `rev-parse HEAD`, 40 lowercase hex.
    pub commit: String,
    /// `rev-list --max-count=200 <commit>` (the sha above, so a checkout between the two git
    /// calls cannot mix two heads; RU3-5), head excluded, nearest first, 40 lowercase hex each.
    pub ancestors: Vec<String>,
}

/// Why nothing resolved (cg-join-v1 §4, closed; the card projection of §6 depends on it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoSnapshot {
    /// No `<repo-id>` directory (or no key).
    NoDirectory,
    /// The directory exists but no candidate file does, for head or any ancestor.
    NoFile,
    /// Every existing candidate was skipped as `SnapshotTooNew` (wins over `CorruptOnly`).
    TooNewOnly,
    /// Every existing candidate was skipped as `Corrupt` or refused by admission.
    CorruptOnly,
}

/// What a successful resolution hands the caller (cg-join-v1 §4): the reader as a
/// request-scoped lease (RG2-6: drop it with the request, never keep it across requests) and
/// its identity.
pub struct Resolved {
    /// The resolved code graph.
    pub snapshot: Arc<dyn CodeGraphReader + Send + Sync>,
    /// The resolved commit and the `meta` fields the responses project.
    pub r#ref: SnapshotRef,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved")
            .field("ref", &self.r#ref)
            .finish_non_exhaustive()
    }
}

/// The one resolution entry point (cg-join-v1 §4, SD-4). `repo_identity` is `ApiConfig.repo`,
/// the join's repository identity (SD-5).
pub trait SnapshotProvider: Send + Sync {
    /// Resolve the snapshot for `head` (exact, else the nearest ancestor with one).
    ///
    /// # Errors
    /// [`NoSnapshot`] with the closed reason.
    fn resolve(&self, repo_identity: &str, head: &HeadInput) -> Result<Resolved, NoSnapshot>;
}

/// One cached [`HeadInput`] per process (G1-F8: the ancestors of one head sha, keyed by that
/// sha). The caller resolves the current sha on every call (`rev-parse HEAD`, about 1 ms) and
/// supplies the ancestor fetch; a commit's ancestors never change, so a hit on the same sha is
/// always current. The fetch's error type is the caller's (this crate does not know
/// `GitError`, cg-join-v1 §2).
#[derive(Debug, Default)]
pub struct HeadCache {
    inner: Mutex<Option<Arc<HeadInput>>>,
}

impl HeadCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The cached head when its commit is `commit`, else run `ancestors` once and cache the
    /// new head under `commit` (any other sha refetches, an earlier one too: the cache holds
    /// one). A failed fetch leaves the cache unchanged. Concurrent callers serialise on the
    /// fetch, so a head change costs one `rev-list`, not one per request.
    ///
    /// # Errors
    /// The fetch's error, unchanged.
    pub fn get_or_refresh<E>(
        &self,
        commit: &str,
        ancestors: impl FnOnce() -> Result<Vec<String>, E>,
    ) -> Result<Arc<HeadInput>, E> {
        let mut slot = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(head) = slot.as_ref()
            && head.commit == commit
        {
            return Ok(Arc::clone(head));
        }
        let head = Arc::new(HeadInput {
            commit: commit.to_owned(),
            ancestors: ancestors()?,
        });
        *slot = Some(Arc::clone(&head));
        Ok(head)
    }
}
