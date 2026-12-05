//! Optional DittoSR FidelityFX API provider (`amd_fidelityfx_dx12.dll`),
//! loaded from `VICTORY_DITTOSR_PATH` (either a directory or direct DLL path)
//! or `dittosr\amd_fidelityfx_dx12.dll` beside `victory.exe`.
//!
//! Ported from `gamingwithhomie/larp` (`7bee226`, PR #170, GPL-3.0-or-later).
//! Because DittoSR is an open-source third-party FFX API drop-in DLL, it is
//! only loaded when explicitly enabled by the user (`VICTORY_DITTOSR_FG=1` /
//! `FRAME GEN TYPE = DITTOSR (DLL)`, or `VICTORY_DITTOSR_UPSCALE=1`).
//!
//! For frame generation DittoSR uses its own standalone context (no proxy swap
//! chain, `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`) driven via
//! three manual calls: `ffxConfigure`, `ffxDispatch` with FSR 3.1's prepare
//! descriptor (`0x0002_0004`, not `PREPARE_V2`), and `ffxDispatch` with
//! `DISPATCH_FRAMEGENERATION` (`0x0002_0003`). Put `frame_gen=1` and
//! `menu_key=0` in `dittosr.ini` beside the DLL so DittoSR does not hook the
//! swap chain. HUD preservation is done externally via [`crate::mvfg::interface`]
//! because DittoSR ignores `hudless_color` inside `ffxConfigure`.

use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::fsr::surface_format;
use super::{Library, plan};

const DLL_NAME: &str = "amd_fidelityfx_dx12.dll";
const OK: u32 = 0;

// FidelityFX API description types (`ffx_api.h`, `ffx_framegeneration.h`).
const CREATE_BACKEND_DX12: u64 = 0x0000_0002;
const CREATE_FRAMEGENERATION: u64 = 0x0002_0001;
const CONFIGURE_FRAMEGENERATION: u64 = 0x0002_0002;
const DISPATCH_FRAMEGENERATION: u64 = 0x0002_0003;
const DISPATCH_FRAMEGENERATION_PREPARE: u64 = 0x0002_0004;
const QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE: u64 = 0x0002_0007;
const CREATE_FRAMEGENERATION_VERSION: u64 = 0x0002_000e;

const HEADERS_VERSION: u32 = (4 << 22) | 2;

// Creation flags (`FfxApiCreateContextFramegenerationFlags`).
const MOTION_VECTORS_AT_OUTPUT: u32 = 1 << 1;
const MOTION_VECTORS_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;

// Dispatch/configure flag (`FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`).
const NO_SWAP_CHAIN: u32 = 1 << 3;

// Resource states and types.
const STATE_COMMON: u32 = 1 << 0;
const STATE_UNORDERED_ACCESS: u32 = 1 << 1;
const STATE_COMPUTE_READ: u32 = 1 << 2;
const TYPE_TEXTURE2D: u32 = 2;
const USAGE_UAV: u32 = 1 << 1;
const USAGE_DEPTHTARGET: u32 = 1 << 2;
const USAGE_STENCILTARGET: u32 = 1 << 5;

const TRANSFER_SRGB: u32 = 0;
const TRANSFER_SCRGB: u32 = 2;

#[repr(C)]
struct Header {
    kind: u64,
    next: *mut Header,
}

