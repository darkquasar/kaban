# Unified database

Memory, documents, code layers and git history live in one project database. One kernel
commit in `kaban-storage-engine` (`Catalog::commit`) admits every write; derived index data sits
in one container file beside the database. This page says what shipped with spec 11, how to
maintain it, and where delivery reads or deviates from the spec.

```text
  producers                                    kernel [kaban-storage-engine]
  +---------------------------+  apply_batch   +----------------+  rows    +-----------+
  | kaban ingest              | =============> |                | =======> | kaban.db  |
  | kaban-index index --db    |                | Catalog::commit|          | rows +    |
  | kaban git-index <range>   |                | (one writer)   |          | catalog   |
  +---------------------------+                |                |          +-----------+
  +---------------------------+  store method  |                |  stage   +-----------+
  | remember, link, forget    | =============> |                | =======> | kaban.kbx |
  | kaban hook; ingest jobs:  |  (own catalog  |                |  extents | text,     |
  | job_submit, job_finish    |   transaction) +----------------+          | graph,    |
  +---------------------------+                        |                   | code      |
                                                       | publish           |           |
                                                       v                   +-----------+
                                               +----------------+   pin         ^
                                               | readers: serve,| ==============+
                                               | CLI, query     |   bytes
                                               +----------------+
```

## Files

- `kaban.db` (SQLite): the canonical rows (records, edges, documents, git commits and hunks,
  the change log, jobs) and the catalog of generations and extents. It is the source of truth.
- `kaban.kbx`, with `kaban.kbx.alloc` and `kaban.kbx.pins/`: derived extents. Text tiers (the
  Tantivy index), the memory graph base and layers, and one code view per imported commit
  (`code@<sha>`, a layer over its parent commit's view). Readers pin a generation, so a
  compaction never frees bytes a live reader can reach.
- `kaban-parquet/`: not present. The cold tier (ANA-02) is deferred, so the cold half of
  KER-08 has nothing to test until it lands.

## Writes are visible at return

Every producer commits through `Catalog::commit`. Ingest, code import and git history submit
one write batch (`apply_batch`); memory writes, hooks and the structured ingest jobs
(`job_submit`, `job_finish`) open their own catalog transaction through their store methods. There is no separate bulk importer. When a write returns,
every reader sees it, including a `kaban serve` that was already running: there is no
background projection or wait (KER-01, `crates/kaban/tests/visible_at_commit.rs`).

## Maintenance

- `kaban compact` seals pending text and graph operations into extents, folds layers, retires
  old code views (`catalog.view_retention`), punches freed ranges and checkpoints. Each pass
  also prunes the change log: it keeps the newest 100,000 rows behind the slowest registered
  consumer's cursor (behind the newest row when none is registered) and never deletes the
  newest row.
- `kaban reindex text|graph|all` rebuilds derived indexes from rows; records are never changed.
- `kaban doctor` checks the files, the catalog (`catalog_verify`) and the indexes.
  `--recover` first clears stale claims and reclaims unpublished ranges after a crash;
  `--vacuum` and `--optimize` are explicit, never automatic.
- A lost `kaban.kbx` rebuilds on an ordinary reopen: text and graph answers are unchanged. Code
  views cannot be rebuilt from rows, so each is marked `needs_reimport`; `doctor` names them
  (`views need reimport: code@<sha>`) and `kaban-index index --db` on those commits restores
  them (KER-08, `crates/kaban/tests/kbx_rebuild.rs`).

## Crash evidence

`kaban bench crash` (the `bench` feature) arranges live text, graph and code extents, kills a
child with SIGKILL at each of the seven catalog crash points, then recovers and verifies. This
is Linux kill-9 evidence: SIGKILL loses the process, not the page cache, so it is not
power-loss evidence. KER-02's power-loss windows are closed by construction (the sync order of
the commit) and are not exercised by a test.

## Deviations from the spec

- PC-2, no per-node fan-out cut. `traverse` is bounded only by `max_depth` and `limit`,
  ordered by depth then row id; a cut sets `truncated: true` and a request above a ceiling is
  refused naming the limit, not clamped. Each hop also stops after 1,500 new nodes, counting
  those `node_kinds` leaves out, so a walk can return fewer matching nodes than `limit` with
  `truncated: true`. Recall's graph expansion is capped per statement by
  `recall.expand_cap`.
- PC-3, code tools take a `commit`. Each `code_*` tool accepts an optional revision. It
  resolves to a full sha and answers from exactly that commit's view (`commit_not_indexed`
  when none was imported, no ancestor fallback), the same rows as `query` with
  `view: "code@<sha>"`.

## Readings and open follow-ups

- 3.2, GRA-02 latency: the 0.1 ms bound covers the graph expand only. The warm whole read and a
  fresh process's startup are reported as their own numbers.
- 3.3, GRA-02 WAL: the 4.2 KB per link bound covers the graph's own write (its sediment row).
  The whole single-link commit is reported as its own number.
- 4.6, PageRank: its floating-point accumulation follows local-id order, so "identical results"
  across databases holds only approximately for PageRank. The first scored query after a write
  pays the full tie-order preparation.
- 5.4, synthetic graph numbers: the wave 4 graph measurements are synthetic and do not certify
  GRA-02 on real data; the run on real data is still to do.
- 6.7, change-log retention: no requirement covers it. Today the compaction pass prunes it as
  described under Maintenance.
- 6.8, gazetteer scans: the gazetteer and finish-population queries filter edges on
  `source_id`, which no edge index covers, so each re-ingest scans every gazetteer edge. Open;
  no index change in this stream.
