//! Adaptive mip-streaming frame-time pacing, pressure-aware mip holding, and
//! aim-ahead detail prefetching for retail `1.0.2.1`.
//!
//! Three independent subsystems layer onto the replaced mip-streaming hooks in
//! `crate::mips`, each default-ON and individually toggleable via environment
//! switches (fail-closed if any target byte anchor differs):
//!
//! 1. **Frame-time pacer (`VICTORY_MIP_PACE`, default ON unless `"0"`)**:
//!    observes the render thread's active recording spans (`gfxFrameTrace_Mark`
//!    at `+0xA1_C290`) to estimate per-frame idle headroom, learns the rolling
//!    nanosecond cost per mip change across `residency_update`,
//!    `release_levels`, and `swap_in`, caps entries appended into each mip job
//!    (`+0x4F9_A598` -> `tex_mip_job_add_entry_q`) to fit the frame's room,
//!    and defers the next pending job in `g_tex_mip_jobs_pending` to the next
//!    tick when the current tick's budget is exhausted. During loading screens
//!    or stalls (`>= 100 ms`), pacing yields completely so loads stay full
//!    speed.
//! 2. **Pressure-aware mip holder (`VICTORY_MIP_HOLD`, default ON unless `"0"`)**:
//!    intercepts the texture-group tier query (`+0x4DA_B6BD`) and retains the
//!    currently applied detail tier when the title asks to downgrade a group
//!    under low memory pressure. Tracks pool usage surges across a sliding 2 s
//!    window (20 samples x 100 ms, 60 s half-life) combined with host card
//!    pressure (`victory_hle::cardmem::pressure_level`), gradually evicting the
//!    oldest least-returning held groups as pressure rises and releasing all
//!    held groups immediately at full pressure.
//! 3. **Aim-ahead detail prefetcher (`VICTORY_MIP_AHEAD`, default ON unless `"0"`)**:
//!    runs after the viewer settle call (`+0x509_91A9`), learning the player's
//!    typical aim zoom factor and gently pre-raising the viewer's reach/detail
//!    scales while stationary on foot, under zero memory pressure, and with
//!    calm in-flight mip reads (`< 16 MiB`). Suppresses prefetching at driving
//!    speeds (`>= 18 m/s`), under memory pressure, or across camera cuts and
//!    fast travel.
//!
//! Note on imposter level offsets: retail imposter mip-bias compensation relies
//! on shader-side sampler patching and a dedicated world mip-bias feed that
//! `victory-gpu` handles via `mip_bias.rs` instead, so no imposter hook is
//! placed here.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::patch_util::{env_enabled_by_default, is_retail_1021};

// Retail 1.0.2.1 call sites (all 5-7 B anchors, verified before patching).

/// Direct call to `tex_mip_job_add_entry_q` (`+0xF_CFB0`) inside `tex_mip_job_fill_from_requests_q`.
const APPEND_CHANGE_RVA: usize = 0x4F9_A598;
const APPEND_CHANGE_BYTES: [u8; 5] = [0xE8, 0x13, 0x2A, 0x16, 0xFB];
const APPEND_CHANGE_TARGET: usize = call_target(APPEND_CHANGE_RVA, &APPEND_CHANGE_BYTES);

/// `gfxFrameTrace_Mark(frame, phase, value)`: `push rsi; push rdi; push rbx; sub rsp, 0x30`.
const FRAME_TRACE_MARK_RVA: usize = 0xA1_C290;
const FRAME_TRACE_MARK_ENTRY: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x30];

/// Direct call to texture-group wanted tier helper (`+0x4DA_B720`).
const GROUP_TIER_RVA: usize = 0x4DA_B6BD;
const GROUP_TIER_BYTES: [u8; 5] = [0xE8, 0x5E, 0x00, 0x00, 0x00];
const GROUP_TIER_TARGET: usize = call_target(GROUP_TIER_RVA, &GROUP_TIER_BYTES);

/// Direct call to viewer settle helper (`+0x509_92F0`).
const LOOK_RVA: usize = 0x509_91A9;
const LOOK_BYTES: [u8; 5] = [0xE8, 0x42, 0x01, 0x00, 0x00];
const LOOK_TARGET: usize = call_target(LOOK_RVA, &LOOK_BYTES);

// Retail 1.0.2.1 globals.

/// Current mip-streaming tick counter (`u32`).
const TICK_RVA: usize = 0xA94_37AC;
/// Pointer to texture-group pool header (`+0` first element, `+8` u32 stride, `+0xC` u32 count).
const GROUPS_RVA: usize = 0x98C_C208;
/// `g_mem_stream_pool_used` (`u64`) and `g_mem_stream_pool_budget` (`u64`).
const POOL_USED_RVA: usize = 0x98D_26D8;
const POOL_BUDGET_RVA: usize = 0x9C3_E060;
/// Pointer to active streaming viewer (`+0xBE0` pos `[f32; 3]`, `+0xC28` zoom, `+0xC2C` reach, `+0xC30` detail).
const VIEWER_RVA: usize = 0x99F_ECD8;
/// Projected scale factors (`f32`) converting between viewer zoom, reach, and detail.
const ZOOM_PER_REACH_RVA: usize = 0x712_8834;
const DETAIL_PER_ZOOM_RVA: usize = 0x712_8840;

/// Computes the target RVA of a 5-byte x86-64 `call rel32` instruction.
const fn call_target(rva: usize, bytes: &[u8; 5]) -> usize {
    let disp = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    rva.wrapping_add(5).wrapping_add_signed(disp as isize)
}

/// Unaligned read of `T` from title memory.
///
/// # Safety
/// `addr` must point to readable memory for `size_of::<T>()` bytes.
unsafe fn read_unaligned<T: Copy>(addr: usize) -> T {
    // SAFETY: guaranteed by caller.
    unsafe { (addr as *const T).read_unaligned() }
}

/// Unaligned write of `T` to title memory.
///
/// # Safety
/// `addr` must point to writable memory for `size_of::<T>()` bytes.
unsafe fn write_unaligned<T>(addr: usize, value: T) {
    // SAFETY: guaranteed by caller.
    unsafe { (addr as *mut T).write_unaligned(value) }
}

/// Reads the title's current mip-streaming tick counter (`u32`).
fn read_tick(base: usize) -> u32 {
    // SAFETY: `base + TICK_RVA` is the verified retail 1.0.2.1 tick global.
    unsafe { read_unaligned(base + TICK_RVA) }
}

/// Reads `(pool_used, pool_budget)` in bytes from the title's stream-pool globals.
fn read_pool(base: usize) -> (u64, u64) {
    // SAFETY: verified retail 1.0.2.1 `g_mem_stream_pool_used` and `g_mem_stream_pool_budget`.
    unsafe { (read_unaligned(base + POOL_USED_RVA), read_unaligned(base + POOL_BUDGET_RVA)) }
}

/// Maps `victory_hle::cardmem::pressure_level()` (`0..=4`) into a `[0.0, 1.0]` crowding factor.
fn card_crowding() -> f32 {
    (victory_hle::cardmem::pressure_level().min(4) as f32) * 0.25
}

/// Monotonic non-zero nanosecond timestamp (reserving `0` as the unset sentinel).
fn monotonic_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let elapsed = EPOCH.get_or_init(Instant::now).elapsed().as_nanos();
    u64::try_from(elapsed).unwrap_or(u64::MAX).max(1)
}

