use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Report,
    Watchdog,
}

pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(
        || match std::env::var("VICTORY_CARD_WAIT").as_deref().map(str::trim) {
            Ok("0" | "off") => Mode::Off,
            Ok("report") => Mode::Report,
            _ => Mode::Watchdog,
        },
    )
}

fn bound() -> Option<Duration> {
    static SECONDS: OnceLock<u64> = OnceLock::new();
    let seconds = *SECONDS.get_or_init(|| {
        std::env::var("VICTORY_CARD_WAIT_BOUND_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(30)
    });
    (seconds != 0).then(|| Duration::from_secs(seconds))
}

fn resume_threshold() -> Duration {
    static SECONDS: OnceLock<u64> = OnceLock::new();
    let seconds = *SECONDS.get_or_init(|| {
        std::env::var("VICTORY_CARD_WAIT_RESUME_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(5)
    });
    Duration::from_secs(seconds)
}

/// Advances the active watchdog accumulator by one 1-second wait slice.
/// Returns `true` when `slice_elapsed` exceeds `resume_threshold` (if non-zero),
/// indicating the host likely went through PC sleep/hibernate so the active
/// watchdog counter is reset to zero rather than firing a false hang.
fn advance_active_elapsed(
    active: &mut Duration,
    slice_elapsed: Duration,
    resume_threshold: Duration,
) -> bool {
    if !resume_threshold.is_zero() && slice_elapsed > resume_threshold {
        *active = Duration::ZERO;
        return true;
    }
    *active = active.saturating_add(slice_elapsed);
    false
}

/// Waits in one-second slices so removal and a stuck GPU are recognized
/// before the title's own watchdog times out, resetting active elapsed time
/// when a single 1-second slice spans a PC suspend/resume jump.
pub(super) fn wait(event: HANDLE, what: &str, on_slow: impl FnOnce()) {
    let mode = mode();
    let start = Instant::now();
    let bound = bound();
    let resume = resume_threshold();
    let mut active_elapsed = Duration::ZERO;
    let mut on_slow = Some(on_slow);
    loop {
        let slice = if mode == Mode::Watchdog {
            1000
        } else {
            INFINITE
        };
        let slice_start = Instant::now();
        // SAFETY: the caller owns this event for the duration of the wait.
        let result = unsafe { WaitForSingleObject(event, slice) };
        let slice_elapsed = slice_start.elapsed();
        if result == WAIT_OBJECT_0 {
            let elapsed = if mode == Mode::Watchdog {
                if advance_active_elapsed(&mut active_elapsed, slice_elapsed, resume) {
                    tracing::info!(
                        what,
                        slice_s = slice_elapsed.as_secs(),
                        "PC suspend/resume detected; resetting card wait watchdog"
                    );
                }
                active_elapsed
            } else {
                start.elapsed()
            };
            if elapsed >= Duration::from_secs(1) {
                tracing::warn!(what, ms = elapsed.as_millis() as u64, "card wait ended");
            }
            return;
        }
        if result != WAIT_TIMEOUT {
            super::fail(format_args!(
                "card wait for {what} failed ({:#x})",
                result.0
            ));
        }
        // SAFETY: a plain query on the live device.
        if let Some(host) = super::host()
            && unsafe { host.device.GetDeviceRemovedReason() }.is_err()
        {
            super::fail(format_args!(
                "host GPU device removed while waiting for {what}"
            ));
        }
        if advance_active_elapsed(&mut active_elapsed, slice_elapsed, resume) {
            tracing::info!(
                what,
                slice_s = slice_elapsed.as_secs(),
                "PC suspend/resume detected; resetting card wait watchdog"
            );
            continue;
        }
        if bound.is_some_and(|bound| active_elapsed >= bound) {
            let context = format!(
                "card wait for {what} exceeded VICTORY_CARD_WAIT_BOUND_S after {} s, submissions started {}, finished {}",
                active_elapsed.as_secs(),
                super::started(),
                super::finished(),
            );
            crate::stall::say(&context);
            super::fail(format_args!("{context}"));
        }
        if active_elapsed >= Duration::from_secs(5)
            && let Some(on_slow) = on_slow.take()
        {
            on_slow();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::advance_active_elapsed;
    use std::time::Duration;

    #[test]
    fn active_elapsed_accumulates_slices_and_resets_on_suspend_jump() {
        let resume = Duration::from_secs(5);
        let mut active = Duration::ZERO;
        assert!(!advance_active_elapsed(&mut active, Duration::from_secs(1), resume));
        assert!(!advance_active_elapsed(&mut active, Duration::from_secs(2), resume));
        assert_eq!(active, Duration::from_secs(3));
        // Exactly at the threshold does not reset; strictly greater triggers resume detection.
        assert!(!advance_active_elapsed(&mut active, Duration::from_secs(5), resume));
        assert_eq!(active, Duration::from_secs(8));
        // A 45-second slice indicates host sleep/resume and resets active time.
        assert!(advance_active_elapsed(&mut active, Duration::from_secs(45), resume));
        assert_eq!(active, Duration::ZERO);
        assert!(!advance_active_elapsed(&mut active, Duration::from_secs(1), resume));
        assert_eq!(active, Duration::from_secs(1));
    }

    #[test]
    fn zero_resume_threshold_disables_suspend_reset() {
        let mut active = Duration::from_secs(4);
        assert!(!advance_active_elapsed(&mut active, Duration::from_secs(60), Duration::ZERO));
        assert_eq!(active, Duration::from_secs(64));
    }
}
