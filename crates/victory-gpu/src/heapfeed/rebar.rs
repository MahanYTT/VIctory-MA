//! Lock-free ReBAR `GPU_UPLOAD` fed graphics heap (`VICTORY_REBAR_FED_HEAP`,
//! default ON when the host exposes `GPUUploadHeapSupported`).
//!
//! Writes announced fed-heap bytes straight into persistently mapped ReBAR
//! VRAM with zero global mutex, zero staging copies, and zero copy-queue sync:
//! - Writes `< 256 B` buffer in a per-thread 16 KiB write-back [`CoalesceBuf`]
//!   coordinated across threads by the [`OWNER`] directory of 256-byte
//!   granules, so overlapping cross-thread writes preserve exact
//!   happens-before order.
//! - Writes `>= 256 B` flush the slots that own any of their granules, enter a sharded
//!   2-slot atomic in-flight epoch, and copy directly to ReBAR VRAM; the
//!   `SeqCst` atomic decrement on exit drains x86-64 Write-Combining buffers.
//! - `HostList::close()` calls [`flush_current_thread`] so recording threads
//!   drain their small-write rings in parallel, and `heapfeed::cut()` calls
//!   [`sync_before_submit`] right before `ExecuteCommandLists` to flush any
//!   remaining thread slots and wait for prior-epoch direct writes.
//!
//! Why the granules are that small: all recording threads take their constants
//! from the title's one frame heap, piece after piece, so a page of 4 KiB holds
//! the pieces of several threads at a time. With an owner per page (until 31 Dec
//! 2026) an announcement that met another thread's page wrote out that thread's
//! whole buffer under its lock and made it wait there: 0.8 of a core on an
//! eight-core processor went into [`written`], [`flush_slot`] and the waiting.
//! Constants lie 256 bytes apart (the console's and D3D12's rule for a constant
//! buffer), so threads hardly ever meet in a granule of that size, and where two
//! do write the same bytes they still meet as before.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use super::Event;

/// Whether the lock-free ReBAR `GPU_UPLOAD` fed-heap path is requested
/// (`VICTORY_REBAR_FED_HEAP`, default ON unless disabled with `0`/`off`/`false`/`no`,
/// or superseded by explicit `VICTORY_HEAP_DIRECT=1` or diagnostics `VICTORY_HEAP_CHECK=1`).
pub(super) fn wanted() -> bool {
    if super::direct::wanted() {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if super::check_on() {
        return false;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !matches!(
            std::env::var("VICTORY_REBAR_FED_HEAP")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("0" | "false" | "off" | "no" | "FALSE" | "OFF" | "NO")
        );
        if !on {
            tracing::info!("fed graphics heap: ReBAR GPU_UPLOAD direct path disabled (VICTORY_REBAR_FED_HEAP=0)");
        }
        on
    })
}

/// Persistently mapped ReBAR `GPU_UPLOAD` base pointer (`0` when inactive).
static MAPPED_BASE: AtomicUsize = AtomicUsize::new(0);

/// Returns true once the fed graphics heap is active in lock-free ReBAR mode.
#[inline]
pub(super) fn in_use() -> bool {
    MAPPED_BASE.load(Ordering::Acquire) != 0
}

/// Publishes the mapped ReBAR base address after initial fill + `sfence`.
pub(super) fn publish(mapped: usize) {
    MAPPED_BASE.store(mapped, Ordering::Release);
}

/// Flipped by [`sync_before_submit`] so active writers in the previous epoch
/// finish before GPU submission while new writers enter the alternate slot.
static EPOCH: AtomicUsize = AtomicUsize::new(0);
static DIRECT_DIRTY: AtomicBool = AtomicBool::new(false);

const IN_FLIGHT_SHARDS: usize = 16;

#[repr(align(128))]
struct InFlightShard([AtomicUsize; 2]);

static SHARD_IN_FLIGHT: [InFlightShard; IN_FLIGHT_SHARDS] =
    [const { InFlightShard([AtomicUsize::new(0), AtomicUsize::new(0)]) }; IN_FLIGHT_SHARDS];
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static MY_SHARD: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

