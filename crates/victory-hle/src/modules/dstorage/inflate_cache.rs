//! Short-lived working set for compressed DirectStorage requests (plain zlib
//! and BCPack, including zlib-before-BCPack). Changing the camera or fast
//! travelling can repeatedly request the same compressed blocks, even when the
//! file data is already in the OS cache. Probe this before the persistent store.
use super::{BCPACK, HRESULT, MEMORY_SOURCE, Request, Scratch, SourceBytes, ZLIB};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, RwLock};
use victory_formats::bcpack::Tables;

const SHARDS: usize = 16;
const _: () = assert!(SHARDS.is_power_of_two());
const MIB: usize = 1 << 20;
const MAX_ENTRIES: usize = 4096;
const MAX_RECORD_BYTES: usize = 4 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Source {
    File {
        generation: u64,
        offset: u64,
        bytes: u32,
    },
    Memory([u8; 32]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    source: Source,
    /// Compression options (`ZLIB | BCPACK` bits) so plain zlib, raw BCPack,
    /// and zlib-before-BCPack blocks never collide on the same byte span.
    format: u8,
    size: u32,
    intermediate: u32,
}

#[derive(Default)]
struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^ (h >> 33)
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(7) ^ u64::from(i)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(7) ^ u64::from(i)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(7) ^ i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut buf = [0u8; 8];
            buf[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(7) ^ u64::from_le_bytes(buf))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }
}

struct Slot {
    key: Key,
    value: Arc<Vec<u8>>,
    referenced: AtomicBool,
}

#[derive(Default)]
struct Shard {
    used: usize,
    slots: Vec<Option<Slot>>,
    free: Vec<u32>,
    order: VecDeque<u32>,
    data: HashMap<Key, u32, std::hash::BuildHasherDefault<KeyHasher>>,
}

impl Shard {
    fn get(&self, key: &Key) -> Option<Arc<Vec<u8>>> {
        let &idx = self.data.get(key)?;
        let slot = self.slots[idx as usize].as_ref()?;
        if !slot.referenced.load(Relaxed) {
            slot.referenced.store(true, Relaxed);
        }
        Some(slot.value.clone())
    }

    // Second chance for frequently zoomed assets. A scan of unrelated world
    // data should evict cold entries first. Indexed clock sweep performs zero
    // HashMap lookups during eviction.
    fn insert(&mut self, key: Key, value: Arc<Vec<u8>>, budget: usize, retired: &mut Vec<Arc<Vec<u8>>>) {
        let cost = value.capacity();
        if cost > budget || self.data.contains_key(&key) {
            return;
        }
        while self.used + cost > budget || self.order.len() >= MAX_ENTRIES {
            let Some(idx) = self.order.pop_front() else {
                return;
            };
            let Some(slot) = self.slots[idx as usize].as_mut() else {
                continue;
            };
            let referenced = slot.referenced.get_mut();
            if *referenced {
                *referenced = false;
                self.order.push_back(idx);
                continue;
            }
            let evicted = self.slots[idx as usize].take().expect("checked Some");
            self.data.remove(&evicted.key);
            self.free.push(idx);
            self.used -= evicted.value.capacity();
            // If reserving the retirement list failed, fall back to the
            // original eviction without growing the list under the lock.
            if retired.len() < retired.capacity() {
                retired.push(evicted.value);
            }
        }
        let idx = if let Some(idx) = self.free.pop() {
            self.slots[idx as usize] = Some(Slot {
                key,
                value,
                referenced: AtomicBool::new(false),
            });
            idx
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(Some(Slot {
                key,
                value,
                referenced: AtomicBool::new(false),
            }));
            idx
        };
        self.order.push_back(idx);
        self.used += cost;
        self.data.insert(key, idx);
    }
}

/// Monotonic epoch bumped whenever memory pressure drops cached blocks so
/// worker-local free pools release recycled buffers promptly too.
static POOL_EPOCH: AtomicU64 = AtomicU64::new(0);

const FREE_POOL_MAX_BYTES: usize = 8 * MIB;
const FREE_POOL_MAX_BUFS: usize = 8;

#[derive(Default)]
struct FreePool {
    epoch: u64,
    bytes: usize,
    bufs: Vec<Vec<u8>>,
}

impl FreePool {
    fn sync_epoch(&mut self) {
        let cur = POOL_EPOCH.load(Relaxed);
        if self.epoch != cur {
            self.bufs.clear();
            self.bytes = 0;
            self.epoch = cur;
        }
    }

    /// Prefer exact capacity match, else accept the smallest buffer within
    /// `compact_tail`'s waste threshold so compacted odd-sized buffers remain
    /// reusable without inflating shard budget accounting.
    fn take(&mut self, size: usize) -> Option<Vec<u8>> {
        self.sync_epoch();
        let pos = self
            .bufs
            .iter()
            .position(|b| b.capacity() == size)
            .or_else(|| {
                self.bufs
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| {
                        let cap = b.capacity();
                        let waste = cap.saturating_sub(size);
                        cap >= size && waste < 64 * 1024 && waste < cap / 4
                    })
                    .min_by_key(|(_, b)| b.capacity())
                    .map(|(i, _)| i)
            })?;
        let mut buf = self.bufs.swap_remove(pos);
        self.bytes -= buf.capacity();
        buf.clear();
        Some(buf)
    }

    fn put(&mut self, mut buf: Vec<u8>) {
        self.sync_epoch();
        let cap = buf.capacity();
        if !(4096..=MAX_RECORD_BYTES).contains(&cap)
            || self.bufs.len() >= FREE_POOL_MAX_BUFS
            || self.bytes + cap > FREE_POOL_MAX_BYTES
        {
            return;
        }
        buf.clear();
        self.bytes += cap;
        self.bufs.push(buf);
    }
}

thread_local! {
    static RETIRED: RefCell<Vec<Arc<Vec<u8>>>> = const { RefCell::new(Vec::new()) };
    static FREE_POOL: RefCell<FreePool> = const { RefCell::new(FreePool { epoch: 0, bytes: 0, bufs: Vec::new() }) };
}

fn take_pooled_exact(size: usize) -> Option<Vec<u8>> {
    FREE_POOL
        .try_with(|p| p.borrow_mut().take(size))
        .ok()
        .flatten()
}

fn return_pooled(buf: Vec<u8>) {
    let _ = FREE_POOL.try_with(|pool| pool.borrow_mut().put(buf));
}

fn recycle_retired(retired: &mut Vec<Arc<Vec<u8>>>) {
    let _ = FREE_POOL.try_with(|pool| {
        let mut pool = pool.borrow_mut();
        for arc in retired.drain(..) {
            if let Some(buf) = Arc::into_inner(arc) {
                pool.put(buf);
            }
        }
    });
    retired.clear();
}

// Reserve before locking. At most one full shard can be retired per insert.
// The caller retains the new value even if a concurrent miss won the race.
fn insert_and_collect(
    bucket: &RwLock<Shard>,
    key: Key,
    decoded: &Arc<Vec<u8>>,
    limit: usize,
    retired: &mut Vec<Arc<Vec<u8>>>,
) {
    debug_assert!(retired.is_empty());
    let _ = retired.try_reserve_exact(MAX_ENTRIES);
    bucket.write().unwrap_or_else(|e| e.into_inner()).insert(key, decoded.clone(), limit, retired);
}

