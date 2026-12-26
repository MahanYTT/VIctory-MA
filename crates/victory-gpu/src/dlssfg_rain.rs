//! Frame-generation rain depth & motion-vector stripper (`VICTORY_FG_RAIN_FIX`,
//! default on).
//!
//! The title draws falling raindrops directly into its depth buffer and motion
//! vector buffer as 1–2 px streaks reporting tens of pixels of downward motion.
//! DLSS-G and FSR-FG spread those velocities over the background behind the
//! streak, causing smearing and ghosting around rain.
//!
//! HLSL `cs_5_1` compute pass:
//! detects pixels whose own (non-camera) motion exceeds 2 px and aligns with
//! world-up in the previous frame (`dot(own, up) > 0.7 * |own| * |up|`), checks
//! that the moving patch is thin (<= 16 matching neighbours in a 9x9 strided-2
//! window), and replaces both depth and motion vector with the farthest
//! non-falling horizontal neighbour within 6 pixels.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{INPUT_REST, M4, View, mul, single};
use crate::host::transition;

const WORDS: u32 = 24;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Params {
    /// Row-major clip-space -> previous-frame clip-space matrix (`mul(v, to_previous)` in HLSL).
    pub to_previous: [[f32; 4]; 4],
    /// World +Z (up) vector in the previous frame's clip space.
    pub up: [f32; 4],
    /// Scale from raw MV texel to pixels.
    pub scale: [f32; 2],
    /// Active render region; `(0, 0)` degrades to a plain copy.
    pub size: [u32; 2],
}
const _: () = assert!(std::mem::size_of::<Params>() == (WORDS as usize) * 4);

impl Params {
    /// Builds camera reprojection parameters for rain detection. Returns `None`
    /// on cuts/resets or when inputs are not compatible (e.g. non-inverted depth,
    /// display-res MVs, or non-finite scale), in which case the caller falls back
    /// to passing the raw copies untouched.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        view: &View,
        previous: Option<&View>,
        render: [u32; 2],
        allocated: [u32; 2],
        motion_scale: [f32; 2],
        reset: bool,
        depth_inverted: bool,
        vectors_at_output: bool,
        vectors_jittered: bool,
    ) -> Option<Self> {
        if reset || !depth_inverted || vectors_at_output || vectors_jittered {
            return None;
        }
        let previous = previous?;
        if (0..2).any(|i| render[i] == 0 || render[i] > allocated[i] || !motion_scale[i].is_finite()) {
            return None;
        }
        let to_previous_64: M4 = view.clip_to_clip_of(previous);
        let to_previous = single(&to_previous_64);
        // World +Z (up in the title's Z-up world) transformed into previous clip space:
        // row 2 of (previous.from_world * previous.to_clip), since row vectors multiply
        // on the left (`[0, 0, 1, 0] * (from_world * to_clip)`).
        let prev_world_to_clip = mul(&previous.from_world, &previous.to_clip);
        let up = [
            prev_world_to_clip[2][0] as f32,
            prev_world_to_clip[2][1] as f32,
            prev_world_to_clip[2][2] as f32,
            prev_world_to_clip[2][3] as f32,
        ];
        if !to_previous.iter().flatten().all(|v| v.is_finite()) || !up.iter().all(|v| v.is_finite()) {
            return None;
        }
        let scale = [
            if motion_scale[0] == 0.0 { 1.0 } else { motion_scale[0] },
            if motion_scale[1] == 0.0 { 1.0 } else { motion_scale[1] },
        ];
        Some(Self { to_previous, up, scale, size: render })
    }

    pub(super) fn words(self) -> [u32; WORDS as usize] {
        // SAFETY: `Params` is 96 bytes of plain 32-bit values with no padding.
        unsafe { std::mem::transmute(self) }
    }
}

/// Opt-out switch (`VICTORY_FG_RAIN_FIX`, default ON).
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool(&ON, "VICTORY_FG_RAIN_FIX", "frame-generation rain depth/MV stripper")
}

/// Depth SRV format for a depth texture's backing DXGI format.
/// Accepts only typeless or SRV-compatible formats (D3D12 forbids creating
/// an SRV directly on non-typeless `D*` depth-stencil formats).
pub(super) fn depth_srv_format(fmt: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match fmt {
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_R32_FLOAT => Some(DXGI_FORMAT_R32_FLOAT),
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS => {
            Some(DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS)
        }
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_R24_UNORM_X8_TYPELESS => {
            Some(DXGI_FORMAT_R24_UNORM_X8_TYPELESS)
        }
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_R16_UNORM => Some(DXGI_FORMAT_R16_UNORM),
        _ => None,
    }
}

