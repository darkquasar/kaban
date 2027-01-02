# Changelog

## 4.0.0

- Breaking: the database schema version is 15. A database written by 3.0.0 is refused and
  left unchanged; no upgrade path exists, so create a fresh project and re-ingest.
- Code layers in the project database: `kaban-index index --db <kaban.db>` imports the
  checked-out commit as one layer over its parent's, into the workspace `--workspace`
  names (default: the repository root's name) as the actor `--actor-id` names. One
  repository per project; another repository's commit is refused (`foreign_repository`).
- Breaking: per-commit `.cg.db` files, `kaban-index gc`, snapshot publication, snapshot
  discovery and attach are removed, with no compatibility path; re-import commits with
  `index --db`.
- A rebuild of the catalog container marks every code view `needs_reimport`; `doctor`
  lists them.
- A purge removes the record from every code view that holds it; compaction never
  restores it.
- `kaban compact` retention keeps the code layers of commits a ref or worktree of the
  current repository points at, and runs only when the database's code was imported
  from that repository. Outside a repository, when the database holds no code or another
  repository's, or when the refs cannot be read, retention is skipped for that pass and
  the report's `retention_skipped` key says why.
- A code import reserves memory against `catalog.maintenance_memory_mib` (default 1 GiB,
  at most half the physical memory) by row lifetime and imports nothing when a reservation
  does not fit. Larger repositories (about 500,000 lines of Go) need a larger value.
- A code import runs under its own deadline, `catalog.code_import_deadline_ms` (default
  five minutes), separate from `catalog.maintenance_deadline_ms`; `kaban-index` prints
  the import's size and that limit before it starts, and a refusal names the key.

## 3.0.0

- Native Apple Silicon support and focused macOS CI.
- Four full-profile package targets with PDF and Markdown splitting, exact notices,
  extracted-binary checks and unsigned/ad-hoc macOS installation instructions.
- External language producers remain separate installs; source defaults stay lean.


- SQLite storage, Tantivy text search, document ingestion and governance.
- SCIP code indexing, CLI commands and MCP interfaces.
- The `kaban bench` command with its required tests and fixtures.

Benchmark reports, schemas and shell/Python tooling live in the sibling specs
checkout at `../specs/kaban/archive/benchmarks/`.
