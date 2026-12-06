//! (A module of `watch.rs`.) A lock over ranges of addresses: readers of a range share it, and the one
//! writer at a time (`VICTORY_RANGE_LOCK`, [`crate::watch`]) holds the
//! ranges it changes alone. A reader waits only for a writer whose ranges
//! meet its own, and a writer only for readers whose range meets one of its
//! ranges.
//!
//! Writers come one at a time: the runtime's changes of mapping are made
//! one after the other anyway (`xmem.rs` holds its own lock across each), and
//! what the watch does around a change (the count of changes, the blocks
//! put aside while one is under way) knows of one change at a time.
//!
//! Uncontended readers claim a cache-line-aligned per-thread [`ReaderSlot`]
//! using a Dekker `SeqCst` handshake against `active_writers`, avoiding locking
//! `Mutex<State>` on the tens of thousands of `title_memory_reading_of` calls
//! per frame while preserving exact writer-priority and range-disjointness
//! semantics on contention or nested reads.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Condvar, Mutex, MutexGuard};

/// `[start, end)`.
pub(crate) type Range = (usize, usize);

/// The whole address space: what a reader or writer that names no range holds.
pub(crate) const ALL: Range = (0, usize::MAX);

const FAST_SLOTS: usize = 64;
const FAST_SLOT_TAG: u64 = 1 << 63;

#[repr(align(128))]
struct ReaderSlot {
    busy: AtomicBool,
    start: AtomicUsize,
    end: AtomicUsize,
}

impl ReaderSlot {
    const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            start: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
        }
    }
}

fn preferred_slot() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SLOT: usize = NEXT.fetch_add(1, Ordering::Relaxed) & (FAST_SLOTS - 1);
    }
    SLOT.with(|&i| i)
}

pub(crate) struct RangeLock {
    slots: [ReaderSlot; FAST_SLOTS],
    active_writers: AtomicUsize,
    state: Mutex<State>,
    /// A reader left: only a waiting writer cares.
    writer_cv: Condvar,
    /// A writer finished: blocked readers care.
    readers_cv: Condvar,
    /// Held by the one writer.
    writer: Mutex<()>,
}

struct State {
    /// The writer's ranges, sorted and apart, from when it asks to when it
    /// is done; empty when there is none.
    writing: Vec<Range>,
    /// Ranges held by slow-path / nested readers, with their tickets.
    reading: Vec<(Range, u64)>,
    next: u64,
    /// Readers currently blocked on `readers_cv`.
    waiting_readers: usize,
    /// Whether the active writer is currently blocked on `writer_cv`.
    waiting_writer: bool,
}

fn meets(a: Range, b: Range) -> bool {
    a.0 < b.1 && b.0 < a.1
}

fn meets_any(ranges: &[Range], r: Range) -> bool {
    // `writing` is joined: its starts and ends are both increasing. Skip
    // every range ending before this read, then only the next can meet it.
    let i = ranges.partition_point(|w| w.1 <= r.0);
    ranges.get(i).is_some_and(|&w| meets(w, r))
}

fn join_into(ranges: &[Range], out: &mut Vec<Range>) {
    out.clear();
    out.extend(ranges.iter().copied().filter(|r| r.1 > r.0));
    if out.len() <= 1 {
        return;
    }
    out.sort_unstable();
    let mut write = 0;
    for read in 0..out.len() {
        let r = out[read];
        if write > 0 && r.0 <= out[write - 1].1 {
            out[write - 1].1 = out[write - 1].1.max(r.1);
        } else {
            out[write] = r;
            write += 1;
        }
    }
    out.truncate(write);
}

/// Sorted, empty ones dropped, those that touch or meet joined.
#[cfg(test)]
pub(crate) fn joined(ranges: &[Range]) -> Vec<Range> {
    let mut out = Vec::with_capacity(ranges.len());
    join_into(ranges, &mut out);
    out
}

