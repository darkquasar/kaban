//! `KabanApi::remember` and its helpers: the gated memory write with typed props, inline links
//! and `CodeRef` refs.

use super::{KabanApi, MAX_PATH_SCOPE, MAX_PROPS_BYTES, check_unit};
use crate::coderef::{self, coderef_text, dup_key};
use crate::control::ControlPath;
use crate::error::ApiError;
use crate::ontology::validate_kind_props;
use crate::types::{CodeRefWire, RememberRequest, RememberResponse, RememberStatus};
use kaban_codegraph::HeadInput;
use kaban_core::ontology::resolve::normalise_stored;
use kaban_core::{
    CodeRef, LinkReq, NewNode, Node, NodeId, RememberOutcome, StoreScope, WorkspaceId,
};
use std::sync::Arc;

const MAX_TAGS: usize = 32;
const MAX_LINKS: usize = 32;
const MAX_REFS: usize = 32;

/// The `id` of every `props.evidence[]` entry (gated props; non-object entries are skipped).
fn evidence_ids(props: Option<&serde_json::Value>) -> Vec<String> {
    props
        .and_then(|p| p.get("evidence"))
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|e| e.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

impl KabanApi {
    /// Store a memory node (with inline links and `CodeRef` refs) after the denylist gate
    /// (core-spec F1): `props` are validated against the kind's `props_schema` (engine-spec
    /// EN-F3; the shipped Decision, Convention and Failure schemas are the typed structs'); a
    /// kind with `dedup: title+scope` (the shipped Decision) reports active near-duplicates of
    /// its kind (same normalized title and `path_scope`) and is still created.
    ///
    /// # Errors
    /// `Invalid` for bound violations, typed-props violations (`props.<field>`), a ref's
    /// `symbol` grammar (`refs[].symbol: symbol_invalid`), an unresolvable derivation
    /// (`refs[].name_path: ambiguous_symbol`), a `snapshot_commit` that canonicalises to no one
    /// commit (`refs[].snapshot_commit`), an `observed_at` off the RFC 3339 shape
    /// (`refs[].observed_at`) and `scope: personal` (M6), `Rejected` for denylist hits, store
    /// errors otherwise; nothing is stored on error.
    #[allow(clippy::needless_pass_by_value)] // core-plan §6 interface: requests are taken by value
    pub fn remember(&self, p: RememberRequest) -> Result<RememberResponse, ApiError> {
        if p.tags.len() > MAX_TAGS || p.links.len() > MAX_LINKS {
            return Err(ApiError::Invalid("too many tags or links".into()));
        }
        if p.refs.len() > MAX_REFS || p.path_scope.len() > MAX_PATH_SCOPE {
            return Err(ApiError::Invalid(
                "too many refs or path_scope entries".into(),
            ));
        }
        if p.scope == Some(StoreScope::Personal) {
            return Err(ApiError::Invalid("scope personal lands in M6".into()));
        }
        if let Some(props) = &p.props
            && props.to_string().len() > MAX_PROPS_BYTES
        {
            return Err(ApiError::Invalid("props too large".into()));
        }
        check_unit("confidence", p.confidence)?;
        check_unit("importance", p.importance)?;
        if p.workspace_id.as_deref() == Some(WorkspaceId::ALL) {
            return Err(ApiError::Invalid(
                "workspace_id \"*\" selects every workspace on reads and cannot be written".into(),
            ));
        }
        let mut red = Vec::new();
        let t = "remember";
        // The workspace is gated first and the write context is built from the sanitized value,
        // so a redact-class workspace never reaches the store raw (review R1-1).
        let workspace_id = match &p.workspace_id {
            Some(s) => self.gate(t, "workspace_id", s, &mut red)?,
            None => self.config.workspace.as_str().to_owned(),
        };
        let ctx = self.write_ctx(Some(workspace_id.as_str()));
        // joined view first, so a phrase split across fields is still caught
        let joined = [
            Some(p.kind.as_str()),
            Some(p.text.as_str()),
            p.summary.as_deref(),
            p.workspace_id.as_deref(),
            p.session_id.as_deref(),
            p.agent_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(p.tags.iter().map(String::as_str))
        .chain(p.path_scope.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
        self.gate_joined(t, "all", &joined)?;
        // the gated kind in its canonical stored spelling (E1.9a RE3-2: `adr:Decision` is
        // `Decision`, `user:Widget` is `Widget`), the one name every registry lookup below and
        // the store's placement judge; a foreign qualified name is itself
        let kind = normalise_stored(&self.gate(t, "kind", &p.kind, &mut red)?);
        let text = self.gate(t, "text", &p.text, &mut red)?;
        let summary = match &p.summary {
            Some(s) => Some(self.gate(t, "summary", s, &mut red)?),
            None => None,
        };
        let mut tags = Vec::new();
        for s in &p.tags {
            tags.push(self.gate(t, "tag", s, &mut red)?);
        }
        // stored as its canonical set (R3-6), the denominator of its F14 currency
        let path_scope = crate::path_scope::canonical_path_scope(&self.gate_all(
            t,
            "path_scope",
            &p.path_scope,
            &mut red,
        )?);
        let session_id = match &p.session_id {
            Some(s) => Some(self.gate(t, "session_id", s, &mut red)?),
            None => None,
        };
        let agent_id = match &p.agent_id {
            Some(s) => Some(self.gate(t, "agent_id", s, &mut red)?),
            None => None,
        };
        let props = match &p.props {
            Some(v) => Some(self.gate_json(t, "props", v, &mut red)?),
            None => None,
        };
        // kind props against the kind's `props_schema` in the registry (engine-spec EN-F3; keys
        // were gated above, so the error names a gated key at most)
        validate_kind_props(
            &self.registry,
            &kind,
            props
                .as_ref()
                .unwrap_or(&serde_json::Value::Object(serde_json::Map::new())),
        )?;
        // refs: every wire field is gated (`info` included: scanned, then dropped), the symbol
        // grammar, the commit canonicalisation and the derivation run on the gated values
        // (G1-F9, G1-S4, SO-2), then the stored form is a CodeRef node whose text is its
        // canonical fields (M3-2). The head is fetched once per call and only when a ref needs it.
        let head = if p.refs.iter().any(needs_head) {
            self.head_for_refs()
        } else {
            None
        };
        let mut refs: Vec<NewNode> = Vec::new();
        for w in &p.refs {
            let gated = self.gate_coderef(t, w, &mut red)?;
            let gated = self.verify_coderef(t, &mut red, gated, head.as_deref(), &workspace_id)?;
            let stored = CodeRef::try_from(gated)?;
            refs.push(NewNode {
                kind: "CodeRef".into(),
                text: coderef_text(&stored),
                summary: Some(match &stored.name_path {
                    Some(n) => format!("{}:{n}", stored.relative_path),
                    None => stored.relative_path.clone(),
                }),
                repo: Some(stored.repo.clone()),
                props: serde_json::to_value(&stored).ok(),
                ..Default::default()
            });
        }
        // the same (rel, from, to) named twice in one request is one edge (review R1-8); the
        // ids are control (validated by shape, scanned only when malformed)
        let mut links: Vec<LinkReq> = Vec::new();
        for l in &p.links {
            check_unit("link.confidence", l.confidence)?;
            let req = LinkReq {
                rel: self.gate(t, "link.rel", &l.rel, &mut red)?,
                from: match &l.from {
                    Some(s) => Some(Self::node_id(&self.gate_control(
                        t,
                        ControlPath::request(t, "links[].from"),
                        "link.from",
                        s,
                        &mut red,
                    )?)?),
                    None => None,
                },
                to: match &l.to {
                    Some(s) => Some(Self::node_id(&self.gate_control(
                        t,
                        ControlPath::request(t, "links[].to"),
                        "link.to",
                        s,
                        &mut red,
                    )?)?),
                    None => None,
                },
                confidence: l.confidence,
            };
            if !links
                .iter()
                .any(|x| x.rel == req.rel && x.from == req.from && x.to == req.to)
            {
                links.push(req);
            }
        }
        // `props.evidence[]` entries that name an existing CodeRef of this workspace become
        // EVIDENCE_FOR edges (CodeRef -> note); other ids, including another workspace's
        // CodeRef (R3-3: no cross-workspace edge, no existence leak), are ignored (M3-2)
        for ev in evidence_ids(props.as_ref()) {
            if let Ok(id) = NodeId::parse(&ev)
                && let Some(n) = self.store.get(&id, false)?
                && n.kind == "CodeRef"
                && n.workspace_id == workspace_id
                && !links
                    .iter()
                    .any(|x| x.rel == "EVIDENCE_FOR" && x.from == Some(id.clone()))
            {
                links.push(LinkReq {
                    rel: "EVIDENCE_FOR".into(),
                    from: Some(id),
                    to: None,
                    confidence: None,
                });
            }
        }
        // the near-duplicate key of a kind whose rules say `dedup: title+scope` (EN-F4; the
        // shipped Decision)
        let dedups = self.rules().dedups(&kind);
        let n = NewNode {
            dup_key: dedups.then(|| dup_key(summary.as_deref(), &text, &path_scope)),
            kind,
            text,
            summary,
            tags,
            confidence: p.confidence,
            importance: p.importance,
            valid_from: None,
            session_id,
            agent_id,
            workspace_id: Some(workspace_id),
            props,
            path_scope,
            repo: self.config.repo.clone(),
            store_scope: StoreScope::Project,
        };
        let outcome = self.store.remember_with(n, &links, &refs, &ctx)?;
        match outcome {
            RememberOutcome::Created(node) => {
                let seq = ctx.terminal_seq();
                let duplicates = match &node.dup_key {
                    Some(k) => self.store.find_dup_key(&node.workspace_id, k),
                    None => Ok(Vec::new()),
                };
                Ok(self.created(node, duplicates, red, links.len(), seq))
            }
            RememberOutcome::Existing {
                node,
                links_created,
                fields_ignored,
            } => Ok(RememberResponse {
                status: RememberStatus::Existing,
                id: node.id,
                kind: node.kind,
                redactions: red,
                links: None,
                links_created,
                links_ignored: false,
                fields_ignored,
                candidate_duplicates: Vec::new(),
                // a no-op write holds at the head like any other (SS-10)
                receipt: self.committed_receipt(ctx.terminal_seq()),
            }),
        }
    }

    /// The response of a committed create (`seq` its terminal position) from `read`, the
    /// near-duplicate read that follows the commit: candidates are records of the same kind
    /// (the key is title and scope only). The write stands when the read fails (SS-10): the
    /// failure is logged and no candidate is listed.
    fn created(
        &self,
        node: Node,
        read: kaban_core::Result<Vec<Node>>,
        redactions: Vec<String>,
        links: usize,
        seq: Option<u64>,
    ) -> RememberResponse {
        let read = read.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "near-duplicate candidates could not be read after a commit");
            Vec::new()
        });
        let candidate_duplicates = read
            .iter()
            .filter(|d| d.id != node.id && d.kind == node.kind)
            .filter_map(|d| self.project(d, false, None))
            .collect();
        RememberResponse {
            status: RememberStatus::Created,
            id: node.id,
            kind: node.kind,
            redactions,
            links: Some(links),
            links_created: links,
            links_ignored: false,
            fields_ignored: Vec::new(),
            candidate_duplicates,
            receipt: self.committed_receipt(seq),
        }
    }

    /// Gate every string field of a wire ref (field names `refs.<name>`); `info` is scanned
    /// here and dropped by the conversion to the stored form. `symbol` and `observed_at` are
    /// content (G1-F9: scanned before any grammar sees them); `snapshot_commit` is the one
    /// control field of a ref (`refs[].snapshot_commit`, SO-2): a value its shape accepts is
    /// validated, any other value is content and scanned.
    fn gate_coderef(
        &self,
        t: &str,
        w: &CodeRefWire,
        red: &mut Vec<String>,
    ) -> Result<CodeRefWire, ApiError> {
        Ok(CodeRefWire {
            repo: self.gate(t, "refs.repo", &w.repo, red)?,
            commit: self.gate(t, "refs.commit", &w.commit, red)?,
            tool: self.gate(t, "refs.tool", &w.tool, red)?,
            relative_path: self.gate(t, "refs.relative_path", &w.relative_path, red)?,
            name_path: self.gate_opt(t, "refs.name_path", w.name_path.as_deref(), red)?,
            kind: self.gate_opt(t, "refs.kind", w.kind.as_deref(), red)?,
            body_location: w.body_location,
            location: w.location,
            reference_line: w.reference_line,
            symbol: self.gate_opt(t, "refs.symbol", w.symbol.as_deref(), red)?,
            snapshot_commit: match &w.snapshot_commit {
                Some(s) => Some(self.gate_control(
                    t,
                    ControlPath::request("remember", "refs[].snapshot_commit"),
                    "refs.snapshot_commit",
                    s,
                    red,
                )?),
                None => None,
            },
            observed_at: self.gate_opt(t, "refs.observed_at", w.observed_at.as_deref(), red)?,
            info: self.gate_opt(t, "refs.info", w.info.as_deref(), red)?,
        })
    }

    /// The typed steps after the gate, on one gated ref (G1-F9, SO-2, §4.4): the `symbol`
    /// grammar (stored normalised), the 40-hex canonicalisation of `snapshot_commit`, the
    /// derivation of `symbol` from `relative_path` and `name_path` at the head's code view,
    /// kept only when the key's row is in `ws`, the workspace the ref is written to, which
    /// also sets an absent `snapshot_commit` to that view's commit (only for this
    /// process's repository, G1-S7; an explicit `symbol` is never looked up), and the
    /// `observed_at` default. Without a code view at the head the derivation is skipped and
    /// nothing fails.
    ///
    /// The derived key comes from an import admitted under the policy of its index time, so it
    /// is gated under the live policy exactly as an explicit `refs.symbol` is (G1-S1, RU3-1): a
    /// hit is the gate's own error, and a redaction that would change a structural key is a
    /// refusal, never a rewrite. The derived key also passes the key-form check an explicit
    /// `symbol` passes (`check_derived_symbol`, RU3-1): a versioned or document-local key is
    /// refused `symbol_invalid` without a rewrite (E2.5d).
    fn verify_coderef(
        &self,
        t: &str,
        red: &mut Vec<String>,
        mut w: CodeRefWire,
        head: Option<&HeadInput>,
        ws: &str,
    ) -> Result<CodeRefWire, ApiError> {
        if let Some(s) = &w.symbol {
            w.symbol = Some(coderef::check_symbol(s)?);
        }
        if let Some(c) = &w.snapshot_commit {
            w.snapshot_commit = Some(coderef::canonical_commit(c, head)?);
        }
        if w.symbol.is_none()
            && let Some(name_path) = &w.name_path
            && w.repo == self.config.repo.as_deref().unwrap_or("")
        {
            let path = w.relative_path.replace('\\', "/");
            // no code view at the head (no code imported, no repository): nothing is derived
            let head = self.resolve_current().ok();
            if let Some(head) = head
                && let Some(key) = coderef::derive_symbol(head.snapshot.as_ref(), &path, name_path)?
                // the key's row must be the write workspace's: another workspace's import
                // derives nothing here
                && self
                    .store
                    .find_dup_key(ws, &key)?
                    .iter()
                    .any(|n| n.kind == kaban_core::CodeKind::Symbol.stored())
            {
                if self.gate(t, "refs.symbol", &key, red)? != key {
                    return Err(coderef::symbol_invalid());
                }
                // the key-form rule of an explicit `symbol` (RU3-6), on the derived key too (RW1-3)
                coderef::check_derived_symbol(&key)?;
                w.symbol = Some(key);
                // the view the key was derived at, unless the caller named a commit
                w.snapshot_commit.get_or_insert(head.r#ref.commit);
            }
        }
        match &w.observed_at {
            Some(s) => coderef::check_observed_at(s)?,
            None => w.observed_at = coderef::now_rfc3339(),
        }
        Ok(w)
    }

    /// The head of `repo_root` and its ancestors, fetched once per `remember` through the code
    /// side's one head-fetch path (`HeadSource::head_input`, the shared `HeadCache`; RU3-5).
    /// `None` without a repository or a readable head; the commit step then refuses a short
    /// `snapshot_commit`.
    fn head_for_refs(&self) -> Option<Arc<HeadInput>> {
        let root = self.config.repo_root.as_deref()?;
        match self.head.head_input(&self.git, root) {
            Ok(head) => Some(head),
            Err(e) => {
                tracing::debug!(
                    class = e.class(),
                    "head not fetched; refs stored unverified"
                );
                None
            }
        }
    }
}

/// Whether a ref needs the head: a `snapshot_commit` shorter than 40 hex (canonicalisation).
fn needs_head(w: &CodeRefWire) -> bool {
    w.snapshot_commit.as_deref().is_some_and(|c| c.len() < 40)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: failures are the assertion

    use super::*;
    use crate::types::WriteOutcome;
    use kaban_core::{MemoryStore, StoreError};
    use kaban_policy::Policy;
    use kaban_storage_engine::SqliteStore;

    /// A create stands when the near-duplicate read after its commit fails (review M7): the
    /// response is `created` with the committed receipt and no candidates, never the error a
    /// transport answers with a `rejected` receipt; the failure is logged.
    #[test]
    fn a_failed_candidate_read_after_the_commit_keeps_the_created_outcome() {
        let store = Arc::new(SqliteStore::open_memory().unwrap());
        let signer = store.signer();
        let api = KabanApi::new(store.clone(), Policy::empty(), signer);
        let made = api
            .remember(RememberRequest {
                kind: "Fact".into(),
                text: "the wren nests low".into(),
                ..Default::default()
            })
            .unwrap();
        let node = store
            .get(&NodeId::parse(&made.id).unwrap(), false)
            .unwrap()
            .unwrap();
        let refused = StoreError::QueryRefused {
            construct: "generation".into(),
            reason: "the memory graph changed while it was read".into(),
        };

        let r = api.created(node, Err(refused), Vec::new(), 0, made.receipt.seq);

        assert_eq!(r.status, RememberStatus::Created);
        assert_eq!(r.id, made.id);
        assert_eq!(r.receipt.outcome, WriteOutcome::Committed);
        assert!(r.candidate_duplicates.is_empty());
    }
}
