//! `kaban bench git --repo <checkout> --range <REV_RANGE>` (spec 11 T19 Step 5; GIT-01 to
//! GIT-04): every commit of the range gets its code view from the real producer (untimed),
//! then `kaban git-index` over that one commit, timed per commit against GIT-03's 0.5 s
//! (excluding the SCIP indexer). After the last commit the store is read for S5's counts, the
//! enclosing-range resolution of in-view Rust hunks (GIT-04) and S5's hand-checked `intro` and
//! `blame` answers (GIT-02). The numbers are one-off evidence; a miss is reported, never a
//! failure.
//!
//! ```text
//!   --repo R ==> git clone (scratch; R is never touched), kaban-index trust
//!   rev-list --topo-order --reverse <range>; per commit C, oldest first:
//!        git checkout --detach C;  kaban-index index --db P     (code@C, untimed)
//!        kaban git-index --db P --repo checkout C^!             (timed: process wall)
//!   fixed : kaban git-index over an empty range (the call boundary's own cost)
//!   read P: nodes by label, edges by rel (main); per commit at code@C: Rust hunks, those in a
//!           file of the view, those touching a non-module symbol; distinct symbols touched
//!           or mentioned; S5's questions through KabanApi::{intro, blame}
//!   ==> one stderr line per commit; one JSONL line per commit, then the summary (also
//!       printed); exit 1 when a commit fails to index
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// The git checkout whose history is indexed (cloned first, never modified)
    #[arg(long)]
    repo: PathBuf,
    /// The revision range, in git syntax (`A..B`)
    #[arg(long)]
    range: String,
    /// Where to write the measurement as JSONL
    #[arg(long, default_value = "git.jsonl")]
    out: PathBuf,
}

/// Without the benchmark feature, refuse with the same exit as the other catalog benchmarks.
#[cfg(not(feature = "bench"))]
pub(crate) fn run(args: &Args) -> ExitCode {
    let _ = (&args.repo, &args.range, &args.out);
    crate::cli::stubs::not_available("bench git", "feature bench")
}

#[cfg(feature = "bench")]
pub(crate) fn run(args: &Args) -> ExitCode {
    imp::run(args).unwrap_or_else(|err| {
        crate::cli::output::print_failure(&format!("{err:#}"));
        ExitCode::FAILURE
    })
}

#[cfg(feature = "bench")]
mod imp {
    use super::Args;
    use crate::bench::code::imp::Children;
    use crate::bench::report::{machine_profile, raw_series};
    use crate::cli::output::print_error;
    use anyhow::{Context, Result, ensure};
    use kaban_api::{ApiConfig, HistoryRequest, HistoryResponse, KabanApi, SymbolSelector};
    use kaban_codegraph::{CodeGraphReader, ReadError, SqliteCodeReader};
    use kaban_core::{
        CommitSha, GraphStore, MemoryStore, NodeId, QueryLimits, RowSet, SqlValue, Statement,
        ViewName, WorkspaceId,
    };
    use kaban_policy::Policy;
    use kaban_store_sqlite::SqliteStore;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::Path;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// GIT-03: one commit indexed in at most 0.5 s, the SCIP indexer excluded.
    const TARGET_MS: f64 = 500.0;
    const GIT_INDEX_DEADLINE: Duration = Duration::from_mins(10);
    /// S5's hand-checked questions (GIT-02; `08-S5-git-history.md`, checked against `git log
    /// -S` and `git blame`): the tool, a function name or a 1-based `path:line` (as `git
    /// blame`), the commit the target resolves at and the expected commits (short shas; none:
    /// code the Linux indexing host cannot see, cfg-gated or feature-gated).
    const S5_QUESTIONS: [(&str, &str, &str, &[&str]); 7] = [
        (
            "intro",
            "go_and_typescript_snapshots_support_public_queries",
            "a0c87de",
            &["7365a4c"],
        ),
        ("intro", "gcc_linker", "a0c87de", &["7365a4c"]),
        (
            "blame",
            "go_and_typescript_snapshots_support_public_queries",
            "a0c87de",
            &["7365a4c"],
        ),
        (
            "blame",
            "crates/kaban-index/src/language/rust.rs:60",
            "7365a4c",
            &["7365a4c"],
        ),
        (
            "blame",
            "crates/kaban-ingest/src/mentions.rs:352",
            "a0c87de",
            &["a0c87de"],
        ),
        ("intro", "apple_linker", "a0c87de", &[]),
        (
            "blame",
            "crates/kaban-ingest/src/extract/pdf.rs:115",
            "a0c87de",
            &[],
        ),
    ];

