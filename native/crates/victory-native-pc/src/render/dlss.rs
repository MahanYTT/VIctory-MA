//! NVIDIA's DLSS in the place of the engine's own upscaler (`VICTORY_PC_DLSS=1` makes it ready; then the options `upscaler` and
//! `upscaler_mode` say whether it is used, and at which size).
//!
//! The engine can leave its last step to AMD's library, through four functions; it does so on the smaller console only. Here it is told to
//! ([`mode`]), and those four are answered by DLSS. What the engine hands over (colour, depth, motion, the jitter) is what DLSS wants too.
//!
//! The work is recorded in a list by itself ([`super::recorder::Recorder::upscale`]), so nothing of the engine's state has to be set anew.
//! NVIDIA's core is called by pointer from the driver's own library, as in victory-dilih 1.2.2 (GPL-3.0), whose code this is.
#![allow(dead_code)]
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList7, ID3D12Resource};
use windows::core::Interface;

/// Both sides of the size the engine draws at are multiples of this: it makes targets of a sixteenth of them.
const GRID: i32 = 16;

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
/// `NVSDK_NGX_Feature_RayReconstruction`.
const NGX_FEATURE_RAY_RECONSTRUCTION: i32 = 13;
const DLSS_IS_HDR: i32 = 1 << 0;
const DLSS_MV_LOW_RES: i32 = 1 << 1;
const DLSS_MV_JITTERED: i32 = 1 << 2;
const DLSS_DEPTH_INVERTED: i32 = 1 << 3;
const DLSS_AUTO_EXPOSURE: i32 = 1 << 6;
/// `NVSDK_NGX_DLSS_Hint_Render_Preset_M`: the second transformer model,
/// the preset here for every mode but DLAA.
const PRESET_M: u32 = 13;
/// `NVSDK_NGX_DLSS_Hint_Render_Preset_K`: NVIDIA's transformer preset for
/// DLAA (M is made for the smaller render sizes); unless `VICTORY_DLSS_PRESET`
/// names one.
const PRESET_K: u32 = 11;

/// `NVSDK_NGX_SUCCEED`.
fn succeeded(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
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
type GetParams = unsafe extern "C" fn(out: *mut *mut Params) -> u32;
type DestroyParams = unsafe extern "C" fn(params: *mut Params) -> u32;
type CreateFeature =
    unsafe extern "C" fn(list: *mut c_void, feature: i32, params: *mut Params, handle: *mut *mut c_void) -> u32;
type EvaluateFeature =
    unsafe extern "C" fn(list: *mut c_void, handle: *const c_void, params: *const Params, progress: *const c_void) -> u32;
type ReleaseFeature = unsafe extern "C" fn(handle: *mut c_void) -> u32;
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
struct Params {
    vtable: *const usize,
}

/// Where each `Set` and `Get` overload of `NVSDK_NGX_Parameter` is in its
/// table. Declared: `Set` for u64, f32, f64, u32, i32, D3D11, D3D12,
/// pointer, the same eight `Get`, then `Reset`. MSVC places the overloads
/// of one name in reverse order of declaration; which layout the core has
/// is found at start ([`probe`]).
#[derive(Clone, Copy, Debug)]
struct Layout {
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
struct Map {
    params: *mut Params,
    layout: Layout,
}

impl Map {
    fn slot(&self, index: usize) -> usize {
        // SAFETY: a live map from the core; its table has 17 entries and
        // every index here is below that.
        unsafe { (*self.params).vtable.add(index).read() }
    }

    fn set_u32(&self, name: &std::ffi::CStr, value: u32) {
        // SAFETY: the table's entry for this overload ([`Layout`]).
        let f: unsafe extern "C" fn(*mut Params, *const u8, u32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_u32)) };
        // SAFETY: a live map and a terminated name.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    fn set_i32(&self, name: &std::ffi::CStr, value: i32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, i32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_i32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    fn set_f32(&self, name: &std::ffi::CStr, value: f32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, f32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_f32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    fn set_resource(&self, name: &std::ffi::CStr, value: *mut c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *mut c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_d3d12)) };
        // SAFETY: as `set_u32`; NGX holds no reference to the resource.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    /// `Set(name, void*)`: NGX reads what it points at while it evaluates.
    fn set_pointer(&self, name: &std::ffi::CStr, value: *mut c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *mut c_void) =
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

    fn get_i32(&self, name: &std::ffi::CStr) -> Option<i32> {
        self.get(self.layout.get_i32, name).map(|v| v as u32 as i32)
    }

    fn get_u32(&self, name: &std::ffi::CStr) -> Option<u32> {
        self.get(self.layout.get_u32, name).map(|v| v as u32)
    }
}

/// The core's functions and what init gave.
struct Ngx {
    allocate: GetParams,
    destroy: DestroyParams,
    create: CreateFeature,
    evaluate: EvaluateFeature,
    release: ReleaseFeature,
    layout: Layout,
    preset: u32,
    /// The preset for DLAA (100%): `VICTORY_DLSS_PRESET`'s, else K.
    dlaa_preset: u32,

}

// SAFETY: function pointers into the core, and plain values.
unsafe impl Send for Ngx {}
// SAFETY: as above; calls into NGX go under [`LOCK`].
unsafe impl Sync for Ngx {}

static NGX: OnceLock<Ngx> = OnceLock::new();

/// NGX, once [`prepare`] made it ready.
fn ngx() -> Option<&'static Ngx> {
    NGX.get()
}

