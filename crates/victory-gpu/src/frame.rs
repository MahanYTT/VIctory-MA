//! Frame pacing: the title sets a frame interval and waits for each frame
//! to begin. Event clocks start together and share an interval, while a missed
//! blocking wait can rebase its own event clock so late frames do not cause a
//! short catch-up stutter. The token is the frame number. Each event kind
//! (origin, vblank, flip) happens once per tick, so two waits for the same
//! kind never end on the same tick: the title polls the origin
//! with "token on time-out" (starting its next frame at once) and is paced
//! by a blocking wait for the flip before each present.
//!
//! shortcut: event offsets are ignored (every event is at the tick); tie
//! the clock to presentation if a title paces by them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::object::{HRESULT, S_FALSE, S_OK, This};

pub mod mip_limits;

/// What a wait returns when its time is up first.
const TIMEOUT: HRESULT = S_FALSE;
/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// Make the frame's token even if the wait times out (the title starts the
/// frame early).
const TOKEN_ON_TIMEOUT: u32 = 2;
pub(super) const SIXTIETH: Duration = Duration::from_micros(16_667);
/// Configured FPS at or above this threshold means unlimited (unpaced waits).
const UNLIMITED_FPS: u32 = 1000;
/// Final spin-wait margin before a frame-wait deadline (`1.5 ms`), absorbing
/// Windows `sleep()` timer overshoot (~0.5–1.5 ms) for smooth frame-cap pacing
/// from 20 FPS up through 240 FPS.
const SPIN_MARGIN: Duration = Duration::from_micros(1500);
/// Final spin when reusing a Windows high-resolution waitable timer (`600 us`).
const TIMER_MARGIN: Duration = Duration::from_micros(600);

/// Relative due time in negative 100 ns units and a finite timeout in ms.
#[cfg(any(windows, test))]
fn timer_request(coarse: Duration) -> Option<(i64, u32)> {
    let ticks = i64::try_from(coarse.as_nanos().div_ceil(100)).ok()?;
    let timeout = u32::try_from(coarse.as_millis()).ok()?.checked_add(50)?;
    (ticks != 0 && timeout != u32::MAX).then_some((-ticks, timeout))
}

#[cfg(windows)]
mod waitable {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SYNCHRONIZATION_SYNCHRONIZE,
        SetWaitableTimer, TIMER_MODIFY_STATE, WaitForSingleObject,
    };

    thread_local! {
        static TIMER: Option<OwnedHandle> = open();
    }

    pub(super) fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            let enabled = std::env::var("VICTORY_FRAME_WAITABLE_TIMER")
                .ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .is_none_or(|v| !matches!(v.as_str(), "0" | "off" | "false" | "no"));
            if enabled {
                tracing::info!(
                    spin_us = TIMER_MARGIN.as_micros() as u64,
                    "frame pacing: per-thread high-resolution waitable timers active"
                );
            }
            enabled
        })
    }

    fn open() -> Option<OwnedHandle> {
        // SAFETY: unnamed, auto-reset timer with default security attributes.
        let raw = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: fresh handle owned solely by this thread's TLS slot.
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    pub(super) fn sleep_for_coarse(coarse: Duration) -> bool {
        if coarse.is_zero() {
            return true;
        }
        let result = TIMER
            .try_with(|timer| {
                let Some(timer) = timer else { return WAIT_FAILED };
                let Some((due, timeout)) = timer_request(coarse) else { return WAIT_FAILED };
                let handle = timer.as_raw_handle();
                // SAFETY: thread-private live timer handle; due time copied synchronously.
                unsafe {
                    if SetWaitableTimer(handle, &due, 0, None, std::ptr::null(), 0) == 0 {
                        return WAIT_FAILED;
                    }
                    WaitForSingleObject(handle, timeout)
                }
            })
            .unwrap_or(WAIT_FAILED);
        if result == WAIT_TIMEOUT {
            static TIMEOUT_WARN: std::sync::Once = std::sync::Once::new();
            TIMEOUT_WARN.call_once(|| tracing::warn!("frame pacing: waitable timer guard timed out, falling back"));
        } else if result != WAIT_OBJECT_0 {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| tracing::warn!("frame pacing: waitable timer unavailable, falling back to sleep"));
        }
        result == WAIT_OBJECT_0
    }
}

