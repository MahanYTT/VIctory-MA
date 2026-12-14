//! NVIDIA DLSS or AMD FSR in place of the title's FidelityFX upscaler
//! (on by default; `VICTORY_UPSCALER=off` leaves the title as it is).
//!
//! The title calls FidelityFX through four imports of
//! `amd_fidelityfx_loader_xbox.dll`; `apps/victory` puts [`create_context`],
//! [`destroy_context`], [`query`] and [`dispatch`] in their slots, so the
//! console's FidelityFX code never runs. The descriptions are FidelityFX's
//! public API (`ffx_api.h`, `ffx_upscale.h`): a context is an object of
//! ours, made for DLSS or for FSR ([`crate::fsr`]) as the upscaler taken
//! when the title makes it. On a DLSS context the jitter queries are
//! answered as FSR answers them, and a dispatch is a DLSS evaluation
//! recorded into the title's host list where the dispatch stands; on an
//! FSR context both are AMD's runtime's. The title picks the FidelityFX path
//! only on a Series S; `apps/victory` detours its pick, after [`prepare`]
//! or [`crate::fsr::prepare`] said one of the two is ready.
//!
//! DittoSR ([`DITTO`]) is a third answer, on the FSR path with its own
//! FidelityFX runtime ([`crate::ffx::Library::Ditto`]).
//!
//! Which upscaler answers (the title's own, DLSS or FSR), and at what part
//! of the output size the title renders for DLSS or FSR, is asked for at any
//! time ([`ask_upscaler`], [`ask_scale`]: the layer's settings) and taken up
//! where the title takes up its own
//! settings: at its start and at its frame reset, which makes the
//! render-size targets, the upscaler and its context again from sizes it
//! asks for anew: every reset
//! destroys the title's FidelityFX context and makes it again (its callback
//! 18, "FidelityFX upscaler (FSR)"), so a change between DLSS and FSR is
//! a context of the other kind. The reset's
//! callback that sets those sizes is detoured ([`resetting`]) and what is
//! asked is taken there, so every size the reset reads is the new one and
//! none read before it is; outside a reset the title is answered as it was
//! at the last. A change asks the title for the reset by the request its
//! own settings raise, on the title's render thread as it begins a frame
//! ([`render_frame_begins`]). The thread matters: the render thread tests
//! the request twice at a frame's end, before and after it lets the update
//! thread go on. A reset found at the first test runs while the update
//! thread waits; one found only at the second runs while the update thread
//! builds the next frame, which is then recorded with pointers the reset
//! freed (the cascade shadows' shader instance, for one). Raised on the
//! render thread at its frame's begin, the request is there at the first test.
//!
//! NGX is called by function pointer from the driver's core library
//! (`_nvngx.dll`), not linked: nothing of NVIDIA's is part of this program.
//! Its parameter maps are a C++ interface, called through its table of
//! virtual functions, whose layout is checked at start ([`Layout`]).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use crate::object::This;

/// The title's upscaler is answered by DLSS or FSR where the host has one
/// (checked when the title loads; with neither, the title keeps its own).
/// `VICTORY_UPSCALER=off` (or `0`, its number) leaves the title's own, unhooked.
pub fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let var = std::env::var("VICTORY_UPSCALER")
        .or_else(|_| std::env::var("VICTORY_UPSCALER"))
        .ok();
    *ON.get_or_init(|| wanted_for(var.as_deref()))
}

/// [`wanted`] for the variable's value: every value but `off` or `0`, the
/// settings' off by its text or its number (`victory_hle::settings`).
fn wanted_for(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        let v = v.trim();
        !(v.eq_ignore_ascii_case("off") || v == "0")
    })
}

#[cfg(test)]
mod wanted_tests {
    use super::wanted_for;

    #[test]
    fn upscaler_off_by_text_or_number_is_unhooked() {
        assert!(wanted_for(None));
        for off in ["off", " OFF ", "0", " 0 "] {
            assert!(!wanted_for(Some(off)), "{off:?}");
        }
        for on in ["dlss", "fsr", "dittosr", "1", "2", "3", ""] {
            assert!(wanted_for(Some(on)), "{on:?}");
        }
    }
}

/// The upscalers: the title's own (TAA2), DLSS, FSR.
pub const OWN: u32 = 0;
pub const DLSS: u32 = 1;
pub const FSR: u32 = 2;
pub const DITTO: u32 = 3;
/// Asked for: the default ([`ask_upscaler`]).
const DEFAULT: u32 = u32::MAX;

/// What is asked for: the upscaler, and the render size as a part of the
/// output size (an `f32`'s bits).
static ASKED_UPSCALER: AtomicU32 = AtomicU32::new(DEFAULT);
static ASKED_SCALE: AtomicU32 = AtomicU32::new(0x3F00_0000);

/// What the title is answered with: the scale's bits, the upscaler above
/// them ([`UPSCALER_SHIFT`]); nothing until the title first asks.
static TAKEN: AtomicU64 = AtomicU64::new(NOT_TAKEN);
const NOT_TAKEN: u64 = u64::MAX;
const UPSCALER_SHIFT: u32 = 32;

/// Why DLSS and FSR, by their number less one, cannot answer in this run.
static MISSING: [OnceLock<String>; 3] = [const { OnceLock::new() }; 3];

/// The title's request for its frame reset (`g_frame_reset_request`, a
/// byte), as an address; 0 where the reset is not hooked, and what is asked
/// later than the start is then for the next start.
static RESET_REQUEST: AtomicUsize = AtomicUsize::new(0);

/// The title's render thread tells its frames' begins
/// ([`render_frame_begins`]); without them the request is not raised.
static RENDER_THREAD: AtomicBool = AtomicBool::new(false);

/// Why neither DLSS nor FSR answers in this run, where neither can.
static NOT_USED: OnceLock<String> = OnceLock::new();

/// Both sides of the title's render size are multiples of this: it makes
/// targets of a half, a quarter and a sixteenth of the size rounding down
/// and counts the 16-pixel tiles they hold rounding up.
const GRID: i32 = 16;

/// The most tiles of [`GRID`] pixels a side of the render size has. The
/// title's tiled lighting lists a tile as `y << 8 | x`, with nothing of `x`
/// masked (`shaders/replace/b8f3f7979d6bbc50.compute.hlsl`, its stores at
/// 0x1060): tile 256 of a row is listed as tile 0 of another, so past pixel
/// 4096 no tile is lit.
const MAX_TILES: i32 = 256;

/// Whether `upscaler` can answer in this run.
fn ready(upscaler: u32) -> bool {
    match upscaler {
        DLSS => {
            if super_sampling_ready() {
                true
            } else if crate::host::host().is_some()
                && !PROBED_WITH_SR_MODEL.load(Acquire)
                && nvidia_models_present().0
            {
                prepare().is_ok()
            } else {
                false
            }
        }
        FSR => crate::fsr::ready(crate::ffx::Library::Amd),
        DITTO => crate::fsr::ready(crate::ffx::Library::Ditto),
        _ => true,
    }
}

fn name(upscaler: u32) -> &'static str {
    match upscaler {
        DLSS => "DLSS",
        FSR => "FSR",
        DITTO => "DittoSR",
        _ => "the title's own",
    }
}

/// The upscaler of what is asked or taken.
fn upscaler_of(taken: u64) -> u32 {
    (taken >> UPSCALER_SHIFT) as u32
}

/// The upscaler asked for, as it can answer: the default is DLSS where it
/// is ready, else FSR where it is, else the title's own; one asked that is
/// not ready leaves the title's own ([`status`] says why).
fn asked_upscaler() -> u32 {
    match ASKED_UPSCALER.load(Relaxed) {
        DEFAULT => [DLSS, FSR].into_iter().find(|&u| ready(u)).unwrap_or(OWN),
        u if ready(u) => u,
        _ => OWN,
    }
}

fn asked_for() -> u64 {
    u64::from(ASKED_SCALE.load(Relaxed)) | u64::from(asked_upscaler()) << UPSCALER_SHIFT
}

/// Asks for an upscaler: [`OWN`], [`DLSS`] or [`FSR`]; `None` (or any other
/// number) for the default. From any thread, taken at the title's frame
/// reset (module comment).
pub fn ask_upscaler(which: Option<u32>) {
    let which = which.filter(|w| matches!(*w, OWN | DLSS | FSR | DITTO)).unwrap_or(DEFAULT);
    ASKED_UPSCALER.store(which, Relaxed);
    if which == DLSS {
        request_auto_fetch_if_missing();
    } else if which == FSR {
        crate::ffx::request_auto_fetch_if_missing();
    }
}

/// Whether the settings or environment explicitly asked for NVIDIA DLSS upscaling.
pub fn dlss_asked() -> bool {
    ASKED_UPSCALER.load(Relaxed) == DLSS
}

/// Whether the settings or environment explicitly asked for AMD FSR upscaling.
pub fn fsr_asked() -> bool {
    ASKED_UPSCALER.load(Relaxed) == FSR
}

static AUTO_FETCH_NVIDIA: OnceLock<fn()> = OnceLock::new();

/// Registers a one-shot background fetcher for NVIDIA DLSS / Streamline DLLs so
/// picking DLSS upscaling or DLSS frame generation live on a machine without
/// the model DLLs yet fetches and activates them without restarting.
pub fn set_auto_fetch(fetch: fn()) {
    let _ = AUTO_FETCH_NVIDIA.set(fetch);
}

/// Triggers the registered background fetcher once if either `nvngx_dlss.dll`
/// or `nvngx_dlssg.dll` is not yet present on disk.
pub fn request_auto_fetch_if_missing() {
    static FETCHED: std::sync::Once = std::sync::Once::new();
    let (has_sr, has_fg) = nvidia_models_present();
    if has_sr && has_fg {
        return;
    }
    if let Some(&fetch) = AUTO_FETCH_NVIDIA.get() {
        FETCHED.call_once(fetch);
    }
}

/// `upscaler` ([`DLSS`] or [`FSR`]) cannot answer in this run: why, for
/// [`status`].
pub fn missing(upscaler: u32, why: &str) {
    if let Some(slot) = upscaler.checked_sub(1).and_then(|i| MISSING.get(i as usize)) {
        let _ = slot.set(why.to_owned());
    }
}

/// Why `upscaler` cannot answer in this run, where [`missing`] was told.
pub(crate) fn why_missing(upscaler: u32) -> Option<&'static str> {
    MISSING.get(upscaler.checked_sub(1)? as usize)?.get().map(String::as_str)
}

/// Asks for a render size of `scale` of the output size (to the title's
/// grid: [`render_size`]); from any thread, taken at the title's frame
/// reset.
pub fn ask_scale(scale: f64) {
    ASKED_SCALE.store((scale as f32).to_bits(), Relaxed);
}

/// The title's frame reset is hooked ([`resetting`] is called from it) and
/// its request is the byte at `request`.
pub fn reset_hooked(request: usize) {
    RESET_REQUEST.store(request, Relaxed);
}

/// The begin of the render thread's frames is hooked
/// ([`render_frame_begins`] is called from it).
pub fn render_thread_hooked() {
    RENDER_THREAD.store(true, Relaxed);
}

/// Neither DLSS nor FSR can answer in this run: why, for [`status`].
pub fn not_used(why: &str) {
    let _ = NOT_USED.set(why.to_owned());
}

/// What is asked for is taken while the title runs.
pub fn live() -> bool {
    NOT_USED.get().is_none() && RESET_REQUEST.load(Relaxed) != 0 && RENDER_THREAD.load(Relaxed)
}

/// For the settings menu: how the upscaler stands against what was asked
/// for: which answers (and FSR's version), why one asked is not there, or
/// when what is asked is taken; empty with nothing to say.
pub fn status() -> String {
    if let Some(why) = NOT_USED.get() {
        return victory_core::i18n::format("status.not_there", &[why]);
    }
    let mut said = Vec::new();
    let asked = ASKED_UPSCALER.load(Relaxed);
    if matches!(asked, DLSS | FSR | DITTO) && !ready(asked) {
        let why = MISSING[asked as usize - 1]
            .get()
            .map(String::as_str)
            .unwrap_or_else(|| victory_core::i18n::text("status.not_readied"));
        said.push(victory_core::i18n::format("status.upscaler_missing", &[&name(asked), &why]));
    }
    match TAKEN.load(Relaxed) {
        taken if taken != NOT_TAKEN && taken != asked_for() => {
            let key = if live() { "status.waits_frame_reset" } else { "status.taken_next_start" };
            said.push(victory_core::i18n::text(key).to_owned());
        }
        taken => match upscaler_of(if taken == NOT_TAKEN { asked_for() } else { taken }) {
            DLSS => said.push(victory_core::i18n::text("status.dlss_answers").to_owned()),
            DITTO => said.push(match crate::fsr::version(crate::ffx::Library::Ditto) {
                Some(v) => victory_core::i18n::format("status.ditto_version_answers", &[&v]),
                None => victory_core::i18n::text("status.ditto_answers").to_owned(),
            }),
            FSR => said.push(match crate::fsr::version(crate::ffx::Library::Amd) {
                Some(v) => victory_core::i18n::format("status.fsr_version_answers", &[&v]),
                None => victory_core::i18n::text("status.fsr_answers").to_owned(),
            }),
            _ => {}
        },
    }
    said.join(" ")
}