/// NGX's calls are not thread-safe: every one goes under this.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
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

/// NGX's own log lines (`VICTORY_DLSS_LOG=1`).
unsafe extern "C" fn ngx_log(message: *const u8, _level: u32, _feature: i32) {
    if message.is_null() {
        return;
    }
    // SAFETY: NGX passes a terminated string, valid for the call.
    let text = unsafe { std::ffi::CStr::from_ptr(message.cast()) };
    tracing::debug!("NGX: the library says: {}", text.to_string_lossy().trim_end());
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

/// The preset asked (`VICTORY_DLSS_PRESET`: a letter or the number), else M.
fn preset() -> u32 {
    match std::env::var("VICTORY_DLSS_PRESET") {
        Ok(v) => {
            let v = v.trim();
            match v.parse::<u32>() {
                Ok(n) => n,
                Err(_) => match v.to_ascii_uppercase().as_bytes() {
                    [c @ b'A'..=b'O'] => u32::from(c - b'A') + 1,
                    _ => PRESET_M,
                },
            }
        }
        Err(_) => PRESET_M,
    }
}

fn preset_name(preset: u32) -> String {
    match preset {
        1..=15 => char::from(b'A' + (preset - 1) as u8).to_string(),
        n => n.to_string(),
    }
}


/// Whether DLSS is asked for.
pub(crate) fn wanted() -> bool {
    std::env::var("VICTORY_PC_DLSS").is_ok_and(|v| v.trim() == "1")
}

/// It was made ready, and that did not work.
static NOT_THERE: AtomicBool = AtomicBool::new(false);

/// Whether the options for it do something: it is asked for, and nothing has failed (so far).
pub(crate) fn there() -> bool {
    wanted() && !NOT_THERE.load(Relaxed)
}

/// How much of the output's width and height the engine draws where no option says it (`VICTORY_PC_DLSS_SCALE`; two thirds, "Quality", unless asked
/// otherwise).
fn usual_scale() -> f32 {
    static SCALE: OnceLock<f32> = OnceLock::new();
    *SCALE.get_or_init(|| {
        let asked = std::env::var("VICTORY_PC_DLSS_SCALE").ok().and_then(|v| v.trim().parse::<f32>().ok());
        asked.filter(|s| LEAST.contains(s)).unwrap_or(2.0 / 3.0)
    })
}
const LEAST: std::ops::RangeInclusive<f32> = 0.33..=1.0;

/// What the player wants: whether DLSS is used, and the part of the output's width and height that is drawn, as bits (0: the usual one).
static OFF: AtomicBool = AtomicBool::new(false);
static SCALE: AtomicU32 = AtomicU32::new(0);
/// What the engine goes by: [`choice`] as it was when the engine last made its pictures ([`resets`]). All its sizes come out of one such time, so
/// between two of them it hears nothing of a change.
static TAKEN: AtomicU64 = AtomicU64::new(NOTHING);
const NOTHING: u64 = u64::MAX;

/// The option `upscaler`: 0 off, else DLSS (also if nothing is chosen).
pub(crate) fn choose(upscaler: Option<f64>) {
    OFF.store(upscaler == Some(0.0), Relaxed);
}

/// The option `upscaler_mode`: the part of the output's width and height.
pub(crate) fn choose_scale(scale: Option<f64>) {
    SCALE.store(scale.map(|s| s as f32).filter(|s| LEAST.contains(s)).map_or(0, f32::to_bits), Relaxed);
}

fn choice() -> u64 {
    if OFF.load(Relaxed) {
        // (The size is no matter then: a change of it is none.)
        return 0;
    }
    let scale = match SCALE.load(Relaxed) {
        0 => usual_scale(),
        bits => f32::from_bits(bits),
    };
    1 << 32 | u64::from(scale.to_bits())
}

/// What the engine is told: at its first question what is wanted, from then on what its last reset took.
fn taken() -> u64 {
    let wanted = choice();
    TAKEN.compare_exchange(NOTHING, wanted, Relaxed, Relaxed).map_or_else(|taken| taken, |_| wanted)
}

/// Whether DLSS is used, and at which part of the output.
fn used(taken: u64) -> Option<f64> {
    // (Two thirds as a number of 32 bits is a little too much.)
    (taken >> 32 != 0).then(|| (f64::from(f32::from_bits(taken as u32)) * 1e6).round() / 1e6)
}

fn scale() -> f64 {
    used(taken()).unwrap_or(2.0 / 3.0)
}

/// Where the engine keeps that it is to make its pictures anew (0: the place was not hooked, and a change counts from the next start on).
static REQUEST: AtomicUsize = AtomicUsize::new(0);
/// The engine's function that sets its sizes anew, the first of a reset to make anything.
pub(crate) static RESETS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn request_at(address: usize) {
    REQUEST.store(address, Release);
}

/// In place of that function: from here on the engine hears of the change.
pub(crate) extern "system" fn resets() {
    let wanted = choice();
    if TAKEN.swap(wanted, Relaxed) != wanted {
        match used(wanted) {
            Some(scale) => tracing::info!("DLSS: in use, at {scale:.4} of the output's width and height"),
            None => tracing::info!("DLSS: not in use, the game has its own upscaler"),
        }
    }
    // SAFETY: the function whose place this took.
    let engine: extern "system" fn() = unsafe { std::mem::transmute(RESETS.load(Acquire)) };
    engine()
}

/// The engine's render thread begins a frame: if the player wants something else than the engine goes by, it is asked to make its pictures anew. Only
/// here: it looks for the request twice at the end of a frame, and one it finds only the second time lets its other thread build a frame out of
/// what is just being taken away. (Found for the earlier layer, `victory-gpu`'s `dlss.rs`, GPL-3.0.)
pub(crate) fn frame_begins() {
    let request = REQUEST.load(Acquire);
    let taken = TAKEN.load(Relaxed);
    // (Pictures given up at the last change may still lie in the card's memory; there is not room for many sets of them.)
    if request != 0 && taken != NOTHING && taken != choice() && super::pictures_given_up() < super::GIVEN_UP {
        // SAFETY: a byte of the engine's that its own code sets to 1 for this.
        unsafe { (request as *mut u8).write_volatile(1) };
    }
}

/// One side of what the engine draws for a side of the output: on its grid, and no more than that.
fn side(output: i32, scale: f64) -> i32 {
    let lines = (f64::from(output) * scale / f64::from(GRID) + 0.5).floor() as i32;
    lines.min(output / GRID).max(1) * GRID
}

/// Makes NVIDIA's core ready, before the engine runs. `false`: there is no DLSS, and the engine keeps its own upscaler.
pub(crate) fn prepare() -> bool {
    if !wanted() {
        return false;
    }
    match super::card::get().ok_or_else(|| "there is no device".to_owned()).and_then(|card| ready(&card.device)) {
        Ok(said) => {
            tracing::info!("DLSS: {said}");
            true
        }
        Err(why) => {
            NOT_THERE.store(true, Relaxed);
            tracing::warn!("DLSS is not there, and the game keeps its own upscaler: {why}");
            false
        }
    }
}

pub(super) fn ready(device: &ID3D12Device) -> Result<String, String> {
    let (module, core) = load_core()?;
    let init = export(module, c"NVSDK_NGX_D3D12_Init_ProjectID")?;
    let get_capability = export(module, c"NVSDK_NGX_D3D12_GetCapabilityParameters")?;
    let allocate = export(module, c"NVSDK_NGX_D3D12_AllocateParameters")?;
    let destroy = export(module, c"NVSDK_NGX_D3D12_DestroyParameters")?;
    let create = export(module, c"NVSDK_NGX_D3D12_CreateFeature")?;
    let evaluate = export(module, c"NVSDK_NGX_D3D12_EvaluateFeature")?;
    let release = export(module, c"NVSDK_NGX_D3D12_ReleaseFeature")?;
    // SAFETY: the core's functions, of these signatures (`nvsdk_ngx.h`).
    let (init, get_capability, allocate, destroy, create, evaluate, release) = unsafe {
        (
            std::mem::transmute::<usize, InitProjectId>(init),
            std::mem::transmute::<usize, GetParams>(get_capability),
            std::mem::transmute::<usize, GetParams>(allocate),
            std::mem::transmute::<usize, DestroyParams>(destroy),
            std::mem::transmute::<usize, CreateFeature>(create),
            std::mem::transmute::<usize, EvaluateFeature>(evaluate),
            std::mem::transmute::<usize, ReleaseFeature>(release),
        )
    };
    let folder = folder();
    // (For good: the core looks there later too.)
    let paths: &'static [*const u16] = Box::leak(vec![Box::leak(wide(&folder).into_boxed_slice()).as_ptr()].into_boxed_slice());
    let log = std::env::var("VICTORY_DLSS_LOG").is_ok_and(|v| v == "1");
    let info: &'static CommonInfo = Box::leak(Box::new(CommonInfo {
        paths: paths.as_ptr(),
        path_count: 1,
        internal: std::ptr::null_mut(),
        log: log.then_some(ngx_log as LogCallback),
        log_level: u32::from(log),
        other_sinks_off: false,
    }));
    let data = wide(&std::env::temp_dir().to_string_lossy());
    const PROJECT: &std::ffi::CStr = c"6e0c1f52-5b0a-4c1e-9d63-2f1a7c9b4d10";
    // SAFETY: the core's function, with texts that end, our device, and what must stay for good.
    let result = unsafe {
        init(PROJECT.as_ptr().cast(), NGX_ENGINE_CUSTOM, c"1.0".as_ptr().cast(), data.as_ptr(), device.as_raw(), NGX_VERSION_API, info)
    };
    if !succeeded(result) {
        return Err(format!("the core does not begin ({result:#x}; {core})"));
    }
    let layout = probe(allocate, destroy).ok_or("the core's parameters are laid out in a way nobody knows")?;
    let mut caps = std::ptr::null_mut();
    // SAFETY: the core's function, which writes the pointer.
    let result = unsafe { get_capability(&mut caps) };
    if !succeeded(result) || caps.is_null() {
        return Err(format!("the core does not say what it can do ({result:#x})"));
    }
    let map = Map { params: caps, layout };
    let (there, why) = (map.get_i32(c"SuperSampling.Available"), map.get_i32(c"SuperSampling.FeatureInitResult"));
    // SAFETY: the core's own, asked for above.
    unsafe { destroy(caps) };
    if there != Some(1) {
        return Err(format!("not available ({there:?}, {why:?}); its model is looked for in {folder}"));
    }
    let preset = preset();
    let dlaa_preset = if std::env::var_os("VICTORY_DLSS_PRESET").is_some() { preset } else { PRESET_K };
    let _ = NGX.set(Ngx { allocate, destroy, create, evaluate, release, layout, preset, dlaa_preset });
    Ok(format!("ready ({core}; preset {}, {:.4} of the output's width and height)", preset_name(preset), scale()))
}

