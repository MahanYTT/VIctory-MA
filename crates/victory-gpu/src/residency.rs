//! Asynchronous paging for committed, read-only textures.
//! Adapted from iPixzl/victory, a0267cf.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

// Committed read-only textures can be created before paging completes.
// Submitted lists wait on the GPU. A descriptor rewritten in place may
// already be visible to an earlier list, so its writer waits on the CPU.
// Placed resources stay under their heap's existing residency policy.

struct PagingFence {
    fence: ID3D12Fence,
    value: u64,
}

/// Keep the resource alive until its fence signals. Record a wait only
/// once per queue, even across concurrent command list submissions.
struct Pending {
    resource: ID3D12Resource,
    fence: ID3D12Fence,
    value: u64,
    waited: smallvec::SmallVec<[usize; 4]>,
}

struct Paging {
    /// Fences whose last signal came, for the next enqueue (one fence per
    /// enqueue in flight: the paging queue need not signal them in order).
    free: Vec<PagingFence>,
    pending: Vec<Pending>,
    /// O(1) pointer index from `resource.as_raw() as usize` -> index in `pending`.
    by_resource: Option<crate::host::FastMap<usize, usize>>,
}

// VIctory-MA owns one device for the lifetime of the process.
static DEVICE: OnceLock<Option<ID3D12Device3>> = OnceLock::new();
static PAGING: Mutex<Paging> = Mutex::new(Paging {
    free: Vec::new(),
    pending: Vec::new(),
    by_resource: None,
});

/// Entries in [`Paging::pending`]: 0 lets [`gate`] and [`settle`] go by
/// without the lock.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// Per-pointer-bucket reference counts for pending resources so [`settle`]
/// skips `PAGING.lock()` on the ~99.9% of view writes whose resource is
/// already resident even during active streaming bursts. 4096 buckets keeps
/// burst collision rate low (11.5% at N=500 vs 85.9% at 256 buckets).
const PENDING_BUCKETS: usize = 4096;

#[repr(align(64))]
struct PaddedRef(AtomicU32);

/// Cache-line padded bucket counts (256 KiB total) so concurrent streaming
/// `enqueue`/`remove_pending` updates do not false-share lines with `settle`.
static PENDING_REFS: [PaddedRef; PENDING_BUCKETS] =
    [const { PaddedRef(AtomicU32::new(0)) }; PENDING_BUCKETS];

/// Per-queue gate locks serialize concurrent `queue.Wait()` submissions for
/// the same command queue outside `PAGING`, preventing duplicate WDDM sync
/// packets during burst streaming. Lock order: `GATE_LOCKS[shard] -> PAGING`.
const GATE_SHARDS: usize = 8;
static GATE_LOCKS: [Mutex<()>; GATE_SHARDS] = [const { Mutex::new(()) }; GATE_SHARDS];

#[inline]
fn gate_shard(queue_key: usize) -> usize {
    (queue_key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 61) & (GATE_SHARDS - 1)
}

#[inline]
fn pending_bucket(raw: usize) -> usize {
    (raw.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) & (PENDING_BUCKETS - 1)
}

fn remove_pending(p: &mut Paging, idx: usize) -> Pending {
    let done = p.pending.swap_remove(idx);
    let done_key = done.resource.as_raw() as usize;
    if let Some(map) = p.by_resource.as_mut() {
        if map.get(&done_key).copied() == Some(idx) {
            map.remove(&done_key);
        }
        if idx < p.pending.len() {
            let moved_key = p.pending[idx].resource.as_raw() as usize;
            map.insert(moved_key, idx);
        }
    }
    PENDING_REFS[pending_bucket(done_key)].0.fetch_sub(1, Ordering::Release);
    done
}

/// Textures made resident asynchronously, enqueues refused, CPU waits in
/// [`settle`], queue waits put by [`gate`].
static ASYNC_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A resource created with CREATE_NOT_RESIDENT must be enqueued before
/// publication. Older drivers keep the resident creation path.
pub(crate) fn texture_heap_flag(device: &ID3D12Device) -> D3D12_HEAP_FLAGS {
    let paging = DEVICE.get_or_init(|| {
        if !crate::perf_flags::async_resident() {
            return None;
        }
        device
            .cast::<ID3D12Device3>()
            .map_err(|err| {
                tracing::info!(%err, "ID3D12Device3 unavailable, using synchronous texture residency");
            })
            .ok()
    });
    if paging.is_some() {
        D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT
    } else {
        D3D12_HEAP_FLAG_NONE
    }
}

