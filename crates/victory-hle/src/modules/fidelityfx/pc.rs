//! Host FidelityFX upscaling, adapted from Marvisak/VIctory PR #2751
//! (GPL-3.0-or-later). Enabled explicitly and independent of DLSS.

use super::*;
use std::ffi::{CStr, c_char};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Arc, OnceLock};
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::Interface;
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};

const UPSCALER_DLL: &str = "amd_fidelityfx_upscaler_dx12.dll";
const GET_VERSIONS: u64 = 4;
const OVERRIDE_VERSION: u64 = 5;
const GET_PROVIDER_VERSION: u64 = 6;
const QUERY_MEMORY_USAGE: u64 = 0x1_0009;
const NO_PROVIDER: u32 = 4;

#[repr(C)]
struct Versions {
    header: Header,
    effect: u64,
    device: *mut c_void,
    count: *mut u64,
    ids: *mut u64,
    names: *mut *const c_char,
}

#[repr(C)]
struct Backend {
    header: Header,
    device: *mut c_void,
}

#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

struct Module(usize);
impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: one owned reference from LoadLibraryExW.
        unsafe { FreeLibrary(self.0 as _) };
    }
}

struct Api {
    _library: Module,
    create: Create,
    destroy: Destroy,
    configure: Call,
    query: Call,
    dispatch: Call,
    device: ID3D12Device,
    provider_id: Option<u64>,
    is_amd: bool,
}

// SAFETY: D3D12 devices are free-threaded; the loaded DLL exports and selected
// provider ID are immutable for the lifetime of `API`.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

static API: OnceLock<Api> = OnceLock::new();

struct CreateChain {
    _backend: Box<Backend>,
    _override: Option<Box<OverrideVersion>>,
}

// SAFETY: retained immutably until `ffxDestroyContext`; `device` belongs to `API`.
unsafe impl Send for CreateChain {}
// SAFETY: as above.
unsafe impl Sync for CreateChain {}

struct Context {
    handle: Mutex<usize>,
    created: Created,
    _chain: CreateChain,
}

impl Drop for Context {
    fn drop(&mut self) {
        if let Some(api) = API.get() {
            let handle = *self.handle.get_mut().unwrap_or_else(|e| e.into_inner());
            let mut handle = handle as *mut c_void;
            // SAFETY: the title and any queued recording have released their reference.
            unsafe { (api.destroy)(&mut handle, null()) };
        }
    }
}

static CONTEXTS: Mutex<Option<HashMap<usize, Arc<Context>>>> = Mutex::new(None);

pub(super) fn init(dir: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let path = std::path::absolute(dir.join(UPSCALER_DLL)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("{} is missing (run `victory get-fsr`)", path.display()));
    }
    streamline::verify_signature_for(&path, "Advanced Micro Devices")?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a signed DLL, named by absolute path and resolved from its directory and System32.
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let library = Module(module as usize);
    let export = |name: &CStr| {
        // SAFETY: valid module and a nul-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const ())
            .ok_or_else(|| format!("missing {}", name.to_string_lossy()))
    };
    let device = streamline::host_upscale_device().ok_or("no host D3D12 device")?;
    let device_ptr = device.as_raw();
    // SAFETY: these are the signed SDK's published entry points.
    let mut api = unsafe {
        Api {
            _library: library,
            create: std::mem::transmute::<*const (), Create>(export(c"ffxCreateContext")?),
            destroy: std::mem::transmute::<*const (), Destroy>(export(c"ffxDestroyContext")?),
            configure: std::mem::transmute::<*const (), Call>(export(c"ffxConfigure")?),
            query: std::mem::transmute::<*const (), Call>(export(c"ffxQuery")?),
            dispatch: std::mem::transmute::<*const (), Call>(export(c"ffxDispatch")?),
            device,
            provider_id: None,
            is_amd: true,
        }
    };
    let mut count = 0;
    let mut versions = Versions {
        header: Header {
            kind: GET_VERSIONS,
            next: null_mut(),
        },
        effect: CREATE_UPSCALE,
        device: device_ptr,
        count: &mut count,
        ids: null_mut(),
        names: null_mut(),
    };
    // SAFETY: a null context enumerates providers for the live device.
    if unsafe { (api.query)(null_mut(), &mut versions.header) } != OK || count == 0 {
        return Err("the selected device exposes no PC FidelityFX upscaler".to_owned());
    }
    const MAX_PROVIDERS: u64 = 256;
    if count > MAX_PROVIDERS {
        return Err("implausible FidelityFX provider count".to_owned());
    }
    let mut ids = vec![0u64; count as usize];
    let mut names = vec![null::<c_char>(); count as usize];
    versions.ids = ids.as_mut_ptr();
    versions.names = names.as_mut_ptr();
    let mut offered = Vec::new();
    // SAFETY: buffers match `count` returned by the first query.
    if unsafe { (api.query)(null_mut(), &mut versions.header) } == OK {
        let n = (count as usize).min(ids.len());
        offered = (0..n)
            .map(|i| {
                let name = if names[i].is_null() {
                    String::new()
                } else {
                    // SAFETY: the SDK returns static NUL-terminated version strings.
                    unsafe { CStr::from_ptr(names[i]) }.to_string_lossy().into_owned()
                };
                (ids[i], name)
            })
            .collect();
    }
    let picked = pick_provider(&offered);
    api.provider_id = picked.map(|(id, _)| id);
    let _ = API.set(api);
    let list: Vec<&str> = offered.iter().map(|(_, name)| name.as_str()).collect();
    tracing::info!(
        count,
        offered = ?list,
        selected = picked.map(|(_, name)| name).unwrap_or("default"),
        dll = %path.display(),
        "PC FidelityFX upscaling available"
    );
    Ok(())
}

