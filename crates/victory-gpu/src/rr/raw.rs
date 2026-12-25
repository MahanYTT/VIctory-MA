//! 9x9 spatial surface-aware firefly damper (`VICTORY_RR_FIREFLY_DAMPER`,
//! default on) for raw and noisy reflection inputs handed to DLSS Ray
//! Reconstruction.
//!
//! Uses a 16x16 `groupshared` tile (8x8 workgroup plus a 4-pixel halo on each
//! side) to compute the Karis inverse-luminance mean weight across neighbours
//! belonging to the same surface (`dot(n_i, n_0) >= 0.9` and
//! `|rough_i - rough_0| <= 0.1`):
//!
//! ```text
//! gain = count / (sum_i(1 / (1 + k * L_i)) * (1 + k * L_0))
//! ```
//!
//! An isolated single-pixel high-energy firefly (`L_0 >> L_i`) is strongly
//! attenuated, whereas a genuine multi-pixel specular highlight (`L_0 ~= L_i`)
//! yields `gain ~= 1.0` with no spatial blurring or highlight loss. All
//! denominators, radiance channels, normals, and scalars are guarded against
//! NaN, Inf, and divide-by-zero.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::convert;
use crate::barriers::{record_textures, srv_to_uav_around};
use crate::host::HostList;

const GROUP: u32 = 8;
const WORDS: u32 = 12;
const SRVS: u32 = 9;
const UAVS: u32 = 3;
const VIEWS: u32 = SRVS + UAVS;
const RING_SLOTS: usize = 6;
const RING_MOST: usize = 48;

const OUTPUT_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;

const DEFAULT_HDR_WEIGHT: f32 = 0.1;
const DEFAULT_HDR_MIN_LUMA: f32 = 4.0;
const DEFAULT_HDR_MAX_GAIN: f32 = 1.0;
const DEFAULT_BRIGHTEST: f32 = 48.0;
const DEFAULT_NORMAL_COS: f32 = 0.9;
const DEFAULT_ROUGH_DELTA: f32 = 0.1;
const FAR_HIT: f32 = 65504.0;

const FLAG_HAS_DEPTH: u32 = 1;
const FLAG_SPECULAR_GATE: u32 = 1 << 1;
const FLAG_NORMALS_OCT24: u32 = 1 << 10;
const FLAG_ROUGH_GLOSS: u32 = 1 << 11;
const FLAG_ROUGH_RED: u32 = 1 << 12;

/// Whether the 9x9 raw reflection firefly damper is enabled
/// (`VICTORY_RR_FIREFLY_DAMPER`, default on).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("VICTORY_RR_FIREFLY_DAMPER"))
}

/// 16-byte-aligned scalar root constants for `cbuffer Params : register(b0)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Params {
    width: u32,
    height: u32,
    weight: f32,
    scale: f32,
    min_luma: f32,
    max_gain: f32,
    brightest: f32,
    flags: u32,
    normal_cos: f32,
    rough_delta: f32,
    far_hit: f32,
    _pad: u32,
}
const _: () = assert!(std::mem::size_of::<Params>() == (WORDS as usize) * 4);
const _: () = assert!(std::mem::size_of::<Params>().is_multiple_of(16));

impl Params {
    fn hdr(render: [u32; 2], kinds: convert::Kinds, has_depth: bool) -> Params {
        let mut flags = FLAG_SPECULAR_GATE;
        if has_depth {
            flags |= FLAG_HAS_DEPTH;
        }
        if kinds.oct24 {
            flags |= FLAG_NORMALS_OCT24;
        }
        if kinds.gloss {
            flags |= FLAG_ROUGH_GLOSS;
        }
        if kinds.rough_channel == 0 {
            flags |= FLAG_ROUGH_RED;
        }
        Params {
            width: render[0],
            height: render[1],
            weight: DEFAULT_HDR_WEIGHT,
            scale: 1.0,
            min_luma: DEFAULT_HDR_MIN_LUMA,
            max_gain: DEFAULT_HDR_MAX_GAIN,
            brightest: DEFAULT_BRIGHTEST,
            flags,
            normal_cos: DEFAULT_NORMAL_COS,
            rough_delta: DEFAULT_ROUGH_DELTA,
            far_hit: FAR_HIT,
            _pad: 0,
        }
    }

    fn words(self) -> [u32; WORDS as usize] {
        // SAFETY: `Params` is 48 bytes of plain 32-bit scalars with no padding.
        unsafe { std::mem::transmute(self) }
    }
}

const SOURCE: &str = r#"
cbuffer Params : register(b0) {
    uint width;
    uint height;
    float weight;
    float scale;
    float min_luma;
    float max_gain;
    float brightest;
    uint flags;
    float normal_cos;
    float rough_delta;
    float far_hit;
    uint _pad;
};