#[inline]
fn my_shard() -> usize {
    MY_SHARD
        .try_with(|c| {
            let s = c.get();
            if s < IN_FLIGHT_SHARDS {
                s
            } else {
                let assigned = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) & (IN_FLIGHT_SHARDS - 1);
                c.set(assigned);
                assigned
            }
        })
        .unwrap_or(0)
}

static WAITERS: AtomicUsize = AtomicUsize::new(0);
static WAIT_MTX: Mutex<()> = Mutex::new(());
static WAIT_CV: Condvar = Condvar::new();

struct InFlightGuard {
    slot: usize,
    shard: usize,
}

impl InFlightGuard {
    #[inline]
    fn enter(shard: usize) -> Self {
        loop {
            let slot = EPOCH.load(Ordering::Acquire) & 1;
            SHARD_IN_FLIGHT[shard].0[slot].fetch_add(1, Ordering::SeqCst);
            if (EPOCH.load(Ordering::SeqCst) & 1) == slot {
                return Self { slot, shard };
            }
            if SHARD_IN_FLIGHT[shard].0[slot].fetch_sub(1, Ordering::SeqCst) == 1
                && WAITERS.load(Ordering::SeqCst) != 0
            {
                wake_waiters();
            }
        }
    }
}

impl Drop for InFlightGuard {
    #[inline]
    fn drop(&mut self) {
        // `SeqCst` (`lock xadd` on x86-64) drains Write-Combining fill buffers
        // before `wait_in_flight` can observe 0 and submit the GPU work.
        if SHARD_IN_FLIGHT[self.shard].0[self.slot].fetch_sub(1, Ordering::SeqCst) == 1
            && WAITERS.load(Ordering::SeqCst) != 0
        {
            wake_waiters();
        }
    }
}

#[cold]
#[inline(never)]
fn wake_waiters() {
    let _g = WAIT_MTX.lock().unwrap_or_else(|e| e.into_inner());
    WAIT_CV.notify_all();
}

#[inline]
fn any_in_flight(slot: usize) -> bool {
    SHARD_IN_FLIGHT
        .iter()
        .any(|s| s.0[slot].load(Ordering::SeqCst) != 0)
}