/// Reclaim large unused tails on short zlib streams before publishing into the
/// cache so budget accounting matches actual decoded bytes without penalizing
/// exact-fit blocks.
fn compact_tail(data: Vec<u8>) -> Vec<u8> {
    let len = data.len();
    let cap = data.capacity();
    let wasted = cap.saturating_sub(len);
    if wasted >= 64 * 1024 && wasted >= cap / 4 {
        let mut tight = Vec::new();
        if tight.try_reserve_exact(len).is_ok() {
            tight.extend_from_slice(&data);
            return_pooled(data);
            return tight;
        }
    }
    data
}

fn allocate_output(
    request: &Request,
    mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), std::collections::TryReserveError>,
    release: impl FnOnce(),
) -> Result<Vec<u8>, HRESULT> {
    let size = request.destination_size as usize;
    let mut data = Vec::new();
    if reserve(&mut data, size).is_err() {
        release();
        reserve(&mut data, size).map_err(|_| {
            super::fail(request, super::E_OUTOFMEMORY, "allocating zlib output")
        })?;
    }
    Ok(data)
}

fn inflate_uninit(source: &[u8], data: &mut Vec<u8>, size: usize) -> Result<(), HRESULT> {
    let _zone = victory_tracy::zone!("dstorage: inflate");
    super::stats::timed(super::Phase::Inflate, || {
        debug_assert!(data.is_empty());
        if super::use_libdeflate()
            && let Some(result) = super::DECOMP.with_borrow_mut(|slot| {
                let decoder = slot.as_mut()?;
                Some(decoder.zlib_uninit(source, &mut data.spare_capacity_mut()[..size]))
            })
        {
            let written = result.map_err(|_| super::INVALID_DATA)?;
            assert!(written <= size);
            // SAFETY: libdeflate verified the stream and initialized this
            // prefix of the reserved storage. Never expose the unused tail.
            unsafe { data.set_len(written) };
            return Ok(());
        }
        // zlib-rs requires initialized storage. Also use it if libdeflate
        // couldn't allocate a decompressor on this worker.
        data.resize(size, 0);
        let result = super::inflate_zlib(source, data);
        data.truncate(result.unwrap_or(0));
        result.map(|_| ()).map_err(|_| super::INVALID_DATA)
    })
}

fn budget_mb(ram: Option<u64>) -> usize {
    match ram {
        Some(48..) => 768,
        Some(24..) => 512,
        Some(15..) => 192,
        _ => 0,
    }
}

fn budget() -> usize {
    #[cfg(test)]
    if let Some(limit) = tests::LIMIT.get() {
        return limit;
    }
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let mb = std::env::var("VICTORY_INFLATE_CACHE_MB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_else(|| budget_mb(super::total_ram_gib()))
            .min(2048);
        tracing::info!(mb, "dstorage: decoded zlib working set");
        mb * MIB / SHARDS
    })
}

static CACHE: OnceLock<[RwLock<Shard>; SHARDS]> = OnceLock::new();

/// Give back disposable decoded blocks under resource pressure. In-flight
/// copies own their Arcs. Drop each shard outside its lock, before the next.
#[cold]
pub(super) fn release_decoded() {
    POOL_EPOCH.fetch_add(1, Relaxed);
    let _ = FREE_POOL.try_with(|p| p.borrow_mut().sync_epoch());
    if let Some(shards) = CACHE.get() {
        for shard in shards {
            let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
            let old = std::mem::take(&mut *guard);
            drop(guard);
            drop(old);
        }
    }
}

/// Evicts at least `target` bytes from cached decoded blocks using a rotating
/// shard cursor and second-chance `referenced` pass before force-evicting hot
/// blocks, avoiding repeated wipes of shard 0 or the entire 192–768 MiB cache.
#[cold]
pub(super) fn release_decoded_partial(target: usize) {
    POOL_EPOCH.fetch_add(1, Relaxed);
    let _ = FREE_POOL.try_with(|p| p.borrow_mut().sync_epoch());
    static EVICT_CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let Some(shards) = CACHE.get() else { return };
    let start = EVICT_CURSOR.fetch_add(1, Relaxed) % SHARDS;
    let mut freed = 0usize;
    let mut retired = Vec::new();
    let _ = retired.try_reserve_exact(MAX_ENTRIES);
    for force in [false, true] {
        for step in 0..SHARDS {
            if freed >= target {
                return;
            }
            let shard = &shards[(start + step) % SHARDS];
            let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
            let mut checked = 0usize;
            let max_checks = guard.order.len();
            while freed < target && checked < max_checks {
                let Some(idx) = guard.order.pop_front() else {
                    break;
                };
                checked += 1;
                let Some(slot) = guard.slots[idx as usize].as_mut() else {
                    continue;
                };
                let referenced = slot.referenced.get_mut();
                if !force && *referenced {
                    *referenced = false;
                    guard.order.push_back(idx);
                    continue;
                }
                let evicted = guard.slots[idx as usize].take().expect("checked Some");
                guard.data.remove(&evicted.key);
                guard.free.push(idx);
                let cap = evicted.value.capacity();
                guard.used -= cap;
                freed += cap;
                if retired.len() < retired.capacity() {
                    retired.push(evicted.value);
                }
            }
            drop(guard);
            retired.clear();
        }
    }
}

fn shard(key: &Key) -> &'static RwLock<Shard> {
    let shards = CACHE.get_or_init(|| std::array::from_fn(|_| RwLock::default()));
    let seed = match key.source {
        Source::File {
            generation, offset, ..
        } => offset ^ generation.wrapping_mul(0x9e3779b97f4a7c15),
        Source::Memory(bytes) => u64::from_le_bytes(bytes[..8].try_into().unwrap()),
    } ^ u64::from(key.format).wrapping_mul(0x517cc1b727220a95)
        ^ u64::from(key.intermediate).wrapping_mul(0x2545f4914f6cdd1d);
    &shards[(seed.wrapping_mul(0x9e3779b97f4a7c15) >> (64 - SHARDS.trailing_zeros())) as usize]
}

fn count(hit: bool, size: usize, memory: bool) {
    static REPORT: OnceLock<bool> = OnceLock::new();
    if !*REPORT.get_or_init(|| std::env::var("VICTORY_INFLATE_STATS").as_deref() == Ok("1")) {
        return;
    }
    static REQUESTS: AtomicU64 = AtomicU64::new(0);
    static MEMORY: AtomicU64 = AtomicU64::new(0);
    static HITS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    if hit {
        HITS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size as u64, Relaxed);
    }
    if memory {
        MEMORY.fetch_add(1, Relaxed);
    }
    let requests = REQUESTS.fetch_add(1, Relaxed) + 1;
    if requests % 1024 == 0 {
        tracing::info!(
            requests,
            memory = MEMORY.load(Relaxed),
            hits = HITS.load(Relaxed),
            reused_mb = BYTES.load(Relaxed) >> 20,
            "dstorage: zlib reuse"
        );
    }
}

pub(super) enum Entry<'a> {
    Decoded(Arc<Vec<u8>>),
    Uncached(Scratch),
    Replay(SourceBytes<'a>),
}

impl Entry<'_> {
    pub(super) fn fill(self, request: &Request, out: &mut [u8]) -> Result<usize, HRESULT> {
        let bytes: &[u8] = match &self {
            Self::Decoded(bytes) => bytes,
            Self::Uncached(bytes) => bytes,
            Self::Replay(source) => {
                // A changed reread can succeed with a shorter stream. Replay
                // only on final failure, or the bad stream can taint the tail
                // of a successful request. Recovery copies only verified bytes.
                return recover(request, source, out).or_else(|why| {
                    super::inflate(source, out).map_err(|hr| {
                        super::fail_with_read(request, hr, &format!("zlib ({why})"), Some(source.len()))
                    })
                });
            }
        };
        out[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }
}

pub(super) enum Lookup {
    Hit(Arc<Vec<u8>>),
    Miss(Miss),
    Direct,
}