Texture2D<float4> radiance_in : register(t0);
Texture2D<float4> normals_in : register(t1);
Texture2D<float4> rough_in : register(t2);
Texture2D<float4> specular_in : register(t3);
Texture2D<float> depth_in : register(t4);
Texture2D<uint> rays_in : register(t5);
Texture2D<float> exposure_in : register(t6);
Texture2D<uint4> glass_surface_in : register(t7);
Texture2D<float> hit_distance_in : register(t8);

RWTexture2D<float4> damped_out : register(u0);
RWTexture2D<uint> lit_rgb9e5_out : register(u1);
RWTexture2D<uint4> guide_out : register(u2);

static const int REACH = 4;
static const int SIDE = 8 + 2 * REACH;
static const uint UNTRACED = (1u << 29);
static const uint RAY_NONE = 0xffffffffu;

groupshared float gs_luma[SIDE * SIDE];
groupshared float4 gs_facing[SIDE * SIDE];

float3 sanitize_rgb(float3 c) {
    bool3 ok = isfinite(c);
    float3 safe = float3(ok.x ? c.x : 0.0, ok.y ? c.y : 0.0, ok.z ? c.z : 0.0);
    return max(safe, float3(0.0, 0.0, 0.0));
}

float safe_scalar(float v, float fallback) {
    return isfinite(v) ? v : fallback;
}

bool ray_traced(uint ray) {
    return ray != RAY_NONE && (ray & UNTRACED) == 0u;
}

float3 oct24_bits(uint p) {
    float2 e = float2((float)(p & 0xfffu), (float)((p >> 12) & 0xfffu)) / 2047.5 - 1.0;
    float3 n = float3(e, 1.0 - abs(e.x) - abs(e.y));
    float t = saturate(-n.z);
    n.x -= n.x >= 0.0 ? t : -t;
    n.y -= n.y >= 0.0 ? t : -t;
    return n;
}

float3 oct24_rgb(float3 gba) {
    uint3 b = (uint3)round(saturate(gba) * 255.0);
    uint p = b.x | (b.y << 8) | (b.z << 16);
    return oct24_bits(p);
}

uint pack_oct24(float3 n) {
    float l1 = abs(n.x) + abs(n.y) + abs(n.z);
    float3 p = l1 > 1e-12 ? (n / l1) : float3(0.0, 0.0, 1.0);
    float2 e = p.z >= 0.0
        ? p.xy
        : (1.0 - abs(p.yx)) * float2(p.x >= 0.0 ? 1.0 : -1.0, p.y >= 0.0 ? 1.0 : -1.0);
    uint2 q = (uint2)round(saturate(e * 0.5 + 0.5) * 4095.0);
    return (q.x & 0xfffu) | ((q.y & 0xfffu) << 12);
}

uint encode_rgb9e5(float3 c) {
    c = clamp(sanitize_rgb(c), float3(0.0, 0.0, 0.0), float3(65408.0, 65408.0, 65408.0));
    float peak = max(asfloat(0x37800000u), max(c.r, max(c.g, c.b)));
    uint bias = (asuint(peak) + 0x07804000u) & 0x7f800000u;
    precise float3 mantissa = c + asfloat(bias);
    uint3 m = asuint(mantissa) & 511u;
    return m.r | (m.g << 9) | (m.b << 18) | ((bias << 4) + 0x10000000u);
}

