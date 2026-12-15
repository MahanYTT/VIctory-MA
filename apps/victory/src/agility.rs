//! Microsoft's Agility SDK runtime for the host device.
//!
//! The D3D12 loader reads two data exports of the program,
//! `D3D12SDKVersion` and `D3D12SDKPath`, and loads that version's
//! `D3D12Core.dll` (and `d3d12SDKLayers.dll`, the debug layer of the same
//! version) from the path, relative to the program, in place of the
//! system's. `build.rs` exports them. The layer needs it for buffer views
//! by byte offset (`victory_gpu` `byteviews`): the system's runtime of
//! Windows 11 24H2 has no `ID3D12Device15`.
//!
//! With the exports and no such folder the loader makes no device, so the
//! two files (the package `Microsoft.Direct3D.D3D12` on nuget.org, its
//! `build/native/bin/x64`; both redistributable) go into `D3D12\` beside
//! `victory.exe`. vkd3d-proton reads neither export.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Baseline OS Direct3D 12 SDK version (`System32\D3D12Core.dll` exports `>= 4`
/// on every Windows 10 1909+ and Windows 11 release). Keeping the static PE
/// value at `4` guarantees that if a third-party overlay/hook loads `d3d12.dll`
/// before `D3D12\D3D12Core.dll` exists beside `victory.exe`, Windows uses
/// `System32\D3D12Core.dll` cleanly instead of failing `D3D12CreateDevice` with
/// `0x887E0003` (`D3D12_ERROR_INVALID_REDIST`). When `D3D12\D3D12Core.dll` is
/// present, [`agility_tls_callback`] (pre-main `.CRT$XLB`) and [`choose`] raise
/// this to `620` (or that file's validated retail SDK version) before Direct3D 12 loads.
#[unsafe(no_mangle)]
#[used]
pub static D3D12SDKVersion: AtomicU32 = AtomicU32::new(4);

static DEFERRED_BESIDE_SYNC: AtomicBool = AtomicBool::new(false);

/// Whether the process is running under Wine / Proton (`ntdll!wine_get_version`).
#[cfg(windows)]
pub fn on_wine() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
        fn GetProcAddress(module: *mut std::ffi::c_void, name: *const u8) -> *const std::ffi::c_void;
    }
    const NTDLL: &[u16] = &[
        b'n' as u16, b't' as u16, b'd' as u16, b'l' as u16, b'l' as u16,
        b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
    ];
    // SAFETY: `NTDLL` is NUL-terminated UTF-16 and `"wine_get_version\0"` is NUL-terminated ASCII.
    unsafe {
        let ntdll = GetModuleHandleW(NTDLL.as_ptr());
        !ntdll.is_null() && !GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_null()
    }
}

#[cfg(not(windows))]
pub fn on_wine() -> bool {
    false
}

/// Whether `d3d12.dll` is already mapped into this process (e.g. by an early
/// injected overlay such as RTSS, Discord Overlay, Overwolf, or ReShade).
#[cfg(windows)]
fn d3d12_already_loaded() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
    }
    const D3D12: &[u16] = &[
        b'd' as u16, b'3' as u16, b'd' as u16, b'1' as u16, b'2' as u16,
        b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
    ];
    // SAFETY: `D3D12` is NUL-terminated UTF-16.
    !unsafe { GetModuleHandleW(D3D12.as_ptr()) }.is_null()
}

#[cfg(not(windows))]
fn d3d12_already_loaded() -> bool {
    false
}

/// Zero-allocation read-only file map helper used by [`agility_tls_callback`]
/// before the Rust standard library or heap allocator has run.
#[cfg(all(windows, target_env = "msvc"))]
fn inspect_file_zero_alloc<T>(path_utf16: *const u16, f: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const std::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut std::ffi::c_void,
        ) -> isize;
        fn GetFileSizeEx(file: isize, size: *mut i64) -> i32;
        fn CreateFileMappingW(
            file: isize,
            security: *const std::ffi::c_void,
            protect: u32,
            max_high: u32,
            max_low: u32,
            name: *const u16,
        ) -> *mut std::ffi::c_void;
        fn MapViewOfFile(
            mapping: *mut std::ffi::c_void,
            access: u32,
            off_high: u32,
            off_low: u32,
            bytes: usize,
        ) -> *const u8;
        fn UnmapViewOfFile(base: *const u8) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }
    const INVALID_HANDLE_VALUE: isize = -1;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const PAGE_READONLY: u32 = 0x02;
    const FILE_MAP_READ: u32 = 0x0004;

    // SAFETY: `path_utf16` is NUL-terminated UTF-16 on the caller's stack; all
    // handles and views are closed before returning.
    unsafe {
        let file = CreateFileW(
            path_utf16,
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if file == INVALID_HANDLE_VALUE || file == 0 {
            return None;
        }
        let mut size: i64 = 0;
        if GetFileSizeEx(file, &mut size) == 0 || !(256..=64 * 1024 * 1024).contains(&size) {
            CloseHandle(file);
            return None;
        }
        let mapping = CreateFileMappingW(file, std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null());
        if mapping.is_null() {
            CloseHandle(file);
            return None;
        }
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, size as usize);
        let out = if view.is_null() {
            None
        } else {
            let slice = std::slice::from_raw_parts(view, size as usize);
            let res = f(slice);
            UnmapViewOfFile(view);
            res
        };
        CloseHandle(mapping as isize);
        CloseHandle(file);
        out
    }
}