// None still needs private scratch for replay, but won't populate the cache.
pub(super) struct Miss(Option<(Key, usize)>);

/// File reads are stable for the life of the open, read-only, FILE_SHARE_READ
/// handle. A new open always receives a fresh generation, even at the same
/// path and object address. Memory sources can be overwritten between reads.
pub(super) fn lookup(request: &Request) -> Lookup {
    lookup_with_limit(request, budget())
}

/// Fast sampled 64-bit fingerprint gate for large `MEMORY_SOURCE` payloads:
/// never decides equality (cache keys remain full 256-bit BLAKE3), only avoids
/// hashing up to 4 MiB of one-shot runtime streams on first sight.
fn memory_source_seen(bytes: &[u8], format: u8, dest_size: u32, intermediate: u32) -> bool {
    const SLOTS: usize = 4096;
    static SEEN: [std::sync::atomic::AtomicU64; SLOTS] =
        [const { std::sync::atomic::AtomicU64::new(0) }; SLOTS];
    let take = |off: usize| -> u64 {
        let end = (off + 8).min(bytes.len());
        let mut buf = [0u8; 8];
        buf[..end - off].copy_from_slice(&bytes[off..end]);
        u64::from_le_bytes(buf)
    };
    let mut h = (bytes.len() as u64)
        ^ (u64::from(dest_size) << 24)
        ^ (u64::from(format) << 56)
        ^ u64::from(intermediate).wrapping_mul(0x2545_f491_4f6c_dd1d);
    h = (h.rotate_left(7) ^ take(0)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h = (h.rotate_left(7) ^ take(bytes.len() / 2)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h = (h.rotate_left(7) ^ take(bytes.len().saturating_sub(8))).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let fp = h | 1;
    let slot = &SEEN[((fp >> 16) as usize) & (SLOTS - 1)];
    if slot.load(Relaxed) == fp {
        return true;
    }
    slot.store(fp, Relaxed);
    false
}

fn lookup_with_limit(request: &Request, limit: usize) -> Lookup {
    let format_bits = request.options & (ZLIB | BCPACK);
    if format_bits == 0 || (request.options & !(ZLIB | BCPACK | MEMORY_SOURCE)) != 0 {
        return Lookup::Direct;
    }
    let size = request.destination_size;
    if size as usize > MAX_RECORD_BYTES || request.source_size == 0 || request.source.is_null() {
        return Lookup::Direct;
    }
    let is_bcpack = format_bits & BCPACK != 0;
    if is_bcpack {
        if size == 0 || size as usize > limit {
            return Lookup::Direct;
        }
    } else if size < 4096 || size as usize > limit {
        return Lookup::Miss(Miss(None));
    }
    let memory = request.options & MEMORY_SOURCE != 0;
    if memory && request.source_size as usize > MAX_RECORD_BYTES {
        return Lookup::Direct;
    }
    let intermediate = if format_bits & ZLIB != 0 && format_bits & BCPACK != 0 {
        request.intermediate_size
    } else {
        0
    };
    let source = if memory {
        // SAFETY: request validation and lifetime are the same as read_source.
        let bytes = unsafe {
            std::slice::from_raw_parts(request.source.cast::<u8>(), request.source_size as usize)
        };
        // Skip full multi-MB BLAKE3 on one-shot large MEMORY_SOURCE chunks until
        // the same sampled fingerprint is observed a second time.
        if bytes.len() > 16 * 1024 && !memory_source_seen(bytes, format_bits as u8, size, intermediate) {
            return Lookup::Miss(Miss(None));
        }
        Source::Memory(*blake3::hash(bytes).as_bytes())
    } else {
        // SAFETY: file reference is held by this worker until completion.
        let file = unsafe { &*request.source.cast::<super::Instance<super::File>>() };
        Source::File {
            generation: file.state.generation,
            offset: request.offset,
            bytes: request.source_size,
        }
    };
    let key = Key {
        source,
        format: format_bits as u8,
        size,
        intermediate,
    };
    let bucket = shard(&key);
    let hit = bucket.read().unwrap_or_else(|e| e.into_inner()).get(&key);
    count(hit.is_some(), size as usize, memory);
    match hit {
        Some(data) => Lookup::Hit(data),
        None => Lookup::Miss(Miss(Some((key, limit)))),
    }
}

impl Miss {
    /// Promote a verified disk hit using the same key, admission limits and
    /// retirement path as a fresh decode. A failed copy is just a cache miss.
    pub(super) fn remember_stored(self, bytes: &[u8]) {
        let Some((key, limit)) = self.0 else { return };
        let size = key.size as usize;
        let mut data = Vec::new();
        if bytes.len() > size || data.try_reserve_exact(bytes.len()).is_err() {
            return;
        }
        data.extend_from_slice(bytes);
        Self::remember(key, limit, data);
    }

    // No lock held during I/O, decoding or copying to the title. Cache only
    // successful results, and never remember uninitialised destination tails.
    pub(super) fn serve<'a>(
        self,
        request: &Request,
        bc: u8,
        tables: Option<&Tables>,
        compressed: SourceBytes<'a>,
    ) -> Result<Entry<'a>, HRESULT> {
        let size = request.destination_size as usize;
        if let Some(tables) = tables {
            let Some((key, limit)) = self.0 else {
                let mut data = Scratch::intermediate(size).map_err(|_| {
                    super::fail(request, super::E_OUTOFMEMORY, "allocating BCPack output")
                })?;
                super::stats::timed(super::Phase::Unpack, || {
                    victory_formats::bcpack::decode(bc, &compressed, &mut data, tables)
                })
                .map_err(|e| super::fail(request, super::INVALID_DATA, &e.to_string()))?;
                return Ok(Entry::Uncached(data));
            };
            let mut data = match take_pooled_exact(size) {
                Some(buf) => buf,
                None => allocate_output(request, Vec::try_reserve_exact, || {
                    release_decoded_partial(size.max(32 * MIB));
                })?,
            };
            data.resize(size, 0);
            if let Err(e) = super::stats::timed(super::Phase::Unpack, || {
                victory_formats::bcpack::decode(bc, &compressed, &mut data, tables)
            }) {
                return_pooled(data);
                return Err(super::fail(request, super::INVALID_DATA, &e.to_string()));
            }
            return Ok(Entry::Decoded(Self::remember(key, limit, data)));
        }
        let Some((key, limit)) = self.0 else {
            // Keep retryable decodes private even with the cache disabled. A
            // decoder can write past its returned prefix on padded input.
            let mut data = Scratch::intermediate(size).map_err(|_| {
                super::fail(request, super::E_OUTOFMEMORY, "allocating zlib output")
            })?;
            let Ok(n) = super::inflate(&compressed, &mut data) else {
                return Ok(Entry::Replay(compressed));
            };
            data.truncate(n);
            return Ok(Entry::Uncached(data));
        };
        let mut data = match take_pooled_exact(size) {
            Some(buf) => buf,
            None => allocate_output(request, Vec::try_reserve_exact, || {
                release_decoded_partial(size.max(32 * MIB));
            })?,
        };
        // #820/#827: a decoder may have written part of a block when it
        // fails, with no reliable byte count. Keep the same source alive
        // through recovery and any final replay inside into_destination.
        if inflate_uninit(&compressed, &mut data, size).is_err() {
            return_pooled(data);
            return Ok(Entry::Replay(compressed));
        }

        Ok(Entry::Decoded(Self::remember(key, limit, compact_tail(data))))
    }

    fn remember(key: Key, limit: usize, data: Vec<u8>) -> Arc<Vec<u8>> {
        let decoded = Arc::new(data);
        RETIRED.with_borrow_mut(|retired| {
            insert_and_collect(shard(&key), key, &decoded, limit, retired);
            recycle_retired(retired);
        });
        decoded
    }
}