[numthreads(8, 8, 1)]
void damp_main(
    uint3 id : SV_DispatchThreadID,
    uint3 gid : SV_GroupID,
    uint3 gtid : SV_GroupThreadID,
    uint gidx : SV_GroupIndex
) {
    int2 corner = int2(gid.xy) * 8 - REACH;
    int2 limit = int2(width, height);
    bool has_depth = (flags & 1u) != 0u;
    bool has_rays = (flags & 4u) != 0u;
    bool oct_normals = (flags & 1024u) != 0u;
    bool rough_gloss = (flags & 2048u) != 0u;
    bool rough_red = (flags & 4096u) != 0u;

    for (uint idx = gidx; idx < (uint)(SIDE * SIDE); idx += 64u) {
        int2 q = corner + int2((int)(idx % (uint)SIDE), (int)(idx / (uint)SIDE));
        bool valid = (q.x >= 0 && q.y >= 0 && q.x < limit.x && q.y < limit.y);
        [branch]
        if (valid && has_rays) {
            valid = ray_traced(rays_in[q]);
        }
        [branch]
        if (valid && has_depth) {
            float z = depth_in[q];
            valid = isfinite(z) && z > 0.0;
        }
        float luma = -1.0;
        float4 surf = float4(0.0, 0.0, 0.0, 0.0);
        [branch]
        if (valid) {
            float4 nt = normals_in[q];
            float3 n = float3(0.0, 0.0, 0.0);
            [branch]
            if (oct_normals) {
                if (any(nt)) {
                    n = oct24_rgb(nt.gba);
                }
            } else {
                n = nt.xyz;
            }
            float n_len2 = all(isfinite(n)) ? dot(n, n) : 0.0;
            float min_len2 = oct_normals ? 1e-6 : 0.25;
            if (n_len2 > min_len2) {
                float4 rt = rough_in[q];
                float rough = rough_red ? rt.r : rt.a;
                rough = isfinite(rough) ? saturate(rough) : 0.0;
                if (rough_gloss) {
                    rough = 1.0 - rough;
                }
                float3 c_q = sanitize_rgb(radiance_in[q].rgb);
                luma = dot(c_q, float3(0.2126, 0.7152, 0.0722));
                surf = float4(n * rsqrt(n_len2), rough);
            }
        }
        gs_luma[idx] = luma;
        gs_facing[idx] = surf;
    }
    GroupMemoryBarrierWithGroupSync();

    if (id.x >= width || id.y >= height) {
        return;
    }

    float4 raw_texel = radiance_in[id.xy];
    float3 c = sanitize_rgb(raw_texel.rgb);
    float alpha = isfinite(raw_texel.a) ? raw_texel.a : 1.0;

    uint ray = 0u;
    bool traced = true;
    [branch]
    if (has_rays) {
        ray = rays_in[id.xy];
        traced = ray_traced(ray);
        if (ray != RAY_NONE && !traced) {
            c = float3(0.0, 0.0, 0.0);
        }
    }

    float out_scale = safe_scalar(scale, 1.0);
    if (!(out_scale > 0.0 && out_scale < 1e30)) {
        out_scale = 1.0;
    }

    float k = safe_scalar(weight, 0.0);
    [branch]
    if ((flags & 8u) != 0u) {
        float exp_val = safe_scalar(exposure_in[int2(0, 0)], 0.0);
        k *= (exp_val > 0.0 && exp_val < 1e30) ? exp_val : 0.0;
    }
    k = (isfinite(k) && k > 0.0 && k < 1e30) ? k : 0.0;

    int2 at = int2(gtid.xy) + REACH;
    int center = at.y * SIDE + at.x;
    float self_luma = gs_luma[center];
    float4 self_surf = gs_facing[center];

    bool spec_ok = true;
    [branch]
    if ((flags & 2u) != 0u) {
        float3 sp = sanitize_rgb(specular_in[id.xy].rgb);
        spec_ok = max(sp.r, max(sp.g, sp.b)) > 0.005;
    }

    float eff_min = safe_scalar(min_luma, 0.0);
    float cap_gain = safe_scalar(max_gain, 1.0);
    if (!(cap_gain > 0.0 && cap_gain < 1e6)) {
        cap_gain = 1.0;
    }
    float cos_thresh = safe_scalar(normal_cos, 0.9);
    float rough_thresh = safe_scalar(rough_delta, 0.1);

    [branch]
    if (traced
        && spec_ok
        && k > 0.0
        && self_luma >= eff_min
        && self_luma > 1e-6
        && dot(self_surf.xyz, self_surf.xyz) > 0.25)
    {
        float total = 0.0;
        float count = 0.0;
        [loop]
        for (int y = -REACH; y <= REACH; ++y) {
            int row = (at.y + y) * SIDE;
            [loop]
            for (int x = -REACH; x <= REACH; ++x) {
                int i = row + (at.x + x);
                float nb_luma = gs_luma[i];
                if (nb_luma < 0.0) {
                    continue;
                }
                float4 nb_surf = gs_facing[i];
                if (dot(nb_surf.xyz, self_surf.xyz) < cos_thresh || abs(nb_surf.w - self_surf.w) > rough_thresh) {
                    continue;
                }
                total += rcp(1.0 + k * nb_luma);
                count += 1.0;
            }
        }
        float denom = total * (1.0 + k * self_luma);
        [branch]
        if (count > 0.0 && isfinite(denom) && denom > 1e-6) {
            float gain = count / denom;
            if (isfinite(gain) && gain >= 0.0) {
                c *= min(gain, cap_gain);
            }
        }
    }

    c = sanitize_rgb(c * out_scale);

    [branch]
    if ((flags & 16u) != 0u) {
        lit_rgb9e5_out[id.xy] = encode_rgb9e5(c);
    } else {
        damped_out[id.xy] = float4(c, alpha);
    }

    [branch]
    if ((flags & 32u) != 0u) {
        float dist = 0.0;
        float far_d = safe_scalar(far_hit, 65504.0);
        if (traced) {
            float t = hit_distance_in[id.xy];
            dist = (isfinite(t) && t > 0.0 && t < far_d) ? t : far_d;
        }
        uint packed = dot(self_surf.xyz, self_surf.xyz) > 0.25
            ? (pack_oct24(self_surf.xyz) | ((uint)round(saturate(self_surf.w) * 255.0) << 24))
            : 0u;
        uint tag = ((flags >> 8) & 3u) | (traced ? 4u : 0u);
        guide_out[id.xy] = uint4(packed, 0u, asuint(dist), tag);
    }
}

