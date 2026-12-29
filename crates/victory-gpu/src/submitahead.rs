//! Opt-in `VICTORY_SUBMIT_AHEAD=1`: offloads the title's queue submissions and
//! subsequent queue `Signal`/`Wait` calls onto a dedicated layer thread
//! (`victory-submit-ahead`), preserving strict call order while letting the
//! title's `ExecuteCommandLists` return as soon as host-side command lists are
//! detached.
//!
//! Ported from upstream PR #5706 (`VICTORY_SUBMIT_AHEAD`, GPL-3.0-or-later) and
//! adapted to VIctory-MA's queue (`VecDeque<Held>`, `WAITING_LEN` mirror,
//! `Releaser::Queue` pass accounting).
//!
//! What runs where:
//! - On the title's thread, at `ExecuteCommandLists`: what touches the title's
//!   lists (`crate::list::detach`, `detach_parts` from the first list cut at a
//!   memory-value wait, and frame-generation's note of an upscaler dispatch).
//!   The title may reset its lists immediately once the call returns: the
//!   detached host sides (`crate::list::Detached`: its `HostList`, upload
//!   memory and draw state) are owned by the queued call, exactly as with a
//!   submission a waiting queue holds (`Held::Run`, "the title may reset the
//!   list meanwhile").
//! - On `victory-submit-ahead`, in the order of the title's calls across all
//!   queues: submission preparation and host `ExecuteCommandLists`
//!   (`crate::queue::Ahead::run`), plus any queue `Signal` or `Wait` made while
//!   queued calls are still pending.
//!
//! Drain points ([`drain`]) where the title thread waits until every call
//! queued so far has executed: `PresentX`, final queue `Release`, blocking
//! `SetEventOnCompletion` with no event handle, and a null-queue
//! `ExecuteCommandLists`. (Upstream also drains on queue `Suspend`; this tree
//! has no queue suspend method, so there is no such drain point here.)
//! Fences still signal when their flights land after the worker submits them,
//! so title fence waits remain ordered.
//!
//! Lease lifetimes are thread-independent: [`keep_small`](crate::host)'s
//! `(lease, list)` holds and `Deferred::copies_held` travel with the
//! detached lists and are kept until the flight the worker's `execute_late`
//! starts lands, whichever thread started it. `cardzones::frame()` runs on
//! the title's present after the present drain, so no detached list can race
//! it.
//!
//! Disabled automatically when `VICTORY_GPU_TIMING` is enabled (no late flights).
//! Logs a periodic summary line alongside the frame line ([`line`]).

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Acquire, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Maximum queued calls before the title thread waits for room (counted).
const MOST_QUEUED: usize = 64;

/// Default bounded spin duration before parking on a condvar, in microseconds.
const DEFAULT_SPIN_US: u64 = 25;

/// Resolves the adaptive spin budget in microseconds for a given CPU core count
/// and raw `VICTORY_SUBMIT_SPIN_US` value. Disabled automatically on <=4 core
/// systems (unless overridden? No: disabled on <=4 cores to avoid starving
/// title threads) and when set to `0`.
fn resolve_spin_us(cores: usize, raw: Option<&str>) -> u64 {
    if cores <= 4 {
        return 0;
    }
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SPIN_US)
        .min(500)
}

/// Bounded spin duration before sleeping in [`worker`] and [`wait_all`]
/// (`VICTORY_SUBMIT_SPIN_US`, default 25 us on >4 core hosts; `0` disables).
fn spin_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let cores = std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(1);
        let raw = std::env::var("VICTORY_SUBMIT_SPIN_US").ok();
        let us = resolve_spin_us(cores, raw.as_deref());
        Duration::from_micros(us)
    })
}

/// Spins briefly with `spin_loop()` (`_mm_pause()` on x86-64) until `ready()`
/// returns `true` or `budget` elapses. Returns `true` if `ready()` succeeded
/// without needing to park on the OS condvar.
#[inline]
fn spin_until(budget: Duration, mut ready: impl FnMut() -> bool) -> bool {
    if ready() {
        return true;
    }
    if budget.is_zero() {
        return false;
    }
    let deadline = Instant::now() + budget;
    let mut pauses = 8u32;
    loop {
        for _ in 0..pauses {
            if ready() {
                return true;
            }
            std::hint::spin_loop();
        }
        if Instant::now() >= deadline {
            return ready();
        }
        pauses = (pauses * 2).min(64);
    }
}

