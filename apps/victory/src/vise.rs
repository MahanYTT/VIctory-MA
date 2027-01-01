//! Native VISE (v1.2.6) runtime integration: discovery, lifecycle hosting,
//! input-capture bridging, and CLI management (`victory vise ...` / `victory get-vise`).
//!
//! VISE binaries are never bundled in the repository; `victory get-vise` (and
//! `victory play` when auto-fetch is enabled) downloads the pinned v1.2.6 bundle
//! from GitHub, verifies every SHA-256 digest, and installs it under
//! `%LOCALAPPDATA%\victory\vise` (or `$VICTORY_HOME\vise`).
//!
//! At launch (`victory play` / `victory run --execute`), [`start_for_title`] locates
//! an existing VISE installation (`VICTORY_VISE_DIR`, beside `victory.exe`, beside
//! `game_scarlett_master.exe`, or `%LOCALAPPDATA%\victory\vise`), loads `vise_core.dll`
//! directly (attaching cleanly without double-loading if a drop-in `xinput1_4.dll`
//! proxy already bootstrapped it), passes the mapped title image base/size via
//! `vise_core_set_game_image` for immediate profile matching, waits briefly for
//! `VISE_CORE_ACTIVE` so early VFS and archive hooks attach before the title starts,
//! bridges `vise-menu.asi`'s `is_menu_open` state into `victory_hle::modules::gameinput`,
//! and shuts VISE down cleanly via `vise_core_shutdown()` when the title exits.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub const PINNED_VERSION: &str = "1.2.6";

const DISABLED_MARKER: &str = ".victory-vise-disabled";

#[cfg(windows)]
const VISE_CORE_STOPPED: i32 = 0;
#[cfg(windows)]
const VISE_CORE_WAITING_FOR_IMAGE: i32 = 1;
#[cfg(windows)]
const VISE_CORE_ACTIVE: i32 = 2;
#[cfg(windows)]
const VISE_CORE_FAILED: i32 = 3;

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct ViseCoreStatusInfo {
    size: u32,
    state: i32,
    loaded_plugins: u32,
    failed_plugins: u32,
    matched_image_base: u64,
    tick_count: u64,
    luau_watch_active: u32,
    reserved: u32,
}

#[cfg(windows)]
const _: () = assert!(std::mem::size_of::<ViseCoreStatusInfo>() == 40);

/// Subset of `vise_menu_ext_v1` (ABI 1.1+) used to query whether `vise-menu.asi`
/// is currently open so VIctory-MA holds navigation keys and D-pad presses cleanly.
#[cfg(windows)]
#[repr(C)]
struct ViseMenuExtV1 {
    size: u32,
    abi_major: u16,
    abi_minor: u16,
    register_submenu: *const std::ffi::c_void,
    unregister_submenu: *const std::ffi::c_void,
    register_action: *const std::ffi::c_void,
    register_toggle: *const std::ffi::c_void,
    unregister_item: *const std::ffi::c_void,
    set_toggle_state: *const std::ffi::c_void,
    is_menu_open: Option<unsafe extern "C" fn() -> i32>,
}

#[cfg(windows)]
const MENU_EXT_OPEN_END: usize =
    std::mem::offset_of!(ViseMenuExtV1, is_menu_open) + std::mem::size_of::<Option<unsafe extern "C" fn() -> i32>>();

/// Default managed VISE directory (`%LOCALAPPDATA%\victory\vise` or `$VICTORY_HOME\vise`).
pub fn managed_dir() -> Result<PathBuf> {
    Ok(victory_core::config::default_home()?.join("vise"))
}

/// Whether VISE has been disabled by environment flags (`VICTORY_VISE=0` or `VICTORY_NO_MODS=1`).
pub fn disabled_by_env() -> bool {
    let env_off = |var: &str| {
        std::env::var(var)
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
    };
    let env_on = |var: &str| {
        std::env::var(var)
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
    };
    env_off("VICTORY_VISE") || env_on("VICTORY_NO_MODS")
}

fn auto_fetch_disabled() -> bool {
    crate::agility::on_wine()
        || std::env::var("VICTORY_NO_AUTO_FETCH").is_ok_and(|v| v.trim() == "1")
        || std::env::var("VICTORY_VISE_AUTO_FETCH")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

/// Candidate VISE root directories in search priority order:
/// 1. `VICTORY_VISE_DIR` (explicit override)
/// 2. Beside `victory.exe`
/// 3. Beside `game_scarlett_master.exe` (when supplied)
/// 4. Managed `%LOCALAPPDATA%\victory\vise`
pub fn candidate_dirs(title_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !dirs.iter().any(|existing: &PathBuf| existing == &p) {
            dirs.push(p);
        }
    };
    if let Some(env_dir) = std::env::var_os("VICTORY_VISE_DIR").filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(env_dir));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        push_unique(dir.to_path_buf());
    }
    if let Some(td) = title_dir {
        push_unique(td.to_path_buf());
    }
    if let Ok(managed) = managed_dir() {
        push_unique(managed);
    }
    dirs
}

