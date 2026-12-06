//! Deferred GPU object retirement and bounded background COM reaper
//! (`gamingwithhomie/larp` 45002a1, ecc6949, 8a34675, GPL-3.0-or-later).
//!
//! Splits retirement into:
//! - [`retire_sync`]: pool-return drops (`BudgetFree`, `pagebuf::Leaving`,
//!   `tiles::RetiringRuns`, `texback::RetiredReadBack`) that run synchronously
//!   inside [`bury`] as soon as their submission finishes so slab/tile/readback
//!   slots never sit behind slow WDDM `Release()` calls;
//! - [`retire`] / [`retire_bytes`] / [`retire_resource`]: COM/WDDM resources
//!   and `Shadow` buffers handed to a single `THREAD_PRIORITY_BELOW_NORMAL`
//!   `"victory-bury"` worker bounded by both `MAX_PENDING_BATCHES` (`64`) and a
//!   byte ceiling (`VICTORY_REAPER_MB`, default `64 MiB`), falling back to
//!   inline drop when over budget.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DIMENSION_BUFFER, ID3D12Resource};

use super::{FINISHED, STARTED, relay_timing, uav_pool};

const RETIRED_SHARDS: usize = 16;
const MAX_PENDING_BATCHES: usize = 256;
const DEFAULT_REAPER_MB: usize = 512;
const LIMITED_RAM_REAPER_MB: usize = 192;
const REAPER_WORKERS: usize = 2;

static RETIRED: [Mutex<RetirementQueue<Retired>>; RETIRED_SHARDS] =
    [const { Mutex::new(RetirementQueue::new()) }; RETIRED_SHARDS];

/// Pool-return closures/wrappers whose `Drop` returns memory to an internal
/// reuse pool rather than calling WDDM `DestroyAllocation`. Always drained
/// synchronously inside [`bury`].
static RETIRED_SYNC: Mutex<RetirementQueue<Box<dyn std::any::Any + Send>>> =
    Mutex::new(RetirementQueue::new());

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
pub(super) static RETIREMENTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Approximate resource bytes currently queued in `"victory-bury"`.
static REAPER_BYTES: AtomicUsize = AtomicUsize::new(0);

fn reaper_byte_budget() -> usize {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let default = if crate::residency::limited_host_ram() {
            LIMITED_RAM_REAPER_MB
        } else {
            DEFAULT_REAPER_MB
        };
        std::env::var("VICTORY_REAPER_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(default)
            .saturating_mul(1024 * 1024)
    })
}

fn retired_shard() -> &'static Mutex<RetirementQueue<Retired>> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static INDEX: usize = NEXT.fetch_add(1, Ordering::Relaxed) & (RETIRED_SHARDS - 1);
    }
    &RETIRED[INDEX.with(|&i| i)]
}

#[allow(dead_code)]
struct SendResource(ID3D12Resource);

#[allow(dead_code)]
enum Retired {
    Any( usize, Box<dyn std::any::Any + Send> ),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    Resource( usize, SendResource ),
}

impl Retired {
    #[inline]
    fn bytes(&self) -> usize {
        match self {
            Self::Any(b, _) | Self::Resource(b, _) => *b,
        }
    }
}

/// Dispatches an already-idle object (such as trimmed spare D3D12 upload/UAV
/// buffers) directly onto `"victory-bury"` without waiting `bury_lag()`
/// submissions, falling back to inline drop only if the reaper queue is full
/// or over [`reaper_byte_budget`].
pub(crate) fn reap_async<T: Send + 'static>(bytes: usize, object: T) {
    let budget = reaper_byte_budget();
    if budget > 0
        && try_reserve_reaper_bytes(&REAPER_BYTES, bytes, budget)
        && let Some(pool) = bury_pool()
    {
        let item = (0u64, Retired::Any(bytes, Box::new(object)));
        let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() < MAX_PENDING_BATCHES {
            q.push_back((bytes, vec![item]));
            drop(q);
            pool.ready.notify_one();
            return;
        }
        drop(q);
        if bytes != 0 {
            REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        }
        drop(item);
        return;
    }
    drop(object);
}

