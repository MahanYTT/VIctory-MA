//! NVIDIA NVAPI dynamic loader, out-of-band queue tagging, and native RT
//! `op98` (`NvGetRayQueryCommittedTriangleObjectPosition`) triangle-vertex
//! fetch support.
//!
//! When qualified on native NVIDIA hardware (`VICTORY_RT_NVAPI_NATIVE`, default
//! on), bottom-level acceleration structures are built with NVAPI's
//! `ALLOW_DATA_ACCESS_EX` (`0x200`) flag and ray-query shaders read committed
//! triangle vertices directly from BLAS memory via `u127, space99`, eliminating
//! the software `rt_positions` indirection and (when `VICTORY_RT_NVAPI_ELIDE_COPIES`
//! is on and no active shader replacement reads the pool) eliding all BLAS
//! position copy dispatches and pool VRAM.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Interface, PCSTR, w};

pub(crate) use victory_shader::emit::sites::{
    NVAPI_REGISTER as NVAPI_EXTN_REGISTER, NVAPI_SPACE as NVAPI_EXTN_SPACE,
};

pub(crate) const NVAPI_BUILD_FLAG_ALLOW_DATA_ACCESS_EX: u32 = 0x200;

const ID_INITIALIZE: u32 = 0x0150_E828;
const ID_NOTIFY_OUT_OF_BAND_COMMAND_QUEUE: u32 = 0x03D6_E8CB;
const ID_SET_EXTN_SLOT_LOCAL_THREAD: u32 = 0x43D8_67C0;
const ID_IS_EXTN_OP_SUPPORTED: u32 = 0x3DFA_CEC8;
const ID_GET_RTAS_PREBUILD_EX: u32 = 0x8D02_5B77;
const ID_BUILD_RTAS_EX: u32 = 0xE24E_AD45;

/// `NV_OUT_OF_BAND_CQ_TYPE` from `nvapi.h`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
#[allow(dead_code)]
pub enum OutOfBandQueue {
    Render = 0,
    Present = 1,
    Ignore = 2,
    RenderPresent = 3,
    ExplicitCopy = 4,
}

type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *mut c_void;
type InitializeFn = unsafe extern "C" fn() -> i32;
type NotifyOobQueueFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type IsOpSupportedFn = unsafe extern "C" fn(*mut c_void, u32, *mut u8) -> i32;
type SetSlotSpaceFn = unsafe extern "C" fn(*mut c_void, u32, u32) -> i32;
type GetPrebuildExFn = unsafe extern "C" fn(*mut c_void, *mut NvGetPrebuildExParams) -> i32;
type BuildRtasExFn = unsafe extern "C" fn(*mut c_void, *const NvBuildRtasExParams) -> i32;

struct Core {
    query_interface: QueryInterfaceFn,
}

fn core() -> Result<&'static Core, &'static str> {
    static CORE: OnceLock<Result<Core, String>> = OnceLock::new();
    CORE.get_or_init(|| {
        // SAFETY: `LoadLibraryExW` pinned to `System32`; pointers checked non-null
        // before transmuting to NVIDIA's published C ABI signatures.
        unsafe {
            let Ok(dll) = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            else {
                return Err("no nvapi64.dll: the card's driver is not NVIDIA's".to_owned());
            };
            let Some(qi_raw) =
                GetProcAddress(dll, PCSTR::from_raw(c"nvapi_QueryInterface".as_ptr().cast()))
            else {
                return Err("nvapi64.dll has no nvapi_QueryInterface".to_owned());
            };
            let query_interface =
                std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryInterfaceFn>(
                    qi_raw,
                );
            let init_raw = query_interface(ID_INITIALIZE);
            if init_raw.is_null() {
                return Err("NVAPI has no NvAPI_Initialize".to_owned());
            }
            let init = std::mem::transmute::<*mut c_void, InitializeFn>(init_raw);
            let status = init();
            if status != 0 {
                return Err(format!("NvAPI_Initialize: status {status}"));
            }
            Ok(Core { query_interface })
        }
    })
    .as_ref()
    .map_err(String::as_str)
}

/// Resolves an NVAPI function pointer by interface ID via `System32\nvapi64.dll`.
pub fn query_interface(id: u32) -> Option<*const c_void> {
    let core = core().ok()?;
    // SAFETY: `nvapi_QueryInterface` returns a static function pointer or null.
    let ptr = unsafe { (core.query_interface)(id) };
    (!ptr.is_null()).then_some(ptr.cast_const())
}