/// Where NVIDIA's model is (`nvngx_dlss.dll`): beside the program in `dlss`, unless somebody says otherwise.
pub(super) fn folder() -> String {
    let beside = || std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("dlss").to_string_lossy().into_owned()));
    std::env::var("VICTORY_DLSS_PATH").ok().filter(|p| !p.trim().is_empty()).or_else(beside).unwrap_or_else(|| "dlss".into())
}

/// The engine's functions as they were, and where it says what its libraries can do.
pub(crate) static MODE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static SIZE: AtomicUsize = AtomicUsize::new(0);
static CAPS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn caps_at(address: usize) {
    CAPS.store(address, Release);
}

/// In place of the engine's choice of the upscaler: AMD's library (7) wherever it would take its own (6) and has what the library needs.
pub(crate) extern "system" fn mode() -> u32 {
    // SAFETY: the function whose place this took; it finds out what there is when it is first called, so that is read behind it.
    let (chosen, caps) = unsafe {
        let engine: extern "system" fn() -> u32 = std::mem::transmute(MODE.load(Acquire));
        (engine(), (CAPS.load(Acquire) as *const u8).read_volatile())
    };
    match chosen {
        6 | 7 if caps & 0x40 != 0 && used(taken()).is_some() => 7,
        7 => 6,
        other => other,
    }
}

