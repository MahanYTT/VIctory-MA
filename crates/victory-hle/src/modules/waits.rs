//! The title's `Sleep`, passed to the host with the call's place in the
//! title noted for the frame's waits (`victory_gpu::framewaits`): its
//! polls sleep where its render thread ends a frame and where one of its
//! pools has run out, and only the place tells those apart.
#![allow(non_snake_case)]

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimerEx,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

use super::apu::workers;
use crate::{HleModule, hle_export, runtime};

fn hires_sleep_flag(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_none_or(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// `VICTORY_HIRES_SLEEP` (default on; `0` disables): service title `Sleep(1..=2)`
/// calls with a per-thread high-resolution waitable timer instead of coarse
/// timer-tick `Sleep`.
fn hires_sleep() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = hires_sleep_flag(std::env::var("VICTORY_HIRES_SLEEP").ok().as_deref());
        tracing::info!(
            on,
            "waits: high-resolution waitable timer for Sleep(1..=2) (VICTORY_HIRES_SLEEP)"
        );
        on
    })
}

fn open_hires_timer() -> Option<OwnedHandle> {
    // SAFETY: unnamed auto-reset high-resolution waitable timer with default
    // security attributes; handle ownership is transferred to `OwnedHandle`.
    let raw = unsafe {
        CreateWaitableTimerExW(
            std::ptr::null(),
            std::ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        )
    };
    if raw.is_null() {
        return None;
    }
    // SAFETY: fresh valid handle owned exclusively by this thread's TLS slot.
    Some(unsafe { OwnedHandle::from_raw_handle(raw) })
}

thread_local! {
    static HIRES_TIMER: Option<OwnedHandle> = open_hires_timer();
}

/// Sleeps for `ms` milliseconds using the calling thread's high-resolution
/// waitable timer. Returns `false` if timer creation, arming, or waiting fails
/// so the caller can fall back to `Sleep(ms)`.
fn hires_sleep_ms(ms: u32) -> bool {
    let due = -i64::from(ms) * 10_000;
    HIRES_TIMER
        .try_with(|timer| {
            let Some(timer) = timer else {
                return false;
            };
            let handle = timer.as_raw_handle();
            // SAFETY: thread-private live timer handle; `due` is copied synchronously
            // by `SetWaitableTimerEx`, and `WaitForSingleObject` blocks until signalled.
            unsafe {
                if SetWaitableTimerEx(
                    handle,
                    &due,
                    0,
                    None,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                ) == 0
                {
                    return false;
                }
                WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0
            }
        })
        .unwrap_or(false)
}

/// `Sleep(ms)`: the return address is the place, and it is on the stack
/// only here, before any frame of ours.
#[unsafe(naked)]
extern "system" fn Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from::<false>)
}

// Choose the entry point when registering imports. Regular Sleep calls
// have no audio bookkeeping, TLS lookups or extra timing checks.
#[unsafe(naked)]
extern "system" fn timed_Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {from}", from = sym sleep_from::<true>)
}

/// `Sleep(ms)` called from `caller`.
extern "system" fn sleep_from<const TIMED: bool>(ms: u32, caller: usize) {
    // An offset past the image's end is a caller above the title, and
    // reads as one.
    let place = runtime::main_image()
        .and_then(|base| caller.checked_sub(base))
        .unwrap_or(0);
    let sleep = || {
        if !TIMED && hires_sleep() && matches!(ms, 1..=2) && hires_sleep_ms(ms) {
            return;
        }
        // SAFETY: plain wait.
        unsafe { windows_sys::Win32::System::Threading::Sleep(ms) };
    };
    victory_gpu::framewaits::title_sleep(place, ms, || {
        if TIMED {
            workers::timed_sleep(place, ms, sleep);
        } else {
            sleep();
        }
    });
}

pub(crate) fn module() -> HleModule {
    let mut export = hle_export!(Sleep);
    if workers::timing_enabled() {
        export.address = timed_Sleep as *const () as usize;
    }
    HleModule {
        name: "waits",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
        exports: vec![export],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn hires_sleep_switch_defaults_on_and_disables_on_zero() {
        assert!(hires_sleep_flag(None));
        assert!(hires_sleep_flag(Some("1")));
        assert!(hires_sleep_flag(Some("true")));
        assert!(!hires_sleep_flag(Some("0")));
        assert!(!hires_sleep_flag(Some(" 0 ")));
        assert!(!hires_sleep_flag(Some("off")));
        assert!(!hires_sleep_flag(Some("false")));
    }

    #[test]
    fn hires_waitable_timer_services_short_sleeps() {
        for ms in [1u32, 2] {
            let start = Instant::now();
            assert!(hires_sleep_ms(ms), "high-resolution waitable timer should arm and complete");
            let elapsed = start.elapsed();
            assert!(
                elapsed >= Duration::from_micros(500) && elapsed < Duration::from_secs(1),
                "unexpected wait duration {elapsed:?} for {ms} ms"
            );
        }
    }
}
