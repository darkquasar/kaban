//! Compaction claims and their publication (spec 11 KER-07, PC-9, 7.4).
//!
//! ```text
//!   claim   => one commit: every input live and unclaimed? => cat_claim rows, else None
//!   (merge work outside the writer lock: seal, fold or purge appends its extents)
//!   publish => one commit through the committer (`Catalog::commit`), generation g:
//!                added extents published, inputs' chain rows replaced by them,
//!                inputs dead_since g, consumed sediment dead = g, claim rows deleted
//!   reclaim => later: punches the dead extents, deletes the dead sediment in chunks
//! ```
//!
//! Two compactions never claim one input: the claim commits before any merge work, and a
//! claim of an input that is claimed, retired or unknown claims nothing.
//!
//! The chain rule of a switch: each affected view names its own change ([`ViewSwitch`]): a
//! run of extents consecutive among its chain's extents of the run's own classes, in chain
//! order, gives way to added extents at the place of its first member (an empty run appends,
//! as a seal does to `main`); other classes' extents keep their places. A run that is not
//! consecutive is refused, so a fold never moves later layers before surviving ones, and a retired extent
//! that any chain still holds after the switch is refused, so a fold in one view never takes a
//! base another view still reads. A pin reads its chains inside its own read transaction
//! (`Pin::load_view`), so a pin taken before the switch still sees the old rows and one taken
//! after sees only the new ones. Consumed sediment rows are only marked dead in the switch
//! (`cat_sediment.dead`, the switch's generation) and pins skip dead rows by the same snapshot
//! rule; reclamation deletes them later, in chunks (`Catalog::reclaim`), so the switch
//! transaction stays short (PC-9 item 1). A refused switch rolls back and hands its claim back
//! ([`PublishFailed`]): the caller retries or releases it ([`Catalog::release`]).
//!
//! [`Catalog::compact`] schedules the units by the `[catalog]` policy and [`Catalog::purge`]
//! rewrites what holds a purged record; both run every unit through the same claim, merge,
//! append and publish, under a maintenance budget per unit (spec 11 7.6).

#![cfg_attr(
    not(feature = "failpoints"),
    expect(
        dead_code,
        reason = "T6's compact (seal, fold, purge) claims and publishes"
    )
)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use kaban_core::config::SealOps;
use kaban_core::query_budget::{BudgetExceeded, BudgetLease, Limit, QueryBudget};
use kaban_core::{BackendSource, Durability, Result, StoreError, ViewName};
use rusqlite::{Connection, OptionalExtension};

use super::Catalog;
use super::checkpoint::CheckpointReport;
use super::class::{ExtentClass, ExtentLocation, IndexClass};
use super::commit::Txn;
use super::fail;
use super::failpoint::{BudgetWindow, Window};
use super::kbx::Unpublished;
use super::pin::{Pin, PinnedView};
use super::reclaim::ReclaimReport;
use super::tables::{ExtentId, ExtentRef, Generation, SedimentRow, SedimentSeq, sql_int, uint};
use crate::sql_error::SqlResultExt;

/// A compaction's claim on its input extents, recorded in `cat_claim` under its own token.
/// Not `Clone`: a claim is published once.
#[derive(Debug)]
pub(crate) struct Claim {
    token: String,
    inputs: Vec<ExtentId>,
}

impl Claim {
    /// The claimed extents, in the order they were asked for.
    pub(crate) fn inputs(&self) -> &[ExtentId] {
        &self.inputs
    }
}

/// One compaction's switch: the extents it wrote, how each affected view's chain changes, the
/// inputs it retires and the sediment rows it sealed, under the claim it holds.
#[derive(Debug)]
pub(crate) struct Publication {
    /// The claim the compaction holds; every replaced and retired extent is one of its inputs.
    pub(crate) claim: Claim,
    /// The extents it appended.
    pub(crate) added: Vec<Unpublished>,
    /// The chain changes, applied in order.
    pub(crate) views: Vec<ViewSwitch>,
    /// The extents it retires: no chain may hold one after the switch.
    pub(crate) retired: Vec<ExtentId>,
    /// The sediment rows it sealed into `added`.
    pub(crate) sediment_consumed: Vec<SedimentSeq>,
}

/// One change of one view's chain: the run `replaced` (consecutive in the chain, in chain
/// order; empty: the end of the chain) gives way to the added extents `added` (indices into
/// [`Publication::added`], in chain order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewSwitch {
    /// The view whose chain changes.
    pub(crate) view: ViewName,
    /// The run of its chain that goes.
    pub(crate) replaced: Vec<ExtentId>,
    /// The added extents that take its place.
    pub(crate) added: Vec<usize>,
}

/// A publication that failed, and the claim it held: its rows are still committed, so the
/// caller releases it ([`Catalog::release`]) or retries with it.
#[derive(Debug)]
pub(crate) struct PublishFailed {
    /// Why it failed (nothing of the switch was published).
    pub(crate) error: StoreError,
    /// The claim, still held.
    pub(crate) claim: Claim,
}

impl From<Box<PublishFailed>> for StoreError {
    fn from(f: Box<PublishFailed>) -> Self {
        f.error
    }
}

/// A switch refused: the commit rolls back and publishes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SwitchRefused {
    /// The claim's rows are gone (recovery cleared them).
    ClaimLost,
    /// A retired extent is not one of the claim's inputs.
    Unclaimed(ExtentId),
    /// A consumed sediment row is unknown or already consumed.
    SedimentConsumed(SedimentSeq),
    /// A view's replaced run is not consecutive in its chain, in chain order.
    NotConsecutive(String),
    /// An added extent is placed in no view, or a view places one that does not exist.
    Unplaced(usize),
    /// A retired extent is still in the chain of a view after the switch.
    StillNeeded {
        /// The retired extent.
        extent: ExtentId,
        /// A view whose chain still holds it.
        view: String,
    },
}

