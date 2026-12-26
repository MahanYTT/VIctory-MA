//! World-space GPU radiance cache (`VICTORY_LIGHT_CACHE`, opt-in default off,
//! live-toggleable from the overlay menu without restarting).
//!
//! Caches ray-traced diffuse global illumination and rough-reflection hit
//! radiance in a 4-way set-associative spatial hash table (`SLOTS = 524,288`
//! entries) paired with `REGIONS = 16,384` temporal surprise/invalidation
//! regions (plus one global cut/exposure/sunlight slot at index `REGIONS`).
//!
//! Each hit point is quantised at a distance-adaptive cell LOD (`level =
//! clamp(msb(reach), 0, 10)`), folded with the incoming ray octant, hit normal
//! bits, pass kind (GI vs reflection), and optional dynamic object transform
//! hash (`solid_identity`). Cells accumulate exposure-normalised radiance via
//! fixed-point atomic sums (`UNIT = 1024`, capped at `FULL_COUNT = 1023`
//! samples per frame and `BRIGHTEST = 4096` to prevent 32-bit overflow) and
//! store RGB9E5-compatible cached radiance. Once a cell reaches `TRUSTED = 4`
//! samples without doubt or regional invalidation, subsequent lookups
//! probabilistically skip shading (3/4, 7/8, or 15/16 of rays depending on
//! fine vs coarse recall and temporal spread), writing cached RGB9E5 radiance
//! straight into the title's ray buffer and decrementing its material bin.
//!
//! Temporal drift is tracked per cell via one-sided outlier run-length
//! surprise (`UNSURE_BITS = 5` sets `DOUBTED_BIT` to halt skipping;
//! `SURE_BITS = 13` resets the cell and raises a region alarm) and per region
//! via decayed luminance drift plus global exposure/sun-direction cut detection.
//!
//! All six compute passes (`lookup_main`, `reflect_main`, `fill_main`,
//! `learn_main`, `settle_main`, `regions_main`) are pure D3D12 FXC `cs_5_1`
//! HLSL using `ByteAddressBuffer`/`RWByteAddressBuffer` and 2D textures with
//! a single shared root signature (`24` root constants + 30-descriptor table).
//! Pipelines compile asynchronously on `victory-light-cache` so startup and
//! draw recording never hitch; GPU buffers are lazily allocated on first use,
//! auto-cleared after >1 s of inactivity or a live toggle cycle, and retired
//! cleanly via [`release`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::host::{Host, HostList};
use crate::hostmem::Pool;

/// Environment switch enabling the world-space radiance cache at startup.
#[allow(dead_code)]
pub(crate) const SWITCH: &str = "VICTORY_LIGHT_CACHE";

const SLOTS: u32 = 1 << 19; // 524,288
const REGIONS: u32 = 1 << 14; // 16,384
const QUEUE: u32 = 1 << 18; // 262,144
const REFLECTED: u32 = 1 << 17; // 131,072
const REST: Duration = Duration::from_secs(1);
const RAYS_PER_PROBE: u32 = 128;
const MAX_PROBES: u32 = 65_535;
const RECENT: usize = 4;

#[cfg(test)]
const WAYS: u32 = 4;
#[cfg(test)]
const TRUSTED: u32 = 4;
#[cfg(test)]
const EXPIRES: u32 = 120;
#[cfg(test)]
const SAMPLES_MASK: u32 = 0x7f;
#[cfg(test)]
const DOUBTED_BIT: u32 = 0x100;
#[cfg(test)]
const UNLIT: u32 = u32::MAX;
const KIND_GI: u32 = 0;
const KIND_REFLECTED: u32 = 1;

const ROOT_CONSTANTS: u32 = 24;
const SRVS: u32 = 14;
const UAVS: u32 = 16;
const VIEWS: u32 = SRVS + UAVS;
const RING_SLOTS: usize = 16;
const RING_MOST: usize = 512;

const COUNTER_BYTES: u64 = 64;
const INDIRECT_BYTES: u64 = 32;
const READBACK_SLOTS: usize = 4;

const FLAG_HAS_OBJECTS: u32 = 1 << 0;
const FLAG_HAS_RADIANCE: u32 = 1 << 1;
const FLAG_HAS_SPECIAL: u32 = 1 << 2;
const FLAG_HAS_SCREEN: u32 = 1 << 3;
const FLAG_MATERIALS_FROM_UAV: u32 = 1 << 4;
const FLAG_SHADED_FROM_UAV: u32 = 1 << 5;
const FLAG_SERVE_WITHOUT_OBJECTS: u32 = 1 << 6;

const MIN_VIEW_BYTES: u64 = 0x54;
const MIN_VEC3_BYTES: u64 = 12;
const MIN_EXPOSURE_BYTES: u64 = 12;
const MIN_SCREEN_BYTES: u64 = 0x208;

static ENABLED_INIT: OnceLock<()> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);
static SERVING_REFL: AtomicBool = AtomicBool::new(false);
static NEEDS_CLEAR: AtomicBool = AtomicBool::new(false);

static STATS_ACTIVE: AtomicBool = AtomicBool::new(false);
static STATS_FRAME: AtomicU32 = AtomicU32::new(0);
static STATS_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static STATS_GI_LOOKUPS: AtomicU64 = AtomicU64::new(0);
static STATS_REFL_LOOKUPS: AtomicU64 = AtomicU64::new(0);
static STATS_GI_LEARNS: AtomicU64 = AtomicU64::new(0);
static STATS_REFL_LEARNS: AtomicU64 = AtomicU64::new(0);
static STATS_HITS: AtomicU64 = AtomicU64::new(0);
static STATS_SKIPS: AtomicU64 = AtomicU64::new(0);
static STATS_RESETS: AtomicU64 = AtomicU64::new(0);

/// Parses a `VICTORY_LIGHT_CACHE` value (opt-in, default off).
#[allow(dead_code)]
pub(crate) fn parse_enabled(val: Option<&str>) -> bool {
    val.map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|s| matches!(s.as_str(), "1" | "on" | "true" | "yes"))
}

#[cold]
fn init_enabled() {
    ENABLED_INIT.get_or_init(|| {
        let on = parse_enabled(std::env::var(SWITCH).ok().as_deref());
        ENABLED.store(on, Ordering::Relaxed);
        if on {
            tracing::info!("Radiance cache enabled by {SWITCH}");
        }
    });
}

/// Returns whether the world-space GPU radiance cache is enabled
/// (`VICTORY_LIGHT_CACHE`, default off; live-toggleable via [`set_enabled`]).
#[inline]
#[allow(dead_code)]
pub(crate) fn enabled() -> bool {
    if ENABLED_INIT.get().is_none() {
        init_enabled();
    }
    ENABLED.load(Ordering::Relaxed)
}

/// Live-toggles the world-space GPU radiance cache without restarting.
/// Turning it off drops in-flight pending state and schedules a clean GPU
/// cache clear upon the next re-enable.
#[allow(dead_code)]
pub(crate) fn set_enabled(on: bool) {
    init_enabled();
    let prev = ENABLED.swap(on, Ordering::Relaxed);
    if prev != on {
        if !on {
            clear_pending();
            SERVING_REFL.store(false, Ordering::Relaxed);
            STATS_ACTIVE.store(false, Ordering::Relaxed);
            NEEDS_CLEAR.store(true, Ordering::Relaxed);
        }
        tracing::info!(enabled = on, "Radiance cache toggled");
    }
}

/// Ray-tracing compute pass role within the radiance-cache lifecycle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)]
pub(crate) enum Step {
    Traced { binned: bool },
    Reflected { binned: bool },
    Sorted,
    Missed,
    Shaded,
}

/// Classifies a 32-bit FNV-1a RT shader program identifier into its radiance
/// cache step, returning `None` for unrelated compute shaders.
#[allow(dead_code)]
pub(crate) fn step_for_program(program_id: u32) -> Option<Step> {
    match program_id {
        0x49fe_ac3c | 0x7092_fb0d | 0x6214_2fc4 | 0x07a7_2baf => Some(Step::Traced { binned: true }),
        0x0fd6_e973 | 0xebd6_852d | 0xec00_f895 | 0x106b_e9ce => Some(Step::Traced { binned: false }),
        0xf5ac_780e | 0x7530_5ff8 | 0x7aeb_02d1 | 0x8654_95e4 => Some(Step::Reflected { binned: true }),
        0xa550_0c72 | 0xc1c1_0d9b => Some(Step::Reflected { binned: false }),
        0xf00b_97d0 => Some(Step::Sorted),
        0x2622_8b20 => Some(Step::Missed),
        0xea66_71fd => Some(Step::Shaded),
        _ => None,
    }
}

/// Lock-free telemetry snapshot for the F3/F9 performance overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct Stats {
    pub enabled: bool,
    pub active: bool,
    pub ready: bool,
    pub frame: u32,
    pub dispatches: u64,
    pub gi_lookups: u64,
    pub refl_lookups: u64,
    pub gi_learns: u64,
    pub refl_learns: u64,
    pub hits: u64,
    pub skips: u64,
    pub resets: u64,
}

/// Returns a lock-free snapshot of radiance-cache activity and hit/skip counts.
#[allow(dead_code)]
pub(crate) fn stats() -> Stats {
    Stats {
        enabled: enabled(),
        active: STATS_ACTIVE.load(Ordering::Relaxed),
        ready: MADE.is_ready(),
        frame: STATS_FRAME.load(Ordering::Relaxed),
        dispatches: STATS_DISPATCHES.load(Ordering::Relaxed),
        gi_lookups: STATS_GI_LOOKUPS.load(Ordering::Relaxed),
        refl_lookups: STATS_REFL_LOOKUPS.load(Ordering::Relaxed),
        gi_learns: STATS_GI_LEARNS.load(Ordering::Relaxed),
        refl_learns: STATS_REFL_LEARNS.load(Ordering::Relaxed),
        hits: STATS_HITS.load(Ordering::Relaxed),
        skips: STATS_SKIPS.load(Ordering::Relaxed),
        resets: STATS_RESETS.load(Ordering::Relaxed),
    }
}

/// A host D3D12 buffer sub-range bound by the title.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct BufSlice {
    pub resource: ID3D12Resource,
    /// Byte offset from the start of `resource` (4-byte aligned for 32-bit
    /// buffers, 2-byte aligned for 16-bit buffers).
    pub offset: u64,
    /// Valid byte span starting at `offset`.
    pub size: u64,
}

/// A host D3D12 single-sample 2D texture view bound by the title.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct TexView {
    pub resource: ID3D12Resource,
    pub format: DXGI_FORMAT,
    pub width: u32,
    pub height: u32,
}

/// Title bindings captured on [`Step::Traced`].
#[allow(dead_code)]
pub(crate) struct TracedInputs {
    pub probes: BufSlice,
    pub probe_count: u32,
    pub requests: BufSlice,
    pub distances: BufSlice,
    pub materials: BufSlice,
    pub hits: BufSlice,
    pub bins: BufSlice,
    pub bin_count: u32,
    pub view: BufSlice,
    pub world: BufSlice,
    pub exposure: BufSlice,
    pub sun: BufSlice,
    /// Stable identity key for `bins` used to pair [`Step::Sorted`].
    pub bins_key: u64,
    /// Stable identity key for `requests` used to pair [`Step::Shaded`].
    pub requests_key: u64,
}

/// Title bindings captured on [`Step::Reflected`].
#[allow(dead_code)]
pub(crate) struct ReflectedInputs {
    pub layer: u32,
    pub hits: BufSlice,
    pub hit_count: u32,
    pub bins: BufSlice,
    pub bin_count: u32,
    pub special: BufSlice,
    pub special_count: u32,
    pub view: BufSlice,
    pub world: BufSlice,
    pub exposure: BufSlice,
    pub sun: BufSlice,
    pub screen: BufSlice,
    pub rays_tex: TexView,
    pub depths_tex: TexView,
    pub surfaces_tex: TexView,
    pub materials_tex: TexView,
    /// Stable identity key for `bins` used to pair [`Step::Sorted`].
    pub bins_key: u64,
    /// Stable identity key for the global table used to pair [`Step::Missed`].
    pub global_key: u64,
}

/// Title bindings supplied on [`Step::Sorted`].
#[allow(dead_code)]
pub(crate) struct SortedInputs {
    pub bins_key: u64,
    /// Optional GI radiance UAV when already known at sort time so
    /// `lookup_main` can write cached hits directly and skip shading.
    pub radiance: Option<BufSlice>,
    /// Optional 64-byte-per-object transform buffer for dynamic object hashing.
    pub objects: Option<BufSlice>,
    pub object_count: u32,
    /// When true, allow serving hits even if `objects` is not bound (static
    /// world identity only). Defaults to false to avoid stale dynamic objects.
    pub allow_serve_without_objects: bool,
}

/// Title bindings supplied on [`Step::Missed`] (rough reflection fill & learn).
#[allow(dead_code)]
pub(crate) struct MissedInputs {
    pub layer: u32,
    pub global_key: u64,
    pub shaded_tex: TexView,
    pub lit_tex: TexView,
}

/// Title bindings supplied on [`Step::Shaded`] (GI learn, settle & region update).
#[allow(dead_code)]
pub(crate) struct ShadedInputs {
    pub requests_key: u64,
    pub radiance: BufSlice,
    pub objects: Option<BufSlice>,
    pub object_count: u32,
}

/// Per-step host bindings passed from `draw.rs` into [`record_step`].
#[allow(dead_code)]
pub(crate) enum StepBindings {
    Traced(Box<TracedInputs>),
    Reflected(Box<ReflectedInputs>),
    Sorted(SortedInputs),
    Missed(MissedInputs),
    Shaded(ShadedInputs),
}

/// 16-byte-aligned scalar root constants for `cbuffer Params : register(b0)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Params {
    now: u32,
    rays: u32,
    bin_count: u32,
    slot_mask: u32,

    region_mask: u32,
    queue_length: u32,
    touched_length: u32,
    kind: u32,

    serving: u32,
    object_count: u32,
    width: u32,
    height: u32,

    flags: u32,
    srv_rem_a: u32,
    srv_rem_b: u32,
    probes_count: u32,

    radiance_len: u32,
    distances_len: u32,
    materials_len: u32,
    hits_len: u32,

    bins_len: u32,
    special_len: u32,
    requests_len: u32,
    _pad: u32,
}

const _: () = assert!(size_of::<Params>() == (ROOT_CONSTANTS as usize) * 4);
const _: () = assert!(size_of::<Params>().is_multiple_of(16));

impl Params {
    const fn words(self) -> [u32; ROOT_CONSTANTS as usize] {
        [
            self.now,
            self.rays,
            self.bin_count,
            self.slot_mask,
            self.region_mask,
            self.queue_length,
            self.touched_length,
            self.kind,
            self.serving,
            self.object_count,
            self.width,
            self.height,
            self.flags,
            self.srv_rem_a,
            self.srv_rem_b,
            self.probes_count,
            self.radiance_len,
            self.distances_len,
            self.materials_len,
            self.hits_len,
            self.bins_len,
            self.special_len,
            self.requests_len,
            self._pad,
        ]
    }
}

#[inline]
const fn pack_rem_a(rem: [u32; 8]) -> u32 {
    (rem[0] & 0xf)
        | ((rem[1] & 0xf) << 4)
        | ((rem[2] & 0xf) << 8)
        | ((rem[3] & 0xf) << 12)
        | ((rem[4] & 0xf) << 16)
        | ((rem[5] & 0xf) << 20)
        | ((rem[6] & 0xf) << 24)
        | ((rem[7] & 0xf) << 28)
}

#[inline]
const fn pack_rem_b(rem: [u32; 6]) -> u32 {
    (rem[0] & 0xf)
        | ((rem[1] & 0xf) << 4)
        | ((rem[2] & 0xf) << 8)
        | ((rem[3] & 0xf) << 12)
        | ((rem[4] & 0xf) << 16)
        | ((rem[5] & 0xf) << 20)
}

const SOURCE: &str = r#"
cbuffer Params : register(b0) {
    uint now;
    uint rays;
    uint bin_count;
    uint slot_mask;

    uint region_mask;
    uint queue_length;
    uint touched_length;
    uint kind;

    uint serving;
    uint object_count;
    uint width;
    uint height;

    uint flags;
    uint srv_rem_a;
    uint srv_rem_b;
    uint probes_count;

    uint radiance_len;
    uint distances_len;
    uint materials_len;
    uint hits_len;

    uint bins_len;
    uint special_len;
    uint requests_len;
    uint _pad;
};

ByteAddressBuffer t_probes         : register(t0);
ByteAddressBuffer t_requests       : register(t1);
ByteAddressBuffer t_hits           : register(t2);
ByteAddressBuffer t_view           : register(t3);
ByteAddressBuffer t_world          : register(t4);
ByteAddressBuffer t_exposure       : register(t5);
ByteAddressBuffer t_sun            : register(t6);
ByteAddressBuffer t_screen         : register(t7);
ByteAddressBuffer t_objects        : register(t8);
Texture2D<uint>   t_refl_rays      : register(t9);
Texture2D<float>  t_refl_depths    : register(t10);
Texture2D<float4> t_refl_surfaces  : register(t11);
Texture2D<uint>   t_refl_materials : register(t12);
Texture2D<float4> t_refl_shaded    : register(t13);

RWByteAddressBuffer u_slots     : register(u0);
RWByteAddressBuffer u_cells     : register(u1);
RWByteAddressBuffer u_pasts     : register(u2);
RWByteAddressBuffer u_sides     : register(u3);
RWByteAddressBuffer u_sums      : register(u4);
RWByteAddressBuffer u_regions   : register(u5);
RWByteAddressBuffer u_queue     : register(u6);
RWByteAddressBuffer u_touched   : register(u7);
RWByteAddressBuffer u_counters  : register(u8);
RWByteAddressBuffer u_radiance  : register(u9);
RWByteAddressBuffer u_distances : register(u10);
RWByteAddressBuffer u_materials : register(u11);
RWByteAddressBuffer u_bins      : register(u12);
RWByteAddressBuffer u_special   : register(u13);
RWTexture2D<uint>   u_refl_kept : register(u14);
RWTexture2D<float4> u_refl_lit  : register(u15);

static const uint WAYS = 4u;
static const uint TRUSTED = 4u;
static const uint MOST = 64u;
static const uint EXPIRES = 120u;
static const uint FORGOTTEN = 8u * EXPIRES;
static const uint SAMPLES_MASK = 0x7fu;
static const uint DOUBTED_BIT = 0x100u;
static const uint COUNT_MASK = 0xffffu;
static const uint FULL_COUNT = 1023u;
static const uint NEW_BIT = 0x10000u;
static const uint BRIGHT_BIT = 0x20000u;
static const uint KIND_REFLECTED = 1u;
static const uint NONE_MAT = 0xffffu;
static const uint UNLIT = 0xffffffffu;
static const uint SKIP_FILL = 0xfffffffeu;
static const float UNIT = 1024.0;
static const float BRIGHTEST = 4096.0;

static const uint MANY = 512u;
static const uint FAR_FLAG = 0x20000000u;
static const uint SPECIAL_BIT = 0x8000u;
static const uint TRACED_FLAG = 0x40000000u;
static const uint UNTRACED_FLAG = 0x20000000u;
static const uint REFLECT_BINS = 0x4000u;
static const float ROUGH_MIN = 0.25;
static const float MIRRORED_COS = 0.99966;

static const float SURE_BITS = 13.0;
static const float UNSURE_BITS = 5.0;
static const uint REGION_ALARMS = 2u;
static const uint REGION_CALM = 64u;

