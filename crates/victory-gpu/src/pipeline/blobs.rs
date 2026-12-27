//! Compiled host pipelines kept on disk, one cached blob each.
//!
//! Each host pipeline's own cache, `GetCachedBlob`, is kept in a file of
//! its own, named by a hash of all that its host description holds
//! ([`name`]: kind, root signature, the translated shaders' code, which
//! changes when a translation does, and the graphics state), and handed
//! back at creation as `D3D12_CACHED_PIPELINE_STATE`. A pipeline is
//! written once, when it is made, and nothing written is written again.
//!
//! The host's pipeline library, which this replaced, is written whole at
//! every save: 5.35 GB with the pipelines of earlier translations in it,
//! over 79 s under Proton, and a run that ended before a save did lost all
//! it had compiled (two runs compiled the same 2,500 one after
//! the other).
//!
//! - An entry is `blobs/<first two hex digits>/<the rest>` beside the
//!   library's file: a header of ours (a tag, the blob's length and a hash
//!   of it), then the host's blob. A file that is short, of another tag or
//!   whose hash does not match is counted as damaged and taken as absent.
//! - Entries are written by sharded workers (at the compiling workers'
//!   priority while the title is held for its pipelines, below normal in
//!   play), to a temporary name and renamed when complete: a
//!   file under an entry's name is always whole. The locks shared with
//!   creation are the map of blobs still queued, held for a lookup, an
//!   insert or a removal and never over a disk call, and the count of
//!   bytes queued ([`ByteGate`]), which a pipeline worker waits on, before
//!   it takes the map, while the queue is full (at most 256 MiB, or an
//!   eighth of the commit headroom); a title thread does not wait, and its
//!   blob is then not kept. What the queue holds
//!   when the process is killed is lost and compiled again by the next run.
//! - The host refuses a blob of another adapter, driver or vkd3d-proton
//!   build (`D3D12_ERROR_ADAPTER_NOT_FOUND`, `D3D12_ERROR_DRIVER_VERSION_MISMATCH`,
//!   also for a blob it finds damaged) or of another description
//!   (`E_INVALIDARG`): vkd3d-proton's `d3d12_cached_pipeline_state_validate`.
//!   The pipeline is then created without it, the code counted, and the
//!   entry replaced.
//!   Under vkd3d-proton each such host has a folder of its own
//!   ([`vkd3d_host`]), so only a blob it finds damaged is refused there.
//! - Under vkd3d-proton a pipeline made without a library has a
//!   `VkPipelineCache` of its own, and its blob holds that cache's data and
//!   the pipeline's SPIR-V, while vkd3d-proton keeps no cache of its own
//!   ([`prepare_host`]); with its own cache a blob holds no driver data.
//! - The list of the title's creations (`created`) is appended to by the
//!   writer (at most every 20 s, from the sweep), and at the end.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicBool, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Graphics::Direct3D12::*;

#[path = "pack.rs"]
mod pack;

/// The cache's folder for pipelines: the entries in `blobs/` under it, the
/// lists of the title's creations (`super::created`) beside them.
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keeps compiled pipelines and the lists of the title's creations in
/// `dir` from now on.
pub fn use_pipeline_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
    crate::host::register_tdr_recorder(record_tdr_marker);
    // Warm `PACK` FIRST, then `DISK_INDEX` asynchronously so the first cold
    // gameplay PSO miss (e.g. a late emote VFX shader) never blocks on
    // `BlobPack::open` or a 256-dir scan, and `DISK_INDEX` never records
    // duplicate loose files pruned during `pack-v1.next` promotion.
    static INDEX_WARMED: AtomicBool = AtomicBool::new(false);
    if !INDEX_WARMED.swap(true, Relaxed) {
        let _ = std::thread::Builder::new()
            .name("victory-blob-index".into())
            .spawn(|| {
                if let Some(dir) = entries() {
                    let _ = pack_store(dir);
                    let _ = disk_index(dir);
                }
            });
    }
}

/// The folder they are kept in, if any.
pub(crate) fn dir() -> Option<&'static PathBuf> {
    DIR.get()
}

/// The entries' folder: one of its own with the GPU capture library in
/// the process, which the host takes no other run's pipelines with
/// (`crate::pix`), and under vkd3d-proton one for each host the blobs are
/// made for ([`vkd3d_host`]).
fn entries() -> Option<&'static Path> {
    static ENTRIES: OnceLock<PathBuf> = OnceLock::new();
    let dir = DIR.get()?;
    Some(
        ENTRIES
            .get_or_init(|| {
                if crate::pix::capturing() {
                    dir.join("blobs-pix")
                } else if let Some(host) = vkd3d_host() {
                    dir.join(format!("blobs-{host}"))
                } else {
                    dir.join("blobs")
                }
            })
            .as_path(),
    )
}

/// Under vkd3d-proton, what it takes a cached blob by, as 16 hex digits:
/// a hash of the blob header's version, vendor and device, its build, its
/// shader interface key and the driver's cache UUID
/// (`struct vkd3d_pipeline_blob`, `d3d12_cached_pipeline_state_validate`:
/// a blob that differs in one of them is refused), read from the blob of
/// a pipeline of our own (`crate::indirect::own_pipeline`). `None` on
/// Windows, where a blob's layout is the driver's own, and if that
/// pipeline or its blob is not to be had.
///
/// The entries of each such host are in a folder of their own, so a run
/// of one neither is refused the other's nor writes its own over them:
/// the interface key differs by `VKD3D_CONFIG` (`fault`,
/// `descriptor_qa_checks`) and by the extensions left to vkd3d-proton
/// (`VKD3D_DISABLE_EXTENSIONS`), the UUID by driver version. In one folder,
/// 818 compute pipelines of one run were refused the blobs an earlier run
/// of another interface key had written under their names, and compiled
/// for 5 s each at the load.
fn vkd3d_host() -> Option<&'static str> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| {
        if !crate::host::on_wine() {
            return None;
        }
        let Some(pso) = crate::indirect::own_pipeline() else {
            tracing::warn!("pipeline blobs: no pipeline of ours to read the host from, the entries are in `blobs`");
            return None;
        };
        // SAFETY: a live pipeline; the header is copied out before the blob is let go.
        let header = unsafe { pso.GetCachedBlob() }.ok().and_then(|blob| {
            // SAFETY: the blob's own bytes, alive until it is released.
            let bytes =
                unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
            // Version, vendor, device (12 bytes), a checksum of the
            // contents (4), then build, interface key and UUID (32).
            (bytes.len() >= 48).then(|| [&bytes[..12], &bytes[16..48]].concat())
        });
        let Some(header) = header else {
            tracing::warn!("pipeline blobs: no cached blob of our own pipeline to read the host from, the entries are in `blobs`");
            return None;
        };
        // FNV-1a, 64 bits.
        let hash = header.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap_or_default());
        let host = format!("{hash:016x}");
        tracing::info!(
            folder = %format!("blobs-{host}"),
            build = %format!("{:x}", word(12)),
            interface_key = %format!("{:x}", word(20)),
            cache_uuid = %header[28..44].iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "pipeline blobs: this host's entries (vkd3d-proton's build, its shader interface key and the driver's cache UUID)"
        );
        Some(host)
    })
    .as_deref()
}

/// Appends the title's creations the list on disk lacks
/// (`super::created::save`), and says so.
pub(crate) fn save_created() {
    static CREATED_SAVE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = CREATED_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match super::created::save() {
        Some(Ok((new, listed))) if new > 0 => {
            tracing::debug!(new, listed, "pipeline creations: listed for the next start")
        }
        Some(Err(e)) => tracing::warn!(error = %e, "pipeline creations: the list for the next start is not saved"),
        _ => {}
    }
    match super::manifest::flush() {
        Some(Ok(entries)) => tracing::debug!(entries, "pipeline warm manifest: saved for the next start"),
        Some(Err(e)) => tracing::warn!(error = %e, "pipeline warm manifest: not saved"),
        None => {}
    }
    maybe_compact_pack();
}

const TDR_MARKER_FILE: &str = "tdr-recovery.marker";
const DEFAULT_TDR_PURGE_SECS: u64 = 1800;

fn parse_tdr_purge_secs(val: Option<&str>) -> Duration {
    let secs = val
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_TDR_PURGE_SECS);
    Duration::from_secs(secs)
}

fn tdr_purge_window() -> Duration {
    parse_tdr_purge_secs(std::env::var("VICTORY_TDR_PURGE_SECS").ok().as_deref())
}

fn tdr_purge_enabled() -> bool {
    crate::enabled_by_default("VICTORY_TDR_PURGE")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TdrRecoveryOutcome {
    consumed: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    purged: usize,
}

fn record_tdr_marker_in(cache_dir: &Path, reason_hr: i32) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(cache_dir)?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let payload = format!("timestamp={now_secs}\nhresult={:#010x}\n", reason_hr as u32);
    let mut file = std::fs::File::create(cache_dir.join(TDR_MARKER_FILE))?;
    file.write_all(payload.as_bytes())?;
    file.sync_all()
}

/// Persists `<cache_dir>/tdr-recovery.marker` with the current UNIX timestamp
/// and hex HRESULT so the next launch can purge recently compiled blobs and
/// activate one-shot auto-DRED.
pub(crate) fn record_tdr_marker(reason_hr: i32) {
    let Some(cache_dir) = dir() else { return };
    match record_tdr_marker_in(cache_dir, reason_hr) {
        Ok(()) => tracing::info!(
            hr = format_args!("{:#010x}", reason_hr as u32),
            path = %cache_dir.join(TDR_MARKER_FILE).display(),
            "tdr recovery: recorded marker for next launch"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            hr = format_args!("{:#010x}", reason_hr as u32),
            "tdr recovery: could not write marker"
        ),
    }
}

fn is_modified_within(modified: SystemTime, now: SystemTime, window: Duration) -> bool {
    match now.duration_since(modified) {
        Ok(age) => age <= window,
        Err(_) => true,
    }
}

fn purge_recent_in_entries_dir(entries_dir: &Path, now: SystemTime, window: Duration) -> usize {
    let mut purged = 0usize;
    for pack_name in [pack::PACK_FILE, pack::PACK_NEXT, pack::PACK_TMP] {
        let path = entries_dir.join(pack_name);
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && meta
                .modified()
                .is_ok_and(|mtime| is_modified_within(mtime, now, window))
            && std::fs::remove_file(&path).is_ok()
        {
            purged += 1;
        }
    }
    let Ok(buckets) = std::fs::read_dir(entries_dir) else {
        return purged;
    };
    for bucket in buckets.flatten() {
        if !bucket.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name_os = bucket.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(bucket.path()) else {
            continue;
        };
        for entry in files.flatten() {
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
                && meta
                    .modified()
                    .is_ok_and(|mtime| is_modified_within(mtime, now, window))
                && std::fs::remove_file(entry.path()).is_ok()
            {
                purged += 1;
            }
        }
    }
    purged
}

