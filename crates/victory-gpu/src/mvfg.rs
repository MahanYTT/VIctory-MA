//! Vendor-agnostic frame generation from the title's motion vectors and depth
//! (`VICTORY_MVFG=1`), plus the HUD re-composite pass (`interface`) shared with
//! DittoSR (`crate::streamline::ditto`). Needs no vendor SDK DLLs, so it runs
//! on any D3D12 GPU and generates 1, 2, or 3 frames per rendered frame (2x–4x).
//!
//! Ported from `gamingwithhomie/larp` (`crates/larp-gpu/src/mvfg.rs`, PR #98
//! and PR #170, GPL-3.0-or-later). Uses [`crate::hlsl::compile_for`] so the 8
//! passes compile via system `D3DCompile` (`cs_5_1`) on Windows and fall back
//! cleanly to DXC (`cs_6_0`) under Wine/Proton.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::transition;

const SOURCE: &str = include_str!("mvfg.hlsl");

/// Maximum generated frames per rendered title frame (1 = 2x .. 5 = 6x).
pub(crate) const MOST: u32 = 5;

/// Pyramid levels below the render size (7 textures in total).
const LEVELS: usize = 6;

/// Descriptors in one generated frame's table: t0–t5, then u0 (dilated motion),
/// u1 (keys), u2–u8 (pyramid levels), u9 (output).
const TABLE: u32 = 16;
const SRVS: u32 = 6;

/// Descriptor tables in the ring heap; large enough to cover several frames in flight.
const TABLES: u32 = 96;

/// 32-bit root constant count matching `Constants` in `mvfg.hlsl`.
const CONSTANTS: u32 = 16;

// Pass indices matching `#if PASS == N` in `mvfg.hlsl`.
const CLEAR: usize = 0;
const PREP: usize = 1;
const KEYS: usize = 2;
const SCATTER: usize = 3;
const DOWN: usize = 4;
const UP: usize = 5;
const RESOLVE: usize = 6;
const INTERFACE: usize = 7;
const TIE: usize = 8;
const PASSES: usize = 9;

// Shader flag bits.
const F_DEPTH_INVERTED: u32 = 1;
const F_HDR: u32 = 2;
const F_SHOW_B: u32 = 4;
const F_PQ: u32 = 512;

fn transfer_flags(format: DXGI_FORMAT) -> u32 {
    match read_format(format) {
        DXGI_FORMAT_R16G16B16A16_FLOAT => F_HDR,
        DXGI_FORMAT_R10G10B10A2_UNORM if crate::hdr::hdr_active() => F_PQ,
        _ => 0,
    }
}

fn pyramid_extent(size: [u32; 2], level: usize) -> [u32; 2] {
    size.map(|axis| axis.div_ceil(1 << level))
}

fn parse_switches(list: &str) -> u32 {
    let mut flags = 0;
    for name in list.split(',').map(|s| s.trim().to_ascii_lowercase()) {
        flags |= match name.as_str() {
            "nogap" => 8,
            "noedge" => 16,
            "noshade" => 32,
            "nocore" => 64,
            "noboth" => 128,
            "mvflip" => 256,
            "nofringe" => 0x8000_0000,
            _ => 0,
        };
    }
    flags
}

