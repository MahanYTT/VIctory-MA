//! The title's graphics heap as private memory with a write-only twin in the
//! card's memory (`VICTORY_HEAP_TWIN=1`; experimental, off by default).
//!
//! Off, nothing here runs: the heap is reserved and mapped as before, and
//! every function below returns at its first line ([`active`] is false).
//!
//! On, for a build whose heap is known (`victory-game`'s `GraphicsHeap`,
//! given by [`set_layout`]), `xmem` makes the title's graphics heap one block
//! of plain private memory below 4 GiB that the kernel watches for writes,
//! committed at once, instead of views of a section that are tracked by page
//! traps. The title's later splits and page mappings in it are answered
//! without doing anything. Its parts after the first two (the transient
//! pool, the per-frame arenas and the constant heaps, which shaders read and
//! write through one view of all of it) get a twin of the same size in the
//! card's memory the CPU maps (a GPU upload heap), at the same offsets.
//! Title buffers and windows there are placed in the twin
//! (`crate::port::place_in`): the card reads and writes the twin, the CPU's
//! side stays the title's own memory, and draws ask for no refresh of it.
//! Before each host submission the 4 KiB parts the CPU wrote since the last
//! one are copied up ([`sync`]): one write-only stream, the CPU never reads
//! the card's memory. A thread of ours ([`ahead`]) does the same as the
//! title submits, so that most of our submissions find their part done.
//!
//! Measured by the change's author on an RTX 5080 / i9-13900K: a frame of
//! 71 ms became 59 ms on the Series X profile at 1440p; as views of a section
//! the heap took about 87,000 write faults on the title's threads per 10 s
//! and about 600 blocks guarded again a frame.
//!
//! Known risks, the assumptions the twin relies on (a run that breaks one
//! shows a wrong picture, not a crash):
//! 1. The title does not rewrite bytes a list it submitted still reads (the
//!    console's rule, which our fences keep while every submission is
//!    waited for). Our submissions run a dozen of the title's behind; a sync
//!    for one of them copies what the title wrote since, newer than what
//!    that list was recorded against.
//! 2. A 4 KiB part the CPU writes holds no bytes that shaders wrote and that
//!    are read later: the CPU's part is copied over them.
//! 3. Nothing on the CPU needs what shaders wrote in the heap: it stays in
//!    the twin and is never copied back.
//! 4. The heap's physical pages from the title are left unused, its
//!    placeholder splits and joins and its page mappings do nothing
//!    (`xmem`): the title must not rely on two views of the same pages in it.
//! 5. The host device exists when the title reserves the heap (it is made
//!    then if not), and the driver offers GPU upload heaps (a resizable BAR).
//!    Without either the heap is still private memory, and its copies are
//!    made as for any other memory.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

/// `VICTORY_HEAP_TWIN=1`, read once (not switched while the title runs: the
/// heap is made once).
pub(crate) fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_TWIN").is_some_and(|v| v == "1"))
}

/// The known build's graphics heap: how the title asks for it, and the bytes
/// of its first parts, which get no twin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) total: usize,
    pub(crate) prefix: usize,
    pub(crate) kind: u32,
}

static LAYOUT: OnceLock<Layout> = OnceLock::new();

/// The heap of the build that runs (before the title does).
pub(crate) fn set_layout(layout: Layout) {
    let _ = LAYOUT.set(layout);
}

/// The heap to make private: when asked for and the build's heap is known.
pub(crate) fn wanted() -> Option<Layout> {
    if !asked() {
        return None;
    }
    LAYOUT.get().copied()
}

struct Twin {
    /// Title memory `[start, end)`.
    start: usize,
    end: usize,
    /// The twin mapped for the CPU (written, never read).
    mapped: usize,
    // (Read by the constant buffer views of `VICTORY_CBV_ALIGN`.)
    buffer: ID3D12Resource,
    gpu: u64,
    heap: ID3D12Heap,
    /// Of each [`CHUNK`]: whether the card reads it (a title buffer or a
    /// constant buffer is placed there, [`note_used`]). Only those are copied
    /// and advanced; unused chunks bridged by [`GAP_CHUNKS`] keep `after == 0`
    /// so the write-watch journal retains their written pages until used.
    used: Vec<AtomicBool>,
    /// Of each chunk: the asking (`crate::watch`) up to which the twin holds
    /// the CPU's writes.
    after: Mutex<Vec<u64>>,
}

// SAFETY: D3D12 objects are free-threaded; `mapped` is an address.
unsafe impl Send for Twin {}
// SAFETY: as above.
unsafe impl Sync for Twin {}

/// The unit the twin keeps up to date (2 MiB: asking the kernel about the
/// whole heap at once took about a millisecond, measured by the change's
/// author on an RTX 5080 / i9-13900K).
const CHUNK: usize = 2 << 20;
/// Chunks one piece of a fallback sync holds at most (32 MiB) when a wide
/// coalesced ask is refused by the kernel.
const PIECE: usize = 16;
/// Unused chunks bridged between used runs in one write-watch query (8 MiB,
/// matching `watch::AHEAD_GAP`: walking a small gap costs less than a second
/// `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` syscall of 30–70 µs).
const GAP_CHUNKS: usize = 4;
/// Default title submissions coalesced into one [`ahead`] sync.
const AHEAD_BATCH: u64 = 4;
/// Default max coalescing window (microseconds) before [`ahead`] syncs a
/// partial batch of title submissions.
const AHEAD_COALESCE_US: u64 = 1500;