pub(super) fn init_ditto() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let raw = streamline::ditto::dll_path();
    if !raw.is_file() {
        return Err(format!(
            "{} is missing (place DittoSR's amd_fidelityfx_dx12.dll in dittosr\\ beside victory.exe or set VICTORY_DITTOSR_PATH)",
            raw.display()
        ));
    }
    let path = std::path::absolute(&raw).map_err(|e| e.to_string())?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: user-opted absolute DLL path; altered search lets DittoSR load optional
    // companion DLLs (`amd_fidelityfx_dx12.orig.dll`) and `dittosr.ini` from its folder.
    let module = unsafe { LoadLibraryExW(wide.as_ptr(), null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let library = Module(module as usize);
    let export = |name: &CStr| {
        // SAFETY: valid module handle and nul-terminated export name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const ())
            .ok_or_else(|| format!("missing {}", name.to_string_lossy()))
    };
    let device = streamline::host_upscale_device().ok_or("no host D3D12 device")?;
    let device_ptr = device.as_raw();
    // SAFETY: DittoSR implements the published FidelityFX API v2 entry points.
    let mut api = unsafe {
        Api {
            _library: library,
            create: std::mem::transmute::<*const (), Create>(export(c"ffxCreateContext")?),
            destroy: std::mem::transmute::<*const (), Destroy>(export(c"ffxDestroyContext")?),
            configure: std::mem::transmute::<*const (), Call>(export(c"ffxConfigure")?),
            query: std::mem::transmute::<*const (), Call>(export(c"ffxQuery")?),
            dispatch: std::mem::transmute::<*const (), Call>(export(c"ffxDispatch")?),
            device,
            provider_id: None,
            is_amd: false,
        }
    };
    let mut count = 0u64;
    let mut versions = Versions {
        header: Header { kind: GET_VERSIONS, next: null_mut() },
        effect: CREATE_UPSCALE,
        device: device_ptr,
        count: &mut count,
        ids: null_mut(),
        names: null_mut(),
    };
    let mut offered = Vec::new();
    // SAFETY: optional version enumeration on null context; DittoSR may return 0 and still
    // accept default provider creation.
    if unsafe { (api.query)(null_mut(), &mut versions.header) } == OK && count > 0 && count <= 256 {
        let mut ids = vec![0u64; count as usize];
        let mut names = vec![null::<c_char>(); count as usize];
        versions.ids = ids.as_mut_ptr();
        versions.names = names.as_mut_ptr();
        // SAFETY: buffers match `count` returned above.
        if unsafe { (api.query)(null_mut(), &mut versions.header) } == OK {
            let n = (count as usize).min(ids.len());
            offered = (0..n)
                .map(|i| {
                    let name = if names[i].is_null() {
                        String::new()
                    } else {
                        // SAFETY: static nul-terminated string returned by provider.
                        unsafe { CStr::from_ptr(names[i]) }.to_string_lossy().into_owned()
                    };
                    (ids[i], name)
                })
                .collect();
        }
    }
    let picked = pick_provider(&offered);
    api.provider_id = picked.map(|(id, _)| id);
    let _ = API.set(api);
    let list: Vec<&str> = offered.iter().map(|(_, name)| name.as_str()).collect();
    tracing::info!(
        offered = ?list,
        selected = picked.map(|(_, name)| name).unwrap_or("default"),
        dll = %path.display(),
        "DittoSR FidelityFX upscaling loaded"
    );
    Ok(())
}

const AUTO_EXPOSURE_FLAG: u32 = 1 << 5;
static PRE_EXPOSURE_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

fn parse_without_auto_exposure(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn without_auto_exposure() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| {
        parse_without_auto_exposure(std::env::var("VICTORY_FSR_AUTO_EXPOSURE").ok().as_deref())
    })
}

