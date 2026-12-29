//! The one git runner (spec 11 DEL-06, T19): every `git` process kaban starts goes through this
//! module, over [`crate::process::run`] (stage1-plan CG1.1). Local git only, never the network
//! (core-spec S8), and never a program the repository configures (U2 RU2-4).
//!
//! ```text
//!   GitRunner::run / live_commits        Exec::Path(program), InheritedFds::Tolerate,
//!     (serving: kaban-api, bench)          env GIT_INTERNAL + LC_ALL=C + carried PATH, HOME
//!   GitRunner::fixture                   as run, env FIXTURE_INTERNAL (fixed dates, no user
//!     (bench fixture commits)              configuration) + LC_ALL=C + carried PATH
//!   query(exec, fds, root, args)         the caller's admitted Exec (kaban-index: the fixed
//!   blob(exec, fds, root, commit, path)    candidates, Darwin recheck), env QUERY_INTERNAL +
//!     (strict: kaban-index)                LC_ALL=C (no PATH, no HOME); 10 s / 2 s deadlines
//!       ==> git --no-pager -C <root> -c core.fsmonitor=false -c core.hooksPath=/dev/null
//!               -c log.showSignature=false <args..>
//!       ==> process::run (own group, stdin null, 1 MiB stdout and stderr caps, group SIGKILL)
//!       <=  stdout bytes, or GitError::{Spawn, Timeout, Status, Output}
//! ```
//!
//! The group kill (R-C3.2-4) is what makes the join bounded: a wrapper that forked a grandchild
//! holding the pipe would otherwise keep the reader alive until that grandchild exits.
//!
//! Inherited descriptors (RG1-2): an MCP host that launches `kaban serve` may leave descriptors
//! without `FD_CLOEXEC` open in the server, and a `git` that cannot run would stop every
//! currency query, so the serving operations pass [`InheritedFds::Tolerate`] (a documented
//! narrowing of CG1.1 slice 5c for `git` alone); the strict operations take the caller's policy,
//! [`InheritedFds::Refuse`] in production.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::CommitSha;
use crate::process::{EnvAllowlist, Exec, InheritedFds, KillReason, ProcessError, Spec};
use crate::process::{GIT_INTERNAL, TrustedInternal};

/// The fixed locations a strict caller admits git from (U2 RU2-4; the S5.2 handle rule, as the
/// `unshare` wrapper): never the caller's `PATH`. The admission itself stays with the caller.
pub const GIT_CANDIDATES: [&str; 3] = ["/usr/bin/git", "/bin/git", "/usr/local/bin/git"];

/// The configuration every invocation carries on the command line (it wins over every file):
/// no pager, no fsmonitor command, no hooks, no signature verification by an external program.
const OVERRIDES: [&str; 7] = [
    "--no-pager",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "log.showSignature=false",
];

/// Output the runner refuses to read past, per stream (a pathological repository, not a kaban
/// failure).
const MAX_OUTPUT: usize = 1024 * 1024;

/// The serving teardown budget after the group was killed (reap, reader threads).
const SERVE_JOIN_BOUND: Duration = Duration::from_millis(25);

/// The strict teardown budget.
const STRICT_JOIN_BOUND: Duration = Duration::from_secs(2);

/// Deadline of one strict metadata query.
const QUERY_DEADLINE: Duration = Duration::from_secs(10);

/// Deadline of one strict blob read (CG8.2): a blob that cannot be streamed in this time is
/// skipped by the caller, the run continues.
const BLOB_DEADLINE: Duration = Duration::from_secs(2);

/// The constants of a strict query: no system and no global configuration (the repository's own
/// configuration is still read, with every execution-capable key overridden on the command
/// line), no optional locks, no terminal prompt, no lazy fetch of a missing object and no
/// transport at all (an empty protocol allowlist).
const QUERY_INTERNAL: TrustedInternal = TrustedInternal(&[
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_ALLOW_PROTOCOL", ""),
]);

/// The fixed author and committer date of a bench fixture commit: the fixture history is
/// identical on every run.
const FIXTURE_DATE: &str = "2026-10-26T08:16:02Z";

/// The constants of a bench fixture command: [`FIXTURE_DATE`] for both dates, no system and no
/// global configuration, no optional locks, no terminal prompt.
const FIXTURE_INTERNAL: TrustedInternal = TrustedInternal(&[
    ("GIT_AUTHOR_DATE", FIXTURE_DATE),
    ("GIT_COMMITTER_DATE", FIXTURE_DATE),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
]);