static TWIN: OnceLock<Twin> = OnceLock::new();
/// The twin's `[start, end)` for the quick look on hot paths (end 0: none).
static RANGE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the last line: syncs, 4 KiB parts copied, microseconds, askings the
/// kernel could not answer, microseconds of them asking; syncs left out
/// (covered); 0; syncs that found theirs covered once they had the lock;
/// syncs ahead, their microseconds.
static STATS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// Whether the twin is made.
#[inline]
pub(crate) fn active() -> bool {
    RANGE[1].load(Relaxed) != 0
}

/// Whether `[at, at + len)` lies in `[start, end)`.
#[inline]
fn inside(start: u64, end: u64, at: u64, len: u64) -> bool {
    end != 0 && at >= start && at.checked_add(len).is_some_and(|e| e <= end)
}

/// The twin holding `[at, at + len)`.
#[inline]
fn of(at: u64, len: u64) -> Option<&'static Twin> {
    if !inside(RANGE[0].load(Relaxed), RANGE[1].load(Relaxed), at, len) {
        return None;
    }
    TWIN.get()
}

/// Whether `[at, at + len)` lies in the twinned memory.
#[inline]
pub(crate) fn contains(at: u64, len: u64) -> bool {
    active() && inside(RANGE[0].load(Relaxed), RANGE[1].load(Relaxed), at, len)
}

/// The first byte of the twinned memory, if it holds `at`.
pub(crate) fn start_of(at: u64) -> Option<u64> {
    contains(at, 1).then(|| RANGE[0].load(Relaxed))
}

/// The title's heap is private memory at `[at, at + len)` (`xmem`): the twin
/// of its parts after the layout's prefix is made.
pub(crate) fn heap_private(at: usize, len: usize) {
    let Some(layout) = wanted() else { return };
    if len <= layout.prefix {
        return;
    }
    if let Err(why) = make(at + layout.prefix, at + len) {
        tracing::warn!(why, "no twin of the title's graphics heap: its copies are made as for other memory (VICTORY_HEAP_TWIN)");
    }
}

fn make(start: usize, end: usize) -> Result<(), String> {
    let host = crate::host::host().ok_or("no host device")?;
    if !host.mapped_card_memory() {
        return Err("the driver has no GPU upload heaps".into());
    }
    if !crate::watch::can_track(start, end, false) {
        return Err("the kernel does not watch its writes".into());
    }
    let len = end - start;
    // (A heap's memory starts zeroed, as the title's fresh memory is.)
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: len as u64,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    unsafe { host.device.CreateHeap(&desc, &mut heap) }.map_err(|e| format!("no GPU upload heap of {} MB: {e}", len >> 20))?;
    let heap = heap.ok_or("no heap")?;
    let buffer = place_plain(&host.device, &heap, 0, len as u64).map_err(|e| format!("no buffer: {e}"))?;
    let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
    let none = D3D12_RANGE { Begin: 0, End: 0 };
    // SAFETY: a live buffer in a CPU-visible heap.
    unsafe { buffer.Map(0, Some(&none), Some(&mut data)) }.map_err(|e| format!("not mapped: {e}"))?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    crate::host::name(&buffer, || format!("twin of the title's graphics heap {start:#x}+{len:#x}"));
    let chunks = len.div_ceil(CHUNK);
    let twin = Twin {
        start,
        end,
        mapped: data as usize,
        buffer,
        gpu,
        heap,
        used: (0..chunks).map(|_| AtomicBool::new(false)).collect(),
        after: Mutex::new(vec![0; chunks]),
    };
    if TWIN.set(twin).is_err() {
        return Err("a twin is made already".into());
    }
    RANGE[0].store(start as u64, SeqCst);
    RANGE[1].store(end as u64, SeqCst);
    ahead();
    tracing::info!(
        start = format_args!("{start:#x}"),
        mb = len >> 20,
        gpu = format_args!("{gpu:#x}"),
        "the title's graphics heap: a twin in the card's memory, written by the CPU before submissions (VICTORY_HEAP_TWIN)"
    );
    Ok(())
}

/// The title's submissions, counted ([`title_submits`]), and the count when
/// the last complete sync began: what the title wrote before a submission
/// counted up to it is in the twin.
static SEQ: AtomicU64 = AtomicU64::new(0);
static SYNCED: AtomicU64 = AtomicU64::new(0);
/// `SEQ` threshold at which [`ahead`] wants to be woken (`u64::MAX` while
/// [`ahead`] is actively syncing, so title threads skip locking [`WAKE`]).
static AHEAD_WAKE_SEQ: AtomicU64 = AtomicU64::new(u64::MAX);

