//! Host copies of the title's textures beside the statements that fill
//! them (`crate::texevents`, `crate::mips`): what the host GPU writes into
//! them by a copy or resolve ([`host_written`]), the copy that brings a
//! view the title placed in another format up to date with the texture the
//! host writes in its memory ([`alias`]), and the detiling the statements
//! use ([`detile_into`]).
//!
//! A texture the title fills gets its bytes only at a statement of the
//! title's or a copy on the card; until the first, its host copy holds
//! zeros. Nothing reads title memory at a use. Diagnostics count a use of
//! such a texture that neither has reached ([`used`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::{HostList, host};
use crate::object::This;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// `VICTORY_ALIAS_DIRECT` (default on; set `0` to disable): copy compatible
/// aliased textures directly GPU-to-GPU via `CopyResource` instead of staging
/// through an intermediate buffer (half the VRAM bandwidth, zero staging
/// allocation, zero staging barriers).
fn alias_direct_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("VICTORY_ALIAS_DIRECT")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"));
        tracing::info!(on, "alias copies: direct texture-to-texture CopyResource (VICTORY_ALIAS_DIRECT)");
        on
    })
}

/// Counts of direct vs staged alias copies for diagnostics.
static ALIAS_DIRECT_HITS: AtomicU64 = AtomicU64::new(0);
static ALIAS_STAGED_HITS: AtomicU64 = AtomicU64::new(0);

/// Returns a typeless format-family tag for DXGI formats that D3D12 allows
/// direct `CopyResource` between (same family => bit-compatible direct copy).
fn dxgi_typeless_family(f: DXGI_FORMAT) -> Option<u8> {
    match f {
        DXGI_FORMAT_R32G32B32A32_TYPELESS
        | DXGI_FORMAT_R32G32B32A32_FLOAT
        | DXGI_FORMAT_R32G32B32A32_UINT
        | DXGI_FORMAT_R32G32B32A32_SINT => Some(1),
        DXGI_FORMAT_R32G32B32_TYPELESS
        | DXGI_FORMAT_R32G32B32_FLOAT
        | DXGI_FORMAT_R32G32B32_UINT
        | DXGI_FORMAT_R32G32B32_SINT => Some(2),
        DXGI_FORMAT_R16G16B16A16_TYPELESS
        | DXGI_FORMAT_R16G16B16A16_FLOAT
        | DXGI_FORMAT_R16G16B16A16_UNORM
        | DXGI_FORMAT_R16G16B16A16_UINT
        | DXGI_FORMAT_R16G16B16A16_SNORM
        | DXGI_FORMAT_R16G16B16A16_SINT => Some(3),
        DXGI_FORMAT_R32G32_TYPELESS
        | DXGI_FORMAT_R32G32_FLOAT
        | DXGI_FORMAT_R32G32_UINT
        | DXGI_FORMAT_R32G32_SINT => Some(4),
        DXGI_FORMAT_R10G10B10A2_TYPELESS
        | DXGI_FORMAT_R10G10B10A2_UNORM
        | DXGI_FORMAT_R10G10B10A2_UINT => Some(5),
        DXGI_FORMAT_R8G8B8A8_TYPELESS
        | DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        | DXGI_FORMAT_R8G8B8A8_UINT
        | DXGI_FORMAT_R8G8B8A8_SNORM
        | DXGI_FORMAT_R8G8B8A8_SINT => Some(6),
        DXGI_FORMAT_R16G16_TYPELESS
        | DXGI_FORMAT_R16G16_FLOAT
        | DXGI_FORMAT_R16G16_UNORM
        | DXGI_FORMAT_R16G16_UINT
        | DXGI_FORMAT_R16G16_SNORM
        | DXGI_FORMAT_R16G16_SINT => Some(7),
        DXGI_FORMAT_R32_TYPELESS
        | DXGI_FORMAT_D32_FLOAT
        | DXGI_FORMAT_R32_FLOAT
        | DXGI_FORMAT_R32_UINT
        | DXGI_FORMAT_R32_SINT => Some(8),
        DXGI_FORMAT_R8G8_TYPELESS
        | DXGI_FORMAT_R8G8_UNORM
        | DXGI_FORMAT_R8G8_UINT
        | DXGI_FORMAT_R8G8_SNORM
        | DXGI_FORMAT_R8G8_SINT => Some(9),
        DXGI_FORMAT_R16_TYPELESS
        | DXGI_FORMAT_R16_FLOAT
        | DXGI_FORMAT_D16_UNORM
        | DXGI_FORMAT_R16_UNORM
        | DXGI_FORMAT_R16_UINT
        | DXGI_FORMAT_R16_SNORM
        | DXGI_FORMAT_R16_SINT => Some(10),
        DXGI_FORMAT_R8_TYPELESS
        | DXGI_FORMAT_R8_UNORM
        | DXGI_FORMAT_R8_UINT
        | DXGI_FORMAT_R8_SNORM
        | DXGI_FORMAT_R8_SINT => Some(11),
        DXGI_FORMAT_B8G8R8A8_TYPELESS
        | DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Some(12),
        DXGI_FORMAT_BC1_TYPELESS | DXGI_FORMAT_BC1_UNORM | DXGI_FORMAT_BC1_UNORM_SRGB => Some(13),
        DXGI_FORMAT_BC2_TYPELESS | DXGI_FORMAT_BC2_UNORM | DXGI_FORMAT_BC2_UNORM_SRGB => Some(14),
        DXGI_FORMAT_BC3_TYPELESS | DXGI_FORMAT_BC3_UNORM | DXGI_FORMAT_BC3_UNORM_SRGB => Some(15),
        DXGI_FORMAT_BC4_TYPELESS | DXGI_FORMAT_BC4_UNORM | DXGI_FORMAT_BC4_SNORM => Some(16),
        DXGI_FORMAT_BC5_TYPELESS | DXGI_FORMAT_BC5_UNORM | DXGI_FORMAT_BC5_SNORM => Some(17),
        DXGI_FORMAT_BC6H_TYPELESS | DXGI_FORMAT_BC6H_UF16 | DXGI_FORMAT_BC6H_SF16 => Some(18),
        DXGI_FORMAT_BC7_TYPELESS | DXGI_FORMAT_BC7_UNORM | DXGI_FORMAT_BC7_UNORM_SRGB => Some(19),
        DXGI_FORMAT_B8G8R8X8_TYPELESS
        | DXGI_FORMAT_B8G8R8X8_UNORM
        | DXGI_FORMAT_B8G8R8X8_UNORM_SRGB => Some(20),
        _ => None,
    }
}

