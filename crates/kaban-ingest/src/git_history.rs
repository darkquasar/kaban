//! The git history producer (spec 11 T19, GIT-01..03, PC-16): every commit of a revision range
//! becomes a `Commit` row, each changed line range of its diff a `Hunk` row, written through
//! `apply_history_batch` one commit at a time, oldest first.
//!
//! ```text
//!   index_history(range)                              a shallow repository is refused
//!     | git rev-list --topo-order --reverse <range>   every commit of the range (no first-parent)
//!     | per commit (a failed git query fails that commit by name):
//!     |   git log -1 <commit>                            sha, parents, committer time, subject
//!     |   git diff-tree -p -U0 <first parent | empty tree> <commit>
//!     |   policy: path gated before hashing/storing, subject masked or dropped
//!     |   code@<commit> view? => innermost symbols of each hunk's new-side lines (TOUCHES)
//!     |   per changed Markdown path: git cat-file blob => prepare_document under the path's
//!     |     history source => Document/Section/Chunk rows, Commit -CHANGES-> Document,
//!     |     Hunk -TOUCHES-> chunks in its byte span, Chunk -MENTIONS-> view symbols it names
//!     |     (one dictionary per commit of the view's identifier-like symbol names)
//!     v
//!   apply_history_batch (EdgeDiff::None, edges stamped git_history)  =>  main, visible at commit
//! ```
//!
//! Every write is additive: a batch upserts rows under derived ids and names no edge diff, so a
//! rerun writes nothing new, a partial run never deletes an older fact, and a code view imported
//! later lets a rerun add the `TOUCHES` and `MENTIONS` edges a first run could not. `PARENT`
//! joins two stored commits whichever arrives second. A history document lives under its own
//! source (never the live document's), marked `history` with its path, and a row already
//! stored is not rewritten (the first writer keeps it, decided again in the store's
//! transaction): later versions add only the chunks they changed. A forgotten path (the
//! store's forget key) and an archived, forgotten or purged history Document take no version.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use kaban_codegraph::{CodeGraphReader, ReadError, SqliteCodeReader};
use kaban_core::git;
use kaban_core::process::{Exec, InheritedFds};
use kaban_core::{
    CodeKind, CommitSha, GraphStore, Lifecycle, NewNode, NodeId, Op, Producer, ViewName,
    WriteBatch, WriteCtx,
};
use kaban_policy::{AuditSigner, Policy};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::gate::gate_text;
use crate::hash::gate_path;
use crate::ids::{commit_id, document_id, history_source_id, hunk_id};
use crate::mentions::{Dictionary, find_mentions, mention_edges, symbol_dictionary};
use crate::{
    ChunkConfig, ExtractCtx, Format, GatedPath, IngestConfig, IngestError, PrepareRequest,
    PreparedDocument, build_batch, prepare_document,
};

/// The tree of a commit with no parent (SHA-1 repositories, the only kind kaban names).
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The repository a history run reads.
pub struct HistoryRepo<'a> {
    /// The repository root git runs in.
    pub root: &'a Path,
    /// The bound repository id (as the code views carry it, `CodeLayerInput::repo`): every
    /// derived id is scoped to it.
    pub repo_id: &'a str,
    /// Admits the git executable again for each invocation (kaban-index `trusted_git`); `None`
    /// refuses the run.
    pub admit: &'a dyn Fn() -> Option<Exec>,
    /// The inherited-descriptor policy of each invocation (`Refuse` in production).
    pub inherited_fds: InheritedFds,
    /// The store's code was imported from `repo_id` (the catalog's one-repository binding,
    /// `code_repository_is`): when not, or when the run's workspace holds no code file, no
    /// view is read and every commit is reported without one.
    pub code_bound: bool,
}

