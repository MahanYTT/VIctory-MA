//! Compute pass that converts the title's G-buffer targets into the linear guides
//! expected by DLSS Ray Reconstruction (`NVSDK_NGX_Feature_SuperSamplingDenoising`):
//! - Diffuse albedo (`RGBA16F`, linearized via sRGB SRV when the backing is typeless)
//! - Specular albedo (`RGBA16F`, integrated with `EnvBRDFApprox2` from F0 and N·V)
//! - Normals + packed roughness (`RGBA16F`, `oct24` decoded + normalized, `1 - gloss`)
//! - Optional hit distance (`R16F`, resampled from half-res reflection hit distance)
//! - Multi-layer front-to-back merging of Opaque + Water + Glass reflective surfaces

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use smallvec::SmallVec;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{Map, Normals, Roughness, Specular};
use crate::barriers::{Texture, record_textures, srv_to_uav_around};
use crate::host::HostList;

pub(super) const NOV: f32 = 0.5;
pub(super) const UNWRITTEN: f32 = 0.5;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;
const HIT_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16_FLOAT;
const REACTIVE_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8_UNORM;
const GROUP: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Kinds {
    pub oct24: bool,
    pub rough_channel: u32,
    pub rough_in_normals: bool,
    pub gloss: bool,
    pub specular: u32,
}

impl Kinds {
    pub(super) fn of(map: &Map) -> Kinds {
        Kinds {
            oct24: map.normals_kind == Normals::Oct24,
            rough_channel: if map.roughness == Roughness::Packed { 3 } else { 0 },
            rough_in_normals: map.roughness_slot() == map.normals,
            gloss: matches!(map.roughness, Roughness::Gloss(_)),
            specular: match map.specular_kind {
                Specular::Albedo => 0,
                Specular::F0 => 1,
                Specular::F0Squared => 2,
            },
        }
    }

    fn defines(&self) -> String {
        format!(
            "#define OCT24 {}\n#define ROUGH_CHANNEL {}\n#define ROUGH_IN_NORMALS {}\n#define GLOSS {}\n#define SPECULAR {}\n#define UNWRITTEN {:?}\n",
            u32::from(self.oct24),
            self.rough_channel,
            u32::from(self.rough_in_normals),
            u32::from(self.gloss),
            self.specular,
            UNWRITTEN
        )
    }
}

const SOURCE: &str = r#"
cbuffer Constants : register(b0) {
    uint width;
    uint height;
    float nov;
    uint camera;
    float3 ray_dx;
    uint hit_w;
    float3 ray_dy;
    uint hit_h;
    float3 ray_origin;
    uint flags;
};
Texture2D<float4> albedo_in : register(t0);
Texture2D<float4> normals_in : register(t1);
Texture2D<float4> rough_in : register(t2);
Texture2D<float4> specular_in : register(t3);
Texture2D<float> hit_in : register(t4);
Texture2D<float4> color_in : register(t5);
Texture2D<float> reactive_in : register(t6);
Texture2D<float> transparency_in : register(t7);
// Kept water (or the title's water inputs during keep_water).
Texture2D<float4> water_in : register(t8);
Texture2D<float> water_depth_in : register(t9);
Texture2D<float> depth_in : register(t10);
// Kept packed glass guide (or raw title R32G32_UINT glass surface during keep_glass).
Texture2D<uint4> glass_in : register(t11);
RWTexture2D<float4> albedo_out : register(u0);
RWTexture2D<float4> specular_out : register(u1);
RWTexture2D<float4> normals_out : register(u2);
RWTexture2D<float> hit_out : register(u3);
RWTexture2D<unorm float> reactive_out : register(u4);
// Used by keep_water alone.
RWTexture2D<float> water_depth_out : register(u5);
RWTexture2D<unorm float4> water_out : register(u6);
// Used by keep_glass alone.
RWTexture2D<uint4> glass_out : register(u7);

float3 oct24_bits(uint p) {
    float2 e = float2((float)(p & 0xfff), (float)((p >> 12) & 0xfff)) / 2047.5 - 1.0;
    float3 n = float3(e, 1.0 - abs(e.x) - abs(e.y));
    float t = saturate(-n.z);
    n.x -= n.x >= 0.0 ? t : -t;
    n.y -= n.y >= 0.0 ? t : -t;
    return n;
}

float3 oct24(float3 gba) {
    uint3 b = (uint3)round(saturate(gba) * 255.0);
    uint p = b.x | (b.y << 8) | (b.z << 16);
    return oct24_bits(p);
}

float3 EnvBRDFApprox2(float3 SpecularColor, float alpha, float NoV) {
    NoV = saturate(abs(NoV));
    float4 X;
    X.x = 1.f;
    X.y = NoV;
    X.z = NoV * NoV;
    X.w = NoV * X.z;
    float4 Y;
    Y.x = 1.f;
    Y.y = alpha;
    Y.z = alpha * alpha;
    Y.w = alpha * Y.z;
    float2x2 M1 = float2x2(0.99044f, -1.28514f, 1.29678f, -0.755907f);
    float3x3 M2 = float3x3(1.f, 2.92338f, 59.4188f, 20.3225f, -27.0302f, 222.592f, 121.563f, 626.13f, 316.627f);
    float2x2 M3 = float2x2(0.0365463f, 3.32707f, 9.0632f, -9.04756f);
    float3x3 M4 = float3x3(1.f, 3.59685f, -1.36772f, 9.04401f, -16.3174f, 9.22949f, 5.56589f, 19.7886f, -20.2123f);
    float bias = dot(mul(M1, X.xy), Y.xy) * rcp(dot(mul(M2, X.xyw), Y.xyw));
    float scale = dot(mul(M3, X.xy), Y.xy) * rcp(dot(mul(M4, X.xzw), Y.xyw));
    bias *= saturate(SpecularColor.g * 50);
    return mad(SpecularColor, max(0, scale), max(0, bias));
}

groupshared float2 gs_hit_depth[36];

float3 view_ray(uint2 pixel) {
    return normalize(mad((float)pixel.x, ray_dx, mad((float)pixel.y, ray_dy, ray_origin)));
}

uint2 hit_coord_nearest(uint2 pixel, uint2 hit_size) {
    if (hit_size.x == width && hit_size.y == height) {
        return pixel;
    }
    if ((hit_size.x << 1u) == width && (hit_size.y << 1u) == height) {
        return pixel >> 1u;
    }
    return min(pixel * hit_size / uint2(width, height), hit_size - 1u);
}

void write_reactive(uint3 id) {
    if ((flags & 2u) != 0u) {
        float bias = 0.0;
        if ((flags & 4u) != 0u) {
            bias = saturate(reactive_in[id.xy]);
        } else {
            float3 c = color_in[id.xy].rgb;
            float3 safe = all(isfinite(c)) ? max(c, 0.0) : float3(0.0, 0.0, 0.0);
            float luma = dot(safe, float3(0.2126, 0.7152, 0.0722));
            if (luma > 4.0) {
                // Local 3x3 spatial-contrast guard: flat sunlit surfaces stay at 0.0
                // so DLSS-RR keeps full temporal stability, while isolated specular
                // fireflies stay protected.
                float n_sum = 0.0;
                uint n_cnt = 0u;
                int2 ci = int2(id.xy);
                int2 c_max = int2(int(width) - 1, int(height) - 1);
                [unroll] for (int dy = -1; dy <= 1; ++dy) {
                    [unroll] for (int dx = -1; dx <= 1; ++dx) {
                        if (dx == 0 && dy == 0) {
                            continue;
                        }
                        int2 nq = ci + int2(dx, dy);
                        if (nq.x < 0 || nq.y < 0 || nq.x > c_max.x || nq.y > c_max.y) {
                            continue;
                        }
                        float3 nc = color_in[uint2(nq)].rgb;
                        float3 nsafe = all(isfinite(nc)) ? max(nc, 0.0) : float3(0.0, 0.0, 0.0);
                        n_sum += dot(nsafe, float3(0.2126, 0.7152, 0.0722));
                        n_cnt += 1u;
                    }
                }
                if (n_cnt > 0u) {
                    float neighbor_mean = n_sum / float(n_cnt);
                    if (luma > max(neighbor_mean * 2.5, 2.0)) {
                        float ratio = luma / max(neighbor_mean, 0.25);
                        float contrast = saturate((ratio - 2.5) / 1.5);
                        bias = saturate((luma - 4.0) / 12.0) * 0.85 * contrast;
                    }
                }
            }
        }
        if ((flags & 8u) != 0u) {
            bias = max(bias, saturate(transparency_in[id.xy]));
        }
        reactive_out[id.xy] = bias;
    }
}