static BASE: AtomicUsize = AtomicUsize::new(0);
static FRAME_TRACE_ORIG: AtomicUsize = AtomicUsize::new(0);
static PACE_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOLD_ACTIVE: AtomicBool = AtomicBool::new(false);
static AHEAD_ACTIVE: AtomicBool = AtomicBool::new(false);

static PACED_DEFERRED: AtomicU64 = AtomicU64::new(0);
static JOBS_DEFERRED: AtomicU64 = AtomicU64::new(0);
static HOLD_KEPT: AtomicU64 = AtomicU64::new(0);
/// Monotonic nanosecond deadline until which fast-travel loads run unthrottled.
static TRAVELLING_UNTIL_NS: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// 1. Render-thread headroom window + adaptive mip-change pacer
// ---------------------------------------------------------------------------

const STALLED_NS: u64 = 100_000_000;
const SPARE_NS: u64 = 1_000_000;

#[repr(align(64))]
struct AlignedAtomic<T>(T);

/// Tracks render-thread recording intervals to estimate per-frame idle headroom.
struct RenderWindow {
    drawing_since: AtomicU64,
    drew_until: AtomicU64,
    rested_ns: AtomicU64,
    frame_ns: AtomicU64,
    // Render-thread private; isolated from fields polled by `room_at`.
    drew_from: AlignedAtomic<AtomicU64>,
}

impl RenderWindow {
    const fn new() -> Self {
        Self {
            drawing_since: AtomicU64::new(0),
            drew_until: AtomicU64::new(0),
            rested_ns: AtomicU64::new(0),
            frame_ns: AtomicU64::new(0),
            drew_from: AlignedAtomic(AtomicU64::new(0)),
        }
    }

    /// Marks the beginning of a render-thread recording span at monotonic timestamp `now`.
    fn drawing_began(&self, now: u64) {
        let now = now.max(1);
        let prev_until = self.drew_until.load(Ordering::Relaxed);
        if prev_until != 0 {
            self.rested_ns
                .store(now.saturating_sub(prev_until), Ordering::Relaxed);
        }
        let prev_from = self.drew_from.0.load(Ordering::Relaxed);
        self.drew_from.0.store(now, Ordering::Relaxed);
        if prev_from != 0 {
            let took = now.saturating_sub(prev_from);
            if took > 0 && took < STALLED_NS {
                let usual = self.frame_ns.load(Ordering::Relaxed);
                let next = if usual == 0 {
                    took
                } else {
                    usual.saturating_mul(7).saturating_add(took) / 8
                };
                self.frame_ns.store(next, Ordering::Relaxed);
            }
        }
        self.drawing_since.store(now, Ordering::Release);
    }

    /// Marks the end of a render-thread recording span at monotonic timestamp `now`.
    fn drawing_ended(&self, now: u64) {
        let now = now.max(1);
        self.drew_until.store(now, Ordering::Relaxed);
        self.drawing_since.store(0, Ordering::Release);
    }

    /// Returns the mip-streaming budget available for the current frame, or `None` when
    /// the renderer is idle, uninitialised, or stalled (e.g. loading screens).
    fn room_at(&self, now: u64, spent: Duration) -> Option<Duration> {
        let since = self.drawing_since.load(Ordering::Acquire);
        let last = if since != 0 {
            since
        } else {
            self.drew_until.load(Ordering::Acquire)
        };
        let rested = self.rested_ns.load(Ordering::Relaxed);
        let frame = self.frame_ns.load(Ordering::Relaxed);
        if last == 0
            || frame == 0
            || rested >= STALLED_NS
            || now.saturating_sub(last) >= STALLED_NS
        {
            return None;
        }
        let spent_ns = u64::try_from(spent.as_nanos()).unwrap_or(u64::MAX);
        let idle = spent_ns.saturating_add(rested).saturating_sub(SPARE_NS);
        Some(Duration::from_nanos(idle.clamp(frame / 8, frame / 4)))
    }
}

/// Return code of `tex_mip_job_add_entry_q` indicating the job ring is full (does not set `starved`).
const LIST_FULL: u32 = 2;
const CHANGES_OFFSET: usize = 0x70;
const NOT_BEFORE_OFFSET: usize = 0x88;

const FEWEST_CHANGES: u64 = 32;
const FIRST_COST_NS: u64 = 5_000;
const LEAST_COST_NS: u64 = 500;
const COST_WINDOW: u64 = 4096;
/// Scales time measured inside our Rust hooks by 3/2 to account for surrounding title pass cost.
const PASS_TO_OURS: (u64, u64) = (3, 2);

const CHANGES_BITS: u32 = 16;
const CHANGES_MASK: u64 = (1 << CHANGES_BITS) - 1;
const MAX_COST_NS: u64 = (1 << (64 - CHANGES_BITS)) - 1;

/// Adaptive per-frame mip-change nanosecond pacer.
struct Pace {
    // Hot read-mostly fields read on every mip entry append (`full` / `fits`).
    quota: AlignedAtomic<AtomicU32>,
    room: AtomicU64,
    // Write-heavy accounting fields isolated on separate cache lines.
    tick: AlignedAtomic<AtomicU32>,
    in_tick: AtomicU64,
    // Packed EWMA: high 48 bits = cost_ns, low 16 bits = changes.
    ewma: AlignedAtomic<AtomicU64>,
}

impl Pace {
    const fn new() -> Self {
        Self {
            quota: AlignedAtomic(AtomicU32::new(u32::MAX)),
            room: AtomicU64::new(u64::MAX),
            tick: AlignedAtomic(AtomicU32::new(0)),
            in_tick: AtomicU64::new(0),
            ewma: AlignedAtomic(AtomicU64::new(0)),
        }
    }

    /// Records CPU time `took` spent handling `changes` mip entries during `tick`.
    fn spent(&self, tick: u32, took: Duration, changes: u32) {
        let took_ns = u64::try_from(took.as_nanos())
            .unwrap_or(u64::MAX)
            .saturating_mul(PASS_TO_OURS.0)
            / PASS_TO_OURS.1;
        if self.tick.0.load(Ordering::Relaxed) != tick
            && self.tick.0.swap(tick, Ordering::Relaxed) != tick
        {
            self.in_tick.store(0, Ordering::Relaxed);
        }
        self.in_tick.fetch_add(took_ns, Ordering::Relaxed);
        let delta_changes = u64::from(changes);
        let _ = self.ewma.0.fetch_update(Ordering::AcqRel, Ordering::Relaxed, |packed| {
            let mut next_cost = (packed >> CHANGES_BITS).saturating_add(took_ns);
            let mut next_changes = (packed & CHANGES_MASK).saturating_add(delta_changes);
            while next_changes > COST_WINDOW {
                next_cost /= 2;
                next_changes /= 2;
            }
            Some((next_cost.min(MAX_COST_NS) << CHANGES_BITS) | next_changes.min(CHANGES_MASK))
        });
    }

    /// Current estimated nanoseconds per mip change.
    fn each(&self) -> u64 {
        let packed = self.ewma.0.load(Ordering::Relaxed);
        match packed & CHANGES_MASK {
            0 => FIRST_COST_NS,
            changes => ((packed >> CHANGES_BITS) / changes).max(LEAST_COST_NS),
        }
    }