[numthreads(8, 8, 1)]
void damp_layer(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    bool has_rays = (flags & 4u) != 0u;
    uint ray = 0u;
    bool traced = true;
    [branch]
    if (has_rays) {
        ray = rays_in[id.xy];
        traced = ray_traced(ray);
    }

    float4 raw_texel = radiance_in[id.xy];
    float3 c = sanitize_rgb(raw_texel.rgb);
    float cap = safe_scalar(brightest, 48.0);
    [branch]
    if (cap > 0.0) {
        float peak = max(c.r, max(c.g, c.b));
        if (peak > cap) {
            c *= (cap / max(peak, 1e-6));
        }
    }
    float out_scale = safe_scalar(scale, 1.0);
    if (!(out_scale > 0.0 && out_scale < 1e30)) {
        out_scale = 1.0;
    }
    c = sanitize_rgb(c * out_scale);

    [branch]
    if ((flags & 16u) != 0u) {
        lit_rgb9e5_out[id.xy] = traced ? encode_rgb9e5(c) : 0u;
    } else {
        float alpha = isfinite(raw_texel.a) ? raw_texel.a : 1.0;
        damped_out[id.xy] = float4(traced ? c : float3(0.0, 0.0, 0.0), alpha);
    }

    [branch]
    if ((flags & 32u) != 0u) {
        uint packed = 0u;
        float layer_depth = 0.0;
        [branch]
        if ((flags & 128u) != 0u) {
            uint2 g = glass_surface_in[id.xy].xy;
            uint oct = g.x & 0xffffffu;
            layer_depth = asfloat(g.y);
            if (oct != 0u && isfinite(layer_depth) && layer_depth > 0.0 && layer_depth <= 1.0) {
                uint rough8 = (uint)round((float)((g.x >> 24) & 31u) * (255.0 / 31.0));
                packed = oct | (rough8 << 24);
            }
        } else {
            float4 w = normals_in[id.xy];
            uint3 wb = (uint3)round(saturate(w.rgb) * 255.0);
            uint oct = wb.x | (wb.y << 8) | (wb.z << 16);
            uint rough6 = (uint)round(saturate(w.a) * 255.0) & 63u;
            layer_depth = depth_in[id.xy];
            if (oct != 0u && rough6 != 0u && isfinite(layer_depth) && layer_depth > 0.0 && layer_depth <= 1.0) {
                uint rough8 = (uint)round((float)rough6 * (255.0 / 63.0));
                packed = oct | (rough8 << 24);
            }
        }
        bool seen = packed != 0u && (!has_rays || ray != RAY_NONE);
        float far_d = safe_scalar(far_hit, 65504.0);
        float dist = far_d;
        if (seen) {
            float t = hit_distance_in[id.xy];
            dist = (isfinite(t) && t > 0.0 && t < far_d) ? t : far_d;
        }
        uint tag = ((flags >> 8) & 3u) | (seen ? 4u : 0u);
        guide_out[id.xy] = seen
            ? uint4(packed, asuint(layer_depth), asuint(dist), tag)
            : uint4(0u, 0u, 0u, 0u);
    }
}
"#;

/// Single-sample 2D SRV guard for linear HDR colour and raw reflection inputs.
pub(super) fn hdr_srv_format(desc: &D3D12_RESOURCE_DESC) -> Option<DXGI_FORMAT> {
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.DepthOrArraySize != 1
        || desc.SampleDesc.Count != 1
        || desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
    {
        return None;
    }
    match desc.Format {
        DXGI_FORMAT_R16G16B16A16_TYPELESS | DXGI_FORMAT_R16G16B16A16_FLOAT => {
            Some(DXGI_FORMAT_R16G16B16A16_FLOAT)
        }
        DXGI_FORMAT_R11G11B10_FLOAT => Some(DXGI_FORMAT_R11G11B10_FLOAT),
        DXGI_FORMAT_R32G32B32A32_TYPELESS | DXGI_FORMAT_R32G32B32A32_FLOAT => {
            Some(DXGI_FORMAT_R32G32B32A32_FLOAT)
        }
        DXGI_FORMAT_R9G9B9E5_SHAREDEXP => Some(DXGI_FORMAT_R9G9B9E5_SHAREDEXP),
        _ => None,
    }
}

fn plain_2d_srv(desc: &D3D12_RESOURCE_DESC, min_size: [u32; 2]) -> bool {
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && !desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
        && desc.Width >= u64::from(min_size[0])
        && desc.Height >= min_size[1]
}

fn root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let ranges = [
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: SRVS,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        },
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: UAVS,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: SRVS,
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
    crate::host::root_signature_from_params(device, &params)
}

struct Made {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are immutable and free-threaded.
unsafe impl Send for Made {}
// SAFETY: as above.
unsafe impl Sync for Made {}

impl Made {
    fn new(device: &ID3D12Device) -> Result<Made, String> {
        let root = root_signature(device).map_err(|e| format!("root signature: {e}"))?;
        let code = crate::host::compile(SOURCE, windows::core::s!("damp_main"), windows::core::s!("cs_5_1"))
            .map_err(|e| format!("HLSL compile: {e}"))?;
        // SAFETY: valid compiled DXBC blob; the root signature is live.
        let pso = unsafe {
            device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })
        }
        .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
        Ok(Made { root, pso })
    }
}

