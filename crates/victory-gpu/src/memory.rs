//! Title memory by address, for translated shaders that read and write
//! through raw 40-bit addresses (`victory_shader::emit::SLOT_MEMORY`: the
//! console's ray-tracing structure builder and the programs that walk its
//! structures; the structures themselves lie in plain title memory, in no
//! buffer object).
//!
//! A 64 KiB page in a title buffer that holds all of it is in that buffer's
//! copy ([`crate::shadow`]), which every other access uses. A page outside
//! buffers has a page of its own in an **arena**: memory of ours with a copy
//! on the card ([`crate::shadow::by_address`]). The streamed structures lie
//! anywhere between other data (6.6 GB of title memory in 4 MiB windows, run
//! light-1; 8 GB in windows of 256 KiB, light-2), so a page is what is kept.
//!
//! This module keeps what a shader needs to find the pages:
//!
//! - the **directory**: per 64 KiB page of title address space the number
//!   of the copy that holds the page (0: none) and the page's byte offset
//!   in it; one for all lists, entries only ever go from empty to filled.
//!   The CPU writes it in memory of its own and shaders read a copy of that
//!   on the card, brought up to date as title memory is (over the bus, every
//!   step of every ray waited for it);
//! - per view heap a run of slots with a raw unordered access view of each
//!   numbered copy (slot 0 of the run: a null view, for pages without a
//!   copy);
//! - the **faults**: the page numbers shaders found empty, read back here
//!   once a frame, so the pages are there from the next frame on. A pointer a
//!   shader takes out of memory cannot be known before it runs.
//!
//! **A page that is not there when a shader touches it is a lost access**:
//! the read gives 0, the store is dropped, and the fault note only helps
//! the next frame. For the structure builder that is the same as a dropped
//! stage, so before one of its dispatches the host makes ready what it can
//! see the dispatch name:
//!
//! - 256 KiB from each root view outside buffers, and where title memory has a
//!   packed ("dehydrated") structure there, all of it: the title ships its
//!   structures packed, and the builder's rehydration stages unpack each in
//!   place once it is streamed in;
//! - 4 MiB from each unordered access view outside buffers (structures built);
//! - the page of each pair of root constants that is a title address and of
//!   each root constant that is one in 256-byte units;
//! - the first page of every structure a list's upload memory names
//!   (a top-level build's instances).
//!
//! **What comes back to title memory**: what the builder stores in title
//! buffers of at most [`BACK`] bytes it names (the sizes the title reads to
//! make a structure smaller). Structures and scratch memory stay on the card
//! (the first whole run of the builder wrote garbage over the title's
//! objects). So an arena's page is the only place a structure is whole, and
//! title memory must not go over it: of a page the title wrote only the
//! dwords that changed since they were last taken go up. A packed structure
//! goes up whole when the builder comes to it, whatever is known of it: the
//! same bytes streamed in again do not differ from those last taken, and the
//! card holds them unpacked (run light-3: a quarter of the structures
//! unpacked a second time, into garbage all over their neighbours).
//!
//! **Stores are bounded**: a structure the builder misreads makes it store
//! anywhere. Pages of title buffers take its stores only once one of its
//! dispatches was given that buffer as an unordered access view (its scratch
//! memory, its results); what else a store reaches is an arena's.
//!
//! A packed structure is gone when title memory has no header of it any more
//! (looked at over [`SWEEP`] frames); the pages it alone has are given back.
//!
//! Pages taken by a fault are kept under a byte budget
//! (`VICTORY_RT_FAULT_MB`): the oldest that no structure owns and no shader
//! has looked at lately go back first, so later faults can still be mapped.
//! `VICTORY_RT_FAULT_KEEP=0` keeps the old, once-only budget.
//!
//! shortcut: a page held for anything else is kept for the rest of the run.
//! shortcut: pages a list does not name are looked at again in turn, over
//! [`SWEEP`] frames.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY};
use windows::Win32::Graphics::Direct3D12::*;

use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::shadow::Shadow;

/// Copies that can be numbered (the run of heap slots is one longer).
const COPIES: u32 = (1 << 12) - 1;
/// A directory page.
const PAGE: u64 = 1 << 16;
/// An arena's bytes.
const ARENA: u64 = 64 << 20;
/// What is compared at a time.
const PIECE: usize = 4096;
/// Pages held, at most (3 GiB).
const MOST: usize = 3 << 14;
/// High-water mark (93.75% of [`MOST`]) where bounded LRU eviction begins
/// reclaiming non-pinned arena pages before hitting the hard ceiling.
const EVICT_HIGH_WATER: usize = (MOST * 15) / 16;
/// Maximum number of non-pinned arena pages evicted in one bounded pass.
const EVICT_BATCH: usize = 256;
/// Pages of title memory with small title buffers in them, at most.
const WINDOWS: usize = 512;
/// The biggest packed structure taken for one.
const PACKED: u64 = 64 << 20;
/// For so many frames what a page holds may still be on its way.
const YOUNG: u64 = 4;
/// Free pages there are, at least, when a list is recorded.
const SPARE: usize = 1024;
/// A packed structure not named for so many frames is another one.
const AGAIN: u64 = 8;
/// From a root view; from one that is written (a structure being built).
const VIEW: u64 = 256 << 10;
const BUILT: u64 = 4 << 20;
/// The biggest title buffer whose builder results come back.
const BACK: u64 = 256 << 10;
/// Pages taken from the faults in one frame, at most: a ray in a structure
/// that is not right goes anywhere.
const FAULTS: usize = 128;
/// The once-only budget, when recycling is switched off.
const FAULTS_ALL: usize = 2048;
/// Frames over which every page is looked at once.
const SWEEP: usize = 128;
/// The faulted pages' budget in MiB when none is given.
const FAULT_MB: u64 = 1024;

/// The number of pages `VICTORY_RT_FAULT_MB` asks for (1024 MiB by default).
fn fault_pages(value: Option<&str>) -> usize {
    let mb = value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(FAULT_MB);
    (mb.saturating_mul(1 << 20) / PAGE) as usize
}

fn fault_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| fault_pages(std::env::var("VICTORY_RT_FAULT_MB").ok().as_deref()))
}

/// Whether faulted pages are recycled under a budget. `=0` keeps the old,
/// once-only budget ([`FAULTS_ALL`]).
fn recycle_faults(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

fn fault_recycle() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| recycle_faults(std::env::var("VICTORY_RT_FAULT_KEEP").ok().as_deref()))
}

/// Frames of silence required before an unreferenced non-arena numbered copy
/// (`Arc::strong_count == 1`) is reclaimed (`gamingwithhomie/larp` 4778214, GPL-3.0-or-later).
const ORPHAN_IDLE_FRAMES: u64 = 8;

/// Number of orphaned copies reclaimed since startup, and their total byte span.
static ORPHANS_RECLAIMED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[inline]
fn is_orphan_copy(is_arena: bool, strong_count: usize, used_frame: u64, now_frame: u64) -> bool {
    !is_arena && strong_count == 1 && used_frame.saturating_add(ORPHAN_IDLE_FRAMES) <= now_frame
}

fn memory_orphans_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_ORPHANS").is_none_or(|v| v != "0"))
}

struct NumberedCopy {
    shadow: Arc<Shadow>,
    key: usize,
    used_frame: u64,
    is_arena: bool,
}

/// Retires reclaimed `Arc<Shadow>` instances outside `MEMORY` mutex scope so
/// `Shadow::drop` runs only after any in-flight GPU submission completes.
struct RetireCopiesOnDrop(Vec<Arc<Shadow>>);

impl Drop for RetireCopiesOnDrop {
    fn drop(&mut self) {
        for shadow in self.0.drain(..) {
            crate::host::retire(shadow);
        }
    }
}

/// What a draw or dispatch does with title memory by address.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Use {
    Reads,
    /// Stores by address, as the structure builder; `back`: its results in
    /// small title buffers come back.
    Builds { back: bool },
}

/// A page of title memory in an arena.
struct Held {
    /// Where in the arena's memory, and the arena's place in `copies`.
    at: usize,
    copy: usize,
    /// The write-watch asking after which it was last taken (0: never).
    taken: u64,
    /// The frame it was last looked at in, and the one it came in.
    looked: u64,
    born: u64,
    /// Packed structures that have bytes in it, and whether it is held for
    /// them alone.
    owners: u32,
    theirs: bool,
    /// Incremented whenever the page's arena bytes are updated ([`Memory::bring`],
    /// [`Memory::take`], [`Memory::apply_look_again`]) so an off-lock sweep
    /// never overwrites fresher data.
    generation: u64,
}

/// A packed structure the builder came to.
struct Packed {
    /// The frame it last did.
    frame: u64,
    len: u64,
    /// Its first two dwords in title memory.
    header: u64,
}

struct Memory {
    /// The CPU's entries (number, offset), and the copy shaders read.
    directory: (*mut u32, Arc<Shadow>),
    faults: (ID3D12Resource, *mut u32, u64),
    /// Copy `n` (1-based in directory) is `copies[n - 1]`.
    copies: Vec<Option<NumberedCopy>>,
    /// Monotonic epoch stamped per slot whenever `copies[i]` is assigned or reclaimed.
    slot_epochs: Vec<usize>,
    /// Reusable 0-based indices into `copies` freed by [`Self::reclaim_orphans`].
    free_numbers: Vec<usize>,
    /// Number of currently occupied `Some(_)` slots in `copies`.
    live_copies: usize,
    /// Monotonic version incremented whenever any `copies` slot changes.
    copies_epoch: usize,
    /// Places of title buffers' copies among `copies`.
    numbers: HashMap<usize, usize>,
    /// Arenas: place in `copies`, address.
    arenas: Vec<(usize, usize)>,
    /// By title page.
    pages: HashMap<u64, Held>,
    /// Their numbers in the order they came, and where the sweep is.
    order: Vec<u64>,
    sweep: usize,
    /// Windows of title memory itself ([`Memory::map`]).
    windows: usize,
    /// Packed structures the builder came to: the frame it last did.
    packed: HashMap<u64, Packed>,
    /// Their addresses in the order they came, and where the sweep is.
    packed_order: Vec<u64>,
    packed_sweep: usize,
    /// Places of pages that are free: the copy, the address in the arena.
    free: Vec<(usize, usize)>,
    /// Freed arena pages waiting for in-flight GPU submissions to finish before reuse:
    /// `(retired_at_submission, copy, address)`.
    retiring: std::collections::VecDeque<(u64, usize, usize)>,
    /// Copies of title buffers the builder may store in.
    open: std::collections::HashSet<usize>,
    /// Pages still held after a fault.
    fault_held: Faults,
    /// Per host view heap (by address): the first slot of its run, and the
    /// `copies_epoch` last mirrored into that run.
    heaps: HashMap<usize, (u32, usize)>,
    /// The frame the faults were last read in.
    frame: u64,
    /// Monotonic stamp assigned on every page hold or arena byte update so an
    /// off-lock sweep detects release + re-map ABA as well as concurrent writes.
    next_generation: u64,
    /// Pages asked for this frame that are not the title's memory.
    refused: std::collections::HashSet<u64>,
    stats: Stats,
    #[cfg(feature = "diagnostics")]
    dump: dump::Dump,
    #[cfg(feature = "diagnostics")]
    trace: trace::Trace,
}

/// Since the last report.
#[derive(Default)]
struct Stats {
    from: Option<(std::time::Instant, u64)>,
    faults: u64,
    unknown: u64,
    back: u64,
    /// Pages looked at, bytes that changed, packed structures sent.
    looked: u64,
    changed: u64,
    packed: u64,
    packed_bytes: u64,
    gone: u64,
    /// Pages that came for an address in constants, a written view, another
    /// view, a structure named in upload memory.
    came: [u64; 4],
    micros: u64,
    /// Looks put off while another asking held the range (VICTORY_MEMORY_NO_WAIT).
    put_off: u64,
    /// Of `micros`, in the write watch's answer.
    asked: u64,
}

/// Pages taken from faults and still held. The order is only a hint: a page
/// given back with its packed structure leaves a stale entry, and one that is
/// protected goes to the back for the next pass.
#[derive(Default)]
struct Faults {
    live: HashSet<u64>,
    order: VecDeque<u64>,
}

impl Faults {
    fn add(&mut self, page: u64) {
        if self.live.insert(page) {
            self.order.push_back(page);
        }
    }

    fn forgot(&mut self, page: u64) {
        self.live.remove(&page);
    }

    fn len(&self) -> usize {
        self.live.len()
    }

    /// The oldest pages to let go while over `limit`, leaving the protected
    /// ones in the ring. Each page is looked at at most once per call.
    fn retire(&mut self, limit: usize, mut protected: impl FnMut(u64) -> bool) -> Vec<u64> {
        let mut gone = Vec::new();
        for _ in 0..self.order.len() {
            if self.live.len() <= limit {
                break;
            }
            let Some(page) = self.order.pop_front() else { break };
            if !self.live.contains(&page) {
                continue;
            }
            if protected(page) {
                self.order.push_back(page);
                continue;
            }
            self.live.remove(&page);
            gone.push(page);
        }
        gone
    }
}

// SAFETY: the mappings are of memory the struct owns; all access is under
// the mutex.
unsafe impl Send for Memory {}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// Nanoseconds threads waited for [`MEMORY`] and held it, summed, since the
/// last report.
static WAITED: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);

/// [`MEMORY`] taken, timed.
struct Taken(std::sync::MutexGuard<'static, Option<Memory>>, std::time::Instant);

fn take() -> Taken {
    let guard = match MEMORY.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let asked = std::time::Instant::now();
            let _waited = timing::Timed::new(&timing::WAIT);
            let guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
            WAITED.fetch_add(asked.elapsed().as_nanos() as u64, Relaxed);
            guard
        }
    };
    Taken(guard, std::time::Instant::now())
}

impl Drop for Taken {
    fn drop(&mut self) {
        HELD.fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}

impl std::ops::Deref for Taken {
    type Target = Option<Memory>;
    fn deref(&self) -> &Option<Memory> {
        &self.0
    }
}

impl std::ops::DerefMut for Taken {
    fn deref_mut(&mut self) -> &mut Option<Memory> {
        &mut self.0
    }
}

/// Timings for the "title memory by address" line, taken (swapped to 0) when
/// it is written: calls of [`ready`] and the nanoseconds in them; the calls
/// that found [`MEMORY`] locked and the nanoseconds they waited for it (the
/// clock is read for the wait only when the lock is not free at once); the
/// arenas tried ([`Memory::another`] past its once-a-frame refusal) and their
/// nanoseconds; the deferred [`Memory::land`] calls at submissions, with
/// their own wait for the lock, and their nanoseconds; the
/// [`Memory::bring_up`] calls (refreshes of every copy recorded into a list)
/// and their nanoseconds.
mod timing {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub(super) static READY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    pub(super) static WAIT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    pub(super) static ANOTHER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    pub(super) static LAND: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    pub(super) static BRING_UP: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

    /// Counts a call into `what` and its nanoseconds when it is dropped.
    pub(super) struct Timed(&'static [AtomicU64; 2], std::time::Instant);

    impl Timed {
        pub(super) fn new(what: &'static [AtomicU64; 2]) -> Timed {
            Timed(what, std::time::Instant::now())
        }
    }

    impl Drop for Timed {
        fn drop(&mut self) {
            self.0[0].fetch_add(1, Relaxed);
            self.0[1].fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
        }
    }

    /// `(calls, nanoseconds)` of `what` since it was last taken.
    pub(super) fn take(what: &[AtomicU64; 2]) -> (u64, u64) {
        (what[0].swap(0, Relaxed), what[1].swap(0, Relaxed))
    }
}

/// [`MEMORY`], locked; the wait counted in [`timing::WAIT`] when it was not
/// free at once.
#[allow(dead_code)]
fn lock_memory() -> std::sync::MutexGuard<'static, Option<Memory>> {
    match MEMORY.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let _waited = timing::Timed::new(&timing::WAIT);
            MEMORY.lock().unwrap_or_else(|e| e.into_inner())
        }
    }
}

/// Per-list deduplication keys for [`ready`].
const READ: usize = usize::MAX - 0x6d;

#[inline]
fn named_key(kind: usize, at: u64) -> usize {
    usize::MAX - (kind << 26) - (at / PAGE) as usize
}

#[inline]
fn land_key(at: u64) -> usize {
    usize::MAX - (3 << 33) - (at >> 8) as usize
}

#[inline]
fn written_key(at: u64) -> usize {
    usize::MAX - (4 << 33) - (at >> 2 & 0x7FFF_FFFF) as usize
}

#[inline]
fn small_key(start: u64) -> usize {
    usize::MAX - (5 << 33) - (start >> 2 & 0x7FFF_FFFF) as usize
}

#[inline]
fn bring_up_key(copies: usize) -> usize {
    usize::MAX - (6 << 33) - copies
}

/// Per-list deduplication surface used by [`prefilter_dispatch`] and
/// [`ReadyFastState::try_ready`].
trait ListTracker {
    fn first_use(&self, key: usize) -> bool;
    fn used(&self, key: usize) -> bool;
}

impl ListTracker for HostList {
    #[inline]
    fn first_use(&self, key: usize) -> bool {
        HostList::first_use(self, key)
    }

    #[inline]
    fn used(&self, key: usize) -> bool {
        HostList::used(self, key)
    }
}