/// Tags a D3D12 command queue via `NvAPI_D3D12_NotifyOutOfBandCommandQueue`.
pub fn notify_out_of_band_queue(queue: &ID3D12CommandQueue, kind: OutOfBandQueue) -> Option<i32> {
    static NOTIFY: OnceLock<Option<NotifyOobQueueFn>> = OnceLock::new();
    let notify = (*NOTIFY.get_or_init(|| {
        let ptr = query_interface(ID_NOTIFY_OUT_OF_BAND_COMMAND_QUEUE)?;
        // SAFETY: `0x03d6e8cb` matches `NotifyOobQueueFn`.
        Some(unsafe { std::mem::transmute::<*const c_void, NotifyOobQueueFn>(ptr) })
    }))?;
    // SAFETY: `queue.as_raw()` is a live `ID3D12CommandQueue`.
    let status = unsafe { notify(queue.as_raw(), kind as u32) };
    if status != 0 {
        tracing::debug!(status, kind = ?kind, "NvAPI_D3D12_NotifyOutOfBandCommandQueue failed");
    }
    Some(status)
}

#[repr(C)]
#[derive(Clone, Copy)]
union NvGeometryDescExData {
    triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC,
    aabbs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC,
    raw: [u8; 240],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NvGeometryDescEx {
    geom_type: u32,
    flags: u32,
    data: NvGeometryDescExData,
}

const _: () = assert!(size_of::<NvGeometryDescEx>() == 248);

#[repr(C)]
#[derive(Clone, Copy)]
struct NvBuildRtasInputsEx {
    ty: i32,
    flags: u32,
    num_descs: u32,
    descs_layout: i32,
    geometry_desc_stride_in_bytes: u32,
    descs_or_instances: u64,
}

#[repr(C)]
struct NvGetPrebuildExParams {
    version: u32,
    p_desc: *const NvBuildRtasInputsEx,
    p_info: *mut D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
}

const NV_GET_PREBUILD_EX_VER1: u32 = (size_of::<NvGetPrebuildExParams>() as u32) | (1 << 16);
const _: () = assert!(size_of::<NvBuildRtasInputsEx>() == 32);
const _: () = assert!(size_of::<NvGetPrebuildExParams>() == 24);
const _: () = assert!(NV_GET_PREBUILD_EX_VER1 == 0x0001_0018);

#[repr(C)]
#[derive(Clone, Copy)]
struct NvBuildRtasDescEx {
    dest: u64,
    inputs: NvBuildRtasInputsEx,
    source: u64,
    scratch: u64,
}

const _: () = assert!(size_of::<NvBuildRtasDescEx>() == 56);

#[repr(C)]
struct NvBuildRtasExParams {
    version: u32,
    p_desc: *const NvBuildRtasDescEx,
    num_postbuild_info_descs: u32,
    p_postbuild_info_descs: *const D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC,
}

const NV_BUILD_RTAS_EX_VER1: u32 = (size_of::<NvBuildRtasExParams>() as u32) | (1 << 16);
const _: () = assert!(size_of::<NvBuildRtasExParams>() == 32);
const _: () = assert!(NV_BUILD_RTAS_EX_VER1 == 0x0001_0020);

#[repr(C)]
#[derive(Clone, Copy)]
struct RtInstanceDesc {
    transform: [[f32; 4]; 3],
    id_and_mask: u32,
    contrib_and_flags: u32,
    accel: u64,
}

struct RtApi {
    local: SetSlotSpaceFn,
    op_supported: Option<IsOpSupportedFn>,
    prebuild: GetPrebuildExFn,
    build: BuildRtasExFn,
}

fn rt_api() -> Option<&'static RtApi> {
    static RT: OnceLock<Option<RtApi>> = OnceLock::new();
    RT.get_or_init(|| {
        // SAFETY: IDs match NVIDIA's published D3D12 NVAPI signatures and
        // `query_interface` rejects null pointers while keeping the DLL loaded.
        unsafe {
            Some(RtApi {
                local: std::mem::transmute::<*const c_void, SetSlotSpaceFn>(query_interface(
                    ID_SET_EXTN_SLOT_LOCAL_THREAD,
                )?),
                op_supported: query_interface(ID_IS_EXTN_OP_SUPPORTED)
                    .map(|p| std::mem::transmute::<*const c_void, IsOpSupportedFn>(p)),
                prebuild: std::mem::transmute::<*const c_void, GetPrebuildExFn>(query_interface(
                    ID_GET_RTAS_PREBUILD_EX,
                )?),
                build: std::mem::transmute::<*const c_void, BuildRtasExFn>(query_interface(
                    ID_BUILD_RTAS_EX,
                )?),
            })
        }
    })
    .as_ref()
}

