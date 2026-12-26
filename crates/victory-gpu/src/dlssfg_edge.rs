//! FSR frame-generation 2x SDR midpoint edge guard (`VICTORY_FG_EDGE_GUARD`,
//! default `adaptive`).
//!
//! Runs right after FSR's `generate` dispatch on the interpolated midpoint
//! texture (while it is still in `UNORDERED_ACCESS`, before HUD planes are
//! composed over it):
//! - Suppresses bright edge streaks / ghost trails near screen borders when
//!   fast motion moves features off-screen and the real endpoint does not
//!   support the interpolated luminance (`ordinary`).
//! - Limits positive luminance leaks behind slower foreground layers near
//!   viewport boundaries (`limitBorderLeak`) and bridges half-frame road seams
//!   on continuous surfaces (`roadSeam`).
//! - In `adaptive` mode (default, falling back to `standard` on the first frame
//!   and across cuts), estimates the lost half-frame border band from six
//!   motion patches using current + previous motion vectors and blends the real
//!   endpoint cleanly with motion-aligned inward feathering.

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::rain;

const WORDS: u32 = 12;

/// User-selected edge-guard mode (`VICTORY_FG_EDGE_GUARD`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Standard,
    Adaptive,
}

pub(super) fn parse_mode(val: Option<&str>) -> Mode {
    match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => Mode::Off,
        Some("1" | "standard") => Mode::Standard,
        Some("2" | "adaptive" | "on" | "true" | "yes") | None | Some("") => Mode::Adaptive,
        Some(other) => {
            tracing::warn!(value = other, "VICTORY_FG_EDGE_GUARD: unrecognized value, using adaptive");
            Mode::Adaptive
        }
    }
}

pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = parse_mode(std::env::var("VICTORY_FG_EDGE_GUARD").ok().as_deref());
        match m {
            Mode::Off => tracing::info!("FSR edge guard: disabled by VICTORY_FG_EDGE_GUARD=0"),
            Mode::Standard => tracing::info!("FSR edge guard: standard mode"),
            Mode::Adaptive => {}
        }
        m
    })
}

/// Returns `true` if `format` is an SDR format eligible for the edge guard
/// (threshold constants assume `[0, 1]` SDR gamut, never scRGB/PQ HDR).
pub(super) fn sdr_uav_format(format: DXGI_FORMAT, hdr_active: bool) -> bool {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => true,
        DXGI_FORMAT_R10G10B10A2_UNORM => !hdr_active,
        _ => false,
    }
}

/// Computes `near / far` for perspective inverse-depth reconstruction.
/// Accepts either `(near, far)` or reverse-Z swapped `(far, near)` ordering.
/// Returns `0.0` for an infinite far plane (`far == 0.0` or `far.is_infinite()`).
pub(super) fn near_over_far(planes: [f32; 2]) -> Option<f32> {
    let [a, b] = planes;
    if a.is_nan() || b.is_nan() || a < 0.0 || b < 0.0 {
        return None;
    }
    if a == 0.0 && b == 0.0 {
        return None;
    }
    if a == 0.0 || b == 0.0 || a.is_infinite() || b.is_infinite() {
        return Some(0.0);
    }
    let (near, far) = if a < b { (a, b) } else { (b, a) };
    if near == far {
        return None;
    }
    let ratio = near / far;
    (ratio.is_finite() && ratio >= 0.0 && ratio < 1.0).then_some(ratio)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Params {
    /// Active motion-vector rectangle (excluding allocation padding).
    pub mv_size: [u32; 2],
    /// Active render depth rectangle.
    pub depth_size: [u32; 2],
    /// Signed current -> previous UV displacement per motion-vector unit.
    pub uv_scale: [f32; 2],
    /// Previous frame's `uv_scale` (used in adaptive mode, `correction == 2`).
    pub old_scale: [f32; 2],
    /// Output midpoint & real-frame texture dimensions.
    pub out_size: [u32; 2],
    /// Perspective `near / far` (`0.0` for infinite far plane).
    pub near_over_far: f32,
    /// Bit 0: inverted depth; bits 1..3: correction level (`1` = standard, `2` = adaptive).
    pub flags: u32,
}
const _: () = assert!(std::mem::size_of::<Params>() == (WORDS as usize) * 4);

/// Returns `true` when `desc` describes a single-sampled 2D texture, which is
/// required by the edge guard's `Texture2D` SRVs and subresource-0 copies.
pub(super) fn is_single_sample_2d(desc: &D3D12_RESOURCE_DESC) -> bool {
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && desc.SampleDesc.Count == 1
}

impl Params {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        out_size: [u32; 2],
        out_format: DXGI_FORMAT,
        hdr_active: bool,
        render: [u32; 2],
        mv_size: [u32; 2],
        depth_desc: &D3D12_RESOURCE_DESC,
        mv_desc: &D3D12_RESOURCE_DESC,
        motion_scale: [f32; 2],
        planes: [f32; 2],
        depth_inverted: bool,
    ) -> Option<Self> {
        if !sdr_uav_format(out_format, hdr_active) || !rain::supported_mv_format(mv_desc.Format) {
            return None;
        }
        if !is_single_sample_2d(depth_desc) || !is_single_sample_2d(mv_desc) {
            return None;
        }
        if out_size[0] < 2 || out_size[1] < 2 {
            return None;
        }
        let depth_alloc = [u32::try_from(depth_desc.Width).ok()?, depth_desc.Height];
        let mv_alloc = [u32::try_from(mv_desc.Width).ok()?, mv_desc.Height];
        if (0..2).any(|i| render[i] == 0 || render[i] > depth_alloc[i]) {
            return None;
        }
        if (0..2).any(|i| {
            mv_size[i] == 0
                || mv_size[i] > mv_alloc[i]
                || !motion_scale[i].is_finite()
        }) {
            return None;
        }
        let nof = near_over_far(planes)?;
        let scale = motion_scale.map(|v| if v == 0.0 { 1.0 } else { v });
        let uv_scale = [
            scale[0] / mv_size[0] as f32,
            scale[1] / mv_size[1] as f32,
        ];
        if !uv_scale.iter().all(|v| v.is_finite() && *v != 0.0) {
            return None;
        }
        let flags = u32::from(depth_inverted) | (1u32 << 1);
        Some(Self {
            mv_size,
            depth_size: render,
            uv_scale,
            old_scale: [0.0; 2],
            out_size,
            near_over_far: nof,
            flags,
        })
    }

    pub(super) fn with_adaptive(mut self, old_scale: [f32; 2]) -> Self {
        self.old_scale = old_scale;
        self.flags = (self.flags & 1) | (2u32 << 1);
        self
    }

    pub(super) fn is_compatible_history(&self, previous: &Self) -> bool {
        self.mv_size == previous.mv_size
            && self.depth_size == previous.depth_size
            && self.out_size == previous.out_size
            && (self.flags & 1) == (previous.flags & 1)
            && self.near_over_far.to_bits() == previous.near_over_far.to_bits()
            && (0..2).all(|i| self.uv_scale[i].signum() == previous.uv_scale[i].signum())
    }

    pub(super) fn words(self) -> [u32; WORDS as usize] {
        // SAFETY: `Params` is 48 bytes of tightly packed 32-bit values with no padding.
        unsafe { std::mem::transmute(self) }
    }
}

