//! Opt-in per-phase render recording audit and Phase-1 (`lighting`) critical-path scheduling.
//!
//! Profiling of the title's parallel subrender passes shows Phase 1 (`lighting`, phase ID `1`)
//! runs single-threaded for ~9.9 ms CPU and finishes last in ~98% of frames while the remaining
//! recording workers sit idle after ~8 ms. Two pieces live here:
//!
//! 1. **Phase-1 critical-path priority elevation** (`VICTORY_PHASE1_PRIORITY`, default `highest` / `+2`;
//!    set `0` or `off` to disable for A/B testing): while a recording worker invokes Phase 1
//!    (`frame_render_phase_invoke` with `id == 1`), its Windows thread priority is raised to
//!    `THREAD_PRIORITY_HIGHEST` (`+2`, strictly below real-time audio `TIME_CRITICAL = 15`), and
//!    restored to its previous value via [`PriorityGuard`] as soon as Phase 1 returns.
//! 2. **Opt-in per-phase breakdown audit** (`VICTORY_PHASE_AUDIT=1`, default off; zero overhead when
//!    disabled): hooks `frame_post_frame_token`, `frame_run_render_phases`, and
//!    `frame_render_phase_invoke` together with lightweight thread-local TSC bucket scopes in
//!    `tablefill`, `draw`, and `list` to break every phase down into mutually exclusive
//!    `table_fills`, `root_args`, `d3d12_calls`, and `other` (title/misc CPU) time, plus exact
//!    start/end offsets from `run_phases` entry and pre-lighting interval coverage (`[0..p1_start]`).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Phase ID for `lighting` in the title's `RenderPhases` table.
pub const LIGHTING_PHASE_ID: u32 = 1;

const MAX_BUCKETS: usize = 3;
const MAX_LOCAL_EVENTS: usize = 32;
const MAX_RETAINED_FRAMES: usize = 64;

/// Mutually exclusive CPU breakdown buckets within a render phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Bucket {
    /// Descriptor-table fill & list building (`tablefill::filled`, `draw::State::table_lists`, `sampler_tables`).
    TableFills = 0,
    /// Root signature, pipeline, user-data, and root-view resolution in `draw::State::bind` (excluding table fills & D3D12 COM calls).
    RootArgs = 1,
    /// Host `ID3D12GraphicsCommandList::*` recording calls in `draw` and `list`.
    D3D12Calls = 2,
}

/// Cached state of `VICTORY_PHASE_AUDIT`: `0` = uninitialized, `1` = off, `2` = on.
static AUDIT_STATE: AtomicU8 = AtomicU8::new(0);

fn parse_audit_flag(value: Option<&OsStr>) -> bool {
    let Some(raw) = value.and_then(|v| v.to_str()) else {
        return false;
    };
    let s = raw.trim();
    s == "1"
        || s.eq_ignore_ascii_case("on")
        || s.eq_ignore_ascii_case("true")
        || s.eq_ignore_ascii_case("yes")
}

#[cold]
#[inline(never)]
fn init_enabled() -> bool {
    static INIT: OnceLock<bool> = OnceLock::new();
    let on = *INIT.get_or_init(|| {
        let on = parse_audit_flag(victory_core::switch::env_os("VICTORY_PHASE_AUDIT").as_deref());
        if on {
            let _ = BASE.get_or_init(|| (Instant::now(), rdtsc()));
            tracing::info!("phase audit: enabled via VICTORY_PHASE_AUDIT=1 (per-phase breakdown + pre-lighting timeline)");
        }
        on
    });
    AUDIT_STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

/// Whether `VICTORY_PHASE_AUDIT` is enabled (single atomic byte check on hot paths).
#[inline(always)]
pub fn enabled() -> bool {
    let state = AUDIT_STATE.load(Ordering::Relaxed);
    if state != 0 {
        return state == 2;
    }
    init_enabled()
}

/// Cached target priority for Phase 1: `i8::MIN` = uninit, `127` = disabled, `-2..=2` = target priority.
static BOOST_STATE: AtomicI8 = AtomicI8::new(i8::MIN);
static PHASE1_BOOSTED_CALLS: AtomicU64 = AtomicU64::new(0);

fn parse_priority_flag(value: Option<&OsStr>) -> Option<i32> {
    let Some(raw) = value.and_then(|v| v.to_str()) else {
        return Some(2);
    };
    let s = raw.trim();
    if s.is_empty()
        || s.eq_ignore_ascii_case("on")
        || s.eq_ignore_ascii_case("true")
        || s.eq_ignore_ascii_case("yes")
        || s.eq_ignore_ascii_case("highest")
    {
        return Some(2);
    }
    if s == "0"
        || s.eq_ignore_ascii_case("off")
        || s.eq_ignore_ascii_case("false")
        || s.eq_ignore_ascii_case("no")
    {
        return None;
    }
    if s.eq_ignore_ascii_case("above") || s.eq_ignore_ascii_case("above_normal") {
        return Some(1);
    }
    if let Ok(n) = s.parse::<i32>() {
        return Some(n.clamp(-2, 2));
    }
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(value = s, "phase 1 priority: unrecognized VICTORY_PHASE1_PRIORITY; using highest (+2)");
    });
    Some(2)
}

