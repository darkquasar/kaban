//! The `kaban-index` side of repository identity (stage1-plan CG4.1; stage1-spec G1-S6, §4.1):
//! the two git calls through the git runner, the key file through
//! `kaban_policy::open_or_create_key`, the content gate over the canonical path before
//! `repo_id`, and the admission of the per-repository data directory
//! `<KABAN_HOME>/codegraph/<repo-id>` as a validated handle (0700, owned by the user, reached by
//! the symlink-refusing walk) that every later open goes through (U1 residual 1).
//!
//! ```text
//!   trusted_git() ==> Exec::Handle(kaban_core::git::GIT_CANDIDATES: the handle rule; Darwin:
//!                     admission and recheck), once per invocation
//!   kaban_core::git::{query, blob}(exec, InheritedFds::Refuse, ..) ==> the strict git runner
//!   resolve(repo) ==> git rev-parse --git-common-dir ==> identity::resolve_common_dir
//!                 ==> git rev-list --max-parents=0 HEAD ==> identity::root_commits
//!                 ==> Resolved { identity, handle, canonical_common_dir, canonical_repo }
//!   repo_id_gated(policy, key, canonical) ==> Ok(id) | Err(RepoPathRefused)   (exit 4)
//!   derived_workspace(policy, root) ==> Ok(root's name) | Err(RepoPathRefused)  (exit 4)
//!   admit_repo_dir(home, id) ==> AdmittedDir (DirHandle + path), created 0700 when missing
//! ```
//!
//! Git is a metadata oracle here, never a tool the repository may configure (U2 RU2-4): the
//! executable comes from the fixed candidate list through the wrapper handle rule (a regular
//! ELF file owned by root or the user, writable by neither group nor other, executed through
//! the handle), the caller's `PATH` and `HOME` are not consulted, the system and global
//! configuration are not read, and every execution-capable key of the repository's own
//! configuration is overridden on the command line.

use std::path::{Path, PathBuf};

use kaban_codegraph::identity::{
    self, CommonDirHandle, DirHandle, IdentityError, RepoIdKey, RepoIdentity,
};
use kaban_core::git::{self as git_runner, GIT_CANDIDATES, GitError};
use kaban_core::process::{Exec, InheritedFds, ProcessError};
use kaban_policy::Policy;
use thiserror::Error;