/// In place of the engine's size for that library, which is the whole output on any console but the smaller one.
pub(crate) extern "system" fn size(of: usize, width: *mut i32, height: *mut i32, out_width: i32, out_height: i32) -> i32 {
    // SAFETY: the function whose place this took, and the two numbers it writes.
    unsafe {
        let engine: extern "system" fn(usize, *mut i32, *mut i32, i32, i32) -> i32 = std::mem::transmute(SIZE.load(Acquire));
        engine(of, width, height, out_width, out_height);
        width.write(side(out_width, scale()));
        height.write(side(out_height, scale()));
        height.read()
    }
}

/// AMD's four functions, as ours.
pub(crate) fn instead(name: &str) -> Option<usize> {
    NGX.get()?;
    Some(match name {
        "ffxCreateContext" => create_context as *const () as usize,
        "ffxDestroyContext" => destroy_context as *const () as usize,
        "ffxDispatch" => dispatch as *const () as usize,
        "ffxQuery" => query as *const () as usize,
        _ => return None,
    })
}

/// DLSS for one pair of sizes.
struct Feature {
    handle: usize,
    params: usize,
    render: [u32; 2],
    output: [u32; 2],
    /// What [`TAKEN`] was: made for another size it is of another mode.
    of: u64,
}

impl Drop for Feature {
    fn drop(&mut self) {
        let Some(ngx) = NGX.get() else { return };
        let _held = lock();
        // SAFETY: the core's own, which no list uses any more ([`retire`]).
        unsafe {
            let result = (ngx.release)(self.handle as *mut c_void);
            if !succeeded(result) {
                tracing::warn!("DLSS: a feature could not be given back ({result:#x})");
            }
            (ngx.destroy)(self.params as *mut Params);
        }
    }
}

