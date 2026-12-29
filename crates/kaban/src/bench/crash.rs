//! `kaban bench crash` (spec 11 T6 Step 6, KER-02): kill a child at a named crash point of the
//! catalog `--kills` times, recover and verify after each kill, one JSONL line per kill.
//!
//! ```text
//!   parent: fresh store => live text, graph and code extents, then the catalog for the point
//!     | spawn `kaban bench crash --child <dir>` with KABAN_FAILPOINT=<point>
//!     v
//!   child: open the store => run the operation => SIGKILL at the point
//!     |
//!     v
//!   parent: recover_catalog => verify_catalog => reader answers => one JSONL line
//! ```
//!
//! The reader answers are the fixture's text hit, its `RELATES_TO` edge and the code file at the
//! fixture commit. No crash point touches the code view, so a view in `needs_reimport` is never
//! expected and fails the kill. The first kill whose child was not killed at its point, whose
//! verify is not clean or whose answers differ stops the campaign (exit 1) and keeps its store
//! directory; every other store directory is removed.
//! Needs a build with the `bench` feature (the store's test class and crash points).

use std::path::PathBuf;
use std::process::ExitCode;

/// The catalog phase a kill lands in.
#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum Phase {
    /// A publication (`publish.after_append`, `publish.before_commit`)
    Publish,
    /// A seal (`seal.mid`)
    Seal,
    /// A fold (`fold.mid`)
    Fold,
    /// A reclamation (`reclaim.after_floor`, `reclaim.mid_punch`)
    Reclaim,
}

/// `bench crash` arguments.
#[derive(clap::Args)]
pub(crate) struct Args {
    /// How many children to kill
    #[arg(long, default_value_t = 250)]
    kills: u32,
    /// Phases to kill in, comma-separated (default: every crash point, in turn)
    #[arg(long, value_enum, value_delimiter = ',')]
    phase: Vec<Phase>,
    /// The JSONL file one line per kill is appended to
    #[arg(long, default_value = "crash.jsonl")]
    out: PathBuf,
    /// The crashing child's store directory (internal)
    #[arg(long, hide = true)]
    child: Option<PathBuf>,
}

/// Run the campaign, or the crashing child.
#[cfg(feature = "bench")]
pub(crate) fn run(args: &Args) -> ExitCode {
    let result = match &args.child {
        Some(dir) => campaign::child(dir),
        None => campaign::run(args),
    };
    result.unwrap_or_else(|e| {
        crate::cli::output::print_failure(&e);
        ExitCode::FAILURE
    })
}

/// Without the `bench` feature: refused with exit 4.
#[cfg(not(feature = "bench"))]
pub(crate) fn run(args: &Args) -> ExitCode {
    let _ = (args.kills, &args.phase, &args.out, &args.child);
    crate::cli::stubs::not_available("bench crash", "feature bench")
}

#[cfg(feature = "bench")]
mod campaign {
    use std::io::Write;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use kaban_codegraph::{CodeGraphReader, NodeRow, SqliteCodeReader};
    use kaban_core::config::{CatalogCfg, SealOps};
    use kaban_core::query_budget::QueryBudget;
    use kaban_core::{
        Actor, BackendSource, CodeKind, CodeLayerInput, CodeNode, CommitSha, GraphStore,
        IngestStore, MemoryStore, NewNode, NodeId, RecallQuery, RememberOutcome, StoreError,
        TraverseQuery, ViewName, WorkspaceId, WriteBatch, WriteCtx,
    };
    use kaban_index_graph::{Caps, Direction, RelSelection, expand};
    use kaban_storage_engine::{CompactBudget, SqliteStore, catalog_testing};
    use serde_json::json;

    use super::{Args, Phase};

    /// The bound of one child's run.
    const CHILD_WAIT: Duration = Duration::from_secs(60);

    /// The commit of the fixture's code layer.
    const FIXTURE_COMMIT: &str = "1111111111111111111111111111111111111111";

    /// The fixture notes a reader asks for after recovery: the lamp and the keeper it relates to.
    struct Fixture {
        lamp: NodeId,
        keeper: NodeId,
    }

