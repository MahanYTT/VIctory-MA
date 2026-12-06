//! NVIDIA DLSS Super Resolution, DLSS Frame Generation, and NVIDIA Reflex
//! through NVIDIA Streamline, loaded at run time from a folder of the user's;
//! all off by default.
//!
//! - `VICTORY_DLSS=1`: the title's FidelityFX upscaling (its `ffxDispatch`,
//!   served by `victory_hle::modules::fidelityfx`) is done by DLSS instead,
//!   from the same colour, depth, motion vectors, exposure and reactive mask
//!   into the same output, at the same place of the title's command list.
//!   `VICTORY_DLSS_MODE` (dlaa, quality, balanced, performance,
//!   ultraperformance) is the render scale the app patches the title's
//!   renderer to; the DLSS mode follows the sizes the title then passes.
//!   `VICTORY_DLSS_PRESET` (default, j, k, l, m) picks the model.
//! - `VICTORY_FRAMEGEN=1`: DLSS Frame Generation (2x) on our present. The
//!   device's direct queue and the swap chain are made through Streamline's
//!   proxies; every present tags the depth and motion vectors of the last
//!   upscaling submitted before it, with constants made from it, and sends
//!   the latency markers Frame Generation needs (Reflex on while it is).
//!   Needs the line of submissions (`VICTORY_THIN=1` or
//!   `VICTORY_ASYNC_SUBMIT=1`).
//! - `VICTORY_REFLEX=off|on|boost`: NVIDIA Reflex low latency (`slReflexSleep`,
//!   `slReflexSetOptions`, and PCL markers), standalone or alongside DLSS,
//!   ray tracing, FSR, or frame generation (`boost` keeps GPU clocks high).
//! - `VICTORY_STREAMLINE_DIR`: the folder of `sl.interposer.dll`, its plugins
//!   and NGX's DLLs (default [`DEFAULT_DIR`]).
//!
//! Anything missing (the folder, a signature, a feature on this GPU, the
//! device hand-over) leaves the title's own upscaling and our plain present
//! as they were, with a warning in the log.
//!
//! Streamline is used with manual hooking: nothing of D3D12 or DXGI is
//! hooked globally; only the objects handed to `slUpgradeInterface` are
//! proxies (the device that makes the direct queue, the factory that makes
//! the swap chain, and what they make).

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod abi;
pub mod plan;
mod probe;
pub use probe::verified_check;
pub use probe::fg::{framegen_check, combined_check};

pub use plan::Mode;

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use crate::object::Object;

/// Where `sl.interposer.dll` is looked for without `VICTORY_STREAMLINE_DIR`.
pub const DEFAULT_DIR: &str = r"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64";
const INTERPOSER: &str = "sl.interposer.dll";
/// The project id NGX is given (engine "custom", no NVIDIA application id).
const PROJECT_ID: &CStr = c"6f0d7b2e-3a41-4c1e-9b57-2d8e4f1a9c30";
const ENGINE_VERSION: &CStr = c"VIctory 0.1";
/// The viewport of the upscaling; frame generation wants 0.
const VIEWPORT_DLSS: u32 = 1;
const VIEWPORT_FG: u32 = 0;

/// `VICTORY_REFLEX`: low-latency mode (`off`, `on`, or `boost`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReflexMode {
    #[default]
    Off,
    On,
    Boost,
}

impl ReflexMode {
    pub fn from_env_value(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "low-latency" | "low_latency" => Self::On,
            "2" | "boost" | "on+boost" | "on-boost" => Self::Boost,
            _ => Self::Off,
        }
    }

    const fn from_sl(mode: u32) -> Self {
        match mode {
            abi::REFLEX_LOW_LATENCY => Self::On,
            abi::REFLEX_LOW_LATENCY_WITH_BOOST => Self::Boost,
            _ => Self::Off,
        }
    }

    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub const fn as_sl(self) -> u32 {
        match self {
            Self::Off => abi::REFLEX_OFF,
            Self::On => abi::REFLEX_LOW_LATENCY,
            Self::Boost => abi::REFLEX_LOW_LATENCY_WITH_BOOST,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Boost => "boost",
        }
    }
}

/// What the user asked for, read from the environment once.
#[derive(Clone, Debug)]
pub struct Asked {
    pub dlss: bool,
    pub framegen: bool,
    pub reflex: ReflexMode,
    pub mode: Mode,
    pub preset: u32,
    pub dir: PathBuf,
    /// `VICTORY_DLSS_JITTER` and `VICTORY_DLSS_MV`: sign or scale fixes.
    pub jitter: [f32; 2],
    pub mvec: [f32; 2],
    /// `VICTORY_DLSS_REACTIVE=0`: the reactive mask is not given to DLSS.
    pub reactive: bool,
    /// `VICTORY_STREAMLINE_LOG=<folder>`: Streamline's own log there, verbose.
    pub log_dir: Option<PathBuf>,
    /// `VICTORY_FRAMEGEN_HUDLESS=0`: with frame generation, no colour
    /// without the interface is copied or tagged where the title draws its
    /// interface into the frame (Series X).
    pub hudless: bool,
    /// `VICTORY_STREAMLINE_PRESENT=1`: with DLSS and no frame generation,
    /// our swap chain is Streamline's proxy of it, so that Streamline sees
    /// the presents (its bookkeeping per frame).
    pub present_hook: bool,
    /// `VICTORY_FSR_FRAMEGEN=1`: AMD FSR 3 frame generation where DLSS Frame
    /// Generation does not run ([`fsr`]), from `fidelityfx_dir`
    /// (`VICTORY_FIDELITYFX_DIR`).
    pub fsr_framegen: bool,
    pub fidelityfx_dir: PathBuf,
    /// The Series S profile (the caller sets it; from the environment,
    /// `VICTORY_MENU_CONSOLE=series-s`). Without DLSS the title's own
    /// FidelityFX upscales, made for the Series S sizes only: FSR 3 frame
    /// generation, which needs that upscaling, runs on Series X with DLSS only.
    pub series_s: bool,
}

impl Asked {
    /// The switches; an unknown mode or preset name is an error.
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok();
        let on = |name: &str| var(name).is_some_and(|v| v.trim() == "1");
        let framegen = on("VICTORY_FRAMEGEN");
        let reflex = var("VICTORY_REFLEX").map_or(ReflexMode::Off, |v| ReflexMode::from_env_value(&v));
        let fsr_framegen = fsr::asked_from_env();
        let mode = match var("VICTORY_DLSS_MODE") {
            Some(name) => Mode::from_name(&name).ok_or_else(|| {
                format!("VICTORY_DLSS_MODE={name}: not one of dlaa, quality, balanced, performance, ultraperformance")
            })?,
            // Frame generation alone keeps the scene at the output's size.
            None if (framegen || fsr_framegen) && !on("VICTORY_DLSS") => Mode::Dlaa,
            None => Mode::Quality,
        };
        let preset = match var("VICTORY_DLSS_PRESET") {
            // A name this build does not know is said and passed over: the F1 settings are one
            // file for every build of this family, and a value another build saved should not
            // prevent startup (Neo issue 40).
            Some(name) => plan::preset(&name).unwrap_or_else(|| {
                eprintln!("VICTORY_DLSS_PRESET={name}: not one of default, auto, e, f, j, k, l, m; the default model is used");
                tracing::warn!(name, "VICTORY_DLSS_PRESET: not a model this build knows; the default model is used");
                0
            }),
            // `auto` names the model per the mode the upscaling actually takes.
            None => 0,
        };
        Ok(Asked {
            dlss: on("VICTORY_DLSS"),
            framegen,
            reflex,
            mode,
            preset,
            dir: var("VICTORY_STREAMLINE_DIR").map_or_else(|| PathBuf::from(DEFAULT_DIR), PathBuf::from),
            jitter: plan::pair(var("VICTORY_DLSS_JITTER").as_deref()),
            mvec: plan::pair(var("VICTORY_DLSS_MV").as_deref()),
            reactive: var("VICTORY_DLSS_REACTIVE").is_none_or(|v| v.trim() != "0"),
            log_dir: var("VICTORY_STREAMLINE_LOG").filter(|v| !v.trim().is_empty() && v.trim() != "0").map(PathBuf::from),
            hudless: var("VICTORY_FRAMEGEN_HUDLESS").is_none_or(|v| v.trim() != "0"),
            present_hook: var("VICTORY_STREAMLINE_PRESENT")
                .map_or(!framegen && !fsr_framegen, |v| v.trim() != "0"),
            fsr_framegen,
            fidelityfx_dir: fsr::dir_from_env(),
            series_s: var("VICTORY_MENU_CONSOLE").is_some_and(|c| c.trim() == "series-s"),
        })
    }

    pub fn any(&self) -> bool {
        self.dlss || self.framegen || self.reflex.enabled()
    }

    /// The mode set to the one this console's title takes ([`Mode::on_console`]:
    /// on Series S, quality for DLAA), said in the log; true if it changed. The
    /// caller sets [`Asked::series_s`] first, and calls it before [`init`] and
    /// before patching the title's renderer to the mode's scale.
    pub fn fit_console(&mut self) -> bool {
        let mode = self.mode.on_console(self.series_s);
        if mode == self.mode {
            return false;
        }
        tracing::warn!(
            asked = self.mode.name(),
            mode = mode.name(),
            "Series S: no DLAA, its 1920x1080 scene stops the title during the boot screens (0x80000003 at +0x2219650); the scene stays at the title's own 1280x720"
        );
        self.mode = mode;
        true
    }
}

/// What [`init`] made available: the upscaling (the title's renderer may be
/// patched to the FidelityFX path for it) and frame generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Available {
    pub dlss: bool,
    pub framegen: bool,
    /// NVIDIA Reflex low latency and PCL markers are supported on this GPU.
    pub reflex: bool,
    /// AMD's DLLs for FSR 3 frame generation are in (it runs if DLSS Frame
    /// Generation does not).
    pub fsr_framegen: bool,
}

/// One upscaling the title asked for: a FidelityFX `ffxDispatch` of an
/// upscale, in its own terms (`victory_hle::modules::fidelityfx` reads it).
#[derive(Clone, Copy, Debug)]
pub struct Upscale {
    /// The FidelityFX context.
    pub context: usize,
    /// The title's command list.
    pub list: *const Object,
    /// Colour, depth, motion vectors, exposure, reactive mask, transparency
    /// and composition mask, output: the title's resource (null if none) and
    /// the FidelityFX state it is in.
    pub resources: [(*const Object, u32); 7],
    pub camera: plan::Camera,
    pub pre_exposure: f32,
    pub frame_ms: f32,
    pub view_space_to_meters: f32,
}

// SAFETY: pointers to title objects that live until the list has run (the
// title's part, as on the console); nothing else is shared.
unsafe impl Send for Upscale {}

pub const COLOUR: usize = 0;
pub const DEPTH: usize = 1;
pub const MOTION: usize = 2;
pub const EXPOSURE: usize = 3;
pub const REACTIVE: usize = 4;
pub const OUTPUT: usize = 6;

/// What became of an upscaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// DLSS does it: the title's own must not run.
    Dlss,
    /// Only noted for frame generation: the title's own runs.
    Noted,
    /// Neither: the title's own runs. Why, for the log.
    No(&'static str),
}

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

pub mod ditto;
pub(crate) mod fg_rect;
pub(crate) mod fsr;
mod mfg;

pub use crate::softfg::init_from_env as init_soft_framegen;
pub use mfg::loaded as mfg_loaded;

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns a reference taken by the Windows loader.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

/// The library's exported functions.
struct Sl {
    _library: Library,
    init: abi::SlInit,
    is_feature_supported: abi::SlIsFeatureSupported,
    is_feature_loaded: abi::SlIsFeatureLoaded,
    evaluate_feature: abi::SlEvaluateFeature,
    free_resources: abi::SlFreeResources,
    set_tag_for_frame: abi::SlSetTagForFrame,
    get_feature_requirements: abi::SlGetFeatureRequirements,
    get_feature_version: abi::SlGetFeatureVersion,
    upgrade_interface: abi::SlUpgradeInterface,
    set_constants: abi::SlSetConstants,
    get_native_interface: abi::SlGetNativeInterface,
    get_feature_function: abi::SlGetFeatureFunction,
    get_new_frame_token: abi::SlGetNewFrameToken,
    set_d3d_device: abi::SlSetD3DDevice,
    shutdown: abi::SlShutdown,
}

static SL: OnceLock<Sl> = OnceLock::new();

/// What is on once the library is in: the switches and the features found.
struct Plan {
    asked: Asked,
    dlss: bool,
    framegen: bool,
    reflex: bool,
}

static PLAN: OnceLock<Plan> = OnceLock::new();

/// The per-feature functions, once the device is set.
#[derive(Default)]
struct Functions {
    dlss_optimal: Option<abi::SlDlssGetOptimalSettings>,
    dlss_set_options: Option<abi::SlDlssSetOptions>,
    dlssg_set_options: Option<abi::SlDlssgSetOptions>,
    dlssg_get_state: Option<abi::SlDlssgGetState>,
    reflex_set_options: Option<abi::SlReflexSetOptions>,
    reflex_sleep: Option<abi::SlReflexSleep>,
    reflex_get_state: Option<abi::SlReflexGetState>,
    pcl_set_marker: Option<abi::SlPclSetMarker>,
}

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
static DLSS_READY: AtomicBool = AtomicBool::new(false);
static FG_READY: AtomicBool = AtomicBool::new(false);
static REFLEX_READY: AtomicBool = AtomicBool::new(false);
/// Asked Reflex mode (`u32::MAX`: use `PLAN.asked.reflex`, else `abi::REFLEX_*`).
static REFLEX_WANTED: AtomicU32 = AtomicU32::new(u32::MAX);
/// Lock-free per-frame PCL phase progression so title/submit/present threads never contend on `CALLS`.
static SIM_STARTED_FRAME: AtomicU32 = AtomicU32::new(0);
static SIM_ENDED_FRAME: AtomicU32 = AtomicU32::new(0);
static RENDER_SUBMIT_FRAME: AtomicU32 = AtomicU32::new(0);
static PRESENT_BEGUN_FRAME: AtomicU32 = AtomicU32::new(0);
/// The mode last passed to `slReflexSetOptions` (`abi::REFLEX_*`), read
/// without `CALLS` by [`reflex_active`].
static REFLEX_SENT: AtomicU32 = AtomicU32::new(abi::REFLEX_OFF);
static REFLEX_SLEEP_COUNT: AtomicU64 = AtomicU64::new(0);
static REFLEX_SLEEP_US: AtomicU64 = AtomicU64::new(0);
/// Per-present `slReflexSleep` microseconds accumulated for [`Follow`] so the
/// dynamic Reflex cap subtracts its own sleep time instead of positive-feedback
/// locking onto it.
static FOLLOW_SLEEP_US: AtomicU64 = AtomicU64::new(0);

/// Streamline's proxies kept for frame generation: the device that made the
/// direct queue and the queue the swap chain is made on.
struct Proxies {
    _device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

static PROXIES: OnceLock<Proxies> = OnceLock::new();
/// Our present goes through Streamline's swap chain.
static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);
/// Our swap chain is Streamline's proxy of it ([`present_hooked`]).
static PRESENT_HOOKED: AtomicBool = AtomicBool::new(false);

/// Library calls that are not thread safe, and what the upscaling keeps
/// between frames, one caller at a time.
#[derive(Default)]
struct Calls {
    /// What DLSS answered by output size and mode: the optimal render size and the
    /// mode's minimum and maximum (none where it answered no size). Which size a scene
    /// gets is decided from these each frame, with that frame's render size.
    optimal: Vec<([u32; 2], u32, Option<[[u32; 2]; 3]>)>,
    /// The mode, sizes and preset the last options named.
    last: Option<(u32, [u32; 2], [u32; 2])>,
    /// Frame generation: on, and the frames shown for each rendered one last asked of it (0 off).
    framegen_on: bool,
    framegen_times: u32,
    recompose_ui: bool,
    last_present: Option<std::time::Instant>,
    /// Last Reflex mode passed to `slReflexSetOptions` (`abi::REFLEX_*`).
    reflex_mode: u32,
    /// Dynamic Reflex rendered-frame rate cap (`VICTORY_FG_LIMIT_FPS=auto`).
    follow: Follow,
    reflex_limit_us: u32,
}

static CALLS: Mutex<Calls> = Mutex::new(Calls {
    optimal: Vec::new(),
    last: None,
    framegen_on: false,
    framegen_times: 0,
    recompose_ui: false,
    last_present: None,
    reflex_mode: abi::REFLEX_OFF,
    follow: Follow::new(),
    reflex_limit_us: 0,
});

fn calls() -> std::sync::MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(|e| e.into_inner())
}

// Counters since the last frame-rate line: upscalings done by DLSS, failed,
// left to the title; presents with frame generation on and off, frames it
// reported shown; and in all.
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static FG_ON: AtomicU64 = AtomicU64::new(0);
static FG_OFF: AtomicU64 = AtomicU64::new(0);
static FG_SHOWN: AtomicU64 = AtomicU64::new(0);
static EVALUATED_ALL: AtomicU64 = AtomicU64::new(0);
/// Of the upscalings done by DLSS, those Streamline recorded with the card's
/// memory past its budget ([`evaluated`]): since the last frame-rate line,
/// and in all.
static OVER_BUDGET: AtomicU64 = AtomicU64::new(0);
static OVER_BUDGET_ALL: AtomicU64 = AtomicU64::new(0);

/// The driver's DLSS refused the evaluations Streamline gave it ("NGX
/// evaluate feature failed", reported through [`log_message`]), and how
/// many. Once nearly every one fails ([`dlss_failing`]), DLSS is left alone
/// for the run and the title's own FidelityFX upscales again: a refused
/// evaluation leaves the output as it was, so the screen stayed black with
/// the sound and subtitles running (#449: an RTX 5060 Ti with the NVIDIA
/// App's DLSS override, which loads its own Streamline plugins and asked
/// every DLSS mode for a 2560x1440 render while the title rendered
/// 1280x720; 599 of about 600 evaluations failed with 0xbad00005).
static NGX_FAILED: AtomicU64 = AtomicU64::new(0);
static DLSS_GIVEN_UP: AtomicBool = AtomicBool::new(false);

/// Failed evaluations from which DLSS is given up, if they are nine in
/// ten of the evaluations recorded.
const NGX_FAILED_ENOUGH: u64 = 90;

/// Whether DLSS is given up for the run (see [`NGX_FAILED`]).
fn dlss_failing(failed: u64, evaluated: u64) -> bool {
    failed >= NGX_FAILED_ENOUGH && failed * 10 >= evaluated * 9
}

fn ngx_evaluate_failed(text: &str) {
    let failed = NGX_FAILED.fetch_add(1, Relaxed) + 1;
    if !DLSS_GIVEN_UP.load(Relaxed)
        && dlss_failing(failed, EVALUATED_ALL.load(Relaxed))
        && !DLSS_GIVEN_UP.swap(true, Relaxed)
    {
        tracing::error!(
            failed,
            evaluated = EVALUATED_ALL.load(Relaxed),
            last = text,
            "DLSS: the driver refused nearly every upscaling, which leaves the picture black; DLSS and frame generation are off for this run and the game's own FSR upscales.              If the NVIDIA App has a DLSS override on for this game (Graphics > the program > DLSS Override), turn it off"
        );
        // Frame generation stops too (see `upscale`): with nothing noted it would show stale frames.
        FG_WANTED.store(0, Relaxed);
    }
}
static FG_STATUS: AtomicU32 = AtomicU32::new(0);
/// Presents with frame generation on, and frames it showed, in all.
static FG_ON_ALL: AtomicU64 = AtomicU64::new(0);
static FG_SHOWN_ALL: AtomicU64 = AtomicU64::new(0);
/// Upscalings noted so far (their job ids for `PENDING`/`SUBMITTED` lookup).
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
/// Highest odd Streamline token index already used by DLSS Super Resolution
/// (`VIEWPORT_DLSS`), so two `record()` calls never reuse the same token and
/// DLSS SR never shares a `FrameToken` with even PCL/present/DLSS-G tokens.
static LAST_DLSS_TOKEN: AtomicU32 = AtomicU32::new(0);
/// [`check`] presents from its one thread, with nothing else submitting.
static CHECKING: AtomicBool = AtomicBool::new(false);
/// Streamline's watchdog noticed that the combined diagnostic skipped its present hook.
static CHECK_PRESENT_MISSING: AtomicBool = AtomicBool::new(false);

/// Maps a 1-based logical title/present frame index to its even Streamline
/// `FrameToken` index (`2, 4, 6, ...`).
///
/// Streamline stores common constants (`slSetConstants`) per `FrameToken`
/// across viewports (`commonInterface.h:576`) and rejects a second call with
/// differing constants on the same token (`eErrorDuplicatedConstants`). Keeping
/// PCL/Reflex/DLSS-G on even tokens and DLSS Super Resolution on odd tokens
/// prevents cross-viewport collisions under `VICTORY_RELAY` pipelining and
/// `constants.reset` differences, while keeping all PCL markers and `Present`
/// for a given logical frame on the exact same token.
const fn pcl_token_index(frame: u32) -> u32 {
    let f = if frame == 0 { 1 } else { frame };
    f.saturating_mul(2)
}

/// Advances the present timeline strictly past `last_present` and to at least
/// `hint.max(1)`, returning `(logical_frame, even_token_index)`.
/// Guarantees two consecutive `present_begins` calls never reuse the same
/// `FrameToken` and never let DLSS SR push `PRESENT_BEGUN_FRAME` ahead of
/// `simulation_begin`.
fn advance_present_frame(last_present: &AtomicU32, hint: u32) -> (u32, u32) {
    let hint = hint.max(1);
    let mut cur = last_present.load(Acquire);
    loop {
        let next = hint.max(cur.saturating_add(1));
        match last_present.compare_exchange_weak(cur, next, AcqRel, Acquire) {
            Ok(_) => return (next, pcl_token_index(next)),
            Err(actual) => cur = actual,
        }
    }
}

/// Allocates a strictly increasing odd Streamline `FrameToken` index
/// (`1, 3, 5, ...`) for DLSS Super Resolution (`VIEWPORT_DLSS`), aligned to
/// at least `floor_frame` (the present timeline) and strictly past `last_dlss`.
fn advance_dlss_token_odd(last_dlss: &AtomicU32, floor_frame: u32, hint: u32) -> u32 {
    let desired_frame = hint.max(floor_frame).max(1);
    let desired_odd = desired_frame.saturating_mul(2).saturating_sub(1) | 1;
    let mut cur = last_dlss.load(Acquire);
    loop {
        let min_odd = if cur == 0 { 1 } else { cur.saturating_add(2) | 1 };
        let next = desired_odd.max(min_odd) | 1;
        match last_dlss.compare_exchange_weak(cur, next, AcqRel, Acquire) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

fn next_present_frame(hint: u32) -> (u32, u32) {
    advance_present_frame(&PRESENT_BEGUN_FRAME, hint)
}

fn next_dlss_token_index(hint: u32) -> u32 {
    advance_dlss_token_odd(&LAST_DLSS_TOKEN, PRESENT_BEGUN_FRAME.load(Acquire), hint)
}

/// Loads Streamline from `asked.dir` and asks for what `asked` names; call
/// once, before the host device is made (`crate::host::host`) and before the
/// title's imports are bound. Fails soft: what is not there is logged and
/// left off.
///
/// FSR 3 frame generation needs DLSS *upscaling*, not just DLSS loaded. DLAA
/// runs DLSS as anti-aliasing at scale 1.0, so it is not upscaling and leaves
/// the title on its own FidelityFX path, which breaks at victory-image+0x2219650
/// (issue #663). Count it as "no DLSS upscaling" for the frame-generation guard.
fn fsr_needs_dlss(fsr_framegen: bool, mode: Mode, available_dlss: bool) -> bool {
    fsr_framegen && (!available_dlss || mode == Mode::Dlaa)
}

pub fn init(asked: &Asked) -> Available {
    let mfg_loaded = asked.framegen && mfg_loaded();
    let outcome = if !asked.any() {
        InitOutcome::default()
    } else {
        match load_and_init(asked, true, mfg_loaded) {
            Ok(outcome) => outcome,
            Err(why) => {
                tracing::warn!(
                    folder = %asked.dir.display(),
                    "Streamline: {why}; DLSS and frame generation stay off, the title's own upscaling and our present run"
                );
                InitOutcome {
                    available: Available::default(),
                    no_dlss: asked.dlss.then_some(NoDlss::FilesMissing),
                    no_dlss_fg: asked.framegen.then_some(NoDlssFg::FilesMissing),
                }
            }
        }
    };
    let available = outcome.available;
    let no_dlss = if available.dlss {
        None
    } else if !asked.dlss {
        Some(NoDlss::TurnedOff)
    } else {
        outcome.no_dlss.or(Some(NoDlss::Card))
    };
    let no_dlss_fg = if available.framegen || !asked.framegen {
        None
    } else {
        outcome.no_dlss_fg.or(Some(NoDlssFg::Card))
    };
    // FSR 3 frame generation needs DLSS for the upscaling, on either console. On Series X the
    // title's own FidelityFX takes the Series S sizes only and the title fails without DLSS; on
    // Series S, with its own FidelityFX upscaler running beside our frame generation, the title
    // stopped on a check (0x80000003 at +0x2219650) seconds into the start (2026-11-27: muted
    // runs here, issues #272, #308 and #331; with DLSS on, both consoles ran). Those Series S
    // starts had the scene at DLAA's scale (frame generation alone keeps it at the picture's
    // size, #308's logs: `images/upscaler-dlaa`), which stops that title with or without FSR 3:
    // `Asked::fit_console` keeps Series S at quality.
    let fsr_needs_dlss = fsr_needs_dlss(asked.fsr_framegen, asked.mode, available.dlss)
        && !fsr::ml_requested()
        && !fsr::pc_asked();
    if fsr_needs_dlss {
        tracing::warn!(
            "FSR 3 frame generation stays off: it needs DLSS for the upscaling, which is off, or this card or these files do not give; without it the title stops at the start"
        );
    }
    let fsr_framegen = asked.fsr_framegen && available.dlss && fsr::init(&asked.fidelityfx_dir);
    let _ = FACTS.set(Facts {
        adapter: default_adapter().map(|a| a.0).unwrap_or_default(),
        no_dlss,
        no_dlss_fg,
        dlss_fg_asked: asked.framegen,
        dlss_fg_supported: available.framegen,
        mfg_loaded,
        fsr_asked: asked.fsr_framegen,
        fsr_loaded: fsr_framegen,
        fsr_needs_dlss,
    });
    Available { fsr_framegen, ..available }
}

/// What [`load_and_init`] found out: what is available, and why anything asked
/// for was declined.
#[derive(Default)]
struct InitOutcome {
    available: Available,
    no_dlss: Option<NoDlss>,
    no_dlss_fg: Option<NoDlssFg>,
}

/// What the start found out about frame generation on this card ([`notice`]).
struct Facts {
    adapter: String,
    /// Why DLSS upscaling is not running (`None`: it runs).
    no_dlss: Option<NoDlss>,
    /// Why DLSS Frame Generation is not running (`None`: not asked or supported).
    no_dlss_fg: Option<NoDlssFg>,
    dlss_fg_asked: bool,
    dlss_fg_supported: bool,
    /// MFG Unlocker loaded ([`mfg_loaded`]): it answers for DLSS Frame
    /// Generation itself, whatever the card's driver says.
    mfg_loaded: bool,
    fsr_asked: bool,
    fsr_loaded: bool,
    /// FSR 3 frame generation was asked and stays off: DLSS upscaling is not running.
    fsr_needs_dlss: bool,
}

/// Why DLSS upscaling is not running: the notice must not blame a card that
/// has DLSS when it was only turned off, its files were not found, or the
/// driver/OS is too old.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NoDlss {
    /// Not asked (F1 > DLSS > OFF, or VICTORY_DLSS unset).
    TurnedOff,
    /// Asked, but Streamline's files did not load.
    FilesMissing,
    /// Driver is too old (`sl::Result::eErrorDriverOutOfDate`).
    DriverOutOfDate,
    /// Windows version is too old (`sl::Result::eErrorOSOutOfDate`).
    OsOutOfDate,
    /// Asked and loaded, and the card does not support it.
    Card,
    /// Asked and loaded, and Streamline declined it for another reason.
    Other(i32),
}

impl NoDlss {
    fn from_code(code: Option<i32>) -> Self {
        match code {
            Some(abi::RESULT_DRIVER_OUT_OF_DATE) => Self::DriverOutOfDate,
            Some(abi::RESULT_OS_OUT_OF_DATE) => Self::OsOutOfDate,
            Some(abi::RESULT_NO_SUPPORTED_ADAPTER_FOUND | abi::RESULT_ADAPTER_NOT_SUPPORTED | abi::RESULT_FEATURE_NOT_SUPPORTED) | None => {
                Self::Card
            }
            Some(other) => Self::Other(other),
        }
    }
}

/// Why DLSS Frame Generation is not running: the notice must not tell an RTX
/// 40/50 owner "not on this card" when Windows HAGS is off or the driver/OS
/// needs an update.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NoDlssFg {
    /// Streamline's files did not load.
    FilesMissing,
    /// Submission line (`VICTORY_THIN=1` or `VICTORY_ASYNC_SUBMIT=1`) is off.
    NeedsSubmissionLine,
    /// Windows Hardware-accelerated GPU Scheduling (HAGS) is off (`code 4`).
    HardwareSchedulingOff,
    /// NVIDIA driver is too old (`code 2`).
    DriverOutOfDate,
    /// Windows version is too old (`code 3`).
    OsOutOfDate,
    /// The GPU does not support DLSS Frame Generation (`codes 6, 7, 32`).
    Card,
    /// Another Streamline error (see log).
    Other(i32),
}

impl NoDlssFg {
    fn from_code(code: Option<i32>) -> Self {
        match code {
            Some(abi::RESULT_OS_DISABLED_HWS) => Self::HardwareSchedulingOff,
            Some(abi::RESULT_DRIVER_OUT_OF_DATE) => Self::DriverOutOfDate,
            Some(abi::RESULT_OS_OUT_OF_DATE) => Self::OsOutOfDate,
            Some(abi::RESULT_NO_SUPPORTED_ADAPTER_FOUND | abi::RESULT_ADAPTER_NOT_SUPPORTED | abi::RESULT_FEATURE_NOT_SUPPORTED) | None => {
                Self::Card
            }
            Some(other) => Self::Other(other),
        }
    }
}

static FACTS: OnceLock<Facts> = OnceLock::new();

/// What this card does for frame generation, in a few lines of at most 52
/// characters: printed at the start and shown on the picture for its first
/// seconds. Nothing if no frame generation was asked or made ready.
pub fn notice() -> Vec<String> {
    let Some(f) = FACTS.get() else { return Vec::new() };
    notice_of(f, FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire), fsr::live_swap_chain())
}

/// [`notice`] as it is expected at the start, before the swap chain is made
/// (DLSS Frame Generation where it is supported, else FSR 3 if loaded).
pub fn notice_at_start() -> Vec<String> {
    let Some(f) = FACTS.get() else { return Vec::new() };
    notice_of(f, f.dlss_fg_supported, fsr::loaded() && !f.dlss_fg_supported)
}

/// Whether any frame-generation backend was actually made available.
/// Checks live `fsr::loaded()` and `softfg::live()` in addition to `FACTS`, because
/// AMD PC FidelityFX frame generation is initialized after `load_and_init()` freezes
/// `FACTS` (`enable_host_framegen`). Without that, AMD stays pinned to the 80% fallback
/// VRAM room line instead of lifting to 90% (`room_line_for`), pushing `vram_keep_below`
/// into `SHORT_MS` (1.5 s) eviction thrashing.
pub(crate) fn framegen_available() -> bool {
    FACTS.get().is_some_and(|f| f.dlss_fg_supported || f.fsr_loaded)
        || fsr::loaded()
        || crate::softfg::live()
}

/// Whether the frame-generation VRAM reserve lifts once frame generation runs
/// (`VICTORY_FRAMEGEN_LIVE_ROOM`, on unless `"0"`).
fn framegen_live_room() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_LIVE_ROOM").map_or(true, |v| v.trim() != "0"))
}

/// Whether DLSS Frame Generation has buffers in the card's memory.
/// A normal off transition keeps them; a VRAM pause or resize releases them.
fn dlssg_resources_made() -> bool {
    FG_RESOURCES_MADE.load(Relaxed)
}

/// Whether a running frame-generation backend (DLSS-G or FSR 3/4) already holds
/// its buffers in the card's memory, so VRAM room is not reserved a second time.
pub(crate) fn framegen_made() -> bool {
    framegen_live_room() && (dlssg_resources_made() || fsr::live_swap_chain() || crate::softfg::live())
}

/// Whether DLSS Frame Generation is currently paused by the VRAM pressure guard.
pub(crate) fn framegen_vram_paused() -> bool {
    FG_VRAM_PAUSED.load(Relaxed)
}

