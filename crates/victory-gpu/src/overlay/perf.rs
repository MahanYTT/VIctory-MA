//! The VIctory-MA painted performance panel (`Size::Small` compact card and
//! `Size::Medium` full studio telemetry card with 4 rolling 2-minute sparkline
//! graphs), toggled via F3 or F9 (`victory_hle`'s gameinput or [`poll_key`]).
//! Shown from the start with `VICTORY_PERF_OVERLAY` / `VICTORY_PERF_OVERLAY`
//! (`mini`, or `1` or `medium`).
//!
//! Hidden, a present reads one atomic here (and, at most every 50 ms, F3/F9:
//! [`poll_key`]). Shown, each title present records its frame interval for
//! [`super::painted`], and once a second `host` updates lock-free atomic metrics
//! via [`second`]; no lock of the submission path is taken.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The panel's size: off, small or medium.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    Off = 0,
    Small = 1,
    Medium = 2,
}

impl Size {
    pub fn of(n: u32) -> Size {
        match n % 3 {
            1 => Size::Small,
            2 => Size::Medium,
            _ => Size::Off,
        }
    }
}

/// Presses of F3/F9 so far (the size is this modulo 3, [`Size::of`]), with the
/// environment's start size; [`UNREAD`] until the environment was read.
static TOGGLES: AtomicU32 = AtomicU32::new(UNREAD);
const UNREAD: u32 = u32::MAX;

/// [`TOGGLES`], read from the environment the first time.
fn toggles() -> u32 {
    let t = TOGGLES.load(Ordering::Acquire);
    if t != UNREAD {
        return t;
    }
    let val = std::env::var("VICTORY_PERF_OVERLAY")
        .or_else(|_| std::env::var("VICTORY_PERF_OVERLAY"))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let start = match val.as_str() {
        "" | "0" | "off" => Size::Off,
        "mini" | "small" => Size::Small,
        _ => Size::Medium,
    };
    let _ = TOGGLES.compare_exchange(UNREAD, start as u32, Ordering::AcqRel, Ordering::Acquire);
    TOGGLES.load(Ordering::Acquire)
}

/// The panel's size now.
pub fn size() -> Size {
    Size::of(toggles())
}

/// Whether F3/F9 is held, as last seen.
static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// F3/F9 seen held or not (by the title's input or by [`poll_key`]): a press
/// shows the next size.
pub fn key(held: bool) {
    if HELD.swap(held, Ordering::AcqRel) != held && held {
        toggle();
    }
}

/// F3 / F9 read while the game's window has the focus, at most every
/// [`POLL_EVERY_MS`]: the title does not poll its input at every moment (at
/// the start, while it loads), and a press then was lost.
fn poll_key() {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1;
    let last = LAST.load(Ordering::Relaxed);
    if last != 0 && now - last < POLL_EVERY_MS {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    // SAFETY: plain queries of the foreground window and the key's state.
    let ours = unsafe {
        let window = GetForegroundWindow();
        !window.is_invalid() && GetWindowThreadProcessId(window, Some(&mut pid)) != 0 && pid == std::process::id()
    };
    if ours {
        // SAFETY: VK_F3 (0x72) and VK_F9 (0x78) queries via GetAsyncKeyState.
        let f3 = unsafe { GetAsyncKeyState(0x72) } as u16 & 0x8000 != 0;
        // SAFETY: VK_F9 virtual-key query.
        let f9 = unsafe { GetAsyncKeyState(0x78) } as u16 & 0x8000 != 0;
        key(f3 || f9);
    }
}

/// The time between two readings of F3/F9 by [`poll_key`].
const POLL_EVERY_MS: u64 = 50;

/// The next size: small, medium, off, and small again.
pub fn toggle() {
    toggles();
    // Under the sampler's lock, so that a panel being made as it is hidden
    // is not shown after.
    let _sampler = sampler::lock();
    let now = Size::of(TOGGLES.fetch_add(1, Ordering::AcqRel).wrapping_add(1));
    if now == Size::Off {
        super::hide_corner();
    }
    super::painted::sized(now);
}

/// Shows the panel at `size` from now on (the settings menu): as F3/F9 would after enough presses.
pub fn set_size(size: Size) {
    let t = toggles();
    let _sampler = sampler::lock();
    let ahead = (size as u32 + 3 - t % 3) % 3;
    if ahead == 0 {
        return;
    }
    TOGGLES.store(t + ahead, Ordering::Release);
    if size == Size::Off {
        super::hide_corner();
    }
    super::painted::sized(size);
}

/// Swap chain presents so far, on either path (the title's frames, and
/// frame generation's own with them).
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// A swap chain present was made.
pub(crate) fn presented() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// Additional swap chain presents made by a frame generator (such as
/// Streamline DLSS-G) on top of the title's own present.
pub(crate) fn presented_more(count: u64) {
    if count > 0 {
        PRESENTS.fetch_add(count, Ordering::Relaxed);
    }
}

/// The presents counted so far.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn presents() -> u64 {
    PRESENTS.load(Ordering::Relaxed)
}

