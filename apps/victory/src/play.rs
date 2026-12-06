//! `victory play`, and `victory` started with no command at all (a double
//! click): the title with the settings this fork plays with, so that the
//! program alone, put beside the title's `game_scarlett_master.exe`, is all
//! there is to start. What `scripts\play-nvidia.ps1` does, built in.
//!
//! Nothing is written beside the program or into the title's folder: the
//! settings the F1 menu saves (`victory-settings.txt`), the logs and NVIDIA's
//! files are kept under `%LOCALAPPDATA%\victory`, where the caches and the
//! saves already are.
//!
//! NVIDIA's DLSS and frame generation files are NVIDIA's and are not part of
//! this program. Where they are missing, the first start asks once whether to
//! fetch them from NVIDIA's own GitHub (`victory get-dlss` does it later);
//! without them the title runs with its own upscaling.
//!
//! AMD's FSR 3 frame generation files are AMD's, likewise: on a card without
//! DLSS Frame Generation (or with FSR 3 chosen in F1) the first start asks
//! once whether to fetch them from AMD's own GitHub (`victory get-fsr`).
//!
//! The one thing that goes beside the program: on a PC whose Direct3D 12 runs
//! no shader model 6.6 (Windows 10's own stops at 6.5), Microsoft's newer
//! runtime, `D3D12\D3D12Core.dll` from Microsoft's NuGet package, after asking
//! (`victory get-d3d12`). Windows loads it only from there (main.rs).
//!
//! MFG Unlocker, someone else's mod that unlocks DLSS Frame Generation on RTX
//! 20 and 30 cards, is an option (F1, MFG UNLOCKER; off by default, asked once
//! on such a card): on, it is fetched from its author's GitHub release into
//! `%LOCALAPPDATA%\victory\mfg-unlocker` and loaded by this program at a start
//! with DLSS frame generation on or ready (`victory get-mfg` fetches it by
//! hand). It writes its own logs and settings beside the program.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The title's executable, looked for beside this program.
const GAME: &str = "game_scarlett_master.exe";

/// `scripts\get-nvidia-sdks.ps1`, run by Windows PowerShell.
const FETCH: &str = include_str!("../../../scripts/get-nvidia-sdks.ps1");

/// `scripts\get-amd-fsr.ps1`, run by Windows PowerShell.
const FETCH_FSR: &str = include_str!("../../../scripts/get-amd-fsr.ps1");

/// `scripts\get-d3d12.ps1`, run by Windows PowerShell.
const FETCH_D3D12: &str = include_str!("../../../scripts/get-d3d12.ps1");

/// The two AMD files FSR 3 frame generation loads.
const FSR_FILES: [&str; 2] = ["amd_fidelityfx_loader_dx12.dll", "amd_fidelityfx_framegeneration_dx12.dll"];

/// AMD's PC upscaler, which `VICTORY_PC_FSR` (`--fsr` and FSR 4 in F1) loads beside [`FSR_FILES`].
const FSR_UPSCALER: &str = "amd_fidelityfx_upscaler_dx12.dll";
/// `--fsr`: auto (quality on cards without DLSS, off on RTX), off, or a scale mode.
const FSR_MODES: [&str; 7] = ["auto", "off", "native", "quality", "balanced", "performance", "ultraperformance"];

/// `VICTORY_EXACT64` without ray tracing: the two programs #267 found right with it off.
const EXACT64_NO_RT: &str = "71883e40620a567a+7168dd781ca7efb9";
/// `VICTORY_EXACT64` with ray tracing (software or hardware): all three. Left out,
/// 34992f2b65a789a5 (CS_TemporalResolve1_Alpha) takes the ray-traced reflections off
/// windows and other see-through surfaces (RTX 2080 Ti, hardware ray tracing, 2026-12-03:
/// none on the house's windows without it, there again with it).
const EXACT64_RT: &str = "1";

/// The settings the title is started with (`scripts\play-foxhound.ps1` has
/// the same, with what each is for).
const SETTINGS: &[(&str, &str)] = &[
    // Submission and copy machinery
    ("VICTORY_THIN", "1"),
    ("VICTORY_JOIN_PARTS", "8"),
    ("VICTORY_RELAY", "2"),
    ("VICTORY_RELAY_COPY", "1"),
    ("VICTORY_WIDE_BACK", "1"),
    ("VICTORY_CARD_REHASH_RUNS", "1"),
    ("VICTORY_JOIN_COPIES", "1"),
    ("VICTORY_CARD_STEPS", "2"),
    // Not VICTORY_CARD_AWAKE (a compute job kept running between the submissions): measured in
    // the game it was slower, 17.4 frames a second against 19.0 on an RTX 4070 Ti SUPER, and it
    // held a menu back (#771). `--set VICTORY_CARD_AWAKE=1` turns it on.
    ("VICTORY_CARD_BUFFERS_MIN_KB", "64"),
    ("VICTORY_INDIRECT_WINDOW", "1"),
    ("VICTORY_INDIRECT_BATCH", "2"),
    ("VICTORY_UPLOAD_AHEAD", "1"),
    ("VICTORY_SHOW_AFTER", "1"),
    ("VICTORY_MAP_THREADS", "1"),
    // A frame's texture passes within 8 ms together; helpers woken at each submission's start
    // (foxhound 0.2.0-pre.4, from its PR #13; its launcher sets 8 and 1)
    ("VICTORY_TEXSPK_PASS_MS", "8"),
    ("VICTORY_PASSES_HOT", "1"),
    // The layer's threads a frame waits for, above normal priority (foxhound: cutscene worst second 74.8 -> 63.8 ms)
    ("VICTORY_HELPER_PRIORITY", "1"),
    // Shader writes into big write-combined copies stay on the card
    ("VICTORY_WC_NO_BACK", "1"),
    ("VICTORY_WC_NO_BACK_MIN_KB", "1024"),
    // The title's page-mapping copies kept without Windows views
    ("VICTORY_SOFT_VIEWS", "copies"),
    // Textures
    ("VICTORY_TEXTURE_POOL", "1"),
    ("VICTORY_RIPE_BLOCKS", "0"),
    ("VICTORY_TEXTURE_NO_WAIT", "1"),
    ("VICTORY_TEXTURE_CATCHUP", "1"),
    ("VICTORY_TEXTURE_STAGE_MS", "24"),
    // Off again (2026-11-28) while foliage flickers in play: was "auto".
    ("VICTORY_LEVELS_ON_DEMAND", "0"),
    // Off while foliage flickers in the combined build (#1006 with wave 1, 2026-11-28).
    ("VICTORY_PRELUDE_UPLOADS", "1"),
    ("VICTORY_SHOW_NEW_LATER", "1"),
    // Small textures at 4 KiB in blocks of their own with a discrete NVIDIA card: about
    // 2.4 GB less on the card at the bench, twice as many textures kept while driving.
    // Other cards keep 64 KiB steps until tested ("1" puts them on any card, "0" off).
    ("VICTORY_POOL_SMALL", "auto"),
    ("VICTORY_TABLED_REREAD", "1"),
    ("VICTORY_QUEUE_HOST_TEXTURES", "0"),
    ("VICTORY_DUE_INDEX", "1"),
    // Descriptor heaps' records
    ("VICTORY_HEAP_SYNC_FIRST", "1"),
    ("VICTORY_SYNC_IN_PLACE", "1"),
    ("VICTORY_SPANS_QUICK", "1"),
    ("VICTORY_SYNC_FINE", "1"),
    ("VICTORY_HEAP_SYNC_AT_SUBMIT", "1"),
    ("VICTORY_PORT_JOURNAL", "1"),
    ("VICTORY_INDEX_HEAP_SPANS", "1"),
    ("VICTORY_STATE_CACHE", "1"),
    ("VICTORY_PRESENT_SMOOTH", "0.9"),
    // Light without the title's ray tracing
    ("VICTORY_AMBIENT", "0.8"),
    ("VICTORY_AMBIENT_AIR", "1"),
    // (VICTORY_AMBIENT_SPECULAR off: its stand-in reflections took garbage colours, whole
    // vehicles green or purple, 2026-11-28; F1 REFLECTION ESTIMATE turns it on)
    // Rays miss every node while the structure builder is off (no garbage
    // light from unbuilt structures: purple/magenta plants)
    ("VICTORY_BVH_MISS", "1"),
    // NaN and infinity in written colours become 0 (no black blobs spread
    // by blur and the temporal upscaler)
    ("VICTORY_NAN_SCRUB", "1"),
    // Submitting thread: big card copies compared only where written lately, table entries a list
    // brought up to date left as they are. Split sending (`VICTORY_SUBMIT_SPLIT=1`) is left off by
    // default: upstream `ebfbb7dc` measured intermittent distant-tree flicker with it enabled.
    ("VICTORY_LAZY_COMPARE_MB", "64"),
    ("VICTORY_LAZY_NARROW", "1"),
    ("VICTORY_TABLE_SAME", "1"),
    // Pixel programs keep the console's early depth test
    ("VICTORY_EARLY_DEPTH", "1"),
    // Left out: the face-relocation compute and the heat-haze pass
    ("VICTORY_LEAVE_OUT", "02384a60fda6f2d0,731a39171b568298"),
    // Pipelines the title makes are written down, for `victory warm`
    ("VICTORY_PIPELINE_BOOK", "1"),
    // Memory stack (skornuta): texture slots left unused are given back, old command allocators
    // are taken anew, small buffers share card memory. SAMPLED_MARKS=0 removes atomic writes
    // from 839/1,231 shaders (~10.7 ms/frame GPU savings) since SAMPLED_EVICT is already 0;
    // KEEP_SHOWN=checked keeps shown textures while preventing unchecked stale slot reuse.
    ("VICTORY_SLOT_EVICT", "1"),
    ("VICTORY_SAMPLED_MARKS", "0"),
    ("VICTORY_SAMPLED_EVICT", "0"),
    ("VICTORY_KEEP_SHOWN", "checked"),
    ("VICTORY_ALLOCATOR_TRIM", "1"),
    ("VICTORY_BUDGET_PACK", "1"),
    // The set the 2026-11-30 native 1440p route benches ran with (route2,
    // DLAA, every run recorded and checked frame by frame): 15.7 fps without
    // it, 17.4-18.4 with it (stack9), dips 12.7-15.7 instead of 8.8-10.
    // (`VICTORY_COMPILE_MEMORY` is kept off/default 1 GB+4 GB guard in `memguard` so 32 GB/system-managed pagefiles do not crash.)
    // (`VICTORY_UAV_FOLD=1` is left off by default: caused host command-list close failures 0x80070057, issue #4081.)
    ("VICTORY_CARD_ALL", "auto"),
    ("VICTORY_WAIT_SHARE", "1"),
    ("VICTORY_QUIET_WAITS", "1"),
    ("VICTORY_TEXTURE_SOFT_MB", "3000"),
    ("VICTORY_CARD_CPU_FILE", "1"),
    // Phase 2 CPU/GPU ports (upstream 58a9c07a/ea36ba94/48dab5c9/5f72767b/79548f7e):
    // cost-fitted write-watch joining gap, free thread affinity (scheduler), noncoherent
    // graphics memory without copy-back, graphics heap twin, 256-byte constant buffers at
    // level 1 (level 2 stays off: exhausts material heap), and auto write-site pre-check.
    // (`VICTORY_ALIAS_SHARE` stays off by default: removed the device 0x887A0001 on
    // Win11 23H2 and some 4080 SUPER setups; `--set VICTORY_ALIAS_SHARE=1|force`.)
    ("VICTORY_ASK_JOIN_COST", "1"),
    ("VICTORY_TITLE_AFFINITY", "free"),
    ("VICTORY_NONCOHERENT_NO_BACK", "1"),
    ("VICTORY_HEAP_TWIN", "1"),
    ("VICTORY_CBV_ALIGN", "1"),
    ("VICTORY_WRITE_SITES", "auto"),
    // Page buffers mode 3 (upstream 60574ec9): windows' CPU side only reserved and their shader side
    // held page by page, cutting 2.7-2.9 GB commit and 1.9-2.3 GB shared GPU memory.
    ("VICTORY_PAGE_BUFFERS", "3"),
    // Pack page-buffer tiles into fullest non-full heaps first so sparse 64 MiB heaps drain and
    // return whole (upstream 538c9e73; `=0` disables).
    ("VICTORY_PAGE_PACK", "1"),
    // Cut PC-side staging and CPU buffer pools in 16 MiB blocks instead of 64 MiB and drop idle
    // empty blocks after 10 s (shrinks `tex-staging` from ~576 MiB toward ~128-192 MiB; `=0` disables).
    ("VICTORY_POOL_TRIM", "1"),
    // Capped texture park (upstream `3390c88d`/`0537154e`/`463abe47`): cuts commit ~3.5 GB while
    // respecting DXGI shared GPU reserve, 1 GiB RAM floor, and 2 GiB instant commit floor.
    ("VICTORY_TEX_PARK", "1"),
    // Compact heavily fragmented parked texture blocks (>= 512 MiB and >= 1/3 free) even before
    // host commit gets tight (upstream cf5f2ea5 + 8a7ff4c0; `=0` disables).
    ("VICTORY_PARK_COMPACT_WASTE", "1"),
    // (`VICTORY_TEXTURE_SUPERSEDED` stays opt-in (`=1`): on a 10m Series X drive it evicted 86,539
    // copies and re-created 30,613 (35.4%), pushing the texture pass to 1,008 ms/5s and staging to 768 MB.)
    // Without ray tracing 34992f2b65a789a5 is left out (upstream `c8973968`): folded, it washed
    // out phone screens and glass (#267). With ray tracing it stays ([`EXACT64_RT`]). Keyed in shader_cache.
    ("VICTORY_EXACT64", EXACT64_NO_RT),
    // Hold the title's [4 GiB, 128 GiB) address window while DLSS/CUDA load so NGX reservations
    // do not split it and starve the title's heap (upstream 0509cad9/c8973968).
    ("VICTORY_DLSS_WINDOW_HOLD", "1"),
    // Hold highest / above-normal title thread priorities at normal (time-critical kept).
    ("VICTORY_TITLE_PRIORITY_MAX", "0"),
    // Not the #3838 copy-back classes (VICTORY_UNIFIED_BACK with WC_PIECES=2,
    // WC_NO_BACK_PC=1, WC_NO_BACK_MIN_BYTES=1024; on in v2026.11.30.01): shader
    // writes left on the card in write-combined memory pulled faces and hair
    // to a point on every card, Series S and X, RT on and off (#4028 #4055
    // #4012 #4024 #4038 #4058; none on .29.05), the fault the UNIFIED_ALIAS
    // note in shadow.rs describes. Their gain was 1 fps.
];

/// Settings a start keeps from its surroundings; every other
/// `VICTORY_...` variable is cleared before the settings are put in (a
/// restart from the menu inherits the last run's).
///
/// `VICTORY_HOME` and `VICTORY_ADAPTER` are read again after the clearing:
/// the cache and save folders (`Config::load` in `run`), the restart the F1
/// menu or the warm-up starts (which inherits this environment), and the
/// card the host device is made on. Cleared, the caches and saves went to
/// `%LOCALAPPDATA%` with `VICTORY_HOME` set (#472), and a named card was
/// passed over for the one with the most memory.
/// `VICTORY_PRELOAD_KEEP_MARKS=1` (off by default): a translator change keeps `warm-done.txt`.
const KEEP_MARKS: &str = "VICTORY_PRELOAD_KEEP_MARKS";

const KEPT: &[&str] = &[
    "VICTORY_HOME",
    "VICTORY_ADAPTER",
    "VICTORY_CONFIG",
    "VICTORY_GAME_DIR",
    "VICTORY_CACHE_DIR",
    "VICTORY_KEEP_OLD_SHADERS",
    KEEP_MARKS,
    "VICTORY_DATA_DIR",
    "VICTORY_STREAMLINE_DIR",
    "VICTORY_FIDELITYFX_DIR",
    "VICTORY_DITTOSR_PATH",
    "VICTORY_DITTOSR_UPSCALE",
    "VICTORY_DITTOSR_FG",
    "VICTORY_MVFG",
    "VICTORY_MVFG_OFF",
    "VICTORY_FG_PACE_MADE",
    "VICTORY_LOG",
    "VICTORY_ALLOW_MODDED",
    "VICTORY_MENU_PAD",
    "VICTORY_NATIVE_MOUSE",
    "VICTORY_MOUSE_SENS",
    "VICTORY_MOUSE_INVERT_Y",
    "VICTORY_WHEEL_SENS",
    "VICTORY_WHEEL_SCROLL_INVERT",
    "VICTORY_MAP_DRAG_SENS",
    "VICTORY_MAP_DRAG_INVERT",
    "VICTORY_MENU_MOUSE",
    "VICTORY_VEHICLE_AUTO_CENTER",
    "VICTORY_FIRST_PERSON",
    "VICTORY_CVV",
    "VICTORY_VIEW_FINISH_GUARD",
    "VICTORY_WORKER_STACK_MB",
    "VICTORY_PROMPTS",
    "VICTORY_SHOW_CONSOLE",
    "VICTORY_HDR",
    "VICTORY_HDR_MAX_NITS",
    "VICTORY_HDR_PAPER_WHITE",
    "VICTORY_HUD_PLACEMENT",
    "VICTORY_HUD_SCALE",
    "VICTORY_KEYBOARD_DRIVING",
    "VICTORY_VEHICLE_MOUSE_AUTOCENTER",
    "VICTORY_LMB_MELEE",
    "VICTORY_ADS_SENS",
    "VICTORY_WALK_SCALE",
    "VICTORY_DS_TRIGGERS",
    "VICTORY_DS_LIGHTBAR",
    "VICTORY_TEXTURE_DROP",
    "VICTORY_KEEP_GAME_TAA",
    "VICTORY_FSR_AUTO_EXPOSURE",
    "VICTORY_FSR_PRE_EXPOSURE",
    "VICTORY_REFLEX_SLEEP",
    "VICTORY_TRAINER",
    "VICTORY_MODS",
];

/// A `VICTORY_...` variable (in any case, as Windows reads the names) that is not a kept path.
fn stale_switch(name: &str) -> bool {
    name.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("VICTORY_")) && !KEPT.iter().any(|kept| name.eq_ignore_ascii_case(kept))
}

const FG_TYPES: [&str; 6] = ["auto", "dlss", "fsr", "fsr4", "mvfg", "ditto"];
/// Not a switch: what `settings` turned off for want of DLSS, for `prepare` to say and take out.
const NO_DLSS_NOTE: &str = "VICTORY_MENU_NO_DLSS_NOTE";
/// The default mouse and keyboard bindings, written beside the settings on first use.
const MNK_BINDINGS: &str = include_str!("../../../bindings.ini");

/// Writes the default bindings to `file` if nothing is there, and never over a file that is:
/// the file is made and opened in one step that fails when it exists (`create_new`), and
/// that is taken as done. It was "not a file? then write", two steps: a `bindings.ini` the
/// first could not see (a file the system would not answer for just then, or one made in
/// between by a second start or by the player) was emptied and written over by the second,
/// and the keys the player had set were gone.
fn default_bindings(file: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new().write(true).create_new(true).open(file) {
        Ok(mut new) => new.write_all(MNK_BINDINGS.as_bytes()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// Linux (Proton/Wine): the CPU mirrors (`VICTORY_CARD_CPU_FILE`) go to tmpfs, `/dev/shm`,
/// when the PC has more than `LOW_RAM_GB` (20 GB) of RAM and tmpfs has [`TMPFS_ROOM_GB`]
/// free. On btrfs with zstd, a few thousand mapped mirror files put 28-31% of CPU time in
/// kernel locks; on `/dev/shm` their pages never hit disk. `VICTORY_MIRRORS_TMPFS=0` keeps
/// the cache folder.
#[cfg(windows)]
pub(crate) fn linux_tmpfs_mirrors() -> Option<PathBuf> {
    const LOW_RAM_GB: u64 = 20;
    if std::env::var("VICTORY_MIRRORS_TMPFS").as_deref() == Ok("0") || !crate::on_wine() {
        return None;
    }
    // Wine maps the Linux root to Z:.
    let shm = Path::new(r"Z:\dev\shm");
    let room_gb = free_gb(shm)?;
    let ram_gb = victory_hle::streamline::ram_and_page_files().map(|(ram, _)| ram >> 30)?;
    if ram_gb <= LOW_RAM_GB || room_gb < TMPFS_ROOM_GB {
        return None;
    }
    let folder = shm.join("victory-cpu-mirrors");
    std::fs::create_dir_all(&folder).ok()?;
    // Files of a run that crashed stay in RAM until removed: `cpu_mirror_files` removes them,
    // here and in the cache folder.
    println!(
        "cpu mirrors    on tmpfs (/dev/shm, {room_gb} GB free): no disk file system locks (VICTORY_MIRRORS_TMPFS=0 for the cache folder)"
    );
    Some(folder)
}

#[cfg(not(windows))]
pub(crate) fn linux_tmpfs_mirrors() -> Option<PathBuf> {
    None
}

/// Free space tmpfs needs for the mirrors: Series S flights used ~3.3 GB of them.
#[cfg(windows)]
const TMPFS_ROOM_GB: u64 = 8;

#[cfg(windows)]
fn free_gb(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    if !path.is_dir() {
        return None;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path and one out value of ours; the others may be null.
    (unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) } != 0)
        .then_some(free >> 30)
}

const RESOLUTIONS: [&str; 9] = ["1440", "3440", "5120", "wide", "1080", "936", "720", "1080to1440", "4k"];
const DLSS_MODES: [&str; 6] = ["off", "dlaa", "quality", "balanced", "performance", "ultraperformance"];
/// The Series S scene heights the F1 menu offers and the DLSS mode of each: the picture
/// is 1920x1080, the scene that mode's share of it (720: the game's own size, and what
/// it stays at without DLSS: the title's own FidelityFX path from 540 stopped it at the
/// start, 0xc0000094, a division by zero in the title, 2026-11-28).
/// 360 (ultra performance) is also the one size DLSS takes where a driver-side DLSS override
/// at ultra performance answers 640x360 for every mode (an RTX 3060, 2026-11-28).
/// No 1080: with its scene at DLAA's 1920x1080 the Series S title stops during the boot
/// screens (`Mode::on_console`, #707, #710), so DLAA asked on Series S (the DLSS line,
/// `--dlss dlaa`, a 1080 saved before) is 720's quality.
const S_SIZES: [(&str, &str); 4] = [("720", "quality"), ("626", "balanced"), ("540", "performance"), ("360", "ultraperformance")];

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct Play {
    /// The title's executable. Without it: `game_scarlett_master.exe` beside
    /// this program, else in the current folder.
    exe: Option<PathBuf>,
    /// The Series S profile (1280x720 inside: faster, softer).
    #[arg(long)]
    series_s: bool,
    /// 1440: output and scene 2560x1440; 1080to1440: scene 1920x1080
    /// upscaled by the title; 4k: the stock 3840x2160 output.
    #[arg(long, default_value = "1440", value_parser = RESOLUTIONS)]
    res: String,
    /// DLSS in place of the title's upscaling (needs NVIDIA's files); dlaa is
    /// quality on Series S, whose game stops at DLAA's scene size.
    #[arg(long, default_value = "quality", value_parser = DLSS_MODES)]
    dlss: String,
    /// DLSS frame generation on from the start: frames shown for each one
    /// rendered, 2 to 6. Without it, it is off (see `--framegen-ready`).
    #[arg(long, value_parser = clap::value_parser!(u32).range(2..=6))]
    framegen: Option<u32>,
    /// Frame generation made ready but off at the start, so that the F1 menu
    /// switches it while playing. Not by default: ready but off, frames go
    /// through Streamline's swap chain, which held an RTX 5070 Ti's first
    /// playable part at 14 a second (20 without).
    #[arg(long)]
    framegen_ready: bool,
    /// (The default now; still taken.)
    #[arg(long)]
    no_framegen_ready: bool,
    /// Which frame generation: auto (DLSS frame generation where the card has
    /// it, RTX 40 and later, else AMD FSR 3), dlss, fsr, or experimental fsr4 (2X at most).
    /// FSR 4 can use the SDK's PC FidelityFX upscaler. FSR 3
    /// needs AMD's FidelityFX DLLs (`VICTORY_FIDELITYFX_DIR`, else a
    /// `fidelityfx` folder beside this program) and DLSS on, on either console.
    #[arg(long, default_value = "auto", value_parser = FG_TYPES)]
    fg_type: String,
    /// AMD's own upscaler (FSR, from AMD's FidelityFX files) in place of DLSS
    /// and of the title's upscaling (`VICTORY_PC_FSR=1`): native, quality,
    /// balanced, performance, ultraperformance. Runs on any GPU, and AMD FSR 3
    /// frame generation (`--framegen 2`) then needs no DLSS. auto: quality on
    /// cards without DLSS (Radeon, Arc, GTX) once AMD's files are present, off
    /// on RTX cards. off: disabled.
    #[arg(long, default_value = "auto", value_parser = FSR_MODES)]
    fsr: String,
    /// Frames a second at most (30: the title's own rate; 1000: no cap).
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u32).range(1..=1000))]
    fps: u32,
    /// Keyboard and mouse: the mouse aims the camera directly, with no stick in
    /// between (native mouse aiming, `VICTORY_NATIVE_MOUSE=1`; title build
    /// 1.0.2.1). `[` and `]` change its sensitivity, F9 lets the mouse go.
    #[arg(long)]
    native_mouse: bool,
    /// Keyboard and mouse: a key layout in place of a controller
    /// (`VICTORY_PAD_KEYS`). `pc`: W A S D, Left Shift, Space, F, R, Tab, Q/E;
    /// single keys may follow it (`pc,G=Y`). The game's prompts then show
    /// these keys.
    #[arg(long, value_name = "LAYOUT")]
    keys: Option<String>,
    /// Add or override a switch, as often as needed: `--set VICTORY_X=1`.
    #[arg(long = "set", value_name = "NAME=VALUE")]
    more: Vec<String>,
    /// (The default now; still taken.)
    #[arg(long, conflicts_with = "keep_memory")]
    low_memory: bool,
    /// Leave the game's memory with it (`VICTORY_LOW_MEMORY=0`). Without this, the part of
    /// the game's memory it does not touch is handed back to Windows when the PC runs
    /// short and whenever the game holds more than two fifths of the PC's memory (20 GB at
    /// most): 6 to 16 GB in memory where it was 40. It waits while the display driver
    /// makes pipelines.
    #[arg(long)]
    keep_memory: bool,
    /// For a card with little memory: no texture is kept larger than this many texels a
    /// side on the card (`VICTORY_TEXTURE_MAX`; 2048 or 1024). More textures fit in the
    /// card's memory; they are softer up close. 0: not given (no cap).
    #[arg(long, default_value_t = 0, value_name = "TEXELS", value_parser = clap::value_parser!(u32).range(0..=8192))]
    texture_max: u32,
    /// The graphics card's own memory in MB, for the settings a card with little
    /// of it starts with (under 9,000: an 8 GB card). Queried unless given; 0 disables.
    #[arg(long, value_name = "MB")]
    card_mb: Option<u64>,
    /// Make every shader before the title starts (`victory preload`, as the
    /// F1 menu's "PRELOAD SHADERS" does): a while, maybe long.
    #[arg(long)]
    pub(crate) preload: bool,
}

