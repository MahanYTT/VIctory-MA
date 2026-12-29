//! `VICTORY_BUFFER_AHEAD=0|report|1` (default `1` ON; `0`/`off` disables).
//!
//! A buffer's host copy is normally created lazily on its first draw-time
//! fetch (`crate::shadow::find` / `found`), which can stall recording threads
//! when entering new city blocks. The title writes the buffer view's record
//! before drawing with it (`descriptor::host::HostHeap::make_from`, `By::Write`).
//! When `VICTORY_BUFFER_AHEAD=1`, the written buffer range is handed to a
//! normal-priority background worker (`victory-bufahead`) that pre-creates the
//! host copy via `crate::shadow::find_ahead` ahead of the draw, bounded per-frame
//! (`VICTORY_BUFFER_AHEAD_FRAME_MB`, `VICTORY_BUFFER_AHEAD_FRAME_N`) and by idle
//! budget (`VICTORY_BUFFER_AHEAD_IDLE_MB`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::shadow::Shadow;

/// 0 off (`0`/`off`), 1 report, 2 on (`1`, default ON).
fn mode() -> u8 {
    static M: OnceLock<u8> = OnceLock::new();
    *M.get_or_init(|| {
        let v = std::env::var("VICTORY_BUFFER_AHEAD").unwrap_or_default();
        let m = match v.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "no" => 0,
            "report" => 1,
            "" | "1" | "on" | "true" | "yes" => 2,
            other => {
                tracing::warn!(value = other, "VICTORY_BUFFER_AHEAD: 0, report, or 1; anything else is off");
                0
            }
        };
        if m != 0 {
            tracing::info!(
                "VICTORY_BUFFER_AHEAD={}: buffer view writes pre-create host copies on background worker (frame cap {} MB / {}, idle cap {} MB)",
                if m == 2 { "1" } else { "report" },
                frame_mb(),
                frame_n(),
                idle_mb()
            );
        }
        m
    })
}

#[inline]
pub(crate) fn on() -> bool {
    mode() != 0
}

fn env_u64(var: &str, default: u64) -> u64 {
    std::env::var(var).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

fn lead_ms() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| env_u64("VICTORY_BUFFER_AHEAD_LEAD_MS", 5))
}

fn frame_mb() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| env_u64("VICTORY_BUFFER_AHEAD_FRAME_MB", 32))
}

fn frame_n() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| env_u64("VICTORY_BUFFER_AHEAD_FRAME_N", 32))
}

fn idle_mb() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| env_u64("VICTORY_BUFFER_AHEAD_IDLE_MB", 48))
}

const REHAND_MS: u64 = 2_000;
const MOST_NOTED: usize = 32_768;
const MOST_QUEUED: usize = 4_096;
const AGE_FRAMES: u64 = 300;

#[derive(Clone, Copy)]
enum C {
    Handed,
    HandedMb,
    QueueDrops,
    NotedCleared,
    Made,
    MadeBytes,
    MadeNs,
    FoundMade,
    FoundNs,
    NoCopy,
    SkipFrame,
    SkipIdle,
    Used,
    NeverAged,
    NeverLetGo,
    SlowFetch,
    SlowFetchNs,
    Covered,
    SlowNotFinished,
    SlowSkipped,
    SlowOtherRange,
    SlowOtherCopy,
    SlowNotHanded,
    OtherCopyAlive,
}
const N: usize = C::OtherCopyAlive as usize + 1;
static CN: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static LEAD: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static MADE_LONGEST: AtomicU64 = AtomicU64::new(0);

