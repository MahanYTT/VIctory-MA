//! Owned CPU bytes backed by a temporary file. The optional CPU sides of
//! two-sided GPU buffers can otherwise add several GiB of private commit.
//! These mappings are never imported into D3D12;
//! submission snapshots still carry the bytes the GPU consumes. The caller
//! validates the destination with the asset-policy guard before using it.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, FlushViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};

/// Soft retention cap for live file-backed CPU mirrors under normal headroom (1.5 GiB).
const CAP_NORMAL: u64 = 1536 << 20;
/// Soft retention cap on systems with limited host RAM (1 GiB).
const CAP_LIMITED: u64 = 1024 << 20;
/// Soft retention cap when host memory or commit headroom is pressured (768 MiB).
const CAP_PRESSURED: u64 = 768 << 20;
/// Soft retention cap when commit headroom is critical (256 MiB).
const CAP_CRITICAL: u64 = 256 << 20;
/// Maximum bytes flushed per progressive demotion step under normal/pressured states (64 MiB).
const DEMOTE_STEP_BYTES: u64 = 64 << 20;
/// Maximum bytes flushed per progressive demotion step under critical commit (128 MiB).
const DEMOTE_STEP_CRITICAL: u64 = 128 << 20;
/// Minimum interval before re-flushing the same live view (2 s).
const DEMOTE_COOLDOWN_MS: u64 = 2_000;
/// Shorter re-flush cooldown under critical commit (500 ms).
const DEMOTE_COOLDOWN_CRITICAL_MS: u64 = 500;

static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_COUNT: AtomicU64 = AtomicU64::new(0);
static DEMOTED_VIEWS: AtomicU64 = AtomicU64::new(0);
static DEMOTED_BYTES: AtomicU64 = AtomicU64::new(0);

struct MappedView {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    // Unmapped before this handle closes and deletes the temporary file.
    _file: File,
}

// SAFETY: `MEMORY_MAPPED_VIEW_ADDRESS` is a process-wide file mapping address
// kept valid until `MappedView::drop` unmaps it; `File` is `Send + Sync`.
unsafe impl Send for MappedView {}
// SAFETY: `FlushViewOfFile` on a live mapped view is thread-safe and does not
// invalidate concurrent readers or writers of the view's bytes.
unsafe impl Sync for MappedView {}

impl Drop for MappedView {
    fn drop(&mut self) {
        // SAFETY: this is the live view created by `MappedStorage::new`, owned by this value.
        unsafe { UnmapViewOfFile(self.at); }
        LIVE_BYTES.fetch_sub(self.len as u64, Relaxed);
        LIVE_COUNT.fetch_sub(1, Relaxed);
    }
}

struct LedgerEntry<T> {
    id: u64,
    item: T,
    len: u64,
    created_ms: u64,
    last_demote_ms: u64,
}

/// Tracks live temporary file-backed views so excess cold mappings can be
/// progressively demoted (flushed out of the modified page list) whenever
/// total bytes exceed the current pressure-adjusted cap.
struct MirrorLedger<T> {
    entries: Vec<LedgerEntry<T>>,
    total_bytes: u64,
    next_id: u64,
}

impl<T> MirrorLedger<T> {
    const fn new() -> Self {
        Self { entries: Vec::new(), total_bytes: 0, next_id: 1 }
    }

    fn register(&mut self, item: T, len: u64, now_ms: u64) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.entries.push(LedgerEntry { id, item, len, created_ms: now_ms, last_demote_ms: 0 });
        id
    }

    fn unregister(&mut self, id: u64) {
        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            let entry = self.entries.swap_remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(entry.len);
        }
    }

    fn select_demotions<R>(
        &mut self,
        now_ms: u64,
        cap: u64,
        step_budget: u64,
        cooldown_ms: u64,
        mut resolve: impl FnMut(&T) -> Option<R>,
    ) -> (Vec<R>, u64) {
        let mut live_total = 0u64;
        let mut slots: Vec<Option<R>> = Vec::with_capacity(self.entries.len());
        let mut i = 0;
        while i < self.entries.len() {
            if let Some(handle) = resolve(&self.entries[i].item) {
                live_total = live_total.saturating_add(self.entries[i].len);
                slots.push(Some(handle));
                i += 1;
            } else {
                self.entries.swap_remove(i);
            }
        }
        self.total_bytes = live_total;
        if live_total <= cap || step_budget == 0 {
            return (Vec::new(), 0);
        }
        let target = (live_total - cap).min(step_budget);
        let mut order: Vec<usize> = (0..self.entries.len())
            .filter(|&idx| {
                let e = &self.entries[idx];
                e.last_demote_ms == 0 || now_ms.saturating_sub(e.last_demote_ms) >= cooldown_ms
            })
            .collect();
        // Never-demoted oldest views first, then least-recently-demoted views.
        order.sort_by_key(|&idx| {
            let e = &self.entries[idx];
            (e.last_demote_ms != 0, e.last_demote_ms, e.created_ms, e.id)
        });
        let mut out = Vec::new();
        let mut demoted_bytes = 0u64;
        for idx in order {
            if demoted_bytes >= target {
                break;
            }
            if let Some(handle) = slots[idx].take() {
                let e = &mut self.entries[idx];
                e.last_demote_ms = now_ms.max(1);
                demoted_bytes = demoted_bytes.saturating_add(e.len);
                out.push(handle);
            }
        }
        (out, demoted_bytes)
    }
}