#[inline]
fn wait_in_flight(slot: usize) {
    if !any_in_flight(slot) {
        return;
    }
    for _ in 0..64 {
        std::hint::spin_loop();
        if !any_in_flight(slot) {
            return;
        }
    }
    WAITERS.fetch_add(1, Ordering::SeqCst);
    let mut g = WAIT_MTX.lock().unwrap_or_else(|e| e.into_inner());
    while any_in_flight(slot) {
        g = WAIT_CV.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    drop(g);
    WAITERS.fetch_sub(1, Ordering::Release);
}

const COALESCE_MAX: usize = 256;
const COALESCE_CAP: usize = 16 * 1024;
const COALESCE_MAX_RUNS: usize = 64;
/// Granules a buffer can own: those its bytes fill, and one more at each end of a run.
const COALESCE_MAX_GRANULES: usize = COALESCE_CAP / GRANULE + 2 * COALESCE_MAX_RUNS;
const MAX_COALESCE_SLOTS: usize = 64;
const NO_COALESCE_SLOT: usize = usize::MAX;
const GRANULE_SHIFT: usize = 8;
/// A buffered write is shorter ([`COALESCE_MAX`]), so it lies in two at most.
const GRANULE: usize = 1 << GRANULE_SHIFT;
const _: () = assert!(COALESCE_MAX <= GRANULE);
/// As many as a `u16` names. Neighbours are spread far apart by the hash, and a
/// run of them meets no bucket twice before most are taken.
const BUCKETS: usize = 1 << 16;
/// The longest direct write whose granules are looked up one by one; a longer
/// one has every buffer written out.
const LOOKED_UP_MOST: usize = 256 * 1024;

#[inline]
fn hash_granule(granule: usize) -> usize {
    ((granule as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as usize
}

#[inline]
fn bucket(vram_off: usize) -> usize {
    hash_granule(vram_off >> GRANULE_SHIFT)
}

/// Lightweight per-slot lock (uncontended inline CAS, condvar slow path).
struct SlotLock {
    state: AtomicU32,
    mtx: Mutex<()>,
    cv: Condvar,
}

impl SlotLock {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
            mtx: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn lock(&self) {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_slow();
        }
    }

    #[inline]
    fn unlock(&self) {
        if self
            .state
            .compare_exchange(1, 0, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            self.unlock_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn lock_slow(&self) {
        for _ in 0..32 {
            std::hint::spin_loop();
            if self
                .state
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
        let mut g = self.mtx.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match self
                .state
                .compare_exchange(0, 2, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(1) => {
                    if self
                        .state
                        .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed)
                        .is_err()
                    {
                        continue;
                    }
                }
                Err(2) => {}
                Err(_) => continue,
            }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cold]
    #[inline(never)]
    fn unlock_slow(&self) {
        let _g = self.mtx.lock().unwrap_or_else(|e| e.into_inner());
        self.state.store(0, Ordering::Release);
        self.cv.notify_all();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoalesceRun {
    vram_off: usize,
    buf_off: u16,
    len: u16,
}

impl CoalesceRun {
    const EMPTY: Self = Self {
        vram_off: 0,
        buf_off: 0,
        len: 0,
    };
}

struct CoalesceBuf {
    mapped_base: usize,
    heap_start: usize,
    heap_stop: usize,
    data_used: usize,
    run_count: usize,
    owned_len: usize,
    runs: [CoalesceRun; COALESCE_MAX_RUNS],
    owned: [u16; COALESCE_MAX_GRANULES],
    data: [u8; COALESCE_CAP],
}

impl CoalesceBuf {
    const fn new() -> Self {
        Self {
            mapped_base: 0,
            heap_start: 0,
            heap_stop: 0,
            data_used: 0,
            run_count: 0,
            owned_len: 0,
            runs: [CoalesceRun::EMPTY; COALESCE_MAX_RUNS],
            owned: [0; COALESCE_MAX_GRANULES],
            data: [0; COALESCE_CAP],
        }
    }

    #[inline]
    fn can_fit_data(&self, vram_off: usize, n: usize) -> bool {
        if self.run_count == 0 {
            return n <= COALESCE_CAP;
        }
        let last = self.runs[self.run_count - 1];
        let l_start = last.vram_off;
        let l_end = l_start + last.len as usize;
        if vram_off == l_end {
            return self.data_used + n <= COALESCE_CAP;
        }
        if vram_off >= l_start && vram_off < l_end {
            let rel = vram_off - l_start;
            let extra = (rel + n).saturating_sub(last.len as usize);
            return self.data_used + extra <= COALESCE_CAP;
        }
        self.run_count < COALESCE_MAX_RUNS && self.data_used + n <= COALESCE_CAP
    }

    #[inline]
    fn can_fit(&self, vram_off: usize, n: usize, p0: usize, p1: usize, my_tid: u8) -> bool {
        let more = usize::from(OWNER[p0].load(Ordering::Relaxed) != my_tid)
            + usize::from(p1 != p0 && OWNER[p1].load(Ordering::Relaxed) != my_tid);
        if self.owned_len + more > COALESCE_MAX_GRANULES {
            return false;
        }
        self.can_fit_data(vram_off, n)
    }

    #[inline]
    fn record_owned(&mut self, bucket: u16) {
        debug_assert!(self.owned_len < COALESCE_MAX_GRANULES);
        self.owned[self.owned_len] = bucket;
        self.owned_len += 1;
    }

    #[inline]
    fn release_owned(&mut self, my_tid: u8) {
        for i in 0..self.owned_len {
            let bucket = self.owned[i] as usize;
            debug_assert_eq!(OWNER[bucket].load(Ordering::Relaxed), my_tid);
            OWNER[bucket].store(0, Ordering::Release);
        }
        self.owned_len = 0;
    }

    #[inline]
    fn insert_with(&mut self, vram_off: usize, n: usize, write_into: impl FnOnce(*mut u8, usize)) {
        debug_assert!(n > 0 && n <= COALESCE_CAP);
        if self.run_count > 0 {
            let last = &mut self.runs[self.run_count - 1];
            let l_start = last.vram_off;
            let l_end = l_start + last.len as usize;
            if vram_off == l_end {
                // SAFETY: `can_fit_data` guaranteed `self.data_used + n <= COALESCE_CAP`.
                let dst = unsafe { self.data.as_mut_ptr().add(self.data_used) };
                write_into(dst, n);
                last.len += n as u16;
                self.data_used += n;
                return;
            }
            if vram_off >= l_start && vram_off < l_end {
                let rel = vram_off - l_start;
                let extra = (rel + n).saturating_sub(last.len as usize);
                let dst_off = last.buf_off as usize + rel;
                // SAFETY: `can_fit_data` guaranteed `dst_off + n <= COALESCE_CAP`.
                let dst = unsafe { self.data.as_mut_ptr().add(dst_off) };
                write_into(dst, n);
                last.len += extra as u16;
                self.data_used += extra;
                return;
            }
        }
        let buf_off = self.data_used;
        // SAFETY: `can_fit_data` guaranteed `buf_off + n <= COALESCE_CAP`.
        let dst = unsafe { self.data.as_mut_ptr().add(buf_off) };
        write_into(dst, n);
        self.runs[self.run_count] = CoalesceRun {
            vram_off,
            buf_off: buf_off as u16,
            len: n as u16,
        };
        self.run_count += 1;
        self.data_used += n;
    }

    #[inline]
    fn drain_runs(&mut self, mut emit: impl FnMut(usize, &[u8])) {
        for i in 0..self.run_count {
            let run = self.runs[i];
            let off = run.buf_off as usize;
            let len = run.len as usize;
            emit(run.vram_off, &self.data[off..off + len]);
        }
        self.run_count = 0;
        self.data_used = 0;
    }
}

#[repr(align(128))]
struct CoalesceSlot {
    lock: SlotLock,
    inner: UnsafeCell<CoalesceBuf>,
}

// SAFETY: `inner` is exclusively accessed while `self.lock` is held.
unsafe impl Sync for CoalesceSlot {}

impl CoalesceSlot {
    const fn new() -> Self {
        Self {
            lock: SlotLock::new(),
            inner: UnsafeCell::new(CoalesceBuf::new()),
        }
    }

    #[inline]
    fn lock(&self) -> CoalesceSlotGuard<'_> {
        self.lock.lock();
        CoalesceSlotGuard { slot: self }
    }
}

struct CoalesceSlotGuard<'a> {
    slot: &'a CoalesceSlot,
}

impl std::ops::Deref for CoalesceSlotGuard<'_> {
    type Target = CoalesceBuf;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: `self.slot.lock` is held exclusively by this guard.
        unsafe { &*self.slot.inner.get() }
    }
}

impl std::ops::DerefMut for CoalesceSlotGuard<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `self.slot.lock` is held exclusively by this guard.
        unsafe { &mut *self.slot.inner.get() }
    }
}