/// Returns the first candidate directory containing `vise_core.dll`.
pub fn find_installed_dir(title_dir: Option<&Path>) -> Option<PathBuf> {
    candidate_dirs(title_dir)
        .into_iter()
        .find(|d| d.join("vise_core.dll").is_file())
}

/// Reads the installed VISE bundle version string from `<dir>/vise-bundle.json`, if present.
pub fn installed_version(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join("vise-bundle.json")).ok()?;
    parse_bundle_version(&raw)
}

fn parse_bundle_version(raw: &str) -> Option<String> {
    let key_pos = raw.find("\"version\"")?;
    let after_key = &raw[key_pos + "\"version\"".len()..];
    let colon = after_key.find(':')?;
    let after_colon = &after_key[colon + 1..];
    let q1 = after_colon.find('"')?;
    let rest = &after_colon[q1 + 1..];
    let q2 = rest.find('"')?;
    let ver = rest[..q2].trim();
    (!ver.is_empty() && ver.len() <= 64).then(|| ver.to_owned())
}

/// Whether VISE in `dir` is currently toggled off (`xinput1_4.dll.off` without `xinput1_4.dll`,
/// or the managed `.victory-vise-disabled` marker).
pub fn is_disabled_on_disk(dir: &Path) -> bool {
    if dir.join(DISABLED_MARKER).is_file() {
        return true;
    }
    let has_off = dir.join("xinput1_4.dll.off").is_file();
    let has_on = dir.join("xinput1_4.dll").is_file();
    has_off && !has_on
}

/// Ensures VISE v1.2.6 is installed under `%LOCALAPPDATA%\victory\vise` when
/// launching via `victory play` (skipped if disabled, already installed elsewhere,
/// or auto-fetch is turned off). Download failures are logged as warnings and never
/// prevent the game from launching.
pub fn ensure_for_play(title_dir: &Path) {
    if disabled_by_env() {
        return;
    }
    if let Some(dir) = find_installed_dir(Some(title_dir)) {
        if is_disabled_on_disk(&dir) {
            tracing::info!(dir = %dir.display(), "VISE: installed but disabled on disk");
            return;
        }
        // Auto-upgrade managed installs if an older version is cached and auto-fetch is allowed.
        if !auto_fetch_disabled()
            && managed_dir().is_ok_and(|m| m == dir)
            && installed_version(&dir).as_deref() != Some(PINNED_VERSION)
        {
            tracing::info!(
                dir = %dir.display(),
                from = ?installed_version(&dir),
                to = PINNED_VERSION,
                "VISE: upgrading managed installation"
            );
            if let Err(e) = crate::sdks::get_vise() {
                tracing::warn!(error = %e, "VISE: auto-upgrade failed; keeping existing install");
            }
        }
        return;
    }
    if auto_fetch_disabled() {
        return;
    }
    if let Ok(managed) = managed_dir()
        && is_disabled_on_disk(&managed)
    {
        return;
    }
    tracing::info!(version = PINNED_VERSION, "VISE: fetching runtime bundle");
    if let Err(e) = crate::sdks::get_vise() {
        tracing::warn!(error = %e, "VISE: auto-fetch failed; continuing without VISE");
    }
}

/// RAII guard returned by [`start_for_title`]. Calls `vise_core_shutdown()` cleanly
/// when dropped at the end of `run::run` so logs flush and plugins unload outside
/// the OS loader lock.
pub struct ViseGuard {
    #[cfg(windows)]
    shutdown: Option<unsafe extern "C" fn()>,
}

impl Drop for ViseGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(shutdown) = self.shutdown.take() {
            tracing::info!("VISE: shutting down runtime");
            // SAFETY: `shutdown` is `vise_core_shutdown` resolved from the pinned
            // `vise_core.dll` module; documented idempotent and safe outside loader lock.
            unsafe { shutdown() };
        }
    }
}