void scene(uint3 id, uint3 gid, bool has_depth, float center_depth, bool use_hit_tile) {
    float4 normal_texel = normals_in[id.xy];
    float3 albedo = albedo_in[id.xy].rgb;
    float3 specular = specular_in[id.xy].rgb;
    bool unwritten = !any(normal_texel.rgb) && !any(albedo) && !any(specular);
    if ((flags & 1u) != 0u) {
        // Sky / unwritten G-buffer pixels (and depth == 0 when scene depth is bound) have infinite hit distance.
        float hit_val = 65504.0;
        bool sky = unwritten || (has_depth && center_depth == 0.0);
        if (!sky) {
            uint2 hit_size = uint2(hit_w, hit_h);
            bool upsampled = false;
            if (use_hit_tile) {
                // Fast branchless shared-memory 4-tap depth-weighted upsample from the 6x6 half-res
                // tile cached in gs_hit_depth (7.1x fewer global hit_in + depth_in reads per 8x8 tile).
                // For exact 2x half-res, bilinear weights are exact dyadic constants {0.25, 0.75}.
                uint2 lxy = id.xy & 7u;
                uint2 base_local = (lxy >> 1u) + (lxy & 1u);
                float2 wx = ((lxy.x & 1u) != 0u) ? float2(0.75, 0.25) : float2(0.25, 0.75);
                float2 wy = ((lxy.y & 1u) != 0u) ? float2(0.75, 0.25) : float2(0.25, 0.75);
                float inv_center_d_scaled = rcp(max(center_depth, 1e-5)) * 128.0;
                uint row0 = base_local.y * 6u + base_local.x;
                float2 hd00 = gs_hit_depth[row0];
                float2 hd10 = gs_hit_depth[row0 + 1u];
                float2 hd01 = gs_hit_depth[row0 + 6u];
                float2 hd11 = gs_hit_depth[row0 + 7u];
                float v00 = (isfinite(hd00.x) && hd00.x > 0.0) ? 1.0 : 0.0;
                float v10 = (isfinite(hd10.x) && hd10.x > 0.0) ? 1.0 : 0.0;
                float v01 = (isfinite(hd01.x) && hd01.x > 0.0) ? 1.0 : 0.0;
                float v11 = (isfinite(hd11.x) && hd11.x > 0.0) ? 1.0 : 0.0;
                float w00 = (v00 != 0.0) ? ((wx.x * wy.x) * rcp(1.0 + abs(hd00.y - center_depth) * inv_center_d_scaled)) : 0.0;
                float w10 = (v10 != 0.0) ? ((wx.y * wy.x) * rcp(1.0 + abs(hd10.y - center_depth) * inv_center_d_scaled)) : 0.0;
                float w01 = (v01 != 0.0) ? ((wx.x * wy.y) * rcp(1.0 + abs(hd01.y - center_depth) * inv_center_d_scaled)) : 0.0;
                float w11 = (v11 != 0.0) ? ((wx.y * wy.y) * rcp(1.0 + abs(hd11.y - center_depth) * inv_center_d_scaled)) : 0.0;
                float sum_w = (w00 + w10) + (w01 + w11);
                if (sum_w > 1e-6) {
                    float sum_h = ((v00 != 0.0 ? hd00.x * w00 : 0.0) + (v10 != 0.0 ? hd10.x * w10 : 0.0))
                        + ((v01 != 0.0 ? hd01.x * w01 : 0.0) + (v11 != 0.0 ? hd11.x * w11 : 0.0));
                    hit_val = sum_h * rcp(sum_w);
                    upsampled = true;
                } else {
                    uint2 nlocal = (lxy >> 1u) + 1u;
                    hit_val = gs_hit_depth[nlocal.y * 6u + nlocal.x].x;
                    upsampled = true;
                }
            } else if (has_depth && (hit_size.x < width || hit_size.y < height)) {
                // General 4-neighbour depth-weighted upsample for non-half-res hit buffers.
                float center_d = center_depth;
                bool half_res = (hit_size.x << 1u) == width && (hit_size.y << 1u) == height;
                float2 fsize = float2(width, height);
                float2 inv_fsize = rcp(fsize);
                float2 fhit = float2(hit_size);
                float2 inv_fhit = rcp(fhit);
                float2 fpos = half_res
                    ? (float2(id.xy) * 0.5 - 0.25)
                    : ((float2(id.xy) + 0.5) * fhit * inv_fsize - 0.5);
                int2 base = int2(floor(fpos));
                float2 frac_p = saturate(fpos - float2(base));
                int2 max_hit = int2(hit_size) - 1;
                int2 max_full = int2(width, height) - 1;
                float inv_center_d = rcp(max(center_d, 1e-5));
                float sum_h = 0.0;
                float sum_w = 0.0;
                [unroll] for (int oy = 0; oy <= 1; ++oy) {
                    [unroll] for (int ox = 0; ox <= 1; ++ox) {
                        int2 hp = clamp(base + int2(ox, oy), int2(0, 0), max_hit);
                        float h = hit_in[hp];
                        if (isfinite(h) && h > 0.0) {
                            int2 fp = half_res
                                ? min((hp << 1) + 1, max_full)
                                : clamp(int2((float2(hp) + 0.5) * fsize * inv_fhit), int2(0, 0), max_full);
                            float nd = depth_in[fp];
                            float rel = abs(nd - center_d) * inv_center_d;
                            float bw = (ox == 0 ? (1.0 - frac_p.x) : frac_p.x) * (oy == 0 ? (1.0 - frac_p.y) : frac_p.y);
                            float dw = rcp(1.0 + rel * 128.0);
                            float w = bw * dw;
                            sum_h += h * w;
                            sum_w += w;
                        }
                    }
                }
                if (sum_w > 1e-6) {
                    hit_val = sum_h * rcp(sum_w);
                    upsampled = true;
                }
            }
            if (!upsampled) {
                hit_val = hit_in[hit_coord_nearest(id.xy, hit_size)];
            }
        }
        hit_out[id.xy] = hit_val;
    }
    if (unwritten) {
        albedo_out[id.xy] = float4(UNWRITTEN, UNWRITTEN, UNWRITTEN, 1.0);
        specular_out[id.xy] = float4(0.0, 0.0, 0.0, 1.0);
        normals_out[id.xy] = float4(0.0, 0.0, 0.0, 0.0);
        return;
    }
#if OCT24
    float3 n = oct24(normal_texel.gba);
#else
    float3 n = normal_texel.rgb;
#endif
    float length_squared = dot(n, n);
    n = length_squared > 1e-12 ? n * rsqrt(length_squared) : float3(0.0, 0.0, 1.0);
#if ROUGH_IN_NORMALS
    float roughness = saturate(normal_texel[ROUGH_CHANNEL]);
#else
    float roughness = saturate(rough_in[id.xy][ROUGH_CHANNEL]);
#endif
#if GLOSS
    roughness = 1.0 - roughness;
#endif
#if SPECULAR == 2
    float3 x2 = specular * specular;
    // Match the title's material mask F0 decode: x^2 * (2 - x^2).
    specular = x2 * (2.0 - x2);
#endif
    float n_dot_v = nov;
    if (camera != 0) {
        n_dot_v = dot(n, -view_ray(id.xy));
    }
#if SPECULAR != 0
    specular = EnvBRDFApprox2(specular, roughness * roughness, n_dot_v);
#endif
    albedo_out[id.xy] = float4(albedo, 1.0);
    specular_out[id.xy] = float4(specular, 1.0);
    normals_out[id.xy] = float4(n, roughness);
}