/// Features nobody uses from now on. The card may still have lists with them, but not for this long.
static OLD: Mutex<Vec<(Instant, Arc<Feature>)>> = Mutex::new(Vec::new());
const LONG: Duration = Duration::from_secs(5);

fn retire(feature: Option<Arc<Feature>>) {
    let gone: Vec<_> = {
        let mut old = OLD.lock().unwrap_or_else(PoisonError::into_inner);
        old.extend(feature.map(|f| (Instant::now(), f)));
        old.extract_if(.., |(since, _)| since.elapsed() > LONG).collect()
    };
    drop(gone);
}

/// What the engine made.
struct Context {
    flags: u32,
    most: [u32; 2],
    feature: Mutex<Option<Arc<Feature>>>,
    /// The sizes there could be none for: not tried again.
    refused: Mutex<Option<[[u32; 2]; 2]>>,
}

fn kind(desc: *const u8) -> u64 {
    // SAFETY: a description of the engine's, which begins with its kind.
    unsafe { desc.cast::<u64>().read_unaligned() }
}

fn read<T: Copy>(desc: *const u8, offset: usize) -> T {
    // SAFETY: a field of the engine's description, as `ffx_upscale.h` lays it out.
    unsafe { desc.add(offset).cast::<T>().read_unaligned() }
}

fn once(said: &'static AtomicBool, say: impl FnOnce()) {
    if !said.swap(true, Relaxed) {
        say();
    }
}

fn unknown(call: &str, kind: u64) -> u32 {
    static SAID: AtomicBool = AtomicBool::new(false);
    once(&SAID, || tracing::warn!("DLSS: the engine wants something of the library that nobody answers: {call}, kind {kind:#x}"));
    FFX_UNKNOWN_DESCTYPE
}

extern "system" fn create_context(context: *mut *mut c_void, desc: *const u8, _: *const c_void) -> u32 {
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if kind(desc) != CREATE_UPSCALE {
        return unknown("create", kind(desc));
    }
    let made = Context { flags: read(desc, 0x10), most: [read(desc, 0x14), read(desc, 0x18)], feature: Mutex::default(), refused: Mutex::default() };
    tracing::info!("DLSS: the engine makes its upscaler: at most {}x{}, flags {:#x}", made.most[0], made.most[1], made.flags);
    // SAFETY: the engine's place for it.
    unsafe { context.write(Box::into_raw(Box::new(made)).cast()) };
    FFX_OK
}

extern "system" fn destroy_context(context: *mut *mut c_void, _: *const c_void) -> u32 {
    if context.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the engine's place, with what `create_context` wrote; it is given back once.
    unsafe {
        let there = context.replace(std::ptr::null_mut()).cast::<Context>();
        if there.is_null() {
            return FFX_PARAMETER;
        }
        retire(Box::from_raw(there).feature.into_inner().unwrap_or_else(PoisonError::into_inner));
    }
    FFX_OK
}

/// The library's row of jitters.
fn halton(index: i32, base: i32) -> f32 {
    let (mut f, mut result, mut current) = (1.0f32, 0.0f32, index);
    while current > 0 {
        f /= base as f32;
        result += f * (current % base) as f32;
        current /= base;
    }
    result
}

extern "system" fn query(_: *mut *mut c_void, desc: *mut u8) -> u32 {
    if desc.is_null() {
        return FFX_PARAMETER;
    }
    let desc = desc.cast_const();
    match kind(desc) {
        QUERY_PHASE_COUNT => {
            let (render, display, out): (u32, u32, *mut i32) = (read(desc, 0x10), read(desc, 0x14), read(desc, 0x18));
            if render == 0 || out.is_null() {
                return FFX_PARAMETER;
            }
            // SAFETY: the engine's place for the answer.
            unsafe { out.write((8.0f32 * (display as f32 / render as f32).powi(2)) as i32) };
            FFX_OK
        }
        QUERY_JITTER_OFFSET => {
            let (index, count): (i32, i32) = (read(desc, 0x10), read(desc, 0x14));
            let (x, y): (*mut f32, *mut f32) = (read(desc, 0x18), read(desc, 0x20));
            if count <= 0 || x.is_null() || y.is_null() {
                return FFX_PARAMETER;
            }
            let i = index.rem_euclid(count) + 1;
            // SAFETY: as above.
            unsafe {
                x.write(halton(i, 2) - 0.5);
                y.write(halton(i, 3) - 0.5);
            }
            FFX_OK
        }
        QUERY_GPU_MEMORY => {
            let out: *mut [u64; 2] = read(desc, 0x10);
            if out.is_null() {
                return FFX_PARAMETER;
            }
            // SAFETY: as above.
            unsafe { out.write_unaligned([0; 2]) };
            FFX_OK
        }
        other => unknown("query", other),
    }
}