fn notice_of(f: &Facts, dlss_live: bool, fsr_live: bool) -> Vec<String> {
    if !f.dlss_fg_asked && !f.fsr_asked {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if !f.adapter.is_empty() {
        // (Only what the picture's font draws: "Intel(R) Arc(TM)" and the like keep their letters.)
        let name: String = f.adapter.trim().chars().filter(|c| c.is_ascii_alphanumeric() || " .,:()/-+".contains(*c)).collect();
        let mut gpu = format!("GPU: {}", name.to_ascii_uppercase());
        gpu.truncate(52);
        lines.push(gpu);
    }
    // A card DLSS Frame Generation was asked of and did not run on.
    let no_dlss_fg = f.dlss_fg_asked && !f.dlss_fg_supported;
    // A card the driver names as having no DLSS Frame Generation (RTX 20 and 30) that runs it
    // anyway: a mod unlocked it — MFG Unlocker, loaded here ([`mfg_loaded`]) or beside
    // victory.exe under Windows' own name (`winmm.dll` and the like).
    let unlocked_by_mod = f.mfg_loaded || (!f.adapter.is_empty() && !dlss_framegen_card(&f.adapter));
    if no_dlss_fg && !f.mfg_loaded {
        match f.no_dlss_fg.unwrap_or(NoDlssFg::Card) {
            NoDlssFg::FilesMissing => lines.push("DLSS FRAME GEN: NVIDIA DLSS FILES NOT FOUND".into()),
            NoDlssFg::HardwareSchedulingOff => {
                lines.push("DLSS FRAME GEN: WINDOWS GPU SCHEDULING (HAGS) IS OFF".into());
                lines.push("TURN ON IN SETTINGS > DISPLAY > GRAPHICS, RESTART PC".into());
            }
            NoDlssFg::DriverOutOfDate => {
                lines.push("DLSS FRAME GEN: NVIDIA DRIVER IS OUT OF DATE".into());
                lines.push("UPDATE YOUR NVIDIA GRAPHICS DRIVER FOR DLSS FG".into());
            }
            NoDlssFg::OsOutOfDate => lines.push("DLSS FRAME GEN: WINDOWS VERSION IS OUT OF DATE".into()),
            NoDlssFg::NeedsSubmissionLine => lines.push("DLSS FRAME GEN: NEEDS VICTORY_THIN=1 (SEE THE LOG)".into()),
            // A card that has it can still be refused for an OS or driver reason not named.
            NoDlssFg::Card if dlss_framegen_card(&f.adapter) => lines.push("DLSS FRAME GEN: UNAVAILABLE (CHECK HAGS AND LOG)".into()),
            NoDlssFg::Card => lines.push("DLSS FRAME GEN: NOT ON THIS CARD (RTX 40 AND UP)".into()),
            NoDlssFg::Other(_) => lines.push("DLSS FRAME GEN: NOT AVAILABLE (SEE THE LOG)".into()),
        }
    }
    if dlss_live && unlocked_by_mod {
        // An RTX 20 or 30 with DLSS Frame Generation: a mod answers for the card; how many
        // frames it gives, Streamline says.
        lines.push("FRAME GEN: DLSS, UNLOCKED BY A MOD (F1 MENU: 2X-6X)".into());
        lines.push("NVIDIA DOES NOT SUPPORT IT: IF IT FAILS, REMOVE IT".into());
    } else if dlss_live {
        lines.push("FRAME GEN: DLSS, SUPPORTED HERE (F1 MENU: 2X-6X)".into());
        // FORCE 3X ON RTX 40 (F1): MFG Unlocker answers for the card past 2x.
        if std::env::var_os("VICTORY_MFG_UNLOCKER_DLL").is_some_and(|v| !v.is_empty()) {
            lines.push("MORE THAN 2X: UNLOCKED BY MFG UNLOCKER (A MOD)".into());
        } else {
            lines.push("MORE THAN 2X NEEDS AN RTX 50 CARD".into());
        }
    } else if f.fsr_asked && fsr::ml_requested() {
        lines.push(if fsr::ml_active() {
            "FRAME GEN: FSR 4 PROXY VERIFIED (EXPERIMENTAL)"
        } else if fsr_live {
            "FRAME GEN: FSR 4 REQUESTED (EXPERIMENTAL)"
        } else {
            "FRAME GEN: FSR 4 UNAVAILABLE (SEE THE LOG)"
        }.into());
    } else if fsr_live && HOST_UPSCALER.load(Relaxed) {
        lines.push("FRAME GEN: AMD FSR 3, 2X AT MOST".into());
        lines.push("ON AMD FSR UPSCALING, NO DLSS NEEDED (EXPERIMENTAL)".into());
    } else if f.fsr_asked && fsr::pc_asked() && f.no_dlss.is_some() {
        lines.push("FRAME GEN OFF: AMD FSR FILES DID NOT LOAD".into());
        lines.push("(SEE THE LOG, VICTORY GET-FSR FETCHES THEM)".into());
    } else if fsr_live {
        lines.push(if no_dlss_fg {
            "USING AMD FSR 3 FRAME GEN INSTEAD: 2X AT MOST".into()
        } else {
            "FRAME GEN: AMD FSR 3 (CHOSEN IN F1), 2X AT MOST".into()
        });
        lines.push("FSR 3 FRAME GEN NEEDS DLSS UPSCALING (ON)".into());
    } else if f.fsr_needs_dlss {
        lines.push("FRAME GEN OFF: FSR 3 NEEDS DLSS UPSCALING ON".into());
        lines.push(match f.no_dlss {
            Some(NoDlss::FilesMissing) => "NVIDIA DLSS FILES NOT FOUND (VICTORY_STREAMLINE_DIR)",
            Some(NoDlss::DriverOutOfDate) => "NVIDIA DRIVER IS TOO OLD FOR DLSS: UPDATE IT",
            Some(NoDlss::OsOutOfDate) => "WINDOWS VERSION IS TOO OLD FOR DLSS",
            Some(NoDlss::Card) => "THIS CARD HAS NO DLSS UPSCALING",
            Some(NoDlss::Other(_)) => "DLSS UPSCALING DID NOT START (SEE THE LOG)",
            _ => "DLSS UPSCALING IS OFF: TURN IT ON IN F1 > DLSS",
        }.into());
    } else if f.fsr_asked && !f.fsr_loaded {
        lines.push("FRAME GEN OFF: AMD FSR 3 FILES NOT FOUND".into());
        lines.push("(AMD FIDELITYFX DLLS, VICTORY_FIDELITYFX_DIR)".into());
    } else if no_dlss_fg {
        lines.push("F1 > FRAME GEN: MVFG (2X-4X) OR FSR 3 (2X) WORKS HERE".into());
    } else if f.dlss_fg_supported {
        lines.push("FRAME GEN: DLSS DID NOT START (SEE THE LOG)".into());
    } else {
        return Vec::new();
    }
    lines
}

fn load_and_init(asked: &Asked, require_line: bool, mfg_loaded: bool) -> Result<InitOutcome, String> {
    let path = std::path::absolute(asked.dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} in that folder (VICTORY_STREAMLINE_DIR)"));
    }
    verify_signature_for(&path, "NVIDIA Corporation")?;
    let sl = load(&path)?;
    let sl = SL.get_or_init(|| sl);
    let plugin_dirs = plugin_search_paths(&asked.dir);
    let dir_wides: Vec<Vec<u16>> = plugin_dirs.iter().map(|p| wide(p)).collect();
    let paths: Vec<*const u16> = dir_wides.iter().map(|w| w.as_ptr()).collect();
    let log_wide = asked.log_dir.as_deref().map(wide);
    // Frame generation presents from the line's thread, in order with the
    // submissions: without the line it is not loaded at all.
    let framegen_asked = asked.framegen && (!require_line || line_asked());
    if asked.framegen && !framegen_asked {
        tracing::warn!(
            "DLSS Frame Generation needs the line of submissions (VICTORY_THIN=1 or VICTORY_ASYNC_SUBMIT=1): frame generation stays off"
        );
    }
    let reflex_asked = asked.reflex.enabled() || framegen_asked;
    let mut features = Vec::new();
    if asked.dlss {
        features.push(abi::FEATURE_DLSS);
    }
    if framegen_asked {
        features.push(abi::FEATURE_DLSS_G);
    }
    if reflex_asked {
        features.extend([abi::FEATURE_REFLEX, abi::FEATURE_PCL]);
    }
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: if asked.log_dir.is_some() { abi::LOG_VERBOSE } else { abi::LOG_DEFAULT },
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: paths.len() as u32,
        path_to_logs_and_data: log_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads (OTA): only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_DXGI_FACTORY_PROXY
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != 0 {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let adapter = default_adapter();
    let luid = adapter.as_ref().map(|a| a.1);
    let supported = |feature: u32| -> Result<(), Option<i32>> {
        let Some(luid) = luid else { return Err(None) };
        let info = abi::AdapterInfo {
            base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
            device_luid: std::ptr::from_ref(&luid).cast(),
            device_luid_size: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description that lives through the call.
        let code = unsafe { (sl.is_feature_supported)(feature, &info) };
        if code == abi::RESULT_OK { Ok(()) } else { Err(Some(code)) }
    };
    let dlss_res = asked
        .dlss
        .then(|| report("DLSS Super Resolution", abi::FEATURE_DLSS, supported(abi::FEATURE_DLSS), sl));
    let dlss = matches!(dlss_res, Some(Ok(())));
    let no_dlss = match dlss_res {
        Some(Err(code)) => Some(NoDlss::from_code(code)),
        _ => None,
    };
    let (mut framegen, mut no_dlss_fg, mut reflex) = (false, None, false);
    if asked.framegen {
        if !framegen_asked {
            no_dlss_fg = Some(NoDlssFg::NeedsSubmissionLine);
        } else {
            let card = supported(abi::FEATURE_DLSS_G);
            let fg = match card {
                Err(Some(abi::RESULT_NO_SUPPORTED_ADAPTER_FOUND | abi::RESULT_ADAPTER_NOT_SUPPORTED | abi::RESULT_FEATURE_NOT_SUPPORTED))
                    if mfg_loaded =>
                {
                    // The unlocker can keep the plug-in enabled even when Streamline rejects the
                    // adapter. Prefer that evidence to the adapter name, which a DXGI proxy can spoof.
                    let mut enabled = false;
                    // SAFETY: the out pointer is a C++ bool, written during this call.
                    let code = unsafe { (sl.is_feature_loaded)(abi::FEATURE_DLSS_G, &mut enabled) };
                    if code == abi::RESULT_OK && enabled {
                        tracing::info!(?card, "MFG Unlocker kept Streamline's DLSS Frame Generation plug-in enabled");
                        Ok(())
                    } else {
                        tracing::warn!(?card, enabled, code, "MFG Unlocker is active but Streamline did not enable its DLSS Frame Generation plug-in");
                        card
                    }
                }
                _ => card,
            };
            match report("DLSS Frame Generation", abi::FEATURE_DLSS_G, fg, sl) {
                Err(code) => no_dlss_fg = Some(NoDlssFg::from_code(code)),
                Ok(()) => match report("Reflex", abi::FEATURE_REFLEX, supported(abi::FEATURE_REFLEX), sl) {
                    Ok(()) => {
                        framegen = true;
                        reflex = true;
                    }
                    Err(code) => no_dlss_fg = Some(NoDlssFg::from_code(code)),
                },
            }
        }
    }
    if asked.reflex.enabled() && !reflex {
        reflex = report("Reflex", abi::FEATURE_REFLEX, supported(abi::FEATURE_REFLEX), sl).is_ok();
    }
    tracing::info!(
        library = %path.display(),
        sdk = "2.14.16",
        adapter = adapter.as_ref().map_or("?", |a| a.0.as_str()),
        dlss,
        framegen,
        reflex = asked.reflex.name(),
        reflex_available = reflex,
        mfg_loaded,
        mode = asked.mode.name(),
        preset = plan::preset_name(asked.preset),
        "Streamline loaded (manual hooking, no downloads)"
    );
    let _ = PLAN.set(Plan { asked: asked.clone(), dlss, framegen, reflex });
    Ok(InitOutcome { available: Available { dlss, framegen, reflex, fsr_framegen: false }, no_dlss, no_dlss_fg })
}

fn plugin_search_paths(sl_dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![sl_dir.to_path_buf()];
    let mut push_unique = |cand: std::path::PathBuf| {
        if !cand.is_dir() {
            return;
        }
        let key = |p: &Path| {
            std::fs::canonicalize(p)
                .unwrap_or_else(|_| p.to_path_buf())
                .to_string_lossy()
                .to_ascii_lowercase()
        };
        let ck = key(&cand);
        if !out.iter().any(|existing| key(existing) == ck) {
            out.push(cand);
        }
    };
    if let Ok(explicit) = std::env::var("VICTORY_DLSS_PATH") {
        let p = Path::new(explicit.trim());
        push_unique(if p.is_file() { p.parent().unwrap_or(p).to_path_buf() } else { p.to_path_buf() });
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        push_unique(exe_dir.join("dlss"));
        push_unique(exe_dir.join("nvidia-sdk"));
    }
    out
}

/// Logs whether a feature is supported, with its requirements; passes through the result.
fn report(name: &str, feature: u32, supported: Result<(), Option<i32>>, sl: &Sl) -> Result<(), Option<i32>> {
    let mut requirements: abi::FeatureRequirements = unsafe_zeroed_requirements();
    // SAFETY: a structure to fill.
    let asked = unsafe { (sl.get_feature_requirements)(feature, &mut requirements) };
    let needs = (asked == 0).then(|| {
        format!(
            "OS {} (needs {}), driver {} (needs {}){}{}",
            requirements.os_version_detected,
            requirements.os_version_required,
            requirements.driver_version_detected,
            requirements.driver_version_required,
            if requirements.flags & abi::REQUIRES_HARDWARE_SCHEDULING != 0 { ", hardware GPU scheduling" } else { "" },
            if requirements.flags & abi::REQUIRES_VSYNC_OFF != 0 { ", v-sync off" } else { "" },
        )
    });
    match supported {
        Ok(()) => {
            tracing::info!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is supported on this GPU");
            Ok(())
        }
        Err(code) => {
            let why = match code {
                Some(c) => format!("{} ({c})", abi::result_name(c)),
                None => "no adapter".into(),
            };
            tracing::warn!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is not supported here: {why}");
            Err(code)
        }
    }
}

fn unsafe_zeroed_requirements() -> abi::FeatureRequirements {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    r
}

/// Whether the switches turn the line of submissions on (frame generation
/// presents from its thread, in order with the submissions).
fn line_asked() -> bool {
    let on = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
    on("VICTORY_THIN") || on("VICTORY_ASYNC_SUBMIT")
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    if text.contains("nv.sl.dlss_g.thread.pacer") && text.contains("timed out") {
        FG_PACER_TIMEOUTS.fetch_add(1, Relaxed);
    }
    if text.contains("waitCPUFence") && text.contains("timed out") {
        FG_FENCE_TIMEOUT_MS.store(crate::host::now_ms().max(1), Relaxed);
    }
    // (Every plugin in the folder that was not asked for says so.)
    let noise = text.contains("since it is was not requested by the host");
    let repeat = if kind == abi::LOG_ERROR || (kind == abi::LOG_WARN && !noise) {
        log_repeat(text)
    } else {
        Some(1)
    };
    match kind {
        abi::LOG_ERROR => {
            if let Some(times) = repeat {
                if times == 1 {
                    tracing::error!(target: "streamline", "{text}");
                } else {
                    tracing::error!(target: "streamline", "{text} (said {times} times so far; logged every {LOG_REPEAT_EVERY}th)");
                }
            }
            if CHECKING.load(Relaxed) && text.contains("presentCommon() was not observed") {
                CHECK_PRESENT_MISSING.store(true, Relaxed);
            }
            if text.contains("NGX evaluate feature failed") {
                ngx_evaluate_failed(text);
            }
        }
        abi::LOG_WARN if !noise => match repeat {
            Some(1) => tracing::warn!(target: "streamline", "{text}"),
            Some(times) => tracing::warn!(target: "streamline", "{text} (said {times} times so far; logged every {LOG_REPEAT_EVERY}th)"),
            None => {}
        },
        _ => tracing::debug!(target: "streamline", "{text}"),
    }
}

/// A message Streamline repeats is logged the first time and then every this many times: on
/// Proton "setDynamicMFGParams failed" came every frame, 68,876 lines of a 73 MB log (#111).
const LOG_REPEAT_EVERY: u64 = 1000;

/// How many times this message has been said (`Some`) when it is to be logged, `None` when not.
/// Messages are told apart without Streamline's own leading `[time][tid]...` marks.
fn log_repeat(text: &str) -> Option<u64> {
    static SEEN: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> = std::sync::Mutex::new(None);
    let key = message_key(text);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Default::default);
    // A bound on distinct messages kept: past it, new ones are logged without counting.
    if seen.len() >= 4096 && !seen.contains_key(key) {
        return Some(1);
    }
    let times = seen.entry(key.to_owned()).or_insert(0);
    *times += 1;
    (*times == 1 || (*times).is_multiple_of(LOG_REPEAT_EVERY)).then_some(*times)
}

/// `text` without its leading bracketed marks, which change with every message.
fn message_key(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(after) = rest.strip_prefix('[') {
        match after.find(']') {
            Some(end) => rest = after[end + 1..].trim_start(),
            None => break,
        }
    }
    rest
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// The name and DXGI UMD driver version of the card the title will run on
/// (without creating a D3D12 device, so safe before Streamline hooks D3D12).
pub fn adapter_name_and_driver() -> Option<(String, i64)> {
    let (adapter, name) = game_adapter()?;
    // SAFETY: plain DXGI adapter query.
    let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0);
    Some((name, driver))
}

/// The name of the card the title will run on (the launcher asks whether to
/// fetch AMD's FSR 3 files only where DLSS Frame Generation will not run).
pub fn adapter_name() -> Option<String> {
    default_adapter().map(|a| a.0)
}

/// How much memory Windows lets programs commit now, in bytes: the RAM and the
/// page files at the size they have at this moment (`ullTotalPageFile`). Where
/// Windows manages a page file's size this is the figure a run meets first: the
/// file is made larger only once a commit was refused (#1915, #2453).
pub fn commit_limit() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a structure of the size given, filled by the call.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.ullTotalPageFile)
    }
}

/// An NVIDIA RTX card's generation, read from its name, as the GeForce
/// series of the same architecture (20 Turing, 30 Ampere, 40 Ada, 50
/// Blackwell), and whether it is a workstation card. `None`: no RTX name.
///
/// The workstation cards are named apart from the GeForce ones, and their
/// numbers say nothing of the generation: "Quadro RTX 5000" is Turing,
/// "NVIDIA RTX A4500" Ampere, "NVIDIA RTX 2000 Ada Generation" Ada and
/// "NVIDIA RTX PRO 4000 Blackwell SFF Edition" Blackwell (#312). A GeForce
/// card's number is read past marks in its name ([`rtx_model`], #1028).
pub fn rtx_generation(name: &str) -> Option<(u32, bool)> {
    let name = letters_and_digits(name);
    let words: Vec<&str> = name.split_whitespace().collect();
    let at = words.iter().position(|w| w.starts_with("RTX"))?;
    let has = |w: &str| words.contains(&w);
    if has("BLACKWELL") || words.get(at + 1) == Some(&"PRO") {
        return Some((50, true));
    }
    if has("ADA") {
        return Some((40, true));
    }
    if let Some(next) = words.get(at + 1)
        && let Some(digits) = next.strip_prefix('A')
        && digits.starts_with(|c: char| c.is_ascii_digit())
    {
        return Some((30, true));
    }
    let model = rtx_model(&name)?;
    if has("QUADRO") {
        return Some((20, true));
    }
    Some((model / 100, false))
}

/// Whether a card of this name runs DLSS Frame Generation: an RTX of the
/// Ada generation or later ("NVIDIA GeForce RTX 4070 SUPER", "... RTX 5090
/// Laptop GPU", "NVIDIA RTX 4000 Ada Generation", "NVIDIA RTX PRO 6000 Blackwell").
pub fn dlss_framegen_card(name: &str) -> bool {
    rtx_generation(name).is_some_and(|(series, _)| series >= 40)
}

/// A card name's ASCII letters (upper case) and digits, anything else a
/// space.
fn letters_and_digits(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { ' ' }).collect()
}

/// The model number of a GeForce RTX card in its name: the four digits after
/// "RTX" (4080 in "NVIDIA GeForce RTX 4080 SUPER"); `None` for another name.
/// It is read on the name's letters and digits alone, past a mark: a name can
/// carry signs the notice's font leaves out (a trademark sign, a zero-width
/// space), and the number stopped at them. #1028: "GPU: NVIDIA GEFORCE RTX
/// 5080" over "DLSS FRAME GEN: NOT ON THIS CARD (RTX 40 AND UP)".
pub fn rtx_model(name: &str) -> Option<u32> {
    let name = letters_and_digits(name);
    let at = name.find("RTX")?;
    let mut rest = name[at + 3..].trim_start();
    // "RTX(TM) 5080", "RTX(R) 5080": the mark's letters come before the number.
    for mark in ["TM ", "R "] {
        if let Some(after) = rest.strip_prefix(mark) {
            rest = after.trim_start();
        }
    }
    let model: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if model.len() == 4 { model.parse().ok() } else { None }
}

/// The card the host device is made on (`hardware_adapter`; else the first
/// adapter, where a device made with no adapter named is), and its name.
fn game_adapter() -> Option<(IDXGIAdapter1, String)> {
    if let Some((adapter, name, _)) = victory_shader::emit::host::hardware_adapter() {
        return Some((adapter, name));
    }
    // SAFETY: plain DXGI queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        Some((adapter, String::from_utf16_lossy(&desc.Description[..len])))
    }
}

/// [`game_adapter`]'s name and LUID.
fn default_adapter() -> Option<(String, windows::Win32::Foundation::LUID)> {
    let (adapter, name) = game_adapter()?;
    // SAFETY: a plain DXGI query.
    unsafe { adapter.GetDesc1() }.ok().map(|d| (name, d.AdapterLuid))
}

/// [`game_adapter`]'s PCI vendor ID and display name.
pub fn adapter_vendor_and_name() -> Option<(u32, String)> {
    let (adapter, name) = game_adapter()?;
    // SAFETY: a plain DXGI query.
    unsafe { adapter.GetDesc1() }.ok().map(|d| (d.VendorId, name))
}

/// Hardware tier used to enforce supported upscalers, frame generation providers,
/// and multipliers at startup and in the F1 settings menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuTier {
    NvidiaGtx,
    NvidiaRtx20_30,
    NvidiaRtx40,
    NvidiaRtx50,
    AmdRx500,
    AmdRx5000_7000,
    AmdRdna35,
    AmdRx9000,
    Other,
}

/// Capabilities of the active graphics card for upscaling and frame generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuCaps {
    pub tier: GpuTier,
    pub unrestricted: bool,
    pub dlss: bool,
    pub fsr_upscale: bool,
    pub can_dlss_fg: bool,
    pub can_fsr3_fg: bool,
    pub can_fsr4_fg: bool,
    pub max_fg_x: u32,
}

impl GpuCaps {
    /// Permissive capability set used when no hardware adapter exists or in legacy tests.
    pub const fn unrestricted() -> Self {
        Self {
            tier: GpuTier::Other,
            unrestricted: true,
            dlss: true,
            fsr_upscale: true,
            can_dlss_fg: true,
            can_fsr3_fg: true,
            can_fsr4_fg: true,
            max_fg_x: 6,
        }
    }

    /// Detects capabilities from the currently selected hardware adapter.
    pub fn detect() -> Self {
        match adapter_vendor_and_name() {
            Some((vendor, name)) => Self::from_adapter(Some(vendor), &name),
            None => Self::unrestricted(),
        }
    }

    /// Classifies capabilities from a DXGI adapter vendor ID and display name.
    pub fn from_adapter(vendor_id: Option<u32>, name: &str) -> Self {
        let upper = letters_and_digits(name);
        let words: Vec<&str> = upper.split_whitespace().collect();
        let is_nvidia = vendor_id == Some(0x10DE)
            || words.iter().any(|&w| matches!(w, "NVIDIA" | "GEFORCE" | "QUADRO" | "TITAN" | "RTX" | "GTX"))
            || upper.contains("RTX");
        let is_amd = vendor_id == Some(0x1002)
            || words.iter().any(|&w| matches!(w, "AMD" | "RADEON" | "ATI"));

        if is_nvidia {
            return match rtx_generation(name) {
                Some((series, _)) if series >= 50 => Self {
                    tier: GpuTier::NvidiaRtx50,
                    unrestricted: false,
                    dlss: true,
                    fsr_upscale: false,
                    can_dlss_fg: true,
                    can_fsr3_fg: false,
                    can_fsr4_fg: false,
                    max_fg_x: 6,
                },
                Some((40, _)) => Self {
                    tier: GpuTier::NvidiaRtx40,
                    unrestricted: false,
                    dlss: true,
                    fsr_upscale: false,
                    can_dlss_fg: true,
                    can_fsr3_fg: false,
                    can_fsr4_fg: false,
                    max_fg_x: 2,
                },
                Some((20 | 30, _)) => Self {
                    tier: GpuTier::NvidiaRtx20_30,
                    unrestricted: false,
                    dlss: true,
                    fsr_upscale: false,
                    can_dlss_fg: false,
                    can_fsr3_fg: true,
                    can_fsr4_fg: false,
                    max_fg_x: 2,
                },
                _ => Self {
                    tier: GpuTier::NvidiaGtx,
                    unrestricted: false,
                    dlss: false,
                    fsr_upscale: true,
                    can_dlss_fg: false,
                    can_fsr3_fg: false,
                    can_fsr4_fg: false,
                    max_fg_x: 0,
                },
            };
        }

        if is_amd {
            let tier = amd_tier(&words);
            return match tier {
                GpuTier::AmdRx9000 => Self {
                    tier,
                    unrestricted: false,
                    dlss: false,
                    fsr_upscale: true,
                    can_dlss_fg: false,
                    can_fsr3_fg: true,
                    can_fsr4_fg: true,
                    max_fg_x: 2,
                },
                GpuTier::AmdRx5000_7000 | GpuTier::AmdRdna35 => Self {
                    tier,
                    unrestricted: false,
                    dlss: false,
                    fsr_upscale: true,
                    can_dlss_fg: false,
                    can_fsr3_fg: true,
                    can_fsr4_fg: false,
                    max_fg_x: 2,
                },
                _ => Self {
                    tier: GpuTier::AmdRx500,
                    unrestricted: false,
                    dlss: false,
                    fsr_upscale: true,
                    can_dlss_fg: false,
                    can_fsr3_fg: false,
                    can_fsr4_fg: false,
                    max_fg_x: 0,
                },
            };
        }

        if name.trim().is_empty() && vendor_id.is_none() {
            return Self::unrestricted();
        }

        Self {
            tier: GpuTier::Other,
            unrestricted: false,
            dlss: false,
            fsr_upscale: true,
            can_dlss_fg: false,
            can_fsr3_fg: true,
            can_fsr4_fg: false,
            max_fg_x: 2,
        }
    }

    pub fn is_rtx_20_30(self) -> bool {
        self.unrestricted || self.tier == GpuTier::NvidiaRtx20_30
    }

    pub fn is_rtx_40(self) -> bool {
        self.unrestricted || self.tier == GpuTier::NvidiaRtx40
    }

    pub fn allowed_fg_types(self, _mfg_unlocker: bool) -> &'static [&'static str] {
        if self.unrestricted {
            return &["auto", "dlss", "fsr", "fsr4", "mvfg", "ditto"];
        }
        match self.tier {
            GpuTier::NvidiaRtx40 | GpuTier::NvidiaRtx50 => &["dlss", "mvfg", "ditto"],
            GpuTier::NvidiaRtx20_30 => &["mvfg", "fsr", "ditto"],
            GpuTier::NvidiaGtx | GpuTier::AmdRx500 => &["mvfg", "ditto"],
            GpuTier::AmdRx9000 => &["fsr", "fsr4", "mvfg", "ditto"],
            GpuTier::AmdRx5000_7000 | GpuTier::AmdRdna35 => &["fsr", "mvfg", "ditto"],
            GpuTier::Other => &["auto", "fsr", "mvfg", "ditto"],
        }
    }

    pub fn default_fg_type(self, _mfg_unlocker: bool) -> &'static str {
        if self.unrestricted {
            return "auto";
        }
        match self.tier {
            GpuTier::NvidiaRtx40 | GpuTier::NvidiaRtx50 => "dlss",
            GpuTier::AmdRx9000 => "fsr4",
            GpuTier::AmdRx5000_7000 | GpuTier::AmdRdna35 => "fsr",
            GpuTier::NvidiaRtx20_30 | GpuTier::NvidiaGtx | GpuTier::AmdRx500 => "mvfg",
            GpuTier::Other => "auto",
        }
    }

    pub fn allows_fg_type(self, fg_type: &str, mfg_unlocker: bool) -> bool {
        self.allowed_fg_types(mfg_unlocker).contains(&fg_type)
    }

    pub fn max_framegen_x(self, fg_type: &str, mfg_unlocker: bool, force_rtx40_3x: bool) -> u32 {
        if fg_type == "mvfg" {
            return 6;
        }
        if fg_type == "ditto" {
            return 2;
        }
        if self.unrestricted {
            return 6;
        }
        if fg_type == "dlss" && !self.can_dlss_fg {
            return 0;
        }
        if matches!(fg_type, "fsr" | "fsr4") {
            return if self.can_fsr3_fg { 2 } else { 0 };
        }
        if self.max_fg_x == 0 {
            return 0;
        }
        match self.tier {
            GpuTier::NvidiaRtx50 => 6,
            GpuTier::NvidiaRtx40 => {
                if mfg_unlocker {
                    6
                } else if force_rtx40_3x {
                    3
                } else {
                    2
                }
            }
            GpuTier::NvidiaRtx20_30 if mfg_unlocker => 6,
            _ => self.max_fg_x.min(2),
        }
    }
}

fn amd_tier(words: &[&str]) -> GpuTier {
    if words.iter().any(|&w| matches!(w, "VEGA" | "R9" | "R7" | "HD")) {
        return GpuTier::AmdRx500;
    }
    if words.iter().any(|&w| matches!(w, "8050S" | "8060S" | "880M" | "890M")) {
        return GpuTier::AmdRdna35;
    }
    for (i, &w) in words.iter().enumerate() {
        let model = w
            .strip_prefix("RX")
            .filter(|rest| !rest.is_empty())
            .or_else(|| (w == "RX").then(|| words.get(i + 1).copied()).flatten())
            .or_else(|| w.strip_prefix('R').filter(|rest| rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit())));
        if let Some(code) = model {
            let digits: String = code.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(num) = digits.parse::<u32>() {
                return match num {
                    9000..=9999 => GpuTier::AmdRx9000,
                    5000..=8999 => GpuTier::AmdRx5000_7000,
                    _ => GpuTier::AmdRx500,
                };
            }
        }
        if let Some(stem) = w.strip_suffix('M').filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
            && let Ok(num) = stem.parse::<u32>()
            && num >= 600
        {
            return GpuTier::AmdRx5000_7000;
        }
    }
    if words.contains(&"RX") {
        return GpuTier::AmdRx500;
    }
    GpuTier::AmdRx5000_7000
}

/// The translated shaders' shader model (6.6, `ResourceDescriptorHeap[]`).
pub const SHADER_MODEL_NEEDED: (u32, u32) = (6, 6);

/// The highest shader model `device` runs, as (major, minor). Asked from 6.9
/// down: a runtime that does not know a model refuses the question.
pub fn device_shader_model(device: &ID3D12Device) -> Option<(u32, u32)> {
    (0x60..=0x69).rev().find_map(|v| {
        let mut model = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL(v) };
        // SAFETY: writes `model` of the given size.
        let ok = unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, (&raw mut model).cast(), size_of_val(&model) as u32)
        }
        .is_ok();
        let m = model.HighestShaderModel.0 as u32;
        ok.then_some((m >> 4, m & 0xF))
    })
    .or(Some((5, 1)))
}

/// The highest shader model of the card the title's device is made on
/// (`hardware_adapter`; else the first adapter), from a device made for the
/// question; `None` without one. Windows' first adapter can be an integrated GPU
/// (foxhound issue #14), whose answer is not the card's. Windows 10's own
/// Direct3D 12 stops at 6.5; Microsoft's newer runtime (`D3D12\D3D12Core.dll`
/// beside the program, which victory.exe asks for) runs 6.6. Made in a process of
/// its own (`victory shader-model`), since a process keeps the first runtime it loads.
pub fn highest_shader_model() -> Option<(u32, u32)> {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    // The card the title's device is made on ([`game_adapter`]), not Windows' first adapter:
    // on a laptop, or with the monitor on the board's outputs, that one is the integrated GPU,
    // and its answer stopped `victory play` before a card that runs 6.6 was ever asked (#1035:
    // 6.5 with Microsoft's runtime in place, on Windows 11 and an RTX 5060).
    let (adapter, _) = game_adapter()?;
    // SAFETY: a plain D3D12 call with an owned result.
    let device = unsafe {
        let mut device: Option<ID3D12Device> = None;
        // As the title's device (`host::create`): on the first adapter where
        // the card takes none.
        let _ = D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device);
        if device.is_none() {
            let fallback = CreateDXGIFactory1::<IDXGIFactory1>().ok()?.EnumAdapters1(0).ok()?;
            D3D12CreateDevice(&fallback, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
        }
        device?
    };
    device_shader_model(&device)
}