/// Whether an opt-in switch value enables the feature (`1`, `on`, `true`).
fn opted_value(v: &str) -> bool {
    let v = v.trim();
    v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true")
}

/// Whether `VICTORY_SUBMIT_AHEAD` is enabled (opt-in, default OFF; set `1`/`on`/`true` to enable).
///
/// Defaulting OFF avoids cross-thread list-detach/enqueue overhead, cuts peak RAM
/// by ~600 MiB, and keeps NVIDIA Reflex markers strictly aligned with host
/// `ExecuteCommandLists` and `Present` calls.
fn enabled_value(v: Option<&str>) -> bool {
    v.is_some_and(opted_value)
}

/// Whether `VICTORY_SUBMIT_AHEAD` is active (opt-in when late submission is active).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !enabled_value(std::env::var("VICTORY_SUBMIT_AHEAD").ok().as_deref()) {
            return false;
        }
        if !crate::host::late() {
            tracing::warn!("submit ahead (VICTORY_SUBMIT_AHEAD): requires late submission, and VICTORY_GPU_TIMING is set; off");
            return false;
        }
        tracing::info!(
            "submit ahead (VICTORY_SUBMIT_AHEAD): title queue calls run in order on victory-submit-ahead; \
             ExecuteCommandLists returns once host lists are detached"
        );
        true
    })
}

/// Whether async thin-list pipelining through `victory-thin-drain` is active
/// (`VICTORY_SUBMIT_AHEAD_THIN`, opt-in, default OFF; set `1`/`on`/`true` to
/// drain thin-list batches asynchronously on `victory-thin-drain` instead of
/// synchronously at `ExecuteCommandLists` before handing detached lists to
/// `victory-submit-ahead`).
///
/// Defaulting OFF avoids piling 10+ submissions behind the single
/// `victory-thin-drain` stage and stalling 6-7 ms at `Present`, which improves
/// both average FPS and 1% / 0.1% lows while cutting frame-to-frame jitter.
pub(crate) fn thin_on() -> bool {
    static THIN_ON: OnceLock<bool> = OnceLock::new();
    *THIN_ON.get_or_init(|| {
        if !on() {
            return false;
        }
        let enabled = std::env::var("VICTORY_SUBMIT_AHEAD_THIN")
            .ok()
            .is_some_and(|v| opted_value(&v));
        tracing::info!(
            on = enabled,
            "submit ahead (VICTORY_SUBMIT_AHEAD_THIN): thin-list translation drains asynchronously on victory-thin-drain"
        );
        enabled
    })
}

/// A call queued for Stage 2 (`victory-submit-ahead`: host submission prep & execution).
enum Work {
    /// A detached title submission ready for `Ahead::run()`.
    Lists(crate::queue::Ahead),
    /// A queued `Signal` (inline, zero heap allocation).
    Signal { queue: usize, fence: crate::fence::FenceRef, value: u64 },
    /// A queued `Wait` (inline, zero heap allocation).
    Wait { queue: usize, fence: crate::fence::FenceRef, value: u64 },
    /// A generic call (used by tests).
    #[cfg(test)]
    Call(Box<dyn FnOnce() + Send>),
}

/// A call queued for Stage 1 (`victory-thin-drain`: drains thin-list translation
/// and detaches `Ahead` concurrently while Stage 2 runs host submission prep).
enum ThinWork {
    /// A detached batch of thin-list recordings to drain and detach into `Work::Lists`.
    ThinLists { queue: usize, batch: crate::list::ThinBatch },
    /// Already-detached submission forwarded in FIFO order to Stage 2.
    Lists(crate::queue::Ahead),
    /// Queue `Signal` forwarded in FIFO order to Stage 2.
    Signal { queue: usize, fence: crate::fence::FenceRef, value: u64 },
    /// Queue `Wait` forwarded in FIFO order to Stage 2.
    Wait { queue: usize, fence: crate::fence::FenceRef, value: u64 },
    /// Test hook: runs on Stage 1 and returns the Stage-2 work item to enqueue.
    #[cfg(test)]
    Stage1(Box<dyn FnOnce() -> Work + Send>),
}