/// Whether `from` and `to` can be copied directly via `CopyResource` in D3D12.
fn direct_copy_compatible(a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC) -> bool {
    a.Dimension == b.Dimension
        && a.Width == b.Width
        && a.Height == b.Height
        && a.DepthOrArraySize == b.DepthOrArraySize
        && a.MipLevels == b.MipLevels
        && a.SampleDesc.Count == b.SampleDesc.Count
        && a.SampleDesc.Quality == b.SampleDesc.Quality
        && (a.Format == b.Format
            || dxgi_typeless_family(a.Format)
                .is_some_and(|fa| dxgi_typeless_family(b.Format) == Some(fa)))
}

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first.
struct Through {
    buffer: ID3D12Resource,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// The staged copy plans of [`alias`] for cross-family format casts only.
/// Direct same-family copies are stateless and never touch `THROUGH`.
static THROUGH: std::sync::RwLock<Option<crate::host::FastMap<usize, Arc<Through>>>> =
    std::sync::RwLock::new(None);
static THROUGH_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static THROUGH_BUILDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static THROUGH_GEN: AtomicU64 = AtomicU64::new(0);

/// Brings `placed`, the texture of a view the title placed in the memory
/// of `source` in another format (`crate::resource::alias_of`), up to date
/// with what the host wrote to `source`: the texels of every level and
/// layer are copied as they are, through a buffer (the host copies between
/// two formats of one texel width in no other way). Recorded the first time
/// the list reads the view
/// and again whenever the list used `source` in another way since (wrote
/// it).
/// False if the copy cannot be made: the view shows what `placed`'s own
/// host copy holds.
pub(crate) fn alias(list: &HostList, placed: This, source: This) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let (Some(to), Some(from)) = (
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return false;
    };
    let Some(host) = host() else { return false };
    // Fast stateless path for compatible direct copies: bypasses `THROUGH`
    // `RwLock` + `Arc` refcount traffic and keeps `THROUGH_LEN == 0` so
    // `forget()` remains a single atomic load when no staged casts exist.
    let mut descs: Option<(D3D12_RESOURCE_DESC, D3D12_RESOURCE_DESC)> = None;
    if alias_direct_enabled() {
        // SAFETY: live textures obtained from `host_resource`.
        let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
        if direct_copy_compatible(&of_from, &of_to) {
            let first = list.first_use(placed as usize);
            let written = match crate::resource::host_side(source) {
                Some((copy, _)) => list.uses(source, &copy, COPY_SOURCE),
                None => {
                    crate::list::uses(list, source, COPY_SOURCE);
                    false
                }
            };
            if !first && !written {
                return true;
            }
            crate::list::uses(list, placed, COPY_DEST);
            ALIAS_DIRECT_HITS.fetch_add(1, Ordering::Relaxed);
            crate::formatviews::add(crate::formatviews::N::Copies, 1);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("direct alias copy of {source:?} into {placed:?}"));
            list.flush_pending_barriers();
            // SAFETY: an open list and live compatible resources (`from` is in
            // GENERIC_READ / COPY_SOURCE, `to` is in COMMON / COPY_DEST).
            unsafe { list.list.CopyResource(to, from) };
            return true;
        }
        descs = Some((of_from, of_to));
    }
    let seen_gen = THROUGH_GEN.load(Ordering::SeqCst);
    let through = {
        let cached = if THROUGH_LEN.load(std::sync::atomic::Ordering::Acquire) != 0 {
            THROUGH
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|map| map.get(&(placed as usize)).cloned())
        } else {
            None
        };
        if let Some(plan) = cached {
            plan
        } else {
            struct BuildingGuard;
            impl Drop for BuildingGuard {
                fn drop(&mut self) {
                    THROUGH_BUILDING.fetch_sub(1, Ordering::SeqCst);
                }
            }
            THROUGH_BUILDING.fetch_add(1, Ordering::SeqCst);
            let _building = BuildingGuard;
            // SAFETY: live textures obtained from `host_resource`.
            let (of_from, of_to) =
                descs.unwrap_or_else(|| unsafe { (from.GetDesc(), to.GetDesc()) });
            // Build the staged `Through` buffer OFF `THROUGH.write()` so
            // concurrent readers and `forget()` never stall behind a 1-3 ms
            // D3D12 CreateCommittedResource call.
            // Levels times layers (a volume's slices are one part).
            let count = |d: &D3D12_RESOURCE_DESC| {
                let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                    1
                } else {
                    u32::from(d.DepthOrArraySize)
                };
                u32::from(d.MipLevels) * layers
            };
            let parts = count(&of_from);
            if parts == 0 || parts > ALIAS_PARTS || parts != count(&of_to) {
                return false;
            }
            let mut rows = [(); 2]
                .map(|()| vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); parts as usize]);
            let mut bytes = [0u64; 2];
            // SAFETY: plain queries; the out pointers are ours and
            // hold `parts` layouts each.
            unsafe {
                host.device.GetCopyableFootprints(
                    &of_from,
                    0,
                    parts,
                    0,
                    Some(rows[0].as_mut_ptr()),
                    None,
                    None,
                    Some(&mut bytes[0]),
                );
                host.device.GetCopyableFootprints(
                    &of_to,
                    0,
                    parts,
                    0,
                    Some(rows[1].as_mut_ptr()),
                    None,
                    None,
                    Some(&mut bytes[1]),
                );
            }
            let alike = rows[0].iter().zip(&rows[1]).all(|(a, b)| {
                let (fa, fb) = (a.Footprint, b.Footprint);
                a.Offset == b.Offset
                    && (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                        == (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
            });
            if bytes[0] == 0 || bytes[0] != bytes[1] || !alike {
                return false;
            }
            let Some(buffer) = host.uav_buffer(crate::hostmem::Pool::Textures, bytes[0]) else {
                return false;
            };
            crate::host::name(&buffer, || {
                format!(
                    "alias copy {}x{} f{} to f{}",
                    of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
                )
            });
            tracing::debug!(
                view = ?placed,
                texture = ?source,
                width = of_from.Width,
                height = of_from.Height,
                parts,
                written_as = of_from.Format.0,
                read_as = of_to.Format.0,
                "alias copies: a view placed in the memory of a texture the host writes, in another format, is read from that texture by a copy on the host"
            );
            let [of_written, of_read] = rows;
            let built = Arc::new(Through {
                buffer,
                parts: of_written.into_iter().zip(of_read).collect(),
            });
            let (chosen, loser) = {
                let mut map = THROUGH.write().unwrap_or_else(|e| e.into_inner());
                if THROUGH_GEN.load(Ordering::Acquire) != seen_gen {
                    // A concurrent `forget()` ran while we built off-lock; return
                    // `built` for this call without caching a potentially stale key.
                    (built, None)
                } else {
                    let map = map.get_or_insert_with(Default::default);
                    match map.get(&(placed as usize)) {
                        Some(existing) => (existing.clone(), Some(built)),
                        None => {
                            map.insert(placed as usize, built.clone());
                            THROUGH_LEN.store(map.len(), Ordering::Release);
                            (built, None)
                        }
                    }
                }
            };
            drop(loser);
            chosen
        }
    };
    let first = list.first_use(placed as usize);
    // Copied at the list's first use of the view and again after a write
    // of the source in the list (its last use is then another than this
    // read). The copy stands where the title reads the view: the source in
    // a layout shaders read it in, which holds a copy's read
    // (`crate::barriers`); the view's own texture is one the title does
    // not track, in the common layout, which holds the copy's write.
    let written = crate::resource::host_side(source).is_some_and(|(copy, _)| list.uses(source, &copy, COPY_SOURCE));
    if !first && !written {
        return true;
    }
    crate::list::uses(list, placed, COPY_DEST);
    ALIAS_STAGED_HITS.fetch_add(1, Ordering::Relaxed);
    let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(&through.buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    crate::formatviews::add(crate::formatviews::N::Copies, 1);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("alias copy of {source:?} into {placed:?}"));
    // The timing run's slowest programs: what this copy moves.
    #[cfg(feature = "diagnostics")]
    if crate::host::timing_run()
        && let Some(key) = crate::copystat::where_wanted("alias copy")
    {
        let side = |t: &ID3D12Resource| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!(
                "{}x{}x{} mips {} f{} {}",
                d.Width,
                d.Height,
                d.DepthOrArraySize,
                d.MipLevels,
                d.Format.0,
                crate::host::heap_kind(t)
            )
        };
        // SAFETY: a live buffer.
        let bytes = unsafe { through.buffer.GetDesc() }.Width;
        crate::copystat::where_note(
            key,
            format!(
                "from {source:?} ({}) through a buffer of {bytes:#x} bytes ({}) into {placed:?} ({}): two texture copies \
                 of {} parts, {}",
                side(from),
                crate::host::heap_kind(&through.buffer),
                side(to),
                through.parts.len(),
                if first { "the list's first read of the view" } else { "the source was used another way since the last copy" }
            ),
        );
    }
    // SAFETY: an open list and live resources; the buffer is as big as
    // the footprints and rests in the common state between copies.
    list.flush_pending_barriers();
    unsafe {
        list.list
            .ResourceBarrier(&[crate::host::transition(&through.buffer, common, written)]);
        for (index, (of_written, _)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, index), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&through.buffer, written, read)]);
        for (index, (_, of_read)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&part(to, index), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&through.buffer, read, common)]);
    }
    list.keep(&through.buffer);
    true
}

