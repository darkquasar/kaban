//! Hybrid recall (core-spec F3): lexical and fuzzy seeds through the [`TextIndex`] seam (spec 05
//! SS-07; the store's own adapter), bounded graph expansion, RRF fusion and a deterministic
//! final order. Extracted from `sqlite.rs` as
//! a pure move (M3-25).
//!
//! Chunk cards (docs-ingest-spec D7; DI1.6): a `Chunk` hit carries `path > heading path` as
//! its summary (the stored summary is the `context_prefix`, `title > h1 > h2`, indexed in the
//! `summary` FTS column; the path comes from the chunk's props). The one-hop expansion that
//! brings the parent `Section` (`PART_OF`) and the Decisions linked `EVIDENCE_FOR` is the
//! ordinary hop 1 over every relationship; `kinds: ["Chunk"]` keeps chunks only.

use crate::query::memory;
use crate::rows::{NODE_COLS, row_node};
use crate::sql_error::SqlResultExt;
use crate::sqlite::{SqliteStore, WS_COL, in_workspace};
use kaban_core::ident::{QueryClass, classify};
use kaban_core::ontology::meta::RankHints;
use kaban_core::query_budget::QueryBudget;
use kaban_core::text_index::{
    MatchMode, Searched, SeedFilter, TextHit, TextIndex, TextQuery, TextSnapshot,
};
use kaban_core::{Hit, Lifecycle, Node, RecallQuery, Result, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

/// How a recall reaches the connection (spec 05 OWN-M, constraint 1). The seed index may read
/// the store back (the store's own adapter reads canonical state through `Rows`, and an
/// in-memory adapter does so through this very connection), so the lock order is the store's
/// connection, then the adapter, never the reverse: a recall takes the lock per statement and
/// holds nothing across `pin` or `search`.
pub(crate) struct Access<'a>(pub(crate) &'a Mutex<Connection>);

impl Access<'_> {
    /// The connection for one statement or one phase; dropped before the next adapter call.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The `CodeRef` link of a seed filter as a SQL predicate over the `CodeRef` row `c`.
const CODEREF_MATCH: &str = "json_extract(c.props, '$.relative_path') = ? AND (? IS NULL OR json_extract(c.props, '$.name_path') = ?) AND (? IS NULL OR json_extract(c.props, '$.repo') = ?)";

/// The revalidation predicates of a [`SeedFilter`] (spec 05 SS-11): what the index may have
/// matched is re-checked against the current row under them, inside the statement so `LIMIT` never starves a filtered recall.
/// Each distinct kind and tag is bound once; a statement needing more than SQLite binds is
/// refused (`binds`) before it is prepared.
struct Predicates {
    sql: String,
    binds: Vec<Box<dyn rusqlite::ToSql>>,
}

impl Predicates {
    fn of(f: &SeedFilter<'_>) -> Result<Self> {
        // the index holds active rows only, the predicate guards against a stale index
        let mut sql = String::from("n.lifecycle = 'active'");
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let kinds: BTreeSet<&String> = f.kinds.iter().collect();
        if !kinds.is_empty() {
            sql.push_str(" AND n.kind IN (");
            sql.push_str(&vec!["?"; kinds.len()].join(","));
            sql.push(')');
            for k in kinds {
                binds.push(Box::new(k.clone()));
            }
        }
        if let Some(ws) = f.workspace_id {
            sql.push_str(" AND ");
            sql.push_str(WS_COL);
            sql.push_str(" = ?");
            binds.push(Box::new(ws.to_owned()));
        }
        // tags inside the join (m2 M5): any of the requested tags among the node's JSON tags
        let tags: BTreeSet<&String> = f.tags.iter().collect();
        if !tags.is_empty() {
            sql.push_str(" AND EXISTS (SELECT 1 FROM json_each(n.tags) WHERE value IN (");
            sql.push_str(&vec!["?"; tags.len()].join(","));
            sql.push_str("))");
            for t in tags {
                binds.push(Box::new(t.clone()));
            }
        }
        // "about this CodeRef" (F3): the seed is linked `ABOUT` to, or is the target of an
        // `EVIDENCE_FOR` edge from, a CodeRef whose stored props match the filter exactly
        if let Some(c) = f.code_ref {
            sql.push_str(" AND EXISTS (SELECT 1 FROM edge e JOIN node c ON c.rid = CASE e.rel WHEN 'ABOUT' THEN e.dst ELSE e.src END WHERE ((e.rel = 'ABOUT' AND e.src = n.rid) OR (e.rel = 'EVIDENCE_FOR' AND e.dst = n.rid)) AND c.kind = 'CodeRef' AND ");
            sql.push_str(CODEREF_MATCH);
            sql.push(')');
            binds.push(Box::new(c.relative_path.clone()));
            for opt in [&c.name_path, &c.repo] {
                // bound twice: once for the `IS NULL` guard, once for the comparison
                binds.push(Box::new(opt.clone()));
                binds.push(Box::new(opt.clone()));
            }
        }
        // the page's row ids are the first parameter
        if binds.len() + 1 > memory::MAX_BINDS {
            return Err(StoreError::QueryLimit {
                limit: "binds",
                value: (binds.len() + 1) as u64,
            });
        }
        Ok(Self { sql, binds })
    }
}