fn consume_tdr_marker_in(
    cache_dir: &Path,
    purge_enabled: bool,
    window: Duration,
) -> TdrRecoveryOutcome {
    let marker = cache_dir.join(TDR_MARKER_FILE);
    let contents = match std::fs::read_to_string(&marker) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return TdrRecoveryOutcome { consumed: false, purged: 0 };
        }
        Err(_) => String::new(),
    };
    // Remove immediately so recovery is strictly one-shot.
    let _ = std::fs::remove_file(&marker);

    let mut purged = 0usize;
    if purge_enabled && !window.is_zero() {
        let now = SystemTime::now();
        if let Ok(subdirs) = std::fs::read_dir(cache_dir) {
            for entry in subdirs.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let name_os = entry.file_name();
                let Some(name) = name_os.to_str() else {
                    continue;
                };
                if name == "blobs" || name.starts_with("blobs-") {
                    purged += purge_recent_in_entries_dir(&entry.path(), now, window);
                }
            }
        }
        tracing::info!(
            purged,
            window_secs = window.as_secs(),
            marker = %contents.trim().replace('\n', " "),
            "tdr recovery: consumed marker and purged recently modified pipeline blobs"
        );
    } else {
        tracing::info!(
            purge_enabled,
            marker = %contents.trim().replace('\n', " "),
            "tdr recovery: consumed marker (recent-blob purge disabled)"
        );
    }
    TdrRecoveryOutcome { consumed: true, purged }
}

/// Consumes `<cache_dir>/tdr-recovery.marker` once at early startup (before
/// DRED setup in `host.rs` and before `pack-v1.bin` opens). When present and
/// `VICTORY_TDR_PURGE` is enabled (default on), removes recently modified
/// loose blobs and pack files so a newly compiled bad PSO cannot trigger a
/// repeat TDR boot-loop.
pub(crate) fn consume_tdr_marker() -> bool {
    let Some(cache_dir) = dir() else {
        return false;
    };
    consume_tdr_marker_in(cache_dir, tdr_purge_enabled(), tdr_purge_window()).consumed
}

/// The option of vkd3d-proton's `VKD3D_CONFIG` that has it keep compiled
/// pipelines in the application's library.
const APP_CACHE: &str = "pipeline_library_app_cache";

/// Called before the host device is made: under Wine (vkd3d-proton), with
/// pipelines kept on disk, asks vkd3d-proton to keep no cache of its own,
/// so that a pipeline's cached blob holds what it is made from.
///
/// vkd3d-proton keeps a shader cache of its own (`vkd3d-proton.cache` in
/// the working folder) and then gives the application a library of names
/// only: it enforces `global_pipeline_cache` (`device_workarounds.c`,
/// "shader_cache is used, global_pipeline_cache is enforced"), with which
/// `CreatePipelineLibrary` stores neither the SPIR-V nor the driver's
/// compiled pipeline (`d3d12_device_CreatePipelineLibrary`). Its own cache
/// on an NVIDIA card holds shader module identifiers only (2,407 entries of
/// 200 bytes in one), which answer only while the driver's cache
/// still has the pipeline; else the DXIL is converted and compiled again.
/// Measured offline under Proton on the RTX 5090 with the driver's cache
/// off, 11 compute pipelines, made by one process and loaded by the next:
/// as before, a library of 1,816 bytes and every load as slow as a compile
/// (1.7-2.6 s for the 300 KB programs); with this option, 4.2 MB and each
/// load 1-23 ms. A pipeline made without a library then has a
/// `VkPipelineCache` of its own, and its cached blob holds that cache's
/// data and the pipeline's SPIR-V (`vkd3d_serialize_pipeline_state`).
/// vkd3d-proton reads `VKD3D_CONFIG` once, when the first
/// device is made, from this process's environment.
pub(crate) fn prepare_host(gameplay: bool) {
    if gameplay {
        crate::host::register_tdr_recorder(record_tdr_marker);
        if consume_tdr_marker() {
            crate::host::note_tdr_recovery_consumed();
        }
    }
    if DIR.get().is_none() || !crate::host::on_wine() {
        return;
    }
    let config = std::env::var("VKD3D_CONFIG").unwrap_or_default();
    if config.split([',', ';']).any(|o| o.trim() == APP_CACHE) {
        return;
    }
    let config = if config.trim().is_empty() { APP_CACHE.to_owned() } else { format!("{config},{APP_CACHE}") };
    // SAFETY: on Windows the standard library sets the variable under its
    // own lock with SetEnvironmentVariableW, which is safe to call while
    // other threads run; nothing holds a pointer into the environment.
    unsafe { std::env::set_var("VKD3D_CONFIG", &config) };
    tracing::info!(
        config,
        "vkd3d-proton: keeps compiled pipelines in their cached blobs, not in a cache of its own"
    );
}

/// Host pipelines made, and created from their blobs, since the start.
pub(crate) static MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);
/// The subset of successful loads that read a validated blob from disk.
pub(super) static DISK_LOADED: AtomicU64 = AtomicU64::new(0);

/// The pipeline creations running now: unique call id, thread, what (load, make),
/// blob name, pipeline label (`Arc<str>`), and since when (`crate::host::now_us`).
type DriverCall = (u64, u32, &'static str, String, Arc<str>, u64);
static CALLS: Mutex<Vec<DriverCall>> = Mutex::new(Vec::new());
static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The pipeline this thread is making (its shaders), for [`CALLS`].
    static LABEL: std::cell::RefCell<Option<Arc<str>>> = const { std::cell::RefCell::new(None) };
}

/// Names the pipeline this thread makes next from an already-shared `Arc<str>` (zero alloc).
pub(crate) fn label_arc(text: Arc<str>) {
    LABEL.with(|l| *l.borrow_mut() = Some(text));
}

/// The pipeline this thread is making ([`label_arc`]).
pub(super) fn label_now() -> String {
    LABEL.with(|l| l.borrow().as_deref().unwrap_or("").to_owned())
}

/// A creation of this thread, listed in [`CALLS`] until dropped.
struct Call(u64, #[allow(dead_code)] victory_tracy::Zone);

fn call(what: &'static str, name: &str) -> Call {
    let id = NEXT_CALL_ID.fetch_add(1, Relaxed);
    let (thread, since) = (crate::host::thread_id(), crate::host::now_us());
    let label = LABEL.with(|l| l.borrow().clone()).unwrap_or_else(|| Arc::from(""));
    let zone = victory_tracy::Zone::at(match what {
        "load" => victory_tracy::location!("pipeline: load"),
        _ => victory_tracy::location!("pipeline: create"),
    });
    zone.text(format_args!("{label}"));
    CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, thread, what, name.to_owned(), label, since));
    Call(id, zone)
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = calls.iter().position(|c| c.0 == self.0) {
            calls.swap_remove(pos);
        }
    }
}

/// For the report when the host device is removed: the pipeline creations
/// running at that moment.
pub(crate) fn removal_note() -> String {
    stall_snapshot(&CALLS)
}

/// The progress thread must not wait on a worker or format under its lock.
pub(super) fn stall_note() -> String {
    stall_snapshot(&CALLS)
}

fn stall_snapshot(registry: &Mutex<Vec<DriverCall>>) -> String {
    let Ok(calls) = registry.try_lock() else {
        return "pipeline calls unavailable".into();
    };
    let visible = calls.len().min(4);
    let omitted = calls.len() - visible;
    let snapshot = calls[..visible].to_vec();
    drop(calls);
    describe_calls(&snapshot, omitted)
}

fn describe_calls(calls: &[DriverCall], omitted: usize) -> String {
    use std::fmt::Write;
    let now = crate::host::now_us();
    let mut text = String::from("pipelines: ");
    if calls.is_empty() {
        text.push_str("no creation running");
    }
    for (i, (_, thread, what, name, label, since)) in calls.iter().enumerate() {
        let _ = write!(
            text,
            "{}{what} of {name} {label} running for {:.1} ms on thread {thread}",
            if i == 0 { "" } else { ", " },
            now.saturating_sub(*since) as f64 / 1000.0
        );
    }
    if omitted > 0 {
        let _ = write!(text, ", {omitted} more");
    }
    text
}

/// A pipeline's name on disk: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let mut h = blake3::Hasher::new();
    for part in [kind.as_bytes(), root].into_iter().chain(code.iter().copied()).chain([state.as_bytes()]) {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().to_hex()[..32].to_owned()
}

/// The entry's file for the pipeline named `name` ([`name`], 32 hex
/// digits).
fn path_of(dir: &Path, name: &str) -> PathBuf {
    let split = name.len().min(2);
    dir.join(&name[..split]).join(&name[split..])
}

/// An entry's header: [`TAG`], the blob's length (u64, little-endian) and
/// the first 16 bytes of its blake3 hash; the blob follows.
const TAG: &[u8; 8] = b"VICBLOB1";
const HEADER: usize = 8 + 8 + 16;

fn header(blob: &[u8]) -> [u8; HEADER] {
    let mut header = [0u8; HEADER];
    header[..8].copy_from_slice(TAG);
    header[8..16].copy_from_slice(&(blob.len() as u64).to_le_bytes());
    header[16..].copy_from_slice(&blake3::hash(blob).as_bytes()[..16]);
    header
}

fn validated_payload_with_hash(bytes: &[u8]) -> Option<(&[u8], [u8; 32])> {
    if bytes.len() <= HEADER || &bytes[..8] != TAG {
        return None;
    }
    let payload = &bytes[HEADER..];
    let expected = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    if expected != payload.len() as u64 {
        return None;
    }
    let hash = *blake3::hash(payload).as_bytes();
    (bytes[16..HEADER] == hash[..16]).then_some((payload, hash))
}

fn validated_payload(bytes: &[u8]) -> Option<&[u8]> {
    validated_payload_with_hash(bytes).map(|(payload, _)| payload)
}

fn hex_pair(pair: &[u8; 2]) -> Option<u8> {
    let digit = |b: u8| char::from(b).to_digit(16).map(|n| n as u8);
    Some((digit(pair[0])? << 4) | digit(pair[1])?)
}

fn parse_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if pairs.len() != N || !remainder.is_empty() {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(pairs) {
        *byte = hex_pair(pair)?;
    }
    Some(bytes)
}

/// Zero-SipHash hasher for 16-byte BLAKE3 digests sharded on `key[0]`.
/// Reads bytes `[1..9]` so all 64 bits carry full digest entropy within a bucket.
#[derive(Default)]
struct DigestHasher(u64);

impl std::hash::Hasher for DigestHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 9 {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&bytes[1..9]);
            self.0 = u64::from_ne_bytes(chunk);
        } else {
            let mut buf = [0u8; 8];
            let n = bytes.len().min(8);
            buf[..n].copy_from_slice(&bytes[..n]);
            self.0 = u64::from_ne_bytes(buf);
        }
    }
}

type DigestSet = HashSet<[u8; 16], std::hash::BuildHasherDefault<DigestHasher>>;

/// The 256 pipeline key prefixes. The scan records candidate files from
/// directory metadata; a normal load verifies the header and payload hash.
struct DiskIndex {
    buckets: [RwLock<DigestSet>; 256],
    count: AtomicUsize,
}