/// Callback registered with `victory_hle::modules::gameinput::register_mod_input_capture`
/// whenever VISE is active. Queries `vise-menu.asi!vise_menu_get_ext_v1()->is_menu_open()`.
#[cfg(windows)]
extern "C" fn vise_menu_input_capture() -> u32 {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
    }
    static CACHED_MOD: AtomicUsize = AtomicUsize::new(0);
    static CACHED_FN: AtomicUsize = AtomicUsize::new(0);

    const MENU_ASI: &[u16] = &[
        b'v' as u16, b'i' as u16, b's' as u16, b'e' as u16, b'-' as u16, b'm' as u16,
        b'e' as u16, b'n' as u16, b'u' as u16, b'.' as u16, b'a' as u16, b's' as u16,
        b'i' as u16, 0,
    ];
    // SAFETY: `MENU_ASI` is NUL-terminated UTF-16; returns null if `vise-menu.asi` is not loaded.
    let module = unsafe { GetModuleHandleW(MENU_ASI.as_ptr()) };
    if module.is_null() {
        CACHED_MOD.store(0, Ordering::Relaxed);
        CACHED_FN.store(0, Ordering::Relaxed);
        return 0;
    }
    let mod_addr = module as usize;
    let open_fn_addr = if CACHED_MOD.load(Ordering::Acquire) == mod_addr {
        CACHED_FN.load(Ordering::Relaxed)
    } else {
        // SAFETY: `module` is a live `HMODULE`; symbol name is NUL-terminated ASCII.
        let get_ext_ptr = unsafe { GetProcAddress(module, b"vise_menu_get_ext_v1\0".as_ptr()) };
        let resolved = if get_ext_ptr.is_null() {
            0
        } else {
            // SAFETY: `vise_menu_get_ext_v1` has signature `extern "C" fn() -> *const ViseMenuExtV1`.
            let get_ext: unsafe extern "C" fn() -> *const ViseMenuExtV1 =
                unsafe { std::mem::transmute(get_ext_ptr) };
            let ext = unsafe { get_ext() };
            if ext.is_null() {
                0
            } else {
                // SAFETY: `ext` points to a static `vise_menu_ext_v1` struct owned by `vise-menu.asi`.
                let (size, major, is_open) = unsafe { ((*ext).size, (*ext).abi_major, (*ext).is_menu_open) };
                if major == 1 && (size as usize) >= MENU_EXT_OPEN_END {
                    is_open.map_or(0, |f| f as usize)
                } else {
                    0
                }
            }
        };
        CACHED_FN.store(resolved, Ordering::Relaxed);
        CACHED_MOD.store(mod_addr, Ordering::Release);
        resolved
    };
    if open_fn_addr == 0 {
        return 0;
    }
    // SAFETY: `open_fn_addr` is `vise_menu_ext_v1::is_menu_open`, documented thread-safe and noexcept.
    let is_open: unsafe extern "C" fn() -> i32 = unsafe { std::mem::transmute(open_fn_addr) };
    if unsafe { is_open() } != 0 { 1 } else { 0 }
}

#[cfg(any(windows, test))]
fn is_victory_sandbox_module_name(name: &[u16]) -> bool {
    const PREFIX: &[u16] = &[
        b'v' as u16, b'i' as u16, b'c' as u16, b't' as u16, b'o' as u16, b'r' as u16,
        b'y' as u16, b's' as u16, b'a' as u16, b'n' as u16, b'd' as u16, b'b' as u16,
        b'o' as u16, b'x' as u16, b'.' as u16,
    ];
    const SUFFIX: &[u16] = &[b'.' as u16, b'a' as u16, b's' as u16, b'i' as u16];
    if name.len() < PREFIX.len() + SUFFIX.len() - 1 {
        return false;
    }
    let fold = |c: u16| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c };
    name[..PREFIX.len()].iter().copied().map(fold).eq(PREFIX.iter().copied())
        && name[name.len() - SUFFIX.len()..].iter().copied().map(fold).eq(SUFFIX.iter().copied())
}