/// The seeds of one mode (spec 05 SS-11): pages of `page` hits from `view` (one pinned
/// generation for the whole recall), every hit re-read from SQLite in one statement per page
/// and kept, with the revision and kind its row has then (TXT-05: a hit carries identity and
/// score only), when its row still passes the lifecycle, kind, workspace, tag, code-ref and
/// candidate predicates. [`Seeds::fill`]
/// continues retrieval where the last fill stopped, until its target of eligible seeds is
/// kept or the candidates are exhausted (no skip cap: a fixed oversample is insufficient), so
/// the recall asks for more when a later rejection stage (canonical resolution, the read
/// gate) leaves the deliverable page short. An index that cannot answer the mode seeds
/// nothing.
///
/// Excerpts are never taken from here: the caller materializes every returned `rid` from the
/// current row.
struct Seeds {
    /// The revalidation statement: `(rid, rev, kind)` of the page's rows that pass the
    /// predicates.
    sql: String,
    predicates: Predicates,
    mode: MatchMode,
    page: usize,
    kept: Vec<Seed>,
    skip: usize,
    /// No further candidate: the index said so, cannot answer the mode, or the mode is not
    /// in play for this recall.
    exhausted: bool,
}

/// One kept seed: the hit's record with the revision and kind its row had when it was
/// revalidated (the fusion drops it when the row changed since, and seeds the per-kind
/// expansion hints from the kind).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seed {
    rid: i64,
    id: String,
    revision: i64,
    kind: String,
}

impl Seeds {
    fn new(q: &RecallQuery, mode: MatchMode, page: usize, in_play: bool) -> Result<Self> {
        let predicates = Predicates::of(&SeedFilter::of(q))?;
        let sql = format!(
            "SELECT n.rid, n.rev, n.kind, n.id FROM node n WHERE n.rid IN (SELECT value FROM json_each(?1)) AND {}",
            predicates.sql
        );
        Ok(Self {
            sql,
            predicates,
            mode,
            page,
            kept: Vec::new(),
            skip: 0,
            exhausted: !in_play,
        })
    }

    /// Retrieve until `target` eligible seeds are kept or the candidates are exhausted. Each
    /// page is reserved on `budget` before it is searched (the search hands it over
    /// uncharged), searched with no connection held and revalidated under one statement's
    /// lock.
    #[allow(clippy::too_many_arguments)] // the snapshot and its budget travel with every page
    fn fill(
        &mut self,
        view: &dyn TextIndex,
        at: &TextSnapshot<'_>,
        budget: &QueryBudget,
        q: &RecallQuery,
        target: usize,
        sufficient: usize,
        access: &Access<'_>,
    ) -> Result<()> {
        let filter = SeedFilter::of(q);
        while self.kept.len() < target && !self.exhausted {
            let _page = budget.reserve(
                u64::try_from(self.page.saturating_mul(size_of::<TextHit>())).unwrap_or(u64::MAX),
            )?;
            let page = view.search(
                at,
                &TextQuery {
                    text: &q.query,
                    mode: self.mode,
                    filter,
                    limit: self.page,
                    sufficient,
                    skip: self.skip,
                },
                budget,
            )?;
            let Searched::Hits { hits, exhausted } = page else {
                self.exhausted = true;
                return Ok(());
            };
            if hits.is_empty() {
                self.exhausted = true;
                return Ok(());
            }
            self.skip += hits.len();
            let rids: Vec<i64> = hits.iter().map(|h| h.rid).collect();
            let selected = serde_json::to_string(&rids)?;
            let mut binds: Vec<&dyn rusqlite::ToSql> = vec![&selected];
            binds.extend(
                self.predicates
                    .binds
                    .iter()
                    .map(|b| b.as_ref() as &dyn rusqlite::ToSql),
            );
            let conn = access.conn();
            let mut current: HashMap<i64, (i64, String, String)> = conn
                .prepare_cached(&self.sql)
                .sql()?
                .query_map(binds.as_slice(), |r| {
                    Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
                })
                .sql()?
                .collect::<rusqlite::Result<_>>()
                .sql()?;
            drop(conn);
            self.kept.extend(hits.into_iter().filter_map(|hit| {
                let (revision, kind, id) = current.remove(&hit.rid)?;
                Some(Seed {
                    rid: hit.rid,
                    id,
                    revision,
                    kind,
                })
            }));
            self.exhausted = exhausted;
        }
        Ok(())
    }