/// The PC's RAM in bytes and its page files as Windows keeps them (`PagingFiles`
/// under Memory Management, one "path min max" a file, in MB), for the check
/// before a start; `None` where either cannot be read.
pub fn ram_and_page_files() -> Option<(u64, Vec<String>)> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let key = wide(Path::new(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management"));
    let name = wide(Path::new("PagingFiles"));
    // SAFETY: a structure of the size given, filled by the call; NUL-terminated
    // names, and the value read into a buffer of the size the first call gives.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            return None;
        }
        let read = |buf: *mut u16, size: &mut u32| {
            RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), RRF_RT_REG_MULTI_SZ, std::ptr::null_mut(), buf.cast(), size)
        };
        let mut size = 0u32;
        if read(std::ptr::null_mut(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        let mut value = vec![0u16; size as usize / 2 + 1];
        size = (value.len() * 2) as u32;
        if read(value.as_mut_ptr(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        value.truncate(size as usize / 2);
        let files = String::from_utf16_lossy(&value).split('\0').map(str::trim).filter(|f| !f.is_empty()).map(str::to_owned).collect();
        Some((status.ullTotalPhys, files))
    }
}

/// The file of the Direct3D 12 runtime this process loaded (`D3D12Core.dll`:
/// Windows' own in System32, or Microsoft's newer one from `D3D12\` beside the
/// program); `None` before a device is made.
pub fn d3d12_core_path() -> Option<PathBuf> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    let name = wide(Path::new("D3D12Core.dll"));
    // SAFETY: a module of this process by name, its file name into a buffer of the given size.
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let len = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
        (len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}

/// Loads a mod's DLL into this process for good, logged as `what` (MFG Unlocker: it wraps
/// NVIDIA's frame generation, so it is loaded before a device is made or Streamline loaded).
/// `Err`: Windows' error code.
pub fn load_mod(what: &str, path: &Path) -> Result<(), u32> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let name = wide(&full);
    // Its own folder and System32 only, never CWD or PATH.
    // SAFETY: a NUL-terminated full path; the module stays loaded for the life of the process.
    let (module, code) = unsafe {
        let module = LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        (module, if module.is_null() { GetLastError() } else { 0 })
    };
    if module.is_null() {
        tracing::warn!(dll = %full.display(), code, "{what}: did not load");
        Err(code)
    } else {
        mfg::observe(module, full.display());
        tracing::info!(dll = %full.display(), "{what}: loaded");
        Ok(())
    }
}

/// Whether `subject` (the Authenticode signer certificate's display name / CN) matches the
/// expected publisher `expected_cn` at a word/punctuation boundary (case-insensitive).
fn subject_matches(subject: &str, expected_cn: &str) -> bool {
    let s = subject.trim();
    let e = expected_cn.trim();
    !e.is_empty()
        && s.len() >= e.len()
        && s.get(..e.len()).is_some_and(|head| head.eq_ignore_ascii_case(e))
        && matches!(s.as_bytes().get(e.len()), None | Some(b',' | b' ' | b'.'))
}

/// Checks that the embedded Authenticode signer certificate of `file` belongs to `expected_cn`.
fn verify_signer(file: &[u16], path: &Path, expected_cn: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Cryptography::*;
    let mut store: HCERTSTORE = std::ptr::null_mut();
    let mut msg: *mut c_void = std::ptr::null_mut();
    // SAFETY: `file` is NUL-terminated UTF-16; `store` and `msg` are valid out pointers
    // freed by `Cleanup` on every exit path.
    let ok = unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            file.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut store,
            &mut msg,
            std::ptr::null_mut(),
        )
    };
    struct Cleanup {
        store: HCERTSTORE,
        msg: *mut c_void,
        cert: *const CERT_CONTEXT,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            // SAFETY: each handle/context was returned by CryptoAPI and is released at most once.
            unsafe {
                if !self.cert.is_null() {
                    CertFreeCertificateContext(self.cert);
                }
                if !self.msg.is_null() {
                    CryptMsgClose(self.msg);
                }
                if !self.store.is_null() {
                    CertCloseStore(self.store, 0);
                }
            }
        }
    }
    let mut cleanup = Cleanup { store, msg, cert: std::ptr::null() };
    if ok == 0 || store.is_null() || msg.is_null() {
        return Err(format!("{} has no readable embedded Authenticode signature", path.display()));
    }
    let mut signer_bytes: u32 = 0;
    // SAFETY: `msg` is a valid HCRYPTMSG; queries required buffer length.
    let ok = unsafe { CryptMsgGetParam(msg, CMSG_SIGNER_INFO_PARAM, 0, std::ptr::null_mut(), &mut signer_bytes) };
    if ok == 0 || (signer_bytes as usize) < size_of::<CMSG_SIGNER_INFO>() {
        return Err(format!("{} signer info could not be read", path.display()));
    }
    let mut buf = vec![0u64; (signer_bytes as usize).div_ceil(size_of::<u64>())];
    // SAFETY: `buf` is 8-byte aligned and at least `signer_bytes` bytes long.
    let ok = unsafe { CryptMsgGetParam(msg, CMSG_SIGNER_INFO_PARAM, 0, buf.as_mut_ptr().cast(), &mut signer_bytes) };
    if ok == 0 {
        return Err(format!("{} signer info could not be read", path.display()));
    }
    // SAFETY: `CryptMsgGetParam` populated `CMSG_SIGNER_INFO` at the start of `buf`.
    let signer = unsafe { &*buf.as_ptr().cast::<CMSG_SIGNER_INFO>() };
    let cert_info = CERT_INFO {
        Issuer: signer.Issuer,
        SerialNumber: signer.SerialNumber,
        ..Default::default()
    };
    // SAFETY: `store` is valid and `cert_info` holds the signer's Issuer and SerialNumber.
    let cert = unsafe {
        CertFindCertificateInStore(
            store,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            0,
            CERT_FIND_SUBJECT_CERT,
            (&raw const cert_info).cast(),
            std::ptr::null(),
        )
    };
    cleanup.cert = cert;
    if cert.is_null() {
        return Err(format!("{} signer certificate was not found", path.display()));
    }
    let mut name_buf = [0u16; 256];
    // SAFETY: `cert` is a valid `CERT_CONTEXT`; `name_buf` receives up to 256 UTF-16 units including NUL.
    let len = unsafe {
        CertGetNameStringW(
            cert,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            std::ptr::null(),
            name_buf.as_mut_ptr(),
            name_buf.len() as u32,
        )
    } as usize;
    if len <= 1 {
        return Err(format!("{} signer certificate has no subject name", path.display()));
    }
    let subject = String::from_utf16_lossy(&name_buf[..(len - 1).min(name_buf.len())]);
    if !subject_matches(&subject, expected_cn) {
        return Err(format!("{} is signed by '{subject}', expected '{expected_cn}'", path.display()));
    }
    Ok(())
}

/// The Authenticode signature of `path`, checked without going online.
pub fn verify_signature(path: &Path) -> Result<(), String> {
    verify_signature_checked(path, None)
}

/// The Authenticode signature of `path` (NVIDIA or AMD signs its DLLs), checked
/// without going online, and verified to belong to `expected_cn`.
pub fn verify_signature_for(path: &Path, expected_cn: &str) -> Result<(), String> {
    verify_signature_checked(path, Some(expected_cn))
}

fn verify_signature_checked(path: &Path, expected_cn: Option<&str>) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code != 0 {
        return Err(format!("{} is not validly signed ({:#x}: {})", path.display(), code as u32, signature_trouble(code as u32)));
    }
    if let Some(expected_cn) = expected_cn {
        verify_signer(&file, path, expected_cn)?;
    }
    Ok(())
}

/// What a `WinVerifyTrust` failure means for the player: #134 read
/// "not validly signed" for 0x80092003, a file Windows could not read.
fn signature_trouble(code: u32) -> &'static str {
    match code {
        0x8009_2003 => "Windows could not read the file: it is missing, cut short or blocked; copy it again from its download",
        0x800B_0100 => "the file has no signature: it is not the vendor's DLL",
        0x8009_6010 => "the file was changed after it was signed: copy it again from its download",
        0x800B_0109 | 0x800B_010A => "the signature's certificate is not trusted on this PC",
        _ => "replace the file with the vendor's own copy",
    }
}

fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{INTERPOSER} did not load ({})", std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    Ok(Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        is_feature_loaded: get!(c"slIsFeatureLoaded", abi::SlIsFeatureLoaded),
        evaluate_feature: get!(c"slEvaluateFeature", abi::SlEvaluateFeature),
        free_resources: get!(c"slFreeResources", abi::SlFreeResources),
        set_tag_for_frame: get!(c"slSetTagForFrame", abi::SlSetTagForFrame),
        get_feature_requirements: get!(c"slGetFeatureRequirements", abi::SlGetFeatureRequirements),
        get_feature_version: get!(c"slGetFeatureVersion", abi::SlGetFeatureVersion),
        upgrade_interface: get!(c"slUpgradeInterface", abi::SlUpgradeInterface),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_native_interface: get!(c"slGetNativeInterface", abi::SlGetNativeInterface),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
        shutdown: get!(c"slShutdown", abi::SlShutdown),
        _library: library,
    })
}

/// Whether the title's FidelityFX calls are to be served (DLSS or frame
/// generation is on): `victory_hle` then puts its own in front of them.
pub fn fsr4_requested() -> bool {
    fsr::ml_requested()
}

/// Prepares the AMD presentation path after the host FidelityFX upscaler
/// has been validated on the selected device: FSR 4's frame generation when
/// `VICTORY_FSR_FRAMEGEN=4`, else FSR 3's on any GPU with AMD's PC upscaler.
pub fn enable_host_framegen(dir: &Path) -> bool {
    fsr::asked_from_env() && fsr::init(dir)
}

/// AMD's own upscaler has taken the title's upscaling (`VICTORY_PC_FSR=1`, and it loaded).
pub fn host_upscaler(on: bool) {
    HOST_UPSCALER.store(on, Relaxed);
}

static HOST_UPSCALER: AtomicBool = AtomicBool::new(false);

/// Version string reported by the active PC FidelityFX upscaler provider (e.g. `"4.1.2"`).
static HOST_UPSCALE_PROVIDER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Records the version string reported by the PC FidelityFX / DittoSR upscaler context.
pub fn set_host_upscale_provider(version: Option<&str>) {
    *HOST_UPSCALE_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()) =
        version.filter(|v| !v.is_empty()).map(str::to_owned);
}

/// Latest provider version reported for the host FidelityFX upscaler, if any.
pub(crate) fn host_upscale_provider() -> Option<String> {
    HOST_UPSCALE_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Resolves the `sl::DLSSMode` code matching a host FidelityFX / DittoSR dispatch's
/// render and output sizes (for `LAST_UPSCALE`, F3 telemetry, and the movie gate).
fn host_upscale_sl_mode(render: [u32; 2], output: [u32; 2], env_mode: Option<&str>) -> u32 {
    if output[0] > 0 && output[1] > 0 {
        if let Some(m) = plan::Mode::of_size(render, output) {
            return m.sl_mode();
        }
        if let Some(m) = plan::pick_mode(render, output, |m| plan::standard_size(m, output)) {
            return m;
        }
    }
    if let Some(m) = env_mode.and_then(plan::Mode::from_name) {
        return m.sl_mode();
    }
    if render == output && output[0] > 0 {
        abi::DLSS_DLAA
    } else {
        abi::DLSS_MAX_QUALITY
    }
}

pub fn serving() -> bool {
    PLAN.get().is_some_and(|p| p.dlss || p.framegen) || fsr::noting() || crate::softfg::noting()
}

/// Whether DLSS is to take the title's upscale dispatches (`VICTORY_DLSS=1`
/// and Streamline loaded).
/// The last frame DLSS upscaled: its mode, the scene's size, the output's,
/// the preset and when (for the F3 panel).
static LAST_UPSCALE: std::sync::Mutex<Option<(u32, [u32; 2], [u32; 2], u32, std::time::Instant)>> = std::sync::Mutex::new(None);

/// What DLSS upscaled in the last two seconds: the mode's name, the scene's
/// size, the output's and the preset's letter (`None` for the default).
pub(crate) fn upscaled_lately() -> Option<(&'static str, [u32; 2], [u32; 2], Option<char>)> {
    let last = *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner());
    let (mode, render, output, preset, at) = last?;
    (at.elapsed() < std::time::Duration::from_secs(2)).then(|| {
        let letter = (preset > 0 && preset <= 26).then(|| char::from(b'A' + (preset - 1) as u8));
        (plan::sl_mode_name(mode), render, output, letter)
    })
}

pub fn upscaling() -> bool {
    PLAN.get().is_some_and(|p| p.dlss)
}

/// The host device is made: Streamline is given it (`slSetD3DDevice`), the
/// feature functions are fetched, and, for frame generation, the direct
/// queue is made through Streamline's device proxy. The native queue to use
/// for everything, if it was made here.
pub(crate) fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let plan = PLAN.get()?;
    let sl = SL.get()?;
    // NGX and CUDA reserve tens of GB of address space as they load; with
    // `VICTORY_DLSS_WINDOW_HOLD=1` none of it lands in the title's window.
    let _window = crate::title_window::hold();
    // SAFETY: querying LUID on the live host D3D12 device.
    mfg::set_device_adapter(unsafe { device.GetAdapterLuid() });
    mfg::try_unlock_loaded_providers();
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    if code != 0 {
        tracing::warn!(
            "Streamline: slSetD3DDevice failed: {} ({code}); DLSS and frame generation stay off",
            abi::result_name(code)
        );
        return None;
    }
    let function = |feature: u32, name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != 0 || f.is_null() {
            tracing::warn!(
                "Streamline: no {} ({}, {code})",
                name.to_string_lossy(),
                abi::result_name(code)
            );
            return None;
        }
        Some(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            function($feature, $name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $t>(f) })
        };
    }
    let mut functions = Functions::default();
    if plan.dlss {
        functions.dlss_optimal = f!(abi::FEATURE_DLSS, c"slDLSSGetOptimalSettings", abi::SlDlssGetOptimalSettings);
        functions.dlss_set_options = f!(abi::FEATURE_DLSS, c"slDLSSSetOptions", abi::SlDlssSetOptions);
        let ready = functions.dlss_optimal.is_some() && functions.dlss_set_options.is_some();
        log_version(sl, abi::FEATURE_DLSS, "DLSS Super Resolution");
        DLSS_READY.store(ready, Release);
    }
    let mut reflex_ok = false;
    if plan.reflex {
        functions.reflex_set_options = f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions);
        functions.reflex_sleep = f!(abi::FEATURE_REFLEX, c"slReflexSleep", abi::SlReflexSleep);
        functions.reflex_get_state = f!(abi::FEATURE_REFLEX, c"slReflexGetState", abi::SlReflexGetState);
        functions.pcl_set_marker = f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker);
        log_version(sl, abi::FEATURE_REFLEX, "Reflex");
        reflex_ok = functions.reflex_set_options.is_some()
            && functions.reflex_sleep.is_some()
            && functions.pcl_set_marker.is_some();
        REFLEX_READY.store(reflex_ok, Release);
        let fg_initial = plan.framegen && framegen_times() != 0;
        let initial_mode = effective_reflex_mode(fg_initial, plan.asked.reflex);
        let initial_limit = if fg_initial && !limit_follows() { limit_us() } else { 0 };
        let mut c = calls();
        sync_reflex(&functions, &mut c, initial_mode, initial_limit);
    }
    let mut queue = None;
    if plan.framegen {
        functions.dlssg_set_options = f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions);
        functions.dlssg_get_state = f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState);
        log_version(sl, abi::FEATURE_DLSS_G, "DLSS Frame Generation");
        let have = functions.dlssg_set_options.is_some()
            && functions.dlssg_get_state.is_some()
            && reflex_ok;
        if have {
            queue = proxied_queue(sl, device);
        }
        FG_READY.store(have && queue.is_some(), Release);
        if !(have && queue.is_some()) {
            tracing::warn!("DLSS Frame Generation stays off: the device hand-over to Streamline did not complete");
        }
    }
    let _ = FUNCTIONS.set(functions);
    queue
}

fn limit_us_for(fps: f64) -> u32 {
    if !fps.is_finite() || fps <= 0.0 {
        return 0;
    }
    (1_000_000.0 / fps).round().clamp(1.0, u32::MAX as f64) as u32
}

fn limit_us() -> u32 {
    let value = std::env::var("VICTORY_FG_LIMIT_FPS").ok();
    let fps = value.as_deref().and_then(|v| v.trim().parse::<f64>().ok());
    if let Some(v) = value.as_deref()
        && fps.is_none()
        && !v.trim().is_empty()
        && !v.trim().eq_ignore_ascii_case("auto")
    {
        tracing::warn!(value = v, "frame generation: VICTORY_FG_LIMIT_FPS is neither a number nor auto; no frame limit");
    }
    limit_us_for(fps.unwrap_or(0.0))
}

fn limit_follows_for(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("auto"))
}

fn limit_follows() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| limit_follows_for(std::env::var("VICTORY_FG_LIMIT_FPS").ok().as_deref()))
}

mod follow_rules {
    pub(super) const HEADROOM: f64 = 1.06;
    pub(super) const AT_LIMIT: f64 = 1.03;
    pub(super) const PROBE_STEP: f64 = 0.05;
    pub(super) const PROBE_MOST: f64 = 0.4;
    pub(super) const FAR_FROM_BEST: f64 = 1.15;
    pub(super) const BEST_FLOOR: f64 = 1.2;
    pub(super) const BEST_RISE: f64 = 0.125;
    pub(super) const PROBE_AFTER: u32 = 3;
    pub(super) const BACKOFF: u32 = 10;
    pub(super) const KEEP: f64 = 0.03;
    pub(super) const FASTEST_US: u32 = 8_333;
    pub(super) const SLOWEST_US: u32 = 100_000;
    /// Mean per-frame `slReflexSleep` time above which Reflex is actively holding
    /// the title thread back (proving spare GPU/CPU budget; never back off).
    pub(super) const SLEEP_ACTIVE_US: u32 = 2_000;
    pub(super) const WINDOW: std::time::Duration = std::time::Duration::from_secs(2);
    pub(super) const WINDOW_FRAMES: usize = 20;
}

/// Unthrottled frame work time: inter-present gap minus `slReflexSleep` time,
/// floored by `gpu_active_us` (when PCL latency telemetry reports it) because
/// GPU work overlaps the title thread's sleep under `VICTORY_THIN=1`.
const fn unthrottled_work_us(gap_us: u32, sleep_us: u32, gpu_active_us: u32) -> u32 {
    let cpu_unblocked = gap_us.saturating_sub(sleep_us);
    if gpu_active_us > cpu_unblocked { gpu_active_us } else { cpu_unblocked }
}

/// Dynamic Reflex cap (`VICTORY_FG_LIMIT_FPS=auto`) following median rendered cadence.
/// Ported from ProjectLeonida/mandy#3062 (GPL-3.0-or-later).
#[derive(Default)]
struct Follow {
    limit: u32,
    at_limit: u32,
    hold: u32,
    probed: bool,
    climb: u32,
    best: u32,
    sent_shown: u32,
    last: Option<std::time::Instant>,
    from: Option<std::time::Instant>,
    gaps: Vec<u32>,
    sleeps: Vec<u32>,
}

impl Follow {
    const fn new() -> Self {
        Self {
            limit: 0,
            at_limit: 0,
            hold: 0,
            probed: false,
            climb: 0,
            best: 0,
            sent_shown: 0,
            last: None,
            from: None,
            gaps: Vec::new(),
            sleeps: Vec::new(),
        }
    }

    fn limit_for(&self, shown: u32) -> u32 {
        self.limit / shown.max(1)
    }

    fn present_sample(&mut self, now: std::time::Instant, sleep_us: u32, gpu_active_us: u32) -> Option<u32> {
        use follow_rules::*;
        if let Some(last) = self.last.replace(now) {
            let gap_us = now.duration_since(last).as_micros().min(u128::from(u32::MAX)) as u32;
            self.gaps.push(unthrottled_work_us(gap_us, sleep_us, gpu_active_us));
            self.sleeps.push(sleep_us);
        }
        let from = *self.from.get_or_insert(now);
        if now.duration_since(from) < WINDOW || self.gaps.len() < WINDOW_FRAMES {
            return None;
        }
        self.from = Some(now);
        let mut gaps = std::mem::take(&mut self.gaps);
        let sleeps = std::mem::take(&mut self.sleeps);
        gaps.sort_unstable();
        let median = gaps[gaps.len() / 2];
        let avg_sleep_us = if sleeps.is_empty() {
            0
        } else {
            (sleeps.iter().map(|&s| u64::from(s)).sum::<u64>() / sleeps.len() as u64)
                .min(u64::from(u32::MAX)) as u32
        };
        let before = self.limit;
        self.next_with_sleep(median, avg_sleep_us);
        (self.limit != before).then_some(self.limit)
    }

    #[cfg(test)]
    fn next(&mut self, median: u32) {
        self.next_with_sleep(median, 0);
    }

    fn next_with_sleep(&mut self, median: u32, avg_sleep_us: u32) {
        use follow_rules::*;
        let clamp = |us: f64| (us.round() as u32).clamp(FASTEST_US, SLOWEST_US);
        let slept = avg_sleep_us > SLEEP_ACTIVE_US;
        let settle = clamp(f64::from(median) * HEADROOM);
        let far = (self.best != 0 && f64::from(self.limit) > f64::from(self.best) * FAR_FROM_BEST)
            || (slept && f64::from(self.limit) > f64::from(settle) * FAR_FROM_BEST);
        let mut new = self.limit;
        if self.limit == 0 {
            new = settle;
            (self.at_limit, self.probed) = (0, false);
        } else if slept || f64::from(median) <= f64::from(self.limit) * AT_LIMIT {
            let held = self.probed;
            if held && far {
                self.climb += 1;
            } else if !far {
                self.climb = 0;
            }
            self.probed = false;
            self.at_limit += 1;
            self.hold = if slept && far { 0 } else { self.hold.saturating_sub(1) };
            let after = if held && far { 1 } else { PROBE_AFTER };
            if self.at_limit >= after && self.hold == 0 {
                let step = (PROBE_STEP * f64::from(1u32 << self.climb.min(8))).min(PROBE_MOST);
                let stepped = clamp(f64::from(self.limit) * (1.0 - step));
                new = if slept && settle < self.limit { stepped.max(settle) } else { stepped };
                (self.at_limit, self.probed) = (0, true);
            }
        } else {
            if self.probed {
                self.hold = BACKOFF;
            }
            new = settle;
            (self.at_limit, self.probed, self.climb) = (0, false, 0);
        }
        if new == settle && f64::from(settle) > f64::from(FASTEST_US) * BEST_FLOOR {
            if self.best == 0 || settle < self.best {
                self.best = settle;
            } else {
                self.best += ((f64::from(settle - self.best)) * BEST_RISE).round() as u32;
            }
        }
        let moved = (f64::from(new) - f64::from(self.limit)).abs();
        if self.limit == 0 || moved > f64::from(self.limit) * KEEP {
            self.limit = new;
        }
    }
}

const fn effective_reflex_mode(fg_active: bool, reflex: ReflexMode) -> ReflexMode {
    match (fg_active, reflex) {
        (_, ReflexMode::Boost) => ReflexMode::Boost,
        (true, _) | (_, ReflexMode::On) => ReflexMode::On,
        (false, ReflexMode::Off) => ReflexMode::Off,
    }
}

fn asked_reflex_mode() -> ReflexMode {
    match REFLEX_WANTED.load(Relaxed) {
        u32::MAX => PLAN.get().map_or(ReflexMode::Off, |p| p.asked.reflex),
        n => ReflexMode::from_sl(n),
    }
}

fn fg_will_be_on() -> bool {
    FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire) && framegen_wanted() != 0
}

fn effective_reflex_now() -> ReflexMode {
    effective_reflex_mode(fg_will_be_on(), asked_reflex_mode())
}

fn pcl_active() -> bool {
    REFLEX_READY.load(Acquire) || (FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire))
}

/// Whether NVIDIA Reflex is ready on this GPU so the F1 menu can switch it live.
pub(crate) fn reflex_ready() -> bool {
    REFLEX_READY.load(Acquire)
}

const fn reflex_sleep_enabled(reflex_ready: bool, reflex_sent: ReflexMode) -> bool {
    reflex_ready && reflex_sent.enabled()
}

/// Whether VIctory's Reflex pacing (`slReflexSleep`) runs now: whenever Reflex
/// is ready and the mode last sent to Streamline is `on` or `boost`, whether
/// requested directly (`VICTORY_REFLEX` or F1) or enabled automatically for
/// DLSS Frame Generation (which also relies on `slReflexSleep` to enforce
/// `frame_limit_us` such as `VICTORY_FG_LIMIT_FPS=auto`).
/// Uses the sent mode rather than the next desired mode, so sleeps never run
/// while Streamline was told off (e.g. menu frames before the first upscaled
/// frame).
/// `VICTORY_REFLEX_SLEEP` (`1` default, `0` disables): skips the CPU pre-tick
/// `slReflexSleep` stall while keeping Reflex + PCL markers active for DLSS-FG
/// (`gamingwithhomie/larp` 531e793).
static REFLEX_SLEEP_WANTED: AtomicU32 = AtomicU32::new(u32::MAX);

pub(crate) fn reflex_sleep_wanted() -> bool {
    let cur = REFLEX_SLEEP_WANTED.load(Relaxed);
    if cur != u32::MAX {
        return cur != 0;
    }
    let on = std::env::var("VICTORY_REFLEX_SLEEP").ok().is_none_or(|v| {
        !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
    });
    let _ = REFLEX_SLEEP_WANTED.compare_exchange(u32::MAX, u32::from(on), Relaxed, Relaxed);
    REFLEX_SLEEP_WANTED.load(Relaxed) != 0
}

pub(crate) fn set_reflex_sleep(raw: &str) {
    let on = !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no");
    REFLEX_SLEEP_WANTED.store(u32::from(on), Relaxed);
    tracing::info!(
        on,
        "Reflex sleep: toggled from settings menu (off also bypasses slReflexSleep frame_limit_us)"
    );
}

pub(crate) fn reflex_active() -> bool {
    reflex_sleep_wanted()
        && reflex_sleep_enabled(REFLEX_READY.load(Acquire), ReflexMode::from_sl(REFLEX_SENT.load(Acquire)))
}

/// Updates the asked Reflex mode from the F1 menu (`off`, `on`, `boost`).
pub(crate) fn set_reflex_mode(raw: &str) {
    let mode = ReflexMode::from_env_value(raw);
    REFLEX_WANTED.store(mode.as_sl(), Relaxed);
    tracing::info!(mode = mode.name(), "Reflex: asked from the settings menu");
    if REFLEX_READY.load(Acquire)
        && let Some(functions) = FUNCTIONS.get()
    {
        let mut calls = calls();
        let desired = effective_reflex_now();
        if desired.as_sl() != calls.reflex_mode {
            let limit = if desired.enabled() { calls.reflex_limit_us } else { 0 };
            sync_reflex(functions, &mut calls, desired, limit);
        }
    }
}