fn parse_pre_exposure(value: Option<&str>) -> Option<f32> {
    value?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

pub(super) fn set_pre_exposure(value: Option<f32>) {
    let bits = value
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or(0, f32::to_bits);
    PRE_EXPOSURE_BITS.store(bits, std::sync::atomic::Ordering::Relaxed);
}

fn pre_exposure_override() -> Option<f32> {
    let bits = PRE_EXPOSURE_BITS.load(std::sync::atomic::Ordering::Relaxed);
    if bits != u32::MAX {
        return (bits != 0).then(|| f32::from_bits(bits));
    }
    let init = parse_pre_exposure(std::env::var("VICTORY_FSR_PRE_EXPOSURE").ok().as_deref())
        .map_or(0, f32::to_bits);
    let _ = PRE_EXPOSURE_BITS.compare_exchange(
        u32::MAX,
        init,
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    );
    let now = PRE_EXPOSURE_BITS.load(std::sync::atomic::Ordering::Relaxed);
    (now != 0 && now != u32::MAX).then(|| f32::from_bits(now))
}

pub(super) fn active() -> bool {
    API.get().is_some()
}

pub(super) fn create(
    context: *mut *mut c_void,
    mut asked: CreateUpscale,
    memory: *const c_void,
) -> u32 {
    let Some(api) = API.get() else {
        return NO_PROVIDER;
    };
    if context.is_null() {
        return PARAMETER;
    }
    if api.is_amd && without_auto_exposure() {
        asked.flags &= !AUTO_EXPOSURE_FLAG;
    }
    let mut tail = asked.header.next;
    // SAFETY: the immediate extension, when present, is the title's borrowed descriptor.
    if let Some(extension) = unsafe { tail.as_ref() }
        && extension.kind == 0x100_0002
    {
        tail = extension.next;
    }
    let mut override_ver = api.provider_id.map(|id| {
        Box::new(OverrideVersion {
            header: Header {
                kind: OVERRIDE_VERSION,
                next: tail,
            },
            id,
        })
    });
    let mut backend = Box::new(Backend {
        header: Header {
            kind: 2,
            next: override_ver.as_deref_mut().map_or(tail, |v| &raw mut v.header),
        },
        device: api.device.as_raw(),
    });
    asked.header.next = &raw mut backend.header;
    // SAFETY: the SDK sees a DX12 backend (and optional version override) and the context output.
    let code = unsafe { (api.create)(context, &mut asked.header, memory) };
    if code != OK {
        tracing::warn!(code, render = ?asked.max_render, output = ?asked.max_output, "PC FidelityFX context creation failed");
        return code;
    }
    // SAFETY: successful creation initialized the output slot.
    let handle = unsafe { *context } as usize;
    if handle == 0 {
        return NO_PROVIDER;
    }
    let created = Created {
        flags: asked.flags,
        max_render: asked.max_render,
        max_output: asked.max_output,
        clamped: false,
    };
    CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(
            handle,
            Arc::new(Context {
                handle: Mutex::new(handle),
                created,
                _chain: CreateChain {
                    _backend: backend,
                    _override: override_ver,
                },
            }),
        );
    // Which upscaler AMD's DLL chose for this card (FSR 4 on RDNA 4, FSR 3.1
    // elsewhere): the log is the only place that says (port of RB-404/VIctory-NVIDIA-AMD 0061fa29).
    let provider = provider_version(api, context);
    victory_gpu::streamline::set_host_upscale_provider(provider.as_deref());
    tracing::info!(
        render = ?asked.max_render,
        output = ?asked.max_output,
        provider = provider.as_deref().unwrap_or("?"),
        "PC FidelityFX upscaler created"
    );
    OK
}

/// `ffxQueryGetProviderVersion` on a live context: AMD's name for the
/// provider behind it, such as "4.0.2"; `None` where it is not answered.
fn provider_version(api: &Api, context: *mut *mut c_void) -> Option<String> {
    #[repr(C)]
    struct ProviderVersion {
        header: Header,
        id: u64,
        name: *const std::ffi::c_char,
    }
    const _: () = assert!(size_of::<ProviderVersion>() == 32);
    let mut asked = ProviderVersion { header: Header { kind: GET_PROVIDER_VERSION, next: null_mut() }, id: 0, name: null() };
    // SAFETY: a live context just made and a descriptor to fill, as ffx_api.h gives them.
    if unsafe { (api.query)(context, &mut asked.header) } != OK || asked.name.is_null() {
        return None;
    }
    // SAFETY: the SDK returns a static, NUL-terminated name.
    Some(unsafe { CStr::from_ptr(asked.name) }.to_string_lossy().into_owned())
}

fn get(slot: *mut *mut c_void) -> Option<(usize, Arc<Context>)> {
    // SAFETY: the title supplies the shared context slot. A null slot means no context.
    let key = unsafe { *slot.as_ref()? } as usize;
    let contexts = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    Some((key, contexts.as_ref()?.get(&key)?.clone()))
}

pub(super) fn destroy(slot: *mut *mut c_void) -> Option<u32> {
    let (key, context) = get(slot)?;
    streamline::finish_host_upscale();
    CONTEXTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()?
        .remove(&key);
    drop(context);
    // SAFETY: the title owns a writable context slot, as required by the destroy ABI.
    unsafe { *slot = null_mut() };
    Some(OK)
}

pub(super) fn call(slot: *mut *mut c_void, desc: *mut Header, query: bool) -> Option<u32> {
    let api = API.get()?;
    // Device queries use Xbox device pointers and are handled by the original loader.
    if query
        // SAFETY: the caller passes a valid header pointer or null.
        && unsafe { desc.as_ref() }
            .is_some_and(|header| matches!(header.kind, GET_VERSIONS | QUERY_MEMORY_USAGE))
    {
        return None;
    }
    let (_, context) = get(slot)?;
    let handle = context.handle.lock().unwrap_or_else(|e| e.into_inner());
    let mut handle = *handle as *mut c_void;
    let call = if query { api.query } else { api.configure };
    // SAFETY: the description is borrowed for this call and the PC context is live.
    Some(unsafe { call(&mut handle, desc) })
}

struct Dispatch(DispatchUpscale);

// SAFETY: The title command list and textures travel separately as Upscale IDs.
// Before queuing, the header chain was checked empty and these fields
// are cleared. Recording installs the corresponding host references.
unsafe impl Send for Dispatch {}

impl Dispatch {
    fn record(
        mut self,
        api: &Api,
        context: &Context,
        list: &windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList,
        textures: [Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>; 7],
    ) -> bool {
        use windows::core::Interface;
        self.0.list = list.as_raw();
        for (desc, texture) in self.0.resources.iter_mut().zip(&textures) {
            desc.resource = texture.as_ref().map_or(null_mut(), Interface::as_raw);
        }
        if api.is_amd
            && let Some(pre) = pre_exposure_override()
        {
            self.0.pre_exposure = pre;
        }
        let handle = context.handle.lock().unwrap_or_else(|e| e.into_inner());
        let mut handle = *handle as *mut c_void;
        // SAFETY: the descriptors contain live host resources, and the PC context is retained.
        let code = unsafe { (api.dispatch)(&mut handle, &mut self.0.header) };
        if code == OK {
            once!(info, render = ?self.0.render_size, output = ?self.0.upscale_size,
                "PC FidelityFX recorded its first host upscale");
        } else {
            once!(warn, code, "PC FidelityFX refused a host upscale dispatch");
        }
        code == OK
    }
}

pub(super) fn dispatch(slot: *mut *mut c_void, desc: *mut Header) -> Option<u32> {
    let api = API.get()?;
    let (key, context) = get(slot)?;
    // SAFETY: an existing title context and a description supplied by its caller.
    let Some(header) = (unsafe { desc.as_ref() }) else {
        return Some(PARAMETER);
    };
    if header.kind != DISPATCH_UPSCALE || !header.next.is_null() {
        return Some(PARAMETER);
    }
    // SAFETY: the checked descriptor type begins with DispatchUpscale.
    let mut desc = unsafe { desc.cast::<DispatchUpscale>().read() };
    let up = upscale(&desc, &context.created, key);
    desc.list = null_mut();
    for resource in &mut desc.resources {
        resource.resource = null_mut();
    }
    let dispatch = Dispatch(desc);
    let queued = streamline::record_host_upscale(up, move |list, textures| {
        dispatch.record(api, &context, list, textures)
    });
    Some(if queued { OK } else { PARAMETER })
}

/// Picks the newest FSR 4.x provider (such as 4.1.2 INT8 on RDNA 3.5 / Radeon
/// 8060S, RDNA 3, and RDNA 2, or FP8 on RDNA 4), falling back to the newest
/// 3.1.x provider when FSR 4 is not offered.
fn fsr_version_override() -> Option<String> {
    std::env::var("VICTORY_FSR_VERSION")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
}

fn provider_version_matches(token: &str, wanted: &str) -> bool {
    token == wanted || token.strip_prefix(wanted).is_some_and(|rest| rest.starts_with('.'))
}

fn pick_provider_for<'a>(offered: &'a [(u64, String)], wanted: Option<&str>) -> Option<(u64, &'a str)> {
    let parse_ver = |token: &str| -> Option<(u32, u32, u32)> {
        let mut parts = token.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next().map(str::parse).transpose().ok()?.unwrap_or(0);
        parts.next().is_none().then_some((major, minor, patch))
    };
    let select = |filter: Option<&str>| {
        offered
            .iter()
            .filter_map(|(id, name)| {
                let (token, v) = name
                    .split_whitespace()
                    .find_map(|tok| parse_ver(tok).map(|v| (tok, v)))?;
                let ok = match filter {
                    Some(want) => provider_version_matches(token, want),
                    None => v >= (3, 1, 0),
                };
                ok.then_some((v, *id, name.as_str()))
            })
            .max_by_key(|(v, _, name)| (*v, !name.trim_end().ends_with('*')))
            .map(|(_, id, name)| (id, name))
    };
    if let Some(want) = wanted {
        if let Some(picked) = select(Some(want)) {
            return Some(picked);
        }
        tracing::warn!(wanted = want, "VICTORY_FSR_VERSION matched no offered provider; falling back to auto selection");
    }
    select(None)
}