struct Behind<T> {
    asked: AtomicBool,
    made: OnceLock<Result<T, String>>,
}

impl<T: Send + Sync + 'static> Behind<T> {
    const fn new() -> Behind<T> {
        Behind { asked: AtomicBool::new(false), made: OnceLock::new() }
    }

    fn get(&'static self, make: impl FnOnce() -> Result<T, String> + Send + 'static) -> Option<&'static Result<T, String>> {
        if let Some(made) = self.made.get() {
            return Some(made);
        }
        if !self.asked.swap(true, Ordering::Relaxed)
            && let Err(e) = std::thread::Builder::new()
                .name("victory-rr-raw".into())
                .spawn(move || {
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(make));
                    _ = self.made.set(made.unwrap_or_else(|_| Err("panicked while compiling".to_owned())));
                })
        {
            _ = self.made.set(Err(format!("could not spawn compile thread: {e}")));
        }
        None
    }
}

fn made(device: &ID3D12Device) -> Option<&'static Made> {
    static MADE: Behind<Made> = Behind::new();
    let device = device.clone();
    let entry = MADE.get(move || {
        let res = Made::new(&device);
        match &res {
            Ok(_) => tracing::info!("Ray Reconstruction: 9x9 firefly damper pass ready"),
            Err(why) => tracing::warn!("Ray Reconstruction: 9x9 firefly damper failed: {why}"),
        }
        res
    });
    match entry {
        Some(Ok(m)) => Some(m),
        _ => None,
    }
}

struct Ring {
    heap: ID3D12DescriptorHeap,
    tokens: Vec<Arc<()>>,
    next: usize,
}

impl Ring {
    fn new(heap: ID3D12DescriptorHeap, slots: usize) -> Ring {
        Ring { heap, tokens: (0..slots).map(|_| Arc::new(())).collect(), next: 0 }
    }

    fn take(&mut self) -> Option<(usize, Arc<()>)> {
        let len = self.tokens.len();
        let slot = (0..len).map(|i| (self.next + i) % len).find(|&s| Arc::strong_count(&self.tokens[s]) == 1)?;
        std::sync::atomic::fence(Ordering::Acquire);
        self.next = (slot + 1) % len;
        Some((slot, self.tokens[slot].clone()))
    }
}

struct HeldRing(Option<Ring>);
// SAFETY: D3D12 descriptor heaps are free-threaded; accessed under `RING`.
unsafe impl Send for HeldRing {}
static RING: Mutex<HeldRing> = Mutex::new(HeldRing(None));

struct HeldTarget(Option<([u32; 2], ID3D12Resource)>);
// SAFETY: D3D12 resources are free-threaded; accessed under `TARGET`.
unsafe impl Send for HeldTarget {}
static TARGET: Mutex<HeldTarget> = Mutex::new(HeldTarget(None));

fn view_heap(device: &ID3D12Device, descriptors: u32) -> windows::core::Result<ID3D12DescriptorHeap> {
    // SAFETY: plain creation of a shader-visible descriptor heap.
    unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: descriptors,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            ..Default::default()
        })
    }
}

fn views_slot(list: &HostList, device: &ID3D12Device) -> windows::core::Result<(ID3D12DescriptorHeap, usize)> {
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = ring.0.as_mut()
        && let Some((slot, token)) = r.take()
    {
        list.hold(Box::new(token));
        return Ok((r.heap.clone(), slot));
    }
    let slots = ring.0.as_ref().map_or(RING_SLOTS, |r| r.tokens.len() * 2);
    if slots <= RING_MOST {
        let heap = view_heap(device, VIEWS * slots as u32)?;
        let mut fresh = Ring::new(heap.clone(), slots);
        let taken = fresh.take();
        let replaced = ring.0.replace(fresh);
        drop(ring);
        if let Some(old) = replaced {
            crate::host::retire(old.heap);
        }
        if let Some((slot, token)) = taken {
            list.hold(Box::new(token));
            return Ok((heap, slot));
        }
    } else {
        drop(ring);
    }
    Ok((view_heap(device, VIEWS)?, 0))
}

struct Table {
    device: ID3D12Device,
    heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
}

impl Table {
    fn new(list: &HostList, device: &ID3D12Device) -> windows::core::Result<Table> {
        let (heap, slot) = views_slot(list, device)?;
        // SAFETY: live shader-visible descriptor heap.
        let (step, cpu, gpu) = unsafe {
            (
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                heap.GetGPUDescriptorHandleForHeapStart().ptr,
            )
        };
        let offset = slot * VIEWS as usize * step;
        Ok(Table {
            device: device.clone(),
            heap,
            start: cpu + offset,
            step,
            gpu: D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu + offset as u64 },
        })
    }

    fn at(&self, view: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(view < VIEWS);
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + view as usize * self.step }
    }

    fn srv(&self, register: u32, texture: Option<&ID3D12Resource>, format: DXGI_FORMAT) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        // SAFETY: view written into a slot no in-flight list names.
        unsafe { self.device.CreateShaderResourceView(texture, Some(&desc), self.at(register)) };
    }

    fn uav(&self, register: u32, texture: Option<&ID3D12Resource>, format: DXGI_FORMAT) {
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
        };
        // SAFETY: as in `srv`.
        unsafe { self.device.CreateUnorderedAccessView(texture, None, Some(&desc), self.at(SRVS + register)) };
    }
}