#[inline]
fn wake_ahead_now() {
    if AHEAD_WAKE_SEQ.load(SeqCst) != u64::MAX {
        let _g = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
        WAKE.1.notify_one();
    }
}

/// The title submits `lists`: each host list is stamped with the count, so
/// that its host submission knows whether a sync since covered what the
/// title wrote before it.
pub(crate) fn title_submits(lists: &[crate::object::This]) {
    if !active() {
        return;
    }
    let seq = SEQ.fetch_add(1, SeqCst) + 1;
    if seq >= AHEAD_WAKE_SEQ.load(SeqCst) {
        let _g = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
        WAKE.1.notify_one();
    }
    // (Lists translated by threads of ours, `VICTORY_THIN`, have no host list
    // yet: their recordings take the count, [`stamp`].)
    for &l in lists {
        crate::list::stamp_twin_seq(l, seq);
    }
}

/// The count of the title's submissions now (0: no twin), for a recording
/// submitted just now ([`title_submits`] counted it).
pub(crate) fn stamp() -> u64 {
    if active() { SEQ.load(SeqCst) } else { 0 }
}

/// Steps of ours wrote title memory since the last sync, maybe in the twin.
static OURS: AtomicBool = AtomicBool::new(false);

/// A step of ours wrote `len` bytes of title memory at `at` (`len` of
/// `usize::MAX`: somewhere): the next sync is not left out.
pub(crate) fn ours(at: usize, len: usize) {
    if active() && (len == usize::MAX || contains(at as u64, len as u64)) {
        OURS.store(true, SeqCst);
        wake_ahead_now();
    }
}

/// The count a host submission of `runs` needs covered: the latest of their
/// stamps (0: unknown, a sync is made).
pub(crate) fn needed(runs: &[&crate::host::HostList]) -> u64 {
    if !active() {
        return 0;
    }
    runs.iter().map(|r| r.twin_seq.load(SeqCst)).max().unwrap_or(0)
}

/// Whether a sync can be left out: none of our steps wrote since, the
/// submission's stamp is known and a sync begun after it was complete.
fn covered(ours: bool, needed: u64, synced: u64) -> bool {
    !ours && needed != 0 && synced >= needed
}

/// Before a host submission that needs `needed` ([`needed`]): the 4 KiB
/// parts of twinned memory the CPU wrote since the last sync are copied up,
/// unless a sync begun after the title submitted them covered it.
pub(crate) fn sync(needed: u64) {
    if !active() {
        return;
    }
    if covered(OURS.load(SeqCst), needed, SYNCED.load(SeqCst)) {
        STATS[5].fetch_add(1, Relaxed);
        return;
    }
    let started = std::time::Instant::now();
    // One sync at a time: the one ahead ([`ahead`]) may be covering these.
    let _one = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ours = OURS.swap(false, SeqCst);
    if covered(ours, needed, SYNCED.load(SeqCst)) {
        STATS[7].fetch_add(1, Relaxed);
    } else {
        // Coalesce gap-bridged runs into minimal `GetWriteWatch` asks; if a
        // wide ask is refused, `sync_one` falls back to `PIECE`-sized chunks.
        let all = sync_all(true, None);
        if ours && !all {
            OURS.store(true, SeqCst);
        }
        STATS[0].fetch_add(1, Relaxed);
    }
    STATS[2].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
}

/// One sync at a time.
static SYNC_LOCK: Mutex<()> = Mutex::new(());
/// Wakes [`ahead`] when the title submits.
static WAKE: (Mutex<()>, std::sync::Condvar) = (Mutex::new(()), std::sync::Condvar::new());

/// The twin brought up to date; `parallel`: by threads of ours. False if
/// the kernel could not answer for some of it.
fn sync_all(parallel: bool, most: Option<usize>) -> bool {
    // (Taken before the kernel is asked: what the title wrote before these
    // submissions is in its answer.)
    let seq = SEQ.load(SeqCst);
    let Some(t) = TWIN.get() else { return true };
    let all = sync_one(t, parallel, most, GAP_CHUNKS);
    if all {
        SYNCED.fetch_max(seq, SeqCst);
    }
    all
}

/// `VICTORY_TWIN_AHEAD_BATCH=<submissions>`: title submissions coalesced into
/// one [`ahead`] sync (default 4; 1 disables batching).
fn ahead_batch() -> u64 {
    static BATCH: OnceLock<u64> = OnceLock::new();
    *BATCH.get_or_init(|| {
        std::env::var("VICTORY_TWIN_AHEAD_BATCH")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(AHEAD_BATCH)
    })
}