/// Drops `object` once every submission running now has finished: at once
/// if none is (and `bury_lag() == 0`).
pub(crate) fn retire<T: Send + 'static>(object: T) {
    retire_bytes(0, object);
}

/// Like [`retire`], accounting `bytes` toward the `"victory-bury"` byte budget.
pub(crate) fn retire_bytes<T: Send + 'static>(bytes: usize, object: T) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    retired_shard()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Any(bytes, Box::new(object))));
}

/// Retires a pool-return guard (`BudgetFree`, `pagebuf::Leaving`,
/// `tiles::RetiringRuns`, `texback::RetiredReadBack`) that executes
/// synchronously inside [`bury`] on the burying thread rather than queuing
/// behind heavy COM `Release()` batches on `"victory-bury"`.
pub(crate) fn retire_sync<T: Send + 'static>(object: T) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    RETIRED_SYNC
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Box::new(object)));
}

/// [`retire`] for a `D3D12` resource without per-slot `Box` allocation.
pub(crate) fn retire_resource(object: ID3D12Resource) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    // SAFETY: `object` is a live `ID3D12Resource` handle.
    let desc = unsafe { object.GetDesc() };
    let bytes = if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        desc.Width as usize
    } else {
        0
    };
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    retired_shard()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Resource(bytes, SendResource(object))));
}

/// How many submissions later than it could an object let go is dropped, and a
/// host list that has run is reset (`VICTORY_BURY_LAG=0`: immediate).
pub(super) fn bury_lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        let default = if crate::residency::limited_host_ram() { 16 } else { 64 };
        std::env::var("VICTORY_BURY_LAG")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    })
}

struct BuryPool {
    queue: Mutex<VecDeque<(usize, Vec<(u64, Retired)>)>>,
    ready: Condvar,
}

fn bury_pool() -> Option<&'static BuryPool> {
    static POOL: OnceLock<Option<&'static BuryPool>> = OnceLock::new();
    *POOL.get_or_init(|| {
        let pool: &'static BuryPool = Box::leak(Box::new(BuryPool {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
        }));
        let mut spawned = 0usize;
        for worker in 0..REAPER_WORKERS {
            let ok = std::thread::Builder::new()
                .name(format!("victory-bury-{worker}"))
                .spawn(move || {
                    #[cfg(windows)]
                    // SAFETY: lowers only this background reaper thread's priority.
                    unsafe {
                        use windows::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                        };
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    loop {
                        let item = {
                            let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                            while q.is_empty() {
                                q = pool.ready.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                            q.pop_front()
                        };
                        if let Some((bytes, batch)) = item {
                            drop(batch);
                            if bytes != 0 {
                                REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
                            }
                        }
                    }
                })
                .is_ok();
            if ok {
                spawned += 1;
            }
        }
        (spawned > 0).then_some(pool)
    })
}

/// Checks whether a batch of `batch_bytes` can be admitted under `budget`
/// given `queued_bytes` (`REAPER_BYTES` atomic reservation helper).
#[inline]
fn try_reserve_reaper_bytes(counter: &AtomicUsize, batch_bytes: usize, budget: usize) -> bool {
    if budget == 0 || batch_bytes > budget {
        return false;
    }
    if batch_bytes == 0 {
        return counter.load(Ordering::Relaxed) <= budget;
    }
    let prev = counter.fetch_add(batch_bytes, Ordering::Relaxed);
    if prev.saturating_add(batch_bytes) <= budget {
        true
    } else {
        counter.fetch_sub(batch_bytes, Ordering::Relaxed);
        false
    }
}

/// Producers sample the submission number before locking a shard, so arrival
/// order can differ from submission order. Keep the prefix drain for ordered
/// queues, and only scan the whole queue when an inversion has been observed.
struct RetirementQueue<T> {
    entries: VecDeque<(u64, T)>,
    ordered: bool,
}