impl Header {
    fn new(kind: u64) -> Self {
        Header { kind, next: std::ptr::null_mut() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ResourceDescription {
    kind: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    mip_count: u32,
    flags: u32,
    usage: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Resource {
    resource: *mut c_void,
    description: ResourceDescription,
    state: u32,
}

impl Resource {
    const NONE: Resource = Resource {
        resource: std::ptr::null_mut(),
        description: ResourceDescription {
            kind: 0,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            mip_count: 0,
            flags: 0,
            usage: 0,
        },
        state: STATE_COMMON,
    };

    fn texture(texture: &ID3D12Resource, ffx_state: u32) -> Resource {
        // SAFETY: live D3D12 resource.
        let desc = unsafe { texture.GetDesc() };
        let is_depth = desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
            || matches!(
                desc.Format,
                DXGI_FORMAT_D16_UNORM
                    | DXGI_FORMAT_D32_FLOAT
                    | DXGI_FORMAT_D24_UNORM_S8_UINT
                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            );
        let has_stencil = is_depth
            && matches!(
                desc.Format,
                DXGI_FORMAT_D24_UNORM_S8_UINT
                    | DXGI_FORMAT_R24G8_TYPELESS
                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                    | DXGI_FORMAT_R32G8X24_TYPELESS
            );
        let depth = if has_stencil {
            USAGE_DEPTHTARGET | USAGE_STENCILTARGET
        } else if is_depth {
            USAGE_DEPTHTARGET
        } else {
            0
        };
        let usage = depth | if desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) { USAGE_UAV } else { 0 };
        let format = match desc.Format {
            DXGI_FORMAT_R32_TYPELESS if is_depth => surface_format(DXGI_FORMAT_D32_FLOAT),
            DXGI_FORMAT_R16_TYPELESS if is_depth => surface_format(DXGI_FORMAT_D16_UNORM),
            other => surface_format(other),
        };
        Resource {
            resource: texture.as_raw(),
            description: ResourceDescription {
                kind: TYPE_TEXTURE2D,
                format,
                width: desc.Width as u32,
                height: desc.Height,
                depth: u32::from(desc.DepthOrArraySize),
                mip_count: u32::from(desc.MipLevels),
                flags: 0,
                usage,
            },
            state: ffx_state,
        }
    }
}

#[repr(C)]
struct BackendDx12 {
    header: Header,
    device: *mut c_void,
}

#[repr(C)]
struct CreateDesc {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    format: u32,
}

#[repr(C)]
struct CreateVersion {
    header: Header,
    version: u32,
}

#[repr(C)]
struct Configure {
    header: Header,
    swap_chain: *mut c_void,
    present_callback: *const c_void,
    present_callback_context: *mut c_void,
    generation_callback: *const c_void,
    generation_callback_context: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: Resource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    frame: u64,
}

#[repr(C)]
struct Prepare {
    header: Header,
    frame: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    frame_ms: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov: f32,
    meters: f32,
    depth: Resource,
    vectors: Resource,
    position: [f32; 3],
    up: [f32; 3],
    right: [f32; 3],
    forward: [f32; 3],
}

#[repr(C)]
struct Generate {
    header: Header,
    list: *mut c_void,
    picture: Resource,
    outputs: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    frame: u64,
}

#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    total: u64,
    aliasable: u64,
}

#[repr(C)]
struct MemoryQuery {
    header: Header,
    usage: *mut MemoryUsage,
}

const _: () = {
    assert!(size_of::<Resource>() == 48);
    assert!(size_of::<CreateDesc>() == 40);
    assert!(size_of::<Configure>() == 144);
    assert!(size_of::<Prepare>() == 232);
    assert!(size_of::<Generate>() == 312);
};

type Handle = *mut c_void;
type Create = unsafe extern "C" fn(*mut Handle, *mut Header, *const c_void) -> u32;
type Destroy = unsafe extern "C" fn(*mut Handle, *const c_void) -> u32;
type ConfigureFn = unsafe extern "C" fn(*mut Handle, *const Header) -> u32;
type QueryFn = unsafe extern "C" fn(*mut Handle, *mut Header) -> u32;
type DispatchFn = unsafe extern "C" fn(*mut Handle, *const Header) -> u32;

struct Api {
    _library: Library,
    create: Create,
    destroy: Destroy,
    configure: ConfigureFn,
    query: Option<QueryFn>,
    dispatch: DispatchFn,
}

// SAFETY: loaded DLL exports remain immutable for the lifetime of the process.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// Resolves the DittoSR DLL path from an optional env value (either direct `.dll`
/// path or folder containing `amd_fidelityfx_dx12.dll`), falling back to
/// `<exe_dir>\dittosr\amd_fidelityfx_dx12.dll`.
pub fn resolve_dll_path(env_val: Option<&str>, exe_dir: Option<&Path>) -> PathBuf {
    if let Some(raw) = env_val.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")) {
            return p;
        }
        return p.join(DLL_NAME);
    }
    exe_dir
        .map(|d| d.join("dittosr").join(DLL_NAME))
        .unwrap_or_else(|| PathBuf::from("dittosr").join(DLL_NAME))
}

/// Active DittoSR DLL location from `VICTORY_DITTOSR_PATH` or `dittosr\` beside the exe.
pub fn dll_path() -> PathBuf {
    let env_val = std::env::var("VICTORY_DITTOSR_PATH").ok();
    let exe_path = std::env::current_exe().ok();
    resolve_dll_path(env_val.as_deref(), exe_path.as_deref().and_then(Path::parent))
}

/// Whether the DittoSR DLL file currently exists at [`dll_path`].
pub fn dll_present() -> bool {
    dll_path().is_file()
}

fn api() -> Result<&'static Api, String> {
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// Eagerly loads DittoSR's `amd_fidelityfx_dx12.dll` (cached once).
pub(crate) fn init() -> Result<(), String> {
    api().map(|_| ())
}