/// Why the identity of a repository could not be established. Classes only.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IdentityCliError {
    /// `git` could not run (absent, refused environment, spawn failure); an inherited
    /// descriptor is named for what it is (G7): `git could not run: the kaban-index process
    /// inherited an open file descriptor (fd 9); close it in the caller`.
    #[error("git could not run: {}", git_cause(.0))]
    Git(#[source] ProcessError),
    /// `git` exited non-zero or was killed: not a repository, or no `HEAD`.
    #[error("not a git repository, or it has no commits")]
    NotARepository,
    /// A `git` output was not UTF-8.
    #[error("git output malformed")]
    GitOutput,
    /// The identity resolution refused (walk, worktree, roots).
    #[error(transparent)]
    Identity(#[from] IdentityError),
    /// The canonical common directory hit the content gate: `repo_path_refused` (exit 4);
    /// nothing is derived or persisted from the path.
    #[error("repo_path_refused")]
    RepoPathRefused,
    /// The key file could not be opened or created.
    #[error("codegraph key unavailable")]
    Key,
    /// The data directory for the repository could not be admitted (not 0700, not owned by the
    /// user, a symlink on its path).
    #[error("data directory refused ({0})")]
    DataDir(&'static str),
    /// `KABAN_HOME` and `HOME` are both unset.
    #[error("neither KABAN_HOME nor HOME is set")]
    NoHome,
    /// No git at a trusted location, or the one found is refused by the handle rule (not a
    /// regular ELF file owned by root or the user, or writable by group or other).
    #[error("git_untrusted")]
    GitUntrusted,
}

/// The class of a failed strict query: a refusal before the spawn keeps its cause, every other
/// failure (a non-zero exit, the deadline, the output cap, an unreaped status) means not a
/// repository or no `HEAD` (`trust_refused` on the CLI, `not_a_repository` in doctor). Output
/// that is not text is [`IdentityCliError::GitOutput`], decided by [`text`].
impl From<GitError> for IdentityCliError {
    fn from(e: GitError) -> Self {
        match e {
            GitError::Spawn(cause) => Self::Git(cause),
            GitError::Timeout(_) | GitError::Status(_) | GitError::Output => Self::NotARepository,
        }
    }
}

/// A strict query's stdout as text: [`IdentityCliError::GitOutput`] when it is not UTF-8.
fn text(stdout: Vec<u8>) -> Result<String, IdentityCliError> {
    String::from_utf8(stdout).map_err(|_| IdentityCliError::GitOutput)
}

/// The cause of a git refusal in plain words: the inherited descriptor is this process's
/// (the message says whose), the other causes keep their class text.
fn git_cause(e: &ProcessError) -> String {
    match e {
        ProcessError::InheritedFd { .. } => format!("the kaban-index process {e}"),
        ProcessError::Spawn(_) | ProcessError::Env(_) => e.to_string(),
    }
}

impl IdentityCliError {
    /// The exit code (§7): every refusal of this module is 4.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        4
    }
}

/// What `resolve` produced: the identity, the handle and the two canonical paths. The paths are
/// live values read at command time: shown only after the gate, never persisted.
#[derive(Debug)]
pub struct Resolved {
    /// The bound identity.
    pub identity: RepoIdentity,
    /// The common directory handle.
    pub handle: CommonDirHandle,
    /// The checkout directory handle (the symlink-refusing walk of the canonical repository
    /// path, U2 RU2-5): retained to the spawn, where the path must still lead to this object.
    pub repo_handle: DirHandle,
    /// The canonical common directory as a string (the `repo_id` input, gated first).
    pub canonical_common_dir: String,
    /// The canonical repository path.
    pub canonical_repo: PathBuf,
}

/// The pinned git handle: the first of [`GIT_CANDIDATES`] that exists decides (a refused one is
/// the error, as for the wrappers). Every strict git invocation of this crate admits it again
/// and passes it to `kaban_core::git::{query, blob}`, which add the overrides, the environment
/// (no `PATH`, no `HOME`), the deadlines and the caps.
///
/// # Errors
/// [`IdentityCliError::GitUntrusted`].
#[cfg(not(target_os = "macos"))]
pub fn trusted_git() -> Result<Exec, IdentityCliError> {
    let candidates: Vec<PathBuf> = GIT_CANDIDATES.iter().map(PathBuf::from).collect();
    let refs: Vec<&Path> = candidates.iter().map(PathBuf::as_path).collect();
    crate::isolate::wrapper::resolve_wrapper(&refs, None)
        .map(|w| w.exec)
        .map_err(|_| IdentityCliError::GitUntrusted)
}

/// Darwin uses the fixed candidates with native admission and pre-spawn revalidation (this
/// runs once per invocation, right before the spawn). Never consult the caller's `PATH`.
///
/// # Errors
/// [`IdentityCliError::GitUntrusted`].
#[cfg(target_os = "macos")]
pub fn trusted_git() -> Result<Exec, IdentityCliError> {
    for candidate in GIT_CANDIDATES {
        let path = Path::new(candidate);
        if !path
            .try_exists()
            .map_err(|_| IdentityCliError::GitUntrusted)?
        {
            continue;
        }
        let tool = crate::tools::admit_executable(path, &[])
            .map_err(|_| IdentityCliError::GitUntrusted)?;
        crate::tools::recheck(&tool).map_err(|_| IdentityCliError::GitUntrusted)?;
        return Ok(Exec::Path(tool.path));
    }
    Err(IdentityCliError::GitUntrusted)
}

/// Resolve the identity of the repository at `repo` (G1-S6): canonical walk, common directory
/// through git, `(dev, ino, btime)` of the handle, sorted root commits, worktree reciprocity.
///
/// # Errors
/// The classes of [`IdentityCliError`]; `NoCommits` surfaces as
/// `Identity(IdentityError::NoCommits)` with the fixed text "repository has no commits".
pub fn resolve(repo: &Path) -> Result<Resolved, IdentityCliError> {
    resolve_with(repo, InheritedFds::Refuse)
}

/// [`resolve`] with an explicit descriptor policy for its git calls: a library test launched
/// under `flock(1)` passes [`InheritedFds::Tolerate`]; production uses [`resolve`].
///
/// # Errors
/// As [`resolve`].
pub fn resolve_with(
    repo: &Path,
    inherited_fds: InheritedFds,
) -> Result<Resolved, IdentityCliError> {
    let canonical_repo = std::fs::canonicalize(repo).map_err(IdentityError::from)?;
    let repo_handle = identity::walk(&canonical_repo)?;
    let common_out = text(git_runner::query(
        trusted_git()?,
        inherited_fds,
        &canonical_repo,
        &["rev-parse", "--git-common-dir"],
    )?)?;
    let (handle, canonical_common) = identity::resolve_common_dir(&canonical_repo, &common_out)?;
    let roots_out = text(git_runner::query(
        trusted_git()?,
        inherited_fds,
        &canonical_repo,
        &["rev-list", "--max-parents=0", "HEAD"],
    )?)?;
    let root_commits = identity::root_commits(&roots_out)?;
    identity::worktree_reciprocal(&canonical_repo, &handle)?;
    let fs = identity::fs_identity(&handle)?;
    let canonical_common_dir = canonical_common
        .to_str()
        .ok_or(IdentityCliError::GitOutput)?
        .to_owned();
    Ok(Resolved {
        identity: RepoIdentity { fs, root_commits },
        handle,
        repo_handle,
        canonical_common_dir,
        canonical_repo,
    })
}

/// `$KABAN_HOME` or `~/.kaban`: the config, the keys and the per-repository data directories
/// (trust mark, run scratch). A commit's code graph is imported into the project database
/// (`index --db`, spec 11 T16), never stored here.
///
/// # Errors
/// [`IdentityCliError::NoHome`].
pub fn kaban_home() -> Result<PathBuf, IdentityCliError> {
    if let Some(h) = std::env::var_os("KABAN_HOME") {
        return Ok(PathBuf::from(h));
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".kaban"))
        .ok_or(IdentityCliError::NoHome)
}