    /// The first `target` eligible seeds kept so far.
    fn first(&self, target: usize) -> &[Seed] {
        &self.kept[..self.kept.len().min(target)]
    }
}

// Unhinted expansion retains legacy behavior; RankHints has no decay override (OWN-95).
const DEFAULT_HOP_DECAY: f64 = 0.6;
const DEFAULT_SECOND_HOP_RELS: &[&str] = &[
    "CAUSED_BY",
    "FIXED_BY",
    "SUPERSEDES",
    "INVALIDATES",
    "DERIVED_FROM",
];

fn rank_hints<'a>(ontology: &'a kaban_core::Ontology, kind: &str) -> Option<&'a RankHints> {
    ontology
        .kinds
        .iter()
        .find(|(name, _)| kaban_core::stored_name(name) == kind)
        .and_then(|(_, kind)| kind.rank.as_ref())
}

/// The most scored candidates a fusion materializes, best first.
const RANKED: usize = 300;

/// RRF rank contribution `1 / (k + rank + 1)`; ranks are small list positions.
#[allow(clippy::cast_precision_loss)] // ranks are < 300
fn rrf(k: f64, rank: usize) -> f64 {
    1.0 / (k + rank as f64 + 1.0)
}

/// The chunk card header (D7): `path > heading path` for a `Chunk` node, from its props
/// (`path`, written by the ingest batch) and its stored summary (the `context_prefix`); any
/// other node is returned as stored.
fn chunk_card(mut node: Node) -> Node {
    if node.kind != "Chunk" {
        return node;
    }
    let path = node.props.get("path").and_then(Value::as_str).unwrap_or("");
    node.summary = Some(match node.summary.as_deref().filter(|s| !s.is_empty()) {
        Some(prefix) if !path.is_empty() => format!("{path} > {prefix}"),
        Some(prefix) => prefix.to_owned(),
        None => path.to_owned(),
    });
    node
}

