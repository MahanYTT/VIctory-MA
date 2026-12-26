//! Instanced early-Z occlusion-query box batching (`VICTORY_OCCLUSION_BATCH`,
//! opt-in, default OFF, live-toggleable).
//!
//! Titles routinely test visibility of hundreds of bounding boxes per frame by
//! wrapping each 36-index unit-box draw in its own occlusion query
//! (`BeginQuery` -> `DrawIndexedInstanced(36, 1, ...)` -> `EndQuery`) against
//! a read-only depth buffer with zero colour targets. Issuing those queries
//! individually incurs a D3D12 query segment boundary and draw call per box.
//!
//! When enabled, [`Batcher`] coalesces up to [`MAX_BATCH`] (256) consecutive
//! compatible occlusion-box draws sharing the same DSV, viewport, scissor,
//! depth comparison, cull mode, winding, and sample count into a single
//! instanced pass:
//!
//! 1. **Upload**: copies `N` row-major clip-from-box transforms and per-draw
//!    flags into a pooled upload buffer pinned to the host list (`list.keep` +
//!    `list.hold`, fence-retired cleanly via `crate::host::retire` on pool
//!    overflow).
//! 2. **Instanced Early-Z Pass (`BOXES_VS` + `BOXES_PS`)**: renders `N`
//!    procedural 36-vertex unit cubes (`SV_VertexID`, no vertex or index
//!    buffers) with `[earlydepthstencil]`, zero RTVs, and depth writes
//!    disabled. Passing fragments atomically increment a 16-stripe
//!    tile-hashed counter slot in a device-local UAV buffer (`InterlockedAdd`
//!    for sample counts, guarded `InterlockedOr` for binary occlusion).
//! 3. **Resolve & Clear (`BOXES_RESOLVE_CS`)**: sums the 16 stripes per
//!    instance into 8-byte `u64` results aligned with `crate::query::Answers`
//!    and `ResolveQueryData`, clamps binary instances to `{0, 1}`, zeroes the
//!    counter stripes in place for reuse, copies the `N` `u64` counts to a
//!    persistently mapped read-back buffer, and schedules deferred landing
//!    writes (`Written::Own(0)` + `Written::Add`) matching `crate::query`.
//!
//! # Command-list state restoration contract
//!
//! [`Batcher::flush`] modifies the following state on `list` when it returns
//! `true`:
//! - Pipeline state (`SetPipelineState`)
//! - Graphics root signature and root descriptors 0–1
//! - Compute root signature and root parameters 0–2
//! - Input-assembler primitive topology (`D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST`)
//! - Viewport 0 and scissor rect 0
//! - Variable-rate shading state (reset to `1x1` when Tier-1 VRS is active)
//!
//! It does **not** call `SetDescriptorHeaps`, `OMSetRenderTargets`,
//! `IASetVertexBuffers`, or `IASetIndexBuffer`: the active read-only DSV and
//! title descriptor heaps remain untouched. Callers should invoke
//! `State::after_foreign(list)` (or invalidate cached host PSO, root
//! signatures, topology, and shading rate) whenever [`Batcher::flush`] returns
//! `true`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, s};

use crate::barriers::{
    ACCESS_COPY_SOURCE, ACCESS_UNORDERED_ACCESS, SYNC_COMPUTE_SHADING, SYNC_COPY,
};
use crate::host::{FastMap, Host, HostList};
use crate::hostmem::Pool;

/// Native GFX10 32-bit FNV-1a program ID of the title's occlusion-box vertex shader.
pub(crate) const BOX_VERTEX_ID: u32 = 0x9a60_501b;
/// Native GFX10 32-bit FNV-1a program ID of the title's occlusion-box pixel shader.
pub(crate) const BOX_PIXEL_ID: u32 = 0xa97a_22ce;
/// Index count of a single closed unit box (6 faces x 2 triangles x 3 vertices).
pub(crate) const BOX_INDEX_COUNT: u32 = 36;
/// Maximum occlusion-box draws coalesced into a single instanced pass.
pub(crate) const MAX_BATCH: usize = 256;

/// Tile-hashed counter stripes per instance to spread atomic traffic across cache lines.
const COUNTER_STRIPES: usize = 16;
const COUNTER_WORDS: usize = MAX_BATCH * COUNTER_STRIPES;
const COUNTER_BYTES: u64 = (COUNTER_WORDS * 4) as u64;
const RESOLVED_OFFSET: u64 = COUNTER_BYTES;
const SCRATCH_BYTES: u64 = 64 * 1024;
const UPLOAD_CHUNK_BYTES: u64 = 64 * 1024;
const READBACK_SLOTS: usize = 8192;
const READBACK_CHUNK_BYTES: u64 = (READBACK_SLOTS * 8) as u64;
const MAX_POOLED_CHUNKS: usize = 16;
const RESOLVE_CONSTANTS: u32 = 12;

/// `D3D12_BARRIER_SYNC_PIXEL_SHADING` bit (matches `crate::barriers`).
const SYNC_PIXEL_SHADING: u32 = 0x10;

/// Per-instance flag bits consumed by `BOXES_VS`.
const INSTANCE_FLAG_BINARY: u32 = 1 << 0;
const INSTANCE_FLAG_UNIT_01: u32 = 1 << 1;

/// Eight corners of the canonical unit cube `[-1, 1]^3`.
/// Corner index bits: bit 0 = `+X`, bit 1 = `+Y`, bit 2 = `+Z`.
#[allow(dead_code)]
pub(crate) const UNIT_BOX_CORNERS: [[f32; 3]; 8] = [
    [-1.0, -1.0, -1.0],
    [1.0, -1.0, -1.0],
    [-1.0, 1.0, -1.0],
    [1.0, 1.0, -1.0],
    [-1.0, -1.0, 1.0],
    [1.0, -1.0, 1.0],
    [-1.0, 1.0, 1.0],
    [1.0, 1.0, 1.0],
];

/// Procedural 36-vertex triangle-list index table for the unit cube, matching
/// `BOX_INDICES` in `BOXES_VS` verbatim.
///
/// Wound clockwise when viewed from outside in D3D left-handed clip space so
/// `cross(v1 - v0, v2 - v0)` points strictly outward on all 12 triangles and
/// every undirected edge forms a watertight opposing half-edge pair.
#[allow(dead_code)]
pub(crate) const UNIT_BOX_INDICES: [u8; 36] = [
    // -Z face (outward normal (0, 0, -1))
    0, 2, 3, 0, 3, 1,
    // +Z face (outward normal (0, 0, +1))
    5, 7, 6, 5, 6, 4,
    // -X face (outward normal (-1, 0, 0))
    4, 6, 2, 4, 2, 0,
    // +X face (outward normal (+1, 0, 0))
    1, 3, 7, 1, 7, 5,
    // -Y face (outward normal (0, -1, 0))
    4, 0, 1, 4, 1, 5,
    // +Y face (outward normal (0, +1, 0))
    2, 6, 7, 2, 7, 3,
];

// ---------------------------------------------------------------------------
// Opt-in & live-toggleable switch (`VICTORY_OCCLUSION_BATCH`, default OFF).
// ---------------------------------------------------------------------------

static ENABLED_INIT: OnceLock<()> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);

