//! Platform integration for Windows (focus) and Linux (X11/Wayland/Proton).
//!
//! - Applies rounded DWM frame corners & crisp optical border on Windows 11.
//! - Spawns `victory.exe play ...` directly on Windows or via `umu-run` / Wine on Linux.
//! - Elevates `victory.exe nv-profile --mb 2048` cleanly via UAC `runas` on Windows.

use deck_core::{ConsoleProfile, DeckConfig, DeckError};
use raw_window_handle::WindowHandle;
use std::path::Path;
use std::process::{Command, Stdio};

/// Applies native rounded corners + subtle optical hairline border on Windows 11.
/// Returns `true` if native hardware DWM rounding was applied (so the UI shell
/// should not draw a competing larger software border radius).
///
/// `_edge` is the bezel colour (sRGB, `0.0..=1.0`), so a light palette is not
/// framed in the dark one's charcoal.
pub fn style_frameless_window(_handle: WindowHandle<'_>, _maximized: bool, _edge: [f32; 3]) -> bool {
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
            // COLORREF is 0x00BBGGRR; 0xFFFFFFFE is DWMWA_COLOR_NONE.
            let [r, g, b] = _edge.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u32);
            let border_color: u32 = if _maximized { 0xFFFF_FFFE } else { b << 16 | g << 8 | r };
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

/// A window's client area in 96-DPI units, and whether it is maximized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowMetrics {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

/// Measures the window behind `_handle`, asking Windows itself.
///
/// The toolkit reports sizes divided by the interface scale in force when the
/// event was made. Deriving the next scale from those feeds back on itself.
pub fn measure_window(_handle: WindowHandle<'_>) -> Option<WindowMetrics> {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::RawWindowHandle;
        use std::ffi::c_void;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetClientRect(hwnd: *mut c_void, rect: *mut [i32; 4]) -> i32;
            fn GetDpiForWindow(hwnd: *mut c_void) -> u32;
            fn IsZoomed(hwnd: *mut c_void) -> i32;
        }
        let RawWindowHandle::Win32(win) = _handle.as_raw() else {
            return None;
        };
        let hwnd = win.hwnd.get() as *mut c_void;
        let mut rect = [0i32; 4];
        // SAFETY: `hwnd` is the live window the toolkit lent for this call and
        // `rect` is a writable RECT (four `i32`: left, top, right, bottom).
        let (ok, dpi, zoomed) =
            unsafe { (GetClientRect(hwnd, &raw mut rect), GetDpiForWindow(hwnd), IsZoomed(hwnd)) };
        // A minimized window has an empty client area, which measures nothing.
        if ok == 0 || dpi == 0 || rect[2] <= rect[0] || rect[3] <= rect[1] {
            return None;
        }
        let unit = 96.0 / dpi as f32;
        Some(WindowMetrics {
            width: (rect[2] - rect[0]) as f32 * unit,
            height: (rect[3] - rect[1]) as f32 * unit,
            maximized: zoomed != 0,
        })
    }
    #[cfg(not(target_os = "windows"))]
    None
}