/// [`recall`] over the given seed index (spec 05 SS-07): the index answers the lexical and
/// fuzzy seed searches, the connection reached through `access` the revalidation, the graph
/// expansion and the materialization, never held across a call into the index. Retrieval
/// continues (SS-11) until `limit` deliverable results are filled, counted after every
/// rejection stage (revalidation, lifecycle, workspace, kind and tag, canonical resolution
/// and `eligible`: the caller's read gate), or the candidates of every mode in play are
/// exhausted, all through one pinned catalog generation (`at`, searched under `budget`). One
/// request budget spans every fusion; the fusion returned reads one state, from its change
/// head through the last hydrated card (a write in between refuses the recall, `generation`).
/// A write while seeds are retrieved is tolerated: a seed whose row changed since its
/// revalidation is neither expanded from nor returned.
#[allow(clippy::too_many_arguments)] // the recall's inputs and the one snapshot it reads
pub(crate) fn recall_with(
    store: &SqliteStore,
    ontology: &kaban_core::Ontology,
    config: &kaban_core::config::Recall,
    q: &RecallQuery,
    index: &dyn TextIndex,
    at: &TextSnapshot<'_>,
    budget: &QueryBudget,
    eligible: &dyn Fn(&Node) -> bool,
) -> Result<(Vec<Hit>, bool)> {
    memory::check_recall_limit(q.limit)?;
    let mut request = memory::Request::new(store)?;
    let access = &Access(store.connection());
    let permits = |mode| q.modes.as_ref().is_none_or(|modes| modes.contains(&mode));
    let limit = if q.limit == 0 { 10 } else { q.limit };
    // the ranked cut bounds what one fusion can deliver: past it a refill finds nothing more
    let deliverable = limit.min(RANKED);
    let seed_k = (limit * 5).clamp(20, 100);
    let k =
        f64::from(config.effective_rrf_k().map_err(|_| {
            StoreError::InvalidName("recall.fusion".into(), "invalid_configuration")
        })?);
    // one pinned catalog generation for every page of this recall (SS-11, the caller's `at`);
    // the filters travel with every seed search so LIMIT never starves a filtered recall
    let mut lexical = Seeds::new(
        q,
        MatchMode::Lexical,
        seed_k,
        permits(kaban_core::RecallMode::Lexical),
    )?;
    let mut fuzzy = Seeds::new(
        q,
        MatchMode::Fuzzy,
        seed_k,
        permits(kaban_core::RecallMode::Fuzzy),
    )?;
    let mut target = seed_k;
    loop {
        // 1) lexical candidates, revalidated and refilled (an unavailable index seeds nothing)
        // one seed past `target` tells a cut from an exact fit
        lexical.fill(index, at, budget, q, target + 1, limit, access)?;
        // the fuzzy seeds join on request, or when the lexical ones are empty
        let fuzzy_in_play = q.fuzzy || lexical.kept.is_empty();
        if fuzzy_in_play {
            fuzzy.fill(index, at, budget, q, target + 1, limit, access)?;
        }
        // the seeds are checked and the graph is not read yet
        store
            .catalog()
            .failpoint(crate::catalog::failpoint::Window::TraverseStarts);
        let (out, truncated) = fuse(
            store,
            &mut request,
            ontology,
            (k, config.expand_cap),
            q,
            lexical.first(target),
            fuzzy_in_play.then(|| fuzzy.first(target)),
            limit,
            eligible,
        )?;
        // a kept seed past `target` is a candidate this fusion left unread
        let unread = lexical.kept.len() > target || (fuzzy_in_play && fuzzy.kept.len() > target);
        let exhausted = lexical.exhausted && (!fuzzy_in_play || fuzzy.exhausted);
        if out.len() >= deliverable || (exhausted && !unread) {
            request.finish()?;
            return Ok((out, truncated || unread));
        }
        target = target.saturating_mul(2);
    }
}