pub(crate) struct ExtnSlotGuard<'a> {
    device: &'a ID3D12Device,
    local: SetSlotSpaceFn,
    // Slot registration is thread-local and must be reset on the creating thread.
    _thread: PhantomData<std::rc::Rc<()>>,
}

impl Drop for ExtnSlotGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: registration and device remain live on this thread.
        unsafe { (self.local)(self.device.as_raw(), u32::MAX, 0) };
    }
}

pub(crate) fn enter_extn_slot_space(
    device: &ID3D12Device,
    reg: u32,
    space: u32,
) -> windows::core::Result<ExtnSlotGuard<'_>> {
    let local = rt_api().ok_or(E_FAIL)?.local;
    // SAFETY: caller keeps `device` alive across PSO creation on this thread.
    if unsafe { local(device.as_raw(), reg, space) } != 0 {
        return Err(E_FAIL.into());
    }
    Ok(ExtnSlotGuard {
        device,
        local,
        _thread: PhantomData,
    })
}

fn convert_geometry_desc(g: &D3D12_RAYTRACING_GEOMETRY_DESC) -> NvGeometryDescEx {
    let mut entry = NvGeometryDescEx {
        geom_type: g.Type.0 as u32,
        flags: g.Flags.0 as u32,
        data: NvGeometryDescExData { raw: [0; 240] },
    };
    if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
        // SAFETY: checked `Type == TRIANGLES`.
        entry.data.triangles = unsafe { g.Anonymous.Triangles };
    } else if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS {
        // SAFETY: checked `Type == PROCEDURAL_PRIMITIVE_AABBS`.
        entry.data.aabbs = unsafe { g.Anonymous.AABBs };
    }
    entry
}

fn with_nv_geometries<R>(
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
    f: impl FnOnce(&[NvGeometryDescEx]) -> R,
) -> R {
    if geometries.len() <= 4 {
        let mut stack = [NvGeometryDescEx {
            geom_type: 0,
            flags: 0,
            data: NvGeometryDescExData { raw: [0; 240] },
        }; 4];
        for (dst, src) in stack.iter_mut().zip(geometries) {
            *dst = convert_geometry_desc(src);
        }
        f(&stack[..geometries.len()])
    } else {
        let heap: Vec<NvGeometryDescEx> = geometries.iter().map(convert_geometry_desc).collect();
        f(&heap)
    }
}

/// Queries bottom-level AS prebuild info via `NvAPI_D3D12_GetRaytracingAccelerationStructurePrebuildInfoEx`
/// with `ALLOW_DATA_ACCESS_EX`.
pub(crate) fn prebuild_blas_ex(
    device: &ID3D12Device5,
    flags: u32,
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
    info: &mut D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
) -> bool {
    if geometries.is_empty()
        || geometries
            .iter()
            .any(|g| g.Type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES)
    {
        return false;
    }
    let Some(prebuild_ex) = rt_api().map(|nv| nv.prebuild) else {
        return false;
    };
    with_nv_geometries(geometries, |nv_geoms| {
        let nv_inputs = NvBuildRtasInputsEx {
            ty: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL.0,
            flags: flags | NVAPI_BUILD_FLAG_ALLOW_DATA_ACCESS_EX,
            num_descs: nv_geoms.len() as u32,
            descs_layout: D3D12_ELEMENTS_LAYOUT_ARRAY.0,
            geometry_desc_stride_in_bytes: size_of::<NvGeometryDescEx>() as u32,
            descs_or_instances: if nv_geoms.is_empty() {
                0
            } else {
                nv_geoms.as_ptr() as u64
            },
        };
        let mut params = NvGetPrebuildExParams {
            version: NV_GET_PREBUILD_EX_VER1,
            p_desc: &raw const nv_inputs,
            p_info: info as *mut _,
        };
        // SAFETY: `device`, `nv_geoms`, `nv_inputs`, `params`, and `info` outlive the call.
        unsafe { prebuild_ex(device.as_raw(), &raw mut params) == 0 }
    })
}