impl DiskIndex {
    fn scan(dir: &Path) -> Self {
        let index = Self {
            buckets: std::array::from_fn(|_| RwLock::new(DigestSet::default())),
            count: AtomicUsize::new(0),
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return index;
        };
        let buckets: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                if !entry.file_type().ok()?.is_dir() {
                    return None;
                }
                let [prefix] = parse_hex(entry.file_name().to_str()?)?;
                Some((prefix, entry.path()))
            })
            .collect();

        let next = AtomicUsize::new(0);
        let scan_buckets = || {
            while let Some((prefix, path)) = buckets.get(next.fetch_add(1, Relaxed)) {
                let Ok(entries) = std::fs::read_dir(path) else {
                    continue;
                };
                let keys: Vec<_> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.file_name();
                        let suffix: [u8; 15] = parse_hex(name.to_str()?)?;
                        if !entry
                            .metadata()
                            .is_ok_and(|m| m.is_file() && m.len() > HEADER as u64)
                        {
                            return None;
                        }
                        let mut key = [0; 16];
                        key[0] = *prefix;
                        key[1..].copy_from_slice(&suffix);
                        Some(key)
                    })
                    .collect();
                let added = {
                    let mut set = index.buckets[usize::from(*prefix)]
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    let before = set.len();
                    set.reserve(keys.len());
                    set.extend(keys);
                    set.len() - before
                };
                if added > 0 {
                    index.count.fetch_add(added, Relaxed);
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..buckets.len().min(8) {
                let _ = std::thread::Builder::new().spawn_scoped(scope, &scan_buckets);
            }
            scan_buckets();
        });
        index
    }

    fn contains(&self, key: &[u8; 16]) -> bool {
        self.buckets[usize::from(key[0])]
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    fn insert(&self, key: [u8; 16]) {
        if self.buckets[usize::from(key[0])]
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key)
        {
            self.count.fetch_add(1, Relaxed);
        }
    }

    fn remove(&self, key: &[u8; 16]) {
        if self.buckets[usize::from(key[0])]
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
        {
            self.count.fetch_sub(1, Relaxed);
        }
    }

    fn len(&self) -> usize {
        self.count.load(Relaxed)
    }
}

static DISK_INDEX: OnceLock<DiskIndex> = OnceLock::new();
static PACK: OnceLock<Option<pack::BlobPack>> = OnceLock::new();
static COMPACTED_AT_WRITTEN: AtomicU64 = AtomicU64::new(0);
static COMPACT_COUNT: AtomicU64 = AtomicU64::new(0);
static COMPACT_BUSY: AtomicBool = AtomicBool::new(false);

fn disk_index(dir: &Path) -> &'static DiskIndex {
    DISK_INDEX.get_or_init(|| DiskIndex::scan(dir))
}

fn pack_store(dir: &'static Path) -> Option<&'static pack::BlobPack> {
    if !pack::enabled() {
        return None;
    }
    let pack = PACK.get_or_init(|| pack::BlobPack::open_mapped(dir)).as_ref()?;
    if pack.claim_reconcile() {
        let _ = std::thread::Builder::new()
            .name("victory-pack-reconcile".into())
            .spawn(move || {
                let began = Instant::now();
                let (removed, overridden) = pack.reconcile_loose_files(dir, 2, |key| {
                    if let Some(index) = DISK_INDEX.get()
                        && let Ok(name) = std::str::from_utf8(key)
                        && let Some(k16) = parse_hex(name)
                    {
                        index.remove(&k16);
                    }
                });
                if removed > 0 || overridden > 0 {
                    tracing::info!(
                        removed,
                        overridden,
                        elapsed_ms = began.elapsed().as_millis(),
                        "pipeline blob pack: reconciled loose files in background"
                    );
                }
            });
    }
    Some(pack)
}

fn loaded_pack() -> Option<&'static pack::BlobPack> {
    PACK.get().and_then(Option::as_ref)
}

pub(super) fn trim_pack_working_set_async() {
    let Some(pack) = loaded_pack() else {
        return;
    };
    // Evict cold startup pages of large (>= 2 GiB) mapped packs immediately
    // into Windows' Standby list (`VirtualUnlock`), or any pack when system
    // RAM or commit headroom drops below 4 GiB. Standby pages remain in RAM
    // with zero disk I/O if re-read, while letting Windows reclaim them for
    // world streaming before free physical memory collapses below 1 GiB.
    const TRIM_PRESSURE_BYTES: u64 = 4 << 30;
    const LARGE_PACK_BYTES: usize = 2 << 30;
    if pack.byte_len() < LARGE_PACK_BYTES
        && let Some((avail_commit, avail_phys)) = super::make::avail_memory_headroom()
        && avail_phys >= TRIM_PRESSURE_BYTES
        && avail_commit >= TRIM_PRESSURE_BYTES
    {
        tracing::debug!(
            avail_phys_mb = avail_phys >> 20,
            avail_commit_mb = avail_commit >> 20,
            "pipeline blob pack: keeping mapped working set warm (ample RAM)"
        );
        return;
    }
    if !pack.claim_trim() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("victory-pack-trim".into())
        .spawn(move || {
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                };
                // SAFETY: current thread handle is always valid.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
            }
            pack.trim_working_set();
            tracing::info!(
                entries = pack.len(),
                pack_mb = format_args!("{:.1}", pack.byte_len() as f64 / 1e6),
                "pipeline blob pack: trimmed mapped working set to Standby cache"
            );
        });
}

fn maybe_compact_pack() {
    if !pack::enabled() {
        return;
    }
    let Some(dir) = entries() else {
        return;
    };
    if let Some(pack) = loaded_pack()
        && !pack.is_reconciled()
    {
        // Wait until background loose-file reconciliation has pruned already-packed
        // duplicates so `DISK_INDEX` does not trigger a redundant re-compaction.
        return;
    }
    let written = COUNTS.written.load(Relaxed);
    let last = COMPACTED_AT_WRITTEN.load(Relaxed);
    let delta = written.saturating_sub(last);
    let mut threshold = pack::compact_threshold(COMPACT_COUNT.load(Relaxed) > 0);
    // When a large multi-GB pack is already mapped and the user did not pin an
    // explicit threshold, gate live compaction on ~10% churn (at least 512) so
    // writing a handful of new loose blobs does not trigger multi-GB NVMe
    // rewrites and evict mapped pack/asset pages mid-gameplay.
    if std::env::var_os("VICTORY_BLOB_PACK_THRESHOLD").is_none() {
        if let Some(pack) = PACK.get().and_then(Option::as_ref) {
            threshold = threshold.max((pack.len() as u64 / 10).max(512));
        } else if COMPACT_COUNT.load(Relaxed) > 0 {
            // Once an initial pack-v1.next has already been staged in this run,
            // avoid re-compacting the full loose cache on every few hundred PSOs.
            threshold = threshold.max(4096);
        }
    }
    let loose_unpacked = if COMPACT_COUNT.load(Relaxed) == 0 && !dir.join(pack::PACK_NEXT).exists() {
        DISK_INDEX.get().map_or(0, DiskIndex::len) as u64
    } else {
        0
    };
    if threshold == 0 || delta.max(loose_unpacked) < threshold {
        return;
    }
    if COMPACT_BUSY.swap(true, AcqRel) {
        return;
    }
    // Offload multi-GB pack compaction off the `victory-pipeline-blobs-*`
    // writer shard onto a dedicated below-normal thread so live PSO saves and
    // `ByteGate` backpressure never stall mid-gameplay.
    let spawned = std::thread::Builder::new()
        .name("victory-pack-compact".into())
        .spawn(move || {
            struct CompactBusyGuard;
            impl Drop for CompactBusyGuard {
                fn drop(&mut self) {
                    COMPACT_BUSY.store(false, Release);
                }
            }
            let _busy_guard = CompactBusyGuard;
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                };
                // SAFETY: current thread handle is always valid.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
            }
            let result = pack::compact_loose(dir, true);
            match result {
                Ok(stats) if stats.entries > 0 => {
                    COMPACTED_AT_WRITTEN.store(written, Relaxed);
                    COMPACT_COUNT.fetch_add(1, Relaxed);
                    tracing::info!(
                        entries = stats.entries,
                        from_pack = stats.from_pack,
                        from_loose = stats.from_loose,
                        loose_removed = stats.loose_removed,
                        deferred_to_next = stats.deferred_to_next,
                        pack_mb = format_args!("{:.1}", stats.bytes as f64 / 1e6),
                        "pipeline blob pack: staged compacted pack for next launch"
                    );
                }
                Ok(_) => {
                    COMPACTED_AT_WRITTEN.store(written, Relaxed);
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "pipeline blob pack: compaction failed; loose files remain intact"
                    );
                }
            }
        });
    if spawned.is_err() {
        COMPACT_BUSY.store(false, Release);
    }
}

fn invalidate_indexed(name: &str) {
    if let Some(pack) = loaded_pack() {
        pack.invalidate(name);
    }
    // Never force synchronous 256-directory `disk_index(dir)` initialization
    // while `victory-blob-index` is still scanning in the background.
    if let (Some(index), Some(key)) = (DISK_INDEX.get(), parse_hex(name)) {
        index.remove(&key);
    }
}

thread_local! {
    /// This thread makes a pipeline only for its blob ([`unless_on_disk`]),
    /// and whether [`pipeline`] passed one over because it had one.
    static WARMING: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
    /// The last graphics or mesh pipeline name for the warm manifest
    /// on this thread ([`take_last_name`]).
    static LAST_NAME: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Takes the graphics or mesh pipeline name recorded for the warm manifest
/// on this thread, whether made, loaded or passed over.
pub(crate) fn take_last_name() -> Option<String> {
    LAST_NAME.with(|name| name.borrow_mut().take())
}

/// The folder this run's blobs are kept in, if a cache folder is configured.
pub(crate) fn entries_dir() -> Option<&'static Path> {
    entries()
}

/// `make`'s result and whether it was passed over: with `warming`, a
/// graphics or mesh pipeline [`pipeline`] is asked for on this thread
/// meanwhile is not created if its entry is on disk or queued for the
/// writer ([`on_disk`]); `make` then sees the creation fail, and says
/// nothing of it ([`passed_over`]). For a pipeline made at the menu for
/// its blob alone (`super::make`): at a start after the first, every one.
pub(crate) fn unless_on_disk<T>(warming: bool, make: impl FnOnce() -> T) -> (T, bool) {
    WARMING.set((warming, false));
    let made = make();
    let (_, passed) = WARMING.replace((false, false));
    (made, passed)
}

/// Whether [`pipeline`] passed over the creation it was last asked for on
/// this thread ([`unless_on_disk`]): not a failure, and not to be tried
/// another way.
pub(crate) fn passed_over() -> bool {
    WARMING.get().1
}

/// Record the name once for the manifest and check the cache when warming.
/// A compute pipeline always needs its host object and never uses the manifest.
fn pass_over_if_on_disk(kind: &str, name: &str) -> bool {
    if kind == "compute" {
        return false;
    }
    LAST_NAME.with(|last| *last.borrow_mut() = Some(name.to_owned()));
    if WARMING.get().0 && on_disk(name) {
        WARMING.set((true, true));
        return true;
    }
    false
}

/// Whether live pack reads recompute BLAKE3 on every lookup (`VICTORY_PACK_VERIFY_READ=1`).
/// Off by default: `BlobPack::open` validates the pack index/footer digest, and
/// any silent driver-refused corruption invalidates the key and recompiles cleanly.
fn pack_verify_read() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PACK_VERIFY_READ")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
    })
}