const SOURCE: &str = r#"
cbuffer Params : register(b0) {
    float4 to_prev_0;
    float4 to_prev_1;
    float4 to_prev_2;
    float4 to_prev_3;
    float4 world_up;
    float2 mv_scale;
    uint2  render_size;
};

Texture2D<float>  depth_in  : register(t0);
Texture2D<float2> motion_in : register(t1);
RWTexture2D<float>  depth_out  : register(u0);
RWTexture2D<float2> motion_out : register(u1);

float load_depth(int2 p) {
    return depth_in.Load(int3(p, 0));
}

float2 load_motion(int2 p) {
    return motion_in.Load(int3(p, 0)) * mv_scale;
}

float4 mul_row_to_prev(float4 v) {
    return v.x * to_prev_0 + v.y * to_prev_1 + v.z * to_prev_2 + v.w * to_prev_3;
}

// A raindrop moved on its own (beyond camera reprojection) and downward in the world,
// meaning it was higher (+world_up) in the previous frame.
bool falls_from_was(float2 here, float4 was, float2 to_pixels, float2 m) {
    if (!(was.w > 0.0)) return false;
    float2 at = was.xy * rcp(was.w);
    float2 own = m - (at - here) * to_pixels;
    float moved2 = dot(own, own);
    if (!(moved2 > 4.0)) return false;
    float2 up = (world_up.xy - at * world_up.w) * to_pixels;
    float up2 = dot(up, up);
    if (!(up2 > 1e-10)) return false;
    float du = dot(own, up);
    return du > 0.0 && (du * du) > (0.49 * moved2 * up2);
}

int match_quad(
    int2 p, int2 o0, int2 o1, int2 o2, int2 o3,
    int2 max_coord, float2 m_raw, float2 tol_raw, float d_lo, float d_hi
) {
    int2 q0 = clamp(p + o0, int2(0, 0), max_coord);
    int2 q1 = clamp(p + o1, int2(0, 0), max_coord);
    int2 q2 = clamp(p + o2, int2(0, 0), max_coord);
    int2 q3 = clamp(p + o3, int2(0, 0), max_coord);
    bool b0 = all(abs(motion_in.Load(int3(q0, 0)) - m_raw) < tol_raw);
    bool b1 = all(abs(motion_in.Load(int3(q1, 0)) - m_raw) < tol_raw);
    bool b2 = all(abs(motion_in.Load(int3(q2, 0)) - m_raw) < tol_raw);
    bool b3 = all(abs(motion_in.Load(int3(q3, 0)) - m_raw) < tol_raw);
    int hit = 0;
    [branch] if (b0) { float dq = depth_in.Load(int3(q0, 0)); hit += (dq > d_lo && dq < d_hi) ? 1 : 0; }
    [branch] if (b1) { float dq = depth_in.Load(int3(q1, 0)); hit += (dq > d_lo && dq < d_hi) ? 1 : 0; }
    [branch] if (b2) { float dq = depth_in.Load(int3(q2, 0)); hit += (dq > d_lo && dq < d_hi) ? 1 : 0; }
    [branch] if (b3) { float dq = depth_in.Load(int3(q3, 0)); hit += (dq > d_lo && dq < d_hi) ? 1 : 0; }
    return hit;
}

// Little around it moves alike at the same depth (unlike a person or vehicle).
// Batches 4 independent MV loads per quad so VRAM/L2 latency overlaps across
// each concentric ring (radius 2, 4, 6, 8) and checks early-exit once per ring.
bool thin_raw(int2 p, float d, float2 m_raw, float2 m_scaled, float2 inv_mv_scale) {
    float near_tol = 0.15 * max(abs(m_scaled.x), abs(m_scaled.y)) + 0.5;
    float2 tol_raw = near_tol * inv_mv_scale;
    float d_lo = d * 0.95;
    float d_hi = d * 1.05;
    int2 max_coord = int2(render_size) - 1;
    int alike = 1; // (0, 0) always matches itself when d > 0.
    int remaining = 80; // 8 + 16 + 24 + 32 unique ring taps.
    [unroll] for (int ring = 2; ring <= 8; ring += 2) {
        alike += match_quad(
            p,
            int2(-ring, -ring), int2(-ring, ring),
            int2( ring, -ring), int2( ring, ring),
            max_coord, m_raw, tol_raw, d_lo, d_hi
        );
        remaining -= 4;
        for (int k = -ring + 2; k <= ring - 2; k += 2) {
            alike += match_quad(
                p,
                int2(k, -ring), int2(k, ring),
                int2(-ring, k), int2(ring, k),
                max_coord, m_raw, tol_raw, d_lo, d_hi
            );
            remaining -= 4;
        }
        if (alike > 16) return false;
        if (alike + remaining <= 16) return true;
    }
    return true;
}

