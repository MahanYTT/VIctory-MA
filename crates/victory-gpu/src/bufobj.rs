//! Buffer objects of the write-combined and coherent heaps that the CPU
//! writes and the GPU only reads ("uploaded").
//!
//! **The class**, decided at `gbuf_create_resource` 0x14006DC20
//! (`crate::wcheap`): the creation allocated the object's memory, all of it
//! lies in the write-combined heap or in a reservation labelled GPU
//! coherent (`crate::regions`), it has no GPU-write bind (0x80, 0x104,
//! 0x108; a member of a ring made inside `crate::wcheap::object_rings_making`'s
//! functions is judged without its copy-destination bit) and no "the CPU
//! reads this" mark (bit 2 of the GPU's kind).
//! Whether the API makes a resource for it does not enter. A creation on
//! borrowed memory (its memory field set by the caller) starting in one of
//! the two heaps is a candidate by the same rule and two more: the API made
//! no resource for it inside the creation, and no registered buffer or
//! object holds a byte of it (an alias over a live owner); registered at
//! the return, its release is seen at `gbuf_release` 0x144FAFDB0, which
//! names it (`gbuf_release_parts` is passed only memory a buffer owned).
//!
//! **What is done with it.** The object is registered once
//! (`crate::shadow`): by the API's creation inside the title's call when
//! there is one, else at the call's return with count x stride. Its host
//! copy is made at its first use (a bind, view or copy that finds it by
//! address), in the card's memory, shaped as the copy of memory the GPU
//! owns, and title memory's bytes go up to it ahead of the next
//! submission; the whole object goes up again at each close of a write
//! lock on it (`tex_unlock` at entry, mode other than read), seen opened or
//! not. Nothing asks the write watch, refreshes, snapshots, compares or
//! writes back for it. Its range is not the GPU's: title memory stays the
//! truth, for the title and for the layer's own readers of it. A list
//! that reads it while a write lock on it is open is noted
//! (`crate::host::HostList::note_open_use`), and the object's bytes as
//! they are then go up ahead of that list's submission. A table's entry of
//! its copy is asked at the list's first take of it and again after any
//! write lock on an object opens ([`opened`]): a read under an open lock
//! follows an ask made while that lock was open. Its release
//! (`gbuf_release_parts` at entry) takes its entry out however it was
//! registered; lists and waiting uploads keep its copy.
//!
//! **Leaving the class** ([`Leave`]): a read lock on it, shader writes a
//! list declares on its copy, a copy of the title's into it, a write of the
//! layer's into its title memory. The object is mirrored from then on: its
//! entry gets a mirrored copy at the next lookup (`crate::shadow::lookup`).
//! What the operation that found it wrote into the uploaded copy is in
//! neither title memory nor that mirrored copy.
//!
//! **Counts** ([`report`], diagnostics builds): objects alive and the card's
//! memory their copies hold, creations by heap, candidates left out by
//! reason, uploads, objects that left by reason (each said once per reason
//! and creation chain), the miss count (asks in the two heaps that find no
//! registered object, by who asked and what the address is), the open-lock
//! count (lists that used an object while a write lock on it was open, and
//! of them those submitted with it still open) and, in diagnostics builds,
//! the check: a hash of each object's
//! title bytes at each event, taken again where no write lock is open; a
//! difference is a write with no event.

use std::collections::BTreeMap;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
    fence,
};
use std::sync::{Arc, RwLock};

/// Every creation seen in the two heaps and the misses named by them.
#[cfg(feature = "diagnostics")]
pub(crate) mod seen;
/// The open-lock diagnostic of the two rings locked across the render frame.
#[cfg(feature = "diagnostics")]
pub(crate) mod rings;

/// `VICTORY_OBJECT_DIRECT=1` (opt-in, default off; upstream #5707): an
/// object's copy in CPU-mapped card memory (`D3D12_HEAP_TYPE_GPU_UPLOAD`),
/// written in place at first use and a write lock's close where safe
/// (`crate::shadow::objdirect`). Read once.
pub(crate) fn direct_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_OBJECT_DIRECT").is_ok_and(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true")
        })
    })
}

/// The heap an object of the class lies in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub(crate) enum Heap {
    WcHeap = 0,
    Coherent = 1,
}

/// Why a candidate (a creation that allocated its memory, or one on
/// borrowed memory in the two heaps) is not in the class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum Out {
    /// A GPU-write bind (0x80, 0x104, 0x108).
    GpuWrite = 0,
    /// Marked "the CPU reads this" (a readback ring).
    Readback = 1,
    /// Memory outside the two heaps, or partly outside.
    Elsewhere = 2,
    /// Borrowed memory another registered buffer or object holds (an
    /// alias: the bytes are that one's, its events say when they change).
    Over = 3,
    /// Borrowed memory the API made a resource for inside the creation
    /// (registered as a mirrored buffer, as before).
    Api = 4,
    /// A readback object (`crate::copyback::readbacks`): the readback mark
    /// and a GPU-write bind, the GPU's from its creation.
    ReadbackObject = 5,
}

const OUTS: usize = 6;

#[cfg(feature = "diagnostics")]
const OUT_WORDS: [&str; OUTS] = [
    "a GPU-write bind",
    "the readback mark",
    "memory partly outside the two heaps",
    "over memory another registered buffer holds",
    "an API resource made for it",
    "a readback object (the GPU's, copied back behind its writers)",
];

/// Why an object left the class.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Leave {
    /// A read lock on it (the CPU reads GPU output there).
    ReadLock = 1,
    /// A list declares shader writes to its copy.
    ShaderWrites = 2,
    /// A copy of the title's (buffer copy, read back) names it as the
    /// destination, or a bottom-of-pipe write lands in it.
    CopyDest = 3,
    /// A write of the layer's into its title memory (a copy-back of a
    /// mirrored copy over it, a title copy done in title memory).
    LayerWrite = 4,
}

const LEAVES: usize = 4;

#[cfg(feature = "diagnostics")]
const LEAVE_WORDS: [&str; LEAVES] = [
    "a read lock",
    "shader writes declared",
    "a copy's destination",
    "a write of the layer's",
];

/// A buffer object of the class (or one that left it).
pub(crate) struct Object {
    pub(crate) start: usize,
    pub(crate) len: usize,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    bind: u16,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    mem_flags: u16,
    heap: Heap,
    /// 0 while in the class, else the [`Leave`] it left by.
    left: AtomicU8,
    /// Write locks open on it now.
    open: AtomicU32,
    /// Lock openings, closes and uploads so far (the check's generation).
    #[cfg(feature = "diagnostics")]
    events: AtomicU64,
    /// Registered by the API's creation inside the title's call.
    by_api: bool,
    /// Its memory is the caller's (the creation's memory field), not
    /// allocated by the creation: its release is seen at `gbuf_release`,
    /// which names it, not at `gbuf_release_parts`.
    borrowed: bool,
    /// Its copy was made (its first use).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    used: AtomicBool,
    /// The title's frames above the creation.
    #[cfg(feature = "diagnostics")]
    chain: [u64; crate::writers::DEPTH],
    /// The check's hash of its title bytes and the events it was taken at;
    /// `None` inside when its bytes could not be read.
    #[cfg(feature = "diagnostics")]
    check: std::sync::Mutex<Option<(u64, Option<u64>)>>,
}