const SOURCE: &str = r#"
cbuffer Params : register(b0) {
    uint2  mv_size;
    uint2  depth_size;
    float2 uv_scale;
    float2 old_scale;
    uint2  out_size;
    float  near_over_far;
    uint   flags;
};

Texture2D<float4>           real_frame   : register(t0);
Texture2D<float2>           motion       : register(t1);
Texture2D<float>            scene_depth  : register(t2);
RWTexture2D<float4>         midpoint     : register(u0);
RWStructuredBuffer<float4>  border_state : register(u1);
RWStructuredBuffer<float2>  cur_history  : register(u2);
RWStructuredBuffer<float2>  prev_history : register(u3);

static const int2 CROSS_OFFSETS[4] = { int2(-1, 0), int2(1, 0), int2(0, -1), int2(0, 1) };
static const float2 ANCHORS[6] = {
    float2(0.18, 0.985), float2(0.82, 0.985),
    float2(0.02, 0.66),  float2(0.98, 0.66),
    float2(0.02, 0.965), float2(0.98, 0.965)
};

groupshared float border_samples[18];

float2 displacement(float2 uv) {
    int2 lim = int2(mv_size) - int2(1, 1);
    int2 p = clamp(int2(uv * float2(mv_size)), int2(0, 0), lim);
    return motion.Load(int3(p, 0)).xy * uv_scale;
}

bool valid_mv(float2 v) {
    return (abs(v.x) < 0.35) && (abs(v.y) < 0.35);
}

float peak3(float3 rgb) {
    return max(max(rgb.r, rgb.g), rgb.b);
}

float min_channel(float3 rgb) {
    return min(min(rgb.r, rgb.g), rgb.b);
}

bool inside_uv(float2 uv) {
    return (uv.x >= 0.0) && (uv.y >= 0.0) && (uv.x < 1.0) && (uv.y < 1.0);
}

float inverse_depth(float2 uv) {
    int2 lim = int2(depth_size) - int2(1, 1);
    int2 p = clamp(int2(uv * float2(depth_size)), int2(0, 0), lim);
    float d = scene_depth.Load(int3(p, 0));
    if (!(d > 0.0 && d < 1.0)) {
        return 0.0;
    }
    float t = ((flags & 1u) != 0u) ? d : (1.0 - d);
    return lerp(near_over_far, 1.0, t);
}

float depth_sep(float a, float b) {
    return abs(a - b) / max(max(a, b), 1e-12);
}

void include_patch(int2 q, int2 last, inout float3 lo, inout float3 hi) {
    [loop]
    for (int j = -2; j <= 2; ++j) {
        int y = clamp(q.y + j, 0, last.y);
        [unroll]
        for (int i = -2; i <= 2; ++i) {
            int x = clamp(q.x + i, 0, last.x);
            float3 c = real_frame.Load(int3(x, y, 0)).rgb;
            lo = min(lo, c);
            hi = max(hi, c);
        }
    }
}

bool include_local_patch(int2 q, int2 last, inout float3 lo, inout float3 hi) {
    [loop]
    for (int j = -2; j <= 2; ++j) {
        int y = clamp(q.y + j, 0, last.y);
        [unroll]
        for (int i = -2; i <= 2; ++i) {
            int x = clamp(q.x + i, 0, last.x);
            float3 c = real_frame.Load(int3(x, y, 0)).rgb;
            lo = min(lo, c);
            hi = max(hi, c);
        }
        if (peak3(hi) >= 0.32 || peak3(hi - lo) >= 0.18) {
            return false;
        }
    }
    return true;
}

bool follows_road(float2 at, float2 expected, float z, float2 size, float travel) {
    float2 flow = displacement(at);
    if (!valid_mv(flow)) {
        return false;
    }
    if (length((flow - expected) * size) > 0.06 * (2.0 * travel)) {
        return false;
    }
    return depth_sep(z, inverse_depth(at)) <= 0.04;
}

float road_weight(float3 lo, float3 hi) {
    return (1.0 - smoothstep(0.52, 0.65, peak3(hi)))
         * (1.0 - smoothstep(0.12, 0.18, peak3(hi - lo)));
}

float shadow_ramp(float2 uv, float2 road, float2 size, float3 local_hi) {
    float2 span = (uv - road) * size;
    float dist_px = length(span);
    [branch]
    if (dist_px < 12.0) {
        return 0.0;
    }
    int2 last = int2(size) - int2(1, 1);
    float2 delta = span * (3.0 / max(dist_px, 12.0));
    float2 q = road * size;
    float3 outer  = real_frame.Load(int3(clamp(int2(q), int2(0, 0), last), 0)).rgb;
    float3 middle = real_frame.Load(int3(clamp(int2(q + delta), int2(0, 0), last), 0)).rgb;
    float3 inner  = real_frame.Load(int3(clamp(int2(q + 2.0 * delta), int2(0, 0), last), 0)).rgb;
    float rise = min_channel(min(outer - middle, middle - inner));
    float err = peak3(abs(middle - 0.5 * (inner + outer)));
    return smoothstep(0.005, 0.025, rise)
         * (1.0 - smoothstep(0.015, 0.04, err))
         * smoothstep(0.02, 0.06, min_channel(outer - local_hi))
         * (1.0 - smoothstep(0.12, 0.18, peak3(outer) - min_channel(outer)));
}