#[inline]
fn add(c: C, n: u64) {
    CN[c as usize].fetch_add(n, Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Queued,
    Making,
    Made(usize),
    Found(usize),
    NoCopy,
    Skipped,
}

struct Note {
    end: u64,
    first: Instant,
    state: State,
}

static NOTED: Mutex<BTreeMap<u64, Note>> = Mutex::new(BTreeMap::new());

struct Ahead {
    copy: Weak<Shadow>,
    bytes: u64,
    frame: u64,
}
static AHEAD: Mutex<Option<HashMap<usize, Ahead>>> = Mutex::new(None);
/// Lock-free count of tracked pre-created entries in `AHEAD` so draw-time
/// buffer fetches skip locking `AHEAD` completely when no pre-created copies
/// are waiting to be claimed.
static AHEAD_COUNT: AtomicUsize = AtomicUsize::new(0);
static IDLE_BYTES: AtomicU64 = AtomicU64::new(0);

static QUEUE: Mutex<VecDeque<(u64, u64)>> = Mutex::new(VecDeque::new());
static WAKE: Condvar = Condvar::new();

const LOCAL_DEDUP_SLOTS: usize = 16;

#[derive(Clone, Copy)]
struct RecentWrite {
    address: u64,
    end: u64,
    at: Option<Instant>,
}

impl RecentWrite {
    const EMPTY: Self = Self { address: 0, end: 0, at: None };
}

struct LocalDedup {
    slots: [RecentWrite; LOCAL_DEDUP_SLOTS],
    next: usize,
}

impl LocalDedup {
    const fn new() -> Self {
        Self { slots: [RecentWrite::EMPTY; LOCAL_DEDUP_SLOTS], next: 0 }
    }

    fn seen_recently(&self, address: u64, end: u64, now: Instant) -> bool {
        self.slots.iter().any(|slot| {
            slot.address == address
                && slot.end == end
                && slot.at.is_some_and(|at| now.saturating_duration_since(at).as_millis() < u128::from(REHAND_MS))
        })
    }

    fn record(&mut self, address: u64, end: u64, now: Instant) {
        for slot in &mut self.slots {
            if slot.address == address && slot.end == end {
                slot.at = Some(now);
                return;
            }
        }
        self.slots[self.next] = RecentWrite { address, end, at: Some(now) };
        self.next = (self.next + 1) % LOCAL_DEDUP_SLOTS;
    }
}

thread_local! {
    static DRAWING: Cell<bool> = const { Cell::new(false) };
    static CREATED: Cell<bool> = const { Cell::new(false) };
    static RECENT_WRITES: RefCell<LocalDedup> = const { RefCell::new(LocalDedup::new()) };
}

#[inline]
pub(crate) fn creating() {
    CREATED.set(true);
}

pub(crate) struct Drawing;

#[inline]
pub(crate) fn drawing() -> Option<Drawing> {
    if !on() {
        return None;
    }
    DRAWING.set(true);
    Some(Drawing)
}

impl Drop for Drawing {
    fn drop(&mut self) {
        DRAWING.set(false);
    }
}

#[inline(never)]
pub(crate) fn written(address: u64, len: u64) {
    if address == 0 || len == 0 {
        return;
    }
    let end = address.saturating_add(len);
    let now = Instant::now();
    // Fast per-thread dedup absorbs repeated descriptor writes to the same
    // buffer range within `REHAND_MS` without touching the global `NOTED` lock.
    if RECENT_WRITES.with(|cache| cache.borrow().seen_recently(address, end, now)) {
        return;
    }
    {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = noted.get(&address)
            && n.end == end
            && now.saturating_duration_since(n.first).as_millis() < u128::from(REHAND_MS)
        {
            RECENT_WRITES.with(|cache| cache.borrow_mut().record(address, end, n.first));
            return;
        }
        if noted.len() >= MOST_NOTED {
            noted.clear();
            add(C::NotedCleared, 1);
        }
        noted.insert(address, Note { end, first: now, state: State::Queued });
    }
    RECENT_WRITES.with(|cache| cache.borrow_mut().record(address, end, now));
    add(C::Handed, 1);
    add(C::HandedMb, len);
    if mode() != 2 {
        return;
    }
    start_worker();
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= MOST_QUEUED {
        add(C::QueueDrops, 1);
        return;
    }
    q.push_back((address, len));
    drop(q);
    WAKE.notify_one();
}

fn set_state(address: u64, state: State) {
    if let Some(n) = NOTED.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&address) {
        n.state = state;
    }
}

