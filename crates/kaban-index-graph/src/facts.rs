//! The node fact section of an extent: changes sorted by (node, key) with aligned kinds and
//! payload offsets.

use std::cmp::Ordering;

use tantivy::directory::OwnedBytes;

use crate::charge::{Phase, Ticker};
use crate::error::GraphError;
use crate::op::{OpKind, Reader, column, corrupt, kind_byte, kind_from, put_len};
use crate::presence::check_kinds;

/// One fact change as written.
pub(crate) type FactEntry<'p> = ((u32, u8), OpKind, &'p [u8]);

/// A parsed fact section.
#[derive(Debug, Clone)]
pub(crate) struct Facts {
    count: usize,
    nodes: OwnedBytes,
    keys: OwnedBytes,
    kinds: OwnedBytes,
    offsets: OwnedBytes,
    payload: OwnedBytes,
}

impl Facts {
    /// The fact entries held.
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    /// Write `entries`, sorted by (node, key) and unique; each entry's node, key, kind and
    /// offset columns and copying its payload are one unit of `t` each.
    pub(crate) fn write(
        out: &mut Vec<u8>,
        entries: &[FactEntry<'_>],
        t: &Ticker<'_>,
    ) -> Result<(), GraphError> {
        put_len(out, entries.len());
        for entry in t.each(Phase::Copy, entries) {
            out.extend_from_slice(&entry?.0.0.to_le_bytes());
        }
        for entry in t.each(Phase::Copy, entries) {
            out.push(entry?.0.1);
        }
        for entry in t.each(Phase::Copy, entries) {
            out.push(kind_byte(entry?.1));
        }
        let mut offset = 0u64;
        out.extend_from_slice(&offset.to_le_bytes());
        for entry in t.each(Phase::Copy, entries) {
            offset += entry?.2.len() as u64;
            out.extend_from_slice(&offset.to_le_bytes());
        }
        for entry in t.each(Phase::Copy, entries) {
            out.extend_from_slice(entry?.2);
        }
        Ok(())
    }

    /// Parse a fact section and validate it in one pass: (node, key) strictly ascend with every
    /// node below `domain`, every kind is known and payload offsets start at zero and never
    /// decrease.
    pub(crate) fn parse(
        r: &mut Reader<'_>,
        file: &OwnedBytes,
        domain: u64,
        t: &Ticker<'_>,
    ) -> Result<Self, GraphError> {
        let count = r.count(4 + 1 + 1 + 8, "facts")?;
        let nodes = r.slice(file, count * 4, "fact nodes")?;
        let keys = r.slice(file, count, "fact keys")?;
        let kinds = r.slice(file, count, "fact kinds")?;
        let offsets = r.slice(file, (count + 1) * 8, "fact offsets")?;
        let total = column::<8>(&offsets, count)
            .map(u64::from_le_bytes)
            .and_then(|t| usize::try_from(t).ok())
            .ok_or_else(|| corrupt("fact payload"))?;
        let payload = r.slice(file, total, "fact payload")?;
        check_kinds(&kinds, "fact kinds", t)?;
        let facts = Self {
            count,
            nodes,
            keys,
            kinds,
            offsets,
            payload,
        };
        let mut prev: Option<(u32, u8)> = None;
        for i in 0..count {
            t.tick(Phase::Validate)?;
            let key = facts.key_at(i).ok_or_else(|| corrupt("fact keys"))?;
            if u64::from(key.0) >= domain || prev.is_some_and(|p| p >= key) {
                return Err(corrupt("fact order or domain"));
            }
            prev = Some(key);
        }
        let mut last = 0u64;
        for (i, &o) in facts.offsets.as_chunks::<8>().0.iter().enumerate() {
            t.tick(Phase::Validate)?;
            let o = u64::from_le_bytes(o);
            if (i == 0 && o != 0) || o < last {
                return Err(corrupt("fact offsets"));
            }
            last = o;
        }
        Ok(facts)
    }

    /// The entries of `node`, in key order.
    pub(crate) fn of_node(&self, node: u32) -> impl Iterator<Item = FactEntry<'_>> + '_ {
        let first = self.partition(|(n, _)| n < node);
        let end = self.partition(|(n, _)| n <= node);
        (first..end).filter_map(|i| self.entry(i))
    }

    /// The first index whose key fails `before` (keys are sorted).
    fn partition(&self, before: impl Fn((u32, u8)) -> bool) -> usize {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.key_at(mid).is_some_and(&before) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn key_at(&self, i: usize) -> Option<(u32, u8)> {
        Some((
            u32::from_le_bytes(column::<4>(&self.nodes, i)?),
            *self.keys.get(i)?,
        ))
    }

    fn entry(&self, i: usize) -> Option<FactEntry<'_>> {
        let off = |j| {
            column::<8>(&self.offsets, j)
                .map(u64::from_le_bytes)
                .and_then(|o| usize::try_from(o).ok())
        };
        let (lo, hi) = (off(i)?, off(i + 1)?);
        let payload = self.payload.get(lo..hi)?;
        Some((
            self.key_at(i)?,
            kind_from(*self.kinds.get(i)?).ok()?,
            payload,
        ))
    }

    /// The change this extent records for fact `key` of `node`, if any.
    pub(crate) fn get(&self, node: u32, key: u8) -> Option<(OpKind, &[u8])> {
        let want = (node, key);
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.key_at(mid)?.cmp(&want) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return self.entry(mid).map(|(_, k, p)| (k, p)),
            }
        }
        None
    }

    /// Every change in (node, key) order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = FactEntry<'_>> + '_ {
        (0..self.count).map_while(|i| self.entry(i))
    }
}