/// Steps 2 and 3 of a recall over the seeds retrieved so far: RRF fusion of the `lexical`
/// list (and the `fuzzy` one when in play) with `k`, graph expansion from the lexical seeds
/// through [`memory::recall_hop`] (each hop's statements reach at most `expand_cap` nodes),
/// materialization under the request's filters and `eligible`, and the deterministic final
/// order, cut to `limit`, all under `request`, rebased to the change head as the fusion
/// begins. `true` when a cut dropped a candidate: the
/// expansion cap, the frontier cut before a further hop, the ranked cut or `limit` itself.
#[allow(clippy::too_many_arguments)] // the recall's own inputs, split from the refill loop
fn fuse(
    store: &SqliteStore,
    request: &mut memory::Request<'_>,
    ontology: &kaban_core::Ontology,
    (k, expand_cap): (f64, u32),
    q: &RecallQuery,
    lexical: &[Seed],
    fuzzy: Option<&[Seed]>,
    limit: usize,
    eligible: &dyn Fn(&Node) -> bool,
) -> Result<(Vec<Hit>, bool)> {
    // the revision every seed was revalidated at (SS-11, review t8a-3): a row that changed
    // since (a write between the seed's revalidation and this fusion) is dropped when it is
    // materialized below, under the one lock this fusion holds, never returned as new text
    // under an obsolete match and score
    request.rebase()?;
    let revalidated: HashMap<i64, i64> = lexical
        .iter()
        .chain(fuzzy.into_iter().flatten())
        .map(|hit| (hit.rid, hit.revision))
        .collect();
    // 2) RRF over the lexical list + graph expansion
    let mut fused: HashMap<i64, (f64, Vec<String>)> = HashMap::new();
    for (rank, seed) in lexical.iter().enumerate() {
        let e = fused.entry(seed.rid).or_insert_with(|| (0.0, vec![]));
        e.0 += rrf(k, rank);
        e.1.push(format!("bm25:{}", rank + 1));
    }
    for (rank, hit) in fuzzy.into_iter().flatten().enumerate() {
        let entry = fused.entry(hit.rid).or_insert_with(|| (0.0, vec![]));
        entry.0 += rrf(k, rank);
        entry.1.push(format!("tri:{}", rank + 1));
    }
    let hops = q.hops.min(2);
    // archived rows (superseded records, archived notes) join the frontier and the result only
    // on request; invalidated records are tombstoned (F5) and never return (M3-12)
    let archived_ok = q.include_archived;
    let mut truncated = false;
    if hops > 0 {
        // each entry: the node's row id and id, its score and the seed it came from (origin);
        // a seed whose row changed since its revalidation (archived, say) expands nothing
        let starts = &lexical[..lexical.len().min(20)];
        let current: HashSet<(i64, i64)> = {
            let rids = serde_json::to_string(&starts.iter().map(|s| s.rid).collect::<Vec<_>>())?;
            let conn = store.lock();
            conn.prepare_cached(
                "SELECT rid, rev FROM node WHERE rid IN (SELECT value FROM json_each(?1)) \
                 AND lifecycle = 'active'",
            )
            .sql()?
            .query_map([rids], |r| Ok((r.get(0)?, r.get(1)?)))
            .sql()?
            .collect::<rusqlite::Result<_>>()
            .sql()?
        };
        let mut frontier: Vec<(i64, String, f64, usize)> = starts
            .iter()
            .enumerate()
            .filter(|(_, seed)| current.contains(&(seed.rid, seed.revision)))
            .map(|(r, seed)| (seed.rid, seed.id.clone(), rrf(k, r), r))
            .collect();
        // the relations an origin's seed expands along at `hop` (`None`: every relation; none
        // when its kind's rank hints name none or its depth override ends before `hop`)
        let rels = |origin: usize, hop: u8| -> Option<Option<BTreeSet<String>>> {
            let hints = rank_hints(ontology, &lexical[origin].kind);
            let rels: BTreeSet<String> = match hints {
                Some(h) if h.expand_depth.is_some_and(|depth| hop > depth) => return None,
                Some(h) => h.expand_rels.iter().cloned().collect(),
                None if hop == 1 => return Some(None),
                None => DEFAULT_SECOND_HOP_RELS
                    .iter()
                    .map(|r| (*r).to_owned())
                    .collect(),
            };
            (!rels.is_empty()).then_some(Some(rels))
        };
        // the workspace (review R1-5) and lifecycle (review R2-4) predicates apply while the
        // frontier is built: a neighbour outside the workspace, tombstoned or purged, or
        // archived without `include_archived` (M3-12), is never scored and never expanded from
        for hop in 1..=hops {
            // one statement per distinct relation set; every entry keeps its own origin
            let mut groups: BTreeMap<Option<BTreeSet<String>>, BTreeSet<String>> = BTreeMap::new();
            let group_of: Vec<Option<Option<BTreeSet<String>>>> = frontier
                .iter()
                .map(|(_, id, _, origin)| {
                    let set = rels(*origin, hop)?;
                    groups.entry(set.clone()).or_default().insert(id.clone());
                    Some(set)
                })
                .collect();
            let groups: Vec<_> = groups.into_iter().collect();
            let (reached, cut) = memory::recall_hop(
                request,
                &groups,
                q.workspace_id.as_deref(),
                archived_ok,
                expand_cap,
            )?;
            truncated |= cut;
            let mut next = Vec::new();
            for ((_, id, s, origin), set) in frontier.iter().zip(&group_of) {
                let Some(set) = set else { continue };
                let g = groups.partition_point(|(key, _)| key < set);
                for (nb, nb_id, rel) in reached[g].get(id).into_iter().flatten() {
                    let contrib = s * DEFAULT_HOP_DECAY.powi(i32::from(hop));
                    let e = fused.entry(*nb).or_insert_with(|| (0.0, vec![]));
                    e.0 += contrib;
                    if e.1.len() < 4 {
                        e.1.push(format!("hop{hop}:{rel}"));
                    }
                    next.push((*nb, nb_id.clone(), contrib, *origin));
                }
            }
            next.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)).then(a.3.cmp(&b.3)));
            // an entry cut here is a path the next hop would have read
            truncated |= hop < hops
                && next
                    .iter()
                    .skip(50)
                    .any(|(_, _, _, origin)| rels(*origin, hop + 1).is_some());
            next.truncate(50);
            frontier = next;
        }
    }
    // 3) materialize (neighbours still need the filters), weight by confidence, rank deterministically
    let mut ranked: Vec<(i64, f64, Vec<String>)> =
        fused.into_iter().map(|(rid, (s, w))| (rid, s, w)).collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    truncated |= ranked.len() > RANKED;
    ranked.truncate(RANKED);
    let conn = store.lock();
    let mut st = conn
        .prepare_cached(&format!("SELECT {NODE_COLS} FROM node WHERE rid=?"))
        .sql()?;
    let identifier = classify(&q.query) == QueryClass::Identifier;
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out: Vec<Hit> = Vec::new();
    for (hit, s, mut why) in ranked {
        let rid = hit;
        if !seen.insert(rid) {
            continue;
        }
        let Some(node) = st.query_row([rid], row_node).optional().sql()? else {
            continue;
        };
        if rid == hit && revalidated.get(&rid).is_some_and(|rev| *rev != node.rev) {
            continue;
        }
        // archived (superseded) records are reachable through expansion only, on request;
        // tombstoned and purged rows never (core-spec F5)
        let lifecycle_ok = node.lifecycle == Lifecycle::Active
            || (archived_ok && node.lifecycle == Lifecycle::Archived);
        if !lifecycle_ok {
            continue;
        }
        if !q.kinds.is_empty() && !q.kinds.contains(&node.kind) {
            continue;
        }
        if !in_workspace(&node, q.workspace_id.as_deref()) {
            continue;
        }
        if !q.tags.is_empty() && !q.tags.iter().any(|t| node.tags.contains(t)) {
            continue;
        }
        let node = chunk_card(node);
        // the caller's read gate (a reject rule hides the card, S4): a hidden record is no
        // deliverable result, and the refill loop asks for more in its place (SS-11)
        if !eligible(&node) {
            continue;
        }
        let confidence = node.confidence.unwrap_or(0.7).clamp(0.0, 1.0);
        let boost = rank_hints(ontology, &node.kind)
            .and_then(|hints| hints.boost)
            .unwrap_or(1.0);
        if identifier {
            why.push("query_class: identifier".into());
        }
        out.push(Hit {
            score: s * (0.5 + 0.5 * confidence) * boost,
            node,
            why,
        });
    }
    // final order (N5, core-plan C3.5): score desc, store, id; one store in M3, so ties fall
    // back to the id (UUIDv7, time-ordered like the row id)
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.node.store_scope.cmp(&b.node.store_scope))
            .then_with(|| a.node.id.cmp(&b.node.id))
    });
    truncated |= out.len() > limit;
    out.truncate(limit);
    Ok((out, truncated))
}