/// Adaptive spin tail: reduces QPC reads and SMT burn while > 25 us remain,
/// then tightens to 1-iteration granularity near the deadline.
#[cfg(windows)]
#[inline]
fn spin_to_deadline(deadline: Instant) -> Instant {
    let mut end = Instant::now();
    while end < deadline {
        let spins = if deadline.saturating_duration_since(end) > Duration::from_micros(25) {
            16
        } else {
            1
        };
        for _ in 0..spins {
            std::hint::spin_loop();
        }
        end = Instant::now();
    }
    end
}

/// Splits a wait duration into `(coarse_sleep, spin_tail)`: sleeps up to
/// [`SPIN_MARGIN`] before the deadline and spins the remaining tail.
fn sleep_spin_split(wait: Duration) -> (Duration, Duration) {
    if wait.is_zero() {
        return (Duration::ZERO, Duration::ZERO);
    }
    if wait > SPIN_MARGIN {
        (wait - SPIN_MARGIN, SPIN_MARGIN)
    } else {
        (Duration::ZERO, wait)
    }
}

fn wait_until_deadline(deadline: Instant) -> (Duration, Duration) {
    #[cfg(windows)]
    if waitable::enabled() {
        let began = Instant::now();
        let remaining = deadline.saturating_duration_since(began);
        if remaining > TIMER_MARGIN {
            if waitable::sleep_for_coarse(remaining - TIMER_MARGIN) {
                let end = spin_to_deadline(deadline);
                return (end.saturating_duration_since(began), end.saturating_duration_since(deadline));
            }
        } else {
            let end = spin_to_deadline(deadline);
            return (end.saturating_duration_since(began), end.saturating_duration_since(deadline));
        }
    }
    wait_until(deadline, Instant::now, std::thread::sleep)
}

/// Measure actual blocking against the original target, including coarse overshoot.
fn wait_until(deadline: Instant, mut now: impl FnMut() -> Instant, sleep: impl FnOnce(Duration)) -> (Duration, Duration) {
    let began = now();
    let (coarse, _) = sleep_spin_split(deadline.saturating_duration_since(began));
    if !coarse.is_zero() {
        sleep(coarse);
    }
    let mut end = began;
    if end < deadline {
        end = now();
        while end < deadline {
            std::hint::spin_loop();
            end = now();
        }
    }
    (end.saturating_duration_since(began), end.saturating_duration_since(deadline))
}

#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
    /// The tick number at `start` (ticks go on across interval changes).
    first: u64,
}

/// Mip streaming samples the shared cap (`Duration::ZERO` when unlimited).
/// Each event kind tracks its own phase so rebasing flip waits does not shift
/// origin waits.
struct Timer {
    interval: Duration,
    clocks: [Clock; LAST.len()],
}

impl Timer {
    fn new(start: Instant, interval: Duration, first: u64) -> Self {
        Self { interval, clocks: [Clock { start, first }; LAST.len()] }
    }
}

/// A live F10 cap and the commit window that protects it.
#[derive(Clone, Copy)]
struct Live {
    interval: Duration,
    /// The last frame of the window.
    until: u64,
    /// The interval before the change: the stale value the title may still
    /// ask for in the window. `None` when no clock ran yet.
    stale: Option<Duration>,
}

// Change the cap and restart the clock under the same lock. A concurrent
// SetFrameIntervalX must not restore an interval chosen before an F10 edit.
#[derive(Default)]
struct FrameClock {
    timer: Option<Timer>,
    configured_fps: Option<u32>,
    live: Option<Live>,
    mip_sample: Option<mip_limits::Sample>,
}

static CLOCK: Mutex<FrameClock> = Mutex::new(FrameClock {
    timer: None,
    configured_fps: None,
    live: None,
    mip_sample: None,
});
static FRAME: AtomicU64 = AtomicU64::new(0);
/// Latest effective frame interval in microseconds (`0` when unlimited or unset).
static INTERVAL_US: AtomicU32 = AtomicU32::new(0);