impl<T> RetirementQueue<T> {
    const fn new() -> Self {
        Self { entries: VecDeque::new(), ordered: true }
    }

    fn push_back(&mut self, entry: (u64, T)) {
        if self.entries.back().is_some_and(|(at, _)| *at > entry.0) {
            self.ordered = false;
        }
        self.entries.push_back(entry);
    }

    #[cfg(any(feature = "diagnostics", test))]
    fn len(&self) -> usize {
        self.entries.len()
    }

    /// Move eligible entries to `done` without dropping their objects here.
    /// Keep arrival order in both groups. Once the remaining queue is ordered
    /// again, the next drain can use the prefix fast path.
    fn select_ready(&mut self, finished: u64, done: &mut Vec<(u64, T)>) {
        if self.ordered {
            let n = self.entries.iter().take_while(|(at, _)| *at <= finished).count();
            if n > 0 {
                done.extend(self.entries.drain(..n));
            }
            return;
        }
        self.ordered = true;
        let mut last_kept = None;
        for _ in 0..self.entries.len() {
            let Some(entry) = self.entries.pop_front() else { break };
            if entry.0 <= finished {
                done.push(entry);
            } else {
                if last_kept.is_some_and(|at| at > entry.0) {
                    self.ordered = false;
                }
                last_kept = Some(entry.0);
                self.entries.push_back(entry);
            }
        }
    }
}

/// A sample of entries left after selection, not a count of distinct resources
/// or bytes (`VICTORY_RETIRE_ORDER_DIAG=1`).
#[derive(Default, Debug, PartialEq, Eq)]
struct RetirementBacklog {
    pending: usize,
    blocked: usize,
    blocked_shards: usize,
    oldest_overdue: u64,
    max_head_wait: u64,
}

impl RetirementBacklog {
    fn observe<T>(&mut self, retired: &VecDeque<(u64, T)>, finished: u64) {
        self.pending += retired.len();
        let Some((head, _)) = retired.front() else { return };
        let head = *head;
        if head <= finished {
            return;
        }
        let mut blocked = 0;
        for (at, _) in retired.iter().skip(1) {
            if *at <= finished {
                blocked += 1;
                self.oldest_overdue = self.oldest_overdue.max(finished - *at);
            }
        }
        if blocked > 0 {
            self.blocked += blocked;
            self.blocked_shards += 1;
            self.max_head_wait = self.max_head_wait.max(head - finished);
        }
    }
}

/// `VICTORY_RETIRE_ORDER_DIAG=1`: sample the first and every 1024th `bury` call
/// thereafter. No extra traversal when off.
fn sample_retirement_order() -> bool {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    crate::asked_for!("VICTORY_RETIRE_ORDER_DIAG")
        && (CALLS.fetch_add(1, Ordering::Relaxed) & 1023) == 0
}

/// Total entries currently waiting across `RETIRED` and `RETIRED_SYNC` (for `membench`).
#[cfg(any(feature = "diagnostics", test))]
#[allow(dead_code)]
pub(super) fn retired_pending_count() -> usize {
    let shards: usize = RETIRED
        .iter()
        .map(|shard| shard.lock().unwrap_or_else(|e| e.into_inner()).len())
        .sum();
    shards + RETIRED_SYNC.lock().unwrap_or_else(|e| e.into_inner()).len()
}

#[cfg(test)]
pub(super) fn dispatch_to_reaper_for_test<T: Send + 'static>(bytes: usize, object: T) {
    let item = (1u64, Retired::Any(bytes, Box::new(object)));
    if try_reserve_reaper_bytes(&REAPER_BYTES, bytes, reaper_byte_budget())
        && let Some(pool) = bury_pool()
    {
        let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back((bytes, vec![item]));
        drop(q);
        pool.ready.notify_one();
        return;
    }
    drop(item);
}

