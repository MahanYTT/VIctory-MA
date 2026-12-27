//! Depth-occluded D3D12 world-prop and VFX pass for custom `.vimesh`
//! (`VIMESH01` & `VIMESH02`) meshes, external sprite/flipbook textures,
//! seamless mitered 3D ribbons, ground decals, 4-mip Jimenez HDR emissive bloom,
//! and PBR + stylized VFX shader materials published over shared memory
//! (`VIWP0004`, with automatic dual-reader fallback to `VIWP0003`).
//!
//! Runs inside the upscaler dispatch (`dlss`, `fsr`, `xess`) right before
//! temporal upscaling / Ray Reconstruction so in-world 3D props and VFX
//! are depth-occluded by characters, vehicles, and walls, matched to the
//! title's live linear-HDR scene luminance via a sky-proof lower-center
//! trimmed exposure compute pass, bloomed in linear HDR, and protected from
//! temporal ghosting via a bloom-inclusive reactive mask.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::CStr;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, s};

use crate::barriers::{
    ACCESS_COMMON, ACCESS_DEPTH_STENCIL_WRITE, ACCESS_RENDER_TARGET,
    ACCESS_SHADER_RESOURCE, ACCESS_UNORDERED_ACCESS, LAYOUT_COMMON,
    LAYOUT_DEPTH_STENCIL_WRITE, LAYOUT_RENDER_TARGET, LAYOUT_SHADER_RESOURCE,
    LAYOUT_UNORDERED_ACCESS, SYNC_ALL, SYNC_ALL_SHADING, SYNC_COMPUTE_SHADING,
    SYNC_DEPTH_STENCIL, SYNC_NONE, SYNC_RENDER_TARGET, Texture as TexBarrier, whole_texture,
};
use crate::host::HostList;

const SHM_NAME_V4: &CStr = c"Local\\VictoryMA_WorldProps_v4";
const SHM_MAGIC_V4: [u8; 8] = *b"VIWP0004";
const SHM_VERSION_V4: u32 = 4;
const MAX_MESHES_V4: usize = 96;
const MAX_PARTICLES_V4: usize = 1024;
const MAX_FX_TEXTURES_V4: usize = 48;

const SHM_NAME_V3: &CStr = c"Local\\VictoryMA_WorldProps_v3";
const SHM_MAGIC_V3: [u8; 8] = *b"VIWP0003";
const SHM_VERSION_V3: u32 = 3;
const MAX_MESHES_V3: usize = 24;
const MAX_PARTICLES_V3: usize = 512;
const MAX_FX_TEXTURES_V3: usize = 32;

const MAX_PNG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_VIMESH_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SUBMESHES: usize = 256;
const MAX_ANIM_FRAMES: usize = 100_000;
const MAX_ANIM_KEYS: usize = 1_000_000;
const MAX_RENDER_DIM: u32 = 16_384;
const MAX_BLOOM_STRENGTH: f32 = 8.0;
const MIN_BLOOM_THRESHOLD: f32 = 0.1;
const MAX_BLOOM_THRESHOLD: f32 = 64.0;
const MIN_EXPOSURE_BIAS: f32 = 0.05;
const MAX_EXPOSURE_BIAS: f32 = 16.0;

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("VICTORY_WORLDPROPS"))
}

const MAX_BONES: usize = 256;
const VIMESH_MAGIC_V1: [u8; 8] = *b"VIMESH01";
const VIMESH_MAGIC_V2: [u8; 8] = *b"VIMESH02";
const VIMESH_FLAG_DOUBLE_SIDED: u32 = 1 << 0;
const VIMESH_FLAG_ANIM: u32 = 1 << 3;
const VIMESH_FLAG_CANONICAL_SMRAO: u32 = 1 << 5;

const MAT_FLAG_FORCE_SRM: u32 = 1 << 0;
const MAT_FLAG_FORCE_SMR: u32 = 1 << 1;
const MAT_FLAG_FORCE_SRAO: u32 = 1 << 2;
const MAT_FLAG_CULL_BACK: u32 = 1 << 4;
const MAT_FLAG_FORCE_VCOL_RED_MASK: u32 = 1 << 6;
const MAT_FLAG_EQUATORIAL_BAND_MASK: u32 = 1 << 7;
const MAT_FLAG_USE_EROSION_DISSOLVE: u32 = 1 << 9;

const PUBLISHER_STALE_MS: u64 = 350;
const OPEN_RETRY_MS: u64 = 500;
const DESCRIPTOR_RING: u32 = 16384;
const BLOOM_MIPS: usize = 4;

// ---------------------------------------------------------------------------
// Shared-memory ABI: V3 (legacy 59,648 B) and V4 (upgraded 186,424 B).
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct ShmMeshV3 {
    path: [u8; 260],
    pos: [f32; 3],
    quat: [f32; 4],
    scale: f32,
    anim_time_s: f32,
    anim_loop: u32,
    opacity: f32,
    emissive_boost: f32,
    tint: [f32; 3],
    untex_glow: f32,
    edge_rgb: [f32; 3],
    shader_style: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ShmParticleV3 {
    pos: [f32; 3],
    rgb: [f32; 3],
    alpha: f32,
    size: f32,
    kind: u32,
    aspect: f32,
    dir: [f32; 3],
    tex_id: u32,
    uv_rect: [f32; 4],
    rot_rad: f32,
    blend_mode: u32,
    emissive: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ShmBlockV3 {
    magic: [u8; 8],
    version: u32,
    size: u32,
    pub_seq: u64,
    pub_tick_ms: u64,
    victory_heartbeat_ms: u64,
    flags: u32,
    fov_deg: f32,
    mesh_count: u32,
    particle_count: u32,
    fx_tex_count: u32,
    time_s: f32,
    ground_z: f32,
    cache_gen: u32,
    cam_pos: [f32; 3],
    cam_fwd: [f32; 3],
    cam_right: [f32; 3],
    cam_up: [f32; 3],
    sun_dir: [f32; 3],
    sun_rgb: [f32; 3],
    amb_rgb: [f32; 3],
    meshes: [ShmMeshV3; MAX_MESHES_V3],
    particles: [ShmParticleV3; MAX_PARTICLES_V3],
    fx_textures: [[u8; 260]; MAX_FX_TEXTURES_V3],
    // Explicit 4-byte tail pad so total size is 59648 (aligned to 8 bytes for u64 fields).
    pad_end: u32,
}

const _: () = assert!(std::mem::size_of::<ShmMeshV3>() == 340);
const _: () = assert!(std::mem::size_of::<ShmParticleV3>() == 84);
const _: () = assert!(std::mem::size_of::<ShmBlockV3>() == 59648);
const _: () = assert!(std::mem::align_of::<ShmBlockV3>() == 8);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, pub_seq) == 16);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, pub_tick_ms) == 24);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, victory_heartbeat_ms) == 32);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, flags) == 40);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, meshes) == 156);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, particles) == 8316);
const _: () = assert!(std::mem::offset_of!(ShmBlockV3, fx_textures) == 51324);

#[repr(C)]
#[derive(Clone, Copy)]
struct ShmMeshV4 {
    path: [u8; 260],            // 0..260
    mask_tex: [u8; 128],        // 260..388
    pos: [f32; 3],              // 388..400
    quat: [f32; 4],             // 400..416
    scale_xyz: [f32; 3],        // 416..428
    anim_time_s: f32,           // 428..432
    anim_loop: u32,             // 432..436
    opacity: f32,               // 436..440
    emissive_boost: f32,        // 440..444
    tint: [f32; 3],             // 444..456
    untex_glow: f32,            // 456..460
    edge_rgb: [f32; 3],         // 460..472
    shader_style: u32,          // 472..476
    blend_mode: u32,            // 476..480
    material_flags: u32,        // 480..484
    uv_scale_pan: [f32; 4],     // 484..500
    pbr_params: [f32; 4],       // 500..516
    bloom_rim: [f32; 2],        // 516..524
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ShmParticleV4 {
    pos: [f32; 3],              // 0..12
    rgb: [f32; 3],              // 12..24
    alpha: f32,                 // 24..28
    size: f32,                  // 28..32
    kind: u32,                  // 32..36
    aspect: f32,                // 36..40
    dir: [f32; 3],              // 40..52
    tex_id: u32,                // 52..56
    uv_rect: [f32; 4],          // 56..72
    uv_rect_next: [f32; 4],     // 72..88
    sub_uv_lerp: f32,           // 88..92
    rot_rad: f32,               // 92..96
    blend_mode: u32,            // 96..100
    emissive: f32,              // 100..104
    soft_depth_m: f32,          // 104..108
    ribbon_id_flags: u32,       // 108..112
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ShmBlockV4 {
    magic: [u8; 8],                         // 0..8: *b"VIWP0004"
    version: u32,                           // 8..12: 4
    size: u32,                              // 12..16: 186424
    pub_seq: u64,                           // 16..24
    pub_tick_ms: u64,                       // 24..32
    victory_heartbeat_ms: u64,              // 32..40
    flags: u32,                             // 40..44: bit0=active, bit1=enable_bloom
    fov_deg: f32,                           // 44..48
    mesh_count: u32,                        // 48..52
    particle_count: u32,                    // 52..56
    fx_tex_count: u32,                      // 56..60
    time_s: f32,                            // 60..64
    ground_z: f32,                          // 64..68
    cache_gen: u32,                         // 68..72
    cam_pos: [f32; 3],                      // 72..84
    cam_fwd: [f32; 3],                      // 84..96
    cam_right: [f32; 3],                    // 96..108
    cam_up: [f32; 3],                       // 108..120
    sun_dir: [f32; 3],                      // 120..132
    sun_rgb: [f32; 3],                      // 132..144
    amb_rgb: [f32; 3],                      // 144..156
    bloom_strength: f32,                    // 156..160
    bloom_threshold: f32,                   // 160..164
    exposure_bias: f32,                     // 164..168
    ped_ground_pos: [f32; 3],               // 168..180
    meshes: [ShmMeshV4; MAX_MESHES_V4],     // 180..50484
    particles: [ShmParticleV4; MAX_PARTICLES_V4], // 50484..165172
    fx_textures: [[u8; 260]; MAX_FX_TEXTURES_V4], // 165172..177652
    reserved_tail: [u8; 8772],              // 177652..186424
}

const _: () = assert!(std::mem::size_of::<ShmMeshV4>() == 524);
const _: () = assert!(std::mem::size_of::<ShmParticleV4>() == 112);
const _: () = assert!(std::mem::size_of::<ShmBlockV4>() == 186424);
const _: () = assert!(std::mem::align_of::<ShmBlockV4>() == 8);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, pub_seq) == 16);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, pub_tick_ms) == 24);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, victory_heartbeat_ms) == 32);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, flags) == 40);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, meshes) == 180);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, particles) == 50484);
const _: () = assert!(std::mem::offset_of!(ShmBlockV4, fx_textures) == 165172);

impl ShmMeshV3 {
    fn widen(&self) -> ShmMeshV4 {
        ShmMeshV4 {
            path: self.path,
            mask_tex: [0u8; 128],
            pos: self.pos,
            quat: self.quat,
            scale_xyz: [self.scale, self.scale, self.scale],
            anim_time_s: self.anim_time_s,
            anim_loop: self.anim_loop,
            opacity: self.opacity,
            emissive_boost: self.emissive_boost,
            tint: self.tint,
            untex_glow: self.untex_glow,
            edge_rgb: self.edge_rgb,
            shader_style: self.shader_style,
            blend_mode: 0,
            material_flags: 0,
            uv_scale_pan: [0.0, 0.0, 0.0, 0.0],
            pbr_params: [0.0, -1.0, 0.0, 0.0],
            bloom_rim: [0.0, 0.0],
        }
    }
}

impl ShmParticleV3 {
    fn widen(&self) -> ShmParticleV4 {
        ShmParticleV4 {
            pos: self.pos,
            rgb: self.rgb,
            alpha: self.alpha,
            size: self.size,
            kind: self.kind,
            aspect: self.aspect,
            dir: self.dir,
            tex_id: self.tex_id,
            uv_rect: self.uv_rect,
            uv_rect_next: self.uv_rect,
            sub_uv_lerp: 0.0,
            rot_rad: self.rot_rad,
            blend_mode: self.blend_mode,
            emissive: self.emissive,
            soft_depth_m: 0.0,
            ribbon_id_flags: 0,
        }
    }
}

enum ShmMapping {
    V4 { ptr: *mut ShmBlockV4, handle: isize },
    V3 { ptr: *mut ShmBlockV3, handle: isize },
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        let (addr, handle) = match *self {
            Self::V4 { ptr, handle } => (ptr.cast::<std::ffi::c_void>(), handle),
            Self::V3 { ptr, handle } => (ptr.cast::<std::ffi::c_void>(), handle),
        };
        // SAFETY: live mapped view and file-mapping handle opened by `try_open_shm`.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: addr });
            CloseHandle(handle as *mut std::ffi::c_void);
        }
    }
}

// SAFETY: process-lifetime shared mapping read through a volatile seqlock.
unsafe impl Send for ShmMapping {}
// SAFETY: as above.
unsafe impl Sync for ShmMapping {}

struct ShmState {
    mapping: Option<ShmMapping>,
    last_ver: u32,
    last_seq: u64,
    last_ptick: u64,
    last_snap: Option<Arc<SceneSnap>>,
}

impl ShmState {
    const fn new() -> Self {
        Self { mapping: None, last_ver: 0, last_seq: 0, last_ptick: 0, last_snap: None }
    }

    fn clear_cache(&mut self) {
        self.last_ver = 0;
        self.last_seq = 0;
        self.last_ptick = 0;
        self.last_snap = None;
    }
}

static SHM: Mutex<ShmState> = Mutex::new(ShmState::new());
static LAST_OPEN_TRY_MS: AtomicU64 = AtomicU64::new(0);
static LAST_V4_PROBE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
static LOGGED_ONCE: AtomicBool = AtomicBool::new(false);
static LAST_CACHE_GEN: AtomicU32 = AtomicU32::new(0);

/// Copies `len` bytes from shared memory `src` to `dst` using aligned 64-bit
/// volatile word reads to avoid tearing/UB under a seqlock while staying much
/// faster than per-struct `read_volatile`.
///
/// # Safety
/// `src` must be valid for volatile reads of `len` bytes; `dst` must be valid
/// for writes of `len` bytes and non-overlapping with `src`.
unsafe fn volatile_copy_bytes(src: *const u8, dst: *mut u8, len: usize) {
    let mut i = 0usize;
    let misalign = (src as usize) & 7;
    if misalign != 0 {
        let head = (8 - misalign).min(len);
        while i < head {
            // SAFETY: caller guarantees `i < len` is within bounds.
            unsafe {
                dst.add(i).write(src.add(i).read_volatile());
            }
            i += 1;
        }
    }
    while i + 8 <= len {
        // SAFETY: `src.add(i)` is 8-byte aligned and within `len`; `dst` uses `write_unaligned`.
        unsafe {
            let v = std::ptr::read_volatile(src.add(i).cast::<u64>());
            dst.add(i).cast::<u64>().write_unaligned(v);
        }
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len` is within bounds.
        unsafe {
            dst.add(i).write(src.add(i).read_volatile());
        }
        i += 1;
    }
}

fn tick_ms() -> u64 {
    // SAFETY: Win32 monotonic millisecond counter.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

fn try_open_mapping<T>(name: &CStr) -> Option<(*mut T, isize)> {
    use windows_sys::Win32::System::Memory::{FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, OpenFileMappingA};
    let access = FILE_MAP_READ | FILE_MAP_WRITE;
    // SAFETY: `name` is a NUL-terminated CStr; `MapViewOfFile` fails unless the backing section is at least `size_of::<T>()` bytes.
    unsafe {
        let handle = OpenFileMappingA(access, 0, name.as_ptr().cast::<u8>());
        if handle.is_null() {
            return None;
        }
        let view = MapViewOfFile(handle, access, 0, 0, std::mem::size_of::<T>());
        if view.Value.is_null() {
            windows_sys::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        Some((view.Value.cast::<T>(), handle as isize))
    }
}

fn try_open_v4() -> Option<ShmMapping> {
    try_open_mapping::<ShmBlockV4>(SHM_NAME_V4).map(|(ptr, handle)| ShmMapping::V4 { ptr, handle })
}

fn try_open_v3() -> Option<ShmMapping> {
    try_open_mapping::<ShmBlockV3>(SHM_NAME_V3).map(|(ptr, handle)| ShmMapping::V3 { ptr, handle })
}

fn try_open_shm() -> Option<ShmMapping> {
    try_open_v4().or_else(try_open_v3)
}

fn sanitize_bloom_strength(raw: f32, enabled_flag: bool) -> (bool, f32) {
    if !enabled_flag {
        return (false, 0.0);
    }
    let s = if raw.is_finite() && raw > 0.0 { raw.min(MAX_BLOOM_STRENGTH) } else { 0.32 };
    (s > 1e-4, s)
}

fn sanitize_bloom_threshold(raw: f32) -> f32 {
    if raw.is_finite() && raw > 0.0 { raw.clamp(MIN_BLOOM_THRESHOLD, MAX_BLOOM_THRESHOLD) } else { 1.05 }
}

fn sanitize_exposure_bias(raw: f32) -> f32 {
    if raw.is_finite() && raw > 1e-3 { raw.clamp(MIN_EXPOSURE_BIAS, MAX_EXPOSURE_BIAS) } else { 1.0 }
}

fn sanitize_finite(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

fn sanitize_vec3(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    [sanitize_finite(v[0], fallback[0]), sanitize_finite(v[1], fallback[1]), sanitize_finite(v[2], fallback[2])]
}

fn sanitize_rgb(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    [
        sanitize_finite(v[0], fallback[0]).clamp(0.0, 64.0),
        sanitize_finite(v[1], fallback[1]).clamp(0.0, 64.0),
        sanitize_finite(v[2], fallback[2]).clamp(0.0, 64.0),
    ]
}

enum ReadStatus {
    Ok(Arc<SceneSnap>),
    EmptyOrStale,
    InvalidHeader,
}

struct SceneSnap {
    shm_version: u32,
    enable_bloom: bool,
    fov_deg: f32,
    time_s: f32,
    ground_z: f32,
    cache_gen: u32,
    cam_pos: [f32; 3],
    cam_fwd: [f32; 3],
    cam_right: [f32; 3],
    cam_up: [f32; 3],
    sun_dir: [f32; 3],
    sun_rgb: [f32; 3],
    amb_rgb: [f32; 3],
    bloom_strength: f32,
    bloom_threshold: f32,
    exposure_bias: f32,
    ped_ground_pos: [f32; 3],
    meshes: Vec<ShmMeshV4>,
    particles: Vec<ShmParticleV4>,
    fx_textures: Vec<String>,
}

fn read_scene_v4(
    ptr: *mut ShmBlockV4,
    now: u64,
    last_ver: &mut u32,
    last_seq: &mut u64,
    last_ptick: &mut u64,
    last_snap: &mut Option<Arc<SceneSnap>>,
) -> ReadStatus {
    let mut meshes: Vec<ShmMeshV4> = Vec::new();
    let mut particles: Vec<ShmParticleV4> = Vec::new();
    let mut raw_fx: Vec<[u8; 260]> = Vec::new();
    // SAFETY: mapped ShmBlockV4 of verified size; volatile seqlock reads.
    unsafe {
        let magic = std::ptr::addr_of!((*ptr).magic).read_volatile();
        let ver = std::ptr::addr_of!((*ptr).version).read_volatile();
        let sz = std::ptr::addr_of!((*ptr).size).read_volatile();
        if magic != SHM_MAGIC_V4 || ver != SHM_VERSION_V4 || sz as usize != std::mem::size_of::<ShmBlockV4>() {
            return ReadStatus::InvalidHeader;
        }
        let prev_hb = LAST_HEARTBEAT_MS.load(Relaxed);
        if now.saturating_sub(prev_hb) >= 40 {
            std::ptr::addr_of_mut!((*ptr).victory_heartbeat_ms).write_volatile(now);
            LAST_HEARTBEAT_MS.store(now, Relaxed);
        }
        for _ in 0..8 {
            let s0 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
            if s0 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            std::sync::atomic::fence(Acquire);
            let ptick = std::ptr::addr_of!((*ptr).pub_tick_ms).read_volatile();
            let flags = std::ptr::addr_of!((*ptr).flags).read_volatile();
            let mc = (std::ptr::addr_of!((*ptr).mesh_count).read_volatile() as usize).min(MAX_MESHES_V4);
            let pc = (std::ptr::addr_of!((*ptr).particle_count).read_volatile() as usize).min(MAX_PARTICLES_V4);
            let tc = (std::ptr::addr_of!((*ptr).fx_tex_count).read_volatile() as usize).min(MAX_FX_TEXTURES_V4);
            if flags & 1 == 0 || (mc == 0 && pc == 0) || now.saturating_sub(ptick) > PUBLISHER_STALE_MS {
                std::sync::atomic::fence(Acquire);
                let s1 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
                if s1 != s0 {
                    std::hint::spin_loop();
                    continue;
                }
                return ReadStatus::EmptyOrStale;
            }
            if *last_ver == SHM_VERSION_V4 && *last_seq == s0 && *last_ptick == ptick {
                if let Some(cached) = last_snap.as_ref() {
                    std::sync::atomic::fence(Acquire);
                    let s1 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
                    if s0 == s1 {
                        return ReadStatus::Ok(Arc::clone(cached));
                    }
                    std::hint::spin_loop();
                    continue;
                }
            }
            let fov_deg = std::ptr::addr_of!((*ptr).fov_deg).read_volatile();
            let time_s = std::ptr::addr_of!((*ptr).time_s).read_volatile();
            let ground_z = std::ptr::addr_of!((*ptr).ground_z).read_volatile();
            let cache_gen = std::ptr::addr_of!((*ptr).cache_gen).read_volatile();
            let cam_pos = std::ptr::addr_of!((*ptr).cam_pos).read_volatile();
            let cam_fwd = std::ptr::addr_of!((*ptr).cam_fwd).read_volatile();
            let cam_right = std::ptr::addr_of!((*ptr).cam_right).read_volatile();
            let cam_up = std::ptr::addr_of!((*ptr).cam_up).read_volatile();
            let sun_dir = std::ptr::addr_of!((*ptr).sun_dir).read_volatile();
            let sun_rgb = std::ptr::addr_of!((*ptr).sun_rgb).read_volatile();
            let amb_rgb = std::ptr::addr_of!((*ptr).amb_rgb).read_volatile();
            let bloom_strength = std::ptr::addr_of!((*ptr).bloom_strength).read_volatile();
            let bloom_threshold = std::ptr::addr_of!((*ptr).bloom_threshold).read_volatile();
            let exposure_bias = std::ptr::addr_of!((*ptr).exposure_bias).read_volatile();
            let ped_ground_pos = std::ptr::addr_of!((*ptr).ped_ground_pos).read_volatile();
            meshes.clear();
            meshes.reserve(mc);
            if mc > 0 {
                volatile_copy_bytes(
                    std::ptr::addr_of!((*ptr).meshes).cast::<u8>(),
                    meshes.as_mut_ptr().cast::<u8>(),
                    mc * std::mem::size_of::<ShmMeshV4>(),
                );
                meshes.set_len(mc);
            }
            particles.clear();
            particles.reserve(pc);
            if pc > 0 {
                volatile_copy_bytes(
                    std::ptr::addr_of!((*ptr).particles).cast::<u8>(),
                    particles.as_mut_ptr().cast::<u8>(),
                    pc * std::mem::size_of::<ShmParticleV4>(),
                );
                particles.set_len(pc);
            }
            raw_fx.clear();
            raw_fx.reserve(tc);
            if tc > 0 {
                volatile_copy_bytes(
                    std::ptr::addr_of!((*ptr).fx_textures).cast::<u8>(),
                    raw_fx.as_mut_ptr().cast::<u8>(),
                    tc * 260,
                );
                raw_fx.set_len(tc);
            }
            std::sync::atomic::fence(Acquire);
            let s1 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
            if s0 == s1 {
                let fx_textures = raw_fx.iter().map(|p| cstr_field(p)).collect();
                let (enable_bloom, bloom_strength) = sanitize_bloom_strength(bloom_strength, flags & 2 != 0);
                let snap = Arc::new(SceneSnap {
                    shm_version: 4,
                    enable_bloom,
                    fov_deg,
                    time_s,
                    ground_z,
                    cache_gen,
                    cam_pos,
                    cam_fwd,
                    cam_right,
                    cam_up,
                    sun_dir,
                    sun_rgb,
                    amb_rgb,
                    bloom_strength,
                    bloom_threshold: sanitize_bloom_threshold(bloom_threshold),
                    exposure_bias: sanitize_exposure_bias(exposure_bias),
                    ped_ground_pos,
                    meshes,
                    particles,
                    fx_textures,
                });
                *last_ver = SHM_VERSION_V4;
                *last_seq = s0;
                *last_ptick = ptick;
                *last_snap = Some(Arc::clone(&snap));
                return ReadStatus::Ok(snap);
            }
            std::hint::spin_loop();
        }
    }
    ReadStatus::EmptyOrStale
}

fn read_scene_v3(
    ptr: *mut ShmBlockV3,
    now: u64,
    last_ver: &mut u32,
    last_seq: &mut u64,
    last_ptick: &mut u64,
    last_snap: &mut Option<Arc<SceneSnap>>,
) -> ReadStatus {
    let mut raw_meshes: Vec<ShmMeshV3> = Vec::new();
    let mut raw_particles: Vec<ShmParticleV3> = Vec::new();
    let mut raw_fx: Vec<[u8; 260]> = Vec::new();
    // SAFETY: mapped ShmBlockV3 of verified size; volatile seqlock reads.
    unsafe {
        let magic = std::ptr::addr_of!((*ptr).magic).read_volatile();
        let ver = std::ptr::addr_of!((*ptr).version).read_volatile();
        let sz = std::ptr::addr_of!((*ptr).size).read_volatile();
        if magic != SHM_MAGIC_V3 || ver != SHM_VERSION_V3 || sz as usize != std::mem::size_of::<ShmBlockV3>() {
            return ReadStatus::InvalidHeader;
        }
        let prev_hb = LAST_HEARTBEAT_MS.load(Relaxed);
        if now.saturating_sub(prev_hb) >= 40 {
            std::ptr::addr_of_mut!((*ptr).victory_heartbeat_ms).write_volatile(now);
            LAST_HEARTBEAT_MS.store(now, Relaxed);
        }
        for _ in 0..8 {
            let s0 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
            if s0 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            std::sync::atomic::fence(Acquire);
            let ptick = std::ptr::addr_of!((*ptr).pub_tick_ms).read_volatile();
            let flags = std::ptr::addr_of!((*ptr).flags).read_volatile();
            let mc = (std::ptr::addr_of!((*ptr).mesh_count).read_volatile() as usize).min(MAX_MESHES_V3);
            let pc = (std::ptr::addr_of!((*ptr).particle_count).read_volatile() as usize).min(MAX_PARTICLES_V3);
            let tc = (std::ptr::addr_of!((*ptr).fx_tex_count).read_volatile() as usize).min(MAX_FX_TEXTURES_V3);
            if flags & 1 == 0 || (mc == 0 && pc == 0) || now.saturating_sub(ptick) > PUBLISHER_STALE_MS {
                std::sync::atomic::fence(Acquire);
                let s1 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
                if s1 != s0 {
                    std::hint::spin_loop();
                    continue;
                }
                return ReadStatus::EmptyOrStale;
            }
            if *last_ver == SHM_VERSION_V3 && *last_seq == s0 && *last_ptick == ptick {
                if let Some(cached) = last_snap.as_ref() {
                    std::sync::atomic::fence(Acquire);
                    let s1 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
                    if s0 == s1 {
                        return ReadStatus::Ok(Arc::clone(cached));
                    }
                    std::hint::spin_loop();
                    continue;
                }
            }
            let fov_deg = std::ptr::addr_of!((*ptr).fov_deg).read_volatile();
            let time_s = std::ptr::addr_of!((*ptr).time_s).read_volatile();
            let ground_z = std::ptr::addr_of!((*ptr).ground_z).read_volatile();
            let cache_gen = std::ptr::addr_of!((*ptr).cache_gen).read_volatile();
            let cam_pos = std::ptr::addr_of!((*ptr).cam_pos).read_volatile();
            let cam_fwd = std::ptr::addr_of!((*ptr).cam_fwd).read_volatile();
            let cam_right = std::ptr::addr_of!((*ptr).cam_right).read_volatile();
            let cam_up = std::ptr::addr_of!((*ptr).cam_up).read_volatile();
            let sun_dir = std::ptr::addr_of!((*ptr).sun_dir).read_volatile();
            let sun_rgb = std::ptr::addr_of!((*ptr).sun_rgb).read_volatile();
            let amb_rgb = std::ptr::addr_of!((*ptr).amb_rgb).read_volatile();
            raw_meshes.clear();
            raw_meshes.reserve(mc);
            if mc > 0 {
                volatile_copy_bytes(
                    std::ptr::addr_of!((*ptr).meshes).cast::<u8>(),
                    raw_meshes.as_mut_ptr().cast::<u8>(),
                    mc * std::mem::size_of::<ShmMeshV3>(),
                );
                raw_meshes.set_len(mc);
            }
            raw_particles.clear();
            raw_particles.reserve(pc);
            if pc > 0 {
                volatile_copy_bytes(
                    std::ptr::addr_of!((*ptr).particles).cast::<u8>(),
                    raw_particles.as_mut_ptr().cast::<u8>(),
                    pc * std::mem::size_of::<ShmParticleV3>(),
                );
                raw_particles.set_len(pc);
            }
            raw_fx.clear();
            raw_fx.reserve(tc);
            if tc > 0 {
                volatile_copy_bytes(
                    std::ptr::addr_of!((*ptr).fx_textures).cast::<u8>(),
                    raw_fx.as_mut_ptr().cast::<u8>(),
                    tc * 260,
                );
                raw_fx.set_len(tc);
            }
            std::sync::atomic::fence(Acquire);
            let s1 = std::ptr::addr_of!((*ptr).pub_seq).read_volatile();
            if s0 == s1 {
                let meshes: Vec<ShmMeshV4> = raw_meshes.iter().map(ShmMeshV3::widen).collect();
                let particles: Vec<ShmParticleV4> = raw_particles.iter().map(ShmParticleV3::widen).collect();
                let fx_textures = raw_fx.iter().map(|p| cstr_field(p)).collect();
                let ped_xy = meshes.first().map_or([cam_pos[0], cam_pos[1]], |m| [m.pos[0], m.pos[1]]);
                let snap = Arc::new(SceneSnap {
                    shm_version: 3,
                    enable_bloom: true,
                    fov_deg,
                    time_s,
                    ground_z,
                    cache_gen,
                    cam_pos,
                    cam_fwd,
                    cam_right,
                    cam_up,
                    sun_dir,
                    sun_rgb,
                    amb_rgb,
                    bloom_strength: 0.32,
                    bloom_threshold: 1.05,
                    exposure_bias: 1.0,
                    ped_ground_pos: [ped_xy[0], ped_xy[1], ground_z],
                    meshes,
                    particles,
                    fx_textures,
                });
                *last_ver = SHM_VERSION_V3;
                *last_seq = s0;
                *last_ptick = ptick;
                *last_snap = Some(Arc::clone(&snap));
                return ReadStatus::Ok(snap);
            }
            std::hint::spin_loop();
        }
    }
    ReadStatus::EmptyOrStale
}

fn read_scene() -> Option<Arc<SceneSnap>> {
    let now = tick_ms();
    let mut guard = SHM.lock().unwrap_or_else(|e| e.into_inner());
    if guard.mapping.is_none() {
        let last = LAST_OPEN_TRY_MS.load(Relaxed);
        if now.saturating_sub(last) < OPEN_RETRY_MS {
            return None;
        }
        LAST_OPEN_TRY_MS.store(now, Relaxed);
        guard.mapping = try_open_shm();
        if guard.mapping.is_some() {
            LAST_HEARTBEAT_MS.store(0, Relaxed);
            guard.clear_cache();
        }
    } else if matches!(guard.mapping, Some(ShmMapping::V3 { .. })) {
        // Periodically check if a newer VIWP0004 publisher came online after V3.
        let last_v4 = LAST_V4_PROBE_MS.load(Relaxed);
        if now.saturating_sub(last_v4) >= OPEN_RETRY_MS {
            LAST_V4_PROBE_MS.store(now, Relaxed);
            if let Some(v4) = try_open_v4() {
                guard.mapping = Some(v4);
                LAST_HEARTBEAT_MS.store(0, Relaxed);
                guard.clear_cache();
            }
        }
    }
    let state = &mut *guard;
    let status = match state.mapping.as_ref()? {
        ShmMapping::V4 { ptr, .. } => {
            read_scene_v4(*ptr, now, &mut state.last_ver, &mut state.last_seq, &mut state.last_ptick, &mut state.last_snap)
        }
        ShmMapping::V3 { ptr, .. } => {
            read_scene_v3(*ptr, now, &mut state.last_ver, &mut state.last_seq, &mut state.last_ptick, &mut state.last_snap)
        }
    };
    match status {
        ReadStatus::Ok(snap) => Some(snap),
        ReadStatus::EmptyOrStale => {
            state.clear_cache();
            None
        }
        ReadStatus::InvalidHeader => {
            state.mapping = None;
            state.clear_cache();
            LAST_HEARTBEAT_MS.store(0, Relaxed);
            LAST_OPEN_TRY_MS.store(now.saturating_sub(OPEN_RETRY_MS), Relaxed);
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal math (row-vector convention: `p' = mul(float4(p, 1), M)`).
// ---------------------------------------------------------------------------

type M4 = [[f32; 4]; 4];

fn m4_identity() -> M4 {
    [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]
}

fn m4_mul(a: &M4, b: &M4) -> M4 {
    let mut r = [[0.0f32; 4]; 4];
    for i in 0..4 {
        for j in 0..4 {
            r[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j] + a[i][3] * b[3][j];
        }
    }
    r
}

fn v3_dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn v3_add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn v3_cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn v3_sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn v3_dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = v3_sub(a, b);
    d[0] * d[0] + d[1] * d[1] + d[2] * d[2]
}

fn v3_norm(a: [f32; 3], fb: [f32; 3]) -> [f32; 3] {
    let l = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt();
    if l > 1e-5 && l.is_finite() { [a[0] / l, a[1] / l, a[2] / l] } else { fb }
}

fn q_norm(q: [f32; 4]) -> [f32; 4] {
    let l = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if l > 1e-8 && l.is_finite() { [q[0] / l, q[1] / l, q[2] / l, q[3] / l] } else { [0.0, 0.0, 0.0, 1.0] }
}

#[inline]
fn m4_trs_unit(p: [f32; 3], q: [f32; 4], s: [f32; 3]) -> M4 {
    let (xx, yy, zz) = (q[0] * q[0], q[1] * q[1], q[2] * q[2]);
    let (xy, xz, yz) = (q[0] * q[1], q[0] * q[2], q[1] * q[2]);
    let (wx, wy, wz) = (q[3] * q[0], q[3] * q[1], q[3] * q[2]);
    [
        [(1.0 - 2.0 * (yy + zz)) * s[0], (2.0 * (xy + wz)) * s[0], (2.0 * (xz - wy)) * s[0], 0.0],
        [(2.0 * (xy - wz)) * s[1], (1.0 - 2.0 * (xx + zz)) * s[1], (2.0 * (yz + wx)) * s[1], 0.0],
        [(2.0 * (xz + wy)) * s[2], (2.0 * (yz - wx)) * s[2], (1.0 - 2.0 * (xx + yy)) * s[2], 0.0],
        [p[0], p[1], p[2], 1.0],
    ]
}

fn m4_trs(p: [f32; 3], q: [f32; 4], s: [f32; 3]) -> M4 {
    m4_trs_unit(sanitize_vec3(p, [0.0, 0.0, 0.0]), q_norm(q), sanitize_vec3(s, [1.0, 1.0, 1.0]))
}

/// Full 4x4 affine matrix inverse (`[A, 0; t, 1]^-1 = [A^-1, 0; -t * A^-1, 1]`).
/// Handles non-uniform and negative/mirrored `bind_scale` bones (e.g. `[-1, -1, -1]`
/// mirrored wheels) accurately without shearing or flipping geometry.
fn m4_inv_affine(a: &M4) -> M4 {
    let r0 = [f64::from(a[0][0]), f64::from(a[0][1]), f64::from(a[0][2])];
    let r1 = [f64::from(a[1][0]), f64::from(a[1][1]), f64::from(a[1][2])];
    let r2 = [f64::from(a[2][0]), f64::from(a[2][1]), f64::from(a[2][2])];
    let c0 = [r1[1] * r2[2] - r1[2] * r2[1], r1[2] * r2[0] - r1[0] * r2[2], r1[0] * r2[1] - r1[1] * r2[0]];
    let c1 = [r2[1] * r0[2] - r2[2] * r0[1], r2[2] * r0[0] - r2[0] * r0[2], r2[0] * r0[1] - r2[1] * r0[0]];
    let c2 = [r0[1] * r1[2] - r0[2] * r1[1], r0[2] * r1[0] - r0[0] * r1[2], r0[0] * r1[1] - r0[1] * r1[0]];
    let det = r0[0] * c0[0] + r0[1] * c0[1] + r0[2] * c0[2];
    if !det.is_finite() || det.abs() < 1e-12 {
        return m4_identity();
    }
    let inv_det = 1.0 / det;
    // Adjugate is transpose of cofactor matrix
    let inv = [
        [(c0[0] * inv_det) as f32, (c1[0] * inv_det) as f32, (c2[0] * inv_det) as f32],
        [(c0[1] * inv_det) as f32, (c1[1] * inv_det) as f32, (c2[1] * inv_det) as f32],
        [(c0[2] * inv_det) as f32, (c1[2] * inv_det) as f32, (c2[2] * inv_det) as f32],
    ];
    let (tx, ty, tz) = (a[3][0], a[3][1], a[3][2]);
    [
        [inv[0][0], inv[0][1], inv[0][2], 0.0],
        [inv[1][0], inv[1][1], inv[1][2], 0.0],
        [inv[2][0], inv[2][1], inv[2][2], 0.0],
        [
            -(tx * inv[0][0] + ty * inv[1][0] + tz * inv[2][0]),
            -(tx * inv[0][1] + ty * inv[1][1] + tz * inv[2][1]),
            -(tx * inv[0][2] + ty * inv[1][2] + tz * inv[2][2]),
            1.0,
        ],
    ]
}

/// Legacy V3 uniform-scale shorthand: `[s, 0.0, 0.0]` expands to `[s, s, s]`.
fn resolve_scale_xyz(s: [f32; 3]) -> [f32; 3] {
    if !s.iter().all(|c| c.is_finite()) {
        return [1.0, 1.0, 1.0];
    }
    if s[1] == 0.0 && s[2] == 0.0 {
        [s[0], s[0], s[0]]
    } else {
        s
    }
}

struct CameraBasis {
    pos: [f32; 3],
    right: [f32; 3],
    up: [f32; 3],
    back: [f32; 3],
    view_proj: M4,
    proj_a: f32,
    proj_b: f32,
}

fn build_camera(
    snap: &SceneSnap,
    planes: [f32; 2],
    fov_rad: f32,
    render: [u32; 2],
    jitter: [f32; 2],
    depth_inverted: bool,
) -> Option<CameraBasis> {
    let (rw, rh) = (f64::from(render[0].max(1)), f64::from(render[1].max(1)));
    let mut aspect = rw / rh;
    // Validate raw planes before min/max because Rust f32::min/max drop NaN.
    if !planes[0].is_finite() || !planes[1].is_finite() {
        return None;
    }
    let near = f64::from(planes[0].min(planes[1]));
    let far = f64::from(planes[0].max(planes[1]));
    if !(near > 0.0 && far > near && far.is_finite()) {
        return None;
    }

    let fallback_cam = || {
        let pos = sanitize_vec3(snap.cam_pos, [0.0, 0.0, 0.0]);
        let fwd = v3_norm(snap.cam_fwd, [0.0, -1.0, 0.0]);
        let back = [-fwd[0], -fwd[1], -fwd[2]];
        let raw_right = v3_norm(snap.cam_right, [1.0, 0.0, 0.0]);
        let raw_up = v3_norm(snap.cam_up, [0.0, 0.0, 1.0]);
        let right = v3_norm(v3_cross(raw_up, back), raw_right);
        let up = v3_norm(v3_cross(back, right), raw_up);
        let f = if fov_rad.is_finite() && fov_rad > 0.05 && fov_rad < 3.0 {
            f64::from(fov_rad)
        } else {
            let deg = if snap.fov_deg.is_finite() { snap.fov_deg.clamp(10.0, 140.0) } else { 60.0 };
            f64::from(deg).to_radians()
        };
        (pos, right, up, back, f)
    };

    let (pos, right, up, back, fov) = if let Some(cam) = crate::dlssfg::camera_now() {
        let m = cam.matrix;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (r64, u64, b64, at64) = (axis(0), axis(1), axis(2), axis(3));
        let dot64 = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let cross64 = |a: [f64; 3], b: [f64; 3]| {
            [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
        };
        let finite = [r64, u64, b64, at64].iter().flatten().all(|v| v.is_finite());
        let unit = |a: [f64; 3]| (dot64(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot64(a, b).abs() < 0.02;
        let right_handed = dot64(cross64(r64, u64), b64) > 0.5;
        let ortho = finite
            && right_handed
            && unit(r64)
            && unit(u64)
            && unit(b64)
            && square(r64, u64)
            && square(u64, b64)
            && square(b64, r64);
        let cam_fov = f64::from(cam.fov_degrees).to_radians();
        let fov_consistent = cam_fov.is_finite()
            && cam_fov > 0.05
            && cam_fov < 3.0
            && (!(fov_rad.is_finite() && fov_rad > 0.05 && fov_rad < 3.0)
                || (cam_fov - f64::from(fov_rad)).abs() <= 0.05 * cam_fov.max(f64::from(fov_rad)));
        let (cn, cf) = (f64::from(cam.near.min(cam.far)), f64::from(cam.near.max(cam.far)));
        let close = |x: f64, y: f64| (x - y).abs() <= 1e-3 * x.abs().max(y.abs());
        let planes_ok = cam.near.is_finite() && cam.far.is_finite() && close(cn, near) && close(cf, far);
        if ortho && fov_consistent && planes_ok {
            if cam.aspect.is_finite() && cam.aspect > 0.1 && cam.aspect < 10.0 {
                aspect = f64::from(cam.aspect);
            }
            (
                [m[3][0], m[3][1], m[3][2]],
                [m[0][0], m[0][1], m[0][2]],
                [m[1][0], m[1][1], m[1][2]],
                [m[2][0], m[2][1], m[2][2]],
                cam_fov,
            )
        } else {
            fallback_cam()
        }
    } else {
        fallback_cam()
    };

    let (p64, r64, u64, b64) = (
        [f64::from(pos[0]), f64::from(pos[1]), f64::from(pos[2])],
        [f64::from(right[0]), f64::from(right[1]), f64::from(right[2])],
        [f64::from(up[0]), f64::from(up[1]), f64::from(up[2])],
        [f64::from(back[0]), f64::from(back[1]), f64::from(back[2])],
    );
    let dot64 = |x: [f64; 3], y: [f64; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    let view = [
        [r64[0], u64[0], b64[0], 0.0],
        [r64[1], u64[1], b64[1], 0.0],
        [r64[2], u64[2], b64[2], 0.0],
        [-dot64(p64, r64), -dot64(p64, u64), -dot64(p64, b64), 1.0],
    ];
    let sy = 1.0 / (fov * 0.5).tan();
    let sx = sy / aspect;
    let (a, b) = if depth_inverted {
        (near / (far - near), near * far / (far - near))
    } else {
        (far / (near - far), near * far / (near - far))
    };
    let jx = if jitter[0].is_finite() { f64::from(jitter[0]) * (2.0 / rw) } else { 0.0 };
    let jy = if jitter[1].is_finite() { -f64::from(jitter[1]) * (2.0 / rh) } else { 0.0 };
    let proj = [
        [sx, 0.0, 0.0, 0.0],
        [0.0, sy, 0.0, 0.0],
        [-jx, -jy, a, -1.0],
        [0.0, 0.0, b, 0.0],
    ];
    let mut view_proj = [[0.0f32; 4]; 4];
    for i in 0..4 {
        for j in 0..4 {
            view_proj[i][j] = (view[i][0] * proj[0][j]
                + view[i][1] * proj[1][j]
                + view[i][2] * proj[2][j]
                + view[i][3] * proj[3][j]) as f32;
        }
    }
    Some(CameraBasis { pos, right, up, back, view_proj, proj_a: a as f32, proj_b: b as f32 })
}

// ---------------------------------------------------------------------------
// Minimal RFC-2083 8-bit PNG decoder, 3-way `_S` channel canonicalizer,
// alpha-border RGB bleed, and full CPU mipmap generator.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct DecodedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TexKind {
    SrgbColor,
    NormalMap,
    LinearData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpecPacking {
    Smr,
    Srm,
    Srao,
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (ia, ib, ic) = (i32::from(a), i32::from(b), i32::from(c));
    let p = ia + ib - ic;
    let pa = (p - ia).abs();
    let pb = (p - ib).abs();
    let pc = (p - ic).abs();
    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
}

fn validate_shm_asset_path(path: &Path, expected_ext: &str) -> bool {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') || raw.starts_with("\\\\") || raw.starts_with("//") {
        return false;
    }
    if path.components().any(|c| matches!(c, Component::Prefix(p) if matches!(p.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..) | std::path::Prefix::DeviceNS(..)))) {
        return false;
    }
    if !path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case(expected_ext)) {
        return false;
    }
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn safe_child_filename_cached(canon_dir: &Path, dir: &Path, name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
    {
        return None;
    }
    let rel = Path::new(trimmed);
    let mut comps = rel.components();
    if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
        return None;
    }
    let joined = dir.join(trimmed);
    if !joined.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("png")) {
        return None;
    }
    let canon_file = std::fs::canonicalize(&joined).ok()?;
    (canon_file.starts_with(canon_dir) && canon_file.is_file()).then_some(canon_file)
}

fn decode_png(path: &Path) -> Option<DecodedImage> {
    if !validate_shm_asset_path(path, "png") {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_PNG_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_PNG_BYTES) as usize);
    (&mut file).take(MAX_PNG_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_PNG_BYTES || bytes.len() < 33 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut off = 8usize;
    let (mut w, mut h, mut ct) = (0u32, 0u32, 0u8);
    let (mut saw_ihdr, mut saw_plte, mut saw_trns, mut saw_idat, mut idat_done, mut saw_iend) =
        (false, false, false, false, false, false);
    let (mut trns_gray, mut trns_rgb): (Option<u8>, Option<[u8; 3]>) = (None, None);
    let mut idat = Vec::new();
    let mut plte: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    while off.checked_add(12)? <= bytes.len() {
        let len = u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize;
        let kind = &bytes[off + 4..off + 8];
        let data_start = off.checked_add(8)?;
        let data_end = data_start.checked_add(len)?;
        let crc_end = data_end.checked_add(4)?;
        if crc_end > bytes.len() {
            return None;
        }
        let payload = &bytes[data_start..data_end];
        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        if zlib_rs::crc32::crc32(0, &bytes[off + 4..data_end]) != expected_crc {
            return None;
        }
        if !saw_ihdr {
            if kind != b"IHDR" || len != 13 {
                return None;
            }
            w = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
            h = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bd = payload[8];
            ct = payload[9];
            let comp = payload[10];
            let filt = payload[11];
            let il = payload[12];
            if w == 0 || h == 0 || w > 4096 || h > 4096 || bd != 8 || comp != 0 || filt != 0 || il != 0 {
                return None;
            }
            if !matches!(ct, 0 | 2 | 3 | 4 | 6) {
                return None;
            }
            saw_ihdr = true;
        } else if kind == b"IHDR" {
            return None;
        } else if kind == b"PLTE" {
            if saw_plte || saw_idat || ct == 0 || ct == 4 || len == 0 || len > 768 || len % 3 != 0 {
                return None;
            }
            saw_plte = true;
            for c in payload.chunks_exact(3) {
                plte.push([c[0], c[1], c[2]]);
            }
        } else if kind == b"tRNS" {
            if saw_trns || saw_idat || ct == 4 || ct == 6 {
                return None;
            }
            saw_trns = true;
            match ct {
                0 => {
                    if len != 2 {
                        return None;
                    }
                    trns_gray = Some(payload[1]);
                }
                2 => {
                    if len != 6 {
                        return None;
                    }
                    trns_rgb = Some([payload[1], payload[3], payload[5]]);
                }
                3 => {
                    if !saw_plte || len > plte.len() {
                        return None;
                    }
                    trns.extend_from_slice(payload);
                }
                _ => return None,
            }
        } else if kind == b"IDAT" {
            if idat_done || (ct == 3 && !saw_plte) {
                return None;
            }
            if idat.len().checked_add(len)? > MAX_PNG_BYTES as usize {
                return None;
            }
            saw_idat = true;
            idat.extend_from_slice(payload);
        } else if kind == b"IEND" {
            if len != 0 {
                return None;
            }
            saw_iend = true;
            break;
        } else if saw_idat {
            idat_done = true;
        }
        off = crc_end;
    }
    if !saw_ihdr || !saw_idat || !saw_iend || (ct == 3 && !saw_plte) {
        return None;
    }
    let bpp: usize = match ct {
        6 => 4,
        2 => 3,
        0 | 3 => 1,
        4 => 2,
        _ => return None,
    };
    let stride = (w as usize).checked_mul(bpp)?;
    let raw_len = (h as usize).checked_mul(stride.checked_add(1)?)?;
    let mut raw = vec![0u8; raw_len];
    let (out, rc) = zlib_rs::decompress_slice(&mut raw, &idat, Default::default());
    if rc != zlib_rs::ReturnCode::Ok || out.len() != raw_len {
        return None;
    }
    let mut recon = vec![0u8; (h as usize).checked_mul(stride)?];
    for y in 0..h as usize {
        let ftype = raw[y * (stride + 1)];
        let src = &raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)];
        let dst_off = y * stride;
        let (prev_rows, cur_rows) = recon.split_at_mut(dst_off);
        let dst = &mut cur_rows[..stride];
        match ftype {
            0 => dst.copy_from_slice(src),
            1 => {
                dst[..bpp].copy_from_slice(&src[..bpp]);
                for x in bpp..stride {
                    dst[x] = src[x].wrapping_add(dst[x - bpp]);
                }
            }
            2 => {
                if y == 0 {
                    dst.copy_from_slice(src);
                } else {
                    let up = &prev_rows[dst_off - stride..];
                    for x in 0..stride {
                        dst[x] = src[x].wrapping_add(up[x]);
                    }
                }
            }
            3 => {
                if y == 0 {
                    dst[..bpp].copy_from_slice(&src[..bpp]);
                    for x in bpp..stride {
                        dst[x] = src[x].wrapping_add(dst[x - bpp] >> 1);
                    }
                } else {
                    let up = &prev_rows[dst_off - stride..];
                    for x in 0..bpp {
                        dst[x] = src[x].wrapping_add(up[x] >> 1);
                    }
                    for x in bpp..stride {
                        dst[x] = src[x].wrapping_add(((u16::from(dst[x - bpp]) + u16::from(up[x])) >> 1) as u8);
                    }
                }
            }
            4 => {
                if y == 0 {
                    dst[..bpp].copy_from_slice(&src[..bpp]);
                    for x in bpp..stride {
                        dst[x] = src[x].wrapping_add(paeth(dst[x - bpp], 0, 0));
                    }
                } else {
                    let up = &prev_rows[dst_off - stride..];
                    for x in 0..bpp {
                        dst[x] = src[x].wrapping_add(paeth(0, up[x], 0));
                    }
                    for x in bpp..stride {
                        dst[x] = src[x].wrapping_add(paeth(dst[x - bpp], up[x], up[x - bpp]));
                    }
                }
            }
            _ => return None,
        }
    }
    let rgba = match ct {
        6 => recon,
        2 => {
            let mut o = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for px in recon.chunks_exact(3) {
                let a = if trns_rgb == Some([px[0], px[1], px[2]]) { 0 } else { 255 };
                o.extend_from_slice(&[px[0], px[1], px[2], a]);
            }
            o
        }
        4 => {
            let mut o = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for px in recon.chunks_exact(2) {
                o.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            o
        }
        3 => {
            let mut o = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &idx in &recon {
                let &rgb = plte.get(idx as usize)?;
                let a = trns.get(idx as usize).copied().unwrap_or(255);
                o.extend_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
            }
            o
        }
        _ => {
            let mut o = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &g in &recon {
                let a = if trns_gray == Some(g) { 0 } else { 255 };
                o.extend_from_slice(&[g, g, g, a]);
            }
            o
        }
    };
    Some(DecodedImage { width: w, height: h, rgba })
}

fn srgb_to_lin_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        std::array::from_fn(|i| {
            let c = (i as f32) * (1.0 / 255.0);
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        })
    })
}

fn lin_to_srgb_lut() -> &'static [u8; 4096] {
    static LUT: OnceLock<[u8; 4096]> = OnceLock::new();
    LUT.get_or_init(|| {
        std::array::from_fn(|i| {
            let x = (i as f32) * (1.0 / 4095.0);
            let s = 1.055 * x.powf(1.0 / 2.4) - 0.055;
            (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
        })
    })
}

#[inline(always)]
fn lin_to_srgb_fast(v: f32, tbl: &[u8; 4096]) -> u8 {
    if !(v > 0.0) {
        return 0;
    }
    let c = v.min(1.0);
    if c <= 0.0031308 {
        return (c * (12.92 * 255.0) + 0.5) as u8;
    }
    tbl[(c * 4095.0 + 0.5) as usize]
}

/// Empirically verified 3-way `_S` channel classifier + canonicalizer ->
/// unified `(R=Spec, G=Metal, B=Rough, A=AO)`.
fn classify_spec_packing(rgba: &[u8]) -> SpecPacking {
    let n = rgba.len() / 4;
    if n == 0 {
        return SpecPacking::Smr;
    }
    let (mut lo_b, mut hi_b, mut mid_b, mut mid_g) = (0usize, 0usize, 0usize, 0usize);
    for px in rgba.chunks_exact(4) {
        let g = px[1];
        let b = px[2];
        if g > 30 && g < 205 {
            mid_g += 1;
        }
        if b <= 20 {
            lo_b += 1;
        } else if b >= 215 {
            hi_b += 1;
        }
        if b > 30 && b < 205 {
            mid_b += 1;
        }
    }
    let inv = 1.0 / (n as f32);
    let (f_lo_b, f_hi_b, f_mid_b, f_mid_g) =
        (lo_b as f32 * inv, hi_b as f32 * inv, mid_b as f32 * inv, mid_g as f32 * inv);
    if f_lo_b < 0.01 && f_hi_b > 0.85 && f_mid_g > 0.45 {
        SpecPacking::Srao
    } else if (f_lo_b + f_hi_b > 0.50) && (f_lo_b > 0.04) && (f_mid_g > f_mid_b + 0.25) {
        SpecPacking::Srm
    } else {
        SpecPacking::Smr
    }
}

fn is_binary_red_mask(img: &DecodedImage) -> bool {
    !img.rgba.is_empty()
        && img.rgba.chunks_exact(4).all(|p| p[1] <= 4 && p[2] <= 4)
        && img.rgba.chunks_exact(4).any(|p| p[0] >= 128)
}

fn canonicalize_spec_image(
    img: &mut DecodedImage,
    forced: Option<SpecPacking>,
    red_metal_mask: Option<&DecodedImage>,
) -> SpecPacking {
    let mode = forced.unwrap_or_else(|| classify_spec_packing(&img.rgba));
    match mode {
        SpecPacking::Smr => {}
        SpecPacking::Srm => {
            for px in img.rgba.chunks_exact_mut(4) {
                px.swap(1, 2);
            }
        }
        SpecPacking::Srao => {
            let use_mask = red_metal_mask.filter(|m| {
                m.width == img.width
                    && m.height == img.height
                    && m.rgba.len() == img.rgba.len()
                    && is_binary_red_mask(m)
            });
            for (idx, px) in img.rgba.chunks_exact_mut(4).enumerate() {
                let rough = px[1];
                let ao = px[2];
                let metal = use_mask.map_or(0u8, |m| m.rgba[idx * 4]);
                px[1] = metal;
                px[2] = rough;
                px[3] = ao;
            }
        }
    }
    mode
}

/// Bleeds opaque neighbor RGB into `A == 0` transparent border texels (2-ring dilation)
/// so hardware bilinear/anisotropic filtering at alpha silhouettes never pulls dark `(0,0,0)` halos.
fn bleed_transparent_borders(w: u32, h: u32, rgba: &mut [u8]) {
    let (w, h) = (w as usize, h as usize);
    let Some(expected) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
        return;
    };
    if w == 0 || h == 0 || rgba.len() != expected {
        return;
    }
    // 0 = empty, 1 = seeded, 2 = queued for ring 1 (deduped in O(1), no sort needed).
    let mut state = vec![0u8; w * h];
    let (mut has_zero, mut has_nonzero) = (false, false);
    for (i, px) in rgba.chunks_exact(4).enumerate() {
        if px[3] > 0 {
            state[i] = 1;
            has_nonzero = true;
        } else {
            has_zero = true;
        }
    }
    if !has_zero || !has_nonzero {
        return;
    }
    let to_lin = srgb_to_lin_lut();
    let to_srgb = lin_to_srgb_lut();
    let mut pending: Vec<(usize, [u8; 3])> = Vec::new();
    // Ring 0: inspect only A==0 pixels adjacent to a seeded pixel.
    for y in 0..h {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        for x in 0..w {
            let idx = y * w + x;
            if state[idx] == 1 {
                continue;
            }
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(w - 1);
            let (mut r_acc, mut g_acc, mut b_acc, mut w_acc) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    let nidx = ny * w + nx;
                    if state[nidx] == 1 {
                        let o = nidx * 4;
                        let wt = f32::from(rgba[o + 3].max(1));
                        r_acc += to_lin[rgba[o] as usize] * wt;
                        g_acc += to_lin[rgba[o + 1] as usize] * wt;
                        b_acc += to_lin[rgba[o + 2] as usize] * wt;
                        w_acc += wt;
                    }
                }
            }
            if w_acc > 0.0 {
                let inv_w = 1.0 / w_acc;
                pending.push((
                    idx,
                    [
                        lin_to_srgb_fast(r_acc * inv_w, to_srgb),
                        lin_to_srgb_fast(g_acc * inv_w, to_srgb),
                        lin_to_srgb_fast(b_acc * inv_w, to_srgb),
                    ],
                ));
            }
        }
    }
    if pending.is_empty() {
        return;
    }
    let mut ring1_candidates: Vec<usize> = Vec::with_capacity(pending.len() * 4);
    for &(idx, rgb) in &pending {
        let o = idx * 4;
        rgba[o] = rgb[0];
        rgba[o + 1] = rgb[1];
        rgba[o + 2] = rgb[2];
        state[idx] = 1;
    }
    for &(idx, _) in &pending {
        let y = idx / w;
        let x = idx % w;
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        let x0 = x.saturating_sub(1);
        let x1 = (x + 1).min(w - 1);
        for ny in y0..=y1 {
            for nx in x0..=x1 {
                let nidx = ny * w + nx;
                if state[nidx] == 0 {
                    state[nidx] = 2;
                    ring1_candidates.push(nidx);
                }
            }
        }
    }
    if ring1_candidates.is_empty() {
        return;
    }
    pending.clear();
    for idx in ring1_candidates {
        let y = idx / w;
        let x = idx % w;
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        let x0 = x.saturating_sub(1);
        let x1 = (x + 1).min(w - 1);
        let (mut r_acc, mut g_acc, mut b_acc, mut w_acc) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        for ny in y0..=y1 {
            for nx in x0..=x1 {
                let nidx = ny * w + nx;
                if state[nidx] == 1 {
                    let o = nidx * 4;
                    let wt = f32::from(rgba[o + 3].max(1));
                    r_acc += to_lin[rgba[o] as usize] * wt;
                    g_acc += to_lin[rgba[o + 1] as usize] * wt;
                    b_acc += to_lin[rgba[o + 2] as usize] * wt;
                    w_acc += wt;
                }
            }
        }
        if w_acc > 0.0 {
            let inv_w = 1.0 / w_acc;
            pending.push((
                idx,
                [
                    lin_to_srgb_fast(r_acc * inv_w, to_srgb),
                    lin_to_srgb_fast(g_acc * inv_w, to_srgb),
                    lin_to_srgb_fast(b_acc * inv_w, to_srgb),
                ],
            ));
        }
    }
    for &(idx, rgb) in &pending {
        let o = idx * 4;
        rgba[o] = rgb[0];
        rgba[o + 1] = rgb[1];
        rgba[o + 2] = rgb[2];
    }
}

struct MipLevel {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn build_mip_chain(img: &DecodedImage, kind: TexKind) -> (Vec<MipLevel>, bool) {
    let has_alpha = matches!(kind, TexKind::SrgbColor) && img.rgba.chunks_exact(4).any(|p| p[3] < 250);
    let mut mip0 = img.rgba.clone();
    match kind {
        TexKind::SrgbColor => {
            if has_alpha {
                bleed_transparent_borders(img.width, img.height, &mut mip0);
            }
        }
        TexKind::NormalMap => {
            // Standard +Z tangent-space XY normal maps (matching `ps_main` nz reconstruction).
            // Mip 0 stores Toksvig normal length = 1.0 (255) in Alpha.
            for px in mip0.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        TexKind::LinearData => {}
    }

    let mip_count = (img.width.max(img.height).max(1).ilog2() + 1) as usize;
    let mut mips = Vec::with_capacity(mip_count);
    let to_lin = srgb_to_lin_lut();
    let to_srgb = lin_to_srgb_lut();

    // For normal maps, decode mip 0 directly on the fly while building mip 1 so
    // `nrm_prev` starts at `(w/2) x (h/2)` (4x lower peak RAM on 4K normal maps).
    let mut nrm_prev: Vec<[f32; 3]> = Vec::new();
    mips.push(MipLevel { width: img.width, height: img.height, rgba: mip0 });

    #[inline(always)]
    fn decode_normal_px(p: &[u8]) -> [f32; 3] {
        let nx = f32::from(p[0]) * (2.0 / 255.0) - 1.0;
        let ny = f32::from(p[1]) * (2.0 / 255.0) - 1.0;
        let nz = (1.0 - (nx * nx + ny * ny)).max(0.0).sqrt().max(1e-4);
        v3_norm([nx, ny, nz], [0.0, 0.0, 1.0])
    }

    while mips.last().is_some_and(|m| m.width > 1 || m.height > 1) {
        let prev = mips.last().unwrap();
        let (pw, ph) = (prev.width as usize, prev.height as usize);
        let nw = (prev.width / 2).max(1) as usize;
        let nh = (prev.height / 2).max(1) as usize;
        let mut next_rgba = vec![0u8; nw * nh * 4];
        let mut next_nrm = if kind == TexKind::NormalMap { vec![[0.0f32; 3]; nw * nh] } else { Vec::new() };
        let from_mip0_bytes = kind == TexKind::NormalMap && nrm_prev.is_empty();

        for y in 0..nh {
            let sy0 = (y * 2).min(ph - 1);
            let sy1 = (y * 2 + 1).min(ph - 1);
            let row0 = sy0 * pw;
            let row1 = sy1 * pw;
            for x in 0..nw {
                let sx0 = (x * 2).min(pw - 1);
                let sx1 = (x * 2 + 1).min(pw - 1);
                let idxs = [row0 + sx0, row0 + sx1, row1 + sx0, row1 + sx1];
                let o = (y * nw + x) * 4;
                match kind {
                    TexKind::SrgbColor => {
                        let (mut r_prem, mut g_prem, mut b_prem, mut a_sum) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                        let (mut r_unw, mut g_unw, mut b_unw) = (0.0f32, 0.0f32, 0.0f32);
                        for si_px in idxs {
                            let si = si_px * 4;
                            let rl = to_lin[prev.rgba[si] as usize];
                            let gl = to_lin[prev.rgba[si + 1] as usize];
                            let bl = to_lin[prev.rgba[si + 2] as usize];
                            let al = f32::from(prev.rgba[si + 3]) * (1.0 / 255.0);
                            r_prem += rl * al;
                            g_prem += gl * al;
                            b_prem += bl * al;
                            a_sum += al;
                            r_unw += rl;
                            g_unw += gl;
                            b_unw += bl;
                        }
                        let (ro, go, bo) = if a_sum > 1e-5 {
                            let inv_a = 1.0 / a_sum;
                            (r_prem * inv_a, g_prem * inv_a, b_prem * inv_a)
                        } else {
                            (r_unw * 0.25, g_unw * 0.25, b_unw * 0.25)
                        };
                        next_rgba[o] = lin_to_srgb_fast(ro, to_srgb);
                        next_rgba[o + 1] = lin_to_srgb_fast(go, to_srgb);
                        next_rgba[o + 2] = lin_to_srgb_fast(bo, to_srgb);
                        next_rgba[o + 3] = ((a_sum * 0.25).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    }
                    TexKind::NormalMap => {
                        let mut avg = [0.0f32; 3];
                        if from_mip0_bytes {
                            for si_px in idxs {
                                let si = si_px * 4;
                                let n = decode_normal_px(&prev.rgba[si..si + 4]);
                                avg[0] += n[0] * 0.25;
                                avg[1] += n[1] * 0.25;
                                avg[2] += n[2] * 0.25;
                            }
                        } else {
                            for si_px in idxs {
                                let n = nrm_prev[si_px];
                                avg[0] += n[0] * 0.25;
                                avg[1] += n[1] * 0.25;
                                avg[2] += n[2] * 0.25;
                            }
                        }
                        next_nrm[y * nw + x] = avg;
                        let raw_len = (avg[0] * avg[0] + avg[1] * avg[1] + avg[2] * avg[2]).sqrt();
                        let toksvig = raw_len.clamp(0.05, 1.0);
                        let unit = if raw_len > 1e-5 {
                            let inv_l = 1.0 / raw_len;
                            [avg[0] * inv_l, avg[1] * inv_l, avg[2] * inv_l]
                        } else {
                            [0.0, 0.0, 1.0]
                        };
                        next_rgba[o] = ((unit[0] * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        next_rgba[o + 1] = ((unit[1] * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        next_rgba[o + 2] = ((unit[2] * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        next_rgba[o + 3] = (toksvig * 255.0 + 0.5) as u8;
                    }
                    TexKind::LinearData => {
                        let mut sums = [0u32; 4];
                        for si_px in idxs {
                            let si = si_px * 4;
                            for c in 0..4 {
                                sums[c] += u32::from(prev.rgba[si + c]);
                            }
                        }
                        for c in 0..4 {
                            next_rgba[o + c] = ((sums[c] + 2) / 4) as u8;
                        }
                    }
                }
            }
        }
        nrm_prev = next_nrm;
        mips.push(MipLevel { width: nw as u32, height: nh as u32, rgba: next_rgba });
    }

    (mips, has_alpha)
}

#[derive(Clone)]
struct GpuTex {
    res: ID3D12Resource,
    srv_format: DXGI_FORMAT,
    mip_levels: u32,
    has_alpha: bool,
    cpu_srv: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
}

fn upload_texture_batched(
    device: &ID3D12Device,
    list: &HostList,
    img: &DecodedImage,
    kind: TexKind,
    pending_bars: Option<&mut Vec<D3D12_RESOURCE_BARRIER>>,
) -> Option<(GpuTex, ID3D12Resource)> {
    let (mips, has_alpha) = build_mip_chain(img, kind);
    let fmt = match kind {
        TexKind::SrgbColor => DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        TexKind::NormalMap | TexKind::LinearData => DXGI_FORMAT_R8G8B8A8_UNORM,
    };
    let mip_levels = mips.len() as u16;
    let def_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let up_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    let tdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(img.width),
        Height: img.height,
        DepthOrArraySize: 1,
        MipLevels: mip_levels,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        ..Default::default()
    };

    // Compute 512-byte aligned subresource offsets and 256-byte aligned row pitches across all mips.
    let mut layouts: Vec<(u64, usize, u32, u32)> = Vec::with_capacity(mips.len());
    let mut total_up: u64 = 0;
    for m in &mips {
        total_up = total_up.checked_add(511)? & !511;
        let row_bytes = (m.width as usize).checked_mul(4)?;
        let pitch = row_bytes.checked_add(255)? & !255;
        layouts.push((total_up, pitch, m.width, m.height));
        total_up = total_up.checked_add((pitch.checked_mul(m.height as usize)?) as u64)?;
    }
    total_up = total_up.max(256);

    let bdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total_up,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut dst: Option<ID3D12Resource> = None;
    let mut up: Option<ID3D12Resource> = None;
    // SAFETY: D3D12 multi-mip texture upload via 512B/256B aligned staging buffer.
    // All `transmute_copy` borrows live through the synchronous `CopyTextureRegion`
    // and `ResourceBarrier` calls, and both resources are retained via `list.keep`.
    unsafe {
        device
            .CreateCommittedResource(&def_heap, D3D12_HEAP_FLAG_NONE, &tdesc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut dst)
            .ok()?;
        device
            .CreateCommittedResource(&up_heap, D3D12_HEAP_FLAG_NONE, &bdesc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut up)
            .ok()?;
        let (dst, up) = (dst?, up?);
        let mut p = std::ptr::null_mut();
        let empty_read = D3D12_RANGE { Begin: 0, End: 0 };
        up.Map(0, Some(&empty_read), Some(&mut p)).ok()?;
        let dst_p = p.cast::<u8>();
        for (mip_idx, m) in mips.iter().enumerate() {
            let (offset, pitch, mw, mh) = layouts[mip_idx];
            let row_bytes = (mw as usize) * 4;
            let base = dst_p.add(offset as usize);
            for y in 0..mh as usize {
                std::ptr::copy_nonoverlapping(m.rgba.as_ptr().add(y * row_bytes), base.add(y * pitch), row_bytes);
            }
        }
        let written = D3D12_RANGE { Begin: 0, End: total_up as usize };
        up.Unmap(0, Some(&written));
        if pending_bars.is_none() {
            list.note_gpu_work();
            list.flush_pending_barriers();
        }
        for (mip_idx, &(offset, pitch, mw, mh)) in layouts.iter().enumerate() {
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&up),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: offset,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: fmt,
                            Width: mw,
                            Height: mh,
                            Depth: 1,
                            RowPitch: pitch as u32,
                        },
                    },
                },
            };
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&dst),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: mip_idx as u32 },
            };
            list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
        }
        let bar = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&dst),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                    StateAfter: D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                        | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                }),
            },
        };
        list.keep(&dst);
        list.keep(&up);
        if let Some(bars) = pending_bars {
            bars.push(bar);
        } else {
            list.list.ResourceBarrier(&[bar]);
        }
        Some((
            GpuTex {
                res: dst,
                srv_format: fmt,
                mip_levels: u32::from(mip_levels),
                has_alpha,
                cpu_srv: None,
            },
            up,
        ))
    }
}

fn upload_texture(
    device: &ID3D12Device,
    list: &HostList,
    img: &DecodedImage,
    kind: TexKind,
) -> Option<(GpuTex, ID3D12Resource)> {
    upload_texture_batched(device, list, img, kind, None)
}

// ---------------------------------------------------------------------------
// Dual `VIMESH01` + `VIMESH02` loader, 64B `GpuMeshVert`, Lengyel/MikkTSpace
// CPU tangent generator, vertex-color classifier, and sibling auto-discovery.
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct GpuMeshVert {
    pos: [f32; 3],       // 0..12   POSITION      R32G32B32_FLOAT
    nrm: [f32; 3],       // 12..24  NORMAL        R32G32B32_FLOAT
    uv: [f32; 2],        // 24..32  TEXCOORD0     R32G32_FLOAT
    tan: [f32; 4],       // 32..48  TANGENT0      R32G32B32A32_FLOAT
    bones: [u16; 4],     // 48..56  BLENDINDICES0 R16G16B16A16_UINT
    weights: [u8; 4],    // 56..60  BLENDWEIGHT0  R8G8B8A8_UNORM
    rgba: [u8; 4],       // 60..64  COLOR0        R8G8B8A8_UNORM
}

const _: () = assert!(std::mem::size_of::<GpuMeshVert>() == 64);

#[derive(Clone, Copy)]
struct VimeshBone {
    parent: i32,
}

#[derive(Clone, Copy)]
struct VimeshKey {
    pos: [f32; 3],
    quat: [f32; 4],
    scale: [f32; 3],
}

#[derive(Clone, Copy)]
struct SubmeshDefaults {
    has_v2_defaults: bool,
    blend_mode: u32,
    two_sided: bool,
    shader_style: u32,
    tint: [f32; 4],
    edge_rgb: [f32; 4],
    uv_scale_pan: [f32; 4],
    mat_params: [f32; 4], // [emissive_mult, alpha_clip, uv_rot_turns, soft_depth_m]
}

impl Default for SubmeshDefaults {
    fn default() -> Self {
        Self {
            has_v2_defaults: false,
            blend_mode: 0,
            two_sided: false,
            shader_style: 0,
            tint: [1.0, 1.0, 1.0, 1.0],
            edge_rgb: [1.0, 1.0, 1.0, 1.0],
            uv_scale_pan: [1.0, 1.0, 0.0, 0.0],
            mat_params: [1.0, 0.333, 0.0, 0.0],
        }
    }
}

struct GpuSubmesh {
    first_index: u32,
    index_count: u32,
    defaults: SubmeshDefaults,
    tex_s_packing: SpecPacking,
    tex_d: Option<GpuTex>,
    tex_n: Option<GpuTex>,
    tex_e: Option<GpuTex>,
    tex_s: Option<GpuTex>,
    tex_m: Option<GpuTex>,
}

struct GpuMesh {
    _vb: ID3D12Resource,
    _ib: ID3D12Resource,
    vb_view: D3D12_VERTEX_BUFFER_VIEW,
    ib_view: D3D12_INDEX_BUFFER_VIEW,
    submeshes: Vec<GpuSubmesh>,
    stem_lower: String,
    winding_sign: f32,
    flags: u32,
    vcol_mode: u32,
    loop_start_frame: u32,
    anim_fps: f32,
    anim_frames: u32,
    bones: Vec<VimeshBone>,
    inv_bind: Vec<M4>,
    anim_keys: Vec<VimeshKey>,
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_i32(b: &[u8], o: usize) -> i32 {
    i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_f32(b: &[u8], o: usize) -> f32 {
    f32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn cstr_field(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

#[inline]
fn cstr_bytes_as_str(b: &[u8]) -> Option<&str> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    std::str::from_utf8(&b[..end]).ok()
}

/// Classifies per-vertex colors across a mesh:
/// - `0`: all white `[255, 255, 255, 255]` (neutral).
/// - `2`: single-channel Red scalar mask (`G == 0 && B == 0 && A == 255` with any `R < 255`).
/// - `3`: legacy BGRA-swizzled Blue scalar mask (`R == 0 && G == 0 && A == 255` with any `B < 255`).
/// - `1`: full sRGB RGBA vertex color.
fn detect_vcol_mode(verts: &[GpuMeshVert]) -> u32 {
    if verts.is_empty() || verts.iter().all(|v| v.rgba == [255, 255, 255, 255]) {
        return 0;
    }
    let a0 = verts[0].rgba[3];
    if (a0 == 0 || a0 == 255) && verts.iter().all(|v| v.rgba[0] == 0 && v.rgba[1] == 0 && v.rgba[2] == 0 && v.rgba[3] == a0) {
        return 0;
    }
    if verts.iter().all(|v| v.rgba[1] == 0 && v.rgba[2] == 0 && v.rgba[3] == 255)
        && verts.iter().any(|v| v.rgba[0] < 255)
    {
        return 2;
    }
    if verts.iter().all(|v| v.rgba[0] == 0 && v.rgba[1] == 0 && v.rgba[3] == 255)
        && verts.iter().any(|v| v.rgba[2] < 255)
    {
        return 3;
    }
    1
}

/// Computes Lengyel / MikkTSpace-compatible per-vertex tangents + bitangent handedness
/// (`tan.w = +-1.0`, or `0.0` on degenerate UVs to signal D3D12 cotangent fallback).
fn compute_tangents(verts: &mut [GpuMeshVert], indices: &[u32]) {
    let vc = verts.len();
    let mut tan1 = vec![[0.0f32; 3]; vc];
    let mut tan2 = vec![[0.0f32; 3]; vc];
    for tri in indices.chunks_exact(3) {
        let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        if i0 >= vc || i1 >= vc || i2 >= vc {
            continue;
        }
        let (p0, p1, p2) = (verts[i0].pos, verts[i1].pos, verts[i2].pos);
        let (uv0, uv1, uv2) = (verts[i0].uv, verts[i1].uv, verts[i2].uv);
        let dp1 = v3_sub(p1, p0);
        let dp2 = v3_sub(p2, p0);
        let du1 = uv1[0] - uv0[0];
        let dv1 = uv1[1] - uv0[1];
        let du2 = uv2[0] - uv0[0];
        let dv2 = uv2[1] - uv0[1];
        let det = du1 * dv2 - du2 * dv1;
        if !det.is_finite() || det.abs() <= 1e-10 {
            continue;
        }
        // Area-weighted unnormalized basis (scaled by sign of det) prevents sliver triangles from dominating.
        let sgn = det.signum();
        let sdir = [
            (dv2 * dp1[0] - dv1 * dp2[0]) * sgn,
            (dv2 * dp1[1] - dv1 * dp2[1]) * sgn,
            (dv2 * dp1[2] - dv1 * dp2[2]) * sgn,
        ];
        let tdir = [
            (du1 * dp2[0] - du2 * dp1[0]) * sgn,
            (du1 * dp2[1] - du2 * dp1[1]) * sgn,
            (du1 * dp2[2] - du2 * dp1[2]) * sgn,
        ];
        if !sdir.iter().chain(tdir.iter()).all(|c| c.is_finite()) {
            continue;
        }
        for &idx in &[i0, i1, i2] {
            tan1[idx] = v3_add(tan1[idx], sdir);
            tan2[idx] = v3_add(tan2[idx], tdir);
        }
    }
    for (idx, v) in verts.iter_mut().enumerate() {
        let existing_len2 = v.tan[0] * v.tan[0] + v.tan[1] * v.tan[1] + v.tan[2] * v.tan[2];
        if existing_len2.is_finite()
            && existing_len2 > 0.25
            && v.tan[3].is_finite()
            && v.tan[3].abs() > 0.5
        {
            continue;
        }
        let n = v3_norm(v.nrm, [0.0, 0.0, 1.0]);
        let t_acc = tan1[idx];
        let b_acc = tan2[idx];
        let ndott = v3_dot(n, t_acc);
        let ortho = [t_acc[0] - n[0] * ndott, t_acc[1] - n[1] * ndott, t_acc[2] - n[2] * ndott];
        let olen = (ortho[0] * ortho[0] + ortho[1] * ortho[1] + ortho[2] * ortho[2]).sqrt();
        if olen > 1e-6 && olen.is_finite() {
            let t = [ortho[0] / olen, ortho[1] / olen, ortho[2] / olen];
            let w = if v3_dot(v3_cross(n, t), b_acc) < 0.0 { -1.0 } else { 1.0 };
            v.tan = [t[0], t[1], t[2], w];
        } else {
            v.tan = [1.0, 0.0, 0.0, 0.0];
        }
    }
}

fn stripped_mesh_stem(stem_lower: &str) -> &str {
    for prefix in ["sm_", "s_", "mi_", "m_", "sk_"] {
        if let Some(rest) = stem_lower.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    stem_lower
}

fn discover_sibling_diffuse(dir: &Path, stem_lower: &str) -> Option<PathBuf> {
    let stripped = stripped_mesh_stem(stem_lower);
    let c1 = format!("{stem_lower}_d.png");
    let p1 = dir.join(&c1);
    if p1.is_file() {
        return Some(p1);
    }
    if stripped != stem_lower {
        let p2 = dir.join(format!("{stripped}_d.png"));
        if p2.is_file() {
            return Some(p2);
        }
    }
    None
}

fn discover_sibling_red_mask(dir: &Path, stem_lower: &str) -> Option<DecodedImage> {
    let stripped = stripped_mesh_stem(stem_lower);
    let mut cands = Vec::with_capacity(4);
    cands.push(format!("{stem_lower}_m.png"));
    if stripped != stem_lower {
        cands.push(format!("{stripped}_m.png"));
    }
    cands.push(format!("{stem_lower}_e.png"));
    if stripped != stem_lower {
        cands.push(format!("{stripped}_e.png"));
    }
    for cand in cands {
        let p = dir.join(&cand);
        if p.is_file()
            && let Some(img) = decode_png(&p)
            && is_binary_red_mask(&img)
        {
            return Some(img);
        }
    }
    None
}

fn resolve_mask_override_path(mask_raw: &str, mesh_path: &Path) -> Option<PathBuf> {
    let trimmed = mask_raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    // Reject absolute, rooted, drive-relative, UNC, and parent-traversal paths from SHM.
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") || trimmed.contains(':') {
        return None;
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    if !rel.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("png")) {
        return None;
    }
    let check_under = |root: &Path| -> Option<PathBuf> {
        let canon_root = std::fs::canonicalize(root).ok()?;
        let canon_cand = std::fs::canonicalize(root.join(rel)).ok()?;
        (canon_cand.starts_with(&canon_root) && canon_cand.is_file()).then_some(canon_cand)
    };
    if let Some(dir) = mesh_path.parent() {
        if let Some(hit) = check_under(dir) {
            return Some(hit);
        }
        for anc in dir.ancestors().take(5) {
            if let Some(hit) = check_under(&anc.join("_shared_fx")) {
                return Some(hit);
            }
            if let Some(hit) = check_under(&anc.join("custom").join("_shared_fx")) {
                return Some(hit);
            }
        }
    }
    None
}

fn make_default_buffer_batched(
    device: &ID3D12Device,
    list: &HostList,
    bytes: &[u8],
    final_state: D3D12_RESOURCE_STATES,
    pending_bars: &mut Vec<D3D12_RESOURCE_BARRIER>,
) -> Option<(ID3D12Resource, ID3D12Resource)> {
    let sz = bytes.len().max(16) as u64;
    let def_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let up_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: sz,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut dst: Option<ID3D12Resource> = None;
    let mut up: Option<ID3D12Resource> = None;
    // SAFETY: committed default + upload buffer creation and initial copy.
    // The `transmute_copy` borrow lives through the caller's batched `ResourceBarrier`,
    // and both buffers are retained via `list.keep`.
    unsafe {
        device.CreateCommittedResource(&def_heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut dst).ok()?;
        device.CreateCommittedResource(&up_heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut up).ok()?;
        let (dst, up) = (dst?, up?);
        if !bytes.is_empty() {
            let mut p = std::ptr::null_mut();
            let empty_read = D3D12_RANGE { Begin: 0, End: 0 };
            up.Map(0, Some(&empty_read), Some(&mut p)).ok()?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len());
            if bytes.len() < sz as usize {
                std::ptr::write_bytes(p.cast::<u8>().add(bytes.len()), 0, sz as usize - bytes.len());
            }
            let written = D3D12_RANGE { Begin: 0, End: sz as usize };
            up.Unmap(0, Some(&written));
            list.list.CopyBufferRegion(&dst, 0, &up, 0, bytes.len() as u64);
        }
        let bar = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(&dst),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                    StateAfter: final_state,
                }),
            },
        };
        list.keep(&dst);
        list.keep(&up);
        pending_bars.push(bar);
        Some((dst, up))
    }
}

fn load_vimesh(
    device: &ID3D12Device,
    list: &HostList,
    path_str: &str,
    tex_cache: &mut HashMap<(PathBuf, u8), Option<GpuTex>>,
    spec_cache: &mut HashMap<(PathBuf, Option<PathBuf>, bool, Option<String>), (Option<GpuTex>, SpecPacking)>,
    static_srvs: &mut StaticSrvHeap,
) -> Option<GpuMesh> {
    let path = Path::new(path_str);
    if !validate_shm_asset_path(path, "vimesh") {
        return None;
    }
    let dir = path.parent()?;
    let mut file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_VIMESH_BYTES {
        return None;
    }
    let mut raw = Vec::with_capacity(meta.len().min(MAX_VIMESH_BYTES) as usize);
    (&mut file).take(MAX_VIMESH_BYTES + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > MAX_VIMESH_BYTES || raw.len() < 64 {
        return None;
    }
    let is_v2 = if raw[..8] == VIMESH_MAGIC_V2 {
        true
    } else if raw[..8] == VIMESH_MAGIC_V1 {
        false
    } else {
        return None;
    };
    let hdr_sz = if is_v2 { 80usize } else { 64usize };
    if raw.len() < hdr_sz {
        return None;
    }
    let version = rd_u32(&raw, 8);
    let expected_ver = if is_v2 { 2 } else { 1 };
    if version != expected_ver {
        return None;
    }
    let flags = rd_u32(&raw, 12);
    let vc = rd_u32(&raw, 16) as usize;
    let ic = rd_u32(&raw, 20) as usize;
    let sc = rd_u32(&raw, 24) as usize;
    let bc = rd_u32(&raw, 28) as usize;
    let af = rd_u32(&raw, 32) as usize;
    let raw_fps = rd_f32(&raw, 36);
    if vc == 0
        || ic < 3
        || ic % 3 != 0
        || sc == 0
        || sc > MAX_SUBMESHES
        || vc > 250_000
        || ic > 750_000
        || bc > MAX_BONES
        || af > MAX_ANIM_FRAMES
        || af.checked_mul(bc).is_none_or(|n| n > MAX_ANIM_KEYS)
    {
        return None;
    }
    let loop_start_frame = if is_v2 { rd_u32(&raw, 64) } else { 0 };
    let hdr_vcol_mode = if is_v2 { rd_u32(&raw, 68) } else { u32::MAX };

    let v_stride_in = if is_v2 { 68usize } else { 40usize };
    let sm_stride_in = if is_v2 { 400usize } else { 268usize };
    let b_stride_in = if is_v2 { 76usize } else { 32usize };

    let v_bytes_in = vc.checked_mul(v_stride_in)?;
    let i_bytes = ic.checked_mul(4)?;
    let sm_bytes = sc.checked_mul(sm_stride_in)?;
    let b_bytes = bc.checked_mul(b_stride_in)?;
    let a_bytes = af.checked_mul(bc)?.checked_mul(40)?;
    let need = hdr_sz
        .checked_add(v_bytes_in)?
        .checked_add(i_bytes)?
        .checked_add(sm_bytes)?
        .checked_add(b_bytes)?
        .checked_add(a_bytes)?;
    if raw.len() < need {
        return None;
    }

    let mut off = hdr_sz;
    let v_slice = &raw[off..off + v_bytes_in];
    off += v_bytes_in;
    let i_slice = &raw[off..off + i_bytes];
    off += i_bytes;
    let sm_slice = &raw[off..off + sm_bytes];
    off += sm_bytes;
    let b_slice = &raw[off..off + b_bytes];
    off += b_bytes;
    let a_slice = &raw[off..off + a_bytes];

    let mut indices = Vec::with_capacity(ic);
    for k in 0..ic {
        let ix = rd_u32(i_slice, k * 4);
        if ix as usize >= vc {
            return None;
        }
        indices.push(ix);
    }

    let max_bone = (bc.saturating_sub(1)) as u16;
    let mut gpu_verts = Vec::with_capacity(vc);
    let mut need_tangents = !is_v2;
    for k in 0..vc {
        let vo = k * v_stride_in;
        if is_v2 {
            let pos = [rd_f32(v_slice, vo), rd_f32(v_slice, vo + 4), rd_f32(v_slice, vo + 8)];
            let nrm = [rd_f32(v_slice, vo + 12), rd_f32(v_slice, vo + 16), rd_f32(v_slice, vo + 20)];
            let tan = [rd_f32(v_slice, vo + 24), rd_f32(v_slice, vo + 28), rd_f32(v_slice, vo + 32), rd_f32(v_slice, vo + 36)];
            let uv = [rd_f32(v_slice, vo + 40), rd_f32(v_slice, vo + 44)];
            let bi = [
                u16::from(v_slice[vo + 56]).min(max_bone),
                u16::from(v_slice[vo + 57]).min(max_bone),
                u16::from(v_slice[vo + 58]).min(max_bone),
                u16::from(v_slice[vo + 59]).min(max_bone),
            ];
            let mut bw = [v_slice[vo + 60], v_slice[vo + 61], v_slice[vo + 62], v_slice[vo + 63]];
            if bw == [0, 0, 0, 0] {
                bw = [255, 0, 0, 0];
            }
            let rgba = [v_slice[vo + 64], v_slice[vo + 65], v_slice[vo + 66], v_slice[vo + 67]];
            if !tan.iter().all(|c| c.is_finite())
                || tan[0] * tan[0] + tan[1] * tan[1] + tan[2] * tan[2] < 0.25
                || tan[3].abs() < 0.5
            {
                need_tangents = true;
            }
            gpu_verts.push(GpuMeshVert { pos, nrm, uv, tan, bones: bi, weights: bw, rgba });
        } else {
            let pos = [rd_f32(v_slice, vo), rd_f32(v_slice, vo + 4), rd_f32(v_slice, vo + 8)];
            let nrm = [rd_f32(v_slice, vo + 12), rd_f32(v_slice, vo + 16), rd_f32(v_slice, vo + 20)];
            let uv = [rd_f32(v_slice, vo + 24), rd_f32(v_slice, vo + 28)];
            let b0 = rd_u16(v_slice, vo + 32).min(max_bone);
            let rgba = [v_slice[vo + 36], v_slice[vo + 37], v_slice[vo + 38], v_slice[vo + 39]];
            gpu_verts.push(GpuMeshVert {
                pos,
                nrm,
                uv,
                tan: [0.0; 4],
                bones: [b0, 0, 0, 0],
                weights: [255, 0, 0, 0],
                rgba,
            });
        }
    }

    if need_tangents {
        compute_tangents(&mut gpu_verts, &indices);
    }
    let mut winding_acc = 0.0f64;
    let mut area_acc = 0.0f64;
    for tri in indices.chunks_exact(3) {
        let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        if i0 < vc && i1 < vc && i2 < vc {
            let e1 = v3_sub(gpu_verts[i1].pos, gpu_verts[i0].pos);
            let e2 = v3_sub(gpu_verts[i2].pos, gpu_verts[i0].pos);
            let gn = v3_cross(e1, e2);
            let vn = v3_add(v3_add(gpu_verts[i0].nrm, gpu_verts[i1].nrm), gpu_verts[i2].nrm);
            let d = f64::from(v3_dot(gn, vn));
            let w = f64::from(v3_dot(gn, gn).sqrt()) * f64::from(v3_dot(vn, vn).sqrt());
            if d.is_finite() && w.is_finite() {
                winding_acc += d;
                area_acc += w;
            }
        }
    }
    let winding_thresh = 1e-4 * area_acc.max(1e-12);
    let winding_sign = if winding_acc > winding_thresh {
        1.0
    } else if winding_acc < -winding_thresh {
        -1.0
    } else {
        0.0
    };
    let detected_vcol = detect_vcol_mode(&gpu_verts);
    let vcol_mode = if is_v2 && hdr_vcol_mode <= 3 && (hdr_vcol_mode != 0 || detected_vcol == 0) {
        hdr_vcol_mode
    } else {
        detected_vcol
    };

    list.note_gpu_work();
    list.flush_pending_barriers();
    let mut pending_bars: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(2 + sc * 4);

    let vb_bytes_len = gpu_verts.len() * std::mem::size_of::<GpuMeshVert>();
    // SAFETY: `GpuMeshVert` is `#[repr(C)]` plain POD floats/integers with zero padding.
    let vb_raw = unsafe { std::slice::from_raw_parts(gpu_verts.as_ptr().cast::<u8>(), vb_bytes_len) };
    let (vb, _vb_up) = make_default_buffer_batched(device, list, vb_raw, D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, &mut pending_bars)?;
    let (ib, _ib_up) = make_default_buffer_batched(device, list, i_slice, D3D12_RESOURCE_STATE_INDEX_BUFFER, &mut pending_bars)?;

    let stem_lower = path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().to_ascii_lowercase());
    let canonical_smrao = (flags & VIMESH_FLAG_CANONICAL_SMRAO) != 0;
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    let mut sibling_red_mask: Option<Option<DecodedImage>> = None;

    let mut submeshes = Vec::with_capacity(sc);
    for i in 0..sc {
        let so = i * sm_stride_in;
        let first_index = rd_u32(sm_slice, so);
        let index_count = rd_u32(sm_slice, so + 4);
        if index_count % 3 != 0 || u64::from(first_index).saturating_add(u64::from(index_count)) > ic as u64 {
            if !pending_bars.is_empty() {
                // SAFETY: all referenced resources are retained by `list.keep`.
                unsafe { list.list.ResourceBarrier(&pending_bars) };
            }
            return None;
        }
        let sm_flags = rd_u32(sm_slice, so + 8);

        let (defaults, name_d, name_n, name_e, name_s, name_m) = if is_v2 {
            let shader_style = rd_u32(sm_slice, so + 12);
            let tint = [rd_f32(sm_slice, so + 16), rd_f32(sm_slice, so + 20), rd_f32(sm_slice, so + 24), rd_f32(sm_slice, so + 28)];
            let edge_rgb = [rd_f32(sm_slice, so + 32), rd_f32(sm_slice, so + 36), rd_f32(sm_slice, so + 40), rd_f32(sm_slice, so + 44)];
            let uv_scale_pan = [rd_f32(sm_slice, so + 48), rd_f32(sm_slice, so + 52), rd_f32(sm_slice, so + 56), rd_f32(sm_slice, so + 60)];
            let mat_params = [rd_f32(sm_slice, so + 64), rd_f32(sm_slice, so + 68), rd_f32(sm_slice, so + 72), rd_f32(sm_slice, so + 76)];
            let defs = SubmeshDefaults {
                has_v2_defaults: true,
                blend_mode: (sm_flags >> 8) & 0xF,
                two_sided: (sm_flags & (1 << 12)) != 0,
                shader_style,
                tint,
                edge_rgb,
                uv_scale_pan,
                mat_params,
            };
            (
                defs,
                cstr_field(&sm_slice[so + 80..so + 144]),
                cstr_field(&sm_slice[so + 144..so + 208]),
                cstr_field(&sm_slice[so + 208..so + 272]),
                cstr_field(&sm_slice[so + 272..so + 336]),
                cstr_field(&sm_slice[so + 336..so + 400]),
            )
        } else {
            (
                SubmeshDefaults::default(),
                cstr_field(&sm_slice[so + 12..so + 76]),
                cstr_field(&sm_slice[so + 76..so + 140]),
                cstr_field(&sm_slice[so + 140..so + 204]),
                cstr_field(&sm_slice[so + 204..so + 268]),
                String::new(),
            )
        };

        let mut load_kind = |tex_path: &Path, kind: TexKind| -> Option<GpuTex> {
            let tag = match kind {
                TexKind::SrgbColor => 0u8,
                TexKind::NormalMap => 1u8,
                TexKind::LinearData => 2u8,
            };
            let key = (tex_path.to_path_buf(), tag);
            if let Some(cached) = tex_cache.get(&key) {
                return cached.clone();
            }
            let uploaded = decode_png(tex_path).and_then(|img| {
                let (mut tex, _) = upload_texture_batched(device, list, &img, kind, Some(&mut pending_bars))?;
                tex.cpu_srv = static_srvs.alloc_tex(device, &tex);
                Some(tex)
            });
            tex_cache.insert(key, uploaded.clone());
            uploaded
        };

        let tex_d = if !name_d.is_empty() {
            safe_child_filename_cached(&canon_dir, dir, &name_d).and_then(|p| load_kind(&p, TexKind::SrgbColor))
        } else if !is_v2 {
            discover_sibling_diffuse(dir, &stem_lower).and_then(|p| load_kind(&p, TexKind::SrgbColor))
        } else {
            None
        };
        let tex_n = safe_child_filename_cached(&canon_dir, dir, &name_n).and_then(|p| load_kind(&p, TexKind::NormalMap));
        let tex_e = safe_child_filename_cached(&canon_dir, dir, &name_e).and_then(|p| load_kind(&p, TexKind::SrgbColor));
        // Masks stay `SrgbColor` because Styles 1/2/3/5/8 multiply `mask_rgb` directly into linear color.
        let path_m = safe_child_filename_cached(&canon_dir, dir, &name_m);
        let mut img_m_lazy: Option<Option<DecodedImage>> = None;
        let tex_m = path_m.as_deref().and_then(|pm| {
            let key = (pm.to_path_buf(), 0u8);
            if let Some(cached) = tex_cache.get(&key) {
                return cached.clone();
            }
            let decoded = decode_png(pm);
            let uploaded = decoded.as_ref().and_then(|img| {
                let (mut tex, _) = upload_texture_batched(device, list, img, TexKind::SrgbColor, Some(&mut pending_bars))?;
                tex.cpu_srv = static_srvs.alloc_tex(device, &tex);
                Some(tex)
            });
            tex_cache.insert(key, uploaded.clone());
            img_m_lazy = Some(decoded);
            uploaded
        });

        let mut tex_s_packing = SpecPacking::Smr;
        let tex_s = safe_child_filename_cached(&canon_dir, dir, &name_s).and_then(|p| {
            let use_sibling = path_m.is_none() && name_m.is_empty() && name_e.is_empty();
            let key = (
                p.clone(),
                path_m.clone(),
                canonical_smrao,
                use_sibling.then(|| stem_lower.clone()),
            );
            if let Some((cached_tex, cached_pack)) = spec_cache.get(&key) {
                tex_s_packing = *cached_pack;
                return cached_tex.clone();
            }
            let uploaded = decode_png(&p).and_then(|mut simg| {
                if !canonical_smrao {
                    let mode = classify_spec_packing(&simg.rgba);
                    let red_mask = if mode == SpecPacking::Srao {
                        if let Some(pm) = path_m.as_deref() {
                            img_m_lazy.get_or_insert_with(|| decode_png(pm)).as_ref()
                        } else if name_m.is_empty() && name_e.is_empty() {
                            sibling_red_mask.get_or_insert_with(|| discover_sibling_red_mask(dir, &stem_lower)).as_ref()
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    tex_s_packing = canonicalize_spec_image(&mut simg, Some(mode), red_mask);
                }
                let (mut tex, _) = upload_texture_batched(device, list, &simg, TexKind::LinearData, Some(&mut pending_bars))?;
                tex.cpu_srv = static_srvs.alloc_tex(device, &tex);
                Some(tex)
            });
            spec_cache.insert(key, (uploaded.clone(), tex_s_packing));
            uploaded
        });

        submeshes.push(GpuSubmesh { first_index, index_count, defaults, tex_s_packing, tex_d, tex_n, tex_e, tex_s, tex_m });
    }
    if !pending_bars.is_empty() {
        // SAFETY: every resource referenced in `pending_bars` is live and retained by `list.keep`.
        unsafe { list.list.ResourceBarrier(&pending_bars) };
    }

    let mut bones = Vec::with_capacity(bc);
    let mut bind_w = Vec::with_capacity(bc);
    let mut inv_bind = Vec::with_capacity(bc);
    for b in 0..bc {
        let bo = b * b_stride_in;
        let parent = rd_i32(b_slice, bo);
        let pos = [rd_f32(b_slice, bo + 4), rd_f32(b_slice, bo + 8), rd_f32(b_slice, bo + 12)];
        let quat = [rd_f32(b_slice, bo + 16), rd_f32(b_slice, bo + 20), rd_f32(b_slice, bo + 24), rd_f32(b_slice, bo + 28)];
        let bind_scale = if is_v2 {
            let s = [rd_f32(b_slice, bo + 32), rd_f32(b_slice, bo + 36), rd_f32(b_slice, bo + 40)];
            if !s.iter().all(|c| c.is_finite()) || s.iter().any(|&c| c == 0.0) {
                [1.0, 1.0, 1.0]
            } else {
                s
            }
        } else {
            [1.0, 1.0, 1.0]
        };
        let loc = m4_trs(pos, quat, bind_scale);
        let w = if parent >= 0 && (parent as usize) < b {
            m4_mul(&loc, &bind_w[parent as usize])
        } else {
            if parent != -1 {
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Relaxed) {
                    tracing::warn!(parent, bone = b, "worldprops: ignoring invalid or forward-referenced bone parent (said once)");
                }
            }
            loc
        };
        inv_bind.push(m4_inv_affine(&w));
        bind_w.push(w);
        bones.push(VimeshBone { parent });
    }

    let mut anim_keys = Vec::with_capacity(af * bc);
    for k in 0..(af * bc) {
        let ko = k * 40;
        anim_keys.push(VimeshKey {
            pos: sanitize_vec3([rd_f32(a_slice, ko), rd_f32(a_slice, ko + 4), rd_f32(a_slice, ko + 8)], [0.0; 3]),
            quat: q_norm([rd_f32(a_slice, ko + 12), rd_f32(a_slice, ko + 16), rd_f32(a_slice, ko + 20), rd_f32(a_slice, ko + 24)]),
            scale: sanitize_vec3([rd_f32(a_slice, ko + 28), rd_f32(a_slice, ko + 32), rd_f32(a_slice, ko + 36)], [1.0; 3]),
        });
    }

    // SAFETY: live D3D12 buffers.
    let (vb_gpu, ib_gpu) = unsafe { (vb.GetGPUVirtualAddress(), ib.GetGPUVirtualAddress()) };
    Some(GpuMesh {
        _vb: vb,
        _ib: ib,
        vb_view: D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: vb_gpu,
            SizeInBytes: vb_bytes_len as u32,
            StrideInBytes: std::mem::size_of::<GpuMeshVert>() as u32,
        },
        ib_view: D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: ib_gpu,
            SizeInBytes: i_bytes as u32,
            Format: DXGI_FORMAT_R32_UINT,
        },
        submeshes,
        stem_lower,
        winding_sign,
        flags,
        vcol_mode,
        loop_start_frame,
        anim_fps: if raw_fps.is_finite() && (1.0..=240.0).contains(&raw_fps) { raw_fps } else { 30.0 },
        anim_frames: af as u32,
        bones,
        inv_bind,
        anim_keys,
    })
}

/// Evaluates skeletal skinning matrices for `0..m.bones.len()` directly into
/// `out_ptr` (mapped upload ring) using reusable scratch `anim_w` without
/// zeroing/copying 32 KB on the stack.
///
/// # Safety
/// `out_ptr` must be valid for writing `MAX_BONES` `M4` matrices (16 KiB).
unsafe fn eval_skin_into(
    m: &GpuMesh,
    t_s: f32,
    loop_anim: bool,
    anim_w: &mut [M4; MAX_BONES],
    out_ptr: *mut M4,
) {
    let nb = m.bones.len();
    let nf = m.anim_frames;
    if nb == 0 || nb > MAX_BONES || nf == 0 || m.anim_keys.len() < (nf as usize).saturating_mul(nb) {
        let id = m4_identity();
        for b in 0..MAX_BONES {
            // SAFETY: caller guarantees `MAX_BONES` writable slots.
            unsafe { out_ptr.add(b).write(id) };
        }
        return;
    }
    let t_safe = if t_s.is_finite() && t_s > 0.0 { f64::from(t_s) } else { 0.0 };
    let loop_start = m.loop_start_frame.min(nf.saturating_sub(1));
    let raw_f = t_safe * f64::from(m.anim_fps);
    let (f0, f1, frac) = if nf == 1 {
        (0, 0, 0.0)
    } else if loop_anim {
        if loop_start > 0 && raw_f >= f64::from(loop_start) {
            let loop_len = (nf - loop_start).max(1);
            let rel = (raw_f - f64::from(loop_start)).rem_euclid(f64::from(loop_len));
            let i0 = loop_start + (rel as u32) % loop_len;
            let i1 = if i0 + 1 < nf { i0 + 1 } else { loop_start };
            (i0, i1, ((rel - rel.floor()) as f32).clamp(0.0, 1.0))
        } else {
            let fpos = raw_f.rem_euclid(f64::from(nf));
            let i0 = (fpos as u32) % nf;
            let i1 = if i0 + 1 < nf { i0 + 1 } else { loop_start };
            (i0, i1, ((fpos - fpos.floor()) as f32).clamp(0.0, 1.0))
        }
    } else {
        let fpos = raw_f.min(f64::from(nf - 1));
        let i0 = (fpos as u32).min(nf - 1);
        let i1 = (i0 + 1).min(nf - 1);
        (i0, i1, ((fpos - fpos.floor()) as f32).clamp(0.0, 1.0))
    };

    #[inline(always)]
    fn m4_mul_affine(a: &M4, b: &M4) -> M4 {
        let mut r = [[0.0f32; 4]; 4];
        for i in 0..3 {
            r[i][0] = a[i][0] * b[0][0] + a[i][1] * b[1][0] + a[i][2] * b[2][0];
            r[i][1] = a[i][0] * b[0][1] + a[i][1] * b[1][1] + a[i][2] * b[2][1];
            r[i][2] = a[i][0] * b[0][2] + a[i][1] * b[1][2] + a[i][2] * b[2][2];
        }
        r[3][0] = a[3][0] * b[0][0] + a[3][1] * b[1][0] + a[3][2] * b[2][0] + b[3][0];
        r[3][1] = a[3][0] * b[0][1] + a[3][1] * b[1][1] + a[3][2] * b[2][1] + b[3][1];
        r[3][2] = a[3][0] * b[0][2] + a[3][1] * b[1][2] + a[3][2] * b[2][2] + b[3][2];
        r[3][3] = 1.0;
        r
    }

    #[inline(always)]
    fn q_nlerp_or_slerp_unit(a: [f32; 4], mut b: [f32; 4], t: f32) -> [f32; 4] {
        let mut d = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
        if !d.is_finite() || !t.is_finite() {
            return a;
        }
        if d < 0.0 {
            d = -d;
            b = [-b[0], -b[1], -b[2], -b[3]];
        }
        // Shortest-arc NLERP matches slerp to <0.05 deg when |dot| >= 0.9,
        // avoiding acos + 2*sin per bone.
        if d >= 0.9 {
            return q_norm([
                a[0] + (b[0] - a[0]) * t,
                a[1] + (b[1] - a[1]) * t,
                a[2] + (b[2] - a[2]) * t,
                a[3] + (b[3] - a[3]) * t,
            ]);
        }
        let th = d.clamp(-1.0, 1.0).acos();
        let s = th.sin();
        let wa = ((1.0 - t) * th).sin() / s;
        let wb = (t * th).sin() / s;
        q_norm([
            a[0] * wa + b[0] * wb,
            a[1] * wa + b[1] * wb,
            a[2] * wa + b[2] * wb,
            a[3] * wa + b[3] * wb,
        ])
    }

    let exact_frame = f0 == f1 || frac <= 1e-6;
    let base0 = (f0 as usize) * nb;
    let base1 = (f1 as usize) * nb;
    for b in 0..nb {
        let k0 = m.anim_keys[base0 + b];
        let loc = if exact_frame {
            m4_trs_unit(k0.pos, k0.quat, k0.scale)
        } else {
            let k1 = m.anim_keys[base1 + b];
            let p = [
                k0.pos[0] + (k1.pos[0] - k0.pos[0]) * frac,
                k0.pos[1] + (k1.pos[1] - k0.pos[1]) * frac,
                k0.pos[2] + (k1.pos[2] - k0.pos[2]) * frac,
            ];
            let q = q_nlerp_or_slerp_unit(k0.quat, k1.quat, frac);
            let sc = [
                k0.scale[0] + (k1.scale[0] - k0.scale[0]) * frac,
                k0.scale[1] + (k1.scale[1] - k0.scale[1]) * frac,
                k0.scale[2] + (k1.scale[2] - k0.scale[2]) * frac,
            ];
            m4_trs_unit(p, q, sc)
        };
        let par = m.bones[b].parent;
        anim_w[b] = if par >= 0 && (par as usize) < b {
            m4_mul_affine(&loc, &anim_w[par as usize])
        } else {
            loc
        };
        // SAFETY: `b < nb <= MAX_BONES` and caller guarantees `MAX_BONES` writable slots.
        unsafe { out_ptr.add(b).write(m4_mul_affine(&m.inv_bind[b], &anim_w[b])) };
    }
    if nb < MAX_BONES {
        let id = m4_identity();
        for b in nb..MAX_BONES {
            // SAFETY: `nb..MAX_BONES` are inside the caller's `MAX_BONES` writable slots;
            // keeps unused slots deterministic against out-of-range bone indices on recycled ring memory.
            unsafe { out_ptr.add(b).write(id) };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResolvedMeshBlend {
    OpaqueOrCutout,
    PremulNone,
    PremulBack,
    TwoPassShellPremul,
    Additive,
}

/// Zero-config `VIWP0003` & `VIWP0004` style promotion + PSO routing when `blend_mode == 0`.
fn resolve_style_and_blend(
    stem_lower: &str,
    raw_style: u32,
    raw_blend: u32,
    mat_flags: u32,
    opacity: f32,
    emissive_boost: f32,
) -> (u32, ResolvedMeshBlend, u32) {
    let mut style = raw_style.min(8);
    let mut flags = mat_flags;
    let opacity = if opacity.is_finite() { opacity } else { 1.0 };

    if style == 3 && stem_lower.contains("dragrace_ring") {
        style = 8;
        flags |= MAT_FLAG_EQUATORIAL_BAND_MASK;
    } else if style == 2 && stem_lower.contains("pixelsphere") {
        flags |= MAT_FLAG_USE_EROSION_DISSOLVE;
    } else if style == 4 {
        if stem_lower.contains("pearltaffy") || stem_lower.contains("glass") || stem_lower.contains("shard") {
            style = 6;
        } else if stem_lower.contains("heart") {
            style = 7;
        }
    }

    let blend = match raw_blend {
        1 | 2 => ResolvedMeshBlend::OpaqueOrCutout,
        3 => {
            if (flags & MAT_FLAG_CULL_BACK) != 0 || style == 4 {
                ResolvedMeshBlend::PremulBack
            } else {
                ResolvedMeshBlend::PremulNone
            }
        }
        4 => ResolvedMeshBlend::Additive,
        5 => ResolvedMeshBlend::TwoPassShellPremul,
        _ => match style {
            0 => {
                if opacity < 0.985 {
                    ResolvedMeshBlend::PremulNone
                } else {
                    ResolvedMeshBlend::OpaqueOrCutout
                }
            }
            1 => {
                if emissive_boost <= 0.35 {
                    ResolvedMeshBlend::Additive
                } else {
                    ResolvedMeshBlend::TwoPassShellPremul
                }
            }
            2 => {
                if stem_lower.contains("fx_sphere")
                    || stem_lower.contains("structure_surround")
                    || opacity <= 0.55
                {
                    ResolvedMeshBlend::Additive
                } else {
                    ResolvedMeshBlend::TwoPassShellPremul
                }
            }
            3 | 5 | 8 => ResolvedMeshBlend::Additive,
            4 => ResolvedMeshBlend::PremulBack,
            6 => ResolvedMeshBlend::TwoPassShellPremul,
            7 => {
                if opacity < 0.985 {
                    ResolvedMeshBlend::TwoPassShellPremul
                } else {
                    ResolvedMeshBlend::OpaqueOrCutout
                }
            }
            _ => ResolvedMeshBlend::PremulNone,
        },
    };
    (style, blend, flags)
}

/// Resolves the pixel-shader `_S` swizzle mode (`gPedContact.w`) without double-swapping
/// textures already canonicalized at load time (`canonicalize_spec_image`) or baked as
/// canonical SMRAO in `VIMESH02` (`VIMESH_FLAG_CANONICAL_SMRAO`).
fn resolve_spec_swizzle(mesh_flags: u32, mat_flags: u32, tex_s_packing: SpecPacking) -> f32 {
    if (mesh_flags & VIMESH_FLAG_CANONICAL_SMRAO) != 0 {
        0.0
    } else if (mat_flags & MAT_FLAG_FORCE_SRM) != 0 {
        if tex_s_packing == SpecPacking::Smr { 1.0 } else { 0.0 }
    } else if (mat_flags & MAT_FLAG_FORCE_SMR) != 0 {
        if tex_s_packing == SpecPacking::Srm { 1.0 } else { 0.0 }
    } else if (mat_flags & MAT_FLAG_FORCE_SRAO) != 0 {
        match tex_s_packing {
            SpecPacking::Srao => 0.0,
            SpecPacking::Srm => 3.0,
            SpecPacking::Smr => 2.0,
        }
    } else {
        0.0
    }
}

fn resolve_fresnel_pow(defaults: &SubmeshDefaults) -> f32 {
    if defaults.has_v2_defaults && defaults.edge_rgb[3].is_finite() && defaults.edge_rgb[3] > 0.1 {
        defaults.edge_rgb[3]
    } else {
        0.0
    }
}

fn resolve_emissive_boost(defaults: &SubmeshDefaults, cmd_emissive_boost: f32) -> f32 {
    if defaults.has_v2_defaults
        && (cmd_emissive_boost - 1.0).abs() < 1e-3
        && defaults.mat_params[0].is_finite()
        && defaults.mat_params[0] > 0.0
    {
        defaults.mat_params[0]
    } else {
        cmd_emissive_boost
    }
}

// ---------------------------------------------------------------------------
// Packed binary contract layout checks for `VIMESH02` and `VIPROP02`.
// ---------------------------------------------------------------------------

#[repr(C, packed)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct VimeshHeaderV2 {
    magic: [u8; 8],
    version: u32,
    flags: u32,
    vertex_count: u32,
    index_count: u32,
    submesh_count: u32,
    bone_count: u32,
    anim_frames: u32,
    anim_fps: f32,
    bmin: [f32; 3],
    bmax: [f32; 3],
    loop_start_frame: u32,
    vcol_mode: u32,
    reserved: [u32; 2],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct VimeshVertexV2 {
    pos: [f32; 3],
    nrm: [f32; 3],
    tan: [f32; 4],
    uv0: [f32; 2],
    uv1: [f32; 2],
    bone_idx: [u8; 4],
    bone_wt: [u8; 4],
    rgba: [u8; 4],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct VimeshSubmeshV2 {
    first_index: u32,
    index_count: u32,
    flags: u32,
    shader_style: u32,
    tint: [f32; 4],
    edge_rgb: [f32; 4],
    uv_scale_pan: [f32; 4],
    mat_params: [f32; 4],
    tex_d: [u8; 64],
    tex_n: [u8; 64],
    tex_e: [u8; 64],
    tex_s: [u8; 64],
    tex_m: [u8; 64],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct VimeshBoneV2 {
    parent: i32,
    pos: [f32; 3],
    quat: [f32; 4],
    bind_scale: [f32; 3],
    name: [u8; 32],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct VipropHeaderV2 {
    magic: [u8; 8],
    version: u32,
    anchor_bone_tag: u32,
    frames: u32,
    fps: f32,
    spawn_t0: f32,
    spawn_t1: f32,
    loop_start_frame: u32,
    space_flags: u32,
    reserved: [u32; 2],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct VipropKeyV2 {
    pos: [f32; 3],
    quat: [f32; 4],
    local_pos: [f32; 3],
    local_quat: [f32; 4],
    scale_xyz: [f32; 3],
    bone_weight: f32,
}

const _: () = assert!(std::mem::size_of::<VimeshHeaderV2>() == 80);
const _: () = assert!(std::mem::size_of::<VimeshVertexV2>() == 68);
const _: () = assert!(std::mem::size_of::<VimeshSubmeshV2>() == 400);
const _: () = assert!(std::mem::size_of::<VimeshBoneV2>() == 76);
const _: () = assert!(std::mem::size_of::<VipropHeaderV2>() == 48);
const _: () = assert!(std::mem::size_of::<VipropKeyV2>() == 72);

// ---------------------------------------------------------------------------
// HLSL Shaders: Sky-Proof Lower-Center Trimmed Exposure CS, Cook-Torrance
// Smith-GGX + Split-Sum Analytic IBL + Styles 0..8 Mesh VS/PS, SubImageBlend
// Particle VS/PS, 4-Mip Jimenez Bloom Pyramid CS, and HDR/ACES Composite CS.
// ---------------------------------------------------------------------------

const EXPOSURE_HLSL: &str = r#"
cbuffer ExpCB : register(b0) {
    uint  gWidth;
    uint  gHeight;
    uint  gHdr;
    uint  gHasPrev;
    float gPreExposure;
    float gExposureBias;
    float gPad0;
    float gPad1;
};
Texture2D<float4>   gSceneColor  : register(t0);
Texture2D<float4>   gPrevExp     : register(t1);
RWTexture2D<float4> gExposureOut : register(u0);

groupshared float  sLog[32];
groupshared float3 sTint[32];
groupshared float  sTrimLog[32];

// 32-lane parallel exposure reduction: eliminates serialized 32-tap loads and
// dynamic `float logs[32]` scratch-memory spilling while producing the exact
// trimmed log-luminance mean (trim 4 darkest + 6 brightest).
[numthreads(32, 1, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint lane = tid.x;
    float exp_bias = (gExposureBias > 1e-3) ? gExposureBias : 1.0;
    if (gHdr == 0) {
        if (lane == 0u) {
            gExposureOut[int2(0, 0)] = float4(exp_bias, 1.0, 1.0, 1.0);
        }
        return;
    }
    int w = max((int)gWidth, 1);
    int h = max((int)gHeight, 1);
    float pre_exp = max(gPreExposure, 1e-4);

    // Sample an 8x4 grid restricted to x in [0.12..0.88], y in [0.34..0.88]
    // (character & street zone, excluding the top 34% daytime sky dome).
    uint gx = lane & 7u;
    uint gy = lane >> 3u;
    float fx = lerp(0.12, 0.88, ((float)gx + 0.5) / 8.0);
    float fy = lerp(0.34, 0.88, ((float)gy + 0.5) / 4.0);
    int px = clamp((int)(fx * (float)w), 0, w - 1);
    int py = clamp((int)(fy * (float)h), 0, h - 1);

    float3 raw = gSceneColor.Load(int3(px, py, 0)).rgb;
    float3 scaled = raw / pre_exp;
    float3 c = (all(isfinite(raw)) && all(isfinite(scaled))) ? clamp(scaled, 0.0, 400.0) : float3(0.0, 0.0, 0.0);
    float l = max(dot(c, float3(0.2126, 0.7152, 0.0722)), 1e-4);
    float my_log = log(l);

    sLog[lane] = my_log;
    sTint[lane] = min(c / max(l, 1e-3), 3.0);
    GroupMemoryBarrierWithGroupSync();

    // Parallel rank-count sort with deterministic tie-breaking: zero swaps,
    // zero dynamic local array indexing.
    uint rank = 0u;
    [unroll]
    for (uint k = 0u; k < 32u; ++k) {
        float other = sLog[k];
        rank += (other < my_log || (other == my_log && k < lane)) ? 1u : 0u;
    }
    sTrimLog[lane] = (rank >= 4u && rank < 26u) ? my_log : 0.0;
    GroupMemoryBarrierWithGroupSync();

    if (lane < 16u) { sTrimLog[lane] += sTrimLog[lane + 16u]; sTint[lane] += sTint[lane + 16u]; }
    GroupMemoryBarrierWithGroupSync();
    if (lane < 8u)  { sTrimLog[lane] += sTrimLog[lane + 8u];  sTint[lane] += sTint[lane + 8u];  }
    GroupMemoryBarrierWithGroupSync();
    if (lane < 4u)  { sTrimLog[lane] += sTrimLog[lane + 4u];  sTint[lane] += sTint[lane + 4u];  }
    GroupMemoryBarrierWithGroupSync();
    if (lane < 2u)  { sTrimLog[lane] += sTrimLog[lane + 2u];  sTint[lane] += sTint[lane + 2u];  }
    GroupMemoryBarrierWithGroupSync();

    if (lane == 0u) {
        float mid_l = exp((sTrimLog[0] + sTrimLog[1]) / 22.0);
        float unexposed_scale = clamp(lerp(1.0, mid_l / 0.18, 0.72), 0.08, 32.0) * exp_bias;
        float hdr_scale = unexposed_scale * pre_exp;
        float3 raw_tint = normalize((sTint[0] + sTint[1]) / 32.0 + float3(0.45, 0.45, 0.45)) * 1.73205;
        float3 env_tint = lerp(float3(1.0, 1.0, 1.0), raw_tint, 0.28);
        float4 cur = float4(hdr_scale, env_tint.r, env_tint.g, env_tint.b);
        if (gHasPrev != 0) {
            float4 prev = gPrevExp.Load(int3(0, 0, 0));
            float max_exp = max(500.0, 64.0 * pre_exp * exp_bias);
            if (all(isfinite(prev)) && prev.x > 0.005 && prev.x < max_exp) {
                float sm_l = exp(lerp(log(prev.x), log(cur.x), 0.18));
                float3 sm_t = lerp(prev.yzw, cur.yzw, 0.18);
                cur = float4(sm_l, sm_t);
            }
        }
        gExposureOut[int2(0, 0)] = cur;
    }
}
"#;

const MESH_HLSL: &str = r#"
cbuffer MeshCB : register(b0) {
    row_major float4x4 gWorld;
    row_major float4x4 gVP;
    float4 gCamPosOpacity;  // xyz=cam_pos, w=opacity
    float4 gSunDirSpec;     // xyz=sun_dir, w=winding_sign (+1=CCW front, -1=CW front, 0=Ng auto)
    float4 gSunRgbEmissive; // xyz=sun_rgb, w=emissive_boost
    float4 gAmbRgbSkin;     // xyz=amb_rgb, w=use_skin
    float4 gTexFlags;       // x=hasD, y=hasE, z=hasS, w=depth_inverted
    float4 gTintGlow;       // rgb=tint (unclamped HDR), w=untex_glow / UV wipe progress
    float4 gEdgeStyle;      // rgb=edge_rgb (unclamped HDR), w=shader_style (0..8)
    float4 gDepthExposure;  // x=width, y=height, z=time_s, w=hasN
    float4 gSceneParams;    // x=ground_z, y=hdr_flag, z=bloom_boost, w=vcol_mode (0..3)
    float4 gDepthPlanes;    // x=proj_a, y=proj_b, z=soft_depth_m, w=alpha_clip
    float4 gUvScalePan;     // xy=uv_scale, zw=uv_pan_per_s
    float4 gPbrExtra;       // x=rough_mul, y=metal_override, z=uv_rot_turns, w=fresnel_pow
    uint4  gMatFlags;       // x=material_flags, y=has_mask, z=mask_has_alpha, w=out_mode (1=opaque,2=cutout,3=premul,4=add)
    float4 gPedContact;     // xyz=ped_ground_pos, w=s_swizzle_mode (0=SMR, 1=SRM, 2=SRAO, 3=SRAO_SWAPPED)
};
cbuffer BoneCB : register(b1) {
    row_major float4x4 gBones[256];
};
Texture2D<float4> gTexD        : register(t0);
Texture2D<float4> gTexE        : register(t1);
Texture2D<float4> gTexS        : register(t2);
Texture2D<float4> gSceneDepth  : register(t3);
Texture2D<float4> gTexN        : register(t4);
Texture2D<float4> gExposureTex : register(t5);
Texture2D<float4> gTexMask     : register(t6);
SamplerState      gSampAniso   : register(s0);
SamplerState      gSampClamp   : register(s1);

struct VSIn {
    float3 pos     : POSITION;
    float3 nrm     : NORMAL;
    float2 uv      : TEXCOORD0;
    float4 tan     : TANGENT;
    uint4  bones   : BLENDINDICES0;
    float4 weights : BLENDWEIGHT0;
    float4 col     : COLOR0;
};
struct VSOut {
    float4 pos  : SV_POSITION;
    float3 wpos : TEXCOORD0;
    float3 wnrm : TEXCOORD1;
    float2 uv   : TEXCOORD2;
    float4 wtan : TEXCOORD3;
    float4 col  : COLOR0;
};

float3 safe_norm(float3 v, float3 fb) {
    float l2 = dot(v, v);
    return (isfinite(l2) && l2 > 1e-10) ? (v * rsqrt(l2)) : fb;
}

VSOut vs_main(VSIn i) {
    row_major float4x4 M = gWorld;
    if (gAmbRgbSkin.w > 0.5) {
        float wsum = dot(i.weights, float4(1.0, 1.0, 1.0, 1.0));
        if (wsum > 1e-5) {
            float4 w = i.weights / wsum;
            uint4 bi = min(i.bones, uint4(255u, 255u, 255u, 255u));
            row_major float4x4 skin = w.x * gBones[bi.x];
            if (w.y > 0.0) skin += w.y * gBones[bi.y];
            if (w.z > 0.0) skin += w.z * gBones[bi.z];
            if (w.w > 0.0) skin += w.w * gBones[bi.w];
            M = mul(skin, gWorld);
        }
    }
    float4 wp = mul(float4(i.pos, 1.0), M);
    // Inverse-transpose normal transform via cofactor * det_sign handles non-uniform
    // scale AND negative mirrored scale (det < 0).
    float3 r0 = M[0].xyz, r1 = M[1].xyz, r2 = M[2].xyz;
    float3 c0 = cross(r1, r2), c1 = cross(r2, r0), c2 = cross(r0, r1);
    float det_sign = (dot(r0, c0) < 0.0) ? -1.0 : 1.0;
    float3 wn = safe_norm((i.nrm.x * c0 + i.nrm.y * c1 + i.nrm.z * c2) * det_sign, float3(0.0, 0.0, 1.0));
    float3 wt = safe_norm(mul(i.tan.xyz, (float3x3)M), float3(1.0, 0.0, 0.0));
    VSOut o;
    o.pos = mul(wp, gVP);
    o.wpos = wp.xyz;
    o.wnrm = wn;
    o.uv = i.uv;
    o.wtan = float4(wt, i.tan.w * det_sign);
    o.col = i.col;
    return o;
}

float linearize_depth(float d) {
    float denom = (gTexFlags.w > 0.5)
        ? max(d + gDepthPlanes.x, 1e-6)
        : max(-(d + gDepthPlanes.x), 1e-6);
    return abs(gDepthPlanes.y) / denom;
}

float3 srgb_to_lin3(float3 c) {
    return pow(max(c, 0.0), 2.2);
}

float3 tint_to_lin(float3 c) {
    float m = max(max(c.r, c.g), c.b);
    return (m > 1.001) ? max(c, 0.0) : pow(max(c, 0.0), 2.2);
}

float3 hsv_rainbow(float t) {
    float3 k = frac(float3(t, t - 0.3333, t - 0.6667));
    return saturate(abs(k * 6.0 - 3.0) - 1.0);
}

float hash31(float3 p) {
    float3 p3 = frac(p * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float noise3(float3 x) {
    float3 i = floor(x);
    float3 f = frac(x);
    float3 u = f * f * (3.0 - 2.0 * f);
    float n000 = hash31(i + float3(0, 0, 0));
    float n100 = hash31(i + float3(1, 0, 0));
    float n010 = hash31(i + float3(0, 1, 0));
    float n110 = hash31(i + float3(1, 1, 0));
    float n001 = hash31(i + float3(0, 0, 1));
    float n101 = hash31(i + float3(1, 0, 1));
    float n011 = hash31(i + float3(0, 1, 1));
    float n111 = hash31(i + float3(1, 1, 1));
    return lerp(
        lerp(lerp(n000, n100, u.x), lerp(n010, n110, u.x), u.y),
        lerp(lerp(n001, n101, u.x), lerp(n011, n111, u.x), u.y),
        u.z
    );
}

float fbm3(float3 p) {
    float v = 0.500 * noise3(p);
    v += 0.325 * noise3(p * 2.03 + float3(17.1, 31.7, 11.3));
    v += 0.175 * noise3(p * 4.07 + float3(43.2, 13.9, 27.5));
    return v;
}

float D_GGX(float NdotH, float alpha) {
    float a2 = alpha * alpha;
    float d = (NdotH * a2 - NdotH) * NdotH + 1.0;
    return a2 / (3.14159265 * d * d + 1e-7);
}

float V_SmithGGXCorrelated(float NdotV, float NdotL, float alpha) {
    float a2 = alpha * alpha;
    float gv = NdotL * sqrt(NdotV * (NdotV - NdotV * a2) + a2);
    float gl = NdotV * sqrt(NdotL * (NdotL - NdotL * a2) + a2);
    return 0.5 / max(gv + gl, 1e-5);
}

float3 F_Schlick(float VdotH, float3 F0) {
    float f = pow(saturate(1.0 - VdotH), 5.0);
    return F0 + (1.0 - F0) * f;
}

float2 EnvBRDFApprox(float rough, float NdotV) {
    float4 c0 = float4(-1.0, -0.0275, -0.572, 0.022);
    float4 c1 = float4(1.0, 0.0425, 1.04, -0.04);
    float4 r = rough * c0 + c1;
    float a004 = min(r.x * r.x, exp2(-9.28 * NdotV)) * r.x + r.y;
    return float2(-1.04, 1.04) * a004 + r.zw;
}

float computeSpecularAO(float NdotV, float ao, float rough) {
    return saturate(pow(max(NdotV + ao, 1e-4), exp2(-16.0 * rough - 1.0)) - 1.0 + ao);
}

float3 env_sky(float3 dir, float rough, float3 tinted_amb, float3 sun_rgb, float3 L) {
    float3 zenith = tinted_amb * 1.45;
    float3 horizon = lerp(tinted_amb, sun_rgb, 0.24) * 1.15;
    float3 ground = tinted_amb * 0.36;
    float band = lerp(0.18, 0.75, rough);
    float up_w = smoothstep(0.0, band, dir.z);
    float dn_w = smoothstep(0.0, band, -dir.z);
    float3 sky = lerp(horizon, zenith, up_w);
    sky = lerp(sky, ground, dn_w);
    float sun_lobe = exp2((-8.0 / (rough * rough + 0.03)) * (1.0 - saturate(dot(dir, L)))) * (1.0 - rough * 0.72);
    return sky + sun_rgb * sun_lobe;
}

float3 sky_irradiance(float3 N, float3 tinted_amb, float3 sun_rgb) {
    float hemi = saturate(N.z * 0.5 + 0.5);
    float3 horizon = lerp(tinted_amb, sun_rgb, 0.14);
    return lerp(tinted_amb * 0.42, lerp(horizon, tinted_amb * 1.38, hemi), hemi);
}

float sample_effect_mask(float2 uv, out float3 mask_rgb) {
    mask_rgb = float3(1.0, 1.0, 1.0);
    bool from_luma = (gMatFlags.x & 256u) != 0u;
    if (gMatFlags.y != 0u) {
        float4 mt = gTexMask.Sample(gSampAniso, uv);
        mask_rgb = mt.rgb;
        float lum = pow(max(max(dot(mt.rgb, float3(0.2126, 0.7152, 0.0722)), mt.r), 0.0), 0.454545);
        return (from_luma || gMatFlags.z == 0u) ? lum : mt.a;
    }
    if (gTexFlags.x > 0.5) {
        float4 dt = gTexD.Sample(gSampAniso, uv);
        mask_rgb = dt.rgb;
        float lum = pow(max(max(dot(dt.rgb, float3(0.2126, 0.7152, 0.0722)), dt.r), 0.0), 0.454545);
        return (from_luma || dt.a > 0.995) ? lum : dt.a;
    }
    return 1.0;
}

float4 pack_mesh_out(float3 hdr_col, float a) {
    float3 c = clamp(hdr_col, 0.0, 65000.0);
    if (gMatFlags.w == 4u) {
        // Pure additive light: alpha = 0.0 so it NEVER darkens background scene color!
        return float4(c * a, 0.0);
    }
    if (gMatFlags.w == 1u || gMatFlags.w == 2u) {
        return float4(c, 1.0);
    }
    return float4(c * a, a);
}

float4 ps_main(VSOut i, bool isFront : SV_IsFrontFace) : SV_TARGET {
    int2 px = clamp(int2(i.pos.xy), int2(0, 0), int2((int)gDepthExposure.x - 1, (int)gDepthExposure.y - 1));
    float title_d = gSceneDepth.Load(int3(px, 0)).x;
    float z_scene = linearize_depth(title_d);
    float z_part  = linearize_depth(i.pos.z);
    float dz = z_scene - z_part;
    float lin_eps = max(0.0025, z_scene * 6e-4);
    if (dz < -lin_eps) discard;
    float soft_depth = (gDepthPlanes.z > 1e-4) ? smoothstep(0.0, gDepthPlanes.z, max(dz, 0.0)) : 1.0;

    float4 exp_v = gExposureTex.Load(int3(0, 0, 0));
    float hdr_scale = max(exp_v.x, 0.04);
    float3 env_tint = exp_v.yzw;

    float t_s = gDepthExposure.z;
    float2 uv = i.uv;
    if (abs(gPbrExtra.z) > 1e-5) {
        float ang = gPbrExtra.z * 6.283185307;
        float sa = sin(ang), ca = cos(ang);
        float2 centered = uv - 0.5;
        uv = float2(centered.x * ca - centered.y * sa, centered.x * sa + centered.y * ca) + 0.5;
    }
    uv = uv * gUvScalePan.xy + gUvScalePan.zw * t_s;

    int vcol_mode = (int)round(gSceneParams.w);
    float3 vcol_rgb = float3(1.0, 1.0, 1.0);
    float  vcol_a = 1.0;
    float  r_mask = 1.0;
    if (vcol_mode == 1) {
        vcol_rgb = srgb_to_lin3(i.col.rgb);
        vcol_a = i.col.a;
        r_mask = max(max(i.col.r, i.col.g), i.col.b);
    } else if (vcol_mode == 2) {
        r_mask = i.col.r;
    } else if (vcol_mode == 3) {
        r_mask = i.col.b;
    }

    // Winding-invariant front-face normal orientation (handles CCW, legacy CW, and negative mirror).
    // `gSunDirSpec.w` is a cbuffer uniform, so evaluating fine quad derivatives
    // only inside the auto-winding branch avoids quad shuffles on known windings.
    float3 N = safe_norm(i.wnrm, float3(0.0, 0.0, 1.0));
    float face_flip;
    if (gSunDirSpec.w > 0.5) {
        face_flip = (!isFront) ? 1.0 : -1.0;
    } else if (gSunDirSpec.w < -0.5) {
        face_flip = isFront ? 1.0 : -1.0;
    } else {
        float3 Ng = cross(ddy_fine(i.wpos), ddx_fine(i.wpos));
        face_flip = (dot(N, Ng) < 0.0) ? -1.0 : 1.0;
    }
    N *= face_flip;

    int style = (int)round(gEdgeStyle.w);
    // Hoist Style 0 diffuse alpha-cutout discard before gTexN fetch + TBN math.
    float4 alb = float4(0.85, 0.85, 0.88, 1.0);
    float out_alpha = vcol_a;
    if (style == 0) {
        if (gTexFlags.x > 0.5) {
            alb = gTexD.Sample(gSampAniso, uv);
            out_alpha = alb.a * vcol_a;
        }
        if (out_alpha < gDepthPlanes.w) discard;
    }

    float toksvig_len = 1.0;
    if (gDepthExposure.w > 0.5) {
        float4 tapN = gTexN.Sample(gSampAniso, uv);
        toksvig_len = clamp(tapN.a, 0.05, 1.0);
        float2 nxy = tapN.xy * 2.0 - 1.0;
        if ((gMatFlags.x & 8u) != 0u) {
            nxy.y = -nxy.y;
        }
        float3 mapN = float3(nxy, sqrt(saturate(1.0 - dot(nxy, nxy))));
        float3 T, B;
        if (abs(i.wtan.w) > 0.5) {
            float3 ortho_ref = (abs(N.z) < 0.9) ? float3(0.0, 0.0, 1.0) : float3(1.0, 0.0, 0.0);
            T = safe_norm(i.wtan.xyz - N * dot(N, i.wtan.xyz), safe_norm(cross(N, ortho_ref), float3(1.0, 0.0, 0.0)));
            B = cross(N, T) * (i.wtan.w * face_flip);
        } else {
            float3 dp1 = ddx_fine(i.wpos), dp2 = ddy_fine(i.wpos);
            float2 duv1 = ddx_fine(uv),    duv2 = ddy_fine(uv);
            float3 k2 = cross(N, dp2),     k1 = cross(dp1, N);
            T = k2 * duv1.x + k1 * duv2.x;
            B = k2 * duv1.y + k1 * duv2.y;
            float invm = rsqrt(max(dot(T, T), dot(B, B)) + 1e-10);
            T *= invm;
            B *= invm;
        }
        N = safe_norm(mapN.x * T + mapN.y * B + mapN.z * N, N);
    }

    float3 V = safe_norm(gCamPosOpacity.xyz - i.wpos, N);
    float3 L = safe_norm(gSunDirSpec.xyz, float3(0.35, -0.45, 0.82));
    float ndv = saturate(dot(N, V));
    float bloom_boost = max(gSceneParams.z, 0.1);

    // Style 1: Basic translucent ethereal shell
    if (style == 1) {
        float fres_pow = (gPbrExtra.w > 0.1) ? max(gPbrExtra.w, 2.8) : 3.5;
        float fres = pow(1.0 - ndv, fres_pow);
        float c1 = fbm3(float3(uv * 5.5 + float2(0.14, -0.22) * t_s, t_s * 0.45));
        float c2 = fbm3(float3(uv * 11.0 - float2(0.19, 0.16) * t_s, t_s * 0.75 + 7.3));
        float caustic = saturate(c1 * 0.65 + c2 * 0.55);
        float3 m_rgb;
        float tex_m = sample_effect_mask(uv, m_rgb);
        bool hdr_pair = (max(max(gTintGlow.r, gTintGlow.g), gTintGlow.b) > 1.001)
                     || (max(max(gEdgeStyle.r, gEdgeStyle.g), gEdgeStyle.b) > 1.001);
        float3 core_lin = (hdr_pair ? max(gTintGlow.rgb, 0.0) : srgb_to_lin3(gTintGlow.rgb)) * vcol_rgb;
        float3 edge_lin = (hdr_pair ? max(gEdgeStyle.rgb, 0.0) : srgb_to_lin3(gEdgeStyle.rgb)) * vcol_rgb;
        float3 col = lerp(core_lin * (0.68 + 0.42 * caustic) * m_rgb, edge_lin * 0.75, saturate(fres * 0.82 + caustic * 0.08));
        float3 H = safe_norm(L + V, N);
        float spec = D_GGX(saturate(dot(N, H)), 0.08) * V_SmithGGXCorrelated(max(ndv, 0.04), max(saturate(dot(N, L)), 0.04), 0.08) * saturate(dot(N, L)) * 0.45;
        float emis_mul = max(gSunRgbEmissive.w, 0.35);
        float3 hdr_col = (col * (0.78 + 0.40 * gTintGlow.w) * emis_mul + gSunRgbEmissive.rgb * spec) * hdr_scale * bloom_boost;
        float a = saturate(gCamPosOpacity.w * (0.28 + 0.58 * fres) * tex_m * vcol_a * soft_depth);
        if (a < 0.006) discard;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 2: Hologram / glowing sphere (fwidth-AA scanlines + optional erosion)
    if (style == 2) {
        float fres_pow = (gPbrExtra.w > 0.1) ? gPbrExtra.w : 2.2;
        float fres = pow(1.0 - ndv, fres_pow);
        float phase = i.wpos.z * 200.0 - t_s * 4.0;
        float fw = fwidth(i.wpos.z * 200.0);
        float scan_amp = exp(-0.35 * fw * fw);
        float scan = lerp(0.84, 0.56 + 0.44 * smoothstep(-0.2, 0.7, sin(phase)), scan_amp);
        float stroke_fw = fwidth(i.wpos.z * 28.0);
        float stroke_amp = exp(-0.25 * stroke_fw * stroke_fw);
        float stroke = pow(saturate(0.5 + 0.5 * sin(i.wpos.z * 28.0 - t_s * 7.0)), 6.0) * stroke_amp;
        float3 m_rgb;
        float tex_m = sample_effect_mask(uv, m_rgb);
        float erode_edge = 0.0;
        if ((gMatFlags.x & 512u) != 0u) {
            float n_erode = fbm3(i.wpos * 4.2 + float3(0.0, 0.0, -t_s * 0.9)) * 0.65 + tex_m * 0.35;
            float thresh = lerp(0.18, 0.78, 1.0 - saturate(gCamPosOpacity.w));
            if (n_erode < thresh) discard;
            erode_edge = 1.0 - smoothstep(thresh, thresh + 0.12, n_erode);
        }
        float flicker = 0.94 + 0.06 * sin(t_s * 17.0) * cos(t_s * 7.1);
        float3 base_c = tint_to_lin(gTintGlow.rgb) * vcol_rgb * m_rgb;
        float3 stroke_c = tint_to_lin(gEdgeStyle.rgb) * vcol_rgb;
        float3 col = (base_c * scan + stroke_c * (fres * 0.85 + stroke * 0.45 + erode_edge * 1.4)) * flicker;
        float emis_mul = max(gSunRgbEmissive.w, 0.65);
        float3 hdr_col = col * (0.72 + 0.42 * gTintGlow.w) * emis_mul * r_mask * hdr_scale * bloom_boost;
        float shell_a = (vcol_mode == 1) ? lerp(0.55, 0.96, fres) : (0.10 + 0.84 * fres);
        float a = saturate(gCamPosOpacity.w * shell_a * tex_m * vcol_a * soft_depth);
        if (a < 0.006) discard;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 3: Energy / Shockwave Ring (zero alpha floor, cutout + additive)
    if (style == 3) {
        float prog = saturate(gTintGlow.w);
        float u_coord = frac(uv.x);
        float v_coord = frac(uv.y);
        bool has_bound_tex = (gMatFlags.y != 0u) || (gTexFlags.x > 0.5);
        float3 m_rgb = float3(1.0, 1.0, 1.0);
        float tex_mask = has_bound_tex ? sample_effect_mask(uv, m_rgb) : 1.0;

        float v_profile = has_bound_tex
            ? tex_mask
            : (smoothstep(0.0, 0.16, v_coord) * (1.0 - smoothstep(0.84, 1.0, v_coord)));
        float sweep = 1.0;
        if (prog > 0.001) {
            float h_lo = prog * 1.35 - 0.14;
            float h_hi = prog * 1.35 + 0.08;
            float t_lo = (prog - 0.58) * 1.85 - 0.14;
            float t_hi = (prog - 0.58) * 1.85 + 0.12;
            float head = 1.0 - smoothstep(h_lo, h_hi, u_coord);
            float tail = smoothstep(t_lo, t_hi, u_coord);
            sweep = saturate(head * tail);
        }

        float3 base_col;
        bool is_rainbow = (max(max(gEdgeStyle.r, gEdgeStyle.g), gEdgeStyle.b) < 0.02)
            && (gTintGlow.r > 0.95 && gTintGlow.g > 0.95 && gTintGlow.b > 0.95);
        if (is_rainbow) {
            float3 rb = lerp(hsv_rainbow(saturate(v_coord * 0.84)), float3(1.0, 1.0, 1.0), 0.16);
            float shimmer = 0.86 + 0.18 * sin(u_coord * 16.0 - t_s * 7.5);
            base_col = srgb_to_lin3(rb) * shimmer * vcol_rgb;
        } else {
            float wave = 0.5 + 0.5 * fbm3(float3(u_coord * 6.0 - t_s * 1.6, v_coord * 4.0, t_s * 0.5));
            float fres = pow(1.0 - ndv, 1.5);
            float3 c0 = tint_to_lin(gTintGlow.rgb);
            float3 c1 = tint_to_lin(gEdgeStyle.rgb);
            base_col = lerp(c0, c1, saturate(wave * 0.52 + fres * 0.42)) * vcol_rgb * m_rgb;
        }

        float mask = saturate(v_profile * sweep * r_mask * vcol_a);
        if (gMatFlags.w == 2u) {
            if (mask < gDepthPlanes.w) discard;
            float3 hdr_cut = base_col * max(gSunRgbEmissive.w, 0.5) * hdr_scale * bloom_boost;
            return float4(clamp(hdr_cut, 0.0, 65000.0), 1.0);
        }
        float a = saturate(gCamPosOpacity.w * mask * soft_depth);
        if (a < 0.006) discard;
        // White-hot core shift along brightest center filament
        float core = pow(saturate(v_profile * r_mask), 3.0) * 0.35;
        float3 hdr_col = lerp(base_col, max(max(base_col.r, base_col.g), base_col.b).xxx * 1.25, core)
                       * max(gSunRgbEmissive.w, 0.5) * hdr_scale * bloom_boost;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 4: Comic Cel Smoke (3D FBM silhouette erosion + 0.32m soft depth)
    if (style == 4) {
        float n_cloud = fbm3(i.wpos * 4.8 + float3(0.15, -0.12, -0.55) * t_s);
        float sil = ndv + (n_cloud - 0.48) * 0.58;
        float cut = lerp(0.55, 0.14, saturate(gCamPosOpacity.w));
        if (sil < cut) discard;
        float contour = smoothstep(cut, cut + 0.16, sil);

        float ndl = saturate(dot(N, L) * 0.5 + 0.5);
        float cel = smoothstep(0.32, 0.52, ndl + (n_cloud - 0.5) * 0.18);
        float3 c_fill = tint_to_lin(gTintGlow.rgb) * vcol_rgb * lerp(0.76, 1.04, cel);
        float3 c_ink  = tint_to_lin(gEdgeStyle.rgb) * vcol_rgb;
        float ink_rim = 1.0 - smoothstep(cut, cut + 0.13, sil);
        float3 col = lerp(c_fill, c_ink, saturate(ink_rim * 0.88));
        float3 hdr_col = col * max(gSunRgbEmissive.w * 0.72, 0.68) * hdr_scale;
        float a = saturate(gCamPosOpacity.w * contour * soft_depth * vcol_a);
        if (a < 0.006) discard;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 5: Mesh Flame / Spotlight Cone (Pure Additive, exact 0 at ndv==0)
    if (style == 5) {
        float edge_fade = pow(ndv, 1.85);
        float v_fade = smoothstep(0.0, 0.10, saturate(i.uv.y)) * (1.0 - smoothstep(0.04, 1.0, saturate(i.uv.y)));
        // `shape_mod` and `tex_m` are <= 1.0, so discard early before sampling
        // the effect mask and evaluating two 3-octave 3D FBM noises.
        float base_mask = edge_fade * v_fade * soft_depth * r_mask * vcol_a;
        if (gCamPosOpacity.w * base_mask < 0.004) discard;
        float3 m_rgb = float3(1.0, 1.0, 1.0);
        bool has_bound_tex = (gMatFlags.y != 0u) || (gTexFlags.x > 0.5);
        float tex_m = has_bound_tex ? sample_effect_mask(uv, m_rgb) : 1.0;

        float turb1 = fbm3(float3(uv.x * 5.0, uv.y * 3.5 - t_s * 2.4, t_s * 0.8));
        float turb2 = fbm3(float3(uv.x * 10.5 + 3.1, uv.y * 7.0 - t_s * 3.9, t_s * 1.3));
        float flame_n = saturate(turb1 * 0.65 + turb2 * 0.45);
        // Smooth volumetric spotlight cones have cooler hues or softer turbulence; fiery meshes get rich FBM tongues
        float is_fire = saturate((gTintGlow.r - gTintGlow.b) * 1.4);
        float shape_mod = lerp(0.84 + 0.16 * turb1, smoothstep(0.18, 0.82, flame_n + (1.0 - saturate(i.uv.y)) * 0.32), is_fire);

        float mask = base_mask * shape_mod * tex_m;
        float a = saturate(gCamPosOpacity.w * mask);
        if (a < 0.004) discard;
        float3 c_core = tint_to_lin(gTintGlow.rgb) * vcol_rgb * m_rgb;
        float3 c_edge = tint_to_lin(gEdgeStyle.rgb) * vcol_rgb;
        float grad = saturate(flame_n * 0.52 + (1.0 - saturate(i.uv.y)) * 0.58);
        float3 col = lerp(c_edge, c_core, grad);
        float3 hdr_col = col * max(gSunRgbEmissive.w, 0.5) * 1.25 * hdr_scale * bloom_boost;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 6: Refractive-Look Glass Shard (TwoPassShellPremul, mirror GGX + sky IBL + chromatic rim)
    if (style == 6) {
        float rough = 0.04;
        float NdotV = max(ndv, 1e-3);
        float NdotL = saturate(dot(N, L));
        float3 H = safe_norm(L + V, N);
        float NdotH = saturate(dot(N, H));
        float VdotH = saturate(dot(V, H));
        float3 F0 = float3(0.06, 0.065, 0.07);
        float3 F = F_Schlick(VdotH, F0);
        float3 sun_spec = D_GGX(NdotH, rough * rough) * V_SmithGGXCorrelated(NdotV, max(NdotL, 1e-3), rough * rough)
                        * F * (NdotL * gSunRgbEmissive.rgb * 3.14159265);
        float3 R = reflect(-V, N);
        float2 fab = EnvBRDFApprox(rough, NdotV);
        float3 sky_refl = (F0 * fab.x + fab.y) * env_sky(R, rough, gAmbRgbSkin.rgb * env_tint, gSunRgbEmissive.rgb, L);
        float fres = pow(1.0 - ndv, 4.0);
        float3 disp = float3(pow(1.0 - ndv, 3.4), fres, pow(1.0 - ndv, 4.7));
        float3 tint_l = tint_to_lin(gTintGlow.rgb) * vcol_rgb;
        float3 edge_l = tint_to_lin(gEdgeStyle.rgb) * vcol_rgb;
        float a = saturate(gCamPosOpacity.w * (0.18 + 0.76 * fres) * soft_depth * vcol_a);
        if (a < 0.005) discard;
        // Divide specular by `a` before premultiply so bright mirror glints stay full intensity on transparent interior!
        float3 body = lerp(tint_l * 0.35, edge_l * disp, saturate(fres * 1.25));
        float3 hdr_col = (body * max(gSunRgbEmissive.w * 0.75, 0.65) + (sun_spec + sky_refl * 1.35) / max(a, 0.12)) * hdr_scale * bloom_boost;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 7: M_ParticleMesh_Heart Glossy Clearcoat Heart (subsurface ruby wrap + vcol Red inner glow + clearcoat GGX)
    if (style == 7) {
        float NdotV = max(ndv, 1e-3);
        float NdotL = saturate(dot(N, L));
        float wrap = saturate(dot(N, L) * 0.55 + 0.45);
        float3 core_c = tint_to_lin(gTintGlow.rgb) * vcol_rgb;
        float3 rim_c  = tint_to_lin(gEdgeStyle.rgb) * vcol_rgb;
        float center_sss = pow(ndv, 1.55) * (0.35 + 0.65 * r_mask);
        float3 sss = core_c * (sky_irradiance(N, gAmbRgbSkin.rgb * env_tint, gSunRgbEmissive.rgb) * 0.55 + gSunRgbEmissive.rgb * wrap * 0.85);
        float3 inner_glow = core_c * center_sss * clamp(gSunRgbEmissive.w * 0.45, 0.25, 0.95);
        float3 H = safe_norm(L + V, N);
        float cc_rough = 0.06;
        float cc_spec = D_GGX(saturate(dot(N, H)), cc_rough * cc_rough)
                      * V_SmithGGXCorrelated(NdotV, max(NdotL, 1e-3), cc_rough * cc_rough)
                      * NdotL * 3.14159265;
        float3 R = reflect(-V, N);
        float fres = pow(1.0 - ndv, 3.2);
        float3 coat = gSunRgbEmissive.rgb * cc_spec * 0.32 + env_sky(R, cc_rough, gAmbRgbSkin.rgb * env_tint, gSunRgbEmissive.rgb, L) * (0.05 + 0.75 * fres);
        float3 hdr_col = (sss + inner_glow + rim_c * fres * 0.55 + coat) * hdr_scale * bloom_boost;
        float a = saturate(gCamPosOpacity.w * soft_depth * vcol_a);
        if (a < 0.006) discard;
        return pack_mesh_out(hdr_col, a);
    }

    // Style 8: Bokeh / Strobe Shell (Pure Additive, equatorial band mask, zero alpha floor)
    if (style == 8) {
        float3 m_rgb = float3(1.0, 1.0, 1.0);
        float mask = 1.0;
        if (gMatFlags.y != 0u) {
            float4 mt = gTexMask.Sample(gSampAniso, uv);
            m_rgb = mt.rgb;
            float lum = pow(max(max(dot(mt.rgb, float3(0.2126, 0.7152, 0.0722)), mt.r), 0.0), 0.454545);
            mask = (gMatFlags.z != 0u && (gMatFlags.x & 256u) == 0u) ? mt.a : lum;
        } else if (gTexFlags.x > 0.5) {
            float4 dt = gTexD.Sample(gSampAniso, uv);
            m_rgb = dt.rgb;
            float lum = pow(max(max(dot(dt.rgb, float3(0.2126, 0.7152, 0.0722)), dt.r), 0.0), 0.454545);
            mask = (dt.a < 0.995 && (gMatFlags.x & 256u) == 0u) ? dt.a : lum;
        } else {
            // Procedural sparse bokeh strobe dots if no mask PNG exists on disk
            float2 cell = floor(uv * float2(12.0, 6.0));
            float2 local = frac(uv * float2(12.0, 6.0)) * 2.0 - 1.0;
            float h = hash31(float3(cell, floor(t_s * 8.0)));
            float dot_m = (1.0 - smoothstep(0.32, 0.72, length(local))) * step(0.82, h);
            mask = dot_m;
        }
        if ((gMatFlags.x & 128u) != 0u) {
            // Cut polar caps of UV-sphere envelope so strobe bokeh hugs the hula-hoop equator
            float eq = 1.0 - abs(frac(i.uv.y) * 2.0 - 1.0);
            mask *= smoothstep(0.22, 0.62, eq) * (0.28 + 0.72 * pow(1.0 - ndv, 1.4));
        }
        mask *= r_mask * vcol_a * soft_depth;
        if (mask < 0.02) discard;
        float strobe = 0.75 + 0.25 * sin(t_s * 18.0 + i.uv.x * 12.566);
        float3 col = lerp(tint_to_lin(gTintGlow.rgb), tint_to_lin(gEdgeStyle.rgb), frac(i.uv.x * 2.0 + t_s * 0.6))
                   * m_rgb * vcol_rgb * strobe;
        float a = saturate(gCamPosOpacity.w * mask * 0.55);
        float3 hdr_col = col * max(gSunRgbEmissive.w, 0.5) * hdr_scale * bloom_boost;
        return float4(clamp(hdr_col * a, 0.0, 65000.0), 0.0);
    }

    // Style 0: Cook-Torrance Smith-GGX + Karis Split-Sum Analytic Specular/Diffuse IBL + Localized Contact Shadow
    // (`alb` and `out_alpha` cutout discard were hoisted above `gTexN`.)
    float3 base_alb = alb.rgb * tint_to_lin(gTintGlow.rgb) * vcol_rgb;

    float4 s_tap = (gTexFlags.z > 0.5) ? gTexS.Sample(gSampAniso, uv) : float4(0.50, 0.0, 0.45, 1.0);
    int swiz = (int)round(gPedContact.w);
    if (swiz == 1) {
        s_tap.gb = s_tap.bg; // ForceSRM / undo SRM swap
    } else if (swiz == 2) {
        s_tap = float4(s_tap.r, 0.0, s_tap.g, s_tap.b); // ForceSRAO from SMR
    } else if (swiz == 3) {
        s_tap = float4(s_tap.r, 0.0, s_tap.b, s_tap.g); // ForceSRAO from swapped SRM
    }

    float metallic = (gPbrExtra.y >= 0.0) ? saturate(gPbrExtra.y) : saturate(s_tap.g);
    float rough_mul = (gPbrExtra.x > 1e-4) ? gPbrExtra.x : 1.0;
    float rough_raw = clamp(s_tap.b * rough_mul, 0.04, 1.0);
    float rough = clamp(sqrt(rough_raw * rough_raw + saturate(1.0 - toksvig_len) * 0.45), 0.04, 1.0);
    float ao = saturate(s_tap.a);

    float3 F0 = lerp(0.08 * s_tap.rrr, base_alb, metallic);
    float3 diff_alb = base_alb * (1.0 - metallic);

    float NdotV = max(ndv, 1e-4);
    float NdotL = saturate(dot(N, L));
    float3 H = safe_norm(L + V, N);
    float NdotH = saturate(dot(N, H));
    float VdotH = saturate(dot(V, H));
    float alpha_ggx = rough * rough;

    float  D = D_GGX(NdotH, alpha_ggx);
    float  Vis = V_SmithGGXCorrelated(NdotV, max(NdotL, 1e-4), alpha_ggx);
    float3 F = F_Schlick(VdotH, F0);
    float3 direct = (D * Vis * F + (1.0 - F) * diff_alb * 0.31830989) * (NdotL * gSunRgbEmissive.rgb * 3.14159265);

    float3 R = reflect(-V, N);
    float3 tinted_amb = gAmbRgbSkin.rgb * env_tint;
    float2 fab = EnvBRDFApprox(rough, NdotV);
    float  spec_ao = computeSpecularAO(NdotV, ao, rough);
    float3 spec_ibl = (F0 * fab.x + fab.y) * env_sky(R, rough, tinted_amb, gSunRgbEmissive.rgb, L) * spec_ao;
    float3 diff_ibl = diff_alb * sky_irradiance(N, tinted_amb, gSunRgbEmissive.rgb) * ao;

    float contact_ao = 1.0;
    if ((gMatFlags.x & 32u) == 0u) {
        float horiz = 1.0 - smoothstep(0.35, 1.35, length(i.wpos.xy - gPedContact.xy));
        float local_ao = lerp(0.46, 1.0, saturate((i.wpos.z - gSceneParams.x) / 0.22))
                       * lerp(0.76, 1.0, N.z * 0.5 + 0.5);
        contact_ao = lerp(1.0, local_ao, horiz);
    }

    float3 lit = (direct * lerp(1.0, contact_ao, 0.25) + (diff_ibl + spec_ibl) * contact_ao) * hdr_scale;
    if (gTexFlags.y > 0.5) {
        lit += gTexE.Sample(gSampAniso, uv).rgb * gSunRgbEmissive.w * 1.8 * hdr_scale * bloom_boost;
    } else if (gTexFlags.x < 0.5 && gTintGlow.w > 0.01) {
        lit += tint_to_lin(gTintGlow.rgb) * gTintGlow.w * (0.45 + 0.55 * pow(1.0 - ndv, 1.6)) * hdr_scale * bloom_boost;
    }
    if (vcol_mode >= 2 && gSunRgbEmissive.w > 1.05) {
        lit += base_alb * r_mask * (gSunRgbEmissive.w - 1.0) * 0.85 * hdr_scale * bloom_boost;
    }
    float a = saturate(gCamPosOpacity.w * out_alpha * soft_depth);
    return pack_mesh_out(lit, a);
}
"#;

const PARTICLE_HLSL: &str = r#"
cbuffer PtCB : register(b0) {
    row_major float4x4 gVP;
    float4 gDepthExposure; // x=width, y=height, z=hdr_flag, w=depth_inverted
    float4 gTimeMode;      // x=time_s, y=sprite_mode (0=analytic,1=rgba,2=luma,3=rg_mask,4=cutout), z=is_premul, w=is_decal
    float4 gDepthParams;   // x=proj_a, y=proj_b, z=default_soft_m, w=use_wrap_sampler
};
Texture2D<float4> gSceneDepth  : register(t0);
Texture2D<float4> gExposureTex : register(t1);
Texture2D<float4> gSpriteTex   : register(t2);
SamplerState      gSampClamp   : register(s0);
SamplerState      gSampWrap    : register(s1);

struct VSIn {
    float3 pos   : POSITION;
    float2 uv0   : TEXCOORD0;
    float2 uv1   : TEXCOORD1;
    float4 col   : COLOR0;
    float4 extra : TEXCOORD2; // x=kind, y=emissive, z=sub_uv_lerp, w=soft_depth_m
};
struct VSOut {
    float4 pos   : SV_POSITION;
    float2 uv0   : TEXCOORD0;
    float2 uv1   : TEXCOORD1;
    float4 col   : COLOR0;
    float4 extra : TEXCOORD2;
};

VSOut vs_main(VSIn i) {
    VSOut o;
    o.pos = mul(float4(i.pos, 1.0), gVP);
    o.uv0 = i.uv0;
    o.uv1 = i.uv1;
    o.col = i.col;
    o.extra = i.extra;
    return o;
}

float3 tint_to_lin(float3 c) {
    float m = max(max(c.r, c.g), c.b);
    return (m > 1.001) ? max(c, 0.0) : pow(max(c, 0.0), 2.2);
}

float3 hsv_rainbow(float t) {
    float3 k = frac(float3(t, t - 0.3333, t - 0.6667));
    return saturate(abs(k * 6.0 - 3.0) - 1.0);
}

float linearize_depth(float d) {
    float denom = (gDepthExposure.w > 0.5)
        ? max(d + gDepthParams.x, 1e-6)
        : max(-(d + gDepthParams.x), 1e-6);
    return abs(gDepthParams.y) / denom;
}

float4 sample_sprite(float2 uv) {
    if (gDepthParams.w > 0.5) {
        return gSpriteTex.Sample(gSampWrap, uv);
    }
    return gSpriteTex.Sample(gSampClamp, uv);
}

float4 ps_main(VSOut i) : SV_TARGET {
    int2 px = clamp(int2(i.pos.xy), int2(0, 0), int2((int)gDepthExposure.x - 1, (int)gDepthExposure.y - 1));
    float title_d = gSceneDepth.Load(int3(px, 0)).x;
    float kind = i.extra.x;
    int sprite_mode = (int)round(gTimeMode.y);
    float depth_fade = 1.0;
    if (gTimeMode.w > 0.5) {
        float dz = linearize_depth(title_d) - linearize_depth(i.pos.z);
        if (dz < -0.14) discard;
        depth_fade = smoothstep(-0.14, -0.02, dz);
    } else {
        // Early raw-depth discard before linearize_depth divisions on occluded particles.
        bool occluded = (gDepthExposure.w > 0.5) ? (title_d >= i.pos.z) : (title_d <= i.pos.z);
        if (occluded) discard;
        float dz = linearize_depth(title_d) - linearize_depth(i.pos.z);
        float req_soft = (i.extra.w > 1e-3) ? i.extra.w : gDepthParams.z;
        float fade_m = (sprite_mode == 4 || (kind > 8.5 && kind < 9.5)) ? min(req_soft, 0.04) : max(req_soft, 0.02);
        depth_fade = smoothstep(0.0, fade_m, dz);
    }

    float4 exp_v = gExposureTex.Load(int3(0, 0, 0));
    float hdr_s = max(exp_v.x, 0.05);
    float emis = max(i.extra.y, 0.15);

    float3 col_lin = tint_to_lin(i.col.rgb);
    float3 lin_rgb = col_lin;
    float mask = 1.0;

    if (sprite_mode > 0) {
        // SubImageBlend crossfade between frame N (uv0) and frame N+1 (uv1).
        // `gSpriteTex` is R8G8B8A8_UNORM_SRGB, so `tx.rgb` is already hardware-linearized!
        float4 tx0 = sample_sprite(i.uv0);
        float4 tx = (i.extra.z > 0.001) ? lerp(tx0, sample_sprite(i.uv1), saturate(i.extra.z)) : tx0;
        if (sprite_mode == 1) {
            // 1 = rgba_color: preserves solid black (0,0,0,255) comic ink outlines & RGBA lips!
            lin_rgb = tx.rgb * col_lin;
            mask = tx.a;
        } else if (sprite_mode == 4) {
            // 4 = comic_cutout
            if (tx.a < 0.14) discard;
            lin_rgb = tx.rgb * col_lin;
            mask = tx.a;
        } else if (sprite_mode == 3) {
            // 3 = rg_mask (UE packed RG masks: R=base shading, G=alpha mask)
            mask = pow(max(tx.g, 0.0), 0.454545) * tx.a;
            lin_rgb = col_lin * (0.30 + 0.90 * pow(max(tx.r, 0.0), 0.454545));
        } else {
            // 2 = luma_mask (grayscale / alpha-less flare, ripple, dot sheets)
            float lum_lin = max(dot(tx.rgb, float3(0.2126, 0.7152, 0.0722)), tx.r);
            float lum_srgb = pow(max(lum_lin, 0.0), 0.454545);
            mask = lum_srgb * tx.a;
            float3 chroma = min(tx.rgb / max(lum_lin, 0.04), float3(4.0, 4.0, 4.0));
            lin_rgb = col_lin * lerp(float3(1.0, 1.0, 1.0), chroma, 0.35);
        }
    } else {
        float2 d = i.uv0 * 2.0 - 1.0;
        float r = length(d);
        if (kind < 0.5) {
            // 0: Soft glow / mist puff
            float f0 = saturate(1.0 - r);
            mask = f0 * f0;
        } else if (kind < 1.5) {
            // 1: 4-point star glint
            float core = pow(saturate(1.0 - r * 1.4), 3.0);
            float ax = saturate(1.0 - abs(d.x) * 8.0) * saturate(1.0 - abs(d.y));
            float ay = saturate(1.0 - abs(d.y) * 8.0) * saturate(1.0 - abs(d.x));
            mask = saturate(core + (ax + ay) * 0.85);
        } else if (kind < 2.5) {
            // 2: Expanding ripple / crisp comic shockwave ring
            float rt = (r - 0.72) / 0.13;
            mask = (gTimeMode.z > 0.5)
                ? (1.0 - smoothstep(0.03, 0.11, abs(r - 0.78)))
                : saturate(exp(-(rt * rt)));
        } else if (kind < 3.5) {
            // 3: Velocity-aligned raindrop / spark / speed-line streak
            float taper = lerp(0.55, 1.35, i.uv0.y);
            float dx = abs(d.x) / max(taper * 0.34, 0.08);
            float dy = abs(d.y);
            float body = saturate(1.0 - dx * dx) * (1.0 - smoothstep(0.05, 1.0, dy));
            float2 hv = float2(d.x * 2.2, (d.y - 0.38) * 2.6);
            float head = exp(-dot(hv, hv)) * 0.85;
            mask = saturate(body * 0.85 + head);
        } else if (kind < 4.5) {
            // 4: Crisp glowing SDF Heart
            float2 p = float2(abs(d.x) * 1.18, -d.y * 1.18 + 0.28);
            float h_sd;
            if (p.y + p.x > 1.0) {
                float2 q = p - float2(0.25, 0.75);
                h_sd = length(q) - 0.35355;
            } else {
                float2 q1 = p - float2(0.0, 1.0);
                float m = 0.5 * max(p.x + p.y, 0.0);
                float2 q2 = p - float2(m, m);
                float s = sign(p.x - p.y);
                h_sd = sqrt(min(dot(q1, q1), dot(q2, q2))) * s;
            }
            float fill = 1.0 - smoothstep(-0.06, 0.08, h_sd);
            float halo = exp(-max(h_sd, 0.0) * 5.5) * 0.45;
            mask = saturate(fill + halo);
        } else if (kind < 5.5) {
            // 5: Pastel Rainbow Arc
            float2 ap = float2(d.x, -d.y * 1.25 + 0.35);
            float ar = length(ap);
            float band = saturate(1.0 - abs(ar - 0.72) / 0.24) * smoothstep(-0.15, 0.12, ap.y);
            float t_hue = saturate((ar - 0.50) / 0.44);
            lin_rgb = pow(saturate(lerp(hsv_rainbow(t_hue * 0.78), float3(1.0, 1.0, 1.0), 0.28)), 2.2) * col_lin;
            mask = pow(band, 1.35);
        } else if (kind < 6.5) {
            // 6: 3D Rainbow Hand-Trail Ribbon
            float edge = pow(saturate(sin(saturate(i.uv0.y) * 3.14159265)), 1.45);
            float tail_fade = pow(smoothstep(0.0, 0.52, i.uv0.x), 1.35) * (1.0 - smoothstep(0.90, 1.0, i.uv0.x));
            float hue = frac(i.uv0.y * 0.80 + i.uv0.x * 0.18 - gTimeMode.x * 0.35);
            lin_rgb = pow(saturate(lerp(hsv_rainbow(hue), float3(1.0, 1.0, 1.0), 0.22)), 2.2) * col_lin;
            mask = edge * tail_fade;
        } else if (kind < 7.5) {
            // 7: 3D Energy / Astral Ribbon
            float s_y = saturate(sin(saturate(i.uv0.y) * 3.14159265));
            float edge = pow(s_y, 1.55);
            float core = pow(s_y, 4.5);
            float tail = pow(smoothstep(0.0, 0.48, i.uv0.x), 1.30) * (1.0 - smoothstep(0.90, 1.0, i.uv0.x));
            lin_rgb = col_lin * (0.72 + 0.78 * core);
            mask = edge * tail;
        } else if (kind < 8.5) {
            // 8: Crisp Comic Hard-Edge Circle / Halftone Dot
            mask = 1.0 - smoothstep(0.78, 0.96, r);
        } else if (kind < 10.5) {
            // 9..10: Soft Radial Flare
            mask = pow(saturate(1.0 - r), 2.6);
        } else if (kind < 11.5) {
            // 11: 6-point star glint (analytic replacement for inverted glowstar_6pt)
            float core = pow(saturate(1.0 - r * 1.35), 2.8);
            float2 d2 = float2(d.x * 0.5 - d.y * 0.8660254, d.x * 0.8660254 + d.y * 0.5);
            float2 d3 = float2(d.x * 0.5 + d.y * 0.8660254, -d.x * 0.8660254 + d.y * 0.5);
            float s1 = saturate(1.0 - abs(d.x) * 9.0) * saturate(1.0 - abs(d.y));
            float s2 = saturate(1.0 - abs(d2.x) * 9.0) * saturate(1.0 - abs(d2.y));
            float s3 = saturate(1.0 - abs(d3.x) * 9.0) * saturate(1.0 - abs(d3.y));
            mask = saturate(core + (s1 + s2 + s3) * 0.75);
        } else {
            // 12: Laser / Beam Filament Core
            float cy = 1.0 - abs(i.uv0.y * 2.0 - 1.0);
            float core = pow(saturate(cy), 5.0);
            lin_rgb = lerp(col_lin, max(max(col_lin.r, col_lin.g), col_lin.b).xxx * 1.4, core * 0.55);
            mask = pow(saturate(cy), 1.5);
        }
    }

    float a = saturate(mask * i.col.a * depth_fade);
    if (a < 0.005) discard;
    float3 hdr_out = clamp(lin_rgb * hdr_s * emis, 0.0, 65000.0);
    if (gTimeMode.z > 0.5) {
        return float4(hdr_out * a, a);
    }
    return float4(hdr_out * a, 0.0);
}
"#;

const BLOOM_PREFILTER_HLSL: &str = r#"
cbuffer BloomCB : register(b0) {
    uint  gDstW;
    uint  gDstH;
    uint  gSrcW;
    uint  gSrcH;
    float gParam0; // bloom_threshold (relative to hdr_scale)
    float gParam1;
    float gPad0;
    float gPad1;
};
Texture2D<float4>   gSrc         : register(t0);
Texture2D<float4>   gExposureTex : register(t1);
RWTexture2D<float4> gDst         : register(u0);
SamplerState        gLinClamp    : register(s0);

float3 prefilter_tap(float3 c, float thresh, float knee) {
    if (any(!isfinite(c))) {
        return float3(0.0, 0.0, 0.0);
    }
    c = clamp(c, 0.0, 65000.0);
    float br = max(c.r, max(c.g, c.b));
    float rq = clamp(br - thresh + knee, 0.0, 2.0 * knee);
    rq = (rq * rq) / max(4.0 * knee, 1e-4);
    float w = max(rq, br - thresh) / max(br, 1e-4);
    return c * w;
}

float karis_w(float3 c, float hdr_s) {
    float l = dot(c, float3(0.2126, 0.7152, 0.0722));
    return 1.0 / (1.0 + l / max(hdr_s, 0.05));
}

groupshared float3 sTile[20][20];

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID, uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID, uint gidx : SV_GroupIndex) {
    float hdr_s = max(gExposureTex.Load(int3(0, 0, 0)).x, 0.04);
    float thresh = hdr_s * max(gParam0, 0.1);
    float knee = 0.5 * thresh;

    if (gSrcW == gDstW * 2u && gSrcH == gDstH * 2u) {
        int2 base = int2(gid.xy) * 16 - int2(2, 2);
        int2 max_p = int2((int)gSrcW - 1, (int)gSrcH - 1);
        for (uint i = gidx; i < 400u; i += 64u) {
            uint ly = i / 20u;
            uint lx = i - ly * 20u;
            int2 sp = clamp(base + int2(lx, ly), int2(0, 0), max_p);
            sTile[ly][lx] = prefilter_tap(gSrc.Load(int3(sp, 0)).rgb, thresh, knee);
        }
        GroupMemoryBarrierWithGroupSync();
        if (tid.x >= gDstW || tid.y >= gDstH) return;

        uint ox = gtid.x * 2u;
        uint oy = gtid.y * 2u;
        float3 a = (sTile[oy+0][ox+0] + sTile[oy+0][ox+1] + sTile[oy+1][ox+0] + sTile[oy+1][ox+1]) * 0.25;
        float3 b = (sTile[oy+0][ox+2] + sTile[oy+0][ox+3] + sTile[oy+1][ox+2] + sTile[oy+1][ox+3]) * 0.25;
        float3 c = (sTile[oy+0][ox+4] + sTile[oy+0][ox+5] + sTile[oy+1][ox+4] + sTile[oy+1][ox+5]) * 0.25;
        float3 d = (sTile[oy+1][ox+1] + sTile[oy+1][ox+2] + sTile[oy+2][ox+1] + sTile[oy+2][ox+2]) * 0.25;
        float3 e = (sTile[oy+1][ox+3] + sTile[oy+1][ox+4] + sTile[oy+2][ox+3] + sTile[oy+2][ox+4]) * 0.25;
        float3 f = (sTile[oy+2][ox+0] + sTile[oy+2][ox+1] + sTile[oy+3][ox+0] + sTile[oy+3][ox+1]) * 0.25;
        float3 g = (sTile[oy+2][ox+2] + sTile[oy+2][ox+3] + sTile[oy+3][ox+2] + sTile[oy+3][ox+3]) * 0.25;
        float3 h = (sTile[oy+2][ox+4] + sTile[oy+2][ox+5] + sTile[oy+3][ox+4] + sTile[oy+3][ox+5]) * 0.25;
        float3 j = (sTile[oy+3][ox+1] + sTile[oy+3][ox+2] + sTile[oy+4][ox+1] + sTile[oy+4][ox+2]) * 0.25;
        float3 k = (sTile[oy+3][ox+3] + sTile[oy+3][ox+4] + sTile[oy+4][ox+3] + sTile[oy+4][ox+4]) * 0.25;
        float3 l = (sTile[oy+4][ox+0] + sTile[oy+4][ox+1] + sTile[oy+5][ox+0] + sTile[oy+5][ox+1]) * 0.25;
        float3 m = (sTile[oy+4][ox+2] + sTile[oy+4][ox+3] + sTile[oy+5][ox+2] + sTile[oy+5][ox+3]) * 0.25;
        float3 n = (sTile[oy+4][ox+4] + sTile[oy+4][ox+5] + sTile[oy+5][ox+4] + sTile[oy+5][ox+5]) * 0.25;

        float3 q0 = (d + e + j + k) * 0.25;
        float3 q1 = (a + b + f + g) * 0.25;
        float3 q2 = (b + c + g + h) * 0.25;
        float3 q3 = (f + g + l + m) * 0.25;
        float3 q4 = (g + h + m + n) * 0.25;

        float w0 = 0.500 * karis_w(q0, hdr_s);
        float w1 = 0.125 * karis_w(q1, hdr_s);
        float w2 = 0.125 * karis_w(q2, hdr_s);
        float w3 = 0.125 * karis_w(q3, hdr_s);
        float w4 = 0.125 * karis_w(q4, hdr_s);
        float3 sum = (q0 * w0 + q1 * w1 + q2 * w2 + q3 * w3 + q4 * w4) / max(w0 + w1 + w2 + w3 + w4, 1e-5);
        gDst[tid.xy] = float4(max(sum, 0.0), 0.0);
        return;
    }

    if (tid.x >= gDstW || tid.y >= gDstH) return;
    float2 uv = (float2(tid.xy) + 0.5) / float2(gDstW, gDstH);
    float2 tx = 1.0 / float2(max(gSrcW, 1u), max(gSrcH, 1u));

    // Fallback 13-tap Jimenez bilinear downsample for odd render dimensions
    float3 a = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2(-2.0, -2.0) * tx, 0).rgb, thresh, knee);
    float3 b = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 0.0, -2.0) * tx, 0).rgb, thresh, knee);
    float3 c = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 2.0, -2.0) * tx, 0).rgb, thresh, knee);
    float3 d = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2(-1.0, -1.0) * tx, 0).rgb, thresh, knee);
    float3 e = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 1.0, -1.0) * tx, 0).rgb, thresh, knee);
    float3 f = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2(-2.0,  0.0) * tx, 0).rgb, thresh, knee);
    float3 g = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv,                             0).rgb, thresh, knee);
    float3 h = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 2.0,  0.0) * tx, 0).rgb, thresh, knee);
    float3 j = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2(-1.0,  1.0) * tx, 0).rgb, thresh, knee);
    float3 k = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 1.0,  1.0) * tx, 0).rgb, thresh, knee);
    float3 l = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2(-2.0,  2.0) * tx, 0).rgb, thresh, knee);
    float3 m = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 0.0,  2.0) * tx, 0).rgb, thresh, knee);
    float3 n = prefilter_tap(gSrc.SampleLevel(gLinClamp, uv + float2( 2.0,  2.0) * tx, 0).rgb, thresh, knee);

    float3 q0 = (d + e + j + k) * 0.25;
    float3 q1 = (a + b + f + g) * 0.25;
    float3 q2 = (b + c + g + h) * 0.25;
    float3 q3 = (f + g + l + m) * 0.25;
    float3 q4 = (g + h + m + n) * 0.25;

    float w0 = 0.500 * karis_w(q0, hdr_s);
    float w1 = 0.125 * karis_w(q1, hdr_s);
    float w2 = 0.125 * karis_w(q2, hdr_s);
    float w3 = 0.125 * karis_w(q3, hdr_s);
    float w4 = 0.125 * karis_w(q4, hdr_s);
    float3 sum = (q0 * w0 + q1 * w1 + q2 * w2 + q3 * w3 + q4 * w4) / max(w0 + w1 + w2 + w3 + w4, 1e-5);
    gDst[tid.xy] = float4(max(sum, 0.0), 0.0);
}
"#;

const BLOOM_DOWN_HLSL: &str = r#"
cbuffer BloomCB : register(b0) {
    uint  gDstW;
    uint  gDstH;
    uint  gSrcW;
    uint  gSrcH;
    float gParam0;
    float gParam1;
    float gPad0;
    float gPad1;
};
Texture2D<float4>   gSrc      : register(t0);
Texture2D<float4>   gUnused   : register(t1);
RWTexture2D<float4> gDst      : register(u0);
SamplerState        gLinClamp : register(s0);

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= gDstW || tid.y >= gDstH) return;
    float2 uv = (float2(tid.xy) + 0.5) / float2(gDstW, gDstH);
    float2 tx = 1.0 / float2(max(gSrcW, 1u), max(gSrcH, 1u));

    float3 a = gSrc.SampleLevel(gLinClamp, uv + float2(-2.0, -2.0) * tx, 0).rgb;
    float3 b = gSrc.SampleLevel(gLinClamp, uv + float2( 0.0, -2.0) * tx, 0).rgb;
    float3 c = gSrc.SampleLevel(gLinClamp, uv + float2( 2.0, -2.0) * tx, 0).rgb;
    float3 d = gSrc.SampleLevel(gLinClamp, uv + float2(-1.0, -1.0) * tx, 0).rgb;
    float3 e = gSrc.SampleLevel(gLinClamp, uv + float2( 1.0, -1.0) * tx, 0).rgb;
    float3 f = gSrc.SampleLevel(gLinClamp, uv + float2(-2.0,  0.0) * tx, 0).rgb;
    float3 g = gSrc.SampleLevel(gLinClamp, uv,                             0).rgb;
    float3 h = gSrc.SampleLevel(gLinClamp, uv + float2( 2.0,  0.0) * tx, 0).rgb;
    float3 j = gSrc.SampleLevel(gLinClamp, uv + float2(-1.0,  1.0) * tx, 0).rgb;
    float3 k = gSrc.SampleLevel(gLinClamp, uv + float2( 1.0,  1.0) * tx, 0).rgb;
    float3 l = gSrc.SampleLevel(gLinClamp, uv + float2(-2.0,  2.0) * tx, 0).rgb;
    float3 m = gSrc.SampleLevel(gLinClamp, uv + float2( 0.0,  2.0) * tx, 0).rgb;
    float3 n = gSrc.SampleLevel(gLinClamp, uv + float2( 2.0,  2.0) * tx, 0).rgb;

    float3 out_c = (d + e + j + k) * 0.125
                 + (a + c + l + n) * 0.03125
                 + (b + f + h + m) * 0.0625
                 + g * 0.125;
    gDst[tid.xy] = float4(all(isfinite(out_c)) ? clamp(out_c, 0.0, 65000.0) : float3(0.0, 0.0, 0.0), 0.0);
}
"#;

const BLOOM_UP_HLSL: &str = r#"
cbuffer BloomCB : register(b0) {
    uint  gDstW;
    uint  gDstH;
    uint  gLowW;
    uint  gLowH;
    float gWeight;
    float gParam1;
    float gPad0;
    float gPad1;
};
Texture2D<float4>   gLowMip   : register(t0);
Texture2D<float4>   gHighMip  : register(t1);
RWTexture2D<float4> gDst      : register(u0);
SamplerState        gLinClamp : register(s0);

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= gDstW || tid.y >= gDstH) return;
    float2 uv = (float2(tid.xy) + 0.5) / float2(gDstW, gDstH);
    float2 d = 1.0 / float2(max(gLowW, 1u), max(gLowH, 1u));

    // 9-tap 3x3 tent filter ([1,2,1; 2,4,2; 1,2,1] / 16)
    float3 s = gLowMip.SampleLevel(gLinClamp, uv + float2(-d.x, -d.y), 0).rgb;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2( 0.0, -d.y), 0).rgb * 2.0;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2( d.x, -d.y), 0).rgb;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2(-d.x,  0.0), 0).rgb * 2.0;
    s += gLowMip.SampleLevel(gLinClamp, uv,                      0).rgb * 4.0;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2( d.x,  0.0), 0).rgb * 2.0;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2(-d.x,  d.y), 0).rgb;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2( 0.0,  d.y), 0).rgb * 2.0;
    s += gLowMip.SampleLevel(gLinClamp, uv + float2( d.x,  d.y), 0).rgb;

    float3 hi = gHighMip.Load(int3(tid.xy, 0)).rgb;
    float3 out_c = hi + (s * (1.0 / 16.0)) * gWeight;
    gDst[tid.xy] = float4(all(isfinite(out_c)) ? clamp(out_c, 0.0, 65000.0) : float3(0.0, 0.0, 0.0), 0.0);
}
"#;

const COMPOSITE_HLSL: &str = r#"
cbuffer CompCB : register(b0) {
    uint  gWidth;
    uint  gHeight;
    uint  gHdr;
    uint  gHasTitleReactive;
    float gBloomStrength;
    float gPad0;
    float gPad1;
    float gPad2;
};
Texture2D<float4>   gSceneColor    : register(t0);
Texture2D<float4>   gProps         : register(t1);
Texture2D<float>    gTitleReactive : register(t2);
Texture2D<float4>   gBloomMip0     : register(t3);
Texture2D<float4>   gExposureTex   : register(t4);
RWTexture2D<float4> gOut           : register(u0);
RWTexture2D<float>  gReactiveOut   : register(u1);
SamplerState        gLinClamp      : register(s0);

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= gWidth || tid.y >= gHeight) return;
    float4 base = gSceneColor.Load(int3(tid.xy, 0));
    float4 prop = gProps.Load(int3(tid.xy, 0));
    if (any(!isfinite(base.rgb))) {
        base.rgb = float3(0.0, 0.0, 0.0);
    }
    if (any(!isfinite(prop))) {
        prop = float4(0.0, 0.0, 0.0, 0.0);
    }
    float2 uv = (float2(tid.xy) + 0.5) / float2(gWidth, gHeight);
    float3 bloom = float3(0.0, 0.0, 0.0);
    [branch] if (gBloomStrength > 1e-4) {
        bloom = max(gBloomMip0.SampleLevel(gLinClamp, uv, 0).rgb, 0.0) * gBloomStrength;
    }

    float a = saturate(prop.a);
    float3 prop_hdr = max(prop.rgb, 0.0) + bloom;

    // Chroma-preserving incandescent white-hot core shift
    float peak = max(prop_hdr.r, max(prop_hdr.g, prop_hdr.b));
    if (a < 1e-4 && peak < 1e-5) {
        float3 passthrough = (gHdr != 0) ? clamp(base.rgb, 0.0, 65000.0) : saturate(base.rgb);
        gOut[tid.xy] = float4(passthrough, base.a);
        gReactiveOut[tid.xy] = (gHasTitleReactive != 0) ? gTitleReactive.SampleLevel(gLinClamp, uv, 0) : 0.0;
        return;
    }
    float hdr_scale = max(gExposureTex.Load(int3(0, 0, 0)).x, 0.04);
    float core_shift = saturate((peak - hdr_scale * 5.0) / max(hdr_scale * 10.0, 1.0)) * 0.18;
    prop_hdr = lerp(prop_hdr, peak.xxx, core_shift);

    float3 rgb;
    if (gHdr != 0) {
        rgb = clamp(base.rgb * (1.0 - a) + prop_hdr, 0.0, 65000.0);
    } else {
        // Hue-preserving ACES luminance tonemap for SDR so HDR orange fire never clips to flat yellow.
        // Note: `p_srgb` assumes an sRGB-encoded SDR `base.rgb`; see docs/worldprops-audit.md (WP-SHD-03).
        float p_max = max(prop_hdr.r, max(prop_hdr.g, prop_hdr.b));
        float3 p_sdr = prop_hdr;
        if (p_max > 1e-5) {
            float x = p_max;
            float mapped = (x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14);
            p_sdr = saturate(lerp(prop_hdr * (mapped / p_max), mapped.xxx, saturate((p_max - 1.2) * 0.22)));
        }
        float3 p_srgb = pow(max(p_sdr, 0.0), 1.0 / 2.2);
        rgb = saturate(base.rgb * (1.0 - a) + p_srgb);
    }
    gOut[tid.xy] = float4(rgb, base.a);

    // Include prop_hdr luminance (with bloom halo!) in reactive mask so DLSS/RR/FSR/XeSS protect glowing edges.
    float base_r = (gHasTitleReactive != 0) ? gTitleReactive.SampleLevel(gLinClamp, uv, 0) : 0.0;
    float p_lum = dot(prop_hdr, float3(0.2126, 0.7152, 0.0722));
    float b_lum = max(dot(max(base.rgb, 0.0), float3(0.2126, 0.7152, 0.0722)), 0.05 * hdr_scale);
    float add_r = saturate(p_lum / (b_lum * 0.65 + 0.12 * hdr_scale));
    float prop_r = max(smoothstep(0.03, 0.18, a), smoothstep(0.06, 0.32, add_r)) * 0.92;
    gReactiveOut[tid.xy] = max(base_r, prop_r);
}
"#;

// ---------------------------------------------------------------------------
// Constant buffers, GPU vertex types, PSO matrix, targets, and state.
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct MeshCB {
    world: M4,
    vp: M4,
    cam_pos_opacity: [f32; 4],
    sun_dir_spec: [f32; 4],
    sun_rgb_emissive: [f32; 4],
    amb_rgb_skin: [f32; 4],
    tex_flags: [f32; 4],
    tint_glow: [f32; 4],
    edge_style: [f32; 4],
    depth_exposure: [f32; 4],
    scene_params: [f32; 4],
    depth_planes: [f32; 4],
    uv_scale_pan: [f32; 4],
    pbr_extra: [f32; 4],
    mat_flags: [u32; 4],
    ped_contact: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PtCB {
    vp: M4,
    depth_exposure: [f32; 4],
    time_mode: [f32; 4],
    depth_params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ExpCB {
    width: u32,
    height: u32,
    hdr: u32,
    has_prev: u32,
    pre_exposure: f32,
    exposure_bias: f32,
    pad0: f32,
    pad1: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BloomCB {
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    param0: f32,
    param1: f32,
    pad0: f32,
    pad1: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CompCB {
    width: u32,
    height: u32,
    hdr: u32,
    has_title_reactive: u32,
    bloom_strength: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PtVert {
    pos: [f32; 3],
    uv0: [f32; 2],
    uv1: [f32; 2],
    col: [f32; 4],
    extra: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<MeshCB>() == 352);
const _: () = assert!(std::mem::size_of::<PtCB>() == 112);
const _: () = assert!(std::mem::size_of::<PtVert>() == 60);
const _: () = assert!(std::mem::size_of::<ExpCB>() == 32);
const _: () = assert!(std::mem::size_of::<BloomCB>() == 32);
const _: () = assert!(std::mem::size_of::<CompCB>() == 32);

pub(crate) struct ComposeArgs<'a> {
    pub(crate) scene_color: &'a ID3D12Resource,
    pub(crate) scene_depth: &'a ID3D12Resource,
    pub(crate) title_reactive: Option<&'a ID3D12Resource>,
    pub(crate) render: [u32; 2],
    pub(crate) planes: [f32; 2],
    pub(crate) fov_rad: f32,
    pub(crate) jitter: [f32; 2],
    pub(crate) pre_exposure: f32,
    pub(crate) hdr: bool,
    pub(crate) depth_inverted: bool,
}

pub(crate) struct Output {
    pub(crate) color: ID3D12Resource,
    pub(crate) reactive: ID3D12Resource,
}

const STATIC_SRV_CAP: u32 = 4096;
const STATIC_SRV_WHITE: u32 = 0;
const STATIC_SRV_BLACK: u32 = 1;
const STATIC_SRV_DEPTH: u32 = 2;
const STATIC_SRV_EXP: u32 = 3;
const STATIC_SRV_FIRST_DYNAMIC: u32 = 4;

/// Non-shader-visible CPU descriptor heap caching static texture SRVs so
/// per-draw recording uses `CopyDescriptorsSimple` instead of `CreateShaderResourceView`.
struct StaticSrvHeap {
    _heap: ID3D12DescriptorHeap,
    cpu_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    stride: usize,
    cursor: u32,
}

impl StaticSrvHeap {
    fn new(device: &ID3D12Device, stride: u32) -> Option<Self> {
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: STATIC_SRV_CAP,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: non-shader-visible CPU descriptor heap creation and start query.
        unsafe {
            let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&desc).ok()?;
            let cpu_start = heap.GetCPUDescriptorHandleForHeapStart();
            Some(Self { _heap: heap, cpu_start, stride: stride as usize, cursor: STATIC_SRV_FIRST_DYNAMIC })
        }
    }

    #[inline]
    fn slot(&self, idx: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu_start.ptr + (idx as usize) * self.stride }
    }

    fn alloc_tex(&mut self, device: &ID3D12Device, tex: &GpuTex) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        if self.cursor >= STATIC_SRV_CAP {
            return None;
        }
        let h = self.slot(self.cursor);
        self.cursor += 1;
        write_srv(device, h, &tex.res, tex.srv_format, tex.mip_levels);
        Some(h)
    }

    fn reset_dynamic(&mut self) {
        self.cursor = STATIC_SRV_FIRST_DYNAMIC;
    }
}

struct DepthPsos {
    mesh_opaque_none: ID3D12PipelineState,
    mesh_opaque_back: ID3D12PipelineState,
    mesh_opaque_front: ID3D12PipelineState,
    mesh_premul_none: ID3D12PipelineState,
    mesh_premul_back: ID3D12PipelineState,
    mesh_premul_front: ID3D12PipelineState,
    mesh_add: ID3D12PipelineState,
    pt_add: ID3D12PipelineState,
    pt_premul: ID3D12PipelineState,
}

struct InstDrawData {
    world: M4,
    opacity: f32,
    tint: [f32; 3],
    untex_glow: f32,
    edge_rgb: [f32; 3],
    uv_scale_pan: [f32; 4],
    pbr_params: [f32; 4],
    bloom_rim: [f32; 2],
    anim_time_s: f32,
    anim_loop: bool,
    world_det_sign: f32,
    winding_sign: f32,
    use_skin: bool,
}

struct DrawCmd {
    inst_idx: u32,
    sub_idx: u16,
    style: u8,
    pso_key: u8,
    blend: ResolvedMeshBlend,
    mat_flags: u32,
    emissive_boost: f32,
    dist2: f32,
}

struct Targets {
    w: u32,
    h: u32,
    color_fmt: DXGI_FORMAT,
    bloom_fmt: DXGI_FORMAT,
    props: ID3D12Resource,
    depth: ID3D12Resource,
    out_color: ID3D12Resource,
    out_reactive: ID3D12Resource,
    exp: [ID3D12Resource; 2],
    exp_idx: usize,
    exp_valid: bool,
    bloom_down: [ID3D12Resource; BLOOM_MIPS],
    bloom_up: [ID3D12Resource; BLOOM_MIPS - 1],
    bloom_dims: [(u32, u32); BLOOM_MIPS],
    out_valid: bool,
    scratch_primed: bool,
    bloom_primed: bool,
}

struct RingSlice {
    gpu_addr: u64,
    cpu: *mut u8,
}

struct UploadRing {
    res: ID3D12Resource,
    base: *mut u8,
    gpu_base: u64,
    cap: usize,
    cursor: usize,
}

// SAFETY: only accessed under `STATE` mutex.
unsafe impl Send for UploadRing {}

impl UploadRing {
    fn new(device: &ID3D12Device, cap: usize) -> Option<Self> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: cap as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: persistent upload ring buffer mapped once for CPU writes.
        unsafe {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut res)
                .ok()?;
            let res = res?;
            let mut p = std::ptr::null_mut();
            let empty_read = D3D12_RANGE { Begin: 0, End: 0 };
            res.Map(0, Some(&empty_read), Some(&mut p)).ok()?;
            let gpu_base = res.GetGPUVirtualAddress();
            Some(Self { res, base: p.cast::<u8>(), gpu_base, cap, cursor: 0 })
        }
    }

    fn alloc(&mut self, size: usize, align: usize) -> Option<RingSlice> {
        let align = align.max(1);
        if size == 0 || !align.is_power_of_two() || size > self.cap {
            return None;
        }
        let mask = align - 1;
        let off = self.cursor.checked_add(mask)? & !mask;
        let (off, end) = match off.checked_add(size) {
            Some(end) if end <= self.cap => (off, end),
            _ => (0, size),
        };
        self.cursor = end;
        // SAFETY: bounds checked against `self.cap`.
        unsafe { Some(RingSlice { gpu_addr: self.gpu_base + off as u64, cpu: self.base.add(off) }) }
    }
}

struct CompiledPipelines {
    mesh_rs: ID3D12RootSignature,
    pt_rs: ID3D12RootSignature,
    vs_mesh: Vec<u8>,
    ps_mesh: Vec<u8>,
    vs_pt: Vec<u8>,
    ps_pt: Vec<u8>,
    depth_psos: [Option<DepthPsos>; 2],
    exp_rs: ID3D12RootSignature,
    pso_exp: ID3D12PipelineState,
    bloom_rs: ID3D12RootSignature,
    pso_bloom_pre: ID3D12PipelineState,
    pso_bloom_down: ID3D12PipelineState,
    pso_bloom_up: ID3D12PipelineState,
    comp_rs: ID3D12RootSignature,
    pso_comp: ID3D12PipelineState,
    bloom_fmt: DXGI_FORMAT,
}

// SAFETY: D3D12 root signatures and PSOs are free-threaded; transfer is synchronized by `PREWARM`.
unsafe impl Send for CompiledPipelines {}

enum PrewarmState<T = CompiledPipelines> {
    Idle,
    InProgress(usize),
    Ready { device_ptr: usize, built: Option<T> },
    Taken,
}

static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);
static PREWARM: Mutex<PrewarmState> = Mutex::new(PrewarmState::Idle);
static PREWARM_DONE: Condvar = Condvar::new();

#[inline]
fn set_bg_priority(background: bool) {
    if !background {
        return;
    }
    #[cfg(windows)]
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn take_or_build_with<T>(
    slot: &Mutex<PrewarmState<T>>,
    cv: &Condvar,
    device_ptr: usize,
    build: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match &*guard {
            PrewarmState::InProgress(ptr) if *ptr == device_ptr => {
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            PrewarmState::Ready { device_ptr: ptr, .. } if *ptr == device_ptr => {
                let prev = std::mem::replace(&mut *guard, PrewarmState::Taken);
                drop(guard);
                return match prev {
                    PrewarmState::Ready { built, .. } => built,
                    _ => None,
                };
            }
            _ => break,
        }
    }
    drop(guard);
    build()
}

struct GpuState {
    device: ID3D12Device,
    mesh_rs: ID3D12RootSignature,
    pt_rs: ID3D12RootSignature,
    vs_mesh: Vec<u8>,
    ps_mesh: Vec<u8>,
    vs_pt: Vec<u8>,
    ps_pt: Vec<u8>,
    depth_psos: [Option<DepthPsos>; 2],
    exp_rs: ID3D12RootSignature,
    pso_exp: ID3D12PipelineState,
    bloom_rs: ID3D12RootSignature,
    pso_bloom_pre: ID3D12PipelineState,
    pso_bloom_down: ID3D12PipelineState,
    pso_bloom_up: ID3D12PipelineState,
    comp_rs: ID3D12RootSignature,
    pso_comp: ID3D12PipelineState,
    desc_heap: ID3D12DescriptorHeap,
    static_srvs: StaticSrvHeap,
    rtv_heap: ID3D12DescriptorHeap,
    dsv_heap: ID3D12DescriptorHeap,
    desc_cpu_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    desc_gpu_start: D3D12_GPU_DESCRIPTOR_HANDLE,
    desc_stride: u32,
    desc_cursor: u32,
    bloom_fmt: DXGI_FORMAT,
    cb_ring: UploadRing,
    pt_vb_ring: UploadRing,
    identity_bones: ID3D12Resource,
    identity_bones_gpu: u64,
    white_tex: GpuTex,
    black_tex: GpuTex,
    zero_r8: ID3D12Resource,
    targets: Option<Targets>,
    mesh_cache: HashMap<String, Option<GpuMesh>>,
    tex_cache: HashMap<(PathBuf, u8), Option<GpuTex>>,
    spec_cache: HashMap<(PathBuf, Option<PathBuf>, bool, Option<String>), (Option<GpuTex>, SpecPacking)>,
    fx_cache: HashMap<String, Option<(GpuTex, u32)>>,
    mask_cache: HashMap<String, Option<GpuTex>>,
    mask_path_cache: HashMap<String, HashMap<String, Option<String>>>,
    anim_w: Box<[M4; MAX_BONES]>,
    inst_data: Vec<InstDrawData>,
    opaque_draws: Vec<DrawCmd>,
    trans_draws: Vec<DrawCmd>,
    inst_bones_gpu: Vec<Option<u64>>,
    pt_batch_verts: Vec<PtVert>,
    cache_gen: u32,
    frame_seq: u64,
}

// SAFETY: D3D12 objects are free-threaded and `GpuState` is serialized by `STATE`.
unsafe impl Send for GpuState {}

static STATE: Mutex<Option<GpuState>> = Mutex::new(None);
static GPU_FAILED: AtomicBool = AtomicBool::new(false);

fn static_sampler(
    shader_register: u32,
    filter: D3D12_FILTER,
    address: D3D12_TEXTURE_ADDRESS_MODE,
    max_aniso: u32,
    visibility: D3D12_SHADER_VISIBILITY,
) -> D3D12_STATIC_SAMPLER_DESC {
    D3D12_STATIC_SAMPLER_DESC {
        Filter: filter,
        AddressU: address,
        AddressV: address,
        AddressW: address,
        MipLODBias: 0.0,
        MaxAnisotropy: max_aniso,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
        ShaderRegister: shader_register,
        RegisterSpace: 0,
        ShaderVisibility: visibility,
    }
}

fn root_param_srv_table(base_register: u32, count: u32) -> (D3D12_DESCRIPTOR_RANGE, D3D12_ROOT_PARAMETER) {
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: count,
        BaseShaderRegister: base_register,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let param = D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: std::ptr::null() },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    (range, param)
}

fn root_param_uav_table(base_register: u32, count: u32) -> (D3D12_DESCRIPTOR_RANGE, D3D12_ROOT_PARAMETER) {
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
        NumDescriptors: count,
        BaseShaderRegister: base_register,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let param = D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: std::ptr::null() },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    (range, param)
}

fn serialize_root_sig(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> Option<ID3D12RootSignature> {
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: if params.is_empty() { std::ptr::null() } else { params.as_ptr() },
        NumStaticSamplers: samplers.len() as u32,
        pStaticSamplers: if samplers.is_empty() { std::ptr::null() } else { samplers.as_ptr() },
        Flags: flags,
    };
    // SAFETY: `params` and `samplers` live across serialization; blob bytes are consumed immediately.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut errs: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut errs)) {
            if let Some(errs) = errs {
                let txt = std::slice::from_raw_parts(errs.GetBufferPointer().cast::<u8>(), errs.GetBufferSize());
                tracing::warn!(err = ?e, "worldprops root sig serialize failed: {}", String::from_utf8_lossy(txt));
            } else {
                tracing::warn!(err = ?e, "worldprops root sig serialize failed (no error blob)");
            }
            return None;
        }
        let blob = blob?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        match device.CreateRootSignature(0, bytes) {
            Ok(rs) => Some(rs),
            Err(e) => {
                tracing::warn!(err = ?e, "worldprops CreateRootSignature failed");
                None
            }
        }
    }
}

fn blend_opaque() -> D3D12_RENDER_TARGET_BLEND_DESC {
    D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: false.into(),
        LogicOpEnable: false.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_ZERO,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_ZERO,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    }
}

fn blend_premul() -> D3D12_RENDER_TARGET_BLEND_DESC {
    D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        LogicOpEnable: false.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    }
}

fn blend_add() -> D3D12_RENDER_TARGET_BLEND_DESC {
    D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        LogicOpEnable: false.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_ONE,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ZERO,
        DestBlendAlpha: D3D12_BLEND_ONE,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    }
}

fn make_gfx_pso(
    device: &ID3D12Device,
    rs: &ID3D12RootSignature,
    vs: &[u8],
    ps: &[u8],
    layout: &[D3D12_INPUT_ELEMENT_DESC],
    rt_blend: D3D12_RENDER_TARGET_BLEND_DESC,
    cull: D3D12_CULL_MODE,
    depth_write: bool,
    depth_inverted: bool,
) -> Option<ID3D12PipelineState> {
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = rt_blend;
    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
        VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
        PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
        BlendState: blend,
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: cull,
            FrontCounterClockwise: false.into(),
            DepthClipEnable: true.into(),
            ..Default::default()
        },
        DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
            DepthEnable: true.into(),
            DepthWriteMask: if depth_write { D3D12_DEPTH_WRITE_MASK_ALL } else { D3D12_DEPTH_WRITE_MASK_ZERO },
            DepthFunc: if depth_inverted {
                D3D12_COMPARISON_FUNC_GREATER_EQUAL
            } else {
                D3D12_COMPARISON_FUNC_LESS_EQUAL
            },
            StencilEnable: false.into(),
            ..Default::default()
        },
        InputLayout: D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: layout.as_ptr(), NumElements: layout.len() as u32 },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        RTVFormats: [
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            DXGI_FORMAT_UNKNOWN,
            DXGI_FORMAT_UNKNOWN,
            DXGI_FORMAT_UNKNOWN,
            DXGI_FORMAT_UNKNOWN,
            DXGI_FORMAT_UNKNOWN,
            DXGI_FORMAT_UNKNOWN,
            DXGI_FORMAT_UNKNOWN,
        ],
        DSVFormat: DXGI_FORMAT_D32_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    // SAFETY: bytecode, layout, and root signature remain live through pipeline creation.
    let res = unsafe { device.CreateGraphicsPipelineState(&desc) };
    // SAFETY: release the ManuallyDrop clone placed in `desc.pRootSignature`.
    unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
    match res {
        Ok(pso) => Some(pso),
        Err(e) => {
            tracing::warn!(err = ?e, "worldprops graphics PSO failed");
            None
        }
    }
}

fn make_cs_pso(device: &ID3D12Device, rs: &ID3D12RootSignature, cs: &[u8]) -> Option<ID3D12PipelineState> {
    let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr().cast(), BytecodeLength: cs.len() },
        ..Default::default()
    };
    // SAFETY: bytecode and root signature remain live through pipeline creation.
    let res = unsafe { device.CreateComputePipelineState(&desc) };
    // SAFETY: release the ManuallyDrop clone placed in `desc.pRootSignature`.
    unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
    match res {
        Ok(pso) => Some(pso),
        Err(e) => {
            tracing::warn!(err = ?e, "worldprops compute PSO failed");
            None
        }
    }
}

fn make_tex2d(
    device: &ID3D12Device,
    w: u32,
    h: u32,
    fmt: DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    init_state: D3D12_RESOURCE_STATES,
    clear: Option<D3D12_CLEAR_VALUE>,
) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(w.max(1)),
        Height: h.max(1),
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: default-heap 2D texture creation.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, init_state, clear.as_ref().map(|c| c as *const _), &mut res)
            .ok()?;
    }
    res
}

fn depth_srv_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt {
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_UNORM => DXGI_FORMAT_R16_UNORM,
        other => other,
    }
}

fn fits_srv_tex2d(desc: &D3D12_RESOURCE_DESC, render: [u32; 2]) -> bool {
    desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.SampleDesc.Count == 1
        && !desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
        && render[0] > 0
        && render[1] > 0
        && render[0] <= MAX_RENDER_DIM
        && render[1] <= MAX_RENDER_DIM
        && desc.Width >= u64::from(render[0])
        && desc.Height >= render[1]
}

fn reactive_srv_format(desc: &D3D12_RESOURCE_DESC, render: [u32; 2]) -> Option<DXGI_FORMAT> {
    if !fits_srv_tex2d(desc, render) {
        return None;
    }
    match desc.Format {
        DXGI_FORMAT_R8_TYPELESS | DXGI_FORMAT_R8_UNORM => Some(DXGI_FORMAT_R8_UNORM),
        DXGI_FORMAT_R16_UNORM | DXGI_FORMAT_R16_FLOAT | DXGI_FORMAT_R32_FLOAT => Some(desc.Format),
        _ => None,
    }
}

fn concrete_srv_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt {
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R16_TYPELESS => DXGI_FORMAT_R16_FLOAT,
        DXGI_FORMAT_R8_TYPELESS => DXGI_FORMAT_R8_UNORM,
        other => other,
    }
}

fn concrete_uav_color_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt {
        DXGI_FORMAT_R16G16B16A16_FLOAT
        | DXGI_FORMAT_R11G11B10_FLOAT
        | DXGI_FORMAT_R10G10B10A2_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_R32G32B32A32_FLOAT => fmt,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        _ => DXGI_FORMAT_R16G16B16A16_FLOAT,
    }
}

fn compile_stage(src: &str, entry: windows::core::PCSTR, target: windows::core::PCSTR, label: &'static str) -> Option<Vec<u8>> {
    match crate::host::compile(src, entry, target) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            tracing::warn!(stage = label, err = ?e, "worldprops shader compile failed");
            None
        }
    }
}

fn mesh_input_layout() -> [D3D12_INPUT_ELEMENT_DESC; 7] {
    [
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("POSITION"),
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("NORMAL"),
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            AlignedByteOffset: 12,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("TEXCOORD"),
            Format: DXGI_FORMAT_R32G32_FLOAT,
            AlignedByteOffset: 24,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("TANGENT"),
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            AlignedByteOffset: 32,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("BLENDINDICES"),
            Format: DXGI_FORMAT_R16G16B16A16_UINT,
            AlignedByteOffset: 48,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("BLENDWEIGHT"),
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            AlignedByteOffset: 56,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("COLOR"),
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            AlignedByteOffset: 60,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
    ]
}

fn pt_input_layout() -> [D3D12_INPUT_ELEMENT_DESC; 5] {
    [
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("POSITION"),
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("TEXCOORD"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            AlignedByteOffset: 12,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("TEXCOORD"),
            SemanticIndex: 1,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            AlignedByteOffset: 20,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("COLOR"),
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            AlignedByteOffset: 28,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: s!("TEXCOORD"),
            SemanticIndex: 2,
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            AlignedByteOffset: 44,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            ..Default::default()
        },
    ]
}

fn build_depth_psos(
    device: &ID3D12Device,
    mesh_rs: &ID3D12RootSignature,
    pt_rs: &ID3D12RootSignature,
    vs_mesh: &[u8],
    ps_mesh: &[u8],
    vs_pt: &[u8],
    ps_pt: &[u8],
    depth_inverted: bool,
) -> Option<DepthPsos> {
    std::thread::scope(|sc| {
        let j0 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_opaque(), D3D12_CULL_MODE_NONE, true, depth_inverted));
        let j1 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_opaque(), D3D12_CULL_MODE_BACK, true, depth_inverted));
        let j2 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_opaque(), D3D12_CULL_MODE_FRONT, true, depth_inverted));
        let j3 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_premul(), D3D12_CULL_MODE_NONE, false, depth_inverted));
        let j4 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_premul(), D3D12_CULL_MODE_BACK, false, depth_inverted));
        let j5 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_premul(), D3D12_CULL_MODE_FRONT, false, depth_inverted));
        let j6 = sc.spawn(|| make_gfx_pso(device, mesh_rs, vs_mesh, ps_mesh, &mesh_input_layout(), blend_add(), D3D12_CULL_MODE_NONE, false, depth_inverted));
        let j7 = sc.spawn(|| make_gfx_pso(device, pt_rs, vs_pt, ps_pt, &pt_input_layout(), blend_add(), D3D12_CULL_MODE_NONE, false, depth_inverted));
        let j8 = sc.spawn(|| make_gfx_pso(device, pt_rs, vs_pt, ps_pt, &pt_input_layout(), blend_premul(), D3D12_CULL_MODE_NONE, false, depth_inverted));
        Some(DepthPsos {
            mesh_opaque_none: j0.join().ok().flatten()?,
            mesh_opaque_back: j1.join().ok().flatten()?,
            mesh_opaque_front: j2.join().ok().flatten()?,
            mesh_premul_none: j3.join().ok().flatten()?,
            mesh_premul_back: j4.join().ok().flatten()?,
            mesh_premul_front: j5.join().ok().flatten()?,
            mesh_add: j6.join().ok().flatten()?,
            pt_add: j7.join().ok().flatten()?,
            pt_premul: j8.join().ok().flatten()?,
        })
    })
}

fn ensure_depth_psos(state: &mut GpuState, depth_inverted: bool) -> bool {
    let slot = usize::from(depth_inverted);
    if state.depth_psos[slot].is_some() {
        return true;
    }
    let Some(built) = build_depth_psos(
        &state.device,
        &state.mesh_rs,
        &state.pt_rs,
        &state.vs_mesh,
        &state.ps_mesh,
        &state.vs_pt,
        &state.ps_pt,
        depth_inverted,
    ) else {
        return false;
    };
    state.depth_psos[slot] = Some(built);
    true
}

fn pick_bloom_format(device: &ID3D12Device) -> DXGI_FORMAT {
    let mut info = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: DXGI_FORMAT_R11G11B10_FLOAT,
        ..Default::default()
    };
    // SAFETY: valid device and stack-allocated format-support struct.
    let ok = unsafe {
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_FORMAT_SUPPORT,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_FORMAT_SUPPORT>() as u32,
            )
            .is_ok()
    };
    let req1 = D3D12_FORMAT_SUPPORT1_TEXTURE2D
        | D3D12_FORMAT_SUPPORT1_SHADER_SAMPLE
        | windows::Win32::Graphics::Direct3D12::D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW;
    let req2 = D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE;
    if ok && (info.Support1 & req1) == req1 && (info.Support2 & req2) == req2 {
        DXGI_FORMAT_R11G11B10_FLOAT
    } else {
        DXGI_FORMAT_R16G16B16A16_FLOAT
    }
}

fn compile_pipelines(device: &ID3D12Device, depth_inverted: bool, background: bool) -> Option<CompiledPipelines> {
    let (vs_mesh, ps_mesh, vs_pt, ps_pt, cs_exp, cs_bpre, cs_bdown, cs_bup, cs_comp) =
        std::thread::scope(|sc| {
            let j_vsm = sc.spawn(|| { set_bg_priority(background); compile_stage(MESH_HLSL, s!("vs_main"), s!("vs_5_0"), "mesh_vs") });
            let j_psm = sc.spawn(|| { set_bg_priority(background); compile_stage(MESH_HLSL, s!("ps_main"), s!("ps_5_0"), "mesh_ps") });
            let j_vsp = sc.spawn(|| { set_bg_priority(background); compile_stage(PARTICLE_HLSL, s!("vs_main"), s!("vs_5_0"), "particle_vs") });
            let j_psp = sc.spawn(|| { set_bg_priority(background); compile_stage(PARTICLE_HLSL, s!("ps_main"), s!("ps_5_0"), "particle_ps") });
            let j_exp = sc.spawn(|| { set_bg_priority(background); compile_stage(EXPOSURE_HLSL, s!("main"), s!("cs_5_0"), "exposure_cs") });
            let j_bpr = sc.spawn(|| { set_bg_priority(background); compile_stage(BLOOM_PREFILTER_HLSL, s!("main"), s!("cs_5_0"), "bloom_prefilter_cs") });
            let j_bdn = sc.spawn(|| { set_bg_priority(background); compile_stage(BLOOM_DOWN_HLSL, s!("main"), s!("cs_5_0"), "bloom_down_cs") });
            let j_bup = sc.spawn(|| { set_bg_priority(background); compile_stage(BLOOM_UP_HLSL, s!("main"), s!("cs_5_0"), "bloom_up_cs") });
            let j_cmp = sc.spawn(|| { set_bg_priority(background); compile_stage(COMPOSITE_HLSL, s!("main"), s!("cs_5_0"), "composite_cs") });
            (
                j_vsm.join().ok().flatten(),
                j_psm.join().ok().flatten(),
                j_vsp.join().ok().flatten(),
                j_psp.join().ok().flatten(),
                j_exp.join().ok().flatten(),
                j_bpr.join().ok().flatten(),
                j_bdn.join().ok().flatten(),
                j_bup.join().ok().flatten(),
                j_cmp.join().ok().flatten(),
            )
        });
    let (vs_mesh, ps_mesh, vs_pt, ps_pt, cs_exp, cs_bpre, cs_bdown, cs_bup, cs_comp) =
        (vs_mesh?, ps_mesh?, vs_pt?, ps_pt?, cs_exp?, cs_bpre?, cs_bdown?, cs_bup?, cs_comp?);

    let (mesh_srv_r, mut mesh_srv_p) = root_param_srv_table(0, 7);
    mesh_srv_p.Anonymous.DescriptorTable.pDescriptorRanges = &mesh_srv_r;
    let mesh_params = [
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, 0),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, 1),
        mesh_srv_p,
    ];
    let mesh_samps = [
        static_sampler(0, D3D12_FILTER_ANISOTROPIC, D3D12_TEXTURE_ADDRESS_MODE_WRAP, 8, D3D12_SHADER_VISIBILITY_PIXEL),
        static_sampler(1, D3D12_FILTER_MIN_MAG_MIP_LINEAR, D3D12_TEXTURE_ADDRESS_MODE_CLAMP, 1, D3D12_SHADER_VISIBILITY_PIXEL),
    ];
    let mesh_rs = serialize_root_sig(device, &mesh_params, &mesh_samps, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT)?;

    let (pt_srv_r, mut pt_srv_p) = root_param_srv_table(0, 3);
    pt_srv_p.Anonymous.DescriptorTable.pDescriptorRanges = &pt_srv_r;
    let pt_params = [crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, 0), pt_srv_p];
    let pt_samps = [
        static_sampler(0, D3D12_FILTER_MIN_MAG_MIP_LINEAR, D3D12_TEXTURE_ADDRESS_MODE_CLAMP, 1, D3D12_SHADER_VISIBILITY_PIXEL),
        static_sampler(1, D3D12_FILTER_MIN_MAG_MIP_LINEAR, D3D12_TEXTURE_ADDRESS_MODE_WRAP, 1, D3D12_SHADER_VISIBILITY_PIXEL),
    ];
    let pt_rs = serialize_root_sig(device, &pt_params, &pt_samps, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT)?;

    let (exp_srv_r, mut exp_srv_p) = root_param_srv_table(0, 2);
    exp_srv_p.Anonymous.DescriptorTable.pDescriptorRanges = &exp_srv_r;
    let (exp_uav_r, mut exp_uav_p) = root_param_uav_table(0, 1);
    exp_uav_p.Anonymous.DescriptorTable.pDescriptorRanges = &exp_uav_r;
    let exp_params = [crate::host::root_param_constants(0, 8), exp_srv_p, exp_uav_p];
    let exp_rs = serialize_root_sig(device, &exp_params, &[], D3D12_ROOT_SIGNATURE_FLAG_NONE)?;

    let (bl_srv_r, mut bl_srv_p) = root_param_srv_table(0, 2);
    bl_srv_p.Anonymous.DescriptorTable.pDescriptorRanges = &bl_srv_r;
    let (bl_uav_r, mut bl_uav_p) = root_param_uav_table(0, 1);
    bl_uav_p.Anonymous.DescriptorTable.pDescriptorRanges = &bl_uav_r;
    let bl_params = [crate::host::root_param_constants(0, 8), bl_srv_p, bl_uav_p];
    let bl_samps = [static_sampler(0, D3D12_FILTER_MIN_MAG_MIP_LINEAR, D3D12_TEXTURE_ADDRESS_MODE_CLAMP, 1, D3D12_SHADER_VISIBILITY_ALL)];
    let bloom_rs = serialize_root_sig(device, &bl_params, &bl_samps, D3D12_ROOT_SIGNATURE_FLAG_NONE)?;

    let (cp_srv_r, mut cp_srv_p) = root_param_srv_table(0, 5);
    cp_srv_p.Anonymous.DescriptorTable.pDescriptorRanges = &cp_srv_r;
    let (cp_uav_r, mut cp_uav_p) = root_param_uav_table(0, 2);
    cp_uav_p.Anonymous.DescriptorTable.pDescriptorRanges = &cp_uav_r;
    let cp_params = [crate::host::root_param_constants(0, 8), cp_srv_p, cp_uav_p];
    let comp_rs = serialize_root_sig(device, &cp_params, &bl_samps, D3D12_ROOT_SIGNATURE_FLAG_NONE)?;

    // Parallelize PSO creation and build only the active depth polarity at startup
    // (the opposite polarity compiles lazily on demand if ever needed).
    let (active_psos, pso_exp, pso_bloom_pre, pso_bloom_down, pso_bloom_up, pso_comp) =
        std::thread::scope(|sc| {
            let j_dp = sc.spawn(|| {
                set_bg_priority(background);
                build_depth_psos(device, &mesh_rs, &pt_rs, &vs_mesh, &ps_mesh, &vs_pt, &ps_pt, depth_inverted)
            });
            let j_exp = sc.spawn(|| {
                set_bg_priority(background);
                make_cs_pso(device, &exp_rs, &cs_exp)
            });
            let j_bpr = sc.spawn(|| {
                set_bg_priority(background);
                make_cs_pso(device, &bloom_rs, &cs_bpre)
            });
            let j_bdn = sc.spawn(|| {
                set_bg_priority(background);
                make_cs_pso(device, &bloom_rs, &cs_bdown)
            });
            let j_bup = sc.spawn(|| {
                set_bg_priority(background);
                make_cs_pso(device, &bloom_rs, &cs_bup)
            });
            let j_cmp = sc.spawn(|| {
                set_bg_priority(background);
                make_cs_pso(device, &comp_rs, &cs_comp)
            });
            (
                j_dp.join().ok().flatten(),
                j_exp.join().ok().flatten(),
                j_bpr.join().ok().flatten(),
                j_bdn.join().ok().flatten(),
                j_bup.join().ok().flatten(),
                j_cmp.join().ok().flatten(),
            )
        });
    let (active_psos, pso_exp, pso_bloom_pre, pso_bloom_down, pso_bloom_up, pso_comp) =
        (active_psos?, pso_exp?, pso_bloom_pre?, pso_bloom_down?, pso_bloom_up?, pso_comp?);
    let mut depth_psos: [Option<DepthPsos>; 2] = [None, None];
    depth_psos[usize::from(depth_inverted)] = Some(active_psos);
    let bloom_fmt = pick_bloom_format(device);

    Some(CompiledPipelines {
        mesh_rs,
        pt_rs,
        vs_mesh,
        ps_mesh,
        vs_pt,
        ps_pt,
        depth_psos,
        exp_rs,
        pso_exp,
        bloom_rs,
        pso_bloom_pre,
        pso_bloom_down,
        pso_bloom_up,
        comp_rs,
        pso_comp,
        bloom_fmt,
    })
}

/// Pre-compiles worldprops FXC shaders, root signatures, and reverse-Z D3D12 PSOs
/// on a low-priority background thread once startup pipeline loading finishes,
/// eliminating the ~1-2 s cold-compile freeze on the first in-world emote/VFX.
/// Upload rings and scratch targets stay unallocated until worldprops actually renders.
pub(crate) fn prewarm_async() {
    if !enabled() || GPU_FAILED.load(Relaxed) {
        return;
    }
    if PREWARM_STARTED.compare_exchange(false, true, AcqRel, Relaxed).is_err() {
        return;
    }
    let Some(host) = crate::host::host() else {
        PREWARM_STARTED.store(false, Release);
        return;
    };
    let device = host.device.clone();
    let device_ptr = device.as_raw() as usize;
    {
        let mut guard = PREWARM.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*guard, PrewarmState::Idle) {
            return;
        }
        *guard = PrewarmState::InProgress(device_ptr);
    }
    let spawned = std::thread::Builder::new()
        .name("victory-wp-warm".into())
        .spawn(move || {
            set_bg_priority(true);
            let t0 = std::time::Instant::now();
            let built = compile_pipelines(&device, true, true);
            let ok = built.is_some();
            {
                let mut guard = PREWARM.lock().unwrap_or_else(|e| e.into_inner());
                *guard = PrewarmState::Ready { device_ptr, built };
            }
            PREWARM_DONE.notify_all();
            tracing::info!(
                elapsed_ms = t0.elapsed().as_millis() as u64,
                ok,
                "worldprops: shaders and pipelines prewarmed asynchronously"
            );
        });
    if let Err(e) = spawned {
        {
            let mut guard = PREWARM.lock().unwrap_or_else(|e| e.into_inner());
            *guard = PrewarmState::Idle;
        }
        PREWARM_DONE.notify_all();
        PREWARM_STARTED.store(false, Release);
        tracing::warn!(error = %e, "worldprops: failed to spawn async prewarm thread");
    }
}

fn init_gpu(device: &ID3D12Device, list: &HostList, depth_inverted: bool) -> Option<GpuState> {
    let device_ptr = device.as_raw() as usize;
    let CompiledPipelines {
        mesh_rs,
        pt_rs,
        vs_mesh,
        ps_mesh,
        vs_pt,
        ps_pt,
        mut depth_psos,
        exp_rs,
        pso_exp,
        bloom_rs,
        pso_bloom_pre,
        pso_bloom_down,
        pso_bloom_up,
        comp_rs,
        pso_comp,
        bloom_fmt,
    } = take_or_build_with(&PREWARM, &PREWARM_DONE, device_ptr, || {
        compile_pipelines(device, depth_inverted, false)
    })?;
    let slot = usize::from(depth_inverted);
    if depth_psos[slot].is_none() {
        depth_psos[slot] = Some(build_depth_psos(
            device, &mesh_rs, &pt_rs, &vs_mesh, &ps_mesh, &vs_pt, &ps_pt, depth_inverted,
        )?);
    }

    let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: DESCRIPTOR_RING,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        NodeMask: 0,
    };
    // SAFETY: shader-visible descriptor heap creation and start-handle query.
    let (desc_heap, rtv_heap, dsv_heap, desc_cpu_start, desc_gpu_start, desc_stride) = unsafe {
        let h: ID3D12DescriptorHeap = match device.CreateDescriptorHeap(&heap_desc) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(err = ?e, "worldprops: CBV/SRV/UAV descriptor heap creation failed");
                return None;
            }
        };
        let rtv_h: ID3D12DescriptorHeap = match device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 1,
            ..Default::default()
        }) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(err = ?e, "worldprops: RTV descriptor heap creation failed");
                return None;
            }
        };
        let dsv_h: ID3D12DescriptorHeap = match device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
            NumDescriptors: 1,
            ..Default::default()
        }) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(err = ?e, "worldprops: DSV descriptor heap creation failed");
                return None;
            }
        };
        let cs = h.GetCPUDescriptorHandleForHeapStart();
        let gs = h.GetGPUDescriptorHandleForHeapStart();
        let st = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        (h, rtv_h, dsv_h, cs, gs, st)
    };

    let (cb_ring, pt_vb_ring) = match (UploadRing::new(device, 16 * 1024 * 1024), UploadRing::new(device, 2 * 1024 * 1024)) {
        (Some(cb), Some(pt)) => (cb, pt),
        _ => {
            tracing::warn!("worldprops: failed to allocate upload rings");
            return None;
        }
    };
    let identity_bones_bytes = std::mem::size_of::<[M4; MAX_BONES]>();
    let Some((identity_bones, identity_bones_gpu)) = (|| -> Option<(ID3D12Resource, u64)> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: identity_bones_bytes as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: immutable upload buffer populated once with identity bone matrices and unmapped.
        unsafe {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut res)
                .ok()?;
            let res = res?;
            let mut p = std::ptr::null_mut();
            let empty_read = D3D12_RANGE { Begin: 0, End: 0 };
            res.Map(0, Some(&empty_read), Some(&mut p)).ok()?;
            let dst = p.cast::<M4>();
            let id = m4_identity();
            for i in 0..MAX_BONES {
                std::ptr::write(dst.add(i), id);
            }
            res.Unmap(0, None);
            let gpu = res.GetGPUVirtualAddress();
            Some((res, gpu))
        }
    })() else {
        tracing::warn!("worldprops: failed to allocate static identity bones buffer");
        return None;
    };

    let Some(static_srvs) = StaticSrvHeap::new(device, desc_stride) else {
        tracing::warn!("worldprops: static CPU SRV heap creation failed");
        return None;
    };

    let white_img = DecodedImage { width: 1, height: 1, rgba: vec![255, 255, 255, 255] };
    let black_img = DecodedImage { width: 1, height: 1, rgba: vec![0, 0, 0, 255] };
    let Some((mut white_tex, _wu)) = upload_texture(device, list, &white_img, TexKind::LinearData) else {
        tracing::warn!("worldprops: failed to upload white fallback texture");
        return None;
    };
    let Some((mut black_tex, _bu)) = upload_texture(device, list, &black_img, TexKind::LinearData) else {
        tracing::warn!("worldprops: failed to upload black fallback texture");
        return None;
    };
    let white_cpu = static_srvs.slot(STATIC_SRV_WHITE);
    write_srv(device, white_cpu, &white_tex.res, white_tex.srv_format, white_tex.mip_levels);
    white_tex.cpu_srv = Some(white_cpu);
    let black_cpu = static_srvs.slot(STATIC_SRV_BLACK);
    write_srv(device, black_cpu, &black_tex.res, black_tex.srv_format, black_tex.mip_levels);
    black_tex.cpu_srv = Some(black_cpu);
    let Some(zero_r8) = make_tex2d(device, 1, 1, DXGI_FORMAT_R8_UNORM, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, None) else {
        tracing::warn!("worldprops: failed to create zero_r8 fallback texture");
        return None;
    };
    // Transition `zero_r8` out of COMMON so compute SRV bindings match its layout.
    list.note_gpu_work();
    list.flush_pending_barriers();
    crate::barriers::record_textures(
        &list.list,
        &[whole_texture(
            &zero_r8,
            [SYNC_ALL, SYNC_COMPUTE_SHADING],
            [ACCESS_COMMON, ACCESS_SHADER_RESOURCE],
            [LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE],
        )],
    );
    list.keep(&zero_r8);

    Some(GpuState {
        device: device.clone(),
        mesh_rs,
        pt_rs,
        vs_mesh,
        ps_mesh,
        vs_pt,
        ps_pt,
        depth_psos,
        exp_rs,
        pso_exp,
        bloom_rs,
        pso_bloom_pre,
        pso_bloom_down,
        pso_bloom_up,
        comp_rs,
        pso_comp,
        desc_heap,
        static_srvs,
        rtv_heap,
        dsv_heap,
        desc_cpu_start,
        desc_gpu_start,
        desc_stride,
        desc_cursor: 0,
        bloom_fmt,
        cb_ring,
        pt_vb_ring,
        identity_bones,
        identity_bones_gpu,
        white_tex,
        black_tex,
        zero_r8,
        targets: None,
        mesh_cache: HashMap::new(),
        tex_cache: HashMap::new(),
        spec_cache: HashMap::new(),
        fx_cache: HashMap::new(),
        mask_cache: HashMap::new(),
        mask_path_cache: HashMap::new(),
        anim_w: Box::new([m4_identity(); MAX_BONES]),
        inst_data: Vec::new(),
        opaque_draws: Vec::new(),
        trans_draws: Vec::new(),
        inst_bones_gpu: Vec::new(),
        pt_batch_verts: Vec::with_capacity(256),
        cache_gen: 0,
        frame_seq: 0,
    })
}

fn ensure_targets(state: &mut GpuState, w: u32, h: u32, color_fmt: DXGI_FORMAT) -> bool {
    let w = w.max(1);
    let h = h.max(1);
    let uav_fmt = concrete_uav_color_format(color_fmt);
    if let Some(t) = state.targets.as_ref()
        && t.w == w
        && t.h == h
        && t.color_fmt == uav_fmt
    {
        return true;
    }
    let props_clear = D3D12_CLEAR_VALUE {
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0, 0.0, 0.0, 0.0] },
    };
    let Some(props) = make_tex2d(
        &state.device,
        w,
        h,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COMMON,
        Some(props_clear),
    ) else {
        return false;
    };
    // Omit optimized clear value so clearing to 0.0 (reverse-Z) or 1.0 (normal-Z) never warns.
    let Some(depth) = make_tex2d(
        &state.device,
        w,
        h,
        DXGI_FORMAT_D32_FLOAT,
        D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
        D3D12_RESOURCE_STATE_COMMON,
        None,
    ) else {
        return false;
    };
    let Some(out_color) = make_tex2d(
        &state.device,
        w,
        h,
        uav_fmt,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
        None,
    ) else {
        return false;
    };
    let Some(out_reactive) = make_tex2d(
        &state.device,
        w,
        h,
        DXGI_FORMAT_R8_UNORM,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
        None,
    ) else {
        return false;
    };
    let Some(exp0) = make_tex2d(
        &state.device,
        1,
        1,
        DXGI_FORMAT_R32G32B32A32_FLOAT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
        None,
    ) else {
        return false;
    };
    let Some(exp1) = make_tex2d(
        &state.device,
        1,
        1,
        DXGI_FORMAT_R32G32B32A32_FLOAT,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
        None,
    ) else {
        return false;
    };
    let mut bloom_dims = [(1u32, 1u32); BLOOM_MIPS];
    let mut bw = (w / 2).max(1);
    let mut bh = (h / 2).max(1);
    for d in &mut bloom_dims {
        *d = (bw, bh);
        bw = (bw / 2).max(1);
        bh = (bh / 2).max(1);
    }
    let bloom_fmt = state.bloom_fmt;
    let make_b = |mw: u32, mh: u32| {
        make_tex2d(
            &state.device,
            mw,
            mh,
            bloom_fmt,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
            None,
        )
    };
    let (Some(bd0), Some(bd1), Some(bd2), Some(bd3)) = (
        make_b(bloom_dims[0].0, bloom_dims[0].1),
        make_b(bloom_dims[1].0, bloom_dims[1].1),
        make_b(bloom_dims[2].0, bloom_dims[2].1),
        make_b(bloom_dims[3].0, bloom_dims[3].1),
    ) else {
        return false;
    };
    let (Some(bu0), Some(bu1), Some(bu2)) = (
        make_b(bloom_dims[0].0, bloom_dims[0].1),
        make_b(bloom_dims[1].0, bloom_dims[1].1),
        make_b(bloom_dims[2].0, bloom_dims[2].1),
    ) else {
        return false;
    };
    // SAFETY: live RTV/DSV heaps and newly created render/depth targets.
    unsafe {
        let rtv_h = state.rtv_heap.GetCPUDescriptorHandleForHeapStart();
        let dsv_h = state.dsv_heap.GetCPUDescriptorHandleForHeapStart();
        state.device.CreateRenderTargetView(&props, None, rtv_h);
        state.device.CreateDepthStencilView(&depth, None, dsv_h);
    }
    if let Some(old) = state.targets.replace(Targets {
        w,
        h,
        color_fmt: uav_fmt,
        bloom_fmt,
        props,
        depth,
        out_color,
        out_reactive,
        exp: [exp0, exp1],
        exp_idx: 0,
        exp_valid: false,
        bloom_down: [bd0, bd1, bd2, bd3],
        bloom_up: [bu0, bu1, bu2],
        bloom_dims,
        out_valid: false,
        scratch_primed: false,
        bloom_primed: false,
    }) {
        crate::host::retire(old);
    }
    true
}

fn alloc_desc_block_parts(
    cursor: &mut u32,
    cpu_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    gpu_start: D3D12_GPU_DESCRIPTOR_HANDLE,
    stride: u32,
    count: u32,
) -> Option<(D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_GPU_DESCRIPTOR_HANDLE)> {
    if count == 0 || count > DESCRIPTOR_RING {
        return None;
    }
    let idx = match cursor.checked_add(count) {
        Some(end) if end <= DESCRIPTOR_RING => {
            let start = *cursor;
            *cursor = end;
            start
        }
        _ => {
            *cursor = count;
            0
        }
    };
    let off = (idx as usize) * (stride as usize);
    Some((
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_start.ptr + off },
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu_start.ptr + off as u64 },
    ))
}

#[inline]
fn copy_desc(device: &ID3D12Device, dst: D3D12_CPU_DESCRIPTOR_HANDLE, src: D3D12_CPU_DESCRIPTOR_HANDLE) {
    // SAFETY: `src` is a valid descriptor in `StaticSrvHeap` (non-shader-visible) and `dst` is in `desc_heap`.
    unsafe {
        device.CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    }
}

#[inline]
fn copy_or_write_tex_srv(device: &ID3D12Device, dst: D3D12_CPU_DESCRIPTOR_HANDLE, tex: &GpuTex) {
    if let Some(src) = tex.cpu_srv {
        copy_desc(device, dst, src);
    } else {
        write_srv(device, dst, &tex.res, tex.srv_format, tex.mip_levels);
    }
}

fn write_srv(device: &ID3D12Device, cpu: D3D12_CPU_DESCRIPTOR_HANDLE, res: &ID3D12Resource, fmt: DXGI_FORMAT, mips: u32) {
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: fmt,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV { MipLevels: mips.max(1), ..Default::default() },
        },
    };
    // SAFETY: valid live resource and CPU handle inside `desc_heap`.
    unsafe { device.CreateShaderResourceView(res, Some(&desc), cpu) };
}

fn write_uav(device: &ID3D12Device, cpu: D3D12_CPU_DESCRIPTOR_HANDLE, res: &ID3D12Resource, fmt: DXGI_FORMAT) {
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: fmt,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
    };
    // SAFETY: valid live UAV-capable resource and CPU handle inside `desc_heap`.
    unsafe { device.CreateUnorderedAccessView(res, None, Some(&desc), cpu) };
}

fn detect_sprite_mode(path: &str, tex: &GpuTex) -> u32 {
    let low = path.to_ascii_lowercase();
    if low.contains("rg_mask") {
        return 3;
    }
    if tex.has_alpha { 1 } else { 2 }
}

fn push_quad(verts: &mut Vec<PtVert>, c0: [f32; 3], c1: [f32; 3], c2: [f32; 3], c3: [f32; 3], uv0: [f32; 4], uv1: [f32; 4], col: [f32; 4], extra: [f32; 4]) {
    let v = |p, a, b| PtVert { pos: p, uv0: a, uv1: b, col, extra };
    verts.push(v(c0, [uv0[0], uv0[1]], [uv1[0], uv1[1]]));
    verts.push(v(c1, [uv0[2], uv0[1]], [uv1[2], uv1[1]]));
    verts.push(v(c2, [uv0[2], uv0[3]], [uv1[2], uv1[3]]));
    verts.push(v(c0, [uv0[0], uv0[1]], [uv1[0], uv1[1]]));
    verts.push(v(c2, [uv0[2], uv0[3]], [uv1[2], uv1[3]]));
    verts.push(v(c3, [uv0[0], uv0[3]], [uv1[0], uv1[3]]));
}

fn v3_scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn emit_particle_verts(verts: &mut Vec<PtVert>, pt: &ShmParticleV4, prev_pt: Option<&ShmParticleV4>, next_pt: Option<&ShmParticleV4>, cam: &CameraBasis) {
    if !pt.pos.iter().all(|v| v.is_finite()) || !pt.dir.iter().all(|v| v.is_finite()) {
        return;
    }
    let size = sanitize_finite(pt.size, 0.004).max(0.004);
    let aspect = if pt.aspect.is_finite() && pt.aspect > 0.05 { pt.aspect } else { 1.0 };
    let valid_uv = |r: [f32; 4]| r.iter().all(|v| v.is_finite()) && r[2] > r[0] && r[3] > r[1];
    let uv0 = if valid_uv(pt.uv_rect) { pt.uv_rect } else { [0.0, 0.0, 1.0, 1.0] };
    let uv1 = if valid_uv(pt.uv_rect_next) { pt.uv_rect_next } else { uv0 };
    let rgb = sanitize_rgb(pt.rgb, [1.0, 1.0, 1.0]);
    let alpha = sanitize_finite(pt.alpha, 0.0).clamp(0.0, 1.0);
    let col = [rgb[0], rgb[1], rgb[2], alpha];
    let rot_rad = sanitize_finite(pt.rot_rad, 0.0);
    let emissive = sanitize_finite(pt.emissive, 0.15).max(0.15);
    let sub_uv_lerp = sanitize_finite(pt.sub_uv_lerp, 0.0).clamp(0.0, 1.0);
    let soft_m = if pt.soft_depth_m.is_finite() && pt.soft_depth_m > 0.0 { pt.soft_depth_m } else { 0.14 };
    let extra = [pt.kind as f32, emissive, sub_uv_lerp, soft_m];

    match pt.blend_mode {
        // Seamless camera-facing mitered ribbon strips when consecutive segments share a nonzero ribbon_id.
        // Note: in ribbon mode (2 | 6), `pt.aspect` carries the end width (`w1`) rather than aspect ratio.
        2 | 6 => {
            let p0 = pt.pos;
            let p1 = pt.dir;
            let seg = v3_sub(p1, p0);
            let seg_len = v3_dot(seg, seg).sqrt();
            if !seg_len.is_finite() || seg_len < 1e-4 {
                return;
            }
            let t_cur = v3_scale(seg, 1.0 / seg_len);
            let view0 = v3_norm(v3_sub(cam.pos, p0), cam.back);
            let view1 = v3_norm(v3_sub(cam.pos, p1), cam.back);
            let n_cur0 = v3_norm(v3_cross(t_cur, view0), cam.up);
            let n_cur1 = v3_norm(v3_cross(t_cur, view1), cam.up);

            let miter_side = |t_a: [f32; 3], t_b: [f32; 3], view: [f32; 3], fallback: [f32; 3]| -> [f32; 3] {
                let mut n_a = v3_norm(v3_cross(t_a, view), fallback);
                let n_b = v3_norm(v3_cross(t_b, view), fallback);
                if v3_dot(t_a, t_b) < -0.20 {
                    return n_b;
                }
                if v3_dot(n_a, n_b) < 0.0 {
                    n_a = v3_scale(n_a, -1.0);
                }
                let avg = v3_norm(v3_add(n_a, n_b), n_b);
                let cos_a = v3_dot(avg, n_b).abs().max(0.68);
                v3_scale(avg, (1.0 / cos_a).min(1.45))
            };
            let s0 = if let Some(prev) = prev_pt {
                let ps = v3_sub(prev.dir, prev.pos);
                let pl = v3_dot(ps, ps).sqrt();
                if pl.is_finite() && pl > 1e-4 && v3_dist2(prev.dir, p0) < 0.04 {
                    miter_side(v3_scale(ps, 1.0 / pl), t_cur, view0, n_cur0)
                } else {
                    n_cur0
                }
            } else {
                n_cur0
            };
            let s1 = if let Some(nxt) = next_pt {
                let ns = v3_sub(nxt.dir, nxt.pos);
                let nl = v3_dot(ns, ns).sqrt();
                if nl.is_finite() && nl > 1e-4 && v3_dist2(p1, nxt.pos) < 0.04 {
                    miter_side(t_cur, v3_scale(ns, 1.0 / nl), view1, n_cur1)
                } else {
                    n_cur1
                }
            } else {
                n_cur1
            };
            let s1 = if v3_dot(s0, s1) < 0.0 { v3_scale(s1, -1.0) } else { s1 };
            let hw0 = size * 0.5;
            let hw1 = (if pt.aspect.is_finite() && pt.aspect > 0.001 { pt.aspect } else { size }) * 0.5;
            let w0 = v3_scale(s0, hw0);
            let w1 = v3_scale(s1, hw1);
            let c0 = v3_add(p0, w0);
            let c1 = v3_add(p1, w1);
            let c2 = v3_sub(p1, w1);
            let c3 = v3_sub(p0, w0);
            push_quad(verts, c0, c1, c2, c3, uv0, uv1, col, extra);
        }
        // Ground-aligned decal lying flat in world XY.
        3 | 4 => {
            let (s, c) = rot_rad.sin_cos();
            let ax = v3_scale([c, s, 0.0], size * aspect);
            let ay = v3_scale([-s, c, 0.0], size);
            let p = [pt.pos[0], pt.pos[1], pt.pos[2] + 0.015];
            push_quad(
                verts,
                v3_add(v3_sub(p, ax), ay),
                v3_add(v3_add(p, ax), ay),
                v3_sub(v3_add(p, ax), ay),
                v3_sub(v3_sub(p, ax), ay),
                uv0,
                uv1,
                col,
                extra,
            );
        }
        // World-space oriented quad with normal stored in `dir`.
        7 => {
            let n = v3_norm(pt.dir, [0.0, 0.0, 1.0]);
            let ref_up = if n[2].abs() < 0.92 { [0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0] };
            let r0 = v3_norm(v3_cross(ref_up, n), [1.0, 0.0, 0.0]);
            let u0 = v3_norm(v3_cross(n, r0), [0.0, 1.0, 0.0]);
            let (s, c) = rot_rad.sin_cos();
            let ax = v3_scale(v3_add(v3_scale(r0, c), v3_scale(u0, s)), size * aspect);
            let ay = v3_scale(v3_sub(v3_scale(u0, c), v3_scale(r0, s)), size);
            push_quad(
                verts,
                v3_add(v3_sub(pt.pos, ax), ay),
                v3_add(v3_add(pt.pos, ax), ay),
                v3_sub(v3_add(pt.pos, ax), ay),
                v3_sub(v3_sub(pt.pos, ax), ay),
                uv0,
                uv1,
                col,
                extra,
            );
        }
        // Camera-facing billboard (or velocity-aligned stretched streak when `dir` is nonzero).
        _ => {
            let dir_len2 = v3_dot(pt.dir, pt.dir);
            let (ax, ay) = if dir_len2.is_finite() && dir_len2 > 1e-4 && aspect > 1.2 {
                let d_n = v3_norm(pt.dir, cam.up);
                let to_cam = v3_norm(v3_sub(cam.pos, pt.pos), cam.back);
                let fb_right = v3_norm(v3_sub(cam.right, v3_scale(d_n, v3_dot(cam.right, d_n))), cam.up);
                let right = v3_norm(v3_cross(d_n, to_cam), fb_right);
                (v3_scale(right, size), v3_scale(d_n, size * aspect))
            } else {
                let (s, c) = rot_rad.sin_cos();
                let r = v3_add(v3_scale(cam.right, c), v3_scale(cam.up, s));
                let u = v3_sub(v3_scale(cam.up, c), v3_scale(cam.right, s));
                (v3_scale(r, size * aspect), v3_scale(u, size))
            };
            push_quad(
                verts,
                v3_add(v3_sub(pt.pos, ax), ay),
                v3_add(v3_add(pt.pos, ax), ay),
                v3_sub(v3_add(pt.pos, ax), ay),
                v3_sub(v3_sub(pt.pos, ax), ay),
                uv0,
                uv1,
                col,
                extra,
            );
        }
    }
}

fn mat_det_sign(m: &M4) -> f32 {
    let r0 = m[0];
    let r1 = m[1];
    let r2 = m[2];
    let c0 = v3_cross([r1[0], r1[1], r1[2]], [r2[0], r2[1], r2[2]]);
    if r0[0] * c0[0] + r0[1] * c0[1] + r0[2] * c0[2] < 0.0 { -1.0 } else { 1.0 }
}

fn is_back_cull_cw(winding_sign: f32, world_det_sign: f32) -> bool {
    winding_sign * world_det_sign < 0.0
}

fn load_or_get_mesh(state: &mut GpuState, list: &HostList, path: &str) -> bool {
    if let Some(existing) = state.mesh_cache.get(path) {
        return existing.is_some();
    }
    let loaded = load_vimesh(
        &state.device,
        list,
        path,
        &mut state.tex_cache,
        &mut state.spec_cache,
        &mut state.static_srvs,
    );
    let ok = loaded.is_some();
    state.mesh_cache.insert(path.to_string(), loaded);
    ok
}

fn ensure_fx_tex(state: &mut GpuState, list: &HostList, path: &str) {
    if state.fx_cache.contains_key(path) {
        return;
    }
    let loaded = decode_png(Path::new(path)).and_then(|img| {
        let (mut tex, _up) = upload_texture(&state.device, list, &img, TexKind::SrgbColor)?;
        tex.cpu_srv = state.static_srvs.alloc_tex(&state.device, &tex);
        let mode = detect_sprite_mode(path, &tex);
        Some((tex, mode))
    });
    state.fx_cache.insert(path.to_string(), loaded);
}

fn ensure_mask_tex(state: &mut GpuState, list: &HostList, resolved: &str) {
    if state.mask_cache.contains_key(resolved) {
        return;
    }
    // Masks stay `SrgbColor` because Styles 1/2/3/5/8 multiply `mask_rgb` directly into linear color.
    let loaded = decode_png(Path::new(resolved)).and_then(|img| {
        let (mut tex, _up) = upload_texture(&state.device, list, &img, TexKind::SrgbColor)?;
        tex.cpu_srv = state.static_srvs.alloc_tex(&state.device, &tex);
        Some(tex)
    });
    state.mask_cache.insert(resolved.to_string(), loaded);
}

fn retire_caches(st: &mut GpuState) {
    let mut retired: Vec<ID3D12Resource> = Vec::new();
    for (_, entry) in st.mesh_cache.drain() {
        if let Some(gm) = entry {
            retired.push(gm._vb);
            retired.push(gm._ib);
            for sm in gm.submeshes {
                for t in [sm.tex_d, sm.tex_n, sm.tex_e, sm.tex_s, sm.tex_m].into_iter().flatten() {
                    retired.push(t.res);
                }
            }
        }
    }
    for (_, entry) in st.tex_cache.drain() {
        if let Some(tex) = entry {
            retired.push(tex.res);
        }
    }
    for (_, (entry, _)) in st.spec_cache.drain() {
        if let Some(tex) = entry {
            retired.push(tex.res);
        }
    }
    for (_, entry) in st.fx_cache.drain() {
        if let Some((tex, _)) = entry {
            retired.push(tex.res);
        }
    }
    for (_, entry) in st.mask_cache.drain() {
        if let Some(tex) = entry {
            retired.push(tex.res);
        }
    }
    st.mask_path_cache.clear();
    st.static_srvs.reset_dynamic();
    if !retired.is_empty() {
        crate::host::retire(retired);
    }
}

fn compose_snap(
    list: &HostList,
    draw_state: &mut crate::draw::State,
    scene_color: &ID3D12Resource,
    scene_depth: &ID3D12Resource,
    title_reactive: Option<&ID3D12Resource>,
    render: [u32; 2],
    planes: [f32; 2],
    fov_rad: f32,
    jitter: [f32; 2],
    pre_exposure: f32,
    hdr: bool,
    depth_inverted: bool,
    snap: &SceneSnap,
) -> Option<Output> {
    if list.compute {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!("worldprops: skipping compose on async-compute command list (said once)");
        }
        return None;
    }
    if GPU_FAILED.load(Relaxed) {
        return None;
    }
    let has_visible_particles = snap.particles.iter().any(|p| p.alpha > 0.002 && p.size > 0.001);
    if snap.meshes.is_empty()
        && !has_visible_particles
        && LAST_CACHE_GEN.load(Relaxed) == snap.cache_gen
    {
        return None;
    }
    let host = crate::host::host()?;
    // SAFETY: live D3D12 resource descriptor queries.
    let (color_desc, depth_desc) = unsafe { (scene_color.GetDesc(), scene_depth.GetDesc()) };
    if !fits_srv_tex2d(&color_desc, render) || !fits_srv_tex2d(&depth_desc, render) {
        return None;
    }
    let cam = build_camera(snap, planes, fov_rad, render, jitter, depth_inverted)?;

    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        list.note_gpu_work();
        list.flush_pending_barriers();
        let Some(init) = init_gpu(&host.device, list, depth_inverted) else {
            tracing::warn!("worldprops: init_gpu failed; disabling pass for this process");
            GPU_FAILED.store(true, Relaxed);
            return None;
        };
        *guard = Some(init);
    }
    let st = guard.as_mut()?;
    if st.cache_gen != snap.cache_gen {
        retire_caches(st);
        st.cache_gen = snap.cache_gen;
        LAST_CACHE_GEN.store(snap.cache_gen, Relaxed);
    }
    if !ensure_depth_psos(st, depth_inverted) {
        return None;
    }

    let color_fmt = concrete_srv_format(color_desc.Format);
    let depth_srv_fmt = depth_srv_format(depth_desc.Format);
    let (rw, rh) = (render[0].max(1), render[1].max(1));

    // Validate `title_reactive` before binding as SRV; mismatched or incompatible masks fall back cleanly.
    let valid_reactive = title_reactive.and_then(|res| {
        // SAFETY: live title reactive resource descriptor query.
        let desc = unsafe { res.GetDesc() };
        reactive_srv_format(&desc, [rw, rh]).map(|fmt| (res, fmt))
    });

    // Preload meshes and cached mask overrides once per instance (zero-alloc on cache hit).
    let mut inst_mask_paths: Vec<Option<String>> = Vec::with_capacity(snap.meshes.len());
    let mut inst_owned_paths: Vec<Option<String>> = Vec::with_capacity(snap.meshes.len());
    for m in &snap.meshes {
        let borrowed = cstr_bytes_as_str(&m.path);
        let owned = if borrowed.is_none() { Some(cstr_field(&m.path)) } else { None };
        let path_s = borrowed.or(owned.as_deref()).unwrap_or("");
        if path_s.is_empty() {
            inst_owned_paths.push(owned);
            inst_mask_paths.push(None);
            continue;
        }
        let loaded = load_or_get_mesh(st, list, path_s);
        let mask_resolved = if loaded {
            let mask_b = cstr_bytes_as_str(&m.mask_tex);
            let mask_owned = if mask_b.is_none() { Some(cstr_field(&m.mask_tex)) } else { None };
            let mask_s = mask_b.or(mask_owned.as_deref()).unwrap_or("");
            if mask_s.is_empty() {
                None
            } else {
                let resolved = if let Some(cached) =
                    st.mask_path_cache.get(path_s).and_then(|inner| inner.get(mask_s))
                {
                    cached.clone()
                } else {
                    let found = resolve_mask_override_path(mask_s, Path::new(path_s))
                        .map(|p| p.to_string_lossy().into_owned());
                    let inner = match st.mask_path_cache.entry(path_s.to_string()) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(HashMap::new()),
                    };
                    inner.insert(mask_s.to_string(), found.clone());
                    found
                };
                if let Some(ref res_path) = resolved {
                    ensure_mask_tex(st, list, res_path);
                }
                resolved
            }
        } else {
            None
        };
        inst_owned_paths.push(owned);
        inst_mask_paths.push(mask_resolved);
    }

    // Gather slim draw commands into reusable scratch vectors.
    st.inst_data.clear();
    st.opaque_draws.clear();
    st.trans_draws.clear();
    for (idx, inst) in snap.meshes.iter().enumerate() {
        let mpath = inst_owned_paths[idx]
            .as_deref()
            .or_else(|| cstr_bytes_as_str(&inst.path))
            .unwrap_or("");
        let gm_opt = if mpath.is_empty() {
            None
        } else {
            st.mesh_cache.get(mpath).and_then(Option::as_ref)
        };
        let Some(gm) = gm_opt else {
            st.inst_data.push(InstDrawData {
                world: m4_identity(),
                opacity: 0.0,
                tint: [1.0; 3],
                untex_glow: 0.0,
                edge_rgb: [1.0; 3],
                uv_scale_pan: [0.0; 4],
                pbr_params: [0.0, -1.0, 0.0, 0.0],
                bloom_rim: [0.0; 2],
                anim_time_s: 0.0,
                anim_loop: false,
                world_det_sign: 1.0,
                winding_sign: 1.0,
                use_skin: false,
            });
            continue;
        };
        let scale_xyz = resolve_scale_xyz(inst.scale_xyz);
        let pos = sanitize_vec3(inst.pos, [0.0, 0.0, 0.0]);
        let world = m4_trs(pos, inst.quat, scale_xyz);
        let world_det_sign = mat_det_sign(&world);
        let dist2 = v3_dist2(pos, cam.pos);
        let opacity = sanitize_finite(inst.opacity, 1.0).clamp(0.0, 1.0);
        let raw_emissive = sanitize_finite(inst.emissive_boost, 1.0).max(0.0);
        let tint = sanitize_rgb(inst.tint, [1.0, 1.0, 1.0]);
        let edge_rgb = sanitize_rgb(inst.edge_rgb, [1.0, 1.0, 1.0]);
        let untex_glow = sanitize_finite(inst.untex_glow, 0.0).max(0.0);
        let uv_scale_pan = [
            sanitize_finite(inst.uv_scale_pan[0], 0.0),
            sanitize_finite(inst.uv_scale_pan[1], 0.0),
            sanitize_finite(inst.uv_scale_pan[2], 0.0),
            sanitize_finite(inst.uv_scale_pan[3], 0.0),
        ];
        let pbr_params = [
            sanitize_finite(inst.pbr_params[0], 0.0),
            sanitize_finite(inst.pbr_params[1], -1.0),
            sanitize_finite(inst.pbr_params[2], 0.0).clamp(0.0, 1.0),
            sanitize_finite(inst.pbr_params[3], 0.0).max(0.0),
        ];
        let bloom_rim = [
            sanitize_finite(inst.bloom_rim[0], 0.0).clamp(0.0, 8.0),
            sanitize_finite(inst.bloom_rim[1], 0.0),
        ];
        let use_skin = (gm.flags & VIMESH_FLAG_ANIM) != 0 && !gm.bones.is_empty() && !gm.anim_keys.is_empty();
        let winding_sign = gm.winding_sign;
        let cw_front = is_back_cull_cw(winding_sign, world_det_sign);
        st.inst_data.push(InstDrawData {
            world,
            opacity,
            tint,
            untex_glow,
            edge_rgb,
            uv_scale_pan,
            pbr_params,
            bloom_rim,
            anim_time_s: inst.anim_time_s,
            anim_loop: inst.anim_loop != 0,
            world_det_sign,
            winding_sign,
            use_skin,
        });
        for (si, sm) in gm.submeshes.iter().enumerate() {
            if sm.index_count < 3 {
                continue;
            }
            let raw_style = if inst.shader_style > 0 || !sm.defaults.has_v2_defaults {
                inst.shader_style
            } else {
                sm.defaults.shader_style
            };
            let raw_blend = if inst.blend_mode > 0 { inst.blend_mode } else { sm.defaults.blend_mode };
            let eff_emissive = resolve_emissive_boost(&sm.defaults, raw_emissive);
            let (style, blend, mat_flags) = resolve_style_and_blend(
                &gm.stem_lower,
                raw_style,
                raw_blend,
                inst.material_flags,
                opacity,
                eff_emissive,
            );
            let two_sided = sm.defaults.two_sided || (gm.flags & VIMESH_FLAG_DOUBLE_SIDED) != 0;
            let pso_key = if two_sided { 0u8 } else if cw_front { 1u8 } else { 2u8 };
            let cmd = DrawCmd {
                inst_idx: idx as u32,
                sub_idx: si as u16,
                style: style as u8,
                pso_key,
                blend,
                mat_flags,
                emissive_boost: eff_emissive,
                dist2,
            };
            if blend == ResolvedMeshBlend::OpaqueOrCutout {
                st.opaque_draws.push(cmd);
            } else {
                st.trans_draws.push(cmd);
            }
        }
    }
    if st.opaque_draws.is_empty() && st.trans_draws.is_empty() && !has_visible_particles {
        return None;
    }

    // Only load FX textures actually referenced by visible particles.
    if has_visible_particles {
        for pt in &snap.particles {
            if pt.alpha <= 0.002 || pt.size <= 0.001 || pt.tex_id == 0 {
                continue;
            }
            if let Some(fx_p) = snap.fx_textures.get((pt.tex_id - 1) as usize)
                && !fx_p.is_empty()
            {
                ensure_fx_tex(st, list, fx_p);
            }
        }
    }

    // Flush any remaining host enhanced barriers right before recording the pass.
    list.note_gpu_work();
    list.flush_pending_barriers();

    if !ensure_targets(st, rw, rh, color_fmt) {
        return None;
    }

    let targets = st.targets.as_ref()?;
    let (props, depth_rt) = (targets.props.clone(), targets.depth.clone());
    let (out_color, out_reactive) = (targets.out_color.clone(), targets.out_reactive.clone());
    let out_fmt = targets.color_fmt;
    let bloom_fmt = targets.bloom_fmt;
    let exp_cur_idx = targets.exp_idx & 1;
    let exp_prev_idx = 1 - exp_cur_idx;
    let exp_cur = targets.exp[exp_cur_idx].clone();
    let exp_prev = targets.exp[exp_prev_idx].clone();
    let has_prev_exp = targets.exp_valid;
    let bloom_down = targets.bloom_down.clone();
    let bloom_up = targets.bloom_up.clone();
    let bloom_dims = targets.bloom_dims;
    let scratch_primed = targets.scratch_primed;
    let bloom_primed = targets.bloom_primed;
    let prev_exp_layout = if has_prev_exp { LAYOUT_SHADER_RESOURCE } else { LAYOUT_COMMON };
    let prev_exp_access = if has_prev_exp { ACCESS_SHADER_RESOURCE } else { ACCESS_COMMON };
    let prev_exp_sync = if has_prev_exp { SYNC_COMPUTE_SHADING } else { SYNC_NONE };
    let prev_out_layout = if targets.out_valid { LAYOUT_SHADER_RESOURCE } else { LAYOUT_COMMON };
    let prev_out_access = if targets.out_valid { ACCESS_SHADER_RESOURCE } else { ACCESS_COMMON };
    let prev_out_sync = if targets.out_valid { SYNC_ALL_SHADING } else { SYNC_NONE };
    let cur_exp_layout = if scratch_primed { LAYOUT_SHADER_RESOURCE } else { LAYOUT_COMMON };
    let cur_exp_access = if scratch_primed { ACCESS_SHADER_RESOURCE } else { ACCESS_COMMON };
    let cur_exp_sync = if scratch_primed { SYNC_COMPUTE_SHADING } else { SYNC_NONE };
    let prev_props_layout = if scratch_primed { LAYOUT_SHADER_RESOURCE } else { LAYOUT_COMMON };
    let prev_props_access = if scratch_primed { ACCESS_SHADER_RESOURCE } else { ACCESS_COMMON };
    let prev_props_sync = if scratch_primed { SYNC_COMPUTE_SHADING } else { SYNC_NONE };
    let prev_bloom_layout = if bloom_primed { LAYOUT_SHADER_RESOURCE } else { LAYOUT_COMMON };
    let prev_bloom_access = if bloom_primed { ACCESS_SHADER_RESOURCE } else { ACCESS_COMMON };
    let prev_bloom_sync = if bloom_primed { SYNC_COMPUTE_SHADING } else { SYNC_NONE };
    let scene_time = sanitize_finite(snap.time_s, 0.0);
    let scene_ground_z = sanitize_finite(snap.ground_z, 0.0);
    let scene_sun_rgb = sanitize_rgb(snap.sun_rgb, [1.0, 1.0, 1.0]);
    let scene_amb_rgb = sanitize_rgb(snap.amb_rgb, [0.3, 0.35, 0.45]);
    let scene_ped_pos = sanitize_vec3(snap.ped_ground_pos, [0.0, 0.0, 0.0]);
    let bloom_active = snap.enable_bloom && snap.bloom_strength > 1e-4;
    st.inst_bones_gpu.clear();
    st.inst_bones_gpu.resize(snap.meshes.len(), None);
    let mut used_identity_bones = false;

    // Sort opaque draws by (pso_key, inst_idx, sub_idx) and transparent draws back-to-front.
    st.opaque_draws.sort_unstable_by_key(|c| (c.pso_key, c.inst_idx, c.sub_idx));
    st.trans_draws.sort_by(|a, b| b.dist2.total_cmp(&a.dist2));

    // Write frame-constant `scene_depth` and `exp_cur` CPU SRVs once for fast `CopyDescriptorsSimple`.
    let depth_cpu = st.static_srvs.slot(STATIC_SRV_DEPTH);
    let exp_cpu = st.static_srvs.slot(STATIC_SRV_EXP);
    write_srv(&st.device, depth_cpu, scene_depth, depth_srv_fmt, 1);
    write_srv(&st.device, exp_cpu, &exp_cur, DXGI_FORMAT_R32G32B32A32_FLOAT, 1);

    // Split struct borrows for zero-clone PSO/resource recording.
    let device = &st.device;
    let desc_cpu_start = st.desc_cpu_start;
    let desc_gpu_start = st.desc_gpu_start;
    let desc_stride = st.desc_stride;
    let desc_cursor = &mut st.desc_cursor;
    let cb_ring = &mut st.cb_ring;
    let pt_vb_ring = &mut st.pt_vb_ring;
    let anim_w = &mut *st.anim_w;
    let inst_data = &st.inst_data;
    let opaque_draws = &st.opaque_draws;
    let trans_draws = &st.trans_draws;
    let inst_bones_gpu = &mut st.inst_bones_gpu;
    let pt_batch_verts = &mut st.pt_batch_verts;
    let mesh_cache = &st.mesh_cache;
    let mask_cache = &st.mask_cache;
    let fx_cache = &st.fx_cache;
    let white_tex = &st.white_tex;
    let black_tex = &st.black_tex;
    let identity_bones_gpu = st.identity_bones_gpu;
    let dp = st.depth_psos[usize::from(depth_inverted)].as_ref()?;

    // SAFETY: `HostList` tracks our foreign D3D12 state via `after_foreign` below.
    unsafe {
        let cl = &list.list;
        let heaps = [Some(st.desc_heap.clone())];
        cl.SetDescriptorHeaps(&heaps);

        let rtv_h = st.rtv_heap.GetCPUDescriptorHandleForHeapStart();
        let dsv_h = st.dsv_heap.GetCPUDescriptorHandleForHeapStart();

        let (Some((exp_s_cpu, exp_s_gpu)), Some((exp_u_cpu, exp_u_gpu))) = (
            alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 2),
            alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 1),
        ) else {
            tracing::warn!("worldprops: descriptor ring allocation failed in exposure pass");
            draw_state.after_foreign(list);
            return None;
        };

        // 1. Enter barriers: transition exposure + props + depth_rt together so exposure
        //    compute dispatch can overlap with props/depth clears before graphics waits on `exp_cur`.
        let mut enter_bars: [TexBarrier; 4] = [
            whole_texture(&exp_cur, [cur_exp_sync, SYNC_COMPUTE_SHADING], [cur_exp_access, ACCESS_UNORDERED_ACCESS], [cur_exp_layout, LAYOUT_UNORDERED_ACCESS]),
            whole_texture(&props, [prev_props_sync, SYNC_RENDER_TARGET], [prev_props_access, ACCESS_RENDER_TARGET], [prev_props_layout, LAYOUT_RENDER_TARGET]),
            whole_texture(&exp_prev, [prev_exp_sync, SYNC_COMPUTE_SHADING], [prev_exp_access, ACCESS_SHADER_RESOURCE], [prev_exp_layout, LAYOUT_SHADER_RESOURCE]),
            whole_texture(&depth_rt, [SYNC_NONE, SYNC_DEPTH_STENCIL], [ACCESS_COMMON, ACCESS_DEPTH_STENCIL_WRITE], [LAYOUT_COMMON, LAYOUT_DEPTH_STENCIL_WRITE]),
        ];
        let mut enter_n = 2usize;
        if !has_prev_exp {
            enter_bars[enter_n] = whole_texture(&exp_prev, [prev_exp_sync, SYNC_COMPUTE_SHADING], [prev_exp_access, ACCESS_SHADER_RESOURCE], [prev_exp_layout, LAYOUT_SHADER_RESOURCE]);
            enter_n += 1;
        }
        if !scratch_primed {
            enter_bars[enter_n] = whole_texture(&depth_rt, [SYNC_NONE, SYNC_DEPTH_STENCIL], [ACCESS_COMMON, ACCESS_DEPTH_STENCIL_WRITE], [LAYOUT_COMMON, LAYOUT_DEPTH_STENCIL_WRITE]);
            enter_n += 1;
        }
        crate::barriers::record_textures(cl, &enter_bars[..enter_n]);
        write_srv(device, exp_s_cpu, scene_color, color_fmt, 1);
        write_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: exp_s_cpu.ptr + desc_stride as usize }, &exp_prev, DXGI_FORMAT_R32G32B32A32_FLOAT, 1);
        write_uav(device, exp_u_cpu, &exp_cur, DXGI_FORMAT_R32G32B32A32_FLOAT);
        let exp_cb = ExpCB {
            width: rw,
            height: rh,
            hdr: u32::from(hdr),
            has_prev: u32::from(has_prev_exp),
            pre_exposure: if pre_exposure.is_finite() && pre_exposure > 1e-4 { pre_exposure } else { 1.0 },
            exposure_bias: sanitize_exposure_bias(snap.exposure_bias),
            pad0: 0.0,
            pad1: 0.0,
        };
        cl.SetComputeRootSignature(&st.exp_rs);
        cl.SetPipelineState(&st.pso_exp);
        cl.SetComputeRoot32BitConstants(0, 8, (&exp_cb as *const ExpCB).cast(), 0);
        cl.SetComputeRootDescriptorTable(1, exp_s_gpu);
        cl.SetComputeRootDescriptorTable(2, exp_u_gpu);
        cl.Dispatch(1, 1, 1);

        // 2. Overlap RT/DSV clears & viewport setup while exposure dispatch runs, then wait on `exp_cur`.
        cl.ClearRenderTargetView(rtv_h, &[0.0, 0.0, 0.0, 0.0], None);
        let clear_depth = if depth_inverted { 0.0 } else { 1.0 };
        cl.ClearDepthStencilView(dsv_h, D3D12_CLEAR_FLAG_DEPTH, clear_depth, 0, None);
        let vp = D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: rw as f32, Height: rh as f32, MinDepth: 0.0, MaxDepth: 1.0 };
        let sc = windows::Win32::Foundation::RECT { left: 0, top: 0, right: rw as i32, bottom: rh as i32 };
        cl.RSSetViewports(&[vp]);
        cl.RSSetScissorRects(&[sc]);
        crate::draw::reset_vrs_1x1(&list.list7);
        cl.OMSetRenderTargets(1, Some(&rtv_h), false, Some(&dsv_h));
        cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        crate::barriers::record_textures(
            cl,
            &[whole_texture(&exp_cur, [SYNC_COMPUTE_SHADING, SYNC_ALL_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE])],
        );

        // 3. Draw meshes sorted: opaque/cutout (by PSO/mesh/submesh), then transparent back-to-front.
        let mut kept_white = false;
        let mut kept_black = false;
        let mut keep_tex = |tex: &GpuTex| {
            if std::ptr::eq(tex, white_tex) {
                if !kept_white {
                    list.keep(&white_tex.res);
                    kept_white = true;
                }
            } else if std::ptr::eq(tex, black_tex) {
                if !kept_black {
                    list.keep(&black_tex.res);
                    kept_black = true;
                }
            } else {
                list.keep(&tex.res);
            }
        };

        if !opaque_draws.is_empty() || !trans_draws.is_empty() {
            cl.SetGraphicsRootSignature(&st.mesh_rs);
            let sun_dir = v3_norm(snap.sun_dir, [0.35, -0.45, 0.82]);
            let mut last_pso: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut last_vb: u64 = 0;
            let mut last_ib: u64 = 0;
            let step = desc_stride as usize;

            let mut record_mesh = |cmd: &DrawCmd, pso: &ID3D12PipelineState, out_mode: u32| {
                let ii = cmd.inst_idx as usize;
                let idata = &inst_data[ii];
                let mpath = inst_owned_paths[ii]
                    .as_deref()
                    .or_else(|| cstr_bytes_as_str(&snap.meshes[ii].path))
                    .unwrap_or("");
                let Some(Some(gm)) = mesh_cache.get(mpath) else {
                    return;
                };
                let Some(cb_s) = cb_ring.alloc(std::mem::size_of::<MeshCB>(), 256) else {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    if !SAID.swap(true, Relaxed) {
                        tracing::warn!("worldprops: cb_ring allocation failed; skipping mesh draw (said once)");
                    }
                    return;
                };
                let bones_gpu = if idata.use_skin {
                    if let Some(cached) = inst_bones_gpu[ii] {
                        cached
                    } else {
                        let Some(bn_s) = cb_ring.alloc(std::mem::size_of::<[M4; MAX_BONES]>(), 256) else {
                            static SAID: AtomicBool = AtomicBool::new(false);
                            if !SAID.swap(true, Relaxed) {
                                tracing::warn!("worldprops: cb_ring bone allocation failed; skipping mesh draw (said once)");
                            }
                            return;
                        };
                        eval_skin_into(gm, idata.anim_time_s, idata.anim_loop, anim_w, bn_s.cpu.cast::<M4>());
                        inst_bones_gpu[ii] = Some(bn_s.gpu_addr);
                        bn_s.gpu_addr
                    }
                } else {
                    used_identity_bones = true;
                    identity_bones_gpu
                };
                let Some((d_cpu, d_gpu)) =
                    alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 7)
                else {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    if !SAID.swap(true, Relaxed) {
                        tracing::warn!("worldprops: descriptor ring allocation failed; skipping mesh draw (said once)");
                    }
                    return;
                };
                let sm = &gm.submeshes[cmd.sub_idx as usize];
                let mask_tex_opt = inst_mask_paths[ii]
                    .as_deref()
                    .and_then(|k| mask_cache.get(k))
                    .and_then(Option::as_ref)
                    .or(sm.tex_m.as_ref());
                let has_d = sm.tex_d.is_some();
                let has_e = sm.tex_e.is_some();
                let has_s = sm.tex_s.is_some();
                let has_n = sm.tex_n.is_some();
                let has_m = mask_tex_opt.is_some();
                let mask_has_alpha = mask_tex_opt.is_some_and(|t| t.has_alpha);
                let s_swiz = resolve_spec_swizzle(gm.flags, cmd.mat_flags, sm.tex_s_packing);
                let uv_sp = if idata.uv_scale_pan[0] == 0.0 && idata.uv_scale_pan[1] == 0.0 {
                    sm.defaults.uv_scale_pan
                } else {
                    idata.uv_scale_pan
                };
                let alpha_clip = if idata.pbr_params[2] > 0.0 { idata.pbr_params[2] } else { sm.defaults.mat_params[1] };
                let soft_m = if idata.pbr_params[3] > 0.0 { idata.pbr_params[3] } else { sm.defaults.mat_params[3] };
                let bloom_boost = if idata.bloom_rim[0] > 0.0 { idata.bloom_rim[0] } else { 1.0 };
                let uv_rot = if idata.bloom_rim[1].abs() > 1e-5 { idata.bloom_rim[1] } else { sm.defaults.mat_params[2] };
                let fresnel_pow = resolve_fresnel_pow(&sm.defaults);
                let vcol_mode = if (cmd.mat_flags & MAT_FLAG_FORCE_VCOL_RED_MASK) != 0 { 2 } else { gm.vcol_mode };
                let is_white = |c: [f32; 3]| (c[0] - 1.0).abs() < 1e-3 && (c[1] - 1.0).abs() < 1e-3 && (c[2] - 1.0).abs() < 1e-3;
                let eff_tint = if sm.defaults.has_v2_defaults && is_white(idata.tint) {
                    [sm.defaults.tint[0], sm.defaults.tint[1], sm.defaults.tint[2]]
                } else {
                    idata.tint
                };
                let eff_edge = if sm.defaults.has_v2_defaults && is_white(idata.edge_rgb) {
                    [sm.defaults.edge_rgb[0], sm.defaults.edge_rgb[1], sm.defaults.edge_rgb[2]]
                } else {
                    idata.edge_rgb
                };
                let cb = MeshCB {
                    world: idata.world,
                    vp: cam.view_proj,
                    cam_pos_opacity: [cam.pos[0], cam.pos[1], cam.pos[2], idata.opacity],
                    sun_dir_spec: [sun_dir[0], sun_dir[1], sun_dir[2], idata.winding_sign * idata.world_det_sign],
                    sun_rgb_emissive: [scene_sun_rgb[0], scene_sun_rgb[1], scene_sun_rgb[2], cmd.emissive_boost],
                    amb_rgb_skin: [scene_amb_rgb[0], scene_amb_rgb[1], scene_amb_rgb[2], if idata.use_skin { 1.0 } else { 0.0 }],
                    tex_flags: [
                        if has_d { 1.0 } else { 0.0 },
                        if has_e { 1.0 } else { 0.0 },
                        if has_s { 1.0 } else { 0.0 },
                        if depth_inverted { 1.0 } else { 0.0 },
                    ],
                    tint_glow: [eff_tint[0], eff_tint[1], eff_tint[2], idata.untex_glow],
                    edge_style: [eff_edge[0], eff_edge[1], eff_edge[2], f32::from(cmd.style)],
                    depth_exposure: [rw as f32, rh as f32, scene_time, if has_n { 1.0 } else { 0.0 }],
                    scene_params: [scene_ground_z, if hdr { 1.0 } else { 0.0 }, bloom_boost, vcol_mode as f32],
                    depth_planes: [cam.proj_a, cam.proj_b, soft_m, alpha_clip],
                    uv_scale_pan: uv_sp,
                    pbr_extra: [idata.pbr_params[0], idata.pbr_params[1], uv_rot, fresnel_pow],
                    mat_flags: [cmd.mat_flags, u32::from(has_m), u32::from(mask_has_alpha), out_mode],
                    ped_contact: [scene_ped_pos[0], scene_ped_pos[1], scene_ped_pos[2], s_swiz],
                };
                std::ptr::copy_nonoverlapping(&cb, cb_s.cpu.cast::<MeshCB>(), 1);

                let td = sm.tex_d.as_ref().unwrap_or(white_tex);
                let te = sm.tex_e.as_ref().unwrap_or(black_tex);
                let ts = sm.tex_s.as_ref().unwrap_or(white_tex);
                let tn = sm.tex_n.as_ref().unwrap_or(white_tex);
                let tm = mask_tex_opt.unwrap_or(white_tex);
                keep_tex(td);
                keep_tex(te);
                keep_tex(ts);
                keep_tex(tn);
                keep_tex(tm);
                copy_or_write_tex_srv(device, d_cpu, td);
                copy_or_write_tex_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step }, te);
                copy_or_write_tex_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step * 2 }, ts);
                copy_desc(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step * 3 }, depth_cpu);
                copy_or_write_tex_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step * 4 }, tn);
                copy_desc(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step * 5 }, exp_cpu);
                copy_or_write_tex_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step * 6 }, tm);

                let pso_raw = pso.as_raw();
                if pso_raw != last_pso {
                    cl.SetPipelineState(pso);
                    last_pso = pso_raw;
                }
                cl.SetGraphicsRootConstantBufferView(0, cb_s.gpu_addr);
                cl.SetGraphicsRootConstantBufferView(1, bones_gpu);
                cl.SetGraphicsRootDescriptorTable(2, d_gpu);
                if gm.vb_view.BufferLocation != last_vb {
                    list.keep(&gm._vb);
                    cl.IASetVertexBuffers(0, Some(&[gm.vb_view]));
                    last_vb = gm.vb_view.BufferLocation;
                }
                if gm.ib_view.BufferLocation != last_ib {
                    list.keep(&gm._ib);
                    cl.IASetIndexBuffer(Some(&gm.ib_view));
                    last_ib = gm.ib_view.BufferLocation;
                }
                cl.DrawIndexedInstanced(sm.index_count, 1, sm.first_index, 0, 0);
            };

            for cmd in opaque_draws {
                let pso = match cmd.pso_key {
                    0 => &dp.mesh_opaque_none,
                    1 => &dp.mesh_opaque_back,
                    _ => &dp.mesh_opaque_front,
                };
                let out_mode = if cmd.style == 3 { 2 } else { 1 };
                record_mesh(cmd, pso, out_mode);
            }
            for cmd in trans_draws {
                let idata = &inst_data[cmd.inst_idx as usize];
                let cw_front = is_back_cull_cw(idata.winding_sign, idata.world_det_sign);
                match cmd.blend {
                    ResolvedMeshBlend::Additive => {
                        record_mesh(cmd, &dp.mesh_add, 4);
                    }
                    ResolvedMeshBlend::TwoPassShellPremul => {
                        let (inner, outer) = if cw_front {
                            (&dp.mesh_premul_front, &dp.mesh_premul_back)
                        } else {
                            (&dp.mesh_premul_back, &dp.mesh_premul_front)
                        };
                        record_mesh(cmd, inner, 3);
                        record_mesh(cmd, outer, 3);
                    }
                    ResolvedMeshBlend::PremulBack => {
                        let pso = if cw_front { &dp.mesh_premul_back } else { &dp.mesh_premul_front };
                        record_mesh(cmd, pso, 3);
                    }
                    ResolvedMeshBlend::PremulNone | ResolvedMeshBlend::OpaqueOrCutout => {
                        record_mesh(cmd, &dp.mesh_premul_none, 3);
                    }
                }
            }
        }

        // 4. Particles & seamless mitered ribbons grouped into texture/blend batches.
        if has_visible_particles {
            cl.SetGraphicsRootSignature(&st.pt_rs);
            let fx_resolved: Vec<Option<(&GpuTex, u32)>> = snap
                .fx_textures
                .iter()
                .map(|p| {
                    if p.is_empty() {
                        None
                    } else {
                        fx_cache.get(p).and_then(Option::as_ref).map(|(t, m)| (t, *m))
                    }
                })
                .collect();
            pt_batch_verts.clear();
            let mut cur_key: Option<(u32, bool, bool, u32, bool)> = None; // (tex_id, is_premul, is_decal, sprite_mode, use_wrap)
            let mut last_pt_premul: Option<bool> = None;
            let step = desc_stride as usize;

            let mut flush_batch = |key: (u32, bool, bool, u32, bool), verts: &mut Vec<PtVert>| {
                if verts.is_empty() {
                    return;
                }
                let byte_len = verts.len() * std::mem::size_of::<PtVert>();
                let Some(vb_s) = pt_vb_ring.alloc(byte_len, 16) else {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    if !SAID.swap(true, Relaxed) {
                        tracing::warn!(byte_len, "worldprops: pt_vb_ring allocation failed; dropping particle batch (said once)");
                    }
                    verts.clear();
                    return;
                };
                let Some(cb_s) = cb_ring.alloc(std::mem::size_of::<PtCB>(), 256) else {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    if !SAID.swap(true, Relaxed) {
                        tracing::warn!("worldprops: cb_ring allocation failed; dropping particle batch (said once)");
                    }
                    verts.clear();
                    return;
                };
                let Some((d_cpu, d_gpu)) =
                    alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 3)
                else {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    if !SAID.swap(true, Relaxed) {
                        tracing::warn!("worldprops: descriptor ring allocation failed; dropping particle batch (said once)");
                    }
                    verts.clear();
                    return;
                };
                std::ptr::copy_nonoverlapping(verts.as_ptr(), vb_s.cpu.cast::<PtVert>(), verts.len());
                let cb = PtCB {
                    vp: cam.view_proj,
                    depth_exposure: [rw as f32, rh as f32, if hdr { 1.0 } else { 0.0 }, if depth_inverted { 1.0 } else { 0.0 }],
                    time_mode: [scene_time, key.3 as f32, if key.1 { 1.0 } else { 0.0 }, if key.2 { 1.0 } else { 0.0 }],
                    depth_params: [cam.proj_a, cam.proj_b, 0.14, if key.4 { 1.0 } else { 0.0 }],
                };
                std::ptr::copy_nonoverlapping(&cb, cb_s.cpu.cast::<PtCB>(), 1);
                let sprite_tex = if key.0 > 0 {
                    fx_resolved
                        .get((key.0 - 1) as usize)
                        .and_then(|o| *o)
                        .map_or(white_tex, |(t, _)| t)
                } else {
                    white_tex
                };
                keep_tex(sprite_tex);
                copy_desc(device, d_cpu, depth_cpu);
                copy_desc(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step }, exp_cpu);
                copy_or_write_tex_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: d_cpu.ptr + step * 2 }, sprite_tex);
                if last_pt_premul != Some(key.1) {
                    let pso = if key.1 { &dp.pt_premul } else { &dp.pt_add };
                    cl.SetPipelineState(pso);
                    last_pt_premul = Some(key.1);
                }
                cl.SetGraphicsRootConstantBufferView(0, cb_s.gpu_addr);
                cl.SetGraphicsRootDescriptorTable(1, d_gpu);
                let vbv = D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: vb_s.gpu_addr,
                    SizeInBytes: byte_len as u32,
                    StrideInBytes: std::mem::size_of::<PtVert>() as u32,
                };
                cl.IASetVertexBuffers(0, Some(&[vbv]));
                cl.DrawInstanced(verts.len() as u32, 1, 0, 0);
                verts.clear();
            };

            // Build visible particle order, coalescing contiguous non-ribbon additive runs
            // (additive blending is commutative; premultiplied and ribbon order stays exact).
            let pc = snap.particles.len();
            let mut vis: Vec<(usize, (u32, bool, bool, u32, bool))> = Vec::with_capacity(pc);
            for i in 0..pc {
                let pt = &snap.particles[i];
                if pt.alpha <= 0.002 || pt.size <= 0.001 {
                    continue;
                }
                let is_premul = matches!(pt.blend_mode, 1 | 3 | 5 | 6);
                let is_decal = matches!(pt.blend_mode, 3 | 4);
                let is_ribbon = matches!(pt.blend_mode, 2 | 6);
                let req_mode = (pt.ribbon_id_flags >> 16) & 0xF;
                let sprite_mode = if pt.tex_id > 0 {
                    if req_mode > 0 {
                        req_mode
                    } else if pt.blend_mode == 5 {
                        4
                    } else {
                        fx_resolved
                            .get((pt.tex_id - 1) as usize)
                            .and_then(|o| *o)
                            .map_or(0, |(_, m)| m)
                    }
                } else {
                    0
                };
                vis.push((i, (pt.tex_id, is_premul, is_decal, sprite_mode, is_ribbon)));
            }
            let mut run_start = 0usize;
            while run_start < vis.len() {
                let k = vis[run_start].1;
                if k.1 || k.4 {
                    run_start += 1;
                    continue;
                }
                let mut run_end = run_start + 1;
                while run_end < vis.len() && !vis[run_end].1.1 && !vis[run_end].1.4 {
                    run_end += 1;
                }
                if run_end - run_start > 2 {
                    vis[run_start..run_end].sort_by_key(|&(_, key)| (key.0, key.2, key.3));
                }
                run_start = run_end;
            }
            for &(i, key) in &vis {
                if cur_key != Some(key) {
                    if let Some(prev_k) = cur_key {
                        flush_batch(prev_k, pt_batch_verts);
                    }
                    cur_key = Some(key);
                }
                let pt = &snap.particles[i];
                let is_ribbon = key.4;
                let rib_id = pt.ribbon_id_flags & 0xFFFF;
                let is_vis_rib = |cand: &ShmParticleV4| {
                    cand.alpha > 0.002
                        && cand.size > 0.001
                        && matches!(cand.blend_mode, 2 | 6)
                        && (cand.ribbon_id_flags & 0xFFFF) == rib_id
                };
                let prev_pt = if is_ribbon && rib_id > 0 && i > 0 {
                    Some(&snap.particles[i - 1]).filter(|c| is_vis_rib(c))
                } else {
                    None
                };
                let next_pt = if is_ribbon && rib_id > 0 && i + 1 < pc {
                    Some(&snap.particles[i + 1]).filter(|c| is_vis_rib(c))
                } else {
                    None
                };
                emit_particle_verts(pt_batch_verts, pt, prev_pt, next_pt, &cam);
            }
            if let Some(last_k) = cur_key {
                flush_batch(last_k, pt_batch_verts);
            }
        }

        // 5. 4-mip Jimenez HDR emissive bloom pyramid (with coalesced enhanced barriers).
        if bloom_active {
            crate::barriers::record_textures(
                cl,
                &[
                    whole_texture(&props, [SYNC_RENDER_TARGET, SYNC_COMPUTE_SHADING], [ACCESS_RENDER_TARGET, ACCESS_SHADER_RESOURCE], [LAYOUT_RENDER_TARGET, LAYOUT_SHADER_RESOURCE]),
                    whole_texture(&bloom_down[0], [prev_bloom_sync, SYNC_COMPUTE_SHADING], [prev_bloom_access, ACCESS_UNORDERED_ACCESS], [prev_bloom_layout, LAYOUT_UNORDERED_ACCESS]),
                ],
            );
            cl.SetComputeRootSignature(&st.bloom_rs);
            let mut run_bloom = |pso: &ID3D12PipelineState, src0: &ID3D12Resource, src0_fmt: DXGI_FORMAT, src1: &ID3D12Resource, src1_fmt: DXGI_FORMAT, dst: &ID3D12Resource, dw: u32, dh: u32, sw: u32, sh: u32, p0: f32| {
                let (Some((s_cpu, s_gpu)), Some((u_cpu, u_gpu))) = (
                    alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 2),
                    alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 1),
                ) else {
                    tracing::warn!("worldprops: descriptor ring allocation failed in bloom pass");
                    return;
                };
                write_srv(device, s_cpu, src0, src0_fmt, 1);
                write_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: s_cpu.ptr + desc_stride as usize }, src1, src1_fmt, 1);
                write_uav(device, u_cpu, dst, bloom_fmt);
                let cb = BloomCB { dst_w: dw, dst_h: dh, src_w: sw, src_h: sh, param0: p0, param1: 0.0, pad0: 0.0, pad1: 0.0 };
                cl.SetPipelineState(pso);
                cl.SetComputeRoot32BitConstants(0, 8, (&cb as *const BloomCB).cast(), 0);
                cl.SetComputeRootDescriptorTable(1, s_gpu);
                cl.SetComputeRootDescriptorTable(2, u_gpu);
                cl.Dispatch(dw.div_ceil(8), dh.div_ceil(8), 1);
            };
            // Downsample 0 (prefilter + Karis)
            run_bloom(&st.pso_bloom_pre, &props, DXGI_FORMAT_R16G16B16A16_FLOAT, &exp_cur, DXGI_FORMAT_R32G32B32A32_FLOAT, &bloom_down[0], bloom_dims[0].0, bloom_dims[0].1, rw, rh, sanitize_bloom_threshold(snap.bloom_threshold));
            // Downsample 1..3
            for m in 1..BLOOM_MIPS {
                crate::barriers::record_textures(
                    cl,
                    &[
                        whole_texture(&bloom_down[m - 1], [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE]),
                        whole_texture(&bloom_down[m], [prev_bloom_sync, SYNC_COMPUTE_SHADING], [prev_bloom_access, ACCESS_UNORDERED_ACCESS], [prev_bloom_layout, LAYOUT_UNORDERED_ACCESS]),
                    ],
                );
                run_bloom(&st.pso_bloom_down, &bloom_down[m - 1], bloom_fmt, &bloom_down[m - 1], bloom_fmt, &bloom_down[m], bloom_dims[m].0, bloom_dims[m].1, bloom_dims[m - 1].0, bloom_dims[m - 1].1, 0.0);
            }
            // Transition bottom mip to SRV + first upsample target to UAV, then upsample 2 -> 1 -> 0.
            crate::barriers::record_textures(
                cl,
                &[
                    whole_texture(&bloom_down[BLOOM_MIPS - 1], [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE]),
                    whole_texture(&bloom_up[BLOOM_MIPS - 2], [prev_bloom_sync, SYNC_COMPUTE_SHADING], [prev_bloom_access, ACCESS_UNORDERED_ACCESS], [prev_bloom_layout, LAYOUT_UNORDERED_ACCESS]),
                ],
            );
            for m in (0..BLOOM_MIPS - 1).rev() {
                let low_res = if m == BLOOM_MIPS - 2 { &bloom_down[m + 1] } else { &bloom_up[m + 1] };
                run_bloom(&st.pso_bloom_up, low_res, bloom_fmt, &bloom_down[m], bloom_fmt, &bloom_up[m], bloom_dims[m].0, bloom_dims[m].1, bloom_dims[m + 1].0, bloom_dims[m + 1].1, 0.72);
                if m > 0 {
                    crate::barriers::record_textures(
                        cl,
                        &[
                            whole_texture(&bloom_up[m], [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE]),
                            whole_texture(&bloom_up[m - 1], [prev_bloom_sync, SYNC_COMPUTE_SHADING], [prev_bloom_access, ACCESS_UNORDERED_ACCESS], [prev_bloom_layout, LAYOUT_UNORDERED_ACCESS]),
                        ],
                    );
                } else {
                    crate::barriers::record_textures(
                        cl,
                        &[
                            whole_texture(&bloom_up[0], [SYNC_COMPUTE_SHADING, SYNC_COMPUTE_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE]),
                            whole_texture(&out_color, [prev_out_sync, SYNC_COMPUTE_SHADING], [prev_out_access, ACCESS_UNORDERED_ACCESS], [prev_out_layout, LAYOUT_UNORDERED_ACCESS]),
                            whole_texture(&out_reactive, [prev_out_sync, SYNC_COMPUTE_SHADING], [prev_out_access, ACCESS_UNORDERED_ACCESS], [prev_out_layout, LAYOUT_UNORDERED_ACCESS]),
                        ],
                    );
                }
            }
        } else {
            crate::barriers::record_textures(
                cl,
                &[
                    whole_texture(&props, [SYNC_RENDER_TARGET, SYNC_COMPUTE_SHADING], [ACCESS_RENDER_TARGET, ACCESS_SHADER_RESOURCE], [LAYOUT_RENDER_TARGET, LAYOUT_SHADER_RESOURCE]),
                    whole_texture(&out_color, [prev_out_sync, SYNC_COMPUTE_SHADING], [prev_out_access, ACCESS_UNORDERED_ACCESS], [prev_out_layout, LAYOUT_UNORDERED_ACCESS]),
                    whole_texture(&out_reactive, [prev_out_sync, SYNC_COMPUTE_SHADING], [prev_out_access, ACCESS_UNORDERED_ACCESS], [prev_out_layout, LAYOUT_UNORDERED_ACCESS]),
                ],
            );
        }

        // 6. Composite HDR/ACES + bloom + bloom-inclusive reactive mask.
        let (bloom_src, bloom_src_fmt) = if bloom_active {
            (&bloom_up[0], bloom_fmt)
        } else {
            (&props, DXGI_FORMAT_R16G16B16A16_FLOAT)
        };
        let (Some((c_s_cpu, c_s_gpu)), Some((c_u_cpu, c_u_gpu))) = (
            alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 5),
            alloc_desc_block_parts(desc_cursor, desc_cpu_start, desc_gpu_start, desc_stride, 2),
        ) else {
            tracing::warn!("worldprops: descriptor ring allocation failed in composite pass");
            draw_state.after_foreign(list);
            return None;
        };
        let step = desc_stride as usize;
        let (react_res, react_fmt, has_title_reactive) = match valid_reactive {
            Some((r, fmt)) => (r, fmt, 1u32),
            None => (&st.zero_r8, DXGI_FORMAT_R8_UNORM, 0u32),
        };
        write_srv(device, c_s_cpu, scene_color, color_fmt, 1);
        write_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c_s_cpu.ptr + step }, &props, DXGI_FORMAT_R16G16B16A16_FLOAT, 1);
        write_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c_s_cpu.ptr + step * 2 }, react_res, react_fmt, 1);
        write_srv(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c_s_cpu.ptr + step * 3 }, bloom_src, bloom_src_fmt, 1);
        copy_desc(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c_s_cpu.ptr + step * 4 }, exp_cpu);
        write_uav(device, c_u_cpu, &out_color, out_fmt);
        write_uav(device, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c_u_cpu.ptr + step }, &out_reactive, DXGI_FORMAT_R8_UNORM);
        let comp_cb = CompCB {
            width: rw,
            height: rh,
            hdr: u32::from(hdr),
            has_title_reactive,
            bloom_strength: if bloom_active { snap.bloom_strength.min(MAX_BLOOM_STRENGTH) } else { 0.0 },
            pad0: 0.0,
            pad1: 0.0,
            pad2: 0.0,
        };
        cl.SetComputeRootSignature(&st.comp_rs);
        cl.SetPipelineState(&st.pso_comp);
        cl.SetComputeRoot32BitConstants(0, 8, (&comp_cb as *const CompCB).cast(), 0);
        cl.SetComputeRootDescriptorTable(1, c_s_gpu);
        cl.SetComputeRootDescriptorTable(2, c_u_gpu);
        cl.Dispatch(rw.div_ceil(8), rh.div_ceil(8), 1);

        // Only transition outputs needed by downstream upscalers; internal scratch targets rest in
        // `LAYOUT_SHADER_RESOURCE` (`props`/`exp`/`bloom_*`) and `LAYOUT_DEPTH_STENCIL_WRITE` (`depth_rt`).
        let exit_bars: [TexBarrier; 2] = [
            whole_texture(&out_color, [SYNC_COMPUTE_SHADING, SYNC_ALL_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE]),
            whole_texture(&out_reactive, [SYNC_COMPUTE_SHADING, SYNC_ALL_SHADING], [ACCESS_UNORDERED_ACCESS, ACCESS_SHADER_RESOURCE], [LAYOUT_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE]),
        ];
        crate::barriers::record_textures(cl, &exit_bars);
    }

    if let Some(t) = st.targets.as_mut() {
        t.exp_idx = exp_prev_idx;
        t.exp_valid = true;
        t.out_valid = true;
        t.scratch_primed = true;
        if bloom_active {
            t.bloom_primed = true;
        }
    }
    st.frame_seq += 1;
    draw_state.after_foreign(list);
    list.keep(&st.desc_heap);
    list.keep(&st.cb_ring.res);
    if used_identity_bones {
        list.keep(&st.identity_bones);
    }
    list.keep(&st.pt_vb_ring.res);
    list.keep(&props);
    list.keep(&depth_rt);
    list.keep(&exp_cur);
    list.keep(&exp_prev);
    list.keep(&out_color);
    list.keep(&out_reactive);
    if bloom_active {
        for bd in &bloom_down {
            list.keep(bd);
        }
        for bu in &bloom_up {
            list.keep(bu);
        }
    }

    if !LOGGED_ONCE.swap(true, Relaxed) {
        let abi = if snap.shm_version == 4 { "VIWP0004" } else { "VIWP0003" };
        tracing::info!(
            abi,
            meshes = snap.meshes.len(),
            particles = snap.particles.len(),
            bloom = bloom_active,
            "worldprops: depth-occluded world-prop & VFX pass active"
        );
    }
    Some(Output { color: out_color, reactive: out_reactive })
}

pub(crate) fn compose(
    list: &HostList,
    state: &mut crate::draw::State,
    args: ComposeArgs<'_>,
) -> Option<Output> {
    if !enabled() {
        return None;
    }
    let snap = read_scene()?;
    compose_snap(
        list,
        state,
        args.scene_color,
        args.scene_depth,
        args.title_reactive,
        args.render,
        args.planes,
        args.fov_rad,
        args.jitter,
        args.pre_exposure,
        args.hdr,
        args.depth_inverted,
        &snap,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_sizes_match_cpp_contract() {
        assert_eq!(std::mem::size_of::<ShmMeshV3>(), 340);
        assert_eq!(std::mem::size_of::<ShmParticleV3>(), 84);
        assert_eq!(std::mem::size_of::<ShmBlockV3>(), 59648);
        assert_eq!(std::mem::size_of::<ShmMeshV4>(), 524);
        assert_eq!(std::mem::size_of::<ShmParticleV4>(), 112);
        assert_eq!(std::mem::size_of::<ShmBlockV4>(), 186424);
        assert_eq!(std::mem::size_of::<VimeshHeaderV2>(), 80);
        assert_eq!(std::mem::size_of::<VimeshVertexV2>(), 68);
        assert_eq!(std::mem::size_of::<VimeshSubmeshV2>(), 400);
        assert_eq!(std::mem::size_of::<VimeshBoneV2>(), 76);
        assert_eq!(std::mem::size_of::<VipropHeaderV2>(), 48);
        assert_eq!(std::mem::size_of::<VipropKeyV2>(), 72);
        assert_eq!(std::mem::size_of::<GpuMeshVert>(), 64);
    }

    #[test]
    fn canonicalize_spec_detects_smr_srm_and_srao() {
        let mut srm = DecodedImage {
            width: 4,
            height: 1,
            rgba: vec![128, 110, 0, 255, 128, 130, 0, 255, 128, 140, 255, 255, 128, 120, 255, 255],
        };
        assert_eq!(canonicalize_spec_image(&mut srm, None, None), SpecPacking::Srm);
        assert_eq!(&srm.rgba[..4], &[128, 0, 110, 255]);

        let mut srao = DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![128, 120, 240, 255, 128, 150, 230, 255],
        };
        let red = DecodedImage { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 0, 255] };
        assert_eq!(canonicalize_spec_image(&mut srao, None, Some(&red)), SpecPacking::Srao);
        assert_eq!(&srao.rgba[..4], &[128, 255, 120, 240]);
        assert_eq!(&srao.rgba[4..8], &[128, 0, 150, 230]);
    }

    #[test]
    fn spec_swizzle_never_double_swaps_srm_on_vimesh01_or_vimesh02() {
        let apply_shader_swiz = |px: [u8; 4], swiz: f32| -> [u8; 4] {
            match swiz.round() as i32 {
                1 => [px[0], px[2], px[1], px[3]],
                2 => [px[0], 0, px[1], px[2]],
                3 => [px[0], 0, px[2], px[1]],
                _ => px,
            }
        };

        // VIMESH02 with VIMESH_FLAG_CANONICAL_SMRAO is already canonical on disk: s_swiz must
        // always be 0.0 even when legacy MAT_FLAG_FORCE_* flags are set on the instance.
        for mat_flag in [0, MAT_FLAG_FORCE_SRM, MAT_FLAG_FORCE_SMR, MAT_FLAG_FORCE_SRAO] {
            for packing in [SpecPacking::Smr, SpecPacking::Srm, SpecPacking::Srao] {
                assert_eq!(resolve_spec_swizzle(VIMESH_FLAG_CANONICAL_SMRAO, mat_flag, packing), 0.0);
            }
        }
        let v2_disk = [128, 255, 110, 240]; // canonical SMRAO: Spec=128, Metal=255, Rough=110, AO=240
        let v2_swiz = resolve_spec_swizzle(VIMESH_FLAG_CANONICAL_SMRAO, MAT_FLAG_FORCE_SRM, SpecPacking::Smr);
        assert_eq!(apply_shader_swiz(v2_disk, v2_swiz), v2_disk);

        // VIMESH01 with SRM disk PNG + MAT_FLAG_FORCE_SRM: heuristic detects SRM and swaps at load
        // time, so shader swiz must be 0.0 (never double-swap G<->B back to SRM).
        let mut v1_srm = DecodedImage {
            width: 4,
            height: 1,
            rgba: vec![128, 110, 0, 255, 128, 130, 0, 255, 128, 140, 255, 255, 128, 120, 255, 255],
        };
        let detected = canonicalize_spec_image(&mut v1_srm, None, None);
        assert_eq!(detected, SpecPacking::Srm);
        let swiz = resolve_spec_swizzle(0, MAT_FLAG_FORCE_SRM, detected);
        assert_eq!(swiz, 0.0);
        assert_eq!(apply_shader_swiz([v1_srm.rgba[0], v1_srm.rgba[1], v1_srm.rgba[2], v1_srm.rgba[3]], swiz), [128, 0, 110, 255]);
        assert_eq!(apply_shader_swiz([v1_srm.rgba[8], v1_srm.rgba[9], v1_srm.rgba[10], v1_srm.rgba[11]], swiz), [128, 255, 140, 255]);

        // VIMESH01 where heuristic missed SRM (returned Smr): MAT_FLAG_FORCE_SRM triggers one swap (1.0).
        let missed_srm_swiz = resolve_spec_swizzle(0, MAT_FLAG_FORCE_SRM, SpecPacking::Smr);
        assert_eq!(missed_srm_swiz, 1.0);
        assert_eq!(apply_shader_swiz([128, 110, 255, 255], missed_srm_swiz), [128, 255, 110, 255]);

        // VIMESH01 MAT_FLAG_FORCE_SMR undoes a wrong SRM heuristic swap (1.0) and leaves Smr alone (0.0).
        assert_eq!(resolve_spec_swizzle(0, MAT_FLAG_FORCE_SMR, SpecPacking::Srm), 1.0);
        assert_eq!(resolve_spec_swizzle(0, MAT_FLAG_FORCE_SMR, SpecPacking::Smr), 0.0);
        assert_eq!(resolve_spec_swizzle(0, MAT_FLAG_FORCE_SMR, SpecPacking::Srao), 0.0);

        // VIMESH01 MAT_FLAG_FORCE_SRAO: already-canonical Srao -> 0.0, swapped Srm -> 3.0, unswapped Smr -> 2.0.
        assert_eq!(resolve_spec_swizzle(0, MAT_FLAG_FORCE_SRAO, SpecPacking::Srao), 0.0);
        assert_eq!(resolve_spec_swizzle(0, MAT_FLAG_FORCE_SRAO, SpecPacking::Srm), 3.0);
        assert_eq!(resolve_spec_swizzle(0, MAT_FLAG_FORCE_SRAO, SpecPacking::Smr), 2.0);
        assert_eq!(apply_shader_swiz([128, 240, 115, 255], 3.0), [128, 0, 115, 240]);
        assert_eq!(apply_shader_swiz([128, 115, 240, 255], 2.0), [128, 0, 115, 240]);

        // No force flags -> 0.0.
        assert_eq!(resolve_spec_swizzle(0, 0, SpecPacking::Srm), 0.0);
    }

    #[test]
    fn vimesh02_fresnel_pow_emissive_and_bone_budget() {
        assert_eq!(MAX_BONES, 256);
        assert_eq!(std::mem::size_of::<[M4; MAX_BONES]>(), 16384);

        let v1_defs = SubmeshDefaults::default();
        assert_eq!(resolve_fresnel_pow(&v1_defs), 0.0);
        assert_eq!(resolve_emissive_boost(&v1_defs, 1.0), 1.0);
        assert_eq!(resolve_emissive_boost(&v1_defs, 2.4), 2.4);

        let v2_defs = SubmeshDefaults {
            has_v2_defaults: true,
            edge_rgb: [0.2, 0.8, 1.0, 4.25],
            mat_params: [2.75, 0.333, 0.0, 0.0],
            ..SubmeshDefaults::default()
        };
        assert_eq!(resolve_fresnel_pow(&v2_defs), 4.25);
        assert_eq!(resolve_emissive_boost(&v2_defs, 1.0), 2.75);
        assert_eq!(resolve_emissive_boost(&v2_defs, 0.4), 0.4);
        assert_eq!(resolve_emissive_boost(&v2_defs, 3.5), 3.5);

        let v2_low_fres = SubmeshDefaults { has_v2_defaults: true, edge_rgb: [1.0, 1.0, 1.0, 0.05], ..SubmeshDefaults::default() };
        assert_eq!(resolve_fresnel_pow(&v2_low_fres), 0.0);
    }

    #[test]
    fn m4_inv_affine_handles_negative_mirror_scale() {
        let m = m4_trs([1.5, -2.0, 0.75], [0.0, 0.0, 0.0, 1.0], [-1.0, -1.0, -1.0]);
        let inv = m4_inv_affine(&m);
        let id = m4_mul(&m, &inv);
        for r in 0..4 {
            for c in 0..4 {
                let want = if r == c { 1.0 } else { 0.0 };
                assert!((id[r][c] - want).abs() < 1e-4, "id[{r}][{c}]={}", id[r][c]);
            }
        }
    }

    #[test]
    fn mip_chain_bleeds_transparent_borders_and_builds_toksvig() {
        let img = DecodedImage {
            width: 4,
            height: 4,
            rgba: {
                let mut v = vec![0u8; 4 * 4 * 4];
                for y in 1..3 {
                    for x in 1..3 {
                        let o = (y * 4 + x) * 4;
                        v[o] = 240;
                        v[o + 1] = 80;
                        v[o + 2] = 40;
                        v[o + 3] = 255;
                    }
                }
                v
            },
        };
        let (mips, has_alpha) = build_mip_chain(&img, TexKind::SrgbColor);
        assert!(has_alpha);
        assert_eq!(mips.len(), 3);
        assert!(mips[0].rgba[0] > 180, "border texel should receive RGB bleed, got {}", mips[0].rgba[0]);
        assert_eq!(mips[0].rgba[3], 0);

        let nimg = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![0, 128, 128, 255, 255, 128, 128, 255, 128, 0, 128, 255, 128, 255, 128, 255],
        };
        let (nmips, _) = build_mip_chain(&nimg, TexKind::NormalMap);
        assert_eq!(nmips[0].rgba[3], 255);
        assert!(nmips[1].rgba[3] < 120, "diverging normals should lower Toksvig alpha, got {}", nmips[1].rgba[3]);
    }

    #[test]
    fn summer_dragrace_ring_promotes_to_style_8_additive() {
        let (style, blend, flags) = resolve_style_and_blend("sm_dragrace_ring", 3, 0, 0, 0.285, 1.0);
        assert_eq!(style, 8);
        assert_eq!(blend, ResolvedMeshBlend::Additive);
        assert_ne!(flags & MAT_FLAG_EQUATORIAL_BAND_MASK, 0);
    }

    #[test]
    fn mitered_ribbon_shares_adjacent_vertices() {
        let cam = CameraBasis {
            pos: [0.0, -5.0, 1.5],
            right: [1.0, 0.0, 0.0],
            up: [0.0, 0.0, 1.0],
            back: [0.0, -1.0, 0.0],
            view_proj: m4_identity(),
            proj_a: 0.0,
            proj_b: 1.0,
        };
        let base_pt = ShmParticleV4 {
            pos: [0.0, 0.0, 1.0],
            rgb: [1.0, 0.5, 0.2],
            alpha: 1.0,
            size: 0.10,
            kind: 7,
            aspect: 0.06,
            dir: [0.5, 0.0, 1.2],
            tex_id: 0,
            uv_rect: [0.0, 0.0, 0.5, 1.0],
            uv_rect_next: [0.0, 0.0, 0.5, 1.0],
            sub_uv_lerp: 0.0,
            rot_rad: 0.0,
            blend_mode: 2,
            emissive: 1.5,
            soft_depth_m: 0.14,
            ribbon_id_flags: 1,
        };
        let p0 = base_pt;
        let p1 = ShmParticleV4 {
            pos: [0.5, 0.0, 1.2],
            dir: [0.9, 0.0, 1.7],
            size: 0.06,
            aspect: 0.02,
            uv_rect: [0.5, 0.0, 1.0, 1.0],
            uv_rect_next: [0.5, 0.0, 1.0, 1.0],
            ..base_pt
        };
        let mut verts = Vec::new();
        emit_particle_verts(&mut verts, &p0, None, Some(&p1), &cam);
        emit_particle_verts(&mut verts, &p1, Some(&p0), None, &cam);
        assert_eq!(verts.len(), 12);
        // p0 end corner (verts[1]) must equal p1 start corner (verts[6]) for seamless tapered join.
        for c in 0..3 {
            assert!((verts[1].pos[c] - verts[6].pos[c]).abs() < 1e-4);
            assert!((verts[2].pos[c] - verts[11].pos[c]).abs() < 1e-4);
        }
        // Full widths use half-width offsets (size * 0.5 at start, aspect * 0.5 at end).
        let w_start = v3_dist2(verts[0].pos, verts[5].pos).sqrt();
        let w_mid = v3_dist2(verts[1].pos, verts[2].pos).sqrt();
        let w_end = v3_dist2(verts[7].pos, verts[8].pos).sqrt();
        assert!((w_start - 0.10).abs() < 1e-3, "start full width expected 0.10, got {w_start}");
        assert!(w_mid >= 0.059 && w_mid <= 0.06 * 1.46, "mid tapered width out of range: {w_mid}");
        assert!((w_end - 0.02).abs() < 1e-3, "end tapered full width expected 0.02, got {w_end}");

        // Sharp reversal (>101 deg) must cleanly bevel without a miter spike or bowtie twist.
        let r0 = ShmParticleV4 { pos: [0.0, 0.0, 1.0], dir: [0.5, 0.0, 1.0], size: 0.08, aspect: 0.08, ..base_pt };
        let r1 = ShmParticleV4 { pos: [0.5, 0.0, 1.0], dir: [0.05, 0.0, 1.08], size: 0.08, aspect: 0.08, ..base_pt };
        let mut rev = Vec::new();
        emit_particle_verts(&mut rev, &r0, None, Some(&r1), &cam);
        emit_particle_verts(&mut rev, &r1, Some(&r0), None, &cam);
        assert_eq!(rev.len(), 12);
        let max_half = 0.04 * 1.46;
        assert!(v3_dist2(rev[1].pos, r0.dir).sqrt() <= max_half, "sharp reversal spiked r0 end");
        assert!(v3_dist2(rev[6].pos, r1.pos).sqrt() <= max_half, "sharp reversal spiked r1 start");
        let r0_s0 = v3_sub(rev[0].pos, r0.pos);
        let r0_s1 = v3_sub(rev[1].pos, r0.dir);
        let r1_s0 = v3_sub(rev[6].pos, r1.pos);
        let r1_s1 = v3_sub(rev[7].pos, r1.dir);
        assert!(v3_dot(r0_s0, r0_s1) >= 0.0, "r0 twisted into a bowtie on reversal");
        assert!(v3_dot(r1_s0, r1_s1) >= 0.0, "r1 twisted into a bowtie on reversal");

        // Tight ~100 deg turn (n_a . n_b < 0, dot(t_a, t_b) > -0.20) must clamp miter expansion <= 1.45x.
        let t0 = ShmParticleV4 { pos: [0.0, 0.0, 1.0], dir: [0.5, 0.0, 1.0], size: 0.08, aspect: 0.08, ..base_pt };
        let t1 = ShmParticleV4 { pos: [0.5, 0.0, 1.0], dir: [0.42, 0.0, 1.49], size: 0.08, aspect: 0.08, ..base_pt };
        let mut tight = Vec::new();
        emit_particle_verts(&mut tight, &t0, None, Some(&t1), &cam);
        emit_particle_verts(&mut tight, &t1, Some(&t0), None, &cam);
        assert!(v3_dist2(tight[1].pos, t0.dir).sqrt() <= max_half, "100 deg miter exceeded 1.45x clamp");
        assert!(v3_dot(v3_sub(tight[0].pos, t0.pos), v3_sub(tight[1].pos, t0.dir)) >= 0.0, "100 deg turn bowtie");
    }

    #[test]
    fn bloom_and_exposure_sanitization() {
        assert_eq!(sanitize_bloom_strength(0.0, false), (false, 0.0));
        assert_eq!(sanitize_bloom_strength(0.5, false), (false, 0.0));
        assert_eq!(sanitize_bloom_strength(0.0, true), (true, 0.32));
        assert_eq!(sanitize_bloom_strength(1e20, true), (true, MAX_BLOOM_STRENGTH));
        assert_eq!(sanitize_bloom_strength(1e-6, true), (false, 1e-6));
        assert_eq!(sanitize_bloom_threshold(f32::NAN), 1.05);
        assert_eq!(sanitize_bloom_threshold(0.001), MIN_BLOOM_THRESHOLD);
        assert_eq!(sanitize_bloom_threshold(999.0), MAX_BLOOM_THRESHOLD);
        assert_eq!(sanitize_exposure_bias(f32::INFINITY), 1.0);
        assert_eq!(sanitize_exposure_bias(1e30), MAX_EXPOSURE_BIAS);
    }

    #[test]
    fn depth_and_color_srv_formats_stay_distinct() {
        assert_eq!(concrete_srv_format(DXGI_FORMAT_R16_TYPELESS), DXGI_FORMAT_R16_FLOAT);
        assert_eq!(depth_srv_format(DXGI_FORMAT_R16_TYPELESS), DXGI_FORMAT_R16_UNORM);
        assert_eq!(depth_srv_format(DXGI_FORMAT_D16_UNORM), DXGI_FORMAT_R16_UNORM);
        assert_eq!(depth_srv_format(DXGI_FORMAT_R32_TYPELESS), DXGI_FORMAT_R32_FLOAT);
        assert_eq!(depth_srv_format(DXGI_FORMAT_R24G8_TYPELESS), DXGI_FORMAT_R24_UNORM_X8_TYPELESS);
        assert_eq!(depth_srv_format(DXGI_FORMAT_R32G8X24_TYPELESS), DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS);
    }

    #[test]
    fn path_validation_rejects_traversal_unc_and_non_png() {
        let dummy_mesh = Path::new("C:\\assets\\prop.vimesh");
        assert!(resolve_mask_override_path("..\\secret.png", dummy_mesh).is_none());
        assert!(resolve_mask_override_path("C:\\windows\\foo.png", dummy_mesh).is_none());
        assert!(resolve_mask_override_path("\\\\server\\share\\x.png", dummy_mesh).is_none());
        assert!(resolve_mask_override_path("mask.txt", dummy_mesh).is_none());
        assert!(!validate_shm_asset_path(Path::new("\\\\server\\share\\a.vimesh"), "vimesh"));
        assert!(!validate_shm_asset_path(Path::new("\\\\.\\pipe\\test.png"), "png"));
        assert!(!validate_shm_asset_path(Path::new("C:\\assets\\a.txt"), "png"));
    }

    #[test]
    fn detect_sprite_mode_prefers_rg_mask_and_vcol_keeps_alpha() {
        // Construct a minimal dummy query test via detect_vcol_mode and sprite mode logic.
        let mut v0 = GpuMeshVert {
            pos: [0.0; 3],
            nrm: [0.0, 0.0, 1.0],
            uv: [0.0; 2],
            tan: [1.0, 0.0, 0.0, 1.0],
            bones: [0; 4],
            weights: [255, 0, 0, 0],
            rgba: [0, 0, 0, 255],
        };
        let v1 = GpuMeshVert { rgba: [0, 0, 0, 128], ..v0 };
        assert_eq!(detect_vcol_mode(&[v0, v1]), 1);
        assert_eq!(detect_vcol_mode(&[v0, v0]), 0);
        v0.rgba = [0, 0, 0, 0];
        assert_eq!(detect_vcol_mode(&[v0, v0]), 0);
    }

    #[test]
    fn build_camera_rejects_nan_planes_and_handles_nan_fov() {
        let snap = SceneSnap {
            shm_version: 4,
            enable_bloom: false,
            fov_deg: f32::NAN,
            time_s: 0.0,
            ground_z: 0.0,
            cache_gen: 0,
            cam_pos: [0.0, 0.0, 0.0],
            cam_fwd: [0.0, -1.0, 0.0],
            cam_right: [1.0, 0.0, 0.0],
            cam_up: [0.0, 0.0, 1.0],
            sun_dir: [0.0, 0.0, 1.0],
            sun_rgb: [1.0; 3],
            amb_rgb: [0.2; 3],
            bloom_strength: 0.0,
            bloom_threshold: 1.05,
            exposure_bias: 1.0,
            ped_ground_pos: [0.0; 3],
            meshes: Vec::new(),
            particles: Vec::new(),
            fx_textures: Vec::new(),
        };
        assert!(build_camera(&snap, [f32::NAN, 100.0], 1.0, [1280, 720], [0.0, 0.0], true).is_none());
        assert!(build_camera(&snap, [0.0, 100.0], 1.0, [1280, 720], [0.0, 0.0], true).is_none());
        let cam = build_camera(&snap, [0.1, 100.0], f32::NAN, [1280, 720], [0.0, 0.0], true).unwrap();
        assert!(cam.view_proj.iter().flatten().all(|v| v.is_finite()));
    }

    #[test]
    fn shaders_compile_with_fxc() {
        assert!(crate::host::compile(MESH_HLSL, s!("vs_main"), s!("vs_5_0")).is_ok(), "MESH vs failed");
        assert!(crate::host::compile(MESH_HLSL, s!("ps_main"), s!("ps_5_0")).is_ok(), "MESH ps failed");
        assert!(crate::host::compile(PARTICLE_HLSL, s!("vs_main"), s!("vs_5_0")).is_ok(), "PARTICLE vs failed");
        assert!(crate::host::compile(PARTICLE_HLSL, s!("ps_main"), s!("ps_5_0")).is_ok(), "PARTICLE ps failed");
        assert!(crate::host::compile(EXPOSURE_HLSL, s!("main"), s!("cs_5_0")).is_ok(), "EXPOSURE cs failed");
        assert!(crate::host::compile(BLOOM_PREFILTER_HLSL, s!("main"), s!("cs_5_0")).is_ok(), "BLOOM_PRE cs failed");
        assert!(crate::host::compile(BLOOM_DOWN_HLSL, s!("main"), s!("cs_5_0")).is_ok(), "BLOOM_DOWN cs failed");
        assert!(crate::host::compile(BLOOM_UP_HLSL, s!("main"), s!("cs_5_0")).is_ok(), "BLOOM_UP cs failed");
        assert!(crate::host::compile(COMPOSITE_HLSL, s!("main"), s!("cs_5_0")).is_ok(), "COMPOSITE cs failed");
    }

    #[test]
    #[ignore = "writes D3D12 mannequin verification renders to %TEMP%\\wp_verify"]
    fn render_hero_scenes_d3d12() {
        use crate::barriers::{ACCESS_COPY_SOURCE, LAYOUT_COPY_SOURCE, SYNC_COPY};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        use windows::core::Interface;

        let Some(host) = crate::host::host() else {
            return;
        };
        let emotes_root = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default())
            .join("victory\\vise\\scripts\\vi_emotes");
        if !emotes_root.is_dir() {
            return;
        }
        let out_dir = std::env::temp_dir().join("wp_verify");
        let _ = std::fs::create_dir_all(&out_dir);

        let dev = &host.device;
        let (w, h): (u32, u32) = (640, 360);
        let near = 0.1f32;
        let far = 100.0f32;
        let fov_deg = 50.0f32;
        // Front-facing camera at +Y looking -Y toward the +Y-facing mannequin & sample props
        // so positive scales and real emote.ini orientations render front-facing without mirroring.
        let cam_pos = [0.0f32, 4.4, 1.45];
        let cam_fwd = v3_norm([0.0f32, -0.99, -0.10], [0.0, -1.0, 0.0]);
        let cam_right = [-1.0f32, 0.0, 0.0];
        let cam_up = v3_norm(v3_cross(cam_right, cam_fwd), [0.0, 0.0, 1.0]);
        let cam_back = [-cam_fwd[0], -cam_fwd[1], -cam_fwd[2]];

        // Build clean daytime backdrop + dark mannequin silhouette depth buffer on CPU and upload.
        let mut color_f16 = vec![0u16; (w * h * 4) as usize];
        let mut depth_f32 = vec![1.0f32; (w * h) as usize];
        let f32_to_f16 = |x: f32| -> u16 {
            // Simple IEEE-754 float32 -> float16 encoder
            let b = x.to_bits();
            let sign = ((b >> 16) & 0x8000) as u16;
            let exp = ((b >> 23) & 0xFF) as i32 - 127 + 15;
            let mant = b & 0x7F_FFFF;
            if exp <= 0 {
                sign
            } else if exp >= 31 {
                sign | 0x7BFF
            } else {
                sign | ((exp as u16) << 10) | ((mant >> 13) as u16)
            }
        };
        // Project mannequin silhouette boxes (torso, head, legs) into depth_f32 (standard non-inverted D3D depth)
        let proj_depth = |z_cam: f32| -> f32 {
            let a = far / (near - far);
            let b = near * far / (near - far);
            ((-a * z_cam + b) / z_cam).clamp(0.0, 1.0)
        };
        let aspect = w as f32 / h as f32;
        let tan_half = (fov_deg.to_radians() * 0.5).tan();
        for py in 0..h {
            let fy = 1.0 - (py as f32 + 0.5) / h as f32 * 2.0;
            for px in 0..w {
                let fx = (px as f32 + 0.5) / w as f32 * 2.0 - 1.0;
                let ray = v3_norm(
                    v3_add(v3_add(v3_scale(cam_right, fx * aspect * tan_half), v3_scale(cam_up, fy * tan_half)), v3_scale(cam_back, -1.0)),
                    cam_fwd,
                );
                let mut rgb = if ray[2] >= 0.0 {
                    let s = ray[2].clamp(0.0, 1.0);
                    [0.32 * (1.0 - s) + 0.14 * s, 0.44 * (1.0 - s) + 0.28 * s, 0.62 * (1.0 - s) + 0.68 * s]
                } else {
                    // Ground plane checkerboard
                    let tg = (-cam_pos[2]) / ray[2].min(-1e-4);
                    if tg > 0.0 && tg < 80.0 {
                        let gx = cam_pos[0] + ray[0] * tg;
                        let gy = cam_pos[1] + ray[1] * tg;
                        let chk = ((gx.floor() as i32 + gy.floor() as i32) & 1) as f32;
                        let zc = v3_dot(v3_sub([gx, gy, 0.0], cam_pos), cam_fwd);
                        depth_f32[(py * w + px) as usize] = proj_depth(zc);
                        let g = 0.11 + 0.06 * chk;
                        [g, g * 0.98, g * 1.05]
                    } else {
                        [0.08, 0.08, 0.09]
                    }
                };
                // Mannequin centered at (0,0) facing +Y camera: legs/torso/head
                if ray[1] < -0.05 {
                    let tp = (0.0 - cam_pos[1]) / ray[1];
                    let hx = cam_pos[0] + ray[0] * tp;
                    let hz = cam_pos[2] + ray[2] * tp;
                    let in_head = (hx * hx + (hz - 1.56) * (hz - 1.56)) < 0.11 * 0.11;
                    let in_torso = hx.abs() < 0.19 && hz > 0.85 && hz < 1.44;
                    let in_legs = (hx.abs() > 0.03 && hx.abs() < 0.16) && hz >= 0.0 && hz <= 0.86;
                    if in_head || in_torso || in_legs {
                        rgb = [0.22, 0.20, 0.24];
                        let zc = v3_dot(v3_sub([hx, 0.0, hz], cam_pos), cam_fwd);
                        depth_f32[(py * w + px) as usize] = proj_depth(zc);
                    }
                }
                let o = ((py * w + px) * 4) as usize;
                color_f16[o] = f32_to_f16(rgb[0]);
                color_f16[o + 1] = f32_to_f16(rgb[1]);
                color_f16[o + 2] = f32_to_f16(rgb[2]);
                color_f16[o + 3] = f32_to_f16(1.0);
            }
        }

        let copy_cstr = |dst: &mut [u8], s: &str| {
            dst.fill(0);
            let b = s.as_bytes();
            let n = b.len().min(dst.len() - 1);
            dst[..n].copy_from_slice(&b[..n]);
        };
        let q_mul = |a: [f32; 4], b: [f32; 4]| -> [f32; 4] {
            let r = [
                a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
                a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
                a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
                a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
            ];
            let l = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] + r[3] * r[3]).sqrt().max(1e-6);
            [r[0] / l, r[1] / l, r[2] / l, r[3] / l]
        };
        let q_euler_deg = |rx: f32, ry: f32, rz: f32| -> [f32; 4] {
            let d2r = std::f32::consts::PI / 360.0;
            let (sx, cx) = (rx * d2r).sin_cos();
            let (sy, cy) = (ry * d2r).sin_cos();
            let (sz, cz) = (rz * d2r).sin_cos();
            q_mul(q_mul([0.0, 0.0, sz, cz], [sx, 0.0, 0.0, cx]), [0.0, sy, 0.0, cy])
        };
        let zero_mesh = |path: &str, mask: &str, pos: [f32; 3], quat: [f32; 4], scale: [f32; 3], style: u32, blend: u32, tint: [f32; 3], edge: [f32; 3], opacity: f32, emissive: f32| {
            let mut m = ShmMeshV4 {
                path: [0; 260],
                mask_tex: [0; 128],
                pos,
                quat,
                scale_xyz: scale,
                anim_time_s: 0.6,
                anim_loop: 1,
                opacity,
                emissive_boost: emissive,
                tint,
                untex_glow: 0.0,
                edge_rgb: edge,
                shader_style: style,
                blend_mode: blend,
                material_flags: 0,
                uv_scale_pan: [1.0, 1.0, 0.0, 0.0],
                pbr_params: [1.0, -1.0, 0.333, 0.0],
                bloom_rim: [1.0, 0.0],
            };
            copy_cstr(&mut m.path, path);
            if !mask.is_empty() {
                copy_cstr(&mut m.mask_tex, mask);
            }
            m
        };
        let mk_pt = |pos: [f32; 3], rgb: [f32; 3], alpha: f32, size: f32, kind: u32, tex_id: u32, blend: u32, em: f32, flags: u32| ShmParticleV4 {
            pos,
            rgb,
            alpha,
            size,
            kind,
            aspect: 1.0,
            dir: [0.0, 0.0, 0.0],
            tex_id,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            uv_rect_next: [0.0, 0.0, 1.0, 1.0],
            sub_uv_lerp: 0.0,
            rot_rad: 0.0,
            blend_mode: blend,
            emissive: em,
            soft_depth_m: 0.08,
            ribbon_id_flags: flags,
        };
        let sfx = emotes_root.join("custom\\_shared_fx");
        let sfx_s = |n: &str| sfx.join(n).to_string_lossy().into_owned();
        let em_s = |rel: &str| emotes_root.join(rel).to_string_lossy().into_owned();

        // Exact bone JNT_Hoop_01 world transform at anim_time_s = 2.1s for Summer dragrace_gadget.vimesh
        let summer_hoop_center = [0.33f32, -0.21, 0.94];
        let summer_jnt_q = [-0.857f32, 0.213, 0.468, 0.034];
        let summer_ring_q = q_mul(summer_jnt_q, q_euler_deg(90.0, 0.0, 0.0));

        // Good 4 U: all 21 un-recentered Voronoi mirror shards tiled at exact (0, 0.48, 1.15)
        let mut good4u_meshes: Vec<ShmMeshV4> = (2u32..=22u32)
            .map(|idx| {
                zero_mesh(
                    &sfx_s(&format!("sm_pearltaffyvista_{idx}.vimesh")),
                    "",
                    [0.0, 0.48, 1.15],
                    [0.0, 0.0, 0.0, 1.0],
                    [1.25; 3],
                    6,
                    5,
                    [0.86, 0.92, 1.0],
                    [1.0, 0.72, 0.96],
                    0.92,
                    1.90,
                )
            })
            .collect();
        for &(pos, rot, sc) in &[
            ([0.62, 0.65, 1.48], [25.0, 40.0, 15.0], 1.35f32),
            ([-0.68, 0.72, 1.35], [-30.0, 20.0, 65.0], 1.25),
            ([0.42, 0.80, 0.85], [40.0, -35.0, 20.0], 1.15),
            ([-0.48, 0.78, 1.68], [-20.0, 50.0, -40.0], 1.30),
            ([0.15, 0.85, 1.72], [15.0, -25.0, 85.0], 1.20),
        ] {
            let mut leaf = zero_mesh(
                &sfx_s("sm_blusteryleaf.vimesh"),
                "",
                pos,
                q_euler_deg(rot[0], rot[1], rot[2]),
                [sc; 3],
                0,
                2,
                [1.0, 0.14, 0.18],
                [1.0, 0.40, 0.02],
                1.0,
                1.85,
            );
            leaf.pbr_params[2] = 0.18;
            good4u_meshes.push(leaf);
        }
        good4u_meshes.push(zero_mesh(&sfx_s("sm_towersentinel_flame.vimesh"), "", [0.72, 0.35, 0.15], [0.0, 0.0, 0.0, 1.0], [2.4; 3], 5, 4, [2.2, 0.52, 0.02], [1.8, 0.14, 0.0], 0.88, 2.8));
        good4u_meshes.push(zero_mesh(&sfx_s("sm_towersentinel_flame.vimesh"), "", [-0.72, 0.35, 0.15], [0.0, 0.0, 0.0, 1.0], [2.4; 3], 5, 4, [2.2, 0.52, 0.02], [1.8, 0.14, 0.0], 0.88, 2.8));

        let scenes: Vec<(&str, Vec<ShmMeshV4>, Vec<ShmParticleV4>, Vec<String>)> = vec![
            (
                "01_summer",
                vec![
                    {
                        let mut m = zero_mesh(&em_s("rdr\\summer\\props\\dragrace_gadget.vimesh"), "dragrace_tex1.png", [0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [1.0; 3], 3, 4, [1.0, 0.06, 0.52], [0.12, 0.08, 1.0], 1.0, 2.8);
                        m.anim_time_s = 2.1;
                        m.uv_scale_pan = [1.0, 6.0, 0.0, -1.0];
                        m.bloom_rim = [1.0, 0.25];
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("dragrace_ringshadow.vimesh"), "dragrace_tex1.png", summer_hoop_center, summer_jnt_q, [0.909; 3], 3, 4, [1.0, 0.34, 0.08], [1.0, 0.04, 0.48], 0.82, 2.35);
                        m.uv_scale_pan = [1.0, 6.0, 0.0, -1.0];
                        m.bloom_rim = [1.0, 0.25];
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("sm_dragrace_ring.vimesh"), "dragrace_tex1bg.png", summer_hoop_center, summer_ring_q, [0.927; 3], 8, 4, [0.04, 0.22, 1.0], [1.0, 0.88, 0.05], 0.35, 2.05);
                        m.material_flags = MAT_FLAG_EQUATORIAL_BAND_MASK;
                        m.uv_scale_pan = [2.0, 2.0, 0.45, 0.20];
                        m
                    },
                ],
                vec![
                    { let mut p = mk_pt([1.05, 0.20, 1.15], [1.0, 0.72, 0.12], 0.92, 0.10, 0, 1, 0, 2.15, 1 << 16); p.uv_rect = [0.0, 0.0, 0.5, 0.5]; p.uv_rect_next = p.uv_rect; p },
                    { let mut p = mk_pt([-0.75, 0.30, 1.45], [1.0, 0.14, 0.58], 0.92, 0.09, 0, 1, 0, 2.15, 1 << 16); p.uv_rect = [0.5, 0.0, 1.0, 0.5]; p.uv_rect_next = p.uv_rect; p },
                    { let mut p = mk_pt([0.45, 0.55, 0.65], [0.10, 0.38, 1.0], 0.92, 0.08, 0, 1, 0, 2.25, 1 << 16); p.uv_rect = [0.0, 0.5, 0.5, 1.0]; p.uv_rect_next = p.uv_rect; p },
                    { let mut p = mk_pt([-0.35, 0.45, 1.80], [0.06, 0.85, 1.0], 0.90, 0.09, 0, 1, 0, 2.25, 1 << 16); p.uv_rect = [0.5, 0.5, 1.0, 1.0]; p.uv_rect_next = p.uv_rect; p },
                ],
                vec![sfx_s("dragrace_dots.png")],
            ),
            (
                "02_bim_bam_boom",
                vec![
                    zero_mesh(&sfx_s("s_smoke_sphere.vimesh"), "", [1.14, 0.30, 1.20], q_euler_deg(15.0, 25.0, 10.0), [0.058; 3], 4, 3, [0.97, 0.97, 0.97], [0.12, 0.10, 0.10], 0.94, 0.95),
                    zero_mesh(&sfx_s("s_smoke_sphere.vimesh"), "", [0.68, 0.25, 1.98], q_euler_deg(-20.0, 40.0, 35.0), [0.055; 3], 4, 3, [0.97, 0.97, 0.97], [0.12, 0.10, 0.10], 0.94, 0.95),
                    zero_mesh(&sfx_s("s_smoke_sphere.vimesh"), "", [-1.14, 0.30, 1.32], q_euler_deg(30.0, -15.0, 45.0), [0.058; 3], 4, 3, [0.97, 0.97, 0.97], [0.12, 0.10, 0.10], 0.94, 0.95),
                    zero_mesh(&sfx_s("s_smoke_sphere.vimesh"), "", [-0.66, 0.25, 2.02], q_euler_deg(10.0, 60.0, -20.0), [0.055; 3], 4, 3, [0.97, 0.97, 0.97], [0.12, 0.10, 0.10], 0.94, 0.95),
                    zero_mesh(&sfx_s("s_smoke_sphere.vimesh"), "", [0.00, 0.22, 2.48], q_euler_deg(-15.0, -45.0, 25.0), [0.052; 3], 4, 3, [0.97, 0.97, 0.97], [0.12, 0.10, 0.10], 0.94, 0.95),
                ],
                vec![
                    { let mut p = mk_pt([0.68, 0.45, 1.28], [1.0, 1.0, 1.0], 1.0, 0.52, 0, 1, 1, 1.05, 4 << 16); p.soft_depth_m = 0.03; p },
                    { let mut p = mk_pt([-0.68, 0.45, 1.40], [1.0, 1.0, 1.0], 1.0, 0.52, 0, 2, 1, 1.05, 4 << 16); p.soft_depth_m = 0.03; p },
                    { let mut p = mk_pt([0.0, 0.40, 1.95], [1.0, 1.0, 1.0], 1.0, 0.64, 0, 3, 1, 1.05, 4 << 16); p.soft_depth_m = 0.03; p },
                    mk_pt([0.36, 0.52, 1.62], [0.98, 0.24, 0.16], 1.0, 0.06, 8, 0, 1, 1.15, 0),
                    mk_pt([-0.38, 0.52, 1.72], [0.98, 0.88, 0.06], 1.0, 0.06, 8, 0, 1, 1.15, 0),
                    mk_pt([0.08, 0.50, 1.55], [0.10, 0.08, 0.06], 1.0, 0.05, 8, 0, 1, 1.15, 0),
                ],
                vec![sfx_s("boomer_ui_bim.png"), sfx_s("boomer_ui_bam.png"), sfx_s("boomer_ui_boom.png")],
            ),
            (
                "03_luh_dumptruck",
                vec![
                    {
                        let mut m = zero_mesh(&em_s("custom\\luh_dumptruck\\props\\radardigitgloom_gadget_move.vimesh"), "", [0.0, 0.35, 0.0], q_euler_deg(0.0, 0.0, -35.0), [1.0; 3], 0, 1, [1.0, 1.0, 1.0], [1.0, 1.0, 1.0], 1.0, 1.35);
                        m.anim_time_s = 2.0;
                        m
                    },
                    { let mut m = zero_mesh(&sfx_s("sm_vbuck_00.vimesh"), "", [0.58, 0.45, 1.18], q_euler_deg(20.0, 35.0, 15.0), [1.25; 3], 0, 2, [1.00, 0.92, 0.32], [1.0; 3], 1.0, 1.18); m.pbr_params[2] = 0.16; m },
                    { let mut m = zero_mesh(&sfx_s("sm_vbuck_01.vimesh"), "", [-0.55, 0.50, 1.30], q_euler_deg(-18.0, 40.0, -25.0), [1.25; 3], 0, 2, [1.00, 0.42, 0.68], [1.0; 3], 1.0, 1.18); m.pbr_params[2] = 0.16; m },
                    { let mut m = zero_mesh(&sfx_s("sm_vbuck_02.vimesh"), "", [0.22, 0.55, 1.52], q_euler_deg(30.0, -20.0, 40.0), [1.25; 3], 0, 2, [0.42, 1.00, 0.76], [1.0; 3], 1.0, 1.18); m.pbr_params[2] = 0.16; m },
                    { let mut m = zero_mesh(&sfx_s("sm_vbuck_03.vimesh"), "", [-0.25, 0.52, 1.64], q_euler_deg(-25.0, 15.0, 60.0), [1.25; 3], 0, 2, [0.86, 0.52, 1.00], [1.0; 3], 1.0, 1.18); m.pbr_params[2] = 0.16; m },
                    { let mut m = zero_mesh(&sfx_s("sm_vbuck_00.vimesh"), "", [0.02, 0.62, 1.82], q_euler_deg(12.0, -32.0, -18.0), [1.25; 3], 0, 2, [1.00, 0.58, 0.30], [1.0; 3], 1.0, 1.18); m.pbr_params[2] = 0.16; m },
                ],
                vec![],
                vec![],
            ),
            (
                "04_mikumiku",
                vec![
                    zero_mesh(&sfx_s("sm_miku_floor_disc.vimesh"), "miku_stage_floor.png", [0.0, 0.0, 0.02], [0.0, 0.0, 0.0, 1.0], [1.0; 3], 3, 4, [0.0, 0.72, 1.0], [0.92, 0.10, 1.0], 0.88, 2.15),
                    {
                        let mut m = zero_mesh(&sfx_s("sm_miku_speakers.vimesh"), "", [-1.00, -0.50, 0.75], q_euler_deg(90.0, 0.0, 22.0), [0.40; 3], 2, 4, [0.0, 0.91, 1.0], [1.0, 0.20, 0.88], 0.76, 1.95);
                        m.untex_glow = 0.65;
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("sm_miku_speakers.vimesh"), "", [1.00, -0.50, 0.75], q_euler_deg(90.0, 0.0, -22.0), [0.40; 3], 2, 4, [0.0, 0.91, 1.0], [1.0, 0.20, 0.88], 0.76, 1.95);
                        m.untex_glow = 0.65;
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("sm_miku_face.vimesh"), "", [0.0, 0.0, 2.05], [0.0, 0.0, 0.0, 1.0], [0.19, 0.19, 0.19], 0, 1, [1.01, 2.00, 1.88], [1.0; 3], 1.0, 2.20);
                        m.pbr_params[2] = 0.0;
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("sm_structure_surround.vimesh"), "slowfield_grid.png", [0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [0.65, 0.65, 1.0], 2, 4, [0.0, 0.97, 1.0], [1.0, 0.0, 0.90], 0.36, 1.75);
                        m.uv_scale_pan = [4.0, 2.0, 0.0, 0.28];
                        m
                    },
                ],
                vec![
                    mk_pt([0.78, 0.25, 1.62], [0.0, 0.95, 1.0], 0.95, 0.22, 0, 1, 0, 2.25, 1 << 16),
                    mk_pt([-0.78, 0.25, 1.35], [1.0, 0.18, 0.88], 0.95, 0.18, 0, 2, 0, 2.35, 1 << 16),
                ],
                vec![sfx_s("miku_star_rgb.png"), sfx_s("miku_square.png")],
            ),
            (
                "05_mikumikubeam",
                vec![
                    {
                        let mut m = zero_mesh(&sfx_s("sm_structure_surround.vimesh"), "slowfield_grid.png", [0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0], [0.45, 0.45, 1.0], 2, 4, [0.0, 1.0, 0.73], [0.18, 0.24, 1.0], 0.46, 2.25);
                        m.uv_scale_pan = [4.0, 2.0, 0.0, 0.42];
                        m
                    },
                    zero_mesh(&sfx_s("sm_miku_floor_disc.vimesh"), "miku_stage_floor.png", [0.0, 0.0, 0.02], [0.0, 0.0, 0.0, 1.0], [1.35; 3], 3, 4, [0.0, 0.92, 0.88], [0.20, 0.65, 1.0], 0.72, 2.15),
                    {
                        let mut m = zero_mesh(&sfx_s("sm_miku_num1.vimesh"), "", [0.85, 0.20, 2.02], [0.0, 0.0, 0.0, 1.0], [1.10; 3], 0, 1, [1.01, 2.00, 1.88], [1.0; 3], 1.0, 2.40);
                        m.pbr_params[2] = 0.0;
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("sm_miku_num2.vimesh"), "", [0.0, 0.20, 2.08], [0.0, 0.0, 0.0, 1.0], [1.10; 3], 0, 1, [1.01, 2.00, 1.88], [1.0; 3], 1.0, 2.40);
                        m.pbr_params[2] = 0.0;
                        m
                    },
                    {
                        let mut m = zero_mesh(&sfx_s("sm_miku_num3.vimesh"), "", [-0.85, 0.20, 2.02], [0.0, 0.0, 0.0, 1.0], [1.10; 3], 0, 1, [1.01, 2.00, 1.88], [1.0; 3], 1.0, 2.40);
                        m.pbr_params[2] = 0.0;
                        m
                    },
                ],
                vec![
                    mk_pt([0.95, 0.25, 1.38], [0.0, 0.95, 0.85], 1.0, 0.36, 0, 1, 0, 2.35, 1 << 16),
                    mk_pt([-0.95, 0.25, 1.22], [0.25, 0.65, 1.0], 1.0, 0.32, 0, 1, 0, 2.35, 1 << 16),
                    mk_pt([0.45, 0.35, 0.88], [0.04, 0.78, 0.42], 0.95, 0.28, 0, 1, 0, 2.35, 1 << 16),
                ],
                vec![sfx_s("miku_star_rgb.png")],
            ),
            (
                "06_birds_of_a_feather",
                vec![
                    {
                        let mut m = zero_mesh(&em_s("custom\\birds_of_a_feather\\props\\phantom_gadget.vimesh"), "phantom_overlay_dirty.png", [0.52, 0.22, 0.95], q_euler_deg(0.0, 14.0, 0.0), [0.95; 3], 1, 4, [0.08, 0.36, 1.00], [0.22, 1.25, 1.85], 0.82, 0.95);
                        m.uv_scale_pan = [1.0, -1.0, 0.1, 0.2];
                        m.untex_glow = 0.45;
                        m
                    },
                    zero_mesh(&sfx_s("sm_emote_phantom_ring.vimesh"), "", [0.0, 0.12, 1.05], q_euler_deg(0.0, 0.0, 90.0), [1.0; 3], 3, 4, [1.0, 1.0, 1.0], [0.0, 0.0, 0.0], 0.92, 1.95),
                    zero_mesh(&sfx_s("sm_emote_phantom_heart.vimesh"), "", [-0.52, 0.35, 1.15], q_euler_deg(0.0, 0.0, 80.0), [1.28; 3], 7, 5, [0.42, 0.015, 0.038], [1.15, 0.04, 0.09], 0.88, 1.45),
                    zero_mesh(&sfx_s("sm_heart_3d.vimesh"), "", [-0.52, 0.38, 1.15], q_euler_deg(0.0, 0.0, 80.0), [0.62; 3], 7, 1, [0.78, 0.014, 0.028], [1.35, 0.08, 0.14], 1.0, 1.65),
                ],
                {
                    let segs = 12usize;
                    let arc_pt = |t: f32| -> [f32; 3] {
                        let a = t * std::f32::consts::PI;
                        [
                            0.85 * (1.0 - 2.0 * t),
                            0.28 + 0.22 * a.sin(),
                            1.05 + 0.58 * a.sin() + 0.08 * (2.0 * a).sin(),
                        ]
                    };
                    let arc_w = |t: f32| -> f32 {
                        0.018 + 0.072 * (t * std::f32::consts::PI).sin().max(0.0).powf(0.60)
                    };
                    (0..segs)
                        .map(|k| {
                            let t0 = k as f32 / segs as f32;
                            let t1 = (k + 1) as f32 / segs as f32;
                            let mut p = mk_pt(arc_pt(t0), [1.0, 1.0, 1.0], 0.92, arc_w(t0), 6, 0, 2, 1.85, 1);
                            p.dir = arc_pt(t1);
                            p.aspect = arc_w(t1);
                            p.uv_rect = [t0, 0.0, t1, 1.0];
                            p.uv_rect_next = p.uv_rect;
                            p
                        })
                        .collect()
                },
                vec![],
            ),
            (
                "07_good_4_u",
                good4u_meshes,
                vec![
                    {
                        let mut p = mk_pt([0.42, 0.42, 0.72], [2.4, 0.85, 0.22], 0.95, 0.62, 0, 1, 0, 2.85, 1 << 16);
                        p.uv_rect = [0.375, 0.375, 0.5, 0.5];
                        p.uv_rect_next = p.uv_rect;
                        p
                    },
                    {
                        let mut p = mk_pt([-0.42, 0.42, 0.76], [2.4, 0.85, 0.22], 0.95, 0.58, 0, 1, 0, 2.85, 1 << 16);
                        p.uv_rect = [0.25, 0.375, 0.375, 0.5];
                        p.uv_rect_next = p.uv_rect;
                        p
                    },
                    mk_pt([0.0, 0.15, 0.02], [2.2, 0.32, 0.05], 0.82, 1.55, 0, 2, 4, 1.85, 1 << 16),
                ],
                vec![sfx_s("flipbook_fire_4x4.png"), sfx_s("pearl_taffy_decal.png")],
            ),
            (
                "08_office_and_dino",
                vec![
                    {
                        let mut m = zero_mesh(&em_s("rdr\\officechariot\\props\\office_chair.vimesh"), "", [0.95, 0.25, 0.0], q_euler_deg(0.0, 0.0, -28.0), [1.15; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 2.5;
                        m
                    },
                    {
                        let mut m = zero_mesh(&em_s("rdr\\lildiplodoculus\\props\\alfredo_gadget.vimesh"), "", [-0.95, 0.25, 0.0], q_euler_deg(0.0, 0.0, 35.0), [1.10; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 2.0;
                        m
                    },
                ],
                vec![],
                vec![],
            ),
            (
                "09_stateside_and_heart",
                vec![
                    zero_mesh(&em_s("custom\\stateside\\props\\sm_quatroair_left.vimesh"), "", [-0.26, 0.45, 0.14], q_euler_deg(0.0, 0.0, 42.0), [1.75; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25),
                    zero_mesh(&em_s("custom\\stateside\\props\\sm_quatroair_right.vimesh"), "", [0.26, 0.45, 0.14], q_euler_deg(0.0, 0.0, -42.0), [1.75; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25),
                    {
                        let mut m = zero_mesh(&em_s("custom\\heart_of_a_king\\props\\sunburst_heart_emote.vimesh"), "", [0.92, 0.35, 0.52], q_euler_deg(0.0, 0.0, -22.0), [1.15; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.55);
                        m.anim_time_s = 2.0;
                        m
                    },
                    zero_mesh(&sfx_s("sm_sunburst_heart_shockwave.vimesh"), "sunburst_heart.png", [0.92, 0.05, 0.92], q_euler_deg(0.0, 0.0, -22.0), [1.22; 3], 3, 4, [1.0, 0.72, 0.18], [1.0, 0.22, 0.45], 0.48, 1.95),
                ],
                vec![],
                vec![],
            ),
            (
                "10_beatzbunny_and_homer",
                vec![
                    {
                        let mut m = zero_mesh(&em_s("rdr\\beatzbunny\\props\\indiebucket_gadget.vimesh"), "", [0.78, 0.15, -0.35], [0.0, 0.0, 0.0, 1.0], [1.05; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 5.0;
                        m
                    },
                    zero_mesh(&sfx_s("sm_indie_bunny.vimesh"), "", [1.26, 0.35, 1.68], q_euler_deg(0.0, 0.0, 82.0), [0.65; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.35),
                    zero_mesh(&sfx_s("sm_indie_carrot.vimesh"), "", [0.80, 0.40, 1.90], q_euler_deg(0.0, 0.0, 12.0), [0.62; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.35),
                    zero_mesh(&sfx_s("sm_indie_heart.vimesh"), "", [0.38, 0.35, 1.66], q_euler_deg(0.0, 0.0, 96.0), [0.62; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.35),
                    {
                        let mut m = zero_mesh(&em_s("rdr\\iamevilhomer\\props\\silentnovel_gadget.vimesh"), "", [-0.88, 0.45, 0.98], q_euler_deg(0.0, 0.0, 20.0), [1.45; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 1.0;
                        m
                    },
                    zero_mesh(&sfx_s("sm_silentnovel_sprinkle.vimesh"), "", [-0.65, 0.65, 1.38], q_euler_deg(35.0, 20.0, 45.0), [0.35; 3], 0, 1, [0.82, 0.06, 0.19], [1.0; 3], 1.0, 1.05),
                    zero_mesh(&sfx_s("sm_silentnovel_sprinkle.vimesh"), "", [-1.08, 0.65, 1.32], q_euler_deg(-25.0, 40.0, 15.0), [0.35; 3], 0, 1, [0.00, 0.51, 1.00], [1.0; 3], 1.0, 1.05),
                    zero_mesh(&sfx_s("sm_silentnovel_sprinkle.vimesh"), "", [-0.85, 0.62, 1.52], q_euler_deg(15.0, -30.0, 75.0), [0.35; 3], 0, 1, [1.00, 0.78, 0.00], [1.0; 3], 1.0, 1.05),
                ],
                vec![],
                vec![],
            ),
            (
                "11_im_a_mystery_249bones",
                vec![
                    {
                        // t=0.50s exercises bones 4..86 (blue void torus rings)
                        let mut m = zero_mesh(&em_s("custom\\im_a_mystery\\props\\voidredemption_gadget.vimesh"), "", [-0.20, 0.80, 1.50], [0.0, 0.0, 0.0, 1.0], [1.45; 3], 3, 4, [0.00, 0.34, 1.00], [0.22, 0.88, 1.00], 0.95, 2.60);
                        m.anim_time_s = 0.50;
                        m
                    },
                    {
                        // t=4.25s exercises high bone indices 130..191 (>128, proving full 256-bone GPU skinning!)
                        let mut m = zero_mesh(&em_s("custom\\im_a_mystery\\props\\voidredemption_gadget.vimesh"), "", [-0.62, 1.05, 1.85], [0.0, 0.0, 0.0, 1.0], [1.45; 3], 3, 4, [1.00, 0.18, 0.68], [0.22, 0.88, 1.00], 0.95, 2.60);
                        m.anim_time_s = 4.25;
                        m
                    },
                    zero_mesh(&sfx_s("sm_voidredemption_spiral.vimesh"), "", [0.0, 0.55, 1.15], q_euler_deg(85.0, 0.0, 0.0), [1.55; 3], 3, 4, [0.20, 0.65, 1.00], [1.00, 0.22, 0.88], 0.90, 2.60),
                ],
                vec![],
                vec![],
            ),
            (
                "12_instruments_and_props",
                vec![
                    {
                        let mut m = zero_mesh(&em_s("rdr\\sadtrombone\\props\\trombone.vimesh"), "", [1.48, 0.30, 1.12], q_euler_deg(12.0, 0.0, 72.0), [0.92; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 2.0;
                        m
                    },
                    zero_mesh(&em_s("rdr\\phoneitin\\props\\sm_epic_sax.vimesh"), "", [0.62, 0.52, 1.12], q_euler_deg(0.0, 0.0, -55.0), [1.40; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25),
                    {
                        let mut m = zero_mesh(&em_s("rdr\\pekorap\\props\\dryerpawn_gadget_a.vimesh"), "", [-0.62, 0.05, 0.65], q_euler_deg(0.0, 0.0, 18.0), [1.55; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 1.0;
                        m
                    },
                    {
                        let mut m = zero_mesh(&em_s("rdr\\tvoff\\props\\mustardrocket_gadget.vimesh"), "", [-1.52, 0.35, 0.52], q_euler_deg(0.0, 0.0, 48.0), [0.95; 3], 0, 1, [1.0; 3], [1.0; 3], 1.0, 1.25);
                        m.anim_time_s = 2.0;
                        m
                    },
                ],
                vec![],
                vec![],
            ),
        ];

        // SAFETY: self-contained D3D12 offscreen render & readback test against `host.device`.
        unsafe {
            let queue: ID3D12CommandQueue = dev
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let evt = CreateEventW(None, false, false, None).unwrap();
            let mut fval = 1u64;

            let color_tex = make_tex2d(dev, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, None).unwrap();
            let depth_tex = make_tex2d(dev, w, h, DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, None).unwrap();

            let up_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
            let rb_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
            let c_pitch = ((w * 8 + 255) & !255) as usize;
            let d_pitch = ((w * 4 + 255) & !255) as usize;
            let make_buf = |hp: &D3D12_HEAP_PROPERTIES, sz: usize, st: D3D12_RESOURCE_STATES| -> ID3D12Resource {
                let d = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: sz as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                };
                let mut r = None;
                dev.CreateCommittedResource(hp, D3D12_HEAP_FLAG_NONE, &d, st, None, &mut r).unwrap();
                r.unwrap()
            };
            let c_up = make_buf(&up_heap, c_pitch * h as usize, D3D12_RESOURCE_STATE_GENERIC_READ);
            let d_up = make_buf(&up_heap, d_pitch * h as usize, D3D12_RESOURCE_STATE_GENERIC_READ);
            let rb = make_buf(&rb_heap, c_pitch * h as usize, D3D12_RESOURCE_STATE_COPY_DEST);

            let mut p = std::ptr::null_mut();
            c_up.Map(0, None, Some(&mut p)).unwrap();
            for y in 0..h as usize {
                let src = &color_f16[y * w as usize * 4..(y + 1) * w as usize * 4];
                std::ptr::copy_nonoverlapping(src.as_ptr().cast::<u8>(), p.cast::<u8>().add(y * c_pitch), w as usize * 8);
            }
            c_up.Unmap(0, None);
            d_up.Map(0, None, Some(&mut p)).unwrap();
            for y in 0..h as usize {
                let src = &depth_f32[y * w as usize..(y + 1) * w as usize];
                std::ptr::copy_nonoverlapping(src.as_ptr().cast::<u8>(), p.cast::<u8>().add(y * d_pitch), w as usize * 4);
            }
            d_up.Unmap(0, None);

            let f16_to_f32 = |hv: u16| -> f32 {
                let s = ((hv >> 15) & 1) as u32;
                let e = ((hv >> 10) & 0x1F) as i32;
                let m = (hv & 0x3FF) as u32;
                if e == 0 {
                    0.0
                } else if e == 31 {
                    f32::from_bits((s << 31) | 0x7F80_0000)
                } else {
                    f32::from_bits((s << 31) | (((e - 15 + 127) as u32) << 23) | (m << 13))
                }
            };

            for (name, meshes, particles, fx_textures) in scenes {
                let hlist = host.new_list().unwrap();
                let cl = &hlist.list;
                let copy_tex = |dst: &ID3D12Resource, src: &ID3D12Resource, fmt: DXGI_FORMAT, pitch: usize| {
                    let dst_l = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(dst),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let src_l = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(src),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: fmt, Width: w, Height: h, Depth: 1, RowPitch: pitch as u32 },
                            },
                        },
                    };
                    cl.CopyTextureRegion(&dst_l, 0, 0, 0, &src_l, None);
                };
                copy_tex(&color_tex, &c_up, DXGI_FORMAT_R16G16B16A16_FLOAT, c_pitch);
                copy_tex(&depth_tex, &d_up, DXGI_FORMAT_R32_FLOAT, d_pitch);
                let b_srv = [
                    whole_texture(&color_tex, [SYNC_ALL, SYNC_ALL_SHADING], [ACCESS_COMMON, ACCESS_SHADER_RESOURCE], [LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE]),
                    whole_texture(&depth_tex, [SYNC_ALL, SYNC_ALL_SHADING], [ACCESS_COMMON, ACCESS_SHADER_RESOURCE], [LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE]),
                ];
                crate::barriers::record_textures(cl, &b_srv);

                let snap = SceneSnap {
                    shm_version: 4,
                    enable_bloom: true,
                    fov_deg,
                    time_s: 1.5,
                    ground_z: 0.0,
                    cache_gen: 1,
                    cam_pos,
                    cam_fwd,
                    cam_right,
                    cam_up,
                    sun_dir: [-0.45, 0.55, 0.70],
                    sun_rgb: [1.3, 1.24, 1.12],
                    amb_rgb: [0.35, 0.42, 0.56],
                    bloom_strength: 0.32,
                    bloom_threshold: 1.05,
                    exposure_bias: 1.0,
                    ped_ground_pos: [0.0, 0.0, 0.0],
                    meshes,
                    particles,
                    fx_textures,
                };
                let mut dstate = crate::draw::State::default();
                let out = compose_snap(&hlist, &mut dstate, &color_tex, &depth_tex, None, [w, h], [near, far], fov_deg.to_radians(), [0.0, 0.0], 1.0, true, false, &snap)
                    .expect("compose_snap returned None");

                crate::barriers::record_textures(
                    cl,
                    &[whole_texture(
                        &out.color,
                        [SYNC_ALL, SYNC_COPY],
                        [ACCESS_SHADER_RESOURCE, ACCESS_COPY_SOURCE],
                        [LAYOUT_SHADER_RESOURCE, LAYOUT_COPY_SOURCE],
                    )],
                );
                let dst_l = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&rb),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R16G16B16A16_FLOAT, Width: w, Height: h, Depth: 1, RowPitch: c_pitch as u32 },
                        },
                    },
                };
                let src_l = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&out.color),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                cl.CopyTextureRegion(&dst_l, 0, 0, 0, &src_l, None);
                crate::barriers::record_textures(
                    cl,
                    &[whole_texture(
                        &out.color,
                        [SYNC_COPY, SYNC_ALL],
                        [ACCESS_COPY_SOURCE, ACCESS_SHADER_RESOURCE],
                        [LAYOUT_COPY_SOURCE, LAYOUT_SHADER_RESOURCE],
                    )],
                );
                let b_rst = [
                    whole_texture(&color_tex, [SYNC_ALL_SHADING, SYNC_ALL], [ACCESS_SHADER_RESOURCE, ACCESS_COMMON], [LAYOUT_SHADER_RESOURCE, LAYOUT_COMMON]),
                    whole_texture(&depth_tex, [SYNC_ALL_SHADING, SYNC_ALL], [ACCESS_SHADER_RESOURCE, ACCESS_COMMON], [LAYOUT_SHADER_RESOURCE, LAYOUT_COMMON]),
                ];
                crate::barriers::record_textures(cl, &b_rst);
                cl.Close().unwrap();
                let raw_cl: ID3D12CommandList = cl.cast().unwrap();
                queue.ExecuteCommandLists(&[Some(raw_cl)]);
                queue.Signal(&fence, fval).unwrap();
                fence.SetEventOnCompletion(fval, evt).unwrap();
                assert_eq!(WaitForSingleObject(evt, 15_000), windows::Win32::Foundation::WAIT_OBJECT_0);
                fval += 1;
                drop(hlist);

                let mut rp = std::ptr::null_mut();
                rb.Map(0, None, Some(&mut rp)).unwrap();
                let mut ppm = Vec::with_capacity(32 + (w * h * 3) as usize);
                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                for y in 0..h as usize {
                    let row = std::slice::from_raw_parts(rp.cast::<u8>().add(y * c_pitch).cast::<u16>(), w as usize * 4);
                    for x in 0..w as usize {
                        for c in 0..3 {
                            let lin = f16_to_f32(row[x * 4 + c]).max(0.0);
                            let tm = (lin * (2.51 * lin + 0.03)) / (lin * (2.43 * lin + 0.59) + 0.14);
                            ppm.push((tm.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0 + 0.5) as u8);
                        }
                    }
                }
                rb.Unmap(0, None);
                let out_path = out_dir.join(format!("{name}.ppm"));
                std::fs::write(&out_path, &ppm).unwrap();
                println!("wrote {}", out_path.display());
            }
            let _ = windows::Win32::Foundation::CloseHandle(evt);
        }
    }

    #[test]
    fn prewarm_state_matches_device_and_waits_for_in_progress() {
        let slot = Arc::new(Mutex::new(PrewarmState::<u32>::Ready {
            device_ptr: 0x1000,
            built: Some(42),
        }));
        let cv = Arc::new(Condvar::new());

        // Different device pointer must not consume the cached result.
        let mut built_other = false;
        let other = take_or_build_with(&slot, &cv, 0x2000, || {
            built_other = true;
            Some(99)
        });
        assert_eq!(other, Some(99));
        assert!(built_other);

        // Matching device pointer consumes the prewarmed value once without rebuilding.
        let mut built_match = false;
        let hit = take_or_build_with(&slot, &cv, 0x1000, || {
            built_match = true;
            Some(7)
        });
        assert_eq!(hit, Some(42));
        assert!(!built_match);

        // Once taken, subsequent callers fall back to building directly.
        let after = take_or_build_with(&slot, &cv, 0x1000, || Some(7));
        assert_eq!(after, Some(7));

        // Matching `InProgress` blocks until background work publishes `Ready`.
        *slot.lock().unwrap() = PrewarmState::InProgress(0x3000);
        let slot_bg = Arc::clone(&slot);
        let cv_bg = Arc::clone(&cv);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            *slot_bg.lock().unwrap() = PrewarmState::Ready { device_ptr: 0x3000, built: Some(123) };
            cv_bg.notify_all();
        });
        let waited = take_or_build_with(&slot, &cv, 0x3000, || panic!("should reuse in-progress prewarm"));
        assert_eq!(waited, Some(123));
        handle.join().unwrap();
    }
}

