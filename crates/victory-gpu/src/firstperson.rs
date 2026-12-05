//! The title's native first-person view toggle (`VICTORY_FIRST_PERSON`, live
//! F1 menu row `FIRST PERSON`, or `F5` in-game).
//!
//! Ported from `gamingwithhomie/larp` PR #86 (`93042a5`, GPL-3.0-or-later).
//!
//! The title's own test for first-person view checks whether the camera view
//! mode equals `2`; its camera selector then picks the first-person camera.
//! While enabled, [`selecting`] holds the view mode at `2` at camera-selector
//! entry (on the title's camera thread). When turned off, the title's original
//! mode is restored cleanly.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const FIRST_PERSON: u32 = 2;

static ON: AtomicBool = AtomicBool::new(false);
static HOOKED: AtomicBool = AtomicBool::new(false);
/// Whether we are actively overriding the title's mode, and what we saved.
static HELD: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicU32 = AtomicU32::new(0);

/// Initialises the first-person toggle from `VICTORY_FIRST_PERSON` at startup.
pub fn init_from_env() {
    let on = std::env::var("VICTORY_FIRST_PERSON")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "on" | "ON" | "true" | "TRUE"));
    set(on);
}

/// Records whether the camera-selector detour was installed for this build.
pub fn mark_hooked(hooked: bool) {
    HOOKED.store(hooked, Ordering::Release);
}

/// Whether the camera-selector detour is active for the running executable.
pub fn hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Sets whether first-person mode is requested (takes effect live on the next
/// camera selection tick).
pub fn set(on: bool) {
    ON.store(on, Ordering::Release);
}

/// Returns whether first-person mode is currently requested.
pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// Flips first-person mode and returns the new state.
pub fn toggle() -> bool {
    let next = !on();
    set(next);
    next
}

/// Called at entry of the title's camera selector on the camera thread: holds
/// `*mode` at `2` while enabled and restores the saved mode when disabled.
///
/// # Safety
/// `mode` must point to the title's readable and writable `u32` view mode
/// field on the thread selecting the camera.
pub unsafe fn selecting(mode: *mut u32) {
    // SAFETY: caller guarantees `mode` points to the live view mode field.
    let now = unsafe { mode.read_unaligned() };
    if on() {
        if now != FIRST_PERSON {
            if !HELD.swap(true, Ordering::Relaxed) {
                SAVED.store(now, Ordering::Relaxed);
            }
            // SAFETY: caller guarantees `mode` is writable on this thread.
            unsafe { mode.write_unaligned(FIRST_PERSON) };
        }
    } else if HELD.swap(false, Ordering::Relaxed) {
        // SAFETY: caller guarantees `mode` is writable on this thread.
        unsafe { mode.write_unaligned(SAVED.load(Ordering::Relaxed)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_first_person_and_restores_titles_mode() {
        set(false);
        HELD.store(false, Ordering::Relaxed);
        SAVED.store(0, Ordering::Relaxed);
        let mut mode = 1u32;
        // SAFETY: local mutable `u32` owned by this test.
        let mut select = || unsafe {
            selecting(&raw mut mode);
            mode
        };
        assert_eq!(select(), 1);
        assert!(toggle());
        assert_eq!(select(), FIRST_PERSON);
        // Second call must keep the saved mode `1`, not overwrite it with `2`.
        assert_eq!(select(), FIRST_PERSON);
        assert!(!toggle());
        assert_eq!(select(), 1);
        assert_eq!(select(), 1);
    }
}