static const uint FLAG_HAS_OBJECTS           = 1u << 0u;
static const uint FLAG_HAS_RADIANCE          = 1u << 1u;
static const uint FLAG_HAS_SPECIAL           = 1u << 2u;
static const uint FLAG_HAS_SCREEN            = 1u << 3u;
static const uint FLAG_MATERIALS_FROM_UAV    = 1u << 4u;
static const uint FLAG_SHADED_FROM_UAV       = 1u << 5u;
static const uint FLAG_SERVE_WITHOUT_OBJECTS = 1u << 6u;

struct Cell {
    float3 light;
    uint state;
};

struct Past {
    float spread;
    uint rates;
    uint runs;
    float seen;
};

struct Region {
    uint4 sums;
    float3 kept;
    uint changed;
};

struct Learnt {
    uint ray;
    uint region;
    uint2 fine;
    uint2 coarse;
};

groupshared uint gs_mask[2];
groupshared uint gs_pair[4];
groupshared uint gs_base;
groupshared uint gs_cnt[2];
groupshared uint gs_unbroken;
groupshared uint2 gs_size;

uint rem_probes()    { return (srv_rem_a >> 0u) & 0xfu; }
uint rem_requests()  { return (srv_rem_a >> 4u) & 0xfu; }
uint rem_hits()      { return (srv_rem_a >> 8u) & 0xfu; }
uint rem_view()      { return (srv_rem_a >> 12u) & 0xfu; }
uint rem_world()     { return (srv_rem_a >> 16u) & 0xfu; }
uint rem_exposure()  { return (srv_rem_a >> 20u) & 0xfu; }
uint rem_sun()       { return (srv_rem_a >> 24u) & 0xfu; }
uint rem_screen()    { return (srv_rem_a >> 28u) & 0xfu; }

uint rem_objects()   { return (srv_rem_b >> 0u) & 0xfu; }
uint rem_radiance()  { return (srv_rem_b >> 4u) & 0xfu; }
uint rem_distances() { return (srv_rem_b >> 8u) & 0xfu; }
uint rem_materials() { return (srv_rem_b >> 12u) & 0xfu; }
uint rem_bins()      { return (srv_rem_b >> 16u) & 0xfu; }
uint rem_special()   { return (srv_rem_b >> 20u) & 0xfu; }

bool is_finite_f32(float v) {
    return (asuint(v) & 0x7f800000u) != 0x7f800000u;
}

bool2 is_finite_f32_2(float2 v) {
    return (asuint(v) & 0x7f800000u) != 0x7f800000u;
}

bool3 is_finite_f32_3(float3 v) {
    return (asuint(v) & 0x7f800000u) != 0x7f800000u;
}

float load_f32_srv(ByteAddressBuffer buf, uint rem, uint idx) {
    return asfloat(buf.Load(rem + idx * 4u));
}

uint load_u16_uav(RWByteAddressBuffer buf, uint rem, uint idx) {
    uint byte_pos = rem + idx * 2u;
    uint word = buf.Load(byte_pos & ~3u);
    uint shift = (byte_pos & 2u) * 8u;
    return (word >> shift) & 0xffffu;
}

void store_u16_uav(RWByteAddressBuffer buf, uint rem, uint idx, uint val16) {
    uint byte_pos = rem + idx * 2u;
    uint word_byte = byte_pos & ~3u;
    uint shift = (byte_pos & 2u) * 8u;
    uint clear_mask = ~(0xffffu << shift);
    uint set_bits = (val16 & 0xffffu) << shift;
    uint ignored;
    buf.InterlockedAnd(word_byte, clear_mask, ignored);
    buf.InterlockedOr(word_byte, set_bits, ignored);
}

float3 sanitize_rgb(float3 c) {
    bool3 ok = is_finite_f32_3(c);
    float3 safe = float3(ok.x ? c.x : 0.0, ok.y ? c.y : 0.0, ok.z ? c.z : 0.0);
    return max(safe, float3(0.0, 0.0, 0.0));
}

float3 sanitize_light(float3 c) {
    return min(sanitize_rgb(c), float3(65000.0, 65000.0, 65000.0));
}

float safe_exposure_mul() {
    float v = load_f32_srv(t_exposure, rem_exposure(), 1u);
    return (is_finite_f32(v) && v > 1e-6 && v < 1e12) ? v : 1.0;
}

float safe_exposure_inv() {
    float v = load_f32_srv(t_exposure, rem_exposure(), 0u);
    return (is_finite_f32(v) && v > 1e-12 && v < 1e12) ? v : (1.0 / safe_exposure_mul());
}

float3 sunlight_dir() {
    uint r = rem_sun();
    float3 s = float3(
        asfloat(t_sun.Load(r + 0u)),
        asfloat(t_sun.Load(r + 4u)),
        asfloat(t_sun.Load(r + 8u))
    );
    return all(is_finite_f32_3(s)) ? s : float3(0.0, 0.0, 1.0);
}

float3 world_origin() {
    uint r = rem_world();
    float3 w = float3(
        asfloat(t_world.Load(r + 0u)),
        asfloat(t_world.Load(r + 4u)),
        asfloat(t_world.Load(r + 8u))
    );
    return all(is_finite_f32_3(w)) ? w : float3(0.0, 0.0, 0.0);
}

uint2 picture_size() {
    uint2 sz = uint2(width, height);
    [branch]
    if ((flags & FLAG_HAS_SCREEN) != 0u) {
        uint r = rem_screen();
        float sx = asfloat(t_screen.Load(r + 0u));
        float sy = asfloat(t_screen.Load(r + 4u));
        if (is_finite_f32(sx) && is_finite_f32(sy) && sx >= 1.0 && sy >= 1.0 && sx <= 16384.0 && sy <= 16384.0) {
            uint2 from_screen = uint2((uint)sx, (uint)sy);
            sz = (sz.x > 0u && sz.y > 0u) ? min(sz, from_screen) : from_screen;
        }
    }
    return (sz.x > 0u && sz.y <= rays / max(sz.x, 1u)) ? sz : uint2(0u, 0u);
}

Region load_region(uint index) {
    uint off = index * 32u;
    uint4 a = u_regions.Load4(off);
    uint4 b = u_regions.Load4(off + 16u);
    Region reg;
    reg.sums = a;
    reg.kept = float3(asfloat(b.x), asfloat(b.y), asfloat(b.z));
    reg.changed = b.w;
    return reg;
}

void store_region(uint index, Region reg) {
    uint off = index * 32u;
    u_regions.Store4(off, reg.sums);
    u_regions.Store4(off + 16u, uint4(asuint(reg.kept.x), asuint(reg.kept.y), asuint(reg.kept.z), reg.changed));
}

Cell load_cell(uint slot) {
    uint4 raw = u_cells.Load4(slot * 16u);
    Cell c;
    c.light = sanitize_light(float3(asfloat(raw.x), asfloat(raw.y), asfloat(raw.z)));
    c.state = raw.w;
    return c;
}

float3 load_cell_light(uint slot) {
    uint3 raw = u_cells.Load3(slot * 16u);
    return sanitize_light(asfloat(raw));
}

void store_cell(uint slot, Cell c) {
    float3 safe = sanitize_light(c.light);
    u_cells.Store4(slot * 16u, uint4(asuint(safe.x), asuint(safe.y), asuint(safe.z), c.state));
}

Past load_past(uint slot) {
    uint4 raw = u_pasts.Load4(slot * 16u);
    Past p;
    float sp = asfloat(raw.x);
    float sn = asfloat(raw.w);
    p.spread = (is_finite_f32(sp) && sp >= 0.0 && sp <= 16.0) ? sp : 1.0;
    p.rates = raw.y;
    p.runs = raw.z;
    p.seen = (is_finite_f32(sn) && sn >= 0.0 && sn <= 1024.0) ? sn : 0.0;
    return p;
}

void store_past(uint slot, Past p) {
    float sp = is_finite_f32(p.spread) ? clamp(p.spread, 0.0, 16.0) : 1.0;
    float sn = is_finite_f32(p.seen) ? clamp(p.seen, 0.0, 1024.0) : 0.0;
    u_pasts.Store4(slot * 16u, uint4(asuint(sp), p.rates, p.runs, asuint(sn)));
}

bool scene_cut(Region whole) {
    float before = whole.kept.x;
    float after = safe_exposure_mul();
    float3 last_sun = float3(asfloat(whole.sums.x), asfloat(whole.sums.y), asfloat(whole.sums.z));
    float3 moved = sunlight_dir() - last_sun;
    bool exp_jump = is_finite_f32(before) && before > 0.0 && max(before, after) > 2.0 * min(before, after);
    bool sun_jump = whole.sums.w != 0u && all(is_finite_f32_3(last_sun)) && dot(moved, moved) > 2e-5;
    return exp_jump || sun_jump;
}

float3 unpack_light(uint v) {
    float3 m = float3((float)(v & 511u), (float)((v >> 9u) & 511u), (float)((v >> 18u) & 511u));
    return m * exp2((float)(v >> 27u) - 24.0);
}

uint pack_light(float3 light) {
    light = sanitize_light(light);
    float peak = max(max(light.r, light.g), max(light.b, 1.52587890625e-5));
    uint e = (asuint(peak) + 0x07804000u) & 0x7f800000u;
    precise float3 mantissa = light + asfloat(e);
    uint3 m = asuint(mantissa) & 511u;
    return ((e << 4u) + 0x10000000u) | (m.b << 18u) | (m.g << 9u) | m.r;
}

float luma(float3 light) {
    return dot(light, float3(0.2126, 0.7152, 0.0722));
}

float darkness() {
    return 0.002 / safe_exposure_mul();
}

uint4 scramble(uint4 v) {
    v = v * 1664525u + 1013904223u;
    v += v.yzxy * v.wxyz;
    v ^= v >> 16u;
    v += v.yzxy * v.wxyz;
    return v;
}