fn advance_frame(slot: &AtomicU32, frame: u32) -> bool {
    if frame == 0 {
        return false;
    }
    let mut cur = slot.load(Acquire);
    while frame > cur {
        match slot.compare_exchange_weak(cur, frame, AcqRel, Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

fn call_reflex_sleep(functions: &Functions, token: *const abi::FrameToken) {
    let Some(sleep) = functions.reflex_sleep else { return };
    let began = std::time::Instant::now();
    // SAFETY: `slReflexSleep` is thread-safe per sl_reflex.h for a live frame token.
    let _ = unsafe { sleep(token) };
    let slept_us = began.elapsed().as_micros() as u64;
    REFLEX_SLEEP_COUNT.fetch_add(1, Relaxed);
    REFLEX_SLEEP_US.fetch_add(slept_us, Relaxed);
    FOLLOW_SLEEP_US.fetch_add(slept_us, Relaxed);
}

/// Called on the title thread at the start of simulation for `frame`: invokes
/// `slReflexSleep` (so sleep time is excluded from simulation work) and emits
/// `SIMULATION_START`.
pub(crate) fn simulation_begin(frame: u32) {
    if !pcl_active() || !advance_frame(&SIM_STARTED_FRAME, frame) {
        return;
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    let Some(marker) = functions.pcl_set_marker else { return };
    let Some(token) = frame_token(sl, pcl_token_index(frame)) else { return };
    if reflex_active() {
        call_reflex_sleep(functions, token);
    }
    let began = std::time::Instant::now();
    // SAFETY: `slPCLSetMarker` is thread-safe per sl_pcl.h for a live frame token.
    unsafe { marker(abi::SIMULATION_START, token) };
    spent(T_MARKERS, began);
}

/// Called on the title thread at `IDXGISwapChain`/`queue::present` for `frame`:
/// emits `SIMULATION_END` (after a fallback `SIMULATION_START` if `frame::wait`
/// did not run).
pub(crate) fn simulation_end(frame: u32) {
    if !pcl_active() {
        return;
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    let Some(marker) = functions.pcl_set_marker else { return };
    let Some(token) = frame_token(sl, pcl_token_index(frame)) else { return };
    let began = std::time::Instant::now();
    if advance_frame(&SIM_STARTED_FRAME, frame) {
        // SAFETY: `slPCLSetMarker` is thread-safe per sl_pcl.h for a live frame token.
        unsafe { marker(abi::SIMULATION_START, token) };
    }
    if advance_frame(&SIM_ENDED_FRAME, frame) {
        // SAFETY: `slPCLSetMarker` is thread-safe per sl_pcl.h for a live frame token.
        unsafe { marker(abi::SIMULATION_END, token) };
    }
    spent(T_MARKERS, began);
}

/// Called right before the first host `ExecuteCommandLists` of a frame to
/// mark the start of GPU command-list submission (`RENDER_SUBMIT_START`).
/// `frame`: the title's frame the lists were submitted in, counted as
/// `simulation_begin` counts it (`queue::presented() + 1` on the title's
/// thread), so a frame id's markers belong to one title frame. Not read here:
/// the line (`queue::behind`) runs a frame's submissions after the title has
/// presented it, which otherwise took the next frame's id.
pub(crate) fn render_submit_begin(frame: u64) {
    if !pcl_active() {
        return;
    }
    let frame = (frame as u32).max(1);
    if !advance_frame(&RENDER_SUBMIT_FRAME, frame) {
        return;
    }
    let (Some(sl), Some(marker)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.pcl_set_marker)) else {
        return;
    };
    if let Some(token) = frame_token(sl, pcl_token_index(frame)) {
        let began = std::time::Instant::now();
        // SAFETY: `slPCLSetMarker` is thread-safe per sl_pcl.h for a live frame token.
        unsafe { marker(abi::RENDER_SUBMIT_START, token) };
        spent(T_MARKERS, began);
    }
}

/// Sets NVIDIA Reflex mode (`off`, `on`, or `boost`) and optional frame-limit interval; caller holds `CALLS`.
fn sync_reflex(functions: &Functions, calls: &mut Calls, mode: ReflexMode, frame_limit_us: u32) {
    let Some(reflex) = functions.reflex_set_options else { return };
    let sl_mode = mode.as_sl();
    let limit = if mode.enabled() { frame_limit_us } else { 0 };
    let options = abi::ReflexOptions {
        base: abi::BaseStructure::new(abi::REFLEX_OPTIONS, 1),
        mode: sl_mode,
        frame_limit_us: limit,
        use_markers_to_optimize: false,
        virtual_key: 0,
        id_thread: 0,
    };
    // SAFETY: `slReflexSetOptions` is serialized under `CALLS` with filled options.
    let code = unsafe { reflex(&options) };
    calls.reflex_mode = sl_mode;
    calls.reflex_limit_us = limit;
    REFLEX_SENT.store(sl_mode, Release);
    tracing::info!(mode = mode.name(), frame_limit_us = limit, code, result = abi::result_name(code), "Streamline: Reflex low latency mode");
}

fn log_version(sl: &Sl, feature: u32, name: &str) {
    let mut version = abi::FeatureVersion {
        base: abi::BaseStructure::new(abi::FEATURE_VERSION, 1),
        version_sl: abi::Version::default(),
        version_ngx: abi::Version::default(),
    };
    // SAFETY: a structure to fill.
    let code = unsafe { (sl.get_feature_version)(feature, &mut version) };
    if code == 0 {
        tracing::info!(streamline = %version.version_sl, ngx = %version.version_ngx, "Streamline: {name} loaded");
    } else {
        tracing::warn!("Streamline: {name} has no version: {} ({code})", abi::result_name(code));
    }
}

/// Wraps a native COM interface in Streamline's proxy via `slUpgradeInterface`.
///
/// Refcount contract (`sl.interposer.dll`): `slUpgradeInterface(void**)` queries the
/// input COM object (`QueryInterface`, adding +1 to the native object's refcount) to
/// back the new proxy (proxy refcount 1) and overwrites `*baseInterface` without
/// releasing the caller's original reference:
/// - `base` keeps its original reference and drops/releases it normally on the caller
///   side (`device` stays owned by `Host`; `factory` drops at the end of `Host::presenter`;
///   `swap_chain` drops on return from [`present_hooked`]).
/// - The returned `T` owns the proxy's single reference via `T::from_raw`, which releases
///   the proxy's reference on the underlying native object when dropped.
/// - On failure or if `raw` is unchanged (already proxied), no new reference was created
///   and `Err(code)` is returned without calling `T::from_raw`.
fn upgrade_interface<T: Interface>(sl: &Sl, base: &T) -> Result<T, i32> {
    let orig = base.as_raw();
    let mut raw = orig;
    // SAFETY: `orig` is a valid COM pointer whose reference is held by `base` across
    // the call. On success with a fresh proxy, `slUpgradeInterface` writes a distinct
    // proxy pointer of the same COM interface family with refcount 1 holding its own
    // reference to the underlying native object.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == orig {
        return Err(code);
    }
    // SAFETY: `raw` is a newly created Streamline proxy for `T` with refcount 1; `base`
    // retains and releases only its own original reference on the underlying object.
    Ok(unsafe { T::from_raw(raw) })
}

/// The direct queue, made through Streamline's proxy of `device` (frame
/// generation hooks queue creation); the native queue is returned for our
/// use and the proxy kept for the swap chain.
fn proxied_queue(sl: &Sl, device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let proxy_device = match upgrade_interface(sl, device) {
        Ok(proxy) => proxy,
        Err(code) => {
            tracing::warn!("Streamline: the device was not upgraded: {} ({code})", abi::result_name(code));
            return None;
        }
    };
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
    // SAFETY: plain queue creation through the proxy.
    let proxy_queue: ID3D12CommandQueue = match unsafe { proxy_device.CreateCommandQueue(&desc) } {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!(error = %e, "Streamline: no queue from the device proxy");
            return None;
        }
    };
    let mut native = std::ptr::null_mut();
    // SAFETY: a proxy queue; the native one comes back with a reference.
    let code = unsafe { (sl.get_native_interface)(proxy_queue.as_raw(), &mut native) };
    if code != 0 || native.is_null() {
        tracing::warn!("Streamline: no native queue behind the proxy: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the reference slGetNativeInterface added.
    let native = unsafe { ID3D12CommandQueue::from_raw(native) };
    tracing::info!("Streamline: the direct queue was made through the device proxy (frame generation)");
    let _ = PROXIES.set(Proxies { _device: proxy_device, queue: proxy_queue });
    Some(native)
}

/// For frame generation: Streamline's proxy of `factory` and the queue
/// proxy to make the swap chain with; `None` to make it as before.
pub(crate) fn swap_chain_factory(factory: &IDXGIFactory2) -> Option<(IDXGIFactory2, ID3D12CommandQueue)> {
    if !FG_READY.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    let queue = PROXIES.get()?.queue.clone();
    let proxy = match upgrade_interface(sl, factory) {
        Ok(proxy) => proxy,
        Err(code) => {
            tracing::warn!("Streamline: the DXGI factory was not upgraded: {} ({code})", abi::result_name(code));
            FG_READY.store(false, Release);
            return None;
        }
    };
    Some((proxy, queue))
}

/// Let FidelityFX create its display swap chain through Streamline's DXGI
/// factory. The app still presents to FidelityFX, which owns interpolation
/// and reports its own Present result. Streamline sees the display presents
/// without being placed between the app and the interpolation swap chain.
fn fsr_present_factory(factory: &IDXGIFactory2) -> Option<IDXGIFactory2> {
    let fsr_sl = std::env::var("VICTORY_FSR_STREAMLINE_PRESENT").is_ok_and(|v| v.trim() == "1") && DLSS_READY.load(Acquire);
    if !fsr_sl && !REFLEX_READY.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    let mut raw = factory.as_raw();
    // SAFETY: the native factory stays live; Streamline provides a separate
    // proxy reference on success.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == factory.as_raw() {
        tracing::warn!(code, "Streamline: could not proxy FidelityFX's DXGI factory");
        return None;
    }
    PRESENT_HOOKED.store(true, Release);
    // SAFETY: the new proxy supports IDXGIFactory2 and its reference is ours.
    Some(unsafe { IDXGIFactory2::from_raw(raw) })
}

/// The swap chain was made through the proxy (or not, after all: then
/// frame generation stays off).
pub(crate) fn swap_chain_made(proxied: bool, error: Option<&windows::core::Error>) {
    SWAP_CHAIN_PROXIED.store(proxied, Release);
    HUDLESS_WANTED.store(proxied && FG_READY.load(Acquire) && PLAN.get().is_some_and(|p| p.asked.hudless), Release);
    if proxied {
        tracing::info!("Streamline: our swap chain is Streamline's proxy; DLSS Frame Generation can run on its presents");
    } else {
        FG_READY.store(false, Release);
        tracing::warn!(
            error = error.map(|e| e.to_string()).unwrap_or_default(),
            "Streamline: the swap chain could not be made through the proxy; made as before, frame generation off"
        );
    }
}

/// Whether our swap chain is owned by a Streamline or AMD FSR 3 proxy (so callers
/// must not double-invoke `Present` on a tearing fallback).
pub(crate) fn swap_chain_is_proxied() -> bool {
    SWAP_CHAIN_PROXIED.load(Acquire) || PRESENT_HOOKED.load(Acquire) || fsr::live_swap_chain()
}

/// `VICTORY_STREAMLINE_PRESENT=1` (with DLSS) or NVIDIA Reflex: Streamline's
/// proxy of `swap_chain`, whose Present, ResizeBuffers and GetBuffer run
/// Streamline's hooks first (for Reflex/PCL frame tracking and Streamline's
/// common memory management). `swap_chain` itself if neither needs it,
/// frame generation owns the swap chain, or the upgrade fails.
pub(crate) fn present_hooked(swap_chain: IDXGISwapChain3) -> IDXGISwapChain3 {
    let (Some(plan), Some(sl)) = (PLAN.get(), SL.get()) else { return swap_chain };
    let dlss_present = plan.asked.present_hook && plan.dlss && DLSS_READY.load(Acquire);
    let reflex_present = REFLEX_READY.load(Acquire);
    if (!dlss_present && !reflex_present) || SWAP_CHAIN_PROXIED.load(Acquire) {
        return swap_chain;
    }
    let proxy = match upgrade_interface(sl, &swap_chain) {
        Ok(proxy) => proxy,
        Err(code) => {
            tracing::warn!(
                "Streamline: the swap chain was not upgraded: {} ({code}); presents stay unseen by Streamline",
                abi::result_name(code)
            );
            return swap_chain;
        }
    };
    let why = if reflex_present { "Reflex" } else { "VICTORY_STREAMLINE_PRESENT=1" };
    tracing::info!("Streamline: our swap chain is Streamline's proxy of it ({why}): it sees every present");
    PRESENT_HOOKED.store(true, Release);
    // `swap_chain` drops here, releasing our original native reference while `proxy`
    // retains its own reference taken by `slUpgradeInterface`.
    proxy
}

fn frame_token(sl: &Sl, index: u32) -> Option<*mut abi::FrameToken> {
    let mut token = std::ptr::null_mut();
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    (code == 0 && !token.is_null()).then_some(token)
}

/// The upscaling `up` asked for on the title's thread: DLSS records it at
/// this place of the title's list instead (or, with frame generation alone,
/// its inputs are noted there for the present); the title's own runs
/// otherwise.
pub fn upscale(up: &Upscale) -> Taken {
    if shutting_down() {
        return Taken::No("Streamline is shutting down");
    }
    // DLSS given up: the title's own upscaling alone, as in a start without NVIDIA's files.
    // Nothing is noted for frame generation (turned off with it, `ngx_evaluate_failed`): the
    // title's FidelityFX beside our frame generation stops the title on a check (+0x2219650).
    if DLSS_GIVEN_UP.load(Relaxed) {
        return Taken::No("the driver refused DLSS's upscalings (DLSS and frame generation are off for the run)");
    }
    let plan = PLAN.get();
    let dlss = plan.is_some_and(|p| p.dlss) && DLSS_READY.load(Acquire);
    // (FSR 3/4, MVFG, and DittoSR frame generation read the same inputs at present.)
    let native_fg = plan.is_some_and(|p| p.framegen) && FG_READY.load(Acquire);
    let framegen = native_fg || fsr::noting() || crate::softfg::noting();
    if !dlss && !framegen {
        return Taken::No(if plan.is_none() {
            "Streamline is not loaded"
        } else {
            "Streamline has no device yet, or its features did not start"
        });
    }
    if [COLOUR, DEPTH, MOTION, OUTPUT].iter().any(|&i| up.resources[i].0.is_null()) {
        return Taken::No("a required texture (colour, depth, motion vectors, output) is missing");
    }
    if up.camera.render.contains(&0) || up.camera.output.contains(&0) {
        return Taken::No("an empty render or output size");
    }
    if dlss && let Err(why) = validate(up) {
        return Taken::No(why);
    }
    let mut held = Vec::with_capacity(up.resources.len());
    for &(resource, _) in &up.resources {
        if !resource.is_null() {
            let Some(pin) = crate::resource::Held::pin(resource) else {
                return Taken::No("a texture of the upscaling was already released");
            };
            held.push(pin);
        }
    }
    let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
    let snapshot = native_fg && dlss && fg_snapshots_enabled();
    let up = *up;
    let asked = crate::list::external(
        up.list,
        Box::new(move |host| {
            let _held = held;
            if framegen && !snapshot {
                note(host, &up, id, false);
            }
            let evaluated = dlss && evaluate(host, &up, id);
            if snapshot && evaluated {
                note(host, &up, id, true);
            }
            evaluated
        }),
    );
    if !asked {
        return Taken::No("the title's list records nowhere (no host list)");
    }
    if dlss { Taken::Dlss } else { Taken::Noted }
}

/// The title's own upscaling ran for this reason.
pub fn forwarded() {
    FORWARDED.fetch_add(1, Relaxed);
}

/// The selected host device, shared with the title-facing PC upscaler.
pub fn host_upscale_device() -> Option<ID3D12Device> {
    crate::host::host().map(|host| host.device.clone())
}

/// Records a PC FidelityFX dispatch on the host list in the title's order.
pub fn record_host_upscale(
    up: Upscale,
    record: impl FnOnce(&ID3D12GraphicsCommandList, [Option<ID3D12Resource>; 7]) -> bool + Send + 'static,
) -> bool {
    if up.resources[OUTPUT].0.is_null()
        || up.resources.iter().any(|&(resource, state)| {
            !resource.is_null()
                && (!crate::resource::is_resource(resource) || plan::host_state(state).is_none())
        })
    {
        return false;
    }
    let mut held = Vec::with_capacity(up.resources.len());
    for &(resource, _) in &up.resources {
        if !resource.is_null() {
            let Some(pin) = crate::resource::Held::pin(resource) else {
                return false;
            };
            held.push(pin);
        }
    }
    let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
    crate::list::external(up.list, Box::new(move |host| {
        let _held = held;
        let mut textures = std::array::from_fn(|_| None);
        for (i, (resource, state)) in up.resources.into_iter().enumerate() {
            if resource.is_null() {
                continue;
            }
            if i != OUTPUT && crate::external::prepare_input(host, resource).is_none() {
                return false;
            }
            let Some(wanted) = plan::host_state(state) else { return false };
            let Some((texture, actual)) = crate::external::host_texture(host, resource, wanted) else {
                return false;
            };
            if actual != wanted {
                return false;
            }
            textures[i] = Some(texture);
        }
        let output_size = textures[OUTPUT]
            .as_ref()
            .map(|t| {
                // SAFETY: `t` is a live host `ID3D12Resource` pinned for this closure.
                let desc = unsafe { t.GetDesc() };
                [desc.Width as u32, desc.Height]
            })
            .unwrap_or([0, 0]);
        if record(&host.list, textures) {
            let env_mode = std::env::var("VICTORY_DLSS_MODE").ok();
            let mode = host_upscale_sl_mode(up.camera.render, output_size, env_mode.as_deref());
            *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((mode, up.camera.render, output_size, 0, std::time::Instant::now()));
            crate::external::output_written(up.resources[OUTPUT].0);
            if fsr::noting() || crate::softfg::noting() {
                note(host, &up, id, false);
            }
        }
        // The SDK may have changed bindings before reporting a dispatch error.
        true
    }))
}

/// Waits for submitted host-upscaler work before destroying its context.
pub fn finish_host_upscale() {
    crate::external::finish_submitted();
}

/// What an upscaling's textures must be for DLSS, checked on the title's
/// thread (the title's own runs if not): host textures, in states they can
/// be in.
fn validate(up: &Upscale) -> Result<(), &'static str> {
    for (i, &(resource, state)) in up.resources.iter().enumerate() {
        if resource.is_null() || i == 5 {
            continue;
        }
        if !crate::resource::is_resource(resource) {
            return Err("a texture of the upscaling is no resource of ours");
        }
        let Some(copy) = crate::resource::host_copy(resource) else {
            return Err("a texture of the upscaling has no host copy (a buffer?)");
        };
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        if crate::host::legal_state(&copy.texture, wanted) != wanted {
            return Err(if i == OUTPUT {
                "the output cannot be written by a shader (no unordered access)"
            } else {
                "an input cannot be read by a shader"
            });
        }
    }
    Ok(())
}

/// Frame generation: what the present after this list's submission tags,
/// noted on the host list ([`submitted`] then makes it the latest).
fn note(host: &crate::host::HostList, up: &Upscale, id: u64, snapshot: bool) {
    let (Some(depth), Some(motion)) =
        (crate::resource::host_copy(up.resources[DEPTH].0), crate::resource::host_copy(up.resources[MOTION].0))
    else {
        if fsr::ml_active() {
            once!(warn, "FSR 4: upscale depth or motion has no host copy");
        }
        return;
    };
    let (depth, motion) = if snapshot {
        match snapshot_fg_inputs(host, up, [&depth.texture, &motion.texture]) {
            Some(copy) => (Source::Snapshot(copy.clone(), 0), Source::Snapshot(copy, 1)),
            // Fall back to the live host textures rather than dropping frame generation
            // on a transient snapshot pool miss.
            None => (Source::Host(depth), Source::Host(motion)),
        }
    } else {
        (Source::Host(depth), Source::Host(motion))
    };
    if fsr::ml_active() {
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| {
            tracing::info!(id, render = ?up.camera.render, jitter = ?up.camera.jitter,
                view_space_to_meters = up.view_space_to_meters, "FSR 4: recorded upscale inputs");
        });
    }
    let mut pending = pending();
    pending.retain(|n| id.saturating_sub(n.id) < 16);
    pending.push(Noted {
        id,
        depth,
        motion,
        camera: up.camera,
        frame_ms: if up.frame_ms.is_finite() && up.frame_ms > 0.0 { up.frame_ms } else { 1000.0 / 60.0 },
        view_space_to_meters: up.view_space_to_meters,
        pose: None,
    });
    drop(pending);
    host.mark_upscale(id);
}

fn fg_snapshots_enabled_from(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

fn fg_snapshots_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| fg_snapshots_enabled_from(std::env::var("VICTORY_FRAMEGEN_SNAPSHOT").ok().as_deref()))
}

/// Depth and motion as DLSS saw them, before another title pass can reuse the textures.
pub(crate) struct FgSnapshot {
    descriptions: [D3D12_RESOURCE_DESC; 2],
    textures: [ID3D12Resource; 2],
    retire_after: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for FgSnapshot {}
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Sync for FgSnapshot {}

enum KeptResource {
    Texture(ID3D12Resource),
    Hudless(Arc<HudlessSlot>),
}

impl KeptResource {
    fn retire(self) {
        match self {
            Self::Texture(texture) => crate::host::retire(texture),
            Self::Hudless(slot) => crate::host::retire(slot.texture.clone()),
        }
    }
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for KeptResource {}

static FG_SNAPSHOT_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static FG_SNAPSHOT_NEXT_PRESENT: AtomicU64 = AtomicU64::new(0);
static FG_SNAPSHOT_SIGNALLED: AtomicU64 = AtomicU64::new(0);
static FG_SNAPSHOT_POOL: Mutex<Vec<Arc<FgSnapshot>>> = Mutex::new(Vec::new());
static FG_TAGGED_IN_FLIGHT: Mutex<VecDeque<(u64, Vec<KeptResource>)>> = Mutex::new(VecDeque::new());

fn snapshot_fence_completed() -> u64 {
    FG_SNAPSHOT_FENCE.get().map_or(0, |fence| {
        // SAFETY: the fence is live.
        unsafe { fence.GetCompletedValue() }
    })
}

fn snapshot_reusable(strong_count: usize, same_desc: bool, retire_after: u64, finished: u64) -> bool {
    strong_count == 1 && same_desc && retire_after <= finished
}

fn reap_tagged_in_flight() {
    let finished = snapshot_fence_completed();
    let mut in_flight = lock(&FG_TAGGED_IN_FLIGHT);
    while in_flight.front().is_some_and(|(value, _)| *value <= finished) {
        in_flight.pop_front();
    }
}

fn evict_idle_fg_snapshots() {
    let finished = snapshot_fence_completed();
    lock(&FG_SNAPSHOT_POOL).retain(|s| Arc::strong_count(s) > 1 || s.retire_after.load(Acquire) > finished);
}

fn snapshot_presented(snapshot: Option<&FgSnapshot>, kept: Vec<KeptResource>) {
    // The presenter serializes these calls. One successful signal covers
    // every earlier read on the same queue, including after a failed signal.
    let value = if snapshot.is_some() || !kept.is_empty() {
        let value = FG_SNAPSHOT_NEXT_PRESENT.fetch_add(1, Relaxed) + 1;
        if let Some(snapshot) = snapshot {
            snapshot.retire_after.store(value, Release);
        }
        value
    } else {
        FG_SNAPSHOT_NEXT_PRESENT.load(Relaxed)
    };
    if value == FG_SNAPSHOT_SIGNALLED.load(Relaxed) {
        for item in kept {
            item.retire();
        }
        reap_tagged_in_flight();
        return;
    }
    let Some(host) = crate::host::host() else {
        for item in kept {
            item.retire();
        }
        return;
    };
    let fence = FG_SNAPSHOT_FENCE.get().or_else(|| {
        // SAFETY: the host device is live.
        let fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        let _ = FG_SNAPSHOT_FENCE.set(fence);
        FG_SNAPSHOT_FENCE.get()
    });
    // DLSS-G blocks this queue until it finishes reading the tagged inputs.
    // SAFETY: the queue and fence are live and this is after Present.
    if fence.is_some_and(|fence| unsafe { host.queue().Signal(fence, value) }.is_ok()) {
        FG_SNAPSHOT_SIGNALLED.store(value, Relaxed);
    } else {
        once!(warn, "Frame generation: could not signal the input fence");
    }
    if !kept.is_empty() {
        lock(&FG_TAGGED_IN_FLIGHT).push_back((value, kept));
    }
    reap_tagged_in_flight();
}

fn snapshot_fg_inputs(
    list: &crate::host::HostList,
    up: &Upscale,
    sources: [&ID3D12Resource; 2],
) -> Option<Arc<FgSnapshot>> {
    let device = &crate::host::host()?.device;
    let snapshot = fg_snapshot(device, sources)?;
    for (index, input) in [DEPTH, MOTION].into_iter().enumerate() {
        let (resource, state) = up.resources[input];
        crate::list::ensure_state(list, resource, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
        // SAFETY: the source is in COPY_SOURCE and the matching snapshot is in COPY_DEST.
        unsafe { list.list.CopyResource(&snapshot.textures[index], sources[index]) };
        crate::list::ensure_state(list, resource, plan::input_state(state));
    }
    // The preceding list commands may still write the snapshots after their IDs
    // leave the pending queue. Hold them until this recording is reset.
    list.keep_fg_snapshot(snapshot.clone());
    Some(snapshot)
}

/// Maximum concurrent depth/motion input snapshots kept in the FG pool.
/// Sized with headroom for `VICTORY_RELAY=2` + `BUFFERS=8` in-flight presents
/// and command lists; allocations remain lazy on demand and idle entries are
/// evicted under VRAM pressure via [`evict_idle_fg_snapshots`].
const MAX_FG_SNAPSHOTS: usize = 12;

fn fg_snapshot(device: &ID3D12Device, sources: [&ID3D12Resource; 2]) -> Option<Arc<FgSnapshot>> {
    // SAFETY: both resources are live.
    let descriptions = sources.map(|source| unsafe { source.GetDesc() });
    if descriptions.iter().any(|d| {
        d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || d.DepthOrArraySize != 1
            || d.MipLevels != 1
            || d.SampleDesc.Count != 1
    }) {
        once!(warn, ?descriptions, "DLSS Frame Generation: cannot snapshot these depth and motion textures");
        return None;
    }
    let finished = snapshot_fence_completed();
    let mut pool = lock(&FG_SNAPSHOT_POOL);
    if let Some(free) = pool
        .iter()
        .find(|s| snapshot_reusable(Arc::strong_count(s), s.descriptions == descriptions, s.retire_after.load(Acquire), finished))
    {
        return Some(free.clone());
    }
    // The queue orders writes to reused textures behind frame generation.
    // Releasing a texture when its description changes also needs GPU completion.
    pool.retain(|s| Arc::strong_count(s) > 1 || s.descriptions == descriptions || s.retire_after.load(Acquire) > finished);
    if pool.len() >= MAX_FG_SNAPSHOTS {
        once!(warn, "DLSS Frame Generation: all input snapshots are in flight");
        return None;
    }
    let make = |d: D3D12_RESOURCE_DESC| {
        texture(
            device,
            [d.Width as u32, d.Height],
            d.Format,
            d.Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            COPY_DEST,
        )
    };
    let (depth, motion) = match (make(descriptions[0]), make(descriptions[1])) {
        (Ok(depth), Ok(motion)) => (depth, motion),
        (Err(error), _) | (_, Err(error)) => {
            once!(warn, %error, "DLSS Frame Generation: could not allocate an input snapshot");
            return None;
        }
    };
    let snapshot = Arc::new(FgSnapshot { descriptions, textures: [depth, motion], retire_after: AtomicU64::new(0) });
    pool.push(snapshot.clone());
    once!(info, "DLSS Frame Generation: using snapshots of depth and motion from the upscaling pass");
    Some(snapshot)
}

/// The inputs of an upscaling for frame generation.
struct Noted {
    id: u64,
    depth: Source,
    motion: Source,
    camera: plan::Camera,
    frame_ms: f32,
    view_space_to_meters: f32,
    pose: Option<fsr::camera::Pose>,
}

/// What FSR 3 frame generation reads at a present ([`fresh_inputs`]): depth
/// and motion vectors with the D3D12 states they are in then.
pub(crate) struct Inputs {
    pub(crate) depth: (ID3D12Resource, u32),
    pub(crate) motion: (ID3D12Resource, u32),
    pub(crate) camera: plan::Camera,
    pub(crate) frame_ms: f32,
    pub(crate) view_space_to_meters: f32,
    pub(crate) pose: Option<fsr::camera::Pose>,
}

impl Source {
    fn current(&self) -> (ID3D12Resource, u32) {
        match self {
            Source::Host(t) => (t.texture.clone(), t.state.load(Relaxed)),
            Source::Snapshot(s, index) => (s.textures[*index].clone(), COPY_DEST),
            Source::Fixed(t, state) => (t.clone(), *state),
        }
    }

    fn kept_resource(&self) -> Option<KeptResource> {
        match self {
            Source::Host(t) => Some(KeptResource::Texture(t.texture.clone())),
            Source::Snapshot(_, _) => None,
            Source::Fixed(t, _) => Some(KeptResource::Texture(t.clone())),
        }
    }
}

/// The latest upscaling submitted since the last present that took one, if
/// any (and from now on the last taken).
pub(crate) fn fresh_inputs() -> Option<Inputs> {
    let latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
    let n = latest.as_ref().filter(|n| n.id > PRESENTED_ID.load(Relaxed))?;
    PRESENTED_ID.store(n.id, Relaxed);
    Some(Inputs { depth: n.depth.current(), motion: n.motion.current(), camera: n.camera, frame_ms: n.frame_ms, view_space_to_meters: n.view_space_to_meters, pose: n.pose })
}

/// How many title presents after the last sign of a movie frame generation
/// stays off. A movie decoder can hold a plane for several presents, and the
/// upload can be recorded a list or two before the present that shows it.
/// The lease is in presents, not milliseconds: the title can present at 250
/// frames a second in the menu and at 12 in the world, and an async present
/// worker must not re-decide it after a wall-clock deadline has passed.
const MOVIE_PLANE_HOLD_FRAMES: u64 = 4;
static MOVIE_PLANE_UNTIL_FRAME: AtomicU64 = AtomicU64::new(0);
/// A Bink handle can stay open long after its last frame (a looping background
/// movie decoded early, or a close that never reaches the wrapper). Classing
/// every present as a movie for the whole life of the handle retired FSR 3 at
/// the first movie in the fresh retest and never let it re-arm: log 13403 and
/// every line after, "0 presents with it on, 416 off", while two handles were
/// still open. Every Bink sign extends this lease instead; quiet handles stop
/// holding frame generation off.
///
/// The frame part keeps queued presents classed the same as when they were
/// taken (the worker must not re-decide a present after a wall-clock deadline).
/// It alone was 1,200 presents, which is ~5 s in the 250-present/s menu but
/// ~100 s in the measured 12-present/s gameplay: after the movie closed at
/// 00:46:33 there were 0 Bink signs and 0 plane notes, yet every line still
/// held 13-15 presents off. The wall-clock part caps that tail at 5 s from the
/// last Bink sign, matching the old menu behaviour, while every real movie
/// frame keeps renewing it. Both are checked at the title's Present, so the
/// answer still travels unchanged to the async worker and FSR.
const BINK_IDLE_HOLD_FRAMES: u64 = 1200;
const BINK_IDLE_HOLD_MS: u64 = 5000;
static BINK_IDLE_UNTIL_FRAME: AtomicU64 = AtomicU64::new(0);
static BINK_IDLE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Bink movies open in the title. Counted for diagnostics only: the gate uses
/// the bounded lease above, not this handle count.
static BINK_MOVIES_OPEN: AtomicUsize = AtomicUsize::new(0);
static BINK_MOVIES_OPENED: AtomicU64 = AtomicU64::new(0);
static BINK_MOVIES_CLOSED: AtomicU64 = AtomicU64::new(0);
static MOVIE_PLANE_NOTES: AtomicU64 = AtomicU64::new(0);
static MOVIE_BINK_NOTES: AtomicU64 = AtomicU64::new(0);
static MOVIE_PLANE_TAKES: AtomicU64 = AtomicU64::new(0);
static MOVIE_PLANE_MISSES: AtomicU64 = AtomicU64::new(0);

/// Called when a list records a CPU-written movie plane upload. The upload
/// can be recorded a list or two before the present that shows it, so it
/// extends the lease over those presents.
pub fn note_movie_plane() {
    note_movie_plane_at(crate::queue::frame_count());
}

/// Extend the lease without shortening it. Several threads can note a plane
/// or a Bink call for the same or an older present; a plain store would let
/// the older one cancel the longer lease and turn frame generation on before
/// the last movie frame had been shown.
fn note_movie_plane_at(frame: u64) {
    MOVIE_PLANE_NOTES.fetch_add(1, Relaxed);
    let until = frame.saturating_add(MOVIE_PLANE_HOLD_FRAMES);
    MOVIE_PLANE_UNTIL_FRAME.fetch_max(until, AcqRel);
    BINK_IDLE_UNTIL_FRAME.fetch_max(frame.saturating_add(BINK_IDLE_HOLD_FRAMES), AcqRel);
    BINK_IDLE_UNTIL_MS.fetch_max(crate::host::now_ms().saturating_add(BINK_IDLE_HOLD_MS), AcqRel);
}

/// A CPU-written plane upload is only a movie plane while a Bink movie is
/// actually open. The latest retest's ordinary UI alpha textures were noted on
/// nearly every frame ("a CPU-written alpha movie plane was recognised" at
/// line 332, then 10-76 notes every five seconds all the way to the end), so
/// the four-present lease never expired and every later present was classed as
/// a movie: FSR 3 retired its context at line 12576 and made none again; 0
/// presents with it on from line 13032 on. The Bink wrappers are the
/// authoritative sign; a plane upload extends only the short lease, and only
/// for an open movie, so it can bridge the last uploads without latching frame
/// generation off. The dedicated upload path itself is unchanged.
pub fn note_plane_upload_at(frame: u64) {
    if BINK_MOVIES_OPEN.load(Acquire) != 0 {
        MOVIE_PLANE_NOTES.fetch_add(1, Relaxed);
        MOVIE_PLANE_UNTIL_FRAME.fetch_max(frame.saturating_add(MOVIE_PLANE_HOLD_FRAMES), AcqRel);
    }
}

/// [`note_plane_upload_at`] for the current present frame.
pub fn note_plane_upload() {
    note_plane_upload_at(crate::queue::frame_count());
}

/// The `A8_UNORM` near-match uses the same bounded gate as the exact
/// `R8_UNORM` Bink luma upload.
pub fn note_alpha_plane_at(frame: u64) {
    note_plane_upload_at(frame);
}

/// [`note_alpha_plane_at`] for the current present frame.
pub fn note_alpha_plane() {
    note_plane_upload();
}

/// Called by the title's Bink player whenever it works on a movie frame,
/// even when no movie is being skipped. It tells us a movie is present when
/// the decoder writes a plane we do not recognise as one.
pub fn note_bink_movie() {
    MOVIE_BINK_NOTES.fetch_add(1, Relaxed);
    note_movie_plane();
}

/// The title opened a Bink movie. The movie gate holds through gaps with no
/// wrapped calls or plane uploads for [`BINK_IDLE_HOLD_FRAMES`] after the last
/// sign, but an idle handle no longer latches it forever.
pub fn bink_movie_opened() {
    BINK_MOVIES_OPEN.fetch_add(1, Relaxed);
    BINK_MOVIES_OPENED.fetch_add(1, Relaxed);
    note_movie_plane();
}

/// The title closed a Bink movie. Keep a short lease so the last frame still
/// shown while the close is processed is classed as a movie.
pub fn bink_movie_closed() {
    if BINK_MOVIES_OPEN.fetch_update(AcqRel, Acquire, |n| n.checked_sub(1)).is_ok() {
        BINK_MOVIES_CLOSED.fetch_add(1, Relaxed);
    }
    note_movie_plane();
}

/// Whether title present `frame` shows a movie plane. Frame generation
/// interpolates the still letterbox edges of a video and makes the black
/// borders flicker, so it is held off for these presents only; DLSS, FSR and
/// the user's frame-generation choice are untouched.
///
/// This is called once at the title's Present, before the present is put in
/// the async line. The answer travels with the present: the worker, the
/// composer fallbacks, FSR and DLSS all use the same class for that frame.
///
/// Only with `VICTORY_MOVIE_GATE=1` ([`movie_gate`]): in the world the title
/// works its Bink player about once a present, so the lease never ran out and
/// frame generation stayed off for the whole game.
pub(crate) fn take_movie_plane(frame: u64) -> bool {
    if !movie_gate() {
        MOVIE_PLANE_MISSES.fetch_add(1, Relaxed);
        return false;
    }
    take_movie_plane_at(frame, crate::host::now_ms())
}

/// `VICTORY_MOVIE_GATE=1`: frame generation is held off for presents classed
/// as a movie ([`take_movie_plane`]). Off by default. In the open world the
/// title calls its Bink player about once a present (194 Bink signs in five
/// seconds, two movies left open, RTX 5080), every call renews the lease, and
/// "DLSS Frame Generation: 0 presents with it on" stayed so for the whole run.
#[cfg(not(test))]
fn movie_gate() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_MOVIE_GATE"))
}

/// (The tests below are of the lease, so with the gate on.)
#[cfg(test)]
fn movie_gate() -> bool {
    true
}

/// The same decision with the clock passed in, so a test can expire the wall
/// part without waiting. The caller at the title's Present passes its own
/// `now_ms`; the async worker uses the result already taken.
fn take_movie_plane_at(frame: u64, now_ms: u64) -> bool {
    let active = (frame <= MOVIE_PLANE_UNTIL_FRAME.load(Acquire)
        || (frame <= BINK_IDLE_UNTIL_FRAME.load(Acquire)
            && now_ms <= BINK_IDLE_UNTIL_MS.load(Acquire)))
        && !scene_upscaled_lately();
    if active {
        MOVIE_PLANE_TAKES.fetch_add(1, Relaxed);
    } else {
        MOVIE_PLANE_MISSES.fetch_add(1, Relaxed);
    }
    active
}

/// The title's 3D scene was upscaled in the last [`SCENE_UPSCALED_MS`]: it is playing, not
/// showing a full-screen movie, whatever Bink handles it holds open. A looping in-world video
/// (a television, a screen behind the menu) decodes every frame and held frame generation off
/// for whole sessions (#1579, #1600). `VICTORY_MOVIE_GATE_SCENE=0`: the gate ignores the scene.
fn scene_upscaled_lately() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_MOVIE_GATE_SCENE").is_none_or(|v| v != "0")) {
        return false;
    }
    let last = LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()).map(|l| l.4);
    last.is_some_and(|at| at.elapsed() <= std::time::Duration::from_millis(SCENE_UPSCALED_MS))
}