impl Drop for CoalesceSlotGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.slot.lock.unlock();
    }
}

static COALESCE_SLOTS: [CoalesceSlot; MAX_COALESCE_SLOTS] =
    [const { CoalesceSlot::new() }; MAX_COALESCE_SLOTS];
static SLOT_ALLOCATED: AtomicU64 = AtomicU64::new(0);
static COALESCE_PENDING: AtomicU64 = AtomicU64::new(0);
/// Whose buffer holds bytes of the granules that fall on a bucket: the slot's
/// index and one, or 0 for nobody's.
static OWNER: [AtomicU8; BUCKETS] = [const { AtomicU8::new(0) }; BUCKETS];

#[cold]
#[inline(never)]
fn allocate_coalesce_slot() -> usize {
    let mut cur = SLOT_ALLOCATED.load(Ordering::Relaxed);
    loop {
        let free = !cur;
        if free == 0 {
            return NO_COALESCE_SLOT;
        }
        let idx = free.trailing_zeros() as usize;
        let bit = 1u64 << idx;
        match SLOT_ALLOCATED.compare_exchange_weak(
            cur,
            cur | bit,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return idx,
            Err(next) => cur = next,
        }
    }
}

struct CoalesceTls {
    slot: std::cell::Cell<usize>,
}

impl Drop for CoalesceTls {
    fn drop(&mut self) {
        let idx = self.slot.get();
        if idx != NO_COALESCE_SLOT {
            flush_slot(idx);
            SLOT_ALLOCATED.fetch_and(!(1u64 << idx), Ordering::Release);
        }
    }
}

