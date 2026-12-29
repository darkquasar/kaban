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
//!     ==> bound (KabanApi::with_code_binding)?  the store's code imported from this
//!         repository (its id derived under the key)?  --no-->  NoSnapshot
//!     ==> SqliteCodeReader::at(code@<head>), then each ancestor's, probing each view itself:
//!         the first live one answers (exact for the head); a live view it cannot admit keeps
//!         its named failure (no ancestor fallback); a newer schema only => SnapshotTooNew,
//!         else NoSnapshot
//!
//!   explicit commit (KabanApi::resolve_at, a request's `commit`; spec 11 T17 Step 3):
//!   git rev-parse --verify <commit>^{commit}  --fails-->  CommitUnknown
//!     ==> bound?  (as above, but a store with no code yet => CommitNotIndexed)
//!     ==> SqliteCodeReader::at(code@<sha>) exactly, no ancestor:
//!         not live => CommitNotIndexed, newer schema => SnapshotTooNew
//! ```

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use kaban_codegraph::{HeadCache, HeadInput, ReadError, Resolved, SqliteCodeReader};
use kaban_core::{CommitSha, ViewName};

use super::CodeError;
use crate::api::{KabanApi, RepoIdError};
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
    /// The key directory the repository id derives under (`KabanApi::with_code_binding`):
    /// when set, a view answers only if the store's code was imported from this repository
    /// (another clone at the same commit has another id).
    keys: Option<PathBuf>,
    /// That id once derived (the root and the key do not change); a failed derivation is not
    /// kept, so a transient git or key-read failure retries on the next request.
    repo_id: OnceLock<String>,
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
            pinned: Some(Arc::new(HeadInput {
                commit: commit.to_owned(),
                ancestors: Vec::new(),
            })),
            ..Self::default()
        }
    }

    /// A source that resolves only the code imported from the repository whose id derives
    /// under the key in `keys`.
    pub(crate) fn bound(keys: &Path) -> Self {
        Self {
            keys: Some(keys.to_path_buf()),
            ..Self::default()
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

    /// The full id of the commit `rev` names in `root` (`rev-parse --verify <rev>^{commit}`
    /// through the runner): a full or abbreviated id, a tag, `HEAD~1`. A revision starting
    /// with `-` is refused before git runs, so it never reads as an option.
    ///
    /// # Errors
    /// [`FetchError`] by class: git failed (an unknown revision is a non-zero status), or the
    /// revision or the output is not a commit id.
    pub(crate) fn resolve_explicit(
        git: &GitRunner,
        root: &Path,
        rev: &str,
    ) -> Result<String, FetchError> {
        if rev.is_empty() || rev.starts_with('-') {
            return Err(FetchError::NotHex);
        }
        let out = git.run(
            root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{rev}^{{commit}}"),
            ],
        )?;
        let commit = out.trim();
        if !is_commit40(commit) {
            return Err(FetchError::NotHex);
        }
        Ok(commit.to_owned())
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
    /// (cg-join-v1 §4, §6; spec 11 T17). A bound service (`with_code_binding`) first checks
    /// that the store's code was imported from this repository.
    ///
    /// # Errors
    /// [`CodeError::NoSnapshot`] without a repository root, when git cannot name the head or
    /// the repository, when the store's code is another repository's or none, or when no
    /// candidate view is live; [`CodeError::SnapshotTooNew`] when a candidate's meta names a
    /// newer schema and none other resolved; the reader's named failure for the first live
    /// view it cannot admit (an oversized or malformed meta, a format the store refuses).
    pub fn resolve_current(&self) -> Result<Resolved, CodeError> {
        let Some(root) = self.config.repo_root.as_deref() else {
            tracing::debug!(class = "no_repo", "code graph not resolved");
            return Err(CodeError::NoSnapshot);
        };
        let head = self.head.head_input(&self.git, root).map_err(|e| {
            tracing::debug!(class = e.class(), "head not fetched; no snapshot");
            CodeError::NoSnapshot
        })?;
        self.check_code_binding(root, CodeError::NoSnapshot)?;
        let mut too_new = false;
        let candidates = std::iter::once(&head.commit).chain(&head.ancestors);
        for (i, commit) in candidates.enumerate() {
            let Some(sha) = CommitSha::parse(commit) else {
                continue;
            };
            match SqliteCodeReader::at(Arc::clone(&self.store), ViewName::Code(sha)) {
                Ok(reader) => {
                    let reader = Arc::new(reader);
                    return Ok(Resolved {
                        r#ref: reader.snapshot_ref(i == 0),
                        snapshot: reader.clone(),
                        reader,
                    });
                }
                Err(ReadError::Unavailable) => {}
                Err(ReadError::TooNew) => too_new = true,
                Err(e) => return Err(e.into()),
            }
        }
        Err(if too_new {
            CodeError::SnapshotTooNew
        } else {
            CodeError::NoSnapshot
        })
    }

    /// The code view of `commit` when one is given, exactly (spec 11 T17 Step 3: that commit's
    /// own view, never an ancestor's), else [`Self::resolve_current`].
    ///
    /// # Errors
    /// [`CodeError::CommitUnknown`] when git cannot resolve the revision to a commit;
    /// [`CodeError::CommitNotIndexed`] when the commit has no live view;
    /// [`CodeError::NoSnapshot`] without a repository root, when git cannot run, or when the
    /// store's code is another repository's (a store with no code yet: `CommitNotIndexed`);
    /// [`CodeError::SnapshotTooNew`] for a view of a newer schema; the reader's named failure
    /// for a view it cannot admit.
    pub fn resolve_at(&self, commit: Option<&str>) -> Result<Resolved, CodeError> {
        let Some(rev) = commit else {
            return self.resolve_current();
        };
        let Some(root) = self.config.repo_root.as_deref() else {
            tracing::debug!(class = "no_repo", "code graph not resolved");
            return Err(CodeError::NoSnapshot);
        };
        let sha = HeadSource::resolve_explicit(&self.git, root, rev).map_err(|e| {
            tracing::debug!(class = e.class(), "explicit commit not resolved");
            match e {
                FetchError::NotHex | FetchError::Git(GitError::Status(_)) => {
                    CodeError::CommitUnknown
                }
                FetchError::Git(_) => CodeError::NoSnapshot,
            }
        })?;
        // a database with no code yet has not indexed this commit either
        self.check_code_binding(root, CodeError::CommitNotIndexed)?;
        let sha = CommitSha::parse(&sha).ok_or(CodeError::CommitUnknown)?;
        match SqliteCodeReader::at(Arc::clone(&self.store), ViewName::Code(sha)) {
            Ok(reader) => {
                let reader = Arc::new(reader);
                Ok(Resolved {
                    r#ref: reader.snapshot_ref(true),
                    snapshot: reader.clone(),
                    reader,
                })
            }
            Err(ReadError::Unavailable) => Err(CodeError::CommitNotIndexed),
            Err(ReadError::TooNew) => Err(CodeError::SnapshotTooNew),
            Err(e) => Err(e.into()),
        }
    }

    /// For a bound service, whether the store's code was imported from the repository at
    /// `root`; an unbound one (a test or bench store) skips the check. `none` is the answer
    /// for a store that holds no code yet.
    ///
    /// # Errors
    /// [`CodeError::NoSnapshot`] when the id cannot be derived (no `codegraph.key` among
    /// them), no catalog is wired, or the store holds another repository's code; `none` when
    /// it holds none; [`CodeError::Read`] `codegraph_key` when the key fails the private-file
    /// checks; a `store` read failure by class.
    fn check_code_binding(&self, root: &Path, none: CodeError) -> Result<(), CodeError> {
        let Some(keys) = self.head.keys.as_deref() else {
            return Ok(());
        };
        let id = match self.head.repo_id.get() {
            Some(id) => id,
            None => match self.repo_id(root, keys) {
                Ok(id) => self.head.repo_id.get_or_init(|| id),
                Err(RepoIdError::KeyRefused(why)) => {
                    tracing::debug!(why, "codegraph key refused");
                    return Err(CodeError::Read {
                        class: "codegraph_key",
                    });
                }
                Err(e @ RepoIdError::Unknown(_)) => {
                    tracing::debug!(error = %e, "repository not identified; no snapshot");
                    return Err(CodeError::NoSnapshot);
                }
            },
        };
        let Some(catalog) = &self.catalog else {
            tracing::debug!(class = "unbound", "no catalog; no snapshot");
            return Err(CodeError::NoSnapshot);
        };
        match catalog.code_repository_is(id) {
            Ok(Some(true)) => Ok(()),
            Ok(None) => Err(none),
            Ok(Some(false)) => {
                tracing::debug!("code not of this repository");
                Err(CodeError::NoSnapshot)
            }
            Err(e) => {
                tracing::debug!(error = %e, "repository binding not read");
                Err(CodeError::Read { class: "store" })
            }
        }
    }
}