fn parse_enabled(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

#[cold]
fn init_enabled() {
    ENABLED_INIT.get_or_init(|| {
        let on = parse_enabled(std::env::var("VICTORY_OCCLUSION_BATCH").ok().as_deref());
        ENABLED.store(on, Ordering::Relaxed);
        if on {
            tracing::info!(
                "occlusion_boxes: instanced early-Z box batching enabled (VICTORY_OCCLUSION_BATCH)"
            );
        }
    });
}

/// Whether instanced early-Z occlusion-box batching is currently enabled
/// (`VICTORY_OCCLUSION_BATCH`, opt-in default OFF, live-toggleable via
/// [`set_enabled`]).
#[inline]
#[allow(dead_code)]
pub(crate) fn enabled() -> bool {
    if ENABLED_INIT.get().is_none() {
        init_enabled();
    }
    ENABLED.load(Ordering::Relaxed)
}

/// Live-toggles instanced early-Z occlusion-box batching at runtime.
#[allow(dead_code)]
pub(crate) fn set_enabled(on: bool) {
    let _ = enabled();
    ENABLED.store(on, Ordering::Relaxed);
    tracing::info!(on, "occlusion_boxes: live toggle updated");
}

// ---------------------------------------------------------------------------
// Shader ID & draw-shape matchers.
// ---------------------------------------------------------------------------

/// 32-bit FNV-1a over a native GFX10 shader's machine-code bytes.
#[allow(dead_code)]
pub(crate) fn program_id(code: &[u8]) -> u32 {
    code.iter()
        .fold(0x811c_9dc5u32, |h, &b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

/// Returns `true` iff `(vs_id, ps_id)` matches the title's occlusion-box
/// shader pair (`BOX_VERTEX_ID`, `BOX_PIXEL_ID`).
#[allow(dead_code)]
pub(crate) fn is_box_shader_pair(vs_id: u32, ps_id: u32) -> bool {
    vs_id == BOX_VERTEX_ID && ps_id == BOX_PIXEL_ID
}

/// Inspects a console shader container's native GFX10 programs for `expected`.
#[allow(dead_code)]
pub(crate) fn container_has_program_id(container: &[u8], expected: u32) -> bool {
    let Ok(parsed) = victory_shader::Container::parse(container) else {
        return false;
    };
    let Some(part) = parsed.part(victory_shader::FourCC::DXIL) else {
        return false;
    };
    let Ok(programs) = victory_shader::native_programs(part.data) else {
        return false;
    };
    programs.iter().any(|p| program_id(&p.code) == expected)
}

/// Returns `true` iff the console `(vs_container, ps_container)` pair carries
/// the title's occlusion-box native shader pair.
#[allow(dead_code)]
pub(crate) fn is_box_container_pair(vs_container: &[u8], ps_container: &[u8]) -> bool {
    container_has_program_id(vs_container, BOX_VERTEX_ID)
        && container_has_program_id(ps_container, BOX_PIXEL_ID)
}

/// Validates every draw-call precondition for occlusion-box batching:
/// exact box shader pair, 36-index single-instance draw starting at instance 0,
/// zero render targets, read-only depth stencil, and a single open occlusion query.
#[allow(dead_code)]
pub(crate) fn is_box_draw_eligible(
    vs_id: u32,
    ps_id: u32,
    index_count: u32,
    instance_count: u32,
    first_instance: u32,
    rtv_count: u32,
    depth_write_enabled: bool,
    single_open_query: bool,
) -> bool {
    is_box_shader_pair(vs_id, ps_id)
        && index_count == BOX_INDEX_COUNT
        && instance_count == 1
        && first_instance == 0
        && rtv_count == 0
        && !depth_write_enabled
        && single_open_query
}

/// Whether `format` is a concrete D3D12 depth-stencil format supported by our
/// early-Z PSO variants.
pub(crate) fn supported_dsv_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_D32_FLOAT
            | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            | DXGI_FORMAT_D24_UNORM_S8_UINT
            | DXGI_FORMAT_D16_UNORM
    )
}

/// Whether `func` is a valid D3D12 depth comparison function (covers both
/// reverse-Z `GREATER_EQUAL`/`GREATER` and standard `LESS_EQUAL`/`LESS`).
pub(crate) fn supported_depth_func(func: D3D12_COMPARISON_FUNC) -> bool {
    matches!(func.0, 1..=8)
}

/// Whether `cull` is a valid D3D12 rasterizer cull mode (`NONE`, `FRONT`, `BACK`).
pub(crate) fn supported_cull_mode(cull: D3D12_CULL_MODE) -> bool {
    matches!(
        cull,
        D3D12_CULL_MODE_NONE | D3D12_CULL_MODE_FRONT | D3D12_CULL_MODE_BACK
    )
}

/// Transposes a 4x4 matrix between column-major and row-major layouts.
#[allow(dead_code)]
pub(crate) fn transpose_4x4(m: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    [
        [m[0][0], m[1][0], m[2][0], m[3][0]],
        [m[0][1], m[1][1], m[2][1], m[3][1]],
        [m[0][2], m[1][2], m[2][2], m[3][2]],
        [m[0][3], m[1][3], m[2][3], m[3][3]],
    ]
}

// ---------------------------------------------------------------------------
// Pure D3D12 FXC shaders (`vs_5_1`, `[earlydepthstencil]` `ps_5_1`, `cs_5_1`).
// ---------------------------------------------------------------------------

const BOXES_VS: &str = r#"
struct BoxInstance {
    float4 row0;
    float4 row1;
    float4 row2;
    float4 row3;
    uint flags;
    uint pad0;
    uint pad1;
    uint pad2;
};

StructuredBuffer<BoxInstance> g_instances : register(t0);

static const uint BOX_INDICES[36] = {
    0u, 2u, 3u,  0u, 3u, 1u,
    5u, 7u, 6u,  5u, 6u, 4u,
    4u, 6u, 2u,  4u, 2u, 0u,
    1u, 3u, 7u,  1u, 7u, 5u,
    4u, 0u, 1u,  4u, 1u, 5u,
    2u, 6u, 7u,  2u, 7u, 3u
};

struct VSOut {
    float4 pos : SV_Position;
    nointerpolation uint inst_id : TEXCOORD0;
};

VSOut main(uint vertex_id : SV_VertexID, uint instance_id : SV_InstanceID) {
    uint corner = vertex_id < 36u ? BOX_INDICES[vertex_id] : 0u;
    float3 local_pos = float3(
        (corner & 1u) != 0u ? 1.0f : -1.0f,
        (corner & 2u) != 0u ? 1.0f : -1.0f,
        (corner & 4u) != 0u ? 1.0f : -1.0f
    );
    BoxInstance inst = g_instances[instance_id];
    if ((inst.flags & 2u) != 0u) {
        local_pos = local_pos * 0.5f + 0.5f;
    }
    float4 p = float4(local_pos, 1.0f);
    VSOut o;
    o.pos = float4(
        dot(inst.row0, p),
        dot(inst.row1, p),
        dot(inst.row2, p),
        dot(inst.row3, p)
    );
    o.inst_id = (instance_id & 0xFFu) | ((inst.flags & 1u) << 31u);
    return o;
}
"#;

const BOXES_PS: &str = r#"
RWStructuredBuffer<uint> g_counters : register(u0);

struct PSIn {
    float4 pos : SV_Position;
    nointerpolation uint inst_id : TEXCOORD0;
};

[earlydepthstencil]
void main(PSIn input) {
    uint inst = input.inst_id & 0xFFu;
    if ((input.inst_id & 0x80000000u) != 0u) {
        // Binary mode only checks non-zero: pin to one canonical stripe per
        // instance so the first visible pixel silences all later tiles via L1/L2.
        uint slot = (((inst * 7u) & 15u) << 8u) + inst;
        if (g_counters[slot] == 0u) {
            InterlockedOr(g_counters[slot], 1u);
        }
    } else {
        uint2 tile = uint2(input.pos.xy) >> 3u;
        // Permute stripe by odd multiplier `7u` per instance so overlapping boxes
        // in the same 8x8 tile hit distinct 64B cache lines instead of contending.
        uint stripe = (tile.x + tile.y * 5u + inst * 7u) & 15u;
        uint slot = (stripe << 8u) + inst;
        InterlockedAdd(g_counters[slot], 1u);
    }
}
"#;

const BOXES_RESOLVE_CS: &str = r#"
cbuffer ResolveParams : register(b0) {
    uint count;
    uint clear_only;
    uint pad0;
    uint pad1;
    uint4 binary_bits_lo;
    uint4 binary_bits_hi;
};

RWStructuredBuffer<uint> g_counters : register(u0);
RWStructuredBuffer<uint> g_resolved : register(u1);

bool is_binary_instance(uint i) {
    uint w = i >> 5u;
    uint mask = 1u << (i & 31u);
    uint4 v = (w < 4u) ? binary_bits_lo : binary_bits_hi;
    uint c = w & 3u;
    uint word = (c == 0u) ? v.x : ((c == 1u) ? v.y : ((c == 2u) ? v.z : v.w));
    return (word & mask) != 0u;
}

[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint inst = id.x;
    if (inst >= count) {
        return;
    }
    if (clear_only != 0u) {
        [unroll]
        for (uint s = 0u; s < 16u; ++s) {
            g_counters[(s << 8u) + inst] = 0u;
        }
        return;
    }
    uint vals[16];
    uint sum_lo = 0u;
    uint sum_hi = 0u;
    [unroll]
    for (uint s = 0u; s < 16u; ++s) {
        uint val = g_counters[(s << 8u) + inst];
        vals[s] = val;
        uint next_lo = sum_lo + val;
        if (next_lo < sum_lo) {
            sum_hi += 1u;
        }
        sum_lo = next_lo;
    }
    // Only clear non-zero stripes so occluded/binary boxes avoid 15-16 dirty L2 writes.
    [unroll]
    for (uint s = 0u; s < 16u; ++s) {
        if (vals[s] != 0u) {
            g_counters[(s << 8u) + inst] = 0u;
        }
    }
    if (is_binary_instance(inst)) {
        sum_lo = (sum_lo != 0u || sum_hi != 0u) ? 1u : 0u;
        sum_hi = 0u;
    }
    uint out_at = inst * 2u;
    g_resolved[out_at] = sum_lo;
    g_resolved[out_at + 1u] = sum_hi;
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct GpuBoxInstance {
    mvp: [[f32; 4]; 4],
    flags: u32,
    pad: [u32; 3],
}
const _: () = assert!(size_of::<GpuBoxInstance>() == 80);

impl GpuBoxInstance {
    fn from_draw(draw: &BoxDraw) -> Self {
        let mut flags = 0u32;
        if draw.binary {
            flags |= INSTANCE_FLAG_BINARY;
        }
        if draw.unit_01 {
            flags |= INSTANCE_FLAG_UNIT_01;
        }
        Self {
            mvp: draw.mvp,
            flags,
            pad: [0; 3],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ResolveParams {
    count: u32,
    clear_only: u32,
    pad0: u32,
    pad1: u32,
    binary_bits: [u32; 8],
}
const _: () = assert!(size_of::<ResolveParams>() == 48);
const _: () = assert!(size_of::<ResolveParams>() == RESOLVE_CONSTANTS as usize * 4);

impl ResolveParams {
    fn clear_all() -> Self {
        Self {
            count: MAX_BATCH as u32,
            clear_only: 1,
            pad0: 0,
            pad1: 0,
            binary_bits: [0; 8],
        }
    }

    fn for_draws(draws: &[BoxDraw]) -> Self {
        let mut binary_bits = [0u32; 8];
        for (i, draw) in draws.iter().enumerate().take(MAX_BATCH) {
            if draw.binary {
                binary_bits[i / 32] |= 1u32 << (i % 32);
            }
        }
        Self {
            count: draws.len().min(MAX_BATCH) as u32,
            clear_only: 0,
            pad0: 0,
            pad1: 0,
            binary_bits,
        }
    }

    fn as_words(&self) -> [u32; RESOLVE_CONSTANTS as usize] {
        [
            self.count,
            self.clear_only,
            self.pad0,
            self.pad1,
            self.binary_bits[0],
            self.binary_bits[1],
            self.binary_bits[2],
            self.binary_bits[3],
            self.binary_bits[4],
            self.binary_bits[5],
            self.binary_bits[6],
            self.binary_bits[7],
        ]
    }
}

// ---------------------------------------------------------------------------
// Pipeline state keys, batch state, and per-draw record.
// ---------------------------------------------------------------------------

/// Cache key for compiled early-Z occlusion-box graphics PSO variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PsoKey {
    pub(crate) dsv_format: i32,
    pub(crate) depth_func: i32,
    pub(crate) cull_mode: i32,
    pub(crate) sample_count: u32,
    pub(crate) front_ccw: bool,
}

impl PsoKey {
    #[allow(dead_code)]
    pub(crate) fn new(
        dsv_format: DXGI_FORMAT,
        depth_func: D3D12_COMPARISON_FUNC,
        cull_mode: D3D12_CULL_MODE,
        sample_count: u32,
        front_ccw: bool,
    ) -> Self {
        Self {
            dsv_format: dsv_format.0,
            depth_func: depth_func.0,
            cull_mode: cull_mode.0,
            sample_count,
            front_ccw,
        }
    }
}

/// Bit-exact viewport snapshot so `BatchState` compares with `Eq` safely.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ViewportKey {
    bits: [u32; 6],
}

impl ViewportKey {
    #[allow(dead_code)]
    pub(crate) fn from_viewport(vp: &D3D12_VIEWPORT) -> Self {
        Self {
            bits: [
                vp.TopLeftX.to_bits(),
                vp.TopLeftY.to_bits(),
                vp.Width.to_bits(),
                vp.Height.to_bits(),
                vp.MinDepth.to_bits(),
                vp.MaxDepth.to_bits(),
            ],
        }
    }

    pub(crate) fn to_viewport(self) -> D3D12_VIEWPORT {
        D3D12_VIEWPORT {
            TopLeftX: f32::from_bits(self.bits[0]),
            TopLeftY: f32::from_bits(self.bits[1]),
            Width: f32::from_bits(self.bits[2]),
            Height: f32::from_bits(self.bits[3]),
            MinDepth: f32::from_bits(self.bits[4]),
            MaxDepth: f32::from_bits(self.bits[5]),
        }
    }
}

/// Bit-exact scissor rectangle snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ScissorKey {
    rect: [i32; 4],
}

impl ScissorKey {
    #[allow(dead_code)]
    pub(crate) fn from_rect(r: &RECT) -> Self {
        Self {
            rect: [r.left, r.top, r.right, r.bottom],
        }
    }

    pub(crate) fn to_rect(self) -> RECT {
        RECT {
            left: self.rect[0],
            top: self.rect[1],
            right: self.rect[2],
            bottom: self.rect[3],
        }
    }
}

/// Fixed-function state that every draw in a coalesced batch must share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BatchState {
    /// Bound depth-stencil view handle or depth resource identity (0 = none).
    pub(crate) dsv_handle: u64,
    pub(crate) pso: PsoKey,
    pub(crate) viewport: ViewportKey,
    pub(crate) scissor: ScissorKey,
    pub(crate) depth_write_enabled: bool,
    pub(crate) rtv_count: u32,
}

impl BatchState {
    /// Returns `true` when this state is safe for early-Z instanced batching.
    ///
    /// Exact sample counts require single-sample targets (`sample_count == 1`);
    /// binary occlusion also supports 2x/4x/8x MSAA because `[earlydepthstencil]`
    /// invokes the pixel shader iff at least one sample passes depth test.
    pub(crate) fn is_supported(&self, binary: bool) -> bool {
        self.dsv_handle != 0
            && self.rtv_count == 0
            && !self.depth_write_enabled
            && supported_dsv_format(DXGI_FORMAT(self.pso.dsv_format))
            && supported_depth_func(D3D12_COMPARISON_FUNC(self.pso.depth_func))
            && supported_cull_mode(D3D12_CULL_MODE(self.pso.cull_mode))
            && (self.pso.sample_count == 1
                || (binary && matches!(self.pso.sample_count, 2 | 4 | 8)))
    }
}

/// One queued occlusion-box draw inside a [`Batcher`].
#[derive(Clone)]
pub(crate) struct BoxDraw {
    /// Row-major clip-from-box 4x4 transform:
    /// `clip = [dot(mvp[0], p), dot(mvp[1], p), dot(mvp[2], p), dot(mvp[3], p)]`.
    pub(crate) mvp: [[f32; 4]; 4],
    /// Address of the `AtomicU64` slot inside `crate::query::Answers` (`0` = no writeback).
    pub(crate) answer_ptr: usize,
    /// Query index in the title's occlusion query heap (for diagnostics / correlation).
    #[allow(dead_code)]
    pub(crate) query_slot: u32,
    /// Owning `crate::query::Answers` retained on `list.queries().hold(...)` until landing.
    pub(crate) answers: Option<Arc<crate::query::Answers>>,
    /// True when the query began fresh on this list and must zero its answer before adding.
    pub(crate) fresh: bool,
    /// True for binary occlusion (`0` or `1`); false for passing sample count.
    pub(crate) binary: bool,
    /// True when local cube corners span `[0, 1]^3`; false for canonical `[-1, 1]^3`.
    pub(crate) unit_01: bool,
}

/// Pure classification result for a candidate occlusion-box draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum QueueAction {
    /// Appends cleanly to the open batch (remaining below [`MAX_BATCH`]).
    Batched,
    /// Appends to the open batch and fills [`MAX_BATCH`], triggering an immediate flush.
    BatchedFull,
    /// State differs from the open batch: flush the open batch first, then start a new one.
    FlushThenBatch,
    /// Batching disabled or state/MSAA/DSV unsupported: flush any open batch and fall back.
    Fallback,
}