thread_local! {
    static COALESCE_TLS: CoalesceTls = const {
        CoalesceTls { slot: std::cell::Cell::new(NO_COALESCE_SLOT) }
    };
}

#[inline]
fn my_coalesce_slot() -> usize {
    COALESCE_TLS
        .try_with(|tls| {
            let idx = tls.slot.get();
            if idx != NO_COALESCE_SLOT {
                idx
            } else {
                let assigned = allocate_coalesce_slot();
                if assigned != NO_COALESCE_SLOT {
                    tls.slot.set(assigned);
                }
                assigned
            }
        })
        .unwrap_or(NO_COALESCE_SLOT)
}

#[inline]
fn my_coalesce_slot_if_assigned() -> usize {
    COALESCE_TLS
        .try_with(|tls| tls.slot.get())
        .unwrap_or(NO_COALESCE_SLOT)
}

#[inline(never)]
fn flush_slot_locked(slot_idx: usize, buf: &mut CoalesceBuf) {
    let my_tid = (slot_idx + 1) as u8;
    if buf.run_count == 0 {
        buf.release_owned(my_tid);
        return;
    }
    let mapped = buf.mapped_base as *mut u8;
    let shard = slot_idx & (IN_FLIGHT_SHARDS - 1);
    let _guard = InFlightGuard::enter(shard);
    if !DIRECT_DIRTY.load(Ordering::Relaxed) {
        DIRECT_DIRTY.store(true, Ordering::Release);
    }
    buf.drain_runs(|vram_off, bytes| {
        // SAFETY: `mapped` covers `[heap_start, heap_stop)` of persistently
        // mapped ReBAR `GPU_UPLOAD` VRAM and `vram_off + bytes.len() <= heap_stop - heap_start`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.add(vram_off), bytes.len());
        }
    });
    drop(_guard);
    buf.release_owned(my_tid);
    COALESCE_PENDING.fetch_and(!(1u64 << slot_idx), Ordering::Release);
}

#[inline(never)]
fn flush_slot(slot_idx: usize) {
    let mut buf = COALESCE_SLOTS[slot_idx].lock();
    flush_slot_locked(slot_idx, &mut buf);
}

/// Flushes buffered `< 256 B` ReBAR writes on the calling thread (invoked on
/// `HostList::close()` so recording threads drain in parallel before submit).
#[inline]
pub(crate) fn flush_current_thread() {
    if !in_use() {
        return;
    }
    let idx = my_coalesce_slot_if_assigned();
    if idx != NO_COALESCE_SLOT
        && (COALESCE_PENDING.load(Ordering::Acquire) & (1u64 << idx)) != 0
    {
        flush_slot(idx);
    }
}

/// Flushes all pending `< 256 B` ReBAR coalesce slots across all threads.
#[inline(never)]
pub(super) fn flush_all_coalesce() {
    let mut mask = COALESCE_PENDING.load(Ordering::Acquire);
    while mask != 0 {
        let k = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        flush_slot(k);
    }
}