/// `[at, at + len)`, cut at the end of the address space.
pub(crate) fn range(at: usize, len: usize) -> Range {
    (at, at.saturating_add(len))
}

impl RangeLock {
    pub(crate) const fn new() -> Self {
        RangeLock {
            slots: [const { ReaderSlot::new() }; FAST_SLOTS],
            active_writers: AtomicUsize::new(0),
            state: Mutex::new(State {
                writing: Vec::new(),
                reading: Vec::new(),
                next: 0,
                waiting_readers: 0,
                waiting_writer: false,
            }),
            writer_cv: Condvar::new(),
            readers_cv: Condvar::new(),
            writer: Mutex::new(()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn try_fast_slot(&self, r: Range) -> Option<RangeRead<'_>> {
        if self.active_writers.load(Ordering::Acquire) != 0 {
            return None;
        }
        let idx = preferred_slot();
        let slot = &self.slots[idx];
        if slot
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        slot.start.store(r.0, Ordering::Relaxed);
        slot.end.store(r.1, Ordering::Release);
        fence(Ordering::SeqCst);
        if self.active_writers.load(Ordering::SeqCst) == 0 {
            return Some(RangeRead {
                lock: self,
                ticket: FAST_SLOT_TAG | idx as u64,
            });
        }
        slot.end.store(0, Ordering::Relaxed);
        slot.start.store(0, Ordering::Relaxed);
        slot.busy.store(false, Ordering::SeqCst);
        // A writer may have observed `slot.busy == true` (including the
        // conservative `end == 0 => ALL` window) and entered `writer_cv.wait`:
        // synchronize on `state` and wake it so the abort never loses a signal.
        let st = self.state();
        let wake = st.waiting_writer;
        drop(st);
        if wake {
            self.writer_cv.notify_one();
        }
        None
    }

    fn fast_slots_meet(&self, writing: &[Range]) -> bool {
        for slot in &self.slots {
            if slot.busy.load(Ordering::Acquire) {
                let end = slot.end.load(Ordering::Acquire);
                let start = slot.start.load(Ordering::Relaxed);
                let r = if end > start {
                    (start, end)
                } else {
                    // Slot claimed (`busy == true`) just before storing `start`/`end`:
                    // treat conservatively as `ALL` until published or released.
                    ALL
                };
                if meets_any(writing, r) {
                    return true;
                }
            }
        }
        false
    }

    /// Shares `r` (not empty: an empty range is taken as one byte), waiting
    /// while the writer's ranges meet it.
    pub(crate) fn read(&self, r: Range) -> RangeRead<'_> {
        let r = (r.0, r.1.max(r.0.saturating_add(1)));
        if let Some(fast) = self.try_fast_slot(r) {
            return fast;
        }
        let mut s = self.state();
        if meets_any(&s.writing, r) {
            s.waiting_readers += 1;
            while meets_any(&s.writing, r) {
                s = self.readers_cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            s.waiting_readers -= 1;
        }
        self.enter(s, r)
    }

    /// [`read`](Self::read) if it needs no waiting.
    pub(crate) fn try_read(&self, r: Range) -> Option<RangeRead<'_>> {
        let r = (r.0, r.1.max(r.0.saturating_add(1)));
        if let Some(fast) = self.try_fast_slot(r) {
            return Some(fast);
        }
        let s = self.state();
        if meets_any(&s.writing, r) {
            return None;
        }
        Some(self.enter(s, r))
    }

    fn enter(&self, mut s: MutexGuard<'_, State>, r: Range) -> RangeRead<'_> {
        let ticket = s.next & !FAST_SLOT_TAG;
        s.next = s.next.wrapping_add(1) & !FAST_SLOT_TAG;
        s.reading.push((r, ticket));
        RangeRead { lock: self, ticket }
    }

    /// Holds `ranges` alone: waits for the writer before, then, with new
    /// readers that meet them kept out, for the readers that meet them.
    pub(crate) fn write(&self, ranges: &[Range]) -> RangeWrite<'_> {
        let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = self.state();
        debug_assert!(s.writing.is_empty());
        let mut writing = std::mem::take(&mut s.writing);
        join_into(ranges, &mut writing);
        s.writing = writing;
        self.active_writers.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let has_conflict = |s: &State| {
            self.fast_slots_meet(&s.writing)
                || s.reading.iter().any(|&(r, _)| meets_any(&s.writing, r))
        };
        if has_conflict(&s) {
            s.waiting_writer = true;
            while has_conflict(&s) {
                s = self.writer_cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            s.waiting_writer = false;
        }
        drop(s);
        RangeWrite { lock: self, _writer: writer }
    }

    /// Readers holding a range now (for tests and counts).
    #[cfg(test)]
    fn readers(&self) -> usize {
        let slow = self.state().reading.len();
        let fast = self
            .slots
            .iter()
            .filter(|slot| slot.busy.load(Ordering::Acquire))
            .count();
        fast + slow
    }

    #[cfg(test)]
    fn writer_waiting(&self) -> bool {
        self.state().waiting_writer
    }
}

pub(crate) struct RangeRead<'a> {
    lock: &'a RangeLock,
    ticket: u64,
}

impl Drop for RangeRead<'_> {
    fn drop(&mut self) {
        if self.ticket & FAST_SLOT_TAG != 0 {
            let idx = (self.ticket & !FAST_SLOT_TAG) as usize;
            let slot = &self.lock.slots[idx];
            slot.end.store(0, Ordering::Relaxed);
            slot.start.store(0, Ordering::Relaxed);
            slot.busy.store(false, Ordering::SeqCst);
            if self.lock.active_writers.load(Ordering::SeqCst) != 0 {
                // Synchronize with `s.waiting_writer` under `self.lock.state()`
                // so a writer entering `writer_cv.wait` cannot miss the wakeup.
                let s = self.lock.state();
                let wake = s.waiting_writer;
                drop(s);
                if wake {
                    self.lock.writer_cv.notify_one();
                }
            }
            return;
        }
        let mut s = self.lock.state();
        let wake = if let Some(i) = s.reading.iter().position(|&(_, t)| t == self.ticket) {
            let (r, _) = s.reading.swap_remove(i);
            s.waiting_writer
                && meets_any(&s.writing, r)
                && !self.lock.fast_slots_meet(&s.writing)
                && !s.reading.iter().any(|&(rem, _)| meets_any(&s.writing, rem))
        } else {
            false
        };
        drop(s);
        if wake {
            self.lock.writer_cv.notify_one();
        }
    }
}

