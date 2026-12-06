//! Textures shaders write that the title's own code then reads on the CPU,
//! and the persistently mapped pool of `D3D12_HEAP_TYPE_READBACK` buffers
//! shared with `VICTORY_READ_BACK`.
//!
//! On the console the CPU and the GPU share memory, so what a compute pass
//! stores into a texture is in title memory for the CPU to read. Here it stays
//! in the texture's host copy. The title's ocean is one: its wave passes write
//! a 256x256 height map (R32_FLOAT) and a displacement map (R32G32_FLOAT), and
//! its CPU code samples both, which is what boats float on; it read memory
//! nothing had written (run rw1, `VICTORY_READ_WATCH=1`: about 30 places in
//! the title read those two kinds), and boats sank.
//!
//! For textures of the kinds in `VICTORY_TEXTURE_BACK` (comma-separated
//! `<width>x<height>f<format>`; unset or `1`: the four water formats found by
//! the upstream trace; `0`: none), a list in which shaders write one copies it
//! into a read-back buffer of ours when it closes, and once the list has run
//! the texels are tiled into the texture's title memory in the console's
//! layout, as the console's GPU would have left them.
//!
//! shortcut: by kind, not by texture: textures of those kinds the title never
//! reads are copied back too (about a megabyte per such list). The copy shows
//! what the list's last write left; a title read in between sees the frame
//! before, as it would before the console's GPU has run.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::object::This;

/// Minimum bucket capacity for pooled read-back buffers.
const POOL_MIN: u64 = 4096;
/// Idle byte cap for pooled read-back buffers (64 MiB).
const POOL_CAP: u64 = 64 << 20;
/// Idle byte cap on systems with limited host RAM (32 MiB).
const POOL_CAP_LIMITED: u64 = 32 << 20;
/// Maximum retained capacity of a thread's tiling scratch buffer (4 MiB).
const TILED_CAP_MOST: usize = 4 << 20;

#[cfg(test)]
static TEST_POOL_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether read-back buffers are pooled and kept persistently mapped
/// (`VICTORY_READBACK_POOL`, on by default; `0` disables pooling for A/B
/// benchmarking).
pub(crate) fn readback_pool() -> bool {
    #[cfg(test)]
    match TEST_POOL_OVERRIDE.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_READBACK_POOL").is_none_or(|v| v != "0"))
}

struct RawReadBack {
    buffer: ID3D12Resource,
    data: *mut u8,
    capacity: u64,
}

// SAFETY: `ID3D12Resource` is free-threaded COM, and `data` is the persistent
// CPU mapping of its `D3D12_HEAP_TYPE_READBACK` memory (`WRITE_BACK` coherent
// on x86-64). Only one `ReadBack` owns a `RawReadBack` at a time, and CPU reads
// happen after the GPU submission writing into it has signalled its fence.
unsafe impl Send for RawReadBack {}
// SAFETY: Shared references to `ReadBack` expose read-only access after fence
// completion and the free-threaded `ID3D12Resource`.
unsafe impl Sync for RawReadBack {}

impl Drop for RawReadBack {
    fn drop(&mut self) {
        // SAFETY: mapped once when created in `take_read_back`, never unmapped while pooled.
        unsafe { self.buffer.Unmap(0, None) };
    }
}

/// Number of power-of-two size buckets starting at `POOL_MIN` (4 KiB .. 512 GiB).
const POOL_BUCKETS: usize = 28;

fn bucket_index(capacity: u64) -> Option<usize> {
    if capacity < POOL_MIN || !capacity.is_power_of_two() {
        return None;
    }
    let idx = (capacity.trailing_zeros() - POOL_MIN.trailing_zeros()) as usize;
    (idx < POOL_BUCKETS).then_some(idx)
}

/// Idle persistently mapped read-back buffers, bucketed by power-of-two
/// capacity for O(1) LIFO `take` and stamped oldest-first for watermark and
/// cap-pressure eviction.
struct ReadBackPool {
    buckets: [Vec<(RawReadBack, u64)>; POOL_BUCKETS],
    next_stamp: u64,
    bytes: u64,
    low: u64,
}

impl ReadBackPool {
    const fn new() -> Self {
        Self {
            buckets: [const { Vec::new() }; POOL_BUCKETS],
            next_stamp: 0,
            bytes: 0,
            low: 0,
        }
    }

    fn take(&mut self, capacity: u64) -> Option<RawReadBack> {
        let idx = bucket_index(capacity)?;
        let (raw, _) = self.buckets[idx].pop()?;
        self.bytes -= capacity;
        self.low = self.low.min(self.bytes);
        Some(raw)
    }

    fn pop_oldest_matching(&mut self, max_capacity: u64) -> Option<RawReadBack> {
        let mut best: Option<(usize, u64)> = None;
        for (idx, bucket) in self.buckets.iter().enumerate() {
            let Some((raw, stamp)) = bucket.first() else {
                continue;
            };
            if raw.capacity <= max_capacity && best.is_none_or(|(_, s)| *stamp < s) {
                best = Some((idx, *stamp));
            }
        }
        let (idx, _) = best?;
        let (raw, _) = self.buckets[idx].remove(0);
        self.bytes -= raw.capacity;
        self.low = self.low.min(self.bytes);
        Some(raw)
    }

    fn give(&mut self, raw: RawReadBack, most: u64) -> Vec<RawReadBack> {
        if most == 0 || raw.capacity > most {
            return vec![raw];
        }
        let Some(idx) = bucket_index(raw.capacity) else {
            return vec![raw];
        };
        let mut evicted = Vec::new();
        while self.bytes.saturating_add(raw.capacity) > most {
            let Some(old) = self.pop_oldest_matching(u64::MAX) else {
                evicted.push(raw);
                return evicted;
            };
            evicted.push(old);
        }
        self.bytes += raw.capacity;
        let stamp = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1);
        self.buckets[idx].push((raw, stamp));
        evicted
    }

    fn trim_window(&mut self) -> Vec<RawReadBack> {
        let mut out = Vec::new();
        let mut left = self.low;
        while left >= POOL_MIN {
            let Some(raw) = self.pop_oldest_matching(left) else {
                break;
            };
            left -= raw.capacity;
            out.push(raw);
        }
        self.low = self.bytes;
        out
    }

    fn clear(&mut self) -> Vec<RawReadBack> {
        self.bytes = 0;
        self.low = 0;
        let mut out = Vec::new();
        for bucket in &mut self.buckets {
            out.extend(bucket.drain(..).map(|(raw, _)| raw));
        }
        out
    }
}

static READBACK_POOL: Mutex<ReadBackPool> = Mutex::new(ReadBackPool::new());
static POOL_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_MADE: AtomicU64 = AtomicU64::new(0);

fn bucket_capacity(size: u64) -> Option<u64> {
    size.max(POOL_MIN).checked_next_power_of_two()
}

fn pool_cap(pooled: bool, pressured: bool, limited_ram: bool) -> u64 {
    if !pooled || pressured {
        0
    } else if limited_ram {
        POOL_CAP_LIMITED
    } else {
        POOL_CAP
    }
}

/// A persistently mapped `D3D12_HEAP_TYPE_READBACK` buffer.
///
/// Recycled straight to [`READBACK_POOL`] in `HostList::reset()` once the
/// submission's fence has completed; if dropped directly (such as on an
/// aborted or unreset list), retired through `crate::host::retire` so an
/// in-flight GPU copy can never race with subsequent pool reuse or release.
pub(crate) struct ReadBack(Option<RawReadBack>);

struct RetiredReadBack(Option<RawReadBack>);

impl Drop for RetiredReadBack {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            give_read_back(raw);
        }
    }
}

impl ReadBack {
    pub(crate) fn resource(&self) -> &ID3D12Resource {
        &self.0.as_ref().expect("live ReadBack").buffer
    }

    pub(crate) fn data(&self) -> *const u8 {
        self.0.as_ref().expect("live ReadBack").data.cast_const()
    }

    pub(crate) fn capacity(&self) -> u64 {
        self.0.as_ref().expect("live ReadBack").capacity
    }

    /// Returns this buffer directly to the pool. Call ONLY after every GPU
    /// command list that recorded a copy into it has finished executing (or if
    /// no command list naming it was ever submitted).
    pub(crate) fn recycle(mut self) {
        if let Some(raw) = self.0.take() {
            give_read_back(raw);
        }
    }
}

impl Drop for ReadBack {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            crate::host::retire_sync(RetiredReadBack(Some(raw)));
        }
    }
}

pub(crate) fn take_read_back(host: &crate::host::Host, size: u64) -> Option<ReadBack> {
    let pooled = readback_pool();
    let capacity = if pooled { bucket_capacity(size)? } else { size.max(1) };
    if pooled
        && !crate::residency::critical_commit()
        && let Some(raw) = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).take(capacity)
    {
        POOL_HITS.fetch_add(1, Ordering::Relaxed);
        return Some(ReadBack(Some(raw)));
    }
    let buffer = host.read_back_buffer(capacity)?;
    crate::cardledger::shared_use(&buffer, crate::cardledger::Use::TexBack);
    let mut data = std::ptr::null_mut();
    // SAFETY: a fresh `D3D12_HEAP_TYPE_READBACK` buffer of `capacity` bytes,
    // mapped once for its lifetime.
    if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_err() || data.is_null() {
        tracing::warn!(capacity, "a read-back buffer could not be mapped");
        return None;
    }
    POOL_MADE.fetch_add(1, Ordering::Relaxed);
    Some(ReadBack(Some(RawReadBack { buffer, data: data.cast(), capacity })))
}