/// What a history run did. Shas only: no path or subject.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryReport {
    /// Commits written (or found unchanged), in range order.
    pub commits: Vec<String>,
    /// Hunks written (or found unchanged).
    pub hunks: usize,
    /// Hunk paths the policy refused: never hashed, stored or logged.
    pub paths_refused: usize,
    /// Commits with no live `code@<commit>` view of this repository: their hunks carry no
    /// symbol `TOUCHES`.
    pub without_view: Vec<String>,
    /// Commits whose metadata, diff or changed Markdown blob git could not produce (over the
    /// output cap among them), with the failure class; nothing of them is written.
    pub failed: Vec<(String, String)>,
    /// Markdown versions with no chunks: the document pipeline blocked or failed them. Their
    /// commit and hunks are indexed.
    pub documents_skipped: usize,
}

/// Index every commit of `range` (git revision-range syntax) of `repo` into `store`.
///
/// # Errors
/// [`IngestError::History`] when git cannot be admitted or started, cannot enumerate the
/// range, or the repository is shallow (a boundary commit lists no parent), or a code view
/// cannot be read for another reason than being absent; [`IngestError::Store`] for a failed
/// batch. Commits written before the failure stay.
pub fn index_history(
    store: &Arc<dyn GraphStore>,
    policy: &Policy,
    signer: &dyn AuditSigner,
    repo: &HistoryRepo<'_>,
    range: &str,
    ctx: &WriteCtx,
) -> Result<HistoryReport, IngestError> {
    if range.starts_with('-') {
        return Err(IngestError::History("range is not a revision".into()));
    }
    // a shallow boundary commit lists no parent: indexing it would store false root ancestry
    // and its whole tree as additions that no additive rerun removes
    if repo
        .query_all(&["rev-parse", "--is-shallow-repository"])?
        .trim_ascii()
        == b"true"
    {
        return Err(IngestError::History("shallow repository refused".into()));
    }
    let listing = repo.query_all(&[
        "rev-list",
        "--topo-order",
        "--reverse",
        "--end-of-options",
        range,
        "--",
    ])?;
    // a view whose code another workspace imported is no view of this run: its symbols are
    // not the run's to link (one probe per run: the code of a store is one workspace's)
    let views = repo.code_bound
        && !store
            .list_nodes(CodeKind::File.stored(), ctx.workspace_id.as_str(), 0, 1)?
            .is_empty();
    let mut run = Run {
        store,
        policy,
        signer,
        repo,
        views,
        ctx,
        children: stored_children(store.as_ref(), repo.repo_id, ctx)?,
        report: HistoryReport::default(),
    };
    for sha in listing.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let sha = std::str::from_utf8(sha)
            .ok()
            .and_then(CommitSha::parse)
            .ok_or_else(|| IngestError::History("unreadable commit listing".into()))?;
        // metadata per commit: one over the output cap fails that commit, not the range
        let line = match repo.query(&[
            "log",
            "-1",
            "--no-notes",
            "--format=%H%x00%P%x00%ct%x00%s",
            "--end-of-options",
            sha.as_str(),
            "--",
        ])? {
            Ok(line) => line,
            Err(e) => {
                run.report
                    .failed
                    .push((sha.as_str().to_owned(), e.to_string()));
                continue;
            }
        };
        let commit = parse_commit(line.strip_suffix(b"\n").unwrap_or(&line))?;
        let base = commit.parents.first().map_or(EMPTY_TREE, String::as_str);
        let diff = match repo.query(&[
            "-c",
            "core.quotePath=false",
            "diff-tree",
            "-r",
            "-p",
            "-U0",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base,
            commit.sha.as_str(),
            "--",
        ])? {
            Ok(diff) => diff,
            Err(e) => {
                let failed = (commit.sha.as_str().to_owned(), e.to_string());
                run.report.failed.push(failed);
                continue;
            }
        };
        run.commit(&commit, &diff)?;
    }
    Ok(run.report)
}