/// `VICTORY_TWIN_AHEAD_COALESCE_US=<microseconds>`: max time [`ahead`] waits
/// for a burst of title submissions before syncing a partial batch (default
/// 1500; 0 disables waiting).
fn ahead_coalesce_us() -> u64 {
    static US: OnceLock<u64> = OnceLock::new();
    *US.get_or_init(|| {
        std::env::var("VICTORY_TWIN_AHEAD_COALESCE_US")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(AHEAD_COALESCE_US)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AheadAction {
    /// Nothing pending; sleep until `SEQ >= wake_at` (or `OURS`).
    Idle(u64),
    /// Wait briefly until `SEQ >= target` (or `OURS` / coalesce deadline).
    Coalesce(u64),
    /// Sync immediately.
    SyncNow,
}

fn ahead_action(seq: u64, synced: u64, ours: bool, batch: u64, coalesce_us: u64) -> AheadAction {
    if ours {
        return AheadAction::SyncNow;
    }
    if seq <= synced {
        return AheadAction::Idle(synced.saturating_add(1));
    }
    if batch <= 1 || coalesce_us == 0 || seq.saturating_sub(synced) >= batch {
        AheadAction::SyncNow
    } else {
        AheadAction::Coalesce(synced.saturating_add(batch))
    }
}

/// A thread of ours syncing the twin as the title submits, ahead of our
/// submissions (which run a dozen of the title's behind): those then find
/// theirs covered ([`sync`]). Rapid title submissions are coalesced into
/// fewer full-heap write-watch asks.
fn ahead() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-heap-twin".into()).spawn(|| {
            let batch = ahead_batch();
            let coalesce_us = ahead_coalesce_us();
            let coalesce = std::time::Duration::from_micros(coalesce_us);
            loop {
                match ahead_action(SEQ.load(SeqCst), SYNCED.load(SeqCst), OURS.load(SeqCst), batch, coalesce_us) {
                    AheadAction::Idle(wake_at) => {
                        AHEAD_WAKE_SEQ.store(wake_at, SeqCst);
                        if SEQ.load(SeqCst) < wake_at && !OURS.load(SeqCst) {
                            let mut g = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
                            while SEQ.load(SeqCst) <= SYNCED.load(SeqCst) && !OURS.load(SeqCst) {
                                g = WAKE.1.wait_timeout(g, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
                            }
                        }
                        continue;
                    }
                    AheadAction::Coalesce(target) => {
                        let deadline = std::time::Instant::now() + coalesce;
                        AHEAD_WAKE_SEQ.store(target, SeqCst);
                        let mut g = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            let seq = SEQ.load(SeqCst);
                            let synced = SYNCED.load(SeqCst);
                            if OURS.load(SeqCst) || seq >= target || seq <= synced {
                                break;
                            }
                            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                                break;
                            };
                            if rem.is_zero() {
                                break;
                            }
                            g = WAKE.1.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner()).0;
                        }
                        if SEQ.load(SeqCst) <= SYNCED.load(SeqCst) && !OURS.load(SeqCst) {
                            continue;
                        }
                    }
                    AheadAction::SyncNow => {}
                }
                AHEAD_WAKE_SEQ.store(u64::MAX, SeqCst);
                let started = std::time::Instant::now();
                let (ran, all) = {
                    let _one = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    let ours = OURS.swap(false, SeqCst);
                    if !ours && SEQ.load(SeqCst) <= SYNCED.load(SeqCst) {
                        (false, true)
                    } else {
                        let all = sync_all(false, serial_piece());
                        if ours && !all {
                            OURS.store(true, SeqCst);
                        }
                        (true, all)
                    }
                };
                if ran {
                    STATS[8].fetch_add(1, Relaxed);
                    STATS[9].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
                }
                // (The kernel did not answer: not again at once, the
                // submissions' own syncs ask in the meantime.)
                if !all {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        });
    });
}

/// The chunks of a twin from `start` with `chunks` of them that hold
/// `[at, at + len)` (a `len` of 0 counts as one byte), as `first..=last`.
fn chunk_span(start: usize, chunks: usize, at: usize, len: usize) -> (usize, usize) {
    let len = len.max(1);
    let first = (at - start) / CHUNK;
    let last = ((at + len - 1 - start) / CHUNK).min(chunks - 1);
    (first, last)
}

/// The card reads `[at, at + len)` from now on: its chunks are kept up to
/// date.
pub(crate) fn note_used(at: u64, len: u64) {
    let Some(t) = of(at, len.max(1)) else { return };
    let (first, last) = chunk_span(t.start, t.used.len(), at as usize, len as usize);
    let mut newly = false;
    for used in &t.used[first..=last] {
        // Monotonic false -> true: read-only check avoids hot-path atomic RMWs.
        if !used.load(Relaxed) && !used.swap(true, SeqCst) {
            newly = true;
        }
    }
    if newly {
        OURS.store(true, SeqCst);
        wake_ahead_now();
    }
}

/// Runs of used chunks bridged across unused gaps of at most `max_gap`
/// chunks, cut at `most` chunks each (`None`: not cut), as `(first, end)`.
/// Each returned span starts and ends on a used chunk.
fn coalesced_pieces(used: &[bool], max_gap: usize, most: Option<usize>) -> Vec<(usize, usize)> {
    let n = used.len();
    let mut out = Vec::new();
    let mut c = 0;
    while c < n {
        if !used[c] {
            c += 1;
            continue;
        }
        let first = c;
        let mut last_used = c;
        c += 1;
        while c < n && most.is_none_or(|m| c - first < m) {
            if used[c] {
                last_used = c;
                c += 1;
            } else if c - last_used <= max_gap {
                c += 1;
            } else {
                break;
            }
        }
        out.push((first, last_used + 1));
        c = last_used + 1;
    }
    out
}