/// Hands `resource`, created not resident ([`texture_heap_flag`]), to the
/// paging queue. `false` where that was refused: the caller lets it go and
/// creates it resident, as before.
pub(crate) fn enqueue(device: &ID3D12Device, resource: &ID3D12Resource) -> bool {
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        return false;
    };
    let Some(Some(paging_device)) = DEVICE.get() else {
        return false;
    };
    // Creation and enqueue can enter the driver. Keep them out of the lock
    // used by queue submission. Reclaim completed fences before allocating a new one.
    let mut retired: smallvec::SmallVec<[ID3D12Resource; 8]> = smallvec::SmallVec::new();
    let free = {
        let mut p = paging();
        if p.free.is_empty() && !p.pending.is_empty() {
            prune(&mut p, &mut retired);
        }
        p.free.pop()
    };
    drop(retired);
    let mut f = match free {
        Some(f) => f,
        // SAFETY: a plain creation.
        None => match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => PagingFence { fence, value: 0 },
            Err(_) => {
                ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        },
    };
    let value = f.value + 1;
    // SAFETY: a live pageable of the device and a fence of ours, used by
    // this enqueue alone; the paging queue signals `value` once it is resident.
    let asked = unsafe { paging_device.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &[Some(pageable)], &f.fence, value) };
    let mut p = paging();
    if let Err(e) = asked {
        p.free.push(f);
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(error = %e, "residency: EnqueueMakeResident refused; that texture made resident at its creation (said once)");
        }
        return false;
    }
    f.value = value;
    let res_key = resource.as_raw() as usize;
    PENDING_REFS[pending_bucket(res_key)].0.fetch_add(1, Ordering::Release);
    let idx = p.pending.len();
    p.by_resource.get_or_insert_with(Default::default).insert(res_key, idx);
    p.pending.push(Pending {
        resource: resource.clone(),
        fence: f.fence,
        value,
        waited: smallvec::SmallVec::new(),
    });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    ASYNC_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

/// Takes the entries whose fence came out of the table, their fences back
/// for the next enqueues.
fn prune(p: &mut Paging, retired: &mut smallvec::SmallVec<[ID3D12Resource; 8]>) {
    let mut i = 0;
    while i < p.pending.len() {
        // SAFETY: a plain query (`u64::MAX` once the device is removed).
        if unsafe { p.pending[i].fence.GetCompletedValue() } >= p.pending[i].value {
            let done = remove_pending(p, i);
            retired.push(done.resource);
            p.free.push(PagingFence {
                fence: done.fence,
                value: done.value,
            });
        } else {
            i += 1;
        }
    }
    PENDING.store(p.pending.len() as u64, Ordering::Release);
}

/// Submit a host command list batch behind pending texture paging work.
///
/// # Safety
/// The lists must be closed, valid for this queue, and their resources
/// kept alive until the GPU completes the batch.
pub(crate) unsafe fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    gate(queue);
    // SAFETY: the caller meets ExecuteCommandLists' requirements.
    unsafe { queue.ExecuteCommandLists(lists) };
}