/// A host copy or resolve writes `resource`: its contents are on the host,
/// not in title memory, which stays as it was (a flag on the resource,
/// `crate::resource::host_wrote`).
pub(crate) fn host_written(resource: This) {
    let new = crate::resource::note_host_written(resource);
    // Diagnostics: where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    // Skip populating `HOST_WRITTEN_AT` (and O(N) `retain` on every `forget`)
    // when DEBUG tracing is disabled.
    if new
        && tracing::enabled!(tracing::Level::DEBUG)
        && HOST_WRITTEN_SAID.load(std::sync::atomic::Ordering::Relaxed) < 200
        && let Some((at, desc)) = crate::resource::texture_memory(resource)
    {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            let mut map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(at as u64, (bytes, words[4], words[6], words[7], words[8], resource as usize));
            HOST_WRITTEN_COUNT.store(map.len(), std::sync::atomic::Ordering::Release);
        }
    }
}

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());
static HOST_WRITTEN_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static HOST_WRITTEN_SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A texture the title placed at `address` (description words `desc`) was
/// made: says so (the first 200) if it lies in the memory of a texture the host
/// copied into ([`host_written`]). Its own host copy is not where the copy
/// wrote: the copied texels are on the card in the other texture, and only
/// [`alias`] brings them to this view.
pub(crate) fn placed_in_host_written(address: u64, desc: &[u32; 14]) {
    if HOST_WRITTEN_SAID.load(std::sync::atomic::Ordering::Relaxed) >= 200
        || HOST_WRITTEN_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0
    {
        return;
    }
    let hit = {
        let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=address)
            .next_back()
            .filter(|(at, d)| address < **at + d.0)
            .map(|(at, d)| (*at, *d))
    };
    if let Some((at, (bytes, width, height, layers_levels, format, _))) = hit {
        let prev = HOST_WRITTEN_SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if prev < 200 {
            tracing::debug!(
                view_address = format_args!("{address:#x}"),
                view_offset = address - at,
                view_width = desc[4],
                view_height = desc[6],
                view_layers_levels = format_args!("{:#x}", desc[7]),
                view_format = desc[8],
                copied_address = format_args!("{at:#x}"),
                copied_bytes = bytes,
                copied_width = width,
                copied_height = height,
                copied_layers_levels = format_args!("{layers_levels:#x}"),
                copied_format = format,
                "placed textures: a view lies in the memory of a texture the host copied into: its own host copy holds none of what the copy wrote (the first 200)"
            );
            if prev == 199 {
                let mut map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
                map.clear();
                HOST_WRITTEN_COUNT.store(0, std::sync::atomic::Ordering::Release);
            }
        }
    }
}