/// Pre-`main` PE TLS callback (`.CRT$XLB`): runs during `ntdll!LdrpInitializeProcess`
/// on `DLL_PROCESS_ATTACH` before startup APCs, overlays (RTSS, Discord, Overwolf),
/// or `mainCRTStartup`. Uses zero heap allocations and zero Rust `std` calls.
/// When a valid retail `<exe_dir>\D3D12\D3D12Core.dll` (and matching
/// `d3d12SDKLayers.dll`, if present) is already beside `victory.exe`, this raises
/// [`D3D12SDKVersion`] to that SDK version (`620`) before any overlay can load `d3d12.dll`.
#[cfg(all(windows, target_env = "msvc"))]
unsafe extern "system" fn agility_tls_callback(
    _module: *mut std::ffi::c_void,
    reason: u32,
    _reserved: *mut std::ffi::c_void,
) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleFileNameW(module: *mut std::ffi::c_void, buf: *mut u16, size: u32) -> u32;
    }
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason != DLL_PROCESS_ATTACH {
        return;
    }
    let mut dir = [0u16; 540];
    // SAFETY: `dir` has room for 540 UTF-16 code units.
    let len = unsafe { GetModuleFileNameW(std::ptr::null_mut(), dir.as_mut_ptr(), 500) } as usize;
    if len == 0 || len >= 500 {
        return;
    }
    let Some(sep) = dir[..len].iter().rposition(|&c| c == b'\\' as u16 || c == b'/' as u16) else {
        return;
    };
    let base_len = sep + 1;
    let append_and_check = |buf: &mut [u16; 540], suffix: &[u8]| -> Option<*const u16> {
        if base_len + suffix.len() >= buf.len() {
            return None;
        }
        for (i, &b) in suffix.iter().enumerate() {
            buf[base_len + i] = u16::from(b);
        }
        buf[base_len + suffix.len()] = 0;
        Some(buf.as_ptr())
    };
    let Some(core_ptr) = append_and_check(&mut dir, b"D3D12\\D3D12Core.dll") else {
        return;
    };
    let Some(ver) = inspect_file_zero_alloc(core_ptr, retail_agility_pe_version) else {
        return;
    };
    if let Some(layers_ptr) = append_and_check(&mut dir, b"D3D12\\d3d12SDKLayers.dll")
        && let Some(layers_ok) = inspect_file_zero_alloc(layers_ptr, |b| Some(agility_version(b) == Some(ver)))
        && !layers_ok
    {
        // Leave D3D12SDKVersion at 4 until `choose()` removes the mismatched d3d12SDKLayers.dll.
        return;
    }
    D3D12SDKVersion.store(ver, Ordering::Relaxed);
}

#[cfg(all(windows, target_env = "msvc"))]
#[used]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".CRT$XLB")]
#[allow(non_upper_case_globals)]
pub static victory_agility_tls_callback: unsafe extern "system" fn(
    *mut std::ffi::c_void,
    u32,
    *mut std::ffi::c_void,
) = agility_tls_callback;

/// delayimp.h's `DelayLoadInfo`, as far as [`delay_load_hook`] reads it (the
/// helper hands the whole record; the rest is not read).
#[cfg(windows)]
#[repr(C)]
pub struct DelayLoadInfo {
    _size: u32,
    _descriptor: *const std::ffi::c_void,
    _function: *mut *const std::ffi::c_void,
    dll: *const std::ffi::c_char,
}

/// delayimp.h's `dliNotePreLoadLibrary`: the hook may load the DLL itself.
#[cfg(windows)]
const DLI_NOTE_PRE_LOAD_LIBRARY: u32 = 1;

/// A copy of Windows' own Direct3D 12 lies beside this program
/// ([`check_d3d12_beside`]), so [`delay_load_hook`] loads System32's.
#[cfg(windows)]
static WINDOWS_COPY_BESIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a delay-loaded DLL's name is Direct3D 12's (`d3d12.dll`, in any case).
#[cfg(windows)]
fn is_d3d12(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"d3d12.dll")
}

/// Whether [`delay_load_hook`] loads the DLL itself: Direct3D 12's, at its
/// pre-load notification, where a copy of Windows' own lies beside the program.
#[cfg(windows)]
fn loads_system32s(notify: u32, name: &[u8], windows_copy_beside: bool) -> bool {
    windows_copy_beside && notify == DLI_NOTE_PRE_LOAD_LIBRARY && is_d3d12(name)
}

/// The file version of a copy of Windows' own `d3d12.dll`: a version resource
/// in Windows' numbering (10.x) and from "Microsoft Corporation". `None` for
/// anything else, such as vkd3d-proton's `d3d12.dll`, which Wine setups put
/// beside the program on purpose, or a wrapper.
#[cfg(windows)]
fn windows_d3d12_version(dll: &[u8]) -> Option<[u32; 4]> {
    let signature = 0xFEEF_04BD_u32.to_le_bytes();
    let at = dll.windows(4).position(|w| w == signature)?;
    let word = |o: usize| Some(u32::from_le_bytes(dll.get(at + o..at + o + 4)?.try_into().ok()?));
    let (most, least) = (word(8)?, word(12)?);
    let company: Vec<u8> = "Microsoft Corporation".encode_utf16().flat_map(u16::to_le_bytes).collect();
    (most >> 16 == 10 && memchr::memmem::find(dll, &company).is_some())
        .then_some([most >> 16, most & 0xffff, least >> 16, least & 0xffff])
}

/// Called by the delay-load helper (build.rs's `/DELAYLOAD:d3d12.dll`) before
/// it loads a DLL. The helper's own search looks in the program's folder
/// first, and a game folder holding Windows 10 2004's `D3D12.dll`
/// (10.0.19041.423) kept Direct3D 12 at shader model 6.5 on Windows 11 with an
/// RTX 5060, deaf to `D3D12SDKVersion` and to Microsoft's newer runtime beside
/// it, so the start was refused. So where a copy of Windows' own lies
/// there, `d3d12.dll` is System32's. Anything else is left to the helper, as
/// before: a `d3d12.dll` there that is not Windows' (vkd3d-proton under Wine, a
/// wrapper) is loaded as it was. Null: the helper loads as it would.
///
/// # Safety
///
/// `info` is the helper's own record, valid for the call.
#[cfg(windows)]
unsafe extern "system" fn delay_load_hook(notify: u32, info: *const DelayLoadInfo) -> *mut std::ffi::c_void {
    if info.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the helper's record; its DLL name is a NUL-terminated string.
    let dll = unsafe { (*info).dll };
    if dll.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `dll` is non-null and comes from the delay-load descriptor's NUL-terminated DLL name.
    let name = unsafe { std::ffi::CStr::from_ptr(dll) }.to_bytes();
    let beside = WINDOWS_COPY_BESIDE.load(Ordering::Relaxed);
    if !loads_system32s(notify, name, beside) {
        return std::ptr::null_mut();
    }
    system32_d3d12()
}