/// Constant GPU virtual addresses of the initialized [`Memory`] instance.
#[derive(Clone, Copy)]
struct FixedState {
    directory_gpu: u64,
    faults_gpu: u64,
}

/// Lock-free / read-mostly snapshot of [`Memory`] hot-path metadata so steady-state
/// calls to [`ready`] avoid acquiring the global [`MEMORY`] mutex.
///
/// Every mutator (`set_frame`, `set_copies_len`, `set_page_counts`, `set_heap_run`,
/// `remove_heap_run`) runs while holding [`MEMORY`].
struct ReadyFastState {
    fixed: OnceLock<FixedState>,
    current_frame: AtomicU64,
    copies_len: AtomicUsize,
    free_pages: AtomicUsize,
    total_pages: AtomicUsize,
    another_failed_frame: AtomicU64,
    uses: [AtomicU64; 2],
    /// Mirror of `Memory::heaps`: `(heap_key, base, synced_epoch)`.
    /// Typically 1-4 live heaps, so a small linear `Vec` under an `RwLock`
    /// avoids hashing and fits in a single cache line.
    heap_runs: RwLock<Vec<(usize, u32, usize)>>,
}

impl ReadyFastState {
    const fn new() -> Self {
        Self {
            fixed: OnceLock::new(),
            current_frame: AtomicU64::new(u64::MAX),
            copies_len: AtomicUsize::new(0),
            free_pages: AtomicUsize::new(0),
            total_pages: AtomicUsize::new(0),
            another_failed_frame: AtomicU64::new(u64::MAX),
            uses: [const { AtomicU64::new(0) }; 2],
            heap_runs: RwLock::new(Vec::new()),
        }
    }

    fn fixed(&self) -> Option<&FixedState> {
        self.fixed.get()
    }

    fn set_fixed(&self, directory_gpu: u64, faults_gpu: u64) {
        let _ = self.fixed.set(FixedState { directory_gpu, faults_gpu });
    }

    fn set_frame(&self, frame: u64) {
        self.current_frame.store(frame, Release);
    }

    fn set_copies_len(&self, len: usize) {
        self.copies_len.store(len, Release);
    }

    fn set_page_counts(&self, free: usize, total: usize) {
        self.free_pages.store(free, Relaxed);
        self.total_pages.store(total, Relaxed);
    }

    fn set_heap_run(&self, key: usize, base: u32, made: usize) {
        let mut runs = self.heap_runs.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = runs.iter_mut().find(|e| e.0 == key) {
            *entry = (key, base, made);
        } else {
            runs.push((key, base, made));
        }
    }

    fn remove_heap_run(&self, key: usize) {
        let mut runs = self.heap_runs.write().unwrap_or_else(|e| e.into_inner());
        runs.retain(|e| e.0 != key);
    }

    fn note_use(&self, builds: bool) {
        self.uses[usize::from(builds)].fetch_add(1, Relaxed);
    }

    fn take_uses(&self) -> [u64; 2] {
        [self.uses[0].swap(0, Relaxed), self.uses[1].swap(0, Relaxed)]
    }

    /// Steady-state fast path for [`ready`] when `prefilter_dispatch` produced
    /// zero new work for this list. Returns `Some(Ready)` without touching
    /// [`MEMORY`] if the frame, spare-page reserve, heap UAV run, and list
    /// refresh state are all already up to date.
    fn try_ready(
        &self,
        frame: u64,
        builds: bool,
        heap_key: usize,
        list: &impl ListTracker,
        diagnostics_on: bool,
    ) -> Option<Ready> {
        let fixed = self.fixed()?;
        if diagnostics_on || self.current_frame.load(Acquire) != frame {
            return None;
        }
        if builds
            && self.free_pages.load(Relaxed) < SPARE
            && self.total_pages.load(Relaxed) < MOST
            && self.another_failed_frame.load(Relaxed) != frame
        {
            return None;
        }
        if !list.used(READ) {
            return None;
        }
        let (base, made) = {
            let runs = self.heap_runs.read().unwrap_or_else(|e| e.into_inner());
            runs.iter()
                .find(|&&(k, _, _)| k == heap_key)
                .map(|&(_, base, made)| (base, made))?
        };
        let copies_len = self.copies_len.load(Acquire);
        if made != copies_len || !list.used(bring_up_key(copies_len)) {
            return None;
        }
        self.note_use(builds);
        Some(Ready {
            directory: fixed.directory_gpu,
            faults: fixed.faults_gpu,
            base,
        })
    }
}

static FAST: ReadyFastState = ReadyFastState::new();

#[cfg(feature = "diagnostics")]
fn diagnostics_active() -> bool {
    trace::on() || dump::folder().is_some()
}

#[cfg(not(feature = "diagnostics"))]
#[inline]
fn diagnostics_active() -> bool {
    false
}

/// Whether the per-page `named(2, at)` pass should run for an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named2 {
    Skip,
    Run,
    /// Deferred until inside `MEMORY` because `do_land` on this address (or an
    /// earlier address on the same 64 KiB page in the same slice) may detect a
    /// packed structure and short-circuit `named(2, at)`.
    CheckIfNotPacked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AddrWork {
    at: u64,
    in_buf: Option<(u64, u64)>,
    do_land: bool,
    do_written: bool,
    do_small: bool,
    named2: Named2,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct DispatchPlan {
    constants: Vec<u64>,
    addresses: Vec<AddrWork>,
}

impl DispatchPlan {
    fn is_empty(&self) -> bool {
        self.constants.is_empty() && self.addresses.is_empty()
    }
}

/// Runs list-local deduplication and `shadow::in_buffer` resolution outside
/// [`MEMORY`], returning only the work that actually needs the global state.
fn prefilter_dispatch(
    list: &impl ListTracker,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    in_buffer: impl Fn(u64) -> Option<(u64, u64)>,
) -> DispatchPlan {
    let builds = use_ != Use::Reads;
    let mut plan = DispatchPlan::default();
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0x1F).contains(&high)
            && c >= 0x1_0000
        {
            let at = u64::from(c) | u64::from(high) << 32;
            if list.first_use(named_key(1, at)) {
                plan.constants.push(at);
            }
        }
        if builds && (0x0100_0000..0x2000_0000).contains(&c) {
            let at = u64::from(c) << 8;
            if list.first_use(named_key(1, at)) {
                plan.constants.push(at);
            }
        }
    }
    for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
        let land_hit = builds && list.first_use(land_key(at));
        let written_hit = builds && written.contains(&at) && list.first_use(written_key(at));
        let pending_same_page = plan
            .addresses
            .iter()
            .any(|w| w.named2 == Named2::CheckIfNotPacked && w.at / PAGE == at / PAGE);
        if land_hit {
            let in_buf = in_buffer(at);
            if in_buf.is_none() {
                let named2 = if !pending_same_page && list.used(named_key(2, at)) {
                    Named2::Skip
                } else {
                    Named2::CheckIfNotPacked
                };
                plan.addresses.push(AddrWork {
                    at,
                    in_buf: None,
                    do_land: true,
                    do_written: written_hit,
                    do_small: false,
                    named2,
                });
                continue;
            }
            let named2 = if pending_same_page {
                Named2::CheckIfNotPacked
            } else if list.first_use(named_key(2, at)) {
                Named2::Run
            } else {
                Named2::Skip
            };
            if !written_hit && named2 == Named2::Skip {
                continue;
            }
            let do_small = written_hit
                && use_ == (Use::Builds { back: true })
                && in_buf.is_some_and(|(start, len)| len <= BACK && list.first_use(small_key(start)));
            plan.addresses.push(AddrWork {
                at,
                in_buf,
                do_land: false,
                do_written: written_hit,
                do_small,
                named2,
            });
        } else {
            let named2 = if pending_same_page {
                Named2::CheckIfNotPacked
            } else if list.first_use(named_key(2, at)) {
                Named2::Run
            } else {
                Named2::Skip
            };
            if !written_hit && named2 == Named2::Skip {
                continue;
            }
            let in_buf = in_buffer(at);
            let do_small = written_hit
                && use_ == (Use::Builds { back: true })
                && in_buf.is_some_and(|(start, len)| len <= BACK && list.first_use(small_key(start)));
            plan.addresses.push(AddrWork {
                at,
                in_buf,
                do_land: false,
                do_written: written_hit,
                do_small,
                named2,
            });
        }
    }
    plan
}

/// What a draw binds.
pub(crate) struct Ready {
    pub(crate) directory: u64,
    pub(crate) faults: u64,
    /// The view heap slot of the null view; copy `n`'s view is `n` further.
    pub(crate) base: u32,
}

impl Memory {
    fn new() -> Option<Memory> {
        let host = host()?;
        let bytes = u64::from(MEMORY_PAGES) * 8;
        // Zeroed, and watched for writes as the title's memory is.
        let entries = crate::upload::reserve(bytes as usize)?;
        let directory = crate::shadow::by_address(entries as u64, bytes)?;
        // Ours alone to write ([`fill`]): its writes are told, not asked for.
        crate::watch::own(entries, bytes as usize);
        crate::host::name(&directory.buffer, || "title memory by address: directory".into());
        let (faults, data) = host.shared_buffer(u64::from(MEMORY_FAULTS) * 4)?;
        crate::host::name(&faults, || "title memory by address: faults".into());
        // SAFETY: a fresh mapping of at least that many bytes.
        unsafe { std::ptr::write_bytes(data, 0, MEMORY_FAULTS as usize * 4) };
        // SAFETY: a live buffer.
        let gpu = unsafe { faults.GetGPUVirtualAddress() };
        FAST.set_fixed(directory.gpu(directory.span().0), gpu);
        tracing::info!("title memory by address: a shader reads or writes through raw addresses");
        Some(Memory {
            directory: (entries as *mut u32, directory),
            faults: (faults, data.cast::<u32>(), gpu),
            copies: Vec::new(),
            slot_epochs: Vec::new(),
            free_numbers: Vec::new(),
            live_copies: 0,
            copies_epoch: 0,
            numbers: HashMap::new(),
            arenas: Vec::new(),
            pages: HashMap::new(),
            order: Vec::new(),
            sweep: 0,
            windows: 0,
            packed: HashMap::new(),
            packed_order: Vec::new(),
            packed_sweep: 0,
            free: Vec::new(),
            retiring: std::collections::VecDeque::new(),
            open: Default::default(),
            fault_held: Faults::default(),
            heaps: HashMap::new(),
            frame: u64::MAX,
            next_generation: 0,
            refused: Default::default(),
            stats: Stats::default(),
            #[cfg(feature = "diagnostics")]
            dump: Default::default(),
            #[cfg(feature = "diagnostics")]
            trace: Default::default(),
        })
    }

    /// The directory's entry of `page`.
    fn entry(&self, page: u64) -> *mut u32 {
        debug_assert!(page < u64::from(MEMORY_PAGES));
        // SAFETY: inside the directory.
        unsafe { self.directory.0.add(page as usize * 2) }
    }

    /// The place in `copies` of the copy that holds `page`, if one does.
    fn copy_of(&self, page: u64) -> Option<usize> {
        if page >= u64::from(MEMORY_PAGES) {
            return None;
        }
        // SAFETY: an entry of the directory.
        ((unsafe { self.entry(page).read() } & !MEMORY_READ_ONLY) as usize).checked_sub(1)
    }

    /// Whether `page` can be given a place: in the directory, not turned down
    /// this frame, and the title's GPU memory. (A shader's pointer, or a
    /// constant taken for an address, may be anything.)
    fn possible(&mut self, page: u64) -> bool {
        // Not the last entry: addresses past the directory read it, and it
        // stays empty.
        if page < 0x1_0000 || page >= u64::from(MEMORY_PAGES) - 1 || self.refused.contains(&page) {
            return false;
        }
        let at = (page * PAGE) as usize;
        let ours = crate::texture::committed(at as *const u8, PAGE as usize)
            && crate::watch::writes(at, at + PAGE as usize, true).is_some();
        if !ours {
            self.refused.insert(page);
            self.stats.unknown += 1;
        }
        ours
    }

    #[inline]
    fn copy_shadow(&self, n: usize) -> Option<&Arc<Shadow>> {
        self.copies.get(n).and_then(Option::as_ref).map(|c| &c.shadow)
    }

    #[inline]
    fn touch_copy(&mut self, n: usize) {
        let frame = self.frame;
        if let Some(Some(c)) = self.copies.get_mut(n) {
            c.used_frame = frame;
        }
    }