// ---------------------------------------------------------------------------
// Global compiled shaders, root signatures, and cached graphics PSO variants.
// ---------------------------------------------------------------------------

struct Pipelines {
    graphics_root: ID3D12RootSignature,
    resolve_root: ID3D12RootSignature,
    resolve_pso: ID3D12PipelineState,
    vs_bc: Vec<u8>,
    ps_bc: Vec<u8>,
    graphics_psos: Mutex<FastMap<PsoKey, Option<ID3D12PipelineState>>>,
}

// SAFETY: D3D12 root signatures and PSOs are free-threaded; the PSO map is
// guarded by a mutex.
unsafe impl Send for Pipelines {}
// SAFETY: as above.
unsafe impl Sync for Pipelines {}

static PIPELINES: OnceLock<Option<Pipelines>> = OnceLock::new();

fn root_param_visible_descriptor(
    parameter_type: D3D12_ROOT_PARAMETER_TYPE,
    shader_register: u32,
    visibility: D3D12_SHADER_VISIBILITY,
) -> D3D12_ROOT_PARAMETER {
    D3D12_ROOT_PARAMETER {
        ParameterType: parameter_type,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR {
                ShaderRegister: shader_register,
                RegisterSpace: 0,
            },
        },
        ShaderVisibility: visibility,
    }
}