#[inline(never)]
fn flush_overlapping_slots(off: usize, len: usize) {
    if len == 0 {
        return;
    }
    if len > LOOKED_UP_MOST {
        flush_all_coalesce();
        return;
    }
    let first = off >> GRANULE_SHIFT;
    let last = off.saturating_add(len - 1) >> GRANULE_SHIFT;
    let mut flushed_mask = 0u64;
    for granule in first..=last {
        let owner = OWNER[hash_granule(granule)].load(Ordering::Acquire);
        if owner != 0 {
            let slot = (owner - 1) as usize;
            let bit = 1u64 << slot;
            if flushed_mask & bit == 0 {
                flush_slot(slot);
                flushed_mask |= bit;
            }
        }
    }
}

#[inline]
fn try_coalesce_rebar(
    start: usize,
    stop: usize,
    mapped_base: usize,
    a: usize,
    n: usize,
) -> bool {
    let slot_idx = my_coalesce_slot();
    if slot_idx == NO_COALESCE_SLOT {
        return false;
    }
    let my_tid = (slot_idx + 1) as u8;
    let vram_off = a - start;
    let p0 = bucket(vram_off);
    let p1 = bucket(vram_off + n - 1);
    for _ in 0..4 {
        let mut buf = COALESCE_SLOTS[slot_idx].lock();
        if buf.run_count > 0
            && (buf.mapped_base != mapped_base || buf.heap_start != start || buf.heap_stop != stop)
        {
            flush_slot_locked(slot_idx, &mut buf);
        }
        if buf.run_count > 0 && !buf.can_fit(vram_off, n, p0, p1, my_tid) {
            flush_slot_locked(slot_idx, &mut buf);
        }
        let o0 = OWNER[p0].load(Ordering::Acquire);
        if o0 != 0 && o0 != my_tid {
            drop(buf);
            flush_slot((o0 - 1) as usize);
            continue;
        }
        let o1 = if p1 != p0 {
            OWNER[p1].load(Ordering::Acquire)
        } else {
            o0
        };
        if p1 != p0 && o1 != 0 && o1 != my_tid {
            drop(buf);
            flush_slot((o1 - 1) as usize);
            continue;
        }
        if o0 == 0 {
            match OWNER[p0].compare_exchange(0, my_tid, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => buf.record_owned(p0 as u16),
                Err(other) => {
                    drop(buf);
                    if other != 0 && other != my_tid {
                        flush_slot((other - 1) as usize);
                    }
                    continue;
                }
            }
        }
        if p1 != p0 && o1 == 0 {
            match OWNER[p1].compare_exchange(0, my_tid, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => buf.record_owned(p1 as u16),
                Err(other) => {
                    if buf.run_count == 0 {
                        buf.release_owned(my_tid);
                    }
                    drop(buf);
                    if other != 0 && other != my_tid {
                        flush_slot((other - 1) as usize);
                    }
                    continue;
                }
            }
        }
        let was_empty = buf.run_count == 0;
        if was_empty {
            buf.mapped_base = mapped_base;
            buf.heap_start = start;
            buf.heap_stop = stop;
        }
        buf.insert_with(vram_off, n, |dst, len| super::take(a, dst, len));
        if was_empty {
            COALESCE_PENDING.fetch_or(1u64 << slot_idx, Ordering::Release);
        }
        return true;
    }
    false
}

#[inline]
fn direct_write_rebar(start: usize, mapped_base: usize, a: usize, n: usize) {
    if COALESCE_PENDING.load(Ordering::Acquire) != 0 {
        flush_overlapping_slots(a - start, n);
    }
    let _guard = InFlightGuard::enter(my_shard());
    if !DIRECT_DIRTY.load(Ordering::Relaxed) {
        DIRECT_DIRTY.store(true, Ordering::Release);
    }
    // SAFETY: `mapped_base` covers `[start, stop)` of persistently mapped
    // ReBAR `GPU_UPLOAD` VRAM and `start <= a < a + n <= stop`.
    let dst = unsafe { (mapped_base as *mut u8).add(a - start) };
    super::take(a, dst, n);
}

/// The `n` bytes of title memory at `a`, on their way to the card: a few into
/// this thread's buffer, more of them straight there.
#[inline]
fn put(start: usize, stop: usize, mapped_base: usize, a: usize, n: usize) {
    if n >= COALESCE_MAX || !try_coalesce_rebar(start, stop, mapped_base, a, n) {
        direct_write_rebar(start, mapped_base, a, n);
    }
}