impl std::fmt::Display for SwitchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClaimLost => f.write_str("catalog_switch_refused: the claim is no longer held"),
            Self::Unclaimed(id) => write!(
                f,
                "catalog_switch_refused: extent {} is not an input of the claim",
                id.0
            ),
            Self::SedimentConsumed(seq) => write!(
                f,
                "catalog_switch_refused: sediment row {} is unknown or already consumed",
                seq.0
            ),
            Self::NotConsecutive(view) => write!(
                f,
                "catalog_switch_refused: the run replaced in view {view} is not consecutive in its chain"
            ),
            Self::Unplaced(i) => write!(
                f,
                "catalog_switch_refused: added extent {i} is placed in no view or does not exist"
            ),
            Self::StillNeeded { extent, view } => write!(
                f,
                "catalog_switch_refused: extent {} is retired but view {view} still holds it",
                extent.0
            ),
        }
    }
}

impl std::error::Error for SwitchRefused {}

impl From<SwitchRefused> for StoreError {
    fn from(e: SwitchRefused) -> Self {
        Self::Backend {
            source: BackendSource::new(e),
        }
    }
}

/// Claims made by this process so far: with the process id and the clock, a token no other
/// claim shares.
static CLAIMS: AtomicU64 = AtomicU64::new(0);

impl Catalog {
    /// Claim `inputs` for one compaction: recorded in `cat_claim` in one committed transaction,
    /// before any merge work. `None`, with nothing recorded, when any input is already claimed,
    /// retired or unknown, so two compactions never claim the same extent (KER-07).
    ///
    /// # Errors
    /// SQLite errors (a repeated input among them).
    pub(crate) fn claim(
        &self,
        conn: &mut Connection,
        inputs: &[ExtentId],
    ) -> Result<Option<Claim>> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let token = format!(
            "{}-{}-{}",
            std::process::id(),
            now.as_nanos(),
            CLAIMS.fetch_add(1, Ordering::Relaxed)
        );
        let claimed_at = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
        self.commit(conn, Durability::Normal, |txn| {
            for id in inputs {
                let free: bool = txn
                    .conn()
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM cat_extent e
                          WHERE e.id = ?1 AND e.dead_since IS NULL
                            AND NOT EXISTS(SELECT 1 FROM cat_claim c WHERE c.extent = e.id))",
                        [sql_int(id.0).sql()?],
                        |r| r.get(0),
                    )
                    .sql()?;
                if !free {
                    return Ok(None);
                }
            }
            for id in inputs {
                txn.conn()
                    .execute(
                        "INSERT INTO cat_claim(extent, claim, claimed_at) VALUES (?1, ?2, ?3)",
                        rusqlite::params![sql_int(id.0).sql()?, token, claimed_at],
                    )
                    .sql()?;
            }
            Ok(Some(Claim {
                token: token.clone(),
                inputs: inputs.to_vec(),
            }))
        })
    }

    /// Publish one compaction's switch through the committer (`Catalog::commit`), as one new
    /// generation: the added extents join the chains the retired ones leave (the module's
    /// chain rule), the retired extents are dead since that generation, the consumed sediment
    /// rows are marked dead in it, and the claim ends. Returns the generation and how long the
    /// switch held the write transaction.
    ///
    /// # Errors
    /// [`PublishFailed`] with the claim, still held, and the reason: [`SwitchRefused`] (behind
    /// `StoreError::Backend`) for a lost claim, an unclaimed retired extent or a consumed
    /// sediment row that is unknown or already consumed; the publication refusals of
    /// [`Txn::publish`]; SQLite errors. Any of them rolls the whole switch back.
    pub(crate) fn publish(
        &self,
        conn: &mut Connection,
        p: Publication,
        budget: Option<&QueryBudget>,
    ) -> std::result::Result<(Generation, Duration), Box<PublishFailed>> {
        let Publication {
            claim,
            added,
            views,
            retired,
            sediment_consumed,
        } = p;
        let switched = self.commit_held(conn, Durability::Normal, |txn| {
            if let Some(budget) = budget {
                budget.check()?;
            }
            let generation = txn.generation()?;
            let g = sql_int(generation.0).sql()?;
            let held: u64 = txn
                .conn()
                .query_row(
                    "SELECT count(*) FROM cat_claim WHERE claim = ?1",
                    [&claim.token],
                    |r| uint(r, 0),
                )
                .sql()?;
            if usize::try_from(held).ok() != Some(claim.inputs.len()) {
                return Err(SwitchRefused::ClaimLost.into());
            }
            let replaced = views.iter().flat_map(|v| &v.replaced);
            if let Some(id) = retired
                .iter()
                .chain(replaced)
                .find(|id| !claim.inputs.contains(id))
            {
                return Err(SwitchRefused::Unclaimed(*id).into());
            }
            let placed = |i: usize| views.iter().any(|v| v.added.contains(&i));
            let unknown = views
                .iter()
                .flat_map(|v| &v.added)
                .copied()
                .find(|i| *i >= added.len());
            if let Some(i) = unknown.or_else(|| (0..added.len()).find(|i| !placed(*i))) {
                return Err(SwitchRefused::Unplaced(i).into());
            }
            let mut ids = Vec::with_capacity(added.len());
            for extent in added {
                ids.push(txn.publish(extent, &[])?);
            }
            for switch in &views {
                switch_view(txn, switch, &ids)?;
            }
            for id in &retired {
                if let Some(budget) = budget {
                    budget.check()?;
                }
                let holder: Option<String> = txn
                    .conn()
                    .query_row(
                        "SELECT view FROM cat_view_extent WHERE extent_id = ?1 LIMIT 1",
                        [sql_int(id.0).sql()?],
                        |r| r.get(0),
                    )
                    .optional()
                    .sql()?;
                if let Some(view) = holder {
                    return Err(SwitchRefused::StillNeeded { extent: *id, view }.into());
                }
                txn.conn()
                    .execute(
                        "UPDATE cat_extent SET dead_since = ?1 WHERE id = ?2 AND dead_since IS NULL",
                        rusqlite::params![g, sql_int(id.0).sql()?],
                    )
                    .sql()?;
            }
            // a replaced extent that no view holds after the switches is dead now (a code
            // fold retires nothing explicitly: other views may still hold its inputs)
            for id in views.iter().flat_map(|v| &v.replaced) {
                if let Some(budget) = budget {
                    budget.check()?;
                }
                txn.conn()
                    .execute(
                        "UPDATE cat_extent SET dead_since = ?1 WHERE id = ?2 AND dead_since IS NULL
                           AND NOT EXISTS (SELECT 1 FROM cat_view_extent WHERE extent_id = ?2)",
                        rusqlite::params![g, sql_int(id.0).sql()?],
                    )
                    .sql()?;
            }
            for seq in &sediment_consumed {
                let marked = txn
                    .conn()
                    .execute(
                        "UPDATE cat_sediment SET dead = ?1 WHERE seq = ?2 AND dead IS NULL",
                        rusqlite::params![g, sql_int(seq.0).sql()?],
                    )
                    .sql()?;
                if marked != 1 {
                    return Err(SwitchRefused::SedimentConsumed(*seq).into());
                }
            }
            txn.conn()
                .execute("DELETE FROM cat_claim WHERE claim = ?1", [&claim.token])
                .sql()?;
            fail::point("publish.before_commit");
            if let Some(budget) = budget {
                budget.check()?;
            }
            Ok(generation)
        });
        switched.map_err(|error| Box::new(PublishFailed { error, claim }))
    }

    /// Release `claim` without publishing (after a refused publication, 7.6): its inputs can be
    /// claimed again.
    ///
    /// # Errors
    /// SQLite errors.
    pub(crate) fn release(&self, conn: &mut Connection, claim: Claim) -> Result<()> {
        let Claim { token, .. } = claim;
        self.commit(conn, Durability::Normal, |txn| {
            txn.conn()
                .execute("DELETE FROM cat_claim WHERE claim = ?1", [&token])
                .sql()
                .map(|_| ())
        })
    }
}