/// The most chunks of one path a `<path>:<offset>` lookup examines
/// (`MemoryStore::chunk_covering`, RW2-6): the path's chunks in id order up to this many are
/// the candidates, so one document's size bounds the cost and the other documents never
/// enter it. A document split into more chunks than this answers from its first
/// `MAX_SPAN_SCAN` only.
pub(crate) const MAX_SPAN_SCAN: usize = 4096;

/// The active chunk of `ws` from `path` covering byte `offset`
/// (`MemoryStore::chunk_covering`): the path's first `MAX_SPAN_SCAN` chunks by id are the
/// candidates (the inner select), the covering one with the lowest id is decoded; no other
/// row is read into a `Node`.
pub(crate) fn chunk_covering(
    conn: &Connection,
    ws: &str,
    path: &str,
    offset: u64,
) -> Result<Option<kaban_core::Node>> {
    let offset = i64::try_from(offset).unwrap_or(i64::MAX);
    let bound = i64::try_from(MAX_SPAN_SCAN).unwrap_or(i64::MAX);
    let mut st = conn
        .prepare_cached(&format!(
            "SELECT {NODE_COLS} FROM (
               SELECT n.* FROM node n WHERE n.kind = 'Chunk' AND {WS_COL} = ?1 AND n.lifecycle = 'active'
                 AND json_extract(n.props, '$.path') = ?2 ORDER BY n.id LIMIT ?4) n
             WHERE json_extract(n.props, '$.byte_start') <= ?3 AND json_extract(n.props, '$.byte_end') > ?3
             ORDER BY n.id LIMIT 1"
        ))
        .sql()?;
    st.query_row(params![ws, path, offset, bound], row_node)
        .optional()
        .sql()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion
mod tests {
    use super::recall_with;
    use kaban_core::query_budget::QueryBudget;
    use kaban_core::text_index::TextHit;
    use kaban_core::text_index::TextSnapshot;
    use kaban_core::text_index::fake::FakeIndex;
    use kaban_core::{ForgetMode, MemoryStore, NewNode, Node, NodeId, RecallQuery, WriteCtx};

    /// An empty catalog snapshot: the scripted index answers without one.
    fn snapshot() -> TextSnapshot<'static> {
        TextSnapshot {
            generation: 0,
            kbx: std::path::Path::new(""),
            tiers: &[],
            sediment: &[],
        }
    }

    fn ctx(ws: &str) -> WriteCtx {
        WriteCtx::new(kaban_core::WorkspaceId::new(ws), kaban_core::Actor::Agent)
    }

    fn created(store: &crate::SqliteStore, ws: &str, text: &str) -> Node {
        match store
            .remember(
                NewNode {
                    kind: "Fact".into(),
                    text: text.into(),
                    workspace_id: Some(ws.into()),
                    ..Default::default()
                },
                &[],
                &ctx(ws),
            )
            .unwrap()
        {
            kaban_core::RememberOutcome::Created(n) => n,
            kaban_core::RememberOutcome::Existing { node, .. } => panic!("fresh: {node:?}"),
        }
    }

    /// The `rid` of `node`.
    fn row(store: &crate::SqliteStore, node: &Node) -> i64 {
        store
            .lock()
            .query_row("SELECT rid FROM node WHERE id = ?1", [&node.id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    fn hit(rid: i64) -> TextHit {
        TextHit { rid, score: 1.0 }
    }

    /// SS-11: every hit is re-read from SQLite. A tombstoned record (revoked), a record of
    /// another workspace and a row that does not exist are excluded; the current, active,
    /// in-workspace one is returned.
    #[test]
    fn revoked_missing_and_cross_workspace_hits_are_excluded() {
        let store = crate::SqliteStore::open_memory().unwrap();
        let valid = created(&store, "ws1", "quokka valid");
        let revoked = created(&store, "ws1", "quokka revoked");
        let elsewhere = created(&store, "ws2", "quokka elsewhere");
        let valid_rid = row(&store, &valid);
        let revoked_rid = row(&store, &revoked);
        let elsewhere_rid = row(&store, &elsewhere);
        store
            .forget(
                &NodeId::parse(&revoked.id).unwrap(),
                ForgetMode::Tombstone,
                &ctx("ws1"),
            )
            .unwrap();
        let index = FakeIndex {
            lexical: Some(vec![
                hit(1_000_000),
                hit(revoked_rid),
                hit(elsewhere_rid),
                hit(valid_rid),
            ]),
            ..Default::default()
        };
        let q = RecallQuery {
            query: "quokka".into(),
            workspace_id: Some("ws1".into()),
            hops: 0,
            ..Default::default()
        };
        let ontology = kaban_core::shipped::resolved().unwrap();
        let config = kaban_core::config::Recall::default();
        let hits = recall_with(
            &store,
            &ontology,
            &config,
            &q,
            &index,
            &snapshot(),
            &QueryBudget::new(u64::MAX, None),
            &|_| true,
        )
        .unwrap()
        .0;
        let ids: Vec<&str> = hits.iter().map(|h| h.node.id.as_str()).collect();
        assert_eq!(ids, vec![valid.id.as_str()], "{ids:?}");
    }

    /// SS-11 refill: with 2,500 rejected candidates (rows that do not exist) ranked ahead of
    /// the three valid ones, retrieval continues through the pinned view until the eligible
    /// seeds fill or the candidates are exhausted, and the three valid records are returned;
    /// a fixed oversample of one page would return nothing.
    #[test]
    fn valid_results_behind_many_rejected_candidates_are_returned() {
        let store = crate::SqliteStore::open_memory().unwrap();
        let valid: Vec<Node> = (0..3)
            .map(|i| created(&store, "default", &format!("quokka valid {i}")))
            .collect();
        let mut scripted: Vec<TextHit> = (0..2_500).map(|i| hit(1_000_000 + i)).collect();
        for node in &valid {
            scripted.push(hit(row(&store, node)));
        }
        let index = FakeIndex {
            lexical: Some(scripted),
            ..Default::default()
        };
        let q = RecallQuery {
            query: "quokka".into(),
            hops: 0,
            ..Default::default()
        };
        let ontology = kaban_core::shipped::resolved().unwrap();
        let config = kaban_core::config::Recall::default();
        let hits = recall_with(
            &store,
            &ontology,
            &config,
            &q,
            &index,
            &snapshot(),
            &QueryBudget::new(u64::MAX, None),
            &|_| true,
        )
        .unwrap()
        .0;
        let mut ids: Vec<&str> = hits.iter().map(|h| h.node.id.as_str()).collect();
        ids.sort_unstable();
        let mut expected: Vec<&str> = valid.iter().map(|n| n.id.as_str()).collect();
        expected.sort_unstable();
        assert_eq!(ids, expected);
    }

    /// SS-11 (T2 review t2-5): retrieval continues until the deliverable results fill the
    /// limit, counted after every rejection stage. Eleven matching records with the ten
    /// ranked first hidden by the policy (the read gate's reject rule, here the eligibility
    /// predicate): the recall returns the eleventh, not an empty page.
    #[test]
    fn higher_ranked_policy_rejected_records_do_not_empty_the_page() {
        let store = crate::SqliteStore::open_memory().unwrap();
        let hidden: Vec<Node> = (0..10)
            .map(|i| created(&store, "default", &format!("quokka hidden {i}")))
            .collect();
        let shown = created(&store, "default", "quokka shown");
        let scripted: Vec<TextHit> = hidden
            .iter()
            .chain(std::iter::once(&shown))
            .map(|node| hit(row(&store, node)))
            .collect();
        let index = FakeIndex {
            lexical: Some(scripted),
            ..Default::default()
        };
        let q = RecallQuery {
            query: "quokka".into(),
            limit: 10,
            hops: 0,
            ..Default::default()
        };
        let ontology = kaban_core::shipped::resolved().unwrap();
        let config = kaban_core::config::Recall::default();
        let eligible = |node: &Node| !node.text.contains("hidden");
        let hits = recall_with(
            &store,
            &ontology,
            &config,
            &q,
            &index,
            &snapshot(),
            &QueryBudget::new(u64::MAX, None),
            &eligible,
        )
        .unwrap()
        .0;
        let ids: Vec<&str> = hits.iter().map(|h| h.node.id.as_str()).collect();
        assert_eq!(ids, vec![shown.id.as_str()]);
    }

    /// SS-07: an index that cannot answer either mode seeds nothing, so a recall that would
    /// match a stored note through FTS5 is empty, not an error.
    #[test]
    fn an_unavailable_index_yields_an_empty_recall_not_an_error() {
        let store = crate::SqliteStore::open_memory().unwrap();
        let ctx = WriteCtx::new(kaban_core::WorkspaceId::default(), kaban_core::Actor::Agent);
        let note = NewNode {
            kind: "Failure".into(),
            text: "linker could not find libssl".into(),
            ..Default::default()
        };
        store.remember(note, &[], &ctx).unwrap();
        let q = RecallQuery {
            query: "libssl".into(),
            ..Default::default()
        };
        assert_eq!(store.recall(&q).unwrap().len(), 1);
        let ontology = kaban_core::shipped::resolved().unwrap();
        let config = kaban_core::config::Recall::default();
        let hits = recall_with(
            &store,
            &ontology,
            &config,
            &q,
            &FakeIndex::default(),
            &snapshot(),
            &QueryBudget::new(u64::MAX, None),
            &|_| true,
        );
        assert!(hits.unwrap().0.is_empty());
    }
}