/// Why a git invocation produced nothing usable. Messages name the failure class only.
#[derive(Debug, Error)]
pub enum GitError {
    /// `git` could not be started (a refused environment, an inherited descriptor under
    /// [`InheritedFds::Refuse`], a failed spawn).
    #[error("git could not be started")]
    Spawn(#[source] ProcessError),
    /// The deadline passed; the process group was killed.
    #[error("git timed out after {0:?}")]
    Timeout(Duration),
    /// Non-zero exit status.
    #[error("git exited with status {0}")]
    Status(i32),
    /// The output exceeded a cap, the status was not reaped, or text output was not UTF-8.
    #[error("git output unusable")]
    Output,
}

/// The serving runner: `program` (configurable so tests can point at a wrapper script) run
/// with `-C <root>`, a clean environment and `timeout`, in its own process group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRunner {
    /// The executable (`git` on `PATH` by default).
    pub program: PathBuf,
    /// Hard deadline for one invocation.
    pub timeout: Duration,
}

impl Default for GitRunner {
    /// `git` with the 200 ms deadline (core-spec F14, core-plan C3.2).
    fn default() -> Self {
        Self {
            program: PathBuf::from("git"),
            timeout: Duration::from_millis(200),
        }
    }
}

impl GitRunner {
    /// Run `git <args>` in `root` and return its stdout.
    ///
    /// # Errors
    /// [`GitError`] by failure class; stderr is discarded. Non-UTF-8 output is
    /// [`GitError::Output`].
    pub fn run(&self, root: &Path, args: &[&str]) -> Result<String, GitError> {
        let mut env = EnvAllowlist::with_trusted(GIT_INTERNAL);
        env.insert("LC_ALL", "C").map_err(GitError::Spawn)?;
        // git needs `PATH` and `HOME` here: the serving git is the user's own
        env.carry("PATH").map_err(GitError::Spawn)?;
        env.carry("HOME").map_err(GitError::Spawn)?;
        self.text(env, root, args)
    }

    /// Run `git <args>` in `root` as a bench fixture command (M3-22): author and committer
    /// dates fixed, no system or global configuration, no `HOME`.
    ///
    /// # Errors
    /// As [`GitRunner::run`].
    pub fn fixture(&self, root: &Path, args: &[&str]) -> Result<String, GitError> {
        let mut env = EnvAllowlist::with_trusted(FIXTURE_INTERNAL);
        env.insert("LC_ALL", "C").map_err(GitError::Spawn)?;
        env.carry("PATH").map_err(GitError::Spawn)?;
        self.text(env, root, args)
    }

    /// One serving invocation under `env`, its stdout as UTF-8.
    fn text(&self, env: EnvAllowlist, root: &Path, args: &[&str]) -> Result<String, GitError> {
        let bytes = invoke(
            Exec::Path(self.program.clone()),
            InheritedFds::Tolerate,
            env,
            root,
            args,
            (self.timeout, SERVE_JOIN_BOUND),
        )?;
        String::from_utf8(bytes).map_err(|_| GitError::Output)
    }

    /// The git-live commits of the repository at `root` (Q7), sorted and deduplicated: every
    /// ref's commit, an annotated tag peeled to the commit it names, and each worktree's
    /// `HEAD`. Compaction keeps their views.
    ///
    /// # Errors
    /// [`GitError`] of either enumeration, [`GitError::Output`] for an id that is not a
    /// 40-hex commit or an incomplete worktree listing: the caller skips retention, never
    /// treats the set as empty.
    pub fn live_commits(&self, root: &Path) -> Result<Vec<CommitSha>, GitError> {
        // `%(*objectname)` is the peeled commit of an annotated tag, empty for any other ref
        let refs = self.run(
            root,
            &["for-each-ref", "--format=%(objectname) %(*objectname)"],
        )?;
        let listing = self.run(root, &["worktree", "list", "--porcelain"])?;
        let heads = worktree_heads(&listing)?;
        let refs = refs.lines().filter_map(|l| l.split_whitespace().last());
        // an id this build cannot name (a SHA-256 repository) fails the set, never shrinks it
        let mut live = refs
            .chain(heads)
            .map(|id| CommitSha::parse(id).ok_or(GitError::Output))
            .collect::<Result<Vec<_>, _>>()?;
        live.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        live.dedup();
        Ok(live)
    }
}