#[cold]
#[inline(never)]
fn init_priority_boost() -> Option<i32> {
    static INIT: OnceLock<Option<i32>> = OnceLock::new();
    let target = *INIT.get_or_init(|| {
        let target = parse_priority_flag(victory_core::switch::env_os("VICTORY_PHASE1_PRIORITY").as_deref());
        match target {
            Some(p) => tracing::info!(priority = p, "phase 1 (lighting) critical-path priority elevation enabled (VICTORY_PHASE1_PRIORITY=0: off)"),
            None => tracing::info!("phase 1 (lighting) critical-path priority elevation disabled via VICTORY_PHASE1_PRIORITY"),
        }
        target
    });
    BOOST_STATE.store(target.map_or(127, |p| p as i8), Ordering::Relaxed);
    target
}

/// Target Windows thread priority for Phase 1 (`None` when disabled via `VICTORY_PHASE1_PRIORITY=0`/`off`).
#[inline(always)]
pub fn priority_boost_target() -> Option<i32> {
    let raw = BOOST_STATE.load(Ordering::Relaxed);
    match raw {
        i8::MIN => init_priority_boost(),
        127 => None,
        v => Some(i32::from(v)),
    }
}

/// Whether Phase-1 critical-path priority elevation is enabled.
#[inline(always)]
pub fn priority_boost_enabled() -> bool {
    priority_boost_target().is_some()
}

/// RAII guard restoring the calling thread's original priority after Phase 1 finishes.
pub struct PriorityGuard {
    previous: i32,
}

impl Drop for PriorityGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
            // SAFETY: pseudo-handle is valid for the current thread; restores the exact priority read before elevation.
            unsafe { SetThreadPriority(GetCurrentThread(), self.previous) };
        }
    }
}

/// Elevates the calling worker thread's Windows priority for the duration of Phase 1 (`lighting`).
/// No-op when `VICTORY_PHASE1_PRIORITY` is off or the thread is already at or above the target priority.
pub fn boost_phase1() -> Option<PriorityGuard> {
    let target = priority_boost_target()?;
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority, SetThreadPriority};
        const THREAD_PRIORITY_ERROR_RETURN: i32 = i32::MAX;
        // SAFETY: `GetCurrentThread()` returns the pseudo-handle for the calling thread.
        unsafe {
            let thread = GetCurrentThread();
            let previous = GetThreadPriority(thread);
            if previous == THREAD_PRIORITY_ERROR_RETURN || previous >= target {
                return None;
            }
            if SetThreadPriority(thread, target) != 0 {
                if enabled() {
                    PHASE1_BOOSTED_CALLS.fetch_add(1, Ordering::Relaxed);
                }
                return Some(PriorityGuard { previous });
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        let _ = target;
        None
    }
}

static PHASE_NAMES: OnceLock<&'static [(u32, &'static str)]> = OnceLock::new();

/// Registers the title build's render phase ID -> name table for reporting.
pub fn set_names(names: &'static [(u32, &'static str)]) {
    let _ = PHASE_NAMES.set(names);
}

fn phase_name(id: u32) -> String {
    if let Some(names) = PHASE_NAMES.get()
        && let Some((_, name)) = names.iter().find(|(n, _)| *n == id)
    {
        return format!("phase {id} ({name})");
    }
    format!("phase {id}")
}

#[inline(always)]
fn rdtsc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: reads the processor timestamp counter.
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

static BASE: OnceLock<(Instant, u64)> = OnceLock::new();

#[inline(always)]
fn now_ns() -> u64 {
    let (base, _) = BASE.get_or_init(|| (Instant::now(), rdtsc()));
    base.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// Active frame sequence and anchors (all nanoseconds relative to `BASE`).
static FRAME_SEQ: AtomicU64 = AtomicU64::new(1);
static CUR_TOKEN_NS: AtomicU64 = AtomicU64::new(0);
static CUR_RUN_ANCHOR_NS: AtomicU64 = AtomicU64::new(0);
static TOKEN_SEEN: AtomicBool = AtomicBool::new(false);

struct ActivePhase {
    id: u32,
    frame_seq: u64,
    start_ns: u64,
    start_instant: Instant,
    start_ticks: [u64; MAX_BUCKETS],
    child_wall_ns: u64,
    child_ticks: [u64; MAX_BUCKETS],
}

#[derive(Clone, Copy, Debug)]
struct PhaseEvent {
    frame_seq: u64,
    id: u32,
    thread_tag: u64,
    start_ns: u64,
    end_ns: u64,
    wall_ns: u64,
    ticks: [u64; MAX_BUCKETS],
}

struct Local {
    in_phase: Cell<u32>,
    active: Cell<Option<(u8, u64)>>,
    ticks: [Cell<u64>; MAX_BUCKETS],
    last_flushed_seq: Cell<u64>,
    stack: RefCell<Vec<ActivePhase>>,
    events: RefCell<Vec<PhaseEvent>>,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            in_phase: Cell::new(0),
            active: Cell::new(None),
            ticks: [const { Cell::new(0) }; MAX_BUCKETS],
            last_flushed_seq: Cell::new(0),
            stack: RefCell::new(Vec::with_capacity(4)),
            events: RefCell::new(Vec::with_capacity(MAX_LOCAL_EVENTS)),
        }
    }
}