/// Pending calls in FIFO order, plus monotonic pushed counter and waiter state.
struct Line<W = Work> {
    queue: VecDeque<(W, Instant)>,
    pushed: u64,
    space_waiters: usize,
    worker_waiting: bool,
    drain_min: u64,
}

static LINE: Mutex<Line<Work>> = Mutex::new(Line {
    queue: VecDeque::new(),
    pushed: 0,
    space_waiters: 0,
    worker_waiting: false,
    drain_min: u64::MAX,
});
/// Signalled when work is pushed to [`LINE`] while the worker is parked.
static GIVEN: Condvar = Condvar::new();
/// Signalled only when `worker()` frees slots below [`MOST_QUEUED`].
static SPACE: Condvar = Condvar::new();
/// Signalled only when [`DONE`] reaches the smallest active `wait_all()` target.
static RAN: Condvar = Condvar::new();

static THIN_LINE: Mutex<Line<ThinWork>> = Mutex::new(Line {
    queue: VecDeque::new(),
    pushed: 0,
    space_waiters: 0,
    worker_waiting: false,
    drain_min: u64::MAX,
});
/// Signalled when work is pushed to [`THIN_LINE`] while `victory-thin-drain` is parked.
static THIN_GIVEN: Condvar = Condvar::new();
/// Signalled only when `thin_worker()` frees slots below [`MOST_QUEUED`].
static THIN_SPACE: Condvar = Condvar::new();
/// Signalled only when [`THIN_DONE`] reaches the smallest active `wait_thin_all()` target.
static THIN_RAN: Condvar = Condvar::new();
#[repr(align(64))]
struct CachePadded<T>(T);

/// Lock-free mirrors of [`Line::pushed`], [`DONE`], and [`Line::drain_min`],
/// isolated on separate 64-byte cache lines to eliminate producer/consumer false sharing.
static PUSHED: CachePadded<AtomicU64> = CachePadded(AtomicU64::new(0));
static DONE: CachePadded<AtomicU64> = CachePadded(AtomicU64::new(0));
static DRAIN_MIN: CachePadded<AtomicU64> = CachePadded(AtomicU64::new(u64::MAX));

/// Lock-free mirrors for Stage 1 (`victory-thin-drain`).
static THIN_PUSHED: CachePadded<AtomicU64> = CachePadded(AtomicU64::new(0));
static THIN_DONE: CachePadded<AtomicU64> = CachePadded(AtomicU64::new(0));
static THIN_DRAIN_MIN: CachePadded<AtomicU64> = CachePadded(AtomicU64::new(u64::MAX));

thread_local! {
    /// True on the `victory-submit-ahead` (Stage 2) worker thread.
    static WORKER: Cell<bool> = const { Cell::new(false) };
    /// True on the `victory-thin-drain` (Stage 1) worker thread.
    static THIN_WORKER: Cell<bool> = const { Cell::new(false) };
}

fn lock() -> std::sync::MutexGuard<'static, Line<Work>> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

fn thin_lock() -> std::sync::MutexGuard<'static, Line<ThinWork>> {
    THIN_LINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether any queued calls have not yet finished running across Stage 1 or Stage 2.
/// False when off.
///
/// Ordering: Stage 1 always increments `PUSHED` (Release) before `THIN_DONE` (SeqCst).
/// Reading `THIN_DONE` (Acquire) before `PUSHED` (Acquire) guarantees we cannot observe
/// Stage 1 empty while missing a handoff into Stage 2.
pub(crate) fn busy() -> bool {
    if !on() {
        return false;
    }
    let thin_done = THIN_DONE.0.load(Acquire);
    if THIN_PUSHED.0.load(Acquire) != thin_done {
        return true;
    }
    let done = DONE.0.load(Acquire);
    PUSHED.0.load(Acquire) != done
}