uint append_workgroup(bool wanted, bool settling, uint gidx) {
    if (gidx < 2u) {
        gs_mask[gidx] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    if (wanted) {
        uint ignored;
        InterlockedOr(gs_mask[gidx >> 5u], 1u << (gidx & 31u), ignored);
    }
    GroupMemoryBarrierWithGroupSync();
    uint lo = gs_mask[0];
    uint hi = gs_mask[1];
    uint lo_count = countbits(lo);
    uint total = lo_count + countbits(hi);
    if (gidx == 0u) {
        uint first = 0u;
        if (total > 0u) {
            uint max_len = settling ? touched_length : queue_length;
            uint count_off = settling ? 28u : 12u;
            uint groups_off = settling ? 16u : 0u;
            u_counters.InterlockedAdd(count_off, total, first);
            if (first < max_len) {
                uint clamped = min(total, max_len - first);
                uint end_idx = first + clamped;
                uint groups_needed = (end_idx + 63u) >> 6u;
                uint dummy;
                u_counters.InterlockedMax(groups_off, groups_needed, dummy);
            }
        }
        gs_base = first;
    }
    GroupMemoryBarrierWithGroupSync();
    uint lane_mask = (1u << (gidx & 31u)) - 1u;
    uint prefix = (gidx < 32u) ? countbits(lo & lane_mask) : (lo_count + countbits(hi & lane_mask));
    return gs_base + prefix;
}

void report_lookup_workgroup(bool hit_cache, bool skipped, uint gidx) {
    if (gidx < 2u) {
        gs_cnt[gidx] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    if (hit_cache) {
        uint ignored;
        InterlockedAdd(gs_cnt[0], 1u, ignored);
    }
    if (skipped) {
        uint ignored;
        InterlockedAdd(gs_cnt[1], 1u, ignored);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gidx == 0u) {
        uint dummy;
        if (gs_cnt[0] != 0u) {
            u_counters.InterlockedAdd(40u, gs_cnt[0], dummy);
        }
        if (gs_cnt[1] != 0u) {
            u_counters.InterlockedAdd(44u, gs_cnt[1], dummy);
        }
    }
}

void vote_workgroup(bool compared, bool apart, uint gidx) {
    if (gidx < 2u) {
        gs_cnt[gidx] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    if (compared) {
        uint ignored;
        InterlockedAdd(gs_cnt[0], 1u, ignored);
    }
    if (apart) {
        uint ignored;
        InterlockedAdd(gs_cnt[1], 1u, ignored);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gidx == 0u) {
        uint dummy;
        if (gs_cnt[0] != 0u) {
            u_counters.InterlockedAdd(32u, gs_cnt[0], dummy);
        }
        if (gs_cnt[1] != 0u) {
            u_counters.InterlockedAdd(36u, gs_cnt[1], dummy);
        }
    }
}

uint begin_unbroken() {
    Region whole = load_region(region_mask + 1u);
    uint result = 0u;
    if (!scene_cut(whole) && now >= whole.changed) {
        result = now - whole.changed;
    }
    return result;
}

float3 unproject(uint2 pixel) {
    uint r = rem_view();
    float2 inv_dim = float2(asfloat(t_view.Load(r + 19u * 4u)), asfloat(t_view.Load(r + 20u * 4u)));
    float2 p = (float2(pixel) + 0.5) * inv_dim * 2.0 - 1.0;
    float3 across = float3(
        asfloat(t_view.Load(r + 4u * 4u)),
        asfloat(t_view.Load(r + 7u * 4u)),
        asfloat(t_view.Load(r + 10u * 4u))
    );
    float3 down = float3(
        asfloat(t_view.Load(r + 5u * 4u)),
        asfloat(t_view.Load(r + 8u * 4u)),
        asfloat(t_view.Load(r + 11u * 4u))
    );
    float3 ahead = float3(
        asfloat(t_view.Load(r + 6u * 4u)),
        asfloat(t_view.Load(r + 9u * 4u)),
        asfloat(t_view.Load(r + 12u * 4u))
    );
    return across * p.x - down * p.y + ahead;
}

bool landed(uint at, out uint3 hit) {
    hit = uint3(0u, 0u, 0u);
    bool ok = false;
    if (at < hits_len) {
        uint off = rem_hits() + at * 12u;
        hit = uint3(t_hits.Load(off), t_hits.Load(off + 4u), t_hits.Load(off + 8u));
        ok = ((int)hit.z < 0) && ((hit.y & 1023u) != 1023u) && ((hit.x & 0x7c00u) != 0x7c00u);
    }
    return ok;
}

float distance_to(uint3 hit) {
    float d = f16tof32(hit.x & 0x7fffu);
    return (is_finite_f32(d) && d >= 0.0) ? d : 0.0;
}

uint solid_identity(uint object_idx) {
    uint base = rem_objects() + object_idx * 64u;
    float3 pos = float3(
        asfloat(t_objects.Load(base + 3u * 4u)),
        asfloat(t_objects.Load(base + 7u * 4u)),
        asfloat(t_objects.Load(base + 11u * 4u))
    );
    float3 dir = float3(
        asfloat(t_objects.Load(base + 0u * 4u)),
        asfloat(t_objects.Load(base + 4u * 4u)),
        asfloat(t_objects.Load(base + 8u * 4u))
    );
    uint id = 0u;
    if (all(is_finite_f32_3(pos)) && all(is_finite_f32_3(dir))) {
        int3 place = (int3)floor((pos - world_origin()) * 4.0);
        int3 facing = (int3)round(dir * 8.0);
        uint pack_face = (uint)(facing.x * 961 + facing.y * 31 + facing.z);
        id = scramble(uint4((uint)place.x, (uint)place.y, (uint)place.z, pack_face)).x;
    }
    return id;
}

uint2 hash_spot(int3 cell, uint surface) {
    uint4 mixed = scramble(uint4((uint)cell.x, (uint)cell.y, (uint)cell.z, surface));
    return uint2(mixed.x & slot_mask & ~(WAYS - 1u), max(mixed.y, 1u));
}

uint known_slot(uint2 spot, uint region, uint unbroken, out uint state) {
    state = 0u;
    uint found_slot = 0xffffffffu;
    uint found_mark = 0u;
    uint base_off = spot.x * 8u;
    uint4 s01 = u_slots.Load4(base_off);
    uint4 s23 = u_slots.Load4(base_off + 16u);
    if (s01.x == spot.y) {
        found_slot = spot.x;
        found_mark = s01.y;
    } else if (s01.z == spot.y) {
        found_slot = spot.x + 1u;
        found_mark = s01.w;
    } else if (s23.x == spot.y) {
        found_slot = spot.x + 2u;
        found_mark = s23.y;
    } else if (s23.z == spot.y) {
        found_slot = spot.x + 3u;
        found_mark = s23.w;
    }
    uint result = 0xffffffffu;
    [branch]
    if (found_slot != 0xffffffffu) {
        uint mark = (region << 16u) | (now & 0xffffu);
        if (found_mark != mark) {
            u_slots.Store(found_slot * 8u + 4u, mark);
        }
        state = u_cells.Load(found_slot * 16u + 12u);
        uint age = (now - (state >> 16u)) & 0xffffu;
        uint reg_changed = u_regions.Load(region * 32u + 28u);
        uint reg_quiet = (now >= reg_changed) ? (now - reg_changed) : 0u;
        uint quiet = min(reg_quiet, unbroken);
        bool trusted = ((state & SAMPLES_MASK) >= TRUSTED) && ((state & DOUBTED_BIT) == 0u);
        if (trusted && age <= EXPIRES && age < quiet) {
            result = found_slot;
        }
    }
    return result;
}

// Lightweight LRU mark refresh for coarse slots without touching u_cells or u_regions.
void touch_slot(uint2 spot, uint region) {
    uint base_off = spot.x * 8u;
    uint4 s01 = u_slots.Load4(base_off);
    uint4 s23 = u_slots.Load4(base_off + 16u);
    uint found_slot = 0xffffffffu;
    uint found_mark = 0u;
    if (s01.x == spot.y) {
        found_slot = spot.x;
        found_mark = s01.y;
    } else if (s01.z == spot.y) {
        found_slot = spot.x + 1u;
        found_mark = s01.w;
    } else if (s23.x == spot.y) {
        found_slot = spot.x + 2u;
        found_mark = s23.y;
    } else if (s23.z == spot.y) {
        found_slot = spot.x + 3u;
        found_mark = s23.w;
    }
    uint mark = (region << 16u) | (now & 0xffffu);
    if (found_slot != 0xffffffffu && found_mark != mark) {
        u_slots.Store(found_slot * 8u + 4u, mark);
    }
}

uint recall_slot(
    uint3 hit,
    float3 place,
    float3 d,
    float reach,
    bool allow_coarse,
    uint unbroken,
    inout Learnt found,
    out uint turns,
    out bool coarse_checked
) {
    turns = 7u;
    coarse_checked = false;
    float safe_reach = (is_finite_f32(reach) && reach > 0.0) ? min(reach, 65535.0) : 0.0;
    uint reach_u = (uint)safe_reach;
    int msb = (reach_u == 0u) ? 0 : (int)firstbithigh(reach_u);
    int level = clamp(msb, 0, 10);
    float cell_size = exp2((float)level);
    int3 coarse = (int3)floor(place / cell_size);
    int3 fine = (int3)floor(place * 4.0 / cell_size);
    uint object_idx = ((hit.z & FAR_FLAG) != 0u) ? 0xffffffffu : (hit.y >> 17u);
    uint identity = ((flags & FLAG_HAS_OBJECTS) != 0u && object_idx < object_count)
        ? solid_identity(object_idx)
        : 0u;
    uint octant = ((d.x < 0.0) ? 1u : 0u) | ((d.y < 0.0) ? 2u : 0u) | ((d.z < 0.0) ? 4u : 0u);
    uint surface = (uint)level | (octant << 4u) | ((hit.x >> 27u) << 7u) | (kind << 16u);
    int3 coarse_half = coarse >> 1;
    uint region = scramble(uint4((uint)coarse_half.x, (uint)coarse_half.y, (uint)coarse_half.z, (uint)level)).x & region_mask;
    found.region = region;
    found.fine = hash_spot(fine, surface + identity);
    found.coarse = allow_coarse ? hash_spot(coarse, (surface | 0x1000u) + identity) : uint2(0u, 0u);

    uint state = 0u;
    uint result = known_slot(found.fine, region, unbroken, state);
    [branch]
    if (result != 0xffffffffu) {
        float spread = asfloat(u_pasts.Load(result * 16u));
        bool steady = ((state & SAMPLES_MASK) >= 24u) && is_finite_f32(spread) && (spread < 0.35);
        turns = steady ? 15u : 7u;
    } else if ((state & DOUBTED_BIT) == 0u && found.coarse.y != 0u) {
        coarse_checked = true;
        result = known_slot(found.coarse, region, unbroken, state);
        float spread = (result != 0xffffffffu) ? asfloat(u_pasts.Load(result * 16u)) : 1.0;
        bool steady = (result != 0xffffffffu) && ((state & SAMPLES_MASK) >= 24u) && is_finite_f32(spread) && (spread < 0.35);
        turns = steady ? 7u : 3u;
    }
    return result;
}

void enqueue_learnt(uint at, Learnt found, bool coarse_checked) {
    [branch]
    if (at < queue_length) {
        if (!coarse_checked && found.coarse.y != 0u) {
            touch_slot(found.coarse, found.region);
        }
        uint off = at * 32u;
        u_queue.Store4(off, uint4(found.ray, found.region, found.fine.x, found.fine.y));
        u_queue.Store2(off + 16u, found.coarse);
    }
}

bool should_skip(uint ray, uint material, uint many, uint turns) {
    uint who = (many < MANY) ? material : ray;
    return (((scramble(uint4(who, 0u, 0u, 0u)).x >> 16u) + now) & turns) != 0u;
}

void uncount_material(uint material) {
    uint dummy;
    [branch]
    if ((material & SPECIAL_BIT) != 0u) {
        uint bin = material & ~SPECIAL_BIT;
        if ((flags & FLAG_HAS_SPECIAL) != 0u && bin < special_len) {
            u_special.InterlockedAdd(rem_special() + bin * 4u, 0xffffffffu, dummy);
        }
    } else {
        if (material < bins_len) {
            u_bins.InterlockedAdd(rem_bins() + material * 4u, 0xffffffffu, dummy);
        }
    }
}

float3 gi_direction(uint request) {
    float2 uv = float2((float)(request & 8191u), (float)((request >> 13u) & 8191u)) * (2.0 / 8191.0) - 1.0;
    float z = 1.0 - abs(uv.x) - abs(uv.y);
    float r = saturate(1.0 - abs(z));
    float turn = (r > 1e-7) ? (((abs(uv.y) - abs(uv.x)) / r + 1.0) * 0.78539816) : 0.0;
    float2 xy = float2(cos(turn), sin(turn)) * r * sqrt(max(2.0 - r * r, 0.0));
    float3 d = float3(xy, 1.0 - r * r);
    return float3(
        (uv.x < 0.0) ? -d.x : d.x,
        (uv.y < 0.0) ? -d.y : d.y,
        (z < 0.0) ? -d.z : d.z
    );
}

float3 octahedral(uint bits) {
    float2 xy = float2((float)(bits & 4095u), (float)((bits >> 12u) & 4095u)) * (2.0 / 4095.0) - 1.0;
    float3 n = float3(xy, 1.0 - abs(xy.x) - abs(xy.y));
    float fold = max(-n.z, 0.0);
    n.x += ((xy.x >= 0.0) ? -1.0 : 1.0) * fold;
    n.y += ((xy.y >= 0.0) ? -1.0 : 1.0) * fold;
    float len2 = dot(n, n);
    return (len2 > 1e-12) ? (n * rsqrt(len2)) : float3(0.0, 0.0, 1.0);
}

uint pack_bytes3(float3 encoded) {
    uint3 b = (uint3)round(saturate(encoded) * 255.0);
    return b.x | (b.y << 8u) | (b.z << 16u);
}

uint2 traced_pixel(uint2 p) {
    uint2 out_p = p;
    [branch]
    if ((flags & FLAG_HAS_SCREEN) != 0u) {
        uint r = rem_screen();
        float s0 = asfloat(t_screen.Load(r + 0u));
        float s12 = asfloat(t_screen.Load(r + 12u * 4u));
        [branch]
        if (s0 != s12) {
            float2 inv_full = float2(asfloat(t_screen.Load(r + 2u * 4u)), asfloat(t_screen.Load(r + 3u * 4u)));
            float2 surf_dim = float2(s12, asfloat(t_screen.Load(r + 13u * 4u)));
            float2 scale = inv_full * surf_dim;
            uint2 by = all(is_finite_f32_2(scale))
                ? max((uint2)round(max(scale, float2(1.0, 1.0))), uint2(1u, 1u))
                : uint2(1u, 1u);
            uint2 q = p * by;
            uint a = q.y * 1664525u + 1013904223u;
            uint b = (a + q.x) * 1664525u + 1013904223u;
            uint c = b * 1664525u + a;
            b ^= b >> 16u;
            c ^= c >> 16u;
            uint d = c * 1664525u + b;
            uint e = d * 1664525u + c;
            d ^= d >> 16u;
            e ^= e >> 16u;
            uint2 jitter = uint2(t_screen.Load(r + 128u * 4u), t_screen.Load(r + 129u * 4u));
            out_p = q + ((uint2(d, e) + jitter) & 1u);
        }
    }
    return out_p;
}

[numthreads(64, 1, 1)]
void lookup_main(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex) {
    uint ray = gid.x * 128u + gid.y * 64u + gidx;
    if (gidx == 0u) {
        gs_unbroken = begin_unbroken();
    }
    GroupMemoryBarrierWithGroupSync();
    uint unbroken = gs_unbroken;
    Learnt found;
    found.ray = ray;
    found.region = 0u;
    found.fine = uint2(0u, 0u);
    found.coarse = uint2(0u, 0u);
    uint material = NONE_MAT;
    float reach = 0.0;
    uint light = UNLIT;
    bool hit_cache = false;
    bool valid = false;
    bool coarse_checked = false;

    bool has_identity_ok = ((flags & FLAG_HAS_OBJECTS) != 0u) || ((flags & FLAG_SERVE_WITHOUT_OBJECTS) != 0u);
    bool can_serve = (serving != 0u) && ((flags & FLAG_HAS_RADIANCE) != 0u) && has_identity_ok;
    bool in_bounds = (ray < rays)
        && (ray < materials_len)
        && (ray < requests_len)
        && (ray < hits_len)
        && ((ray >> 7u) < probes_count);

    [branch]
    if (in_bounds) {
        material = load_u16_uav(u_materials, rem_materials(), ray);
        uint mat_limit = min(bin_count, min(bins_len, SPECIAL_BIT));
        uint request = t_requests.Load(rem_requests() + ray * 4u);
        uint3 hit;
        [branch]
        if (material < mat_limit && request < TRACED_FLAG && landed(ray, hit)) {
            reach = distance_to(hit);
            float3 d = gi_direction(request);
            uint probe = (ray >> 7u) * 3u;
            uint pr = rem_probes();
            uint xy = t_probes.Load(pr + probe * 4u);
            float probe_depth = asfloat(t_probes.Load(pr + (probe + 1u) * 4u));
            [branch]
            if (is_finite_f32(probe_depth)) {
                float3 from = unproject(uint2(xy & 8191u, (xy >> 13u) & 8191u)) * probe_depth;
                float3 place = from + d * reach - world_origin();
                [branch]
                if (all(is_finite_f32_3(place)) && all(is_finite_f32_3(d))) {
                    uint turns;
                    uint slot = recall_slot(hit, place, d, reach, true, unbroken, found, turns, coarse_checked);
                    hit_cache = (slot != 0xffffffffu);
                    if (can_serve && hit_cache && ray < radiance_len && ray < distances_len) {
                        uint many = u_bins.Load(rem_bins() + material * 4u);
                        if (should_skip(ray, material, many, turns)) {
                            light = pack_light(load_cell_light(slot) * safe_exposure_mul());
                        }
                    }
                    valid = true;
                }
            }
        }
    }

    bool kept = valid && (light != UNLIT);
    uint at = append_workgroup(valid && !kept, false, gidx);
    report_lookup_workgroup(hit_cache, kept, gidx);

    [branch]
    if (kept) {
        u_radiance.Store(rem_radiance() + ray * 4u, light);
        store_u16_uav(u_distances, rem_distances(), ray, f32tof16(reach));
        // NONE_MAT is 0xffffu, so a single InterlockedOr suffices (saves 1 global atomic per ray).
        uint mat_pos = rem_materials() + ray * 2u;
        uint mat_shift = (mat_pos & 2u) * 8u;
        uint mat_ign;
        u_materials.InterlockedOr(mat_pos & ~3u, NONE_MAT << mat_shift, mat_ign);
        uncount_material(material);
    } else if (valid) {
        enqueue_learnt(at, found, coarse_checked);
    }
}

[numthreads(8, 8, 1)]
void reflect_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    uint2 p = tid.xy;
    if (gidx == 0u) {
        gs_size = picture_size();
        gs_unbroken = begin_unbroken();
    }
    GroupMemoryBarrierWithGroupSync();
    uint2 size = gs_size;
    uint unbroken = gs_unbroken;
    bool inside = (p.x < size.x) && (p.y < size.y);
    uint at = p.y * size.x + p.x;

    Learnt found;
    found.ray = at;
    found.region = 0u;
    found.fine = uint2(0u, 0u);
    found.coarse = uint2(0u, 0u);
    uint material = NONE_MAT;
    uint light = UNLIT;
    bool hit_cache = false;
    bool valid = false;
    bool coarse_checked = false;

    bool has_identity_ok = ((flags & FLAG_HAS_OBJECTS) != 0u) || ((flags & FLAG_SERVE_WITHOUT_OBJECTS) != 0u);
    [branch]
    if (inside && at < rays && at < hits_len && at < radiance_len) {
        uint ray_word = t_refl_rays.Load(int3(p, 0));
        [branch]
        if ((int)ray_word < 0 && ray_word != 0xffffffffu && (ray_word & UNTRACED_FLAG) == 0u) {
            material = ((flags & FLAG_MATERIALS_FROM_UAV) != 0u)
                ? u_refl_kept[p]
                : t_refl_materials.Load(int3(p, 0));
            uint bin = material & ~SPECIAL_BIT;
            bool is_special = (material & SPECIAL_BIT) != 0u;
            bool bin_ok = bin < min(bin_count, REFLECT_BINS)
                && (is_special ? ((flags & FLAG_HAS_SPECIAL) != 0u && bin < special_len) : (bin < bins_len));
            uint3 hit;
            [branch]
            if (bin_ok && landed(at, hit)) {
                uint2 q = traced_pixel(p);
                uint sw = 1u;
                uint sh = 1u;
                t_refl_surfaces.GetDimensions(sw, sh);
                uint2 q_clamped = min(q, uint2(max(sw, 1u) - 1u, max(sh, 1u) - 1u));
                float3 seen = unproject(q);
                float seen_len2 = dot(seen, seen);
                float depth_val = t_refl_depths.Load(int3(p, 0));
                [branch]
                if (all(is_finite_f32_3(seen)) && seen_len2 > 1e-12 && is_finite_f32(depth_val)) {
                    float3 facet = octahedral(ray_word & 0xffffffu);
                    float3 d = reflect(seen * rsqrt(seen_len2), facet);
                    float reach = distance_to(hit);
                    float3 from = seen * depth_val;
                    float4 surface = t_refl_surfaces.Load(int3(q_clamped, 0));
                    float3 surf_n = octahedral(pack_bytes3(surface.rgb));
                    bool spread = (surface.a >= ROUGH_MIN) && (dot(surf_n, facet) < MIRRORED_COS);
                    bool allow_coarse = spread && (surface.a >= 0.45 || reach >= 12.0);
                    float3 place = from + d * reach - world_origin();
                    [branch]
                    if (all(is_finite_f32_3(place)) && all(is_finite_f32_3(d))) {
                        uint turns;
                        uint slot = recall_slot(hit, place, d, reach, allow_coarse, unbroken, found, turns, coarse_checked);
                        hit_cache = (slot != 0xffffffffu);
                        if (serving != 0u && has_identity_ok && spread && hit_cache) {
                            uint many = is_special
                                ? u_special.Load(rem_special() + bin * 4u)
                                : u_bins.Load(rem_bins() + bin * 4u);
                            if (should_skip(at, material, many, turns)) {
                                light = pack_light(load_cell_light(slot) * safe_exposure_mul());
                            }
                        }
                        valid = true;
                    }
                }
            }
        }
    }

    bool lit = valid && (light != UNLIT);
    uint queued = append_workgroup(valid && !lit, false, gidx);
    report_lookup_workgroup(hit_cache, lit, gidx);

    [branch]
    if (!inside) {
        return;
    }
    [branch]
    if (at < radiance_len) {
        u_radiance.Store(rem_radiance() + at * 4u, lit ? light : (valid ? UNLIT : SKIP_FILL));
    }
    [branch]
    if (lit) {
        u_refl_kept[p] = NONE_MAT;
        uncount_material(material);
    } else if (valid) {
        enqueue_learnt(queued, found, coarse_checked);
    }
}

[numthreads(8, 8, 1)]
void fill_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    uint2 p = tid.xy;
    if (gidx == 0u) {
        gs_size = picture_size();
    }
    GroupMemoryBarrierWithGroupSync();
    uint2 size = gs_size;
    [branch]
    if (p.x >= size.x || p.y >= size.y) {
        return;
    }
    uint at = p.y * size.x + p.x;
    [branch]
    if (at >= radiance_len) {
        return;
    }
    uint rad_off = rem_radiance() + at * 4u;
    uint light = u_radiance.Load(rad_off);
    [branch]
    if (light == SKIP_FILL) {
        return;
    }
    [branch]
    if (light != UNLIT) {
        u_refl_lit[p] = float4(unpack_light(light), 1.0);
        return;
    }
    float3 c = ((flags & FLAG_SHADED_FROM_UAV) != 0u)
        ? u_refl_lit[p].rgb
        : t_refl_shaded.Load(int3(p, 0)).rgb;
    [branch]
    if (all(is_finite_f32_3(c))) {
        u_radiance.Store(rad_off, pack_light(c));
    }
}

uint claim_slot(uint first, uint key, uint mark, out uint prev_mark) {
    uint found = 0xffffffffu;
    uint spare = 0xffffffffu;
    uint oldest = 3u;
    prev_mark = 0u;
    uint base_off = first * 8u;
    uint4 s01 = u_slots.Load4(base_off);
    uint4 s23 = u_slots.Load4(base_off + 16u);
    uint2 ways[4] = { s01.xy, s01.zw, s23.xy, s23.zw };
    [unroll]
    for (uint way = 0u; way < WAYS; ++way) {
        uint idx = first + way;
        uint2 held = ways[way];
        if (found == 0xffffffffu) {
            if (held.x == key) {
                found = idx;
                prev_mark = held.y;
            } else {
                uint idle = (held.x == 0u) ? 0x10000u : ((now - held.y) & 0xffffu);
                if (idle > oldest) {
                    oldest = idle;
                    spare = idx;
                }
            }
        }
    }
    uint result = found;
    [branch]
    if (result == 0xffffffffu && spare != 0xffffffffu) {
        uint prev_new;
        u_sums.InterlockedOr(spare * 16u + 12u, NEW_BIT, prev_new);
        [branch]
        if ((prev_new & NEW_BIT) != 0u) {
            uint cur_key;
            u_slots.InterlockedOr(spare * 8u, 0u, cur_key);
            if (cur_key == key) {
                result = spare;
                prev_mark = mark;
            }
        } else {
            uint ignored;
            u_slots.InterlockedExchange(spare * 8u, key, ignored);
            u_slots.Store(spare * 8u + 4u, mark);
            result = spare;
            prev_mark = mark;
        }
    }
    return result;
}

uint learn_slot(uint2 spot, uint region, float3 light, bool live) {
    uint settled = 0xffffffffu;
    [branch]
    if (live && spot.y != 0u) {
        uint mark = (region << 16u) | (now & 0xffffu);
        uint prev_mark;
        uint slot = claim_slot(spot.x & slot_mask & ~(WAYS - 1u), spot.y, mark, prev_mark);
        [branch]
        if (slot != 0xffffffffu) {
            uint cur_w = u_sums.Load(slot * 16u + 12u);
            [branch]
            if ((cur_w & COUNT_MASK) < FULL_COUNT) {
                bool bright = max(light.r, max(light.g, light.b)) > BRIGHTEST;
                uint3 bits = uint3(0u, 0u, 0u);
                uint side_delta = 0u;
                if (!bright) {
                    if ((cur_w & NEW_BIT) == 0u) {
                        Cell cell = load_cell(slot);
                        if ((cell.state & SAMPLES_MASK) >= TRUSTED) {
                            float dark = darkness();
                            float ratio = (luma(light) * safe_exposure_inv() + dark) / max(luma(cell.light) + dark, 1e-12);
                            if (ratio < 0.5) {
                                side_delta = 1u;
                            } else if (ratio > 2.0) {
                                side_delta = 0x10000u;
                            }
                        }
                    }
                    bits = (uint3)(light * UNIT + 0.5);
                }

                uint prev_w;
                u_sums.InterlockedAdd(slot * 16u + 12u, 1u, prev_w);
                uint had = prev_w & COUNT_MASK;
                uint dummy;
                [branch]
                if (had + 1u <= FULL_COUNT) {
                    // Only the first sample touching `slot` this frame updates
                    // `u_slots.mark`, avoiding redundant dirty cache-line writes.
                    if (had == 0u && prev_mark != mark) {
                        u_slots.Store(slot * 8u + 4u, mark);
                    }
                    if (bright) {
                        u_sums.InterlockedOr(slot * 16u + 12u, BRIGHT_BIT, dummy);
                    }
                    if (side_delta != 0u) {
                        u_sides.InterlockedAdd(slot * 4u, side_delta, dummy);
                    }
                    if (bits.x != 0u) {
                        u_sums.InterlockedAdd(slot * 16u + 0u, bits.x, dummy);
                    }
                    if (bits.y != 0u) {
                        u_sums.InterlockedAdd(slot * 16u + 4u, bits.y, dummy);
                    }
                    if (bits.z != 0u) {
                        u_sums.InterlockedAdd(slot * 16u + 8u, bits.z, dummy);
                    }
                    if (had == 0u) {
                        settled = slot;
                    }
                } else {
                    u_sums.InterlockedAdd(slot * 16u + 12u, 0xffffffffu, dummy);
                }
            }
        }
    }
    return settled;
}

// Fuses fine + coarse touched-slot enqueues into 1 global atomic & 3 barriers
// (instead of 2 global atomics, 2 InterlockedMaxs, and 6 barriers per group).
void settle_enqueue_pair(uint s_fine, uint s_coarse, uint gidx) {
    if (gidx < 4u) {
        gs_pair[gidx] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();
    uint word = gidx >> 5u;
    uint bit = 1u << (gidx & 31u);
    uint ign;
    if (s_fine != 0xffffffffu) {
        InterlockedOr(gs_pair[word], bit, ign);
    }
    if (s_coarse != 0xffffffffu) {
        InterlockedOr(gs_pair[word + 2u], bit, ign);
    }
    GroupMemoryBarrierWithGroupSync();
    uint f0 = gs_pair[0];
    uint f1 = gs_pair[1];
    uint c0 = gs_pair[2];
    uint c1 = gs_pair[3];
    uint f_lo = countbits(f0);
    uint f_tot = f_lo + countbits(f1);
    uint c_lo = countbits(c0);
    uint c_tot = c_lo + countbits(c1);
    uint total = f_tot + c_tot;
    if (gidx == 0u) {
        uint first = 0u;
        if (total > 0u) {
            u_counters.InterlockedAdd(28u, total, first);
            if (first < touched_length) {
                uint end_idx = first + min(total, touched_length - first);
                u_counters.InterlockedMax(16u, (end_idx + 63u) >> 6u, ign);
            }
        }
        gs_base = first;
    }
    GroupMemoryBarrierWithGroupSync();
    uint lm = (1u << (gidx & 31u)) - 1u;
    if (s_fine != 0xffffffffu) {
        uint at = gs_base + ((gidx < 32u) ? countbits(f0 & lm) : (f_lo + countbits(f1 & lm)));
        if (at < touched_length) {
            u_touched.Store(at * 4u, s_fine);
        }
    }
    if (s_coarse != 0xffffffffu) {
        uint at = gs_base + f_tot + ((gidx < 32u) ? countbits(c0 & lm) : (c_lo + countbits(c1 & lm)));
        if (at < touched_length) {
            u_touched.Store(at * 4u, s_coarse);
        }
    }
}

[numthreads(64, 1, 1)]
void learn_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    uint n = tid.x;
    uint queued_count = min(u_counters.Load(12u), queue_length);
    bool valid = false;
    Learnt found;
    found.ray = 0u;
    found.region = 0u;
    found.fine = uint2(0u, 0u);
    found.coarse = uint2(0u, 0u);
    float3 light = float3(0.0, 0.0, 0.0);

    [branch]
    if (n < queued_count) {
        uint off = n * 32u;
        uint4 a = u_queue.Load4(off);
        uint2 b = u_queue.Load2(off + 16u);
        found.ray = a.x;
        found.region = a.y & region_mask;
        found.fine = a.zw;
        found.coarse = b;
        [branch]
        if (found.ray < radiance_len) {
            uint packed = u_radiance.Load(rem_radiance() + found.ray * 4u);
            bool shaded = (packed != UNLIT && packed != SKIP_FILL);
            if (kind != KIND_REFLECTED) {
                shaded = shaded && (found.ray < distances_len)
                    && (load_u16_uav(u_distances, rem_distances(), found.ray) != 0u);
            }
            [branch]
            if (shaded) {
                light = sanitize_light(unpack_light(packed));
                valid = true;
            }
        }
    }

    uint s_fine = learn_slot(valid ? found.fine : uint2(0u, 0u), valid ? found.region : 0u, light, valid);
    bool do_coarse = valid && (found.coarse.y != 0u);
    uint s_coarse = learn_slot(do_coarse ? found.coarse : uint2(0u, 0u), do_coarse ? found.region : 0u, light, do_coarse);
    settle_enqueue_pair(s_fine, s_coarse, gidx);
}

float compute_surprise(inout Past past, uint sides, uint count) {
    float2 rates = float2((float)(past.rates & 0xffffu), (float)((past.rates >> 16u) & 0xffffu)) / 256.0;
    uint2 runs = uint2(past.runs & 0xffffu, (past.runs >> 16u) & 0xffffu);
    uint2 hits = uint2(sides & 0xffffu, (sides >> 16u) & 0xffffu);
    bool2 unbroken_run = bool2(hits.x >= count, hits.y >= count);
    rates.x += unbroken_run.x ? 0.0 : (float)(runs.x + hits.x);
    rates.y += unbroken_run.y ? 0.0 : (float)(runs.y + hits.y);
    runs.x = unbroken_run.x ? min(runs.x + count, 4095u) : 0u;
    runs.y = unbroken_run.y ? min(runs.y + count, 4095u) : 0u;
    past.seen += (float)count;
    float window = min(1.0, (float)MOST / max(past.seen, 1.0));
    rates *= window;
    past.seen *= window;
    uint2 fixed_rates = (uint2)clamp(rates * 256.0 + 0.5, float2(0.0, 0.0), float2(65535.0, 65535.0));
    past.rates = fixed_rates.x | (fixed_rates.y << 16u);
    past.runs = runs.x | (runs.y << 16u);
    float2 denom = max(past.seen - float2(runs), rates) + 2.0;
    float2 usual = clamp((rates + 1.0) / max(denom, float2(2.0, 2.0)), float2(1e-6, 1e-6), float2(1.0, 1.0));
    float2 bits = float2(runs) * (-log2(usual));
    return max(bits.x, bits.y);
}

[numthreads(64, 1, 1)]
void settle_main(uint3 tid : SV_DispatchThreadID, uint gidx : SV_GroupIndex) {
    uint n = tid.x;
    uint touched_count = min(u_counters.Load(28u), touched_length);
    bool compared = false;
    bool apart = false;

    [branch]
    if (n < touched_count) {
        uint slot = u_touched.Load(n * 4u);
        [branch]
        if (slot <= slot_mask) {
            uint4 sum = u_sums.Load4(slot * 16u);
            u_sums.Store4(slot * 16u, uint4(0u, 0u, 0u, 0u));
            uint count = min(sum.w & COUNT_MASK, FULL_COUNT);
            [branch]
            if (count > 0u) {
                Cell cell = load_cell(slot);
                Past past = load_past(slot);
                uint sides = u_sides.Load(slot * 4u);
                u_sides.Store(slot * 4u, 0u);
                float3 light = sanitize_light((float3(sum.xyz) / (UNIT * (float)count)) * safe_exposure_inv());
                uint region = (u_slots.Load(slot * 8u + 4u) >> 16u) & region_mask;
                uint age = (now - (cell.state >> 16u)) & 0xffffu;
                uint changed = max(
                    u_regions.Load(region * 32u + 28u),
                    u_regions.Load((region_mask + 1u) * 32u + 28u)
                );
                uint since_changed = (now >= changed) ? (now - changed) : 0u;
                if ((sum.w & NEW_BIT) != 0u || age > FORGOTTEN || since_changed <= age) {
                    cell.light = light;
                    cell.state = 0u;
                    past.spread = 1.0;
                    past.rates = 0u;
                    past.runs = 0u;
                    past.seen = 0.0;
                }
                uint samples = cell.state & SAMPLES_MASK;
                uint doubted = 0u;
                float before = luma(cell.light);
                float after = luma(light);
                float scale = safe_exposure_mul();
                float dark = darkness();
                compared = (samples >= TRUSTED);
                float ratio = (max(after, before) + dark) / max(min(after, before) + dark, 1e-12);
                apart = compared && (ratio > 4.0);

                [branch]
                if (compared) {
                    float w_reg = min((float)count, 16.0) * 16.0;
                    uint4 region_delta = uint4(
                        (uint)(min(after * scale, 1024.0) * w_reg),
                        (uint)(min(before * scale, 1024.0) * w_reg),
                        min(count, 16u),
                        1u
                    );
                    float margin = (4.0 * past.spread / sqrt(max((float)count, 1.0)) + 0.2) * before + dark;
                    bool jumped = abs(after - before) > margin;
                    float bits = compute_surprise(past, sides, count);
                    if (jumped) {
                        samples = (ratio > 16.0) ? 0u : 1u;
                    } else if (bits >= SURE_BITS) {
                        samples = 0u;
                        region_delta.w += 0x10000u;
                    } else if (bits >= UNSURE_BITS) {
                        doubted = DOUBTED_BIT;
                    }
                    uint reg_off = region * 32u;
                    uint dummy;
                    if (region_delta.x != 0u) {
                        u_regions.InterlockedAdd(reg_off + 0u, region_delta.x, dummy);
                    }
                    if (region_delta.y != 0u) {
                        u_regions.InterlockedAdd(reg_off + 4u, region_delta.y, dummy);
                    }
                    u_regions.InterlockedAdd(reg_off + 8u, region_delta.z, dummy);
                    u_regions.InterlockedAdd(reg_off + 12u, region_delta.w, dummy);
                }

                if (samples <= 1u) {
                    past.rates = 0u;
                    past.runs = 0u;
                    past.seen = 0.0;
                }
                float away = abs(after - before) / max(max(before, dark), 1e-12);
                float spread_alpha = 1.0 / (float)max(min(samples, 16u), 1u);
                past.spread = (samples == 0u)
                    ? 1.0
                    : lerp(past.spread, min(away * sqrt(max((float)count, 1.0)), 3.9), spread_alpha);
                float blend_w = (float)count / (float)max(samples + count, 1u);
                samples = min(samples + count, MOST);
                cell.light = lerp(cell.light, light, blend_w);
                if ((sum.w & BRIGHT_BIT) != 0u) {
                    samples = 0u;
                }
                cell.state = (now << 16u) | doubted | samples;
                store_cell(slot, cell);
                store_past(slot, past);
            }
        }
    }

    vote_workgroup(compared, apart, gidx);
}

void update_whole_region() {
    uint whole_idx = region_mask + 1u;
    Region whole = load_region(whole_idx);
    uint apart_n = u_counters.Load(36u);
    uint compared_n = u_counters.Load(32u);
    float2 prev_votes = all(is_finite_f32_2(whole.kept.yz)) ? whole.kept.yz : float2(0.0, 0.0);
    float2 votes = prev_votes * 0.5 + float2((float)apart_n, (float)compared_n);
    if (scene_cut(whole) || (votes.y >= 64.0 && votes.x > 0.5 * votes.y)) {
        whole.changed = now;
        votes = float2(0.0, 0.0);
    }
    whole.kept = float3(safe_exposure_mul(), votes.x, votes.y);
    float3 sun = sunlight_dir();
    whole.sums = uint4(asuint(sun.x), asuint(sun.y), asuint(sun.z), 1u);
    store_region(whole_idx, whole);
}

void sweep_slots(uint n) {
    uint num_regions = region_mask + 1u;
    uint num_slots = slot_mask + 1u;
    uint turns = max(num_slots / max(num_regions, 1u), 1u);
    uint slot = (now % turns) * num_regions + n;
    [branch]
    if (slot < num_slots) {
        uint2 held = u_slots.Load2(slot * 8u);
        [branch]
        if (held.x != 0u) {
            uint state = u_cells.Load(slot * 16u + 12u);
            if (((now - held.y) & 0xffffu) > FORGOTTEN) {
                u_slots.Store2(slot * 8u, uint2(0u, 0u));
            } else if ((state & SAMPLES_MASK) != 0u && (((now - (state >> 16u)) & 0xffffu) > FORGOTTEN)) {
                u_cells.Store(slot * 16u + 12u, 0u);
            }
        }
    }
}

[numthreads(64, 1, 1)]
void regions_main(uint3 tid : SV_DispatchThreadID) {
    uint n = tid.x;
    uint num_regions = region_mask + 1u;
    [branch]
    if (n >= num_regions) {
        return;
    }
    [branch]
    if (n == 0u) {
        update_whole_region();
    }
    sweep_slots(n);
    Region reg = load_region(n);
    [branch]
    if (reg.sums.z == 0u && reg.kept.z == 0.0) {
        return;
    }
    float3 prev_kept = all(is_finite_f32_3(reg.kept)) ? reg.kept : float3(0.0, 0.0, 0.0);
    float decay = (prev_kept.z > 16.0) ? 0.75 : 0.97;
    float3 kept = prev_kept * decay + float3((float)reg.sums.x, (float)reg.sums.y, (float)reg.sums.z) * float3(1.0 / 16.0, 1.0 / 16.0, 1.0);
    if (kept.z < 0.5) {
        kept = float3(0.0, 0.0, 0.0);
    }
    float limit = 0.12 + 1.2 / sqrt(max(kept.z, 1.0));
    bool drifted = (kept.z >= 6.0) && (abs(kept.x - kept.y) > limit * max(min(kept.x, kept.y), 0.01 * kept.z));
    uint cells_n = reg.sums.w & 0xffffu;
    bool alarmed = (reg.sums.w >> 16u) >= (REGION_ALARMS + (cells_n + REGION_CALM - 1u) / REGION_CALM);
    if (drifted || alarmed) {
        reg.changed = now;
        kept = float3(0.0, 0.0, 0.0);
    }
    reg.kept = kept;
    reg.sums = uint4(0u, 0u, 0u, 0u);
    store_region(n, reg);
}
"#;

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
        crate::host::root_param_constants(0, ROOT_CONSTANTS),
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

fn dispatch_command_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12CommandSignature> {
    let argument = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: 12,
        NumArgumentDescs: 1,
        pArgumentDescs: &argument,
        NodeMask: 0,
    };
    let mut sig: Option<ID3D12CommandSignature> = None;
    // SAFETY: valid 1-argument Dispatch indirect command signature description; no root arguments.
    unsafe { device.CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut sig)? };
    sig.ok_or_else(windows::core::Error::empty)
}