void write_water(uint2 pixel, float3 water_rgb, uint gloss) {
    float3 raw_n = oct24(water_rgb);
    float n_len2 = dot(raw_n, raw_n);
    float3 n = n_len2 > 1e-12 ? raw_n * rsqrt(n_len2) : float3(0.0, 0.0, 1.0);
    float roughness = (float)gloss / 63.0;
    float n_dot_v = camera != 0 ? saturate(dot(n, -view_ray(pixel))) : nov;
    albedo_out[pixel] = float4(0.0, 0.0, 0.0, 1.0);
    specular_out[pixel] = float4(EnvBRDFApprox2(float3(0.02, 0.02, 0.02), roughness * roughness, n_dot_v), 1.0);
    normals_out[pixel] = float4(n, roughness);
    if ((flags & 1u) != 0u) {
        hit_out[pixel] = 0.0;
    }
}

void write_glass(uint2 pixel, uint4 word, uint oct, bool water_behind) {
    if (water_behind) {
        albedo_out[pixel] = float4(0.0, 0.0, 0.0, 1.0);
    } else {
        // Transparent glass preserves underlying diffuse albedo; skip normals/specular
        // reads whenever albedo itself is non-zero (cannot be an unwritten G-buffer pixel).
        float3 albedo = albedo_in[pixel].rgb;
        if (!any(albedo) && !any(normals_in[pixel].rgb) && !any(specular_in[pixel].rgb)) {
            albedo_out[pixel] = float4(UNWRITTEN, UNWRITTEN, UNWRITTEN, 1.0);
        } else {
            albedo_out[pixel] = float4(albedo, 1.0);
        }
    }
    float3 raw_n = oct24_bits(oct);
    float n_len2 = dot(raw_n, raw_n);
    float3 n = n_len2 > 1e-12 ? raw_n * rsqrt(n_len2) : float3(0.0, 0.0, 1.0);
    float roughness = saturate((float)(word.x >> 24) / 255.0);
    float n_dot_v = camera != 0 ? saturate(dot(n, -view_ray(pixel))) : nov;
    float3 f = EnvBRDFApprox2(float3(0.04, 0.04, 0.04), roughness * roughness, n_dot_v);
    // Transparent glass preserves underlying diffuse albedo while updating specular,
    // normal, roughness, and hit-distance guides for the front-most reflective surface.
    specular_out[pixel] = float4(f, 1.0);
    normals_out[pixel] = float4(n, roughness);
    if ((flags & 1u) != 0u) {
        float h = asfloat(word.z);
        hit_out[pixel] = ((word.w & 4u) != 0u && isfinite(h) && h >= 0.0) ? min(h, 65504.0) : 0.0;
    }
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID, uint3 gid : SV_GroupID, uint gi : SV_GroupIndex) {
    bool in_bounds = id.x < width && id.y < height;
    bool has_depth = (flags & 32u) != 0u;
    bool need_depth = has_depth && (flags & (1u | 16u | 256u)) != 0u;
    // Prefetch per-pixel scene depth in parallel with the shared 6x6 half-res tile fetch
    // so both texture loads overlap behind the single group barrier.
    float center_depth = (in_bounds && need_depth) ? depth_in[id.xy] : 0.0;
    bool use_hit_tile = (flags & (1u | 32u | 2048u)) == (1u | 32u | 2048u);
    [branch]
    if (use_hit_tile) {
        if (gi < 36u) {
            uint ly = gi / 6u;
            uint lx = gi - ly * 6u;
            int2 max_hit = int2(hit_w, hit_h) - 1;
            int2 max_full = int2(width, height) - 1;
            int2 hp = clamp(int2(gid.xy << 2u) - int2(1, 1) + int2((int)lx, (int)ly), int2(0, 0), max_hit);
            float h = hit_in[hp];
            float nd = depth_in[min((hp << 1) + 1, max_full)];
            gs_hit_depth[gi] = float2(h, nd);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (!in_bounds) {
        return;
    }
    write_reactive(id);
    // Probe front-most water / glass layers before running opaque scene() so pixels
    // covered by water or glass skip redundant opaque G-buffer reads, 4-tap hit
    // upsampling, BRDF evaluation, and double UAV writes.
    bool water_wins = false;
    float3 water_rgb = float3(0.0, 0.0, 0.0);
    uint water_gloss = 0u;
    bool glass_wins = false;
    uint4 glass_word = uint4(0u, 0u, 0u, 0u);
    uint glass_oct = 0u;
    [branch]
    if ((flags & (16u | 256u)) != 0u && has_depth && isfinite(center_depth) && center_depth >= 0.0) {
        float front = center_depth * 0.999;
        [branch]
        if ((flags & 16u) != 0u) {
            // Check scalar water depth first; only read 4-channel water_in when water is in front.
            float w_depth = water_depth_in[id.xy];
            [branch]
            if (isfinite(w_depth) && w_depth > 0.0 && w_depth <= 1.0 && w_depth >= front) {
                float4 w_texel = water_in[id.xy];
                uint bits = (uint)round(saturate(w_texel.a) * 255.0);
                uint gloss = bits & 63u;
                if ((bits >> 6) == ((flags >> 6) & 3u) && any(w_texel.rgb) && gloss != 0u) {
                    water_wins = true;
                    water_rgb = w_texel.rgb;
                    water_gloss = gloss;
                    front = w_depth * 0.999;
                }
            }
        }
        [branch]
        if ((flags & 256u) != 0u) {
            uint4 g_word = glass_in[id.xy];
            uint oct = g_word.x & 0xffffffu;
            float g_depth = asfloat(g_word.y);
            if (oct != 0u
                && (g_word.w & 3u) == ((flags >> 9) & 3u)
                && isfinite(g_depth)
                && g_depth > 0.0
                && g_depth <= 1.0
                && g_depth >= front) {
                glass_wins = true;
                glass_word = g_word;
                glass_oct = oct;
            }
        }
    }
    [branch]
    if (glass_wins) {
        write_glass(id.xy, glass_word, glass_oct, water_wins);
        return;
    }
    [branch]
    if (water_wins) {
        write_water(id.xy, water_rgb, water_gloss);
        return;
    }
    scene(id, gid, has_depth, center_depth, use_hit_tile);
}

[numthreads(8, 8, 1)]
void keep_water(uint3 id : SV_DispatchThreadID) {
    if (id.x < width && id.y < height) {
        float4 texel = water_in[id.xy];
        uint gloss = (uint)round(saturate(texel.a) * 255.0) & 63u;
        water_out[id.xy] = float4(texel.rgb, (float)((flags & 192u) | gloss) / 255.0);
        water_depth_out[id.xy] = water_depth_in[id.xy];
    }
}

[numthreads(8, 8, 1)]
void keep_glass(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    uint2 layer = glass_in[id.xy].xy;
    uint oct = layer.x & 0xffffffu;
    float depth = asfloat(layer.y);
    bool valid = oct != 0u && isfinite(depth) && depth > 0.0 && depth <= 1.0;
    [branch]
    if (!valid) {
        glass_out[id.xy] = uint4(0u, 0u, 0u, 0u);
        return;
    }
    uint rough5 = (layer.x >> 24) & 31u;
    uint rough8 = (uint)round((float)rough5 * (255.0 / 31.0));
    uint packed = oct | (rough8 << 24);
    float hit_val = 0.0;
    uint has_hit = 0u;
    [branch]
    if ((flags & 1u) != 0u) {
        uint2 hit_size = uint2(hit_w, hit_h);
        [branch]
        if (hit_size.x > 0u && hit_size.y > 0u) {
            uint2 hp = hit_coord_nearest(id.xy, hit_size);
            float h = hit_in[hp];
            hit_val = (isfinite(h) && h > 0.0 && h < 65504.0) ? h : 65504.0;
            has_hit = 4u;
        }
    }
    uint tag = ((flags >> 9) & 3u) | has_hit;
    glass_out[id.xy] = uint4(packed, layer.y, asuint(hit_val), tag);
}
"#;

const CONSTANTS: u32 = 16;
const SRVS: u32 = 12;
const UAVS: u32 = 8;

fn ranges() -> [D3D12_DESCRIPTOR_RANGE; 2] {
    let range = |kind, count, at| D3D12_DESCRIPTOR_RANGE {
        RangeType: kind,
        NumDescriptors: count,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: at,
    };
    [
        range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, SRVS, 0),
        range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, UAVS, SRVS),
    ]
}