/// Reason the title thread drained the worker ([`drain`]).
#[derive(Clone, Copy)]
pub(crate) enum Drain {
    Present = 0,
    Fence = 1,
    Release = 2,
    Other = 3,
}

// Per-interval telemetry counters.
const CALLS: usize = 0;
const LISTS: usize = 1;
const OTHER: usize = 2;
const TAKE_US: usize = 3;
const RUN_US: usize = 4;
const DELAY_US: usize = 5;
const DELAY_MOST_US: usize = 6;
const QUEUED_MOST: usize = 7;
const FULL: usize = 8;
const FULL_US: usize = 9;
const RUNS: usize = 10;
/// Drains that waited, and their microseconds, by [`Drain`] (2 slots each).
const DRAINS: usize = 11;
/// Runs begun more than [`LATE_US`] after enqueue.
const LATE: usize = DRAINS + 8;
/// Stage-1 (`victory-thin-drain`) execution microseconds (draining thin batches & detaching).
const THIN_RUN_US: usize = LATE + 1;
const N: usize = THIN_RUN_US + 1;

/// Threshold (8 ms, half a 60 FPS frame) past which a queued run is counted late ([`LATE`]).
const LATE_US: u64 = 8_000;

static STATS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

fn add(i: usize, n: u64) {
    STATS[i].fetch_add(n, Relaxed);
}

/// Spawns `victory-submit-ahead` once; returns false if spawning failed (calls run inline).
fn started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| match std::thread::Builder::new().name("victory-submit-ahead".into()).spawn(worker) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "submit ahead (VICTORY_SUBMIT_AHEAD): failed to spawn worker thread; running inline");
            false
        }
    })
}

/// Enqueues `work` in FIFO order behind previously queued calls.
fn push(work: Work) {
    if !started() {
        run(work);
        return;
    }
    let mut line = lock();
    if line.queue.len() >= MOST_QUEUED {
        let began = Instant::now();
        line.space_waiters += 1;
        while line.queue.len() >= MOST_QUEUED {
            line = SPACE.wait(line).unwrap_or_else(|e| e.into_inner());
        }
        line.space_waiters -= 1;
        add(FULL, 1);
        add(FULL_US, began.elapsed().as_micros() as u64);
    }
    line.queue.push_back((work, Instant::now()));
    line.pushed += 1;
    PUSHED.0.store(line.pushed, std::sync::atomic::Ordering::Release);
    STATS[QUEUED_MOST].fetch_max(line.queue.len() as u64, Relaxed);
    let notify_worker = line.worker_waiting;
    drop(line);
    if notify_worker {
        GIVEN.notify_one();
    }
}

/// Spawns `victory-thin-drain` (Stage 1) once; returns false if spawning failed.
fn thin_started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| match std::thread::Builder::new().name("victory-thin-drain".into()).spawn(thin_worker) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "submit ahead (VICTORY_SUBMIT_AHEAD_THIN): failed to spawn victory-thin-drain; draining inline");
            false
        }
    })
}

/// Enqueues `work` in FIFO order into Stage 1 (`victory-thin-drain`).
fn push_thin(work: ThinWork) {
    if !thin_started() {
        let (next, keep) = run_thin_stage(work);
        push(next);
        drop(keep);
        return;
    }
    let mut line = thin_lock();
    if line.queue.len() >= MOST_QUEUED {
        let began = Instant::now();
        line.space_waiters += 1;
        while line.queue.len() >= MOST_QUEUED {
            line = THIN_SPACE.wait(line).unwrap_or_else(|e| e.into_inner());
        }
        line.space_waiters -= 1;
        add(FULL, 1);
        add(FULL_US, began.elapsed().as_micros() as u64);
    }
    line.queue.push_back((work, Instant::now()));
    line.pushed += 1;
    THIN_PUSHED.0.store(line.pushed, std::sync::atomic::Ordering::Release);
    STATS[QUEUED_MOST].fetch_max(line.queue.len() as u64, Relaxed);
    let notify_worker = line.worker_waiting;
    drop(line);
    if notify_worker {
        THIN_GIVEN.notify_one();
    }
}