thread_local! {
    static LOCAL: Local = Local::default();
}

#[inline(always)]
fn thread_tag() -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        // SAFETY: returns the calling OS thread ID.
        u64::from(unsafe { GetCurrentThreadId() })
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// RAII guard for a sub-bucket (`TableFills`, `RootArgs`, `D3D12Calls`) inside an audited phase.
pub(crate) struct Scope {
    restore: Option<u8>,
}

impl Drop for Scope {
    #[inline(always)]
    fn drop(&mut self) {
        let now = rdtsc();
        let _ = LOCAL.try_with(|l| {
            if let Some((cur, since)) = l.active.get() {
                let cell = &l.ticks[cur as usize];
                cell.set(cell.get().saturating_add(now.saturating_sub(since)));
            }
            l.active.set(self.restore.map(|b| (b, now)));
        });
    }
}

#[inline(never)]
fn enter_bucket(l: &Local, bucket: Bucket) -> Scope {
    let now = rdtsc();
    let prev = l.active.get();
    if let Some((prev_b, prev_since)) = prev {
        let cell = &l.ticks[prev_b as usize];
        cell.set(cell.get().saturating_add(now.saturating_sub(prev_since)));
    }
    l.active.set(Some((bucket as u8, now)));
    Scope { restore: prev.map(|(b, _)| b) }
}

/// Enters a breakdown timing scope if `VICTORY_PHASE_AUDIT=1` and the calling thread is inside a phase.
#[inline(always)]
pub(crate) fn scope(bucket: Bucket) -> Option<Scope> {
    if !enabled() {
        return None;
    }
    LOCAL.with(|l| {
        if l.in_phase.get() == 0 {
            return None;
        }
        Some(enter_bucket(l, bucket))
    })
}

#[inline(always)]
pub(crate) fn table_fills() -> Option<Scope> {
    scope(Bucket::TableFills)
}

#[inline(always)]
pub(crate) fn root_args() -> Option<Scope> {
    scope(Bucket::RootArgs)
}

#[inline(always)]
pub(crate) fn d3d12_calls() -> Option<Scope> {
    scope(Bucket::D3D12Calls)
}

/// RAII guard for one `frame_render_phase_invoke` call.
pub struct PhaseGuard {
    _marker: (),
}

/// Marks entry into a render phase on the calling thread (`VICTORY_PHASE_AUDIT=1`).
pub fn enter_phase(id: u32) -> PhaseGuard {
    let start_instant = Instant::now();
    let start_ns = now_ns();
    let frame_seq = FRAME_SEQ.load(Ordering::Acquire);
    LOCAL.with(|l| {
        // Flush stale buffered events once the frame advances so completed frames retire promptly.
        let prev_seq = l.last_flushed_seq.get();
        if prev_seq != frame_seq {
            l.last_flushed_seq.set(frame_seq);
            let pending = std::mem::take(&mut *l.events.borrow_mut());
            if !pending.is_empty() {
                push_events(pending);
            }
        }
        l.in_phase.set(l.in_phase.get() + 1);
        let start_ticks = std::array::from_fn(|i| l.ticks[i].get());
        l.stack.borrow_mut().push(ActivePhase {
            id,
            frame_seq,
            start_ns,
            start_instant,
            start_ticks,
            child_wall_ns: 0,
            child_ticks: [0; MAX_BUCKETS],
        });
    });
    PhaseGuard { _marker: () }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        let end_ns = now_ns();
        let flushed = LOCAL
            .try_with(|l| {
                // Ensure any stray active bucket closes cleanly at phase exit.
                if let Some((cur, since)) = l.active.take() {
                    let now = rdtsc();
                    let cell = &l.ticks[cur as usize];
                    cell.set(cell.get().saturating_add(now.saturating_sub(since)));
                }
                l.in_phase.set(l.in_phase.get().saturating_sub(1));
                let Some(active) = l.stack.borrow_mut().pop() else {
                    return None;
                };
                let inclusive_wall = active.start_instant.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                let inclusive_ticks: [u64; MAX_BUCKETS] =
                    std::array::from_fn(|i| l.ticks[i].get().saturating_sub(active.start_ticks[i]));
                if let Some(parent) = l.stack.borrow_mut().last_mut() {
                    parent.child_wall_ns = parent.child_wall_ns.saturating_add(inclusive_wall);
                    for (p, &c) in parent.child_ticks.iter_mut().zip(&inclusive_ticks) {
                        *p = p.saturating_add(c);
                    }
                }
                let wall_ns = inclusive_wall.saturating_sub(active.child_wall_ns);
                let ticks: [u64; MAX_BUCKETS] =
                    std::array::from_fn(|i| inclusive_ticks[i].saturating_sub(active.child_ticks[i]));
                let event = PhaseEvent {
                    frame_seq: active.frame_seq,
                    id: active.id,
                    thread_tag: thread_tag(),
                    start_ns: active.start_ns,
                    end_ns,
                    wall_ns,
                    ticks,
                };
                let mut events = l.events.borrow_mut();
                events.push(event);
                if events.len() >= MAX_LOCAL_EVENTS {
                    Some(std::mem::take(&mut *events))
                } else {
                    None
                }
            })
            .ok()
            .flatten();
        if let Some(batch) = flushed {
            push_events(batch);
        }
    }
}