/// Callback registered with `victory_hle::modules::gameinput::register_mod_input_capture`
/// whenever VISE is active. Queries `VictorySandbox.asi!VictoryModInputCapture()` so VISE's
/// `plugins\VictorySandbox.asi` gets the same native GameInput filtering (`1` = menu open,
/// `2` = text typing) as mods loaded from `mods\`.
#[cfg(windows)]
extern "C" fn victory_sandbox_input_capture() -> u32 {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
        fn GetTickCount64() -> u64;
        fn K32EnumProcessModules(
            process: *mut c_void,
            modules: *mut *mut c_void,
            cb: u32,
            needed: *mut u32,
        ) -> i32;
        fn K32GetModuleBaseNameW(
            process: *mut c_void,
            module: *mut c_void,
            base_name: *mut u16,
            size: u32,
        ) -> u32;
    }
    const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
    static CACHED_MOD: AtomicUsize = AtomicUsize::new(0);
    static CACHED_FN: AtomicUsize = AtomicUsize::new(0);
    static NEXT_SCAN_MS: AtomicU64 = AtomicU64::new(0);

    const SANDBOX_ASI: &[u16] = &[
        b'V' as u16, b'i' as u16, b'c' as u16, b't' as u16, b'o' as u16, b'r' as u16,
        b'y' as u16, b'S' as u16, b'a' as u16, b'n' as u16, b'd' as u16, b'b' as u16,
        b'o' as u16, b'x' as u16, b'.' as u16, b'a' as u16, b's' as u16, b'i' as u16,
        0,
    ];

    // Fast path: direct basename lookup when `enable_plugin_watch = false` (default).
    // SAFETY: `SANDBOX_ASI` is NUL-terminated UTF-16; returns null if not loaded directly.
    let mut module = unsafe { GetModuleHandleW(SANDBOX_ASI.as_ptr()) };
    if module.is_null() {
        let cached_mod = CACHED_MOD.load(Ordering::Acquire);
        let cached_fn = CACHED_FN.load(Ordering::Relaxed);
        if cached_mod != 0 && cached_fn != 0 {
            let mut live_mod: *mut c_void = std::ptr::null_mut();
            // SAFETY: probes whether the cached `.vise-hot` module address is still mapped.
            let ok = unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    cached_fn as *const u16,
                    &mut live_mod,
                )
            };
            if ok != 0 && live_mod as usize == cached_mod {
                module = live_mod;
            } else {
                CACHED_MOD.store(0, Ordering::Relaxed);
                CACHED_FN.store(0, Ordering::Relaxed);
            }
        }
        if module.is_null() {
            // SAFETY: plain tick-count read.
            let now_ms = unsafe { GetTickCount64() };
            let next_ms = NEXT_SCAN_MS.load(Ordering::Relaxed);
            if now_ms >= next_ms {
                NEXT_SCAN_MS.store(now_ms.saturating_add(1000), Ordering::Relaxed);
                let mut mods = [std::ptr::null_mut::<c_void>(); 512];
                let mut needed: u32 = 0;
                // SAFETY: valid process handle and module buffer.
                if unsafe {
                    K32EnumProcessModules(
                        GetCurrentProcess(),
                        mods.as_mut_ptr(),
                        std::mem::size_of_val(&mods) as u32,
                        &mut needed,
                    )
                } != 0
                {
                    let count = (needed as usize / std::mem::size_of::<*mut c_void>()).min(mods.len());
                    let mut name_buf = [0u16; 128];
                    for &m in &mods[..count] {
                        if m.is_null() {
                            continue;
                        }
                        // SAFETY: valid live module handle and buffer.
                        let len = unsafe {
                            K32GetModuleBaseNameW(
                                GetCurrentProcess(),
                                m,
                                name_buf.as_mut_ptr(),
                                name_buf.len() as u32,
                            )
                        } as usize;
                        if len > 0
                            && len < name_buf.len()
                            && is_victory_sandbox_module_name(&name_buf[..len])
                        {
                            module = m;
                            break;
                        }
                    }
                }
            }
        }
    }

    if module.is_null() {
        return 0;
    }

    let mod_addr = module as usize;
    let cap_fn_addr = if CACHED_MOD.load(Ordering::Acquire) == mod_addr {
        CACHED_FN.load(Ordering::Relaxed)
    } else {
        // SAFETY: `module` is a live `HMODULE`; symbol name is NUL-terminated ASCII.
        let cap_ptr = unsafe { GetProcAddress(module, b"VictoryModInputCapture\0".as_ptr()) };
        let resolved = if cap_ptr.is_null() { 0 } else { cap_ptr as usize };
        CACHED_FN.store(resolved, Ordering::Relaxed);
        CACHED_MOD.store(mod_addr, Ordering::Release);
        resolved
    };
    if cap_fn_addr == 0 {
        return 0;
    }
    // SAFETY: `cap_fn_addr` is `VictoryModInputCapture`, signature `extern "C" fn() -> u32`.
    let cap_fn: extern "C" fn() -> u32 = unsafe { std::mem::transmute(cap_fn_addr) };
    cap_fn().min(2)
}