/// The upscaler scale last taken by the title (or asked before the first question).
pub(crate) fn current_scale() -> f32 {
    let raw = match TAKEN.load(Relaxed) {
        NOT_TAKEN => asked_for(),
        taken => taken,
    };
    f32::from_bits(raw as u32)
}

/// Active NGX DLSS preset letter when DLSS Super Resolution is ready.
pub(crate) fn current_preset_label() -> Option<String> {
    if !super_sampling_ready() {
        return None;
    }
    ngx().map(|n| preset_name(n.preset))
}

/// What the title's upscaler is answered with: at its first question what is asked,
/// from then on what its last frame reset took ([`resetting`]).
fn taken() -> u64 {
    let asked = asked_for();
    match TAKEN.compare_exchange(NOT_TAKEN, asked, Relaxed, Relaxed) {
        Ok(_) => asked,
        Err(taken) => taken,
    }
}

/// The title's render thread begins a frame: while what is asked is not
/// what the title was answered with, its request for the frame reset is
/// raised, here and on this thread so that the frame's end finds it at its
/// first test (module comment), and at every frame until the reset has
/// taken it.
pub fn render_frame_begins() {
    let request = RESET_REQUEST.load(Relaxed);
    let taken = TAKEN.load(Relaxed);
    if request != 0 && taken != NOT_TAKEN && taken != asked_for() {
        // SAFETY: the title's global in its mapped image, a byte its own
        // code sets to 1 (`frame_reset_request`) and reads on its update
        // and render threads.
        unsafe { (request as *mut u8).write_volatile(1) };
    }
}

/// The upscaler that answers as the title was last told, or as asked
/// before it was told anything (for the settings menu): [`OWN`], [`DLSS`]
/// or [`FSR`].
pub(crate) fn upscaler() -> u32 {
    upscaler_of(match TAKEN.load(Relaxed) {
        NOT_TAKEN => asked_for(),
        taken => taken,
    })
}

/// DLSS or FSR answers as the title was last told, or as asked before it
/// was told anything (for the settings menu).
pub(crate) fn on() -> bool {
    upscaler() != OWN
}

/// The title's frame reset is about to set its output and render size, the
/// first thing it makes again: what is asked is taken from here on.
pub fn resetting() {
    crate::slotfree::frame_reset();
    let asked = asked_for();
    let was = TAKEN.swap(asked, Relaxed);
    if was != asked {
        tracing::info!(
            upscaler = name(upscaler_of(asked)),
            scale = f32::from_bits(asked as u32),
            "upscaler: the settings' choice taken at the title's frame reset"
        );
    }
}

/// DLSS or FSR answers in place of the title's own upscaler (for the
/// detour of its pick): the layer answers the title's FidelityFX path.
pub fn answers() -> bool {
    wanted() && NOT_USED.get().is_none() && upscaler_of(taken()) != OWN
}

/// The render size on the path DLSS or FSR answers for an output of `width` x
/// `height`: the scale taken of it ([`scaled_size`]).
pub fn render_size(width: i32, height: i32) -> (i32, i32) {
    let asked = f64::from(f32::from_bits(taken() as u32));
    let scale = lit_scale(width, height, asked);
    let size = scaled_size(width, height, scale);
    if scale < asked {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(
                asked,
                scale,
                output = format_args!("{width}x{height}"),
                render = format_args!("{}x{}", size.0, size.1),
                "upscaler: the render size is held to 4096 pixels a side, the most the title's tiled lighting reaches \
                 (said once)"
            );
        }
    }
    size
}

/// `scale`, or the largest one that keeps both sides of the render size
/// within [`MAX_TILES`]: one scale for the two, so the picture keeps its
/// shape.
fn lit_scale(width: i32, height: i32, scale: f64) -> f64 {
    let longest = f64::from(width.max(height).max(1));
    scale.min(f64::from(MAX_TILES * GRID) / longest)
}

/// Each side `scale` of the output's, to the nearest line of the title's
/// grid ([`GRID`]) that is not past the output's.
fn scaled_size(width: i32, height: i32, scale: f64) -> (i32, i32) {
    let side = |output: i32| {
        let lines = (f64::from(output) * scale / f64::from(GRID) + 0.5).floor() as i32;
        lines.min(output / GRID).max(1) * GRID
    };
    (side(width), side(height))
}

// FidelityFX API constants (`ffx_api.h`, `ffx_upscale.h`).
const FFX_OK: u32 = 0;
const FFX_ERROR: u32 = 1;
const FFX_UNKNOWN_DESCTYPE: u32 = 2;
const FFX_PARAMETER: u32 = 6;
const CREATE_UPSCALE: u64 = 0x0001_0000;
const DISPATCH_UPSCALE: u64 = 0x0001_0001;
const QUERY_PHASE_COUNT: u64 = 0x0001_0004;
const QUERY_JITTER_OFFSET: u64 = 0x0001_0005;
const QUERY_GPU_MEMORY: u64 = 0x0001_0008;
/// `FFX_UPSCALE_ENABLE_*` create flags.
const FFX_HDR: u32 = 1 << 0;
const FFX_DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const FFX_MV_JITTERED: u32 = 1 << 2;
const FFX_DEPTH_INVERTED: u32 = 1 << 3;
const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

// NGX constants (`nvsdk_ngx_defs.h`).
const NGX_VERSION_API: u32 = 0x15;
const NGX_ENGINE_CUSTOM: i32 = 0;
const NGX_FEATURE_SUPER_SAMPLING: i32 = 1;
const DLSS_IS_HDR: i32 = 1 << 0;
const DLSS_MV_LOW_RES: i32 = 1 << 1;
const DLSS_MV_JITTERED: i32 = 1 << 2;
const DLSS_DEPTH_INVERTED: i32 = 1 << 3;
const DLSS_AUTO_EXPOSURE: i32 = 1 << 6;
/// `NVSDK_NGX_DLSS_Hint_Render_Preset_M`: the preset requested by default.
const PRESET_M: u32 = 13;

/// `NVSDK_NGX_SUCCEED`.
pub(crate) fn succeeded(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
}

/// What NGX's header says of a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResultName {
    /// The header's name for it, without the `NVSDK_NGX_Result_` or
    /// `NVSDK_NGX_Result_FAIL_` before it.
    pub name: &'static str,
    /// The header's comment on it, in short.
    pub meaning: &'static str,
}

/// The name and meaning NGX's header gives a failure (`NVSDK_NGX_Result`).
/// None: a success, or a failure the header has no name for.
///
/// From `include/nvsdk_ngx_defs.h` of NVIDIA/DLSS (commit 9981c63), lines
/// 96 to 178; each arm names the line of its value.
pub(crate) fn result_name(result: u32) -> Option<ResultName> {
    let (name, meaning) = match result {
        // Line 102.
        0xBAD0_0000 => ("Fail", "a failure of no named kind"),
        // Line 106.
        0xBAD0_0001 => (
            "FeatureNotSupported",
            "not supported by this system, card or graphics API",
        ),
        // Line 113.
        0xBAD0_0002 => (
            "PlatformError",
            "an error in the graphics API, the operating system or a library NGX uses, such as NvAPI",
        ),
        // Line 118.
        0xBAD0_0003 => (
            "FeatureAlreadyExists",
            "a feature with the same parameters exists already",
        ),
        // Line 121.
        0xBAD0_0004 => ("FeatureNotFound", "no feature of this handle was found"),
        // Line 125.
        0xBAD0_0005 => (
            "InvalidParameter",
            "a parameter had the wrong value or type, or a required one was missing",
        ),
        // Line 130.
        0xBAD0_0006 => (
            "ScratchBufferTooSmall",
            "a scratch buffer was needed, and none or too small a one was given",
        ),
        // Line 134.
        0xBAD0_0007 => ("NotInitialized", "NGX was not initialised"),
        // Line 138.
        0xBAD0_0008 => (
            "UnsupportedInputFormat",
            "an input buffer has a format that is not supported",
        ),
        // Line 143.
        0xBAD0_0009 => (
            "RWFlagMissing",
            "an output buffer does not allow unordered access",
        ),
        // Line 146.
        0xBAD0_000A => ("MissingInput", "a required input was not given"),
        // Line 150.
        0xBAD0_000B => (
            "UnableToInitializeFeature",
            "the feature could not be initialised, likely because its library was not found",
        ),
        // Line 154.
        0xBAD0_000C => ("OutOfDate", "a newer driver or feature library is needed"),
        // Line 158.
        0xBAD0_000D => ("OutOfGPUMemory", "not enough GPU memory"),
        // Line 161.
        0xBAD0_000E => (
            "UnsupportedFormat",
            "a buffer has a format that is not supported",
        ),
        // Line 165.
        0xBAD0_000F => (
            "UnableToWriteToAppDataPath",
            "NGX has no permission to write to its data folder",
        ),
        // Line 169.
        0xBAD0_0010 => (
            "UnsupportedParameter",
            "a parameter or its value is not supported by this version",
        ),
        // Line 173.
        0xBAD0_0011 => (
            "Denied",
            "NVIDIA has restricted the feature for this application",
        ),
        // Line 177.
        0xBAD0_0012 => (
            "NotImplemented",
            "not implemented in this version of NGX, the driver or the feature library",
        ),
        _ => return None,
    };
    Some(ResultName { name, meaning })
}

/// A result code as a message shows it: the number, and where the header
/// names it ([`result_name`]) the name and meaning, as in
/// `0xbad00005 (InvalidParameter: a parameter had the wrong value ...)`.
pub(crate) fn result_text(result: u32) -> String {
    match result_name(result) {
        Some(ResultName { name, meaning }) => format!("{result:#x} ({name}: {meaning})"),
        None => format!("{result:#x}"),
    }
}

/// A feature's `FeatureInitResult` capability parameter as a message shows
/// it: a result code ([`result_text`]) NGX gives as a signed integer, or
/// that NGX gave none.
pub(crate) fn init_result_text(init_result: Option<i32>) -> String {
    init_result.map_or("not given".to_owned(), |result| result_text(result as u32))
}

#[cfg(test)]
mod result_tests {
    use super::{init_result_text, result_name, result_text, succeeded};

    /// Every failure of the header's `NVSDK_NGX_Result`, in its order.
    const NAMES: [(u32, &str); 19] = [
        (0xBAD0_0000, "Fail"),
        (0xBAD0_0001, "FeatureNotSupported"),
        (0xBAD0_0002, "PlatformError"),
        (0xBAD0_0003, "FeatureAlreadyExists"),
        (0xBAD0_0004, "FeatureNotFound"),
        (0xBAD0_0005, "InvalidParameter"),
        (0xBAD0_0006, "ScratchBufferTooSmall"),
        (0xBAD0_0007, "NotInitialized"),
        (0xBAD0_0008, "UnsupportedInputFormat"),
        (0xBAD0_0009, "RWFlagMissing"),
        (0xBAD0_000A, "MissingInput"),
        (0xBAD0_000B, "UnableToInitializeFeature"),
        (0xBAD0_000C, "OutOfDate"),
        (0xBAD0_000D, "OutOfGPUMemory"),
        (0xBAD0_000E, "UnsupportedFormat"),
        (0xBAD0_000F, "UnableToWriteToAppDataPath"),
        (0xBAD0_0010, "UnsupportedParameter"),
        (0xBAD0_0011, "Denied"),
        (0xBAD0_0012, "NotImplemented"),
    ];

    #[test]
    fn every_failure_of_the_header_has_its_name() {
        for (at, (result, name)) in NAMES.into_iter().enumerate() {
            assert_eq!(result, 0xBAD0_0000 + at as u32, "{name}");
            assert!(!succeeded(result), "{name}");
            assert_eq!(
                result_name(result).map(|named| named.name),
                Some(name),
                "{result:#x}"
            );
        }
    }

    #[test]
    fn every_name_has_a_meaning_of_its_own() {
        let meanings: std::collections::BTreeSet<&str> = NAMES
            .iter()
            .filter_map(|&(result, _)| result_name(result))
            .map(|named| named.meaning)
            .collect();
        assert_eq!(meanings.len(), NAMES.len(), "{meanings:?}");
        assert!(meanings.iter().all(|meaning| !meaning.is_empty()));
    }

    #[test]
    fn a_result_the_header_names_is_shown_with_its_name_and_meaning() {
        assert_eq!(
            result_text(0xBAD0_0005),
            "0xbad00005 (InvalidParameter: a parameter had the wrong value or type, or a required one was missing)"
        );
        assert_eq!(
            result_text(0xBAD0_0000),
            "0xbad00000 (Fail: a failure of no named kind)"
        );
        assert!(result_text(0xBAD0_0012).starts_with("0xbad00012 (NotImplemented: "));
    }