/// The mode for how much of the output is drawn.
fn quality(ratio: f32) -> i32 {
    match ratio {
        r if r >= 0.98 => 5,
        r if r >= 0.65 => 2,
        r if r >= 0.57 => 1,
        r if r >= 0.49 => 0,
        _ => 3,
    }
}

fn make(ngx: &Ngx, flags: u32, list: *mut c_void, render: [u32; 2], output: [u32; 2]) -> Result<Feature, String> {
    let mut params = std::ptr::null_mut();
    // SAFETY: the core's function, which writes the pointer.
    let result = unsafe { (ngx.allocate)(&mut params) };
    if !succeeded(result) || params.is_null() {
        return Err(format!("no parameters ({result:#x})"));
    }
    let map = Map { params, layout: ngx.layout };
    let quality = quality(render[0] as f32 / output[0].max(1) as f32);
    let has = |flag: u32| flags & flag != 0;
    let mut create = 0;
    for (on, flag) in [
        (has(FFX_HDR), DLSS_IS_HDR),
        (!has(FFX_DISPLAY_RESOLUTION_MV), DLSS_MV_LOW_RES),
        (has(FFX_MV_JITTERED), DLSS_MV_JITTERED),
        (has(FFX_DEPTH_INVERTED), DLSS_DEPTH_INVERTED),
    ] {
        create |= if on { flag } else { 0 };
    }
    map.set_u32(c"CreationNodeMask", 1);
    map.set_u32(c"VisibilityNodeMask", 1);
    map.set_u32(c"Width", render[0]);
    map.set_u32(c"Height", render[1]);
    map.set_u32(c"OutWidth", output[0]);
    map.set_u32(c"OutHeight", output[1]);
    map.set_i32(c"PerfQualityValue", quality);
    map.set_i32(c"DLSS.Feature.Create.Flags", create);
    map.set_i32(c"DLSS.Enable.Output.Subrects", 0);
    map.set_i32(c"FreeMemOnReleaseFeature", 1);
    map.set_u32(c"DLSS.Hint.Render.Preset.DLAA", ngx.dlaa_preset);
    for hint in [
        c"DLSS.Hint.Render.Preset.Quality",
        c"DLSS.Hint.Render.Preset.Balanced",
        c"DLSS.Hint.Render.Preset.Performance",
        c"DLSS.Hint.Render.Preset.UltraPerformance",
        c"DLSS.Hint.Render.Preset.UltraQuality",
    ] {
        map.set_u32(hint, ngx.preset);
    }
    let mut handle = std::ptr::null_mut();
    // SAFETY: a list that is being recorded, the core's parameters, and a place for the answer.
    let result = unsafe { (ngx.create)(list, NGX_FEATURE_SUPER_SAMPLING, params, &mut handle) };
    if !succeeded(result) || handle.is_null() {
        // SAFETY: the core's own, from above.
        unsafe { (ngx.destroy)(params) };
        return Err(format!("no feature ({result:#x})"));
    }
    tracing::info!("DLSS: {}x{} becomes {}x{}, mode {quality}, flags {create:#x}", render[0], render[1], output[0], output[1]);
    Ok(Feature { handle: handle as usize, params: params as usize, render, output, of: taken() })
}

/// Pictures DLSS made, and those it did not.
static MADE: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);

/// What the log says of it now and then; nothing: it is not in use.
pub(crate) fn line() -> Option<String> {
    NGX.get()?;
    Some(format!("DLSS: {} pictures made, {} not", MADE.load(Relaxed), FAILED.load(Relaxed)))
}

fn failed(why: &str) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    FAILED.fetch_add(1, Relaxed);
    if SAID.fetch_add(1, Relaxed) < 8 {
        tracing::warn!("DLSS: a picture is not made: {why}");
    }
}

/// The textures of one picture: colour, depth, motion, what it is lit by (if the engine says), and where it goes.
pub(crate) struct Given<'a> {
    pub(crate) color: &'a ID3D12Resource,
    pub(crate) depth: &'a ID3D12Resource,
    pub(crate) motion: &'a ID3D12Resource,
    pub(crate) exposure: Option<&'a ID3D12Resource>,
    pub(crate) output: &'a ID3D12Resource,
}

