//! Current-head resolution (stage1-spec G1-F8, G1-S3; cg-join-v1 §4; stage1-plan CG7.1
//! default 2): the one place `kaban-api` learns `HEAD` for the code side. Every call runs
//! `git rev-parse HEAD` (about 1 ms; a same-branch commit rewrites the branch ref, not
//! `.git/HEAD`, so no file mtime is a safe key) and [`HeadCache`] memoises the one `git
//! rev-list --max-count=200 <sha>` under that sha (the sha `rev-parse` returned, never `HEAD`
//! again: a checkout between the two calls must not hand one sha the other's ancestry,
//! RU3-5); both run through [`GitRunner`] (the only spawner); the head's code view, else the
//! nearest live ancestor's, is then read through [`SqliteCodeReader`].
//! [`HeadSource::head_input`] is the one head-fetch implementation: `code_*` tools through
//! [`KabanApi::resolve_current`] and `remember`'s ref steps through `head_for_refs`.
//!
//! ```text
//!   repo_root?  --no-->  NoSnapshot (traced no_repo)
//!   pinned head? (KabanApi::with_pinned_head, the bench harness; CG7.3)  --yes-->  that head, no git
//!   git rev-parse HEAD  (every call; not 40 hex => NoSnapshot, traced by class)
//!     ==> HeadCache::get_or_refresh(sha, ancestors)   ancestors: rev-list <sha> (head excluded), once per sha
//!     ==> any code row at main?  --no-->  NoSnapshot
//!     ==> SqliteCodeReader::at(code@<head>), then each ancestor's; the first live one answers
//!         (exact for the head); a newer schema only => SnapshotTooNew, else NoSnapshot
//! ```

use std::path::Path;
use std::sync::Arc;

use kaban_codegraph::{HeadCache, HeadInput, ReadError, Resolved, SqliteCodeReader};
use kaban_core::{CommitSha, ViewName};

use super::CodeError;
use crate::api::KabanApi;
use crate::git::{GitError, GitRunner};

/// The ancestor window of G1-F8.
const REV_LIST_MAX: &str = "--max-count=200";

/// The per-process head state: the cached [`HeadInput`](kaban_codegraph::HeadInput) of the
/// last seen sha, or a head pinned at construction. Shared by every clone of the service
/// through an `Arc` (`own-arc-shared`).
#[derive(Debug, Default)]
pub(crate) struct HeadSource {
    cache: HeadCache,
    /// A head fixed when the service was built (`KabanApi::with_pinned_head`, stage1-plan
    /// CG7.3: a bench or test with no repository and no git); returned before git is
    /// consulted. `kaban serve` never pins.
    pinned: Option<Arc<HeadInput>>,
}

/// Why the head fetch produced nothing usable (traced by class, never returned as text).
#[derive(Debug)]
pub(crate) enum FetchError {
    Git(GitError),
    NotHex,
}

impl From<GitError> for FetchError {
    fn from(e: GitError) -> Self {
        Self::Git(e)
    }
}

impl FetchError {
    pub(crate) fn class(&self) -> &'static str {
        match self {
            Self::Git(GitError::Spawn(_)) => "git_spawn",
            Self::Git(GitError::Timeout(_)) => "git_timeout",
            Self::Git(GitError::Status(_)) => "git_status",
            Self::Git(GitError::Output) => "git_output",
            Self::NotHex => "not_hex",
        }
    }
}