int2 behind(int2 p, float p_depth, float2 here0, float4 base_was, float ndc_step_x, float2 to_pixels) {
    int width = (int)render_size.x;
    for (int away = 1; away <= 6; ++away) {
        int2 found = p;
        float farthest = p_depth;
        [unroll] for (int side = -1; side <= 1; side += 2) {
            int2 q = p + int2(side * away, 0);
            if (q.x < 0) continue;
            if (q.x >= width) continue;
            float d = load_depth(q);
            [branch] if (d > 0.0) {
                float dx_ndc = float(side * away) * ndc_step_x;
                float4 was_q = base_was + dx_ndc * to_prev_0 + (d - p_depth) * to_prev_2;
                [branch] if (was_q.w > 0.0) {
                    float2 here_q = float2(here0.x + dx_ndc, here0.y);
                    float2 m = load_motion(q);
                    [branch] if (falls_from_was(here_q, was_q, to_pixels, m)) continue;
                }
            }
            // Reverse-Z: smaller depth is farther behind the raindrop.
            if (d <= farthest) {
                found = q;
                farthest = d;
            }
        }
        if (found.x != p.x) return found;
    }
    return p;
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    // When render_size is non-zero, host dispatch bounds are clamped to render_size <= out_size,
    // avoiding a per-pixel GetDimensions (resinfo) descriptor query on every frame.
    [branch] if (render_size.x != 0u) {
        if (tid.x >= render_size.x) return;
        if (tid.y >= render_size.y) return;
    } else {
        uint out_w, out_h;
        depth_out.GetDimensions(out_w, out_h);
        if (tid.x >= out_w) return;
        if (tid.y >= out_h) return;
    }
    int2 p = int2(tid.xy);
    float d0 = depth_in.Load(int3(p, 0));
    float2 m0_raw = motion_in.Load(int3(p, 0));
    // FXC cs_5_1 does not short-circuit && or ?:, so use nested [branch] ifs
    // to avoid running the 9x9 thin_raw() + behind() searches on non-rain pixels.
    [branch] if (render_size.x != 0u) {
        [branch] if (d0 > 0.0) {
            float2 fsize = float2(render_size);
            float2 inv_size = rcp(fsize);
            float2 to_pixels = fsize * float2(0.5, -0.5);
            float2 here0 = (float2(p) + 0.5) * (float2(2.0, -2.0) * inv_size) + float2(-1.0, 1.0);
            float4 base_was = mul_row_to_prev(float4(here0, d0, 1.0));
            float2 m0 = m0_raw * mv_scale;
            [branch] if (falls_from_was(here0, base_was, to_pixels, m0)) {
                float2 inv_mv_scale = rcp(max(abs(mv_scale), float2(1e-8, 1e-8)));
                [branch] if (thin_raw(p, d0, m0_raw, m0, inv_mv_scale)) {
                    int2 from = behind(p, d0, here0, base_was, 2.0 * inv_size.x, to_pixels);
                    if (from.x != p.x) {
                        d0 = depth_in.Load(int3(from, 0));
                        m0_raw = motion_in.Load(int3(from, 0));
                    }
                }
            }
        }
    }
    depth_out[tid.xy] = d0;
    motion_out[tid.xy] = m0_raw;
}
"#;

struct Pipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are free-threaded.
unsafe impl Send for Pipeline {}
// SAFETY: as above.
unsafe impl Sync for Pipeline {}

fn pipeline(device: &ID3D12Device) -> Option<&'static Pipeline> {
    static PIPELINE: OnceLock<Option<Pipeline>> = OnceLock::new();
    PIPELINE
        .get_or_init(|| match make_pipeline(device) {
            Ok(p) => Some(p),
            Err(why) => {
                tracing::warn!(%why, "frame generation: rain stripper pipeline failed, leaving raw inputs");
                None
            }
        })
        .as_ref()
}

