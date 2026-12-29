//! The one git runner (spec 11 DEL-06, T19): every `git` process kaban starts goes through this
//! module, over [`crate::process::run`] (stage1-plan CG1.1). Local git only, never the network
//! (core-spec S8), and never a program the repository configures (U2 RU2-4).
//!
//! ```text
//!   GitRunner::run / live_commits        Exec::Path(program), InheritedFds::Tolerate,
//!     (serving: kaban-api)                 env SERVE_INTERNAL (no lazy fetch, no transport) +
//!                                          LC_ALL=C + carried PATH, HOME; stderr discarded
//!   GitRunner::bench                     as run through /bin/sh, which first closes inherited
//!     (bench clone, checkout)              descriptors; env BENCH_INTERNAL (`file` transport)
//!   GitRunner::fixture                   as run, env FIXTURE_INTERNAL (fixed dates, no user
//!     (bench fixture commits)              configuration) + LC_ALL=C + carried PATH
//!   query(exec, fds, root, args)         the caller's admitted Exec (kaban-index: the fixed
//!   blob(exec, fds, root, commit, path)    candidates, Darwin recheck), env QUERY_INTERNAL +
//!     (strict: kaban-index)                LC_ALL=C (no PATH, no HOME); 10 s / 2 s deadlines;
//!                                          started in <root>; stderr capped
//!       ==> git --no-pager -c core.fsmonitor=false -c core.hooksPath=/dev/null
//!               -c log.showSignature=false [-C <root>, serving] <args..>
//!       ==> process::run (own group, stdin null, 1 MiB stdout cap, group SIGKILL)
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
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::CommitSha;
use crate::process::TrustedInternal;
use crate::process::{EnvAllowlist, Exec, InheritedFds, KillReason, ProcessError, Spec};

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

/// The constants of a serving command: no optional locks, no terminal prompt, no lazy fetch of
/// a missing object and no transport at all (an empty protocol allowlist): a query over a
/// checkout never reaches the network (core-spec S8).
const SERVE_INTERNAL: TrustedInternal = TrustedInternal(&[
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_ALLOW_PROTOCOL", ""),
]);

