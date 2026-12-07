//! Heaps, committed and placed resources, and resource sizes.
//!
//! Heaps and resources are host memory and a resource's GPU address is its
//! CPU address, as on the console; textures also get a host copy, and
//! buffers a host copy when a draw reads them (`shadow`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use victory_formats::texture;

use crate::object::{
    self, E_INVALIDARG, E_OUTOFMEMORY, HEAP, HRESULT, Iid, Object, RESOURCE, S_OK, Table, This,
    guid,
};

#[cfg(windows)]
mod demote;
#[cfg(windows)]
mod park;

/// Since the start, by `VICTORY_TEX_PARK=2`: copies parked and their bytes,
/// copies brought back to the card and their bytes (`crate::pool`'s line).
#[cfg(windows)]
pub(crate) use park::MOVES as PARK_MOVES;

/// `VICTORY_TEX_PARK_CHECK=1` (off by default; counted always, said with
/// the park's line): what proves that no slot shows a host copy before its
/// bytes are in. Since the start, by the indices below.
#[cfg(windows)]
pub(crate) static PARK_CHECK: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
#[cfg(windows)]
pub(crate) const CHECK_MOVED_EARLY: usize = 0;
#[cfg(windows)]
pub(crate) const CHECK_OTHER_EARLY: usize = 1;
#[cfg(windows)]
pub(crate) const CHECK_DEFERRED: usize = 2;
#[cfg(windows)]
pub(crate) const CHECK_FLIPPED: usize = 3;

/// Whether title texture `this`'s host copy was moved whole and its new
/// copy is not known shown yet ([`Hosted::moved`]).
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn park_moved(this: This) -> bool {
    !this.is_null() && resource(this).host.moved.load(std::sync::atomic::Ordering::Relaxed)
}

/// A slot was made again from the moved copy of title texture `this` after
/// its upload had run: later slots of it may be made at once.
#[cfg(windows)]
pub(crate) fn park_moved_shown(this: This) {
    if !this.is_null() {
        resource(this).host.moved.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// [`PARK_CHECK`]: a slot of title texture `this` is made at once from its
/// host copy; counted when no upload has filled that copy yet.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn park_check_at_once(this: This) {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return;
    }
    let Some(copy) = made_copy(this) else { return };
    if copy.holds.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        return;
    }
    let i = if park_moved(this) { CHECK_MOVED_EARLY } else { CHECK_OTHER_EARLY };
    PARK_CHECK[i].fetch_add(1, Relaxed);
}

/// Since the start, with `VICTORY_TEX_PARK=1` (`crate::pool::park_on`):
/// textures the card had no room for whose whole copy was let be made (in a
/// card hole, else parked); those that could not be ([`park_admit`]).
#[cfg(windows)]
pub(crate) static PARK_ADMITS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether title texture `this`, which the card has no room for, may have its
/// whole host copy (the levels its views show) made now with `VICTORY_TEX_PARK=1`.
#[cfg(windows)]
pub(crate) fn park_admit(this: This) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let ok = !this.is_null() && !(alias_share() && is_aliased(this)) && {
        let r = resource(this);
        r.host.small.load(Relaxed) == 0 && parkable(&r.desc, r.host.clear.is_some(), crate::tiles::wanted())
    };
    PARK_ADMITS[usize::from(!ok)].fetch_add(1, Relaxed);
    ok
}

/// [`park_admit`]'s test of a texture by its description.
#[cfg(windows)]
fn parkable(desc: &ResourceDesc, clear: bool, tiles: bool) -> bool {
    fills(desc)
        && desc.sample_count <= 1
        && !clear
        && !tiles
        && texture_layout(desc).is_some_and(|t| !t.planes[0].layout.desc.swizzle.xor())
}

/// The interfaces every device child also answers for.
pub(crate) const PAGEABLE_IIDS: [Iid; 3] = [
    guid(
        0x63ee58fb,
        0x1268,
        0x4835,
        [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6],
    ),
    guid(
        0x905db94b,
        0xa00c,
        0x4140,
        [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57],
    ),
    guid(
        0xc4fec28f,
        0x7966,
        0x4e95,
        [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8],
    ),
];
const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x6b3b2502,
        0x6e51,
        0x45b3,
        [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];
const RESOURCE_IIDS: [Iid; 4] = [
    guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const KIB_64: u64 = 64 << 10;
const MIB_4: u64 = 4 << 20;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapProperties {
    kind: u32,
    cpu_pages: u32,
    pool: u32,
    creation_nodes: u32,
    visible_nodes: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapDesc {
    size: u64,
    properties: HeapProperties,
    alignment: u64,
    flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

#[cfg(windows)]
impl ResourceDesc {
    /// The texture of this one's levels from `base` on.
    fn levels_from(&self, base: u32) -> ResourceDesc {
        let mut d = *self;
        if base > 0 {
            d.width = (d.width >> base).max(1);
            d.height = (d.height >> base).max(1);
            d.mip_levels -= base as u16;
        }
        d
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo {
    size: u64,
    alignment: u64,
}

#[cfg(test)]
pub(crate) fn readback_test_descriptions() -> (HeapProperties, ResourceDesc) {
    (
        HeapProperties { kind: 1, cpu_pages: 0, pool: 0, creation_nodes: 0, visible_nodes: 0 },
        ResourceDesc {
            dimension: 3, alignment: 0, width: 256, height: 256, depth_or_array_size: 1,
            mip_levels: 1, format: 41, sample_count: 1, sample_quality: 0, layout: 0, flags: 4,
        },
    )
}

const _: () = assert!(size_of::<HeapProperties>() == 20);
const _: () = assert!(size_of::<HeapDesc>() == 48);
// normal_placed (descriptor.rs) clears the padding words on either side of these spans.
const _: () = assert!(std::mem::offset_of!(ResourceDesc, alignment) == 8);
const _: () = assert!(std::mem::offset_of!(ResourceDesc, flags) == 48);
const _: () = assert!(size_of::<ResourceDesc>() == 56);

const BUFFER: u32 = 1;
const TEXTURE_3D: u32 = 4;

/// Bytes per element and the element's width in texels (4 for block
/// compression), by DXGI format number. `None` for 1-bit and video
/// formats. The console adds 116/117 (10-bit float color), 118-120 (16-bit
/// depth with 8-bit stencil, two planes: 3 bytes per texel), 189 (signed
/// 10-bit color), 190 (two 4-bit channels) and 191 (24/8 color).
pub(crate) fn element(format: u32) -> Option<(u64, u64)> {
    Some(match format {
        1..=4 => (16, 1),
        5..=8 => (12, 1),
        9..=22 => (8, 1),
        23..=47 | 67 | 87..=93 | 116 | 117 | 189 | 191 => (4, 1),
        118..=120 => (3, 1),
        48..=59 | 68 | 69 | 85 | 86 | 115 => (2, 1),
        60..=65 | 190 => (1, 1),
        70..=72 | 79..=81 => (8, 4),
        73..=78 | 82..=84 | 94..=99 => (16, 4),
        _ => return None,
    })
}

/// Bytes, width and height of one complete storage block. Packed RGB
/// shares two color components across two adjacent texels on the same row.
fn texel_block(format: u32) -> Option<(u64, u64, u64)> {
    if matches!(format, 68 | 69) {
        return Some((4, 2, 1));
    }
    let (bytes, block) = element(format)?;
    Some((bytes, block, block))
}

/// A texture's layout in console memory, as the console's layout library
/// gives it (`victory-hle`'s `xg` serves the same): the description's
/// layout field is `0x100 | swizzle mode`, 1 linear, 0 the library's pick,
/// 2 and 3 the 64 KiB standard mode (`texture::layout_swizzle`).
pub(crate) fn texture_layout(desc: &ResourceDesc) -> Option<texture::Texture> {
    use texture::{Dimension, TextureDesc};
    const TEXTURE_1D: u32 = 2;
    const TEXTURE_2D: u32 = 3;
    let dimension = match desc.dimension {
        TEXTURE_1D => Dimension::Tex1d,
        TEXTURE_2D => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return None,
    };
    let swizzle = texture::layout_swizzle(dimension, desc.layout, desc.flags)?;
    texture::Texture::new(&TextureDesc {
        dimension,
        width: u32::try_from(desc.width).ok()?,
        height: desc.height,
        depth_or_array: u32::from(desc.depth_or_array_size),
        mips: u32::from(desc.mip_levels),
        format: desc.format,
        samples: desc.sample_count.max(1),
        swizzle,
    })
    .ok()
}

/// The layout of the first console texture plane, moved from the full layout.
#[cfg(windows)]
pub(crate) fn first_texture_plane_layout(desc: &ResourceDesc) -> Option<texture::Layout> {
    texture_layout(desc)?.planes.into_iter().next().map(|plane| plane.layout)
}

/// Bytes and alignment a resource takes: buffers their width (64 KiB
/// aligned), textures their console layout (formats it does not know:
/// every mip of every array slice and sample, packed, 64 KiB aligned),
/// rounded up to the alignment.
fn footprint(desc: &ResourceDesc) -> Option<AllocationInfo> {
    if desc.dimension != BUFFER
        && let Some(t) = texture_layout(desc)
    {
        return layout_footprint(desc, &t);
    }
    let bytes = if desc.dimension == BUFFER {
        desc.width
    } else {
        let (element, block_width, block_height) = texel_block(desc.format)?;
        let (depth, slices) = if desc.dimension == TEXTURE_3D {
            (u64::from(desc.depth_or_array_size), 1)
        } else {
            (1, u64::from(desc.depth_or_array_size))
        };
        let height = u64::from(desc.height);
        let mips = mip_count(desc);
        let mut chain = 0u64;
        for mip in 0..mips.min(64) {
            let w = (desc.width >> mip).max(1).div_ceil(block_width);
            let h = (height >> mip).max(1).div_ceil(block_height);
            let d = (depth >> mip).max(1);
            chain = chain.checked_add(w.checked_mul(h)?.checked_mul(d)?.checked_mul(element)?)?;
        }
        chain
            .checked_mul(slices)?
            .checked_mul(u64::from(desc.sample_count.max(1)))?
    };
    if bytes == 0 {
        return None;
    }
    let minimum = if desc.sample_count > 1 { MIB_4 } else { KIB_64 };
    let alignment = desc.alignment.max(minimum);
    if !alignment.is_power_of_two() {
        return None;
    }
    Some(AllocationInfo {
        size: bytes.checked_next_multiple_of(KIB_64)?,
        alignment,
    })
}

/// The known console layout's alignment, including any larger requested
/// alignment. Unknown formats can use the generic size estimate for resource
/// allocation, but the estimate cannot prove that title memory is absent.
fn layout_footprint(desc: &ResourceDesc, layout: &texture::Texture) -> Option<AllocationInfo> {
    let alignment = desc.alignment.max(layout.alignment);
    if !alignment.is_power_of_two() {
        return None;
    }
    Some(AllocationInfo { size: layout.size.checked_next_multiple_of(alignment)?, alignment })
}

/// A format as the host has it. The console's 16-bit depth with stencil
/// (and its typeless views) has no PC format: the 24-bit ones stand in.
pub(crate) fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// The format of a texture the host GPU renders to or writes as unordered
/// access, for the title's `format`. The console's GPU does both with the
/// 16-bit colour formats B5G5R5A1 (86) and B4G4R4A4 (115), and
/// the title has full-screen targets in both; a host that refuses either use
/// (NVIDIA) refused the whole texture, so every pass that wrote it drew
/// nothing. There 8-bit RGBA stands in: the same channels in the same
/// order, every 4-bit level exact and every 5-bit level within 1/510.
/// The title also renders to R9G9B9E5 (67), which no PC GPU does: 16-bit
/// float RGBA stands in, with at least R9G9B9E5's precision and range.
/// The title's pipelines and views of such targets name the stand-in too
/// ([`view_format`], the host view checks).
/// shortcut: copies between such a target and a texture the title fills
/// itself in the 16-bit format are skipped ([`stands_in`]); convert them
/// if a pass turns out to need one.
pub(crate) fn target_format(format: u32) -> u32 {
    const STAND_INS: [(u32, u32); 3] = [(86, 28), (115, 28), (67, 10)];
    let Some(i) = STAND_INS.iter().position(|&(f, _)| f == format) else {
        return format;
    };
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::*;
        static REFUSED: std::sync::OnceLock<[bool; 3]> = std::sync::OnceLock::new();
        let refused = REFUSED.get_or_init(|| {
            STAND_INS.map(|(f, to)| {
                let Some(host) = crate::host::host() else {
                    return false;
                };
                let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
                    Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(f as i32),
                    ..Default::default()
                };
                // SAFETY: a plain query into our own structure.
                let asked = unsafe {
                    host.device.CheckFeatureSupport(
                        D3D12_FEATURE_FORMAT_SUPPORT,
                        (&raw mut support).cast(),
                        size_of_val(&support) as u32,
                    )
                };
                let both = D3D12_FORMAT_SUPPORT1_RENDER_TARGET.0
                    | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0;
                let refused = asked.is_err() || support.Support1.0 & both != both;
                if refused {
                    tracing::info!(format = f, stand_in = to, "the host does not render to this format: a stand-in is used");
                }
                refused
            })
        });
        if refused[i] {
            return STAND_INS[i].1;
        }
    }
    format
}

/// Whether the host copy of the title texture `this` is in a stand-in
/// format ([`target_format`]): its texels are not laid out as the title's.
#[cfg(windows)]
pub(crate) fn stands_in(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    let own = pc_format(resource(this).desc.format);
    target_format(own) != own
        && host_resource(this)
            // SAFETY: a live resource.
            .is_some_and(|host| unsafe { host.GetDesc() }.Format.0 as u32 == target_format(own))
}

/// Depth textures the title also asks unordered access for (the console
/// allows both; the host copy loses the unordered access): how many were
/// made, and how often such a texture was bound as the depth target,
/// cleared as depth, and asked for an unordered access view the host could
/// not give. Measured to decide what such textures need (a colour twin, or
/// to be colour textures altogether).
pub(crate) static DEPTH_UNORDERED: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Whether the title asked for both depth and unordered access for `this`.
#[cfg(windows)]
pub(crate) fn depth_and_unordered(this: This) -> bool {
    !this.is_null() && resource(this).desc.flags & 6 == 6
}

/// The colour twin of a depth texture the title also writes as unordered
/// access. The console allows both on one texture; the host gives a depth
/// texture no unordered access, so shaders write a colour texture of the
/// same size and format family instead, and one is copied into the other
/// when a side is used after the other was written
/// (`HostList::twin_use`).
/// shortcut: whole textures are copied, not the mips and slices written.
/// A depth texture with a stencil plane gets a twin for each plane (
/// the title's tiled lighting writes each pixel's material class into
/// the depth plane and masks into the stencil plane, then draws each class
/// with the depth test "equal"): the stencil plane's is copied through a
/// buffer, the depth plane's is drawn into the plane by a pass of ours
/// (`HostList::pass_plane`). Unordered access views of a multisampled
/// texture stay null.
#[cfg(windows)]
pub(crate) struct Twin {
    /// The colour texture and the state it is in, as a host copy's.
    pub(crate) colour: std::sync::Arc<HostTexture>,
    /// Which side lacks what the other was written last, after the lists
    /// submitted so far: bit 0 the depth texture, bit 1 the twin.
    pub(crate) behind: std::sync::atomic::AtomicU32,
    /// For a depth texture with a stencil plane, `colour` is the twin of
    /// that plane (8 bits a texel) and this the buffer the two are copied
    /// through: no colour format shares a family with a depth-stencil
    /// format, but the host copies between a buffer and one plane.
    pub(crate) through: Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
    /// Cached copyable subresource footprints for `through` (`gamingwithhomie/larp` 77e4810),
    /// computed once at twin creation instead of calling `GetDesc` + `GetCopyableFootprints`
    /// and heap-allocating on every stencil-twin copy.
    pub(crate) through_rows: Box<[windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT]>,
    /// For a depth texture with a stencil plane: the twin of its depth
    /// plane, 16 bits a texel for the console's 16-bit depth-stencil
    /// formats and a 32-bit float otherwise. No host colour format holds
    /// the bits of a 24-bit depth plane, so the two are not copied: a pass
    /// draws the twin into the plane.
    pub(crate) plane: Option<std::sync::Arc<HostTexture>>,
    /// Immutable SRVs of the depth-plane twin, created on its first draw.
    pub(crate) plane_views: std::sync::Mutex<Option<windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap>>,
}

#[cfg(windows)]
impl Drop for Twin {
    fn drop(&mut self) {
        TWINS[0].fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Colour twins alive, depth textures with unordered access left without
/// one, and the copies recorded into depth textures and into twins since
/// the last frame-rate line.
#[cfg(windows)]
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Depth planes drawn from their twins by the pass since the last
/// frame-rate line; and since the start, how often a depth plane's twin
/// lacked what was written to the plane (not given to it), and how often a
/// depth plane was used in the list that had written its twin, before the
/// pass (which runs when the list closes).
#[cfg(windows)]
pub(crate) static PLANES: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Whether title texture `this` already has a lazily allocated colour twin.
#[cfg(windows)]
pub(crate) fn has_twin(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    if !lazy_twins() {
        // Made at the first question, so no sync into the twin is skipped
        // (a twin made later started from stale content: block artifacts).
        return ensure_twin(this).is_some();
    }
    let r = resource(this);
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    made.as_ref().is_some_and(|(_, twin)| twin.is_some())
}

/// `VICTORY_LAZY_TWINS=1`: a depth texture's colour twin is made only when a
/// view first needs it, and syncs into it are skipped until then.
#[cfg(windows)]
fn lazy_twins() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAZY_TWINS").is_some_and(|v| v == "1"))
}

/// Ensures title texture `this`'s depth-UAV colour twin is allocated if eligible.
#[cfg(windows)]
fn ensure_twin(this: This) -> Option<std::sync::Arc<Twin>> {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return None;
    }
    // Ensure the primary host texture exists first.
    let _ = hosted(this, true)?;
    let r = resource(this);
    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    let (host, twin) = made.as_mut()?;
    if let Some(existing) = twin.as_ref() {
        return Some(existing.clone());
    }
    if r.host.twin_tried.swap(true, Relaxed) {
        return None;
    }
    let created = twin_texture(&r.desc, &host.texture);
    if r.desc.flags & 6 == 6 {
        tracing::info!(
            resource = ?this,
            desc = ?r.desc,
            twin = created.is_some(),
            "depth texture with unordered access (lazy twin)"
        );
    }
    *twin = created.clone();
    created
}

/// The colour twin of title texture `this`, if it has one (allocated lazily on
/// first UAV use).
#[cfg(windows)]
pub(crate) fn twin(this: This) -> Option<std::sync::Arc<Twin>> {
    ensure_twin(this)
}

/// The twin's texture, for the unordered access views of `this`.
#[cfg(windows)]
pub(crate) fn twin_resource(
    this: This,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let twin = ensure_twin(this)?;
    Some(twin.colour.texture.clone())
}

/// The texture of the twin of the depth plane of `this`, a depth texture
/// with a stencil plane, for the unordered access views of that plane.
#[cfg(windows)]
pub(crate) fn twin_plane_resource(
    this: This,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let twin = ensure_twin(this)?;
    twin.plane.as_ref().map(|p| p.texture.clone())
}

/// The colour twin for a texture described by `desc` whose host copy is
/// `depth`, if the title asks for depth and unordered access both and the
/// host can copy between the two: the same size, mips and slices in the
/// depth format's typeless family (R16 for 16-bit depth, R32 for 32-bit),
/// or R8 for the stencil plane of a format that has one, with unordered
/// access only. A format with a stencil plane gets a twin for its depth
/// plane too, R16 for the console's 16-bit depth-stencil formats and R32
/// otherwise. `VICTORY_DEPTH_TWINS=0` makes none (such views stay null),
/// `VICTORY_DEPTH_TWINS=stencil` only those of formats with a stencil
/// plane, `VICTORY_DEPTH_TWINS=nodepth` none for the depth planes of such
/// formats.
#[cfg(windows)]
fn twin_texture(
    desc: &ResourceDesc,
    depth: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) -> Option<std::sync::Arc<Twin>> {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    const DEPTH_AND_UNORDERED: u32 = 6;
    const UNORDERED: u32 = 4;
    const UNORDERED_ACCESS: u32 = 0x8;
    // R32 and R16 typeless: the families of the depth formats of one plane.
    const ONE_PLANE: [u32; 2] = [39, 53];
    if desc.dimension == BUFFER || desc.flags & DEPTH_AND_UNORDERED != DEPTH_AND_UNORDERED {
        return None;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_DEPTH_TWINS").is_none_or(|v| v != "0")) {
        return None;
    }
    // R32G8X24 and R24G8 typeless: depth with a stencil plane, whose twin
    // is R8 typeless.
    const WITH_STENCIL: [u32; 2] = [19, 44];
    const R8_TYPELESS: u32 = 60;
    let typeless = family(pc_format(desc.format));
    let stencil = WITH_STENCIL.contains(&typeless);
    static STENCIL_ONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let stencil_only = *STENCIL_ONLY
        .get_or_init(|| std::env::var_os("VICTORY_DEPTH_TWINS").is_some_and(|v| v == "stencil"));
    if !stencil && stencil_only {
        return None;
    }
    if !(stencil || ONE_PLANE.contains(&typeless)) || desc.sample_count > 1 {
        TWINS[1].fetch_add(1, Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags = UNORDERED;
    d.format = if stencil { R8_TYPELESS } else { typeless };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: the description has the host layout, as in `host_texture`;
    // the out pointer is ours.
    let made = unsafe {
        host.device.CreateCommittedResource(
            &heap,
            crate::host::not_resident(),
            (&raw const d).cast(),
            D3D12_RESOURCE_STATES(UNORDERED_ACCESS as i32),
            None,
            &mut texture,
        )
    };
    if let Err(e) = made {
        tracing::warn!(error = %e, desc = ?d, "no colour twin for a depth texture");
    }
    let Some(texture) = texture else {
        TWINS[1].fetch_add(1, Relaxed);
        return None;
    };
    let _ = crate::host::resident_soon(&host.device, &texture, false);
    crate::host::hot(&host.device, &texture);
    crate::host::name(&texture, || {
        format!("depth twin {}x{} f{}", d.width, d.height, d.format)
    });
    crate::cardledger::made(&host.device, &texture, crate::cardledger::Kind::TwinTexture);
    // The buffer a stencil plane and its twin are copied through: as big
    // as the plane's mips and slices laid out for a copy (they follow the
    // depth plane's in the texture's subresources).
    let (through, through_rows) = if stencil {
        // SAFETY: a live texture.
        let of = unsafe { depth.GetDesc() };
        let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
        let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
        let mut bytes = 0;
        // SAFETY: a plain query writing `planes` footprints; the out pointers are ours.
        unsafe {
            host.device.GetCopyableFootprints(
                &of,
                planes,
                planes,
                0,
                Some(rows.as_mut_ptr()),
                None,
                None,
                Some(&mut bytes),
            );
        }
        let Some(buffer) = host.uav_buffer(bytes) else {
            TWINS[1].fetch_add(1, Relaxed);
            return None;
        };
        crate::cardledger::retag(&buffer, crate::cardledger::Kind::TwinTexture);
        (Some(buffer), rows.into_boxed_slice())
    } else {
        (None, Vec::new().into_boxed_slice())
    };
    // The twin of the depth plane of a format with a stencil plane: R16
    // typeless (53) for the console's 16-bit depth-stencil formats (118 to
    // 120), whose shaders write 16-bit steps, R32 typeless (39) otherwise.
    static NO_PLANE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let no_plane = *NO_PLANE
        .get_or_init(|| std::env::var_os("VICTORY_DEPTH_TWINS").is_some_and(|v| v == "nodepth"));
    let plane = if stencil && !no_plane {
        d.format = if (118..=120).contains(&desc.format) {
            53
        } else {
            39
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: as for the first twin.
        let made = unsafe {
            host.device.CreateCommittedResource(
                &heap,
                crate::host::not_resident(),
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(UNORDERED_ACCESS as i32),
                None,
                &mut texture,
            )
        };
        if let Err(e) = made {
            tracing::warn!(error = %e, desc = ?d, "no twin for a depth plane");
        }
        texture.map(|texture| {
            let _ = crate::host::resident_soon(&host.device, &texture, false);
            crate::host::hot(&host.device, &texture);
            crate::host::name(&texture, || {
                format!("depth plane twin {}x{} f{}", d.width, d.height, d.format)
            });
            crate::cardledger::made(&host.device, &texture, crate::cardledger::Kind::TwinTexture);
            std::sync::Arc::new(HostTexture::new(texture, UNORDERED_ACCESS))
        })
    } else {
        None
    };
    TWINS[0].fetch_add(1, Relaxed);
    Some(std::sync::Arc::new(Twin {
        colour: std::sync::Arc::new(HostTexture::new(texture, UNORDERED_ACCESS)),
        behind: std::sync::atomic::AtomicU32::new(0),
        through,
        through_rows,
        plane,
        plane_views: Default::default(),
    }))
}

/// The typeless format of a format's family (itself if it has none).
pub(crate) fn family(format: u32) -> u32 {
    const FAMILIES: [(u32, u32); 22] = [
        (1, 4),
        (5, 8),
        (9, 14),
        (15, 18),
        (19, 22),
        (23, 25),
        (27, 32),
        (33, 38),
        (39, 43),
        (44, 47),
        (48, 52),
        (53, 59),
        (60, 64),
        (70, 72),
        (73, 75),
        (76, 78),
        (79, 81),
        (82, 84),
        (90, 91),
        (92, 93),
        (94, 96),
        (97, 99),
    ];
    match format {
        87 => 90,
        88 => 92,
        f => FAMILIES
            .iter()
            .find(|&&(first, last)| (first..=last).contains(&f))
            .map_or(f, |&(first, _)| first),
    }
}

/// Whether D3D12 allows a direct texture-to-texture `CopyTextureRegion`
/// (or `CopyResource`) between `a` and `b` without an intermediate buffer.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn copy_compatible(a: u32, b: u32) -> bool {
    let (fa, fb) = (family(a), family(b));
    if fa == fb {
        return true;
    }
    let pair = |p: fn(u32) -> bool, q: fn(u32) -> bool| (p(fa) && q(fb)) || (q(fa) && p(fb));
    // BC1 (70) / BC4 (79) <-> R16G16B16A16 (9) / R32G32 (15)
    let bc64 = |f| matches!(f, 70 | 79);
    let raw64 = |f| matches!(f, 9 | 15);
    // BC2 (73) / BC3 (76) / BC5 (82) / BC6H (94) / BC7 (97) <-> R32G32B32A32 (1)
    let bc128 = |f| matches!(f, 73 | 76 | 82 | 94 | 97);
    let raw128 = |f| f == 1;
    // R9G9B9E5_SHAREDEXP (67) <-> R32 (39, excluding D32_FLOAT = 40)
    let shared_exp = |f| f == 67;
    let r32 = |f| f == 39;
    let depth32 = a == 40 || b == 40;
    pair(bc64, raw64) || pair(bc128, raw128) || (!depth32 && pair(shared_exp, r32))
}

/// Computes the intermediate buffer footprint `(width, height, depth, row_pitch, total_bytes)`
/// for bouncing a cross-format texture copy of `copy_w x copy_h x copy_d` texels
/// between `src_fmt` and `dst_fmt`, when both share the same element/block geometry.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn copy_bounce_layout(
    src_fmt: u32,
    dst_fmt: u32,
    copy_w: u64,
    copy_h: u64,
    copy_d: u64,
) -> Option<(u32, u32, u32, u32, u64)> {
    let (elem, block) = element(src_fmt)?;
    if element(dst_fmt) != Some((elem, block)) || copy_w == 0 || copy_h == 0 || copy_d == 0 {
        return None;
    }
    let fp_w = copy_w.next_multiple_of(block);
    let fp_h = copy_h.next_multiple_of(block);
    let blocks_x = fp_w / block;
    let blocks_y = fp_h / block;
    let row_bytes = blocks_x * elem;
    let row_pitch = row_bytes.max(1).next_multiple_of(256);
    let total_bytes = row_pitch.checked_mul(blocks_y)?.checked_mul(copy_d)?;
    Some((
        u32::try_from(fp_w).ok()?,
        u32::try_from(fp_h).ok()?,
        u32::try_from(copy_d).ok()?,
        u32::try_from(row_pitch).ok()?,
        total_bytes,
    ))
}

/// sRGB formats and their linear twins.
pub(crate) const SRGB: [(u32, u32); 3] = [(29, 28), (91, 87), (93, 88)];

/// Views made in another format than their typed host texture's, since the
/// start ([`note_cast`]).
pub(crate) static CAST_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Notes a `kind` of view ("render target", "shader resource", ...) whose
/// title format `view` is not its typed host texture's `own`: D3D12 has
/// such a view read or write in the texture's format (shader views are
/// given it, `descriptor::host::fits`) or leaves it to the driver (render
/// targets), so an sRGB view of UNORM memory loses its conversion - linear
/// light stored in 8 bits without it keeps few steps in the dark. Each pair
/// is said once, with what the host allows of format casts.
/// shortcut: instrumentation for the posterised colours on NVIDIA
/// (2026-11-26); typeless host textures and the same format pass silently.
#[cfg(windows)]
pub(crate) fn note_cast(kind: &'static str, own: u32, view: u32) {
    if view == 0 || view == own || target_format(view) == own {
        return;
    }
    let typeless = family(own) == own && family(own + 1) == own;
    if typeless {
        return;
    }
    CAST_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<(&'static str, u32, u32)>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 128 && seen.insert((kind, own, view)) {
        let (fully_typed, relaxed) = casting_support();
        tracing::info!(
            kind,
            texture_format = own,
            view_format = view,
            same_family = family(own) == family(view),
            srgb_pair = SRGB.iter().any(|&(s, l)| (s == view && l == own) || (s == own && l == view)),
            host_casts_fully_typed = fully_typed,
            host_relaxed_casts = relaxed,
            "a view in another format than its typed host texture"
        );
    }
}

/// Whether the host may view a typed texture in another format of its
/// family (`CastingFullyTypedFormatSupported`), and in castable formats
/// named at creation (`RelaxedFormatCastingSupported`).
#[cfg(windows)]
pub(crate) fn casting_support() -> (bool, bool) {
    use windows::Win32::Graphics::Direct3D12::*;
    static SUPPORT: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *SUPPORT.get_or_init(|| {
        let Some(host) = crate::host::host() else {
            return (false, false);
        };
        let mut o3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
        let mut o12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: feature structures of their sizes.
        let (a, b) = unsafe {
            (
                host.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS3,
                    (&raw mut o3).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
                ),
                host.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut o12).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
                ),
            )
        };
        let support = (
            a.is_ok() && o3.CastingFullyTypedFormatSupported.as_bool(),
            b.is_ok() && o12.RelaxedFormatCastingSupported.as_bool(),
        );
        tracing::info!(fully_typed = support.0, relaxed = support.1, "host format casting");
        support
    })
}

/// Whether a texture the title places over a texture shaders write, in
/// another format of 32 bits a texel ([`alias_of`]), takes that texture's
/// host copy instead of a host copy of its own that [`crate::texture::alias`]
/// copies into (`VICTORY_ALIAS_SHARE=1`; off by default, and only where the
/// card has relaxed format casting).
///
/// The title packs HDR light as R9G9B9E5_SHAREDEXP into R32_UINT textures
/// with compute shaders, which cannot store R9G9B9E5, and samples the same
/// memory through R9G9B9E5 views. Two host textures and a copy between them
/// through a buffer were 260 copies and 2.0 ms of card time a frame
/// (Series X profile at 1440p, measured by the change's author on an RTX
/// 5080). With this on, the texture shaders write is made castable to those
/// formats ([`CASTABLE_32`], [`committed_castable`]) and the view's title
/// texture holds the same host copy ([`shared_source`]): no copy at all.
/// A list keeps its states by host copy (`HostList::transition` keys them by
/// the copy's `Arc`), so a barrier for either title texture moves the one
/// texture both name, and the next use of the other sees the state it left.
/// The change's author tested under the D3D12 debug layer and found the
/// texture, both views and legacy barriers on it valid (RTX 5080, driver 621.40).
/// Windows 11 23H2 (builds 22631 and 22635; RTX 4070 on 621.40, RTX 5070 on
/// 610.47, upstream #226) reports relaxed casting and then removes the device
/// (0x887A0001, invalid call) at the first such texture, 0.2-0.6 ms after it is
/// made; builds 26200 and 26320 run it. So below [`SHARE_FROM_BUILD`] it stays
/// off on Microsoft's Direct3D 12 (Wine's is vkd3d-proton: not held back);
/// `VICTORY_ALIAS_SHARE=force` turns it on there too.
#[cfg(windows)]
pub(crate) fn alias_share() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("VICTORY_ALIAS_SHARE").unwrap_or_default();
        let on = match asked.as_str() {
            "force" => true,
            "1" => {
                let build = windows_build();
                let held = !on_wine() && build.is_some_and(|b| b < SHARE_FROM_BUILD);
                if held {
                    tracing::info!(
                        build = build.unwrap_or(0),
                        "VICTORY_ALIAS_SHARE stays off on this Windows build (#226: its Direct3D 12 removes the device at the first shared texture); VICTORY_ALIAS_SHARE=force turns it on"
                    );
                }
                !held
            }
            _ => false,
        };
        on && casting_support().1
    })
}

/// The first Windows build [`alias_share`] runs on (24H2).
#[cfg(windows)]
pub(crate) const SHARE_FROM_BUILD: u32 = 26100;

/// Windows' build number from `RtlGetVersion` (no compatibility shim changes it);
/// `VICTORY_WINDOWS_BUILD` stands in for it, as in the program's own check.
#[cfg(windows)]
pub(crate) fn windows_build() -> Option<u32> {
    if let Some(build) = std::env::var("VICTORY_WINDOWS_BUILD").ok().and_then(|v| v.trim().parse().ok()) {
        return Some(build);
    }
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }
    let mut info = OsVersionInfo {
        size: size_of::<OsVersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // SAFETY: `info` is an OSVERSIONINFOW with its size set, as RtlGetVersion takes.
    (unsafe { RtlGetVersion(&mut info) } == 0).then_some(info.build)
}

/// Whether this runs under Wine (Proton included): its ntdll exports `wine_get_version`.
#[cfg(windows)]
pub(crate) fn on_wine() -> bool {
    static ON_WINE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON_WINE.get_or_init(|| {
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        // SAFETY: ntdll is always loaded; the names are NUL-terminated literals.
        unsafe {
            GetModuleHandleW(windows::core::w!("ntdll.dll"))
                .ok()
                .is_some_and(|ntdll| GetProcAddress(ntdll, windows::core::s!("wine_get_version")).is_some())
        }
    })
}

/// The formats of 32 bits a texel that a host texture shaders write in one
/// of them is made viewable in too ([`alias_share`]): R32_UINT, R32_SINT,
/// R32_FLOAT and R9G9B9E5_SHAREDEXP.
#[cfg(any(windows, test))]
const CASTABLE_32: [u32; 4] = [42, 43, 41, 67];

/// R32_TYPELESS: a host texture of this format is made castable too.
#[cfg(any(windows, test))]
const R32_TYPELESS: u32 = 39;

/// R9G9B9E5_SHAREDEXP, which no card writes through unordered access.
#[cfg(any(windows, test))]
const R9G9B9E5: u32 = 67;

/// Whether a host texture of host format `format`, resource flags `flags`
/// and `samples` samples is one [`alias_share`] makes castable: one shaders
/// write ([`CASTABLE_32`] or R32_TYPELESS, one sample).
#[cfg(any(windows, test))]
fn castable_kind(format: u32, flags: u32, samples: u32) -> bool {
    const UNORDERED: u32 = 4;
    flags & UNORDERED != 0 && samples <= 1 && (CASTABLE_32.contains(&format) || format == R32_TYPELESS)
}

/// The other formats a host texture of `format` ([`castable_kind`]) is made
/// castable to.
#[cfg(any(windows, test))]
fn castable_others(format: u32) -> Vec<u32> {
    CASTABLE_32.iter().copied().filter(|&f| f != format).collect()
}

/// Whether a host texture of format `own` made castable ([`castable_kind`])
/// may be viewed in format `view`: a shader view in any of [`CASTABLE_32`],
/// an unordered access view in any of them but R9G9B9E5 (which no card
/// writes so).
#[cfg(any(windows, test))]
pub(crate) fn castable_to(own: u32, view: u32, unordered: bool) -> bool {
    (CASTABLE_32.contains(&own) || own == R32_TYPELESS)
        && CASTABLE_32.contains(&view)
        && !(unordered && view == R9G9B9E5)
}

/// Whether title texture `view` (as the title describes it) may take the
/// host copy of `source`, the texture shaders write that it lies over
/// ([`alias_of`]): `view` is not written by shaders and is in one of
/// [`CASTABLE_32`]; `source` is written by shaders; both are alike in
/// dimension, size, layers and levels, of one sample. The host copy itself
/// must be castable too ([`shared_source`]).
#[cfg(any(windows, test))]
fn may_share(view: &ResourceDesc, source: &ResourceDesc) -> bool {
    const UNORDERED: u32 = 4;
    let shape = |d: &ResourceDesc| (d.dimension, d.width, d.height, d.depth_or_array_size, d.mip_levels);
    view.flags & UNORDERED == 0
        && CASTABLE_32.contains(&pc_format(view.format))
        && source.flags & UNORDERED != 0
        && view.sample_count <= 1
        && source.sample_count <= 1
        && view.dimension != BUFFER
        && shape(view) == shape(source)
}

/// The castable formats a host texture of description `d` (host formats)
/// is made with: [`castable_kind`] with [`alias_share`] on; `None` otherwise
/// (made as before).
#[cfg(windows)]
fn castable_formats(d: &ResourceDesc) -> Option<Vec<windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT>> {
    (castable_kind(d.format, d.flags, d.sample_count) && alias_share()).then(|| {
        castable_others(d.format)
            .into_iter()
            .map(|f| windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(f as i32))
            .collect()
    })
}

/// Marks a host texture made castable ([`committed_castable`]), so that the
/// view checks (`descriptor::host`'s `fits`) can tell from the texture alone.
#[cfg(windows)]
const CASTABLE_MARK: windows::core::GUID = windows::core::GUID::from_u128(0x5f3c_2a71_9d4e_4b08_a6c1_0e7b_93d2_4f15);

/// A committed texture of description `d` (host layout) with `castable` as
/// further view formats, made in the common layout: with legacy barriers
/// that is the common state, which its host copy starts in
/// ([`hosted_with`]).
///
/// # Safety
/// `d` has the host layout of `D3D12_RESOURCE_DESC`; `clear`, if given, that
/// of `D3D12_CLEAR_VALUE`.
#[cfg(windows)]
unsafe fn committed_castable(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    heap: &windows::Win32::Graphics::Direct3D12::D3D12_HEAP_PROPERTIES,
    flags: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_FLAGS,
    d: &ResourceDesc,
    clear: Option<&[u32; 5]>,
    castable: &[windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT],
    out: &mut Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
) -> windows::core::Result<()> {
    use windows::Win32::Graphics::Direct3D12::*;
    let device10: ID3D12Device10 = windows::core::Interface::cast(device)?;
    // SAFETY: the caller's layout, checked by size above
    // (`size_of::<ResourceDesc>() == 56`, that of `D3D12_RESOURCE_DESC`).
    let plain = unsafe { &*std::ptr::from_ref(d).cast::<D3D12_RESOURCE_DESC>() };
    let d1 = D3D12_RESOURCE_DESC1 {
        Dimension: plain.Dimension,
        Alignment: plain.Alignment,
        Width: plain.Width,
        Height: plain.Height,
        DepthOrArraySize: plain.DepthOrArraySize,
        MipLevels: plain.MipLevels,
        Format: plain.Format,
        SampleDesc: plain.SampleDesc,
        Layout: plain.Layout,
        Flags: plain.Flags,
        SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
    };
    // SAFETY: the caller's layouts; the out pointer is ours.
    unsafe {
        device10.CreateCommittedResource3::<Option<&ID3D12ProtectedResourceSession>, ID3D12Resource>(
            heap,
            flags,
            &d1,
            D3D12_BARRIER_LAYOUT_COMMON,
            clear.map(|v| std::ptr::from_ref(v).cast()),
            None,
            Some(castable),
            out,
        )?;
        if let Some(t) = out.as_ref() {
            let one = 1u8;
            t.SetPrivateData(&CASTABLE_MARK, 1, Some((&raw const one).cast()))?;
        }
    }
    ALIAS_SHARE_COUNTS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

/// Whether host texture `t` was made castable ([`committed_castable`]).
/// Always false with [`alias_share`] off.
#[cfg(windows)]
pub(crate) fn is_castable(t: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> bool {
    if !alias_share() {
        return false;
    }
    let mut one = 0u8;
    let mut size = 1u32;
    // SAFETY: a live resource; one byte to fill.
    unsafe { t.GetPrivateData(&CASTABLE_MARK, &mut size, Some((&raw mut one).cast())) }.is_ok() && one == 1
}

/// Whether host copy `host` is one two title textures may share
/// ([`alias_share`]): such a copy is never parked in the PC's memory, moved
/// or demoted (`park::may_move`, `demote::may_demote`), and never cut for
/// `VICTORY_TEXTURE_QUALITY`. Always false with the switch off.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn shares_copy(host: &HostTexture) -> bool {
    is_castable(&host.texture)
}

/// For a shader view the title wrote without a description, of texture
/// `this` whose host copy `texture` is another texture's castable one
/// ([`alias_share`]): a view of all of it in this texture's format. `None`
/// otherwise (the host copy's own format is the view's, as before).
#[cfg(windows)]
pub(crate) fn shared_whole_view(
    this: This,
    texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_SHADER_RESOURCE_VIEW_DESC> {
    use windows::Win32::Graphics::Direct3D12::*;
    if !alias_share() || this.is_null() {
        return None;
    }
    let format = pc_format(resource(this).desc.format);
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    if format == d.Format.0 as u32 || !castable_to(d.Format.0 as u32, format, false) || !is_castable(texture) {
        return None;
    }
    let levels = u32::from(d.MipLevels);
    let layers = u32::from(d.DepthOrArraySize);
    let (dimension, view) = match d.Dimension {
        D3D12_RESOURCE_DIMENSION_TEXTURE3D => (
            D3D12_SRV_DIMENSION_TEXTURE3D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture3D: D3D12_TEX3D_SRV { MipLevels: levels, ..Default::default() } },
        ),
        D3D12_RESOURCE_DIMENSION_TEXTURE2D if layers > 1 => (
            D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: levels, ArraySize: layers, ..Default::default() },
            },
        ),
        D3D12_RESOURCE_DIMENSION_TEXTURE2D => (
            D3D12_SRV_DIMENSION_TEXTURE2D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: levels, ..Default::default() } },
        ),
        _ => return None,
    };
    Some(D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(format as i32),
        ViewDimension: dimension,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: view,
    })
}

/// Since the start ([`alias_share`]): host textures made castable; title
/// textures given the host copy of the texture they lie over.
#[cfg(windows)]
pub(crate) static ALIAS_SHARE_COUNTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// For title texture `this` (not written by shaders) placed over a texture
/// shaders write: that texture's host copy, if [`may_share`] says the pair
/// may share and the copy was made castable, whole (from level 0), and
/// neither tiled nor aliased ([`alias_share`]). Never asked for a texture
/// shaders write, so a source never looks for its views: the two locks of
/// the host copies are only ever taken view first.
#[cfg(windows)]
fn shared_source(this: This) -> Option<Made> {
    if !alias_share() {
        return None;
    }
    let r = resource(this);
    if r.desc.flags & 4 != 0 || !CASTABLE_32.contains(&pc_format(r.desc.format)) {
        return None;
    }
    let source = alias_of(this)?;
    if !may_share(&r.desc, &resource(source.get()).desc) {
        return None;
    }
    let made = hosted(source.get(), true)?;
    (made.0.base == 0
        && made.1.is_none()
        && made.0.tiled.is_none()
        && made.0.aliased_rt.is_none()
        && is_castable(&made.0.texture))
    .then_some(made)
}

/// Title texture `this`'s description, as text (logs).
#[cfg(windows)]
pub(crate) fn desc_text(this: This) -> String {
    if this.is_null() {
        return String::new();
    }
    format!("{:?}", resource(this).desc)
}

/// The format a view of a title texture must name when its host copy is
/// typeless (see [`DEPTH_FORMATS`], [`SRGB`]): the title's own; `None` if
/// the host copy is typed.
pub(crate) fn view_format(this: This) -> Option<u32> {
    // First: a view of no resource (a typed null view) has none.
    let host = host_resource(this)?;
    // SAFETY: a live resource.
    let format = unsafe { host.GetDesc() }.Format.0 as u32;
    view_format_of(this, format)
}

/// The explicit view format when the caller already has the host format.
pub(crate) fn view_format_of(this: This, format: u32) -> Option<u32> {
    let own = pc_format(resource(this).desc.format);
    // A stand-in target is typed.
    (format != own && format != target_format(own)).then_some(own)
}

/// Depth formats with their typeless family: depth textures that shaders
/// read are made typeless on the host, which only allows views of
/// typeless depth resources.
pub(crate) const DEPTH_FORMATS: [(u32, u32); 4] = [(20, 19), (40, 39), (45, 44), (55, 53)];

/// Mip levels, the full chain for 0.
fn mip_count(desc: &ResourceDesc) -> u32 {
    let depth = if desc.dimension == TEXTURE_3D {
        u64::from(desc.depth_or_array_size)
    } else {
        1
    };
    match desc.mip_levels {
        0 => {
            64 - desc
                .width
                .max(u64::from(desc.height))
                .max(depth)
                .max(1)
                .leading_zeros()
        }
        n => u32::from(n),
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacedFootprint {
    pub(crate) offset: u64,
    pub(crate) format: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
}

impl PlacedFootprint {
    /// Its format and its size in texels (width, height, depth).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn extent(&self) -> (u32, [u32; 3]) {
        (self.format, [self.width, self.height, self.depth])
    }

    /// The bytes it spans in a buffer: every row pitched but the last.
    pub(crate) fn bytes(&self) -> Option<u64> {
        let (element, block_width, block_height) = texel_block(self.format)?;
        let lines = u64::from(self.height).div_ceil(block_height) * u64::from(self.depth);
        let last = u64::from(self.width).div_ceil(block_width) * element;
        Some(u64::from(self.row_pitch) * lines.saturating_sub(1) + last)
    }

    /// For a read back through a host buffer: this footprint at offset 0
    /// with its rows pitched as the host wants them (multiples of 256
    /// bytes), then the bytes that buffer needs, the bytes of a row, the
    /// rows, and the title's own pitch.
    pub(crate) fn host_rows(&self) -> Option<(PlacedFootprint, [u64; 4])> {
        let (element, block_width, block_height) = texel_block(self.format)?;
        let lines = (u64::from(self.height).div_ceil(block_height) * u64::from(self.depth)).max(1);
        let row = u64::from(self.width).div_ceil(block_width) * element;
        let pitch = row.max(1).next_multiple_of(256);
        let host = PlacedFootprint {
            offset: 0,
            row_pitch: u32::try_from(pitch).ok()?,
            ..*self
        };
        Some((host, [pitch * lines, row, lines, u64::from(self.row_pitch)]))
    }

    /// A placeholder footprint carrying only a subresource index in `offset`.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) const fn subresource_index(index: u32) -> Self {
        Self {
            offset: index as u64,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            row_pitch: 0,
        }
    }
}
const _: () = assert!(size_of::<PlacedFootprint>() == 32);

const NO_FOOTPRINT: PlacedFootprint = PlacedFootprint {
    offset: u64::MAX,
    format: 0,
    width: 0,
    height: 0,
    depth: 0,
    row_pitch: 0,
};

/// Rows written by one texture-to-buffer copy. The compact host copy has no
/// gaps between its slices. The guest advances by its full footprint height.
#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) struct ReadbackRows {
    pub(crate) row: usize,
    pub(crate) rows: usize,
    pub(crate) depth: usize,
    pub(crate) pitch: usize,
    pub(crate) slice_pitch: usize,
}

#[cfg(windows)]
impl ReadbackRows {
    pub(crate) fn guest_bytes(&self) -> usize {
        (self.depth - 1) * self.slice_pitch + (self.rows - 1) * self.pitch + self.row
    }
}

#[cfg(windows)]
impl PlacedFootprint {
    /// A compact host footprint and the first byte and row layout to update
    /// in the guest. Padding and texels outside the destination box stay put.
    pub(crate) fn readback_region(
        &self,
        origin: [u32; 3],
        extent: [u32; 3],
    ) -> Option<(Self, u64, u64, ReadbackRows)> {
        let bounds = [self.width, self.height, self.depth];
        for i in 0..3 {
            if extent[i] == 0 || origin[i].checked_add(extent[i])? > bounds[i] {
                return None;
            }
        }
        let (element, block) = element(self.format)?;
        let (bytes, wide, high) = if matches!(self.format, 68 | 69) {
            (4, 2, 1)
        } else {
            (element, block, block)
        };
        let [x, y, z] = origin.map(u64::from);
        if x % wide != 0 || y % high != 0 {
            return None;
        }
        let pitch = u64::from(self.row_pitch);
        if u64::from(self.width).div_ceil(wide) * bytes > pitch {
            return None;
        }
        let slice_pitch = pitch.checked_mul(u64::from(self.height).div_ceil(high))?;
        let offset = self
            .offset
            .checked_add(z.checked_mul(slice_pitch)?)?
            .checked_add((y / high).checked_mul(pitch)?)?
            .checked_add(x / wide * bytes)?;
        let [width, height, depth] = extent;
        // Placed footprints describe whole blocks even when the source mip is
        // narrower than one. A logical 1x1 BC mip has a 4x4 host footprint.
        let compact = Self {
            width: width.checked_next_multiple_of(wide as u32)?,
            height: height.checked_next_multiple_of(high as u32)?,
            depth: 1,
            ..*self
        };
        let (mut host, [slice_bytes, row, rows, _]) = compact.host_rows()?;
        host.depth = depth;
        let size = slice_bytes.checked_mul(u64::from(depth))?;
        let span = (u64::from(depth) - 1)
            .checked_mul(slice_pitch)?
            .checked_add((rows - 1).checked_mul(pitch)?)?
            .checked_add(row)?;
        offset.checked_add(span)?;
        usize::try_from(size).ok()?;
        usize::try_from(span).ok()?;
        let shape = ReadbackRows {
            row: row.try_into().ok()?,
            rows: rows.try_into().ok()?,
            depth: depth as usize,
            pitch: pitch.try_into().ok()?,
            slice_pitch: slice_pitch.try_into().ok()?,
        };
        Some((host, size, offset, shape))
    }
}

/// One subresource's upload footprint (offset 0), row count and unpadded row size.
fn subresource(desc: &ResourceDesc, index: u32) -> Option<(PlacedFootprint, u32, u64)> {
    const PITCH: u64 = 256;
    if desc.dimension == BUFFER {
        let footprint = PlacedFootprint {
            offset: 0,
            format: 0,
            width: u32::try_from(desc.width).ok()?,
            height: 1,
            depth: 1,
            row_pitch: u32::try_from(desc.width.next_multiple_of(PITCH)).ok()?,
        };
        return (index == 0).then_some((footprint, 1, desc.width));
    }
    let mips = mip_count(desc);
    let slices = if desc.dimension == TEXTURE_3D {
        1
    } else {
        u32::from(desc.depth_or_array_size).max(1)
    };
    let mip = index % mips;
    let plane = index / mips / slices;
    let depth_stencil = matches!(desc.format, 19..=22 | 44..=47);
    // Each plane contains all the mip levels and array slices. Depth and
    // stencil copies use separate formats and 512-byte row alignment.
    let (format, pitch_alignment) = match (depth_stencil, plane) {
        (true, 0) => (39, 512), // DXGI_FORMAT_R32_TYPELESS
        (true, 1) => (60, 512), // DXGI_FORMAT_R8_TYPELESS
        (false, 0) => (desc.format, PITCH),
        _ => return None,
    };
    let (element, block_width, block_height) = texel_block(format)?;
    let width = (desc.width >> mip).max(1).next_multiple_of(block_width);
    let height = (u64::from(desc.height) >> mip)
        .max(1)
        .next_multiple_of(block_height);
    let depth = if desc.dimension == TEXTURE_3D {
        (u32::from(desc.depth_or_array_size) >> mip).max(1)
    } else {
        1
    };
    let row_size = width / block_width * element;
    let footprint = PlacedFootprint {
        offset: 0,
        format,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        depth,
        row_pitch: u32::try_from(row_size.next_multiple_of(pitch_alignment)).ok()?,
    };
    Some((footprint, u32::try_from(height / block_height).ok()?, row_size))
}

/// Places subresources at 512-byte boundaries relative to the caller's base.
/// Row pitch is aligned to 512 bytes for depth/stencil planes and 256 bytes
/// otherwise. Unknown sizes give the documented all-ones values.
pub(crate) extern "system" fn copyable_footprints(
    _: This,
    desc: *const ResourceDesc,
    first: u32,
    count: u32,
    base: u64,
    layouts: *mut PlacedFootprint,
    rows: *mut u32,
    row_sizes: *mut u64,
    total: *mut u64,
) {
    const PLACEMENT: u64 = 512;
    // SAFETY: the title passes a description (null is tolerated).
    let desc = unsafe { desc.as_ref() };
    let mut end = 0u64;
    let mut known = desc.is_some();
    for i in 0..count {
        let one = desc.and_then(|d| subresource(d, first + i));
        let (layout, row_count, row_size) = match one {
            Some((mut footprint, row_count, row_size)) => {
                let offset = end.next_multiple_of(PLACEMENT);
                footprint.offset = base.wrapping_add(offset);
                let pitch = u64::from(footprint.row_pitch);
                let lines = u64::from(row_count) * u64::from(footprint.depth);
                end = offset + pitch * lines.saturating_sub(1) + row_size;
                (footprint, row_count, row_size)
            }
            None => {
                known = false;
                (NO_FOOTPRINT, u32::MAX, u64::MAX)
            }
        };
        let i = i as usize;
        // SAFETY: each output is null or holds `count` entries.
        unsafe {
            if !layouts.is_null() {
                layouts.add(i).write(layout);
            }
            if !rows.is_null() {
                rows.add(i).write(row_count);
            }
            if !row_sizes.is_null() {
                row_sizes.add(i).write(row_size);
            }
        }
    }
    if !known {
        tracing::warn!(?desc, "no footprint for this resource");
    }
    if !total.is_null() {
        // SAFETY: checked non-null.
        unsafe { total.write(if known { end } else { u64::MAX }) };
    }
}

/// Device method: the footprint of resources placed one after another.
/// Returns a 16-byte value, through a hidden first argument. Invalid input
/// gives the documented size `u64::MAX`.
pub(crate) extern "system" fn allocation_info(
    out: *mut AllocationInfo,
    _: This,
    _visible: u32,
    count: u32,
    descs: *const ResourceDesc,
) -> *mut AllocationInfo {
    let descs = if descs.is_null() {
        &[][..]
    } else {
        // SAFETY: the title passes `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
    };
    let info = place(descs.iter(), |_, _| ());
    if !out.is_null() {
        // SAFETY: checked non-null; the caller passes room for the value.
        unsafe { out.write(info) };
    }
    out
}

/// The newer description: the plain one's fields, then a sampler feedback
/// mip region (width, height, depth). As a C structure the region follows
/// the flags at once, in the 4 bytes the plain description ends with as
/// padding: 64 bytes, as the host's `D3D12_RESOURCE_DESC1`, not the 72 of
/// a plain description with the region after it. An array of them is read
/// at that stride.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc1 {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
    mip_region: [u32; 3],
}
const _: () = assert!(size_of::<ResourceDesc1>() == 64);
const _: () = assert!(std::mem::offset_of!(ResourceDesc1, flags) == 48);
const _: () = assert!(std::mem::offset_of!(ResourceDesc1, mip_region) == 52);

impl ResourceDesc1 {
    /// The plain description it starts with.
    fn plain(&self) -> ResourceDesc {
        ResourceDesc {
            dimension: self.dimension,
            alignment: self.alignment,
            width: self.width,
            height: self.height,
            depth_or_array_size: self.depth_or_array_size,
            mip_levels: self.mip_levels,
            format: self.format,
            sample_count: self.sample_count,
            sample_quality: self.sample_quality,
            layout: self.layout,
            flags: self.flags,
        }
    }
}

/// Where one resource goes in [`allocation_info2`]'s placement.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo1 {
    offset: u64,
    alignment: u64,
    size: u64,
}

/// Device method 0x360 (`ID3D12Device8`): [`allocation_info`] for newer
/// descriptions, also telling where each resource goes.
pub(crate) extern "system" fn allocation_info2(
    out: *mut AllocationInfo,
    _: This,
    _visible: u32,
    count: u32,
    descs: *const ResourceDesc1,
    each: *mut AllocationInfo1,
) -> *mut AllocationInfo {
    let descs = if descs.is_null() {
        &[][..]
    } else {
        // SAFETY: the title passes `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
    };
    let plain: Vec<ResourceDesc> = descs.iter().map(ResourceDesc1::plain).collect();
    let total = place(plain.iter(), |i, info| {
        if !each.is_null() {
            // SAFETY: the title passes room for `count` entries.
            unsafe { each.add(i).write(info) };
        }
    });
    if !out.is_null() {
        // SAFETY: checked non-null; the caller passes room for the value.
        unsafe { out.write(total) };
    }
    out
}

/// Resources placed one after another: the whole footprint, telling `each`
/// where every resource goes. Unknown sizes give the documented `u64::MAX`.
fn place<'a>(
    descs: impl Iterator<Item = &'a ResourceDesc>,
    mut each: impl FnMut(usize, AllocationInfo1),
) -> AllocationInfo {
    let mut total = AllocationInfo {
        size: 0,
        alignment: 1,
    };
    for (i, desc) in descs.enumerate() {
        let Some(one) = footprint(desc) else {
            tracing::warn!(?desc, "no size for this resource");
            each(
                i,
                AllocationInfo1 {
                    offset: u64::MAX,
                    alignment: 0,
                    size: u64::MAX,
                },
            );
            return AllocationInfo {
                size: u64::MAX,
                alignment: 0,
            };
        };
        tracing::debug!(?desc, ?one, "allocation info");
        let offset = total.size.next_multiple_of(one.alignment);
        each(
            i,
            AllocationInfo1 {
                offset,
                alignment: one.alignment,
                size: one.size,
            },
        );
        total.size = offset + one.size;
        total.alignment = total.alignment.max(one.alignment);
    }
    total
}

/// Zeroed host memory standing in for GPU memory.
pub(crate) struct Memory {
    ptr: NonNull<u8>,
    layout: Layout,
    /// Set when the memory came from the title's allocator, with these
    /// allocation attributes (it goes back there).
    attributes: Option<u64>,
}

pub type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
pub type FreeRoutine = extern "system" fn(*mut c_void, u64);
static ALLOCATOR: std::sync::OnceLock<(AllocRoutine, FreeRoutine)> = std::sync::OnceLock::new();

/// Committed resources get their memory from the title's general
/// allocator, as on the console, where titles hook it to place graphics
/// memory themselves (the title places its back buffers in a
/// block of its own and checks they fill it). The runtime names it before
/// the device exists.
pub fn use_allocator(alloc: AllocRoutine, free: FreeRoutine) {
    let _ = ALLOCATOR.set((alloc, free));
}

/// Maps the physical pages behind one range of title memory at another,
/// `(to, from, len)` (`from` 0 unmaps); false on failure.
pub type PageMapper = fn(u64, u64, u64) -> bool;
static PAGE_MAPPER: std::sync::OnceLock<PageMapper> = std::sync::OnceLock::new();

/// The runtime's page mapper, for the queues' page-mapping copies (memory
/// is the runtime's, as on the console).
pub fn use_page_mapper(mapper: PageMapper) {
    let _ = PAGE_MAPPER.set(mapper);
}

/// As a [`PageMapper`], many at once: `(to, from, len)` each, in order.
pub type ManyPageMapper = fn(&[(u64, u64, u64)]) -> bool;

static MANY_PAGE_MAPPER: std::sync::OnceLock<ManyPageMapper> = std::sync::OnceLock::new();

/// The runtime's mapper of many pages at once.
pub fn use_many_page_mapper(mapper: ManyPageMapper) {
    let _ = MANY_PAGE_MAPPER.set(mapper);
}

pub(crate) fn many_page_mapper() -> Option<ManyPageMapper> {
    MANY_PAGE_MAPPER.get().copied()
}

pub(crate) fn page_mapper() -> Option<PageMapper> {
    PAGE_MAPPER.get().copied()
}

/// Allocation attributes for resource memory: allocator id, page size
/// (bits 14-15: 2 MiB pages from 2 MiB up, else 64 KiB), alignment as log2
/// (bits 24-28) and memory type (bits 29-32: write-combined for GPU-only
/// heaps, cacheable for the CPU-visible ones).
/// shortcut: the console runtime's own choice of page size and memory type
/// is not known; this is the plausible one.
fn resource_attributes(info: AllocationInfo, heap_kind: u32) -> u64 {
    const GRAPHICS_ALLOCATOR: u64 = 128 << 16;
    const DEFAULT_HEAP: u32 = 1;
    let pages: u64 = if info.size >= 2 << 20 { 2 } else { 1 };
    let memory: u64 = if heap_kind == DEFAULT_HEAP { 1 } else { 3 };
    let alignment = u64::from(info.alignment.max(1).trailing_zeros());
    GRAPHICS_ALLOCATOR | pages << 14 | alignment << 24 | memory << 29
}

impl Memory {
    /// A committed resource's memory: from the title's allocator if the
    /// runtime named one, else our own; zeroed either way.
    fn for_resource(info: AllocationInfo, heap_kind: u32) -> Result<Memory, HRESULT> {
        let Some(&(alloc, _)) = ALLOCATOR.get() else {
            return Memory::new(info);
        };
        let layout = Layout::from_size_align(info.size as usize, info.alignment as usize)
            .map_err(|_| E_INVALIDARG)?;
        let attributes = resource_attributes(info, heap_kind);
        let ptr =
            NonNull::new(alloc(layout.size(), attributes).cast::<u8>()).ok_or(E_OUTOFMEMORY)?;
        // SAFETY: the allocator handed out `size` bytes.
        unsafe { ptr.as_ptr().write_bytes(0, layout.size()) };
        Ok(Memory {
            ptr,
            layout,
            attributes: Some(attributes),
        })
    }

    /// `size` zeroed bytes aligned to `alignment` (a power of two).
    pub(crate) fn zeroed(size: u64, alignment: u64) -> Result<Memory, HRESULT> {
        Memory::new(AllocationInfo { size, alignment })
    }

    pub(crate) fn address(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    fn new(info: AllocationInfo) -> Result<Memory, HRESULT> {
        let layout = usize::try_from(info.size)
            .ok()
            .zip(usize::try_from(info.alignment).ok())
            .filter(|&(size, _)| size > 0)
            .and_then(|(size, align)| Layout::from_size_align(size, align).ok())
            .ok_or(E_INVALIDARG)?;
        // SAFETY: the size is non-zero.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(E_OUTOFMEMORY)?;
        // The big ones are named in the log: the memory line counts our own
        // allocations by size, and these are the title's memory given out
        // of ours (a heap it made through the device, a descriptor heap).
        if info.size >= 32 << 20 {
            tracing::info!(mb = info.size >> 20, at = ?ptr, "memory for the title from our allocator (a heap or a descriptor heap)");
        }
        Ok(Memory {
            ptr,
            layout,
            attributes: None,
        })
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        match (self.attributes, ALLOCATOR.get()) {
            (Some(attributes), Some(&(_, free))) => free(self.ptr.as_ptr().cast(), attributes),
            // SAFETY: allocated in `new` with this layout.
            _ => unsafe { dealloc(self.ptr.as_ptr(), self.layout) },
        }
    }
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: HeapDesc,
    memory: Memory,
}

pub(crate) extern "system" fn create_heap(
    _: This,
    desc: *const HeapDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(
        size = desc.size,
        kind = desc.properties.kind,
        flags = format_args!("{:#x}", desc.flags),
        "heap"
    );
    if desc.alignment != 0 && !desc.alignment.is_power_of_two() {
        return E_INVALIDARG;
    }
    let info = AllocationInfo {
        size: desc.size,
        alignment: desc.alignment.max(KIB_64),
    };
    let memory = match Memory::new(info) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    let heap = Box::new(Heap {
        object: Object::new(&HEAP_FUNCTIONS),
        desc,
        memory,
    });
    object::hand_out(HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn heap_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(HEAP, iid, object::is(iid, &HEAP_IIDS).then_some(this), out)
}
extern "system" fn heap_release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}
extern "system" fn heap_desc(this: This, out: *mut HeapDesc) -> *mut HeapDesc {
    if !out.is_null() {
        // SAFETY: `this` is a heap; checked non-null; the title passes room for a description.
        unsafe { out.write((*this.cast::<Heap>()).desc) };
    }
    out
}

/// A resource's memory: its own, or a range of a heap it holds a reference
/// to.
enum Backing {
    Committed(Memory),
    Placed {
        heap: This,
        offset: u64,
    },
    /// Memory the title mapped itself, at this address.
    Address(*mut u8),
}

impl Drop for Backing {
    fn drop(&mut self) {
        if let Backing::Placed { heap, .. } = *self {
            heap_release(heap);
        }
    }
}

#[repr(C)]
struct Resource {
    object: Object,
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    /// Textures also live on the host GPU (decision 0007); buffers do not
    /// yet. With, for a depth texture the title also writes as unordered
    /// access, the colour texture shaders write instead ([`Twin`]).
    #[cfg(windows)]
    host: Hosted,
}

/// A title texture's host copy and the state it is in. The title's barriers
/// name console states (looser than the host's), so we transition from this
/// one. Lists that use the texture hold it until they are reset: the title
/// may release a resource whose commands it recorded but not yet submitted
/// (console memory outlives the object; a host texture must outlive the
/// lists that name it).
#[cfg(windows)]
pub(crate) struct HostTexture {
    pub(crate) texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    pub(crate) state: std::sync::atomic::AtomicU32,
    /// The bytes the host gives it.
    bytes: u64,
    /// Whether its contents come from title memory ([`fills`]): counted in
    /// [`KINDS`] while it lives.
    filled: bool,
    /// Made without memory of its own (`crate::tiles`): the tiles its
    /// levels have been given. Its `bytes` are 0: what it holds of the card
    /// is counted there.
    pub(crate) tiled: Option<crate::tiles::Tiled>,
    /// The title's level its level 0 is ([`held_only`]): larger levels have
    /// no place in it.
    pub(crate) base: u32,
    /// Tells host copies apart that one texture had one after the other.
    pub(crate) serial: u64,
    /// Made in place of one with fewer levels: the slots that show that one
    /// are made again once this one was filled whole.
    pub(crate) grown: std::sync::atomic::AtomicBool,
    /// What the last submitted upload put in it.
    pub(crate) holds: std::sync::Arc<Holds>,
    /// Who makes its first upload (`crate::texture::ahead`).
    pub(crate) ahead: std::sync::atomic::AtomicU8,
    /// The texture's flags (asked once: the runtime takes 100 ns to say, and
    /// every texture of every draw is asked about).
    flags: u32,
    /// Backed by physical-page aliased Tier-2 heap tiles (`crate::alias_rt`):
    /// physical page footprint used to emit D3D12 aliasing barriers only on
    /// cross-resource write handoffs.
    pub(crate) aliased_rt: Option<crate::alias_rt::AliasFootprint>,
    /// Overflow tiles leased from `alias_rt`'s pool; dropped after `texture` so
    /// the tiles are returned only once the reserved resource is released.
    _overflow_tiles: Option<crate::alias_rt::OverflowLease>,
}

/// What a host copy was filled with last: the first level of it and the
/// hash of the title memory it was read from.
#[cfg(windows)]
pub(crate) type Holds = std::sync::Mutex<Option<(u32, crate::texture::Digest)>>;

/// [`HostTexture::serial`] of the last one made.
#[cfg(windows)]
static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What a title texture has on the host: its host copy and, for a depth
/// texture shaders also write, the colour twin.
#[cfg(windows)]
type Made = (std::sync::Arc<HostTexture>, Option<std::sync::Arc<Twin>>);

/// A title texture's host side. The host copy is made when something first
/// uses the texture, not when the title creates it: the title
/// had created 3,871 textures (9.2 GB on the host) before its world's first
/// frame, of which a frame's lists name some hundreds (run 23), on a card
/// with 12 GB. A title texture is memory the title has either way; its host
/// copy is the card's.
#[cfg(windows)]
struct Hosted {
    /// The host copy (and twin) once made. Taken out again only by
    /// [`let_go_idle`] and when the title releases the resource.
    made: std::sync::Mutex<Option<Made>>,
    /// The state and clear value the title created the texture with.
    state: u32,
    clear: Option<[u32; 5]>,
    /// When the host copy was last asked for (`crate::host::moment`),
    /// written under `made`'s lock.
    used: std::sync::atomic::AtomicU64,
    /// Zero normally, or the reason the last host creation could not finish.
    creation: std::sync::atomic::AtomicU8,
    /// Its host copy was let go as idle once.
    gone: std::sync::atomic::AtomicBool,
    /// A texture of another shape was placed at its address since it was last
    /// asked for ([`supersede_at`], `VICTORY_TEXTURE_SUPERSEDED`).
    superseded: std::sync::atomic::AtomicBool,
    /// When [`let_go_superseded`] last let its host copy go
    /// (`crate::host::moment`; 0: not since it was made again).
    superseded_gone: std::sync::atomic::AtomicU64,
    /// A texture of [`PLACED_TEXTURES`].
    placed: std::sync::atomic::AtomicBool,
    /// The lowest level a view asked for since it had no host copy
    /// ([`want_level`]; `u32::MAX`: none said).
    wanted: std::sync::atomic::AtomicU32,
    /// The next host copy takes the place of one with fewer levels.
    grown: std::sync::atomic::AtomicBool,
    /// When [`slot_evict`] last let its host copy go with its slots
    /// (`crate::host::moment`; 0: not since it came back), and when a copy
    /// made after that came back: not taken so again for [`PROTECT_MS`].
    slot_evicted: std::sync::atomic::AtomicU64,
    slot_returned: std::sync::atomic::AtomicU64,
    /// Whether lazy depth-UAV twin creation was already attempted.
    twin_tried: std::sync::atomic::AtomicBool,
    /// Until when (`crate::host::coarse_ms`; 0: not) the bounded sweep
    /// passes this texture by: it looked idle, and its copy was found held
    /// (a slot, a list) or gone (`crate::sweeping::HELD_MS`).
    held_until: std::sync::atomic::AtomicU64,
    /// For want of the card's room its host copy is made from this level on
    /// ([`make_small`]; 0: none): the texture shows its small levels, not a
    /// stand-in or another texture, until [`grow_small`] lets it have the
    /// levels its views ask for.
    small: std::sync::atomic::AtomicU32,
    /// Its next host copy is made in the PC's memory (`VICTORY_TEX_PARK=2`, [`park`]).
    park: std::sync::atomic::AtomicBool,
    /// Its host copy was moved whole ([`park`]) and the new one's upload has not
    /// been seen run by a slot yet.
    moved: std::sync::atomic::AtomicBool,
    /// `made` currently borrows another target's `Arc<HostTexture>` ([`shared_source`]).
    shared_alias: std::sync::atomic::AtomicBool,
}

/// Whether a texture the title places in memory is read, kept and uploaded
/// from the first level its views show on (`VICTORY_HELD_LEVELS=0`: whole,
/// as before). Such a title describes every level of a texture and views it
/// from the first one it holds; the memory of the larger ones is the next
/// texture's, or nothing. Of two recorded world frames the levels some slot
/// shows are 1.2 and 1.6 GB of the 6.3 and 6.7 GB of such host copies, and
/// most of what was found "changed" and uploaded again was other textures'
/// bytes.
#[cfg(windows)]
pub(crate) fn held_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_HELD_LEVELS").is_none_or(|v| v != "0") && !crate::tiles::wanted()
    })
}

/// The first level a placed texture's view shows: of views of one 2D
/// texture (the others show whole textures). After victory-amd 4436f8f1.
pub(crate) fn first_mip(view: &[u32]) -> u32 {
    const TEXTURE_2D_VIEW: u32 = 4;
    match *view {
        [_, TEXTURE_2D_VIEW, _, _, first, ..] => first.min(15),
        _ => 0,
    }
}

/// The level from which on a texture of layout `layout` is read for a view
/// that starts at `first`: the smallest levels share a block and are read
/// together; 0 where the larger ones lie between the smaller ones.
pub(crate) fn read_from(layout: &victory_formats::texture::Layout, first: u32) -> u32 {
    if layout.slices != 1 || layout.mips.is_empty() {
        return 0;
    }
    let first = first.min(layout.first_tail_mip).min(layout.mips.len() as u32 - 1);
    if layout.bytes_from(first) < layout.size { first } else { 0 }
}

/// How many of the largest of `levels` levels of a `width` x `height`
/// texture to leave out so that no side passes `max`; the last level stays.
fn cap_skip(width: u64, height: u64, levels: u32, max: u64) -> u32 {
    let mut skip = 0;
    while skip + 1 < levels && (width >> skip > max || height >> skip > max) {
        skip += 1;
    }
    skip
}

/// `VICTORY_TEXTURE_MAX` (`victory play --texture-max`): the most texels a
/// side of a placed texture's host copy has (unset or 0: no cap).
#[cfg(windows)]
pub(crate) fn texture_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| std::env::var("VICTORY_TEXTURE_MAX").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// The largest levels a placed block-compressed texture's host copy leaves
/// out so that no side passes [`texture_max`] texels (none without it).
/// Colour formats only: BC4 and BC5 (79 to 84) hold normals, masks and data,
/// often read at an explicit level, which a shortened copy would shift.
/// Other formats stay whole.
#[cfg(windows)]
fn over_cap(desc: &ResourceDesc) -> u32 {
    let max = texture_max();
    if max == 0 || !element(desc.format).is_some_and(|(_, block)| block == 4) || (79..=84).contains(&desc.format) {
        return 0;
    }
    cap_skip(desc.width, u64::from(desc.height), u32::from(desc.mip_levels), max)
}

/// Since the start: host copies that leave out levels a view shows
/// ([`over_cap`]), and about the bytes left out.
#[cfg(windows)]
pub(crate) static CAPPED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The level a host copy begins at for views that start at `first`: one the
/// host can have as a texture's level 0 ([`read_from`], [`over_cap`];
/// block-compressed formats in whole blocks).
#[cfg(windows)]
fn base_level(desc: &ResourceDesc, first: u32) -> u32 {
    const TEXTURE_2D: u32 = 3;
    let first = first.max(over_cap(desc));
    if first == 0
        || !fills(desc)
        || desc.dimension != TEXTURE_2D
        || desc.depth_or_array_size != 1
        || desc.mip_levels <= 1
        || desc.sample_count > 1
    {
        return 0;
    }
    let Some(t) = texture_layout(desc).filter(|t| t.planes.len() == 1) else {
        return 0;
    };
    let layout = &t.planes[0].layout;
    if layout.desc.swizzle.xor() {
        return 0;
    }
    let block = u64::from(layout.desc.block.max(1));
    let mut base = read_from(layout, first).min(u32::from(desc.mip_levels) - 1);
    let whole = |side: u64| side != 0 && side.is_multiple_of(block);
    while base > 0 && !(whole(desc.width >> base) && whole(u64::from(desc.height) >> base)) {
        base -= 1;
    }
    base
}

/// The bytes of title memory a placed texture with the resource description
/// `desc` is read from for a view that starts at level `first`; `None` as
/// [`placed_bytes`]. Remembered: asked for every slot that is looked at.
#[cfg(windows)]
pub(crate) fn placed_bytes_from(desc: &[u32; 14], first: u32) -> Option<u64> {
    if first == 0 || !held_only() {
        return placed_bytes(desc);
    }
    type Known = std::collections::HashMap<([u32; 14], u32), Option<u64>>;
    thread_local! {
        static KNOWN: std::cell::RefCell<Known> = std::cell::RefCell::default();
    }
    KNOWN.with(|known| {
        *known.borrow_mut().entry((*desc, first)).or_insert_with(|| {
            let whole = placed_bytes(desc)?;
            // SAFETY: 56 bytes in the description's layout.
            let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
            let Some(t) = texture_layout(&d).filter(|t| t.planes.len() == 1) else {
                return Some(whole);
            };
            let layout = &t.planes[0].layout;
            Some(layout.bytes_from(read_from(layout, first)).min(whole))
        })
    })
}

/// Host copies replaced by ones with more levels, for as long as a thread
/// that asked for one may still be about to record its use
/// ([`host_resource`]): when, and the copy.
#[cfg(windows)]
static REPLACED: std::sync::Mutex<Vec<(u64, Made)>> = std::sync::Mutex::new(Vec::new());

/// Since the start: host copies made with a first level other than the
/// title's, and their bytes; host copies replaced by one with more levels;
/// bytes of title memory such copies' textures take whole.
#[cfg(windows)]
pub(crate) static HELD: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A view of the placed texture `this` that starts at level `first` is made
/// or brought up to date: a host copy without that level is replaced by one
/// with it (made and filled at the next use; the slots that show the old
/// one go on showing it until that is done).
#[cfg(windows)]
pub(crate) fn want_level(this: This, first: u32) {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() || !held_only() {
        return;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER || !r.host.placed.load(Relaxed) {
        return;
    }
    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    let Some((host, _)) = made.as_ref() else {
        r.host.wanted.fetch_min(first, Relaxed);
        return;
    };
    // A copy made small (for want of room, or shrunk) keeps its small levels
    // until `grow_small` lets it have more: replaced here, it was made small
    // again at once, and again at the next view of it, each old copy held for
    // a second before it went (runs lt1 and lt2: 18 GB of the card's 11 in
    // use within a minute, then a list that would not close).
    if r.host.small.load(Relaxed) != 0 {
        r.host.wanted.fetch_min(first, Relaxed);
        return;
    }
    if host.base == 0 || host.base <= base_level(&r.desc, first) {
        return;
    }
    // One the host GPU wrote holds what title memory does not: made again
    // from title memory it lost it (a baked make-up copied into such a
    // view's resource went black when the face came closer; ScarlettPort,
    // 2026-11-27). Kept; the copies into it make it whole first
    // (`crate::list`, [`placed_twins`]).
    if placed_copied() && crate::texture::host_wrote(this as usize) {
        return;
    }
    r.host.wanted.store(first, Relaxed);
    // Under the lock, as in `let_go_idle`.
    crate::texture::unstage(this);
    r.host.grown.store(true, Relaxed);
    HELD[2].fetch_add(1, Relaxed);
    if let Some(old) = made.take() {
        REPLACED.lock().unwrap_or_else(|e| e.into_inner()).push((crate::host::moment(), old));
    }
}

/// Whether a new texture the title fills is made from its small levels when
/// the card has no room ([`make_small`]) instead of waiting for room
/// (`VICTORY_SMALL_WHEN_FULL=0`: it waits, as before). Waiting, a slot of it
/// showed the neutral texture (black surfaces, indoors above all) or went on
/// showing the texture it showed before (`VICTORY_KEEP_SHOWN`: wrong
/// textures, the whole world in long sessions): the card stays full in play
/// (run lc1: over the line from the second minute on, 109,242 slots shown
/// neutral and 167,450 kept on another texture by then). A texture streamer
/// shows a texture from its small levels until the large ones are in; so
/// does this.
#[cfg(windows)]
pub(crate) fn small_when_full() -> bool {
    crate::toggled!("VICTORY_SMALL_WHEN_FULL") && held_only()
}

/// The most bytes of the console layout a host copy made for want of room
/// may take (`VICTORY_SMALL_COPY_KB`, 256 KiB by default: a 256x256 texture
/// of a byte a texel and its smaller levels).
#[cfg(windows)]
fn small_copy_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_SMALL_COPY_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256).max(16) << 10
    })
}

/// The level a small host copy of a texture described by `desc` begins at:
/// the first level whose levels from it on take at most `most` bytes of the
/// console layout, as the host can have it as level 0 ([`base_level`]); 0:
/// the texture cannot be cut so (one level, not 2D, an XOR layout ...).
#[cfg(windows)]
fn small_base(desc: &ResourceDesc, most: u64) -> u32 {
    let levels = u32::from(desc.mip_levels);
    if levels <= 1 {
        return 0;
    }
    let Some(t) = texture_layout(desc).filter(|t| t.planes.len() == 1) else {
        return 0;
    };
    let layout = &t.planes[0].layout;
    let first = (1..levels).find(|&level| layout.bytes_from(read_from(layout, level)) <= most).unwrap_or(levels - 1);
    base_level(desc, first)
}

/// Textures made small for want of room ([`make_small`]), oldest first, for
/// [`grow_small`].
#[cfg(windows)]
static SMALL: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Since the start: textures made small for want of room; those grown to
/// their levels again; those gone before they grew.
#[cfg(windows)]
pub(crate) static SMALL_COUNTS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Since the start: textures without a smaller level, small whole, made whole
/// for want of room ([`make_small`]).
#[cfg(windows)]
pub(crate) static SMALL_COUNTS_WHOLE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the start, why a texture waiting for room was not made small: the
/// switch off; not a texture the title fills; not placed; an alias; it has a
/// host copy; refused; no smaller level the host can begin at; then, counted
/// by the pass (`draw.rs`): the pass's count reached, the card past 97 % with
/// the blocks' free part, the slot's view neither a shader view of a texture
/// nor a view of a texture placed in the title's heap; an existing host
/// copy was reused while new small copies were blocked.
#[cfg(windows)]
pub(crate) static SMALL_WHY: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// Of the slots counted as with no texture view in [`SMALL_WHY`]: no view
/// read; a view of a buffer; an unordered access view; another view.
#[cfg(windows)]
pub(crate) static SMALL_NO_VIEW: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Textures made small for want of room and not grown yet.
#[cfg(windows)]
pub(crate) fn small_waiting() -> usize {
    SMALL.lock().unwrap_or_else(|e| e.into_inner()).len()
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SmallCopy {
    Existing,
    New,
}

/// When the card is full, reuse an existing copy or, if `can_allocate`,
/// admit a new copy with only its small levels ([`small_base`]).
/// Copies made small grow when there is room ([`grow_small`]).
#[cfg(windows)]
pub(crate) fn make_small(this: This, can_allocate: bool) -> Option<SmallCopy> {
    use std::sync::atomic::Ordering::Relaxed;
    let why = |reason: usize| {
        SMALL_WHY[reason].fetch_add(1, Relaxed);
        None
    };
    if this.is_null() || !small_when_full() {
        return why(0);
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER || !fills(&r.desc) {
        return why(1);
    }
    if !r.host.placed.load(Relaxed) {
        return why(2);
    }
    if alias_of(this).is_some() {
        return why(3);
    }
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    // It has a host copy already (a slot written with another view of it, or
    // a new record of the same view): shown from that copy, which takes no
    // more of the card. Held instead, the slot showed the neutral texture
    // while the card was full (run lt6: 31,402 such refusals, black models
    // indoors). A copy without all its levels is marked small, so that its
    // views do not replace it (`want_level`) before there is room.
    if let Some((host, _)) = made.as_ref() {
        SMALL_WHY[4].fetch_add(1, Relaxed);
        if !can_allocate {
            SMALL_WHY[10].fetch_add(1, Relaxed);
        }
        if host.base > 0 && r.host.small.load(Relaxed) == 0 {
            r.host.small.store(host.base, Relaxed);
            drop(made);
            SMALL.lock().unwrap_or_else(|e| e.into_inner()).push(this as usize);
            SMALL_COUNTS[0].fetch_add(1, Relaxed);
        }
        return Some(SmallCopy::Existing);
    }
    if !can_allocate {
        return None;
    }
    if r.host.creation.load(Relaxed) == CREATION_REFUSED {
        return why(5);
    }
    if r.host.small.load(Relaxed) != 0 || r.host.grown.load(Relaxed) {
        return Some(SmallCopy::New);
    }
    let base = small_base(&r.desc, small_copy_most());
    if base == 0 {
        // No smaller level to begin at (one level, a layout not cut so),
        // but small whole: all of it, as cheap as a small copy (run lt6:
        // 267,009 such refusals, each slot neutral while the card was full).
        if footprint(&r.desc).is_some_and(|f| f.size <= small_copy_most()) {
            SMALL_COUNTS_WHOLE.fetch_add(1, Relaxed);
            return Some(SmallCopy::New);
        }
        return why(6);
    }
    r.host.small.store(base, Relaxed);
    drop(made);
    SMALL.lock().unwrap_or_else(|e| e.into_inner()).push(this as usize);
    SMALL_COUNTS[0].fetch_add(1, Relaxed);
    Some(SmallCopy::New)
}

/// With room again: textures made small ([`make_small`]) get the levels
/// their views ask for, the oldest first, up to `most` bytes of their whole
/// console layouts this call. A host copy made small is replaced (as by
/// [`want_level`]: made and uploaded at the next texture pass, its slots
/// showing the small one until that upload has run); one not made yet just
/// loses the mark. Returns how many grew.
#[cfg(windows)]
pub(crate) fn grow_small(most: u64) -> usize {
    use std::sync::atomic::Ordering::Relaxed;
    let list = std::mem::take(&mut *SMALL.lock().unwrap_or_else(|e| e.into_inner()));
    if list.is_empty() {
        return 0;
    }
    let mut keep = Vec::new();
    let mut grew = 0;
    let mut bytes = 0u64;
    {
        // (Not waited for: the sweep holds the table a while; see
        // `copy_state_now`.)
        let Some(all) = textures_now() else {
            SMALL.lock().unwrap_or_else(|e| e.into_inner()).extend(list);
            return 0;
        };
        for at in list {
            if !all.contains(&at) {
                SMALL_COUNTS[2].fetch_add(1, Relaxed);
                continue;
            }
            // SAFETY: in the table, under its lock: a texture leaves it
            // before it is freed.
            let r = unsafe { &*(at as *const Resource) };
            if r.host.small.load(Relaxed) == 0 {
                continue;
            }
            if bytes >= most {
                keep.push(at);
                continue;
            }
            let mut made = match r.host.made.try_lock() {
                Ok(made) => made,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    keep.push(at);
                    continue;
                }
            };
            if made.as_ref().is_some_and(|(host, _)| {
                crate::pool::fresh(&host.texture) || crate::texture::ahead::is_pending(host)
            }) {
                keep.push(at);
                continue;
            }
            r.host.small.store(0, Relaxed);
            SMALL_COUNTS[1].fetch_add(1, Relaxed);
            // (A copy that holds the levels its views asked for, as one made
            // small for having a copy already may: kept, not made again.)
            let asked = r.host.wanted.load(Relaxed);
            if made
                .as_ref()
                .is_some_and(|(host, _)| host.base > 0 && (asked == u32::MAX || host.base > base_level(&r.desc, asked)))
            {
                crate::texture::unstage(at as This);
                r.host.grown.store(true, Relaxed);
                if let Some(old) = made.take() {
                    REPLACED.lock().unwrap_or_else(|e| e.into_inner()).push((crate::host::moment(), old));
                }
                drop(made);
                // Its slots are due at the next pass, which makes the copy
                // with the levels their views show and shows it once its
                // upload has run (`HostHeap::texture_slot_flip`): until then
                // they show the small one.
                remade_due(r);
            }
            bytes += footprint(&r.desc).map_or(0, |f| f.size);
            grew += 1;
        }
    }
    SMALL.lock().unwrap_or_else(|e| e.into_inner()).extend(keep);
    grew
}

/// The slots of title texture `r`, whose host copy was taken out to be made
/// again with other levels, are due at the next texture pass (as if its
/// memory had been mapped again: `descriptor::host::remapped`).
#[cfg(windows)]
fn remade_due(r: &Resource) {
    // Its first byte alone: the slots of views that begin there. The title
    // packs other textures where its larger levels would be, and a range of
    // its whole size made theirs due as well.
    crate::descriptor::host::remapped(r.data() as usize, 1);
}


#[cfg(any(windows, test))]
fn small_under_ceiling_for_fg(memory: Option<[u64; 4]>, free_blocks: u64, fg_active: bool) -> bool {
    match memory {
        Some([budget, used, ..]) => {
            let cap = if fg_active { whole_card_budget(budget, true) } else { budget / 100 * 97 };
            used.saturating_sub(free_blocks) < cap
        }
        None => true,
    }
}

#[cfg(any(windows, test))]
#[cfg_attr(not(test), expect(dead_code, reason = "preserving existing test entrypoint"))]
fn small_under_ceiling_for(memory: Option<[u64; 4]>, free_blocks: u64) -> bool {
    small_under_ceiling_for_fg(memory, free_blocks, false)
}

#[cfg(any(windows, test))]
fn small_room_for_fg(
    memory: Option<[u64; 4]>,
    free_blocks: u64,
    widest_free: u64,
    small_max: u64,
    fg_active: bool,
) -> bool {
    if memory.is_some_and(|[budget, used, ..]| texture_pool_over_budget(budget, used, free_blocks)) {
        return false;
    }
    small_under_ceiling_for_fg(memory, free_blocks, fg_active) || widest_free >= small_max
}

#[cfg(any(windows, test))]
#[cfg_attr(not(test), expect(dead_code, reason = "preserving existing test entrypoint"))]
fn small_room_for(memory: Option<[u64; 4]>, free_blocks: u64, widest_free: u64, small_max: u64) -> bool {
    small_room_for_fg(memory, free_blocks, widest_free, small_max, false)
}

#[cfg(windows)]
pub(crate) fn small_under_ceiling(memory: Option<[u64; 4]>) -> bool {
    let fg_active = crate::streamline::framegen_live() && crate::streamline::framegen_wanted() > 0;
    small_under_ceiling_for_fg(memory, crate::pool::texture_room(), fg_active)
}

/// Whether the card may still take small copies ([`make_small`]) while it has
/// no room for whole ones: what is in use, less the free part of the texture
/// blocks (a small copy is cut from those first: `crate::pool`), under 97
/// hundredths of its budget (or 92 hundredths while DLSS Frame Generation is
/// active; past the budget the system moves the card's memory into the PC's),
/// or an already-allocated pool block has a contiguous free range large
/// enough for a small copy (zero new VRAM committed) while live VRAM remains
/// under DXGI's budget.
#[cfg(windows)]
pub(crate) fn small_room(memory: Option<[u64; 4]>) -> bool {
    let fg_active = crate::streamline::framegen_live() && crate::streamline::framegen_wanted() > 0;
    small_room_for_fg(
        memory,
        crate::pool::texture_room(),
        crate::pool::texture_widest_free(small_copy_most()),
        small_copy_most(),
        fg_active,
    )
}

/// Counts for the memory line: host copies of textures the title fills
/// alive and their bytes; such copies let go as idle since the start and
/// their bytes; made again after that and their bytes; and host copies made
/// since the start.
#[cfg(windows)]
pub(crate) static KINDS: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// Title textures the host renders to or writes ([`fills`] false), since the
/// start: made, and released by the title. For the memory line: if the title
/// goes on making them and releases few, the host copies the sweep never lets
/// go are ones the title still holds (#791).
#[cfg(windows)]
pub(crate) static TARGET_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Every title texture alive (not buffers), by address: for the sweep and
/// the memory line. A texture leaves the table before it is freed.
#[cfg(windows)]
static TEXTURES: std::sync::Mutex<std::collections::BTreeSet<usize>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(windows)]
fn textures() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<usize>> {
    TEXTURES.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`textures`], or None while another thread holds the table.
#[cfg(windows)]
fn textures_now() -> Option<std::sync::MutexGuard<'static, std::collections::BTreeSet<usize>>> {
    match TEXTURES.try_lock() {
        Ok(all) => Some(all),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// A title resource held alive by an owned reference ([`alias_of`],
/// [`crate::descriptor::PinnedView`]); the reference is let go when this is
/// dropped. Fork PR #1336 (CwWwWwW, f8fab6fb), as carried in
/// CuteBooty/victory-8gb.
#[cfg(windows)]
pub(crate) struct Held(This);

// SAFETY: `Resource` is thread-safe (its reference count is atomic and its
// mutable fields are atomics or behind mutexes).
unsafe impl Send for Held {}
// SAFETY: as above.
unsafe impl Sync for Held {}

impl Held {
    /// Pins a live `Resource` by incrementing its reference count while it is
    /// still greater than zero. Returns `None` if `this` is null or is
    /// already being released.
    pub(crate) fn pin(this: This) -> Option<Self> {
        (!this.is_null() && crate::object::add_ref_alive(this)).then_some(Held(this))
    }

    /// The resource the handle keeps alive.
    #[cfg(windows)]
    pub(crate) fn get(&self) -> This {
        self.0
    }
}

impl Clone for Held {
    fn clone(&self) -> Self {
        crate::object::add_ref(self.0);
        Held(self.0)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        crate::object::release_boxed::<Resource>(self.0);
    }
}

/// The title textures the host renders to or writes (targets, depth,
/// unordered access), by the address of their memory: what a view the
/// title places in that memory in another format shows ([`alias_of`]). A
/// texture leaves the table before it is freed.
#[cfg(windows)]
static TARGETS_AT: std::sync::Mutex<std::collections::BTreeMap<u64, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// For `this`, a texture made for a view the title placed in memory
/// ([`texture_at`]): the title texture the host writes that lies in the
/// same memory, if there is one of the same size, levels and layers with
/// texels of the same width. The console reads such a texture through the
/// view as it is
/// (the title packs light as R9G9B9E5 into R32_UINT textures
/// with compute shaders, which cannot write R9G9B9E5, and samples them
/// through R9G9B9E5 views placed at the textures' addresses: the sky, the
/// sky and light probes, the bounced light the lighting pass adds). On the
/// host the two are two textures and what the shaders wrote exists in one
/// of them only: the other was filled from title memory, which nothing
/// writes, so everything read through such a view was black.
/// Textures of several levels or layers count too (the screen probes'
/// light atlas has four levels, the camera's sky light cache six layers,
/// the cloud and sky tables are volumes): only textures of one level and
/// one layer were found at first, and the programs behind the others read
/// the title's unwritten memory - the sky light cache's second stage wrote
/// all zeros from a first stage that held light (run 88).
/// `VICTORY_ALIAS_COPY=0`: none is found, as before; `=1`: only textures
/// of one level and one layer, as at first.
///
/// The texture is pinned under the table's lock and handed back held: once
/// the lock is let go the title can drop its last reference, and the
/// caller's alias copy still needs it (use-after-free, or a copy from the
/// next texture at the same address). One already being released is not
/// returned. Fork PR #1336 (CwWwWwW, f8fab6fb).
#[cfg(windows)]
pub(crate) fn alias_of(this: This) -> Option<Held> {
    alias_with(this, |other| crate::object::add_ref_alive(other).then(|| Held(other))).flatten()
}

/// Whether [`alias_of`] would find a live texture for `this`, for callers
/// that only ask: checks liveness under the table lock without bumping or
/// dropping the texture's reference count.
#[cfg(windows)]
pub(crate) fn is_aliased(this: This) -> bool {
    alias_with(this, crate::object::is_alive).unwrap_or(false)
}

/// The lookup behind [`alias_of`]: `found` runs on the texture while the
/// table's lock is still held.
#[cfg(windows)]
fn alias_with<R>(this: This, found: impl FnOnce(This) -> R) -> Option<R> {
    use std::sync::atomic::Ordering::Relaxed;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if this.is_null()
        || !*ON.get_or_init(|| std::env::var_os("VICTORY_ALIAS_COPY").is_none_or(|v| v != "0"))
    {
        return None;
    }
    static WHOLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let whole =
        *WHOLE.get_or_init(|| std::env::var_os("VICTORY_ALIAS_COPY").is_none_or(|v| v != "1"));
    let r = resource(this);
    // A level count of 0 asks for a full chain: not counted here.
    let one = |d: &ResourceDesc| {
        d.dimension != BUFFER
            && d.mip_levels >= 1
            && d.depth_or_array_size >= 1
            && (whole || (d.mip_levels == 1 && d.depth_or_array_size == 1))
            && d.sample_count <= 1
    };
    if !r.host.placed.load(Relaxed) || !fills(&r.desc) || !one(&r.desc) {
        return None;
    }
    // Under the table's lock: a texture leaves it before it is freed.
    let targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
    let other = *targets.get(&(r.data() as u64))? as This;
    let o = resource(other);
    const DEPTH: u32 = 0x2;
    let same = one(&o.desc)
        && o.desc.dimension == r.desc.dimension
        && o.desc.width == r.desc.width
        && o.desc.height == r.desc.height
        && o.desc.mip_levels == r.desc.mip_levels
        && o.desc.depth_or_array_size == r.desc.depth_or_array_size
        && o.desc.flags & DEPTH == 0
        && target_format(o.desc.format) == o.desc.format
        && element(o.desc.format).is_some_and(|e| e.1 == 1 && Some(e) == element(r.desc.format));
    if !same && r.desc.sample_count <= 1 {
        // What shaders wrote there is on the card in the other texture; this
        // one is filled from title memory, which they never reached. Each
        // kind of pair is said once.
        static SAID: std::sync::Mutex<std::collections::BTreeSet<[u32; 6]>> =
            std::sync::Mutex::new(std::collections::BTreeSet::new());
        let pair = [
            r.desc.width as u32,
            r.desc.height,
            r.desc.format,
            o.desc.width as u32,
            o.desc.height,
            o.desc.format,
        ];
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() < 64 && said.insert(pair) {
            tracing::warn!(
                view = ?this,
                texture = ?other,
                "a placed texture lies where a texture the host writes does, and is not like it (width, height, format of each): {pair:?}, levels {} and {}, layers {} and {}",
                r.desc.mip_levels, o.desc.mip_levels, r.desc.depth_or_array_size, o.desc.depth_or_array_size
            );
        }
    }
    // (Still under `targets`: a texture leaves the table before it is freed.)
    same.then(|| found(other))
}

/// Says (once per kind of pair, at most 64 lines) that the texture the
/// title placed at `address` ([`texture_at`]), `this`, lies inside the
/// memory of a texture the host renders to or writes without starting
/// where that texture starts. [`alias_of`] finds only a view at the very
/// start; one placed further in (a level, a layer, a corner of an atlas) is
/// filled from title memory, which the host's writes never reach: what
/// lay there before (another texture's bytes) or zeros. Diagnostics for
/// textures that read as noise or black where the title rendered them.
#[cfg(windows)]
fn placed_inside_target(address: u64, this: This) {
    let hit = {
        let targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
        let Some((&start, &other)) = targets.range(..address).next_back() else {
            return;
        };
        // Keep `TARGETS_AT` locked while reading `o.desc` so a concurrent
        // free/drop cannot unregister and free `other` before it is read.
        let o = resource(other as This);
        footprint(&o.desc)
            .map(|f| f.size)
            .filter(|&size| address < start.saturating_add(size))
            .map(|size| (start, other, size, o.desc.flags, o.desc.width as u32, o.desc.height, o.desc.format, o.desc.mip_levels))
    };
    let Some((start, other, size, target_flags, ow, oh, ofmt, omip)) = hit else {
        return;
    };
    let r = resource(this);
    static SAID: std::sync::Mutex<std::collections::BTreeSet<[u32; 8]>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let pair = [
        r.desc.width as u32,
        r.desc.height,
        r.desc.format,
        u32::from(r.desc.mip_levels),
        ow,
        oh,
        ofmt,
        u32::from(omip),
    ];
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < 64 && said.insert(pair) {
        tracing::warn!(
            view = ?this,
            texture = ?other,
            offset = format_args!("{:#x}", address - start),
            target_bytes = size,
            target_flags = format_args!("{:#x}", target_flags),
            "a placed texture lies inside the memory of a texture the host writes, not at its start: it is filled from title memory, which the host's writes never reach (width, height, format, levels of each): {pair:?}"
        );
    }
}

/// Whether host copies are made on first use. On by default;
/// `VICTORY_LAZY_TEXTURES=0` makes each when the title creates its texture,
/// as before.
#[cfg(windows)]
fn lazy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAZY_TEXTURES").is_none_or(|v| v != "0"))
}

/// Whether a texture described by `desc` takes its contents from title
/// memory: one the host neither renders to nor writes (no target, depth or
/// unordered access flag). Its host copy can be made again from that
/// memory; any other texture's contents exist on the host alone.
#[cfg(windows)]
fn fills(desc: &ResourceDesc) -> bool {
    const TARGET_DEPTH_UNORDERED: u32 = 0x7;
    desc.dimension != BUFFER && desc.flags & TARGET_DEPTH_UNORDERED == 0
}

/// Whether the title fills texture `this` itself ([`fills`]).
#[cfg(windows)]
pub(crate) fn title_fills(this: This) -> bool {
    !this.is_null() && fills(&resource(this).desc)
}

/// Whether a texture described by `desc` gets its host copy when a view of
/// it is written into a view heap, instead of on its first use: one the
/// host writes through unordered access alone (no target or depth flag)
/// whose texels take `most` bytes or fewer.
///
/// A host copy is made when a list names its texture. A target or a depth
/// texture is always named, by the list that binds it. A texture written
/// through unordered access may never be: the title's programs can take
/// both the view they write and the view they read from the view heap by an
/// index they read from a buffer, and then no list names it. The terrain's
/// virtual texture does: its page table (256x256 R16_UINT, six levels) is
/// written by `terrain_indirection_texture:CS_UpdateIndirection` and read
/// by the tessellated terrain's `PS_TexturedDeferred` that way. Its slot
/// waited for a whole run and read as nothing, so every lookup gave page 0:
/// one tile of the atlas repeated over the ground next to water, and
/// changed as the title drew that page again.
///
/// The size keeps this to tables. Of the 39 such textures nothing else had
/// made after 4,200 frames at a beach, 33 were under 1 MiB (1.9 MiB
/// together, the page table among them); the other six took 91 MiB.
#[cfg(windows)]
fn made_with_view(desc: &ResourceDesc, most: u64) -> bool {
    const TARGET_DEPTH_UNORDERED: u32 = 0x7;
    const UNORDERED: u32 = 0x4;
    if desc.dimension == BUFFER || desc.flags & TARGET_DEPTH_UNORDERED != UNORDERED {
        return false;
    }
    let Some((bytes, block_width, block_height)) = texel_block(desc.format) else {
        return false;
    };
    let mips = mip_count(desc);
    if mips > u64::BITS {
        return false;
    }
    let (width, height) = (desc.width, u64::from(desc.height));
    let layers = u64::from(desc.depth_or_array_size.max(1));
    let samples = u64::from(desc.sample_count.max(1));
    let mut remaining = most;
    for mip in 0..mips {
        let depth = if desc.dimension == TEXTURE_3D { (layers >> mip).max(1) } else { layers };
        let size = (width >> mip).max(1).div_ceil(block_width)
            .saturating_mul((height >> mip).max(1).div_ceil(block_height))
            .saturating_mul(bytes)
            .saturating_mul(depth)
            .saturating_mul(samples);
        let Some(after) = remaining.checked_sub(size) else { return false };
        remaining = after;
    }
    true
}

/// Whether texture `this` gets its host copy when a view of it is written
/// into a view heap ([`made_with_view`]). `VICTORY_UNORDERED_NOW_KB` is the
/// most its texels take, 1024 by default; 0: none does, as before.
#[cfg(windows)]
pub(crate) fn made_with_its_view(this: This) -> bool {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| {
        std::env::var("VICTORY_UNORDERED_NOW_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .and_then(|kb| kb.checked_mul(1024))
            .unwrap_or(1 << 20)
    });
    !this.is_null() && most > 0 && made_with_view(&resource(this).desc, most)
}

#[cfg(windows)]
const CREATION_PRESSURED: u8 = 1;
#[cfg(windows)]
const CREATION_REFUSED: u8 = 2;

/// Whether `this` is a texture whose host copy is not made yet (and may
/// still be): a descriptor slot written with a view of it waits
/// (`crate::descriptor::make_waiting`).
#[cfg(windows)]
pub(crate) fn host_waits(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    let r = resource(this);
    let state = r.host.creation.load(std::sync::atomic::Ordering::Relaxed);
    r.desc.dimension != BUFFER
        && state != CREATION_REFUSED
        && (lazy() || state == CREATION_PRESSURED)
        && r.host.made.lock().unwrap_or_else(|e| e.into_inner()).is_none()
}

/// The host side of title texture `this`: made now if it is not there and
/// `make` says so. `None` for buffers and for textures the host refuses.
#[cfg(windows)]
fn hosted(this: This, make: bool) -> Option<Made> {
    hosted_with(this, make, try_host_texture).ok().flatten()
}

/// The allocation is still eligible after the renderer's memory cooldown.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct TextureDeferred;

#[cfg(windows)]
fn hosted_with(
    this: This,
    make: bool,
    create: impl FnOnce(&ResourceDesc, u32, *const c_void, bool, Option<(usize, u64)>) -> TextureAllocation,
) -> Result<Option<Made>, TextureDeferred> {
    use std::sync::atomic::Ordering::Relaxed;
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return Ok(None);
    }
    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    if made.is_none() {
        let state = r.host.creation.load(Relaxed);
        if !make || state == CREATION_REFUSED {
            return Ok(None);
        }
        if state == CREATION_PRESSURED && crate::residency::upload_refused() {
            return Err(TextureDeferred);
        }
        // A texture placed over a texture shaders write takes that texture's
        // host copy ([`alias_share`]). Before everything below on purpose:
        // the view never gets a copy of its own, so it is never made level
        // by level or cut for `VICTORY_TEXTURE_QUALITY`.
        if let Some(shared) = shared_source(this) {
            let n = ALIAS_SHARE_COUNTS[1].fetch_add(1, Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                tracing::info!(
                    times = n,
                    view = ?this,
                    format = pc_format(r.desc.format),
                    width = r.desc.width,
                    height = r.desc.height,
                    levels = r.desc.mip_levels,
                    layers = r.desc.depth_or_array_size,
                    castable_made = ALIAS_SHARE_COUNTS[0].load(Relaxed),
                    "a placed texture shares the host copy of the texture it lies over (VICTORY_ALIAS_SHARE)"
                );
            }
            *made = Some(shared);
            r.host.shared_alias.store(true, Relaxed);
            crate::descriptor::texture_made(this as usize);
            r.host.used.store(crate::host::moment(), Relaxed);
            return Ok(made.clone());
        }
        let clear = r
            .host
            .clear
            .as_ref()
            .map_or(std::ptr::null(), |c| std::ptr::from_ref(c).cast::<c_void>());
        // Levels on demand (`crate::tiles`): a texture the title places in
        // memory and fills, of a megabyte or more, that does not hold all
        // its levels now, is made without memory and given it level by
        // level. It does not hold them all if its memory is not all
        // mapped, if the next texture starts inside its span, or if a
        // view of it starts below level 0. Every other texture, and this
        // one if the card will not have it so, is made as before.
        const TEXTURE_2D: u32 = 3;
        let mut tiled = None;
        let mut texture = None;
        let shape_fits = fills(&r.desc)
            && r.desc.dimension == TEXTURE_2D
            && r.desc.depth_or_array_size == 1
            && r.desc.mip_levels > 1
            && r.desc.sample_count <= 1;
        if shape_fits && r.host.placed.load(Relaxed) && crate::tiles::wanted() && !crate::pool::texture_growth_restricted() {
            let bytes = footprint(&r.desc).map_or(0, |f| f.size);
            let start = r.data() as u64;
            // What the upload can read: a console layout, no XOR mode
            // (`crate::texture` `staging`).
            let readable = texture_layout(&r.desc).is_some_and(|t| !t.planes[0].layout.desc.swizzle.xor());
            let partly = readable
                && bytes >= crate::tiles::floor()
                && (!crate::texture::committed(r.data().cast_const(), bytes as usize)
                    || crate::descriptor::host::next_start(start, start.saturating_add(bytes)).is_some()
                    || crate::descriptor::host::first_viewed(start).is_some_and(|first| first > 0));
            let reserved = if partly { host_texture_as(&r.desc, r.host.state, clear, true, None).map(|(t, _)| t) } else { None };
            let cut = reserved
                .as_ref()
                .zip(crate::host::host())
                .and_then(|(t, host)| crate::tiles::Tiled::make(&host.device, t, u32::from(r.desc.mip_levels)));
            // (Both or neither: a reserved texture the card will not cut
            // into tiles is dropped here, and the old kind is made below.)
            if cut.is_some() {
                tiled = cut;
                texture = reserved;
            }
        }
        // The levels views show ([`held_only`]), those of the slots shaders
        // pick by index among them.
        let mut base = 0;
        // Levels views show that the copy leaves out ([`over_cap`]).
        let mut capped = 0;
        if shape_fits && r.host.placed.load(Relaxed) && held_only() && !is_aliased(this) {
            let wanted = r.host.wanted.load(Relaxed);
            let viewed = crate::descriptor::host::first_viewed(r.data() as u64).unwrap_or(u32::MAX);
            let first = wanted.min(viewed);
            if first != u32::MAX {
                base = base_level(&r.desc, first);
                capped = base.saturating_sub(first);
            } else if texture_max() > 0 {
                // No view is known yet: the cap holds for those too.
                base = base_level(&r.desc, 0);
                capped = base;
            }
            // Made small for want of room ([`make_small`]): from that level
            // on (a level the host can have as level 0, as `base` is).
            base = base.max(r.host.small.load(Relaxed));
        }
        let alias = (!fills(&r.desc)).then(|| (r.data() as usize, footprint(&r.desc).map_or(0, |f| f.size)));
        let created = match texture {
            Some(texture) => Ok(Some((texture, None))),
            // Parked by the moves ([`park`]): made in the PC's memory.
            None if r.host.park.load(Relaxed) && crate::pool::park_on() => {
                crate::pool::parked_next(|| create(&r.desc.levels_from(base), r.host.state, clear, false, alias))
            }
            None => create(&r.desc.levels_from(base), r.host.state, clear, false, alias),
        };
        let (texture, aliased_rt) = match created {
            Ok(Some(texture)) => texture,
            Err(TextureAllocError::ParkDeferred) => {
                r.host.creation.store(CREATION_PRESSURED, Relaxed);
                return Err(TextureDeferred);
            }
            Ok(None) if fills(&r.desc) && (crate::pool::texture_growth_restricted() || FirstUploadBudget::deferred()) => {
                // Reusing existing pool blocks or deferring block growth is
                // temporary budget pressure, never a permanent format refusal.
                return Err(TextureDeferred);
            }
            Err(TextureAllocError::D3d(error)) if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY => {
                crate::residency::allocation_error(&error);
                r.host.creation.store(CREATION_PRESSURED, Relaxed);
                return Err(TextureDeferred);
            }
            _ => {
                r.host.creation.store(CREATION_REFUSED, Relaxed);
                return Ok(None);
            }
        };
        if state == CREATION_PRESSURED {
            r.host.creation.store(0, Relaxed);
        }
        r.host.twin_tried.store(false, Relaxed);
        // A castable texture is made in the common layout, which with legacy
        // barriers is the common state ([`committed_castable`]).
        let state = if is_castable(&texture) {
            0
        } else {
            crate::host::legal_state(&texture, crate::host::texture_state(r.host.state))
        };
        let mut host = match (tiled, aliased_rt) {
            (Some(tiled), _) => HostTexture::new_tiled(texture, state, tiled),
            (None, Some((fp, overflow))) => HostTexture::new_aliased_rt(texture, state, fp, overflow),
            (None, None) => HostTexture::new(texture, state),
        };
        host.base = base;
        if capped > 0 {
            // About: each larger level is four times the one below it.
            CAPPED[0].fetch_add(1, Relaxed);
            CAPPED[1].fetch_add(host.bytes.saturating_mul((1u64 << (2 * capped.min(15))) - 1), Relaxed);
        }
        host.grown.store(r.host.grown.swap(false, Relaxed), Relaxed);
        if base > 0 {
            HELD[0].fetch_add(1, Relaxed);
            HELD[1].fetch_add(host.bytes, Relaxed);
            HELD[3].fetch_add(footprint(&r.desc).map_or(0, |f| f.size), Relaxed);
        }
        host.filled = fills(&r.desc);
        if host.filled {
            KINDS[0].fetch_add(1, Relaxed);
            KINDS[1].fetch_add(host.bytes, Relaxed);
        }
        if r.host.gone.load(Relaxed) {
            KINDS[4].fetch_add(1, Relaxed);
            KINDS[5].fetch_add(host.bytes, Relaxed);
        }
        // Let go as superseded and made again: clear the mark and record churn.
        r.host.superseded.store(false, Relaxed);
        let superseded_gone = r.host.superseded_gone.swap(0, Relaxed);
        if superseded_gone != 0 {
            PLACED_SUPERSEDED[4].fetch_add(1, Relaxed);
            if !crate::host::long_ago(superseded_gone, SUPERSEDED_BACK_MS, 0) {
                PLACED_SUPERSEDED[3].fetch_add(1, Relaxed);
            }
        }
        KINDS[6].fetch_add(1, Relaxed);
        *made = Some((std::sync::Arc::new(host), None));
        r.host.shared_alias.store(false, Relaxed);
        r.host.moved.store(false, Relaxed);
        // Slots the title wrote with views of it while it had no host copy
        // are made before the next submission runs.
        crate::descriptor::texture_made(this as usize);
        // Let go by `slot_evict` (`VICTORY_SLOT_EVICT=1`) and back: counted,
        // and not taken so again for a while (memory stack by skornuta,
        // skornuta/victory-memory-stack 57fb136, GPL-3.0).
        let evicted = r.host.slot_evicted.swap(0, Relaxed);
        if evicted != 0 {
            let now = crate::host::moment();
            SLOT_EVICT[3].fetch_add(1, Relaxed);
            SLOT_EVICT[4].fetch_add(u64::from(!crate::host::long_ago(evicted, FAST_BACK_MS, 0)), Relaxed);
            SLOT_EVICT[5].fetch_add(now.wrapping_sub(evicted) & 0xffff_ffff, Relaxed);
            r.host.slot_returned.store(now.max(1), Relaxed);
        }
    }
    let now = crate::host::moment();
    if r.host.used.load(Relaxed) != now {
        r.host.used.store(now, Relaxed);
        if crate::cardledger::on()
            && let Some((host, twin)) = made.as_ref()
        {
            crate::cardledger::touch(&host.texture);
            if let Some(twin) = twin {
                crate::cardledger::touch(&twin.colour.texture);
                if let Some(plane) = &twin.plane {
                    crate::cardledger::touch(&plane.texture);
                }
            }
        }
    }
    Ok(made.clone())
}

/// The host copy of title texture `this` if it is made, without making it
/// (for diagnostics, which must not count as a use).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_made(
    this: This,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    let (host, _) = hosted(this, false)?;
    Some(host.texture.clone())
}

/// Unconditional host-texture floor for a given local VRAM budget (`None` when
/// the adapter does not report one): up to 2 GiB, capped at a quarter of the
/// reported budget so 4–6 GiB cards do not bypass the budget check early.
#[cfg(any(windows, test))]
fn texture_floor_bytes(vram_budget: Option<u64>) -> u64 {
    const MAX_FLOOR: u64 = 2 << 30;
    match vram_budget {
        Some(budget) => MAX_FLOOR.min(budget / 4),
        None => MAX_FLOOR,
    }
}

#[cfg(any(windows, test))]
fn below_texture_floor(filled: u64, budget: Option<u64>) -> bool {
    filled < texture_floor_bytes(budget)
}

/// The cap on the bytes of host copies of title textures on a PC of under 24 GB
/// of RAM (`residency::small_host_ram`), `VICTORY_TEXTURE_CAP_MB`: unset, 1024 MB
/// there and none elsewhere; `0`, none; a number of MB, that. Not with
/// `VICTORY_TEXTURE_BUDGET_MB`, whose limit is absolute.
///
/// There Windows lets the card share at most half the RAM, and past the card's
/// own budget what the layer makes goes into that shared part. On a PC of
/// 13.9 GB with an RTX 5060 Ti 8 GB (a shared budget of 6,502 MB) the textures
/// took 3.4 GB of the card, the host copies of title buffers found it full
/// ("no card copy for a title buffer"), 1,132 MB of them were on the card and
/// some 4.4 GB in the shared memory, and the world's load grew them by 712 MB in
/// 5.6 s: 0x8007000E at the end of the load in four starts of four, whatever
/// the console, picture size or page file (2026-11-29). At the load's peak the
/// card held 2.2 GB of textures, 2.1 GB of buffer copies and 2.4 GB of the rest,
/// and each GB the textures give up the buffer copies take from the shared
/// memory. Held to 2 GB (the face allowance, below, past it) four starts of four
/// still stopped, the shared memory at 6.56 to 6.76 GB; to 1.5 GB one start
/// passed the load with 32 MB to spare; to 1 GB four starts of five played the
/// six minutes measured, the shared memory at most 5,666 to 6,108 MB (the fifth
/// stopped at 6,644 MB, its buffer copies peaking 378 MB higher than a start
/// that played on).
#[cfg(any(windows, test))]
fn texture_cap_for(small_ram: bool, setting: Option<&str>) -> Option<u64> {
    const SMALL_HOST_CAP: u64 = 1 << 30;
    match setting.map(str::trim) {
        Some(mb) => mb.parse::<u64>().ok().filter(|&mb| mb > 0).map(|mb| mb << 20),
        None => small_ram.then_some(SMALL_HOST_CAP),
    }
}

/// [`texture_cap_for`] this PC, said once.
#[cfg(windows)]
fn texture_cap() -> Option<u64> {
    static CAP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        if texture_budget_limit().is_some() {
            return None;
        }
        let setting = std::env::var("VICTORY_TEXTURE_CAP_MB").ok();
        let cap = texture_cap_for(crate::residency::small_host_ram(), setting.as_deref());
        if let Some(cap) = cap {
            tracing::info!(
                cap_mb = cap >> 20,
                "host copies of title textures held to a cap, so that the card keeps room for the copies of title buffers \
                 (a PC of under 24 GB of RAM; VICTORY_TEXTURE_CAP_MB=0: none, =<MB>: that)"
            );
        }
        cap
    })
}

/// The byte limit on host copies of title textures, if
/// `VICTORY_TEXTURE_BUDGET_MB` is set.
#[cfg(windows)]
fn texture_budget_limit() -> Option<u64> {
    static LIMIT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let mb = std::env::var("VICTORY_TEXTURE_BUDGET_MB").ok()?;
        mb.trim().parse::<u64>().ok().map(|mb| mb << 20)
    })
}

/// Byte size of title texture object `this`'s console layout, for upload
/// headroom accounting when a `View::Shader` has no host copy yet.
#[cfg(windows)]
pub(crate) fn object_texture_bytes(this: This) -> Option<u64> {
    if this.is_null() {
        return None;
    }
    footprint(&resource(this).desc).map(|f| f.size)
}

/// Whether more host copies of textures the title fills may be made for
/// shaders that pick textures by index (`draw.rs` `heap_textures`): always
/// up to [`texture_floor_bytes`] bytes of them, beyond that while the card's
/// memory in use by this process is under nine tenths of the budget the system
/// gives it ([`room_percent`] says another share; `VICTORY_TEXTURE_BUDGET_MB`
/// sets a limit on those copies' bytes instead). The default reserve is 3 GiB,
/// or 2.5 GiB when the DXGI budget is at most 8 GiB. Past the budget the system
/// moves the card's memory into the PC's,
/// which ended runs 20 and 24.
#[cfg(windows)]
pub(crate) fn room(memory: Option<[u64; 4]>) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    const WITHOUT_BUDGET: u64 = 4 << 30;
    let limit = texture_budget_limit();
    // (With the tiles of the copies made level by level, whose own bytes
    // count as none: `crate::tiles`.)
    let filled = KINDS[1].load(Relaxed) + crate::tiles::given_total();
    if let Some(limit) = limit {
        return filled < limit;
    }
    // Before the floor: on a card of 8 GB the floor is a quarter of its budget,
    // under the cap; a cap set lower than the floor is what was asked.
    if texture_cap().is_some_and(|cap| filled >= cap) {
        return false;
    }
    if below_texture_floor(filled, memory.map(|[budget, ..]| budget)) {
        return true;
    }
    match memory {
        // What is kept for card copies of title buffers not made yet
        // (`crate::shadow::card_room_kept`) and for the render targets a
        // world makes in its first frame ([`targets_room_kept`]) counts as
        // used.
        Some([budget, used, ..]) => {
            // Keep a bounded part of the line for slots that have never had a
            // host texture: those draw black while the normal queue fills the
            // line. The 72% setting is unchanged; this only reserves headroom
            // inside it.
            let line = room_line(budget).saturating_sub(face_headroom_bytes());
            let credited = queue_use(memory, used) < line;
            // The card's memory in use as the system counts it, with what
            // lies free in texture blocks (`VICTORY_ROOM_REAL`, on by default;
            // `=0` as before). Ported from readmet3xt-lab/foxhound commit
            // 4349ab56 (GPL-3.0-or-later). The room above takes that free space
            // for room, which it is only for a texture that fits a hole: when
            // fragmented holes let `used - free_in_blocks` stay below `line`
            // even though process usage is within 256 MiB of `budget` (or over
            // it), new heap allocations push card memory into system RAM and
            // risk TDRs.
            if real_budget_blocks(credited, budget, used) {
                let n = ROOM_REAL[0].fetch_add(1, Relaxed) + 1;
                let on = room_real();
                if n == 1 || n.is_multiple_of(20_000) {
                    tracing::info!(
                        times = n,
                        in_use_mb = used >> 20,
                        budget_mb = budget >> 20,
                        free_in_blocks_mb = crate::pool::texture_room() >> 20,
                        refused = on,
                        "room for textures by what lies free in texture blocks alone: the card's memory in use is at its budget (VICTORY_ROOM_REAL, on unless =0, says no room then)"
                    );
                }
                return room_allowed(credited, budget, used, on);
            }
            credited
        }
        None => filled < WITHOUT_BUDGET,
    }
}

/// The card's memory in use as the texture queue counts it ([`room`]) and
/// slot eviction with it ([`slot_evict`]): `used` as the system says, less
/// what lies free in texture blocks, plus what is kept for card copies of
/// title buffers not made yet and for render targets.
#[cfg(windows)]
fn queue_use(memory: Option<[u64; 4]>, used: u64) -> u64 {
    counted_use(used, crate::pool::texture_room(), crate::shadow::card_room_kept() + targets_room_kept(memory))
}

/// [`queue_use`] from its parts.
#[cfg_attr(not(windows), allow(dead_code))]
fn counted_use(used: u64, free_in_blocks: u64, kept: u64) -> u64 {
    used.saturating_sub(free_in_blocks) + kept
}

/// How near its budget the card's memory in use may come before
/// `VICTORY_ROOM_REAL` says there is no room ([`room`]).
#[cfg(any(windows, test))]
const REAL_MARGIN: u64 = 256 << 20;

/// Since the start: askings of [`room`] that found room by the free space in
/// texture blocks alone, with the card's memory in use at its budget.
#[cfg(windows)]
static ROOM_REAL: [std::sync::atomic::AtomicU64; 1] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 1];

/// Whether `credited` found room only by subtracting fragmented free space in
/// texture blocks while process VRAM usage is within [`REAL_MARGIN`] of
/// `budget` (inclusive) or over it.
///
/// Ported from `readmet3xt-lab/foxhound` commit `4349ab56` (GPL-3.0-or-later).
#[cfg(any(windows, test))]
fn real_budget_blocks(credited: bool, budget: u64, used: u64) -> bool {
    credited && used >= budget.saturating_sub(REAL_MARGIN)
}

/// Applies the `VICTORY_ROOM_REAL` guard decision when `guard_on` is enabled.
#[cfg(any(windows, test))]
fn room_allowed(credited: bool, budget: u64, used: u64, guard_on: bool) -> bool {
    credited && !(guard_on && real_budget_blocks(credited, budget, used))
}

#[cfg(windows)]
fn room_real() -> bool {
    crate::toggled!("VICTORY_ROOM_REAL")
}

/// The ordinary queue's answer for the byte counts in the room log. The
/// log only samples the automatic budget, and first uploads have their own
/// allowance and log line.
#[cfg(windows)]
pub(crate) fn room_status(budget: u64, used: u64, filled: u64, credited: bool) -> &'static str {
    room_status_for(budget, used, filled, credited, room_real())
}

#[cfg(any(windows, test))]
fn room_status_for(budget: u64, used: u64, filled: u64, credited: bool, guard_on: bool) -> &'static str {
    if below_texture_floor(filled, Some(budget)) {
        "room for ordinary uploads (under the automatic texture floor)"
    } else if room_allowed(credited, budget, used, guard_on) {
        "room for ordinary uploads"
    } else if credited {
        "no room for ordinary uploads (raw use near or over the DXGI budget)"
    } else {
        "no room for ordinary uploads"
    }
}

/// `VICTORY_TEXTURE_FIRST_UPLOAD_MB` (default 128, 0..=512), the bounded
/// allowance over the normal 72% line for slots that draw black until they
/// have a host texture. 0 keeps the old strict line.
#[cfg(windows)]
/// The bytes of the card's budget first uploads leave free
/// (`VICTORY_TEXTURE_KEEP_FREE_MB`, default 512; 0: no such reserve, as
/// before). A run that ran to its budget had the driver refuse a command
/// list and end the run (2026-11-30, 8 GiB card); 512 MB was the free space
/// a run that did not end there had. More free space makes the idle sweep
/// take copies the scene is using.
#[cfg(windows)]
fn keep_free_bytes() -> u64 {
    static KEEP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_KEEP_FREE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(512 << 20, |mb| mb.min(8192) << 20)
    })
}

/// The bytes of host texture copies the dynamic reserve leaves room for:
/// the card's budget less \`VICTORY_TEXTURE_KEEP_FREE_MB\` and the bytes the
/// title holds on the card that are not host copies or free texture-pool
/// blocks (render targets, buffers, scratch). \`None\` with the reserve off or
/// no card query.
#[cfg(any(windows, test))]
fn dynamic_texture_cap_for(
    memory: Option<[u64; 4]>,
    keep: u64,
    total: u64,
    free_blocks: u64,
) -> Option<u64> {
    if keep == 0 {
        return None;
    }
    let [budget, used, ..] = memory?;
    let others = used
        .saturating_sub(free_blocks)
        .saturating_sub(total);
    Some(budget.saturating_sub(keep).saturating_sub(others))
}

/// Local-VRAM texture bytes with parked PC-memory copies excluded so shared
/// spillover does not trigger false local-VRAM caps or `FilledCeiling` refusals.
#[cfg(any(windows, test))]
fn card_filled_bytes(total: u64, parked: Option<u64>) -> u64 {
    total.saturating_sub(parked.unwrap_or(0))
}

#[cfg(windows)]
fn card_host_texture_bytes() -> u64 {
    let total = HOST_TEXTURES[1].load(std::sync::atomic::Ordering::Relaxed);
    card_filled_bytes(total, crate::pool::park_on().then(|| crate::pool::parked_now()[1]))
}

#[cfg(windows)]
fn dynamic_texture_cap(memory: Option<[u64; 4]>) -> Option<u64> {
    dynamic_texture_cap_for(
        memory,
        keep_free_bytes(),
        card_host_texture_bytes(),
        crate::pool::texture_room(),
    )
}

#[cfg(any(windows, test))]
fn dynamic_texture_cap_allows(
    memory: Option<[u64; 4]>,
    keep: u64,
    total: u64,
    free_blocks: u64,
    reserve: u64,
    widest_free: impl FnOnce() -> u64,
) -> bool {
    let Some(cap) = dynamic_texture_cap_for(memory, keep, total, free_blocks) else {
        return true;
    };
    if total.saturating_add(reserve) <= cap {
        return true;
    }
    reserve <= free_blocks && reserve <= widest_free()
}

#[cfg(windows)]
pub(crate) fn dynamic_texture_cap_fits(memory: Option<[u64; 4]>, reserve: u64) -> bool {
    let total = card_host_texture_bytes();
    dynamic_texture_cap(memory).is_none_or(|cap| total.saturating_add(reserve) <= cap)
}

fn first_upload_allowance_mb() -> u64 {
    static ALLOWANCE_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ALLOWANCE_MB.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_FIRST_UPLOAD_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(128)
            .clamp(0, 512)
    })
}

#[cfg(windows)]
thread_local! {
    static FIRST_UPLOAD_BUDGET: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The background pass can admit a first upload based on the title's
/// footprint and free space in the texture pool. Check again at allocation:
/// placement can fail to find a usable range, and a new heap costs 64 MiB
/// even if the texture fits in a few KiB (#3374).
/// `VICTORY_FIRST_UPLOAD_VRAM_GUARD=0` restores the earlier admission for A/B runs.
#[cfg(windows)]
pub(crate) struct FirstUploadBudget(Option<bool>);

#[cfg(windows)]
impl FirstUploadBudget {
    pub(crate) fn new() -> Self {
        Self(FIRST_UPLOAD_BUDGET.replace(Some(false)))
    }

    /// Serialize first-upload budget checks with the allocations they admit.
    pub(crate) fn lock_growth() -> Option<std::sync::MutexGuard<'static, ()>> {
        static GROWTH: std::sync::Mutex<()> = std::sync::Mutex::new(());
        FIRST_UPLOAD_BUDGET.get().is_some().then(|| GROWTH.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn deferred() -> bool {
        FIRST_UPLOAD_BUDGET.get() == Some(true)
    }

    fn defer(bytes: u64) {
        FIRST_UPLOAD_BUDGET.set(Some(true));
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n == 1 || n.is_multiple_of(1024) {
            tracing::info!(bytes, deferred = n, "first texture uploads waiting for a new allocation to fit the video memory budget");
        }
    }
}

#[cfg(windows)]
impl Drop for FirstUploadBudget {
    fn drop(&mut self) {
        FIRST_UPLOAD_BUDGET.set(self.0);
    }
}

#[cfg(windows)]
pub(crate) fn first_upload_growth_fits(memory: Option<[u64; 4]>, bytes: u64) -> bool {
    memory.is_none_or(|[budget, used, ..]| bytes <= budget.saturating_sub(used))
}

/// A small, hard-capped allowance over the normal texture room line, spent
/// only on a slot that has never had a host texture: that slot draws black
/// while it waits ([`draw.rs`](crate::draw)'s face-texture note). It never
/// crosses 80% of the card's budget. Render-target and buffer-copy reserves
/// still have to fit in the remaining budget, so a burst that would exhaust
/// Whole-card budget ceiling for allocating *new* texture blocks: leaves
/// 8% headroom below DXGI's budget when frame generation is active so
/// dynamic FG allocations do not push VRAM into Windows paging stalls.
#[cfg(any(windows, test))]
fn whole_card_budget(budget: u64, framegen_active: bool) -> u64 {
    if framegen_active { budget / 100 * 92 } else { budget }
}

/// Whether live card use would still be at the DXGI budget with every free
/// texture-pool range returned. Filling those ranges delays recovery.
#[cfg(any(windows, test))]
pub(crate) fn texture_pool_over_budget(budget: u64, used: u64, free_blocks: u64) -> bool {
    used.saturating_sub(free_blocks) >= budget
}

#[cfg(windows)]
pub(crate) fn first_upload_reuse_only(memory: Option<[u64; 4]>) -> bool {
    let fg_active = crate::streamline::framegen_live() && crate::streamline::framegen_wanted() > 0;
    memory.is_some_and(|[budget, used, ..]| used >= whole_card_budget(budget, fg_active))
}

/// the card as a whole shuts it off.
/// `VICTORY_TEXTURE_FIRST_UPLOAD_MB` (default 128, 0..=512) sets it; 0 keeps
/// the old strict line.
#[cfg(windows)]
pub(crate) fn room_for_first_upload(
    memory: Option<[u64; 4]>,
    reserve: u64,
    widest_free: &mut Option<(u64, Option<u64>)>,
) -> bool {
    let mb = first_upload_allowance_mb();
    let parked = crate::pool::park_on().then(|| crate::pool::parked_now()[1]);
    let filled = card_filled_bytes(
        KINDS[1].load(std::sync::atomic::Ordering::Relaxed) + crate::tiles::given_total(),
        parked,
    );
    // `VICTORY_TEXTURE_BUDGET_MB` was checked only once the normal room line
    // had refused, so a card with room took textures past it. An explicit
    // budget is a hard limit: no first upload may take the host copies past
    // it, whatever the card still has free.
    if let Some(limit) = texture_budget_limit() {
        // Every host texture, not only the copies the title fills: the memory
        // line's `host textures` bytes are what the card and the PC pay for.
        let total = HOST_TEXTURES[1].load(std::sync::atomic::Ordering::Relaxed);
        if total.saturating_add(reserve) > limit {
            FIRST_UPLOAD_REASONS[FirstUpload::ExplicitBudget as usize]
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        }
    }
    // One look at the free part of the texture heaps: the same bytes are
    // subtracted from `used` below, and are what a placed texture takes before
    // a new block is asked for (pool.rs `texture_room`).
    let free_blocks = crate::pool::texture_room();
    // A card that runs out of its budget mid-frame has the driver refuse a
    // command list and the run ends there (2026-11-30: 8 GiB card, texture
    // copies 5.1 GiB of 7.4 GiB, "a host command list did not reset
    // (0x8007000E)"). Keep `VICTORY_TEXTURE_KEEP_FREE_MB` (512 MiB by
    // default, 0: off as before) of the card's budget free: the cap for the
    // host copies is what the budget leaves after the other card bytes
    // (render targets, buffers, scratch) and that reserve, so it moves with
    // the scene instead of a fixed byte count.
    let total = card_filled_bytes(HOST_TEXTURES[1].load(std::sync::atomic::Ordering::Relaxed), parked);
    if !dynamic_texture_cap_allows(
        memory,
        keep_free_bytes(),
        total,
        free_blocks,
        reserve,
        || {
            let (large, small) = *widest_free.get_or_insert_with(crate::pool::texture_widest_pools);
            crate::pool::widest_for(reserve, large, small)
        },
    ) {
        FIRST_UPLOAD_REASONS[FirstUpload::ExplicitBudget as usize]
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return false;
    }
    let counted = memory.map_or(0, |[_, used, ..]| {
        used.saturating_sub(free_blocks) + crate::shadow::card_room_kept() + targets_room_kept(memory)
    });
    let fg_active = crate::streamline::framegen_live() && crate::streamline::framegen_wanted() > 0;
    let card_budget = memory.map_or(0, |[budget, ..]| whole_card_budget(budget, fg_active));
    let why = first_upload_decision_with_card_budget(
        memory,
        reserve,
        room(memory),
        texture_budget_limit().is_some(),
        mb,
        filled,
        counted,
        free_blocks,
        // The FG reserve can bind before the full DXGI budget does.
        if memory.is_some_and(|[_, used, ..]| used >= card_budget) {
            let (large, small) = *widest_free.get_or_insert_with(crate::pool::texture_widest_pools);
            crate::pool::widest_for(reserve, large, small)
        } else {
            0
        },
        card_budget,
        texture_cap(),
    );
    FIRST_UPLOAD_REASONS[why as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    why == FirstUpload::Allow
}

/// Why a slot that has never had a host texture was refused or admitted just
/// over the room line. The order is the order of the checks in
/// [`room_for_first_upload`], so a log can say which bound held it back.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum FirstUpload {
    Allow,
    ExplicitBudget,
    NoMemory,
    AllowanceOff,
    /// The bytes in host copies of title textures, plus this upload, reached
    /// the 72% line with the first-upload allowance (never past 80%).
    FilledCeiling,
    /// The title's whole card use, including render targets and buffer
    /// copies, plus this upload, reached the card's budget.
    WholeCard,
}

/// Counters for the first-upload decisions since the last frame-rate line.
#[cfg(windows)]
pub(crate) static FIRST_UPLOAD_REASONS: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The decision [`room_for_first_upload`] makes, with every input passed in
/// so it can be replayed against a log line in a test.
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments, reason = "pure decision helper mirroring log line inputs for test replay")]
#[cfg_attr(not(test), expect(dead_code, reason = "preserving existing test replay entrypoint"))]
fn first_upload_decision(
    memory: Option<[u64; 4]>,
    reserve: u64,
    room_ok: bool,
    explicit_limit: bool,
    allowance_mb: u64,
    filled: u64,
    counted: u64,
    free_blocks: u64,
    widest_free: u64,
    cap: Option<u64>,
) -> FirstUpload {
    let card_budget = memory.map_or(0, |[budget, ..]| budget);
    first_upload_decision_with_card_budget(
        memory,
        reserve,
        room_ok,
        explicit_limit,
        allowance_mb,
        filled,
        counted,
        free_blocks,
        widest_free,
        card_budget,
        cap,
    )
}

/// Core first-upload admission logic parameterized by the whole-card limit
/// (`whole_card_limit`), allowing active frame generation to reserve VRAM headroom.
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments, reason = "pure decision helper mirroring log line inputs for test replay")]
fn first_upload_decision_with_card_budget(
    memory: Option<[u64; 4]>,
    reserve: u64,
    room_ok: bool,
    explicit_limit: bool,
    allowance_mb: u64,
    filled: u64,
    _counted: u64,
    free_blocks: u64,
    widest_free: u64,
    whole_card_limit: u64,
    cap: Option<u64>,
) -> FirstUpload {
    if room_ok {
        return FirstUpload::Allow;
    }
    // An explicit byte limit on texture copies stays absolute.
    if explicit_limit {
        return FirstUpload::ExplicitBudget;
    }
    let Some([budget, used, ..]) = memory else { return FirstUpload::NoMemory; };
    if allowance_mb == 0 {
        return FirstUpload::AllowanceOff;
    }
    let ceiling = room_line(budget).saturating_add(allowance_mb << 20).min(budget / 100 * 80);
    // A small host's cap ([`texture_cap`]) is a line of its own: a face may pass it
    // by the same allowance it passes the card's line by, no more.
    let ceiling = cap.map_or(ceiling, |cap| ceiling.min(cap.saturating_add(allowance_mb << 20)));
    // The 80% ceiling is on bytes held by host copies of textures, not on
    // every byte the title has on the card. Using `used - free texture
    // blocks` here counted the title's render targets twice: at 22:41:23
    // they held 2,663 MB of the 6,016 MB weighed, and at 22:44:24 the target
    // reserve was gone but 6,156 MB was still weighed against a 5,204 MB
    // face ceiling. In both cases only 5,023 MB was in texture copies, so
    // no black slot could ever be admitted. Count the texture copies; keep
    // the whole-card guard below so a burst that would exhaust the budget
    // still shuts off.
    if filled.saturating_add(reserve) >= ceiling {
        return FirstUpload::FilledCeiling;
    }
    // A placed texture takes the free part of the texture heaps first (pool.rs
    // `texture`), so an upload that fits there commits no more card memory at
    // all. The fresh 2026-11-28 00:47:46 line had 893 MB free in those blocks
    // while `used - free + reserves` was 7,316 MB against a 7,070 MB budget:
    // charging the upload to that sum refused 60,000 faces in five seconds,
    // though nothing they needed would have grown the card's use. Only bytes
    // past the free blocks can ask for a new heap; those still have to fit
    // under the whole-card limit. `counted` is kept for diagnostics and the line, not
    // charged twice.
    //
    // `free_blocks` overstates that room, though: it counts pieces given back
    // that rest for 2.5 s (pool.rs `REST`) and free space split into ranges
    // too small for the texture. Issue #1496 had 17,043 MiB in use against a
    // 14,767 MiB budget with 16 MiB "free": each small first upload fit that
    // sum and was allowed (71,820, none refused at the whole card), though
    // one that finds no usable range makes the pool ask for a new block. So
    // over budget an upload must fit in a free range that exists now
    // (`widest_free`).
    // If even returning every free range would leave the card at its budget,
    // let eviction recover those ranges instead of filling them again. A
    // one-byte charge is the unknown-size sentinel, so it cannot prove the
    // upload fits a pool range. (From KyleS98/VIctory-Neo d9e5d96c.)
    if used >= budget && (reserve <= 1 || texture_pool_over_budget(budget, used, free_blocks)) {
        return FirstUpload::WholeCard;
    }
    let new_card_bytes = reserve.saturating_sub(free_blocks);
    let needs_new_block = new_card_bytes > 0 || reserve > widest_free;
    if needs_new_block && used.saturating_add(new_card_bytes) >= whole_card_limit {
        return FirstUpload::WholeCard;
    }
    FirstUpload::Allow
}

/// How many more bytes of first uploads the hard guards can take now: the
/// smaller of the room under the 80% texture-copy ceiling and the room under
/// the whole-card budget, before charging the current upload. `draw.rs` uses
/// this in place of a flat rate cap for its per-window admission, so a slot
/// that [`room_for_first_upload`] allows is not held back by an arbitrary
/// number. The guards themselves, the 72% line, and the explicit
/// `VICTORY_TEXTURE_FIRST_UPLOAD_WINDOW_MB` override are unchanged.
#[cfg(windows)]
pub(crate) fn first_upload_headroom(memory: Option<[u64; 4]>) -> u64 {
    let filled = KINDS[1].load(std::sync::atomic::Ordering::Relaxed) + crate::tiles::given_total();
    let free_blocks = crate::pool::texture_room();
    let counted = memory.map_or(0, |[_, used, ..]| {
        used.saturating_sub(free_blocks) + crate::shadow::card_room_kept() + targets_room_kept(memory)
    });
    let fg_active = crate::streamline::framegen_live() && crate::streamline::framegen_wanted() > 0;
    let card_budget = memory.map_or(0, |[budget, ..]| whole_card_budget(budget, fg_active));
    first_upload_headroom_with_card_budget(memory, 0, first_upload_allowance_mb(), filled, counted, free_blocks, card_budget)
}

/// The headroom calculation with every input passed in, so a test can replay
/// a room line from a log.
#[cfg(any(windows, test))]
#[cfg_attr(not(test), expect(dead_code, reason = "preserving existing test replay entrypoint"))]
fn first_upload_headroom_from(
    memory: Option<[u64; 4]>,
    allowance_mb: u64,
    filled: u64,
    counted: u64,
    free_blocks: u64,
) -> u64 {
    let card_budget = memory.map_or(0, |[budget, ..]| budget);
    first_upload_headroom_with_card_budget(memory, 0, allowance_mb, filled, counted, free_blocks, card_budget)
}

/// Core headroom calculation parameterized by `whole_card_limit` so active
/// frame generation reserves VRAM headroom below DXGI's budget.
#[cfg(any(windows, test))]
fn first_upload_headroom_with_card_budget(
    memory: Option<[u64; 4]>,
    _reserve: u64,
    allowance_mb: u64,
    filled: u64,
    _counted: u64,
    free_blocks: u64,
    whole_card_limit: u64,
) -> u64 {
    let Some([budget, used, ..]) = memory else { return 0 };
    if texture_pool_over_budget(budget, used, free_blocks) {
        return 0;
    }
    let ceiling = room_line(budget)
        .saturating_add(allowance_mb << 20)
        .min(budget / 100 * 80);
    // first_upload_decision uses strict limits for texture bytes and any
    // growth in card use while respecting `whole_card_limit` (which reserves FG headroom).
    let texture_room = ceiling.saturating_sub(filled).saturating_sub(1);
    let new_card_room = whole_card_limit.saturating_sub(used).saturating_sub(1);
    texture_room.min(free_blocks.saturating_add(new_card_room))
}

/// Takes the first-upload decision counters for the frame-rate line.
#[cfg(windows)]
pub(crate) fn first_upload_reasons() -> [u64; 6] {
    use std::sync::atomic::Ordering::Relaxed;
    std::array::from_fn(|i| FIRST_UPLOAD_REASONS[i].swap(0, Relaxed))
}

/// The bytes of the card's memory the texture queue leaves free for
/// render targets and other host copies the host itself writes that are
/// not made yet: `VICTORY_CARD_ROOM_FOR_TARGETS_MB` (3,072; 0: none, as
/// before) less what such copies hold now.
///
/// Measured (runs 193, 197, 198): 652 MB of them before the world, 2,255
/// to 2,352 MB right after its first frame, 2,800 to 3,100 MB two minutes
/// on, none of them idle (run 198's census). They are made with no room
/// test, in the same frame as the card copies of title buffers (762 MB),
/// after the texture queue has filled the card to its line with textures
/// written while the world loaded (7.3 GB of them at the first world frame
/// of run 193, of which 2.3 GB were let go again within 13 seconds). The
/// card then stood at 99 to 100.5 % of its budget, buffer copies were
/// turned down for good (31 of 95 made: the frame 355 ms where 95 give
/// 238), and the queue was refused from the first world frame on. With
/// their room kept, the queue stops that much earlier while the world
/// loads and gets it back as the targets are made.
///
/// Once the world has made a real set of targets (a quarter of the reserve
/// or more) and they have not grown by 64 MiB for
/// `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS` (20,000; 0: kept for the run,
/// as before), nothing is kept: at 1440p the targets level off at 2.1-2.9
/// GB, and at the 1706x960 Quality render scale they level off at about
/// 1,402 MB. The rest of the 3,072 MB stayed reserved for targets that
/// never came while thousands of textures waited for room (fresh retest
/// 2026-11-28 00:06:25: 1,532 MB kept, 53,235 first uploads refused at
/// the whole-card budget in five seconds). The reserve comes back when
/// the targets grow by 64 MiB again (a new scene's), for as long again.
#[cfg(windows)]
pub(crate) fn targets_room_kept(memory: Option<[u64; 4]>) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    // Eight-GiB cards commonly expose a DXGI budget near 7 GiB. Keeping the
    // larger-card 3-GiB render-target reserve on them can starve texture
    // uploads while targets are still growing. Keep 2.5 GiB by default on
    // those cards; actual target allocations still count against the budget.
    static REQUESTED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let requested = *REQUESTED.get_or_init(|| {
        std::env::var("VICTORY_CARD_ROOM_FOR_TARGETS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|mb| mb.min(8192) << 20)
    });
    let default_most = match memory {
        Some([budget, ..]) if budget <= (8u64 << 30) => 2560 << 20,
        _ => 3072 << 20,
    };
    let most = requested.unwrap_or(default_most);
    static SETTLE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let settle = *SETTLE.get_or_init(|| {
        std::env::var("VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(20_000)
    });
    // Every host texture's bytes less those of the copies the title fills,
    // plus the physical heap bytes held by aliased transient targets.
    let targets = HOST_TEXTURES[1]
        .load(Relaxed)
        .saturating_sub(KINDS[1].load(Relaxed))
        .saturating_add(crate::alias_rt::allocated_bytes());
    // The most the targets have held this run: what the room is sized by
    // (`targets_kept_from_peak`), unless the switch above set it flat.
    static PEAK: AtomicU64 = AtomicU64::new(0);
    let peak = PEAK.fetch_max(targets, Relaxed).max(targets);
    // The targets' bytes at their last change of 64 MiB or more, and when
    // they last grew by that much.
    static GREW: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let now = crate::host::now_ms();
    let (last, since) = (GREW[0].load(Relaxed), GREW[1].load(Relaxed));
    let (last, since) = targets_seen(last, since, targets, now);
    GREW[0].store(last, Relaxed);
    GREW[1].store(since, Relaxed);
    static FLAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FLAT.get_or_init(|| std::env::var_os("VICTORY_CARD_ROOM_FOR_TARGETS_MB").is_some()) {
        return targets_kept(most, targets, now.saturating_sub(since), settle);
    }
    targets_kept_from_peak(most, targets, peak, now.saturating_sub(since), settle)
}

/// [`targets_room_kept`]'s record of the targets' bytes (`last`) and of
/// when they last grew by 64 MiB (`since`, ms), with `targets` now: a fall
/// of 64 MiB lowers the record (so that growing back counts as growth), a
/// growth of 64 MiB raises it and restarts the clock.
#[cfg(any(windows, test))]
fn targets_seen(last: u64, since: u64, targets: u64, now: u64) -> (u64, u64) {
    const STEP: u64 = 64 << 20;
    if targets >= last.saturating_add(STEP) {
        (targets, now)
    } else if targets.saturating_add(STEP) <= last {
        (targets, since)
    } else {
        (last, since)
    }
}

/// What [`targets_room_kept`] keeps of `most`: what the targets do not
/// hold yet, or nothing once a real set of targets has stopped growing for
/// `settle` ms (`still_ms`; `settle` 0: always kept).
///
/// The earlier half-of-the-reserve floor was wrong at the 1706x960 render
/// scale of DLSS Quality. The world's targets levelled off at 1,402 MiB,
/// just under half of the 3,072 MiB reserve, so 1,670 MiB stayed kept for
/// targets that never came. `room_for_first_upload` then refused every
/// never-before-seen texture at the whole-card budget (53,235 in five
/// seconds at 00:06:25), leaving their slots black. A quarter of the
/// reserve still proves the world made its targets; once they have stopped
/// growing, the unused reserve is returned. If a new scene grows them by
/// 64 MiB, [`targets_seen`] starts the clock and the reserve comes back.
#[cfg(any(windows, test))]
fn targets_kept(most: u64, targets: u64, still_ms: u64, settle: u64) -> u64 {
    if settle > 0 && targets >= most / 4 && still_ms >= settle {
        0
    } else {
        most.saturating_sub(targets)
    }
}

/// What [`targets_room_kept`] keeps of `most` without the flat switch: half
/// as much again as the targets have held at their most (`peak`), and at
/// least 256 MiB, never more than `most`, until targets have stopped growing
/// for `settle` ms (`still_ms`; `settle` 0: always kept).
#[cfg(any(windows, test))]
fn targets_kept_from_peak(most: u64, targets: u64, peak: u64, still_ms: u64, settle: u64) -> u64 {
    /// Room for targets to grow into while they are still being made.
    const LEAST: u64 = 256 << 20;
    if settle > 0 && targets >= LEAST && still_ms >= settle {
        0
    } else {
        peak.saturating_add(peak / 2).max(LEAST).min(most).saturating_sub(targets)
    }
}

/// What [`room`] weighs now, in bytes, for the log: the card's budget, its
/// use, the free part of the texture blocks, what is kept for card copies
/// of title buffers and for render targets, and the line. `None` without
/// the system's numbers, or under `VICTORY_TEXTURE_BUDGET_MB` (which
/// weighs the textures' own bytes instead).
#[cfg(windows)]
pub(crate) fn room_terms(memory: Option<[u64; 4]>) -> Option<[u64; 8]> {
    if std::env::var_os("VICTORY_TEXTURE_BUDGET_MB").is_some() {
        return None;
    }
    let [budget, used, ..] = memory?;
    let line = room_line(budget);
    Some([
        budget,
        used,
        crate::pool::texture_room(),
        crate::shadow::card_room_kept(),
        targets_room_kept(memory),
        line,
        // What `room()` actually compares against, after the headroom
        // kept inside the 72% line, and the texture bytes that count
        // toward first uploads. Logging only the raw line made the
        // starvation look like it began 20 seconds later than it did.
        line.saturating_sub(face_headroom_bytes()),
        KINDS[1].load(std::sync::atomic::Ordering::Relaxed) + crate::tiles::given_total(),
    ])
}

/// [`room`] as it was at most a tenth of a second ago, for a question
/// asked of many textures a frame ([`room`] asks the system each time).
#[cfg(windows)]
pub(crate) fn room_lately() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    // The tenth of a second of the last asking, counted from 1, and its
    // answer in the lowest bit.
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tenth = crate::host::now_ms() / 100 + 1;
    let last = LAST.load(Relaxed);
    if last >> 1 == tenth {
        return last & 1 != 0;
    }
    let room = room(crate::host::host().and_then(|h| h.video_memory()));
    LAST.store((tenth << 1) | u64::from(room), Relaxed);
    room
}

/// The share of the card's budget, in percent, up to which host copies of
/// textures picked by index are made ([`room`]): 90 unless
/// `VICTORY_TEXTURE_ROOM_PERCENT` says another (50 to 97). At 90 about a
/// tenth of the budget, 1,020 MB of 10,200, stays unused while thousands of
/// textures wait (runs 170-174); the card copies of title buffers from
/// 1 MiB up take 449 MB more of the card than before (941 against 492),
/// and 94 gives the textures about that much back.
///
/// Unless that switch is set the line is [`line_for`] the budget instead.
#[cfg(windows)]
pub(crate) fn room_percent() -> u64 {
    static PERCENT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PERCENT.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_ROOM_PERCENT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(90, |percent| percent.clamp(50, 97))
    })
}

/// Headroom left inside the normal texture line for first uploads of slots
/// that draw black until they have a host texture (`VICTORY_FACE_HEADROOM_MB`,
/// default 256, 0..=512). This does not change
/// `VICTORY_TEXTURE_ROOM_PERCENT`; it stops the ordinary queue from spending
/// the whole allowance before a face gets one.
#[cfg(windows)]
fn face_headroom_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_FACE_HEADROOM_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
            .clamp(0, 512)
            << 20
    })
}

/// Budget-aware texture queue line when frame generation is live: reserve fixed
/// MiB headroom for FG buffers instead of pinning 8 GB and 16 GB cards to 74%.
#[cfg(any(windows, test))]
fn fg_line_for(budget: u64, active: bool) -> u64 {
    if active {
        let reserve = 1792u64 << 20;
        budget.saturating_sub(reserve).clamp(budget / 100 * 74, budget / 100 * 86)
    } else {
        let reserve = 1280u64 << 20;
        budget.saturating_sub(reserve).clamp(budget / 100 * 80, budget / 100 * 88)
    }
}

/// The line [`room`] weighs the card's use against, in bytes of a budget
/// of `budget`: `VICTORY_TEXTURE_ROOM_PERCENT`'s share of it if set,
/// [`fg_line_for`] when frame generation is live without an explicit reserve,
/// else [`line_for`] it. An automatic frame-generation setting without an
/// available backend caps this at 80 % to leave more room for other GPU work.
/// With `VICTORY_FRAMEGEN_ROOM_RESERVE`, the pre-present reserve holds
/// 1792 MiB until DLSS Frame Generation has presented; once it is live and
/// still wanted (`wanted == true`), active FG headroom stays bounded under 90 %
/// (reserving 1280 MiB; RTX 5070 Ti live 2026-12-01 run hit 14,808 MiB against
/// 14,288 MiB budget and paused FG when jumping back to `line_for`'s 94.7 %).
/// When frame generation is later switched off (`!wanted`), the line relaxes to
/// [`line_for`] the budget.
#[cfg(windows)]
pub(crate) fn room_line(budget: u64) -> u64 {
    static SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let percent = if *SET.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_ROOM_PERCENT").is_some()) {
        Some(room_percent())
    } else {
        None
    };
    static RESERVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let framegen_reserve = *RESERVE.get_or_init(|| std::env::var_os("VICTORY_FRAMEGEN_ROOM_RESERVE").is_some());
    if percent.is_none() && !framegen_reserve && crate::streamline::framegen_live() {
        return fg_line_for(budget, crate::streamline::framegen_wanted() > 0);
    }
    let framegen = (
        crate::streamline::framegen_available(),
        crate::streamline::framegen_made(),
        crate::streamline::framegen_wanted() > 0,
    );
    room_line_for(budget, percent, framegen_reserve, framegen)
}

/// [`room_line`]; `framegen`: whether a frame-generation backend is
/// available, whether DLSS Frame Generation has presented, and whether it is
/// currently wanted.
#[cfg(any(windows, test))]
fn room_line_for(budget: u64, percent: Option<u64>, framegen_reserve: bool, framegen: (bool, bool, bool)) -> u64 {
    let (available, made, wanted) = framegen;
    if framegen_reserve && !available {
        return budget / 100 * percent.unwrap_or(80).min(80);
    }
    if framegen_reserve && made {
        if wanted {
            let floor = budget / 100 * percent.unwrap_or(80).clamp(50, 97);
            let ceiling = line_for(budget).min(budget / 100 * 90).max(floor);
            return budget.saturating_sub(1280u64 << 20).clamp(floor, ceiling);
        }
        return line_for(budget);
    }
    if framegen_reserve
        && let Some(p) = percent
    {
        // Automatic frame-generation reserve (`VICTORY_FRAMEGEN_ROOM_RESERVE=1`): reserve fixed
        // MiB headroom instead of pinning 12-16 GB+ GPUs to flat 80% while FG's own swap-chain
        // buffers are already counted in `CurrentUsage`, keeping `p` as the small-card floor.
        let (reserve, cap_pct) = if wanted || p <= 80 { (1792u64 << 20, 88) } else { (1280u64 << 20, 90) };
        let floor = budget / 100 * p.clamp(50, 97);
        let ceiling = line_for(budget).min(budget / 100 * cap_pct).max(floor);
        return budget.saturating_sub(reserve).clamp(floor, ceiling);
    }
    percent.map_or_else(|| line_for(budget), |p| budget / 100 * p.clamp(50, 97))
}

/// The budget less what is left free for the host's own needs that are
/// made with no room test (render target bursts, buffer copies, upload
/// buffers): 768 MiB or a twentieth of the budget, whichever is more; never
/// under 90 % of it. A flat 90 % left 1,060 MB of a 10,600 MB budget unused
/// while new textures waited (2026-11-26 16:52 run: "no room" at 9,526 to
/// 9,881 MB weighed against 9,519 to 9,583); this gives about 290 MB of it
/// to textures there, and keeps 90 % on cards of 7.5 GB or less.
#[cfg(any(windows, test))]
fn line_for(budget: u64) -> u64 {
    budget.saturating_sub((768u64 << 20).max(budget / 20)).max(budget / 100 * 90)
}

/// Whether the card can give `len` more bytes to a copy of title memory (a ray-tracing arena or a
/// window's card side) now, with `used` of the budget in use: the use with it must stay at or
/// under the line the texture queue keeps ([`room_line`]). That leaves the room the queue, the
/// render targets and DLSS's scratch need: a flat 97 % left 3 % (about 200 MB of an 8 GB card's
/// budget) and the card went over its budget after two minutes with ray tracing, DLSS recording
/// no upscale for want of VRAM (RTX 3070, `VICTORY_MEMORY_CARD_MB=768`, #971).
#[cfg(windows)]
pub(crate) fn card_copy_fits(budget: u64, used: u64, len: u64) -> bool {
    under_line(room_line(budget), used, len)
}

#[cfg(any(windows, test))]
fn under_line(line: u64, used: u64, len: u64) -> bool {
    used.saturating_add(len) <= line
}

/// For the card accounting line ([`card_accounting`]): the title texture
/// made for a view of memory at `address` with the resource description
/// `desc`, if there is one ([`texture_at`] makes it; this does not).
#[cfg(windows)]
pub(crate) fn placed_known(address: u64, desc: &[u32; 14]) -> Option<This> {
    // Without the filler words and with them: whichever `texture_at` keeps.
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    let map = PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&(address, key)).or_else(|| map.get(&(address, *desc))).map(|&r| r as This)
}

/// For the card accounting line: whether title texture `this` has a host
/// copy now (2), had one that was let go and not made again (1), or never
/// had one (0); the bytes (its host copy's on the card, or without one
/// what its console layout takes in title memory); and where its title
/// memory is. `None` for buffers. Not a use of the texture.
#[cfg(windows)]
pub(crate) fn copy_state(this: This) -> Option<(u8, u64, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let memory = r.data() as u64;
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    Some(match made.as_ref() {
        Some((host, _)) => (2, host.bytes, memory),
        None => (u8::from(r.host.gone.load(Relaxed)), footprint(&r.desc).map_or(0, |f| f.size), memory),
    })
}

/// One line of where the card's memory is and what the queue of textures
/// picked by index would need (`VICTORY_CARD_ACCOUNTING=1`; `draw.rs`
/// `card_accounting` says when, and hands over the queue's side: `room`
/// as the pass found it, `due` its counts, `never` and `gone` the memory
/// of the due textures without a host copy). The line holds
/// - the host copies of textures the title fills that are alive: how
///   many, their bytes, and the bytes of the levels whose title memory is
///   not mapped (a host copy is made with every level of the description;
///   a texture streaming in has its small levels only). A copy's bytes
///   are shared out to its levels by their texels, so that part is an
///   estimate;
/// - the due slots: how many, and their textures by what they have on
///   the card (a host copy alive: no card memory needed; never one; one
///   that was let go), with the bytes the last two would need and how
///   much of their memory is mapped now;
/// - the host copies let go, made again and made since the line before.
///
/// The textures are noted under the table's lock (their memory, their
/// description, their copy's bytes: about a millisecond for 18,000) and
/// the kernel is asked about their memory on a thread of its own, after
/// the lock is given back: one question for a texture that is all there
/// (up to 256 pages each; 18,000 textures of 5.5 GB are 1.4 million
/// pages, some 20,000 questions), one per level and array slice more for
/// one that is not. Not measured: a tenth to half a second is expected,
/// and the line says what it took. No line is begun while one is walking.
#[cfg(windows)]
pub(crate) fn card_accounting(room: bool, due: [u64; 5], never: Vec<(u64, u64)>, gone: Vec<(u64, u64)>) {
    use std::sync::atomic::Ordering::Relaxed;
    static WALKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // Host copies let go and their bytes, made again and their bytes, and
    // made in all, at the line before.
    static BEFORE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
    if WALKING.swap(true, Relaxed) {
        return;
    }
    let began = std::time::Instant::now();
    // (The last: made level by level, its bytes are those of its tiles.)
    let mut copies: Vec<(usize, ResourceDesc, u64, bool)> = Vec::new();
    // Textures the title fills without a host copy: never one, one let go.
    let mut without = [0u64; 2];
    {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: as in `let_go_idle`.
            let r = unsafe { &*(at as *const Resource) };
            if !fills(&r.desc) {
                continue;
            }
            let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
            match made.as_ref() {
                Some((host, _)) => copies.push(match &host.tiled {
                    Some(tiled) => (r.data() as usize, r.desc, tiled.given_bytes(), true),
                    None => (r.data() as usize, r.desc, host.bytes, false),
                }),
                None => without[usize::from(r.host.gone.load(Relaxed))] += 1,
            }
        }
    }
    let kinds = KINDS.each_ref().map(|k| k.load(Relaxed));
    let mut since = [0u64; 5];
    for ((slot, now), before) in since.iter_mut().zip([kinds[2], kinds[3], kinds[4], kinds[5], kinds[6]]).zip(&BEFORE) {
        *slot = now.saturating_sub(before.swap(now, Relaxed));
    }
    let video = crate::host::host().and_then(|h| h.video_memory());
    let noted_us = began.elapsed().as_micros() as u64;
    let walk = move || {
        fn texels(m: &texture::Mip) -> u64 {
            u64::from(m.width) * u64::from(m.height) * u64::from(m.depth)
        }
        let began = std::time::Instant::now();
        // Copies; their bytes; the bytes of levels not mapped; copies with
        // a level not mapped; with the largest level not mapped; with no
        // level mapped; copies without a console layout (not asked).
        let mut c = [0u64; 7];
        // Of the copies: made level by level, and the bytes of their tiles.
        let mut on_demand = [0u64; 2];
        for &(memory, desc, bytes, by_level) in &copies {
            c[0] += 1;
            c[1] += bytes;
            if by_level {
                on_demand[0] += 1;
                on_demand[1] += bytes;
                continue;
            }
            let Some(layout) = first_texture_plane_layout(&desc) else {
                c[6] += 1;
                continue;
            };
            if layout.size == 0 || crate::texture::committed(memory as *const u8, layout.size as usize) {
                continue;
            }
            c[3] += 1;
            // Every slice holds the whole chain: the levels of the tail in
            // its first block, the others after it from the smallest up
            // (`victory_formats::texture::Layout`).
            let mips = &layout.mips;
            let tail = (layout.first_tail_mip as usize).min(mips.len());
            let there = |from: u64, to: u64| {
                (0..u64::from(layout.slices)).all(|slice| {
                    let at = memory as u64 + slice * layout.slice_size + from;
                    crate::texture::committed(at as *const u8, (to - from) as usize)
                })
            };
            let all: u64 = mips.iter().map(texels).sum::<u64>().max(1);
            let (mut missing, mut any) = (0u64, false);
            for (level, m) in mips.iter().enumerate().take(tail) {
                let end = if level == 0 { layout.slice_size } else { mips[level - 1].offset };
                if end <= m.offset {
                    continue;
                }
                if there(m.offset, end) {
                    any = true;
                } else {
                    missing += texels(m);
                    c[4] += u64::from(level == 0);
                }
            }
            if tail < mips.len() {
                if there(0, layout.alignment.min(layout.slice_size).max(1)) {
                    any = true;
                } else {
                    missing += mips[tail..].iter().map(texels).sum::<u64>();
                }
            }
            c[2] += (u128::from(bytes) * u128::from(missing) / u128::from(all)) as u64;
            c[5] += u64::from(!any);
        }
        // Of the due textures without a host copy: how many; the bytes of
        // their memory; with all of it mapped, and those bytes; with part
        // of it mapped, and the bytes that are; with none of it mapped.
        let mapped = |list: &[(u64, u64)]| {
            let mut n = [0u64; 7];
            for &(at, len) in list {
                n[0] += 1;
                n[1] += len;
                let there = crate::texture::mapped_bytes(at as *const u8, len as usize);
                if len > 0 && there >= len {
                    n[2] += 1;
                    n[3] += len;
                } else if there > 0 {
                    n[4] += 1;
                    n[5] += there;
                } else {
                    n[6] += 1;
                }
            }
            n
        };
        let (never, gone) = (mapped(&never), mapped(&gone));
        let [budget_mb, used_mb] = video.map_or([0, 0], |v| [v[0] >> 20, v[1] >> 20]);
        let [copies_n, copies_mb, unmapped_mb, partly, largest, nothing, unknown] =
            [c[0], c[1] >> 20, c[2] >> 20, c[3], c[4], c[5], c[6]];
        let [without_never, without_gone] = without;
        let [due_slots, due_uploaded, due_other, alive_n, alive_mb] = [due[0], due[1], due[2], due[3], due[4] >> 20];
        let [never_n, never_mb, never_whole, never_whole_mb, never_part, never_part_mb, never_none] =
            [never[0], never[1] >> 20, never[2], never[3] >> 20, never[4], never[5] >> 20, never[6]];
        let [gone_n, gone_mb, gone_whole, gone_whole_mb, gone_part, gone_part_mb, gone_none] =
            [gone[0], gone[1] >> 20, gone[2], gone[3] >> 20, gone[4], gone[5] >> 20, gone[6]];
        let [let_go, let_go_mb, again, again_mb, made] = [since[0], since[1] >> 20, since[2], since[3] >> 20, since[4]];
        let walk_ms = began.elapsed().as_millis() as u64;
        let [by_level_n, by_level_mb] = [on_demand[0], on_demand[1] >> 20];
        tracing::info!(
            "card accounting: room {room}, the card {used_mb} MB in use of a budget of {budget_mb} MB; host copies of textures the title \
             fills: {copies_n} alive {copies_mb} MB, of which {unmapped_mb} MB are levels whose title memory is not mapped ({partly} copies \
             with such a level, {largest} of them the largest level, {nothing} with no level mapped; {unknown} without a console layout, not \
             asked); title textures without a host copy: {without_never} never had one, {without_gone} had one let go; due slots: \
             {due_slots} ({due_uploaded} uploaded before, {due_other} of nothing the title fills), their textures: {alive_n} with a host \
             copy alive ({alive_mb} MB, no card memory needed); {never_n} that never had one ({never_mb} MB of title memory: {never_whole} \
             all mapped {never_whole_mb} MB, {never_part} in part {never_part_mb} MB mapped, {never_none} not mapped); {gone_n} whose host \
             copy was let go ({gone_mb} MB: {gone_whole} all mapped {gone_whole_mb} MB, {gone_part} in part {gone_part_mb} MB mapped, \
             {gone_none} not mapped); since the line before: {let_go} host copies let go {let_go_mb} MB, {again} made again {again_mb} MB, \
             {made} made in all; noting took {noted_us} us on the frame's thread, the walk {walk_ms} ms on its own; of the host \
             copies {by_level_n} are made level by level and hold {by_level_mb} MB of tiles (in the MB alive, not in the levels not mapped)"
        );
        WALKING.store(false, Relaxed);
    };
    if std::thread::Builder::new().name("card accounting".into()).spawn(walk).is_err() {
        WALKING.store(false, Relaxed);
    }
}

/// What the player asked for with a key, done by the next look of
/// [`let_go_idle`]: [`FLUSH_SOFT`] (F8) lets idle texture copies go now, to
/// make room; [`FLUSH_HARD`] (F7) takes those idle for less too, also ones
/// that just came back, and gives back what else the host only keeps:
/// texture staging buffers, spare scratch chunks, and the process's working
/// set (its pages come back as they are touched). A long hitch.
#[cfg(windows)]
static FLUSH_ASKED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
#[cfg(windows)]
pub(crate) const FLUSH_SOFT: u8 = 1;
#[cfg(windows)]
pub(crate) const FLUSH_HARD: u8 = 2;

#[cfg(windows)]
pub(crate) fn ask_flush(kind: u8) {
    FLUSH_ASKED.fetch_max(kind, std::sync::atomic::Ordering::Relaxed);
}

/// What a copy must have been idle for to go at a flush of `kind`: one only
/// its texture holds, and one that slots show (by their tables' stamps;
/// longer, as for those a copy in use does not say so itself). Never nothing:
/// a slot the card is reading at this moment must not be written.
#[cfg(windows)]
fn flush_idle_ms(kind: u8) -> (u64, u64) {
    if kind == FLUSH_HARD {
        (1_000, 3_000)
    } else {
        (3_000, 10_000)
    }
}

/// Schedules a full working-set trim on the background `victory-ws-trim`
/// worker so F7 never stalls the submitting thread in kernel page-table walks.
#[cfg(windows)]
fn empty_working_set() -> bool {
    crate::memory::request_ws_trim(crate::memory::WsTrimKind::EmergencyFull, true)
}

/// `VICTORY_TEXTURE_SOFT_MB`: past this many bytes of host copies of
/// textures the title fills, the sweep lets go of those idle
/// [`SOFT_IDLE_MS`] and more down to it ([`soft_keep`]). Unset: none.
/// Unlike `VICTORY_TEXTURE_BUDGET_MB` it never refuses a new copy: at 5,000
/// that limit turned the cafe black (run f-l12: 4,731 passes made none for
/// lack of room) while copies idle for seconds stayed.
pub(crate) fn soft_budget() -> Option<u64> {
    static SOFT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *SOFT.get_or_init(|| {
        let mb = std::env::var("VICTORY_TEXTURE_SOFT_MB").ok()?.trim().parse::<u64>().ok()?;
        (mb > 0).then_some(mb << 20)
    })
}

/// Idle time of a copy that may go past the soft budget.
const SOFT_IDLE_MS: u64 = 5_000;

/// Sweeps that went past the soft budget ([`soft_budget`]), since the start.
pub(crate) static SOFT_SWEEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The sweep's idle time and bytes at most (`kept`) with `filled` bytes of
/// copies against a soft budget of `soft`: under it as they are; over it,
/// the copies idle [`SOFT_IDLE_MS`] go down to it at least, and what the
/// card's own rule lets go as well.
fn soft_keep(filled: u64, soft: u64, kept: (u64, u64)) -> (u64, u64) {
    let (idle_ms, most) = kept;
    if filled <= soft {
        return kept;
    }
    let over = filled - soft;
    if idle_ms > SOFT_IDLE_MS { (SOFT_IDLE_MS, over) } else { (idle_ms, most.max(over)) }
}

/// Lets go of the host copies of textures the title fills that nothing
/// names any more: placed textures were never released (one host texture
/// per address and description ever viewed: 18,639 of them, 2.5 GB, after
/// nine minutes of run 24), nor those of texture objects before the title
/// released them. A host copy goes when
/// - the title fills the texture ([`fills`]) and the host never copied
///   into it: its contents are in title memory;
/// - only the resource holds it: no list not yet reset names it (a list
///   holds the copies of the textures it uses, `HostList::transition`);
/// - only the host copy holds the host texture: no descriptor slot views
///   it (a slot keeps what it views, `HostHeap::kept`), so no shader can
///   read it through a slot made earlier, by a table or by an index;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// The next use makes the host copy anew and uploads the title's memory
/// again (its staging state goes with it). The title resource stays: its
/// address is what views and lists name.
/// shortcut: [`host_resource`] hands out the host texture without holding
/// it; a thread that asked for it and has not yet recorded its use (which
/// makes the list or the slot hold it) is protected by that idle time alone.
/// Every caller uses it at once, within the title's call.
/// Called before a submission starts, by the thread that submits.
/// `VICTORY_TEXTURE_SWEEP=0` lets nothing go.
/// Bounded (`crate::sweeping::bounded`, on unless `VICTORY_SWEEP_BOUNDED=0`):
/// over the card's line it no longer walks and sorts every texture at each
/// sweep (55-81 ms a sweep while the card was at its line: the frames over
/// 200 ms of a walk). A window of at most `crate::sweeping::PART` textures
/// from where the last sweep stopped is looked at, within half the time
/// budget (`VICTORY_SWEEP_BUDGET_MS`), its copies idle long enough sorted,
/// the longest idle first, and let go until the limit or the whole budget is
/// reached; those not reached are looked at again by the next sweep, which
/// begins at the first of them. A copy found held (a slot, a list) is passed
/// by for `crate::sweeping::HELD_MS`. The limit is the card's rule's anew at
/// each sweep, from the card's use then: what one sweep could not let go the
/// next is asked for. So "longest idle first" holds within a window, not
/// across the table: a copy idle a minute in the next window waits for it
/// (a whole turn of the table is about nine sweeps at 70,000 textures).
///
/// With `whole_sweep` the placed render targets whose memory went and the slot
/// eviction run here too, as before; without it (`crate::sweeping::spread`)
/// they are the caller's to run in turn ([`let_go_dead_targets_part`],
/// [`slot_evict_part`]) with what is returned. `None`: nothing more to run
/// (the sweep is off, or a flush ran it all here).
#[cfg(windows)]
pub(crate) fn let_go_idle(whole_sweep: bool) -> Option<SweepRest> {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let called = std::time::Instant::now();
    let flush = FLUSH_ASKED.swap(0, Relaxed);
    // (Its own threads, started once; nothing when off.)
    demote::start();
    park::start();
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SWEEP").is_none_or(|v| v != "0")) {
        return None;
    }
    // (A flush walks all, as before: the player asked for that hitch.)
    let bounded_walks = flush == 0 && crate::sweeping::bounded();
    let time_budget = crate::sweeping::budget();
    let deadline = if bounded_walks {
        crate::sweeping::Deadline::bounded(called)
    } else {
        crate::sweeping::Deadline::unbounded()
    };
    // Copies replaced by ones with more levels, as any let go.
    {
        const REPLACED_BATCH: usize = 256;
        static REPLACED_FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let mut gone = Vec::new();
        {
            let mut replaced = REPLACED.lock().unwrap_or_else(|e| e.into_inner());
            // Also held only here: a slot that still shows the copy keeps it (`HostHeap::kept`),
            // and a copy with tiles of ours gives them back when dropped, not at last release.
            // Once only `REPLACED` holds `Arc<HostTexture>` (+ any `Twin`) and a descriptor slot
            // holds its own COM ref past 30 s (e.g., an unflipped slot), retire `REPLACED`'s Arc.
            if !replaced.is_empty() {
                let replaced_deadline = deadline.sub_budget(called, time_budget, 1, 4);
                let limit = if bounded_walks { REPLACED_BATCH.min(replaced.len()) } else { replaced.len() };
                let mut cursor = if bounded_walks { REPLACED_FROM.load(Relaxed) % replaced.len() } else { 0 };
                let mut checked = 0usize;
                while checked < limit && !replaced.is_empty() {
                    if bounded_walks
                        && checked > 0
                        && checked.is_multiple_of(crate::sweeping::CLOCK_EVERY)
                        && replaced_deadline.expired()
                    {
                        crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
                        break;
                    }
                    checked += 1;
                    if cursor >= replaced.len() {
                        cursor = 0;
                    }
                    let retire_it = {
                        let (at, (host, twin)) = &replaced[cursor];
                        let unique_arcs = std::sync::Arc::strong_count(host) == 1
                            && twin.as_ref().is_none_or(|t| std::sync::Arc::strong_count(&t.colour) == 1);
                        unique_arcs && {
                            let com_free = crate::host::references(&host.texture) == 1
                                && twin.as_ref().is_none_or(|t| crate::host::references(&t.colour.texture) == 1);
                            (crate::host::long_ago(*at, 1000, IDLE_FRAMES) && com_free)
                                || crate::host::long_ago(*at, 30_000, IDLE_FRAMES)
                        }
                    };
                    if retire_it {
                        let (_, made) = replaced.swap_remove(cursor);
                        gone.push(made);
                    } else {
                        cursor += 1;
                    }
                }
                if bounded_walks {
                    REPLACED_FROM.store(if replaced.is_empty() { 0 } else { cursor % replaced.len() }, Relaxed);
                }
            }
        }
        for made in gone {
            crate::host::retire(made);
        }
    }
    let memory = crate::host::host().and_then(|h| h.video_memory());
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let keep = *KEEP
        .get_or_init(|| !matches!(std::env::var("VICTORY_TEXTURE_KEEP").as_deref(), Ok("0") | Ok("1")));
    // The card's rule keeps idle copies for ten minutes while the card has
    // room. When the PC's own commit is the limit, only copies for title
    // memory that is no longer mapped are taken, after 5 s (1 s under
    // 8 GiB): a mapped, hot texture keeps the full cache. If the card itself
    // is already pressured, keep VRAM eviction active instead of letting host
    // pressure short-circuit it.
    // (A flush also takes copies whose title memory is still mapped.)
    let host_idle = if flush != 0 { None } else { crate::residency::host_texture_idle_ms() };
    let card_rule = match memory {
        // A flush takes every copy idle that long, whatever the line says.
        _ if flush != 0 => (flush_idle_ms(flush).0, u64::MAX),
        Some([budget, used, ..]) if keep => {
            let used = used.saturating_sub(crate::pool::texture_room())
                + crate::shadow::card_room_kept()
                + targets_room_kept(memory);
            let line = room_line(budget).saturating_sub(face_headroom_bytes());
            crate::host::vram_keep_below(budget, used, line)
        }
        _ => (crate::host::vram_idle_ms(memory), u64::MAX),
    };
    let (idle_ms, most, unmapped_only) = idle_sweep_policy(host_idle, card_rule);
    let parked_bytes = crate::pool::park_on().then(|| crate::pool::parked_now()[1]);
    let park_evict_on = flush == 0 && crate::toggled!("VICTORY_PARK_EVICT") && parked_bytes.is_some();
    let park_blocked = park_evict_on && !crate::pool::park_shared_room();
    let park_over_soft = park_evict_on
        && parked_bytes.is_some_and(|bytes| bytes >= park_soft_cap(host_idle.is_some()));
    let park_idle = park_evict_idle_ms(park_blocked || park_over_soft, host_idle);
    // Past the soft budget the copies idle for a while go down to it, as on
    // a full card; nothing is refused for it ([`room`] stands).
    // `soft_budget()` (`VICTORY_TEXTURE_SOFT_MB`) covers all host copies (including
    // parked PC-RAM copies); the fallback `dynamic_texture_cap` is local-VRAM only.
    let (idle_ms, most) = match soft_budget()
        .map(|soft| (soft, HOST_TEXTURES[1].load(Relaxed)))
        .or_else(|| {
            dynamic_texture_cap(memory)
                .map(|soft| (soft, card_filled_bytes(HOST_TEXTURES[1].load(Relaxed), parked_bytes)))
        }) {
        Some((soft, filled)) => {
            let kept = soft_keep(filled, soft, (idle_ms, most));
            if kept != (idle_ms, most) {
                SOFT_SWEEPS.fetch_add(1, Relaxed);
            }
            kept
        }
        None => (idle_ms, most),
    };
    let free_blocks = crate::pool::texture_room();
    let over_card_budget = memory.is_some_and(|[budget, used, ..]| {
        texture_pool_over_budget(budget, used, free_blocks)
    });
    let critical_commit = crate::residency::critical_commit();
    let emergency_evict = flush != 0 || park_blocked || over_card_budget || critical_commit;
    let pooled = crate::pool::on();
    let card_mapped_ms = mapped_evict_idle_ms(idle_ms, false, emergency_evict, pooled, free_blocks, parked_bytes, host_idle.is_some());
    let park_mapped_ms = mapped_evict_idle_ms(idle_ms, true, emergency_evict, pooled, free_blocks, parked_bytes, host_idle.is_some());
    let main_check_ms = if unmapped_only { idle_ms } else { card_mapped_ms.min(park_mapped_ms) };
    let check_idle_ms = park_idle.map_or(main_check_ms, |p| main_check_ms.min(p));
    // For the trail (`crate::host::trail`): how many went, their bytes,
    // and the first one.
    let (mut went, mut bytes, mut first) = (0u64, 0u64, None);
    // Before the table's lock: prepare or retain active sparse compaction blocks.
    let sparse = if flush == 0 && !deadline.expired() {
        active_or_new_compact_plan(memory)
    } else {
        None
    };
    let all = textures();
    // First, whatever the card's use: copies of placed textures the title
    // streamed out (their first page unmapped) that nothing holds and nothing
    // asked for in `STREAMED_OUT_IDLE_MS`. The title cannot read them, and by
    // age alone they stayed (census run f-h1: 2.0 GB of them on average,
    // 4.4 GB at most, three quarters held by nothing and idle 30 s and more,
    // while the sweep let go older copies still mapped and 9,224 of those were
    // made and uploaded again). A part of the table at each look.
    if sweep_unmapped_on() && !deadline.expired() {
        const PART: usize = 1024;
        const UNMAPPED_CLOCK_EVERY: usize = 4;
        static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let unmapped_deadline = deadline.sub_budget(std::time::Instant::now(), time_budget, 1, 3);
        let mut unmapped_cut: Option<usize> = None;
        let walked = crate::sweeping::walk_every(
            all.range(FROM.load(Relaxed)..).copied(),
            PART,
            UNMAPPED_CLOCK_EVERY,
            || bounded_walks && unmapped_deadline.expired(),
            |at| {
                // SAFETY: `all` is held while the walk runs.
                let r = unsafe { &*(at as *const Resource) };
                let used = r.host.used.load(Relaxed);
                if !streamed_out_candidate(
                    r.host.placed.load(Relaxed),
                    fills(&r.desc),
                    used,
                    used != 0 && crate::host::long_ago(used, STREAMED_OUT_IDLE_MS, IDLE_FRAMES),
                    crate::texture::host_wrote(at),
                ) {
                    return false;
                }
                if bounded_walks && unmapped_deadline.expired() {
                    unmapped_cut = Some(at);
                    return true;
                }
                if crate::texture::committed(r.data().cast_const(), 1) {
                    return false;
                }
                let gone = {
                    let Ok(mut made) = r.host.made.try_lock() else { return false };
                    let free = made.as_ref().is_some_and(|(host, _)| {
                        crate::host::long_ago(r.host.used.load(Relaxed), STREAMED_OUT_IDLE_MS, IDLE_FRAMES)
                            && std::sync::Arc::strong_count(host) == 1
                            && crate::host::references(&host.texture) == 1
                    });
                    if free {
                        let Some(copy) = r.take_unmapped_host(&mut made) else { return false };
                        crate::texture::unstage(at as This);
                        r.host.wanted.store(u32::MAX, Relaxed);
                        r.host.used.store(0, Relaxed);
                        Some(copy)
                    } else {
                        None
                    }
                };
                if let Some((host, _)) = gone {
                    r.host.gone.store(true, Relaxed);
                    if host.filled {
                        KINDS[2].fetch_add(1, Relaxed);
                        KINDS[3].fetch_add(host.bytes, Relaxed);
                    }
                    STREAMED_OUT[0].fetch_add(1, Relaxed);
                    STREAMED_OUT[1].fetch_add(host.bytes, Relaxed);
                    went += 1;
                    bytes += host.bytes;
                    if first.is_none() {
                        first = Some(at);
                    }
                    crate::host::retire(host);
                }
                false
            },
        );
        if let Some(cut) = unmapped_cut {
            FROM.store(cut, Relaxed);
            crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
        } else {
            FROM.store(walked.resume, Relaxed);
            if walked.timed_out {
                crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
            }
        }
    }
    // Then, whatever the card's use and the PC's: host copies of placed
    // textures replaced at their address by a texture of another shape, once
    // idle and unheld (`VICTORY_TEXTURE_SUPERSEDED`, upstream 02e7d721).
    if superseded_on() && !deadline.expired() {
        let (gone, gone_bytes) = let_go_superseded(&all, bounded_walks, deadline);
        went += gone;
        bytes += gone_bytes;
    }
    let began = std::time::Instant::now();
    // Guarantee the main idle-texture walk a minimum time slice even when earlier
    // pre-steps (`REPLACED`, `textures()` lock wait, or `VirtualQuery` inside the
    // unmapped pass after a working-set trim) already consumed `called + time_budget`.
    // Without this floor, an RTX 5070 Ti (32 GB RAM, HW RT) run starved the main walk
    // to 0.017 ms/sweep across 118 consecutive sweeps (10 min), stranding ~205k
    // unreferenced textures in 9.3 GB of parked blocks and halting city streaming.
    let evict_pressured = park_blocked || park_over_soft || over_card_budget || critical_commit;
    let evict_deadline = deadline.at_least(
        began,
        if evict_pressured { time_budget } else { time_budget / 2 },
    );
    const PART: usize = 8192;
    const IDLE_CLOCK_EVERY: usize = 16;
    const MAX_SWEEP_US: u128 = 4_000;
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static WHOLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let whole = *WHOLE.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SWEEP").is_some_and(|v| v == "whole"));
    let full_scan = flush != 0 || whole;
    let from = if full_scan { 0 } else { FROM.load(Relaxed) };
    // With a limit, the longest idle first.
    let mut by_age: Vec<(u64, usize)> = Vec::new();
    let limited = bounded_walks && most != u64::MAX;
    let now_coarse = crate::host::coarse_ms();
    let held_until = now_coarse + crate::sweeping::HELD_MS;
    static WINDOW_FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static PENDING_IDLE: std::sync::Mutex<std::collections::VecDeque<usize>> =
        std::sync::Mutex::new(std::collections::VecDeque::new());

    let went_cell = std::cell::Cell::new(went);
    let bytes_cell = std::cell::Cell::new(bytes);
    let first_cell = std::cell::Cell::new(first);
    let try_evict_candidate = |at: usize| -> Option<u64> {
        // SAFETY: a texture leaves the table before it is freed, under the
        // lock held here (`Drop for Resource`).
        let r = unsafe { &*(at as *const Resource) };
        // (Without its lock first: most were used lately or have none.)
        let used = r.host.used.load(Relaxed);
        if used == 0 || !fills(&r.desc) || !crate::host::long_ago(used, check_idle_ms, IDLE_FRAMES) || crate::texture::host_wrote(at) {
            if limited && used != 0 {
                // (Written by the host, mostly: kept, so passed by a while.)
                r.host.held_until.store(held_until, Relaxed);
            }
            return None;
        }
        let matches_main_age = crate::host::long_ago(used, main_check_ms, IDLE_FRAMES);
        let matches_park_age = park_idle.is_some_and(|p| crate::host::long_ago(used, p, IDLE_FRAMES));
        let unmapped = if unmapped_only && matches_main_age {
            // All of the placed texture's range, not just its first page:
            // a smaller-but-mapped part would be lost with the copy. With
            // neither end committed this is two queries and no walk
            // (`texture::mapped_bytes`); a mapped first page answers at
            // once. Portions mapped between the ends make it skip.
            r.host.placed.load(Relaxed)
                && footprint(&r.desc).is_some_and(|f| {
                    f.size > 0 && crate::texture::mapped_bytes(r.data().cast_const(), f.size as usize) == 0
                })
        } else {
            false
        };
        let mode = evict_mode(unmapped_only, unmapped, matches_main_age, matches_park_age);
        if mode == EvictMode::Skip {
            // Mapped, hot: the card's rule still decides when it may go.
            return None;
        }
        let required_ms = if mode == EvictMode::ParkedOnly { park_idle.unwrap_or(idle_ms) } else { idle_ms };
        let gone = {
            let mut made = if flush == 0 || unmapped_only {
                let Ok(made) = r.host.made.try_lock() else { return None };
                made
            } else {
                r.host.made.lock().unwrap_or_else(|e| e.into_inner())
            };
            let mut warm_unheld = false;
            let idle = made.as_ref().is_some_and(|(host, twin)| {
                let twin_free = twin.as_ref().is_none_or(|t| {
                    std::sync::Arc::strong_count(&t.colour) == 1
                        && crate::host::references(&t.colour.texture) == 1
                });
                let is_parked = crate::pool::is_parked(&host.texture) == Some(true);
                let location_ok = mode != EvictMode::ParkedOnly || is_parked;
                let eff_ms = if mode == EvictMode::Any {
                    if is_parked { park_mapped_ms } else { card_mapped_ms }
                } else {
                    required_ms
                };
                let age_ok = crate::host::long_ago(r.host.used.load(Relaxed), eff_ms, IDLE_FRAMES);
                let refs_free = twin_free
                    && std::sync::Arc::strong_count(host) == 1
                    && crate::host::references(&host.texture) == 1;
                if location_ok && !age_ok && refs_free {
                    warm_unheld = true;
                }
                location_ok && age_ok && refs_free
            });
            if idle {
                let pressure_gone = if mode == EvictMode::UnmappedOnly {
                    let Backing::Address(address) = r.backing else { return None };
                    if !r.host.placed.load(Relaxed) || crate::texture::host_wrote(at) {
                        return None;
                    }
                    let size = texture_layout(&r.desc)
                        .and_then(|layout| layout_footprint(&r.desc, &layout))
                        .and_then(|footprint| usize::try_from(footprint.size).ok())?;
                    let reading = crate::watch::title_memory_reading_now()?;
                    if !crate::texture::wholly_unmapped(address as usize, size, &reading) {
                        return None;
                    }
                    // Detach before the remap guard goes away. The guard is
                    // released before taking the staging lock.
                    made.take()
                } else {
                    None
                };
                // Under the lock: the next use must not find the staging
                // state of the texture let go (it says "uploaded").
                crate::texture::unstage(at as This);
                r.host.wanted.store(u32::MAX, Relaxed);
                // Not used since: the looks pass it by (`used == 0`) until
                // a use makes its copy again. Kept, it stayed idle and every
                // look over the line sorted and locked it, finding nothing
                // to let go: a look cost 3 ms after a minute and 14 ms after
                // 30 (issue #12). The next use stamps it under this lock.
                r.host.used.store(0, Relaxed);
                pressure_gone.or_else(|| made.take())
            } else {
                if limited && !warm_unheld {
                    // Held (a slot, a list) or without a copy: most of
                    // those looked at over the line were, at every sweep
                    // again. Passed by a while; only the look is put off.
                    r.host.held_until.store(held_until, Relaxed);
                }
                None
            }
        };
        let (host, twin) = gone?;
        r.host.gone.store(true, Relaxed);
        let freed_bytes = host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
        if host.filled {
            KINDS[2].fetch_add(1, Relaxed);
            KINDS[3].fetch_add(freed_bytes, Relaxed);
        }
        went_cell.set(went_cell.get() + 1);
        bytes_cell.set(bytes_cell.get() + freed_bytes);
        if let Some(twin) = twin {
            crate::host::retire(twin);
        }
        if first_cell.get().is_none() {
            first_cell.set(Some(at));
        }
        if mode == EvictMode::UnmappedOnly {
            HOST_PRESSURE[0].fetch_add(1, Relaxed);
            HOST_PRESSURE[1].fetch_add(host.bytes, Relaxed);
        }
        crate::host::retire(host);
        Some(freed_bytes)
    };

    if limited {
        if !evict_deadline.expired() {
            let mut pending = PENDING_IDLE.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.is_empty() && bytes_cell.get() < most {
                let drained = crate::sweeping::evict_window_drain(
                    &mut pending,
                    most.saturating_sub(bytes_cell.get()),
                    || evict_deadline.expired(),
                    |at| all.contains(&at).then(|| try_evict_candidate(at)).flatten(),
                );
                if drained.timed_out {
                    crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
                }
            }
            if pending.is_empty() && bytes_cell.get() < most && !evict_deadline.expired() {
                let half_deadline = evict_deadline.sub_budget(std::time::Instant::now(), time_budget, 1, 2);
                let walked = crate::sweeping::walk(
                    all.range(WINDOW_FROM.load(Relaxed)..).copied(),
                    crate::sweeping::PART,
                    || half_deadline.expired(),
                    |at| {
                        // SAFETY: `all` is held while the walk runs.
                        let r = unsafe { &*(at as *const Resource) };
                        let used = r.host.used.load(Relaxed);
                        if used != 0
                            && fills(&r.desc)
                            && r.host.held_until.load(Relaxed) <= now_coarse
                            && crate::host::long_ago(used, check_idle_ms, IDLE_FRAMES)
                        {
                            by_age.push((used & 0xffff_ffff, at));
                        }
                        false
                    },
                );
                if walked.timed_out {
                    crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
                }
                WINDOW_FROM.store(walked.resume, Relaxed);
                by_age.sort_unstable();
                pending.extend(by_age.iter().map(|&(_, at)| at));
                if !pending.is_empty() && !evict_deadline.expired() {
                    let drained = crate::sweeping::evict_window_drain(
                        &mut pending,
                        most.saturating_sub(bytes_cell.get()),
                        || evict_deadline.expired(),
                        try_evict_candidate,
                    );
                    if drained.timed_out {
                        crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
                    }
                }
            }
        }
    } else if most != u64::MAX {
        for &at in all.iter() {
            // SAFETY: `all` is held.
            let r = unsafe { &*(at as *const Resource) };
            let used = r.host.used.load(Relaxed);
            if used != 0 && fills(&r.desc) && crate::host::long_ago(used, check_idle_ms, IDLE_FRAMES) {
                by_age.push((used & 0xffff_ffff, at));
            }
        }
        by_age.sort_unstable();
        for &(_, at) in &by_age {
            if bytes_cell.get() >= most {
                break;
            }
            let _ = try_evict_candidate(at);
        }
    } else if full_scan {
        for &at in all.iter() {
            let _ = try_evict_candidate(at);
        }
    } else if !evict_deadline.expired() {
        let mut budget_expired = false;
        let walked = crate::sweeping::walk_every(
            all.range(from..).copied(),
            PART,
            IDLE_CLOCK_EVERY,
            || {
                if bounded_walks && evict_deadline.expired() {
                    budget_expired = true;
                    return true;
                }
                began.elapsed().as_micros() >= MAX_SWEEP_US
            },
            |at| {
                let _ = try_evict_candidate(at);
                false
            },
        );
        FROM.store(walked.resume, Relaxed);
        if budget_expired {
            crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
        }
    }
    went = went_cell.get();
    bytes = bytes_cell.get();
    first = first_cell.get();
    if let Some(sparse) = sparse
        && !evict_deadline.expired()
        && compact_sparse(&all, &sparse, bounded_walks, evict_deadline)
    {
        clear_active_compact_plan();
    }
    // The table of textures is let go first: `reclaim_dead_render_targets`
    // takes `TARGETS_AT` before `textures()` and queries descriptor heaps
    // outside `textures()`, and `slot_evict` takes `textures()` itself (a lock
    // taken twice by one thread waits for ever).
    drop(all);
    if flush == 0 {
        reclaim_dead_render_targets(bounded_walks, deadline);
    } else {
        let _ = reclaim_dead_render_targets_with(
            crate::host::now_ms(),
            SUPERSEDED_IDLE_MS,
            UNMAPPED_IDLE_MS,
            RT_IDLE_FRAMES,
        );
    }
    crate::sweeping::took(crate::sweeping::Part::Resource, called);
    if whole_sweep {
        let at = std::time::Instant::now();
        let all = textures();
        let_go_dead_targets(&all, bounded_walks, deadline);
        drop(all);
        crate::sweeping::took(crate::sweeping::Part::DeadTargets, at);
    }
    if most != u64::MAX {
        SWEEP_LIMITED[0].fetch_add(1, Relaxed);
        SWEEP_LIMITED[1].fetch_add(most, Relaxed);
        SWEEP_LIMITED[2].fetch_add(bytes, Relaxed);
        SWEEP_LIMITED[3].fetch_add(by_age.len() as u64, Relaxed);
    }
    SWEPT_US[0].fetch_add(1, Relaxed);
    SWEPT_US[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    SWEPT_US[2].fetch_max(began.elapsed().as_micros() as u64, Relaxed);
    // Memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
    // GPL-3.0): `VICTORY_SLOT_EVICT=1`; without it, nothing.
    let slot_idle_ms = if flush != 0 {
        flush_idle_ms(flush).1
    } else if first_upload_reuse_only(memory) {
        // RAM pressure may lengthen the sweep's cutoff. Keep the card's tighter
        // cutoff for idle GPU copies while first uploads can only reuse blocks.
        card_rule.0.min(crate::host::vram_idle_ms(memory))
    } else {
        card_rule.0
    };
    if !whole_sweep && flush == 0 {
        if went > 0 {
            sweep_trail(went, bytes, first);
        }
        return Some(SweepRest { memory, slot_idle_ms });
    }
    let at = std::time::Instant::now();
    let (slot_went, slot_bytes, _) = slot_evict(memory, slot_idle_ms, IDLE_FRAMES, flush);
    crate::sweeping::took(crate::sweeping::Part::SlotEvict, at);
    if flush == FLUSH_HARD {
        let (staged, staged_bytes) = crate::texture::let_go_staging(flush_idle_ms(flush).0);
        crate::host::drop_spare_chunks();
        let emptied = empty_working_set();
        tracing::info!(
            "hard flush (F7): also {staged} texture staging buffers ({} MB) let go and spare scratch chunks trimmed; \
             working set given back: {emptied}",
            staged_bytes >> 20
        );
    }
    if flush != 0 {
        let [budget, used] = memory.map_or([0, 0], |[budget, used, ..]| [budget, used]);
        tracing::info!(
            "texture flush ({}): {} host copies let go, {} MB: {went} held by their texture alone ({} MB), {slot_went} shown by \
             slots ({} MB); the card used {} MB of a budget of {} MB before it",
            if flush == FLUSH_HARD { "F7" } else { "F8" },
            went + slot_went,
            (bytes + slot_bytes) >> 20,
            bytes >> 20,
            slot_bytes >> 20,
            used >> 20,
            budget >> 20
        );
    }
    if went > 0 {
        sweep_trail(went, bytes, first);
    }
    None
}

/// The trail's line (`crate::host::trail`) of a [`let_go_idle`] that let
/// `went` copies go, `bytes` of them, the first `first`.
#[cfg(windows)]
fn sweep_trail(went: u64, bytes: u64, first: Option<usize>) {
    crate::host::trail(|| {
        format!(
            "sweep: {went} host copies of textures the title fills let go ({} KiB), each held by its title texture alone (no list, no slot); the first: title texture {:#x}",
            bytes >> 10,
            first.unwrap_or(0)
        )
    });
}

/// What the parts of the sweep after [`let_go_idle`]'s own need of it, when
/// they run in turn (`crate::sweeping::spread`): the card's memory as it
/// read it, and the idle time of the slot eviction.
#[cfg(windows)]
pub(crate) struct SweepRest {
    memory: Option<[u64; 4]>,
    slot_idle_ms: u64,
}

/// The placed render targets whose memory went, as a part of the sweep in
/// turn: whether it looked at textures (a pass was due or under way).
#[cfg(windows)]
pub(crate) fn let_go_dead_targets_part() -> bool {
    let at = std::time::Instant::now();
    let bounded = crate::sweeping::bounded();
    let deadline = if bounded {
        crate::sweeping::Deadline::bounded(at)
    } else {
        crate::sweeping::Deadline::unbounded()
    };
    let all = textures();
    let worked = let_go_dead_targets(&all, bounded, deadline);
    drop(all);
    crate::sweeping::took(crate::sweeping::Part::DeadTargets, at);
    worked
}

/// The slot eviction as a part of the sweep in turn, with what
/// [`let_go_idle`] read: whether it looked at textures.
#[cfg(windows)]
pub(crate) fn slot_evict_part(rest: &SweepRest) -> bool {
    // As `let_go_idle`'s.
    const IDLE_FRAMES: u64 = 4;
    let at = std::time::Instant::now();
    let (_, _, worked) = slot_evict(rest.memory, rest.slot_idle_ms, IDLE_FRAMES, 0);
    crate::sweeping::took(crate::sweeping::Part::SlotEvict, at);
    worked
}

/// Lets go of placed render targets / UAVs whose title memory has been
/// unmapped and which have been idle and unreferenced for 30 s: a pass every
/// 5 s. With `all` the table of textures, held by the caller to the end (a
/// texture leaves it before it is freed, under its lock). Whether it looked
/// at textures.
///
/// `bounded` (`crate::sweeping::bounded`): a pass walks at most
/// `crate::sweeping::PART` textures in the time budget at each call and goes
/// on at the next, until it has been through the table; the next pass
/// begins 5 s after this one began, or as soon as it ends if it took longer.
/// Else all of the table at once, as before.
#[cfg(windows)]
fn let_go_dead_targets(
    all: &std::collections::BTreeSet<usize>,
    bounded: bool,
    deadline: crate::sweeping::Deadline,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    static NEXT_DEAD_RT_SWEEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // A bounded pass under way, and where it goes on.
    static GOING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if bounded && deadline.expired() {
        return false;
    }
    let now_ms = crate::host::now_ms();
    if !(bounded && GOING.load(Relaxed)) {
        let next_rt = NEXT_DEAD_RT_SWEEP.load(Relaxed);
        if now_ms < next_rt
            || NEXT_DEAD_RT_SWEEP.compare_exchange(next_rt, now_ms.saturating_add(5_000), Relaxed, Relaxed).is_err()
        {
            return false;
        }
        if bounded {
            GOING.store(true, Relaxed);
            FROM.store(0, Relaxed);
        }
    }
    let mut dead_rts = 0u64;
    let mut dead_bytes = 0u64;
    let mut look = |at: usize| {
        // SAFETY: a texture leaves the table before it is freed, under its
        // lock, which the caller holds (`all`) while this runs.
        let r = unsafe { &*(at as *const Resource) };
        let used = r.host.used.load(Relaxed);
        if used == 0
            || fills(&r.desc)
            || !r.host.placed.load(Relaxed)
            || !crate::host::long_ago(used, 30_000, 60)
            || crate::texture::committed(r.data().cast_const(), 1)
        {
            return;
        }
        let gone = {
            let Ok(mut made) = r.host.made.try_lock() else { return };
            let idle = made.as_ref().is_some_and(|(host, _)| {
                crate::host::long_ago(r.host.used.load(Relaxed), 30_000, 60)
                    && std::sync::Arc::strong_count(host) == 1
                    && crate::host::references(&host.texture) == 1
            });
            if idle {
                r.host.used.store(0, Relaxed);
                r.host.twin_tried.store(false, Relaxed);
                made.take()
            } else {
                None
            }
        };
        if let Some((host, twin)) = gone {
            dead_rts += 1;
            dead_bytes += host.bytes;
            crate::host::retire(host);
            if let Some(twin) = twin {
                crate::host::retire(twin);
            }
        }
    };
    if bounded {
        let walked = crate::sweeping::walk_every(
            all.range(FROM.load(Relaxed)..).copied(),
            crate::sweeping::PART,
            16,
            || deadline.expired(),
            |at| {
                look(at);
                false
            },
        );
        if walked.timed_out {
            crate::sweeping::hit_budget(crate::sweeping::Part::DeadTargets);
        }
        if walked.wrapped {
            GOING.store(false, Relaxed);
        }
        FROM.store(walked.resume, Relaxed);
    } else {
        for &at in all.iter() {
            look(at);
        }
    }
    if dead_rts > 0 {
        tracing::info!(dead_rts, freed_mb = dead_bytes >> 20, "reclaimed unmapped idle render targets");
    }
    true
}

/// Decides `(idle_ms, most, unmapped_only)` for [`let_go_idle`].
///
/// When the card itself is pressured (`card_most != u64::MAX` or `card_idle < 60_000`),
/// VRAM eviction stays active even if host memory pressure (`host_idle`) is also
/// present, so mapped idle textures are still reclaimed to keep the card under
/// budget. Otherwise, when only host memory is pressured, only unmapped placed
/// textures are reclaimed using `host_idle`.
fn idle_sweep_policy(host_idle: Option<u64>, card_rule: (u64, u64)) -> (u64, u64, bool) {
    let (card_idle, card_most) = card_rule;
    let card_pressured = card_most != u64::MAX || card_idle < 60_000;
    if card_pressured {
        (card_idle, card_most, false)
    } else if let Some(ms) = host_idle {
        (ms, u64::MAX, true)
    } else {
        (card_idle, card_most, false)
    }
}

/// Which host copy [`let_go_idle`] may release for a candidate texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvictMode {
    Skip,
    UnmappedOnly,
    ParkedOnly,
    Any,
}

/// Idle threshold for releasing unreferenced (`references == 1`) **parked**
/// texture copies once shared GPU memory / host RAM blocks new parked blocks
/// (`!pool::park_shared_room()`). Without this, a run whose local VRAM stays
/// below budget either traps mapped parked copies behind `unmapped_only = true`
/// under host commit pressure or waits the full 10-minute card idle rule while
/// parked blocks hit 99.7% full (`pRef = 26,461`, ~50 s texture pop-in).
fn park_evict_idle_ms(park_blocked: bool, host_idle: Option<u64>) -> Option<u64> {
    park_blocked.then_some(if host_idle.is_some() { 5_000 } else { 10_000 })
}

/// Soft byte target for parked PC-memory textures before the background sweep
/// accelerates to 1 s and lowers mapped parked idle age back to `base_ms`
/// (`2.0 GiB` when host RAM headroom is tight, `4.0 GiB` otherwise).
/// Measured across RTX 5070 Ti (32 GB) 22.5-min city runs: `2.5 GiB` held live
/// parked bytes steady with 0 `pRef`, and trimming to `2.0 GiB` on tight-RAM
/// hosts saves ~600 MB of physical working set to avoid 22-min OS trims.
#[cfg(any(windows, test))]
pub(crate) fn park_soft_cap(host_low: bool) -> u64 {
    if host_low { 2048 << 20 } else { 4096 << 20 }
}

/// Burst byte target (`soft_cap + 1 GiB`) where background `victory-sweep`
/// accelerates to 500 ms so fast city streaming (`~1,600 tex/s`) cannot outrun
/// idle drain and hit emergency full trims.
#[cfg(any(windows, test))]
pub(crate) fn park_fast_cap(host_low: bool) -> u64 {
    park_soft_cap(host_low) + (1024 << 20)
}

/// Current parked-pool pressure tiers `(over_soft, over_fast)` for `victory-sweep`.
#[cfg(windows)]
pub(crate) fn park_pressure() -> (bool, bool) {
    if !crate::pool::park_on() {
        return (false, false);
    }
    let bytes = crate::pool::parked_now()[1];
    let host_low = crate::residency::host_room_low();
    (bytes >= park_soft_cap(host_low), bytes >= park_fast_cap(host_low))
}

/// Minimum idle age before [`let_go_idle`] evicts a still-mapped, unreferenced
/// texture copy (`EvictMode::Any`). Under genuine pressure (`emergency`: flush,
/// local VRAM over budget, parked shared memory refused, or critical Windows
/// commit) returns `base_ms` unchanged. Otherwise avoids brief cache thrashing
/// while holding parked PC-memory inside [`park_soft_cap`]:
/// - Parked PC-memory copies stay warm for 30 s below [`park_soft_cap`]
///   (`2.5 GiB` tight host / `4.0 GiB` roomy host, avoiding 15–30 s camera-turn
///   re-uploads while parked blocks already hold free holes) and drop straight
///   to `base_ms` at or above it (unmapped streamed-out textures are still swept at 6 s).
/// - Pooled on-card copies cannot shrink DXGI `used` until a 64 MiB block
///   empties, so they stay warm for 30 s while `>= 192 MiB` of card-block holes
///   are already free, 20 s while `>= 64 MiB` are free, and 12 s while texture
///   parking (`parked_bytes.is_some()`) still has shared spillover room (stops
///   1.5 s `SHORT_MS` churn on active vehicle/street textures when card holes
///   hover near 0–49 MiB).
#[cfg(any(windows, test))]
fn mapped_evict_idle_ms(
    base_ms: u64,
    is_parked: bool,
    emergency: bool,
    pooled: bool,
    card_free: u64,
    parked_bytes: Option<u64>,
    host_low: bool,
) -> u64 {
    if emergency || !pooled {
        return base_ms;
    }
    if is_parked {
        if parked_bytes.unwrap_or(0) >= park_soft_cap(host_low) {
            base_ms
        } else if host_low {
            base_ms.max(20_000)
        } else {
            base_ms.max(30_000)
        }
    } else if card_free >= (192 << 20) {
        base_ms.max(30_000)
    } else if card_free >= (64 << 20) {
        base_ms.max(20_000)
    } else if parked_bytes.is_some() {
        base_ms.max(12_000)
    } else {
        base_ms
    }
}

/// Selects the eviction mode for one candidate in [`let_go_idle`].
fn evict_mode(unmapped_only: bool, unmapped: bool, matches_main_age: bool, matches_park_age: bool) -> EvictMode {
    if unmapped_only {
        if unmapped && matches_main_age {
            EvictMode::UnmappedOnly
        } else if matches_park_age {
            EvictMode::ParkedOnly
        } else {
            EvictMode::Skip
        }
    } else if matches_main_age {
        EvictMode::Any
    } else if matches_park_age {
        EvictMode::ParkedOnly
    } else {
        EvictMode::Skip
    }
}

/// Fallback byte target when local VRAM has no eviction need (`card_need == 0`)
/// yet shared GPU memory blocks new parked blocks: wakes [`slot_evict`] to
/// release only cold parked texture slots (`park_only = true`), never touching
/// live on-card textures.
fn slot_need_with_park(card_need: u64, park_blocked: bool, cap: u64) -> (u64, bool) {
    if card_need > 0 || !park_blocked {
        (card_need, false)
    } else {
        ((256 << 20).min(cap.max(64 << 20)), true)
    }
}

/// Fair round-robin start index into sorted `due` addresses for [`let_go_superseded`].
fn superseded_start_index(due: &[usize], cursor: usize) -> usize {
    let idx = due.partition_point(|&at| at < cursor);
    if idx < due.len() { idx } else { 0 }
}

// Slot eviction: memory stack by skornuta (skornuta/victory-memory-stack 57fb136, GPL-3.0),
// patches 06 and 07 and the slot eviction of their base.

/// Counts of [`slot_evict`]: textures let go though slots showed them,
/// their bytes, slots put back to waiting, textures made again since, of
/// them those back within [`FAST_BACK_MS`] (bad victims), the summed
/// tenths of a second they were away, and attempts given up because a draw
/// used the texture meanwhile.
#[cfg(windows)]
pub(crate) static SLOT_EVICT: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// [`slot_evict`] as of its last pass that looked at textures: whether it
/// is evicting (between its two lines, on the way down); of the
/// idle-looking textures (the last, their count), those it kept because a
/// draw's table showed one of their slots within the idle time, and those
/// it may not take because a slot shaders pick by index (or a dynamic one,
/// or one no table showed lately) shows them.
#[cfg(windows)]
pub(crate) static SLOT_STATE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A texture back within this time was a bad victim; one that came back
/// is not a victim again for [`PROTECT_MS`].
#[cfg(windows)]
const FAST_BACK_MS: u64 = 2_000;
#[cfg(windows)]
const PROTECT_MS: u64 = 60_000;

/// For the frame-rate line, with `VICTORY_SLOT_EVICT=1`: what [`slot_evict`]
/// did since the last line, when it did anything. Its counts were kept but
/// written nowhere, so a log could not tell whether eviction was at work
/// while textures came and went (#955).
#[cfg(windows)]
pub(crate) fn slot_evict_line() {
    use std::sync::atomic::Ordering::Relaxed;
    if slot_evict_settings().is_none() {
        return;
    }
    // The independent lifetime report also reads these counters.
    static LAST: std::sync::Mutex<[u64; 8]> = std::sync::Mutex::new([0; 8]);
    let counts = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        eviction_delta(&mut last, SLOT_EVICT.each_ref().map(|c| c.load(Relaxed)))
    };
    let state = SLOT_STATE.each_ref().map(|c| c.load(Relaxed));
    if let Some(text) = slot_evict_text(counts, state) {
        tracing::info!("{text}");
    }
}

#[cfg(windows)]
fn eviction_delta(last: &mut [u64; 8], totals: [u64; 8]) -> [u64; 8] {
    let before = std::mem::replace(last, totals);
    std::array::from_fn(|i| totals[i].wrapping_sub(before[i]))
}

/// [`slot_evict_line`]'s text from [`SLOT_EVICT`]'s counts since the last
/// line and [`SLOT_STATE`]; `None` when nothing was let go, put back to
/// waiting, made again or given up.
#[cfg(windows)]
fn slot_evict_text(counts: [u64; 8], state: [u64; 4]) -> Option<String> {
    let [gone, bytes, waiting, back, soon, away, given_up, _] = counts;
    if gone + waiting + back + given_up == 0 {
        return None;
    }
    let [on, kept, blocked, idle] = state;
    // Tenths of a second, summed over the textures made again.
    let away = if back == 0 { 0.0 } else { away as f64 / 10.0 / back as f64 };
    Some(format!(
        "slot eviction since the last line (VICTORY_SLOT_EVICT=1): {gone} host copies of textures let go though slots showed them ({:.1} MB), {waiting} slots put back to waiting; {back} let go before and made again, {soon} of them within {} s (let go too soon), away {away:.1} s on average; {given_up} given up as a slot was used or changed meanwhile. Evicting: {}; of the last {idle} idle-looking textures, {kept} kept as a draw or shader used them lately, {blocked} not to be taken (a slot shaders pick by index shows them)",
        bytes as f64 / 1e6,
        FAST_BACK_MS / 1000,
        if on != 0 { "yes" } else { "no" },
    ))
}

/// `VICTORY_SLOT_EVICT=1` (off by default): under pressure, idle host
/// copies of textures the title fills are let go although title slots a
/// draw reads through a table show them. Two lines: eviction starts above
/// `VICTORY_SLOT_EVICT_PERCENT` of the card's budget (50 to 97; unset, the
/// texture queue's line, [`room_line`]) and goes on, at most
/// `VICTORY_SLOT_EVICT_MB` (256, 16 to 2048) a sweep, until the card is
/// under `VICTORY_SLOT_EVICT_LOW_PERCENT` (40 to the high one less 1;
/// unset, the high one less 10 if that is set, else less 6). The high one
/// and the low one (`None`: unset), and the cap in bytes.
///
/// A fixed 85 % under a queue line of 94 % lets go of textures in use while
/// the queue still has room. RTX 5070 Ti, 1440p, frame generation, the
/// intro's dialogue: shaders read 7,800 to 9,300 slots again after eviction
/// put them to null with the frame-generation share (lines 78 and 72 %, 6
/// runs); 1,800 to 2,000 with the queue's line after the first present (92
/// and 86 %, 3 runs).
#[cfg(windows)]
fn slot_evict_settings() -> Option<(Option<u64>, Option<u64>, u64)> {
    static S: std::sync::OnceLock<Option<(Option<u64>, Option<u64>, u64)>> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok());
        (std::env::var("VICTORY_SLOT_EVICT").is_ok_and(|v| v == "1")).then(|| {
            let high = num("VICTORY_SLOT_EVICT_PERCENT").map(|p| p.clamp(50, 97));
            let low = num("VICTORY_SLOT_EVICT_LOW_PERCENT")
                .or(high.map(|h| h.saturating_sub(10)))
                .map(|p| p.clamp(40, high.unwrap_or(97) - 1));
            (high, low, num("VICTORY_SLOT_EVICT_MB").unwrap_or(256).clamp(16, 2048) << 20)
        })
    })
}

/// Whether [`slot_evict`] is on (`VICTORY_SLOT_EVICT=1`), for its log line.
#[cfg(windows)]
pub(crate) fn slot_evict_on() -> bool {
    slot_evict_settings().is_some()
}

/// What a [`slot_evict`] pass does, with the card's `used` bytes of
/// its budget: whether eviction is on from here (`evicting`: it was on after
/// the last pass) and how many bytes to let go now. It starts once the card
/// is over `high` bytes, then lets go of the excess over `low`,
/// at most `cap` a pass, until it reaches `low`, and stops: the card does
/// not sit on one line, freeing and making copies again every second.
#[cfg_attr(not(windows), allow(dead_code))]
fn slot_plan(evicting: bool, used: u64, high: u64, low: u64, cap: u64) -> (bool, u64) {
    if !evicting && used <= high {
        return (false, 0);
    }
    match used.saturating_sub(low) {
        0 => (false, 0),
        need => (true, need.min(cap)),
    }
}

#[cfg(any(windows, test))]
fn emergency_cold_enabled(over_budget: bool, warmed: bool, switch_on: bool) -> bool {
    over_budget && warmed && switch_on
}

/// In the automatic budget's counted path, the queue's byte line can be
/// lower than the rounded, clamped percentage. It refuses at equality.
/// Keep the six-point gap below that line even when it falls below the
/// usual range, so the pass does not evict and refill at the same line.
#[cfg(any(windows, test))]
fn slot_plan_for_queue(
    evicting: bool,
    budget: u64,
    counted: u64,
    (high, low, cap): (u64, u64, u64),
    line: u64,
    align: bool,
) -> (bool, u64) {
    let percent = budget / 100;
    let (high, low) = if align && line > 0 {
        let high = (percent * high).min(line - 1);
        let low = (percent * low).min(high.saturating_sub(percent * 6));
        (high, low)
    } else {
        let line_pct = (line * 100 / budget.max(1)).clamp(50, 97);
        let high = high.min(line_pct);
        let low = low.min(high.saturating_sub(6).max(40));
        (percent * high, percent * low)
    };
    slot_plan(evicting, counted, high, low, cap)
}

#[cfg(windows)]
const COMPACT_SPARSE_PER_MILLE: u64 = 350;
#[cfg(windows)]
const COMPACT_IDLE_MS: u64 = 3000;
#[cfg(windows)]
const COMPACT_MOST: u64 = 384 << 20;
#[cfg(windows)]
const COMPACT_MOST_US: u128 = 3000;
#[cfg(windows)]
const COMPACT_HOLES: u64 = 512 << 20;
#[cfg(windows)]
const COMPACT_SPARSE_PER_MILLE_CARD: u64 = 500;
#[cfg(windows)]
const COMPACT_EVERY_MS: u64 = 5000;

#[cfg(windows)]
fn compact_commit_floor() -> u64 {
    static FLOOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| {
        std::env::var("VICTORY_COMPACT_COMMIT_FLOOR_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(4096)
            << 20
    })
}

#[cfg(windows)]
static COMPACTED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

#[cfg(windows)]
fn compact_on() -> bool {
    crate::toggled!("VICTORY_COMPACT_SPARSE")
}

#[cfg(windows)]
fn compact_plan(memory: Option<[u64; 4]>) -> Option<std::collections::HashSet<(usize, usize)>> {
    use std::sync::atomic::Ordering::Relaxed;
    if !compact_on() || !crate::pool::on() {
        return None;
    }
    let card_holes = crate::pool::texture_room() >= COMPACT_HOLES;
    let park_holes = crate::pool::park_on() && crate::pool::parked_room() >= COMPACT_HOLES;
    if !card_holes && !park_holes {
        return None;
    }
    let floor = compact_commit_floor();
    let short_of_commit =
        floor != 0 && crate::residency::memory_status().is_some_and(|status| status.ullAvailPageFile < floor);
    let card_over = memory.is_some_and(|[budget, used, ..]| used > budget);
    let park_tight = crate::pool::park_on()
        && (!crate::pool::park_shared_room() || crate::residency::pressured() || crate::residency::host_room_low());
    let park_waste = park_holes && crate::switch::on("VICTORY_PARK_COMPACT_WASTE") && {
        let [blocks, free, ..] = crate::pool::park_blocks();
        park_wasteful(blocks * crate::pool::PARK_BLOCK, free)
    };
    let do_card = card_holes && (short_of_commit || card_over);
    let do_park = park_holes && (short_of_commit || park_tight || park_waste);
    if !do_card && !do_park {
        return None;
    }
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < LAST.load(Relaxed) + COMPACT_EVERY_MS {
        return None;
    }
    LAST.store(now, Relaxed);
    let mut sparse = std::collections::HashSet::new();
    if do_card {
        let per_mille = if card_over { COMPACT_SPARSE_PER_MILLE_CARD } else { COMPACT_SPARSE_PER_MILLE };
        sparse.extend(crate::pool::sparse_texture_blocks(per_mille));
    }
    if do_park {
        let per_mille = park_compact_per_mille(crate::pool::park_shared_room(), park_waste);
        sparse.extend(crate::pool::sparse_parked_blocks(per_mille));
    }
    (!sparse.is_empty()).then_some(sparse)
}

/// Free bytes in parked texture blocks above which sparse blocks are compacted
/// even when the PC still has room (`VICTORY_PARK_COMPACT_WASTE=1`; upstream
/// cf5f2ea5 + 8a7ff4c0, lowered from 1 GiB to 512 MiB after Series X 1440p runs
/// sat at 898 MiB free / 1,216 MiB held — 74% empty — without triggering).
#[cfg(windows)]
const PARK_WASTE: u64 = 512 << 20;

/// Parked blocks of `held` bytes with `free` of them free hold more holes than
/// is worth keeping: at least [`PARK_WASTE`] free and at least a third free.
#[cfg(windows)]
fn park_wasteful(held: u64, free: u64) -> bool {
    free >= PARK_WASTE && free.saturating_mul(3) >= held
}

/// Fill threshold (per mille) below which a parked texture block is selected
/// for compaction. Raised to 50% both when shared memory has no room left and
/// when [`park_wasteful`] fired (a 36-min RX 9070 XT run sat at 3,200 MB held /
/// 1,185–1,409 MB free with 16 blocks in the 25–50% bucket untouched at 35%).
#[cfg(windows)]
fn park_compact_per_mille(shared_room: bool, park_waste: bool) -> u64 {
    if !shared_room || park_waste {
        COMPACT_SPARSE_PER_MILLE_CARD
    } else {
        COMPACT_SPARSE_PER_MILLE
    }
}

#[cfg(all(test, windows))]
mod park_waste_tests {
    use super::{COMPACT_SPARSE_PER_MILLE, COMPACT_SPARSE_PER_MILLE_CARD, park_compact_per_mille, park_wasteful};
    const MB: u64 = 1 << 20;

    #[test]
    fn parked_blocks_mostly_holes_are_compacted() {
        assert!(park_wasteful(8768 * MB, 6672 * MB));
        assert!(park_wasteful(3776 * MB, 1327 * MB));
        assert!(park_wasteful(1216 * MB, 898 * MB));
        assert!(!park_wasteful(1216 * MB, 500 * MB));
        assert!(!park_wasteful(9000 * MB, 2900 * MB));
        assert_eq!(park_compact_per_mille(true, false), COMPACT_SPARSE_PER_MILLE);
        assert_eq!(park_compact_per_mille(false, false), COMPACT_SPARSE_PER_MILLE_CARD);
        assert_eq!(park_compact_per_mille(true, true), COMPACT_SPARSE_PER_MILLE_CARD);
    }
}

#[cfg(windows)]
static SPARSE_ACTIVE: std::sync::Mutex<Option<std::collections::HashSet<(usize, usize)>>> =
    std::sync::Mutex::new(None);

#[cfg(windows)]
fn active_or_new_compact_plan(
    memory: Option<[u64; 4]>,
) -> Option<std::collections::HashSet<(usize, usize)>> {
    let mut guard = SPARSE_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Some(existing.clone());
    }
    let fresh = compact_plan(memory)?;
    *guard = Some(fresh.clone());
    Some(fresh)
}

#[cfg(windows)]
fn clear_active_compact_plan() {
    *SPARSE_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Walks a bounded window of `all` from the saved cursor under `deadline`,
/// returning `true` once the compaction pass either met `COMPACT_MOST` or
/// wrapped the end of `all` (so `SPARSE_ACTIVE` can be cleared).
#[cfg(windows)]
fn compact_sparse(
    all: &std::collections::BTreeSet<usize>,
    sparse: &std::collections::HashSet<(usize, usize)>,
    bounded: bool,
    deadline: crate::sweeping::Deadline,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    const COMPACT_CLOCK_EVERY: usize = 16;
    let began = std::time::Instant::now();
    let (mut went, mut bytes) = (0u64, 0u64);
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let from = FROM.load(Relaxed);
    let most_entries = if bounded { crate::sweeping::PART } else { usize::MAX };
    let mut budget_expired = false;
    let walked = crate::sweeping::walk_every(
        all.range(from..).copied(),
        most_entries,
        COMPACT_CLOCK_EVERY,
        || {
            if bounded && deadline.expired() {
                budget_expired = true;
                return true;
            }
            began.elapsed().as_micros() >= COMPACT_MOST_US
        },
        |at| {
            // SAFETY: a texture leaves the table before it is freed, under the
            // table's lock, which the caller holds (`Drop for Resource`).
            let r = unsafe { &*(at as *const Resource) };
            let used = r.host.used.load(Relaxed);
            if used == 0
                || !fills(&r.desc)
                || !crate::host::long_ago(used, COMPACT_IDLE_MS, IDLE_FRAMES)
                || crate::texture::host_wrote(at)
            {
                return false;
            }
            let Ok(mut made) = r.host.made.try_lock() else { return false };
            let take = made.as_ref().is_some_and(|(host, _)| {
                crate::host::long_ago(r.host.used.load(Relaxed), COMPACT_IDLE_MS, IDLE_FRAMES)
                    && std::sync::Arc::strong_count(host) == 1
                    && crate::host::references(&host.texture) == 1
                    && crate::pool::block_of(&host.texture).is_some_and(|b| sparse.contains(&b))
            });
            if !take {
                return false;
            }
            crate::texture::unstage(at as This);
            r.host.wanted.store(u32::MAX, Relaxed);
            r.host.used.store(0, Relaxed);
            let gone = made.take();
            drop(made);
            if let Some((host, twin)) = gone {
                r.host.gone.store(true, Relaxed);
                let freed_bytes = host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                if host.filled {
                    KINDS[2].fetch_add(1, Relaxed);
                    KINDS[3].fetch_add(freed_bytes, Relaxed);
                }
                went += 1;
                bytes += freed_bytes;
                if let Some(twin) = twin {
                    crate::host::retire(twin);
                }
                crate::host::retire(host);
            }
            bytes >= COMPACT_MOST
        },
    );
    if budget_expired {
        crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
    }
    let finished = bytes >= COMPACT_MOST || walked.wrapped;
    FROM.store(if finished { 0 } else { walked.resume }, Relaxed);
    if went > 0 {
        let looks = COMPACTED[0].fetch_add(1, Relaxed) + 1;
        COMPACTED[1].fetch_add(went, Relaxed);
        COMPACTED[2].fetch_add(bytes, Relaxed);
        if looks.is_power_of_two() || looks.is_multiple_of(30) {
            tracing::info!(
                "texture compaction (VICTORY_COMPACT_SPARSE; the PC short of commit or the card over its budget): {went} idle \
                 textures ({} MB) let go from {} sparse blocks; since the start {} looks, {} textures, {} MB",
                bytes >> 20,
                sparse.len(),
                looks,
                COMPACTED[1].load(Relaxed),
                COMPACTED[2].load(Relaxed) >> 20,
            );
        }
    }
    finished
}

/// The latest frame of `ring` (frame, milliseconds, oldest first) at or
/// before `at_ms`; `None` if the ring does not reach back that far.
#[cfg_attr(not(windows), allow(dead_code))]
fn frame_at(ring: &std::collections::VecDeque<(u64, u64)>, at_ms: u64) -> Option<u64> {
    ring.iter().rev().find(|&&(_, ms)| ms <= at_ms).map(|&(frame, _)| frame)
}

/// The addresses of the oldest of `copies` (address, last use, bytes),
/// sorted, whose bytes first cover `need`.
#[cfg_attr(not(windows), allow(dead_code))]
fn oldest_covering(mut copies: Vec<(usize, u64, u64)>, need: u64) -> Vec<usize> {
    copies.sort_by_key(|&(_, used, _)| used);
    let mut sum = 0u64;
    let mut out: Vec<usize> = copies
        .into_iter()
        .take_while(|&(_, _, bytes)| {
            let more = sum < need;
            sum += bytes;
            more
        })
        .map(|(at, ..)| at)
        .collect();
    out.sort_unstable();
    out
}

/// With [`slot_evict_settings`], under pressure: lets go of idle host
/// copies of textures the title fills that only title slots hold, the ones
/// a draw reads through a table (`crate::descriptor::evictable_slots`).
/// The sweep ([`let_go_idle`]) takes only copies nothing but their title
/// texture holds, and a texture drawn through a table always has a slot
/// that shows it.
///
/// The slots go back to waiting first (null views: nothing reads the
/// resource through them any more; `crate::descriptor::evict_slots`), then
/// the copy is taken under its lock if still idle and held by no list,
/// and retired behind the running submissions; else the slots are made
/// again before the next submission. A list holds a copy by `Arc`
/// (`strong_count`): such a texture is never taken. A draw that reads the
/// texture through a table makes the copy again from title memory, and its
/// slot after the list ([`hosted`], `HostHeap::mirror_after`). A texture
/// any of whose slots a draw's table showed after "idle time ago" is kept:
/// a texture drawn through a table every frame never asks for its host
/// copy again, so its last use says nothing of that, and only its slots'
/// table stamps do. That frame is read from a ring of (frame, time) points
/// kept at most one a second, two minutes of them. A texture that came
/// back is not taken again for [`PROTECT_MS`].
///
/// shortcut: as the sweep's, a thread that took a view of the copy and has
/// not yet recorded its use is protected by the idle time alone.
/// Milliseconds to wait before running [`slot_evict`] again after a pass.
/// Empty passes (when bindless textures block eviction) back off for 15 s so
/// descriptor-heap scans do not stall every second for zero gain.
#[cfg_attr(not(test), allow(dead_code))]
fn slot_evict_backoff_ms(evicted: u64, over_budget: bool) -> u64 {
    if evicted == 0 {
        15_000
    } else if over_budget {
        2_000
    } else {
        5_000
    }
}

/// Whether a render-target / UAV host copy qualifies for dead-RT reclamation:
/// either its title memory is unmapped and idle (`UNMAPPED_IDLE_MS`), or a newer
/// target was created at the same title address ([`superseded`]) and this older
/// copy has been idle (`SUPERSEDED_IDLE_MS`).
#[cfg(windows)]
const SUPERSEDED_IDLE_MS: u64 = 10_000;
#[cfg(windows)]
const UNMAPPED_IDLE_MS: u64 = 30_000;
#[cfg(windows)]
const RT_IDLE_FRAMES: u64 = 60;

#[cfg(windows)]
fn dead_rt_reclaimable(
    is_unmapped: bool,
    is_superseded: bool,
    idle_unmapped: bool,
    idle_superseded: bool,
) -> bool {
    (is_superseded && idle_superseded) || (is_unmapped && idle_unmapped)
}

/// Records `(frame, now_ms)` at most once per second and returns the frame
/// number `idle_ms` ago from the 120-second ring, shared by [`slot_evict`] and
/// [`reclaim_dead_render_targets`].
#[cfg(windows)]
fn record_frame_ring(frame: u64, now_ms: u64, idle_ms: u64) -> Option<u64> {
    static RING: std::sync::Mutex<std::collections::VecDeque<(u64, u64)>> =
        std::sync::Mutex::new(std::collections::VecDeque::new());
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    // (At most a point a second: the sweep runs at every submission.)
    if ring.back().is_none_or(|&(_, ms)| now_ms >= ms + 1000) {
        ring.push_back((frame, now_ms));
    }
    while ring.len() > 120 {
        ring.pop_front();
    }
    frame_at(&ring, now_ms.saturating_sub(idle_ms))
}

#[cfg(windows)]
const DEAD_RT_SCAN_PART: usize = 2048;
#[cfg(windows)]
const DEAD_RT_SLOT_BATCH: usize = 32;

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadRtPhase {
    Idle { next_due_ms: u64 },
    Scan { from: usize },
    BreakAlias { from: usize },
    ReclaimFreedSources,
    PrepareSlots,
    EvictSlots,
}

#[cfg(windows)]
struct ReadySlotEvict {
    at: usize,
    raw: usize,
    min_idle_ms: u64,
    is_superseded: bool,
    evict: Vec<(usize, u32)>,
}

#[cfg(windows)]
struct DeadRtPass {
    phase: DeadRtPhase,
    newest: std::collections::BTreeMap<u64, usize>,
    unmapped_rts: u64,
    superseded_rts: u64,
    slot_rts: u64,
    dead_bytes: u64,
    slot_candidates: std::collections::VecDeque<(usize, usize, u64, bool)>,
    shared_blocked: std::collections::BTreeMap<usize, (usize, u64, bool)>,
    freed_sources: std::collections::VecDeque<(usize, u64, bool)>,
    ready_slot_evicts: std::collections::VecDeque<ReadySlotEvict>,
    last_result: (u64, u64, u64, u64),
}

#[cfg(windows)]
impl DeadRtPass {
    const fn new() -> Self {
        Self {
            phase: DeadRtPhase::Idle { next_due_ms: 0 },
            newest: std::collections::BTreeMap::new(),
            unmapped_rts: 0,
            superseded_rts: 0,
            slot_rts: 0,
            dead_bytes: 0,
            slot_candidates: std::collections::VecDeque::new(),
            shared_blocked: std::collections::BTreeMap::new(),
            freed_sources: std::collections::VecDeque::new(),
            ready_slot_evicts: std::collections::VecDeque::new(),
            last_result: (0, 0, 0, 0),
        }
    }

    fn finish(&mut self, now_ms: u64) {
        if self.unmapped_rts + self.superseded_rts > 0 {
            tracing::info!(
                unmapped_rts = self.unmapped_rts,
                superseded_rts = self.superseded_rts,
                slot_rts = self.slot_rts,
                freed_mb = self.dead_bytes >> 20,
                "reclaimed dead idle render targets"
            );
        }
        self.last_result = (self.unmapped_rts, self.superseded_rts, self.slot_rts, self.dead_bytes);
        self.newest.clear();
        self.slot_candidates.clear();
        self.shared_blocked.clear();
        self.freed_sources.clear();
        self.ready_slot_evicts.clear();
        self.unmapped_rts = 0;
        self.superseded_rts = 0;
        self.slot_rts = 0;
        self.dead_bytes = 0;
        self.phase = DeadRtPhase::Idle { next_due_ms: now_ms.saturating_add(5_000) };
    }
}

/// Every 5 s, reclaims idle render-target / UAV host copies whose title memory
/// has been unmapped (30 s / 60 frames idle) or superseded by a newer target at
/// the same title address (10 s / 60 frames idle), including copies pinned only
/// by stale title descriptor slots. Bounded across sweeps by `deadline` with
/// cursor continuation so `TARGETS_AT`, `TEXTURES`, and `SHADER_HEAPS` never
/// nest and no single sweep stalls past `VICTORY_SWEEP_BUDGET_MS`.
#[cfg(windows)]
fn reclaim_dead_render_targets(bounded: bool, deadline: crate::sweeping::Deadline) {
    use std::sync::atomic::{
        AtomicBool,
        Ordering::{AcqRel, Release},
    };
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static STATE: std::sync::Mutex<DeadRtPass> = std::sync::Mutex::new(DeadRtPass::new());

    if bounded && deadline.expired() {
        return;
    }
    if RUNNING.compare_exchange(false, true, AcqRel, std::sync::atomic::Ordering::Relaxed).is_err() {
        return;
    }
    struct ReleaseRunning;
    impl Drop for ReleaseRunning {
        fn drop(&mut self) {
            RUNNING.store(false, Release);
        }
    }
    let _guard = ReleaseRunning;

    let mut pass = {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *s, DeadRtPass::new())
    };
    let now_ms = crate::host::now_ms();
    while !step_dead_render_targets(
        &mut pass,
        now_ms,
        SUPERSEDED_IDLE_MS,
        UNMAPPED_IDLE_MS,
        RT_IDLE_FRAMES,
        bounded,
        deadline,
    ) {
        if bounded && deadline.expired() {
            break;
        }
    }
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = pass;
}

#[cfg(windows)]
fn reclaim_dead_render_targets_with(
    now_ms: u64,
    superseded_idle_ms: u64,
    unmapped_idle_ms: u64,
    idle_frames: u64,
) -> (u64, u64, u64, u64) {
    let mut pass = DeadRtPass::new();
    while !step_dead_render_targets(
        &mut pass,
        now_ms,
        superseded_idle_ms,
        unmapped_idle_ms,
        idle_frames,
        false,
        crate::sweeping::Deadline::unbounded(),
    ) {}
    pass.last_result
}

/// Runs one phase (or bounded window within a phase) of [`DeadRtPass`].
/// Returns `true` when the pass is idle / completed, or `false` when more work
/// remains in `pass.phase` for this or the next sweep.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn step_dead_render_targets(
    pass: &mut DeadRtPass,
    now_ms: u64,
    superseded_idle_ms: u64,
    unmapped_idle_ms: u64,
    idle_frames: u64,
    bounded: bool,
    deadline: crate::sweeping::Deadline,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    match pass.phase {
        DeadRtPhase::Idle { next_due_ms } => {
            if now_ms < next_due_ms {
                return true;
            }
            // Copy `TARGETS_AT` before taking `textures()` so the two locks are never
            // held together (matching `targets_census`).
            pass.newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
            pass.unmapped_rts = 0;
            pass.superseded_rts = 0;
            pass.slot_rts = 0;
            pass.dead_bytes = 0;
            pass.slot_candidates.clear();
            pass.shared_blocked.clear();
            pass.freed_sources.clear();
            pass.ready_slot_evicts.clear();
            pass.phase = DeadRtPhase::Scan { from: 0 };
            false
        }
        DeadRtPhase::Scan { from } => {
            let most = if bounded { DEAD_RT_SCAN_PART } else { usize::MAX };
            let walked = {
                let all = textures();
                crate::sweeping::walk_every(
                    all.range(from..).copied(),
                    most,
                    16,
                    || bounded && deadline.expired(),
                    |at| {
                        // SAFETY: table lock `all` is held.
                        let r = unsafe { &*(at as *const Resource) };
                        let used = r.host.used.load(Relaxed);
                        if used == 0 || fills(&r.desc) {
                            return false;
                        }
                        let data = r.data() as u64;
                        if data == 0 {
                            return false;
                        }
                        let idle_superseded = crate::host::long_ago(used, superseded_idle_ms, idle_frames);
                        if !idle_superseded {
                            return false;
                        }
                        let is_superseded = superseded(&pass.newest, at, data);
                        let idle_unmapped = crate::host::long_ago(used, unmapped_idle_ms, idle_frames);
                        let is_unmapped = idle_unmapped && !crate::texture::committed(r.data().cast_const(), 1);
                        if !dead_rt_reclaimable(is_unmapped, is_superseded, idle_unmapped, idle_superseded) {
                            return false;
                        }
                        let min_idle_ms = if is_superseded { superseded_idle_ms } else { unmapped_idle_ms };
                        let (gone, slot_raw, shared_key) = {
                            let mut made = if bounded {
                                let Ok(made) = r.host.made.try_lock() else { return false };
                                made
                            } else {
                                r.host.made.lock().unwrap_or_else(|e| e.into_inner())
                            };
                            let mut pinned_raw = None;
                            let mut blocked_ptr = None;
                            let idle = made.as_ref().is_some_and(|(host, twin)| {
                                let twin_free = twin.as_ref().is_none_or(|t| {
                                    std::sync::Arc::strong_count(&t.colour) == 1
                                        && crate::host::references(&t.colour.texture) == 1
                                });
                                if !crate::host::long_ago(r.host.used.load(Relaxed), min_idle_ms, idle_frames)
                                    || !twin_free
                                {
                                    return false;
                                }
                                if std::sync::Arc::strong_count(host) > 1 {
                                    blocked_ptr = Some(std::sync::Arc::as_ptr(host) as usize);
                                    return false;
                                }
                                if crate::host::references(&host.texture) == 1 {
                                    true
                                } else {
                                    pinned_raw = Some(windows::core::Interface::as_raw(&host.texture) as usize);
                                    false
                                }
                            });
                            if idle {
                                // Not superseded: only once the whole backing is unmapped,
                                // not its first page alone.
                                let copy = if is_superseded {
                                    made.take()
                                } else {
                                    r.take_unmapped_host(&mut made)
                                };
                                if copy.is_some() {
                                    r.host.used.store(0, Relaxed);
                                    r.host.twin_tried.store(false, Relaxed);
                                }
                                (copy, None, None)
                            } else {
                                (None, pinned_raw, blocked_ptr)
                            }
                        };
                        if let Some((host, twin)) = gone {
                            if is_superseded {
                                pass.superseded_rts += 1;
                            } else {
                                pass.unmapped_rts += 1;
                            }
                            pass.dead_bytes += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                            crate::host::retire(host);
                            if let Some(twin) = twin {
                                crate::host::retire(twin);
                            }
                        } else if let Some(raw) = slot_raw {
                            pass.slot_candidates.push_back((at, raw, min_idle_ms, is_superseded));
                        } else if let Some(ptr) = shared_key {
                            pass.shared_blocked.insert(ptr, (at, min_idle_ms, is_superseded));
                        }
                        false
                    },
                )
            };
            if walked.timed_out {
                crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
            }
            if !walked.wrapped {
                pass.phase = DeadRtPhase::Scan { from: walked.resume };
                return false;
            }
            if !pass.shared_blocked.is_empty() && alias_share() {
                pass.phase = DeadRtPhase::BreakAlias { from: 0 };
            } else {
                pass.phase = DeadRtPhase::PrepareSlots;
            }
            false
        }
        DeadRtPhase::BreakAlias { from } => {
            // Audit H4: break mutual `Arc<HostTexture>` cycle between superseded/unmapped RT/UAV
            // sources and placed SRV views that borrowed them under `VICTORY_ALIAS_SHARE`.
            let most = if bounded { DEAD_RT_SCAN_PART } else { usize::MAX };
            let walked = {
                let all = textures();
                crate::sweeping::walk_every(
                    all.range(from..).copied(),
                    most,
                    16,
                    || bounded && deadline.expired(),
                    |v_at| {
                        // SAFETY: table lock `all` is held.
                        let v = unsafe { &*(v_at as *const Resource) };
                        if !v.host.shared_alias.load(Relaxed) {
                            return false;
                        }
                        let detached = {
                            let mut v_made = if bounded {
                                let Ok(m) = v.host.made.try_lock() else { return false };
                                m
                            } else {
                                v.host.made.lock().unwrap_or_else(|e| e.into_inner())
                            };
                            if let Some((v_host, _)) = v_made.as_ref()
                                && let Some(&src) = pass.shared_blocked.get(&(std::sync::Arc::as_ptr(v_host) as usize))
                            {
                                pass.freed_sources.push_back(src);
                                v.host.shared_alias.store(false, Relaxed);
                                crate::texture::unstage(v_at as This);
                                v.host.wanted.store(u32::MAX, Relaxed);
                                v.host.used.store(0, Relaxed);
                                v_made.take().is_some()
                            } else {
                                false
                            }
                        };
                        if detached {
                            crate::descriptor::texture_made(v_at);
                        }
                        false
                    },
                )
            };
            if walked.timed_out {
                crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
            }
            if !walked.wrapped {
                pass.phase = DeadRtPhase::BreakAlias { from: walked.resume };
                return false;
            }
            let mut deduped: Vec<(usize, u64, bool)> = pass.freed_sources.drain(..).collect();
            deduped.sort_unstable();
            deduped.dedup();
            pass.freed_sources = deduped.into_iter().collect();
            pass.phase = DeadRtPhase::ReclaimFreedSources;
            false
        }
        DeadRtPhase::ReclaimFreedSources => {
            let most = if bounded { 128 } else { usize::MAX };
            let timed_out = {
                let all = textures();
                let (_, timed_out) = crate::sweeping::drain_bounded(
                    &mut pass.freed_sources,
                    most,
                    8,
                    || bounded && deadline.expired(),
                    |(s_at, min_idle_ms, is_superseded)| {
                        if !all.contains(&s_at) {
                            return;
                        }
                        // SAFETY: `all` is held and contains `s_at`.
                        let r = unsafe { &*(s_at as *const Resource) };
                        let (gone, slot_raw) = {
                            let mut made = if bounded {
                                let Ok(m) = r.host.made.try_lock() else { return };
                                m
                            } else {
                                r.host.made.lock().unwrap_or_else(|e| e.into_inner())
                            };
                            let mut pinned_raw = None;
                            let idle = made.as_ref().is_some_and(|(host, twin)| {
                                let basic = crate::host::long_ago(r.host.used.load(Relaxed), min_idle_ms, idle_frames)
                                    && std::sync::Arc::strong_count(host) == 1
                                    && twin.as_ref().is_none_or(|t| {
                                        std::sync::Arc::strong_count(&t.colour) == 1
                                            && crate::host::references(&t.colour.texture) == 1
                                    });
                                if !basic {
                                    return false;
                                }
                                if crate::host::references(&host.texture) == 1 {
                                    true
                                } else {
                                    pinned_raw = Some(windows::core::Interface::as_raw(&host.texture) as usize);
                                    false
                                }
                            });
                            if idle {
                                let copy = if is_superseded {
                                    made.take()
                                } else {
                                    r.take_unmapped_host(&mut made)
                                };
                                if copy.is_some() {
                                    r.host.used.store(0, Relaxed);
                                    r.host.twin_tried.store(false, Relaxed);
                                }
                                (copy, None)
                            } else {
                                (None, pinned_raw)
                            }
                        };
                        if let Some((host, twin)) = gone {
                            if is_superseded {
                                pass.superseded_rts += 1;
                            } else {
                                pass.unmapped_rts += 1;
                            }
                            pass.dead_bytes += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                            crate::host::retire(host);
                            if let Some(twin) = twin {
                                crate::host::retire(twin);
                            }
                        } else if let Some(raw) = slot_raw {
                            pass.slot_candidates.push_back((s_at, raw, min_idle_ms, is_superseded));
                        }
                    },
                );
                timed_out
            };
            if timed_out {
                crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
            }
            if pass.freed_sources.is_empty() {
                pass.phase = DeadRtPhase::PrepareSlots;
            }
            false
        }
        DeadRtPhase::PrepareSlots => {
            // `TEXTURES` is not held here: safe to query `SHADER_HEAPS`.
            if pass.slot_candidates.is_empty() {
                pass.finish(now_ms);
                return true;
            }
            let frame = crate::frame::current();
            let Some(cutoff) = record_frame_ring(frame, now_ms, superseded_idle_ms) else {
                pass.finish(now_ms);
                return true;
            };
            let take_n = if bounded {
                DEAD_RT_SLOT_BATCH.min(pass.slot_candidates.len())
            } else {
                pass.slot_candidates.len()
            };
            let mut batch = Vec::with_capacity(take_n);
            let mut raws = std::collections::HashMap::with_capacity(take_n);
            for _ in 0..take_n {
                let Some(c) = pass.slot_candidates.pop_front() else { break };
                raws.insert(c.1, c.0);
                batch.push(c);
            }
            let mut slots = crate::descriptor::evictable_dead_rt_slots(&raws, frame, cutoff);
            for (at, raw, min_idle_ms, is_superseded) in batch {
                if let Some(evict) = slots.remove(&at) {
                    pass.ready_slot_evicts.push_back(ReadySlotEvict {
                        at,
                        raw,
                        min_idle_ms,
                        is_superseded,
                        evict,
                    });
                }
            }
            pass.phase = DeadRtPhase::EvictSlots;
            false
        }
        DeadRtPhase::EvictSlots => {
            let most = if bounded { DEAD_RT_SLOT_BATCH } else { usize::MAX };
            let (_, timed_out) = crate::sweeping::drain_bounded(
                &mut pass.ready_slot_evicts,
                most,
                1,
                || bounded && deadline.expired(),
                |ReadySlotEvict { at, raw, min_idle_ms, is_superseded, evict }| {
                    let (reset, busy) = crate::descriptor::evict_dead_rt_slots(at, raw, &evict);
                    if busy {
                        if reset > 0 {
                            crate::descriptor::texture_made(at);
                        }
                        return;
                    }
                    let (gone, alive) = {
                        let all = textures();
                        if !all.contains(&at) {
                            (None, false)
                        } else {
                            // SAFETY: `all` is held and contains `at`.
                            let r = unsafe { &*(at as *const Resource) };
                            let mut made = if bounded {
                                let Ok(m) = r.host.made.try_lock() else {
                                    if reset > 0 {
                                        drop(all);
                                        crate::descriptor::texture_made(at);
                                    }
                                    return;
                                };
                                m
                            } else {
                                r.host.made.lock().unwrap_or_else(|e| e.into_inner())
                            };
                            let idle = made.as_ref().is_some_and(|(host, twin)| {
                                windows::core::Interface::as_raw(&host.texture) as usize == raw
                                    && crate::host::long_ago(r.host.used.load(Relaxed), min_idle_ms, idle_frames)
                                    && std::sync::Arc::strong_count(host) == 1
                                    && crate::host::references(&host.texture) == 1
                                    && twin.as_ref().is_none_or(|t| {
                                        std::sync::Arc::strong_count(&t.colour) == 1
                                            && crate::host::references(&t.colour.texture) == 1
                                    })
                            });
                            if idle {
                                r.host.used.store(0, Relaxed);
                                r.host.twin_tried.store(false, Relaxed);
                                (made.take(), true)
                            } else {
                                (None, true)
                            }
                        }
                    };
                    match gone {
                        Some((host, twin)) => {
                            if is_superseded {
                                pass.superseded_rts += 1;
                            } else {
                                pass.unmapped_rts += 1;
                            }
                            pass.slot_rts += 1;
                            pass.dead_bytes += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                            crate::host::retire(host);
                            if let Some(twin) = twin {
                                crate::host::retire(twin);
                            }
                        }
                        None if alive && reset > 0 => {
                            crate::descriptor::texture_made(at);
                        }
                        None => {}
                    }
                },
            );
            if timed_out {
                crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
            }
            if !pass.ready_slot_evicts.is_empty() {
                return false;
            }
            if !pass.slot_candidates.is_empty() {
                pass.phase = DeadRtPhase::PrepareSlots;
                return false;
            }
            pass.finish(now_ms);
            true
        }
    }
}

/// Called by the sweep with the table of textures let go; holds it itself.
/// How many went, their bytes, and whether it looked at textures.
///
/// Bounded (`crate::sweeping::slot_bounded`, on unless
/// `VICTORY_SLOT_EVICT_BOUNDED=0`; a flush is not): a sweep looks at most
/// `crate::sweeping::PART` textures from where the last stopped in half the
/// time budget and lets go of the oldest of them that cover what is needed
/// in the rest; a whole pass over the table takes several sweeps, and one
/// that let nothing go rests ([`crate::sweeping::BackOff`]). It let go of 0
/// textures in a whole run at 93 % of the budget while looking at all of
/// them at every sweep. As before, "oldest" is of those looked at.
#[cfg(windows)]
fn slot_evict(video: Option<[u64; 4]>, idle_ms: u64, frames: u64, flush: u8) -> (u64, u64, bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let forced = flush != 0;
    let now_ms = crate::host::now_ms();
    let frame = crate::frame::current();
    let free_blocks = crate::pool::texture_room();
    let over_budget = video.is_some_and(|[budget, used, ..]| texture_pool_over_budget(budget, used, free_blocks));
    let fg_active = crate::streamline::framegen_live() && crate::streamline::framegen_wanted() > 0;
    let cold_pressure = over_budget
        || (fg_active
            && video.is_some_and(|[budget, used, ..]| used.saturating_sub(free_blocks) >= whole_card_budget(budget, true)));
    let evict_idle_ms = if over_budget {
        3_000
    } else if cold_pressure {
        4_000
    } else {
        idle_ms.clamp(4_000, 15_000)
    };
    let park_blocked = !forced
        && crate::toggled!("VICTORY_PARK_EVICT")
        && crate::pool::park_on()
        && !crate::pool::park_shared_room();
    let emergency_cold = emergency_cold_enabled(
        cold_pressure || park_blocked,
        crate::sampled::warmed(),
        crate::toggled!("VICTORY_OVERBUDGET_SAMPLED_EVICT"),
    );
    let cutoff = record_frame_ring(frame, now_ms, evict_idle_ms);
    let cold_cutoff = emergency_cold
        .then(|| record_frame_ring(frame, now_ms, 30_000))
        .flatten();
    // (After the ring above, which a flush reads with the switch off too.)
    // A flush needs neither the switch nor the card's numbers.
    let settings = slot_evict_settings().zip(video);
    if settings.is_none() && !forced {
        return (0, 0, false);
    }
    static EVICTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let (need, park_only) = match settings {
        _ if forced => (u64::MAX, false),
        Some(((high, low, cap), [budget, used, ..])) => {
            let room_eff = room_line(budget).saturating_sub(face_headroom_bytes());
            let line_pct = (room_eff * 100 / budget.max(1)).clamp(50, 97);
            let high = high.map_or(line_pct, |h| h.min(line_pct));
            let low = low.unwrap_or(high).min(high.saturating_sub(6).max(40));
            // Counted as the texture queue counts it, what is kept for card
            // copies of buffers and for render targets included: else the
            // queue says "no room, new textures wait" while eviction, short
            // of those ~740 MB, never starts, and the textures wait for good
            // (#3829: 5,365 MB against the queue's line of 5,272 MB, 4,621 MB
            // against eviction's 5,251 MB; on an 8 GB card the waiting
            // textures flicker black). `VICTORY_SLOT_EVICT_KEPT=0`: as
            // before, without them.
            let count_kept = crate::toggled!("VICTORY_SLOT_EVICT_KEPT");
            let counted = if count_kept {
                queue_use(video, used)
            } else {
                used.saturating_sub(free_blocks)
            };
            let cap = if cold_pressure { cap.max(768 << 20) } else { cap };
            let align = count_kept
                && texture_budget_limit().is_none()
                && KINDS[1].load(Relaxed) + crate::tiles::given_total() >= texture_floor_bytes(Some(budget));
            let (on, card_need) =
                slot_plan_for_queue(EVICTING.load(Relaxed), budget, counted, (high, low, cap), room_eff, align);
            EVICTING.store(on, Relaxed);
            let (need, park_only) = slot_need_with_park(card_need, park_blocked, cap);
            SLOT_STATE[0].store(u64::from(on || park_only), Relaxed);
            (need, park_only)
        }
        None => (0, false),
    };
    if need == 0 {
        return (0, 0, false);
    }
    // Not yet a frame `evict_idle_ms` back: nothing is known idle by its slots.
    let Some(cutoff) = cutoff else {
        return (0, 0, false);
    };
    // Bounded (`crate::sweeping::slot_bounded`; a flush walks all): after a
    // whole pass that let nothing go (at 93 % of the budget every pass of a
    // run did, at every sweep), a rest of `VICTORY_SLOT_EVICT_BACKOFF_MS`
    // (`crate::sweeping::BackOff`).
    let bounded = !forced && crate::sweeping::slot_bounded();
    if bounded {
        let mut rest = SLOT_EVICT_REST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(off) = *rest {
            let [budget, used, ..] = video.unwrap_or_default();
            if !off.over(now_ms, used, budget, room(video) && !park_blocked) {
                return (0, 0, false);
            }
            *rest = None;
        }
    }
    let protect_ms = if over_budget {
        10_000
    } else if cold_pressure {
        20_000
    } else {
        PROTECT_MS
    };
    let job = SlotJob { need, evict_idle_ms, frames, frame, cutoff, cold_cutoff, protect_ms, flush, park_only, park_blocked };
    if !forced && slot_evict_aside() {
        let worked = slot_look_aside(job, video, bounded);
        return (0, 0, worked);
    }
    let began = std::time::Instant::now();
    let time_budget = crate::sweeping::budget();
    // A bounded pass: where it goes on and whether it released a copy
    // or the clock left some candidates untried.
    static FROM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static PASS: std::sync::Mutex<crate::sweeping::EvictionPass> =
        std::sync::Mutex::new(crate::sweeping::EvictionPass::new());
    // Held to the end of the look: a texture leaves the table before it is
    // freed, under this lock (`Drop for Resource`).
    let all = textures();
    let mut look = SlotLook::default();
    let mut wrapped = false;
    let from = if bounded { FROM.load(Relaxed) } else { 0 };
    if bounded {
        // Half the budget for the look, the rest for the letting go.
        let half = began + time_budget / 2;
        let walked = crate::sweeping::walk(
            all.range(from..).copied(),
            crate::sweeping::PART,
            || std::time::Instant::now() >= half,
            |at| {
                slot_look(at, &job, &mut look);
                false
            },
        );
        if walked.timed_out {
            crate::sweeping::hit_budget(crate::sweeping::Part::SlotEvict);
        }
        FROM.store(walked.resume, Relaxed);
        wrapped = walked.wrapped;
    } else {
        for &at in all.iter() {
            slot_look(at, &job, &mut look);
        }
    }
    drop(all);
    let victims = slot_choose(look, &job, bounded);
    let evicted = slot_apply(victims, &job, false, bounded.then_some(began + time_budget));
    if bounded {
        let may_rest = {
            let mut pass = PASS.lock().unwrap_or_else(|e| e.into_inner());
            if from == 0 {
                *pass = crate::sweeping::EvictionPass::new();
            }
            pass.rest_after(wrapped, evicted.copies, evicted.timed_out)
        };
        let backoff_ms = crate::sweeping::backoff_ms();
        if may_rest && backoff_ms > 0 {
            let [budget, used, ..] = video.unwrap_or_default();
            let room = room(video) && !park_blocked;
            *SLOT_EVICT_REST.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(crate::sweeping::BackOff::new(now_ms, backoff_ms, used, room));
            tracing::info!(
                "slot eviction: a whole pass over the textures let nothing go; it rests {backoff_ms} ms \
                 (VICTORY_SLOT_EVICT_BACKOFF_MS), or until the card's use rises {} MB from {} MB or room for textures is \
                 refused after there was some (room now: {room})",
                (budget / 100 * crate::sweeping::RISE_PERCENT) >> 20,
                used >> 20
            );
        }
    }
    (evicted.copies, evicted.bytes, true)
}

/// What a [`slot_evict`] pass asks for: the bytes to let go, how long and
/// for how many frames a copy must have been unused, the frame of the pass
/// and the frame `evict_idle_ms` before it, how long a texture that came
/// back is not taken again, and the flush asked for (0: none).
#[cfg(windows)]
#[derive(Clone, Copy)]
struct SlotJob {
    need: u64,
    evict_idle_ms: u64,
    frames: u64,
    frame: u64,
    cutoff: u64,
    cold_cutoff: Option<u64>,
    protect_ms: u64,
    flush: u8,
    park_only: bool,
    park_blocked: bool,
}

/// What [`slot_look`] found: the idle copies (address, last use, bytes) and
/// the host texture of each (raw pointer to address).
#[cfg(windows)]
#[derive(Default)]
struct SlotLook {
    copies: Vec<(usize, u64, u64)>,
    raws: std::collections::HashMap<usize, usize>,
}

/// A texture [`slot_choose`] picked: its address, its host texture (raw
/// pointer) and its slots (heap, index, picked by index).
#[cfg(windows)]
struct SlotVictim {
    at: usize,
    raw: usize,
    slots: Vec<crate::descriptor::EvictionSlot>,
}

/// [`slot_evict`]'s look at title texture `at`; the caller holds the table.
#[cfg(windows)]
fn slot_look(at: usize, job: &SlotJob, look: &mut SlotLook) {
    use std::sync::atomic::Ordering::Relaxed;
    // SAFETY: as in `let_go_idle` (the caller holds the table).
    let r = unsafe { &*(at as *const Resource) };
    if !fills(&r.desc) || crate::texture::host_wrote(at) {
        return;
    }
    let back = r.host.slot_returned.load(Relaxed);
    if job.flush != FLUSH_HARD && back != 0 && !crate::host::long_ago(back, job.protect_ms, 0) {
        return;
    }
    let stamp = r.host.used.load(Relaxed);
    if stamp == 0 || !crate::host::long_ago(stamp, job.evict_idle_ms, job.frames) {
        return;
    }
    let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((host, _)) = made.as_ref()
        && std::sync::Arc::strong_count(host) == 1
        && (!job.park_only || crate::pool::is_parked(&host.texture) == Some(true))
    {
        look.copies.push((at, stamp & 0xffff_ffff, host.bytes));
        look.raws.insert(windows::core::Interface::as_raw(&host.texture) as usize, at);
    }
}

/// Of what [`slot_look`] found, the textures whose slots may all be let go
/// (`crate::descriptor::evictable_slots`), the oldest first, until their
/// bytes cover the job's need.
#[cfg(windows)]
fn slot_choose(look: SlotLook, job: &SlotJob, bounded: bool) -> Vec<SlotVictim> {
    use std::sync::atomic::Ordering::Relaxed;
    let SlotLook { mut copies, raws } = look;
    if copies.is_empty() {
        return Vec::new();
    }
    let (mut slots, kept, blocked, cold) = crate::descriptor::evictable_slots(&raws, job.frame, job.cutoff, job.cold_cutoff);
    if job.evict_idle_ms == 3_000 && !crate::sampled::warmed() && blocked > 0 {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| {
            tracing::warn!(
                blocked,
                total = raws.len(),
                "VRAM is over budget while sampled-texture slot marks are not warmed (VICTORY_SAMPLED_MARKS=0 or warming): bindless slot eviction is blocked; set VICTORY_SAMPLED_MARKS=1 or VICTORY_TEX_PARK=2 if VRAM spills"
            );
        });
    }
    SLOT_STATE[3].store(raws.len() as u64, Relaxed);
    SLOT_STATE[2].store(blocked, Relaxed);
    SLOT_STATE[1].store(kept, Relaxed);
    {
        let cold: std::collections::HashSet<usize> = cold.into_iter().collect();
        let bytes: u64 = copies.iter().filter(|c| cold.contains(&c.0)).map(|c| c.2).sum();
        crate::sampled::COLD[0].store(blocked, Relaxed);
        crate::sampled::COLD[1].store(cold.len() as u64, Relaxed);
        crate::sampled::COLD[2].store(bytes, Relaxed);
    }
    copies.retain(|&(at, ..)| slots.contains_key(&at));
    let raw_of: std::collections::HashMap<usize, usize> = raws.iter().map(|(&raw, &at)| (at, raw)).collect();
    let order = if bounded {
        copies.sort_unstable_by_key(|&(at, used, _)| (used, at));
        copies.into_iter().map(|(at, ..)| at).collect()
    } else {
        oldest_covering(copies, job.need)
    };
    order.into_iter()
        .filter_map(|at| Some(SlotVictim { at, raw: *raw_of.get(&at)?, slots: slots.remove(&at)? }))
        .collect()
}

/// Whether [`slot_evict`]'s look runs on a thread of its own
/// (`VICTORY_SLOT_EVICT_ASIDE`, on unless `0`). With the card over its line
/// every pass looked at every title texture under the table's lock and at
/// every slot of every heap (`crate::descriptor::evictable_slots`), on the
/// submitting thread: 28-79 ms a second on an 8 GB card (#1644), 57-104 ms
/// on an RTX 4080 16 GB at 4K output with about 58,000 title textures (a
/// fork's run R8, 2026-11-29, 200 sweeps of 20 ms or more). Aside, the table
/// is held [`SLOT_LOOK_PART`] entries at a time and the choice is carried
/// out at the next submission's sweep ([`slot_evict_ready`]), each texture
/// looked at again first ([`slot_still_victim`]); one whose state changed
/// in between is kept. The rules, the order and the caps are the same; only
/// where and when the look runs moves. A flush (F7, F8) still looks on the
/// submitting thread. `VICTORY_SLOT_EVICT_ASIDE=0`: every pass there, as
/// before.
#[cfg(windows)]
fn slot_evict_aside() -> bool {
    crate::toggled!("VICTORY_SLOT_EVICT_ASIDE")
}

/// Since the start, of slot eviction aside: looks, their microseconds, the
/// longest look's; textures let go at the next sweep, those kept at their
/// second look, and the longest carrying out (microseconds).
#[cfg(windows)]
static SLOT_ASIDE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// The table's entries looked at under one hold of its lock, aside.
#[cfg(windows)]
const SLOT_LOOK_PART: usize = 4096;

/// Shared rest window after a full slot-eviction scan finds zero victims.
#[cfg(windows)]
static SLOT_EVICT_REST: std::sync::Mutex<Option<crate::sweeping::BackOff>> = std::sync::Mutex::new(None);

/// A look aside is running (one at a time).
#[cfg(windows)]
static SLOT_LOOKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The choice of the last look aside, waiting for the next sweep.
#[cfg(windows)]
static SLOT_READY: std::sync::Mutex<Option<(SlotJob, std::collections::VecDeque<SlotVictim>)>> =
    std::sync::Mutex::new(None);

#[cfg(windows)]
static SLOT_HAS_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
pub(crate) fn slot_evict_has_ready() -> bool {
    SLOT_HAS_READY.load(std::sync::atomic::Ordering::Acquire)
}

/// Up to `most` entries of the table `all` from `from` on, and where the
/// next part begins (`None`: that was the last).
#[cfg_attr(not(windows), allow(dead_code))]
fn table_part(all: &std::collections::BTreeSet<usize>, from: usize, most: usize) -> (Vec<usize>, Option<usize>) {
    let part: Vec<usize> = all.range(from..).take(most).copied().collect();
    let next = match part.last() {
        Some(&last) if part.len() == most => last.checked_add(1),
        _ => None,
    };
    (part, next)
}

/// Begins [`slot_evict`]'s look on a thread of its own, unless one runs.
#[cfg(windows)]
fn slot_look_aside(job: SlotJob, video: Option<[u64; 4]>, bounded: bool) -> bool {
    use std::sync::atomic::Ordering::{AcqRel, Relaxed, Release};
    if SLOT_HAS_READY.load(std::sync::atomic::Ordering::Acquire) || SLOT_LOOKING.swap(true, AcqRel) {
        return false;
    }
    let look = move || {
        // Cleared however the look ends, a panic included: else no look
        // would run again.
        struct Done;
        impl Drop for Done {
            fn drop(&mut self) {
                SLOT_LOOKING.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _done = Done;
        let began = std::time::Instant::now();
        let mut look = SlotLook::default();
        let mut from = 0usize;
        loop {
            let all = textures();
            let (part, next) = table_part(&all, from, SLOT_LOOK_PART);
            for &at in &part {
                slot_look(at, &job, &mut look);
            }
            drop(all);
            match next {
                Some(next) => from = next,
                None => break,
            }
        }
        // (The slots after the table: a thread making a slot takes the
        // table under the slot's lock.)
        let victims = slot_choose(look, &job, false);
        let us = began.elapsed().as_micros() as u64;
        SLOT_ASIDE[0].fetch_add(1, Relaxed);
        SLOT_ASIDE[1].fetch_add(us, Relaxed);
        SLOT_ASIDE[2].fetch_max(us, Relaxed);
        if !victims.is_empty() {
            *SLOT_READY.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((job, std::collections::VecDeque::from(victims)));
            SLOT_HAS_READY.store(true, Release);
        } else if bounded {
            let backoff_ms = crate::sweeping::backoff_ms();
            if backoff_ms > 0 {
                let [_, used, ..] = video.unwrap_or_default();
                let has_room = room(video) && !job.park_blocked;
                *SLOT_EVICT_REST.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(crate::sweeping::BackOff::new(crate::host::now_ms(), backoff_ms, used, has_room));
            }
        }
        let n = SLOT_ASIDE[0].load(Relaxed);
        if n.is_power_of_two() || n.is_multiple_of(64) {
            let s = SLOT_ASIDE.each_ref().map(|c| c.load(Relaxed));
            tracing::info!(
                "slot eviction aside (VICTORY_SLOT_EVICT_ASIDE), since the start: {} looks off the submitting thread, {:.1} ms each, \
                 the longest {:.1}; {} textures let go at the next sweep, {} kept at their second look, the longest carrying out {:.2} ms",
                s[0],
                s[1] as f64 / 1e3 / s[0].max(1) as f64,
                s[2] as f64 / 1e3,
                s[3],
                s[4],
                s[5] as f64 / 1e3
            );
        }
    };
    if std::thread::Builder::new().name("victory-slot-look".into()).spawn(look).is_err() {
        SLOT_LOOKING.store(false, Release);
        return false;
    }
    true
}

/// At every submission's sweep: carries out the choice a look aside made,
/// if one is waiting ([`slot_evict_aside`]). Any tail left when the time
/// budget expires stays queued for the next sweep.
#[cfg(windows)]
pub(crate) fn slot_evict_ready(background: bool) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
    if !SLOT_HAS_READY.load(Acquire) || !SLOT_HAS_READY.swap(false, AcqRel) {
        return;
    }
    let Some((mut job, mut victims)) = SLOT_READY.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let began = std::time::Instant::now();
    let budget = crate::sweeping::budget();
    let span = if background { budget.saturating_mul(8) } else { budget };
    let evicted = slot_apply_drain(&mut victims, &job, true, Some(began + span));
    SLOT_ASIDE[5].fetch_max(began.elapsed().as_micros() as u64, Relaxed);
    if evicted.timed_out && !victims.is_empty() && evicted.bytes < job.need {
        job.need = job.need.saturating_sub(evicted.bytes);
        let mut ready = SLOT_READY.lock().unwrap_or_else(|e| e.into_inner());
        if ready.is_none() {
            *ready = Some((job, victims));
            SLOT_HAS_READY.store(true, Release);
        }
    }
}

/// Whether `victim`, chosen by a look aside a while ago, may still be let
/// go: still in the table, still unused for the job's idle time, the same
/// host copy held by its texture alone, and every one of its slots still
/// showing it and still safe to put back to waiting
/// (`crate::descriptor::slots_still_evictable`). A slot made of the copy
/// since was a use of it (`hosted` stamps `used`), so it fails the second.
#[cfg(windows)]
fn slot_still_victim(victim: &SlotVictim, job: &SlotJob) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let same = {
        let all = textures();
        all.contains(&victim.at) && {
            // SAFETY: in the table, which is held.
            let r = unsafe { &*(victim.at as *const Resource) };
            let stamp = r.host.used.load(Relaxed);
            stamp != 0
                && crate::host::long_ago(stamp, job.evict_idle_ms, job.frames)
                && r.host.made.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(host, _)| {
                    std::sync::Arc::strong_count(host) == 1
                        && windows::core::Interface::as_raw(&host.texture) as usize == victim.raw
                        && (!job.park_only || crate::pool::is_parked(&host.texture) == Some(true))
                })
        }
    };
    // (The slots after the table, as in the look.)
    same && crate::descriptor::slots_still_evictable(victim.raw, &victim.slots, crate::frame::current(), job.cutoff, job.cold_cutoff)
}

/// Lets go of the host copies of `victims` with their slots; how many and
/// their bytes. `again`: they were chosen a while ago, aside, and each is
/// looked at once more first ([`slot_still_victim`]), and kept unless it
/// passes.
#[cfg(windows)]
fn slot_apply(
    victims: Vec<SlotVictim>,
    job: &SlotJob,
    again: bool,
    deadline: Option<std::time::Instant>,
) -> crate::sweeping::Evicted {
    let mut queue = std::collections::VecDeque::from(victims);
    slot_apply_drain(&mut queue, job, again, deadline)
}

#[cfg(windows)]
fn slot_apply_drain(
    victims: &mut std::collections::VecDeque<SlotVictim>,
    job: &SlotJob,
    again: bool,
    deadline: Option<std::time::Instant>,
) -> crate::sweeping::Evicted {
    use std::sync::atomic::Ordering::Relaxed;
    let &SlotJob { evict_idle_ms, frames, .. } = job;
    let expire = || deadline.is_some_and(|d| std::time::Instant::now() >= d);
    let evicted = crate::sweeping::evict_window_drain(victims, job.need, expire, |victim| {
        if again && !slot_still_victim(&victim, job) {
            SLOT_ASIDE[4].fetch_add(1, Relaxed);
            return None;
        }
        let SlotVictim { at, raw, slots } = victim;
        // Keep the texture if a slot is busy or has changed, even if some
        // of its other slots were already reset.
        let (reset, changed) = crate::descriptor::evict_slots(at, raw, &slots, job.cutoff);
        SLOT_EVICT[2].fetch_add(reset, Relaxed);
        if changed {
            SLOT_EVICT[6].fetch_add(1, Relaxed);
            crate::descriptor::texture_made(at);
            return None;
        }
        let outcome = {
            let all = textures();
            if !all.contains(&at) {
                None
            } else {
                // SAFETY: `at` is still in `TEXTURES` under the held lock.
                let r = unsafe { &*(at as *const Resource) };
                let gone = {
                    let mut made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
                    let idle = !changed && made.as_ref().is_some_and(|(host, twin)| {
                        let twin_free = twin.as_ref().is_none_or(|t| {
                            std::sync::Arc::strong_count(&t.colour) == 1
                                && crate::host::references(&t.colour.texture) == 1
                        });
                        twin_free
                            && crate::host::long_ago(r.host.used.load(Relaxed), evict_idle_ms, frames)
                            && std::sync::Arc::strong_count(host) == 1
                            && crate::host::references(&host.texture) == 1
                            && windows::core::Interface::as_raw(&host.texture) as usize == raw
                    });
                    if idle {
                        // As the sweep lets a copy go (`let_go_idle`).
                        crate::texture::unstage(at as This);
                        r.host.wanted.store(u32::MAX, Relaxed);
                        r.host.used.store(0, Relaxed);
                        r.host.slot_evicted.store(crate::host::moment().max(1), Relaxed);
                        made.take()
                    } else {
                        None
                    }
                };
                if gone.is_some() {
                    r.host.gone.store(true, Relaxed);
                }
                Some(gone)
            }
        };
        match outcome {
            Some(Some((host, twin))) => {
                let bytes = host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                if host.filled {
                    KINDS[2].fetch_add(1, Relaxed);
                    KINDS[3].fetch_add(bytes, Relaxed);
                }
                SLOT_EVICT[0].fetch_add(1, Relaxed);
                SLOT_EVICT[1].fetch_add(bytes, Relaxed);
                SLOT_ASIDE[3].fetch_add(u64::from(again), Relaxed);
                crate::host::retire(host);
                if let Some(twin) = twin {
                    crate::host::retire(twin);
                }
                Some(bytes)
            }
            Some(None) => {
                // Used meanwhile: its slots are made again before the next
                // submission.
                SLOT_EVICT[6].fetch_add(1, Relaxed);
                crate::descriptor::texture_made(at);
                None
            }
            None => None,
        }
    });
    if evicted.timed_out {
        crate::sweeping::hit_budget(crate::sweeping::Part::SlotEvict);
    }
    let (n, bytes) = (evicted.copies, evicted.bytes);
    if n > 0 {
        crate::host::trail(|| format!("sweep: {n} host copies let go with their slots under pressure ({} KiB)", bytes >> 10));
    }
    evicted
}

/// Since the start: looks of [`let_go_idle`], their microseconds, and the
/// longest one's.
#[cfg(windows)]
pub(crate) static SWEPT_US: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
/// Host copies the sweep let go because the PC's memory was tight, and their
/// bytes, since the start.
#[cfg(windows)]
static HOST_PRESSURE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_pressure_reclaimed() -> [u64; 2] {
    [
        HOST_PRESSURE[0].load(std::sync::atomic::Ordering::Relaxed),
        HOST_PRESSURE[1].load(std::sync::atomic::Ordering::Relaxed),
    ]
}


/// Since the start: host copies of placed textures the title streamed out
/// that [`let_go_idle`] let go first, and their bytes.
#[cfg(windows)]
pub(crate) static STREAMED_OUT: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// How long a copy of a streamed-out texture must have been unused (ms):
/// twice as long as the pass over textures picked by index waits before it
/// gives up a streamed-out slot (`VICTORY_TEXTURE_AWAY_MS`, 3,000), so that a
/// texture the title moves in its streaming memory (unmapped, then mapped
/// again soon) keeps its copy. At 3,000 the copies of streamed-out textures
/// fell from 2.0 to 0.3 GB on average, but 17,190 copies (3.7 GB) were made
/// and uploaded again against 9,226 (1.3 GB) without it (runs f-s1, f-h1).
#[cfg(windows)]
const STREAMED_OUT_IDLE_MS: u64 = 6_000;

/// Whether [`let_go_idle`] lets go of copies of streamed-out textures first,
/// whatever the card's use (`VICTORY_SWEEP_UNMAPPED=0`: not, as before: by age
/// alone and only past the line).
#[cfg(windows)]
fn sweep_unmapped_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SWEEP_UNMAPPED").is_none_or(|v| v != "0"))
}

/// Whether a host copy is one to look at for [`let_go_idle`]'s first part,
/// before its memory is asked about and its holders counted: of a placed
/// texture the title fills, asked for once (`used` not 0) and not for a
/// while (`idle`), and not written by the host (its contents are the host's
/// alone).
#[cfg(any(windows, test))]
fn streamed_out_candidate(placed: bool, fills: bool, used: u64, idle: bool, host_wrote: bool) -> bool {
    placed && fills && used != 0 && idle && !host_wrote
}

/// `VICTORY_TEXTURE_SUPERSEDED=1` (upstream 02e7d721): when the title reuses
/// a virtual address for a placed texture of another shape (width, height, or
/// layers), the older entry stays mapped (the new texture lives there), so
/// unmapped-only sweeps skip it for up to ten minutes. With this switch, idle
/// unheld title-filled copies of the older shape are reclaimed promptly.
#[cfg(windows)]
fn superseded_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_TEXTURE_SUPERSEDED"))
}

#[cfg(any(windows, test))]
const SUPERSEDED_IDLE_GONE_MS: u64 = 2_000;
#[cfg(any(windows, test))]
const SUPERSEDED_BACK_MS: u64 = 10_000;

#[cfg(windows)]
static SUPERSEDED_DUE: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// `[marked, gone, gone_bytes, back_within_10s, back_total]`.
#[cfg(windows)]
pub(crate) static PLACED_SUPERSEDED: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

#[cfg(windows)]
static SUPERSEDED_WAITING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether two placed texture descriptions differ in width, height, or layers.
/// Format/mip-count differences at the same address represent alias views of
/// the same texture, not a replacement.
#[cfg(any(windows, test))]
fn other_shape(a: &[u32; 14], b: &[u32; 14]) -> bool {
    (a[4], a[5], a[6], a[7] & 0xFFFF) != (b[4], b[5], b[6], b[7] & 0xFFFF)
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SupersededLook {
    Now,
    Later,
    Out,
}

#[cfg(any(windows, test))]
fn superseded_look(superseded: bool, used: u64, fills: bool, host_wrote: bool, idle: bool) -> SupersededLook {
    if !superseded || used == 0 || !fills || host_wrote {
        SupersededLook::Out
    } else if idle {
        SupersededLook::Now
    } else {
        SupersededLook::Later
    }
}

/// Marks placed textures at `address` with a different shape than `desc` as
/// superseded (caller holds `PLACED_TEXTURES`).
#[cfg(windows)]
fn supersede_at(
    map: &std::collections::BTreeMap<(u64, [u32; 14]), usize>,
    address: u64,
    desc: &[u32; 14],
    current: usize,
) {
    use std::sync::atomic::Ordering::Relaxed;
    let marked: Vec<usize> = map
        .range((address, [0; 14])..=(address, [u32::MAX; 14]))
        .filter(|&((_, k), &r)| r != current && other_shape(k, desc))
        .map(|(_, &r)| r)
        .filter(|&r| !resource(r as This).host.superseded.swap(true, Relaxed))
        .collect();
    if !marked.is_empty() {
        PLACED_SUPERSEDED[0].fetch_add(marked.len() as u64, Relaxed);
        SUPERSEDED_DUE.lock().unwrap_or_else(|e| e.into_inner()).extend(marked);
    }
}

/// Reclaims idle unheld host copies of superseded placed textures within the
/// active sweep deadline. `all`: `TEXTURES` table guard held by caller.
#[cfg(windows)]
fn let_go_superseded(
    all: &std::collections::BTreeSet<usize>,
    bounded_walks: bool,
    deadline: crate::sweeping::Deadline,
) -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let mut due = std::mem::take(&mut *SUPERSEDED_DUE.lock().unwrap_or_else(|e| e.into_inner()));
    if due.is_empty() {
        SUPERSEDED_WAITING.store(0, Relaxed);
        return (0, 0);
    }
    static CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    due.sort_unstable();
    due.dedup();
    let start = superseded_start_index(&due, CURSOR.load(Relaxed));
    let mut wrapped = true;
    let (mut went, mut bytes) = (0u64, 0u64);
    let mut later = Vec::new();
    let mut order = due[start..].iter().chain(&due[..start]).copied();
    let mut seen = 0usize;
    while let Some(at) = order.next() {
        if bounded_walks
            && seen > 0
            && seen.is_multiple_of(crate::sweeping::CLOCK_EVERY)
            && deadline.expired()
        {
            crate::sweeping::hit_budget(crate::sweeping::Part::Resource);
            CURSOR.store(at, Relaxed);
            wrapped = false;
            later.push(at);
            later.extend(order);
            break;
        }
        seen += 1;
        if !all.contains(&at) {
            continue;
        }
        // SAFETY: `at` is in `all`, whose lock the caller holds (`Drop for Resource`).
        let r = unsafe { &*(at as *const Resource) };
        let used = r.host.used.load(Relaxed);
        match superseded_look(
            r.host.superseded.load(Relaxed),
            used,
            fills(&r.desc),
            crate::texture::host_wrote(at),
            crate::host::long_ago(used, SUPERSEDED_IDLE_GONE_MS, IDLE_FRAMES),
        ) {
            SupersededLook::Out => continue,
            SupersededLook::Later => {
                later.push(at);
                continue;
            }
            SupersededLook::Now => {}
        }
        let gone = {
            let Ok(mut made) = r.host.made.try_lock() else {
                later.push(at);
                continue;
            };
            let free = made.as_ref().is_some_and(|(host, _)| {
                crate::host::long_ago(r.host.used.load(Relaxed), SUPERSEDED_IDLE_GONE_MS, IDLE_FRAMES)
                    && std::sync::Arc::strong_count(host) == 1
                    && crate::host::references(&host.texture) == 1
            });
            if free {
                crate::texture::unstage(at as This);
                r.host.wanted.store(u32::MAX, Relaxed);
                r.host.used.store(0, Relaxed);
                made.take()
            } else {
                None
            }
        };
        let Some((host, _)) = gone else {
            later.push(at);
            continue;
        };
        r.host.gone.store(true, Relaxed);
        r.host.superseded_gone.store(crate::host::moment().max(1), Relaxed);
        if host.filled {
            KINDS[2].fetch_add(1, Relaxed);
            KINDS[3].fetch_add(host.bytes, Relaxed);
        }
        PLACED_SUPERSEDED[1].fetch_add(1, Relaxed);
        PLACED_SUPERSEDED[2].fetch_add(host.bytes, Relaxed);
        went += 1;
        bytes += host.bytes;
        crate::host::retire(host);
    }
    if wrapped {
        CURSOR.store(0, Relaxed);
    }
    SUPERSEDED_WAITING.store(later.len() as u64, Relaxed);
    if !later.is_empty() {
        SUPERSEDED_DUE.lock().unwrap_or_else(|e| e.into_inner()).extend(later);
    }
    (went, bytes)
}

/// Summary line for the 5-second meter when `VICTORY_TEXTURE_SUPERSEDED=1`.
#[cfg(windows)]
pub(crate) fn superseded_line() -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    if !superseded_on() {
        return None;
    }
    let [marked, gone, bytes, back_soon, back] = PLACED_SUPERSEDED.each_ref().map(|n| n.load(Relaxed));
    Some(format!(
        "placed textures superseded at their address by a texture of another shape (VICTORY_TEXTURE_SUPERSEDED), since the \
         start: {marked} marked, {gone} host copies let go ({} MB), {back_soon} of them made again within {} s ({back} in all); \
         {} superseded copies waiting now (a list or a slot holds them, or they were used within {} s)",
        bytes >> 20,
        SUPERSEDED_BACK_MS / 1000,
        SUPERSEDED_WAITING.load(Relaxed),
        SUPERSEDED_IDLE_GONE_MS / 1000,
    ))
}

/// Since the start, of the sweeps that had a limit (the card over its
/// line, [`crate::host::vram_keep_below`]): how many, the bytes they were to
/// let go, the bytes they let go, and the copies old enough they looked at.
#[cfg(windows)]
pub(crate) static SWEEP_LIMITED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// For the memory line: what holds the host copies of placed textures the
/// title fills whose title memory is not mapped now (their first page), from
/// every 4th such copy: pairs of count and bytes for all of them; held by a
/// list not reset yet (another `Arc` of the copy); held by another reference
/// to the host texture (a slot, a list's transition, a twin); never asked for
/// (`used` 0, which the sweep passes over); asked for within the last 5 s;
/// within 5 to 30 s; written by the host (the sweep keeps those); and the
/// rest, which nothing holds and the sweep may let go (idle 30 s and more).
/// A copy is counted in the first of these that applies after "all".
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn unmapped_holders() -> [u64; 16] {
    use std::sync::atomic::Ordering::Relaxed;
    const EVERY: u64 = 4;
    let mut c = [0u64; 16];
    let mut seen = 0u64;
    let all = textures();
    for &at in all.iter() {
        // SAFETY: as in `let_go_idle`.
        let r = unsafe { &*(at as *const Resource) };
        if !r.host.placed.load(Relaxed) {
            continue;
        }
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        let Some((host, _)) = made.as_ref() else {
            continue;
        };
        if !host.filled {
            continue;
        }
        seen += 1;
        if !seen.is_multiple_of(EVERY) || crate::texture::committed(r.data().cast_const(), 1) {
            continue;
        }
        let bytes = host.bytes * EVERY;
        let mut add = |i: usize| {
            c[2 * i] += EVERY;
            c[2 * i + 1] += bytes;
        };
        add(0);
        let used = r.host.used.load(Relaxed);
        let which = if std::sync::Arc::strong_count(host) > 1 {
            1
        } else if crate::host::references(&host.texture) > 1 {
            2
        } else if used == 0 {
            3
        } else if !crate::host::long_ago(used, 5_000, 4) {
            4
        } else if !crate::host::long_ago(used, 30_000, 4) {
            5
        } else if crate::texture::host_wrote(at) {
            6
        } else {
            7
        };
        add(which);
    }
    c
}

/// For the memory line: the host copies the sweep never lets go
/// ([`let_go_idle`] takes only copies of textures the title fills that the
/// host never copied into), by what would say they are dead weight. A
/// count and the bytes (twins included) of: the copies the host renders to
/// or writes; of them, those whose title memory is not mapped now (its
/// first page); those nothing has used for 30 seconds and 60 frames and
/// that no list and no slot holds; those that are both; the copies of
/// textures the title fills that the host copied into; and, of the first,
/// the placed ones, those whose title memory the title made a newer target
/// at since ([`superseded`]), and those whose title memory is not mapped now,
/// placed or not. Render-target copies grew from 2,319 MB at the world's
/// first frame to 3,075 MB 150 s later in run 197 and never shrank, while
/// 26,517 copies of filled textures were let go to stay under the card's
/// line; on an 8 GB card they grew by 1.4 GB over a session (#791).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn targets_census(chunk: Option<usize>) -> [u64; 16] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut c = [0u64; 16];
    // The newest target at each address, copied before the textures' lock is
    // taken, so that the two are never held together.
    let newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    walk_textures(chunk, |at, r| {
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        let Some((host, twin)) = made.as_ref() else {
            return;
        };
        let copied_into = host.filled && crate::texture::host_wrote(at);
        if host.filled && !copied_into {
            return;
        }
        let bytes = host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
        let mut add = |i: usize| {
            c[i] += 1;
            c[i + 1] += bytes;
        };
        if copied_into {
            add(8);
            return;
        }
        add(0);
        let placed = r.host.placed.load(Relaxed);
        // Its first page: what is there of a texture starts there.
        let unmapped = placed && !crate::texture::committed(r.data().cast_const(), 1);
        let idle = crate::host::long_ago(r.host.used.load(Relaxed), 30_000, 60)
            && std::sync::Arc::strong_count(host) == 1
            && crate::host::references(&host.texture) == 1;
        if unmapped {
            add(2);
        }
        if idle {
            add(4);
        }
        if unmapped && idle {
            add(6);
        }
        if placed {
            add(10);
        }
        if superseded(&newest, at, r.data() as u64) {
            add(12);
        }
        if !crate::texture::committed(r.data().cast_const(), 1) {
            add(14);
        }
    });
    c
}

/// Whether the target `at`, whose title memory is at `address`, is no longer
/// the newest target there: the title made another at the same memory after
/// it ([`TARGETS_AT`], `newest`, holds the newest at each address). Its host
/// copy then holds what the title no longer draws to there.
#[cfg(windows)]
fn superseded(newest: &std::collections::BTreeMap<u64, usize>, at: usize, address: u64) -> bool {
    newest.get(&address).is_some_and(|&n| n != at)
}

#[cfg(any(windows, test))]
fn union_bytes(mut ranges: Vec<(u64, u64)>) -> u64 {
    ranges.sort_unstable();
    let (mut sum, mut end) = (0u64, 0u64);
    for (start, len) in ranges {
        let stop = start.saturating_add(len);
        if stop <= end {
            continue;
        }
        sum += stop - start.max(end);
        end = stop;
    }
    sum
}

#[cfg(any(windows, test))]
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
struct TargetTally {
    all: [u64; 2],
    superseded: [u64; 2],
    unmapped: [u64; 2],
    unused: [u64; 2],
    named: [u64; 2],
    placed: [u64; 2],
}

#[cfg(any(windows, test))]
fn tally_line(frame: u64, tallies: &[(&str, TargetTally)], placed_title: u64, placed_union: u64, shared_addresses: [u64; 2]) -> Vec<String> {
    let mb = |b: u64| (b + (1 << 19)) >> 20;
    let mut first = format!(
        "card ledger targets, frame {frame}, title textures the host renders to or writes with a host copy, MB (count):          all / superseded / first page unmapped / unused 600+ frames / held by a list or slot:"
    );
    for (name, t) in tallies {
        first.push_str(&format!(
            " {name} {} ({}) / {} ({}) / {} ({}) / {} ({}) / {} ({});",
            mb(t.all[1]),
            t.all[0],
            mb(t.superseded[1]),
            t.superseded[0],
            mb(t.unmapped[1]),
            t.unmapped[0],
            mb(t.unused[1]),
            t.unused[0],
            mb(t.named[1]),
            t.named[0]
        ));
    }
    first.pop();
    first.truncate(399);
    let placed: [u64; 2] = tallies.iter().fold([0, 0], |a, (_, t)| [a[0] + t.placed[0], a[1] + t.placed[1]]);
    let second = format!(
        "card ledger targets in title memory: {} host copies, {} MB on the card; their title footprints {} MB lie in {} MB          of title memory (what the console holds for them); {} addresses with more than one live target, {} MB of copies          past the largest there",
        placed[0],
        mb(placed[1]),
        mb(placed_title),
        mb(placed_union),
        shared_addresses[0],
        mb(shared_addresses[1])
    );
    vec![first, second]
}

#[cfg(test)]
mod card_ledger_target_tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    #[test]
    fn the_union_counts_overlapping_title_memory_once() {
        assert_eq!(union_bytes(Vec::new()), 0);
        let ranges = vec![(100 * MIB, 16 * MIB), (100 * MIB, 8 * MIB), (104 * MIB, 4 * MIB), (200 * MIB, 2 * MIB)];
        assert_eq!(union_bytes(ranges), 18 * MIB);
        assert_eq!(union_bytes(vec![(10 * MIB, 10 * MIB), (0, 15 * MIB)]), 20 * MIB);
        assert_eq!(union_bytes(vec![(0, MIB), (MIB, MIB)]), 2 * MIB);
    }

    #[test]
    fn the_target_lines_stay_under_400_characters_at_their_widest() {
        let wide = TargetTally {
            all: [99_999, 99_999 * 1024 * MIB],
            superseded: [99_999, 99_999 * 1024 * MIB],
            unmapped: [99_999, 99_999 * 1024 * MIB],
            unused: [99_999, 99_999 * 1024 * MIB],
            named: [99_999, 99_999 * 1024 * MIB],
            placed: [99_999, 99_999 * 1024 * MIB],
        };
        let tallies = [("render-target", wide), ("depth", wide), ("uav", wide)];
        let out = tally_line(u64::from(u32::MAX), &tallies, u64::MAX / 4, u64::MAX / 4, [99_999, u64::MAX / 4]);
        assert_eq!(out.len(), 2);
        for line in &out {
            assert!(line.len() < 400, "{} characters: {line}", line.len());
        }
        let small = TargetTally { all: [3, 30 * MIB], superseded: [1, 10 * MIB], placed: [2, 20 * MIB], ..Default::default() };
        let out = tally_line(600, &[("render-target", small)], 24 * MIB, 16 * MIB, [1, 8 * MIB]);
        assert!(out[0].ends_with("render-target 30 (3) / 10 (1) / 0 (0) / 0 (0) / 0 (0)"), "{}", out[0]);
        assert!(out[1].contains("2 host copies, 20 MB on the card; their title footprints 24 MB lie in 16 MB"), "{}", out[1]);
        assert!(out[1].contains("1 addresses with more than one live target, 8 MB"), "{}", out[1]);
    }
}

/// For the card ledger (`VICTORY_CARD_LEDGER=1`), every 600 frames: the host copies
/// of the title's render targets, depth textures and textures shaders write.
#[cfg(windows)]
pub(crate) fn card_ledger_targets(frame: u64) -> Vec<String> {
    use std::sync::atomic::Ordering::Relaxed;
    const TARGET: u32 = 1;
    const DEPTH: u32 = 2;
    let newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut tallies = [("render-target", TargetTally::default()), ("depth", TargetTally::default()), ("uav", TargetTally::default())];
    let mut ranges = Vec::new();
    let mut at_address: std::collections::HashMap<u64, Vec<u64>> = std::collections::HashMap::new();
    {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: the table's lock is held; a texture leaves it before it is freed.
            let r = unsafe { &*(at as *const Resource) };
            if fills(&r.desc) {
                continue;
            }
            let Ok(made) = r.host.made.try_lock() else { continue };
            let Some((host, twin)) = made.as_ref() else { continue };
            let bytes = host.bytes
                + twin.as_ref().map_or(0, |t| t.colour.bytes + t.plane.as_ref().map_or(0, |p| p.bytes));
            let class = if r.desc.flags & DEPTH != 0 {
                1
            } else if r.desc.flags & TARGET != 0 {
                0
            } else {
                2
            };
            let t = &mut tallies[class].1;
            let add = |field: &mut [u64; 2]| {
                field[0] += 1;
                field[1] += bytes;
            };
            add(&mut t.all);
            let data = r.data() as u64;
            if superseded(&newest, at, data) {
                add(&mut t.superseded);
            }
            let placed = matches!(r.backing, Backing::Address(_));
            if placed && !crate::texture::committed(r.data().cast_const(), 1) {
                add(&mut t.unmapped);
            }
            let used = r.host.used.load(Relaxed);
            if frame.saturating_sub(used >> 32) >= 600 {
                add(&mut t.unused);
            }
            if std::sync::Arc::strong_count(host) > 1 || crate::host::references(&host.texture) > 1 {
                add(&mut t.named);
            }
            if placed {
                add(&mut t.placed);
                let len = footprint(&r.desc).map_or(0, |f| f.size);
                ranges.push((data, len));
                at_address.entry(data).or_default().push(bytes);
            }
        }
    }
    let shared = at_address.values().filter(|v| v.len() > 1).fold([0u64, 0u64], |a, v| {
        let mut v = v.clone();
        v.sort_unstable_by(|a, b| b.cmp(a));
        [a[0] + 1, a[1] + v[1..].iter().sum::<u64>()]
    });
    let title: u64 = ranges.iter().map(|r| r.1).sum();
    tally_line(frame, &tallies, title, union_bytes(ranges), shared)
}

/// For the memory line: title textures with a host copy the host renders
/// to or writes and those copies' bytes (twins included); title textures
/// without a host copy and the bytes of title memory they are; host copies
/// of textures the title fills and their bytes; of all title textures,
/// the placed ones with a host copy; the bytes of the twins alone (the
/// layer's own: the console has no second texture for a depth texture
/// shaders write); and, of the host copies of placed textures the title
/// fills, the bytes of those whose title memory is not mapped any more and
/// of those a descriptor slot still shows (the card holds a texture the
/// title has given up for as long as a slot shows it). The last two are
/// estimates from every 16th such texture: asking Windows about the memory
/// of all 16,000 takes too long.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn census(chunk: Option<usize>) -> [u64; 10] {
    const EVERY: u64 = 16;
    let mut count = [0u64; 10];
    let mut placed_filled = 0u64;
    walk_textures(chunk, |_, r| {
        let made = r.host.made.lock().unwrap_or_else(|e| e.into_inner());
        match made.as_ref() {
            Some((host, twin)) => {
                let kind = if host.filled { 4 } else { 0 };
                count[kind] += 1;
                count[kind + 1] += host.bytes + twin.as_ref().map_or(0, |t| t.colour.bytes);
                count[7] += twin.as_ref().map_or(0, |t| t.colour.bytes);
                let placed = r.host.placed.load(std::sync::atomic::Ordering::Relaxed);
                if placed {
                    count[6] += 1;
                }
                if placed && host.filled {
                    placed_filled += 1;
                    // Its first page: a texture's smallest mips lie there,
                    // and are mapped first and unmapped last.
                    if placed_filled.is_multiple_of(EVERY) && !crate::texture::committed(r.data().cast_const(), 1) {
                        count[8] += host.bytes * EVERY;
                        if crate::host::references(&host.texture) > 1 {
                            count[9] += host.bytes * EVERY;
                        }
                    }
                }
            }
            None => {
                count[2] += 1;
                count[3] += footprint(&r.desc).map_or(0, |f| f.size);
            }
        }
    });
    count
}

/// Calls `each` with every title texture alive and its resource, holding the
/// textures' lock for at most `chunk` of them at a time (`None`: for the
/// whole walk, as the memory line did on the presenting thread before). The
/// whole walk of 450-560k textures held the lock 22-146 ms (two play runs on
/// an 8 GB card) while every texture made or freed waited for it. In
/// chunks the counts are of textures alive at slightly different times,
/// which is good enough for a memory line.
#[cfg(all(windows, feature = "diagnostics"))]
fn walk_textures(chunk: Option<usize>, mut each: impl FnMut(usize, &Resource)) {
    use std::ops::Bound::{Excluded, Unbounded};
    let Some(chunk) = chunk.map(|c| c.max(1)) else {
        let all = textures();
        for &at in all.iter() {
            // SAFETY: as in `let_go_idle`: the lock is held while `each`
            // runs, and a texture leaves the table before it is freed.
            each(at, unsafe { &*(at as *const Resource) });
        }
        return;
    };
    let mut after: Option<usize> = None;
    loop {
        let all = textures();
        let range = match after {
            None => all.range::<usize, _>(..),
            Some(a) => all.range((Excluded(a), Unbounded)),
        };
        let mut n = 0;
        for &at in range.take(chunk) {
            // SAFETY: as above.
            each(at, unsafe { &*(at as *const Resource) });
            after = Some(at);
            n += 1;
        }
        drop(all);
        if n < chunk {
            break;
        }
        std::thread::yield_now();
    }
}

/// Host textures alive (the title's and the twins) and the bytes the host
/// gives them, for the memory line.
#[cfg(windows)]
pub(crate) static HOST_TEXTURES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the layer's own host copies hold in the card's memory, by kind, for
/// the memory line with `VICTORY_CARD_BREAKDOWN=1` (a diagnostics aid).
#[cfg(windows)]
pub(crate) fn breakdown() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "host textures {} ({} MB), aliased targets {} MB, free texture blocks {} MB",
        HOST_TEXTURES[0].load(Relaxed),
        HOST_TEXTURES[1].load(Relaxed) >> 20,
        crate::alias_rt::allocated_bytes() >> 20,
        crate::pool::texture_room() >> 20
    )
}

/// The bytes the host allocates for `texture`.
#[cfg(windows)]
fn host_bytes(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> u64 {
    let Some(host) = crate::host::host() else {
        return 0;
    };
    // SAFETY: plain queries on a live resource and device.
    unsafe {
        let desc = texture.GetDesc();
        host.device.GetResourceAllocationInfo(0, &[desc]).SizeInBytes
    }
}

#[cfg(windows)]
impl HostTexture {
    pub(crate) fn flags(&self) -> u32 {
        self.flags
    }

    fn new(texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource, state: u32) -> HostTexture {
        use std::sync::atomic::Ordering::Relaxed;
        let bytes = host_bytes(&texture);
        // SAFETY: a live texture.
        let flags = unsafe { texture.GetDesc() }.Flags.0 as u32;
        HOST_TEXTURES[0].fetch_add(1, Relaxed);
        HOST_TEXTURES[1].fetch_add(bytes, Relaxed);
        HostTexture {
            texture,
            state: std::sync::atomic::AtomicU32::new(state),
            bytes,
            filled: false,
            tiled: None,
            base: 0,
            serial: SERIAL.fetch_add(1, Relaxed) + 1,
            grown: Default::default(),
            holds: Default::default(),
            ahead: crate::texture::ahead::fresh(),
            flags,
            aliased_rt: None,
            _overflow_tiles: None,
        }
    }

    /// A physical-page aliased transient render target/depth/UAV texture
    /// (`crate::alias_rt`): physical heap bytes are tracked in `alias_rt`, so
    /// individual aliases are counted as 0 bytes in `HOST_TEXTURES[1]`.
    fn new_aliased_rt(
        texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        state: u32,
        footprint: crate::alias_rt::AliasFootprint,
        overflow: crate::alias_rt::OverflowLease,
    ) -> HostTexture {
        HOST_TEXTURES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: a live texture.
        let flags = unsafe { texture.GetDesc() }.Flags.0 as u32;
        HostTexture {
            texture,
            state: std::sync::atomic::AtomicU32::new(state),
            bytes: 0,
            filled: false,
            tiled: None,
            base: 0,
            serial: SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
            grown: Default::default(),
            holds: Default::default(),
            ahead: crate::texture::ahead::fresh(),
            flags,
            aliased_rt: Some(footprint),
            _overflow_tiles: Some(overflow),
        }
    }

    /// A texture made without memory of its own (`crate::tiles`): counted
    /// as a host texture of no bytes.
    fn new_tiled(
        texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        state: u32,
        tiled: crate::tiles::Tiled,
    ) -> HostTexture {
        HOST_TEXTURES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: a live texture.
        let flags = unsafe { texture.GetDesc() }.Flags.0 as u32;
        HostTexture {
            texture,
            state: std::sync::atomic::AtomicU32::new(state),
            bytes: 0,
            filled: false,
            tiled: Some(tiled),
            base: 0,
            serial: SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
            grown: Default::default(),
            holds: Default::default(),
            ahead: crate::texture::ahead::fresh(),
            flags,
            aliased_rt: None,
            _overflow_tiles: None,
        }
    }
}

#[cfg(windows)]
impl Drop for HostTexture {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        HOST_TEXTURES[0].fetch_sub(1, Relaxed);
        HOST_TEXTURES[1].fetch_sub(self.bytes, Relaxed);
        if self.filled {
            KINDS[0].fetch_sub(1, Relaxed);
            KINDS[1].fetch_sub(self.bytes, Relaxed);
        }
    }
}

/// How many textures placed in title memory have a resource of ours
/// (never released), for the memory line.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn placed_textures() -> u64 {
    PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner()).len() as u64
}

/// Moves the host texture to `wanted` (a host texture state); the host
/// resource and the state it leaves, if that is a change.
#[cfg(windows)]
pub(crate) fn host_transition(this: This, wanted: u32) -> Option<(*mut c_void, u32)> {
    use windows::core::Interface;
    let (host, _) = hosted(this, true)?;
    let before = host
        .state
        .swap(wanted, std::sync::atomic::Ordering::Relaxed);
    (before != wanted).then(|| (host.texture.as_raw(), before))
}

/// The host GPU's copy of a title resource, if it has one: made now if
/// this is the texture's first use ([`Hosted`]). Asking is a use; what must
/// not count as one asks `host_made`.
#[cfg(windows)]
pub(crate) fn host_resource<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    host_resource_for_upload(this).ok().flatten()
}

/// As `host_resource`, preserving temporary memory failure for a queued upload.
#[cfg(windows)]
pub(crate) fn host_resource_for_upload<'a>(
    this: This,
) -> Result<Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource>, TextureDeferred> {
    if this.is_null() {
        return Ok(None);
    }
    let Some((host, _)) = hosted_with(this, true, try_host_texture)? else {
        return Ok(None);
    };
    // SAFETY: the resource holds the host copy until the title releases it
    // (lists and slots that name the texture hold it past that), or until
    // `let_go_idle` takes it: only from a texture the title fills, that no
    // list and no slot holds and that nothing asked for in seconds (the
    // asking just made is noted under the same lock).
    Ok(Some(unsafe { &*std::ptr::from_ref(&host.texture) }))
}

/// Whether `this` is a valid title resource created by this runtime.
#[cfg(windows)]
pub(crate) fn is_resource(this: This) -> bool {
    let mut table = [0; size_of::<usize>()];
    crate::host::read_into(this.cast(), &mut table)
        && usize::from_ne_bytes(table) == RESOURCE_FUNCTIONS.0.as_ptr() as usize
}

/// A title texture's host copy, shared, for a list to hold.
#[cfg(windows)]
pub(crate) fn host_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    hosted(this, true).map(|made| made.0)
}

/// A title texture's host copy if it is made; not made here.
#[cfg(windows)]
pub(crate) fn made_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    hosted(this, false).map(|made| made.0)
}

/// A host texture like the title's: same description, in GPU memory,
/// without the console's layout and flags.
#[cfg(windows)]
#[allow(dead_code)]
fn host_texture(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    host_texture_as(desc, state, clear, false, None).map(|(t, _)| t)
}

#[cfg(windows)]
thread_local! {
    /// When set (inside a one-shot decoration bake such as `PS_BakeDecorations_*`),
    /// `Pooled::Deferred` falls back to a committed host texture instead of
    /// deferring and baking `neutral()` (white/gray skin) permanently onto a ped.
    static BAKE_ALLOW_COMMITTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` allowing `Pooled::Deferred` to fall back to a committed host
/// texture (unless commit headroom is critical) so one-shot decoration bakes
/// never lose a skin/decal source texture.
#[cfg(windows)]
pub(crate) fn with_bake_fallback<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            BAKE_ALLOW_COMMITTED.with(|flag| flag.set(self.0));
        }
    }
    let prev = BAKE_ALLOW_COMMITTED.with(|flag| flag.replace(true));
    let _guard = Restore(prev);
    f()
}

#[cfg(any(windows, test))]
fn bake_committed_fallback(critical_commit: bool) -> bool {
    #[cfg(windows)]
    {
        !critical_commit && BAKE_ALLOW_COMMITTED.with(std::cell::Cell::get)
    }
    #[cfg(not(windows))]
    {
        let _ = critical_commit;
        false
    }
}

/// [`host_texture`]; `reserved`: without memory of its own, to be given
/// tiles level by level (`crate::tiles`).
#[cfg(windows)]
fn host_texture_as(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
    reserved: bool,
    alias: Option<(usize, u64)>,
) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, Option<(crate::alias_rt::AliasFootprint, crate::alias_rt::OverflowLease)>)> {
    try_host_texture(desc, state, clear, reserved, alias)
        .inspect_err(|err| {
            if let TextureAllocError::D3d(e) = err {
                crate::residency::allocation_error(e);
            }
        })
        .ok()
        .flatten()
}

#[cfg(windows)]
enum TextureAllocError {
    /// Intentional deferral by `VICTORY_TEX_PARK` (shared GPU memory or host RAM
    /// ceiling reached): defer this texture without triggering the global 500 ms
    /// upload cooldown (`residency::allocation_error`).
    ParkDeferred,
    /// Actual D3D12 allocation or residency failure.
    D3d(windows::core::Error),
}

#[cfg(windows)]
type TextureAllocation = Result<Option<(
    windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    Option<(crate::alias_rt::AliasFootprint, crate::alias_rt::OverflowLease)>,
)>, TextureAllocError>;

#[cfg(windows)]
fn try_host_texture(
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
    reserved: bool,
    alias: Option<(usize, u64)>,
) -> TextureAllocation {
    use windows::Win32::Graphics::Direct3D12::*;
    const PC_FLAGS: u32 = 0xf; // render target, depth, UAV, no shader access
    if desc.dimension == BUFFER {
        return Ok(None);
    }
    let Some(host) = crate::host::host() else { return Ok(None) };
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags &= PC_FLAGS;
    // PC refuses depth targets that are also unordered-access (the console
    // allows both; the title's shadow maps ask for it).
    // The host copy loses the unordered access: shaders write a colour
    // twin instead ([`Twin`]).
    const DEPTH: u32 = 2;
    const UNORDERED: u32 = 4;
    if d.flags & DEPTH != 0 {
        if d.flags & UNORDERED != 0 {
            DEPTH_UNORDERED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        d.flags &= !UNORDERED;
    }
    d.format = pc_format(d.format);
    const TARGET: u32 = 1;
    if d.flags & (TARGET | UNORDERED) != 0 {
        d.format = target_format(d.format);
    }
    const DENY_SHADER_RESOURCE: u32 = 8;
    if d.flags & DENY_SHADER_RESOURCE == 0
        && let Some(&(_, typeless)) = DEPTH_FORMATS.iter().find(|&&(f, _)| f == d.format)
    {
        d.format = typeless;
    }
    // The host has no sRGB unordered access: such textures are typeless,
    // their unordered access views plain UNORM.
    if d.flags & UNORDERED != 0 && SRGB.iter().any(|&(srgb, _)| srgb == d.format) {
        d.format = family(d.format);
    }
    // The clear value names the format too: format, then color or depth
    // and stencil (5 words).
    let clear_value = (!clear.is_null()).then(|| {
        // SAFETY: the title passes a whole clear value.
        let mut value = unsafe { clear.cast::<[u32; 5]>().read_unaligned() };
        value[0] = pc_format(value[0]);
        if d.flags & (TARGET | UNORDERED) != 0 {
            value[0] = target_format(value[0]);
        }
        value
    });
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // A texture the title fills, whose every subresource is uploaded before
    // anything reads it: cut from a block (what the piece held before shows
    // in no texel). A reserved texture must stay whole so `tiles` can map it.
    if !reserved
        && fills(desc)
        && d.sample_count <= 1
        && clear_value.is_none()
        && texture_layout(desc).is_some_and(|t| !t.planes[0].layout.desc.swizzle.xor())
    {
        // SAFETY: the description has the host layout, as below.
        match unsafe {
            crate::pool::texture(
                &host.device,
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32),
            )
        } {
            crate::pool::Pooled::Made(t) => {
                crate::host::name(&t, || {
                    format!("texture {}x{} f{} flags {:#x} (in a block)", d.width, d.height, d.format, d.flags)
                });
                return Ok(Some((t, None)));
            }
            crate::pool::Pooled::Deferred => {
                if !bake_committed_fallback(crate::residency::critical_commit()) {
                    return Err(TextureAllocError::ParkDeferred);
                }
            }
            crate::pool::Pooled::Unpooled => {}
        }
    }
    if fills(desc) && crate::pool::texture_growth_restricted() {
        return Ok(None);
    }
    // Physical-page transient RT/DS/UAV aliasing (`crate::alias_rt`): mirror
    // the title's XMemMapPhysicalPages aliasing onto shared Tier-2 heap tiles.
    if !reserved
        && !fills(desc)
        && let Some((addr, xbox_bytes)) = alias
    {
        let initial_state = D3D12_RESOURCE_STATES(
            crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32,
        );
        // SAFETY: `d` has PC layout matching `D3D12_RESOURCE_DESC`; `clear_value` matches `D3D12_CLEAR_VALUE`.
        let d3d_desc = unsafe { &*(&raw const d).cast::<D3D12_RESOURCE_DESC>() };
        let d3d_clear = clear_value.as_ref().map(|v| {
            // SAFETY: `v` has the same ABI layout as `D3D12_CLEAR_VALUE`.
            unsafe { &*std::ptr::from_ref(v).cast::<D3D12_CLEAR_VALUE>() }
        });
        if let Some((t, fp, overflow)) =
            crate::alias_rt::try_create(host, d3d_desc, initial_state, d3d_clear, addr, xbox_bytes)
        {
            crate::host::name(&t, || {
                format!("aliased RT {}x{} f{} flags {:#x}", d.width, d.height, d.format, d.flags)
            });
            return Ok(Some((t, Some((fp, overflow)))));
        }
    }
    let mut texture: Option<ID3D12Resource> = None;
    let made = if reserved {
        // The card's own layout of 64 KiB tiles, which a reserved texture
        // must have.
        d.layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE.0 as u32;
        // SAFETY: as below; a texture the title fills has no clear value.
        unsafe {
            host.device.CreateReservedResource(
                (&raw const d).cast(),
                D3D12_RESOURCE_STATES(
                    crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32,
                ),
                None,
                &mut texture,
            )
        }
    } else {
        let growth = if fills(desc) { FirstUploadBudget::lock_growth() } else { None };
        if growth.is_some() {
            // SAFETY: the host layout in `d` matches `D3D12_RESOURCE_DESC`.
            let d3d_desc = unsafe { &*(&raw const d).cast::<D3D12_RESOURCE_DESC>() };
            // SAFETY: `host.device` is live and `d3d_desc` is a valid resource description.
            let info = unsafe { host.device.GetResourceAllocationInfo(0, std::slice::from_ref(d3d_desc)) };
            if info.SizeInBytes != u64::MAX && !first_upload_growth_fits(host.video_memory(), info.SizeInBytes) {
                FirstUploadBudget::defer(info.SizeInBytes);
                return Ok(None);
            }
        }
        // Never without zeros: unordered access (`VICTORY_NOT_ZEROED`).
        let level = if fills(desc) {
            1
        } else if desc.flags & UNORDERED == 0 {
            2
        } else {
            0
        };
        // SAFETY: the description has the host layout (checked size, same
        // fields); the out pointer is ours.
        // A texture shaders write that a placed texture in another format
        // may share ([`alias_share`]). Refused for any reason but memory,
        // it is made as before (the view is then copied into, as before).
        let castable = castable_formats(&d).map(|castable| {
            // SAFETY: as below; `clear_value` has the layout of
            // `D3D12_CLEAR_VALUE`.
            unsafe {
                committed_castable(
                    &host.device,
                    &heap,
                    crate::host::fresh(level),
                    &d,
                    clear_value.as_ref(),
                    &castable,
                    &mut texture,
                )
            }
        });
        match castable {
            Some(Ok(())) => Ok(()),
            Some(Err(e)) if e.code() == windows::Win32::Foundation::E_OUTOFMEMORY => Err(e),
            refused => {
                if let Some(Err(e)) = refused {
                    tracing::warn!(error = %e, desc = ?d, "no castable host texture: made as before (VICTORY_ALIAS_SHARE)");
                    texture = None;
                }
                // SAFETY: the description has the host layout (checked size, same
                // fields); the out pointer is ours.
                unsafe {
                    host.device.CreateCommittedResource(
                        &heap,
                        crate::host::fresh(level),
                        (&raw const d).cast(),
                        D3D12_RESOURCE_STATES(
                            crate::host::legal_for(d.flags, crate::host::texture_state(state)) as i32,
                        ),
                        // The same layout: format, then color or depth and stencil.
                        clear_value.as_ref().map(|v| std::ptr::from_ref(v).cast()),
                        &mut texture,
                    )
                }
            }
        }
    };
    if let Err(e) = made {
        tracing::warn!(error = %e, desc = ?d, reserved, "no host texture");
        return Err(TextureAllocError::D3d(e));
    }
    if !reserved
        && let Some(t) = &texture
        && let Err(e) = crate::host::resident_soon(&host.device, t, true)
    {
        tracing::warn!(error = %e, desc = ?d, "a host texture is not resident");
        return Err(TextureAllocError::D3d(e));
    }
    if let Some(t) = &texture {
        crate::host::name(t, || {
            format!("texture {}x{} f{} flags {:#x}", d.width, d.height, d.format, d.flags)
        });
        if !reserved && d.flags & (TARGET | DEPTH | UNORDERED) != 0 {
            crate::host::hot(&host.device, t);
        }
        if !reserved && crate::cardledger::counting() {
            let kind = if d.flags & DEPTH != 0 {
                crate::cardledger::Kind::DepthTarget
            } else if d.flags & TARGET != 0 {
                crate::cardledger::Kind::RenderTarget
            } else if d.flags & UNORDERED != 0 {
                crate::cardledger::Kind::UavTexture
            } else {
                crate::cardledger::Kind::TextureCommitted
            };
            crate::cardledger::made(&host.device, t, kind);
        }
    }
    Ok(texture.map(|t| (t, None)))
}

/// The host copy of title texture `this` if it is made and was made
/// without memory of its own (`crate::tiles`); it is not made here.
#[cfg(windows)]
pub(crate) fn host_tiled(this: This) -> Option<OnDemand> {
    if this.is_null() || !crate::tiles::wanted() {
        return None;
    }
    hosted(this, false).map(|(host, _)| host).filter(|host| host.tiled.is_some()).map(OnDemand)
}

/// The first level a view of title texture `this` may show, if its host
/// copy is made level by level and some level is held and has memory
/// (`crate::tiles::Tiled::first_shown`).
#[cfg(windows)]
pub(crate) fn first_shown(this: This) -> Option<u32> {
    host_tiled(this)?.tiled()?.first_shown()
}

/// A host copy made without memory of its own (`crate::tiles`), as a
/// submission-time step of a list holds it.
#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct OnDemand(std::sync::Arc<HostTexture>);

#[cfg(windows)]
// SAFETY: the host texture is named only in queue calls, which any thread
// may make; what it has been given is behind a lock of its own.
unsafe impl Send for OnDemand {}
#[cfg(windows)]
// SAFETY: as above.
unsafe impl Sync for OnDemand {}

#[cfg(windows)]
impl OnDemand {
    pub(crate) fn tiled(&self) -> Option<&crate::tiles::Tiled> {
        self.0.tiled.as_ref()
    }

    /// [`crate::tiles::Tiled::uploaded`]; `memory`: where the texture's
    /// title memory starts (its slots are made again if the first level
    /// they may show changed).
    /// Held levels get tiles only while the card has room ([`room`]).
    /// Returns whether a level is still without its tiles: the caller
    /// records the upload again later.
    pub(crate) fn uploaded(&self, held: u32, memory: u64) -> bool {
        let Some(tiled) = &self.0.tiled else {
            return false;
        };
        let (changed, waiting) = tiled.uploaded(&self.0.texture, held, room(crate::host::host().and_then(|h| h.video_memory())));
        if changed {
            crate::descriptor::host::levels_changed(memory);
        }
        if waiting {
            crate::tiles::STATS[9].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        waiting
    }

    /// [`crate::tiles::Tiled::card_wrote`]; `memory` as above.
    pub(crate) fn card_wrote(&self, levels: u32, memory: u64) {
        if let Some(tiled) = &self.0.tiled
            && tiled.card_wrote(&self.0.texture, levels)
        {
            crate::descriptor::host::levels_changed(memory);
        }
    }
}

/// A texture's console memory and description; `None` for buffers.
pub(crate) fn texture_memory(this: This) -> Option<(*const u8, ResourceDesc)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    (r.desc.dimension != BUFFER).then(|| (r.data().cast_const(), r.desc))
}

/// Whether resource `this` lies in memory the title mapped itself (made at
/// an address): the only resource memory that can be unmapped while the
/// resource lives. A committed resource's memory and a heap's are ours,
/// allocated and zeroed whole when they were made.
pub(crate) fn at_title_address(this: This) -> bool {
    !this.is_null() && matches!(resource(this).backing, Backing::Address(_))
}

/// A buffer's host memory and size; `None` for textures.
pub(crate) fn buffer_bytes(this: This) -> Option<(*mut u8, u64)> {
    if this.is_null() {
        return None;
    }
    if !plausible_object(this as usize) {
        // Codeberg #120: a copy named a tagged non-object address, and reading it ended the process.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(resource = ?this, "copy names no resource; left out"));
        return None;
    }
    let r = resource(this);
    (r.desc.dimension == BUFFER).then(|| (r.data(), r.desc.width))
}

/// Whether `at` can be a runtime object at all: a user-mode address
/// (canonical, below the 47-bit line) on an 8-byte boundary. Free to check,
/// unlike `is_resource`, which reads the object.
fn plausible_object(at: usize) -> bool {
    at >> 47 == 0 && at.is_multiple_of(align_of::<usize>())
}

// Keep the nonblocking remap guard through detachment, but not through staging cleanup.
#[cfg(windows)]
fn take_if_unmapped<T>(at: usize, len: usize, slot: &mut Option<T>) -> Option<T> {
    if at == 0 || len == 0 || at.checked_add(len).is_none() {
        return None;
    }
    let reading = crate::watch::title_memory_reading_of_now(at, len)?;
    if !crate::texture::wholly_unmapped(at, len, &reading) {
        return None;
    }
    slot.take()
}

impl Resource {
    #[cfg(windows)]
    fn take_unmapped_host(&self, made: &mut Option<Made>) -> Option<Made> {
        let Backing::Address(address) = self.backing else { return None };
        let size = usize::try_from(layout_footprint(&self.desc, &texture_layout(&self.desc)?)?.size).ok()?;
        take_if_unmapped(address as usize, size, made)
    }

    fn data(&self) -> *mut u8 {
        match self.backing {
            Backing::Committed(ref memory) => memory.ptr.as_ptr(),
            // SAFETY: placement checked the range lies inside the heap.
            Backing::Placed { heap, offset } => unsafe {
                (*heap.cast::<Heap>())
                    .memory
                    .ptr
                    .as_ptr()
                    .add(offset as usize)
            },
            Backing::Address(at) => at,
        }
    }
}

fn resource<'a>(this: This) -> &'a Resource {
    // SAFETY: called from resource methods only.
    unsafe { &*this.cast::<Resource>() }
}

// The creation methods' own arguments, passed on.
#[allow(clippy::too_many_arguments)]
fn hand_out_resource(
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    #[cfg(not(windows))]
    let _ = (state, clear);
    let resource = Box::new(Resource {
        object: Object::new(&RESOURCE_FUNCTIONS),
        desc,
        heap,
        heap_flags,
        backing,
        #[cfg(windows)]
        host: Hosted {
            made: std::sync::Mutex::new(None),
            state,
            // SAFETY: the title passes a whole clear value (the format,
            // then color or depth and stencil: 5 words) or null.
            clear: (!clear.is_null()).then(|| unsafe { clear.cast::<[u32; 5]>().read_unaligned() }),
            used: std::sync::atomic::AtomicU64::new(0),
            creation: std::sync::atomic::AtomicU8::new(0),
            gone: std::sync::atomic::AtomicBool::new(false),
            superseded: std::sync::atomic::AtomicBool::new(false),
            superseded_gone: std::sync::atomic::AtomicU64::new(0),
            placed: std::sync::atomic::AtomicBool::new(false),
            wanted: std::sync::atomic::AtomicU32::new(u32::MAX),
            grown: std::sync::atomic::AtomicBool::new(false),
            slot_evicted: std::sync::atomic::AtomicU64::new(0),
            slot_returned: std::sync::atomic::AtomicU64::new(0),
            twin_tried: std::sync::atomic::AtomicBool::new(false),
            held_until: std::sync::atomic::AtomicU64::new(0),
            small: std::sync::atomic::AtomicU32::new(0),
            park: std::sync::atomic::AtomicBool::new(false),
            moved: std::sync::atomic::AtomicBool::new(false),
            shared_alias: std::sync::atomic::AtomicBool::new(false),
        },
    });
    // The host copy waits for the texture's first use ([`Hosted`]).
    #[cfg(windows)]
    if desc.dimension != BUFFER {
        let at = std::ptr::from_ref::<Resource>(&resource) as usize;
        textures().insert(at);
        crate::texback::replaced(resource.data() as usize);
        if !fills(&desc) {
            TARGET_TEXTURES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            TARGETS_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(resource.data() as u64, at);
        }
        if !lazy() {
            let _ = hosted(at as This, true);
        }
    }
    #[cfg(windows)]
    if desc.dimension == BUFFER {
        let at = std::ptr::from_ref::<Resource>(&resource) as usize;
        crate::shadow::register(at, resource.data() as u64, desc.width);
    }
    object::hand_out(RESOURCE, resource, iid, &RESOURCE_IIDS, out)
}

#[cfg(windows)]
impl Drop for Resource {
    fn drop(&mut self) {
        // Forget descriptors first so no concurrent `VIEWS.read()` lookup can
        // observe this resource once drop has begun; any reader that pinned it
        // beforehand prevented `Resource::drop` from running until release.
        let address = std::ptr::from_ref::<Resource>(self) as usize;
        crate::descriptor::forget(address);
        // Out of the table of textures next: the sweep looks at the ones
        // in it, under its lock.
        if self.desc.dimension != BUFFER {
            crate::texback::released(address);
            textures().remove(&address);
            if !fills(&self.desc) {
                TARGET_TEXTURES[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut targets = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner());
                let at = self.data() as u64;
                if targets.get(&at) == Some(&address) {
                    targets.remove(&at);
                }
            }
        }
        let made = self
            .host
            .made
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        #[cfg(feature = "diagnostics")]
        if made
            .as_ref()
            .is_some_and(|(h, _)| std::sync::Arc::strong_count(h) > 1)
        {
            // Before lists held their textures, this freed a texture that
            // lists not yet run still named (a GPU page fault).
            static OUTLIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = OUTLIVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!(
                    n,
                    desc = ?self.desc,
                    "a title texture was released while a list not yet reset names its host copy"
                );
            }
        }
        // A running submission may still read the host copy (and a depth
        // texture's colour twin).
        if let Some((host, twin)) = made {
            crate::host::retire(host);
            if let Some(twin) = twin {
                crate::host::retire(twin);
            }
        }
        crate::texture::forget(address);
        if self.desc.dimension == BUFFER {
            crate::shadow::unregister(address, self.data() as u64);
        }
    }
}

#[cfg(not(windows))]
impl Drop for Resource {
    fn drop(&mut self) {
        crate::descriptor::forget(std::ptr::from_ref::<Resource>(self) as usize);
    }
}

pub(crate) extern "system" fn create_committed(
    _: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes both descriptions (null is tolerated).
    let (Some(&heap), Some(&desc)) = (unsafe { (heap.as_ref(), desc.as_ref()) }) else {
        return E_INVALIDARG;
    };
    let Some(info) = footprint(&desc) else {
        tracing::warn!(?desc, "no size for this resource");
        return E_INVALIDARG;
    };
    tracing::debug!(
        dimension = desc.dimension,
        size = info.size,
        heap = heap.kind,
        "committed resource"
    );
    let memory = match Memory::for_resource(info, heap.kind) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    hand_out_resource(
        desc,
        heap,
        heap_flags,
        Backing::Committed(memory),
        state,
        clear,
        iid,
        out,
    )
}

/// Device method 0x3f8, inferred from the title's calls
/// (title+0x193e1b4: its back buffers, heap flag "allow display"): the
/// committed resource creation of the enhanced-barrier interfaces,
/// `(heap, heap flags, desc1, initial layout, clear value, protected
/// session, castable format count, castable formats, iid, out)`. The host
/// copy starts in the common state, as layouts are not tracked.
#[allow(clippy::too_many_arguments)] // the method's own arguments
pub(crate) extern "system" fn create_committed3(
    this: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    _layout: u32,
    clear: *const c_void,
    _protected: This,
    _castable_count: u32,
    _castable: *const u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    const COMMON: u32 = 0;
    create_committed(this, heap, heap_flags, desc, COMMON, clear, iid, out)
}

/// Keep the records of live registrations. Issued handles stay retired so a
/// late unregister cannot remove a newer pool at the same address.
struct PagePools {
    last_handle: usize,
    live: BTreeMap<usize, (u64, u32)>,
}

static PAGE_POOLS: std::sync::Mutex<PagePools> = std::sync::Mutex::new(PagePools {
    last_handle: 0,
    live: BTreeMap::new(),
});

fn page_pools() -> std::sync::MutexGuard<'static, PagePools> {
    PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method 0x250: `(address, page count, handle out)`.
pub(crate) extern "system" fn register_page_pool(
    _: This,
    address: u64,
    pages: u32,
    out: *mut usize,
) -> HRESULT {
    if out.is_null() || pages == 0 || !address.is_multiple_of(KIB_64) {
        return E_INVALIDARG;
    }
    tracing::debug!(address = format_args!("{address:#x}"), pages, "page pool");
    let mut pools = page_pools();
    let Some(handle) = pools.last_handle.checked_add(1) else {
        return E_OUTOFMEMORY;
    };
    pools.live.insert(handle, (address, pages));
    pools.last_handle = handle;
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(handle) };
    S_OK
}

/// Device method 0x258.
pub(crate) extern "system" fn unregister_page_pool(_: This, handle: usize) -> HRESULT {
    if page_pools().live.remove(&handle).is_some() {
        S_OK
    } else {
        E_INVALIDARG
    }
}

/// Device method 0x428, one of the `ID3D12Device9` to `ID3D12Device11`
/// additions. From the title's call: a resource at a virtual
/// address the title mapped itself, `(address, desc1, initial barrier
/// layout, clear value, iid, out)`, as `CreatePlacedResourceX` with
/// enhanced barriers. GPU addresses are CPU addresses, so the resource is
/// a view of that memory. `D3D12_RESOURCE_DESC1` starts like the plain
/// description; its sampler feedback region is not needed.
pub(crate) extern "system" fn create_at_address(
    _: This,
    address: u64,
    desc: *const ResourceDesc,
    layout: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if address == 0 {
        return E_INVALIDARG;
    }
    tracing::debug!(
        address = format_args!("{address:#x}"),
        dimension = desc.dimension,
        width = desc.width,
        layout,
        "resource at an address"
    );
    const COMMON: u32 = 0;
    const DEFAULT: HeapProperties = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 1,
        visible_nodes: 1,
    };
    hand_out_resource(
        desc,
        DEFAULT,
        0,
        Backing::Address(address as *mut u8),
        COMMON,
        clear,
        iid,
        out,
    )
}

/// Textures the title placed in its own memory and views without a
/// resource object (device 0x230, the title's streamed and
/// interface textures), by address and description: a resource at that
/// address, made the first time a draw reads one.
/// The resource is kept for the run (views and lists name its address);
/// its host texture is let go when nothing names it any more
/// ([`let_go_idle`]) and made again on the next use.
#[cfg(windows)]
static PLACED_TEXTURES: std::sync::Mutex<std::collections::BTreeMap<(u64, [u32; 14]), usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The placed textures asked for with filler words set, as asked
/// (address and description): for [`PLACED_TWINS`]. Diagnostics builds
/// only: nothing outside `copystat` (itself diagnostics-only) consumes
/// [`placed_filler_twins`], so a build without that feature carries
/// neither this set nor its own mutex, nor the per-call tracking in
/// [`texture_at`] that would otherwise take it on every placed-texture
/// lookup, hit or not.
#[cfg(all(windows, feature = "diagnostics"))]
static PLACED_RAW: std::sync::Mutex<std::collections::BTreeSet<(u64, [u32; 14])>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Placed textures asked for a second time with other filler words in
/// their description: each was a second resource and host copy before the
/// filler was left out of the key ([`texture_at`]). Diagnostics builds
/// only; see [`PLACED_RAW`].
#[cfg(all(windows, feature = "diagnostics"))]
static PLACED_TWINS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// See [`PLACED_TWINS`].
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn placed_filler_twins() -> u64 {
    PLACED_TWINS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Width, height and format of texture `this` (`None` for a buffer), for
/// `crate::texback`'s kinds.
#[cfg(windows)]
pub(crate) fn texture_kind(this: This) -> Option<(u64, u32, u32)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    const TEXTURE_2D: u32 = 3;
    (r.desc.dimension == TEXTURE_2D && r.desc.sample_count <= 1)
        .then_some((r.desc.width, r.desc.height, r.desc.format))
}

/// Texture `this`'s console layout (one plane), where it lies in title
/// memory and the bytes that layout takes, for `crate::texback`; `None` for
/// a buffer or a texture with planes. A texture in an XOR mode at a block
/// boundary (as the ocean's height map in `SW_64KB_R_X`) is addressed with
/// the console's pipes and packers
/// ([`victory_formats::texture::Layout::configure_xor`]).
#[cfg(windows)]
pub(crate) fn title_texture(this: This) -> Option<(victory_formats::texture::Layout, usize, usize)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    let t = texture_layout(&r.desc)?;
    let [mut plane]: [_; 1] = t.planes.try_into().ok()?;
    let at = r.data() as usize;
    // The XOR modes' addresses assume a block-aligned start.
    if at.is_multiple_of(plane.layout.alignment as usize) {
        plane.layout.configure_xor(crate::console::current().pipes());
    }
    Some((plane.layout, at, t.size as usize))
}

/// The bytes of title memory a texture with the resource description
/// `desc` (as words) takes where the title placed it; `None` for a buffer
/// and for a description without a size.
#[cfg(windows)]
pub(crate) fn placed_bytes(desc: &[u32; 14]) -> Option<u64> {
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    if d.dimension == BUFFER {
        return None;
    }
    footprint(&d).map(|f| f.size)
}

/// The bytes of title memory a texture resource takes; `None` for a buffer,
/// a null handle, or a description without a size.
#[cfg(windows)]
pub(crate) fn texture_bytes(this: This) -> Option<u64> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    if r.desc.dimension == BUFFER {
        return None;
    }
    footprint(&r.desc).map(|f| f.size)
}

/// Whether `this` is a non-null canonical runtime pointer safe to inspect as a
/// [`Resource`] (in tests, also verified via [`is_resource`] so synthetic
/// handles like `0x1234` or `0x1_0000` return `false` cleanly).
#[cfg(windows)]
fn valid_resource_ptr(this: This) -> bool {
    let addr = this as usize;
    if addr < 0x1_0000 || !plausible_object(addr) {
        return false;
    }
    #[cfg(test)]
    if !is_resource(this) {
        return false;
    }
    true
}

/// Default SRV `(view_dimension, format)` inherited from a texture [`Resource`]
/// when the title creates a shader resource view with `pDesc == NULL` or
/// `Format == DXGI_FORMAT_UNKNOWN (0)`. Returns `None` for buffers or invalid handles.
#[cfg(windows)]
pub(crate) fn texture_view_defaults(this: This) -> Option<(u32, u32)> {
    if !valid_resource_ptr(this) {
        return None;
    }
    let r = resource(this);
    let srv_dim = match r.desc.dimension {
        2 => if r.desc.depth_or_array_size > 1 { 3 } else { 2 },
        3 if r.desc.sample_count > 1 => if r.desc.depth_or_array_size > 1 { 7 } else { 6 },
        3 => if r.desc.depth_or_array_size > 1 { 5 } else { 4 },
        4 => 8,
        _ => return None,
    };
    Some((srv_dim, r.desc.format))
}

/// Relationship between two distinct title-filled texture objects (`a != b`):
/// `Some((true, fmt_a, fmt_b))` when both share the exact same [`ResourceDesc`]
/// layout (`Kin::Moved`), `Some((false, fmt_a, fmt_b))` when both share the
/// same dimension, sample count and aspect ratio (`Kin::Sized`), else `None`.
#[cfg(windows)]
pub(crate) fn object_texture_kin(a: This, b: This) -> Option<(bool, u32, u32)> {
    if a == b || !valid_resource_ptr(a) || !valid_resource_ptr(b) {
        return None;
    }
    let (ra, rb) = (resource(a), resource(b));
    let (da, db) = (&ra.desc, &rb.desc);
    if da.dimension == BUFFER || db.dimension == BUFFER || !fills(da) || !fills(db) {
        return None;
    }
    let exact = (
        da.dimension,
        da.width,
        da.height,
        da.depth_or_array_size,
        da.mip_levels,
        da.format,
        da.sample_count,
        da.sample_quality,
        da.layout,
        da.flags,
    ) == (
        db.dimension,
        db.width,
        db.height,
        db.depth_or_array_size,
        db.mip_levels,
        db.format,
        db.sample_count,
        db.sample_quality,
        db.layout,
        db.flags,
    );
    if exact {
        return Some((true, da.format, db.format));
    }
    let same_aspect = da.dimension == db.dimension
        && da.sample_count == db.sample_count
        && da.width.saturating_mul(u64::from(db.height)) == db.width.saturating_mul(u64::from(da.height));
    same_aspect.then_some((false, da.format, db.format))
}

/// Shared title-memory prefix `(addr_a, addr_b, common_bytes)` for two
/// title-filled texture objects of identical [`ResourceDesc`] layout viewed from
/// `first_a` and `first_b`.
#[cfg(windows)]
pub(crate) fn moved_object_span(a: This, first_a: u32, b: This, first_b: u32) -> Option<(u64, u64, u64)> {
    if !valid_resource_ptr(a) || !valid_resource_ptr(b) {
        return None;
    }
    let (ra, rb) = (resource(a), resource(b));
    if ra.desc.dimension == BUFFER || !fills(&ra.desc) || !fills(&rb.desc) {
        return None;
    }
    let (addr_a, addr_b) = (ra.data() as u64, rb.data() as u64);
    if addr_a == 0 || addr_b == 0 {
        return None;
    }
    let common_first = first_a.max(first_b);
    let t = texture_layout(&ra.desc)?;
    let bytes = if common_first == 0 || !held_only() || t.planes.len() != 1 {
        t.size
    } else {
        let layout = &t.planes[0].layout;
        layout.bytes_from(read_from(layout, common_first)).min(t.size)
    };
    (bytes > 0).then_some((addr_a, addr_b, bytes))
}

/// The resource [`texture_at`] made for a texture placed at `address` with
/// the description `desc`, if it has made one: never made here (for the
/// frame listing and `moved_whole` unmapped-source checks, which must not count as a use).
#[cfg(windows)]
pub(crate) fn texture_at_made(address: u64, desc: &[u32; 14]) -> Option<This> {
    let mut key = *desc;
    key[1] = 0;
    key[13] = 0;
    let map = PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    let found = map.get(&(address, key)).or_else(|| map.get(&(address, *desc)))?;
    Some(*found as This)
}

/// From which level on the title texture's host copy was filled, and from
/// which bytes.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn texture_held(resource: This) -> Option<(u32, crate::texture::Digest)> {
    *made_copy(resource)?.holds.lock().unwrap_or_else(|e| e.into_inner())
}

/// Byte length hashed into `resource`'s [`HostTexture::holds`] and its digest,
/// so [`crate::descriptor::host`] can verify a moved/mip-upgraded texture even
/// after the streamer unmapped the old virtual address.
#[cfg(windows)]
pub(crate) fn texture_held_span(this: This) -> Option<(u64, crate::texture::Digest)> {
    if !valid_resource_ptr(this) {
        return None;
    }
    let (from, held) = (*made_copy(this)?.holds.lock().unwrap_or_else(|e| e.into_inner()))?;
    let r = resource(this);
    let t = texture_layout(&r.desc)?;
    let bytes = if t.planes.len() == 1 {
        t.planes[0].layout.bytes_from(from)
    } else {
        t.size
    };
    Some((bytes, held))
}

/// Whether views placed over a title texture the host copied into read
/// that texture, and copies into it reach the views placed there before
/// (`VICTORY_PLACED_COPIED=0`: no, as before). Ported from ScarlettPort.
#[cfg(windows)]
pub(crate) fn placed_copied() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PLACED_COPIED").is_none_or(|v| v != "0"))
}

/// The subresource of a host copy that holds title subresource `sub` of a
/// texture of `levels` levels a slice, when the copy begins at title level
/// `base` ([`HostTexture::base`]: held levels) and holds
/// `host_levels` levels a slice: level − base of the same array and plane
/// slice. `None`
/// where the copy does not hold that level (below its base, or past its
/// last level).
pub(crate) fn host_subresource(sub: u32, levels: u32, base: u32, host_levels: u32) -> Option<u32> {
    let (levels, host_levels) = (levels.max(1), host_levels.max(1));
    let (level, slice_and_plane) = (sub % levels, sub / levels);
    let held = level.checked_sub(base)?;
    (held < host_levels).then_some(held + slice_and_plane * host_levels)
}

/// Maps a title texture subresource (`ALL_SUBRESOURCES` or per-mip/slice) onto
/// the active host texture's subresource space when `copy.base > 0` (`make_small`,
/// `held_only`, or `VICTORY_DEMOTE=1`). Returns `None` if the title mip lies
/// below `copy.base` and does not exist on the host texture.
#[cfg(windows)]
pub(crate) fn translate_host_subresource(
    this: This,
    sub: u32,
    texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
) -> Option<u32> {
    use windows::core::Interface;
    if sub == u32::MAX {
        return Some(u32::MAX);
    }
    let Some(copy) = made_copy(this) else {
        return Some(sub);
    };
    if copy.texture.as_raw() != texture.as_raw() || copy.base == 0 {
        return Some(sub);
    }
    let levels = u32::from(resource(this).desc.mip_levels).max(1);
    // SAFETY: live D3D12 texture resource.
    let host_levels = u32::from(unsafe { texture.GetDesc() }.MipLevels).max(1);
    host_subresource(sub, levels, copy.base, host_levels)
}

/// Whether level `host_level` of a host texture of `host` (width, height)
/// is as large as level `level` of a title texture of `title`: a copy the
/// title made into that level then fits it as it fits the title's.
pub(crate) fn same_extent(title: (u64, u32), level: u32, host: (u64, u32), host_level: u32) -> bool {
    let side = |v: u64, l: u32| (v >> l.min(63)).max(1);
    side(title.0, level) == side(host.0, host_level)
        && side(u64::from(title.1), level) == side(u64::from(host.1), host_level)
}

/// The host copy of title texture `this` (made now if need be) and its
/// subresource that holds the title's subresource `sub`
/// ([`host_subresource`]), when that subresource is as large as the
/// title's ([`same_extent`]). `None`: no copy, or the copy does not hold
/// that level (a copy made into it would be one D3D12 refuses: the list
/// does not close, 0x80070057). Title level L of a copy that begins at
/// level B is its level L − B, not L.
#[cfg(windows)]
pub(crate) fn host_target<'a>(this: This, sub: u32) -> Option<(&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource, u32)> {
    use windows::core::Interface;
    let texture = host_resource(this)?;
    let copy = made_copy(this)?;
    // (Replaced between the two: asked again at the next copy.)
    if copy.texture.as_raw() != texture.as_raw() {
        return None;
    }
    let r = resource(this);
    let levels = u32::from(r.desc.mip_levels).max(1);
    // SAFETY: a live texture.
    let d = unsafe { texture.GetDesc() };
    let host_levels = u32::from(d.MipLevels).max(1);
    let slices = if d.Dimension == windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(d.DepthOrArraySize).max(1)
    };
    let planes = crate::device::planes(d.Format.0 as u32)?;
    let host_sub = host_subresource(sub, levels, copy.base, host_levels)?;
    // Each plane contains every array slice (or one slice for a 3D texture).
    (host_sub / host_levels < slices * planes
        && same_extent((r.desc.width, r.desc.height), sub % levels, (d.Width, d.Height), host_sub % host_levels))
    .then_some((texture, host_sub))
}

/// Copies into views placed over a texture the host copied into
/// ([`placed_twins`]) left out because the view's host copy does not hold
/// the level (it begins at a later one) or is laid out otherwise: since
/// the start.
pub(crate) static TWIN_COPIES_LEFT_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Notes one [`TWIN_COPIES_LEFT_OUT`], said for the first few.
#[cfg(windows)]
pub(crate) fn twin_copy_left_out(twin: This, sub: u32, why: &str) {
    let n = TWIN_COPIES_LEFT_OUT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n <= 16 || n.is_multiple_of(1024) {
        let base = made_copy(twin).map(|c| c.base);
        tracing::info!(
            twin = ?twin,
            subresource = sub,
            base = ?base,
            left_out = n,
            why,
            "a copy into a view placed over a texture the host copied into is left out: its host copy does not hold that level as the title's"
        );
    }
}

/// The resources [`texture_at`] made for views placed where title texture
/// `this` lies, before the host copied into `this`, laid out alike: the same
/// width, height and layers, the same bytes per element or block, and no
/// more levels than `this` (each with its levels). They were filled from
/// title memory, and a copy into `this` is made into them too, level by
/// level. The title copies compressed blocks through a texture of another
/// block format (a BC3 texture of 11 levels the make-up is copied into, a
/// BC7 view of 9 levels over the same memory that the face samples): on the
/// console those are the same bytes.
#[cfg(windows)]
pub(crate) fn placed_twins(this: This) -> Vec<(This, u32)> {
    if this.is_null() || !placed_copied() {
        return Vec::new();
    }
    let Some((at, d)) = texture_memory(this) else {
        return Vec::new();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&d).cast::<[u32; 14]>().read_unaligned() };
    let address = at as u64;
    let block = |f: u32| element(pc_format(f));
    let map = PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    map.range((address, [0; 14])..=(address, [u32::MAX; 14]))
        .filter(|&((_, k), &r)| {
            r != this as usize
                && (k[4], k[5], k[6]) == (words[4], words[5], words[6])
                && k[7] & 0xFFFF == words[7] & 0xFFFF
                && (1..=words[7] >> 16).contains(&(k[7] >> 16))
                && block(k[8]).is_some()
                && block(k[8]) == block(words[8])
        })
        .map(|((_, k), &r)| (r as This, k[7] >> 16))
        .collect()
}

/// The resource for a texture placed at `address` with the resource
/// description `desc` (as words), made on first use.
#[cfg(windows)]
pub(crate) fn texture_at(address: u64, desc: &[u32; 14]) -> Option<This> {
    texture_at_with(address, desc, true)
}

/// Resolve the same resource as `texture_at`, optionally without making a
/// new title resource. A descriptor can probe for reuse at the VRAM limit.
#[cfg(windows)]
pub(crate) fn texture_at_with(address: u64, desc: &[u32; 14], create: bool) -> Option<This> {
    // Words 1 and 13 of the description are the filler of its layout
    // (after the dimension, and at the end): the title leaves there what
    // its stack held, and two views of one texture that differed only in
    // them each got a resource and a host copy of their own, on a card
    // that fills at world entry. They are not part of what a texture is.
    // `VICTORY_PLACED_FILLER=1`: kept in the key, as before.
    static KEPT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Only the diagnostics-only filler-twins tracking below reads `raw`;
    // the functional cache key is `key` alone.
    #[cfg(feature = "diagnostics")]
    let raw = *desc;
    let mut key = *desc;
    if !*KEPT.get_or_init(|| std::env::var_os("VICTORY_PLACED_FILLER").is_some_and(|v| v == "1")) {
        key[1] = 0;
        key[13] = 0;
    }
    let desc = &key;
    // A title texture at that address that the host copied into, laid out
    // alike, is what the view reads: on the console the copy wrote this very
    // memory. A resource of our own for the view was filled from title
    // memory, which the copy never reached (`VICTORY_PLACED_COPIED=0`: as
    // before). The decoration bake copies a character's make-up, stubble and
    // beard into a new 256x256 BC7 texture, and the face samples it through
    // such a view: the face showed zeros (no beard, no make-up) or another
    // texture's bytes, a different face in every launch (ScarlettPort,
    // 2026-11-27; VIctory-NVIDIA, the boat man's beard, 2026-11-28).
    if placed_copied()
        && let Some(written) = crate::texture::host_written_like(address, desc)
    {
        return Some(written);
    }
    let mut map = PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    // How many resources the filler alone would have added (a count for
    // the log: `placed_filler_twins`). Diagnostics builds only: without
    // that feature this whole block -- its mutex, its set, and its O(seen
    // so far at this address) scan on every new raw description -- does
    // not exist, not just "does nothing"; see `PLACED_RAW`.
    #[cfg(feature = "diagnostics")]
    if create && raw != key {
        let mut seen = PLACED_RAW.lock().unwrap_or_else(|e| e.into_inner());
        if seen.insert((address, raw)) {
            let others = seen.range((address, [0; 14])..=(address, [u32::MAX; 14])).filter(|(_, r)| {
                let mut blank = *r;
                blank[1] = 0;
                blank[13] = 0;
                blank == key
            });
            if others.count() > 1 {
                PLACED_TWINS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    if let Some(&r) = map.get(&(address, *desc)) {
        if create
            && superseded_on()
            && resource(r as This).host.superseded.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            supersede_at(&map, address, desc, r);
        }
        return Some(r as This);
    }
    if !create {
        return None;
    }
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    if d.dimension == BUFFER {
        return None;
    }
    let mut out = std::ptr::null();
    let made = create_at_address(
        std::ptr::null(),
        address,
        &d,
        0,
        std::ptr::null(),
        &RESOURCE_IIDS[0],
        &mut out,
    );
    if made != S_OK {
        return None;
    }
    resource(out)
        .host
        .placed
        .store(true, std::sync::atomic::Ordering::Release);
    map.insert((address, *desc), out as usize);
    if superseded_on() {
        supersede_at(&map, address, desc, out as usize);
    }
    tracing::debug!(
        address = format_args!("{address:#x}"),
        width = d.width,
        height = d.height,
        depth_or_array = d.depth_or_array_size,
        mips = d.mip_levels,
        format = d.format,
        flags = format_args!("{:#x}", d.flags),
        layout = format_args!("{:#x}", d.layout),
        "placed texture from a view"
    );
    // (The table's lock goes before anything below takes it again.)
    drop(map);
    // Over a texture the host copied into, of another block format: its
    // levels from that texture, not from title memory.
    if placed_copied()
        && let Some(source) = crate::texture::host_written_block_like(address, desc)
    {
        crate::texture::seed_later(out as This, source);
    }
    crate::texture::placed_in_host_written(address, desc);
    placed_inside_target(address, out);
    Some(out)
}

pub(crate) extern "system" fn create_placed(
    _: This,
    heap: This,
    offset: u64,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if heap.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our heaps.
    let h = unsafe { &*heap.cast::<Heap>() };
    let fits = footprint(&desc).is_some_and(|info| {
        offset.is_multiple_of(info.alignment)
            && offset
                .checked_add(info.size)
                .is_some_and(|end| end <= h.desc.size)
    });
    if !fits {
        tracing::warn!(
            ?desc,
            offset,
            heap = h.desc.size,
            "placed resource does not fit"
        );
        return E_INVALIDARG;
    }
    object::add_ref(heap);
    let backing = Backing::Placed { heap, offset };
    hand_out_resource(
        desc,
        h.desc.properties,
        h.desc.flags,
        backing,
        state,
        clear,
        iid,
        out,
    )
}

extern "system" fn resource_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        RESOURCE,
        iid,
        object::is(iid, &RESOURCE_IIDS).then_some(this),
        out,
    )
}
pub(crate) extern "system" fn resource_release(this: This) -> u32 {
    object::release_boxed::<Resource>(this)
}
/// Memory is always mapped (subresources are not told apart yet); a null
/// `out` only asks for residency.
extern "system" fn map(this: This, _sub: u32, _read: *const c_void, out: *mut *mut u8) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(resource(this).data()) };
    }
    S_OK
}
extern "system" fn unmap(_: This, _sub: u32, _written: *const c_void) {}
extern "system" fn resource_desc(this: This, out: *mut ResourceDesc) -> *mut ResourceDesc {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(resource(this).desc) };
    }
    out
}
/// Device method `GetCustomHeapProperties`, returning its struct through a
/// hidden first argument: what a standard heap type is as a custom heap.
/// Memory is unified and cache-coherent (as the architecture query says),
/// so every type is in pool L0, default heaps are not CPU-visible and the
/// others are write-back.
pub(crate) extern "system" fn custom_heap_properties(
    out: *mut HeapProperties,
    _: This,
    nodes: u32,
    kind: u32,
) -> *mut HeapProperties {
    const CUSTOM: u32 = 4;
    const NOT_AVAILABLE: u32 = 1;
    const WRITE_BACK: u32 = 3;
    const L0: u32 = 1;
    let nodes = nodes.max(1);
    let cpu_pages = match kind {
        1 => NOT_AVAILABLE,
        2 | 3 => WRITE_BACK,
        _ => 0,
    };
    let properties = HeapProperties {
        kind: CUSTOM,
        cpu_pages,
        pool: if cpu_pages == 0 { 0 } else { L0 },
        creation_nodes: nodes,
        visible_nodes: nodes,
    };
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for the result.
        unsafe { out.write(properties) };
    }
    out
}

extern "system" fn gpu_address(this: This) -> u64 {
    let r = resource(this);
    let at = r.data() as u64;
    // The console's GPU addresses fit in 40 bits; its ray-tracing builder
    // refuses others (diagnostics: which memory breaks that).
    #[cfg(feature = "diagnostics")]
    if at >> 40 != 0 {
        static ONCE: [std::sync::Once; 2] = [std::sync::Once::new(), std::sync::Once::new()];
        let backing = match r.backing {
            Backing::Committed(ref m) => format!("committed, attributes {:?}", m.attributes),
            Backing::Placed { offset, .. } => format!("placed in a heap at {offset:#x}"),
            Backing::Address(_) => "at a title address".into(),
        };
        ONCE[usize::from(r.desc.dimension == BUFFER)].call_once(|| {
            tracing::warn!(address = format_args!("{at:#x}"), backing, desc = ?r.desc, "a GPU address above 40 bits")
        });
    }
    at
}
extern "system" fn heap_properties(
    this: This,
    properties: *mut HeapProperties,
    flags: *mut u32,
) -> HRESULT {
    let r = resource(this);
    // SAFETY: either pointer may be null; otherwise the title passes room.
    unsafe {
        if let Some(p) = properties.as_mut() {
            *p = r.heap;
        }
        if let Some(f) = flags.as_mut() {
            *f = r.heap_flags;
        }
    }
    S_OK
}

/// IUnknown 3, object 4, device child 1, heap 1.
static HEAP_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<HEAP, 24>());
    f[0] = heap_query as *const ();
    f[2] = heap_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = heap_desc as *const (); // 0x40
    Table(f)
};
const _: () = assert!(object::slots(&HEAP_FUNCTIONS) >= object::console_slots::HEAP);

/// IUnknown 3, object 4, device child 1, resource 10 (7 as on PC, then 3
/// console ones).
static RESOURCE_FUNCTIONS: Table<32> = {
    let mut f = object::d3d12_object(object::missing_table::<RESOURCE, 32>());
    f[0] = resource_query as *const ();
    f[2] = resource_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = map as *const (); // 0x40
    f[9] = unmap as *const (); // 0x48
    f[10] = resource_desc as *const (); // 0x50
    f[11] = gpu_address as *const (); // 0x58
    f[14] = heap_properties as *const (); // 0x70
    Table(f)
};
const _: () = assert!(object::slots(&RESOURCE_FUNCTIONS) >= object::console_slots::RESOURCE);

#[cfg(test)]
pub(crate) fn test_buffer(width: u64) -> This {
    let heap = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };
    let desc = ResourceDesc {
        dimension: BUFFER,
        alignment: 0,
        width,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 0,
        sample_count: 1,
        sample_quality: 0,
        layout: 1,
        flags: 0,
    };
    let mut out = std::ptr::null();
    let hr = create_committed(
        std::ptr::null(),
        &heap,
        0,
        &desc,
        0,
        std::ptr::null(),
        &RESOURCE_IIDS[0],
        &mut out,
    );
    assert_eq!(hr, S_OK);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[test]
    fn unregistering_page_pools_reclaims_their_records() {
        let device = crate::device::device();
        let register = slot::<extern "system" fn(This, u64, u32, *mut usize) -> HRESULT>(device, 0x250);
        let unregister = slot::<extern "system" fn(This, usize) -> HRESULT>(device, 0x258);
        let before = page_pools().live.len();
        let backing = Memory::zeroed(2 * KIB_64, KIB_64).unwrap();
        let base = backing.address();
        let mut keep = 0;
        assert_eq!(register(device, base, 1, &mut keep), S_OK);
        let mut previous = 0;
        for _ in 0..4096 {
            let mut handle = 0;
            assert_eq!(register(device, base + KIB_64, 1, &mut handle), S_OK);
            assert_ne!(handle, keep);
            assert_eq!(unregister(device, previous), E_INVALIDARG);
            assert_eq!(unregister(device, handle), S_OK);
            previous = handle;
        }
        assert_eq!(unregister(device, keep), S_OK);
        assert_eq!(page_pools().live.len(), before);
    }

    // Slot eviction's tests: memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
    // GPL-3.0).

    /// The slot eviction line says nothing while nothing happened, and what
    /// was let go, made again and given up when something did (#955).
    #[test]
    #[cfg(windows)]
    fn the_slot_eviction_line_tells_what_eviction_did() {
        let mut last = [0; 8];
        let cumulative = [3, 12_000_000, 7, 2, 1, 50, 1, 0];
        assert_eq!(eviction_delta(&mut last, cumulative), cumulative);
        assert_eq!(eviction_delta(&mut last, cumulative), [0; 8]);
        assert_eq!(last, cumulative);
        assert_eq!(slot_evict_text([0; 8], [1, 5, 2, 40]), None);
        // 50 tenths of a second away for the two made again.
        let text = slot_evict_text([3, 12_000_000, 7, 2, 1, 50, 1, 0], [1, 5, 2, 40]).unwrap();
        for part in [
            "3 host copies",
            "(12.0 MB)",
            "7 slots put back",
            "2 let go before and made again",
            "1 of them within 2 s",
            "away 2.5 s",
            "1 given up",
            "Evicting: yes",
            "40 idle-looking",
            "5 kept",
            "2 not to be taken",
        ] {
            assert!(text.contains(part), "{part:?} in {text:?}");
        }
        // Only made again, nothing let go this time: still told.
        assert!(slot_evict_text([0, 0, 0, 1, 0, 30, 0, 0], [0, 0, 0, 0]).is_some_and(|t| t.contains("Evicting: no")));
    }

    #[cfg(windows)]
    #[test]
    fn idle_detach_keeps_a_mapped_middle_page() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE,
            PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        const PAGE: usize = 4096;
        // SAFETY: only operate on our own three-page test reservation.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_NOACCESS);
            assert!(!base.is_null());
            let middle = base.byte_add(PAGE);
            assert_eq!(VirtualAlloc(middle, PAGE, MEM_COMMIT, PAGE_READWRITE), middle);
            let mut owner = Some(7);
            assert_eq!(take_if_unmapped(base as usize, 3 * PAGE, &mut owner), None);
            assert_eq!(owner, Some(7));
            assert_ne!(VirtualFree(middle, PAGE, MEM_DECOMMIT), 0);
            assert_eq!(take_if_unmapped(base as usize, 3 * PAGE, &mut owner), Some(7));
            assert_eq!(owner, None);
            assert_ne!(VirtualFree(base, 0, MEM_RELEASE), 0);
        }
    }

    /// The look aside walks the table a part at a time: every entry once,
    /// in order, whatever the part's size, and an empty table in one part.
    #[test]
    fn the_table_is_walked_in_parts_every_entry_once() {
        let all: std::collections::BTreeSet<usize> = (0..10_000).map(|i| 0x1000 + i * 0x40).collect();
        for most in [1, 7, 4096, 10_000, 20_000] {
            let (mut seen, mut from, mut parts) = (Vec::new(), 0usize, 0);
            loop {
                let (part, next) = super::table_part(&all, from, most);
                assert!(part.len() <= most);
                seen.extend(part);
                parts += 1;
                match next {
                    Some(next) => from = next,
                    None => break,
                }
            }
            assert_eq!(seen, all.iter().copied().collect::<Vec<_>>(), "parts of {most}");
            assert!(parts <= all.len() / most + 1);
        }
        let (part, next) = super::table_part(&std::collections::BTreeSet::new(), 0, 16);
        assert!(part.is_empty() && next.is_none());
        // The highest address ends the walk.
        let top: std::collections::BTreeSet<usize> = [usize::MAX].into();
        assert_eq!(super::table_part(&top, 0, 1), (vec![usize::MAX], None));
    }

    /// A choice made aside is carried out only for textures still in the
    /// table: one freed since is kept (counted), never read.
    #[cfg(windows)]
    #[test]
    fn a_texture_freed_since_the_look_aside_is_left_alone() {
        use std::sync::atomic::Ordering::Relaxed;
        let job = super::SlotJob {
            need: 1 << 20,
            evict_idle_ms: 5000,
            frames: 4,
            frame: 100,
            cutoff: 50,
            cold_cutoff: None,
            protect_ms: super::PROTECT_MS,
            flush: 0,
            park_only: false,
            park_blocked: false,
        };
        let kept = super::SLOT_ASIDE[4].load(Relaxed);
        let gone = super::SLOT_ASIDE[3].load(Relaxed);
        // (An address no resource has: it must not be read.)
        let slot = crate::descriptor::EvictionSlot { heap: 0x30, heap_id: 1, index: 1, indexed: false, key: 1 };
        let victim = super::SlotVictim { at: 0x10, raw: 0x20, slots: vec![slot] };
        assert_eq!(super::slot_apply(vec![victim], &job, true, None), crate::sweeping::Evicted::default());
        assert!(super::SLOT_ASIDE[4].load(Relaxed) > kept);
        assert_eq!(super::SLOT_ASIDE[3].load(Relaxed), gone);
    }

    #[cfg(windows)]
    #[test]
    fn slot_eviction_keeps_a_texture_when_a_descriptor_is_busy() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::core::Interface;
        if crate::host::host().is_none() {
            return;
        }
        let null = std::ptr::null();
        let mut image = null;
        let desc = texture(4, 4, 28, 1);
        assert_eq!(create_committed(null, &PROPERTIES, 0, &desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut image), S_OK);
        let raw = {
            let (host, _) = super::hosted(image, true).expect("test host texture");
            host.texture.as_raw() as usize
        };
        let r = super::resource(image);
        r.host.used.store(crate::host::moment().max(1), Relaxed);
        let job = super::SlotJob {
            need: 1,
            evict_idle_ms: 0,
            frames: 0,
            frame: 0,
            cutoff: 0,
            cold_cutoff: None,
            protect_ms: 0,
            flush: 0,
            park_only: false,
            park_blocked: false,
        };
        let result = crate::descriptor::with_texture_eviction_heap(|heap, host| {
            let _busy = host.lock_made_for_test(0);
            let slot = crate::descriptor::EvictionSlot { heap, heap_id: host.id(), index: 0, indexed: false, key: 0 };
            let victim = super::SlotVictim { at: image as usize, raw, slots: vec![slot] };
            super::slot_apply(vec![victim], &job, false, None)
        });
        let still_made = r.host.made.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .is_some_and(|(host, _)| host.texture.as_raw() as usize == raw);
        assert_eq!(resource_release(image), 0);
        assert_eq!(result, crate::sweeping::Evicted::default(), "a busy descriptor must retain the host texture");
        assert!(still_made);
    }

    #[cfg(windows)]
    #[test]
    fn a_rewritten_texture_descriptor_survives_a_stale_eviction() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::core::Interface;
        if crate::host::host().is_none() {
            return;
        }
        let null = std::ptr::null();
        let make = || {
            let desc = texture(8, 8, 28, 2);
            let mut title = null;
            assert_eq!(create_committed(null, &PROPERTIES, 0, &desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut title), S_OK);
            title
        };
        // The same host object can also survive a rewrite to a different mip.
        let mip1 = [28, 4, 0x1688, 0, 1, 1, 0, 0, 0, 0];
        for same_texture in [false, true] {
            let original = make();
            let replacement = if same_texture { original } else { make() };
            let (result, preserved) = crate::descriptor::with_texture_eviction_heap(|heap, host| {
                let handle = crate::descriptor::heap(heap as This).start;
                crate::descriptor::create_srv(null, original, null.cast(), handle);
                assert!(host.mirror(0, handle, true).is_some());
                let raw = {
                    let (texture, _) = super::hosted(original, false).expect("first host texture");
                    assert_eq!(host.shows(0, &texture.texture), Some(true));
                    texture.texture.as_raw() as usize
                };
                let before = crate::descriptor::record_at(handle).unwrap();
                let found = host.slots_showing(&std::collections::HashSet::from([raw]), 0, 0);
                assert_eq!(found.len(), 1);
                let (index, _, key, _, _, _) = found[0];
                let slot = crate::descriptor::EvictionSlot { heap, heap_id: host.id(), index, indexed: false, key };
                let victim = super::SlotVictim { at: original as usize, raw, slots: vec![slot] };

                let next_view: *const [u32; 10] = if same_texture { &mip1 } else { null.cast() };
                crate::descriptor::create_srv(null, replacement, next_view, handle);
                assert!(host.mirror(0, handle, true).is_some());
                assert_ne!(crate::descriptor::record_at(handle).unwrap(), before);
                super::resource(original).host.used.store(crate::host::moment().max(1), Relaxed);
                let job = super::SlotJob { need: 1, evict_idle_ms: 0, frames: 0, frame: 0, cutoff: 0, cold_cutoff: None, protect_ms: 0, flush: 0, park_only: false, park_blocked: false };
                let result = super::slot_apply(vec![victim], &job, false, None);
                let (texture, _) = super::hosted(replacement, false).expect("replacement host texture");
                let preserved = host.texture_slot_made_from(0, handle)
                    && host.shows(0, &texture.texture) == Some(true);

                let [_, view, generation] = crate::descriptor::record_at(handle).unwrap();
                let current = crate::descriptor::EvictionSlot {
                    heap,
                    heap_id: host.id(),
                    index: 0,
                    indexed: false,
                    key: u64::from(generation) << 32 | u64::from(view),
                };
                let replacement_raw = texture.texture.as_raw() as usize;
                host.make_again(0);
                assert!(!host.made(0));
                assert_eq!(host.shows(0, &texture.texture), Some(true));
                assert_eq!(crate::descriptor::evict_slots(replacement as usize, replacement_raw, std::slice::from_ref(&current), 0), (0, true));
                assert!(host.mirror(0, handle, true).is_some());
                assert_eq!(crate::descriptor::evict_slots(replacement as usize, replacement_raw, &[current], 0), (1, false));
                assert!(!host.made(0));
                (result, preserved)
            });
            if !same_texture {
                assert_eq!(resource_release(replacement), 0);
            }
            assert_eq!(resource_release(original), 0);
            assert_eq!((result, preserved), (crate::sweeping::Evicted::default(), true), "same texture: {same_texture}");
        }
    }

    /// Between the lines nothing starts; over the high one eviction starts
    /// and takes the excess over the low one, a capped step at a time, until
    /// the card is under the low one.
    #[test]
    fn slot_eviction_starts_high_and_stops_low() {
        let (high, low, cap) = (850, 750, 50);
        // Idle between the lines: nothing.
        assert_eq!(slot_plan(false, 800, high, low, cap), (false, 0));
        assert_eq!(slot_plan(false, 850, high, low, cap), (false, 0));
        // Over the high line: on, down toward the low one, capped.
        assert_eq!(slot_plan(false, 900, high, low, cap), (true, 50));
        assert_eq!(slot_plan(false, 860, high, low, cap), (true, 50));
        // On, between the lines: it goes on (the line it stops at is the low one).
        assert_eq!(slot_plan(true, 800, high, low, cap), (true, 50));
        assert_eq!(slot_plan(true, 770, high, low, cap), (true, 20));
        // Under the low line: off, and it stays off until the high one again.
        assert_eq!(slot_plan(true, 750, high, low, cap), (false, 0));
        assert_eq!(slot_plan(false, 840, high, low, cap), (false, 0));
    }

    /// #3829's figures (RTX 4060 Ti 8 GB, budget 6,910 MB): the queue said
    /// "no room" at 5,365 MB against its line of 5,272 MB while eviction,
    /// without what is kept for card copies (115 MB) and render targets
    /// (629 MB), saw 4,621 MB against its start line of 76 % and never
    /// started. Counted as the queue counts it, it starts.
    #[test]
    fn slot_eviction_starts_where_the_queue_says_no_room() {
        let mb = |v: u64| v << 20;
        let (budget, used, free, kept) = (mb(6910), mb(5494), mb(873), mb(115 + 629));
        let line = mb(5272);
        let settings = (85, 75, mb(256));
        let queue = counted_use(used, free, kept);
        assert_eq!(queue, mb(5365));
        assert!(queue >= line, "the queue says no room");
        let (on, _) = slot_plan_for_queue(false, budget, counted_use(used, free, 0), settings, line, false);
        assert!(!on, "without what is kept, eviction stays off");
        let (on, need) = slot_plan_for_queue(false, budget, queue, settings, line, true);
        assert!(on, "counted as the queue counts it, eviction starts");
        assert_eq!(need, mb(256), "capped at a pass's bytes");
    }

    #[test]
    fn slot_eviction_can_open_room_at_the_exact_byte_line() {
        let mb = |n: u64| n << 20;
        // A 50% texture room setting is supported. The 256 MiB face
        // headroom puts the queue below the minimum percentage for eviction.
        let budget = mb(6910);
        let line = room_line_for(budget, Some(50), false, (false, false, false)) - mb(256);
        let settings = (85, 75, mb(256));
        assert_eq!(
            slot_plan_for_queue(false, budget, line, settings, line, false),
            (false, 0),
        );
        assert_eq!(
            slot_plan_for_queue(false, budget, line - 1, settings, line, true),
            (false, 0),
        );
        assert_eq!(
            slot_plan_for_queue(false, budget, line, settings, line, true),
            (true, mb(256)),
        );
        let stop = line - 1 - budget / 100 * 6;
        assert_eq!(
            slot_plan_for_queue(true, budget, stop + mb(32), settings, line, true),
            (true, mb(32)),
        );
        assert_eq!(
            slot_plan_for_queue(true, budget, stop, settings, line, true),
            (false, 0),
        );
    }

    #[test]
    fn the_frame_ring_says_the_frame_at_a_time_back() {
        let ring: std::collections::VecDeque<(u64, u64)> = [(100, 1_000), (114, 2_000), (130, 3_000)].into();
        assert_eq!(frame_at(&ring, 2_500), Some(114));
        assert_eq!(frame_at(&ring, 3_000), Some(130));
        assert_eq!(frame_at(&ring, 999), None, "the ring does not reach back that far");
    }

    /// The oldest copies go first, until their bytes cover the need; the
    /// answer is sorted by address.
    #[test]
    fn the_oldest_copies_covering_the_need_go() {
        let copies = vec![(0x300, 30, 10), (0x100, 10, 10), (0x200, 20, 10), (0x400, 40, 10)];
        assert_eq!(oldest_covering(copies.clone(), 15), vec![0x100, 0x200]);
        assert_eq!(oldest_covering(copies.clone(), 10), vec![0x100]);
        assert_eq!(oldest_covering(copies.clone(), 0), Vec::<usize>::new());
        assert_eq!(oldest_covering(copies, 1000), vec![0x100, 0x200, 0x300, 0x400]);
    }

    /// A slot's table stamp is the frame plus one in 31 bits: "seen since
    /// the cutoff" holds for a frame after it, also across the wrap, and
    /// never for a slot never seen.
    #[test]
    fn a_slot_seen_by_a_table_after_the_cutoff_is_seen_since() {
        use crate::descriptor::host::seen_since;
        let stamp = |frame: u64| (frame as u32).wrapping_add(1) & 0x7fff_ffff;
        assert!(seen_since(stamp(1_000), 900, 1_010));
        assert!(!seen_since(stamp(900), 900, 1_010), "at the cutoff is not after it");
        assert!(!seen_since(stamp(800), 900, 1_010));
        assert!(!seen_since(0, 900, 1_010), "never seen");
        // The read bit set: the same.
        assert!(seen_since(stamp(1_000) | 1 << 31, 900, 1_010));
        // Across the 31-bit wrap.
        let top = (1u64 << 31) - 3;
        assert!(seen_since(stamp(top + 5), top, top + 10));
        assert!(!seen_since(stamp(top - 1), top, top + 10));
    }

    #[test]
    fn a8_unorm_is_not_in_the_r8_typeless_family() {
        // DXGI_FORMAT values: 60 R8_TYPELESS, 61 R8_UNORM, 62 R8_UINT,
        // 63 R8_SNORM, 64 R8_SINT, 65 A8_UNORM. The R8 typeless family is
        // 60..=64; A8_UNORM has no typeless family and cannot be cast to R8,
        // so it must stand alone rather than fold into R8_TYPELESS.
        assert_eq!(family(60), 60);
        for f in 61..=64 {
            assert_eq!(family(f), 60);
        }
        assert_eq!(family(65), 65);
        // Boundaries: 59 belongs to the preceding family, 66 is unmapped.
        assert_eq!(family(59), 53);
        assert_eq!(family(66), 66);
    }

    type Release = extern "system" fn(This) -> u32;
    type Map = extern "system" fn(This, u32, *const c_void, *mut *mut u8) -> HRESULT;
    type Address = extern "system" fn(This) -> u64;

    const PROPERTIES: HeapProperties = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };

    fn buffer(width: u64) -> ResourceDesc {
        ResourceDesc {
            dimension: BUFFER,
            alignment: 0,
            width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 1,
            flags: 0,
        }
    }

    /// The terrain's page table (unordered access alone, 175 KiB with its
    /// levels) is made with its view; a target, a depth texture, a texture
    /// the title fills, a buffer and a big unordered-access texture wait
    /// for their first use, and a limit of 0 leaves all to wait.
    #[test]
    fn small_unordered_textures_are_made_with_their_views() {
        const MIB: u64 = 1 << 20;
        let with = |d: ResourceDesc, flags: u32| ResourceDesc { flags, ..d };
        let page_table = with(texture(256, 256, 57, 6), 0x4);
        assert!(made_with_view(&page_table, MIB));
        assert!(!made_with_view(&page_table, 0));
        // The six levels of a 256 x 256 R16 texture take 174,720 bytes.
        assert!(!made_with_view(&page_table, 170 << 10));
        assert!(made_with_view(&page_table, 175 << 10));
        // Named by the lists that bind them: target, depth, target with unordered access.
        for flags in [0x1, 0x2, 0x5] {
            assert!(!made_with_view(&with(texture(256, 256, 57, 6), flags), MIB), "flags {flags:#x}");
        }
        // Filled by the title: the texture pass makes it.
        assert!(!made_with_view(&texture(256, 256, 57, 6), MIB));
        assert!(!made_with_view(&with(buffer(4096), 0x4), MIB));
        // A full-screen half-float texture (28.8 MiB at 2560x1440) waits.
        assert!(!made_with_view(&with(texture(2560, 1440, 10, 1), 0x4), MIB));
        // Block-compressed: by blocks (1024x1024 BC1 is 512 KiB).
        assert!(made_with_view(&with(texture(1024, 1024, 71, 1), 0x4), 512 << 10));
        assert!(!made_with_view(&with(texture(1024, 1024, 71, 1), 0x4), (512 << 10) - 1));
        // With a one-texel height, successive levels halve in size.
        let thin = with(texture(8192, 1, 57, 14), 0x4);
        assert!(!made_with_view(&thin, 24 << 10));
        assert!(made_with_view(&thin, 32 << 10));
    }

    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    #[ignore = "requires VICTORY_D3D12_WARP=1 and a readback for 256x256f41"]
    fn only_addressable_textures_record_readbacks() {
        use victory_formats::texture::Swizzle;

        assert!(crate::switch::on("VICTORY_D3D12_WARP"));
        let adapter = crate::host::warp_adapter().expect("verified D3D12 software adapter");
        let host = crate::host::host().expect("D3D12 software device");
        // SAFETY: queries of the verified adapter and our live device.
        let (software, active) = unsafe { (adapter.GetDesc().unwrap().AdapterLuid, host.device.GetAdapterLuid()) };
        assert_eq!((active.HighPart, active.LowPart), (software.HighPart, software.LowPart));

        let null = std::ptr::null();
        let storage = vec![0u8; 256 * 256 * 4 + (64 << 10) + 256];
        let base = (storage.as_ptr() as usize).next_multiple_of(64 << 10);
        for (swizzle, bias, remap, records) in [
            (Swizzle::SW_4KB_S, 0, false, true),
            (Swizzle::SW_64KB_R_X, 0, false, true),
            (Swizzle::SW_64KB_R_X, 256, false, false),
            (Swizzle::SW_4KB_S, 0, true, false),
        ] {
            let desc = ResourceDesc { layout: 0x100 | swizzle.0, flags: 4, ..texture(256, 256, 41, 1) };
            let mut title = null;
            assert_eq!(
                create_at_address(null, (base + bias) as u64, &desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut title),
                S_OK
            );
            assert!(crate::texback::wanted(title));
            assert!(host_copy(title).is_some());
            let list = host.new_list().unwrap();
            list.texture_written(title);
            list.texture_written(title);
            if remap {
                let (_, at, size) = title_texture(title).unwrap();
                crate::texback::remapped(at, size);
            }
            list.close();
            assert_eq!(list.has_recorded_work(), records, "swizzle {}, bias {bias}, remap {remap}", swizzle.0);
            drop(list);
            assert_eq!(resource_release(title), 0);
        }
    }

    fn texture(width: u64, height: u32, format: u32, mips: u16) -> ResourceDesc {
        ResourceDesc {
            dimension: 3,
            width,
            height,
            format,
            mip_levels: mips,
            layout: 0,
            ..buffer(0)
        }
    }

    #[test]
    #[cfg(windows)]
    fn xor_layouts_are_addressed_at_a_block_boundary() {
        // SW_4KB_S always; the XOR modes (SW_64KB_R_X, SW_64KB_S_X) only at
        // a 64 KiB boundary.
        for (swizzle, bias, addressable) in [(0x105, 0, true), (0x11b, 0, true),
            (0x11b, 256, false), (0x119, 0, true), (0x119, 4096, false)] {
            let desc = ResourceDesc { layout: swizzle, flags: 4, ..texture(256, 256, 41, 1) };
            let bytes = footprint(&desc).unwrap().size as usize;
            let memory = vec![0u8; bytes + 65536 + bias];
            let at = (memory.as_ptr() as usize).next_multiple_of(65536) + bias;
            let mut r = std::ptr::null();
            assert_eq!(create_at_address(std::ptr::null(), at as u64, &desc, 0,
                std::ptr::null(), &PAGEABLE_IIDS[0], &mut r), object::S_OK);
            let destination = title_texture(r).map(|(layout, base, extent)| (layout.addressable(), base, extent));
            assert_eq!(destination, Some((addressable, at, bytes)), "layout {swizzle:#x}, {bias} bytes off");
            assert_eq!(resource_release(r), 0);
        }
    }

    /// A texture made for want of room keeps the small levels only: a
    /// 2048x2048 BC7 chain (a byte a texel) within 256 KiB starts at a
    /// 256x256 level or smaller, never at level 0, and is one the host can
    /// have as level 0; a texture of one level is not cut.
    #[test]
    fn a_small_copy_keeps_only_the_small_levels() {
        const BC7: u32 = 98;
        let desc = texture(2048, 2048, BC7, 12);
        let base = small_base(&desc, 256 << 10);
        assert!((3..12).contains(&base), "base {base}");
        assert_eq!(base, base_level(&desc, base), "a level the host can begin at");
        let layout = &texture_layout(&desc).expect("a console layout").planes[0].layout;
        assert!(layout.bytes_from(read_from(layout, base)) <= 256 << 10);
        assert!(small_base(&desc, 64 << 10) >= base, "less room, smaller copy");
        assert_eq!(small_base(&texture(2048, 2048, BC7, 1), 256 << 10), 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_grown_small_texture_is_not_shrunk_again_before_its_copy_is_made() {
        use std::sync::atomic::Ordering::Relaxed;
        if !small_when_full() {
            return;
        }
        let desc = [3u32, 0, 0, 0, 2048, 0, 2048, 0xc_0001, 98, 1, 0, 0x105, 0, 0];
        let tex = texture_at(0x77_0000_0000, &desc).unwrap();
        let r = resource(tex);
        r.host.small.store(0, Relaxed);
        r.host.grown.store(true, Relaxed);
        assert_eq!(make_small(tex, true), Some(SmallCopy::New));
        assert_eq!(r.host.small.load(Relaxed), 0, "grown texture must stay at full levels");
        r.host.grown.store(false, Relaxed);
    }

    #[cfg(windows)]
    #[test]
    fn a_placed_texture_can_reuse_its_host_copy_when_small_allocations_are_blocked() {
        let desc = [3u32, 0, 0, 0, 64, 0, 64, 0x7_0001, 28, 1, 0, 0x105, 0, 0];
        let address = 0x77_0001_0000;
        assert!(texture_at_with(address, &desc, false).is_none());
        let tex = texture_at(address, &desc).unwrap();
        assert_eq!(texture_at_with(address, &desc, false), Some(tex));
        if !small_when_full() || !lazy() || crate::host::host().is_none() {
            return;
        }
        assert_eq!(make_small(tex, false), None);
        assert!(made_copy(tex).is_none());
        let copy = host_copy(tex).expect("a 64x64 host copy");
        assert_eq!(make_small(tex, false), Some(SmallCopy::Existing));
        assert!(std::sync::Arc::ptr_eq(&copy, &made_copy(tex).unwrap()));
    }

    /// The largest levels left out so that no side passes the cap; the last level stays.
    #[test]
    fn a_cap_on_a_texture_s_size_leaves_out_its_largest_levels() {
        assert_eq!(cap_skip(4096, 4096, 13, 1024), 2);
        assert_eq!(cap_skip(2048, 1024, 12, 1024), 1);
        assert_eq!(cap_skip(1024, 1024, 11, 1024), 0);
        assert_eq!(cap_skip(4096, 4096, 2, 1024), 1);
        assert_eq!(cap_skip(4096, 4096, 1, 1024), 0);
    }

    fn heap(size: u64) -> This {
        let desc = HeapDesc {
            size,
            properties: PROPERTIES,
            alignment: 0,
            flags: 0,
        };
        let mut heap = std::ptr::null();
        assert_eq!(
            create_heap(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap),
            S_OK
        );
        heap
    }

    /// Only a resource made at an address the title mapped can lose its
    /// memory while it lives (`crate::texture::staged` asks only of those).
    #[test]
    fn only_resources_at_a_title_address_may_lose_their_memory() {
        let null = std::ptr::null();
        let committed = test_buffer(256);
        assert!(!at_title_address(committed));
        let heap = heap(KIB_64);
        let mut placed = null;
        assert_eq!(create_placed(null, heap, 0, &texture(64, 64, 28, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut placed), S_OK);
        assert!(!at_title_address(placed));
        let title = vec![0u8; KIB_64 as usize];
        let mut at = null;
        assert_eq!(
            create_at_address(null, title.as_ptr() as u64, &texture(64, 64, 28, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut at),
            S_OK
        );
        assert!(at_title_address(at));
        assert!(!at_title_address(null));
        for r in [committed, placed, at, heap] {
            slot::<Release>(r, 0x10)(r);
        }
    }

    #[test]
    fn heaps_are_zeroed_aligned_memory() {
        let heap = heap(1 << 20);
        // SAFETY: a heap we just made.
        let memory = unsafe { &(*heap.cast::<Heap>()).memory };
        assert_eq!(memory.ptr.as_ptr() as u64 % KIB_64, 0);
        let mut back = std::mem::MaybeUninit::<HeapDesc>::uninit();
        let ret = slot::<extern "system" fn(This, *mut HeapDesc) -> *mut HeapDesc>(heap, 0x40)(
            heap,
            back.as_mut_ptr(),
        );
        assert_eq!(ret, back.as_mut_ptr());
        assert!(
            slot::<extern "system" fn(This, *mut HeapDesc) -> *mut HeapDesc>(heap, 0x40)(
                heap,
                std::ptr::null_mut(),
            )
            .is_null()
        );
        // SAFETY: written above.
        assert_eq!(unsafe { back.assume_init() }.size, 1 << 20);
        assert_eq!(slot::<Release>(heap, 0x10)(heap), 0);

        let bad = HeapDesc {
            size: 1 << 20,
            properties: PROPERTIES,
            alignment: 3,
            flags: 0,
        };
        let mut out = std::ptr::null();
        assert_eq!(
            create_heap(std::ptr::null(), &bad, &HEAP_IIDS[0], &mut out),
            E_INVALIDARG
        );
    }

    #[test]
    fn device_setup_heap_properties_and_resources_at_addresses() {
        let device = crate::device::device();
        // GetCustomHeapProperties (0xd0): the struct comes back through the
        // hidden first argument, which is also returned.
        type Custom =
            extern "system" fn(*mut HeapProperties, This, u32, u32) -> *mut HeapProperties;
        let mut p = PROPERTIES;
        let back = slot::<Custom>(device, 0xd0)(&mut p, device, 1, 2);
        assert_eq!(back, &raw mut p);
        assert_eq!(
            (
                p.kind,
                p.cpu_pages,
                p.pool,
                p.creation_nodes,
                p.visible_nodes
            ),
            (4, 3, 1, 1, 1),
            "upload: custom, write-back, L0"
        );
        let back = slot::<Custom>(device, 0xd0)(&mut p, device, 1, 1);
        assert_eq!(back, &raw mut p);
        assert_eq!(p.cpu_pages, 1, "default: not CPU-visible");
        assert!(slot::<Custom>(device, 0xd0)(std::ptr::null_mut(), device, 1, 1).is_null());

        // 0x428: a buffer over memory the title owns, as the title asks.
        type At = extern "system" fn(
            This,
            u64,
            *const ResourceDesc,
            u32,
            *const c_void,
            *const Iid,
            *mut This,
        ) -> HRESULT;
        let memory = vec![0u8; 0x1_0000];
        let address = memory.as_ptr() as u64;
        let mut r = std::ptr::null();
        let create = slot::<At>(device, 0x428);
        let desc = buffer(0x1_0000);
        let null = std::ptr::null();
        assert_eq!(
            create(
                device,
                address,
                &desc,
                u32::MAX,
                null,
                &RESOURCE_IIDS[0],
                &mut r
            ),
            0
        );
        let mut rdesc = std::mem::MaybeUninit::<ResourceDesc>::uninit();
        type GetResDesc = extern "system" fn(This, *mut ResourceDesc) -> *mut ResourceDesc;
        let rdesc_ret = slot::<GetResDesc>(r, 0x50)(r, rdesc.as_mut_ptr());
        assert_eq!(rdesc_ret, rdesc.as_mut_ptr());
        assert!(slot::<GetResDesc>(r, 0x50)(r, std::ptr::null_mut()).is_null());
        // SAFETY: written above.
        assert_eq!(unsafe { rdesc.assume_init() }.width, 0x1_0000);
        assert_eq!(slot::<Address>(r, 0x58)(r), address);
        assert_eq!(slot::<Release>(r, 0x10)(r), 0);
        // The title's memory is still there after the release.
        assert_eq!(memory[0xffff], 0);
        assert_ne!(
            create(device, 0, &desc, u32::MAX, null, &RESOURCE_IIDS[0], &mut r),
            0
        );

        // 0x160: legacy-barrier CreatePlacedResourceX shares the address-backed constructor.
        let create_legacy = slot::<At>(device, 0x160);
        let mut r_legacy = std::ptr::null();
        assert_eq!(
            create_legacy(
                device,
                address,
                &desc,
                0,
                null,
                &RESOURCE_IIDS[0],
                &mut r_legacy
            ),
            0
        );
        assert_eq!(slot::<Address>(r_legacy, 0x58)(r_legacy), address);
        assert_eq!(slot::<Release>(r_legacy, 0x10)(r_legacy), 0);
    }

    #[test]
    fn sizes_cover_every_mip() {
        let size = |d: &ResourceDesc| footprint(d).map(|i| i.size);
        assert_eq!(size(&buffer(256)), Some(KIB_64));
        // Textures take their console layout and its alignment (4 KiB
        // standard swizzle when the description leaves it to the library):
        // 512x512 BC7 with 10 mips is 0x56000 bytes, 4 KiB aligned, as on
        // the console.
        let layout = |d: &ResourceDesc| texture_layout(d).unwrap().size;
        let rgba = texture(256, 256, 28, 0);
        assert_eq!(size(&rgba), Some(layout(&rgba).next_multiple_of(4096)));
        let bc7 = footprint(&texture(512, 512, 98, 10));
        let console = AllocationInfo {
            size: 0x56000,
            alignment: 0x1000,
        };
        assert_eq!(bc7, Some(console));
        assert!(layout(&rgba) >= 4 * (256 * 256 * 4) / 3, "every mip");
        // BC1 is 8 bytes per 4x4 block: 1024x1024, one mip = 512 KiB.
        assert_eq!(size(&texture(1024, 1024, 71, 1)), Some(512 << 10));
        assert_eq!(size(&texture(16, 16, 66, 1)), None, "1-bit format");
        // Linear layout (1) and an explicit mode (64 KiB display, 0x10a).
        let linear = ResourceDesc {
            layout: 1,
            ..texture(100, 60, 28, 1)
        };
        assert_eq!(
            texture_layout(&linear).unwrap().planes[0]
                .layout
                .desc
                .swizzle
                .0,
            0
        );
        let display = ResourceDesc {
            layout: 0x10a,
            ..texture(100, 60, 28, 1)
        };
        assert_eq!(
            texture_layout(&display).unwrap().planes[0]
                .layout
                .desc
                .swizzle
                .0,
            10
        );

        let mut info = AllocationInfo {
            size: 0,
            alignment: 0,
        };
        let descs = [buffer(100), texture(256, 256, 28, 0)];
        assert_eq!(
            allocation_info(&mut info, std::ptr::null(), 0, 2, descs.as_ptr()),
            &raw mut info
        );
        assert_eq!(
            info,
            AllocationInfo {
                size: KIB_64 + size(&descs[1]).unwrap(),
                alignment: KIB_64
            }
        );
        assert_eq!(
            allocation_info(&mut info, std::ptr::null(), 0, 1, &texture(1, 1, 999, 1)),
            &raw mut info
        );
        assert_eq!(info.size, u64::MAX);
        assert!(
            allocation_info(std::ptr::null_mut(), std::ptr::null(), 0, 2, descs.as_ptr()).is_null()
        );
    }

    /// The newer description has the host's C layout: the mip region right
    /// after the flags, 64 bytes in all, so an array of them is read at the
    /// stride the caller wrote it with.
    #[cfg(windows)]
    #[test]
    fn newer_descriptions_have_the_host_layout() {
        use std::mem::offset_of;
        use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC1;
        assert_eq!(size_of::<ResourceDesc1>(), size_of::<D3D12_RESOURCE_DESC1>());
        assert_eq!(
            offset_of!(ResourceDesc1, flags),
            offset_of!(D3D12_RESOURCE_DESC1, Flags)
        );
        assert_eq!(
            offset_of!(ResourceDesc1, mip_region),
            offset_of!(D3D12_RESOURCE_DESC1, SamplerFeedbackMipRegion)
        );
    }

    /// Two newer descriptions, laid out one after another as a C array:
    /// both are read whole, and placed as the plain ones are.
    #[test]
    fn newer_descriptions_place_as_the_plain_ones() {
        let newer = |d: ResourceDesc| ResourceDesc1 {
            dimension: d.dimension,
            alignment: d.alignment,
            width: d.width,
            height: d.height,
            depth_or_array_size: d.depth_or_array_size,
            mip_levels: d.mip_levels,
            format: d.format,
            sample_count: d.sample_count,
            sample_quality: d.sample_quality,
            layout: d.layout,
            flags: d.flags,
            mip_region: [0; 3],
        };
        let plain = [buffer(100), texture(256, 256, 28, 0)];
        let descs = plain.map(newer);
        let no_info = AllocationInfo {
            size: 0,
            alignment: 0,
        };
        let (mut want, mut got) = (no_info, no_info);
        assert_eq!(
            allocation_info(&mut want, std::ptr::null(), 0, 2, plain.as_ptr()),
            &raw mut want
        );
        let mut each = [AllocationInfo1 {
            offset: 0,
            alignment: 0,
            size: 0,
        }; 2];
        assert_eq!(
            allocation_info2(&mut got, std::ptr::null(), 0, 2, descs.as_ptr(), each.as_mut_ptr()),
            &raw mut got
        );
        assert!(
            allocation_info2(
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                2,
                descs.as_ptr(),
                each.as_mut_ptr()
            )
            .is_null()
        );
        assert_eq!(got, want);
        assert_eq!(each[0].offset, 0);
        assert_eq!(each[1].offset, KIB_64);
        assert_eq!(each[1].size, footprint(&plain[1]).unwrap().size);
    }

    #[test]
    fn upload_footprints_follow_the_pc_rules() {
        let null = std::ptr::null();
        let mut layouts = [NO_FOOTPRINT; 2];
        let (mut rows, mut sizes, mut total) = ([0; 2], [0; 2], 0);
        let mut footprints = |desc: &ResourceDesc, first, count| {
            let (l, r, s) = (layouts.as_mut_ptr(), rows.as_mut_ptr(), sizes.as_mut_ptr());
            copyable_footprints(null, desc, first, count, 0, l, r, s, &mut total);
            (layouts, rows, sizes, total)
        };
        // 100x60 RGBA8, 2 mips: 400-byte rows pitched to 512.
        let (l, r, s, t) = footprints(&texture(100, 60, 28, 2), 0, 2);
        assert_eq!((l[0].row_pitch, r[0], s[0]), (512, 60, 400));
        // Mip 1 (50x30, 200-byte rows) starts after 59 pitched rows and one
        // packed row, rounded up to 512.
        assert_eq!(l[1].offset, (512 * 59 + 400u64).next_multiple_of(512));
        assert_eq!((l[1].width, l[1].height, r[1]), (50, 30, 30));
        assert_eq!(t, l[1].offset + 256 * 29 + 200);
        // BC1: rows of 4x4 blocks, 8 bytes each.
        let (_, r, s, _) = footprints(&texture(64, 64, 71, 1), 0, 1);
        assert_eq!((r[0], s[0]), (16, 128));
        let (_, _, _, t) = footprints(&texture(64, 64, 71, 1), 1, 1);
        assert_eq!(t, u64::MAX, "no second subresource");
    }

    #[test]
    fn upload_footprints_add_the_base_after_placing_bc7_mips() {
        let desc = texture(32, 20, 98, 3);
        // Native GetCopyableFootprints places this BC7 chain at relative
        // offsets 0, 1536 and 2560 regardless of the caller's buffer offset.
        for base in [0, 256, 512, 513] {
            let mut layouts = [NO_FOOTPRINT; 3];
            let mut total = 0;
            copyable_footprints(
                std::ptr::null(),
                &desc,
                0,
                3,
                base,
                layouts.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut total,
            );
            assert_eq!(layouts.map(|l| l.offset), [base, base + 1536, base + 2560]);
            assert_eq!(total, 2848);
        }
    }

    #[test]
    fn footprint_size_only_is_independent_of_the_upload_buffer_base() {
        let desc = texture(32, 20, 98, 3);
        let mut total = 0;
        copyable_footprints(
            std::ptr::null(),
            &desc,
            1,
            2,
            256,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut total,
        );
        // Two mips require 576 bytes, then 448 bytes of padding, then 288 bytes.
        assert_eq!(total, 1312);
    }

    #[test]
    fn packed_rgb_copy_footprints_keep_whole_horizontal_pairs() {
        // Native GetCopyableFootprints for a 6x3 texture at byte 256.
        for format in [68, 69] {
            let desc = texture(6, 3, format, 3);
            let mut layouts = [NO_FOOTPRINT; 3];
            let (mut rows, mut sizes, mut total) = ([0; 3], [0; 3], 0);
            copyable_footprints(
                std::ptr::null(),
                &desc,
                0,
                3,
                256,
                layouts.as_mut_ptr(),
                rows.as_mut_ptr(),
                sizes.as_mut_ptr(),
                &mut total,
            );
            assert_eq!(layouts.map(|l| (l.width, l.height)), [(6, 3), (4, 1), (2, 1)]);
            assert_eq!(layouts.map(|l| l.offset), [256, 1280, 1792]);
            assert_eq!(rows, [3, 1, 1]);
            assert_eq!(sizes, [12, 8, 4]);
            assert_eq!(total, 1540);
            let odd = PlacedFootprint { width: 3, height: 3, ..layouts[0] };
            assert_eq!(odd.bytes(), Some(520));
            assert_eq!(odd.host_rows().unwrap().1, [768, 8, 3, 256]);

            // The one-texel-wide second mip still uses four bytes per row.
            let chain = texture(2, 13_000, format, 2);
            assert_eq!(footprint(&chain).unwrap().size, 2 * KIB_64);
        }
    }

    #[test]
    fn depth_stencil_footprints_follow_the_pc_plane_order() {
        // Native D3D12 reports the same layout for both depth/stencil families
        // and their view formats. Mips vary fastest, then array slices, then planes.
        let expected = [
            (512, 39, 16, 8),
            (4_608, 39, 8, 4),
            (6_656, 39, 16, 8),
            (10_752, 39, 8, 4),
            (12_800, 60, 16, 8),
            (16_896, 60, 8, 4),
            (18_944, 60, 16, 8),
            (23_040, 60, 8, 4),
        ];
        for format in (19..=22).chain(44..=47) {
            let desc = ResourceDesc {
                depth_or_array_size: 2,
                ..texture(16, 8, format, 2)
            };
            let mut layouts = [NO_FOOTPRINT; 8];
            let (mut rows, mut sizes, mut total) = ([0; 8], [0; 8], 0);
            copyable_footprints(
                std::ptr::null(),
                &desc,
                0,
                8,
                512,
                layouts.as_mut_ptr(),
                rows.as_mut_ptr(),
                sizes.as_mut_ptr(),
                &mut total,
            );

            assert_eq!(
                layouts.map(|l| (l.offset, l.format, l.width, l.height)),
                expected,
                "format {format}"
            );
            assert!(
                layouts.iter().all(|l| l.depth == 1 && l.row_pitch == 512),
                "format {format}"
            );
            assert_eq!(rows, [8, 4, 8, 4, 8, 4, 8, 4], "format {format}");
            assert_eq!(sizes, [64, 32, 64, 32, 16, 8, 16, 8], "format {format}");
            assert_eq!(total, 24_072, "format {format}");
            assert!(subresource(&desc, 8).is_none(), "format {format}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn host_texture_oom_cools_down_then_recovers() {
        use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
        use windows::core::Error;

        // Isolate the renderer-wide OOM backoff from parallel test windows.
        const CHILD: &str = "VICTORY_TEST_HOST_TEXTURE_OOM";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "resource::tests::host_texture_oom_cools_down_then_recovers",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("VICTORY_LAZY_TEXTURES", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let new_image = || {
            let null = std::ptr::null();
            let mut image = null;
            assert_eq!(
                create_committed(
                    null,
                    &PROPERTIES,
                    0,
                    &texture(4, 4, 28, 1),
                    0,
                    null.cast(),
                    &RESOURCE_IIDS[0],
                    &mut image
                ),
                S_OK
            );
            Held(image)
        };
        let park_deferred = new_image();
        let deferred = hosted_with(park_deferred.get(), true, |_, _, _, _, _| {
            Err(TextureAllocError::ParkDeferred)
        });
        assert!(deferred.is_err());
        assert!(
            host_waits(park_deferred.get()),
            "a park-deferred texture must stay retryable"
        );
        assert!(
            !crate::residency::upload_refused(),
            "park deferral must not trigger the global OOM upload cooldown"
        );
        let image = new_image();
        let first = hosted_with(image.get(), true, |_, _, _, _, _| {
            Err(TextureAllocError::D3d(Error::from_hresult(E_OUTOFMEMORY)))
        });
        assert!(
            host_waits(image.get()),
            "the temporarily refused texture lost its waiting slots"
        );
        assert!(first.is_err());
        assert!(
            hosted_with(image.get(), true, |_, _, _, _, _| panic!(
                "retried during cooldown"
            ))
            .is_err()
        );
        let stop = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::residency::upload_refused() {
            assert!(std::time::Instant::now() < stop);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if crate::host::host().is_some() {
            let copy = host_copy(image.get()).expect("a later allocation should reach the adapter");
            assert!(std::sync::Arc::ptr_eq(
                &copy,
                &made_copy(image.get()).unwrap()
            ));
            assert!(!host_waits(image.get()));
        }
        let invalid = new_image();
        let rejected = hosted_with(invalid.get(), true, |_, _, _, _, _| {
            Err(TextureAllocError::D3d(Error::from_hresult(E_INVALIDARG)))
        });
        assert!(matches!(rejected, Ok(None)));
        assert!(!host_waits(invalid.get()));
        assert!(matches!(
            hosted_with(invalid.get(), true, |_, _, _, _, _| panic!(
                "retried bad desc"
            )),
            Ok(None)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn readback_regions_preserve_row_and_slice_offsets() {
        let footprint = PlacedFootprint { offset: 512, format: 28, width: 8, height: 5, depth: 4, row_pitch: 256 };
        let (host, bytes, offset, rows) = footprint.readback_region([3, 1, 1], [2, 2, 2]).unwrap();
        assert_eq!((host.width, host.height, host.depth, host.row_pitch), (2, 2, 2, 256));
        assert_eq!((bytes, offset, rows.row, rows.rows, rows.depth), (1024, 2060, 8, 2, 2));
        assert_eq!((rows.pitch, rows.slice_pitch, rows.guest_bytes()), (256, 1280, 1544));
        assert!(footprint.readback_region([7, 0, 0], [2, 1, 1]).is_none());
        assert!(footprint.readback_region([0, 1, 1], [1, 0, 1]).is_none());
        assert!(PlacedFootprint { offset: u64::MAX - 1, ..footprint }.readback_region([0; 3], [1; 3]).is_none());

        let bc1 = PlacedFootprint { offset: 0, format: 71, width: 12, height: 8, depth: 1, row_pitch: 24 };
        let (_, _, offset, rows) = bc1.readback_region([4, 4, 0], [4, 4, 1]).unwrap();
        assert_eq!((offset, rows.row, rows.rows), (32, 8, 1));
        assert!(bc1.readback_region([2, 0, 0], [4, 4, 1]).is_none());
        for logical in 1..=3 {
            let (host, _, _, rows) = bc1.readback_region([0; 3], [logical, logical, 1]).unwrap();
            assert_eq!((host.width, host.height, rows.row, rows.rows), (4, 4, 8, 1));
        }

        let packed = PlacedFootprint { format: 68, width: 5, height: 3, row_pitch: 12, ..bc1 };
        let (_, _, offset, rows) = packed.readback_region([2, 1, 0], [3, 2, 1]).unwrap();
        assert_eq!((offset, rows.row, rows.rows), (16, 8, 2));
    }

    /// A 4x4 texture filled from a title buffer through our list and queue,
    /// then read back from the host GPU.
    #[cfg(windows)]
    #[test]
    fn buffer_data_reaches_the_host_texture() {
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let iid = &RESOURCE_IIDS[0];
        const COPY_DEST: u32 = 0x400;
        let (mut image, mut source) = (null, null);
        let rgba = texture(4, 4, 28, 1);
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &rgba,
                COPY_DEST,
                null.cast(),
                iid,
                &mut image
            ),
            S_OK
        );
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &buffer(1024),
                0,
                null.cast(),
                iid,
                &mut source
            ),
            S_OK
        );
        let (data, _) = buffer_bytes(source).unwrap();
        // SAFETY: the buffer holds 1024 bytes.
        let bytes = unsafe { std::slice::from_raw_parts_mut(data, 1024) };
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }

        let queue_iid = guid(
            0x0ec870a6,
            0x5d7e,
            0x4c22,
            [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        );
        let allocator_iid = guid(
            0x6102dee4,
            0xaf59,
            0x4b09,
            [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
        );
        let list_iid = guid(
            0x5b160d0f,
            0xac1b,
            0x4185,
            [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
        );
        let (mut queue, mut allocator, mut list) = (null, null, null);
        let queue_desc = [0u32; 4];
        assert_eq!(
            crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
            S_OK
        );
        assert_eq!(
            crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
            S_OK
        );
        assert_eq!(
            crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
            S_OK
        );

        #[repr(C)]
        struct Location {
            resource: This,
            kind: u32,
            footprint: PlacedFootprint,
        }
        let rows = PlacedFootprint {
            offset: 0,
            format: 28,
            width: 4,
            height: 4,
            depth: 1,
            row_pitch: 256,
        };
        let to = Location {
            resource: image,
            kind: 0,
            footprint: PlacedFootprint { offset: 0, ..rows },
        };
        let from = Location {
            resource: source,
            kind: 1,
            footprint: rows,
        };
        type Copy =
            extern "system" fn(This, *const Location, u32, u32, u32, *const Location, *const u8);
        slot::<Copy>(list, 0x80)(list, &to, 0, 0, 0, &from, null.cast());
        // A small source box updates just two texels on each of two rows in the guest buffer.
        let mut destination = null;
        assert_eq!(create_committed(null, &PROPERTIES, 0, &buffer(2048), 0, null.cast(), iid, &mut destination), S_OK);
        let (output, _) = buffer_bytes(destination).unwrap();
        // SAFETY: the newly created buffer owns all 2048 bytes until the GPU work has landed.
        unsafe { std::ptr::write_bytes(output, 0xa5, 2048) };
        let destination_location = Location { resource: destination, kind: 1, footprint: PlacedFootprint { width: 8, height: 8, ..rows } };
        let source_box = [1u32, 1, 0, 3, 3, 1];
        slot::<Copy>(list, 0x80)(list, &destination_location, 0, 0, 0, &to, source_box.as_ptr().cast());
        // A null box copies the full 4x4 source into a different corner of the larger footprint.
        slot::<Copy>(list, 0x80)(list, &destination_location, 3, 3, 0, &to, null.cast());
        slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
        slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);

        // Read the host texture back into a readback buffer.
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 1024,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();
        let host_image = host_resource(image).unwrap();
        let back = host.new_list().unwrap();
        let before = host_transition(image, 0x800);
        // The upload list holds the texture until it is reset.
        assert!(std::sync::Arc::strong_count(&host_copy(image).unwrap()) > 2);
        use windows::core::Interface;
        let out_to = Location {
            resource: readback.as_raw().cast_const().cast(),
            kind: 1,
            footprint: rows,
        };
        let out_from = Location {
            resource: host_image.as_raw().cast_const().cast(),
            kind: 0,
            footprint: to.footprint,
        };
        // SAFETY: an open list, live resources, locations in the host layout.
        unsafe {
            if let Some((_, before)) = before {
                crate::barstat::rb(&back.list, &[crate::host::transition(
                    host_image, D3D12_RESOURCE_STATES(before as i32), D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
            }
            back.list.CopyTextureRegion(
                (&raw const out_to).cast(),
                0,
                0,
                0,
                (&raw const out_from).cast(),
                None,
            );
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        for row in 0..4 {
            let at = row * 256;
            assert_eq!(read[at..at + 16], bytes[at..at + 16], "row {row}");
        }
        let mut expected = [0xa5; 2048];
        for line in 0..2 {
            let from = (1 + line) * 256 + 4;
            expected[line * 256..line * 256 + 8].copy_from_slice(&bytes[from..from + 8]);
        }
        for line in 0..4 {
            let from = line * 256;
            let to = (3 + line) * 256 + 12;
            expected[to..to + 16].copy_from_slice(&bytes[from..from + 16]);
        }
        // SAFETY: the queue and all readback work completed before the check.
        let actual = unsafe { std::slice::from_raw_parts(output, 2048) };
        assert_eq!(actual.iter().zip(expected).position(|(a, b)| *a != b), None, "guest readback changed an unrelated byte or lost a copied texel");
        object::release(destination);
    }

    /// A 16-bit depth texture the title also asks unordered access for gets
    /// a colour twin, and the host copies one into the other, both ways: a
    /// pattern put into the twin is copied to the depth texture, the twin
    /// is overwritten with zeros, and the pattern comes back from the depth
    /// texture. A copy the host does not allow ends the test (with the
    /// debug layer's message under `VICTORY_D3D12_DEBUG=1` in a diagnostics
    /// build).
    #[cfg(windows)]
    #[test]
    fn a_depth_texture_and_its_twin_copy_into_each_other() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        const DEPTH_WRITE: u32 = 0x10;
        let desc = ResourceDesc {
            flags: 6,
            ..texture(4, 4, 55, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                DEPTH_WRITE,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let host_depth = host_resource(depth).unwrap();
        let Some(twin) = twin_resource(depth) else {
            return; // twins are turned off
        };
        // SAFETY: live resources.
        let (d, t) = unsafe { (host_depth.GetDesc(), twin.GetDesc()) };
        // Both R16 typeless: one a depth texture, one with unordered access.
        assert_eq!((d.Format.0, d.Flags.0), (53, 2));
        assert_eq!((t.Format.0, t.Flags.0), (53, 4));

        // Four rows of four 16-bit texels, 256 bytes apart as copies place
        // them: the pattern, then as many zeros.
        let mut pattern = vec![0u8; 1024];
        for row in 0..4 {
            for b in 0..8 {
                pattern[row * 256 + b] = (1 + row * 8 + b) as u8;
            }
        }
        let (upload, data) = host.upload_buffer(2048).unwrap();
        // SAFETY: the buffer's mapping, 2048 bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024);
            std::ptr::write_bytes(data.add(1024), 0, 1024);
        }
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 1024,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();

        // A texture's one subresource; the four rows of a buffer at `offset`.
        let whole = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let rows = |buffer: &ID3D12Resource, offset: u64| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT(53),
                        Width: 4,
                        Height: 4,
                        Depth: 1,
                        RowPitch: 256,
                    },
                },
            },
        };
        let (written, tested, source, dest) = (
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let moved = crate::host::transition;
        let list = host.new_list().unwrap();
        // SAFETY: an open list and live resources; the two textures are one
        // size in one format family.
        unsafe {
            let l = &list.list;
            // The pattern into the twin, the twin into the depth texture.
            crate::barstat::rb(l, &[moved(&twin, written, dest), moved(host_depth, tested, dest)]);
            l.CopyTextureRegion(&whole(&twin), 0, 0, 0, &rows(&upload, 0), None);
            crate::barstat::rb(l, &[moved(&twin, dest, source)]);
            l.CopyResource(host_depth, &twin);
            // Zeros over the twin, then the depth texture back into it.
            crate::barstat::rb(l, &[moved(&twin, source, dest)]);
            l.CopyTextureRegion(&whole(&twin), 0, 0, 0, &rows(&upload, 1024), None);
            crate::barstat::rb(l, &[moved(host_depth, dest, source)]);
            l.CopyResource(&twin, host_depth);
            // The twin read back; both textures to the states they had.
            crate::barstat::rb(l, &[moved(&twin, dest, source)]);
            l.CopyTextureRegion(&rows(&readback, 0), 0, 0, 0, &whole(&twin), None);
            crate::barstat::rb(l, &[
                moved(&twin, source, written),
                moved(host_depth, source, tested),
            ]);
        }
        list.close();
        host.execute(&[&list]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copies finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        for row in 0..4 {
            let at = row * 256;
            assert_eq!(read[at..at + 8], pattern[at..at + 8], "row {row}");
        }
    }

    /// A depth texture with a stencil plane that the title also asks
    /// unordered access for gets a twin of the stencil plane, and what
    /// shaders write there is in the stencil plane once the list is closed:
    /// a pattern put into the twin is read back from the plane.
    #[cfg(windows)]
    #[test]
    fn a_stencil_planes_twin_reaches_the_plane() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        const DEPTH_WRITE: u32 = 0x10;
        let desc = ResourceDesc {
            flags: 6,
            ..texture(4, 4, 45, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                DEPTH_WRITE,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let host_depth = host_resource(depth).unwrap();
        let Some(twin) = twin_resource(depth) else {
            return; // twins are turned off
        };
        // SAFETY: live resources.
        let (d, t) = unsafe { (host_depth.GetDesc(), twin.GetDesc()) };
        // R24G8 typeless with depth, R8 typeless with unordered access.
        assert_eq!((d.Format.0, d.Flags.0), (44, 2));
        assert_eq!((t.Format.0, t.Flags.0), (60, 4));

        // Four rows of four texels, 256 bytes apart as copies place them.
        let mut pattern = vec![0u8; 1024];
        for row in 0..4 {
            for b in 0..4 {
                pattern[row * 256 + b] = (1 + row * 4 + b) as u8;
            }
        }
        let (upload, data) = host.upload_buffer(1024).unwrap();
        // SAFETY: the buffer's mapping, 1024 bytes.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, 1024) };
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            // Room for the rows as the host places them (512 bytes apart
            // for the stencil plane on NVIDIA, not 256).
            Width: 4096,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();
        // How the host lays the stencil plane (subresource 1) out in a buffer.
        let mut plane = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        // SAFETY: a plain query writing one footprint.
        unsafe {
            host.device
                .GetCopyableFootprints(&d, 1, 1, 0, Some(&mut plane), None, None, None);
        }
        let pattern_rows = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT(60),
                Width: 4,
                Height: 4,
                Depth: 1,
                RowPitch: 256,
            },
        };

        // A subresource of a texture; rows of a buffer.
        let whole = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: index,
            },
        };
        let rows = |buffer: &ID3D12Resource, placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
            D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: placed,
                },
            }
        };
        let (written, source, dest) = (
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let moved = crate::host::transition;

        // The pattern into the twin, where a shader would write it.
        let fill = host.new_list().unwrap();
        // SAFETY: an open list and live resources.
        unsafe {
            let l = &fill.list;
            crate::barstat::rb(l, &[moved(&twin, written, dest)]);
            l.CopyTextureRegion(&whole(&twin, 0), 0, 0, 0, &rows(&upload, pattern_rows), None);
            crate::barstat::rb(l, &[moved(&twin, dest, written)]);
        }
        fill.close();
        host.execute(&[&fill]);

        // A list in which a shader writes the twin: closing it copies the
        // twin into the stencil plane.
        let list = host.new_list().unwrap();
        assert!(list.twin_use(depth, true, true));
        list.twins_written();
        list.close();
        host.execute(&[&list]);

        // The stencil plane read back from the state the list left it in.
        let state = host_copy(depth).unwrap().state.load(Relaxed);
        let state = D3D12_RESOURCE_STATES(state as i32);
        let back = host.new_list().unwrap();
        // SAFETY: an open list and live resources; a whole subresource.
        unsafe {
            let l = &back.list;
            crate::barstat::rb(l, &[moved(host_depth, state, source)]);
            let (to, from) = (rows(&readback, plane), whole(host_depth, 1));
            l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            crate::barstat::rb(l, &[moved(host_depth, source, state)]);
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copies finished (execute waits); the buffer is 4096 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 4096,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 4096)
        };
        let pitch = plane.Footprint.RowPitch as usize;
        for row in 0..4 {
            let (at, from) = (row * pitch, row * 256);
            assert_eq!(read[at..at + 4], pattern[from..from + 4], "row {row}");
        }
    }

    /// The depth plane of a depth-stencil texture is drawn from the plane's
    /// twin when the list that wrote the twin closes: class numbers are put
    /// into the twin of a texture in the console's 16-bit depth-stencil
    /// format, and draws with the depth test "equal" at the depth the
    /// title's lighting computes for a class (the number times the float
    /// nearest 1/65535) then cover the texels of that class and no other.
    #[cfg(windows)]
    #[test]
    fn a_depth_planes_twin_is_drawn_into_the_plane() {
        let _ = draw_depth_classes(1);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a D3D12 device and depth-plane twins"]
    fn depth_array_draw_keeps_the_first_slices_view() {
        draw_depth_classes(257).expect("requires a D3D12 device and depth-plane twins");
    }

    #[cfg(windows)]
    /// A UAV barrier the title records on a depth-stencil texture waits for
    /// both of its plane twins (stencil and depth).
    #[cfg(windows)]
    #[test]
    fn a_uav_barrier_on_a_depth_stencil_texture_waits_for_both_plane_twins() {
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let _ = host;
        let null = std::ptr::null();
        let desc = ResourceDesc {
            flags: 6,
            ..texture(4, 4, 118, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                0x10,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let _owner = Held(depth);
        let Some(stencil) = twin_resource(depth) else {
            return; // these twins are turned off
        };
        let Some(plane) = twin_plane_resource(depth) else {
            return; // these twins are turned off
        };
        let targets = crate::list::uav_barrier_targets(depth);
        assert_eq!(targets.len(), 2, "not both plane twins waited for: {targets:?}");
        use windows::core::Interface;
        assert!(
            targets.contains(&(stencil.as_raw() as usize)),
            "the stencil plane's twin is not waited for"
        );
        assert!(
            targets.contains(&(plane.as_raw() as usize)),
            "the depth plane's twin is not waited for"
        );
    }

    fn draw_depth_classes(slices: u16) -> Option<()> {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        use windows::core::s;
        let host = crate::host::host()?;
        let null = std::ptr::null();
        const DEPTH_WRITE: u32 = 0x10;
        let desc = ResourceDesc {
            flags: 6,
            depth_or_array_size: slices,
            ..texture(4, 4, 118, 1)
        };
        let mut depth = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                DEPTH_WRITE,
                null.cast(),
                &RESOURCE_IIDS[0],
                &mut depth
            ),
            S_OK
        );
        let _owner = Held(depth);
        let host_depth = host_resource(depth).unwrap();
        let plane = twin_plane_resource(depth)?;
        // SAFETY: live resources.
        let (d, t) = unsafe { (host_depth.GetDesc(), plane.GetDesc()) };
        // R24G8 typeless with depth, R16 typeless with unordered access.
        assert_eq!((d.Format.0, d.Flags.0), (44, 2));
        assert_eq!((t.Format.0, t.Flags.0), (53, 4));

        // Four rows of four class numbers (16 bits each), 256 bytes apart
        // as copies place them. 128 and 129 are the classes whose 24-bit
        // depth lies nearest a half step.
        const CLASSES: [u16; 16] = [
            8, 65, 128, 129, 65, 8, 129, 128, 0, 255, 65, 64, 129, 130, 8, 65,
        ];
        let mut pattern = vec![0u8; 2048];
        for (i, class) in CLASSES.into_iter().enumerate() {
            let at = i / 4 * 256 + i % 4 * 2;
            pattern[at..at + 2].copy_from_slice(&class.to_le_bytes());
            // All other slices match the class-65 draw at every texel.
            pattern[1024 + at..1026 + at].copy_from_slice(&65u16.to_le_bytes());
        }
        let (upload, data) = host.upload_buffer(pattern.len() as u64).unwrap();
        // SAFETY: the buffer's mapping, as large as the pattern.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data, pattern.len()) };
        let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: kind,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 1024,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a buffer.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut made,
                    )
                    .unwrap();
            }
            made.unwrap()
        };
        let readback = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        // The colour target the draws cover: 4x4, 8 bits a texel.
        let target = {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 4,
                Height: 4,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT(61),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a texture.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        None,
                        &mut made,
                    )
                    .unwrap();
            }
            made.unwrap()
        };
        let rows_of = |format: i32| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT(format),
                Width: 4,
                Height: 4,
                Depth: 1,
                RowPitch: 256,
            },
        };
        // A texture's one subresource; rows of a buffer.
        let whole = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let rows = |buffer: &ID3D12Resource, placed: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| {
            D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: placed,
                },
            }
        };
        let (written, source, dest, tested, drawn) = (
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        let moved = crate::host::transition;

        // The class numbers into the twin, where a shader would write them.
        let fill = host.new_list().unwrap();
        // SAFETY: an open list and live resources.
        unsafe {
            let l = &fill.list;
            crate::barstat::rb(l, &[moved(&plane, written, dest)]);
            for slice in 0..u32::from(slices) {
                let mut layer = whole(&plane);
                layer.Anonymous.SubresourceIndex = slice;
                let mut footprint = rows_of(53);
                footprint.Offset = if slice == 0 { 0 } else { 1024 };
                l.CopyTextureRegion(&layer, 0, 0, 0, &rows(&upload, footprint), None);
            }
            crate::barstat::rb(l, &[moved(&plane, dest, written)]);
        }
        fill.close();
        host.execute(&[&fill]);

        // A list in which a shader writes the twins: closing it draws the
        // depth plane's twin into the plane.
        let list = host.new_list().unwrap();
        assert!(list.twin_use(depth, true, true));
        list.twins_written();
        list.close();
        host.execute(&[&list]);

        // The draws: a triangle over the target at the depth of a class,
        // as the title's lighting places its rectangles.
        const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants = 1, b0)"
cbuffer Drawn : register(b0) { uint number; };
[RootSignature(RS)]
float4 corner(uint i : SV_VertexID) : SV_Position {
    float z = float(number) * asfloat(0x37800080);
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, z, 1.0);
}
float4 lit() : SV_Target { return 1.0; }
"#;
        let vs = crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1")).unwrap();
        let ps = crate::host::compile(SOURCE, s!("lit"), s!("ps_5_1")).unwrap();
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 0xf;
        let mut formats = [DXGI_FORMAT(0); 8];
        formats[0] = DXGI_FORMAT(61);
        // SAFETY: plain creation; the description points at live data.
        let (signature, pipeline) = unsafe {
            let signature: ID3D12RootSignature =
                host.device.CreateRootSignature(0, &vs[..]).unwrap();
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&signature),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // As the title's lighting: test "equal", nothing written.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                    DepthFunc: D3D12_COMPARISON_FUNC_EQUAL,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                DSVFormat: DXGI_FORMAT(45),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState =
                host.device.CreateGraphicsPipelineState(&desc).unwrap();
            (signature, pipeline)
        };
        let state = host_copy(depth).unwrap().state.load(Relaxed);
        let state = D3D12_RESOURCE_STATES(state as i32);
        let colour = host.rtv(Some(&target), None);
        let depth_view = host.dsv(
            host_depth,
            Some(&D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: DXGI_FORMAT(45),
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV { ArraySize: 1, ..Default::default() },
                },
                ..Default::default()
            }),
        );
        let back = host.new_list().unwrap();
        // SAFETY: an open list and live resources and views.
        unsafe {
            let l = &back.list;
            if state != tested {
                crate::barstat::rb(l, &[moved(host_depth, state, tested)]);
            }
            l.ClearRenderTargetView(colour, &[0.0; 4], None);
            l.SetGraphicsRootSignature(&signature);
            l.SetPipelineState(&pipeline);
            l.OMSetRenderTargets(1, Some(&colour), false, Some(&depth_view));
            l.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 4.0,
                Height: 4.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            l.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            }]);
            l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(4));
            // Classes 65 and 129 are drawn; the others are not.
            for class in [65u32, 129] {
                l.SetGraphicsRoot32BitConstant(0, class, 0);
                l.DrawInstanced(3, 1, 0, 0);
            }
            crate::barstat::rb(l, &[moved(&target, drawn, source)]);
            let (to, from) = (rows(&readback, rows_of(61)), whole(&target));
            l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        let coverage: [u8; 16] = std::array::from_fn(|i| read[i / 4 * 256 + i % 4]);
        // SAFETY: the CPU has finished reading the mapped bytes.
        unsafe { readback.Unmap(0, Some(&D3D12_RANGE::default())) };
        let expected = CLASSES.map(|class| if matches!(class, 65 | 129) { 255 } else { 0 });
        assert_eq!(coverage, expected, "slice zero of {slices}");
        Some(())
    }

    #[test]
    fn committed_and_placed_resources_map_at_their_gpu_address() {
        let null = std::ptr::null();
        let mut committed = null;
        let hr = create_committed(
            null,
            &PROPERTIES,
            0,
            &buffer(256),
            0,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut committed,
        );
        assert_eq!(hr, S_OK);
        let mut data = std::ptr::null_mut();
        assert_eq!(
            slot::<Map>(committed, 0x40)(committed, 0, null.cast(), &mut data),
            S_OK
        );
        assert_eq!(slot::<Address>(committed, 0x58)(committed), data as u64);
        // SAFETY: the buffer is at least 256 zeroed bytes.
        assert_eq!(unsafe { *data.add(255) }, 0);
        assert_eq!(slot::<Release>(committed, 0x10)(committed), 0);

        let heap = heap(4 * KIB_64);
        let place = |offset, desc: &ResourceDesc, out: &mut This| {
            create_placed(
                null,
                heap,
                offset,
                desc,
                0,
                null.cast(),
                &RESOURCE_IIDS[0],
                out,
            )
        };
        let mut placed = null;
        assert_eq!(place(KIB_64, &buffer(KIB_64), &mut placed), S_OK);
        // SAFETY: a heap we made.
        let base = unsafe { (*heap.cast::<Heap>()).memory.ptr.as_ptr() } as u64;
        assert_eq!(slot::<Address>(placed, 0x58)(placed), base + KIB_64);
        let mut other = null;
        assert_eq!(
            place(4 * KIB_64, &buffer(1), &mut other),
            E_INVALIDARG,
            "past the end"
        );
        assert_eq!(
            place(100, &buffer(1), &mut other),
            E_INVALIDARG,
            "misaligned"
        );
        // The resource keeps the heap alive.
        assert_eq!(slot::<Release>(heap, 0x10)(heap), 1);
        assert_eq!(slot::<Release>(placed, 0x10)(placed), 0);
    }

    /// The first part of the sweep looks only at copies of placed textures
    /// the title fills, asked for once and not lately, and not written by the
    /// host; whether their memory went is asked of those alone.
    /// Under the soft budget the sweep is the card's; over it, copies idle
    /// five seconds go down to it, and never fewer than the card's rule lets go.
    #[test]
    fn past_the_soft_budget_idle_copies_go_down_to_it() {
        let gb = 1u64 << 30;
        assert_eq!(soft_keep(6 * gb, 7 * gb, (600_000, u64::MAX)), (600_000, u64::MAX));
        assert_eq!(soft_keep(9 * gb, 7 * gb, (600_000, u64::MAX)), (SOFT_IDLE_MS, 2 * gb));
        assert_eq!(soft_keep(9 * gb, 7 * gb, (1_500, 3 * gb)), (1_500, 3 * gb));
        assert_eq!(soft_keep(9 * gb, 7 * gb, (5_000, gb)), (5_000, 2 * gb));
    }

    #[test]
    fn streamed_out_candidates_are_idle_placed_filled_copies() {
        assert!(streamed_out_candidate(true, true, 7, true, false));
        // A texture object of its own: not streamed.
        assert!(!streamed_out_candidate(false, true, 7, true, false));
        // A render target or a texture shaders write: the host's contents.
        assert!(!streamed_out_candidate(true, false, 7, true, false));
        assert!(!streamed_out_candidate(true, true, 7, true, true));
        // Never asked for (no copy made yet) or asked for lately.
        assert!(!streamed_out_candidate(true, true, 0, true, false));
        assert!(!streamed_out_candidate(true, true, 7, false, false));
    }

    #[test]
    fn a_texture_of_another_shape_supersedes_one_at_its_address() {
        let bc7 = [3, 0, 0x10000, 0, 256, 0, 256, 9 << 16 | 1, 98, 1, 0, 0, 0, 0];
        let mut bc3 = bc7;
        bc3[8] = 77;
        bc3[7] = 11 << 16 | 1;
        bc3[2] = 0;
        bc3[13] = 0xdead;
        assert!(!other_shape(&bc7, &bc3));
        let mut wider = bc7;
        wider[4] = 512;
        assert!(other_shape(&bc7, &wider));
        let mut huge = bc7;
        huge[5] = 1;
        assert!(other_shape(&bc7, &huge));
        let mut taller = bc7;
        taller[6] = 128;
        assert!(other_shape(&bc7, &taller));
        let mut layers = bc7;
        layers[7] = 9 << 16 | 6;
        assert!(other_shape(&bc7, &layers));
    }

    #[test]
    fn a_superseded_copy_goes_once_idle_and_its_own_again_leaves_the_list() {
        use SupersededLook::{Later, Now, Out};
        assert_eq!(superseded_look(true, 7, true, false, true), Now);
        assert_eq!(superseded_look(true, 7, true, false, false), Later);
        assert_eq!(superseded_look(false, 7, true, false, true), Out);
        assert_eq!(superseded_look(true, 0, true, false, true), Out);
        assert_eq!(superseded_look(true, 7, false, false, true), Out);
        assert_eq!(superseded_look(true, 7, true, true, true), Out);
        assert_eq!(SUPERSEDED_IDLE_GONE_MS, 2_000);
        assert_eq!(SUPERSEDED_BACK_MS, 10_000);
    }

    #[test]
    fn texture_floor_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        assert_eq!(texture_floor_bytes(None), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(4 * GIB)), GIB);
        assert_eq!(texture_floor_bytes(Some(6 * GIB)), 6 * GIB / 4);
        assert_eq!(texture_floor_bytes(Some(8 * GIB)), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(12 * GIB)), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(24 * GIB)), 2 * GIB);
        assert_eq!(texture_floor_bytes(Some(32 * GIB)), 2 * GIB);
    }

    /// The texture queue's line: the budget less 768 MiB or 5 %, never under
    /// 90 % of it.
    #[test]
    fn room_line_follows_the_budget() {
        const MIB: u64 = 1 << 20;
        // 10,600 MB: 768 MiB free (92.8 %), not 1,060 MB.
        assert_eq!(line_for(10_600 * MIB), 9_832 * MIB);
        // 24 GB: 5 % free.
        assert_eq!(line_for(24_000 * MIB), 22_800 * MIB);
        // 6 GB: 90 % (768 MiB would be more than a tenth).
        assert_eq!(line_for(6_000 * MIB), 6_000 * MIB / 100 * 90);
        assert_eq!(line_for(0), 0);
    }

    /// A copy of title memory fits while the use with it stays at the texture queue's line.
    #[test]
    fn copies_stop_at_the_texture_line() {
        const MIB: u64 = 1 << 20;
        // 8 GB card (6,934 MB budget): the line is 90 %, 6,240 MB, not 97 % (6,726 MB).
        let budget = 6_934 * MIB;
        let line = line_for(budget);
        assert_eq!(line, budget / 100 * 90);
        assert!(under_line(line, 5_000 * MIB, 256 * MIB));
        assert!(under_line(line, line - 64 * MIB, 64 * MIB));
        assert!(!under_line(line, line - 64 * MIB, 64 * MIB + 1));
        // Where the old gate (97 %) still said yes.
        assert!(!under_line(line, 6_500 * MIB, 64 * MIB));
        // 16 GB card (14,000 MB budget): the line is 13,232 MB, 348 MB under 97 %; typical sizes decide as before.
        let line = line_for(14_000 * MIB);
        assert_eq!(line, 13_232 * MIB);
        assert!(under_line(line, 8_000 * MIB, 768 * MIB));
        assert!(under_line(line, 12_000 * MIB, 256 * MIB));
        assert!(!under_line(line, 13_300 * MIB, 64 * MIB));
        assert!(!under_line(0, 0, 1));
    }

    #[test]
    fn unsupported_frame_generation_uses_the_conservative_texture_limit() {
        const MIB: u64 = 1 << 20;
        let budget = 5_221 * MIB;
        assert_eq!(room_line_for(budget, Some(86), true, (false, false, false)), budget / 100 * 80);
        assert_eq!(room_line_for(budget, Some(86), true, (true, false, false)), budget / 100 * 86);
        assert_eq!(room_line_for(budget, Some(86), false, (false, false, false)), budget / 100 * 86);
        // 16 GB class budget: fixed 1792 MiB reserve gives ~12.7 GB instead of flat 80% (~11.6 GB),
        // while a manual percent without `VICTORY_FRAMEGEN_ROOM_RESERVE` is obeyed verbatim.
        let budget_16g = 14_500 * MIB;
        assert_eq!(room_line_for(budget_16g, Some(80), true, (true, false, true)), budget_16g - 1792 * MIB);
        assert_eq!(room_line_for(budget_16g, Some(80), false, (true, false, true)), budget_16g / 100 * 80);
    }

    #[test]
    fn the_frame_generation_share_goes_once_dlss_frame_generation_has_presented() {
        const MIB: u64 = 1 << 20;
        let budget = 14_033 * MIB;
        assert_eq!(room_line_for(budget, Some(80), true, (true, false, true)), budget - 1792 * MIB);
        assert_eq!(
            room_line_for(budget, Some(80), true, (true, true, true)),
            (budget - 1280 * MIB).min(budget / 100 * 90)
        );
        assert_eq!(room_line_for(budget, Some(80), true, (true, true, false)), line_for(budget));
        assert_eq!(room_line_for(budget, None, false, (true, true, false)), line_for(budget));
        // A percent the player set (the launcher then sets no share) holds.
        assert_eq!(room_line_for(budget, Some(80), false, (true, true, true)), budget / 100 * 80);
    }

    /// The room kept for render targets goes once the world's targets are
    /// made and have stopped growing, and comes back when they grow again.
    #[test]
    fn room_for_targets_is_given_up_once_they_settle() {
        const MIB: u64 = 1 << 20;
        let most = 3072 * MIB;
        // Before the world: kept, however long.
        assert_eq!(targets_kept(most, 652 * MIB, 300_000, 20_000), 2420 * MIB);
        // On 8 GB GPUs / Series S / DLSS, world targets settle around 1,185-1,450 MB.
        assert_eq!(targets_kept(most, 1185 * MIB, 25_000, 20_000), 0);
        // The world's first frames: still growing.
        assert_eq!(targets_kept(most, 2083 * MIB, 5_000, 20_000), 989 * MIB);
        // Settled: nothing kept.
        assert_eq!(targets_kept(most, 2432 * MIB, 20_000, 20_000), 0);
        // The 1706x960 Quality render scale settles below half the reserve.
        // It still made its targets, so the unused part goes back; otherwise
        // every texture that has never been uploaded is refused at the
        // whole-card budget and its slot draws black.
        assert_eq!(targets_kept(most, 1402 * MIB, 60_000, 20_000), 0);
        assert_eq!(targets_kept(most, 1402 * MIB, 5_000, 20_000), 1670 * MIB);
        // `VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS=0`: kept as before.
        assert_eq!(targets_kept(most, 2432 * MIB, 600_000, 0), 640 * MIB);

        // Growth of 64 MiB restarts the clock; less does not.
        assert_eq!(targets_seen(2000 * MIB, 1_000, 2050 * MIB, 9_000), (2000 * MIB, 1_000));
        assert_eq!(targets_seen(2000 * MIB, 1_000, 2064 * MIB, 9_000), (2064 * MIB, 9_000));
        // A fall lowers the record without restarting it, so growing back
        // counts as growth.
        let (last, since) = targets_seen(2400 * MIB, 1_000, 1000 * MIB, 9_000);
        assert_eq!((last, since), (1000 * MIB, 1_000));
        assert_eq!(targets_seen(last, since, 2400 * MIB, 30_000), (2400 * MIB, 30_000));
    }

    /// The room kept for render targets follows the most they have held,
    /// not a flat 3,072 MB.
    #[test]
    fn room_for_targets_follows_their_peak() {
        const MIB: u64 = 1 << 20;
        let most = 3072 * MIB;
        // The SeriesS profile on an 8 GB card: the targets stay at 390 MB,
        // and 195 MB is kept where the flat reserve kept 2,682 MB.
        assert_eq!(targets_kept_from_peak(most, 390 * MIB, 390 * MIB, 0, 20_000), 195 * MIB);
        // Once settled past the timeout, the unused headroom drops to 0.
        assert_eq!(targets_kept_from_peak(most, 390 * MIB, 390 * MIB, 20_000, 20_000), 0);
        // A world's first frames: half as much again as their peak so far.
        assert_eq!(targets_kept_from_peak(most, 650 * MIB, 650 * MIB, 10_000, 20_000), 325 * MIB);
        // 1440p: the peak passes what the switch allows; never more than it.
        assert_eq!(targets_kept_from_peak(most, 2900 * MIB, 2900 * MIB, 0, 20_000), 172 * MIB);
        // A scene's targets given back: the peak still holds what they may want.
        assert_eq!(targets_kept_from_peak(most, 0, 2900 * MIB, 30_000, 20_000), most);
        // Nothing made yet: at least 256 MiB.
        assert_eq!(targets_kept_from_peak(most, 0, 0, 30_000, 20_000), 256 * MIB);
    }

    #[test]
    fn framegen_room_line_scales_headroom_with_vram_budget() {
        const MIB: u64 = 1 << 20;
        // 8 GB GPU (~7,373 MiB DXGI budget): 7,373 - 1,792 = 5,581 MiB (~75.7%, within [74%, 86%]).
        let b8 = 7373 * MIB;
        assert_eq!(super::fg_line_for(b8, true), b8 - 1792 * MIB);
        assert_eq!(super::fg_line_for(b8, false), b8 - 1280 * MIB);
        // 12 GB GPU (~11,059 MiB budget): 11,059 - 1,792 = 9,267 MiB (~83.8%).
        let b12 = 11_059 * MIB;
        assert_eq!(super::fg_line_for(b12, true), b12 - 1792 * MIB);
        assert_eq!(super::fg_line_for(b12, false), b12 / 100 * 88);
        // 16 GB GPU (13,966 MiB budget): clamped to 86% (12,010 MiB, leaving ~1,956 MiB below budget).
        let b16 = 13_966 * MIB;
        assert_eq!(super::fg_line_for(b16, true), b16 / 100 * 86);
        assert!(b16 - super::fg_line_for(b16, true) >= 1792 * MIB);
    }

    /// A placed texture viewed from a later level has a host copy of that
    /// and the smaller levels; a view from an earlier one gets another.
    #[cfg(windows)]
    #[test]
    fn a_placed_texture_is_kept_from_the_level_viewed() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        if crate::host::host().is_none() || !held_only() {
            return;
        }
        // 256x256 BC7, nine levels, 4 KiB blocks.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = placed_bytes(&desc).unwrap();
        let part = placed_bytes_from(&desc, 2).unwrap();
        assert!(part * 8 < whole, "{part} of {whole}");
        assert_eq!(placed_bytes_from(&desc, 0), Some(whole));
        // SAFETY: memory of our own that stays.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let texture = texture_at(at as u64, &desc).unwrap();
        want_level(texture, 2);
        let copy = host_copy(texture).unwrap();
        // SAFETY: a live texture.
        let d = unsafe { copy.texture.GetDesc() };
        assert_eq!((copy.base, d.Width, d.Height, d.MipLevels), (2, 64, 64, 7));
        want_level(texture, 5);
        assert_eq!(host_copy(texture).unwrap().serial, copy.serial);
        want_level(texture, 0);
        let more = host_copy(texture).unwrap();
        // SAFETY: as above.
        let d = unsafe { more.texture.GetDesc() };
        assert_eq!((more.base, d.Width, d.MipLevels), (0, 256, 9));
        assert!(more.serial != copy.serial && more.grown.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[cfg(windows)]
    #[test]
    fn first_upload_charges_the_actual_allocation() {
        let mib = 1 << 20;
        let budget = 7031 * mib;
        let near = Some([budget, budget - 32 * mib, 0, 0]);
        assert!(!super::first_upload_growth_fits(near, 64 * mib));
        assert!(super::first_upload_growth_fits(near, mib));
        let over = Some([budget, 8844 * mib, 0, 0]);
        assert!(!super::first_upload_growth_fits(over, 64 * mib));
        assert!(!super::first_upload_growth_fits(over, mib));
        assert!(super::first_upload_growth_fits(None, 64 * mib));
    }

    #[cfg(windows)]
    #[test]
    fn first_upload_deferral_does_not_mark_later_allocations() {
        use super::FirstUploadBudget;
        assert!(FirstUploadBudget::lock_growth().is_none());
        {
            let _budget = FirstUploadBudget::new();
            FirstUploadBudget::defer(64 << 20);
            assert!(FirstUploadBudget::deferred());
        }
        assert!(!FirstUploadBudget::deferred());
        assert!(FirstUploadBudget::lock_growth().is_none());
    }

    /// Once render targets settle, their reserve must stop vetoing the first
    /// upload of a slot that still draws black. The whole-card guard stays.
    #[test]
    fn first_upload_decision_lets_settled_targets_stop_vetoing_faces() {
        const MIB: u64 = 1 << 20;
        let budget = 6794 * MIB;
        let used = 5842 * MIB;
        let blocks = 539 * MIB;
        let buffers = 149 * MIB;
        let targets = 0;
        let counted = used.saturating_sub(blocks) + buffers + targets;
        let filled = 5023 * MIB;
        let reserve = 12 * MIB;
        let ceiling = super::room_line(budget).saturating_add(128 * MIB).min(budget / 100 * 80);
        assert!(filled + reserve < ceiling, "{filled} + {reserve} >= {ceiling}");
        assert!(counted + reserve < budget, "{counted} + {reserve} >= {budget}");
        assert_eq!(
            super::first_upload_decision(
                Some([budget, used, blocks, buffers]),
                reserve,
                false,
                false,
                128,
                filled,
                counted,
                blocks,
                blocks,
                None,
            ),
            super::FirstUpload::Allow
        );
    }

    /// Replays the fresh retest's 00:06:25 room line exactly. The world's
    /// targets had settled at 1,402 MiB, below the old half-of-3,072 floor,
    /// so 1,532 MiB was still counted as kept for them. That alone pushed the
    /// old whole-card sum over the budget and refused 53,235 first uploads in
    /// five seconds. A placed texture of one MiB fits in the 468 MiB of free
    /// texture blocks, so it commits no new card memory and must not be refused
    /// for a reserve that is not spent.
    #[test]
    fn settled_targets_were_the_whole_card_veto_in_the_fresh_retest() {
        const MIB: u64 = 1 << 20;
        let budget = 6729 * MIB;
        let used = 5717 * MIB;
        let blocks = 468 * MIB;
        let buffers = 158 * MIB;
        let filled = 1707 * MIB;
        let reserve = MIB;
        let old_targets = 1532 * MIB;
        let counted_old = used - blocks + buffers + old_targets;
        let counted_new = used - blocks + buffers + super::targets_kept(
            3072 * MIB,
            1402 * MIB,
            60_000,
            20_000,
        );
        assert!(counted_old >= budget, "{counted_old} < {budget}");
        assert!(counted_new < budget, "{counted_new} >= {budget}");
        assert_eq!(
            super::first_upload_decision(
                Some([budget, used, blocks, buffers]),
                reserve,
                false,
                false,
                128,
                filled,
                counted_old,
                blocks,
                blocks,
                None,
            ),
            super::FirstUpload::Allow
        );
        assert_eq!(
            super::first_upload_decision(
                Some([budget, used, blocks, buffers]),
                reserve,
                false,
                false,
                128,
                filled,
                counted_new,
                blocks,
                blocks,
                None,
            ),
            super::FirstUpload::Allow
        );
        // The guard is not gone: a texture that needs a new block and would
        // take the card past its budget is still refused.
        let big = blocks + (budget - used) + 1;
        assert!(big > blocks && used + (big - blocks) >= budget);
        assert_eq!(
            super::first_upload_decision(
                Some([budget, used, blocks, buffers]),
                big,
                false,
                false,
                128,
                filled,
                counted_new,
                blocks,
                blocks,
                None,
            ),
            super::FirstUpload::WholeCard
        );
    }

    /// The 00:47:46 line of the latest retest: the card was already over its
    /// budget, but 893 MiB of the texture heaps were free. Small first uploads
    /// were refused at the whole-card budget in that window while their faces
    /// drew black, though a placed texture would not have grown the card's use.
    #[test]
    fn a_full_card_with_free_texture_blocks_still_admits_faces() {
        const MIB: u64 = 1 << 20;
        let budget = 7070 * MIB;
        let used = 7743 * MIB;
        let free_blocks = 893 * MIB;
        let buffers = 59 * MIB;
        let targets = 407 * MIB;
        let filled = 1922 * MIB;
        let reserve = MIB;
        let counted = used - free_blocks + buffers + targets;
        assert!(used >= budget && free_blocks >= reserve);
        assert_eq!(
            super::first_upload_decision(
                Some([budget, used, 0, 0]),
                reserve,
                false,
                false,
                128,
                filled,
                counted,
                free_blocks,
                free_blocks,
                None,
            ),
            super::FirstUpload::Allow
        );
        // The window's cap is the free blocks, not zero from `budget - counted`.
        let cap = super::first_upload_headroom_from(
            Some([budget, used, 0, 0]),
            128,
            filled,
            counted,
            free_blocks,
        );
        assert_eq!(cap, free_blocks);
    }

    /// Issue #1496, the T+16 min line on a 16 GB card: 17,043 MiB in use
    /// against a 14,767 MiB budget, 16 MiB "free" in texture blocks, 9,708 MiB
    /// in texture copies. That free figure counts pieces still resting
    /// (pool.rs `REST`) and scattered small ranges, so a 256 KiB first upload
    /// "fit" and the pool made a new 64 MiB block for it: 71,820 allowed, 0
    /// refused at the whole card. The live allocations alone exceed the
    /// budget, so even an upload that fits an existing range must wait.
    #[test]
    fn a_card_still_over_budget_after_free_ranges_waits_for_reclaim() {
        const MIB: u64 = 1 << 20;
        let budget = 14767 * MIB;
        let used = 17043 * MIB;
        let free_blocks = 16 * MIB;
        let filled = 9708 * MIB;
        let reserve = 256 << 10;
        let decide = |widest| {
            super::first_upload_decision(
                Some([budget, used, 0, 0]),
                reserve,
                false,
                false,
                128,
                filled,
                0,
                free_blocks,
                widest,
                None,
            )
        };
        assert_eq!(decide(64 << 10), super::FirstUpload::WholeCard);
        assert_eq!(decide(reserve), super::FirstUpload::WholeCard);
        assert_eq!(super::first_upload_headroom_from(Some([budget, used, 0, 0]), 128, filled, 0, free_blocks), 0);
    }

    #[test]
    fn only_a_known_placement_can_use_pool_space_over_budget() {
        const MIB: u64 = 1 << 20;
        let budget = 14_491 * MIB;
        let free = 750 * MIB;
        let decide = |used, reserve| {
            super::first_upload_decision(Some([budget, used, 0, 0]), reserve, false, false, 128, 9_722 * MIB, 0, free, free, None)
        };
        assert_eq!(decide(17_463 * MIB, MIB), super::FirstUpload::WholeCard);
        assert_eq!(decide(budget + MIB, 1), super::FirstUpload::WholeCard);
        assert_eq!(decide(budget + MIB, MIB), super::FirstUpload::Allow);
        assert_eq!(decide(budget - 2 * MIB, 1), super::FirstUpload::Allow);
    }

    /// After the stale reserve is gone, the fresh retest still held 25,717
    /// first uploads at 00:09:20 though every hard guard said `Allow`. The
    /// flat 128 MiB window cap was the only remaining gate; the real headroom
    /// under the 80% ceiling and the budget was 957 MiB. The window now uses
    /// that headroom unless the user set an explicit cap.
    #[test]
    fn first_upload_window_uses_the_hard_ceiling_headroom_from_the_retest() {
        const MIB: u64 = 1 << 20;
        let budget = 7029 * MIB;
        let used = 6072 * MIB;
        let filled = 1831 * MIB;
        assert_eq!(
            super::first_upload_headroom_from(Some([budget, used, 0, 0]), 128, filled, 0, 0),
            957 * MIB - 1
        );
        // The old flat cap would have let only 128 MiB through, 87% less.
        const { assert!(128 * MIB * 7 < 957 * MIB) };
    }

    /// The cap on texture copies: 1 GB by default on a PC of under 24 GB of RAM,
    /// none elsewhere; `VICTORY_TEXTURE_CAP_MB` sets it or (0, or not a number)
    /// takes it off.
    #[test]
    fn small_hosts_hold_texture_copies_to_1_gb() {
        const MIB: u64 = 1 << 20;
        assert_eq!(super::texture_cap_for(true, None), Some(1024 * MIB));
        assert_eq!(super::texture_cap_for(false, None), None);
        assert_eq!(super::texture_cap_for(true, Some("0")), None);
        assert_eq!(super::texture_cap_for(true, Some(" 3072 ")), Some(3072 * MIB));
        assert_eq!(super::texture_cap_for(false, Some("1536")), Some(1536 * MIB), "asked on a large PC");
        assert_eq!(super::texture_cap_for(true, Some("lots")), None);
    }

    /// Replays the 2026-11-30 17:59:58 driving room line: 14,287 MiB in use of
    /// a 14,420 MiB budget with 1,865 MiB free in already-allocated texture
    /// blocks. Charging free pool space to non-texture card memory (`others`)
    /// collapsed the dynamic cap below `total` and refused 15,960–30,543 first
    /// uploads per 5 s as `ExplicitBudget`.
    #[test]
    fn dynamic_texture_cap_excludes_free_texture_pool_blocks_from_others() {
        const MIB: u64 = 1 << 20;
        let memory = Some([14_420 * MIB, 14_287 * MIB, 0, 0]);
        let keep = 512 * MIB;
        let total = 5_800 * MIB;
        let free_blocks = 1_865 * MIB;
        let cap = super::dynamic_texture_cap_for(memory, keep, total, free_blocks).unwrap();
        assert!(cap > total + 1_000 * MIB, "cap {cap} should admit first uploads into free pool blocks");
        let exhausted = super::dynamic_texture_cap_for(memory, keep, total, 100 * MIB).unwrap();
        assert!(exhausted < total, "when live allocations leave under 512 MiB, cap {exhausted} binds below {total}");
        assert_eq!(super::dynamic_texture_cap_for(memory, 0, total, free_blocks), None);
    }

    /// Replays the 2026-11-30 21:31:44 line: 14,127 MiB in use of 14,173 MiB
    /// budget, 314 MiB free in pool blocks, 4,997 MiB texture copies. Both
    /// first-upload pool reuse and small-mip fallbacks must remain admissible
    /// when a free pool block holds them at zero new VRAM cost, and sampled
    /// cold eviction must wait until live VRAM actually exceeds budget.
    #[test]
    fn pool_reuse_and_cold_eviction_avoid_texture_lockout_under_tight_vram() {
        const MIB: u64 = 1 << 20;
        let memory = Some([14_173 * MIB, 14_127 * MIB, 0, 0]);
        let free_blocks = 314 * MIB;
        let total = 4_997 * MIB;
        let keep = 512 * MIB;

        // Upload fits in existing widest_free block -> allowed at zero new VRAM.
        assert!(super::dynamic_texture_cap_allows(memory, keep, total, free_blocks, 4 * MIB, || 16 * MIB));
        // Upload needs a new pool block -> still blocked by keep_free reserve.
        assert!(!super::dynamic_texture_cap_allows(memory, keep, total, free_blocks, 4 * MIB, || 2 * MIB));

        // Past 97% (13,812 >= 13,747 MiB): small copies still fit inside a free pool range.
        assert!(!super::small_under_ceiling_for(memory, free_blocks));
        assert!(super::small_room_for(memory, free_blocks, 16 * MIB, 256 << 10));
        assert!(!super::small_room_for(memory, free_blocks, 128 << 10, 256 << 10));

        // Under budget (`used - free_blocks < budget`): emergency cold eviction stays off.
        assert!(!super::emergency_cold_enabled(false, true, true));
        assert!(super::emergency_cold_enabled(true, true, true));
        assert!(!super::emergency_cold_enabled(true, true, false));
    }

    #[test]
    fn small_room_blocks_allocations_over_budget_and_clamps_active_fg() {
        const MIB: u64 = 1 << 20;
        // Live 2026-12-01 failure replay: 17,525 MiB in use of 14,264 MiB budget with 270 MiB free.
        let over_budget = Some([14_264 * MIB, 17_525 * MIB, 0, 0]);
        assert!(!super::small_room_for(over_budget, 270 * MIB, 64 * MIB, 256 << 10));
        assert!(!super::small_room_for_fg(over_budget, 270 * MIB, 64 * MIB, 256 << 10, true));

        // Active FG enforces 92% ceiling for new 64 MiB blocks, while allowing free-range reuse below 100%.
        let fg_tight = Some([14_300 * MIB, 13_400 * MIB, 0, 0]);
        assert!(!super::small_under_ceiling_for_fg(fg_tight, 100 * MIB, true));
        assert!(super::small_under_ceiling_for_fg(fg_tight, 100 * MIB, false));
        assert!(super::small_room_for_fg(fg_tight, 100 * MIB, 16 * MIB, 256 << 10, true));
        assert!(!super::small_room_for_fg(fg_tight, 100 * MIB, 128 << 10, 256 << 10, true));
    }

    /// A face over the card's line may pass the small host's cap by the allowance
    /// and no more: the 2 GB cap, a face of 1 MiB, the card as 2026-11-29's run had it.
    #[test]
    fn a_first_upload_passes_the_cap_by_the_allowance_alone() {
        const MIB: u64 = 1 << 20;
        let memory = Some([6901 * MIB, 6612 * MIB, 6502 * MIB, 5562 * MIB]);
        let cap = Some(2048 * MIB);
        let decide = |filled: u64| super::first_upload_decision(memory, MIB, false, false, 128, filled, 0, 512 * MIB, 512 * MIB, cap);
        assert_eq!(decide(2048 * MIB), super::FirstUpload::Allow, "at the cap: the allowance");
        assert_eq!(decide(2175 * MIB), super::FirstUpload::FilledCeiling, "past the cap and its allowance");
        // Without the cap the card's own ceiling (80 % of the budget) is the bound.
        assert_eq!(
            super::first_upload_decision(memory, MIB, false, false, 128, 2175 * MIB, 0, 512 * MIB, 512 * MIB, None),
            super::FirstUpload::Allow
        );
    }

    #[test]
    fn first_upload_cost_is_counted_once_at_the_card_budget_boundary() {
        const MIB: u64 = 1 << 20;
        let budget = 4096 * MIB;
        let memory = Some([budget, budget - 1, 0, 0]);
        let free = 10 * MIB;
        let filled = 100 * MIB;
        let decide = |bytes, widest| {
            super::first_upload_decision(memory, bytes, false, false, 128, filled, 0, free, widest, None)
        };
        assert_eq!(decide(free, free), super::FirstUpload::Allow);
        assert_eq!(decide(free + 1, free), super::FirstUpload::WholeCard);
        let cap = super::first_upload_headroom_from(memory, 128, filled, 0, free);
        assert_eq!(cap, free, "the pass still has to charge the accepted upload");
    }

    /// Each guard that can refuse a never-uploaded slot is named, so a log
    /// can say whether the ceiling, the whole card, or a switch held it back.
    #[test]
    fn first_upload_decision_names_the_bound_that_refused_it() {
        const MIB: u64 = 1 << 20;
        let budget = 7051 * MIB;
        let memory = Some([budget, 6172 * MIB, 539 * MIB, 149 * MIB]);
        let ceiling = super::room_line(budget).saturating_add(128 * MIB).min(budget / 100 * 80);
        assert_eq!(
            super::first_upload_decision(memory, 0, false, true, 128, 0, 0, 0, 0, None),
            super::FirstUpload::ExplicitBudget
        );
        assert_eq!(
            super::first_upload_decision(None, 0, false, false, 128, 0, 0, 0, 0, None),
            super::FirstUpload::NoMemory
        );
        assert_eq!(
            super::first_upload_decision(memory, 0, false, false, 0, 0, 0, 0, 0, None),
            super::FirstUpload::AllowanceOff
        );
        assert_eq!(
            super::first_upload_decision(memory, 0, false, false, 128, ceiling, 0, 0, 0, None),
            super::FirstUpload::FilledCeiling
        );
        // 880 MiB past the 6,172 MiB in use needs a new block and reaches the
        // 7,051 MiB budget; a byte that fits in free blocks would not.
        assert_eq!(
            super::first_upload_decision(memory, 880 * MIB, false, false, 128, 0, 0, 0, 0, None),
            super::FirstUpload::WholeCard
        );
        assert_eq!(
            super::first_upload_decision(memory, 0, true, false, 128, ceiling, budget, 0, 0, None),
            super::FirstUpload::Allow
        );
    }

    #[test]
    fn the_room_log_honours_the_texture_floor() {
        const MIB: u64 = 1 << 20;
        let (budget, used) = (6_910 * MIB, 5_494 * MIB);
        let credited = (5_494 - 873 + 115 + 629) * MIB < 5_272 * MIB;
        assert!(!credited);
        assert_eq!(
            super::room_status_for(budget, used, 1_238 * MIB, credited, true),
            "room for ordinary uploads (under the automatic texture floor)",
        );
        let floor = super::texture_floor_bytes(Some(budget));
        assert_eq!(
            super::room_status_for(budget, used, floor - 1, credited, true),
            "room for ordinary uploads (under the automatic texture floor)",
        );
        assert_eq!(
            super::room_status_for(budget, used, floor, credited, true),
            "no room for ordinary uploads",
        );
    }

    #[test]
    fn the_room_log_honours_the_raw_budget_margin() {
        const MIB: u64 = 1 << 20;
        let budget = 6_910 * MIB;
        let used = budget - super::REAL_MARGIN;
        let filled = 2_000 * MIB;
        let credited = (used - 2_300 * MIB + 744 * MIB) < 5_272 * MIB;
        assert!(credited);
        assert_eq!(
            super::room_status_for(budget, used - 1, filled, credited, true),
            "room for ordinary uploads",
        );
        assert_eq!(
            super::room_status_for(budget, used, filled, credited, true),
            "no room for ordinary uploads (raw use near or over the DXGI budget)",
        );
        assert_eq!(
            super::room_status_for(budget, used, filled, credited, false),
            "room for ordinary uploads",
        );
    }

    #[test]
    fn framegen_whole_card_headroom_reserves_eight_percent_for_new_blocks() {
        const MIB: u64 = 1024 * 1024;
        let budget = 14_366 * MIB;
        let fg_limit = super::whole_card_budget(budget, true);
        assert_eq!(fg_limit, budget / 100 * 92);
        assert_eq!(super::whole_card_budget(budget, false), budget);

        // The last gameplay window was above the FG reserve, below the DXGI
        // budget, and still had 1,621 MiB free in its allocated texture blocks.
        let budget_now = 14_200 * MIB;
        let used_now = 13_432 * MIB;
        let free_now = 1_621 * MIB;
        let card_limit = super::whole_card_budget(budget_now, true);
        let decide = |largest| {
            super::first_upload_decision_with_card_budget(
                Some([budget_now, used_now, 0, 0]), MIB, false, false, 128,
                5_415 * MIB, 0, free_now, largest, card_limit, None,
            )
        };
        assert_eq!(decide(2 * MIB), super::FirstUpload::Allow);
        assert_eq!(decide(MIB / 2), super::FirstUpload::WholeCard);

        let used = fg_limit - 10 * MIB;
        let free_blocks = 128 * MIB;
        let memory = Some([budget, used, 0, 0]);
        let filled = 7_500 * MIB;

        // Fits in existing free texture blocks (`new_card_bytes == 0`): allowed.
        assert_eq!(
            super::first_upload_decision_with_card_budget(
                memory,
                64 * MIB,
                false,
                false,
                128,
                filled,
                0,
                free_blocks,
                64 * MIB,
                fg_limit,
                None,
            ),
            super::FirstUpload::Allow
        );

        // Exceeds free blocks by 16 MiB and pushes past the 92% FG whole-card limit.
        assert_eq!(
            super::first_upload_decision_with_card_budget(
                memory,
                free_blocks + 16 * MIB,
                false,
                false,
                128,
                filled,
                0,
                free_blocks,
                free_blocks,
                fg_limit,
                None,
            ),
            super::FirstUpload::WholeCard
        );

        // Headroom reflects free_blocks + (fg_limit - used) - 1 = 128 + 10 MiB - 1.
        assert_eq!(
            super::first_upload_headroom_with_card_budget(
                memory,
                64 * MIB,
                128,
                filled,
                0,
                free_blocks,
                fg_limit,
            ),
            138 * MIB - 1
        );
    }

    /// Fork PR #1336 (CwWwWwW, f8fab6fb): the source a placed view aliases
    /// is held while the caller copies it: the title may let go of its own
    /// reference between the lookup and the copy (or a recording thread
    /// may), and the copy still needs it.
    #[cfg(windows)]
    #[test]
    fn an_alias_source_is_held_after_the_title_releases_it() {
        use std::sync::atomic::Ordering::Relaxed;

        struct ResourceGuard(This);
        impl ResourceGuard {
            fn release_now(&mut self) -> u32 {
                let ptr = std::mem::replace(&mut self.0, std::ptr::null());
                if ptr.is_null() { 0 } else { resource_release(ptr) }
            }
        }
        impl Drop for ResourceGuard {
            fn drop(&mut self) {
                let _ = self.release_now();
            }
        }

        let Some(_host) = crate::host::host() else {
            return;
        };
        let null = std::ptr::null();
        let mut raw_source = null;
        let mut raw_view = null;
        let source_desc = ResourceDesc {
            flags: 4,
            ..texture(4, 4, 42, 1)
        };
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &source_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_source),
            S_OK
        );
        let mut source = ResourceGuard(raw_source);
        assert_eq!(
            create_at_address(null, resource(source.0).data() as u64, &texture(4, 4, 67, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_view),
            S_OK
        );
        let mut view = ResourceGuard(raw_view);
        resource(view.0).host.placed.store(true, Relaxed);
        assert!(is_aliased(view.0), "the lookup alone finds it too");
        let held = alias_of(view.0).expect("an alias source");
        assert_eq!(held.get(), source.0);
        let source_addr = source.0 as usize;
        // The title lets go: the pin, not the title's reference, keeps the
        // source (and the copy about to be made from it) alive.
        assert_eq!(source.release_now(), 1);
        assert!(is_aliased(view.0), "the pinned source is still live");
        assert!(host_resource(held.get()).is_some(), "a held source is still copyable");
        assert!(textures().contains(&source_addr), "the held source is not freed");
        drop(held);
        assert!(!textures().contains(&source_addr), "the last reference frees it");
        assert!(!is_aliased(view.0));
        assert!(alias_of(view.0).is_none());
        assert_eq!(view.release_now(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn is_aliased_ignores_dying_target_with_zero_refcount() {
        use std::sync::atomic::Ordering::Relaxed;

        struct ResourceGuard(This);
        impl ResourceGuard {
            fn release_now(&mut self) -> u32 {
                let ptr = std::mem::replace(&mut self.0, std::ptr::null());
                if ptr.is_null() { 0 } else { resource_release(ptr) }
            }
        }
        impl Drop for ResourceGuard {
            fn drop(&mut self) {
                let _ = self.release_now();
            }
        }

        struct RefRestore(This);
        impl Drop for RefRestore {
            fn drop(&mut self) {
                crate::object::add_ref(self.0);
            }
        }

        let null = std::ptr::null();
        let mut raw_source = null;
        let mut raw_view = null;
        let source_desc = ResourceDesc {
            flags: 4,
            ..texture(4, 4, 42, 1)
        };
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &source_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_source),
            S_OK
        );
        let mut source = ResourceGuard(raw_source);
        assert_eq!(
            create_at_address(null, resource(source.0).data() as u64, &texture(4, 4, 67, 1), 0, null.cast(), &RESOURCE_IIDS[0], &mut raw_view),
            S_OK
        );
        let mut view = ResourceGuard(raw_view);
        resource(view.0).host.placed.store(true, Relaxed);
        assert!(is_aliased(view.0));
        {
            // Simulate the window between `release_boxed` dropping `refs` to 0
            // and `Resource::drop` removing the entry from `TARGETS_AT`.
            assert_eq!(crate::object::release(source.0), 0);
            let _restore = RefRestore(source.0);
            assert!(!is_aliased(view.0), "dying target must not appear aliased");
            assert!(alias_of(view.0).is_none(), "dying target must not be pinned");
        }
        assert!(is_aliased(view.0));
        assert_eq!(source.release_now(), 0);
        assert_eq!(view.release_now(), 0);
    }

    /// A target the title made another target at the same memory after is
    /// told apart from the newest one there, and both count as made and as
    /// released (the memory line's census, #791).
    #[test]
    fn a_target_with_a_newer_one_at_its_memory_is_superseded() {
        use std::sync::atomic::Ordering::Relaxed;

        let Some(_host) = crate::host::host() else {
            return;
        };
        let null = std::ptr::null();
        // Unordered access: a texture the host writes, not one the title fills.
        let target = ResourceDesc { flags: 4, ..texture(4, 4, 28, 1) };
        assert!(!fills(&target));
        let [made, released] = TARGET_TEXTURES.each_ref().map(|n| n.load(Relaxed));
        let (mut older, mut newer) = (null, null);
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut older),
            S_OK
        );
        let at = resource(older).data() as u64;
        assert_eq!(
            create_at_address(null, at, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut newer),
            S_OK
        );
        let newest = TARGETS_AT.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(superseded(&newest, older as usize, at), "the older one");
        assert!(!superseded(&newest, newer as usize, at), "the newest one");
        assert!(!superseded(&newest, older as usize, at + 4096), "no target there");
        // (Other tests make and release textures meanwhile: at least ours.)
        assert!(TARGET_TEXTURES[0].load(Relaxed) >= made + 2);
        resource_release(newer);
        resource_release(older);
        assert!(TARGET_TEXTURES[1].load(Relaxed) >= released + 2);
    }

    #[test]
    fn texture_bytes_sizes_textures_and_skips_buffers_and_null() {
        let null = std::ptr::null();
        assert_eq!(texture_bytes(null), None, "null resource has no texture footprint");

        let tex_desc = texture(64, 64, 28, 1);
        let expected = footprint(&tex_desc).map(|f| f.size);
        assert!(expected.is_some_and(|n| n >= 64 * 64 * 4));
        let mut tex = null;
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &tex_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut tex),
            S_OK
        );
        assert_eq!(texture_bytes(tex), expected);
        resource_release(tex);

        let buf_desc = ResourceDesc { dimension: BUFFER, width: 4096, height: 1, depth_or_array_size: 1, mip_levels: 1, ..tex_desc };
        let mut buf = null;
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &buf_desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut buf),
            S_OK
        );
        assert_eq!(texture_bytes(buf), None, "buffers must not report a texture footprint");
        resource_release(buf);
    }

    #[test]
    fn idle_sweep_policy_keeps_vram_eviction_active_under_host_pressure() {
        // Neither card nor host pressured: card's relaxed 10-minute rule.
        assert_eq!(idle_sweep_policy(None, (600_000, u64::MAX)), (600_000, u64::MAX, false));

        // Only host pressured: unmapped-only sweep at host_idle.
        assert_eq!(idle_sweep_policy(Some(1_000), (600_000, u64::MAX)), (1_000, u64::MAX, true));
        assert_eq!(idle_sweep_policy(Some(5_000), (600_000, u64::MAX)), (5_000, u64::MAX, true));

        // Both card (vram_keep_below) and host pressured: card eviction wins.
        assert_eq!(idle_sweep_policy(Some(1_000), (0, 256 << 20)), (0, 256 << 20, false));
        assert_eq!(idle_sweep_policy(Some(5_000), (5_000, 128 << 20)), (5_000, 128 << 20, false));

        // Both card (VICTORY_TEXTURE_KEEP=0/1 short idle_ms) and host pressured: card eviction wins.
        assert_eq!(idle_sweep_policy(Some(1_000), (5_000, u64::MAX)), (5_000, u64::MAX, false));
        assert_eq!(idle_sweep_policy(Some(5_000), (1_000, u64::MAX)), (1_000, u64::MAX, false));
    }

    #[test]
    fn park_eviction_unlocks_mapped_parked_textures_when_shared_room_runs_out() {
        use super::{
            EvictMode, card_filled_bytes, evict_mode, mapped_evict_idle_ms, park_evict_idle_ms, park_fast_cap,
            park_soft_cap, slot_need_with_park, superseded_start_index,
        };

        assert_eq!(park_evict_idle_ms(false, None), None);
        assert_eq!(park_evict_idle_ms(false, Some(1_000)), None);
        assert_eq!(park_evict_idle_ms(true, None), Some(10_000));
        assert_eq!(park_evict_idle_ms(true, Some(5_000)), Some(5_000));

        // Self-regulating parked caps and warm cache floors: warm below soft cap,
        // straight back to `base_ms` at/above soft cap so city driving cannot balloon.
        const MB: u64 = 1 << 20;
        const GB: u64 = 1 << 30;
        assert_eq!(park_soft_cap(true), 2048 * MB);
        assert_eq!(park_soft_cap(false), 4096 * MB);
        assert_eq!(park_fast_cap(true), 3072 * MB);
        assert_eq!(park_fast_cap(false), 5120 * MB);
        assert_eq!(card_filled_bytes(13 * GB, Some(9 * GB)), 4 * GB);
        assert_eq!(card_filled_bytes(4 * GB, Some(9 * GB)), 0);
        assert_eq!(card_filled_bytes(4 * GB, None), 4 * GB);

        assert_eq!(mapped_evict_idle_ms(5_000, true, false, true, 100 * MB, Some(800 * MB), true), 20_000);
        assert_eq!(mapped_evict_idle_ms(5_000, true, false, true, 100 * MB, Some(2048 * MB), true), 5_000);
        assert_eq!(mapped_evict_idle_ms(5_000, true, false, true, 100 * MB, Some(3 * GB), false), 30_000);
        assert_eq!(mapped_evict_idle_ms(5_000, true, false, true, 100 * MB, Some(4 * GB), false), 5_000);
        assert_eq!(mapped_evict_idle_ms(5_000, true, true, true, 500 * MB, Some(500 * MB), false), 5_000);
        assert_eq!(mapped_evict_idle_ms(5_000, false, false, true, 256 * MB, Some(0), true), 30_000);
        assert_eq!(mapped_evict_idle_ms(5_000, false, false, true, 128 * MB, Some(0), true), 20_000);
        assert_eq!(mapped_evict_idle_ms(1_500, false, false, true, 32 * MB, Some(3 * GB), false), 12_000);
        assert_eq!(mapped_evict_idle_ms(5_000, false, false, true, 32 * MB, None, true), 5_000);
        assert_eq!(mapped_evict_idle_ms(1_500, false, true, true, 32 * MB, Some(3 * GB), false), 1_500);
        assert_eq!(mapped_evict_idle_ms(5_000, false, true, true, 512 * MB, Some(0), false), 5_000);
        assert_eq!(mapped_evict_idle_ms(5_000, false, false, false, 512 * MB, Some(0), false), 5_000);
        assert_eq!(mapped_evict_idle_ms(600_000, true, false, true, 512 * MB, Some(0), false), 600_000);

        // Under host-only pressure (`unmapped_only = true`), unmapped copies keep
        // the `wholly_unmapped` path while mapped idle parked copies are no longer skipped.
        assert_eq!(evict_mode(true, true, true, true), EvictMode::UnmappedOnly);
        assert_eq!(evict_mode(true, false, true, true), EvictMode::ParkedOnly);
        assert_eq!(evict_mode(true, false, false, true), EvictMode::ParkedOnly);
        assert_eq!(evict_mode(true, false, true, false), EvictMode::Skip);
        // Under relaxed card rule (600 s), shared-memory exhaustion still releases old parked copies.
        assert_eq!(evict_mode(false, false, true, true), EvictMode::Any);
        assert_eq!(evict_mode(false, false, false, true), EvictMode::ParkedOnly);
        assert_eq!(evict_mode(false, false, false, false), EvictMode::Skip);

        // Slot eviction wakes in `park_only` mode only when VRAM itself needs nothing.
        assert_eq!(slot_need_with_park(0, false, 512 << 20), (0, false));
        assert_eq!(slot_need_with_park(128 << 20, true, 512 << 20), (128 << 20, false));
        assert_eq!(slot_need_with_park(0, true, 512 << 20), (256 << 20, true));
        assert_eq!(slot_need_with_park(0, true, 128 << 20), (128 << 20, true));

        // Superseded sweep cursor wraps cleanly after advancing past held low addresses.
        let due = [0x100usize, 0x200, 0x400, 0x800];
        assert_eq!(superseded_start_index(&due, 0), 0);
        assert_eq!(superseded_start_index(&due, 0x200), 1);
        assert_eq!(superseded_start_index(&due, 0x250), 2);
        assert_eq!(superseded_start_index(&due, 0x900), 0);
    }

    #[test]
    fn real_budget_blocks_near_or_over_vram_budget() {
        const MIB: u64 = 1 << 20;
        let budget = 11_013 * MIB;
        let just_under = budget - super::REAL_MARGIN - 1;
        let at_margin = budget - super::REAL_MARGIN;
        // Normal headroom (> 256 MiB below budget): allowed whether guard is on or off.
        assert!(!super::real_budget_blocks(true, budget, just_under));
        assert!(!super::real_budget_blocks(true, budget, 9_500 * MIB));
        assert!(super::room_allowed(true, budget, just_under, true));
        assert!(super::room_allowed(true, budget, just_under, false));
        // Inclusive 256 MiB boundary and over-budget: blocked when enabled, allowed with =0.
        assert!(super::real_budget_blocks(true, budget, at_margin));
        assert!(!super::room_allowed(true, budget, at_margin, true));
        assert!(super::room_allowed(true, budget, at_margin, false));
        assert!(super::real_budget_blocks(true, budget, 11_350 * MIB));
        assert!(!super::room_allowed(true, budget, 11_350 * MIB, true));
        assert!(super::room_allowed(true, budget, 11_350 * MIB, false));
        // Already refused by `credited == false`: refused regardless of `VICTORY_ROOM_REAL`.
        assert!(!super::real_budget_blocks(false, budget, 11_350 * MIB));
        assert!(!super::room_allowed(false, budget, 11_350 * MIB, false));
        // Extreme u64::MAX and 0 boundaries must not overflow or underflow.
        assert!(super::real_budget_blocks(true, u64::MAX, u64::MAX - 1));
        assert!(super::real_budget_blocks(true, 0, 0));
    }

    /// A texture asked for without memory of its own (levels on demand,
    /// `crate::tiles`) is a reserved one, which the card cuts into tiles. It
    /// was cut from a block of the pool where the pool would have it (a
    /// texture the title fills: every one levels on demand asks for), so
    /// `Tiled::make` found no tiles, the old kind was made, and
    /// `VICTORY_LEVELS_ON_DEMAND=1` changed nothing for it.
    #[cfg(windows)]
    #[test]
    fn a_texture_asked_for_without_memory_is_not_cut_from_a_block() {
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
        // SAFETY: a plain query into a struct of its own size.
        let asked = unsafe {
            host.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32)
        };
        if asked.is_err() || options.TiledResourcesTier.0 < 2 {
            return; // no tiled resources as levels on demand needs them
        }
        // BC7, 1024x1024, the whole chain: what the title streams.
        const LEVELS: u16 = 11;
        let desc = texture(1024, 1024, 98, LEVELS);
        assert!(fills(&desc));
        let reserved = host_texture_as(&desc, 0, std::ptr::null(), true, None).expect("a reserved texture").0;
        assert!(
            crate::tiles::Tiled::make(&host.device, &reserved, u32::from(LEVELS)).is_some(),
            "the card cuts a reserved texture into tiles; one placed in a block has none"
        );
    }

    /// A title copy names its texture's subresources as the title has
    /// them: on a host copy kept from level 2 they are 2 lower, and a copy
    /// of level 0 or 1 gets a host copy of every level first, never an index
    /// the host copy does not have (`crate::list::held_sub`; the game's
    /// 736x538 level copied with its 784-wide box closed no list).
    #[cfg(windows)]
    #[test]
    fn a_copy_names_the_levels_a_held_copy_has() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        if crate::host::host().is_none() || !held_only() {
            return;
        }
        // 256x256 BC7, nine levels.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = placed_bytes(&desc).unwrap();
        // SAFETY: memory of our own that stays.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let texture = texture_at(at as u64, &desc).unwrap();
        want_level(texture, 2);
        assert_eq!(host_copy(texture).unwrap().base, 2);
        assert_eq!(crate::list::held_sub(texture, 2), Some(0));
        assert_eq!(crate::list::held_sub(texture, 8), Some(6));
        assert_eq!(host_copy(texture).unwrap().base, 2, "levels it holds keep the copy");
        // Level 0: a copy of every level, and the title's index as it is.
        assert_eq!(crate::list::held_sub(texture, 0), Some(0));
        let copy = host_copy(texture).unwrap();
        // SAFETY: a live texture.
        let d = unsafe { copy.texture.GetDesc() };
        assert_eq!((copy.base, d.Width, d.MipLevels), (0, 256, 9));
    }

    #[cfg(windows)]
    #[test]
    fn dead_rt_reclaimable_policy_matrix() {
        assert!(!dead_rt_reclaimable(false, false, false, false));
        assert!(!dead_rt_reclaimable(false, false, true, true));
        // Superseded RT needs its 10 s idle window.
        assert!(!dead_rt_reclaimable(false, true, false, false));
        assert!(dead_rt_reclaimable(false, true, false, true));
        // Unmapped RT needs its 30 s idle window unless also superseded.
        assert!(!dead_rt_reclaimable(true, false, false, true));
        assert!(dead_rt_reclaimable(true, false, true, true));
        assert!(dead_rt_reclaimable(true, true, false, true));
    }

    #[cfg(windows)]
    #[test]
    fn reclaim_dead_render_targets_frees_idle_superseded_and_keeps_newest_and_recent() {
        use std::sync::atomic::Ordering::Relaxed;

        let Some(_host) = crate::host::host() else {
            return;
        };
        let null = std::ptr::null();
        let target = ResourceDesc { flags: 4, ..texture(64, 64, 28, 1) };
        let (mut older_idle, mut older_recent, mut newer) = (null, null, null);
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut older_idle),
            S_OK
        );
        let at = resource(older_idle).data() as u64;
        assert_eq!(
            create_at_address(null, at, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut older_recent),
            S_OK
        );
        assert_eq!(
            create_at_address(null, at, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut newer),
            S_OK
        );

        // Allocate host copies for all three render targets.
        assert!(hosted(older_idle, true).is_some());
        assert!(hosted(older_recent, true).is_some());
        assert!(hosted(newer, true).is_some());

        // Wait briefly if needed so `host::moment()` tenths tick past 1, then
        // mark `older_idle` & `newer` as old (`used = 1`) and `older_recent` as
        // fresh (`moment + 100` tenths) so the assertions always execute.
        while (crate::host::moment() & 0xffff_ffff) < 2 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let now = crate::host::moment();
        let old_stamp = 1u64;
        let fresh_stamp = now.saturating_add(100);
        assert!(crate::host::long_ago(old_stamp, 100, 0));
        assert!(!crate::host::long_ago(fresh_stamp, 100, 0));

        resource(older_idle).host.used.store(old_stamp, Relaxed);
        resource(newer).host.used.store(old_stamp, Relaxed);
        resource(older_recent).host.used.store(fresh_stamp, Relaxed);

        let (_, superseded_count, _, freed_bytes) =
            reclaim_dead_render_targets_with(crate::host::now_ms(), 100, UNMAPPED_IDLE_MS, 0);
        assert!(superseded_count >= 1, "idle superseded RT should be reclaimed");
        assert!(freed_bytes > 0);
        assert!(
            resource(older_idle).host.made.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "idle superseded RT host copy must be freed"
        );
        assert!(
            resource(older_recent).host.made.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
            "recently used superseded RT must stay until idle window elapses"
        );
        assert!(
            resource(newer).host.made.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
            "newest RT at the address must not be reclaimed while mapped"
        );

        resource_release(newer);
        resource_release(older_recent);
        resource_release(older_idle);
    }

    #[cfg(windows)]
    #[test]
    fn dead_rt_pass_stops_at_expired_deadline_and_resumes_from_cursor() {
        let mut pass = DeadRtPass::new();
        let expired = crate::sweeping::Deadline::at(std::time::Instant::now());

        // Step 1 (`Idle -> Scan { from: 0 }`) snapshots `TARGETS_AT` and yields before scanning.
        assert!(!step_dead_render_targets(
            &mut pass,
            10_000,
            SUPERSEDED_IDLE_MS,
            UNMAPPED_IDLE_MS,
            RT_IDLE_FRAMES,
            true,
            expired,
        ));
        assert_eq!(pass.phase, DeadRtPhase::Scan { from: 0 });

        // Subsequent bounded sweeps advance through remaining phases without skipping,
        // finishing at `Idle { next_due_ms: 15_000 }`.
        let mut guard = 0usize;
        while !step_dead_render_targets(
            &mut pass,
            10_000,
            SUPERSEDED_IDLE_MS,
            UNMAPPED_IDLE_MS,
            RT_IDLE_FRAMES,
            true,
            expired,
        ) {
            guard += 1;
            assert!(guard <= 256, "bounded dead-RT pass must converge");
        }
        assert_eq!(pass.phase, DeadRtPhase::Idle { next_due_ms: 15_000 });
        // Before `next_due_ms`, the pass stays idle immediately.
        assert!(step_dead_render_targets(
            &mut pass,
            14_999,
            SUPERSEDED_IDLE_MS,
            UNMAPPED_IDLE_MS,
            RT_IDLE_FRAMES,
            true,
            expired,
        ));
    }

    #[cfg(windows)]
    #[test]
    fn evict_dead_rt_slots_guards_expected_raw_and_unpins_matching_slot() {
        let Some(_host) = crate::host::host() else {
            return;
        };
        let null = std::ptr::null();
        let target = ResourceDesc { flags: 4, ..texture(64, 64, 28, 1) };
        let mut rt = null;
        assert_eq!(
            create_committed(null, &PROPERTIES, 0, &target, 0, null.cast(), &RESOURCE_IIDS[0], &mut rt),
            S_OK
        );
        let copy = host_copy(rt).expect("host copy for RT");
        let raw = windows::core::Interface::as_raw(&copy.texture) as usize;
        drop(copy);

        let (h, start) = crate::descriptor::test_view_heap(16);
        let heap_at = h as usize;
        crate::descriptor::create_srv(null, rt, std::ptr::null(), start);
        let host_heap = crate::descriptor::heap(h).host().expect("host view heap");
        assert!(host_heap.mirror(0, start, true).is_some(), "slot 0 mirrored");
        assert!(host_heap.made(0), "slot 0 must be made before eviction");

        // Discovery finds slot 0 for this dead RT candidate.
        let mut raws = std::collections::HashMap::new();
        raws.insert(raw, rt as usize);
        let found = crate::descriptor::evictable_dead_rt_slots(&raws, 100, 10);
        assert_eq!(found.get(&(rt as usize)).map(Vec::as_slice), Some([(heap_at, 0u32)].as_slice()));

        // Mismatched `expected_raw` must leave a concurrently-reused slot untouched.
        assert_eq!(
            crate::descriptor::evict_dead_rt_slots(rt as usize, raw.wrapping_add(0x100), &[(heap_at, 0)]),
            (0, false)
        );
        assert!(host_heap.made(0), "mismatched expected_raw must not evict live slot");

        // Matching `expected_raw` resets the slot cleanly.
        assert_eq!(
            crate::descriptor::evict_dead_rt_slots(rt as usize, raw, &[(heap_at, 0)]),
            (1, false)
        );
        assert!(!host_heap.made(0), "matching expected_raw must clear slot 0");

        crate::descriptor::test_release_heap(h);
        resource_release(rt);
    }

    #[test]
    fn slot_evict_backoff_slows_empty_passes() {
        assert_eq!(slot_evict_backoff_ms(0, false), 15_000);
        assert_eq!(slot_evict_backoff_ms(0, true), 15_000);
        assert_eq!(slot_evict_backoff_ms(10, true), 2_000);
        assert_eq!(slot_evict_backoff_ms(10, false), 5_000);
    }

    #[test]
    fn allocation_info_preserves_sub_64k_alignments() {
        type GetInfo = extern "system" fn(
            *mut AllocationInfo,
            This,
            u32,
            u32,
            *const ResourceDesc,
        ) -> *mut AllocationInfo;
        type GetInfo2 = extern "system" fn(
            *mut AllocationInfo,
            This,
            u32,
            u32,
            *const ResourceDesc1,
            *mut AllocationInfo1,
        ) -> *mut AllocationInfo;

        let device = crate::device::device();
        let get_info = slot::<GetInfo>(device, 0xc8);
        let get_info2 = slot::<GetInfo2>(device, 0x360);
        let invalid = AllocationInfo {
            size: u64::MAX,
            alignment: 0,
        };
        let invalid_each = AllocationInfo1 {
            offset: u64::MAX,
            alignment: 0,
            size: u64::MAX,
        };
        let wrap1 = |d: ResourceDesc| ResourceDesc1 {
            dimension: d.dimension,
            alignment: d.alignment,
            width: d.width,
            height: d.height,
            depth_or_array_size: d.depth_or_array_size,
            mip_levels: d.mip_levels,
            format: d.format,
            sample_count: d.sample_count,
            sample_quality: d.sample_quality,
            layout: d.layout,
            flags: d.flags,
            mip_region: [0; 3],
        };

        // 1. Sub-64 KiB console textures keep their 4 KiB and 256-byte alignments,
        // and GetResourceAllocationInfo2's total agrees with each[0].
        let bc7_4k = texture(512, 512, 98, 10);
        let bc7_fp = footprint(&bc7_4k).unwrap();
        assert_eq!(bc7_fp.alignment, 0x1000);
        let mut out = invalid;
        let ret = get_info(&mut out, device, 0, 1, &bc7_4k);
        assert_eq!(ret, &raw mut out);
        assert_eq!(out, bc7_fp);
        let mut each1 = [invalid_each; 1];
        let mut out2 = invalid;
        let bc7_desc1 = [wrap1(bc7_4k)];
        let ret2 = get_info2(
            &mut out2,
            device,
            0,
            1,
            bc7_desc1.as_ptr(),
            each1.as_mut_ptr(),
        );
        assert_eq!(ret2, &raw mut out2);
        assert_eq!(out2, out);
        assert_eq!(
            each1[0],
            AllocationInfo1 {
                offset: 0,
                alignment: bc7_fp.alignment,
                size: bc7_fp.size,
            }
        );

        let linear_256b = ResourceDesc {
            layout: 1,
            ..texture(64, 64, 28, 1)
        };
        let linear_fp = footprint(&linear_256b).unwrap();
        assert_eq!(linear_fp.alignment, 256);
        get_info(&mut out, device, 0, 1, &linear_256b);
        assert_eq!(out, linear_fp);
        let linear_desc1 = [wrap1(linear_256b)];
        get_info2(
            &mut out2,
            device,
            0,
            1,
            linear_desc1.as_ptr(),
            each1.as_mut_ptr(),
        );
        assert_eq!(out2, linear_fp);
        assert_eq!(
            each1[0],
            AllocationInfo1 {
                offset: 0,
                alignment: 256,
                size: linear_fp.size,
            }
        );

        // 2. Mixed sub-64 KiB and 64 KiB arrays preserve offsets and max alignment.
        let sub_pair = [wrap1(linear_256b), wrap1(bc7_4k)];
        let mut each2 = [invalid_each; 2];
        get_info2(
            &mut out2,
            device,
            0,
            2,
            sub_pair.as_ptr(),
            each2.as_mut_ptr(),
        );
        let bc7_off = linear_fp.size.next_multiple_of(bc7_fp.alignment);
        assert_eq!(out2.alignment, bc7_fp.alignment);
        assert_eq!(out2.size, bc7_off + bc7_fp.size);
        assert_eq!(each2[0].offset, 0);
        assert_eq!(each2[1].offset, bc7_off);

        let mixed3 = [wrap1(bc7_4k), wrap1(buffer(100)), wrap1(linear_256b)];
        let mut each3 = [invalid_each; 3];
        get_info2(&mut out2, device, 0, 3, mixed3.as_ptr(), each3.as_mut_ptr());
        let buf_off = bc7_fp.size.next_multiple_of(KIB_64);
        let lin_off = buf_off + KIB_64;
        assert_eq!(
            out2,
            AllocationInfo {
                size: lin_off + linear_fp.size,
                alignment: KIB_64,
            }
        );
        assert_eq!(each3[0].offset, 0);
        assert_eq!(each3[1].offset, buf_off);
        assert_eq!(each3[2].offset, lin_off);
    }

    /// A copy into title subresource `sub` lands in the host copy's level
    /// `level - base` of the same slice, or nowhere: a 1024x1024 BC7
    /// texture of 11 levels whose copy begins at level 3 (128x128, 8
    /// levels) took a copy into title level 0 at its own level 0, which
    /// D3D12 refuses (the list did not close, 0x80070057).
    #[test]
    fn a_copy_into_a_held_copy_takes_its_own_level() {
        // Whole copies: the title's index.
        assert_eq!(host_subresource(0, 11, 0, 11), Some(0));
        assert_eq!(host_subresource(5, 11, 0, 11), Some(5));
        // Begins at level 3: level 0..2 are not held, level 3 is its 0.
        assert_eq!(host_subresource(0, 11, 3, 8), None);
        assert_eq!(host_subresource(2, 11, 3, 8), None);
        assert_eq!(host_subresource(3, 11, 3, 8), Some(0));
        assert_eq!(host_subresource(10, 11, 3, 8), Some(7));
        // Slices: the same slice of the copy (title 11 levels a slice, the
        // copy 8): slice 2, level 4 is title 26, the copy's 2 * 8 + 1.
        assert_eq!(host_subresource(26, 11, 3, 8), Some(17));
        // A copy with fewer levels than the title's past its base.
        assert_eq!(host_subresource(10, 11, 3, 5), None);
        // Sizes: title level 3 of 1024 is the copy's level 0 of 128.
        assert!(same_extent((1024, 1024), 3, (128, 128), 0));
        assert!(!same_extent((1024, 1024), 0, (128, 128), 0), "the refused copy");
        assert!(same_extent((1024, 512), 10, (128, 64), 7), "both 1x1");
        assert!(!same_extent((1024, 1024), 3, (256, 256), 0));
    }

    #[cfg(windows)]
    #[test]
    fn a_placed_copy_target_keeps_the_stencil_plane() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_FEATURE_DATA_FORMAT_INFO, D3D12_FEATURE_FORMAT_INFO, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        };
        let host = crate::host::host().expect("D3D12 test device");
        struct Texture(This);
        impl Drop for Texture {
            fn drop(&mut self) {
                resource_release(self.0);
            }
        }

        let null = std::ptr::null();
        let desc = ResourceDesc { flags: 2, depth_or_array_size: 2, ..texture(16, 16, 45, 1) };
        let mut out = null;
        assert_eq!(create_committed(null, &PROPERTIES, 0, &desc, 0, null.cast(), &RESOURCE_IIDS[0], &mut out), S_OK);
        let texture = Texture(out);
        let (gpu, _) = host_target(texture.0, 0).expect("first depth slice");
        // SAFETY: a live texture.
        let description = unsafe { gpu.GetDesc() };
        assert_eq!((description.MipLevels, description.DepthOrArraySize), (1, 2));
        let mut format = D3D12_FEATURE_DATA_FORMAT_INFO { Format: description.Format, PlaneCount: 0 };
        // SAFETY: the feature query takes this structure's size and address.
        unsafe {
            host.device.CheckFeatureSupport(D3D12_FEATURE_FORMAT_INFO, (&raw mut format).cast(), size_of_val(&format) as u32)
        }
        .unwrap();
        assert_eq!(format.PlaneCount, 2);
        for index in [2, 3] {
            let (_, sub) = host_target(texture.0, index).expect("valid stencil plane of a depth-stencil array");
            assert_eq!(sub, index);
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            // SAFETY: the resource is live and the query writes one footprint.
            unsafe {
                host.device.GetCopyableFootprints(&description, sub, 1, 0, Some(&mut footprint), None, None, None);
            }
            assert_eq!((footprint.Footprint.Width, footprint.Footprint.Height), (16, 16));
        }
        assert!(host_target(texture.0, 4).is_none(), "beyond both planes");
    }

    #[test]
    fn tagged_values_are_no_objects() {
        assert!(!super::plausible_object(0xc000_0002_58a9_8ace));
        assert!(!super::plausible_object(0x0000_0258_aae7_2b04));
        assert!(super::plausible_object(0x0000_0258_aae7_2b00));
    }
}

#[cfg(all(test, windows))]
mod alias_share_tests {
    use super::*;

    /// A 2D texture of `format`, 64x64, four levels, with resource flags `flags`.
    fn desc(format: u32, flags: u32) -> ResourceDesc {
        ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array_size: 1,
            mip_levels: 4,
            format,
            sample_count: 1,
            sample_quality: 0,
            layout: 0,
            flags,
        }
    }

    const UNORDERED: u32 = 4;
    const TARGET: u32 = 1;

    #[test]
    fn only_32_bit_textures_shaders_write_are_made_castable() {
        for format in [42, 43, 41, R32_TYPELESS] {
            assert!(castable_kind(format, UNORDERED, 1), "format {format}");
            assert!(castable_kind(format, UNORDERED | TARGET, 1), "format {format} as a target too");
        }
        assert!(!castable_kind(42, 0, 1), "not written by shaders");
        assert!(!castable_kind(42, TARGET, 1), "a target alone");
        assert!(!castable_kind(42, UNORDERED, 4), "multisampled");
        assert!(!castable_kind(10, UNORDERED, 1), "16-bit float RGBA");
        assert!(!castable_kind(28, UNORDERED, 1), "8-bit RGBA");
    }

    #[test]
    fn castable_formats_are_the_other_32_bit_ones() {
        assert_eq!(castable_others(42), vec![43, 41, 67]);
        assert_eq!(castable_others(41), vec![42, 43, 67]);
        assert_eq!(castable_others(R32_TYPELESS), CASTABLE_32.to_vec());
        assert!(!castable_others(42).contains(&42));
    }

    #[test]
    fn views_of_a_castable_texture() {
        assert!(castable_to(42, R9G9B9E5, false), "R9G9B9E5 read from R32_UINT");
        assert!(castable_to(R32_TYPELESS, R9G9B9E5, false));
        assert!(castable_to(42, 43, true), "R32_SINT written through R32_UINT's memory");
        assert!(!castable_to(42, R9G9B9E5, true), "no card writes R9G9B9E5");
        assert!(!castable_to(42, 28, false), "8-bit RGBA is not castable");
        assert!(!castable_to(10, R9G9B9E5, false), "16-bit float RGBA is never made castable");
    }

    #[test]
    fn a_read_view_over_a_written_texture_of_its_shape_may_share() {
        let source = desc(42, UNORDERED);
        assert!(may_share(&desc(R9G9B9E5, 0), &source));
        assert!(may_share(&desc(41, 0), &source));
    }

    #[test]
    fn pairs_that_may_not_share() {
        let source = desc(42, UNORDERED);
        assert!(!may_share(&desc(R9G9B9E5, UNORDERED), &source), "the view is written by shaders too");
        assert!(!may_share(&desc(R9G9B9E5, 0), &desc(42, 0)), "the source is not written by shaders");
        assert!(!may_share(&desc(28, 0), &source), "a view not of 32 bits a texel");
        assert!(!may_share(&ResourceDesc { width: 32, ..desc(R9G9B9E5, 0) }, &source), "another width");
        assert!(!may_share(&ResourceDesc { height: 32, ..desc(R9G9B9E5, 0) }, &source), "another height");
        assert!(!may_share(&ResourceDesc { mip_levels: 1, ..desc(R9G9B9E5, 0) }, &source), "other levels");
        assert!(
            !may_share(&ResourceDesc { depth_or_array_size: 6, ..desc(R9G9B9E5, 0) }, &source),
            "other layers"
        );
        assert!(!may_share(&ResourceDesc { dimension: TEXTURE_3D, ..desc(R9G9B9E5, 0) }, &source), "3D over 2D");
        assert!(
            !may_share(&desc(R9G9B9E5, 0), &ResourceDesc { sample_count: 4, ..source }),
            "a multisampled source"
        );
        assert!(!may_share(&ResourceDesc { dimension: BUFFER, ..desc(R9G9B9E5, 0) }, &source), "a buffer");
    }

    #[test]
    fn the_switch_is_off_unless_set_to_one() {
        // (Read once for the process: only the default can be checked here.)
        if std::env::var_os("VICTORY_ALIAS_SHARE").is_none() {
            assert!(!alias_share());
        }
    }

    #[test]
    fn bake_fallback_allows_committed_only_inside_scope_and_not_when_critical() {
        assert!(!super::bake_committed_fallback(false));
        assert!(!super::bake_committed_fallback(true));
        super::with_bake_fallback(|| {
            assert!(super::bake_committed_fallback(false));
            assert!(!super::bake_committed_fallback(true));
            super::with_bake_fallback(|| {
                assert!(super::bake_committed_fallback(false));
            });
            assert!(super::bake_committed_fallback(false));
        });
        assert!(!super::bake_committed_fallback(false));
    }
}