/// A strict metadata query: `git <args>` in `root` through the caller's admitted `exec` (passed
/// on every call, so a Darwin caller rechecks right before this spawn) under `inherited_fds`,
/// with the [`QUERY_INTERNAL`] environment and `LC_ALL=C` only, and a 10 s deadline.
///
/// # Errors
/// [`GitError::Spawn`] (the refusal kept as its [`ProcessError`]), [`GitError::Timeout`],
/// [`GitError::Status`], [`GitError::Output`] (a cap, or output that is not UTF-8).
pub fn query(
    exec: Exec,
    inherited_fds: InheritedFds,
    root: &Path,
    args: &[&str],
) -> Result<String, GitError> {
    let bytes = invoke(
        exec,
        inherited_fds,
        query_env()?,
        root,
        args,
        (QUERY_DEADLINE, STRICT_JOIN_BOUND),
    )?;
    String::from_utf8(bytes).map_err(|_| GitError::Output)
}

/// The raw bytes of the blob at `path` in `commit` (`git cat-file blob <commit>:<path>`, never
/// the working tree, no textconv), as [`query`] with a 2 s deadline. The caller decides about
/// UTF-8.
///
/// # Errors
/// As [`query`]; any failure but a spawn means the blob is skipped.
pub fn blob(
    exec: Exec,
    inherited_fds: InheritedFds,
    root: &Path,
    commit: &str,
    path: &str,
) -> Result<Vec<u8>, GitError> {
    invoke(
        exec,
        inherited_fds,
        query_env()?,
        root,
        &["cat-file", "blob", &format!("{commit}:{path}")],
        (BLOB_DEADLINE, STRICT_JOIN_BOUND),
    )
}

/// The whole environment of a strict invocation: [`QUERY_INTERNAL`] and `LC_ALL=C`; neither the
/// caller's `PATH` nor `HOME` (git finds no user configuration and no helper through them).
fn query_env() -> Result<EnvAllowlist, GitError> {
    let mut env = EnvAllowlist::with_trusted(QUERY_INTERNAL);
    env.insert("LC_ALL", "C").map_err(GitError::Spawn)?;
    Ok(env)
}

/// One bounded git process: `exec` with [`OVERRIDES`], `-C root` and `args` under exactly
/// `env`, stdin null, both streams capped at [`MAX_OUTPUT`], the group killed past `deadline`
/// and torn down within `join_bound`; the working directory stays the caller's so a missing
/// root is git's failure. Stdout comes back raw, stderr is never read.
fn invoke(
    exec: Exec,
    inherited_fds: InheritedFds,
    env: EnvAllowlist,
    root: &Path,
    args: &[&str],
    (deadline, join_bound): (Duration, Duration),
) -> Result<Vec<u8>, GitError> {
    let mut command_line: Vec<OsString> = OVERRIDES.iter().map(OsString::from).collect();
    command_line.extend([OsString::from("-C"), root.as_os_str().to_owned()]);
    command_line.extend(args.iter().map(OsString::from));
    let outcome = crate::process::run(Spec {
        exec,
        args: command_line,
        cwd: Path::new("."),
        env,
        deadline,
        stdout_cap: MAX_OUTPUT,
        stderr_cap: MAX_OUTPUT,
        monitors: Vec::new(),
        join_bound,
        inherited_fds,
    })
    .map_err(GitError::Spawn)?;
    match outcome.killed {
        Some(KillReason::Deadline) => return Err(GitError::Timeout(deadline)),
        Some(KillReason::OutputCap { .. } | KillReason::Monitor { .. }) => {
            return Err(GitError::Output);
        }
        None => {}
    }
    let status = outcome.status.ok_or(GitError::Output)?;
    if !status.success() {
        return Err(GitError::Status(status.code().unwrap_or(-1)));
    }
    Ok(outcome.stdout)
}