    /// Computes this job's change quota from the frame headroom callback `room`.
    fn open(&self, tick: u32, room: impl FnOnce(Duration) -> Option<Duration>) {
        let recent = tick.wrapping_sub(self.tick.0.load(Ordering::Relaxed)) <= 1;
        let last = if recent {
            self.in_tick.load(Ordering::Relaxed)
        } else {
            0
        };
        let (room_ns, quota) = match room(Duration::from_nanos(last)) {
            Some(r) => {
                let r_ns = u64::try_from(r.as_nanos()).unwrap_or(u64::MAX);
                let q = (r_ns / self.each())
                    .clamp(FEWEST_CHANGES, u64::from(u32::MAX)) as u32;
                (r_ns, q)
            }
            None => (u64::MAX, u32::MAX),
        };
        self.room.store(room_ns, Ordering::Relaxed);
        self.quota.0.store(quota, Ordering::Relaxed);
    }

    /// Returns `true` when `changes` has reached this job's paced entry quota.
    fn full(&self, changes: u32) -> bool {
        changes >= self.quota.0.load(Ordering::Relaxed)
    }

    /// Returns `true` if `changes` additional entries still fit in the current tick's room.
    fn fits(&self, changes: u32) -> bool {
        let more = u64::from(changes).saturating_mul(self.each());
        self.in_tick.load(Ordering::Relaxed).saturating_add(more)
            <= self.room.load(Ordering::Relaxed)
    }
}

static RENDER_WINDOW: RenderWindow = RenderWindow::new();
static PACE: Pace = Pace::new();

/// Queries current frame headroom, yielding `None` during loading screens, stalls, or fast travel.
fn render_room_now(spent: Duration) -> Option<Duration> {
    let now = monotonic_ns();
    if now < TRAVELLING_UNTIL_NS.load(Ordering::Relaxed) {
        return None;
    }
    RENDER_WINDOW.room_at(now, spent)
}

/// Reads the entry count (`+0x70`) of a title mip job.
///
/// # Safety
/// `job` must point to a readable title mip job struct.
pub(super) unsafe fn job_changes(job: usize) -> u32 {
    // SAFETY: guaranteed by caller.
    unsafe { read_unaligned(job + CHANGES_OFFSET) }
}

/// Whether `VICTORY_MIP_PACE` is installed and active.
#[inline]
pub(super) fn pace_active() -> bool {
    PACE_ACTIVE.load(Ordering::Relaxed)
}

/// Defers the head pending mip job by one tick when its estimated cost does not fit in
/// the current tick's remaining headroom. Returns `true` when deferred.
///
/// # Safety
/// `pending_head_addr` must point to a readable `usize` job pointer; if non-null, that job
/// must be readable at `+0x70` (`u32`) and readable/writable at `+0x88` (`u32`).
unsafe fn hold_next_at(pending_head_addr: usize, tick: u32, pace: &Pace) -> bool {
    // SAFETY: guaranteed by caller.
    let next = unsafe { read_unaligned::<usize>(pending_head_addr) };
    if next == 0 {
        return false;
    }
    // SAFETY: guaranteed by caller.
    let not_before = unsafe { read_unaligned::<u32>(next + NOT_BEFORE_OFFSET) };
    // SAFETY: guaranteed by caller.
    let next_changes = unsafe { job_changes(next) };
    if not_before <= tick && !pace.fits(next_changes) {
        // SAFETY: guaranteed by caller.
        unsafe { write_unaligned::<u32>(next + NOT_BEFORE_OFFSET, tick.wrapping_add(1)) };
        let count = JOBS_DEFERRED.fetch_add(1, Ordering::Relaxed) + 1;
        if count == 1 || (count >= 256 && count.is_power_of_two()) {
            tracing::debug!(
                jobs_deferred = count,
                entries_deferred = PACED_DEFERRED.load(Ordering::Relaxed),
                cost_per_change_ns = pace.each(),
                "mips_pace: deferred pending mip job to next frame"
            );
        }
        return true;
    }
    false
}

/// Records `residency_update` duration/changes and defers the next pending job if over budget.
pub(super) fn on_residency_update(
    base: usize,
    jobs_pending_rva: usize,
    took: Duration,
    changes: u32,
) {
    if !PACE_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let tick = read_tick(base);
    PACE.spent(tick, took, changes);
    // Keep loading screens, stalls, and fast-travel loads unthrottled.
    if render_room_now(Duration::ZERO).is_none() {
        return;
    }
    // SAFETY: `base + jobs_pending_rva` is `g_tex_mip_jobs_pending`, accessed under `g_tex_mip_lock`.
    unsafe {
        hold_next_at(base + jobs_pending_rva, tick, &PACE);
    }
}

/// Records CPU duration spent in `release_levels` or `swap_in` (0 new changes).
pub(super) fn on_work_spent(base: usize, took: Duration) {
    if !PACE_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    PACE.spent(read_tick(base), took, 0);
}

extern "system" fn frame_trace_mark(frame: u64, phase: u64, value: u64, extra: u64) -> u64 {
    const RECORDING_START: u32 = 3;
    const RECORDING_END: u32 = 4;
    if PACE_ACTIVE.load(Ordering::Relaxed) {
        match phase as u32 {
            RECORDING_START => RENDER_WINDOW.drawing_began(monotonic_ns()),
            RECORDING_END => RENDER_WINDOW.drawing_ended(monotonic_ns()),
            _ => {}
        }
    }
    // SAFETY: `install` populated `FRAME_TRACE_ORIG` before placing this detour; forwarding full
    // 64-bit Win64 register widths preserves any upper bits / 4th arg / return value.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(FRAME_TRACE_ORIG.load(Ordering::Acquire)) };
    original(frame, phase, value, extra)
}

extern "system" fn append_change(job: u64, texinfo: u64, wanted: u64, group: u64) -> u64 {
    let base = BASE.load(Ordering::Acquire);
    if PACE_ACTIVE.load(Ordering::Acquire) && job != 0 {
        // SAFETY: `job` is the title's mip job struct (`+0x70` = entry count), under `g_tex_mip_lock`.
        let changes = unsafe { job_changes(job as usize) };
        if changes == 0 {
            let tick = read_tick(base);
            PACE.open(tick, render_room_now);
        }
        if PACE.full(changes) {
            PACED_DEFERRED.fetch_add(1, Ordering::Relaxed);
            return u64::from(LIST_FULL);
        }
    }
    // SAFETY: verified call target `tex_mip_job_add_entry_q` (`+0xF_CFB0`) with full Win64 register widths.
    let append: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(base + APPEND_CHANGE_TARGET) };
    append(job, texinfo, wanted, group)
}

// ---------------------------------------------------------------------------
// 2. Pressure-aware mip holder (sliding 2 s surge window + age/return hysteresis)
// ---------------------------------------------------------------------------

const APPLIED_TIER: usize = 0xD;
const GROUP_STRIDE: usize = 8;
const GROUP_COUNT: usize = 0xC;
const NO_USERS: u8 = 4;

const SAMPLE_EVERY: Duration = Duration::from_millis(100);
const GIVE_BACK: usize = 20;
const SURGE_HALVES: f64 = 60.0;
const FLOOR: u64 = 16;
const FEWEST: u32 = 8;

/// Sliding 2-second peak-surge detector over stream-pool memory usage.
#[derive(Default)]
struct Surge {
    used: VecDeque<u64>,
    most: f64,
    sampled: Option<Instant>,
}