/// Builds and spawns `victory.exe play ...` with the user's selected settings.
/// Graphics knobs live in `<title>/settings.ini` and `menu_style.ini` so the
/// in-game F10 menu stays unlocked and live-editable; CLI-only / env-backed
/// options are forwarded explicitly.
pub fn launch_victory(exe: &Path, cfg: &DeckConfig) -> Result<std::process::Child, DeckError> {
    if !exe.is_file() {
        return Err(DeckError::Process(format!(
            "{} not found yet. Open Updates first.",
            exe.display()
        )));
    }

    let use_native = extra_trimmed(cfg, "renderer")
        .is_some_and(|v| v.eq_ignore_ascii_case("native"));

    let mut args = if use_native {
        let mut a = vec!["native".to_string(), "play".to_string()];
        if let Some(ref game_dir) = cfg.game_dir {
            a.push(game_dir.to_string_lossy().into_owned());
        }
        a.push("--hosted".into());
        let res = format!("{}x{}", cfg.output_width, cfg.output_height);
        if matches!(
            res.as_str(),
            "1280x720" | "1664x936" | "1920x1080" | "2560x1440" | "3840x2160"
        ) {
            a.push("--resolution".into());
            a.push(res);
        }
        let wants_nv = cfg.upscaler == deck_core::Upscaler::Dlss
            || extra_trimmed(cfg, "frame_generator")
                .is_some_and(|v| v.eq_ignore_ascii_case("dlss"));
        if wants_nv {
            a.push("--nvidia".into());
        }
        a
    } else {
        let mut a = vec!["play".to_string()];
        if let Some(ref game_dir) = cfg.game_dir {
            a.push(game_dir.to_string_lossy().into_owned());
        }
        if cfg.console == ConsoleProfile::Ps5Pro {
            a.push("--console".into());
            a.push("ps5-pro".into());
        }
        // Never pass `--framegen 6x`: engine settings cap frame generation at 4x
        // (handled via `settings.ini` so F10 stays live-editable).
        if let Some(mb) = extra_positive_u64(cfg, "cardBudget") {
            a.push("--card-budget".into());
            a.push(mb.to_string());
        }
        if let Some(mb) = extra_positive_u64(cfg, "streamBudget") {
            a.push("--stream-budget".into());
            a.push(mb.to_string());
        }
        if !cfg.use_vise {
            a.push("--no-vise".into());
        }
        if !cfg.auto_runtimes {
            a.push("--no-auto-fetch".into());
        }
        a
    };
    let _ = &mut args;

    #[cfg(target_os = "windows")]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new(exe);
        c.args(&args);
        // CREATE_NO_WINDOW keeps default GUI launches free of a stray console window,
        // while Native (Beta) keeps console output visible for first-run shader-pack prep.
        if !use_native {
            c.creation_flags(0x0800_0000);
        }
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
    if let Some(ref data_dir) = cfg.data_dir {
        cmd.env("VICTORY_DATA_DIR", data_dir);
    }
    if let Some(ref cache_dir) = cfg.cache_dir {
        cmd.env("VICTORY_CACHE_DIR", cache_dir);
        if use_native {
            cmd.env("VICTORY_NATIVE_ROOT", cache_dir.join("native"));
        }
    }
    if use_native {
        cmd.env(
            "VICTORY_NATIVE_AUTO_FETCH",
            if cfg.auto_runtimes { "1" } else { "0" },
        );
    }
    if let Some(ref bindings) = cfg.bindings_path {
        cmd.env("VICTORY_MNK_BINDINGS", bindings);
    }

    apply_backed_env(&mut cmd, cfg);

    for (k, v) in &cfg.env_overrides {
        if !k.trim().is_empty() {
            cmd.env(k.trim(), v);
        }
    }

    if !use_native {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    cmd.spawn()
        .map_err(|e| DeckError::Process(e.to_string()))
}

fn extra_trimmed<'a>(cfg: &'a DeckConfig, key: &str) -> Option<&'a str> {
    cfg.extra_ini
        .get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

fn extra_positive_u64(cfg: &DeckConfig, key: &str) -> Option<u64> {
    extra_trimmed(cfg, key)?
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
}