fn make_pipeline(device: &ID3D12Device) -> Result<Pipeline, String> {
    let ranges = [
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 2,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        },
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: 2,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 2,
        },
    ];
    let params = [
        crate::host::root_param_constants(0, WORDS),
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
    let root = crate::host::root_signature_from_params(device, &params).map_err(|e| format!("root signature: {e}"))?;
    let code = crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1"))
        .map_err(|e| format!("HLSL compile: {e}"))?;
    // SAFETY: valid compiled DXBC and live root signature.
    let pso = unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        })
    }
    .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
    Ok(Pipeline { root, pso })
}

/// Output textures and descriptor ring owned by one `Presenting` side (DLSS-G or FSR-FG).
pub(super) struct Pass {
    depth: ID3D12Resource,
    vectors: ID3D12Resource,
    size: [u32; 2],
    mv_format: DXGI_FORMAT,
    heap_slice: [Option<ID3D12DescriptorHeap>; 1],
    cpu_start: usize,
    gpu_start: u64,
    step: usize,
    slot: usize,
}

/// Descriptor-table slots in the ring (4 views per dispatch; 8 slots cover >2x in-flight frames).
const RING_SLOTS: usize = 8;
const VIEWS_PER_SLOT: usize = 4;

// SAFETY: D3D12 objects are free-threaded; `Pass` is accessed under `Presenting`'s lock.
unsafe impl Send for Pass {}