impl HistoryRepo<'_> {
    /// One strict git query in the repository root, git admitted again for it. A refused
    /// admission or start is the run's failure (`Err`, its cause kept); any other git failure
    /// is the query's (`Ok(Err)`), for the caller to name.
    fn query(&self, args: &[&str]) -> Result<Result<Vec<u8>, git::GitError>, IngestError> {
        let exec = (self.admit)().ok_or_else(|| IngestError::History("git not admitted".into()))?;
        match git::query(exec, self.inherited_fds, self.root, args) {
            Err(git::GitError::Spawn(cause)) => Err(IngestError::History(format!(
                "git could not be started: {cause}"
            ))),
            other => Ok(other),
        }
    }

    /// The blob at `path` in `commit`, git admitted again for it; failures as [`Self::query`].
    fn blob(
        &self,
        commit: &str,
        path: &GatedPath,
    ) -> Result<Result<Vec<u8>, git::GitError>, IngestError> {
        let exec = (self.admit)().ok_or_else(|| IngestError::History("git not admitted".into()))?;
        let path = path.relative_path();
        match git::blob(exec, self.inherited_fds, self.root, commit, path) {
            Err(git::GitError::Spawn(cause)) => Err(IngestError::History(format!(
                "git could not be started: {cause}"
            ))),
            other => Ok(other),
        }
    }

    /// [`Self::query`] whose every failure is the run's.
    fn query_all(&self, args: &[&str]) -> Result<Vec<u8>, IngestError> {
        self.query(args)?
            .map_err(|e| IngestError::History(e.to_string()))
    }
}

/// One history run's context and its growing report.
struct Run<'a> {
    store: &'a Arc<dyn GraphStore>,
    policy: &'a Policy,
    /// Keys the document pipeline's hashes.
    signer: &'a dyn AuditSigner,
    repo: &'a HistoryRepo<'a>,
    /// The repository's code views are read (bound and imported by the run's workspace).
    views: bool,
    ctx: &'a WriteCtx,
    /// Stored commits by parent sha, read once at the start.
    children: BTreeMap<String, Vec<NodeId>>,
    report: HistoryReport,
}