fn params(ranges: &[D3D12_DESCRIPTOR_RANGE; 2]) -> [D3D12_ROOT_PARAMETER; 2] {
    [
        crate::host::root_param_constants(0, CONSTANTS),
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
    ]
}

fn root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let ranges = ranges();
    crate::host::root_signature_from_params(device, &params(&ranges))
}

pub(super) struct Made {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    keep: Result<ID3D12PipelineState, String>,
    keep_glass: Result<ID3D12PipelineState, String>,
}

// SAFETY: D3D12 root signatures and pipeline states are immutable and free-threaded.
unsafe impl Send for Made {}
// SAFETY: as above.
unsafe impl Sync for Made {}

impl Made {
    fn new(device: &ID3D12Device, kinds: Kinds) -> Result<Made, String> {
        let source = format!("{}{SOURCE}", kinds.defines());
        let root = root_signature(device).map_err(|e| format!("root signature: {e}"))?;
        let pipeline = |entry| -> Result<ID3D12PipelineState, String> {
            let code = crate::host::compile(&source, entry, windows::core::s!("cs_5_1"))
                .map_err(|e| format!("HLSL compile: {e}"))?;
            // SAFETY: valid compiled DXBC blob; the root signature is live.
            unsafe {
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
            }
            .map_err(|e| format!("CreateComputePipelineState: {e}"))
        };
        let pso = pipeline(windows::core::s!("main"))?;
        let keep = pipeline(windows::core::s!("keep_water"));
        let keep_glass = pipeline(windows::core::s!("keep_glass"));
        Ok(Made { root, pso, keep, keep_glass })
    }
}

/// Compiles once on a dedicated background thread so the title's watchdog
/// never sees a long driver pipeline compile on a recording thread.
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
                .name("victory-rr-convert".into())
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

fn made(device: &ID3D12Device, kinds: Kinds) -> Result<&'static Made, String> {
    static MADE: Behind<(Kinds, Made)> = Behind::new();
    let device = device.clone();
    let entry = MADE.get(move || {
        let res = Made::new(&device, kinds).map(|m| (kinds, m));
        match &res {
            Ok(_) => tracing::info!(?kinds, "Ray Reconstruction: G-buffer conversion pass ready"),
            Err(why) => tracing::warn!("Ray Reconstruction: conversion pass failed: {why}"),
        }
        res
    });
    match entry {
        None => Err("G-buffer conversion pass still compiling".to_owned()),
        Some(Ok((k, m))) if *k == kinds => Ok(m),
        Some(Ok((k, _))) => Err(format!("compiled for {k:?}, asked for {kinds:?}")),
        Some(Err(why)) => Err(why.clone()),
    }
}

pub(super) fn is_ready(device: &ID3D12Device, kinds: Kinds) -> bool {
    made(device, kinds).is_ok()
}

pub(super) fn made_for_map(device: &ID3D12Device) -> Result<&'static Made, String> {
    match super::map() {
        Some(Ok(map)) if map.converts() => made(device, Kinds::of(map)),
        _ => Err("the G-buffer is not converted".to_owned()),
    }
}

pub(super) struct Input<'a> {
    pub texture: &'a ID3D12Resource,
    pub view_format: u32,
}

pub(super) const TURNS: u32 = 4;

pub(super) struct Water {
    pub surface: ID3D12Resource,
    pub depth: ID3D12Resource,
    pub turn: u32,
}

pub(super) struct Glass {
    pub guide: ID3D12Resource,
    pub turn: u32,
}

pub(super) fn view_format(input: &Input<'_>) -> DXGI_FORMAT {
    // SAFETY: live D3D12 resource.
    let own = unsafe { input.texture.GetDesc() }.Format;
    if super::typeless(own.0 as u32) { DXGI_FORMAT(input.view_format as i32) } else { own }
}

/// A ring slot holds the entire descriptor table (`SRVS + UAVS`).
const VIEWS: u32 = SRVS + UAVS;
/// The slots of views the ring starts with: a slot is taken each
/// conversion and free again once the list that named it has run, so a
/// slot per frame the card may still be on, with room to spare.
const RING_SLOTS: usize = 6;
/// The most slots a ring grows to; past it a conversion's views take a
/// heap of their own, as each frame's did before the ring.
const RING_MOST: usize = 48;

/// A shader-visible heap of views kept for the run, in slots of [`VIEWS`]:
/// a slot's token is held by the list that names its views
/// ([`HostList::hold`]) until the list has run and is reset, so a slot whose
/// token the ring alone holds is read by nothing on the card and may be
/// written again.
struct Ring<H> {
    heap: H,
    tokens: Vec<Arc<()>>,
    next: usize,
}

impl<H> Ring<H> {
    fn new(heap: H, slots: usize) -> Ring<H> {
        Ring { heap, tokens: (0..slots).map(|_| Arc::new(())).collect(), next: 0 }
    }

    /// The next slot no list holds, in turn from the one after the last
    /// taken, with its token.
    fn take(&mut self) -> Option<(usize, Arc<()>)> {
        let len = self.tokens.len();
        let slot = (0..len).map(|i| (self.next + i) % len).find(|&s| Arc::strong_count(&self.tokens[s]) == 1)?;
        // The list's release of the token (after its run) before our
        // writes to the slot's views.
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        self.next = (slot + 1) % len;
        Some((slot, self.tokens[slot].clone()))
    }
}

/// The descriptors of a ring of `slots` slots.
fn ring_descriptors(slots: usize) -> u32 {
    VIEWS * slots as u32
}

/// Where slot `slot`'s views start in the heap, for descriptors `step`
/// bytes apart.
fn slot_offset(slot: usize, step: usize) -> usize {
    slot * VIEWS as usize * step
}

/// A slot of `ring`: its heap, its index and its token. With every slot
/// held the ring grows to twice its slots in a new heap made by `make`
/// (the lists holding the old heap's slots keep that heap alive); `None`
/// past [`RING_MOST`].
fn ring_slot<H: Clone, E>(
    ring: &mut Option<Ring<H>>,
    make: impl FnOnce(usize) -> Result<H, E>,
) -> Result<Option<(H, usize, Arc<()>)>, E> {
    if let Some(r) = ring.as_mut()
        && let Some((slot, token)) = r.take()
    {
        return Ok(Some((r.heap.clone(), slot, token)));
    }
    let slots = ring.as_ref().map_or(RING_SLOTS, |r| r.tokens.len() * 2);
    if slots > RING_MOST {
        return Ok(None);
    }
    let r = ring.insert(Ring::new(make(slots)?, slots));
    Ok(r.take().map(|(slot, token)| (r.heap.clone(), slot, token)))
}

#[derive(Clone)]
struct RingHeap {
    heap: ID3D12DescriptorHeap,
    cpu_start: usize,
    gpu_start: u64,
    step: usize,
}

struct HeldRing(Option<Ring<RingHeap>>);
// SAFETY: a D3D12 descriptor heap is free-threaded; reached under `RING`'s lock.
unsafe impl Send for HeldRing {}
static RING: Mutex<HeldRing> = Mutex::new(HeldRing(None));

fn view_heap(device: &ID3D12Device, descriptors: u32) -> windows::core::Result<RingHeap> {
    // SAFETY: plain creation of a shader-visible heap and cached start/step queries.
    unsafe {
        let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: descriptors,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            ..Default::default()
        })?;
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let cpu_start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let gpu_start = heap.GetGPUDescriptorHandleForHeapStart().ptr;
        Ok(RingHeap { heap, cpu_start, gpu_start, step })
    }
}

/// The heap and slot this conversion writes its views to: a slot of the
/// ring, held by `list` until it has run.
fn views_slot(list: &HostList, device: &ID3D12Device) -> windows::core::Result<(RingHeap, usize)> {
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    let mut grown = None;
    let taken = ring_slot(&mut ring.0, |slots| {
        grown = Some(slots);
        view_heap(device, ring_descriptors(slots))
    })?;
    if let Some(slots) = grown {
        tracing::info!(slots, "Ray Reconstruction: a ring of {} guide views made", ring_descriptors(slots));
    }
    if let Some((heap, slot, token)) = taken {
        list.hold(Box::new(token));
        return Ok((heap, slot));
    }
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!("Ray Reconstruction: all {RING_MOST} guide view slots are held by lists; a heap of their own (said once)");
    }
    Ok((view_heap(device, VIEWS)?, 0))
}