/// Windows' own `d3d12.dll`, from System32 only; null where it cannot be loaded
/// (the helper then loads as it would).
#[cfg(windows)]
fn system32_d3d12() -> *mut std::ffi::c_void {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut std::ffi::c_void, flags: u32) -> *mut std::ffi::c_void;
    }
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
    let name: Vec<u16> = "d3d12.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name, looked for in System32 only.
    unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// The delay-load helper's notification hook (delayimp.h's
/// `__pfnDliNotifyHook2`): this definition stands in for delayimp.lib's empty
/// one, as delayimp.h allows.
#[cfg(windows)]
#[unsafe(no_mangle)]
#[used]
#[allow(non_upper_case_globals)]
pub static __pfnDliNotifyHook2: Option<unsafe extern "system" fn(u32, *const DelayLoadInfo) -> *mut std::ffi::c_void> =
    Some(delay_load_hook);

/// Looks at a `d3d12.dll` beside this program before Direct3D 12 is loaded. A
/// copy of Windows' own is set aside for System32's ([`delay_load_hook`]), and
/// that is said; anything else there is loaded as before, unsaid.
#[cfg(windows)]
fn check_d3d12_beside() {
    let Some(beside) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("d3d12.dll"))) else {
        return;
    };
    let Some(v) = std::fs::read(&beside).ok().as_deref().and_then(windows_d3d12_version) else {
        return;
    };
    WINDOWS_COPY_BESIDE.store(true, Ordering::Relaxed);
    println!(
        "{} is a copy of Windows' own Direct3D 12 ({}.{}.{}.{}): not used, Windows' own from System32 is. \
         Loaded from there, an older one held the shader model at 6.5, and even this PC's own failed; \
         it can be deleted.",
        beside.display(),
        v[0],
        v[1],
        v[2],
        v[3]
    );
}

/// Windows reads [`D3D12SDKVersion`] when `d3d12.dll` is loaded; `build.rs`
/// has that load wait for its first use, so this, first thing in `main`,
/// sets the version Windows reads:
///
/// - `VICTORY_AGILITY=0`: Windows' own runtime (System32's `D3D12Core.dll`,
///   by the version it exports), so a device removal that goes with the
///   Agility SDK's runtime can be told from one that does not. Buffer views
///   are then made by element (that runtime has no `ID3D12Device15`).
/// - no `D3D12\D3D12Core.dll` beside the program: Windows' own, in place
///   of a loader that makes no device.
/// - a `D3D12Core.dll` there of another version than 620: that version
///   (asking for 620 of a 1.618 or 1.614 file makes Windows refuse
///   Direct3D 12 altogether, 0x887E0003).
pub fn choose() {
    #[cfg(windows)]
    check_d3d12_beside();
    if d3d12_already_loaded() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            let active = D3D12SDKVersion.load(Ordering::Relaxed);
            eprintln!(
                "D3D12 runtime: d3d12.dll was already loaded before main (active SDK version {active}); keeping active configuration"
            );
        }
        return;
    }
    let off = std::env::var("VICTORY_AGILITY")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "0" | "off" | "system"));
    let d3d12_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("D3D12")));
    let core = d3d12_dir.as_ref().map(|d| d.join("D3D12Core.dll"));
    let mut bytes = core.as_ref().and_then(|c| std::fs::read(c).ok());
    // Quarantine corrupt, truncated, or preview (1.7xx) D3D12Core.dll files so
    // Windows' D3D12 loader never rejects the process with 0x887E0003.
    if let (Some(raw), Some(core_path)) = (bytes.as_deref(), core.as_ref())
        && retail_agility_pe_version(raw).is_none()
    {
        let bad = core_path.with_extension("dll.bad");
        let _ = std::fs::remove_file(&bad);
        let _ = std::fs::rename(core_path, &bad);
        bytes = None;
    }
    if !off
        && bytes.as_deref().and_then(retail_agility_pe_version).is_none_or(|v| v < 620)
        && let Some(core_path) = core.as_ref()
        && let Some((cached_core, cached_layers)) = find_cached_agility_620()
    {
        if let Some(parent) = core_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(core_path, &cached_core).is_ok() {
            if let (Some(dir), Some(layers_bytes)) = (d3d12_dir.as_ref(), cached_layers) {
                let _ = std::fs::write(dir.join("d3d12SDKLayers.dll"), layers_bytes);
            }
            bytes = Some(cached_core);
        }
    }
    let detected = bytes.as_deref().map(retail_agility_pe_version);
    // Remove/rename any leftover d3d12SDKLayers.dll whose version does not match D3D12Core.dll.
    if let (Some(Some(ver)), Some(dir)) = (detected, d3d12_dir.as_ref()) {
        let layers = dir.join("d3d12SDKLayers.dll");
        if let Ok(layers_bytes) = std::fs::read(&layers)
            && agility_version(&layers_bytes) != Some(ver)
        {
            let old = dir.join("d3d12SDKLayers.dll.old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&layers, &old);
        }
    }
    let (version, why) = match (off, detected) {
        (true, _) => (os_runtime(), "VICTORY_AGILITY=0"),
        (false, None) => (os_runtime(), "no D3D12\\D3D12Core.dll beside victory.exe"),
        (false, Some(None)) => (os_runtime(), "D3D12\\D3D12Core.dll is no retail Agility SDK runtime"),
        (false, Some(Some(620))) => {
            D3D12SDKVersion.store(620, Ordering::Relaxed);
            return;
        }
        (false, Some(Some(v))) => (v, "the version of D3D12\\D3D12Core.dll"),
    };
    D3D12SDKVersion.store(version, Ordering::Relaxed);
    eprintln!("D3D12 runtime: asking Windows for SDK version {version} ({why})");
}