/// Apply `switch` to its view's chain: the replaced run, which must be consecutive and in
/// chain order among the chain's extents of its own classes (other classes' extents between
/// its members keep their places), gives way to the added extents (`ids` by index) at the
/// place of its first member; an empty run appends them. Positions are renumbered from 0.
fn switch_view(txn: &Txn<'_>, switch: &ViewSwitch, ids: &[ExtentId]) -> Result<()> {
    let conn = txn.conn();
    let view = switch.view.to_string();
    let old: Vec<(ExtentId, Option<String>)> = {
        let mut stmt = conn
            .prepare(
                "SELECT v.extent_id, e.class FROM cat_view_extent v
                 LEFT JOIN cat_extent e ON e.id = v.extent_id
                 WHERE v.view = ?1 ORDER BY v.position",
            )
            .sql()?;
        let rows = stmt
            .query_map([&view], |r| Ok((ExtentId(uint(r, 0)?), r.get(1)?)))
            .sql()?;
        rows.collect::<rusqlite::Result<_>>().sql()?
    };
    let run = switch.replaced.as_slice();
    if let Some(first) = run.first() {
        let classes: Vec<&Option<String>> = old
            .iter()
            .filter(|(id, _)| run.contains(id))
            .map(|(_, class)| class)
            .collect();
        let same: Vec<ExtentId> = old
            .iter()
            .filter(|(_, class)| classes.contains(&class))
            .map(|(id, _)| *id)
            .collect();
        let at = same.iter().position(|id| id == first);
        if at.and_then(|p| same.get(p..p + run.len())) != Some(run) {
            return Err(SwitchRefused::NotConsecutive(view).into());
        }
    }
    let added: Vec<ExtentId> = switch
        .added
        .iter()
        .filter_map(|&i| ids.get(i).copied())
        .collect();
    let mut chain: Vec<ExtentId> = Vec::with_capacity(old.len() + added.len());
    for (id, _) in &old {
        if run.first() == Some(id) {
            chain.extend(&added);
        } else if !run.contains(id) {
            chain.push(*id);
        }
    }
    if run.is_empty() {
        chain.extend(&added);
    }
    conn.execute("DELETE FROM cat_view_extent WHERE view = ?1", [&view])
        .sql()?;
    let mut insert = conn
        .prepare("INSERT INTO cat_view_extent(view, position, extent_id) VALUES (?1, ?2, ?3)")
        .sql()?;
    for (position, id) in (0_u64..).zip(&chain) {
        insert
            .execute(rusqlite::params![
                view,
                sql_int(position).sql()?,
                sql_int(id.0).sql()?
            ])
            .sql()?;
    }
    Ok(())
}

/// The maintenance budget of one unit of work (one seal, one fold, one class's purge; spec 11
/// 7.6): the memory it may hold and how long it may run. The configured one is
/// [`Catalog::maintenance_budget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactBudget {
    /// The memory ceiling, in bytes.
    pub memory_bytes: u64,
    /// The deadline of one unit.
    pub deadline: Duration,
}

impl CompactBudget {
    /// A fresh query budget for one unit of work.
    fn unit(self) -> QueryBudget {
        QueryBudget::new(self.memory_bytes, Some(self.deadline))
    }
}

/// What a unit of maintenance work does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkKind {
    /// Seal sediment rows into an extent.
    Seal,
    /// Fold consecutive extents of one view into one.
    Fold,
    /// Rewrite extents without purged records.
    Purge,
}

/// One unit of work that published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compacted {
    /// The index class (its catalog name).
    pub class: &'static str,
    /// What it did.
    pub kind: WorkKind,
    /// The generation its switch published.
    pub generation: u64,
    /// The extents it replaced, in chain order.
    pub extents: Vec<u64>,
    /// How many sediment rows it sealed.
    pub sediment_rows: usize,
    /// How long its switch held the write transaction (KER-04's switch hold).
    pub switch_hold: Duration,
}