/// Enqueues a detached title submission (taken starting at `began`).
pub(crate) fn push_lists(ahead: crate::queue::Ahead, began: Instant) {
    add(CALLS, 1);
    add(LISTS, ahead.lists() as u64);
    if thin_on() {
        push_thin(ThinWork::Lists(ahead));
    } else {
        push(Work::Lists(ahead));
    }
    add(TAKE_US, began.elapsed().as_micros() as u64);
}

/// Enqueues a detached thin-list batch (closed and promoted starting at `began`)
/// into Stage 1 (`victory-thin-drain`) so neither the title submit thread nor
/// Stage 2 (`victory-submit-ahead`) blocks on thin-list translation.
pub(crate) fn push_thin_lists(queue: usize, batch: crate::list::ThinBatch, began: Instant) {
    add(CALLS, 1);
    add(LISTS, batch.lists() as u64);
    push_thin(ThinWork::ThinLists { queue, batch });
    add(TAKE_US, began.elapsed().as_micros() as u64);
}

/// Enqueues a queue `Signal` behind pending calls ([`busy`]) without heap allocation.
pub(crate) fn push_signal(queue: usize, fence: crate::fence::FenceRef, value: u64) {
    add(OTHER, 1);
    if thin_on() {
        push_thin(ThinWork::Signal { queue, fence, value });
    } else {
        push(Work::Signal { queue, fence, value });
    }
}

/// Enqueues a queue `Wait` behind pending calls ([`busy`]) without heap allocation.
pub(crate) fn push_wait(queue: usize, fence: crate::fence::FenceRef, value: u64) {
    add(OTHER, 1);
    if thin_on() {
        push_thin(ThinWork::Wait { queue, fence, value });
    } else {
        push(Work::Wait { queue, fence, value });
    }
}

/// Waits until every call enqueued before this point has run across Stage 1 and Stage 2.
/// No-op on the Stage-2 worker thread itself or when the switch is off.
pub(crate) fn drain(why: Drain) {
    if !busy() || WORKER.get() {
        return;
    }
    if THIN_WORKER.get() {
        wait_all(why);
        return;
    }
    wait_pipeline(why);
}

fn wait_stage<W>(
    pushed: &CachePadded<AtomicU64>,
    done: &CachePadded<AtomicU64>,
    drain_min: &CachePadded<AtomicU64>,
    mutex: &Mutex<Line<W>>,
    ran: &Condvar,
) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    let target = pushed.0.load(Acquire);
    if done.0.load(Acquire) >= target {
        return false;
    }
    if !spin_until(spin_budget(), || done.0.load(Acquire) >= target) {
        let mut line = mutex.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if done.0.load(Acquire) >= target {
                break;
            }
            if target < line.drain_min {
                line.drain_min = target;
                drain_min.0.store(target, SeqCst);
                if done.0.load(SeqCst) >= target {
                    break;
                }
            }
            line = ran.wait(line).unwrap_or_else(|e| e.into_inner());
        }
    }
    true
}

fn wait_pipeline(why: Drain) {
    let began = Instant::now();
    // Drain Stage 1 first: every Stage-1 item enqueues its Stage-2 output
    // (updating `PUSHED` with Release) before publishing `THIN_DONE` (SeqCst).
    let waited_thin = wait_stage(&THIN_PUSHED, &THIN_DONE, &THIN_DRAIN_MIN, &THIN_LINE, &THIN_RAN);
    let waited_submit = wait_stage(&PUSHED, &DONE, &DRAIN_MIN, &LINE, &RAN);
    if waited_thin || waited_submit {
        add(DRAINS + 2 * why as usize, 1);
        add(DRAINS + 2 * why as usize + 1, began.elapsed().as_micros() as u64);
    }
}

fn wait_all(why: Drain) {
    let began = Instant::now();
    if wait_stage(&PUSHED, &DONE, &DRAIN_MIN, &LINE, &RAN) {
        add(DRAINS + 2 * why as usize, 1);
        add(DRAINS + 2 * why as usize + 1, began.elapsed().as_micros() as u64);
    }
}

