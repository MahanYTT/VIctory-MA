//! Native mod DLL/ASI loader and MFG Unlocker loader for `victory`.
//!
//! - `VICTORY_MFG_UNLOCKER=1` (or `true`/`on`) or `VICTORY_MFG_UNLOCKER_DLL=<path>`: enables the
//!   built-in native MFG unlocker (`2x`–`6x` on RTX 40 Ada / RTX 50 Blackwell) and also loads
//!   an external MFG Unlocker DLL (`winmm.dll` or `MFGUnlocker.dll`) before the D3D12 device or
//!   Streamline initializes when present (picking Streamline automatically if external proxy +
//!   Streamline files exist on RTX 30/20-series GPUs via `fg_choice`).
//! - Built-in `mods\` loader: loads every `.dll` / `.asi` in `<victory-root>\mods`, `<exe-dir>\mods`,
//!   and `%LOCALAPPDATA%\victory\mods` (deduplicated by filename). Set `VICTORY_NO_MODS=1` to disable.
//!   The `.asi` files beside `ViceHook.dll` are left to ViceHook, which loads them itself,
//!   once it has loaded; if it fails to load, victory loads them as without it.
//! - A `winmm.dll` proxy beside `victory.exe`: `winmm.dll` is delay-loaded (`build.rs`), so it is
//!   loaded here, first, by its full path, instead of while Windows starts the process (the
//!   log and the run summary say which `winmm.dll` was loaded and from where).
//! - `VICTORY_HOST_NAME=<file name>` (`host_name`): the main module goes by that name while all of
//!   the above load, for mods that only start in a host program they know.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Non-system `winmm.dll` proxy loaded beside `victory.exe` by [`load_winmm`].
static WINMM_PROXY: OnceLock<PathBuf> = OnceLock::new();

/// `(mod_name, HMODULE)` for each mod loaded by [`load_mods`], used by
/// [`notify_game_ready`] to invoke optional `VictoryModOnGameReady` callbacks.
static LOADED_MODS: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());

#[cfg(windows)]
fn load_library_handle(path: &Path) -> Result<usize, u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW, LoadLibraryW,
    };

    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let wide: Vec<u16> = full.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 absolute path; search flags allow companion DLLs beside the mod.
    let mut handle = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    if handle.is_null() {
        // SAFETY: fallback plain LoadLibraryW for mods relying on process CWD/PATH search order.
        handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    }
    if handle.is_null() {
        Err(unsafe { GetLastError() })
    } else {
        Ok(handle as usize)
    }
}

#[cfg(windows)]
fn load_library(path: &Path) -> Result<(), u32> {
    load_library_handle(path).map(|_| ())
}

#[cfg(not(windows))]
fn load_library_handle(_path: &Path) -> Result<usize, u32> {
    Err(0)
}

#[cfg(not(windows))]
fn load_library(_path: &Path) -> Result<(), u32> {
    Err(0)
}

/// Whether an external MFG Unlocker DLL was loaded.
#[allow(dead_code)]
pub fn mfg_loaded() -> bool {
    victory_hle::mfg::external_loaded()
}

/// Whether MFG Unlocker is asked for: `VICTORY_MFG_UNLOCKER=1`/`true`/`on` (the
/// environment's, or the settings menu's start option),
/// `VICTORY_MFG_UNLOCKER_DLL`, or the unlocker itself in victory's folder
/// ([`mfg_installed`]).
fn mfg_asked() -> bool {
    victory_core::switch::env_os("VICTORY_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty())
        || victory_hle::mfg::enabled()
        || mfg_installed().is_some()
}


/// MFG Unlocker in victory's own folder (`bin\mfg`, `mfg`, or as `winmm.dll`
/// beside `victory.exe`), known by its version resource
/// (`fgtools::identify`), when nobody asked for it or against it. It is
/// then used as if `VICTORY_MFG_UNLOCKER=1` were set: a `winmm.dll` beside
/// `victory.exe` is loaded in any case ([`load_winmm`]), and an unlocker
/// loaded without the Streamline backend refuses DLSS frame generation
/// (`0xBAD00001`) and holds the menu at 2x. `VICTORY_MFG_UNLOCKER=0` (or
/// `false`, `off`, `no`) keeps this out.
fn mfg_installed() -> Option<PathBuf> {
    let found = crate::fgtools::found().unlocker.clone();
    installed_unlocker(
        found,
        victory_hle::mfg::explicitly_off(),
        victory_hle::mfg::enabled() || std::env::var_os("VICTORY_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()),
    )
}

/// [`mfg_installed`]'s rule: the unlocker `found` in victory's folder, unless
/// the user said off (`off`), or asked for an unlocker themselves (`asked`:
/// the search of [`mfg_candidates`] is theirs then, as before).
fn installed_unlocker(found: Option<PathBuf>, off: bool, asked: bool) -> Option<PathBuf> {
    found.filter(|_| !off && !asked)
}

/// Pushes `path` into `list` if no existing entry matches it case-insensitively.
fn push_unique_path(list: &mut Vec<PathBuf>, path: PathBuf) {
    let key = path.to_string_lossy().to_ascii_lowercase();
    if !list
        .iter()
        .any(|existing| existing.to_string_lossy().to_ascii_lowercase() == key)
    {
        list.push(path);
    }
}

/// Non-system `winmm.dll` proxy detected before [`load_mfg`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WinmmBeside {
    /// Already mapped into the process (e.g., pulled in by `nvapi64.dll`).
    AlreadyLoaded(PathBuf),
    /// Present on disk beside `victory.exe`, not yet mapped into the process.
    OnDisk(PathBuf),
}

#[cfg(windows)]
fn is_under_system_dir(path: &str, system_dir_lower: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower == system_dir_lower || lower.starts_with(&format!("{system_dir_lower}\\"))
}

/// Checks whether a non-system `winmm.dll` proxy is already loaded in the
/// process or sits beside `victory.exe`. Must run before [`load_mfg`] makes
/// its built-in vs external unlocker decision.
#[cfg(windows)]
fn detect_winmm_proxy() -> Option<WinmmBeside> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    if let Some(already) = WINMM_PROXY.get() {
        return Some(WinmmBeside::AlreadyLoaded(already.clone()));
    }

    let mut system = [0u16; 260];
    // SAFETY: our own buffer and its length.
    let n = unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) };
    if n == 0 || (n as usize) >= system.len() {
        return None;
    }
    let system_dir = String::from_utf16_lossy(&system[..n as usize]).to_ascii_lowercase();

    let name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
    // SAFETY: NUL-terminated UTF-16 module name.
    let module = unsafe { GetModuleHandleW(name.as_ptr()) };
    if !module.is_null() {
        let mut path = [0u16; 520];
        let loaded = module_file_name_string(module, &mut path);
        if !loaded.is_empty() && !is_under_system_dir(&loaded, &system_dir) {
            let pb = PathBuf::from(&loaded);
            let _ = WINMM_PROXY.set(pb.clone());
            return Some(WinmmBeside::AlreadyLoaded(pb));
        }
        return None;
    }

    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("winmm.dll")))
        .filter(|p| p.is_file())?;
    let beside_str = beside.to_string_lossy();
    (!is_under_system_dir(&beside_str, &system_dir)).then_some(WinmmBeside::OnDisk(beside))
}