fn give_read_back(raw: RawReadBack) {
    let most = pool_cap(
        readback_pool(),
        crate::residency::critical_commit(),
        crate::residency::limited_host_ram(),
    );
    if most == 0 {
        // Pool disabled or commit critical: drop directly without locking `READBACK_POOL`.
        drop(raw);
        return;
    }
    let mut freed = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).give(raw, most);
    if crate::host::allocator_trim().is_some() {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000 && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            freed.extend(READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).trim_window());
        }
    }
    // Dropped outside the pool lock (`D3DKMTDestroyAllocation2`).
    drop(freed);
}

/// Frees all idle read-back buffers when host memory is pressured.
pub(crate) fn trim_read_backs() {
    let freed = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(freed);
}

/// 1 Hz sweep trim of idle read-back buffers under host memory pressure:
/// trims only the unborrowed low-water surplus across the 1-second sweep
/// window unless commit is critical, so active per-frame read-back buffers
/// are not destroyed and recreated every second.
pub(crate) fn sweep_read_backs() {
    crate::fileback::sweep_pressure();
    if crate::residency::critical_commit() {
        trim_read_backs();
    } else {
        let freed = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).trim_window();
        drop(freed);
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_KINDS: std::cell::Cell<Option<&'static [(u64, u32, u32)]>> =
        const { std::cell::Cell::new(None) };
}

/// The kinds copied back: (width, height, format).
fn kinds() -> &'static [(u64, u32, u32)] {
    #[cfg(test)]
    if let Some(kinds) = TEST_KINDS.get() {
        return kinds;
    }
    static KINDS: OnceLock<Vec<(u64, u32, u32)>> = OnceLock::new();
    KINDS.get_or_init(|| {
        const DEFAULT: &str = "256x256f41,256x256f16,64x64f16,128x128f36";
        let list = match std::env::var("VICTORY_TEXTURE_BACK").as_deref() {
            Ok("1") | Err(_) => DEFAULT.to_owned(),
            Ok(spec) => spec.to_owned(),
        };
        let kinds: Vec<(u64, u32, u32)> = list
            .split(',')
            .filter_map(|k| {
                let (size, format) = k.trim().split_once('f')?;
                let (w, h) = size.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?, format.parse().ok()?))
            })
            .collect();
        if !kinds.is_empty() {
            tracing::info!(?kinds, "textures of these kinds that shaders write are copied back into title memory (VICTORY_TEXTURE_BACK)");
        }
        kinds
    })
}

/// Whether title texture `resource` is of a kind copied back.
pub(crate) fn wanted(resource: This) -> bool {
    let kinds = kinds();
    !kinds.is_empty()
        && crate::resource::texture_kind(resource).is_some_and(|k| kinds.contains(&k))
}

/// An outstanding write to a specific allocation. Mapping and resource
/// changes invalidate only the writes that could touch the replaced memory.
struct Ticket {
    owner: usize,
    at: usize,
    end: usize,
    valid: AtomicBool,
}

static TICKETS: Mutex<Vec<Weak<Ticket>>> = Mutex::new(Vec::new());
static TRACKING: AtomicBool = AtomicBool::new(false);

fn track(owner: usize, at: usize, end: usize) -> Arc<Ticket> {
    let ticket = Arc::new(Ticket { owner, at, end, valid: AtomicBool::new(true) });
    let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|weak| weak.strong_count() != 0);
    tickets.push(Arc::downgrade(&ticket));
    TRACKING.store(true, Ordering::Release);
    ticket
}

fn invalidate(matches: impl Fn(&Ticket) -> bool) {
    if !TRACKING.load(Ordering::Acquire) {
        return;
    }
    let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|weak| {
        let Some(ticket) = weak.upgrade() else { return false };
        if matches(&ticket) {
            ticket.valid.store(false, Ordering::Release);
            return false;
        }
        true
    });
    if tickets.is_empty() {
        TRACKING.store(false, Ordering::Release);
    }
}

pub(crate) fn released(owner: usize) {
    invalidate(|ticket| ticket.owner == owner);
    PACER.lock().unwrap_or_else(|e| e.into_inner()).invalidate_owner(owner);
}

pub(crate) fn replaced(at: usize) {
    invalidate(|ticket| ticket.at == at);
    PACER.lock().unwrap_or_else(|e| e.into_inner()).invalidate_at(at);
}

pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    invalidate(|ticket| at < ticket.end && ticket.at < end);
    PACER.lock().unwrap_or_else(|e| e.into_inner()).invalidate_range(at, end);
}

pub(crate) struct Target {
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Target {
    pub(crate) fn new(resource: This) -> Option<Self> {
        // Keep the host copy independently of the title's resource lifetime.
        let copy = crate::resource::host_copy(resource)?;
        let _mapping = crate::watch::title_memory_reading();
        let (layout, at, size) = crate::resource::title_texture(resource)?;
        let end = at.checked_add(size).filter(|&end| at != 0 && end > at)?;
        let ticket = track(resource as usize, at, end);
        Some(Self { copy, layout, ticket })
    }

    pub(crate) fn owner(&self) -> usize { self.ticket.owner }

    /// Whether the ticket is still valid: the texture's memory has not been
    /// reused or remapped since it was registered. A stale target is
    /// re-registered so the read-back tracks the memory the texture is in
    /// now, not where it was when it was last written.
    pub(crate) fn fresh(&self) -> bool { self.ticket.valid.load(Ordering::Acquire) }

    pub(crate) fn can_land(&self) -> bool {
        if self.layout.addressable() {
            return true;
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(
            width = self.layout.desc.width,
            height = self.layout.desc.height,
            swizzle = self.layout.desc.swizzle.0,
            samples = self.layout.desc.samples,
            block_aligned = self.ticket.at.is_multiple_of(self.layout.alignment as usize),
            "texture readback skipped: tiling this console layout is unsupported"
        ));
        false
    }
}

/// What `GetCopyableFootprints` was asked for: the dimension and the sample
/// count belong here because `DepthOrArraySize` is a depth for a
/// `TEXTURE3D` and an array size for a `TEXTURE2D`, so a 64x64x64 volume and
/// a 64-layer 64x64 array of the same format and mip count would otherwise
/// share one footprint list and one read-back buffer size.
type FootprintKey = (u64, u64, u32, u16, u16, i32, u32);

fn footprint_key(desc: &D3D12_RESOURCE_DESC) -> FootprintKey {
    (
        desc.Dimension.0 as u64,
        desc.Width,
        desc.Height,
        desc.DepthOrArraySize,
        desc.MipLevels,
        desc.Format.0,
        desc.SampleDesc.Count,
    )
}

/// The subresources `GetCopyableFootprints` is asked about: one per mip for a
/// 3D texture, one per mip per (array) slice otherwise.
fn subresource_count(desc: &D3D12_RESOURCE_DESC) -> u32 {
    let mips = u32::from(desc.MipLevels.max(1));
    if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips
    } else {
        mips * u32::from(desc.DepthOrArraySize.max(1))
    }
}

struct Footprints {
    subresources: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
    mips: u32,
    total: u64,
}