fn start_worker() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let spawned = std::thread::Builder::new().name("victory-bufahead".into()).spawn(worker);
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "VICTORY_BUFFER_AHEAD: worker failed to start");
        }
    });
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
    fn GetCurrentThread() -> *mut std::ffi::c_void;
}

/// Worker thread priority: `THREAD_PRIORITY_NORMAL` (0) by default, or
/// `THREAD_PRIORITY_BELOW_NORMAL` (-1) when `VICTORY_BUFFER_AHEAD_PACE=0`.
fn priority(pace: Option<&str>) -> i32 {
    if pace.is_some_and(|v| v.trim() == "0") { -1 } else { 0 }
}

fn worker() {
    let priority = priority(std::env::var("VICTORY_BUFFER_AHEAD_PACE").ok().as_deref());
    // SAFETY: current thread pseudo-handle on our own background worker thread.
    #[cfg(windows)]
    unsafe {
        SetThreadPriority(GetCurrentThread(), priority);
    }
    #[cfg(not(windows))]
    let _ = priority;
    let mut frame = 0u64;
    let (mut frame_bytes, mut frame_count) = (0u64, 0u64);
    loop {
        let (address, len) = {
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(item) = q.pop_front() {
                    break item;
                }
                q = WAKE
                    .wait_timeout(q, Duration::from_millis(500))
                    .map(|r| r.0)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
        };
        let now_frame = crate::frame::current();
        if now_frame != frame {
            (frame, frame_bytes, frame_count) = (now_frame, 0, 0);
        }
        age(now_frame);
        if frame_bytes.saturating_add(len) > frame_mb() << 20 || frame_count >= frame_n() {
            add(C::SkipFrame, 1);
            set_state(address, State::Skipped);
            continue;
        }
        if IDLE_BYTES.load(Relaxed) > idle_mb() << 20 {
            add(C::SkipIdle, 1);
            set_state(address, State::Skipped);
            continue;
        }
        set_state(address, State::Making);
        let began = Instant::now();
        CREATED.set(false);
        let copy = crate::shadow::find_ahead(address, len);
        let made = CREATED.get();
        let ns = began.elapsed().as_nanos() as u64;
        let Some(copy) = copy else {
            add(C::NoCopy, 1);
            set_state(address, State::NoCopy);
            continue;
        };
        let id = Arc::as_ptr(&copy) as usize;
        if made {
            add(C::Made, 1);
            add(C::MadeBytes, len);
            add(C::MadeNs, ns);
            MADE_LONGEST.fetch_max(ns, Relaxed);
            frame_bytes = frame_bytes.saturating_add(len);
            frame_count += 1;
            IDLE_BYTES.fetch_add(len, Relaxed);
            {
                let mut g = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
                let map = g.get_or_insert_with(HashMap::new);
                let replaced = map.insert(id, Ahead { copy: Arc::downgrade(&copy), bytes: len, frame: now_frame });
                if let Some(prev) = replaced {
                    IDLE_BYTES.fetch_sub(prev.bytes.min(IDLE_BYTES.load(Relaxed)), Relaxed);
                } else {
                    AHEAD_COUNT.fetch_add(1, Relaxed);
                }
            }
            set_state(address, State::Made(id));
        } else {
            add(C::FoundMade, 1);
            add(C::FoundNs, ns);
            set_state(address, State::Found(id));
        }
    }
}

fn age(frame: u64) {
    if AHEAD_COUNT.load(Relaxed) == 0 {
        return;
    }
    let mut g = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = g.as_mut() else { return };
    let before = map.len();
    map.retain(|_, a| {
        let gone = a.copy.strong_count() == 0;
        let old = frame.saturating_sub(a.frame) > AGE_FRAMES;
        if gone || old {
            add(if gone { C::NeverLetGo } else { C::NeverAged }, 1);
            IDLE_BYTES.fetch_sub(a.bytes.min(IDLE_BYTES.load(Relaxed)), Relaxed);
            return false;
        }
        true
    });
    let removed = before.saturating_sub(map.len());
    if removed != 0 {
        AHEAD_COUNT.fetch_sub(removed, Relaxed);
    }
}