impl Pass {
    fn new(device: &ID3D12Device, size: [u32; 2], mv_format: DXGI_FORMAT) -> Result<Self, String> {
        let make_tex = |format: DXGI_FORMAT| -> Result<ID3D12Resource, String> {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            let mut resource: Option<ID3D12Resource> = None;
            // SAFETY: plain committed 2D UAV texture creation in `INPUT_REST`.
            unsafe {
                device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, INPUT_REST, None, &mut resource)
                    .map_err(|e| format!("CreateCommittedResource ({}): {e}", format.0))?;
            }
            let tex = resource.ok_or_else(|| "CreateCommittedResource returned None".to_owned())?;
            crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, &tex);
            Ok(tex)
        };
        let depth = make_tex(DXGI_FORMAT_R32_FLOAT)?;
        let vectors = make_tex(mv_format)?;
        // SAFETY: plain shader-visible descriptor heap creation.
        let heap: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: (RING_SLOTS * VIEWS_PER_SLOT) as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
        }
        .map_err(|e| format!("CreateDescriptorHeap: {e}"))?;
        // SAFETY: plain queries on live device & heap; pre-populate the
        // invariant output UAV descriptors for every ring slot once up front.
        let (step, cpu_start, gpu_start) = unsafe {
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let cpu_start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
            let gpu_start = heap.GetGPUDescriptorHandleForHeapStart().ptr;
            let uav_desc = |format| D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
            };
            let depth_uav = uav_desc(DXGI_FORMAT_R32_FLOAT);
            let mv_uav = uav_desc(mv_format);
            for slot in 0..RING_SLOTS {
                let base = slot * VIEWS_PER_SLOT;
                device.CreateUnorderedAccessView(
                    &depth,
                    None,
                    Some(&depth_uav),
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_start + (base + 2) * step },
                );
                device.CreateUnorderedAccessView(
                    &vectors,
                    None,
                    Some(&mv_uav),
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_start + (base + 3) * step },
                );
            }
            (step, cpu_start, gpu_start)
        };
        Ok(Self { depth, vectors, size, mv_format, heap_slice: [Some(heap)], cpu_start, gpu_start, step, slot: 0 })
    }

    pub(super) fn ensure<'a>(
        slot: &'a mut Option<Self>,
        device: &ID3D12Device,
        size: [u32; 2],
        mv_format: DXGI_FORMAT,
    ) -> Result<&'a mut Self, String> {
        if slot.as_ref().is_none_or(|p| p.size != size || p.mv_format != mv_format) {
            if let Some(old) = slot.replace(Self::new(device, size, mv_format)?) {
                crate::host::retire(old);
            }
        }
        slot.as_mut().ok_or_else(|| "rain pass slot empty".to_owned())
    }

    /// Runs the rain stripper compute pass reading `depth_src` / `mv_src` (both in
    /// `INPUT_REST`) and writing cleaned copies into `self.depth` / `self.vectors`,
    /// returning them in `INPUT_REST`.
    pub(super) fn record(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        depth_src: &ID3D12Resource,
        depth_srv_fmt: DXGI_FORMAT,
        mv_src: &ID3D12Resource,
        params: Params,
    ) -> Option<(ID3D12Resource, ID3D12Resource)> {
        // On cuts/resets (`params.size == [0, 0]`) when the source depth format
        // is directly copy-compatible with `R32_FLOAT`, use hardware `CopyResource`
        // instead of launching a full-screen compute pass.
        if params.size == [0, 0] && depth_srv_fmt == DXGI_FORMAT_R32_FLOAT {
            // SAFETY: open command list, sources in `INPUT_REST` (includes `COPY_SOURCE`),
            // destinations transitioned `INPUT_REST -> COPY_DEST -> INPUT_REST`.
            unsafe {
                list.ResourceBarrier(&[
                    transition(&self.depth, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
                    transition(&self.vectors, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
                ]);
                list.CopyResource(&self.depth, depth_src);
                list.CopyResource(&self.vectors, mv_src);
                list.ResourceBarrier(&[
                    transition(&self.depth, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
                    transition(&self.vectors, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
                ]);
            }
            return Some((self.depth.clone(), self.vectors.clone()));
        }
        let pipe = pipeline(device)?;
        let base_idx = self.slot * VIEWS_PER_SLOT;
        self.slot = (self.slot + 1) % RING_SLOTS;
        let cpu = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu_start + (base_idx + i) * self.step };
        let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.gpu_start + ((base_idx * self.step) as u64) };
        let srv_desc = |format| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        let words = params.words();
        // Only dispatch the active render sub-region when non-zero; DLSS-G/FSR-FG
        // tags use `inputs.render` as their extent, avoiding wasted DRS border work.
        let dispatch_w = if params.size[0] > 0 { params.size[0].min(self.size[0]) } else { self.size[0] };
        let dispatch_h = if params.size[1] > 0 { params.size[1].min(self.size[1]) } else { self.size[1] };
        // SAFETY: live device, open command list, valid descriptors in our ring slot
        // (output UAVs pre-created in `Pass::new`), sources in `INPUT_REST` and
        // destinations transitioned `INPUT_REST -> UAV -> INPUT_REST`.
        unsafe {
            device.CreateShaderResourceView(depth_src, Some(&srv_desc(depth_srv_fmt)), cpu(0));
            device.CreateShaderResourceView(mv_src, Some(&srv_desc(self.mv_format)), cpu(1));

            list.ResourceBarrier(&[
                transition(&self.depth, INPUT_REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                transition(&self.vectors, INPUT_REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            ]);
            list.SetDescriptorHeaps(&self.heap_slice);
            list.SetComputeRootSignature(&pipe.root);
            list.SetPipelineState(&pipe.pso);
            list.SetComputeRoot32BitConstants(0, WORDS, words.as_ptr().cast(), 0);
            list.SetComputeRootDescriptorTable(1, gpu);
            list.Dispatch(dispatch_w.div_ceil(8), dispatch_h.div_ceil(8), 1);
            list.ResourceBarrier(&[
                transition(&self.depth, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, INPUT_REST),
                transition(&self.vectors, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, INPUT_REST),
            ]);
        }
        Some((self.depth.clone(), self.vectors.clone()))
    }

    pub(super) fn heap_clone(&self) -> ID3D12DescriptorHeap {
        self.heap_slice[0].clone().expect("rain pass descriptor heap")
    }
}

/// Checks whether the motion-vector texture format supports direct UAV writes (`R16G16_FLOAT` or `R32G32_FLOAT`).
pub(super) fn supported_mv_format(fmt: DXGI_FORMAT) -> bool {
    matches!(fmt, DXGI_FORMAT_R16G16_FLOAT | DXGI_FORMAT_R32G32_FLOAT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_view(pos: [f64; 3]) -> View {
        // Camera looking along -Y in a Z-up world: right=+X, up=+Z, back=+Y.
        let right = [1.0, 0.0, 0.0];
        let up = [0.0, 0.0, 1.0];
        let back = [0.0, 1.0, 0.0];
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [pos[0], pos[1], pos[2], 1.0],
        ];
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(pos, right), -dot(pos, up), -dot(pos, back), 1.0],
        ];
        let (near, far, fov, aspect) = (0.1f64, 1000.0f64, 1.0f64, 16.0 / 9.0);
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = (near / (far - near), near * far / (far - near));
        let to_clip = [[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [
            [1.0 / sx, 0.0, 0.0, 0.0],
            [0.0, 1.0 / sy, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0 / b],
            [0.0, 0.0, -1.0, a / b],
        ];
        View { to_world, from_world, to_clip, from_clip, near: near as f32, far: far as f32, fov: fov as f32, aspect: aspect as f32 }
    }

    #[test]
    fn rain_strip_hlsl_compiles_under_fxc_cs_5_1() {
        let code = crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .expect("rain stripper HLSL must compile under FXC cs_5_1");
        assert!(!code.is_empty());
    }

    #[test]
    fn rain_params_reproject_still_camera_to_identity_and_world_up_to_positive_y() {
        let v = test_view([10.0, 20.0, 5.0]);
        let params = Params::new(&v, Some(&v), [1920, 1080], [1920, 1080], [1920.0, 1080.0], false, true, false, false)
            .expect("valid rain params");
        // Still camera: clip-to-prev-clip is identity.
        for i in 0..4 {
            for j in 0..4 {
                let expected = if i == j { 1.0 } else { 0.0 };
                assert!(
                    (params.to_previous[i][j] - expected).abs() < 1e-4,
                    "to_previous[{i}][{j}] = {}, expected {expected}",
                    params.to_previous[i][j]
                );
            }
        }
        // In a Z-up world with camera up = +Z, world +Z projects onto +Y in clip space (so up.y > 0, up.x == 0).
        assert!(params.up[0].abs() < 1e-5, "up.x = {}", params.up[0]);
        assert!(params.up[1] > 1.0, "up.y = {}", params.up[1]);
        assert!(params.up[3].abs() < 1e-5, "up.w = {}", params.up[3]);

        // Reset, non-inverted depth, or display-res MVs return None so the stripper steps aside.
        assert!(Params::new(&v, Some(&v), [1920, 1080], [1920, 1080], [1.0, 1.0], true, true, false, false).is_none());
        assert!(Params::new(&v, Some(&v), [1920, 1080], [1920, 1080], [1.0, 1.0], false, false, false, false).is_none());
        assert!(Params::new(&v, Some(&v), [1920, 1080], [1920, 1080], [1.0, 1.0], false, true, true, false).is_none());
        assert!(Params::new(&v, None, [1920, 1080], [1920, 1080], [1.0, 1.0], false, true, false, false).is_none());
    }

    #[test]
    fn depth_and_mv_format_support_matches_d3d12_views() {
        assert_eq!(depth_srv_format(DXGI_FORMAT_R32_TYPELESS), Some(DXGI_FORMAT_R32_FLOAT));
        assert_eq!(depth_srv_format(DXGI_FORMAT_R32_FLOAT), Some(DXGI_FORMAT_R32_FLOAT));
        assert_eq!(depth_srv_format(DXGI_FORMAT_R32G8X24_TYPELESS), Some(DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS));
        assert_eq!(depth_srv_format(DXGI_FORMAT_R24G8_TYPELESS), Some(DXGI_FORMAT_R24_UNORM_X8_TYPELESS));
        assert_eq!(depth_srv_format(DXGI_FORMAT_R16_TYPELESS), Some(DXGI_FORMAT_R16_UNORM));
        // Non-typeless D* formats cannot back a D3D12 SRV and must be refused.
        assert_eq!(depth_srv_format(DXGI_FORMAT_D32_FLOAT), None);
        assert_eq!(depth_srv_format(DXGI_FORMAT_D32_FLOAT_S8X24_UINT), None);
        assert_eq!(depth_srv_format(DXGI_FORMAT_D24_UNORM_S8_UINT), None);
        assert_eq!(depth_srv_format(DXGI_FORMAT_D16_UNORM), None);
        assert_eq!(depth_srv_format(DXGI_FORMAT_R8G8B8A8_UNORM), None);
        assert!(supported_mv_format(DXGI_FORMAT_R16G16_FLOAT));
        assert!(supported_mv_format(DXGI_FORMAT_R32G32_FLOAT));
        assert!(!supported_mv_format(DXGI_FORMAT_R8G8_UNORM));
    }
}