/// Bootstraps `vise_core.dll` in-process right before `spawn_main` once the title
/// image is mapped and VIctory-MA's own device/hooks are ready.
#[cfg(windows)]
pub fn start_for_title(title_dir: &Path, image_base: usize, image_size: usize) -> ViseGuard {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
        fn GetLastError() -> u32;
    }
    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const VISE_CORE_NAME: &[u16] = &[
        b'v' as u16, b'i' as u16, b's' as u16, b'e' as u16, b'_' as u16, b'c' as u16,
        b'o' as u16, b'r' as u16, b'e' as u16, b'.' as u16, b'd' as u16, b'l' as u16,
        b'l' as u16, 0,
    ];

    if disabled_by_env() {
        tracing::info!("VISE: disabled by environment (VICTORY_VISE=0 / VICTORY_NO_MODS=1)");
        return ViseGuard { shutdown: None };
    }

    // SAFETY: NUL-terminated UTF-16 module basename query.
    let existing = unsafe { GetModuleHandleW(VISE_CORE_NAME.as_ptr()) };
    let (module, root_dir, preloaded_by_proxy) = if !existing.is_null() {
        let dir = find_installed_dir(Some(title_dir));
        (existing, dir, true)
    } else {
        let Some(dir) = find_installed_dir(Some(title_dir)) else {
            tracing::debug!("VISE: not installed (run `victory get-vise` to install v{PINNED_VERSION})");
            return ViseGuard { shutdown: None };
        };
        if is_disabled_on_disk(&dir) {
            tracing::info!(dir = %dir.display(), "VISE: disabled on disk");
            return ViseGuard { shutdown: None };
        }
        let dll_path = dir.join("vise_core.dll");
        let wide_dll: Vec<u16> = dll_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated UTF-16 path; DLL_LOAD_DIR lets vise_core resolve sibling libs safely.
        let loaded = unsafe {
            LoadLibraryExW(
                wide_dll.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if loaded.is_null() {
            // SAFETY: plain GetLastError query.
            let code = unsafe { GetLastError() };
            tracing::warn!(path = %dll_path.display(), error = code, "VISE: failed to load vise_core.dll");
            return ViseGuard { shutdown: None };
        }
        (loaded, Some(dir), false)
    };

    type BootstrapFn = unsafe extern "C" fn(*const u16) -> i32;
    type SetGameImageFn = unsafe extern "C" fn(*const c_void, u64);
    type ShutdownFn = unsafe extern "C" fn();
    type GetStatusFn = unsafe extern "C" fn(*mut ViseCoreStatusInfo) -> i32;

    // SAFETY: `module` is a live `vise_core.dll` handle; symbol names are NUL-terminated ASCII.
    let bootstrap_ptr = unsafe { GetProcAddress(module, b"vise_core_bootstrap\0".as_ptr()) };
    let set_game_image_ptr = unsafe { GetProcAddress(module, b"vise_core_set_game_image\0".as_ptr()) };
    let shutdown_ptr = unsafe { GetProcAddress(module, b"vise_core_shutdown\0".as_ptr()) };
    let get_status_ptr = unsafe { GetProcAddress(module, b"vise_core_get_status\0".as_ptr()) };

    let shutdown: Option<ShutdownFn> = (!shutdown_ptr.is_null())
        // SAFETY: exported `vise_core_shutdown` matches `unsafe extern "C" fn()`.
        .then(|| unsafe { std::mem::transmute(shutdown_ptr) });
    let get_status: Option<GetStatusFn> = (!get_status_ptr.is_null())
        // SAFETY: exported `vise_core_get_status` matches `unsafe extern "C" fn(*mut ViseCoreStatusInfo) -> i32`.
        .then(|| unsafe { std::mem::transmute(get_status_ptr) });

    if !set_game_image_ptr.is_null() && image_base != 0 && image_size != 0 {
        // SAFETY: exported `vise_core_set_game_image` matches `unsafe extern "C" fn(*const c_void, u64)`;
        // the mapped title image remains alive for the full lifetime of the VISE worker.
        let set_game_image: SetGameImageFn = unsafe { std::mem::transmute(set_game_image_ptr) };
        unsafe { set_game_image(image_base as *const c_void, image_size as u64) };
    }

    let query_status = || -> Option<ViseCoreStatusInfo> {
        let f = get_status?;
        let mut info = ViseCoreStatusInfo {
            size: std::mem::size_of::<ViseCoreStatusInfo>() as u32,
            state: VISE_CORE_STOPPED,
            loaded_plugins: 0,
            failed_plugins: 0,
            matched_image_base: 0,
            tick_count: 0,
            luau_watch_active: 0,
            reserved: 0,
        };
        // SAFETY: `info` is validly initialized with `size = sizeof(ViseCoreStatusInfo)`.
        (unsafe { f(&mut info) } != 0).then_some(info)
    };

    let already_running = query_status().is_some_and(|s| s.state != VISE_CORE_STOPPED);
    if !already_running {
        if bootstrap_ptr.is_null() {
            tracing::warn!("VISE: vise_core.dll missing vise_core_bootstrap export");
            return ViseGuard { shutdown: None };
        }
        // SAFETY: exported `vise_core_bootstrap` matches `unsafe extern "C" fn(*const u16) -> i32`.
        let bootstrap: BootstrapFn = unsafe { std::mem::transmute(bootstrap_ptr) };
        let wide_root: Option<Vec<u16>> = root_dir
            .as_ref()
            .map(|d| d.as_os_str().encode_wide().chain(std::iter::once(0)).collect());
        let root_ptr = wide_root.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        // SAFETY: `root_ptr` is either null or NUL-terminated UTF-16 root directory path.
        if unsafe { bootstrap(root_ptr) } == 0 {
            tracing::warn!(root = ?root_dir, "VISE: vise_core_bootstrap returned failure");
            return ViseGuard { shutdown: None };
        }
    }

    // Give VISE's worker thread a brief window to match the already-mapped 1.0.2.1 image
    // and attach early VFS / archive hooks before `spawn_main` begins mounting archives.
    let deadline = Instant::now() + Duration::from_millis(2500);
    let mut final_status = query_status();
    while Instant::now() < deadline {
        if let Some(st) = final_status
            && (st.state == VISE_CORE_ACTIVE || st.state == VISE_CORE_FAILED)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        final_status = query_status();
    }

    victory_hle::modules::gameinput::register_mod_input_capture(vise_menu_input_capture);
    victory_hle::modules::gameinput::register_mod_input_capture(victory_sandbox_input_capture);

    let ver = root_dir
        .as_deref()
        .and_then(installed_version)
        .unwrap_or_else(|| PINNED_VERSION.to_owned());
    let root_display = root_dir
        .as_ref()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "<preloaded>".to_owned());
    match final_status {
        Some(st) if st.state == VISE_CORE_ACTIVE => {
            tracing::info!(
                version = %ver,
                root = %root_display,
                preloaded_by_proxy,
                loaded_plugins = st.loaded_plugins,
                failed_plugins = st.failed_plugins,
                luau_watch = st.luau_watch_active != 0,
                "VISE runtime active"
            );
            println!(
                "vise           v{ver} active ({} plugins loaded, {} failed, root {root_display})",
                st.loaded_plugins, st.failed_plugins
            );
        }
        Some(st) if st.state == VISE_CORE_WAITING_FOR_IMAGE => {
            tracing::info!(
                version = %ver,
                root = %root_display,
                preloaded_by_proxy,
                "VISE runtime bootstrapping asynchronously"
            );
            println!("vise           v{ver} bootstrapping (root {root_display})");
        }
        Some(st) => {
            tracing::warn!(
                version = %ver,
                root = %root_display,
                state = st.state,
                "VISE runtime did not reach active state"
            );
        }
        None => {
            tracing::info!(version = %ver, root = %root_display, "VISE runtime started");
        }
    }

    // Only call `vise_core_shutdown` on drop if we bootstrapped `vise_core.dll` directly;
    // an external `xinput1_4.dll` proxy manages its own lifecycle if it loaded first.
    ViseGuard {
        shutdown: (!preloaded_by_proxy).then_some(shutdown).flatten(),
    }
}