bool limit_border_leak(
    int2 p, float2 uv, float2 size, float4 fg, float2 mv,
    float2 probe, float travel, float z, float near_z,
    inout float3 here_cache, inout bool have_here,
    inout float2 probe_mv_cache, inout bool have_probe_mv,
    inout float3 result
) {
    float3 here = real_frame.Load(int3(p, 0)).rgb;
    here_cache = here;
    have_here = true;
    float high = peak3(fg.rgb);
    [branch]
    if (peak3(here) >= 0.32 || high - peak3(here) <= 0.075) {
        return false;
    }
    float2 slow = displacement(probe);
    probe_mv_cache = slow;
    have_probe_mv = true;
    [branch]
    if (!valid_mv(slow) || !inside_uv(probe + slow)) {
        return false;
    }
    float ratio = length(slow * size * 0.5) / max(travel, 1e-5);
    float weight = smoothstep(12.0, 22.0, travel) * (1.0 - smoothstep(0.35, 0.55, ratio));
    weight *= smoothstep(0.015, 0.055, depth_sep(z, near_z));
    float2 anchor = uv - 0.5 * slow;
    float2 source = uv - 0.5 * mv;
    float2 border = clamp(source, 0.5 / size, 1.0 - 0.5 / size);
    [branch]
    if (weight <= 0.0 || !inside_uv(anchor)) {
        return false;
    }
    float border_z = inverse_depth(border);
    float dz = max(depth_sep(z, inverse_depth(anchor)), depth_sep(z, border_z));
    float2 a = displacement(anchor);
    float2 b = displacement(border);
    [branch]
    if (!valid_mv(a) || !valid_mv(b)) {
        return false;
    }
    float residual = max(length((a - mv) * size), length((b - mv) * size)) / max(2.0 * travel, 1e-5);
    weight *= 1.0 - smoothstep(0.08, 0.16, dz);
    weight *= 1.0 - smoothstep(0.15, 0.30, residual);
    [branch]
    if (weight <= 0.0) {
        return false;
    }

    float3 local_hi = here;
    float3 local_lo = here;
    int2 last = int2(size) - int2(1, 1);
    [branch]
    if (!include_local_patch(p, last, local_lo, local_hi)) {
        return false;
    }
    int2 anchor_px = int2(anchor * size);
    [branch]
    if (anchor_px.x != p.x || anchor_px.y != p.y) {
        if (!include_local_patch(anchor_px, last, local_lo, local_hi)) {
            return false;
        }
    }
    float3 road_lo = float3(1.0, 1.0, 1.0);
    float3 road_hi = float3(0.0, 0.0, 0.0);
    include_patch(int2(border * size), last, road_lo, road_hi);

    float3 hi = max(local_hi, road_hi);
    float3 lo = min(local_lo, road_lo);
    float uniform_weight = weight * (1.0 - smoothstep(0.22, 0.32, peak3(hi)));
    uniform_weight *= 1.0 - smoothstep(0.075, 0.18, peak3(hi - lo));
    uniform_weight *= smoothstep(0.075, 0.16, high - peak3(hi));

    float shade = 0.8 * weight * road_weight(road_lo, road_hi);
    shade *= smoothstep(0.06, 0.13, min_channel(fg.rgb - local_hi));
    shade *= 1.0 - smoothstep(0.24, 0.30, peak3(local_hi));
    shade *= 1.0 - smoothstep(0.06, 0.10, peak3(local_hi - local_lo));
    shade *= 1.0 - smoothstep(0.12, 0.18, high - min_channel(fg.rgb));
    shade *= 1.0 - smoothstep(0.52, 0.65, high);
    if (peak3(road_hi) <= peak3(local_hi) + 0.02) {
        shade = 0.0;
    }
    [branch]
    if (shade > 0.0) {
        float2 halfway = lerp(uv, border, 0.5);
        if (!follows_road(halfway, 0.5 * (mv + b), 0.5 * (z + border_z), size, travel)) {
            shade = 0.0;
        }
        [branch]
        if (shade > 0.0) {
            float3 mid = real_frame.Load(int3(clamp(int2(halfway * size), int2(0, 0), last), 0)).rgb;
            shade *= 1.0 - smoothstep(0.04, 0.10, peak3(abs(mid - local_hi)));
            float2 refined = uv - 0.5 * b;
            float2 road = border;
            [branch]
            if (shade > 0.0 && inside_uv(source) && inside_uv(refined)) {
                road = refined;
                if (!follows_road(road, b, border_z, size, travel)) {
                    shade = 0.0;
                }
                [branch]
                if (shade > 0.0) {
                    int2 road_px = int2(road * size);
                    int2 border_px = int2(border * size);
                    [branch]
                    if (road_px.x != border_px.x || road_px.y != border_px.y) {
                        float3 refined_lo = float3(1.0, 1.0, 1.0);
                        float3 refined_hi = float3(0.0, 0.0, 0.0);
                        include_patch(road_px, last, refined_lo, refined_hi);
                        shade *= road_weight(refined_lo, refined_hi);
                    }
                }
            }
            [branch]
            if (shade > 0.0) {
                shade *= shadow_ramp(uv, road, size, local_hi);
            }
        }
    }
    if (max(uniform_weight, shade) <= 0.0) {
        return false;
    }
    float3 limited = lerp(fg.rgb, min(fg.rgb, hi + float3(0.035, 0.035, 0.035)), uniform_weight);
    float3 shaded = lerp(fg.rgb, min(fg.rgb, local_hi + float3(0.035, 0.035, 0.035)), shade);
    result = min(limited, shaded);
    return true;
}