/// Records a bottom-level AS build via `NvAPI_D3D12_BuildRaytracingAccelerationStructureEx`
/// with `ALLOW_DATA_ACCESS_EX`.
pub(crate) fn build_blas_ex(
    list: &ID3D12GraphicsCommandList4,
    desc: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
    postbuild: Option<&D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC>,
) -> bool {
    let Some(build_ex) = rt_api().map(|nv| nv.build) else {
        return false;
    };
    if desc.Inputs.Type != D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL {
        return false;
    }
    let count = desc.Inputs.NumDescs as usize;
    let invoke = |nv_geoms: &[NvGeometryDescEx]| -> bool {
        if nv_geoms.is_empty()
            || nv_geoms
                .iter()
                .any(|g| g.geom_type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES.0 as u32)
        {
            return false;
        }
        let nv_inputs = NvBuildRtasInputsEx {
            ty: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL.0,
            flags: (desc.Inputs.Flags.0 as u32) | NVAPI_BUILD_FLAG_ALLOW_DATA_ACCESS_EX,
            num_descs: nv_geoms.len() as u32,
            descs_layout: D3D12_ELEMENTS_LAYOUT_ARRAY.0,
            geometry_desc_stride_in_bytes: size_of::<NvGeometryDescEx>() as u32,
            descs_or_instances: if nv_geoms.is_empty() {
                0
            } else {
                nv_geoms.as_ptr() as u64
            },
        };
        let desc_ex = NvBuildRtasDescEx {
            dest: desc.DestAccelerationStructureData,
            inputs: nv_inputs,
            source: desc.SourceAccelerationStructureData,
            scratch: desc.ScratchAccelerationStructureData,
        };
        let (num_post, p_post) = match postbuild {
            Some(p) => (1u32, p as *const _),
            None => (0u32, null()),
        };
        let params = NvBuildRtasExParams {
            version: NV_BUILD_RTAS_EX_VER1,
            p_desc: &raw const desc_ex,
            num_postbuild_info_descs: num_post,
            p_postbuild_info_descs: p_post,
        };
        // SAFETY: `list` is open and all referenced descriptors outlive the call.
        unsafe { build_ex(list.as_raw(), &raw const params) == 0 }
    };
    if count == 0 {
        return invoke(&[]);
    }
    if desc.Inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY {
        // SAFETY: `Inputs` is a valid bottom-level ARRAY description of `count` elements.
        let ptr = unsafe { desc.Inputs.Anonymous.pGeometryDescs };
        if ptr.is_null() {
            return false;
        }
        // SAFETY: caller guarantees `pGeometryDescs` points to `count` valid geometry descs.
        let geoms = unsafe { std::slice::from_raw_parts(ptr, count) };
        with_nv_geometries(geoms, invoke)
    } else if desc.Inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS {
        // SAFETY: `Inputs` is a valid bottom-level ARRAY_OF_POINTERS description.
        let ptrs = unsafe { desc.Inputs.Anonymous.ppGeometryDescs };
        if ptrs.is_null() {
            return false;
        }
        // SAFETY: caller guarantees `ppGeometryDescs` points to `count` valid pointers.
        let slice = unsafe { std::slice::from_raw_parts(ptrs, count) };
        let mut heap = Vec::with_capacity(count);
        for &p in slice {
            if p.is_null() {
                return false;
            }
            // SAFETY: non-null entry in `ppGeometryDescs`.
            heap.push(convert_geometry_desc(unsafe { &*p }));
        }
        invoke(&heap)
    } else {
        false
    }
}

struct EventGuard(HANDLE);