/// Token returned by [`fetch_begin`]. In non-diagnostic `VICTORY_BUFFER_AHEAD=1`
/// mode, timing is skipped to avoid a `QueryPerformanceCounter` syscall on every
/// draw-time buffer fetch while still tracking pre-created copy consumption.
#[derive(Clone, Copy)]
pub(crate) struct FetchToken(Option<Instant>);

#[inline]
pub(crate) fn fetch_begin() -> Option<FetchToken> {
    if !on() || !DRAWING.get() {
        return None;
    }
    let timed = cfg!(feature = "diagnostics") || mode() == 1;
    Some(FetchToken(timed.then(Instant::now)))
}

#[inline]
pub(crate) fn fetch_end(token: Option<FetchToken>, address: u64, len: u64, copy: usize) {
    let Some(FetchToken(began)) = token else { return };
    if copy != 0 && AHEAD_COUNT.load(Relaxed) != 0 {
        let mut g = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = g.as_mut().and_then(|m| m.remove(&copy)) {
            AHEAD_COUNT.fetch_sub(1, Relaxed);
            add(C::Used, 1);
            IDLE_BYTES.fetch_sub(a.bytes.min(IDLE_BYTES.load(Relaxed)), Relaxed);
        }
    }
    let Some(began) = began else { return };
    let ns = began.elapsed().as_nanos() as u64;
    if ns < 1_000_000 {
        return;
    }
    add(C::SlowFetch, 1);
    add(C::SlowFetchNs, ns);
    let noted = NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .range(..=address)
        .next_back()
        .filter(|(_, n)| n.end > address)
        .map(|(&start, n)| (start, n.end, n.first, n.state));
    let Some((start, end, first, state)) = noted else {
        LEAD[0].fetch_add(1, Relaxed);
        add(C::SlowNotHanded, 1);
        return;
    };
    let lead = began.saturating_duration_since(first).as_secs_f64() * 1e3;
    let bucket = match lead {
        l if l < 1.0 => 1,
        l if l < 5.0 => 2,
        l if l < 20.0 => 3,
        l if l < 100.0 => 4,
        _ => 5,
    };
    LEAD[bucket].fetch_add(1, Relaxed);
    if lead >= lead_ms() as f64 {
        add(C::Covered, 1);
    }
    if mode() != 2 {
        return;
    }
    if (start, end) != (address, address.saturating_add(len)) {
        add(C::SlowOtherRange, 1);
        return;
    }
    match state {
        State::Queued | State::Making => add(C::SlowNotFinished, 1),
        State::Skipped => add(C::SlowSkipped, 1),
        State::Made(id) | State::Found(id) if id != copy => {
            add(C::SlowOtherCopy, 1);
            let alive = AHEAD
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|m| m.get(&id))
                .is_some_and(|a| a.copy.strong_count() > 0);
            if alive {
                add(C::OtherCopyAlive, 1);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_worker_runs_at_normal_priority_unless_told_otherwise() {
        assert_eq!(super::priority(None), 0);
        assert_eq!(super::priority(Some("1")), 0);
        assert_eq!(super::priority(Some(" 0 ")), -1);
    }

    #[test]
    fn local_dedup_absorbs_recent_writes_and_expires_after_window() {
        let mut dedup = super::LocalDedup::new();
        let start = super::Instant::now();
        assert!(!dedup.seen_recently(0x1000, 0x2000, start));
        dedup.record(0x1000, 0x2000, start);
        assert!(dedup.seen_recently(0x1000, 0x2000, start + super::Duration::from_millis(500)));
        assert!(!dedup.seen_recently(0x1000, 0x3000, start + super::Duration::from_millis(500)));
        assert!(!dedup.seen_recently(0x1000, 0x2000, start + super::Duration::from_millis(super::REHAND_MS)));
    }
}