bool road_seam(
    int2 p, float2 uv, float2 size, float4 fg, float2 mv,
    float2 probe, float travel, float z, float near_z,
    float3 here_cache, bool have_here,
    float2 probe_mv_cache, bool have_probe_mv,
    inout float3 result
) {
    [branch]
    if (z <= 0.0 || near_z <= 0.0 || size.x < 2.0 || size.y < 2.0) {
        return false;
    }
    float2 room = float2(
        (mv.x > 0.0) ? uv.x : (1.0 - uv.x),
        (mv.y > 0.0) ? uv.y : (1.0 - uv.y)
    );
    float2 frames = room / max(abs(mv), float2(1e-7, 1e-7));
    float reach = min(frames.x, frames.y);
    float weight = smoothstep(0.28, 0.48, reach) * (1.0 - smoothstep(0.60, 0.81, reach));
    weight *= smoothstep(12.0, 24.0, travel) * (1.0 - smoothstep(80.0, 96.0, travel));
    weight *= smoothstep(0.20, 0.27, peak3(fg.rgb));
    [branch]
    if (weight <= 0.0) {
        return false;
    }

    float3 here = have_here ? here_cache : real_frame.Load(int3(p, 0)).rgb;
    float high = peak3(max(here, fg.rgb));
    float chroma = max(peak3(abs(here - here.gbr)), peak3(abs(fg.rgb - fg.gbr)));
    float lit = smoothstep(0.30, 0.42, high);
    float excess = smoothstep(0.06, 0.12, peak3(fg.rgb) - peak3(here));
    weight *= max(lit, excess);
    [branch]
    if (weight <= 0.0 || high >= 0.92 || chroma >= 0.19) {
        return false;
    }

    float2 margin = 0.5 / size;
    float2 at = clamp(uv - 0.5 * mv, margin, 1.0 - margin);
    float2 refined = displacement(at);
    float2 inward = have_probe_mv ? probe_mv_cache : displacement(probe);
    [branch]
    if (!valid_mv(refined) || !valid_mv(inward)) {
        return false;
    }
    float2 source = clamp(uv - 0.5 * refined, margin, 1.0 - margin);
    float dz = max(depth_sep(z, near_z), depth_sep(z, inverse_depth(at)));
    float err = max(length((refined - mv) * size), length((inward - mv) * size));
    weight *= 1.0 - smoothstep(0.09, 0.15, dz);
    weight *= 1.0 - smoothstep(0.17, 0.26, err / max(2.0 * travel, 1e-5));
    [branch]
    if (weight <= 0.0) {
        return false;
    }

    float spread = 0.0;
    float3 ends[2];
    int2 max_q = int2(size) - int2(2, 2);
    [unroll]
    for (int i = 0; i < 2; ++i) {
        float2 centre = (i == 0) ? source : probe;
        float2 flow = (i == 0) ? displacement(source) : inward;
        float2 middle = lerp(uv, centre, 0.5);
        float2 mid_flow = displacement(middle);
        float depth = (i == 0) ? inverse_depth(source) : near_z;
        [branch]
        if (!valid_mv(flow) || !valid_mv(mid_flow) || depth <= 0.0 || !inside_uv(centre + flow)) {
            return false;
        }
        dz = depth_sep(0.5 * (z + depth), inverse_depth(middle));
        err = length((mid_flow - 0.5 * (mv + flow)) * size);
        if (i == 0) {
            float2 delta = mv / max(max(abs(mv.x), abs(mv.y)), 1e-7);
            float2 other = displacement(centre + delta / float2(mv_size));
            [branch]
            if (!valid_mv(other)) {
                return false;
            }
            err = max(err, length((other - flow) * size));
            dz = max(dz, depth_sep(depth, inverse_depth(centre + delta / float2(depth_size))));
        }
        weight *= 1.0 - smoothstep(0.015, 0.045, dz);
        weight *= 1.0 - smoothstep(1.0, 3.0, err);
        [branch]
        if (weight <= 0.0) {
            return false;
        }

        float2 pos = clamp(centre * size - 0.5, float2(0.0, 0.0), size - 1.0);
        int2 q = min(int2(pos), max_q);
        float2 f = pos - float2(q);
        float3 a = real_frame.Load(int3(q, 0)).rgb;
        float3 b = real_frame.Load(int3(q + int2(1, 0), 0)).rgb;
        float3 c = real_frame.Load(int3(q + int2(0, 1), 0)).rgb;
        float3 d = real_frame.Load(int3(q + int2(1, 1), 0)).rgb;
        spread = max(spread, peak3(max(max(a, b), max(c, d)) - min(min(a, b), min(c, d))));
        ends[i] = lerp(lerp(a, b, f.x), lerp(c, d, f.x), f.y);
        chroma = max(chroma, peak3(abs(ends[i] - ends[i].gbr)));
    }

    float3 lo = here;
    float3 hi = here;
    int2 last = int2(size) - int2(1, 1);
    [unroll]
    for (int k = 0; k < 4; ++k) {
        float2 delta = float2(CROSS_OFFSETS[k]);
        float2 other = displacement(uv + delta / float2(mv_size));
        [branch]
        if (!valid_mv(other)) {
            return false;
        }
        weight *= 1.0 - smoothstep(1.0, 3.0, length((other - mv) * size));
        float diff = depth_sep(z, inverse_depth(uv + delta / float2(depth_size)));
        weight *= 1.0 - smoothstep(0.015, 0.045, diff);
        [branch]
        if (weight <= 0.0) {
            return false;
        }
        int2 q = clamp(p + CROSS_OFFSETS[k], int2(0, 0), last);
        float3 tap = real_frame.Load(int3(q, 0)).rgb;
        lo = min(lo, tap);
        hi = max(hi, tap);
    }
    weight *= 1.0 - smoothstep(0.06, 0.14, max(spread, peak3(hi - lo)));
    lo = min(ends[0], ends[1]);
    hi = max(ends[0], ends[1]);
    weight *= 1.0 - smoothstep(0.82, 0.92, max(high, peak3(hi)));
    weight *= 1.0 - smoothstep(0.10, 0.19, chroma);
    weight *= 1.0 - smoothstep(0.10, 0.21, peak3(ends[1] - ends[0]));
    weight *= 1.0 - smoothstep(0.07, 0.16, peak3(abs(here - clamp(here, lo, hi))));
    weight *= 1.0 - smoothstep(0.05, 0.095, peak3(abs(fg.rgb - clamp(fg.rgb, lo, hi))));
    if (weight <= 0.0) {
        return false;
    }

    float mismatch = smoothstep(0.0, 0.12, peak3(abs(fg.rgb - ends[0])));
    float3 limited = min(lerp(ends[0], ends[1], 0.2), ends[1] + 0.05);
    float3 target = lerp(ends[0], limited, mismatch);
    float drop = lerp(0.25, 0.06, smoothstep(0.28, 0.50, peak3(here)));
    float3 change = clamp(target - fg.rgb, float3(-drop, -drop, -drop), float3(0.05, 0.05, 0.05));
    result = fg.rgb + change * (0.78 * weight);
    return true;
}