fn run_thin_stage(work: ThinWork) -> (Work, Option<crate::list::ThinKeep>) {
    match work {
        ThinWork::ThinLists { queue, batch } => {
            let began = Instant::now();
            let (ahead, keep) = crate::queue::prepare_thin_ahead(queue, batch);
            add(THIN_RUN_US, began.elapsed().as_micros() as u64);
            (Work::Lists(ahead), Some(keep))
        }
        ThinWork::Lists(ahead) => (Work::Lists(ahead), None),
        ThinWork::Signal { queue, fence, value } => (Work::Signal { queue, fence, value }, None),
        ThinWork::Wait { queue, fence, value } => (Work::Wait { queue, fence, value }, None),
        #[cfg(test)]
        ThinWork::Stage1(call) => (call(), None),
    }
}

fn run(work: Work) {
    match work {
        Work::Lists(ahead) => ahead.run(),
        Work::Signal { queue, fence, value } => crate::queue::run_signal(queue, fence, value),
        Work::Wait { queue, fence, value } => crate::queue::run_wait(queue, fence, value),
        #[cfg(test)]
        Work::Call(call) => call(),
    }
}

/// Stage-1 worker loop (`victory-thin-drain`): drains thin-list translation batches
/// and hands detached `Ahead` submissions + `Signal`/`Wait` items in strict FIFO
/// order to Stage 2 (`victory-submit-ahead`) so host submission prep overlaps with
/// thin-list draining.
fn thin_worker() {
    use std::sync::atomic::Ordering::SeqCst;
    THIN_WORKER.set(true);
    crate::host::frame_thread();
    crate::host::disable_thread_power_throttling();
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let worker_spin = spin_budget().min(Duration::from_micros(10));
    let mut batch: Vec<(ThinWork, Instant)> = Vec::with_capacity(16);
    loop {
        batch.clear();
        let notify_space = {
            let _ = spin_until(worker_spin, || THIN_PUSHED.0.load(Acquire) != THIN_DONE.0.load(Relaxed));
            let mut line = thin_lock();
            if line.queue.is_empty() {
                line.worker_waiting = true;
                while line.queue.is_empty() {
                    line = THIN_GIVEN.wait(line).unwrap_or_else(|e| e.into_inner());
                }
                line.worker_waiting = false;
            }
            let was_full = line.queue.len() >= MOST_QUEUED;
            while batch.len() < 16 {
                let Some(item) = line.queue.pop_front() else {
                    break;
                };
                batch.push(item);
            }
            was_full && line.queue.len() < MOST_QUEUED && line.space_waiters > 0
        };
        if notify_space {
            THIN_SPACE.notify_all();
        }
        for (work, _at) in batch.drain(..) {
            let (next, keep) = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_thin_stage(work))) {
                Ok(out) => out,
                Err(_) => {
                    tracing::error!("submit ahead (VICTORY_SUBMIT_AHEAD_THIN): a queued call panicked on victory-thin-drain; aborting");
                    std::process::abort();
                }
            };
            // Enqueue into Stage 2 BEFORE recycling `keep` and publishing `THIN_DONE`
            // so `victory-submit-ahead` begins host prep immediately in parallel while
            // `ThinKeep::drop` returns back-lists to `BACKS`, and callers observing
            // `THIN_DONE >= target` still see both the Stage-2 handoff and recycled shells.
            push(next);
            drop(keep);
            let done = THIN_DONE.0.fetch_add(1, SeqCst) + 1;
            if done >= THIN_DRAIN_MIN.0.load(SeqCst) {
                let mut line = thin_lock();
                if done >= line.drain_min {
                    line.drain_min = u64::MAX;
                    THIN_DRAIN_MIN.0.store(u64::MAX, SeqCst);
                    drop(line);
                    THIN_RAN.notify_all();
                }
            }
        }
    }
}

