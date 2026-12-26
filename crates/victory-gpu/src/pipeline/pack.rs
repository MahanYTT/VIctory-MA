//! Single-file memory-mapped pipeline blob pack (`pack-v1.bin`).
//!
//! Loose pipeline blobs (`blobs/<xx>/<rest>`) are an incremental write-ahead
//! store: a freshly compiled PSO is written to disk immediately without
//! rewriting existing blobs. Across warm starts, however, reading tens of
//! thousands of small loose files pays per-file open/stat overhead on NTFS.
//!
//! Compaction folds loose blobs and any existing pack entries into one
//! contiguous, self-verifying file (`<entries_dir>/pack-v1.bin`), opened
//! read-only via `CreateFileMappingW` + `MapViewOfFile` on Windows. Once
//! startup preparation drains, [`BlobPack::trim_working_set`] calls
//! `VirtualUnlock` so Windows can evict warm-read pack pages from the process
//! working set without unmapping the view.
//!
//! Format (all fields little-endian):
//! - Header (24 bytes): magic `b"VICPK001"` (8 B), `entry_count: u32` (4 B),
//!   `reserved: u32` (4 B, zero), `index_offset: u64` (8 B).
//! - Data section (`24..index_offset`): contiguous raw cached blob payloads
//!   (identical to the payload bytes stored after a loose file's `VICBLOB1`
//!   header).
//! - Index section (`index_offset..footer_offset`): `entry_count` fixed
//!   76-byte records (`name: [u8; 32]`, `offset: u64`, `len: u32`,
//!   `blake3: [u8; 32]`).
//! - Footer (32 bytes): BLAKE3 digest of `header || index_table`.
//!
//! On Windows an actively memory-mapped file cannot be replaced in place.
//! Live sessions compact into `<entries_dir>/pack-v1.tmp`, rename atomically
//! to `<entries_dir>/pack-v1.next`, and leave loose files intact until the
//! next startup promotes `pack-v1.next` -> `pack-v1.bin` before mapping.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 8] = b"VICPK001";
const HEADER_LEN: usize = 24;
const RECORD_LEN: usize = 76;
const FOOTER_LEN: usize = blake3::OUT_LEN;

pub(super) const PACK_FILE: &str = "pack-v1.bin";
pub(super) const PACK_NEXT: &str = "pack-v1.next";
pub(super) const PACK_TMP: &str = "pack-v1.tmp";

const DEFAULT_COMPACT_THRESHOLD: u64 = 64;
const SUBSEQUENT_COMPACT_THRESHOLD: u64 = 512;

const _: () = assert!(HEADER_LEN == 8 + 4 + 4 + 8);
const _: () = assert!(RECORD_LEN == 32 + 8 + 4 + 32);
const _: () = assert!(FOOTER_LEN == 32);

/// Whether the single-file memory-mapped pipeline blob pack is enabled
/// (`VICTORY_BLOB_PACK`, default on; `"0"` or `"off"` disables).
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("VICTORY_BLOB_PACK"))
}

/// Number of newly written (or unpacked) loose blobs required before a
/// compaction pass runs (`VICTORY_BLOB_PACK_THRESHOLD` overrides).
pub(super) fn compact_threshold(already_compacted: bool) -> u64 {
    if let Some(custom) = std::env::var("VICTORY_BLOB_PACK_THRESHOLD")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return custom;
    }
    if already_compacted {
        SUBSEQUENT_COMPACT_THRESHOLD
    } else {
        DEFAULT_COMPACT_THRESHOLD
    }
}