    /// Gives a copy a number, if one is left.
    fn number(&mut self, shadow: Arc<Shadow>, is_arena: bool) -> Option<usize> {
        let key = Arc::as_ptr(&shadow) as usize;
        if let Some(&n) = self.numbers.get(&key) {
            self.touch_copy(n);
            return Some(n);
        }
        if self.live_copies >= COPIES as usize {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(COPIES, "title memory by address: no number left for another copy; its pages read zeros"));
            return None;
        }
        // SAFETY: a live buffer.
        let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
        if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
            return None;
        }
        self.copies_epoch += 1;
        let epoch = self.copies_epoch;
        let entry = NumberedCopy {
            shadow,
            key,
            used_frame: self.frame,
            is_arena,
        };
        let n = if let Some(n) = self.free_numbers.pop() {
            self.copies[n] = Some(entry);
            self.slot_epochs[n] = epoch;
            n
        } else {
            let n = self.copies.len();
            self.copies.push(Some(entry));
            self.slot_epochs.push(epoch);
            n
        };
        self.live_copies += 1;
        self.numbers.insert(key, n);
        FAST.set_copies_len(self.copies_epoch);
        Some(n)
    }

    /// Reclaims numbered non-arena copies held solely by `self.copies` (`Arc::strong_count == 1`)
    /// after [`ORPHAN_IDLE_FRAMES`] idle frames (`gamingwithhomie/larp` 4778214, GPL-3.0-or-later).
    fn reclaim_orphans(&mut self) -> Vec<Arc<Shadow>> {
        let now = self.frame;
        let victims: Vec<usize> = self
            .copies
            .iter()
            .enumerate()
            .filter_map(|(n, slot)| {
                let c = slot.as_ref()?;
                is_orphan_copy(c.is_arena, Arc::strong_count(&c.shadow), c.used_frame, now)
                    .then_some(n)
            })
            .collect();
        if victims.is_empty() {
            return Vec::new();
        }
        self.copies_epoch += 1;
        let epoch = self.copies_epoch;
        let max_page = u64::from(MEMORY_PAGES) - 1;
        let mut reclaimed = Vec::with_capacity(victims.len());
        let mut reclaimed_bytes = 0u64;
        for n in victims {
            let Some(c) = self.copies.get_mut(n).and_then(Option::take) else {
                continue;
            };
            self.slot_epochs[n] = epoch;
            self.live_copies = self.live_copies.saturating_sub(1);
            self.numbers.remove(&c.key);
            self.open.remove(&n);
            self.free_numbers.push(n);
            let (first, len) = c.shadow.span();
            let start_page = first / PAGE;
            let end_page = first.saturating_add(len).div_ceil(PAGE).min(max_page);
            for page in start_page..end_page {
                if self.copy_of(page) == Some(n) {
                    // SAFETY: an 8-byte entry of the directory, under the mutex.
                    unsafe { clear_directory_entry(self.entry(page)) };
                }
            }
            reclaimed_bytes = reclaimed_bytes.saturating_add(len);
            reclaimed.push(c.shadow);
        }
        if !reclaimed.is_empty() {
            FAST.set_copies_len(self.copies_epoch);
            ORPHANS_RECLAIMED[0].fetch_add(reclaimed.len() as u64, Relaxed);
            ORPHANS_RECLAIMED[1].fetch_add(reclaimed_bytes, Relaxed);
        }
        reclaimed
    }

    fn sync_page_counts(&self) {
        FAST.set_page_counts(self.free.len(), self.pages.len() + self.free.len());
    }

    /// Gives `page` a place, if it has none and the memory is the title's;
    /// whether it has one then.
    fn map(&mut self, page: u64) -> bool {
        if let Some(n) = self.copy_of(page) {
            self.touch_copy(n);
            return true;
        }
        if !self.possible(page) {
            return false;
        }
        let start = page * PAGE;
        if crate::shadow::in_buffer(start, PAGE).is_some() {
            let Some(shadow) = crate::shadow::find(start, PAGE) else {
                return false;
            };
            let fresh = !self.numbers.contains_key(&(Arc::as_ptr(&shadow) as usize));
            let Some(n) = self.number(shadow.clone(), false) else {
                return false;
            };
            // Every page the copy holds whole, not only the one asked for.
            // shortcut: a page of a title buffer inside this one that has a
            // copy of its own is given this copy too.
            if fresh {
                let (first, len) = shadow.span();
                let mut at = first.next_multiple_of(PAGE);
                while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                    let entry = self.entry(at / PAGE);
                    // SAFETY: an entry of the directory.
                    if unsafe { entry.read() } == 0 {
                        close(entry, n, at - first);
                    }
                    at += PAGE;
                }
            }
            // SAFETY: as above.
            if unsafe { self.entry(page).read() } == 0 {
                close(self.entry(page), n, start - shadow.span().0);
            }
            return true;
        }
        // Small title buffers in it: what the builder stores in them comes
        // back, so title memory itself.
        if self.windows < WINDOWS && crate::shadow::small_buffer_in(start, PAGE, BACK) {
            if let Some(shadow) = crate::shadow::by_address(start, PAGE)
                && let Some(n) = self.number(shadow, false)
            {
                self.windows += 1;
                fill(self.entry(page), n, 0);
                return true;
            }
            return false;
        }
        self.reclaim_retired();
        if self.pages.len() >= EVICT_HIGH_WATER {
            self.evict_lru_bounded(EVICT_BATCH);
        }
        if self.pages.len() >= MOST {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(MOST, "title memory by address: no more pages are taken; others read zeros"));
            return false;
        }
        if let Some((copy, at)) = self.free.pop() {
            self.hold(page, at, copy);
            return true;
        }
        if !self.another() {
            return false;
        }
        let Some((copy, at)) = self.free.pop() else {
            return false;
        };
        self.hold(page, at, copy);
        true
    }

    /// Another arena's pages.
    ///
    /// After one that could not be made, no other is tried before
    /// the next frame. `ready` asks for one at every dispatch of the builder
    /// while the spares are low (thousands a frame); once the reservation
    /// failed every ask searched the address range again under this lock,
    /// and frames took 30 s until the title's watchdog ended the run (RTX
    /// 4090, 11-27: 19 arenas for minutes, the recording threads 70 % in
    /// the kernel under `upload::reserve`). A reservation whose copy could
    /// not be made is given back, not left behind.
    fn another(&mut self) -> bool {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static WHY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
        let frame = crate::frame::current();
        if FAST.another_failed_frame.load(Relaxed) == frame {
            return false;
        }
        let _timed = timing::Timed::new(&timing::ANOTHER);
        let arenas = self.arenas.len();
        let failed = |why: usize| {
            FAST.another_failed_frame.store(frame, Relaxed);
            let n = WHY[why].fetch_add(1, Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!(
                    arenas,
                    times = n,
                    "title memory by address: no other arena ({}); none tried again this frame",
                    ["the address range has no room for one", "its copy could not be made"][why]
                );
            }
        };
        let Some(at) = crate::upload::reserve(ARENA as usize) else {
            failed(0);
            return false;
        };
        // Written here alone ([`Memory::bring`], [`Memory::take`]), and every
        // write told: the kernel is not asked about 64 MiB for each list
        // that brings the arenas up to date.
        crate::watch::own(at, ARENA as usize);
        let Some(n) = crate::shadow::by_address(at as u64, ARENA).and_then(|s| self.number(s, true)) else {
            failed(1);
            crate::watch::disown(at);
            // SAFETY: the reservation just made, which nothing else knows of.
            unsafe {
                windows_sys::Win32::System::Memory::VirtualFree(at as *mut _, 0, windows_sys::Win32::System::Memory::MEM_RELEASE)
            };
            return false;
        };
        self.arenas.push((n, at));
        // The lowest first.
        self.free.extend((0..(ARENA / PAGE) as usize).rev().map(|i| (n, at + i * PAGE as usize)));
        self.sync_page_counts();
        true
    }

    /// `page` is held at `at` in the arena that is `copy`.
    fn hold(&mut self, page: u64, at: usize, copy: usize) {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.pages.insert(
            page,
            Held {
                at,
                copy,
                taken: 0,
                looked: u64::MAX,
                born: self.frame,
                owners: 0,
                theirs: false,
                generation: self.next_generation,
            },
        );
        self.order.push(page);
        if let Some(shadow) = self.copy_shadow(copy) {
            fill(self.entry(page), copy, at as u64 - shadow.span().0);
        }
        self.sync_page_counts();
    }

    /// Returns arena pages whose in-flight GPU submissions have completed to `self.free`.
    fn reclaim_retired(&mut self) {
        let finished = crate::host::submissions().1;
        let mut reclaimed = false;
        while let Some(&(submitted, copy, at)) = self.retiring.front() {
            if submitted > finished {
                break;
            }
            self.retiring.pop_front();
            self.free.push((copy, at));
            reclaimed = true;
        }
        if reclaimed {
            self.sync_page_counts();
        }
    }

    /// Give `page`'s arena place back and clear its directory entry, retiring it
    /// until in-flight GPU submissions finish.
    fn release(&mut self, page: u64) {
        self.fault_held.forgot(page);
        let Some(held) = self.pages.remove(&page) else { return };
        let retired_at = crate::host::submissions().0 + crate::queue::queued();
        self.retiring.push_back((retired_at, held.copy, held.at));
        let entry = self.entry(page);
        // SAFETY: an 8-byte entry of the directory, under the mutex.
        unsafe { clear_directory_entry(entry) };
        self.sync_page_counts();
    }

    /// Evicts up to `max_evict` (capped at [`EVICT_BATCH`]) least-recently-used
    /// non-pinned arena pages, retiring them and reclaiming any completed slots.
    fn evict_lru_bounded(&mut self, max_evict: usize) -> usize {
        let victims = select_lru_eviction_candidates(&self.pages, self.frame, max_evict);
        let evicted = victims.len();
        for page in victims {
            self.release(page);
        }
        if evicted > 0 {
            self.reclaim_retired();
        }
        evicted
    }

    /// Immediately invalidates directory entries, arena pages, and packed
    /// structures overlapping `[at, at + len)` on free or remap rather than
    /// waiting for the [`SWEEP`]-frame background walk.
    fn invalidate_range(&mut self, at: usize, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let start = at as u64;
        let end = start.saturating_add(len as u64);
        let first_page = start / PAGE;
        let end_page = end.div_ceil(PAGE).min(u64::from(MEMORY_PAGES) - 1);
        if first_page >= end_page {
            return 0;
        }
        let overlapping_packed: Vec<u64> = self
            .packed
            .iter()
            .filter_map(|(&addr, p)| {
                (addr < end && addr.saturating_add(p.len) > start).then_some(addr)
            })
            .collect();
        for addr in overlapping_packed {
            self.gone(addr);
        }
        let mut invalidated = 0usize;
        for page in first_page..end_page {
            self.refused.remove(&page);
            if self.pages.contains_key(&page) {
                self.release(page);
                invalidated += 1;
            } else {
                let entry = self.entry(page);
                // SAFETY: an 8-byte entry of the directory, under the mutex.
                if unsafe { entry.read() } != 0 {
                    // SAFETY: an 8-byte entry of the directory, under the mutex.
                    unsafe { clear_directory_entry(entry) };
                    invalidated += 1;
                }
            }
        }
        self.reclaim_retired();
        invalidated
    }

    /// The packed structure at `address` is gone: the pages it alone had are
    /// retired until in-flight GPU submissions finish.
    fn gone(&mut self, address: u64) {
        let Some(packed) = self.packed.remove(&address) else { return };
        for page in address / PAGE..=(address + packed.len - 1) / PAGE {
            let Some(held) = self.pages.get_mut(&page) else { continue };
            held.owners = held.owners.saturating_sub(1);
            if held.owners == 0 && held.theirs {
                self.release(page);
            }
        }
        self.reclaim_retired();
        self.stats.gone += 1;
    }

    /// Faulted pages the builder may still store to stay: those of a packed
    /// structure, and ones taken or looked at in the last [`YOUNG`] frames.
    /// The rest go back oldest first until the budget is met.
    fn retire_faults(&mut self) {
        let frame = self.frame;
        let pages = &self.pages;
        let gone = self.fault_held.retire(fault_limit(), |page| {
            pages.get(&page).is_some_and(|held| {
                held.owners != 0
                    || held.theirs
                    || held.born.saturating_add(YOUNG) >= frame
                    || held.looked.saturating_add(YOUNG) >= frame
            })
        });
        for page in gone {
            self.release(page);
        }
    }

    /// The packed structure at `address` gave way to another one at the same
    /// address ([`Memory::land`]): as [`Memory::gone`], but its pages stay
    /// where they are, and the new structure takes them as they are.
    ///
    /// Given back and placed again, they would go to other places in the
    /// arenas (the free list hands them out last-in first), while the
    /// submission that lands the new structure has asked the write watch
    /// already: the card's directory would still name the old places when
    /// the builder unpacks the new structure there, and its packed bytes
    /// would go up to the new places, where nothing unpacks them again. Rays
    /// then walk packed bytes as nodes until their iteration limit: frames
    /// of seconds, for as long as such a structure stays in the scene (seen
    /// when streaming in fast, where new structures often reuse the
    /// addresses of ones streamed out).
    fn replaced(&mut self, address: u64) {
        let Some(packed) = self.packed.remove(&address) else { return };
        for page in address / PAGE..=(address + packed.len - 1) / PAGE {
            if let Some(held) = self.pages.get_mut(&page) {
                held.owners = held.owners.saturating_sub(1);
            }
        }
        self.stats.gone += 1;
    }

    /// Whether the packed structure at `address` is still in title memory.
    fn there(&self, address: u64) -> bool {
        let mut header = [0u8; 8];
        crate::texture::committed(address as *const u8, 8) && {
            crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
            self.packed.get(&address).is_some_and(|p| p.header == u64::from_le_bytes(header))
        }
    }

    /// Snapshots this frame's sweep slice of pages and packed structures while
    /// holding [`MEMORY`] so the expensive write-watch / `VirtualQuery` / copy
    /// probes run off-lock ([`probe_look_again`]) before [`Self::apply_look_again`]
    /// commits any changes under generation validation.
    fn plan_look_again(&mut self) -> Option<SweepPlan> {
        let mut pages = Vec::new();
        for _ in 0..self.order.len().div_ceil(SWEEP) {
            self.sweep = (self.sweep + 1) % self.order.len();
            let page = self.order[self.sweep];
            if let Some(held) = self.pages.get(&page) {
                if held.looked != self.frame && !pages.iter().any(|p: &SweepPage| p.page == page) {
                    pages.push(SweepPage {
                        page,
                        at: held.at,
                        copy: held.copy,
                        born: held.born,
                        taken: held.taken,
                        looked: held.looked,
                        generation: held.generation,
                    });
                }
            } else {
                self.order.swap_remove(self.sweep);
                if self.order.is_empty() {
                    break;
                }
            }
        }
        let mut packed = Vec::new();
        for _ in 0..self.packed_order.len().div_ceil(SWEEP) {
            self.packed_sweep = (self.packed_sweep + 1) % self.packed_order.len();
            let address = self.packed_order[self.packed_sweep];
            if let Some(p) = self.packed.get(&address) {
                if !packed.iter().any(|s: &SweepPacked| s.address == address) {
                    packed.push(SweepPacked {
                        address,
                        header: p.header,
                        frame: p.frame,
                    });
                }
            } else {
                self.packed_order.swap_remove(self.packed_sweep);
                if self.packed_order.is_empty() {
                    break;
                }
            }
        }
        if pages.is_empty() && packed.is_empty() {
            None
        } else {
            Some(SweepPlan { pages, packed })
        }
    }

    /// Commits off-lock sweep results from [`probe_look_again`] after checking
    /// that each page/packed entry was not released, replaced, or updated while
    /// [`MEMORY`] was unlocked.
    fn apply_look_again(&mut self, frame: u64, results: SweepResults) {
        for probe in results.pages {
            match probe {
                PageProbe::PutOff { snap } => {
                    if self.pages.get(&snap.page).is_some_and(|h| sweep_page_valid(h, &snap, frame)) {
                        self.stats.put_off += 1;
                    }
                }
                PageProbe::Clean { snap, asked_us, micros_us } => {
                    self.stats.asked += asked_us;
                    self.stats.micros += micros_us;
                    let Some(held) = self.pages.get_mut(&snap.page) else {
                        continue;
                    };
                    if !sweep_page_valid(held, &snap, frame) {
                        continue;
                    }
                    held.looked = frame;
                    self.stats.looked += 1;
                }
                PageProbe::Dirty { snap, now, data, asked_us, micros_us } => {
                    self.stats.asked += asked_us;
                    self.stats.micros += micros_us;
                    self.next_generation = self.next_generation.wrapping_add(1);
                    let next_gen = self.next_generation;
                    let Some(held) = self.pages.get_mut(&snap.page) else {
                        continue;
                    };
                    if !sweep_page_valid(held, &snap, frame) {
                        continue;
                    }
                    let merge_started = std::time::Instant::now();
                    held.looked = frame;
                    self.stats.looked += 1;
                    let never = std::mem::replace(&mut held.taken, now.max(1)) == 0;
                    held.generation = next_gen;
                    let held_at = held.at;
                    let copy = held.copy;
                    let Some(shadow) = self.copy_shadow(copy).cloned() else { continue };
                    let base = held_at - shadow.span().0 as usize;
                    let mut wrote = (usize::MAX, 0);
                    for piece in (0..PAGE as usize).step_by(PIECE) {
                        let title: &[u8; PIECE] = data[piece..piece + PIECE].try_into().unwrap();
                        // SAFETY: a page of an arena of ours, under the mutex.
                        let ours = unsafe { std::slice::from_raw_parts_mut((held_at + piece) as *mut u8, PIECE) };
                        let changed = merge(title, ours, never);
                        if changed != 0 {
                            wrote = (wrote.0.min(piece), piece + PIECE);
                        }
                        self.stats.changed += changed as u64 * 4;
                    }
                    if wrote.0 < wrote.1 {
                        crate::watch::owner_wrote(held_at + wrote.0, wrote.1 - wrote.0);
                    }
                    if never {
                        shadow.resend(base, base + PAGE as usize);
                    }
                    self.stats.micros += merge_started.elapsed().as_micros() as u64;
                }
            }
        }
        for p in results.gone_packed {
            if self
                .packed
                .get(&p.address)
                .is_some_and(|cur| cur.header == p.header && cur.frame == p.frame)
                && !self.there(p.address)
            {
                self.gone(p.address);
            }
        }
    }

    /// A dispatch of the builder was given `address` to write: if it is in a
    /// title buffer's copy, stores by address reach that from here on.
    fn opens(&mut self, address: u64) {
        let Some(n) = self.map(address / PAGE).then(|| self.copy_of(address / PAGE)).flatten() else {
            return;
        };
        self.touch_copy(n);
        if self.pages.contains_key(&(address / PAGE)) || !self.open.insert(n) {
            return;
        }
        // (Its pages hold what the CPU writes beside the builder's scratch.)
        let Some(shadow) = self.copy_shadow(n) else { return };
        shadow.keep_stores();
        let (first, len) = shadow.span();
        tracing::info!(
            start = format_args!("{first:#x}"),
            len,
            "title memory by address: the structure builder may store in a title buffer"
        );
        for page in first.div_ceil(PAGE)..(first + len) / PAGE {
            if self.copy_of(page) == Some(n) {
                fill(self.entry(page), n, page * PAGE - first);
            }
        }
    }

    /// [`Memory::map`] of the pages of `[address, address + len)`, up to the
    /// first that is not the title's, and what the title wrote there since
    /// they were taken goes into the arenas.
    fn ready(&mut self, address: u64, len: u64) {
        let first = address / PAGE;
        let mut end = first;
        while end * PAGE < address + len && self.map(end) {
            end += 1;
        }
        self.bring(first, end);
    }

    /// Takes the pages `[first, end)` that are in arenas from title memory
    /// where it wrote them.
    fn bring(&mut self, first: u64, end: u64) {
        // Once a frame: the builder names the same pages list after list.
        let frame = self.frame;
        if !(first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame)) {
            return;
        }
        // Not while a submission asks the write watch (seconds a frame in
        // longer play runs): every recording thread waits on the mutex. The
        // pages keep what they last took and a later draw looks again. A page
        // never taken waits.
        let never = (first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame && h.taken == 0));
        if !never && no_wait() && crate::watch::would_wait((first * PAGE) as usize, (end * PAGE) as usize, true) {
            self.stats.put_off += 1;
            return;
        }
        let started = std::time::Instant::now();
        let answer = crate::watch::writes((first * PAGE) as usize, (end * PAGE) as usize, true);
        self.stats.asked += started.elapsed().as_micros() as u64;
        let now = answer.as_ref().map_or(1, |a| a.0.max(1));
        // The write-watch answer has one mark per page, in page order.
        let mut pending = answer.as_ref().map(|(_, written)| written.as_slice());
        for page in first..end {
            self.next_generation = self.next_generation.wrapping_add(1);
            let next_gen = self.next_generation;
            let Some(held) = self.pages.get_mut(&page) else {
                continue;
            };
            if held.looked == frame {
                continue;
            }
            held.looked = frame;
            self.stats.looked += 1;
            if held.taken != 0 && let Some(pending) = &mut pending {
                let page = page as usize;
                if pending.first().is_some_and(|&(at, _)| at < page) {
                    let skipped = pending.partition_point(|&(at, _)| at < page);
                    *pending = &pending[skipped..];
                }
                let Some((&(at, write), rest)) = pending.split_first() else { continue };
                if at != page {
                    continue;
                }
                *pending = rest;
                if write <= held.taken {
                    continue;
                }
            }
            let never = std::mem::replace(&mut held.taken, now) == 0;
            held.generation = next_gen;
            let (copy, held_at) = (held.copy, held.at);
            let Some(shadow) = self.copy_shadow(copy).cloned() else { continue };
            let base = held_at - shadow.span().0 as usize;
            let mut title = [0u8; PIECE];
            // The pieces that took something: from the first to past the last.
            let mut wrote = (usize::MAX, 0);
            for piece in (0..PAGE as usize).step_by(PIECE) {
                let from = (page * PAGE) as usize + piece;
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, PIECE, false);
                // SAFETY: a page of an arena of ours, under the mutex.
                let ours = unsafe { std::slice::from_raw_parts_mut((held_at + piece) as *mut u8, PIECE) };
                let changed = merge(&title, ours, never);
                if changed != 0 {
                    wrote = (wrote.0.min(piece), piece + PIECE);
                }
                self.stats.changed += changed as u64 * 4;
            }
            if wrote.0 < wrote.1 {
                crate::watch::owner_wrote(held_at + wrote.0, wrote.1 - wrote.0);
            }
            if never {
                shadow.resend(base, base + PAGE as usize);
            }
        }
        self.stats.micros += started.elapsed().as_micros() as u64;
    }

    /// The bytes of a packed structure title memory has at `address` by now,
    /// and its first two dwords.
    fn packed_at(&self, address: u64) -> Option<(u64, u64)> {
        if address & 0xFF != 0 {
            return None;
        }
        let mut header = [0u8; 8];
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        let header = u64::from_le_bytes(header);
        Some((packed_len(header)?, header))
    }

    /// At the submission of a list whose builder dispatch was given `address`
    /// outside buffers, in the order of its copies: what title memory has
    /// there now goes up. When the dispatch is recorded it may not be there
    /// yet: the title's queue waits for its streaming. (Nothing is asked of
    /// the write watch here: the submission's asking stands.)
    fn land(&mut self, address: u64) {
        let page = address / PAGE;
        if !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize) {
            return;
        }
        let Some((len, header)) = self.packed_at(address) else {
            // Anything else: what came since its page was first taken.
            for page in page..=(address + VIEW - 1) / PAGE {
                if self.pages.get(&page).is_some_and(|h| h.born + YOUNG >= self.frame) {
                    self.take(page, 0, PAGE as usize, false);
                }
            }
            return;
        };
        if let Some(known) = self.packed.get_mut(&address) {
            let soon = known.frame + AGAIN >= self.frame;
            known.frame = self.frame;
            if known.header == header && soon {
                return;
            }
            if known.header != header {
                self.replaced(address);
            }
        }
        let last = (address + len - 1) / PAGE;
        if !self.packed.contains_key(&address) {
            self.packed.insert(address, Packed { frame: self.frame, len, header });
            self.packed_order.push(address);
            for page in page..=last {
                let new = self.copy_of(page).is_none();
                if new && !self.place(page) {
                    continue;
                }
                if let Some(held) = self.pages.get_mut(&page) {
                    held.owners += 1;
                    held.theirs |= new;
                }
            }
            self.stats.packed_bytes += len;
        }
        for page in page..=last {
            let from = address.max(page * PAGE) - page * PAGE;
            let to = (address + len).min((page + 1) * PAGE) - page * PAGE;
            self.take(page, from as usize, to as usize, true);
        }
        self.stats.packed += 1;
    }

    /// A place in an arena for a page of committed title memory, at a
    /// submission: only one there is already (the list brings up the arenas
    /// it knew when it was recorded).
    fn place(&mut self, page: u64) -> bool {
        if page < 0x1_0000
            || page >= u64::from(MEMORY_PAGES) - 1
            || !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize)
            || crate::shadow::in_buffer(page * PAGE, PAGE).is_some()
        {
            return false;
        }
        let Some((copy, at)) = self.free.pop() else {
            return false;
        };
        self.hold(page, at, copy);
        self.take(page, 0, PAGE as usize, true);
        true
    }

    /// Bytes `from..to` of `page` from title memory into its arena's page, at
    /// a submission; `whole`: sent whether they differ from those last taken
    /// or not.
    fn take(&mut self, page: u64, from: usize, to: usize, whole: bool) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let next_gen = self.next_generation;
        let Some(held) = self.pages.get_mut(&page) else { return };
        held.generation = next_gen;
        let (copy, held_at) = (held.copy, held.at);
        let Some(shadow) = self.copy_shadow(copy) else { return };
        let base = held_at - shadow.span().0 as usize;
        let mut title = [0u8; PIECE];
        let mut at = from;
        while at < to {
            let n = (PIECE - at % PIECE).min(to - at);
            crate::host::copy_mapped(title.as_mut_ptr(), (page as usize * PAGE as usize + at) as *const u8, n, false);
            // SAFETY: a page of an arena of ours, under the mutex.
            let ours = unsafe { std::slice::from_raw_parts_mut((held_at + at) as *mut u8, n) };
            if *ours != title[..n] {
                ours.copy_from_slice(&title[..n]);
                crate::watch::owner_wrote(held_at + at, n);
            }
            at += n;
        }
        if whole {
            shadow.resend(base + from, base + to);
        }
    }

    /// The pages shaders found empty since the last frame.
    fn take_faults(&mut self) {
        let mut pages = Vec::new();
        for i in 1..MEMORY_FAULTS as usize {
            // SAFETY: inside the faults' mapping; the GPU may be writing,
            // a number missed now is written again next frame.
            let at = unsafe { self.faults.1.add(i) };
            // SAFETY: as above.
            let page = unsafe { at.read_volatile() };
            if page != 0 {
                pages.push(u64::from(page));
                // SAFETY: as above.
                unsafe { at.write_volatile(0) };
            }
        }
        if pages.is_empty() {
            return;
        }
        pages.sort_unstable();
        let mut made = 0;
        let limit = if fault_recycle() { fault_limit() } else { FAULTS_ALL };
        for &page in &pages {
            if made < FAULTS
                && self.fault_held.len() < limit
                && self.copy_of(page).is_none()
                && self.map(page)
            {
                made += 1;
                if self.pages.contains_key(&page) {
                    self.fault_held.add(page);
                }
            }
            // A page may be faulted again before what it holds is on the
            // card. What the title wrote since it was taken goes up here.
            if self.pages.contains_key(&page) {
                self.bring(page, page + 1);
            }
        }
        if fault_recycle() {
            self.retire_faults();
        }
        self.stats.faults += pages.len() as u64;
        // Each is an access that read 0 or was dropped.
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let said = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if said < 40 || said.is_multiple_of(100) {
            let some: Vec<String> = pages
                .iter()
                .step_by(pages.len().div_ceil(12))
                .map(|&p| format!("{:#x}", p * PAGE))
                .collect();
            tracing::warn!(
                frame = self.frame,
                pages = pages.len(),
                made,
                held = self.pages.len(),
                ?some,
                "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); those that are the title's are there now"
            );
        }
    }

    /// The structures named in a list's upload memory around `address`
    /// (instances of a top-level build: a structure's address is their last
    /// 8 bytes): the first page of each.
    fn named_in_upload(&mut self, address: u64) {
        let Some((from, len)) = crate::upload::block(address as usize) else {
            return;
        };
        // SAFETY: the block is handed out and stays mapped; the title wrote
        // it before it recorded the dispatch.
        let words = unsafe { std::slice::from_raw_parts(from as *const u64, len / 8) };
        let mut seen = std::collections::HashSet::new();
        for &word in words {
            if word & 0xFF == 0 && (1 << 32..1 << 37).contains(&word) && seen.insert(word / PAGE) && self.map(word / PAGE) {
                let page = word / PAGE;
                self.bring(page, page + 1);
            }
        }
    }

    /// A small title buffer whose results come back, if its pages are
    /// windows of title memory itself (or a copy of the buffer's own).
    fn small(&mut self, list: &HostList, start: u64, len: u64) {
        let mut at = start;
        while at < start + len {
            let page = at / PAGE;
            let n = ((page + 1) * PAGE).min(start + len) - at;
            self.map(page);
            if let Some(k) = self.copy_of(page)
                && !self.pages.contains_key(&page)
            {
                self.touch_copy(k);
                if let Some(shadow) = self.copy_shadow(k) {
                    shadow.refresh(list, at, n);
                    shadow.shader_writes(list, at, n, 1);
                }
                self.stats.back += 1;
            }
            at += n;
        }
    }

    /// Every copy is brought up to date when `list` is submitted, after what
    /// it deferred so far (once until a copy of the title's intervenes).
    fn bring_up(&self, list: &HostList) {
        let _timed = timing::Timed::new(&timing::BRING_UP);
        list.first_use(bring_up_key(self.copies_epoch));
        let (start, len) = self.directory.1.span();
        self.directory.1.refresh(list, start, len);
        for c in self.copies.iter().flatten() {
            let (start, len) = c.shadow.span();
            c.shadow.refresh(list, start, len);
        }
    }

    /// Every ten seconds or so, what was used.
    fn report(&mut self) {
        let now = std::time::Instant::now();
        let (since, frame) = *self.stats.from.get_or_insert((now, self.frame));
        if now.duration_since(since).as_secs_f64() < 10.0 {
            return;
        }
        let frames = self.frame.wrapping_sub(frame).max(1) as f64;
        let s = std::mem::take(&mut self.stats);
        let uses = FAST.take_uses();
        let (on_card, spilled, most) = crate::shadow::arena_bytes();
        let ms = |(_, nanos): (u64, u64)| nanos as f64 / 1e6 / frames;
        let calls = |(calls, _): (u64, u64)| calls as f64 / frames;
        let (ready, wait, another, land, bring_up) = (
            timing::take(&timing::READY),
            timing::take(&timing::WAIT),
            timing::take(&timing::ANOTHER),
            timing::take(&timing::LAND),
            timing::take(&timing::BRING_UP),
        );
        tracing::info!(
            "title memory by address: {} pages ({} MB) in {} arenas ({} MB on the card of at most {}, {} MB in shared memory), {} copies in all; per frame {:.0} dispatches that read, {:.0} that build, \
             {:.1} pages that had no copy, {:.1} pages turned down, {:.1} results brought back; {:.0} pages looked at, {:.1} KB changed, \
             {:.1} packed structures ({} there), {:.2} ms ({:.2} ms asking the write watch), {:.1} looks put off; the mutex held {:.2} ms and waited for {:.2} ms over all threads; {} windows; since the last line {} KB of packed structures came and {} of them went, \
             and pages for constants {}, views written {}, others {}, upload memory {}, faults in all {}; \
             timings per frame: {:.3} ms in ready over {:.0} calls, of it {:.3} ms waiting for the lock ({:.1} waits), \
             {:.3} ms making arenas ({:.2} tried), {:.3} ms in bring-ups ({:.1}), {:.3} ms landing at submissions ({:.0})",
            self.pages.len(),
            (self.pages.len() as u64 * PAGE) >> 20,
            self.arenas.len(),
            on_card >> 20,
            most >> 20,
            spilled >> 20,
            self.live_copies,
            uses[0] as f64 / frames,
            uses[1] as f64 / frames,
            s.faults as f64 / frames,
            s.unknown as f64 / frames,
            s.back as f64 / frames,
            s.looked as f64 / frames,
            s.changed as f64 / 1024.0 / frames,
            s.packed as f64 / frames,
            self.packed.len(),
            s.micros as f64 / 1000.0 / frames,
            s.asked as f64 / 1000.0 / frames,
            s.put_off as f64 / frames,
            HELD.swap(0, Relaxed) as f64 / 1e6 / frames,
            WAITED.swap(0, Relaxed) as f64 / 1e6 / frames,
            self.windows,
            s.packed_bytes >> 10,
            s.gone,
            s.came[0],
            s.came[1],
            s.came[2],
            s.came[3],
            self.fault_held.len(),
            ms(ready),
            calls(ready),
            ms(wait),
            calls(wait),
            ms(another),
            calls(another),
            ms(bring_up),
            calls(bring_up),
            ms(land),
            calls(land)
        );
        self.stats.from = Some((now, self.frame));
    }
}