impl Drop for EventGuard {
    fn drop(&mut self) {
        // SAFETY: owns a live Win32 event handle returned by `CreateEventW`.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

unsafe fn wait_fence(
    queue: &ID3D12CommandQueue,
    fence: &ID3D12Fence,
    event: HANDLE,
) -> Result<(), String> {
    // SAFETY: caller guarantees `queue`, `fence`, and `event` are live handles.
    unsafe {
        queue.Signal(fence, 1).map_err(|e| format!("Signal: {e}"))?;
        if fence.GetCompletedValue() >= 1 {
            return Ok(());
        }
        if fence.SetEventOnCompletion(1, event).is_ok() {
            WaitForSingleObject(event, INFINITE);
        } else {
            while fence.GetCompletedValue() < 1 {
                std::thread::yield_now();
            }
        }
        Ok(())
    }
}

fn create_probe_buffer(
    device: &ID3D12Device,
    heap_type: D3D12_HEAP_TYPE,
    size: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: `heap`, `desc`, and `res` are valid for the call.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut res)
    }
    .map_err(|e| format!("CreateCommittedResource: {e}"))?;
    res.ok_or_else(|| "CreateCommittedResource returned null".to_owned())
}

fn create_probe_pso(
    device: &ID3D12Device,
    dxil: &[u8],
) -> Result<(ID3D12RootSignature, ID3D12PipelineState), String> {
    let space = victory_shader::emit::ROOT_CBV_SPACE;
    let range = [D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
        NumDescriptors: 1,
        BaseShaderRegister: NVAPI_EXTN_REGISTER,
        RegisterSpace: NVAPI_EXTN_SPACE,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
        OffsetInDescriptorsFromTableStart: 0,
    }];
    let params = [
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: u32::from(victory_shader::emit::sites::SLOT_RTAS),
                    RegisterSpace: space,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: 0,
                    RegisterSpace: space,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: range.as_ptr(),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let ver = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    // SAFETY: `ver` and referenced parameter arrays outlive serialization.
    unsafe { D3D12SerializeVersionedRootSignature(&ver, &mut blob, None) }
        .map_err(|e| format!("D3D12SerializeVersionedRootSignature: {e}"))?;
    let blob = blob.ok_or_else(|| "serialized root signature blob missing".to_owned())?;
    // SAFETY: `blob` owns the serialized bytes until dropped.
    let rs_bytes =
        unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
    // SAFETY: valid serialized root signature.
    let root: ID3D12RootSignature =
        unsafe { device.CreateRootSignature(0, rs_bytes) }.map_err(|e| format!("CreateRootSignature: {e}"))?;

    let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        // SAFETY: borrowed COM pointer; `root` outlives `CreateComputePipelineState`.
        pRootSignature: unsafe { std::mem::transmute_copy(&root) },
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: dxil.as_ptr().cast(),
            BytecodeLength: dxil.len(),
        },
        ..Default::default()
    };
    let _guard = enter_extn_slot_space(device, NVAPI_EXTN_REGISTER, NVAPI_EXTN_SPACE)
        .map_err(|e| format!("enter_extn_slot_space: {e}"))?;
    // SAFETY: `pso_desc`, `root`, and `dxil` outlive PSO creation; `_guard` resets slot.
    let pso: ID3D12PipelineState = unsafe { device.CreateComputePipelineState(&pso_desc) }
        .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
    Ok((root, pso))
}