/// Whether the host GPU wrote `resource` by a copy or resolve
/// ([`host_written`]): its host copy cannot be made again from title
/// memory. `resource` is a live resource.
pub(crate) fn host_wrote(resource: usize) -> bool {
    crate::resource::host_wrote(resource as This)
}

/// The title released a resource.
pub(crate) fn forget(resource: usize) {
    // Its memory may be given to other textures now (one run: most of the
    // lines of `placed_in_host_written` were views in memory a released
    // texture had held).
    if HOST_WRITTEN_COUNT.load(std::sync::atomic::Ordering::Acquire) != 0 {
        let mut map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        if HOST_WRITTEN_SAID.load(std::sync::atomic::Ordering::Relaxed) >= 200 {
            map.clear();
        } else {
            map.retain(|_, d| d.5 != resource);
        }
        HOST_WRITTEN_COUNT.store(map.len(), std::sync::atomic::Ordering::Release);
    }
    if THROUGH_BUILDING.load(Ordering::SeqCst) != 0 {
        let mut through = THROUGH.write().unwrap_or_else(|e| e.into_inner());
        THROUGH_GEN.fetch_add(1, Ordering::Release);
        if let Some(through) = through.as_mut() {
            through.remove(&resource);
            THROUGH_LEN.store(through.len(), Ordering::Release);
        }
    } else if THROUGH_LEN.load(Ordering::Acquire) != 0 {
        let present = THROUGH
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|m| m.contains_key(&resource));
        if present {
            let mut through = THROUGH.write().unwrap_or_else(|e| e.into_inner());
            THROUGH_GEN.fetch_add(1, Ordering::Release);
            if let Some(through) = through.as_mut() {
                through.remove(&resource);
                THROUGH_LEN.store(through.len(), Ordering::Release);
            }
        }
    }
}