/// Worker loop for `victory-submit-ahead`: executes queued calls in strict FIFO order.
fn worker() {
    use std::sync::atomic::Ordering::SeqCst;
    WORKER.set(true);
    crate::host::frame_thread();
    crate::host::disable_thread_power_throttling();
    // Match the title's submit thread priority so queued submissions are not delayed behind bulk workers.
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let worker_spin = spin_budget().min(Duration::from_micros(10));
    let mut batch: Vec<(Work, Instant)> = Vec::with_capacity(16);
    loop {
        batch.clear();
        let notify_space = {
            // Bounded adaptive spin before taking the mutex / parking on GIVEN
            // cuts OS thread-wakeup latency (~50-200 us -> <2 us) on back-to-back submissions.
            let _ = spin_until(worker_spin, || PUSHED.0.load(Acquire) != DONE.0.load(Relaxed));
            let mut line = lock();
            if line.queue.is_empty() {
                line.worker_waiting = true;
                while line.queue.is_empty() {
                    line = GIVEN.wait(line).unwrap_or_else(|e| e.into_inner());
                }
                line.worker_waiting = false;
            }
            let was_full = line.queue.len() >= MOST_QUEUED;
            // Drain up to 16 queued items under a single lock acquisition.
            while batch.len() < 16 {
                let Some(item) = line.queue.pop_front() else {
                    break;
                };
                batch.push(item);
            }
            was_full && line.queue.len() < MOST_QUEUED && line.space_waiters > 0
        };
        if notify_space {
            SPACE.notify_all();
        }
        for (work, at) in batch.drain(..) {
            let delay = at.elapsed().as_micros() as u64;
            add(RUNS, 1);
            add(DELAY_US, delay);
            STATS[DELAY_MOST_US].fetch_max(delay, Relaxed);
            if delay > LATE_US {
                add(LATE, 1);
            }
            let began = Instant::now();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(work))).is_err() {
                // Mirror the title-thread FFI boundary where unwinding is impossible.
                tracing::error!("submit ahead (VICTORY_SUBMIT_AHEAD): a queued title call panicked on victory-submit-ahead; aborting");
                std::process::abort();
            }
            add(RUN_US, began.elapsed().as_micros() as u64);
            // Publish each item's completion immediately; only lock `LINE` and
            // notify `RAN` when `done` reaches the smallest active `wait_all()` target.
            let done = DONE.0.fetch_add(1, SeqCst) + 1;
            if done >= DRAIN_MIN.0.load(SeqCst) {
                let mut line = lock();
                if done >= line.drain_min {
                    line.drain_min = u64::MAX;
                    DRAIN_MIN.0.store(u64::MAX, SeqCst);
                    drop(line);
                    RAN.notify_all();
                }
            }
        }
    }
}

/// Logs per-frame `VICTORY_SUBMIT_AHEAD` telemetry alongside the periodic frame line.
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let s: [u64; N] = std::array::from_fn(|i| STATS[i].swap(0, Relaxed));
    let per = |v: u64| v as f64 / frames;
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let runs = s[RUNS].max(1);
    let drain = |d: Drain| (per(s[DRAINS + 2 * d as usize]), ms(s[DRAINS + 2 * d as usize + 1]));
    let (present, fence, release, other) =
        (drain(Drain::Present), drain(Drain::Fence), drain(Drain::Release), drain(Drain::Other));
    tracing::info!(
        "submit ahead (VICTORY_SUBMIT_AHEAD), a frame over {frames:.0} frames: {:.1} title submissions ({:.1} lists) \
         and {:.1} signals and waits behind them; on the title's threads {:.3} ms taking the lists, {:.3} ms waiting \
         at present ({:.1}), {:.3} at a fence ({:.1}), {:.3} at queue release ({:.1}), {:.3} elsewhere ({:.1}), \
         {:.3} for room in a full line ({:.1}); on victory-thin-drain {:.3} ms, on victory-submit-ahead {:.3} ms running \
         them, begun {:.3} ms after enqueue on average and {:.3} at most, {} runs over 8 ms late; at most {} calls waiting",
        per(s[CALLS]),
        per(s[LISTS]),
        per(s[OTHER]),
        ms(s[TAKE_US]),
        present.1,
        present.0,
        fence.1,
        fence.0,
        release.1,
        release.0,
        other.1,
        other.0,
        ms(s[FULL_US]),
        per(s[FULL]),
        ms(s[THIN_RUN_US]),
        ms(s[RUN_US]),
        s[DELAY_US] as f64 / 1e3 / runs as f64,
        s[DELAY_MOST_US] as f64 / 1e3,
        s[LATE],
        s[QUEUED_MOST],
    );
}