fn is_on(val: &str) -> bool {
    matches!(val.to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
}

fn is_off(val: &str) -> bool {
    matches!(val.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
}

fn is_auto(val: &str) -> bool {
    matches!(val.to_ascii_lowercase().as_str(), "auto" | "default")
}

fn map_dlss_int8(val: &str) -> Option<String> {
    let lower = val.trim().to_ascii_lowercase();
    if is_auto(&lower) || lower.is_empty() {
        return None;
    }
    if is_off(&lower) {
        return Some("off".into());
    }
    if is_on(&lower) {
        return Some("auto-precision".into());
    }
    match lower.as_str() {
        "auto-precision" | "auto-int8" | "auto-performance" | "auto-perf" | "m-int8"
        | "preset-m-precision" | "m-perf" | "preset-m-performance" | "l-int8"
        | "preset-l-precision" | "l-perf" | "preset-l-performance" => Some(lower),
        _ => None,
    }
}

fn map_trigger_strength(val: &str) -> Option<&'static str> {
    let lower = val.trim().to_ascii_lowercase();
    if lower.is_empty() || is_auto(&lower) {
        return None;
    }
    match lower.as_str() {
        "off" | "0" | "false" | "none" => Some("off"),
        "weak" | "low" => Some("weak"),
        "medium" | "mid" => Some("medium"),
        "strong" | "high" => Some("strong"),
        _ => {
            let pct = lower.trim_end_matches('%').parse::<u32>().ok()?;
            Some(match pct {
                0 => "off",
                1..=40 => "weak",
                41..=75 => "medium",
                _ => "strong",
            })
        }
    }
}

fn map_perf_overlay(val: &str) -> Option<&'static str> {
    match val.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some("off"),
        "1" | "mini" | "small" | "on" | "true" | "yes" => Some("small"),
        "2" | "medium" | "full" => Some("medium"),
        _ => None,
    }
}