    #[test]
    fn a_result_the_header_does_not_name_is_shown_as_its_number() {
        // One past the header's last, a success and a number of another library's.
        for (result, shown) in [
            (0xBAD0_0013, "0xbad00013"),
            (1, "0x1"),
            (0x8007_000E, "0x8007000e"),
        ] {
            assert_eq!(result_name(result), None, "{shown}");
            assert_eq!(result_text(result), shown);
        }
    }

    #[test]
    fn a_feature_init_result_is_shown_as_the_result_code_it_is() {
        // 0xBAD0000B as NGX gives it, in a signed integer.
        let shown = init_result_text(Some(0xBAD0_000B_u32 as i32));
        assert!(
            shown.starts_with("0xbad0000b (UnableToInitializeFeature: "),
            "{shown}"
        );
        assert_eq!(init_result_text(Some(1)), "0x1");
        assert_eq!(init_result_text(None), "not given");
    }
}

// The core's exports (`nvsdk_ngx.h`; `__cdecl`, the Win64 convention).
type InitProjectId = unsafe extern "C" fn(
    project: *const u8,
    engine: i32,
    engine_version: *const u8,
    data_path: *const u16,
    device: *mut c_void,
    version: u32,
    info: *const CommonInfo,
) -> u32;
pub(crate) type GetParams = unsafe extern "C" fn(out: *mut *mut Params) -> u32;
pub(crate) type DestroyParams = unsafe extern "C" fn(params: *mut Params) -> u32;
pub(crate) type CreateFeature =
    unsafe extern "C" fn(list: *mut c_void, feature: i32, params: *mut Params, handle: *mut *mut c_void) -> u32;
pub(crate) type EvaluateFeature =
    unsafe extern "C" fn(list: *mut c_void, handle: *const c_void, params: *const Params, progress: *const c_void) -> u32;
pub(crate) type ReleaseFeature = unsafe extern "C" fn(handle: *mut c_void) -> u32;
type Shutdown1 = unsafe extern "C" fn(device: *mut c_void) -> u32;
type LogCallback = unsafe extern "C" fn(message: *const u8, level: u32, feature: i32);

/// `NVSDK_NGX_FeatureCommonInfo`.
#[repr(C)]
struct CommonInfo {
    paths: *const *const u16,
    path_count: u32,
    internal: *mut c_void,
    log: Option<LogCallback>,
    log_level: u32,
    other_sinks_off: bool,
}

/// `NVSDK_NGX_Parameter`: a C++ object, its virtual function table first.
#[repr(C)]
pub(crate) struct Params {
    vtable: *const usize,
}

/// Where each `Set` and `Get` overload of `NVSDK_NGX_Parameter` is in its
/// table. Declared: `Set` for u64, f32, f64, u32, i32, D3D11, D3D12,
/// pointer, the same eight `Get`, then `Reset`. MSVC places the overloads
/// of one name in reverse order of declaration; which layout the core has
/// is found at start ([`probe`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    set_u32: usize,
    set_i32: usize,
    set_f32: usize,
    set_d3d12: usize,
    set_pointer: usize,
    get_u32: usize,
    get_i32: usize,
    get_f32: usize,
    name: &'static str,
}

const LAYOUTS: [Layout; 2] = [
    Layout {
        set_u32: 4,
        set_i32: 3,
        set_f32: 6,
        set_d3d12: 1,
        set_pointer: 0,
        get_u32: 12,
        get_i32: 11,
        get_f32: 14,
        name: "overloads in reverse order",
    },
    Layout {
        set_u32: 3,
        set_i32: 4,
        set_f32: 1,
        set_d3d12: 6,
        set_pointer: 7,
        get_u32: 11,
        get_i32: 12,
        get_f32: 9,
        name: "overloads in declared order",
    },
];

/// A parameter map of NGX's and the layout of its table.
#[derive(Clone, Copy)]
pub(crate) struct Map {
    pub(crate) params: *mut Params,
    pub(crate) layout: Layout,
}

impl Map {
    fn slot(&self, index: usize) -> usize {
        // SAFETY: a live map from the core; its table has 17 entries and
        // every index here is below that.
        unsafe { (*self.params).vtable.add(index).read() }
    }

    pub(crate) fn set_u32(&self, name: &std::ffi::CStr, value: u32) {
        // SAFETY: the table's entry for this overload ([`Layout`]).
        let f: unsafe extern "C" fn(*mut Params, *const u8, u32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_u32)) };
        // SAFETY: a live map and a terminated name.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_i32(&self, name: &std::ffi::CStr, value: i32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, i32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_i32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_f32(&self, name: &std::ffi::CStr, value: f32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, f32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_f32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_resource(&self, name: &std::ffi::CStr, value: *mut c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *mut c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_d3d12)) };
        // SAFETY: as `set_u32`; NGX holds no reference to the resource.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    /// A pointer the feature reads at its evaluation (a matrix): it must stay
    /// valid until then.
    pub(crate) fn set_pointer(&self, name: &std::ffi::CStr, value: *const c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *const c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_pointer)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    /// A `Get` overload into eight bytes (wider than any of the kinds read).
    fn get(&self, index: usize, name: &std::ffi::CStr) -> Option<u64> {
        let mut out = 0u64;
        // SAFETY: the table's entry; every overload takes a pointer to at
        // most eight bytes.
        let f: unsafe extern "C" fn(*const Params, *const u8, *mut u64) -> u32 =
            unsafe { std::mem::transmute(self.slot(index)) };
        // SAFETY: a live map, a terminated name and eight writable bytes.
        let result = unsafe { f(self.params, name.as_ptr().cast(), &mut out) };
        succeeded(result).then_some(out)
    }

    pub(crate) fn get_i32(&self, name: &std::ffi::CStr) -> Option<i32> {
        self.get(self.layout.get_i32, name).map(|v| v as u32 as i32)
    }

    pub(crate) fn get_u32(&self, name: &std::ffi::CStr) -> Option<u32> {
        self.get(self.layout.get_u32, name).map(|v| v as u32)
    }
}

/// The core's functions and what init gave.
pub(crate) struct Ngx {
    pub(crate) capability: GetParams,
    pub(crate) allocate: GetParams,
    pub(crate) destroy: DestroyParams,
    pub(crate) create: CreateFeature,
    pub(crate) evaluate: EvaluateFeature,
    pub(crate) release: ReleaseFeature,
    pub(crate) layout: Layout,
    preset: u32,
    negate_jitter: bool,
}

// SAFETY: function pointers into the core, and plain values.
unsafe impl Send for Ngx {}
// SAFETY: as above; calls into NGX go under [`LOCK`].
unsafe impl Sync for Ngx {}

static NGX: Mutex<Option<&'static Ngx>> = Mutex::new(None);
static SUPER_SAMPLING_READY: AtomicBool = AtomicBool::new(false);
static PREPARED_LINE: Mutex<Option<String>> = Mutex::new(None);
static PROBED_WITH_SR_MODEL: AtomicBool = AtomicBool::new(false);