fn target(device: &ID3D12Device, size: [u32; 2]) -> Option<ID3D12Resource> {
    let mut held = TARGET.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((old_size, tex)) = held.0.as_ref()
        && *old_size == size
    {
        return Some(tex.clone());
    }
    let old = held.0.take();
    let created = convert::create_texture(device, size, OUTPUT_FORMAT).ok();
    if let Some(tex) = &created {
        held.0 = Some((size, tex.clone()));
    }
    drop(held);
    if let Some((_, old_tex)) = old {
        crate::host::retire(old_tex);
    }
    created
}

/// Retires cached firefly-damper textures and descriptor heaps cleanly.
pub(super) fn release() {
    let old_target = TARGET.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    let old_ring = RING.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    if let Some((_, tex)) = old_target {
        crate::host::retire(tex);
    }
    if let Some(ring) = old_ring {
        crate::host::retire(ring.heap);
    }
}

pub(super) struct HdrInputs<'a> {
    pub color: &'a ID3D12Resource,
    pub normals: &'a convert::Input<'a>,
    pub roughness: &'a convert::Input<'a>,
    pub specular: &'a convert::Input<'a>,
    pub depth: Option<&'a (ID3D12Resource, DXGI_FORMAT)>,
    pub kinds: convert::Kinds,
}

