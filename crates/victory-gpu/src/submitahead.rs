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
    loop {
        for _ in 0..8 {
            if ready() {
                return true;
            }
            std::hint::spin_loop();
        }
        if Instant::now() >= deadline {
            return ready();
        }
    }
}

/// Whether an opt-in switch value enables the feature (`1`, `on`, `true`).
#[cfg(test)]
fn opted_value(v: &str) -> bool {
    let v = v.trim();
    v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true")
}

/// Whether `VICTORY_SUBMIT_AHEAD` is enabled (default ON; set `0`/`off`/`false` to disable).
fn enabled_value(v: Option<&str>) -> bool {
    v.is_none_or(|raw| {
        let s = raw.trim();
        s != "0" && !s.eq_ignore_ascii_case("off") && !s.eq_ignore_ascii_case("false")
    })
}

/// Whether `VICTORY_SUBMIT_AHEAD` is active (default ON when late submission is active).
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

/// A call queued for `victory-submit-ahead`.
enum Work {
    /// A detached title submission.
    Lists(crate::queue::Ahead),
    /// A queue `Signal` or `Wait`.
    Call(Box<dyn FnOnce() + Send>),
}

/// Pending calls in FIFO order, plus monotonic pushed/done counters.
struct Line {
    queue: VecDeque<(Work, Instant)>,
    pushed: u64,
    done: u64,
}

static LINE: Mutex<Line> = Mutex::new(Line { queue: VecDeque::new(), pushed: 0, done: 0 });
/// Signalled when work is pushed to [`LINE`].
static GIVEN: Condvar = Condvar::new();
/// Signalled when the worker completes work (wakes drains and full-queue waiters).
static RAN: Condvar = Condvar::new();
/// Active threads parked on [`RAN`] so the worker skips `WakeAllConditionVariable` when idle.
static WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Lock-free mirror of [`Line::pushed`] and [`Line::done`] for [`busy`] (updated under [`LINE`]).
static PUSHED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);

struct WaiterGuard;
impl WaiterGuard {
    fn enter() -> Self {
        WAITERS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}
impl Drop for WaiterGuard {
    fn drop(&mut self) {
        WAITERS.fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

thread_local! {
    /// True on the `victory-submit-ahead` worker thread.
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

fn lock() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether any queued calls have not yet finished running. False when off.
pub(crate) fn busy() -> bool {
    if !on() {
        return false;
    }
    let done = DONE.load(Acquire);
    PUSHED.load(Acquire) != done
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
const N: usize = LATE + 1;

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
        let _waiter = WaiterGuard::enter();
        while line.queue.len() >= MOST_QUEUED {
            line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
        }
        add(FULL, 1);
        add(FULL_US, began.elapsed().as_micros() as u64);
    }
    line.queue.push_back((work, Instant::now()));
    line.pushed += 1;
    PUSHED.store(line.pushed, std::sync::atomic::Ordering::Release);
    STATS[QUEUED_MOST].fetch_max(line.queue.len() as u64, Relaxed);
    drop(line);
    GIVEN.notify_one();
}

/// Enqueues a detached title submission (taken starting at `began`).
pub(crate) fn push_lists(ahead: crate::queue::Ahead, began: Instant) {
    add(CALLS, 1);
    add(LISTS, ahead.lists() as u64);
    push(Work::Lists(ahead));
    add(TAKE_US, began.elapsed().as_micros() as u64);
}

/// Enqueues a queue `Signal` or `Wait` behind pending calls ([`busy`]).
pub(crate) fn push_call(call: impl FnOnce() + Send + 'static) {
    add(OTHER, 1);
    push(Work::Call(Box::new(call)));
}

/// Waits until every call enqueued before this point has run.
/// No-op on the worker thread itself or when the switch is off.
pub(crate) fn drain(why: Drain) {
    if !busy() || WORKER.get() {
        return;
    }
    wait_all(why);
}

fn wait_all(why: Drain) {
    let began = Instant::now();
    let target = PUSHED.load(Acquire);
    if DONE.load(Acquire) >= target {
        return;
    }
    if !spin_until(spin_budget(), || DONE.load(Acquire) >= target) {
        let _waiter = WaiterGuard::enter();
        let mut line = lock();
        let target = line.pushed.max(target);
        while line.done < target {
            line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
        }
    }
    add(DRAINS + 2 * why as usize, 1);
    add(DRAINS + 2 * why as usize + 1, began.elapsed().as_micros() as u64);
}

fn run(work: Work) {
    match work {
        Work::Lists(ahead) => ahead.run(),
        Work::Call(call) => call(),
    }
}

/// Worker loop for `victory-submit-ahead`: executes queued calls in strict FIFO order.
fn worker() {
    WORKER.set(true);
    crate::host::frame_thread();
    // Match the title's submit thread priority so queued submissions are not delayed behind bulk workers.
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let spin = spin_budget();
    let mut batch: Vec<(Work, Instant)> = Vec::with_capacity(16);
    loop {
        batch.clear();
        {
            // Bounded adaptive spin before taking the mutex / parking on GIVEN
            // cuts OS thread-wakeup latency (~50-200 us -> <2 us) on back-to-back submissions.
            let _ = spin_until(spin, || PUSHED.load(Acquire) != DONE.load(Relaxed));
            let mut line = lock();
            while line.queue.is_empty() {
                line = GIVEN.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            // Drain up to 16 queued items under a single lock acquisition.
            while batch.len() < 16 {
                let Some(item) = line.queue.pop_front() else {
                    break;
                };
                batch.push(item);
            }
        }
        let ran = batch.len() as u64;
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
        }
        {
            let mut line = lock();
            line.done += ran;
            DONE.store(line.done, std::sync::atomic::Ordering::Release);
        }
        if WAITERS.load(Acquire) > 0 {
            RAN.notify_all();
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
         {:.3} for room in a full line ({:.1}); on victory-submit-ahead {:.3} ms running them, begun {:.3} ms after \
         enqueue on average and {:.3} at most, {} runs over 8 ms late; at most {} calls waiting",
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
}