/// Why a unit of work was skipped (it published nothing and holds no claim).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Another compaction holds a claim on one of its inputs, or an input is retired.
    Claimed,
    /// `maintenance_budget_refused`: its work ran out of its maintenance budget (7.6).
    Budget(BudgetExceeded),
    /// Its switch was refused (the refusal's text): a consumed sediment row, a changed chain.
    Refused(String),
}

/// One unit of work that was skipped, with its inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The index class (its catalog name).
    pub class: &'static str,
    /// What it would have done.
    pub kind: WorkKind,
    /// The extents it would have replaced.
    pub extents: Vec<u64>,
    /// How many sediment rows it would have sealed.
    pub sediment_rows: usize,
    /// Why it was skipped.
    pub reason: SkipReason,
}

/// What one compaction did ([`Catalog::compact`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactReport {
    /// The whole pass was skipped before any unit ran: pinning its inputs (the chains and the
    /// pending rows) ran out of the maintenance budget (`Limit::Memory`:
    /// `inputs_exceed_maintenance_memory`; otherwise `maintenance_deadline_exceeded`). It
    /// published nothing and holds nothing.
    pub pass_skipped: Option<BudgetExceeded>,
    /// The units that published, in the order they ran.
    pub published: Vec<Compacted>,
    /// The units skipped, in the order they ran (a refused unit before its smaller retry).
    pub skipped: Vec<Skipped>,
    /// The reclamation that followed.
    pub reclaim: ReclaimReport,
    /// SQLite free pages the bounded incremental vacuum released.
    pub vacuumed_pages: u64,
    /// The checkpoint tick, when the configured interval had elapsed since the last one.
    pub checkpoint: Option<CheckpointReport>,
    /// The views the retention step marked `needs_reimport` (amendment 3.2), in name order.
    pub views_retired: Vec<String>,
    /// Units refused by their budget at their smallest size (a skipped pass counts one):
    /// recorded in `cat_meta` `last_refused_units` for doctor (7.6).
    pub refused_units: u64,
}

/// What one purge did ([`Catalog::purge`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurgeReport {
    /// One entry per class whose extents were rewritten.
    pub published: Vec<Compacted>,
    /// The classes whose rewrite was skipped: the caller purges again.
    pub skipped: Vec<Skipped>,
    /// The reclamation that followed.
    pub reclaim: ReclaimReport,
}

impl Catalog {
    /// The configured maintenance budget (`[catalog]` `maintenance_memory_mib`,
    /// `maintenance_deadline_ms`).
    pub(crate) fn maintenance_budget(&self) -> CompactBudget {
        CompactBudget {
            memory_bytes: self.config().maintenance_memory_mib.saturating_mul(1 << 20),
            deadline: Duration::from_millis(self.config().maintenance_deadline_ms),
        }
    }

    /// Compact every registered class by the `[catalog]` policy, then reclaim:
    ///
    /// ```text
    ///   maintenance hold (shared) => pin every view
    ///   per class: seal  main's pending rows once seal_due(rows, seal_ops) (rows: n, n/2 .. 1)
    ///              fold  a view's class run past fold_depth or the delta ratio
    ///                    (the newest k of its unshared run, a code view's oldest k: k, k/2 .. 2)
    ///   each unit: claim => merge under its budget => append => publish (one ViewSwitch)
    ///   => retention (views past view_retention: needs_reimport, their extents retire)
    ///   => reclaim => bounded incremental vacuum => checkpoint tick once its interval elapsed
    /// ```
    ///
    /// Retention protects `git_live` (the views of the commits the repository's refs and
    /// worktree heads name, Q7) and their ancestry; `None` (the refs could not be read) skips
    /// it for this pass, since an empty protected set would let a live view go.
    ///
    /// The connection is locked per step, never for the pass: each claim, publication and
    /// release, the retention, the reclamation, the vacuum and the checkpoint take it in turn,
    /// and a unit's merge and append run without it (the committed claim protects the inputs),
    /// so the store's other writers and readers proceed meanwhile.
    ///
    /// A claim another compaction holds skips the unit (`Claimed`); a unit its budget refuses
    /// publishes nothing, hands its claim back and is retried smaller, and the smallest one
    /// refused is reported, never raised; a refused switch is released and reported. A catalog
    /// without a container (in memory) seals and folds nothing.
    ///
    /// # Errors
    /// SQLite, container and storage errors (a budget refusal is a skip, never an error).
    pub(crate) fn compact(
        &self,
        conn: &Mutex<Connection>,
        budget: CompactBudget,
        git_live: Option<&[ViewName]>,
    ) -> Result<CompactReport> {
        let mut report = CompactReport::default();
        if let Some(_hold) = self.maintenance_hold()? {
            // the guard is a temporary of this statement: no merge runs under it
            let pinned = self.pin_every_view(&step(conn), budget);
            match pinned {
                Ok(pinned) => {
                    for class in self.classes() {
                        self.seal_class(conn, &pinned, class.as_ref(), budget, &mut report)?;
                        for view in &pinned.views {
                            self.fold_view(
                                conn,
                                &pinned,
                                view,
                                class.as_ref(),
                                budget,
                                &mut report,
                            )?;
                        }
                    }
                }
                // the inputs did not load within the budget: the whole pass is a skip
                Err(e) => {
                    report.pass_skipped = Some(budget_refusal(&e).ok_or(e)?);
                    report.refused_units += 1;
                }
            }
            if let Some(git_live) = git_live {
                report.views_retired =
                    self.retain_views(&mut step(conn), self.config().view_retention, git_live)?;
            }
            self.record_refused(&mut step(conn), report.refused_units)?;
        }
        report.reclaim = self.reclaim(&mut step(conn))?;
        self.commit(&mut step(conn), Durability::Normal, |txn| {
            let conn = txn.conn();
            crate::changelog::prune(conn, 100_000)?;
            // The maximum allocates the next generation. Surviving catalog rows
            // retain their publication and retirement generations. Active readers
            // have their own SQL snapshot; detached readers hold their inputs.
            conn.execute_batch(
                "DELETE FROM cat_generation
                 WHERE generation < (SELECT max(generation) FROM cat_generation)
                   AND generation NOT IN (
                     SELECT generation FROM cat_extent
                     UNION ALL SELECT dead_since FROM cat_extent WHERE dead_since IS NOT NULL
                     UNION ALL SELECT generation FROM cat_sediment
                     UNION ALL SELECT dead FROM cat_sediment WHERE dead IS NOT NULL
                   )",
            )
            .sql()
        })?;
        report.vacuumed_pages = self.vacuum(&mut step(conn))?;
        report.checkpoint = self.checkpoint_if_due(&step(conn))?;
        Ok(report)
    }