impl Surge {
    fn note(&mut self, now: Instant, used: u64) {
        let since = self.sampled.map(|at| now.saturating_duration_since(at));
        if since.is_some_and(|d| d < SAMPLE_EVERY) {
            return;
        }
        self.sampled = Some(now);
        if self.used.len() == GIVE_BACK {
            self.used.pop_front();
        }
        self.used.push_back(used);
        let low = self.used.iter().copied().min().unwrap_or(used);
        let fade = since.map_or(1.0, |d| 0.5f64.powf(d.as_secs_f64() / SURGE_HALVES));
        self.most = (self.most * fade).max(used.saturating_sub(low) as f64);
    }

    fn need(&self, budget: u64) -> u64 {
        (budget / FLOOR).saturating_add(self.most as u64)
    }
}

#[derive(Clone, Copy, Default)]
struct Group {
    since: u32,
    seen: u32,
    returns: u8,
}

/// Pressure-aware mip-group holder with sliding surge anticipation and eviction hysteresis.
#[derive(Default)]
struct Hold {
    groups: Vec<Group>,
    surge: Surge,
    tick: Option<u32>,
    walk: u32,
    held: u32,
    held_before: u32,
    oldest: u32,
    oldest_before: u32,
    pressure: f32,
    quota: u32,
}

impl Hold {
    /// Advances one walk, refreshes memory pressure, and computes the per-walk eviction quota.
    fn step(&mut self, now: Instant, used: u64, budget: u64, card: f32) {
        self.walk = self.walk.wrapping_add(1).max(1);
        self.held_before = std::mem::take(&mut self.held);
        self.oldest_before = std::mem::take(&mut self.oldest);
        self.measure(now, used, budget, card);
        self.quota = if self.pressure <= 0.0 {
            0
        } else {
            FEWEST.saturating_add((self.held_before as f32 * self.pressure / 32.0) as u32)
        };
    }

    /// Updates the surge window and returns combined pool + card pressure in `[0.0, 1.0]`.
    fn measure(&mut self, now: Instant, used: u64, budget: u64, card: f32) -> f32 {
        self.surge.note(now, used);
        let need = self.surge.need(budget).clamp(1, (budget / 2).max(1));
        let free = budget.saturating_sub(used);
        let pool = need.saturating_mul(2).saturating_sub(free) as f32 / need as f32;
        let card = if card.is_finite() { card } else { 1.0 };
        self.pressure = pool.max(card).clamp(0.0, 1.0);
        self.pressure
    }

    /// Decides whether group `at` should retain its currently applied tier on this walk.
    fn keeps(&mut self, at: usize) -> bool {
        let Some(group) = self.groups.get_mut(at) else {
            return false;
        };
        if self.pressure >= 1.0 {
            *group = Group::default();
            return false;
        }
        let last = group.seen;
        group.seen = self.walk;
        if last == 0 || self.walk.wrapping_sub(last) > 1 {
            group.since = self.walk;
            group.returns = if last == 0 {
                0
            } else {
                group.returns.saturating_add(1)
            };
        }
        let age = self.walk.wrapping_sub(group.since) / (1 + u32::from(group.returns));
        self.oldest = self.oldest.max(age);
        let let_go_from = self.oldest_before as f32 * (1.0 - self.pressure);
        if self.quota > 0 && age as f32 >= let_go_from {
            self.quota -= 1;
            *group = Group::default();
            return false;
        }
        self.held += 1;
        true
    }
}

static HOLD: LazyLock<Mutex<Hold>> = LazyLock::new(|| Mutex::new(Hold::default()));

fn current_pressure(base: usize, now: Instant) -> f32 {
    let (used, budget) = read_pool(base);
    HOLD.lock()
        .unwrap_or_else(|e| e.into_inner())
        .measure(now, used, budget, card_crowding())
}

fn held(base: usize, group: usize) -> bool {
    // SAFETY: `base + GROUPS_RVA` is the retail 1.0.2.1 texture-group pool pointer.
    let (first, stride, count) = unsafe {
        let pool = read_unaligned::<usize>(base + GROUPS_RVA);
        if pool == 0 {
            return false;
        }
        (
            read_unaligned::<usize>(pool),
            read_unaligned::<u32>(pool + GROUP_STRIDE) as usize,
            read_unaligned::<u32>(pool + GROUP_COUNT) as usize,
        )
    };
    if first == 0 || stride == 0 || count == 0 {
        return false;
    }
    let Some(offset) = group.checked_sub(first) else {
        return false;
    };
    let index = offset / stride;
    if index >= count {
        return false;
    }
    let mut hold = HOLD.lock().unwrap_or_else(|e| e.into_inner());
    let tick = read_tick(base);
    if hold.tick != Some(tick) {
        hold.tick = Some(tick);
        if hold.groups.len() != count {
            hold.groups.clear();
            hold.groups.resize(count, Group::default());
        }
        let (used, budget) = read_pool(base);
        hold.step(Instant::now(), used, budget, card_crowding());
    }
    hold.keeps(index)
}

extern "system" fn group_tier(group: u64) -> u8 {
    let base = BASE.load(Ordering::Acquire);
    // SAFETY: verified call target at `+0x4DA_B720` with identical Win64 ABI.
    let wanted_fn: extern "system" fn(u64) -> u8 =
        unsafe { std::mem::transmute(base + GROUP_TIER_TARGET) };
    let wanted = wanted_fn(group);
    if !HOLD_ACTIVE.load(Ordering::Acquire) || group == 0 {
        return wanted;
    }
    // SAFETY: `group` is the title's live texture-group record (`+0xD` bits 4..7 = applied tier).
    let applied = (unsafe { read_unaligned::<u8>(group as usize + APPLIED_TIER) } >> 4) & 7;
    if wanted >= applied || wanted == NO_USERS || applied >= NO_USERS {
        return wanted;
    }
    if held(base, group as usize) {
        let kept = HOLD_KEPT.fetch_add(1, Ordering::Relaxed) + 1;
        if kept == 1 || (kept >= 4096 && kept.is_power_of_two()) {
            tracing::debug!(kept, "mips_hold: retained texture group detail tier");
        }
        applied
    } else {
        wanted
    }
}

// ---------------------------------------------------------------------------
// 3. In-flight mip read byte tracker + aim-ahead detail prefetcher
// ---------------------------------------------------------------------------

const STALE_READ_AGE: Duration = Duration::from_secs(5);

const IN_FLIGHT_PRUNE_AT: usize = 1024;
const IN_FLIGHT_CAP: usize = 4096;

#[derive(Default)]
struct InFlightReads {
    by_handle: HashMap<u64, (u64, Instant)>,
    total: u64,
}

impl InFlightReads {
    fn issued(&mut self, handle: u64, bytes: u64, now: Instant) {
        if bytes == 0 {
            return;
        }
        if self.by_handle.len() >= IN_FLIGHT_PRUNE_AT {
            let _ = self.bytes_at(now);
            if self.by_handle.len() >= IN_FLIGHT_CAP {
                let mut oldest: Vec<(Instant, u64)> = self
                    .by_handle
                    .iter()
                    .map(|(&h, &(_, at))| (at, h))
                    .collect();
                oldest.sort_unstable_by_key(|&(at, _)| at);
                let drop_n = self.by_handle.len() - (IN_FLIGHT_CAP / 2);
                for &(_, h) in oldest.iter().take(drop_n) {
                    if let Some((b, _)) = self.by_handle.remove(&h) {
                        self.total = self.total.saturating_sub(b);
                    }
                }
            }
            if self.by_handle.capacity() > IN_FLIGHT_CAP && self.by_handle.len() <= 512 {
                self.by_handle.shrink_to(IN_FLIGHT_PRUNE_AT);
            }
        }
        let entry = self.by_handle.entry(handle).or_insert((0, now));
        entry.0 = entry.0.saturating_add(bytes);
        entry.1 = now;
        self.total = self.total.saturating_add(bytes);
    }