fn apply_backed_env(cmd: &mut Command, cfg: &DeckConfig) {
    if extra_trimmed(cfg, "vsync").is_some_and(is_on) {
        cmd.env("VICTORY_VSYNC", "1");
    }
    if extra_trimmed(cfg, "allowTearing").is_some_and(is_off) {
        cmd.env("VICTORY_NO_TEARING", "1");
    }
    if extra_trimmed(cfg, "ultrawide").is_some_and(is_on) {
        cmd.env("VICTORY_ULTRAWIDE", "1");
    }
    if cfg.weather_fix {
        cmd.env("VICTORY_WEATHER_FIX", "1");
    }
    if let Some(lang) = extra_trimmed(cfg, "gameLanguage").filter(|v| !is_auto(v)) {
        cmd.env("VICTORY_GAME_LANGUAGE", lang);
    }
    if extra_trimmed(cfg, "ultimateEdition").is_some_and(is_on) {
        cmd.env("VICTORY_OWNED", "9PN4LLBR8RCH");
    }
    if let Some(prompts) = extra_trimmed(cfg, "prompts").filter(|v| !is_auto(v)) {
        cmd.env("VICTORY_PROMPTS", prompts.to_ascii_lowercase());
    }
    if let Some(preset) = extra_trimmed(cfg, "dlssPreset").filter(|v| !is_auto(v)) {
        cmd.env("VICTORY_DLSS_PRESET", preset);
    }
    if let Some(mode) = extra_trimmed(cfg, "dlssInt8").and_then(map_dlss_int8) {
        cmd.env("VICTORY_DLSS_INT8", mode);
    }
    if let Some(val) = extra_trimmed(cfg, "asyncCompute") {
        if is_on(val) {
            cmd.env("VICTORY_ASYNC_COMPUTE", "1");
        } else if is_off(val) {
            cmd.env("VICTORY_ASYNC_COMPUTE", "0");
        }
    }
    if let Some(workers) = extra_trimmed(cfg, "subrenderWorkers")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n >= 5)
    {
        cmd.env("VICTORY_SUBRENDER_WORKERS", workers.to_string());
    }
    if extra_trimmed(cfg, "lazyPipelines").is_some_and(is_on) {
        cmd.env("VICTORY_LAZY_PIPELINES", "1");
    }
    if extra_trimmed(cfg, "gpuCrashDiagnostics").is_some_and(is_on) {
        cmd.env("VICTORY_D3D12_DRED", "1");
    }
    if let Some(mb) = extra_positive_u64(cfg, "keptMipsMb") {
        cmd.env("VICTORY_KEPT_MIPS_MB", mb.to_string());
    }
    if let Some(bias) = extra_trimmed(cfg, "mipBias") {
        let lower = bias.to_ascii_lowercase();
        if lower == "auto" || lower == "auto-soft" {
            cmd.env("VICTORY_MIP_BIAS", lower);
        } else if let Ok(v) = bias.parse::<f32>()
            && v.is_finite()
            && v != 0.0
        {
            cmd.env("VICTORY_MIP_BIAS", bias);
        }
    }
    if let Some(gb) = extra_positive_u64(cfg, "dstorageCacheGb") {
        cmd.env("VICTORY_DSTORAGE_CACHE_GB", gb.to_string());
    }
    if extra_trimmed(cfg, "hidePipelineBanner").is_some_and(is_on) {
        cmd.env("VICTORY_HIDE_PIPELINE_BANNER", "1");
    }
    if let Some(ds) = extra_trimmed(cfg, "dsInput") {
        let lower = ds.to_ascii_lowercase();
        if is_off(&lower) {
            cmd.env("VICTORY_DUALSENSE", "0");
        } else if lower == "native" {
            cmd.env("VICTORY_DUALSENSE", "native");
        } else if lower == "sdl" {
            cmd.env("VICTORY_DS_SDL", "1");
        } else if is_on(&lower) || lower == "both" {
            cmd.env("VICTORY_DUALSENSE", "1");
        }
    }
    if extra_trimmed(cfg, "dsSdl").is_some_and(is_on) {
        cmd.env("VICTORY_DS_SDL", "1");
    }
    if let Some(triggers) = extra_trimmed(cfg, "dsTriggers") {
        if is_off(triggers) {
            cmd.env("VICTORY_DS_TRIGGERS", "0");
        } else if is_on(triggers) {
            cmd.env("VICTORY_DS_TRIGGERS", "1");
        } else if matches!(triggers, "2" | "3") {
            cmd.env("VICTORY_DS_TRIGGERS", triggers);
        }
    }
    if let Some(strength) = extra_trimmed(cfg, "dsTriggerStrength").and_then(map_trigger_strength) {
        cmd.env("VICTORY_DS_TRIGGER_STRENGTH", strength);
    }
    if let Some(haptics) = extra_trimmed(cfg, "dsHaptics") {
        if is_off(haptics) {
            cmd.env("VICTORY_DS_HAPTICS", "0");
        } else if is_on(haptics) {
            cmd.env("VICTORY_DS_HAPTICS", "1");
        }
    }
    if let Some(lb) = extra_trimmed(cfg, "dsLightbar") {
        cmd.env("VICTORY_DS_LIGHTBAR", lb);
    } else if cfg.dualsense_color != [155, 240, 106] {
        let [r, g, b] = cfg.dualsense_color;
        cmd.env("VICTORY_DS_LIGHTBAR", format!("#{r:02x}{g:02x}{b:02x}"));
    }
    if let Some(ref unlocker) = cfg.mfg_unlocker_path
        && unlocker.is_file()
    {
        cmd.env("VICTORY_MFG_UNLOCKER", unlocker);
    }
    if let Some(ref replace_dir) = cfg.shader_replace_dir
        && replace_dir.is_dir()
    {
        cmd.env("VICTORY_SHADER_REPLACE", replace_dir);
    }
    if let Some(overlay) = extra_trimmed(cfg, "perfOverlay").and_then(map_perf_overlay) {
        cmd.env("VICTORY_PERF_OVERLAY", overlay);
    }
    if !cfg.rpc_discord_enabled {
        cmd.env("VICTORY_DISCORD_RPC", "0");
    }
    if !cfg.rpc_show_buttons {
        cmd.env("VICTORY_DISCORD_BUTTONS", "0");
    }
    let app_id = cfg.rpc_discord_app_id.trim();
    if !app_id.is_empty() {
        cmd.env("VICTORY_DISCORD_APP_ID", app_id);
    }
}

