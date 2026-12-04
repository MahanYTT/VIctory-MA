//! What a host list was last given for its root parameters and its vertex and
//! index buffers, so that a draw that sets the same value again records
//! nothing (`VICTORY_STATE_CACHE=0`: every call is recorded, as before).
//!
//! Ported from ProjectLeonida/mandy (`ef9008cc`, GPL-3.0-or-later): a title
//! draws thousands of times a frame and repeatedly re-binds identical root
//! constants, root views, one-view tables, and vertex/index buffers.
//!
//! `VICTORY_STATE_CACHE=0` disables caching and records every call.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The root parameters a signature can have (64 dwords max).
const PARAMS: usize = 64;

/// What the calls are counted by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Constants,
    Cbv,
    Srv,
    Uav,
    Table,
    Vertex,
    Index,
}

/// The kinds, as counted.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) const KINDS: [&str; 7] = [
    "root constants",
    "root CBVs",
    "root SRVs",
    "root UAVs",
    "tables",
    "vertex buffers",
    "index buffers",
];

static ISSUED: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static SKIPPED: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// The counts since the last call: recorded, left out.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn take() -> ([u64; 7], [u64; 7]) {
    (
        std::array::from_fn(|i| ISSUED[i].swap(0, Relaxed)),
        std::array::from_fn(|i| SKIPPED[i].swap(0, Relaxed)),
    )
}

/// Whether the cache is on (`VICTORY_STATE_CACHE=0` turns it off).
pub(crate) fn on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_STATE_CACHE") {
        return on;
    }
    crate::toggled!("VICTORY_STATE_CACHE")
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Given {
    kind: u8,
    value: u64,
}

struct Side {
    given: [Given; PARAMS],
    given_known: u64,
    constants: Vec<Vec<u32>>,
    known: u64,
}

impl Default for Side {
    fn default() -> Self {
        Side {
            given: [Given::default(); PARAMS],
            given_known: 0,
            constants: Vec::new(),
            known: 0,
        }
    }
}

impl Side {
    #[inline]
    fn clear(&mut self) {
        self.given_known = 0;
        self.known = 0;
    }
}

pub(crate) type VertexView = (u64, u32, u32);
pub(crate) type IndexView = (u64, u32, i32);

#[derive(Default)]
pub(crate) struct Cache {
    seen: bool,
    sides: [Side; 2],
    vertex: [VertexView; 32],
    vertex_known: u32,
    index: Option<IndexView>,
    issued: [u64; 7],
    skipped: [u64; 7],
}

impl Drop for Cache {
    fn drop(&mut self) {
        self.flush_stats();
    }
}

impl Cache {
    fn flush_stats(&mut self) {
        for i in 0..KINDS.len() {
            if self.issued[i] != 0 {
                ISSUED[i].fetch_add(self.issued[i], Relaxed);
                self.issued[i] = 0;
            }
            if self.skipped[i] != 0 {
                SKIPPED[i].fetch_add(self.skipped[i], Relaxed);
                self.skipped[i] = 0;
            }
        }
    }

    pub(crate) fn sync(&mut self) -> bool {
        let now = on();
        if now != self.seen {
            self.clear();
            self.seen = now;
        }
        now
    }

    pub(crate) fn clear(&mut self) {
        self.flush_stats();
        for side in &mut self.sides {
            side.clear();
        }
        self.vertex_known = 0;
        self.index = None;
    }

    pub(crate) fn side_changed(&mut self, compute: bool) {
        self.sides[usize::from(compute)].clear();
    }

    pub(crate) fn heaps_changed(&mut self) {
        for side in &mut self.sides {
            side.clear();
        }
    }

    pub(crate) fn constant_set(&mut self, compute: bool, param: u32) {
        if let Some(bit) = 1u64.checked_shl(param).filter(|_| (param as usize) < PARAMS) {
            self.sides[usize::from(compute)].known &= !bit;
        }
    }

    pub(crate) fn vertex_set(&mut self, slot: u32) {
        self.vertex_known &= !(1u32.checked_shl(slot).unwrap_or(0));
    }

    #[inline]
    fn count(&mut self, kind: Kind, issue: bool) -> bool {
        let at = kind as usize;
        if issue {
            self.issued[at] += 1;
        } else {
            self.skipped[at] += 1;
        }
        issue
    }