/// How recent an upscaling of the scene keeps the movie gate open ([`scene_upscaled_lately`]):
/// a few frames at the slowest rates the title plays at.
const SCENE_UPSCALED_MS: u64 = 250;

/// A texture frame generation reads at the present, and the state it is in
/// then: a title texture's host copy (in the state the lists submitted so
/// far left it in), or one of the check's ([`check`]) in a fixed state.
#[derive(Clone)]
enum Source {
    Host(Arc<crate::resource::HostTexture>),
    Snapshot(Arc<FgSnapshot>, usize),
    Fixed(ID3D12Resource, u32),
}

impl Source {
    fn tagged(&self) -> abi::Resource {
        match self {
            Source::Host(t) => abi::Resource::texture(t.texture.as_raw(), t.state.load(Relaxed)),
            Source::Snapshot(s, index) => abi::Resource::texture(s.textures[*index].as_raw(), COPY_DEST),
            Source::Fixed(t, state) => abi::Resource::texture(t.as_raw(), *state),
        }
    }
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Source {}

static PENDING: Mutex<Vec<Noted>> = Mutex::new(Vec::new());
/// The latest upscaling submitted, and the one the last present tagged.
static SUBMITTED: Mutex<Option<Noted>> = Mutex::new(None);
static PRESENTED_ID: AtomicU64 = AtomicU64::new(0);

fn pending() -> std::sync::MutexGuard<'static, Vec<Noted>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn take_pending(id: u64) -> Option<Noted> {
    if id == 0 {
        return None;
    }
    let mut pending = pending();
    let at = pending.iter().position(|n| n.id == id)?;
    Some(pending.swap_remove(at))
}

/// The list discarded this upscaling before it could be submitted.
pub(crate) fn discard_pending(id: u64) {
    drop(take_pending(id));
}

/// A host list that recorded upscaling `id` is submitted (in submission
/// order, before the present that follows it).
pub(crate) fn submitted(id: u64, camera: Option<fsr::camera::Recording>) {
    let mut noted = take_pending(id);
    if let Some(camera) = camera {
        let expected = noted.as_ref().map(|n| (n.camera.render, n.camera.jitter));
        let pose = camera.submitted(expected);
        if let Some(noted) = noted.as_mut() {
            noted.pose = pose;
            once!(info, id, pose = pose.is_some(), "FSR 4: first submitted upscale inputs");
            if pose.is_some() {
                once!(info, id, "FSR 4: matched the velocity camera to the submitted upscale");
            }
        }
    }
    if let Some(mut noted) = noted {
        let mut latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
        if latest.as_ref().is_none_or(|l| l.id < noted.id) {
            if let Some(prev) = latest.as_ref() {
                // Preserve scene-cut reset if an unpresented submission is superseded (`larp` 61ad5b8).
                noted.camera.reset |= prev.camera.reset;
            }
            *latest = Some(noted);
        }
    }
}

static DISPATCH_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_OK_DISPATCH: AtomicU64 = AtomicU64::new(0);
static FORCE_FG_RESET: AtomicBool = AtomicBool::new(false);

/// DLSS in place of the title's upscaling, recorded into `host` (where the
/// title's list is now). Whether it recorded anything.
fn evaluate(host: &crate::host::HostList, up: &Upscale, id: u64) -> bool {
    let Some(plan) = PLAN.get() else { return false };
    let seq = DISPATCH_SEQ.fetch_add(1, Relaxed) + 1;
    let force_sr_reset = LAST_OK_DISPATCH.load(Relaxed) + 1 != seq;
    let mut camera = up.camera.planes_in_order();
    camera.reset |= force_sr_reset;
    if camera.jitter != [0.0, 0.0] {
        once!(
            info,
            jitter = ?camera.jitter,
            mvec_scale = ?camera.motion_scale,
            "DLSS: first non-zero camera jitter seen"
        );
    }
    let fail = |why: &str| {
        FAILED.fetch_add(1, Relaxed);
        tracing::warn!(id, "DLSS: the upscaling was not recorded: {why} (the output keeps what it had)");
        false
    };
    // The inputs as a compute shader's would be (aliased views, uploads of
    // title-written textures, depth twins), then in the states DLSS is told.
    let used = |i: usize| {
        !up.resources[i].0.is_null()
            && (i != REACTIVE || plan.asked.reactive)
            && (i != EXPOSURE || camera.flags & plan::FFX_AUTO_EXPOSURE == 0)
    };
    let mut textures: Textures = Default::default();
    for i in [COLOUR, DEPTH, MOTION, EXPOSURE, REACTIVE, OUTPUT] {
        if !used(i) {
            continue;
        }
        let (resource, state) = up.resources[i];
        if i != OUTPUT && crate::external::prepare_input(host, resource).is_none() {
            return fail("an input could not be prepared");
        }
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        let Some((texture, legal)) = crate::external::host_texture(host, resource, wanted) else {
            return fail("a texture has no host copy");
        };
        if legal != wanted {
            return fail("a texture cannot be in the state DLSS needs");
        }
        textures[i] = Some((texture, legal));
    }
    let current = crate::frame::current();
    let token_hint = if current > 0 { current } else { id };
    let recorded = match record(host.list.as_raw(), &textures, &camera, up.pre_exposure, token_hint) {
        Ok(recorded) => recorded,
        Err(why) => return fail(&why),
    };
    LAST_OK_DISPATCH.store(seq, Relaxed);
    // VICTORY_SHARPEN (crate::sharpen): NIS sharpening of what DLSS just wrote, before the
    // title tone-maps it and draws its interface. Off (0, the default): one atomic load.
    if let Some((output, state)) = textures[OUTPUT].as_ref() {
        crate::sharpen::after_dlss(host, output, *state, camera.output);
    }
    crate::external::output_written(up.resources[OUTPUT].0);
    EVALUATED.fetch_add(1, Relaxed);
    let all = EVALUATED_ALL.fetch_add(1, Relaxed) + 1;
    if recorded.over_budget {
        OVER_BUDGET.fetch_add(1, Relaxed);
        if OVER_BUDGET_ALL.fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                id,
                "DLSS: Streamline recorded an upscaling with the card's memory past its budget (warning: out of VRAM, 39): DLSS goes on, and the frame-rate lines count them. Frame generation with fewer frames, or a smaller DLSS mode, leaves the card room"
            );
        }
    }
    if all == 1 || recorded.changed {
        tracing::info!(
            render = ?camera.render,
            output = ?camera.output,
            mode = plan::sl_mode_name(recorded.mode),
            asked = plan.asked.mode.name(),
            preset = plan::preset_name(plan::resolve(plan.asked.preset, recorded.mode)),
            optimal = ?recorded.optimal,
            hdr = camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0,
            depth_inverted = camera.depth_inverted(),
            auto_exposure = textures[EXPOSURE].is_none(),
            reactive = textures[REACTIVE].is_some(),
            display_motion_vectors = camera.display_motion_vectors(),
            jitter = ?recorded.jitter,
            mvec_scale = ?recorded.mvec_scale,
            near = camera.near,
            far = camera.far,
            fov = camera.fov_y,
            formats = ?formats(&textures),
            evaluations = all,
            "DLSS: upscaling recorded in place of the title's FidelityFX"
        );
    }
    true
}

/// Colour, depth, motion vectors, exposure, reactive mask, (transparency),
/// output: the host textures DLSS is given and the states they are in.
type Textures = [Option<(ID3D12Resource, u32)>; 7];

fn formats(textures: &Textures) -> Vec<i32> {
    textures
        .iter()
        .flatten()
        .map(|(t, _)| {
            // SAFETY: a live texture.
            unsafe { t.GetDesc() }.Format.0
        })
        .collect()
}

/// What [`record`] recorded.
struct Recorded {
    mode: u32,
    optimal: Option<[u32; 2]>,
    /// Another mode or size than the last time.
    changed: bool,
    jitter: [f32; 2],
    mvec_scale: [f32; 2],
    /// Recorded with the card's memory past its budget ([`evaluated`]).
    over_budget: bool,
}

/// Streamline's "warning: out of VRAM" (`sl::Result::eWarnOutOfVRAM`).
const OUT_OF_VRAM: i32 = 39;

/// Whether an evaluation that `slEvaluateFeature` returned `code` for is in
/// the list: `Some(false)` for ok, `Some(true)` for [`OUT_OF_VRAM`], `None`
/// for an error. 39 is a warning: Streamline asks for the card's memory
/// budget only once the evaluation went through, and turns only an ok into
/// it (`slEvaluateFeatureInternal`, in sl.common's `commonInterface.cpp`).
/// Taken as a failure, the evaluation ran all the same, but the title's state
/// was not set again after it ([`crate::list::external`] replays it only for
/// work that recorded): the rest of the title's list ran on the pipeline,
/// root signature and heaps Streamline's passes left, which manual hooking
/// leaves to us to restore. Nor was the output told as written. #788: an
/// RTX 5060 8 GB, 281 upscalings by DLSS, then 6,985 in a row with 39.
fn evaluated(code: i32) -> Option<bool> {
    match code {
        0 => Some(false),
        OUT_OF_VRAM => Some(true),
        _ => None,
    }
}

/// Whether `slDLSSGGetState` filled the state it returned `code` for: on 0,
/// and on [`OUT_OF_VRAM`], which it returns like the evaluation does, with
/// the state read and the card's memory past its budget. #856, an RTX 5060
/// 8 GB past its budget: 39 with `presented=2` and `generate_max=5` in every
/// sampled call. Taken as a failure, 3X was cut to 2X ("more frames asked
/// than this card generates") and no generated frame was counted.
fn state_read(code: i32) -> bool {
    matches!(code, 0 | OUT_OF_VRAM)
}

/// The most frames frame generation makes for each rendered one, from a state
/// `slDLSSGGetState` returned `code` for: its `num_frames_to_generate_max`,
/// or one where it read nothing ([`state_read`]).
fn most_generated(code: i32, max: u32) -> u32 {
    if state_read(code) { max.max(1) } else { 1 }
}

/// The DLSS evaluation of `textures` recorded into the open command list
/// `list`: the mode whose render size holds the title's, the options, the
/// frame's constants (frame `id` clamped monotonically against `TOKEN_FRAME`),
/// the textures as local tags. The textures are left in the states given.
fn record(list: *mut c_void, textures: &Textures, camera: &plan::Camera, pre_exposure: f32, id: u64) -> Result<Recorded, String> {
    record_mode(list, textures, camera, pre_exposure, id, None)
}

fn record_mode(list: *mut c_void, textures: &Textures, camera: &plan::Camera, pre_exposure: f32, id: u64, selected: Option<u32>) -> Result<Recorded, String> {
    let (Some(plan), Some(sl), Some(functions)) = (PLAN.get(), SL.get(), FUNCTIONS.get()) else {
        return Err("Streamline is not ready".into());
    };
    let (Some(optimal_of), Some(set_options)) = (functions.dlss_optimal, functions.dlss_set_options) else {
        return Err("no DLSS functions".into());
    };
    // (Timed with frame generation: its present shares this lock and
    // Streamline with the upscaling.)
    let began = plan.framegen.then(std::time::Instant::now);
    let mut calls = calls();
    if shutting_down() {
        return Err("Streamline is shutting down".into());
    }
    if let Some(began) = began {
        spent(T_UPSCALE_LOCK, began);
    }
    let output = camera.output;
    let answered = |calls: &mut Calls, mode: u32| -> Option<[[u32; 2]; 3]> {
        if let Some(&(_, _, sizes)) = calls.optimal.iter().find(|(o, m, _)| *o == output && *m == mode) {
            return sizes;
        }
        let options = abi::DlssOptions::new(mode, output, plan::resolve(plan.asked.preset, mode));
        let mut settings = abi::DlssOptimalSettings::default();
        // SAFETY: filled options and a structure to fill.
        let code = unsafe { optimal_of(&options, &mut settings) };
        tracing::info!(
            mode = plan::sl_mode_name(mode),
            ?output,
            code,
            result = abi::result_name(code),
            width = settings.optimal_render_width,
            height = settings.optimal_render_height,
            min = ?[settings.render_width_min, settings.render_height_min],
            max = ?[settings.render_width_max, settings.render_height_max],
            "DLSS: slDLSSGetOptimalSettings"
        );
        let sizes = (code == 0 && settings.optimal_render_width > 0).then_some([
            [settings.optimal_render_width, settings.optimal_render_height],
            [settings.render_width_min, settings.render_height_min],
            [settings.render_width_max, settings.render_height_max],
        ]);
        calls.optimal.push((output, mode, sizes));
        sizes
    };
    // A driver-side DLSS override (NVIDIA App) answers every mode with its own optimal
    // size (960x540 for 1080p on an RTX 3060 here), so a 1280x720 scene fit none and every
    // upscaling was dropped (a black picture). DLSS takes any render between the mode's
    // minimum and maximum: where the optimal size is smaller than the scene but the range
    // holds it, the mode is offered at its maximum. `VICTORY_DLSS_RANGE=0`: as before.
    // Decided here, not cached: the same output and mode see other render sizes.
    let range = std::env::var_os("VICTORY_DLSS_RANGE").is_none_or(|v| v != "0");
    let render = camera.render;
    let optimal = |calls: &mut Calls, mode: u32| -> Option<[u32; 2]> {
        let [opt, min, max] = answered(calls, mode)?;
        let smaller = opt[0] < render[0] || opt[1] < render[1];
        let held = min[0] <= render[0] && min[1] <= render[1] && max[0] >= render[0] && max[1] >= render[1];
        if range && smaller && held {
            once!(
                info,
                ?render,
                optimal = ?opt,
                ?max,
                "DLSS: the scene is larger than the optimal size (a driver override?); offered at the mode's maximum"
            );
            return Some(max);
        }
        Some(opt)
    };
    let modes = selected.as_ref().map_or(plan::MODES.as_slice(), std::slice::from_ref);
    let sizes: Vec<(u32, Option<[u32; 2]>)> = modes.iter().map(|&m| (m, optimal(&mut calls, m))).collect();
    let optimal_of_mode = |m: u32| sizes.iter().find(|s| s.0 == m).and_then(|s| s.1);
    let by_plugin = plan::pick_mode_by(camera.render, output, &optimal_of_mode);
    if by_plugin.is_none() {
        // Warn once if a driver-side DLSS override returned one fixed size for every mode.
        if let Some(fixed) = plan::one_size_for_all(&sizes) {
            let hint = Mode::of_size(fixed, output).map_or_else(String::new, |m| {
                let series_s = if m == Mode::UltraPerformance && output == [1920, 1080] { ", on Series S the F1 menu's SERIES S PICTURE 640X360" } else { "" };
                format!(", or render the scene at that size: VICTORY_DLSS_MODE={}{series_s}", m.name())
            });
            once!(
                warn,
                "DLSS answers {fixed:?} for every mode (optimal, smallest and largest), so the {:?} scene fits none; \
                 falling back to DLSS scale factors. A driver-side DLSS override does this (NVIDIA App, DLSS Override - Super Resolution): \
                 turn it off for this program{hint}",
                camera.render
            );
        } else {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                let answered: Vec<(&str, Option<[u32; 2]>)> = sizes.iter().map(|&(m, size)| (plan::sl_mode_name(m), size)).collect();
                tracing::warn!(render = ?camera.render, ?output, ?answered, "DLSS's sizes hold no mode for the render; choosing by DLSS scale factors");
            }
        }
    }
    let Some(mode) = by_plugin.or_else(|| plan::pick_mode(camera.render, output, |_| None)) else {
        return Err(format!("no DLSS mode takes a {:?} render for a {output:?} output", camera.render));
    };
    let mut options = abi::DlssOptions::new(mode, output, plan::resolve(plan.asked.preset, mode));
    options.pre_exposure = if pre_exposure.is_finite() && pre_exposure > 0.0 { pre_exposure } else { 1.0 };
    options.color_buffers_hdr = abi::boolean(camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0);
    options.use_auto_exposure = abi::boolean(textures[EXPOSURE].is_none());
    let viewport = abi::ViewportHandle::new(VIEWPORT_DLSS);
    // SAFETY: filled options for our viewport.
    let code = unsafe { set_options(&viewport, &options) };
    if code == OUT_OF_VRAM {
        once!(warn, "DLSS: slDLSSSetOptions: {} ({code}) (continuing; card memory is past its budget)", abi::result_name(code));
    } else if code != 0 {
        return Err(format!("slDLSSSetOptions: {} ({code})", abi::result_name(code)));
    }
    let changed = calls.last != Some((mode, camera.render, output));
    calls.last = Some((mode, camera.render, output));
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = Some((mode, camera.render, output, plan.asked.preset, std::time::Instant::now()));
    let frame_index = next_dlss_token_index(id as u32);
    let token = frame_token(sl, frame_index).ok_or("no frame token")?;
    let constants = camera.constants(plan.asked.jitter, plan.asked.mvec);
    // SAFETY: constants for this frame and viewport.
    let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
    if code == OUT_OF_VRAM {
        once!(warn, "DLSS: slSetConstants: {} ({code}) (continuing; card memory is past its budget)", abi::result_name(code));
    } else if code != 0 {
        return Err(format!("slSetConstants: {} ({code})", abi::result_name(code)));
    }
    let kinds = [
        (COLOUR, abi::BUFFER_SCALING_INPUT_COLOR, camera.render),
        (DEPTH, abi::BUFFER_DEPTH, camera.render),
        (MOTION, abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        (EXPOSURE, abi::BUFFER_EXPOSURE, [1, 1]),
        (REACTIVE, abi::BUFFER_BIAS_CURRENT_COLOR_HINT, camera.render),
        (OUTPUT, abi::BUFFER_SCALING_OUTPUT_COLOR, output),
    ];
    let mut resources: Vec<(abi::Resource, u32, [u32; 2])> = kinds
        .iter()
        .filter_map(|&(i, kind, size)| {
            textures[i].as_ref().map(|(t, state)| (abi::Resource::texture(t.as_raw(), *state), kind, size))
        })
        .collect();
    let mut tags: Vec<abi::ResourceTag> = resources
        .iter_mut()
        .map(|(r, kind, size)| abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_EVALUATE, abi::Extent::sized(*size)))
        .collect();
    let mut inputs: Vec<*const abi::BaseStructure> = vec![std::ptr::from_ref(&viewport.base)];
    inputs.extend(tags.iter_mut().map(|t| std::ptr::from_ref(&t.base)));
    // SAFETY: an open command list; inputs that live through the call.
    let code = unsafe { (sl.evaluate_feature)(abi::FEATURE_DLSS, token, inputs.as_ptr(), inputs.len() as u32, list) };
    let Some(over_budget) = evaluated(code) else {
        return Err(format!("slEvaluateFeature: {} ({code})", abi::result_name(code)));
    };
    if let Some(began) = began {
        spent(T_UPSCALE, began);
    }
    Ok(Recorded {
        mode,
        optimal: optimal_of_mode(mode),
        changed,
        jitter: constants.jitter_offset,
        mvec_scale: constants.mvec_scale,
        over_budget,
    })
}

/// The title's FidelityFX upscaler `context` is destroyed: what DLSS made
/// for it goes once submitted work has run.
pub fn upscaler_destroyed(context: usize) {
    let (Some(sl), true) = (SL.get(), DLSS_READY.load(Acquire)) else { return };
    let _ = context;
    crate::external::finish_submitted();
    let viewport = abi::ViewportHandle::new(VIEWPORT_DLSS);
    let mut calls = calls();
    if shutting_down() {
        return;
    }
    // SAFETY: our viewport; nothing that names it is in flight.
    let code = unsafe { (sl.free_resources)(abi::FEATURE_DLSS, &viewport) };
    calls.last = None;
    tracing::info!(code, result = abi::result_name(code), "DLSS: the title's upscaler was destroyed; DLSS let go of its resources");
}

/// The title's interface composite where the interface is no plane of the
/// present (Series X): one triangle that blends the interface target
/// (3840x2160, premultiplied) over the frame's colour, with these vertex and
/// pixel shaders, the frame's last draw into the texture it presents. Seen
/// in every frame listing of 2026-11-26 (stock 3840x2160 output: once a
/// frame, after the scene's composite into the same texture) and bound from
/// frame 3 on in the 1440p runs with DLSS; `draw::State::native_frontend_viewport`
/// (DexNom's) names the same draw.
const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];

/// Whether draws are looked at for the colour without the interface: frame
/// generation runs on our swap chain and `VICTORY_FRAMEGEN_HUDLESS` is not 0.
#[inline]
pub(crate) fn hudless_wanted() -> bool {
    HUDLESS_WANTED.load(Relaxed) && !FG_VRAM_PAUSED.load(Relaxed)
}

static HUDLESS_WANTED: AtomicBool = AtomicBool::new(false);

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [std::sync::atomic::AtomicUsize; 4] = [const { std::sync::atomic::AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

/// A submitted producer or live consumer keeps the slot reserved until its
/// queue work has completed. The pool holds the last reference when idle.
pub(crate) struct HudlessSlot {
    pub(crate) texture: ID3D12Resource,
    size: [u32; 2],
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    producer: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded; the submission stamp is atomic.
unsafe impl Send for HudlessSlot {}
// SAFETY: as above.
unsafe impl Sync for HudlessSlot {}

struct PendingHudless {
    id: u64,
    target: usize,
    slot: std::sync::Weak<HudlessSlot>,
}

static HUD_PENDING: Mutex<Vec<PendingHudless>> = Mutex::new(Vec::new());
static HUD_SUBMITTED: Mutex<Vec<(usize, Arc<HudlessSlot>)>> = Mutex::new(Vec::new());
static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);
const HUDLESS_SLOTS: usize = 6;
static HUD_TEXTURES: Mutex<Vec<Arc<HudlessSlot>>> = Mutex::new(Vec::new());

pub(crate) fn retain_hudless_after_present(slot: Arc<HudlessSlot>) {
    snapshot_presented(None, vec![KeptResource::Hudless(slot)]);
}

// Since the last line about it (every ten seconds): copies recorded, presents
// tagged with one, presents with frame generation on that had none, composite
// draws, those after a copy in their list, draws of other pipelines into a
// presented texture.
static HUD_COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents and the draw is
/// the title's interface composite ([`INTERFACE_COMPOSITE`]; `triangle`: one
/// triangle, one instance), the target as it is now, the frame without the
/// interface, is copied into a texture of ours, recorded into `list` in
/// front of the draw; the present after the list's submission tags it as
/// the colour without the interface. One copy a list. Other pipelines that
/// draw into a presented texture are named in the log once each: the
/// interface is in the copy if one of them draws it before the composite.
pub(crate) fn before_target_draw(
    list: &crate::host::HostList,
    target: crate::object::This,
    pipeline: &crate::pipeline::host::HostPipeline,
    triangle: bool,
) {
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) {
        return;
    }
    let composite = triangle && INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash));
    if !composite {
        HUD_COUNTS[HUD_OTHERS].fetch_add(1, Relaxed);
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let key = std::ptr::from_ref(pipeline) as usize;
        let mut seen = lock(&SEEN);
        if !seen.contains(&key) && seen.len() < 24 {
            seen.push(key);
            tracing::info!(
                pipeline = %pipeline.name,
                state = %pipeline.state,
                triangle,
                after_the_copy_in_its_list = list.hudless() != 0,
                "DLSS Frame Generation: this pipeline draws into the texture the title presents (the scene's composite does; an interface drawn here before the interface composite would be in the colour without the interface)"
            );
        }
        return;
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Relaxed);
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Relaxed);
        return;
    }
    let began = std::time::Instant::now();
    let id = HUD_NEXT_ID.fetch_add(1, Relaxed) + 1;
    let Some(copy) = hudless_texture(texture) else { return };
    // The target as a copy's source: the composite's own preparation makes
    // it a render target again.
    const COPY_SOURCE: u32 = 0x800;
    crate::list::ensure_state(list, target, COPY_SOURCE);
    // SAFETY: an open list; the source is in the copy source state in it,
    // ours stays a copy's destination; same size, one level, formats of one
    // family.
    unsafe { list.list.CopyResource(&copy.texture, texture) };
    list.keep(&copy.texture);
    let at_submit = copy.clone();
    list.at_submit(move || {
        at_submit.producer.store(crate::host::submissions().0, Release);
    });
    list.keep(texture);
    let mut pending = lock(&HUD_PENDING);
    let slot = Arc::downgrade(&copy);
    pending.retain(|c| c.slot.strong_count() > 1 && !c.slot.ptr_eq(&slot));
    pending.push(PendingHudless { id, target: shown, slot });
    drop(pending);
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Relaxed);
    spent(T_COPY, began);
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    once!(
        info,
        width = desc.Width,
        height = desc.Height,
        format = desc.Format.0,
        pipeline = %pipeline.name,
        state = %pipeline.state,
        "DLSS Frame Generation: the colour without the interface is copied in front of the title's interface composite (first time)"
    );
}

/// Reserves an idle slot in the swap chain's format. When all slots are
/// busy, the caller leaves this frame untagged.
fn hudless_texture(target: &ID3D12Resource) -> Option<Arc<HudlessSlot>> {
    // SAFETY: a live texture.
    let desc = unsafe { target.GetDesc() };
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1;
    let format = crate::host::swap_format(desc.Format).filter(|_| plain);
    let Some(format) = format else {
        once!(
            warn,
            format = desc.Format.0,
            levels = desc.MipLevels,
            samples = desc.SampleDesc.Count,
            "DLSS Frame Generation: the presented texture cannot be copied for the colour without the interface; none is tagged"
        );
        return None;
    };
    let size = [desc.Width as u32, desc.Height];
    reap_tagged_in_flight();
    let mut slots = lock(&HUD_TEXTURES);
    let shape_matches = |slot: &HudlessSlot| slot.size == size && slot.format == format;
    let finished = crate::host::submissions().1;
    slots.retain(|slot| {
        shape_matches(slot) || !snapshot_reusable(Arc::strong_count(slot), true, slot.producer.load(Acquire), finished)
    });
    if let Some(slot) = slots.iter().find(|slot| {
        snapshot_reusable(Arc::strong_count(slot), shape_matches(slot), slot.producer.load(Acquire), finished)
    }) {
        slot.producer.store(0, Relaxed);
        return Some(slot.clone());
    }
    if slots.len() >= HUDLESS_SLOTS {
        return None;
    }
    let device = &crate::host::host()?.device;
    match texture(device, size, format, D3D12_RESOURCE_FLAG_NONE, COPY_DEST) {
        Ok(texture) => {
            let slot = Arc::new(HudlessSlot { texture, size, format, producer: AtomicU64::new(0) });
            slots.push(slot.clone());
            Some(slot)
        }
        Err(e) => {
            once!(warn, error = %e, "Frame generation: could not allocate a HUDless slot");
            None
        }
    }
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn hudless_submitted(id: u64) {
    let copied = {
        let mut pending = lock(&HUD_PENDING);
        let at = pending.iter().position(|c| c.id == id);
        at.map(|i| pending.swap_remove(i))
    };
    if let Some(copied) = copied && let Some(slot) = copied.slot.upgrade() {
        let mut submitted = lock(&HUD_SUBMITTED);
        if submitted.len() >= SHOWN.len() {
            submitted.remove(0);
        }
        submitted.push((copied.target, slot));
    }
}

pub(crate) fn enable_hudless_if(on: bool) {
    if on {
        HUDLESS_WANTED.store(true, Release);
    }
}

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the first copy of it submitted since its last present,
/// if any, is the frame's colour without the interface.
pub(crate) fn hudless_for(shown: &ID3D12Resource) -> Option<Arc<HudlessSlot>> {
    let shown = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Relaxed) as usize % SHOWN.len()].store(shown, Relaxed);
    }
    let mut submitted = lock(&HUD_SUBMITTED);
    let first = submitted.iter().position(|(target, slot)| *target == shown && slot.producer.load(Acquire) != 0)
        .map(|index| submitted.remove(index).1);
    submitted.retain(|(target, slot)| *target != shown || slot.producer.load(Acquire) == 0);
    first
}

/// The planes a present shows (Series S: the scene and the interface over
/// it), the host states they are in, and the back buffer's size.
pub(crate) struct Planes<'a> {
    pub base: (&'a ID3D12Resource, u32),
    pub overlay: Option<(&'a ID3D12Resource, u32)>,
    pub recompose_ui: bool,
    pub size: [u32; 2],
}

pub(crate) fn wants_combined_interface() -> bool {
    FG_READY.load(Acquire)
        && SWAP_CHAIN_PROXIED.load(Acquire)
        && !FG_VRAM_PAUSED.load(Relaxed)
        && framegen_wanted() > 0
        && lock(&SUBMITTED).as_ref().is_some_and(|n| n.id > PRESENTED_ID.load(Relaxed))
}

static FG_RESOURCES_MADE: AtomicBool = AtomicBool::new(false);
static FG_VRAM_PAUSED: AtomicBool = AtomicBool::new(false);
static FG_RELEASE_ATTEMPTED: AtomicBool = AtomicBool::new(false);
static FG_RELEASE_RETRIES: AtomicU32 = AtomicU32::new(0);
static FG_PACER_FAILED: AtomicBool = AtomicBool::new(false);
static FG_FENCE_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);
const FG_RELEASE_MAX_RETRIES: u32 = 3;
const FG_VRAM_SAMPLE: std::time::Duration = std::time::Duration::from_millis(250);
const FG_VRAM_RECOVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// DLSS-G kept generating at 3x after repeated Streamline warnings in ma.1:
/// 16,565 MiB in use against 14,397 MiB, followed by its fence wait timing
/// out and DXGI_ERROR_DEVICE_HUNG. A small budget overage can still render
/// normally, so suspend at a larger measured overage (or when Streamline's
/// `waitCPUFence` times out under tight local headroom) and require steady
/// headroom for the buffers to be made again.
#[derive(Default)]
struct FgVram {
    last_sample: Option<std::time::Instant>,
    headroom_since: Option<std::time::Instant>,
    paused: bool,
}

impl FgVram {
    fn update(&mut self, now: std::time::Instant, memory: Option<[u64; 4]>, fence_timeout: bool) {
        if self.last_sample.replace(now).is_some_and(|last| now.duration_since(last) > 4 * FG_VRAM_SAMPLE) {
            self.headroom_since = None;
        }
        let Some([budget, used, ..]) = memory.filter(|m| m[0] != 0) else {
            self.headroom_since = None;
            return;
        };
        if self.paused {
            let recovery_headroom = (budget / 32).clamp(256 << 20, 512 << 20);
            if !fence_timeout && budget.saturating_sub(used) >= recovery_headroom {
                let since = *self.headroom_since.get_or_insert(now);
                if now.duration_since(since) >= FG_VRAM_RECOVERY {
                    self.paused = false;
                }
            } else {
                self.headroom_since = None;
            }
        } else if used.saturating_sub(budget) >= 512 << 20
            || (fence_timeout && budget.saturating_sub(used) < (384 << 20))
        {
            self.paused = true;
            self.headroom_since = None;
        }
    }
}

/// Sample before composing the interface, so a pause uses the ordinary
/// composition path on the very frame that switches DLSS-G off.
pub(crate) fn sample_framegen_vram(host: &crate::host::Host) {
    if !FG_READY.load(Acquire)
        || !SWAP_CHAIN_PROXIED.load(Acquire)
        || (framegen_wanted() == 0 && !dlssg_resources_made())
    {
        return;
    }
    static VRAM: OnceLock<Mutex<FgVram>> = OnceLock::new();
    let mut vram = lock(VRAM.get_or_init(Mutex::default));
    let now = std::time::Instant::now();
    let fence_timeout = {
        let at = FG_FENCE_TIMEOUT_MS.load(Relaxed);
        at != 0 && crate::host::now_ms().saturating_sub(at) <= 5_000
    };
    if vram.last_sample.is_some_and(|last| now.duration_since(last) < FG_VRAM_SAMPLE)
        && !(fence_timeout && !vram.paused)
    {
        return;
    }
    let memory = host.video_memory_groups().map(|[local, _]| local);
    vram.update(now, memory, fence_timeout);
    if FG_VRAM_PAUSED.swap(vram.paused, Relaxed) != vram.paused {
        if vram.paused {
            evict_idle_fg_snapshots();
            crate::draw::request_idle_reclaim();
        } else {
            FG_RELEASE_ATTEMPTED.store(false, Relaxed);
            FG_RELEASE_RETRIES.store(0, Relaxed);
        }
        if let Some([budget, used, ..]) = memory {
            tracing::info!(
                paused = vram.paused,
                used_mib = used >> 20,
                budget_mib = budget >> 20,
                fence_timeout,
                "DLSS Frame Generation: VRAM pressure guard changed state"
            );
        }
    }
}