impl Object {
    /// A new object over `[start, start + len)` of `heap`, with the
    /// creator's bind and mem_flags; `by_api`: the API's creation inside
    /// the title's call registers it; `borrowed`: its memory is the
    /// caller's.
    pub(crate) fn new(
        start: usize,
        len: usize,
        bind: u16,
        mem_flags: u16,
        heap: Heap,
        by_api: bool,
        borrowed: bool,
    ) -> Arc<Object> {
        Arc::new(Object {
            start,
            len,
            bind,
            mem_flags,
            heap,
            left: AtomicU8::new(0),
            open: AtomicU32::new(0),
            #[cfg(feature = "diagnostics")]
            events: AtomicU64::new(0),
            by_api,
            borrowed,
            used: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            chain: crate::writers::title_chain(),
            #[cfg(feature = "diagnostics")]
            check: std::sync::Mutex::new(None),
        })
    }

    /// Whether it is in the class still.
    pub(crate) fn in_class(&self) -> bool {
        self.left.load(Relaxed) == 0
    }

    /// Whether a write lock on it is open now.
    pub(crate) fn lock_open(&self) -> bool {
        self.open.load(Relaxed) > 0
    }

    /// It leaves the class for `why` (the first reason only): counted, said
    /// once per reason and creation chain, and the staged views over it are
    /// made again at their next use (`crate::descriptor::stage`), whose
    /// lookup gives them its mirrored copy.
    pub(crate) fn leave(&self, why: Leave) {
        if self.left.compare_exchange(0, why as u8, Relaxed, Relaxed).is_err() {
            return;
        }
        add(LEFT + why as usize - 1, 1);
        crate::descriptor::stage::changed(self.start as u64, (self.start + self.len) as u64);
        #[cfg(feature = "diagnostics")]
        {
            static SAID: std::sync::Mutex<Vec<(u8, [u64; crate::writers::DEPTH])>> = std::sync::Mutex::new(Vec::new());
            let first = {
                let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                let key = (why as u8, self.chain);
                let first = !said.contains(&key);
                if first {
                    said.push(key);
                }
                first
            };
            if first {
                tracing::warn!(
                    address = format_args!("{:#x}", self.start),
                    size = self.len,
                    bind = format_args!("{:#x}", self.bind),
                    mem_flags = format_args!("{:#x}", self.mem_flags),
                    heap = ?self.heap,
                    used = self.used.load(Relaxed),
                    created_by = crate::writers::chain_text(&self.chain),
                    "buffer objects: an object left the class ({}), mirrored from now on (said once per reason and \
                     creation chain; counted)",
                    LEAVE_WORDS[why as usize - 1]
                );
            }
        }
    }

    /// Diagnostics: why it left the class, in words (`None`: in it).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn left_words(&self) -> Option<&'static str> {
        let why = self.left.load(Relaxed);
        (why != 0).then(|| LEAVE_WORDS[why as usize - 1])
    }

    /// Diagnostics: the title's frames above its creation.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn chain(&self) -> [u64; crate::writers::DEPTH] {
        self.chain
    }

    /// Its copy is made: the first use.
    pub(crate) fn first_use(&self) {
        self.used.store(true, Relaxed);
    }
}

#[derive(Clone, Copy, Debug)]
struct HeapBounds {
    count: usize,
    min: usize,
    max: usize,
}

impl HeapBounds {
    const EMPTY: Self = Self {
        count: 0,
        min: usize::MAX,
        max: 0,
    };
}

/// The objects by start (they do not overlap), paired with per-heap live
/// counts and `[min, max)` bounds maintained in O(1) amortized.
struct ObjectsTable {
    map: BTreeMap<usize, Arc<Object>>,
    heaps: [HeapBounds; 2],
}

impl ObjectsTable {
    const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            heaps: [HeapBounds::EMPTY; 2],
        }
    }

    fn note_removed(&mut self, removed: &[Arc<Object>]) {
        let mut removed_count = [0usize; 2];
        let mut min_removed_start = [None::<usize>; 2];
        let mut max_removed_start = [None::<usize>; 2];
        for gone in removed {
            let hi = gone.heap as usize;
            let h = self.heaps[hi];
            removed_count[hi] += 1;
            if gone.start == h.min {
                min_removed_start[hi] =
                    Some(min_removed_start[hi].map_or(gone.start, |m| m.min(gone.start)));
            }
            if gone.start.saturating_add(gone.len) == h.max {
                max_removed_start[hi] =
                    Some(max_removed_start[hi].map_or(gone.start, |m| m.max(gone.start)));
            }
        }
        for heap in [Heap::WcHeap, Heap::Coherent] {
            let hi = heap as usize;
            let n = removed_count[hi];
            if n == 0 {
                continue;
            }
            let h = &mut self.heaps[hi];
            h.count -= n;
            if h.count == 0 {
                *h = HeapBounds::EMPTY;
                continue;
            }
            if let Some(old_min) = min_removed_start[hi] {
                h.min = self
                    .map
                    .range(old_min..)
                    .find(|(_, o)| o.heap == heap)
                    .map_or(usize::MAX, |(_, o)| o.start);
            }
            if let Some(old_max_start) = max_removed_start[hi] {
                h.max = if h.max == usize::MAX {
                    self.map
                        .iter()
                        .rev()
                        .find(|(_, o)| o.heap == heap)
                        .map_or(0, |(_, o)| o.start.saturating_add(o.len))
                } else {
                    self.map
                        .range(..=old_max_start)
                        .rev()
                        .find(|(_, o)| o.heap == heap)
                        .map_or(0, |(_, o)| o.start.saturating_add(o.len))
                };
            }
        }
    }

    fn insert_replacing(
        &mut self,
        object: &Arc<Object>,
        begin: impl FnOnce(bool) -> (Option<u64>, u64),
    ) -> (Vec<Arc<Object>>, bool, Option<u64>, u64) {
        let end = object.start.saturating_add(object.len);
        // Gather overlaps (expected 0) BEFORE flipping seqlock counters odd.
        let mut over: smallvec::SmallVec<[usize; 2]> = smallvec::SmallVec::new();
        for o in meeting(&self.map, object.start, end) {
            if !Arc::ptr_eq(o, object) {
                over.push(o.start);
            }
        }
        let replacing_same_key = self
            .map
            .get(&object.start)
            .is_some_and(|prev| !Arc::ptr_eq(prev, object));
        let (inv, s) = begin(!over.is_empty() || replacing_same_key);
        let mut stale = Vec::new();
        if !over.is_empty() {
            stale.reserve(over.len());
            for key in over {
                if let Some(removed) = self.map.remove(&key) {
                    stale.push(removed);
                }
            }
            self.note_removed(&stale);
        }
        let prev = self.map.insert(object.start, object.clone());
        let changed = match prev {
            Some(prev) if Arc::ptr_eq(&prev, object) => !stale.is_empty(),
            Some(prev) => {
                self.note_removed(std::slice::from_ref(&prev));
                let h = &mut self.heaps[object.heap as usize];
                h.count += 1;
                h.min = h.min.min(object.start);
                h.max = h.max.max(end);
                true
            }
            None => {
                let h = &mut self.heaps[object.heap as usize];
                h.count += 1;
                h.min = h.min.min(object.start);
                h.max = h.max.max(end);
                true
            }
        };
        (stale, changed, inv, s)
    }

    fn insert_if_disjoint(&mut self, object: &Arc<Object>) -> bool {
        let end = object.start.saturating_add(object.len);
        if meeting(&self.map, object.start, end).next().is_some() {
            return false;
        }
        self.map.insert(object.start, object.clone());
        let h = &mut self.heaps[object.heap as usize];
        h.count += 1;
        h.min = h.min.min(object.start);
        h.max = h.max.max(end);
        true
    }

    fn remove_key(&mut self, start: usize, want_borrowed: bool) -> Option<Arc<Object>> {
        if self.map.get(&start).is_none_or(|o| o.borrowed != want_borrowed) {
            return None;
        }
        let gone = self.map.remove(&start)?;
        self.note_removed(std::slice::from_ref(&gone));
        Some(gone)
    }

    fn remove_meeting(
        &mut self,
        start: usize,
        end: usize,
        begin: impl FnOnce() -> (u64, u64),
    ) -> (Vec<Arc<Object>>, Option<(u64, u64)>) {
        let mut over: smallvec::SmallVec<[usize; 2]> = smallvec::SmallVec::new();
        for o in meeting(&self.map, start, end) {
            over.push(o.start);
        }
        if over.is_empty() {
            return (Vec::new(), None);
        }
        let seqs = begin();
        let mut stale = Vec::with_capacity(over.len());
        for key in over {
            if let Some(removed) = self.map.remove(&key) {
                stale.push(removed);
            }
        }
        self.note_removed(&stale);
        (stale, Some(seqs))
    }
}