fn compile_pso(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    entry: windows::core::PCSTR,
    label: &str,
) -> Result<ID3D12PipelineState, String> {
    let code = crate::host::compile(SOURCE, entry, windows::core::s!("cs_5_1"))
        .map_err(|e| format!("{label} HLSL compile: {e}"))?;
    // SAFETY: valid compiled DXBC bytecode and live root signature.
    unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        })
    }
    .map_err(|e| format!("{label} CreateComputePipelineState: {e}"))
}

struct Made {
    root: ID3D12RootSignature,
    dispatch_sig: ID3D12CommandSignature,
    lookup: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    fill: ID3D12PipelineState,
    learn: ID3D12PipelineState,
    settle: ID3D12PipelineState,
    regions: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures, command signatures, and compute PSOs are immutable and free-threaded.
unsafe impl Send for Made {}
// SAFETY: as above.
unsafe impl Sync for Made {}

impl Made {
    fn new(device: &ID3D12Device) -> Result<Self, String> {
        let root = root_signature(device).map_err(|e| format!("root signature: {e}"))?;
        let dispatch_sig = dispatch_command_signature(device).map_err(|e| format!("command signature: {e}"))?;
        let lookup = compile_pso(device, &root, windows::core::s!("lookup_main"), "lookup_main")?;
        let reflect = compile_pso(device, &root, windows::core::s!("reflect_main"), "reflect_main")?;
        let fill = compile_pso(device, &root, windows::core::s!("fill_main"), "fill_main")?;
        let learn = compile_pso(device, &root, windows::core::s!("learn_main"), "learn_main")?;
        let settle = compile_pso(device, &root, windows::core::s!("settle_main"), "settle_main")?;
        let regions = compile_pso(device, &root, windows::core::s!("regions_main"), "regions_main")?;
        Ok(Self { root, dispatch_sig, lookup, reflect, fill, learn, settle, regions })
    }
}

struct Behind<T> {
    asked: AtomicBool,
    made: OnceLock<Result<T, String>>,
}

impl<T: Send + Sync + 'static> Behind<T> {
    const fn new() -> Self {
        Self { asked: AtomicBool::new(false), made: OnceLock::new() }
    }

    fn is_ready(&self) -> bool {
        matches!(self.made.get(), Some(Ok(_)))
    }

    fn get(&'static self, make: impl FnOnce() -> Result<T, String> + Send + 'static) -> Option<&'static Result<T, String>> {
        if let Some(made) = self.made.get() {
            return Some(made);
        }
        if !self.asked.swap(true, Ordering::Relaxed)
            && let Err(e) = std::thread::Builder::new()
                .name("victory-light-cache".into())
                .spawn(move || {
                    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(make));
                    let _ = self.made.set(made.unwrap_or_else(|_| Err("panicked while compiling".to_owned())));
                })
        {
            let _ = self.made.set(Err(format!("could not spawn compile thread: {e}")));
        }
        None
    }
}

static MADE: Behind<Made> = Behind::new();

fn made(device: &ID3D12Device) -> Option<&'static Made> {
    let device = device.clone();
    let entry = MADE.get(move || {
        let res = Made::new(&device);
        match &res {
            Ok(_) => tracing::info!("Radiance cache: 6 cs_5_1 compute pipelines ready"),
            Err(why) => tracing::warn!(reason = %why, "Radiance cache: pipeline compilation failed"),
        }
        res
    });
    match entry {
        Some(Ok(m)) => Some(m),
        _ => None,
    }
}

struct Stream {
    queue: ID3D12Resource,
    length: u32,
    touched: ID3D12Resource,
    counters: ID3D12Resource,
    indirect_args: ID3D12Resource,
}

impl Stream {
    fn new(host: &Host, length: u32) -> Result<Self, String> {
        let alloc = |bytes: u64, what: &str| {
            host.uav_buffer(Pool::RayTracing, bytes)
                .ok_or_else(|| format!("light_cache {what} allocation failed ({bytes} bytes)"))
        };
        Ok(Self {
            queue: alloc(u64::from(length) * 32, "queue")?,
            length,
            touched: alloc(u64::from(SLOTS) * 4, "touched")?,
            counters: alloc(COUNTER_BYTES, "counters")?,
            indirect_args: alloc(INDIRECT_BYTES, "indirect_args")?,
        })
    }

    fn retire(self) {
        crate::host::retire(self.queue);
        crate::host::retire(self.touched);
        crate::host::retire(self.counters);
        crate::host::retire(self.indirect_args);
    }
}

struct ReadbackRing {
    buffer: ID3D12Resource,
    mapped: *const u8,
    tokens: [Arc<()>; READBACK_SLOTS],
    armed: [bool; READBACK_SLOTS],
    next: usize,
}

// SAFETY: `buffer` is a free-threaded D3D12 readback resource and `mapped` is
// persistently mapped for its lifetime; accessed exclusively under `Cache::readback`.
unsafe impl Send for ReadbackRing {}

impl ReadbackRing {
    fn new(host: &Host) -> Option<Self> {
        let buffer = host.read_back_buffer(Pool::RayTracing, COUNTER_BYTES * READBACK_SLOTS as u64)?;
        let mut ptr = std::ptr::null_mut();
        // SAFETY: live readback buffer; kept persistently mapped until retired after GPU completion.
        if unsafe { buffer.Map(0, None, Some(&mut ptr)) }.is_err() || ptr.is_null() {
            crate::host::retire(buffer);
            return None;
        }
        Some(Self {
            buffer,
            mapped: ptr.cast::<u8>(),
            tokens: std::array::from_fn(|_| Arc::new(())),
            armed: [false; READBACK_SLOTS],
            next: 0,
        })
    }

    fn drain(&mut self) {
        let mut total_hits = 0u64;
        let mut total_skips = 0u64;
        for slot in 0..READBACK_SLOTS {
            if !self.armed[slot] || Arc::strong_count(&self.tokens[slot]) != 1 {
                continue;
            }
            std::sync::atomic::fence(Ordering::Acquire);
            let offset = slot * COUNTER_BYTES as usize;
            // SAFETY: `mapped` persistently covers `READBACK_SLOTS * COUNTER_BYTES` bytes and
            // the GPU command list writing this slot has finished (`strong_count == 1`).
            let (hits, skips) = unsafe {
                let base = self.mapped.add(offset);
                (
                    base.add(40).cast::<u32>().read_unaligned(),
                    base.add(44).cast::<u32>().read_unaligned(),
                )
            };
            total_hits += u64::from(hits);
            total_skips += u64::from(skips);
            self.armed[slot] = false;
        }
        if total_hits != 0 {
            STATS_HITS.fetch_add(total_hits, Ordering::Relaxed);
        }
        if total_skips != 0 {
            STATS_SKIPS.fetch_add(total_skips, Ordering::Relaxed);
        }
    }