void ordinary(int2 p, int2 size, float2 uv, float edge, float2 mv, float4 fg, inout float3 result) {
    float high = peak3(fg.rgb);
    if (high <= 0.20) {
        return;
    }
    uint correction = (flags >> 1u) & 3u;
    [branch]
    if (correction != 0u && !inside_uv(uv - mv)) {
        float travel = length(mv * float2(size) * 0.5);
        float2 probe = uv + mv * 0.5;
        [branch]
        if (travel > 12.0 && travel < 96.0 && inside_uv(probe)) {
            float z = inverse_depth(uv);
            float near_z = inverse_depth(probe);
            float3 here_cache = float3(0.0, 0.0, 0.0);
            bool have_here = false;
            float2 probe_mv_cache = float2(0.0, 0.0);
            bool have_probe_mv = false;
            [branch]
            if (z > 0.0 && near_z > z) {
                if (limit_border_leak(
                    p, uv, float2(size), fg, mv, probe, travel, z, near_z,
                    here_cache, have_here, probe_mv_cache, have_probe_mv, result
                )) {
                    return;
                }
            }
            if (road_seam(
                p, uv, float2(size), fg, mv, probe, travel, z, near_z,
                here_cache, have_here, probe_mv_cache, have_probe_mv, result
            )) {
                return;
            }
        }
    }

    float mv_len = length(mv);
    float speed = smoothstep(0.006, 0.045, mv_len);
    float band = smoothstep(lerp(0.88, 0.56, speed), 1.0, edge);
    [branch]
    if (speed * band <= 0.0) {
        return;
    }

    float2 at = uv - mv * 0.5;
    [branch]
    if (!inside_uv(at)) {
        return;
    }
    float2 refined = displacement(at);
    [branch]
    if (!valid_mv(refined)) {
        return;
    }
    float disagreement = length(refined - mv) / max(mv_len, 1e-5);
    float confidence = 1.0 - smoothstep(0.12, 0.45, disagreement);
    [branch]
    if (confidence <= 0.0) {
        return;
    }
    int2 q = int2(floor((uv - refined * 0.5) * float2(size)));
    [branch]
    if (q.x < 1 || q.y < 1 || q.x >= size.x - 1 || q.y >= size.y - 1) {
        return;
    }

    float3 reference = real_frame.Load(int3(q, 0)).rgb;
    float supported = peak3(reference);
    [branch]
    if (high - supported <= 0.10) {
        return;
    }
    static const int2 NEIGH4[4] = { int2(-1, 0), int2(1, 0), int2(0, -1), int2(0, 1) };
    static const int2 DIAG4[4]  = { int2(-1, -1), int2(1, -1), int2(-1, 1), int2(1, 1) };
    [unroll]
    for (int n = 0; n < 4; ++n) {
        supported = max(supported, peak3(real_frame.Load(int3(q + NEIGH4[n], 0)).rgb));
    }
    [branch]
    if (high - supported <= 0.10) {
        return;
    }
    [unroll]
    for (int d = 0; d < 4; ++d) {
        supported = max(supported, peak3(real_frame.Load(int3(q + DIAG4[d], 0)).rgb));
    }
    float excess = smoothstep(0.10, 0.38, high - supported);
    float weight = 0.86 * speed * band * confidence * excess * smoothstep(0.20, 0.50, high);
    if (weight <= 0.0) {
        return;
    }
    result = lerp(fg.rgb, min(fg.rgb, reference), weight);
}

float patch_median(int i) {
    float a = border_samples[3 * i];
    float b = border_samples[3 * i + 1];
    float c = border_samples[3 * i + 2];
    return clamp(c, min(a, b), max(a, b));
}

// Single-group pre-pass (`Dispatch(1, 1, 1)`): samples the 18 fixed motion
// anchor taps once per frame, saves raw MV history into the 144-byte ping-pong
// buffer (eliminating the full-resolution `prev_mv` copy and 2.66M redundant
// per-tile MV loads at 4K), and publishes the 6 patch medians + amount.
[numthreads(32, 1, 1)]
void gather_main(uint lane : SV_GroupIndex) {
    uint correction = (flags >> 1u) & 3u;
    if (lane < 18u) {
        uint n = lane / 3u;
        float delta = (float(lane % 3u) - 1.0) * 0.024;
        float2 at = ANCHORS[n] + ((n < 2u) ? float2(delta, 0.0) : float2(0.0, delta));
        int2 lim = int2(mv_size) - int2(1, 1);
        int2 p = clamp(int2(at * float2(mv_size)), int2(0, 0), lim);
        float2 raw_flow = motion.Load(int3(p, 0)).xy;
        cur_history[lane] = raw_flow;
        float2 flow = raw_flow * uv_scale;
        if (!valid_mv(flow)) {
            flow = float2(0.0, 0.0);
        } else if (correction == 2u) {
            float2 prev = prev_history[lane] * old_scale;
            if (valid_mv(prev)) {
                flow = lerp(flow, prev, 0.35);
            }
        }
        border_samples[lane] = (n < 2u) ? -flow.y : (((n % 2u) == 0u) ? flow.x : -flow.x);
    }
    GroupMemoryBarrierWithGroupSync();
    if (lane == 0u) {
        if (correction == 2u) {
            float2 down = float2(patch_median(0), patch_median(1));
            float2 shoulder = float2(patch_median(2), patch_median(3));
            float2 corner = float2(patch_median(4), patch_median(5));
            float expansion = 0.5 * (corner.x + corner.y);
            float amount = smoothstep(0.012, 0.045, 0.5 * (down.x + down.y))
                         * smoothstep(0.008, 0.03, expansion);
            border_state[0] = float4(down.x, down.y, shoulder.x, shoulder.y);
            border_state[1] = float4(corner.x, corner.y, amount, 0.0);
        } else {
            border_state[0] = float4(0.0, 0.0, 0.0, 0.0);
            border_state[1] = float4(0.0, 0.0, 0.0, 0.0);
        }
    }
}

float border_weight(float2 uv, float2 size, out float2 band) {
    band = float2(0.0, 0.0);
    float4 ca = border_state[1];
    float amount = ca.z;
    [branch]
    if (amount <= 0.0) {
        return 0.0;
    }
    float4 ds = border_state[0];
    float2 down = ds.xy;
    float2 shoulder = ds.zw;
    float2 corner = ca.xy;
    float bottom = lerp(down.x, down.y, smoothstep(0.18, 0.82, uv.x));
    float2 sideways = lerp(shoulder, corner, saturate((uv.y - 0.66) / 0.305));
    float2 sides = (0.05 + 0.5 * clamp(sideways, float2(0.0, 0.0), float2(0.32, 0.32)))
                 * smoothstep(0.43, 0.66, uv.y);
    float depth = 0.05 + 0.5 * clamp(bottom, 0.0, 0.32);
    float x = ((uv.x < 0.5) ? sides.x : sides.y) * amount - min(uv.x, 1.0 - uv.x);
    float2 dist = float2(x, amount * depth - (1.0 - uv.y)) * size;
    float feather = max(2.0, size.y * 0.012);
    float join = max(0.0, 1.0 - abs(dist.x - dist.y) / (2.0 * feather));
    float signed_px = max(dist.x, dist.y) + 0.5 * feather * join * join;
    float extent = (dist.x > dist.y)
        ? (amount * ((uv.x < 0.5) ? sides.x : sides.y) * size.x)
        : (amount * depth * size.y);
    float ramp = smoothstep(0.0, feather, extent);
    band = float2(-signed_px, ramp);
    return ramp * smoothstep(-feather, 0.0, signed_px);
}