#[cfg(test)]
mod tests {
    use super::{Drain, Work, opted_value, push, resolve_spin_us, spin_until, wait_all};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn adaptive_spin_respects_core_count_and_env_override() {
        assert_eq!(resolve_spin_us(4, None), 0);
        assert_eq!(resolve_spin_us(2, Some("50")), 0);
        assert_eq!(resolve_spin_us(8, None), 25);
        assert_eq!(resolve_spin_us(8, Some("0")), 0);
        assert_eq!(resolve_spin_us(8, Some(" 40 ")), 40);
        assert_eq!(resolve_spin_us(16, Some("9999")), 500);
        assert!(spin_until(Duration::from_micros(50), || true));
        assert!(!spin_until(Duration::ZERO, || false));
    }

    #[test]
    fn opt_in_parsing_accepts_expected_values() {
        assert!(opted_value("1"));
        assert!(opted_value(" 1 "));
        assert!(opted_value("on"));
        assert!(opted_value("ON"));
        assert!(opted_value("true"));
        assert!(!opted_value("0"));
        assert!(!opted_value("off"));
        assert!(!opted_value("false"));
        assert!(!opted_value(""));
        assert!(!opted_value("2"));
    }

    #[test]
    fn opt_in_enabled_value_defaults_off_and_accepts_opt_ins() {
        assert!(!super::enabled_value(None));
        assert!(!super::enabled_value(Some("")));
        assert!(!super::enabled_value(Some("0")));
        assert!(!super::enabled_value(Some(" 0 ")));
        assert!(!super::enabled_value(Some("off")));
        assert!(!super::enabled_value(Some("OFF")));
        assert!(!super::enabled_value(Some("false")));
        assert!(super::enabled_value(Some("1")));
        assert!(super::enabled_value(Some(" 1 ")));
        assert!(super::enabled_value(Some("on")));
        assert!(super::enabled_value(Some("ON")));
        assert!(super::enabled_value(Some("true")));
    }

    /// Calls run in strict FIFO order even past a full line, and `wait_all` waits for completion.
    #[test]
    fn calls_run_in_order_and_a_drain_waits_for_them() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        for i in 0..200u32 {
            let seen = Arc::clone(&seen);
            push(Work::Call(Box::new(move || {
                if i % 50 == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                seen.lock().unwrap().push(i);
            })));
        }
        wait_all(Drain::Other);
        assert_eq!(*seen.lock().unwrap(), (0..200).collect::<Vec<_>>());
    }

    /// Stage 1 (`victory-thin-drain`) and Stage 2 (`victory-submit-ahead`) overlap
    /// concurrently while preserving strict FIFO order across both queues.
    #[test]
    fn two_stage_thin_pipeline_preserves_fifo_order_and_overlaps_stages() {
        use super::{ThinWork, push_thin, wait_pipeline};
        use std::sync::Barrier;

        // First prove genuine concurrency: item 0 runs on Stage 2 while item 1 runs on Stage 1.
        let overlap = Arc::new(Barrier::new(2));
        let b0 = Arc::clone(&overlap);
        let b1 = Arc::clone(&overlap);
        push_thin(ThinWork::Stage1(Box::new(move || {
            Work::Call(Box::new(move || {
                b0.wait();
            }))
        })));
        push_thin(ThinWork::Stage1(Box::new(move || {
            b1.wait();
            Work::Call(Box::new(|| {}))
        })));
        wait_pipeline(Drain::Other);

        // Next verify strict FIFO ordering past `MOST_QUEUED` across both stages.
        let seen = Arc::new(Mutex::new(Vec::new()));
        for i in 0..160u32 {
            let seen = Arc::clone(&seen);
            push_thin(ThinWork::Stage1(Box::new(move || {
                Work::Call(Box::new(move || {
                    seen.lock().unwrap().push(i);
                }))
            })));
        }
        wait_pipeline(Drain::Other);
        assert_eq!(*seen.lock().unwrap(), (0..160).collect::<Vec<_>>());
    }
}