/// Normalises a 32-character hexadecimal pipeline blob name into its 32-byte
/// lowercase ASCII index key.
pub(super) fn name_key(name: &str) -> Option<[u8; 32]> {
    let bytes = name.as_bytes();
    if bytes.len() != 32 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut key = [0u8; 32];
    for (dst, &src) in key.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    Some(key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackEntry {
    offset: u64,
    len: u32,
    blake3: [u8; 32],
}

#[derive(Clone, Copy, Debug)]
struct PackHeader {
    entry_count: u32,
    index_offset: u64,
}

fn encode_header(entry_count: u32, index_offset: u64) -> [u8; HEADER_LEN] {
    let mut buf = [0u8; HEADER_LEN];
    buf[..8].copy_from_slice(MAGIC);
    buf[8..12].copy_from_slice(&entry_count.to_le_bytes());
    buf[12..16].copy_from_slice(&0u32.to_le_bytes());
    buf[16..24].copy_from_slice(&index_offset.to_le_bytes());
    buf
}

fn parse_header(header: &[u8; HEADER_LEN]) -> Option<PackHeader> {
    if &header[..8] != MAGIC {
        return None;
    }
    let entry_count = u32::from_le_bytes(header[8..12].try_into().ok()?);
    let reserved = u32::from_le_bytes(header[12..16].try_into().ok()?);
    if reserved != 0 {
        return None;
    }
    let index_offset = u64::from_le_bytes(header[16..24].try_into().ok()?);
    if index_offset < HEADER_LEN as u64 {
        return None;
    }
    Some(PackHeader { entry_count, index_offset })
}

fn encode_record(name: &[u8; 32], entry: PackEntry) -> [u8; RECORD_LEN] {
    let mut buf = [0u8; RECORD_LEN];
    buf[..32].copy_from_slice(name);
    buf[32..40].copy_from_slice(&entry.offset.to_le_bytes());
    buf[40..44].copy_from_slice(&entry.len.to_le_bytes());
    buf[44..76].copy_from_slice(&entry.blake3);
    buf
}

fn parse_record(rec: &[u8; RECORD_LEN], index_offset: u64) -> Option<([u8; 32], PackEntry)> {
    let mut name = [0u8; 32];
    name.copy_from_slice(&rec[..32]);
    let offset = u64::from_le_bytes(rec[32..40].try_into().ok()?);
    let len = u32::from_le_bytes(rec[40..44].try_into().ok()?);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&rec[44..76]);
    if len == 0 || offset < HEADER_LEN as u64 {
        return None;
    }
    let end = offset.checked_add(u64::from(len))?;
    if end > index_offset {
        return None;
    }
    Some((name, PackEntry { offset, len, blake3: hash }))
}

fn parse_and_validate_slice(bytes: &[u8]) -> Option<HashMap<[u8; 32], PackEntry>> {
    let header_bytes: &[u8; HEADER_LEN] = bytes.get(..HEADER_LEN)?.try_into().ok()?;
    let hdr = parse_header(header_bytes)?;
    let index_bytes_len = u64::from(hdr.entry_count).checked_mul(RECORD_LEN as u64)?;
    let footer_offset = hdr.index_offset.checked_add(index_bytes_len)?;
    let expected_total = footer_offset.checked_add(FOOTER_LEN as u64)?;
    if expected_total != bytes.len() as u64 {
        return None;
    }
    let index_start = usize::try_from(hdr.index_offset).ok()?;
    let footer_start = usize::try_from(footer_offset).ok()?;
    let index_slice = bytes.get(index_start..footer_start)?;
    let footer_slice = bytes.get(footer_start..)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(header_bytes);
    hasher.update(index_slice);
    if hasher.finalize().as_bytes() != footer_slice {
        return None;
    }

    let (records, remainder) = index_slice.as_chunks::<RECORD_LEN>();
    if !remainder.is_empty() || records.len() != hdr.entry_count as usize {
        return None;
    }
    let mut map = HashMap::with_capacity(records.len());
    for rec in records {
        let (name, entry) = parse_record(rec, hdr.index_offset)?;
        map.insert(name, entry);
    }
    Some(map)
}

/// Validates a pack file's header, index table, record bounds, and footer
/// BLAKE3 without mapping the data section, returning its file length, raw
/// header bytes, and validated index entries.
fn read_pack_index_full(path: &Path) -> Option<(u64, [u8; HEADER_LEN], Vec<([u8; 32], PackEntry)>)> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < (HEADER_LEN + FOOTER_LEN) as u64 {
        return None;
    }
    let mut header_bytes = [0u8; HEADER_LEN];
    file.read_exact(&mut header_bytes).ok()?;
    let hdr = parse_header(&header_bytes)?;
    let index_bytes_len = u64::from(hdr.entry_count).checked_mul(RECORD_LEN as u64)?;
    let footer_offset = hdr.index_offset.checked_add(index_bytes_len)?;
    let expected_total = footer_offset.checked_add(FOOTER_LEN as u64)?;
    if expected_total != file_len {
        return None;
    }
    let tail_len = usize::try_from(index_bytes_len.checked_add(FOOTER_LEN as u64)?).ok()?;
    file.seek(SeekFrom::Start(hdr.index_offset)).ok()?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).ok()?;

    let index_len_usize = usize::try_from(index_bytes_len).ok()?;
    let (index_slice, footer_slice) = tail.split_at(index_len_usize);
    let mut hasher = blake3::Hasher::new();
    hasher.update(&header_bytes);
    hasher.update(index_slice);
    if hasher.finalize().as_bytes() != footer_slice {
        return None;
    }

    let (records, remainder) = index_slice.as_chunks::<RECORD_LEN>();
    if !remainder.is_empty() || records.len() != hdr.entry_count as usize {
        return None;
    }
    let mut out = Vec::with_capacity(records.len());
    for rec in records {
        out.push(parse_record(rec, hdr.index_offset)?);
    }
    Some((file_len, header_bytes, out))
}

fn read_pack_index(path: &Path) -> Option<Vec<([u8; 32], PackEntry)>> {
    read_pack_index_full(path).map(|(_, _, entries)| entries)
}

#[cfg(windows)]
#[inline]
fn prefetch_range(slice: &[u8]) {
    if slice.len() < (64 << 10) {
        return;
    }
    use windows_sys::Win32::System::Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let entry = WIN32_MEMORY_RANGE_ENTRY {
        VirtualAddress: slice.as_ptr().cast_mut().cast(),
        NumberOfBytes: slice.len(),
    };
    // SAFETY: `slice` points into the live read-only `MappedFile` view owned by
    // `BlobPack`; `PrefetchVirtualMemory` is strictly an advisory read hint.
    unsafe {
        let _ = PrefetchVirtualMemory(GetCurrentProcess(), 1, &entry, 0);
    }
}

#[cfg(not(windows))]
#[inline]
fn prefetch_range(_slice: &[u8]) {}

#[cfg(windows)]
struct MappedFile {
    view: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    mapping: windows_sys::Win32::Foundation::HANDLE,
    _file: File,
    len: usize,
}

#[cfg(windows)]
// SAFETY: The underlying file mapping is created strictly read-only
// (`PAGE_READONLY` / `FILE_MAP_READ`) and never mutated. Ownership of the
// view and section handle transfers cleanly across threads; unmapping occurs
// only in `Drop` when exclusive ownership (`&mut self`) guarantees no live
// borrows remain.
unsafe impl Send for MappedFile {}

#[cfg(windows)]
// SAFETY: Shared references only read immutable mapped bytes or issue a
// read-only working-set trim hint (`VirtualUnlock`) over the live view.
unsafe impl Sync for MappedFile {}

#[cfg(windows)]
impl MappedFile {
    fn open(path: &Path) -> io::Result<Self> {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
        };