/// Drops what waited for submissions up to `finished` ([`bury_lag`]).
pub(super) fn bury(finished: u64) {
    uav_pool::drain_retired_uavs(finished);
    let ready_at = finished.saturating_sub(bury_lag());
    let mut sync_done = Vec::new();
    {
        let mut sync_q = RETIRED_SYNC.lock().unwrap_or_else(|e| e.into_inner());
        sync_q.select_ready(ready_at, &mut sync_done);
    }
    drop(sync_done);
    bury_shards(&RETIRED, finished);
}

fn bury_shards(shards: &[Mutex<RetirementQueue<Retired>>], finished: u64) {
    let finished = finished.saturating_sub(bury_lag());
    let timing = relay_timing().then(Instant::now);
    let mut done: Vec<(u64, Retired)> = Vec::new();
    let mut lock_time = timing.map(|_| Duration::ZERO);
    let mut backlog = sample_retirement_order().then(RetirementBacklog::default);
    for shard in shards {
        let asked = timing.map(|_| Instant::now());
        let mut retired = shard.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(asked), Some(total)) = (asked, lock_time.as_mut()) {
            *total += asked.elapsed();
        }
        retired.select_ready(finished, &mut done);
        if let Some(backlog) = backlog.as_mut() {
            backlog.observe(&retired.entries, finished);
        }
    }
    if let Some(backlog) = backlog {
        tracing::info!(
            finished,
            selected = done.len(),
            pending = backlog.pending,
            blocked = backlog.blocked,
            blocked_shards = backlog.blocked_shards,
            oldest_overdue = backlog.oldest_overdue,
            max_head_wait = backlog.max_head_wait,
            "retirement order sample"
        );
    }
    if done.is_empty() && timing.is_none() {
        return;
    }
    let budget = reaper_byte_budget();
    if !done.is_empty() && budget > 0
        && let Some(pool) = bury_pool()
    {
        let batch_bytes = done
            .iter()
            .fold(0usize, |acc, (_, r)| acc.saturating_add(r.bytes()));
        if try_reserve_reaper_bytes(&REAPER_BYTES, batch_bytes, budget) {
            let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() < MAX_PENDING_BATCHES {
                q.push_back((batch_bytes, done));
                drop(q);
                pool.ready.notify_one();
                return;
            }
            drop(q);
            if batch_bytes != 0 {
                REAPER_BYTES.fetch_sub(batch_bytes, Ordering::Relaxed);
            }
        } else {
            // Partial reaper admission: pack 0-byte view/descriptor resources
            // and whatever buffer items fit under `budget` onto `"victory-bury"`
            // so a temporary city burst never dumps hundreds of WDDM `Release`
            // calls onto `victory-relay` synchronously.
            let mut async_items = Vec::with_capacity(done.len());
            let mut inline_items = Vec::new();
            let mut reserved = 0usize;
            for item in done {
                let b = item.1.bytes();
                if b == 0 || try_reserve_reaper_bytes(&REAPER_BYTES, b, budget) {
                    reserved = reserved.saturating_add(b);
                    async_items.push(item);
                } else {
                    inline_items.push(item);
                }
            }
            if !async_items.is_empty() {
                let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() < MAX_PENDING_BATCHES {
                    q.push_back((reserved, async_items));
                    drop(q);
                    pool.ready.notify_one();
                    done = inline_items;
                } else {
                    drop(q);
                    if reserved != 0 {
                        REAPER_BYTES.fetch_sub(reserved, Ordering::Relaxed);
                    }
                    async_items.extend(inline_items);
                    done = async_items;
                }
            } else {
                done = inline_items;
            }
        }
    }
    if done.is_empty() && timing.is_none() {
        return;
    }
    let count = done.len();
    let drained = timing.map(|_| Instant::now());
    drop(done);
    if let (Some(start), Some(lock_time), Some(drained)) = (timing, lock_time, drained) {
        let total = start.elapsed();
        if total >= Duration::from_millis(5) {
            tracing::info!(
                finished,
                objects = count,
                thread = std::thread::current().name().unwrap_or("unnamed"),
                total_us = total.as_micros() as u64,
                lock_us = lock_time.as_micros() as u64,
                drain_us = drained.duration_since(start).saturating_sub(lock_time).as_micros() as u64,
                release_us = total.saturating_sub(drained.duration_since(start)).as_micros() as u64,
                "slow retirement"
            );
        }
    }
}