/// Notes in `after` the askings the pieces were brought up to for chunks in
/// `used` (0: the kernel did not answer, left as it was); whether all were.
fn advance_used(after: &mut [u64], used: &[bool], pieces: &[(usize, usize)], done: &[u64]) -> bool {
    let mut all = true;
    for (&(first, end), &now) in pieces.iter().zip(done) {
        match now {
            0 => all = false,
            now => {
                for c in first..end {
                    if used[c] {
                        after[c] = after[c].max(now);
                    }
                }
            }
        }
    }
    all
}

/// `VICTORY_TWIN_AHEAD_PIECE=<chunks of 2 MiB>`: one after another, the twin's
/// runs are also asked in pieces of at most that many chunks (not cut without it).
fn serial_piece() -> Option<usize> {
    static PIECE_CHUNKS: OnceLock<Option<usize>> = OnceLock::new();
    *PIECE_CHUNKS.get_or_init(|| {
        let n = std::env::var("VICTORY_TWIN_AHEAD_PIECE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0);
        if let Some(n) = n {
            tracing::info!(
                chunks = n,
                "the heap twin's write-watch askings cut at {n} chunks of 2 MiB (VICTORY_TWIN_AHEAD_PIECE)"
            );
        }
        n
    })
}

/// [`sync`] of the twin, run by run of coalesced used chunks; false if the
/// kernel could not answer for some of it.
fn sync_one(t: &Twin, parallel: bool, most: Option<usize>, max_gap: usize) -> bool {
    let mut after = t.after.lock().unwrap_or_else(|e| e.into_inner());
    let used: Vec<bool> = t.used.iter().map(|u| u.load(Acquire)).collect();
    let pieces = coalesced_pieces(&used, max_gap, most);
    if pieces.is_empty() {
        return true;
    }
    let done: Vec<AtomicU64> = pieces.iter().map(|_| AtomicU64::new(0)).collect();
    let seen: &[u64] = &after;
    let one = |k: usize| {
        let (first, end) = pieces[k];
        let min_since = (first..end).filter(|&c| used[c]).map(|c| seen[c]).min().unwrap_or(0);
        let (from, to) = (t.start + first * CHUNK, (t.start + end * CHUNK).min(t.end));
        if let Some(now) = sync_run(t, from, to, min_since, &used, seen) {
            done[k].store(now, SeqCst);
        }
    };
    if parallel && pieces.len() > 1 {
        crate::land::each_view(false, pieces.len(), &one);
    } else {
        (0..pieces.len()).for_each(one);
    }
    let done: Vec<u64> = done.iter().map(|d| d.load(SeqCst)).collect();
    let all = advance_used(&mut after, &used, &pieces, &done);
    if most.is_none() && !all {
        // A wide or gap-bridged ask may be refused where smaller ones can make progress.
        drop(after);
        return sync_one(t, parallel, Some(PIECE), 0);
    }
    all
}

/// Filters `(page, write_epoch)` returned by `writes_after(..., min_since)`
/// against per-chunk `used` and `seen` epochs so bridged unused gaps are not
/// copied and mixed-epoch chunks never replay an older CPU write over shader
/// data.
fn filter_written(start: usize, from: usize, to: usize, used: &[bool], seen: &[u64], pages: &[(usize, u64)]) -> Vec<(usize, u64)> {
    let page_size = crate::watch::PAGE;
    let mut out = Vec::with_capacity(pages.len());
    for &(page, epoch) in pages {
        let lo = (page * page_size).max(from);
        let hi = ((page + 1) * page_size).min(to);
        if lo >= hi {
            continue;
        }
        let (c0, c1) = chunk_span(start, used.len(), lo, hi - lo);
        let mut chunk_since = u64::MAX;
        for c in c0..=c1 {
            if used[c] && epoch > seen[c] {
                chunk_since = chunk_since.min(seen[c]);
            }
        }
        if chunk_since != u64::MAX {
            out.push((page, chunk_since));
        }
    }
    out
}

/// The byte ranges to copy for written `pages` (64 KiB page numbers with
/// their prior chunk epoch, each with its written 4 KiB parts in `parts`, a
/// bit each), restricted to `used` chunks, joined where they follow one
/// another and cut to `[from, to)`.
fn copy_runs_used(
    start: usize,
    used: &[bool],
    pages: &[(usize, u64)],
    parts: &[u16],
    from: usize,
    to: usize,
) -> Vec<(usize, usize)> {
    let page = crate::watch::PAGE;
    let part = page / 16;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (&(p, _), &mask) in pages.iter().zip(parts) {
        if mask == 0 {
            continue;
        }
        for k in (0..16).filter(|k| mask >> k & 1 != 0) {
            let a = (p * page + k * part).max(from);
            let b = (p * page + (k + 1) * part).min(to);
            if b <= a {
                continue;
            }
            let (c0, c1) = chunk_span(start, used.len(), a, b - a);
            if !(c0..=c1).any(|c| used[c]) {
                continue;
            }
            match runs.last_mut() {
                Some((_, e)) if *e == a => *e = b,
                _ => runs.push((a, b)),
            }
        }
    }
    runs
}

/// Copies up what the CPU wrote in `[from, to)` of the twin since each used
/// chunk's `seen` asking; the asking it stands under now (`None`: the kernel
/// could not answer).
fn sync_run(t: &Twin, from: usize, to: usize, min_since: u64, used: &[bool], seen: &[u64]) -> Option<u64> {
    let asking = std::time::Instant::now();
    let Some((now, pages)) = crate::watch::writes_after(from, to, false, min_since) else {
        STATS[3].fetch_add(1, Relaxed);
        return None;
    };
    if pages.is_empty() {
        STATS[4].fetch_add(asking.elapsed().as_micros() as u64, Relaxed);
        return Some(now);
    }
    let filtered = filter_written(t.start, from, to, used, seen, &pages);
    if filtered.is_empty() {
        STATS[4].fetch_add(asking.elapsed().as_micros() as u64, Relaxed);
        return Some(now);
    }
    // Of each page, the 4 KiB parts written since its chunk's epoch (the kernel's unit).
    let parts = crate::watch::parts_written(&filtered);
    STATS[4].fetch_add(asking.elapsed().as_micros() as u64, Relaxed);
    let mut copied = 0u64;
    for (a, b) in copy_runs_used(t.start, used, &filtered, &parts, from, to) {
        // SAFETY: the title's committed private memory and the twin, mapped,
        // at the same offset; `[a, b)` lies in `[t.start, t.end)`.
        unsafe { std::ptr::copy_nonoverlapping(a as *const u8, (t.mapped + (a - t.start)) as *mut u8, b - a) };
        copied += ((b - a) / 4096) as u64;
    }
    STATS[1].fetch_add(copied, Relaxed);
    Some(now)
}

/// A step of ours copied `len` bytes into title memory at `at`: the same
/// bytes go into the twin now, if it has them. Synchronized with [`SYNC_LOCK`]
/// so it cannot race with a concurrent twin sync.
pub(crate) fn wrote_through(at: usize, len: usize) {
    let Some(t) = of(at as u64, len as u64) else { return };
    let _one = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the title's memory just written and the twin at the same offset.
    unsafe { std::ptr::copy_nonoverlapping(at as *const u8, (t.mapped + (at - t.start)) as *mut u8, len) };
}

/// `VICTORY_CBV_ALIGN`, 0 to 2, read once; 0 without `VICTORY_HEAP_TWIN=1`.
///
/// Level 2 is held to 1 unless `VICTORY_CBV_ALIGN_HEAP=1` also asks for it.
/// Level 2 makes the title's material heap hand out 256-byte units, so the heap
/// fits 16 times fewer allocations; once full, the title writes before the heap.
pub(crate) fn cbv_align_level() -> u32 {
    static LEVEL: OnceLock<u32> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let asked: u32 = std::env::var("VICTORY_CBV_ALIGN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if asked > 0 && !self::asked() {
            tracing::warn!(asked, "VICTORY_CBV_ALIGN needs VICTORY_HEAP_TWIN=1: left off");
            return 0;
        }
        let heap_too = std::env::var("VICTORY_CBV_ALIGN_HEAP").is_ok_and(|v| v.trim() == "1");
        level_allowed(asked, heap_too)
    })
}