/// A list with this key ([`HostList::used`]) asks the builder for sizes.
const SIZES: usize = usize::MAX - (9 << 33);

/// Whether a submission that asks for the sizes of structures is waited for,
/// and landed, before the title goes on (`VICTORY_BVH_SIZES_WAIT=1`; off).
///
/// Off: it does not help. In run light-15, with it, 33 of 154 copies had the
/// slot's old size still (all of them recorded one frame after the size was
/// asked for) against 53 of 230 in light-11, 48 of 275 dynamic structures
/// were good, and the title asks in every frame, so every frame waits (109 ms
/// against 90). The title reads the slot before our submission of the asking
/// list is through, or reads it for another purpose; not known.
///
/// The title asks for a new structure's compacted size (a program of one
/// thread stores it into a small buffer), reads it a frame or two later
/// without looking whether it is there, takes memory of that size and copies
/// the structure into it. With submissions that land up to two frames late it
/// read what the slot held before, some other structure's size, and the copy
/// wrote over its neighbours: of 230 such copies of run light-11, 99 were
/// asked for two frames earlier and landed in that frame, none of those with
/// the right size.
fn no_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_MEMORY_NO_WAIT").is_some_and(|v| v == "1"))
}

fn sizes_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_SIZES_WAIT").is_some_and(|v| v == "1"))
}

/// Whether a dispatch of the builder is its program of a structure's size:
/// one thread, the structure's address and what to store (1: the compacted
/// size) as constants, a small title buffer to store into.
fn asks_size(written: &[u64], constants: &[u32], threads: Option<[u32; 3]>) -> bool {
    threads == Some([1, 1, 1])
        && matches!(*constants, [_, hi, 1..=3, ..] if (1..0x20).contains(&hi))
        && written.first().is_some_and(|&at| crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK))
}

/// The 4 KiB pages the builder's programs of a size store in
/// (`VICTORY_BVH_SIZE_COPY=1`, `crate::host::place::late_size_copy`).
static SIZE_PAGES: Mutex<std::collections::BTreeSet<u64>> = Mutex::new(std::collections::BTreeSet::new());

fn size_page(at: u64) {
    SIZE_PAGES.lock().unwrap_or_else(|e| e.into_inner()).insert(at / 4096);
}

/// Whether `[at, at + len)` lies in pages the builder's programs of a size
/// store in.
pub(crate) fn in_size_pages(at: u64, len: u64) -> bool {
    let pages = SIZE_PAGES.lock().unwrap_or_else(|e| e.into_inner());
    len > 0 && (at / 4096..=(at + len - 1) / 4096).all(|p| pages.contains(&p))
}

/// Whether one of `lists` asks for sizes.
pub(crate) fn asked_sizes<'a>(lists: impl Iterator<Item = &'a HostList>) -> bool {
    let mut lists = lists;
    let asked = sizes_wait() && lists.any(|l| l.used(SIZES));
    if asked {
        static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() || n.is_multiple_of(100) {
            tracing::info!(n, frame = crate::frame::current(), "submissions that ask for structures' sizes, waited for");
        }
    }
    asked
}

/// [`fill`] of a page stores by address do not reach.
fn close(entry: *mut u32, n: usize, offset: u64) {
    fill(entry, n | MEMORY_READ_ONLY as usize, offset);
}

/// The offset first: a shader that sees the number sees it too.
fn fill(entry: *mut u32, n: usize, offset: u64) {
    // SAFETY: an entry of the directory, under the mutex.
    unsafe {
        entry.add(1).write_volatile(offset as u32);
        entry.write_volatile(n as u32 + 1);
    }
    crate::watch::owner_wrote(entry as usize, 8);
}

/// Zeroes an 8-byte directory entry (copy number first, then offset) and marks
/// it dirty for the write watch.
///
/// # Safety
/// `entry` must point to a valid, 4-byte-aligned 8-byte directory entry.
unsafe fn clear_directory_entry(entry: *mut u32) {
    // SAFETY: caller guarantees `entry` is a valid 8-byte directory entry.
    unsafe {
        entry.write_volatile(0);
        entry.add(1).write_volatile(0);
    }
    crate::watch::owner_wrote(entry as usize, 8);
}

/// Effective last-use frame of an arena page (`looked == u64::MAX` means the
/// page has not been swept/brought since `born`).
fn page_recency(held: &Held) -> u64 {
    if held.looked == u64::MAX {
        held.born
    } else {
        held.looked.max(held.born)
    }
}

/// Whether an arena page is non-pinned and eligible for bounded LRU eviction.
fn is_evictable_page(held: &Held, frame: u64) -> bool {
    held.owners == 0
        && !held.theirs
        && held.born.saturating_add(YOUNG) < frame
        && (held.looked == u64::MAX || held.looked.saturating_add(YOUNG) < frame)
}

/// Selects up to `max_evict.min(EVICT_BATCH)` oldest non-pinned arena pages
/// for bounded LRU eviction.
fn select_lru_eviction_candidates(
    pages: &HashMap<u64, Held>,
    frame: u64,
    max_evict: usize,
) -> Vec<u64> {
    let limit = max_evict.min(EVICT_BATCH);
    if limit == 0 {
        return Vec::new();
    }
    let mut candidates: Vec<(u64, u64, u64)> = pages
        .iter()
        .filter_map(|(&page, held)| {
            is_evictable_page(held, frame).then_some((page_recency(held), held.born, page))
        })
        .collect();
    if candidates.len() > limit {
        candidates.select_nth_unstable(limit);
        candidates.truncate(limit);
    }
    candidates.sort_unstable();
    candidates.into_iter().map(|(_, _, page)| page).collect()
}

/// The bytes of a packed structure whose first two dwords these are: the
/// version (6) with the marks of a bottom level and of one that is packed,
/// and its size unpacked in 64-byte nodes.
fn packed_len(header: u64) -> Option<u64> {
    let (version, nodes) = (header as u32, header >> 32);
    let marks = version >> 16;
    // The header counts its nodes of 64 bytes without the last one: the
    // builder's own program of a structure's size stores one more.
    let len = (nodes + 1) * 64;
    (version & 0xFFFF == 6 && marks & 0x8100 == 0x8100 && nodes > 0 && len <= PACKED).then_some(len)
}

