//! `kaban bench code --repo <checkout> --commits N` (spec 11 T16 Step 7; COD-01 to COD-03): the
//! last `N` first-parent commits of a git checkout, each imported by the real producer
//! (`kaban-index index --db`) twice: over its parent into one chain project P, and alone into a
//! fresh project `Q_k`. At every `code@C_k` the chain must answer as the commit imported alone
//! (the S3 gate); the storage, read and rekey figures are measurements reported against their
//! targets, a miss recorded with its raw numbers, never a failure.
//!
//! ```text
//!   --repo R ==> git clone (scratch; R is never touched) ==> rev-list --first-parent -n N HEAD
//!   per commit C_k, oldest first:  git checkout --detach C_k
//!        kaban-index index --db P    (code@C_k over code@C_{k-1}; a base at k = 0)
//!        kaban-index index --db Q_k  (a base)
//!   dedup  : bytes of P / sum of bytes of Q_k (target <= 0.2)
//!   per depth k, P and Q_k at code@C_k, every id read back as its stable key:
//!     gate : present nodes, the code_node facts of each, the outgoing edges of each
//!            (expand, depth 1: every node is a neighbour probe, a batch of keys per statement,
//!            a cut batch read again node by node, a cut node (a hub) again in full through
//!            `code_edges`, paged; a node a bound inside that read still cuts is incomplete:
//!            listed by key, never compared, and the gate fails), occurrences per file,
//!            snippets equal; the rows P holds and C_k does not are absent from Q_k; each
//!            neighbour mismatch listed with its differing edges
//!     read : code_node + expand on up to 1,000 symbols, P / Q_k p50 (<= 2x, informational)
//!     rekey: code_meta's `import:rekeyed_keys` / present non-local nodes (< 0.2%)
//!   ==> one stderr line per phase; one JSONL line per depth, then the summary line (also
//!       printed); exit 1 when a gate fails
//! ```
//!
//! `--case exact-lookup` (T17 Step 5, REC-04) imports the checkout's HEAD alone and records the
//! warm `code_definition` exact-name lookup (its by-name statement, `name = ?`) per `--name`
//! against 2x of 2.9 µs (informational), beside the same call boundary's fixed cost (a constant
//! one-row statement that reads nothing), with the statement's `EXPLAIN QUERY PLAN`; it exits 1
//! when the plan does not search the `Symbol` label's `name` index or materializes a label.

use std::path::PathBuf;
use std::process::ExitCode;

/// What `bench code` measures.
#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum Case {
    /// The chained imports of `--commits` commits against each commit imported alone
    Chain,
    /// The warm exact-name lookup at the checkout's HEAD and its query plan
    ExactLookup,
}

#[derive(clap::Args)]
pub(crate) struct Args {
    /// What to measure
    #[arg(long, value_enum, default_value_t = Case::Chain)]
    case: Case,
    /// `--case exact-lookup`: a symbol name to look up (repeatable)
    #[arg(long = "name")]
    names: Vec<String>,
    /// The git checkout whose history is imported (cloned first, never modified)
    #[arg(long)]
    repo: PathBuf,
    /// How many consecutive first-parent commits, ending at the checkout's HEAD
    #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(2..))]
    commits: u32,
    /// Where to write the measurement as JSONL
    #[arg(long, default_value = "code.jsonl")]
    out: PathBuf,
    /// The `kaban-index` binary (default: the one beside this binary)
    #[arg(long)]
    kaban_index: Option<PathBuf>,
    /// `<lang>=<absolute path>`, passed to every `kaban-index index`
    #[arg(long)]
    indexer: Vec<String>,
    /// `--isolation` of every `kaban-index index` (default: its configuration)
    #[arg(long)]
    isolation: Option<String>,
    /// `catalog.maintenance_memory_mib` of every import (default: the configuration's)
    #[arg(long)]
    maintenance_memory_mib: Option<u64>,
    /// `catalog.code_import_deadline_ms` of every import (default: the configuration's)
    #[arg(long)]
    code_import_deadline_ms: Option<u64>,
}

/// Without the benchmark feature, refuse with the same exit as the other catalog benchmarks.
#[cfg(not(feature = "bench"))]
pub(crate) fn run(args: &Args) -> ExitCode {
    let _ = (
        args.case,
        &args.names,
        &args.repo,
        args.commits,
        &args.out,
        &args.kaban_index,
        &args.indexer,
        &args.isolation,
        args.maintenance_memory_mib,
        args.code_import_deadline_ms,
    );
    crate::cli::stubs::not_available("bench code", "feature bench")
}

#[cfg(feature = "bench")]
pub(crate) fn run(args: &Args) -> ExitCode {
    imp::run(args).unwrap_or_else(|err| {
        crate::cli::output::print_failure(&format!("{err:#}"));
        ExitCode::FAILURE
    })
}