    pub(crate) fn constants(&mut self, compute: bool, param: u32, values: &[u32]) -> bool {
        if !self.seen || param as usize >= PARAMS {
            return true;
        }
        let side = &mut self.sides[usize::from(compute)];
        if side.constants.is_empty() {
            side.constants.resize_with(PARAMS, Vec::new);
        }
        let bit = 1u64 << param;
        let held = &mut side.constants[param as usize];
        if side.known & bit != 0 && held.as_slice() == values {
            return self.count(Kind::Constants, false);
        }
        held.clear();
        held.extend_from_slice(values);
        side.known |= bit;
        self.count(Kind::Constants, true)
    }

    pub(crate) fn descriptor(&mut self, compute: bool, kind: Kind, param: u32, value: u64) -> bool {
        if !self.seen || param as usize >= PARAMS {
            return true;
        }
        let bit = 1u64 << param;
        let given = Given { kind: kind as u8 + 1, value };
        let side = &mut self.sides[usize::from(compute)];
        let slot = &mut side.given[param as usize];
        if side.given_known & bit != 0 && *slot == given {
            return self.count(kind, false);
        }
        *slot = given;
        side.given_known |= bit;
        self.count(kind, true)
    }

    pub(crate) fn vertex(&mut self, views: &[VertexView]) -> bool {
        if !self.seen || views.len() > self.vertex.len() {
            return true;
        }
        let all = if views.len() == 32 { u32::MAX } else { (1u32 << views.len()) - 1 };
        if self.vertex_known & all == all && self.vertex[..views.len()] == *views {
            return self.count(Kind::Vertex, false);
        }
        self.vertex[..views.len()].copy_from_slice(views);
        self.vertex_known |= all;
        self.count(Kind::Vertex, true)
    }