fn build_pipelines(device: &ID3D12Device) -> windows::core::Result<Pipelines> {
    let vs_bc = crate::host::compile(BOXES_VS, s!("main"), s!("vs_5_1"))?;
    let ps_bc = crate::host::compile(BOXES_PS, s!("main"), s!("ps_5_1"))?;
    let cs_bc = crate::host::compile(BOXES_RESOLVE_CS, s!("main"), s!("cs_5_1"))?;

    let gfx_params = [
        root_param_visible_descriptor(
            D3D12_ROOT_PARAMETER_TYPE_SRV,
            0,
            D3D12_SHADER_VISIBILITY_VERTEX,
        ),
        root_param_visible_descriptor(
            D3D12_ROOT_PARAMETER_TYPE_UAV,
            0,
            D3D12_SHADER_VISIBILITY_PIXEL,
        ),
    ];
    let graphics_root = crate::host::root_signature_from_params(device, &gfx_params)?;

    let cs_params = [
        crate::host::root_param_constants(0, RESOLVE_CONSTANTS),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 1),
    ];
    let resolve_root = crate::host::root_signature_from_params(device, &cs_params)?;

    // SAFETY: `resolve_root` and `cs_bc` live through pipeline creation;
    // `transmute_copy` borrows the COM pointer without taking ownership.
    let resolve_pso = unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&resolve_root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: cs_bc.as_ptr().cast(),
                BytecodeLength: cs_bc.len(),
            },
            ..Default::default()
        })?
    };

    crate::host::name(&graphics_root, || "occlusion boxes graphics root".into());
    crate::host::name(&resolve_root, || "occlusion boxes resolve root".into());
    crate::host::name(&resolve_pso, || "occlusion boxes resolve pso".into());

    Ok(Pipelines {
        graphics_root,
        resolve_root,
        resolve_pso,
        vs_bc,
        ps_bc,
        graphics_psos: Mutex::new(FastMap::default()),
    })
}

fn pipelines() -> Option<&'static Pipelines> {
    PIPELINES
        .get_or_init(|| {
            let host = crate::host::host()?;
            match build_pipelines(&host.device) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "occlusion_boxes: shader/root pipeline init failed; falling back to per-draw queries"
                    );
                    None
                }
            }
        })
        .as_ref()
}

impl Pipelines {
    fn graphics_pso(&self, device: &ID3D12Device, key: PsoKey) -> Option<ID3D12PipelineState> {
        {
            let guard = self.graphics_psos.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.get(&key) {
                return cached.clone();
            }
        }
        // Build the PSO outside the map lock so concurrent recording threads do not stall,
        // and release any raced duplicate outside the lock as well.
        let mut made = self.create_graphics_pso(device, key);
        let result = {
            let mut guard = self.graphics_psos.lock().unwrap_or_else(|e| e.into_inner());
            guard.entry(key).or_insert_with(|| made.take()).clone()
        };
        drop(made);
        result
    }

    fn create_graphics_pso(
        &self,
        device: &ID3D12Device,
        key: PsoKey,
    ) -> Option<ID3D12PipelineState> {
        let mut blend = D3D12_BLEND_DESC::default();
        for rt in &mut blend.RenderTarget {
            rt.RenderTargetWriteMask = 0;
        }
        // SAFETY: `self.graphics_root`, `self.vs_bc`, and `self.ps_bc` live
        // through pipeline creation; `transmute_copy` borrows the COM pointer.
        let result: windows::core::Result<ID3D12PipelineState> = unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.graphics_root),
                VS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: self.vs_bc.as_ptr().cast(),
                    BytecodeLength: self.vs_bc.len(),
                },
                PS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: self.ps_bc.as_ptr().cast(),
                    BytecodeLength: self.ps_bc.len(),
                },
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE(key.cull_mode),
                    FrontCounterClockwise: key.front_ccw.into(),
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                    DepthFunc: D3D12_COMPARISON_FUNC(key.depth_func),
                    StencilEnable: false.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 0,
                RTVFormats: [DXGI_FORMAT_UNKNOWN; 8],
                DSVFormat: DXGI_FORMAT(key.dsv_format),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: key.sample_count,
                    Quality: 0,
                },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState(&desc)
        };
        match result {
            Ok(pso) => {
                crate::host::name(&pso, || {
                    format!(
                        "occlusion boxes pso dsv={} func={} cull={} msaa={}",
                        key.dsv_format, key.depth_func, key.cull_mode, key.sample_count
                    )
                });
                Some(pso)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    ?key,
                    "occlusion_boxes: graphics PSO creation failed; falling back to per-draw queries"
                );
                None
            }
        }
    }
}

/// Optional startup warmup after the host device is published.
#[allow(dead_code)]
pub(crate) fn prewarm() -> bool {
    enabled() && pipelines().is_some()
}

/// Returns `true` when batching is enabled and shaders/pipelines are ready.
#[allow(dead_code)]
pub(crate) fn ready() -> bool {
    enabled() && pipelines().is_some()
}

// ---------------------------------------------------------------------------
// Bounded buffer pools + fence-safe list leases.
// ---------------------------------------------------------------------------

struct BufferPool<T> {
    idle: Mutex<Vec<T>>,
}

impl<T> BufferPool<T> {
    const fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
        }
    }

    fn acquire(&self, make: impl FnOnce() -> Option<T>) -> Option<T> {
        let pooled = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        // Never hold the pool lock across a D3D12 resource allocation.
        pooled.or_else(make)
    }

    fn recycle(&self, item: T, retire: impl FnOnce(T)) {
        let excess = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if idle.len() < MAX_POOLED_CHUNKS {
                idle.push(item);
                None
            } else {
                Some(item)
            }
        };
        if let Some(overflow) = excess {
            retire(overflow);
        }
    }
}

struct UploadChunk {
    resource: ID3D12Resource,
    data: *mut u8,
    gpu_va: u64,
}
// SAFETY: D3D12 resources are free-threaded; mapped writes occur exclusively
// while owned by one recording Batcher before GPU submission.
unsafe impl Send for UploadChunk {}
// SAFETY: shared only via Arc whose exclusive write cursor lives in Batcher;
// the list holds its Arc clone solely to keep the resource alive until landing.
unsafe impl Sync for UploadChunk {}

struct CounterChunk {
    resource: ID3D12Resource,
    gpu_va: u64,
    needs_clear: AtomicBool,
}
// SAFETY: D3D12 resources are free-threaded; `needs_clear` is atomic.
unsafe impl Send for CounterChunk {}
// SAFETY: as above.
unsafe impl Sync for CounterChunk {}

struct ReadbackChunk {
    resource: ID3D12Resource,
    data: *const u64,
}
// SAFETY: D3D12 resources are free-threaded; `data` is a persistent read-back
// mapping read only after the GPU submission lands (`Written::Add`).
unsafe impl Send for ReadbackChunk {}
// SAFETY: as above.
unsafe impl Sync for ReadbackChunk {}

static UPLOAD_POOL: BufferPool<UploadChunk> = BufferPool::new();
static COUNTER_POOL: BufferPool<CounterChunk> = BufferPool::new();
static READBACK_POOL: BufferPool<ReadbackChunk> = BufferPool::new();

struct UploadLease(std::mem::ManuallyDrop<UploadChunk>);
impl UploadLease {
    fn new(chunk: UploadChunk) -> Self {
        Self(std::mem::ManuallyDrop::new(chunk))
    }

    fn chunk(&self) -> &UploadChunk {
        &self.0
    }
}
impl Drop for UploadLease {
    fn drop(&mut self) {
        // SAFETY: `Drop` runs exactly once after all `Arc<UploadLease>` clones
        // (including `HostList`'s post-landing hold) have been released.
        let chunk = unsafe { std::mem::ManuallyDrop::take(&mut self.0) };
        UPLOAD_POOL.recycle(chunk, |c| crate::host::retire(c.resource));
    }
}

struct CounterLease(std::mem::ManuallyDrop<CounterChunk>);
impl CounterLease {
    fn new(chunk: CounterChunk) -> Self {
        Self(std::mem::ManuallyDrop::new(chunk))
    }

    fn chunk(&self) -> &CounterChunk {
        &self.0
    }
}
impl Drop for CounterLease {
    fn drop(&mut self) {
        // SAFETY: `Drop` runs exactly once after all `Arc<CounterLease>` clones
        // (including `HostList`'s post-landing hold) have been released.
        let chunk = unsafe { std::mem::ManuallyDrop::take(&mut self.0) };
        COUNTER_POOL.recycle(chunk, |c| crate::host::retire(c.resource));
    }
}

struct ReadbackLease(std::mem::ManuallyDrop<ReadbackChunk>);
impl ReadbackLease {
    fn new(chunk: ReadbackChunk) -> Self {
        Self(std::mem::ManuallyDrop::new(chunk))
    }