/// The `HEAD` of every record of `git worktree list --porcelain` (blank-line separated, each
/// opening with `worktree <path>`). A listing without records, or a record that names neither
/// a `HEAD` nor `bare`, is an enumeration git did not finish: [`GitError::Output`].
fn worktree_heads(listing: &str) -> Result<Vec<&str>, GitError> {
    let records: Vec<&str> = listing
        .split("\n\n")
        .filter(|r| !r.trim().is_empty())
        .collect();
    if records.is_empty() {
        return Err(GitError::Output);
    }
    let mut heads = Vec::with_capacity(records.len());
    for record in records {
        if !record.starts_with("worktree ") {
            return Err(GitError::Output);
        }
        match record.lines().find_map(|l| l.strip_prefix("HEAD ")) {
            Some(head) => heads.push(head),
            None if record.lines().any(|l| l == "bare") => {}
            None => return Err(GitError::Output),
        }
    }
    Ok(heads)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: failures are the assertion

    use super::*;

    /// A scratch directory removed on drop (test-fixture-raii).
    struct Rm(PathBuf);

    impl Drop for Rm {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Rm {
        let dir = std::env::temp_dir().join(format!(
            "kaban-git-{name}-{}-{}",
            std::process::id(),
            crate::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Rm(dir)
    }

    /// An executable `/bin/sh` script at `dir/name`.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        path
    }

    /// The child's environment as `env` prints it, sorted, without the shell's own `PWD`.
    fn seen(out: &str) -> Vec<&str> {
        let mut seen: Vec<&str> = out.lines().filter(|l| !l.starts_with("PWD=")).collect();
        seen.sort_unstable();
        seen
    }

    /// RV-1, presence direction: the serving child sees the two internal Git keys, `LC_ALL=C`,
    /// the carried `PATH` and `HOME`, and nothing else (a caller `GIT_*` variable in this
    /// process never reaches it).
    #[test]
    fn env_allowlist_internal_git_keys_present() {
        let dir = scratch("serve-env");
        let git = GitRunner {
            program: script(&dir.0, "env-git.sh", "exec env\n"),
            timeout: Duration::from_secs(5),
        };
        let out = git.run(&dir.0, &["status"]).unwrap();
        let path = std::env::var("PATH").unwrap();
        let home = std::env::var("HOME").unwrap();
        let mut expected = vec![
            "GIT_OPTIONAL_LOCKS=0".to_owned(),
            "GIT_TERMINAL_PROMPT=0".to_owned(),
            format!("HOME={home}"),
            "LC_ALL=C".to_owned(),
            format!("PATH={path}"),
        ];
        expected.sort_unstable();
        assert_eq!(seen(&out), expected);
    }

    /// A strict query's child sees only the query constants and `LC_ALL=C`: no `PATH`, no
    /// `HOME`, no user or system configuration, no lazy fetch and an empty protocol allowlist,
    /// so a missing object can never become a transport.
    #[test]
    fn a_strict_query_sees_no_caller_environment_and_no_transport() {
        let dir = scratch("strict-env");
        let exec = Exec::Path(script(&dir.0, "env-git.sh", "exec env\n"));
        let out = query(exec, InheritedFds::Tolerate, &dir.0, &["status"]).unwrap();
        assert_eq!(
            seen(&out),
            [
                "GIT_ALLOW_PROTOCOL=",
                "GIT_CONFIG_GLOBAL=/dev/null",
                "GIT_CONFIG_NOSYSTEM=1",
                "GIT_NO_LAZY_FETCH=1",
                "GIT_OPTIONAL_LOCKS=0",
                "GIT_TERMINAL_PROMPT=0",
                "LC_ALL=C",
            ]
        );
    }

    /// A repository that sets `log.showSignature` and its own `gpg.program` never gets that
    /// program run by a serving `log` over a signed commit (the commit carries a forged
    /// signature header; any verification would run the program).
    #[test]
    fn a_repository_configured_signature_program_never_runs() {
        let dir = scratch("gpg");
        let repo = dir.0.join("repo");
        let marker = dir.0.join("gpg-ran");
        let gpg = script(
            &dir.0,
            "gpg.sh",
            &format!("echo ran >> '{}'\nexit 1\n", marker.display()),
        );
        let fixture = GitRunner {
            timeout: Duration::from_secs(10),
            ..GitRunner::default()
        };
        std::fs::create_dir_all(&repo).unwrap();
        fixture.fixture(&repo, &["init", "-q"]).unwrap();
        fixture
            .fixture(
                &repo,
                &[
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "one",
                ],
            )
            .unwrap();
        let commit = fixture
            .fixture(&repo, &["cat-file", "commit", "HEAD"])
            .unwrap();
        let signed = commit.replacen(
            "\n\n",
            "\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n AAAA\n -----END PGP SIGNATURE-----\n\n",
            1,
        );
        std::fs::write(dir.0.join("signed"), signed).unwrap();
        let signed_path = dir.0.join("signed");
        let id = fixture
            .fixture(
                &repo,
                &[
                    "hash-object",
                    "-t",
                    "commit",
                    "-w",
                    signed_path.to_str().unwrap(),
                ],
            )
            .unwrap();
        fixture
            .fixture(&repo, &["update-ref", "HEAD", id.trim()])
            .unwrap();
        fixture
            .fixture(&repo, &["config", "log.showSignature", "true"])
            .unwrap();
        fixture
            .fixture(&repo, &["config", "gpg.program", gpg.to_str().unwrap()])
            .unwrap();
        let logged = fixture.run(&repo, &["log", "-1", "--format=%H"]);
        assert!(!marker.exists(), "the repository's gpg.program ran");
        assert_eq!(logged.unwrap().trim(), id.trim());
    }
}