#[cfg(not(windows))]
pub fn start_for_title(_title_dir: &Path, _image_base: usize, _image_size: usize) -> ViseGuard {
    ViseGuard {}
}

/// CLI management commands (`victory vise <action>`).
#[derive(Clone, Debug, clap::Subcommand)]
pub enum ViseAction {
    /// Show VISE installation status, version, plugins, and Luau scripts.
    Status,
    /// Download and install (or upgrade to) VISE v1.2.6.
    Install {
        /// Optional target directory (defaults to `%LOCALAPPDATA%\victory\vise`).
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
    },
    /// Enable VISE (removes disabled marker / restores `xinput1_4.dll` if toggled off).
    Enable,
    /// Disable VISE without deleting plugins, scripts, or settings.
    Disable,
    /// List installed `.asi` plugins (active and disabled).
    Plugins,
    /// List installed `.luau` scripts (active and disabled).
    Scripts,
    /// Toggle a plugin between `plugins/` and `plugins/.disabled/` (e.g. `vise-console.asi`).
    TogglePlugin {
        /// Plugin file name or stem (e.g. `vise-console` or `vise-console.asi`).
        name: String,
    },
    /// Toggle a Luau script between `scripts/` and `scripts/.disabled/`.
    ToggleScript {
        /// Script file name or stem (e.g. `reminder` or `reminder.luau`).
        name: String,
    },
    /// Remove the managed VISE installation while preserving user `mods/` and custom `scripts/`.
    Uninstall,
}

#[derive(Debug, PartialEq, Eq)]
struct ViseItem {
    name: String,
    enabled: bool,
}

fn scan_items(dir: &Path, ext: &str) -> Vec<ViseItem> {
    let mut items = Vec::new();
    let collect = |folder: &Path, enabled: bool, out: &mut Vec<ViseItem>| {
        let Ok(rd) = std::fs::read_dir(folder) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
                if let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) {
                    out.push(ViseItem { name, enabled });
                }
            }
        }
    };
    collect(dir, true, &mut items);
    collect(&dir.join(".disabled"), false, &mut items);
    items.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    items
}

fn normalize_item_name(raw: &str, ext: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
    {
        bail!("invalid VISE item name: {raw:?}");
    }
    let suffix = format!(".{ext}");
    if trimmed.to_ascii_lowercase().ends_with(&suffix) {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("{trimmed}{suffix}"))
    }
}

fn toggle_item_in(base: &Path, raw_name: &str, ext: &str) -> Result<(String, bool)> {
    let name = normalize_item_name(raw_name, ext)?;
    let active = base.join(&name);
    let disabled_dir = base.join(".disabled");
    let disabled = disabled_dir.join(&name);
    if active.is_file() {
        std::fs::create_dir_all(&disabled_dir)
            .with_context(|| format!("creating {}", disabled_dir.display()))?;
        std::fs::rename(&active, &disabled)
            .with_context(|| format!("moving {} to {}", active.display(), disabled.display()))?;
        Ok((name, false))
    } else if disabled.is_file() {
        std::fs::rename(&disabled, &active)
            .with_context(|| format!("moving {} to {}", disabled.display(), active.display()))?;
        Ok((name, true))
    } else {
        bail!("{name} not found in {} or {}", base.display(), disabled_dir.display());
    }
}