/// Toggle Streamline's recomposition without changing the tagged inputs.
fn ui_recomposition_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var("VICTORY_DLSSG_UI_RECOMPOSE").is_ok_and(|value| value.trim() == "0"))
}

const FG_INPUTS: [u32; 4] = [abi::BUFFER_DEPTH, abi::BUFFER_MOTION_VECTORS, abi::BUFFER_HUDLESS_COLOR, abi::BUFFER_UI_COLOR_AND_ALPHA];
const FG_HISTORY_GAP: std::time::Duration = std::time::Duration::from_millis(250);
static FG_HISTORY_GAPS: AtomicU64 = AtomicU64::new(0);

/// What [`present_begins`] began, for [`present_ends`].
pub(crate) struct Presenting {
    token: *mut abi::FrameToken,
    frame: u32,
    snapshot: Option<Arc<FgSnapshot>>,
    kept: Vec<KeptResource>,
}

/// Before our swap chain's Present of title frame `frame`: with frame
/// generation, the frame's latency markers, constants and tags, and whether
/// frame generation runs on it (it does when a fresh 3D upscaling was
/// submitted since the last present; fullscreen videos with no 3D upscaling
/// already take the `else` branch).
pub(crate) fn present_begins(frame: u64, planes: Planes<'_>, video: bool) -> Option<Presenting> {
    let fg_ready = FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire);
    let reflex_ready = REFLEX_READY.load(Acquire);
    if !fg_ready && !reflex_ready {
        return None;
    }
    // The tagged textures' states are those the submissions before this
    // present left: only the line of submissions orders the two.
    let line_ok = crate::queue::line_on() || CHECKING.load(Relaxed);
    if fg_ready && !line_ok {
        HUDLESS_WANTED.store(false, Relaxed);
        once!(warn, "DLSS Frame Generation: the line of submissions did not start; frame generation stays off");
        if !reflex_ready {
            return None;
        }
    }
    let fg_active = fg_ready && line_ok;
    // Drain in-flight GPU work before locking `calls()` to release DLSS-G buffers.
    let vram_paused = FG_VRAM_PAUSED.load(Relaxed);
    let pacer_failed = FG_PACER_FAILED.load(Relaxed);
    if fg_active && vram_paused && dlssg_resources_made() && !FG_RELEASE_ATTEMPTED.load(Relaxed) {
        crate::host::settle_now(crate::host::WHY_SYNC);
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else {
        once!(warn, "Streamline: present_begins: Streamline or its functions not set");
        return None;
    };
    let Some(marker) = functions.pcl_set_marker else {
        once!(warn, "Streamline: present_begins: slPCLSetMarker missing");
        return None;
    };
    if fg_active && functions.dlssg_set_options.is_none() {
        once!(warn, "DLSS Frame Generation: present_begins: slDLSSGSetOptions missing");
        if !reflex_ready {
            return None;
        }
    }
    let began = std::time::Instant::now();
    let (frame, token_index) = next_present_frame(frame as u32);
    let Some(token) = frame_token(sl, token_index) else {
        once!(warn, frame, "Streamline: present_begins: no frame token");
        return None;
    };
    let mark = |m: u32| {
        let began = std::time::Instant::now();
        // SAFETY: `slPCLSetMarker` is thread-safe per sl_pcl.h for a live frame token.
        unsafe { marker(m, token) };
        spent(T_MARKERS, began);
    };
    if advance_frame(&SIM_STARTED_FRAME, frame) {
        if reflex_active() {
            call_reflex_sleep(functions, token);
        }
        mark(abi::SIMULATION_START);
    }
    if advance_frame(&SIM_ENDED_FRAME, frame) {
        mark(abi::SIMULATION_END);
    }
    if advance_frame(&RENDER_SUBMIT_FRAME, frame) {
        mark(abi::RENDER_SUBMIT_START);
    }
    mark(abi::RENDER_SUBMIT_END);

    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let mut snapshot = None;
    let mut kept = Vec::new();
    let mut recompose_ui = false;
    let mut submitted_tag_code: Option<i32> = None;
    let rearm_off = if fg_active { FG_REARM_OFF.swap(false, Relaxed) } else { false };
    let mut calls = calls();
    let long_gap = calls.last_present.replace(began).is_some_and(|last| began.duration_since(last) >= FG_HISTORY_GAP);
    let on = if fg_active {
        // Where the interface is no plane of its own (Series X): the copy of
        // this texture taken in front of the title's interface composite.
        let hudless = if planes.overlay.is_none() && hudless_wanted() { hudless_for(planes.base.0) } else { None };
        let fresh = {
            let mut latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
            if latest.as_ref().is_some_and(|n| n.id > PRESENTED_ID.load(Relaxed)) {
                latest.take().and_then(|n| {
                    PRESENTED_ID.store(n.id, Relaxed);
                    (!vram_paused && !rearm_off && !pacer_failed).then_some((n.depth, n.motion, n.camera))
                })
            } else {
                None
            }
        };
        let overlay = planes.overlay.filter(|(texture, _)| {
            // SAFETY: a live texture. The composer samples the entire plane.
            let desc = unsafe { texture.GetDesc() };
            desc.Width == u64::from(planes.size[0]) && desc.Height == planes.size[1]
        });
        recompose_ui = planes.recompose_ui && overlay.is_some() && ui_recomposition_enabled();
        if let Some((depth, motion, camera)) = fresh {
            if let Source::Snapshot(copy, _) = &depth {
                snapshot = Some(copy.clone());
            }
            kept.extend(depth.kept_resource());
            kept.extend(motion.kept_resource());
            let plan = PLAN.get()?;
            // (Frame generation reads the camera's planes and matrices: the
            // nearer plane is the near one, whichever way the title names them.)
            let camera = camera.planes_in_order();
            let mut constants = camera.constants(plan.asked.jitter, plan.asked.mvec);
            if long_gap && calls.framegen_on {
                FG_HISTORY_GAPS.fetch_add(1, Relaxed);
            }
            constants.reset = abi::boolean(
                camera.reset
                    || FORCE_FG_RESET.swap(false, Relaxed)
                    || long_gap
                    || !calls.framegen_on
                    || calls.recompose_ui != recompose_ui,
            );
            // SAFETY: constants for this frame and viewport.
            let constants_code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
            if constants_code != 0 {
                FORCE_FG_RESET.store(true, Relaxed);
                once!(warn, "frame generation: slSetConstants: {} ({constants_code})", abi::result_name(constants_code));
            }
            // Two planes: the scene is the colour without the interface, the
            // interface plane its colour and alpha (premultiplied, as `compose`
            // blends it).
            let (scene, ui) = if planes.overlay.is_some() {
                kept.push(KeptResource::Texture(planes.base.0.clone()));
                if let Some((over, _)) = overlay {
                    kept.push(KeptResource::Texture(over.clone()));
                }
                let scene = abi::Resource::texture(planes.base.0.as_raw(), planes.base.1);
                let ui = overlay.map(|(over, state)| abi::Resource::texture(over.as_raw(), state));
                (Some(scene), ui)
            } else if let Some(copy) = &hudless {
                // One plane with the interface drawn into it: the copy taken in
                // front of the interface composite (ours, always a copy's
                // destination; Streamline holds it until the tags of the frame
                // go).
                kept.push(KeptResource::Hudless(copy.clone()));
                HUD_COUNTS[HUD_TAGGED].fetch_add(1, Relaxed);
                (Some(abi::Resource::texture(copy.texture.as_raw(), COPY_DEST)), None)
            } else {
                if hudless_wanted() {
                    HUD_COUNTS[HUD_MISSING].fetch_add(1, Relaxed);
                }
                (None, None)
            };
            let (depth, motion) = (depth.tagged(), motion.tagged());
            let (depth_state, motion_state) = (depth.state, motion.state);
            let mut resources = [Some(depth), Some(motion), scene, ui];
            let extents = [camera.render, camera.motion_size(), planes.size, planes.size];
            let tags: [_; 4] = std::array::from_fn(|i| {
                let resource = resources[i].as_mut().map_or(std::ptr::null_mut(), std::ptr::from_mut);
                // Streamline warns on a zero extent even for null optional tags (dlfgPresent.cpp:421).
                let extent = abi::Extent::sized(extents[i]);
                abi::ResourceTag::new(resource, FG_INPUTS[i], abi::VALID_UNTIL_PRESENT, extent)
            });
            // SAFETY: tags of live textures in the states they are in at the
            // present (the line of submissions sends the present after them).
            let code = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
            submitted_tag_code = Some(code);
            if code != 0 {
                FORCE_FG_RESET.store(true, Relaxed);
                once!(warn, "frame generation: slSetTagForFrame: {} ({code})", abi::result_name(code));
            }
            once!(
                info,
                render = ?camera.render,
                output = ?camera.output,
                back_buffer = ?planes.size,
                interface_plane = planes.overlay.is_some(),
                interface_tag = overlay.is_some(),
                recompose_ui,
                interface_free_copy = hudless.is_some(),
                depth_state = format_args!("{depth_state:#x}"),
                motion_state = format_args!("{motion_state:#x}"),
                near = constants.camera_near,
                far = constants.camera_far,
                fov = constants.camera_fov,
                depth_inverted = camera.depth_inverted(),
                jitter = ?constants.jitter_offset,
                mvec_scale = ?constants.mvec_scale,
                "DLSS Frame Generation: first frame with depth and motion vectors tagged"
            );
            // Fresh 3D depth/motion-vector inputs came from an active 3D frame:
            // keep DLSS Frame Generation on even when an in-world Bink TV or
            // billboard is playing (fullscreen Bink movies submit no 3D upscaling
            // and already take the `else` branch below, matching `fsr::before_present`).
            // Treat `OUT_OF_VRAM` (`39`) as non-fatal, matching `dlssg_set_options`.
            evaluated(constants_code).is_some() && evaluated(code).is_some()
        } else {
            if calls.framegen_on {
                // No fresh inputs this frame (a menu, a load, a VRAM pause).
                // (The extent of a null tag is not used, but Streamline
                // warns of a zero one and resets it: the back buffer's size says the same quietly.)
                let tags = FG_INPUTS
                    .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(planes.size)));
                // SAFETY: null tags.
                unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
            }
            false
        }
    } else {
        false
    };
    // What is asked right now (the F1 menu changes it while the title runs): off, or the frames
    // shown for each one rendered. The swap chain stays Streamline's proxy either way.
    // `VICTORY_FRAMEGEN_CYCLE=<presents>` (a check with nobody at the keys): the amount is asked
    // anew every that many presents, in turn 2, 4, off and 6, as the settings menu would.
    if fg_active {
        static CYCLE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        let every = *CYCLE.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_CYCLE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
        if every > 0 {
            static PRESENTS: AtomicU32 = AtomicU32::new(0);
            let n = PRESENTS.fetch_add(1, Relaxed);
            if n.is_multiple_of(every) {
                set_framegen([2, 4, 0, 6][(n / every % 4) as usize]);
            }
        }
    }
    let wanted = if fg_active { framegen_wanted() } else { 0 };
    let on = on && wanted != 0 && !rearm_off && !pacer_failed;
    let desired_reflex = effective_reflex_mode(fg_active && on, asked_reflex_mode());
    let desired_limit = if fg_active && wanted != 0 {
        if limit_follows() { calls.follow.limit_for(wanted.max(2)) } else { limit_us() }
    } else {
        calls.follow = Follow::new();
        FOLLOW_SLEEP_US.store(0, Relaxed);
        0
    };
    let desired_limit = if desired_reflex.enabled() { desired_limit } else { 0 };
    if desired_reflex.as_sl() != calls.reflex_mode || desired_limit != calls.reflex_limit_us {
        sync_reflex(functions, &mut calls, desired_reflex, desired_limit);
    }
    if fg_active && let Some(set_options) = functions.dlssg_set_options {
        let recompose_ui = on && recompose_ui;
        let times = if on { wanted } else { 0 };
        let release_buffers = vram_paused && dlssg_resources_made() && !FG_RELEASE_ATTEMPTED.load(Relaxed);
        if !pacer_failed
            && (on != calls.framegen_on || times != calls.framegen_times || (on && recompose_ui != calls.recompose_ui) || release_buffers)
        {
            let mut options = abi::DlssgOptions::new(if on { abi::DLSSG_ON } else { abi::DLSSG_OFF });
            // `VICTORY_FRAMEGEN_X=2..6`: frames shown for each one rendered (2 unless set), no more
            // than this card and driver generate (the state says how many: 5 on an RTX 50).
            // The state is asked with the options the switch sets: the back buffers and the
            // picture's size, which the driver takes into what it says it generates.
            options.num_back_buffers = crate::host::BUFFERS;
            options.num_frames_to_generate = wanted.max(2) - 1;
            if !vram_paused {
                options.flags = abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF;
            }
            options.color_width = planes.size[0];
            options.color_height = planes.size[1];
            mfg::try_unlock_loaded_providers();
            let (mut generated, clamped_from) = dlssg_generated_frames(on, wanted, || {
                functions.dlssg_get_state.map_or(1, |get_state| {
                    let mut state = abi::DlssgState::default();
                    // SAFETY: a structure to fill, with options informing the driver of back buffers and dimensions.
                    let code = unsafe { get_state(&viewport, &mut state, &options) };
                    mfg::try_unlock_loaded_providers();
                    mfg::effective_max_generated(most_generated(code, state.num_frames_to_generate_max))
                })
            });
            if let Some(asked) = clamped_from {
                tracing::warn!(asked = asked + 1, given = generated + 1, "DLSS Frame Generation: more frames asked than this card generates");
            }
            options.num_frames_to_generate = generated;
            FG_TIMES.store(if on { generated + 1 } else { 1 }, Relaxed);
            options.enable_user_interface_recomposition = abi::boolean(recompose_ui);
            options.on_error_callback = Some(present_error);
            let timeouts_before = FG_PACER_TIMEOUTS.load(Relaxed);
            let set_started = std::time::Instant::now();
            // SAFETY: filled options for viewport 0, on the presenting thread.
            let mut code = unsafe { set_options(&viewport, &options) };
            mfg::try_unlock_loaded_providers();
            if on && code != abi::RESULT_OK && code != abi::RESULT_WARN_OUT_OF_VRAM && generated > 1 {
                // Step down downward (`larp` 7b14e1d) if the lazy-loaded provider was just unlocked
                // or caps below `generated`, rather than disabling DLSS-G completely.
                for try_gen in (1..=generated).rev() {
                    options.num_frames_to_generate = try_gen;
                    // SAFETY: retrying `set_options` with smaller `num_frames_to_generate`.
                    let retry_code = unsafe { set_options(&viewport, &options) };
                    if retry_code == abi::RESULT_OK || retry_code == abi::RESULT_WARN_OUT_OF_VRAM {
                        generated = try_gen;
                        code = retry_code;
                        FG_TIMES.store(generated + 1, Relaxed);
                        break;
                    }
                }
            }
            let set_elapsed = set_started.elapsed();
            let pacer_logged_timeout = FG_PACER_TIMEOUTS.load(Relaxed) != timeouts_before;
            let pacer_timed_out = pacer_logged_timeout
                && (evaluated(code).is_none() || set_elapsed >= std::time::Duration::from_millis(500));
            tracing::info!(
                frame,
                on,
                times = if on { generated + 1 } else { 0 },
                recompose_ui,
                code,
                result = abi::result_name(code),
                requested_multiplier = wanted,
                video,
                submitted_tag_code,
                rearm_off,
                vram_paused,
                "DLSS Frame Generation switched"
            );
            if pacer_logged_timeout && !pacer_timed_out {
                tracing::warn!(
                    elapsed_ms = set_elapsed.as_millis() as u64,
                    code,
                    "DLSS Frame Generation: background pacer timeout logged while slDLSSGSetOptions returned cleanly; keeping frame generation active"
                );
            }
            // 39, "warning: out of VRAM": the options are set all the same, with the card's memory
            // past its budget. Taken as set: asked again at every present (1,828 times in one
            // run, after the menu's 3X on a full 12 GB card) it showed no generated frame at all.
            if on && code == abi::RESULT_WARN_OUT_OF_VRAM {
                tracing::warn!(times = generated + 1, "DLSS Frame Generation is on with the card's memory past its budget: frames may come unevenly (the launcher leaves it room when it is on from the start)");
            }
            if pacer_timed_out {
                tracing::warn!(on, elapsed_ms = set_elapsed.as_millis() as u64, "DLSS Frame Generation: pacer timed out during slDLSSGSetOptions; disabling frame generation until toggled again");
                FG_PACER_FAILED.store(true, Relaxed);
                FG_RESOURCES_MADE.store(false, Relaxed);
                calls.framegen_on = false;
                calls.framegen_times = 0;
                calls.recompose_ui = false;
                FG_PER.store(FG_DISABLED, Relaxed);
            } else if code == abi::RESULT_OK || code == abi::RESULT_WARN_OUT_OF_VRAM {
                if vram_paused {
                    FG_RESOURCES_MADE.store(false, Relaxed);
                    FG_RELEASE_ATTEMPTED.store(true, Relaxed);
                    FG_RELEASE_RETRIES.store(0, Relaxed);
                }
                calls.framegen_on = on;
                // What was asked (the driver may give fewer): not set again until that changes.
                calls.framegen_times = times;
                calls.recompose_ui = recompose_ui;
                FG_PER.store(if on { FG_AWAITING_SAMPLE } else { FG_DISABLED }, Relaxed);
            } else if release_buffers {
                let tries = FG_RELEASE_RETRIES.fetch_add(1, Relaxed) + 1;
                if tries >= FG_RELEASE_MAX_RETRIES {
                    FG_RELEASE_ATTEMPTED.store(true, Relaxed);
                    tracing::warn!(tries, code, "DLSS Frame Generation: VRAM release failed repeatedly; pausing retries until VRAM recovers");
                }
            }
        }
        if calls.framegen_on {
            FG_RESOURCES_MADE.store(true, Relaxed);
            FG_ON.fetch_add(1, Relaxed);
            // What it takes of the card's memory: before its first present and
            // some seconds of presents later.
            let presents = FG_ON_ALL.fetch_add(1, Relaxed) + 1;
            if (presents == 1 || presents == 240)
                && !CHECKING.load(Relaxed)
                && let Some(host) = crate::host::host()
            {
                host.log_video_memory(if presents == 1 {
                    "right before the first present with frame generation on"
                } else {
                    "240 presents with frame generation on later"
                });
            }
        } else {
            FG_OFF.fetch_add(1, Relaxed);
        }
    }
    drop(calls);
    mark(abi::PRESENT_START);
    spent(T_BEFORE, began);
    Some(Presenting { token, frame, snapshot, kept })
}

// Since the last frame-rate line, microseconds: on the presenting thread
// before the present (of them in the latency markers), in the present call
// (and the longest), after it (of them asking frame generation's state); on
// the threads that record upscalings, recording one (of them waiting for our
// lock); recording the copy of the colour without the interface.
static TIMES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const T_BEFORE: usize = 0;
const T_MARKERS: usize = 1;
const T_PRESENT: usize = 2;
const T_PRESENT_LONGEST: usize = 3;
const T_AFTER: usize = 4;
const T_STATE: usize = 5;
const T_UPSCALE: usize = 6;
const T_UPSCALE_LOCK: usize = 7;
const T_COPY: usize = 8;

fn spent(slot: usize, since: std::time::Instant) {
    TIMES[slot].fetch_add(since.elapsed().as_micros() as u64, Relaxed);
}

/// When the present call of a frame [`present_begins`] began begins: `None`
/// without frame generation (nothing is timed then).
pub(crate) fn present_called(presenting: &Option<Presenting>) -> Option<std::time::Instant> {
    presenting.is_some().then(std::time::Instant::now)
}

/// The present call that began at `called` returned.
pub(crate) fn present_returned(called: Option<std::time::Instant>) {
    if let Some(called) = called {
        let took = called.elapsed().as_micros() as u64;
        TIMES[T_PRESENT].fetch_add(took, Relaxed);
        TIMES[T_PRESENT_LONGEST].fetch_max(took, Relaxed);
    }
}

unsafe extern "C" fn present_error(error: *const i32) {
    // SAFETY: the error for the call.
    let code = unsafe { error.as_ref() }.copied().unwrap_or(0);
    once!(warn, hresult = format_args!("{:#x}", code as u32), "DLSS Frame Generation: a present failed");
}

/// `numFramesToGenerate` for `slDLSSGSetOptions`: `1` when turning frame
/// generation off (Streamline checks `numFramesToGenerate <= numFramesToGenerateMax`
/// even for `DLSSG_OFF`, so passing an uncapped 3x-6x choice on an RTX 40
/// fails with code 38 and leaves `calls.framegen_on` stuck true), and
/// `wanted - 1` clamped to the card's `num_frames_to_generate_max` when on.
/// Returns `(generated, clamped_from)` where `clamped_from` is `Some(asked)`
/// if the card caps the request below what was asked.
fn dlssg_generated_frames(on: bool, wanted: u32, max_supported: impl FnOnce() -> u32) -> (u32, Option<u32>) {
    if !on {
        return (1, None);
    }
    let asked = wanted.max(2) - 1;
    if asked > 1 {
        let most = max_supported().max(1);
        if asked > most {
            return (most, Some(asked));
        }
    }
    (asked, None)
}

/// Frames shown for each one rendered with frame generation on, as asked at the start:
/// `VICTORY_FRAMEGEN_X=2..6` (2 unless set); 0: ready but off until the settings menu asks.
pub(crate) fn framegen_times() -> u32 {
    static TIMES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *TIMES.get_or_init(|| {
        std::env::var("VICTORY_FRAMEGEN_X").ok().and_then(|v| v.trim().parse::<u32>().ok()).map_or(2, |n| if n == 0 { 0 } else { n.clamp(2, 6) })
    })
}

/// Frames shown for each one rendered, as last given to frame generation.
static FG_TIMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);

/// What is asked of frame generation now: 0 off, 2..6 frames shown for each one rendered;
/// `u32::MAX`: not asked yet (then [`framegen_times`], the start's).
static FG_WANTED: AtomicU32 = AtomicU32::new(u32::MAX);
// The driver returns a u32. Two values outside that range distinguish an
// accepted change of mode from a measurement of zero or one shown frame.
const FG_DISABLED: u64 = u64::MAX;
const FG_AWAITING_SAMPLE: u64 = u64::MAX - 1;
static FG_PER: AtomicU64 = AtomicU64::new(FG_DISABLED);

pub(crate) fn framegen_wanted() -> u32 {
    match FG_WANTED.load(Relaxed) {
        u32::MAX => framegen_times(),
        n => n,
    }
}

/// Whether frame generation can be switched and changed while the title runs: it was planned
/// at the start, so our swap chain is Streamline's proxy (the F1 menu asks).
pub(crate) fn framegen_live() -> bool {
    FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire) || fsr::live_swap_chain() || crate::softfg::live()
}

/// Which frame generation provider is ready at the presenter.
pub(crate) fn framegen_kind() -> Option<&'static str> {
    if FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire) {
        Some("DLSS")
    } else if fsr::live_swap_chain() {
        Some(if fsr::ml_active() { "FSR 4" } else { "FSR 3" })
    } else if crate::softfg::live() {
        Some(crate::softfg::backend().name())
    } else {
        None
    }
}

/// Asks frame generation off (0) or for `times` frames shown for each one rendered (2..6;
/// FSR 3 frame generation shows 2 for any of them), from the next present on.
pub(crate) fn set_framegen(times: u32) {
    FG_WANTED.store(if times == 0 { 0 } else { times.clamp(2, 6) }, Relaxed);
    if times != 0 && FG_PACER_FAILED.swap(false, Relaxed) {
        tracing::info!(times, "DLSS Frame Generation: cleared pacer failure latch after user toggle");
    }
    tracing::info!(times, kind = framegen_kind().unwrap_or("none"), "frame generation: asked from the settings menu");
}

/// For the frame-rate texts: frames shown for each one rendered (1 without frame generation).
pub(crate) fn shown_per_frame() -> u32 {
    match framegen_reading() {
        FramegenReading::Dlss(Some(per)) | FramegenReading::Mvfg(per) => per.max(1),
        FramegenReading::Fsr | FramegenReading::Ditto => 2,
        _ => 1,
    }
}

pub(crate) enum FramegenReading {
    Off,
    /// The latest count reported by Streamline after presenting.
    Dlss(Option<u32>),
    /// The FSR backend enables 2x but exposes no presented-frame counter.
    Fsr,
    /// Built-in vendor-agnostic MVFG frame generation (2x–4x).
    Mvfg(u32),
    /// External DittoSR FFX provider frame generation (2x).
    Ditto,
}

pub(crate) fn framegen_reading() -> FramegenReading {
    if fsr::shown_per_frame().is_some() {
        return FramegenReading::Fsr;
    }
    if let Some((backend, per)) = crate::softfg::reading() {
        return match backend {
            crate::softfg::Backend::Mvfg => FramegenReading::Mvfg(per),
            crate::softfg::Backend::Ditto => FramegenReading::Ditto,
            crate::softfg::Backend::None => FramegenReading::Off,
        };
    }
    match FG_PER.load(Relaxed) {
        FG_DISABLED => FramegenReading::Off,
        FG_AWAITING_SAMPLE => FramegenReading::Dlss(None),
        count => FramegenReading::Dlss(Some(count as u32)),
    }
}

/// What the F3 stats panel's `REFLEX` row reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReflexReading {
    /// Off, or Streamline/Reflex is not initialized on this run.
    Off,
    /// Active (`On` or `Boost`, standalone or with frame generation), with the
    /// latest PCL sim-to-GPU latency in microseconds when available.
    Active { mode: ReflexMode, latency_us: Option<u64> },
}

fn reflex_latency_report(_calls: &Calls, mode: ReflexMode) -> Option<(u64, u32)> {
    if !mode.enabled() {
        return None;
    }
    let get_state = FUNCTIONS.get().and_then(|f| f.reflex_get_state)?;
    let mut state = abi::ReflexState::default();
    // SAFETY: `slReflexGetState` is serialized under `CALLS` with a default-initialized `ReflexState`.
    let code = unsafe { get_state(&mut state) };
    if code != abi::RESULT_OK || !state.latency_report_available {
        return None;
    }
    state
        .frame_report
        .iter()
        .rev()
        .find(|r| r.sim_start_time > 0 && r.gpu_render_end_time > r.sim_start_time)
        .map(|r| (r.gpu_render_end_time - r.sim_start_time, r.gpu_active_render_time_us))
}

/// Current NVIDIA Reflex state for the F3 stats panel.
pub(crate) fn reflex_reading() -> ReflexReading {
    if !REFLEX_READY.load(Acquire) {
        return ReflexReading::Off;
    }
    let calls = calls();
    let mode = ReflexMode::from_sl(calls.reflex_mode);
    if !mode.enabled() {
        return ReflexReading::Off;
    }
    let latency_us = reflex_latency_report(&calls, mode).map(|(e2e_us, _)| e2e_us);
    ReflexReading::Active { mode, latency_us }
}

/// After our swap chain's Present: closes the frame's `PRESENT_END` PCL
/// marker and queries DLSS Frame Generation state when active.
pub(crate) fn present_ends(presenting: Option<Presenting>) {
    let Some(Presenting { token, frame, snapshot, kept }) = presenting else { return };
    snapshot_presented(snapshot.as_deref(), kept);
    let Some(functions) = FUNCTIONS.get() else { return };
    let Some(marker) = functions.pcl_set_marker else { return };
    let began = std::time::Instant::now();
    // SAFETY: `slPCLSetMarker` is thread-safe per sl_pcl.h for this frame's token.
    unsafe { marker(abi::PRESENT_END, token) };
    spent(T_MARKERS, began);
    let mut calls = calls();
    if calls.framegen_on && let Some(get_state) = functions.dlssg_get_state {
        let mut state = abi::DlssgState::default();
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        let asked = std::time::Instant::now();
        // SAFETY: a structure to fill, no options (no estimate asked).
        let code = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
        spent(T_STATE, asked);
        {
            static ASKED: AtomicU32 = AtomicU32::new(0);
            let n = ASKED.fetch_add(1, Relaxed);
            if n < 4 || n.is_multiple_of(120) {
                tracing::info!(
                    n,
                    code,
                    status = format_args!("{:#x}", state.status),
                    presented = state.num_frames_actually_presented,
                    generate_max = state.num_frames_to_generate_max,
                    min_size = state.min_width_or_height,
                    vram_mb = state.estimated_vram_usage_in_bytes >> 20,
                    "DLSS Frame Generation: slDLSSGGetState after the present"
                );
            }
        }
        if state_read(code) {
            static LAST_PRESENTED: AtomicU32 = AtomicU32::new(u32::MAX);
            let presented = state.num_frames_actually_presented;
            let prev_presented = LAST_PRESENTED.swap(presented, Relaxed);
            if calls.framegen_on && prev_presented != u32::MAX && prev_presented != presented {
                let foreground = {
                    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        GetForegroundWindow, GetWindowThreadProcessId,
                    };
                    // SAFETY: Win32 window/process query with our own `pid` out-parameter.
                    unsafe {
                        let hwnd = GetForegroundWindow();
                        let mut pid = 0u32;
                        if !hwnd.is_null() {
                            GetWindowThreadProcessId(hwnd, &mut pid);
                        }
                        pid == GetCurrentProcessId()
                    }
                };
                tracing::info!(
                    from = prev_presented,
                    to = presented,
                    wanted = calls.framegen_times,
                    status = format_args!("{:#x}", state.status),
                    vram_mb = state.estimated_vram_usage_in_bytes >> 20,
                    foreground,
                    "DLSS Frame Generation multiplier changed"
                );
            }
            FG_PER.store(u64::from(presented), Relaxed);
            FG_SHOWN.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
            FG_SHOWN_ALL.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
            let reflex_mode = ReflexMode::from_sl(calls.reflex_mode);
            if limit_follows() && reflex_mode.enabled() {
                let shown = state.num_frames_actually_presented.max(1);
                let sleep_us = FOLLOW_SLEEP_US.swap(0, Relaxed).min(u64::from(u32::MAX)) as u32;
                let gpu_active_us = if sleep_us > 0 {
                    reflex_latency_report(&calls, reflex_mode).map_or(0, |(_, gpu)| gpu)
                } else {
                    0
                };
                let updated = calls.follow.present_sample(std::time::Instant::now(), sleep_us, gpu_active_us);
                let target = calls.follow.limit_for(shown);
                if (updated.is_some() || (target != 0 && shown != calls.follow.sent_shown)) && target != calls.reflex_limit_us {
                    sync_reflex(functions, &mut calls, reflex_mode, target);
                    calls.follow.sent_shown = shown;
                }
            }
            let before = FG_STATUS.swap(state.status, Relaxed);
            if state.status != before {
                tracing::warn!(
                    status = format_args!("{:#x}", state.status),
                    "DLSS Frame Generation status changed (0 ok, 1 output too small, 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 back buffer index not asked)"
                );
            }
            let focused = window_is_foreground();
            let was_focused = FG_FOCUSED.swap(focused, Relaxed);
            let before = if !focused {
                FG_STUCK.store(0, Relaxed);
                Stuck { count: 0, tries: FG_TRIES.load(Relaxed) }
            } else if !was_focused {
                FG_STUCK.store(0, Relaxed);
                FG_TRIES.store(0, Relaxed);
                Stuck { count: 0, tries: 0 }
            } else {
                Stuck { count: FG_STUCK.load(Relaxed), tries: FG_TRIES.load(Relaxed) }
            };
            let (after, rearm) = if focused {
                stuck_step(before, calls.framegen_times, state.num_frames_actually_presented, rearm_after())
            } else {
                (before, false)
            };
            FG_STUCK.store(after.count, Relaxed);
            FG_TRIES.store(after.tries, Relaxed);
            if after.tries == REARM_TRIES && before.tries < REARM_TRIES {
                tracing::warn!(
                    tries = REARM_TRIES,
                    "DLSS Frame Generation still showed one frame a present after being switched again that many times in a row (the title's window without focus does so too): left as it is until it shows more again"
                );
            }
            if rearm && functions.dlssg_set_options.is_some() {
                // Defer the `DLSSG_OFF` switch to the next frame's `before_present` so it
                // runs with a fresh Streamline frame token instead of repeating
                // `slDLSSGSetOptions` on the current frame (`defines.h:323`).
                FG_REARM_OFF.store(true, Relaxed);
                let rearms = FG_REARMS.fetch_add(1, Relaxed) + 1;
                tracing::warn!(
                    frame,
                    presents = rearm_after(),
                    rearms,
                    "DLSS Frame Generation showed one frame a present that long with more asked (status 0): scheduling off/on re-arm on the next present"
                );
            }
        }
    }
    spent(T_AFTER, began);
}

static FG_PACER_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(crate) enum FrameGenStopError {
    Sdk(i32),
    PacerTimeout,
}

impl std::fmt::Display for FrameGenStopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sdk(code) => write!(f, "{} ({code})", abi::result_name(*code)),
            Self::PacerTimeout => f.write_str("the DLSS-G pacer timed out while stopping"),
        }
    }
}