/// Runs `victory.exe nv-profile --mb 2048 --allow-existing-profile` elevated via UAC,
/// waits up to 30 seconds for completion, and maps exit codes 1/2/3 to clear errors.
pub fn run_nv_heap_fix(exe: &Path) -> Result<(), DeckError> {
    if !exe.is_file() {
        return Err(DeckError::Process("Download victory.exe first.".into()));
    }
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

        #[repr(C)]
        #[allow(non_snake_case)]
        struct ShellExecuteInfoW {
            cbSize: u32,
            fMask: u32,
            hwnd: *mut c_void,
            lpVerb: *const u16,
            lpFile: *const u16,
            lpParameters: *const u16,
            lpDirectory: *const u16,
            nShow: i32,
            hInstApp: *mut c_void,
            lpIDList: *mut c_void,
            lpClass: *const u16,
            hkeyClass: *mut c_void,
            dwHotKey: u32,
            hIconOrMonitor: *mut c_void,
            hProcess: *mut c_void,
        }
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
        }
        const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let verb = wide("runas");
        let file = wide(&exe.to_string_lossy());
        let params = wide("nv-profile --mb 2048 --allow-existing-profile");
        let mut info = ShellExecuteInfoW {
            cbSize: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: std::ptr::null_mut(),
            lpVerb: verb.as_ptr(),
            lpFile: file.as_ptr(),
            lpParameters: params.as_ptr(),
            lpDirectory: std::ptr::null(),
            nShow: 0, // SW_HIDE
            hInstApp: std::ptr::null_mut(),
            lpIDList: std::ptr::null_mut(),
            lpClass: std::ptr::null(),
            hkeyClass: std::ptr::null_mut(),
            dwHotKey: 0,
            hIconOrMonitor: std::ptr::null_mut(),
            hProcess: std::ptr::null_mut(),
        };
        // SAFETY: `info` has exact `cbSize` and all UTF-16 buffers outlive `ShellExecuteExW`.
        if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
            return Err(DeckError::Process(format!(
                "Administrator prompt was cancelled or refused ({}).",
                std::io::Error::last_os_error()
            )));
        }
        if info.hProcess.is_null() {
            return Err(DeckError::Process("Elevated nv-profile helper returned no process handle.".into()));
        }
        // SAFETY: `hProcess` is a valid owned process handle from `SEE_MASK_NOCLOSEPROCESS`.
        let wait = unsafe { WaitForSingleObject(info.hProcess, 30_000) };
        let mut exit_code: u32 = 1;
        // SAFETY: `hProcess` remains valid until `CloseHandle` below.
        let got_code = wait == WAIT_OBJECT_0
            && unsafe { GetExitCodeProcess(info.hProcess, &raw mut exit_code) } != 0;
        // SAFETY: closed exactly once here.
        unsafe { CloseHandle(info.hProcess) };
        if wait != WAIT_OBJECT_0 {
            return Err(DeckError::Process(
                "Timed out waiting for elevated nv-profile helper.".into(),
            ));
        }
        if !got_code {
            return Err(DeckError::Process(
                "Could not read exit code from elevated nv-profile helper.".into(),
            ));
        }
        match exit_code {
            0 => Ok(()),
            1 => Err(DeckError::Process("NVIDIA shader heap update failed (code 1).".into())),
            2 => Err(DeckError::Process(
                "NVIDIA shader heap update needs administrator rights (code 2).".into(),
            )),
            3 => Err(DeckError::Process(
                "No NVIDIA driver profile settings to update on this system (code 3).".into(),
            )),
            code => Err(DeckError::Process(format!("nv-profile exited with code {code}."))),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let status = Command::new(exe)
            .args(["nv-profile", "--mb", "2048", "--allow-existing-profile"])
            .status()
            .map_err(|e| DeckError::Process(e.to_string()))?;
        match status.code() {
            Some(0) => Ok(()),
            Some(1) => Err(DeckError::Process("NVIDIA shader heap update failed (code 1).".into())),
            Some(2) => Err(DeckError::Process(
                "NVIDIA shader heap update needs administrator rights (code 2).".into(),
            )),
            Some(3) => Err(DeckError::Process(
                "No NVIDIA driver profile settings to update on this system (code 3).".into(),
            )),
            Some(code) => Err(DeckError::Process(format!("nv-profile exited with code {code}."))),
            None => Err(DeckError::Process("nv-profile terminated by signal.".into())),
        }
    }
}