/// What a preload is, said before it begins.
pub(crate) fn explain_preload() {
    println!();
    println!("Preloading shaders: every shader of the title is translated, then the pipelines the game");
    println!("made in earlier runs are built, and those it needs while loading are stored where it loads");
    println!("them from at the start, so it does not stop to make them while you play.");
    println!("This takes a while, and possibly a long time, depending on your hardware (CPU above all).");
    println!("What is done is kept: stopped (close this window), the next preload goes on from there.");
    println!("A later update of this build, or a new graphics driver, may need a new preload.");
    println!();
}

/// The cache's folders `clear_shaders` deletes: the translated shaders, and the
/// pipelines made of them with what was written down of them (the pipeline
/// book, the library, the warm-up's progress). The translated title (`images`)
/// is left: it is not made of shaders, and making it again takes a while.
const SHADER_FOLDERS: [&str; 2] = ["shaders", "pipelines"];

/// The F1 menu's "CLEAR SHADER CACHE" (`VICTORY_CLEAR_SHADERS=1` at the start
/// it asks for, #496) and `victory clear-shaders`: deletes what the title's
/// shaders were made into so far, so the next start makes them again (as the
/// game goes, or all at once with a preload). Settings, saves and logs are not
/// in the cache and stay; the graphics driver's own copies are in its shader
/// cache, which Windows' Disk Cleanup (DirectX Shader Cache) clears.
pub(crate) fn clear_shaders() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    println!("Clearing the shader cache in {} ...", cfg.cache_dir.display());
    let freed = clear_shaders_in(&cfg.cache_dir)
        .with_context(|| format!("clearing the shader cache in {} (is the game still running?)", cfg.cache_dir.display()))?;
    println!("Shader cache cleared: {:.0} MB freed. Shaders are made again as you play, or all at once with a preload.", freed as f64 / 1e6);
    Ok(())
}

/// The file in the cache that names the translator its shaders were made with.
const TRANSLATOR_MARK: &str = "translator.txt";

/// With `VICTORY_KEEP_OLD_SHADERS=0`: a cache whose shaders were made by another translator (an
/// update that changed how shaders are translated, or a cache from before
/// this check) holds nothing this build reads, only disk space; its translated
/// shaders (`shaders/`) and compiled host pipeline artifacts inside `pipelines/`
/// are deleted, while the title's translator-independent pipeline book
/// (`known-pipelines.bin`, `known-shaders.bin`, `early-pipelines.txt`,
/// `slow-pipelines.txt`, `static-samplers.txt`) stays so `preload` can rebuild
/// host pipelines for the new translator. The mark then names this build's
/// translator. A cache from a build with the same translator is kept. Not done
/// for a cache folder the caller named (`VICTORY_CACHE_DIR`: benches and A/B
/// runs share one between builds). The default keeps caches for rollback and A/B runs.
pub(crate) fn clear_stale_shaders(named_cache: bool) {
    if named_cache || std::env::var_os("VICTORY_KEEP_OLD_SHADERS").is_none_or(|v| v != "0") {
        return;
    }
    let Some(id) = victory_hle::modules::d3d12x::shader_translator_id() else { return };
    let Ok(cfg) = victory_core::Config::load() else { return };
    let env_is_1 = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
    match clear_stale_in(&cfg.cache_dir, &id, keeps_marks(env_is_1(KEEP_MARKS), env_is_1("VICTORY_WARM_SHARED"))) {
        Ok(Some(freed)) => println!(
            "This update translates shaders differently: the old shader cache ({:.0} MB) was deleted; shaders are made again.",
            freed as f64 / 1e6
        ),
        Ok(None) => {}
        Err(e) => println!("The old shader cache was not deleted: {e}. Starting the game."),
    }
}

/// Whether a translator change keeps the done marks (`VICTORY_PRELOAD_KEEP_MARKS=1`). The marks are
/// named by the translated code (`known::names`) under a fingerprint without the translator, so a
/// pipeline whose translation changed has a new name and is made again; one that did not keeps its
/// mark, and the driver's cache (by content) answers for it. Not with `VICTORY_WARM_SHARED=1`: those
/// marks mean "stored in the host pipeline library", which this change deletes.
fn keeps_marks(switch: bool, shared: bool) -> bool {
    switch && !shared
}

/// `Some(bytes freed)` when `cache` held translated shaders or host pipeline
/// artifacts of another translator than `id` (or had no mark) and they were
/// deleted; the mark then names `id`.
fn clear_stale_in(cache: &Path, id: &str, keep_marks: bool) -> std::io::Result<Option<u64>> {
    let mark = cache.join(TRANSLATOR_MARK);
    let old = match std::fs::read(&mark) {
        Ok(bytes) => String::from_utf8(bytes).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if old.as_deref().map(str::trim) == Some(id) {
        return Ok(None);
    }
    let freed = clear_stale_artifacts_in(cache, keep_marks)?;
    std::fs::create_dir_all(cache)?;
    std::fs::write(&mark, id)?;
    Ok(freed)
}

/// Whether a direct entry in `cache/pipelines` is a translator-dependent host
/// build artifact rather than part of the title's recorded pipeline book.
fn is_stale_pipeline_entry(name: &str, keep_marks: bool) -> bool {
    name == "adapters"
        || (name == "warm-done.txt" && !keep_marks)
        || name == "warm-bad.txt"
        || name.starts_with("host-pipelines.")
}

/// Deletes translated shaders (`shaders/`) and compiled host pipeline
/// artifacts in `pipelines/`, keeping the title's translator-independent
/// pipeline book (`known-*.bin`, `early-pipelines.txt`, `slow-pipelines.txt`,
/// `static-samplers.txt`). Returns `Some(bytes freed)` if any stale entry was
/// present and removed.
fn clear_stale_artifacts_in(cache: &Path, keep_marks: bool) -> std::io::Result<Option<u64>> {
    let mut removed = false;
    let mut freed = 0u64;
    let shaders = cache.join("shaders");
    if shaders.is_dir() {
        freed += dir_size(&shaders);
        std::fs::remove_dir_all(&shaders)?;
        removed = true;
    }
    let pipelines = cache.join("pipelines");
    if pipelines.is_dir() {
        for entry in std::fs::read_dir(&pipelines)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !is_stale_pipeline_entry(name, keep_marks) {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                freed += dir_size(&path);
                std::fs::remove_dir_all(&path)?;
            } else {
                freed += entry.metadata().map_or(0, |m| m.len());
                std::fs::remove_file(&path)?;
            }
            removed = true;
        }
    }
    Ok(removed.then_some(freed))
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// Deletes `SHADER_FOLDERS` in `cache` and returns how many bytes their files
/// held. A folder that is not there is not an error.
fn clear_shaders_in(cache: &Path) -> std::io::Result<u64> {
    let mut freed = 0;
    for folder in SHADER_FOLDERS {
        let dir = cache.join(folder);
        if !dir.is_dir() {
            continue;
        }
        let held = dir_size(&dir);
        std::fs::remove_dir_all(&dir)?;
        freed += held;
    }
    Ok(freed)
}

/// Runs `victory preload` over the title's folder with this start's settings
/// (the translations depend on them), then lets the start go on, whatever came of it.
pub(crate) fn preload(exe: &Path, warmup_mark: Option<&Path>) {
    let folder = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    let began = std::time::Instant::now();
    // In a window of its own (`preload_ui`): how far it is, and a button to play now.
    let done = match std::env::current_exe().map(|program| crate::preload_ui::run(&program, &folder)) {
        Ok(crate::preload_ui::Outcome::Finished(done)) => done,
        Ok(crate::preload_ui::Outcome::PlayNow) => {
            keep_progress(warmup_mark);
            println!(
                "The preload was stopped to play after {:.1} min; what it made is kept, and the next preload goes on from there. Starting the game.",
                began.elapsed().as_secs_f64() / 60.0
            );
            return;
        }
        Ok(crate::preload_ui::Outcome::Quit) => {
            keep_progress(warmup_mark);
            println!("The preload was stopped; what it made is kept. Not starting the game.");
            std::process::exit(0);
        }
        Err(e) => Err(e),
    };
    if !matches!(&done, Ok(s) if s.success()) {
        keep_progress(warmup_mark);
    }
    let has_book = victory_core::Config::load()
        .ok()
        .is_some_and(|c| c.cache_dir.join("pipelines").join("known-pipelines.bin").metadata().is_ok_and(|m| m.len() > 0));
    finish_preload_with_book(done, warmup_mark, began.elapsed().as_secs_f64() / 60.0, has_book);
}

/// `VICTORY_PRELOAD_RESUME=1`: a preload that stopped early leaves where it stood beside the mark
/// (`preload_resume`), for the next start to say how much is left. A record that cannot be
/// written is said and costs nothing: the next start asks as it always did.
fn keep_progress(mark: Option<&Path>) {
    let Some(mark) = mark.filter(|_| crate::preload_resume::on()) else { return };
    let partial = crate::preload_ui::partial();
    if let Err(e) = crate::preload_resume::write(mark, &partial) {
        println!(
            "VICTORY_PRELOAD_RESUME: could not write {}: {e}",
            crate::preload_resume::path_for(mark).display()
        );
    }
}

#[cfg(test)]
fn finish_preload(done: std::io::Result<std::process::ExitStatus>, warmup_mark: Option<&Path>, minutes: f64) {
    finish_preload_with_book(done, warmup_mark, minutes, true);
}

fn finish_preload_with_book(
    done: std::io::Result<std::process::ExitStatus>,
    warmup_mark: Option<&Path>,
    minutes: f64,
    has_pipeline_book: bool,
) {
    match done {
        Ok(s) if s.success() => {
            if !has_pipeline_book {
                // First install before the title has ever booted (`0 pipelines known`):
                // all shaders are now cached, so leave `warmup_mark` unwritten so the
                // next start (once `known-pipelines.bin` is recorded) warms pipelines
                // automatically instead of hitting 10-second cold PSO stalls in-game.
                println!(
                    "Shaders translated in {minutes:.1} min (pipelines will warm automatically once the game records them). Starting the game."
                );
                return;
            }
            if let Some(mark) = warmup_mark {
                if crate::preload_resume::on() {
                    crate::preload_resume::clear(mark);
                }
                // The marker records a completed preload. Its presence alone matters.
                let written = mark.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
                    std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(mark)
                });
                if let Err(e) = written {
                    println!("Could not record the completed preload ({}): {e}", mark.display());
                }
            }
            println!("Shaders preloaded in {minutes:.1} min. Starting the game.");
        }
        Ok(s) => println!("The preload stopped ({s}) after {minutes:.1} min; what it did is kept. Starting the game."),
        Err(e) => println!("The preload did not start ({e}). Starting the game."),
    }
}

/// `path` without the verbatim prefix `fs::canonicalize` gives it on Windows:
/// `\\?\C:\x` becomes `C:\x`, and a network share's `\\?\UNC\server\share\x`
/// (or a mapped drive's) becomes `\\server\share\x`.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => PathBuf::from(format!(r"\\{rest}")),
        None => PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text)),
    }
}

/// `%LOCALAPPDATA%\victory`, or the folder `VICTORY_HOME` names.
pub(crate) fn home() -> Result<PathBuf> {
    victory_core::config::default_home()
}

/// `victory pads`: the pad settings `victory-settings.txt` holds (`VICTORY_PAD_BUTTONS`,
/// `VICTORY_GENERIC_PADS`, `VICTORY_DUALSENSE`) put into the environment, as a start puts them,
/// so it shows what the game will read. One already in the environment is kept.
/// Decodes `victory-settings.txt` bytes with UTF-16 LE/BE BOM, UTF-8 BOM, and lossy UTF-8 support.
fn read_settings_text(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| -> String {
        let words = rest.chunks_exact(2).map(|c| word([c[0], c[1]]));
        char::decode_utf16(words).map(|c| c.unwrap_or('\u{FFFD}')).collect()
    };
    let decoded = match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        all => String::from_utf8_lossy(all).into_owned(),
    };
    decoded.trim_start_matches('\u{FEFF}').to_owned()
}

pub fn pad_settings() {
    let Ok(home) = home() else { return };
    let text = read_settings_text(&home.join("victory-settings.txt"));
    // The last line of a setting wins, as at a start.
    for (k, v) in parse_menu(&text).into_iter().rev() {
        let pads = k.starts_with("VICTORY_PAD_") || k == "VICTORY_GENERIC_PADS" || k == "VICTORY_DUALSENSE";
        if pads && std::env::var_os(&k).is_none() {
            // SAFETY: called before any other thread is started.
            unsafe { std::env::set_var(k, v) };
        }
    }
}

/// Where `victory get-dlss` puts NVIDIA's files.
fn nvidia_home() -> Result<PathBuf> {
    Ok(home()?.join("nvidia-sdk"))
}

fn has_streamline(dir: &Path) -> bool {
    dir.join("sl.interposer.dll").is_file()
}