/// The level used for `asked`: at most 2, and 2 only with `heap_too`.
fn level_allowed(asked: u32, heap_too: bool) -> u32 {
    let level = asked.min(2);
    if level == 2 && !heap_too {
        tracing::warn!(
            "VICTORY_CBV_ALIGN=2 runs at 1: at 2 the title's material heap runs out in long play and the title writes outside it (VICTORY_CBV_ALIGN_HEAP=1 to test it anyway)"
        );
        return 1;
    }
    level
}

/// Whether constant buffer views in the twin are bound where the title wrote
/// them (`VICTORY_CBV_ALIGN` with the twin made, and renderer port 5 off,
/// which reads constants its own way).
#[inline]
pub(crate) fn cbv_direct() -> bool {
    active() && cbv_align_level() > 0 && !crate::port_cbv::on()
}

/// The buffer and host GPU address that read `bytes` at title `address` in
/// the twin, for a constant buffer view (`None`: not there).
pub(crate) fn constants_at(address: u64, bytes: u64) -> Option<(ID3D12Resource, u64)> {
    let t = of(address, bytes)?;
    note_used(address, bytes);
    Some((t.buffer.clone(), t.gpu + (address - t.start as u64)))
}

/// The host GPU address that reads `bytes` at title `address` in the twin
/// (`None`: not there), without cloning the backing resource handle.
pub(crate) fn has_constants_at(address: u64, bytes: u64) -> Option<u64> {
    let t = of(address, bytes)?;
    note_used(address, bytes);
    Some(t.gpu + (address - t.start as u64))
}

