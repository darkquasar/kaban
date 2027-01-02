# kaban

Local, policy-gated memory and code context for coding agents. Kaban stores
records and their relationships in SQLite, retrieves them with lexical and graph
search, and exposes the same service through a CLI and an MCP stdio server.
It does not call a hosted model or run a network listener.

[Kaban 3.0.0-alpha.1 is available as a Linux prerelease](https://github.com/darkquasar/kaban/releases/tag/v3.0.0-alpha.1).
Packages target Linux x86-64 GNU, x86-64 musl and ARM64 GNU. Each archive includes
the separate `kaban` and `kaban-index` executables.
Version 4.0.0 provides full-profile packages for all three Linux targets and native
Apple Silicon. See the [releases page](https://github.com/darkquasar/kaban/releases)
for available downloads. Checksum-verified two-binary installation,
unsigned macOS approval and updates are in the release guide.
See [release workflow, runtime requirements and limitations](docs/developer/RELEASE.md).
For contributor orientation and preserved branch/evidence state, see [CODEBASE.md](CODEBASE.md).

## Build and first use

Use the Rust toolchain pinned in `rust-toolchain.toml` (1.99.0, also the MSRV)
and a native C compiler for bundled SQLite. From this checkout:

```sh
cargo build --release --locked -p kaban -p kaban-index \
  --features kaban-ingest/pdf,kaban-ingest/md-splitter

# Run from your project directory; supply a policy you have reviewed.
# The database is created on first open.
mkdir -p -m 700 "$HOME/.kaban"
export KABAN_DB="$HOME/.kaban/kaban.db"
export KABAN_POLICY="/absolute/path/to/reviewed-policy.yaml"
kaban remember Fact "The integration database uses SQLite" --tag storage
kaban recall "integration database"
kaban serve
```

Put `target/release/kaban` and `target/release/kaban-index` on your PATH first,
or use their absolute paths. Start a policy from [examples/policy.yaml](examples/policy.yaml);
if `--policy`/`KABAN_POLICY` is omitted, only built-in rules apply.
Keep the database and key directory in trusted, private parent directories.
`serve` (also the default when no subcommand is given) speaks MCP on stdin/stdout;
logs go to stderr. Do not type interactive commands into its protocol stream.

[Register your agent](docs/developer/REGISTER.md) for Claude Code, Codex, pi or Cursor,
and optionally install the [host/git hooks](hooks/README.md).
[Configuration](docs/developer/CONFIG.md) covers workspace binding, policies and engine budgets.

## What you can do

- Remember Facts, Decisions, Conventions, Failures and Episodes; recall matching
  cards and follow their graph relationships.
- Ingest Markdown and text documents with `kaban ingest docs/`; unchanged input
  is skipped. Structured ingestion provides bounded briefs for a host extractor,
  not an embedded model. See [ingestion](docs/developer/INGEST.md) for dialects, jobs and limits.
- Explicitly index a trusted repository with `kaban-index`, then read definitions,
  references, members, tests and context through the read-only `code_*` MCP tools.
  See [code graph](docs/developer/code-graph.md) before granting trust: indexing can execute
  repository tooling; isolation availability and snapshot provenance matter.
  `serve` and hooks never launch the indexer. Without an imported layer for the
  commit or a recent ancestor, code tools report `no_snapshot`.
- Record git history with `kaban git-index <REV_RANGE>`: commits and their hunks
  become rows linked to the symbols they touch, read by the `intro` and `blame` tools.

Memory, documents, code layers and history share one project database; see
[unified database](docs/developer/UNIFIED-DB.md) for its files and maintenance.

## Commands

`kaban --help` lists them. `serve` (the default) speaks MCP; the rest print one JSON
document. `link` and `traverse` are MCP tools only.

- Memory: `remember`, `recall`, `query`, `forget`
- Input: `ingest`, `git-index`, `hook`
- Maintenance: `compact`, `reindex`, `doctor`, `rescan`, `stats`
- Policy and schema: `scan`, `ontology`
- Measurement: `bench`

Stable download builds include PDF and semantic Markdown splitting. Cargo source
defaults remain `ingest` (Markdown/plain text) and `code-graph`; PDF/splitting are
explicit source feature choices:

```sh
cargo build --release -p kaban --features kaban-ingest/pdf
cargo build --release -p kaban --no-default-features
```

PDF uses `pdf_oxide`, with no fallback/OCR backend; an image-only PDF has no
extracted text. A build without PDF records PDF extraction as failed rather than
silently switching engines. The minimal build omits ingestion and code-tool
adapters, not every code-graph dependency. See [third-party licensing](docs/developer/THIRD_PARTY.md)
for feature-specific obligations.

## Boundaries and status

The denylist gates writes and rechecks reads under current policy; it is not a
guarantee that every possible secret will be detected. Existing database copies,
backups and filesystem snapshots remain separate sensitive copies.
A purge cannot erase those copies or guarantee physical erasure of SQLite free
pages; see `kaban doctor --vacuum`.

There is no working HTTP/REST transport or OpenAPI service. `serve --http` is a
rejected placeholder, not a listener. Embedding retrieval, `ask`/workflow
orchestration, `code_impact` and an automatic indexing loop are not delivered.
M6 two-store/personal-memory work is cancelled, not scheduled for a later version.
No refreshed Docker image is part of this release.

[Release notes](docs/developer/RELEASE.md) describe package validation and its limits.
[Offline Mintlify-structured user documentation](docs/index.mdx)
is available in the checkout; this is not a hosted documentation deployment.

## Development and licence

The workspace separates model/store, policy, service/API, CLI/MCP adapters,
document ingestion, code-graph reading and the explicit indexer. The
[historical delivery protocol](../specs/kaban/00-project/archive/PROTOCOL.md) records earlier
contribution gates; local Rust conventions live in `docs/developer/rust-style/`.

For CI commands, see [developer CI](docs/developer/CI.md). The
[Tart runner image](runners/tart/README.md) contains the Packer recipe and setup
inputs for a local Linux ARM64 environment on Apple silicon.

Apache-2.0 for Kaban; see [LICENSE](LICENSE), [NOTICE](NOTICE) and
[third-party sources and redistribution gaps](docs/developer/THIRD_PARTY.md).
