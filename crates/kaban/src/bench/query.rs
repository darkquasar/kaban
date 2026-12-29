//! `kaban bench query --set s1` (spec 11 QRY-02): the S1 query set through `MemoryStore::query`
//! against the hand-written store pipeline, `NodeId` in and `NodeId` out on both sides, over a
//! fresh synthetic corpus. Both sides answer once and must agree; then paired warm calls give the
//! steady-state distributions and their ratio against the 1.2x target, one JSONL line per query.

use std::path::PathBuf;
use std::process::ExitCode;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// The query set to measure
    #[arg(long, default_value = "s1", value_parser = ["s1"])]
    set: String,
    /// Nodes to generate in a fresh project (about 12 outgoing edges each)
    #[arg(long, default_value_t = 20_000, value_parser = clap::value_parser!(u32).range(1000..))]
    nodes: u32,
    /// Where to write the measurement as JSONL
    #[arg(long, default_value = "query.jsonl")]
    out: PathBuf,
}

/// Without the benchmark feature, refuse with the same exit as the other catalog benchmarks.
#[cfg(not(feature = "bench"))]
pub(crate) fn run(args: &Args) -> ExitCode {
    let _ = (&args.set, args.nodes, &args.out);
    crate::cli::stubs::not_available("bench query", "feature bench")
}

#[cfg(feature = "bench")]
pub(crate) fn run(args: &Args) -> ExitCode {
    let _ = &args.set;
    imp::run(args).unwrap_or_else(|err| {
        crate::cli::output::print_failure(&format!("{err:#}"));
        ExitCode::FAILURE
    })
}

#[cfg(feature = "bench")]
mod imp {
    use super::Args;
    use crate::bench::corpus::{Corpus, SEED};
    use crate::bench::report::{machine_profile, raw_series};
    use anyhow::{Result, ensure};
    use kaban_core::query_budget::QueryBudget;
    use kaban_core::{
        Actor, IngestStore, MemoryStore, NewNode, NodeId, Op, QueryLimits, Statement, WorkspaceId,
        WriteBatch, WriteCtx,
    };
    use kaban_storage_engine::SqliteStore;
    use kaban_storage_engine::catalog_testing::s1::{self, Row};
    use serde_json::{Value, json};
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    const BATCH: usize = 8192;
    /// Search hits with a distinct exact field length, so the 20th and 21st never tie.
    const RANKED: usize = 30;
    const DEADLINE: Duration = Duration::from_secs(30);

    pub(super) fn run(args: &Args) -> Result<ExitCode> {
        let dir = std::env::temp_dir().join(format!("kaban-query-{}", NodeId::new()));
        fs::create_dir(&dir)?;
        let result = measure(&dir, args.nodes);
        fs::remove_dir_all(&dir)?;
        let (lines, valid) = result?;
        let mut out = fs::File::create(&args.out)?;
        for line in lines {
            writeln!(out, "{line}")?;
        }
        ensure!(valid, "the S1 statements disagree with the direct pipeline");
        Ok(ExitCode::SUCCESS)
    }

    fn id(k: usize) -> Result<NodeId> {
        Ok(NodeId::parse(&format!("00000000-0000-7000-8000-{k:012x}"))?)
    }

    fn words(corpus: &mut Corpus, n: usize) -> String {
        (0..n).map(|_| corpus.term()).collect::<Vec<_>>().join(" ")
    }

    fn gcd(a: usize, b: usize) -> usize {
        if b == 0 { a } else { gcd(b, a % b) }
    }