/// For the frame-rate line.
pub(crate) fn log(frames: f64) {
    if !active() {
        return;
    }
    let s = STATS.each_ref().map(|s| s.swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "the twin of the title's graphics heap (VICTORY_HEAP_TWIN=1), per frame: {:.1} syncs ({:.1} left out, covered), {:.0} parts of 4 KiB copied ({:.1} MB), {:.2} ms ({:.2} asking the write watch); {:.1} askings the kernel could not answer; {:.1} found covered once waited for; ahead: {:.1} syncs, {:.2} ms",
        s[0],
        s[5],
        s[1],
        s[1] * 4096.0 / (1 << 20) as f64,
        s[2] / 1000.0,
        s[4] / 1000.0,
        s[3],
        s[7],
        s[8],
        s[9] / 1000.0,
    );
}

/// A buffer over `size` bytes of `heap` from `offset`, which shaders may
/// read and write.
fn place_plain(device: &ID3D12Device, heap: &ID3D12Heap, offset: u64, size: u64) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut placed: Option<ID3D12Resource> = None;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(heap, offset, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut placed)? };
    placed.ok_or_else(windows::core::Error::empty)
}

/// A buffer over title memory `[at, end)` (64 KiB aligned) in the twin, for
/// the title memory from `start` (`crate::port::place_in`): the card reads
/// and writes the twin there.
pub(crate) fn place(device: &ID3D12Device, at: u64, end: u64, start: u64) -> windows::core::Result<crate::inplace::Placed> {
    let t = of(at, end - at).ok_or_else(windows::core::Error::empty)?;
    // (The card reads it from now on: its twin is kept up to date there.)
    note_used(at, end - at);
    let buffer = place_plain(device, &t.heap, at - t.start as u64, end - at)?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(crate::inplace::Placed { buffer, heap: t.heap.clone(), gpu, bias: start - at, keep: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_unless_asked_and_known() {
        // Nothing is made in a test: the twin is not there, and every hot
        // path's look says so.
        assert!(!active());
        assert!(!contains(0x1000_0000, 0x100));
        assert_eq!(start_of(0x1000_0000), None);
        assert_eq!(stamp(), 0);
        assert_eq!(needed(&[]), 0);
        assert!(!cbv_direct());
        assert_eq!(constants_at(0x1000_0000, 256).map(|(_, gpu)| gpu), None);
        assert_eq!(has_constants_at(0x1000_0000, 256), None);
    }

    #[test]
    fn level_two_needs_the_heap_switch() {
        assert_eq!(level_allowed(0, false), 0);
        assert_eq!(level_allowed(1, false), 1);
        assert_eq!(level_allowed(2, false), 1);
        assert_eq!(level_allowed(2, true), 2);
        assert_eq!(level_allowed(9, true), 2);
    }

    #[test]
    fn ranges_inside() {
        assert!(inside(0x1000, 0x3000, 0x1000, 0x2000));
        assert!(inside(0x1000, 0x3000, 0x2fff, 1));
        assert!(!inside(0x1000, 0x3000, 0x2fff, 2));
        assert!(!inside(0x1000, 0x3000, 0xfff, 1));
        // An end of 0: no twin.
        assert!(!inside(0, 0, 0, 0));
        // No wrap past the top.
        assert!(!inside(0x1000, u64::MAX, u64::MAX - 1, 4));
    }

    #[test]
    fn chunks_of_a_range() {
        let start = 0x1000_0000;
        assert_eq!(chunk_span(start, 8, start, 0), (0, 0));
        assert_eq!(chunk_span(start, 8, start, CHUNK), (0, 0));
        assert_eq!(chunk_span(start, 8, start, CHUNK + 1), (0, 1));
        assert_eq!(chunk_span(start, 8, start + CHUNK - 1, 2), (0, 1));
        // Cut to the last chunk (a twin whose end is not a whole chunk).
        assert_eq!(chunk_span(start, 2, start + CHUNK, 4 * CHUNK), (1, 1));
    }

    #[test]
    fn runs_of_used_chunks() {
        let used = [false, true, true, true, false, true, false, false, true, true];
        assert_eq!(coalesced_pieces(&used, 0, None), vec![(1, 4), (5, 6), (8, 10)]);
        assert_eq!(coalesced_pieces(&used, 0, Some(2)), vec![(1, 3), (3, 4), (5, 6), (8, 10)]);
        assert!(coalesced_pieces(&[false; 4], 0, None).is_empty());
        assert_eq!(coalesced_pieces(&[true; 3], 0, Some(1)), vec![(0, 1), (1, 2), (2, 3)]);
    }

    #[test]
    fn coalesced_pieces_bridge_small_gaps_without_trailing_unused() {
        // Gaps of 1 and 2 chunks are bridged with max_gap = 2; gap of 3 splits.
        let used = [false, true, false, true, false, false, true, false, false, false, true, false];
        assert_eq!(coalesced_pieces(&used, 2, None), vec![(1, 7), (10, 11)]);
        // Gap of 1 bridged, gap of 2 splits with max_gap = 1.
        assert_eq!(coalesced_pieces(&used, 1, None), vec![(1, 4), (6, 7), (10, 11)]);
        // When `most` cuts before the next used chunk, trailing unused chunks are not included.
        let capped = [true, false, false, true, true];
        assert_eq!(coalesced_pieces(&capped, 2, Some(3)), vec![(0, 1), (3, 5)]);
    }

    #[test]
    fn askings_advance_only_where_answered_and_used() {
        let mut after = vec![3; 6];
        let used = [true, true, false, true, true, true];
        assert!(!advance_used(&mut after, &used, &[(0, 3), (3, 5)], &[9, 0]));
        // Chunk 2 is unused so it keeps its prior epoch (3); chunks 3..5 failed (0).
        assert_eq!(after, vec![9, 9, 3, 3, 3, 3]);
        assert!(advance_used(&mut after, &used, &[(2, 6)], &[11]));
        assert_eq!(after, vec![9, 9, 3, 11, 11, 11]);
        // Never regresses if an earlier epoch is reported.
        assert!(advance_used(&mut after, &used, &[(0, 2)], &[5]));
        assert_eq!(after, vec![9, 9, 3, 11, 11, 11]);
    }

    #[test]
    fn filter_written_skips_unused_gaps_and_stale_mixed_epochs() {
        let page = crate::watch::PAGE;
        let pages_per_chunk = CHUNK / page;
        let start = 10 * CHUNK;
        let used = [true, false, true];
        let seen = [100u64, 0, 200];
        let base_page = start / page;
        let pages = [
            // Chunk 0 (used, seen=100): epoch 100 skipped, 101 kept with since=100.
            (base_page, 100),
            (base_page + 1, 101),
            // Chunk 1 (unused gap, seen=0): epoch 250 skipped.
            (base_page + pages_per_chunk, 250),
            // Chunk 2 (used, seen=200): epoch 150 (old CPU write!) skipped, 201 kept with since=200.
            (base_page + 2 * pages_per_chunk, 150),
            (base_page + 2 * pages_per_chunk + 1, 201),
        ];
        let kept = filter_written(start, start, start + 3 * CHUNK, &used, &seen, &pages);
        assert_eq!(kept, vec![(base_page + 1, 100), (base_page + 2 * pages_per_chunk + 1, 200)]);
    }

    #[test]
    fn written_parts_become_joined_copies() {
        let page = crate::watch::PAGE;
        let part = page / 16;
        let used = [true; 4];
        // Page 2: parts 0, 1 and 15; page 3: part 0 (follows page 2's last).
        let runs = copy_runs_used(0, &used, &[(2, 0), (3, 0)], &[0b1000_0000_0000_0011, 1], 0, 4 * CHUNK);
        assert_eq!(runs, vec![(2 * page, 2 * page + 2 * part), (2 * page + 15 * part, 3 * page + part)]);
        // Cut to the asked range, and an empty cut left out.
        let runs = copy_runs_used(0, &used, &[(2, 0)], &[u16::MAX], 2 * page + part / 2, 2 * page + part);
        assert_eq!(runs, vec![(2 * page + part / 2, 2 * page + part)]);
        assert!(copy_runs_used(0, &used, &[(2, 0)], &[1], 3 * page, 4 * page).is_empty());
        assert!(copy_runs_used(0, &used, &[(2, 0)], &[0], 0, 4 * CHUNK).is_empty());
    }

    #[test]
    fn a_sync_is_left_out_only_when_covered() {
        assert!(covered(false, 5, 5));
        assert!(covered(false, 5, 7));
        assert!(!covered(false, 5, 4));
        // A step of ours wrote: made.
        assert!(!covered(true, 5, 9));
        // Stamp unknown: made.
        assert!(!covered(false, 0, 9));
    }

    #[test]
    fn ahead_action_batches_and_respects_ours() {
        // Nothing pending -> Idle waiting for synced + 1.
        assert_eq!(ahead_action(5, 5, false, 4, 1500), AheadAction::Idle(6));
        // Partial burst (1..3 submissions) -> Coalesce up to synced + 4.
        assert_eq!(ahead_action(6, 5, false, 4, 1500), AheadAction::Coalesce(9));
        assert_eq!(ahead_action(8, 5, false, 4, 1500), AheadAction::Coalesce(9));
        // Full batch reached -> SyncNow.
        assert_eq!(ahead_action(9, 5, false, 4, 1500), AheadAction::SyncNow);
        // `ours` forces immediate sync even when seq <= synced.
        assert_eq!(ahead_action(5, 5, true, 4, 1500), AheadAction::SyncNow);
        // Batching disabled (batch=1 or coalesce_us=0) -> SyncNow immediately.
        assert_eq!(ahead_action(6, 5, false, 1, 1500), AheadAction::SyncNow);
        assert_eq!(ahead_action(6, 5, false, 4, 0), AheadAction::SyncNow);
    }
}
