//! The priority of the layer's own frame threads (`helpers_raised`).
//!
//! The threads a frame waits for (the relay and its helper, the lander, the
//! value watcher, the shadow refresh workers, the texture thread, the
//! pacer) run above normal, ahead of the title's threads and of the
//! layer's list translators. On a six-core processor the title's threads
//! and the translating lists kept every core busy and the submitting thread
//! stood waiting for helpers that were not running (8.6 -> 9.6 fps on 6 cores;
//! refreshes 23.1 -> 17.6 ms/frame; waiting for heaps 6.2 -> 2.5 ms).
//!
//! `VICTORY_HELPERS_RAISED` (on unless `0`) turns it on; `VICTORY_HELPER_PRIORITY=<n>`
//! (-2 to 2, default 1, above normal) is the priority they are raised to.
//! Read once, at the first frame thread.

use std::ffi::OsStr;
use std::sync::OnceLock;

/// The priority a frame thread is raised to, or `None` to leave it as made.
fn raised_priority(raised: bool, number: Option<i32>) -> Option<i32> {
    const ABOVE_NORMAL: i32 = 1;
    raised.then(|| number.unwrap_or(ABOVE_NORMAL))
}

/// `VICTORY_HELPER_PRIORITY`: a number, clamped to -2..=2; anything else is none.
fn parse_number(value: Option<&OsStr>) -> Option<i32> {
    value?.to_str()?.trim().parse::<i32>().ok().map(|n| n.clamp(-2, 2))
}

fn wanted() -> Option<i32> {
    static WANTED: OnceLock<Option<i32>> = OnceLock::new();
    *WANTED.get_or_init(|| {
        let raised = !std::env::var_os("VICTORY_HELPERS_RAISED").is_some_and(|v| v.to_string_lossy().trim() == "0");
        let number = parse_number(std::env::var_os("VICTORY_HELPER_PRIORITY").as_deref());
        let priority = raised_priority(raised, number);
        if let Some(priority) = priority {
            tracing::info!(priority, "frame threads run raised (VICTORY_HELPERS_RAISED=0: as made)");
        }
        priority
    })
}

/// Raises the calling thread, a frame thread, to the wanted priority.
pub(crate) fn raise_current() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
        if let Some(priority) = wanted() {
            // SAFETY: this thread's own priority.
            unsafe { SetThreadPriority(GetCurrentThread(), priority) };
        }
    }
    #[cfg(not(windows))]
    let _ = wanted();
}

#[cfg(test)]
mod tests {
    use super::{parse_number, raised_priority};
    use std::ffi::OsStr;

    #[test]
    fn raised_is_above_normal_unless_a_number_is_given() {
        assert_eq!(raised_priority(true, None), Some(1));
        assert_eq!(raised_priority(true, Some(-1)), Some(-1));
        assert_eq!(raised_priority(false, Some(2)), None);
        assert_eq!(raised_priority(false, None), None);
    }

    #[test]
    fn the_number_is_clamped_and_must_be_a_number() {
        let n = |v: &str| parse_number(Some(OsStr::new(v)));
        assert_eq!(parse_number(None), None);
        assert_eq!(n(" 2 "), Some(2));
        assert_eq!(n("9"), Some(2));
        assert_eq!(n("-9"), Some(-2));
        assert_eq!(n("high"), None);
    }
}