#[cfg(feature = "bench")]
pub(super) mod imp {
    use super::{Args, Case};
    use crate::bench::report::{machine_profile, raw_series};
    use crate::cli::output::print_error;
    use anyhow::{Context, Result, bail, ensure};
    use kaban_core::git::GitRunner;
    use kaban_core::process::{EnvAllowlist, Exec, InheritedFds, Spec};
    use kaban_core::{CommitSha, MemoryStore, NodeId, QueryLimits, SqlValue, Statement, ViewName};
    use kaban_storage_engine::SqliteStore;
    use kaban_storage_engine::catalog_testing::{
        CODE_META, CODE_NODE, code_expand, code_expand_keys, code_nodes, code_occurrences,
        code_snippets,
    };
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::fmt::Write as _;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    /// The store's row ceiling: one page of a listing.
    const PAGE: usize = 1500;
    /// Every code rel, for the edge probes.
    const RELS: &str = "code:REFERENCES,code:CONTAINS,code:DEFINED_IN,code:IMPLEMENTS,\
                        code:IMPLEMENTS_MEMBER,code:TESTED_BY,code:TYPE_OF";
    /// The code row kinds (`code.yaml`), each keyed by its stable key, with the nodes one
    /// batched expand statement covers (locals have few edges, symbols and files more).
    const KINDS: [(&str, usize); 3] = [("Symbol", 50), ("CodeFile", 50), ("CodeLocal", 200)];
    const READ_PROBES: usize = 1000;
    /// The neighbour mismatches a depth lists, and the differing edges listed per side of each.
    const MISMATCHES_LISTED: usize = 100;
    const EDGES_LISTED: usize = 20;
    const STATEMENT_TIME: Duration = Duration::from_secs(60);
    const PRODUCER_DEADLINE: Duration = Duration::from_hours(2);
    const GIT_DEADLINE: Duration = Duration::from_mins(30);
    const DEDUP_TARGET: f64 = 0.2;
    const READ_TARGET: f64 = 2.0;
    const REKEY_TARGET: f64 = 0.002;