/// Runs the 9x9 spatial surface-aware firefly damper over `inputs.color` into a
/// dedicated `RGBA16F` output texture in `LAYOUT_SHADER_RESOURCE`. Returns
/// `None` when disabled, still compiling, on a compute queue, or when inputs do
/// not pass single-sample 2D / format guards.
pub(super) fn damp_hdr(
    list: &HostList,
    render: [u32; 2],
    inputs: &HdrInputs<'_>,
) -> Option<ID3D12Resource> {
    if !enabled() || list.compute || render[0] == 0 || render[1] == 0 {
        return None;
    }
    // SAFETY: live D3D12 resources held for the command list recording.
    let (color_desc, normal_desc, rough_desc, spec_desc) = unsafe {
        (
            inputs.color.GetDesc(),
            inputs.normals.texture.GetDesc(),
            inputs.roughness.texture.GetDesc(),
            inputs.specular.texture.GetDesc(),
        )
    };
    let color_fmt = hdr_srv_format(&color_desc)
        .filter(|_| color_desc.Width >= u64::from(render[0]) && color_desc.Height >= render[1])?;
    if !plain_2d_srv(&normal_desc, render)
        || !plain_2d_srv(&rough_desc, render)
        || !plain_2d_srv(&spec_desc, render)
    {
        return None;
    }
    let normal_fmt = convert::view_format(inputs.normals);
    let rough_fmt = convert::view_format(inputs.roughness);
    let spec_fmt = convert::view_format(inputs.specular);
    if [normal_fmt, rough_fmt, spec_fmt]
        .iter()
        .any(|f| f.0 == 0 || super::typeless(f.0 as u32))
    {
        return None;
    }

    let host = crate::host::host()?;
    let made = made(&host.device)?;
    let out = target(&host.device, render)?;
    let table = Table::new(list, &host.device).ok()?;

    table.srv(0, Some(inputs.color), color_fmt);
    table.srv(1, Some(inputs.normals.texture), normal_fmt);
    table.srv(2, Some(inputs.roughness.texture), rough_fmt);
    table.srv(3, Some(inputs.specular.texture), spec_fmt);
    let (depth_res, depth_fmt) = inputs
        .depth
        .map_or((None, super::water::DEPTH), |(tex, fmt)| (Some(tex), *fmt));
    table.srv(4, depth_res, depth_fmt);
    table.srv(5, None, DXGI_FORMAT_R32_UINT);
    table.srv(6, None, DXGI_FORMAT_R32_FLOAT);
    table.srv(7, None, super::water::GLASS_SURFACE);
    table.srv(8, None, DXGI_FORMAT_R32_FLOAT);
    table.uav(0, Some(&out), OUTPUT_FORMAT);
    table.uav(1, None, DXGI_FORMAT_R32_UINT);
    table.uav(2, None, super::water::GLASS_KEPT);

    list.keep(inputs.color);
    list.keep(inputs.normals.texture);
    list.keep(inputs.roughness.texture);
    list.keep(inputs.specular.texture);
    if let Some((depth, _)) = inputs.depth {
        list.keep(depth);
    }
    list.keep(&out);
    list.keep(&table.heap);

    let words = Params::hdr(render, inputs.kinds, inputs.depth.is_some()).words();
    let [to_uav, to_srv] = srv_to_uav_around(&out);
    list.note_gpu_work();
    list.flush_pending_barriers();
    record_textures(&list.list, &[to_uav]);
    // SAFETY: open command list, live shader-visible heap, root signature and compute PSO.
    unsafe {
        list.list.SetDescriptorHeaps(&[Some(table.heap.clone())]);
        list.list.SetComputeRootSignature(&made.root);
        list.list.SetPipelineState(&made.pso);
        list.list.SetComputeRoot32BitConstants(0, WORDS, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table.gpu);
        list.list.Dispatch(render[0].div_ceil(GROUP), render[1].div_ceil(GROUP), 1);
    }
    record_textures(&list.list, &[to_srv]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn karis_patch_gain(
        self_luma: f32,
        self_normal: [f32; 3],
        self_rough: f32,
        neighbours: &[(f32, [f32; 3], f32)],
        k: f32,
        max_gain: f32,
    ) -> f32 {
        let len2 = self_normal[0] * self_normal[0] + self_normal[1] * self_normal[1] + self_normal[2] * self_normal[2];
        if !(k.is_finite() && k > 0.0 && self_luma.is_finite() && self_luma > 1e-6 && len2 > 0.25) {
            return 1.0;
        }
        let mut total = 0.0f32;
        let mut count = 0.0f32;
        for &(luma, normal, rough) in neighbours {
            if !luma.is_finite() || luma < 0.0 {
                continue;
            }
            let dot = normal[0] * self_normal[0] + normal[1] * self_normal[1] + normal[2] * self_normal[2];
            if dot < DEFAULT_NORMAL_COS || (rough - self_rough).abs() > DEFAULT_ROUGH_DELTA {
                continue;
            }
            total += 1.0 / (1.0 + k * luma);
            count += 1.0;
        }
        let denom = total * (1.0 + k * self_luma);
        if count > 0.0 && denom.is_finite() && denom > 1e-6 {
            let gain = count / denom;
            if gain.is_finite() && gain >= 0.0 {
                return gain.min(max_gain);
            }
        }
        1.0
    }

    fn encode_rgb9e5_cpu(c: [f32; 3]) -> u32 {
        let sanitize = |v: f32| if v.is_finite() { v.clamp(0.0, 65408.0) } else { 0.0 };
        let c = [sanitize(c[0]), sanitize(c[1]), sanitize(c[2])];
        let peak = f32::from_bits(0x3780_0000).max(c[0].max(c[1].max(c[2])));
        let bias = (peak.to_bits().wrapping_add(0x0780_4000)) & 0x7f80_0000;
        let bias_f = f32::from_bits(bias);
        let m = c.map(|v| (v + bias_f).to_bits() & 511);
        m[0] | (m[1] << 9) | (m[2] << 18) | ((bias << 4).wrapping_add(0x1000_0000))
    }

    fn tex_desc(format: DXGI_FORMAT, samples: u32, array_size: u16, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 1920,
            Height: 1080,
            DepthOrArraySize: array_size,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: samples, Quality: 0 },
            Flags: flags,
            ..Default::default()
        }
    }

    #[test]
    fn raw_firefly_hlsl_compiles_under_fxc_cs_5_1() {
        for entry in [windows::core::s!("damp_main"), windows::core::s!("damp_layer")] {
            let code = crate::host::compile(SOURCE, entry, windows::core::s!("cs_5_1"))
                .expect("RR raw firefly damper HLSL must compile under FXC cs_5_1");
            assert!(!code.is_empty());
        }
    }

    #[test]
    fn params_layout_is_16_byte_aligned_and_packs_flags() {
        assert_eq!(std::mem::size_of::<Params>(), 48);
        assert!(std::mem::size_of::<Params>().is_multiple_of(16));
        let map = super::super::Map::parse(super::super::BUILT_IN).unwrap();
        let params = Params::hdr([2560, 1440], convert::Kinds::of(&map), true);
        let words = params.words();
        assert_eq!(words[0], 2560);
        assert_eq!(words[1], 1440);
        assert_eq!(words[2], DEFAULT_HDR_WEIGHT.to_bits());
        assert_eq!(words[3], 1.0f32.to_bits());
        assert_eq!(
            words[7],
            FLAG_HAS_DEPTH | FLAG_SPECULAR_GATE | FLAG_NORMALS_OCT24 | FLAG_ROUGH_GLOSS | FLAG_ROUGH_RED
        );
        assert_eq!(words[11], 0);
    }

    #[test]
    fn hdr_srv_format_enforces_single_sample_2d_and_supported_formats() {
        assert_eq!(
            hdr_srv_format(&tex_desc(DXGI_FORMAT_R16G16B16A16_TYPELESS, 1, 1, D3D12_RESOURCE_FLAG_NONE)),
            Some(DXGI_FORMAT_R16G16B16A16_FLOAT)
        );
        assert_eq!(
            hdr_srv_format(&tex_desc(DXGI_FORMAT_R11G11B10_FLOAT, 1, 1, D3D12_RESOURCE_FLAG_NONE)),
            Some(DXGI_FORMAT_R11G11B10_FLOAT)
        );
        assert_eq!(
            hdr_srv_format(&tex_desc(DXGI_FORMAT_R9G9B9E5_SHAREDEXP, 1, 1, D3D12_RESOURCE_FLAG_NONE)),
            Some(DXGI_FORMAT_R9G9B9E5_SHAREDEXP)
        );
        assert_eq!(
            hdr_srv_format(&tex_desc(DXGI_FORMAT_R32G32B32A32_TYPELESS, 1, 1, D3D12_RESOURCE_FLAG_NONE)),
            Some(DXGI_FORMAT_R32G32B32A32_FLOAT)
        );
        // Reject MSAA, arrays, non-2D, DENY_SHADER_RESOURCE, and non-HDR formats.
        assert_eq!(hdr_srv_format(&tex_desc(DXGI_FORMAT_R16G16B16A16_FLOAT, 4, 1, D3D12_RESOURCE_FLAG_NONE)), None);
        assert_eq!(hdr_srv_format(&tex_desc(DXGI_FORMAT_R16G16B16A16_FLOAT, 1, 2, D3D12_RESOURCE_FLAG_NONE)), None);
        assert_eq!(
            hdr_srv_format(&tex_desc(DXGI_FORMAT_R16G16B16A16_FLOAT, 1, 1, D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)),
            None
        );
        assert_eq!(hdr_srv_format(&tex_desc(DXGI_FORMAT_R8G8B8A8_UNORM, 1, 1, D3D12_RESOURCE_FLAG_NONE)), None);
        let mut tex3d = tex_desc(DXGI_FORMAT_R16G16B16A16_FLOAT, 1, 1, D3D12_RESOURCE_FLAG_NONE);
        tex3d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        assert_eq!(hdr_srv_format(&tex3d), None);
    }

    #[test]
    fn karis_damper_crushes_isolated_firefly_and_preserves_genuine_highlight() {
        let up = [0.0, 0.0, 1.0];
        let mut firefly_patch = vec![(0.5f32, up, 0.2f32); 81];
        firefly_patch[40] = (500.0, up, 0.2);
        let firefly_gain = karis_patch_gain(500.0, up, 0.2, &firefly_patch, 0.1, 1.0);
        assert!(firefly_gain < 0.03, "isolated 500-nit firefly must be strongly damped, got {firefly_gain}");

        let highlight_patch = vec![(50.0f32, up, 0.2f32); 81];
        let highlight_gain = karis_patch_gain(50.0, up, 0.2, &highlight_patch, 0.1, 1.0);
        assert!(
            (highlight_gain - 1.0).abs() < 1e-5,
            "genuine uniform specular highlight must stay intact, got {highlight_gain}"
        );

        // Neighbours on a perpendicular normal or far roughness are ignored.
        let mut mixed = vec![(0.5f32, [1.0, 0.0, 0.0], 0.2f32); 81];
        mixed[40] = (500.0, up, 0.2);
        let alone_gain = karis_patch_gain(500.0, up, 0.2, &mixed, 0.1, 1.0);
        assert!(
            (alone_gain - 1.0).abs() < 1e-5,
            "mismatched-normal neighbours must not pull down an unmatched surface, got {alone_gain}"
        );

        // Degenerate inputs (zero normal, NaN/Inf, empty neighbours, zero k) never divide by zero.
        for gain in [
            karis_patch_gain(f32::NAN, up, 0.2, &firefly_patch, 0.1, 1.0),
            karis_patch_gain(f32::INFINITY, up, 0.2, &firefly_patch, 0.1, 1.0),
            karis_patch_gain(500.0, [0.0, 0.0, 0.0], 0.2, &firefly_patch, 0.1, 1.0),
            karis_patch_gain(500.0, up, 0.2, &[], 0.1, 1.0),
            karis_patch_gain(500.0, up, 0.2, &firefly_patch, 0.0, 1.0),
            karis_patch_gain(500.0, up, 0.2, &firefly_patch, f32::NAN, 1.0),
        ] {
            assert!(gain.is_finite() && (gain - 1.0).abs() < 1e-6, "unsafe gain {gain}");
        }
    }

    #[test]
    fn rgb9e5_encoding_handles_zero_unit_and_non_finite() {
        assert_eq!(encode_rgb9e5_cpu([0.0, 0.0, 0.0]), 0);
        assert_eq!(encode_rgb9e5_cpu([f32::NAN, f32::INFINITY, -5.0]), 0);
        // 1.0 in RGB9E5: mantissa = 256 (0x100) per channel, biased exponent = 16 (2^(16-15) * 256/512 = 1.0).
        let one = encode_rgb9e5_cpu([1.0, 1.0, 1.0]);
        let r = one & 511;
        let g = (one >> 9) & 511;
        let b = (one >> 18) & 511;
        let exp = (one >> 27) & 31;
        assert_eq!((r, g, b, exp), (256, 256, 256, 16));
    }
}