/// Seqlock invalidation epoch for positive TLS hit entries: only bumped on
/// removals or replacements (never on disjoint insertions), so unrelated
/// object churn does not invalidate live TLS entries.
#[repr(align(64))]
struct InvalSeq(AtomicU64);

impl InvalSeq {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    #[inline]
    fn begin(&self) -> u64 {
        let s = self.0.load(Relaxed);
        debug_assert_eq!(s & 1, 0);
        self.0.store(s.wrapping_add(1), Relaxed);
        fence(Release);
        s
    }

    #[inline]
    fn end(&self, s: u64) {
        self.0.store(s.wrapping_add(2), Release);
    }

    #[inline]
    fn even(&self) -> Option<u64> {
        let s = self.0.load(Acquire);
        (s & 1 == 0).then_some(s)
    }
}

/// Cache-line-aligned seqlock summary of per-heap live bounds in [`ObjectsTable`].
#[repr(align(64))]
struct ObjectsFast {
    seq: AtomicU64,
    wc_count: AtomicUsize,
    wc_min: AtomicUsize,
    wc_max: AtomicUsize,
    coh_count: AtomicUsize,
    coh_min: AtomicUsize,
    coh_max: AtomicUsize,
}

impl ObjectsFast {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            wc_count: AtomicUsize::new(0),
            wc_min: AtomicUsize::new(usize::MAX),
            wc_max: AtomicUsize::new(0),
            coh_count: AtomicUsize::new(0),
            coh_min: AtomicUsize::new(usize::MAX),
            coh_max: AtomicUsize::new(0),
        }
    }

    /// Marks a write in progress (odd `seq` + `fence(Release)`) *before* any
    /// `ObjectsTable` mutation so lock-free readers cannot observe stale
    /// pre-mutation bounds. Caller holds `table.write()`.
    fn begin_publish(&self) -> u64 {
        let s = self.seq.load(Relaxed);
        debug_assert_eq!(s & 1, 0);
        self.seq.store(s.wrapping_add(1), Relaxed);
        fence(Release);
        s
    }

    fn end_publish(&self, s: u64, table: &ObjectsTable) {
        let [wc, coh] = table.heaps;
        self.wc_count.store(wc.count, Relaxed);
        self.wc_min.store(wc.min, Relaxed);
        self.wc_max.store(wc.max, Relaxed);
        self.coh_count.store(coh.count, Relaxed);
        self.coh_min.store(coh.min, Relaxed);
        self.coh_max.store(coh.max, Relaxed);
        self.seq.store(s.wrapping_add(2), Release);
    }

    #[inline]
    fn snapshot(&self) -> Option<[HeapBounds; 2]> {
        let s1 = self.seq.load(Acquire);
        if s1 & 1 != 0 {
            return None;
        }
        let wc = HeapBounds {
            count: self.wc_count.load(Relaxed),
            min: self.wc_min.load(Relaxed),
            max: self.wc_max.load(Relaxed),
        };
        let coh = HeapBounds {
            count: self.coh_count.load(Relaxed),
            min: self.coh_min.load(Relaxed),
            max: self.coh_max.load(Relaxed),
        };
        fence(Acquire);
        (self.seq.load(Acquire) == s1).then_some([wc, coh])
    }
}

const HIT_SLOTS: usize = 8;

struct HitEntry {
    seq: u64,
    start: usize,
    end: usize,
    obj: Option<Arc<Object>>,
}

impl HitEntry {
    const EMPTY: Self = Self { seq: 1, start: 0, end: 0, obj: None };
}

thread_local! {
    /// Small move-to-front per-thread hit cache validated by `OBJECTS.inval`
    /// and deduplicated by `obj.start` (avoids 64 KiB alignment slot aliasing
    /// and multi-page ring duplication while keeping hot lookups lock-free).
    static LAST_HITS: std::cell::RefCell<[HitEntry; HIT_SLOTS]> =
        const { std::cell::RefCell::new([HitEntry::EMPTY; HIT_SLOTS]) };
}

struct ObjectIndex {
    table: RwLock<ObjectsTable>,
    fast: ObjectsFast,
    inval: InvalSeq,
}