    fn record_copy(&mut self, list: &HostList, counters_in_copy_src: &ID3D12Resource) {
        self.drain();
        let chosen = (0..READBACK_SLOTS)
            .map(|i| (self.next + i) % READBACK_SLOTS)
            .find(|&s| !self.armed[s] && Arc::strong_count(&self.tokens[s]) == 1);
        let Some(slot) = chosen else { return };
        self.next = (slot + 1) % READBACK_SLOTS;
        self.armed[slot] = true;
        let token = self.tokens[slot].clone();
        list.keep(&self.buffer);
        list.hold(Box::new(token));
        // SAFETY: open list; `counters_in_copy_src` is in `COPY_SOURCE` and `self.buffer` is in `COPY_DEST`.
        unsafe {
            list.list.CopyBufferRegion(
                &self.buffer,
                slot as u64 * COUNTER_BYTES,
                counters_in_copy_src,
                0,
                COUNTER_BYTES,
            );
        }
    }

    fn retire(self) {
        crate::host::retire(self.buffer);
    }
}

struct Cache {
    slots: ID3D12Resource,
    cells: ID3D12Resource,
    pasts: ID3D12Resource,
    sides: ID3D12Resource,
    sums: ID3D12Resource,
    regions: ID3D12Resource,
    gi: Stream,
    refl: Stream,
    counters_init: ID3D12Resource,
    clear_cpu_heap: ID3D12DescriptorHeap,
    clear_gpu_heap: ID3D12DescriptorHeap,
    clear_step: usize,
    clear_cpu_start: usize,
    clear_gpu_start: u64,
    now: AtomicU32,
    last: Mutex<Instant>,
    lit: Mutex<Option<(u64, ID3D12Resource)>>,
    readback: Mutex<Option<ReadbackRing>>,
}

// SAFETY: D3D12 resources and descriptor heaps are free-threaded; mutable state is guarded by `Mutex`/atomics.
unsafe impl Send for Cache {}
// SAFETY: as above.
unsafe impl Sync for Cache {}

impl Cache {
    fn new(host: &Host) -> Result<Self, String> {
        let card = |count: u32, stride: u64, what: &str| {
            let bytes = u64::from(count) * stride;
            host.uav_buffer(Pool::RayTracing, bytes)
                .ok_or_else(|| format!("light_cache {what} allocation failed ({bytes} bytes)"))
        };
        let slots = card(SLOTS, 8, "slots")?;
        let cells = card(SLOTS, 16, "cells")?;
        let pasts = card(SLOTS, 16, "pasts")?;
        let sides = card(SLOTS, 4, "sides")?;
        let sums = card(SLOTS, 16, "sums")?;
        let regions = card(REGIONS + 1, 32, "regions")?;
        let gi = Stream::new(host, QUEUE)?;
        let refl = Stream::new(host, REFLECTED)?;

        let (counters_init, mapped) = host
            .upload_buffer(Pool::RayTracing, COUNTER_BYTES)
            .ok_or_else(|| "light_cache counters_init upload buffer allocation failed".to_owned())?;
        let initial: [u32; 16] = [0, 1, 1, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        // SAFETY: `mapped` points to `COUNTER_BYTES` (64) bytes of writable upload memory.
        unsafe {
            std::ptr::copy_nonoverlapping(initial.as_ptr().cast::<u8>(), mapped, size_of_val(&initial));
        }

        // Non-shader-visible CPU heap + shader-visible GPU heap for `ClearUnorderedAccessViewUint`.
        // SAFETY: plain descriptor heap creation for 6 typed `R32_UINT` clear UAVs.
        let clear_cpu_heap: ID3D12DescriptorHeap = unsafe {
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 6,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                ..Default::default()
            })
        }
        .map_err(|e| format!("clear_cpu_heap: {e}"))?;
        // SAFETY: plain shader-visible descriptor heap creation for 6 clear UAVs.
        let clear_gpu_heap: ID3D12DescriptorHeap = unsafe {
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 6,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
        }
        .map_err(|e| format!("clear_gpu_heap: {e}"))?;

        // SAFETY: live device and descriptor heaps.
        let (clear_step, clear_cpu_start, clear_gpu_cpu_start, clear_gpu_start) = unsafe {
            (
                host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
                clear_cpu_heap.GetCPUDescriptorHandleForHeapStart().ptr,
                clear_gpu_heap.GetCPUDescriptorHandleForHeapStart().ptr,
                clear_gpu_heap.GetGPUDescriptorHandleForHeapStart().ptr,
            )
        };