impl Run<'_> {
    /// Write `commit` and the hunks of its `diff` in one batch: its row, its hunks with
    /// `IN_COMMIT` and `TOUCHES`, `PARENT` to every stored parent and from every stored child,
    /// and each changed Markdown path's version ([`Self::document`]). A blob git cannot
    /// produce fails the commit by name and drops its batch: no partial commit is written.
    fn commit(&mut self, commit: &Commit, diff: &[u8]) -> Result<(), IngestError> {
        let sha = commit.sha.as_str();
        let repo_id = self.repo.repo_id;
        let view = if self.views {
            SqliteCodeReader::at(self.store.clone(), ViewName::Code(commit.sha.clone()))
        } else {
            // the store's code is another repository's or workspace's (or none): no view is
            // this commit's
            Err(ReadError::Unavailable)
        };
        let reader = match view {
            Ok(reader) => Some(reader),
            Err(ReadError::Unavailable) => {
                self.report.without_view.push(sha.to_owned());
                None
            }
            Err(e) => return Err(IngestError::History(format!("{sha}: {e}"))),
        };
        let ws = &self.ctx.workspace_id;
        let id = commit_id(ws, repo_id, sha);
        // a refused subject is dropped, a redacted one masked; the commit is indexed either way
        let subject = gate_text(self.policy, &commit.subject)
            .map_or_else(|_| String::new(), |(s, _)| s.into_owned());
        let mut ops = vec![Op::UpsertNode {
            id: id.clone(),
            node: NewNode {
                kind: "git:Commit".into(),
                text: subject,
                props: Some(json!({
                    "sha": sha,
                    "parents": commit.parents.join(" "),
                    "committed_at": commit.committed_at,
                })),
                ..NewNode::default()
            },
        }];
        let mut edges = Vec::new();
        for parent in &commit.parents {
            let parent = commit_id(ws, repo_id, parent);
            if self.store.get(&parent, false)?.is_some() {
                edges.push(edge(&id, &parent, "git:PARENT"));
            }
        }
        for child in self.children.get(sha).into_iter().flatten() {
            edges.push(edge(child, &id, "git:PARENT"));
        }
        // the Markdown hunks of each path still on the new side, for its document version
        let mut documents: BTreeMap<String, Vec<(NodeId, Hunk)>> = BTreeMap::new();
        let mut hunks = 0;
        for hunk in parse_hunks(diff, self.policy, &mut self.report) {
            let hunk_id = hunk_id(&id, &hunk.path, hunk.ranges);
            let [old_start, old_len, new_start, new_len] = hunk.ranges;
            ops.push(Op::UpsertNode {
                id: hunk_id.clone(),
                node: NewNode {
                    kind: "git:Hunk".into(),
                    text: hunk.path.relative_path().to_owned(),
                    props: Some(json!({
                        "path": hunk.path.relative_path(),
                        "old_start": old_start,
                        "old_len": old_len,
                        "new_start": new_start,
                        "new_len": new_len,
                    })),
                    ..NewNode::default()
                },
            });
            edges.push(edge(&hunk_id, &id, "git:IN_COMMIT"));
            for symbol in touched(reader.as_ref(), &hunk)? {
                edges.push(edge(&hunk_id, &symbol, "git:TOUCHES"));
            }
            hunks += 1;
            if hunk.in_new && is_markdown(hunk.path.relative_path()) {
                let path = hunk.path.relative_path().to_owned();
                documents.entry(path).or_default().push((hunk_id, hunk));
            }
        }
        // one read of the view's symbol names per commit, its dictionary shared by the documents
        let dictionary = match &reader {
            Some(reader) if !documents.is_empty() => view_dictionary(self.policy, reader)?,
            _ => None,
        };
        for version in documents.values() {
            let dictionary = dictionary.as_ref();
            if let Err(e) = self.document(commit, &id, version, dictionary, &mut ops, &mut edges)? {
                self.report.failed.push((sha.to_owned(), e.to_string()));
                return Ok(());
            }
        }
        ops.append(&mut edges);
        // `WriteBatch::new` keeps `EdgeDiff::None`: nothing older is ever deleted
        let written = self
            .store
            .apply_history_batch(WriteBatch::new(ws.clone(), ops), self.ctx)?;
        if written.stale_source != 0 {
            // A path was forgotten or its Document became inactive during preparation.
            self.report.failed.push((
                sha.to_owned(),
                "a history target changed meanwhile".to_owned(),
            ));
            return Ok(());
        }
        self.report.hunks += hunks;
        self.report.commits.push(sha.to_owned());
        Ok(())
    }

    /// The version at `commit` of the Markdown path of `hunks` (each with its id): its blob
    /// prepared under the path's history source, the rows not yet stored added to `nodes`,
    /// and to `edges` `CHANGES` from the commit (`commit_id`), each hunk's `TOUCHES`
    /// to the chunks its new-side lines fall in, and with the view's `dictionary` `MENTIONS`
    /// from each chunk to the symbols it names. A version the pipeline blocks or fails is
    /// counted in [`HistoryReport::documents_skipped`]; a blob git cannot produce is the
    /// inner `Err`, for the caller to fail the commit with.
    fn document(
        &mut self,
        commit: &Commit,
        commit_id: &NodeId,
        hunks: &[(NodeId, Hunk)],
        dictionary: Option<&Dictionary>,
        nodes: &mut Vec<Op>,
        edges: &mut Vec<Op>,
    ) -> Result<Result<(), git::GitError>, IngestError> {
        let Some((_, first)) = hunks.first() else {
            return Ok(Ok(()));
        };
        let path = &first.path;
        let ws = &self.ctx.workspace_id;
        // a path forgotten in the workspace stays forgotten (owner decision 2026-12-29): no
        // version of it is written again, by a rerun, a newer commit or any repository's run
        if self
            .store
            .path_forgotten(ws.as_str(), path.relative_path())?
        {
            return Ok(Ok(()));
        }
        let source = history_source_id(ws, self.repo.repo_id, path);
        // an archived, forgotten or purged history Document of this repository takes no later
        // version: its rows stay as they are and the range goes on
        if self
            .store
            .get(&document_id(&source), true)?
            .is_some_and(|n| n.lifecycle != Lifecycle::Active)
        {
            return Ok(Ok(()));
        }
        let bytes = match self.repo.blob(commit.sha.as_str(), path)? {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Err(e)),
        };
        let request = PrepareRequest {
            source: &source,
            path,
            format: Format::Markdown,
            size: bytes.len() as u64,
            mtime: commit.committed_at,
            bytes: &bytes,
            config_hash: "",
        };
        let cfg = IngestConfig::default();
        let deadline = Instant::now() + cfg.doc_timeout;
        let extract = ExtractCtx::new(CancellationToken::new(), deadline, source.clone());
        let chunking = ChunkConfig::default();
        let prepared = prepare_document(self.policy, self.signer, &extract, &request, &chunking);
        let Ok(PreparedDocument::Ready { graph }) = prepared else {
            self.report.documents_skipped += 1;
            return Ok(Ok(()));
        };
        for op in build_batch(&graph, &[], None, &[], &cfg, ws).ops {
            match op {
                // the first writer keeps the row: a live, older or forgotten row stays as is
                Op::UpsertNode { ref id, .. } if self.store.get(id, true)?.is_some() => {}
                Op::UpsertEdge {
                    src,
                    dst,
                    rel,
                    props,
                } => edges.push(Op::UpsertEdge {
                    src,
                    dst,
                    rel,
                    props: props.or_else(|| Some(stamp())),
                }),
                Op::UpsertNode { id, mut node } => {
                    mark(&mut node, path.relative_path(), &graph.document.id);
                    nodes.push(Op::UpsertNode { id, node });
                }
                op => nodes.push(op),
            }
        }
        edges.push(edge(commit_id, &graph.document.id, "git:CHANGES"));
        let chunks: Vec<_> = graph.sections.iter().flat_map(|s| &s.chunks).collect();
        let lines = line_starts(&bytes);
        for (hunk_id, hunk) in hunks {
            let (from, to) = hunk.new_lines();
            let start = lines.get(from as usize).copied().unwrap_or(bytes.len());
            let end = lines.get(to as usize + 1).copied().unwrap_or(bytes.len());
            let (start, end) = (start as u64, end as u64);
            for chunk in chunks
                .iter()
                .filter(|c| c.props.byte_start < end && c.props.byte_end > start)
            {
                edges.push(edge(hunk_id, &chunk.id, "git:TOUCHES"));
            }
        }
        let Some(dictionary) = dictionary else {
            return Ok(Ok(()));
        };
        for chunk in &chunks {
            let mentions = find_mentions(dictionary, &chunk.id, &chunk.props.text);
            edges.extend(mention_edges(
                &mentions,
                Producer::GitHistory,
                source.as_str(),
            ));
        }
        Ok(Ok(()))
    }
}