impl ObjectIndex {
    const fn new() -> Self {
        Self {
            table: RwLock::new(ObjectsTable::new()),
            fast: ObjectsFast::new(),
            inval: InvalSeq::new(),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, ObjectsTable> {
        self.table.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, ObjectsTable> {
        self.table.write().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn is_global(&self) -> bool {
        std::ptr::eq(self, &OBJECTS)
    }

    #[inline]
    fn store_hit(&self, inval_seq: u64, obj: &Arc<Object>) {
        if !self.is_global() || inval_seq & 1 != 0 {
            return;
        }
        let start = obj.start;
        let end = start.saturating_add(obj.len);
        let _ = LAST_HITS.try_with(|c| {
            let mut entries = c.borrow_mut();
            if let Some(pos) = entries.iter().position(|e| e.start == start && e.obj.is_some()) {
                entries[pos] = HitEntry { seq: inval_seq, start, end, obj: Some(obj.clone()) };
                if pos != 0 {
                    entries[..=pos].rotate_right(1);
                }
                return;
            }
            entries.rotate_right(1);
            entries[0] = HitEntry { seq: inval_seq, start, end, obj: Some(obj.clone()) };
        });
    }

    #[inline]
    fn may_hold_key(&self, start: usize) -> bool {
        let Some([wc, coh]) = self.fast.snapshot() else {
            return true;
        };
        (wc.count > 0 && wc.min <= start && start <= wc.max)
            || (coh.count > 0 && coh.min <= start && start <= coh.max)
    }

    #[inline]
    fn may_hold_addr(&self, address: usize) -> bool {
        let Some([wc, coh]) = self.fast.snapshot() else {
            return true;
        };
        (wc.count > 0 && wc.min <= address && address < wc.max)
            || (coh.count > 0 && coh.min <= address && address < coh.max)
    }

    #[inline]
    fn may_contain(&self, at: usize, end: usize) -> bool {
        let Some([wc, coh]) = self.fast.snapshot() else {
            return true;
        };
        (wc.count > 0 && wc.min <= at && at < wc.max && end <= wc.max)
            || (coh.count > 0 && coh.min <= at && at < coh.max && end <= coh.max)
    }

    #[inline]
    fn may_meet(&self, at: usize, end: usize) -> bool {
        let Some([wc, coh]) = self.fast.snapshot() else {
            return true;
        };
        (wc.count > 0 && wc.min < end && at < wc.max)
            || (coh.count > 0 && coh.min < end && at < coh.max)
    }

    fn insert_replacing(&self, object: &Arc<Object>) -> Vec<Arc<Object>> {
        let mut table = self.write();
        let (stale, _changed, inv, s) = table.insert_replacing(object, |needs_inval| {
            let inv = needs_inval.then(|| self.inval.begin());
            let s = self.fast.begin_publish();
            (inv, s)
        });
        self.fast.end_publish(s, &table);
        if let Some(inv) = inv {
            self.inval.end(inv);
        }
        stale
    }

    fn insert_borrowed(&self, object: &Arc<Object>) -> bool {
        let mut table = self.write();
        let end = object.start.saturating_add(object.len);
        if meeting(&table.map, object.start, end).next().is_some() {
            return false;
        }
        let s = self.fast.begin_publish();
        let inserted = table.insert_if_disjoint(object);
        debug_assert!(inserted);
        self.fast.end_publish(s, &table);
        true
    }

    fn allocated_over(&self, start: usize, len: usize) -> Vec<Arc<Object>> {
        if len == 0 {
            return Vec::new();
        }
        let end = start.saturating_add(len);
        if !self.may_meet(start, end) {
            return Vec::new();
        }
        if meeting(&self.read().map, start, end).next().is_none() {
            return Vec::new();
        }
        let mut table = self.write();
        let (stale, seqs) = table.remove_meeting(start, end, || {
            (self.inval.begin(), self.fast.begin_publish())
        });
        if let Some((inv, s)) = seqs {
            self.fast.end_publish(s, &table);
            self.inval.end(inv);
        }
        stale
    }

    fn remove_key(&self, start: usize, want_borrowed: bool) -> Option<Arc<Object>> {
        if !self.may_hold_key(start) {
            return None;
        }
        if !self.read().map.get(&start).is_some_and(|o| o.borrowed == want_borrowed) {
            return None;
        }
        let mut table = self.write();
        if !table.map.get(&start).is_some_and(|o| o.borrowed == want_borrowed) {
            return None;
        }
        let inv = self.inval.begin();
        let s = self.fast.begin_publish();
        let gone = table.remove_key(start, want_borrowed);
        self.fast.end_publish(s, &table);
        self.inval.end(inv);
        gone
    }

    #[inline]
    fn meets(&self, start: usize, len: usize) -> bool {
        let end = start.saturating_add(len.max(1));
        self.may_meet(start, end) && meeting(&self.read().map, start, end).next().is_some()
    }

    #[inline]
    fn at(&self, start: usize) -> Option<Arc<Object>> {
        if self.is_global()
            && let Some(s) = self.inval.even()
            && let Some(hit) = LAST_HITS
                .try_with(|c| {
                    let mut entries = c.borrow_mut();
                    for i in 0..HIT_SLOTS {
                        let e = &entries[i];
                        if e.seq == s && e.start == start && e.obj.is_some() {
                            let found = e.obj.clone();
                            if i != 0 {
                                entries[..=i].rotate_right(1);
                            }
                            return found;
                        }
                    }
                    None
                })
                .ok()
                .flatten()
        {
            return Some(hit);
        }
        if !self.may_hold_key(start) {
            return None;
        }
        let (found, inval_now) = {
            let table = self.read();
            let inval_now = self.inval.0.load(Relaxed);
            (table.map.get(&start).cloned(), inval_now)
        };
        if let Some(ref o) = found {
            self.store_hit(inval_now, o);
        }
        found
    }

    #[inline]
    fn holding(&self, address: usize) -> Option<Arc<Object>> {
        if self.is_global()
            && let Some(s) = self.inval.even()
            && let Some(hit) = LAST_HITS
                .try_with(|c| {
                    let mut entries = c.borrow_mut();
                    for i in 0..HIT_SLOTS {
                        let e = &entries[i];
                        if e.seq == s && e.start <= address && address < e.end && e.obj.is_some() {
                            let found = e.obj.clone();
                            if i != 0 {
                                entries[..=i].rotate_right(1);
                            }
                            return found;
                        }
                    }
                    None
                })
                .ok()
                .flatten()
        {
            return Some(hit);
        }
        if !self.may_hold_addr(address) {
            return None;
        }
        let (found, inval_now) = {
            let table = self.read();
            let inval_now = self.inval.0.load(Relaxed);
            let found = table
                .map
                .range(..=address)
                .next_back()
                .map(|(_, o)| o)
                .filter(|o| address < o.start.saturating_add(o.len))
                .cloned();
            (found, inval_now)
        };
        if let Some(ref o) = found {
            self.store_hit(inval_now, o);
        }
        found
    }

    #[inline]
    fn in_one(&self, at: usize, len: usize) -> bool {
        let end = at.saturating_add(len.max(1));
        if self.is_global()
            && let Some(s) = self.inval.even()
            && let Some(hit) = LAST_HITS
                .try_with(|c| {
                    let mut entries = c.borrow_mut();
                    for i in 0..HIT_SLOTS {
                        let e = &entries[i];
                        if e.seq == s && e.start <= at && at < e.end {
                            let ok = e.obj.as_ref().is_some_and(|o| o.in_class()) && end <= e.end;
                            if i != 0 {
                                entries[..=i].rotate_right(1);
                            }
                            return Some(ok);
                        }
                    }
                    None
                })
                .ok()
                .flatten()
        {
            return hit;
        }
        if !self.may_contain(at, end) {
            return false;
        }
        let (found, inval_now) = {
            let table = self.read();
            let inval_now = self.inval.0.load(Relaxed);
            let found = table
                .map
                .range(..=at)
                .next_back()
                .map(|(_, o)| o)
                .filter(|o| at < o.start.saturating_add(o.len))
                .cloned();
            (found, inval_now)
        };
        let Some(o) = found else {
            return false;
        };
        let obj_end = o.start.saturating_add(o.len);
        let ok = o.in_class() && end <= obj_end;
        self.store_hit(inval_now, &o);
        ok
    }

    fn leave_over(&self, at: usize, len: usize, why: Leave) {
        if len == 0 {
            return;
        }
        let end = at.saturating_add(len);
        if !self.may_meet(at, end) {
            return;
        }
        let mut first: Option<Arc<Object>> = None;
        let mut rest: Vec<Arc<Object>> = Vec::new();
        {
            let table = self.read();
            for o in meeting(&table.map, at, end).filter(|o| o.in_class()) {
                if first.is_none() {
                    first = Some(o.clone());
                } else {
                    rest.push(o.clone());
                }
            }
        }
        if let Some(o) = first {
            o.leave(why);
            for o in rest {
                o.leave(why);
            }
        }
    }
}

#[repr(align(64))]
struct HotBool(AtomicBool);

#[repr(align(64))]
struct HotU64(AtomicU64);

/// The objects by start; they do not overlap.
static OBJECTS: ObjectIndex = ObjectIndex::new();
/// Whether any object was registered (asked first by the hot paths).
static ANY: HotBool = HotBool(AtomicBool::new(false));

#[cfg(feature = "diagnostics")]
fn objects() -> std::sync::RwLockReadGuard<'static, ObjectsTable> {
    OBJECTS.read()
}

/// Whether any object was registered.
#[inline]
pub(crate) fn any() -> bool {
    ANY.0.load(Relaxed)
}

/// Another title buffer is registered over `[start, start + len)`, which
/// an object of the class's entry covers: two entries answer for its bytes
/// (counted, must be 0; said once).
pub(crate) fn registered_over(start: usize, len: usize) {
    #[cfg(feature = "diagnostics")]
    let first = EVER[OVERLAID].fetch_add(1, Relaxed) == 0;
    #[cfg(not(feature = "diagnostics"))]
    let first = {
        static WARNED: AtomicBool = AtomicBool::new(false);
        !WARNED.swap(true, Relaxed)
    };
    if first {
        tracing::warn!(
            start = format_args!("{start:#x}"),
            len,
            "buffer objects: another buffer was registered over an object of the class, whose copy is not its own \
             (said once; counted)"
        );
    }
}

/// The objects of `map` sharing a byte with `[at, end)`.
fn meeting(map: &BTreeMap<usize, Arc<Object>>, at: usize, end: usize) -> impl Iterator<Item = &Arc<Object>> {
    map.range(..end).rev().take_while(move |(_, o)| o.start + o.len > at).map(|(_, o)| o)
}

/// The class's rule for a creation that allocated `[start, start + len)`
/// with these bind flags and mem_flags: the heap it lies in, or why it is
/// left out.
pub(crate) fn decide(bind: u16, mem_flags: u16, start: usize, len: usize) -> Result<Heap, Out> {
    if bind & 0x80 != 0 || bind == 0x104 || bind == 0x108 {
        return Err(Out::GpuWrite);
    }
    if (mem_flags >> 3) & 2 != 0 {
        return Err(Out::Readback);
    }
    if crate::regions::in_wc_heap(start, len) {
        Ok(Heap::WcHeap)
    } else if crate::regions::in_coherent(start, len) {
        Ok(Heap::Coherent)
    } else {
        Err(Out::Elsewhere)
    }
}

/// A candidate of the class was left out for `why` (counted).
pub(crate) fn left_out(why: Out) {
    add(OUT + why as usize, 1);
}

/// The title's creation of `object` returned true: it is in the registry
/// from now on, in place of any other object over its bytes (one whose
/// release was not seen: counted, must be 0), which are returned for the
/// caller to let their entries go. The check takes its first hash.
pub(crate) fn created(object: &Arc<Object>) -> Vec<Arc<Object>> {
    let stale = OBJECTS.insert_replacing(object);
    ANY.0.store(true, Release);
    add(CREATED + object.heap as usize, 1);
    add(CREATED_BYTES + object.heap as usize, object.len as u64);
    add(if object.by_api { BY_API } else { AT_RETURN }, 1);
    add(STALE, stale.len() as u64);
    // (An object used inside its creation keeps the hash of what went up.)
    #[cfg(feature = "diagnostics")]
    if !object.used.load(Relaxed) {
        check::now(object);
    }
    stale
}

/// Another creation that allocated `[start, start + len)` and is not of the
/// class: objects still registered over it (releases not seen) are taken
/// out (counted with [`created`]'s) and returned.
pub(crate) fn allocated_over(start: usize, len: usize) -> Vec<Arc<Object>> {
    if !ANY.0.load(Relaxed) || len == 0 {
        return Vec::new();
    }
    let stale = OBJECTS.allocated_over(start, len);
    if !stale.is_empty() {
        add(STALE, stale.len() as u64);
    }
    stale
}

/// Whether a registered object, in the class or not, shares a byte with
/// `[start, start + len)`.
pub(crate) fn meets(start: usize, len: usize) -> bool {
    ANY.0.load(Relaxed) && OBJECTS.meets(start, len)
}

/// The title's creation of `object` on borrowed memory returned true: it is
/// in the registry from now on, unless another object holds a byte of its
/// memory (false: nothing is let go, the memory has a live owner). The
/// check takes its first hash.
pub(crate) fn created_borrowed(object: &Arc<Object>) -> bool {
    if !OBJECTS.insert_borrowed(object) {
        return false;
    }
    ANY.0.store(true, Release);
    add(BORROWED_IN + object.heap as usize, 1);
    add(BORROWED_IN_BYTES + object.heap as usize, object.len as u64);
    #[cfg(feature = "diagnostics")]
    check::now(object);
    true
}

/// A creation on borrowed memory in the two heaps was left out for `why`
/// (counted).
pub(crate) fn borrowed_out(why: Out) {
    add(BORROWED_OUT + why as usize, 1);
}

/// The release of the object at `start` (`gbuf_release_parts`, memory the
/// buffer owned): out of the registry (returned). An object on borrowed
/// memory there stays (its own release is [`released_borrowed`]).
pub(crate) fn released(start: usize) -> Option<Arc<Object>> {
    if !ANY.0.load(Relaxed) {
        return None;
    }
    let gone = OBJECTS.remove_key(start, false)?;
    add(RELEASED, 1);
    Some(gone)
}

/// The release of a buffer on borrowed memory at `start` (`gbuf_release`):
/// the object on borrowed memory there, if any, out of the registry
/// (returned).
pub(crate) fn released_borrowed(start: usize) -> Option<Arc<Object>> {
    if !ANY.0.load(Relaxed) {
        return None;
    }
    let gone = OBJECTS.remove_key(start, true)?;
    add(BORROWED_RELEASED, 1);
    Some(gone)
}

/// The object at `start`, in the class or not.
pub(crate) fn at(start: usize) -> Option<Arc<Object>> {
    if !ANY.0.load(Relaxed) {
        return None;
    }
    OBJECTS.at(start)
}

/// The object holding `address`, in the class or not.
pub(crate) fn holding(address: usize) -> Option<Arc<Object>> {
    if !ANY.0.load(Relaxed) {
        return None;
    }
    OBJECTS.holding(address)
}

/// Whether all of `[at, at + len)` lies in one object of the class.
#[inline]
pub(crate) fn in_one(at: usize, len: usize) -> bool {
    ANY.0.load(Relaxed) && OBJECTS.in_one(at, len)
}

/// The objects of the class sharing a byte with `[at, at + len)` leave it
/// for `why`.
pub(crate) fn leave_over(at: usize, len: usize, why: Leave) {
    if !ANY.0.load(Relaxed) || len == 0 {
        return;
    }
    OBJECTS.leave_over(at, len, why);
}

/// The layer is about to write title memory `[at, at + len)` (a copy-back,
/// a title copy carried out in title memory): the objects of the class
/// there leave it.
#[inline]
pub(crate) fn layer_writes(at: usize, len: usize) {
    if ANY.0.load(Relaxed) {
        leave_over(at, len, Leave::LayerWrite);
    }
}

/// A list of the title's names `[at, at + len)` as a copy's destination,
/// or a bottom-of-pipe write lands there: the objects of the class there
/// leave it before the copy is recorded, so the copy finds their mirrored
/// copies.
#[inline]
pub(crate) fn destination(at: usize, len: usize) {
    if ANY.0.load(Relaxed) {
        leave_over(at, len, Leave::CopyDest);
    }
}

/// Write locks opened on objects so far, counted after the object's own
/// count ([`opened`]). Isolated on its own cache line from `EVER`.
static OPENED: HotU64 = HotU64(AtomicU64::new(0));

/// A write lock (any mode but read) was opened on `object` (`tex_lock`
/// returned true).
pub(crate) fn lock_opened(object: &Object) {
    object.open.fetch_add(1, Relaxed);
    OPENED.0.fetch_add(1, std::sync::atomic::Ordering::Release);
    #[cfg(feature = "diagnostics")]
    object.events.fetch_add(1, Relaxed);
    add(LOCKS, 1);
}

/// Write locks opened on objects so far. Read before an object's
/// [`Object::lock_open`]: that shows every lock this count includes. While
/// it stands, no lock on any object opened, so one open now was open since
/// the count was read: a list's ask of an object's copy since then saw it
/// open and noted the use (`crate::host::HostList::note_open_use`). This
/// is how a table's entry of an object's copy is asked once per list and
/// again only after a lock opens (`crate::draw`'s `Seen`).
pub(crate) fn opened() -> u64 {
    OPENED.0.load(std::sync::atomic::Ordering::Acquire)
}

/// A write lock on `object` closes (`tex_unlock` at entry): whether one
/// was seen open.
pub(crate) fn lock_closing(object: &Object) -> bool {
    let seen = object.open.fetch_update(Relaxed, Relaxed, |n| n.checked_sub(1)).is_ok();
    #[cfg(feature = "diagnostics")]
    object.events.fetch_add(1, Relaxed);
    if !seen {
        add(CLOSES_UNSEEN, 1);
    }
    seen
}

/// What a close of a write lock did with the object's bytes.
#[derive(Clone, Copy)]
pub(crate) enum Closed {
    /// They went up to its copy.
    Sent,
    /// No copy yet: its first use reads title memory.
    BeforeUse,
}

/// A close of a write lock on `object` was handled.
pub(crate) fn closed(object: &Object, how: Closed) {
    match how {
        Closed::Sent => {}
        Closed::BeforeUse => {
            add(CLOSES_BEFORE_USE, 1);
            #[cfg(feature = "diagnostics")]
            check::now(object);
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = object;
}

/// Why an object's bytes went up.
#[derive(Clone, Copy)]
pub(crate) enum Sent {
    /// Its first use.
    First,
    /// A write lock closed.
    Close,
}

/// `object`'s bytes, `bytes` (read from title memory now), go up to its
/// copy for `why` (counted; the check takes their hash).
pub(crate) fn sent(object: &Object, why: Sent, bytes: &[u8]) {
    let (n, b) = match why {
        Sent::First => (FIRST_USES, FIRST_BYTES),
        Sent::Close => (CLOSES, CLOSE_BYTES),
    };
    add(n, 1);
    add(b, bytes.len() as u64);
    #[cfg(feature = "diagnostics")]
    check::sent(object, bytes);
    #[cfg(not(feature = "diagnostics"))]
    let _ = object;
}

/// A list of a program that stores by address declared every copy in the
/// by-address directory written, and one is an object's (`crate::memory`):
/// not acted on, counted.
pub(crate) fn directory_declared() {
    add(DIRECTORY, 1);
}

/// An upload of `object` at a submission is an event of its bytes (the
/// check's generation moves with it).
pub(crate) fn lock_event(object: &Object) {
    #[cfg(feature = "diagnostics")]
    object.events.fetch_add(1, Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = object;
}

/// An object's bytes went up at the submission of a list that used it
/// under an open write lock (counted).
pub(crate) fn sent_at_submission(bytes: u64) {
    add(AT_SUBMIT, 1);
    add(AT_SUBMIT_BYTES, bytes);
}

/// An upload of an object's bytes found no upload memory (counted).
pub(crate) fn no_upload() {
    add(NO_UPLOAD, 1);
}

/// An upload arena was made (`crate::shadow`'s upload memory), or an
/// upload over an arena's piece got a buffer of its own (counted).
pub(crate) fn upload_memory(arena: bool, bytes: u64) {
    if arena {
        add(ARENAS, 1);
        add(ARENA_BYTES, bytes);
    } else {
        add(OWN_UPLOADS, 1);
        add(OWN_UPLOAD_BYTES, bytes);
    }
}

// ----- Counts -----

#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CREATED: usize = 0;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CREATED_BYTES: usize = CREATED + 2;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const BY_API: usize = CREATED_BYTES + 2;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const AT_RETURN: usize = BY_API + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const OUT: usize = AT_RETURN + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const RELEASED: usize = OUT + OUTS;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const STALE: usize = RELEASED + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const FIRST_USES: usize = STALE + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const FIRST_BYTES: usize = FIRST_USES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CLOSES: usize = FIRST_BYTES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CLOSE_BYTES: usize = CLOSES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CLOSES_BEFORE_USE: usize = CLOSE_BYTES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CLOSES_UNSEEN: usize = CLOSES_BEFORE_USE + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const LOCKS: usize = CLOSES_UNSEEN + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const LEFT: usize = LOCKS + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const USES_OPEN: usize = LEFT + LEAVES;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const SUBMITTED_OPEN: usize = USES_OPEN + 1;
/// By [`Miss`] ([`MISSES`]).
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const MISS: usize = SUBMITTED_OPEN + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const NO_UPLOAD: usize = MISS + MISSES;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const ARENAS: usize = NO_UPLOAD + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const ARENA_BYTES: usize = ARENAS + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const OWN_UPLOADS: usize = ARENA_BYTES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const OWN_UPLOAD_BYTES: usize = OWN_UPLOADS + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CHECKS: usize = OWN_UPLOAD_BYTES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CHECK_BYTES: usize = CHECKS + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const CHANGED: usize = CHECK_BYTES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const UNREADABLE: usize = CHANGED + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const OVERLAID: usize = UNREADABLE + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const DIRECTORY: usize = OVERLAID + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const AT_SUBMIT: usize = DIRECTORY + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const AT_SUBMIT_BYTES: usize = AT_SUBMIT + 1;
/// Creations on borrowed memory in the two heaps: in the class by heap
/// (count, bytes), left out by [`Out`], objects of them released.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const BORROWED_IN: usize = AT_SUBMIT_BYTES + 1;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const BORROWED_IN_BYTES: usize = BORROWED_IN + 2;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const BORROWED_OUT: usize = BORROWED_IN_BYTES + 2;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const BORROWED_RELEASED: usize = BORROWED_OUT + OUTS;
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const N: usize = BORROWED_RELEASED + 1;

/// Since the start (diagnostics builds only; avoids cross-core atomic counter
/// bouncing on every lock/unlock/upload event in release builds).
#[cfg(feature = "diagnostics")]
static EVER: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

#[inline]
fn add(what: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    EVER[what].fetch_add(n, Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (what, n);
}

// ----- The miss count -----

/// What an address the miss count found is.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Miss {
    /// Begun inside a registered buffer and ending beyond it.
    Crossing = 0,
    /// Nothing known.
    Unknown = 1,
}

const MISSES: usize = 2;

#[cfg(feature = "diagnostics")]
const MISS_WORDS: [&str; MISSES] = ["begun inside a registered buffer and ending beyond it", "nothing known"];

/// The misses since the start by who asked and what the address was.
#[cfg(feature = "diagnostics")]
static MISSED: std::sync::Mutex<Vec<(&'static std::panic::Location<'static>, [u64; MISSES])>> =
    std::sync::Mutex::new(Vec::new());

/// Whether `[address, address + len)` is an ask the miss count takes: the
/// address in one of the two heaps.
#[cfg(feature = "diagnostics")]
pub(crate) fn counts_miss(address: usize) -> bool {
    crate::regions::in_wc_heap(address, 0) || crate::regions::in_coherent(address, 0)
}

/// An ask for `[address, address + len)` made at `who` found no registered
/// object; `what` the address is. Counted; the first of each pair said
/// with its address.
#[cfg(feature = "diagnostics")]
pub(crate) fn missed(address: usize, len: usize, who: &'static std::panic::Location<'static>, what: Miss) {
    add(MISS + what as usize, 1);
    seen::missed(address, address.saturating_add(len.max(1)));
    let first = {
        let mut by = MISSED.lock().unwrap_or_else(|e| e.into_inner());
        match by.iter_mut().find(|e| std::ptr::eq(e.0, who)) {
            Some(e) => {
                e.1[what as usize] += 1;
                e.1[what as usize] == 1
            }
            None => {
                let mut n = [0; MISSES];
                n[what as usize] = 1;
                by.push((who, n));
                true
            }
        }
    };
    if first {
        tracing::debug!(
            address = format_args!("{address:#x}"),
            len,
            asked_at = %who,
            reservation = crate::regions::describe(crate::regions::base_of(address)),
            "buffer objects: an ask in the two heaps found no registered object ({}; said once per asker and kind; \
             counted)",
            MISS_WORDS[what as usize]
        );
    }
}

// ----- The open-lock count -----

/// The objects used under an open lock, by start: (bytes, bind, lists that
/// used it recorded while a write lock on it was open, of them submitted
/// with it still open, its creation chain).
#[cfg(feature = "diagnostics")]
static OPEN_USES: std::sync::Mutex<BTreeMap<usize, (usize, u16, u64, u64, [u64; crate::writers::DEPTH])>> =
    std::sync::Mutex::new(BTreeMap::new());

/// A list used `object` while a write lock on it was open (once per list
/// and object: `crate::host::HostList::note_open_use`).
#[cfg(feature = "diagnostics")]
pub(crate) fn used_open(object: &Object) {
    add(USES_OPEN, 1);
    let mut map = OPEN_USES.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.entry(object.start).or_insert((object.len, object.bind, 0, 0, object.chain));
    e.2 += 1;
}

/// A list that used `objects` under open locks is being submitted: those
/// whose lock is open still are counted (must be 0).
#[cfg(feature = "diagnostics")]
pub(crate) fn submitting(objects: Vec<Arc<Object>>) {
    for o in objects.iter().filter(|o| o.lock_open() && o.in_class()) {
        add(SUBMITTED_OPEN, 1);
        let first = {
            let mut map = OPEN_USES.lock().unwrap_or_else(|e| e.into_inner());
            let e = map.entry(o.start).or_insert((o.len, o.bind, 0, 0, o.chain));
            e.3 += 1;
            e.3 == 1
        };
        if first {
            tracing::debug!(
                address = format_args!("{:#x}", o.start),
                size = o.len,
                bind = format_args!("{:#x}", o.bind),
                created_by = crate::writers::chain_text(&o.chain),
                "buffer objects: a list that uses an object was submitted while a write lock on it was open (said once \
                 per object; counted)"
            );
        }
    }
}

// ----- The check -----

/// Diagnostics builds: whether each object's title bytes change only at its events: each is hashed at its
/// creation, its uploads and the closes before its first use, and up to 16 MiB a frame hashed again where no
/// write lock is open; a difference is a write with no event.
#[cfg(feature = "diagnostics")]
pub(crate) mod check {
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::{Arc, Mutex};

    use super::{CHANGED, CHECK_BYTES, CHECKS, Object, UNREADABLE, add, objects};

    /// Title bytes hashed again per frame, at most.
    const PER_FRAME: usize = 16 << 20;


    pub(crate) fn hash(bytes: &[u8]) -> u64 {
        let h = blake3::hash(bytes);
        let mut first = [0u8; 8];
        first.copy_from_slice(&h.as_bytes()[..8]);
        u64::from_le_bytes(first)
    }

    /// The hash of `object`'s title bytes now; `None` if a page of them
    /// cannot be read.
    fn read(object: &Object) -> Option<u64> {
        thread_local! {
            static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        SCRATCH.with(|s| {
            let mut s = s.borrow_mut();
            s.clear();
            s.resize(object.len, 0);
            crate::finals::reading(crate::finals::Reader::Check);
            if !crate::host::read_title(object.start as *const u8, &mut s) {
                return None;
            }
            add(CHECK_BYTES, object.len as u64);
            Some(hash(&s))
        })
    }

    /// `object`'s title bytes are as its last event left them: hashed now.
    pub(crate) fn now(object: &Object) {
        let events = object.events.load(Relaxed);
        let sum = read(object);
        if sum.is_none() {
            add(UNREADABLE, 1);
        }
        *object.check.lock().unwrap_or_else(|e| e.into_inner()) = Some((events, sum));
    }

    /// `bytes`, read from `object`'s title memory just now, went up.
    pub(crate) fn sent(object: &Object, bytes: &[u8]) {
        let events = object.events.load(Relaxed);
        *object.check.lock().unwrap_or_else(|e| e.into_inner()) = Some((events, Some(hash(bytes))));
    }

    /// Where the sweep goes on from, and the frame it last ran in.
    static CURSOR: Mutex<(usize, u64)> = Mutex::new((0, u64::MAX));

    /// Once a frame (called at each submission): up to [`PER_FRAME`] bytes
    /// of objects with no write lock open hashed again, in address order
    /// from where the last sweep stopped, and held against the hash of
    /// their last event. A lock opened or an event made while hashing
    /// leaves the object unjudged.
    pub(crate) fn sweep() {
        let frame = crate::frame::current();
        let from = {
            let mut c = CURSOR.lock().unwrap_or_else(|e| e.into_inner());
            if c.1 == frame {
                return;
            }
            c.1 = frame;
            c.0
        };
        // The ring members the GPU owns in the write-combined heap, by the
        // same rule.
        crate::wcheap::check::sweep();
        let mut todo: Vec<Arc<Object>> = Vec::new();
        let mut bytes = 0usize;
        let mut next = 0usize;
        {
            let table = objects();
            let map = &table.map;
            for (&start, o) in map.range(from..).chain(map.range(..from)) {
                if bytes >= PER_FRAME {
                    next = start;
                    break;
                }
                if !o.in_class() || o.lock_open() {
                    continue;
                }
                bytes += o.len;
                todo.push(o.clone());
            }
        }
        CURSOR.lock().unwrap_or_else(|e| e.into_inner()).0 = next;
        for o in todo {
            let before = o.events.load(Relaxed);
            let Some((at, Some(kept))) = *o.check.lock().unwrap_or_else(|e| e.into_inner()) else {
                continue;
            };
            if at != before || o.lock_open() {
                continue;
            }
            let now = read(&o);
            add(CHECKS, 1);
            // The lock state read again after hashing.
            if o.events.load(Relaxed) != before || o.lock_open() || !o.in_class() {
                continue;
            }
            match now {
                Some(now) if now != kept => changed(&o),
                _ => {}
            }
        }
    }

    /// `object`'s title bytes changed with no event: counted, said once
    /// per creation chain.
    fn changed(object: &Object) {
        add(CHANGED, 1);
        static SAID: Mutex<Vec<[u64; crate::writers::DEPTH]>> = Mutex::new(Vec::new());
        let first = {
            let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
            let first = !said.contains(&object.chain);
            if first {
                said.push(object.chain);
            }
            first
        };
        // Taken again: what it holds now is the next judge.
        now(object);
        if first {
            tracing::warn!(
                address = format_args!("{:#x}", object.start),
                size = object.len,
                bind = format_args!("{:#x}", object.bind),
                mem_flags = format_args!("{:#x}", object.mem_flags),
                heap = ?object.heap,
                created_by = crate::writers::chain_text(&object.chain),
                "buffer objects: an object's title bytes changed with no event of the title's (a write with no lock; \
                 said once per creation chain; counted)"
            );
        }
    }
}

// ----- The report -----

/// The frame lines (diagnostics; `crate::wcheap::report`).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    use std::sync::Mutex;
    static LAST: Mutex<[u64; N]> = Mutex::new([0; N]);
    let ever: [u64; N] = std::array::from_fn(|i| EVER[i].load(Relaxed));
    let d: [u64; N] = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let d = std::array::from_fn(|i| ever[i] - last[i]);
        *last = ever;
        d
    };
    let per = |i: usize| d[i] as f64 / frames;
    let mb = |i: usize| d[i] as f64 / 1e6 / frames;
    let (alive, alive_bytes, left, left_bytes, used) = {
        let table = objects();
        let map = &table.map;
        let mut v = (0u64, 0u64, 0u64, 0u64, 0u64);
        for o in map.values() {
            if o.in_class() {
                v.0 += 1;
                v.1 += o.len as u64;
                v.4 += u64::from(o.used.load(Relaxed));
            } else {
                v.2 += 1;
                v.3 += o.len as u64;
            }
        }
        v
    };
    let [copies, copy_bytes] = crate::shadow::uploaded_copies();
    tracing::debug!(
        "  buffer objects: now {alive} in the class ({:.1} MB), {used} of them used, {copies} \
         copies holding {:.1} MB of the card's memory (each on 64 KiB); {left} registered that left the class ({:.1} \
         MB); per frame created in the write-combined heap {:.1} ({:.2} MB), in the coherent heap {:.1} ({:.2} MB); \
         registered by the API's creation {:.1}, at the creation's return {:.1}; candidates left out: a GPU-write bind \
         {:.1}, the readback mark {:.1}, memory elsewhere {:.1}, readback objects (the GPU's) {:.1}; released {:.1}; since \
         the start {} objects let go at a creation over them (release not seen; expected 0), {} other buffers registered over an object (expected 0)",
        alive_bytes as f64 / 1e6,
        copy_bytes as f64 / 1e6,
        left_bytes as f64 / 1e6,
        per(CREATED + Heap::WcHeap as usize),
        mb(CREATED_BYTES + Heap::WcHeap as usize),
        per(CREATED + Heap::Coherent as usize),
        mb(CREATED_BYTES + Heap::Coherent as usize),
        per(BY_API),
        per(AT_RETURN),
        per(OUT + Out::GpuWrite as usize),
        per(OUT + Out::Readback as usize),
        per(OUT + Out::Elsewhere as usize),
        per(OUT + Out::ReadbackObject as usize),
        per(RELEASED),
        ever[STALE],
        ever[OVERLAID],
    );
    let (borrowed, borrowed_bytes) = {
        let table = objects();
        table.map.values().filter(|o| o.borrowed).fold((0u64, 0u64), |(n, b), o| (n + 1, b + o.len as u64))
    };
    let outs: Vec<String> = (0..OUTS)
        .map(|i| format!("{} {:.2} ({} since the start)", OUT_WORDS[i], per(BORROWED_OUT + i), ever[BORROWED_OUT + i]))
        .collect();
    tracing::debug!(
        "  buffer objects on borrowed memory (a creation's memory field set by its caller, in the two heaps): now \
         {borrowed} registered ({:.3} MB); per frame in the class in the write-combined heap {:.2} ({:.3} MB), in the \
         coherent heap {:.2} ({:.3} MB), since the start {}; left out: {}; released {:.2} ({} since the start)",
        borrowed_bytes as f64 / 1e6,
        per(BORROWED_IN + Heap::WcHeap as usize),
        mb(BORROWED_IN_BYTES + Heap::WcHeap as usize),
        per(BORROWED_IN + Heap::Coherent as usize),
        mb(BORROWED_IN_BYTES + Heap::Coherent as usize),
        ever[BORROWED_IN] + ever[BORROWED_IN + 1],
        outs.join(", "),
        per(BORROWED_RELEASED),
        ever[BORROWED_RELEASED],
    );
    tracing::debug!(
        "  buffer objects per frame, uploads from title memory: first uses {:.1} ({:.2} MB), at a write lock's close \
         {:.1} ({:.2} MB); closes before the first use (nothing sent) {:.1}; write locks opened {:.1}, closes with no \
         lock seen open {:.1}; uploads with no upload memory {:.1}; upload arenas made {:.2} ({:.2} MB), uploads with \
         a buffer of their own {:.2} ({:.2} MB); since the start {} first uses, {} closes sent up; sent at the \
         submission of a list that used the object under an open lock {:.1} ({:.2} MB)",
        per(FIRST_USES),
        mb(FIRST_BYTES),
        per(CLOSES),
        mb(CLOSE_BYTES),
        per(CLOSES_BEFORE_USE),
        per(LOCKS),
        per(CLOSES_UNSEEN),
        per(NO_UPLOAD),
        per(ARENAS),
        mb(ARENA_BYTES),
        per(OWN_UPLOADS),
        mb(OWN_UPLOAD_BYTES),
        ever[FIRST_USES],
        ever[CLOSES],
        per(AT_SUBMIT),
        mb(AT_SUBMIT_BYTES),
    );
    let leaves: Vec<String> = (0..LEAVES)
        .map(|i| format!("{} {:.2} ({} since the start)", LEAVE_WORDS[i], per(LEFT + i), ever[LEFT + i]))
        .collect();
    tracing::debug!(
        "  buffer objects that left the class, per frame by reason (expected 0): {}; objects' copies \
         in the by-address directory when a program that stores by address was recorded (not taken as a write) {:.1} \
         ({} since the start)",
        leaves.join(", "),
        per(DIRECTORY),
        ever[DIRECTORY],
    );
    let misses: Vec<String> = (0..MISSES)
        .map(|i| format!("{} {:.1} ({} since the start)", MISS_WORDS[i], per(MISS + i), ever[MISS + i]))
        .collect();
    let by: Vec<String> = {
        let missed = MISSED.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(&'static std::panic::Location<'static>, [u64; MISSES])> = missed.clone();
        rows.sort_by_key(|r| std::cmp::Reverse(r.1.iter().sum::<u64>()));
        rows.iter()
            .take(12)
            .map(|(at, n)| format!("{at} {}/{}", n[0], n[1]))
            .collect()
    };
    tracing::debug!(
        "  buffer objects, the miss count (asks in the two heaps that found no registered object) per frame: {}; by who \
         asked since the start (crossing/unknown): {}",
        misses.join(", "),
        if by.is_empty() { "none".to_owned() } else { by.join(", ") },
    );
    seen::report();
    let objects: Vec<String> = {
        let map = OPEN_USES.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(usize, &(usize, u16, u64, u64, [u64; crate::writers::DEPTH]))> =
            map.iter().map(|(&s, v)| (s, v)).collect();
        rows.sort_by_key(|r| std::cmp::Reverse((r.1.3, r.1.2)));
        rows.iter()
            .take(10)
            .map(|(s, v)| {
                format!(
                    "{s:#x} {} bytes bind {:#x}: {} lists, {} submitted open, created by {}",
                    v.0,
                    v.1,
                    v.2,
                    v.3,
                    crate::writers::chain_text(&v.4)
                )
            })
            .collect()
    };
    tracing::debug!(
        "  buffer objects, the open-lock count: lists recorded using an object while a write lock on it was open, per \
         frame {:.2}, since the start {}; of them submitted with it still open since the start {} (their objects go up at that submission); by \
         object: {}",
        per(USES_OPEN),
        ever[USES_OPEN],
        ever[SUBMITTED_OPEN],
        if objects.is_empty() { "none".to_owned() } else { objects.join("; ") },
    );
    rings::report();
    tracing::debug!(
        "  buffer objects checked per frame: {:.0} objects hashed again ({:.1} MB \
         read for hashes in all); since the start {} objects whose title bytes changed with no event (expected 0), \
         {} hashes not taken (bytes not readable)",
        per(CHECKS),
        mb(CHECK_BYTES),
        ever[CHANGED],
        ever[UNREADABLE],
    );
}