/// The folder with NVIDIA's files: the one `VICTORY_STREAMLINE_DIR` names,
/// where `get-dlss` puts them, or beside this program (a repository's
/// `nvidia-sdk`, or the files themselves).
fn streamline_dir(here: &Path) -> Option<PathBuf> {
    let named = std::env::var_os("VICTORY_STREAMLINE_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
    let ours = nvidia_home().ok().map(|d| d.join("Streamline").join("bin").join("x64"));
    let beside = [
        here.join("dlss"),
        here.join("nvidia-sdk").join("Streamline").join("bin").join("x64"),
        here.to_path_buf(),
    ];
    named.into_iter().chain(ours).chain(beside).find(|d| has_streamline(d))
}

/// Where `victory get-fsr` puts AMD's files.
fn amd_home() -> Result<PathBuf> {
    Ok(home()?.join("amd-fidelityfx"))
}

fn has_fsr(dir: &Path) -> bool {
    FSR_FILES.iter().all(|f| dir.join(f).is_file())
}

fn has_fidelityfx(dir: &Path, upscaler: bool, framegen: bool) -> bool {
    (!upscaler || dir.join(FSR_UPSCALER).is_file()) && (!framegen || has_fsr(dir))
}

/// The folder with the requested AMD FidelityFX DLLs.
fn fidelityfx_dir(here: &Path, named: Option<PathBuf>, upscaler: bool, framegen: bool) -> Option<PathBuf> {
    let ours = amd_home().ok();
    let beside = [
        here.join("fsr"),
        here.join("fidelityfx"),
        here.join("amd-sdk").join("FidelityFX").join("bin"),
        here.to_path_buf(),
    ];
    named.into_iter().chain(ours).chain(beside).find(|d| has_fidelityfx(d, upscaler, framegen))
}

/// The lines `NAME=value` of the menu's file.
fn parse_menu(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .filter(|(k, _)| {
            k.starts_with("VICTORY_") && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
        .collect()
}

/// A graphics card with less dedicated memory than this many MB starts with
/// the low-VRAM defaults in [`small_card`] (8 GB cards report 7,900 to 8,200 MB).
const SMALL_CARD_MB: u64 = 9_000;

fn card_mb(o: &Play) -> Option<u64> {
    match o.card_mb {
        Some(0) => None,
        Some(mb) => Some(mb),
        #[cfg(windows)]
        None => victory_shader::emit::host::hardware_adapter().map(|(_, _, own)| own >> 20),
        #[cfg(not(windows))]
        None => None,
    }
}

/// Low-VRAM defaults for cards under [`SMALL_CARD_MB`] (saved menu, `--texture-max`,
/// and `--set` still win). Keeps `VICTORY_TEXTURE_POOL=1` so VIctory-MA's pool
/// reclamation (`15cb92b2`) and tightest-hole allocator remain active.
fn small_card(series_s: bool, framegen: bool) -> Vec<(&'static str, &'static str)> {
    let mut s = vec![
        ("VICTORY_TEXTURE_MAX", "1024"),
        ("VICTORY_SLOT_EVICT", "1"),
        ("VICTORY_ALLOCATOR_TRIM", "1"),
        ("VICTORY_CARD_ROOM_FOR_TARGETS_MB", if series_s { "256" } else { "768" }),
    ];
    if !framegen {
        s.push(("VICTORY_TEXTURE_ROOM_PERCENT", "94"));
    }
    s
}

/// Whether `--fsr` names no active mode (`off`, or `auto` before [`fsr_auto`] resolves it).
fn fsr_off(fsr: &str) -> bool {
    matches!(fsr, "off" | "auto")
}

/// The settings of a start and whether it is the Series S profile: the
/// options, what the menu saved over them (`menu`), `--set` over both.
/// `streamline`: the folder with NVIDIA's files, if there is one.
#[cfg(test)]
fn settings(o: &Play, menu: &[(String, String)], streamline: Option<&Path>) -> (BTreeMap<String, String>, bool) {
    settings_for_gpu(o, menu, streamline, None)
}

fn settings_for_gpu(
    o: &Play,
    menu: &[(String, String)],
    streamline: Option<&Path>,
    caps: Option<&victory_hle::streamline::GpuCaps>,
) -> (BTreeMap<String, String>, bool) {
    let caps = caps.copied().unwrap_or_else(victory_hle::streamline::GpuCaps::unrestricted);
    let saved = |k: &str| menu.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let series_s = saved("VICTORY_MENU_CONSOLE").map_or(o.series_s, |c| c == "series-s");
    let res = saved("VICTORY_MENU_RES").filter(|r| RESOLUTIONS.contains(r)).unwrap_or(&o.res);
    let saved_dlss = saved("VICTORY_MENU_DLSS").filter(|d| DLSS_MODES.contains(d));
    let mut dlss = if caps.dlss {
        saved_dlss.unwrap_or(&o.dlss)
    } else {
        "off"
    };
    let saved_fsr = saved("VICTORY_MENU_FSR").filter(|f| FSR_MODES.contains(f) && *f != "auto");
    let mut fsr_choice = if !caps.fsr_upscale {
        "off"
    } else if let Some(saved_fsr) = saved_fsr {
        saved_fsr
    } else if !caps.dlss && o.fsr == "auto" {
        "quality"
    } else {
        o.fsr.as_str()
    };
    // Series S picture: the scene's size, which with DLSS/FSR on is its mode (the menu keeps the
    // two matched); not saved yet, it is the upscaler mode's. DLAA / Native AA has none: 720.
    let s_res = saved("VICTORY_MENU_S_RES")
        .and_then(|r| S_SIZES.iter().find(|(h, _)| *h == r))
        .or_else(|| {
            let active = if caps.dlss { dlss } else { fsr_choice };
            S_SIZES.iter().find(|(_, m)| *m == active)
        })
        .map_or("720", |(h, _)| *h);
    // Series S picture above 1920x1080 (needs DLSS, like the sizes above).
    let s_out = saved("VICTORY_MENU_S_OUT").filter(|o| series_s && s_output_switches(Some(o)).is_some());
    if series_s
        && let Some((_, mode)) = S_SIZES.iter().find(|(h, _)| *h == s_res)
    {
        if caps.dlss && dlss != "off" {
            dlss = *mode;
        } else if !caps.dlss && !fsr_off(fsr_choice) {
            fsr_choice = *mode;
        }
    }
    let mfg_on = saved("VICTORY_MFG_UNLOCKER").is_some_and(|v| v == "1")
        || o.more.iter().any(|m| m.replace(' ', "") == "VICTORY_MFG_UNLOCKER=1");
    let force_rtx40_3x = saved("VICTORY_FORCE_MFG_RTX40").is_some_and(|v| v == "1")
        || o.more.iter().any(|m| m.replace(' ', "") == "VICTORY_FORCE_MFG_RTX40=1");
    // 0: off; 2 to 6: that many frames shown for each one rendered (1, from an older file: 2).
    let (mut framegen, mut times) = (o.framegen.is_some(), o.framegen.unwrap_or(2));
    if let Some(saved) = saved("VICTORY_MENU_FRAMEGEN") {
        let n = saved.parse::<u32>().ok().filter(|n| (1..=6).contains(n));
        framegen = n.is_some();
        if let Some(n) = n.filter(|n| *n >= 2) {
            times = n;
        }
    }
    let mut fg_type = saved("VICTORY_MENU_FG_TYPE").filter(|t| FG_TYPES.contains(t)).unwrap_or(&o.fg_type);
    if !caps.allows_fg_type(fg_type, mfg_on) {
        fg_type = caps.default_fg_type(mfg_on);
    }
    let max_fg_x = caps.max_framegen_x(fg_type, mfg_on, force_rtx40_3x);
    let mut fg_ready = o.framegen_ready && !o.no_framegen_ready;
    if max_fg_x == 0 {
        framegen = false;
        fg_ready = false;
        times = 0;
    } else if framegen {
        times = times.clamp(2, max_fg_x);
    }
    let wants_fg = (framegen || fg_ready) && max_fg_x > 0;
    let soft_fg_type = matches!(fg_type, "mvfg" | "ditto");
    let fsr4 = fg_type == "fsr4" && wants_fg;
    let ditto_upscale = saved("VICTORY_DITTOSR_UPSCALE").is_some_and(|v| v == "1")
        || o.more.iter().any(|m| m.replace(' ', "") == "VICTORY_DITTOSR_UPSCALE=1");
    let s_allow_full = o.more.iter().any(|m| m.replace(' ', "") == "VICTORY_S_FULL_SCENE=1");
    let fsr_mode = Some(fsr_choice).filter(|m| !fsr_off(m)).map(|m| match m {
        "native" if series_s && !s_allow_full => "quality",
        "native" => "dlaa",
        m => m,
    });
    let pc_fsr = !ditto_upscale && (fsr4 || fsr_mode.is_some());
    let fps = saved("VICTORY_MENU_FPS")
        .and_then(|f| f.parse::<u32>().ok())
        .filter(|f| (1..=1000).contains(f))
        .unwrap_or(o.fps);

    let mut s: BTreeMap<String, String> = SETTINGS.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    let mut set = |k: &str, v: &str| drop(s.insert(k.to_owned(), v.to_owned()));
    if !series_s {
        match res {
            "1440" => set("VICTORY_NATIVE_1440P", "1"),
            "3440" => set("VICTORY_NATIVE_ULTRAWIDE", "1"),
            "5120" => {
                set("VICTORY_NATIVE_1440P", "1");
                set("VICTORY_NATIVE_SIZE", "5120x1440");
            }
            "wide" => {
                set("VICTORY_NATIVE_1440P", "1");
                set("VICTORY_NATIVE_WIDE", "1");
            }
            "1080" => {
                set("VICTORY_NATIVE_1440P", "1");
                set("VICTORY_NATIVE_SIZE", "1920x1080");
            }
            "936" => {
                set("VICTORY_NATIVE_1440P", "1");
                set("VICTORY_NATIVE_SIZE", "1664x936");
            }
            "720" => {
                set("VICTORY_NATIVE_1440P", "1");
                set("VICTORY_NATIVE_SIZE", "1280x720");
            }
            "1080to1440" => set("VICTORY_RENDER_1080P", "1"),
            _ => {}
        }
    }
    let (mut dlss_on, mut framegen_x) = (false, None);
    if ditto_upscale {
        set("VICTORY_PC_FSR", "ditto");
        set("VICTORY_DLSS_MODE", fsr_mode.unwrap_or(if dlss != "off" { dlss } else { "quality" }));
    } else if pc_fsr {
        set("VICTORY_PC_FSR", "1");
        set("VICTORY_DLSS_MODE", fsr_mode.unwrap_or(if dlss != "off" { dlss } else { "quality" }));
    }
    if !pc_fsr && !ditto_upscale && caps.dlss && dlss != "off"
        && let Some(dir) = streamline
    {
        dlss_on = true;
        set("VICTORY_DLSS", "1");
        set("VICTORY_DLSS_MODE", dlss);
        set("VICTORY_STREAMLINE_DIR", &dir.to_string_lossy());
        for (k, v) in s_output_switches(s_out).unwrap_or_default() {
            set(k, v);
        }
        // DLAA at the Series X's 4K output, for which the title's render-target heap and
        // scene pool are too small (`heap_budget`: it stops a few seconds in). Made as big as
        // ran on an RTX 5090 (8,000 MB and 1,600 MB). The scene stays the title's 2560x1440:
        // a 3840x2160 one (VICTORY_NATIVE_SIZE) stops the title at once on Series X
        // (0x80000003 at +0x56a2afd, RTX 5070, 2026-12-02).
        if !series_s && res == "4k" && dlss == "dlaa" {
            set("VICTORY_RT_HEAP_MB", "8000");
            set("VICTORY_SCENE_POOL_MB", "1600");
        }
        let dlss_fg_supported = caps.can_dlss_fg || (caps.is_rtx_20_30() && mfg_on && max_fg_x > 0);
        if dlss_fg_supported && !matches!(fg_type, "fsr" | "fsr4" | "mvfg" | "ditto") {
            if framegen {
                framegen_x = Some(times);
            } else if fg_ready {
                framegen_x = Some(0); // ready, off
            }
            if let Some(x) = framegen_x {
                set("VICTORY_FRAMEGEN", "1");
                set("VICTORY_FRAMEGEN_X", &x.to_string());
                // Frame generation takes 1.5 to 2 GB of the card's memory, which the layer
                // otherwise fills with textures: on from the start it is left a fifth of the
                // budget; ready but off, a little less is held back.
                set("VICTORY_TEXTURE_ROOM_PERCENT", if framegen { "80" } else { "86" });
                set("VICTORY_FRAMEGEN_ROOM_RESERVE", "1");
                if framegen {
                    set("VICTORY_TEX_PARK_LESS_MB", "2300");
                    set("VICTORY_TEX_PARK_LESS_SETTLE", "1");
                }
            }
        }
    }
    if soft_fg_type && wants_fg {
        s.remove("VICTORY_FRAMEGEN");
        s.remove("VICTORY_FSR_FRAMEGEN");
        if fg_type == "mvfg" {
            s.insert("VICTORY_MVFG".to_owned(), "1".to_owned());
            s.remove("VICTORY_DITTOSR_FG");
        } else {
            s.insert("VICTORY_DITTOSR_FG".to_owned(), "1".to_owned());
            s.remove("VICTORY_MVFG");
        }
        let x = if framegen { times } else { 0 };
        framegen_x = Some(x);
        s.insert("VICTORY_FRAMEGEN_X".to_owned(), x.to_string());
    } else if (pc_fsr || dlss_on && dlss != "dlaa") && fg_type != "dlss" && !soft_fg_type && wants_fg {
        set("VICTORY_FSR_FRAMEGEN", if fsr4 { "4" } else { "1" });
        if matches!(fg_type, "fsr" | "fsr4") {
            s.remove("VICTORY_FRAMEGEN");
        }
        let mut set = |k: &str, v: &str| drop(s.insert(k.to_owned(), v.to_owned()));
        let x = *framegen_x.get_or_insert(if framegen { times } else { 0 });
        set("VICTORY_FRAMEGEN_X", &x.to_string());
        if !s.contains_key("VICTORY_TEXTURE_ROOM_PERCENT") {
            s.insert("VICTORY_TEXTURE_ROOM_PERCENT".to_owned(), if framegen { "80" } else { "86" }.to_owned());
            s.insert("VICTORY_FRAMEGEN_ROOM_RESERVE".to_owned(), "1".to_owned());
            if framegen {
                s.insert("VICTORY_TEX_PARK_LESS_MB".to_owned(), "2300".to_owned());
                s.insert("VICTORY_TEX_PARK_LESS_SETTLE".to_owned(), "1".to_owned());
            }
        }
    }
    let mut set = |k: &str, v: &str| drop(s.insert(k.to_owned(), v.to_owned()));
    set("VICTORY_FRAME_INTERVAL_US", &(1_000_000.0 / f64::from(fps)).round().to_string());
    // Never force `VICTORY_FG_LIMIT_FPS=auto` when uncapped (`VICTORY_MENU_FPS=1000` / NONE);
    // explicit `VICTORY_FG_LIMIT_FPS` in saved settings or `--set` still overrides below.
    set("VICTORY_FG_LIMIT_FPS", if fps >= 1000 { "0" } else { "auto" });
    if card_mb(o).is_some_and(|mb| mb < SMALL_CARD_MB) {
        for (k, v) in small_card(series_s, framegen_x.is_some()) {
            s.insert(k.to_owned(), v.to_owned());
        }
    }
    for (k, v) in menu.iter().filter(|(k, _)| !k.starts_with("VICTORY_MENU_")) {
        if matches!(k.as_str(), "VICTORY_TEXTURE_ROOM_PERCENT" | "VICTORY_TEX_PARK_CARD_MB") {
            s.remove("VICTORY_FRAMEGEN_ROOM_RESERVE");
            s.remove("VICTORY_TEX_PARK_LESS_MB");
            s.remove("VICTORY_TEX_PARK_LESS_SETTLE");
        }
        if v.is_empty() {
            s.remove(k);
        } else {
            s.insert(k.clone(), v.clone());
        }
    }
    // Keyboard and mouse, as options of their own (launchers read `play --help`); a `--set`
    // of the same switch still wins.
    if o.native_mouse {
        s.insert("VICTORY_NATIVE_MOUSE".to_owned(), "1".to_owned());
    }
    if let Some(keys) = o.keys.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        s.insert("VICTORY_PAD_KEYS".to_owned(), keys.to_owned());
    }
    // (Neither: handed back, the layer's default.)
    if o.low_memory {
        s.insert("VICTORY_LOW_MEMORY".to_owned(), "1".to_owned());
    } else if o.keep_memory {
        s.insert("VICTORY_LOW_MEMORY".to_owned(), "0".to_owned());
    }
    if o.texture_max > 0 {
        s.insert("VICTORY_TEXTURE_MAX".to_owned(), o.texture_max.to_string());
    }
    for (k, v) in o.more.iter().filter_map(|m| m.split_once('=')) {
        if matches!(k.trim(), "VICTORY_TEXTURE_ROOM_PERCENT" | "VICTORY_TEX_PARK_CARD_MB") {
            s.remove("VICTORY_FRAMEGEN_ROOM_RESERVE");
            s.remove("VICTORY_TEX_PARK_LESS_MB");
            s.remove("VICTORY_TEX_PARK_LESS_SETTLE");
        }
        s.insert(k.trim().to_owned(), v.trim().to_owned());
    }
    // Hardware RT supersedes software BVH builder; drop any lingering `VICTORY_BVH_BUILDER`
    // so both are never active in the launched environment simultaneously.
    if s.get("VICTORY_HW_RT").is_some_and(|v| v == "1") {
        s.remove("VICTORY_BVH_BUILDER");
    }
    // The default exact programs follow ray tracing; any other value set by hand stays.
    let rt_on = s.get("VICTORY_HW_RT").is_some_and(|v| v == "1")
        || s.get("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
    if rt_on && s.get("VICTORY_EXACT64").is_some_and(|v| v == EXACT64_NO_RT) {
        s.insert("VICTORY_EXACT64".to_owned(), EXACT64_RT.to_owned());
    }
    // For the menu: what it shows as the current choices.
    let mut set = |k: &str, v: &str| drop(s.insert(k.to_owned(), v.to_owned()));
    let pc_s = (pc_fsr || ditto_upscale) && !fsr4;
    set("VICTORY_MENU_CONSOLE", if series_s { "series-s" } else { "series-x" });
    set("VICTORY_MENU_RES", res);
    set("VICTORY_MENU_S_RES", if dlss_on || pc_s { s_res } else { "720" });
    set("VICTORY_MENU_S_OUT", s_out.filter(|_| dlss_on).unwrap_or(""));
    // A failed SDK download disables the runtime for this start. F1 still edits the saved mode.
    set("VICTORY_MENU_DLSS", if !caps.dlss { "off" } else if dlss_on { dlss } else { saved_dlss.unwrap_or("off") });
    set("VICTORY_MENU_FSR", if !caps.fsr_upscale || fsr_off(fsr_choice) { "off" } else { fsr_choice });
    let menu_framegen = if max_fg_x == 0 {
        0
    } else if soft_fg_type {
        framegen_x.unwrap_or(0)
    } else if pc_fsr && framegen && fg_type != "dlss" {
        times
    } else {
        framegen_x.unwrap_or(0)
    };
    set("VICTORY_MENU_FRAMEGEN", &menu_framegen.to_string());
    set("VICTORY_MENU_FG_TYPE", fg_type);
    set("VICTORY_MENU_FPS", &fps.to_string());
    if !dlss_on {
        let mut off = Vec::new();
        if !pc_fsr && !ditto_upscale && !soft_fg_type && fg_type != "dlss" && wants_fg {
            off.push(if caps.dlss {
                "FRAME GEN OFF: DLSS IS OFF (FSR 3 NEEDS DLSS'S UPSCALING)"
            } else {
                "FRAME GEN OFF: FSR IS OFF (FSR 3/4 NEEDS FSR UPSCALING ON THIS GPU)"
            });
        }
        if series_s && s_res != "720" && !pc_s {
            off.push(if pc_fsr {
                "SERIES S PICTURE SET BACK TO 1280X720: OTHER SIZES NEED DLSS"
            } else {
                "SERIES S PICTURE SET BACK TO 1280X720: OTHER SIZES NEED DLSS OR FSR"
            });
        }
        if series_s && s_out.is_some() {
            off.push("SERIES S PICTURE SIZE SET BACK TO 1920X1080: LARGER NEEDS DLSS");
        }
        if !off.is_empty() {
            set(NO_DLSS_NOTE, &off.join("\n"));
        }
    }
    (s, series_s)
}

/// F1's Series S PICTURE SIZE (`VICTORY_MENU_S_OUT`): the switches of a larger
/// output, `None` for the game's 1920x1080. The 3840x2160 one also makes the
/// game's render-target heap and scene pool the Series X's sizes (run.rs
/// does that by itself; a `--set` of either still wins).
fn s_output_switches(saved: Option<&str>) -> Option<&'static [(&'static str, &'static str)]> {
    match saved? {
        "1440" => Some(&[("VICTORY_NATIVE_1440P", "1")]),
        "4k" => Some(&[("VICTORY_NATIVE_1440P", "1"), ("VICTORY_NATIVE_SIZE", "3840x2160")]),
        _ => None,
    }
}

/// `year-month-day-hour-minute-second` (UTC) of `seconds` since 1970.
pub(crate) fn stamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // (Howard Hinnant's civil-from-days.)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}-{:02}{:02}{:02}", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// A new log file's name under `logs`, the ten newest of ours kept. The
/// process id is part of it: two starts in one second (a test beside a
/// player's own start, 2026-11-26) had the same name, and one of them was
/// left without a log.
fn log_file(logs: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(logs).with_context(|| format!("creating {}", logs.display()))?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        // ("victory-nvidia-play-", "play-": earlier names; rotated with the new ones.)
        .filter(|p| {
            p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with(LOG_PREFIX)
                    || n.starts_with("victory-nvidia-play-")
                    || n.starts_with("play-")
            })
        })
        .collect();
    old.sort();
    for gone in old.iter().rev().skip(9) {
        let _ = std::fs::remove_file(gone);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Ok(logs.join(format!("{LOG_PREFIX}{}-{}.log", stamp(now), std::process::id())))
}

/// The start of the built-in launcher's log names (scripts\play-foxhound.ps1's
/// are `victory-ma-<date>-<time>.log`, kept apart from these).
const LOG_PREFIX: &str = "victory-ma-play-";

/// Preparation can fail before the tracing subscriber has a log file.
/// Keep that error where a player can find it after the console closes.
pub(crate) fn record_startup_error(error: &anyhow::Error) {
    let write = || -> Result<PathBuf> {
        let log = log_file(&home()?.join("logs"))?;
        let version = env!("VICTORY_BUILD");
        std::fs::write(&log, format!("# version={version}\nError preparing to play: {error:#}\n"))
            .with_context(|| format!("writing {}", log.display()))?;
        Ok(log)
    };
    match write() {
        Ok(log) => eprintln!("Log: {}", log.display()),
        Err(log_error) => eprintln!("Could not save the play log: {log_error:#}"),
    }
}

/// Runs the fetcher: NVIDIA's files from NVIDIA's GitHub into `to`.
fn fetch(to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let script = to.join(format!("get-nvidia-sdks-{}.ps1", std::process::id()));
    std::fs::write(&script, FETCH).with_context(|| format!("writing {}", script.display()))?;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg("-To")
        .arg(to)
        .status()
        .context("starting Windows PowerShell")?;
    let _ = std::fs::remove_file(&script);
    anyhow::ensure!(
        status.success() && has_streamline(&to.join("Streamline").join("bin").join("x64")),
        "NVIDIA's files did not arrive (see above); the title runs without DLSS and frame generation"
    );
    Ok(())
}

/// `victory get-dlss`.
pub(crate) fn get_dlss() -> Result<()> {
    let to = nvidia_home()?;
    let _ = std::fs::remove_file(to.join("declined"));
    fetch(&to)
}

/// Whether the player can be asked a question here: what they type comes from a console, and
/// what we print goes straight to one. A launcher that reads our output line by line shows a
/// question that ends without a new line only when something else ends the line, so the start
/// would wait, unseen, for an answer. Not asked, each question's own no-console path runs.
fn can_ask() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Asks once, at a start without NVIDIA's files, whether to fetch them.
/// `picked`: DLSS was turned on in the F1 menu, which says they are fetched at
/// the next start: they are, without asking, also after an earlier "no"
/// (players who said no and later picked DLSS in F1 saw it turn off again at
/// every start, #514).
fn offer_dlss(picked: bool) {
    let Ok(to) = nvidia_home() else { return };
    if picked {
        println!("DLSS was picked in the F1 menu: fetching NVIDIA's DLSS and frame generation files from");
        println!("github.com/NVIDIA-RTX/Streamline (NVIDIA's own, under NVIDIA's licences; about 70 MB, once).");
        let _ = std::fs::remove_file(to.join("declined"));
        if let Err(e) = fetch(&to) {
            println!("{e:#}");
        }
        return;
    }
    let declined = to.join("declined");
    if declined.exists() || !can_ask() {
        println!("No NVIDIA files: running without DLSS and frame generation (`victory get-dlss` fetches them).");
        return;
    }
    println!("NVIDIA's DLSS and frame generation files are not on this PC yet. They are NVIDIA's own,");
    println!("under NVIDIA's licences, and come from github.com/NVIDIA-RTX/Streamline (about 70 MB, once).");
    print!("Download them now? [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if answer.trim().to_ascii_lowercase().starts_with('n') {
        let _ = std::fs::create_dir_all(&to);
        let _ = std::fs::write(&declined, "asked once; `victory get-dlss` fetches them\r\n");
        println!("Not downloaded. `victory get-dlss` does it later; the title runs with its own upscaling.");
    } else if let Err(e) = fetch(&to) {
        println!("{e:#}");
    }
}

/// Runs the AMD fetcher: AMD's FSR 3 files from AMD's GitHub into `to`.
fn fetch_fsr(to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let script = to.join(format!("get-amd-fsr-{}.ps1", std::process::id()));
    std::fs::write(&script, FETCH_FSR).with_context(|| format!("writing {}", script.display()))?;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg("-To")
        .arg(to)
        .status()
        .context("starting Windows PowerShell")?;
    let _ = std::fs::remove_file(&script);
    anyhow::ensure!(
        has_fsr(to),
        "AMD's files did not arrive (see above); the title runs without FSR 3 frame generation"
    );
    anyhow::ensure!(
        status.success() && to.join(FSR_UPSCALER).is_file(),
        "AMD's FSR 4 upscaler did not arrive (see above); FSR 3 frame generation works, FSR 4 leaves the upscaling to the title"
    );
    Ok(())
}

/// `victory get-fsr`.
pub(crate) fn get_fsr() -> Result<()> {
    let to = amd_home()?;
    let _ = std::fs::remove_file(to.join("declined"));
    fetch_fsr(&to)
}

fn fsr_auto(here: &Path, caps: &victory_hle::streamline::GpuCaps) -> &'static str {
    if !caps.fsr_upscale {
        return "off";
    }
    let card = victory_hle::streamline::adapter_name().unwrap_or_default();
    let named = std::env::var_os("VICTORY_FIDELITYFX_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
    if fidelityfx_dir(here, named.clone(), true, false).is_none() {
        offer_fsr(&card, true, true);
    }
    if fidelityfx_dir(here, named, true, false).is_none() {
        return "off";
    }
    println!(
        "upscaling      this card ({card}) has no DLSS: AMD's own upscaler (FSR) at quality takes its place, and \
         --framegen 2 gives FSR 3 frame generation on it (--fsr off: the game's own upscaling, as before)"
    );
    "quality"
}

/// Asks once, at a start that would use FSR 3 without AMD's files, whether to fetch them.
fn offer_fsr(card: &str, upscaler: bool, auto: bool) {
    let Ok(to) = amd_home() else { return };
    let declined = to.join("declined");
    if declined.exists() || !can_ask() {
        if upscaler {
            println!("No AMD upscaler file: the title's own upscaling runs, without frame generation (`victory get-fsr` fetches AMD's files).");
        } else {
            println!("No AMD FSR 3 files: frame generation stays off on this card (`victory get-fsr` fetches them).");
        }
        return;
    }
    if upscaler && auto {
        println!("This card ({card}) has no DLSS. AMD's own upscaler (FSR) can take its place: a smaller scene made");
        println!("into the full picture, and FSR 3 frame generation on it. AMD's files for it are not on this PC yet.");
    } else if upscaler || card.is_empty() {
        println!("AMD FSR is chosen, and AMD's files for it are not on this PC yet.");
    } else {
        println!("This card ({card}) has no DLSS frame generation (it needs an RTX 40 or later), but AMD's");
        println!("FSR 3 frame generation runs on it (2x). AMD's files for it are not on this PC yet.");
    }
    println!("They are AMD's own, under AMD's licence, and come from github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK");
    println!("(about 85 MB, once).");
    print!("Download them now? [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if answer.trim().to_ascii_lowercase().starts_with('n') {
        let _ = std::fs::create_dir_all(&to);
        let _ = std::fs::write(&declined, "asked once; `victory get-fsr` fetches them\r\n");
        println!("Not downloaded. `victory get-fsr` does it later; the title runs without frame generation.");
    } else if let Err(e) = fetch_fsr(&to) {
        println!("{e:#}");
    }
}

/// `scripts\get-mfg-unlocker.ps1`, run by Windows PowerShell.
const FETCH_MFG: &str = include_str!("../../../scripts/get-mfg-unlocker.ps1");

/// The mod's DLL, under its own name: loaded by this program (main.rs, [`load_mfg`]), not by
/// Windows in place of one of its own, so nothing is renamed or put beside the game.
const MFG_DLL: &str = "MFGUnlocker.dll";

/// Where `victory get-mfg` puts MFG Unlocker.
fn mfg_home() -> Result<PathBuf> {
    Ok(home()?.join("mfg-unlocker"))
}

/// A GeForce RTX of the 20 or 30 series ("NVIDIA GeForce RTX 3080", "... RTX 2060 SUPER"): DLSS
/// runs, DLSS Frame Generation only with MFG Unlocker. (Its model number is read as the layer
/// reads it, past a mark in the name.) Not the workstation cards: an "RTX 2000 Ada Generation"
/// runs DLSS Frame Generation itself (#312).
fn older_rtx(name: &str) -> bool {
    victory_hle::streamline::rtx_generation(name).is_some_and(|(series, workstation)| !workstation && matches!(series, 20 | 30))
}

/// Runs the fetcher: MFG Unlocker from its author's GitHub release into `to`.
fn fetch_mfg(to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let script = to.join(format!("get-mfg-unlocker-{}.ps1", std::process::id()));
    std::fs::write(&script, FETCH_MFG).with_context(|| format!("writing {}", script.display()))?;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg("-To")
        .arg(to)
        .status()
        .context("starting Windows PowerShell")?;
    let _ = std::fs::remove_file(&script);
    anyhow::ensure!(
        status.success() && to.join(MFG_DLL).is_file(),
        "MFG Unlocker did not arrive (see above); the game runs without it"
    );
    Ok(())
}

/// `victory get-mfg`: fetches it (F1's MFG UNLOCKER turns it on).
pub(crate) fn get_mfg() -> Result<()> {
    let to = mfg_home()?;
    let _ = std::fs::remove_file(to.join("declined"));
    fetch_mfg(&to)?;
    println!("Turn it on in the game: F1, MFG UNLOCKER, ON (or `victory play --set VICTORY_MFG_UNLOCKER=1`).");
    Ok(())
}

/// Asks once, on an RTX 20 or 30 card, whether to turn MFG Unlocker on. No is the default: it is
/// someone else's mod, NVIDIA does not support what it does, and it was not tested here.
/// `true`: turned on (saved in `menu_file`, as the F1 menu would).
fn offer_mfg(card: &str, menu_file: &Path) -> bool {
    let Ok(to) = mfg_home() else { return false };
    let declined = to.join("declined");
    if declined.exists() || !can_ask() {
        return false;
    }
    println!("This card ({card}) runs DLSS, but NVIDIA's DLSS frame generation only on RTX 40 and later.");
    println!("MFG Unlocker, someone else's mod (github.com/dashdogy/MFG-Unlocker, MIT licence, about 5 MB),");
    println!("unlocks it on RTX 20 and 30 cards. NVIDIA does not support that, and it was not tested with");
    println!("this game. On, it is downloaded now and loaded by victory.exe at every start with DLSS frame");
    println!("generation on or ready; F1, MFG UNLOCKER turns it off again. Off, the game uses AMD's FSR 3");
    println!("frame generation (2x) on this card.");
    print!("Turn MFG Unlocker on? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    let _ = std::fs::create_dir_all(&to);
    if !answer.trim().to_ascii_lowercase().starts_with('y') {
        let _ = std::fs::write(&declined, "asked once; F1, MFG UNLOCKER turns it on\r\n");
        println!("Left off. F1, MFG UNLOCKER turns it on later.");
        return false;
    }
    let mut text = read_settings_text(menu_file);
    if !text.is_empty() && !text.ends_with('\n') {
        text.push_str("\r\n");
    }
    text.push_str("VICTORY_MFG_UNLOCKER=1\r\n");
    if let Err(e) = std::fs::write(menu_file, text) {
        println!("Could not save the choice ({e}); on for this start only.");
    }
    true
}

/// What FORCE 3X ON RTX 40 turns on in the start's settings: MFG Unlocker, and 3x frame
/// generation where it is on at 2x (off stays off; 4x to 6x stay).
fn force_mfg(s: &mut std::collections::BTreeMap<String, String>) {
    s.insert("VICTORY_MFG_UNLOCKER".to_owned(), "1".to_owned());
    if s.get("VICTORY_FRAMEGEN_X").is_some_and(|x| x == "2") {
        s.insert("VICTORY_FRAMEGEN_X".to_owned(), "3".to_owned());
        s.insert("VICTORY_MENU_FRAMEGEN".to_owned(), "3".to_owned());
    }
}

/// With MFG Unlocker on: the DLL, fetched first where it is missing (no question: turning it on
/// was the choice). `None`: not there (the reason said).
fn mfg_dll() -> Option<PathBuf> {
    let to = mfg_home().ok()?;
    let dll = to.join(MFG_DLL);
    if !dll.is_file() {
        println!("MFG UNLOCKER is on and not on this PC yet: downloading it.");
        if let Err(e) = fetch_mfg(&to) {
            println!("{e:#}");
            return None;
        }
    }
    Some(dll)
}

/// Whether a start with these settings loads MFG Unlocker: on (F1, MFG UNLOCKER), with DLSS frame
/// generation on or made ready (`VICTORY_FRAMEGEN=1`), the one thing it unlocks. Without that
/// (off, AMD's FSR 3 picked, or no DLSS) it would only be someone else's hooks in the game's
/// DirectX, for nothing: on an RTX 3060 with frame generation off, black and glitching textures
/// went away once it was off (#955).
fn mfg_requested(on: impl Fn(&str) -> bool) -> bool {
    on("VICTORY_MFG_UNLOCKER") && on("VICTORY_FRAMEGEN")
}

/// Both launch paths resolve MFG after logging is ready and before Streamline initializes. A
/// proxy may already own the unlocker's backend. Keep that instance and allow explicit launchers
/// to name a DLL when no active copy exists.
pub(crate) fn load_mfg() {
    let on = |k: &str| std::env::var(k).is_ok_and(|v| v.trim() == "1");
    if !on("VICTORY_FRAMEGEN") || victory_hle::streamline::mfg_loaded() {
        return;
    }
    let explicit = std::env::var_os("VICTORY_MFG_UNLOCKER_DLL").filter(|v| !v.is_empty()).map(PathBuf::from);
    if explicit.is_none()
        && let Some(card) = victory_hle::streamline::adapter_name()
        && victory_hle::streamline::rtx_generation(&card)
            .is_some_and(|(series, workstation)| workstation || series >= 40)
    {
        if mfg_requested(on) {
            println!("frame gen      built-in in-process MFG unlocker active for {card} (no external DLL needed).");
        }
        return;
    }
    let dll = explicit.or_else(|| mfg_requested(on).then(mfg_dll).flatten());
    if let Some(dll) = dll {
        match victory_hle::streamline::load_mod("MFG Unlocker", &dll) {
            Ok(()) if victory_hle::streamline::mfg_loaded() => println!("MFG Unlocker loaded ({}). Backspace opens its menu.", dll.display()),
            Ok(()) => println!("MFG Unlocker loaded without an active backend ({}).", dll.display()),
            Err(code) => println!("MFG Unlocker did not load (Windows error {code}): running without it."),
        }
    }
}

/// Loads every mod DLL of `%LOCALAPPDATA%\victory\mods`, by name, after MFG Unlocker's own
/// slot: mods that are not it, in their own place, each named in the log. A DLL that does not
/// load says so and costs the run nothing.
pub(crate) fn load_mods() {
    if std::env::var("VICTORY_MODS").is_ok_and(|v| v.trim() == "0") {
        return;
    }
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        dirs.push(parent.join("mods"));
    }
    if let Ok(h) = home() {
        let app_mods = h.join("mods");
        if !dirs.contains(&app_mods) {
            dirs.push(app_mods);
        }
    }
    let mut dlls: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let Ok(listed) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in listed.flatten().map(|e| e.path()) {
            if path.is_file()
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("dll") || e.eq_ignore_ascii_case("asi"))
            {
                dlls.push(path);
            }
        }
    }
    dlls.sort();
    let mut seen_names = std::collections::HashSet::new();
    for dll in dlls {
        let fname = dll
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !seen_names.insert(fname) {
            continue;
        }
        let name = dll.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match victory_hle::streamline::load_mod(&format!("mod {name}"), &dll) {
            Ok(()) => println!("Mod {name} loaded ({}).", dll.display()),
            Err(code) => println!("Mod {name} did not load (Windows error {code}): running without it."),
        }
    }
}