/// Puts what `title` holds into `ours` (what was last taken): the dwords that
/// differ. How many.
fn merge(title: &[u8; PIECE], ours: &mut [u8], never: bool) -> usize {
    if never {
        ours.copy_from_slice(title);
        return PIECE / 4;
    }
    if ours == title {
        return 0;
    }
    let mut changed = 0;
    for (t, o) in title.chunks_exact(4).zip(ours.chunks_exact_mut(4)) {
        if t != o {
            o.copy_from_slice(t);
            changed += 1;
        }
    }
    changed
}

struct SweepPlan {
    pages: Vec<SweepPage>,
    packed: Vec<SweepPacked>,
}

#[derive(Clone, Copy)]
struct SweepPage {
    page: u64,
    at: usize,
    copy: usize,
    born: u64,
    taken: u64,
    looked: u64,
    generation: u64,
}

#[derive(Clone, Copy)]
struct SweepPacked {
    address: u64,
    header: u64,
    frame: u64,
}

enum PageProbe {
    PutOff {
        snap: SweepPage,
    },
    Clean {
        snap: SweepPage,
        asked_us: u64,
        micros_us: u64,
    },
    Dirty {
        snap: SweepPage,
        now: u64,
        data: Vec<u8>,
        asked_us: u64,
        micros_us: u64,
    },
}

struct SweepResults {
    pages: Vec<PageProbe>,
    gone_packed: Vec<SweepPacked>,
}

/// Validates that `held` has not been re-mapped, updated, or already looked at
/// since `snap` was recorded before dropping [`MEMORY`].
fn sweep_page_valid(held: &Held, snap: &SweepPage, frame: u64) -> bool {
    held.looked != frame
        && held.looked == snap.looked
        && held.generation == snap.generation
        && held.at == snap.at
        && held.copy == snap.copy
        && held.born == snap.born
        && held.taken == snap.taken
}

fn packed_still_there(address: u64, expected_header: u64) -> bool {
    let mut header = [0u8; 8];
    crate::texture::committed(address as *const u8, 8) && {
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        u64::from_le_bytes(header) == expected_header
    }
}

/// Runs this frame's write-watch queries, dirty-page reads, and packed-header
/// presence checks without holding [`MEMORY`].
fn probe_look_again(plan: SweepPlan) -> SweepResults {
    let mut pages = Vec::with_capacity(plan.pages.len());
    let no_wait_on = no_wait();
    for snap in plan.pages {
        let start = (snap.page * PAGE) as usize;
        let end = ((snap.page + 1) * PAGE) as usize;
        let never = snap.taken == 0;
        if !never && no_wait_on && crate::watch::would_wait(start, end, true) {
            pages.push(PageProbe::PutOff { snap });
            continue;
        }
        let started = std::time::Instant::now();
        let answer = crate::watch::writes_since(start, end, true, snap.taken);
        let asked_us = started.elapsed().as_micros() as u64;
        let now = answer.map_or(1, |(n, _)| n);
        let stale = never || answer.is_none_or(|(_, newer)| newer);
        if !stale {
            pages.push(PageProbe::Clean {
                snap,
                asked_us,
                micros_us: started.elapsed().as_micros() as u64,
            });
            continue;
        }
        let mut data = vec![0u8; PAGE as usize];
        for piece in (0..PAGE as usize).step_by(PIECE) {
            let from = start + piece;
            crate::host::copy_mapped(data[piece..piece + PIECE].as_mut_ptr(), from as *const u8, PIECE, false);
        }
        pages.push(PageProbe::Dirty {
            snap,
            now,
            data,
            asked_us,
            micros_us: started.elapsed().as_micros() as u64,
        });
    }
    let mut gone_packed = Vec::new();
    for p in plan.packed {
        if !packed_still_there(p.address, p.header) {
            gone_packed.push(p);
        }
    }
    SweepResults { pages, gone_packed }
}

/// Before a draw whose shader reads title memory by address: what its
/// root arguments name is made ready (`addresses`: its root views, of them
/// `written` those it writes; `constants`: its root constants, see the
/// module), every numbered copy
/// has its view in `heap`'s run and is brought up to date when `list` is
/// submitted. None if the host cannot hold it; the draw is then dropped.
pub(crate) fn ready(
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    threads: Option<[u32; 3]>,
) -> Option<Ready> {
    let _timed = timing::Timed::new(&timing::READY);
    let builds = use_ != Use::Reads;
    let frame = crate::frame::current();
    let heap_key = std::ptr::from_ref(heap) as usize;
    let diagnostics_on = diagnostics_active();
    let plan = prefilter_dispatch(list, addresses, written, constants, use_, |at| {
        crate::shadow::in_buffer(at, 1)
    });
    if plan.is_empty()
        && let Some(ready) = FAST.try_ready(frame, builds, heap_key, list, diagnostics_on)
    {
        if builds && sizes_wait() && asks_size(written, constants, threads) {
            list.first_use(SIZES);
        }
        if builds && crate::host::place::by_address_sources() && asks_size(written, constants, threads) {
            size_page(written[0]);
        }
        return Some(ready);
    }

    // Declared before `guard` so reclaimed orphan shadows retire outside `MEMORY`.
    let mut retired_orphans = RetireCopiesOnDrop(Vec::new());
    let mut guard = take();
    if guard.is_none() {
        *guard = Memory::new();
    }
    let m = guard.as_mut()?;
    if m.frame != frame {
        m.frame = frame;
        m.refused.clear();
        m.take_faults();
        if memory_orphans_enabled() {
            retired_orphans.0.extend(m.reclaim_orphans());
        }
        let sweep = m.plan_look_again();
        #[cfg(feature = "diagnostics")]
        m.trace.look(frame);
        FAST.set_frame(frame);
        if let Some(sweep_plan) = sweep {
            drop(guard);
            let results = probe_look_again(sweep_plan);
            guard = take();
            let m = guard.as_mut()?;
            m.apply_look_again(frame, results);
            m.report();
        } else {
            m.report();
        }
    }
    let m = guard.as_mut()?;
    #[cfg(feature = "diagnostics")]
    if builds {
        m.trace.dispatch(frame, list, addresses, written, constants, threads);
    }
    if builds && sizes_wait() && asks_size(written, constants, threads) {
        list.first_use(SIZES);
    }
    if builds && crate::host::place::by_address_sources() && asks_size(written, constants, threads) {
        size_page(written[0]);
    }
    if m.pages.len() >= EVICT_HIGH_WATER {
        m.evict_lru_bounded(EVICT_BATCH);
    }
    while builds && m.free.len() < SPARE && m.pages.len() + m.free.len() < MOST && m.another() {}
    FAST.note_use(builds);
    let held = |m: &Memory| m.pages.len() as u64;
    let before = held(m);
    for &at in &plan.constants {
        m.ready(at, 1);
    }
    let mut came = [held(m).saturating_sub(before), 0, 0, 0];
    for work in &plan.addresses {
        let at = work.at;
        // (Several structures to a page.)
        let mut packed = false;
        if work.do_land && m.possible(at / PAGE) {
            // What it needs, as far as it is known now; the rest when the
            // list is submitted ([`Memory::land`]).
            if let Some((len, _)) = m.packed_at(at) {
                packed = true;
                for page in at / PAGE..=(at + len - 1) / PAGE {
                    let new = m.copy_of(page).is_none();
                    if m.map(page)
                        && new
                        && let Some(held) = m.pages.get_mut(&page)
                    {
                        held.theirs = true;
                    }
                }
                m.bring(at / PAGE, (at + len - 1) / PAGE + 1);
            }
            list.defer_memory_land(at, |batch| {
                Box::new(move || {
                    let _timed = timing::Timed::new(&timing::LAND);
                    let addrs = batch.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(m) = take().as_mut() {
                        for at in addrs {
                            m.land(at);
                        }
                    }
                })
            });
            m.bring_up(list);
        }
        if work.do_written {
            if work.do_small
                && let Some((start, len)) = work.in_buf
            {
                m.small(list, start, len);
            }
            m.opens(at);
            if !packed && work.in_buf.is_none() {
                #[cfg(feature = "diagnostics")]
                {
                    let built = m.dump.built.entry(at).or_insert((frame, frame, 0));
                    (built.1, built.2) = (frame, built.2 + 1);
                }
                let before = held(m);
                m.ready(at, BUILT);
                came[1] += held(m).saturating_sub(before);
            }
        }
        let run_named2 = match work.named2 {
            Named2::Skip => false,
            Named2::Run => !packed,
            Named2::CheckIfNotPacked => !packed && list.first_use(named_key(2, at)),
        };
        if !run_named2 {
            continue;
        }
        let before = held(m);
        match work.in_buf {
            Some(_) => {
                m.ready(at, 1);
                m.named_in_upload(at);
                came[3] += held(m).saturating_sub(before);
            }
            None => {
                m.ready(at, if builds { VIEW } else { PAGE });
                came[2] += held(m).saturating_sub(before);
            }
        }
    }
    for (sum, n) in m.stats.came.iter_mut().zip(came) {
        *sum += n;
    }
    let had_heap = m.heaps.get(&heap_key).copied();
    let (base, synced_epoch) = match had_heap {
        Some(run) => run,
        None => {
            // Held for the heap's life: not given back with a list's slots.
            let base = heap.dynamic(COPIES + 1)?;
            // Every slot of the run: a number shows no view of another kind.
            for n in 0..=COPIES {
                heap.null_raw_uav_at(base + n);
            }
            (base, 0)
        }
    };
    let epoch_now = m.copies_epoch;
    if synced_epoch != epoch_now {
        for (n, &slot_epoch) in m.slot_epochs.iter().enumerate() {
            if slot_epoch > synced_epoch {
                match m.copies[n].as_ref() {
                    Some(c) => {
                        let (_, len) = c.shadow.span();
                        heap.raw_uav_at(base + 1 + n as u32, &c.shadow.buffer, 0, len);
                    }
                    None => heap.null_raw_uav_at(base + 1 + n as u32),
                }
            }
        }
    }
    if had_heap != Some((base, epoch_now)) {
        m.heaps.insert(heap_key, (base, epoch_now));
        FAST.set_heap_run(heap_key, base, epoch_now);
    }
    // Every copy by every list that has come to by-address memory, whoever
    // numbered it: an arena another list made while this one was being
    // recorded was brought up to date by that list's submission alone, which
    // may run after this one's (structures unpacked from zeros, and then
    // written over by the arena's first upload: in frames that stream much in
    // half of them, run light-8).
    let first_read = list.first_use(READ);
    if list.first_use(bring_up_key(epoch_now)) {
        m.bring_up(list);
    }
    if first_read {
        list.keep(&m.faults.0);
        #[cfg(feature = "diagnostics")]
        m.dump(list, addresses);
    }
    #[cfg(feature = "diagnostics")]
    if use_ == Use::Reads {
        m.dump.walked(addresses);
    }
    let directory = &m.directory.1;
    Some(Ready {
        directory: directory.gpu(directory.span().0),
        faults: m.faults.2,
        base,
    })
}

/// Immediately invalidates by-address directory entries and arena pages
/// overlapping `[at, at + len)` when title memory is freed or remapped.
#[allow(dead_code)]
pub(crate) fn invalidate_range(at: usize, len: usize) -> usize {
    let mut guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().map_or(0, |m| m.invalidate_range(at, len))
}

/// Drops the per-heap slot record when its host view heap is released.
pub(crate) fn release_heap(key: usize) {
    let mut guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = guard.as_mut() {
        m.heaps.remove(&key);
    }
    FAST.remove_heap_run(key);
}

// ---------------------------------------------------------------------------
// Background single-flight working-set trim worker (`victory-ws-trim`)
// ---------------------------------------------------------------------------
//
// Synchronous `EmptyWorkingSet` / `SetProcessWorkingSetSizeEx` calls walk the
// entire multi-dozen-GiB process page table under the kernel working-set lock,
// freezing render/submit/sweep threads for 1.79-2.14 s at a time. All Win32
// working-set trims are dispatched non-blockingly onto a single background
// worker (`victory-ws-trim`) guarded by an `AtomicBool` in-flight flag and
// yield-aware cooldown hysteresis.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WsTrimKind {
    Incremental,
    EmergencyFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WsTrimRequest {
    pub(crate) kind: WsTrimKind,
    pub(crate) force: bool,
}

const WS_INCREMENTAL_COOLDOWN_MS: u64 = 30_000;
const WS_LOW_YIELD_COOLDOWN_MS: u64 = 90_000;
const WS_EMERGENCY_COOLDOWN_MS: u64 = 15_000;
const WS_EMERGENCY_LOW_YIELD_COOLDOWN_MS: u64 = 60_000;
const WS_LOW_YIELD_BYTES: u64 = 512 << 20;
const WS_EMERGENCY_MIN_BYTES: u64 = 3 << 30;
const WS_PHASE_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);
const WS_CHUNK_BYTES: usize = 64 << 20;

/// Pure cooldown and hysteresis controller for [`request_ws_trim`].
#[derive(Clone, Copy, Debug)]
struct WsTrimController {
    completed_runs: u64,
    completed_emergency_runs: u64,
    last_end_ms: u64,
    last_emergency_end_ms: u64,
    last_yield_bytes: u64,
    last_emergency_yield_bytes: u64,
}

impl WsTrimController {
    const fn new() -> Self {
        Self {
            completed_runs: 0,
            completed_emergency_runs: 0,
            last_end_ms: 0,
            last_emergency_end_ms: 0,
            last_yield_bytes: 0,
            last_emergency_yield_bytes: 0,
        }
    }

    fn cooldown_ms(&self, kind: WsTrimKind) -> u64 {
        match kind {
            WsTrimKind::Incremental => {
                if self.completed_runs > 0 && self.last_yield_bytes < WS_LOW_YIELD_BYTES {
                    WS_LOW_YIELD_COOLDOWN_MS
                } else {
                    WS_INCREMENTAL_COOLDOWN_MS
                }
            }
            WsTrimKind::EmergencyFull => {
                if self.completed_emergency_runs > 0
                    && self.last_emergency_yield_bytes < WS_LOW_YIELD_BYTES
                {
                    WS_EMERGENCY_LOW_YIELD_COOLDOWN_MS
                } else {
                    WS_EMERGENCY_COOLDOWN_MS
                }
            }
        }
    }

    fn can_schedule(
        &self,
        req: WsTrimRequest,
        in_flight: bool,
        enabled: bool,
        now_ms: u64,
    ) -> bool {
        if in_flight {
            return false;
        }
        if req.force {
            return true;
        }
        if !enabled {
            return false;
        }
        match req.kind {
            WsTrimKind::Incremental => {
                self.completed_runs == 0
                    || now_ms.saturating_sub(self.last_end_ms) >= self.cooldown_ms(WsTrimKind::Incremental)
            }
            WsTrimKind::EmergencyFull => {
                self.completed_emergency_runs == 0
                    || now_ms.saturating_sub(self.last_emergency_end_ms)
                        >= self.cooldown_ms(WsTrimKind::EmergencyFull)
            }
        }
    }

    fn record_completion(&mut self, kind: WsTrimKind, end_ms: u64, yielded_bytes: u64) {
        let stamped = end_ms.max(1);
        self.completed_runs = self.completed_runs.saturating_add(1);
        self.last_end_ms = stamped;
        self.last_yield_bytes = yielded_bytes;
        if kind == WsTrimKind::EmergencyFull {
            self.completed_emergency_runs = self.completed_emergency_runs.saturating_add(1);
            self.last_emergency_end_ms = stamped;
            self.last_emergency_yield_bytes = yielded_bytes;
        }
    }
}

/// Coalesces free 64 KiB arena slots into sorted `(base_addr, byte_len)` spans
/// for `VirtualUnlock` outside [`MEMORY`].
fn coalesce_free_arena_spans(free_slots: &[(usize, usize)]) -> Vec<(usize, usize)> {
    if free_slots.is_empty() {
        return Vec::new();
    }
    let page_bytes = PAGE as usize;
    let mut addrs: Vec<usize> = free_slots.iter().map(|&(_, at)| at).collect();
    addrs.sort_unstable();
    addrs.dedup();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for at in addrs {
        if let Some(last) = spans.last_mut()
            && last.0.checked_add(last.1) == Some(at)
        {
            last.1 = last.1.saturating_add(page_bytes);
        } else {
            spans.push((at, page_bytes));
        }
    }
    spans
}

static WS_TRIM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static WS_TRIM_TX: OnceLock<Option<std::sync::mpsc::SyncSender<WsTrimRequest>>> = OnceLock::new();
static WS_TRIM_CTRL: Mutex<WsTrimController> = Mutex::new(WsTrimController::new());

struct ResetWsTrimFlag;

impl Drop for ResetWsTrimFlag {
    fn drop(&mut self) {
        WS_TRIM_IN_FLIGHT.store(false, Release);
    }
}

fn ws_trim_enabled() -> bool {
    crate::toggled!("VICTORY_WS_TRIM") && crate::toggled!("VICTORY_TRIM")
}

#[cfg(windows)]
fn current_working_set_bytes() -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    // SAFETY: standard Win32 kernel32 export.
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(
            process: windows_sys::Win32::Foundation::HANDLE,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut pmc = ProcessMemoryCounters {
        cb: size_of::<ProcessMemoryCounters>() as u32,
        ..ProcessMemoryCounters::default()
    };
    // SAFETY: current process pseudo-handle and properly sized local struct.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            &raw mut pmc,
            pmc.cb,
        )
    };
    if ok != 0 { pmc.working_set_size as u64 } else { 0 }
}