fn footprints_cache() -> &'static RwLock<HashMap<FootprintKey, Arc<Footprints>>> {
    static CACHE: OnceLock<RwLock<HashMap<FootprintKey, Arc<Footprints>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn footprints_of(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Option<Arc<Footprints>> {
    let key = footprint_key(desc);
    if let Some(found) = footprints_cache().read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(found.clone());
    }
    let mips = u32::from(desc.MipLevels.max(1));
    let count = subresource_count(desc);
    let n = count as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: out arrays of `n` entries.
    unsafe {
        device.GetCopyableFootprints(
            desc,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    // The last footprint's advertised extent can omit row-end padding.
    // The tiler reads a pitched slice, so the mapped buffer must include it.
    let mut subresources = Vec::with_capacity(n);
    for (footprint, row_count) in footprints.into_iter().zip(rows) {
        let format = footprint.Footprint;
        let pitched = u64::from(format.RowPitch)
            .checked_mul(u64::from(row_count))?
            .checked_mul(u64::from(format.Depth))?;
        total = total.max(footprint.Offset.checked_add(pitched)?);
        subresources.push((footprint, row_count));
    }
    let built = Arc::new(Footprints { subresources, mips, total });
    let mut cache = footprints_cache().write().unwrap_or_else(|e| e.into_inner());
    Some(cache.entry(key).or_insert_with(|| built).clone())
}

/// Per-frame non-urgent readback byte budget under normal headroom (4 MiB).
const FRAME_BUDGET_BYTES: u64 = 4 << 20;
/// Per-frame non-urgent readback byte budget under memory pressure (2 MiB).
const FRAME_BUDGET_BYTES_PRESSURED: u64 = 2 << 20;
/// Per-frame non-urgent readback byte budget under critical commit (1 MiB).
const FRAME_BUDGET_BYTES_CRITICAL: u64 = 1 << 20;
/// Per-frame non-urgent readback op budget under normal headroom.
const FRAME_BUDGET_OPS: u32 = 8;
/// Per-frame non-urgent readback op budget under memory pressure.
const FRAME_BUDGET_OPS_PRESSURED: u32 = 4;
/// Per-frame non-urgent readback op budget under critical commit.
const FRAME_BUDGET_OPS_CRITICAL: u32 = 2;
/// Maximum deferred ranges remembered for next-frame fairness.
const DEFERRED_RANGES_CAP: usize = 64;

fn budget_override_mib() -> Option<u64> {
    static OVERRIDE: OnceLock<Option<u64>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_TEXBACK_BUDGET_MIB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

/// Returns `(max_bytes, max_ops)` for non-urgent readbacks in one frame.
/// `(0, 0)` disables pacing (unlimited, while still coalescing duplicates).
fn frame_budget_for(override_mib: Option<u64>, pressured: bool, critical: bool) -> (u64, u32) {
    if let Some(mib) = override_mib {
        if mib == 0 {
            return (0, 0);
        }
        let base = mib.saturating_mul(1 << 20);
        return if critical {
            ((base / 4).max(256 << 10), FRAME_BUDGET_OPS_CRITICAL)
        } else if pressured {
            ((base / 2).max(512 << 10), FRAME_BUDGET_OPS_PRESSURED)
        } else {
            (base, FRAME_BUDGET_OPS)
        };
    }
    if critical {
        (FRAME_BUDGET_BYTES_CRITICAL, FRAME_BUDGET_OPS_CRITICAL)
    } else if pressured {
        (FRAME_BUDGET_BYTES_PRESSURED, FRAME_BUDGET_OPS_PRESSURED)
    } else {
        (FRAME_BUDGET_BYTES, FRAME_BUDGET_OPS)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Admit {
    Allow(u64),
    Coalesced,
    Paced,
}

struct PendingReadback {
    id: u64,
    owner: usize,
    at: usize,
    end: usize,
    frame: u64,
    superseded_by: Option<u64>,
    landed: bool,
}

/// Coalesces duplicate/overlapping pending texture readbacks and paces
/// non-urgent readbacks within a bounded per-frame budget while allowing
/// urgent CPU-sync readbacks to bypass pacing immediately.
struct ReadbackPacer {
    next_id: u64,
    frame: u64,
    frame_bytes: u64,
    frame_ops: u32,
    pending: Vec<PendingReadback>,
    deferred_ranges: Vec<(usize, usize)>,
}

impl ReadbackPacer {
    const fn new() -> Self {
        Self {
            next_id: 1,
            frame: 0,
            frame_bytes: 0,
            frame_ops: 0,
            pending: Vec::new(),
            deferred_ranges: Vec::new(),
        }
    }

    fn advance_frame(&mut self, frame: u64) {
        if frame != self.frame {
            self.frame = frame;
            self.frame_bytes = 0;
            self.frame_ops = 0;
            self.prune_landed();
        }
    }

    fn prune_landed(&mut self) {
        let keep_targets: Vec<u64> = self
            .pending
            .iter()
            .filter(|p| !p.landed)
            .filter_map(|p| p.superseded_by)
            .collect();
        self.pending
            .retain(|p| !p.landed || keep_targets.contains(&p.id));
    }

    #[allow(clippy::too_many_arguments)]
    fn admit(
        &mut self,
        owner: usize,
        at: usize,
        end: usize,
        bytes: u64,
        frame: u64,
        urgent: bool,
        max_bytes: u64,
        max_ops: u32,
    ) -> Admit {
        self.advance_frame(frame);

        if !urgent {
            // Coalesce duplicate or fully covered pending readbacks already in flight for this frame.
            let covered = self.pending.iter().any(|p| {
                !p.landed
                    && p.frame == frame
                    && ((p.owner == owner && p.at == at && p.end == end)
                        || (p.at <= at && end <= p.end))
            });
            if covered {
                return Admit::Coalesced;
            }

            let was_deferred = if let Some(pos) = self.deferred_ranges.iter().position(|&(a, e)| a == at && e == end) {
                self.deferred_ranges.swap_remove(pos);
                true
            } else {
                false
            };

            let over_budget = max_ops > 0
                && self.frame_ops > 0
                && (self.frame_ops >= max_ops
                    || (max_bytes > 0 && self.frame_bytes.saturating_add(bytes) > max_bytes));
            if over_budget && !was_deferred {
                if self.deferred_ranges.len() < DEFERRED_RANGES_CAP
                    && !self.deferred_ranges.iter().any(|&(a, e)| a == at && e == end)
                {
                    self.deferred_ranges.push((at, end));
                }
                return Admit::Paced;
            }
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        for old in &mut self.pending {
            if !old.landed && at <= old.at && old.end <= end {
                old.superseded_by = Some(id);
            }
        }
        self.pending.push(PendingReadback {
            id,
            owner,
            at,
            end,
            frame,
            superseded_by: None,
            landed: false,
        });
        self.frame_ops = self.frame_ops.saturating_add(1);
        self.frame_bytes = self.frame_bytes.saturating_add(bytes);
        Admit::Allow(id)
    }

    fn should_land(&mut self, id: u64, urgent: bool) -> bool {
        if id == 0 {
            return true;
        }
        let superseded_by = match self.pending.iter().find(|p| p.id == id) {
            Some(p) => p.superseded_by,
            None => return true,
        };
        if !urgent
            && let Some(newer_id) = superseded_by
            && self.pending.iter().any(|p| p.id == newer_id && p.landed)
        {
            if let Some(entry) = self.pending.iter_mut().find(|p| p.id == id) {
                entry.landed = true;
            }
            self.prune_landed();
            return false;
        }
        true
    }

    fn mark_landed(&mut self, id: u64) {
        if id == 0 {
            return;
        }
        if let Some(entry) = self.pending.iter_mut().find(|p| p.id == id) {
            entry.landed = true;
        }
        self.prune_landed();
    }

    fn finish(&mut self, id: u64) {
        if id == 0 {
            return;
        }
        let referenced_landed = self.pending.iter().any(|p| p.id == id && p.landed)
            && self.pending.iter().any(|p| !p.landed && p.superseded_by == Some(id));
        if !referenced_landed {
            self.pending.retain(|p| p.id != id);
            // Clear stale superseding links to an aborted/unlanded readback so older ones still land.
            for p in &mut self.pending {
                if p.superseded_by == Some(id) {
                    p.superseded_by = None;
                }
            }
        }
    }

    fn invalidate_owner(&mut self, owner: usize) {
        self.pending.retain(|p| p.owner != owner);
    }

    fn invalidate_at(&mut self, at: usize) {
        self.pending.retain(|p| p.at != at);
        self.deferred_ranges.retain(|&(a, _)| a != at);
    }

    fn invalidate_range(&mut self, at: usize, end: usize) {
        self.pending.retain(|p| !(at < p.end && p.at < end));
        self.deferred_ranges.retain(|&(a, e)| !(at < e && a < end));
    }
}

static PACER: Mutex<ReadbackPacer> = Mutex::new(ReadbackPacer::new());
static COALESCED_RECORDS: AtomicU64 = AtomicU64::new(0);
static PACED_RECORDS: AtomicU64 = AtomicU64::new(0);
static COALESCED_LANDS: AtomicU64 = AtomicU64::new(0);

fn pacer_finish(id: u64) {
    if id != 0 {
        PACER.lock().unwrap_or_else(|e| e.into_inner()).finish(id);
    }
}

/// The readback resources and the allocation the pixels belong to.
pub(crate) struct Back {
    buffer: Option<ReadBack>,
    footprints: Arc<Footprints>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
    pacer_id: u64,
}

impl Back {
    pub(crate) fn range(&self) -> (usize, usize) {
        (self.ticket.at, self.ticket.end)
    }

    pub(crate) fn recycle(mut self) {
        if let Some(buffer) = self.buffer.take() {
            buffer.recycle();
        }
        pacer_finish(std::mem::take(&mut self.pacer_id));
    }

    #[cfg(test)]
    pub(crate) fn test_range(at: usize, end: usize) -> Self {
        use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
        let tex = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 1,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 41,
            samples: 1,
            swizzle: Swizzle::LINEAR,
        })
        .expect("1x1 test layout");
        Self {
            buffer: Some(ReadBack(None)),
            footprints: Arc::new(Footprints { subresources: Vec::new(), mips: 1, total: 0 }),
            layout: tex.planes.into_iter().next().expect("single plane").layout,
            ticket: track(0, at, end),
            pacer_id: 0,
        }
    }
}

impl Drop for Back {
    fn drop(&mut self) {
        pacer_finish(std::mem::take(&mut self.pacer_id));
    }
}

fn record_texture_with_footprints(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    footprints: Arc<Footprints>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
    pacer_id: u64,
) -> Option<Back> {
    let buffer = host.read_back(footprints.total)?;
    let raw_dst = buffer.resource();
    for (i, (footprint, _)) in footprints.subresources.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(raw_dst) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        // SAFETY: an open list; the texture is in the copy-source state.
        { let _m = crate::marks::copy(list, "ours: texture back to title memory"); unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) }; }
    }
    Some(Back { buffer: Some(buffer), footprints, layout, ticket, pacer_id })
}

#[cfg(test)]
fn record_texture(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
) -> Option<Back> {
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { texture.GetDesc() };
    let footprints = footprints_of(&host.device, &desc)?;
    record_texture_with_footprints(host, list, texture, footprints, layout, ticket, 0)
}

fn record_with_urgency(list: &ID3D12GraphicsCommandList, target: Target, urgent: bool) -> Option<Back> {
    if !target.ticket.valid.load(Ordering::Acquire) {
        return None;
    }
    let host = crate::host::host()?;
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { target.copy.texture.GetDesc() };
    let footprints = footprints_of(&host.device, &desc)?;
    let critical = crate::residency::critical_commit();
    let pressured = critical || crate::residency::pressured() || crate::residency::host_room_low();
    let (max_bytes, max_ops) = frame_budget_for(budget_override_mib(), pressured, critical);
    let frame = crate::frame::current();
    let pacer_id = match PACER.lock().unwrap_or_else(|e| e.into_inner()).admit(
        target.ticket.owner,
        target.ticket.at,
        target.ticket.end,
        footprints.total,
        frame,
        urgent,
        max_bytes,
        max_ops,
    ) {
        Admit::Allow(id) => id,
        Admit::Coalesced => {
            let n = COALESCED_RECORDS.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_power_of_two() {
                tracing::debug!(coalesced = n, "coalesced duplicate pending texture readback");
            }
            return None;
        }
        Admit::Paced => {
            let n = PACED_RECORDS.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_power_of_two() {
                tracing::debug!(paced = n, frame, "paced non-urgent texture readback past frame budget");
            }
            return None;
        }
    };
    let Some(back) = record_texture_with_footprints(
        host,
        list,
        &target.copy.texture,
        footprints,
        target.layout,
        target.ticket,
        pacer_id,
    ) else {
        pacer_finish(pacer_id);
        return None;
    };
    Some(back)
}

/// Records a host copy from a texture already in COPY_SOURCE (subject to
/// pending-readback coalescing and per-frame non-urgent pacing).
pub(crate) fn record(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    record_with_urgency(list, target, false)
}

/// Records an urgent host copy when a CPU read forces a sync, bypassing
/// non-urgent coalescing and per-frame pacing.
#[allow(dead_code)]
pub(crate) fn record_urgent(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    record_with_urgency(list, target, true)
}

std::thread_local! {
    static TILED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static TILED_PREV: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_scratch<R>(
    tls: &'static std::thread::LocalKey<RefCell<Vec<u8>>>,
    size: usize,
    f: impl FnOnce(&mut [u8]) -> R,
) -> R {
    tls.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            if scratch.len() < size {
                scratch.resize(size, 0);
            }
            let out = f(&mut scratch[..size]);
            if scratch.capacity() > TILED_CAP_MOST {
                *scratch = Vec::new();
            }
            out
        } else {
            let mut fallback = vec![0u8; size];
            f(&mut fallback)
        }
    })
}