/// `D3D12` beside this program: where Windows looks for Microsoft's newer
/// Direct3D 12 runtime (main.rs's `D3D12SDKPath`).
fn d3d12_dir() -> Result<PathBuf> {
    let program = std::env::current_exe().context("this program's own path")?;
    Ok(program.parent().map(Path::to_path_buf).unwrap_or_default().join("D3D12"))
}

/// The highest shader model the game's GPU runs, and that GPU's name, asked by
/// a process of our own (`victory shader-model`: a process keeps the first
/// Direct3D 12 runtime it loads, and this one is yet to choose). `None`: no
/// answer.
fn shader_model() -> Option<((u32, u32), Option<String>)> {
    let program = std::env::current_exe().ok()?;
    let out = std::process::Command::new(program)
        .arg("shader-model")
        .env_remove("VICTORY_LOG_FILE")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    read_shader_model(&String::from_utf8_lossy(&out.stdout))
}

/// What `victory shader-model` printed: the model (the last line with a dot) and the card it
/// asked (its `card ...` line), so that a refusal names the card it measured (#1035).
fn read_shader_model(text: &str) -> Option<((u32, u32), Option<String>)> {
    let (major, minor) = text.lines().rev().find_map(|l| l.trim().split_once('.'))?;
    let card = text.lines().find_map(|l| l.trim().strip_prefix("card ")).map(str::trim).filter(|c| !c.is_empty());
    Some(((major.parse().ok()?, minor.parse().ok()?), card.map(str::to_owned)))
}

/// Runs the fetcher: Microsoft's D3D12Core.dll from nuget.org into `to`.
fn fetch_d3d12(to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {} (beside victory.exe)", to.display()))?;
    let script = std::env::temp_dir().join(format!("victory-get-d3d12-{}.ps1", std::process::id()));
    std::fs::write(&script, FETCH_D3D12).with_context(|| format!("writing {}", script.display()))?;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg("-To")
        .arg(to)
        .status()
        .context("starting Windows PowerShell")?;
    let _ = std::fs::remove_file(&script);
    anyhow::ensure!(
        status.success() && to.join("D3D12Core.dll").is_file(),
        "Microsoft's Direct3D 12 runtime did not arrive (see above)"
    );
    Ok(())
}

/// `victory get-d3d12`.
pub(crate) fn get_d3d12() -> Result<()> {
    fetch_d3d12(&d3d12_dir()?)
}

/// Makes sure the GPU runs the translated shaders' model (6.6) before the
/// title starts: where Windows' own Direct3D 12 does not (Windows 10),
/// Microsoft's newer runtime is fetched beside this program, after asking.
/// Below 6.6 every pipeline is refused and the title closes within seconds,
/// so a start that still cannot run it stops here, saying why.
///
/// On Windows 10 the runtime is fetched even where its own reports 6.6 or
/// more (an up-to-date driver says 6.8): Windows 10's own Direct3D 12
/// refuses the root signatures the translated shaders need (descriptor
/// heaps indexed directly), and the title closed a second after its first
/// frame (2026-11-27, Windows 10 21H2 LTSC with an RTX 4060, issue #290;
/// #123 and discussion #186 found the same refusal).
///
/// Under Wine and Proton nothing is checked or fetched: Wine says Windows 10,
/// but its Direct3D 12 is vkd3d-proton, which never loads Microsoft's
/// D3D12Core.dll and takes those root signatures (and the fetcher needs a
/// PowerShell that Proton does not have, so it asked at every start).
fn check_shader_model() -> Result<()> {
    if crate::on_wine() {
        return Ok(());
    }
    let needed = victory_hle::streamline::SHADER_MODEL_NEEDED;
    // None: no device was made at all (Windows 10 22H2 with main.rs's D3D12SDKVersion and no
    // D3D12\ beside victory.exe), so there is no shader model to answer: fetch as below 6.6.
    let asked = shader_model();
    let on = asked.as_ref().and_then(|(_, card)| card.as_deref()).map(|c| format!(" on {c}")).unwrap_or_default();
    let found = asked.map(|(model, _)| model);
    let to = d3d12_dir()?;
    let had = to.join("D3D12Core.dll").is_file();
    let windows_10 = !had && crate::windows_build().is_some_and(|build| build < 22000);
    if found.is_some_and(|found| found >= needed) && !windows_10 {
        return Ok(());
    }
    if !had {
        match found {
            Some(found) if found < needed => {
                println!("This PC's Direct3D 12 runs shader model {}.{}{on}, and the game's translated shaders need 6.6.", found.0, found.1);
                println!("Windows 10's own Direct3D 12 stops at 6.5; Microsoft's newer runtime (the D3D12 Agility SDK)");
                println!("runs 6.6.");
            }
            Some(_) => {
                println!("This is Windows 10: its own Direct3D 12 refuses root signatures the game's translated shaders");
                println!("need, and the game would close at the start. Microsoft's newer runtime (the D3D12 Agility SDK)");
                println!("takes them.");
            }
            None => {
                println!("No Direct3D 12 device could be made with this PC's own runtime, and the game's translated");
                println!("shaders need shader model 6.6. Microsoft's newer runtime (the D3D12 Agility SDK) runs 6.6.");
            }
        }
        println!("It is Microsoft's own, under Microsoft's licence, from nuget.org (about 22 MB, once),");
        println!("and goes into {}.", to.display());
        let yes = if can_ask() {
            print!("Download it now? [Y/n] ");
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            !answer.trim().to_ascii_lowercase().starts_with('n')
        } else {
            true
        };
        if yes {
            match fetch_d3d12(&to) {
                Ok(()) => {
                    // This process is yet to load Direct3D 12: it asks for the file now there.
                    crate::match_d3d12_core();
                    match shader_model().map(|(model, _)| model) {
                        Some(now) if now >= needed => {
                            println!("Shader model {}.{} with Microsoft's runtime. Starting the game.", now.0, now.1);
                            return Ok(());
                        }
                        Some(now) => {
                            println!("With Microsoft's runtime the GPU{on} still runs shader model {}.{}.", now.0, now.1);
                        }
                        None => println!("With Microsoft's runtime still no Direct3D 12 device could be made."),
                    }
                }
                Err(e) => println!("{e:#}"),
            }
        }
    }
    if found.is_some_and(|found| found >= needed) {
        println!("Starting with Windows 10's own Direct3D 12: the game may close at the start.");
        println!("`victory get-d3d12` fetches Microsoft's newer runtime later.");
        return Ok(());
    }
    // No answer either way: the start goes on, as it always did, and the host's log says why.
    let Some(now) = shader_model().map(|(model, _)| model).or(found) else { return Ok(()) };
    if now >= needed {
        return Ok(());
    }
    anyhow::bail!(
        "this PC's Direct3D 12 runs shader model {}.{}{on}, and the game needs 6.6: every shader would be \
         refused and the game would close at once. {}",
        now.0,
        now.1,
        if to.join("D3D12Core.dll").is_file() {
            runtime_in_place_advice(crate::windows_build())
        } else {
            "`victory get-d3d12` fetches Microsoft's newer runtime into D3D12 beside victory.exe; \
             or use Windows 11"
                .to_owned()
        }
    )
}

/// What to do when Microsoft's runtime is beside victory.exe and the card still runs below 6.6,
/// on Windows `build`. Windows 10 loads that runtime only from version 1909 with its updates
/// (build 18363.1350, or 19041.789 for 2004 and 20H2; Microsoft's "Getting started with the
/// Agility SDK"), so there an older Windows is as likely as the driver: #1035 had the runtime
/// fetched and still 6.5, on a card whose driver runs 6.8.
fn runtime_in_place_advice(build: Option<u32>) -> String {
    match build {
        Some(build) if build < 22000 => format!(
            "Microsoft's newer runtime is in place (D3D12 beside victory.exe), and this Windows 10 \
             (build {build}) did not take it. Windows 10 loads it from version 1909 with its updates \
             (build 18363.1350, or 19041.789 for 2004 and 20H2; 1809 and LTSC 2019 not at all): \
             update Windows (Windows Update), or the graphics driver"
        ),
        _ => "Microsoft's newer runtime is in place (D3D12 beside victory.exe), so it is the graphics \
              driver: update it, or use Windows 11"
            .to_owned(),
    }
}

/// Proxy DLLs found beside this program. The log lists them separately from confirmed loads.
fn mod_dlls(here: &Path) -> Vec<String> {
    const NAMES: [&str; 7] = ["winmm.dll", "version.dll", "dxgi.dll", "d3d12.dll", "xinput1_4.dll", "dinput8.dll", "winhttp.dll"];
    NAMES.iter().filter(|n| here.join(n).is_file()).map(|n| (*n).to_owned()).collect()
}

/// RAM and page file together, in GB, that the game needs at least: while it runs
/// foxhound's test PC commits about 48 GB in all (31 GB of RAM, the rest in its page
/// file), and past Windows' limit allocations fail and the title stops ("Failed to
/// allocate ...").
const MEMORY_NEEDED_GB: u64 = 52;

/// The most the page files may grow to, in MB, from `PagingFiles` ("path min max"
/// a file, in MB): `None` where Windows manages a size (it grows as needed:
/// `?:\pagefile.sys`, a path alone, or `0 0`) or an entry cannot be read; 0 with no
/// page file.
fn page_files_most_mb(files: &[String]) -> Option<u64> {
    let mut most = 0;
    for file in files {
        if file.starts_with('?') {
            return None;
        }
        // From the end: a path may hold spaces.
        let mut words = file.split_whitespace().rev();
        let (Some(max), Some(min), Some(_path)) = (words.next(), words.next(), words.next()) else { return None };
        let (Ok(min), Ok(max)) = (min.parse::<u64>(), max.parse::<u64>()) else { return None };
        if min == 0 && max == 0 {
            return None;
        }
        most += max;
    }
    Some(most)
}

/// The warning before a start where Windows can give programs less memory than
/// [`MEMORY_NEEDED_GB`] (`ram` bytes, the page files as [`page_files_most_mb`]
/// reads them); `None` where there is enough or Windows manages the page file's size.
/// (foxhound 0.2.0-pre.4's launcher asks before Play; this one says so and starts,
/// since its restarts open a console of their own where a question would wait.)
fn memory_warning(ram: u64, files: &[String]) -> Option<String> {
    let most_mb = page_files_most_mb(files)?;
    let ram_gb = ram as f64 / (1u64 << 30) as f64;
    let total_gb = ram_gb + most_mb as f64 / 1024.0;
    if total_gb >= MEMORY_NEEDED_GB as f64 {
        return None;
    }
    let file = if most_mb == 0 { "no page file".to_owned() } else { format!("a page file of at most {:.0} GB", most_mb as f64 / 1024.0) };
    let needed_mb = (MEMORY_NEEDED_GB as f64 - ram_gb).ceil() * 1024.0;
    Some(format!(
        "Windows can give programs at most {total_gb:.0} GB of memory on this PC: {ram_gb:.0} GB of RAM and {file}.\n\
         While the game runs it can take about 48 GB; when Windows runs out, the game stops, often with \"Failed to allocate\".\n\
         Fix: Start, type \"View advanced system settings\", then Performance: Settings, Advanced, Virtual memory: Change.\n\
         Tick \"Automatically manage paging file size for all drives\" (or set a maximum of at least {needed_mb:.0} MB),\n\
         then restart Windows."
    ))
}

/// [`memory_warning`] where Windows manages the page file's size, which it says
/// nothing of: programs can commit `limit` bytes now (RAM and the page file at its
/// present size, `streamline::commit_limit`), and Windows makes the file larger
/// only after a commit was refused, the moment the game stops. On a PC of 13.9 GB
/// of RAM, an RTX 5060 Ti 8 GB and a system-managed page file the game stopped at
/// 22.5 GB committed (0x8007000E, then the card removed, 2026-11-29); afterwards
/// the file had grown to 20 GB and Windows allowed 33.9 GB. `None`: the size is
/// not Windows' to manage ([`memory_warning`] speaks of it), or there is enough.
fn managed_page_file_warning(ram: u64, files: &[String], limit: Option<u64>) -> Option<String> {
    if page_files_most_mb(files).is_some() {
        return None;
    }
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let limit = limit?;
    if gb(limit) >= MEMORY_NEEDED_GB as f64 {
        return None;
    }
    let page_file = gb(limit.saturating_sub(ram));
    let needed_mb = (MEMORY_NEEDED_GB as f64 - gb(ram)).ceil() * 1024.0;
    Some(format!(
        "Windows can give programs {:.0} GB of memory at the moment: {:.0} GB of RAM and a page file of {page_file:.0} GB that Windows sizes itself.\n\
         While the game runs it can take about 48 GB, and Windows makes its page file larger only after memory has run out:\n\
         that is the moment the game stops (\"Failed to allocate\", or 0x8007000E and a black screen).\n\
         Fix: Start, type \"View advanced system settings\", then Performance: Settings, Advanced, Virtual memory: Change.\n\
         Untick \"Automatically manage\", pick the SSD, Custom size: initial and maximum {needed_mb:.0} MB, Set, then restart Windows.",
        gb(limit),
        gb(ram),
    ))
}

/// Advises switching from Series X to Series S when starting on `<= 18 GiB` of
/// physical RAM (especially alongside an `<= 8 GB` GPU), where Series X 1440p
/// pushes commit 20+ GB past RAM and starves texture streaming.
fn low_ram_series_x_warning(series_s: bool, ram: u64, vram_mb: Option<u64>) -> Option<String> {
    if series_s || ram == 0 || ram > (18 << 30) {
        return None;
    }
    let ram_gb = ram as f64 / (1u64 << 30) as f64;
    let vram = match vram_mb.filter(|&mb| mb < SMALL_CARD_MB) {
        Some(mb) => format!(" and a {:.0} GB GPU", mb as f64 / 1024.0),
        None => String::new(),
    };
    Some(format!(
        "Note: running Series X on {ram_gb:.0} GB of RAM{vram} can exhaust memory and delay texture loading.\n\
         Recommended: switch to Series S in the F1 menu (CONSOLE -> SERIES S, then restart) or pass `--series-s`."
    ))
}

/// Advises switching from Series X to Series S (with 1440p Picture Size) when an
/// `<= 8 GB` VRAM card runs Series X alongside Frame Generation (`RTX 4060 Ti 8 GB`
/// saw WDDM shrink local budget to `5,260 MB`, pinning local VRAM over the `80%` line).
fn small_vram_series_x_fg_warning(series_s: bool, framegen_on: bool, vram_mb: Option<u64>) -> Option<String> {
    let mb = vram_mb?;
    if series_s || !framegen_on || mb == 0 || mb >= SMALL_CARD_MB {
        return None;
    }
    Some(format!(
        "Note: Series X + Frame Generation on a {:.0} GB GPU ({mb} MB) leaves very little VRAM headroom.\n\
         Recommended: in F1 set CONSOLE -> SERIES S (and PICTURE SIZE -> 2560X1440 with DLSS/FSR) for smoother streaming.",
        mb as f64 / 1024.0
    ))
}

/// The file that says this shader translator (`VICTORY_TRANSLATOR`), GPU adapter,
/// driver version, and shader switches have already preloaded their shaders and
/// pipeline library: `%LOCALAPPDATA%\victory\warmed\translator-<hash>`.
///
/// Keying by the translator + GPU/driver rather than `victory.exe`'s raw bytes
/// means non-shader updates (and browser-renamed `victory (N).exe` downloads)
/// launch immediately without repeating a multi-minute preload.
fn warmup_mark(home: &Path, s: &BTreeMap<String, String>) -> PathBuf {
    let (card, driver) = victory_hle::streamline::adapter_name_and_driver().unwrap_or_default();
    let names = victory_hle::known_pipelines::warmup_shader_switches();
    let switches: Vec<(&str, &str)> = names
        .iter()
        .map(|&k| (k, s.get(k).map_or("", String::as_str)))
        .collect();
    let key = victory_hle::known_pipelines::translator_warmup_key(&card, driver, &switches);
    home.join("warmed").join(format!("translator-{key}"))
}

/// Whether `host-pipelines.bin` in the active cache directory (either at the
/// legacy root or under `pipelines/adapters/<adapter>/`) is already populated.
fn has_warm_pipeline_library(home: &Path, s: &BTreeMap<String, String>) -> bool {
    let cache_dir = s
        .get("VICTORY_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| victory_core::Config::load().ok().map(|c| c.cache_dir))
        .unwrap_or_else(|| home.join("cache"));
    let pipelines = cache_dir.join("pipelines");
    let big_enough = |path: &Path| path.metadata().is_ok_and(|m| m.is_file() && m.len() >= (64 << 10));
    if big_enough(&pipelines.join("host-pipelines.bin")) {
        return true;
    }
    std::fs::read_dir(pipelines.join("adapters"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| big_enough(&entry.path().join("host-pipelines.bin")))
}

/// One-time migration check: true if `warmed_dir` has legacy 16-hex exe-hash marks
/// from earlier runs of this translator and no `translator-*` mark yet.
fn has_legacy_warmed_mark(warmed_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(warmed_dir) else {
        return false;
    };
    let mut has_legacy = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("translator-") {
            return false;
        }
        if name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            has_legacy = true;
        }
    }
    has_legacy
}

/// `VICTORY_WARM_SHARED` in this start's settings (default on unless `0`): the preload's
/// marks leave the program out (see `warm::run`, "Warm once per translator"). Settings only:
/// `prepare` clears every `VICTORY_*` variable of the environment and sets these, so
/// `warm::shared_on` (environment) reads the same value afterwards.
fn shared_marks(s: &BTreeMap<String, String>) -> bool {
    s.get("VICTORY_WARM_SHARED").is_none_or(|v| v != "0")
}

/// The file that says a preload finished for this translator, card, driver, and
/// active translation-affecting shader switches (such as `VICTORY_HW_RT`,
/// `VICTORY_EXACT64`, `VICTORY_SAMPLED_MARKS`), whatever `victory.exe` made it:
/// `<home>\warmed\shared-<hash>`. `None`: no translator id.
///
/// Omitting shader switches let toggling `RAY TRACING = HARDWARE` reuse a
/// non-RT preload mark, skipping preload and forcing 4,460 live shader
/// translations + 34 multi-second AMD compute PSO stalls during gameplay
/// (RX 9070 XT, 2026-12-05).
fn shared_mark(home: &Path, s: &BTreeMap<String, String>) -> Option<PathBuf> {
    let id = victory_hle::modules::d3d12x::shader_translator_id()?;
    let card = victory_shader::emit::host::hardware_adapter().map(|(_, name, _)| name).unwrap_or_default();
    let names = victory_hle::known_pipelines::warmup_shader_switches();
    let switches: Vec<(&str, &str)> = names
        .iter()
        .map(|&k| (k, s.get(k).map_or("", String::as_str)))
        .collect();
    Some(shared_mark_in(home, &id, &card, victory_shader::emit::host::adapter_driver(), &switches))
}