/// Whether the entry named `name` is queued for the writer, queued for async
/// live extraction, or on disk at its full header's length (a damaged one is
/// found when it is read).
pub(crate) fn on_disk(name: &str) -> bool {
    if QUEUED_LEN.load(Acquire) != 0
        && QUEUED
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|q| q.contains_key(name))
    {
        return true;
    }
    if LIVE_EXTRACTING.load(Acquire) != 0
        && EXTRACTING
            .get()
            .is_some_and(|map| map.lock().unwrap_or_else(|e| e.into_inner()).contains_key(name))
    {
        return true;
    }
    let Some(dir) = entries() else { return false };
    if pack_store(dir).is_some_and(|pack| pack.contains(name)) {
        return true;
    }
    if let Some(key) = parse_hex(name) {
        if let Some(index) = DISK_INDEX.get() {
            return index.contains(&key);
        }
    }
    std::fs::metadata(path_of(dir, name)).is_ok_and(|m| m.is_file() && m.len() > HEADER as u64)
}

#[derive(Clone, Copy)]
enum BlobSource {
    Queued,
    Disk,
}

impl BlobSource {
    fn accepted(self, loaded: &AtomicU64, disk_loaded: &AtomicU64) {
        loaded.fetch_add(1, Relaxed);
        if matches!(self, Self::Disk) {
            disk_loaded.fetch_add(1, Relaxed);
        }
    }
}

/// What [`read`] found for a pipeline.
enum Found {
    /// Owned blob from the writer queue.
    Blob(Arc<[u8]>, BlobSource),
    /// Validated loose file buffer (payload at `&bytes[HEADER..]`, avoiding a second copy).
    Loose(Vec<u8>, BlobSource),
    /// Zero-copy slice directly into the process-lifetime read-only `BlobPack`.
    Mapped(&'static [u8], BlobSource),
    /// No entry.
    Absent,
    /// An entry that is short, of another tag or whose hash does not match.
    Damaged,
}

impl Found {
    fn payload(&self) -> Option<(&[u8], BlobSource)> {
        match self {
            Self::Blob(b, s) => Some((b, *s)),
            Self::Loose(v, s) => Some((&v[HEADER..], *s)),
            Self::Mapped(b, s) => Some((b, *s)),
            Self::Absent | Self::Damaged => None,
        }
    }
}

/// Fast header-only check for loose blob files during live gameplay reads
/// when `VICTORY_PACK_VERIFY_READ` is off: verifies magic tag and exact payload
/// length without single-threaded BLAKE3 hashing of multi-MB blobs (the driver
/// validates blobs at PSO creation and `pipeline()` recompiles on refusal).
fn check_loose_header(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() <= HEADER || &bytes[..8] != TAG {
        return None;
    }
    let payload = &bytes[HEADER..];
    let expected = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    (expected == payload.len() as u64).then_some(payload)
}

/// The entry named `name`: still in the writer's queue, in the memory-mapped
/// pack (zero-copy), or in the loose-file fallback store.
fn read(name: &str) -> Found {
    if QUEUED_LEN.load(Acquire) != 0
        && let Some(blob) = QUEUED
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|q| q.get(name))
    {
        return Found::Blob(blob.clone(), BlobSource::Queued);
    }
    let Some(dir) = entries() else { return Found::Absent };
    let _zone = victory_tracy::zone!("pipeline blob: read");
    let began = Instant::now();
    let verify = pack_verify_read();
    if let Some(pack) = pack_store(dir) {
        let overridden = !pack.is_reconciled() && pack.loose_overrides_entry(dir, name);
        if !overridden && let Some(slice) = pack.lookup_mapped(name, verify) {
            COUNTS.read.add(began.elapsed());
            return Found::Mapped(slice, BlobSource::Disk);
        }
    }
    // Fast negative lookup against the scanned loose-file directory index so
    // cold gameplay/emote PSO misses skip NTFS `CreateFileW` entirely.
    let key = parse_hex(name);
    if let (Some(index), Some(key)) = (DISK_INDEX.get(), key)
        && !index.contains(&key)
    {
        COUNTS.read.add(began.elapsed());
        return Found::Absent;
    }
    let bytes = std::fs::read(path_of(dir, name));
    let found = match bytes {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let (Some(index), Some(key)) = (DISK_INDEX.get(), key) {
                index.remove(&key);
            }
            Found::Absent
        }
        Err(_) => Found::Damaged,
        Ok(bytes) => {
            let ok = if verify {
                validated_payload(&bytes).is_some()
            } else {
                check_loose_header(&bytes).is_some()
            };
            if ok {
                Found::Loose(bytes, BlobSource::Disk)
            } else {
                Found::Damaged
            }
        }
    };
    COUNTS.read.add(began.elapsed());
    found
}

/// The offline preparation hint needs a valid payload, not just a filename.
/// Never use this as a substitute for driver validation when loading a PSO.
pub(super) fn valid_payload(name: &str) -> bool {
    // Check the pack or loose file in place without building a second, resident PSO.
    use std::io::Read;
    let Some(dir) = entries() else { return false };
    if let Some(pack) = pack_store(dir) {
        let overridden = !pack.is_reconciled() && pack.loose_overrides_entry(dir, name);
        if !overridden && pack.valid_entry(name) {
            return true;
        }
    }
    if let (Some(index), Some(key)) = (DISK_INDEX.get(), parse_hex(name))
        && !index.contains(&key)
    {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path_of(dir, name)) else { return false };
    let mut header = [0u8; HEADER];
    if file.read_exact(&mut header).is_err() || &header[..8] != TAG {
        return false;
    }
    let len = u64::from_le_bytes(header[8..16].try_into().unwrap());
    if len == 0 || file.metadata().ok().and_then(|m| m.len().checked_sub(HEADER as u64)) != Some(len) {
        return false;
    }
    let mut hash = blake3::Hasher::new();
    hash.update_reader(file).is_ok() && hash.count() == len && header[16..] == hash.finalize().as_bytes()[..16]
}

/// A time measured many times: how many, the total and the longest, in
/// microseconds.
struct Timed([AtomicU64; 3]);

impl Timed {
    const fn new() -> Timed {
        Timed([const { AtomicU64::new(0) }; 3])
    }

    fn add(&self, took: Duration) {
        let us = took.as_micros() as u64;
        self.0[0].fetch_add(1, Relaxed);
        self.0[1].fetch_add(us, Relaxed);
        self.0[2].fetch_max(us, Relaxed);
    }

    fn n(&self) -> u64 {
        self.0[0].load(Relaxed)
    }

    /// "<n> in <total> ms, longest <longest> ms".
    fn text(&self) -> String {
        let ms = |i: usize| self.0[i].load(Relaxed) as f64 / 1e3;
        format!("{} in {:.1} ms, longest {:.1} ms", self.n(), ms(1), ms(2))
    }
}

/// The kinds of pipeline [`pipeline`] is given.
const KINDS: [&str; 3] = ["compute", "graphics", "mesh"];

struct Counts {
    /// Pipelines whose entry was not on disk, was damaged, or was refused
    /// by the host (and created without it).
    absent: AtomicU64,
    damaged: AtomicU64,
    /// Entries written, and their bytes (header included); writes that
    /// failed; `GetCachedBlob` calls that failed.
    written: AtomicU64,
    written_bytes: AtomicU64,
    write_failed: AtomicU64,
    blob_failed: AtomicU64,
    /// Entries in the writer's queue now, and the most at once.
    queue: AtomicU64,
    queue_peak: AtomicU64,
    /// The most bytes queued at once ([`QUEUED_BYTES`]); blobs not kept
    /// for want of room; the workers' waits for room (of a millisecond or
    /// more).
    queue_bytes_peak: AtomicU64,
    no_room: AtomicU64,
    room_wait: Timed,
    write: Timed,
    get_blob: Timed,
    read: Timed,
    /// Creation by kind ([`KINDS`]): with a blob (accepted), and without.
    with_blob: [Timed; 3],
    without: [Timed; 3],
    /// The bytes of the blobs pipelines were created with, by kind: what a
    /// pipeline kept alive holds on the host's side is about its blob.
    blob_bytes: [AtomicU64; 3],
}

impl Counts {
    const fn new() -> Self {
        Self {
            absent: AtomicU64::new(0),
            damaged: AtomicU64::new(0),
            written: AtomicU64::new(0),
            written_bytes: AtomicU64::new(0),
            write_failed: AtomicU64::new(0),
            blob_failed: AtomicU64::new(0),
            queue: AtomicU64::new(0),
            queue_peak: AtomicU64::new(0),
            queue_bytes_peak: AtomicU64::new(0),
            no_room: AtomicU64::new(0),
            room_wait: Timed::new(),
            write: Timed::new(),
            get_blob: Timed::new(),
            read: Timed::new(),
            with_blob: [const { Timed::new() }; 3],
            without: [const { Timed::new() }; 3],
            blob_bytes: [const { AtomicU64::new(0) }; 3],
        }
    }

    fn cache_summary(
        &self,
        shader: (u64, u64, u64),
        loaded_with_blob: u64,
        made_without: u64,
        refused: &Mutex<BTreeMap<i32, u64>>,
    ) -> CacheSummary {
        let refused: u64 = refused.lock().unwrap_or_else(|e| e.into_inner()).values().sum();
        CacheSummary {
            shader_hits: shader.0,
            shader_misses: shader.1,
            shader_store_failures: shader.2,
            loaded_with_blob,
            made_without,
            no_entry: self.absent.load(Relaxed),
            damaged: self.damaged.load(Relaxed),
            refused,
            written: self.written.load(Relaxed),
            pending_writes: self.queue.load(Relaxed),
            write_failed: self.write_failed.load(Relaxed),
            no_blob_from_host: self.blob_failed.load(Relaxed),
            not_kept_no_room: self.no_room.load(Relaxed),
        }
    }
}

static COUNTS: Counts = Counts::new();

/// Blobs the host refused at creation, by result code.
static REFUSED: Mutex<BTreeMap<i32, u64>> = Mutex::new(BTreeMap::new());

/// Pipelines not created because their entry was there ([`unless_on_disk`]).
pub(crate) static PASSED_OVER: AtomicU64 = AtomicU64::new(0);

/// Blobs handed to the writer and not on disk yet, by name: a second
/// pipeline of the same name meanwhile is given this one.
static QUEUED_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static QUEUED: RwLock<Option<HashMap<String, Arc<[u8]>>>> = RwLock::new(None);

/// Both a cached load and a fresh compilation can enter the driver compiler.
/// Keep the guard inside the attempt so a refused load still takes the usual
/// fresh path and only a successful creation can replace its blob.
pub(super) struct Attempt<'a> {
    name: &'a str,
    pub(super) cached: Option<&'a [u8]>,
}

impl Attempt<'_> {
    /// The descriptor and everything it references must outlive this call.
    pub(super) unsafe fn create(
        &self,
        desc: victory_shader::emit::host::PipelineDesc<'_>,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let mode = if self.cached.is_some() { "load" } else { "make" };
        // SAFETY: the caller supplies a live descriptor for this attempt.
        unsafe { super::host::compiler_guard::create(desc, self.name, mode) }
    }
}