/// Optional comparison/tuning overrides via `VICTORY_MVFG_OFF` (comma-separated:
/// `nogap,noedge,noshade,nocore,noboth,mvflip,nofringe`).
fn switches() -> u32 {
    static FLAGS: OnceLock<u32> = OnceLock::new();
    *FLAGS.get_or_init(|| {
        let Ok(list) = std::env::var("VICTORY_MVFG_OFF") else { return 0 };
        let flags = parse_switches(&list);
        if flags != 0 {
            tracing::info!(flags = format_args!("{flags:#x}"), "MVFG frame generation: rules adjusted by VICTORY_MVFG_OFF={list}");
        }
        flags
    })
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Constants {
    rsz: [u32; 2],
    rsz_a: [u32; 2],
    osz: [u32; 2],
    vscale: [f32; 2],
    vscale_a: [f32; 2],
    t: f32,
    level: u32,
    flags: u32,
    near: f32,
    far: f32,
    pad: u32,
}
const _: () = assert!(size_of::<Constants>() == CONSTANTS as usize * 4);

/// Inputs for one MVFG frame generation pass sequence.
pub(crate) struct Frame<'a> {
    /// Depth and motion-vector textures in `NON_PIXEL_SHADER_RESOURCE` state.
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    /// Current picture (HUD-less when available, else presented) in `NON_PIXEL_SHADER_RESOURCE`.
    pub picture: &'a ID3D12Resource,
    /// Output textures (`1..=MOST`) in `UNORDERED_ACCESS` state.
    pub outputs: &'a [ID3D12Resource],
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    /// Active region of depth/motion textures and scale converting stored MVs to render pixels.
    pub render: [u32; 2],
    pub vectors_scale: [f32; 2],
    /// Near and far plane distances (either order; shader uses `min`/`max`).
    pub planes: [f32; 2],
    pub depth_inverted: bool,
    pub reset: bool,
}

struct Shared {
    root: ID3D12RootSignature,
    pipelines: Vec<ID3D12PipelineState>,
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
}

// SAFETY: D3D12 root signatures, pipelines, and descriptor heaps are free-threaded;
// ring allocation is atomic via `next`.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

fn shared(device: &ID3D12Device) -> Result<&'static Shared, String> {
    static SHARED: OnceLock<Result<Shared, String>> = OnceLock::new();
    SHARED.get_or_init(|| Shared::new(device)).as_ref().map_err(Clone::clone)
}

impl Shared {
    fn new(device: &ID3D12Device) -> Result<Shared, String> {
        let range = |kind, count, at| D3D12_DESCRIPTOR_RANGE {
            RangeType: kind,
            NumDescriptors: count,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: at,
        };
        let ranges = [
            range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, SRVS, 0),
            range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, TABLE - SRVS, SRVS),
        ];
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: CONSTANTS,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: ranges.len() as u32,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: `desc` points at live stack slices and static sampler through serialization;
        // serialized blob bytes are read before drop.
        let (root, views) = unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
                .map_err(|e| format!("root signature serialize failed ({e})"))?;
            let blob = blob.ok_or("root signature serialize returned no blob")?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root: ID3D12RootSignature =
                device.CreateRootSignature(0, bytes).map_err(|e| format!("CreateRootSignature failed ({e})"))?;
            let views: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: TABLE * TABLES,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|e| format!("CreateDescriptorHeap failed ({e})"))?;
            (root, views)
        };
        let started = std::time::Instant::now();
        let mut pipelines = Vec::with_capacity(PASSES);
        for pass in 0..PASSES {
            let source = format!("#define PASS {pass}\n{SOURCE}");
            let label = format!("mvfg-pass-{pass}");
            let code = crate::hlsl::compile_for(&label, &source, "main", "cs_5_1")
                .map_err(|e| format!("pass {pass} compile failed ({e})"))?;
            // SAFETY: `root` and `code` remain live through `CreateComputePipelineState`.
            let pso = unsafe {
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
            }
            .map_err(|e| format!("pass {pass} pipeline failed ({e})"))?;
            pipelines.push(pso);
        }
        tracing::info!(ms = started.elapsed().as_millis() as u64, "MVFG: compiled {PASSES} compute passes");
        // SAFETY: plain queries on the live descriptor heap and device.
        unsafe {
            Ok(Shared {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                root,
                pipelines,
                next: AtomicU32::new(0),
            })
        }
    }
}

struct History {
    picture: ID3D12Resource,
    depth: Option<ID3D12Resource>,
    vectors: Option<ID3D12Resource>,
    render: [u32; 2],
    vectors_scale: [f32; 2],
    valid: bool,
}

/// Per-resolution MVFG context holding the motion pyramid and previous-frame history.
pub(crate) struct Context {
    size: [u32; 2],
    format: DXGI_FORMAT,
    render: [u32; 2],
    dilated: ID3D12Resource,
    keys: ID3D12Resource,
    levels: Vec<ID3D12Resource>,
    history: Mutex<History>,
    pub(crate) memory: u64,
}