pub(crate) struct RangeWrite<'a> {
    lock: &'a RangeLock,
    _writer: MutexGuard<'a, ()>,
}

impl Drop for RangeWrite<'_> {
    fn drop(&mut self) {
        let mut s = self.lock.state();
        s.writing.clear();
        self.lock.active_writers.fetch_sub(1, Ordering::SeqCst);
        let wake = s.waiting_readers > 0;
        drop(s);
        if wake {
            self.lock.readers_cv.notify_all();
        }
        // `_writer` goes after this: the next writer begins.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    #[test]
    fn ranges_are_joined_sorted_and_apart() {
        assert_eq!(joined(&[(10, 20), (0, 5), (5, 7), (15, 30), (40, 40)]), vec![(0, 7), (10, 30)]);
        assert!(meets((0, 10), (9, 11)) && !meets((0, 10), (10, 11)));
    }

    #[test]
    fn joined_overlap_search_matches_the_linear_reference() {
        let ranges = joined(&[(30, 40), (10, 20), (20, 25), (50, 60), (70, 70)]);
        for a in 0..=65 {
            for b in a..=65 {
                let r = (a, b);
                assert_eq!(meets_any(&ranges, r), ranges.iter().any(|&w| meets(w, r)), "{r:?}");
            }
        }
        assert!(!meets_any(&[], ALL));
        assert!(meets_any(&ranges, ALL));
        assert!(!meets_any(&ranges, (usize::MAX, usize::MAX)));
    }

    #[test]
    fn fast_slot_and_nested_slow_path_track_readers_cleanly() {
        let lock = RangeLock::new();
        let outer = lock.read((10, 20));
        assert_ne!(outer.ticket & FAST_SLOT_TAG, 0, "uncontended outer read should take fast slot");
        let inner = lock.read((30, 40));
        assert_eq!(inner.ticket & FAST_SLOT_TAG, 0, "nested read on same thread falls back to slow list");
        assert_eq!(lock.readers(), 2);
        drop(inner);
        assert_eq!(lock.readers(), 1);
        drop(outer);
        assert_eq!(lock.readers(), 0);
    }

    #[test]
    fn a_reader_apart_from_the_writer_does_not_wait_and_one_that_meets_it_does() {
        let lock = RangeLock::new();
        let w = lock.write(&[(100, 200)]);
        assert!(lock.try_read((0, 100)).is_some());
        assert!(lock.try_read((200, 300)).is_some());
        assert!(lock.try_read((150, 151)).is_none());
        assert!(lock.try_read((0, 101)).is_none());
        assert!(lock.try_read(ALL).is_none());
        drop(w);
        assert!(lock.try_read((150, 151)).is_some());
    }

    #[test]
    fn a_writer_waits_for_readers_that_meet_it_and_not_for_others() {
        let lock = Arc::new(RangeLock::new());
        let apart = lock.read((0, 50));
        let meeting = lock.read((90, 110));
        let done = Arc::new(AtomicBool::new(false));
        let writer = {
            let (lock, done) = (lock.clone(), done.clone());
            std::thread::spawn(move || {
                let _w = lock.write(&[(100, 200)]);
                done.store(true, Ordering::SeqCst);
            })
        };
        let started = Instant::now();
        while !lock.writer_waiting() {
            assert!(!done.load(Ordering::SeqCst), "the writer went on past a reader of its range");
            assert!(started.elapsed() < Duration::from_secs(10), "the writer thread did not enter write in time");
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(15));
        assert!(!done.load(Ordering::SeqCst), "the writer went on past a reader of its range");
        // While it waits, new readers of its range wait too; others do not.
        assert!(lock.try_read((150, 160)).is_none());
        assert!(lock.try_read((300, 400)).is_some());
        drop(meeting);
        writer.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        drop(apart);
        assert_eq!(lock.readers(), 0);
    }

    #[test]
    fn writers_come_one_at_a_time_even_apart() {
        let lock = Arc::new(RangeLock::new());
        let inside = Arc::new(AtomicU32::new(0));
        let threads: Vec<_> = (0..4)
            .map(|k| {
                let (lock, inside) = (lock.clone(), inside.clone());
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        let _w = lock.write(&[(k * 1000, k * 1000 + 10)]);
                        assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                        std::hint::spin_loop();
                        inside.fetch_sub(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
    }

    fn xorshift(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// The case the lock is for: pages that a writer takes away and gives
    /// back (here: a page's word set to `GAP` for the moment of the change),
    /// readers of random ranges that check every page of theirs twice. No
    /// reader ever sees a page in its gap, and readers apart from the change
    /// went on during it.
    #[test]
    fn a_reader_never_sees_a_page_in_the_middle_of_a_change() {
        const PAGES: usize = 64;
        const GAP: u64 = u64::MAX;
        let lock = Arc::new(RangeLock::new());
        let pages: Arc<Vec<AtomicU64>> = Arc::new((0..PAGES).map(|_| AtomicU64::new(0)).collect());
        let stop = Arc::new(AtomicBool::new(false));
        let during = Arc::new(AtomicU64::new(0));
        let changing = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(8));
        let readers: Vec<_> = (0..6u64)
            .map(|k| {
                let (lock, pages, stop, during, changing, ready) = (
                    lock.clone(),
                    pages.clone(),
                    stop.clone(),
                    during.clone(),
                    changing.clone(),
                    ready.clone(),
                );
                std::thread::spawn(move || {
                    ready.wait();
                    let mut s = 0x9e37_79b9_7f4a_7c15u64 ^ (k + 1);
                    let next = xorshift;
                    let mut reads = 0u64;
                    while reads < 100 || !stop.load(Ordering::Relaxed) {
                        let a = (next(&mut s) as usize) % PAGES;
                        let n = 1 + (next(&mut s) as usize) % 8;
                        let r = (a, (a + n).min(PAGES));
                        let _held = if next(&mut s).is_multiple_of(4) {
                            match lock.try_read(r) {
                                Some(held) => held,
                                None => continue,
                            }
                        } else {
                            lock.read(r)
                        };
                        if changing.load(Ordering::SeqCst) {
                            during.fetch_add(1, Ordering::Relaxed);
                        }
                        for _ in 0..2 {
                            for p in r.0..r.1 {
                                assert_ne!(pages[p].load(Ordering::SeqCst), GAP, "page {p} read in its gap");
                            }
                            std::hint::spin_loop();
                        }
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        let writers: Vec<_> = (0..2u64)
            .map(|k| {
                let (lock, pages, changing, ready) = (lock.clone(), pages.clone(), changing.clone(), ready.clone());
                std::thread::spawn(move || {
                    ready.wait();
                    let mut s = 0x2545_f491_4f6c_dd1du64 ^ (k + 7);
                    let next = xorshift;
                    let started = Instant::now();
                    let mut changes = 0;
                    while changes < 3000 && started.elapsed() < Duration::from_secs(20) {
                        let ranges: Vec<Range> = (0..1 + next(&mut s) % 3)
                            .map(|_| {
                                let a = (next(&mut s) as usize) % PAGES;
                                (a, (a + 1 + (next(&mut s) as usize) % 4).min(PAGES))
                            })
                            .collect();
                        let _w = lock.write(&ranges);
                        changing.store(true, Ordering::SeqCst);
                        for &(a, b) in &ranges {
                            for p in a..b {
                                pages[p].store(GAP, Ordering::SeqCst);
                            }
                        }
                        for _ in 0..20 {
                            std::hint::spin_loop();
                        }
                        for &(a, b) in &ranges {
                            for p in a..b {
                                pages[p].store(changes + 1, Ordering::SeqCst);
                            }
                        }
                        changing.store(false, Ordering::SeqCst);
                        changes += 1;
                    }
                })
            })
            .collect();
        writers.into_iter().for_each(|t| t.join().unwrap());
        stop.store(true, Ordering::Relaxed);
        let reads: u64 = readers.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(reads > 600);
        assert!(during.load(Ordering::Relaxed) > 0, "no read went on during a change apart from it");
        assert_eq!(lock.readers(), 0);
    }

    #[test]
    fn spinning_try_read_apart_and_read_meeting_never_lose_writer_wakeup() {
        let lock = Arc::new(RangeLock::new());
        let stop = Arc::new(AtomicBool::new(false));
        let refused = Arc::new(AtomicU64::new(0));
        let apart = {
            let (lock, stop, refused) = (lock.clone(), stop.clone(), refused.clone());
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while reads == 0 || !stop.load(Ordering::Relaxed) {
                    let Some(_g) = lock.try_read((0, 3)) else {
                        refused.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    reads += 1;
                }
                reads
            })
        };
        let meeting = {
            let (lock, stop) = (lock.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while reads == 0 || !stop.load(Ordering::Relaxed) {
                    let _g = lock.read((4, 5));
                    reads += 1;
                }
                reads
            })
        };
        for _ in 0..4000 {
            let _w = lock.write(&[(3, 6)]);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(apart.join().unwrap() > 0);
        assert!(meeting.join().unwrap() > 0);
        assert_eq!(refused.load(Ordering::Relaxed), 0);
    }
}