#[cfg(windows)]
fn unlock_virtual_regions(target_type: u32, min_region: usize, deadline: std::time::Instant) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
        VirtualUnlock,
    };
    let mut at = 0x1_0000usize;
    while std::time::Instant::now() < deadline {
        let mut info: MEMORY_BASIC_INFORMATION = Default::default();
        // SAFETY: `VirtualQuery` inspects our own virtual address space into a stack struct.
        let queried = unsafe {
            VirtualQuery(
                at as *const _,
                &raw mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0 {
            break;
        }
        let base = info.BaseAddress as usize;
        let size = info.RegionSize;
        if info.State == MEM_COMMIT
            && info.Type == target_type
            && size >= min_region
            && (info.Protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0
        {
            let mut offset = 0usize;
            while offset < size && std::time::Instant::now() < deadline {
                let chunk = (size - offset).min(WS_CHUNK_BYTES);
                // SAFETY: `VirtualUnlock` softly hints the OS that unlocked pages in our
                // committed region may leave the working set without invalidating contents.
                unsafe {
                    let _ = VirtualUnlock((base + offset) as *mut _, chunk);
                }
                offset += chunk;
                std::thread::yield_now();
            }
        }
        let Some(next) = base.checked_add(size.max(0x1000)) else { break };
        if next <= at {
            break;
        }
        at = next;
    }
}

#[cfg(windows)]
fn run_ws_trim_job(req: WsTrimRequest) {
    #[link(name = "kernel32")]
    // SAFETY: standard Win32 kernel32 exports.
    unsafe extern "system" {
        fn K32EmptyWorkingSet(process: windows_sys::Win32::Foundation::HANDLE) -> i32;
        fn SetProcessWorkingSetSizeEx(
            process: windows_sys::Win32::Foundation::HANDLE,
            min_ws: usize,
            max_ws: usize,
            flags: u32,
        ) -> i32;
    }
    const MEM_MAPPED_TYPE: u32 = 0x0004_0000;
    const MEM_PRIVATE_TYPE: u32 = 0x0002_0000;

    let _reset = ResetWsTrimFlag;
    let started = std::time::Instant::now();
    let before = current_working_set_bytes();

    // First unlock free 64 KiB pages inside our by-address arenas without blocking `MEMORY`.
    let free_spans = match MEMORY.try_lock() {
        Ok(mut guard) => {
            if let Some(m) = guard.as_mut() {
                m.reclaim_retired();
                coalesce_free_arena_spans(&m.free)
            } else {
                Vec::new()
            }
        }
        Err(std::sync::TryLockError::Poisoned(e)) => {
            let mut guard = e.into_inner();
            if let Some(m) = guard.as_mut() {
                m.reclaim_retired();
                coalesce_free_arena_spans(&m.free)
            } else {
                Vec::new()
            }
        }
        Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
    };
    for (addr, len) in free_spans {
        // SAFETY: `VirtualUnlock` on our committed arena reservation only hints residency.
        unsafe {
            let _ = windows_sys::Win32::System::Memory::VirtualUnlock(addr as *mut _, len);
        }
    }

    // Incremental bounded region unlock (mapped views first, then large private regions).
    unlock_virtual_regions(MEM_MAPPED_TYPE, 1 << 20, std::time::Instant::now() + WS_PHASE_BUDGET);
    unlock_virtual_regions(MEM_PRIVATE_TYPE, 4 << 20, std::time::Instant::now() + WS_PHASE_BUDGET);

    let mut full_trimmed = false;
    if req.kind == WsTrimKind::EmergencyFull
        && (req.force || current_working_set_bytes() > WS_EMERGENCY_MIN_BYTES)
    {
        // SAFETY: returns the pseudo-handle for the current process.
        let proc = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        // SAFETY: current process pseudo-handle; `(usize::MAX, usize::MAX)` requests a working-set flush
        // strictly on this background thread so render/submit threads never stall.
        let ok = unsafe { SetProcessWorkingSetSizeEx(proc, usize::MAX, usize::MAX, 0) != 0 };
        if !ok {
            // SAFETY: current process pseudo-handle fallback on background worker thread.
            let _ = unsafe { K32EmptyWorkingSet(proc) };
        }
        full_trimmed = true;
    }

    let after = current_working_set_bytes();
    let yielded = before.saturating_sub(after);
    let end_ms = crate::host::now_ms();
    WS_TRIM_CTRL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_completion(req.kind, end_ms, yielded);
    tracing::info!(
        kind = ?req.kind,
        force = req.force,
        full_trimmed,
        before_mib = before >> 20,
        after_mib = after >> 20,
        yielded_mib = yielded >> 20,
        took_ms = started.elapsed().as_millis() as u64,
        "background working-set trim finished on victory-ws-trim"
    );
}

#[cfg(not(windows))]
fn run_ws_trim_job(req: WsTrimRequest) {
    let _reset = ResetWsTrimFlag;
    WS_TRIM_CTRL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_completion(req.kind, 1, 0);
}

fn ws_trim_sender() -> Option<&'static std::sync::mpsc::SyncSender<WsTrimRequest>> {
    WS_TRIM_TX
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<WsTrimRequest>(1);
            std::thread::Builder::new()
                .name("victory-ws-trim".into())
                .spawn(move || {
                    #[cfg(windows)]
                    {
                        #[link(name = "kernel32")]
                        // SAFETY: standard Win32 thread priority exports.
                        unsafe extern "system" {
                            fn GetCurrentThread() -> windows_sys::Win32::Foundation::HANDLE;
                            fn SetThreadPriority(
                                thread: windows_sys::Win32::Foundation::HANDLE,
                                priority: i32,
                            ) -> i32;
                        }
                        const BELOW_NORMAL: i32 = -1;
                        // SAFETY: lowers only this background worker thread's priority.
                        unsafe {
                            let _ = SetThreadPriority(GetCurrentThread(), BELOW_NORMAL);
                        }
                    }
                    while let Ok(req) = rx.recv() {
                        run_ws_trim_job(req);
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Non-blockingly schedules a background working-set trim on `victory-ws-trim`.
/// Returns `true` if queued, or `false` if a trim is already in flight, cooling
/// down, or disabled (`VICTORY_WS_TRIM=0` / `VICTORY_TRIM=0`).
pub(crate) fn request_ws_trim(kind: WsTrimKind, force: bool) -> bool {
    if WS_TRIM_IN_FLIGHT.load(Relaxed) {
        return false;
    }
    let req = WsTrimRequest { kind, force };
    let now_ms = crate::host::now_ms();
    let enabled = ws_trim_enabled();
    {
        let ctrl = WS_TRIM_CTRL.lock().unwrap_or_else(|e| e.into_inner());
        if !ctrl.can_schedule(req, WS_TRIM_IN_FLIGHT.load(Relaxed), enabled, now_ms) {
            return false;
        }
    }
    if WS_TRIM_IN_FLIGHT
        .compare_exchange(false, true, AcqRel, Relaxed)
        .is_err()
    {
        return false;
    }
    let Some(tx) = ws_trim_sender() else {
        WS_TRIM_IN_FLIGHT.store(false, Release);
        return false;
    };
    if tx.try_send(req).is_err() {
        WS_TRIM_IN_FLIGHT.store(false, Release);
        return false;
    }
    true
}

/// Non-blockingly reclaims idle non-pinned by-address arena pages and schedules
/// an incremental (or emergency) background working-set trim on `victory-ws-trim`.
pub(crate) fn trim_under_pressure(critical: bool) -> bool {
    match MEMORY.try_lock() {
        Ok(mut guard) => {
            if let Some(m) = guard.as_mut() {
                m.reclaim_retired();
                if critical || m.pages.len() > SPARE {
                    m.evict_lru_bounded(EVICT_BATCH);
                }
            }
        }
        Err(std::sync::TryLockError::Poisoned(e)) => {
            let mut guard = e.into_inner();
            if let Some(m) = guard.as_mut() {
                m.reclaim_retired();
                if critical || m.pages.len() > SPARE {
                    m.evict_lru_bounded(EVICT_BATCH);
                }
            }
        }
        Err(std::sync::TryLockError::WouldBlock) => {}
    }
    let kind = if critical {
        WsTrimKind::EmergencyFull
    } else {
        WsTrimKind::Incremental
    };
    request_ws_trim(kind, false)
}

#[cfg(test)]
pub(crate) fn has_heap(key: usize) -> bool {
    let guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    let in_fast = FAST
        .heap_runs
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|&(k, _, _)| k == key);
    let in_mem = guard.as_ref().is_some_and(|m| m.heaps.contains_key(&key));
    debug_assert_eq!(in_mem, in_fast);
    in_mem
}

/// `VICTORY_BVH_TRACE=1`: the sizes the builder is asked for (its program of
/// one thread that stores a structure's compacted size) and when title memory
/// has them, and the copies to a place of that size.
#[cfg(feature = "diagnostics")]
mod trace {
    use super::*;

    #[derive(Default)]
    pub(super) struct Trace {
        /// Frame, where the size goes, the structure, what title memory had.
        asked: Vec<(u64, u64, u64, u64)>,
        /// By structure, what its size was when last seen to change.
        sizes: HashMap<u64, (u64, u64)>,
        said: u32,
        /// By structure, where its compacted size was last asked to go.
        slots: HashMap<u64, u64>,
        /// The copies of the last frames to a place of a size seen: frame,
        /// where, how big (to find copies that land on each other).
        recent: std::collections::VecDeque<(u64, u64, u64)>,
        /// Since the last summary ([`Tally`]).
        tally: Tally,
    }

    /// What the copies to a place of the compacted size came to, summed
    /// over [`SUMMARY`] frames: the line "bvh trace summary" (not bounded by
    /// the per-event lines' count, so the whole run is seen).
    #[derive(Default)]
    struct Tally {
        since: u64,
        copies: u64,
        /// Copies of a structure whose size never came to title memory.
        unseen: u64,
        /// Copies made while the size's place held another value than the
        /// one that came: what the title read there was not the size.
        stale: u64,
        /// Copies that land on another copy of the same frame, or of the
        /// [`NEAR`] frames before, and the bytes written over.
        same: u64,
        near: u64,
        over: u64,
    }

    const SUMMARY: u64 = 600;
    const NEAR: u64 = 10;

    pub(super) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1"))
    }

    fn value(at: u64) -> u64 {
        let mut b = [0u8; 8];
        crate::host::copy_mapped(b.as_mut_ptr(), at as *const u8, 8, false);
        u64::from_le_bytes(b)
    }

    impl Trace {
        fn say(&mut self, text: String) {
            self.said += 1;
            if self.said < 6000 {
                tracing::info!("bvh trace: {text}");
            }
        }

        pub(super) fn look(&mut self, frame: u64) {
            if !on() {
                return;
            }
            let mut gone = Vec::new();
            for i in 0..self.asked.len() {
                let (then, at, structure, was) = self.asked[i];
                let now = value(at);
                if now != was {
                    self.sizes.insert(structure, (now, frame));
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: {was:#x} -> {now:#x}"));
                } else if frame > then + 60 {
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: still {was:#x}"));
                }
            }
            for i in gone.into_iter().rev() {
                self.asked.swap_remove(i);
            }
            while self.recent.front().is_some_and(|r| r.0 + NEAR < frame) {
                self.recent.pop_front();
            }
            let t = &mut self.tally;
            if t.since == 0 {
                t.since = frame;
            } else if frame >= t.since + SUMMARY {
                tracing::info!(
                    "bvh trace summary: frames {}-{frame}: {} copies to a place of the compacted size, {} of a structure whose size never came, \
                     {} made while the size's place held another value (read stale), {} landing on a copy of the same frame and {} on one of the {NEAR} before \
                     ({} KB written over)",
                    t.since,
                    t.copies,
                    t.unseen,
                    t.stale,
                    t.same,
                    t.near,
                    t.over >> 10
                );
                self.tally = Tally { since: frame, ..Tally::default() };
            }
        }

        pub(super) fn dispatch(
            &mut self,
            frame: u64,
            list: &HostList,
            addresses: &[u64],
            written: &[u64],
            constants: &[u32],
            threads: Option<[u32; 3]>,
        ) {
            if !on() {
                return;
            }
            let _ = addresses;
            let list = std::ptr::from_ref(list) as usize & 0xFFFF_FFFF;
            if threads == Some([1, 1, 1])
                && let [lo, hi, mode, ..] = *constants
                && (1..=3).contains(&mode)
                && hi < 0x20
                && let Some(&at) = written.first()
                && crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK)
            {
                let structure = u64::from(lo) | u64::from(hi) << 32;
                let was = value(at);
                self.say(format!("frame {frame} list {list:x}: asks mode {mode} of {structure:#x} to {at:#x}, there {was:#x}"));
                if mode == 1 {
                    self.asked.push((frame, at, structure, was));
                    self.slots.insert(structure, at);
                }
            } else if threads == Some([32, 1, 1])
                && let [from, to] = *written
                && [from, to].iter().all(|&a| a >= 1 << 32 && crate::shadow::in_buffer(a, 1).is_none())
            {
                let known = self.sizes.get(&from).copied();
                // The copies to a place of the compacted size (the third
                // constant 0xc in every run looked at).
                if constants.get(2) == Some(&0xc) {
                    let t = &mut self.tally;
                    t.copies += 1;
                    match known {
                        None => t.unseen += 1,
                        Some((size, _)) => {
                            if self.slots.get(&from).is_some_and(|&at| value(at) != size) {
                                t.stale += 1;
                            }
                            for &(then, there, len) in &self.recent {
                                // (The same place again is a structure made
                                // anew where it was: not one on another.)
                                let over = (to + size).min(there + len).saturating_sub(to.max(there));
                                if over > 0 && there != to {
                                    if then == frame {
                                        t.same += 1;
                                    } else {
                                        t.near += 1;
                                    }
                                    t.over += over;
                                }
                            }
                            self.recent.push_back((frame, to, size));
                        }
                    }
                }
                self.say(format!("frame {frame} list {list:x}: copies {from:#x} to {to:#x} constants {:x?}, its size was {known:x?}", &constants[..constants.len().min(4)]));
            }
        }
    }
}

/// `VICTORY_MEMORY_DUMP=<folder>`: when a file `go` appears there, the arenas
/// as the card holds them are copied out and written (`arena-<n>.bin`), with
/// `pages.txt` (title page, arena, offset) and the structures the walking
/// programs were given: to look at the structures offline.
#[cfg(feature = "diagnostics")]
mod dump {
    use super::*;

    #[derive(Default)]
    pub(super) struct Dump {
        walked: std::collections::BTreeSet<u64>,
        /// Views the builder was given to write outside buffers: the first
        /// and the last frame, how often.
        pub(super) built: std::collections::BTreeMap<u64, (u64, u64, u64)>,
        /// The frame it is written at, and the copies.
        due: Option<(u64, Vec<(ID3D12Resource, usize)>)>,
        done: bool,
    }

    impl Dump {
        pub(super) fn walked(&mut self, addresses: &[u64]) {
            if !self.done && self.walked.len() < 64 {
                self.walked.extend(addresses);
            }
        }
    }

    pub(super) fn folder() -> Option<&'static std::path::PathBuf> {
        static FOLDER: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        FOLDER.get_or_init(|| std::env::var_os("VICTORY_MEMORY_DUMP").map(Into::into)).as_ref()
    }

    fn turn(buffer: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: the same pointer, not counted; the barrier is
                    // used while the buffer lives.
                    pResource: unsafe { std::mem::transmute_copy(buffer) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    impl Memory {
        /// At a list's first use: the copies are recorded into it.
        pub(super) fn dump(&mut self, list: &HostList, _: &[u64]) {
            let Some(folder) = folder() else { return };
            if let Some((due, _)) = &self.dump.due {
                if self.frame < *due {
                    return;
                }
                let copies = self.dump.due.take().map(|d| d.1).unwrap_or_default();
                let mut text = String::new();
                for a in &self.dump.walked {
                    text += &format!("walked {a:#x}\n");
                }
                for (a, (first, last, n)) in &self.dump.built {
                    text += &format!("built {a:#x} {first} {last} {n}\n");
                }
                for (a, p) in &self.packed {
                    text += &format!("packed {a:#x} {} {}\n", p.len, p.frame);
                }
                text += &format!("frame {}\n", self.frame);
                for (page, held) in &self.pages {
                    let arena = self.arenas.iter().position(|a| a.0 == held.copy).unwrap_or(usize::MAX);
                    let at = held.at - self.arenas[arena].1;
                    text += &format!("{:#x} {arena} {at:#x}\n", page * PAGE);
                }
                let _ = std::fs::write(folder.join("pages.txt"), text);
                for (n, (_, data)) in copies.iter().enumerate() {
                    // SAFETY: a mapping of an arena's bytes; the copies ran
                    // frames ago.
                    let bytes = unsafe { std::slice::from_raw_parts(*data as *const u8, ARENA as usize) };
                    let _ = std::fs::write(folder.join(format!("arena-{n}.bin")), bytes);
                }
                tracing::info!(arenas = copies.len(), "title memory by address: the arenas are written out");
                return;
            }
            if self.dump.done || !folder.join("go").exists() {
                return;
            }
            self.dump.done = true;
            let Some(host) = host() else { return };
            let mut copies = Vec::new();
            for &(n, _) in &self.arenas {
                let Some(shadow) = self.copy_shadow(n) else { continue };
                let buffer = &shadow.buffer;
                let Some((to, data)) = host.shared_buffer(ARENA) else { break };
                // SAFETY: an open list; live buffers of those sizes. The list
                // has not used the arena yet.
                unsafe {
                    crate::barstat::rb(&list.list, &[turn(buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.list.CopyBufferRegion(&to, 0, buffer, 0, ARENA);
                    crate::barstat::rb(&list.list, &[turn(buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                }
                list.keep(&to);
                copies.push((to, data as usize));
            }
            self.dump.due = Some((self.frame + 12, copies));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn size_pages_are_recorded_and_found_by_the_page() {
        // (Addresses of their own: the pages are kept for the process.)
        assert!(!super::in_size_pages(0x7777_1000, 8));
        super::size_page(0x7777_1234);
        assert!(super::in_size_pages(0x7777_1230, 8));
        assert!(super::in_size_pages(0x7777_1000, 4096));
        assert!(!super::in_size_pages(0x7777_1ffc, 8));
        assert!(!super::in_size_pages(0x7777_1230, 0));
        super::size_page(0x7777_2000);
        assert!(super::in_size_pages(0x7777_1ffc, 8));
        assert!(!super::in_size_pages(0x7777_2ffc, 8));
    }

    use super::*;

    /// A timed call is counted once with its time, and taking the numbers
    /// leaves them at zero for the next line.
    #[test]
    fn timings_are_taken_once() {
        use std::sync::atomic::AtomicU64;
        static WHAT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
        drop(timing::Timed::new(&WHAT));
        {
            let _timed = timing::Timed::new(&WHAT);
            std::hint::black_box(0);
        }
        let (calls, _nanos) = timing::take(&WHAT);
        assert_eq!(calls, 2);
        assert_eq!(timing::take(&WHAT), (0, 0));
    }

    #[test]
    fn a_piece_takes_what_changed() {
        let mut title = [7u8; PIECE];
        let mut ours = vec![0u8; PIECE];
        assert_eq!(merge(&title, &mut ours, true), PIECE / 4);
        assert_eq!(ours, title);
        assert_eq!(merge(&title, &mut ours, false), 0);
        // A dword of it.
        title[41] = 8;
        assert_eq!(merge(&title, &mut ours, false), 1);
        assert_eq!(ours, title);
    }

    #[test]
    fn a_packed_structure_is_known_by_its_header() {
        let header = |version: u32, nodes: u32| u64::from(version) | u64::from(nodes) << 32;
        assert_eq!(packed_len(header(0x8102_0006, 0x9a1a)), Some(0x9a1b * 64));
        // Unpacked, a top level, another version, no size, too big.
        assert_eq!(packed_len(header(0x8002_0006, 0x9a1a)), None);
        assert_eq!(packed_len(header(0x0000_0006, 5)), None);
        assert_eq!(packed_len(header(0x8102_0007, 5)), None);
        assert_eq!(packed_len(header(0x8102_0006, 0)), None);
        assert_eq!(packed_len(header(0x8102_0006, 1 << 21)), None);
    }

    #[test]
    fn fault_budget_and_switch_have_sane_defaults() {
        assert_eq!(fault_pages(None), 16 << 10);
        assert_eq!(fault_pages(Some(" 2 ")), 32);
        assert_eq!(fault_pages(Some("0")), 16 << 10);
        assert_eq!(fault_pages(Some("nope")), 16 << 10);
        assert!(recycle_faults(None));
        assert!(recycle_faults(Some("1")));
        assert!(!recycle_faults(Some(" 0 ")));
    }

    #[test]
    fn the_oldest_idle_fault_pages_go_back_first() {
        let mut held = Faults::default();
        for page in 1..=4 {
            held.add(page);
        }
        let gone = held.retire(2, |page| page == 2);
        assert_eq!(gone, [1, 3]);
        assert_eq!(held.len(), 2);
        assert!(held.live.contains(&2) && held.live.contains(&4));

        // A page given back with its packed structure is not counted twice.
        held.forgot(4);
        held.add(5);
        let gone = held.retire(1, |page| page == 5);
        assert_eq!(gone, [2]);
        assert_eq!(held.len(), 1);
        assert!(held.live.contains(&5));
    }

    #[derive(Default)]
    struct MockList(std::cell::RefCell<HashSet<usize>>);

    impl ListTracker for MockList {
        fn first_use(&self, key: usize) -> bool {
            self.0.borrow_mut().insert(key)
        }

        fn used(&self, key: usize) -> bool {
            self.0.borrow().contains(&key)
        }
    }

    #[test]
    fn prefilter_dispatch_deduplicates_constants_and_addresses() {
        let list = MockList::default();
        // Pair (0x0002_0100, 0x1) -> 0x1_0002_0100 (page 0x1_0002).
        // Pair (0x0002_0800, 0x1) -> same page 0x1_0002, deduplicated.
        // Shifted 0x0200_0040 -> 0x2_0000_4000 (page 0x2_0000), builder-only.
        let constants = [0x0002_0100u32, 0x1, 0x0002_0800, 0x1, 0x0200_0040];
        let reads_plan = prefilter_dispatch(&list, &[], &[], &constants, Use::Reads, |_| None);
        assert_eq!(reads_plan.constants, [0x1_0002_0100]);

        // Builder pass picks up the shifted 256B constant, while page 0x1_0002 is already recorded.
        let builds_plan = prefilter_dispatch(
            &list,
            &[0x3_0000_0000, 0x0000_8000],
            &[],
            &constants,
            Use::Builds { back: false },
            |_| None,
        );
        assert_eq!(builds_plan.constants, [0x2_0000_4000]);
        assert_eq!(builds_plan.addresses.len(), 1);
        assert_eq!(builds_plan.addresses[0].at, 0x3_0000_0000);
        assert!(builds_plan.addresses[0].do_land);
        assert_eq!(builds_plan.addresses[0].named2, Named2::CheckIfNotPacked);
        // Simulate unpacked resolution claiming `named_key(2, at)`.
        assert!(list.first_use(named_key(2, 0x3_0000_0000)));

        // Repeating the exact same dispatch on the warm list produces an empty plan and
        // never queries `in_buffer`.
        let in_buf_queries = std::cell::Cell::new(0usize);
        let warm_plan = prefilter_dispatch(
            &list,
            &[0x3_0000_0000],
            &[],
            &constants,
            Use::Builds { back: false },
            |_| {
                in_buf_queries.set(in_buf_queries.get() + 1);
                None
            },
        );
        assert!(warm_plan.is_empty());
        assert_eq!(in_buf_queries.get(), 0);
    }

    #[test]
    fn prefilter_dispatch_defers_same_page_named2_until_packed_check() {
        let list = MockList::default();
        let (a1, a2) = (0x4_0000_0000u64, 0x4_0000_0400u64);
        let plan = prefilter_dispatch(
            &list,
            &[a1, a2],
            &[],
            &[],
            Use::Builds { back: false },
            |_| None,
        );
        assert_eq!(plan.addresses.len(), 2);
        assert_eq!(plan.addresses[0].named2, Named2::CheckIfNotPacked);
        assert_eq!(plan.addresses[1].named2, Named2::CheckIfNotPacked);
        assert!(!list.used(named_key(2, a1)));

        // If `a1` turns out to be a packed structure, `ready` skips `named(2)` on `a1`,
        // leaving `a2` (unpacked on the same 64 KiB page) free to claim `named(2)`.
        let packed_flags = [true, false];
        let mut named2_ran = Vec::new();
        for (work, is_packed) in plan.addresses.iter().zip(packed_flags) {
            let run = match work.named2 {
                Named2::Skip => false,
                Named2::Run => !is_packed,
                Named2::CheckIfNotPacked => !is_packed && list.first_use(named_key(2, work.at)),
            };
            if run {
                named2_ran.push(work.at);
            }
        }
        assert_eq!(named2_ran, [a2]);

        // When an in-buffer address on a page already claimed `named(2)`, a following
        // outside-buffer address on the same page skips `named(2)` immediately.
        let list2 = MockList::default();
        let (buf_addr, arena_addr) = (0x5_0000_0000u64, 0x5_0000_2000u64);
        let plan2 = prefilter_dispatch(
            &list2,
            &[buf_addr, arena_addr],
            &[],
            &[],
            Use::Builds { back: false },
            |at| (at == buf_addr).then_some((buf_addr, 4096)),
        );
        assert_eq!(plan2.addresses.len(), 2);
        assert_eq!(plan2.addresses[0].named2, Named2::Run);
        assert_eq!(plan2.addresses[1].named2, Named2::Skip);
    }

    #[test]
    fn prefilter_dispatch_tracks_written_and_small_buffers() {
        let list = MockList::default();
        let small_start = 0x6_0000_0000u64;
        let (w1, w2) = (small_start + 0x100, small_start + 0x200);
        let big_start = 0x7_0000_0000u64;

        let plan = prefilter_dispatch(
            &list,
            &[w1, w2, big_start],
            &[w1, w2, big_start],
            &[],
            Use::Builds { back: true },
            |at| {
                if at < big_start {
                    Some((small_start, BACK))
                } else {
                    Some((big_start, BACK + 4096))
                }
            },
        );
        assert_eq!(plan.addresses.len(), 3);
        // First written address in `small_start` triggers `do_small`; second in same buffer does not.
        assert!(plan.addresses[0].do_written && plan.addresses[0].do_small);
        assert!(plan.addresses[1].do_written && !plan.addresses[1].do_small);
        // Buffer larger than `BACK` never triggers `do_small`.
        assert!(plan.addresses[2].do_written && !plan.addresses[2].do_small);

        // `back: false` never sets `do_small`.
        let list_no_back = MockList::default();
        let plan_no_back = prefilter_dispatch(
            &list_no_back,
            &[w1],
            &[w1],
            &[],
            Use::Builds { back: false },
            |_| Some((small_start, 4096)),
        );
        assert!(plan_no_back.addresses[0].do_written && !plan_no_back.addresses[0].do_small);
    }

    #[test]
    fn fast_state_hits_when_warm_and_invalidates_on_every_guard() {
        let fast = ReadyFastState::new();
        let list = MockList::default();
        let heap_key = 0xCAFE_1000usize;

        // Uninitialized fixed state -> miss.
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_none());

        fast.set_fixed(0xDEAD_0000, 0xBEEF_0000);
        fast.set_frame(7);
        fast.set_copies_len(3);
        fast.set_page_counts(SPARE, SPARE + 16);
        fast.set_heap_run(heap_key, 64, 3);

        // Fresh list without `READ` or `bring_up_key(3)` -> miss.
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_none());
        list.first_use(READ);
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_none());
        list.first_use(bring_up_key(3));

        // Warm hit for both `Reads` and `Builds`.
        let r0 = fast.try_ready(7, false, heap_key, &list, false).expect("warm read hit");
        assert_eq!((r0.directory, r0.faults, r0.base), (0xDEAD_0000, 0xBEEF_0000, 64));
        let r1 = fast.try_ready(7, true, heap_key, &list, false).expect("warm build hit");
        assert_eq!(r1.base, 64);
        assert_eq!(fast.take_uses(), [1, 1]);
        assert_eq!(fast.take_uses(), [0, 0]);

        // Diagnostics active -> miss.
        assert!(fast.try_ready(7, false, heap_key, &list, true).is_none());
        // New frame -> miss.
        assert!(fast.try_ready(8, false, heap_key, &list, false).is_none());
        // Unknown heap -> miss.
        assert!(fast.try_ready(7, false, heap_key + 1, &list, false).is_none());

        // Low `free_pages` invalidates `Builds` (to allocate an arena), unless `another` already failed this frame;
        // `Reads` still hits.
        fast.set_page_counts(SPARE - 1, SPARE + 16);
        assert!(fast.try_ready(7, true, heap_key, &list, false).is_none());
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_some());
        fast.another_failed_frame.store(7, Relaxed);
        assert!(fast.try_ready(7, true, heap_key, &list, false).is_some());
        fast.set_page_counts(SPARE, SPARE + 16);

        // Growing `copies_len` invalidates until both heap UAVs and list `bring_up` catch up.
        fast.set_copies_len(4);
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_none());
        fast.set_heap_run(heap_key, 64, 4);
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_none());
        list.first_use(bring_up_key(4));
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_some());

        // Releasing the heap invalidates.
        fast.remove_heap_run(heap_key);
        assert!(fast.try_ready(7, false, heap_key, &list, false).is_none());
    }

    #[test]
    fn sweep_page_valid_rejects_concurrent_updates_and_aba_remaps() {
        let base_held = || Held {
            at: 0x2000_0000,
            copy: 2,
            taken: 15,
            looked: 19,
            born: 4,
            owners: 0,
            theirs: false,
            generation: 11,
        };
        let snap = SweepPage {
            page: 0x1_0042,
            at: 0x2000_0000,
            copy: 2,
            born: 4,
            taken: 15,
            looked: 19,
            generation: 11,
        };
        assert!(sweep_page_valid(&base_held(), &snap, 20));

        // Concurrent `take` or dirty `bring` bumps `generation`.
        let mut bumped = base_held();
        bumped.generation = 12;
        assert!(!sweep_page_valid(&bumped, &snap, 20));

        // Concurrent clean `bring` updates `looked` to `frame` without bumping `generation`.
        let mut looked_this_frame = base_held();
        looked_this_frame.looked = 20;
        assert!(!sweep_page_valid(&looked_this_frame, &snap, 20));

        // Concurrent frame advance + `bring` on frame 21 must not be rolled back by frame 20's sweep.
        let mut looked_later_frame = base_held();
        looked_later_frame.looked = 21;
        assert!(!sweep_page_valid(&looked_later_frame, &snap, 20));

        // ABA release + re-hold onto the exact same `(copy, at)` gets a fresh monotonic `generation`.
        let mut aba_reheld = base_held();
        aba_reheld.generation = 13;
        assert!(!sweep_page_valid(&aba_reheld, &snap, 20));
    }


    #[test]
    fn bounded_lru_eviction_picks_oldest_non_pinned_pages_and_respects_bound() {
        let mut pages = HashMap::new();
        let make = |born, looked, owners, theirs| Held {
            at: 0x1000_0000,
            copy: 0,
            taken: 1,
            looked,
            born,
            owners,
            theirs,
            generation: 1,
        };
        let frame = 100;
        // Pinned: packed owner, theirs flag, young born, young looked.
        pages.insert(1, make(10, 20, 1, false));
        pages.insert(2, make(10, 20, 0, true));
        pages.insert(3, make(97, u64::MAX, 0, false));
        pages.insert(4, make(10, 96, 0, false));
        // Evictable with distinct recencies: page 10 (recency 15), page 11 (recency 30), page 12 (recency 50).
        pages.insert(12, make(5, 50, 0, false));
        pages.insert(10, make(15, u64::MAX, 0, false));
        pages.insert(11, make(10, 30, 0, false));

        // Bound of 2 selects strictly the 2 oldest non-pinned pages in LRU order.
        let victims = select_lru_eviction_candidates(&pages, frame, 2);
        assert_eq!(victims, vec![10, 11]);

        // Unbounded request still skips all pinned pages and respects EVICT_BATCH.
        let all_victims = select_lru_eviction_candidates(&pages, frame, EVICT_BATCH + 64);
        assert_eq!(all_victims, vec![10, 11, 12]);
    }

    #[test]
    fn clear_directory_entry_zeroes_entry_immediately() {
        let mut dir = [0u32; 8];
        // Populate page 1 and page 2 entries with non-zero copy index and offset.
        dir[2] = 5;
        dir[3] = 0x1_0000;
        dir[4] = 6;
        dir[5] = 0x2_0000;
        // SAFETY: `dir` has 8 u32s; index 2..4 is a valid 8-byte aligned directory entry.
        unsafe { clear_directory_entry(dir.as_mut_ptr().add(2)) };
        assert_eq!((dir[2], dir[3]), (0, 0));
        assert_eq!((dir[4], dir[5]), (6, 0x2_0000));
    }

    #[test]
    fn ws_trim_controller_enforces_single_flight_cooldowns_and_emergency_escalation() {
        let mut ctrl = WsTrimController::new();
        let inc = WsTrimRequest { kind: WsTrimKind::Incremental, force: false };
        let emg = WsTrimRequest { kind: WsTrimKind::EmergencyFull, force: false };
        let forced = WsTrimRequest { kind: WsTrimKind::EmergencyFull, force: true };

        // Disabled blocks automatic trims, while explicit forced trim still schedules unless in flight.
        assert!(!ctrl.can_schedule(inc, false, false, 1_000));
        assert!(ctrl.can_schedule(forced, false, false, 1_000));
        assert!(!ctrl.can_schedule(forced, true, true, 1_000));

        // First incremental run is allowed immediately when idle.
        assert!(ctrl.can_schedule(inc, false, true, 1_000));
        assert!(!ctrl.can_schedule(inc, true, true, 1_000));

        // High-yield completion (>= 512 MiB) applies normal 30 s incremental cooldown.
        ctrl.record_completion(WsTrimKind::Incremental, 2_000, WS_LOW_YIELD_BYTES);
        assert!(!ctrl.can_schedule(inc, false, true, 2_000 + WS_INCREMENTAL_COOLDOWN_MS - 1));
        assert!(ctrl.can_schedule(inc, false, true, 2_000 + WS_INCREMENTAL_COOLDOWN_MS));
        // Emergency full trim can still escalate immediately when commit turns critical.
        assert!(ctrl.can_schedule(emg, false, true, 5_000));

        // Low-yield emergency completion (< 512 MiB) enforces 60 s emergency anti-thrash cooldown
        // and 90 s incremental low-yield cooldown.
        ctrl.record_completion(WsTrimKind::EmergencyFull, 10_000, 64 << 20);
        assert!(!ctrl.can_schedule(emg, false, true, 10_000 + WS_EMERGENCY_COOLDOWN_MS));
        assert!(!ctrl.can_schedule(emg, false, true, 10_000 + WS_EMERGENCY_LOW_YIELD_COOLDOWN_MS - 1));
        assert!(ctrl.can_schedule(emg, false, true, 10_000 + WS_EMERGENCY_LOW_YIELD_COOLDOWN_MS));
        assert!(!ctrl.can_schedule(inc, false, true, 10_000 + WS_LOW_YIELD_COOLDOWN_MS - 1));
        assert!(ctrl.can_schedule(inc, false, true, 10_000 + WS_LOW_YIELD_COOLDOWN_MS));
    }

    #[test]
    fn coalesce_free_arena_spans_merges_adjacent_pages() {
        let p = PAGE as usize;
        let slots = vec![
            (0, 0x1000_0000 + 2 * p),
            (0, 0x1000_0000),
            (0, 0x1000_0000 + p),
            (1, 0x2000_0000),
            (0, 0x1000_0000 + p),
        ];
        assert_eq!(
            coalesce_free_arena_spans(&slots),
            vec![(0x1000_0000, 3 * p), (0x2000_0000, p)]
        );
        assert!(coalesce_free_arena_spans(&[]).is_empty());
    }

    #[test]
    fn defer_memory_land_batches_addresses_and_splits_across_title_written() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let Ok(list) = host.new_list() else {
            return;
        };
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let make_batch = |events: &Arc<Mutex<Vec<String>>>| {
            let events = Arc::clone(events);
            move |batch: Arc<Mutex<Vec<u64>>>| -> Box<dyn Fn() + Send + 'static> {
                Box::new(move || {
                    let addrs = batch.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    events.lock().unwrap_or_else(|e| e.into_inner()).push(format!("land:{addrs:x?}"));
                })
            }
        };

        // Three dispatches in the same epoch share a single deferred batch in recorded order.
        list.defer_memory_land(0x1_0000_0100, make_batch(&events));
        list.defer_memory_land(0x1_0000_0200, make_batch(&events));
        list.defer_memory_land(0x1_0000_0300, make_batch(&events));

        // `HostList::defer` invokes `Deferred::title_written`, splitting the batch.
        {
            let events = Arc::clone(&events);
            list.defer(move || {
                events.lock().unwrap_or_else(|e| e.into_inner()).push("title_write".into());
            });
        }

        // Subsequent dispatches start a second batch after the title write.
        list.defer_memory_land(0x1_0000_0400, make_batch(&events));
        list.defer_memory_land(0x1_0000_0500, make_batch(&events));

        list.run_host_steps_for_test();
        assert_eq!(
            *events.lock().unwrap_or_else(|e| e.into_inner()),
            vec![
                "land:[100000100, 100000200, 100000300]",
                "title_write",
                "land:[100000400, 100000500]",
            ]
        );

        // Repeatable execution before reset sees the exact same batches without draining them.
        events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        list.run_host_steps_for_test();
        assert_eq!(events.lock().unwrap_or_else(|e| e.into_inner()).len(), 3);

        list.close();
        list.reset();
        events.lock().unwrap_or_else(|e| e.into_inner()).clear();
        list.run_host_steps_for_test();
        assert!(events.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    #[ignore = "synthetic multi-threaded contention benchmark"]
    fn bench_memory_ready_multithreaded_contention() {
        use std::sync::Barrier;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };

        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        const THREADS: usize = 4;
        const DISPATCHES_PER_THREAD: usize = 150;
        const SYNTH_PAGES: usize = 512;
        const WARMUP_FRAMES: usize = 10;
        const BENCH_FRAMES: usize = 120;

        struct SynthAlloc {
            base: usize,
            pages: usize,
        }
        impl Drop for SynthAlloc {
            fn drop(&mut self) {
                let mut guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(m) = guard.as_mut() {
                    let first = self.base as u64 / PAGE;
                    for p in first..first + self.pages as u64 {
                        m.release(p);
                    }
                    m.order.retain(|&p| p < first || p >= first + self.pages as u64);
                }
                drop(guard);
                // SAFETY: synthetic allocation owned exclusively by this benchmark.
                unsafe {
                    VirtualFree(self.base as *mut _, 0, MEM_RELEASE);
                }
            }
        }

        let Some(host) = crate::host::host() else {
            eprintln!("skipping benchmark: no D3D12 host adapter");
            return;
        };

        // Reserve 512 synthetic write-watched 64 KiB pages inside `[4 GiB, 128 GiB)`.
        let mut base = 0usize;
        for gb in 8u64..120 {
            let hint = (gb << 30) as *const core::ffi::c_void;
            // SAFETY: probing unused high virtual address hints with `VirtualAlloc`.
            let ptr = unsafe {
                VirtualAlloc(
                    hint,
                    SYNTH_PAGES * PAGE as usize,
                    MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                    PAGE_READWRITE,
                )
            } as usize;
            if ptr >= (1usize << 32)
                && ptr + SYNTH_PAGES * PAGE as usize <= (u64::from(MEMORY_PAGES - 1) * PAGE) as usize
                && ptr.is_multiple_of(PAGE as usize)
            {
                base = ptr;
                break;
            }
            if ptr != 0 {
                // SAFETY: freeing non-matching allocation immediately.
                unsafe {
                    VirtualFree(ptr as *mut _, 0, MEM_RELEASE);
                }
            }
        }
        assert_ne!(base, 0, "failed to allocate synthetic write-watched pages in 4..120 GiB");
        let synth = SynthAlloc { base, pages: SYNTH_PAGES };

        let owned_heap = HostHeap::new(false, 16_384).expect("host view heap");
        let host_heap = &owned_heap;

        // Warm `Memory` and map all 512 synthetic pages into arenas so every frame's sweep
        // inspects `SYNTH_PAGES / SWEEP = 4` pages.
        let first_page = synth.base as u64 / PAGE;
        let warm_addr = synth.base as u64;
        let warm_list = host.new_list().expect("host list");
        assert!(ready(&warm_list, host_heap, &[warm_addr], &[], &[], Use::Builds { back: false }, None).is_some());
        {
            let mut guard = take();
            let m = guard.as_mut().expect("memory initialized");
            for p in first_page..first_page + SYNTH_PAGES as u64 {
                assert!(m.map(p));
            }
            m.bring(first_page, first_page + SYNTH_PAGES as u64);
        }
        warm_list.close();
        warm_list.reset();

        // Per-thread synthetic dispatch arguments (4 root views + 6 root constants naming already-mapped pages).
        let thread_args: Vec<([u64; 4], [u64; 1], [u32; 6])> = (0..THREADS)
            .map(|t| {
                let p = synth.base as u64 + (t as u64 * 16) * PAGE;
                let addrs = [p, p + PAGE, p + 2 * PAGE, p + 3 * PAGE];
                let written = [p + 4 * PAGE];
                let c_addr = p + 5 * PAGE;
                let constants = [
                    c_addr as u32,
                    (c_addr >> 32) as u32,
                    ((p + 6 * PAGE) >> 8) as u32,
                    0,
                    0,
                    0,
                ];
                (addrs, written, constants)
            })
            .collect();

        // 1. Measure legacy lock-per-call + in-lock `look_again` baseline on the identical workload.
        let barrier = Barrier::new(THREADS + 1);
        let mut legacy_wall = std::time::Duration::ZERO;
        std::thread::scope(|s| {
            for &(addrs, written, constants) in &thread_args {
                let barrier = &barrier;
                s.spawn(move || {
                    let list = crate::host::host().unwrap().new_list().expect("worker host list");
                    for f in 0..(WARMUP_FRAMES + BENCH_FRAMES) {
                        list.close();
                        list.reset();
                        if f == WARMUP_FRAMES {
                            barrier.wait();
                        }
                        barrier.wait();
                        let frame = crate::frame::current();
                        for _ in 0..DISPATCHES_PER_THREAD {
                            let _timed = timing::Timed::new(&timing::READY);
                            let mut guard = take();
                            let m = guard.as_mut().unwrap();
                            if m.frame != frame {
                                m.frame = frame;
                                m.refused.clear();
                                m.take_faults();
                                for _ in 0..m.order.len().div_ceil(SWEEP) {
                                    m.sweep = (m.sweep + 1) % m.order.len();
                                    let page = m.order[m.sweep];
                                    if m.pages.contains_key(&page) {
                                        m.bring(page, page + 1);
                                    }
                                }
                            }
                            for (i, &c) in constants.iter().enumerate() {
                                if let Some(&high) = constants.get(i + 1)
                                    && (1..=0x1F).contains(&high)
                                    && c >= 0x1_0000
                                {
                                    let at = u64::from(c) | u64::from(high) << 32;
                                    if list.first_use(named_key(1, at)) {
                                        m.ready(at, 1);
                                    }
                                }
                                if (0x0100_0000..0x2000_0000).contains(&c) {
                                    let at = u64::from(c) << 8;
                                    if list.first_use(named_key(1, at)) {
                                        m.ready(at, 1);
                                    }
                                }
                            }
                            for &at in &addrs {
                                let _ = list.first_use(land_key(at));
                                if written.contains(&at) && list.first_use(written_key(at)) {
                                    m.opens(at);
                                }
                                if list.first_use(named_key(2, at)) {
                                    m.ready(at, VIEW);
                                }
                            }
                            let _ = list.first_use(READ);
                            let _ = list.first_use(bring_up_key(m.copies_epoch));
                            std::hint::black_box(m.faults.2);
                        }
                        barrier.wait();
                    }
                    list.close();
                    list.reset();
                });
            }
            for f in 0..(WARMUP_FRAMES + BENCH_FRAMES) {
                // Dirty 2 synthetic pages per frame so the frame sweep merges real writes too.
                let dirty_a = synth.base + ((f * 7) % SYNTH_PAGES) * PAGE as usize;
                let dirty_b = synth.base + ((f * 7 + 1) % SYNTH_PAGES) * PAGE as usize;
                // SAFETY: within `synth` committed region.
                unsafe {
                    (dirty_a as *mut u64).write_volatile(f as u64 + 1);
                    (dirty_b as *mut u64).write_volatile(f as u64 + 2);
                }
                let _ = crate::frame::wait(std::ptr::null(), 0, 0, std::ptr::null(), 2, std::ptr::null_mut());
                if f == WARMUP_FRAMES {
                    let _ = timing::take(&timing::READY);
                    let _ = timing::take(&timing::WAIT);
                    HELD.store(0, Relaxed);
                    WAITED.store(0, Relaxed);
                    barrier.wait();
                }
                let t0 = std::time::Instant::now();
                barrier.wait();
                barrier.wait();
                if f >= WARMUP_FRAMES {
                    legacy_wall += t0.elapsed();
                }
            }
        });
        let (leg_calls, leg_ready_ns) = timing::take(&timing::READY);
        let (leg_waits, _) = timing::take(&timing::WAIT);
        let leg_held_ns = HELD.swap(0, Relaxed);
        let leg_waited_ns = WAITED.swap(0, Relaxed);

        // 2. Measure optimized `memory::ready()` on the identical 4 threads x 150 dispatches/frame workload.
        let mut opt_wall = std::time::Duration::ZERO;
        std::thread::scope(|s| {
            for &(addrs, written, constants) in &thread_args {
                let barrier = &barrier;
                s.spawn(move || {
                    let list = crate::host::host().unwrap().new_list().expect("worker host list");
                    for f in 0..(WARMUP_FRAMES + BENCH_FRAMES) {
                        list.close();
                        list.reset();
                        if f == WARMUP_FRAMES {
                            barrier.wait();
                        }
                        barrier.wait();
                        for _ in 0..DISPATCHES_PER_THREAD {
                            let r = ready(
                                &list,
                                host_heap,
                                &addrs,
                                &written,
                                &constants,
                                Use::Builds { back: false },
                                None,
                            )
                            .expect("ready");
                            std::hint::black_box(r.base);
                        }
                        barrier.wait();
                    }
                    list.close();
                    list.reset();
                });
            }
            for f in 0..(WARMUP_FRAMES + BENCH_FRAMES) {
                let dirty_a = synth.base + ((f * 7) % SYNTH_PAGES) * PAGE as usize;
                let dirty_b = synth.base + ((f * 7 + 1) % SYNTH_PAGES) * PAGE as usize;
                // SAFETY: within `synth` committed region.
                unsafe {
                    (dirty_a as *mut u64).write_volatile((f + 10_000) as u64);
                    (dirty_b as *mut u64).write_volatile((f + 20_000) as u64);
                }
                let _ = crate::frame::wait(std::ptr::null(), 0, 0, std::ptr::null(), 2, std::ptr::null_mut());
                if f == WARMUP_FRAMES {
                    let _ = timing::take(&timing::READY);
                    let _ = timing::take(&timing::WAIT);
                    HELD.store(0, Relaxed);
                    WAITED.store(0, Relaxed);
                    barrier.wait();
                }
                let t0 = std::time::Instant::now();
                barrier.wait();
                barrier.wait();
                if f >= WARMUP_FRAMES {
                    opt_wall += t0.elapsed();
                }
            }
        });
        let (opt_calls, opt_ready_ns) = timing::take(&timing::READY);
        let (opt_waits, _) = timing::take(&timing::WAIT);
        let opt_held_ns = HELD.swap(0, Relaxed);
        let opt_waited_ns = WAITED.swap(0, Relaxed);

        release_heap(std::ptr::from_ref(host_heap) as usize);

        let frames = BENCH_FRAMES as f64;
        let leg_wall_ms = legacy_wall.as_secs_f64() * 1e3 / frames;
        let opt_wall_ms = opt_wall.as_secs_f64() * 1e3 / frames;
        eprintln!(
            "\n=== Synthetic memory::ready() Contention Benchmark ({THREADS} threads x {DISPATCHES_PER_THREAD} dispatches = {} calls/frame, {BENCH_FRAMES} frames, {SYNTH_PAGES} mapped pages) ===",
            THREADS * DISPATCHES_PER_THREAD
        );
        eprintln!(
            "Legacy serialized : wall {:7.3} ms/f | ready CPU {:7.3} ms/f ({:.0} calls/f) | waits {:6.1}/f | waited {:7.3} ms/f | held {:7.3} ms/f",
            leg_wall_ms,
            leg_ready_ns as f64 / 1e6 / frames,
            leg_calls as f64 / frames,
            leg_waits as f64 / frames,
            leg_waited_ns as f64 / 1e6 / frames,
            leg_held_ns as f64 / 1e6 / frames,
        );
        eprintln!(
            "Optimized Phase 2 : wall {:7.3} ms/f | ready CPU {:7.3} ms/f ({:.0} calls/f) | waits {:6.1}/f | waited {:7.3} ms/f | held {:7.3} ms/f",
            opt_wall_ms,
            opt_ready_ns as f64 / 1e6 / frames,
            opt_calls as f64 / frames,
            opt_waits as f64 / frames,
            opt_waited_ns as f64 / 1e6 / frames,
            opt_held_ns as f64 / 1e6 / frames,
        );
        eprintln!(
            "Improvement       : wall {:.2}x faster | ready CPU {:.2}x lower | mutex waits -{:.1}% | mutex waited -{:.1}%",
            leg_wall_ms / opt_wall_ms.max(1e-6),
            (leg_ready_ns as f64) / (opt_ready_ns.max(1) as f64),
            (1.0 - (opt_waits as f64) / (leg_waits.max(1) as f64)) * 100.0,
            (1.0 - (opt_waited_ns as f64) / (leg_waited_ns.max(1) as f64)) * 100.0,
        );
        assert_eq!(opt_calls as usize, THREADS * DISPATCHES_PER_THREAD * BENCH_FRAMES);
        assert!(opt_waits < leg_waits, "expected fewer mutex waits ({opt_waits} vs {leg_waits})");
    }
    #[test]
    fn orphan_copy_requires_non_arena_sole_owner_and_idle_frames() {
        for holders in [2usize, 3, 64] {
            assert!(!super::is_orphan_copy(false, holders, 0, 0));
            assert!(!super::is_orphan_copy(false, holders, 0, super::ORPHAN_IDLE_FRAMES));
            assert!(!super::is_orphan_copy(false, holders, 0, u64::from(u32::MAX)));
        }
        // Arenas are permanent and never reclaimed as orphans even with strong_count == 1.
        assert!(!super::is_orphan_copy(true, 1, 0, 100 * super::ORPHAN_IDLE_FRAMES));

        let used = 100u64;
        for now in used..used + super::ORPHAN_IDLE_FRAMES {
            assert!(!super::is_orphan_copy(false, 1, used, now));
        }
        assert!(super::is_orphan_copy(false, 1, used, used + super::ORPHAN_IDLE_FRAMES));
        assert!(super::is_orphan_copy(false, 1, used, used + 10 * super::ORPHAN_IDLE_FRAMES));
        assert!(!super::is_orphan_copy(false, 1, used, used - 1));
    }
}