fn load() -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
    };
    let path = dll_path();
    if !path.is_file() {
        return Err(format!(
            "{} is missing (place DittoSR's {DLL_NAME} + dittosr.ini in dittosr\\ beside victory.exe or set VICTORY_DITTOSR_PATH)",
            path.display()
        ));
    }
    let abs = std::path::absolute(&path).unwrap_or(path);
    let w = super::wide(&abs);
    // SAFETY: NUL-terminated absolute path; altered search path lets DittoSR locate
    // companion DLLs (`amd_fidelityfx_dx12.orig.dll`) and `dittosr.ini` in its folder.
    let module = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module.is_null() {
        return Err(format!("{} failed to load ({})", abs.display(), std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: live module handle and NUL-terminated ASCII export name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{DLL_NAME} missing export {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: published `ffx_api.h` entry-point signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    tracing::info!(dll = %abs.display(), "DittoSR: loaded FidelityFX API provider");
    Ok(Api {
        create: get!(c"ffxCreateContext", Create),
        destroy: get!(c"ffxDestroyContext", Destroy),
        configure: get!(c"ffxConfigure", ConfigureFn),
        // SAFETY: optional `ffxQuery` export with published `ffx_api.h` signature.
        query: find(c"ffxQuery").ok().map(|f| unsafe { std::mem::transmute::<*const c_void, QueryFn>(f) }),
        dispatch: get!(c"ffxDispatch", DispatchFn),
        _library: library,
    })
}

pub(crate) fn create_flags(camera: &plan::Camera, format: DXGI_FORMAT) -> u32 {
    let mut flags = 0;
    if camera.depth_inverted() {
        flags |= DEPTH_INVERTED;
    }
    if camera.flags & plan::FFX_MOTION_VECTORS_JITTER_CANCELLATION != 0 {
        flags |= MOTION_VECTORS_JITTERED;
    }
    if camera.display_motion_vectors() {
        flags |= MOTION_VECTORS_AT_OUTPUT;
    }
    if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        flags |= HIGH_DYNAMIC_RANGE;
    }
    flags
}

/// Standalone DittoSR frame generation context (no replacement swap chain).
pub(crate) struct Context {
    handle: Handle,
    size: [u32; 2],
    format: DXGI_FORMAT,
    render: [u32; 2],
    flags: u32,
    next: AtomicU64,
    pub(crate) memory: u64,
}

// SAFETY: accessed exclusively under `crate::softfg`'s lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        if let Ok(api) = api() && !self.handle.is_null() {
            // SAFETY: context returned by `ffxCreateContext`; caller waited for in-flight lists.
            let code = unsafe { (api.destroy)(&mut self.handle, std::ptr::null()) };
            if code != OK {
                tracing::warn!(code, "DittoSR frame generation: ffxDestroyContext returned non-zero");
            }
        }
    }
}

pub(crate) struct Frame<'a> {
    pub swap_chain: *mut c_void,
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    pub picture: &'a ID3D12Resource,
    pub hudless: Option<&'a ID3D12Resource>,
    pub output: &'a ID3D12Resource,
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    pub camera: plan::Camera,
    pub frame_ms: f32,
    pub reset: bool,
}

impl Context {
    pub(crate) fn make(
        device: &ID3D12Device,
        size: [u32; 2],
        format: DXGI_FORMAT,
        render: [u32; 2],
        flags: u32,
    ) -> Result<Context, String> {
        let api = api()?;
        let render = [render[0].max(1), render[1].max(1)];
        let mut backend = BackendDx12 { header: Header::new(CREATE_BACKEND_DX12), device: device.as_raw() };
        let mut version = CreateVersion {
            header: Header { kind: CREATE_FRAMEGENERATION_VERSION, next: &raw mut backend.header },
            version: HEADERS_VERSION,
        };
        let mut desc = CreateDesc {
            header: Header { kind: CREATE_FRAMEGENERATION, next: &raw mut version.header },
            flags,
            display: size,
            max_render: render,
            format: surface_format(format),
        };
        let mut handle: Handle = std::ptr::null_mut();
        // SAFETY: descriptor chain stays alive through `ffxCreateContext`.
        let code = unsafe { (api.create)(&mut handle, &raw mut desc.header, std::ptr::null()) };
        if code != OK || handle.is_null() {
            return Err(format!(
                "DittoSR ffxCreateContext failed (code {code}; ensure frame_gen=1 in dittosr.ini)"
            ));
        }
        let mut usage = MemoryUsage::default();
        let memory = if let Some(query) = api.query {
            let mut mq = MemoryQuery {
                header: Header::new(QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE),
                usage: &raw mut usage,
            };
            // SAFETY: live context handle and stack output descriptor.
            if unsafe { query(&mut handle, &raw mut mq.header) } == OK { usage.total } else { 0 }
        } else {
            0
        };
        Ok(Context {
            handle,
            size,
            format,
            render,
            flags,
            next: AtomicU64::new(0),
            memory,
        })
    }