fn boot_self_test_rt_positions(device: &ID3D12Device) -> bool {
    let Some(nv) = rt_api() else { return false };
    if let Some(is_op) = nv.op_supported {
        let mut op86_ok = 0u8;
        // SAFETY: `device.as_raw()` is a live `ID3D12Device`; `op86_ok` is a valid out byte.
        let status = unsafe { is_op(device.as_raw(), 86, &raw mut op86_ok) };
        if status != 0 || op86_ok == 0 {
            tracing::info!(status, op86_ok, "host device: NVAPI shader extension op86 unavailable");
            return false;
        }
    }
    let mut rt_opts = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: `rt_opts` matches `D3D12_FEATURE_D3D12_OPTIONS5`.
    let has_rt11 = unsafe {
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS5,
                (&raw mut rt_opts).cast(),
                size_of_val(&rt_opts) as u32,
            )
            .is_ok()
    } && rt_opts.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_1.0;
    if !has_rt11 {
        return false;
    }
    let Ok(device5) = device.cast::<ID3D12Device5>() else {
        return false;
    };

    let tri: [[f32; 3]; 3] = [
        [2.1234567_f32, 0.11111111_f32, std::f32::consts::SQRT_2],
        [2.9876542_f32, 0.22222222_f32, 1.7320508_f32],
        [2.5555556_f32, 0.9191919_f32, 1.618034_f32],
    ];
    // Production `nvapi_op98_triangle_positions` emits corners in `CORNERS = [1, 0, 2]` order.
    let expected = [tri[1], tri[0], tri[2]];

    let ok = (|| -> Result<bool, String> {
        let dxil = victory_shader::emit::op98_probe_dxil();
        let (root, pso) = create_probe_pso(device, &dxil)?;

        let vb = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_UPLOAD,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        let inst_up = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_UPLOAD,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        let blas = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            65536,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        )?;
        let tlas = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            65536,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        )?;
        let scratch = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            131072,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?;
        let out_uav = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?;
        let out_rb = create_probe_buffer(
            device,
            D3D12_HEAP_TYPE_READBACK,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        // SAFETY: temporary upload buffers, BLAS/TLAS build, 1-thread probe dispatch, and readback.
        unsafe {
            let mut p = null_mut();
            vb.Map(0, None, Some(&mut p)).map_err(|e| format!("Map vb: {e}"))?;
            std::ptr::copy_nonoverlapping(tri.as_ptr().cast::<f32>(), p.cast::<f32>(), 9);
            vb.Unmap(0, None);

            let inst = RtInstanceDesc {
                transform: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                ],
                id_and_mask: 0xFF << 24,
                contrib_and_flags: 0,
                accel: blas.GetGPUVirtualAddress(),
            };
            let mut ip = null_mut();
            inst_up
                .Map(0, None, Some(&mut ip))
                .map_err(|e| format!("Map inst_up: {e}"))?;
            std::ptr::write(ip.cast::<RtInstanceDesc>(), inst);
            inst_up.Unmap(0, None);

            let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: vb.GetGPUVirtualAddress(),
                            StrideInBytes: 12,
                        },
                    },
                },
            };
            let build_flags =
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32;
            let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            if !prebuild_blas_ex(&device5, build_flags, std::slice::from_ref(&geom), &mut info)
                || info.ResultDataMaxSizeInBytes > 65536
                || info.ScratchDataSizeInBytes > 65536
            {
                return Ok(false);
            }

            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    ..Default::default()
                })
                .map_err(|e| format!("CreateCommandQueue: {e}"))?;
            let alloc: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)
                .map_err(|e| format!("CreateCommandAllocator: {e}"))?;
            let list: ID3D12GraphicsCommandList4 = device
                .CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    &alloc,
                    None::<&ID3D12PipelineState>,
                )
                .map_err(|e| format!("CreateCommandList: {e}"))?;
            let fence: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                .map_err(|e| format!("CreateFence: {e}"))?;
            let event = EventGuard(
                CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?,
            );

            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("CreateDescriptorHeap: {e}"))?;
            device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_UNKNOWN,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: 1,
                            StructureByteStride: 256,
                            CounterOffsetInBytes: 0,
                            Flags: D3D12_BUFFER_UAV_FLAG_NONE,
                        },
                    },
                }),
                heap.GetCPUDescriptorHandleForHeapStart(),
            );

            let blas_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: blas.GetGPUVirtualAddress(),
                Inputs: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                    Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
                    NumDescs: 1,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                        pGeometryDescs: &raw const geom,
                    },
                },
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
            };
            let tlas_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
                NumDescs: 1,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    InstanceDescs: inst_up.GetGPUVirtualAddress(),
                },
            };
            let mut tlas_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            device5.GetRaytracingAccelerationStructurePrebuildInfo(&tlas_inputs, &mut tlas_info);
            if tlas_info.ResultDataMaxSizeInBytes > 65536
                || tlas_info.ScratchDataSizeInBytes > 65536
            {
                return Ok(false);
            }

            if !build_blas_ex(&list, &blas_desc, None) {
                return Ok(false);
            }

            let uav_blas = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::transmute_copy(&blas),
                    }),
                },
            };
            list.ResourceBarrier(&[uav_blas]);

            let tdesc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: tlas.GetGPUVirtualAddress(),
                Inputs: tlas_inputs,
                SourceAccelerationStructureData: 0,
                ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress() + 65536,
            };
            list.BuildRaytracingAccelerationStructure(&tdesc, None);

            let uav_tlas = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::transmute_copy(&tlas),
                    }),
                },
            };
            list.ResourceBarrier(&[uav_tlas]);

            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootShaderResourceView(0, tlas.GetGPUVirtualAddress());
            list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
            list.SetComputeRootDescriptorTable(2, heap.GetGPUDescriptorHandleForHeapStart());
            list.Dispatch(1, 1, 1);

            let to_copy = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&out_uav),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            };
            list.ResourceBarrier(&[to_copy]);
            list.CopyBufferRegion(&out_rb, 0, &out_uav, 0, 40);
            list.Close().map_err(|e| format!("Close: {e}"))?;

            let cmd: ID3D12CommandList = list.cast().map_err(|e| format!("cast CommandList: {e}"))?;
            queue.ExecuteCommandLists(&[Some(cmd)]);
            wait_fence(&queue, &fence, event.0)?;

            let mut rp = null_mut();
            out_rb
                .Map(0, Some(&D3D12_RANGE { Begin: 0, End: 40 }), Some(&mut rp))
                .map_err(|e| format!("Map out_rb: {e}"))?;
            let words = std::slice::from_raw_parts(rp.cast::<u32>(), 10);
            let hit = (words[0] & 0x8000_0000) != 0;
            let mut got = [0u32; 9];
            got.copy_from_slice(&words[1..10]);
            out_rb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));

            if !hit {
                return Ok(false);
            }
            for v in 0..3 {
                for c in 0..3 {
                    if got[v * 3 + c] != expected[v][c].to_bits() {
                        return Ok(false);
                    }
                }
            }
            if device.GetDeviceRemovedReason().is_err() {
                return Ok(false);
            }
            Ok(true)
        }
    })()
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "host device: NVAPI op98 RT self-test failed");
        false
    });

    tracing::info!(
        self_test_0ulp = ok,
        "host device: NVAPI op98 RT triangle-vertex fetch boot probe"
    );
    ok
}