#[cfg(test)]
mod bury_tests {
    use super::{
        RETIRED, RETIRED_SYNC, Retired, RetirementBacklog, RetirementQueue, bury, bury_lag,
        bury_shards, try_reserve_reaper_bytes,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn retirement_order_counts_ready_entries_hidden_behind_the_head() {
        let retired = VecDeque::from([(120, ()), (100, ()), (105, ()), (109, ())]);
        let mut backlog = RetirementBacklog::default();
        backlog.observe(&retired, 110);
        assert_eq!(
            backlog,
            RetirementBacklog {
                pending: 4,
                blocked: 3,
                blocked_shards: 1,
                oldest_overdue: 10,
                max_head_wait: 10,
            }
        );
        assert_eq!(retired.len(), 4);
    }

    #[test]
    fn retirement_order_does_not_count_future_entries_or_empty_shards() {
        let mut backlog = RetirementBacklog::default();
        backlog.observe(&VecDeque::<(u64, ())>::new(), 110);
        backlog.observe(&VecDeque::from([(111, ()), (120, ()), (115, ())]), 110);
        assert_eq!(backlog, RetirementBacklog { pending: 3, ..Default::default() });
    }

    #[test]
    fn bury_selects_ready_entries_behind_future_head() {
        let lag = bury_lag();
        let first = lag.checked_add(110).expect("test retirement threshold overflow");
        let last = lag.checked_add(120).expect("test cleanup threshold overflow");
        let mut retired = RetirementQueue::new();
        for at in [90, 120, 100, 105, 110] {
            retired.push_back((at, Retired::Any(0, Box::new(()))));
        }
        let shards = [Mutex::new(retired)];
        bury_shards(&shards, first);
        let remaining: Vec<u64> = shards[0]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .map(|(at, _)| *at)
            .collect();
        bury_shards(&shards, last);
        assert_eq!(remaining, vec![120], "only the future entry should remain queued");
        assert_eq!(shards[0].lock().unwrap_or_else(|e| e.into_inner()).len(), 0);
    }

    #[test]
    fn retirement_queue_ordered_prefix_and_equal_threshold() {
        let mut retired = RetirementQueue::new();
        let mut done = Vec::new();
        retired.select_ready(0, &mut done);
        for entry in [(100, 'a'), (110, 'b'), (110, 'c'), (120, 'd')] {
            retired.push_back(entry);
        }
        assert!(retired.ordered);
        retired.select_ready(99, &mut done);
        assert!(done.is_empty());
        retired.select_ready(110, &mut done);
        assert_eq!(done, vec![(100, 'a'), (110, 'b'), (110, 'c')]);
        assert_eq!(retired.entries, VecDeque::from([(120, 'd')]));
        assert!(retired.ordered);
    }

    #[test]
    fn retirement_queue_preserves_order_and_recovers_fast_path() {
        let mut retired = RetirementQueue::new();
        for entry in [(120, 'a'), (100, 'b'), (140, 'c'), (110, 'd'), (130, 'e'), (110, 'f')] {
            retired.push_back(entry);
        }
        let mut done = Vec::new();
        assert!(!retired.ordered);
        retired.select_ready(99, &mut done);
        assert!(done.is_empty());
        assert!(!retired.ordered);
        retired.select_ready(110, &mut done);
        assert_eq!(done, vec![(100, 'b'), (110, 'd'), (110, 'f')]);
        assert_eq!(retired.entries, VecDeque::from([(120, 'a'), (140, 'c'), (130, 'e')]));
        assert!(!retired.ordered);
        retired.select_ready(130, &mut done);
        assert_eq!(done, vec![(100, 'b'), (110, 'd'), (110, 'f'), (120, 'a'), (130, 'e')]);
        assert!(retired.ordered);
        retired.push_back((139, 'g'));
        assert!(!retired.ordered);
        retired.select_ready(140, &mut done);
        assert_eq!(&done[5..], &[(140, 'c'), (139, 'g')]);
        assert!(retired.entries.is_empty());
        assert!(retired.ordered);
    }

    #[test]
    fn retirement_queue_moves_objects_without_dropping_them() {
        let ready = Arc::new(AtomicBool::new(false));
        let future = Arc::new(AtomicBool::new(false));
        let mut retired = RetirementQueue::new();
        retired.push_back((2, Flag(future.clone())));
        retired.push_back((1, Flag(ready.clone())));
        let mut done = Vec::new();
        retired.select_ready(1, &mut done);
        assert_eq!(done.len(), 1);
        assert_eq!(retired.len(), 1);
        assert!(!ready.load(Ordering::Acquire));
        assert!(!future.load(Ordering::Acquire));
        drop(done);
        assert!(ready.load(Ordering::Acquire));
        assert!(!future.load(Ordering::Acquire));
        drop(retired);
        assert!(future.load(Ordering::Acquire));
    }

    #[test]
    fn retirement_queue_matches_partition_for_small_sequences() {
        for code in 0usize..4usize.pow(5) {
            let mut retired = RetirementQueue::new();
            let mut expected = Vec::new();
            for i in 0..5 {
                let at = ((code >> (2 * i)) & 3) as u64;
                retired.push_back((at, i));
                expected.push((at, i));
            }
            for finished in 0..4 {
                let (ready, waiting): (Vec<_>, Vec<_>) =
                    expected.into_iter().partition(|(at, _)| *at <= finished);
                let mut done = Vec::new();
                retired.select_ready(finished, &mut done);
                assert_eq!(done, ready);
                assert!(retired.entries.iter().eq(waiting.iter()));
                assert_eq!(retired.ordered, waiting.windows(2).all(|pair| pair[0].0 <= pair[1].0));
                expected = waiting;
            }
        }
    }

    #[test]
    fn bury_drops_retired_objects_asynchronously_and_sync_pool_returns_immediately() {
        let sync_dropped = Arc::new(AtomicBool::new(false));
        RETIRED_SYNC
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((0, Box::new(Flag(sync_dropped.clone()))));
        let dropped = Arc::new(AtomicBool::new(false));
        RETIRED[0]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((0, Retired::Any(4096, Box::new(Flag(dropped.clone())))));
        bury(bury_lag());
        // Pool-return drops complete synchronously before `bury` returns.
        assert!(sync_dropped.load(Ordering::Acquire));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !dropped.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "retired object was not dropped by bury"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn reaper_byte_budget_enforces_cap_and_recovers_after_drain() {
        let counter = AtomicUsize::new(0);
        let budget = 64 << 20;
        assert!(try_reserve_reaper_bytes(&counter, 40 << 20, budget));
        assert_eq!(counter.load(Ordering::Relaxed), 40 << 20);
        // Exceeding 64 MiB rolls back without leaking `counter`.
        assert!(!try_reserve_reaper_bytes(&counter, 30 << 20, budget));
        assert_eq!(counter.load(Ordering::Relaxed), 40 << 20);
        // Exact fit succeeds.
        assert!(try_reserve_reaper_bytes(&counter, 24 << 20, budget));
        assert_eq!(counter.load(Ordering::Relaxed), 64 << 20);
        // Zero-byte batch still fits at exact cap, rejected once over cap.
        assert!(try_reserve_reaper_bytes(&counter, 0, budget));
        counter.fetch_sub(64 << 20, Ordering::Relaxed);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }
}