/// The constants of a bench command: as [`SERVE_INTERNAL`] with the local `file` transport
/// alone allowed (the bench clones a local repository, never a remote one).
const BENCH_INTERNAL: TrustedInternal = TrustedInternal(&[
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_ALLOW_PROTOCOL", "file"),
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
    /// The output exceeded a cap, the status was not reaped, or serving text output was not
    /// UTF-8.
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
        self.text(serving_env(SERVE_INTERNAL)?, root, args, false)
    }

    /// Run `git <args>` in `root` for a bench (`kaban bench code`): as [`GitRunner::run`], but
    /// started through `/bin/sh`, which first closes every descriptor this process holds
    /// without `FD_CLOEXEC` (a launcher's lock never reaches git or a helper), and with the
    /// local `file` transport allowed so a local repository can be cloned.
    ///
    /// # Errors
    /// As [`GitRunner::run`].
    pub fn bench(&self, root: &Path, args: &[&str]) -> Result<String, GitError> {
        self.text(serving_env(BENCH_INTERNAL)?, root, args, true)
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
        self.text(env, root, args, false)
    }

    /// One serving invocation under `env`, its stdout as UTF-8.
    fn text(
        &self,
        env: EnvAllowlist,
        root: &Path,
        args: &[&str],
        close_inherited: bool,
    ) -> Result<String, GitError> {
        let form = Form::Serving {
            program: self.program.clone(),
            close_inherited,
        };
        let bytes = invoke(form, env, root, args, (self.timeout, SERVE_JOIN_BOUND))?;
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
/// with the [`QUERY_INTERNAL`] environment and `LC_ALL=C` only, and a 10 s deadline. Stdout
/// comes back raw: the caller decides about UTF-8 (and names its own class for it).
///
/// # Errors
/// [`GitError::Spawn`] (the refusal kept as its [`ProcessError`], a missing `root` included),
/// [`GitError::Timeout`], [`GitError::Status`], [`GitError::Output`] (a cap, an unreaped
/// status).
pub fn query(
    exec: Exec,
    inherited_fds: InheritedFds,
    root: &Path,
    args: &[&str],
) -> Result<Vec<u8>, GitError> {
    invoke(
        Form::Strict {
            exec,
            inherited_fds,
        },
        query_env()?,
        root,
        args,
        (QUERY_DEADLINE, STRICT_JOIN_BOUND),
    )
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
        Form::Strict {
            exec,
            inherited_fds,
        },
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

/// The serving `env`: the `internal` constants, `LC_ALL=C` and the caller's `PATH` and `HOME`
/// (the serving git is the user's own).
fn serving_env(internal: TrustedInternal) -> Result<EnvAllowlist, GitError> {
    let mut env = EnvAllowlist::with_trusted(internal);
    env.insert("LC_ALL", "C").map_err(GitError::Spawn)?;
    env.carry("PATH").map_err(GitError::Spawn)?;
    env.carry("HOME").map_err(GitError::Spawn)?;
    Ok(env)
}

/// How [`invoke`] starts git.
enum Form {
    /// `program` with `-C <root>` from the caller's working directory (a missing root is git's
    /// failure), inherited descriptors tolerated, stderr discarded unread. `close_inherited`
    /// starts it through `/bin/sh`, which first closes every descriptor this process holds
    /// without `FD_CLOEXEC`.
    Serving {
        program: PathBuf,
        close_inherited: bool,
    },
    /// The caller's admitted `exec` under its descriptor policy, started in `root` (a missing
    /// root is a spawn failure), stderr capped as stdout.
    Strict {
        exec: Exec,
        inherited_fds: InheritedFds,
    },
}

/// One bounded git process in `form`: [`OVERRIDES`] then `args` under exactly `env`, stdin
/// null, stdout capped at [`MAX_OUTPUT`], the group killed past `deadline` and torn down within
/// `join_bound`. Stdout comes back raw, stderr is never read.
fn invoke(
    form: Form,
    env: EnvAllowlist,
    root: &Path,
    args: &[&str],
    (deadline, join_bound): (Duration, Duration),
) -> Result<Vec<u8>, GitError> {
    let overrides = || OVERRIDES.iter().map(OsString::from);
    let (exec, mut command_line, cwd, stderr_cap, inherited_fds) = match form {
        Form::Serving {
            program,
            close_inherited,
        } => {
            let mut line = Vec::new();
            let exec = if close_inherited {
                line.extend([
                    OsString::from("-c"),
                    OsString::from(closing_script()?),
                    program.into_os_string(),
                ]);
                Exec::Path(PathBuf::from("/bin/sh"))
            } else {
                Exec::Path(program)
            };
            line.extend(overrides());
            line.extend([OsString::from("-C"), root.as_os_str().to_owned()]);
            (exec, line, Path::new("."), 0, InheritedFds::Tolerate)
        }
        Form::Strict {
            exec,
            inherited_fds,
        } => (exec, overrides().collect(), root, MAX_OUTPUT, inherited_fds),
    };
    command_line.extend(args.iter().map(OsString::from));
    let outcome = crate::process::run(Spec {
        exec,
        args: command_line,
        cwd,
        env,
        deadline,
        stdout_cap: MAX_OUTPUT,
        stderr_cap,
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

/// The `/bin/sh -c` script of [`Form::Serving`] with `close_inherited`: close every descriptor
/// this process holds without `FD_CLOEXEC`, then exec `$0` (the git program) with the rest.
/// A POSIX shell parses single-digit redirections only: a descriptor from 10 up makes the
/// script fail (exit 127), so git never starts with it (fail closed, as before T19).
fn closing_script() -> Result<String, GitError> {
    let fds =
        crate::process::inheritable_fds().map_err(|e| GitError::Spawn(ProcessError::Spawn(e)))?;
    let mut script = String::from("exec");
    for fd in fds {
        let _ = write!(script, " {fd}>&-");
    }
    script.push_str("\nexec \"$0\" \"$@\"\n");
    Ok(script)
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

    /// The child's environment as `env` prints it, sorted, without the variables `/bin/sh` adds
    /// itself (`PWD`, `OLDPWD`, `SHLVL`, `_`; as the index runner test).
    fn seen(out: &str) -> Vec<&str> {
        let shell = ["PWD=", "OLDPWD=", "SHLVL=", "_="];
        let mut seen: Vec<&str> = out
            .lines()
            .filter(|l| !shell.iter().any(|s| l.starts_with(s)))
            .collect();
        seen.sort_unstable();
        seen
    }

    /// RV-1, presence direction: the serving child sees the internal Git keys (no lazy fetch,
    /// no transport), `LC_ALL=C`, the carried `PATH` and `HOME`, and nothing else (a caller
    /// `GIT_*` variable in this process never reaches it).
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
            "GIT_ALLOW_PROTOCOL=".to_owned(),
            "GIT_NO_LAZY_FETCH=1".to_owned(),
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
        let out = String::from_utf8(out).unwrap();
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

    /// A serving command that succeeds while writing more than the output cap to stderr still
    /// answers: serving git never reads stderr.
    #[test]
    fn a_serving_command_with_loud_stderr_still_answers() {
        let dir = scratch("loud");
        let body = format!("head -c {} /dev/zero >&2\necho ok\n", MAX_OUTPUT + 1);
        let git = GitRunner {
            program: script(&dir.0, "loud-git.sh", &body),
            timeout: Duration::from_secs(5),
        };
        assert_eq!(git.run(&dir.0, &["status"]).unwrap(), "ok\n");
    }

    /// A bench invocation closes the descriptors this process holds without `FD_CLOEXEC` (a
    /// launcher's lock) before git starts: git never inherits one.
    #[test]
    fn a_bench_invocation_closes_inherited_descriptors() {
        use std::os::fd::AsRawFd;
        let dir = scratch("bench-fds");
        let path = dir.0.join("held");
        std::fs::write(&path, "lock").unwrap();
        let held = std::fs::File::open(&path).unwrap();
        // a single-digit descriptor: `/bin/sh` (dash) parses redirections of 0-9 only
        let leaked = std::fs::File::from(rustix::io::fcntl_dupfd_cloexec(&held, 3).unwrap());
        rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty()).unwrap();
        let fd = leaked.as_raw_fd();
        // probe that one descriptor: a listing such as Darwin `ls /dev/fd` opens its own
        // descriptors, which reuse the closed number
        let probe = format!("if (: >&{fd}) 2>/dev/null; then echo open; else echo closed; fi\n");
        let git = GitRunner {
            program: script(&dir.0, "fds-git.sh", &probe),
            timeout: Duration::from_secs(5),
        };
        let out = git.bench(&dir.0, &["status"]).unwrap();
        assert_eq!(out, "closed\n", "git inherited fd {fd}");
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