/// Previous switch-less shared preload mark, migrated forward only when this
/// start uses the default non-RT shader switches so existing non-RT users do
/// not sit through a redundant preload on upgrade.
fn shared_mark_legacy(home: &Path) -> Option<PathBuf> {
    let id = victory_hle::modules::d3d12x::shader_translator_id()?;
    let card = victory_shader::emit::host::hardware_adapter().map(|(_, name, _)| name).unwrap_or_default();
    Some(shared_mark_in(home, &id, &card, victory_shader::emit::host::adapter_driver(), &[]))
}

/// Whether `s` keeps the default non-RT shader-translation switches (eligible
/// to inherit a legacy switch-less preload mark).
fn default_non_rt_shader_switches(s: &BTreeMap<String, String>) -> bool {
    let rt_on = s.get("VICTORY_HW_RT").is_some_and(|v| v == "1")
        || s.get("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
    let exact_default = s.get("VICTORY_EXACT64").is_none_or(|v| v == EXACT64_NO_RT);
    let marks_default = s.get("VICTORY_SAMPLED_MARKS").is_none_or(|v| v == "0");
    !rt_on && exact_default && marks_default
}

fn shared_mark_in(
    home: &Path,
    translator: &str,
    card: &str,
    driver: i64,
    switches: &[(&str, &str)],
) -> PathBuf {
    let mut h = blake3::Hasher::new();
    h.update(b"shared-library");
    h.update(translator.as_bytes());
    h.update(&[0]);
    h.update(card.as_bytes());
    h.update(&driver.to_le_bytes());
    if !switches.is_empty() {
        h.update(b"\0switches\0");
        for &(k, v) in switches {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(&[0]);
        }
    }
    home.join("warmed").join(format!("shared-{}", &h.finalize().to_hex().as_str()[..16]))
}

/// The warmed mark for this exe's bytes, there or not.
fn mark_path(home: &Path, program: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(program).ok()?;
    let hash = blake3::hash(&bytes).to_hex();
    Some(home.join("warmed").join(&hash.as_str()[..16]))
}

/// The mark the window waits for: the content mark (`by_content`) when there is
/// one and it is not there yet, else this exe's ([`mark_path`]).
fn window_mark(home: &Path, program: &Path, by_content: Option<&Path>) -> Option<PathBuf> {
    match by_content {
        Some(mark) => (!mark.is_file()).then(|| mark.to_path_buf()),
        None => mark_path(home, program).filter(|mark| !mark.is_file()),
    }
}

/// Keep paths as environment values when PowerShell starts the launcher again.
fn set_restart(
    settings: &mut BTreeMap<String, String>,
    program: &Path,
    exe: &Path,
    options: &Play,
) {
    settings.insert(
        "VICTORY_MENU_PLAY".to_owned(),
        program.to_string_lossy().into_owned(),
    );
    settings.insert(
        "VICTORY_MENU_EXE".to_owned(),
        exe.to_string_lossy().into_owned(),
    );
    // The title can change the process directory. Relative config paths must still
    // resolve from the directory in which the launcher was started.
    if let Ok(cwd) = std::env::current_dir() {
        settings.insert(
            "VICTORY_MENU_CWD".to_owned(),
            cwd.to_string_lossy().into_owned(),
        );
    }
    settings.insert("VICTORY_MENU_ARGS".to_owned(), restart_args(options));
}

/// What a start needs once its settings are in the environment.
pub(crate) struct Ready {
    pub(crate) exe: PathBuf,
    pub(crate) series_s: bool,
    /// The first start of this shader translator: every shader is made before
    /// the game runs (`preload`), since the driver has none of them yet.
    pub(crate) warmup_mark: Option<PathBuf>,
    /// That mark's path even when it is there (`None` with the warm-up restart):
    /// a cache without made pipelines is preloaded too ([`preload_needed`]).
    pub(crate) preload_mark: Option<PathBuf>,
}

/// The mark to preload with: this translator's first start, or a shader cache
/// whose pipeline book has no host pipelines made from it (deleted by hand,
/// or of an earlier translator).
pub(crate) fn preload_needed(ready: &Ready, clearing: bool) -> Option<PathBuf> {
    if let Some(mark) = &ready.warmup_mark {
        // `VICTORY_PRELOAD_RESUME=1`: an earlier preload stopped and left a record.
        // It says nothing is left (the library was saved): the mark is written and no window opens.
        // Otherwise the window opens and says how much was left. No record: as before.
        match resumed(mark) {
            Some(crate::preload_resume::Resume::Finished) => {}
            Some(crate::preload_resume::Resume::Open(left)) => {
                crate::preload_ui::set_resume(left);
                return ready.warmup_mark.clone();
            }
            None => return ready.warmup_mark.clone(),
        }
    }
    if clearing || ready.preload_mark.is_none() {
        return None;
    }
    let cfg = victory_core::Config::load().ok()?;
    let empty = needs_pipelines(&cfg.cache_dir.join("pipelines"));
    if empty && ready.preload_mark.is_some() {
        println!("The shader cache has no pipelines made for this version: preloading shaders before the game starts.");
        println!("This can take a while.");
    }
    empty.then(|| ready.preload_mark.clone()).flatten()
}

/// What the progress record beside `mark` decides, with the switch on and a whole record there.
/// `Finished` writes the mark (and drops the record): the start then goes on to the checks that follow.
fn resumed(mark: &Path) -> Option<crate::preload_resume::Resume> {
    if crate::preload_resume::on() { resumed_from_record(mark) } else { None }
}

/// Whether the start says "not fully preloaded": always, except with `VICTORY_PRELOAD_RESUME` on and a
/// record that saw the end (`preload_needed` then writes the mark and says the preload had finished).
/// Reads the record only; nothing is written here.
fn says_not_preloaded(mark: &Path, resume_on: bool) -> bool {
    !(resume_on
        && crate::preload_resume::read(mark).is_some_and(|p| p.decide() == crate::preload_resume::Resume::Finished))
}

/// [`resumed`], whatever the switch says.
fn resumed_from_record(mark: &Path) -> Option<crate::preload_resume::Resume> {
    let decision = crate::preload_resume::read(mark)?.decide();
    if decision == crate::preload_resume::Resume::Finished {
        let written = mark.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(mark).map(drop)
        });
        match written {
            Ok(()) => {
                crate::preload_resume::clear(mark);
                println!("VICTORY_PRELOAD_RESUME: the earlier preload had finished; not asking again");
            }
            // Not written: the window opens as it always did.
            Err(e) => {
                println!("Could not record the completed preload ({}): {e}", mark.display());
                return None;
            }
        }
    }
    Some(decision)
}

/// The title's pipeline book is there (what a preload makes from) but no host
/// pipelines were made from it. Without a book a preload has nothing to make,
/// and the game records one as it plays.
fn needs_pipelines(pipelines: &Path) -> bool {
    fn made_in(dir: &Path) -> bool {
        std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                made_in(&e.path())
            } else {
                e.file_name().to_string_lossy().starts_with("host-pipelines.bin")
                    && e.metadata().is_ok_and(|m| m.len() > 0)
            }
        })
    }
    pipelines.join("known-pipelines.bin").is_file() && !made_in(pipelines)
}

/// Finds the title, puts the settings into the environment and names the
/// log file (`VICTORY_LOG_FILE`). Called first thing, before any thread of
/// ours is started and before logging is set up.
pub(crate) fn prepare(o: &Play) -> Result<Ready> {
    let program = std::env::current_exe().context("this program's own path")?;
    let here = program.parent().map(Path::to_path_buf).unwrap_or_default();
    let exe = match &o.exe {
        Some(exe) => exe.clone(),
        None => [here.join(GAME), PathBuf::from(GAME)].into_iter().find(|p| p.is_file()).with_context(|| {
            format!(
                "no {GAME} beside this program ({}): put the program into your own dump's folder, \
                 or name the title's executable (`victory play <path to {GAME}>`)",
                here.display()
            )
        })?,
    };
    anyhow::ensure!(exe.is_file(), "no {}", exe.display());
    let exe =
        std::fs::canonicalize(&exe).map_or(exe, |canonical| without_verbatim_prefix(&canonical));

    let home = home()?;
    std::fs::create_dir_all(&home).with_context(|| format!("creating {}", home.display()))?;
    let menu_file = home.join("victory-settings.txt");
    let menu = parse_menu(&read_settings_text(&menu_file));
    if std::env::var_os("VICTORY_ADAPTER").is_none()
        && let Some((_, adapter)) = menu.iter().rev().find(|(k, v)| k == "VICTORY_ADAPTER" && !v.is_empty())
    {
        // SAFETY: before any worker thread is spawned, so adapter queries inspect the saved GPU.
        unsafe { std::env::set_var("VICTORY_ADAPTER", adapter) };
    }
    check_shader_model()?;
    let caps = victory_hle::streamline::GpuCaps::detect();
    let said;
    let o = if o.fsr == "auto" {
        said = Play { fsr: fsr_auto(&here, &caps).to_owned(), ..o.clone() };
        &said
    } else {
        o
    };
    let ram_info = victory_hle::streamline::ram_and_page_files();
    if let Some((ram, files)) = &ram_info
        && let Some(warning) = memory_warning(*ram, files)
            .or_else(|| managed_page_file_warning(*ram, files, victory_hle::streamline::commit_limit()))
    {
        println!("{warning}");
    }

    let picked = menu.iter().rev().find(|(k, _)| k == "VICTORY_MENU_DLSS").map(|(_, v)| v.as_str());
    let (planned, _) = settings_for_gpu(o, &menu, Some(Path::new(".")), Some(&caps));
    let uses_pc_fsr = planned.get("VICTORY_PC_FSR").is_some_and(|v| v == "1");
    let dlss_picked = picked.is_some_and(|d| DLSS_MODES.contains(&d));
    if caps.dlss && !uses_pc_fsr && planned.contains_key("VICTORY_DLSS") && streamline_dir(&here).is_none() {
        offer_dlss(dlss_picked);
    }
    let streamline = streamline_dir(&here);
    let (mut s, series_s) = settings_for_gpu(o, &menu, streamline.as_deref(), Some(&caps));
    let vram_mb = card_mb(o);
    let fg_active = s.get("VICTORY_MENU_FRAMEGEN").is_some_and(|v| v != "0" && !v.is_empty());
    if let Some((ram, _)) = &ram_info
        && let Some(note) = low_ram_series_x_warning(series_s, *ram, vram_mb)
    {
        println!("{note}");
    } else if let Some(note) = small_vram_series_x_fg_warning(series_s, fg_active, vram_mb) {
        println!("{note}");
    }
    let no_dlss_note = s.remove(NO_DLSS_NOTE).unwrap_or_default();
    if victory_hle::streamline::adapter_name()
        .is_some_and(|n| n.to_ascii_lowercase().contains("nvidia"))
    {
        let exe_name = crate::nvprofile::running_exe();
        let heap_status = crate::nvprofile::probe(std::slice::from_ref(&exe_name));
        if let Some(label) = crate::nvprofile::menu_label(&heap_status) {
            s.insert("VICTORY_MENU_NV_HEAP".to_owned(), label);
        }
        let rt_on = s.get("VICTORY_HW_RT").is_some_and(|v| v == "1")
            || s.get("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
        if rt_on && let Some(warn) = crate::nvprofile::rt_warning(&heap_status, &exe_name) {
            println!("nv-profile     WARNING: {warn}");
        }
    }
    // Mouse and keyboard (F1, MOUSE AND KEYBOARD; ItsMK1/VIctory-MnK-patches, GPL-3.0): the
    // bindings in `bindings.ini` here, written with the defaults the first time; a
    // VICTORY_MNK_BINDINGS already set (--set) names another file. Keep a
    // local profile available to F1 import/export while M&K is disabled.
    if !s.contains_key("VICTORY_MNK_BINDINGS") {
        let file = home.join("bindings.ini");
        let _ = default_bindings(&file);
        if file.is_file() && s.get("VICTORY_MNK").is_some_and(|v| v == "1") {
            println!("mouse/keyboard on: keys and sensitivity in {}", file.display());
            s.insert("VICTORY_MNK_BINDINGS".to_owned(), file.to_string_lossy().into_owned());
        }
    }
    // Keep an explicit FidelityFX SDK directory in the environment (resolved from any relative
    // path here) even when FSR is off, so F1 restarts from another working directory keep it.
    if let Some(dir) = s.get("VICTORY_FIDELITYFX_DIR").cloned().or_else(|| {
        (!menu.iter().rev().any(|(k, v)| k == "VICTORY_FIDELITYFX_DIR" && v.is_empty()))
            .then(|| std::env::var("VICTORY_FIDELITYFX_DIR").ok())
            .flatten()
            .filter(|v| !v.is_empty())
    }) {
        let path = Path::new(&dir);
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
        };
        s.insert("VICTORY_FIDELITYFX_DIR".to_owned(), abs.to_string_lossy().into_owned());
    }
    let uses_pc_fsr = s.get("VICTORY_PC_FSR").is_some_and(|v| v == "1");
    let uses_fsr_fg = s.contains_key("VICTORY_FSR_FRAMEGEN");
    if uses_pc_fsr || uses_fsr_fg {
        let named = s.get("VICTORY_FIDELITYFX_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
        let find = |framegen| fidelityfx_dir(&here, named.clone(), uses_pc_fsr, framegen);
        let mut dir = find(uses_fsr_fg);
        if dir.is_none() {
            let chosen = s.get("VICTORY_MENU_FG_TYPE").is_some_and(|t| matches!(t.as_str(), "fsr" | "fsr4"));
            let card = victory_hle::streamline::adapter_name().unwrap_or_default();
            if uses_pc_fsr || chosen || !victory_hle::streamline::dlss_framegen_card(&card) {
                offer_fsr(if uses_pc_fsr || chosen { "" } else { &card }, uses_pc_fsr, false);
            }
            dir = find(uses_fsr_fg);
            if uses_pc_fsr {
                dir = dir.or_else(|| find(false));
            }
        }
        if let Some(dir) = dir {
            s.insert("VICTORY_FIDELITYFX_DIR".to_owned(), dir.to_string_lossy().into_owned());
        }
    }
    // MFG Unlocker (F1, MFG UNLOCKER): gated off on detected RTX 20/30 where frame generation is always Off.
    let detected_caps = victory_hle::streamline::GpuCaps::detect();
    let mods = mod_dlls(&here);
    if s.contains_key("VICTORY_DLSS")
        && detected_caps.is_rtx_20_30()
        && detected_caps.max_framegen_x("dlss", true, false) > 0
        && !menu.iter().any(|(k, _)| k == "VICTORY_MFG_UNLOCKER")
        && !s.contains_key("VICTORY_MFG_UNLOCKER")
        && mods.is_empty()
        && let Some(card) = victory_hle::streamline::adapter_name().filter(|c| older_rtx(c))
        && offer_mfg(&card, &menu_file)
    {
        s.insert("VICTORY_MFG_UNLOCKER".to_owned(), "1".to_owned());
    }
    // F1's FORCE 3X ON RTX 40 (`VICTORY_FORCE_MFG_RTX40=1`): gated off on detected RTX 40 where FG is locked to 2x.
    let forced = s.get("VICTORY_FORCE_MFG_RTX40").map(String::as_str) == Some("1");
    if forced && detected_caps.is_rtx_40() && detected_caps.max_framegen_x("dlss", false, true) >= 3 {
        force_mfg(&mut s);
    }
    // The first start of this shader translator (no mark for its translator+GPU+driver yet):
    // every shader is made before the game runs (main.rs calls `preload`), so the driver has
    // them all before the title's first frame instead of making them while the world loads.
    // `--set VICTORY_WARMUP_RESTART=<seconds>`: the warm-up restart instead.
    // With or without frame generation: draws wait for their pipelines
    // (VICTORY_PIPELINE_WAIT_ALL), so a start that makes them in the world stutters (#4176).
    // A named VICTORY_CACHE_DIR (benches, tests) preloads only when its pipelines are missing.
    // Only when preloading succeeds is the mark written (`finish_preload`), so cancelling
    // mid-preload does not skip completing it on the next launch.
    let clearing = std::env::var_os("VICTORY_CLEAR_SHADERS").is_some_and(|v| v == "1");
    let restart = s.contains_key("VICTORY_WARMUP_RESTART");
    let named_cache = std::env::var_os("VICTORY_CACHE_DIR").is_some();
    // `VICTORY_WARM_SHARED` (default on unless `0`): the preload's "done" mark is by content
    // (translator, card, driver, and shader-translation switches such as `VICTORY_HW_RT`),
    // not by this exe's bytes: exe-only updates reuse it, while toggling ray tracing triggers
    // a one-time preload for the new DXIL/PSO set instead of stalling in-game.
    let by_content = shared_marks(&s).then(|| shared_mark(&home, &s)).flatten();
    let preload_mark = (!restart).then(|| by_content.clone().or_else(|| mark_path(&home, &program))).flatten();
    let warmup_mark = if !clearing && !restart && !named_cache {
        match window_mark(&home, &program, by_content.as_deref()) {
            Some(mark) => {
                let warm_dir = home.join("warmed");
                let translator_mark = warmup_mark(&home, &s);
                let legacy_ok = default_non_rt_shader_switches(&s)
                    && (shared_mark_legacy(&home).is_some_and(|m| m.is_file())
                        || has_legacy_warmed_mark(&warm_dir));
                let migrated = by_content.is_some()
                    && has_warm_pipeline_library(&home, &s)
                    && (translator_mark.is_file() || legacy_ok);
                if migrated {
                    if let Some(dir) = mark.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(&mark, "migrated from warm host-pipelines.bin\r\n");
                    None
                } else {
                    Some(mark)
                }
            }
            None => None,
        }
    } else {
        None
    };
    if let Some(mark) = &warmup_mark
        && says_not_preloaded(mark, crate::preload_resume::on())
    {
        println!("First start with this shader translator or shader settings (e.g. ray tracing): preloading shaders and pipelines,");
        println!("once (updates that do not change the translator or shader settings skip this step automatically).");
    }
    // Where the menu saves, and how it starts the title again: with this start's options.
    s.insert("VICTORY_MENU_FILE".to_owned(), menu_file.to_string_lossy().into_owned());
    set_restart(&mut s, &program, &exe, o);
    let log = log_file(&home.join("logs"))?;
    let console = if series_s { "series-s" } else { "series-x" };
    let line: Vec<String> = s.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mods_line = if mods.is_empty() {
        String::new()
    } else {
        println!("Beside this program, loaded in its place by Windows: {} (a mod, e.g. MFG Unlocker).", mods.join(", "));
        format!("# proxy DLLs found beside victory.exe: {}\n", mods.join(" "))
    };
    let note_lines: String = no_dlss_note.lines().map(|l| format!("# {l}\n")).collect();
    for l in no_dlss_note.lines() {
        println!("{l}");
    }
    let build_kind = if cfg!(feature = "diagnostics") {
        "diagnostics"
    } else if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    std::fs::write(
        &log,
        format!(
            "# version={} console={console} build={build_kind} switches: {}\n{mods_line}{note_lines}",
            env!("VICTORY_BUILD"),
            line.join(" ")
        ),
    )
        .with_context(|| format!("writing {}", log.display()))?;
    println!("Log: {}", log.display());
    s.insert("VICTORY_LOG_FILE".to_owned(), log.to_string_lossy().into_owned());

    let leftover = leftovers(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()));
    // SAFETY: the first thing this process does: no other thread of ours runs yet.
    unsafe {
        for k in leftover {
            std::env::remove_var(k);
        }
        for (k, v) in &menu {
            if v.is_empty() && !s.contains_key(k) {
                std::env::remove_var(k);
            }
        }
        for (k, v) in &s {
            std::env::set_var(k, v);
        }
    }
    keep_ram();
    Ok(Ready { exe, series_s, warmup_mark, preload_mark })
}

/// `VICTORY_KEEP_RAM_GB=<n>` (unset: nothing): a hard minimum of `n` GB for
/// this process's working set, so that Windows does not trim the game's
/// memory out to the page file under pressure. On a 32 GB PC the game
/// commits about 28 GB; when the PC ran low, Windows cut its working set
/// from 15 GB to 2 GB at once and the game ran at half speed for minutes
/// while it read its memory back from disk. Other programs are paged out
/// instead. Too large a number for the PC, and Windows refuses it (logged).
fn keep_ram() {
    let Some(gb) = std::env::var("VICTORY_KEEP_RAM_GB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|gb| *gb > 0)
    else {
        return;
    };
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSizeEx(process: isize, min: usize, max: usize, flags: u32) -> i32;
        fn GetLastError() -> u32;
    }
    // QUOTA_LIMITS_HARDWS_MIN_ENABLE: the minimum is kept even under
    // pressure; QUOTA_LIMITS_HARDWS_MAX_DISABLE: the maximum is only a hint.
    const FLAGS: u32 = 0x1 | 0x8;
    let min = gb << 30;
    // SAFETY: our own process's pseudo handle and plain sizes.
    let (ok, error) = unsafe {
        let ok = SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, min.saturating_mul(2), FLAGS) != 0;
        (ok, if ok { 0 } else { GetLastError() })
    };
    if ok {
        println!("Memory: at least {gb} GB of the game's memory is kept in RAM (VICTORY_KEEP_RAM_GB).");
    } else {
        println!("Memory: Windows refused to keep {gb} GB in RAM (error {error}); running without it.");
    }
}

/// What a plain `victory play` puts into the environment, for `shaders`, `warm` and
/// `preload` run on their own: several of these switches are part of the shader cache
/// key, so translations and pipelines made without them are not the ones a start looks for.
/// A variable already set stays as it is, and a start's `--set` is not known here (as a
/// `preload` that `play` runs gets those through the environment it already has).
pub(crate) fn apply_defaults() {
    #[derive(clap::Parser)]
    struct Plain {
        #[command(flatten)]
        play: Play,
    }
    use clap::Parser;
    let Ok(home) = home() else { return };
    let menu = parse_menu(&read_settings_text(&home.join("victory-settings.txt")));
    let caps = victory_hle::streamline::GpuCaps::detect();
    let (s, _) = settings_for_gpu(&Plain::parse_from(["play"]).play, &menu, None, Some(&caps));
    // SAFETY: before anything else is set up: no other thread of ours runs yet.
    unsafe {
        for (k, v) in s.iter().filter(|(k, _)| std::env::var_os(k).is_none()) {
            std::env::set_var(k, v);
        }
    }
}

/// A PowerShell word holding `text` as it is.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The arguments the warm-up and the F1 menu's restarts start the title
/// again with (`VICTORY_MENU_ARGS`, after `& $env:VICTORY_MENU_PLAY` in PowerShell):
/// this start's own options, so those given on the command line (`--series-s`,
/// `--dlss`, `--framegen`, `--set` ...) are kept. Values saved in the F1 menu
/// still win over them, as at every start. A preload is not asked again.
fn restart_args(o: &Play) -> String {
    let mut args = vec!["play".to_owned(), "$env:VICTORY_MENU_EXE".to_owned()];
    if o.series_s {
        args.push("--series-s".to_owned());
    }
    args.extend(["--res".to_owned(), quoted(&o.res), "--dlss".to_owned(), quoted(&o.dlss)]);
    if let Some(x) = o.framegen {
        args.extend(["--framegen".to_owned(), x.to_string()]);
    }
    if o.framegen_ready && !o.no_framegen_ready {
        args.push("--framegen-ready".to_owned());
    }
    args.extend(["--fg-type".to_owned(), quoted(&o.fg_type), "--fps".to_owned(), o.fps.to_string()]);
    if o.fsr != "auto" {
        args.extend(["--fsr".to_owned(), quoted(&o.fsr)]);
    }
    if o.native_mouse {
        args.push("--native-mouse".to_owned());
    }
    if let Some(keys) = &o.keys {
        args.extend(["--keys".to_owned(), quoted(keys)]);
    }
    if o.low_memory {
        args.push("--low-memory".to_owned());
    }
    if o.keep_memory {
        args.push("--keep-memory".to_owned());
    }
    if o.texture_max > 0 {
        args.extend(["--texture-max".to_owned(), o.texture_max.to_string()]);
    }
    if let Some(mb) = o.card_mb {
        args.extend(["--card-mb".to_owned(), mb.to_string()]);
    }
    for more in &o.more {
        args.extend(["--set".to_owned(), quoted(more)]);
    }
    args.join(" ")
}