/// The interval of a cap of `fps` frames a second (> 0), rounded to the
/// nearest microsecond (`Duration::ZERO` at or above [`UNLIMITED_FPS`]).
fn interval_of(fps: u32) -> Duration {
    if fps >= UNLIMITED_FPS {
        Duration::ZERO
    } else {
        Duration::from_micros((1_000_000u64 + u64::from(fps) / 2) / u64::from(fps))
    }
}

fn publish_interval(interval: Duration) {
    INTERVAL_US.store(interval.as_micros().min(u128::from(u32::MAX)) as u32, Ordering::Relaxed);
}

/// Current target FPS if a finite pacing cap is active, `None` when unlimited or unset.
pub(crate) fn target_fps() -> Option<f64> {
    let us = INTERVAL_US.load(Ordering::Relaxed);
    (us > 0).then(|| 1_000_000.0 / f64::from(us))
}

/// Latest effective frame interval in nanoseconds (`0` when unlimited or unset).
pub(crate) fn current_interval_ns() -> u64 {
    u64::from(INTERVAL_US.load(Ordering::Relaxed)) * 1_000
}

/// Sleeps for `wait` using the active high-resolution waitable timer + spin tail.
pub(crate) fn sleep_for(wait: Duration) {
    if !wait.is_zero()
        && let Some(deadline) = Instant::now().checked_add(wait)
    {
        let _ = wait_until_deadline(deadline);
    }
}

/// Remember the effective setting at boot without starting the title's clock.
pub fn configure_fps(fps: Option<u32>) {
    let mut c = clock();
    c.configured_fps = fps;
    if let Some(f) = fps.filter(|&f| f > 0) {
        publish_interval(interval_of(f));
    }
}

/// Apply a live F10 cap immediately, including the title's commit window.
pub fn apply_live_fps(fps: Option<u32>) {
    clock().apply(fps, None, current());
}

/// Returning to the title's own value still needs the brief commit
/// protection, but must not leave a configured cap behind.
pub fn restore_title_fps(fps: Option<u32>) {
    clock().apply(None, fps, current());
}

impl FrameClock {
    fn timer_at(&mut self, now: Instant) -> &mut Timer {
        let initial = self.configured_fps.filter(|&f| f > 0).map_or(SIXTIETH, interval_of);
        self.timer.get_or_insert_with(|| {
            publish_interval(initial);
            Timer::new(now, initial, 0)
        })
    }

    fn apply(&mut self, configured: Option<u32>, title: Option<u32>, frame: u64) {
        self.configured_fps = configured;
        let Some(fps) = configured.or(title).filter(|&f| f > 0) else {
            self.live = None;
            return;
        };
        let interval = interval_of(fps);
        // The title reads the previous value just before committing the
        // changed settings block. Absorb stale requests for four frames.
        let stale = self.timer.as_ref().map(|timer| timer.interval);
        self.live = Some(Live { interval, until: frame.saturating_add(4), stale });
        self.restart(interval);
        publish_interval(interval);
        tracing::info!(fps, ?interval, "frame interval: applied live frame_rate setting");
    }

    fn restart(&mut self, interval: Duration) {
        // A new interval starts from now, after the last tick handed out.
        let first = LAST.iter().map(|t| t.load(Ordering::Relaxed)).max().unwrap_or(0);
        self.timer = Some(Timer::new(Instant::now(), interval, first));
    }

    fn apply_title_interval(&mut self, asked_us: u32, frame: u64) -> Duration {
        let interval = self.effective_interval_us(asked_us, frame);
        if self.timer.as_ref().is_none_or(|timer| timer.interval != interval) {
            self.restart(interval);
        }
        publish_interval(interval);
        interval
    }

