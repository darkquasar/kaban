//! Node identity and persistence: the `remember` write workflow (`remember_with_impl`,
//! `attach_links`, `attach_refs`), placement and insertion (`place`, `insert_node`,
//! `maintain_anchors`, `active_by_hash`), the batch upsert (`upsert_node`, `StoredNode`) and
//! the three content-hash encodings (`content_hash`, `batch_content_hash`,
//! `redacted_content_hash`) plus `ignored_fields`. Split out of `sqlite.rs` (OWN-79).

use crate::anchors;
use crate::changelog;
use crate::rows::{NODE_COLS, row_node};
use crate::sql_error::SqlResultExt;
use kaban_core::Result;
use kaban_core::query_budget::QueryBudget;
use kaban_core::{
    BatchReport, Lifecycle, LinkReq, Method, NewNode, Node, NodeId, OutcomeKind, RedactedStrings,
    RememberOutcome, StoreError, WorkspaceId, WriteCtx, new_id, now_iso,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use super::{SqliteStore, Tenant};

/// Dedup identity of a note (F1): sha256 over `workspace \u{1} kind \u{1} trimmed text`. The
/// migrator recomputes it for rows that predate bound workspaces (MD-8).
pub(crate) fn content_hash(workspace_id: &str, kind: &str, text: &str) -> String {
    let canonical = format!("{workspace_id}\u{1}{kind}\u{1}{}", text.trim());
    kaban_policy::sha256_hex(canonical.as_bytes())
}

impl SqliteStore {
    /// The body of [`kaban_core::MemoryStore::remember_with`].
    #[allow(clippy::needless_pass_by_value)] // the trait hands the node over by value; the body keeps that shape
    pub(super) fn remember_with_impl(
        &self,
        n: NewNode,
        links: &[LinkReq],
        refs: &[NewNode],
        ctx: &WriteCtx,
    ) -> Result<RememberOutcome> {
        for node in std::iter::once(&n).chain(refs) {
            if node
                .props
                .as_ref()
                .is_some_and(|p| p.get("history").is_some())
            {
                return Err(StoreError::InvalidName("history".into(), "reserved"));
            }
        }
        let mut conn = self.lock();
        self.catalog.commit(&mut conn, ctx.durability, |txn| {
            let tx = txn.conn();
            let workspace_id = n
                .workspace_id
                .as_deref()
                .unwrap_or(WorkspaceId::DEFAULT)
                .to_owned();
            let tenant = self.tenant(&workspace_id);
            // an undeclared kind is refused before anything is written (PC-14: no discovery)
            let stored_kind = Self::place(tx, &n.kind)?;
            let hash = content_hash(&workspace_id, &stored_kind, &n.text);
            // dedup is on active rows only (OD-16): a tombstone is never returned as `existing`
            if let Some(existing) = Self::active_by_hash(tx, &hash)? {
                // m2 N5: a retry still attaches its links (and refs); metadata differences are
                // reported, not applied
                let links_created = Self::attach_links(tx, &tenant, &existing.id, links)?;
                Self::attach_refs(tx, &tenant, &existing.id, refs)?;
                let fields_ignored = ignored_fields(&n, &existing);
                changelog::record_terminal(tx, ctx)?;
                return Ok(RememberOutcome::Existing {
                    node: existing,
                    links_created,
                    fields_ignored,
                });
            }
            let id = Self::insert_node(tx, &tenant, &stored_kind, &n, &hash)?;
            // a new node has no edges yet, so every distinct link is an insert; the API reports
            // the distinct count (review R1-8)
            Self::attach_links(tx, &tenant, &id, links)?;
            Self::attach_refs(tx, &tenant, &id, refs)?;
            let node = tx
                .query_row(
                    &format!("SELECT {NODE_COLS} FROM node WHERE id=?"),
                    [&id],
                    row_node,
                )
                .sql()?;
            changelog::record_terminal(tx, ctx)?;
            Ok(RememberOutcome::Created(node))
        })
    }
    /// Create the inline links of a `remember` around node `id`; returns how many edges were
    /// actually inserted (a link that already existed, or a duplicate inside `links`, is
    /// refreshed and not counted; review R1-8).
    fn attach_links(
        conn: &Connection,
        tenant: &Tenant<'_>,
        id: &str,
        links: &[LinkReq],
    ) -> Result<usize> {
        let mut created = 0;
        for l in links {
            let (from, to) = match (&l.from, &l.to) {
                (None, Some(t)) => (id, t.as_str()),
                (Some(f), None) => (f.as_str(), id),
                _ => return Err(StoreError::BadLink),
            };
            let (_, inserted) = Self::link_in(
                conn,
                tenant,
                from,
                to,
                &l.rel,
                l.confidence,
                None,
                Method::Remember,
            )?;
            created += usize::from(inserted);
        }
        Ok(created)
    }
    /// The active node with this content hash, if any (dedup lookup of `remember`, M3-2).
    fn active_by_hash(conn: &Connection, hash: &str) -> Result<Option<Node>> {
        conn.query_row(
            &format!("SELECT {NODE_COLS} FROM node WHERE content_hash=? AND lifecycle='active'"),
            [hash],
            row_node,
        )
        .optional()
        .sql()
    }
    /// Insert a fresh node row from a gated [`NewNode`] in the tenant's workspace under its
    /// declared `stored_kind`; returns its id.
    fn insert_node(
        conn: &Connection,
        tenant: &Tenant<'_>,
        stored_kind: &str,
        n: &NewNode,
        hash: &str,
    ) -> Result<String> {
        let id = new_id();
        let now = now_iso();
        let tags = serde_json::to_string(&n.tags)?;
        let props = serde_json::to_string(n.props.as_ref().unwrap_or(&json!({})))?;
        let path_scope = serde_json::to_string(&n.path_scope)?;
        let bodies = crate::body_codec::Writer::for_connection(conn)?;
        conn.execute(
            "INSERT INTO node(id,kind,text,summary,tags,confidence,importance,lifecycle,store_scope,path_scope,dup_key,repo,created_at,updated_at,valid_from,session_id,agent_id,workspace_id,props,content_hash)
             VALUES (?,?,?,?,?,?,?,'active',?,?,?,?,?,?,?,?,?,?,?,?)",
            params![id, stored_kind, bodies.stored(&n.text), n.summary, tags, n.confidence, n.importance, n.store_scope.as_str(), path_scope, n.dup_key, n.repo, now, now, n.valid_from, n.session_id, n.agent_id, tenant.ws, props, hash],
        ).sql()?;
        let rid = addressable_rid(conn)?;
        Self::maintain_anchors(conn, tenant, rid, stored_kind, n)?;
        Ok(id)
    }
    /// EN-F10: the anchor rows of a node just written from `n` (a store below 0004 has no
    /// `node_anchor` table and nothing to maintain).
    fn maintain_anchors(
        conn: &Connection,
        tenant: &Tenant<'_>,
        rid: i64,
        stored_kind: &str,
        n: &NewNode,
    ) -> Result<()> {
        if !crate::edge_write::scoring_columns(conn)? {
            return Ok(());
        }
        let empty = json!({});
        anchors::maintain(
            conn,
            &anchors::NodeFacts {
                rid,
                workspace_id: tenant.ws,
                kind: stored_kind,
                repo: n.repo.as_deref(),
                props: n.props.as_ref().unwrap_or(&empty),
            },
        )?;
        Ok(())
    }
    /// The canonical stored spelling of a declared `kind`; an undeclared kind is
    /// `UnknownKind` (PC-14: undeclared labels are no longer placed as discovered kinds).
    fn place(conn: &Connection, kind: &str) -> Result<String> {
        let canonical = crate::ontology::normalise_stored(kind);
        if crate::ontology::kind_exists(conn, &canonical)? {
            Ok(canonical)
        } else {
            Err(StoreError::UnknownKind(canonical))
        }
    }
    /// Create the `CodeRef` nodes of a `remember` (deduplicated against active nodes by content
    /// hash, in `workspace_id`) and link the note `ABOUT` each of them (M3-2).
    fn attach_refs(
        conn: &Connection,
        tenant: &Tenant<'_>,
        id: &str,
        refs: &[NewNode],
    ) -> Result<()> {
        for r in refs {
            let stored_kind = Self::place(conn, &r.kind)?;
            let hash = content_hash(tenant.ws, &stored_kind, &r.text);
            let ref_id = match Self::active_by_hash(conn, &hash)? {
                Some(existing) => existing.id,
                None => Self::insert_node(conn, tenant, &stored_kind, r, &hash)?,
            };
            Self::link_in(
                conn,
                tenant,
                id,
                &ref_id,
                "ABOUT",
                None,
                None,
                Method::Remember,
            )?;
        }
        Ok(())
    }
    /// `Op::UpsertNode`: insert a node under its explicit id, or update the stored row's
    /// content in place (lifecycle untouched, WD-1). Returns the row id. A code import passes
    /// its `budget`, polled while the props are written as JSON.
    pub(super) fn upsert_node(
        conn: &Connection,
        tenant: &Tenant<'_>,
        id: &NodeId,
        n: &NewNode,
        budget: Option<&QueryBudget>,
        report: &mut BatchReport,
    ) -> Result<i64> {
        let ws = tenant.ws;
        // an undeclared kind refuses the batch (PC-14: no discovery)
        let stored_kind = Self::place(conn, &n.kind)?;
        let stored_kind = stored_kind.as_str();
        let now = now_iso();
        let tags = serde_json::to_string(&n.tags)?;
        // written once, so sized exactly (a long props never grows by doubling)
        let empty = json!({});
        let props = n.props.as_ref().unwrap_or(&empty);
        let props =
            crate::catalog::code_class::json(budget, |out| serde_json::to_writer(out, props))?;
        let path_scope = serde_json::to_string(&n.path_scope)?;
        let hash = batch_content_hash(ws, id.as_str(), n, &props);
        // prepared once per connection: a batch probes and inserts row after row
        let stored: Option<StoredNode> = conn
            .prepare_cached(
                "SELECT rid, content_hash, kind, lifecycle, workspace_id, dup_key, repo, store_scope, json_type(props, '$.history') IS 'true' FROM node WHERE id=?",
            )
            .sql()?
            .query_row(
                [id.as_str()],
                |r| {
                    Ok(StoredNode {
                        rid: r.get(0)?,
                        hash: r.get(1)?,
                        kind: r.get(2)?,
                        lifecycle: r.get(3)?,
                        workspace_id: r.get(4)?,
                        dup_key: r.get(5)?,
                        repo: r.get(6)?,
                        store_scope: r.get(7)?,
                        history: r.get(8)?,
                    })
                },
            )
            .optional()
            .sql()?;
        if let Some(row) = &stored {
            // a purged id never reappears (F5, WD-1) and another tenant's row is invisible
            // (F17, WD-5): both are `NotFound`, no existence leak
            if row.lifecycle == Lifecycle::Purged.as_str() || row.workspace_id != ws {
                return Err(StoreError::NotFound(id.to_string()));
            }
            if row.kind != stored_kind {
                return Err(StoreError::KindMismatch {
                    id: id.to_string(),
                    stored: row.kind.clone(),
                    requested: stored_kind.to_owned(),
                });
            }
            if super::batch::is_history(n) {
                report.record(id, stored_kind, OutcomeKind::Unchanged);
                return Ok(row.rid);
            }
            if row.history {
                return Err(StoreError::InvalidName("history".into(), "reserved"));
            }
        }
        // the EN-E3 metadata (`dup_key`, `repo`, `store_scope`) is persisted by the UPDATE
        // but outside the content identity (the hash is pinned by the DI1/E1 goldens), so it
        // is compared on its own (E2 interim review RE4-14): a metadata-only change is an
        // update, and a repo change re-derives the anchors
        let same_meta = stored.as_ref().is_some_and(|row| {
            row.dup_key == n.dup_key
                && row.repo == n.repo
                && row.store_scope == n.store_scope.as_str()
        });
        let same_hash = stored.as_ref().is_some_and(|row| row.hash == hash);
        let same_repo = stored.as_ref().is_some_and(|row| row.repo == n.repo);
        let rid = match stored {
            // same content identity and metadata: the row is not touched, so no `changes`
            // row either
            Some(StoredNode { rid, .. }) if same_hash && same_meta => {
                report.record(id, stored_kind, OutcomeKind::Unchanged);
                rid
            }
            None => {
                let bodies = crate::body_codec::Writer::for_connection(conn)?;
                // EN-E3: `store_scope`, `path_scope`, `dup_key` and `repo` are persisted on
                // insert and update (before E2.2 the batch path dropped them)
                conn.prepare_cached(
                    "INSERT INTO node(id,kind,text,summary,tags,confidence,importance,lifecycle,store_scope,path_scope,dup_key,repo,created_at,updated_at,valid_from,session_id,agent_id,workspace_id,props,content_hash)
                     VALUES (?,?,?,?,?,?,?,'active',?,?,?,?,?,?,?,?,?,?,?,?)",
                ).sql()?.execute(
                    params![id.as_str(), stored_kind, bodies.stored(&n.text), n.summary, tags, n.confidence, n.importance, n.store_scope.as_str(), path_scope, n.dup_key, n.repo, now, now, n.valid_from, n.session_id, n.agent_id, ws, props, hash],
                ).sql()?;
                let rid = addressable_rid(conn)?;
                report.record(id, stored_kind, OutcomeKind::Inserted);
                rid
            }
            Some(StoredNode { rid, .. }) => {
                let bodies = crate::body_codec::Writer::for_connection(conn)?;
                conn.execute(
                    "UPDATE node SET text=?1, summary=?2, tags=?3, confidence=?4, importance=?5, valid_from=?6,
                         session_id=?7, agent_id=?8, props=?9, content_hash=?10,
                         updated_at=?11, store_scope=?13, path_scope=?14, dup_key=?15, repo=?16, rev=rev+1
                     WHERE rid=?12",
                    params![bodies.stored(&n.text), n.summary, tags, n.confidence, n.importance, n.valid_from, n.session_id, n.agent_id, props, hash, now, rid, n.store_scope.as_str(), path_scope, n.dup_key, n.repo],
                ).sql()?;
                super::artifacts::invalidate_stale(conn, rid)?;
                report.record(id, stored_kind, OutcomeKind::Updated);
                rid
            }
        };
        if !(same_hash && same_repo) {
            Self::maintain_anchors(conn, tenant, rid, stored_kind, n)?;
        }
        Ok(rid)
    }
}

/// The stored row an `Op::UpsertNode` is compared against: the content identity and the
/// EN-E3 metadata the identity leaves out (RE4-14).
struct StoredNode {
    rid: i64,
    hash: String,
    kind: String,
    lifecycle: String,
    workspace_id: String,
    dup_key: Option<String>,
    repo: Option<String>,
    store_scope: String,
    history: bool,
}

/// Content identity of a node written by `apply_batch` (WD-7, D-16): sha256 over a
/// length-prefixed, domain-tagged (`kaban-batch/v1`) encoding of workspace, kind, id, trimmed
/// text, summary, sorted tags and the canonical props JSON (`serde_json` writes object keys
/// sorted). Every persisted content field takes part, so a props-only change is an update; the
/// id is mixed in so two batch nodes with the same text never collide on `node_hash_active`;
/// the domain tag keeps batch hashes disjoint from `remember`'s `(workspace, kind, text)`
/// hashes.
fn batch_content_hash(workspace_id: &str, id: &str, n: &NewNode, props_json: &str) -> String {
    let mut tags: Vec<&str> = n.tags.iter().map(String::as_str).collect();
    tags.sort_unstable();
    let tag_count = tags.len().to_string();
    let head = [
        "kaban-batch/v1",
        workspace_id,
        &n.kind,
        id,
        n.text.trim(),
        n.summary.as_deref().unwrap_or(""),
        if n.summary.is_some() { "1" } else { "0" },
        &tag_count,
    ];
    // EN-E3 (E2.2): the scope globs take part, appended so a node without a scope keeps the
    // hash it had before (the DI1/E1 goldens); a scope-only change is an update
    let scope = n.path_scope.iter().map(String::as_str);
    let fields = || {
        head.into_iter()
            .chain(tags.iter().copied())
            .chain([props_json])
            .chain(scope.clone())
    };
    // written once, so sized exactly (a long props never grows by doubling)
    let len = fields().fold(0_usize, |sum, f| {
        sum.saturating_add(8).saturating_add(f.len())
    });
    let mut buf = Vec::with_capacity(len);
    for field in fields() {
        buf.extend_from_slice(&(field.len() as u64).to_le_bytes());
        buf.extend_from_slice(field.as_bytes());
    }
    kaban_policy::sha256_hex(&buf)
}

/// Content identity of a node after an in-place redact (R2-2): sha256 over a length-prefixed,
/// domain-tagged (`kaban-redacted/v1`) encoding of the node id and every masked string
/// (`Option` fields carry a presence byte so `None` and `""` differ; lists carry their length).
/// The id makes it unique per node (no `node_hash_active` collision between two notes masked
/// alike) and no raw secret takes part (no guess oracle); the tag keeps it disjoint from the
/// `remember` and batch formulas, so a later `remember` of the masked text is a new node.
pub(super) fn redacted_content_hash(id: &str, s: &RedactedStrings) -> String {
    let mut buf = Vec::new();
    let mut put = |field: &str| {
        buf.extend_from_slice(&(field.len() as u64).to_le_bytes());
        buf.extend_from_slice(field.as_bytes());
    };
    let mut put_opt = |field: Option<&str>| {
        put(if field.is_some() { "1" } else { "0" });
        put(field.unwrap_or(""));
    };
    put_opt(Some("kaban-redacted/v1"));
    put_opt(Some(id));
    put_opt(Some(&s.text));
    put_opt(s.summary.as_deref());
    put_opt(Some(&s.tags.len().to_string()));
    for t in &s.tags {
        put_opt(Some(t));
    }
    put_opt(Some(&s.props.to_string()));
    put_opt(Some(&s.path_scope.len().to_string()));
    for g in &s.path_scope {
        put_opt(Some(g));
    }
    for f in [
        &s.session_id,
        &s.agent_id,
        &s.repo,
        &s.commit_sha,
        &s.dup_key,
    ] {
        put_opt(f.as_deref());
    }
    kaban_policy::sha256_hex(&buf)
}

/// Request fields of a deduplicated `remember` whose values differ from the stored node (the
/// stored values win; the caller is told what was not applied).
fn ignored_fields(req: &NewNode, stored: &Node) -> Vec<String> {
    let mut out = Vec::new();
    if req.summary.is_some() && req.summary != stored.summary {
        out.push("summary".into());
    }
    if !req.tags.is_empty() && req.tags != stored.tags {
        out.push("tags".into());
    }
    if req.confidence.is_some() && req.confidence != stored.confidence {
        out.push("confidence".into());
    }
    if req.importance.is_some() && req.importance != stored.importance {
        out.push("importance".into());
    }
    if req.session_id.is_some() && req.session_id != stored.session_id {
        out.push("session_id".into());
    }
    if req.agent_id.is_some() && req.agent_id != stored.agent_id {
        out.push("agent_id".into());
    }
    if let Some(props) = &req.props
        && *props != json!({})
        && *props != stored.props
    {
        out.push("props".into());
    }
    out
}

/// The row id of the node row `conn` just inserted, refused as
/// [`StoreError::NodeIdCeiling`] above `u32::MAX`, the graph's local id space (spec 11 PC-1).
/// Every node insert takes its row id here, inside its write transaction, so a refusal rolls
/// the whole write back, the row-id sequence with it.
fn addressable_rid(conn: &Connection) -> Result<i64> {
    let rid = conn.last_insert_rowid();
    if u32::try_from(rid).is_ok() {
        Ok(rid)
    } else {
        Err(StoreError::NodeIdCeiling { max: u32::MAX })
    }
}