/// Called on the render thread at `frame_post_frame_token`.
pub fn frame_token() {
    if !enabled() {
        return;
    }
    TOKEN_SEEN.store(true, Ordering::Release);
    let now = now_ns();
    let seq = FRAME_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    CUR_TOKEN_NS.store(now, Ordering::Release);
    CUR_RUN_ANCHOR_NS.store(0, Ordering::Release);
    let mut c = COLLECTOR.lock().unwrap_or_else(|e| e.into_inner());
    c.on_frame_token(seq, now);
}

/// RAII guard around `frame_run_render_phases` on the render thread.
pub struct RunPhasesGuard {
    frame_seq: u64,
    started: Instant,
    start_ns: u64,
}

/// Enters `frame_run_render_phases` on the render thread (`VICTORY_PHASE_AUDIT=1`).
pub fn run_phases_scope() -> RunPhasesGuard {
    let started = Instant::now();
    let start_ns = now_ns();
    let frame_seq = if TOKEN_SEEN.load(Ordering::Acquire) {
        FRAME_SEQ.load(Ordering::Acquire)
    } else {
        FRAME_SEQ.fetch_add(1, Ordering::AcqRel) + 1
    };
    let _ = CUR_RUN_ANCHOR_NS.compare_exchange(0, start_ns, Ordering::AcqRel, Ordering::Relaxed);
    {
        let mut c = COLLECTOR.lock().unwrap_or_else(|e| e.into_inner());
        c.on_run_phases_enter(frame_seq, start_ns);
    }
    RunPhasesGuard { frame_seq, started, start_ns }
}

impl Drop for RunPhasesGuard {
    fn drop(&mut self) {
        let end_ns = now_ns();
        let wall_ns = self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let pending = LOCAL.with(|l| std::mem::take(&mut *l.events.borrow_mut()));
        let mut c = COLLECTOR.lock().unwrap_or_else(|e| e.into_inner());
        c.push_events(pending);
        c.on_run_phases_exit(self.frame_seq, self.start_ns, end_ns, wall_ns);
        c.retire_before(self.frame_seq.saturating_sub(1));
    }
}

#[derive(Default)]
struct FrameRecord {
    token_ns: u64,
    run_enter_ns: u64,
    run_exit_ns: u64,
    run_wall_ns: u64,
    run_calls: u32,
    events: Vec<PhaseEvent>,
}

#[derive(Default, Clone, Copy)]
struct PhaseAgg {
    calls: u64,
    frames_seen: u64,
    wall_ns: u64,
    max_wall_ns: u64,
    start_offset_ns_sum: u64,
    end_offset_ns_sum: u64,
    ticks: [u64; MAX_BUCKETS],
}

#[derive(Default, Clone, Copy)]
struct PreLightingAgg {
    calls: u64,
    pre_wall_ns: u64,
    start_offset_ns_sum: u64,
    end_offset_ns_sum: u64,
}

#[derive(Default)]
struct WindowAgg {
    frames: u64,
    run_phases_calls: u64,
    run_phases_wall_ns: u64,
    run_phases_max_ns: u64,
    token_to_run_ns_sum: u64,
    token_to_run_frames: u64,
    p1_frames: u64,
    p1_start_ns_sum: u64,
    p1_start_max_ns: u64,
    p1_dur_ns_sum: u64,
    p1_dur_max_ns: u64,
    p1_end_ns_sum: u64,
    p1_last_frames: u64,
    p1_tail_ns_sum: u64,
    p1_threads: BTreeMap<u64, u64>,
    pre_covered_ns_sum: u64,
    pre_gap_ns_sum: u64,
    pre_phases: BTreeMap<u32, PreLightingAgg>,
    phases: BTreeMap<u32, PhaseAgg>,
}

#[derive(Default)]
struct Collector {
    frames: BTreeMap<u64, FrameRecord>,
    agg: WindowAgg,
}

static COLLECTOR: Mutex<Collector> = Mutex::new(Collector {
    frames: BTreeMap::new(),
    agg: WindowAgg {
        frames: 0,
        run_phases_calls: 0,
        run_phases_wall_ns: 0,
        run_phases_max_ns: 0,
        token_to_run_ns_sum: 0,
        token_to_run_frames: 0,
        p1_frames: 0,
        p1_start_ns_sum: 0,
        p1_start_max_ns: 0,
        p1_dur_ns_sum: 0,
        p1_dur_max_ns: 0,
        p1_end_ns_sum: 0,
        p1_last_frames: 0,
        p1_tail_ns_sum: 0,
        p1_threads: BTreeMap::new(),
        pre_covered_ns_sum: 0,
        pre_gap_ns_sum: 0,
        pre_phases: BTreeMap::new(),
        phases: BTreeMap::new(),
    },
});

fn push_events(events: Vec<PhaseEvent>) {
    let mut c = COLLECTOR.lock().unwrap_or_else(|e| e.into_inner());
    c.push_events(events);
}