/// The dedicated key `<home>/keys/codegraph.key` (OD-G1-2): created 0600 `O_EXCL` when absent.
///
/// # Errors
/// [`IdentityCliError::Key`].
pub fn open_key(home: &Path) -> Result<RepoIdKey, IdentityCliError> {
    let key = kaban_policy::open_or_create_key(&home.join("keys"), "codegraph")
        .map_err(|_| IdentityCliError::Key)?;
    Ok(RepoIdKey::new(*key))
}

/// Gate the canonical common directory, then derive `<repo-id>` (§4.1): any hit, reject or
/// redact class, is `repo_path_refused` and nothing is derived (RU2-15, OWN-75: a path kaban
/// would have to mask is not a path it keys on).
///
/// # Errors
/// [`IdentityCliError::RepoPathRefused`].
pub fn repo_id_gated(
    policy: &Policy,
    key: &RepoIdKey,
    canonical_common_dir: &str,
) -> Result<String, IdentityCliError> {
    let v = policy.scan(canonical_common_dir);
    if v.rejected || !v.hits.is_empty() {
        return Err(IdentityCliError::RepoPathRefused);
    }
    Ok(identity::repo_id(key, canonical_common_dir))
}

/// The workspace a repository root's name derives when none is named (`kaban`'s, `kaban-index`'s
/// and `git-index`'s rule): `None` for a root without a usable name. The name is a path
/// component stored in rows and ids, so it passes the gate the common directory does
/// ([`repo_id_gated`]): any hit is `repo_path_refused` and nothing is derived (a linked
/// worktree's name is not part of the common directory).
///
/// # Errors
/// [`IdentityCliError::RepoPathRefused`].
pub fn derived_workspace<'a>(
    policy: &Policy,
    root: &'a Path,
) -> Result<Option<&'a str>, IdentityCliError> {
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty());
    if name.is_some_and(|n| {
        let v = policy.scan(n);
        v.rejected || !v.hits.is_empty()
    }) {
        return Err(IdentityCliError::RepoPathRefused);
    }
    Ok(name)
}

/// The live path as `trust`, `status` and `doctor` show it: scanned, redact hits masked, a
/// reject hit replaced by the fixed marker. Never persisted.
#[must_use]
pub fn display_path(policy: &Policy, path: &Path) -> String {
    let text = path.to_string_lossy();
    let verdict = policy.scan(&text);
    if verdict.rejected {
        "[removed: repo_path]".to_owned()
    } else if verdict.redacted.is_empty() {
        text.into_owned()
    } else {
        verdict.redacted
    }
}

/// The admitted per-repository data directory: a walked handle plus its path (for messages
/// and for the names of files opened through the handle).
#[derive(Debug)]
pub struct AdmittedDir {
    /// The validated handle every open goes through.
    pub handle: DirHandle,
    /// `<home>/codegraph/<repo-id>`, canonical.
    pub path: PathBuf,
}

/// Create (0700) when missing and admit `<home>/codegraph/<repo-id>`: canonicalised, re-walked
/// component by component (a symlink anywhere refuses), owned by the invoking user, mode 0700.
///
/// # Errors
/// [`IdentityCliError::DataDir`] with `symlink`, `not_owner`, `mode`, `create`; the walk classes.
pub fn admit_repo_dir(home: &Path, repo_id: &str) -> Result<AdmittedDir, IdentityCliError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = home.join("codegraph").join(repo_id);
    // the parents must not be symlinks either: refuse before creating anything under them
    for ancestor in dir.ancestors().skip(1) {
        if ancestor
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(IdentityCliError::DataDir("symlink"));
        }
    }
    if dir
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(IdentityCliError::DataDir("symlink"));
    }
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|_| IdentityCliError::DataDir("create"))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| IdentityCliError::DataDir("create"))?;
    }
    let canonical = std::fs::canonicalize(&dir).map_err(IdentityError::from)?;
    if canonical != dir {
        return Err(IdentityCliError::DataDir("symlink"));
    }
    let handle = identity::walk(&canonical)?;
    let (uid, mode) = handle.owner_and_mode()?;
    if uid != rustix::process::geteuid().as_raw() {
        return Err(IdentityCliError::DataDir("not_owner"));
    }
    if mode & 0o077 != 0 {
        return Err(IdentityCliError::DataDir("mode"));
    }
    Ok(AdmittedDir {
        handle,
        path: canonical,
    })
}