float3 align_border(float3 fallback, float2 uv, float2 size, float2 band) {
    float inward = band.x;
    float width = 0.10 * size.y;
    [branch]
    if (band.y <= 0.0 || inward <= 0.0 || inward >= width) {
        return fallback;
    }
    float2 mv = displacement(uv);
    [branch]
    if (!valid_mv(mv)) {
        return fallback;
    }
    float half_px = 0.5 * length(mv * size);
    float trust = band.y * smoothstep(3.0, 12.0, half_px);
    trust *= 1.0 - smoothstep(0.54, 0.66, half_px / max(width, 1e-5));
    [branch]
    if (trust <= 0.0) {
        return fallback;
    }
    float phase = smoothstep(0.0, width, inward);
    float2 at = uv - 0.5 * phase * mv;
    [branch]
    if (!inside_uv(at - 0.5 / size) || !inside_uv(at + 0.5 / size)) {
        return fallback;
    }
    float2 flow = displacement(at);
    float z = inverse_depth(uv);
    [branch]
    if (!valid_mv(flow) || z <= 0.0) {
        return fallback;
    }
    trust *= 1.0 - smoothstep(0.08, 0.20, depth_sep(z, inverse_depth(at)));
    trust *= 1.0 - smoothstep(0.12, 0.3, length((mv - flow) * size) / max(2.0 * half_px, 1e-5));
    trust *= 1.0 - smoothstep(0.70, 1.0, inward / max(width, 1e-5));
    [branch]
    if (trust <= 0.0) {
        return fallback;
    }
    float2 pos = clamp(at * size - 0.5, float2(0.0, 0.0), size - 1.0);
    int2 q = min(int2(pos), int2(size) - int2(2, 2));
    float2 f = pos - float2(q);
    float3 c00 = real_frame.Load(int3(q, 0)).rgb;
    float3 c10 = real_frame.Load(int3(q + int2(1, 0), 0)).rgb;
    float3 c01 = real_frame.Load(int3(q + int2(0, 1), 0)).rgb;
    float3 c11 = real_frame.Load(int3(q + int2(1, 1), 0)).rgb;
    float3 c = lerp(lerp(c00, c10, f.x), lerp(c01, c11, f.x), f.y);
    return lerp(fallback, c, trust);
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    int2 size = int2(out_size);
    int2 p = int2(tid.xy);
    if (p.x >= size.x || p.y >= size.y) {
        return;
    }
    uint correction = (flags >> 1u) & 3u;
    float2 fsize = float2(size);
    float2 uv = (float2(p) + 0.5) / fsize;
    float2 ecc = abs(uv * 2.0 - 1.0);
    float edge = max(ecc.x, ecc.y);
    float2 band = float2(0.0, 0.0);
    float hold = 0.0;
    [branch]
    if (correction == 2u && uv.y > 0.43) {
        hold = border_weight(uv, fsize, band);
    }
    bool do_align = (correction == 2u) && (band.y > 0.0) && (band.x > 0.0) && (band.x < 0.10 * fsize.y);
    [branch]
    if (edge <= 0.56 && hold <= 0.0 && !do_align) {
        return;
    }
    float4 fg = midpoint[p];
    float3 result = fg.rgb;
    [branch]
    if (hold < 1.0 && edge > 0.56 && peak3(fg.rgb) > 0.20) {
        float2 mv = displacement(uv);
        [branch]
        if (valid_mv(mv)) {
            ordinary(p, size, uv, edge, mv, fg, result);
        }
    }
    [branch]
    if (hold > 0.0) {
        float3 real = real_frame.Load(int3(p, 0)).rgb;
        result = lerp(result, real, hold);
    }
    [branch]
    if (do_align) {
        result = align_border(result, uv, fsize, band);
    }
    [branch]
    if (any(result != fg.rgb)) {
        midpoint[p] = float4(result, fg.a);
    }
}
"#;

struct Pipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    gather_pso: ID3D12PipelineState,
}

// SAFETY: immutable COM root signature & compute PSOs created once for the host device.
unsafe impl Send for Pipeline {}
// SAFETY: as above.
unsafe impl Sync for Pipeline {}

fn pipeline(device: &ID3D12Device) -> Option<&'static Pipeline> {
    static PIPE: OnceLock<Option<Pipeline>> = OnceLock::new();
    PIPE.get_or_init(|| match make_pipeline(device) {
        Ok(p) => Some(p),
        Err(why) => {
            tracing::warn!(%why, "FSR edge guard: pipeline creation failed, disabled for this run");
            None
        }
    })
    .as_ref()
}

fn make_pipeline(device: &ID3D12Device) -> Result<Pipeline, String> {
    let ranges = [
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 3,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        },
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: 4,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 3,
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
        .map_err(|e| format!("HLSL compile (main): {e}"))?;
    let gather_code = crate::host::compile(SOURCE, windows::core::s!("gather_main"), windows::core::s!("cs_5_1"))
        .map_err(|e| format!("HLSL compile (gather_main): {e}"))?;
    // SAFETY: valid compiled DXBC and live root signature.
    let pso = unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        })
    }
    .map_err(|e| format!("CreateComputePipelineState (main): {e}"))?;
    // SAFETY: valid compiled DXBC and live root signature.
    let gather_pso = unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: gather_code.as_ptr().cast(), BytecodeLength: gather_code.len() },
            ..Default::default()
        })
    }
    .map_err(|e| format!("CreateComputePipelineState (gather_main): {e}"))?;
    Ok(Pipeline { root, pso, gather_pso })
}

fn is_r32_format(format: DXGI_FORMAT) -> bool {
    matches!(format, DXGI_FORMAT_R32_FLOAT | DXGI_FORMAT_R32_UINT | DXGI_FORMAT_R32_SINT)
}

fn check_typed_uav_load(device: &ID3D12Device, format: DXGI_FORMAT) -> bool {
    if !is_r32_format(format) {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
        // SAFETY: plain D3D12_FEATURE_D3D12_OPTIONS query on a live device.
        let opts_ok = unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS,
                (&raw mut options).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS>() as u32,
            )
        }
        .is_ok();
        if !opts_ok || !options.TypedUAVLoadAdditionalFormats.as_bool() {
            return false;
        }
    }
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: format, ..Default::default() };
    // SAFETY: plain D3D12_FEATURE_FORMAT_SUPPORT query on a live device.
    let fmt_ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            (&raw mut support).cast(),
            size_of::<D3D12_FEATURE_DATA_FORMAT_SUPPORT>() as u32,
        )
    }
    .is_ok();
    let required_s2 = D3D12_FORMAT_SUPPORT2_UAV_TYPED_LOAD.0 | D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE.0;
    fmt_ok
        && (support.Support1.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0) != 0
        && (support.Support2.0 & required_s2) == required_s2
}

pub(super) fn supports_typed_uav_load(device: &ID3D12Device, format: DXGI_FORMAT) -> bool {
    static CACHE: Mutex<Vec<(usize, i32, bool)>> = Mutex::new(Vec::new());
    let dev_key = device.as_raw() as usize;
    let fmt_key = format.0;
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, _, supported)) = cache.iter().find(|&&(d, f, _)| d == dev_key && f == fmt_key) {
            return supported;
        }
    }
    let supported = check_typed_uav_load(device, format);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if !cache.iter().any(|&(d, f, _)| d == dev_key && f == fmt_key) {
        cache.push((dev_key, fmt_key, supported));
    }
    supported
}