    pub(super) fn run(args: &Args) -> Result<ExitCode> {
        let exe = std::env::current_exe()?;
        let tool = exe.with_file_name("kaban-index");
        // relative to the caller's directory: the clone runs from the scratch directory
        let repo = std::path::absolute(&args.repo)?;
        let dir = std::env::temp_dir().join(format!("kaban-git-{}", NodeId::new()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let result = measure(args, &repo, &exe, &tool, &dir);
        fs::remove_dir_all(&dir)?;
        let (lines, valid) = result?;
        let mut out = fs::File::create(&args.out)?;
        for line in &lines {
            writeln!(out, "{line}")?;
        }
        if let Some(summary) = lines.last() {
            crate::cli::output::print_json_pretty(summary)?;
        }
        ensure!(valid, "a commit of the range was not indexed");
        Ok(ExitCode::SUCCESS)
    }

    fn measure(
        args: &Args,
        repo: &Path,
        exe: &Path,
        tool: &Path,
        dir: &Path,
    ) -> Result<(Vec<Value>, bool)> {
        let started = Instant::now();
        let home = dir.join("home");
        fs::DirBuilder::new().mode(0o700).create(&home)?;
        let children = Children::clone_trusted(dir, home, repo, tool, &[], None)?;
        let listed = children.git.bench(
            &children.checkout,
            &[
                "rev-list",
                "--topo-order",
                "--reverse",
                "--end-of-options",
                &args.range,
                "--",
            ],
        )?;
        let commits = listed
            .lines()
            .map(str::parse)
            .collect::<Result<Vec<CommitSha>, _>>()?;
        let Some(last) = commits.last() else {
            anyhow::bail!("the range {} lists no commit", args.range);
        };
        let project = dir.join("project");
        let db = project.join("kaban.db");
        let git_index = |range: &str| -> Result<(f64, Value)> {
            let command: Vec<OsString> = vec![
                "--db".into(),
                db.clone().into(),
                "--json".into(),
                "git-index".into(),
                "--repo".into(),
                children.checkout.clone().into(),
                range.into(),
            ];
            let start = Instant::now();
            let out = children.spawn(exe, &command, &children.checkout, GIT_INDEX_DEADLINE)?;
            let ms = start.elapsed().as_secs_f64() * 1e3;
            let report: Value =
                serde_json::from_str(&out).context("git-index printed no JSON report")?;
            Ok((ms, report))
        };

        let mut lines = Vec::new();
        let (mut per_commit_ms, mut valid) = (Vec::new(), true);
        for (k, commit) in commits.iter().enumerate() {
            children.git.bench(
                &children.checkout,
                &["checkout", "-q", "--detach", commit.as_str()],
            )?;
            let import = children.index(&project)?;
            let (ms, report) = git_index(&format!("{}^!", commit.as_str()))?;
            valid &= report["failed"].as_array().is_some_and(Vec::is_empty);
            print_error(&format!(
                "bench git: commit {}/{} {} import {} ms, git-index {ms:.0} ms",
                k + 1,
                commits.len(),
                &commit.as_str()[..7],
                import["wall_ms"],
            ));
            per_commit_ms.push(ms);
            lines.push(json!({"op":"git_commit","seq":k,"commit":commit.as_str(),
                "import":import,"git_index_ms":ms,"report":report}));
        }
        // the call boundary's own cost: process start, store open, admission, an empty listing
        let empty = format!("{0}..{0}", last.as_str());
        let fixed_ms = (0..3)
            .map(|_| git_index(&empty).map(|(ms, _)| ms))
            .collect::<Result<Vec<_>>>()?;

        let store = Arc::new(SqliteStore::open(&db, &children.home.join("keys"))?);
        let (hunks, symbols) = resolution(&store, &commits)?;
        let answers = answers(&store, &children.checkout, &commits)?;
        let per_commit = raw_series(&per_commit_ms);
        let fixed = raw_series(&fixed_ms);
        let fixed_p50 = fixed["p50_us"].as_f64().unwrap_or(f64::NAN);
        let worst = per_commit_ms.iter().copied().fold(0.0_f64, f64::max);
        lines.push(
            json!({"op":"git_range","range":args.range,"commits":commits.len(),
            "repo_commits":commits.iter().map(CommitSha::as_str).collect::<Vec<_>>(),
            "git_index_ms":per_commit,"fixed_ms":fixed,
            "worst_minus_fixed_p50_ms":worst - fixed_p50,
            "target_ms_at_most":TARGET_MS,"within_target":worst <= TARGET_MS,
            "within_target_minus_fixed":worst - fixed_p50 <= TARGET_MS,
            "call_boundary":"the wall time of one `kaban git-index --db P --repo checkout C^!` \
                process per commit (start, store open, git admission, the commit's batch, \
                exit), after that commit's untimed code import; fixed = the same call over an \
                empty range, three times (raw_series labels its values `_us`; they are ms)",
            "store":counts(&store)?,"hunks":hunks,"symbols":symbols,"answers":answers,
            "wall_s":started.elapsed().as_secs_f64(),"machine":machine_profile(),
            "results_valid":valid}),
        );
        Ok((lines, valid))
    }

    fn limits() -> QueryLimits {
        QueryLimits {
            time: Duration::from_secs(60),
            rows: 1500,
            memory_bytes: 256 << 20,
            ..QueryLimits::default()
        }
    }

    /// Every row of `sql` at `main` (refused when the row ceiling cuts it).
    fn main_rows(store: &SqliteStore, sql: &str) -> Result<Vec<Vec<SqlValue>>> {
        let statement = Statement {
            view: ViewName::Main,
            sql: sql.into(),
            params: Vec::new(),
        };
        let RowSet {
            rows, truncated, ..
        } = store
            .query(&statement, &limits())
            .with_context(|| format!("{sql} at main"))?;
        ensure!(!truncated, "{sql}: more rows than one page");
        Ok(rows)
    }

    fn text(cell: &SqlValue) -> String {
        match cell {
            SqlValue::Text(s) => s.clone(),
            SqlValue::Integer(n) => n.to_string(),
            other => format!("{other:?}"),
        }
    }

    /// Nodes by label and edges by rel at `main` (S5's store table).
    fn counts(store: &SqliteStore) -> Result<Value> {
        let grouped = |sql: &str| -> Result<BTreeMap<String, String>> {
            Ok(main_rows(store, sql)?
                .iter()
                .map(|r| (text(&r[0]), text(&r[1])))
                .collect())
        };
        Ok(json!({
            "nodes": grouped("SELECT label, count(*) FROM nodes GROUP BY label")?,
            "edges": grouped("SELECT rel, count(*) FROM edges GROUP BY rel")?,
        }))
    }

    /// Per commit: its hunks, the Rust ones, those in a file of the commit's code view and
    /// those of them touching a non-module symbol (GIT-04, S5's 54 of 54); and the distinct
    /// symbols touched by a hunk or mentioned by a chunk.
    fn resolution(store: &Arc<SqliteStore>, commits: &[CommitSha]) -> Result<(Value, Value)> {
        let rows = main_rows(
            store,
            "SELECT c.sha, h.id, h.path FROM \"git:Hunk\" AS h \
             JOIN \"git:IN_COMMIT\" AS ic ON ic.src = h.id \
             JOIN \"git:Commit\" AS c ON c.id = ic.dst",
        )?;
        let mut edges_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in main_rows(store, "SELECT src, dst FROM \"git:TOUCHES\"")? {
            edges_of.entry(text(&r[0])).or_default().push(text(&r[1]));
        }
        let dyn_store: Arc<dyn GraphStore> = store.clone();
        let (mut per_commit, mut touched, mut labels) = (
            Vec::new(),
            BTreeSet::new(),
            BTreeMap::<String, usize>::new(),
        );
        for commit in commits {
            let view = ViewName::Code(commit.clone());
            let reader = match SqliteCodeReader::at(dyn_store.clone(), view) {
                Ok(reader) => Some(reader),
                Err(ReadError::Unavailable) => None,
                Err(e) => return Err(e).context(format!("code@{}", commit.as_str())),
            };
            let (mut all, mut rust, mut in_view, mut resolved) = (0, 0, 0, 0);
            for r in rows.iter().filter(|r| text(&r[0]) == commit.as_str()) {
                all += 1;
                let (hunk, path) = (text(&r[1]), text(&r[2]));
                if Path::new(&path).extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                rust += 1;
                let Some(reader) = &reader else { continue };
                if reader.node(&format!("file:{path}"))?.is_none() {
                    continue;
                }
                in_view += 1;
                let mut non_module = false;
                for dst in edges_of.get(&hunk).into_iter().flatten() {
                    let Some(node) = reader.node_by_id(&NodeId::parse(dst)?)? else {
                        continue;
                    };
                    *labels.entry(node.label.clone()).or_default() += 1;
                    non_module |= node.label != "Module";
                    touched.insert(dst.clone());
                }
                resolved += usize::from(non_module);
            }
            per_commit.push(json!({"commit":commit.as_str(),"hunks":all,"rust":rust,
                "rust_in_view":in_view,"rust_in_view_non_module":resolved,
                "view":reader.is_some()}));
        }
        let mentioned: BTreeSet<String> = main_rows(
            store,
            "SELECT DISTINCT dst FROM edges WHERE rel = 'MENTIONS'",
        )?
        .iter()
        .map(|r| text(&r[0]))
        .collect();
        let sum = |field: &str| {
            per_commit
                .iter()
                .map(|c| c[field].as_u64().unwrap_or(0))
                .sum::<u64>()
        };
        let hunks = json!({"per_commit":per_commit,"total":sum("hunks"),"rust":sum("rust"),
            "rust_in_view":sum("rust_in_view"),
            "rust_in_view_non_module":sum("rust_in_view_non_module"),
            "touched_labels":labels});
        let symbols = json!({"touched":touched.len(),"mentioned":mentioned.len(),
            "touched_or_mentioned":touched.union(&mentioned).count(),
            "measured":"distinct symbol rows a hunk TOUCHES (code nodes at the hunk's commit) \
                or a chunk MENTIONS; S5 stored 474 Symbol nodes"});
        Ok((hunks, symbols))
    }

    /// S5's questions whose resolving commit is in the range, through `KabanApi`.
    fn answers(store: &Arc<SqliteStore>, checkout: &Path, commits: &[CommitSha]) -> Result<Value> {
        let full = |short: &str| commits.iter().find(|c| c.as_str().starts_with(short));
        let Some(last) = commits.last() else {
            return Ok(json!([]));
        };
        let api = KabanApi::with_config(
            store.clone(),
            Policy::empty(),
            store.signer(),
            ApiConfig {
                workspace: WorkspaceId::new("checkout"),
                repo_root: Some(checkout.to_path_buf()),
                repo: Some("checkout".into()),
                ..ApiConfig::default()
            },
        )
        .with_pinned_head(last.as_str());
        let mut out = Vec::new();
        for (tool, target, at, expect) in S5_QUESTIONS {
            let Some(at) = full(at) else {
                out.push(json!({"tool":tool,"target":target,"skipped":"not in the range"}));
                continue;
            };
            let mut selector = SymbolSelector::default();
            if let Some((path, line)) = target.rsplit_once(':') {
                selector.path = Some(path.into());
                selector.line = Some(line.parse::<u32>()?.saturating_sub(1));
            } else {
                selector.label = Some("Function".into());
                selector.name = Some(target.into());
            }
            let req = HistoryRequest {
                target: selector,
                commit: Some(at.as_str().into()),
                ..HistoryRequest::default()
            };
            let answer = if tool == "intro" {
                api.intro(req)
            } else {
                api.blame(req)
            };
            out.push(match answer {
                Ok(r) => {
                    let got = commits_of(&r);
                    let chunks: Vec<Value> = r
                        .results
                        .iter()
                        .filter_map(|row| {
                            row.chunk.as_ref().map(|c| {
                                json!({"commit":&row.commit[..7],"chunk":c.id,
                                    "distance":c.distance,"score":c.score})
                            })
                        })
                        .collect();
                    json!({"tool":tool,"target":target,"at":&at.as_str()[..7],
                        "symbols":r.symbols,"commits":got,"expected":expect,
                        "matches":got == expect,"rows":r.count,"chunks":chunks})
                }
                Err(e) => json!({"tool":tool,"target":target,"error":e.to_string(),
                    "expected":expect,"matches":false}),
            });
        }
        Ok(Value::Array(out))
    }

    /// The short shas of the answer's commits, each once, in row order.
    fn commits_of(r: &HistoryResponse) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for row in &r.results {
            let short = row.commit[..7].to_owned();
            if out.last() != Some(&short) {
                out.push(short);
            }
        }
        out
    }
}