// SAFETY: D3D12 resources are free-threaded; mutable history sits behind a `Mutex`.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

const HISTORY_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

fn make_resource(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    what: &str,
) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: live device, default heap properties, and valid descriptor.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) }
        .map_err(|e| format!("{what} allocation failed ({e})"))?;
    made.ok_or_else(|| format!("{what} allocation returned null"))
}

fn texture_desc(size: [u32; 2], format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0].max(1)),
        Height: size[1].max(1),
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

/// SRV-readable format matching a colour, depth, or typeless resource format.
pub(crate) fn read_format(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match format {
        DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_TYPELESS => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32G8X24_TYPELESS => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_R24G8_TYPELESS => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_TYPELESS => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R32G32_TYPELESS => DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        other => other,
    }
}

/// UAV-writable format (strips sRGB storage for D3D12 compatibility).
pub(crate) fn write_format(format: DXGI_FORMAT) -> DXGI_FORMAT {
    match read_format(format) {
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => DXGI_FORMAT_B8G8R8A8_UNORM,
        other => other,
    }
}

fn uav_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

impl Context {
    /// Creates an MVFG context for output `size`/`format` and inputs up to `render`.
    pub(crate) fn make(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT, render: [u32; 2]) -> Result<Context, String> {
        shared(device)?;
        let render = [render[0].max(1), render[1].max(1)];
        let uav = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        let state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dilated = make_resource(device, &texture_desc(render, DXGI_FORMAT_R16G16B16A16_FLOAT, uav), state, "dilated motion")?;
        let elements = u64::from(render[0]) * u64::from(render[1]);
        let keys_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: elements * 8,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: uav,
            ..Default::default()
        };
        let keys = make_resource(device, &keys_desc, state, "scatter keys")?;
        let mut levels = Vec::with_capacity(LEVELS + 1);
        for l in 0..=LEVELS {
            let s = pyramid_extent(render, l);
            levels.push(make_resource(device, &texture_desc(s, DXGI_FORMAT_R16G16B16A16_FLOAT, uav), state, "motion pyramid level")?);
        }
        let picture = make_resource(device, &texture_desc(size, write_format(format), D3D12_RESOURCE_FLAG_NONE), HISTORY_REST, "history picture")?;
        let bpp = if read_format(format) == DXGI_FORMAT_R16G16B16A16_FLOAT { 8 } else { 4 };
        let memory = 8 * elements * 2 + elements * 8 + bpp * u64::from(size[0]) * u64::from(size[1]);
        Ok(Context {
            size,
            format,
            render,
            dilated,
            keys,
            levels,
            history: Mutex::new(History {
                picture,
                depth: None,
                vectors: None,
                render: [0, 0],
                vectors_scale: [0.0, 0.0],
                valid: false,
            }),
            memory,
        })
    }

    pub(crate) fn fits(&self, size: [u32; 2], format: DXGI_FORMAT, render: [u32; 2]) -> bool {
        self.size == size && self.format == format && render[0] <= self.render[0] && render[1] <= self.render[1]
    }

    pub(crate) fn invalidate_history(&self) {
        self.history.lock().unwrap_or_else(|e| e.into_inner()).valid = false;
    }

    /// Records the generation of `f.outputs.len()` (clamped to [`MOST`]) interpolated
    /// frames between the stored previous frame and `f.picture`.
    pub(crate) fn generate(&self, device: &ID3D12Device, list: &ID3D12GraphicsCommandList, f: &Frame<'_>) -> Result<(), String> {
        let shared = shared(device)?;
        if !self.fits(f.size, f.format, f.render) {
            return Err(format!(
                "frame ({}x{} fmt {}, render {}x{}) does not fit MVFG context ({}x{} render {}x{})",
                f.size[0], f.size[1], f.format.0, f.render[0], f.render[1],
                self.size[0], self.size[1], self.render[0], self.render[1],
            ));
        }
        let count = f.outputs.len().min(MOST as usize);
        if count == 0 {
            return Ok(());
        }
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let like = |r: &ID3D12Resource| {
            // SAFETY: live D3D12 resource.
            let mut d = unsafe { r.GetDesc() };
            d.Alignment = 0;
            d.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
            d
        };
        let fits = |ours: &Option<ID3D12Resource>, theirs: &ID3D12Resource| {
            ours.as_ref().is_some_and(|o| {
                // SAFETY: live D3D12 resources.
                let (a, b) = unsafe { (o.GetDesc(), theirs.GetDesc()) };
                (a.Width, a.Height, a.Format) == (b.Width, b.Height, b.Format)
            })
        };
        if !fits(&history.depth, f.depth) || !fits(&history.vectors, f.vectors) {
            history.depth = Some(make_resource(device, &like(f.depth), HISTORY_REST, "history depth")?);
            history.vectors = Some(make_resource(device, &like(f.vectors), HISTORY_REST, "history motion vectors")?);
            history.valid = false;
        }
        let (Some(depth_a), Some(vectors_a)) = (history.depth.clone(), history.vectors.clone()) else {
            return Err("missing history depth/motion textures".to_owned());
        };
        let show_b = !history.valid || f.reset;
        let mut flags = switches() | transfer_flags(f.format);
        if f.depth_inverted {
            flags |= F_DEPTH_INVERTED;
        }
        if show_b {
            flags |= F_SHOW_B;
        }
        let vscale = f.vectors_scale.map(|v| if v.is_finite() && v != 0.0 { v } else { 1.0 });
        let a_render = if history.valid { history.render } else { f.render };
        let a_scale = if history.valid { history.vectors_scale } else { vscale };
        let base = Constants {
            rsz: [f.render[0].max(1), f.render[1].max(1)],
            rsz_a: [a_render[0].max(1), a_render[1].max(1)],
            osz: f.size,
            vscale,
            vscale_a: a_scale,
            t: 0.5,
            level: 0,
            flags,
            near: f.planes[0],
            far: f.planes[1],
            pad: 0,
        };

        let first = shared.next.fetch_add(count as u32, Relaxed);
        let srv = |resource: &ID3D12Resource, format: DXGI_FORMAT, at: D3D12_CPU_DESCRIPTOR_HANDLE| {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: read_format(format),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
                },
            };
            // SAFETY: live resource and owned descriptor slot inside `shared.views`.
            unsafe { device.CreateShaderResourceView(resource, Some(&desc), at) };
        };
        let uav_tex = |resource: &ID3D12Resource, format: DXGI_FORMAT, at: D3D12_CPU_DESCRIPTOR_HANDLE| {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 },
                },
            };
            // SAFETY: live resource and owned descriptor slot inside `shared.views`.
            unsafe { device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, Some(&desc), at) };
        };
        let format_of = |r: &ID3D12Resource| {
            // SAFETY: live D3D12 resource.
            unsafe { r.GetDesc() }.Format
        };
        let mut tables = Vec::with_capacity(count);
        for k in 0..count {
            let slot = (first + k as u32) % TABLES * TABLE;
            let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: shared.cpu + ((slot + at) * shared.step) as usize };
            srv(&history.picture, write_format(f.format), cpu(0));
            srv(f.picture, format_of(f.picture), cpu(1));
            srv(f.depth, format_of(f.depth), cpu(2));
            srv(f.vectors, format_of(f.vectors), cpu(3));
            srv(&depth_a, format_of(&depth_a), cpu(4));
            srv(&vectors_a, format_of(&vectors_a), cpu(5));
            uav_tex(&self.dilated, DXGI_FORMAT_R16G16B16A16_FLOAT, cpu(6));
            let keys = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_UINT,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: self.render[0] * self.render[1] * 2,
                        ..Default::default()
                    },
                },
            };
            // SAFETY: live buffer and owned descriptor slot inside `shared.views`.
            unsafe { device.CreateUnorderedAccessView(&self.keys, None::<&ID3D12Resource>, Some(&keys), cpu(7)) };
            for (l, level) in self.levels.iter().enumerate() {
                uav_tex(level, DXGI_FORMAT_R16G16B16A16_FLOAT, cpu(8 + l as u32));
            }
            uav_tex(&f.outputs[k], write_format(f.format), cpu(15));
            tables.push(D3D12_GPU_DESCRIPTOR_HANDLE { ptr: shared.gpu + u64::from(slot * shared.step) });
        }

        let groups = |s: [u32; 2]| (s[0].div_ceil(8), s[1].div_ceil(8));
        let all_uav = uav_barrier();
        // SAFETY: open graphics command list, live pipelines/heap/root signature, and
        // caller-retained resources in documented D3D12 states.
        unsafe {
            let dispatch = |pass: usize, table: D3D12_GPU_DESCRIPTOR_HANDLE, c: &Constants, size: [u32; 2]| {
                list.SetPipelineState(&shared.pipelines[pass]);
                list.SetComputeRoot32BitConstants(0, CONSTANTS, (c as *const Constants).cast(), 0);
                list.SetComputeRootDescriptorTable(1, table);
                let (x, y) = groups(size);
                list.Dispatch(x, y, 1);
                list.ResourceBarrier(std::slice::from_ref(&all_uav));
            };
            list.SetDescriptorHeaps(&[Some(shared.views.clone())]);
            list.SetComputeRootSignature(&shared.root);
            if !show_b {
                dispatch(PREP, tables[0], &base, f.render);
            }
            for (k, &table) in tables.iter().enumerate() {
                let mut c = base;
                c.t = (k + 1) as f32 / (count + 1) as f32;
                if !show_b {
                    dispatch(CLEAR, table, &c, f.render);
                    dispatch(KEYS, table, &c, f.render);
                    dispatch(TIE, table, &c, f.render);
                    dispatch(SCATTER, table, &c, f.render);
                    for l in 0..LEVELS {
                        c.level = l as u32;
                        dispatch(DOWN, table, &c, pyramid_extent(f.render, l + 1));
                    }
                    for l in (0..LEVELS).rev() {
                        c.level = l as u32;
                        dispatch(UP, table, &c, pyramid_extent(f.render, l));
                    }
                    c.level = 0;
                }
                dispatch(RESOLVE, table, &c, f.size);
            }
            let copy = |from: &ID3D12Resource, to: &ID3D12Resource| {
                list.ResourceBarrier(&[
                    transition(from, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    transition(to, HISTORY_REST, D3D12_RESOURCE_STATE_COPY_DEST),
                ]);
                list.CopyResource(to, from);
                list.ResourceBarrier(&[
                    transition(from, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                    transition(to, D3D12_RESOURCE_STATE_COPY_DEST, HISTORY_REST),
                ]);
            };
            copy(f.picture, &history.picture);
            copy(f.depth, &depth_a);
            copy(f.vectors, &vectors_a);
        }
        history.render = f.render;
        history.vectors_scale = vscale;
        history.valid = true;
        Ok(())
    }
}