    /// One checkpoint tick when its interval (`[catalog]` `checkpoint_interval_ms`) has
    /// elapsed since this catalog's last one (always before the first), `None` otherwise:
    /// compaction's tick and the one a one-shot write runs after its acknowledgement (KER-09).
    ///
    /// # Errors
    /// The tick's errors.
    pub(crate) fn checkpoint_if_due(&self, conn: &Connection) -> Result<Option<CheckpointReport>> {
        if !self.checkpoint_due() {
            return Ok(None);
        }
        let tick = self.checkpoint_tick(conn)?;
        *self
            .last_tick
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        Ok(Some(tick))
    }

    /// Purge `rids` from every class (spec 11 7.8: explicit omission): claim every live extent
    /// of the class in any view, ask the class to rewrite each one without them, publish the
    /// rewrites in place of the old extents in every chain that holds them (one switch per
    /// class), retire the old ones, then reclaim. A code view's run from its base is rewritten
    /// as one and switches alone, as its fold does (`fold_view`): its extents are shared at
    /// other depths. Every rewritten extent that no unchanged view holds retires, so a view
    /// that took one up after the pin (a child imported meanwhile) refuses the switch, and the
    /// class is pinned and purged again, up to [`PURGE_ATTEMPTS`] times. A class whose claim
    /// or switch is still refused, or whose rewrite its budget refuses, is reported skipped:
    /// the caller purges again.
    ///
    /// The purge first waits for every compaction pass in flight, in any process
    /// ([`Self::await_compaction`]): a seal that pinned its rows before the purge committed
    /// publishes the purged documents into a new tier, and the purge's pin, taken after that
    /// pass ended, sees that tier and rewrites it too.
    ///
    /// # Errors
    /// SQLite, container and storage errors; `BudgetExceeded` (`Limit::Time`) when a pass
    /// outlives the maintenance deadline.
    pub(crate) fn purge(&self, conn: &Mutex<Connection>, rids: &[i64]) -> Result<PurgeReport> {
        let mut report = PurgeReport::default();
        self.await_compaction()?;
        if let Some(_hold) = self.maintenance_hold()? {
            let budget = self.maintenance_budget();
            let mut pinned = self.pin_every_view(&step(conn), budget)?;
            for class in self.classes() {
                let mut attempt = 1;
                loop {
                    let (unit, outcome) = self.purge_class(conn, &pinned, class.as_ref(), rids)?;
                    let Some(unit) = unit else {
                        break;
                    };
                    if matches!(outcome, Outcome::Skipped(SkipReason::Refused(_)))
                        && attempt < PURGE_ATTEMPTS
                    {
                        attempt += 1;
                        pinned = self.pin_every_view(&step(conn), budget)?;
                        continue;
                    }
                    outcome.record(&unit, &mut report.published, &mut report.skipped);
                    break;
                }
            }
        }
        report.reclaim = self.reclaim(&mut step(conn))?;
        Ok(report)
    }

