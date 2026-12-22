//! Platform integration for Windows (focus) and Linux (X11/Wayland/Proton).
//!
//! - Applies rounded DWM frame corners & crisp optical border on Windows 11.
//! - Spawns `victory.exe` directly on Windows or via `umu-run` / Wine on Linux.
//! - Checks single-instance guard safely.

use deck_core::{DeckConfig, DeckError};
use raw_window_handle::WindowHandle;
use std::path::Path;
use std::process::{Command, Stdio};

/// Applies native rounded corners + subtle optical hairline border on Windows 11.
/// Returns `true` if native hardware DWM rounding was applied (so the UI shell
/// should not draw a competing larger software border radius).
pub fn style_frameless_window(_handle: WindowHandle<'_>, _maximized: bool) -> bool {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::RawWindowHandle;
        use windows_sys::Win32::Graphics::Dwm::{
            DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
            DWMWCP_DONOTROUND, DWMWCP_ROUND, DwmSetWindowAttribute,
        };

        if let RawWindowHandle::Win32(win) = _handle.as_raw() {
            let hwnd = win.hwnd.get() as *mut std::ffi::c_void;
            let pref: DWM_WINDOW_CORNER_PREFERENCE = if _maximized {
                DWMWCP_DONOTROUND
            } else {
                DWMWCP_ROUND
            };
            // Subtle pistachio-charcoal bezel (#2B352D in BGR COLORREF: 0x002D352B)
            let border_color: u32 = if _maximized { 0xFFFF_FFFE } else { 0x002D_352B };
            // SAFETY: Valid Win32 HWND returned from winit/iced during live window lifetime.
            let hr = unsafe {
                let hr1 = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &pref as *const _ as *const _,
                    std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR as u32,
                    &border_color as *const _ as *const _,
                    std::mem::size_of::<u32>() as u32,
                );
                hr1
            };
            return hr >= 0;
        }
    }
    false
}

/// Builds and spawns `victory.exe` with the user's selected settings.
/// Returns the live child handle so RPC switches cleanly between Launcher and Playing.
pub fn launch_victory(exe: &Path, cfg: &DeckConfig) -> Result<std::process::Child, DeckError> {
    if !exe.is_file() {
        return Err(DeckError::Process(format!(
            "{} not found yet. Open Downloads first.",
            exe.display()
        )));
    }

    let mut args = vec!["play".to_string()];
    if cfg.console == deck_core::ConsoleProfile::SeriesS {
        args.push("--series-s".into());
    }
    args.push("--res".into());
    args.push(format!("{}x{}", cfg.output_width, cfg.output_height));
    args.push("--upscaler".into());
    args.push(cfg.upscaler.ini_value().into());
    if cfg.frame_gen_mult > 1 {
        args.push("--framegen".into());
        args.push(format!("{}x", cfg.frame_gen_mult));
    }
    if !cfg.use_vise {
        args.push("--no-vise".into());
    }
    if !cfg.auto_runtimes {
        args.push("--no-auto-fetch".into());
    }

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new(exe);
        c.args(&args);
        c
    };

    #[cfg(target_os = "linux")]
    let mut cmd = {
        let runner = cfg
            .proton_path
            .as_ref()
            .filter(|p| p.is_file())
            .cloned()
            .or_else(|| which_bin("umu-run"))
            .or_else(|| which_bin("wine"))
            .ok_or_else(|| DeckError::Process("Install umu-run, Proton, or Wine on Linux".into()))?;
        let mut c = Command::new(runner);
        c.arg(exe);
        c.args(&args);
        if let Some(ref prefix) = cfg.wine_prefix {
            c.env("WINEPREFIX", prefix);
        }
        c
    };

    if let Some(ref game_dir) = cfg.game_dir {
        cmd.current_dir(game_dir);
        cmd.env("VICTORY_GAME_DIR", game_dir);
    }
    for (k, v) in &cfg.env_overrides {
        if !k.trim().is_empty() {
            cmd.env(k.trim(), v);
        }
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| DeckError::Process(e.to_string()))
}

/// Runs `victory.exe nv-profile --mb 2048` only when the user explicitly clicks Fix.
pub fn run_nv_heap_fix(exe: &Path) -> Result<(), DeckError> {
    if !exe.is_file() {
        return Err(DeckError::Process("Download victory.exe first.".into()));
    }
    Command::new(exe)
        .args(["nv-profile", "--mb", "2048"])
        .spawn()
        .map_err(|e| DeckError::Process(e.to_string()))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn which_bin(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}