extern "system" fn dispatch(context: *mut *mut c_void, desc: *const u8) -> u32 {
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if kind(desc) != DISPATCH_UPSCALE {
        return unknown("dispatch", kind(desc));
    }
    // SAFETY: the engine's place, with what `create_context` wrote, which is there until the engine gives it back.
    let Some(ctx) = (unsafe { context.read().cast::<Context>().as_ref() }) else { return FFX_PARAMETER };
    let Some(ngx) = NGX.get() else { return FFX_ERROR };
    let list: usize = read(desc, 0x10);
    let objects = [0x18, 0x48, 0x78, 0xA8, 0x138].map(|at| read::<usize>(desc, at));
    let jitter: [f32; 2] = [read(desc, 0x168), read(desc, 0x16C)];
    let motion_scale: [f32; 2] = [read(desc, 0x170), read(desc, 0x174)];
    let render: [u32; 2] = [read(desc, 0x178), read(desc, 0x17C)];
    let output: [u32; 2] = [read(desc, 0x180), read(desc, 0x184)];
    let (milliseconds, before_exposure): (f32, f32) = (read(desc, 0x190), read(desc, 0x194));
    let reset = read::<u8>(desc, 0x198) != 0;
    static SAID: AtomicBool = AtomicBool::new(false);
    once(&SAID, || {
        tracing::info!("DLSS: the first picture: {render:?} to {output:?}, jitter {jitter:?}, motion times {motion_scale:?}, exposure {before_exposure}, textures {objects:x?}")
    });
    let has = |flag: u32| ctx.flags & flag != 0;
    let said = super::framegen::Said {
        render,
        motion_size: if has(FFX_DISPLAY_RESOLUTION_MV) { output } else { render },
        motion_scale,
        jitter,
        reset,
        planes: [read(desc, 0x19C), read(desc, 0x1A0)],
        fov: read(desc, 0x1A4),
        depth_inverted: has(FFX_DEPTH_INVERTED),
        motion_jittered: has(FFX_MV_JITTERED),
    };
    let mut copies = None;
    let mut result = Err("nothing was recorded".to_owned());
    let recorded = super::hooks::upscale(list, objects, |list: &ID3D12GraphicsCommandList7, given: &Given| {
        if super::framegen::on() {
            // SAFETY: an open list both are at home for, which keeps them.
            copies = unsafe { super::framegen::copies(list, given.depth, given.motion) }.inspect_err(|why| failed(why)).ok();
        }
        result = evaluate(ngx, ctx, list, given, [render, output], |map| {
            map.set_f32(c"Jitter.Offset.X", jitter[0]);
            map.set_f32(c"Jitter.Offset.Y", jitter[1]);
            map.set_f32(c"MV.Scale.X", if motion_scale[0] == 0.0 { 1.0 } else { motion_scale[0] });
            map.set_f32(c"MV.Scale.Y", if motion_scale[1] == 0.0 { 1.0 } else { motion_scale[1] });
            map.set_i32(c"Reset", i32::from(reset));
            map.set_f32(c"Sharpness", 0.0);
            map.set_u32(c"DLSS.Render.Subrect.Dimensions.Width", render[0]);
            map.set_u32(c"DLSS.Render.Subrect.Dimensions.Height", render[1]);
            map.set_f32(c"DLSS.Pre.Exposure", if before_exposure == 0.0 { 1.0 } else { before_exposure });
            map.set_f32(c"DLSS.Exposure.Scale", 1.0);
            map.set_f32(c"FrameTimeDeltaInMsec", milliseconds);
        });
    });
    match recorded.and_then(|list| result.map(|()| list)) {
        Ok(list) => {
            MADE.fetch_add(1, Relaxed);
            if let Some(copies) = copies {
                super::framegen::recorded(list, copies, said);
            }
            FFX_OK
        }
        Err(why) => {
            failed(&why);
            FFX_ERROR
        }
    }
}

