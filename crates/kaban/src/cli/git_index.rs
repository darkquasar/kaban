//! `kaban git-index [--repo PATH] <REV_RANGE>` (spec 11 T19, GIT-01): every commit of a
//! revision range becomes `Commit` and `Hunk` rows through the `git_history` producer. Git is
//! admitted by kaban-index's strict admission before every invocation, and the repository is
//! keyed by the id its code imports carry, so each hunk resolves to the symbols of its
//! commit's `code@<sha>` view. The report (shas and counts only) is the one JSON document.
//!
//! ```text
//!   identity_cli::resolve(repo) => repo_id_gated(policy, key, common dir)
//!   index_history(store, policy, {root, repo_id, admit: trusted_git, Refuse}, range)
//!     => apply_batch per commit  =>  report on stdout
//! ```

use crate::Cli;
use crate::cli::compact;
use crate::cli::output::{self, EXIT_FAILURE, EXIT_INVALID, Format};
use kaban_core::process::InheritedFds;
use kaban_core::{Actor, WriteCtx};
use kaban_index::identity_cli;
use kaban_ingest::{HistoryRepo, IngestError, index_history};
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;

/// `git-index` arguments.
#[derive(clap::Args)]
pub(crate) struct Flags {
    /// The repository (default: the current directory)
    #[arg(long)]
    repo: Option<PathBuf>,
    /// The revision range, in git syntax (`A..B`, a single commit for its whole history)
    range: String,
}

/// Index `flags.range` of the repository into the bound database and print the report.
pub(crate) fn run(cli: Cli, flags: &Flags, format: Format) -> ExitCode {
    let policy = match super::load_policy(cli.policy.as_deref()) {
        Ok(policy) => policy,
        Err(code) => return code,
    };
    let Ok(repo) = flags.repo.clone().map_or_else(std::env::current_dir, Ok) else {
        output::print_error("error: git-index: the current directory cannot be read");
        return ExitCode::from(EXIT_INVALID);
    };
    // the id `kaban-index` imports this repository's code views under
    let located = identity_cli::resolve(&repo).and_then(|resolved| {
        let key = identity_cli::open_key(&identity_cli::kaban_home()?)?;
        let id = identity_cli::repo_id_gated(&policy, &key, &resolved.canonical_common_dir)?;
        Ok((resolved.canonical_repo, id))
    });
    let (root, repo_id) = match located {
        Ok(located) => located,
        Err(e) => {
            output::print_failure(&format_args!("git-index: {e}"));
            return ExitCode::from(e.exit_code());
        }
    };
    let api = match super::open_service(cli) {
        Ok(api) => api,
        Err(code) => return code,
    };
    let admit = || identity_cli::trusted_git().ok();
    let history = HistoryRepo {
        root: &root,
        repo_id: &repo_id,
        admit: &admit,
        inherited_fds: InheritedFds::Refuse,
    };
    let ctx = WriteCtx::new(api.workspace().clone(), Actor::Agent);
    let code = match index_history(api.store(), &policy, &history, &flags.range, &ctx) {
        Ok(report) => {
            let failed: Vec<_> = report
                .failed
                .iter()
                .map(|(sha, class)| json!([sha, class]))
                .collect();
            let doc = json!({
                "commits": report.commits,
                "hunks": report.hunks,
                "paths_refused": report.paths_refused,
                "without_view": report.without_view,
                "failed": failed,
            });
            if output::print_json(&doc, format).is_ok() {
                ExitCode::SUCCESS
            } else {
                output::print_error(output::SERIALIZATION_FAILED);
                ExitCode::from(EXIT_FAILURE)
            }
        }
        Err(e) => {
            output::print_failure(&format_args!("git-index: {e}"));
            ExitCode::from(match &e {
                IngestError::Store(e) => output::store_exit_code(e),
                IngestError::History(_) => EXIT_INVALID,
                _ => EXIT_FAILURE,
            })
        }
    };
    compact::after_ack(&api, code)
}