    /// The crash points of `phases`; every point (`recover.mid` included) without one.
    fn points(phases: &[Phase]) -> Vec<&'static str> {
        if phases.is_empty() {
            return vec![
                "publish.after_append",
                "publish.before_commit",
                "seal.mid",
                "fold.mid",
                "reclaim.after_floor",
                "reclaim.mid_punch",
                "recover.mid",
            ];
        }
        phases
            .iter()
            .flat_map(|phase| match phase {
                Phase::Publish => &["publish.after_append", "publish.before_commit"][..],
                Phase::Seal => &["seal.mid"][..],
                Phase::Fold => &["fold.mid"][..],
                Phase::Reclaim => &["reclaim.after_floor", "reclaim.mid_punch"][..],
            })
            .copied()
            .collect()
    }

    /// The store of `dir`, sealing text past 1 pending segment and graph at 2 pending operations
    /// (so one compaction of a few notes and links seals both; the code class stages nothing),
    /// folding past 2 layers, with the test class installed.
    fn open(dir: &Path) -> Result<SqliteStore> {
        let policy = CatalogCfg {
            seal_ops: SealOps {
                text: 1,
                graph: 2,
                ..SealOps::default()
            },
            fold_depth: 2,
            ..CatalogCfg::default()
        };
        let store = SqliteStore::open(&dir.join("kaban.db"), &dir.join("keys"))?
            .with_catalog_config(policy)?;
        let _observed = catalog_testing::install_edge_sediment_class(&store);
        Ok(store)
    }

    fn ctx() -> WriteCtx {
        WriteCtx::new(WorkspaceId::default(), Actor::Agent)
    }

    /// A fresh node of `text`; its id.
    fn node(store: &SqliteStore, text: &str) -> Result<NodeId> {
        let new = NewNode {
            kind: "Fact".into(),
            text: text.into(),
            ..Default::default()
        };
        match store.remember(new, &[], &ctx())? {
            RememberOutcome::Created(n) | RememberOutcome::Existing { node: n, .. } => {
                Ok(NodeId::parse(&n.id)?)
            }
        }
    }

    /// Live text, graph and code extents (notes and links sealed by one compaction, one imported
    /// code layer), then the catalog for a crash at `point`: pending sediment for a seal, a
    /// retired extent for a reclamation, a chain past the fold depth otherwise.
    fn arrange(store: &SqliteStore, point: &str) -> Result<Fixture> {
        let lamp = node(store, "the harbour lamp burns whale oil")?;
        let keeper = node(store, "the keeper logs every passing ship")?;
        let winter = node(store, "the winter storm broke the north window")?;
        store.link(&lamp, &keeper, "RELATES_TO", None, None, &ctx())?;
        store.link(&winter, &lamp, "RELATES_TO", None, None, &ctx())?;
        let file = CodeNode {
            key: "lamp.go".into(),
            kind: CodeKind::File,
            name: "lamp.go".into(),
            label: "File".into(),
            path: Some("lamp.go".into()),
            signature: None,
            doc: None,
            external: false,
            file: None,
            def: None,
            enclosing: None,
            roles: 0,
            occurrences: Vec::new(),
            snippet: None,
            raw: None,
            language: None,
            is_test: false,
        };
        let mut batch = WriteBatch::new(WorkspaceId::default(), Vec::new());
        batch.code_layer = Some(CodeLayerInput {
            repo: "lighthouse".into(),
            commit: CommitSha::parse(FIXTURE_COMMIT).context("the fixture commit")?,
            parent: None,
            committed_at_ms: 1_700_000_000_000,
            nodes: vec![file],
            edges: Vec::new(),
            meta: Vec::new(),
        });
        store.apply_batch(batch, &ctx())?;
        let budget = CompactBudget {
            memory_bytes: u64::MAX,
            deadline: CHILD_WAIT,
        };
        catalog_testing::compact(store, budget)?;
        match point {
            "seal.mid" => {
                let a = node(store, "the lamp is lit at dusk")?;
                let b = node(store, "the keeper climbs the stair")?;
                store.link(&a, &b, "RELATES_TO", None, None, &ctx())?;
                store.link(&b, &a, "RELATES_TO", None, None, &ctx())?;
            }
            "reclaim.after_floor" | "reclaim.mid_punch" => {
                catalog_testing::append_and_publish(store, &[1; 4096])?;
                let doomed = catalog_testing::append_and_publish_into(store, &[2; 4096], &[])?;
                catalog_testing::retire(store, &[doomed])?;
            }
            _ => {
                catalog_testing::append_and_publish_all(
                    store,
                    &[vec![1; 4096], vec![2; 4096], vec![3; 4096]],
                )?;
            }
        }
        Ok(Fixture { lamp, keeper })
    }

    /// What a reader of the recovered store answers differently from the fixture, one line per
    /// mismatch (none when every answer holds): the lamp note found by its text, its
    /// `RELATES_TO` edge to the keeper by `traverse` and by `expand` at `main`, and `lamp.go` in
    /// the code view of the fixture commit.
    fn mismatches(store: &Arc<SqliteStore>, fixture: &Fixture) -> Result<Vec<String>> {
        let mut found = Vec::new();
        let hits = store.recall(&RecallQuery {
            query: "harbour lamp whale oil".into(),
            ..RecallQuery::default()
        })?;
        if !hits.iter().any(|hit| hit.node.id == fixture.lamp.as_str()) {
            found.push(format!(
                "text: no hit for the lamp note in {} hits",
                hits.len()
            ));
        }
        let walked = store.traverse(&TraverseQuery {
            start_ids: vec![fixture.lamp.clone()],
            rels: vec!["RELATES_TO".into()],
            ..TraverseQuery::default()
        })?;
        let edge = walked
            .edges
            .iter()
            .any(|e| e.src == fixture.lamp.as_str() && e.dst == fixture.keeper.as_str());
        if !edge {
            found.push(format!(
                "graph: no lamp RELATES_TO keeper edge in {:?}",
                walked.edges
            ));
        }
        // `traverse` reads the edge rows; `expand` at `main` reads the recovered graph index
        let budget = QueryBudget::new(u64::MAX, Some(CHILD_WAIT));
        let indexed =
            catalog_testing::with_main_graph(store, &budget, |g| {
                let (Some(lamp), Some(keeper), Some(rel)) = (
                    g.local(&fixture.lamp)?,
                    g.local(&fixture.keeper)?,
                    g.rel("RELATES_TO"),
                ) else {
                    return Ok(None);
                };
                let caps = Caps { depth: 1, rows: 10 };
                let rels = RelSelection::only(vec![rel]);
                let reached = expand(g.view(), &[lamp], &rels, Direction::Out, caps, &budget)
                    .map_err(|e| StoreError::Backend {
                        source: BackendSource::new(e),
                    })?;
                Ok(Some(reached.edges.contains(&(lamp, rel, keeper))))
            })?;
        if indexed != Some(true) {
            found.push(format!(
                "graph index: no lamp RELATES_TO keeper edge from expand at main ({indexed:?})"
            ));
        }
        let commit = CommitSha::parse(FIXTURE_COMMIT).context("the fixture commit")?;
        let dyn_store: Arc<dyn GraphStore> = store.clone();
        match SqliteCodeReader::at(dyn_store, ViewName::Code(commit)) {
            Ok(reader) => {
                let rows = reader.by_name("lamp.go")?;
                let file =
                    |row: &NodeRow| row.label == "File" && row.path.as_deref() == Some("lamp.go");
                if !matches!(&rows[..], [row] if file(row)) {
                    let seen: Vec<_> = rows.iter().map(|r| (&r.label, &r.path)).collect();
                    found.push(format!("code: rows named lamp.go: {seen:?}"));
                }
            }
            Err(e) => found.push(format!("code: the fixture commit's view: {e}")),
        }
        Ok(found)
    }

    /// The crashing child: run the operation that reaches the point `KABAN_FAILPOINT` arms,
    /// where the process kills itself. Surviving it is exit 3.
    pub(super) fn child(dir: &Path) -> Result<ExitCode> {
        let store = open(dir)?;
        let point = std::env::var(catalog_testing::FAILPOINT_ARM).unwrap_or_default();
        match point.as_str() {
            "reclaim.after_floor" | "reclaim.mid_punch" => {
                catalog_testing::reclaim_retired(&store)?;
            }
            "recover.mid" => {
                // what a dead compaction leaves: a stale claim and an unpublished range
                let budget = QueryBudget::new(u64::MAX, Some(CHILD_WAIT));
                let live = catalog_testing::pin(&store, &budget)?.view().extents();
                drop(catalog_testing::claim(&store, &live[..1])?);
                catalog_testing::append_unpublished(&store, &[9; 512])?;
                store.recover_catalog()?;
            }
            _ => {
                let budget = CompactBudget {
                    memory_bytes: u64::MAX,
                    deadline: CHILD_WAIT,
                };
                catalog_testing::compact(&store, budget)?;
            }
        }
        Ok(ExitCode::from(3))
    }

    /// One kill at `point` over a fresh store in `dir`: its JSONL line and whether the child
    /// died at the point and the recovered catalog verifies clean. A recovery or verification
    /// that fails is a line too (its error and the store kept), never an early return.
    fn kill(dir: &Path, n: u32, point: &str) -> Result<(serde_json::Value, bool)> {
        let started = Instant::now();
        let store = Arc::new(open(dir)?);
        let fixture = arrange(&store, point)?;
        let extents: serde_json::Map<String, serde_json::Value> = store
            .catalog_status()?
            .classes
            .into_iter()
            .map(|c| (c.class, c.live.into()))
            .collect();
        for kind in ["text", "graph", "code"] {
            let present = extents
                .iter()
                .any(|(class, n)| class.starts_with(kind) && n.as_u64() > Some(0));
            if !present {
                bail!("kill {n} at {point}: no live {kind} extent before the kill: {extents:?}");
            }
        }
        let args = [
            "bench".as_ref(),
            "crash".as_ref(),
            "--child".as_ref(),
            dir.as_os_str(),
        ];
        let child = crate::bench::run_self(
            &args,
            &[(catalog_testing::FAILPOINT_ARM, point)],
            CHILD_WAIT,
        )?;
        std::fs::write(dir.join("child.stderr"), &child.stderr)?;
        let status = child.status;
        let signal = status.and_then(|s| s.signal());
        // killed by its own crash point, not by the runner's deadline
        let killed = signal == Some(9) && child.killed.is_none();
        let checked = store
            .recover_catalog()
            .and_then(|recovered| Ok((recovered, store.verify_catalog()?)));
        let (recovered, verified) = match checked {
            Ok(checked) => checked,
            // the record is written before the error is: its text and the kept store
            Err(e) => {
                let line = json!({
                    "kill": n,
                    "point": point,
                    "killed": killed,
                    "exit": status.and_then(|s| s.code()),
                    "signal": signal,
                    "live_extents": extents,
                    "error": e.to_string(),
                    "store": dir.display().to_string(),
                    "elapsed_ms": started.elapsed().as_secs_f64() * 1e3,
                });
                return Ok((line, false));
            }
        };
        let inconsistencies = verified.inconsistencies();
        let mut answers =
            mismatches(&store, &fixture).unwrap_or_else(|e| vec![format!("reader error: {e:#}")]);
        answers.extend(
            verified
                .needs_reimport
                .iter()
                .map(|view| format!("code: {view} needs reimport")),
        );
        let line = json!({
            "kill": n,
            "point": point,
            "killed": killed,
            "exit": status.and_then(|s| s.code()),
            "signal": signal,
            "live_extents": extents,
            "recover": {
                "maintenance_live": recovered.maintenance_live,
                "claims_cleared": recovered.claims_cleared,
                "ranges_reclaimed": recovered.ranges_reclaimed.len(),
            },
            "inconsistencies": inconsistencies,
            "answer_mismatches": answers,
            "store": (!answers.is_empty()).then(|| dir.display().to_string()),
            "elapsed_ms": started.elapsed().as_secs_f64() * 1e3,
        });
        Ok((line, killed && inconsistencies == 0 && answers.is_empty()))
    }

    /// `--kills` kills rotating through the points of `--phase`.
    pub(super) fn run(args: &Args) -> Result<ExitCode> {
        let points = points(&args.phase);
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&args.out)
            .with_context(|| format!("opening {}", args.out.display()))?;
        let root = std::env::temp_dir().join(format!("kaban-crash-{}", std::process::id()));
        for n in 0..args.kills {
            let point = points[n as usize % points.len()];
            let dir = root.join(format!("{n}-{}", point.replace('.', "-")));
            std::fs::create_dir_all(&dir)?;
            let (line, clean) = kill(&dir, n, point)?;
            writeln!(out, "{line}")?;
            if !clean {
                bail!(
                    "kill {n} at {point} is not clean; its store is kept in {}",
                    dir.display()
                );
            }
            std::fs::remove_dir_all(&dir)?;
        }
        let _ = std::fs::remove_dir(&root);
        crate::cli::output::print_json(
            &json!({
                "kills": args.kills,
                "points": points,
                "verify_failures": 0,
                "answer_failures": 0,
            }),
            crate::cli::output::Format::Compact,
        )?;
        Ok(ExitCode::SUCCESS)
    }
}