    /// One purge unit of `class` over the views of `pinned` ([`Self::purge`]): the unit and
    /// how it ended, no unit when the class holds no extent.
    fn purge_class<'c>(
        &self,
        conn: &Mutex<Connection>,
        pinned: &Pinned,
        class: &'c dyn IndexClass,
        rids: &[i64],
    ) -> Result<(Option<Unit<'c>>, Outcome)> {
        let budget = self.maintenance_budget();
        // each run to rewrite (a code view's from its base, else one extent) and the views
        // that switch it
        let mut runs: Vec<(Vec<ExtentRef>, Vec<usize>)> = Vec::new();
        for (at, v) in pinned.views.iter().enumerate() {
            let own: Vec<ExtentRef> = v
                .chain()
                .iter()
                .filter(|e| class.classes().contains(&e.class))
                .cloned()
                .collect();
            let from_base = own
                .first()
                .is_some_and(|e| e.class == ExtentClass::CodeBase);
            let split = if from_base {
                vec![own]
            } else {
                own.into_iter().map(|e| vec![e]).collect()
            };
            for run in split {
                match runs.iter_mut().find(|(r, _)| *r == run) {
                    Some((_, views)) => views.push(at),
                    None => runs.push((run, vec![at])),
                }
            }
        }
        let mut extents: Vec<ExtentRef> = Vec::new();
        for e in runs.iter().flat_map(|(run, _)| run) {
            if !extents.contains(e) {
                extents.push(e.clone());
            }
        }
        if extents.is_empty() {
            return Ok((None, Outcome::Nothing));
        }
        let unit = Unit {
            class,
            kind: WorkKind::Purge,
            extents,
            rows: Vec::new(),
        };
        let mut work = budget.unit();
        let outcome = self.run_unit(conn, &unit, &mut work, |work| {
            let mut added = Vec::new();
            let mut views = Vec::new();
            let mut retired: Vec<ExtentId> = Vec::new();
            // the extents of runs that name none of `rids`: their views keep them
            let mut kept: Vec<ExtentId> = Vec::new();
            // each output stays charged while the pass holds it
            let mut held = Vec::new();
            for (run, holders) in &runs {
                let replaced: Vec<ExtentId> = run.iter().map(|e| e.id).collect();
                let Some(bytes) = class.purge(&pinned.pin, run, rids, work)? else {
                    kept.extend(replaced);
                    continue;
                };
                held.push(
                    work.reserve(bytes.len() as u64)
                        .map_err(StoreError::BudgetExceeded)?,
                );
                for &at in holders {
                    views.push(ViewSwitch {
                        view: view_name(&pinned.views[at])?,
                        replaced: replaced.clone(),
                        added: vec![added.len()],
                    });
                }
                // the rewrite takes the class of its oldest input (a base stays a base)
                added.push((run[0].class, bytes));
                for id in replaced {
                    if !retired.contains(&id) {
                        retired.push(id);
                    }
                }
            }
            retired.retain(|id| !kept.contains(id));
            Ok((!added.is_empty()).then_some(Planned {
                added,
                views,
                retired,
                sediment: Vec::new(),
                held: None,
            }))
        })?;
        Ok((Some(unit), outcome))
    }

    /// Wait until no compaction pass is in flight (amendment 2.2.10: every pass holds the
    /// maintenance lock shared for its whole run, in every process): the lock taken exclusive
    /// for an instant, within the maintenance deadline, then released. A catalog without a
    /// container compacts nothing.
    ///
    /// # Errors
    /// The lock's errors; `BudgetExceeded` (`Limit::Time`) when a hold outlives the deadline.
    fn await_compaction(&self) -> Result<()> {
        let (Some(pins), Some(_)) = (&self.pins, self.container) else {
            return Ok(());
        };
        let wait = self.maintenance_budget().deadline;
        match super::pins::exclusive_maintenance(pins, wait)? {
            Some(_lock) => Ok(()),
            None => Err(StoreError::BudgetExceeded(BudgetExceeded {
                limit: Limit::Time,
                value: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            })),
        }
    }

    /// Seal `class`'s pending rows of `main` once the class says they are due, halving the
    /// rows on each budget refusal down to one.
    fn seal_class(
        &self,
        conn: &Mutex<Connection>,
        pinned: &Pinned,
        class: &dyn IndexClass,
        budget: CompactBudget,
        report: &mut CompactReport,
    ) -> Result<()> {
        let Some(main) = pinned.views.iter().find(|v| view_is_main(v)) else {
            return Ok(());
        };
        let rows: Vec<&SedimentRow> = main
            .sediment()
            .iter()
            .filter(|r| class.classes().contains(&r.class))
            .collect();
        let Some(&layer) = class.classes().first() else {
            return Ok(());
        };
        let ops = seal_trigger(layer, &self.config().seal_ops);
        if rows.is_empty() || !class.seal_due(&rows, ops)? {
            return Ok(());
        }
        let main_name = view_name(main)?;
        let mut n = rows.len();
        loop {
            let unit = Unit {
                class,
                kind: WorkKind::Seal,
                extents: Vec::new(),
                rows: rows[..n].to_vec(),
            };
            let mut work = budget.unit();
            let outcome = self.run_unit(conn, &unit, &mut work, |work| {
                Ok(class
                    .seal(&pinned.pin, &unit.rows, work)?
                    .map(|bytes| Planned {
                        added: vec![(layer, bytes)],
                        views: vec![ViewSwitch {
                            view: main_name.clone(),
                            replaced: Vec::new(),
                            added: vec![0],
                        }],
                        retired: Vec::new(),
                        sediment: unit.rows.iter().map(|r| r.seq).collect(),
                        held: None,
                    }))
            })?;
            let retry = outcome.is_budget() && n > 1;
            report.refused_units += u64::from(outcome.is_budget() && !retry);
            outcome.record(&unit, &mut report.published, &mut report.skipped);
            if !retry {
                return Ok(());
            }
            n /= 2;
        }
    }

    /// Fold `class`'s run in `view` once its layers reach the fold depth or outweigh the base
    /// by the delta ratio: the newest k extents of the run no other view holds (for a code view,
    /// the oldest k from its base), k halving on each budget refusal down to two.
    fn fold_view(
        &self,
        conn: &Mutex<Connection>,
        pinned: &Pinned,
        view: &PinnedView,
        class: &dyn IndexClass,
        budget: CompactBudget,
        report: &mut CompactReport,
    ) -> Result<()> {
        let chain = view.chain();
        let owns = |e: &ExtentRef| class.classes().contains(&e.class);
        let own: Vec<&ExtentRef> = chain.iter().filter(|e| owns(e)).collect();
        let Some((base, layers)) = own.split_first() else {
            return Ok(());
        };
        let layer_bytes: u64 = layers.iter().map(|e| kbx_len(e)).sum();
        let cfg = self.config();
        let deep = layers.len() >= usize::try_from(cfg.fold_depth).unwrap_or(usize::MAX);
        #[expect(
            clippy::cast_precision_loss,
            reason = "a ratio of byte counts: the policy needs no exact value"
        )]
        let heavy = layer_bytes as f64 > cfg.fold_delta_ratio * kbx_len(base) as f64;
        if !(deep || heavy) {
            return Ok(());
        }
        // the newest consecutive run of the class's extents that no other view holds (other
        // classes' extents between them do not break it)
        let shared = |e: &ExtentRef| {
            pinned
                .views
                .iter()
                .any(|v| !std::ptr::eq(v.as_ref(), view) && v.chain().contains(e))
        };
        // A code view folds from its base, whatever other views share (a shared base under
        // private deltas folds too): it switches alone, and a replaced extent dies once no view
        // holds it (`publish`). Another class folds the newest run no other view holds.
        let from_base = own[0].class == ExtentClass::CodeBase;
        let first = if from_base {
            0
        } else {
            own.iter().rposition(|e| shared(e)).map_or(0, |p| p + 1)
        };
        let run = &own[first..];
        if run.len() < 2 {
            return Ok(());
        }
        let name = view_name(view)?;
        let mut k = run.len();
        let mut refused = false;
        loop {
            // a retry from the base keeps the base: the oldest k
            let part = if from_base {
                &run[..k]
            } else {
                &run[run.len() - k..]
            };
            let unit = Unit {
                class,
                kind: WorkKind::Fold,
                extents: part.iter().map(|e| (*e).clone()).collect(),
                rows: Vec::new(),
            };
            let ids: Vec<ExtentId> = unit.extents.iter().map(|e| e.id).collect();
            let mut work = budget.unit();
            let outcome = self.run_unit(conn, &unit, &mut work, |work| {
                let Some(bytes) = class.fold(&pinned.pin, &unit.extents, work)? else {
                    return Ok(None);
                };
                // the folded bytes stay live through append and publish
                let held = work.reserve(bytes.len() as u64)?;
                Ok(Some(Planned {
                    // the fold takes the class of its oldest input (a base stays a base)
                    added: vec![(unit.extents[0].class, bytes)],
                    views: vec![ViewSwitch {
                        view: name.clone(),
                        replaced: ids.clone(),
                        added: vec![0],
                    }],
                    retired: if from_base { Vec::new() } else { ids.clone() },
                    sediment: Vec::new(),
                    held: Some(held),
                }))
            })?;
            let retry = outcome.is_budget() && k > 2;
            // A class may not support the smaller suffix. Its earlier budget refusal is
            // still terminal unless a supported retry actually publishes.
            report.refused_units += u64::from(
                (outcome.is_budget() && !retry) || (refused && matches!(outcome, Outcome::Nothing)),
            );
            refused |= outcome.is_budget();
            outcome.record(&unit, &mut report.published, &mut report.skipped);
            if !retry {
                return Ok(());
            }
            k = (k / 2).max(2);
        }
    }

    /// One unit of work: claim its extents, run `work` (the merge, under its budget), append
    /// what it wrote and publish the switch. Every path that publishes nothing hands the claim
    /// back ([`Self::release`]).
    fn run_unit(
        &self,
        conn: &Mutex<Connection>,
        unit: &Unit<'_>,
        budget: &mut QueryBudget,
        work: impl FnOnce(&QueryBudget) -> Result<Option<Planned>>,
    ) -> Result<Outcome> {
        let inputs: Vec<ExtentId> = unit.extents.iter().map(|e| e.id).collect();
        let Some(claim) = self.claim(&mut step(conn), &inputs)? else {
            return Ok(Outcome::Skipped(SkipReason::Claimed));
        };
        self.failpoint(Window::CompactClaimed);
        let planned = match work(budget) {
            Ok(Some(planned)) => planned,
            Ok(None) => {
                self.release(&mut step(conn), claim)?;
                return Ok(Outcome::Nothing);
            }
            Err(e) => {
                self.release(&mut step(conn), claim)?;
                return match budget_refusal(&e) {
                    Some(refused) => Ok(Outcome::Skipped(SkipReason::Budget(refused))),
                    None => Err(e),
                };
            }
        };
        // released when the unit ends, after its append and publish
        let _held = planned.held;
        self.budget_window(BudgetWindow::BeforePublish, budget);
        if let Err(refused) = budget.check() {
            self.release(&mut step(conn), claim)?;
            return Ok(Outcome::Skipped(SkipReason::Budget(refused)));
        }
        match unit.kind {
            WorkKind::Seal => fail::point("seal.mid"),
            WorkKind::Fold => fail::point("fold.mid"),
            WorkKind::Purge => {}
        }
        let mut added = Vec::with_capacity(planned.added.len());
        for (class, bytes) in &planned.added {
            match self.append_extent(*class, bytes) {
                Ok(extent) => added.push(extent),
                Err(e) => {
                    self.release(&mut step(conn), claim)?;
                    return Err(e);
                }
            }
        }
        fail::point("publish.after_append");
        let published = self.publish(
            &mut step(conn),
            Publication {
                claim,
                added,
                views: planned.views,
                retired: planned.retired,
                sediment_consumed: planned.sediment,
            },
            Some(budget),
        );
        match published {
            Ok((generation, hold)) => Ok(Outcome::Published(generation, hold)),
            Err(failed) => {
                let PublishFailed { error, claim } = *failed;
                self.release(&mut step(conn), claim)?;
                match error {
                    StoreError::StorageFatal { .. } => Err(error),
                    StoreError::BudgetExceeded(refused) => {
                        Ok(Outcome::Skipped(SkipReason::Budget(refused)))
                    }
                    refused => Ok(Outcome::Skipped(SkipReason::Refused(refusal_text(
                        &refused,
                    )))),
                }
            }
        }
    }

    /// Pin the latest generation with every view that has a chain, and `main` (its sediment),
    /// loaded under the maintenance budget: its memory ceiling and its deadline.
    fn pin_every_view(&self, conn: &Connection, budget: CompactBudget) -> Result<Pinned> {
        let names: Vec<String> = self.read(conn, |tx| {
            let mut stmt = tx
                .prepare("SELECT DISTINCT view FROM cat_view_extent ORDER BY view")
                .sql()?;
            let rows = stmt.query_map([], |r| r.get(0)).sql()?;
            rows.collect::<rusqlite::Result<_>>().sql()
        })?;
        let mut views = vec![ViewName::Main];
        for name in names {
            let view: ViewName = name.parse().map_err(|e| StoreError::Backend {
                source: BackendSource::new(e),
            })?;
            if !views.contains(&view) {
                views.push(view);
            }
        }
        // one snapshot for the whole pass: every registered class's sediment, loaded once
        let classes: Vec<ExtentClass> = self
            .classes()
            .iter()
            .flat_map(|class| class.classes().iter().copied())
            .collect();
        let views: Vec<(ViewName, &[ExtentClass])> =
            views.into_iter().map(|v| (v, classes.as_slice())).collect();
        let pin = self.pin_untouched(conn, &budget.unit(), &views)?;
        let loaded = views
            .iter()
            .map(|(v, classes)| pin.load_view(conn, v, classes))
            .collect::<Result<Vec<_>>>()?;
        Ok(Pinned { pin, views: loaded })
    }

    /// Record `units` as the refused units of the last pass (`cat_meta` `last_refused_units`).
    fn record_refused(&self, conn: &mut Connection, units: u64) -> Result<()> {
        self.commit(conn, Durability::Normal, |txn| {
            txn.conn()
                .execute(
                    "INSERT INTO cat_meta(key, value) VALUES ('last_refused_units', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [sql_int(units).sql()?],
                )
                .sql()
                .map(|_| ())
        })
    }

    /// Release up to [`VACUUM_PAGES`] of SQLite's free pages (`auto_vacuum = INCREMENTAL`) in
    /// one commit; how many it released.
    fn vacuum(&self, conn: &mut Connection) -> Result<u64> {
        self.commit(conn, Durability::Normal, |txn| {
            let free = |c: &Connection| -> Result<u64> {
                c.query_row("PRAGMA freelist_count", [], |r| uint(r, 0))
                    .sql()
            };
            let before = free(txn.conn())?;
            txn.conn()
                .execute_batch(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES})"))
                .sql()?;
            Ok(before.saturating_sub(free(txn.conn())?))
        })
    }

    /// Whether the scheduled checkpoint's interval (`[catalog]` `checkpoint_interval_ms`) has
    /// elapsed since compaction last ticked it (always before the first tick).
    fn checkpoint_due(&self) -> bool {
        let interval = Duration::from_millis(self.config().checkpoint_interval_ms);
        self.last_tick
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none_or(|at| at.elapsed() >= interval)
    }
}