fn can_qualify_rt_positions(
    requested: bool,
    host_ray_queries: bool,
    triangle_positions_6_10: bool,
    on_wine: bool,
    is_nvidia: bool,
) -> bool {
    requested && host_ray_queries && !triangle_positions_6_10 && !on_wine && is_nvidia
}

/// Qualifies native NVAPI `op98` committed triangle-vertex fetch once the host
/// D3D12 device exists, publishing `TrianglePositions::NvapiOp98` on a 0-ULP
/// GPU probe pass before shader translation keys or BLAS builds run.
pub(crate) fn qualify_rt_positions() {
    static PROFILE: OnceLock<()> = OnceLock::new();
    if !crate::perf_flags::rt_nvapi_native() {
        return;
    }
    let Some(host) = crate::host::host() else {
        return;
    };
    PROFILE.get_or_init(|| {
        use victory_shader::emit::sites;
        let native_vendor_ok = crate::vendor::policy().nvapi_rt_op98;
        if can_qualify_rt_positions(
            true,
            sites::host_ray_queries(),
            sites::triangle_positions_6_10(),
            crate::host::on_wine(),
            native_vendor_ok,
        ) && boot_self_test_rt_positions(&host.device)
        {
            crate::vendor::enable_nvapi_op98();
        }
    });
}

/// Writes the null 256-byte structured UAV descriptor required by NVAPI's
/// `u127, space99` extension slot into `heap` at `index`.
pub(crate) fn null_extn_view(heap: &crate::descriptor::host::HostHeap, index: u32) {
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_UNKNOWN,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                NumElements: 1,
                StructureByteStride: 256,
                ..Default::default()
            },
        },
    };
    let Some(host) = crate::host::host() else {
        return;
    };
    // SAFETY: caller allocated this unused descriptor slot on `heap`.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            heap.cpu(index),
        );
    }
    heap.set_shift(index, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualification_gate_requires_native_nvidia_without_sm610_or_wine() {
        assert!(can_qualify_rt_positions(true, true, false, false, true));
        assert!(!can_qualify_rt_positions(false, true, false, false, true));
        assert!(!can_qualify_rt_positions(true, false, false, false, true));
        assert!(!can_qualify_rt_positions(true, true, true, false, true));
        assert!(!can_qualify_rt_positions(true, true, false, true, true));
        assert!(!can_qualify_rt_positions(true, true, false, false, false));
    }
}