    fn effective_interval_us(&self, asked_us: u32, frame: u64) -> Duration {
        if let Some(live) = self.live && frame <= live.until {
            // Absorb stale requests in the commit window. Under a cap above 60
            // (including unlimited), a slower request that is neither the prior
            // value nor a 60/120 Hz display commit (e.g. a 30 FPS cutscene
            // right after choosing 120+) is the title's own.
            let asked = Duration::from_micros(u64::from(asked_us));
            let own = live.interval < SIXTIETH
                && asked > live.interval
                && asked_us != 16_667
                && asked_us != 8_333
                && live.stale.is_some_and(|old| old != asked);
            if !own {
                return live.interval;
            }
        }
        // Console interval tables only have 60 Hz / 120 Hz integer divisors
        // (16_667 / 8_333 us fastest, 33_333 us slowest on 120 Hz, and Series S
        // can ask 16_667 for a configured 40 FPS). Keep configured caps above
        // 60 (75..=240 and unlimited), 40 FPS on 60 Hz commits, and 20 FPS on
        // 120 Hz commits instead of snapping back to 60/120/30.
        match (asked_us, self.configured_fps) {
            (8_333 | 16_667, Some(fps)) if fps > 60 => interval_of(fps),
            (16_667, Some(40)) => Duration::from_micros(25_000),
            (33_333, Some(20)) => Duration::from_micros(50_000),
            (0, _) => SIXTIETH,
            (us, _) => Duration::from_micros(u64::from(us)),
        }
    }
}

fn clock() -> std::sync::MutexGuard<'static, FrameClock> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method: a frame every `length` microseconds. The period is how
/// many intervals a frame may take to reach the display (pipeline depth),
/// not part of the rate.
pub(crate) extern "system" fn set_interval(
    _: This,
    _output: This,
    length: u32,
    _period: u32,
    _flags: u32,
) -> HRESULT {
    let interval = clock().apply_title_interval(length, current());
    tracing::info!(?interval, asked_us = length, "frame interval: asked by the title");
    S_OK
}

#[cfg(feature = "replay")]
fn unpaced() -> bool {
    static ACTIVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ACTIVE.get_or_init(|| {
        let active = std::env::var("VICTORY_REPLAY_UNPACED").as_deref() == Ok("1");
        if active {
            tracing::warn!("CPU diagnostic: bypassing blocking frame-event waits, title simulation unchanged");
        }
        active
    })
}

/// Device method: events are scheduled at every tick.
pub(crate) extern "system" fn schedule(
    _: This,
    _kind: u32,
    _offset: u32,
    _list: *const u8,
    _flags: u32,
) -> HRESULT {
    S_OK
}

/// Frames begun so far (frame waits that ended).
pub fn current() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

/// Per event kind (origin, vblank, flip and later kinds): the last tick a
/// wait for it ended on.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn parse_flip_rebase(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        let v = v.trim();
        v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("no")
    })
}

fn flip_rebase() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| parse_flip_rebase(std::env::var("VICTORY_FLIP_REBASE").ok().as_deref()))
}

fn parse_catch_up(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

fn catch_up() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = parse_catch_up(std::env::var("VICTORY_FRAME_CATCH_UP").ok().as_deref());
        if enabled {
            tracing::info!("frame pacing: VICTORY_FRAME_CATCH_UP=1, short waits can take the latest missed tick");
        }
        enabled
    })
}

#[derive(Clone, Copy)]
struct Pacing {
    unpaced: bool,
    rebase: bool,
    catch_up: bool,
}

#[derive(Debug)]
struct Plan {
    tick: u64,
    poll: bool,
    hr: HRESULT,
    target: Duration,
    planned: Duration,
}

fn plan(elapsed: Duration, interval: Duration, first: u64, last: u64, limit: Duration, pacing: Pacing) -> Option<Plan> {
    let period = interval.as_nanos().max(1);
    let poll = limit < interval;
    let after = last.checked_add(1)?;
    let next = first.checked_add(u64::try_from(elapsed.as_nanos() / period).ok()?)?.checked_add(1)?.max(after);
    let at = u128::from(next - first).checked_mul(period)?;
    let remaining = at.saturating_sub(elapsed.as_nanos());
    // By default even a missed tick requires enough time to reach the next one.
    // Opted-in polls can take the latest passed tick once, skipping any backlog.
    let (tick, hr, planned) = if next > after && (pacing.catch_up || limit.as_nanos() >= remaining) {
        (next - 1, S_OK, Duration::ZERO)
    } else if pacing.unpaced && !poll {
        (next, S_OK, Duration::ZERO)
    } else if remaining > limit.as_nanos() {
        (next, TIMEOUT, limit)
    } else {
        (next, S_OK, Duration::from_nanos(u64::try_from(remaining).ok()?))
    };
    Some(Plan { tick, poll, hr, target: elapsed.checked_add(planned)?, planned })
}