// Reopen the archive handle with FILE_FLAG_NO_BUFFERING on failed zlib decodes
// so a second read bypasses a stale/corrupt Windows file-cache page.
#[cold]
fn reopen_uncached(file: &std::fs::File) -> Option<std::fs::File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ, ReOpenFile};

    // SAFETY: the request keeps the original handle live throughout the retry.
    let handle = unsafe {
        ReOpenFile(file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, FILE_FLAG_NO_BUFFERING)
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: ReOpenFile returned a fresh handle owned by this File.
    Some(unsafe { std::fs::File::from_raw_handle(handle) })
}

#[cold]
fn read_aligned(reader: &std::fs::File, out: &mut [u8], offset: u64) -> Option<()> {
    use std::os::windows::fs::FileExt;

    const ALIGN: usize = 4096;
    if out.is_empty() || out.len() > MAX_RECORD_BYTES {
        return None;
    }
    let skip = (offset % ALIGN as u64) as usize;
    let start = offset - skip as u64;
    let end = skip.checked_add(out.len())?;
    let span = end.checked_next_multiple_of(ALIGN)?;
    if start.checked_add(span as u64)? > i64::MAX as u64 {
        return None;
    }
    let size = span.checked_add(ALIGN - 1)?;
    let mut bytes = Vec::<u8>::new();
    bytes.try_reserve_exact(size).ok()?;
    bytes.resize(size, 0);
    let pad = bytes.as_ptr().align_offset(ALIGN);
    let aligned = bytes.get_mut(pad..pad.checked_add(span)?)?;
    if reader.seek_read(aligned, start).ok()? < end {
        return None;
    }
    out.copy_from_slice(&aligned[skip..end]);
    Some(())
}

#[cold]
fn read_retry(file: &std::fs::File, out: &mut [u8], offset: u64) -> Result<(), (usize, HRESULT)> {
    if let Some(reader) = reopen_uncached(file)
        && read_aligned(&reader, out, offset).is_some()
    {
        return Ok(());
    }
    super::read_exact_at(file, out, offset)
}

/// Failed plain file reads only. Never extend a borrowed memory span.
#[cold]
pub(super) fn recover(request: &Request, source: &[u8], out: &mut [u8]) -> Result<usize, &'static str> {
    if request.options != ZLIB {
        return Err("no archive retry for a memory source");
    }
    let file = request.file_source().ok_or("no file for archive retry")?;
    // SAFETY: queued file requests keep the original file alive until completion.
    let entry = unsafe { &(*file).state };
    retry_archive(
        source,
        out,
        entry.id.as_ref().and_then(super::store::FileId::basename),
        request.offset,
        entry.length.or_else(|| entry.file.metadata().ok().map(|m| m.len())),
        |buf, at| read_retry(&entry.file, buf, at),
    )
}

// A trailer read or size check can fail after the first decode error.
// Only a terminal decoder error can diagnose the record's contents.
#[derive(Debug, PartialEq, Eq)]
enum RetryError {
    Decode(&'static str),
    Other(&'static str),
}

impl From<&'static str> for RetryError {
    fn from(why: &'static str) -> Self {
        Self::Other(why)
    }
}

impl RetryError {
    fn reason(&self) -> &'static str {
        match *self {
            Self::Decode(why) | Self::Other(why) => why,
        }
    }
}

fn finish_record(source: &mut Vec<u8>, out: &mut [u8], tail: &[u8]) -> Result<usize, RetryError> {
    let tail = &tail[..tail.len().min(4)];
    if source.len() > MAX_RECORD_BYTES - tail.len() {
        return Err(RetryError::Other("record size outside archive retry limits"));
    }
    // A normal Vec growth here can double the buffer for just four bytes.
    source.try_reserve_exact(tail.len()).map_err(|_| "no memory for retry")?;
    source.extend_from_slice(tail);
    let n = super::inflate_zlib(source, out).map_err(RetryError::Decode)?;
    if n != out.len() {
        return Err(RetryError::Other("completed record did not fill destination"));
    }
    Ok(n)
}