/// Diagnostics, since the last line and since the start: uses of a texture
/// the title fills whose host copy no statement fed and no list wrote
/// ([`used`]).
#[cfg(feature = "diagnostics")]
static UNFED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Diagnostics: a use of title texture `resource`, one the title fills
/// ([`title_written`]): a table's read, a copy's source, the upscaler's
/// input (not the making of a slot). A host copy the title's events feed is
/// counted by them (`crate::texevents::serves`, with its check); one no
/// statement fed and no list wrote holds zeros, and is counted here and
/// named once per description (the first 64): what it is, how it came to
/// be and whether the title's events reach it
/// (`crate::resource::describe_at`). A kind named here in the world is a
/// kind of texture with no statement.
#[cfg(feature = "diagnostics")]
pub(crate) fn used(resource: This) {
    if crate::texevents::serves(resource) || crate::resource::host_wrote(resource) {
        return;
    }
    for n in &UNFED {
        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else { return };
    let (width, height, slices, levels, format) = desc.brief();
    let shape = format!("{width}x{height}x{slices}, {levels} levels, format {format}");
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= 64 || seen.contains(&shape) {
            return;
        }
        seen.push(shape.clone());
    }
    tracing::debug!(
        frame = crate::frame::current(),
        address = format_args!("{:#x}", memory as usize),
        texture = %crate::resource::describe_at(memory as u64, Some(resource)),
        "a texture used before any statement of the title's or copy on the card reached it, of a description not \
         named yet: {shape}"
    );
}