fn with_tiled_scratch<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    with_scratch(&TILED, size, f)
}

const PAGE_BYTES: usize = 4096;

/// Skips reading the old title bytes when a single addressable subresource
/// covers the whole allocation (`VICTORY_TEXBACK_FULL_OVERWRITE`, on by
/// default; `0` restores the full read-before-write path).
fn skip_old_pixels() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXBACK_FULL_OVERWRITE").is_none_or(|v| v != "0"))
}

fn full_overwrite(layout: &victory_formats::texture::Layout, subresources: usize, size: usize) -> bool {
    use victory_formats::texture::{Dimension, Swizzle};

    let [mip] = layout.mips.as_slice() else { return false };
    let pixels = u64::from(mip.width) * u64::from(mip.height);
    subresources == 1
        && layout.desc.dimension == Dimension::Tex2d
        && matches!(layout.desc.swizzle, Swizzle::LINEAR | Swizzle::SW_4KB_S)
        && layout.addressable()
        && layout.desc.samples == 1
        && layout.slices == 1
        && mip.depth == 1
        && pixels.checked_mul(u64::from(layout.desc.element_bytes)) == Some(size as u64)
        && layout.size == size as u64
}

/// Under the mapping guard, use the existing full read for partial layouts
/// and software views. A full native overwrite only needs one safe read
/// per page to retain the previous mapping check.
fn probe_readable_pages(at: usize, size: usize) -> Option<usize> {
    if size == 0 || !crate::safecopy::on() || !crate::watch::soft_runs(at, size).is_empty() {
        return None;
    }
    let end = at.checked_add(size)?;
    if crate::watch::soft().is_none() {
        crate::watch::materialize(at, size);
    }
    let pages = at / PAGE_BYTES..=(end - 1) / PAGE_BYTES;
    let probes = pages.end() - pages.start() + 1;
    let mut byte = 0u8;
    let readable = pages.into_iter().all(|page| {
        let src = (page * PAGE_BYTES).max(at) as *const u8;
        // SAFETY: byte is writable and safecopy handles unreadable title pages.
        unsafe { crate::safecopy::copy(&mut byte, src, 1) }
    });
    readable.then_some(size - probes)
}

fn read_previous(at: usize, tiled: &mut [u8], overwrite: bool) -> Option<usize> {
    let size = tiled.len();
    if !overwrite || size == 0 || !crate::safecopy::on() || !crate::watch::soft_runs(at, size).is_empty() {
        return crate::host::read_into(at as *const u8, tiled).then_some(0);
    }
    probe_readable_pages(at, size)
}

/// Returns `(from, to)` byte bounds of the differing range between equal-length
/// slices `a` and `b`, or `(0, 0)` when all bytes match.
fn diff_bytes_range(a: &[u8], b: &[u8]) -> (usize, usize) {
    debug_assert_eq!(a.len(), b.len());
    let len = a.len();
    if len == 0 {
        return (0, 0);
    }
    let first = first_diff_byte(a, b);
    let Some(from) = first else {
        return (0, 0);
    };
    let to = last_diff_byte_end(a, b, from);
    (from, to)
}

fn first_diff_byte(a: &[u8], b: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified above.
        return unsafe { first_diff_byte_avx2(a, b) };
    }
    let mut i = 0;
    while i + 8 <= a.len() {
        let x = u64::from_ne_bytes(a[i..i + 8].try_into().unwrap_or([0; 8]));
        let y = u64::from_ne_bytes(b[i..i + 8].try_into().unwrap_or([0; 8]));
        if x != y {
            return (i..i + 8).find(|&k| a[k] != b[k]);
        }
        i += 8;
    }
    (i..a.len()).find(|&k| a[k] != b[k])
}

fn last_diff_byte_end(a: &[u8], b: &[u8], from: usize) -> usize {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified above.
        return unsafe { last_diff_byte_end_avx2(a, b, from) };
    }
    let mut end = a.len();
    while end >= from + 8 {
        let i = end - 8;
        let x = u64::from_ne_bytes(a[i..end].try_into().unwrap_or([0; 8]));
        let y = u64::from_ne_bytes(b[i..end].try_into().unwrap_or([0; 8]));
        if x != y {
            return (i..end).rev().find(|&k| a[k] != b[k]).map_or(from + 1, |k| k + 1);
        }
        end = i;
    }
    (from..end).rev().find(|&k| a[k] != b[k]).map_or(from + 1, |k| k + 1)
}