#[cfg(not(windows))]
fn detect_winmm_proxy() -> Option<WinmmBeside> {
    None
}

/// Where an external MFG Unlocker DLL (`winmm.dll` or `MFGUnlocker.dll`) is
/// looked for, in order: `VICTORY_MFG_UNLOCKER_DLL` alone when set, else the
/// `mfg` folders, falling back to a `winmm.dll` proxy beside `victory.exe`.
fn mfg_candidates() -> Vec<PathBuf> {
    if let Some(explicit) = victory_core::switch::env_os("VICTORY_MFG_UNLOCKER_DLL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return vec![explicit];
    }
    let mut dirs = Vec::new();
    let mut bin_winmm = None;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            push_unique_path(&mut dirs, bin_dir.join("mfg"));
            if let Some(root) = bin_dir.parent() {
                push_unique_path(&mut dirs, root.join("mfg"));
            }
            bin_winmm = Some(bin_dir.join("winmm.dll"));
        }
    }
    if let Ok(home) = victory_core::config::default_home() {
        push_unique_path(&mut dirs, home.join("mfg"));
        push_unique_path(&mut dirs, home.join("mfg-unlocker"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        push_unique_path(&mut dirs, local.join("victory").join("mfg"));
        push_unique_path(&mut dirs, local.join("victory").join("mfg-unlocker"));
    }
    let mut candidates = Vec::new();
    for dir in dirs {
        push_unique_path(&mut candidates, dir.join("winmm.dll"));
        push_unique_path(&mut candidates, dir.join("MFGUnlocker.dll"));
    }
    if let Some(beside) = bin_winmm {
        push_unique_path(&mut candidates, beside);
    }
    candidates
}

/// What MFG Unlocker needs that is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// Streamline's files (`victory_hle::slfg::find_runtime`).
    Streamline,
    /// The unlocker's own `winmm.dll`.
    Proxy,
    Both,
}

/// What is done about the frame generation backend at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FgChoice {
    /// The Streamline backend is picked for the unlocker
    /// (`victory_hle::slfg::prefer`); else the backend is as without it.
    streamline: bool,
    /// What the one warning is of, if there is one.
    warn: Option<Missing>,
}

/// The frame generation backend with MFG Unlocker. The unlocker lets DLSS
/// frame generation through only once Streamline has started; on victory's own
/// NGX path it refuses every creation (`0xBAD00001`). So with the unlocker
/// asked for (`unlocker`), no backend named by the user (`backend_named`:
/// `VICTORY_FG_BACKEND` is set), Streamline's files found (`streamline`) and
/// the unlocker's `winmm.dll` found (`proxy`), Streamline is picked. A
/// backend the user named stands; without the unlocker nothing is done.
/// Whatever is missing is warned of once and the backend left as it was.
fn fg_choice(unlocker: bool, backend_named: bool, streamline: bool, proxy: bool) -> FgChoice {
    let leave = |warn| FgChoice { streamline: false, warn };
    if !unlocker {
        return leave(None);
    }
    if backend_named {
        // Streamline's own start says what it misses.
        return leave((!proxy).then_some(Missing::Proxy));
    }
    match (streamline, proxy) {
        (true, true) => FgChoice { streamline: true, warn: None },
        (false, true) => leave(Some(Missing::Streamline)),
        (true, false) => leave(Some(Missing::Proxy)),
        (false, false) => leave(Some(Missing::Both)),
    }
}

fn folders(paths: &[PathBuf]) -> String {
    let shown: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    if shown.is_empty() { "no folder".to_owned() } else { shown.join(", ") }
}

/// The one warning of [`fg_choice`]: each file missing, where it was looked
/// for and what follows, then what to do on a line of its own. `streamline` is what
/// `victory_hle::slfg::find_runtime` missed, `proxy` every path tried for the
/// unlocker's `winmm.dll`.
fn fg_warning(missing: Missing, streamline: Option<&victory_hle::slfg::MissingFile>, proxy: &[PathBuf]) -> String {
    let mut lines = Vec::new();
    if matches!(missing, Missing::Proxy | Missing::Both) {
        lines.push(format!(
            "MFG Unlocker: its winmm.dll was not found (looked for: {}), so it is not loaded",
            folders(proxy)
        ));
        lines.push("put it in %LOCALAPPDATA%\\victory\\mfg (or mfg\\ beside victory.exe), or set VICTORY_MFG_UNLOCKER_DLL to the file".to_owned());
    }
    if matches!(missing, Missing::Streamline | Missing::Both) {
        let nowhere: &[PathBuf] = &[];
        let (file, searched) = streamline.map_or(("sl.interposer.dll", nowhere), |m| (m.file, m.searched.as_slice()));
        lines.push(format!(
            "MFG Unlocker: Streamline's {file} was not found (looked in: {}), so frame generation stays on the ngx \
             backend, where the unlocker refuses DLSS frame generation",
            folders(searched)
        ));
        lines.push(
            "put sl.interposer.dll, sl.common.dll, sl.dlss_g.dll, sl.reflex.dll and sl.pcl.dll in \
             %LOCALAPPDATA%\\victory\\streamline (or streamline\\ beside victory.exe), or set VICTORY_STREAMLINE_DIR to their folder"
                .to_owned(),
        );
    }
    lines.join("\n  ")
}

