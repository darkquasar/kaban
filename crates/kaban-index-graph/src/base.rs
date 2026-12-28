//! The base extent: a flattened view in the shared extent format.

use std::collections::BTreeMap;

use kaban_core::query_budget::QueryBudget;
use tantivy::directory::OwnedBytes;

use crate::charge::{Phase, Ticker, sort_checked};
use crate::error::GraphError;
use crate::id::LocalId;
use crate::layer::{Extent, KIND_BASE, Net};
use crate::op::{OpKind, Records};
use crate::view::View;

/// An immutable base: the oldest member of a view's chain.
#[derive(Debug, Clone)]
pub struct Base {
    pub(crate) extent: Extent,
}

impl Base {
    /// Open base bytes.
    ///
    /// # Errors
    /// [`GraphError::Corrupt`] when the bytes are not a well-formed base: truncated, padded, a
    /// layer, a section count other than four, sections out of tag order, or any invariant of
    /// a section broken (see [`crate::Layer::open`]); [`GraphError::BudgetExceeded`] as
    /// [`crate::Layer::open`].
    pub fn open(bytes: OwnedBytes, budget: &QueryBudget) -> Result<Base, GraphError> {
        budget.check()?;
        let t = Ticker::new(budget);
        Ok(Base {
            extent: Extent::open(bytes, KIND_BASE, &t)?,
        })
    }

    /// Whether any entry of this base names `n` (see [`crate::Layer::mentions`]).
    #[must_use]
    pub fn mentions(&self, n: LocalId) -> bool {
        self.extent.mentions(n.0)
    }

    /// The records this base holds (see [`crate::Layer::records`]).
    #[must_use]
    pub fn records(&self) -> u64 {
        self.extent.records()
    }
}

/// Build a base from `r` applied in order to an empty graph. The id domain is `n` widened to
/// one past the highest id that survives in the net change (removed nodes, edges and facts are
/// dropped first, so ids named only by removals do not widen it). Only surviving nodes, edges
/// and facts are stored. The base bytes are writer memory, unbudgeted; writing them is polled
/// on `budget`.
///
/// # Errors
/// [`GraphError::BudgetExceeded`] when `budget` refuses at entry or is cancelled or past its
/// deadline while writing.
pub fn build_base(r: &Records, n: u32, budget: &QueryBudget) -> Result<Vec<u8>, GraphError> {
    budget.check()?;
    let t = Ticker::new(budget);
    let mut net = Net::default();
    net.apply(r, &t)?;
    adds(&mut net.nodes, |k| *k, &t)?;
    adds(&mut net.out, |(k, _)| *k, &t)?;
    adds(&mut net.inc, |(k, _)| *k, &t)?;
    adds(&mut net.facts, |(k, _)| *k, &t)?;
    let domain = u64::from(n).max(net.domain());
    Extent::write(KIND_BASE, 0, domain, &net.sections(), None, &t)
}

/// Keep only the additions of `map` (`kind` of an entry), one unit of `t` an entry: the
/// first refusal stops the walk.
fn adds<K: Ord, V>(
    map: &mut BTreeMap<K, V>,
    kind: impl Fn(&V) -> OpKind,
    t: &Ticker<'_>,
) -> Result<(), GraphError> {
    for entry in t.each(Phase::Copy, std::mem::take(map)) {
        let (k, v) = entry?;
        if kind(&v) == OpKind::Add {
            map.insert(k, v);
        }
    }
    Ok(())
}

/// Flatten `view` into base bytes, dropping the `omit` nodes, their edges (both directions)
/// and their facts (the purge path). Everything else that survives is written, including the
/// edges and facts of absent nodes that no removal deleted, so folding at any point of a
/// history never changes a later view (MED-02); presence still hides them. `budget` (`None`:
/// unmetered) is polled every [`crate::BUDGET_CHECK_INTERVAL`] nodes, edges and facts.
///
/// # Errors
/// [`GraphError::BudgetExceeded`] when `budget` refuses or is cancelled.
pub fn fold(
    view: &View<'_>,
    omit: &[LocalId],
    budget: Option<&QueryBudget>,
) -> Result<Vec<u8>, GraphError> {
    let t = Ticker::maybe(budget);
    let mut omit = omit.to_vec();
    sort_checked(&mut omit, |&n| n, &t)?;
    let kept = |n: u32| omit.binary_search(&LocalId(n)).is_err();
    let mut net = Net::default();
    for n in view.present(budget) {
        let n = n?;
        if kept(n.0) {
            net.nodes.insert(n.0, OpKind::Add);
        }
    }
    for n in view.listed(true, &t)?.into_iter().filter(|&n| kept(n)) {
        t.tick(Phase::Merge)?;
        for (m, rel, attr) in view.alive(n, true, &t)? {
            t.tick(Phase::Merge)?;
            if kept(m) {
                net.out.insert((n, m, rel), (OpKind::Add, attr));
                net.inc.insert((m, n, rel), (OpKind::Add, attr));
            }
        }
    }
    for (k, p) in view.alive_facts(&t)? {
        t.tick(Phase::Merge)?;
        if kept(k.0) {
            net.facts.insert(k, (OpKind::Add, p));
        }
    }
    Extent::write(KIND_BASE, 0, view.domain(), &net.sections(), None, &t)
}