    pub(super) fn run(args: &Args) -> Result<ExitCode> {
        let tool = match &args.kaban_index {
            Some(path) => path.clone(),
            None => std::env::current_exe()?.with_file_name("kaban-index"),
        };
        // relative to the caller's directory: each case clones it from the scratch directory
        let repo = std::path::absolute(&args.repo)?;
        let dir = std::env::temp_dir().join(format!("kaban-code-{}", NodeId::new()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let result = match args.case {
            Case::Chain => measure(args, &repo, &tool, &dir),
            Case::ExactLookup => lookup(args, &repo, &tool, &dir),
        };
        fs::remove_dir_all(&dir)?;
        let (lines, valid) = result?;
        let mut out = fs::File::create(&args.out)?;
        for line in &lines {
            writeln!(out, "{line}")?;
        }
        if let Some(summary) = lines.last() {
            crate::cli::output::print_json_pretty(summary)?;
        }
        ensure!(
            valid,
            match args.case {
                Case::Chain => {
                    "a chained code view disagrees with its commit imported alone, or a \
                     neighbour probe is incomplete"
                }
                Case::ExactLookup => "the exact-name lookup is not an index lookup",
            }
        );
        Ok(ExitCode::SUCCESS)
    }

    /// The child processes of one run: `git` through the git runner's bench form (launcher
    /// descriptors closed, local transport only) and `kaban-index` under the run's `KABAN_HOME`
    /// (`bench git` reuses them).
    pub(in crate::bench) struct Children<'a> {
        pub(in crate::bench) git: GitRunner,
        tool: &'a Path,
        pub(in crate::bench) home: PathBuf,
        pub(in crate::bench) checkout: PathBuf,
        indexer: &'a [String],
        isolation: Option<&'a str>,
    }

    impl<'a> Children<'a> {
        /// Clone `repo` into `dir/checkout` (`repo` is never touched) and trust the clone for
        /// `kaban-index` (`tool`) under `home`, an existing `KABAN_HOME`; every import passes
        /// `indexer` and `isolation`.
        pub(in crate::bench) fn clone_trusted(
            dir: &Path,
            home: PathBuf,
            repo: &Path,
            tool: &'a Path,
            indexer: &'a [String],
            isolation: Option<&'a str>,
        ) -> Result<Self> {
            let children = Children {
                git: GitRunner {
                    timeout: GIT_DEADLINE,
                    ..GitRunner::default()
                },
                tool,
                home,
                checkout: dir.join("checkout"),
                indexer,
                isolation,
            };
            let repo = repo.as_os_str().to_string_lossy();
            let checkout = children.checkout.to_string_lossy();
            children
                .git
                .bench(dir, &["clone", "-q", "--", &repo, &checkout])?;
            children.kaban_index(&[
                "trust".into(),
                "--repo".into(),
                children.checkout.clone().into(),
            ])?;
            Ok(children)
        }

        /// Run `exec args` in `cwd` through `/bin/sh`, which first closes the descriptors this
        /// process holds without close-on-exec (a launcher's lock): `kaban-index` refuses to
        /// start with one. Returns stdout; a failed or killed child is an error with its stderr.
        pub(in crate::bench) fn spawn(
            &self,
            exec: &Path,
            args: &[OsString],
            cwd: &Path,
            deadline: Duration,
        ) -> Result<String> {
            let mut env = EnvAllowlist::new();
            for name in ["HOME", "PATH", "TMPDIR", "CARGO_HOME", "RUSTUP_HOME"] {
                env.carry(name)?;
            }
            env.insert("KABAN_HOME", &self.home)?;
            let mut script = String::from("exec");
            for fd in kaban_core::process::inheritable_fds()? {
                let _ = write!(script, " {fd}>&-");
            }
            script.push_str("\nexec \"$0\" \"$@\"\n");
            let mut command: Vec<OsString> = vec!["-c".into(), script.into(), exec.into()];
            command.extend(args.iter().cloned());
            let outcome = kaban_core::process::run(Spec {
                exec: Exec::Path("/bin/sh".into()),
                args: command,
                cwd,
                env,
                deadline,
                stdout_cap: 1 << 20,
                stderr_cap: 64 << 10,
                monitors: Vec::new(),
                join_bound: Duration::from_secs(5),
                inherited_fds: InheritedFds::Tolerate,
            })?;
            match outcome.status {
                Some(status) if status.success() && outcome.killed.is_none() => {
                    Ok(String::from_utf8(outcome.stdout)?)
                }
                status => bail!(
                    "{} {:?} failed ({status:?}, killed {:?}): {}",
                    exec.display(),
                    args.first(),
                    outcome.killed,
                    String::from_utf8_lossy(&outcome.stderr).trim()
                ),
            }
        }

        /// `kaban-index <args>` from the checkout, its JSON report.
        fn kaban_index(&self, args: &[OsString]) -> Result<Value> {
            let out = self.spawn(self.tool, args, &self.checkout, PRODUCER_DEADLINE)?;
            serde_json::from_str(&out).context("kaban-index printed no JSON report")
        }

        /// Import the checked-out commit into the project at `project/kaban.db`: its counts and
        /// the producer's wall time.
        pub(in crate::bench) fn index(&self, project: &Path) -> Result<Value> {
            fs::create_dir_all(project)?;
            let mut args: Vec<OsString> = vec![
                "index".into(),
                "--repo".into(),
                self.checkout.clone().into(),
                "--db".into(),
                project.join("kaban.db").into(),
            ];
            for indexer in self.indexer {
                args.extend(["--indexer".into(), indexer.into()]);
            }
            if let Some(isolation) = self.isolation {
                args.extend(["--isolation".into(), isolation.into()]);
            }
            let start = Instant::now();
            let report = self.kaban_index(&args)?;
            Ok(
                json!({"wall_ms": start.elapsed().as_millis(), "counts": report["counts"],
                "isolation": report["isolation"]}),
            )
        }
    }

    fn measure(args: &Args, repo: &Path, tool: &Path, dir: &Path) -> Result<(Vec<Value>, bool)> {
        let started = Instant::now();
        let home = dir.join("home");
        fs::DirBuilder::new().mode(0o700).create(&home)?;
        // the run's import budget: the maintenance memory and the import deadline
        let mut catalog = String::new();
        if let Some(mib) = args.maintenance_memory_mib {
            let _ = writeln!(catalog, "  maintenance_memory_mib: {mib}");
        }
        if let Some(ms) = args.code_import_deadline_ms {
            let _ = writeln!(catalog, "  code_import_deadline_ms: {ms}");
        }
        if !catalog.is_empty() {
            fs::write(home.join("config.yaml"), format!("catalog:\n{catalog}"))?;
        }
        let children = Children::clone_trusted(
            dir,
            home,
            repo,
            tool,
            &args.indexer,
            args.isolation.as_deref(),
        )?;
        let n = args.commits.to_string();
        let listed = children.git.bench(
            &children.checkout,
            &["rev-list", "--first-parent", "--max-count", &n, "HEAD"],
        )?;
        let mut commits = listed
            .lines()
            .map(str::parse)
            .collect::<Result<Vec<CommitSha>, _>>()?;
        commits.reverse();
        ensure!(
            commits.len() == usize::try_from(args.commits)?,
            "the checkout's first-parent history holds {} commits",
            commits.len()
        );

        let chain = dir.join("chain");
        let alone = |k: usize| dir.join(format!("alone-{k}"));
        let mut imports = Vec::new();
        for (k, commit) in commits.iter().enumerate() {
            children.git.bench(
                &children.checkout,
                &["checkout", "-q", "--detach", commit.as_str()],
            )?;
            let (chained, alone) = (children.index(&chain)?, children.index(&alone(k))?);
            print_error(&format!(
                "bench code: import {}/{} chain {} ms, alone {} ms",
                k + 1,
                commits.len(),
                chained["wall_ms"],
                alone["wall_ms"]
            ));
            imports.push(json!({"chain": chained, "alone": alone}));
        }
        // the bytes before a read opens a project
        let chain_bytes = entry_bytes(&chain)?;
        let mut alone_bytes: BTreeMap<String, u64> = BTreeMap::new();
        for k in 0..commits.len() {
            for (name, bytes) in entry_bytes(&alone(k))? {
                *alone_bytes.entry(name).or_default() += bytes;
            }
        }

        let keys = children.home.join("keys");
        let p = SqliteStore::open(&chain.join("kaban.db"), &keys)?;
        let mut lines = Vec::new();
        let mut valid = true;
        let mut incomplete = 0;
        let (mut rekeyed, mut rekey_nodes, mut worst_read) = (0, 0, 0.0_f64);
        for (k, commit) in commits.iter().enumerate() {
            let q = SqliteStore::open(&alone(k).join("kaban.db"), &keys)?;
            let view = ViewName::Code(commit.clone());
            let phase = Instant::now();
            let layered = observe(&p, &view)?;
            let flat = observe(&q, &view)?;
            let (gate, pass) = gate(&layered, &flat);
            valid &= pass;
            incomplete += gate["incomplete"].as_u64().unwrap_or(0);
            print_error(&format!(
                "bench code: depth {k} observe {:.1} s, gate pass {pass}",
                phase.elapsed().as_secs_f64()
            ));
            let phase = Instant::now();
            let read = read_cost(&p, &q, &view, &layered, &flat)?;
            print_error(&format!(
                "bench code: depth {k} read {:.1} s, ratio p50 {}",
                phase.elapsed().as_secs_f64(),
                read["ratio_p50"]
            ));
            worst_read = worst_read.max(read["ratio_p50"].as_f64().unwrap_or(f64::NAN));
            let nodes = layered
                .nodes
                .keys()
                .filter(|k| !k.starts_with("CodeLocal "))
                .count();
            let rekey = rekeyed_keys(&p, &view)?;
            print_error(&format!(
                "bench code: depth {k} rekey {rekey} of {nodes} keys"
            ));
            if k > 0 {
                rekeyed += rekey;
                rekey_nodes += nodes;
            }
            let rate = rekey as f64 / nodes.max(1) as f64;
            lines.push(json!({"op":"code_depth","depth":k,"commit":commit.as_str(),
                "import":imports[k],"gate":gate,"read":read,
                "rekey":{"rekeyed":rekey,"nodes":nodes,"rate":rate,"target_below":REKEY_TARGET,
                    "within_target":rate < REKEY_TARGET}}));
        }
        let (chain_total, alone_total) = (
            chain_bytes.values().sum::<u64>(),
            alone_bytes.values().sum::<u64>(),
        );
        let ratio = chain_total as f64 / alone_total.max(1) as f64;
        let rekey_rate = rekeyed as f64 / rekey_nodes.max(1) as f64;
        lines.push(json!({"op":"code_chain","commits":commits.len(),
            "repo_commits":commits.iter().map(CommitSha::as_str).collect::<Vec<_>>(),
            "gate_pass_every_depth":valid,"incomplete":incomplete,
            "dedup":{"chain_bytes":chain_total,"standalone_bytes_sum":alone_total,"ratio":ratio,
                "target_at_most":DEDUP_TARGET,"within_target":ratio <= DEDUP_TARGET,
                "chain_by_entry":chain_bytes,"standalone_by_entry":alone_bytes,
                "measured":"file lengths under each project directory after every import"},
            "read":{"worst_ratio_p50":worst_read,"target_at_most":READ_TARGET,
                "within_target":worst_read <= READ_TARGET,"informational":true},
            "rekey":{"rekeyed":rekeyed,"nodes":rekey_nodes,"rate":rekey_rate,
                "target_below":REKEY_TARGET,"within_target":rekey_rate < REKEY_TARGET,
                "measured":"depths 1.. (a base reports none)"},
            "producer_runs":2 * commits.len(),"wall_s":started.elapsed().as_secs_f64(),
            "machine":machine_profile(),"results_valid":valid}));
        Ok((lines, valid))
    }

    /// `--case exact-lookup`: the checkout's HEAD imported alone; per `--name` one warm
    /// `code_definition` by-name statement (`name = ?` over the code labels) and one constant
    /// statement (the call boundary's fixed cost), after one warm-up pass, with the by-name
    /// statement's plan. Valid when the plan searches the `Symbol` label's `name` index and
    /// materializes no label.
    fn lookup(args: &Args, repo: &Path, tool: &Path, dir: &Path) -> Result<(Vec<Value>, bool)> {
        use kaban_codegraph::queries::nodes::{BY_NAME, CONSTANT};
        ensure!(!args.names.is_empty(), "--case exact-lookup needs --name");
        let home = dir.join("home");
        fs::DirBuilder::new().mode(0o700).create(&home)?;
        let children = Children::clone_trusted(
            dir,
            home,
            repo,
            tool,
            &args.indexer,
            args.isolation.as_deref(),
        )?;
        let head: CommitSha = children
            .git
            .bench(&children.checkout, &["rev-parse", "HEAD"])?
            .trim()
            .parse()?;
        let project = dir.join("lookup");
        let import = children.index(&project)?;
        let store = SqliteStore::open(&project.join("kaban.db"), &children.home.join("keys"))?;
        let view = ViewName::Code(head.clone());
        let run = |sql: &str, params: Vec<SqlValue>| {
            let statement = Statement {
                view: view.clone(),
                sql: sql.into(),
                params,
            };
            store
                .query(&statement, &limits())
                .with_context(|| format!("{sql} at {view}"))
        };
        let by_name = |name: &str| vec![SqlValue::Integer(0), SqlValue::Text(name.into())];
        let plan: Vec<String> = run(&format!("EXPLAIN QUERY PLAN {BY_NAME}"), by_name(""))?
            .rows
            .into_iter()
            .filter_map(|row| match row.into_iter().last() {
                Some(SqlValue::Text(detail)) => Some(detail),
                _ => None,
            })
            .collect();
        let valid = plan
            .iter()
            .any(|d| d.contains("USING INDEX") && d.contains("code:Symbol_name (name=?"))
            && !plan.iter().any(|d| d.starts_with("MATERIALIZE"));

        let time = |sql: &str, params: Vec<SqlValue>| -> Result<(f64, usize)> {
            let start = Instant::now();
            let rows = run(sql, params)?.rows.len();
            Ok((start.elapsed().as_secs_f64() * 1e6, rows))
        };
        for name in &args.names {
            time(BY_NAME, by_name(name))?;
            time(CONSTANT, Vec::new())?;
        }
        let (mut lookup_us, mut fixed_us, mut rows) = (Vec::new(), Vec::new(), BTreeMap::new());
        for name in &args.names {
            let (us, n) = time(BY_NAME, by_name(name))?;
            lookup_us.push(us);
            rows.insert(name.clone(), n);
            fixed_us.push(time(CONSTANT, Vec::new())?.0);
        }
        let (lookup, fixed) = (raw_series(&lookup_us), raw_series(&fixed_us));
        let p50 = lookup["p50_us"].as_f64().unwrap_or(f64::NAN);
        let target = 2.0 * 2.9;
        let line = json!({"op":"code_exact_lookup","commit":head.as_str(),"import":import,
            "names":args.names,"rows_per_name":rows,"lookup":lookup,"fixed":fixed,
            "lookup_minus_fixed_p50_us":p50 - fixed["p50_us"].as_f64().unwrap_or(f64::NAN),
            "target_p50_us_at_most":target,"within_target":p50 <= target,"informational":true,
            "by_name_plan":plan,"uses_symbol_name_index":valid,
            "call_boundary":"one SqliteStore::query per call at code@HEAD of code_definition's \
                by-name statement (first page), warm, after one warm-up pass; fixed = a \
                constant one-row statement that reads nothing, at the same boundary",
            "machine":machine_profile(),"results_valid":valid});
        Ok((vec![line], valid))
    }

    /// The bytes under each top-level entry of `dir` (file lengths, recursively).
    fn entry_bytes(dir: &Path) -> Result<BTreeMap<String, u64>> {
        fn bytes(path: &Path) -> Result<u64> {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() {
                return Ok(meta.len());
            }
            fs::read_dir(path)?.try_fold(0, |sum, entry| Ok(sum + bytes(&entry?.path())?))
        }
        fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                Ok((
                    entry.file_name().to_string_lossy().into_owned(),
                    bytes(&entry.path())?,
                ))
            })
            .collect()
    }

    fn limits() -> QueryLimits {
        QueryLimits {
            time: STATEMENT_TIME,
            rows: u32::try_from(PAGE).unwrap_or(u32::MAX),
            memory_bytes: 256 << 20,
            ..QueryLimits::default()
        }
    }

    fn query(
        store: &SqliteStore,
        view: &ViewName,
        sql: &str,
        params: &[&str],
    ) -> Result<kaban_core::RowSet> {
        let statement = Statement {
            view: view.clone(),
            sql: sql.into(),
            params: params.iter().map(|p| SqlValue::Text((*p).into())).collect(),
        };
        store
            .query(&statement, &limits())
            .with_context(|| format!("{sql} at {view}"))
    }

    /// Every row of `sql`, a page of [`PAGE`] rows, one per stable key (its first cell), after
    /// the last key seen as `?1`, page by page.
    fn by_key(store: &SqliteStore, view: &ViewName, sql: &str) -> Result<Vec<Vec<SqlValue>>> {
        let mut out = Vec::new();
        let mut last = String::new();
        loop {
            let page = query(store, view, sql, &[&last])?.rows;
            let full = page.len() == PAGE;
            if let Some(SqlValue::Text(key)) = page.last().and_then(|row| row.first()) {
                last.clone_from(key);
            }
            out.extend(page);
            if !full {
                return Ok(out);
            }
        }
    }

    /// What one project answers at one code view, every id read back as `<kind> <key>`.
    #[derive(Default)]
    struct Observed {
        /// Each present node's `code_node` facts.
        nodes: BTreeMap<String, String>,
        /// Each present node's id.
        ids: BTreeMap<String, String>,
        /// The rows the view does not hold.
        absent: BTreeSet<String>,
        /// Each present node's outgoing edges (`rel target`, sorted).
        edges: BTreeMap<String, Vec<String>>,
        /// Each present file's occurrences, sorted.
        occurrences: BTreeMap<String, Vec<String>>,
        /// Each present symbol's snippet.
        snippets: BTreeMap<String, String>,
        /// Nodes whose `expand` reached its cap, their edges read again in full.
        hubs: BTreeSet<String>,
        /// Nodes whose edges are incomplete: a bound inside the full read still cut it.
        incomplete: BTreeSet<String>,
    }

    /// Every edge touching the node `id` (`code_edges`, no cap), paged by offset: each row the
    /// far node's row, then the edge's source and relation; and whether a bound inside the
    /// statement cut a page, a cut the paging cannot recover.
    fn touching(
        store: &SqliteStore,
        view: &ViewName,
        id: &str,
    ) -> Result<(Vec<Vec<SqlValue>>, bool)> {
        use kaban_codegraph::queries::neighbours::TOUCHING;
        let mut rows = Vec::new();
        loop {
            let statement = Statement {
                view: view.clone(),
                sql: TOUCHING.into(),
                params: vec![
                    SqlValue::Integer(i64::try_from(rows.len())?),
                    SqlValue::Text(id.into()),
                    SqlValue::Text(RELS.into()),
                ],
            };
            let page = store
                .query(&statement, &limits())
                .with_context(|| format!("the edges touching {id} at {view}"))?;
            let full = page.rows.len() == PAGE;
            rows.extend(page.rows);
            if !page.truncated || !full {
                return Ok((rows, page.truncated));
            }
        }
    }

    fn observe(store: &SqliteStore, view: &ViewName) -> Result<Observed> {
        let mut seen = Observed::default();
        let mut names: BTreeMap<String, String> = BTreeMap::new();
        let mut facts = Vec::new();
        let mut keys: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
        for (kind, _) in KINDS {
            for row in by_key(store, view, &code_nodes(kind, PAGE))? {
                let (SqlValue::Text(key), SqlValue::Text(id)) = (&row[0], &row[1]) else {
                    bail!("a {kind} row without a key or an id");
                };
                let name = format!("{kind} {key}");
                names.insert(id.clone(), name.clone());
                if row[2] == SqlValue::Integer(1) {
                    seen.ids.insert(name.clone(), id.clone());
                    keys.entry(kind)
                        .or_default()
                        .push((key.clone(), name.clone()));
                    facts.push((name, row));
                } else {
                    seen.absent.insert(name);
                }
            }
        }
        let keyed = |v: &SqlValue| match v {
            SqlValue::Text(text) => names.get(text).cloned().unwrap_or_else(|| text.clone()),
            other => format!("{other:?}"),
        };
        for (name, row) in facts {
            let cells: Vec<String> = row[3..].iter().map(keyed).collect();
            seen.nodes.insert(name, cells.join(" "));
        }
        // a batch of keys per statement; a cut batch is read again node by node
        let edge = |from: &SqlValue, rel: &SqlValue, to: &SqlValue| {
            format!("{} {} {}", keyed(from), keyed(rel), keyed(to))
        };
        let expand = code_expand(RELS, PAGE);
        for (kind, batch) in KINDS {
            let sql = code_expand_keys(kind, RELS, PAGE);
            let mut after = String::new();
            for chunk in keys.get(kind).map_or(&[][..], Vec::as_slice).chunks(batch) {
                let last = &chunk[chunk.len() - 1].0;
                let set = query(store, view, &sql, &[&after, last])?;
                after.clone_from(last);
                if !set.truncated {
                    let mut by_source: BTreeMap<&str, Vec<String>> = BTreeMap::new();
                    for r in &set.rows {
                        let SqlValue::Text(source) = &r[0] else {
                            bail!("an edge of a {kind} batch without its source");
                        };
                        by_source
                            .entry(source)
                            .or_default()
                            .push(edge(&r[1], &r[2], &r[3]));
                    }
                    for (_, name) in chunk {
                        let mut edges = by_source
                            .remove(seen.ids[name].as_str())
                            .unwrap_or_default();
                        edges.sort();
                        seen.edges.insert(name.clone(), edges);
                    }
                    continue;
                }
                for (_, name) in chunk {
                    let id = seen.ids[name].as_str();
                    let set = query(store, view, &expand, &[id])?;
                    let mut edges: Vec<String> = set
                        .rows
                        .iter()
                        .filter(|r| r[0] == SqlValue::Text("edge".into()))
                        .map(|r| edge(&r[1], &r[2], &r[3]))
                        .collect();
                    if set.truncated {
                        // a cut node again in full: its outgoing edges among all it touches
                        edges.clear();
                        let (rows, cut) = touching(store, view, id)?;
                        for r in &rows {
                            let [.., from, rel] = r.as_slice() else {
                                bail!("an edge touching {name} without its source");
                            };
                            if *from == SqlValue::Text(id.into()) {
                                edges.push(edge(from, rel, &r[0]));
                            }
                        }
                        seen.hubs.insert(name.clone());
                        if cut {
                            seen.incomplete.insert(name.clone());
                        }
                    }
                    edges.sort();
                    seen.edges.insert(name.clone(), edges);
                }
            }
        }
        for name in seen.ids.keys().filter(|n| n.starts_with("CodeFile ")) {
            let path = &name["CodeFile ".len()..];
            let mut rows = Vec::new();
            loop {
                let sql = code_occurrences(PAGE, rows.len());
                let page = query(store, view, &sql, &[path])?.rows;
                let full = page.len() == PAGE;
                rows.extend(
                    page.iter()
                        .map(|r| r.iter().map(keyed).collect::<Vec<_>>().join(" ")),
                );
                if !full {
                    break;
                }
            }
            rows.sort();
            seen.occurrences.insert(name.clone(), rows);
        }
        let snippets = by_key(store, view, &code_snippets(PAGE))?;
        for row in snippets {
            let name = format!("Symbol {}", keyed(&row[0]));
            if row[1] != SqlValue::Null && seen.ids.contains_key(&name) {
                seen.snippets.insert(name, keyed(&row[1]));
            }
        }
        Ok(seen)
    }

    /// The S3 gate of the chain `p` against the commit alone `q`, and whether it passes.
    fn gate(p: &Observed, q: &Observed) -> (Value, bool) {
        let differ = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
            a.iter().filter(|(k, v)| b.get(*k) != Some(v)).count()
        };
        let nodes_equal = p.nodes.keys().eq(q.nodes.keys());
        let removed_absent = p.absent.iter().all(|k| !q.nodes.contains_key(k));
        let definition_mismatches = differ(&p.nodes, &q.nodes);
        let hubs: BTreeSet<&String> = p.hubs.union(&q.hubs).collect();
        // a node cut on either side is incomplete: listed, never compared, and the gate fails
        let incomplete: BTreeSet<&String> = p.incomplete.union(&q.incomplete).collect();
        let only = |a: &[String], b: &[String]| -> Vec<String> {
            a.iter()
                .filter(|e| b.binary_search(e).is_err())
                .take(EDGES_LISTED)
                .cloned()
                .collect()
        };
        let none = Vec::new();
        let mismatched: Vec<Value> = p
            .edges
            .keys()
            .chain(q.edges.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|key| !incomplete.contains(key))
            .filter_map(|key| {
                let (a, b) = (
                    p.edges.get(key).unwrap_or(&none),
                    q.edges.get(key).unwrap_or(&none),
                );
                (a != b).then(|| {
                    json!({"key":key,"edges":a.len(),"edges_alone":b.len(),
                        "chain_only":only(a, b),"alone_only":only(b, a)})
                })
            })
            .collect();
        let neighbour_mismatches = mismatched.len();
        let edges_equal = neighbour_mismatches == 0;
        let occurrences_equal = p.occurrences == q.occurrences;
        let snippet_mismatches =
            differ(&p.snippets, &q.snippets) + differ(&q.snippets, &p.snippets);
        let pass = incomplete.is_empty()
            && nodes_equal
            && removed_absent
            && definition_mismatches == 0
            && edges_equal
            && occurrences_equal
            && snippet_mismatches == 0;
        let count = |m: &BTreeMap<String, Vec<String>>| m.values().map(Vec::len).sum::<usize>();
        (
            json!({"nodes":p.nodes.len(),"nodes_alone":q.nodes.len(),"nodes_equal":nodes_equal,
                "removed":p.absent.len(),"removed_absent":removed_absent,
                "definition_mismatches":definition_mismatches,"edges":count(&p.edges),
                "edges_alone":count(&q.edges),"edges_equal":edges_equal,
                "neighbour_probes":p.edges.len(),"neighbour_mismatches":neighbour_mismatches,
                "mismatched":&mismatched[..neighbour_mismatches.min(MISMATCHES_LISTED)],
                "hubs":hubs.len(),"hub_keys":hubs,
                "incomplete":incomplete.len(),"incomplete_keys":incomplete,
                "occurrences":count(&p.occurrences),
                "occurrences_equal":occurrences_equal,"snippets":p.snippets.len(),
                "snippet_mismatches":snippet_mismatches,"pass":pass}),
            pass,
        )
    }

    /// Warm `code_node` + `expand` on up to [`READ_PROBES`] present symbols, paired per probe:
    /// the chain `p` at depth k (layered) against the commit alone `q` (one base, flat).
    fn read_cost(
        p: &SqliteStore,
        q: &SqliteStore,
        view: &ViewName,
        layered: &Observed,
        flat: &Observed,
    ) -> Result<Value> {
        let symbols: Vec<(&String, &String)> = layered
            .ids
            .iter()
            .filter(|(name, _)| name.starts_with("Symbol "))
            .filter_map(|(name, id)| flat.ids.get(name).map(|alone| (id, alone)))
            .collect();
        let step = symbols.len().div_ceil(READ_PROBES).max(1);
        let probes: Vec<_> = symbols.into_iter().step_by(step).collect();
        let expand = code_expand(RELS, PAGE);
        let probe = |store: &SqliteStore, id: &str| -> Result<f64> {
            let start = Instant::now();
            query(store, view, CODE_NODE, &[id])?;
            query(store, view, &expand, &[id])?;
            Ok(start.elapsed().as_secs_f64() * 1e6)
        };
        for (chained, alone) in &probes {
            probe(p, chained)?;
            probe(q, alone)?;
        }
        let (mut layered_us, mut flat_us) = (Vec::new(), Vec::new());
        for (chained, alone) in &probes {
            layered_us.push(probe(p, chained)?);
            flat_us.push(probe(q, alone)?);
        }
        let (layered, flat) = (raw_series(&layered_us), raw_series(&flat_us));
        let ratio = layered["p50_us"].as_f64().unwrap_or(f64::NAN)
            / flat["p50_us"].as_f64().unwrap_or(f64::NAN);
        Ok(
            json!({"probes":probes.len(),"layered":layered,"flat":flat,"ratio_p50":ratio,
            "target_at_most":READ_TARGET,"within_target":ratio <= READ_TARGET,"informational":true,
            "call_boundary":"one code_node and one depth-1 expand statement per probe, warm, \
                after one warm-up pass; layered = the chain project, flat = the commit alone"}),
        )
    }

    /// How many keys the import of the view's commit rekeyed (`code_meta`'s
    /// `import:rekeyed_keys`, a JSON array as text; none when absent).
    fn rekeyed_keys(store: &SqliteStore, view: &ViewName) -> Result<usize> {
        let rows = query(store, view, CODE_META, &[])?.rows;
        let Some(SqlValue::Text(meta)) = rows.first().and_then(|row| row.first()) else {
            return Ok(0);
        };
        let meta: Value = serde_json::from_str(meta)?;
        let Some(Value::String(rekeyed)) = meta.get("import:rekeyed_keys") else {
            return Ok(0);
        };
        let rekeyed: Vec<Value> = serde_json::from_str(rekeyed)?;
        Ok(rekeyed.len())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn observed(edges: &[(&str, &[&str])], incomplete: &[&str]) -> Observed {
            Observed {
                nodes: edges
                    .iter()
                    .map(|(k, _)| ((*k).into(), "f".into()))
                    .collect(),
                edges: edges
                    .iter()
                    .map(|(k, e)| ((*k).into(), e.iter().map(|&x| x.into()).collect()))
                    .collect(),
                incomplete: incomplete.iter().map(|&k| k.into()).collect(),
                ..Observed::default()
            }
        }

        #[test]
        fn an_incomplete_node_is_listed_uncompared_and_fails_the_gate() {
            let chain = observed(
                &[("Symbol a", &["r b"]), ("Symbol hub", &["r x"])],
                &["Symbol hub"],
            );
            let alone = observed(
                &[("Symbol a", &["r b"]), ("Symbol hub", &["r y"])],
                &["Symbol hub"],
            );
            let (gate, pass) = gate(&chain, &alone);
            assert!(!pass, "an incomplete probe is no pass: {gate}");
            assert_eq!(gate["pass"], false);
            assert_eq!(gate["incomplete"], 1);
            assert_eq!(gate["incomplete_keys"], json!(["Symbol hub"]));
            assert_eq!(gate["neighbour_mismatches"], 0);
        }

        #[test]
        fn a_complete_neighbour_mismatch_fails_with_its_key_and_differing_edges() {
            let chain = observed(&[("Symbol a", &["r b", "r c"])], &[]);
            let alone = observed(&[("Symbol a", &["r b", "r d"])], &[]);
            let (gate, pass) = gate(&chain, &alone);
            assert!(!pass);
            assert_eq!(gate["neighbour_mismatches"], 1);
            assert_eq!(
                gate["mismatched"],
                json!([{"key":"Symbol a","edges":2,"edges_alone":2,
                    "chain_only":["r c"],"alone_only":["r d"]}])
            );
        }
    }
}