/// Diagnostics: the line of [`used`], per frame since the last.
#[cfg(feature = "diagnostics")]
pub(crate) fn unfed_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "  textures used before any statement of the title's or copy on the card reached them (a table's read, a \
         copy's source, the upscaler's input; their host copies hold zeros) per frame: {:.2}, since the start {}",
        UNFED[0].swap(0, Relaxed) as f64 / frames,
        UNFED[1].load(Relaxed),
    );
}

/// Whether a host texture's contents are the title's to state (it fills
/// them itself): a texture the host GPU does not render to or write.
#[cfg(feature = "diagnostics")]
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// One subresource to detile into upload memory: the title's level and
/// array slice, and where its rows go (the footprint's offset is from
/// `data`) with their count.
pub(crate) struct Part {
    pub(crate) mip: u32,
    pub(crate) slice: u32,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) rows: u32,
}

/// Detiles the subresources `parts` of a texture laid out as `layout` from
/// `tiled` (its memory from the start, at least as far as the levels named
/// reach) into upload memory at `data`. False if one could not be detiled
/// (said once).
pub(crate) fn detile_into(layout: &victory_formats::texture::Layout, tiled: &[u8], data: *mut u8, parts: &[Part]) -> bool {
    let _zone = victory_tracy::zone!("texture: detile");
    for p in parts {
        let f = p.footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * p.rows as usize * f.Depth as usize;
        // SAFETY: the caller's upload memory holds every part's footprint.
        let linear = unsafe { std::slice::from_raw_parts_mut(data.add(p.footprint.Offset as usize), len) };
        if let Err(e) = layout.detile(tiled, p.mip, p.slice, linear, pitch, pitch * p.rows as usize) {
            once!(?e, mip = p.mip, slice = p.slice, desc = ?layout.desc, "texture of a title event not detiled");
            return false;
        }
    }
    true
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let start = at as usize;
    if crate::regions::in_committed_heap(start, len) && !crate::regions::meets_wc_heap(start, len) {
        return true;
    }
    let (there, of) = readable(start, len, true);
    there == of
}