/// Per-second GPU/submission counters published by `host`'s frame meter.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SecondStats {
    pub busy_pct: Option<f64>,
    pub draws: f64,
    pub dropped: f64,
    pub prepare_ms: f64,
    pub copy_back_ms: f64,
}

static BUSY: AtomicU32 = AtomicU32::new(f32::NAN.to_bits());
static DRAWS: AtomicU32 = AtomicU32::new(0.0f32.to_bits());
static DROPPED: AtomicU32 = AtomicU32::new(0.0f32.to_bits());
static PREPARE_MS: AtomicU32 = AtomicU32::new(0.0f32.to_bits());
static COPY_BACK_MS: AtomicU32 = AtomicU32::new(0.0f32.to_bits());

/// Publishes the frame line's figures of the second just counted (`host`'s meter).
pub(crate) fn second(stats: SecondStats) {
    BUSY.store(
        (stats.busy_pct.unwrap_or(f64::NAN) as f32).to_bits(),
        Ordering::Relaxed,
    );
    DRAWS.store((stats.draws as f32).to_bits(), Ordering::Relaxed);
    DROPPED.store((stats.dropped as f32).to_bits(), Ordering::Relaxed);
    PREPARE_MS.store((stats.prepare_ms as f32).to_bits(), Ordering::Relaxed);
    COPY_BACK_MS.store((stats.copy_back_ms as f32).to_bits(), Ordering::Relaxed);
}

/// Reads the latest `(gpu_busy_pct, draws, dropped, prepare_ms, copy_back_ms)`.
pub(super) fn latest_second() -> (f64, f64, f64, f64, f64) {
    let read = |a: &AtomicU32| f64::from(f32::from_bits(a.load(Ordering::Relaxed)));
    (
        read(&BUSY),
        read(&DRAWS),
        read(&DROPPED),
        read(&PREPARE_MS),
        read(&COPY_BACK_MS),
    )
}

pub(crate) use sampler::frame;

/// Frame times (ms) for the 1% low, 0.1% low, and longest frame. Both
/// panels use the mean duration of the slowest fraction of title frames.
pub(super) fn frame_lows(times: impl ExactSizeIterator<Item = f32>) -> Option<[f32; 3]> {
    let count = times.len();
    if count < 100 {
        return None;
    }
    let mut samples: Vec<_> = times.collect();
    let one = count.div_ceil(100);
    let tenth = count.div_ceil(1000);
    let descending = |a: &f32, b: &f32| b.total_cmp(a);
    samples.select_nth_unstable_by(one - 1, descending);
    let tail = &mut samples[..one];
    tail.sort_unstable_by(descending);
    Some([
        tail.iter().sum::<f32>() / one as f32,
        tail[..tenth].iter().sum::<f32>() / tenth as f32,
        tail[0],
    ])
}

#[cfg(test)]
#[test]
fn frame_lows_match_the_sorted_tail_across_cutoffs_and_ties() {
    for n in [0usize, 99, 100, 101, 200, 999, 1000, 1001, 3600] {
        let mut times: Vec<_> = (0..n).map(|i| (i * 37 % 53 + 5) as f32).collect();
        let got = frame_lows(times.iter().copied());
        if n < 100 {
            assert_eq!(got, None);
            continue;
        }
        times.sort_by(|a, b| b.total_cmp(a));
        let mean = |k: usize| times[..k].iter().sum::<f32>() / k as f32;
        assert_eq!(
            got,
            Some([mean(n.div_ceil(100)), mean(n.div_ceil(1000)), times[0]])
        );
    }
}

mod sampler {
    use std::sync::{Mutex, MutexGuard};

    use super::{Ordering, PRESENTS, Size, toggles};

    static SAMPLER: Mutex<()> = Mutex::new(());

    pub(super) fn lock() -> MutexGuard<'static, ()> {
        SAMPLER.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One of the title's frames reached the host's present (on either path).
    pub(crate) fn frame() {
        super::poll_key();
        let size = Size::of(toggles());
        if size == Size::Off {
            return;
        }
        super::super::painted::frame(PRESENTS.load(Ordering::Relaxed));
    }
}