    fn completed(&mut self, handle: u64) {
        if let Some((bytes, _)) = self.by_handle.remove(&handle) {
            self.total = self.total.saturating_sub(bytes);
        }
    }

    fn bytes_at(&mut self, now: Instant) -> u64 {
        if !self.by_handle.is_empty() {
            let mut expired = 0u64;
            self.by_handle.retain(|_, &mut (bytes, at)| {
                if now.saturating_duration_since(at) >= STALE_READ_AGE {
                    expired = expired.saturating_add(bytes);
                    false
                } else {
                    true
                }
            });
            if expired != 0 {
                self.total = self.total.saturating_sub(expired);
            }
        }
        self.total
    }
}

static IN_FLIGHT: LazyLock<Mutex<InFlightReads>> =
    LazyLock::new(|| Mutex::new(InFlightReads::default()));
static IN_FLIGHT_BYTES: AtomicU64 = AtomicU64::new(0);

/// Notes `bytes` queued for async storage read on mip `handle` (when `VICTORY_MIP_AHEAD` is active).
pub(super) fn note_read_issued(handle: u64, bytes: u64) {
    if !AHEAD_ACTIVE.load(Ordering::Relaxed) || bytes == 0 {
        return;
    }
    let mut state = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    state.issued(handle, bytes, Instant::now());
    IN_FLIGHT_BYTES.store(state.total, Ordering::Release);
}

/// Clears any tracked in-flight read bytes for mip `handle` once swapped in or released.
pub(super) fn note_read_completed(handle: u64) {
    if IN_FLIGHT_BYTES.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut state = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    state.completed(handle);
    IN_FLIGHT_BYTES.store(state.total, Ordering::Release);
}

fn reads_in_flight(now: Instant) -> u64 {
    if IN_FLIGHT_BYTES.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let mut state = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    let total = state.bytes_at(now);
    IN_FLIGHT_BYTES.store(total, Ordering::Release);
    total
}

const VIEWER_POSITION: usize = 0xBE0;
const VIEWER_ZOOM: usize = 0xC28;
const VIEWER_REACH: usize = 0xC2C;
const VIEWER_DETAIL: usize = 0xC30;

const FIRST_AIM: f32 = 2.0;
const MOST_AIM: f32 = 4.0;
const AIMED: f32 = 1.2;
const WEAKER_AIM: f32 = 0.1;
const REST_DOUBLES: f32 = 120.0;

const CUT: f32 = 30.0;
const TRAVEL: f32 = 200.0;
const TRAVEL_LOADS: Duration = Duration::from_secs(4);
const FASTEST: f32 = 60.0;
const ON_FOOT: f32 = 9.0;
const DRIVING: f32 = 18.0;
const SPEED_SETTLES: f32 = 0.5;

const LEVEL_DOUBLES: f32 = 2.0;
const LONGEST_STEP: f32 = 0.25;
const CALM_READS: u64 = 16 << 20;

/// Per-frame viewer observation fed into [`Ahead::step`].
struct Seen {
    zoom: f32,
    at: [f32; 3],
    pressure: f32,
    reads: u64,
}

/// Aim-ahead / zoom detail prefetcher state.
struct Ahead {
    last: Option<(Instant, [f32; 3])>,
    speed: f32,
    rest: f32,
    base: f32,
    peak: f32,
    aim: f32,
    level: f32,
    travelled: Option<Instant>,
}

impl Default for Ahead {
    fn default() -> Self {
        Self {
            last: None,
            speed: FASTEST,
            rest: 0.0,
            base: 0.0,
            peak: 0.0,
            aim: FIRST_AIM,
            level: 0.0,
            travelled: None,
        }
    }
}