/// The dictionary of the symbol names of `reader`'s view that are [`identifier_like`] (`None`
/// when there are none), read once for a commit's documents.
fn view_dictionary(
    policy: &Policy,
    reader: &SqliteCodeReader,
) -> Result<Option<Dictionary>, IngestError> {
    let mut names = reader
        .symbol_names()
        .map_err(|e| IngestError::History(format!("code view: {e}")))?;
    names.retain(|(name, _)| identifier_like(name));
    if names.is_empty() {
        return Ok(None);
    }
    symbol_dictionary(policy, &names).map(Some)
}

/// One commit as `git log` listed it.
struct Commit {
    sha: CommitSha,
    parents: Vec<String>,
    committed_at: i64,
    subject: String,
}

/// `<sha>\0<parents>\0<committer time>\0<subject>`.
fn parse_commit(line: &[u8]) -> Result<Commit, IngestError> {
    let malformed = || IngestError::History("unreadable commit listing".into());
    let mut fields = line.splitn(4, |&b| b == 0);
    let mut text = || std::str::from_utf8(fields.next().unwrap_or_default()).ok();
    let sha = text().and_then(CommitSha::parse).ok_or_else(malformed)?;
    let parents = text().ok_or_else(malformed)?;
    let parents = parents
        .split_whitespace()
        .map(|p| CommitSha::parse(p).map(|p| p.as_str().to_owned()))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(malformed)?;
    let committed_at = text().and_then(|t| t.parse().ok()).ok_or_else(malformed)?;
    // the subject is free text: decoded leniently here, gated before it is stored
    let subject = String::from_utf8_lossy(fields.next().unwrap_or_default()).into_owned();
    Ok(Commit {
        sha,
        parents,
        committed_at,
        subject,
    })
}