static LEDGER: Mutex<MirrorLedger<Weak<MappedView>>> = Mutex::new(MirrorLedger::new());

fn override_cap_mib() -> Option<u64> {
    static CAP: OnceLock<Option<u64>> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_FILEBACK_CAP_MIB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

fn cap_bytes_for(override_mib: Option<u64>, pressured: bool, critical: bool, limited_ram: bool) -> u64 {
    if let Some(mib) = override_mib {
        let base = mib.saturating_mul(1 << 20);
        return if critical {
            base / 4
        } else if pressured {
            base / 2
        } else {
            base
        };
    }
    if critical {
        CAP_CRITICAL
    } else if pressured {
        CAP_PRESSURED
    } else if limited_ram {
        CAP_LIMITED
    } else {
        CAP_NORMAL
    }
}

/// Progressively flushes dirty pages of the oldest live file-backed CPU mirrors
/// when total live `file_mib` bytes exceed the current pressure-adjusted cap.
pub(crate) fn sweep_pressure() {
    let critical = crate::residency::critical_commit();
    let pressured = critical || crate::residency::pressured() || crate::residency::host_room_low();
    let limited = crate::residency::limited_host_ram();
    let cap = cap_bytes_for(override_cap_mib(), pressured, critical, limited);
    if LIVE_BYTES.load(Relaxed) <= cap {
        return;
    }
    let now = crate::host::coarse_ms();
    let step = if critical { DEMOTE_STEP_CRITICAL } else { DEMOTE_STEP_BYTES };
    let cooldown = if critical { DEMOTE_COOLDOWN_CRITICAL_MS } else { DEMOTE_COOLDOWN_MS };
    let (views, bytes) = LEDGER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .select_demotions(now, cap, step, cooldown, Weak::upgrade);
    if views.is_empty() {
        return;
    }
    let count = views.len() as u64;
    for view in &views {
        // SAFETY: `view` is kept alive by `Arc<MappedView>`, so `view.at.Value`
        // remains mapped for `view.len` bytes throughout `FlushViewOfFile`.
        let _ = unsafe { FlushViewOfFile(view.at.Value, view.len) };
    }
    drop(views);
    let total_views = DEMOTED_VIEWS.fetch_add(count, Relaxed) + count;
    let total_bytes = DEMOTED_BYTES.fetch_add(bytes, Relaxed) + bytes;
    if total_views == count || total_views.is_power_of_two() {
        tracing::info!(
            live_mib = LIVE_BYTES.load(Relaxed) >> 20,
            cap_mib = cap >> 20,
            demoted_mib = bytes >> 20,
            total_demoted_mib = total_bytes >> 20,
            pressured,
            critical,
            "demoted cold file-backed CPU mirror views under cap"
        );
    }
}

pub(crate) struct MappedStorage {
    id: u64,
    view: Arc<MappedView>,
}

#[link(name = "kernel32")]
// SAFETY: standard Win32 kernel32 import with C-ABI pointer and length parameters.
unsafe extern "system" {
    fn DeviceIoControl(
        hDevice: *mut core::ffi::c_void,
        dwIoControlCode: u32,
        lpInBuffer: *mut core::ffi::c_void,
        nInBufferSize: u32,
        lpOutBuffer: *mut core::ffi::c_void,
        nOutBufferSize: u32,
        lpBytesReturned: *mut u32,
        lpOverlapped: *mut core::ffi::c_void,
    ) -> i32;
}

impl MappedStorage {
    pub(crate) fn new(folder: &Path, len: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty file-backed CPU storage"));
        }
        let file = tempfile::tempfile_in(folder)?;
        const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
        let mut returned = 0u32;
        // SAFETY: valid open file handle; `FSCTL_SET_SPARSE` takes no input/output buffers.
        // Ignored on filesystems (e.g., exFAT/FAT32) that do not support sparse files.
        let _ = unsafe {
            DeviceIoControl(
                file.as_raw_handle().cast(),
                FSCTL_SET_SPARSE,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        file.set_len(len as u64)?;
        // SAFETY: our open, writable file has len zero-initialised bytes.
        // The view remains valid until Drop; the file stays open meanwhile.
        let at = unsafe {
            let section = CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READWRITE, 0, 0, std::ptr::null());
            if section.is_null() {
                return Err(io::Error::last_os_error());
            }
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len);
            let error = at.Value.is_null().then(io::Error::last_os_error);
            CloseHandle(section);
            if let Some(error) = error {
                return Err(error);
            }
            at
        };
        let view = Arc::new(MappedView { at, len, _file: file });
        let live = LIVE_BYTES.fetch_add(len as u64, Relaxed) + len as u64;
        LIVE_COUNT.fetch_add(1, Relaxed);
        let now = crate::host::coarse_ms();
        let id = LEDGER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(Arc::downgrade(&view), len as u64, now);
        // Progressively demote cold views when live file-backed bytes cross the cap.
        let critical = crate::residency::critical_commit();
        let pressured = critical || crate::residency::pressured() || crate::residency::host_room_low();
        let cap = cap_bytes_for(override_cap_mib(), pressured, critical, crate::residency::limited_host_ram());
        if live > cap {
            sweep_pressure();
        }
        Ok(Self { id, view })
    }

    /// The caller must restrict concurrent writes to disjoint ranges and
    /// keep this storage alive while using the returned pointer.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.view.at.Value.cast()
    }
}