/// Verifies device typed-UAV load/store support for `format` and compute
/// pipeline availability before [`Pass::ensure`] allocates the descriptor heap.
pub(super) fn check_available(device: &ID3D12Device, format: DXGI_FORMAT) -> Result<(), &'static str> {
    if !supports_typed_uav_load(device, format) {
        return Err("typed UAV load/store unsupported for swap-chain format");
    }
    if pipeline(device).is_none() {
        return Err("compute pipeline unavailable");
    }
    Ok(())
}

/// Resources referenced during an edge-guard dispatch, kept alive until the
/// submitting `Presenting` fence completes.
pub(super) struct Held {
    _heap: ID3D12DescriptorHeap,
    _border_state: ID3D12Resource,
    _history: [ID3D12Resource; 2],
}

/// Result of attempting to record the edge-guard pass on a command list.
pub(super) enum Outcome {
    Ran(Held),
    Skipped,
    Unsupported,
}

const RING_SLOTS: usize = 8;
const VIEWS_PER_SLOT: usize = 7;

fn make_uav_buffer(device: &ID3D12Device, byte_size: u64) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: byte_size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: plain committed default-heap UAV buffer in `COMMON` (implicit
    // promotion to `UNORDERED_ACCESS` and decay back to `COMMON` per list).
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut resource,
        )
    }
    .map_err(|e| format!("CreateCommittedResource ({byte_size}B): {e}"))?;
    let buf = resource.ok_or_else(|| "null UAV buffer".to_owned())?;
    crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, &buf);
    Ok(buf)
}

/// Descriptor ring and tiny 18-sample motion history buffers owned by FSR's `Presenting`.
pub(super) struct Pass {
    heap: ID3D12DescriptorHeap,
    cpu_start: usize,
    gpu_start: u64,
    step: usize,
    slot: usize,
    frame: u64,
    border_state: ID3D12Resource,
    history: [ID3D12Resource; 2],
    history_phase: usize,
    last: Option<(u64, Params)>,
}

// SAFETY: COM descriptor heap & buffers are free-threaded; accessed under `Presenting`'s lock.
unsafe impl Send for Pass {}

impl Pass {
    fn new(device: &ID3D12Device) -> Result<Self, String> {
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
        let border_state = make_uav_buffer(device, 32)?;
        let history = [make_uav_buffer(device, 18 * 8)?, make_uav_buffer(device, 18 * 8)?];
        // SAFETY: plain queries on live device & heap.
        let (step, cpu_start, gpu_start) = unsafe {
            (
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                heap.GetGPUDescriptorHandleForHeapStart().ptr,
            )
        };
        Ok(Self {
            heap,
            cpu_start,
            gpu_start,
            step,
            slot: 0,
            frame: 0,
            border_state,
            history,
            history_phase: 0,
            last: None,
        })
    }