/// The pipeline named `name`, of `kind`: by `create` with its cached blob
/// if there is one, else (or if the host refuses it) by a fresh attempt,
/// its blob then queued for the writer. Returned once made; queuing waits
/// only on a pipeline worker while the writers' queue is full ([`queue`]),
/// at most [`ROOM_PATIENCE`], and never on a title thread.
pub(super) fn pipeline(
    name: &str,
    kind: &str,
    create: impl Fn(Attempt<'_>) -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    if pass_over_if_on_disk(kind, name) {
        return Err(windows::core::Error::from(windows::Win32::Foundation::E_ABORT));
    }
    let kind = KINDS.iter().position(|&k| k == kind).unwrap_or(KINDS.len() - 1);
    let began = Instant::now();
    let (found, replace) = match read(name) {
        found_entry @ (Found::Blob(..) | Found::Loose(..) | Found::Mapped(..)) => {
            let (bytes, source) = found_entry.payload().expect("payload present");
            let created = Instant::now();
            let made = {
                let _call = call("load", name);
                create(Attempt { name, cached: Some(bytes) })
            };
            match made {
                Ok(pso) => {
                    COUNTS.with_blob[kind].add(created.elapsed());
                    COUNTS.blob_bytes[kind].fetch_add(bytes.len() as u64, Relaxed);
                    source.accepted(&LOADED, &DISK_LOADED);
                    crate::host::trail(|| {
                        format!(
                            "pipeline blobs: created {} from its blob in {:.1} ms",
                            label_now(),
                            began.elapsed().as_secs_f64() * 1e3
                        )
                    });
                    return Ok(pso);
                }
                Err(e) => {
                    invalidate_indexed(name);
                    let first = {
                        let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
                        let first = refused.is_empty();
                        *refused.entry(e.code().0).or_default() += 1;
                        first
                    };
                    if first {
                        tracing::debug!(
                            error = %e,
                            "pipeline blobs: the host refused a cached blob (another driver, adapter or vkd3d-proton \
                             build, or a damaged blob), the pipeline is made without it and its entry replaced; the \
                             counts line has them by code"
                        );
                    }
                    (format!("its blob refused: {e}"), true)
                }
            }
        }
        Found::Absent => {
            COUNTS.absent.fetch_add(1, Relaxed);
            ("no blob".to_owned(), false)
        }
        Found::Damaged => {
            invalidate_indexed(name);
            COUNTS.damaged.fetch_add(1, Relaxed);
            ("its blob damaged".to_owned(), true)
        }
    };
    let created = Instant::now();
    let pso = {
        let _call = call("make", name);
        create(Attempt { name, cached: None })?
    };
    COUNTS.without[kind].add(created.elapsed());
    MADE.fetch_add(1, Relaxed);
    crate::drivercache::uncached_pipeline_created();
    crate::host::trail(|| {
        format!(
            "pipeline blobs: made {} in {:.1} ms ({found})",
            label_now(),
            began.elapsed().as_secs_f64() * 1e3
        )
    });
    if DIR.get().is_none() {
        return Ok(pso);
    }
    // On live title threads (`!WAITS_FOR_ROOM`), return the compiled PSO
    // immediately and offload `GetCachedBlob()` + copy + disk write onto a
    // dedicated background extractor thread so late gameplay / emote VFX
    // compiles neither stall the render thread nor head-of-line block bulk
    // `Job::Entry` writers draining `QUEUED_BYTES`.
    if !WAITS_FOR_ROOM.get() {
        if !queue_extract(name, &pso, replace) {
            COUNTS.no_room.fetch_add(1, Relaxed);
        }
        return Ok(pso);
    }
    let asked = Instant::now();
    let getting = victory_tracy::zone!("pipeline blob: get from the host");
    // SAFETY: a live pipeline; the blob is read and dropped before returning.
    let d3d_blob = unsafe { pso.GetCachedBlob() };
    drop(getting);
    COUNTS.get_blob.add(asked.elapsed());
    match d3d_blob {
        Ok(d3d_blob) => {
            // SAFETY: `d3d_blob` owns its buffer until dropped below.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    d3d_blob.GetBufferPointer().cast::<u8>(),
                    d3d_blob.GetBufferSize(),
                )
            };
            if bytes.is_empty() {
                COUNTS.blob_failed.fetch_add(1, Relaxed);
            } else {
                // Acquire `ByteGate` room BEFORE allocating `Arc<[u8]>` so waiting
                // workers never double-pin multi-MB blobs outside `QUEUED_BYTES`.
                let len = bytes.len() as u64;
                let cap = queue_cap(crate::host::available_commit_headroom());
                let patience = room_patience();
                let began = Instant::now();
                let room = QUEUED_BYTES.acquire(len, cap, patience);
                let waited = began.elapsed();
                if waited >= Duration::from_millis(1) {
                    COUNTS.room_wait.add(waited);
                }
                if !room {
                    if COUNTS.no_room.fetch_add(1, Relaxed) == 0 {
                        tracing::warn!(
                            queued_mb = QUEUED_BYTES.queued() / 1_000_000,
                            cap_mb = cap / 1_000_000,
                            waited_ms = patience.as_millis() as u64,
                            "pipeline blobs: the writers' queue had no room for a blob, it is not kept and is compiled again \
                             (the first; the counts line has them all)"
                        );
                    }
                } else {
                    let blob = Arc::<[u8]>::from(bytes);
                    drop(d3d_blob);
                    queue_reserved(name, blob, replace);
                }
            }
        }
        Err(e) => {
            if COUNTS.blob_failed.fetch_add(1, Relaxed) == 0 {
                tracing::warn!(error = %e, "pipeline blobs: the host gave none for a pipeline, it is compiled again by the next run");
            }
        }
    }
    Ok(pso)
}

/// Reserved concurrent slots for off-thread live-PSO `GetCachedBlob()` extraction.
const LIVE_EXTRACT_CAP: u64 = 512;
static LIVE_EXTRACTING: AtomicU64 = AtomicU64::new(0);
static EXTRACTING: OnceLock<Mutex<HashMap<Arc<str>, u32>>> = OnceLock::new();

fn extracting_map() -> &'static Mutex<HashMap<Arc<str>, u32>> {
    EXTRACTING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn release_extracting(name: &str) {
    let mut map = extracting_map().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(count) = map.get_mut(name) {
        if *count <= 1 {
            map.remove(name);
        } else {
            *count -= 1;
        }
    }
}

fn send_extract(name: Arc<str>, pso: ID3D12PipelineState, replace: bool) -> bool {
    static EXTRACTOR: OnceLock<Option<Sender<(Arc<str>, ID3D12PipelineState, bool)>>> =
        OnceLock::new();
    let Some(tx) = EXTRACTOR
        .get_or_init(|| {
            let (tx, rx) = channel::<(Arc<str>, ID3D12PipelineState, bool)>();
            let ok = std::thread::Builder::new()
                .name("victory-live-extract".into())
                .spawn(move || {
                    let mut extract_bulk = None;
                    for (name, pso, replace) in rx {
                        struct ExtractGuard(Arc<str>);
                        impl Drop for ExtractGuard {
                            fn drop(&mut self) {
                                release_extracting(&self.0);
                                LIVE_EXTRACTING.fetch_sub(1, Release);
                                finish_queue_item();
                            }
                        }
                        let _done = ExtractGuard(Arc::clone(&name));
                        super::make::sync_worker_priority(
                            super::make::bulk_building(),
                            &mut extract_bulk,
                        );
                        let asked = Instant::now();
                        // SAFETY: owned COM handle extracted off the draw thread before drop.
                        let blob = unsafe { pso.GetCachedBlob() };
                        drop(pso);
                        COUNTS.get_blob.add(asked.elapsed());
                        match blob {
                            Ok(d3d_blob) => {
                                // SAFETY: `d3d_blob` owns its buffer for the duration of this block.
                                let bytes = unsafe {
                                    std::slice::from_raw_parts(
                                        d3d_blob.GetBufferPointer().cast::<u8>(),
                                        d3d_blob.GetBufferSize(),
                                    )
                                };
                                if !bytes.is_empty() {
                                    if let Some(dir) = entries() {
                                        write(dir, disk_index(dir), &name, bytes, replace);
                                    }
                                } else {
                                    COUNTS.blob_failed.fetch_add(1, Relaxed);
                                }
                            }
                            Err(e) => {
                                if COUNTS.blob_failed.fetch_add(1, Relaxed) == 0 {
                                    tracing::warn!(
                                        error = %e,
                                        "pipeline blobs: the host gave none for a pipeline, it is compiled again by the next run"
                                    );
                                }
                            }
                        }
                    }
                })
                .is_ok();
            ok.then_some(tx)
        })
        .as_ref()
    else {
        return false;
    };
    tx.send((name, pso, replace)).is_ok()
}

fn queue_extract(name: &str, pso: &ID3D12PipelineState, replace: bool) -> bool {
    let shared_name: Arc<str> = {
        let mut map = extracting_map().lock().unwrap_or_else(|e| e.into_inner());
        if !replace && map.contains_key(name) {
            return true;
        }
        if LIVE_EXTRACTING
            .fetch_update(AcqRel, Relaxed, |n| (n < LIVE_EXTRACT_CAP).then_some(n + 1))
            .is_err()
        {
            return false;
        }
        if let Some(count) = map.get_mut(name) {
            *count += 1;
            map.get_key_value(name).expect("entry just found").0.clone()
        } else {
            let key: Arc<str> = Arc::from(name);
            map.insert(Arc::clone(&key), 1);
            key
        }
    };
    COUNTS
        .queue_peak
        .fetch_max(COUNTS.queue.fetch_add(1, Relaxed) + 1, Relaxed);
    // Clone COM handle only after passing dedup and `LIVE_EXTRACT_CAP`.
    let sent = send_extract(Arc::clone(&shared_name), pso.clone(), replace);
    if !sent {
        release_extracting(&shared_name);
        LIVE_EXTRACTING.fetch_sub(1, Release);
        finish_queue_item();
    }
    sent
}