/// The `VICTORY_...` variables to clear: every one but the kept paths.
/// Names compare without case, as Windows reads them: a differently cased
/// leftover would survive the clearing and still answer the settings'
/// lookups.
fn leftovers(names: impl Iterator<Item = String>) -> Vec<String> {
    names.filter(|k| stale_switch(k)).collect()
}

/// Whether the console window is this start's own: no other process is in it (a double
/// click made it), or the F1 menu's restart made it (`VICTORY_MENU_PLAY` is set there, with
/// its PowerShell in the console too). Started from a console someone is typing in, it is
/// theirs. Asked before the settings clear the `VICTORY_...` variables.
pub(crate) fn console_is_ours() -> bool {
    use windows_sys::Win32::System::Console::GetConsoleProcessList;
    let mut ids = [0u32; 4];
    // SAFETY: the list has the room it says.
    let count = unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) };
    count == 1 || std::env::var_os("VICTORY_MENU_PLAY").is_some()
}

/// The window the console is shown in: Windows Terminal's (the console's own window is
/// hidden and owned by it), or the old console's own.
fn console_window() -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor};
    // SAFETY: plain queries of windows.
    unsafe {
        let console = GetConsoleWindow();
        if console.is_null() {
            return None;
        }
        let top = GetAncestor(console, GA_ROOTOWNER);
        Some(if top.is_null() { console } else { top })
    }
}

/// The console window goes to the taskbar once the game is about to start: its lines are
/// for reports, not for watching (they are all in the log file too). Only a console that is
/// this start's own (`ours`, [`console_is_ours`]); `VICTORY_SHOW_CONSOLE=1` leaves it open.
pub(crate) fn minimise_console(ours: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWMINNOACTIVE, ShowWindow};
    if !ours || std::env::var_os("VICTORY_SHOW_CONSOLE").is_some_and(|v| v == "1") {
        return;
    }
    if let Some(window) = console_window() {
        // SAFETY: a window handle just asked for.
        unsafe { ShowWindow(window, SW_SHOWMINNOACTIVE) };
    }
}

/// The console window back on the screen, for an error to be read.
pub(crate) fn restore_console() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_RESTORE, ShowWindow};
    if let Some(window) = console_window() {
        // SAFETY: a window handle just asked for.
        unsafe { ShowWindow(window, SW_RESTORE) };
    }
}

