//! Disjoint sorted byte-interval coalescer for per-copy `Step::Refresh` spans.
//!
//! Previously `Batch::copy_spans`, `Batch::add`, and `pending_refresh_spans`
//! collapsed every refresh on the same `Shadow` into one `(min, max)` hull. On
//! multi-megabyte title heaps, two small refreshes far apart bridged across
//! megabytes of untouched (or concurrently GPU-written!) memory, inflating
//! write-watch queries, `Self::update` page scans, and false `stale_under_flights`
//! settles. [`DisjointIntervals`] keeps touching/overlapping intervals merged
//! with zero heap allocation on the 1-interval common case.

use std::sync::Arc;

use super::ByCopy;
use crate::shadow::Shadow;

/// Sorted, non-overlapping, non-touching half-open intervals `[from, to)` with
/// inline storage for the common single-interval case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DisjointIntervals {
    first: Option<(usize, usize)>,
    rest: Vec<(usize, usize)>,
}

impl DisjointIntervals {
    #[inline]
    pub(super) fn from_one(from: usize, to: usize) -> Self {
        if from >= to {
            Self::default()
        } else {
            Self { first: Some((from, to)), rest: Vec::new() }
        }
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.rest.len()
    }

    /// Inserts `[from, to)`, coalescing only touching or overlapping intervals
    /// (`next.0 <= prev.1`) while keeping disjoint gaps separate.
    pub(super) fn insert(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let Some(first) = self.first else {
            self.first = Some((from, to));
            return;
        };
        if self.rest.is_empty() {
            if to < first.0 {
                self.first = Some((from, to));
                self.rest.push(first);
            } else if from > first.1 {
                self.rest.push((from, to));
            } else {
                self.first = Some((first.0.min(from), first.1.max(to)));
            }
            return;
        }
        // Temporarily materialize `[first, rest..]` in `rest` only when >= 2 intervals exist.
        let mut all = std::mem::take(&mut self.rest);
        all.insert(0, first);
        let pos = all.partition_point(|&(a, _)| a < from);
        let mut start = pos;
        let mut merged_from = from;
        let mut merged_to = to;
        if start > 0 && all[start - 1].1 >= merged_from {
            start -= 1;
            merged_from = all[start].0.min(merged_from);
            merged_to = all[start].1.max(merged_to);
        }
        let mut end = pos;
        while end < all.len() && all[end].0 <= merged_to {
            merged_from = merged_from.min(all[end].0);
            merged_to = merged_to.max(all[end].1);
            end += 1;
        }
        if start == end {
            all.insert(start, (merged_from, merged_to));
        } else {
            all[start] = (merged_from, merged_to);
            if end > start + 1 {
                all.drain(start + 1..end);
            }
        }
        self.first = Some(all.remove(0));
        self.rest = all;
    }

    #[inline]
    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.first.into_iter().chain(self.rest.iter().copied())
    }
}

/// Ordered per-`Shadow` disjoint refresh interval table with reuse of backing allocations.
#[derive(Default)]
pub(super) struct CopySpanTable {
    entries: Vec<(Arc<Shadow>, DisjointIntervals)>,
    by_key: ByCopy<usize>,
    last: (usize, usize),
}

impl CopySpanTable {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.by_key.clear();
        self.last = (0, 0);
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn add(&mut self, shadow: &Arc<Shadow>, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let key = Arc::as_ptr(shadow) as usize;
        let idx = if self.last.0 == key && key != 0 {
            self.last.1
        } else {
            match self.by_key.entry(key) {
                std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                std::collections::hash_map::Entry::Vacant(place) => {
                    let i = self.entries.len();
                    place.insert(i);
                    self.entries.push((shadow.clone(), DisjointIntervals::from_one(from, to)));
                    self.last = (key, i);
                    return;
                }
            }
        };
        self.last = (key, idx);
        self.entries[idx].1.insert(from, to);
    }

    pub(super) fn remove(&mut self, shadow: &Arc<Shadow>) -> Option<(Arc<Shadow>, DisjointIntervals)> {
        let key = Arc::as_ptr(shadow) as usize;
        let idx = self.by_key.remove(&key)?;
        self.last = (0, 0);
        let removed = self.entries.swap_remove(idx);
        if let Some(moved) = self.entries.get(idx) {
            self.by_key.insert(Arc::as_ptr(&moved.0) as usize, idx);
        }
        Some(removed)
    }

    pub(super) fn drain_into(&mut self, out: &mut Vec<(Arc<Shadow>, usize, usize)>) {
        out.clear();
        for (shadow, intervals) in self.entries.drain(..) {
            let n = intervals.len();
            let mut it = intervals.iter();
            if n == 1 {
                if let Some((from, to)) = it.next() {
                    out.push((shadow, from, to));
                }
            } else {
                for (i, (from, to)) in it.enumerate() {
                    if i + 1 == n {
                        out.push((shadow, from, to));
                        break;
                    }
                    out.push((shadow.clone(), from, to));
                }
            }
        }
        self.by_key.clear();
        self.last = (0, 0);
    }

    #[inline]
    pub(super) fn iter_entries(&self) -> impl Iterator<Item = &(Arc<Shadow>, DisjointIntervals)> {
        self.entries.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::DisjointIntervals;

    #[test]
    fn disjoint_intervals_preserve_gaps_and_coalesce_touching_or_overlapping() {
        let mut s = DisjointIntervals::default();
        assert!(s.is_empty());

        // Two small refreshes 60 MiB apart stay two separate 256B intervals (no 60 MiB hull!).
        s.insert(0x1000, 0x1100);
        s.insert(0x03C0_1000, 0x03C0_1100);
        assert_eq!(s.iter().collect::<Vec<_>>(), vec![(0x1000, 0x1100), (0x03C0_1000, 0x03C0_1100)]);

        // Middle disjoint interval stays sorted and separate.
        s.insert(0x5000, 0x5200);
        assert_eq!(
            s.iter().collect::<Vec<_>>(),
            vec![(0x1000, 0x1100), (0x5000, 0x5200), (0x03C0_1000, 0x03C0_1100)]
        );

        // Touching right edge coalesces without absorbing `[0x5000, 0x5200)`.
        s.insert(0x1100, 0x1400);
        assert_eq!(
            s.iter().collect::<Vec<_>>(),
            vec![(0x1000, 0x1400), (0x5000, 0x5200), (0x03C0_1000, 0x03C0_1100)]
        );

        // Bridging interval merges `[0x1000, 0x1400)` and `[0x5000, 0x5200)` while keeping 60 MiB tail apart.
        s.insert(0x1300, 0x5000);
        assert_eq!(
            s.iter().collect::<Vec<_>>(),
            vec![(0x1000, 0x5200), (0x03C0_1000, 0x03C0_1100)]
        );
    }
}