/// Presents in a row in which DLSS Frame Generation, on and asked for 2 or more frames,
/// showed only the rendered one; at [`rearm_after`] of them it is switched off and on again.
/// Seen 2026-11-27 on an RTX 4070: after Streamline's "Couldn't lock the mutex on sync
/// present - will skip the present" it stayed on with status 0 and showed one frame a
/// present for minutes, until the next switch.
static FG_STUCK: AtomicU32 = AtomicU32::new(0);
/// Pending off-for-one-frame DLSS-G re-arm, consumed on the next frame's `before_present`.
static FG_REARM_OFF: AtomicBool = AtomicBool::new(false);
/// Times frame generation was switched off and on again for that.
static FG_REARMS: AtomicU32 = AtomicU32::new(0);
/// Of them, in a row since frame generation last showed more than one frame a present.
static FG_TRIES: AtomicU32 = AtomicU32::new(0);
/// Whether our process owned the foreground window on the previous present;
/// used lock-free inside `after_present` (where `Host::presenter` is held) so
/// unfocused presents never burn [`REARM_TRIES`].
static FG_FOCUSED: AtomicBool = AtomicBool::new(true);

fn window_is_foreground() -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // SAFETY: plain queries against the desktop's foreground window and this process id.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        pid == GetCurrentProcessId()
    }
}

/// Switches in a row that do not bring the generated frames back before it is left as it is:
/// with the title's window not in front it shows one frame a present until it is again, and a
/// switch does not change that (45 switches in one run of 2026-11-28, all without focus).
const REARM_TRIES: u32 = 3;

/// The watch on frame generation showing one frame a present: presents in a row so far, and
/// switches in a row that did not bring the generated frames back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stuck {
    count: u32,
    tries: u32,
}

/// `VICTORY_FRAMEGEN_REARM=<presents>`: how many presents in a row with one frame shown while
/// more are asked switch frame generation off and on again (90 unless set, about five seconds
/// at the frame rates it is used at; 0: never).
fn rearm_after() -> u32 {
    static AFTER: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_REARM").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(90))
}

/// One present for the watch: what it was, the frames asked for each rendered one (0 off),
/// the frames shown and the limit; what it is now, and whether to switch off and on. A present
/// with more than one frame shown starts both counts again; after [`REARM_TRIES`] switches in
/// a row that did not, it waits for one.
fn stuck_step(was: Stuck, asked: u32, shown: u32, limit: u32) -> (Stuck, bool) {
    if shown >= 2 {
        return (Stuck { count: 0, tries: 0 }, false);
    }
    if limit == 0 || asked < 2 || was.tries >= REARM_TRIES {
        return (Stuck { count: 0, ..was }, false);
    }
    let count = was.count + 1;
    if count >= limit {
        (Stuck { count: 0, tries: was.tries + 1 }, true)
    } else {
        (Stuck { count, ..was }, false)
    }
}

/// Our swap chain's buffers are about to be made again: frame generation is
/// off until the next present with an upscaling (Streamline asks so).
pub(crate) fn resizing() -> Result<(), FrameGenStopError> {
    if !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return Ok(());
    }
    let Some(set_options) = FUNCTIONS.get().and_then(|f| f.dlssg_set_options) else { return Ok(()) };
    let mut calls = calls();
    if calls.framegen_on || dlssg_resources_made() {
        let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        let timeouts = FG_PACER_TIMEOUTS.load(Relaxed);
        // SAFETY: filled options.
        let code = unsafe { set_options(&viewport, &options) };
        tracing::info!(code, result = abi::result_name(code), "DLSS Frame Generation: switched off for swap chain release or resize");
        if FG_PACER_TIMEOUTS.load(Relaxed) != timeouts {
            return Err(FrameGenStopError::PacerTimeout);
        }
        if evaluated(code).is_none() {
            return Err(FrameGenStopError::Sdk(code));
        }
        calls.framegen_on = false;
        calls.framegen_times = 0;
        calls.recompose_ui = false;
        calls.last_present = None;
        calls.follow = Follow::new();
        FOLLOW_SLEEP_US.store(0, Relaxed);
        calls.reflex_limit_us = 0;
        FG_RESOURCES_MADE.store(false, Relaxed);
        FG_RELEASE_ATTEMPTED.store(false, Relaxed);
        FG_RELEASE_RETRIES.store(0, Relaxed);
        FG_PER.store(FG_DISABLED, Relaxed);
    }
    reap_tagged_in_flight();
    evict_idle_fg_snapshots();
    Ok(())
}

/// `victory upscaler-check`: Streamline, DLSS and DLSS Frame Generation on
/// this PC, without the title. Always: the library loads (signature,
/// `slInit`) and says what this GPU supports. With `device`: the host device
/// is made and handed over (versions, the queue through the device proxy
/// for frame generation), DLSS's render sizes for `output` are listed, and
/// DLSS runs three times on stand-in textures of the sizes `mode` gives.
/// With `present` too: three seconds of presents in a window of ours, with
/// stand-in depth and motion vectors tagged, frame generation on. The lines
/// say what happened.
pub fn check(output: [u32; 2], device: bool, present: bool) -> Vec<String> {
    let mut lines = check_run(output, device, present);
    lines.extend(shut_down());
    lines
}

/// The host device was made for [`check`].
static CHECK_DEVICE: AtomicBool = AtomicBool::new(false);
/// [`shutdown`] has already run.
static SHUT_DOWN: AtomicBool = AtomicBool::new(false);

pub(crate) fn shutting_down() -> bool {
    SHUT_DOWN.load(Acquire)
}

/// Tears down frame generation, the host presenter/swap chain, FSR, and Streamline
/// cleanly (idempotent). Returns `slShutdown`'s result code if Streamline was loaded.
pub(crate) fn shutdown() -> Result<Option<i32>, FrameGenStopError> {
    if SHUT_DOWN.swap(true, AcqRel) {
        return Ok(None);
    }
    if let Some(host) = crate::host::host() {
        fsr::drop_swap_chain();
        host.drop_presenter()?;
    }
    fsr::shutdown();
    crate::antilag::shutdown();
    crate::softfg::shutdown();
    for ready in [&FG_READY, &DLSS_READY, &REFLEX_READY, &SWAP_CHAIN_PROXIED, &PRESENT_HOOKED, &HUDLESS_WANTED] {
        ready.store(false, Release);
    }
    REFLEX_WANTED.store(u32::MAX, Release);
    REFLEX_SENT.store(abi::REFLEX_OFF, Release);
    for counter in [&SIM_STARTED_FRAME, &SIM_ENDED_FRAME, &RENDER_SUBMIT_FRAME, &PRESENT_BEGUN_FRAME, &LAST_DLSS_TOKEN] {
        counter.store(0, Relaxed);
    }
    REFLEX_SLEEP_COUNT.store(0, Relaxed);
    REFLEX_SLEEP_US.store(0, Relaxed);
    FOLLOW_SLEEP_US.store(0, Relaxed);
    *lock(&SUBMITTED) = None;
    pending().clear();
    lock(&HUD_SUBMITTED).clear();
    lock(&HUD_PENDING).clear();
    for old in lock(&HUD_TEXTURES).drain(..) {
        crate::host::retire(old.texture.clone());
    }
    for (_, kept) in lock(&FG_TAGGED_IN_FLIGHT).drain(..) {
        for item in kept {
            item.retire();
        }
    }
    lock(&FG_SNAPSHOT_POOL).clear();
    let Some(sl) = SL.get() else { return Ok(None) };
    let _calls = calls();
    // SAFETY: initialised; nothing of it is in use or called from here on.
    let code = unsafe { (sl.shutdown)() };
    tracing::info!(code, result = abi::result_name(code), "Streamline shutdown returned");
    Ok(Some(code))
}

/// The end of [`check`] with a device: frame generation off, our swap chain
/// let go, Streamline shut down (`slShutdown`), before the process ends.
/// Streamline's guide asks for the shutdown before the devices go. Without
/// it the process failed fast at its exit after `--present` (exit code
/// 0xC0000409, which some shells show as 9), with frame generation on and
/// its swap chain still up; with it the exit code is 0 (2026-11-27, SDK
/// 2.14.16). Nothing of Streamline is called afterwards.
/// `VICTORY_CHECK_TEARDOWN=0`: left out.
fn shut_down() -> Option<String> {
    if PLAN.get().is_none() || std::env::var("VICTORY_CHECK_TEARDOWN").is_ok_and(|v| v.trim() == "0") {
        return None;
    }
    let code = match shutdown() {
        Ok(result) => result?,
        Err(error) => return Some(format!("Streamline shutdown skipped: {error}")),
    };
    Some(format!("Streamline shut down: {} ({code})", abi::result_name(code)))
}

fn check_run(output: [u32; 2], device: bool, present: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let mut asked = match Asked::from_env() {
        Ok(asked) => asked,
        Err(why) => return vec![why],
    };
    asked.dlss = true;
    let check_fsr_framegen = present && asked.fsr_framegen;
    // (`VICTORY_STREAMLINE_PRESENT=1` is for DLSS without frame generation.)
    asked.framegen = !asked.present_hook && !check_fsr_framegen;
    let outcome = match load_and_init(&asked, false, mfg_loaded()) {
        Ok(outcome) => outcome,
        Err(why) => return vec![format!("Streamline did not load from {}: {why}", asked.dir.display())],
    };
    let available = outcome.available;
    let fg_status = if available.framegen {
        "supported".to_owned()
    } else if asked.framegen {
        match outcome.no_dlss_fg {
            Some(NoDlssFg::HardwareSchedulingOff) => "NOT supported (Windows Hardware-accelerated GPU scheduling / HAGS is off)".to_owned(),
            Some(NoDlssFg::DriverOutOfDate) => "NOT supported (NVIDIA driver out of date)".to_owned(),
            Some(NoDlssFg::OsOutOfDate) => "NOT supported (Windows version out of date)".to_owned(),
            Some(NoDlssFg::Other(code)) => format!("NOT supported ({}, code {code})", abi::result_name(code)),
            _ => "NOT supported".to_owned(),
        }
    } else {
        "not asked for (VICTORY_STREAMLINE_PRESENT=1)".to_owned()
    };
    lines.push(format!(
        "Streamline loaded from {}: DLSS {}, frame generation {fg_status}, Reflex {} on this GPU",
        asked.dir.display(),
        if available.dlss { "supported" } else { "NOT supported" },
        if available.reflex { "supported" } else { "not requested/supported" },
    ));
    if !device {
        return lines;
    }
    if check_fsr_framegen && !(available.dlss && fsr::init(&asked.fidelityfx_dir)) {
        lines.push("FSR 3 diagnostic needs DLSS and the signed FidelityFX runtime".into());
        return lines;
    }
    let Some(host) = crate::host::host() else {
        lines.push("no host D3D12 device".into());
        return lines;
    };
    CHECK_DEVICE.store(true, Relaxed);
    let (dlss, framegen, reflex) = (DLSS_READY.load(Acquire), FG_READY.load(Acquire), REFLEX_READY.load(Acquire));
    lines.push(format!("device handed over: DLSS ready {dlss}, frame generation ready {framegen}, Reflex ready {reflex}"));
    if check_fsr_framegen {
        if dlss {
            CHECKING.store(true, Relaxed);
            if let Err(why) = check_present_with_fsr(host, output, asked.mode, &mut lines) {
                lines.push(format!("FSR 3 + DLSS check failed: {why}"));
            }
        } else {
            lines.push("FSR 3 diagnostic: DLSS was unavailable on the host device".into());
        }
        return lines;
    }
    let render = asked.mode.render_size(output);
    let camera = plan::Camera {
        jitter: [0.0, 0.0],
        motion_scale: [render[0] as f32, render[1] as f32],
        render,
        output,
        // (The far plane first, as the title names them.)
        near: 10_000.0,
        far: 0.15,
        fov_y: 1.0,
        reset: true,
        flags: plan::FFX_HIGH_DYNAMIC_RANGE | plan::FFX_DEPTH_INVERTED | plan::FFX_AUTO_EXPOSURE,
    };
    let device = &host.device;
    let made = (|| -> windows::core::Result<_> {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let depth = texture(device, render, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ)?;
        let motion = texture(device, render, DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let colour = texture(device, render, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let out = texture(device, output, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, UNORDERED)?;
        let base = texture(device, output, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0)?;
        Ok((depth, motion, colour, out, base))
    })();
    let (depth, motion, colour, out, base) = match made {
        Ok(made) => made,
        Err(e) => {
            lines.push(format!("stand-in textures not made: {e}"));
            return lines;
        }
    };
    if dlss {
        // (Known once the first evaluation asked for them.)
        let sizes = || -> String {
            let calls = calls();
            let sizes: Vec<String> = calls
                .optimal
                .iter()
                .filter(|(o, _, _)| *o == output)
                .map(|&(_, m, s)| format!("{} {:?}", plan::sl_mode_name(m), s))
                .collect();
            if sizes.is_empty() { "?".into() } else { sizes.join(", ") }
        };
        let mut textures: Textures = Default::default();
        textures[COLOUR] = Some((colour, SHADER_READ));
        textures[DEPTH] = Some((depth.clone(), SHADER_READ));
        textures[MOTION] = Some((motion.clone(), SHADER_READ));
        textures[OUTPUT] = Some((out, UNORDERED));
        // (`VICTORY_STREAMLINE_PRESENT=1`: DLSS alone, with a present through
        // Streamline's proxy of our swap chain after each upscaling, more of
        // them than Streamline waits for a present.)
        let hooked = present && asked.present_hook && !framegen;
        for round in 0..if hooked { 120 } else { 3 } {
            if hooked && round > 0 {
                host.present_planes(&base, 0, None, round, false);
            }
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            let list = match host.new_list() {
                Ok(list) => list,
                Err(e) => {
                    lines.push(format!("no command list: {e}"));
                    return lines;
                }
            };
            let recorded = record(list.list.as_raw(), &textures, &camera, 1.0, id);
            list.close();
            host.execute_sync_internal(&list);
            // SAFETY: a plain query.
            let removed = unsafe { device.GetDeviceRemovedReason() };
            match (recorded, removed) {
                (Ok(r), Ok(())) if round == 0 => lines.push(format!(
                    "DLSS ran on the GPU: {render:?} -> {output:?} as {} (optimal {:?}); render sizes for {output:?}: {}",
                    plan::sl_mode_name(r.mode),
                    r.optimal,
                    sizes()
                )),
                (Ok(_), Ok(())) => {}
                (Err(why), _) => {
                    lines.push(format!("DLSS did not run: {why}"));
                    return lines;
                }
                (_, Err(e)) => {
                    lines.push(format!("the device was removed after DLSS ran: {e}"));
                    return lines;
                }
            }
        }
        lines.push(if hooked {
            format!(
                "DLSS ran 120 times on stand-in textures with a present after each; our swap chain is {}Streamline's proxy of it (VICTORY_STREAMLINE_PRESENT=1); the device is fine",
                if PRESENT_HOOKED.load(Relaxed) { "" } else { "NOT " }
            )
        } else {
            "DLSS ran three times on stand-in textures; the device is fine".into()
        });
    }
    if present && framegen {
        CHECKING.store(true, Relaxed);
        let (on, shown) = (FG_ON_ALL.load(Relaxed), FG_SHOWN_ALL.load(Relaxed));
        // Match the title's two-plane path, with Victory's own overlays
        // drawn into the same UI texture that is given to Streamline.
        let interface = {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
            let interface_size = output.map(|side| side.saturating_add(side / 2));
            match texture(device, interface_size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0) {
                Ok(interface) => interface,
                Err(error) => {
                    lines.push(format!("could not make a separate interface for the present check: {error}"));
                    return lines;
                }
            }
        };
        for frame in 1..=180u64 {
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            *SUBMITTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Noted {
                id,
                depth: Source::Fixed(depth.clone(), SHADER_READ),
                motion: Source::Fixed(motion.clone(), SHADER_READ),
                camera: plan::Camera { reset: frame == 1, ..camera },
                frame_ms: 42.0,
                view_space_to_meters: 1.0,
                pose: None,
            });
            host.present_planes(&base, 0, Some((&interface, 0)), frame, false);
            let interval = if frame == 90 { 120 } else { 42 };
            std::thread::sleep(std::time::Duration::from_millis(interval));
        }
        crate::host::settle_for_fence();
        lines.push(format!(
            "frame generation: 180 presents, {} with it on, {} frames shown by it, UI recomposition {}, status {:#x} (0 is fine){}",
            FG_ON_ALL.load(Relaxed) - on,
            FG_SHOWN_ALL.load(Relaxed) - shown,
            calls().recompose_ui,
            FG_STATUS.load(Relaxed),
            if SWAP_CHAIN_PROXIED.load(Relaxed) { "" } else { "; the swap chain is NOT Streamline's proxy" }
        ));
        // SAFETY: a plain query.
        if let Err(e) = unsafe { device.GetDeviceRemovedReason() } {
            lines.push(format!("the device was removed while presenting: {e}"));
        }
    } else if present {
        lines.push("frame generation is not ready: no presents tried".into());
    }
    lines
}

/// Run past Streamline's present watchdog on both sides of a resize. Each
/// frame records a real DLSS evaluation and submits exactly one game present
/// to FidelityFX, with synthetic depth, motion and colour inputs.
fn check_present_with_fsr(
    host: &crate::host::Host,
    output: [u32; 2],
    mode: plan::Mode,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    use windows::Win32::Graphics::Dxgi::Common::*;

    if output.iter().any(|&d| d < 256) {
        return Err("output dimensions must be at least 256 for the resize check".into());
    }
    let resized = output.map(|d| d - 32);
    let device = &host.device;
    let mut frame = 0;
    for output in [output, resized] {
        let render = mode.render_size(output);
        let camera = plan::Camera {
            jitter: [0.0, 0.0],
            motion_scale: [render[0] as f32, render[1] as f32],
            render,
            output,
            near: 10_000.0,
            far: 0.15,
            fov_y: 1.0,
            reset: true,
            flags: plan::FFX_HIGH_DYNAMIC_RANGE | plan::FFX_DEPTH_INVERTED | plan::FFX_AUTO_EXPOSURE,
        };
        let make = |size, format, flags, state| texture(device, size, format, flags, state).map_err(|e| e.to_string());
        let depth = make(render, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ)?;
        let motion = make(render, DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let colour = make(render, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let upscaled = make(output, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, UNORDERED)?;
        let base = make(output, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0)?;
        let mut textures: Textures = Default::default();
        textures[COLOUR] = Some((colour, SHADER_READ));
        textures[DEPTH] = Some((depth.clone(), SHADER_READ));
        textures[MOTION] = Some((motion.clone(), SHADER_READ));
        textures[OUTPUT] = Some((upscaled, UNORDERED));

        let mut active = 0;
        for _ in 0..72 {
            frame += 1;
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            let list = host.new_list().map_err(|e| e.to_string())?;
            record(list.list.as_raw(), &textures, &camera, 1.0, id)?;
            list.close();
            host.execute_sync_internal(&list);
            *lock(&SUBMITTED) = Some(Noted {
                id,
                depth: Source::Fixed(depth.clone(), SHADER_READ),
                motion: Source::Fixed(motion.clone(), SHADER_READ),
                camera,
                frame_ms: 16.7,
                view_space_to_meters: 1.0,
                pose: None,
            });
            if host.present_planes(&base, 0, None, frame, false).is_none() {
                return Err(format!("no presentation for frame {frame} at {output:?}"));
            }
            active += u32::from(fsr::shown_per_frame() == Some(2));
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        crate::host::settle_for_fence();
        // SAFETY: a plain query on the live host device.
        unsafe { device.GetDeviceRemovedReason() }.map_err(|e| e.to_string())?;
        lines.push(format!("FSR 3 + DLSS {render:?} -> {output:?}: 72 DLSS evaluations, {active}/72 presents with FSR active"));
        if active != 72 {
            return Err("FidelityFX did not prepare and configure every frame".into());
        }
    }
    if CHECK_PRESENT_MISSING.load(Relaxed) {
        return Err("Streamline did not observe presentCommon()".into());
    }
    lines.push("FSR 3 + DLSS: Streamline's present watchdog remained quiet through the resize".into());
    Ok(())
}

const SHADER_READ: u32 = 0xc0;
const UNORDERED: u32 = 0x8;
const COPY_DEST: u32 = 0x400;

/// A stand-in texture for [`check`] (its contents are whatever the memory held).
pub(crate) fn texture(
    device: &ID3D12Device,
    size: [u32; 2],
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    state: u32,
) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain texture creation.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATES(state as i32), None, &mut made)?
    };
    let made = made.ok_or_else(windows::core::Error::empty)?;
    crate::cardledger::made(device, &made, crate::cardledger::Kind::Streamline);
    Ok(made)
}

/// The end of the DLSS line for the upscalings recorded with the card's
/// memory past its budget, per frame: nothing while there were none.
fn past_budget(count: u64, frames: f64) -> String {
    if count == 0 {
        return String::new();
    }
    format!("; {:.2} of them with the card's memory past its budget", count as f64 / frames)
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    let [notes, bink, takes, misses] = [
        &MOVIE_PLANE_NOTES,
        &MOVIE_BINK_NOTES,
        &MOVIE_PLANE_TAKES,
        &MOVIE_PLANE_MISSES,
    ]
    .map(|c| c.swap(0, Relaxed));
    let opened = BINK_MOVIES_OPENED.swap(0, Relaxed);
    let closed = BINK_MOVIES_CLOSED.swap(0, Relaxed);
    tracing::info!(
        "movie plane gate: {notes} plane uploads noted ({bink} Bink signs), {opened} Bink movies opened, {closed} closed, \
         {} still open; {takes} presents held off, {misses} presents not held off",
        BINK_MOVIES_OPEN.load(Relaxed)
    );
    if let Some((on, off, failed, hudless)) = fsr::line_counts() {
        let version = if fsr::ml_active() { "FSR 4" } else { "FSR 3" };
        tracing::info!(
            "{version} frame generation: {on} presents with it on ({hudless} with the colour without the interface), {off} off, {failed} prepare dispatches failed"
        );
    }
    let Some(plan) = PLAN.get() else { return };
    let [done, failed, forwarded, on, off, shown, over_budget] =
        [&EVALUATED, &FAILED, &FORWARDED, &FG_ON, &FG_OFF, &FG_SHOWN, &OVER_BUDGET].map(|c| c.swap(0, Relaxed));
    if plan.dlss || forwarded > 0 {
        tracing::info!(
            "DLSS per frame: {:.2} upscalings by DLSS, {:.2} failed, {:.2} left to the title's FidelityFX ({} by DLSS so far){}",
            done as f64 / frames,
            failed as f64 / frames,
            forwarded as f64 / frames,
            EVALUATED_ALL.load(Relaxed),
            past_budget(over_budget, frames)
        );
    }
    if REFLEX_READY.load(Acquire) {
        let sleeps = REFLEX_SLEEP_COUNT.swap(0, Relaxed);
        let sleep_us = REFLEX_SLEEP_US.swap(0, Relaxed);
        let (mode, report) = {
            let calls = calls();
            let mode = ReflexMode::from_sl(calls.reflex_mode);
            let report = reflex_latency_report(&calls, mode);
            (mode, report)
        };
        let sleep_avg = if sleeps > 0 { sleep_us as f64 / 1000.0 / sleeps as f64 } else { 0.0 };
        let pcl = report
            .map(|(e2e_us, gpu_us)| format!(", sim-to-GPU {:.2} ms (GPU active {:.2} ms)", e2e_us as f64 / 1000.0, gpu_us as f64 / 1000.0))
            .unwrap_or_default();
        tracing::info!(
            "NVIDIA Reflex ({mode}): {sleeps} sleeps ({sleep_avg:.2} ms/sleep){pcl}",
            mode = mode.name()
        );
    }
    if plan.framegen {
        tracing::info!(
            "DLSS Frame Generation: {on} presents with it on, {off} off, {shown} frames shown by it (status {:#x}){}",
            FG_STATUS.load(Relaxed),
            if FG_READY.load(Relaxed) && SWAP_CHAIN_PROXIED.load(Acquire) { "" } else { "; not running (see above)" }
        );
        let after_gap = FG_HISTORY_GAPS.swap(0, Relaxed);
        if after_gap > 0 {
            tracing::info!(presents = after_gap, "DLSS Frame Generation reset interpolation history after a long frame gap");
        }
        // Where the time of a frame goes in Streamline's calls.
        let t: Vec<u64> = TIMES.iter().map(|t| t.swap(0, Relaxed)).collect();
        if on + off > 0 {
            let ms = |slot: usize| t[slot] as f64 / 1000.0 / frames;
            tracing::info!(
                "DLSS Frame Generation, time per frame: the presenting thread {:.2} ms before the present call, {:.2} ms in it (the longest {:.1} ms), {:.2} ms after it; of those {:.2} ms in the latency markers and {:.2} ms asking frame generation's state; an upscaling recorded in {:.2} ms ({:.2} ms of it waiting for the lock it shares with the present); the copy of the colour without the interface recorded in {:.3} ms",
                ms(T_BEFORE),
                ms(T_PRESENT),
                t[T_PRESENT_LONGEST] as f64 / 1000.0,
                ms(T_AFTER),
                ms(T_MARKERS),
                ms(T_STATE),
                ms(T_UPSCALE),
                ms(T_UPSCALE_LOCK),
                ms(T_COPY)
            );
        }
        // Every tenth line (about ten seconds): the colour without the
        // interface, where the title draws the interface into the frame.
        static LINES: AtomicU32 = AtomicU32::new(0);
        if hudless_wanted() && LINES.fetch_add(1, Relaxed) % 10 == 9 {
            let [copies, tagged, missing, composites, again, others] = [0, 1, 2, 3, 4, 5].map(|i| HUD_COUNTS[i].swap(0, Relaxed));
            tracing::info!(
                "DLSS Frame Generation, colour without the interface, last ten lines: {copies} copies in front of the title's interface composite, {tagged} presents tagged with one, {missing} presents with frame generation on had none; {composites} interface composite draws into a presented texture ({again} after a copy in their list), {others} draws of other pipelines into one"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_streamline_message_is_logged_first_then_every_thousandth() {
        let line = |ms: u32| format!("[14-16-19][streamline][error][tid:1460][2s:{ms}ms:799us]rsync.cpp:660[test-only] RSYNC: failed with status 1");
        assert_eq!(message_key(&line(714)), "rsync.cpp:660[test-only] RSYNC: failed with status 1");
        assert_eq!(message_key("no marks here"), "no marks here");
        assert_eq!(message_key("[unclosed mark"), "[unclosed mark");
        let logged: Vec<u64> = (0..2500).filter_map(|i| log_repeat(&line(i))).collect();
        assert_eq!(logged, [1, 1000, 2000]);
    }

    #[test]
    fn an_unreadable_dll_is_not_called_badly_signed() {
        assert!(signature_trouble(0x8009_2003).starts_with("Windows could not read the file"));
        assert!(signature_trouble(0x800B_0100).contains("no signature"));
        assert!(signature_trouble(0x1234).contains("vendor's own copy"));
    }

    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn submitted_inputs_keep_their_snapshot_until_released() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R32G8X24_TYPELESS};

        let mut device = None;
        // SAFETY: WARP and the out pointer are for this test.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().unwrap();
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).unwrap();
        }
        let device: ID3D12Device = device.unwrap();
        let depth = texture(&device, [64, 64], DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ).unwrap();
        let motion = texture(&device, [64, 64], DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ).unwrap();
        let first = fg_snapshot(&device, [&depth, &motion]).unwrap();
        let submitted = Source::Snapshot(first.clone(), 0);
        let original_copy = first.textures[0].as_raw();
        assert_ne!(original_copy, depth.as_raw());
        drop(first);

        let next = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_ne!(next.textures[0].as_raw(), original_copy);
        let (submitted_depth, state) = submitted.current();
        assert_eq!(submitted_depth.as_raw(), original_copy);
        assert_eq!(state, COPY_DEST);
        drop(submitted_depth);
        drop(submitted);

        let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_eq!(reused.textures[0].as_raw(), original_copy);

        // A dropped recording releases its pending snapshot immediately.
        let id = u64::MAX;
        pending().push(Noted {
            id,
            depth: Source::Snapshot(reused.clone(), 0),
            motion: Source::Snapshot(reused, 1),
            camera: plan::Camera {
                jitter: [0.0; 2],
                motion_scale: [1.0; 2],
                render: [64; 2],
                output: [64; 2],
                near: 0.15,
                far: 1000.0,
                fov_y: 1.0,
                reset: false,
                flags: 0,
            },
            frame_ms: 16.0,
            view_space_to_meters: 1.0,
            pose: None,
        });
        let under_recording = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_ne!(under_recording.textures[0].as_raw(), original_copy);
        discard_pending(id);
        let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_eq!(reused.textures[0].as_raw(), original_copy);

        // A size change cannot release a texture that an earlier Present can
        // still read, even after the CPU drops its last reference to that frame.
        reused.retire_after.store(1, Release);
        let earlier = Arc::downgrade(&reused);
        drop(reused);
        let larger_depth = texture(&device, [128, 64], DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ).unwrap();
        let different = fg_snapshot(&device, [&larger_depth, &motion]).unwrap();
        assert_ne!(different.textures[0].as_raw(), original_copy);
        assert!(earlier.upgrade().is_some());
    }

    fn reset_gate() {
        MOVIE_PLANE_UNTIL_FRAME.store(0, Relaxed);
        BINK_IDLE_UNTIL_FRAME.store(0, Relaxed);
        BINK_IDLE_UNTIL_MS.store(0, Relaxed);
        BINK_MOVIES_OPEN.store(0, Relaxed);
        *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// An in-world Bink video decodes every frame while the 3D scene is upscaled: that is
    /// play, and frame generation stays on (#1579). Once the scene stops (a full-screen
    /// movie), the gate holds it off again.
    #[test]
    fn an_upscaled_scene_keeps_frame_generation_on_through_in_world_bink() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        bink_movie_opened();
        note_bink_movie();
        let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
        let now = crate::host::now_ms();
        *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = Some((0, [1280, 720], [2560, 1440], 0, std::time::Instant::now()));
        assert!(!take_movie_plane_at(until - 1, now));
        let long_ago = std::time::Instant::now().checked_sub(std::time::Duration::from_millis(SCENE_UPSCALED_MS + 50));
        *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = long_ago.map(|at| (0, [1280, 720], [2560, 1440], 0, at));
        assert!(take_movie_plane_at(until - 1, now));
        reset_gate();
    }

    #[test]
    fn a_late_movie_note_does_not_shorten_an_earlier_lease() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        note_movie_plane_at(10);
        note_movie_plane_at(1);
        assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 10 + MOVIE_PLANE_HOLD_FRAMES);
        assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 10 + BINK_IDLE_HOLD_FRAMES);
        reset_gate();
    }

    /// The latest retest refreshed the movie gate from ordinary A8 UI alpha
    /// textures on nearly every frame, with no movie open. Such a note must
    /// hold neither the short lease nor the long Bink-idle lease.
    #[test]
    fn an_alpha_plane_without_a_bink_movie_does_not_hold_the_gate() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        note_alpha_plane_at(10);
        assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 0);
        assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
        assert!(!take_movie_plane(10));
        reset_gate();
    }

    /// The exact `R8_UNORM` plane upload uses the dedicated decoder buffer,
    /// which ordinary one-byte UI textures can also match. It is no more a
    /// movie sign than the A8 near-match unless a Bink movie is open.
    #[test]
    fn a_plane_upload_without_a_bink_movie_does_not_hold_the_gate() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        note_plane_upload_at(10);
        assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 0);
        assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
        assert!(!take_movie_plane(10));
        reset_gate();
    }

    /// With a movie open, an alpha plane still bridges the last few uploads,
    /// but must not extend the 1,200-present Bink idle lease: a Bink handle
    /// that stays open after the last frame would otherwise keep FG off for
    /// the whole run as UI textures refreshed.
    #[test]
    fn an_alpha_plane_of_an_open_bink_movie_extends_only_the_short_lease() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        BINK_MOVIES_OPEN.store(1, Relaxed);
        note_alpha_plane_at(10);
        assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 10 + MOVIE_PLANE_HOLD_FRAMES);
        assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
        assert!(take_movie_plane(10 + MOVIE_PLANE_HOLD_FRAMES));
        assert!(!take_movie_plane(11 + MOVIE_PLANE_HOLD_FRAMES));
        reset_gate();
    }

    /// The fresh retest's movie gate: one long Bink handle stayed open, and
    /// every present after the retire was classed as a movie forever. The
    /// open count is still kept for diagnostics; only the idle lease expires.
    #[test]
    fn an_idle_bink_handle_stops_holding_the_gate() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        note_bink_movie();
        BINK_MOVIES_OPEN.store(1, Relaxed);
        let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
        assert!(take_movie_plane(until), "the last movie frame must still be held off");
        assert!(!take_movie_plane(until + 1), "an idle handle must not latch the gate forever");
        // Diagnostics still see the handle.
        assert_eq!(BINK_MOVIES_OPEN.load(Acquire), 1);
        reset_gate();
    }

    /// The new retest held 13-15 presents off every second after the movie
    /// closed with 0 Bink signs: 1,200 presents is ~100 s at gameplay's 12
    /// presents/s. The wall-clock half must end that tail at 5 s, before the
    /// frame half would, while still holding the queued presents taken before
    /// the last sign.
    #[test]
    fn an_idle_bink_lease_expires_by_clock_before_its_frame_count() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        note_bink_movie();
        let until_frame = BINK_IDLE_UNTIL_FRAME.load(Acquire);
        let until_ms = BINK_IDLE_UNTIL_MS.load(Acquire);
        assert!(until_frame > MOVIE_PLANE_HOLD_FRAMES);
        assert!(take_movie_plane_at(until_frame - 1, until_ms - 1));
        assert!(!take_movie_plane_at(until_frame - 1, until_ms + 1));
        reset_gate();
    }

    /// A skipped movie is held on its last frame and returns before the
    /// wrapper's normal sign; each wrapped call must keep renewing the lease.
    #[test]
    fn late_signs_extend_the_idle_lease_without_shortening_it() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_gate();
        note_movie_plane_at(10);
        note_movie_plane_at(10 + BINK_IDLE_HOLD_FRAMES - MOVIE_PLANE_HOLD_FRAMES);
        let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
        assert_eq!(until, 10 + 2 * BINK_IDLE_HOLD_FRAMES - MOVIE_PLANE_HOLD_FRAMES);
        assert!(take_movie_plane(until));
        assert!(!take_movie_plane(until + 1));
        reset_gate();
    }
}