    fn kind(k: usize, hits: usize) -> &'static str {
        match k {
            k if k < hits => "Fact",
            k if k % 10 == 0 => s1::OTHER,
            k if k % 3 == 0 => "Document",
            _ => "Fact",
        }
    }

    /// `nodes` nodes: a tenth `Entity` sources with 10 `MENTIONS` each, a hundredth (at least 40)
    /// `Fact` search hits, the rest `Document` and `Fact`. Every other node has 0 to 24 distinct
    /// targets over the eight relations; the best hit has 96, past the cap. Returns every id and
    /// the edge count.
    fn seed(store: &SqliteStore, nodes: usize, hits: usize) -> Result<(Vec<NodeId>, usize)> {
        let ctx = WriteCtx::new(WorkspaceId::default(), Actor::Agent);
        let write = |ops: Vec<Op>| -> Result<()> {
            store.apply_batch(WriteBatch::new(WorkspaceId::default(), ops), &ctx)?;
            Ok(())
        };
        let mut corpus = Corpus::new(SEED);
        let ids = (0..nodes).map(id).collect::<Result<Vec<_>>>()?;
        let mut ops = Vec::new();
        for (k, id) in ids.iter().enumerate() {
            let text = if k < hits {
                let filler = if k < RANKED { k } else { 40 + k % 20 };
                format!("{} {}", s1::TERM, words(&mut corpus, filler))
            } else {
                let n = 5 + corpus.rng.below(26);
                words(&mut corpus, n)
            };
            ops.push(Op::UpsertNode {
                id: id.clone(),
                node: NewNode {
                    kind: kind(k, hits).into(),
                    text,
                    summary: Some(format!("{} {k}", kind(k, hits))),
                    ..NewNode::default()
                },
            });
            if ops.len() == BATCH {
                write(std::mem::take(&mut ops))?;
            }
        }
        write(std::mem::take(&mut ops))?;
        let mut edges = 0;
        // A stride coprime to the corpus size visits every node once per `nodes` steps.
        let stride = (7919..=7919 + nodes)
            .find(|&s| nodes == 0 || gcd(s, nodes) == 1)
            .unwrap_or(1);
        for k in 0..nodes {
            let degree = match kind(k, hits) {
                _ if k == 0 => 96,
                s1::OTHER => 10,
                _ => corpus.rng.below(25),
            };
            let start = corpus.rng.below(nodes);
            let targets = (1..=nodes)
                .map(|j| (start + j * stride) % nodes)
                .filter(|&t| t != k)
                .take(degree);
            for (j, t) in targets.enumerate() {
                let rel = if kind(k, hits) == s1::OTHER {
                    "MENTIONS"
                } else if k == 0 {
                    s1::RELS[j % s1::RELS.len()]
                } else {
                    s1::RELS[corpus.rng.below(s1::RELS.len())]
                };
                ops.push(Op::UpsertEdge {
                    src: ids[k].clone(),
                    dst: ids[t].clone(),
                    rel: rel.into(),
                    props: None,
                });
                edges += 1;
            }
            if ops.len() >= BATCH {
                write(std::mem::take(&mut ops))?;
            }
        }
        write(ops)?;
        Ok((ids, edges))
    }

    /// Compact until a pass publishes nothing (bounded), as a settled project reads.
    fn settle(store: &SqliteStore) -> Result<Value> {
        let (mut passes, mut units, mut refused) = (0, 0, 0);
        for _ in 0..64 {
            let report = store.compact()?;
            passes += 1;
            refused += report.refused_units;
            if report.published.is_empty() {
                break;
            }
            units += report.published.len();
        }
        Ok(json!({"compact_passes":passes,"published_units":units,"refused_units":refused}))
    }

    fn limits() -> QueryLimits {
        QueryLimits {
            time: DEADLINE,
            rows: s1::ROWS,
            memory_bytes: 256 << 20,
            ..QueryLimits::default()
        }
    }

    fn budget() -> QueryBudget {
        QueryBudget::new(u64::MAX, Some(DEADLINE))
    }

    /// One S1 query: its statement, its direct pipeline, and how to run it.
    struct Case<'a> {
        name: &'static str,
        statement: Statement,
        direct: Box<dyn Fn() -> Result<Vec<Row>> + 'a>,
        truncated: bool,
        warmup: usize,
        measured: usize,
        boundary: &'static str,
    }

    fn time<T>(f: impl FnOnce() -> Result<T>) -> Result<(f64, T)> {
        let start = Instant::now();
        let out = f()?;
        Ok((start.elapsed().as_secs_f64() * 1e6, out))
    }

    /// Answer once on both sides and compare, then paired warm-up and measured calls (SQL first,
    /// then direct, each round), every answer checked against the first direct one.
    fn measure_case(store: &SqliteStore, case: &Case<'_>, corpus: &Value) -> Result<(Value, bool)> {
        let want = (case.direct)()?;
        let first = store.query(&case.statement, &limits())?;
        let mut valid = first.rows == want && first.truncated == case.truncated;
        let (mut sql_us, mut direct_us) = (Vec::new(), Vec::new());
        for round in 0..case.warmup + case.measured {
            let (s, got) = time(|| Ok(store.query(&case.statement, &limits())?))?;
            let (d, rows) = time(|| (case.direct)())?;
            valid &= got.rows == want && rows == want;
            if round >= case.warmup {
                sql_us.push(s);
                direct_us.push(d);
            }
        }
        let sql = raw_series(&sql_us);
        let direct = raw_series(&direct_us);
        let ratio = |key: &str| {
            sql[key].as_f64().unwrap_or(f64::NAN) / direct[key].as_f64().unwrap_or(f64::NAN)
        };
        let (p50, p95) = (ratio("p50_us"), ratio("p95_us"));
        Ok((
            json!({"op":format!("query_s1_{}", case.name),"set":"s1","rows":want.len(),
            "sql_truncated":first.truncated,"warmup":case.warmup,"call_boundary":case.boundary,
            "sql":sql,"direct":direct,"ratio_p50":p50,"ratio_p95":p95,"target_ratio":1.2,
            "within_target_p50":p50 <= 1.2,"within_target_p95":p95 <= 1.2,
            "statement":case.statement.sql,"corpus":corpus,"machine":machine_profile(),
            "results_valid":valid}),
            valid,
        ))
    }

    fn measure(dir: &Path, nodes: u32) -> Result<(Vec<Value>, bool)> {
        let store = SqliteStore::open(&dir.join("kaban.db"), &dir.join("keys"))?;
        let hits = usize::try_from(nodes / 100)?.max(40);
        let setup = Instant::now();
        let (ids, edges) = seed(&store, usize::try_from(nodes)?, hits)?;
        let seed_us = setup.elapsed().as_secs_f64() * 1e6;
        let settled = settle(&store)?;
        let settle_us = setup.elapsed().as_secs_f64() * 1e6 - seed_us;
        let corpus = json!({"nodes":nodes,"edges":edges,"search_hits":hits,
            "entity_sources":ids.len() / 10,"seed_us":seed_us,"settle_us":settle_us,
            "index_state":"open file store, compacted until a pass published nothing, warm caches",
            "settle":settled,
            "limits":{"time_ms":DEADLINE.as_millis(),"rows":s1::ROWS,"memory_mib":256}});
        let cases = [
            Case {
                name: "a",
                statement: s1::search_and_fetch(),
                direct: Box::new(|| Ok(s1::direct_search_and_fetch(&store, &budget())?)),
                truncated: true,
                warmup: 50,
                measured: 300,
                boundary: "term in, 20 (NodeId, summary, score) rows out; direct: search_text, \
                    graph snapshot rid to NodeId, get per hit",
            },
            Case {
                name: "b",
                statement: s1::search_expand_fetch(),
                direct: Box::new(|| Ok(s1::direct_search_expand_fetch(&store, &budget())?.0)),
                truncated: true,
                warmup: 50,
                measured: 300,
                boundary: "term in, 200 (NodeId, NodeId, summary) rows out; direct: search_text, \
                    NodeId to local per hit, expand over 8 rels cap 50, get per target",
            },
            Case {
                name: "c",
                statement: s1::counts_by_rel(),
                direct: Box::new(|| Ok(s1::direct_counts_by_rel(&store, &ids)?)),
                truncated: false,
                warmup: 2,
                measured: 15,
                boundary: "all NodeIds in, (rel, count) rows out; direct: get and depth-1 \
                    traverse per node",
            },
        ];
        let mut lines = Vec::new();
        let mut valid = true;
        for case in &cases {
            let (line, ok) = measure_case(&store, case, &corpus)?;
            lines.push(line);
            valid &= ok;
        }
        Ok((lines, valid))
    }
}