/// Relaunches `exe` with no arguments, detached cleanly in its parent directory.
pub fn relaunch_self(exe: &Path) -> Result<(), DeckError> {
    let mut cmd = Command::new(exe);
    if let Some(parent) = exe.parent().filter(|p| !p.as_os_str().is_empty()) {
        cmd.current_dir(parent);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| DeckError::Process(format!("relaunching {}: {e}", exe.display())))
}

/// Process-lifetime guard holding the single-instance launcher mutex.
pub struct LauncherMutex {
    #[cfg(target_os = "windows")]
    handle: *mut std::ffi::c_void,
}

// SAFETY: Win32 mutex handles are process-scoped kernel handles safe to move between threads.
#[cfg(target_os = "windows")]
unsafe impl Send for LauncherMutex {}

impl Drop for LauncherMutex {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if !self.handle.is_null() {
            // SAFETY: handle is owned by this guard and closed once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Acquires `Local\VictoryMA_Launcher_v1` so double-clicking twice does not open
/// duplicate launcher windows. Returns `None` only on `ERROR_ALREADY_EXISTS`.
pub fn try_acquire_launcher_mutex() -> Option<LauncherMutex> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(
                lp_mutex_attributes: *const std::ffi::c_void,
                b_initial_owner: i32,
                lp_name: *const u16,
            ) -> *mut std::ffi::c_void;
        }
        let name: Vec<u16> = "Local\\VictoryMA_Launcher_v1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: NUL-terminated UTF-16 buffer lives for the duration of the call.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Some(LauncherMutex {
                handle: std::ptr::null_mut(),
            });
        }
        // SAFETY: queried immediately after `CreateMutexW` on the same thread.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: duplicate handle must be released once.
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(LauncherMutex { handle })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some(LauncherMutex {})
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use deck_core::settings::{ALL_SETTINGS, LAUNCH_ENV, SettingKind};
    use std::collections::BTreeSet;

    /// The settings inspector names a variable for each launch-time setting.
    /// Hold it to what the launch really passes.
    #[test]
    fn launch_env_table_names_the_variables_really_set() {
        let mut covered = BTreeSet::new();
        for spec in ALL_SETTINGS {
            let values: Vec<&str> = match spec.kind {
                SettingKind::Toggle => vec!["on", "off"],
                SettingKind::Choice(options) => options.to_vec(),
                _ => vec!["4096"],
            };
            for value in values {
                let mut cfg = DeckConfig::default();
                cfg.extra_ini.insert(spec.key.into(), value.into());
                let mut cmd = Command::new("unused");
                apply_backed_env(&mut cmd, &cfg);
                for (name, _) in cmd.get_envs() {
                    let name = name.to_string_lossy().into_owned();
                    let table = LAUNCH_ENV.iter().find(|(k, _)| *k == spec.key).map(|(_, vars)| *vars);
                    let known = match spec.key {
                        "perfOverlay" => name == "VICTORY_PERF_OVERLAY",
                        "prompts" => name == "VICTORY_PROMPTS",
                        _ => table.is_some_and(|vars| vars.contains(&name.as_str())),
                    };
                    assert!(known, "{} sets {name}, which the table does not say", spec.key);
                    covered.insert(name);
                }
            }
        }
        // The first 25 rows are deck-config's; the typed fields and paths need
        // more than a value in `extra_ini` to show up here.
        let elsewhere = ["weatherFix", "mfgUnlocker", "shaderReplace", "bindings"];
        for (key, vars) in LAUNCH_ENV.iter().skip(25).filter(|(k, _)| !elsewhere.contains(k)) {
            for var in *vars {
                assert!(covered.contains(*var), "{key}: {var} is never set");
            }
        }
    }
}