        let clear_list: [(&ID3D12Resource, u32); 6] = [
            (&slots, SLOTS * 2),
            (&cells, SLOTS * 4),
            (&pasts, SLOTS * 4),
            (&sides, SLOTS),
            (&sums, SLOTS * 4),
            (&regions, (REGIONS + 1) * 8),
        ];
        for (i, (res, dwords)) in clear_list.iter().enumerate() {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_UINT,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: *dwords,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_NONE,
                    },
                },
            };
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: clear_cpu_start + i * clear_step };
            let gpu_cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: clear_gpu_cpu_start + i * clear_step };
            // SAFETY: live buffers and descriptor slots matching each buffer's exact dword length.
            unsafe {
                host.device.CreateUnorderedAccessView(*res, None::<&ID3D12Resource>, Some(&desc), cpu);
                host.device.CreateUnorderedAccessView(*res, None::<&ID3D12Resource>, Some(&desc), gpu_cpu);
            }
        }

        let readback = ReadbackRing::new(host);

        Ok(Self {
            slots,
            cells,
            pasts,
            sides,
            sums,
            regions,
            gi,
            refl,
            counters_init,
            clear_cpu_heap,
            clear_gpu_heap,
            clear_step,
            clear_cpu_start,
            clear_gpu_start,
            now: AtomicU32::new(0),
            last: Mutex::new(Instant::now()),
            lit: Mutex::new(None),
            readback: Mutex::new(readback),
        })
    }

    fn clear_targets(&self) -> [&ID3D12Resource; 6] {
        [&self.slots, &self.cells, &self.pasts, &self.sides, &self.sums, &self.regions]
    }

    fn clear(&self, list: &HostList) {
        let targets = self.clear_targets();
        list.keep(&self.clear_gpu_heap);
        list.keep(&self.clear_cpu_heap);
        for res in targets {
            list.keep(res);
        }
        let zeros = [0u32; 4];
        // SAFETY: open command list; shader-visible heap is bound before `ClearUnorderedAccessViewUint`,
        // CPU handles belong to the non-shader-visible heap, and all 6 buffers implicitly promote from
        // `COMMON` to `UNORDERED_ACCESS`.
        unsafe {
            list.list.SetDescriptorHeaps(&[Some(self.clear_gpu_heap.clone())]);
            for (i, res) in targets.iter().enumerate() {
                let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: self.clear_gpu_start + (i * self.clear_step) as u64,
                };
                let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: self.clear_cpu_start + i * self.clear_step,
                };
                list.list.ClearUnorderedAccessViewUint(gpu, cpu, *res, &zeros, &[]);
            }
            let barriers = targets.map(crate::host::uav_barrier_for);
            list.list.ResourceBarrier(&barriers);
        }
        STATS_RESETS.fetch_add(1, Ordering::Relaxed);
    }

    fn reset_stream_counters(&self, list: &HostList, stream: &Stream) {
        list.keep(&stream.counters);
        list.keep(&self.counters_init);
        // SAFETY: `stream.counters` rests in `COMMON` between steps; transition to `COPY_DEST`,
        // copy the 64-byte initial counter template, then transition to `UNORDERED_ACCESS`.
        unsafe {
            list.list.ResourceBarrier(&[crate::host::transition(
                &stream.counters,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list.list.CopyBufferRegion(&stream.counters, 0, &self.counters_init, 0, COUNTER_BYTES);
            list.list.ResourceBarrier(&[crate::host::transition(
                &stream.counters,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
    }

    fn lit_buffer(&self, host: &Host, bytes: u64) -> Option<ID3D12Resource> {
        let wanted = bytes.max(4);
        let mut guard = held(&self.lit);
        if let Some((cap, res)) = guard.as_ref()
            && *cap >= wanted
        {
            return Some(res.clone());
        }
        let fresh = host.uav_buffer(Pool::RayTracing, wanted)?;
        let old = guard.replace((wanted, fresh.clone()));
        drop(guard);
        if let Some((_, prev)) = old {
            crate::host::retire(prev);
        }
        Some(fresh)
    }

    fn drain_telemetry(&self) {
        if let Some(rb) = held(&self.readback).as_mut() {
            rb.drain();
        }
    }

    fn finish_lookup_counters(&self, list: &HostList, stream: &Stream) {
        let mut rb_guard = held(&self.readback);
        if let Some(rb) = rb_guard.as_mut() {
            // SAFETY: `stream.counters` is in `UNORDERED_ACCESS`; copy 64 bytes of telemetry
            // to a free readback slot and return `stream.counters` to `COMMON`.
            unsafe {
                list.list.ResourceBarrier(&[crate::host::transition(
                    &stream.counters,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
            }
            rb.record_copy(list, &stream.counters);
            // SAFETY: return `stream.counters` from `COPY_SOURCE` back to `COMMON`.
            unsafe {
                list.list.ResourceBarrier(&[crate::host::transition(
                    &stream.counters,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
        } else {
            // SAFETY: return `stream.counters` from `UNORDERED_ACCESS` back to `COMMON`.
            unsafe {
                list.list.ResourceBarrier(&[crate::host::transition(
                    &stream.counters,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
        }
    }

    fn keep_persistent(&self, list: &HostList, stream: &Stream) {
        for res in self.clear_targets() {
            list.keep(res);
        }
        list.keep(&stream.queue);
        list.keep(&stream.touched);
        list.keep(&stream.counters);
        list.keep(&stream.indirect_args);
    }

    fn retire(self) {
        crate::host::retire(self.slots);
        crate::host::retire(self.cells);
        crate::host::retire(self.pasts);
        crate::host::retire(self.sides);
        crate::host::retire(self.sums);
        crate::host::retire(self.regions);
        self.gi.retire();
        self.refl.retire();
        crate::host::retire(self.counters_init);
        crate::host::retire(self.clear_cpu_heap);
        crate::host::retire(self.clear_gpu_heap);
        if let Some((_, lit)) = held(&self.lit).take() {
            crate::host::retire(lit);
        }
        if let Some(rb) = held(&self.readback).take() {
            rb.retire();
        }
    }
}

static CACHE: Mutex<Option<Arc<Cache>>> = Mutex::new(None);
static CACHE_FAILED: AtomicBool = AtomicBool::new(false);

fn cache_get(host: &Host) -> Option<Arc<Cache>> {
    if CACHE_FAILED.load(Ordering::Relaxed) {
        return None;
    }
    let mut slot = held(&CACHE);
    if let Some(existing) = slot.as_ref() {
        return Some(existing.clone());
    }
    match Cache::new(host) {
        Ok(fresh) => {
            let arc = Arc::new(fresh);
            *slot = Some(arc.clone());
            Some(arc)
        }
        Err(why) => {
            CACHE_FAILED.store(true, Ordering::Relaxed);
            tracing::warn!(reason = %why, "Radiance cache unavailable");
            None
        }
    }
}

struct Ring {
    heap: ID3D12DescriptorHeap,
    tokens: Vec<Arc<()>>,
    next: usize,
}

impl Ring {
    fn new(heap: ID3D12DescriptorHeap, slots: usize) -> Self {
        Self { heap, tokens: (0..slots).map(|_| Arc::new(())).collect(), next: 0 }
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

// SAFETY: D3D12 descriptor heaps are free-threaded; accessed exclusively under `RING`.
unsafe impl Send for HeldRing {}

static RING: Mutex<HeldRing> = Mutex::new(HeldRing(None));

fn view_heap(device: &ID3D12Device, descriptors: u32) -> windows::core::Result<ID3D12DescriptorHeap> {
    // SAFETY: plain shader-visible CBV/SRV/UAV descriptor heap creation.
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
    let mut ring = held(&RING);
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

#[derive(Clone, Copy)]
struct AlignedRaw {
    first_element: u64,
    num_elements: u32,
    rem_bytes: u32,
}

fn align_raw_slice(slice: &BufSlice, min_bytes: u64, align_bytes: u64, need_uav: bool) -> Option<AlignedRaw> {
    if slice.size < min_bytes || !slice.offset.is_multiple_of(align_bytes) {
        return None;
    }
    // SAFETY: live D3D12 resource.
    let desc = unsafe { slice.resource.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER {
        return None;
    }
    if need_uav && !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
        return None;
    }
    let end = slice.offset.checked_add(slice.size)?;
    if end > desc.Width {
        return None;
    }
    // D3D12 requires raw buffer FirstElement to be 16-byte aligned (4 dwords).
    let base = slice.offset & !15;
    let rem_bytes = (slice.offset - base) as u32;
    let span_bytes = (slice.size + u64::from(rem_bytes)).div_ceil(4) * 4;
    let max_bytes = (desc.Width - base) & !3;
    let view_bytes = span_bytes.min(max_bytes);
    let num_elements = u32::try_from(view_bytes / 4).ok().filter(|&n| n > 0)?;
    Some(AlignedRaw { first_element: base / 4, num_elements, rem_bytes })
}

fn is_typeless_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_UNKNOWN
            | DXGI_FORMAT_R32G32B32A32_TYPELESS
            | DXGI_FORMAT_R32G32B32_TYPELESS
            | DXGI_FORMAT_R16G16B16A16_TYPELESS
            | DXGI_FORMAT_R32G32_TYPELESS
            | DXGI_FORMAT_R32G8X24_TYPELESS
            | DXGI_FORMAT_R10G10B10A2_TYPELESS
            | DXGI_FORMAT_R8G8B8A8_TYPELESS
            | DXGI_FORMAT_R16G16_TYPELESS
            | DXGI_FORMAT_R32_TYPELESS
            | DXGI_FORMAT_R24G8_TYPELESS
            | DXGI_FORMAT_R8G8_TYPELESS
            | DXGI_FORMAT_R16_TYPELESS
            | DXGI_FORMAT_R8_TYPELESS
            | DXGI_FORMAT_B8G8R8A8_TYPELESS
            | DXGI_FORMAT_B8G8R8X8_TYPELESS
    )
}

fn valid_tex2d(tex: &TexView, need_srv: bool, need_uav: bool) -> bool {
    if tex.width == 0 || tex.height == 0 || is_typeless_format(tex.format) {
        return false;
    }
    // SAFETY: live D3D12 resource.
    let desc = unsafe { tex.resource.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.SampleDesc.Count != 1
        || desc.DepthOrArraySize == 0
        || u64::from(tex.width) > desc.Width
        || tex.height > desc.Height
    {
        return false;
    }
    if need_srv && desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE) {
        return false;
    }
    if need_uav && !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
        return false;
    }
    true
}

fn check_typed_uav_load(device: &ID3D12Device, format: DXGI_FORMAT) -> bool {
    let is_r32 = matches!(format, DXGI_FORMAT_R32_FLOAT | DXGI_FORMAT_R32_UINT | DXGI_FORMAT_R32_SINT);
    if !is_r32 {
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

fn supports_typed_uav_load(device: &ID3D12Device, format: DXGI_FORMAT) -> bool {
    static CACHE: Mutex<Vec<(usize, i32, bool)>> = Mutex::new(Vec::new());
    let dev_key = device.as_raw() as usize;
    let fmt_key = format.0;
    {
        let cache = held(&CACHE);
        if let Some(&(_, _, ok)) = cache.iter().find(|&&(d, f, _)| d == dev_key && f == fmt_key) {
            return ok;
        }
    }
    let ok = check_typed_uav_load(device, format);
    let mut cache = held(&CACHE);
    if !cache.iter().any(|&(d, f, _)| d == dev_key && f == fmt_key) {
        cache.push((dev_key, fmt_key, ok));
    }
    ok
}

struct Table {
    device: ID3D12Device,
    heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
}

impl Table {
    fn new(list: &HostList, device: &ID3D12Device) -> windows::core::Result<Self> {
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
        Ok(Self {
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

    fn null_raw_srv(&self, reg: u32) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 0,
                    NumElements: 0,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: descriptor written into a private ring slot not referenced by in-flight GPU work.
        unsafe { self.device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), self.at(reg)) };
    }

    fn raw_srv(&self, reg: u32, res: &ID3D12Resource, aligned: &AlignedRaw) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: aligned.first_element,
                    NumElements: aligned.num_elements,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: verified live buffer covering `[first_element..first_element+num_elements]`.
        unsafe { self.device.CreateShaderResourceView(res, Some(&desc), self.at(reg)) };
    }

    fn tex_srv(&self, reg: u32, tex: Option<&TexView>, fallback_fmt: DXGI_FORMAT) {
        let format = tex.map_or(fallback_fmt, |t| t.format);
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        // SAFETY: live 2D texture (or null descriptor) written into private ring slot.
        unsafe { self.device.CreateShaderResourceView(tex.map(|t| &t.resource), Some(&desc), self.at(reg)) };
    }

    fn null_raw_uav(&self, reg: u32) {
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 0,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        // SAFETY: null raw buffer UAV written into private ring slot.
        unsafe {
            self.device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(SRVS + reg),
            );
        }
    }

    fn raw_uav_whole(&self, reg: u32, res: &ID3D12Resource, bytes: u64) {
        let elements = u32::try_from(bytes / 4).unwrap_or(u32::MAX).max(1);
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: elements,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        // SAFETY: live internal UAV buffer covering `bytes`.
        unsafe {
            self.device.CreateUnorderedAccessView(res, None::<&ID3D12Resource>, Some(&desc), self.at(SRVS + reg));
        }
    }

    fn raw_uav(&self, reg: u32, res: &ID3D12Resource, aligned: &AlignedRaw) {
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: aligned.first_element,
                    NumElements: aligned.num_elements,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        // SAFETY: verified live UAV buffer covering `[first_element..first_element+num_elements]`.
        unsafe {
            self.device.CreateUnorderedAccessView(res, None::<&ID3D12Resource>, Some(&desc), self.at(SRVS + reg));
        }
    }

    fn tex_uav(&self, reg: u32, tex: Option<&TexView>, fallback_fmt: DXGI_FORMAT) {
        let format = tex.map_or(fallback_fmt, |t| t.format);
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
        };
        // SAFETY: live 2D UAV texture (or null descriptor) written into private ring slot.
        unsafe {
            self.device.CreateUnorderedAccessView(
                tex.map(|t| &t.resource),
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(SRVS + reg),
            );
        }
    }

    fn init_defaults_and_cache(&self, cache: &Cache, stream: &Stream) {
        for r in 0..9 {
            self.null_raw_srv(r);
        }
        self.tex_srv(9, None, DXGI_FORMAT_R32_UINT);
        self.tex_srv(10, None, DXGI_FORMAT_R32_FLOAT);
        self.tex_srv(11, None, DXGI_FORMAT_R8G8B8A8_UNORM);
        self.tex_srv(12, None, DXGI_FORMAT_R16_UINT);
        self.tex_srv(13, None, DXGI_FORMAT_R16G16B16A16_FLOAT);

        self.raw_uav_whole(0, &cache.slots, u64::from(SLOTS) * 8);
        self.raw_uav_whole(1, &cache.cells, u64::from(SLOTS) * 16);
        self.raw_uav_whole(2, &cache.pasts, u64::from(SLOTS) * 16);
        self.raw_uav_whole(3, &cache.sides, u64::from(SLOTS) * 4);
        self.raw_uav_whole(4, &cache.sums, u64::from(SLOTS) * 16);
        self.raw_uav_whole(5, &cache.regions, u64::from(REGIONS + 1) * 32);
        self.raw_uav_whole(6, &stream.queue, u64::from(stream.length) * 32);
        self.raw_uav_whole(7, &stream.touched, u64::from(SLOTS) * 4);
        self.raw_uav_whole(8, &stream.counters, COUNTER_BYTES);

        for r in 9..14 {
            self.null_raw_uav(r);
        }
        self.tex_uav(14, None, DXGI_FORMAT_R16_UINT);
        self.tex_uav(15, None, DXGI_FORMAT_R16G16B16A16_FLOAT);
    }
}

struct PendingTraced {
    list_id: u64,
    probes: BufSlice,
    probe_count: u32,
    rays: u32,
    requests: BufSlice,
    distances: BufSlice,
    materials: BufSlice,
    hits: BufSlice,
    bins: BufSlice,
    bin_count: u32,
    view: BufSlice,
    world: BufSlice,
    exposure: BufSlice,
    sun: BufSlice,
    bins_key: u64,
    requests_key: u64,
}

struct PendingReflected {
    list_id: u64,
    hits: BufSlice,
    rays: u32,
    bins: BufSlice,
    bin_count: u32,
    special: BufSlice,
    special_count: u32,
    view: BufSlice,
    world: BufSlice,
    exposure: BufSlice,
    sun: BufSlice,
    screen: BufSlice,
    rays_tex: TexView,
    depths_tex: TexView,
    surfaces_tex: TexView,
    materials_tex: TexView,
    bins_key: u64,
    global_key: u64,
}

struct KeptGi {
    list_id: u64,
    now: u32,
    traced: PendingTraced,
    mirrored: bool,
}

struct PendingMirrored {
    list_id: u64,
    global_key: u64,
    now: u32,
    width: u32,
    height: u32,
    rays: u32,
    lit: ID3D12Resource,
    lit_bytes: u64,
    exposure: BufSlice,
    screen: BufSlice,
    sun: BufSlice,
}

struct Pending {
    traced: Option<PendingTraced>,
    kept: Option<KeptGi>,
    rays: VecDeque<PendingReflected>,
    mirrored: VecDeque<PendingMirrored>,
    last_radiance: Option<(u64, u64, u64)>,
    last_objects: Option<(u64, u64, u32)>,
}

// SAFETY: D3D12 COM resources inside `BufSlice`/`TexView` are free-threaded; accessed only under `PENDING`.
unsafe impl Send for Pending {}

static PENDING: Mutex<Pending> = Mutex::new(Pending {
    traced: None,
    kept: None,
    rays: VecDeque::new(),
    mirrored: VecDeque::new(),
    last_radiance: None,
    last_objects: None,
});

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn clear_pending() {
    let mut p = held(&PENDING);
    p.traced = None;
    p.kept = None;
    p.rays.clear();
    p.mirrored.clear();
    p.last_radiance = None;
    p.last_objects = None;
}

fn keep_recent<T>(queue: &mut VecDeque<T>, entry: T) {
    if queue.len() == RECENT {
        queue.pop_front();
    }
    queue.push_back(entry);
}

fn take_recent<T>(queue: &mut VecDeque<T>, wanted: impl Fn(&T) -> bool) -> Option<T> {
    let at = queue.iter().rposition(wanted)?;
    queue.drain(..=at).next_back()
}

fn capture_traced(list_id: u64, inputs: TracedInputs) -> Option<PendingTraced> {
    if inputs.probe_count == 0 || inputs.probe_count > MAX_PROBES || inputs.bin_count == 0 {
        return None;
    }
    let rays = inputs.probe_count.checked_mul(RAYS_PER_PROBE)?;
    let rays_u64 = u64::from(rays);
    align_raw_slice(&inputs.probes, u64::from(inputs.probe_count) * 12, 4, false)?;
    align_raw_slice(&inputs.requests, rays_u64 * 4, 4, false)?;
    align_raw_slice(&inputs.distances, rays_u64 * 2, 2, true)?;
    align_raw_slice(&inputs.materials, rays_u64 * 2, 2, true)?;
    align_raw_slice(&inputs.hits, rays_u64 * 12, 4, false)?;
    align_raw_slice(&inputs.bins, u64::from(inputs.bin_count) * 4, 4, true)?;
    align_raw_slice(&inputs.view, MIN_VIEW_BYTES, 4, false)?;
    align_raw_slice(&inputs.world, MIN_VEC3_BYTES, 4, false)?;
    align_raw_slice(&inputs.exposure, MIN_EXPOSURE_BYTES, 4, false)?;
    align_raw_slice(&inputs.sun, MIN_VEC3_BYTES, 4, false)?;

    Some(PendingTraced {
        list_id,
        probes: inputs.probes,
        probe_count: inputs.probe_count,
        rays,
        requests: inputs.requests,
        distances: inputs.distances,
        materials: inputs.materials,
        hits: inputs.hits,
        bins: inputs.bins,
        bin_count: inputs.bin_count,
        view: inputs.view,
        world: inputs.world,
        exposure: inputs.exposure,
        sun: inputs.sun,
        bins_key: inputs.bins_key,
        requests_key: inputs.requests_key,
    })
}

fn capture_reflected(list_id: u64, inputs: ReflectedInputs) -> Option<PendingReflected> {
    if inputs.layer != 0 || inputs.hit_count < 3 || inputs.bin_count == 0 || inputs.special_count == 0 {
        return None;
    }
    let w = inputs.rays_tex.width;
    let h = inputs.rays_tex.height;
    if !valid_tex2d(&inputs.rays_tex, true, false)
        || !valid_tex2d(&inputs.depths_tex, true, false)
        || !valid_tex2d(&inputs.surfaces_tex, true, false)
        || !valid_tex2d(&inputs.materials_tex, false, true)
    {
        return None;
    }
    if inputs.depths_tex.width != w
        || inputs.depths_tex.height != h
        || inputs.materials_tex.width != w
        || inputs.materials_tex.height != h
    {
        return None;
    }
    let pixels = w.checked_mul(h)?;
    let rays = (inputs.hit_count / 3).min(pixels);
    if rays == 0 {
        return None;
    }
    align_raw_slice(&inputs.hits, u64::from(rays) * 12, 4, false)?;
    align_raw_slice(&inputs.bins, u64::from(inputs.bin_count) * 4, 4, true)?;
    align_raw_slice(&inputs.special, u64::from(inputs.special_count) * 4, 4, true)?;
    align_raw_slice(&inputs.view, MIN_VIEW_BYTES, 4, false)?;
    align_raw_slice(&inputs.world, MIN_VEC3_BYTES, 4, false)?;
    align_raw_slice(&inputs.exposure, MIN_EXPOSURE_BYTES, 4, false)?;
    align_raw_slice(&inputs.sun, MIN_VEC3_BYTES, 4, false)?;
    align_raw_slice(&inputs.screen, MIN_SCREEN_BYTES, 4, false)?;

    Some(PendingReflected {
        list_id,
        hits: inputs.hits,
        rays,
        bins: inputs.bins,
        bin_count: inputs.bin_count,
        special: inputs.special,
        special_count: inputs.special_count,
        view: inputs.view,
        world: inputs.world,
        exposure: inputs.exposure,
        sun: inputs.sun,
        screen: inputs.screen,
        rays_tex: inputs.rays_tex,
        depths_tex: inputs.depths_tex,
        surfaces_tex: inputs.surfaces_tex,
        materials_tex: inputs.materials_tex,
        bins_key: inputs.bins_key,
        global_key: inputs.global_key,
    })
}

fn dispatch_direct(
    list: &HostList,
    made: &Made,
    pso: &ID3D12PipelineState,
    table: &Table,
    params: Params,
    groups: [u32; 3],
) {
    let words = params.words();
    // SAFETY: open command list, live shader-visible descriptor heap, root signature, and compute PSO.
    unsafe {
        list.list.SetDescriptorHeaps(&[Some(table.heap.clone())]);
        list.list.SetComputeRootSignature(&made.root);
        list.list.SetPipelineState(pso);
        list.list.SetComputeRoot32BitConstants(0, ROOT_CONSTANTS, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table.gpu);
        list.list.Dispatch(groups[0], groups[1], groups[2]);
    }
}

/// Runs `learn_main` and `settle_main` via `ExecuteIndirect` using `stream.indirect_args`
/// so `stream.counters` is never bound simultaneously as `INDIRECT_ARGUMENT` and `UNORDERED_ACCESS`.
/// When `keep_counters_uav` is true, `stream.counters` remains in `UNORDERED_ACCESS` on return
/// (for `regions_main`); otherwise it is transitioned back to `COMMON`.
/// Emits an Enhanced Global Barrier ordering compute UAV writes before
/// subsequent compute UAV and SRV reads without mixing legacy `ResourceBarrier`
/// onto Enhanced-Barrier title textures.
fn emit_compute_global_barrier(list: &HostList) {
    let global = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS | D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
    };
    let group = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_GLOBAL,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &global },
    };
    // SAFETY: open D3D12 GraphicsCommandList7 with valid global barrier descriptor.
    unsafe { list.list7.Barrier(&[group]) };
}

fn run_learn_and_settle(
    list: &HostList,
    cache: &Cache,
    made: &Made,
    stream: &Stream,
    table: &Table,
    params: Params,
    keep_counters_uav: bool,
) {
    let words = params.words();
    // SAFETY: open command list; `stream.counters` and `stream.indirect_args` rest in `COMMON`
    // on entry. Copying the 12-byte dispatch args into `stream.indirect_args` keeps the indirect
    // argument resource completely disjoint from `u_counters` during both indirect dispatches.
    unsafe {
        list.list.ResourceBarrier(&[
            crate::host::transition(
                &stream.counters,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ),
            crate::host::transition(
                &stream.indirect_args,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            ),
        ]);
        list.list.CopyBufferRegion(&stream.indirect_args, 0, &stream.counters, 0, 12);
        list.list.ResourceBarrier(&[
            crate::host::transition(
                &stream.counters,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            ),
            crate::host::transition(
                &stream.indirect_args,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            ),
        ]);

        list.list.SetDescriptorHeaps(&[Some(table.heap.clone())]);
        list.list.SetComputeRootSignature(&made.root);
        list.list.SetPipelineState(&made.learn);
        list.list.SetComputeRoot32BitConstants(0, ROOT_CONSTANTS, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, table.gpu);
        list.list.ExecuteIndirect(&made.dispatch_sig, 1, &stream.indirect_args, 0, None::<&ID3D12Resource>, 0);

        // Order `learn_main` writes before `settle_main` and copy `settleGroups` (offset 16).
        list.list.ResourceBarrier(&[
            crate::host::uav_barrier_for(&cache.slots),
            crate::host::uav_barrier_for(&cache.sums),
            crate::host::uav_barrier_for(&cache.sides),
            crate::host::uav_barrier_for(&stream.touched),
            crate::host::transition(
                &stream.counters,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ),
            crate::host::transition(
                &stream.indirect_args,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                D3D12_RESOURCE_STATE_COPY_DEST,
            ),
        ]);
        list.list.CopyBufferRegion(&stream.indirect_args, 16, &stream.counters, 16, 12);
        list.list.ResourceBarrier(&[
            crate::host::transition(
                &stream.counters,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            ),
            crate::host::transition(
                &stream.indirect_args,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            ),
        ]);

        list.list.SetPipelineState(&made.settle);
        list.list.ExecuteIndirect(&made.dispatch_sig, 1, &stream.indirect_args, 16, None::<&ID3D12Resource>, 0);

        if keep_counters_uav {
            list.list.ResourceBarrier(&[
                crate::host::uav_barrier_for(&cache.slots),
                crate::host::uav_barrier_for(&cache.cells),
                crate::host::uav_barrier_for(&cache.pasts),
                crate::host::uav_barrier_for(&cache.sides),
                crate::host::uav_barrier_for(&cache.sums),
                crate::host::uav_barrier_for(&cache.regions),
                crate::host::uav_barrier_for(&stream.counters),
                crate::host::transition(
                    &stream.indirect_args,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
            ]);
        } else {
            list.list.ResourceBarrier(&[
                crate::host::uav_barrier_for(&cache.slots),
                crate::host::uav_barrier_for(&cache.cells),
                crate::host::uav_barrier_for(&cache.pasts),
                crate::host::uav_barrier_for(&cache.sides),
                crate::host::uav_barrier_for(&cache.sums),
                crate::host::uav_barrier_for(&cache.regions),
                crate::host::transition(
                    &stream.counters,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
                crate::host::transition(
                    &stream.indirect_args,
                    D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
            ]);
        }
    }
}

fn record_gi_lookup(
    list: &HostList,
    host: &Host,
    cache: &Cache,
    made: &Made,
    traced: PendingTraced,
    inputs: &SortedInputs,
) -> Option<()> {
    let probes_v = align_raw_slice(&traced.probes, u64::from(traced.probe_count) * 12, 4, false)?;
    let requests_v = align_raw_slice(&traced.requests, u64::from(traced.rays) * 4, 4, false)?;
    let hits_v = align_raw_slice(&traced.hits, u64::from(traced.rays) * 12, 4, false)?;
    let view_v = align_raw_slice(&traced.view, MIN_VIEW_BYTES, 4, false)?;
    let world_v = align_raw_slice(&traced.world, MIN_VEC3_BYTES, 4, false)?;
    let exposure_v = align_raw_slice(&traced.exposure, MIN_EXPOSURE_BYTES, 4, false)?;
    let sun_v = align_raw_slice(&traced.sun, MIN_VEC3_BYTES, 4, false)?;
    let distances_v = align_raw_slice(&traced.distances, u64::from(traced.rays) * 2, 2, true)?;
    let materials_v = align_raw_slice(&traced.materials, u64::from(traced.rays) * 2, 2, true)?;
    let bins_v = align_raw_slice(&traced.bins, u64::from(traced.bin_count) * 4, 4, true)?;

    let objects_v = inputs.objects.as_ref().and_then(|s| {
        if inputs.object_count == 0 {
            return None;
        }
        let need = u64::from(inputs.object_count).checked_mul(64)?;
        align_raw_slice(s, need, 4, false).map(|a| (s, a))
    });
    let radiance_v = inputs
        .radiance
        .as_ref()
        .and_then(|s| align_raw_slice(s, u64::from(traced.rays) * 4, 4, true).map(|a| (s, a)));

    let table = Table::new(list, &host.device).ok()?;
    table.init_defaults_and_cache(cache, &cache.gi);
    table.raw_srv(0, &traced.probes.resource, &probes_v);
    table.raw_srv(1, &traced.requests.resource, &requests_v);
    table.raw_srv(2, &traced.hits.resource, &hits_v);
    table.raw_srv(3, &traced.view.resource, &view_v);
    table.raw_srv(4, &traced.world.resource, &world_v);
    table.raw_srv(5, &traced.exposure.resource, &exposure_v);
    table.raw_srv(6, &traced.sun.resource, &sun_v);

    let mut flags = 0u32;
    let mut objects_rem = 0u32;
    let mut object_count = 0u32;
    if let Some((slice, aligned)) = objects_v {
        table.raw_srv(8, &slice.resource, &aligned);
        list.keep(&slice.resource);
        flags |= FLAG_HAS_OBJECTS;
        objects_rem = aligned.rem_bytes;
        object_count = inputs.object_count.min(0xffff);
    }
    if inputs.allow_serve_without_objects {
        flags |= FLAG_SERVE_WITHOUT_OBJECTS;
    }

    let mut radiance_rem = 0u32;
    let mut radiance_len = 0u32;
    let mut serving = 0u32;
    if let Some((slice, aligned)) = &radiance_v {
        table.raw_uav(9, &slice.resource, aligned);
        list.keep(&slice.resource);
        flags |= FLAG_HAS_RADIANCE;
        radiance_rem = aligned.rem_bytes;
        radiance_len = (slice.size / 4).min(u64::from(u32::MAX)) as u32;
        serving = 1;
    }

    table.raw_uav(10, &traced.distances.resource, &distances_v);
    table.raw_uav(11, &traced.materials.resource, &materials_v);
    table.raw_uav(12, &traced.bins.resource, &bins_v);

    let now = cache.now.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
    STATS_FRAME.store(now, Ordering::Relaxed);
    let last = std::mem::replace(&mut *held(&cache.last), Instant::now());
    let should_clear = now == 1 || last.elapsed() > REST || NEEDS_CLEAR.swap(false, Ordering::Relaxed);

    let params = Params {
        now,
        rays: traced.rays,
        bin_count: traced.bin_count,
        slot_mask: SLOTS - 1,
        region_mask: REGIONS - 1,
        queue_length: cache.gi.length,
        touched_length: SLOTS,
        kind: KIND_GI,
        serving,
        object_count,
        width: 0,
        height: 0,
        flags,
        srv_rem_a: pack_rem_a([
            probes_v.rem_bytes,
            requests_v.rem_bytes,
            hits_v.rem_bytes,
            view_v.rem_bytes,
            world_v.rem_bytes,
            exposure_v.rem_bytes,
            sun_v.rem_bytes,
            0,
        ]),
        srv_rem_b: pack_rem_b([
            objects_rem,
            radiance_rem,
            distances_v.rem_bytes,
            materials_v.rem_bytes,
            bins_v.rem_bytes,
            0,
        ]),
        probes_count: traced.probe_count,
        radiance_len,
        distances_len: (traced.distances.size / 2).min(u64::from(u32::MAX)) as u32,
        materials_len: (traced.materials.size / 2).min(u64::from(u32::MAX)) as u32,
        hits_len: (traced.hits.size / 12).min(u64::from(u32::MAX)) as u32,
        bins_len: (traced.bins.size / 4).min(u64::from(u32::MAX)) as u32,
        special_len: 0,
        requests_len: (traced.requests.size / 4).min(u64::from(u32::MAX)) as u32,
        _pad: 0,
    };

    cache.keep_persistent(list, &cache.gi);
    list.keep(&table.heap);
    list.keep(&traced.probes.resource);
    list.keep(&traced.requests.resource);
    list.keep(&traced.hits.resource);
    list.keep(&traced.view.resource);
    list.keep(&traced.world.resource);
    list.keep(&traced.exposure.resource);
    list.keep(&traced.sun.resource);
    list.keep(&traced.distances.resource);
    list.keep(&traced.materials.resource);
    list.keep(&traced.bins.resource);

    list.note_gpu_work();
    list.flush_pending_barriers();
    if should_clear {
        cache.clear(list);
    }
    cache.reset_stream_counters(list, &cache.gi);
    dispatch_direct(list, made, &made.lookup, &table, params, [traced.probe_count, 2, 1]);

    // Order cache lookup UAV writes before the title's subsequent sort/shading UAV & SRV reads.
    emit_compute_global_barrier(list);
    cache.finish_lookup_counters(list, &cache.gi);

    let list_id = list.id();
    held(&PENDING).kept = Some(KeptGi { list_id, now, traced, mirrored: false });
    STATS_GI_LOOKUPS.fetch_add(1, Ordering::Relaxed);
    STATS_DISPATCHES.fetch_add(1, Ordering::Relaxed);
    Some(())
}

fn record_refl_lookup(
    list: &HostList,
    host: &Host,
    cache: &Cache,
    made: &Made,
    rays: PendingReflected,
    inputs: &SortedInputs,
) -> Option<()> {
    if !supports_typed_uav_load(&host.device, rays.materials_tex.format) {
        return None;
    }
    let hits_v = align_raw_slice(&rays.hits, u64::from(rays.rays) * 12, 4, false)?;
    let view_v = align_raw_slice(&rays.view, MIN_VIEW_BYTES, 4, false)?;
    let world_v = align_raw_slice(&rays.world, MIN_VEC3_BYTES, 4, false)?;
    let exposure_v = align_raw_slice(&rays.exposure, MIN_EXPOSURE_BYTES, 4, false)?;
    let sun_v = align_raw_slice(&rays.sun, MIN_VEC3_BYTES, 4, false)?;
    let screen_v = align_raw_slice(&rays.screen, MIN_SCREEN_BYTES, 4, false)?;
    let bins_v = align_raw_slice(&rays.bins, u64::from(rays.bin_count) * 4, 4, true)?;
    let special_v = align_raw_slice(&rays.special, u64::from(rays.special_count) * 4, 4, true)?;

    let width = rays.rays_tex.width;
    let height = rays.rays_tex.height;
    let pixels = width.checked_mul(height)?;
    let lit_bytes = u64::from(pixels) * 4;
    let lit = cache.lit_buffer(host, lit_bytes)?;

    let objects_v = inputs.objects.as_ref().and_then(|s| {
        if inputs.object_count == 0 {
            return None;
        }
        let need = u64::from(inputs.object_count).checked_mul(64)?;
        align_raw_slice(s, need, 4, false).map(|a| (s, a))
    });

    let table = Table::new(list, &host.device).ok()?;
    table.init_defaults_and_cache(cache, &cache.refl);
    table.raw_srv(2, &rays.hits.resource, &hits_v);
    table.raw_srv(3, &rays.view.resource, &view_v);
    table.raw_srv(4, &rays.world.resource, &world_v);
    table.raw_srv(5, &rays.exposure.resource, &exposure_v);
    table.raw_srv(6, &rays.sun.resource, &sun_v);
    table.raw_srv(7, &rays.screen.resource, &screen_v);
    table.tex_srv(9, Some(&rays.rays_tex), DXGI_FORMAT_R32_UINT);
    table.tex_srv(10, Some(&rays.depths_tex), DXGI_FORMAT_R32_FLOAT);
    table.tex_srv(11, Some(&rays.surfaces_tex), DXGI_FORMAT_R8G8B8A8_UNORM);
    // Materials texture is both read and cleared in-place via UAV `u14` (`FLAG_MATERIALS_FROM_UAV`)
    // so D3D12 never binds the same texture simultaneously as SRV and UAV.
    table.tex_srv(12, None, DXGI_FORMAT_R16_UINT);

    let mut flags = FLAG_HAS_SCREEN | FLAG_HAS_SPECIAL | FLAG_MATERIALS_FROM_UAV;
    let mut objects_rem = 0u32;
    let mut object_count = 0u32;
    if let Some((slice, aligned)) = objects_v {
        table.raw_srv(8, &slice.resource, &aligned);
        list.keep(&slice.resource);
        flags |= FLAG_HAS_OBJECTS;
        objects_rem = aligned.rem_bytes;
        object_count = inputs.object_count.min(0xffff);
    }
    if inputs.allow_serve_without_objects {
        flags |= FLAG_SERVE_WITHOUT_OBJECTS;
    }

    table.raw_uav_whole(9, &lit, lit_bytes);
    table.raw_uav(12, &rays.bins.resource, &bins_v);
    table.raw_uav(13, &rays.special.resource, &special_v);
    table.tex_uav(14, Some(&rays.materials_tex), DXGI_FORMAT_R16_UINT);

    let mut now = cache.now.load(Ordering::Relaxed);
    let mut should_clear = NEEDS_CLEAR.swap(false, Ordering::Relaxed);
    if now == 0 {
        now = cache.now.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
        STATS_FRAME.store(now, Ordering::Relaxed);
        let _ = std::mem::replace(&mut *held(&cache.last), Instant::now());
        should_clear = true;
    }

    let params = Params {
        now,
        rays: rays.rays.min(pixels),
        bin_count: rays.bin_count.min(rays.special_count),
        slot_mask: SLOTS - 1,
        region_mask: REGIONS - 1,
        queue_length: cache.refl.length,
        touched_length: SLOTS,
        kind: KIND_REFLECTED,
        serving: u32::from(SERVING_REFL.load(Ordering::Relaxed)),
        object_count,
        width,
        height,
        flags,
        srv_rem_a: pack_rem_a([
            0,
            0,
            hits_v.rem_bytes,
            view_v.rem_bytes,
            world_v.rem_bytes,
            exposure_v.rem_bytes,
            sun_v.rem_bytes,
            screen_v.rem_bytes,
        ]),
        srv_rem_b: pack_rem_b([objects_rem, 0, 0, 0, bins_v.rem_bytes, special_v.rem_bytes]),
        probes_count: 0,
        radiance_len: pixels,
        distances_len: 0,
        materials_len: 0,
        hits_len: (rays.hits.size / 12).min(u64::from(u32::MAX)) as u32,
        bins_len: (rays.bins.size / 4).min(u64::from(u32::MAX)) as u32,
        special_len: (rays.special.size / 4).min(u64::from(u32::MAX)) as u32,
        requests_len: 0,
        _pad: 0,
    };

    cache.keep_persistent(list, &cache.refl);
    list.keep(&table.heap);
    list.keep(&lit);
    list.keep(&rays.hits.resource);
    list.keep(&rays.view.resource);
    list.keep(&rays.world.resource);
    list.keep(&rays.exposure.resource);
    list.keep(&rays.sun.resource);
    list.keep(&rays.screen.resource);
    list.keep(&rays.bins.resource);
    list.keep(&rays.special.resource);
    list.keep(&rays.rays_tex.resource);
    list.keep(&rays.depths_tex.resource);
    list.keep(&rays.surfaces_tex.resource);
    list.keep(&rays.materials_tex.resource);

    list.note_gpu_work();
    list.flush_pending_barriers();
    if should_clear {
        cache.clear(list);
    }
    cache.reset_stream_counters(list, &cache.refl);
    dispatch_direct(list, made, &made.reflect, &table, params, [width.div_ceil(8), height.div_ceil(8), 1]);

    // Enhanced global barrier avoids mixing legacy ResourceBarrier onto
    // Enhanced-Barrier title textures (`rays.materials_tex`) while ordering
    // both UAV and SRV reads for `Step::Sorted`.
    emit_compute_global_barrier(list);
    cache.finish_lookup_counters(list, &cache.refl);

    let list_id = list.id();
    let mut pending = held(&PENDING);
    if let Some(kept) = pending.kept.as_mut()
        && kept.list_id == list_id
    {
        kept.mirrored = true;
    }
    keep_recent(
        &mut pending.mirrored,
        PendingMirrored {
            list_id,
            global_key: rays.global_key,
            now,
            width,
            height,
            rays: rays.rays.min(pixels),
            lit,
            lit_bytes,
            exposure: rays.exposure,
            screen: rays.screen,
            sun: rays.sun,
        },
    );
    STATS_REFL_LOOKUPS.fetch_add(1, Ordering::Relaxed);
    STATS_DISPATCHES.fetch_add(1, Ordering::Relaxed);
    Some(())
}

fn record_sorted(list: &HostList, inputs: SortedInputs) -> bool {
    let Some(host) = crate::host::host() else { return false };
    let Some(made) = made(&host.device) else { return false };
    let Some(cache) = cache_get(host) else { return false };
    cache.drain_telemetry();

    let list_id = list.id();
    let maybe_traced = {
        let mut p = held(&PENDING);
        p.traced.take_if(|t| t.list_id == list_id && t.bins_key == inputs.bins_key)
    };
    if let Some(traced) = maybe_traced {
        return record_gi_lookup(list, host, &cache, made, traced, &inputs).is_some();
    }

    let maybe_refl = {
        let mut p = held(&PENDING);
        let allow_refl = p.kept.as_ref().is_none_or(|k| k.list_id != list_id || !k.mirrored);
        if allow_refl {
            take_recent(&mut p.rays, |r| r.list_id == list_id && r.bins_key == inputs.bins_key)
        } else {
            None
        }
    };
    if let Some(rays) = maybe_refl {
        return record_refl_lookup(list, host, &cache, made, rays, &inputs).is_some();
    }
    false
}

fn record_missed(list: &HostList, inputs: MissedInputs) -> bool {
    if inputs.layer != 0 {
        return false;
    }
    let list_id = list.id();
    let Some(mirrored) = take_recent(&mut held(&PENDING).mirrored, |m| {
        m.list_id == list_id && m.global_key == inputs.global_key
    }) else {
        return false;
    };
    let Some(host) = crate::host::host() else { return false };
    let Some(made) = made(&host.device) else { return false };
    let Some(cache) = cache_get(host) else { return false };

    let same_tex = inputs.shaded_tex.resource.as_raw() == inputs.lit_tex.resource.as_raw();
    let tex_ok = valid_tex2d(&inputs.lit_tex, false, true)
        && inputs.lit_tex.width >= mirrored.width
        && inputs.lit_tex.height >= mirrored.height
        && if same_tex {
            supports_typed_uav_load(&host.device, inputs.lit_tex.format)
        } else {
            valid_tex2d(&inputs.shaded_tex, true, false)
                && inputs.shaded_tex.width >= mirrored.width
                && inputs.shaded_tex.height >= mirrored.height
        };
    SERVING_REFL.store(tex_ok, Ordering::Relaxed);
    if !tex_ok {
        return false;
    }

    let Some(exposure_v) = align_raw_slice(&mirrored.exposure, MIN_EXPOSURE_BYTES, 4, false) else {
        return false;
    };
    let Some(sun_v) = align_raw_slice(&mirrored.sun, MIN_VEC3_BYTES, 4, false) else {
        return false;
    };
    let Some(screen_v) = align_raw_slice(&mirrored.screen, MIN_SCREEN_BYTES, 4, false) else {
        return false;
    };
    let Ok(table) = Table::new(list, &host.device) else { return false };
    table.init_defaults_and_cache(&cache, &cache.refl);
    table.raw_srv(5, &mirrored.exposure.resource, &exposure_v);
    table.raw_srv(6, &mirrored.sun.resource, &sun_v);
    table.raw_srv(7, &mirrored.screen.resource, &screen_v);
    if !same_tex {
        table.tex_srv(13, Some(&inputs.shaded_tex), DXGI_FORMAT_R16G16B16A16_FLOAT);
    }
    table.raw_uav_whole(9, &mirrored.lit, mirrored.lit_bytes);
    table.tex_uav(15, Some(&inputs.lit_tex), DXGI_FORMAT_R16G16B16A16_FLOAT);

    let flags = FLAG_HAS_SCREEN | if same_tex { FLAG_SHADED_FROM_UAV } else { 0 };
    let pixels = mirrored.width.saturating_mul(mirrored.height);
    let params = Params {
        now: mirrored.now,
        rays: mirrored.rays,
        bin_count: 0,
        slot_mask: SLOTS - 1,
        region_mask: REGIONS - 1,
        queue_length: cache.refl.length,
        touched_length: SLOTS,
        kind: KIND_REFLECTED,
        serving: 1,
        object_count: 0,
        width: mirrored.width,
        height: mirrored.height,
        flags,
        srv_rem_a: pack_rem_a([0, 0, 0, 0, 0, exposure_v.rem_bytes, sun_v.rem_bytes, screen_v.rem_bytes]),
        srv_rem_b: 0,
        probes_count: 0,
        radiance_len: pixels,
        distances_len: 0,
        materials_len: 0,
        hits_len: 0,
        bins_len: 0,
        special_len: 0,
        requests_len: 0,
        _pad: 0,
    };

    cache.keep_persistent(list, &cache.refl);
    list.keep(&table.heap);
    list.keep(&mirrored.lit);
    list.keep(&mirrored.exposure.resource);
    list.keep(&mirrored.sun.resource);
    list.keep(&mirrored.screen.resource);
    list.keep(&inputs.lit_tex.resource);
    if !same_tex {
        list.keep(&inputs.shaded_tex.resource);
    }

    list.note_gpu_work();
    list.flush_pending_barriers();
    // Order prior title shading writes to `lit_tex` before `fill_main` reads/writes it
    // without mixing legacy ResourceBarrier onto Enhanced-Barrier title textures.
    emit_compute_global_barrier(list);
    dispatch_direct(
        list,
        made,
        &made.fill,
        &table,
        params,
        [mirrored.width.div_ceil(8), mirrored.height.div_ceil(8), 1],
    );
    // Order `fill_main` writes to `mirrored.lit` and `lit_tex` before `learn_main` and later passes.
    emit_compute_global_barrier(list);
    run_learn_and_settle(list, &cache, made, &cache.refl, &table, params, false);

    STATS_REFL_LEARNS.fetch_add(1, Ordering::Relaxed);
    STATS_DISPATCHES.fetch_add(3, Ordering::Relaxed);
    STATS_ACTIVE.store(true, Ordering::Relaxed);
    static FIRST_REFL: std::sync::Once = std::sync::Once::new();
    FIRST_REFL.call_once(|| tracing::info!("Radiance cache active in rough reflections"));
    true
}

fn record_shaded(list: &HostList, inputs: ShadedInputs) -> bool {
    let list_id = list.id();
    let Some(kept) = held(&PENDING)
        .kept
        .take_if(|k| k.list_id == list_id && k.traced.requests_key == inputs.requests_key)
    else {
        return false;
    };
    let Some(host) = crate::host::host() else { return false };
    let Some(made) = made(&host.device) else { return false };
    let Some(cache) = cache_get(host) else { return false };

    let rays = kept.traced.rays;
    let Some(radiance_v) = align_raw_slice(&inputs.radiance, u64::from(rays) * 4, 4, true) else {
        return false;
    };
    let Some(distances_v) = align_raw_slice(&kept.traced.distances, u64::from(rays) * 2, 2, true) else {
        return false;
    };
    let Some(exposure_v) = align_raw_slice(&kept.traced.exposure, MIN_EXPOSURE_BYTES, 4, false) else {
        return false;
    };
    let Some(sun_v) = align_raw_slice(&kept.traced.sun, MIN_VEC3_BYTES, 4, false) else {
        return false;
    };
    if inputs.object_count > 0
        && let Some(ref objects) = inputs.objects
    {
        let Some(need) = u64::from(inputs.object_count).checked_mul(64) else {
            return false;
        };
        if align_raw_slice(objects, need, 4, false).is_none() {
            return false;
        }
    }

    let Ok(table) = Table::new(list, &host.device) else { return false };
    table.init_defaults_and_cache(&cache, &cache.gi);
    table.raw_srv(5, &kept.traced.exposure.resource, &exposure_v);
    table.raw_srv(6, &kept.traced.sun.resource, &sun_v);
    table.raw_uav(9, &inputs.radiance.resource, &radiance_v);
    table.raw_uav(10, &kept.traced.distances.resource, &distances_v);

    let params = Params {
        now: kept.now,
        rays,
        bin_count: kept.traced.bin_count,
        slot_mask: SLOTS - 1,
        region_mask: REGIONS - 1,
        queue_length: cache.gi.length,
        touched_length: SLOTS,
        kind: KIND_GI,
        serving: 1,
        object_count: inputs.object_count.min(0xffff),
        width: 0,
        height: 0,
        flags: FLAG_HAS_RADIANCE,
        srv_rem_a: pack_rem_a([0, 0, 0, 0, 0, exposure_v.rem_bytes, sun_v.rem_bytes, 0]),
        srv_rem_b: pack_rem_b([0, radiance_v.rem_bytes, distances_v.rem_bytes, 0, 0, 0]),
        probes_count: kept.traced.probe_count,
        radiance_len: (inputs.radiance.size / 4).min(u64::from(u32::MAX)) as u32,
        distances_len: (kept.traced.distances.size / 2).min(u64::from(u32::MAX)) as u32,
        materials_len: 0,
        hits_len: 0,
        bins_len: 0,
        special_len: 0,
        requests_len: 0,
        _pad: 0,
    };

    cache.keep_persistent(list, &cache.gi);
    list.keep(&table.heap);
    list.keep(&kept.traced.exposure.resource);
    list.keep(&kept.traced.sun.resource);
    list.keep(&inputs.radiance.resource);
    list.keep(&kept.traced.distances.resource);

    list.note_gpu_work();
    list.flush_pending_barriers();
    // SAFETY: order title shading writes to `radiance` and `distances` before `learn_main`.
    unsafe {
        list.list.ResourceBarrier(&[
            crate::host::uav_barrier_for(&inputs.radiance.resource),
            crate::host::uav_barrier_for(&kept.traced.distances.resource),
        ]);
    }
    run_learn_and_settle(list, &cache, made, &cache.gi, &table, params, true);

    // Run `regions_main` across all `REGIONS` entries (keeping `gi.counters` in UAV from `settle_main`).
    // SAFETY: open command list; descriptor heap, root signature, constants, and table remain bound
    // from `run_learn_and_settle`, and `gi.counters` + `regions` were UAV-barriered before this dispatch.
    unsafe {
        list.list.SetPipelineState(&made.regions);
        list.list.Dispatch(REGIONS / 64, 1, 1);
        list.list.ResourceBarrier(&[
            crate::host::uav_barrier_for(&cache.regions),
            crate::host::uav_barrier_for(&cache.slots),
            crate::host::uav_barrier_for(&cache.cells),
            crate::host::transition(
                &cache.gi.counters,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COMMON,
            ),
        ]);
    }

    STATS_GI_LEARNS.fetch_add(1, Ordering::Relaxed);
    STATS_DISPATCHES.fetch_add(3, Ordering::Relaxed);
    STATS_ACTIVE.store(true, Ordering::Relaxed);
    static FIRST_GI: std::sync::Once = std::sync::Once::new();
    FIRST_GI.call_once(|| tracing::info!("Radiance cache active"));
    true
}

/// Which pending ray-tracing pass a `Step::Sorted` dispatch pairs with,
/// along with the title address ranges of `radiance` / `objects` last seen
/// on `Step::Shaded` so `draw.rs` can re-resolve fresh live slices without
/// retaining stale D3D12 resources across frames.
pub(crate) enum SortedMatch {
    Gi {
        radiance: Option<(u64, u64)>,
        objects: Option<(u64, u64, u32)>,
    },
    Reflected {
        objects: Option<(u64, u64, u32)>,
    },
}

/// Peeks whether `bins_key` matches a pending GI or reflection trace on `list`.
pub(crate) fn peek_sorted(list: &HostList, bins_key: u64) -> Option<SortedMatch> {
    let list_id = list.id();
    let p = held(&PENDING);
    if let Some(traced) = p.traced.as_ref()
        && traced.list_id == list_id
        && traced.bins_key == bins_key
    {
        let radiance = p
            .last_radiance
            .filter(|&(req_key, _, _)| req_key == traced.requests_key)
            .map(|(_, addr, len)| (addr, len));
        return Some(SortedMatch::Gi {
            radiance,
            objects: p.last_objects,
        });
    }
    let allow_refl = p.kept.as_ref().is_none_or(|k| k.list_id != list_id || !k.mirrored);
    if allow_refl && p.rays.iter().any(|r| r.list_id == list_id && r.bins_key == bins_key) {
        return Some(SortedMatch::Reflected {
            objects: p.last_objects,
        });
    }
    None
}

/// Remembers the title address ranges of GI `radiance` (paired by
/// `requests_key`) and dynamic `objects` observed on `Step::Shaded`.
pub(crate) fn remember_shaded_ranges(
    requests_key: u64,
    radiance: (u64, u64),
    objects: Option<(u64, u64, u32)>,
) {
    let mut p = held(&PENDING);
    p.last_radiance = Some((requests_key, radiance.0, radiance.1));
    if let Some(obj) = objects {
        p.last_objects = Some(obj);
    }
}

/// Records radiance-cache bookkeeping or compute passes for a classified RT
/// compute dispatch. Returns `true` when GPU compute work was recorded on
/// `list` (so the caller should invalidate its cached compute pipeline, root
/// signature, and descriptor heap state).
#[allow(dead_code)]
pub(crate) fn record_step(list: &HostList, step: Step, bindings: StepBindings) -> bool {
    if !enabled() {
        return false;
    }
    match (step, bindings) {
        (Step::Traced { .. }, StepBindings::Traced(inputs)) => {
            held(&PENDING).traced = capture_traced(list.id(), *inputs);
            false
        }
        (Step::Reflected { .. }, StepBindings::Reflected(inputs)) => {
            if inputs.layer == 0 {
                match capture_reflected(list.id(), *inputs) {
                    Some(rays) => keep_recent(&mut held(&PENDING).rays, rays),
                    None => {
                        static REFUSED: std::sync::Once = std::sync::Once::new();
                        REFUSED.call_once(|| {
                            tracing::warn!(
                                "Radiance cache left reflections out: their inputs do not match expected formats"
                            );
                        });
                    }
                }
            }
            false
        }
        (Step::Sorted, StepBindings::Sorted(inputs)) => record_sorted(list, inputs),
        (Step::Missed, StepBindings::Missed(inputs)) => record_missed(list, inputs),
        (Step::Shaded, StepBindings::Shaded(inputs)) => record_shaded(list, inputs),
        _ => false,
    }
}

/// Retires all lazily allocated radiance-cache GPU buffers, descriptor heaps,
/// and pending frame state cleanly via `crate::host::retire`.
#[allow(dead_code)]
pub(crate) fn release() {
    clear_pending();
    SERVING_REFL.store(false, Ordering::Relaxed);
    STATS_ACTIVE.store(false, Ordering::Relaxed);
    NEEDS_CLEAR.store(false, Ordering::Relaxed);
    CACHE_FAILED.store(false, Ordering::Relaxed);

    let old_cache = held(&CACHE).take();
    if let Some(arc) = old_cache {
        match Arc::try_unwrap(arc) {
            Ok(cache) => cache.retire(),
            Err(shared) => crate::host::retire(shared),
        }
    }
    if let Some(ring) = held(&RING).0.take() {
        crate::host::retire(ring.heap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scramble_cpu(mut v: [u32; 4]) -> [u32; 4] {
        for x in &mut v {
            *x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        }
        let add_cross = |a: [u32; 4]| -> [u32; 4] {
            let yzxy = [a[1], a[2], a[0], a[1]];
            let wxyz = [a[3], a[0], a[1], a[2]];
            [
                a[0].wrapping_add(yzxy[0].wrapping_mul(wxyz[0])),
                a[1].wrapping_add(yzxy[1].wrapping_mul(wxyz[1])),
                a[2].wrapping_add(yzxy[2].wrapping_mul(wxyz[2])),
                a[3].wrapping_add(yzxy[3].wrapping_mul(wxyz[3])),
            ]
        };
        v = add_cross(v);
        for x in &mut v {
            *x ^= *x >> 16;
        }
        add_cross(v)
    }

    fn lod_level_and_size(reach: f32) -> (i32, f32) {
        let safe_reach = if reach.is_finite() && reach > 0.0 { reach.min(65_535.0) } else { 0.0 };
        let reach_u = safe_reach as u32;
        let msb = if reach_u == 0 { 0 } else { (31 - reach_u.leading_zeros()) as i32 };
        let level = msb.clamp(0, 10);
        (level, (level as f32).exp2())
    }

    fn ray_octant(d: [f32; 3]) -> u32 {
        u32::from(d[0] < 0.0) | (u32::from(d[1] < 0.0) << 1) | (u32::from(d[2] < 0.0) << 2)
    }

    fn quantize_cells(place: [f32; 3], reach: f32) -> (i32, [i32; 3], [i32; 3]) {
        let (level, size) = lod_level_and_size(reach);
        let coarse = place.map(|c| (c / size).floor() as i32);
        let fine = place.map(|c| (c * 4.0 / size).floor() as i32);
        (level, coarse, fine)
    }

    fn hash_spot_cpu(cell: [i32; 3], surface: u32) -> [u32; 2] {
        let mixed = scramble_cpu([cell[0] as u32, cell[1] as u32, cell[2] as u32, surface]);
        [mixed[0] & (SLOTS - 1) & !(WAYS - 1), mixed[1].max(1)]
    }

    fn pack_rgb9e5_cpu(c: [f32; 3]) -> u32 {
        let sanitize = |v: f32| if v.is_finite() { v.clamp(0.0, 65_000.0) } else { 0.0 };
        let c = c.map(sanitize);
        let peak = c[0].max(c[1]).max(c[2]).max(1.0_f32 / 65_536.0_f32);
        let e = peak.to_bits().wrapping_add(0x0780_4000) & 0x7f80_0000;
        let bias = f32::from_bits(e);
        let m = c.map(|v| (v + bias).to_bits() & 511);
        (e << 4).wrapping_add(0x1000_0000) | (m[2] << 18) | (m[1] << 9) | m[0]
    }

    fn unpack_rgb9e5_cpu(v: u32) -> [f32; 3] {
        let scale = (((v >> 27) as f32) - 24.0).exp2();
        [
            ((v & 511) as f32) * scale,
            (((v >> 9) & 511) as f32) * scale,
            (((v >> 18) & 511) as f32) * scale,
        ]
    }

    fn cell_trusted_cpu(state: u32, now: u32, quiet: u32) -> bool {
        let age = now.wrapping_sub(state >> 16) & 0xffff;
        let trusted = (state & SAMPLES_MASK) >= TRUSTED && (state & DOUBTED_BIT) == 0;
        trusted && age <= EXPIRES && age < quiet
    }

    fn turns_cpu(is_fine: bool, samples: u32, spread: f32) -> u32 {
        let steady = samples >= 24 && spread.is_finite() && spread < 0.35;
        match (is_fine, steady) {
            (true, true) => 15,
            (true, false) => 7,
            (false, true) => 7,
            (false, false) => 3,
        }
    }

    fn should_skip_cpu(ray: u32, material: u32, many: u32, now: u32, turns: u32) -> bool {
        let who = if many < 512 { material } else { ray };
        (((scramble_cpu([who, 0, 0, 0])[0] >> 16).wrapping_add(now)) & turns) != 0
    }

    #[derive(Clone, Copy, Default)]
    struct PastCpu {
        rates: u32,
        runs: u32,
        seen: f32,
    }

    fn compute_surprise_cpu(past: &mut PastCpu, sides: u32, count: u32) -> f32 {
        let mut rates = [
            (past.rates & 0xffff) as f32 / 256.0,
            ((past.rates >> 16) & 0xffff) as f32 / 256.0,
        ];
        let mut runs = [past.runs & 0xffff, (past.runs >> 16) & 0xffff];
        let hits = [sides & 0xffff, (sides >> 16) & 0xffff];
        for i in 0..2 {
            if hits[i] >= count {
                runs[i] = (runs[i] + count).min(4095);
            } else {
                rates[i] += (runs[i] + hits[i]) as f32;
                runs[i] = 0;
            }
        }
        past.seen += count as f32;
        let window = (64.0 / past.seen.max(1.0)).min(1.0);
        for r in &mut rates {
            *r *= window;
        }
        past.seen *= window;
        let fr0 = (rates[0] * 256.0 + 0.5).clamp(0.0, 65_535.0) as u32;
        let fr1 = (rates[1] * 256.0 + 0.5).clamp(0.0, 65_535.0) as u32;
        past.rates = fr0 | (fr1 << 16);
        past.runs = runs[0] | (runs[1] << 16);
        let mut best = 0.0f32;
        for i in 0..2 {
            let denom = (past.seen - runs[i] as f32).max(rates[i]) + 2.0;
            let usual = ((rates[i] + 1.0) / denom.max(2.0)).clamp(1e-6, 1.0);
            let bits = (runs[i] as f32) * (-usual.log2());
            best = best.max(bits);
        }
        best
    }

    #[test]
    fn all_six_light_cache_shaders_compile_with_fxc() {
        let entries = [
            ("lookup_main", windows::core::s!("lookup_main")),
            ("reflect_main", windows::core::s!("reflect_main")),
            ("fill_main", windows::core::s!("fill_main")),
            ("learn_main", windows::core::s!("learn_main")),
            ("settle_main", windows::core::s!("settle_main")),
            ("regions_main", windows::core::s!("regions_main")),
        ];
        for (name, entry) in entries {
            let code = crate::host::compile(SOURCE, entry, windows::core::s!("cs_5_1"))
                .unwrap_or_else(|e| panic!("light_cache HLSL {name} must compile with FXC cs_5_1: {e}"));
            assert!(!code.is_empty(), "{name} produced empty DXBC");
        }
    }

    #[test]
    fn params_layout_matches_root_constants_and_alignment() {
        assert_eq!(size_of::<Params>(), (ROOT_CONSTANTS as usize) * 4);
        assert_eq!(size_of::<Params>(), 96);
        assert!(size_of::<Params>().is_multiple_of(16));
        assert_eq!(align_of::<Params>(), 4);

        let rem_a = pack_rem_a([4, 8, 12, 0, 4, 8, 12, 4]);
        let rem_b = pack_rem_b([12, 4, 2, 6, 8, 12]);
        let p = Params {
            now: 42,
            rays: 16_384,
            bin_count: 128,
            slot_mask: SLOTS - 1,
            region_mask: REGIONS - 1,
            queue_length: QUEUE,
            touched_length: SLOTS,
            kind: KIND_REFLECTED,
            serving: 1,
            object_count: 256,
            width: 1920,
            height: 1080,
            flags: FLAG_HAS_OBJECTS | FLAG_HAS_RADIANCE | FLAG_MATERIALS_FROM_UAV,
            srv_rem_a: rem_a,
            srv_rem_b: rem_b,
            probes_count: 128,
            radiance_len: 16_384,
            distances_len: 16_384,
            materials_len: 16_384,
            hits_len: 16_384,
            bins_len: 128,
            special_len: 64,
            requests_len: 16_384,
            _pad: 0,
        };
        let words = p.words();
        assert_eq!(words[0], 42);
        assert_eq!(words[3], SLOTS - 1);
        assert_eq!(words[4], REGIONS - 1);
        assert_eq!(words[12], FLAG_HAS_OBJECTS | FLAG_HAS_RADIANCE | FLAG_MATERIALS_FROM_UAV);
        assert_eq!(words[13] & 0xf, 4);
        assert_eq!((words[13] >> 24) & 0xf, 12);
        assert_eq!((words[14] >> 8) & 0xf, 2);
        assert_eq!(words[23], 0);
    }

    #[test]
    fn step_classifier_recognizes_all_17_rt_programs_and_rejects_others() {
        let expected: [(u32, Step); 17] = [
            (0x49fe_ac3c, Step::Traced { binned: true }),
            (0x7092_fb0d, Step::Traced { binned: true }),
            (0x6214_2fc4, Step::Traced { binned: true }),
            (0x07a7_2baf, Step::Traced { binned: true }),
            (0x0fd6_e973, Step::Traced { binned: false }),
            (0xebd6_852d, Step::Traced { binned: false }),
            (0xec00_f895, Step::Traced { binned: false }),
            (0x106b_e9ce, Step::Traced { binned: false }),
            (0xf5ac_780e, Step::Reflected { binned: true }),
            (0x7530_5ff8, Step::Reflected { binned: true }),
            (0x7aeb_02d1, Step::Reflected { binned: true }),
            (0x8654_95e4, Step::Reflected { binned: true }),
            (0xa550_0c72, Step::Reflected { binned: false }),
            (0xc1c1_0d9b, Step::Reflected { binned: false }),
            (0xf00b_97d0, Step::Sorted),
            (0x2622_8b20, Step::Missed),
            (0xea66_71fd, Step::Shaded),
        ];

        let mut unique = std::collections::HashSet::new();
        for (id, step) in expected {
            assert!(unique.insert(id), "duplicate program id {id:#010x}");
            assert_eq!(step_for_program(id), Some(step), "mismatch for {id:#010x}");
        }
        assert_eq!(unique.len(), 17);

        for unknown in [0u32, 1, 0xdead_beef, 0x49fe_ac3d, 0xea66_71fc, u32::MAX] {
            assert_eq!(step_for_program(unknown), None, "unexpected match for {unknown:#010x}");
        }

        // Verify opt-in env parsing (default off).
        assert!(!parse_enabled(None));
        assert!(!parse_enabled(Some("")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("false")));
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some("on")));
        assert!(parse_enabled(Some("TRUE")));
        assert!(parse_enabled(Some(" yes ")));

        // Verify live toggle without restart (restoring initial state afterwards).
        let initial = enabled();
        set_enabled(true);
        assert!(enabled());
        set_enabled(false);
        assert!(!enabled());
        set_enabled(initial);
    }

    #[test]
    fn cell_hash_lod_octant_and_rgb9e5_packing_invariants() {
        // Monotonic LOD scaling + safe clamping for degenerate reaches.
        assert_eq!(lod_level_and_size(f32::NAN), (0, 1.0));
        assert_eq!(lod_level_and_size(-5.0), (0, 1.0));
        assert_eq!(lod_level_and_size(0.0), (0, 1.0));
        assert_eq!(lod_level_and_size(0.5), (0, 1.0));
        assert_eq!(lod_level_and_size(1.5), (0, 1.0));
        assert_eq!(lod_level_and_size(2.0), (1, 2.0));
        assert_eq!(lod_level_and_size(7.9), (2, 4.0));
        assert_eq!(lod_level_and_size(64.0), (6, 64.0));
        assert_eq!(lod_level_and_size(10_000.0), (10, 1024.0));

        let mut prev_level = -1;
        for reach in [0.1f32, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1024.0, 4096.0] {
            let (lvl, size) = lod_level_and_size(reach);
            assert!(lvl >= prev_level && (0..=10).contains(&lvl));
            assert!((size - (1u32 << lvl) as f32).abs() < 1e-6);
            prev_level = lvl;
        }

        // Quantisation: fine cell is 4x finer than coarse cell, including negative coordinates.
        let (lvl, coarse, fine) = quantize_cells([-3.25, 1.75, 0.1], 4.0);
        assert_eq!(lvl, 2);
        assert_eq!(coarse, [-1, 0, 0]);
        assert_eq!(fine, [-4, 1, 0]);

        // All 8 ray octants produce unique values 0..8.
        let mut octants = [false; 8];
        for sx in [-1.0f32, 1.0] {
            for sy in [-1.0f32, 1.0] {
                for sz in [-1.0f32, 1.0] {
                    let o = ray_octant([sx, sy, sz]) as usize;
                    assert!(o < 8 && !octants[o]);
                    octants[o] = true;
                }
            }
        }
        assert!(octants.iter().all(|&seen| seen));

        // 4-way slot alignment & non-zero key invariant.
        for i in -32..32 {
            let spot = hash_spot_cpu([i, i * 3, -i * 7], (i as u32) ^ 0x1234);
            assert_eq!(spot[0] & (WAYS - 1), 0, "bucket must be 4-way aligned");
            assert!(spot[0] + WAYS <= SLOTS);
            assert_ne!(spot[1], 0, "hash key must never be zero");
        }

        // RGB9E5 round-trip + NaN/Inf/negative clamping + never collides with UNLIT.
        assert_eq!(pack_rgb9e5_cpu([0.0, 0.0, 0.0]), 0);
        assert_eq!(pack_rgb9e5_cpu([f32::NAN, f32::INFINITY, -10.0]), 0);
        assert_eq!(pack_rgb9e5_cpu([f32::NEG_INFINITY, f32::NAN, -0.001]), 0);
        assert_ne!(pack_rgb9e5_cpu([1e9, 1e9, 1e9]), UNLIT);

        for sample in [
            [0.01f32, 0.02, 0.03],
            [0.5, 0.25, 0.125],
            [1.0, 1.0, 1.0],
            [12.5, 4.25, 0.75],
            [1024.0, 512.0, 256.0],
            [65_000.0, 32_500.0, 16_250.0],
        ] {
            let packed = pack_rgb9e5_cpu(sample);
            assert_ne!(packed, UNLIT);
            let unpacked = unpack_rgb9e5_cpu(packed);
            for c in 0..3 {
                let err = (unpacked[c] - sample[c]).abs();
                let tol = sample[c] * 0.01 + 1e-4;
                assert!(err <= tol, "RGB9E5 round-trip drift: {sample:?} -> {unpacked:?}");
            }
        }
    }

    #[test]
    fn skip_schedule_and_surprise_doubt_convergence() {
        // Below TRUSTED (4) samples: never trusted.
        let now = 50u32;
        for samples in 0..TRUSTED {
            let state = ((now - 1) << 16) | samples;
            assert!(!cell_trusted_cpu(state, now, 100));
        }

        // At TRUSTED samples, fresh, undoubted, and quiet: trusted.
        let trusted_state = ((now - 1) << 16) | TRUSTED;
        assert!(cell_trusted_cpu(trusted_state, now, 100));
        // Doubted suppresses recall.
        assert!(!cell_trusted_cpu(trusted_state | DOUBTED_BIT, now, 100));
        // Region invalidation (`age >= quiet`) suppresses recall.
        assert!(!cell_trusted_cpu(trusted_state, now, 1));
        // Expired cell (`age > EXPIRES`) suppresses recall.
        let stale_state = (1u32 << 16) | TRUSTED;
        assert!(!cell_trusted_cpu(stale_state, 1 + EXPIRES + 1, 1000));

        // Skip schedule modulo 4 / 8 / 16 matches fine/coarse & steady thresholds.
        assert_eq!(turns_cpu(false, 4, 0.8), 3);
        assert_eq!(turns_cpu(false, 24, 0.2), 7);
        assert_eq!(turns_cpu(true, 4, 0.8), 7);
        assert_eq!(turns_cpu(true, 24, 0.2), 15);

        for (turns, expected_skips) in [(3u32, 12u32), (7, 14), (15, 15)] {
            let skipped = (0..16u32)
                .filter(|&frame| should_skip_cpu(777, 12, 1024, frame, turns))
                .count() as u32;
            assert_eq!(skipped, expected_skips, "unexpected skip duty cycle for turns={turns}");
        }

        // Sustained one-sided divergence pushes surprise past UNSURE (doubt) then SURE (invalidation).
        let mut past = PastCpu::default();
        // Warm up with 20 calm samples (no side outlier hits).
        for _ in 0..20 {
            let bits = compute_surprise_cpu(&mut past, 0, 1);
            assert_eq!(bits, 0.0);
        }
        // Feed consecutive high-side outlier samples (ratio > 2.0 -> high 16-bit counter == count).
        let mut saw_doubt = false;
        let mut saw_sure = false;
        for _ in 0..16 {
            let bits = compute_surprise_cpu(&mut past, 0x0001_0000, 1);
            if bits >= 5.0 && bits < 13.0 {
                saw_doubt = true;
            }
            if bits >= 13.0 {
                saw_sure = true;
                break;
            }
        }
        assert!(saw_doubt, "sustained drift must pass UNSURE_BITS (5.0) doubt band before reset");
        assert!(saw_sure, "sustained drift must cross SURE_BITS (13.0) to trigger invalidation");
    }
}