fn gate(queue: &ID3D12CommandQueue) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let key = queue.as_raw() as usize;
    let mut fallback: smallvec::SmallVec<[(ID3D12Fence, u64); 4]> = smallvec::SmallVec::new();
    {
        let _queue_gate = GATE_LOCKS[gate_shard(key)].lock().unwrap_or_else(|e| e.into_inner());
        if PENDING.load(Ordering::Acquire) == 0 {
            return;
        }
        thread_local! {
            static SCRATCH: std::cell::RefCell<(
                Vec<(usize, usize, ID3D12Fence, u64)>,
                Vec<(usize, usize, u64)>,
            )> = const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
        }
        let mut retired: smallvec::SmallVec<[ID3D12Resource; 8]> = smallvec::SmallVec::new();
        SCRATCH.with(|cell| {
            let (to_wait, waited_ok) = &mut *cell.borrow_mut();
            to_wait.clear();
            waited_ok.clear();
            {
                let mut p = paging();
                prune(&mut p, &mut retired);
                to_wait.reserve(p.pending.len());
                for e in &p.pending {
                    if !e.waited.contains(&key) {
                        to_wait.push((
                            e.resource.as_raw() as usize,
                            e.fence.as_raw() as usize,
                            e.fence.clone(),
                            e.value,
                        ));
                    }
                }
            }
            if to_wait.is_empty() {
                return;
            }
            // Issue `queue.Wait` driver calls strictly outside `PAGING.lock()` so
            // concurrent `enqueue()` and `settle()` calls never stall behind submission.
            waited_ok.reserve(to_wait.len());
            for (res_key, fence_raw, fence, value) in to_wait.drain(..) {
                // SAFETY: our queue and a live cloned fence of ours.
                match unsafe { queue.Wait(&fence, value) } {
                    Ok(()) => {
                        waited_ok.push((res_key, fence_raw, value));
                        ASYNC_COUNTS[3].fetch_add(1, Ordering::Relaxed);
                    }
                    Err(err) => {
                        // Never submit a reference to memory that is still being paged in.
                        fallback.push((fence, value));
                        static SAID: AtomicBool = AtomicBool::new(false);
                        if !SAID.swap(true, Ordering::Relaxed) {
                            tracing::warn!(error = %err, "residency: a queue could not be told to wait for a texture's residency (said once)");
                        }
                    }
                }
            }
            if !waited_ok.is_empty() {
                let mut p = paging();
                for (res_key, fence_raw, value) in waited_ok.drain(..) {
                    let idx = p
                        .by_resource
                        .as_ref()
                        .and_then(|m| m.get(&res_key).copied())
                        .filter(|&i| {
                            i < p.pending.len()
                                && p.pending[i].resource.as_raw() as usize == res_key
                                && p.pending[i].fence.as_raw() as usize == fence_raw
                                && p.pending[i].value == value
                        })
                        .or_else(|| {
                            p.pending.iter().position(|e| {
                                e.resource.as_raw() as usize == res_key
                                    && e.fence.as_raw() as usize == fence_raw
                                    && e.value == value
                            })
                        });
                    if let Some(i) = idx {
                        let e = &mut p.pending[i];
                        if !e.waited.contains(&key) {
                            e.waited.push(key);
                        }
                    }
                }
            }
        });
        drop(retired);
    }
    for (fence, value) in fallback {
        wait_for(&fence, value);
    }
}

/// Before a view of `resource` is written where a list already sent may
/// read it: waits (on this thread) until the resource is resident, if its
/// residency is still pending.
pub(crate) fn settle(resource: &ID3D12Resource) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let key = resource.as_raw() as usize;
    if PENDING_REFS[pending_bucket(key)].0.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut retired = None;
    let wait = {
        let mut p = paging();
        let found = p
            .by_resource
            .as_ref()
            .and_then(|m| m.get(&key).copied())
            .filter(|&i| i < p.pending.len() && p.pending[i].resource.as_raw() as usize == key)
            .or_else(|| p.pending.iter().position(|e| e.resource.as_raw() as usize == key));
        if let Some(i) = found {
            // SAFETY: a plain query (`u64::MAX` once the device is removed).
            if unsafe { p.pending[i].fence.GetCompletedValue() } >= p.pending[i].value {
                let done = remove_pending(&mut p, i);
                p.free.push(PagingFence {
                    fence: done.fence,
                    value: done.value,
                });
                PENDING.store(p.pending.len() as u64, Ordering::Release);
                retired = Some(done.resource);
                None
            } else {
                Some((p.pending[i].fence.clone(), p.pending[i].value))
            }
        } else {
            None
        }
    };
    drop(retired);
    if let Some((fence, value)) = wait {
        ASYNC_COUNTS[2].fetch_add(1, Ordering::Relaxed);
        let _zone = victory_tracy::zone!("residency: a view waits for its texture");
        wait_for(&fence, value);
        // Prune the completed entry now so subsequent settle()/gate() calls do
        // not keep scanning it or holding the texture/fence until the next gate.
        let fence_raw = fence.as_raw();
        let retired = {
            let mut p = paging();
            let found = p
                .by_resource
                .as_ref()
                .and_then(|m| m.get(&key).copied())
                .filter(|&i| {
                    i < p.pending.len()
                        && p.pending[i].resource.as_raw() as usize == key
                        && p.pending[i].fence.as_raw() == fence_raw
                        && p.pending[i].value == value
                })
                .or_else(|| {
                    p.pending.iter().position(|e| {
                        e.resource.as_raw() as usize == key
                            && e.fence.as_raw() == fence_raw
                            && e.value == value
                    })
                });
            if let Some(i) = found {
                // SAFETY: `wait_for` just returned; plain fence progress query.
                if unsafe { p.pending[i].fence.GetCompletedValue() } >= p.pending[i].value {
                    let done = remove_pending(&mut p, i);
                    p.free.push(PagingFence {
                        fence: done.fence,
                        value: done.value,
                    });
                    PENDING.store(p.pending.len() as u64, Ordering::Release);
                    Some(done.resource)
                } else {
                    None
                }
            } else {
                None
            }
        };
        drop(retired);
    }
}