        // Exclude writers and deleters for the mapping lifetime so concurrent
        // truncation or in-place mutation cannot invalidate the live slice.
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < (HEADER_LEN + FOOTER_LEN) as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "blob pack shorter than header + footer",
            ));
        }
        let len = usize::try_from(file_len).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "blob pack exceeds address space")
        })?;
        let max_hi = (file_len >> 32) as u32;
        let max_lo = file_len as u32;

        // SAFETY: `file` is opened read-only with `FILE_SHARE_READ` (no writers)
        // and kept alive inside `MappedFile` for the duration of the mapping;
        // `max_hi`/`max_lo` lock the section to the verified `file_len`.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                max_hi,
                max_lo,
                std::ptr::null(),
            )
        };
        if mapping.is_null() || mapping == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `mapping` is a live read-only section of `len` bytes.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        if view.Value.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `mapping` was created by `CreateFileMappingW` above.
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return Err(err);
        }

        Ok(Self { view, mapping, _file: file, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.view.Value` is a non-null, read-only mapped view of
        // `self.len` bytes (`self.len >= HEADER_LEN + FOOTER_LEN`), alive for
        // the lifetime of `&self`.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast::<u8>(), self.len) }
    }

    fn trim_working_set(&self) {
        use windows_sys::Win32::System::Memory::VirtualUnlock;
        const CHUNK: usize = 64 << 20;
        let mut offset = 0usize;
        while offset < self.len {
            let n = CHUNK.min(self.len - offset);
            // SAFETY: `self.view.Value` is a live read-only view of `self.len`
            // bytes owned by `self` and `offset + n <= self.len`. Calling
            // `VirtualUnlock` on unlocked pages returns 0 (ERROR_NOT_LOCKED)
            // while hinting Windows to evict the pages from the working set.
            unsafe {
                let ptr = self
                    .view
                    .Value
                    .cast::<u8>()
                    .cast_const()
                    .add(offset)
                    .cast::<std::ffi::c_void>();
                let _ = VirtualUnlock(ptr, n);
            }
            offset += n;
        }
    }
}

#[cfg(windows)]
impl Drop for MappedFile {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // SAFETY: `self.view` and `self.mapping` were obtained from
        // `MapViewOfFile` and `CreateFileMappingW` in `MappedFile::open`, and
        // `&mut self` guarantees no references to the mapped slice remain.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

#[cfg(not(windows))]
struct MappedFile {
    bytes: Vec<u8>,
}

#[cfg(not(windows))]
impl MappedFile {
    fn open(path: &Path) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        if bytes.len() < HEADER_LEN + FOOTER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "blob pack shorter than header + footer",
            ));
        }
        Ok(Self { bytes })
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    fn trim_working_set(&self) {}
}

/// An open, validated read-only pipeline blob pack.
pub(super) struct BlobPack {
    mapped: MappedFile,
    index: HashMap<[u8; 32], PackEntry>,
    rejected: RwLock<HashSet<[u8; 32]>>,
    has_rejected: AtomicBool,
    trimmed: AtomicBool,
    pack_mtime: Option<SystemTime>,
    reconciled: AtomicBool,
    reconcile_started: AtomicBool,
}

impl BlobPack {
    /// Promotes any valid `pack-v1.next` -> `pack-v1.bin` before mapping,
    /// cleans up orphaned `pack-v1.tmp`, then maps and validates `pack-v1.bin`
    /// without blocking on loose-file reconciliation (which runs asynchronously
    /// in the background via [`BlobPack::reconcile_loose_files`]).
    /// Returns `None` if no valid pack is present.
    pub(super) fn open_mapped(entries_dir: &Path) -> Option<Self> {
        let pack_path = entries_dir.join(PACK_FILE);
        let next_path = entries_dir.join(PACK_NEXT);
        let tmp_path = entries_dir.join(PACK_TMP);

        let _ = std::fs::remove_file(&tmp_path);

        let mut promoted_index: Option<(u64, [u8; HEADER_LEN], Vec<([u8; 32], PackEntry)>)> = None;
        if next_path.is_file() {
            if let Some(validated) = read_pack_index_full(&next_path) {
                match std::fs::rename(&next_path, &pack_path) {
                    Ok(()) => {
                        promoted_index = Some(validated);
                        tracing::info!(
                            path = %pack_path.display(),
                            "pipeline blob pack: promoted staged pack-v1.next before mapping"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            path = %next_path.display(),
                            "pipeline blob pack: could not promote pack-v1.next; keeping previous pack"
                        );
                    }
                }
            } else {
                tracing::warn!(
                    path = %next_path.display(),
                    "pipeline blob pack: discarding damaged pack-v1.next"
                );
                let _ = std::fs::remove_file(&next_path);
            }
        }

        if !pack_path.is_file() {
            return None;
        }

        let pack_mtime = std::fs::metadata(&pack_path)
            .ok()
            .and_then(|m| m.modified().ok());

        let mapped = match MappedFile::open(&pack_path) {
            Ok(mapped) => mapped,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %pack_path.display(),
                    "pipeline blob pack: could not map pack-v1.bin; falling back to loose files"
                );
                return None;
            }
        };

        // Reuse the already-verified `pack-v1.next` index when the promoted file's
        // length and header match, avoiding a redundant multi-MB BLAKE3 pass.
        let index = match promoted_index {
            Some((expected_len, expected_hdr, entries))
                if mapped.as_slice().len() as u64 == expected_len
                    && mapped.as_slice().get(..HEADER_LEN) == Some(&expected_hdr[..]) =>
            {
                let mut map = HashMap::with_capacity(entries.len());
                for (name, entry) in entries {
                    map.insert(name, entry);
                }
                Some(map)
            }
            _ => parse_and_validate_slice(mapped.as_slice()),
        };
        let Some(index) = index else {
            tracing::warn!(
                path = %pack_path.display(),
                "pipeline blob pack: rejected corrupted or truncated pack-v1.bin; falling back to loose files"
            );
            return None;
        };

        let pack = Self {
            mapped,
            index,
            rejected: RwLock::new(HashSet::new()),
            has_rejected: AtomicBool::new(false),
            trimmed: AtomicBool::new(false),
            pack_mtime,
            reconciled: AtomicBool::new(false),
            reconcile_started: AtomicBool::new(false),
        };

        tracing::info!(
            entries = pack.len(),
            pack_mb = format_args!("{:.1}", pack.byte_len() as f64 / 1e6),
            path = %pack_path.display(),
            "pipeline blob pack: memory-mapped read-only pack"
        );
        Some(pack)
    }

    /// Synchronous open + reconcile helper used by unit tests.
    #[cfg(test)]
    pub(super) fn open(entries_dir: &Path) -> Option<Self> {
        let pack = Self::open_mapped(entries_dir)?;
        let _ = pack.reconcile_loose_files(entries_dir, 1, |_| {});
        Some(pack)
    }

    pub(super) fn is_reconciled(&self) -> bool {
        self.reconciled.load(Ordering::Acquire)
    }

    pub(super) fn claim_reconcile(&self) -> bool {
        !self.reconcile_started.swap(true, Ordering::AcqRel)
    }

    /// On-demand override check used ONLY while background reconciliation is
    /// still running: ensures a newer replacement loose file written after a
    /// driver refusal always shadows its stale pack entry immediately, without
    /// opening older duplicate loose files folded into `pack-v1.bin`.
    pub(super) fn loose_overrides_entry(&self, entries_dir: &Path, name: &str) -> bool {
        let Some(key) = name_key(name) else {
            return false;
        };
        if self.is_rejected(&key) {
            return true;
        }
        let Some(&entry) = self.index.get(&key) else {
            return false;
        };
        let path = super::path_of(entries_dir, name);
        let Ok(meta) = std::fs::metadata(&path) else {
            return false;
        };
        let expected_file_len = u64::from(entry.len) + super::HEADER as u64;
        if meta.len() == expected_file_len
            && let (Some(pack_t), Ok(loose_t)) = (self.pack_mtime, meta.modified())
            && loose_t
                .checked_add(Duration::from_secs(2))
                .is_some_and(|t| t < pack_t)
        {
            return false;
        }
        if inspect_loose_header(&path, u64::from(entry.len), &entry.blake3)
            == LooseHeaderStatus::ValidOther
        {
            self.invalidate_key(key);
            return true;
        }
        false
    }

    /// Reconciles loose `blobs/<xx>/<rest>` files against this mapped pack in
    /// streaming per-bucket passes: exact duplicate loose files already stored
    /// in `pack-v1.bin` are pruned (even across interrupted promotions), while
    /// newer differing replacement loose files shadow their stale pack entry.
    pub(super) fn reconcile_loose_files(
        &self,
        entries_dir: &Path,
        max_threads: usize,
        on_removed: impl Fn(&[u8; 32]) + Sync,
    ) -> (usize, usize) {
        let Ok(dir_entries) = std::fs::read_dir(entries_dir) else {
            self.reconciled.store(true, Ordering::Release);
            return (0, 0);
        };
        let mut buckets: Vec<([u8; 2], PathBuf)> = Vec::new();
        for bucket in dir_entries.flatten() {
            if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let prefix_os = bucket.file_name();
            let Some(prefix) = prefix_os.to_str() else {
                continue;
            };
            let pb = prefix.as_bytes();
            if pb.len() != 2 || !pb.iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            buckets.push((
                [pb[0].to_ascii_lowercase(), pb[1].to_ascii_lowercase()],
                bucket.path(),
            ));
        }

        let next = AtomicUsize::new(0);
        let removed = AtomicUsize::new(0);
        let overridden = AtomicUsize::new(0);
        let run_worker = || {
            #[cfg(windows)]
            struct BgIoGuard(bool);
            #[cfg(windows)]
            impl Drop for BgIoGuard {
                fn drop(&mut self) {
                    if self.0 {
                        use windows_sys::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
                        };
                        // SAFETY: current thread handle is always valid; balances `THREAD_MODE_BACKGROUND_BEGIN`.
                        unsafe {
                            let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
                        }
                    }
                }
            }
            #[cfg(windows)]
            let _bg = {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
                };
                // Drop both CPU and I/O priority when running asynchronously so
                // background loose-file pruning never contends with DirectStorage
                // or shader compilation.
                // SAFETY: current thread handle is always valid.
                let ok = max_threads > 1 && unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0
                };
                BgIoGuard(ok)
            };

            let mut local_removed = 0usize;
            let mut local_overridden = 0usize;
            while let Some((prefix, bucket_path)) = buckets.get(next.fetch_add(1, Ordering::Relaxed)) {
                let Ok(files) = std::fs::read_dir(bucket_path) else {
                    continue;
                };
                for file in files.flatten() {
                    if !file.file_type().is_ok_and(|t| t.is_file()) {
                        continue;
                    }
                    let suffix_os = file.file_name();
                    let Some(suffix) = suffix_os.to_str() else {
                        continue;
                    };
                    let sb = suffix.as_bytes();
                    if sb.len() != 30 || !sb.iter().all(u8::is_ascii_hexdigit) {
                        continue;
                    }
                    let mut key = [0u8; 32];
                    key[0] = prefix[0];
                    key[1] = prefix[1];
                    for (dst, &src) in key[2..].iter_mut().zip(sb) {
                        *dst = src.to_ascii_lowercase();
                    }
                    let Some(&entry) = self.index.get(&key) else {
                        continue;
                    };
                    let path = file.path();
                    match inspect_loose_header(&path, u64::from(entry.len), &entry.blake3) {
                        LooseHeaderStatus::Matches => {
                            if std::fs::remove_file(&path).is_ok() {
                                local_removed += 1;
                                on_removed(&key);
                            }
                        }
                        LooseHeaderStatus::ValidOther => {
                            self.invalidate_key(key);
                            local_overridden += 1;
                        }
                        LooseHeaderStatus::Invalid => {}
                    }
                }
            }
            removed.fetch_add(local_removed, Ordering::Relaxed);
            overridden.fetch_add(local_overridden, Ordering::Relaxed);
        };

        let threads = max_threads.clamp(1, 4).min(buckets.len().max(1));
        if threads <= 1 {
            run_worker();
        } else {
            std::thread::scope(|scope| {
                for _ in 1..threads {
                    let _ = std::thread::Builder::new()
                        .name("victory-pack-reconcile".into())
                        .spawn_scoped(scope, &run_worker);
                }
                run_worker();
            });
        }
        self.reconciled.store(true, Ordering::Release);
        (removed.load(Ordering::Relaxed), overridden.load(Ordering::Relaxed))
    }

    pub(super) fn len(&self) -> usize {
        self.index.len()
    }

    pub(super) fn byte_len(&self) -> usize {
        self.mapped.as_slice().len()
    }

    fn is_rejected(&self, key: &[u8; 32]) -> bool {
        if !self.has_rejected.load(Ordering::Acquire) {
            return false;
        }
        self.rejected
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    fn invalidate_key(&self, key: [u8; 32]) {
        self.rejected
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key);
        self.has_rejected.store(true, Ordering::Release);
    }

    /// Marks `name` as invalidated for the remainder of this session so
    /// subsequent lookups skip the stale or damaged pack entry and fall back
    /// to any newly written loose replacement.
    pub(super) fn invalidate(&self, name: &str) {
        if let Some(key) = name_key(name) {
            self.invalidate_key(key);
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        let Some(key) = name_key(name) else {
            return false;
        };
        !self.is_rejected(&key) && self.index.contains_key(&key)
    }

    fn lookup_slice(&self, key: &[u8; 32], verify_hash: bool) -> Option<&[u8]> {
        if self.is_rejected(key) {
            return None;
        }
        let entry = *self.index.get(key)?;
        let start = usize::try_from(entry.offset).ok()?;
        let end = start.checked_add(entry.len as usize)?;
        let slice = self.mapped.as_slice().get(start..end)?;
        prefetch_range(slice);
        if verify_hash && blake3::hash(slice).as_bytes() != &entry.blake3 {
            self.invalidate_key(*key);
            tracing::warn!("pipeline blob pack: per-entry BLAKE3 mismatch; falling back to loose file");
            return None;
        }
        Some(slice)
    }

    /// Zero-copy O(1) lookup returning a `&'static [u8]` directly into the
    /// process-lifetime read-only memory mapping (`PACK` is never unmapped).
    pub(super) fn lookup_mapped(&'static self, name: &str, verify_hash: bool) -> Option<&'static [u8]> {
        let key = name_key(name)?;
        self.lookup_slice(&key, verify_hash)
    }

    /// O(1) lookup from the memory-mapped pack, verifying the entry's BLAKE3
    /// digest before returning the blob bytes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn lookup(&self, name: &str) -> Option<Vec<u8>> {
        let key = name_key(name)?;
        self.lookup_slice(&key, true).map(<[u8]>::to_vec)
    }

    /// Verifies that `name` exists in the pack and its payload matches its
    /// recorded BLAKE3 digest without copying the payload.
    pub(super) fn valid_entry(&self, name: &str) -> bool {
        name_key(name).and_then(|key| self.lookup_slice(&key, true)).is_some()
    }

    /// Claims the one-shot post-startup working-set trim.
    pub(super) fn claim_trim(&self) -> bool {
        !self.trimmed.swap(true, Ordering::AcqRel)
    }

    /// Hints Windows (`VirtualUnlock`) to page out warm-read pack pages once
    /// startup preparation completes.
    pub(super) fn trim_working_set(&self) {
        self.mapped.trim_working_set();
    }
}

/// Summary of a loose-to-pack compaction pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CompactStats {
    pub(super) entries: usize,
    pub(super) from_pack: usize,
    pub(super) from_loose: usize,
    pub(super) bytes: u64,
    pub(super) deferred_to_next: bool,
    pub(super) loose_removed: usize,
}