    pub(crate) fn index(&mut self, view: IndexView) -> bool {
        if !self.seen {
            return true;
        }
        if self.index == Some(view) {
            return self.count(Kind::Index, false);
        }
        self.index = Some(view);
        self.count(Kind::Index, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn cache() -> Cache {
        let mut c = Cache::default();
        c.seen = true;
        c
    }

    #[test]
    fn constants_equal_are_skipped_and_changed_are_recorded() {
        let mut c = cache();
        assert!(c.constants(false, 3, &[1, 2, 3]));
        assert!(!c.constants(false, 3, &[1, 2, 3]));
        assert!(c.constants(false, 3, &[1, 2, 4]));
        assert!(!c.constants(false, 3, &[1, 2, 4]));
        assert!(c.constants(false, 3, &[1, 2]));
        assert!(c.constants(false, 4, &[1, 2]));
        assert!(c.constants(true, 3, &[1, 2]));
        assert!(!c.constants(true, 3, &[1, 2]));
        assert_eq!((c.issued[0], c.skipped[0]), (5, 3));
    }

    #[test]
    fn descriptors_are_told_apart_by_kind_and_value() {
        let mut c = cache();
        assert!(c.descriptor(false, Kind::Srv, 1, 0x1000));
        assert!(!c.descriptor(false, Kind::Srv, 1, 0x1000));
        assert!(c.descriptor(false, Kind::Srv, 1, 0x2000));
        assert!(c.descriptor(false, Kind::Table, 1, 0x2000));
        assert!(!c.descriptor(false, Kind::Table, 1, 0x2000));
        assert!(c.descriptor(true, Kind::Table, 1, 0x2000));
    }

    #[test]
    fn a_root_signature_drops_one_side() {
        let mut c = cache();
        c.constants(false, 0, &[7]);
        c.constants(true, 0, &[7]);
        c.descriptor(false, Kind::Srv, 2, 5);
        c.descriptor(true, Kind::Srv, 2, 5);
        c.side_changed(true);
        assert!(!c.constants(false, 0, &[7]));
        assert!(!c.descriptor(false, Kind::Srv, 2, 5));
        assert!(c.constants(true, 0, &[7]));
        assert!(c.descriptor(true, Kind::Srv, 2, 5));
    }

    #[test]
    fn heaps_drop_both_sides_but_not_the_input_assembler() {
        let mut c = cache();
        c.constants(false, 0, &[7]);
        c.constants(true, 0, &[7]);
        c.descriptor(true, Kind::Table, 1, 9);
        c.vertex(&[(1, 2, 3)]);
        c.index((1, 2, 3));
        c.heaps_changed();
        assert!(c.constants(false, 0, &[7]));
        assert!(c.constants(true, 0, &[7]));
        assert!(c.descriptor(true, Kind::Table, 1, 9));
        assert!(!c.vertex(&[(1, 2, 3)]));
        assert!(!c.index((1, 2, 3)));
    }

    #[test]
    fn a_reset_drops_everything() {
        let mut c = cache();
        c.constants(false, 0, &[7]);
        c.descriptor(true, Kind::Table, 1, 9);
        c.vertex(&[(1, 2, 3), (4, 5, 6)]);
        c.index((1, 2, 3));
        c.clear();
        assert_eq!(c.sides[0].given_known, 0);
        assert_eq!(c.sides[1].given_known, 0);
        assert!(c.constants(false, 0, &[7]));
        assert!(c.descriptor(true, Kind::Table, 1, 9));
        assert!(c.vertex(&[(1, 2, 3), (4, 5, 6)]));
        assert!(c.index((1, 2, 3)));
    }

    #[test]
    fn clear_flushes_stats_without_double_counting_on_drop() {
        let mut c = cache();
        assert!(c.descriptor(false, Kind::Cbv, 0, 0x1000));
        assert!(!c.descriptor(false, Kind::Cbv, 0, 0x1000));
        assert_eq!(c.issued[Kind::Cbv as usize], 1);
        assert_eq!(c.skipped[Kind::Cbv as usize], 1);
        let before_i = ISSUED[Kind::Cbv as usize].load(Ordering::Relaxed);
        let before_s = SKIPPED[Kind::Cbv as usize].load(Ordering::Relaxed);
        c.clear();
        // clear() flushes local counters into the globals and zeroes them so Drop cannot double-count.
        assert_eq!(c.issued[Kind::Cbv as usize], 0);
        assert_eq!(c.skipped[Kind::Cbv as usize], 0);
        assert!(ISSUED[Kind::Cbv as usize].load(Ordering::Relaxed) > before_i);
        assert!(SKIPPED[Kind::Cbv as usize].load(Ordering::Relaxed) > before_s);
        // A second flush or Drop with zeroed local counters is a no-op on c.
        c.flush_stats();
        assert_eq!(c.issued.iter().sum::<u64>(), 0);
        assert_eq!(c.skipped.iter().sum::<u64>(), 0);
        drop(c);
    }

    #[test]
    fn a_single_constant_drops_its_parameter() {
        let mut c = cache();
        c.constants(true, 2, &[1, 2, 3]);
        c.constants(true, 3, &[1]);
        c.constant_set(true, 2);
        assert!(c.constants(true, 2, &[1, 2, 3]));
        assert!(!c.constants(true, 3, &[1]));
    }

    #[test]
    fn vertex_buffers_compare_by_prefix_and_slot() {
        let mut c = cache();
        assert!(c.vertex(&[(1, 1, 1), (2, 2, 2)]));
        assert!(!c.vertex(&[(1, 1, 1)]));
        assert!(c.vertex(&[(1, 1, 1), (2, 2, 2), (3, 3, 3)]));
        assert!(!c.vertex(&[(1, 1, 1), (2, 2, 2), (3, 3, 3)]));
        assert!(c.vertex(&[(1, 1, 1), (9, 9, 9), (3, 3, 3)]));
        c.vertex_set(1);
        assert!(c.vertex(&[(1, 1, 1), (9, 9, 9)]));
        assert!(!c.vertex(&[(1, 1, 1), (9, 9, 9)]));
        assert!(c.vertex(&[(0, 0, 0); 32]));
        assert!(!c.vertex(&[(0, 0, 0); 32]));
    }

    #[test]
    fn index_buffers_are_skipped_when_equal() {
        let mut c = cache();
        assert!(c.index((1, 2, 57)));
        assert!(!c.index((1, 2, 57)));
        assert!(c.index((1, 2, 42)));
    }

    #[test]
    fn parameters_past_the_table_are_always_recorded() {
        let mut c = cache();
        assert!(c.constants(false, 64, &[1]));
        assert!(c.constants(false, 64, &[1]));
        assert!(c.descriptor(false, Kind::Srv, 200, 1));
        assert!(c.descriptor(false, Kind::Srv, 200, 1));
        c.constant_set(false, 64);
        c.vertex_set(40);
    }

    #[test]
    fn sync_clears_when_the_switch_changes() {
        let mut c = cache();
        c.constants(false, 0, &[1]);
        c.vertex(&[(1, 1, 1)]);
        assert_ne!(c.sides[0].known, 0);
        c.seen = !on();
        let now = c.sync();
        assert_eq!(now, on());
        assert_eq!(c.vertex_known, 0);
        assert_eq!(c.sides[0].known, 0);
        assert_eq!(c.sides[0].given_known, 0);
    }
}