/// The stored commits of `repo_id` by parent sha: the children a newly arriving commit joins
/// with `PARENT`.
fn stored_children(
    store: &dyn GraphStore,
    repo_id: &str,
    ctx: &WriteCtx,
) -> Result<BTreeMap<String, Vec<NodeId>>, IngestError> {
    const PAGE: usize = 500;
    let mut children: BTreeMap<String, Vec<NodeId>> = BTreeMap::new();
    let workspace = ctx.workspace_id.as_str();
    for offset in (0..).step_by(PAGE) {
        let page = store.list_nodes("git:Commit", workspace, offset, PAGE)?;
        for node in &page {
            let sha = node.props["sha"].as_str().unwrap_or_default();
            let id = commit_id(&ctx.workspace_id, repo_id, sha);
            // another repository's commit derives another id
            if node.id != id.as_str() {
                continue;
            }
            let parents = node.props["parents"].as_str().unwrap_or_default();
            for parent in parents.split_whitespace() {
                children
                    .entry(parent.to_owned())
                    .or_default()
                    .push(id.clone());
            }
        }
        if page.len() < PAGE {
            break;
        }
    }
    Ok(children)
}

/// One hunk of a diff: its gated path and header ranges.
struct Hunk {
    path: GatedPath,
    /// `[old_start, old_len, new_start, new_len]`.
    ranges: [u32; 4],
    /// The new side holds the path (not a deletion of the whole file).
    in_new: bool,
}

impl Hunk {
    /// The 0-based new-side lines the hunk covers: its added lines, or for a pure deletion
    /// the surviving neighbours around it.
    fn new_lines(&self) -> (u32, u32) {
        let [_, _, start, len] = self.ranges;
        if len == 0 {
            (start.saturating_sub(1), start)
        } else {
            (start - 1, start + len - 2)
        }
    }
}

/// The hunks of `git diff-tree -p -U0` output, every path gated before anything else sees it.
fn parse_hunks(diff: &[u8], policy: &Policy, report: &mut HistoryReport) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    let mut header = false;
    let mut old: Option<Vec<u8>> = None;
    // the current file: its gated path and whether the new side holds it; `None` skips it
    let mut file: Option<(GatedPath, bool)> = None;
    for line in diff.split(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            header = true;
            old = None;
            file = None;
        } else if header && line.starts_with(b"--- ") {
            old = decode_path(&line[4..], b"a/");
        } else if header && line.starts_with(b"+++ ") {
            let new = decode_path(&line[4..], b"b/");
            let in_new = new.is_some();
            file = new.or(old.take()).and_then(|raw| {
                // a name that is not UTF-8 is refused like a policy refusal: counted, never kept
                let path = std::str::from_utf8(&raw)
                    .ok()
                    .and_then(|raw| gate_path(policy, raw).ok());
                if path.is_none() {
                    report.paths_refused += 1;
                }
                path.map(|path| (path, in_new))
            });
        } else if line.starts_with(b"@@ ") {
            header = false;
            if let (Some((path, in_new)), Some(ranges)) = (&file, parse_ranges(line)) {
                hunks.push(Hunk {
                    path: path.clone(),
                    ranges,
                    in_new: *in_new,
                });
            }
        }
    }
    hunks
}

/// The name bytes of a `--- a/<path>` or `+++ b/<path>` operand: the tab git appends after a
/// name holding a space dropped, a quoted name unquoted, the prefix stripped. `None` for
/// `/dev/null` (or a quoting git never writes).
fn decode_path(operand: &[u8], prefix: &[u8]) -> Option<Vec<u8>> {
    let operand = operand.strip_suffix(b"\t").unwrap_or(operand);
    let name = match operand.strip_prefix(b"\"") {
        Some(quoted) => unquote(quoted.strip_suffix(b"\"")?)?,
        None => operand.to_vec(),
    };
    name.strip_prefix(prefix).map(<[u8]>::to_vec)
}