impl Drop for MappedStorage {
    fn drop(&mut self) {
        LEDGER.lock().unwrap_or_else(|e| e.into_inner()).unregister(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_snapshots_start_zero_and_keep_each_written_page() {
        let folder = tempfile::tempdir().unwrap();
        let len = 3 * 4096 + 37;
        let mut stored = MappedStorage::new(folder.path(), len).unwrap();
        // SAFETY: the view owns exactly len writable bytes until stored drops.
        let bytes = unsafe { std::slice::from_raw_parts_mut(stored.as_mut_ptr(), len) };
        assert!(bytes.iter().all(|&v| v == 0));
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = i.wrapping_mul(71) as u8;
        }
        for (i, byte) in bytes.iter().enumerate() {
            assert_eq!(*byte, i.wrapping_mul(71) as u8);
        }
        drop(stored);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn empty_snapshots_are_rejected_without_creating_a_file() {
        let folder = tempfile::tempdir().unwrap();
        assert!(MappedStorage::new(folder.path(), 0).is_err());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn fileback_cap_tightens_under_pressure_and_critical_commit() {
        assert_eq!(cap_bytes_for(None, false, false, false), CAP_NORMAL);
        assert_eq!(cap_bytes_for(None, false, false, true), CAP_LIMITED);
        assert_eq!(cap_bytes_for(None, true, false, false), CAP_PRESSURED);
        assert_eq!(cap_bytes_for(None, true, true, false), CAP_CRITICAL);
        const { assert!(CAP_CRITICAL < CAP_PRESSURED && CAP_PRESSURED < CAP_LIMITED && CAP_LIMITED < CAP_NORMAL); }

        // Explicit MiB override scales down under pressure and critical commit.
        assert_eq!(cap_bytes_for(Some(1024), false, false, false), 1024 << 20);
        assert_eq!(cap_bytes_for(Some(1024), true, false, false), 512 << 20);
        assert_eq!(cap_bytes_for(Some(1024), true, true, false), 256 << 20);
    }

    #[test]
    fn mirror_ledger_reclaims_oldest_views_progressively_under_cap() {
        let mut ledger: MirrorLedger<u32> = MirrorLedger::new();
        let id1 = ledger.register(1, 64 << 20, 100);
        let id2 = ledger.register(2, 64 << 20, 200);
        let id3 = ledger.register(3, 64 << 20, 300);
        let _id4 = ledger.register(4, 64 << 20, 400);
        assert_eq!(ledger.total_bytes, 256 << 20);

        // Under a 256 MiB cap, nothing is demoted.
        let (picked, bytes) = ledger.select_demotions(500, 256 << 20, 64 << 20, 2_000, |&v| Some(v));
        assert!(picked.is_empty());
        assert_eq!(bytes, 0);

        // Under a 128 MiB cap with a 64 MiB step budget, only the oldest view (1) is demoted first.
        let (picked, bytes) = ledger.select_demotions(1_000, 128 << 20, 64 << 20, 2_000, |&v| Some(v));
        assert_eq!(picked, vec![1]);
        assert_eq!(bytes, 64 << 20);

        // Next step within cooldown skips (1) and demotes the next oldest view (2).
        let (picked, bytes) = ledger.select_demotions(1_500, 128 << 20, 64 << 20, 2_000, |&v| Some(v));
        assert_eq!(picked, vec![2]);
        assert_eq!(bytes, 64 << 20);

        // Unregistering drops live bytes back to the cap; no further demotions occur.
        ledger.unregister(id1);
        ledger.unregister(id2);
        assert_eq!(ledger.total_bytes, 128 << 20);
        let (picked, bytes) = ledger.select_demotions(4_000, 128 << 20, 64 << 20, 2_000, |&v| Some(v));
        assert!(picked.is_empty());
        assert_eq!(bytes, 0);

        // Dropping below cap under critical commit (64 MiB cap) demotes oldest remaining view (3).
        let (picked, bytes) = ledger.select_demotions(4_500, 64 << 20, 64 << 20, 500, |&v| Some(v));
        assert_eq!(picked, vec![3]);
        assert_eq!(bytes, 64 << 20);
        ledger.unregister(id3);
    }
}