// #820: distinguish transient reads from a reproducibly invalid stream.
// Bypass the pool of reopened handles. Only a complete, checksum-verified
// zlib stream can turn a failed request into a successful one.
#[cold]
fn retry_archive(
    source: &[u8],
    output: &mut [u8],
    archive: Option<&str>,
    offset: u64,
    length: Option<u64>,
    mut read: impl FnMut(&mut [u8], u64) -> Result<(), (usize, HRESULT)>,
) -> Result<usize, &'static str> {
    // Uncached requests can have much larger destinations. Bound both
    // scratch buffers before rereading, even for a tiny compressed record.
    if source.is_empty() || source.len() > MAX_RECORD_BYTES || output.len() > MAX_RECORD_BYTES {
        return Err("record size outside archive retry limits");
    }
    let mut fresh = vec![0; source.len()];
    // An I/O error can itself be ERROR_INVALID_DATA. Never interpret it as
    // a decoder failure or try adding a trailer to a partially read buffer.
    let mut read_part = |buf: &mut [u8], at, part| {
        read(buf, at).map_err(|(done, hr)| {
            tracing::warn!(
                archive, offset, part, at, requested = buf.len(), read = done,
                retry_hr = format_args!("{:#010x}", hr as u32),
                "dstorage: archive retry read failed"
            );
            "archive retry read failed"
        })
    };
    read_part(&mut fresh, offset, "record")?;
    let read_len = fresh.len();
    let digest = blake3::hash(&fresh);
    let changed = source != fresh;
    // Leave the first decoder's partial writes intact if either retry fails.
    let mut decoded = Vec::new();
    decoded.try_reserve_exact(output.len()).map_err(|_| "no memory for retry")?;
    decoded.resize(output.len(), 0);
    let mut trailer_read = 0;
    let result = super::inflate_zlib(&fresh, &mut decoded).or_else(|why| {
        // #827: some 64 KiB RPF records omit the end of the four-byte
        // Adler-32 trailer from source_size. Never read beyond EOF.
        if output.len() != 65536 || !archive.is_some_and(|name| name.ends_with(".rpf")) {
            return Err(RetryError::Decode(why));
        }
        let at = offset.checked_add(source.len() as u64).ok_or("record offset overflow")?;
        let available = length.ok_or("archive length unknown")?.saturating_sub(at);
        let tail = available.min(4) as usize;
        if tail == 0 {
            return Err(RetryError::Decode(why));
        }
        let mut extra = [0; 4];
        read_part(&mut extra[..tail], at, "trailer")?;
        trailer_read = tail;
        finish_record(&mut fresh, &mut decoded, &extra[..tail])
    });
    tracing::warn!(
        archive, offset, requested = source.len(), read = read_len, trailer_read,
        digest = %digest, changed, written = result.as_ref().ok().copied(),
        recovered = result.is_ok(), reason = result.as_ref().err().map(RetryError::reason),
        "dstorage: retried archive read with zlib-rs"
    );
    let n = result.map_err(|error| match error {
        RetryError::Decode(_) if !changed && source.iter().all(|&byte| byte == 0) => {
            "archive record was all zeros on both reads"
        }
        _ => error.reason(),
    })?;
    output[..n].copy_from_slice(&decoded[..n]);
    Ok(n)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{
        Destination, FILE_VTABLE, File, INVALID_DATA, Instance, Object, execute, store,
    };
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(in super::super) static NOTIFIED: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
        pub(in super::super) static LIMIT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    fn compressed(len: usize) -> Vec<u8> {
        let mut output = vec![0; zlib_rs::compress_bound(len)];
        let (stream, code) =
            zlib_rs::compress_slice(&mut output, &vec![0x33; len], Default::default());
        assert_eq!(code, zlib_rs::ReturnCode::Ok);
        stream.to_vec()
    }

    // Compare the actual request dispatcher with the cache disabled, on a
    // miss, and on a second request. Observe the post-fill GPU notification
    // on this worker, including when the decoder reports an error.
    fn compare(
        request: Request,
        key: Key,
        expected: Result<(), HRESULT>,
        cacheable: bool,
    ) -> Vec<u8> {
        let mut baseline = Vec::new();
        let size = request.destination_size as usize;
        for limit in [0, MIB, MIB] {
            let mut out = vec![0xa5; size];
            let request = Request {
                destination: out.as_mut_ptr().cast(),
                ..request
            };
            NOTIFIED.set(None);
            LIMIT.set(Some(limit));
            let result = execute(&request, Some(&Destination::Title)).map(drop);
            LIMIT.set(None);
            assert_eq!(result, expected, "{key:?} limit={limit}");
            assert_eq!(NOTIFIED.take(), Some((request.destination as usize, size)));
            if limit == 0 {
                baseline = out;
            } else {
                assert!(out == baseline, "cached output differed from direct output");
                assert_eq!(
                    shard(&key).read().unwrap().data.contains_key(&key),
                    cacheable
                );
            }
        }
        baseline
    }

    fn memory_request(source: &[u8], size: usize) -> (Request, Key) {
        let request = Request {
            options: ZLIB | MEMORY_SOURCE,
            source: source.as_ptr().cast(),
            offset: 0,
            source_size: source.len() as u32,
            destination_size: size as u32,
            intermediate_size: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let key = Key {
            source: Source::Memory(*blake3::hash(source).as_bytes()),
            format: ZLIB as u8,
            size: size as u32,
            intermediate: 0,
        };
        (request, key)
    }

    fn archive(
        source: &[u8],
        missing: usize,
        size: usize,
        expected: Result<(), HRESULT>,
    ) -> Vec<u8> {
        archive_with_first_read(source, missing, size, expected, None)
    }

    fn archive_with_first_read(
        source: &[u8],
        missing: usize,
        size: usize,
        expected: Result<(), HRESULT>,
        first_read: Option<&[u8]>,
    ) -> Vec<u8> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Relaxed);
        let path = std::env::temp_dir().join(format!("victory-zlib-{}-{id}.rpf", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let handle = std::fs::File::open(&path).unwrap();
        let id = store::FileId::of(path.to_str().unwrap(), &handle);
        let file = Instance {
            base: Object::new("dstorage file", &FILE_VTABLE),
            refs: std::sync::atomic::AtomicU32::new(1),
            state: File::new(handle, id),
        };
        // Feed the pooled reader a different record. Recovery always uses
        // the original handle, so no file needs to change while open.
        let alternate = path.with_extension("first");
        if let Some(bytes) = first_read {
            assert_eq!(bytes.len(), source.len());
            std::fs::write(&alternate, bytes).unwrap();
            let reader = std::fs::File::open(&alternate).unwrap();
            file.state.readers.lock().unwrap().push(reader);
        }
        let (mut request, mut key) = memory_request(source, size);
        request.source = std::ptr::from_ref(&file).cast();
        request.options = ZLIB;
        request.source_size -= missing as u32;
        key.source = Source::File {
            generation: file.state.generation,
            offset: 0,
            bytes: request.source_size,
        };
        let cacheable = expected.is_ok() && missing == 0 && first_read.is_none();
        let out = compare(request, key, expected, cacheable);
        drop(file);
        if first_read.is_some() {
            std::fs::remove_file(alternate).unwrap();
        }
        std::fs::remove_file(path).unwrap();
        out
    }

    #[test]
    fn shorter_verified_reread_cannot_publish_the_failed_decoders_tail() {
        let mut bad = compressed(8192);
        *bad.last_mut().unwrap() ^= 1;
        let mut good = compressed(4096);
        assert!(good.len() <= bad.len());
        good.resize(bad.len(), 0);

        // Prove the original decoder writes past the end of the good stream.
        let mut partial = vec![0xa5; 8192];
        assert_eq!(super::super::inflate(&bad, &mut partial), Err(INVALID_DATA));
        assert_eq!(partial[4096], 0x33);
        Scratch::intermediate(8192).unwrap().fill(0xcc);
        let out = archive_with_first_read(&good, 0, 8192, Ok(()), Some(&bad));
        assert_eq!(&out[..4096], &[0x33; 4096]);
        assert_eq!(&out[4096..], &[0xa5; 4096]);
    }

    #[test]
    fn padded_short_stream_publishes_only_the_returned_prefix() {
        // A fixed-Huffman 'A' followed by enough input padding to exercise
        // libdeflate's fast loop, which stores two bytes for one literal.
        let mut stream = vec![0x78, 0x9c, 0x73, 0x04, 0, 0, 0x42, 0, 0x42];
        stream.extend_from_slice(&[0; 64]);
        let (request, key) = memory_request(&stream, 4096);
        let out = compare(request, key, Ok(()), true);
        assert_eq!(out[0], b'A');
        assert!(out[1..].iter().all(|&byte| byte == 0xa5));
    }

    #[test]
    fn zlib_before_bcpack_exposes_only_the_inflated_bytes_on_reuse() {
        let mut retained = super::super::Scratch::intermediate(16384).unwrap();
        retained.fill(0xa5);
        let at = retained.as_ptr();
        drop(retained);
        let compressed = compressed(4096);
        let (mut request, _) = memory_request(&compressed, 8192);
        request.options |= 1 << 1;
        request.intermediate_size = 8192;
        let packed = super::super::unpacked_source(&request, 1).unwrap();
        assert_eq!(packed.as_ptr(), at);
        assert_eq!(&*packed, &[0x33; 4096]);
    }

    #[test]
    fn damaged_streams_preserve_partial_writes_error_and_untouched_tail() {
        for (size, payload) in [(65536, 65536), (393216, 393216), (393216, 393216 - 4096)] {
            let mut source = compressed(payload);
            *source.last_mut().unwrap() ^= 1;
            let out = archive(&source, 0, size, Err(INVALID_DATA));
            assert!(out[..payload].iter().all(|&b| b == 0x33));
            assert!(out[payload..].iter().rev().take(64).all(|&b| b == 0xa5));
            let (request, key) = memory_request(&source, size);
            let out = compare(request, key, Err(INVALID_DATA), false);
            assert!(out[..payload].iter().all(|&b| b == 0x33));
        }
        let (request, key) = memory_request(b"not a zlib stream", 65536);
        assert!(
            compare(request, key, Err(INVALID_DATA), false)
                .iter()
                .all(|&b| b == 0xa5)
        );
    }

    #[test]
    fn complete_short_and_truncated_records_use_the_same_destination_contract() {
        let full = compressed(65536);
        for missing in 0..=4 {
            let out = archive(&full, missing, 65536, Ok(()));
            assert!(out.iter().all(|&b| b == 0x33));
        }
        archive(&full, 5, 65536, Err(INVALID_DATA));
        archive(&full, 1, 131072, Err(INVALID_DATA));
        let (request, key) = memory_request(&full[..full.len() - 1], 65536);
        compare(request, key, Err(INVALID_DATA), false);
        // Uncacheable output sizes must continue through the ordinary path.
        let (request, key) = memory_request(&full, 4 * MIB + 1);
        let out = compare(request, key, Ok(()), false);
        assert_eq!(out[65536], 0xa5);
        let short = compressed(61440);
        let out = archive(&short, 0, 65536, Ok(()));
        assert!(out[..61440].iter().all(|&b| b == 0x33));
        assert!(out[61440..].iter().all(|&b| b == 0xa5));
    }

    fn key(i: u64) -> Key {
        Key {
            source: Source::File {
                generation: i,
                offset: 0,
                bytes: 4,
            },
            format: ZLIB as u8,
            size: 8,
            intermediate: 0,
        }
    }

    #[test]
    fn stored_result_respects_ram_admission_and_keeps_only_the_verified_prefix() {
        let key = Key { size: 16384, ..key(u64::MAX) };
        let cached = || shard(&key).read().unwrap().get(&key);
        let payload = vec![0x31; key.size as usize - 7];
        Miss(None).remember_stored(&payload);
        assert!(cached().is_none());
        Miss(Some((key, MIB))).remember_stored(&vec![0; key.size as usize + 1]);
        assert!(cached().is_none());
        Miss(Some((key, MIB))).remember_stored(&payload);
        let hit = cached().expect("disk hit retained for the next read");
        assert_eq!(hit.as_slice(), payload);
        assert_eq!(hit.capacity(), payload.len());
    }

    #[test]
    fn only_verified_bytes_become_visible_in_reserved_output() {
        let mut input = compressed(4096);
        let mut data = Vec::with_capacity(8192);
        *input.last_mut().unwrap() ^= 1;
        assert_eq!(inflate_uninit(&input, &mut data, 8192), Err(INVALID_DATA));
        assert!(data.is_empty());
        *input.last_mut().unwrap() ^= 1;
        inflate_uninit(&input, &mut data, 8192).unwrap();
        assert_eq!(data, [0x33; 4096]);
    }

    #[test]
    fn allocation_releases_once_and_retries_once_or_returns_oom() {
        let (request, _) = memory_request(b"test", 4096);
        for fail_again in [false, true] {
            let mut attempts = 0;
            let releases = std::cell::Cell::new(0);
            let result = allocate_output(&request, |data, size| {
                assert_eq!(releases.get(), attempts);
                attempts += 1;
                let fail = attempts == 1 || fail_again;
                data.try_reserve_exact(if fail { usize::MAX } else { size })
            }, || releases.set(releases.get() + 1));
            assert_eq!((attempts, releases.get()), (2, 1));
            if fail_again {
                assert_eq!(result.unwrap_err(), super::super::E_OUTOFMEMORY);
            } else {
                let data = result.unwrap();
                assert!(data.is_empty() && data.capacity() >= 4096);
            }
        }
        let data = allocate_output(&request, Vec::try_reserve_exact, || panic!("unneeded release")).unwrap();
        assert!(data.is_empty() && data.capacity() >= 4096);
    }

    #[test]
    fn full_referenced_sweep_releases_last_arcs_after_unlock_and_charges_capacity() {
        let bucket = RwLock::new(Shard::default());
        let mut retired = Vec::new();
        let mut weak = Vec::new();
        let budget = MAX_ENTRIES * 8;
        for i in 0..MAX_ENTRIES as u64 {
            let value = Arc::new(vec![3; 8]);
            weak.push(Arc::downgrade(&value));
            insert_and_collect(&bucket, key(i), &value, budget, &mut retired);
            bucket.read().unwrap().get(&key(i)).unwrap();
        }
        let active = weak[1].upgrade().unwrap();
        let mut bytes = Vec::with_capacity(budget);
        bytes.push(7);
        let decoded = Arc::new(bytes);
        insert_and_collect(&bucket, key(9000), &decoded, budget, &mut retired);
        assert_eq!(retired.len(), MAX_ENTRIES);
        assert_eq!(Arc::strong_count(&retired[0]), 1);
        assert!(weak.iter().all(|w| w.upgrade().is_some()));
        {
            let shard = bucket.try_write().expect("shard unlocked before releasing evictions");
            assert_eq!((shard.used, shard.order.len(), shard.data.len()), (budget, 1, 1));
        }
        retired.clear();
        assert!(weak[0].upgrade().is_none());
        assert_eq!(Arc::strong_count(&active), 1);
        assert_eq!(active.as_slice(), &[3; 8]);
        drop(active);
        assert!(weak.iter().all(|w| w.upgrade().is_none()));
        // A duplicate cannot evict the winner, even with a full budget.
        insert_and_collect(&bucket, key(9000), &Arc::new(vec![9; 8]), budget, &mut retired);
        assert!(retired.is_empty());
        assert!(Arc::ptr_eq(&bucket.read().unwrap().get(&key(9000)).unwrap(), &decoded));
    }

    #[test]
    fn racing_decodes_publish_only_one_value() {
        let bucket = RwLock::new(Shard::default());
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let (bucket, start) = (&bucket, &start);
                scope.spawn(move || {
                    let value = Arc::new(vec![i; 8]);
                    start.wait();
                    insert_and_collect(bucket, key(0), &value, 8, &mut Vec::new());
                    assert_eq!(value.as_slice(), &[i; 8]);
                });
            }
        });
        let shard = bucket.read().unwrap();
        assert_eq!((shard.used, shard.order.len(), shard.data.len()), (8, 1, 1));
    }

    #[test]
    fn pressure_releases_cache_ownership_but_keeps_active_copies() {
        // Clearing the process-wide cache must not race the cache hit tests.
        const CHILD: &str = "VICTORY_TEST_DSTORAGE_PRESSURE";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let bucket = shard(&key(0));
        let mut cache = bucket.write().unwrap();
        cache.insert(key(0), Arc::new(vec![7; 8]), 16, &mut Vec::new());
        cache.insert(key(1), Arc::new(vec![9; 8]), 16, &mut Vec::new());
        let active = cache.get(&key(0)).unwrap();
        let idle = Arc::downgrade(&cache.get(&key(1)).unwrap());
        drop(cache);

        release_decoded();
        assert!(idle.upgrade().is_none());
        assert_eq!(Arc::strong_count(&active), 1);
        assert_eq!(active.as_slice(), &[7; 8]);
        let mut cache = bucket.write().unwrap();
        assert_eq!((cache.used, cache.order.len(), cache.data.len()), (0, 0, 0));
        cache.insert(key(0), Arc::new(vec![3; 8]), 8, &mut Vec::new());
        assert_eq!(cache.get(&key(0)).unwrap().as_slice(), &[3; 8]);
    }

    #[test]
    fn clock_keeps_hot_entries_and_active_copies_survive_eviction() {
        let mut cache = Shard::default();
        for i in 0..2 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 16, &mut Vec::new());
        }
        let hold = cache.get(&key(0)).unwrap();
        cache.insert(key(2), Arc::new(vec![2; 8]), 16, &mut Vec::new());
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(0)).is_some());
        for i in 3..9 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 16, &mut Vec::new());
        }
        assert_eq!(hold.as_slice(), &[0; 8]);
        assert_eq!(cache.used, 16);
    }
    #[test]
    fn concurrent_misses_cannot_double_charge_or_override_a_value() {
        let mut cache = Shard::default();
        for _ in 0..4 {
            cache.insert(key(1), Arc::new(vec![3; 8]), 8, &mut Vec::new());
        }
        assert_eq!((cache.used, cache.order.len()), (8, 1));
        assert!(cache.get(&key(2)).is_none());
        assert!(cache.get(&Key { size: 7, ..key(1) }).is_none());
        cache.insert(key(3), Arc::new(vec![0; 9]), 8, &mut Vec::new());
        assert!(cache.get(&key(1)).is_some());
        assert_eq!(budget_mb(Some(8)), 0);
    }

    #[test]
    fn short_archive_trailer_requires_checksum_and_exact_length() {
        // zlib-compressed 4096 x 'A'.
        let data = [
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239, 95, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 255, 173, 16, 61,
        ];
        for missing in 1..=5 {
            let (head, tail) = data.split_at(data.len() - missing);
            let mut out = vec![0; 4096];
            let result = finish_record(&mut head.to_vec(), &mut out, tail);
            if missing == 5 {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), 4096);
                assert!(out.iter().all(|&b| b == b'A'));
            }
            assert!(finish_record(&mut head.to_vec(), &mut out, &[0; 4]).is_err());
            assert!(finish_record(&mut head.to_vec(), &mut [0; 4097], tail).is_err());
        }
    }

    #[test]
    fn oversized_retry_is_skipped_before_rereading_or_writing() {
        let mut oversized = vec![0xa5; MAX_RECORD_BYTES + 1];
        let mut small = [0x33; 16];
        assert_eq!(
            retry_archive(&small, &mut oversized, None, 0, None, |_, _| panic!("unexpected reread")),
            Err("record size outside archive retry limits")
        );
        assert_eq!(
            retry_archive(&oversized, &mut small, None, 0, None, |_, _| panic!("unexpected reread")),
            Err("record size outside archive retry limits")
        );
        assert!(oversized.iter().all(|&b| b == 0xa5));
        assert_eq!(small, [0x33; 16]);

        oversized.truncate(MAX_RECORD_BYTES);
        assert_eq!(
            finish_record(&mut oversized, &mut small, &[0; 4]),
            Err(RetryError::Other("record size outside archive retry limits"))
        );
        assert_eq!(oversized.len(), MAX_RECORD_BYTES);
    }

    #[test]
    fn file_retry_requires_a_complete_valid_stream() {
        let good = [
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239, 95, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 255, 173, 16, 61,
        ];
        let mut bad = good;
        bad[27] ^= 1;
        let mut output = vec![0; 8192];
        assert!(super::super::inflate(&bad, &mut output).is_err());
        let retry = retry_archive(&bad, &mut output, None, 123, None, |buf, _| {
            buf.copy_from_slice(&bad);
            Ok(())
        });
        assert_eq!(retry, Err("incorrect data check"));
        output.fill(0xa5);
        let n = retry_archive(&bad, &mut output, Some("test.rpf"), 123, None, |buf, _| {
            buf.copy_from_slice(&good);
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 4096);
        assert_eq!(&output[..n], &[0x41; 4096]);
        assert!(output[n..].iter().all(|&b| b == 0xa5));
    }

    #[test]
    fn zero_record_diagnosis_requires_two_complete_identical_reads() {
        let zeros = [0; 32];
        let mut damaged = zeros;
        damaged[31] = 1;
        let mut out = [0xa5; 4096];
        let raw = |bytes: &[u8]| super::super::inflate_zlib(bytes, &mut [0; 4096]).unwrap_err();
        for (first, second, expected) in [
            (zeros, zeros, "archive record was all zeros on both reads"),
            (damaged, zeros, raw(&zeros)),
            (zeros, damaged, raw(&damaged)),
            (damaged, damaged, raw(&damaged)),
        ] {
            let result = retry_archive(&first, &mut out, None, 0, None, |buf, _| {
                buf.copy_from_slice(&second);
                Ok(())
            });
            assert_eq!(result, Err(expected));
            assert_eq!(out, [0xa5; 4096]);
        }
        assert_eq!(
            retry_archive(&[], &mut out, None, 0, None, |_, _| panic!("unexpected reread")),
            Err("record size outside archive retry limits")
        );
        assert_eq!(
            retry_archive(&zeros, &mut out, None, 0, None, |_, _| Err((8, INVALID_DATA))),
            Err("archive retry read failed")
        );
        // Exercise the dispatcher with caching disabled and enabled.
        archive(&zeros, 0, 4096, Err(INVALID_DATA));
    }

    #[test]
    fn zero_record_diagnosis_excludes_trailer_bytes_and_preserves_io_errors() {
        let mut out = vec![0xa5; 65536];
        for fail_trailer in [false, true] {
            let read = |buf: &mut [u8], at| {
                if at == 0 {
                    buf.fill(0);
                } else {
                    assert_eq!(at, 32);
                    if fail_trailer {
                        return Err((0, INVALID_DATA));
                    }
                    buf.fill(1);
                }
                Ok(())
            };
            let result = retry_archive(&[0; 32], &mut out, Some("test.rpf"), 0, Some(36), read);
            let why = if fail_trailer {
                "archive retry read failed"
            } else {
                "archive record was all zeros on both reads"
            };
            assert_eq!(result, Err(why));
            assert!(out.iter().all(|&b| b == 0xa5));
        }
    }

    #[test]
    fn failed_reread_never_uses_a_partial_record_or_replaces_the_first_writes() {
        let mut record = compressed(65536);
        let mut out = vec![0xa5; 65536];
        let mut calls = 0;
        let result = retry_archive(&record, &mut out, Some("test.rpf"), 123, Some(4096), |buf, at| {
            calls += 1;
            assert_eq!(at, 123);
            buf[..8].copy_from_slice(&record[..8]);
            Err((8, INVALID_DATA))
        });
        assert_eq!(result, Err("archive retry read failed"));
        assert_eq!(calls, 1);
        assert!(out.iter().all(|&b| b == 0xa5));

        // A different, damaged reread can itself produce all 64 KiB before
        // failing its checksum. None of those writes should escape.
        *record.last_mut().unwrap() ^= 1;
        let result = retry_archive(
            &vec![0; record.len()],
            &mut out,
            Some("test.rpf"),
            123,
            Some(4096),
            |buf, at| {
                if at == 123 {
                    buf.copy_from_slice(&record);
                } else {
                    assert_eq!(at, 123 + record.len() as u64);
                    buf.fill(0);
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(out.iter().all(|&b| b == 0xa5));
    }

    #[test]
    fn repeated_decode_matches_bytes_and_never_reuses_a_mutated_memory_source() {
        fn serve_with_limit(request: &Request, limit: usize) -> Option<Result<Entry<'_>, HRESULT>> {
            let bc = ((request.options & BCPACK) >> 1) as u8;
            let tables = if bc != 0 {
                Some(super::super::bcpack_tables().unwrap())
            } else {
                None
            };
            match lookup_with_limit(request, limit) {
                Lookup::Hit(bytes) => Some(Ok(Entry::Decoded(bytes))),
                Lookup::Miss(miss) => Some(
                    super::super::unpacked_source(request, bc)
                        .and_then(|source| miss.serve(request, bc, tables, source)),
                ),
                Lookup::Direct => None,
            }
        }

        // Two equal-size compressed streams at the same address, shorter than
        // the destination. A cache hit must not change either written length.
        let mut src: [u8; 28] = [
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239, 95, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 255, 173, 16, 61,
        ];
        let mut req = Request {
            options: ZLIB | MEMORY_SOURCE,
            source: src.as_ptr().cast(),
            offset: 0,
            source_size: src.len() as u32,
            destination_size: 8192,
            intermediate_size: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        assert!(matches!(serve_with_limit(&req, 0), Some(Ok(Entry::Uncached(_)))));
        let decoded = |r: &Request| match serve_with_limit(r, MIB).unwrap().unwrap() {
            Entry::Decoded(bytes) => bytes,
            Entry::Uncached(_) => panic!("cacheable stream unexpectedly bypassed the cache"),
            Entry::Replay(_) => panic!("valid stream unexpectedly failed"),
        };
        let first = decoded(&req);
        let again = decoded(&req);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.as_slice(), &[0x41; 4096]);
        src.copy_from_slice(&[
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 110, 239, 31, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 15, 60, 32, 61,
        ]);
        req.source = src.as_ptr().cast();
        let changed = decoded(&req);
        assert_eq!(changed.as_slice(), &[0x42; 4096]);
        // Unsupported option bits still bypass the cache.
        req.options |= super::super::PAGE_DESTINATION;
        assert!(serve_with_limit(&req, MIB).is_none());
    }

    #[test]
    fn bcpack_blocks_are_cached_in_ram_and_keyed_distinctly_from_zlib() {
        // Synthetic GDK BC1 block vector (same as victory-formats/src/bcpack/tests.rs).
        const BC1: [u8; 72] = [
            0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03,
            0x03, 0x03, 0x01, 0x01, 0x20, 0x40, 0x20, 0x20, 0x40, 0x20, 0x01, 0x01, 0x04, 0x10,
            0x04, 0x04, 0x10, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02,
            0x05, 0x11, 0x05, 0x05, 0x11, 0x05, 0x10, 0x10, 0x10, 0x10, 0x03, 0x03, 0x03, 0x03,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02,
            0x02, 0x02,
        ];
        const EXPECTED: [u8; 8] = [0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa];

        let req = Request {
            options: (1 << 1) | MEMORY_SOURCE,
            source: BC1.as_ptr().cast(),
            offset: 0,
            source_size: BC1.len() as u32,
            destination_size: EXPECTED.len() as u32,
            intermediate_size: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let tables = super::super::bcpack_tables().unwrap();

        // Zero budget goes direct without populating the cache.
        assert!(matches!(lookup_with_limit(&req, 0), Lookup::Direct));

        // First lookup is a miss; serve decodes and caches.
        let miss = match lookup_with_limit(&req, MIB) {
            Lookup::Miss(miss) => miss,
            _ => panic!("expected initial BCPack cache miss"),
        };
        let first = match miss
            .serve(&req, 1, Some(tables), SourceBytes::Memory(&BC1))
            .unwrap()
        {
            Entry::Decoded(bytes) => bytes,
            _ => panic!("expected decoded BCPack entry"),
        };
        assert_eq!(first.as_slice(), &EXPECTED);

        // Second lookup is a RAM hit returning the exact same Arc.
        let second = match lookup_with_limit(&req, MIB) {
            Lookup::Hit(bytes) => bytes,
            _ => panic!("expected BCPack RAM cache hit"),
        };
        assert!(Arc::ptr_eq(&first, &second));

        // Same bytes with a different format tag (e.g. BC4 vs BC1, or ZLIB) never collide.
        let other_fmt = Request {
            options: (4 << 1) | MEMORY_SOURCE,
            ..req
        };
        assert!(matches!(lookup_with_limit(&other_fmt, MIB), Lookup::Miss(_)));
        let zlib_fmt = Request {
            options: ZLIB | MEMORY_SOURCE,
            destination_size: 4096,
            ..req
        };
        assert!(matches!(lookup_with_limit(&zlib_fmt, MIB), Lookup::Miss(_)));
    }

    #[test]
    fn source_ranges_and_output_limits_distinguish_entries() {
        let original = key(1);
        let mut other = original;
        if let Source::File { ref mut offset, .. } = other.source {
            *offset = 65536;
        }
        assert_ne!(original, other);
        if let Source::File {
            ref mut offset,
            ref mut bytes,
            ..
        } = other.source
        {
            *offset = 0;
            *bytes += 1;
        }
        assert_ne!(original, other);
        assert_ne!(original, key(2));
        assert_ne!(original, Key { format: (1 << 1) as u8, ..original });
    }

    #[test]
    fn zlib_before_bcpack_keys_do_not_collide_across_intermediate_sizes() {
        const BC1: [u8; 72] = [
            0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x03, 0x03, 0x03, 0x03, 0x03, 0x03,
            0x03, 0x03, 0x01, 0x01, 0x20, 0x40, 0x20, 0x20, 0x40, 0x20, 0x01, 0x01, 0x04, 0x10,
            0x04, 0x04, 0x10, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02,
            0x05, 0x11, 0x05, 0x05, 0x11, 0x05, 0x10, 0x10, 0x10, 0x10, 0x03, 0x03, 0x03, 0x03,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x02,
            0x02, 0x02,
        ];
        const EXPECTED: [u8; 8] = [0, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa];

        let mut deflated = vec![0; zlib_rs::compress_bound(BC1.len())];
        let (stream, code) =
            zlib_rs::compress_slice(&mut deflated, &BC1, Default::default());
        assert_eq!(code, zlib_rs::ReturnCode::Ok);
        let stream = stream.to_vec();

        let req_a = Request {
            options: ZLIB | (1 << 1) | MEMORY_SOURCE,
            source: stream.as_ptr().cast(),
            offset: 0,
            source_size: stream.len() as u32,
            destination_size: EXPECTED.len() as u32,
            intermediate_size: BC1.len() as u32,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let req_b = Request {
            intermediate_size: (BC1.len() + 64) as u32,
            ..req_a
        };

        let tables = super::super::bcpack_tables().unwrap();
        let miss_a = match lookup_with_limit(&req_a, MIB) {
            Lookup::Miss(miss) => miss,
            _ => panic!("expected initial miss for req_a"),
        };
        let source_a = super::super::unpacked_source(&req_a, 1).unwrap();
        let decoded_a = match miss_a.serve(&req_a, 1, Some(tables), source_a).unwrap() {
            Entry::Decoded(bytes) => bytes,
            _ => panic!("expected decoded entry for req_a"),
        };
        assert_eq!(decoded_a.as_slice(), &EXPECTED);

        // Same compressed bytes and options, different `intermediate_size`: must miss, not collide.
        let miss_b = match lookup_with_limit(&req_b, MIB) {
            Lookup::Miss(miss) => miss,
            _ => panic!("expected cache miss for distinct intermediate_size"),
        };
        let key_a = miss_b.0.map(|(k, _)| Key { intermediate: req_a.intermediate_size, ..k }).unwrap();
        let key_b = miss_b.0.map(|(k, _)| k).unwrap();
        assert_ne!(key_a, key_b);
        let source_b = super::super::unpacked_source(&req_b, 1).unwrap();
        let decoded_b = match miss_b.serve(&req_b, 1, Some(tables), source_b).unwrap() {
            Entry::Decoded(bytes) => bytes,
            _ => panic!("expected decoded entry for req_b"),
        };
        assert_eq!(decoded_b.as_slice(), &EXPECTED);
        assert!(!Arc::ptr_eq(&decoded_a, &decoded_b));

        // Plain ZLIB ignores `intermediate_size` (zeroed in Key), matching `store::Key::of`.
        let plain = compressed(4096);
        let plain_a = Request {
            options: ZLIB | MEMORY_SOURCE,
            source: plain.as_ptr().cast(),
            source_size: plain.len() as u32,
            destination_size: 4096,
            intermediate_size: 4096,
            ..req_a
        };
        let plain_b = Request {
            intermediate_size: 8192,
            ..plain_a
        };
        let plain_miss = match lookup_with_limit(&plain_a, MIB) {
            Lookup::Miss(miss) => miss,
            _ => panic!("expected plain zlib miss"),
        };
        let _ = plain_miss
            .serve(&plain_a, 0, None, SourceBytes::Memory(&plain))
            .unwrap();
        assert!(matches!(lookup_with_limit(&plain_b, MIB), Lookup::Hit(_)));
    }
}