impl Clock {
    /// A late blocking frame returns immediately and rebases its own event
    /// clock so the next tick is a full interval away instead of a short
    /// catch-up frame.
    fn plan_with_rebase(
        &mut self, now: Instant, interval: Duration, last: u64, limit: Duration, pacing: Pacing,
    ) -> Plan {
        let elapsed = now.saturating_duration_since(self.start);
        let Some(p) = plan(elapsed, interval, self.first, last, limit, pacing) else {
            return Plan { tick: last, poll: limit < interval, hr: TIMEOUT, target: elapsed, planned: Duration::ZERO };
        };
        // Outside unpaced mode, only the missed-tick branch succeeds with zero wait.
        if pacing.rebase && !pacing.unpaced && !p.poll && p.hr == S_OK && p.planned.is_zero() {
            self.start = now;
            self.first = p.tick;
        }
        p
    }
}

fn issues_token(kind: u32, hr: HRESULT, flags: u32) -> bool {
    kind == ORIGIN && (hr == S_OK || flags & TOKEN_ON_TIMEOUT != 0)
}

/// Device method: blocks until the next tick (or the time-out); an origin
/// wait then hands out the new frame's token. Other events keep the token
/// the title passes. Each kind keeps its phase between missed blocking waits.
pub(crate) extern "system" fn wait(
    _: This,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    victory_tracy::title_thread_name("title: waits for frame events");
    let _zones = crate::submitzones::enter(crate::submitzones::Place::FrameWait);
    let limit = Duration::from_millis(u64::from(timeout_ms));
    #[cfg(feature = "replay")]
    let replay = unpaced();
    #[cfg(not(feature = "replay"))]
    let replay = false;
    let rebase = flip_rebase();
    let catch = catch_up();
    let index = (kind as usize).min(LAST.len() - 1);
    let (start, plan) = {
        let mut clock = clock();
        let now = Instant::now();
        let timer = clock.timer_at(now);
        let interval = timer.interval;
        let pacing = Pacing { unpaced: replay || interval.is_zero(), rebase, catch_up: catch };
        // Keep SIXTIETH as the poll-classification threshold when unlimited so
        // 0 ms origin polls still return TIMEOUT + token while blocking waits
        // bypass sleeping completely.
        let period = if interval.is_zero() { SIXTIETH } else { interval };
        let c = &mut timer.clocks[index];
        let previous = LAST[index].load(Ordering::Relaxed);
        (c.start, c.plan_with_rebase(now, period, previous, limit, pacing))
    };
    let Plan { tick, poll, mut hr, target, planned } = plan;
    let _timed = crate::framewaits::call(if poll {
        crate::framewaits::Call::EventPoll
    } else {
        crate::framewaits::Call::EventWait
    });
    let (blocked, _late) = if planned.is_zero() {
        (Duration::ZERO, Duration::ZERO)
    } else if let Some(deadline) = start.checked_add(target) {
        if kind != ORIGIN && !poll {
            crate::reflex::submit_end_before_pace();
        }
        wait_until_deadline(deadline)
    } else {
        hr = TIMEOUT;
        (Duration::ZERO, Duration::ZERO)
    };
    if hr == S_OK {
        LAST[index].fetch_max(tick, Ordering::Relaxed);
    }
    let wait_us = blocked.as_micros() as u64;
    crate::framewaits::slept(wait_us);
    if wait_us > 0 {
        crate::host::note_hitch_us(crate::host::HITCH_FRAME_WAIT, wait_us);
    }
    #[cfg(feature = "diagnostics")]
    {
        use crate::copystat::{C, add};
        add(C::PaceWaits, 1);
        add(C::PaceUs, wait_us);
    }
    // A frame begun on a time-out takes no tick: its flip still does.
    if issues_token(kind, hr, flags) {
        // Tokens count frames (consecutive), not ticks.
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        // The title's frame as it begins one: the origin event's new token.
        victory_tracy::frame_mark_named!("title frame (origin event)");
        crate::host::tick();
        crate::cardmem::pressure_tick(frame);
        mip_limits::frame();
        crate::stall::start();
        crate::reflex::submit_begin();
        if !token.is_null() {
            // SAFETY: checked non-null; the title passes its token.
            unsafe { token.write(frame) };
        }
    }
    #[cfg(feature = "diagnostics")]
    tracing::trace!(
        kind,
        timeout_ms,
        flags,
        hr,
        tick,
        planned_us = planned.as_micros() as u64,
        blocked_us = wait_us,
        late_us = _late.as_micros() as u64,
        frame = current(),
        "frame wait: returned"
    );
    hr
}

