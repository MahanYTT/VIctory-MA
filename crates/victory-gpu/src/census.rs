//! What of the PC memory shared with the card (DXGI's non-local group) the layer holds, by
//! the place that asked for it (`VICTORY_SHARED_CENSUS=1` enables it; off by default).
//!
//! Ported from `KyleS98/VIctory-Neo#36` (adapted to opt-in): each upload, read-back or
//! CPU-cached (`CUSTOM`, `L0`) resource and heap is tracked via Direct3D's destruction
//! notifier under the allocation kind and source line (`#[track_caller]`). Every five seconds
//! [`say`] logs the breakdown alongside the group's total in-use and budget.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D::ID3DDestructionNotifier;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

const MIB: u64 = 1 << 20;
const PLACES: usize = 256;

/// Per place: bytes alive, objects alive, objects ever made.
static LIVE: [[AtomicU64; 3]; PLACES] = [const { [const { AtomicU64::new(0) }; 3] }; PLACES];
/// Per place: its name, and whether it is a piece of a block (not summed).
static NAMES: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

/// Opt-in (`VICTORY_SHARED_CENSUS=1`, off by default).
fn on() -> bool {
    crate::asked_for!("VICTORY_SHARED_CENSUS")
}

fn place(kind: &str, at: &std::panic::Location<'_>, piece: bool) -> Option<usize> {
    let file = at.file().rsplit(['/', '\\']).next().unwrap_or(at.file());
    let name = format!("{}{kind} <- {file}:{}{}", if piece { "[" } else { "" }, at.line(), if piece { "]" } else { "" });
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = names.iter().position(|n| n.0 == name) {
        return Some(i);
    }
    (names.len() < PLACES).then(|| {
        names.push((name, piece));
        names.len() - 1
    })
}

/// Whether memory of these heap properties lies in the PC's memory shared with the card.
pub(crate) fn non_local(props: &D3D12_HEAP_PROPERTIES) -> bool {
    props.Type == D3D12_HEAP_TYPE_UPLOAD
        || props.Type == D3D12_HEAP_TYPE_READBACK
        || (props.Type == D3D12_HEAP_TYPE_CUSTOM && props.MemoryPoolPreference == D3D12_MEMORY_POOL_L0)
}

unsafe extern "system" fn gone(data: *mut core::ffi::c_void) {
    // SAFETY: the box `count` leaked for this object; the notifier calls once.
    let (i, bytes) = *unsafe { Box::from_raw(data.cast::<(usize, u64)>()) };
    LIVE[i][0].fetch_sub(bytes, Ordering::Relaxed);
    LIVE[i][1].fetch_sub(1, Ordering::Relaxed);
}

fn count<T: Interface>(object: &T, i: usize, bytes: u64) {
    let Ok(notifier) = object.cast::<ID3DDestructionNotifier>() else { return };
    let data = Box::into_raw(Box::new((i, bytes)));
    // SAFETY: a live object; `gone` takes the box back when it is destroyed.
    if unsafe { notifier.RegisterDestructionCallback(Some(gone), data.cast()) }.is_err() {
        // SAFETY: not registered: ours again.
        drop(unsafe { Box::from_raw(data) });
        return;
    }
    LIVE[i][0].fetch_add(bytes, Ordering::Relaxed);
    LIVE[i][1].fetch_add(1, Ordering::Relaxed);
    LIVE[i][2].fetch_add(1, Ordering::Relaxed);
}

/// A committed resource just made, of `kind`, with these heap properties and description:
/// counted if it lies in the shared group under the caller's source line.
#[track_caller]
pub(crate) fn resource<D: Interface>(
    device: &D,
    props: &D3D12_HEAP_PROPERTIES,
    desc: &D3D12_RESOURCE_DESC,
    made: Option<&ID3D12Resource>,
    kind: &str,
) {
    if !on() || !non_local(props) {
        return;
    }
    let Some(made) = made else { return };
    let Ok(device) = device.cast::<ID3D12Device>() else { return };
    // SAFETY: a plain query of a valid description.
    let info = unsafe { device.GetResourceAllocationInfo(0, &[*desc]) };
    let bytes = if info.SizeInBytes == u64::MAX { desc.Width } else { info.SizeInBytes };
    if let Some(i) = place(kind, std::panic::Location::caller(), false) {
        count(made, i, bytes);
    }
}

/// A heap just made, of `kind`: counted if it lies in the shared group.
#[track_caller]
pub(crate) fn heap(desc: &D3D12_HEAP_DESC, made: Option<&ID3D12Heap>, kind: &str) {
    if !on() || !non_local(&desc.Properties) {
        return;
    }
    let Some(made) = made else { return };
    if let Some(i) = place(kind, std::panic::Location::caller(), false) {
        count(made, i, desc.SizeInBytes);
    }
}

/// A piece of `bytes` just cut from one of the pool's blocks: listed under the source line
/// that asked for it, not summed (the block holds the memory).
#[track_caller]
pub(crate) fn piece(made: &ID3D12Resource, bytes: u64, kind: &str) {
    if !on() {
        return;
    }
    if let Some(i) = place(kind, std::panic::Location::caller(), true) {
        count(made, i, bytes);
    }
}

/// Every five seconds from `residency::refresh`: the places by bytes alive, their sum,
/// and what of `used` the sum does not cover.
pub(crate) fn say(used: u64, budget: u64) {
    if !on() {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let last = LAST.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < 5_000 {
        return;
    }
    LAST.store(now.max(1), Ordering::Relaxed);
    let names = NAMES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut rows: Vec<(u64, u64, u64, &(String, bool))> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            (
                LIVE[i][0].load(Ordering::Relaxed),
                LIVE[i][1].load(Ordering::Relaxed),
                LIVE[i][2].load(Ordering::Relaxed),
                n,
            )
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let sum: u64 = rows.iter().filter(|r| !r.3.1).map(|r| r.0).sum();
    let list = rows
        .iter()
        .filter(|r| r.0 >= MIB)
        .take(24)
        .map(|(b, n, m, name)| format!("{} {} MB in {n} (made {m})", name.0, b / MIB))
        .collect::<Vec<_>>()
        .join("; ");
    tracing::info!(
        target: "victory_gpu::memory",
        shared_in_use_mb = used / MIB,
        shared_budget_mb = budget / MIB,
        counted_mb = sum / MIB,
        not_counted_mb = used.saturating_sub(sum) / MIB,
        "shared census (VICTORY_SHARED_CENSUS=1; [..] = pieces of pool blocks, not summed): {list}"
    );
}