/// Ensures Agility SDK `1.620.2` (`ID3D12Device15` byte-offset SRVs & SM 6.6)
/// is installed when launching the game on native Windows. Safe even when an
/// early injected overlay already loaded `d3d12.dll` before `main()`.
pub fn ensure_for_play() {
    #[cfg(windows)]
    {
        if on_wine() || std::env::var_os("VICTORY_NO_AUTO_FETCH").is_some_and(|v| v == "1") {
            if !d3d12_already_loaded() {
                choose();
            }
            return;
        }
        let off = std::env::var("VICTORY_AGILITY")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "0" | "off" | "system"));
        if off {
            return;
        }
        let core = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("D3D12").join("D3D12Core.dll")));
        let has_620 = core
            .as_ref()
            .and_then(|c| std::fs::read(c).ok())
            .and_then(|b| retail_agility_pe_version(&b))
            .is_some_and(|v| v >= 620);
        if has_620 {
            if !d3d12_already_loaded() {
                choose();
            }
            return;
        }
        if d3d12_already_loaded() {
            // An overlay loaded d3d12.dll before main while D3D12\ was missing;
            // keep D3D12SDKVersion = 4 for this run (so D3D12CreateDevice succeeds
            // on System32's runtime without 0x887E0003) and stage 1.620.2 in
            // %LOCALAPPDATA%\victory\D3D12 to copy beside victory.exe after the
            // host D3D12 device is created.
            if let Ok(home) = victory_core::config::default_home() {
                let cache_d3d12 = home.join("D3D12");
                if crate::sdks::get_d3d12_to(&cache_d3d12).is_ok() {
                    DEFERRED_BESIDE_SYNC.store(true, Ordering::Relaxed);
                }
            }
            return;
        }
        eprintln!("D3D12 runtime: installing Microsoft Direct3D 12 Agility SDK 1.620.2...");
        if crate::sdks::get_d3d12().is_ok() {
            choose();
        }
    }
}

/// Completes deferred `D3D12\` installation beside `victory.exe` once the host
/// D3D12 device is already created (used only when an early overlay loaded
/// `d3d12.dll` before `main()` on a fresh game folder).
pub fn sync_after_device() {
    if !DEFERRED_BESIDE_SYNC.swap(false, Ordering::Relaxed) {
        return;
    }
    let Some(d3d12_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("D3D12"))) else {
        return;
    };
    if let Some((cached_core, cached_layers)) = find_cached_agility_620()
        && std::fs::create_dir_all(&d3d12_dir).is_ok()
        && std::fs::write(d3d12_dir.join("D3D12Core.dll"), cached_core).is_ok()
        && let Some(layers) = cached_layers
    {
        let _ = std::fs::write(d3d12_dir.join("d3d12SDKLayers.dll"), layers);
    }
}

/// Checks `%LOCALAPPDATA%\victory\D3D12\D3D12Core.dll` and `.vault\bin\D3D12\D3D12Core.dll`
/// for a previously verified Agility SDK 1.620 `D3D12Core.dll` (and matching
/// `d3d12SDKLayers.dll`, if present) so a standalone `victory.exe` dropped into any
/// game folder automatically inherits `ID3D12Device15` byte-offset SRVs.
fn find_cached_agility_620() -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let local = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)?;
    let root = local.join("victory");
    for dir in [
        root.join("D3D12"),
        root.join(".vault").join("bin").join("D3D12"),
    ] {
        if let Ok(bytes) = std::fs::read(dir.join("D3D12Core.dll"))
            && retail_agility_pe_version(&bytes) == Some(620)
        {
            let layers = std::fs::read(dir.join("d3d12SDKLayers.dll"))
                .ok()
                .filter(|b| agility_version(b) == Some(620));
            return Some((bytes, layers));
        }
    }
    None
}

/// The retail Agility SDK version (`600..700`) of a `D3D12Core.dll` (its file
/// version is `1.<sdk>.<patch>.0`, e.g. `1.620.2.0`): read from its
/// `VS_FIXEDFILEINFO` (`[0xFEEF_04BD, 0x0001_0000]`). Rejects preview `1.7xx`
/// SDKs (`>= 700`), which fail with `0x887E0003` on retail Windows without
/// Developer Mode.
fn agility_version(dll: &[u8]) -> Option<u32> {
    let start = [0xFEEF_04BD_u32.to_le_bytes(), 0x0001_0000_u32.to_le_bytes()].concat();
    let at = dll.windows(start.len()).position(|w| w == start)?;
    let most = u32::from_le_bytes(dll.get(at + 8..at + 12)?.try_into().ok()?);
    let (major, minor) = (most >> 16, most & 0xffff);
    (major == 1 && (600..700).contains(&minor)).then_some(minor)
}

/// Validates a real PE32+ `D3D12Core.dll` by requiring its exported
/// `D3D12SDKVersion` data symbol (`600..700`) and its `VS_FIXEDFILEINFO`
/// version resource (`1.<sdk>.*`) to both be present and agree.
fn retail_agility_pe_version(dll: &[u8]) -> Option<u32> {
    let exported = exported_sdk_version(dll).filter(|v| (600..700).contains(v))?;
    let resource = agility_version(dll)?;
    (exported == resource).then_some(exported)
}

/// The version Windows' own runtime exports (System32's `D3D12Core.dll`);
/// asking for it, or less, keeps that runtime. 4 (the first Agility SDK's)
/// where the file is missing or unreadable.
fn os_runtime() -> u32 {
    let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    std::fs::read(system.join("System32").join("D3D12Core.dll"))
        .ok()
        .and_then(|dll| exported_sdk_version(&dll))
        // Wine's own exports the name as code, not as the version.
        .filter(|v| (4..10_000).contains(v))
        .unwrap_or(4)
}