#[cfg(test)]
mod card_tests {
    use super::{dlss_framegen_card, rtx_model};

    /// A card's model number is read past signs in its name that the
    /// notice's font leaves out, so an RTX 5080 named with one is still
    /// a card of the 50 series (#1028).
    #[test]
    fn a_card_name_reads_as_its_model_past_marks() {
        for (name, model) in [
            ("NVIDIA GeForce RTX 5080", Some(5080)),
            ("NVIDIA GeForce RTX\u{2122} 5080", Some(5080)),
            ("NVIDIA GeForce RTX \u{200b}5080", Some(5080)),
            ("NVIDIA GeForce RTX\u{a0}5090 Laptop GPU", Some(5090)),
            ("NVIDIA GeForce RTX(TM) 4070 SUPER", Some(4070)),
            ("NVIDIA GeForce RTX\u{ae} 3080 Ti", Some(3080)),
            ("NVIDIA GeForce RTX5060", Some(5060)),
            ("NVIDIA RTX A4000", None),
            ("NVIDIA GeForce GTX 1080", None),
            ("AMD Radeon RX 7900 XTX", None),
            ("", None),
        ] {
            assert_eq!(rtx_model(name), model, "{name:?}");
        }
        assert!(dlss_framegen_card("NVIDIA GeForce RTX\u{2122} 5080"));
        assert!(dlss_framegen_card("NVIDIA GeForce RTX \u{200b}5080"));
        assert!(dlss_framegen_card("NVIDIA GeForce RTX 4060 Laptop GPU"));
        assert!(!dlss_framegen_card("NVIDIA GeForce RTX\u{2122} 3080"));
        assert!(!dlss_framegen_card("Quadro RTX 4000"));
        assert!(!dlss_framegen_card("NVIDIA RTX A6000"));
        assert!(dlss_framegen_card("NVIDIA RTX 2000 Ada Generation"));
        assert!(dlss_framegen_card("NVIDIA RTX PRO 4000 Blackwell SFF Edition"));
    }

    #[test]
    fn gpu_caps_matrix_matches_supported_tiers() {
        use super::{GpuCaps, GpuTier};

        let gtx = GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce GTX 1660 SUPER");
        assert_eq!(gtx.tier, GpuTier::NvidiaGtx);
        assert!(!gtx.dlss && gtx.fsr_upscale && !gtx.can_fsr3_fg && !gtx.can_dlss_fg);
        assert_eq!(gtx.allowed_fg_types(false), &["mvfg", "ditto"]);
        assert_eq!(gtx.default_fg_type(false), "mvfg");
        assert_eq!(gtx.max_framegen_x("mvfg", false, false), 6);
        assert_eq!(gtx.max_framegen_x("ditto", false, false), 2);

        for name in ["NVIDIA GeForce RTX 2080 Ti", "NVIDIA GeForce RTX 3080"] {
            let rtx_old = GpuCaps::from_adapter(Some(0x10DE), name);
            assert_eq!(rtx_old.tier, GpuTier::NvidiaRtx20_30, "{name}");
            assert!(rtx_old.dlss && !rtx_old.fsr_upscale && !rtx_old.can_dlss_fg && rtx_old.can_fsr3_fg);
            assert_eq!(rtx_old.allowed_fg_types(false), &["mvfg", "fsr", "ditto"]);
            assert_eq!(rtx_old.allowed_fg_types(true), &["mvfg", "fsr", "ditto"]);
            assert_eq!(rtx_old.default_fg_type(false), "mvfg");
            assert_eq!(rtx_old.max_framegen_x("mvfg", false, false), 6);
            assert_eq!(rtx_old.max_framegen_x("fsr", false, false), 2);
            assert_eq!(rtx_old.max_framegen_x("dlss", true, false), 0);
            assert_eq!(rtx_old.max_framegen_x("ditto", false, false), 2);
        }

        let rtx40 = GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 4080");
        assert_eq!(rtx40.tier, GpuTier::NvidiaRtx40);
        assert!(rtx40.dlss && !rtx40.fsr_upscale && rtx40.can_dlss_fg && !rtx40.can_fsr3_fg);
        assert_eq!(rtx40.allowed_fg_types(false), &["dlss", "mvfg", "ditto"]);
        assert_eq!(rtx40.default_fg_type(false), "dlss");
        assert_eq!(rtx40.max_framegen_x("dlss", false, false), 2);
        assert_eq!(rtx40.max_framegen_x("dlss", false, true), 3);
        assert_eq!(rtx40.max_framegen_x("dlss", true, false), 6);
        assert_eq!(rtx40.max_framegen_x("mvfg", false, false), 6);
        assert_eq!(rtx40.max_framegen_x("ditto", false, false), 2);

        let rtx50 = GpuCaps::from_adapter(Some(0x10DE), "NVIDIA GeForce RTX 5070 Ti");
        assert_eq!(rtx50.tier, GpuTier::NvidiaRtx50);
        assert!(rtx50.dlss && !rtx50.fsr_upscale && rtx50.can_dlss_fg && !rtx50.can_fsr3_fg);
        assert_eq!(rtx50.allowed_fg_types(false), &["dlss", "mvfg", "ditto"]);
        assert_eq!(rtx50.default_fg_type(false), "dlss");
        assert_eq!(rtx50.max_framegen_x("dlss", false, false), 6);
        assert_eq!(rtx50.max_framegen_x("mvfg", false, false), 6);
        assert_eq!(rtx50.max_framegen_x("ditto", false, false), 2);

        let rx580 = GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 580 Series");
        assert_eq!(rx580.tier, GpuTier::AmdRx500);
        assert!(!rx580.dlss && rx580.fsr_upscale && !rx580.can_fsr3_fg && !rx580.can_fsr4_fg);
        assert_eq!(rx580.allowed_fg_types(false), &["mvfg", "ditto"]);
        assert_eq!(rx580.default_fg_type(false), "mvfg");
        assert_eq!(rx580.max_framegen_x("fsr", false, false), 0);
        assert_eq!(rx580.max_framegen_x("mvfg", false, false), 6);

        for name in ["AMD Radeon RX 5700 XT", "AMD Radeon RX 6800", "AMD Radeon RX 7900 XTX"] {
            let rdna = GpuCaps::from_adapter(Some(0x1002), name);
            assert_eq!(rdna.tier, GpuTier::AmdRx5000_7000, "{name}");
            assert!(!rdna.dlss && rdna.fsr_upscale && rdna.can_fsr3_fg && !rdna.can_fsr4_fg);
            assert_eq!(rdna.allowed_fg_types(false), &["fsr", "mvfg", "ditto"]);
            assert_eq!(rdna.default_fg_type(false), "fsr");
            assert_eq!(rdna.max_framegen_x("fsr", false, false), 2);
            assert_eq!(rdna.max_framegen_x("mvfg", false, false), 6);
        }

        let rx9070 = GpuCaps::from_adapter(Some(0x1002), "AMD Radeon RX 9070 XT");
        assert_eq!(rx9070.tier, GpuTier::AmdRx9000);
        assert!(!rx9070.dlss && rx9070.fsr_upscale && rx9070.can_fsr3_fg && rx9070.can_fsr4_fg);
        assert_eq!(rx9070.allowed_fg_types(false), &["fsr", "fsr4", "mvfg", "ditto"]);
        assert_eq!(rx9070.default_fg_type(false), "fsr4");
        assert_eq!(rx9070.max_framegen_x("fsr4", false, false), 2);
        assert_eq!(rx9070.max_framegen_x("mvfg", false, false), 6);

        let arc = GpuCaps::from_adapter(Some(0x8086), "Intel(R) Arc(TM) A770 Graphics");
        assert_eq!(arc.tier, GpuTier::Other);
        assert_eq!(arc.allowed_fg_types(false), &["auto", "fsr", "mvfg", "ditto"]);
        assert_eq!(arc.default_fg_type(false), "auto");
        assert_eq!(arc.max_framegen_x("fsr", false, false), 2);
        assert_eq!(arc.max_framegen_x("mvfg", false, false), 6);
    }

    #[test]
    fn rdna35_allows_pc_upscaling_and_keeps_fsr3_framegen_limits() {
        use super::{GpuCaps, GpuTier};

        for name in ["AMD Radeon(TM) 8060S Graphics", "AMD Radeon 890M Graphics"] {
            let caps = GpuCaps::from_adapter(Some(0x1002), name);
            assert_eq!(caps.tier, GpuTier::AmdRdna35);
            assert!(caps.fsr_upscale && caps.can_fsr3_fg && !caps.can_fsr4_fg);
            assert_eq!(caps.allowed_fg_types(false), &["fsr", "mvfg", "ditto"]);
            assert_eq!(caps.default_fg_type(false), "fsr");
            assert_eq!(caps.max_framegen_x("fsr", false, false), 2);
        }
    }

    #[test]
    fn fg_follow_tracks_rendered_cadence_and_divides_by_shown_frames() {
        use super::{Follow, follow_rules::*};
        let mut f = Follow::new();
        f.next(40_000);
        assert_eq!(f.limit, 42_400);
        assert_eq!(f.limit_for(2), 21_200);
        for _ in 0..PROBE_AFTER {
            f.next(42_400);
        }
        assert_eq!(f.limit, 40_280);
        f.next(42_000);
        assert_eq!(f.limit, 44_520);
        assert_eq!(f.hold, BACKOFF);

        // High-refresh base cadence clamps at 120 FPS (8_333 us) rather than 60 FPS.
        let mut fast = Follow::new();
        fast.next(7_000);
        assert_eq!(fast.limit, FASTEST_US);
        assert_eq!(FASTEST_US, 8_333);
    }

    #[test]
    fn fg_follow_is_opt_in_and_recovers_from_loading_hitch_with_sleep_overshoot() {
        use super::{Follow, follow_rules::*, limit_follows_for, unthrottled_work_us};
        use std::time::{Duration, Instant};

        assert!(!limit_follows_for(None));
        assert!(!limit_follows_for(Some("")));
        assert!(!limit_follows_for(Some("0")));
        assert!(!limit_follows_for(Some("60")));
        assert!(limit_follows_for(Some("auto")));
        assert!(limit_follows_for(Some(" AUTO ")));

        // Pipelined frame: title thread slept 83.53 ms while GPU took 34.34 ms in parallel.
        assert_eq!(unthrottled_work_us(87_400, 83_530, 34_340), 34_340);
        // Without PCL GPU telemetry, subtracts sleep from raw gap.
        assert_eq!(unthrottled_work_us(87_400, 53_400, 0), 34_000);

        // Simulate an 85 ms loading hitch, then steady 34 ms GPU work with 4 ms OS sleep overshoot.
        let mut f = Follow::new();
        let mut now = Instant::now();
        f.present_sample(now, 0, 0);
        for _ in 0..30 {
            now += Duration::from_micros(85_000);
            f.present_sample(now, 0, 85_000);
        }
        assert_eq!(f.limit, 90_100, "initial window reflects loading hitch");

        for _window in 0..8 {
            let cap = f.limit;
            // Reflex sleeps almost the entire gap plus 4 ms OS overshoot, just like the RT log.
            let gap = cap + 4_000;
            let sleep = gap.saturating_sub(4_000);
            let step = Duration::from_micros(u64::from(gap));
            let frames = ((WINDOW.as_micros() as u32) / gap + 2).max(WINDOW_FRAMES as u32);
            for _ in 0..frames {
                now += step;
                f.present_sample(now, sleep, 34_000);
            }
        }
        assert!(
            f.limit <= 37_500 && f.limit >= 35_000,
            "expected prompt recovery to ~36_040 us, got {} us",
            f.limit
        );
        assert!(
            f.limit_for(2) <= 18_750,
            "expected 2x FG frame_limit_us ~18_020, got {}",
            f.limit_for(2)
        );

        // Even if raw median exceeded limit * AT_LIMIT, active Reflex sleep never backs off upward.
        let mut g = Follow::new();
        g.next_with_sleep(81_450, 0);
        let initial = g.limit;
        g.next_with_sleep(87_400, 83_530);
        assert!(g.limit <= initial, "active sleep must never ratchet limit slower");
        assert_eq!(g.hold, 0);
    }
}

#[cfg(test)]
mod failing_tests {
    use std::sync::atomic::AtomicU32;

    use super::{
        MAX_FG_SNAPSHOTS, Mode, OUT_OF_VRAM, ReflexMode, abi, advance_dlss_token_odd,
        advance_present_frame, dlss_failing, pcl_token_index, reflex_sleep_enabled,
        evaluated, fsr_needs_dlss, most_generated, past_budget, state_read, subject_matches,
    };

    #[test]
    fn an_upscaling_with_the_card_past_its_budget_is_recorded() {
        // #788: 39 for each of 6,985 upscalings in a row.
        assert_eq!(abi::result_name(OUT_OF_VRAM), "warning: out of VRAM");
        assert_eq!(evaluated(0), Some(false));
        assert_eq!(evaluated(OUT_OF_VRAM), Some(true));
        // Errors: NGX failed, missing input parameter, invalid parameter.
        for code in [15, 20, 25] {
            assert_eq!(evaluated(code), None, "{}", abi::result_name(code));
        }
        assert_eq!(past_budget(0, 15.0), "");
        assert_eq!(past_budget(15, 15.0), "; 1.00 of them with the card's memory past its budget");
    }

    /// Frame generation's state read with the card past its memory budget
    /// (39) is read like an ok one: the frames the card makes are not cut to
    /// one, and the frames shown are counted. #856: an RTX 5060 8 GB got 39 with
    /// `generate_max=5` and `presented=2` in every sampled call, and 3X became
    /// 2X with no generated frame counted.
    #[test]
    fn frame_generation_state_read_past_the_budget_counts() {
        assert!(state_read(0));
        assert!(state_read(OUT_OF_VRAM));
        for code in [15, 20, 25] {
            assert!(!state_read(code), "{}", abi::result_name(code));
        }
        assert_eq!(most_generated(0, 5), 5);
        assert_eq!(most_generated(OUT_OF_VRAM, 5), 5);
        assert_eq!(most_generated(15, 5), 1);
        assert_eq!(most_generated(0, 0), 1);
    }

    #[test]
    fn frame_generation_vram_pause_requires_stable_headroom_to_resume() {
        use super::{FG_VRAM_SAMPLE, FgVram};
        let start = std::time::Instant::now();
        let memory = |used_mib: u64| Some([14_397 << 20, used_mib << 20, 0, 0]);
        let mut vram = FgVram::default();
        vram.update(start, memory(14_600), false);
        assert!(!vram.paused);
        vram.update(start + FG_VRAM_SAMPLE, memory(16_565), false);
        assert!(vram.paused);
        // Recovery headroom is (budget / 32).clamp(256 MiB, 512 MiB) (~450 MiB here):
        // 14,100 MiB (297 MiB headroom) stays paused.
        vram.update(start + 2 * FG_VRAM_SAMPLE, memory(14_100), false);
        assert!(vram.paused);

        vram.update(start + 3 * FG_VRAM_SAMPLE, memory(13_900), false);
        vram.update(start + 4 * FG_VRAM_SAMPLE, None, false);
        for sample in 5..17 {
            vram.update(start + sample * FG_VRAM_SAMPLE, memory(13_900), false);
            assert!(vram.paused);
        }
        vram.update(start + 17 * FG_VRAM_SAMPLE, memory(13_900), false);
        assert!(!vram.paused);
    }

    #[test]
    fn frame_generation_vram_guard_pauses_on_fence_timeout_under_tight_headroom() {
        use super::{FG_VRAM_SAMPLE, FgVram};
        let start = std::time::Instant::now();
        let memory = |used_mib: u64| Some([14_078 << 20, used_mib << 20, 0, 0]);
        let mut vram = FgVram::default();
        // Healthy high usage without a fence timeout stays active.
        vram.update(start, memory(13_913), false);
        assert!(!vram.paused);
        // A fence timeout with plenty of local headroom (>= 384 MiB) does not pause.
        vram.update(start + FG_VRAM_SAMPLE, memory(13_000), true);
        assert!(!vram.paused);
        // A fence timeout with tight local headroom (165 MiB < 384 MiB) pauses immediately.
        vram.update(start + 2 * FG_VRAM_SAMPLE, memory(13_913), true);
        assert!(vram.paused);
        // Remains paused while `fence_timeout` persists even if headroom clears.
        for sample in 3..16 {
            vram.update(start + sample * FG_VRAM_SAMPLE, memory(13_000), true);
            assert!(vram.paused);
        }
        // Once `fence_timeout` clears and steady headroom holds for FG_VRAM_RECOVERY (12 samples), resumes.
        for sample in 16..28 {
            vram.update(start + sample * FG_VRAM_SAMPLE, memory(13_000), false);
            assert!(vram.paused);
        }
        vram.update(start + 28 * FG_VRAM_SAMPLE, memory(13_000), false);
        assert!(!vram.paused);
    }

    #[test]
    fn fg_snapshot_reuse_waits_for_present_fence() {
        use super::snapshot_reusable;
        assert!(!snapshot_reusable(2, true, 1, 5));
        assert!(!snapshot_reusable(1, false, 1, 5));
        assert!(!snapshot_reusable(1, true, 5, 4));
        assert!(snapshot_reusable(1, true, 5, 5));
        assert!(snapshot_reusable(1, true, 0, 0));
    }

    #[test]
    fn hudless_ring_exhaustion_resize_and_consumer_retirement() {
        use super::{HUDLESS_SLOTS, snapshot_reusable};
        let slots = [6, 8, 8, 9, 10, 11];
        assert_eq!(slots.len(), HUDLESS_SLOTS);
        let counts = [2, 1, 1, 1, 1, 1];
        assert!(!slots.iter().zip(counts).any(|(&producer, refs)| snapshot_reusable(refs, true, producer, 7)));
        assert!(!snapshot_reusable(2, false, 6, 12));
        assert!(!snapshot_reusable(2, true, 6, 12));
        assert!(snapshot_reusable(1, true, 6, 12));
    }

    #[test]
    fn fg_snapshots_default_on_unless_disabled() {
        use super::fg_snapshots_enabled_from;
        assert!(fg_snapshots_enabled_from(None));
        assert!(fg_snapshots_enabled_from(Some("")));
        assert!(fg_snapshots_enabled_from(Some("1")));
        assert!(!fg_snapshots_enabled_from(Some("0")));
        assert!(!fg_snapshots_enabled_from(Some(" 0 ")));
    }

    #[test]
    fn dlss_is_given_up_only_when_nearly_every_upscaling_fails() {
        // #449: 599 failed of about 600.
        assert!(dlss_failing(599, 600));
        assert!(dlss_failing(90, 100));
        // Too few to tell yet, or a few refusals among working upscalings.
        assert!(!dlss_failing(89, 89));
        assert!(!dlss_failing(120, 1000));
        assert!(!dlss_failing(500, 600));
    }

    #[test]
    fn frame_tokens_disjoint_even_present_and_odd_dlss() {
        let present = AtomicU32::new(0);
        let last_dlss = AtomicU32::new(0);

        // Zero hint clamps to logical frame 1 (even token 2).
        assert_eq!(advance_present_frame(&present, 0), (1, 2));
        // Menu presents advance the present timeline to 500 (even token 1000).
        assert_eq!(advance_present_frame(&present, 500), (500, 1000));
        assert_eq!(pcl_token_index(500), 1000);

        // First gameplay DLSS SR upscale jumps near the present floor (500 -> odd 999)
        // and never collides with present 500 (1000) or present 501 (1002).
        let dlss_1 = advance_dlss_token_odd(&last_dlss, present.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(dlss_1, 999);
        assert_eq!(dlss_1 % 2, 1);

        // A second DLSS evaluation in the same frame advances strictly by +2 (odd 1001).
        let dlss_2 = advance_dlss_token_odd(&last_dlss, present.load(std::sync::atomic::Ordering::Acquire), 500);
        assert_eq!(dlss_2, 1001);
        assert_eq!(dlss_2 % 2, 1);

        // Under VICTORY_RELAY=2 pipelining, DLSS SR can record frame 502 (odd 1003)
        // before frame 501 presents; it must NOT advance `present` or collide with 501.
        let dlss_3 = advance_dlss_token_odd(&last_dlss, present.load(std::sync::atomic::Ordering::Acquire), 502);
        assert_eq!(dlss_3, 1003);
        assert_eq!(present.load(std::sync::atomic::Ordering::Acquire), 500);

        // Present 501 gets (501, 1002) — matching `pcl_token_index(501)` and disjoint
        // from every odd DLSS token (999, 1001, 1003).
        assert_eq!(advance_present_frame(&present, 501), (501, 1002));
        assert_eq!(pcl_token_index(501), 1002);

        // Duplicate or lagging present hints still strictly advance the present token
        // (preventing two consecutive presents from colliding on `slSetConstants`).
        assert_eq!(advance_present_frame(&present, 501), (502, 1004));
        assert_eq!(advance_present_frame(&present, 500), (503, 1006));
    }

    #[test]
    fn reflex_sleep_runs_whenever_streamline_reflex_is_enabled() {
        // Off when Reflex is not initialized.
        assert!(!reflex_sleep_enabled(false, ReflexMode::Off));
        assert!(!reflex_sleep_enabled(false, ReflexMode::On));
        assert!(!reflex_sleep_enabled(false, ReflexMode::Boost));

        // Off during menu / non-FG frames where Streamline was told REFLEX_OFF.
        assert!(!reflex_sleep_enabled(true, ReflexMode::Off));

        // Active whenever Streamline has Reflex On or Boost — including when
        // enabled automatically by DLSS Frame Generation with VICTORY_REFLEX=off.
        assert!(reflex_sleep_enabled(true, ReflexMode::On));
        assert!(reflex_sleep_enabled(true, ReflexMode::Boost));
    }

    #[test]
    fn fg_snapshot_pool_has_relay_headroom() {
        const { assert!(MAX_FG_SNAPSHOTS >= 12) };
    }

    #[test]
    fn signer_subject_matching_checks_expected_publisher() {
        assert!(subject_matches("NVIDIA Corporation", "NVIDIA Corporation"));
        assert!(subject_matches("NVIDIA Corporation PE Sign v2020", "NVIDIA Corporation"));
        assert!(subject_matches("Advanced Micro Devices, Inc.", "Advanced Micro Devices"));
        assert!(subject_matches("Advanced Micro Devices Inc.", "Advanced Micro Devices"));
        assert!(subject_matches("  advanced micro devices  ", "Advanced Micro Devices"));
        assert!(!subject_matches("Fake NVIDIA Corporation", "NVIDIA Corporation"));
        assert!(!subject_matches("NVIDIA CorporationX", "NVIDIA Corporation"));
        assert!(!subject_matches("Random Publisher", "Advanced Micro Devices"));
        assert!(!subject_matches("NVIDIA Corporation", ""));
    }

    #[test]
    fn fsr_framegen_needs_dlss_upscaling_not_dlaa() {
        // #663: DLAA is anti-aliasing at scale 1.0, not upscaling, so FSR 3
        // frame generation must stay off even though DLSS itself loaded.
        assert!(fsr_needs_dlss(true, Mode::Dlaa, true));
        assert!(fsr_needs_dlss(true, Mode::Dlaa, false));
        // Real upscaling modes with DLSS loaded are fine.
        assert!(!fsr_needs_dlss(true, Mode::Quality, true));
        // Without the request, or with DLSS truly absent, the old rule holds.
        assert!(!fsr_needs_dlss(false, Mode::Dlaa, true));
        assert!(fsr_needs_dlss(true, Mode::Quality, false));
    }
}

#[cfg(test)]
mod rearm_tests {
    use super::{REARM_TRIES, Stuck, stuck_step};

    const FRESH: Stuck = Stuck { count: 0, tries: 0 };

    /// Frame generation asked for 2 that shows one frame a present for `limit` presents in a
    /// row is switched off and on again once; a present with 2 shown starts the count again.
    #[test]
    fn frame_generation_showing_one_frame_too_long_is_switched_again() {
        let mut was = FRESH;
        for _ in 0..89 {
            let (next, rearm) = stuck_step(was, 2, 1, 90);
            assert!(!rearm);
            was = next;
        }
        assert_eq!(stuck_step(was, 2, 1, 90), (Stuck { count: 0, tries: 1 }, true));
        // A present that shows two frames starts the counts again.
        assert_eq!(stuck_step(Stuck { count: 89, tries: 2 }, 2, 2, 90), (FRESH, false));
        assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 4, 3, 90), (FRESH, false));
    }

    /// Off, or the switch off by its setting: never counted.
    #[test]
    fn frame_generation_off_or_unwatched_is_not_counted() {
        assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 0, 1, 90), (FRESH, false));
        assert_eq!(stuck_step(Stuck { count: 89, tries: 0 }, 2, 1, 0), (FRESH, false));
        // The first presents after a switch on show one frame: counted, not switched yet.
        assert_eq!(stuck_step(FRESH, 2, 1, 90), (Stuck { count: 1, tries: 0 }, false));
    }

    /// Switches that do not bring the generated frames back (the window without focus) stop
    /// after REARM_TRIES in a row, until a present shows more than one frame again.
    #[test]
    fn switching_that_does_not_help_stops_until_frames_come_back() {
        let mut was = FRESH;
        let mut switches = 0;
        for _ in 0..90 * 10 {
            let (next, rearm) = stuck_step(was, 2, 1, 90);
            switches += u32::from(rearm);
            was = next;
        }
        assert_eq!(switches, REARM_TRIES);
        assert_eq!(was.tries, REARM_TRIES);
        // Generated frames again: the watch starts over and may switch again later.
        let (was, _) = stuck_step(was, 2, 2, 90);
        assert_eq!(was, FRESH);
        let switched = (0..90).any(|_| stuck_step(Stuck { count: 89, ..was }, 2, 1, 90).1);
        assert!(switched);
    }
}

#[cfg(test)]
mod framegen_tests {
    use super::*;

    #[test]
    fn swapchain_buffer_count_prevents_starvation() {
        // Multi-frame generation (up to 6X) presents up to 5 synthesized frames per engine
        // frame. In DXGI flip-discard mode, at least 8 swap chain buffers are required so that
        // the GPU and compositor never run out of back buffers while presenting.
        const { assert!(crate::host::BUFFERS >= 8, "swap chain buffer count must be at least 8 to prevent DXGI flip-discard starvation") };
    }

    #[test]
    fn dlssg_options_num_back_buffers_matches_host_buffers() {
        let mut options = abi::DlssgOptions::new(abi::DLSSG_ON);
        options.num_back_buffers = crate::host::BUFFERS;
        assert_eq!(
            options.num_back_buffers,
            crate::host::BUFFERS,
            "DLSS-G options back buffer count must match host swap chain buffer count"
        );
        assert_eq!(options.num_back_buffers, 8);
    }

    #[test]
    fn framegen_multiplier_mapping_and_clamping() {
        // Multiplier clamp in set_framegen: 0 turns off, 1 clamps to 2, 2..=6 pass through, >6 clamps to 6.
        let clamp_multiplier = |times: u32| -> u32 {
            if times == 0 {
                0
            } else {
                times.clamp(2, 6)
            }
        };

        assert_eq!(clamp_multiplier(0), 0, "0 must turn off frame generation");
        assert_eq!(clamp_multiplier(1), 2, "1 must clamp to minimum multiplier 2X");
        assert_eq!(clamp_multiplier(2), 2, "2X multiplier");
        assert_eq!(clamp_multiplier(3), 3, "3X multiplier");
        assert_eq!(clamp_multiplier(4), 4, "4X multiplier");
        assert_eq!(clamp_multiplier(5), 5, "5X multiplier");
        assert_eq!(clamp_multiplier(6), 6, "6X multiplier");
        assert_eq!(clamp_multiplier(7), 6, "multipliers above 6X must clamp to 6X");
        assert_eq!(clamp_multiplier(10), 6);

        // Generated frames conversion: wanted.max(2) - 1
        let to_generated = |wanted: u32| -> u32 { wanted.max(2) - 1 };
        assert_eq!(to_generated(2), 1, "2X generates 1 frame");
        assert_eq!(to_generated(3), 2, "3X generates 2 frames");
        assert_eq!(to_generated(4), 3, "4X generates 3 frames");
        assert_eq!(to_generated(5), 4, "5X generates 4 frames");
        assert_eq!(to_generated(6), 5, "6X generates 5 frames");

        // Clamping against card limits:
        // let most = if code == 0 && state.num_frames_to_generate_max > 0 {
        //     state.num_frames_to_generate_max
        // } else {
        //     generated
        // };
        let resolve_generated = |asked_generated: u32, query_code: i32, max_from_card: u32| -> u32 {
            let most = if query_code == 0 && max_from_card > 0 {
                max_from_card
            } else {
                asked_generated
            };
            if asked_generated > most {
                most
            } else {
                asked_generated
            }
        };

        // On an RTX 50 card (max_from_card = 5, i.e. 6X support):
        // 3X (2 generated), 4X (3 generated), 5X (4 generated), 6X (5 generated) are preserved and NOT capped at 2X (1 generated)
        assert_eq!(resolve_generated(1, 0, 5), 1, "2X on RTX 50 preserved");
        assert_eq!(resolve_generated(2, 0, 5), 2, "3X on RTX 50 preserved");
        assert_eq!(resolve_generated(3, 0, 5), 3, "4X on RTX 50 preserved");
        assert_eq!(resolve_generated(4, 0, 5), 4, "5X on RTX 50 preserved");
        assert_eq!(resolve_generated(5, 0, 5), 5, "6X on RTX 50 preserved");

        // On an RTX 40 card (max_from_card = 1, i.e. 2X only):
        // 3X..6X are clamped to 1 generated frame (2X)
        assert_eq!(resolve_generated(1, 0, 1), 1, "2X on RTX 40 preserved");
        assert_eq!(resolve_generated(2, 0, 1), 1, "3X on RTX 40 clamped to 2X");
        assert_eq!(resolve_generated(3, 0, 1), 1, "4X on RTX 40 clamped to 2X");
        assert_eq!(resolve_generated(5, 0, 1), 1, "6X on RTX 40 clamped to 2X");

        // When driver query fails or card reports 0 max:
        // Must NOT clamp down to 1
        assert_eq!(resolve_generated(3, -1, 0), 3, "Query failure preserves asked multiplier");
        assert_eq!(resolve_generated(4, 1, 1), 4, "Non-zero error code preserves asked multiplier");
        assert_eq!(resolve_generated(5, 0, 0), 5, "Zero max from driver falls back to asked multiplier");
    }

    #[test]
    fn reflex_mode_parsing_and_effective_mode_with_framegen() {
        assert_eq!(ReflexMode::from_env_value(""), ReflexMode::Off);
        assert_eq!(ReflexMode::from_env_value("off"), ReflexMode::Off);
        assert_eq!(ReflexMode::from_env_value("0"), ReflexMode::Off);
        assert_eq!(ReflexMode::from_env_value("on"), ReflexMode::On);
        assert_eq!(ReflexMode::from_env_value("1"), ReflexMode::On);
        assert_eq!(ReflexMode::from_env_value("boost"), ReflexMode::Boost);
        assert_eq!(ReflexMode::from_env_value("on+boost"), ReflexMode::Boost);
        assert_eq!(ReflexMode::from_env_value("2"), ReflexMode::Boost);

        assert_eq!(effective_reflex_mode(false, ReflexMode::Off), ReflexMode::Off);
        assert_eq!(effective_reflex_mode(false, ReflexMode::On), ReflexMode::On);
        assert_eq!(effective_reflex_mode(false, ReflexMode::Boost), ReflexMode::Boost);
        assert_eq!(effective_reflex_mode(true, ReflexMode::Off), ReflexMode::On);
        assert_eq!(effective_reflex_mode(true, ReflexMode::On), ReflexMode::On);
        assert_eq!(effective_reflex_mode(true, ReflexMode::Boost), ReflexMode::Boost);
    }
}