#[inline]
fn for_each_outside(
    from: usize,
    to: usize,
    skip: &[(usize, usize)],
    mut f: impl FnMut(usize, usize),
) {
    let mut at = from;
    for &(a, b) in skip {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            f(at, a);
        }
        at = at.max(b);
        if at >= to {
            return;
        }
    }
    if at < to {
        f(at, to);
    }
}

/// Lock-free announcement handler when the fed graphics heap lives in ReBAR
/// `GPU_UPLOAD` VRAM.
#[inline]
pub(super) fn written(start: usize, stop: usize, from: usize, to: usize, event: Event) {
    let mapped_base = MAPPED_BASE.load(Ordering::Acquire);
    if mapped_base == 0 {
        return;
    }
    let mut kept = 0usize;
    super::cards_own_mine(|own| {
        let skip = own.unwrap_or(&[]);
        for_each_outside(from, to, skip, |a, b| {
            let n = b - a;
            put(start, stop, mapped_base, a, n);
            kept += n;
            super::count(2 * event as usize, 1);
            super::count(2 * event as usize + 1, n as u64);
        });
    });
    let passed = to - from;
    if kept < passed {
        super::count(super::REFUSED, 1);
        super::count(super::REFUSED + 1, (passed - kept) as u64);
    }
}

/// Ensures every buffered `< 256 B` write and every in-flight direct ReBAR
/// write decided before this submission has landed and drained CPU WC buffers.
pub(super) fn sync_before_submit() {
    if !in_use() {
        return;
    }
    if COALESCE_PENDING.load(Ordering::Acquire) != 0 {
        flush_all_coalesce();
    }
    DIRECT_DIRTY.store(false, Ordering::Relaxed);
    let slot = EPOCH.fetch_xor(1, Ordering::SeqCst) & 1;
    wait_in_flight(slot);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesce_buf_merges_contiguous_and_preserves_disjoint_order() {
        let mut buf = CoalesceBuf::new();
        assert!(buf.can_fit_data(100, 4));
        buf.insert_with(100, 4, |dst, len| {
            // SAFETY: test writes into local buffer slice.
            unsafe { std::ptr::copy_nonoverlapping([1u8, 2, 3, 4].as_ptr(), dst, len) };
        });
        assert!(buf.can_fit_data(104, 4));
        buf.insert_with(104, 4, |dst, len| {
            // SAFETY: test writes into local buffer slice.
            unsafe { std::ptr::copy_nonoverlapping([5u8, 6, 7, 8].as_ptr(), dst, len) };
        });
        assert_eq!(buf.run_count, 1);
        assert!(buf.can_fit_data(300, 2));
        buf.insert_with(300, 2, |dst, len| {
            // SAFETY: test writes into local buffer slice.
            unsafe { std::ptr::copy_nonoverlapping([9u8, 10].as_ptr(), dst, len) };
        });
        assert_eq!(buf.run_count, 2);
        let mut drained = Vec::new();
        buf.drain_runs(|off, bytes| drained.push((off, bytes.to_vec())));
        assert_eq!(drained, vec![(100, vec![1, 2, 3, 4, 5, 6, 7, 8]), (300, vec![9, 10])]);
    }

    /// The slots are the process's, and so one test at a time looks at them.
    static ALONE: Mutex<()> = Mutex::new(());

    #[test]
    fn neighbouring_granules_fall_on_buckets_of_their_own() {
        let mut taken = vec![false; BUCKETS];
        for granule in 5000..5000 + 16 * 1024 {
            assert!(!std::mem::replace(&mut taken[hash_granule(granule)], true), "{granule}");
        }
    }

    #[test]
    fn a_buffer_owns_no_more_granules_than_it_has_room_to_name() {
        // The most a full buffer can reach: runs that each begin and end within a granule.
        let run = COALESCE_CAP / COALESCE_MAX_RUNS;
        assert!(COALESCE_MAX_RUNS * (run / GRANULE + 2) <= COALESCE_MAX_GRANULES);
    }

    /// Two threads whose pieces alternate in one page, as those of the title's
    /// frame heap do, do not write out each other's buffers.
    #[test]
    fn threads_that_write_next_to_each_other_keep_their_buffers() {
        // As far apart as constants lie, whatever a granule is.
        const APART: usize = 256;
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let title: Vec<u8> = (0..8192usize).map(|i| i as u8).collect();
        let mut card = vec![0u8; title.len()];
        let (start, mapped) = (title.as_ptr() as usize, card.as_mut_ptr() as usize);
        let stop = start + title.len();
        let both = std::sync::Barrier::new(2);
        let kept = std::thread::scope(|s| {
            let writers = [0, 1].map(|me| {
                let both = &both;
                s.spawn(move || {
                    for piece in 0..16 {
                        both.wait();
                        put(start, stop, mapped, start + (2 * piece + me) * APART, 64);
                    }
                    both.wait();
                    COALESCE_SLOTS[my_coalesce_slot()].lock().run_count
                })
            });
            writers.map(|w| w.join().expect("a writer"))
        });
        assert_eq!(kept, [16, 16]);
        // Each thread wrote its own out as it ended.
        for piece in 0..32 {
            let at = piece * APART;
            assert_eq!(card[at..at + 64], title[at..at + 64]);
            assert!(card[at + 64..at + APART].iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn the_later_of_two_threads_bytes_stay_whoever_writes_out_last() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let title: Vec<AtomicU8> = (0..1024).map(|_| AtomicU8::new(1)).collect();
        let mut card = vec![0u8; title.len()];
        let (start, mapped) = (title.as_ptr() as usize, card.as_mut_ptr() as usize);
        let stop = start + title.len();
        let both = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                put(start, stop, mapped, start + 200, 100); // over the end of a granule
                both.wait();
                both.wait();
                flush_slot(my_coalesce_slot());
            });
            s.spawn(|| {
                both.wait();
                title.iter().for_each(|b| b.store(2, Ordering::Relaxed));
                put(start, stop, mapped, start + 280, 100);
                flush_slot(my_coalesce_slot());
                both.wait();
            });
        });
        assert!(card[200..280].iter().all(|&b| b == 1) && card[280..380].iter().all(|&b| b == 2));
    }

    /// Threads take turns at changing pieces of any size anywhere and announcing
    /// them, and write out their own buffers now and then. In the end the card
    /// has what the title has.
    #[test]
    fn whatever_threads_write_in_turn_the_card_ends_with_the_titles_bytes() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        const LEN: usize = 24 * 1024;
        let title: Vec<AtomicU8> = (0..LEN).map(|_| AtomicU8::new(0)).collect();
        let mut card = vec![0u8; LEN];
        let (start, mapped) = (title.as_ptr() as usize, card.as_mut_ptr() as usize);
        let turn = Mutex::new(0x1234_5678_9abc_def1u64);
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    for _ in 0..4000 {
                        let mut turn = turn.lock().unwrap_or_else(|e| e.into_inner());
                        let mut next = || {
                            *turn ^= *turn << 13;
                            *turn ^= *turn >> 7;
                            *turn ^= *turn << 17;
                            (*turn >> 11) as usize
                        };
                        let most = if next() % 8 == 0 { 3000 } else { 300 };
                        let n = 1 + next() % most;
                        let at = next() % (LEN - n);
                        let value = next() as u8;
                        title[at..at + n].iter().for_each(|b| b.store(value, Ordering::Relaxed));
                        put(start, start + LEN, mapped, start + at, n);
                        if next() % 50 == 0 {
                            flush_slot(my_coalesce_slot());
                        }
                    }
                });
            }
        });
        flush_all_coalesce();
        let differ = title.iter().zip(&card).filter(|(t, c)| t.load(Ordering::Relaxed) != **c).count();
        assert_eq!(differ, 0);
        assert!(OWNER.iter().all(|o| o.load(Ordering::Relaxed) == 0), "a granule is still owned");
    }
}