/// The `D3D12SDKVersion` a `D3D12Core.dll` exports (a PE32+ data export).
///
/// A file beside the program or in System32 is read, so a truncated or
/// corrupt one must be refused rather than misread: every table and every
/// entry is checked against the header that describes it (PE/COFF 6.3.2),
/// and a target inside the export directory is a forwarder name, not the
/// export's address.
fn exported_sdk_version(dll: &[u8]) -> Option<u32> {
    let u16_in = |bytes: &[u8], at: usize| Some(u16::from_le_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?));
    let u32_in = |bytes: &[u8], at: usize| Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?));
    let pe = u32_in(dll, 0x3c)? as usize;
    (dll.get(pe..pe.checked_add(4)?)? == b"PE\0\0").then_some(())?;
    let sections = usize::from(u16_in(dll, pe.checked_add(6)?)?);
    let optional = pe.checked_add(24)?;
    // PE32+ only: the export directory is the first of its data directories.
    (u16_in(dll, optional)? == 0x20b).then_some(())?;
    // An optional header too short to hold the count of directories and the
    // first one (108 and 112) ends before them: the bytes after it are the
    // section table's, so nothing there names a directory.
    let header = usize::from(u16_in(dll, pe.checked_add(20)?)?);
    let table = optional.checked_add(header)?;
    (header >= 120).then_some(())?;
    // No data directory is named (the field is padding, or holds none).
    (u32_in(dll, optional.checked_add(108)?)? >= 1).then_some(())?;
    let (exports_rva, exports_size) =
        (u32_in(dll, optional.checked_add(112)?)?, u32_in(dll, optional.checked_add(116)?)?);
    // A zero (or empty) directory exports nothing.
    (exports_rva != 0 && exports_size != 0).then_some(())?;
    let sections = sections.min(dll.len().saturating_sub(table) / 40);
    // Maps `rva` to the remaining file-backed bytes of its section.
    // Raw padding beyond a nonzero VirtualSize is not mapped into memory, and
    // virtual bytes past SizeOfRawData are zero-filled (absent from the file),
    // so bounding each lookup to the section's backed span stops an RVA or
    // multi-byte read from spilling into an adjacent section.
    let slice_at = |rva: u32| -> Option<&[u8]> {
        (0..sections).find_map(|i| {
            let s = table + i * 40;
            let (size, va, raw_size, raw) = (
                u32_in(dll, s + 8)?,
                u32_in(dll, s + 12)?,
                u32_in(dll, s + 16)?,
                u32_in(dll, s + 20)?,
            );
            // A corrupt or hostile header can hold a `va` near `u32::MAX`
            // whose end wraps; checked arithmetic treats that as no match.
            let _ = va.checked_add(size.max(raw_size))?;
            let backed = if size != 0 { size.min(raw_size) } else { raw_size };
            let delta = rva.checked_sub(va)?;
            if delta >= backed {
                return None;
            }
            let start = usize::try_from(raw.checked_add(delta)?).ok()?;
            let len = usize::try_from(backed - delta).ok()?;
            dll.get(start..start.checked_add(len)?)
        })
    };
    let exports = slice_at(exports_rva)?;
    exports.get(..40)?;
    // NumberOfFunctions, NumberOfNames, AddressOfFunctions, AddressOfNames,
    // AddressOfNameOrdinals (at 20, 24, 28, 32 and 36).
    let functions = u32_in(exports, 20)? as usize;
    // Names may alias the same function, so NumberOfNames can exceed
    // NumberOfFunctions. Bound the walk by the mapped name and ordinal tables
    // so a hostile count cannot spin past the table when the export is absent;
    // the ordinal check bounds the selected function slot.
    let raw_count = u32_in(exports, 24)? as usize;
    let functions_table = slice_at(u32_in(exports, 28)?)?;
    let names_table = slice_at(u32_in(exports, 32)?)?;
    let ordinals_table = slice_at(u32_in(exports, 36)?)?;
    let count = raw_count.min(names_table.len() / 4).min(ordinals_table.len() / 2);
    // The directory's own bytes hold forwarder names (`KERNEL32.Sleep`), so
    // a target that lands inside them is a forwarder, not the export.
    let forwarders = exports_rva.checked_add(exports_size)?;
    let forwarded = |rva: u32| (exports_rva..forwarders).contains(&rva);
    (0..count).find_map(|i| {
        let name = slice_at(u32_in(names_table, 4 * i)?)?;
        if name.get(..16)? != b"D3D12SDKVersion\0" {
            return None;
        }
        let ordinal = usize::from(u16_in(ordinals_table, 2 * i)?);
        if ordinal >= functions {
            return None;
        }
        let target = u32_in(functions_table, ordinal.checked_mul(4)?)?;
        if forwarded(target) {
            return None;
        }
        u32_in(slice_at(target)?, 0)
    })
}

/// A pointer to a constant string, as the export is declared in C
/// (`const char*`).
#[repr(transparent)]
pub struct Path(*const u8);
// SAFETY: it points to a constant.
unsafe impl Sync for Path {}

#[unsafe(no_mangle)]
#[used]
pub static D3D12SDKPath: Path = Path(c".\\D3D12\\".as_ptr().cast());

#[cfg(test)]
mod tests {
    use super::*;