fn wait_for(fence: &ID3D12Fence, value: u64) {
    // SAFETY: a null event waits synchronously. On failure, poll until
    // completion or device removal (GetCompletedValue returns u64::MAX).
    unsafe {
        if fence
            .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
            .is_err()
        {
            while fence.GetCompletedValue() < value {
                std::thread::yield_now();
            }
        }
    }
}

/// For the line of `crate::made`: textures made resident asynchronously,
/// enqueues refused, views that waited, queue waits.
pub(crate) fn async_counts() -> [u64; 4] {
    ASYNC_COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

// ---------------------------------------------------------------------------
// Tiered WDDM residency priorities (`ID3D12Device1::SetResidencyPriority`)
//
// Assigns four tiers within D3D12's guaranteed non-privileged range:
//   - Critical (`HIGH`, 0xA001_0000): render targets, depth-stencil & twins,
//     frame-gen / sharpening surfaces, hot card-local buffer heaps.
//   - Elevated (0x9000_0000): committed UAV textures, shader-writable card
//     buffers, CPU-visible VRAM (`GPU_UPLOAD`) allocations.
//   - (Untouched WDDM default `NORMAL`, 0x7800_0000): read-only streamed
//     textures and streamed geometry tile heaps.
//   - Low (`LOW`, 0x5000_0000): upload, read-back, and shared staging buffers
//     and heaps.
//
// Enabled by default; set `VICTORY_RESIDENCY_PRIORITY=0` to disable.
// ---------------------------------------------------------------------------

/// Midpoint between `D3D12_RESIDENCY_PRIORITY_NORMAL` (`0x7800_0000`) and
/// `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`).
const PRIORITY_ELEVATED: D3D12_RESIDENCY_PRIORITY = D3D12_RESIDENCY_PRIORITY(0x9000_0000_u32 as i32);

/// Residency tier for a committed resource or `ID3D12Heap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// Render targets, depth-stencil buffers, frame-gen/sharpening surfaces,
    /// and hot card-local buffer heaps (`D3D12_RESIDENCY_PRIORITY_HIGH`).
    Critical,
    /// Shader-writable UAV textures, card UAV buffers, and CPU-visible VRAM
    /// buffers (strictly above WDDM `NORMAL`, below `Critical`).
    Elevated,
    /// System-memory upload, read-back, and shared staging allocations
    /// (`D3D12_RESIDENCY_PRIORITY_LOW`).
    Low,
}

impl Priority {
    #[inline]
    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Self::Critical => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }

    #[inline]
    const fn bucket(self) -> usize {
        match self {
            Self::Critical => 0,
            Self::Elevated => 1,
            Self::Low => 2,
        }
    }
}

/// Applied residency priority calls by tier (`[Critical, Elevated, Low]`) plus failures.
static PRIORITY_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cleared once if the runtime reports `ID3D12Device1` / `SetResidencyPriority` unsupported.
static PRIORITY_SUPPORTED: AtomicBool = AtomicBool::new(true);

fn priority_flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value.and_then(|v| v.to_str()).map(str::trim).is_none_or(|v| {
        v != "0"
            && !v.eq_ignore_ascii_case("off")
            && !v.eq_ignore_ascii_case("false")
            && !v.eq_ignore_ascii_case("no")
    })
}

/// Whether WDDM residency priority tagging is active (`VICTORY_RESIDENCY_PRIORITY`, default on).
#[inline]
pub(crate) fn priority_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = priority_flag_on(std::env::var_os("VICTORY_RESIDENCY_PRIORITY").as_deref());
        tracing::info!(on, "residency: WDDM tiered residency priorities (VICTORY_RESIDENCY_PRIORITY)");
        on
    })
}

/// Classifies a committed texture's `D3D12_RESOURCE_FLAGS` bitmask into a
/// residency tier, or `None` to leave read-only/streamed textures at WDDM's
/// default `NORMAL` priority.
#[inline]
pub(crate) const fn for_texture_flags(flags: u32) -> Option<Priority> {
    const ALLOW_RENDER_TARGET: u32 = 1;
    const ALLOW_DEPTH_STENCIL: u32 = 2;
    const ALLOW_UNORDERED_ACCESS: u32 = 4;
    if flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        Some(Priority::Critical)
    } else if flags & ALLOW_UNORDERED_ACCESS != 0 {
        Some(Priority::Elevated)
    } else {
        None
    }
}