/// Device method: no statistics are kept, so none are returned.
pub(crate) extern "system" fn statistics(
    _: This,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACED: Pacing = Pacing { unpaced: false, rebase: true, catch_up: false };

    #[test]
    fn deadlines_survive_preemption_and_coarse_overshoot() {
        let epoch = Instant::now();
        let us = Duration::from_micros;
        for (limit, delay, blocked, hr) in [
            (16000, 0, 8000, S_OK), (16000, 2000, 6000, S_OK), (16000, 6900, 1100, S_OK),
            (16000, 10000, 0, S_OK), (3000, 1000, 2000, TIMEOUT), (3000, 9000, 0, TIMEOUT),
            (8000, 0, 8000, S_OK),
        ] {
            let p = plan(us(8000), us(16000), 0, 0, us(limit), PACED).unwrap();
            assert_eq!(p.hr, hr);
            let now = std::cell::Cell::new(epoch + us(8000 + delay));
            let (actual, late) = wait_until(epoch + p.target, || {
                let t = now.get();
                now.set(t + us(1));
                t
            }, |d| now.set(now.get() + d));
            assert_eq!(actual, us(blocked));
            assert_eq!(late, us(delay).saturating_sub(p.planned));
        }
        let time = std::cell::Cell::new(epoch);
        assert_eq!(wait_until(epoch + us(8000), || time.get(), |d| time.set(epoch + d + us(2000))),
            (us(8500), us(500)));
    }

    #[test]
    fn polls_catch_up_replay_and_tokens() {
        let ms = Duration::from_millis;
        let check = |t, last, limit, unpaced| {
            let p = plan(ms(t), ms(10), 0, last, ms(limit), Pacing { unpaced, ..PACED }).unwrap();
            (p.tick, p.hr, p.poll, p.planned)
        };
        assert_eq!(check(19, 0, 0, true), (2, TIMEOUT, true, ms(0)));
        assert_eq!(check(19, 0, 1, false), (1, S_OK, true, ms(0)));
        assert_eq!(check(97, 0, 10, true), (9, S_OK, false, ms(0)));
        assert_eq!(check(1, 2, 10, false), (3, TIMEOUT, false, ms(10)));
        assert_eq!(check(1, 2, 10, true), (3, S_OK, false, ms(0)));
        assert_eq!(check(1, 2, 29, false), (3, S_OK, false, ms(29)));
        assert!(issues_token(ORIGIN, S_OK, 0));
        assert!(!issues_token(ORIGIN, TIMEOUT, 0));
        assert!(issues_token(ORIGIN, TIMEOUT, TOKEN_ON_TIMEOUT));
        assert!(!issues_token(1, S_OK, TOKEN_ON_TIMEOUT));
        assert!(plan(ms(1), ms(1), u64::MAX, 0, ms(1), PACED).is_none());
        assert!(plan(ms(1), ms(1), 0, u64::MAX, ms(1), PACED).is_none());
    }

    #[test]
    fn missed_ticks_with_short_timeouts_require_explicit_opt_in() {
        let ms = Duration::from_millis;
        for (value, enabled) in [
            (None, false), (Some("0"), false), (Some("true"), false), (Some(""), false),
            (Some("1"), true), (Some(" 1 "), true),
        ] {
            let pacing = Pacing { catch_up: parse_catch_up(value), ..PACED };
            for (t, limit, unpaced) in [(19, 0, false), (19, 0, true), (12, 5, false)] {
                let p = plan(ms(t), ms(10), 0, 0, ms(limit), Pacing { unpaced, ..pacing }).unwrap();
                assert!(p.poll);
                if enabled {
                    assert_eq!((p.tick, p.hr, p.planned, p.target), (1, S_OK, ms(0), ms(t)));
                } else {
                    assert_eq!((p.tick, p.hr, p.planned, p.target), (2, TIMEOUT, ms(limit), ms(t + limit)));
                }
            }
        }
    }

    #[test]
    fn flip_rebase_prevents_short_catchup_frame_without_shifting_origin() {
        assert!(parse_flip_rebase(None));
        assert!(!parse_flip_rebase(Some("0")));
        assert!(!parse_flip_rebase(Some("off")));
        let start = Instant::now();
        let interval = interval_of(30);
        let mut clock = FrameClock::default();
        let late = start + Duration::from_millis(77);
        let flip = &mut clock.timer_at(start).clocks[2];
        let p = flip.plan_with_rebase(late, interval, 0, interval, PACED);
        assert_eq!((p.tick, p.hr, p.planned), (2, S_OK, Duration::ZERO));
        assert_eq!((flip.start, flip.first), (late, 2));
        let p = flip.plan_with_rebase(late + Duration::from_millis(10), interval, p.tick, interval, PACED);
        assert_eq!((p.tick, p.hr, p.planned), (3, S_OK, Duration::from_micros(23_333)));
        assert_eq!(clock.timer_at(late).clocks[ORIGIN as usize].start, start);
    }

    #[test]
    fn caps_stay_on_the_original_phase() {
        for hz in [30, 40, 60, 75, 90, 120, 144, 165, 240] {
            let interval = interval_of(hz);
            for i in 0..500 {
                let p = plan(interval * i + Duration::from_micros(300), interval, 12, 12 + u64::from(i), interval, PACED).unwrap();
                assert_eq!((p.hr, p.target, p.tick), (S_OK, interval * (i + 1), 13 + u64::from(i)));
            }
        }
    }

    #[test]
    fn sleep_spin_split_keeps_zero_overhead_and_caps_spin_tail_at_1500us() {
        assert_eq!(sleep_spin_split(Duration::ZERO), (Duration::ZERO, Duration::ZERO));
        assert_eq!(
            sleep_spin_split(Duration::from_micros(500)),
            (Duration::ZERO, Duration::from_micros(500))
        );
        assert_eq!(
            sleep_spin_split(Duration::from_micros(1500)),
            (Duration::ZERO, Duration::from_micros(1500))
        );
        assert_eq!(
            sleep_spin_split(Duration::from_micros(1501)),
            (Duration::from_micros(1), Duration::from_micros(1500))
        );
        assert_eq!(
            sleep_spin_split(SIXTIETH),
            (Duration::from_micros(16_667 - 1500), Duration::from_micros(1500))
        );
    }

    #[test]
    fn live_fps_override_absorbs_stale_title_set_interval_during_commit() {
        let mut clock = FrameClock::default();
        clock.apply(Some(60), None, 100);
        assert_eq!(clock.effective_interval_us(33_333, 100), SIXTIETH);
        clock.apply(Some(30), None, 100);
        assert_eq!(clock.effective_interval_us(16_667, 104), Duration::from_micros(33_333));
        assert_eq!(clock.effective_interval_us(25_000, 105), Duration::from_millis(25));
    }

    #[test]
    fn high_fps_and_unlimited_caps_override_60_and_120_hz_requests() {
        for (fps, expected) in [
            (75, Duration::from_micros(13_333)),
            (90, Duration::from_micros(11_111)),
            (120, Duration::from_micros(8_333)),
            (144, Duration::from_micros(6_944)),
            (165, Duration::from_micros(6_061)),
            (240, Duration::from_micros(4_167)),
            (1000, Duration::ZERO),
        ] {
            assert_eq!(interval_of(fps), expected);
            let mut clock = FrameClock { configured_fps: Some(fps), ..Default::default() };
            assert_eq!(clock.effective_interval_us(16_667, 0), expected);
            assert_eq!(clock.effective_interval_us(8_333, 0), expected);
            // A 30 FPS cutscene request stays respected.
            assert_eq!(clock.effective_interval_us(33_333, 0), Duration::from_micros(33_333));
            assert_eq!(clock.timer_at(Instant::now()).interval, expected);
        }

        // 20 FPS on a 120 Hz mode (title asks 33_333) keeps 50_000 us.
        let clock = FrameClock { configured_fps: Some(20), ..Default::default() };
        assert_eq!(clock.effective_interval_us(33_333, 0), Duration::from_micros(50_000));
        assert_eq!(clock.effective_interval_us(50_000, 0), Duration::from_micros(50_000));
    }

    #[test]
    fn a_cutscene_request_inside_the_commit_window_still_takes_effect() {
        let tick = Duration::from_micros(8_333);
        let cutscene = Duration::from_micros(33_333);
        let mut clock = FrameClock::default();
        clock.apply_title_interval(16_667, 90);
        clock.apply(Some(120), None, 100);
        assert_eq!(clock.apply_title_interval(16_667, 101), tick);
        assert_eq!(clock.apply_title_interval(8_333, 101), tick);
        assert_eq!(clock.apply_title_interval(4_167, 101), tick);
        assert_eq!(clock.apply_title_interval(33_333, 102), cutscene);
        assert_eq!(clock.timer.as_ref().unwrap().interval, cutscene);
        assert_eq!(clock.apply_title_interval(16_667, 120), tick);
        assert_eq!(clock.apply_title_interval(8_333, 121), tick);
    }

    #[test]
    fn configured_40_corrects_only_the_reported_interval_at_boot_and_later() {
        let clock = FrameClock { configured_fps: Some(40), ..Default::default() };
        assert!(clock.timer.is_none());
        assert_eq!(clock.effective_interval_us(16_667, 0), Duration::from_millis(25));
        assert_eq!(clock.effective_interval_us(0, 1), SIXTIETH);
        for us in [8_333, 16_666, 20_000, 25_000, 33_333, 50_000] {
            assert_eq!(clock.effective_interval_us(us, 100), Duration::from_micros(u64::from(us)));
        }
        assert_eq!(clock.effective_interval_us(16_667, 200), Duration::from_millis(25));
        for configured_fps in [None, Some(0), Some(20), Some(30), Some(45), Some(60)] {
            let clock = FrameClock { configured_fps, ..Default::default() };
            assert_eq!(clock.effective_interval_us(16_667, 0), SIXTIETH);
        }
    }

    #[test]
    fn live_40_survives_display_commits_until_changed_or_cleared() {
        let mut clock = FrameClock::default();
        clock.apply(Some(40), None, 100);
        assert_eq!(clock.timer.as_ref().unwrap().interval, Duration::from_millis(25));
        assert_eq!(clock.effective_interval_us(33_333, 104), Duration::from_millis(25));
        assert_eq!(clock.effective_interval_us(33_333, 105), Duration::from_micros(33_333));
        assert_eq!(clock.effective_interval_us(16_667, 200), Duration::from_millis(25));
        clock.apply(Some(60), None, 201);
        assert_eq!(clock.effective_interval_us(25_000, 201), SIXTIETH);
        assert_eq!(clock.effective_interval_us(16_667, 300), SIXTIETH);
        clock.apply(Some(40), None, 301);
        clock.apply(None, None, 302);
        assert_eq!(clock.effective_interval_us(16_667, 302), SIXTIETH);
        clock.apply(Some(40), None, 303);
        clock.apply(None, Some(40), 304);
        assert_eq!(clock.effective_interval_us(16_667, 304), Duration::from_millis(25));
        assert_eq!(clock.effective_interval_us(16_667, 309), SIXTIETH);
    }
}