    fn chunk(&self) -> &ReadbackChunk {
        &self.0
    }
}
impl Drop for ReadbackLease {
    fn drop(&mut self) {
        // SAFETY: `Drop` runs exactly once after all `Arc<ReadbackLease>` clones
        // (including `HostList`'s post-landing hold and `Written::Add`) finish.
        let chunk = unsafe { std::mem::ManuallyDrop::take(&mut self.0) };
        READBACK_POOL.recycle(chunk, |c| crate::host::retire(c.resource));
    }
}

fn alloc_upload_chunk(host: &Host) -> Option<UploadChunk> {
    UPLOAD_POOL.acquire(|| {
        let (resource, data) = host.upload_buffer(Pool::Upload, UPLOAD_CHUNK_BYTES)?;
        // SAFETY: live D3D12 buffer returned by `upload_buffer`.
        let gpu_va = unsafe { resource.GetGPUVirtualAddress() };
        crate::host::name(&resource, || "occlusion box instances".into());
        Some(UploadChunk {
            resource,
            data,
            gpu_va,
        })
    })
}

fn alloc_counter_chunk(host: &Host) -> Option<CounterChunk> {
    COUNTER_POOL.acquire(|| {
        let resource = host.uav_buffer(Pool::Bind, SCRATCH_BYTES)?;
        // SAFETY: live D3D12 buffer returned by `uav_buffer`.
        let gpu_va = unsafe { resource.GetGPUVirtualAddress() };
        crate::host::name(&resource, || "occlusion box counters".into());
        Some(CounterChunk {
            resource,
            gpu_va,
            needs_clear: AtomicBool::new(true),
        })
    })
}

fn alloc_readback_chunk(host: &Host) -> Option<ReadbackChunk> {
    READBACK_POOL.acquire(|| {
        let resource = host.read_back_buffer(Pool::ReadBack, READBACK_CHUNK_BYTES)?;
        let mut ptr = std::ptr::null_mut();
        // SAFETY: live read-back buffer; stays persistently mapped until dropped
        // after GPU completion (`query::Chunk` model).
        if let Err(e) = unsafe { resource.Map(0, None, Some(&mut ptr)) } {
            tracing::warn!(error = %e, "occlusion_boxes: failed to map readback buffer");
            crate::host::retire(resource);
            return None;
        }
        crate::host::name(&resource, || "occlusion box readback".into());
        Some(ReadbackChunk {
            resource,
            data: ptr.cast::<u64>(),
        })
    })
}

// ---------------------------------------------------------------------------
// Enhanced buffer barrier helper (matches `crate::barriers::Buffer`).
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct BufferBarrier {
    sync: [u32; 2],
    access: [u32; 2],
    resource: *mut core::ffi::c_void,
    offset: u64,
    size: u64,
}
const _: () = assert!(size_of::<BufferBarrier>() == size_of::<D3D12_BUFFER_BARRIER>());

fn emit_buffer_barrier(
    list: &HostList,
    resource: &ID3D12Resource,
    sync: [u32; 2],
    access: [u32; 2],
) {
    let barrier = BufferBarrier {
        sync,
        access,
        resource: resource.as_raw(),
        offset: 0,
        size: u64::MAX,
    };
    let group = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_BUFFER,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pBufferBarriers: (&barrier as *const BufferBarrier).cast(),
        },
    };
    // SAFETY: `BufferBarrier` has the exact ABI layout of `D3D12_BUFFER_BARRIER`,
    // `resource` is kept alive by `list`, and `list.list7` is open.
    unsafe { list.list7.Barrier(&[group]) };
}

// ---------------------------------------------------------------------------
// Per-command-list batch accumulator (`Batcher`).
// ---------------------------------------------------------------------------

struct ActiveUpload {
    lease: Arc<UploadLease>,
    used: usize,
}

struct ActiveReadback {
    lease: Arc<ReadbackLease>,
    used_slots: usize,
}

/// Per-command-list accumulator for consecutive early-Z occlusion-box draws.
///
/// Accumulates up to [`MAX_BATCH`] draws sharing the same [`BatchState`].
/// Flush via [`Batcher::flush`] before any non-box draw, render-target /
/// viewport / scissor change, query close, or command-list close.
#[derive(Default)]
pub(crate) struct Batcher {
    draws: Vec<BoxDraw>,
    state: Option<BatchState>,
    open_pso: Option<ID3D12PipelineState>,
    active_list_id: u64,
    counters: [Option<Arc<CounterLease>>; 2],
    counter_used_on_list: [bool; 2],
    counter_next: usize,
    upload: Option<ActiveUpload>,
    readback: Option<ActiveReadback>,
}

static BATCHES_FLUSHED: AtomicU64 = AtomicU64::new(0);
static BOXES_BATCHED: AtomicU64 = AtomicU64::new(0);

impl Batcher {
    #[allow(dead_code)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Number of queued occlusion-box draws waiting for flush.
    #[allow(dead_code)]
    pub(crate) fn pending(&self) -> usize {
        self.draws.len()
    }

