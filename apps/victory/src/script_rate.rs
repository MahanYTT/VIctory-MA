//! Frame rate reported to title scripts (`VICTORY_SCRIPT_RATE`, default on).
//!
//! Title scripts query the target frame rate at `title+0x3E87E6E` (which calls
//! `title+0x3EAF5D0`). On console that value is 30, 40, or 60; when running
//! uncapped on PC the engine configures 1,000 FPS, causing frame-counted waits
//! in missions to wait ~16x too long. When uncapped (`> 300`), report 60 FPS
//! to scripts while leaving the engine's actual frame-rate target untouched.
//! Explicit frame-rate limits (`<= 300`) are passed through verbatim.
//!
//! `VICTORY_SCRIPT_RATE=0` disables the hook.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use crate::patch_util::{env_enabled_by_default, holds, is_retail_1021, within};

const SWITCH: &str = "VICTORY_SCRIPT_RATE";

/// Call site inside the script frame-rate query command.
const ASK_AT: usize = 0x3E8_7E6E;
const ASK_CALL: [u8; 5] = [0xE8, 0x5D, 0x77, 0x02, 0x00];
const ASK_BYTES: [u8; 14] = [
    0xE8, 0x5D, 0x77, 0x02, 0x00, 0x48, 0x8B, 0x4E, 0x08, 0x48, 0x98, 0x48, 0x89, 0x01,
];
/// Title function returning the configured frame-rate target.
const RATE_RVA: usize = 0x3EA_F5D0;
const FASTEST_CONSOLE_MODE: i32 = 60;
const HIGHEST_EXPLICIT_LIMIT: i32 = 300;

static ORIG_RATE: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn script_reported_fps(asked: i32) -> i32 {
    if asked > HIGHEST_EXPLICIT_LIMIT { FASTEST_CONSOLE_MODE } else { asked }
}

unsafe extern "system" fn rate_hook() -> i32 {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    // SAFETY: `ORIG_RATE` is populated with the verified target of `ASK_CALL`
    // before the call site is patched; it takes no arguments and returns `i32`.
    let asked = unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn() -> i32>(ORIG_RATE.load(Relaxed))()
    };
    let told = script_reported_fps(asked);
    if !LOGGED.swap(true, Relaxed) {
        tracing::info!(
            told,
            asked,
            "script rate: reporting {told} FPS to title scripts (engine target {asked}, {SWITCH}=0 restores raw)"
        );
    }
    told
}

/// # Safety
/// `base` is the mapped retail `1.0.2.1` title image of `image_size` bytes and
/// no title thread is running yet.
#[cfg(windows)]
unsafe fn place(base: usize, image_size: usize) -> Result<(), String> {
    if !within(image_size, ASK_AT, ASK_BYTES.len()) || !within(image_size, RATE_RVA, 4) {
        return Err("image too small for script rate site".into());
    }
    // SAFETY: range verified inside the mapped image above.
    if unsafe { !holds(base, image_size, ASK_AT, &ASK_BYTES) } {
        return Err(format!("byte mismatch at title+{ASK_AT:#x}"));
    }
    ORIG_RATE.store(base + RATE_RVA, Relaxed);
    // SAFETY: verified direct call site in the mapped image; no title thread runs yet.
    unsafe { victory_loader::call_site(base + ASK_AT, &ASK_CALL, rate_hook as *const () as usize) }
        .map_err(|e| e.to_string())
}

/// Installs the script frame-rate cap on retail `1.0.2.1`. Call once before title start.
pub fn install(blake3_hex: &str, base: usize, image_size: usize) {
    if !env_enabled_by_default(SWITCH) {
        tracing::info!("title patch: script frame rate off ({SWITCH}=0)");
        return;
    }
    if !is_retail_1021(blake3_hex) {
        return;
    }
    #[cfg(windows)]
    // SAFETY: verified retail image mapped at `base`, before title execution.
    match unsafe { place(base, image_size) } {
        Ok(()) => tracing::info!("title patch: script frame rate cap installed at title+{ASK_AT:#x}"),
        Err(why) => tracing::warn!("title patch: script frame rate cap skipped: {why}"),
    }
    #[cfg(not(windows))]
    let _ = (base, image_size);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_displacement_targets_rate_function() {
        let disp = i32::from_le_bytes(ASK_CALL[1..].try_into().unwrap());
        assert_eq!((ASK_AT + 5).wrapping_add_signed(disp as isize), RATE_RVA);
        assert_eq!(&ASK_BYTES[..5], &ASK_CALL);
    }

    #[test]
    fn uncapped_reports_60_and_explicit_limits_pass_through() {
        assert_eq!(script_reported_fps(1000), 60);
        assert_eq!(script_reported_fps(301), 60);
        assert_eq!(script_reported_fps(300), 300);
        assert_eq!(script_reported_fps(120), 120);
        assert_eq!(script_reported_fps(60), 60);
        assert_eq!(script_reported_fps(30), 30);
    }
}