/// Exactly 40 lowercase hex digits (a full commit id; `GitRunner::head` admits short ones).
fn is_commit40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl HeadSource {
    /// A source pinned to `commit` with no ancestors: [`Self::head_input`] answers it without
    /// spawning anything.
    pub(crate) fn pinned(commit: &str) -> Self {
        Self {
            cache: HeadCache::default(),
            pinned: Some(Arc::new(HeadInput {
                commit: commit.to_owned(),
                ancestors: Vec::new(),
            })),
        }
    }

    /// `rev-parse HEAD` through the runner (G1-S3): the current sha, run on every call.
    fn current(git: &GitRunner, root: &Path) -> Result<String, FetchError> {
        let head = git.run(root, &["rev-parse", "HEAD"])?;
        let commit = head.trim();
        if !is_commit40(commit) {
            return Err(FetchError::NotHex);
        }
        Ok(commit.to_owned())
    }

    /// `rev-list --max-count=200 <commit>` through the runner (G1-S3): the ancestors of
    /// `commit` itself, the head excluded. Run once per sha by [`HeadCache`].
    fn ancestors(git: &GitRunner, root: &Path, commit: &str) -> Result<Vec<String>, FetchError> {
        let listed = git.run(root, &["rev-list", REV_LIST_MAX, commit])?;
        let mut ancestors = Vec::new();
        for line in listed.lines().map(str::trim) {
            if line == commit {
                continue;
            }
            if !is_commit40(line) {
                return Err(FetchError::NotHex);
            }
            ancestors.push(line.to_owned());
        }
        Ok(ancestors)
    }

    /// The current head of `root` with its ancestry: the pinned head when one was set, else
    /// `rev-parse HEAD` on every call and the ancestors of that sha from the cache or one
    /// `rev-list <sha>` (the one head-fetch implementation, shared by the `code_*` tools and
    /// `remember`).
    ///
    /// # Errors
    /// [`FetchError`] by class: git failed, or an output line is not a full commit id.
    pub(crate) fn head_input(
        &self,
        git: &GitRunner,
        root: &Path,
    ) -> Result<Arc<HeadInput>, FetchError> {
        if let Some(pinned) = &self.pinned {
            return Ok(Arc::clone(pinned));
        }
        let commit = Self::current(git, root)?;
        self.cache
            .get_or_refresh(&commit, || Self::ancestors(git, root, &commit))
    }
}

impl KabanApi {
    /// The code view of the current `HEAD`: its own `code@<sha>` when live (`exact`), else the
    /// nearest ancestor's in the 200-commit window, as a reader over the project database
    /// (cg-join-v1 §4, §6; spec 11 T17).
    ///
    /// # Errors
    /// [`CodeError::NoSnapshot`] without a repository root, when git cannot name the head, or
    /// when no candidate view is live and readable; [`CodeError::SnapshotTooNew`] when a
    /// candidate's meta names a newer schema and none other resolved.
    pub fn resolve_current(&self) -> Result<Resolved, CodeError> {
        let Some(root) = self.config.repo_root.as_deref() else {
            tracing::debug!(class = "no_repo", "code graph not resolved");
            return Err(CodeError::NoSnapshot);
        };
        let head = self.head.head_input(&self.git, root).map_err(|e| {
            tracing::debug!(class = e.class(), "head not fetched; no snapshot");
            CodeError::NoSnapshot
        })?;
        match SqliteCodeReader::any_code(self.store.as_ref()) {
            Ok(true) => {}
            Ok(false) => return Err(CodeError::NoSnapshot),
            Err(e) => {
                tracing::debug!(error = %e, "code rows not read; no snapshot");
                return Err(CodeError::NoSnapshot);
            }
        }
        let mut too_new = false;
        let candidates = std::iter::once(&head.commit).chain(&head.ancestors);
        for (i, commit) in candidates.enumerate() {
            let Some(sha) = CommitSha::parse(commit) else {
                continue;
            };
            match SqliteCodeReader::at(Arc::clone(&self.store), ViewName::Code(sha)) {
                Ok(reader) => {
                    return Ok(Resolved {
                        r#ref: reader.snapshot_ref(i == 0),
                        snapshot: Arc::new(reader),
                    });
                }
                Err(ReadError::Unavailable) => {}
                Err(ReadError::TooNew) => too_new = true,
                Err(e) => tracing::debug!(error = %e, "code view skipped"),
            }
        }
        Err(if too_new {
            CodeError::SnapshotTooNew
        } else {
            CodeError::NoSnapshot
        })
    }
}