/// After a start that went wrong in a window of its own (a double click):
/// the text stays until a key is pressed.
pub(crate) fn hold_window() {
    if can_ask() {
        print!("Press Enter to close this window.");
        let _ = std::io::stdout().flush();
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_the_shader_cache_leaves_the_translated_title() {
        let cache = std::env::temp_dir().join(format!("victory-clear-shaders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        for (file, bytes) in [("shaders/00/a.bin", 3), ("shaders/01/b.bin", 4), ("pipelines/known-pipelines.bin", 5), ("images/title.dll", 7)] {
            let path = cache.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; bytes]).unwrap();
        }
        assert_eq!(clear_shaders_in(&cache).unwrap(), 12);
        assert!(!cache.join("shaders").exists());
        assert!(!cache.join("pipelines").exists());
        assert!(cache.join("images/title.dll").is_file());
        // Again, with nothing left to clear.
        assert_eq!(clear_shaders_in(&cache).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn shaders_of_another_translator_are_deleted_once() {
        let cache = std::env::temp_dir().join(format!("victory-stale-shaders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let put = |file: &str, bytes: usize| {
            let path = cache.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; bytes]).unwrap();
        };
        // A cache from before the mark: translated shaders and compiled host
        // pipeline artifacts are deleted; the title's pipeline book and
        // translated image stay so `preload` can rebuild host pipelines.
        put("shaders/00/a.bin", 4);
        put("pipelines/host-pipelines.bin", 6);
        put("pipelines/host-pipelines.next", 2);
        put("pipelines/host-pipelines.lock", 0);
        put("pipelines/host-pipelines.tmp-1", 3);
        put("pipelines/adapters/gpu0/host-pipelines.bin", 8);
        put("pipelines/warm-done.txt", 5);
        put("pipelines/warm-bad.txt", 1);
        let book = [
            "pipelines/known-pipelines.bin",
            "pipelines/known-shaders.bin",
            "pipelines/early-pipelines.txt",
            "pipelines/slow-pipelines.txt",
            "pipelines/static-samplers.txt",
        ];
        for file in book {
            put(file, 9);
        }
        put("images/title.dll", 7);
        assert_eq!(clear_stale_in(&cache, "new 1", false).unwrap(), Some(29));
        assert!(!cache.join("shaders").exists());
        for gone in [
            "pipelines/host-pipelines.bin",
            "pipelines/host-pipelines.next",
            "pipelines/host-pipelines.lock",
            "pipelines/host-pipelines.tmp-1",
            "pipelines/adapters",
            "pipelines/warm-done.txt",
            "pipelines/warm-bad.txt",
        ] {
            assert!(!cache.join(gone).exists(), "{gone} should be deleted");
        }
        for kept in book {
            assert!(cache.join(kept).is_file(), "{kept} should be kept");
        }
        assert!(cache.join("images/title.dll").is_file());
        // The same translator: what it made is kept.
        put("shaders/00/b.bin", 4);
        put("pipelines/adapters/gpu0/host-pipelines.bin", 8);
        assert_eq!(clear_stale_in(&cache, "new 1", false).unwrap(), None);
        assert!(cache.join("shaders/00/b.bin").is_file());
        assert!(cache.join("pipelines/adapters/gpu0/host-pipelines.bin").is_file());
        // Another one: deleted again, the pipeline book still kept, and the mark names it.
        assert_eq!(clear_stale_in(&cache, "newer 1", false).unwrap(), Some(12));
        for kept in book {
            assert!(cache.join(kept).is_file(), "{kept} should survive a second translator change");
        }
        assert_eq!(std::fs::read_to_string(cache.join(TRANSLATOR_MARK)).unwrap(), "newer 1");
        // Only the pipeline book present (no stale artifacts): nothing deleted, mark written.
        let _ = std::fs::remove_file(cache.join(TRANSLATOR_MARK));
        assert_eq!(clear_stale_in(&cache, "newest 1", false).unwrap(), None);
        assert_eq!(std::fs::read_to_string(cache.join(TRANSLATOR_MARK)).unwrap(), "newest 1");
        for kept in book {
            assert!(cache.join(kept).is_file());
        }
        // No cache yet: nothing to delete, the mark is written.
        let _ = std::fs::remove_dir_all(&cache);
        assert_eq!(clear_stale_in(&cache, "new 1", false).unwrap(), None);
        assert!(cache.join(TRANSLATOR_MARK).is_file());
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn done_marks_survive_a_translator_change_only_when_asked() {
        let cache = std::env::temp_dir().join(format!("victory-keep-marks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let put = |file: &str| {
            let path = cache.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"0123456789abcdef name\n").unwrap();
        };
        let all = ["shaders/00/a.bin", "pipelines/host-pipelines.bin", "pipelines/warm-bad.txt", "pipelines/warm-done.txt"];
        for file in all {
            put(file);
        }
        // Kept: the mark. Everything else of another translator goes as before.
        assert!(clear_stale_in(&cache, "new 1", true).unwrap().is_some());
        assert!(cache.join("pipelines/warm-done.txt").is_file());
        for gone in ["shaders", "pipelines/host-pipelines.bin", "pipelines/warm-bad.txt"] {
            assert!(!cache.join(gone).exists(), "{gone}");
        }
        // Off: deleted, as before.
        for file in all {
            put(file);
        }
        assert!(clear_stale_in(&cache, "newer 1", false).unwrap().is_some());
        assert!(!cache.join("pipelines/warm-done.txt").exists());
        let _ = std::fs::remove_dir_all(&cache);
        // The switch is off by default and never with shared marks.
        assert!(!keeps_marks(false, false));
        assert!(keeps_marks(true, false));
        assert!(!keeps_marks(true, true));
        assert!(stale_switch("VICTORY_PRELOAD") && !stale_switch(KEEP_MARKS));
    }

    #[test]
    fn a_book_without_made_pipelines_is_preloaded() {
        let dir = std::env::temp_dir().join(format!("victory-needs-pipelines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("adapters/gpu0")).unwrap();
        // No book: nothing to make.
        assert!(!needs_pipelines(&dir));
        std::fs::write(dir.join("known-pipelines.bin"), [1u8; 8]).unwrap();
        assert!(needs_pipelines(&dir));
        std::fs::write(dir.join("adapters/gpu0/host-pipelines.bin"), [1u8; 8]).unwrap();
        assert!(!needs_pipelines(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsuccessful_preload_is_retried_on_the_next_start() {
        use std::os::windows::process::ExitStatusExt;
        use std::process::ExitStatus;

        let dir = tempfile::tempdir().unwrap();
        let mark = warmup_mark(dir.path(), &BTreeMap::new());
        assert!(!mark.exists());

        finish_preload(Err(std::io::ErrorKind::NotFound.into()), Some(&mark), 0.0);
        assert!(!mark.exists());

        finish_preload(Ok(ExitStatus::from_raw(1)), Some(&mark), 0.0);
        assert!(!mark.exists());

        finish_preload_with_book(Ok(ExitStatus::from_raw(0)), Some(&mark), 0.0, false);
        assert!(!mark.exists(), "first-install preload with 0 known pipelines must not stamp warmup_mark");

        finish_preload(Ok(ExitStatus::from_raw(0)), Some(&mark), 0.0);
        assert!(mark.is_file());
        assert!(small_vram_series_x_fg_warning(false, true, Some(7_949)).is_some());
        assert!(small_vram_series_x_fg_warning(true, true, Some(7_949)).is_none());
        assert!(small_vram_series_x_fg_warning(false, false, Some(7_949)).is_none());
        assert!(small_vram_series_x_fg_warning(false, true, Some(12_000)).is_none());
    }

    #[test]
    fn a_record_that_saw_the_end_writes_the_mark_and_another_opens_the_window() {
        use crate::preload_resume::{Left, Partial, Resume, path_for, read, write};
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("warmed").join("0123456789abcdef");
        assert_eq!(resumed_from_record(&mark), None);

        let stopped = Partial { step: 2, done: 100, total: 400, finished: false };
        write(&mark, &stopped).unwrap();
        assert_eq!(resumed_from_record(&mark), Some(Resume::Open(Some(Left { count: 300, files: false }))));
        assert!(!mark.exists());
        assert_eq!(read(&mark), Some(stopped));

        write(&mark, &Partial { step: 3, done: 5, total: 5, finished: true }).unwrap();
        assert_eq!(resumed_from_record(&mark), Some(Resume::Finished));
        assert!(mark.is_file());
        assert!(!path_for(&mark).exists());
    }

    #[test]
    fn the_not_preloaded_warning_is_not_said_for_a_finished_record() {
        use crate::preload_resume::{Partial, write};
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("warmed").join("0123456789abcdef");
        assert!(says_not_preloaded(&mark, true), "no record");
        assert!(says_not_preloaded(&mark, false));

        write(&mark, &Partial { step: 2, done: 100, total: 400, finished: false }).unwrap();
        assert!(says_not_preloaded(&mark, true), "unfinished record");

        write(&mark, &Partial { step: 3, done: 5, total: 5, finished: true }).unwrap();
        assert!(!says_not_preloaded(&mark, true), "finished record");
        assert!(says_not_preloaded(&mark, false), "switch off: as before");
        assert!(crate::preload_resume::path_for(&mark).exists(), "nothing was written or cleared");
    }

    #[test]
    fn shared_preload_mark_is_by_content_not_by_exe() {
        let home = Path::new("h");
        let off = [("VICTORY_HW_RT", ""), ("VICTORY_EXACT64", EXACT64_NO_RT)];
        let hw_rt = [("VICTORY_HW_RT", "1"), ("VICTORY_EXACT64", EXACT64_RT)];
        let a = shared_mark_in(home, "t1", "card", 7, &off);
        assert_eq!(a, shared_mark_in(home, "t1", "card", 7, &off));
        assert_ne!(a, shared_mark_in(home, "t2", "card", 7, &off), "translator");
        assert_ne!(a, shared_mark_in(home, "t1", "card2", 7, &off), "card");
        assert_ne!(a, shared_mark_in(home, "t1", "card", 8, &off), "driver");
        assert_ne!(a, shared_mark_in(home, "t1", "card", 7, &hw_rt), "ray tracing switches");
        assert!(a.starts_with("h/warmed") || a.starts_with(r"h\warmed"));

        let mut base = BTreeMap::from([
            ("VICTORY_EXACT64".to_owned(), EXACT64_NO_RT.to_owned()),
            ("VICTORY_SAMPLED_MARKS".to_owned(), "0".to_owned()),
        ]);
        assert!(default_non_rt_shader_switches(&base));
        base.insert("VICTORY_HW_RT".to_owned(), "1".to_owned());
        assert!(!default_non_rt_shader_switches(&base));
        base.remove("VICTORY_HW_RT");
        base.insert("VICTORY_SAMPLED_MARKS".to_owned(), "1".to_owned());
        assert!(!default_non_rt_shader_switches(&base));
    }

    #[test]
    fn two_exes_share_the_window_mark_only_when_asked() {
        use std::os::windows::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one.exe"), dir.path().join("two.exe"));
        std::fs::write(&one, b"build one").unwrap();
        std::fs::write(&two, b"build two").unwrap();
        let shared = shared_mark_in(dir.path(), "t", "card", 1, &[]);
        // Off: each exe has its own mark.
        assert_ne!(window_mark(dir.path(), &one, None), window_mark(dir.path(), &two, None));
        // On: both wait for the same mark; once one preload wrote it, neither opens the window.
        assert_eq!(window_mark(dir.path(), &one, Some(&shared)), Some(shared.clone()));
        assert_eq!(window_mark(dir.path(), &two, Some(&shared)), Some(shared.clone()));
        finish_preload(Ok(std::process::ExitStatus::from_raw(0)), Some(&shared), 0.0);
        assert!(window_mark(dir.path(), &one, Some(&shared)).is_none());
        assert!(window_mark(dir.path(), &two, Some(&shared)).is_none());
        // Off again: the exe's own mark is still missing.
        assert!(window_mark(dir.path(), &two, None).is_some());
    }

    #[test]
    fn shared_marks_follow_the_setting() {
        let on = BTreeMap::from([("VICTORY_WARM_SHARED".to_owned(), "1".to_owned())]);
        let off = BTreeMap::from([("VICTORY_WARM_SHARED".to_owned(), "0".to_owned())]);
        assert!(shared_marks(&on));
        assert!(!shared_marks(&off));
        // Unset defaults to on in VIctory-MA (matching `warm::shared_on`).
        assert!(shared_marks(&BTreeMap::new()));
    }

    #[test]
    fn exact_programs_follow_ray_tracing() {
        let run = |text: &str, more: &[&str]| {
            let mut o = options();
            o.more = more.iter().map(|m| (*m).to_owned()).collect();
            settings(&o, &parse_menu(text), Some(Path::new("sdk"))).0
        };
        let exact = |s: &BTreeMap<String, String>| s.get("VICTORY_EXACT64").cloned();
        assert_eq!(exact(&run("", &[])).as_deref(), Some(EXACT64_NO_RT));
        assert_eq!(exact(&run("VICTORY_BVH_BUILDER=0\r\n", &[])).as_deref(), Some(EXACT64_NO_RT));
        assert_eq!(exact(&run("VICTORY_BVH_BUILDER=1\r\n", &[])).as_deref(), Some(EXACT64_RT));
        assert_eq!(exact(&run("VICTORY_HW_RT=1\r\n", &[])).as_deref(), Some(EXACT64_RT));
        assert_eq!(exact(&run("", &["VICTORY_HW_RT=1"])).as_deref(), Some(EXACT64_RT));
        assert_eq!(exact(&run("", &["VICTORY_BVH_BUILDER=1"])).as_deref(), Some(EXACT64_RT));
        // Set by hand, it stays.
        assert_eq!(
            exact(&run("VICTORY_HW_RT=1\r\n", &["VICTORY_EXACT64=71883e40"])).as_deref(),
            Some("71883e40")
        );
        assert_eq!(exact(&run("", &["VICTORY_EXACT64=1"])).as_deref(), Some("1"));
        // Uncapped FPS (default 1000) keeps VICTORY_FG_LIMIT_FPS off unless explicitly asked.
        assert_eq!(run("", &[]).get("VICTORY_FG_LIMIT_FPS").map(String::as_str), Some("0"));
        assert_eq!(
            run("", &["VICTORY_FG_LIMIT_FPS=auto"]).get("VICTORY_FG_LIMIT_FPS").map(String::as_str),
            Some("auto")
        );
        assert_eq!(
            run("VICTORY_MENU_FPS=60\r\n", &[]).get("VICTORY_FG_LIMIT_FPS").map(String::as_str),
            Some("auto")
        );
        // Hardware RT clears lingering VICTORY_BVH_BUILDER and defaults preserve VICTORY_LEAVE_OUT.
        let hw = run("VICTORY_HW_RT=1\r\nVICTORY_BVH_BUILDER=1\r\n", &[]);
        assert_eq!(hw.get("VICTORY_HW_RT").map(String::as_str), Some("1"));
        assert_eq!(hw.get("VICTORY_BVH_BUILDER"), None);
        assert_eq!(
            hw.get("VICTORY_LEAVE_OUT").map(String::as_str),
            Some("02384a60fda6f2d0,731a39171b568298")
        );
    }

    /// The default bindings are written where there is no file, and a file that is there is
    /// kept as it is, whatever it holds: also an empty one, and a folder of that name.
    #[test]
    fn the_default_bindings_are_never_written_over_a_file_that_is_there() {
        let home = std::env::temp_dir().join(format!("victory-default-bindings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let file = home.join("bindings.ini");
        default_bindings(&file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), MNK_BINDINGS);
        for own in ["Y = E\nSensitivity = 0.3\n", ""] {
            std::fs::write(&file, own).unwrap();
            default_bindings(&file).expect("a file already there is not an error");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), own);
        }
        // no folder to write in: an error, and nothing made
        let nowhere = home.join("gone").join("bindings.ini");
        assert!(default_bindings(&nowhere).is_err());
        assert!(!nowhere.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    fn options() -> Play {
        Play {
            exe: None,
            series_s: false,
            res: "1440".to_owned(),
            dlss: "quality".to_owned(),
            framegen: None,
            framegen_ready: false,
            no_framegen_ready: false,
            fg_type: "auto".to_owned(),
            fsr: "auto".to_owned(),
            fps: 1000,
            native_mouse: false,
            keys: None,
            more: Vec::new(),
            low_memory: false,
            keep_memory: false,
            texture_max: 0,
            card_mb: Some(0),
            preload: false,
        }
    }

    #[test]
    fn amd_s_upscaler_takes_dlss_s_place_and_fsr_3_frame_generation_needs_no_dlss() {
        let mut o = options();
        o.fsr = "performance".to_owned();
        o.framegen = Some(2);
        for streamline in [None, Some(Path::new("."))] {
            let (s, _) = settings(&o, &[], streamline);
            let get = |k: &str| s.get(k).map(String::as_str);
            assert_eq!((get("VICTORY_PC_FSR"), get("VICTORY_DLSS_MODE")), (Some("1"), Some("performance")));
            assert_eq!((get("VICTORY_FSR_FRAMEGEN"), get("VICTORY_FRAMEGEN_X")), (Some("1"), Some("2")));
            assert!(!s.contains_key("VICTORY_DLSS") && !s.contains_key("VICTORY_FRAMEGEN"));
            assert_eq!((get("VICTORY_MENU_DLSS"), get("VICTORY_MENU_FRAMEGEN")), (Some("off"), Some("2")));
        }
        o.fsr = "native".to_owned();
        o.framegen = None;
        let (s, _) = settings(&o, &[], None);
        assert_eq!(s["VICTORY_DLSS_MODE"], "dlaa");
        assert!(s.contains_key("VICTORY_PC_FSR") && !s.contains_key("VICTORY_FSR_FRAMEGEN"));
        o.framegen = Some(2);
        o.fg_type = "dlss".to_owned();
        assert!(!settings(&o, &[], None).0.contains_key("VICTORY_FSR_FRAMEGEN"));
        assert!(!settings(&options(), &[], Some(Path::new("."))).0.contains_key("VICTORY_PC_FSR"));
        let again = restart_args(&o);
        assert!(again.contains("--fsr") && again.contains("native"), "{again}");
        assert!(!restart_args(&options()).contains("--fsr"));
    }

    #[test]
    fn gpu_capabilities_enforce_supported_upscaler_and_framegen_at_startup() {
        use victory_hle::streamline::GpuCaps;

        let sdk = Path::new(r"C:\nvidia");
        // AMD RX 9070 XT: DLSS disabled, FSR Quality enabled, auto/dlss default to fsr4, FG clamped to 2x.
        let rx9070 = GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 9070 XT");
        let mut o = options();
        o.dlss = "quality".to_owned();
        o.framegen = Some(4);
        o.fg_type = "auto".to_owned();
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rx9070));
        assert!(!s.contains_key("VICTORY_DLSS"));
        assert_eq!(s["VICTORY_MENU_DLSS"], "off");
        assert_eq!(s["VICTORY_MENU_FSR"], "quality");
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "fsr4");
        assert_eq!(s["VICTORY_PC_FSR"], "1");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "4");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "2");
        o.fg_type = "fsr".to_owned();
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rx9070));
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "fsr");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "1");
        // With both FSR upscaling and Frame Gen turned off, defaulting FG Type to fsr4 must not force PC FSR on.
        let mut rx_off = options();
        rx_off.fsr = "off".to_owned();
        rx_off.framegen = None;
        rx_off.framegen_ready = false;
        let (s, _) = settings_for_gpu(&rx_off, &[], Some(sdk), Some(&rx9070));
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "fsr4");
        assert!(!s.contains_key("VICTORY_PC_FSR"));
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN"));

        // AMD RX 6800 (RDNA 2): locked to FSR 3 (no auto, no fsr4, no dlss), max 2x.
        let rx6800 = GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 6800");
        o.fg_type = "fsr4".to_owned();
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rx6800));
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "fsr");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "1");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "2");

        // AMD RX 580: DLSS disabled, FSR upscaling enabled, FG Type defaults to MVFG (2x-6x) instead of locking out FG.
        let rx580 = GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 580 Series");
        o.fg_type = "fsr".to_owned();
        o.framegen = Some(6);
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rx580));
        assert_eq!(s["VICTORY_MENU_DLSS"], "off");
        assert_eq!(s["VICTORY_MENU_FSR"], "quality");
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "mvfg");
        assert_eq!(s["VICTORY_MVFG"], "1");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "6");
        assert!(!s.contains_key("VICTORY_FRAMEGEN"));
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN"));

        // NVIDIA RTX 4080: FSR disabled, DLSS enabled, FG clamped to 2x by default (or 3x with legacy FORCE_MFG, 6x with built-in MFG Unlocker).
        let rtx40 = GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 4080");
        o.fg_type = "fsr4".to_owned();
        o.framegen = Some(6);
        let menu = parse_menu("VICTORY_MENU_FSR=performance\r\n");
        let (s, _) = settings_for_gpu(&o, &menu, Some(sdk), Some(&rtx40));
        assert_eq!(s["VICTORY_DLSS"], "1");
        assert_eq!(s["VICTORY_MENU_FSR"], "off");
        assert!(!s.contains_key("VICTORY_PC_FSR"));
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "dlss");
        assert_eq!(s["VICTORY_FRAMEGEN"], "1");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "2");
        let mfg40 = parse_menu("VICTORY_MFG_UNLOCKER=1\r\n");
        let (s_mfg40, _) = settings_for_gpu(&o, &mfg40, Some(sdk), Some(&rtx40));
        assert_eq!(s_mfg40["VICTORY_MENU_FRAMEGEN"], "6");

        // NVIDIA RTX 5070 Ti: FG Type locked to dlss, Frame Gen allows up to 6x.
        let rtx50 = GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 5070 Ti");
        o.fg_type = "fsr".to_owned();
        o.framegen = Some(6);
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rtx50));
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "dlss");
        assert_eq!(s["VICTORY_FRAMEGEN"], "1");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "6");

        // NVIDIA RTX 3080 (and RTX 20): unsupported dlss/auto FG Type defaults to built-in MVFG (2x-6x) over DLSS upscaling,
        // and FSR 3 (2x over DLSS upscaling) is also supported out of the box.
        let rtx30 = GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 3080");
        o.fg_type = "dlss".to_owned();
        o.framegen = Some(6);
        let mfg_menu = parse_menu("VICTORY_MFG_UNLOCKER=1\r\n");
        let (s, _) = settings_for_gpu(&o, &mfg_menu, Some(sdk), Some(&rtx30));
        assert_eq!(s["VICTORY_DLSS"], "1");
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "mvfg");
        assert_eq!(s["VICTORY_MVFG"], "1");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "6");
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN"));
        assert!(!s.contains_key("VICTORY_FRAMEGEN"));

        // Selecting FSR 3 on RTX 3080 pairs VICTORY_FSR_FRAMEGEN=1 (2x) with VICTORY_DLSS=1.
        o.fg_type = "fsr".to_owned();
        o.framegen = Some(4);
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rtx30));
        assert_eq!(s["VICTORY_DLSS"], "1");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "1");
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "fsr");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "2");
        assert!(!s.contains_key("VICTORY_MVFG") && !s.contains_key("VICTORY_FRAMEGEN"));

        // Opt-in MVFG on RTX 3080 keeps DLSS upscaling on, arms VICTORY_MVFG=1, and supports up to 6x.
        o.fg_type = "mvfg".to_owned();
        o.framegen = Some(6);
        let (s, _) = settings_for_gpu(&o, &[], Some(sdk), Some(&rtx30));
        assert_eq!(s["VICTORY_DLSS"], "1");
        assert_eq!(s["VICTORY_MVFG"], "1");
        assert_eq!(s["VICTORY_FRAMEGEN_X"], "6");
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "mvfg");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "6");
        assert!(!s.contains_key("VICTORY_FRAMEGEN") && !s.contains_key("VICTORY_FSR_FRAMEGEN"));

        // Opt-in DittoSR FG + DittoSR upscaler route through VICTORY_PC_FSR=ditto and VICTORY_DITTOSR_FG=1 (2x).
        o.fg_type = "ditto".to_owned();
        o.framegen = Some(4);
        let ditto_menu = parse_menu("VICTORY_DITTOSR_UPSCALE=1\r\n");
        let (s, _) = settings_for_gpu(&o, &ditto_menu, Some(sdk), Some(&rtx30));
        assert_eq!(s["VICTORY_PC_FSR"], "ditto");
        assert_eq!(s["VICTORY_DITTOSR_FG"], "1");
        assert_eq!(s["VICTORY_FRAMEGEN_X"], "2");
        assert_eq!(s["VICTORY_MENU_FG_TYPE"], "ditto");
        assert_eq!(s["VICTORY_MENU_FRAMEGEN"], "2");
        assert!(!s.contains_key("VICTORY_DLSS") && !s.contains_key("VICTORY_FRAMEGEN") && !s.contains_key("VICTORY_FSR_FRAMEGEN"));
        assert!(!s.contains_key(NO_DLSS_NOTE));
    }

    #[test]
    fn fsr_auto_is_for_cards_without_dlss_and_is_off_until_resolved() {
        use victory_hle::streamline::GpuCaps;
        for card in ["AMD Radeon RX 6600", "Intel(R) Arc(TM) A770 Graphics", "NVIDIA GeForce GTX 1660 SUPER"] {
            let caps = GpuCaps::from_adapter(None, card);
            assert!(!caps.dlss && caps.fsr_upscale, "{card}");
        }
        for card in ["NVIDIA GeForce RTX 3090 Ti", "NVIDIA RTX A4000", "Quadro RTX 5000"] {
            let caps = GpuCaps::from_adapter(Some(0x10DE), card);
            assert!(caps.dlss && !caps.fsr_upscale, "{card}");
        }
        let mut o = options();
        o.fsr = "auto".to_owned();
        let (auto, _) = settings(&o, &[], Some(Path::new("x")));
        o.fsr = "off".to_owned();
        assert_eq!(auto, settings(&o, &[], Some(Path::new("x"))).0);
        assert_eq!(auto.get("VICTORY_PC_FSR"), None);
    }

    #[test]
    fn small_vram_cards_get_safe_caps_and_overrides_still_win() {
        let get = |s: &BTreeMap<String, String>, k: &str| s.get(k).cloned();
        let mut o = options();
        o.series_s = true;
        o.dlss = "off".to_owned();
        o.card_mb = Some(8_100);
        let (s, _) = settings(&o, &[], None);
        assert_eq!(get(&s, "VICTORY_TEXTURE_MAX").as_deref(), Some("1024"));
        assert_eq!(get(&s, "VICTORY_TEXTURE_POOL").as_deref(), Some("1"));
        assert_eq!(get(&s, "VICTORY_CARD_ROOM_FOR_TARGETS_MB").as_deref(), Some("256"));
        assert_eq!(get(&s, "VICTORY_TEXTURE_ROOM_PERCENT").as_deref(), Some("94"));
        o.series_s = false;
        assert_eq!(get(&settings(&o, &[], None).0, "VICTORY_CARD_ROOM_FOR_TARGETS_MB").as_deref(), Some("768"));
        o.texture_max = 2048;
        assert_eq!(get(&settings(&o, &[], None).0, "VICTORY_TEXTURE_MAX").as_deref(), Some("2048"));
        o.texture_max = 0;
        o.more = vec!["VICTORY_TEXTURE_MAX=0".to_owned()];
        assert_eq!(get(&settings(&o, &[], None).0, "VICTORY_TEXTURE_MAX").as_deref(), Some("0"));
        o.more.clear();
        o.card_mb = Some(24_000);
        assert_eq!(get(&settings(&o, &[], None).0, "VICTORY_TEXTURE_MAX"), None);
    }

    /// The clearing takes every `VICTORY_...` variable however it is
    /// cased, and leaves the kept paths: Windows reads the names without
    /// case, so `victory_framegen` would answer a `VICTORY_FRAMEGEN`
    /// lookup and survive the settings.
    #[test]
    fn a_differently_cased_victory_leftover_is_cleared_too() {
        let names = [
            "victory_framegen",
            "Victory_Fps",
            "VICTORY_GAME_DIR",
            "OTHER_VICTORY",
            "victory_lowercase",
        ];
        let gone = leftovers(names.into_iter().map(String::from));
        assert_eq!(
            gone,
            ["victory_framegen", "Victory_Fps", "victory_lowercase"]
        );
    }

    #[test]
    fn restart_arguments_keep_the_title_path_out_of_powershell_source() {
        let launcher = Path::new(r"C:\Player’s files\victory.exe");
        let title = Path::new(r"D:\Jeux 雪\Player's game.exe");
        let mut settings = BTreeMap::new();
        for (ready, disabled) in [(false, false), (true, false), (true, true)] {
            let o = Play {
                framegen_ready: ready,
                no_framegen_ready: disabled,
                ..options()
            };
            set_restart(&mut settings, launcher, title, &o);
            assert_eq!(Path::new(&settings["VICTORY_MENU_PLAY"]), launcher);
            assert_eq!(Path::new(&settings["VICTORY_MENU_EXE"]), title);
            assert_eq!(
                Path::new(&settings["VICTORY_MENU_CWD"]),
                std::env::current_dir().unwrap()
            );
            let args = &settings["VICTORY_MENU_ARGS"];
            assert!(args.starts_with("play $env:VICTORY_MENU_EXE "));
            assert_eq!(
                args.split_whitespace().any(|arg| arg == "--framegen-ready"),
                ready && !disabled
            );
        }
    }

    #[test]
    fn a_restart_keeps_the_options_of_the_command_line() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Line {
            #[command(flatten)]
            play: Play,
        }
        let first = [
            "x", "--series-s", "--dlss", "performance", "--framegen", "2", "--fg-type", "dlss", "--set", "VICTORY_MFG_UNLOCKER=1", "--set",
            "VICTORY_X=a b's", "--preload",
        ];
        let o = Line::try_parse_from(first).unwrap().play;
        let args = restart_args(&o);
        assert_eq!(
            args,
            r"play $env:VICTORY_MENU_EXE --series-s --res '1440' --dlss 'performance' --framegen 2 --fg-type 'dlss' --fps 1000 --set 'VICTORY_MFG_UNLOCKER=1' --set 'VICTORY_X=a b''s'"
        );
        // Read back as PowerShell reads it: the same options again, and no preload.
        let mut words: Vec<String> = Vec::new();
        let (mut word, mut open, mut chars) = (String::new(), false, args.chars().peekable());
        while let Some(c) = chars.next() {
            match c {
                '\'' if open && chars.peek() == Some(&'\'') => {
                    word.push('\'');
                    chars.next();
                }
                '\'' => open = !open,
                ' ' if !open => words.push(std::mem::take(&mut word)),
                _ => word.push(c),
            }
        }
        words.push(word);
        assert_eq!(words[1], "$env:VICTORY_MENU_EXE");
        let again = Line::try_parse_from(std::iter::once("x".to_owned()).chain(words.into_iter().skip(2))).unwrap().play;
        assert_eq!(restart_args(&again), args);
        assert!(o.preload && !again.preload);
        let plain = Line::try_parse_from(["x"]).unwrap().play;
        assert_eq!(
            restart_args(&plain),
            r"play $env:VICTORY_MENU_EXE --res '1440' --dlss 'quality' --fg-type 'auto' --fps 1000"
        );
    }

    #[test]
    fn the_verbatim_prefix_goes_and_a_share_keeps_its_server() {
        let plain = |p: &str| without_verbatim_prefix(Path::new(p));
        assert_eq!(
            plain(r"\\?\C:\Games\GTA6\game_scarlett_master.exe"),
            Path::new(r"C:\Games\GTA6\game_scarlett_master.exe")
        );
        // What `canonicalize` gives a title on a network share or mapped drive: still a share.
        assert_eq!(
            plain(r"\\?\UNC\nas\games\GTA6\game_scarlett_master.exe"),
            Path::new(r"\\nas\games\GTA6\game_scarlett_master.exe")
        );
        assert_eq!(
            plain(r"D:\dump\game_scarlett_master.exe"),
            Path::new(r"D:\dump\game_scarlett_master.exe")
        );
    }

    #[test]
    fn play_keeps_the_storage_paths_when_resetting_switches() {
        for name in ["VICTORY_HOME", "VICTORY_Home", "VICTORY_CACHE_DIR", "VICTORY_DATA_DIR"] {
            assert!(!stale_switch(name), "{name}");
        }
        assert!(!stale_switch("VICTORY_KEEP_OLD_SHADERS"));
        assert!(!stale_switch("Victory_Keep_Old_Shaders"));
        assert!(stale_switch("VICTORY_PRELOAD"));
        assert!(stale_switch("VICTORY_LOG_FILE"));
    }

    #[test]
    fn dlaa_at_4k_makes_room_for_the_full_scene() {
        let mut o = options();
        (o.res, o.dlss) = ("4k".to_owned(), "dlaa".to_owned());
        let (s, _) = settings(&o, &[], Some(Path::new("x")));
        let get = |k: &str| s.get(k).map(String::as_str);
        assert_eq!((get("VICTORY_RT_HEAP_MB"), get("VICTORY_SCENE_POOL_MB")), (Some("8000"), Some("1600")));
        assert_eq!(get("VICTORY_NATIVE_SIZE"), None);
        // Not at 1440p, not with another mode, not on Series S.
        for (res, dlss, series_s) in [("1440", "dlaa", false), ("4k", "quality", false), ("4k", "dlaa", true)] {
            let mut o = options();
            (o.res, o.dlss, o.series_s) = (res.to_owned(), dlss.to_owned(), series_s);
            let (s, _) = settings(&o, &[], Some(Path::new("x")));
            assert!(!s.contains_key("VICTORY_RT_HEAP_MB") && !s.contains_key("VICTORY_NATIVE_SIZE"), "{res} {dlss} {series_s}");
        }
    }

    #[test]
    fn the_series_s_picture_size_sets_its_switches() {
        let get = |s: &BTreeMap<String, String>, k: &str| s.get(k).cloned();
        let s_menu = |more: &str| parse_menu(&format!("VICTORY_MENU_CONSOLE=series-s\nVICTORY_MENU_DLSS=performance\n{more}"));
        let (s, _) = settings(&options(), &s_menu(""), Some(Path::new("x")));
        assert_eq!((get(&s, "VICTORY_NATIVE_1440P"), get(&s, "VICTORY_MENU_S_OUT").as_deref()), (None, Some("")));
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_S_OUT=1440\n"), Some(Path::new("x")));
        assert_eq!((get(&s, "VICTORY_NATIVE_1440P").as_deref(), get(&s, "VICTORY_NATIVE_SIZE")), (Some("1"), None));
        assert_eq!(get(&s, "VICTORY_MENU_S_OUT").as_deref(), Some("1440"));
        // 4K: the output size too (run.rs gives it the Series X's heap and pool sizes)
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_S_OUT=4k\n"), Some(Path::new("x")));
        assert_eq!((get(&s, "VICTORY_NATIVE_1440P").as_deref(), get(&s, "VICTORY_NATIVE_SIZE").as_deref()), (Some("1"), Some("3840x2160")));
        // no DLSS (no NVIDIA files): the game's 1920x1080, and a note says so
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_S_OUT=4k\n"), None);
        assert_eq!((get(&s, "VICTORY_NATIVE_1440P"), get(&s, "VICTORY_MENU_S_OUT").as_deref()), (None, Some("")));
        assert!(get(&s, NO_DLSS_NOTE).is_some_and(|n| n.contains("1920X1080")));
        // Series X: not its row
        let (s, series_s) = settings(&options(), &parse_menu("VICTORY_MENU_CONSOLE=series-x\nVICTORY_MENU_DLSS=quality\nVICTORY_MENU_S_OUT=4k\n"), Some(Path::new("x")));
        assert!(!series_s);
        // (VICTORY_NATIVE_1440P there is RESOLUTION's 2560x1440, not this row's.)
        assert_eq!(get(&s, "VICTORY_NATIVE_SIZE"), None);
        assert_eq!(get(&s, "VICTORY_MENU_S_OUT").as_deref(), Some(""));
    }

    #[test]
    fn a_plain_start_is_the_launchers() {
        let dir = Path::new(r"C:\nvidia");
        let (s, series_s) = settings(&options(), &[], Some(dir));
        assert!(!series_s);
        for (k, v) in SETTINGS {
            assert_eq!(s.get(*k).map(String::as_str), Some(*v), "{k}");
        }
        let get = |k: &str| s.get(k).map(String::as_str);
        assert_eq!(get("VICTORY_NATIVE_1440P"), Some("1"));
        assert_eq!((get("VICTORY_DLSS"), get("VICTORY_DLSS_MODE")), (Some("1"), Some("quality")));
        assert_eq!(get("VICTORY_STREAMLINE_DIR"), Some(r"C:\nvidia"));
        // frame generation off and not made ready: no swap chain of Streamline's, no memory held back
        assert!(!s.contains_key("VICTORY_FRAMEGEN") && !s.contains_key("VICTORY_FRAMEGEN_X"));
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN") && !s.contains_key("VICTORY_TEXTURE_ROOM_PERCENT"));
        // ready, off, with a little memory held back for it, when asked
        let mut o = options();
        o.framegen_ready = true;
        let (s, _) = settings(&o, &[], Some(dir));
        let get = |k: &str| s.get(k).map(String::as_str);
        assert_eq!((get("VICTORY_FRAMEGEN"), get("VICTORY_FRAMEGEN_X")), (Some("1"), Some("0")));
        assert_eq!(get("VICTORY_TEXTURE_ROOM_PERCENT"), Some("86"));
        assert_eq!(get("VICTORY_FRAMEGEN_ROOM_RESERVE"), Some("1"));
        assert_eq!(get("VICTORY_FRAME_INTERVAL_US"), Some("1000"));
        assert_eq!((get("VICTORY_MENU_DLSS"), get("VICTORY_MENU_FRAMEGEN")), (Some("quality"), Some("0")));
        assert_eq!((get("VICTORY_MENU_CONSOLE"), get("VICTORY_MENU_FPS")), (Some("series-x"), Some("1000")));
        // Low-memory mode is the layer's default unless one of the two options says.
        assert!(!s.contains_key("VICTORY_LOW_MEMORY") && !s.contains_key("VICTORY_TRIM_SET_MB"));
        o.low_memory = true;
        assert!(restart_args(&o).contains("--low-memory"));
        assert_eq!(settings(&o, &[], Some(dir)).0.get("VICTORY_LOW_MEMORY").map(String::as_str), Some("1"));
        (o.low_memory, o.keep_memory) = (false, true);
        assert!(restart_args(&o).contains("--keep-memory"));
        assert_eq!(settings(&o, &[], Some(dir)).0.get("VICTORY_LOW_MEMORY").map(String::as_str), Some("0"));
        o.more.push("VICTORY_LOW_MEMORY=1".to_owned());
        assert_eq!(settings(&o, &[], Some(dir)).0.get("VICTORY_LOW_MEMORY").map(String::as_str), Some("1"));
    }

    #[test]
    fn without_nvidias_files_there_is_no_dlss() {
        let (s, _) = settings(&options(), &[], None);
        let get = |k: &str| s.get(k).map(String::as_str);
        assert!(!s.contains_key("VICTORY_DLSS") && !s.contains_key("VICTORY_FRAMEGEN"));
        assert_eq!(get("VICTORY_MENU_DLSS"), Some("off"));
        // nor FSR 3 frame generation, off and not made ready
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN") && !s.contains_key("VICTORY_FRAMEGEN_X"));
        assert!(!s.contains_key("VICTORY_TEXTURE_ROOM_PERCENT"));
        assert_eq!(get("VICTORY_MENU_FG_TYPE"), Some("auto"));
        // nor when asked: made ready without DLSS, the title's own FidelityFX check stopped the
        // game (#331, #459)
        let mut o = options();
        o.framegen_ready = true;
        let (s, _) = settings(&o, &[], None);
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN") && !s.contains_key("VICTORY_FRAMEGEN_X"));
    }

    #[test]
    fn saved_dlss_is_shown_even_when_the_download_failed() {
        let mut o = options();
        o.dlss = "off".into();
        let menu = parse_menu("VICTORY_MENU_DLSS=quality\r\nVICTORY_MENU_DLSS=balanced\r\n");
        let (missing, _) = settings(&o, &menu, None);
        assert_eq!(missing["VICTORY_MENU_DLSS"], "balanced");
        assert!(!missing.contains_key("VICTORY_DLSS"));
        assert!(!missing.contains_key("VICTORY_DLSS_MODE"));
        let (installed, _) = settings(&o, &menu, Some(Path::new("sdk")));
        assert_eq!(installed["VICTORY_DLSS_MODE"], "balanced");
        assert_eq!(installed["VICTORY_DLSS"], "1");
    }

    #[test]
    fn pc_upscaler_can_be_installed_without_framegeneration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FSR_UPSCALER), []).unwrap();
        assert!(has_fidelityfx(dir.path(), true, false));
        assert!(!has_fidelityfx(dir.path(), true, true));
        for file in FSR_FILES {
            std::fs::write(dir.path().join(file), []).unwrap();
        }
        assert!(has_fidelityfx(dir.path(), true, true));
    }

    #[test]
    fn rdna35_auto_uses_the_pc_upscaler_with_fsr3_framegeneration() {
        let caps = victory_hle::streamline::GpuCaps::from_adapter(Some(0x1002), "AMD Radeon 890M");
        let mut o = options();
        o.fsr = "auto".to_owned();
        o.framegen = Some(2);
        let (s, _) = settings_for_gpu(&o, &[], None, Some(&caps));
        assert_eq!(s["VICTORY_PC_FSR"], "1");
        assert_eq!(s["VICTORY_DLSS_MODE"], "quality");
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "1");
    }

    #[test]
    fn experimental_fsr4_uses_pc_upscaling_without_streamline() {
        for menu in ["", "VICTORY_MENU_FG_TYPE=fsr4\r\n"] {
            for framegen in [Some(2), None] {
                let mut options = options();
                options.fg_type = if menu.is_empty() { "fsr4" } else { "auto" }.to_owned();
                options.framegen = framegen;
                options.framegen_ready = framegen.is_none();
                let (settings, _) = settings(&options, &parse_menu(menu), None);
                assert_eq!(settings["VICTORY_PC_FSR"], "1");
                assert_eq!(settings["VICTORY_FSR_FRAMEGEN"], "4");
                assert_eq!(settings["VICTORY_DLSS_MODE"], "quality");
                let times = if framegen.is_some() { "2" } else { "0" };
                assert_eq!(settings["VICTORY_FRAMEGEN_X"], times);
                assert_eq!(settings["VICTORY_MENU_FRAMEGEN"], times);
                assert!(!settings.contains_key("VICTORY_DLSS"));
                assert!(!settings.contains_key("VICTORY_FRAMEGEN"));
                assert!(!settings.contains_key(NO_DLSS_NOTE), "{:?}", settings.get(NO_DLSS_NOTE));
            }
        }
    }

    #[test]
    fn fsr4_keeps_the_series_s_picture_warning() {
        let mut o = options();
        o.series_s = true;
        o.framegen = Some(2);
        let menu = parse_menu("VICTORY_MENU_FG_TYPE=fsr4\r\nVICTORY_MENU_S_RES=540\r\n");
        let (s, series_s) = settings(&o, &menu, None);
        assert!(series_s);
        assert_eq!(s["VICTORY_FSR_FRAMEGEN"], "4");
        assert_eq!(s["VICTORY_MENU_S_RES"], "720");
        let note = &s[NO_DLSS_NOTE];
        assert!(note.contains("SERIES S PICTURE"), "{note}");
        assert!(!note.contains("FRAME GEN OFF"), "{note}");
    }

    #[test]
    fn what_dlss_off_turns_off_is_said() {
        let note = |o: &Play, menu: &str, dir: Option<&Path>| settings(o, &parse_menu(menu), dir).0.remove(NO_DLSS_NOTE);
        let mut o = options();
        assert_eq!(note(&o, "", None), None);
        (o.series_s, o.framegen, o.dlss) = (true, Some(2), "performance".to_owned());
        let said = note(&o, "", None).unwrap();
        assert!(said.contains("FRAME GEN OFF") && said.contains("SERIES S PICTURE"), "{said}");
        assert_eq!(note(&o, "", Some(Path::new("x"))), None);
        // DLSS off chosen, at the game's own 720: only frame generation is lost
        let said = note(&o, "VICTORY_MENU_DLSS=off\r\nVICTORY_MENU_S_RES=720\r\n", Some(Path::new("x"))).unwrap();
        assert!(said.contains("FRAME GEN OFF") && !said.contains("SERIES S PICTURE"), "{said}");
        // Choosing FSR 3 still needs DLSS upscaling, unlike PC FSR 4.
        let said = note(&o, "VICTORY_MENU_FG_TYPE=fsr\r\nVICTORY_MENU_S_RES=720\r\n", None).unwrap();
        assert!(said.contains("FRAME GEN OFF"), "{said}");
    }

    #[test]
    fn fsr_chosen_leaves_dlss_frame_generation_unasked() {
        let mut o = options();
        o.framegen = Some(3);
        let menu = parse_menu("VICTORY_MENU_FG_TYPE=fsr\r\n");
        let (s, _) = settings(&o, &menu, Some(Path::new("x")));
        let get = |k: &str| s.get(k).map(String::as_str);
        assert_eq!((get("VICTORY_DLSS"), get("VICTORY_FRAMEGEN")), (Some("1"), None));
        assert_eq!((get("VICTORY_FSR_FRAMEGEN"), get("VICTORY_FRAMEGEN_X")), (Some("1"), Some("3")));
        assert_eq!((get("VICTORY_MENU_FG_TYPE"), get("VICTORY_MENU_FRAMEGEN")), (Some("fsr"), Some("3")));
        // dlss: no FSR 3
        o.fg_type = "dlss".to_owned();
        let (s, _) = settings(&o, &[], Some(Path::new("x")));
        assert_eq!((s.get("VICTORY_FRAMEGEN").map(String::as_str), s.get("VICTORY_FSR_FRAMEGEN")), (Some("1"), None));
    }

    #[test]
    fn dlaa_does_not_enable_fsr_frame_generation() {
        // DLAA runs at native resolution (scale 1.0), not upscaling; FSR 3 frame generation
        // crashes without DLSS upscaling (0x80000003 at +0x2219650, #663).
        let mut o = options();
        o.dlss = "dlaa".to_owned();
        o.framegen = Some(3);
        let (s, _) = settings(&o, &[], Some(Path::new("x")));
        let get = |k: &str| s.get(k).map(String::as_str);
        assert_eq!(get("VICTORY_DLSS"), Some("1"));
        assert_eq!(get("VICTORY_DLSS_MODE"), Some("dlaa"));
        // FSR 3 must not be set: DLAA is not upscaling
        assert!(!s.contains_key("VICTORY_FSR_FRAMEGEN"));
        // DLSS frame generation itself is fine with DLAA
        assert_eq!(get("VICTORY_FRAMEGEN"), Some("1"));
    }

    #[test]
    fn what_the_menu_saved_goes_over_the_options() {
        let menu = parse_menu(
            "# Saved by the F1 menu\r\nVICTORY_MENU_FRAMEGEN=6\r\nVICTORY_MENU_CONSOLE=series-s\r\n\
             VICTORY_MENU_DLSS=performance\r\nVICTORY_MENU_FPS=60\r\nVICTORY_BVH_BUILDER=\r\n\
             VICTORY_AMBIENT=0.5\r\nVICTORY_EARLY_DEPTH=\r\nnot a setting=1\r\n",
        );
        let (s, series_s) = settings(&options(), &menu, Some(Path::new("x")));
        let get = |k: &str| s.get(k).map(String::as_str);
        assert!(series_s);
        // the Series S profile has no picture size of its own
        assert_eq!(get("VICTORY_NATIVE_1440P"), None);
        assert_eq!((get("VICTORY_DLSS_MODE"), get("VICTORY_FRAMEGEN_X")), (Some("performance"), Some("6")));
        assert_eq!(get("VICTORY_TEXTURE_ROOM_PERCENT"), Some("80"));
        assert_eq!(get("VICTORY_TEX_PARK_LESS_SETTLE"), Some("1"));
        assert_eq!(get("VICTORY_POOL_TRIM"), Some("1"));
        assert_eq!(get("VICTORY_PAGE_PACK"), Some("1"));
        assert_eq!(get("VICTORY_PARK_COMPACT_WASTE"), Some("1"));
        assert_eq!(get("VICTORY_TEXTURE_SUPERSEDED"), None);
        assert_eq!(get("VICTORY_FRAME_INTERVAL_US"), Some("16667"));
        // a switch with a value is set, an empty one unset; the menu's own choices are not switches
        assert_eq!((get("VICTORY_AMBIENT"), get("VICTORY_EARLY_DEPTH")), (Some("0.5"), None));
        assert_eq!(get("VICTORY_BVH_BUILDER"), None);
        assert_eq!(get("VICTORY_MENU_FRAMEGEN"), Some("6"));
    }

    #[test]
    fn a_saved_settle_off_beats_the_frame_generation_default() {
        let menu = parse_menu(
            "VICTORY_MENU_FRAMEGEN=2\nVICTORY_MENU_DLSS=quality\nVICTORY_TEX_PARK_LESS_SETTLE=0\n",
        );
        let (s, _) = settings(&options(), &menu, Some(Path::new("x")));
        assert_eq!(s.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
        assert_eq!(s.get("VICTORY_TEX_PARK_LESS_SETTLE").map(String::as_str), Some("0"));
    }

    #[test]
    fn the_series_s_picture_sets_the_scene() {
        let get = |s: &BTreeMap<String, String>, k: &str| s.get(k).cloned();
        let s_menu = |more: &str| parse_menu(&format!("VICTORY_MENU_CONSOLE=series-s\r\n{more}"));
        // not saved yet: the DLSS mode's size, and the mode as it was
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=balanced\r\n"), Some(Path::new("x")));
        assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("626"));
        assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("balanced"));
        // 540 with DLSS: its performance mode, whatever the DLSS line held
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=quality\r\nVICTORY_MENU_S_RES=540\r\n"), Some(Path::new("x")));
        assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("performance"));
        assert_eq!(get(&s, "VICTORY_MENU_DLSS").as_deref(), Some("performance"));
        assert_eq!(get(&s, "VICTORY_FSR_PATH"), None);
        // 360 with DLSS: ultra performance
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=quality
VICTORY_MENU_S_RES=360
"), Some(Path::new("x")));
        assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("ultraperformance"));
        assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("360"));
        // no DLAA on Series S (its game stops at that scene size): 720 at quality, from the
        // DLSS line, a 1080 saved before, or --dlss dlaa
        for more in ["VICTORY_MENU_DLSS=dlaa\r\n", "VICTORY_MENU_DLSS=dlaa\r\nVICTORY_MENU_S_RES=1080\r\n"] {
            let (s, _) = settings(&options(), &s_menu(more), Some(Path::new("x")));
            assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("quality"), "{more}");
            assert_eq!((get(&s, "VICTORY_MENU_S_RES").as_deref(), get(&s, "VICTORY_MENU_DLSS").as_deref()), (Some("720"), Some("quality")));
        }
        let mut o = options();
        (o.series_s, o.dlss) = (true, "dlaa".to_owned());
        let (s, series_s) = settings(&o, &[], Some(Path::new("x")));
        assert!(series_s);
        assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("quality"));
        // Series X keeps it
        let (s, _) = settings(&options(), &parse_menu("VICTORY_MENU_DLSS=dlaa\r\n"), Some(Path::new("x")));
        assert_eq!(get(&s, "VICTORY_DLSS_MODE").as_deref(), Some("dlaa"));
        // without DLSS (off, or no NVIDIA files): the game's 720, never the title's FidelityFX path
        for (more, dir) in [("VICTORY_MENU_DLSS=off\r\nVICTORY_MENU_S_RES=540\r\n", Some(Path::new("x"))), ("VICTORY_MENU_S_RES=540\r\n", None)] {
            let (s, _) = settings(&options(), &s_menu(more), dir);
            assert_eq!((get(&s, "VICTORY_DLSS"), get(&s, "VICTORY_FSR_PATH"), get(&s, "VICTORY_DLSS_MODE")), (None, None, None));
            assert_eq!(get(&s, "VICTORY_MENU_S_RES").as_deref(), Some("720"));
        }
        // 720 without DLSS: the game as it is
        let (s, _) = settings(&options(), &s_menu("VICTORY_MENU_DLSS=off\r\nVICTORY_MENU_S_RES=720\r\n"), None);
        assert_eq!((get(&s, "VICTORY_FSR_PATH"), get(&s, "VICTORY_DLSS_MODE")), (None, None));
        // Series X: the Series S size changes nothing
        let (s, series_s) = settings(&options(), &parse_menu("VICTORY_MENU_S_RES=540\r\n"), Some(Path::new("x")));
        assert!(!series_s);
        assert_eq!((get(&s, "VICTORY_DLSS_MODE").as_deref(), get(&s, "VICTORY_FSR_PATH")), (Some("quality"), None));
    }

    #[test]
    fn keyboard_and_mouse_options_set_their_switches_and_set_still_wins() {
        let mut o = options();
        let (plain, _) = settings(&o, &[], None);
        assert_eq!(plain.get("VICTORY_NATIVE_MOUSE"), None);
        assert_eq!(plain.get("VICTORY_PAD_KEYS"), None);
        o.native_mouse = true;
        o.keys = Some("pc,G=Y".to_owned());
        let (s, _) = settings(&o, &[], None);
        assert_eq!(s.get("VICTORY_NATIVE_MOUSE").map(String::as_str), Some("1"));
        assert_eq!(s.get("VICTORY_PAD_KEYS").map(String::as_str), Some("pc,G=Y"));
        let line = restart_args(&o);
        assert!(line.contains("--native-mouse") && line.contains("--keys"), "{line}");
        o.more = vec!["VICTORY_NATIVE_MOUSE=0".to_owned()];
        let (s, _) = settings(&o, &[], None);
        assert_eq!(s.get("VICTORY_NATIVE_MOUSE").map(String::as_str), Some("0"));
    }

    #[test]
    fn options_and_set_are_applied() {
        let mut o = options();
        (o.res, o.dlss, o.framegen, o.fps) = ("1080to1440".to_owned(), "off".to_owned(), Some(4), 30);
        o.more = vec!["VICTORY_AMBIENT=0".to_owned(), "VICTORY_NEW = 2".to_owned()];
        let (s, _) = settings(&o, &[], Some(Path::new("x")));
        let get = |k: &str| s.get(k).map(String::as_str);
        assert_eq!((get("VICTORY_RENDER_1080P"), get("VICTORY_NATIVE_1440P")), (Some("1"), None));
        // no DLSS, so no frame generation either
        assert_eq!((get("VICTORY_DLSS"), get("VICTORY_FRAMEGEN")), (None, None));
        assert_eq!(get("VICTORY_FRAME_INTERVAL_US"), Some("33333"));
        assert_eq!((get("VICTORY_AMBIENT"), get("VICTORY_NEW")), (Some("0"), Some("2")));
    }

    #[test]
    fn an_explicit_texture_room_limit_is_not_marked_as_a_frame_generation_reserve() {
        let mut o = options();
        o.more = vec!["VICTORY_TEXTURE_ROOM_PERCENT=92".to_owned()];
        let (s, _) = settings(&o, &[], Some(Path::new(r"C:\nvidia")));
        assert_eq!(s.get("VICTORY_TEXTURE_ROOM_PERCENT").map(String::as_str), Some("92"));
        assert!(!s.contains_key("VICTORY_FRAMEGEN_ROOM_RESERVE"));
    }

    /// AMD's files are offered only to cards without DLSS Frame Generation (or FSR 3 chosen).
    #[test]
    fn cards_with_dlss_frame_generation() {
        use victory_hle::streamline::dlss_framegen_card as fg;
        assert!(fg("NVIDIA GeForce RTX 5070") && fg("NVIDIA GeForce RTX 4070 SUPER") && fg("NVIDIA GeForce RTX 5090 Laptop GPU"));
        assert!(!fg("NVIDIA GeForce RTX 3080 Ti") && !fg("NVIDIA GeForce RTX 2060") && !fg("NVIDIA GeForce GTX 1080"));
        assert!(!fg("AMD Radeon RX 7900 XTX") && !fg("Intel(R) Arc(TM) A770 Graphics") && !fg(""));
        // Workstation cards: the name says the generation, not the number (#312).
        assert!(fg("NVIDIA RTX PRO 4000 Blackwell SFF Edition") && fg("NVIDIA RTX PRO 6000 Blackwell Workstation Edition"));
        assert!(fg("NVIDIA RTX 2000 Ada Generation") && fg("NVIDIA RTX 6000 Ada Generation") && fg("NVIDIA RTX 3500 Ada Generation Laptop GPU"));
        assert!(!fg("Quadro RTX 5000") && !fg("NVIDIA Quadro RTX 4000") && !fg("NVIDIA RTX A4500") && !fg("NVIDIA RTX A500 Laptop GPU"));
    }

    #[test]
    fn rtx_generations_from_names() {
        use victory_hle::streamline::rtx_generation as rg;
        assert_eq!(rg("NVIDIA GeForce RTX 3070"), Some((30, false)));
        assert_eq!(rg("NVIDIA GeForce RTX 5090 Laptop GPU"), Some((50, false)));
        assert_eq!(rg("NVIDIA RTX PRO 4000 Blackwell SFF Edition"), Some((50, true)));
        assert_eq!(rg("NVIDIA RTX 2000E Ada Generation"), Some((40, true)));
        assert_eq!(rg("NVIDIA RTX A2000 12GB"), Some((30, true)));
        assert_eq!(rg("Quadro RTX 8000"), Some((20, true)));
        assert_eq!((rg("NVIDIA GeForce GTX 1080"), rg("AMD Radeon RX 7900 XTX"), rg("")), (None, None, None));
    }

    /// With Microsoft's runtime in place and still below 6.6, Windows 10 is told its floor for
    /// that runtime, not only the driver.
    #[test]
    fn the_runtime_in_place_advice_names_windows_10s_floor() {
        // Windows 10: its version is as likely as the driver (#1035).
        let ten = runtime_in_place_advice(Some(17763));
        assert!(ten.contains("build 17763") && ten.contains("1909") && ten.contains("18363.1350"), "{ten}");
        assert!(ten.contains("update Windows") && ten.contains("graphics driver"), "{ten}");
        // Windows 11, or the build unknown: the driver, as before.
        for build in [Some(22631), None] {
            let other = runtime_in_place_advice(build);
            assert!(other.contains("so it is the graphics driver") && !other.contains("1909"), "{other}");
        }
    }

    /// MFG Unlocker is offered only to RTX 20 and 30 cards.
    #[test]
    fn cards_offered_mfg_unlocker() {
        assert!(older_rtx("NVIDIA GeForce RTX 3080 Ti") && older_rtx("NVIDIA GeForce RTX 2060 SUPER") && older_rtx("NVIDIA GeForce RTX 3050 Laptop GPU"));
        assert!(!older_rtx("NVIDIA GeForce RTX 5070") && !older_rtx("NVIDIA GeForce RTX 4090") && !older_rtx("NVIDIA GeForce GTX 1080"));
        assert!(!older_rtx("NVIDIA RTX A2000") && !older_rtx("AMD Radeon RX 7900 XTX") && !older_rtx(""));
        assert!(!older_rtx("NVIDIA RTX 2000 Ada Generation") && !older_rtx("NVIDIA RTX 3500 Ada Generation Laptop GPU"));
        assert!(!older_rtx("NVIDIA RTX PRO 2000 Blackwell") && !older_rtx("Quadro RTX 5000"));
        // A mark in the name (#1028).
        assert!(older_rtx("NVIDIA GeForce RTX\u{2122} 3080") && !older_rtx("NVIDIA GeForce RTX\u{2122} 5080"));
        // Ada workstation cards numbered 2000 and 3000 have DLSS Frame Generation of their own.
        assert!(!older_rtx("NVIDIA RTX 2000 Ada Generation") && !older_rtx("NVIDIA RTX 3000 Ada Generation Laptop GPU"));
    }

    /// `victory shader-model`'s answer is read as the model and the card asked, so that a
    /// refusal names the card it measured (#1035); an answer without a card line still reads.
    #[test]
    fn the_shader_model_answer_names_its_card() {
        let answer = "card NVIDIA GeForce RTX 5070 Ti\r\nruntime C:\\WINDOWS\\SYSTEM32\\D3D12Core.dll\r\n6.8\r\n";
        assert_eq!(read_shader_model(answer), Some(((6, 8), Some("NVIDIA GeForce RTX 5070 Ti".to_owned()))));
        let older = "runtime C:\\Games\\D3D12\\D3D12Core.dll\r\n6.5\r\n";
        assert_eq!(read_shader_model(older), Some(((6, 5), None)));
        // no model: no answer, whatever else was printed
        let none = "card Intel(R) UHD Graphics 630\r\nruntime C:\\WINDOWS\\SYSTEM32\\D3D12Core.dll\r\nnone\r\n";
        assert_eq!(read_shader_model(none), None);
        assert_eq!(read_shader_model(""), None);
    }

    /// MFG Unlocker on is loaded only in a start with DLSS frame generation on or ready, the one
    /// thing it unlocks: not with it off, as in #955's run, nor with FSR 3 picked.
    #[test]
    fn mfg_unlocker_is_loaded_only_with_dlss_frame_generation() {
        let dir = Path::new(r"C:\nvidia");
        let on = parse_menu("VICTORY_MFG_UNLOCKER=1\r\n");
        let requested = |settings: &BTreeMap<String, String>| {
            mfg_requested(|key| settings.get(key).is_some_and(|value| value.trim() == "1"))
        };
        let loaded = |o: &Play, menu: &[(String, String)]| requested(&settings(o, menu, Some(dir)).0);
        let mut o = options();
        // frame generation off and not made ready, the default
        assert!(!loaded(&o, &on));
        o.framegen = Some(2);
        assert!(loaded(&o, &on));
        assert!(!loaded(&o, &parse_menu("VICTORY_MFG_UNLOCKER=1\r\nVICTORY_MENU_FG_TYPE=fsr\r\n")));
        // the option off: never asked, or turned off in the menu
        assert!(!loaded(&o, &[]));
        assert!(!loaded(&o, &parse_menu("VICTORY_MFG_UNLOCKER=1\r\nVICTORY_MFG_UNLOCKER=\r\n")));
        // ready but off: the F1 menu switches it on while playing, so the mod is there for it
        o.framegen = None;
        o.framegen_ready = true;
        assert!(loaded(&o, &on));
        // without NVIDIA's files there is no DLSS, nor its frame generation
        assert!(!requested(&settings(&o, &on, None).0));
    }

    /// Settings read again after `prepare` clears the others survive it.
    #[test]
    fn paths_and_the_named_card_are_kept() {
        for k in [
            "VICTORY_HOME",
            "VICTORY_ADAPTER",
            "VICTORY_CACHE_DIR",
            "VICTORY_DATA_DIR",
            "VICTORY_WHEEL_SCROLL_INVERT",
            "VICTORY_MAP_DRAG_SENS",
            "VICTORY_MAP_DRAG_INVERT",
            "VICTORY_MENU_MOUSE",
            "VICTORY_VEHICLE_AUTO_CENTER",
        ] {
            assert!(KEPT.contains(&k), "{k}");
        }
    }

    #[test]
    fn controller_menu_mode_survives_startup_cleanup() {
        assert!(KEPT.contains(&"VICTORY_MENU_PAD"));
        assert!(!KEPT.contains(&"VICTORY_MENU_ARGS"));
    }

    #[test]
    fn stamps_are_dates() {
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(stamp(1_795_753_200), "20261127-042000");
        assert_eq!(stamp(951_782_400), "20000229-000000");
    }

    /// The page files' most, as Windows keeps them; a size Windows manages is none.
    #[test]
    fn page_files_as_windows_keeps_them() {
        let files = |f: &[&str]| f.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(page_files_most_mb(&[]), Some(0), "no page file");
        assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 16384 32768"])), Some(32768));
        assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 1024 2048", r"D:\page files\pagefile.sys 4096 8192"])), Some(10240));
        // Managed by Windows: on every drive, for a drive, or "System managed size".
        assert_eq!(page_files_most_mb(&files(&[r"?:\pagefile.sys"])), None);
        assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys"])), None);
        assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 0 0"])), None);
        assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys 1024 2048", r"D:\pagefile.sys 0 0"])), None);
        // Not read: no warning.
        assert_eq!(page_files_most_mb(&files(&[r"C:\pagefile.sys some 2048"])), None);
    }

    /// The warning before a start: RAM and page file under 52 GB, a size Windows manages never.
    #[test]
    fn memory_warned_under_52_gb() {
        const GB: u64 = 1 << 30;
        let files = |f: &[&str]| f.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let warning = memory_warning(32 * GB, &files(&[r"C:\pagefile.sys 4096 8192"])).expect("40 GB in all");
        assert!(warning.contains("at most 40 GB") && warning.contains("32 GB of RAM and a page file of at most 8 GB"), "{warning}");
        assert!(warning.contains("at least 20480 MB"), "{warning}");
        assert!(memory_warning(16 * GB, &[]).expect("16 GB in all").contains("no page file"));
        assert_eq!(memory_warning(32 * GB, &files(&[r"C:\pagefile.sys 16384 20480"])), None, "52 GB");
        assert_eq!(memory_warning(64 * GB, &[]), None);
        assert_eq!(memory_warning(16 * GB, &files(&[r"?:\pagefile.sys"])), None);
        let sx = low_ram_series_x_warning(false, 16 * GB, Some(7_949)).expect("16 GB + 8 GB on Series X");
        assert!(sx.contains("16 GB of RAM") && sx.contains("8 GB GPU") && sx.contains("SERIES S"), "{sx}");
        assert!(low_ram_series_x_warning(false, 16 * GB, Some(16_000)).is_some());
        assert_eq!(low_ram_series_x_warning(true, 16 * GB, Some(7_949)), None);
        assert_eq!(low_ram_series_x_warning(false, 32 * GB, Some(7_949)), None);
    }

    /// A page file Windows sizes: the warning reads what programs can have now, and asks
    /// for a fixed size of what is missing to 52 GB.
    #[test]
    fn a_page_file_windows_sizes_is_warned_of_by_what_it_allows_now() {
        let files = |f: &[&str]| f.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let managed = files(&[r"C:\pagefile.sys 0 0"]);
        let warning = managed_page_file_warning(14 * (1u64 << 30), &managed, Some(22 * (1u64 << 30))).expect("22 GB now");
        assert!(warning.contains("22 GB of memory at the moment") && warning.contains("14 GB of RAM and a page file of 8 GB"), "{warning}");
        assert!(warning.contains("initial and maximum 38912 MB"), "{warning}");
        assert!(managed_page_file_warning(14 * (1u64 << 30), &files(&[r"?:\pagefile.sys"]), Some(22 * (1u64 << 30))).is_some());
        assert_eq!(managed_page_file_warning(14 * (1u64 << 30), &managed, Some(60 * (1u64 << 30))), None, "enough now");
        assert_eq!(managed_page_file_warning(14 * (1u64 << 30), &managed, None), None, "not read");
        // A size of the player's own: `memory_warning` speaks of it.
        assert_eq!(managed_page_file_warning(14 * (1u64 << 30), &files(&[r"C:\pagefile.sys 4096 8192"]), Some(22 * (1u64 << 30))), None);
    }

    #[test]
    fn translator_warmup_migrates_legacy_marks_only_when_pipeline_library_exists() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cache = home.join("cache");
        let pipelines = cache.join("pipelines");
        std::fs::create_dir_all(&pipelines).unwrap();
        let mut s = BTreeMap::new();
        s.insert("VICTORY_CACHE_DIR".to_owned(), cache.to_string_lossy().into_owned());

        // Missing or tiny library never counts as warm.
        assert!(!has_warm_pipeline_library(home, &s));
        std::fs::write(pipelines.join("host-pipelines.bin"), vec![0u8; 1024]).unwrap();
        assert!(!has_warm_pipeline_library(home, &s));
        std::fs::write(pipelines.join("host-pipelines.bin"), vec![0u8; 64 << 10]).unwrap();
        assert!(has_warm_pipeline_library(home, &s));
        std::fs::remove_file(pipelines.join("host-pipelines.bin")).unwrap();
        assert!(!has_warm_pipeline_library(home, &s));
        let adapter_lib = pipelines.join("adapters/gpu0/host-pipelines.bin");
        std::fs::create_dir_all(adapter_lib.parent().unwrap()).unwrap();
        std::fs::write(&adapter_lib, vec![0u8; 64 << 10]).unwrap();
        assert!(has_warm_pipeline_library(home, &s));

        // Legacy 16-hex exe marks migrate once, but once any `translator-*` mark exists
        // a newer translator hash will not falsely inherit it.
        let warmed = home.join("warmed");
        std::fs::create_dir_all(&warmed).unwrap();
        assert!(!has_legacy_warmed_mark(&warmed));
        std::fs::write(warmed.join("9d7fe2794611f935"), b"legacy").unwrap();
        assert!(has_legacy_warmed_mark(&warmed));
        std::fs::write(warmed.join("translator-0123456789abcdef"), b"translator").unwrap();
        assert!(!has_legacy_warmed_mark(&warmed));
    }

    #[test]
    fn log_file_uses_victory_ma_prefix_and_rotates_legacy_nvidia_logs() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path();
        for i in 0..6 {
            std::fs::write(logs.join(format!("victory-nvidia-play-2026010{i}-000000-1.log")), b"old").unwrap();
            std::fs::write(logs.join(format!("victory-ma-play-2026020{i}-000000-1.log")), b"new").unwrap();
        }
        let chosen = log_file(logs).unwrap();
        let name = chosen.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("victory-ma-play-") && name.ends_with(".log"), "{name}");
        let kept = std::fs::read_dir(logs).unwrap().count();
        assert_eq!(kept, 9);
    }
}