impl Collector {
    fn on_frame_token(&mut self, seq: u64, now_ns: u64) {
        self.frames.entry(seq).or_default().token_ns = now_ns;
        self.trim_excess();
    }

    fn on_run_phases_enter(&mut self, seq: u64, now_ns: u64) {
        let f = self.frames.entry(seq).or_default();
        if f.run_enter_ns == 0 {
            f.run_enter_ns = now_ns;
        }
        f.run_calls += 1;
        self.trim_excess();
    }

    fn on_run_phases_exit(&mut self, seq: u64, _start_ns: u64, end_ns: u64, wall_ns: u64) {
        let f = self.frames.entry(seq).or_default();
        f.run_exit_ns = f.run_exit_ns.max(end_ns);
        f.run_wall_ns = f.run_wall_ns.saturating_add(wall_ns);
    }

    fn push_events(&mut self, events: Vec<PhaseEvent>) {
        for ev in events {
            self.frames.entry(ev.frame_seq).or_default().events.push(ev);
        }
        self.trim_excess();
    }

    fn trim_excess(&mut self) {
        while self.frames.len() > MAX_RETAINED_FRAMES {
            if let Some((&oldest, _)) = self.frames.first_key_value() {
                if let Some(frame) = self.frames.remove(&oldest) {
                    self.agg.ingest(&frame);
                }
            }
        }
    }

    fn retire_before(&mut self, cutoff_seq: u64) {
        let keys: Vec<u64> = self.frames.range(..cutoff_seq).map(|(&k, _)| k).collect();
        for k in keys {
            if let Some(frame) = self.frames.remove(&k) {
                self.agg.ingest(&frame);
            }
        }
    }
}

/// Computes merged interval union coverage within `[lo, hi]` in nanoseconds.
fn merged_coverage_ns(intervals: &mut [(u64, u64)], lo: u64, hi: u64) -> u64 {
    if hi <= lo || intervals.is_empty() {
        return 0;
    }
    for (s, e) in intervals.iter_mut() {
        *s = (*s).clamp(lo, hi);
        *e = (*e).clamp(*s, hi);
    }
    intervals.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut covered = 0u64;
    let mut cur_s = lo;
    let mut cur_e = lo;
    for &(s, e) in intervals.iter() {
        if e <= s {
            continue;
        }
        if s > cur_e {
            covered = covered.saturating_add(cur_e - cur_s);
            cur_s = s;
            cur_e = e;
        } else if e > cur_e {
            cur_e = e;
        }
    }
    covered.saturating_add(cur_e - cur_s)
}

impl WindowAgg {
    fn ingest(&mut self, frame: &FrameRecord) {
        if frame.events.is_empty() && frame.run_calls == 0 {
            return;
        }
        self.frames += 1;
        self.run_phases_calls += u64::from(frame.run_calls);
        self.run_phases_wall_ns += frame.run_wall_ns;
        self.run_phases_max_ns = self.run_phases_max_ns.max(frame.run_wall_ns);
        if frame.token_ns != 0 && frame.run_enter_ns >= frame.token_ns {
            self.token_to_run_ns_sum += frame.run_enter_ns - frame.token_ns;
            self.token_to_run_frames += 1;
        }
        let anchor = if frame.run_enter_ns != 0 {
            frame.run_enter_ns
        } else {
            frame.events.iter().map(|e| e.start_ns).min().unwrap_or(0)
        };
        if frame.events.is_empty() {
            return;
        }

        let mut seen_ids: Vec<u32> = Vec::with_capacity(32);
        let mut p1_start = u64::MAX;
        let mut p1_end = 0u64;
        let mut p1_dur = 0u64;
        let mut p1_thread = 0u64;
        let mut other_end = 0u64;

        for ev in &frame.events {
            let agg = self.phases.entry(ev.id).or_default();
            agg.calls += 1;
            agg.wall_ns = agg.wall_ns.saturating_add(ev.wall_ns);
            agg.max_wall_ns = agg.max_wall_ns.max(ev.wall_ns);
            agg.start_offset_ns_sum = agg.start_offset_ns_sum.saturating_add(ev.start_ns.saturating_sub(anchor));
            agg.end_offset_ns_sum = agg.end_offset_ns_sum.saturating_add(ev.end_ns.saturating_sub(anchor));
            for (dst, &src) in agg.ticks.iter_mut().zip(&ev.ticks) {
                *dst = dst.saturating_add(src);
            }
            if !seen_ids.contains(&ev.id) {
                seen_ids.push(ev.id);
                agg.frames_seen += 1;
            }
            if ev.id == LIGHTING_PHASE_ID {
                p1_start = p1_start.min(ev.start_ns);
                p1_end = p1_end.max(ev.end_ns);
                p1_dur = p1_dur.saturating_add(ev.wall_ns);
                p1_thread = ev.thread_tag;
            } else {
                other_end = other_end.max(ev.end_ns);
            }
        }

        if p1_start != u64::MAX {
            self.p1_frames += 1;
            let start_off = p1_start.saturating_sub(anchor);
            let end_off = p1_end.saturating_sub(anchor);
            self.p1_start_ns_sum = self.p1_start_ns_sum.saturating_add(start_off);
            self.p1_start_max_ns = self.p1_start_max_ns.max(start_off);
            self.p1_dur_ns_sum = self.p1_dur_ns_sum.saturating_add(p1_dur);
            self.p1_dur_max_ns = self.p1_dur_max_ns.max(p1_dur);
            self.p1_end_ns_sum = self.p1_end_ns_sum.saturating_add(end_off);
            *self.p1_threads.entry(p1_thread).or_default() += 1;
            if p1_end >= other_end {
                self.p1_last_frames += 1;
                self.p1_tail_ns_sum = self.p1_tail_ns_sum.saturating_add(p1_end.saturating_sub(other_end));
            }
            if p1_start > anchor {
                let mut intervals: Vec<(u64, u64)> = Vec::new();
                for ev in &frame.events {
                    if ev.id != LIGHTING_PHASE_ID && ev.start_ns < p1_start {
                        let s = ev.start_ns.max(anchor);
                        let e = ev.end_ns.min(p1_start);
                        if e > s {
                            intervals.push((s, e));
                            let pre = self.pre_phases.entry(ev.id).or_default();
                            pre.calls += 1;
                            pre.pre_wall_ns = pre.pre_wall_ns.saturating_add(e - s);
                            pre.start_offset_ns_sum = pre.start_offset_ns_sum.saturating_add(s - anchor);
                            pre.end_offset_ns_sum = pre.end_offset_ns_sum.saturating_add(ev.end_ns.saturating_sub(anchor));
                        }
                    }
                }
                let covered = merged_coverage_ns(&mut intervals, anchor, p1_start);
                self.pre_covered_ns_sum = self.pre_covered_ns_sum.saturating_add(covered);
                self.pre_gap_ns_sum = self.pre_gap_ns_sum.saturating_add(start_off.saturating_sub(covered));
            }
        }
    }
}