fn finish_queue_item() {
    if COUNTS.queue.fetch_sub(1, AcqRel) == 1 {
        let (lock, done) = &FLUSH;
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// What the writer is given.
enum Job {
    /// An entry: written unless one is there already, or over it
    /// (`replace`: the one there was refused or damaged).
    Entry { name: String, blob: Arc<[u8]>, replace: bool },
    /// Wakes a writer to save the list of the title's creations, and say
    /// the counts' line after it ([`CREATED_WANTED`], [`run_writer`]).
    Created,
}

/// The bytes of the blobs handed to the writers and not written yet, and
/// the creating threads waiting for room among them ([`queue`]).
///
/// Unbounded, the queue outgrew the writers: up to 24 compiling workers at
/// normal priority against 2 to 4 writers below it, each blob held in
/// memory until written, and the commit charge rose with them (issue #129).
struct ByteGate {
    bytes: Mutex<u64>,
    room: Condvar,
}

impl ByteGate {
    const fn new() -> ByteGate {
        ByteGate { bytes: Mutex::new(0), room: Condvar::new() }
    }

    /// Counts `len` bytes in once they fit under `cap`, waiting up to
    /// `patience` for the writers to make room: whether they were. A blob
    /// larger than `cap` goes when nothing else is queued, so no blob waits
    /// for room that can never be.
    fn acquire(&self, len: u64, cap: u64, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *bytes == 0 || bytes.saturating_add(len) <= cap {
                *bytes += len;
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            bytes = self.room.wait_timeout(bytes, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// `len` bytes were written (or will never be): room for those waiting.
    fn release(&self, len: u64) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        *bytes = bytes.saturating_sub(len);
        self.room.notify_all();
    }

    fn queued(&self) -> u64 {
        *self.bytes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The blobs' bytes queued for the writers ([`ByteGate`]).
static QUEUED_BYTES: ByteGate = ByteGate::new();

/// The most bytes queued for the writers at once, and at least what an
/// eighth of the commit headroom allows ([`queue_cap`]).
const QUEUE_CAP: u64 = 256 << 20;
const QUEUE_FLOOR: u64 = 16 << 20;

/// How long a pipeline worker (`super::make`) waits for room before its
/// blob is not kept. Bounds the wait where a writer has stopped or the
/// disk does not answer. A blob not kept is compiled again: by the next
/// run, and in this one too for a graphics pipeline made only for its
/// blob and released (`super::make`), at its first draw.
const ROOM_PATIENCE: Duration = Duration::from_secs(5);

thread_local! {
    /// This thread is a pipeline worker, which waits for room ([`waits_for_room`]).
    static WAITS_FOR_ROOM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Called by each pipeline worker as it starts: its blobs wait up to
/// [`ROOM_PATIENCE`] for room in the writers' queue. Every other thread
/// (the title's, making a pipeline a draw waits for) waits for none: with
/// the queue full, its blob is not kept.
pub(crate) fn waits_for_room() {
    WAITS_FOR_ROOM.set(true);
}

/// How long this thread's blobs wait for room ([`waits_for_room`]).
fn room_patience() -> Duration {
    if WAITS_FOR_ROOM.get() { ROOM_PATIENCE } else { Duration::ZERO }
}

/// What the writers' queue may hold: an eighth of the commit headroom
/// (`crate::host::available_commit_headroom`), between [`QUEUE_FLOOR`] and
/// [`QUEUE_CAP`]; the cap if the headroom is not known.
fn queue_cap(headroom: Option<u64>) -> u64 {
    headroom.map_or(QUEUE_CAP, |h| (h / 8).clamp(QUEUE_FLOOR, QUEUE_CAP))
}

/// Set by [`save_soon`]: the next writer to take a job appends the list of
/// the title's creations first, ahead of the entries queued before it.
static CREATED_WANTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A writer's loop: each job, and before it the list's save if one is
/// wanted (`created`), once for all writers. On shard 0's channel the save
/// waited behind every entry queued there before it, and the title's
/// creations noted meanwhile stayed in memory (`super::created`); a
/// [`Job::Created`] now only wakes an idle writer. Ends when the channel's
/// senders are gone.
fn run_writer(
    jobs: std::sync::mpsc::Receiver<Job>,
    created: &std::sync::atomic::AtomicBool,
    mut entry: impl FnMut(String, Arc<[u8]>, bool),
    mut save: impl FnMut(),
) {
    for job in jobs {
        if created.swap(false, AcqRel) {
            save();
        }
        match job {
            Job::Entry { name, blob, replace } => entry(name, blob, replace),
            Job::Created => {}
        }
    }
}

static FLUSH: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());
static CREATED_DIRS: OnceLock<RwLock<HashSet<PathBuf>>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn writer_count(logical: usize) -> usize {
    (logical / 4).clamp(2, 4)
}

fn shard(name: &str, count: usize) -> usize {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    name.hash(&mut hash);
    hash.finish() as usize % count
}

fn created_dirs() -> &'static RwLock<HashSet<PathBuf>> {
    CREATED_DIRS.get_or_init(|| RwLock::new(HashSet::new()))
}

fn ensure_parent_dir(parent: &Path) -> std::io::Result<()> {
    let cache = created_dirs();
    if !cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains(parent)
    {
        std::fs::create_dir_all(parent)?;
        cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(parent.to_path_buf());
    }
    Ok(())
}

#[cfg(test)]
fn queue(name: &str, blob: Arc<[u8]>, replace: bool) {
    let len = blob.len() as u64;
    let cap = queue_cap(crate::host::available_commit_headroom());
    if !QUEUED_BYTES.acquire(len, cap, room_patience()) {
        return;
    }
    queue_reserved(name, blob, replace);
}

fn queue_reserved(name: &str, blob: Arc<[u8]>, replace: bool) {
    COUNTS.queue_bytes_peak.fetch_max(QUEUED_BYTES.queued(), Relaxed);
    // Start writer threads BEFORE taking `QUEUED.write()` so OS thread spawning
    // never blocks concurrent `read()` / `on_disk()` lookups.
    let writers = init_writers();
    if writers.is_empty() {
        QUEUED_BYTES.release(blob.len() as u64);
        return;
    }
    let key_owned = name.to_owned();
    let job_name = key_owned.clone();
    let mut queued = QUEUED.write().unwrap_or_else(|e| e.into_inner());
    let map = queued.get_or_insert_with(HashMap::new);
    map.insert(key_owned, Arc::clone(&blob));
    QUEUED_LEN.store(map.len(), Release);
    COUNTS
        .queue_peak
        .fetch_max(COUNTS.queue.fetch_add(1, Relaxed) + 1, Relaxed);
    // Keep insertion and submission in the same order for jobs sharing a key.
    let sent = send(Job::Entry {
        name: job_name,
        blob: Arc::clone(&blob),
        replace,
    });
    drop(queued);
    if !sent {
        forget(name, &blob);
    }
}

/// Removes a finished job's entry if a later job has not replaced it, and
/// gives its bytes back to the queue ([`QUEUED_BYTES`]): by its own blob,
/// which a replacement under the same name does not change.
fn forget(name: &str, blob: &Arc<[u8]>) {
    QUEUED_BYTES.release(blob.len() as u64);
    if let Some(queued) = QUEUED.write().unwrap_or_else(|e| e.into_inner()).as_mut()
        && queued
            .get(name)
            .is_some_and(|entry| Arc::ptr_eq(entry, blob))
    {
        queued.remove(name);
        QUEUED_LEN.store(queued.len(), Release);
    }
    if COUNTS.queue.fetch_sub(1, AcqRel) == 1 {
        let (lock, done) = &FLUSH;
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

fn init_writers() -> &'static [Sender<Job>] {
    static WRITERS: OnceLock<Vec<Sender<Job>>> = OnceLock::new();
    WRITERS.get_or_init(|| {
        let logical = crate::host::logical_cpus().unwrap_or(4);
        let count = writer_count(logical);
        let mut writers = Vec::with_capacity(count);
        for i in 0..count {
            let (sender, jobs) = channel();
            let worker = std::thread::Builder::new().name(format!("victory-pipeline-blobs-{i}")).spawn(move || {
                // At the compiling workers' priority while the title is held
                // for its pipelines, so the queue they fill is written as
                // fast; below the title's threads in play
                // (`super::make::sync_worker_priority`).
                let mut current_bulk = None;
                super::make::sync_worker_priority(super::make::bulk_building(), &mut current_bulk);
                run_writer(
                    jobs,
                    &CREATED_WANTED,
                    |name, blob, replace| {
                        super::make::sync_worker_priority(super::make::bulk_building(), &mut current_bulk);
                        if let Some(dir) = entries() {
                            write(dir, disk_index(dir), &name, &blob, replace);
                        }
                        forget(&name, &blob);
                    },
                    || {
                        save_created();
                        say("a save of the list");
                    },
                );
            });
            match worker {
                Ok(_) => writers.push(sender),
                Err(error) => tracing::warn!(%error, worker = i, "pipeline blobs: writer thread did not start"),
            }
        }
        writers
    })
}

/// Sends `job` to a writer shard, starting the pool on first use.
fn send(job: Job) -> bool {
    let writers = init_writers();
    if writers.is_empty() {
        return false;
    }
    let index = match &job {
        Job::Entry { name, .. } => shard(name, writers.len()),
        Job::Created => 0,
    };
    writers[index].send(job).is_ok()
}

/// Writes to a unique temporary path beside the entry, then renames it when whole.
fn write(dir: &Path, index: &DiskIndex, name: &str, blob: &[u8], replace: bool) {
    let _zone = victory_tracy::zone!("pipeline blob: write");
    let path = path_of(dir, name);
    let key = parse_hex(name);
    if !replace
        && key.is_none_or(|k| index.contains(&k))
        && std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > HEADER as u64)
    {
        if let Some(key) = key {
            index.insert(key);
        }
        return;
    }
    let began = Instant::now();
    let seq = TMP_SEQ.fetch_add(1, Relaxed);
    let tmp = path.with_extension(format!("{}.{seq}.tmp", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let parent = path.parent().expect("blob path has a parent");
        ensure_parent_dir(parent)?;
        let mut file = match std::fs::File::create(&tmp) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                created_dirs()
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(parent);
                ensure_parent_dir(parent)?;
                std::fs::File::create(&tmp)?
            }
            result => result?,
        };
        use std::io::Write;
        let hdr = header(blob);
        // Zero-copy write for blobs > 64 KiB avoids multi-MB scratch allocation
        // and copy churn in thread-local `WRITE_BUF`.
        if blob.len() > 64 * 1024 {
            file.write_all(&hdr)?;
            file.write_all(blob)?;
        } else {
            thread_local! {
                static WRITE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
            }
            WRITE_BUF.with(|buf| {
                let mut buf = buf.borrow_mut();
                buf.clear();
                buf.reserve(HEADER + blob.len());
                buf.extend_from_slice(&hdr);
                buf.extend_from_slice(blob);
                let result = file.write_all(&buf);
                buf.clear();
                result
            })?;
        }
        drop(file);
        std::fs::rename(&tmp, &path)
    })();
    COUNTS.write.add(began.elapsed());
    match written {
        Ok(()) => {
            if replace
                && let Some(pack) = loaded_pack()
            {
                pack.invalidate(name);
            }
            if let Some(key) = key {
                index.insert(key);
            }
            COUNTS.written.fetch_add(1, Relaxed);
            COUNTS.written_bytes.fetch_add((HEADER + blob.len()) as u64, Relaxed);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if COUNTS.write_failed.fetch_add(1, Relaxed) == 0 {
                tracing::warn!(error = %e, path = %path.display(), "pipeline blobs: an entry was not written");
            }
        }
    }
}

/// The host's sweep checks once per second. Start a save at most every
/// 20 s here, including a rebuilt manifest that only reused existing blobs.
pub(crate) fn save_soon() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < LAST.load(Relaxed) + 20_000 {
        return;
    }
    let written = COUNTS.written.load(Relaxed);
    if WRITTEN.load(Relaxed) == written && !metadata_pending() {
        return;
    }
    LAST.store(now, Relaxed);
    WRITTEN.store(written, Relaxed);
    request_save();
}

fn metadata_pending() -> bool {
    super::created::waiting() || super::manifest::waiting()
}

/// Cumulative shader-translation and pipeline-blob cache counts since start
/// (`pending_writes` is the live writer queue depth). Non-destructive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheSummary {
    shader_hits: u64,
    shader_misses: u64,
    shader_store_failures: u64,
    loaded_with_blob: u64,
    made_without: u64,
    no_entry: u64,
    damaged: u64,
    refused: u64,
    written: u64,
    pending_writes: u64,
    write_failed: u64,
    no_blob_from_host: u64,
    not_kept_no_room: u64,
}

/// Pipelines begun without a usable cached blob so far (no entry, damaged, or
/// refused). Counted before host compile so cold-cache runs retire extra
/// warm-start workers immediately.
pub(super) fn uncached_creations() -> u64 {
    let refused: u64 = REFUSED.lock().unwrap_or_else(|e| e.into_inner()).values().sum();
    COUNTS.absent.load(Relaxed) + COUNTS.damaged.load(Relaxed) + refused
}

/// The first drain may occur either before or after the render-phase fence.
/// Report cumulative totals at both, without draining counters or flushing the writer.
pub(super) fn report_cache_reuse(checkpoint: &'static str) {
    if checkpoint == "render phases" {
        trim_pack_working_set_async();
    }
    let (shader_hits, shader_misses) = crate::shader_cache::counts();
    let summary = COUNTS.cache_summary(
        (shader_hits, shader_misses, crate::shader_cache::store_failures()),
        LOADED.load(Relaxed),
        MADE.load(Relaxed),
        &REFUSED,
    );
    // Normal launcher logs use info. Distinguish a manifest refresh
    // from driver refusals or a cache that cannot be persisted.
    tracing::info!(
        checkpoint,
        shader_hits = summary.shader_hits,
        shader_misses = summary.shader_misses,
        shader_store_failures = summary.shader_store_failures,
        loaded_with_blob = summary.loaded_with_blob,
        made_without = summary.made_without,
        no_entry = summary.no_entry,
        damaged = summary.damaged,
        refused = summary.refused,
        written = summary.written,
        pending_writes = summary.pending_writes,
        write_failed = summary.write_failed,
        no_blob_from_host = summary.no_blob_from_host,
        not_kept_no_room = summary.not_kept_no_room,
        "pipelines: {checkpoint} cache reuse"
    );
}

/// Checkpoint a short startup even if the next sweep or normal exit
/// never happens. The progress thread never waits for disk I/O.
pub(super) fn startup_drained() {
    if metadata_pending() {
        request_save();
    }
    trim_pack_working_set_async();
    report_cache_reuse("startup");
}

fn request_save() {
    // The flag has the next writer to take a job save first
    // ([`run_writer`]); the job wakes one if all are idle.
    CREATED_WANTED.store(true, Release);
    send(Job::Created);
}

/// At the end (`end_title`): waits up to 2 s for the
/// writer's queue to be written, then says the counts.
pub(crate) fn end() {
    let (lock, done) = &FLUSH;
    let held = lock.lock().unwrap_or_else(|e| e.into_inner());
    drop(
        done.wait_timeout_while(held, Duration::from_secs(2), |_| {
            COUNTS.queue.load(Acquire) > 0
        })
        .unwrap_or_else(|e| e.into_inner()),
    );
    say("the end");
}

/// The counts' line, said `at` a save of the list, the end, or the
/// diagnostics report.
fn say(at: &str) {
    let refused = {
        let refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
        let n: u64 = refused.values().sum();
        let codes: Vec<String> = refused.iter().map(|(code, n)| format!("{n} with {:#x}", *code as u32)).collect();
        if codes.is_empty() { "0".to_owned() } else { format!("{n} ({})", codes.join(", ")) }
    };
    let by_kind = |timed: &[Timed; 3]| {
        KINDS.iter().zip(timed).map(|(kind, t)| format!("{kind} {}", t.text())).collect::<Vec<_>>().join("; ")
    };
    let blob_mb = KINDS
        .iter()
        .zip(&COUNTS.blob_bytes)
        .map(|(kind, b)| format!("{kind} {:.0}", b.load(Relaxed) as f64 / 1e6))
        .collect::<Vec<_>>()
        .join("; ");
    let loaded: u64 = COUNTS.with_blob.iter().map(Timed::n).sum();
    let made: u64 = COUNTS.without.iter().map(Timed::n).sum();
    tracing::debug!(
        at,
        loaded_with_blob = loaded,
        made_without = made,
        no_entry = COUNTS.absent.load(Relaxed),
        damaged = COUNTS.damaged.load(Relaxed),
        refused = %refused,
        written = COUNTS.written.load(Relaxed),
        written_mb = format_args!("{:.1}", COUNTS.written_bytes.load(Relaxed) as f64 / 1e6),
        write_failed = COUNTS.write_failed.load(Relaxed),
        no_blob_from_host = COUNTS.blob_failed.load(Relaxed),
        queue_now = COUNTS.queue.load(Relaxed),
        queue_peak = COUNTS.queue_peak.load(Relaxed),
        queue_peak_mb = format_args!("{:.1}", COUNTS.queue_bytes_peak.load(Relaxed) as f64 / 1e6),
        not_kept_no_room = COUNTS.no_room.load(Relaxed),
        waits_for_room = %COUNTS.room_wait.text(),
        writes = %COUNTS.write.text(),
        get_cached_blob = %COUNTS.get_blob.text(),
        reads = %COUNTS.read.text(),
        create_with_blob = %by_kind(&COUNTS.with_blob),
        create_without = %by_kind(&COUNTS.without),
        blob_mb = %blob_mb,
        "pipeline blobs since the start: pipelines created with their blob and made without one (no entry \
         on disk, a damaged entry, or a blob the host refused, by result code), entries written by the writer \
         thread and their MB, its queue now and at most (entries and MB), blobs not kept for want of room in it, \
         and the times: waits for room, writes, GetCachedBlob, reads, creation with a blob and without by kind, \
         and the MB of the blobs created with by kind"
    );
}

/// The diagnostics report's line (`copystat`).
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    say("the diagnostics report");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_loads_are_not_disk_loads() {
        let loaded = AtomicU64::new(0);
        let disk = AtomicU64::new(0);
        BlobSource::Queued.accepted(&loaded, &disk);
        assert_eq!((loaded.load(Relaxed), disk.load(Relaxed)), (1, 0));
        BlobSource::Disk.accepted(&loaded, &disk);
        assert_eq!((loaded.load(Relaxed), disk.load(Relaxed)), (2, 1));
    }

    #[test]
    fn rejected_queued_blob_retries_without_counting_a_load() {
        let name = "test-refused-queued-blob";
        let code = windows::core::HRESULT(0x8004_7a01u32 as i32);
        let before = (LOADED.load(Relaxed), DISK_LOADED.load(Relaxed));
        let attempts = RefCell::new(Vec::new());
        {
            let mut q = QUEUED.write().unwrap();
            let map = q.get_or_insert_with(HashMap::new);
            map.insert(name.into(), Arc::from([7u8]));
            QUEUED_LEN.store(map.len(), Release);
        }
        let source = read(name);
        let result = pipeline(name, "compute", |attempt| {
            attempts.borrow_mut().push(attempt.cached.map(|bytes| bytes.to_vec()));
            Err(windows::core::Error::from(code))
        });
        {
            let mut q = QUEUED.write().unwrap();
            let map = q.as_mut().unwrap();
            map.remove(name);
            QUEUED_LEN.store(map.len(), Release);
        }
        let refused = REFUSED.lock().unwrap().remove(&code.0);
        assert!(matches!(source, Found::Blob(_, BlobSource::Queued)));
        assert!(result.is_err());
        assert_eq!(refused, Some(1));
        assert_eq!(attempts.into_inner(), [Some(vec![7]), None]);
        assert_eq!((LOADED.load(Relaxed), DISK_LOADED.load(Relaxed)), before);
    }

    #[test]
    fn cache_summary_reads_cumulative_counters_without_resetting() {
        let counts = Counts::new();
        counts.absent.store(2, Relaxed);
        counts.damaged.store(1, Relaxed);
        counts.written.store(3, Relaxed);
        counts.queue.store(1, Relaxed);
        counts.write_failed.store(1, Relaxed);
        counts.blob_failed.store(2, Relaxed);
        counts.no_room.store(1, Relaxed);
        let refused = Mutex::new(BTreeMap::from([(0x8007_0057_u32 as i32, 1), (0x887A_0021_u32 as i32, 2)]));

        let first = counts.cache_summary((1200, 3, 1), 3806, 4, &refused);
        let again = counts.cache_summary((1200, 3, 1), 3806, 4, &refused);
        assert_eq!(first, again);
        assert_eq!(
            first,
            CacheSummary {
                shader_hits: 1200,
                shader_misses: 3,
                shader_store_failures: 1,
                loaded_with_blob: 3806,
                made_without: 4,
                no_entry: 2,
                damaged: 1,
                refused: 3,
                written: 3,
                pending_writes: 1,
                write_failed: 1,
                no_blob_from_host: 2,
                not_kept_no_room: 1,
            }
        );
        assert_eq!(refused.lock().unwrap().len(), 2);

        counts.written.store(4, Relaxed);
        counts.queue.store(0, Relaxed);
        *refused.lock().unwrap().entry(0x887A_0020_u32 as i32).or_default() += 1;
        let after_second_batch = counts.cache_summary((1850, 5, 2), 6035, 6, &refused);
        assert_eq!(after_second_batch.loaded_with_blob, 6035);
        assert_eq!(after_second_batch.made_without, 6);
        assert_eq!(after_second_batch.shader_hits, 1850);
        assert_eq!(after_second_batch.shader_misses, 5);
        assert_eq!(after_second_batch.shader_store_failures, 2);
        assert_eq!(after_second_batch.refused, 4);
        assert_eq!(after_second_batch.written, 4);
        assert_eq!(after_second_batch.pending_writes, 0);
        assert_eq!(refused.lock().unwrap().len(), 3);
    }

    #[test]
    fn stalled_driver_snapshot_is_bounded_and_never_waits_for_the_registry() {
        let calls = Mutex::new(
            (0..6u32)
                .map(|i| (u64::from(i), i, "make", format!("key-{i}"), Arc::from(""), 0))
                .collect(),
        );
        let held = calls.lock().unwrap();
        assert_eq!(stall_snapshot(&calls), "pipeline calls unavailable");
        drop(held);
        let note = stall_snapshot(&calls);
        assert!(note.contains("key-3") && !note.contains("key-4") && note.ends_with("2 more"));
    }

    #[test]
    fn only_graphics_and_mesh_record_warm_manifest_names() {
        let _ = take_last_name();
        for kind in ["graphics", "mesh", "compute"] {
            let (skipped, passed) = unless_on_disk(false, || pass_over_if_on_disk(kind, "name"));
            assert!(!skipped && !passed);
            assert_eq!(take_last_name().as_deref(), (kind != "compute").then_some("name"));
        }
    }

    #[test]
    fn scan_uses_metadata_and_load_validates_payload() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("victory-blob-scan-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let name = "01000000000000000000000000000000";
        let key = parse_hex(name).unwrap();
        let path = path_of(&root, name);
        let other = "02000000000000000000000000000000";
        let other_key = parse_hex(other).unwrap();
        let other_path = path_of(&root, other);
        std::fs::create_dir(path.parent().unwrap())?;
        std::fs::create_dir(other_path.parent().unwrap())?;
        std::fs::write(&path, [0u8; HEADER + 1])?;
        std::fs::write(&other_path, [0u8; HEADER])?;
        let index = DiskIndex::scan(&root);
        assert!(index.contains(&key));
        assert!(!index.contains(&other_key));
        assert!(validated_payload(&std::fs::read(&path)?).is_none());

        index.remove(&key);
        write(&root, &index, name, b"repaired", true);
        assert!(index.contains(&key));
        let mut bytes = std::fs::read(&path)?;
        assert_eq!(validated_payload(&bytes), Some(b"repaired".as_slice()));
        bytes[HEADER] ^= 1;
        assert!(validated_payload(&bytes).is_none());

        std::fs::remove_file(&path)?;
        std::fs::remove_dir(path.parent().unwrap())?;
        write(&root, &index, name, b"recreated directory", false);
        assert_eq!(
            validated_payload(&std::fs::read(&path)?),
            Some(b"recreated directory".as_slice())
        );
        std::fs::remove_file(&path)?;
        std::fs::remove_file(&other_path)?;
        std::fs::remove_dir(path.parent().unwrap())?;
        std::fs::remove_dir(other_path.parent().unwrap())?;
        std::fs::remove_dir(root)
    }

    #[test]
    fn flush_waits_for_writes_on_every_shard() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("victory-blob-writers-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        use_pipeline_cache(root.clone());
        let dir = entries().expect("pipeline cache has an entries directory");
        assert!(dir.starts_with(&root));

        let keys: Vec<_> = (0..32).map(|i| format!("{i:032x}")).collect();
        for name in &keys {
            queue(name, Arc::from(name.as_bytes()), false);
        }
        let last = &keys[0];
        queue(last, Arc::from(b"replacement".as_slice()), true);
        end();

        assert_eq!(COUNTS.queue.load(Acquire), 0);
        for name in &keys {
            let path = path_of(dir, name);
            let bytes = std::fs::read(&path)?;
            let expected = if name == last {
                b"replacement".as_slice()
            } else {
                name.as_bytes()
            };
            assert_eq!(validated_payload(&bytes), Some(expected));
            assert!(on_disk(name));
            assert!(valid_payload(name));
            if name == last {
                // A stale index entry or a file with the right length is not enough.
                let mut damaged = bytes;
                damaged[HEADER] ^= 1;
                std::fs::write(&path, damaged)?;
                assert!(!valid_payload(name));
            }
            std::fs::remove_file(path)?;
            assert!(!valid_payload(name));
        }
        std::fs::remove_dir(dir.join("00"))?;
        std::fs::remove_dir(dir)?;
        std::fs::remove_dir(root)
    }

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    /// Whether `f`, run on a thread of its own, returns within `within`.
    fn returns_within<T: Send + 'static>(
        f: impl FnOnce() -> T + Send + 'static,
        within: Duration,
    ) -> (std::sync::mpsc::Receiver<T>, bool) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(within) {
            Ok(v) => {
                let (tx, rx) = std::sync::mpsc::channel();
                let _ = tx.send(v);
                (rx, true)
            }
            Err(_) => (rx, false),
        }
    }

    #[test]
    fn producers_wait_for_room_and_go_on_when_writers_drain() {
        let gate = Arc::new(ByteGate::new());
        assert!(gate.acquire(60, 100, Duration::from_secs(5)));
        let waiting = Arc::clone(&gate);
        let (rx, returned) =
            returns_within(move || waiting.acquire(60, 100, Duration::from_secs(10)), Duration::from_millis(200));
        assert!(!returned, "a producer over the cap must wait for room");
        assert_eq!(gate.queued(), 60);
        gate.release(60);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true), "room made, the producer goes on");
        assert_eq!(gate.queued(), 60);
        gate.release(60);
        assert_eq!(gate.queued(), 0);
    }

    #[test]
    fn a_blob_over_the_cap_goes_alone_and_a_wait_is_bounded() {
        let gate = ByteGate::new();
        // Larger than the cap, into an empty queue: never a deadlock.
        assert!(gate.acquire(500, 100, Duration::from_millis(50)));
        // Nothing else fits beside it; the wait ends and the blob is not kept.
        let began = Instant::now();
        assert!(!gate.acquire(1, 100, Duration::from_millis(50)));
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(gate.queued(), 500, "a blob refused room is not counted");
        gate.release(500);
        assert!(gate.acquire(1, 100, Duration::from_millis(50)));
    }

    #[test]
    fn only_pipeline_workers_wait_for_room() {
        // A title thread (any thread not marked) never waits.
        assert_eq!(room_patience(), Duration::ZERO);
        let gate = ByteGate::new();
        assert!(gate.acquire(90, 100, room_patience()));
        let began = Instant::now();
        assert!(!gate.acquire(20, 100, room_patience()));
        assert!(began.elapsed() < Duration::from_secs(1));
        // A pipeline worker does, up to its patience.
        let worker = std::thread::spawn(|| {
            waits_for_room();
            room_patience()
        });
        assert_eq!(worker.join().unwrap(), ROOM_PATIENCE);
        assert_eq!(room_patience(), Duration::ZERO, "marked on the worker's thread only");
    }

    #[test]
    fn queue_cap_tightens_as_commit_headroom_drops() {
        assert_eq!(queue_cap(None), QUEUE_CAP);
        assert_eq!(queue_cap(Some(64 * GIB)), QUEUE_CAP);
        assert_eq!(queue_cap(Some(GIB)), GIB / 8);
        assert_eq!(queue_cap(Some(0)), QUEUE_FLOOR);
        let mut last = 0;
        for headroom in (0..=8 * GIB).step_by(64 * MIB as usize) {
            let cap = queue_cap(Some(headroom));
            assert!(cap >= last && (QUEUE_FLOOR..=QUEUE_CAP).contains(&cap));
            last = cap;
        }
    }

    #[test]
    fn the_list_is_saved_ahead_of_a_backlog_of_entries_and_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        for i in 0..1000 {
            tx.send(Job::Entry { name: format!("{i:032x}"), blob: Arc::from(b"x".as_slice()), replace: false })
                .unwrap();
        }
        let created = std::sync::atomic::AtomicBool::new(false);
        // `save_soon` after the backlog: the flag, and a token to wake an idle writer.
        created.store(true, Relaxed);
        tx.send(Job::Created).unwrap();
        drop(tx);
        let order = std::cell::RefCell::new(Vec::new());
        run_writer(rx, &created, |name, _, _| order.borrow_mut().push(name), || order.borrow_mut().push("save".into()));
        let order = order.into_inner();
        let saves: Vec<_> = order.iter().enumerate().filter(|(_, n)| *n == "save").map(|(i, _)| i).collect();
        assert_eq!(saves, [0], "saved once, before the entries queued ahead of it");
        assert_eq!(order.len(), 1001);
    }

    #[test]
    fn writers_drain_producers_under_the_cap_and_stop_at_shutdown() {
        let gate = Arc::new(ByteGate::new());
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let peak = Arc::new(AtomicU64::new(0));
        let writer = {
            let (gate, peak) = (Arc::clone(&gate), Arc::clone(&peak));
            std::thread::spawn(move || {
                let created = std::sync::atomic::AtomicBool::new(false);
                run_writer(
                    rx,
                    &created,
                    |_, blob, _| {
                        peak.fetch_max(gate.queued(), Relaxed);
                        std::thread::sleep(Duration::from_micros(200));
                        gate.release(blob.len() as u64);
                    },
                    || {},
                );
            })
        };
        let producers: Vec<_> = (0..8)
            .map(|p| {
                let (gate, tx) = (Arc::clone(&gate), tx.clone());
                std::thread::spawn(move || {
                    for i in 0..50 {
                        let blob: Arc<[u8]> = Arc::from(vec![0u8; 1024]);
                        assert!(gate.acquire(1024, 8 * 1024, Duration::from_secs(30)));
                        tx.send(Job::Entry { name: format!("{p}-{i}"), blob, replace: false }).unwrap();
                    }
                })
            })
            .collect();
        for p in producers {
            p.join().unwrap();
        }
        drop(tx);
        let (_, stopped) = returns_within(move || writer.join().is_ok(), Duration::from_secs(30));
        assert!(stopped, "the writer stops once its senders are gone");
        assert_eq!(gate.queued(), 0);
        assert!(peak.load(Relaxed) <= 8 * 1024, "never more queued than the cap");
    }

    #[test]
    fn tdr_marker_write_and_one_shot_consumption() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "victory-tdr-marker-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;

        let hr = 0x887a_0006_u32 as i32;
        record_tdr_marker_in(&root, hr)?;
        let marker = root.join(TDR_MARKER_FILE);
        assert!(marker.is_file());
        let text = std::fs::read_to_string(&marker)?;
        assert!(text.contains("timestamp="));
        assert!(text.contains("hresult=0x887a0006"));

        let first = consume_tdr_marker_in(&root, true, Duration::from_secs(1800));
        assert_eq!(first, TdrRecoveryOutcome { consumed: true, purged: 0 });
        assert!(!marker.exists(), "marker must be deleted immediately on first consume");

        let second = consume_tdr_marker_in(&root, true, Duration::from_secs(1800));
        assert_eq!(second, TdrRecoveryOutcome { consumed: false, purged: 0 });

        std::fs::remove_dir_all(&root)
    }

    #[test]
    fn tdr_purge_removes_recent_blobs_and_packs_but_keeps_old_files() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "victory-tdr-purge-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let blobs_dir = root.join("blobs");
        let pix_dir = root.join("blobs-pix");
        std::fs::create_dir_all(blobs_dir.join("0a"))?;
        std::fs::create_dir_all(blobs_dir.join("0b"))?;
        std::fs::create_dir_all(&pix_dir)?;

        let recent_loose = blobs_dir.join("0a").join("000000000000000000000000000001");
        let old_loose = blobs_dir.join("0b").join("000000000000000000000000000002");
        let recent_pack = blobs_dir.join(pack::PACK_FILE);
        let recent_next = blobs_dir.join(pack::PACK_NEXT);
        let old_pix_pack = pix_dir.join(pack::PACK_FILE);
        let unrelated = root.join("created.txt");

        let old_time = SystemTime::now() - Duration::from_secs(7200);
        std::fs::write(&recent_loose, b"recent-loose")?;
        std::fs::write(&old_loose, b"old-loose")?;
        std::fs::File::options().write(true).open(&old_loose)?.set_modified(old_time)?;
        std::fs::write(&recent_pack, b"recent-pack")?;
        std::fs::write(&recent_next, b"recent-next")?;
        std::fs::write(&old_pix_pack, b"old-pix-pack")?;
        std::fs::File::options().write(true).open(&old_pix_pack)?.set_modified(old_time)?;
        std::fs::write(&unrelated, b"keep-me")?;

        record_tdr_marker_in(&root, 0x887a_0005_u32 as i32)?;
        let outcome = consume_tdr_marker_in(&root, true, Duration::from_secs(1800));
        assert_eq!(outcome, TdrRecoveryOutcome { consumed: true, purged: 3 });
        assert!(!recent_loose.exists());
        assert!(!recent_pack.exists());
        assert!(!recent_next.exists());
        assert!(old_loose.exists(), "old loose blob outside window must be preserved");
        assert!(old_pix_pack.exists(), "old pack outside window must be preserved");
        assert!(unrelated.exists(), "non-blob metadata files must not be touched");

        // When VICTORY_TDR_PURGE is disabled, marker is still consumed one-shot
        // without deleting recent blobs.
        let kept_recent = blobs_dir.join("0a").join("000000000000000000000000000003");
        std::fs::write(&kept_recent, b"keep-when-disabled")?;
        record_tdr_marker_in(&root, 0x887a_0007_u32 as i32)?;
        let disabled = consume_tdr_marker_in(&root, false, Duration::from_secs(1800));
        assert_eq!(disabled, TdrRecoveryOutcome { consumed: true, purged: 0 });
        assert!(kept_recent.exists());
        assert!(!root.join(TDR_MARKER_FILE).exists());

        assert_eq!(parse_tdr_purge_secs(None), Duration::from_secs(1800));
        assert_eq!(parse_tdr_purge_secs(Some("900")), Duration::from_secs(900));
        assert_eq!(parse_tdr_purge_secs(Some("invalid")), Duration::from_secs(1800));
        assert_eq!(parse_tdr_purge_secs(Some("0")), Duration::from_secs(0));

        std::fs::remove_dir_all(&root)
    }
}