fn evaluate(ngx: &Ngx, ctx: &Context, list: &ID3D12GraphicsCommandList7, given: &Given, [render, output]: [[u32; 2]; 2], say: impl FnOnce(&Map)) -> Result<(), String> {
    let feature = {
        let mut there = ctx.feature.lock().unwrap_or_else(PoisonError::into_inner);
        if !there.as_ref().is_some_and(|f| f.of == taken() && f.output == output && render[0] <= f.render[0] && render[1] <= f.render[1]) {
            let sizes = [[ctx.most[0].max(render[0]), ctx.most[1].max(render[1])], output];
            let mut refused = ctx.refused.lock().unwrap_or_else(PoisonError::into_inner);
            if *refused == Some(sizes) {
                return Err("there is no feature for this size".into());
            }
            retire(there.take());
            let made = {
                let _held = lock();
                make(ngx, ctx.flags, list.as_raw(), sizes[0], sizes[1])
            };
            match made {
                Ok(made) => *there = Some(Arc::new(made)),
                Err(why) => {
                    *refused = Some(sizes);
                    return Err(why);
                }
            }
        }
        there.clone().expect("just there")
    };
    let map = Map { params: feature.params as *mut Params, layout: ngx.layout };
    let _held = lock();
    map.set_resource(c"Color", given.color.as_raw());
    map.set_resource(c"Output", given.output.as_raw());
    map.set_resource(c"Depth", given.depth.as_raw());
    map.set_resource(c"MotionVectors", given.motion.as_raw());
    map.set_resource(c"ExposureTexture", given.exposure.map_or(std::ptr::null_mut(), Interface::as_raw));
    say(&map);
    // SAFETY: a list that is being recorded, a feature that is kept until long after it ran, and its parameters.
    let result = unsafe { (ngx.evaluate)(list.as_raw(), feature.handle as *const c_void, map.params, std::ptr::null()) };
    if succeeded(result) { Ok(()) } else { Err(format!("the core refuses ({result:#x})")) }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::render) fn begins(render: [u32; 2]) -> *mut c_void {
        let mut desc = [0u8; 0x40];
        desc[..8].copy_from_slice(&CREATE_UPSCALE.to_le_bytes());
        desc[0x10..0x14].copy_from_slice(&(FFX_HDR | FFX_DEPTH_INVERTED).to_le_bytes());
        desc[0x14..0x18].copy_from_slice(&render[0].to_le_bytes());
        desc[0x18..0x1c].copy_from_slice(&render[1].to_le_bytes());
        let mut context = std::ptr::null_mut();
        assert_eq!(create_context(&mut context, desc.as_ptr(), std::ptr::null()), FFX_OK);
        context
    }

    /// One picture, as `dispatch` has it made.
    pub(in crate::render) fn picture(context: *mut c_void, list: &ID3D12GraphicsCommandList7, given: &Given, sizes: [[u32; 2]; 2]) -> Result<(), String> {
        let ctx = unsafe { &*context.cast::<Context>() };
        evaluate(NGX.get().unwrap(), ctx, list, given, sizes, |map| {
            map.set_f32(c"Jitter.Offset.X", 0.0);
            map.set_f32(c"Jitter.Offset.Y", 0.0);
            map.set_f32(c"MV.Scale.X", 1.0);
            map.set_f32(c"MV.Scale.Y", 1.0);
            map.set_i32(c"Reset", 0);
            map.set_u32(c"DLSS.Render.Subrect.Dimensions.Width", sizes[0][0]);
            map.set_u32(c"DLSS.Render.Subrect.Dimensions.Height", sizes[0][1]);
            map.set_f32(c"DLSS.Pre.Exposure", 1.0);
            map.set_f32(c"DLSS.Exposure.Scale", 1.0);
            map.set_f32(c"FrameTimeDeltaInMsec", 16.0);
        })
    }

    #[test]
    fn a_choice_counts_from_the_next_reset_on() {
        extern "system" fn engine() {}
        RESETS.store(engine as *const () as usize, Release);
        let mut byte = 0u8;
        request_at(&raw mut byte as usize);
        // Nothing is asked of the engine before it asked for the first time.
        choose_scale(Some(0.5));
        frame_begins();
        assert_eq!((byte, scale()), (0, 0.5));
        frame_begins();
        assert_eq!(byte, 0);
        choose_scale(Some(1.0));
        assert_eq!(scale(), 0.5);
        frame_begins();
        assert_eq!(byte, 1);
        resets();
        assert_eq!((scale(), used(taken())), (1.0, Some(1.0)));
        // Off, and another size meanwhile: one change, and none for the size.
        choose(Some(0.0));
        resets();
        byte = 0;
        choose_scale(Some(2.0 / 3.0));
        frame_begins();
        assert_eq!((byte, used(taken())), (0, None));
        choose(None);
        resets();
        assert_eq!([side(3840, scale()), side(2160, scale())], [2560, 1440]);
        choose_scale(None);
        request_at(0);
    }

    #[test]
    fn the_engine_draws_on_its_grid() {
        assert_eq!([side(3840, 2.0 / 3.0), side(2160, 2.0 / 3.0)], [2560, 1440]);
        assert_eq!([side(2560, 2.0 / 3.0), side(1440, 2.0 / 3.0)], [1712, 960]);
        assert_eq!(side(1080, 1.0), 1072);
    }

    #[test]
    fn the_jitter_is_the_library_s() {
        assert_eq!([halton(1, 2), halton(2, 2), halton(3, 2)], [0.5, 0.25, 0.75]);
        assert!((halton(1, 3) - 1.0 / 3.0).abs() < 1e-6 && (halton(4, 3) - 4.0 / 9.0).abs() < 1e-6);
    }
}