    pub(crate) fn fits(&self, size: [u32; 2], format: DXGI_FORMAT, render: [u32; 2], flags: u32) -> bool {
        self.size == size
            && self.format == format
            && self.flags == flags
            && render[0] <= self.render[0]
            && render[1] <= self.render[1]
    }

    pub(crate) fn generate(&self, list: &ID3D12GraphicsCommandList, f: &Frame<'_>) -> Result<(), String> {
        let api = api()?;
        let frame = self.next.fetch_add(1, Relaxed);
        let rect = [0, 0, f.size[0] as i32, f.size[1] as i32];
        let mut handle = self.handle;
        let configure = Configure {
            header: Header::new(CONFIGURE_FRAMEGENERATION),
            swap_chain: f.swap_chain,
            present_callback: std::ptr::null(),
            present_callback_context: std::ptr::null_mut(),
            generation_callback: std::ptr::null(),
            generation_callback_context: std::ptr::null_mut(),
            enabled: true,
            allow_async: false,
            hudless: f.hudless.map_or(Resource::NONE, |t| Resource::texture(t, STATE_COMPUTE_READ)),
            flags: NO_SWAP_CHAIN,
            only_generated: false,
            rect,
            frame,
        };
        // SAFETY: live context and filled configure descriptor.
        let code = unsafe { (api.configure)(&mut handle, &raw const configure.header) };
        if code != OK {
            return Err(format!("DittoSR ffxConfigure failed (code {code})"));
        }
        let vscale = f.camera.motion_scale.map(|v| if v.is_finite() && v != 0.0 { v } else { 1.0 });
        // FSR 3.1 prepare header (`0x2_0004`): DittoSR reads its prefix fields and ignores trailing camera axes.
        let prepare = Prepare {
            header: Header::new(DISPATCH_FRAMEGENERATION_PREPARE),
            frame,
            flags: NO_SWAP_CHAIN,
            list: list.as_raw(),
            render: f.camera.render,
            jitter: f.camera.jitter,
            vectors_scale: vscale,
            frame_ms: if f.frame_ms.is_finite() && f.frame_ms > 0.0 { f.frame_ms } else { 16.667 },
            reset: f.reset || f.camera.reset,
            near: f.camera.near,
            far: f.camera.far,
            fov: f.camera.fov_y,
            meters: 0.0,
            depth: Resource::texture(f.depth, STATE_COMPUTE_READ),
            vectors: Resource::texture(f.vectors, STATE_COMPUTE_READ),
            position: [0.0; 3],
            up: [0.0, 1.0, 0.0],
            right: [1.0, 0.0, 0.0],
            forward: [0.0, 0.0, 1.0],
        };
        // SAFETY: live context, open list, and resources in `NON_PIXEL_SHADER_RESOURCE`.
        let code = unsafe { (api.dispatch)(&mut handle, &raw const prepare.header) };
        if code != OK {
            return Err(format!("DittoSR prepare dispatch failed (code {code})"));
        }
        let mut outputs = [Resource::NONE; 4];
        outputs[0] = Resource::texture(f.output, STATE_UNORDERED_ACCESS);
        let hdr = f.format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let generate = Generate {
            header: Header::new(DISPATCH_FRAMEGENERATION),
            list: list.as_raw(),
            picture: Resource::texture(f.picture, STATE_COMPUTE_READ),
            outputs,
            count: 1,
            reset: f.reset || f.camera.reset,
            transfer: if hdr { TRANSFER_SCRGB } else { TRANSFER_SRGB },
            luminance: if hdr { [0.0, 80.0] } else { [0.0, 0.0] },
            rect,
            frame,
        };
        // SAFETY: live context, open list, input in compute-read, output in UAV state.
        let code = unsafe { (api.dispatch)(&mut handle, &raw const generate.header) };
        if code != OK {
            return Err(format!("DittoSR frame generation dispatch failed (code {code})"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_dittosr_path_from_dir_file_or_exe_folder() {
        let exe = Path::new(r"C:\Games\Victory");
        assert_eq!(resolve_dll_path(None, Some(exe)), PathBuf::from(r"C:\Games\Victory\dittosr\amd_fidelityfx_dx12.dll"));
        assert_eq!(resolve_dll_path(Some("   "), Some(exe)), PathBuf::from(r"C:\Games\Victory\dittosr\amd_fidelityfx_dx12.dll"));
        assert_eq!(resolve_dll_path(Some(r"D:\Mods\ditto"), Some(exe)), PathBuf::from(r"D:\Mods\ditto\amd_fidelityfx_dx12.dll"));
        assert_eq!(
            resolve_dll_path(Some(r"D:\Mods\custom_ditto.dll"), Some(exe)),
            PathBuf::from(r"D:\Mods\custom_ditto.dll")
        );
    }
}