/// Picks the newest FidelityFX upscaler provider when the runtime offers
/// multiple implementations (FSR 4 ML INT8 works across RDNA 3.5 / Strix Halo
/// 8060S, RDNA 3, and RDNA 2, or FP8 on RDNA 4), falling back to the newest
/// 3.1.x provider when FSR 4 is not offered (`VICTORY_FSR_VERSION` overrides).
fn pick_provider(offered: &[(u64, String)]) -> Option<(u64, &str)> {
    let wanted = fsr_version_override();
    pick_provider_for(offered, wanted.as_deref())
}

#[cfg(test)]
mod tests {
    use super::{parse_pre_exposure, parse_without_auto_exposure, pick_provider_for};

    #[test]
    fn auto_exposure_override_only_disables_explicitly() {
        assert!(!parse_without_auto_exposure(None));
        assert!(!parse_without_auto_exposure(Some("1")));
        assert!(!parse_without_auto_exposure(Some("on")));
        assert!(parse_without_auto_exposure(Some("0")));
        assert!(parse_without_auto_exposure(Some(" off ")));
        assert!(parse_without_auto_exposure(Some("FALSE")));
        assert!(parse_without_auto_exposure(Some("no")));
    }

    #[test]
    fn pre_exposure_override_accepts_only_positive_finite_floats() {
        assert_eq!(parse_pre_exposure(None), None);
        assert_eq!(parse_pre_exposure(Some("0.25")), Some(0.25));
        assert_eq!(parse_pre_exposure(Some(" 1.0 ")), Some(1.0));
        assert_eq!(parse_pre_exposure(Some("0")), None);
        assert_eq!(parse_pre_exposure(Some("-0.25")), None);
        assert_eq!(parse_pre_exposure(Some("NaN")), None);
    }