/// `conn` locked for one step of a pass (a claim, a publication, a release, the reclamation,
/// the vacuum, the checkpoint): the merge work between steps runs without it, its inputs
/// protected by the committed claim rows. A lock a panicked call poisoned is taken over, as
/// the store's own lock does.
fn step(conn: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    conn.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many free pages one compaction's incremental vacuum releases at most.
const VACUUM_PAGES: u32 = 1024;

/// How often [`Catalog::purge`] pins and purges a class whose switch was refused.
const PURGE_ATTEMPTS: u32 = 3;

/// A pin of every view with a chain, and the views it loaded (`main` first).
struct Pinned {
    pin: Pin,
    views: Vec<Arc<PinnedView>>,
}

/// One unit of maintenance work of one class, and its inputs.
struct Unit<'c> {
    class: &'c dyn IndexClass,
    kind: WorkKind,
    extents: Vec<ExtentRef>,
    rows: Vec<&'c SedimentRow>,
}

/// What a unit's merge wrote and how it switches the chains: the new extents' classes and bytes, the
/// chain changes (indices into `added`), the extents it retires and the rows it consumes, and
/// the charge of what it wrote, held until the unit ends.
struct Planned {
    added: Vec<(ExtentClass, Vec<u8>)>,
    views: Vec<ViewSwitch>,
    retired: Vec<ExtentId>,
    sediment: Vec<SedimentSeq>,
    held: Option<BudgetLease>,
}