/// On RTX 40 (`Ada`) and RTX 50 (`Blackwell`), prefer the built-in native MFG
/// unlocker unless `VICTORY_MFG_UNLOCKER_DLL` is explicitly set or a non-system
/// `winmm.dll` proxy sits beside `victory.exe` — never letting an installed
/// `%LOCALAPPDATA%\victory\mfg-unlocker\MFGUnlocker.dll` hijack RTX 40/50.
fn should_use_builtin_unlocker(
    has_folder_dll: bool,
    beside_winmm_proxy: bool,
    explicit_dll: bool,
    arch: victory_hle::mfg::Arch,
) -> bool {
    if explicit_dll || beside_winmm_proxy {
        return false;
    }
    match arch {
        victory_hle::mfg::Arch::Ada | victory_hle::mfg::Arch::Blackwell => true,
        victory_hle::mfg::Arch::AmpereTuring => false,
        victory_hle::mfg::Arch::Other => !has_folder_dll,
    }
}

/// Loads MFG Unlocker before D3D12 / Streamline initialization when
/// requested, and picks the frame generation backend it works with
/// ([`fg_choice`]).
pub fn load_mfg() {
    if !mfg_asked() {
        return;
    }
    let explicit_dll = victory_core::switch::env_os("VICTORY_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty());
    let beside_proxy = (!explicit_dll).then(detect_winmm_proxy).flatten();
    let installed = mfg_installed();
    if let Some(dll) = &installed {
        tracing::info!(
            path = %dll.display(),
            "MFG Unlocker found in victory's folder: used as with VICTORY_MFG_UNLOCKER=1 (VICTORY_MFG_UNLOCKER=0 keeps it out)"
        );
    }
    // Found without being asked for: that file alone, not another install's.
    let searched = installed.clone().map_or_else(mfg_candidates, |dll| vec![dll]);
    let folder_dll = searched.iter().find(|p| p.is_file()).cloned();
    let arch = victory_hle::mfg::arch();
    if installed.is_none()
        && should_use_builtin_unlocker(folder_dll.is_some(), beside_proxy.is_some(), explicit_dll, arch)
    {
        tracing::info!(
            ?arch,
            "VICTORY_MFG_UNLOCKER=1: built-in native MFG unlocker active (no external mfg\\winmm.dll needed on RTX 40/50)"
        );
        return;
    }
    // On Ada/Blackwell without VICTORY_MFG_UNLOCKER_DLL, only a non-system
    // `winmm.dll` proxy beside `victory.exe` opts into external loading — never
    // `%LOCALAPPDATA%\victory\mfg-unlocker\MFGUnlocker.dll`.
    let dll = if !explicit_dll
        && matches!(arch, victory_hle::mfg::Arch::Ada | victory_hle::mfg::Arch::Blackwell)
    {
        match &beside_proxy {
            Some(WinmmBeside::AlreadyLoaded(p) | WinmmBeside::OnDisk(p)) => Some(p.clone()),
            None => folder_dll,
        }
    } else {
        folder_dll
    };
    let backend_named = victory_core::switch::env_os("VICTORY_FG_BACKEND").is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let streamline = victory_hle::slfg::find_runtime();
    let has_proxy = dll.is_some() || beside_proxy.is_some();
    let choice = fg_choice(true, backend_named, streamline.is_ok(), has_proxy);
    if let Some(missing) = choice.warn {
        tracing::warn!("{}", fg_warning(missing, streamline.as_ref().err(), &searched));
    }
    if let Some(WinmmBeside::AlreadyLoaded(proxy)) = beside_proxy {
        victory_hle::mfg::set_external_loaded(true);
        if choice.streamline
            && let Ok(dir) = &streamline
        {
            victory_hle::slfg::prefer();
            tracing::info!(
                streamline = %dir.display(),
                "frame generation: Streamline backend picked for MFG Unlocker (VICTORY_FG_BACKEND is not set)"
            );
        }
        tracing::info!(
            path = %proxy.display(),
            "MFG Unlocker active via winmm.dll proxy already loaded beside victory.exe (Backspace opens its menu)"
        );
        eprintln!("MFG Unlocker active ({}). Backspace opens its menu.", proxy.display());
        warn_ampere_external_unlocker_dlss();
        return;
    }
    let Some(dll) = dll else { return };
    if streamline.is_err() && !backend_named {
        tracing::warn!(
            path = %dll.display(),
            "MFG Unlocker DLL not loaded because Streamline runtime is missing (avoids 0xBAD00001 on NGX)"
        );
        return;
    }
    match load_library(&dll) {
        Ok(()) => {
            victory_hle::mfg::set_external_loaded(true);
            if choice.streamline
                && let Ok(dir) = &streamline
            {
                victory_hle::slfg::prefer();
                tracing::info!(
                    streamline = %dir.display(),
                    "frame generation: Streamline backend picked for MFG Unlocker (VICTORY_FG_BACKEND is not set)"
                );
            }
            tracing::info!(path = %dll.display(), "MFG Unlocker loaded (Backspace opens its menu)");
            eprintln!("MFG Unlocker loaded ({}). Backspace opens its menu.", dll.display());
            warn_ampere_external_unlocker_dlss();
        }
        Err(code) => {
            tracing::warn!(path = %dll.display(), error = code, "MFG Unlocker failed to load");
            eprintln!("MFG Unlocker did not load (Windows error {code}): running without it.");
        }
    }
}

/// OptiScaler beside `victory.exe`, and an unlocker on a card it does not start
/// on by itself: what `fgtools::plan` says is logged, the Streamline backend
/// picked where OptiScaler answers for DLSS-G, and the menu's frame
/// generation status given OptiScaler's sentence. Call after [`load_mfg`]
/// and before the host device is made. Without OptiScaler and without an
/// external unlocker nothing is done.
fn note_fg_tools() {
    let found = crate::fgtools::found();
    let unlocker = victory_hle::mfg::external_loaded();
    if found.optiscaler.is_none() && !unlocker {
        return;
    }
    if let Some((dll, ini)) = &found.optiscaler {
        tracing::info!(path = %dll.display(), ini = ini.is_some(), "OptiScaler found beside victory.exe (not part of victory; docs/frame-generation.md)");
    }
    let backend = std::env::var("VICTORY_FG_BACKEND").ok().filter(|v| !v.trim().is_empty());
    let streamline = victory_hle::slfg::find_runtime();
    let plan = crate::fgtools::plan(
        found.optiscaler.as_ref().map(|(_, ini)| ini.as_ref()),
        crate::fgtools::Run {
            unlocker,
            arch: victory_hle::mfg::arch(),
            backend: backend.as_deref(),
            streamline: streamline.as_ref().map(|_| ()),
        },
    );
    for (level, line) in &plan.lines {
        match level {
            crate::fgtools::Level::Info => tracing::info!("{line}"),
            crate::fgtools::Level::Warn => tracing::warn!("{line}"),
        }
    }
    if plan.streamline {
        victory_hle::slfg::prefer();
    }
    if let Some(note) = plan.note {
        victory_hle::mfg::set_optiscaler(note);
    }
}

/// External MFG Unlocker detours NGX; on Ampere/Turing that often breaks victory's
/// direct DLSS SuperSampling init (`0xBAD00004`) while Streamline FG still works
/// (#818, #1080). Ada/Blackwell use the built-in unlocker path above and skip this.
fn warn_ampere_external_unlocker_dlss() {
    if !matches!(victory_hle::mfg::arch(), victory_hle::mfg::Arch::AmpereTuring) {
        return;
    }
    tracing::warn!(
        "MFG Unlocker (external): on RTX 20/30 the unlocker's NGX detours often make VIctory-MA's DLSS \
         upscaler fail with 0xBAD00004; Streamline frame generation still works. For DLSS \
         SuperSampling without that error, unset VICTORY_MFG_UNLOCKER or remove the unlocker DLL \
         (see #818 / #1080)."
    );
}

/// Plugin hosts that load every `.asi` in their own folder themselves (lowercase
/// file names). ViceHook's `loadPlugins` loads each `*.asi` beside `ViceHook.dll`
/// from a copy in `%TEMP%`, so that Insert can reload them.
const ASI_HOSTS: &[&str] = &["vicehook.dll"];

/// What happened to one mod file in [`load_folders`].
#[derive(Debug, PartialEq, Eq)]
enum ModEvent {
    /// Loaded by VIctory-MA.
    Loaded(PathBuf),
    /// `LoadLibraryW` failed with this Windows error.
    Failed(PathBuf, u32),
    /// An `.asi` beside a plugin host ([`ASI_HOSTS`]) that VIctory-MA loaded: the
    /// host loads it. Loaded directly as well, it would run twice (once from the
    /// mods folder, once from the host's copy), or fail with error 126 when it
    /// sorts before the host DLL it imports.
    LeftToHost { asi: PathBuf, host: PathBuf },
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn file_stem(path: &Path) -> String {
    path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Loads the mods of `folders` (each one's `.dll` and `.asi` files, the
/// folders in search order) with `load`, by file name within a folder, a file
/// name already seen in an earlier folder skipped, and tells `event` what
/// happened to each. In a folder with a plugin host loaded (one that is
/// not a duplicate of a host in an earlier folder), the `.asi` files wait for
/// the host's result: left to the host once it has loaded, else loaded
/// after it, as without a host.
fn load_folders(
    folders: Vec<Vec<PathBuf>>,
    mut load: impl FnMut(&Path) -> Result<(), u32>,
    mut event: impl FnMut(ModEvent),
) {
    let lower = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase());
    let mut seen: HashSet<String> = HashSet::new();
    let mut load_one = |path: PathBuf, event: &mut dyn FnMut(ModEvent)| -> bool {
        match load(&path) {
            Ok(()) => {
                event(ModEvent::Loaded(path));
                true
            }
            Err(code) => {
                event(ModEvent::Failed(path, code));
                false
            }
        }
    };
    for mut files in folders {
        files.sort();
        let host = files
            .iter()
            .find(|p| lower(p).is_some_and(|n| ASI_HOSTS.contains(&n.as_str()) && !seen.contains(&n)))
            .cloned();
        let mut waiting: Vec<PathBuf> = Vec::new();
        let mut host_loaded = false;
        for path in files {
            let Some(name) = lower(&path) else { continue };
            if !seen.insert(name) {
                continue;
            }
            if host.is_some() && has_ext(&path, "asi") {
                waiting.push(path);
            } else if host.as_ref() == Some(&path) {
                host_loaded = load_one(path, &mut event);
            } else {
                load_one(path, &mut event);
            }
        }
        for asi in waiting {
            match &host {
                Some(host) if host_loaded => event(ModEvent::LeftToHost { asi, host: host.clone() }),
                _ => {
                    load_one(asi, &mut event);
                }
            }
        }
    }
}

/// Loads `.dll` and `.asi` mods from `VICTORY_MODS_DIR`, `<game-dir>\mods`,
/// `%LOCALAPPDATA%\victory\mods`, `<exe-dir>\mods`, and `<root>\mods` ([`load_folders`]).
pub fn load_mods(game_dir: Option<&Path>) {
    if victory_core::switch::env("VICTORY_NO_MODS").is_some_and(|v| v.trim() == "1") {
        return;
    }
    let mut dirs = Vec::new();
    if let Some(custom) = victory_core::config::env_path("VICTORY_MODS_DIR") {
        push_unique_path(&mut dirs, custom);
    }
    if let Some(game) = game_dir {
        push_unique_path(&mut dirs, game.join("mods"));
    }
    if let Ok(home) = victory_core::config::default_home() {
        push_unique_path(&mut dirs, home.join("mods"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            if bin_dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("bin"))
                && let Some(root) = bin_dir.parent()
            {
                push_unique_path(&mut dirs, root.join("mods"));
            }
            push_unique_path(&mut dirs, bin_dir.join("mods"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        push_unique_path(&mut dirs, local.join("victory").join("mods"));
    }

    let folders: Vec<Vec<PathBuf>> = dirs
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && (has_ext(p, "dll") || has_ext(p, "asi")))
                .collect()
        })
        .collect();

    load_folders(
        folders,
        |path| {
            let handle = load_library_handle(path)?;
            LOADED_MODS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((file_stem(path), handle));
            Ok(())
        },
        |event| match event {
            ModEvent::Loaded(dll) => {
                let name = file_stem(&dll);
                tracing::info!(mod_name = %name, path = %dll.display(), "mod loaded");
                eprintln!("Mod {name} loaded ({}).", dll.display());
            }
            ModEvent::Failed(dll, code) => {
                let name = file_stem(&dll);
                tracing::warn!(mod_name = %name, path = %dll.display(), error = code, "mod failed to load");
                eprintln!("Mod {name} did not load (Windows error {code}): running without it.");
            }
            ModEvent::LeftToHost { asi, host } => {
                let name = file_stem(&asi);
                let host_file = host.file_name().unwrap_or_default().to_string_lossy();
                tracing::info!(
                    mod_name = %name,
                    path = %asi.display(),
                    host = %host.display(),
                    "mod left to its plugin host"
                );
                eprintln!("Mod {name}: left to {host_file}, which loads the .asi files beside it.");
            }
        },
    );
}

/// Notifies loaded mods that expose an optional `VictoryModOnGameReady` C ABI export
/// once the title image is mapped and VIctory-MA's hooks are in place, right before
/// the title's main thread starts.
pub fn notify_game_ready(image_base: usize, image_size: usize, blake3_hex: &str) {
    #[cfg(windows)]
    {
        use std::ffi::{CString, c_char};
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        let mods = LOADED_MODS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if mods.is_empty() {
            return;
        }
        let Ok(c_hash) = CString::new(blake3_hex) else { return };
        type OnGameReady = unsafe extern "C" fn(usize, usize, *const c_char);
        type ModInputCapture = extern "C" fn() -> u32;
        for (name, handle) in mods {
            // SAFETY: `handle` is a live HMODULE loaded into this process by `load_mods`.
            let cap_proc =
                unsafe { GetProcAddress(handle as *mut _, c"VictoryModInputCapture".as_ptr().cast()) };
            if let Some(f) = cap_proc {
                // SAFETY: optional export adheres to `extern "C" fn() -> u32`.
                let cb: ModInputCapture = unsafe { std::mem::transmute(f) };
                victory_hle::modules::gameinput::register_mod_input_capture(cb);
            }
            // SAFETY: `handle` is a live HMODULE loaded into this process by `load_mods`.
            let proc = unsafe { GetProcAddress(handle as *mut _, c"VictoryModOnGameReady".as_ptr().cast()) };
            if let Some(f) = proc {
                tracing::info!(
                    mod_name = %name,
                    image_base = format_args!("{image_base:#x}"),
                    image_size = format_args!("{image_size:#x}"),
                    "mod: calling VictoryModOnGameReady"
                );
                // SAFETY: optional export adheres to `extern "C" fn(usize, usize, *const c_char)`.
                let cb: OnGameReady = unsafe { std::mem::transmute(f) };
                unsafe { cb(image_base, image_size, c_hash.as_ptr()) };
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (image_base, image_size, blake3_hex);
    }
}

/// Loads MFG Unlocker, `winmm.dll` (a proxy beside `victory.exe`, else Windows'
/// own), and `mods\`, in that order. `host` (from `host_name::apply`,
/// called before anything else that can load a mod) is dropped, and the main
/// module's real name back, when they are loaded.
pub fn load_all(host: crate::host_name::Guard, game_dir: Option<&Path>) {
    load_mfg();
    note_fg_tools();
    load_winmm(host.shown_as());
    load_mods(game_dir);
    drop(host);
}

/// Loads (or finds) `winmm.dll` and says which one it is: the proxy beside
/// `victory.exe`, loaded by its full path, or Windows' own. Skips loading if
/// an external MFG Unlocker already loaded.
#[cfg(windows)]
fn load_winmm(host_name: Option<&str>) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    if victory_hle::mfg::external_loaded() {
        let name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
        // SAFETY: NUL-terminated name.
        let module = unsafe { GetModuleHandleW(name.as_ptr()) };
        if !module.is_null() {
            let mut path = [0u16; 520];
            let path = module_file_name_string(module, &mut path);
            let host = host_name.map_or("real name".to_owned(), |n| format!("shown as {n}"));
            tracing::info!(path = %path, host = %host, "winmm.dll already loaded by MFG Unlocker");
            println!("mods           winmm.dll: {path} (MFG Unlocker, already loaded); program {host} while it loaded");
        } else {
            tracing::debug!("mods: skipping load_winmm (external MFG Unlocker already active)");
        }
        return;
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("winmm.dll")))
        .filter(|p| p.is_file());
    let name = wide("winmm.dll".as_ref());
    // SAFETY: NUL-terminated name.
    let mut module = unsafe { GetModuleHandleW(name.as_ptr()) };
    let already = !module.is_null();
    if module.is_null() {
        let target = beside.as_ref().map_or(name.clone(), |p| wide(p.as_os_str()));
        // SAFETY: NUL-terminated path or name.
        module = unsafe { LoadLibraryW(target.as_ptr()) };
    }
    if module.is_null() {
        tracing::warn!("winmm.dll did not load");
        eprintln!("mods: winmm.dll did not load.");
        return;
    }
    let mut path = [0u16; 520];
    let path = module_file_name_string(module, &mut path);
    let mut system = [0u16; 260];
    // SAFETY: our own buffer and its length.
    let n = unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) };
    let system = String::from_utf16_lossy(&system[..n as usize]).to_ascii_lowercase();
    let is_system = is_under_system_dir(&path, &system);
    if !is_system {
        let _ = WINMM_PROXY.set(PathBuf::from(&path));
    }
    let kind = if is_system { "Windows' own" } else { "proxy beside victory.exe" };
    let when = if already { "already loaded at startup" } else { "loaded now" };
    let host = host_name.map_or("real name".to_owned(), |n| format!("shown as {n}"));
    tracing::info!(path = %path, kind, when, host = %host, "winmm.dll");
    println!("mods           winmm.dll: {path} ({kind}, {when}); program {host} while it loaded");
    if !is_system && !mfg_asked() {
        tracing::info!(
            "if this winmm.dll is MFG Unlocker, enable F10 / F1 -> Frames -> MFG Unlocker, under Compatibility mods (or VICTORY_MFG_UNLOCKER=1) and place Streamline DLLs in %LOCALAPPDATA%\\victory\\streamline\\"
        );
    }
    if is_system && beside.is_some() {
        tracing::warn!("a winmm.dll beside victory.exe exists, but Windows' own is the one loaded");
        println!("mods           winmm.dll beside victory.exe NOT in use: Windows' own was loaded first");
    }
}

#[cfg(not(windows))]
fn load_winmm(_host_name: Option<&str>) {}

/// The longest path Windows supports, in UTF-16 units: the cap for buffer growth.
const MAX_PATH_UNITS: usize = 32_768;

/// The full path of `module` as a `String`, growing the buffer past 520 units when needed.
#[cfg(windows)]
fn module_file_name_string(module: windows_sys::Win32::Foundation::HMODULE, buf: &mut [u16]) -> String {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;

    module_path_growing(buf, |b| {
        // SAFETY: our own buffer and its length.
        unsafe { GetModuleFileNameW(module, b.as_mut_ptr(), b.len() as u32) as usize }
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
fn module_path_growing(buf: &mut [u16], mut get: impl FnMut(&mut [u16]) -> usize) -> String {
    let n = get(buf);
    if n < buf.len() {
        return String::from_utf16_lossy(&buf[..n]);
    }
    let truncated = String::from_utf16_lossy(buf).trim_end_matches('\0').to_owned();
    let mut cap = buf.len();
    while cap < MAX_PATH_UNITS {
        cap = (cap.max(1) * 2).min(MAX_PATH_UNITS);
        let mut big = vec![0u16; cap];
        let n = get(&mut big);
        if n == 0 {
            break;
        }
        if n < cap {
            return String::from_utf16_lossy(&big[..n]);
        }
    }
    truncated
}

#[cfg(test)]
mod load_folders_tests {
    use super::*;

    fn folder(dir: &str, files: &[&str]) -> Vec<PathBuf> {
        files.iter().map(|f| Path::new(dir).join(f)).collect()
    }

    /// Runs [`load_folders`] with a stand-in loader that fails with error 126
    /// for the file names in `failing`: the paths it was asked to load, in
    /// order, and the events.
    fn run(folders: Vec<Vec<PathBuf>>, failing: &[&str]) -> (Vec<PathBuf>, Vec<ModEvent>) {
        let mut asked = Vec::new();
        let mut events = Vec::new();
        load_folders(
            folders,
            |path| {
                asked.push(path.to_path_buf());
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if failing.iter().any(|f| f.eq_ignore_ascii_case(&name)) { Err(126) } else { Ok(()) }
            },
            |event| events.push(event),
        );
        (asked, events)
    }

    fn loaded(path: &str) -> ModEvent {
        ModEvent::Loaded(PathBuf::from(path))
    }

    fn left(asi: &str, host: &str) -> ModEvent {
        ModEvent::LeftToHost { asi: PathBuf::from(asi), host: PathBuf::from(host) }
    }

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn asi_beside_a_loaded_vicehook_are_left_to_it_whatever_their_name_sorts_as() {
        // Kerosene.asi sorts before ViceHook.dll (it failed with 126); ViceMenu.asi,
        // which ships with ViceHook, sorts after it (it was loaded twice).
        let mods = folder(r"C:\VIctory\mods", &["ViceMenu.asi", "ViceHook.dll", "Kerosene.asi"]);
        let (asked, events) = run(vec![mods], &[]);
        assert_eq!(asked, paths(&[r"C:\VIctory\mods\ViceHook.dll"]));
        assert_eq!(
            events,
            [
                loaded(r"C:\VIctory\mods\ViceHook.dll"),
                left(r"C:\VIctory\mods\Kerosene.asi", r"C:\VIctory\mods\ViceHook.dll"),
                left(r"C:\VIctory\mods\ViceMenu.asi", r"C:\VIctory\mods\ViceHook.dll"),
            ]
        );
    }

    #[test]
    fn when_vicehook_fails_to_load_victory_loads_the_asi_itself_as_before() {
        // ViceHook.dll missing a dependency (126): nothing will load its folder's
        // .asi, so victory tries each, after the host, as it did without a host.
        let mods = folder(r"C:\VIctory\mods", &["ViceMenu.asi", "ViceHook.dll", "Trainer.asi"]);
        let (asked, events) = run(vec![mods], &["ViceHook.dll"]);
        assert_eq!(
            asked,
            paths(&[r"C:\VIctory\mods\ViceHook.dll", r"C:\VIctory\mods\Trainer.asi", r"C:\VIctory\mods\ViceMenu.asi"])
        );
        assert_eq!(
            events,
            [
                ModEvent::Failed(PathBuf::from(r"C:\VIctory\mods\ViceHook.dll"), 126),
                loaded(r"C:\VIctory\mods\Trainer.asi"),
                loaded(r"C:\VIctory\mods\ViceMenu.asi"),
            ]
        );
    }

    #[test]
    fn the_dlls_of_a_host_folder_still_load_in_name_order() {
        let mods = folder(r"C:\VIctory\mods", &["zeta.dll", "Kerosene.asi", "ViceHook.dll", "alpha.dll"]);
        let (asked, _) = run(vec![mods], &[]);
        // Byte order, as before: upper case sorts before lower case.
        assert_eq!(
            asked,
            paths(&[r"C:\VIctory\mods\ViceHook.dll", r"C:\VIctory\mods\alpha.dll", r"C:\VIctory\mods\zeta.dll"])
        );
    }

    #[test]
    fn the_host_is_found_whatever_its_case() {
        let mods = folder(r"C:\VIctory\mods", &["vicehook.DLL", "Kerosene.ASI"]);
        let (_, events) = run(vec![mods], &[]);
        assert_eq!(
            events,
            [loaded(r"C:\VIctory\mods\vicehook.DLL"), left(r"C:\VIctory\mods\Kerosene.ASI", r"C:\VIctory\mods\vicehook.DLL")]
        );
    }

    #[test]
    fn without_a_host_every_dll_and_asi_is_loaded_as_before() {
        let mods = folder(r"C:\VIctory\mods", &["worldsmith.dll", "Trainer.asi"]);
        let (asked, events) = run(vec![mods], &["worldsmith.dll"]);
        assert_eq!(asked, paths(&[r"C:\VIctory\mods\Trainer.asi", r"C:\VIctory\mods\worldsmith.dll"]));
        assert_eq!(
            events,
            [loaded(r"C:\VIctory\mods\Trainer.asi"), ModEvent::Failed(PathBuf::from(r"C:\VIctory\mods\worldsmith.dll"), 126)]
        );
    }

    #[test]
    fn a_host_leaves_only_the_asi_of_its_own_folder() {
        // ViceHook loads the .asi beside it, not those of the other mods folders.
        let root = folder(r"C:\VIctory\mods", &["ViceHook.dll", "Kerosene.asi", "helper.dll"]);
        let local = folder(r"C:\Users\me\AppData\Local\victory\mods", &["Other.asi"]);
        let (_, events) = run(vec![root, local], &[]);
        assert_eq!(
            events,
            [
                loaded(r"C:\VIctory\mods\ViceHook.dll"),
                loaded(r"C:\VIctory\mods\helper.dll"),
                left(r"C:\VIctory\mods\Kerosene.asi", r"C:\VIctory\mods\ViceHook.dll"),
                loaded(r"C:\Users\me\AppData\Local\victory\mods\Other.asi"),
            ]
        );
    }

    #[test]
    fn a_duplicate_host_victory_skips_does_not_leave_its_folders_asi() {
        // The second ViceHook.dll is skipped as a duplicate, so it loads nothing:
        // the .asi beside it is loaded by victory.
        let root = folder(r"C:\VIctory\mods", &["ViceHook.dll"]);
        let bin = folder(r"C:\VIctory\bin\mods", &["ViceHook.dll", "Plugin.asi"]);
        let (_, events) = run(vec![root, bin], &[]);
        assert_eq!(events, [loaded(r"C:\VIctory\mods\ViceHook.dll"), loaded(r"C:\VIctory\bin\mods\Plugin.asi")]);
    }

    #[test]
    fn a_file_name_seen_in_an_earlier_folder_is_skipped() {
        let root = folder(r"C:\VIctory\mods", &["ViceHook.dll", "Kerosene.asi"]);
        let local = folder(r"C:\Users\me\AppData\Local\victory\mods", &["kerosene.asi", "worldsmith.dll"]);
        let (_, events) = run(vec![root, local], &[]);
        assert_eq!(
            events,
            [
                loaded(r"C:\VIctory\mods\ViceHook.dll"),
                left(r"C:\VIctory\mods\Kerosene.asi", r"C:\VIctory\mods\ViceHook.dll"),
                loaded(r"C:\Users\me\AppData\Local\victory\mods\worldsmith.dll"),
            ]
        );
    }
}

#[cfg(test)]
mod fg_choice_tests {
    use super::*;

    const LEFT: FgChoice = FgChoice { streamline: false, warn: None };

    #[test]
    fn without_the_unlocker_nothing_is_picked_or_warned_of() {
        for backend_named in [false, true] {
            for streamline in [false, true] {
                for proxy in [false, true] {
                    assert_eq!(
                        fg_choice(false, backend_named, streamline, proxy),
                        LEFT,
                        "backend named {backend_named}, Streamline {streamline}, proxy {proxy}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_backend_the_user_named_is_never_replaced() {
        for streamline in [false, true] {
            assert_eq!(fg_choice(true, true, streamline, true), LEFT, "Streamline {streamline}");
            assert_eq!(
                fg_choice(true, true, streamline, false),
                FgChoice { streamline: false, warn: Some(Missing::Proxy) },
                "Streamline {streamline}"
            );
        }
    }

    #[test]
    fn streamline_is_picked_with_the_unlocker_when_both_are_found() {
        assert_eq!(fg_choice(true, false, true, true), FgChoice { streamline: true, warn: None });
    }

    #[test]
    fn what_is_missing_is_warned_of_and_the_backend_left() {
        assert_eq!(fg_choice(true, false, false, true), FgChoice { streamline: false, warn: Some(Missing::Streamline) });
        assert_eq!(fg_choice(true, false, true, false), FgChoice { streamline: false, warn: Some(Missing::Proxy) });
        assert_eq!(fg_choice(true, false, false, false), FgChoice { streamline: false, warn: Some(Missing::Both) });
    }

    #[test]
    fn streamline_is_picked_in_one_combination_of_sixteen() {
        let mut picked = 0;
        for bits in 0..16u32 {
            let on = |bit: u32| bits & (1 << bit) != 0;
            let choice = fg_choice(on(0), on(1), on(2), on(3));
            // Never both a pick and a warning.
            assert!(!(choice.streamline && choice.warn.is_some()), "{bits:04b}");
            picked += u32::from(choice.streamline);
        }
        assert_eq!(picked, 1);
    }

    fn missed(file: &'static str, searched: &[&str]) -> victory_hle::slfg::MissingFile {
        victory_hle::slfg::MissingFile { file, searched: searched.iter().map(PathBuf::from).collect() }
    }

    #[test]
    fn the_warning_names_the_missing_streamline_file_and_its_folders() {
        let streamline = missed("sl.interposer.dll", &[r"C:\VIctory\bin\streamline", r"C:\VIctory\bin\dlss"]);
        let text = fg_warning(Missing::Streamline, Some(&streamline), &[]);
        assert!(text.contains("Streamline's sl.interposer.dll was not found"), "{text}");
        assert!(text.contains(r"C:\VIctory\bin\streamline, C:\VIctory\bin\dlss"), "{text}");
        assert!(text.contains("VICTORY_STREAMLINE_DIR"), "{text}");
        assert!(!text.contains("winmm.dll"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    #[test]
    fn the_warning_names_a_missing_plugin_in_the_folder_found() {
        let streamline = missed("sl.dlss_g.dll", &[r"D:\sl"]);
        let text = fg_warning(Missing::Streamline, Some(&streamline), &[]);
        assert!(text.contains(r"Streamline's sl.dlss_g.dll was not found (looked in: D:\sl)"), "{text}");
    }

    #[test]
    fn the_warning_names_the_missing_proxy_and_where_it_was_looked_for() {
        let proxy = [PathBuf::from(r"C:\VIctory\bin\mfg\winmm.dll"), PathBuf::from(r"C:\VIctory\mfg\winmm.dll")];
        let text = fg_warning(Missing::Proxy, None, &proxy);
        assert!(text.contains(r"looked for: C:\VIctory\bin\mfg\winmm.dll, C:\VIctory\mfg\winmm.dll"), "{text}");
        assert!(text.contains("VICTORY_MFG_UNLOCKER_DLL"), "{text}");
        assert!(!text.contains("Streamline"), "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    #[test]
    fn the_warning_of_both_says_each_and_what_to_do_on_indented_lines() {
        let streamline = missed("sl.interposer.dll", &[r"C:\VIctory\bin\streamline"]);
        let proxy = [PathBuf::from(r"C:\VIctory\bin\mfg\winmm.dll")];
        let text = fg_warning(Missing::Both, Some(&streamline), &proxy);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].contains("winmm.dll") && lines[2].contains("Streamline's sl.interposer.dll"), "{text}");
        assert!(!lines[0].starts_with(' ') && lines[1..].iter().all(|l| l.starts_with("  ")), "{text}");
    }

    /// The pack's `winmm.dll` dropped into `bin` with the menu's MFG
    /// Unlocker option off: loaded by `load_winmm` all the same, and then
    /// frame generation stood at 2x on the NGX path.
    #[test]
    fn an_unlocker_in_victorys_folder_is_used_unless_said_off_or_asked_for_otherwise() {
        let dll = || Some(PathBuf::from("winmm.dll"));
        assert_eq!(installed_unlocker(dll(), false, false), dll());
        assert_eq!(installed_unlocker(dll(), true, false), None, "VICTORY_MFG_UNLOCKER=0");
        assert_eq!(installed_unlocker(dll(), false, true), None, "asked for: the usual search");
        assert_eq!(installed_unlocker(None, false, false), None, "a stock folder");
    }

    #[test]
    fn builtin_short_circuit_respects_explicit_dll_beside_proxy_and_ampere_turing() {
        use victory_hle::mfg::Arch;
        // Ada/Blackwell use the built-in unlocker even when an external folder DLL
        // (e.g. `%LOCALAPPDATA%\victory\mfg-unlocker\MFGUnlocker.dll`) is installed.
        assert!(should_use_builtin_unlocker(false, false, false, Arch::Ada));
        assert!(should_use_builtin_unlocker(true, false, false, Arch::Ada));
        assert!(should_use_builtin_unlocker(false, false, false, Arch::Blackwell));
        assert!(should_use_builtin_unlocker(true, false, false, Arch::Blackwell));
        // Explicit VICTORY_MFG_UNLOCKER_DLL or a non-system winmm.dll beside victory.exe
        // opts out of the built-in unlocker on Ada/Blackwell.
        assert!(!should_use_builtin_unlocker(false, false, true, Arch::Ada));
        assert!(!should_use_builtin_unlocker(false, true, false, Arch::Ada));
        assert!(!should_use_builtin_unlocker(false, false, true, Arch::Blackwell));
        assert!(!should_use_builtin_unlocker(false, true, false, Arch::Blackwell));
        // Ampere/Turing always require the external unlocker path.
        assert!(!should_use_builtin_unlocker(false, false, false, Arch::AmpereTuring));
        assert!(!should_use_builtin_unlocker(true, false, false, Arch::AmpereTuring));
    }

    #[test]
    fn mfg_candidates_are_deduplicated_and_fall_back_to_winmm_beside_exe() {
        if victory_core::switch::env_os("VICTORY_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()) {
            return;
        }
        let cands = mfg_candidates();
        let mut seen = HashSet::new();
        for p in &cands {
            let key = p.to_string_lossy().to_ascii_lowercase();
            assert!(seen.insert(key), "duplicate mfg candidate: {}", p.display());
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(bin_dir) = exe.parent()
        {
            assert_eq!(cands.last(), Some(&bin_dir.join("winmm.dll")));
        }
    }

    #[test]
    fn module_path_grows_past_truncation_and_drops_trailing_nul() {
        let mut sizes = Vec::new();
        let mut buf = [0u16; 520];
        let path = super::module_path_growing(&mut buf, |b| {
            sizes.push(b.len());
            let len = 3000;
            let n = len.min(b.len());
            b[..n].fill(u16::from(b'a'));
            if len + 1 > b.len() {
                b[b.len() - 1] = 0;
                b.len()
            } else {
                len
            }
        });
        assert_eq!(path.len(), 3000);
        assert_eq!(sizes, [520, 1040, 2080, 4160]);
    }
}