    /// Whether no draws are currently queued.
    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }

    /// The shared state of the currently open batch, if any.
    #[allow(dead_code)]
    pub(crate) fn active_state(&self) -> Option<&BatchState> {
        self.state.as_ref()
    }

    /// Classifies how `draw` under `state` interacts with the open batch.
    #[allow(dead_code)]
    pub(crate) fn classify(&self, state: &BatchState, draw: &BoxDraw) -> QueueAction {
        self.classify_with_enabled(enabled(), state, draw)
    }

    fn classify_with_enabled(
        &self,
        is_enabled: bool,
        state: &BatchState,
        draw: &BoxDraw,
    ) -> QueueAction {
        if !is_enabled || !state.is_supported(draw.binary) {
            return QueueAction::Fallback;
        }
        match self.state {
            Some(cur) if cur != *state => QueueAction::FlushThenBatch,
            Some(_) if self.draws.len() >= MAX_BATCH => QueueAction::FlushThenBatch,
            _ if self.draws.len() + 1 >= MAX_BATCH => QueueAction::BatchedFull,
            _ => QueueAction::Batched,
        }
    }

    /// Pure queue/coalesce/split driver used by [`Self::enqueue`] and unit tests.
    ///
    /// Flushes the open batch via `on_flush` whenever state changes, the batch
    /// hits [`MAX_BATCH`], or an ineligible draw forces fail-closed fallback.
    #[allow(dead_code)]
    pub(crate) fn push_or_split(
        &mut self,
        state: BatchState,
        draw: BoxDraw,
        mut on_flush: impl FnMut(&BatchState, &[BoxDraw]),
    ) -> bool {
        if !state.is_supported(draw.binary) {
            self.drain_with(&mut on_flush);
            return false;
        }
        if let Some(cur) = self.state
            && (cur != state || self.draws.len() >= MAX_BATCH)
        {
            self.drain_with(&mut on_flush);
        }
        if self.state.is_none() {
            self.state = Some(state);
        }
        self.draws.push(draw);
        if self.draws.len() >= MAX_BATCH {
            self.drain_with(&mut on_flush);
        }
        true
    }

    /// Drains any pending batch through `on_flush` without touching D3D12.
    #[allow(dead_code)]
    pub(crate) fn drain_with(&mut self, mut on_flush: impl FnMut(&BatchState, &[BoxDraw])) -> bool {
        let Some(state) = self.state.take() else {
            self.draws.clear();
            return false;
        };
        if self.draws.is_empty() {
            return false;
        }
        let draws = std::mem::take(&mut self.draws);
        on_flush(&state, &draws);
        true
    }

    /// Attempts to batch an occlusion-box draw onto `list`.
    ///
    /// Returns `true` if the draw was absorbed (flushing automatically if the
    /// batch reached [`MAX_BATCH`]). Returns `false` after flushing any prior
    /// open batch when batching is disabled, shaders/PSO are unavailable, or
    /// `state` is unsupported — the caller then executes the normal single
    /// title draw.
    ///
    /// Sets `*flushed = true` whenever a D3D12 batch flush occurred during this
    /// call so the caller knows to invoke `State::after_foreign(list)` (or
    /// restore PSO, root signatures, topology, and shading rate).
    #[allow(dead_code)]
    pub(crate) fn enqueue(
        &mut self,
        list: &HostList,
        state: BatchState,
        draw: BoxDraw,
        flushed: &mut bool,
    ) -> bool {
        if !enabled() || list.compute || !state.is_supported(draw.binary) {
            *flushed |= self.flush(list);
            return false;
        }
        let Some(host) = crate::host::host() else {
            *flushed |= self.flush(list);
            return false;
        };
        let Some(pipes) = pipelines() else {
            *flushed |= self.flush(list);
            return false;
        };
        let need_new_batch = self.state != Some(state) || self.draws.len() >= MAX_BATCH;
        if need_new_batch && self.state.is_some() {
            *flushed |= self.flush(list);
        }
        if self.state.is_none() {
            let Some(pso) = pipes.graphics_pso(&host.device, state.pso) else {
                return false;
            };
            self.state = Some(state);
            self.open_pso = Some(pso);
        }
        self.draws.push(draw);
        if self.draws.len() >= MAX_BATCH {
            *flushed |= self.flush(list);
        }
        true
    }

    /// Synchronizes per-list buffer leases with `list.id()`. If recording moved
    /// to a new `HostList`, releases this `Batcher`'s `Arc` handles (the prior
    /// `HostList` keeps its own `Arc` clones via `list.hold` until GPU landing).
    fn sync_list(&mut self, list: &HostList) {
        let id = list.id();
        if self.active_list_id != id {
            self.active_list_id = id;
            self.counters = [None, None];
            self.counter_used_on_list = [false, false];
            self.counter_next = 0;
            self.upload = None;
            self.readback = None;
        }
    }

    fn acquire_counter(&mut self, host: &Host, list: &HostList) -> Option<(Arc<CounterLease>, usize)> {
        let bank = self.counter_next;
        self.counter_next ^= 1;
        if let Some(existing) = &self.counters[bank] {
            return Some((Arc::clone(existing), bank));
        }
        let chunk = alloc_counter_chunk(host)?;
        let lease = Arc::new(CounterLease::new(chunk));
        list.keep(&lease.chunk().resource);
        list.hold(Box::new(Arc::clone(&lease)));
        self.counters[bank] = Some(Arc::clone(&lease));
        self.counter_used_on_list[bank] = false;
        Some((lease, bank))
    }

    fn reserve_upload(
        &mut self,
        host: &Host,
        list: &HostList,
        bytes: usize,
    ) -> Option<(u64, *mut u8)> {
        let aligned = bytes.max(1).next_multiple_of(256);
        let fits = self
            .upload
            .as_ref()
            .is_some_and(|u| u.used + aligned <= UPLOAD_CHUNK_BYTES as usize);
        if !fits {
            let chunk = alloc_upload_chunk(host)?;
            let lease = Arc::new(UploadLease::new(chunk));
            list.keep(&lease.chunk().resource);
            list.hold(Box::new(Arc::clone(&lease)));
            self.upload = Some(ActiveUpload { lease, used: 0 });
        }
        let active = self.upload.as_mut()?;
        let offset = active.used;
        active.used += aligned;
        let chunk = active.lease.chunk();
        // SAFETY: `offset + bytes <= UPLOAD_CHUNK_BYTES`, within the mapped upload buffer.
        let ptr = unsafe { chunk.data.add(offset) };
        Some((chunk.gpu_va + offset as u64, ptr))
    }

    fn reserve_readback(
        &mut self,
        host: &Host,
        list: &HostList,
        slots: usize,
    ) -> Option<(Arc<ReadbackLease>, usize)> {
        let fits = self
            .readback
            .as_ref()
            .is_some_and(|r| r.used_slots + slots <= READBACK_SLOTS);
        if !fits {
            let chunk = alloc_readback_chunk(host)?;
            let lease = Arc::new(ReadbackLease::new(chunk));
            list.keep(&lease.chunk().resource);
            list.hold(Box::new(Arc::clone(&lease)));
            self.readback = Some(ActiveReadback {
                lease,
                used_slots: 0,
            });
        }
        let active = self.readback.as_mut()?;
        let base = active.used_slots;
        active.used_slots += slots;
        Some((Arc::clone(&active.lease), base))
    }

    /// Whether any queued box draw targets `answer_ptr`.
    pub(crate) fn contains_answer(&self, answer_ptr: usize) -> bool {
        answer_ptr != 0 && self.draws.iter().any(|d| d.answer_ptr == answer_ptr)
    }

    /// Emits conservative visible (`crate::query::OLD`) answers for every draw
    /// in a batch that failed host setup or allocation, preventing false-zero
    /// occlusion culling.
    fn fail_safe_answers(list: &HostList, draws: &[BoxDraw]) {
        let mut last_answers: usize = 0;
        for draw in draws {
            if let Some(answers) = &draw.answers {
                let ptr = Arc::as_ptr(answers) as usize;
                if ptr != last_answers {
                    last_answers = ptr;
                    list.queries().hold(Arc::clone(answers));
                }
            }
            if draw.answer_ptr != 0 {
                list.defer_write(
                    draw.answer_ptr as *mut u8,
                    crate::queue::Written::Own(crate::query::OLD),
                    8,
                );
            }
        }
    }

    /// Flushes all pending occlusion-box draws onto `list` in one instanced
    /// early-Z draw + compute resolve + readback copy.
    ///
    /// Returns `true` if D3D12 commands were recorded (caller must restore
    /// title PSO / root signatures / topology / VRS state per the module
    /// contract), or `false` if the batch was empty or fell back cleanly.
    #[allow(dead_code)]
    pub(crate) fn flush(&mut self, list: &HostList) -> bool {
        let cached_pso = self.open_pso.take();
        let Some(state) = self.state.take() else {
            self.draws.clear();
            return false;
        };
        if self.draws.is_empty() {
            return false;
        }
        let draws = std::mem::take(&mut self.draws);
        let count = draws.len().min(MAX_BATCH);
        let draws = &draws[..count];

        if list.compute {
            Self::fail_safe_answers(list, draws);
            return false;
        }
        let Some(host) = crate::host::host() else {
            Self::fail_safe_answers(list, draws);
            return false;
        };
        let Some(pipes) = pipelines() else {
            Self::fail_safe_answers(list, draws);
            return false;
        };
        let Some(pso) = cached_pso.or_else(|| pipes.graphics_pso(&host.device, state.pso)) else {
            Self::fail_safe_answers(list, draws);
            return false;
        };

        self.sync_list(list);
        let upload_bytes = count * size_of::<GpuBoxInstance>();
        let Some((upload_va, upload_ptr)) = self.reserve_upload(host, list, upload_bytes) else {
            Self::fail_safe_answers(list, draws);
            return false;
        };
        let Some((counter_lease, counter_bank)) = self.acquire_counter(host, list) else {
            Self::fail_safe_answers(list, draws);
            return false;
        };
        let Some((readback_lease, rb_slot_base)) = self.reserve_readback(host, list, count) else {
            Self::fail_safe_answers(list, draws);
            return false;
        };

        // Upload N instance records into the reserved upload slice.
        let dst_instances = upload_ptr.cast::<GpuBoxInstance>();
        for (i, draw) in draws.iter().enumerate() {
            let record = GpuBoxInstance::from_draw(draw);
            // SAFETY: `reserve_upload` allocated `count * size_of::<GpuBoxInstance>()`
            // 256-byte-aligned bytes within the mapped upload buffer.
            unsafe { dst_instances.add(i).write(record) };
        }

        let counter = counter_lease.chunk();
        let readback = readback_lease.chunk();
        let counter_va = counter.gpu_va;
        let resolved_va = counter.gpu_va + RESOLVED_OFFSET;

        list.keep(&pipes.graphics_root);
        list.keep(&pipes.resolve_root);
        list.keep(&pipes.resolve_pso);
        list.keep(&pso);
        list.note_gpu_work();

        // Ensure freshly allocated counter buffers start at zero, and order
        // prior batches' resolve/copy work on the same command list before
        // this batch's pixel-shader atomics.
        if counter.needs_clear.swap(false, Ordering::AcqRel) {
            let clear_words = ResolveParams::clear_all().as_words();
            // SAFETY: open direct list; `pipes.resolve_root`, `pipes.resolve_pso`,
            // and `counter` are pinned to `list`.
            unsafe {
                list.list.SetComputeRootSignature(&pipes.resolve_root);
                list.list.SetPipelineState(&pipes.resolve_pso);
                list.list.SetComputeRoot32BitConstants(
                    0,
                    RESOLVE_CONSTANTS,
                    clear_words.as_ptr().cast(),
                    0,
                );
                list.list.SetComputeRootUnorderedAccessView(1, counter_va);
                list.list.SetComputeRootUnorderedAccessView(2, resolved_va);
                list.list.Dispatch(MAX_BATCH.div_ceil(64) as u32, 1, 1);
            }
            emit_buffer_barrier(
                list,
                &counter.resource,
                [SYNC_COMPUTE_SHADING, SYNC_PIXEL_SHADING],
                [ACCESS_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS],
            );
        } else if self.counter_used_on_list[counter_bank] {
            emit_buffer_barrier(
                list,
                &counter.resource,
                [SYNC_COPY, SYNC_PIXEL_SHADING],
                [ACCESS_COPY_SOURCE, ACCESS_UNORDERED_ACCESS],
            );
        }
        self.counter_used_on_list[counter_bank] = true;

        // 1. Single instanced early-Z draw outside any active title hardware query.
        crate::draw::reset_vrs_1x1(&list.list7);
        let vp = state.viewport.to_viewport();
        let scissor = state.scissor.to_rect();
        crate::query::outside(list, || {
            // SAFETY: open direct list with a compatible read-only DSV already
            // bound; root signature, PSO, upload SRV, and counter UAV are live
            // and pinned to `list`.
            unsafe {
                list.list.RSSetViewports(&[vp]);
                list.list.RSSetScissorRects(&[scissor]);
                list.list
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                list.list.SetGraphicsRootSignature(&pipes.graphics_root);
                list.list.SetPipelineState(&pso);
                list.list.SetGraphicsRootShaderResourceView(0, upload_va);
                list.list.SetGraphicsRootUnorderedAccessView(1, counter_va);
                list.list
                    .DrawInstanced(BOX_INDEX_COUNT, count as u32, 0, 0);
            }
        });

        // 2. UAV barrier: pixel-shader counter writes -> compute resolve.
        emit_buffer_barrier(
            list,
            &counter.resource,
            [SYNC_PIXEL_SHADING, SYNC_COMPUTE_SHADING],
            [ACCESS_UNORDERED_ACCESS, ACCESS_UNORDERED_ACCESS],
        );

        // 3. Compute resolve: sum 16 stripes into u64 results and clear counters back to 0.
        let resolve_words = ResolveParams::for_draws(draws).as_words();
        // SAFETY: open direct list; compute root signature, PSO, and both UAV
        // slices inside `counter` are pinned to `list`.
        unsafe {
            list.list.SetComputeRootSignature(&pipes.resolve_root);
            list.list.SetPipelineState(&pipes.resolve_pso);
            list.list.SetComputeRoot32BitConstants(
                0,
                RESOLVE_CONSTANTS,
                resolve_words.as_ptr().cast(),
                0,
            );
            list.list.SetComputeRootUnorderedAccessView(1, counter_va);
            list.list.SetComputeRootUnorderedAccessView(2, resolved_va);
            list.list.Dispatch((count as u32).div_ceil(64), 1, 1);
        }

        // 4. Barrier + copy resolved u64 slice into mapped read-back chunk.
        emit_buffer_barrier(
            list,
            &counter.resource,
            [SYNC_COMPUTE_SHADING, SYNC_COPY],
            [ACCESS_UNORDERED_ACCESS, ACCESS_COPY_SOURCE],
        );
        let rb_byte_offset = (rb_slot_base * 8) as u64;
        let copy_bytes = (count * 8) as u64;
        // SAFETY: open direct list; `readback` and `counter` are pinned to
        // `list` and the byte spans are within bounds.
        unsafe {
            list.list.CopyBufferRegion(
                &readback.resource,
                rb_byte_offset,
                &counter.resource,
                RESOLVED_OFFSET,
                copy_bytes,
            );
        }

        // 5. Register GPU-completion writebacks matching `query::OnList`.
        let mut last_answers: usize = 0;
        for (i, draw) in draws.iter().enumerate() {
            if let Some(answers) = &draw.answers {
                let ptr = Arc::as_ptr(answers) as usize;
                if ptr != last_answers {
                    last_answers = ptr;
                    list.queries().hold(Arc::clone(answers));
                }
            }
            if draw.answer_ptr != 0 {
                let dst = draw.answer_ptr as *mut u8;
                if draw.fresh {
                    list.defer_write(dst, crate::queue::Written::Own(0), 8);
                }
                // SAFETY: `rb_slot_base + i < READBACK_SLOTS`; `readback` stays
                // mapped and pinned via `list.hold` until after landing writes run.
                let from = unsafe { readback.data.add(rb_slot_base + i) } as usize;
                list.defer_write(dst, crate::queue::Written::Add(from), 8);
            }
        }

        BATCHES_FLUSHED.fetch_add(1, Ordering::Relaxed);
        BOXES_BATCHED.fetch_add(count as u64, Ordering::Relaxed);
        if count > 1 {
            static FIRST_LOG: Once = Once::new();
            FIRST_LOG.call_once(|| {
                tracing::info!(
                    boxes = count,
                    "occlusion_boxes: coalesced early-Z occlusion boxes into one instanced draw"
                );
            });
        }
        true
    }

    /// Resets per-recording state and drops this `Batcher`'s buffer lease handles.
    ///
    /// Callers must call [`Self::flush`] before resetting a command list so
    /// pending draws are not discarded.
    #[allow(dead_code)]
    pub(crate) fn reset(&mut self) {
        self.draws.clear();
        self.state = None;
        self.open_pso = None;
        self.active_list_id = 0;
        self.counters = [None, None];
        self.counter_used_on_list = [false, false];
        self.counter_next = 0;
        self.upload = None;
        self.readback = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(dsv: u64, depth_func: D3D12_COMPARISON_FUNC, cull: D3D12_CULL_MODE) -> BatchState {
        BatchState {
            dsv_handle: dsv,
            pso: PsoKey::new(DXGI_FORMAT_D32_FLOAT, depth_func, cull, 1, false),
            viewport: ViewportKey::from_viewport(&D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 1920.0,
                Height: 1080.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }),
            scissor: ScissorKey::from_rect(&RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }),
            depth_write_enabled: false,
            rtv_count: 0,
        }
    }

    fn sample_draw(slot: u32, binary: bool) -> BoxDraw {
        BoxDraw {
            mvp: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
            answer_ptr: 0x1000 + (slot as usize) * 8,
            query_slot: slot,
            answers: None,
            fresh: true,
            binary,
            unit_01: false,
        }
    }

    #[test]
    fn occlusion_box_shaders_compile_with_fxc() {
        let vs = crate::host::compile(BOXES_VS, s!("main"), s!("vs_5_1"))
            .expect("BOXES_VS should compile cleanly with FXC vs_5_1");
        let ps = crate::host::compile(BOXES_PS, s!("main"), s!("ps_5_1"))
            .expect("BOXES_PS should compile cleanly with FXC ps_5_1");
        let cs = crate::host::compile(BOXES_RESOLVE_CS, s!("main"), s!("cs_5_1"))
            .expect("BOXES_RESOLVE_CS should compile cleanly with FXC cs_5_1");
        for (name, bytes) in [("vs_5_1", &vs), ("ps_5_1", &ps), ("cs_5_1", &cs)] {
            assert!(bytes.len() >= 32, "{name} DXBC blob unexpectedly small");
            assert_eq!(&bytes[..4], b"DXBC", "{name} should start with DXBC magic");
        }
    }

    #[test]
    fn unit_cube_36_vertex_indices_cover_all_12_triangles_with_outward_winding() {
        assert_eq!(UNIT_BOX_INDICES.len(), 36);
        let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
        let cross = |a: [f32; 3], b: [f32; 3]| {
            [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]
        };
        let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];

        let mut corners_seen = [false; 8];
        let mut face_counts = [0u32; 6]; // -X, +X, -Y, +Y, -Z, +Z
        let mut half_edges = std::collections::BTreeMap::<(u8, u8), u32>::new();
        let mut total_area = 0.0f32;
        let mut signed_volume_6 = 0.0f32;

        for tri in UNIT_BOX_INDICES.chunks_exact(3) {
            let [i0, i1, i2] = [tri[0], tri[1], tri[2]];
            assert!(i0 < 8 && i1 < 8 && i2 < 8);
            assert!(i0 != i1 && i1 != i2 && i2 != i0);
            corners_seen[usize::from(i0)] = true;
            corners_seen[usize::from(i1)] = true;
            corners_seen[usize::from(i2)] = true;

            for &(u, v) in &[(i0, i1), (i1, i2), (i2, i0)] {
                *half_edges.entry((u, v)).or_default() += 1;
            }

            let v0 = UNIT_BOX_CORNERS[usize::from(i0)];
            let v1 = UNIT_BOX_CORNERS[usize::from(i1)];
            let v2 = UNIT_BOX_CORNERS[usize::from(i2)];
            let n = cross(sub(v1, v0), sub(v2, v0));
            let len = dot(n, n).sqrt();
            assert!((len - 4.0).abs() < 1e-5, "each cube face triangle has |cross|=4, got {len}");
            total_area += 0.5 * len;
            signed_volume_6 += dot(v0, cross(v1, v2));

            let centroid = [
                (v0[0] + v1[0] + v2[0]) / 3.0,
                (v0[1] + v1[1] + v2[1]) / 3.0,
                (v0[2] + v1[2] + v2[2]) / 3.0,
            ];
            assert!(
                dot(n, centroid) > 0.0,
                "triangle ({i0}, {i1}, {i2}) must have outward normal; n={n:?} centroid={centroid:?}"
            );

            let unit_n = [n[0] / len, n[1] / len, n[2] / len];
            let face_idx = if (unit_n[0] + 1.0).abs() < 1e-5 {
                0
            } else if (unit_n[0] - 1.0).abs() < 1e-5 {
                1
            } else if (unit_n[1] + 1.0).abs() < 1e-5 {
                2
            } else if (unit_n[1] - 1.0).abs() < 1e-5 {
                3
            } else if (unit_n[2] + 1.0).abs() < 1e-5 {
                4
            } else if (unit_n[2] - 1.0).abs() < 1e-5 {
                5
            } else {
                panic!("non-axis-aligned face normal {unit_n:?}");
            };
            face_counts[face_idx] += 1;
        }

        assert!(corners_seen.iter().all(|&seen| seen), "all 8 corners must be referenced");
        assert_eq!(face_counts, [2, 2, 2, 2, 2, 2], "each of the 6 cube faces needs 2 triangles");
        assert!((total_area - 24.0).abs() < 1e-4, "[-1, 1]^3 surface area must be 24");
        assert!((signed_volume_6 / 6.0 - 8.0).abs() < 1e-4, "[-1, 1]^3 volume must be 8");

        // Closed watertight manifold: every directed half-edge has one exact opposite.
        assert_eq!(half_edges.len(), 36);
        for (&(u, v), &count) in &half_edges {
            assert_eq!(count, 1, "duplicate directed half-edge ({u}, {v})");
            assert_eq!(
                half_edges.get(&(v, u)).copied(),
                Some(1),
                "missing opposing half-edge ({v}, {u})"
            );
        }

        // Verify `[0, 1]^3` remapping (`pos * 0.5 + 0.5`) preserves outward normals around (0.5, 0.5, 0.5).
        let center01 = [0.5f32, 0.5, 0.5];
        for tri in UNIT_BOX_INDICES.chunks_exact(3) {
            let map01 = |i: u8| {
                let c = UNIT_BOX_CORNERS[usize::from(i)];
                [c[0] * 0.5 + 0.5, c[1] * 0.5 + 0.5, c[2] * 0.5 + 0.5]
            };
            let v0 = map01(tri[0]);
            let v1 = map01(tri[1]);
            let v2 = map01(tri[2]);
            let n = cross(sub(v1, v0), sub(v2, v0));
            let c = [
                (v0[0] + v1[0] + v2[0]) / 3.0 - center01[0],
                (v0[1] + v1[1] + v2[1]) / 3.0 - center01[1],
                (v0[2] + v1[2] + v2[2]) / 3.0 - center01[2],
            ];
            assert!(dot(n, c) > 0.0);
        }
    }

    #[test]
    fn batcher_coalesces_compatible_draws_and_splits_on_cap_or_state_change() {
        let mut batcher = Batcher::new();
        let mut flushes: Vec<(BatchState, usize)> = Vec::new();
        let rev_z = sample_state(0x100, D3D12_COMPARISON_FUNC_GREATER_EQUAL, D3D12_CULL_MODE_BACK);

        // Accumulate 257 compatible draws: auto-flushes at 256 and leaves 1 pending.
        for i in 0..(MAX_BATCH as u32 + 1) {
            assert!(batcher.push_or_split(rev_z, sample_draw(i, false), |st, draws| {
                flushes.push((*st, draws.len()));
            }));
        }
        assert_eq!(flushes.len(), 1);
        assert_eq!(flushes[0], (rev_z, MAX_BATCH));
        assert_eq!(batcher.pending(), 1);

        // Changing DSV splits the batch.
        let other_dsv = sample_state(0x200, D3D12_COMPARISON_FUNC_GREATER_EQUAL, D3D12_CULL_MODE_BACK);
        assert!(batcher.push_or_split(other_dsv, sample_draw(300, false), |st, draws| {
            flushes.push((*st, draws.len()));
        }));
        assert_eq!(flushes.len(), 2);
        assert_eq!(flushes[1], (rev_z, 1));
        assert_eq!(batcher.pending(), 1);

        // Changing depth comparison (reverse-Z -> standard LESS_EQUAL) splits the batch.
        let std_z = sample_state(0x200, D3D12_COMPARISON_FUNC_LESS_EQUAL, D3D12_CULL_MODE_BACK);
        assert!(batcher.push_or_split(std_z, sample_draw(301, false), |st, draws| {
            flushes.push((*st, draws.len()));
        }));
        assert_eq!(flushes.len(), 3);
        assert_eq!(flushes[2], (other_dsv, 1));

        // Changing cull mode splits the batch.
        let cull_none = sample_state(0x200, D3D12_COMPARISON_FUNC_LESS_EQUAL, D3D12_CULL_MODE_NONE);
        assert!(batcher.push_or_split(cull_none, sample_draw(302, true), |st, draws| {
            flushes.push((*st, draws.len()));
        }));
        assert_eq!(flushes.len(), 4);
        assert_eq!(flushes[3], (std_z, 1));

        // Ineligible draw (depth write enabled, RTV bound, unsupported DSV, or non-binary MSAA)
        // flushes any open batch first and returns false for fail-closed fallback.
        let mut bad_state = cull_none;
        bad_state.depth_write_enabled = true;
        assert!(!batcher.push_or_split(bad_state, sample_draw(303, false), |st, draws| {
            flushes.push((*st, draws.len()));
        }));
        assert_eq!(flushes.len(), 5);
        assert_eq!(flushes[4], (cull_none, 1));
        assert!(batcher.is_empty());

        let mut msaa_state = rev_z;
        msaa_state.pso.sample_count = 4;
        assert!(!msaa_state.is_supported(false));
        assert!(msaa_state.is_supported(true));
        assert_eq!(
            batcher.classify_with_enabled(false, &rev_z, &sample_draw(0, false)),
            QueueAction::Fallback
        );
        assert_eq!(
            batcher.classify_with_enabled(true, &rev_z, &sample_draw(0, false)),
            QueueAction::Batched
        );
    }

    #[test]
    fn shader_id_matcher_recognizes_box_pair_only() {
        assert!(is_box_shader_pair(BOX_VERTEX_ID, BOX_PIXEL_ID));
        assert!(!is_box_shader_pair(BOX_PIXEL_ID, BOX_VERTEX_ID));
        assert!(!is_box_shader_pair(BOX_VERTEX_ID, 0));
        assert!(!is_box_shader_pair(0, BOX_PIXEL_ID));
        assert!(!is_box_shader_pair(0x1234_5678, 0x9abc_def0));

        assert!(is_box_draw_eligible(
            BOX_VERTEX_ID,
            BOX_PIXEL_ID,
            36,
            1,
            0,
            0,
            false,
            true
        ));
        assert!(!is_box_draw_eligible(BOX_VERTEX_ID, BOX_PIXEL_ID, 30, 1, 0, 0, false, true));
        assert!(!is_box_draw_eligible(BOX_VERTEX_ID, BOX_PIXEL_ID, 36, 2, 0, 0, false, true));
        assert!(!is_box_draw_eligible(BOX_VERTEX_ID, BOX_PIXEL_ID, 36, 1, 1, 0, false, true));
        assert!(!is_box_draw_eligible(BOX_VERTEX_ID, BOX_PIXEL_ID, 36, 1, 0, 1, false, true));
        assert!(!is_box_draw_eligible(BOX_VERTEX_ID, BOX_PIXEL_ID, 36, 1, 0, 0, true, true));
        assert!(!is_box_draw_eligible(BOX_VERTEX_ID, BOX_PIXEL_ID, 36, 1, 0, 0, false, false));

        // Env parser: opt-in default OFF.
        for off in [None, Some(""), Some("0"), Some("off"), Some("false"), Some("no"), Some(" 0 ")] {
            assert!(!parse_enabled(off), "{off:?} must keep batching off");
        }
        for on in [Some("1"), Some("on"), Some("ON"), Some("true"), Some("Yes"), Some(" 1\r\n")] {
            assert!(parse_enabled(on), "{on:?} must enable batching");
        }
    }

    #[test]
    fn resolve_params_packs_all_256_binary_bits_and_pool_bounds_capacity() {
        let draws: Vec<BoxDraw> = (0..MAX_BATCH as u32)
            .map(|i| sample_draw(i, matches!(i, 0 | 31 | 32 | 127 | 128 | 255)))
            .collect();
        let params = ResolveParams::for_draws(&draws);
        assert_eq!(params.count, MAX_BATCH as u32);
        assert_eq!(params.clear_only, 0);
        assert_eq!(params.binary_bits[0], (1u32 << 0) | (1u32 << 31));
        assert_eq!(params.binary_bits[1], 1u32 << 0);
        assert_eq!(params.binary_bits[3], 1u32 << 31);
        assert_eq!(params.binary_bits[4], 1u32 << 0);
        assert_eq!(params.binary_bits[7], 1u32 << 31);
        assert_eq!(params.binary_bits[2], 0);
        assert_eq!(params.binary_bits[5], 0);
        assert_eq!(params.binary_bits[6], 0);

        let pool = BufferPool::<u32>::new();
        let mut retired = Vec::new();
        for i in 0..(MAX_POOLED_CHUNKS as u32 + 2) {
            pool.recycle(i, |x| retired.push(x));
        }
        assert_eq!(retired.len(), 2);
        assert_eq!(pool.acquire(|| panic!("expected pooled item")), Some(MAX_POOLED_CHUNKS as u32 - 1));
    }
}