/// Whether [`interface`] shaders compiled cleanly on `device` (compiles once lazily).
pub(crate) fn interface_ready(device: &ID3D12Device) -> bool {
    shared(device).is_ok()
}

/// Stamps the unmoved UI back over `outputs` wherever `picture` (presented frame with HUD)
/// differs from `hudless` (pre-HUD scene). `picture` and `hudless` must be in
/// `NON_PIXEL_SHADER_RESOURCE` state; `outputs` must be in `UNORDERED_ACCESS` state.
pub(crate) fn interface(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    picture: &ID3D12Resource,
    hudless: &ID3D12Resource,
    outputs: &[ID3D12Resource],
    size: [u32; 2],
    format: DXGI_FORMAT,
) -> Result<(), String> {
    let shared = shared(device)?;
    // SAFETY: live D3D12 resources.
    let (a, b) = unsafe { (picture.GetDesc(), hudless.GetDesc()) };
    if (a.Width, a.Height) != (b.Width, b.Height) || write_format(a.Format) != write_format(b.Format) {
        return Err(format!(
            "picture ({}x{} fmt {}) and hudless ({}x{} fmt {}) differ",
            a.Width, a.Height, a.Format.0, b.Width, b.Height, b.Format.0
        ));
    }
    if outputs.is_empty() {
        return Ok(());
    }
    let flags = transfer_flags(format);
    let constants = Constants { osz: size, flags, ..Default::default() };
    let first = shared.next.fetch_add(outputs.len() as u32, Relaxed);
    let srv_desc = |fmt| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: read_format(fmt),
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
        },
    };
    let srv_a = srv_desc(a.Format);
    let srv_b = srv_desc(b.Format);
    let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: write_format(format),
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 },
        },
    };
    let mut tables = Vec::with_capacity(outputs.len());
    for (k, output) in outputs.iter().enumerate() {
        let slot = (first + k as u32) % TABLES * TABLE;
        let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: shared.cpu + ((slot + at) * shared.step) as usize };
        // SAFETY: live resources and owned descriptor slots inside `shared.views`.
        unsafe {
            device.CreateShaderResourceView(picture, Some(&srv_a), cpu(0));
            device.CreateShaderResourceView(hudless, Some(&srv_b), cpu(1));
            device.CreateUnorderedAccessView(output, None::<&ID3D12Resource>, Some(&uav), cpu(15));
        }
        tables.push(D3D12_GPU_DESCRIPTOR_HANDLE { ptr: shared.gpu + u64::from(slot * shared.step) });
    }
    let all_uav = uav_barrier();
    // SAFETY: open command list, live pipeline/heap/root signature, and live textures.
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&all_uav));
        list.SetDescriptorHeaps(&[Some(shared.views.clone())]);
        list.SetComputeRootSignature(&shared.root);
        list.SetPipelineState(&shared.pipelines[INTERFACE]);
        list.SetComputeRoot32BitConstants(0, CONSTANTS, (&constants as *const Constants).cast(), 0);
        for table in tables {
            list.SetComputeRootDescriptorTable(1, table);
            list.Dispatch(size[0].div_ceil(8), size[1].div_ceil(8), 1);
        }
        list.ResourceBarrier(std::slice::from_ref(&all_uav));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mvfg_switches_and_format_mappings() {
        assert_eq!(parse_switches(""), 0);
        assert_eq!(parse_switches("nogap, mvflip, NOFRINGE"), 8 | 256 | 0x8000_0000);
        assert_eq!(parse_switches("unknown"), 0);
        assert_eq!(read_format(DXGI_FORMAT_D32_FLOAT), DXGI_FORMAT_R32_FLOAT);
        assert_eq!(read_format(DXGI_FORMAT_R32G8X24_TYPELESS), DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS);
        assert_eq!(write_format(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB), DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!(write_format(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB), DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_eq!(write_format(DXGI_FORMAT_R16G16B16A16_FLOAT), DXGI_FORMAT_R16G16B16A16_FLOAT);
    }

    #[test]
    fn pyramid_extent_uses_the_active_rectangle_and_rounds_up() {
        assert_eq!(pyramid_extent([1921, 1079], 0), [1921, 1079]);
        assert_eq!(pyramid_extent([1921, 1079], 1), [961, 540]);
        assert_eq!(pyramid_extent([1921, 1079], LEVELS), [31, 17]);
        assert_eq!(pyramid_extent([1, 1], LEVELS), [1, 1]);
    }

    #[test]
    fn all_mvfg_passes_compile_with_fxc() {
        for pass in 0..PASSES {
            let source = format!("#define PASS {pass}\n{SOURCE}");
            let label = format!("mvfg-test-{pass}");
            let bytes = crate::hlsl::compile_for(&label, &source, "main", "cs_5_1")
                .unwrap_or_else(|e| panic!("mvfg pass {pass} failed to compile: {e}"));
            assert!(!bytes.is_empty(), "mvfg pass {pass} produced empty bytecode");
        }
    }
}