/// Sets the WDDM residency priority of a **committed** `ID3D12Resource`.
/// Must not be called on placed resources (call [`set_heap`] on their owning heap).
pub(crate) fn set_resource(device: &ID3D12Device, resource: &ID3D12Resource, priority: Priority) {
    if !priority_enabled() || !PRIORITY_SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        set_pageable(device, pageable, priority);
    }
}

/// Sets the WDDM residency priority of an `ID3D12Heap` (covering all resources placed inside it).
pub(crate) fn set_heap(device: &ID3D12Device, heap: &ID3D12Heap, priority: Priority) {
    if !priority_enabled() || !PRIORITY_SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = heap.cast::<ID3D12Pageable>() {
        set_pageable(device, pageable, priority);
    }
}

/// Pins the card's copy of the title's graphics heap (~174 MB, read by every
/// frame) at `Priority::Critical` (`D3D12_RESIDENCY_PRIORITY_HIGH`) so a nearly
/// full card does not evict it to system RAM behind render targets.
/// `VICTORY_RESIDENCY_TITLE_HEAP=0` leaves it at `Priority::Elevated`.
pub(crate) fn title_heap(device: &ID3D12Device, heap: &ID3D12Heap) {
    static WANTED: OnceLock<bool> = OnceLock::new();
    let own = *WANTED.get_or_init(|| {
        let on = priority_flag_on(std::env::var_os("VICTORY_RESIDENCY_TITLE_HEAP").as_deref());
        tracing::info!(on, "residency: title graphics heap HIGH priority (VICTORY_RESIDENCY_TITLE_HEAP)");
        on
    });
    let prio = if title_heap_wanted(priority_enabled(), own) {
        Priority::Critical
    } else {
        Priority::Elevated
    };
    set_heap(device, heap, prio);
}

fn title_heap_wanted(all: bool, own: bool) -> bool {
    all && own
}

/// Cached `ID3D12Device1` for WDDM residency priorities (VIctory-MA owns one device).
static DEVICE1: OnceLock<Option<ID3D12Device1>> = OnceLock::new();

fn set_pageable(device: &ID3D12Device, pageable: ID3D12Pageable, priority: Priority) {
    use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
    let Some(device1) = DEVICE1.get_or_init(|| {
        let cast = device.cast::<ID3D12Device1>().ok();
        if cast.is_none() && PRIORITY_SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device1 unavailable; leaving default residency priorities");
        }
        cast
    }) else {
        return;
    };
    let objects = [Some(pageable)];
    let priorities = [priority.raw()];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            PRIORITY_COUNTS[priority.bucket()].fetch_add(1, Ordering::Relaxed);
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if PRIORITY_SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
        }
        Err(e) => {
            PRIORITY_COUNTS[3].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
        }
    }
}

#[cfg(test)]
mod priority_tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn env_flag_defaults_on_and_respects_disable_values() {
        assert!(priority_flag_on(None));
        assert!(priority_flag_on(Some(OsStr::new(""))));
        assert!(priority_flag_on(Some(OsStr::new("1"))));
        assert!(priority_flag_on(Some(OsStr::new("on"))));
        assert!(priority_flag_on(Some(OsStr::new("true"))));
        for off in ["0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "off\r\n", "\tfalse "] {
            assert!(!priority_flag_on(Some(OsStr::new(off))), "{off:?} should disable residency priorities");
        }
    }

    #[test]
    fn priority_ordering_stays_within_d3d12_guaranteed_range() {
        let min = D3D12_RESIDENCY_PRIORITY_MINIMUM.0 as u32;
        let low = Priority::Low.raw().0 as u32;
        let normal = D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32;
        let elevated = Priority::Elevated.raw().0 as u32;
        let critical = Priority::Critical.raw().0 as u32;
        let max = D3D12_RESIDENCY_PRIORITY_MAXIMUM.0 as u32;

        assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
        assert_eq!(critical, D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
        assert!(min < low);
        assert!(low < normal);
        assert!(normal < elevated);
        assert!(elevated < critical);
        assert!(critical < max);
    }

    #[test]
    fn either_switch_leaves_the_title_heap_off_critical() {
        assert!(title_heap_wanted(true, true));
        assert!(!title_heap_wanted(true, false));
        assert!(!title_heap_wanted(false, true));
    }

    #[test]
    fn texture_flags_classify_targets_uavs_and_read_only_textures() {
        assert_eq!(for_texture_flags(0), None);
        assert_eq!(for_texture_flags(0x8), None);
        assert_eq!(for_texture_flags(0x1), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x1 | 0x4), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2 | 0x4), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x4), Some(Priority::Elevated));
    }
}