    pub(super) fn ensure<'a>(slot: &'a mut Option<Self>, device: &ID3D12Device) -> Result<&'a mut Self, String> {
        if slot.is_none() {
            *slot = Some(Self::new(device)?);
        }
        slot.as_mut().ok_or_else(|| "edge guard slot empty".to_owned())
    }

    pub(super) fn discard_history(&mut self) {
        self.last = None;
    }

    /// Records the edge-guard compute pass in-place on `midpoint` (which must
    /// already be in `UNORDERED_ACCESS`, with `real_frame`, `depth`, and `vectors`
    /// in `NON_PIXEL_SHADER_RESOURCE`). Returns [`Outcome::Ran`] with resources
    /// to retire on `Presenting`'s fence, [`Outcome::Skipped`] for a transient
    /// skip, or [`Outcome::Unsupported`] when the device/format lacks support.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        midpoint: &ID3D12Resource,
        real_frame: &ID3D12Resource,
        out_format: DXGI_FORMAT,
        depth: &ID3D12Resource,
        depth_srv_fmt: DXGI_FORMAT,
        vectors: &ID3D12Resource,
        mv_format: DXGI_FORMAT,
        mut params: Params,
        adaptive: bool,
        reset: bool,
    ) -> Outcome {
        if reset {
            self.last = None;
            return Outcome::Skipped;
        }
        if !supports_typed_uav_load(device, out_format) {
            self.last = None;
            return Outcome::Unsupported;
        }
        let Some(pipe) = pipeline(device) else {
            self.last = None;
            return Outcome::Unsupported;
        };
        // SAFETY: live D3D12 resources.
        let (depth_desc, mv_desc) = unsafe { (depth.GetDesc(), vectors.GetDesc()) };
        if !is_single_sample_2d(&depth_desc)
            || !is_single_sample_2d(&mv_desc)
            || mv_desc.Format != mv_format
            || params.depth_size[0] == 0
            || params.depth_size[1] == 0
            || params.mv_size[0] == 0
            || params.mv_size[1] == 0
            || u64::from(params.depth_size[0]) > depth_desc.Width
            || params.depth_size[1] > depth_desc.Height
            || u64::from(params.mv_size[0]) > mv_desc.Width
            || params.mv_size[1] > mv_desc.Height
        {
            self.last = None;
            return Outcome::Skipped;
        }

        self.frame = self.frame.wrapping_add(1);
        let cur_frame = self.frame;

        let use_prev = adaptive
            && self.last.is_some_and(|(prev_id, prev_params)| {
                prev_id.checked_add(1) == Some(cur_frame) && params.is_compatible_history(&prev_params)
            });
        if use_prev && let Some((_, prev_params)) = self.last {
            params = params.with_adaptive(prev_params.uv_scale);
        }

        let prev_idx = self.history_phase;
        let cur_idx = 1 - prev_idx;
        let prev_buf = &self.history[prev_idx];
        let cur_buf = &self.history[cur_idx];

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
        let uav_tex_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: out_format,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
        };
        let uav_struct_desc = |num_elements: u32, stride: u32| D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: num_elements,
                    StructureByteStride: stride,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_NONE,
                },
            },
        };
        let words = params.words();
        // SAFETY: live device, open command list, valid descriptors in our ring slot,
        // `midpoint` is in UAV (synchronized with a UAV barrier before `main`),
        // `border_state` and `history` are default-heap UAV buffers (synchronized
        // with UAV barriers around `gather_main`), and all three SRVs are
        // single-sampled 2D textures in `NON_PIXEL_SHADER_RESOURCE`.
        unsafe {
            device.CreateShaderResourceView(real_frame, Some(&srv_desc(out_format)), cpu(0));
            device.CreateShaderResourceView(vectors, Some(&srv_desc(mv_format)), cpu(1));
            device.CreateShaderResourceView(depth, Some(&srv_desc(depth_srv_fmt)), cpu(2));
            device.CreateUnorderedAccessView(midpoint, None, Some(&uav_tex_desc), cpu(3));
            device.CreateUnorderedAccessView(&self.border_state, None, Some(&uav_struct_desc(2, 16)), cpu(4));
            device.CreateUnorderedAccessView(cur_buf, None, Some(&uav_struct_desc(18, 8)), cpu(5));
            device.CreateUnorderedAccessView(prev_buf, None, Some(&uav_struct_desc(18, 8)), cpu(6));

            list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            list.SetComputeRootSignature(&pipe.root);
            list.SetComputeRoot32BitConstants(0, WORDS, words.as_ptr().cast(), 0);
            list.SetComputeRootDescriptorTable(1, gpu);

            if adaptive {
                list.ResourceBarrier(&[
                    crate::host::uav_barrier_for(&self.border_state),
                    crate::host::uav_barrier_for(cur_buf),
                    crate::host::uav_barrier_for(prev_buf),
                ]);
                list.SetPipelineState(&pipe.gather_pso);
                list.Dispatch(1, 1, 1);
                list.ResourceBarrier(&[
                    crate::host::uav_barrier_for(midpoint),
                    crate::host::uav_barrier_for(&self.border_state),
                ]);
            } else {
                list.ResourceBarrier(&[crate::host::uav_barrier_for(midpoint)]);
            }

            list.SetPipelineState(&pipe.pso);
            list.Dispatch(params.out_size[0].div_ceil(8), params.out_size[1].div_ceil(8), 1);
        }
        if adaptive {
            self.history_phase = cur_idx;
            self.last = Some((cur_frame, params));
        } else {
            self.last = None;
        }
        Outcome::Ran(Held {
            _heap: self.heap.clone(),
            _border_state: self.border_state.clone(),
            _history: [self.history[0].clone(), self.history[1].clone()],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tex2d(width: u32, height: u32, format: DXGI_FORMAT) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    #[test]
    fn mode_parses_default_and_overrides() {
        assert_eq!(parse_mode(None), Mode::Adaptive);
        assert_eq!(parse_mode(Some("")), Mode::Adaptive);
        assert_eq!(parse_mode(Some("adaptive")), Mode::Adaptive);
        assert_eq!(parse_mode(Some("2")), Mode::Adaptive);
        assert_eq!(parse_mode(Some("on")), Mode::Adaptive);
        assert_eq!(parse_mode(Some("standard")), Mode::Standard);
        assert_eq!(parse_mode(Some("1")), Mode::Standard);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("off")), Mode::Off);
        assert_eq!(parse_mode(Some("false")), Mode::Off);
    }

    #[test]
    fn params_rejects_hdr_and_invalid_dimensions_and_accepts_sdr() {
        let depth_desc = tex2d(1712, 960, DXGI_FORMAT_R32_TYPELESS);
        let mv_desc = tex2d(1712, 960, DXGI_FORMAT_R16G16_FLOAT);

        assert!(Params::new(
            [2560, 1440],
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            false,
            [1712, 960],
            [1712, 960],
            &depth_desc,
            &mv_desc,
            [-1712.0, -960.0],
            [0.15, 10000.0],
            true,
        )
        .is_none());
        assert!(Params::new(
            [2560, 1440],
            DXGI_FORMAT_R10G10B10A2_UNORM,
            true,
            [1712, 960],
            [1712, 960],
            &depth_desc,
            &mv_desc,
            [-1712.0, -960.0],
            [0.15, 10000.0],
            true,
        )
        .is_none());

        // Rejects non-2D and MSAA depth/MV descriptors.
        let mut msaa_depth = depth_desc;
        msaa_depth.SampleDesc.Count = 4;
        assert!(Params::new(
            [2560, 1440],
            DXGI_FORMAT_R8G8B8A8_UNORM,
            false,
            [1712, 960],
            [1712, 960],
            &msaa_depth,
            &mv_desc,
            [-1712.0, -960.0],
            [10000.0, 0.15],
            true,
        )
        .is_none());
        let mut tex3d_mv = mv_desc;
        tex3d_mv.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        assert!(Params::new(
            [2560, 1440],
            DXGI_FORMAT_R8G8B8A8_UNORM,
            false,
            [1712, 960],
            [1712, 960],
            &depth_desc,
            &tex3d_mv,
            [-1712.0, -960.0],
            [10000.0, 0.15],
            true,
        )
        .is_none());

        // Rejects mv_size exceeding mv_alloc.
        assert!(Params::new(
            [2560, 1440],
            DXGI_FORMAT_R8G8B8A8_UNORM,
            false,
            [1712, 960],
            [1920, 1080],
            &depth_desc,
            &mv_desc,
            [-1920.0, -1080.0],
            [10000.0, 0.15],
            true,
        )
        .is_none());

        let p = Params::new(
            [2560, 1440],
            DXGI_FORMAT_R8G8B8A8_UNORM,
            false,
            [1712, 960],
            [1712, 960],
            &depth_desc,
            &mv_desc,
            [-1712.0, -960.0],
            [10000.0, 0.15],
            true,
        )
        .expect("valid SDR params");
        assert_eq!(p.mv_size, [1712, 960]);
        assert_eq!(p.depth_size, [1712, 960]);
        assert!((p.uv_scale[0] + 1.0).abs() < 1e-6);
        assert!((p.uv_scale[1] + 1.0).abs() < 1e-6);
        assert!((p.near_over_far - (0.15 / 10000.0)).abs() < 1e-8);
        assert_eq!(p.flags, 1 | (1 << 1));

        // Uses explicit mv_size directly for mv_size and uv_scale even when it
        // differs from both render and out_size.
        let mv_upscale = tex2d(2048, 1152, DXGI_FORMAT_R16G16_FLOAT);
        let p_upscale = Params::new(
            [2560, 1440],
            DXGI_FORMAT_R8G8B8A8_UNORM,
            false,
            [1712, 960],
            [1920, 1080],
            &depth_desc,
            &mv_upscale,
            [-1920.0, -1080.0],
            [10000.0, 0.15],
            true,
        )
        .expect("valid SDR params with distinct mv_size");
        assert_eq!(p_upscale.mv_size, [1920, 1080]);
        assert!((p_upscale.uv_scale[0] + 1.0).abs() < 1e-6);
        assert!((p_upscale.uv_scale[1] + 1.0).abs() < 1e-6);

        let p2 = p.with_adaptive(p.uv_scale);
        assert_eq!(p2.flags, 1 | (2 << 1));
        assert!(p2.is_compatible_history(&p));
    }

    #[test]
    fn edge_guard_hlsl_compiles_with_fxc() {
        let code = crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .expect("edge guard main cs_5_1 must compile");
        assert!(!code.is_empty());
        let gather = crate::host::compile(SOURCE, windows::core::s!("gather_main"), windows::core::s!("cs_5_1"))
            .expect("edge guard gather_main cs_5_1 must compile");
        assert!(!gather.is_empty());
    }
}