fn scan_loose_files(entries_dir: &Path) -> BTreeMap<[u8; 32], PathBuf> {
    let mut found = BTreeMap::new();
    let Ok(buckets) = std::fs::read_dir(entries_dir) else {
        return found;
    };
    for bucket in buckets.flatten() {
        if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let prefix_os = bucket.file_name();
        let Some(prefix) = prefix_os.to_str() else {
            continue;
        };
        if prefix.len() != 2 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(bucket.path()) else {
            continue;
        };
        for file in files.flatten() {
            if !file.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let suffix_os = file.file_name();
            let Some(suffix) = suffix_os.to_str() else {
                continue;
            };
            if suffix.len() != 30 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let mut key = [0u8; 32];
            for (dst, src) in key[..2].iter_mut().zip(prefix.bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            for (dst, src) in key[2..].iter_mut().zip(suffix.bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            found.insert(key, file.path());
        }
    }
    found
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LooseHeaderStatus {
    Matches,
    ValidOther,
    Invalid,
}

fn inspect_loose_header(path: &Path, expected_len: u64, expected_blake3: &[u8; 32]) -> LooseHeaderStatus {
    let Ok(mut file) = File::open(path) else {
        return LooseHeaderStatus::Invalid;
    };
    let Ok(meta) = file.metadata() else {
        return LooseHeaderStatus::Invalid;
    };
    let mut hdr = [0u8; super::HEADER];
    if file.read_exact(&mut hdr).is_err() || &hdr[..8] != super::TAG {
        return LooseHeaderStatus::Invalid;
    }
    let len = u64::from_le_bytes(hdr[8..16].try_into().unwrap_or_default());
    if len == 0 || meta.len().checked_sub(super::HEADER as u64) != Some(len) {
        return LooseHeaderStatus::Invalid;
    }
    if len == expected_len && hdr[16..super::HEADER] == expected_blake3[..16] {
        LooseHeaderStatus::Matches
    } else {
        LooseHeaderStatus::ValidOther
    }
}

fn loose_header_matches(path: &Path, expected_len: u64, expected_blake3: &[u8; 32]) -> bool {
    inspect_loose_header(path, expected_len, expected_blake3) == LooseHeaderStatus::Matches
}

/// Folds loose `blobs/<xx>/<rest>` files and existing valid pack entries into
/// `<entries_dir>/pack-v1.tmp` and publishes the result atomically.
///
/// Loose files always override existing pack entries with the same name. When
/// `defer_to_next` is true (used during live sessions so neither an active
/// Windows mmap nor mid-session loose lookups are disrupted), the new pack is
/// published as `pack-v1.next` for promotion on the next startup and loose
/// files are kept intact. When `defer_to_next` is false, `pack-v1.bin` is
/// replaced directly (falling back to `pack-v1.next` if locked) and folded
/// loose files are removed once `pack-v1.bin` is in place.
pub(super) fn compact_loose(entries_dir: &Path, defer_to_next: bool) -> io::Result<CompactStats> {
    let loose = scan_loose_files(entries_dir);
    if loose.is_empty() {
        return Ok(CompactStats::default());
    }

    let pack_path = entries_dir.join(PACK_FILE);
    let next_path = entries_dir.join(PACK_NEXT);
    let tmp_path = entries_dir.join(PACK_TMP);

    // Prefer an already-staged `pack-v1.next` as the merge base so multiple
    // compactions in one session accumulate rather than dropping prior work.
    let base_pack = read_pack_index(&next_path)
        .map(|entries| (next_path.clone(), entries))
        .or_else(|| read_pack_index(&pack_path).map(|entries| (pack_path.clone(), entries)));

    let write_result = (|| -> io::Result<(CompactStats, Vec<(PathBuf, u64, [u8; 32])>)> {
        let tmp_file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(8 << 20, tmp_file);
        writer.write_all(&[0u8; HEADER_LEN])?;

        let est = loose.len() + base_pack.as_ref().map_or(0, |(_, e)| e.len());
        let mut records: Vec<([u8; 32], PackEntry)> = Vec::with_capacity(est);
        let mut written_loose: HashSet<[u8; 32]> = HashSet::with_capacity(loose.len());
        let mut folded_loose: Vec<(PathBuf, u64, [u8; 32])> = Vec::with_capacity(loose.len());
        let mut offset = HEADER_LEN as u64;
        let mut from_pack = 0usize;
        let mut from_loose = 0usize;
        let mut copy_buf = Vec::new();

        // Write validated loose blobs first so a corrupt or unreadable loose
        // file never discards a valid entry in the base pack.
        for (key, path) in loose {
            let Ok(raw) = std::fs::read(&path) else {
                continue;
            };
            let Some((payload, hash)) = super::validated_payload_with_hash(&raw) else {
                continue;
            };
            let Ok(len) = u32::try_from(payload.len()) else {
                continue;
            };
            if len == 0 {
                continue;
            }
            writer.write_all(payload)?;
            records.push((key, PackEntry { offset, len, blake3: hash }));
            offset = offset.checked_add(u64::from(len)).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "pack offset overflow")
            })?;
            written_loose.insert(key);
            folded_loose.push((path, u64::from(len), hash));
            from_loose += 1;
        }

        if let Some((base_path, mut base_entries)) = base_pack {
            // Retain base entries not superseded by a validated loose file,
            // propagating I/O errors so transient locks abort compaction instead
            // of publishing a truncated pack.
            base_entries.retain(|(key, _)| !written_loose.contains(key));
            base_entries.sort_unstable_by_key(|(_, entry)| entry.offset);
            let mut base_file = std::io::BufReader::with_capacity(4 << 20, File::open(&base_path)?);
            let mut cur_pos: u64 = 0;
            for (key, entry) in base_entries {
                if entry.offset != cur_pos {
                    base_file.seek(SeekFrom::Start(entry.offset))?;
                    cur_pos = entry.offset;
                }
                let need = entry.len as usize;
                copy_buf.clear();
                if copy_buf.capacity() < need {
                    copy_buf.reserve(need);
                }
                base_file.by_ref().take(u64::from(entry.len)).read_to_end(&mut copy_buf)?;
                if copy_buf.len() != need {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                cur_pos = cur_pos.saturating_add(u64::from(entry.len));
                if blake3::hash(&copy_buf).as_bytes() != &entry.blake3 {
                    continue;
                }
                writer.write_all(&copy_buf)?;
                records.push((
                    key,
                    PackEntry {
                        offset,
                        len: entry.len,
                        blake3: entry.blake3,
                    },
                ));
                offset = offset.checked_add(u64::from(entry.len)).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "pack offset overflow")
                })?;
                from_pack += 1;
            }
        }

        if records.is_empty() {
            drop(writer);
            let _ = std::fs::remove_file(&tmp_path);
            return Ok((CompactStats::default(), Vec::new()));
        }

        let entry_count = u32::try_from(records.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "blob pack entry count overflow")
        })?;
        let index_offset = offset;
        let header = encode_header(entry_count, index_offset);

        let mut footer_hasher = blake3::Hasher::new();
        footer_hasher.update(&header);
        for (key, entry) in &records {
            let rec = encode_record(key, *entry);
            footer_hasher.update(&rec);
            writer.write_all(&rec)?;
        }
        writer.write_all(footer_hasher.finalize().as_bytes())?;

        let mut file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.flush()?;
        file.sync_data()?;
        drop(file);

        let total_bytes = index_offset
            .saturating_add(u64::from(entry_count).saturating_mul(RECORD_LEN as u64))
            .saturating_add(FOOTER_LEN as u64);
        Ok((
            CompactStats {
                entries: records.len(),
                from_pack,
                from_loose,
                bytes: total_bytes,
                deferred_to_next: false,
                loose_removed: 0,
            },
            folded_loose,
        ))
    })();

    let (mut stats, folded_loose) = match write_result {
        Ok(res) => res,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    };
    if stats.entries == 0 {
        return Ok(stats);
    }

    if defer_to_next {
        if let Err(e) = std::fs::rename(&tmp_path, &next_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        stats.deferred_to_next = true;
    } else {
        match std::fs::rename(&tmp_path, &pack_path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&next_path);
                for (path, len, hash) in &folded_loose {
                    if loose_header_matches(path, *len, hash)
                        && std::fs::remove_file(path).is_ok()
                    {
                        stats.loose_removed += 1;
                    }
                }
            }
            Err(_) => {
                if let Err(e) = std::fs::rename(&tmp_path, &next_path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(e);
                }
                stats.deferred_to_next = true;
            }
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_entries_dir(label: &str) -> io::Result<PathBuf> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "victory-pack-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn write_pack(path: &Path, items: &[(&str, &[u8])]) -> io::Result<()> {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; HEADER_LEN]);
        let mut records = Vec::with_capacity(items.len());
        let mut offset = HEADER_LEN as u64;
        for (name, payload) in items {
            let key = name_key(name).expect("valid 32-hex blob name");
            let hash = *blake3::hash(payload).as_bytes();
            let len = u32::try_from(payload.len()).expect("payload fits u32");
            data.extend_from_slice(payload);
            records.push((key, PackEntry { offset, len, blake3: hash }));
            offset += u64::from(len);
        }
        let header = encode_header(records.len() as u32, offset);
        data[..HEADER_LEN].copy_from_slice(&header);
        let mut footer_hasher = blake3::Hasher::new();
        footer_hasher.update(&header);
        for (key, entry) in &records {
            let rec = encode_record(key, *entry);
            footer_hasher.update(&rec);
            data.extend_from_slice(&rec);
        }
        data.extend_from_slice(footer_hasher.finalize().as_bytes());
        std::fs::write(path, data)
    }

    fn write_loose_blob(entries_dir: &Path, name: &str, payload: &[u8]) -> io::Result<PathBuf> {
        let path = super::super::path_of(entries_dir, name);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut buf = Vec::with_capacity(super::super::HEADER + payload.len());
        buf.extend_from_slice(&super::super::header(payload));
        buf.extend_from_slice(payload);
        std::fs::write(&path, buf)?;
        Ok(path)
    }

    #[test]
    fn round_trip_write_mmap_read_and_trim() -> io::Result<()> {
        let dir = temp_entries_dir("roundtrip")?;
        let k1 = "0102030405060708090a0b0c0d0e0f10";
        let k2 = "ffeeddccbbaa99887766554433221100";
        let big: Vec<u8> = (0usize..(96 * 1024))
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        write_pack(&dir.join(PACK_FILE), &[(k1, b"small-pso-blob"), (k2, &big)])?;

        {
            let pack = BlobPack::open(&dir).expect("valid pack opens");
            assert_eq!(pack.len(), 2);
            assert!(pack.contains(k1));
            assert!(pack.contains(&k1.to_ascii_uppercase()));
            assert!(pack.valid_entry(k1));
            assert_eq!(pack.lookup(k1).as_deref(), Some(b"small-pso-blob".as_slice()));
            assert_eq!(pack.lookup(k2).as_deref(), Some(big.as_slice()));
            assert_eq!(pack.lookup("deadbeef000000000000000000000000"), None);
            assert_eq!(pack.lookup("not-a-hex-name"), None);

            // Trimming working set keeps the mapping valid for later faults.
            assert!(pack.claim_trim());
            assert!(!pack.claim_trim());
            pack.trim_working_set();
            assert_eq!(pack.lookup(k1).as_deref(), Some(b"small-pso-blob".as_slice()));
            assert_eq!(pack.lookup(k2).as_deref(), Some(big.as_slice()));

            // Session invalidation hides a refused entry while preserving others.
            pack.invalidate(k1);
            assert!(!pack.contains(k1));
            assert_eq!(pack.lookup(k1), None);
            assert_eq!(pack.lookup(k2).as_deref(), Some(big.as_slice()));
        }

        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn corrupted_footer_and_truncated_pack_are_rejected() -> io::Result<()> {
        let dir = temp_entries_dir("bad-footer")?;
        let pack_path = dir.join(PACK_FILE);
        let k1 = "11111111111111111111111111111111";
        write_pack(&pack_path, &[(k1, b"valid-payload")])?;
        let original = std::fs::read(&pack_path)?;

        // Flip a bit in the 32-byte footer.
        let mut bad_footer = original.clone();
        *bad_footer.last_mut().unwrap() ^= 0x80;
        std::fs::write(&pack_path, &bad_footer)?;
        assert!(BlobPack::open(&dir).is_none());

        // Flip a bit in the magic header.
        let mut bad_magic = original.clone();
        bad_magic[0] ^= 0x01;
        std::fs::write(&pack_path, &bad_magic)?;
        assert!(BlobPack::open(&dir).is_none());

        // Append trailing garbage beyond the footer.
        let mut trailing = original.clone();
        trailing.push(0x42);
        std::fs::write(&pack_path, &trailing)?;
        assert!(BlobPack::open(&dir).is_none());

        // Truncate by 1 byte.
        std::fs::write(&pack_path, &original[..original.len() - 1])?;
        assert!(BlobPack::open(&dir).is_none());

        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn corrupted_entry_blake3_is_rejected_on_lookup() -> io::Result<()> {
        let dir = temp_entries_dir("bad-entry")?;
        let pack_path = dir.join(PACK_FILE);
        let k1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let k2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        write_pack(&pack_path, &[(k1, b"first-blob-data"), (k2, b"second-blob-data")])?;

        // Corrupt a single payload byte of k1 (data starts right after HEADER_LEN).
        let mut bytes = std::fs::read(&pack_path)?;
        bytes[HEADER_LEN + 2] ^= 0x55;
        std::fs::write(&pack_path, bytes)?;

        {
            let pack = BlobPack::open(&dir).expect("header and index footer are still valid");
            assert_eq!(pack.lookup(k1), None);
            assert!(!pack.contains(k1), "corrupted entry is masked after mismatch");
            assert_eq!(pack.lookup(k2).as_deref(), Some(b"second-blob-data".as_slice()));
        }

        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn pack_next_is_promoted_on_open_and_corrupt_next_is_discarded() -> io::Result<()> {
        let dir = temp_entries_dir("promote-next")?;
        let k1 = "10000000000000000000000000000001";
        let k2 = "20000000000000000000000000000002";

        write_pack(&dir.join(PACK_FILE), &[(k1, b"old-v1")])?;
        write_pack(&dir.join(PACK_NEXT), &[(k1, b"new-v2"), (k2, b"added-v2")])?;

        {
            let pack = BlobPack::open(&dir).expect("promoted pack opens");
            assert!(!dir.join(PACK_NEXT).exists(), "pack-v1.next was promoted");
            assert_eq!(pack.lookup(k1).as_deref(), Some(b"new-v2".as_slice()));
            assert_eq!(pack.lookup(k2).as_deref(), Some(b"added-v2".as_slice()));
        }

        // A corrupt pack-v1.next must be discarded without clobbering pack-v1.bin.
        std::fs::write(dir.join(PACK_NEXT), b"VICPK001-corrupted-staged-pack")?;
        {
            let pack = BlobPack::open(&dir).expect("existing pack-v1.bin survives corrupt next");
            assert!(!dir.join(PACK_NEXT).exists());
            assert_eq!(pack.lookup(k1).as_deref(), Some(b"new-v2".as_slice()));
            assert_eq!(pack.lookup(k2).as_deref(), Some(b"added-v2".as_slice()));
        }

        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn compact_loose_merges_and_defers_safely_while_mapped() -> io::Result<()> {
        let dir = temp_entries_dir("compact")?;
        let k1 = "0a000000000000000000000000000001";
        let k2 = "0b000000000000000000000000000002";
        let k3 = "0c000000000000000000000000000003";
        let k4 = "0d000000000000000000000000000004";
        let bad = "0e000000000000000000000000000005";

        let p1 = write_loose_blob(&dir, k1, b"blob-one")?;
        let p2 = write_loose_blob(&dir, k2, b"blob-two")?;
        let p3 = write_loose_blob(&dir, k3, b"blob-three")?;
        // Damaged loose blob and a temporary file must be ignored cleanly.
        let p_bad = super::super::path_of(&dir, bad);
        std::fs::create_dir_all(p_bad.parent().unwrap())?;
        std::fs::write(&p_bad, [0u8; super::super::HEADER + 8])?;
        let tmp_unrelated = dir.join("0a").join("000000000000000000000000000009.1.tmp");
        std::fs::write(&tmp_unrelated, b"in-flight")?;

        let stats = compact_loose(&dir, false)?;
        assert_eq!(stats.entries, 3);
        assert_eq!(stats.from_pack, 0);
        assert_eq!(stats.from_loose, 3);
        assert!(!stats.deferred_to_next);
        assert_eq!(stats.loose_removed, 3);
        assert!(!p1.exists() && !p2.exists() && !p3.exists());
        assert!(tmp_unrelated.exists());

        // Map pack-v1.bin, then compact new + replacement loose files via pack-v1.next.
        let p1_new = write_loose_blob(&dir, k1, b"blob-one-replaced")?;
        let p4 = write_loose_blob(&dir, k4, b"blob-four")?;
        {
            let live_pack = BlobPack::open(&dir).expect("initial pack opens");
            assert_eq!(
                live_pack.lookup(k1),
                None,
                "newer loose replacement blob must shadow stale pack-v1.bin entry"
            );

            let staged = compact_loose(&dir, true)?;
            assert_eq!(staged.entries, 4);
            assert_eq!(staged.from_pack, 2);
            assert_eq!(staged.from_loose, 2);
            assert!(staged.deferred_to_next);
            assert_eq!(staged.loose_removed, 0);
            assert!(dir.join(PACK_NEXT).is_file());
            assert!(p1_new.exists() && p4.exists(), "loose files stay until promotion");
            assert_eq!(live_pack.lookup(k2).as_deref(), Some(b"blob-two".as_slice()));
        }

        // Next startup promotes pack-v1.next and prunes the now-redundant loose files.
        {
            let next_pack = BlobPack::open(&dir).expect("promoted pack opens");
            assert!(!dir.join(PACK_NEXT).exists());
            assert!(!p1_new.exists() && !p4.exists());
            assert_eq!(next_pack.len(), 4);
            assert_eq!(next_pack.lookup(k1).as_deref(), Some(b"blob-one-replaced".as_slice()));
            assert_eq!(next_pack.lookup(k2).as_deref(), Some(b"blob-two".as_slice()));
            assert_eq!(next_pack.lookup(k3).as_deref(), Some(b"blob-three".as_slice()));
            assert_eq!(next_pack.lookup(k4).as_deref(), Some(b"blob-four".as_slice()));
        }

        std::fs::remove_dir_all(&dir)
    }

    #[test]
    fn open_mapped_defers_reconcile_while_detecting_overrides_immediately() -> io::Result<()> {
        let dir = temp_entries_dir("open-mapped")?;
        let k_same = "1a000000000000000000000000000001";
        let k_new = "1b000000000000000000000000000002";
        write_pack(
            &dir.join(PACK_FILE),
            &[(k_same, b"identical-payload"), (k_new, b"stale-payload")],
        )?;
        let p_same = write_loose_blob(&dir, k_same, b"identical-payload")?;
        let p_new = write_loose_blob(&dir, k_new, b"fresh-replacement")?;

        let pack = BlobPack::open_mapped(&dir).expect("pack maps immediately");
        assert!(!pack.is_reconciled());
        assert!(p_same.exists() && p_new.exists(), "open_mapped must not block pruning loose files");

        // Before background reconcile runs, on-demand override detection shadows stale entries
        // while keeping exact-matching duplicates on the fast mapped path.
        assert!(!pack.loose_overrides_entry(&dir, k_same));
        assert_eq!(pack.lookup(k_same).as_deref(), Some(b"identical-payload".as_slice()));
        assert!(pack.loose_overrides_entry(&dir, k_new));
        assert_eq!(pack.lookup(k_new), None);

        // Background reconcile prunes exact duplicates and marks the pack reconciled.
        let removed_keys = AtomicUsize::new(0);
        let (removed, overridden) = pack.reconcile_loose_files(&dir, 2, |_| {
            removed_keys.fetch_add(1, Ordering::Relaxed);
        });
        assert!(pack.is_reconciled());
        assert_eq!(removed, 1);
        assert_eq!(removed_keys.load(Ordering::Relaxed), 1);
        assert_eq!(overridden, 1);
        assert!(!p_same.exists());
        assert!(p_new.exists());
        drop(pack);

        std::fs::remove_dir_all(&dir)
    }
}