/// How one unit ended.
enum Outcome {
    /// Its switch published this generation, holding the write transaction this long.
    Published(Generation, Duration),
    /// It published nothing, for this reason.
    Skipped(SkipReason),
    /// Its class had nothing to write.
    Nothing,
}

impl Outcome {
    fn is_budget(&self) -> bool {
        matches!(self, Self::Skipped(SkipReason::Budget(_)))
    }

    /// Add this outcome of `unit` to `published` or `skipped`.
    fn record(self, unit: &Unit<'_>, published: &mut Vec<Compacted>, skipped: &mut Vec<Skipped>) {
        let class = unit.class.classes().first().map_or("", |c| c.as_str());
        let extents = unit.extents.iter().map(|e| e.id.0).collect();
        let sediment_rows = unit.rows.len();
        match self {
            Self::Published(generation, switch_hold) => published.push(Compacted {
                class,
                kind: unit.kind,
                generation: generation.0,
                extents,
                sediment_rows,
                switch_hold,
            }),
            Self::Skipped(reason) => skipped.push(Skipped {
                class,
                kind: unit.kind,
                extents,
                sediment_rows,
                reason,
            }),
            Self::Nothing => {}
        }
    }
}

/// The `[catalog.seal_ops]` value of `class`, which its `IndexClass::seal_due` judges its
/// pending rows by (the test class takes the graph's).
fn seal_trigger(class: ExtentClass, ops: &SealOps) -> u32 {
    match class {
        ExtentClass::TextTier => ops.text,
        ExtentClass::GraphBase | ExtentClass::GraphLayer => ops.graph,
        ExtentClass::CodeBase | ExtentClass::CodeLayer => ops.code,
        #[cfg(any(test, feature = "failpoints"))]
        ExtentClass::Test => ops.graph,
    }
}

/// The length of `e`'s bytes in the container (0 for a cold file).
fn kbx_len(e: &ExtentRef) -> u64 {
    match e.location {
        ExtentLocation::Kbx { len, .. } => len,
        ExtentLocation::File { .. } => 0,
    }
}

/// Whether `view` is `main`.
fn view_is_main(view: &PinnedView) -> bool {
    view.name() == ViewName::Main.to_string()
}

/// `view`'s name as a [`ViewName`].
fn view_name(view: &PinnedView) -> Result<ViewName> {
    view.name().parse().map_err(|e| StoreError::Backend {
        source: BackendSource::new(e),
    })
}

/// The budget refusal behind `e` (a class's `seal`, `fold` or `purge` failed its
/// reservation, its deadline or its cancellation), `None` for any other error.
fn budget_refusal(e: &StoreError) -> Option<BudgetExceeded> {
    match e {
        StoreError::BudgetExceeded(refused) => Some(*refused),
        _ => None,
    }
}

/// The text a refused switch is reported by: the refusal's own (`catalog_switch_refused: ...`).
fn refusal_text(e: &StoreError) -> String {
    match e {
        StoreError::Backend { source } => source.driver().to_string(),
        other => other.to_string(),
    }
}