fn set_enabled_in(dir: &Path, enabled: bool) -> Result<()> {
    let marker = dir.join(DISABLED_MARKER);
    let proxy_on = dir.join("xinput1_4.dll");
    let proxy_off = dir.join("xinput1_4.dll.off");
    if enabled {
        if marker.is_file() {
            std::fs::remove_file(&marker).with_context(|| format!("removing {}", marker.display()))?;
        }
        if proxy_off.is_file() && !proxy_on.is_file() {
            std::fs::rename(&proxy_off, &proxy_on)
                .with_context(|| format!("restoring {}", proxy_on.display()))?;
        }
    } else {
        std::fs::write(&marker, b"disabled by `victory vise disable`\n")
            .with_context(|| format!("writing {}", marker.display()))?;
        // If VISE lives beside victory.exe, also rename xinput1_4.dll so the proxy does not load.
        let beside_exe = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p == dir))
            .unwrap_or(false);
        if beside_exe && proxy_on.is_file() && !proxy_off.is_file() {
            std::fs::rename(&proxy_on, &proxy_off)
                .with_context(|| format!("disabling {}", proxy_on.display()))?;
        }
    }
    Ok(())
}

pub fn run_command(action: ViseAction) -> Result<()> {
    match action {
        ViseAction::Install { to } => match to {
            Some(dir) => crate::sdks::get_vise_to(&dir),
            None => crate::sdks::get_vise(),
        },
        ViseAction::Status => {
            if let Some(dir) = find_installed_dir(None) {
                let ver = installed_version(&dir).unwrap_or_else(|| "unknown".to_owned());
                let state = if disabled_by_env() {
                    "disabled (env)"
                } else if is_disabled_on_disk(&dir) {
                    "disabled"
                } else {
                    "enabled"
                };
                let plugins = scan_items(&dir.join("plugins"), "asi");
                let scripts = scan_items(&dir.join("scripts"), "luau");
                let active_p = plugins.iter().filter(|i| i.enabled).count();
                let active_s = scripts.iter().filter(|i| i.enabled).count();
                println!("VISE dir    : {}", dir.display());
                println!("version     : v{ver} (pinned v{PINNED_VERSION})");
                println!("status      : {state}");
                println!("plugins     : {active_p}/{} active", plugins.len());
                println!("scripts     : {active_s}/{} active", scripts.len());
                println!("log         : {}", dir.join("vise.log").display());
            } else {
                let target = managed_dir()?;
                println!("VISE is not installed (managed path: {})", target.display());
                println!("Run `victory get-vise` (or `victory play`) to install VISE v{PINNED_VERSION}.");
            }
            Ok(())
        }
        ViseAction::Enable => {
            let dir = find_installed_dir(None)
                .context("VISE is not installed (run `victory get-vise` first)")?;
            set_enabled_in(&dir, true)?;
            println!("VISE enabled ({})", dir.display());
            Ok(())
        }
        ViseAction::Disable => {
            let dir = find_installed_dir(None)
                .context("VISE is not installed")?;
            set_enabled_in(&dir, false)?;
            println!("VISE disabled ({})", dir.display());
            Ok(())
        }
        ViseAction::Plugins => {
            let dir = find_installed_dir(None)
                .context("VISE is not installed (run `victory get-vise` first)")?;
            let items = scan_items(&dir.join("plugins"), "asi");
            if items.is_empty() {
                println!("No plugins found in {}", dir.join("plugins").display());
            } else {
                for item in items {
                    let tag = if item.enabled { "on " } else { "off" };
                    println!("  [{tag}] {}", item.name);
                }
            }
            Ok(())
        }
        ViseAction::Scripts => {
            let dir = find_installed_dir(None)
                .context("VISE is not installed (run `victory get-vise` first)")?;
            let items = scan_items(&dir.join("scripts"), "luau");
            if items.is_empty() {
                println!("No Luau scripts found in {}", dir.join("scripts").display());
            } else {
                for item in items {
                    let tag = if item.enabled { "on " } else { "off" };
                    println!("  [{tag}] {}", item.name);
                }
            }
            Ok(())
        }
        ViseAction::TogglePlugin { name } => {
            let dir = find_installed_dir(None)
                .context("VISE is not installed (run `victory get-vise` first)")?;
            let (file, enabled) = toggle_item_in(&dir.join("plugins"), &name, "asi")?;
            println!("VISE plugin {file}: {}", if enabled { "enabled" } else { "disabled" });
            Ok(())
        }
        ViseAction::ToggleScript { name } => {
            let dir = find_installed_dir(None)
                .context("VISE is not installed (run `victory get-vise` first)")?;
            let (file, enabled) = toggle_item_in(&dir.join("scripts"), &name, "luau")?;
            println!("VISE script {file}: {}", if enabled { "enabled" } else { "disabled" });
            Ok(())
        }
        ViseAction::Uninstall => {
            let dir = managed_dir()?;
            if !dir.exists() {
                println!("Managed VISE directory is not installed ({}).", dir.display());
                return Ok(());
            }
            victory_core::ensure_outside_repo(&dir)?;
            for rel in [
                "vise_core.dll",
                "ViceHook.dll",
                "xinput1_4.dll",
                "xinput1_4.dll.off",
                "vise-bundle.json",
                "SHA256SUMS.txt",
                "Install-VISE.cmd",
                "Install-VISE.ps1",
                "Install-VISE.sh",
                "README.md",
                DISABLED_MARKER,
            ] {
                let p = dir.join(rel);
                if p.is_file() {
                    let _ = std::fs::remove_file(&p);
                }
            }
            for rel in [
                "plugins/vise-luau.asi",
                "plugins/vise-menu.asi",
                "plugins/vise-mnk.asi",
                "plugins/vise-textures.asi",
                "plugins/vise-vfs.asi",
                "plugins/.disabled/vise-luau.asi",
                "plugins/.disabled/vise-menu.asi",
                "plugins/.disabled/vise-mnk.asi",
                "plugins/.disabled/vise-textures.asi",
                "plugins/.disabled/vise-vfs.asi",
                "plugins/.disabled/vise-console.asi",
                "plugins/.disabled/hello.asi",
            ] {
                let p = dir.join(rel);
                if p.is_file() {
                    let _ = std::fs::remove_file(&p);
                }
            }
            for sub in ["profiles", "docs", "licenses", "sdk", "tools", "optional"] {
                let p = dir.join(sub);
                if p.is_dir() {
                    let _ = std::fs::remove_dir_all(&p);
                }
            }
            println!(
                "Removed VISE runtime files from {} (user mods/, custom scripts/, and settings kept).",
                dir.display()
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bundle_manifest_version() {
        let json = r#"{
  "schema": "vise.bundle_manifest.v1",
  "version": "1.2.6",
  "platform": "windows-x64",
  "features": ["packages", "byte_ranges", "addon_by_key", "needs", "table_merge"]
}"#;
        assert_eq!(parse_bundle_version(json).as_deref(), Some("1.2.6"));
        assert_eq!(parse_bundle_version("{}"), None);
    }

    #[test]
    fn normalizes_and_rejects_unsafe_item_names() {
        assert_eq!(normalize_item_name("vise-console", "asi").unwrap(), "vise-console.asi");
        assert_eq!(normalize_item_name("vise-console.ASI", "asi").unwrap(), "vise-console.ASI");
        assert_eq!(normalize_item_name("freecam", "luau").unwrap(), "freecam.luau");
        assert!(normalize_item_name("../evil.asi", "asi").is_err());
        assert!(normalize_item_name("sub\\mod.asi", "asi").is_err());
        assert!(normalize_item_name("C:mod.asi", "asi").is_err());
        assert!(normalize_item_name("", "asi").is_err());
    }

    #[test]
    fn toggles_items_and_disabled_marker_round_trip() {
        let root = std::env::temp_dir().join(format!("victory-vise-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plugins = root.join("plugins");
        std::fs::create_dir_all(plugins.join(".disabled")).unwrap();
        std::fs::write(plugins.join("vise-menu.asi"), b"stub").unwrap();
        std::fs::write(plugins.join(".disabled").join("vise-console.asi"), b"stub").unwrap();

        let listed = scan_items(&plugins, "asi");
        assert_eq!(
            listed,
            vec![
                ViseItem { name: "vise-console.asi".into(), enabled: false },
                ViseItem { name: "vise-menu.asi".into(), enabled: true },
            ]
        );

        let (name, enabled) = toggle_item_in(&plugins, "vise-console", "asi").unwrap();
        assert_eq!(name, "vise-console.asi");
        assert!(enabled);
        assert!(plugins.join("vise-console.asi").is_file());

        let (_, enabled) = toggle_item_in(&plugins, "vise-console.asi", "asi").unwrap();
        assert!(!enabled);
        assert!(plugins.join(".disabled").join("vise-console.asi").is_file());

        assert!(!is_disabled_on_disk(&root));
        set_enabled_in(&root, false).unwrap();
        assert!(is_disabled_on_disk(&root));
        set_enabled_in(&root, true).unwrap();
        assert!(!is_disabled_on_disk(&root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn matches_direct_and_shadow_victory_sandbox_module_names() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(is_victory_sandbox_module_name(&wide("VictorySandbox.asi")));
        assert!(is_victory_sandbox_module_name(&wide("victorysandbox.ASI")));
        assert!(is_victory_sandbox_module_name(&wide("VictorySandbox.3.19752.asi")));
        assert!(!is_victory_sandbox_module_name(&wide("vise-menu.asi")));
        assert!(!is_victory_sandbox_module_name(&wide("VictorySandbox.dll")));
        assert!(!is_victory_sandbox_module_name(&wide("VictorySandbox.xasi")));
        assert!(!is_victory_sandbox_module_name(&wide("VictorySandbox_old.asi")));
    }
}