/// The conversion's outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guide {
    Albedo,
    Specular,
    Normals,
    Hit,
    Reactive,
}

impl Guide {
    fn format(self) -> DXGI_FORMAT {
        match self {
            Guide::Albedo | Guide::Specular | Guide::Normals => FORMAT,
            Guide::Hit => HIT_FORMAT,
            Guide::Reactive => REACTIVE_FORMAT,
        }
    }
}

/// The targets made for one render size: the three guides always, the hit
/// distance and the reactive mask from the first frame that has their
/// input, then kept while the size holds (an input that comes and goes
/// makes nothing again).
struct Targets<T> {
    size: [u32; 2],
    guides: [T; 3],
    hit: Option<T>,
    reactive: Option<T>,
}

/// A conversion's outputs: the hit distance and the reactive mask only
/// where their input is.
pub(super) struct Outputs<T = ID3D12Resource> {
    pub albedo: T,
    pub specular: T,
    pub normals: T,
    pub hit: Option<T>,
    pub reactive: Option<T>,
}

/// This frame's targets from `held`, made with `make` where the size
/// changed or an output `want`ed (hit distance, reactive mask) has none.
fn fill<T: Clone, E>(
    held: &mut Option<Targets<T>>,
    size: [u32; 2],
    want: [bool; 2],
    mut make: impl FnMut(Guide) -> Result<T, E>,
) -> Result<Outputs<T>, E> {
    // The old size's go first: the card need not hold both sizes at once.
    let t = match held.take().filter(|t| t.size == size) {
        Some(t) => held.insert(t),
        None => {
            let guides = [make(Guide::Albedo)?, make(Guide::Specular)?, make(Guide::Normals)?];
            held.insert(Targets { size, guides, hit: None, reactive: None })
        }
    };
    if want[0] && t.hit.is_none() {
        t.hit = Some(make(Guide::Hit)?);
    }
    if want[1] && t.reactive.is_none() {
        t.reactive = Some(make(Guide::Reactive)?);
    }
    let [albedo, specular, normals] = t.guides.clone();
    Ok(Outputs {
        albedo,
        specular,
        normals,
        hit: t.hit.clone().filter(|_| want[0]),
        reactive: t.reactive.clone().filter(|_| want[1]),
    })
}

struct HeldTargets(Option<Targets<ID3D12Resource>>);
// SAFETY: D3D12 resources are free-threaded; reached under `TARGETS`' lock.
unsafe impl Send for HeldTargets {}
static TARGETS: Mutex<HeldTargets> = Mutex::new(HeldTargets(None));

fn retire_targets(old: Targets<ID3D12Resource>) {
    for texture in old.guides {
        crate::host::retire(texture);
    }
    if let Some(texture) = old.hit {
        crate::host::retire(texture);
    }
    if let Some(texture) = old.reactive {
        crate::host::retire(texture);
    }
}

pub(super) fn release_targets() {
    let targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    // Lists that still name the ring's heap keep it.
    let ring = RING.lock().unwrap_or_else(|e| e.into_inner()).0.take();
    if let Some(old) = targets {
        retire_targets(old);
    }
    if let Some(old) = ring {
        crate::host::retire(old.heap.heap);
    }
}

const DEFAULT_HEAP: D3D12_HEAP_PROPERTIES = D3D12_HEAP_PROPERTIES {
    Type: D3D12_HEAP_TYPE_DEFAULT,
    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
    MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
    CreationNodeMask: 0,
    VisibleNodeMask: 0,
};

/// A texture for RR guides, counted in the memory account until destroyed.
pub(super) fn create_texture(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT) -> windows::core::Result<ID3D12Resource> {
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: committed texture created in `D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE` (`LAYOUT_SHADER_RESOURCE`).
    unsafe {
        device.CreateCommittedResource(
            &DEFAULT_HEAP,
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
            None,
            &mut texture,
        )?;
    }
    let texture = texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    crate::hostmem::committed(crate::hostmem::Pool::RayReconstruction, &DEFAULT_HEAP, &texture);
    Ok(texture)
}

fn targets(device: &ID3D12Device, size: [u32; 2], want: [bool; 2]) -> Result<Outputs, String> {
    let mut held = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    let replaced = held.0.take_if(|t| t.size != size);
    let result = fill(&mut held.0, size, want, |guide| {
        let made = create_texture(device, size, guide.format());
        if made.is_ok() {
            tracing::info!(?size, ?guide, "Ray Reconstruction: guide texture made");
        }
        made
    })
    .map_err(|e| format!("failed creating {}x{} RR guide textures: {e}", size[0], size[1]));
    drop(held);
    if let Some(old) = replaced {
        retire_targets(old);
    }
    result
}

pub(super) struct Table {
    device: ID3D12Device,
    heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
}