    /// A file version `1.<sdk>.2.0` as `VS_FIXEDFILEINFO` holds it.
    fn fixed(major: u32, minor: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 32];
        bytes.extend_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
        bytes.extend_from_slice(&0x0001_0000_u32.to_le_bytes());
        bytes.extend_from_slice(&((major << 16) | minor).to_le_bytes());
        bytes.extend_from_slice(&0x0002_0000_u32.to_le_bytes());
        bytes
    }

    #[test]
    fn agility_runtimes_are_read_by_their_file_version_and_preview_is_rejected() {
        assert_eq!(agility_version(&fixed(1, 620)), Some(620));
        assert_eq!(agility_version(&fixed(1, 614)), Some(614));
        // Preview Agility SDKs (1.7xx) require Windows Developer Mode and cause
        // 0x887E0003 on retail Windows if requested automatically.
        assert_eq!(agility_version(&fixed(1, 715)), None);
        // Stray 4-byte signature without VS_FIXEDFILEINFO strucVersion 1.0 is ignored.
        let mut stray = vec![0u8; 16];
        stray.extend_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
        stray.extend_from_slice(&0xDEAD_BEEF_u32.to_le_bytes());
        stray.extend_from_slice(&((1u32 << 16) | 620).to_le_bytes());
        assert_eq!(agility_version(&stray), None);
    }

    #[test]
    fn retail_agility_pe_requires_matching_export_and_version_resource() {
        let mut ok_pe = synthetic_pe(0x1000, 0x60);
        ok_pe.extend_from_slice(&fixed(1, 620));
        assert_eq!(retail_agility_pe_version(&ok_pe), Some(620));

        let mut mismatched = synthetic_pe(0x1000, 0x60);
        mismatched.extend_from_slice(&fixed(1, 614));
        assert_eq!(retail_agility_pe_version(&mismatched), None);

        let no_resource = synthetic_pe(0x1000, 0x60);
        assert_eq!(retail_agility_pe_version(&no_resource), None);
    }

    #[test]
    fn a_system_file_version_is_no_agility_runtime() {
        assert_eq!(agility_version(&fixed(10, 0)), None);
        assert_eq!(agility_version(b"no version here"), None);
    }

    #[test]
    fn a_file_that_is_no_pe_exports_no_version() {
        assert_eq!(exported_sdk_version(&[0u8; 256]), None);
        assert_eq!(exported_sdk_version(b"MZ"), None);
    }

    /// A synthetic minimal PE32+ with one section mapping rva `va` (and the
    /// export directory built at it) to file offset 0x200, `size` bytes.
    fn synthetic_pe(va: u32, size: u32) -> Vec<u8> {
        let (pe, raw) = (0x80usize, 0x200usize);
        let optional = pe + 24;
        let table = optional + 120; // SizeOfOptionalHeader
        // The export directory is the first data directory, at rva `va`.
        let at = |rva: u32| raw + (rva.wrapping_sub(va)) as usize;
        let mut dll = vec![0u8; raw + size as usize];
        // The bytes to write, at rvas from `va`, as (rva, bytes) pairs.
        let mut writes: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut put = |rva: u32, bytes: Vec<u8>| writes.push((rva, bytes));
        dll[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        dll[pe..pe + 4].copy_from_slice(b"PE\0\0");
        dll[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
        dll[pe + 20..pe + 22].copy_from_slice(&120u16.to_le_bytes()); // SizeOfOptionalHeader
        dll[optional..optional + 2].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+
        dll[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
        dll[optional + 112..optional + 116].copy_from_slice(&va.to_le_bytes()); // export directory rva
        // ... and the size of its fixed part (the tables after it hold the
        // names; a forwarded target lands here, where a string is).
        dll[optional + 116..optional + 120].copy_from_slice(&0x28u32.to_le_bytes());
        // One name, "D3D12SDKVersion", whose function points at the value.
        // (Wrapping: a section whose end wraps u32 holds no export data.)
        put(va.wrapping_add(20), (1u32).to_le_bytes().to_vec()); // NumberOfFunctions
        put(va.wrapping_add(24), (1u32).to_le_bytes().to_vec()); // NumberOfNames
        put(va.wrapping_add(28), va.wrapping_add(0x28).to_le_bytes().to_vec()); // AddressOfFunctions
        put(va.wrapping_add(32), va.wrapping_add(0x2c).to_le_bytes().to_vec()); // AddressOfNames
        put(va.wrapping_add(36), va.wrapping_add(0x30).to_le_bytes().to_vec()); // AddressOfNameOrdinals
        put(va.wrapping_add(0x28), va.wrapping_add(0x42).to_le_bytes().to_vec());
        put(va.wrapping_add(0x2c), va.wrapping_add(0x32).to_le_bytes().to_vec());
        put(va.wrapping_add(0x30), (0u16).to_le_bytes().to_vec()); // ordinal 0
        put(va.wrapping_add(0x32), b"D3D12SDKVersion\0".to_vec());
        put(va.wrapping_add(0x42), (620u32).to_le_bytes().to_vec());
        // Only write what fits inside the section: a section whose end
        // wraps u32 holds no export data, and the parser must reject it.
        for (rva, bytes) in writes {
            let start = at(rva);
            if start + bytes.len() <= dll.len() {
                dll[start..start + bytes.len()].copy_from_slice(&bytes);
            }
        }
        // The single section header: VirtualSize, VirtualAddress,
        // SizeOfRawData, PointerToRawData.
        dll[table + 8..table + 12].copy_from_slice(&size.to_le_bytes());
        dll[table + 12..table + 16].copy_from_slice(&va.to_le_bytes());
        dll[table + 16..table + 20].copy_from_slice(&size.to_le_bytes());
        dll[table + 20..table + 24].copy_from_slice(&(raw as u32).to_le_bytes());
        dll
    }

    /// `synthetic_pe`'s header field at `at`, patched in a test.
    fn with(dll: &[u8], at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut patched = dll.to_vec();
        patched[at..at + bytes.len()].copy_from_slice(bytes);
        patched
    }

    #[test]
    fn a_well_formed_synthetic_pe32_exports_its_version() {
        assert_eq!(exported_sdk_version(&synthetic_pe(0x1000, 0x60)), Some(620));
    }

    #[test]
    fn a_section_whose_end_wraps_u32_exports_no_version() {
        // `va + size` overflows u32: checked arithmetic treats it as no
        // match rather than panicking (debug) or wrapping (release).
        assert_eq!(exported_sdk_version(&synthetic_pe(u32::MAX - 8, 16)), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_of_windows_own_direct3d_12_is_set_aside_for_system32s() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleFileNameW(module: *mut std::ffi::c_void, name: *mut u16, size: u32) -> u32;
        }
        let pre = super::DLI_NOTE_PRE_LOAD_LIBRARY;
        assert!(super::loads_system32s(pre, b"D3D12.dll", true) && super::loads_system32s(pre, b"d3d12.dll", true));
        assert!(!super::loads_system32s(pre, b"d3d12.dll", false), "nothing beside it, or not Windows' own");
        assert!(!super::loads_system32s(pre, b"dxgi.dll", true) && !super::loads_system32s(pre, b"D3D12Core.dll", true));
        assert!(!super::loads_system32s(0, b"d3d12.dll", true), "dliStartProcessing is not a load");

        // Windows' own file reads as one; a version resource of its numbering
        // without Microsoft's name, Microsoft's name in another numbering, and
        // no version resource do not.
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let own = std::fs::read(system.join("d3d12.dll")).unwrap();
        assert_eq!(super::windows_d3d12_version(&own).map(|v| v[0]), Some(10));
        let fixed = |v: [u32; 4]| -> Vec<u8> {
            let mut b = vec![0u8; 40];
            for w in [0xFEEF_04BD_u32, 0x0001_0000, (v[0] << 16) | v[1], (v[2] << 16) | v[3]] {
                b.extend_from_slice(&w.to_le_bytes());
            }
            b.extend_from_slice(&[0u8; 16]);
            b
        };
        let company: Vec<u8> = "Microsoft Corporation".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let windows_10_2004 = [fixed([10, 0, 19041, 423]), company.clone()].concat();
        assert_eq!(super::windows_d3d12_version(&windows_10_2004), Some([10, 0, 19041, 423]));
        assert_eq!(super::windows_d3d12_version(&fixed([10, 0, 19041, 423])), None);
        assert_eq!(super::windows_d3d12_version(&[fixed([2, 13, 0, 0]), company].concat()), None);
        assert_eq!(super::windows_d3d12_version(b"not a dll"), None);

        // and what the hook then loads is System32's
        let module = super::system32_d3d12();
        assert!(!module.is_null());
        let mut buf = [0u16; 1024];
        // SAFETY: a loaded module, its file name into a buffer of the given size.
        let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let path = String::from_utf16_lossy(&buf[..len]).to_ascii_lowercase();
        assert_eq!(path, system.join("d3d12.dll").to_string_lossy().to_ascii_lowercase());
    }

    #[test]
    fn an_optional_header_too_short_for_a_data_directory_exports_no_version() {
        // SizeOfOptionalHeader up to 120 bytes: the export directory's
        // bytes are the section table's there, so none is named.
        let dll = synthetic_pe(0x1000, 0x60);
        assert_eq!(exported_sdk_version(&with(&dll, 0x80 + 20, &112u16.to_le_bytes())), None);
    }

    #[test]
    fn no_data_directories_exports_no_version() {
        let dll = synthetic_pe(0x1000, 0x60);
        assert_eq!(exported_sdk_version(&with(&dll, 0x98 + 108, &0u32.to_le_bytes())), None);
    }

    #[test]
    fn an_empty_export_directory_exports_no_version() {
        let dll = synthetic_pe(0x1000, 0x60);
        // No rva, and no size, are both "no directory".
        assert_eq!(exported_sdk_version(&with(&dll, 0x98 + 112, &0u32.to_le_bytes())), None);
        assert_eq!(exported_sdk_version(&with(&dll, 0x98 + 116, &0u32.to_le_bytes())), None);
    }

    #[test]
    fn a_name_whose_ordinal_is_past_the_function_table_exports_no_version() {
        // One function slot, so ordinal 1 picks none. (Read anyway, it
        // would be the next table's bytes.)
        let dll = synthetic_pe(0x1000, 0x60);
        assert_eq!(exported_sdk_version(&with(&dll, 0x200 + 0x30, &1u16.to_le_bytes())), None);
    }

    #[test]
    fn a_directory_with_no_functions_exports_no_version() {
        // NumberOfNames still says one, but a name can only pick a function
        // slot, and there are none.
        let dll = synthetic_pe(0x1000, 0x60);
        assert_eq!(exported_sdk_version(&with(&dll, 0x200 + 20, &0u32.to_le_bytes())), None);
    }

    #[test]
    fn an_inflated_name_count_is_bounded_by_the_mapped_name_table() {
        // A hostile count must not be walked beyond the mapped name table.
        let dll = synthetic_pe(0x1000, 0x60);
        assert_eq!(exported_sdk_version(&with(&dll, 0x200 + 24, &u32::MAX.to_le_bytes())), Some(620));
    }

    #[test]
    fn multiple_names_may_alias_one_function() {
        let mut dll = synthetic_pe(0x1000, 0xa0);
        let va = 0x1000u32;
        // Two name pointers and two ordinal entries both select function 0.
        dll[0x200 + 24..0x200 + 28].copy_from_slice(&2u32.to_le_bytes());
        dll[0x200 + 28..0x200 + 32].copy_from_slice(&(va + 0x90).to_le_bytes());
        dll[0x200 + 32..0x200 + 36].copy_from_slice(&(va + 0x60).to_le_bytes());
        dll[0x200 + 36..0x200 + 40].copy_from_slice(&(va + 0x68).to_le_bytes());
        dll[0x200 + 0x60..0x200 + 0x64].copy_from_slice(&(va + 0x70).to_le_bytes());
        dll[0x200 + 0x64..0x200 + 0x68].copy_from_slice(&(va + 0x80).to_le_bytes());
        dll[0x200 + 0x68..0x200 + 0x6a].copy_from_slice(&0u16.to_le_bytes());
        dll[0x200 + 0x6a..0x200 + 0x6c].copy_from_slice(&0u16.to_le_bytes());
        dll[0x200 + 0x70..0x200 + 0x76].copy_from_slice(b"Alias\0");
        dll[0x200 + 0x80..0x200 + 0x90].copy_from_slice(b"D3D12SDKVersion\0");
        dll[0x200 + 0x90..0x200 + 0x94].copy_from_slice(&(va + 0x98).to_le_bytes());
        dll[0x200 + 0x98..0x200 + 0x9c].copy_from_slice(&620u32.to_le_bytes());
        assert_eq!(exported_sdk_version(&dll), Some(620));
    }

    #[test]
    fn a_forwarded_name_exports_no_version() {
        // The function's target lands inside the export directory, where a
        // forwarder name ("KERNEL32.Sleep") is a string, not the export's
        // address (PE/COFF 6.3.2).
        let dll = synthetic_pe(0x1000, 0x60);
        let inside = 0x1000u32 + 8; // the directory's TimeDateStamp field
        assert_eq!(exported_sdk_version(&with(&dll, 0x200 + 0x28, &inside.to_le_bytes())), None);
    }

    #[test]
    fn an_inflated_name_count_without_the_export_stops_at_the_table_end() {
        // Pre-fix, `(0..u32::MAX).find_map(...)` walked all 4,294,967,295
        // iterations whenever `D3D12SDKVersion` was absent.
        let mut dll = synthetic_pe(0x1000, 0x60);
        dll[0x200 + 24..0x200 + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        dll[0x200 + 0x32..0x200 + 0x42].copy_from_slice(b"OtherExportName\0");
        assert_eq!(exported_sdk_version(&dll), None);
    }

    #[test]
    fn a_target_in_a_sections_unbacked_virtual_tail_does_not_read_the_next_section() {
        // Section 0 has VirtualSize (0x100) > SizeOfRawData (0x60), followed on
        // disk by section 1 at file offset 0x260 holding `620u32`. An export
        // target at `va + 0x60` lies in section 0's zero-filled BSS tail and
        // must not map onto section 1's raw bytes.
        let mut dll = synthetic_pe(0x1000, 0x60);
        let table = 0x80 + 24 + 120;
        dll[0x80 + 6..0x80 + 8].copy_from_slice(&2u16.to_le_bytes()); // NumberOfSections
        dll[table + 8..table + 12].copy_from_slice(&0x100u32.to_le_bytes()); // sec 0 VirtualSize
        // Second section header at `table + 40`: va=0x2000, size=0x40, raw_size=0x40, raw=0x260.
        let sec1 = table + 40;
        dll[sec1 + 8..sec1 + 12].copy_from_slice(&0x40u32.to_le_bytes());
        dll[sec1 + 12..sec1 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        dll[sec1 + 16..sec1 + 20].copy_from_slice(&0x40u32.to_le_bytes());
        dll[sec1 + 20..sec1 + 24].copy_from_slice(&0x260u32.to_le_bytes());
        let mut sec1_bytes = vec![0u8; 0x40];
        sec1_bytes[0..4].copy_from_slice(&620u32.to_le_bytes());
        dll.extend_from_slice(&sec1_bytes);
        // Point function 0 into section 0's unbacked virtual tail (0x1060).
        dll[0x200 + 0x28..0x200 + 0x2c].copy_from_slice(&0x1060u32.to_le_bytes());
        assert_eq!(exported_sdk_version(&dll), None);
    }

    #[test]
    fn a_target_straddling_section_end_does_not_read_the_next_section() {
        // A 4-byte value starting 2 bytes before the end of section 0 must not
        // combine its trailing 2 bytes with the first 2 bytes of section 1.
        let mut dll = synthetic_pe(0x1000, 0x60);
        let table = 0x80 + 24 + 120;
        dll[0x80 + 6..0x80 + 8].copy_from_slice(&2u16.to_le_bytes());
        let sec1 = table + 40;
        dll[sec1 + 8..sec1 + 12].copy_from_slice(&0x40u32.to_le_bytes());
        dll[sec1 + 12..sec1 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        dll[sec1 + 16..sec1 + 20].copy_from_slice(&0x40u32.to_le_bytes());
        dll[sec1 + 20..sec1 + 24].copy_from_slice(&0x260u32.to_le_bytes());
        let val = 620u32.to_le_bytes();
        dll[0x25e..0x260].copy_from_slice(&val[0..2]);
        let mut sec1_bytes = vec![0u8; 0x40];
        sec1_bytes[0..2].copy_from_slice(&val[2..4]);
        dll.extend_from_slice(&sec1_bytes);
        dll[0x200 + 0x28..0x200 + 0x2c].copy_from_slice(&0x105eu32.to_le_bytes());
        assert_eq!(exported_sdk_version(&dll), None);
    }

    #[test]
    fn raw_padding_and_zero_virtual_size_sections_follow_pe_bounds() {
        let table = 0x80 + 24 + 120;
        // VirtualSize == 0 falls back to SizeOfRawData.
        let zero_vsize = with(&synthetic_pe(0x1000, 0x60), table + 8, &0u32.to_le_bytes());
        assert_eq!(exported_sdk_version(&zero_vsize), Some(620));

        // SizeOfRawData > VirtualSize (file alignment padding, as in real
        // Windows DLLs): exports inside VirtualSize work, while targets in the
        // raw padding past VirtualSize are refused.
        let mut padded = synthetic_pe(0x1000, 0x60);
        padded.resize(0x200 + 0x200, 0);
        padded[table + 16..table + 20].copy_from_slice(&0x200u32.to_le_bytes());
        assert_eq!(exported_sdk_version(&padded), Some(620));
        padded[0x260..0x264].copy_from_slice(&620u32.to_le_bytes());
        padded[0x200 + 0x28..0x200 + 0x2c].copy_from_slice(&0x1060u32.to_le_bytes());
        assert_eq!(exported_sdk_version(&padded), None);
    }
}