impl Ahead {
    /// Steps the aim-ahead state machine and returns the target zoom/detail level (`>= seen.zoom`).
    fn step(&mut self, now: Instant, seen: &Seen) -> f32 {
        let zoom = seen.zoom;
        if !(zoom.is_finite() && zoom > 0.0) {
            return zoom;
        }
        let (since, moved) =
            self.last
                .replace((now, seen.at))
                .map_or((0.0, f32::INFINITY), |(then, was)| {
                    let moved = was
                        .iter()
                        .zip(seen.at)
                        .map(|(a, b)| (a - b) * (a - b))
                        .sum::<f32>()
                        .sqrt();
                    (
                        now.saturating_duration_since(then)
                            .as_secs_f32()
                            .min(LONGEST_STEP),
                        moved,
                    )
                });
        if !(moved <= CUT) {
            let travelled = if moved <= TRAVEL {
                self.travelled
            } else {
                Some(now)
            };
            *self = Self {
                last: self.last,
                rest: zoom,
                base: zoom,
                aim: self.aim,
                level: zoom,
                travelled,
                ..Self::default()
            };
            return zoom;
        }
        if since > 0.0 {
            let speed = (moved / since).min(FASTEST);
            self.speed += (speed - self.speed) * (1.0 - (-since / SPEED_SETTLES).exp());
        }
        self.learn(zoom, since);
        let pressure = if seen.pressure.is_finite() {
            seen.pressure.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let roof =
            self.base * (1.0 + (self.aim - 1.0) * (1.0 - self.moving()) * (1.0 - pressure));
        if pressure <= 0.0 && seen.reads < CALM_READS {
            self.level *= (since / LEVEL_DOUBLES).exp2();
        }
        self.level = self.level.clamp(zoom, roof.max(zoom));
        self.level
    }

    /// Normalised motion factor in `[0.0, 1.0]` (`0.0` on foot `<= 9 m/s`, `1.0` driving `>= 18 m/s`).
    fn moving(&self) -> f32 {
        ((self.speed - ON_FOOT) / (DRIVING - ON_FOOT)).clamp(0.0, 1.0)
    }

    /// Remaining duration of the 4-second settle window following a fast-travel jump (`> 200 m`).
    fn travel_remaining(&self, now: Instant) -> Duration {
        self.travelled.map_or(Duration::ZERO, |at| {
            TRAVEL_LOADS.saturating_sub(now.saturating_duration_since(at))
        })
    }

    fn learn(&mut self, zoom: f32, since: f32) {
        self.rest = (self.rest * (since / REST_DOUBLES).exp2()).min(zoom);
        let aim = zoom / self.rest.max(f32::MIN_POSITIVE);
        if aim >= AIMED {
            self.peak = self.peak.max(aim.min(MOST_AIM));
            return;
        }
        self.base = zoom;
        let peak = std::mem::take(&mut self.peak);
        if peak > 0.0 {
            let weight = if peak > self.aim { 1.0 } else { WEAKER_AIM };
            self.aim += (peak - self.aim) * weight;
        }
    }
}

static AHEAD: LazyLock<Mutex<Ahead>> = LazyLock::new(|| Mutex::new(Ahead::default()));

fn look_with(base: usize) {
    // SAFETY: retail 1.0.2.1 viewer pointer and projection scale globals.
    unsafe {
        let viewer = read_unaligned::<usize>(base + VIEWER_RVA);
        if viewer == 0 {
            return;
        }
        let zoom = read_unaligned::<f32>(viewer + VIEWER_ZOOM);
        if !(zoom.is_finite() && zoom > 0.0) {
            return;
        }
        let at = read_unaligned::<[f32; 3]>(viewer + VIEWER_POSITION);
        if !at.iter().all(|c| c.is_finite()) {
            return;
        }
        let now = Instant::now();
        let pressure = current_pressure(base, now);
        let reads = reads_in_flight(now);
        let seen = Seen {
            zoom,
            at,
            pressure,
            reads,
        };
        let (level, travel_left) = {
            let mut ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
            (ahead.step(now, &seen), ahead.travel_remaining(now))
        };
        let until = if travel_left.is_zero() {
            0
        } else {
            monotonic_ns().saturating_add(u64::try_from(travel_left.as_nanos()).unwrap_or(u64::MAX))
        };
        TRAVELLING_UNTIL_NS.store(until, Ordering::Relaxed);
        if level > zoom && level.is_finite() {
            let zoom_per_reach = read_unaligned::<f32>(base + ZOOM_PER_REACH_RVA);
            let detail_per_zoom = read_unaligned::<f32>(base + DETAIL_PER_ZOOM_RVA);
            if zoom_per_reach.is_finite()
                && zoom_per_reach > 0.0
                && detail_per_zoom.is_finite()
                && detail_per_zoom > 0.0
            {
                write_unaligned::<f32>(viewer + VIEWER_REACH, level / zoom_per_reach);
                write_unaligned::<f32>(viewer + VIEWER_DETAIL, level * detail_per_zoom);
            }
        }
    }
}

extern "system" fn look() {
    let base = BASE.load(Ordering::Acquire);
    // SAFETY: verified call target at `+0x509_92F0` with identical Win64 ABI.
    let settle: extern "system" fn() = unsafe { std::mem::transmute(base + LOOK_TARGET) };
    settle();
    if AHEAD_ACTIVE.load(Ordering::Acquire) {
        look_with(base);
    }
}

// ---------------------------------------------------------------------------
// Installation (fail-closed per subsystem)
// ---------------------------------------------------------------------------

/// Installs `VICTORY_MIP_PACE`, `VICTORY_MIP_HOLD`, and `VICTORY_MIP_AHEAD`
/// hooks on verified retail `1.0.2.1` after `crate::mips::install` has verified
/// the mapped image. Each subsystem verifies its own retail bytes before
/// writing and fails closed independently on mismatch.
pub(super) fn install(blake3_hex: &str, base: usize) {
    if !is_retail_1021(blake3_hex) {
        tracing::debug!("mips_pace: unavailable for this build");
        return;
    }
    BASE.store(base, Ordering::Release);

    if env_enabled_by_default("VICTORY_MIP_PACE") {
        install_pace(base);
    } else {
        tracing::info!("mips_pace: disabled by VICTORY_MIP_PACE=0");
    }

    if env_enabled_by_default("VICTORY_MIP_HOLD") {
        install_hold(base);
    } else {
        tracing::info!("mips_hold: disabled by VICTORY_MIP_HOLD=0");
    }

    if env_enabled_by_default("VICTORY_MIP_AHEAD") {
        install_ahead(base);
    } else {
        tracing::info!("mips_ahead: disabled by VICTORY_MIP_AHEAD=0");
    }
}

fn install_pace(base: usize) {
    // SAFETY: retail 1.0.2.1 image is mapped at `base` before title threads run.
    let append_ok = unsafe {
        std::slice::from_raw_parts((base + APPEND_CHANGE_RVA) as *const u8, APPEND_CHANGE_BYTES.len())
            == APPEND_CHANGE_BYTES
    };
    // SAFETY: as above.
    let trace_ok = unsafe {
        std::slice::from_raw_parts(
            (base + FRAME_TRACE_MARK_RVA) as *const u8,
            FRAME_TRACE_MARK_ENTRY.len(),
        ) == FRAME_TRACE_MARK_ENTRY
    };
    if !append_ok || !trace_ok {
        tracing::warn!(
            append_ok,
            trace_ok,
            "mips_pace: retail byte anchor mismatch, failing closed (VICTORY_MIP_PACE)"
        );
        return;
    }
    // Hook `append_change` first so a detour failure cleanly rolls back the 5-byte call site.
    // SAFETY: exact verified 5-byte direct call site in idle mapped image.
    if let Err(e) = unsafe {
        victory_loader::call_site(
            base + APPEND_CHANGE_RVA,
            &APPEND_CHANGE_BYTES,
            append_change as *const () as usize,
        )
    } {
        tracing::warn!(
            error = %e,
            "mips_pace: could not hook append_change at title+{APPEND_CHANGE_RVA:#x}, failing closed"
        );
        return;
    }
    // SAFETY: exact verified retail bytes in idle mapped image; detour preserves original.
    match unsafe {
        victory_loader::detour(
            base + FRAME_TRACE_MARK_RVA,
            &FRAME_TRACE_MARK_ENTRY,
            &[],
            frame_trace_mark as *const () as usize,
            &FRAME_TRACE_ORIG,
        )
    } {
        Ok(()) => {
            PACE_ACTIVE.store(true, Ordering::Release);
            tracing::info!(
                append_rva = format_args!("{APPEND_CHANGE_RVA:#x}"),
                trace_rva = format_args!("{FRAME_TRACE_MARK_RVA:#x}"),
                "mips_pace: adaptive per-frame mip pacer active (VICTORY_MIP_PACE)"
            );
        }
        Err(e) => {
            // SAFETY: idle image; read back the 5 patched call bytes and restore original retail bytes.
            let written = unsafe {
                std::slice::from_raw_parts(
                    (base + APPEND_CHANGE_RVA) as *const u8,
                    APPEND_CHANGE_BYTES.len(),
                )
            };
            // SAFETY: rolling back the 5-byte call site we just wrote on idle code.
            let _ = unsafe {
                victory_loader::patch(base + APPEND_CHANGE_RVA, written, &APPEND_CHANGE_BYTES)
            };
            tracing::warn!(
                error = %e,
                "mips_pace: could not detour gfxFrameTrace_Mark at title+{FRAME_TRACE_MARK_RVA:#x}, rolled back and failed closed"
            );
        }
    }
}

fn install_hold(base: usize) {
    // SAFETY: retail 1.0.2.1 image is mapped at `base` before title threads run.
    let matches = unsafe {
        std::slice::from_raw_parts((base + GROUP_TIER_RVA) as *const u8, GROUP_TIER_BYTES.len())
            == GROUP_TIER_BYTES
    };
    if !matches {
        tracing::warn!(
            rva = format_args!("{GROUP_TIER_RVA:#x}"),
            "mips_hold: group_tier byte anchor mismatch, failing closed (VICTORY_MIP_HOLD)"
        );
        return;
    }
    // SAFETY: exact verified 5-byte direct call site in idle mapped image.
    match unsafe {
        victory_loader::call_site(
            base + GROUP_TIER_RVA,
            &GROUP_TIER_BYTES,
            group_tier as *const () as usize,
        )
    } {
        Ok(()) => {
            HOLD_ACTIVE.store(true, Ordering::Release);
            tracing::info!(
                rva = format_args!("{GROUP_TIER_RVA:#x}"),
                "mips_hold: pressure-aware mip holder active (VICTORY_MIP_HOLD)"
            );
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "mips_hold: could not hook group_tier at title+{GROUP_TIER_RVA:#x}, failing closed"
            );
        }
    }
}