// The two questions above and below are not put to `VirtualQuery`, which
// answers with the length of the run of pages in the same state, found by
// walking the page tables to the run's end: 8.8 ms for one question in the
// title's 1.1 GB block (round 6). Asked three or more times for each of
// 3,000 textures a frame, the walks took 208-264 ms a frame, and
// the submitting thread's write-watch askings waited behind them (one run:
// 8-22 askings a frame of 6-21 ms each, 46-172 ms).

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const KERNEL_PAGE: usize = 4096;
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    let mut info: [MaybeUninit<PSAPI_WORKING_SET_EX_INFORMATION>; 1024] = [const { MaybeUninit::uninit() }; 1024];
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, slot) in info[..n].iter_mut().enumerate() {
            // SAFETY: PSAPI_WORKING_SET_EX_INFORMATION is POD; VirtualAttributes zeroed explicitly.
            let mut entry: PSAPI_WORKING_SET_EX_INFORMATION = unsafe { std::mem::zeroed() };
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
            slot.write(entry);
        }
        // SAFETY: `n` initialized entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, slot) in info[..n].iter().enumerate() {
            // Bit 0 of the answer: the page is in the working set.
            // SAFETY: initialized above and filled in by K32QueryWorkingSetEx.
            let valid = asked && unsafe { slot.assume_init_ref().VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(((page + i) * KERNEL_PAGE) as *const u8, &mut byte) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. For large textures (>=1 MiB, 16 blocks), neither the first
/// nor the last page committed short-circuits in a single 2-entry query;
/// smaller textures fit directly in one `K32QueryWorkingSetEx` call.
/// (Every build: `VICTORY_FILLED_LEVELS`, `crate::texevents`.)
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    if crate::regions::in_committed_heap(start, len) && !crate::regions::meets_wc_heap(start, len) {
        return len as u64;
    }
    const BLOCK: usize = 64 << 10;
    const KERNEL_PAGE: usize = 4096;
    let end = start.saturating_add(len);
    let last_byte = start.saturating_add(len - 1);
    let (first, last) = (start / BLOCK, last_byte / BLOCK);
    if last - first + 1 >= 16 {
        // SAFETY: PSAPI_WORKING_SET_EX_INFORMATION is plain data.
        let mut ends: [PSAPI_WORKING_SET_EX_INFORMATION; 2] = unsafe { std::mem::zeroed() };
        let p0 = start & !(KERNEL_PAGE - 1);
        let p1 = last_byte & !(KERNEL_PAGE - 1);
        ends[0].VirtualAddress = p0 as *mut _;
        ends[1].VirtualAddress = p1 as *mut _;
        // SAFETY: 2 entries; our own process.
        let ok = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                ends.as_mut_ptr().cast(),
                (2 * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        let end_ok = |e: &PSAPI_WORKING_SET_EX_INFORMATION, addr: usize| {
            // SAFETY: filled in by K32QueryWorkingSetEx.
            let valid = ok && unsafe { e.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            valid || crate::host::read_into(addr as *const u8, &mut byte)
        };
        if !end_ok(&ends[0], p0) && !end_ok(&ends[1], p1) {
            return 0;
        }
    }
    // By 64 KiB block, one page asked of each: the title's memory is
    // mapped in blocks of that size (the console's page), and the
    // answer is a measure of how much of a texture has arrived, not a
    // promise that every byte can be read.
    let mut info: [MaybeUninit<PSAPI_WORKING_SET_EX_INFORMATION>; 1024] = [const { MaybeUninit::uninit() }; 1024];
    let mut there = 0u64;
    let mut block = first;
    'outer: while block <= last {
        let n = (last - block + 1).min(info.len());
        for (i, slot) in info[..n].iter_mut().enumerate() {
            let lo = ((block + i) * BLOCK).max(start);
            // SAFETY: PSAPI_WORKING_SET_EX_INFORMATION is POD; VirtualAttributes zeroed explicitly.
            let mut entry: PSAPI_WORKING_SET_EX_INFORMATION = unsafe { std::mem::zeroed() };
            entry.VirtualAddress = (lo & !(KERNEL_PAGE - 1)) as *mut _;
            slot.write(entry);
        }
        // SAFETY: `n` initialized entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        let mut i = 0usize;
        while i < n {
            let base = (block + i) * BLOCK;
            let lo = base.max(start);
            let hi = base.saturating_add(BLOCK).min(end);
            let probe = (lo & !(KERNEL_PAGE - 1)) as *const u8;
            // SAFETY: initialized above and filled in by K32QueryWorkingSetEx.
            let valid = asked && unsafe { info[i].assume_init_ref().VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(probe, &mut byte) {
                there += (hi - lo) as u64;
                i += 1;
            } else {
                // Only pay the ~8.8 ms VirtualQuery page-table walk when a large
                // tail of unmapped blocks remains and the next block is also not
                // resident in the working set.
                let remaining = last - (block + i);
                let next_invalid = i + 1 < n
                    // SAFETY: `info[i + 1]` was initialized above and filled by K32QueryWorkingSetEx.
                    && !(asked && unsafe { info[i + 1].assume_init_ref().VirtualAttributes.Flags } & 1 != 0);
                if remaining >= 64 && next_invalid {
                    use windows_sys::Win32::System::Memory::{
                        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
                    };
                    let mut mbi = MaybeUninit::<MEMORY_BASIC_INFORMATION>::uninit();
                    // SAFETY: querying our own process address space into a validly sized out-struct.
                    let queried = unsafe {
                        VirtualQuery(probe.cast(), mbi.as_mut_ptr(), size_of::<MEMORY_BASIC_INFORMATION>())
                    };
                    if queried != 0 {
                        // SAFETY: VirtualQuery succeeded and initialized `mbi`.
                        let mbi = unsafe { mbi.assume_init() };
                        let inaccessible = mbi.State != MEM_COMMIT
                            || (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0;
                        if inaccessible && mbi.RegionSize > 0 {
                            let region_end = (mbi.BaseAddress as usize)
                                .saturating_add(mbi.RegionSize)
                                .min(end);
                            let skip_to_block = region_end / BLOCK;
                            if skip_to_block > block + i {
                                if skip_to_block < block + n {
                                    i = skip_to_block - block;
                                    continue;
                                }
                                block = skip_to_block;
                                continue 'outer;
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        block += n;
    }
    there
}