impl Table {
    pub(super) fn new(list: &HostList, device: &ID3D12Device) -> windows::core::Result<Table> {
        let (ring, slot) = views_slot(list, device)?;
        let offset = slot_offset(slot, ring.step);
        Ok(Table {
            device: device.clone(),
            heap: ring.heap,
            start: ring.cpu_start + offset,
            step: ring.step,
            gpu: D3D12_GPU_DESCRIPTOR_HANDLE { ptr: ring.gpu_start + offset as u64 },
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
        // SAFETY: view into a slot no in-flight list names ([`Ring`]).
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

fn make_views(
    table: &Table,
    kinds: Kinds,
    inputs: &[Input<'_>; 4],
    hit: Option<&ID3D12Resource>,
    color: Option<&ID3D12Resource>,
    masks: &crate::dlss::RrMasks,
    scene_depth: Option<&(ID3D12Resource, DXGI_FORMAT)>,
    water: Option<&Water>,
    glass: Option<&Glass>,
    outputs: &[Option<&ID3D12Resource>; 5],
) {
    // SAFETY: live D3D12 resources.
    let own = |t: Option<&ID3D12Resource>, or| t.map_or(or, |t| unsafe { t.GetDesc() }.Format);
    for (i, input) in (0..).zip(inputs) {
        // When roughness shares the normals texture (`ROUGH_IN_NORMALS`), the shader reuses
        // `normal_texel` directly and never reads `rough_in` (register `t2`).
        let tex = (i != 2 || !kinds.rough_in_normals).then_some(input.texture);
        table.srv(i, tex, view_format(input));
    }
    table.srv(4, hit, own(hit, DXGI_FORMAT_R32_FLOAT));
    let color_fmt = color
        .and_then(|c| {
            // SAFETY: live D3D12 resource.
            super::raw::hdr_srv_format(&unsafe { c.GetDesc() })
        })
        .unwrap_or_else(|| own(color, FORMAT));
    table.srv(5, color, color_fmt);
    for (i, mask) in (6..).zip(masks) {
        let (resource, format) = mask.as_ref().map_or((None, REACTIVE_FORMAT), |(r, f)| (Some(r), *f));
        table.srv(i, resource, format);
    }
    table.srv(8, water.map(|w| &w.surface), super::water::SURFACE);
    table.srv(9, water.map(|w| &w.depth), super::water::DEPTH);
    table.srv(10, scene_depth.map(|(depth, _)| depth), scene_depth.map_or(super::water::DEPTH, |(_, view)| *view));
    table.srv(11, glass.map(|g| &g.guide), super::water::GLASS_KEPT);
    for (i, (output, guide)) in (0..).zip(outputs.iter().zip(GUIDES)) {
        table.uav(i, *output, guide.format());
    }
    table.uav(5, None, super::water::DEPTH);
    table.uav(6, None, super::water::SURFACE);
    table.uav(7, None, super::water::GLASS_KEPT);
}

/// The outputs in the order of the shader's `u0..u4`.
const GUIDES: [Guide; 5] = [Guide::Albedo, Guide::Specular, Guide::Normals, Guide::Hit, Guide::Reactive];

#[derive(Clone, Copy, Debug, Default)]
struct Has {
    hit: bool,
    half_res_hit: bool,
    reactive: bool,
    masks: [bool; 2],
    water: Option<u32>,
    scene_depth: bool,
    glass: Option<u32>,
}

impl Has {
    fn flags(self) -> u32 {
        let mut flags = 0u32;
        if self.hit {
            flags |= 1u32;
            if self.half_res_hit {
                flags |= 1u32 << 11;
            }
        }
        if self.reactive {
            flags |= 1u32 << 1;
            if self.masks[0] {
                flags |= 1u32 << 2;
            }
            if self.masks[1] {
                flags |= 1u32 << 3;
            }
        }
        if let Some(turn) = self.water {
            flags |= (1u32 << 4) | ((turn & 3u32) << 6);
        }
        if self.scene_depth {
            flags |= 1u32 << 5;
        }
        if let Some(turn) = self.glass {
            flags |= (1u32 << 8) | ((turn & 3u32) << 9);
        }
        flags
    }
}

fn constants(render: [u32; 2], hit_size: [u32; 2], view: Option<super::View>, has: Has) -> [u32; CONSTANTS as usize] {
    let camera = view.filter(|v| v.scale[0] > 0.0 && v.scale[1] > 0.0);
    let mut words = [
        render[0],
        render[1],
        NOV.to_bits(),
        u32::from(camera.is_some()),
        0,
        0,
        0,
        hit_size[0],
        0,
        0,
        0,
        hit_size[1],
        0,
        0,
        0,
        has.flags(),
    ];
    if let Some(v) = camera {
        let w = render[0].max(1) as f32;
        let h = render[1].max(1) as f32;
        let right = v.view_to_world[0];
        let up = v.view_to_world[1];
        let back = v.view_to_world[2];
        let inv_sx = 1.0 / v.scale[0];
        let inv_sy = 1.0 / v.scale[1];
        let dx_s = (2.0 / w) * inv_sx;
        let dy_s = (-2.0 / h) * inv_sy;
        let ox_s = (1.0 / w - 1.0) * inv_sx;
        let oy_s = (1.0 - 1.0 / h) * inv_sy;
        let ray_dx = [right[0] * dx_s, right[1] * dx_s, right[2] * dx_s];
        let ray_dy = [up[0] * dy_s, up[1] * dy_s, up[2] * dy_s];
        let ray_origin = [
            right[0] * ox_s + up[0] * oy_s - back[0],
            right[1] * ox_s + up[1] * oy_s - back[1],
            right[2] * ox_s + up[2] * oy_s - back[2],
        ];
        words[4..7].copy_from_slice(&ray_dx.map(f32::to_bits));
        words[8..11].copy_from_slice(&ray_dy.map(f32::to_bits));
        words[12..15].copy_from_slice(&ray_origin.map(f32::to_bits));
    }
    words
}

fn run(
    list: &HostList,
    (root, pso): (&ID3D12RootSignature, &ID3D12PipelineState),
    table: &Table,
    words: &[u32; CONSTANTS as usize],
    writes: &[&ID3D12Resource],
) {
    for texture in writes {
        list.keep(*texture);
    }
    list.keep(&table.heap);
    let (to_uav, to_srv): (SmallVec<[Texture; 6]>, SmallVec<[Texture; 6]>) =
        writes.iter().map(|t| srv_to_uav_around(t)).map(|[to_uav, to_srv]| (to_uav, to_srv)).unzip();
    list.note_gpu_work();
    list.flush_pending_barriers();
    record_textures(&list.list, &to_uav);
    // SAFETY: open command list, the ring's shader-visible heap & compiled root signature/PSO.
    unsafe {
        list.list.SetDescriptorHeaps(&[Some(table.heap.clone())]);
        list.list.SetComputeRootSignature(root);
        list.list.SetPipelineState(pso);
        list.list.SetComputeRoot32BitConstants(0, CONSTANTS, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table.gpu);
        list.list.Dispatch(words[0].div_ceil(GROUP), words[1].div_ceil(GROUP), 1);
    }
    record_textures(&list.list, &to_srv);
}

pub(super) fn record_keep(
    list: &HostList,
    device: &ID3D12Device,
    made: &Made,
    size: [u32; 2],
    turn: u32,
    from: [(&ID3D12Resource, DXGI_FORMAT); 2],
    [surface, depth]: [&ID3D12Resource; 2],
) -> Result<(), String> {
    let pso = made.keep.as_ref().map_err(String::clone)?;
    let table = Table::new(list, device).map_err(|e| format!("failed creating RR water descriptor heap: {e}"))?;
    for (register, (texture, view)) in (8..).zip(from) {
        list.keep(texture);
        table.srv(register, Some(texture), view);
    }
    table.uav(5, Some(depth), super::water::DEPTH);
    table.uav(6, Some(surface), super::water::SURFACE);
    let words = constants(size, [0, 0], None, Has { water: Some(turn), ..Has::default() });
    run(list, (&made.root, pso), &table, &words, &[depth, surface]);
    Ok(())
}

pub(super) fn record_keep_glass(
    list: &HostList,
    device: &ID3D12Device,
    made: &Made,
    size: [u32; 2],
    turn: u32,
    (surface, surface_view): (&ID3D12Resource, DXGI_FORMAT),
    hit: Option<(&ID3D12Resource, DXGI_FORMAT)>,
    guide: &ID3D12Resource,
) -> Result<(), String> {
    let pso = made.keep_glass.as_ref().map_err(String::clone)?;
    let table = Table::new(list, device).map_err(|e| format!("failed creating RR glass descriptor heap: {e}"))?;
    let (hit_res, hit_fmt) = hit.map_or((None, DXGI_FORMAT_R32_FLOAT), |(t, f)| (Some(t), f));
    let hit_size = hit.map_or([0, 0], |(t, _)| {
        // SAFETY: live D3D12 resource.
        let desc = unsafe { t.GetDesc() };
        [desc.Width as u32, desc.Height]
    });
    table.srv(4, hit_res, hit_fmt);
    table.srv(11, Some(surface), surface_view);
    table.uav(7, Some(guide), super::water::GLASS_KEPT);
    list.keep(surface);
    if let Some((hit_tex, _)) = hit {
        list.keep(hit_tex);
    }
    let words = constants(size, hit_size, None, Has { hit: hit.is_some(), glass: Some(turn), ..Has::default() });
    run(list, (&made.root, pso), &table, &words, &[guide]);
    Ok(())
}

pub(super) fn record(
    list: &HostList,
    render: [u32; 2],
    kinds: Kinds,
    inputs: &[Input<'_>; 4],
    hit: Option<&ID3D12Resource>,
    color: Option<&ID3D12Resource>,
    view: Option<super::View>,
    scene_depth: Option<&(ID3D12Resource, DXGI_FORMAT)>,
    water: Option<&Water>,
    glass: Option<&Glass>,
) -> Result<Outputs, String> {
    let Some(host) = crate::host::host() else {
        return Err("host device unavailable".to_owned());
    };
    let made = made(&host.device, kinds)?;
    let outputs = targets(&host.device, render, [hit.is_some(), color.is_some()])?;
    let present = [Some(&outputs.albedo), Some(&outputs.specular), Some(&outputs.normals), outputs.hit.as_ref(), outputs.reactive.as_ref()];
    let table = Table::new(list, &host.device).map_err(|e| format!("failed creating RR guide descriptor heap: {e}"))?;
    let masks = crate::dlss::take_rr_masks();
    make_views(&table, kinds, inputs, hit, color, &masks, scene_depth, water, glass, &present);
    if let Some(hit) = hit {
        list.keep(hit);
    }
    if let Some(color) = color {
        list.keep(color);
    }
    if let Some((depth, _)) = scene_depth {
        list.keep(depth);
    }
    for (texture, _) in masks.iter().flatten() {
        list.keep(texture);
    }
    for texture in water.iter().flat_map(|w| [&w.surface, &w.depth]) {
        list.keep(texture);
    }
    if let Some(glass) = glass {
        list.keep(&glass.guide);
    }
    let hit_size = hit.map_or([0, 0], |t| {
        // SAFETY: live D3D12 resource.
        let desc = unsafe { t.GetDesc() };
        [desc.Width as u32, desc.Height]
    });
    let half_res_hit = hit_size[0] > 0
        && hit_size[1] > 0
        && (hit_size[0] << 1) == render[0]
        && (hit_size[1] << 1) == render[1];
    let has = Has {
        hit: hit.is_some(),
        half_res_hit,
        reactive: color.is_some(),
        masks: masks.each_ref().map(Option::is_some),
        water: water.filter(|_| scene_depth.is_some()).map(|w| w.turn),
        scene_depth: scene_depth.is_some(),
        glass: glass.filter(|_| scene_depth.is_some()).map(|g| g.turn),
    };
    let writes: SmallVec<[&ID3D12Resource; 5]> = present.into_iter().flatten().collect();
    run(list, (&made.root, &made.pso), &table, &constants(render, hit_size, view, has), &writes);
    drop(writes);
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_hlsl_compiles_for_default_kinds() {
        let map = Map::parse(super::super::BUILT_IN).unwrap();
        let source = format!("{}{SOURCE}", Kinds::of(&map).defines());
        for entry in [windows::core::s!("main"), windows::core::s!("keep_water"), windows::core::s!("keep_glass")] {
            let code = crate::host::compile(&source, entry, windows::core::s!("cs_5_1"))
                .expect("RR convert HLSL must compile under FXC cs_5_1");
            assert!(!code.is_empty());
        }
    }

    #[test]
    fn specular_decode_matches_material_masks() {
        assert!(SOURCE.contains("float3 x2 = specular * specular;"));
        assert!(SOURCE.contains("specular = x2 * (2.0 - x2);"));
    }

    #[test]
    fn mask_combine_uses_luminance_only_without_a_title_mask() {
        let title = block_after("if ((flags & 4u) != 0u) {");
        assert_eq!(title.trim(), "bias = saturate(reactive_in[id.xy]);");
        let fallback = block_after("} else {");
        assert!(fallback.contains("color_in[id.xy]"));
        assert!(fallback.contains("neighbor_mean * 2.5"));
        assert!(fallback.contains("bias = saturate((luma - 4.0) / 12.0) * 0.85 * contrast;"));
        let glass = block_after("if ((flags & 8u) != 0u) {");
        assert_eq!(glass.trim(), "bias = max(bias, saturate(transparency_in[id.xy]));");
    }

    #[test]
    fn convert_shader_compiles_with_3x3_firefly_guard() {
        let kinds = Kinds { oct24: true, rough_channel: 3, rough_in_normals: false, gloss: false, specular: 0 };
        let source = format!("{}{SOURCE}", kinds.defines());
        let main = crate::host::compile(&source, windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .expect("rr/convert main cs_5_1 must compile cleanly");
        assert!(!main.is_empty());
        let keep = crate::host::compile(&source, windows::core::s!("keep_water"), windows::core::s!("cs_5_1"))
            .expect("rr/convert keep_water cs_5_1 must compile cleanly");
        assert!(!keep.is_empty());
    }

    /// The body of the first block in [`SOURCE`] opened by `header`, braces matched.
    fn block_after(header: &str) -> &'static str {
        let start = SOURCE.find(header).unwrap_or_else(|| panic!("no `{header}` in the shader")) + header.len();
        let mut depth = 1;
        for (i, c) in SOURCE[start..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 1 => return &SOURCE[start..start + i],
                '}' => depth -= 1,
                _ => {}
            }
        }
        panic!("`{header}` block never closes")
    }

    #[test]
    fn optional_guides_are_written_only_when_their_input_is_there() {
        // A frame without the input binds a null view for the optional target:
        // the shader writes it only under its flag.
        for (flag, write) in [("if ((flags & 1u) != 0u) {", "hit_out[id.xy] ="), ("if ((flags & 2u) != 0u) {", "reactive_out[id.xy] =")] {
            assert_eq!(SOURCE.matches(write).count(), 1, "`{write}` once in the shader");
            assert!(block_after(flag).contains(write), "`{write}` sits under `{flag}`");
        }
    }

    #[test]
    fn oct24_extracts_x_from_low_12_bits_and_y_from_high_12_bits() {
        assert!(SOURCE.contains("float2((float)(p & 0xfff), (float)((p >> 12) & 0xfff))"));
        let decode = |gba: [u8; 3]| -> [f32; 3] {
            let p = u32::from(gba[0]) | (u32::from(gba[1]) << 8) | (u32::from(gba[2]) << 16);
            let ex = (p & 0xfff) as f32 / 2047.5 - 1.0;
            let ey = ((p >> 12) & 0xfff) as f32 / 2047.5 - 1.0;
            let mut n = [ex, ey, 1.0 - ex.abs() - ey.abs()];
            let t = (-n[2]).clamp(0.0, 1.0);
            n[0] -= if n[0] >= 0.0 { t } else { -t };
            n[1] -= if n[1] >= 0.0 { t } else { -t };
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            [n[0] / len, n[1] / len, n[2] / len]
        };
        let xq = 3071u32; // ~+0.5 in [0, 4095]
        let yq = 1024u32; // ~-0.5 in [0, 4095]
        let p = xq | (yq << 12);
        let gba = [(p & 0xff) as u8, ((p >> 8) & 0xff) as u8, ((p >> 16) & 0xff) as u8];
        let n = decode(gba);
        assert!(n[0] > 0.4 && n[1] < -0.4 && n[2] < 0.1);
    }

    /// A ring slot from `ring`, its heap a count of the heaps `made` so far
    /// with the slots it was made for.
    fn slot(ring: &mut Option<Ring<(u32, usize)>>, made: &mut u32) -> Option<((u32, usize), usize, Arc<()>)> {
        ring_slot(ring, |slots| {
            *made += 1;
            Ok::<_, ()>((*made, slots))
        })
        .unwrap()
    }

    #[test]
    fn ring_holds_twenty_views_a_slot() {
        assert_eq!(VIEWS, 20);
        assert_eq!(ring_descriptors(RING_SLOTS), 20 * RING_SLOTS as u32);
        assert_eq!(ring_descriptors(2 * RING_SLOTS), 40 * RING_SLOTS as u32);
    }

    #[test]
    fn a_slot_starts_a_whole_slot_of_views_after_the_one_before() {
        let step = 32;
        assert_eq!(slot_offset(0, step), 0);
        assert_eq!(slot_offset(1, step), 20 * 32);
        assert_eq!(slot_offset(RING_SLOTS - 1, step), (RING_SLOTS - 1) * 20 * 32);
    }

    #[test]
    fn one_heap_serves_every_frame_once_each_list_has_run() {
        let (mut ring, mut made) = (None, 0);
        let mut slots = Vec::new();
        for _ in 0..40 {
            let (heap, at, token) = slot(&mut ring, &mut made).expect("a slot");
            assert_eq!(heap, (1, RING_SLOTS), "the ring's one heap, never another");
            slots.push(at);
            // The list ran and was reset: its hold on the slot goes.
            drop(token);
        }
        assert_eq!(made, 1);
        let walk: Vec<usize> = (0..40).map(|i| i % RING_SLOTS).collect();
        assert_eq!(slots, walk, "slots taken in turn, wrapping past the last");
    }

    #[test]
    fn a_slot_a_list_still_holds_is_never_handed_out() {
        let (mut ring, mut made) = (None, 0);
        let mut flying: Vec<(usize, Arc<()>)> = Vec::new();
        for _ in 0..RING_SLOTS * 4 {
            let (_, at, token) = slot(&mut ring, &mut made).expect("a slot");
            assert!(flying.iter().all(|(s, _)| *s != at), "slot {at} handed out while a list holds it");
            flying.push((at, token));
            // Three lists in flight: the oldest finishes as the next records.
            if flying.len() > 3 {
                flying.remove(0);
            }
        }
        assert_eq!(made, 1);
    }

    #[test]
    fn every_slot_held_grows_the_ring_into_a_new_heap() {
        let (mut ring, mut made) = (None, 0);
        let held: Vec<_> = (0..RING_SLOTS).map(|_| slot(&mut ring, &mut made).expect("a slot")).collect();
        assert!(held.iter().all(|(heap, _, _)| *heap == (1, RING_SLOTS)));
        let (heap, at, _token) = slot(&mut ring, &mut made).expect("a slot of a grown ring");
        assert_eq!(heap, (2, 2 * RING_SLOTS));
        assert_eq!(at, 0);
        // The old heap's slots stay held by their lists, untouched.
        assert!(held.iter().all(|(_, _, token)| Arc::strong_count(token) == 1));
    }

    #[test]
    fn the_ring_stops_growing_at_its_most() {
        let (mut ring, mut made) = (None, 0);
        let mut held = Vec::new();
        while let Some(taken) = slot(&mut ring, &mut made) {
            held.push(taken);
            assert!(held.len() <= 2 * RING_MOST, "the ring grows without end");
        }
        let largest = held.iter().map(|((_, slots), _, _)| *slots).max();
        assert_eq!(largest, Some(RING_MOST));
    }

    #[test]
    #[ignore = "requires D3D12; real guide textures and the ring's heap, no title"]
    fn conversions_on_one_list_share_the_ring_heap_until_the_list_is_released() {
        let host = crate::host::host().unwrap();
        let size = [64, 32];
        let textures: Vec<_> = (0..4).map(|_| create_texture(&host.device, size, FORMAT).unwrap()).collect();
        let inputs: [Input<'_>; 4] = std::array::from_fn(|i| Input { texture: &textures[i], view_format: 0 });
        let kinds = Kinds::of(&Map::parse(super::super::BUILT_IN).unwrap());
        let list = host.new_list().unwrap();
        let first = record(&list, size, kinds, &inputs, None, None, None, None, None, None).unwrap();
        let second = record(&list, size, kinds, &inputs, None, Some(&textures[0]), None, None, None, None).unwrap();
        assert!(first.hit.is_none() && first.reactive.is_none());
        assert!(second.reactive.is_some(), "a colour input makes the reactive mask");
        assert_eq!(first.albedo, second.albedo, "the guides are kept, not made again");
        let held = |ring: &Ring<RingHeap>| ring.tokens.iter().filter(|t| Arc::strong_count(t) > 1).count();
        {
            let ring = RING.lock().unwrap();
            let ring = ring.0.as_ref().expect("the ring is made");
            assert_eq!(ring.tokens.len(), RING_SLOTS, "two conversions fit the first ring");
            assert!(list.kept_for_test(&ring.heap.heap), "the list keeps the ring's heap");
            assert_eq!(held(ring), 2, "each conversion holds its own slot");
        }
        list.close();
        list.release();
        {
            let ring = RING.lock().unwrap();
            assert_eq!(held(ring.0.as_ref().unwrap()), 0, "a released list holds no slot");
        }
        release_targets();
    }

    fn fill_counted(
        held: &mut Option<Targets<(Guide, u32)>>,
        size: [u32; 2],
        want: [bool; 2],
        made: &mut Vec<Guide>,
    ) -> Outputs<(Guide, u32)> {
        fill(held, size, want, |g| {
            made.push(g);
            Ok::<_, ()>((g, made.len() as u32))
        })
        .unwrap()
    }

    #[test]
    fn no_hit_distance_or_colour_makes_only_the_three_guides() {
        let (mut held, mut made) = (None, Vec::new());
        let out = fill_counted(&mut held, [1920, 1080], [false, false], &mut made);
        assert_eq!(made, [Guide::Albedo, Guide::Specular, Guide::Normals]);
        assert!(out.hit.is_none() && out.reactive.is_none());
    }

    #[test]
    fn an_optional_target_is_made_when_first_asked_and_kept_while_unasked() {
        let (mut held, mut made) = (None, Vec::new());
        fill_counted(&mut held, [1920, 1080], [false, false], &mut made);
        let asked = fill_counted(&mut held, [1920, 1080], [true, true], &mut made);
        assert_eq!(made[3..], [Guide::Hit, Guide::Reactive]);
        let unasked = fill_counted(&mut held, [1920, 1080], [false, false], &mut made);
        assert!(unasked.hit.is_none() && unasked.reactive.is_none(), "not bound when its input is absent");
        let again = fill_counted(&mut held, [1920, 1080], [true, false], &mut made);
        assert_eq!(made.len(), 5, "nothing made again for a hit distance that comes back");
        assert_eq!(again.hit, asked.hit);
        assert!(again.reactive.is_none());
    }

    #[test]
    fn a_new_render_size_makes_the_targets_again() {
        let (mut held, mut made) = (None, Vec::new());
        let first = fill_counted(&mut held, [1920, 1080], [true, false], &mut made);
        let second = fill_counted(&mut held, [2560, 1440], [false, false], &mut made);
        assert_eq!(made[4..], [Guide::Albedo, Guide::Specular, Guide::Normals]);
        assert_ne!(first.albedo, second.albedo);
        let third = fill_counted(&mut held, [2560, 1440], [true, false], &mut made);
        assert_eq!(made.last(), Some(&Guide::Hit), "the hit target of the old size went with it");
        assert_ne!(third.hit, first.hit);
    }

    #[test]
    fn has_flags_keeps_water_scene_depth_and_glass_turns_disjoint() {
        for water_turn in 0..TURNS {
            for glass_turn in 0..TURNS {
                let flags = Has {
                    hit: true,
                    half_res_hit: true,
                    reactive: true,
                    masks: [true, true],
                    water: Some(water_turn),
                    scene_depth: true,
                    glass: Some(glass_turn),
                }
                .flags();
                assert_eq!(flags & 1, 1);
                assert_eq!((flags >> 1) & 1, 1);
                assert_eq!((flags >> 2) & 1, 1);
                assert_eq!((flags >> 3) & 1, 1);
                assert_eq!((flags >> 4) & 1, 1);
                assert_eq!((flags >> 5) & 1, 1);
                assert_eq!((flags >> 6) & 3, water_turn);
                assert_eq!((flags >> 8) & 1, 1);
                assert_eq!((flags >> 9) & 3, glass_turn);
                assert_eq!((flags >> 11) & 1, 1);
            }
        }
        let glass_only = Has { scene_depth: true, glass: Some(2), ..Has::default() }.flags();
        assert_eq!(glass_only & 16, 0, "water bit stays clear when only glass is bound");
        assert_eq!(glass_only & 32, 32, "scene depth bit is set for glass");
        assert_eq!(glass_only & 256, 256);
        assert_eq!((glass_only >> 9) & 3, 2);
    }

    #[test]
    fn front_to_back_layer_merge_orders_opaque_water_and_glass_correctly() {
        #[derive(Debug, PartialEq, Eq)]
        enum Winner {
            Opaque,
            Water,
            Glass,
        }
        let resolve = |opaque_d: f32, water_d: Option<f32>, glass_d: Option<f32>| -> Winner {
            let mut winner = Winner::Opaque;
            let mut front = opaque_d * 0.999;
            if let Some(d) = water_d
                && d.is_finite()
                && d > 0.0
                && d <= 1.0
                && d >= front
            {
                front = d * 0.999;
                winner = Winner::Water;
            }
            if let Some(d) = glass_d
                && d.is_finite()
                && d > 0.0
                && d <= 1.0
                && d >= front
            {
                winner = Winner::Glass;
            }
            winner
        };
        // No glass: opaque and water behave identically to before.
        assert_eq!(resolve(0.5, None, None), Winner::Opaque);
        assert_eq!(resolve(0.5, Some(0.3), None), Winner::Opaque);
        assert_eq!(resolve(0.5, Some(0.7), None), Winner::Water);
        // Glass in front of opaque wins; opaque in front of glass wins.
        assert_eq!(resolve(0.5, None, Some(0.8)), Winner::Glass);
        assert_eq!(resolve(0.5, None, Some(0.3)), Winner::Opaque);
        // Glass in front of water wins; water in front of glass keeps water.
        assert_eq!(resolve(0.2, Some(0.5), Some(0.7)), Winner::Glass);
        assert_eq!(resolve(0.2, Some(0.7), Some(0.5)), Winner::Water);
        // Glass over sky (depth == 0.0) wins; degenerate depths never corrupt opaque/water.
        assert_eq!(resolve(0.0, None, Some(0.4)), Winner::Glass);
        assert_eq!(resolve(0.5, Some(0.7), Some(f32::NAN)), Winner::Water);
        assert_eq!(resolve(0.5, None, Some(0.0)), Winner::Opaque);
    }
}