/// NGX core, once [`prepare`] initialised it (for Super Resolution, Frame
/// Generation, or both).
pub(crate) fn ngx() -> Option<&'static Ngx> {
    *NGX.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether DLSS Super Resolution itself is ready (distinct from NGX Core
/// being initialised only for DLSS Frame Generation).
pub(crate) fn super_sampling_ready() -> bool {
    SUPER_SAMPLING_READY.load(Acquire) && ngx().is_some()
}

/// NGX's calls are not thread-safe: every one goes under this.
static LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A UTF-16 string, terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The folders the registry names for NGX's core, in the order NVIDIA's
/// own loader reads them (`nvsdk_ngx_loader.h`): the driver's keys (a
/// driver installed into the driver store), then the older location, which
/// is the one Wine and Proton set. The loader's first source, a query of
/// the adapter for the same path, is not made.
fn core_folders() -> Vec<String> {
    [
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\Parameters\NGXCore", "NGXPath"),
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\NGXCore", "NGXPath"),
        (r"SOFTWARE\NVIDIA Corporation\Global\NGXCore", "FullPath"),
    ]
    .into_iter()
    .filter_map(|(key, value)| registry_text(key, value))
    .collect()
}

/// A text value under `HKEY_LOCAL_MACHINE`.
fn registry_text(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = wide(key);
    let value = wide(value);
    let mut buffer = vec![0u16; 1024];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: terminated strings and a buffer of `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// Loads NGX's core: from the registry's folders, else by name.
fn load_core() -> Result<(usize, String), String> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    let mut tried = Vec::new();
    let named = core_folders().into_iter().map(|folder| format!(r"{}\_nvngx.dll", folder.trim_end_matches('\\')));
    for path in named.chain(["_nvngx.dll".to_owned(), "nvngx.dll".to_owned()]) {
        let w = wide(&path);
        // SAFETY: a terminated path.
        let module = unsafe { LoadLibraryW(w.as_ptr()) };
        if !module.is_null() {
            return Ok((module as usize, path));
        }
        tried.push(path);
    }
    Err(format!("no NGX core ({})", tried.join(", ")))
}

fn export(module: usize, name: &std::ffi::CStr) -> Result<usize, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a terminated name.
    match unsafe { GetProcAddress(module as _, name.as_ptr().cast()) } {
        Some(f) => Ok(f as usize),
        None => Err(format!("the NGX core has no {}", name.to_string_lossy())),
    }
}

fn optional_export(module: usize, name: &std::ffi::CStr) -> Option<usize> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a terminated name.
    unsafe { GetProcAddress(module as _, name.as_ptr().cast()) }.map(|f| f as usize)
}

static TITLE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Records the title executable's directory (e.g. beside `game_scarlett_master.exe`)
/// so SDK discovery searches there as well as beside the host executable and
/// `current_dir()` (needed when running from a vault subfolder like `.vault\bin\`).
pub fn set_title_dir(dir: PathBuf) {
    let mut slot = TITLE_DIR.lock().unwrap_or_else(|e| e.into_inner());
    *slot = (!dir.as_os_str().is_empty()).then_some(dir);
}

/// The recorded title executable directory, if set via [`set_title_dir`].
pub fn title_dir() -> Option<PathBuf> {
    TITLE_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Normalises a path for deduplication (case-insensitive on Windows, forward
/// slashes normalised to backslashes, trailing slashes stripped).
pub(crate) fn norm_path_key(path: &Path) -> String {
    let normalized = path.to_string_lossy().trim().replace('/', "\\");
    let trimmed = normalized.trim_end_matches('\\');
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// Deduplicates candidate paths in order, case-insensitively on Windows.
pub(crate) fn dedup_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in paths {
        if p.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(norm_path_key(&p)) {
            out.push(p);
        }
    }
    out
}

/// Normalises an environment-variable directory value (`VICTORY_DLSS_PATH`,
/// `VICTORY_STREAMLINE_DIR`, etc.): trims whitespace and surrounding quotes,
/// and converts a `.dll` file path (or existing file) to its parent folder.
pub(crate) fn normalize_env_dir(raw: &str) -> Option<PathBuf> {
    let mut s = raw.trim();
    loop {
        let next = s
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .or_else(|| s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')))
            .map(str::trim);
        match next {
            Some(inner) => s = inner,
            None => break,
        }
    }
    if s.is_empty() {
        return None;
    }
    let path = PathBuf::from(s);
    let is_dll = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"));
    if is_dll || path.is_file() {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    } else {
        Some(path)
    }
}

fn ends_with_streamline_x64(path: &Path) -> bool {
    let mut comps = path.components().rev();
    let c0 = comps.next().and_then(|c| c.as_os_str().to_str());
    let c1 = comps.next().and_then(|c| c.as_os_str().to_str());
    let c2 = comps.next().and_then(|c| c.as_os_str().to_str());
    c0.is_some_and(|s| s.eq_ignore_ascii_case("x64"))
        && c1.is_some_and(|s| s.eq_ignore_ascii_case("bin"))
        && c2.is_some_and(|s| s.eq_ignore_ascii_case("streamline"))
}

/// Expands a normalised env directory so an NVIDIA SDK root also probes
/// `<dir>\Streamline\bin\x64`.
pub(crate) fn expand_env_dir(dir: PathBuf) -> Vec<PathBuf> {
    if ends_with_streamline_x64(&dir) {
        vec![dir]
    } else {
        let nested = dir.join(r"Streamline\bin\x64");
        vec![dir, nested]
    }
}

/// Reads and normalises an environment-variable SDK folder, returning its
/// expanded search candidates (empty if unset or blank).
pub(crate) fn env_dir_candidates(var: &str) -> Vec<PathBuf> {
    std::env::var(var)
        .ok()
        .as_deref()
        .and_then(normalize_env_dir)
        .map(expand_env_dir)
        .unwrap_or_default()
}

/// Shared base roots searched for vendor SDKs across `dlss`, `slfg`, and `ffx`:
/// `exe_dir`, `exe_dir.parent()`, `exe_dir.parent().parent()`, `cwd`,
/// `title_dir`, `home`, and `home\.vault`, case-insensitively deduplicated.
pub(crate) fn candidate_roots_from(
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
    title_dir: Option<&Path>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(exe_dir) = exe_dir {
        roots.push(exe_dir.to_path_buf());
        if let Some(parent) = exe_dir.parent() {
            roots.push(parent.to_path_buf());
            if let Some(grandparent) = parent.parent() {
                roots.push(grandparent.to_path_buf());
            }
        }
    }
    if let Some(cwd) = cwd {
        roots.push(cwd.to_path_buf());
    }
    if let Some(title) = title_dir {
        roots.push(title.to_path_buf());
    }
    if let Some(home) = home {
        roots.push(home.to_path_buf());
        roots.push(home.join(".vault"));
    }
    dedup_paths(roots)
}

/// Base roots for the running process.
pub(crate) fn candidate_roots() -> Vec<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    let title = title_dir();
    let home = victory_core::config::default_home().ok();
    candidate_roots_from(
        exe_dir.as_deref(),
        cwd.as_deref(),
        title.as_deref(),
        home.as_deref(),
    )
}

/// Candidate folders for NVIDIA SDK / DLSS / Streamline libraries across
/// explicit env paths and `roots`, case-insensitively deduplicated.
pub(crate) fn nvidia_candidates_from(env_dirs: &[PathBuf], roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(env_dirs.len() * 2 + roots.len() * 5);
    for dir in env_dirs {
        dirs.extend(expand_env_dir(dir.clone()));
    }
    for base in roots {
        dirs.push(base.join(r"nvidia-sdk\Streamline\bin\x64"));
        dirs.push(base.join("nvidia-sdk"));
        dirs.push(base.join("dlss"));
        dirs.push(base.join("streamline"));
        dirs.push(base.clone());
    }
    dedup_paths(dirs)
}

fn is_non_empty_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Filters `candidates` to directories containing a non-empty `nvngx_dlss.dll`
/// or `nvngx_dlssg.dll`, ordered with directories holding BOTH DLLs first, then
/// directories holding either DLL (never falling back to empty directories).
fn select_model_folders(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut both = Vec::new();
    let mut single = Vec::new();
    for dir in dedup_paths(candidates) {
        let has_sr = is_non_empty_file(&dir.join("nvngx_dlss.dll"));
        let has_fg = is_non_empty_file(&dir.join("nvngx_dlssg.dll"));
        if has_sr && has_fg {
            both.push(dir);
        } else if has_sr || has_fg {
            single.push(dir);
        }
    }
    both.extend(single);
    both
}

/// All candidate directories containing a non-empty `nvngx_dlss.dll` or
/// `nvngx_dlssg.dll`, ordered with directories holding both DLLs first, then
/// directories holding either DLL.
pub fn model_folders() -> Vec<PathBuf> {
    let mut env_dirs = Vec::new();
    if let Some(d) = std::env::var("VICTORY_DLSS_PATH")
        .ok()
        .as_deref()
        .and_then(normalize_env_dir)
    {
        env_dirs.push(d);
    }
    if let Some(d) = std::env::var("VICTORY_STREAMLINE_DIR")
        .ok()
        .as_deref()
        .and_then(normalize_env_dir)
    {
        env_dirs.push(d);
    }
    let roots = candidate_roots();
    select_model_folders(nvidia_candidates_from(&env_dirs, &roots))
}

fn models_present_in(dirs: &[PathBuf]) -> (bool, bool) {
    let mut has_sr = false;
    let mut has_fg = false;
    for dir in dirs {
        if !has_sr && is_non_empty_file(&dir.join("nvngx_dlss.dll")) {
            has_sr = true;
        }
        if !has_fg && is_non_empty_file(&dir.join("nvngx_dlssg.dll")) {
            has_fg = true;
        }
        if has_sr && has_fg {
            break;
        }
    }
    (has_sr, has_fg)
}

/// Whether non-empty `(nvngx_dlss.dll, nvngx_dlssg.dll)` are present on disk
/// in `exe_dir` or any discovered model folder.
pub fn nvidia_models_present() -> (bool, bool) {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        dirs.push(exe_dir.to_path_buf());
    }
    dirs.extend(model_folders());
    models_present_in(&dirs)
}

fn format_folders(folders: &[PathBuf], empty: &str) -> String {
    if folders.is_empty() {
        empty.to_owned()
    } else {
        folders
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// NGX's own log lines (`VICTORY_DLSS_LOG=1`).
unsafe extern "C" fn ngx_log(message: *const u8, _level: u32, _feature: i32) {
    if message.is_null() {
        return;
    }
    // SAFETY: NGX passes a terminated string, valid for the call.
    let text = unsafe { std::ffi::CStr::from_ptr(message.cast()) };
    // This callback is registered only when VICTORY_DLSS_LOG=1. Keep it at INFO
    // so an opt-in NGX capture is available in ordinary release builds too;
    // the release logging cap intentionally filters DEBUG events.
    tracing::info!(
        "NGX: the library says: {}",
        text.to_string_lossy().trim_end()
    );
}

/// Which layout the core's parameter maps have: an integer and a float set
/// and read back on a map of its own. None if neither layout reads them.
fn probe(allocate: GetParams, destroy: DestroyParams) -> Option<Layout> {
    for layout in LAYOUTS {
        let mut params = std::ptr::null_mut();
        // SAFETY: the core's export; it writes the map's pointer.
        if !succeeded(unsafe { allocate(&mut params) }) || params.is_null() {
            return None;
        }
        let map = Map { params, layout };
        map.set_u32(c"victory.probe.u32", 0x1234_5678);
        map.set_f32(c"victory.probe.f32", 2.5);
        let whole = map.get_u32(c"victory.probe.u32") == Some(0x1234_5678)
            && map.get(layout.get_f32, c"victory.probe.f32").map(|v| v as u32) == Some(2.5f32.to_bits());
        // SAFETY: a map from `allocate`.
        unsafe { destroy(params) };
        if whole {
            return Some(layout);
        }
    }
    None
}

/// The preset asked (`VICTORY_DLSS_PRESET` / `VICTORY_DLSS_PRESET`: a letter or the number), else M.
/// Read once, at NGX's start: a value it does not know is said once.
fn preset() -> u32 {
    let value = std::env::var("VICTORY_DLSS_PRESET")
        .or_else(|_| std::env::var("VICTORY_DLSS_PRESET"))
        .ok();
    parse_preset(value.as_deref()).unwrap_or_else(|v| {
        tracing::warn!(
            "VICTORY_DLSS_PRESET=\"{v}\" is no preset NGX has (A to O, or 0 to 15): preset M is asked"
        );
        PRESET_M
    })
}

/// `VICTORY_DLSS_PRESET`'s value as NGX's preset number: `A`..`O` are 1..15,
/// and a number is taken as it is if NGX has it (0, its default, to 15).
/// Unset or blank is M; anything else is the trimmed value, refused.
fn parse_preset(value: Option<&str>) -> Result<u32, &str> {
    let v = value.unwrap_or("").trim();
    if v.is_empty() {
        return Ok(PRESET_M);
    }
    match v.parse::<u32>() {
        Ok(n @ 0..=15) => Ok(n),
        Ok(_) => Err(v),
        Err(_) => match v.to_ascii_uppercase().as_bytes() {
            [c @ b'A'..=b'O'] => Ok(u32::from(c - b'A') + 1),
            _ => Err(v),
        },
    }
}

fn preset_name(preset: u32) -> String {
    match preset {
        1..=15 => char::from(b'A' + (preset - 1) as u8).to_string(),
        n => n.to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NgxProbeOutcome {
    SuperSamplingReady,
    FrameGenOnly,
    ShutdownCore,
}

fn classify_ngx_probe(
    sr_available: Option<i32>,
    sr_needs_driver: Option<i32>,
    fg_available: Option<i32>,
) -> NgxProbeOutcome {
    let sr_ok = sr_available == Some(1) && !sr_needs_driver.is_some_and(|v| v != 0);
    if sr_ok {
        NgxProbeOutcome::SuperSamplingReady
    } else if fg_available == Some(1) {
        NgxProbeOutcome::FrameGenOnly
    } else {
        NgxProbeOutcome::ShutdownCore
    }
}

/// Returns `folders` plus the default auto-fetch NVIDIA SDK destination so NGX
/// Core initialized early (e.g. `FrameGenOnly`) can still discover DLLs once a
/// live background auto-fetch completes later in the run.
fn ngx_init_folders(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut all = folders;
    if let Ok(home) = victory_core::config::default_home() {
        all.push(home.join(r"nvidia-sdk\Streamline\bin\x64"));
    }
    for var in ["VICTORY_DLSS_PATH", "VICTORY_STREAMLINE_DIR"] {
        all.extend(env_dir_candidates(var));
    }
    dedup_paths(all)
}

/// Makes NGX ready on the host device: loads the core, initialises it with a
/// project identifier, checks both DLSS Super Resolution and DLSS Frame
/// Generation capabilities, and probes the parameter maps' layout.
///
/// If Super Resolution is unavailable while Frame Generation is available, NGX
/// Core is still stored for [`crate::dlssfg`] (with Super Resolution marked not
/// ready) while returning `Err` for the DLSS upscaler status line. If neither
/// feature is available, `NVSDK_NGX_D3D12_Shutdown1` is called so a later live
/// auto-fetch can re-run `prepare()` cleanly.
pub fn prepare() -> Result<String, String> {
    let _zone = victory_tracy::zone!("upscaler: prepare");
    let _held = lock();
    if super_sampling_ready() {
        return Ok(PREPARED_LINE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "NGX core already initialised".to_owned()));
    }
    let host = crate::host::host().ok_or("no host D3D12 device")?;
    let folders = model_folders();
    let has_sr_model = nvidia_models_present().0;
    let sr_err = |sr_available: Option<i32>, sr_old_driver: Option<i32>, sr_init_result: Option<i32>| -> String {
        if sr_old_driver.is_some_and(|v| v != 0) {
            "DLSS needs a newer driver".to_owned()
        } else {
            format!(
                "DLSS is not available (SuperSampling.Available {sr_available:?}, FeatureInitResult {}; \
                 model folders {})",
                init_result_text(sr_init_result),
                format_folders(&folders, "none: VICTORY_DLSS_PATH unset")
            )
        }
    };
    if has_sr_model && PROBED_WITH_SR_MODEL.load(Acquire) {
        return Err(sr_err(Some(0), None, None));
    }

    // If NGX Core was already kept alive for Frame Generation, re-check Super
    // Resolution capability without double-initialising NGX.
    if let Some(existing) = ngx() {
        let mut caps = std::ptr::null_mut();
        // SAFETY: the core's export; it writes the capability map pointer.
        let result = unsafe { (existing.capability)(&mut caps) };
        if has_sr_model {
            PROBED_WITH_SR_MODEL.store(true, Release);
        }
        if !succeeded(result) || caps.is_null() {
            return Err(format!(
                "NGX gave no capability parameters ({})",
                result_text(result)
            ));
        }
        let map = Map { params: caps, layout: existing.layout };
        let sr_available = map.get_i32(c"SuperSampling.Available");
        let sr_old_driver = map.get_i32(c"SuperSampling.NeedsUpdatedDriver");
        let sr_init_result = map.get_i32(c"SuperSampling.FeatureInitResult");
        // SAFETY: a map from `get_capability`, which the caller destroys.
        unsafe { (existing.destroy)(caps) };
        if sr_available == Some(1) && !sr_old_driver.is_some_and(|v| v != 0) {
            SUPER_SAMPLING_READY.store(true, Release);
            let line = format!(
                "NGX core re-probed, model folders {}, preset {}, parameter maps with {}{}",
                format_folders(&folders, "none (the program's own)"),
                preset_name(existing.preset),
                existing.layout.name,
                if existing.negate_jitter { ", jitter negated (VICTORY_DLSS_JITTER=negate)" } else { "" }
            );
            *PREPARED_LINE.lock().unwrap_or_else(|e| e.into_inner()) = Some(line.clone());
            return Ok(line);
        }
        return Err(sr_err(sr_available, sr_old_driver, sr_init_result));
    }

    let (module, core) = match load_core() {
        Ok(loaded) => loaded,
        Err(why) => {
            if has_sr_model {
                PROBED_WITH_SR_MODEL.store(true, Release);
            }
            return Err(why);
        }
    };
    let get_export = |name| {
        export(module, name).inspect_err(|_| {
            if has_sr_model {
                PROBED_WITH_SR_MODEL.store(true, Release);
            }
        })
    };
    let init = get_export(c"NVSDK_NGX_D3D12_Init_ProjectID")?;
    let get_capability = get_export(c"NVSDK_NGX_D3D12_GetCapabilityParameters")?;
    let allocate = get_export(c"NVSDK_NGX_D3D12_AllocateParameters")?;
    let destroy = get_export(c"NVSDK_NGX_D3D12_DestroyParameters")?;
    let create = get_export(c"NVSDK_NGX_D3D12_CreateFeature")?;
    let evaluate = get_export(c"NVSDK_NGX_D3D12_EvaluateFeature")?;
    let release = get_export(c"NVSDK_NGX_D3D12_ReleaseFeature")?;
    let shutdown1 = optional_export(module, c"NVSDK_NGX_D3D12_Shutdown1");
    // SAFETY: the core's exports, of these signatures (`nvsdk_ngx.h`).
    let (init, get_capability, allocate, destroy, create, evaluate, release, shutdown1): (
        InitProjectId,
        GetParams,
        GetParams,
        DestroyParams,
        CreateFeature,
        EvaluateFeature,
        ReleaseFeature,
        Option<Shutdown1>,
    ) = unsafe {
        (
            std::mem::transmute::<usize, InitProjectId>(init),
            std::mem::transmute::<usize, GetParams>(get_capability),
            std::mem::transmute::<usize, GetParams>(allocate),
            std::mem::transmute::<usize, DestroyParams>(destroy),
            std::mem::transmute::<usize, CreateFeature>(create),
            std::mem::transmute::<usize, EvaluateFeature>(evaluate),
            std::mem::transmute::<usize, ReleaseFeature>(release),
            shutdown1.map(|f| std::mem::transmute::<usize, Shutdown1>(f)),
        )
    };
    // All discovered model folders (plus the prospective auto-fetch SDK folder),
    // searched after the program's own. Kept for the run: NGX may look in the
    // folders after init returns.
    let init_folders = ngx_init_folders(folders.clone());
    let paths: &'static [*const u16] = Box::leak(
        init_folders
            .iter()
            .map(|p| Box::leak(wide_path(p).into_boxed_slice()).as_ptr())
            .collect(),
    );
    let log = std::env::var_os("VICTORY_DLSS_LOG").is_some_and(|v| v == "1");
    let info: &'static CommonInfo = Box::leak(Box::new(CommonInfo {
        paths: if paths.is_empty() { std::ptr::null() } else { paths.as_ptr() },
        path_count: paths.len() as u32,
        internal: std::ptr::null_mut(),
        log: log.then_some(ngx_log as LogCallback),
        log_level: u32::from(log),
        other_sinks_off: false,
    }));
    // NGX writes its own files (logs) under this folder.
    let data = wide(&std::env::temp_dir().to_string_lossy());
    // A project identifier of ours (GUID form), engine "custom".
    const PROJECT: &std::ffi::CStr = c"6e0c1f52-5b0a-4c1e-9d63-2f1a7c9b4d10";
    // SAFETY: the export, with terminated strings, the live host device and
    // an information block that outlives the call.
    let result = unsafe {
        init(
            PROJECT.as_ptr().cast(),
            NGX_ENGINE_CUSTOM,
            c"1.0".as_ptr().cast(),
            data.as_ptr(),
            host.device.as_raw(),
            NGX_VERSION_API,
            info,
        )
    };
    if !succeeded(result) {
        if has_sr_model {
            PROBED_WITH_SR_MODEL.store(true, Release);
        }
        return Err(format!(
            "NGX init refused ({}; core {core})",
            result_text(result)
        ));
    }
    let shutdown_core = || {
        // Streamline manages NGX on `host.device` when `slfg::ready()` is true;
        // never tear down NGX behind Streamline's back.
        if !crate::slfg::ready()
            && let Some(shutdown) = shutdown1
        {
            // SAFETY: `host.device` is the live device passed to `Init_ProjectID` above.
            let res = unsafe { shutdown(host.device.as_raw()) };
            tracing::debug!(
                result = %result_text(res),
                "NGX: NVSDK_NGX_D3D12_Shutdown1 called after unavailable probe"
            );
        }
    };
    let Some(layout) = probe(allocate, destroy) else {
        shutdown_core();
        if has_sr_model {
            PROBED_WITH_SR_MODEL.store(true, Release);
        }
        return Err("NGX's parameter maps have neither known layout".to_owned());
    };
    let mut caps = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { get_capability(&mut caps) };
    if !succeeded(result) || caps.is_null() {
        shutdown_core();
        if has_sr_model {
            PROBED_WITH_SR_MODEL.store(true, Release);
        }
        return Err(format!(
            "NGX gave no capability parameters ({})",
            result_text(result)
        ));
    }
    let map = Map { params: caps, layout };
    let sr_available = map.get_i32(c"SuperSampling.Available");
    let sr_old_driver = map.get_i32(c"SuperSampling.NeedsUpdatedDriver");
    let sr_init_result = map.get_i32(c"SuperSampling.FeatureInitResult");
    let fg_available = map.get_i32(c"FrameGeneration.Available");
    // SAFETY: a map from `get_capability`, which the caller destroys.
    unsafe { destroy(caps) };
    if has_sr_model {
        PROBED_WITH_SR_MODEL.store(true, Release);
    }

    let preset = preset();
    let negate_jitter = parse_negate_jitter(std::env::var("VICTORY_DLSS_JITTER").ok().as_deref());
    let make_ngx = || -> &'static Ngx {
        Box::leak(Box::new(Ngx {
            capability: get_capability,
            allocate,
            destroy,
            create,
            evaluate,
            release,
            layout,
            preset,
            negate_jitter,
        }))
    };

    match classify_ngx_probe(sr_available, sr_old_driver, fg_available) {
        NgxProbeOutcome::SuperSamplingReady => {
            *NGX.lock().unwrap_or_else(|e| e.into_inner()) = Some(make_ngx());
            SUPER_SAMPLING_READY.store(true, Release);
            let line = format!(
                "NGX core {core}, model folders {}, preset {}, parameter maps with {}{}",
                format_folders(&folders, "none (the program's own)"),
                preset_name(preset),
                layout.name,
                if negate_jitter { ", jitter negated (VICTORY_DLSS_JITTER=negate)" } else { "" }
            );
            *PREPARED_LINE.lock().unwrap_or_else(|e| e.into_inner()) = Some(line.clone());
            Ok(line)
        }
        NgxProbeOutcome::FrameGenOnly => {
            *NGX.lock().unwrap_or_else(|e| e.into_inner()) = Some(make_ngx());
            SUPER_SAMPLING_READY.store(false, Release);
            tracing::info!(
                core = %core,
                model_folders = %format_folders(&folders, "none"),
                "NGX core kept initialised for DLSS Frame Generation (SuperSampling unavailable)"
            );
            Err(sr_err(sr_available, sr_old_driver, sr_init_result))
        }
        NgxProbeOutcome::ShutdownCore => {
            shutdown_core();
            SUPER_SAMPLING_READY.store(false, Release);
            Err(sr_err(sr_available, sr_old_driver, sr_init_result))
        }
    }
}

/// `VICTORY_DLSS_JITTER=negate`, as [`victory_core::switch::word`] reads it.
fn parse_negate_jitter(value: Option<&str>) -> bool {
    let value = value.map(std::ffi::OsStr::new);
    victory_core::switch::word_in("VICTORY_DLSS_JITTER", value, &["negate"]).is_some()
}

/// The title's mode pick went through the detour: `picked` is what the
/// title's function gave, `answered` what the title is told.
pub fn mode_picked(picked: u32, answered: u32) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if picked != answered && !SAID.swap(true, Relaxed) {
        tracing::debug!(picked, answered, "upscaler: the title's mode pick answered with FidelityFX in place of its own, run by DLSS or FSR");
    }
    FORCED.fetch_add(u64::from(picked != answered), Relaxed);
}

/// A DLSS feature and the parameter map it is evaluated with. Released
/// when the last share goes: the context's, and each host list's that
/// evaluated it ([`crate::host::HostList::hold`]), let go once it has run.
struct Feature {
    handle: usize,
    params: usize,
    history: History,
    /// Render and output size it was made for.
    render: [u32; 2],
    output: [u32; 2],
    /// Made to find the exposure itself (the context's flag, or a dispatch
    /// without an exposure texture).
    auto_exposure: bool,
}

/// Only the dispatch following a successful evaluation can reproject from
/// this feature's history. The title's motion vectors span one frame.
#[derive(Default)]
struct History {
    /// Context dispatches start at one. Zero means the feature has no history.
    next_dispatch: AtomicU64,
}

impl History {
    /// Called under the NGX lock, together with the evaluation.
    fn needs_reset(&self, dispatch: u64, title_reset: bool) -> bool {
        title_reset || self.next_dispatch.load(Relaxed) != dispatch
    }

    /// Whether the feature has a history that `dispatch` does not follow:
    /// one or more dispatches since its last evaluation never reached NGX.
    fn skipped(&self, dispatch: u64) -> bool {
        let next = self.next_dispatch.load(Relaxed);
        next != 0 && next != dispatch
    }

    fn evaluated(&self, dispatch: u64, result: u32) {
        self.next_dispatch.store(if succeeded(result) { dispatch.wrapping_add(1) } else { 0 }, Relaxed);
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        let Some(ngx) = ngx() else { return };
        let _held = lock();
        // SAFETY: a handle and a map from the core, used by nothing that is
        // still to run (every list that evaluated it held a share).
        unsafe {
            let result = (ngx.release)(self.handle as *mut c_void);
            if !succeeded(result) {
                tracing::warn!(result = %result_text(result), "DLSS: a feature could not be released");
            }
            (ngx.destroy)(self.params as *mut Params);
        }
        RELEASED.fetch_add(1, Relaxed);
    }
}

/// What a context waits for before it makes a feature in place of one that
/// no longer fits.
#[derive(Default)]
struct Remake {
    /// The feature given up: made anew only once it is gone.
    old: Option<Weak<Feature>>,
    /// A feature that outlived [`REMAKE_MAX_WAIT`] and was replaced anyway:
    /// while it is alive no further feature is made, so at most two
    /// (the current one and this one) exist at once.
    survivor: Option<Weak<Feature>>,
    /// What the title asked last (render and output size, auto exposure),
    /// and since when.
    asked: Option<(([u32; 2], [u32; 2], bool), Instant)>,
    /// When the old feature was given up.
    gave_up: Option<Instant>,
    /// When the wait was last said.
    said: Option<Instant>,
}

/// `VICTORY_DLSS_REMAKE_SETTLE_MS`: how long the title must ask the same
/// sizes before a feature that no longer fits is replaced (default 1000;
/// `0` makes the new one at once, once the old one is released). Read once.
fn remake_settle() -> Duration {
    static MS: OnceLock<u64> = OnceLock::new();
    let ms = *MS.get_or_init(|| {
        std::env::var("VICTORY_DLSS_REMAKE_SETTLE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1000)
    });
    Duration::from_millis(ms)
}

/// The longest a replacement waits for the old feature's last share to go.
const REMAKE_MAX_WAIT: Duration = Duration::from_secs(3);

/// What to do with a feature that no longer fits, when one was made before.
#[derive(Debug, PartialEq, Eq)]
enum RemakeStep {
    /// Make the new feature now.
    Make,
    /// The title still changes what it asks: it has asked this for `stable`.
    Settling,
    /// The old feature is still held by lists in flight.
    Releasing,
}

fn remake_step(
    stable: Duration,
    settle: Duration,
    old_alive: bool,
    survivor_alive: bool,
    waited: Duration,
) -> RemakeStep {
    if stable < settle {
        RemakeStep::Settling
    } else if old_alive && (survivor_alive || waited < REMAKE_MAX_WAIT) {
        RemakeStep::Releasing
    } else {
        RemakeStep::Make
    }
}

/// A context the title made.
struct Context {
    flags: u32,
    max_render: [u32; 2],
    max_upscale: [u32; 2],
    feature: Mutex<Option<Arc<Feature>>>,
    /// Includes dispatches for which the title's list or inputs were unavailable.
    dispatches: AtomicU64,
    /// What the last feature that could not be made was asked for (render
    /// and output size, auto exposure): not tried again as long as the
    /// title asks the same.
    refused: Mutex<Option<([u32; 2], [u32; 2], bool)>>,
    /// A feature that no longer fits, given up by the context and waiting
    /// for the lists that still hold a share to retire; and what is asked
    /// since when ([`remake_step`]).
    remake: Mutex<Remake>,
    /// Made for FSR: the runtime's side ([`crate::fsr`]); none, for DLSS.
    fsr: Option<crate::fsr::Context>,
}

/// Since the start: features made and released, the detour's answers that
/// were not the title's.
static CREATED: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
static FORCED: AtomicU64 = AtomicU64::new(0);
/// Since the last report: evaluations, failed evaluations or creations,
/// resets asked, dispatches with nothing recorded (no host list or
/// resource), dispatches without an exposure texture, queries by type
/// (phase count, jitter, memory, other), and descriptions not known.
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
static NO_EXPOSURE: AtomicU64 = AtomicU64::new(0);
static QUERIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The last dispatch's render and output size.
static SIZES: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
/// The jitter passed since the last report: x and y, least and most.
static JITTER: Mutex<Option<[f32; 4]>> = Mutex::new(None);
/// Diagnostics: the pre-exposure passed since the last report, least and
/// most, and how many were not finite.
#[cfg(feature = "diagnostics")]
static PRE_EXPOSURE: Mutex<Option<([f32; 2], u64)>> = Mutex::new(None);

/// Diagnostics: what a dispatch asks, as far as it stays the same from
/// frame to frame: the five resources (colour, depth, motion vectors,
/// exposure, output), the render and output sizes, a reset, and whether
/// the pre-exposure and the frame's time are finite and above 0.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Asked {
    resources: [usize; 5],
    sizes: [u32; 4],
    reset: bool,
    sound: [bool; 2],
}

/// Diagnostics: a line at each dispatch that asks something other than the
/// one before it ([`Asked`]), the first 200: the log then has the frame at
/// which the title changed a resource, asked a reset or passed a value no
/// evaluation can use (a picture that goes black and stays so after a
/// change of scene is one of these, or is not the upscaler's).
#[cfg(feature = "diagnostics")]
fn asked(now: Asked, pre_exposure: f32, frame_ms: f32) {
    static LAST: Mutex<Option<Asked>> = Mutex::new(None);
    static SAID: AtomicU64 = AtomicU64::new(0);
    {
        let mut p = PRE_EXPOSURE.lock().unwrap_or_else(|e| e.into_inner());
        let p = p.get_or_insert(([f32::MAX, f32::MIN], 0));
        if pre_exposure.is_finite() {
            p.0 = [p.0[0].min(pre_exposure), p.0[1].max(pre_exposure)];
        } else {
            p.1 += 1;
        }
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some(now) {
        return;
    }
    let first = last.is_none();
    *last = Some(now);
    drop(last);
    if first || SAID.fetch_add(1, Relaxed) >= 200 {
        return;
    }
    let [colour, depth, vectors, exposure, output] = now.resources;
    tracing::debug!(
        frame = crate::frame::current(),
        colour = format_args!("{colour:#x}"),
        depth = format_args!("{depth:#x}"),
        motion_vectors = format_args!("{vectors:#x}"),
        exposure = format_args!("{exposure:#x}"),
        output = format_args!("{output:#x}"),
        render = format_args!("{}x{}", now.sizes[0], now.sizes[1]),
        upscale = format_args!("{}x{}", now.sizes[2], now.sizes[3]),
        reset = now.reset,
        pre_exposure,
        frame_ms,
        "upscaler: a dispatch asks other than the one before it"
    );
}

fn header_type(desc: *const u8) -> u64 {
    // SAFETY: the title passes a description, its type first.
    unsafe { desc.cast::<u64>().read_unaligned() }
}

fn read<T: Copy>(desc: *const u8, offset: usize) -> T {
    // SAFETY: a field of the description the title passed, by the layout
    // of `ffx_upscale.h`.
    unsafe { desc.add(offset).cast::<T>().read_unaligned() }
}

/// `ffxCreateContext(context, description, allocator)`: a context for the
/// upscaler taken ([`upscaler_of`]), fixed for its life; with the title's
/// own taken (the title took the FidelityFX path itself), for the default.
/// A context is written whatever the runtime answered: the title does not
/// test the result (`gctx_ffx_fsr_create_context_q`).
pub extern "system" fn create_context(context: *mut *mut c_void, desc: *const u8, _alloc: *const c_void) -> u32 {
    let _zone = victory_tracy::zone!("upscaler: create context");
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if header_type(desc) != CREATE_UPSCALE {
        once_unknown("create", header_type(desc));
        return FFX_UNKNOWN_DESCTYPE;
    }
    let upscaler = match upscaler_of(taken()) {
        OWN => [DLSS, FSR, DITTO].into_iter().find(|&u| ready(u)).unwrap_or(DLSS),
        u => u,
    };
    let (fsr, code) = match upscaler {
        FSR | DITTO => {
            let library = if upscaler == DITTO { crate::ffx::Library::Ditto } else { crate::ffx::Library::Amd };
            let (fsr, code) = crate::fsr::create(library, desc);
            (Some(fsr), code)
        }
        _ => (None, FFX_OK),
    };
    let ctx = Context {
        flags: read(desc, 0x10),
        max_render: [read(desc, 0x14), read(desc, 0x18)],
        max_upscale: [read(desc, 0x1C), read(desc, 0x20)],
        feature: Mutex::new(None),
        dispatches: AtomicU64::new(0),
        refused: Mutex::new(None),
        remake: Mutex::new(Remake::default()),
        fsr,
    };
    tracing::info!(
        upscaler = name(upscaler),
        flags = format_args!("{:#x}", ctx.flags),
        hdr = ctx.flags & FFX_HDR != 0,
        depth_inverted = ctx.flags & FFX_DEPTH_INVERTED != 0,
        auto_exposure = ctx.flags & FFX_AUTO_EXPOSURE != 0,
        max_render = format_args!("{}x{}", ctx.max_render[0], ctx.max_render[1]),
        max_upscale = format_args!("{}x{}", ctx.max_upscale[0], ctx.max_upscale[1]),
        "upscaler: the title made its FidelityFX context"
    );
    // SAFETY: the title's slot for the context.
    unsafe { context.write(Box::into_raw(Box::new(ctx)).cast()) };
    code
}

/// `ffxDestroyContext(context, allocator)`.
pub extern "system" fn destroy_context(context: *mut *mut c_void, _alloc: *const c_void) -> u32 {
    if context.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = unsafe { context.read() };
    if ctx.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: made by `create_context`; the title destroys it once.
    drop(unsafe { Box::from_raw(ctx.cast::<Context>()) });
    // SAFETY: the title's slot.
    unsafe { context.write(std::ptr::null_mut()) };
    tracing::debug!("upscaler: the title destroyed its FidelityFX context");
    FFX_OK
}

/// FSR's Halton number (`ffx_fsr3upscaler.cpp` `halton`).
fn halton(index: i32, base: i32) -> f32 {
    let (mut f, mut result) = (1.0f32, 0.0f32);
    let mut current = index;
    while current > 0 {
        f /= base as f32;
        result += f * (current % base) as f32;
        current = (current as f32 / base as f32).floor() as i32;
    }
    result
}

/// `ffxQuery(context, description)`: on an FSR context the runtime's
/// answer ([`crate::fsr::query`]), else answered here.
pub extern "system" fn query(context: *mut *mut c_void, desc: *mut u8) -> u32 {
    if desc.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = if context.is_null() { std::ptr::null_mut() } else { unsafe { context.read() } };
    if !ctx.is_null() {
        // SAFETY: made by `create_context`, alive until the title destroys
        // it.
        let ctx = unsafe { &*ctx.cast::<Context>() };
        if let Some(fsr) = &ctx.fsr
            && let Some(code) = crate::fsr::query(fsr, desc)
        {
            let i = match header_type(desc) {
                QUERY_PHASE_COUNT => 0,
                QUERY_JITTER_OFFSET => 1,
                _ => 2,
            };
            QUERIES[i].fetch_add(1, Relaxed);
            return code;
        }
    }
    let desc = desc.cast_const();
    match header_type(desc) {
        QUERY_PHASE_COUNT => {
            QUERIES[0].fetch_add(1, Relaxed);
            let render: u32 = read(desc, 0x10);
            let display: u32 = read(desc, 0x14);
            let out: *mut i32 = read(desc, 0x18);
            if render == 0 || out.is_null() {
                return FFX_PARAMETER;
            }
            // As FSR: 8 times the ratio of pixel areas.
            let count = (8.0f32 * (display as f32 / render as f32).powf(2.0)) as i32;
            // SAFETY: the title's out pointer.
            unsafe { out.write(count) };
            FFX_OK
        }
        QUERY_JITTER_OFFSET => {
            QUERIES[1].fetch_add(1, Relaxed);
            let index: i32 = read(desc, 0x10);
            let count: i32 = read(desc, 0x14);
            let (x, y): (*mut f32, *mut f32) = (read(desc, 0x18), read(desc, 0x20));
            if count <= 0 || x.is_null() || y.is_null() {
                return FFX_PARAMETER;
            }
            let i = index.rem_euclid(count) + 1;
            // SAFETY: the title's out pointers.
            unsafe {
                x.write(halton(i, 2) - 0.5);
                y.write(halton(i, 3) - 0.5);
            }
            FFX_OK
        }
        QUERY_GPU_MEMORY => {
            QUERIES[2].fetch_add(1, Relaxed);
            let out: *mut u64 = read(desc, 0x10);
            if out.is_null() {
                return FFX_PARAMETER;
            }
            // SAFETY: `FfxApiEffectMemoryUsage`: total, aliasable.
            unsafe {
                out.write_unaligned(0);
                out.add(1).write_unaligned(0);
            }
            FFX_OK
        }
        other => {
            QUERIES[3].fetch_add(1, Relaxed);
            once_unknown("query", other);
            FFX_UNKNOWN_DESCTYPE
        }
    }
}

fn once_unknown(call: &str, kind: u64) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::warn!(call, kind = format_args!("{kind:#x}"), "DLSS: a FidelityFX description of a kind not answered (said once)");
    }
}

fn once_failed(what: &str, result: u32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            result = %result_text(result),
            "DLSS: a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

/// The perf-quality value for a render-to-output ratio. A size on the
/// title's grid ([`GRID`]) lies a little to either side of its mode's
/// ratio.
fn perf_quality(ratio: f32) -> i32 {
    match ratio {
        r if r >= 0.98 => 5,  // DLAA
        r if r >= 0.65 => 2,  // MaxQuality (0.667)
        r if r >= 0.57 => 1,  // Balanced (0.58)
        r if r >= 0.49 => 0,  // MaxPerf (0.5)
        _ => 3,               // UltraPerformance (0.333)
    }
}

/// Makes a feature on `list` for a render size up to `render` and an output
/// of `output`.
fn make_feature(
    ngx: &Ngx,
    ctx: &Context,
    list: *mut c_void,
    render: [u32; 2],
    output: [u32; 2],
    auto_exposure: bool,
) -> Option<Feature> {
    let _zone = victory_tracy::zone!("upscaler: make the feature");
    let mut params = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { (ngx.allocate)(&mut params) };
    if !succeeded(result) || params.is_null() {
        once_failed("allocating a parameter map", result);
        return None;
    }
    let map = Map { params, layout: ngx.layout };
    let quality = perf_quality(render[0] as f32 / output[0].max(1) as f32);
    let mut flags = 0;
    if ctx.flags & FFX_HDR != 0 {
        flags |= DLSS_IS_HDR;
    }
    if ctx.flags & FFX_DISPLAY_RESOLUTION_MV == 0 {
        flags |= DLSS_MV_LOW_RES;
    }
    if ctx.flags & FFX_MV_JITTERED != 0 {
        flags |= DLSS_MV_JITTERED;
    }
    if ctx.flags & FFX_DEPTH_INVERTED != 0 {
        flags |= DLSS_DEPTH_INVERTED;
    }
    if auto_exposure {
        flags |= DLSS_AUTO_EXPOSURE;
    }
    map.set_u32(c"CreationNodeMask", 1);
    map.set_u32(c"VisibilityNodeMask", 1);
    map.set_u32(c"Width", render[0]);
    map.set_u32(c"Height", render[1]);
    map.set_u32(c"OutWidth", output[0]);
    map.set_u32(c"OutHeight", output[1]);
    map.set_i32(c"PerfQualityValue", quality);
    map.set_i32(c"DLSS.Feature.Create.Flags", flags);
    map.set_i32(c"DLSS.Enable.Output.Subrects", 0);
    map.set_i32(c"FreeMemOnReleaseFeature", 1);
    for hint in [
        c"DLSS.Hint.Render.Preset.DLAA",
        c"DLSS.Hint.Render.Preset.Quality",
        c"DLSS.Hint.Render.Preset.Balanced",
        c"DLSS.Hint.Render.Preset.Performance",
        c"DLSS.Hint.Render.Preset.UltraPerformance",
        c"DLSS.Hint.Render.Preset.UltraQuality",
    ] {
        map.set_u32(hint, ngx.preset);
    }
    let mut handle = std::ptr::null_mut();
    // (What the feature takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory("right before the DLSS feature is made");
    // SAFETY: an open host list, a map of the core's and its out pointer.
    let result = unsafe { (ngx.create)(list, NGX_FEATURE_SUPER_SAMPLING, params, &mut handle) };
    memory("right after the DLSS feature is made");
    if !succeeded(result) || handle.is_null() {
        // SAFETY: a map from `allocate`.
        unsafe { (ngx.destroy)(params) };
        once_failed("creating the feature", result);
        return None;
    }
    CREATED.fetch_add(1, Relaxed);
    tracing::info!(
        render = format_args!("{}x{}", render[0], render[1]),
        output = format_args!("{}x{}", output[0], output[1]),
        perf_quality = quality,
        preset = preset_name(ngx.preset),
        flags = format_args!("{flags:#x}"),
        "DLSS: feature made"
    );
    Some(Feature {
        handle: handle as usize,
        params: params as usize,
        history: History::default(),
        render,
        output,
        auto_exposure,
    })
}

/// A title resource's host copy, made readable as a draw's shader view is
/// (`draw.rs` `readable`): the title hands its upscaler inputs in a layout
/// shaders read them in.
fn input(list: &crate::host::HostList, resource: This) -> Option<*mut c_void> {
    input_resource(list, resource).map(ID3D12Resource::as_raw)
}

/// As [`input`], the host copy itself (for [`crate::fsr`]).
pub(crate) fn input_resource<'a>(list: &crate::host::HostList, resource: This) -> Option<&'a ID3D12Resource> {
    const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
    if resource.is_null() {
        return None;
    }
    let aliased = crate::resource::alias_of(resource).is_some_and(|source| crate::texture::alias(list, resource, source));
    #[cfg(feature = "diagnostics")]
    if !aliased
        && let Some(t) = crate::resource::host_resource(resource)
        && crate::texture::title_written(t)
    {
        crate::texture::used(resource);
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = aliased;
    crate::list::uses(list, resource, NON_PIXEL_SHADER_RESOURCE);
    crate::resource::host_resource(resource)
}

/// The output's host copy: the title hands its upscaler an output in the
/// unordered access layout.
fn output(list: &crate::host::HostList, resource: This) -> Option<*mut c_void> {
    output_resource(list, resource).map(ID3D12Resource::as_raw)
}

/// As [`output`], the host copy itself (for [`crate::fsr`]).
pub(crate) fn output_resource<'a>(list: &crate::host::HostList, resource: This) -> Option<&'a ID3D12Resource> {
    const UNORDERED_ACCESS: u32 = 0x8;
    if resource.is_null() {
        return None;
    }
    crate::list::uses(list, resource, UNORDERED_ACCESS);
    crate::resource::host_resource(resource)
}

/// What the card's time in the feature's making and evaluation goes under
/// (`crate::cardzones`).
pub(crate) const CARD_UPSCALING: &str = "layer: DLSS upscaling";

/// `ffxDispatch(context, description)`: on an FSR context the runtime's
/// dispatch ([`crate::fsr::dispatch`]), else DLSS evaluated where the
/// title's list stands.
pub extern "system" fn dispatch(context: *mut *mut c_void, desc: *const u8) -> u32 {
    let _zone = victory_tracy::zone!("upscaler: evaluate");
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if header_type(desc) != DISPATCH_UPSCALE {
        once_unknown("dispatch", header_type(desc));
        return FFX_UNKNOWN_DESCTYPE;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = unsafe { context.read() };
    if ctx.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: made by `create_context`, alive until the title destroys it.
    let ctx = unsafe { &*ctx.cast::<Context>() };
    let title_list = read::<usize>(desc, 0x10) as This;
    // `FfxApiResource`: the resource first, 0x30 bytes each.
    let resource = |offset: usize| read::<usize>(desc, offset) as This;
    let (color, depth, vectors, exposure, out) =
        (resource(0x18), resource(0x48), resource(0x78), resource(0xA8), resource(0x138));
    let mut jitter: [f32; 2] = [read(desc, 0x168), read(desc, 0x16C)];
    if ctx.fsr.is_none() && super_sampling_ready() && ngx().is_some_and(|ngx| ngx.negate_jitter) {
        jitter = [-jitter[0], -jitter[1]];
    }
    let scale: [f32; 2] = [read(desc, 0x170), read(desc, 0x174)];
    let render: [u32; 2] = [read(desc, 0x178), read(desc, 0x17C)];
    let upscale: [u32; 2] = [read(desc, 0x180), read(desc, 0x184)];
    let frame_ms: f32 = read(desc, 0x190);
    let pre_exposure: f32 = read(desc, 0x194);
    let reset = read::<u8>(desc, 0x198) != 0;
    let dispatch_flags: u32 = read(desc, 0x1AC);
    if dispatch_flags != 0 && ctx.fsr.is_none() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(flags = format_args!("{dispatch_flags:#x}"), "DLSS: a dispatch has FidelityFX flags DLSS has no input for (said once)");
        }
    }
    for (i, v) in render.iter().chain(&upscale).enumerate() {
        SIZES[i].store(*v, Relaxed);
    }
    {
        let mut j = JITTER.lock().unwrap_or_else(|e| e.into_inner());
        let j = j.get_or_insert([f32::MAX, f32::MIN, f32::MAX, f32::MIN]);
        *j = [j[0].min(jitter[0]), j[1].max(jitter[0]), j[2].min(jitter[1]), j[3].max(jitter[1])];
    }
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!(
                render = format_args!("{}x{}", render[0], render[1]),
                upscale = format_args!("{}x{}", upscale[0], upscale[1]),
                jitter = format_args!("{} {}", jitter[0], jitter[1]),
                motion_scale = format_args!("{} {}", scale[0], scale[1]),
                frame_ms,
                pre_exposure,
                reset,
                exposure_given = !exposure.is_null(),
                upscaler = if ctx.fsr.is_some() { "FSR" } else { "DLSS" },
                "upscaler: the title's first upscaler dispatch"
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    asked(
        Asked {
            resources: [color, depth, vectors, exposure, out].map(|r| r as usize),
            sizes: [render[0], render[1], upscale[0], upscale[1]],
            reset,
            sound: [pre_exposure.is_finite() && pre_exposure > 0.0, frame_ms.is_finite() && frame_ms > 0.0],
        },
        pre_exposure,
        frame_ms,
    );
    if let Some(fsr) = &ctx.fsr {
        return crate::fsr::dispatch(fsr, ctx.flags, desc, title_list);
    }
    let Some(ngx) = super_sampling_ready().then(ngx).flatten() else { return FFX_ERROR };
    let dispatch = ctx.dispatches.fetch_add(1, Relaxed).wrapping_add(1);
    let mut code = FFX_ERROR;
    let mut ran = false;
    let (title_depth, title_vectors) = (depth, vectors);
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        let found = (input(list, color), input(list, depth), input(list, vectors), output(list, out));
        let (Some(color), Some(depth), Some(vectors), Some(out)) = found else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    colour = found.0.is_some(),
                    depth = found.1.is_some(),
                    motion_vectors = found.2.is_some(),
                    output = found.3.is_some(),
                    "DLSS: a dispatch recorded nothing; a resource the title named has no host copy (false), and the \
                     output keeps what it had (said once; counted)"
                );
            }
            return;
        };
        let exposure = input(list, exposure);
        if exposure.is_none() {
            NO_EXPOSURE.fetch_add(1, Relaxed);
        }
        let raw = list.list.as_raw();
        let wanted_render = [ctx.max_render[0].max(render[0]), ctx.max_render[1].max(render[1])];
        // The feature for these sizes, made on this list if it is not yet.
        // NGX's creation records into the list (`make_feature`), failed or
        // not: the list's state is NGX's from then on.
        let mut made_here = false;
        let (feature, old) = {
            let mut slot = ctx.feature.lock().unwrap_or_else(|e| e.into_inner());
            // With no exposure texture the feature finds the exposure.
            let auto_exposure = ctx.flags & FFX_AUTO_EXPOSURE != 0 || exposure.is_none();
            let fits = slot.as_ref().is_some_and(|f| {
                f.output == upscale
                    && render[0] <= f.render[0]
                    && render[1] <= f.render[1]
                    && (f.auto_exposure || !auto_exposure)
            });
            let asked = (wanted_render, upscale, auto_exposure);
            let mut refused = ctx.refused.lock().unwrap_or_else(|e| e.into_inner());
            let mut remake = ctx.remake.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if fits {
                remake.asked = None;
                (slot.clone(), None)
            } else if *refused == Some(asked) {
                (None, slot.take())
            } else {
                let since = match remake.asked {
                    Some((a, t)) if a == asked => t,
                    _ => {
                        remake.asked = Some((asked, now));
                        now
                    }
                };
                let mut old = slot.take();
                if let Some(o) = &old {
                    remake.old = Some(Arc::downgrade(o));
                    remake.gave_up = Some(now);
                }
                let step = if old.is_some() || remake.old.is_some() {
                    let alive = match &old {
                        Some(o) => Arc::strong_count(o) > 1,
                        None => remake.old.as_ref().is_some_and(|w| w.strong_count() > 0),
                    };
                    let waited = remake.gave_up.map_or(Duration::ZERO, |t| now - t);
                    let survivor_alive = remake.survivor.as_ref().is_some_and(|w| w.strong_count() > 0);
                    if !survivor_alive {
                        remake.survivor = None;
                    }
                    let step = remake_step(now - since, remake_settle(), alive, survivor_alive, waited);
                    if step == RemakeStep::Make && alive {
                        remake.survivor = remake.old.clone();
                        tracing::info!(
                            waited_ms = waited.as_millis() as u64,
                            "DLSS: the old feature outlived the wait; the new one is made and the old one is watched, no further feature is made until one retires"
                        );
                    }
                    step
                } else {
                    RemakeStep::Make
                };
                if step != RemakeStep::Make {
                    if remake.said.is_none_or(|t| now - t >= Duration::from_secs(5)) {
                        remake.said = Some(now);
                        let held = step == RemakeStep::Releasing && remake.survivor.is_some();
                        tracing::info!(
                            held_back = held,
                            render = format_args!("{}x{}", wanted_render[0], wanted_render[1]),
                            upscale = format_args!("{}x{}", upscale[0], upscale[1]),
                            waiting_for = if step == RemakeStep::Settling { "the title to settle" } else { "the old feature's release" },
                            "DLSS: a new feature waits (the old one is given up first, so at most one extra is alive)"
                        );
                    }
                    (None, old)
                } else {
                    remake.old = None;
                    remake.gave_up = None;
                    remake.asked = None;
                    drop(old.take());
                    made_here = true;
                    crate::cardzones::own(list, CARD_UPSCALING);
                    let made = {
                        let _held = lock();
                        make_feature(ngx, ctx, raw, wanted_render, upscale, auto_exposure)
                    };
                    *refused = made.is_none().then_some(asked);
                    let feature = made.map(Arc::new);
                    *slot = feature.clone();
                    (feature, old)
                }
            }
        };
        // The context's share of a feature replaced goes outside the lock.
        drop(old);
        let Some(feature) = feature else {
            if made_here {
                // A failed creation may have set heaps, a root signature or
                // a pipeline of NGX's: the title's next draw sets its own.
                state.after_foreign(list);
                crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
            }
            return;
        };
        crate::cardzones::own(list, "layer: upscaler (DLSS)");
        let map = Map { params: feature.params as *mut Params, layout: ngx.layout };
        crate::cardzones::own(list, CARD_UPSCALING);
        let (result, reset) = {
            let _held = lock();
            if feature.history.skipped(dispatch) && !reset {
                // Said for the first few: a release build counts resets nowhere else.
                static SAID: AtomicU64 = AtomicU64::new(0);
                if SAID.fetch_add(1, Relaxed) < 3 {
                    tracing::info!(
                        dispatch,
                        "DLSS: history restarted, the upscaler did not get the dispatch before this one (said 3 times at most)"
                    );
                }
            }
            let reset = feature.history.needs_reset(dispatch, reset);
            map.set_resource(c"Color", color);
            map.set_resource(c"Output", out);
            map.set_resource(c"Depth", depth);
            map.set_resource(c"MotionVectors", vectors);
            map.set_resource(c"ExposureTexture", exposure.unwrap_or(std::ptr::null_mut()));
            map.set_f32(c"Jitter.Offset.X", jitter[0]);
            map.set_f32(c"Jitter.Offset.Y", jitter[1]);
            map.set_f32(c"MV.Scale.X", if scale[0] == 0.0 { 1.0 } else { scale[0] });
            map.set_f32(c"MV.Scale.Y", if scale[1] == 0.0 { 1.0 } else { scale[1] });
            map.set_i32(c"Reset", i32::from(reset));
            map.set_f32(c"Sharpness", 0.0);
            map.set_u32(c"DLSS.Render.Subrect.Dimensions.Width", render[0]);
            map.set_u32(c"DLSS.Render.Subrect.Dimensions.Height", render[1]);
            map.set_f32(c"DLSS.Pre.Exposure", if pre_exposure == 0.0 { 1.0 } else { pre_exposure });
            map.set_f32(c"DLSS.Exposure.Scale", 1.0);
            map.set_f32(c"FrameTimeDeltaInMsec", frame_ms);
            // SAFETY: an open host list, a live feature and its map.
            let result = unsafe { (ngx.evaluate)(raw, feature.handle as *const c_void, map.params, std::ptr::null()) };
            feature.history.evaluated(dispatch, result);
            (result, reset)
        };
        // NGX left the list in a state of its own; defer fixed-function state
        // restoration until after sharpening (if enabled) so fixed state is
        // emitted once and any title view heap bound by sharpen stays tracked.
        state.foreign_host_lost(list);
        // The list's run needs the feature: released only after it.
        list.hold(Box::new(feature));
        if succeeded(result) {
            EVALUATED.fetch_add(1, Relaxed);
            RESETS.fetch_add(u64::from(reset), Relaxed);
            code = FFX_OK;
            crate::sharpen::record(list, state, out, ctx.flags & FFX_HDR != 0);
            // The frame's depth, motion vectors and camera, for the frame
            // generated at its present.
            crate::dlssfg::dispatched(
                list,
                title_list,
                &crate::dlssfg::Dispatched {
                    depth: title_depth,
                    vectors: title_vectors,
                    render,
                    upscale,
                    vectors_scale: scale,
                    jitter,
                    reset,
                    planes: [read(desc, 0x19C), read(desc, 0x1A0)],
                    fov: read(desc, 0x1A4),
                    depth_inverted: ctx.flags & FFX_DEPTH_INVERTED != 0,
                    vectors_jittered: ctx.flags & FFX_MV_JITTERED != 0,
                    vectors_at_output: ctx.flags & FFX_DISPLAY_RESOLUTION_MV != 0,
                },
            );
        } else {
            once_failed("evaluating", result);
        }
        state.restore_fixed_state(list);
        crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                list = format_args!("{:#x}", title_list as usize),
                "DLSS: a dispatch recorded nothing; the list the title named has no host list, and the output keeps \
                 what it had (said once; counted)"
            );
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::{
        History, NgxProbeOutcome, Path, PathBuf, candidate_roots_from, classify_ngx_probe,
        expand_env_dir, models_present_in, normalize_env_dir, nvidia_candidates_from,
        parse_negate_jitter, parse_preset, select_model_folders, set_title_dir, title_dir,
    };

    const NGX_SUCCESS: u32 = 1;
    const NGX_FAIL: u32 = 0xBAD0_0000;

    fn unique_temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "victory-dlss-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn normalize_env_dir_strips_quotes_whitespace_and_dll_filename() {
        for blank in ["", "   ", "\t", "\"\"", "''", "\"   \"", "nvngx_dlss.dll"] {
            assert_eq!(normalize_env_dir(blank), None, "{blank:?}");
        }
        assert_eq!(
            normalize_env_dir(r#"  "C:\Game\nvidia-sdk"  "#),
            Some(PathBuf::from(r"C:\Game\nvidia-sdk"))
        );
        assert_eq!(
            normalize_env_dir(r"'C:\Game\dlss'"),
            Some(PathBuf::from(r"C:\Game\dlss"))
        );
        assert_eq!(
            normalize_env_dir(r#" "C:\Game\nvidia-sdk\Streamline\bin\x64\nvngx_dlss.dll" "#),
            Some(PathBuf::from(r"C:\Game\nvidia-sdk\Streamline\bin\x64"))
        );
        assert_eq!(
            normalize_env_dir(r"C:\Game\streamline\SL.INTERPOSER.DLL"),
            Some(PathBuf::from(r"C:\Game\streamline"))
        );
    }

    #[test]
    fn expand_env_dir_appends_streamline_x64_for_sdk_roots_only() {
        let root = PathBuf::from(r"C:\Game\nvidia-sdk");
        assert_eq!(
            expand_env_dir(root.clone()),
            vec![root.clone(), root.join(r"Streamline\bin\x64")]
        );
        let leaf = PathBuf::from(r"C:\Game\nvidia-sdk\Streamline\bin\x64");
        assert_eq!(expand_env_dir(leaf.clone()), vec![leaf]);
    }

    #[test]
    fn candidate_roots_and_nvidia_candidates_cover_vault_title_and_dedup() {
        let exe_dir = Path::new(r"C:\App\.vault\bin");
        let cwd = Path::new(r"c:/app/"); // duplicate of grandparent in different case/slashes
        let title = Path::new(r"D:\XboxGame");
        let home = Path::new(r"C:\Users\Player\AppData\Local\victory");
        let roots = candidate_roots_from(Some(exe_dir), Some(cwd), Some(title), Some(home));
        assert_eq!(
            roots,
            vec![
                PathBuf::from(r"C:\App\.vault\bin"),
                PathBuf::from(r"C:\App\.vault"),
                PathBuf::from(r"C:\App"),
                PathBuf::from(r"D:\XboxGame"),
                PathBuf::from(r"C:\Users\Player\AppData\Local\victory"),
                PathBuf::from(r"C:\Users\Player\AppData\Local\victory\.vault"),
            ]
        );
        let candidates = nvidia_candidates_from(&[], &roots);
        assert!(candidates.contains(&PathBuf::from(r"D:\XboxGame\nvidia-sdk\Streamline\bin\x64")));
        assert!(candidates.contains(&PathBuf::from(r"D:\XboxGame\nvidia-sdk")));
        assert!(candidates.contains(&PathBuf::from(r"D:\XboxGame\dlss")));
        assert!(candidates.contains(&PathBuf::from(r"D:\XboxGame\streamline")));
        assert!(candidates.contains(&PathBuf::from(r"D:\XboxGame")));
        assert!(candidates.contains(&PathBuf::from(r"C:\Users\Player\AppData\Local\victory\.vault\nvidia-sdk\Streamline\bin\x64")));
    }

    #[test]
    fn select_model_folders_orders_both_first_and_rejects_empty_dirs_and_zero_byte_dlls() {
        let root = unique_temp_dir("order");
        let empty_dir = root.join("empty");
        let zero_dir = root.join("zero");
        let sr_only = root.join("sr_only");
        let fg_only = root.join("fg_only");
        let both_dir = root.join("both");
        for d in [&empty_dir, &zero_dir, &sr_only, &fg_only, &both_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        // Zero-byte stub DLLs must be ignored.
        std::fs::write(zero_dir.join("nvngx_dlss.dll"), b"").unwrap();
        std::fs::write(zero_dir.join("nvngx_dlssg.dll"), b"").unwrap();
        // Single-DLL folders.
        std::fs::write(sr_only.join("nvngx_dlss.dll"), b"MZsr").unwrap();
        std::fs::write(fg_only.join("nvngx_dlssg.dll"), b"MZfg").unwrap();
        // Folder with both non-empty DLLs listed LAST in input candidates.
        std::fs::write(both_dir.join("nvngx_dlss.dll"), b"MZsr").unwrap();
        std::fs::write(both_dir.join("nvngx_dlssg.dll"), b"MZfg").unwrap();

        let dup_both = PathBuf::from(both_dir.to_string_lossy().to_uppercase());
        let selected = select_model_folders(vec![
            empty_dir.clone(),
            zero_dir.clone(),
            sr_only.clone(),
            fg_only.clone(),
            both_dir.clone(),
            dup_both,
        ]);
        assert_eq!(selected, vec![both_dir.clone(), sr_only.clone(), fg_only.clone()]);

        assert_eq!(models_present_in(&[empty_dir, zero_dir]), (false, false));
        assert_eq!(models_present_in(std::slice::from_ref(&sr_only)), (true, false));
        assert_eq!(models_present_in(std::slice::from_ref(&fg_only)), (false, true));
        assert_eq!(models_present_in(&[sr_only, fg_only]), (true, true));
        assert_eq!(models_present_in(&[both_dir]), (true, true));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ngx_probe_classification_decouples_super_sampling_from_frame_generation() {
        assert_eq!(classify_ngx_probe(Some(1), Some(0), Some(1)), NgxProbeOutcome::SuperSamplingReady);
        assert_eq!(classify_ngx_probe(Some(1), None, None), NgxProbeOutcome::SuperSamplingReady);
        assert_eq!(classify_ngx_probe(Some(0), Some(0), Some(1)), NgxProbeOutcome::FrameGenOnly);
        assert_eq!(classify_ngx_probe(None, None, Some(1)), NgxProbeOutcome::FrameGenOnly);
        assert_eq!(classify_ngx_probe(Some(1), Some(1), Some(1)), NgxProbeOutcome::FrameGenOnly);
        assert_eq!(classify_ngx_probe(Some(0), Some(0), Some(0)), NgxProbeOutcome::ShutdownCore);
        assert_eq!(classify_ngx_probe(Some(1), Some(1), Some(0)), NgxProbeOutcome::ShutdownCore);
        assert_eq!(classify_ngx_probe(None, None, None), NgxProbeOutcome::ShutdownCore);
    }

    #[test]
    fn title_dir_round_trips_and_clears_on_empty() {
        let prev = title_dir();
        set_title_dir(PathBuf::from(r"D:\Titles\Game"));
        assert_eq!(title_dir(), Some(PathBuf::from(r"D:\Titles\Game")));
        set_title_dir(PathBuf::new());
        assert_eq!(title_dir(), None);
        if let Some(p) = prev {
            set_title_dir(p);
        }
    }

    #[test]
    fn negate_jitter_flag_trims_environment_whitespace() {
        assert!(parse_negate_jitter(Some("negate")));
        assert!(parse_negate_jitter(Some(" negate \r\n")));
        assert!(!parse_negate_jitter(None));
        assert!(!parse_negate_jitter(Some("")));
        assert!(!parse_negate_jitter(Some("on")));
        assert!(!parse_negate_jitter(Some("negated")));
    }

    #[test]
    fn negate_jitter_word_ignores_case() {
        assert!(parse_negate_jitter(Some("NEGATE")));
        assert!(parse_negate_jitter(Some(" Negate\r")));
    }

    #[test]
    fn a_missed_dispatch_resets_history_once() {
        let history = History::default();
        assert!(history.needs_reset(1, false));
        history.evaluated(1, NGX_SUCCESS);
        assert!(!history.needs_reset(2, false));
        // Dispatch 2 has no host list or input, so NGX never sees it.
        assert!(history.needs_reset(3, false));
        history.evaluated(3, NGX_SUCCESS);
        assert!(!history.needs_reset(4, false));
    }

    #[test]
    fn a_failed_camera_cut_is_retried_on_the_next_evaluation() {
        let history = History::default();
        history.evaluated(1, NGX_SUCCESS);
        assert!(history.needs_reset(2, true));
        history.evaluated(2, NGX_FAIL);
        assert!(history.needs_reset(3, false));
        history.evaluated(3, NGX_FAIL);
        assert!(history.needs_reset(4, false));
        history.evaluated(4, NGX_SUCCESS);
        assert!(!history.needs_reset(5, false));
        assert!(History::default().needs_reset(5, false));
    }

    #[test]
    fn only_a_history_a_dispatch_does_not_follow_counts_as_skipped() {
        let history = History::default();
        // A new feature and one whose evaluation failed have no history to skip from.
        assert!(!history.skipped(1));
        history.evaluated(1, NGX_SUCCESS);
        assert!(!history.skipped(2));
        assert!(history.skipped(3));
        history.evaluated(3, NGX_FAIL);
        assert!(!history.skipped(4));
    }

    #[test]
    fn the_dlss_preset_is_a_letter_or_a_number_ngx_knows_else_refused() {
        // Unset or blank: M, nothing to say.
        for value in [None, Some(""), Some("  "), Some("\t")] {
            assert_eq!(parse_preset(value), Ok(13), "{value:?}");
        }
        assert_eq!(parse_preset(Some("L")), Ok(12));
        assert_eq!(parse_preset(Some(" k ")), Ok(11));
        assert_eq!(parse_preset(Some("13")), Ok(13));
        assert_eq!(parse_preset(Some("0")), Ok(0));
        assert_eq!(parse_preset(Some("15")), Ok(15));
        // Refused, with the trimmed value for the warning: the caller asks M.
        assert_eq!(parse_preset(Some("Z")), Err("Z"));
        assert_eq!(parse_preset(Some(" z ")), Err("z"));
        assert_eq!(parse_preset(Some("KL")), Err("KL"));
        assert_eq!(parse_preset(Some("16")), Err("16"));
        assert_eq!(parse_preset(Some("99")), Err("99"));
        assert_eq!(parse_preset(Some("-1")), Err("-1"));
        assert_eq!(parse_preset(Some("1.5")), Err("1.5"));
    }
}

/// The report's line (diagnostics builds): what was counted since the last.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    if !super_sampling_ready()
        && !crate::fsr::prepared_ready(crate::ffx::Library::Amd)
        && !crate::fsr::prepared_ready(crate::ffx::Library::Ditto)
    {
        return;
    }
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    let jitter = JITTER.lock().unwrap_or_else(|e| e.into_inner()).take();
    let jitter = jitter.map_or("none".to_owned(), |j| format!("x {:.3}..{:.3}, y {:.3}..{:.3}", j[0], j[1], j[2], j[3]));
    let s: Vec<u32> = SIZES.iter().map(|v| v.load(Relaxed)).collect();
    let pre = PRE_EXPOSURE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let pre = pre.map_or("none".to_owned(), |(p, bad)| format!("{}..{}, {bad} not finite", p[0], p[1]));
    let fsr = crate::fsr::report(frames);
    tracing::debug!(
        "  upscaler (VICTORY_UPSCALER) per frame: DLSS {:.2} evaluated, {:.2} failed, {:.2} resets, {:.2} dispatches \
         with nothing recorded (no host list or resource), {:.2} without an exposure texture; {fsr}; queries {:.2} \
         phase counts, {:.2} jitters, {:.2} memory, {:.2} other; jitter passed {jitter}; pre-exposure passed {pre}; \
         last render {}x{}, output {}x{}; since the start {} DLSS features made, {} released, {} mode picks answered \
         with FidelityFX",
        per(&EVALUATED),
        per(&FAILED),
        per(&RESETS),
        per(&SKIPPED),
        per(&NO_EXPOSURE),
        per(&QUERIES[0]),
        per(&QUERIES[1]),
        per(&QUERIES[2]),
        per(&QUERIES[3]),
        s[0],
        s[1],
        s[2],
        s[3],
        CREATED.load(Relaxed),
        RELEASED.load(Relaxed),
        FORCED.load(Relaxed),
    );
}