fn install_ahead(base: usize) {
    // SAFETY: retail 1.0.2.1 image is mapped at `base` before title threads run.
    let matches = unsafe {
        std::slice::from_raw_parts((base + LOOK_RVA) as *const u8, LOOK_BYTES.len()) == LOOK_BYTES
    };
    if !matches {
        tracing::warn!(
            rva = format_args!("{LOOK_RVA:#x}"),
            "mips_ahead: look byte anchor mismatch, failing closed (VICTORY_MIP_AHEAD)"
        );
        return;
    }
    // SAFETY: exact verified 5-byte direct call site in idle mapped image.
    match unsafe {
        victory_loader::call_site(
            base + LOOK_RVA,
            &LOOK_BYTES,
            look as *const () as usize,
        )
    } {
        Ok(()) => {
            AHEAD_ACTIVE.store(true, Ordering::Release);
            tracing::info!(
                rva = format_args!("{LOOK_RVA:#x}"),
                "mips_ahead: aim-ahead detail prefetcher active (VICTORY_MIP_AHEAD)"
            );
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "mips_ahead: could not hook viewer settle at title+{LOOK_RVA:#x}, failing closed"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const MIB: u64 = 1 << 20;

    #[test]
    fn call_site_rel32_targets_match_retail_functions() {
        assert_eq!(APPEND_CHANGE_TARGET, 0x0F_CFB0);
        assert_eq!(GROUP_TIER_TARGET, 0x4DA_B720);
        assert_eq!(LOOK_TARGET, 0x509_92F0);
    }

    #[test]
    fn render_window_tracks_headroom_clamps_and_detects_stalls() {
        let rw = RenderWindow::new();
        assert_eq!(rw.room_at(10 * MS, Duration::ZERO), None);

        // First frame alone has no frame-to-frame duration yet.
        rw.drawing_began(10 * MS);
        rw.drawing_ended(20 * MS);
        assert_eq!(rw.room_at(21 * MS, Duration::ZERO), None);

        // Second frame 16 ms later with 6 ms rest: idle = 6 ms, clamped to frame / 4 = 4 ms.
        rw.drawing_began(26 * MS);
        assert_eq!(
            rw.room_at(27 * MS, Duration::from_millis(1)),
            Some(Duration::from_millis(4))
        );

        // Tight CPU-bound frame with 1 ms rest and 0 spent: idle = 0, floored at frame / 8 = 2 ms.
        rw.drawing_ended(41 * MS);
        rw.drawing_began(42 * MS);
        assert_eq!(
            rw.room_at(43 * MS, Duration::ZERO),
            Some(Duration::from_millis(2))
        );

        // Mid-range headroom: 3 ms rest + 1 ms spent - 1 ms spare = 3 ms inside [2 ms, 4 ms].
        rw.drawing_ended(55 * MS);
        rw.drawing_began(58 * MS);
        assert_eq!(
            rw.room_at(59 * MS, Duration::from_millis(1)),
            Some(Duration::from_millis(3))
        );

        // Stalled render thread (>= 100 ms since last mark) returns None so loading stays unthrottled.
        assert_eq!(rw.room_at(58 * MS + STALLED_NS, Duration::ZERO), None);

        // Long idle rest (>= 100 ms) also yields None until smooth frames resume.
        rw.drawing_ended(60 * MS);
        rw.drawing_began(200 * MS);
        assert_eq!(rw.room_at(201 * MS, Duration::ZERO), None);
    }

    #[test]
    fn pace_budget_converges_and_adapts_after_cost_window() {
        let pace = Pace::new();
        assert_eq!(pace.each(), FIRST_COST_NS);
        assert!(!pace.full(10_000));
        assert!(pace.fits(10_000));

        // 100 changes taking 200 us raw -> 300 us scaled (3/2) -> 3_000 ns per change.
        pace.spent(1, Duration::from_micros(200), 100);
        assert_eq!(pace.each(), 3_000);

        // Opening on adjacent tick passes the recent tick's scaled spend to the room callback.
        let mut observed_spent = None;
        pace.open(2, |spent| {
            observed_spent = Some(spent);
            Some(Duration::from_micros(300))
        });
        assert_eq!(observed_spent, Some(Duration::from_micros(300)));
        assert!(!pace.full(99));
        assert!(pace.full(100));

        // Opening after a gap (> 1 tick) reports zero recent spend and floors quota at FEWEST_CHANGES.
        pace.open(10, |spent| {
            observed_spent = Some(spent);
            Some(Duration::from_micros(30))
        });
        assert_eq!(observed_spent, Some(Duration::ZERO));
        assert!(!pace.full((FEWEST_CHANGES - 1) as u32));
        assert!(pace.full(FEWEST_CHANGES as u32));

        // Feeding > COST_WINDOW cheap changes decays the window and converges to LEAST_COST_NS.
        for tick in 11..61 {
            pace.spent(tick, Duration::from_micros(20), 100);
        }
        assert_eq!(pace.each(), LEAST_COST_NS);

        // Unthrottled room (None) restores unbounded quota and room.
        pace.open(61, |_| None);
        assert!(!pace.full(u32::MAX - 1));
        assert!(pace.fits(100_000));
    }

    #[test]
    fn pace_defers_spiking_entries_and_next_pending_job() {
        let pace = Pace::new();
        pace.open(10, |_| Some(Duration::from_millis(2)));
        assert!(!pace.full(399));
        assert!(pace.full(400));

        // Spike on tick 10: 1.2 ms raw -> 1.8 ms scaled (18_000 ns/change), leaving 200 us room.
        pace.spent(10, Duration::from_micros(1_200), 100);
        assert_eq!(pace.each(), 18_000);
        assert!(pace.fits(10));
        assert!(!pace.fits(50));

        let mut job = [0u8; 0x90];
        job[CHANGES_OFFSET..CHANGES_OFFSET + 4].copy_from_slice(&50u32.to_le_bytes());
        job[NOT_BEFORE_OFFSET..NOT_BEFORE_OFFSET + 4].copy_from_slice(&10u32.to_le_bytes());
        let head = job.as_mut_ptr() as usize;

        // Pending job exceeds remaining headroom -> deferred to tick 11.
        // SAFETY: `head` points to a local aligned-enough buffer with valid `+0x70` and `+0x88` fields.
        assert!(unsafe { hold_next_at(&head as *const usize as usize, 10, &pace) });
        let not_before =
            u32::from_le_bytes(job[NOT_BEFORE_OFFSET..NOT_BEFORE_OFFSET + 4].try_into().unwrap());
        assert_eq!(not_before, 11);

        // Already deferred past tick 10 -> not pushed further.
        // SAFETY: as above.
        assert!(!unsafe { hold_next_at(&head as *const usize as usize, 10, &pace) });
        let not_before =
            u32::from_le_bytes(job[NOT_BEFORE_OFFSET..NOT_BEFORE_OFFSET + 4].try_into().unwrap());
        assert_eq!(not_before, 11);

        // Next tick with light spend fits all 50 changes -> not deferred.
        pace.spent(11, Duration::from_micros(100), 10);
        assert!(pace.fits(50));
        // SAFETY: as above.
        assert!(!unsafe { hold_next_at(&head as *const usize as usize, 11, &pace) });
    }

    #[test]
    fn hold_sliding_two_second_surge_and_evict_hysteresis() {
        let budget = 1024 * MIB;
        let t0 = Instant::now();

        // 1. Sliding 2 s surge detector anticipates rapid pool growth before pool exhaustion.
        let mut surge_hold = Hold::default();
        let mut now = t0;
        let baseline = surge_hold.measure(now, 512 * MIB, budget, 0.0);
        assert_eq!(baseline, 0.0);

        for step in 1..=10u64 {
            now += Duration::from_millis(100);
            let used = (512 + step * 25) * MIB;
            surge_hold.measure(now, used, budget, 0.0);
        }
        // At 762 MiB used (262 MiB free), a +250 MiB surge in < 2 s pushes need to ~314 MiB -> full pressure.
        assert!(surge_hold.pressure >= 0.99);

        // After flushing the 2 s window and decaying across 1 and 2 half-lives, pressure relaxes.
        for _ in 0..20 {
            now += Duration::from_millis(100);
            surge_hold.measure(now, 762 * MIB, budget, 0.0);
        }
        now += Duration::from_secs(60);
        let half_decayed = surge_hold.measure(now, 762 * MIB, budget, 0.0);
        assert!(
            half_decayed > 0.3 && half_decayed < 0.8,
            "expected partial surge decay after 1 half-life, got {half_decayed}"
        );
        now += Duration::from_secs(60);
        let relaxed = surge_hold.measure(now, 762 * MIB, budget, 0.0);
        assert_eq!(relaxed, 0.0, "expected full surge relaxation after 2 half-lives");

        // 2. Eviction hysteresis: older non-returning group is evicted before a returning group.
        let mut hold = Hold::default();
        hold.groups.resize(4, Group::default());
        let mut walk_time = t0;
        for walk in 1..=20u32 {
            walk_time += Duration::from_millis(16);
            hold.step(walk_time, 512 * MIB, budget, 0.0);
            assert!(hold.keeps(0));
            if !(6..=7).contains(&walk) && !(13..=14).contains(&walk) {
                assert!(hold.keeps(1));
            }
        }

        // Moderate card pressure (0.5): group 0 (age 20) evicted, returning group 1 (age 2) kept.
        walk_time += Duration::from_millis(16);
        hold.step(walk_time, 512 * MIB, budget, 0.5);
        assert!(!hold.keeps(0));
        assert!(hold.keeps(1));

        // Full pressure (1.0): all remaining held groups released immediately.
        walk_time += Duration::from_millis(16);
        hold.step(walk_time, 512 * MIB, budget, 1.0);
        assert!(!hold.keeps(1));
    }

    #[test]
    fn ahead_window_learns_zoom_ramps_when_calm_and_suppresses_under_motion_or_pressure() {
        let mut ahead = Ahead::default();
        let mut now = Instant::now();
        let mut pos = [0.0f32, 0.0, 0.0];

        // First observation seeds state at current zoom without prefetch boost.
        let level0 = ahead.step(
            now,
            &Seen {
                zoom: 1.0,
                at: pos,
                pressure: 0.0,
                reads: 0,
            },
        );
        assert_eq!(level0, 1.0);

        // Standing still under zero pressure and calm reads ramps gently toward FIRST_AIM (2.0).
        let mut level = level0;
        for _ in 0..30 {
            now += Duration::from_millis(100);
            level = ahead.step(
                now,
                &Seen {
                    zoom: 1.0,
                    at: pos,
                    pressure: 0.0,
                    reads: 0,
                },
            );
        }
        assert!(ahead.moving() < 0.05);
        assert!((level - FIRST_AIM).abs() < 1e-3, "expected ramp to ~{FIRST_AIM}, got {level}");

        // Zooming to 3.0x and returning teaches a higher aim roof (up to MOST_AIM = 4.0).
        now += Duration::from_millis(100);
        let zoomed = ahead.step(
            now,
            &Seen {
                zoom: 3.0,
                at: pos,
                pressure: 0.0,
                reads: 0,
            },
        );
        assert_eq!(zoomed, 3.0);
        for _ in 0..30 {
            now += Duration::from_millis(100);
            level = ahead.step(
                now,
                &Seen {
                    zoom: 1.0,
                    at: pos,
                    pressure: 0.0,
                    reads: 0,
                },
            );
        }
        assert!(level > 2.5 && level <= 3.01, "expected learned roof ~3.0, got {level}");

        // Driving speed (25 m/s >= 18 m/s) collapses roof to base zoom.
        for _ in 0..25 {
            now += Duration::from_millis(100);
            pos[0] += 2.5;
            level = ahead.step(
                now,
                &Seen {
                    zoom: 1.0,
                    at: pos,
                    pressure: 0.0,
                    reads: 0,
                },
            );
        }
        assert_eq!(ahead.moving(), 1.0);
        assert_eq!(level, 1.0);

        // Heavy in-flight reads (>= 16 MiB) prevent level ramp even when stationary and zero pressure.
        for _ in 0..25 {
            now += Duration::from_millis(100);
            level = ahead.step(
                now,
                &Seen {
                    zoom: 1.0,
                    at: pos,
                    pressure: 0.0,
                    reads: CALM_READS,
                },
            );
        }
        assert_eq!(ahead.moving(), 0.0);
        assert_eq!(level, 1.0);

        // Memory pressure clamps roof back to zoom.
        now += Duration::from_millis(100);
        let under_pressure = ahead.step(
            now,
            &Seen {
                zoom: 1.0,
                at: pos,
                pressure: 1.0,
                reads: 0,
            },
        );
        assert_eq!(under_pressure, 1.0);

        // Camera cut (> 30 m, <= 200 m) resets level without marking fast travel.
        now += Duration::from_millis(100);
        pos[0] += 50.0;
        let after_cut = ahead.step(
            now,
            &Seen {
                zoom: 1.0,
                at: pos,
                pressure: 0.0,
                reads: 0,
            },
        );
        assert_eq!(after_cut, 1.0);
        assert!(ahead.travel_remaining(now).is_zero());

        // Fast travel (> 200 m) marks travelling window for 4 seconds.
        now += Duration::from_millis(100);
        pos[0] += 300.0;
        let after_travel = ahead.step(
            now,
            &Seen {
                zoom: 1.0,
                at: pos,
                pressure: 0.0,
                reads: 0,
            },
        );
        assert_eq!(after_travel, 1.0);
        assert_eq!(ahead.travel_remaining(now), TRAVEL_LOADS);
        assert_eq!(
            ahead.travel_remaining(now + Duration::from_secs(3)),
            Duration::from_secs(1)
        );
        assert!(ahead.travel_remaining(now + TRAVEL_LOADS).is_zero());
    }

    #[test]
    fn in_flight_read_tracker_sums_clears_and_expires_stale_handles() {
        let mut tracker = InFlightReads::default();
        let t0 = Instant::now();
        tracker.issued(1, 4 * MIB, t0);
        tracker.issued(1, 2 * MIB, t0);
        tracker.issued(2, 10 * MIB, t0);
        assert_eq!(tracker.bytes_at(t0), 16 * MIB);

        tracker.completed(1);
        assert_eq!(tracker.bytes_at(t0 + Duration::from_secs(1)), 10 * MIB);

        // Stale entry expires cleanly after STALE_READ_AGE.
        assert_eq!(tracker.bytes_at(t0 + STALE_READ_AGE), 0);
    }
}