/// Converts processor TSC ticks to nanoseconds based on calibration against `BASE`.
fn ns_per_tick() -> f64 {
    let Some((base_instant, base_tsc)) = BASE.get() else {
        return 0.0;
    };
    let ticks = rdtsc().saturating_sub(*base_tsc).max(1) as f64;
    base_instant.elapsed().as_nanos() as f64 / ticks
}

/// Logs the per-phase audit and Phase-1 late-start summary every ~5s when `VICTORY_PHASE_AUDIT=1`.
pub(crate) fn report() {
    if !enabled() {
        return;
    }
    let agg = {
        let mut c = COLLECTOR.lock().unwrap_or_else(|e| e.into_inner());
        let cutoff = FRAME_SEQ.load(Ordering::Acquire).saturating_sub(1);
        c.retire_before(cutoff);
        std::mem::take(&mut c.agg)
    };
    let boosted = PHASE1_BOOSTED_CALLS.swap(0, Ordering::Relaxed);
    if agg.frames == 0 {
        return;
    }
    let frames = agg.frames as f64;
    let to_ms = |ns: u64| ns as f64 / 1e6;
    let avg_ms = |ns: u64| to_ms(ns) / frames;
    let tick_to_ms = ns_per_tick() / 1e6;

    let token_to_run_ms = if agg.token_to_run_frames > 0 {
        to_ms(agg.token_to_run_ns_sum) / agg.token_to_run_frames as f64
    } else {
        0.0
    };
    let p1_text = if agg.p1_frames > 0 {
        let pf = agg.p1_frames as f64;
        let tail_ms = if agg.p1_last_frames > 0 {
            to_ms(agg.p1_tail_ns_sum) / agg.p1_last_frames as f64
        } else {
            0.0
        };
        let mut pre: Vec<(u32, PreLightingAgg)> = agg.pre_phases.into_iter().collect();
        pre.sort_by(|a, b| b.1.pre_wall_ns.cmp(&a.1.pre_wall_ns));
        let pre_text: Vec<String> = pre
            .iter()
            .take(8)
            .map(|&(id, p)| {
                let c = p.calls.max(1) as f64;
                format!(
                    "{} +{:.2}..+{:.2} ({:.2}ms, {:.1}/f)",
                    phase_name(id),
                    to_ms(p.start_offset_ns_sum) / c,
                    to_ms(p.end_offset_ns_sum) / c,
                    to_ms(p.pre_wall_ns) / pf,
                    p.calls as f64 / pf
                )
            })
            .collect();
        let threads: Vec<String> = agg.p1_threads.iter().map(|(tid, n)| format!("tid {tid:#x}:{n}")).collect();
        format!(
            "phase 1 (lighting): start +{:.2} ms (max {:.2} ms), dur {:.2} ms (max {:.2} ms), end +{:.2} ms, \
             last in {}/{} frames (tail +{:.2} ms), boosted {boosted}/{}, [{}]; pre-lighting: covered {:.2} ms, \
             gap {:.2} ms, top predecessors: {}",
            to_ms(agg.p1_start_ns_sum) / pf,
            to_ms(agg.p1_start_max_ns),
            to_ms(agg.p1_dur_ns_sum) / pf,
            to_ms(agg.p1_dur_max_ns),
            to_ms(agg.p1_end_ns_sum) / pf,
            agg.p1_last_frames,
            agg.p1_frames,
            tail_ms,
            agg.p1_frames,
            threads.join(", "),
            to_ms(agg.pre_covered_ns_sum) / pf,
            to_ms(agg.pre_gap_ns_sum) / pf,
            if pre_text.is_empty() { "none".to_owned() } else { pre_text.join("; ") },
        )
    } else {
        "phase 1 (lighting): not invoked in this window".to_owned()
    };

    tracing::info!(
        "phase audit (VICTORY_PHASE_AUDIT) over {} frames: run_phases avg {:.2} ms (max {:.2} ms, {:.2} calls/f), \
         token->run_phases avg {:.2} ms; {p1_text}",
        agg.frames,
        avg_ms(agg.run_phases_wall_ns),
        to_ms(agg.run_phases_max_ns),
        agg.run_phases_calls as f64 / frames,
        token_to_run_ms,
    );

    let mut rows: Vec<(u32, PhaseAgg)> = agg.phases.into_iter().collect();
    rows.sort_by(|a, b| b.1.wall_ns.cmp(&a.1.wall_ns));
    let mut lines = Vec::new();
    for (rank, &(id, p)) in rows.iter().enumerate() {
        if rank >= 20 && id != LIGHTING_PHASE_ID {
            continue;
        }
        let wall = avg_ms(p.wall_ns);
        if wall < 0.01 && id != LIGHTING_PHASE_ID {
            continue;
        }
        let c = p.calls.max(1) as f64;
        let raw_t = p.ticks[Bucket::TableFills as usize] as f64 * tick_to_ms / frames;
        let raw_r = p.ticks[Bucket::RootArgs as usize] as f64 * tick_to_ms / frames;
        let raw_d = p.ticks[Bucket::D3D12Calls as usize] as f64 * tick_to_ms / frames;
        // Clamp against measured wall time in case TSC frequency differs slightly across small spans.
        let sum_sub = raw_t + raw_r + raw_d;
        let scale = if sum_sub > wall && sum_sub > 0.0 { wall / sum_sub } else { 1.0 };
        let t = raw_t * scale;
        let r = raw_r * scale;
        let d = raw_d * scale;
        let o = (wall - t - r - d).max(0.0);
        let pct = |x: f64| if wall > 0.0 { x * 100.0 / wall } else { 0.0 };
        lines.push(format!(
            "  {}: {:.1}/f ({} frames), start +{:.2}, end +{:.2}, wall {:.2} ms (max {:.2}) = tables {:.2} ({:.0}%) + \
             roots {:.2} ({:.0}%) + d3d12 {:.2} ({:.0}%) + other {:.2} ({:.0}%)",
            phase_name(id),
            p.calls as f64 / frames,
            p.frames_seen,
            to_ms(p.start_offset_ns_sum) / c,
            to_ms(p.end_offset_ns_sum) / c,
            wall,
            to_ms(p.max_wall_ns),
            t,
            pct(t),
            r,
            pct(r),
            d,
            pct(d),
            o,
            pct(o),
        ));
    }
    if !lines.is_empty() {
        tracing::info!(
            "phase breakdown (VICTORY_PHASE_AUDIT) per frame over {} frames (wall = tables + roots + d3d12 + other):\n{}",
            agg.frames,
            lines.join("\n")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_flag_only_enables_for_explicit_truthy_values() {
        assert!(!parse_audit_flag(None));
        assert!(!parse_audit_flag(Some(OsStr::new(""))));
        assert!(!parse_audit_flag(Some(OsStr::new("0"))));
        assert!(!parse_audit_flag(Some(OsStr::new("off"))));
        for v in ["1", " 1 ", "on", "ON", "true", "yes"] {
            assert!(parse_audit_flag(Some(OsStr::new(v))), "{v:?} should enable");
        }
    }

    #[test]
    fn phase1_priority_flag_defaults_highest_and_respects_disable_and_clamping() {
        assert_eq!(parse_priority_flag(None), Some(2));
        assert_eq!(parse_priority_flag(Some(OsStr::new(""))), Some(2));
        assert_eq!(parse_priority_flag(Some(OsStr::new("highest"))), Some(2));
        assert_eq!(parse_priority_flag(Some(OsStr::new("on"))), Some(2));
        assert_eq!(parse_priority_flag(Some(OsStr::new("above"))), Some(1));
        assert_eq!(parse_priority_flag(Some(OsStr::new("1"))), Some(1));
        assert_eq!(parse_priority_flag(Some(OsStr::new("2"))), Some(2));
        assert_eq!(parse_priority_flag(Some(OsStr::new("99"))), Some(2));
        assert_eq!(parse_priority_flag(Some(OsStr::new("-99"))), Some(-2));
        assert_eq!(parse_priority_flag(Some(OsStr::new("0"))), None);
        assert_eq!(parse_priority_flag(Some(OsStr::new("off"))), None);
        assert_eq!(parse_priority_flag(Some(OsStr::new(" false "))), None);
    }

    #[test]
    fn merged_coverage_handles_overlaps_and_gaps_accurately() {
        // Window [1000..6000] (5000 ns) with overlapping [800..3000], [2000..4000] and disjoint [4500..7000].
        let mut intervals = [(800, 3000), (2000, 4000), (4500, 7000)];
        let covered = merged_coverage_ns(&mut intervals, 1000, 6000);
        // [1000..4000] = 3000, gap [4000..4500] = 500, [4500..6000] = 1500 -> covered = 4500.
        assert_eq!(covered, 4500);
        assert_eq!(merged_coverage_ns(&mut [], 1000, 6000), 0);
        assert_eq!(merged_coverage_ns(&mut [(500, 900)], 1000, 6000), 0);
    }

    #[test]
    fn nested_bucket_scopes_partition_without_double_counting() {
        LOCAL.with(|l| {
            let before: [u64; MAX_BUCKETS] = std::array::from_fn(|i| l.ticks[i].get());
            // Outside phase: enter_bucket is only used while in_phase > 0 in production,
            // so test enter_bucket directly with deterministic pauses/work.
            let g_root = enter_bucket(l, Bucket::RootArgs);
            let mut acc = 0u64;
            for i in 0..2_000u64 {
                acc = acc.wrapping_add(i);
            }
            {
                let g_tbl = enter_bucket(l, Bucket::TableFills);
                for i in 0..2_000u64 {
                    acc = acc.wrapping_mul(3).wrapping_add(i);
                }
                {
                    let g_d3d = enter_bucket(l, Bucket::D3D12Calls);
                    for i in 0..2_000u64 {
                        acc = acc.wrapping_add(i ^ 0x55);
                    }
                    drop(g_d3d);
                }
                drop(g_tbl);
            }
            drop(g_root);
            std::hint::black_box(acc);
            let deltas: [u64; MAX_BUCKETS] = std::array::from_fn(|i| l.ticks[i].get().saturating_sub(before[i]));
            assert!(l.active.get().is_none());
            // On x86_64 Windows, TSC is strictly non-zero across 2k iterations.
            if cfg!(target_arch = "x86_64") {
                assert!(deltas.iter().sum::<u64>() > 0);
            }
        });
    }

    #[test]
    fn window_agg_identifies_pre_lighting_coverage_and_tail() {
        let mut agg = WindowAgg::default();
        let frame = FrameRecord {
            token_ns: 1_000_000,
            run_enter_ns: 1_200_000,
            run_exit_ns: 16_400_000,
            run_wall_ns: 15_200_000,
            run_calls: 1,
            events: vec![
                PhaseEvent {
                    frame_seq: 10,
                    id: 35,
                    thread_tag: 0xAA,
                    start_ns: 1_200_000,
                    end_ns: 5_200_000,
                    wall_ns: 4_000_000,
                    ticks: [100, 200, 300],
                },
                PhaseEvent {
                    frame_seq: 10,
                    id: 22,
                    thread_tag: 0xBB,
                    start_ns: 3_000_000,
                    end_ns: 8_000_000,
                    wall_ns: 5_000_000,
                    ticks: [50, 50, 50],
                },
                PhaseEvent {
                    frame_seq: 10,
                    id: LIGHTING_PHASE_ID,
                    thread_tag: 0xCC,
                    start_ns: 6_500_000,
                    end_ns: 16_400_000,
                    wall_ns: 9_900_000,
                    ticks: [500, 300, 200],
                },
            ],
        };
        agg.ingest(&frame);
        assert_eq!(agg.frames, 1);
        assert_eq!(agg.token_to_run_ns_sum, 200_000);
        assert_eq!(agg.p1_frames, 1);
        assert_eq!(agg.p1_start_ns_sum, 5_300_000);
        assert_eq!(agg.p1_dur_ns_sum, 9_900_000);
        assert_eq!(agg.p1_last_frames, 1);
        assert_eq!(agg.p1_tail_ns_sum, 8_400_000);
        assert_eq!(agg.pre_covered_ns_sum, 5_300_000);
        assert_eq!(agg.pre_gap_ns_sum, 0);
        assert_eq!(agg.pre_phases.get(&35).unwrap().pre_wall_ns, 4_000_000);
        assert_eq!(agg.pre_phases.get(&22).unwrap().pre_wall_ns, 3_500_000);
    }

    #[cfg(windows)]
    #[test]
    fn boost_phase1_elevates_and_restores_thread_priority() {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
        };
        // Save and reset current thread to NORMAL so the boost test is deterministic.
        // SAFETY: pseudo-handle of the current test thread.
        let prev_test = unsafe { GetThreadPriority(GetCurrentThread()) };
        // SAFETY: pseudo-handle of the current test thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) };
        {
            let guard = boost_phase1().expect("boost_phase1 should elevate NORMAL thread to HIGHEST");
            // SAFETY: pseudo-handle of the current test thread.
            assert_eq!(unsafe { GetThreadPriority(GetCurrentThread()) }, THREAD_PRIORITY_HIGHEST);
            drop(guard);
        }
        // SAFETY: pseudo-handle of the current test thread.
        assert_eq!(unsafe { GetThreadPriority(GetCurrentThread()) }, THREAD_PRIORITY_NORMAL);
        // SAFETY: restore original test runner priority.
        unsafe { SetThreadPriority(GetCurrentThread(), prev_test) };
    }
}