    #[test]
    fn picks_newest_fsr4_provider_then_fsr31() {
        let offered = vec![
            (4, "4.0.0".to_owned()),
            (1, "FSR 4.1.2 *".to_owned()),
            (2, "3.1.6".to_owned()),
            (3, "unknown".to_owned()),
        ];
        assert_eq!(pick_provider_for(&offered, None), Some((1, "FSR 4.1.2 *")));
        assert_eq!(pick_provider_for(&offered[2..], None), Some((2, "3.1.6")));
        assert_eq!(pick_provider_for(&offered[3..], None), None);
    }

    #[test]
    fn pick_provider_honors_fsr_version_override() {
        let offered = vec![
            (10, "FSR 4.1.2 *".to_owned()),
            (11, "4.0.0".to_owned()),
            (12, "FSR 3.1.6".to_owned()),
            (13, "3.1.4".to_owned()),
            (14, "FSR 3.0.4".to_owned()),
        ];
        assert_eq!(pick_provider_for(&offered, Some("3")), Some((12, "FSR 3.1.6")));
        assert_eq!(pick_provider_for(&offered, Some("3.1")), Some((12, "FSR 3.1.6")));
        assert_eq!(pick_provider_for(&offered, Some("4")), Some((10, "FSR 4.1.2 *")));
        assert_eq!(pick_provider_for(&offered, Some("9")), Some((10, "FSR 4.1.2 *")));
    }
}