#[cfg(target_arch = "x86_64")]
/// # Safety
/// The CPU must support AVX2.
#[target_feature(enable = "avx2")]
unsafe fn first_diff_byte_avx2(a: &[u8], b: &[u8]) -> Option<usize> {
    use std::arch::x86_64::{__m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8};
    let len = a.len();
    let (pa, pb) = (a.as_ptr(), b.as_ptr());
    let mut i = 0usize;
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`.
        let eq = unsafe {
            let x = _mm256_loadu_si256(pa.add(i).cast::<__m256i>());
            let y = _mm256_loadu_si256(pb.add(i).cast::<__m256i>());
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(x, y)) as u32
        };
        let diff = !eq;
        if diff != 0 {
            return Some(i + diff.trailing_zeros() as usize);
        }
        i += 32;
    }
    (i..len).find(|&k| a[k] != b[k])
}

#[cfg(target_arch = "x86_64")]
/// # Safety
/// The CPU must support AVX2.
#[target_feature(enable = "avx2")]
unsafe fn last_diff_byte_end_avx2(a: &[u8], b: &[u8], from: usize) -> usize {
    use std::arch::x86_64::{__m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8};
    let (pa, pb) = (a.as_ptr(), b.as_ptr());
    let mut end = a.len();
    while end >= from + 32 {
        let i = end - 32;
        // SAFETY: `i + 32 <= a.len()`.
        let eq = unsafe {
            let x = _mm256_loadu_si256(pa.add(i).cast::<__m256i>());
            let y = _mm256_loadu_si256(pb.add(i).cast::<__m256i>());
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(x, y)) as u32
        };
        let diff = !eq;
        if diff != 0 {
            return i + (32 - diff.leading_zeros() as usize);
        }
        end = i;
    }
    (from..end).rev().find(|&k| a[k] != b[k]).map_or(from + 1, |k| k + 1)
}

static OLD_BYTES_SAVED: AtomicU64 = AtomicU64::new(0);

fn tile_subresources(
    back: &Back,
    data: *const u8,
    capacity: usize,
    dst: &mut [u8],
) -> bool {
    for (i, (footprint, rows)) in back.footprints.subresources.iter().enumerate() {
        let mips = back.footprints.mips;
        let (mip, slice) = (i as u32 % mips, i as u32 / mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * (*rows as usize) * (f.Depth as usize);
        let offset = footprint.Offset as usize;
        if offset.saturating_add(len) > capacity {
            return false;
        }
        // SAFETY: persistently mapped `D3D12_HEAP_TYPE_READBACK` buffer of
        // `capacity` bytes, written by the GPU list whose fence has completed.
        let linear = unsafe { std::slice::from_raw_parts(data.add(offset), len) };
        if let Err(e) = back.layout.tile(dst, mip, slice, linear, pitch, pitch * (*rows as usize)) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(?e, mip, slice, "a texture copied back could not be tiled"));
            return false;
        }
    }
    true
}

/// Once the list has run, tile its texels back into the same title allocation.
pub(crate) fn land(back: &Back) {
    static COPIED: AtomicU64 = AtomicU64::new(0);
    static STALE: AtomicU64 = AtomicU64::new(0);
    if !back.ticket.valid.load(Ordering::Acquire) {
        let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
        if skipped.is_power_of_two() {
            tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
        }
        return;
    }
    if back.pacer_id != 0
        && !PACER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_land(back.pacer_id, false)
    {
        COALESCED_LANDS.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Some(buffer) = back.buffer.as_ref() else {
        return;
    };
    let (at, end) = back.range();
    let size = end - at;
    let data = buffer.data();
    let capacity = buffer.capacity() as usize;
    let compare = same();
    let overwrite = !compare && skip_old_pixels() && full_overwrite(&back.layout, back.footprints.subresources.len(), size);
    // Zero-scratch fast path for tightly packed linear 2D full overwrites.
    let direct_linear = overwrite
        && back.layout.desc.swizzle == victory_formats::texture::Swizzle::LINEAR
        && back.footprints.subresources.len() == 1
        && back.layout.mips.first().is_some_and(|mip| {
            let (footprint, rows) = &back.footprints.subresources[0];
            let f = footprint.Footprint;
            let row_bytes = (mip.width as usize).saturating_mul(back.layout.desc.element_bytes as usize);
            let pitch = f.RowPitch as usize;
            let offset = footprint.Offset as usize;
            pitch == row_bytes
                && *rows == mip.height
                && f.Depth == 1
                && pitch.saturating_mul(*rows as usize) == size
                && offset.saturating_add(size) <= capacity
        });
    let landed = if overwrite && !direct_linear {
        // Tile into thread-local scratch outside `TICKETS.lock()` to avoid stalling
        // concurrent ticket invalidations and registrations during CPU swizzling.
        with_tiled_scratch(size, |tiled| {
            if !tile_subresources(back, data, capacity, tiled) {
                return false;
            }
            // Only the texture's own range: with `VICTORY_RANGE_LOCK=1` the title's
            // mapping calls elsewhere no longer hold up landing readbacks here.
            let _mapping = crate::watch::title_memory_reading_of(at, size);
            let _ticket_guard = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
            if !back.ticket.valid.load(Ordering::Acquire) {
                let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
                if skipped.is_power_of_two() {
                    tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
                }
                return false;
            }
            let saved = if let Some(saved) = probe_readable_pages(at, size) {
                saved
            } else if size > 0 {
                // Fallback page readability check when safecopy is off or soft views exist.
                let mut probe = vec![0u8; size];
                if !crate::host::read_into(at as *const u8, &mut probe) {
                    return false;
                }
                0
            } else {
                0
            };
            if size > 0 {
                crate::host::copy_mapped(at as *mut u8, tiled.as_ptr(), size, true);
            }
            if saved != 0 {
                OLD_BYTES_SAVED.fetch_add(saved as u64, Ordering::Relaxed);
            }
            PUT.fetch_add(size as u64, Ordering::Relaxed);
            true
        })
    } else {
        // Only the texture's own range (`VICTORY_RANGE_LOCK=1`).
        let _mapping = crate::watch::title_memory_reading_of(at, size);
        let _ticket_guard = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
        if !back.ticket.valid.load(Ordering::Acquire) {
            let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
            if skipped.is_power_of_two() {
                tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
            }
            return;
        }
        if direct_linear {
            if let Some(saved) = probe_readable_pages(at, size) {
                let offset = back.footprints.subresources[0].0.Offset as usize;
                // SAFETY: `offset + size <= capacity` checked above; persistently mapped readback buffer.
                crate::host::copy_mapped(at as *mut u8, unsafe { data.add(offset) }, size, true);
                if saved != 0 {
                    OLD_BYTES_SAVED.fetch_add(saved as u64, Ordering::Relaxed);
                }
                PUT.fetch_add(size as u64, Ordering::Relaxed);
                true
            } else {
                false
            }
        } else {
            with_tiled_scratch(size, |tiled| {
                // Keep bytes outside the copied subresource or needed for comparison.
                let Some(saved) = read_previous(at, tiled, overwrite) else { return false };
                let range = if compare {
                    with_scratch(&TILED_PREV, size, |prev| {
                        prev.copy_from_slice(tiled);
                        if !tile_subresources(back, data, capacity, tiled) {
                            return None;
                        }
                        let (from, to) = diff_bytes_range(tiled, prev);
                        if to > from {
                            if crate::safecopy::on() {
                                let len = to - from;
                                let _reading = crate::watch::title_memory_reading_of(at + from, len);
                                crate::watch::landing(at + from, len);
                                // SAFETY: `prev[from..to]` and `tiled[from..to]` have identical length;
                                // `put_changed` stores only changed dwords and catches faults safely.
                                let ok = unsafe {
                                    crate::safecopy::put_changed(
                                        (at + from) as *mut u8,
                                        &prev[from..to],
                                        &tiled[from..to],
                                    )
                                };
                                if !ok {
                                    crate::host::copy_mapped(
                                        (at + from) as *mut u8,
                                        tiled[from..].as_ptr(),
                                        len,
                                        true,
                                    );
                                }
                            } else {
                                crate::host::copy_mapped(
                                    (at + from) as *mut u8,
                                    tiled[from..].as_ptr(),
                                    to - from,
                                    true,
                                );
                            }
                        }
                        Some((from, to))
                    })
                } else if tile_subresources(back, data, capacity, tiled) {
                    if size > 0 {
                        crate::host::copy_mapped(at as *mut u8, tiled.as_ptr(), size, true);
                    }
                    Some((0, size))
                } else {
                    None
                };
                let Some((from, to)) = range else {
                    return false;
                };
                if saved != 0 {
                    OLD_BYTES_SAVED.fetch_add(saved as u64, Ordering::Relaxed);
                }
                PUT.fetch_add((to - from) as u64, Ordering::Relaxed);
                if to == from {
                    SAME.fetch_add(1, Ordering::Relaxed);
                }
                true
            })
        }
    };
    if !landed {
        return;
    }
    if back.pacer_id != 0 {
        PACER.lock().unwrap_or_else(|e| e.into_inner()).mark_landed(back.pacer_id);
    }
    let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if copied == 1 || copied.is_multiple_of(128) {
        if compare {
            let (put, unchanged) = (PUT.load(Ordering::Relaxed), SAME.load(Ordering::Relaxed));
            tracing::info!(copied, bytes = size, unchanged, put_mb = put as f64 / 1e6, "texture readback landed (VICTORY_TEXBACK_SAME=1)");
        } else if skip_old_pixels() {
            let old_bytes_saved = OLD_BYTES_SAVED.load(Ordering::Relaxed);
            tracing::info!(copied, bytes = size, old_bytes_saved, "texture readback landed");
        } else {
            tracing::info!(copied, bytes = size, "texture readback landed");
        }
    }
}

/// Bytes put into title memory, and landings that put none.
static PUT: AtomicU64 = AtomicU64::new(0);
static SAME: AtomicU64 = AtomicU64::new(0);

/// Whether a landing puts only the bytes that differ from title memory
/// (`VICTORY_TEXBACK_SAME=1`; off by default). Each landing is tiled and
/// written before the title is told its submission ran.
fn same() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_TEXBACK_SAME"))
}


#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Interface;

    /// Serializes tests that toggle `TEST_POOL_OVERRIDE` or inspect `READBACK_POOL`.
    static POOL_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct PoolModeGuard(u8);

    impl PoolModeGuard {
        fn set(pooled: bool) -> Self {
            let prev = TEST_POOL_OVERRIDE.swap(if pooled { 2 } else { 1 }, Ordering::SeqCst);
            Self(prev)
        }
    }

    impl Drop for PoolModeGuard {
        fn drop(&mut self) {
            TEST_POOL_OVERRIDE.store(self.0, Ordering::SeqCst);
        }
    }

    fn adapter_label(host: &crate::host::Host) -> String {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
        // SAFETY: queries the DXGI adapter matching `host.device`'s LUID.
        unsafe {
            let luid = host.device.GetAdapterLuid();
            let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0)) else {
                return "unknown D3D12 adapter".into();
            };
            let Ok(adapter) = factory.EnumAdapterByLuid::<IDXGIAdapter1>(luid) else {
                return "unknown D3D12 adapter".into();
            };
            let Ok(desc) = adapter.GetDesc1() else {
                return "unknown D3D12 adapter".into();
            };
            let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            String::from_utf16_lossy(&desc.Description[..end])
        }
    }

    #[test]
    fn only_readbacks_for_changed_allocations_are_invalidated() {
        let first = track(91, 0x1000, 0x2000);
        let next = track(92, 0x2000, 0x3000);
        let far = track(93, 0x4000, 0x5000);

        remapped(0x0f00, 0x200);
        assert!(!first.valid.load(Ordering::Acquire));
        assert!(next.valid.load(Ordering::Acquire));
        replaced(0x2000);
        assert!(!next.valid.load(Ordering::Acquire));
        assert!(far.valid.load(Ordering::Acquire));

        released(93);
        assert!(!far.valid.load(Ordering::Acquire));
        assert!(track(94, 0x2000, 0x3000).valid.load(Ordering::Acquire));
    }

    #[test]
    fn a_complete_readback_probes_each_native_page_and_refuses_holes() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };

        if !crate::safecopy::on() { return; }
        let _mapping = crate::watch::title_memory_reading();
        // SAFETY: private reservation used only by this test.
        let memory = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE_BYTES, MEM_RESERVE, PAGE_NOACCESS) }.cast::<u8>();
        assert!(!memory.is_null());
        // SAFETY: commit the first two pages of our reservation, leaving the third unmapped.
        assert_eq!(unsafe { VirtualAlloc(memory.cast(), 2 * PAGE_BYTES, MEM_COMMIT, PAGE_READWRITE) }, memory.cast());
        // SAFETY: the two committed pages are live and exclusively owned.
        unsafe { memory.write_bytes(0x6a, 2 * PAGE_BYTES) };

        let mut scratch = vec![0x91; PAGE_BYTES];
        let at = memory as usize + 17;
        assert_eq!(read_previous(at, &mut scratch, true), Some(PAGE_BYTES - 2));
        assert!(scratch.iter().all(|&byte| byte == 0x91));
        assert_eq!(read_previous(at, &mut scratch, false), Some(0));
        assert!(scratch.iter().all(|&byte| byte == 0x6a));
        assert_eq!(read_previous(at + PAGE_BYTES, &mut scratch, true), None);
        // SAFETY: this is the test's private reservation.
        assert_ne!(unsafe { VirtualFree(memory.cast(), 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn padded_or_multiple_subresources_keep_old_bytes() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};

        let desc = Desc {
            dimension: Dimension::Tex2d, width: 256, height: 256,
            depth: 1, mips: 1, element_bytes: 4, block: 1, samples: 1, swizzle: Swizzle::SW_4KB_S,
            pitch_override: 0,
        };
        let full = Layout::new(&desc).unwrap();
        let padded = Layout::new(&Desc { width: 255, ..desc }).unwrap();
        assert!(full_overwrite(&full, 1, full.size as usize));
        assert!(!full_overwrite(&full, 2, full.size as usize));
        assert!(!full_overwrite(&full, 1, full.size as usize + 1));
        assert!(!full_overwrite(&padded, 1, padded.size as usize));
    }

    #[test]
    fn bucket_sizing_caps_and_tiled_scratch_bound_hold() {
        assert_eq!(bucket_capacity(0), Some(4096));
        assert_eq!(bucket_capacity(80), Some(4096));
        assert_eq!(bucket_capacity(4096), Some(4096));
        assert_eq!(bucket_capacity(4097), Some(8192));
        assert_eq!(bucket_capacity(512 << 10), Some(512 << 10));
        assert_eq!(bucket_capacity((512 << 10) + 256), Some(1 << 20));

        assert_eq!(pool_cap(true, false, false), 64 << 20);
        assert_eq!(pool_cap(true, false, true), 32 << 20);
        assert_eq!(pool_cap(true, true, false), 0);
        assert_eq!(pool_cap(false, false, false), 0);

        // Scratch <= 4 MiB stays retained across calls; > 4 MiB is released immediately after use.
        with_tiled_scratch(512 << 10, |s| assert_eq!(s.len(), 512 << 10));
        TILED.with(|c| assert!(c.borrow().capacity() >= 512 << 10 && c.borrow().capacity() <= TILED_CAP_MOST));
        with_tiled_scratch(TILED_CAP_MOST + 4096, |s| assert_eq!(s.len(), TILED_CAP_MOST + 4096));
        TILED.with(|c| assert_eq!(c.borrow().capacity(), 0, "oversized tiling scratch must not stay pinned"));
    }

    #[test]
    fn recycle_reuses_immediately_while_drop_retires_and_footprints_cache() {
        let _serial = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        let _mode = PoolModeGuard::set(true);
        trim_read_backs();

        let rb = host.read_back(80).expect("4 KiB bucket read-back");
        assert_eq!(rb.capacity(), 4096);
        let ptr1 = rb.resource().as_raw();
        let map1 = rb.data();
        rb.recycle();

        let rb2 = host.read_back(2048).expect("reused 4 KiB bucket read-back");
        if !crate::residency::pressured() {
            assert_eq!(rb2.resource().as_raw(), ptr1, "recycle() must return straight to the pool");
            assert_eq!(rb2.data(), map1, "persistent mapping must be preserved across pool reuse");
        }

        // Dropping without `recycle()` routes through `host::retire` rather than immediately
        // re-entering the pool while `bury_lag` holds retired GPU objects.
        drop(rb2);
        let pooled_now = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).bytes;
        if std::env::var("VICTORY_BURY_LAG").ok().and_then(|v| v.parse::<u64>().ok()) != Some(0) {
            assert_eq!(pooled_now, 0, "unrecycled Drop must retire rather than race in-flight GPU work");
        }

        // `footprints_of` returns the exact same `Arc<Footprints>` on subsequent calls.
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32_FLOAT,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let fp1 = footprints_of(&host.device, &desc).expect("footprints 1");
        let fp2 = footprints_of(&host.device, &desc).expect("footprints 2");
        assert!(Arc::ptr_eq(&fp1, &fp2), "GetCopyableFootprints must hit the cache after first sight");
        assert_eq!(fp1.total, 512 << 10);
        trim_read_backs();
    }

    /// End-to-end GPU verification and 50-iteration A/B benchmark (`VICTORY_READBACK_POOL=0`
    /// vs `VICTORY_READBACK_POOL=1`) for both `texback` (`256x256` `R32G32_FLOAT` 512 KiB
    /// ocean displacement texture) and `read_backs` (`5x1` `R32G32B32A32_FLOAT` exposure
    /// metering rows).
    #[test]
    fn gpu_texback_and_read_backs_bit_exact_and_pool_benchmark() {
        use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
        };
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};

        let _serial = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        let adapter = adapter_label(host);

        // 1. Create 256x256 R32G32_FLOAT (512 KiB) displacement texture + 5x2 R32G32B32A32_FLOAT exposure texture on GPU.
        const W: u32 = 256;
        const H: u32 = 256;
        const DISP_PITCH: usize = (W as usize) * 8; // 2048 bytes/row (256-aligned)
        const DISP_BYTES: usize = DISP_PITCH * (H as usize); // 512 KiB
        const EXP_W: u32 = 5;
        const EXP_ROWS: usize = 2;
        const EXP_ROW_BYTES: usize = (EXP_W as usize) * 16; // 80 bytes/row
        const EXP_SRC_PITCH: usize = 256;
        const EXP_DST_PITCH: usize = 128;

        let default_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let make_tex = |width: u64, height: u32, format| -> ID3D12Resource {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: width,
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                ..Default::default()
            };
            let mut tex: Option<ID3D12Resource> = None;
            // SAFETY: committed GPU texture creation for test.
            unsafe {
                host.device
                    .CreateCommittedResource(&default_heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut tex)
                    .expect("test GPU texture");
            }
            tex.unwrap()
        };
        let disp_tex = make_tex(u64::from(W), H, DXGI_FORMAT_R32G32_FLOAT);
        let exp_tex = make_tex(u64::from(EXP_W), EXP_ROWS as u32, DXGI_FORMAT_R32G32B32A32_FLOAT);

        // Deterministic f32x2 displacement field + exposure metering floats.
        let mut expected_disp = vec![0u8; DISP_BYTES];
        for y in 0..H as usize {
            for x in 0..W as usize {
                let u = ((x as f32) * 0.125 - 16.0) + (y as f32) * 0.03125;
                let v = ((y as f32) * -0.25 + 8.5) - (x as f32) * 0.015625;
                let off = y * DISP_PITCH + x * 8;
                expected_disp[off..off + 4].copy_from_slice(&u.to_le_bytes());
                expected_disp[off + 4..off + 8].copy_from_slice(&v.to_le_bytes());
            }
        }
        let mut expected_exp = vec![0u8; EXP_SRC_PITCH * EXP_ROWS];
        for r in 0..EXP_ROWS {
            for c in 0..(EXP_ROW_BYTES / 4) {
                let val = (r as f32) * 10.0 + (c as f32) * 0.5 + 1.25;
                let off = r * EXP_SRC_PITCH + c * 4;
                expected_exp[off..off + 4].copy_from_slice(&val.to_le_bytes());
            }
        }

        // Upload both textures on the GPU and transition to COPY_SOURCE.
        {
            let init_list = host.new_list().expect("init list");
            let (up_disp, up_disp_ptr) = host.upload_buffer(DISP_BYTES as u64).expect("disp upload");
            let (up_exp, up_exp_ptr) = host.upload_buffer((EXP_SRC_PITCH * EXP_ROWS) as u64).expect("exp upload");
            // SAFETY: mapped upload buffers sized to exact slices; open command list.
            unsafe {
                std::ptr::copy_nonoverlapping(expected_disp.as_ptr(), up_disp_ptr, DISP_BYTES);
                std::ptr::copy_nonoverlapping(expected_exp.as_ptr(), up_exp_ptr, EXP_SRC_PITCH * EXP_ROWS);
                let disp_src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&up_disp),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R32G32_FLOAT,
                                Width: W,
                                Height: H,
                                Depth: 1,
                                RowPitch: DISP_PITCH as u32,
                            },
                        },
                    },
                };
                let disp_dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&disp_tex),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                init_list.list.CopyTextureRegion(&disp_dst, 0, 0, 0, &disp_src, None);

                let exp_src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&up_exp),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                                Width: EXP_W,
                                Height: EXP_ROWS as u32,
                                Depth: 1,
                                RowPitch: EXP_SRC_PITCH as u32,
                            },
                        },
                    },
                };
                let exp_dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&exp_tex),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                init_list.list.CopyTextureRegion(&exp_dst, 0, 0, 0, &exp_src, None);

                let barriers = [
                    crate::host::transition(&disp_tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    crate::host::transition(&exp_tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE),
                ];
                init_list.list.ResourceBarrier(&barriers);
            }
            init_list.close();
            host.execute(&[&init_list]);
            init_list.reset();
        }

        let console_tex = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: W,
            height: H,
            depth_or_array: 1,
            mips: 1,
            format: DXGI_FORMAT_R32G32_FLOAT.0 as u32,
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        })
        .expect("console SW_4KB_S layout for 256x256 R32G32_FLOAT");
        let layout = console_tex.planes[0].layout.clone();
        let tiled_size = console_tex.size as usize;
        assert_eq!(tiled_size, DISP_BYTES);

        let exp_title_size = EXP_DST_PITCH * EXP_ROWS;
        let alloc_bytes = tiled_size + 4096 + exp_title_size;
        // SAFETY: committed readable/writable title memory for the duration of the test.
        let title_mem = unsafe { VirtualAlloc(std::ptr::null(), alloc_bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        assert!(!title_mem.is_null());

        const ITERS: usize = 50;
        let run_mode = |pooled: bool| -> (Vec<f64>, Vec<f64>, u64, u64) {
            let _guard = PoolModeGuard::set(pooled);
            trim_read_backs();
            let list = host.new_list().expect("bench list");
            let disp_at = title_mem as usize;
            let disp_end = disp_at + tiled_size;
            // SAFETY: within `alloc_bytes`.
            let exp_dst = unsafe { title_mem.add(tiled_size + 4096) };

            let record_once = |host_list: &crate::host::HostList| {
                let ticket = track(0xdead_beef, disp_at, disp_end);
                let back = record_texture(host, &host_list.list, &disp_tex, layout.clone(), ticket).expect("texback record");
                host_list.defer_texture_back(back);

                let exp_rb = host.read_back((EXP_SRC_PITCH * EXP_ROWS) as u64).expect("exp read_back");
                // SAFETY: open command list; `exp_tex` is in COPY_SOURCE and `exp_rb` in COPY_DEST.
                unsafe {
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(exp_rb.resource()),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                                    Width: EXP_W,
                                    Height: EXP_ROWS as u32,
                                    Depth: 1,
                                    RowPitch: EXP_SRC_PITCH as u32,
                                },
                            },
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&exp_tex),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    host_list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                }
                host_list.defer_read_back(exp_rb, exp_dst, crate::resource::ReadbackRows {
                    row: EXP_ROW_BYTES, rows: EXP_ROWS, depth: 1, pitch: EXP_DST_PITCH, slice_pitch: EXP_ROWS * EXP_DST_PITCH,
                });
            };

            // Warmup 3 iterations so steady-state pool/driver state is measured cleanly.
            for _ in 0..3 {
                record_once(&list);
                list.close();
                host.execute(&[&list]);
                list.reset();
            }

            let hits_before = POOL_HITS.load(Ordering::Relaxed);
            let made_before = POOL_MADE.load(Ordering::Relaxed);
            let old_bytes_before = OLD_BYTES_SAVED.load(Ordering::Relaxed);
            let mut total_samples_us = Vec::with_capacity(ITERS);
            let mut cpu_samples_us = Vec::with_capacity(ITERS);

            for iter in 0..ITERS {
                if iter == ITERS - 1 {
                    // Poison title memory before the final iteration to prove bit-exact overwrite.
                    // SAFETY: within `alloc_bytes`.
                    unsafe {
                        title_mem.write_bytes(0xcd, tiled_size);
                        exp_dst.write_bytes(0xfe, exp_title_size);
                    }
                }
                let t0 = std::time::Instant::now();
                record_once(&list);
                list.close();
                let t_rec = t0.elapsed();

                host.execute(&[&list]);

                let t_rst0 = std::time::Instant::now();
                list.reset();
                let t_rst = t_rst0.elapsed();

                total_samples_us.push(t0.elapsed().as_secs_f64() * 1e6);
                cpu_samples_us.push((t_rec + t_rst).as_secs_f64() * 1e6);
            }
            let hits = POOL_HITS.load(Ordering::Relaxed) - hits_before;
            let made = POOL_MADE.load(Ordering::Relaxed) - made_before;
            if skip_old_pixels() {
                let saved = OLD_BYTES_SAVED.load(Ordering::Relaxed) - old_bytes_before;
                println!("Old title bytes skipped over {ITERS} texture readbacks (pooled={pooled}): {saved}");
            }

            // Bit-exact verification of tiled 256x256 R32G32_FLOAT displacement map in title memory.
            // SAFETY: `tiled_size` bytes at `title_mem` were written by `texback::land`.
            let landed_tiled = unsafe { std::slice::from_raw_parts(title_mem, tiled_size) };
            let mut detiled = vec![0u8; DISP_BYTES];
            layout.detile(landed_tiled, 0, 0, &mut detiled, DISP_PITCH, DISP_BYTES).expect("detile landed output");
            assert_eq!(detiled, expected_disp, "bit-exact 256x256 R32G32_FLOAT texback mismatch (pooled={pooled})");

            // Bit-exact verification of pitched `read_backs` rows + untouched padding between rows.
            // SAFETY: `exp_title_size` bytes at `exp_dst`.
            let landed_exp = unsafe { std::slice::from_raw_parts(exp_dst, exp_title_size) };
            for r in 0..EXP_ROWS {
                let row_slice = &landed_exp[r * EXP_DST_PITCH..r * EXP_DST_PITCH + EXP_ROW_BYTES];
                assert_eq!(row_slice, &expected_exp[r * EXP_SRC_PITCH..r * EXP_SRC_PITCH + EXP_ROW_BYTES]);
                assert!(
                    landed_exp[r * EXP_DST_PITCH + EXP_ROW_BYTES..(r + 1) * EXP_DST_PITCH].iter().all(|&b| b == 0xfe),
                    "inter-row title padding must remain untouched"
                );
            }

            (total_samples_us, cpu_samples_us, hits, made)
        };

        let (mut unpooled_total, mut unpooled_cpu, unpooled_hits, unpooled_made) = run_mode(false);
        let (mut pooled_total, mut pooled_cpu, pooled_hits, pooled_made) = run_mode(true);
        trim_read_backs();

        // SAFETY: freeing test VirtualAlloc block after GPU & CPU work has settled.
        unsafe {
            assert_ne!(VirtualFree(title_mem.cast(), 0, MEM_RELEASE), 0);
        }

        assert_eq!((unpooled_hits, unpooled_made), (0, (ITERS * 2) as u64));
        if !crate::residency::pressured() {
            assert_eq!((pooled_hits, pooled_made), ((ITERS * 2) as u64, 0));
        }

        unpooled_total.sort_by(f64::total_cmp);
        pooled_total.sort_by(f64::total_cmp);
        unpooled_cpu.sort_by(f64::total_cmp);
        pooled_cpu.sort_by(f64::total_cmp);

        let sum_ms = |v: &[f64]| v.iter().sum::<f64>() / 1e3;
        let med_us = |v: &[f64]| v[v.len() / 2];
        let p95_us = |v: &[f64]| v[(v.len() * 95) / 100];

        println!(
            "[{adapter}] {ITERS} iterations (256x256 R32G32_FLOAT 512 KiB texback + 5x2 RGBA32F read_backs):\n  \
             VICTORY_READBACK_POOL=0: total {:.2} ms (median {:.1} us, p95 {:.1} us) | record+reset CPU total {:.2} ms (median {:.1} us)\n  \
             VICTORY_READBACK_POOL=1: total {:.2} ms (median {:.1} us, p95 {:.1} us) | record+reset CPU total {:.2} ms (median {:.1} us)\n  \
             Speedup: {:.2}x end-to-end ({:.2}x median), {:.2}x record+reset CPU ({:.2}x median)",
            sum_ms(&unpooled_total),
            med_us(&unpooled_total),
            p95_us(&unpooled_total),
            sum_ms(&unpooled_cpu),
            med_us(&unpooled_cpu),
            sum_ms(&pooled_total),
            med_us(&pooled_total),
            p95_us(&pooled_total),
            sum_ms(&pooled_cpu),
            med_us(&pooled_cpu),
            sum_ms(&unpooled_total) / sum_ms(&pooled_total),
            med_us(&unpooled_total) / med_us(&pooled_total),
            sum_ms(&unpooled_cpu) / sum_ms(&pooled_cpu),
            med_us(&unpooled_cpu) / med_us(&pooled_cpu),
        );
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn diff_bytes_range_matches_bytewise_across_sizes_and_offsets() {
        let reference = |a: &[u8], b: &[u8]| -> (usize, usize) {
            match a.iter().zip(b).position(|(x, y)| x != y) {
                Some(first) => (first, a.len() - a.iter().zip(b).rev().position(|(x, y)| x != y).unwrap_or(0)),
                None => (0, 0),
            }
        };
        for len in [0usize, 1, 7, 8, 31, 32, 33, 64, 127, 128, 4096] {
            let a: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(29) ^ 0xa5) as u8).collect();
            let mut b = a.clone();
            assert_eq!(diff_bytes_range(&a, &b), (0, 0));
            if len == 0 {
                continue;
            }
            for &(lo, hi) in &[(0, 0), (len / 2, len / 2), (len - 1, len - 1), (0, len - 1), (len / 4, (len * 3) / 4)] {
                b[lo] ^= 0x55;
                b[hi] ^= 0xaa;
                assert_eq!(diff_bytes_range(&a, &b), reference(&a, &b), "len={len} lo={lo} hi={hi}");
                b[lo] = a[lo];
                b[hi] = a[hi];
            }
        }
    }

    #[test]
    fn bucket_index_and_ticket_pruning_behave_cleanly() {
        assert_eq!(bucket_index(0), None);
        assert_eq!(bucket_index(2048), None);
        assert_eq!(bucket_index(4095), None);
        assert_eq!(bucket_index(4096), Some(0));
        assert_eq!(bucket_index(8192), Some(1));
        assert_eq!(bucket_index(4097), None);
        assert_eq!(bucket_index(512 << 10), Some(7));
        assert_eq!(bucket_index(64 << 20), Some(14));

        // Verify invalidated tickets are immediately pruned and TRACKING resets when none remain.
        let t = track(0x1234_5678, 0x9000_0000, 0x9001_0000);
        assert!(t.valid.load(Ordering::Acquire));
        released(0x1234_5678);
        assert!(!t.valid.load(Ordering::Acquire));
        let still_present = TICKETS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .any(|cand| cand.owner == 0x1234_5678);
        assert!(!still_present, "invalidated ticket should be pruned immediately");
    }

    #[test]
    fn pacer_coalesces_duplicate_and_covered_pending_readbacks() {
        let mut pacer = ReadbackPacer::new();
        let (max_b, max_ops) = frame_budget_for(None, false, false);

        // First readback for [0x1000, 0x3000) in frame 10 is admitted.
        let Admit::Allow(id1) = pacer.admit(1, 0x1000, 0x3000, 512 << 10, 10, false, max_b, max_ops) else {
            panic!("first readback must be admitted");
        };
        // Exact duplicate in the same frame is coalesced.
        assert_eq!(
            pacer.admit(1, 0x1000, 0x3000, 512 << 10, 10, false, max_b, max_ops),
            Admit::Coalesced
        );
        // Sub-range covered by the pending readback in the same frame is also coalesced.
        assert_eq!(
            pacer.admit(2, 0x1400, 0x2000, 256 << 10, 10, false, max_b, max_ops),
            Admit::Coalesced
        );
        // Urgent CPU-sync readback bypasses coalescing and supersedes the older pending entry.
        let Admit::Allow(id2) = pacer.admit(1, 0x1000, 0x3000, 512 << 10, 10, true, max_b, max_ops) else {
            panic!("urgent readback must bypass coalescing");
        };
        assert_ne!(id1, id2);

        // If the newer urgent readback lands first, the superseded older one is skipped on land.
        assert!(pacer.should_land(id2, false));
        pacer.mark_landed(id2);
        assert!(!pacer.should_land(id1, false), "superseded older readback must not overwrite newer landed pixels");
        pacer.finish(id1);
        pacer.finish(id2);

        // Once finished/invalidated, a new readback for the same range is admitted again.
        assert!(matches!(
            pacer.admit(1, 0x1000, 0x3000, 512 << 10, 10, false, max_b, max_ops),
            Admit::Allow(_)
        ));
    }

    #[test]
    fn pacer_enforces_frame_budget_preserves_urgent_and_fairly_admits_deferred() {
        let mut pacer = ReadbackPacer::new();
        let (max_b, max_ops) = frame_budget_for(None, true, false);
        assert_eq!((max_b, max_ops), (FRAME_BUDGET_BYTES_PRESSURED, FRAME_BUDGET_OPS_PRESSURED));

        // Admit up to the 2 MiB pressured budget (4 x 512 KiB).
        for i in 0..4usize {
            let base = 0x10000 + i * 0x1000;
            assert!(matches!(
                pacer.admit(i + 1, base, base + 0x1000, 512 << 10, 20, false, max_b, max_ops),
                Admit::Allow(_)
            ));
        }
        // 5th non-urgent readback in the same frame is paced.
        assert_eq!(
            pacer.admit(99, 0x90000, 0x91000, 512 << 10, 20, false, max_b, max_ops),
            Admit::Paced
        );
        // Urgent readback still bypasses the frame budget when CPU forces a sync.
        assert!(matches!(
            pacer.admit(100, 0xa0000, 0xa1000, 512 << 10, 20, true, max_b, max_ops),
            Admit::Allow(_)
        ));

        // On the next frame, budget resets and the previously deferred range is admitted even after filling budget.
        for i in 0..4usize {
            let base = 0x20000 + i * 0x1000;
            assert!(matches!(
                pacer.admit(i + 10, base, base + 0x1000, 512 << 10, 21, false, max_b, max_ops),
                Admit::Allow(_)
            ));
        }
        assert!(
            matches!(
                pacer.admit(99, 0x90000, 0x91000, 512 << 10, 21, false, max_b, max_ops),
                Admit::Allow(_)
            ),
            "previously paced range must be admitted on the next frame without starvation"
        );
    }

    #[test]
    fn frame_budget_tightens_under_pressure_and_honors_override() {
        assert_eq!(frame_budget_for(None, false, false), (FRAME_BUDGET_BYTES, FRAME_BUDGET_OPS));
        assert_eq!(frame_budget_for(None, true, false), (FRAME_BUDGET_BYTES_PRESSURED, FRAME_BUDGET_OPS_PRESSURED));
        assert_eq!(frame_budget_for(None, true, true), (FRAME_BUDGET_BYTES_CRITICAL, FRAME_BUDGET_OPS_CRITICAL));
        assert_eq!(frame_budget_for(Some(0), true, true), (0, 0));
        assert_eq!(frame_budget_for(Some(8), false, false), (8 << 20, FRAME_BUDGET_OPS));
        assert_eq!(frame_budget_for(Some(8), true, false), (4 << 20, FRAME_BUDGET_OPS_PRESSURED));
        assert_eq!(frame_budget_for(Some(8), true, true), (2 << 20, FRAME_BUDGET_OPS_CRITICAL));
    }

    /// A 3D texture's `DepthOrArraySize` is its depth and a 2D texture's is its
    /// array size, so the same five fields describe both a 64x64x64 volume and
    /// a 64-layer 64x64 array. Both dimension and sample count belong in the
    /// footprint cache key. Needs no adapter.
    #[test]
    fn the_footprint_cache_tells_apart_textures_that_differ_in_dimension() {
        use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_FLOAT, DXGI_SAMPLE_DESC};

        let array = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 64,
            MipLevels: 1,
            Format: DXGI_FORMAT_R32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let volume = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D, ..array };

        assert_eq!(subresource_count(&volume), 1, "a 3D texture has one subresource per mip");
        assert_eq!(subresource_count(&array), 64, "a 64-layer array has one subresource per layer per mip");
        assert_ne!(
            footprint_key(&volume),
            footprint_key(&array),
            "a 64x64x64 volume and a 64-layer 64x64 array do not have the same footprints"
        );

        let multisampled = D3D12_RESOURCE_DESC {
            SampleDesc: DXGI_SAMPLE_DESC { Count: 4, Quality: 0 },
            ..array
        };
        assert_ne!(footprint_key(&array), footprint_key(&multisampled), "the sample count changes the footprints");
    }
}