/// The bytes of a name git C-quoted (`\t`, `\n`, `\"`, `\\`, the other C escapes and `\ooo`
/// octal for any other byte it escapes).
fn unquote(quoted: &[u8]) -> Option<Vec<u8>> {
    let mut name = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            name.push(byte);
            continue;
        }
        name.push(match bytes.next()? {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            first @ b'0'..=b'3' => {
                let mut octal = first - b'0';
                for _ in 0..2 {
                    let digit = bytes.next().filter(|d| (b'0'..=b'7').contains(d))?;
                    octal = octal * 8 + (digit - b'0');
                }
                octal
            }
            other => other,
        });
    }
    Some(name)
}

/// `@@ -<old>[,<len>] +<new>[,<len>] @@`: only the two range fields are decoded, the function
/// context git appends after the closing `@@` is free text in any encoding.
fn parse_ranges(line: &[u8]) -> Option<[u32; 4]> {
    let mut parts = line
        .split(|&b| b == b' ')
        .skip(1)
        .map(|part| std::str::from_utf8(part).ok());
    let side = |part: Option<Option<&str>>, sign: char| -> Option<(u32, u32)> {
        let part = part.flatten()?.strip_prefix(sign)?;
        match part.split_once(',') {
            Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
            None => Some((part.parse().ok()?, 1)),
        }
    };
    let (old_start, old_len) = side(parts.next(), '-')?;
    let (new_start, new_len) = side(parts.next(), '+')?;
    Some([old_start, old_len, new_start, new_len])
}

/// The innermost symbols of the hunk's new-side lines at the commit's view, each once.
fn touched(
    reader: Option<&SqliteCodeReader>,
    hunk: &Hunk,
) -> Result<BTreeSet<NodeId>, IngestError> {
    let read = |e: ReadError| IngestError::History(format!("code view: {e}"));
    let Some(reader) = reader.filter(|_| hunk.in_new) else {
        return Ok(BTreeSet::new());
    };
    let Some(file) = reader
        .node(&format!("file:{}", hunk.path.relative_path()))
        .map_err(read)?
    else {
        return Ok(BTreeSet::new());
    };
    let rows = reader
        .nodes_in_enclosing_ranges(&file.id, &[hunk.new_lines()])
        .map_err(read)?;
    Ok(rows.into_iter().map(|row| row.id).collect())
}

/// Mark a version's Document, Section or Chunk `history` with its `path`: the store tells
/// history rows from live ones by the mark (listing, jobs, `forget_path`, first writer), not
/// by their edges.
fn mark(node: &mut NewNode, path: &str, document: &NodeId) {
    if !matches!(node.kind.as_str(), "Document" | "Section" | "Chunk") {
        return;
    }
    let mut props = match node.props.take() {
        Some(Value::Object(props)) => props,
        _ => serde_json::Map::new(),
    };
    props.insert("history".into(), Value::Bool(true));
    props.insert("path".into(), Value::String(path.to_owned()));
    if node.kind != "Document" {
        props.insert(
            "history_document".into(),
            Value::String(document.to_string()),
        );
    }
    node.props = Some(Value::Object(props));
}

/// The producer stamp every history edge carries (the store moves it to the edge's column).
fn stamp() -> Value {
    json!({"producer": Producer::GitHistory.as_str()})
}

/// A history edge `src -rel-> dst`, stamped.
fn edge(src: &NodeId, dst: &NodeId, rel: &str) -> Op {
    Op::UpsertEdge {
        src: src.clone(),
        dst: dst.clone(),
        rel: rel.into(),
        props: Some(stamp()),
    }
}

/// A path the Markdown extractor reads (as the walker chooses it).
fn is_markdown(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// A symbol name shaped like a code identifier (S5's filter): 4 or more bytes, only
/// alphanumerics and `_`, with an `_` or an uppercase letter after the first character:
/// `build_dictionary`, `SqliteStore`; not a plain word like `alpha` or `Alpha`.
fn identifier_like(name: &str) -> bool {
    name.len() >= 4
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && (name.contains('_') || name.chars().skip(1).any(char::is_uppercase))
}

/// The byte offset of every line start of `bytes` (line 0 at 0).
fn line_starts(bytes: &[u8]) -> Vec<usize> {
    std::iter::once(0)
        .chain(
            bytes
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        )
        .collect()
}
