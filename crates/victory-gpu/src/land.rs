//! What shaders wrote goes into title memory on a few threads
//! (`VICTORY_LAND`, on by default; `=0` merges piece by piece on the thread
//! that lands flights, as before).
//!
//! The relay's thread (`crate::host::relay`) was 58-60 ms of a 104 ms frame
//! landing (run record-1): some 1,500 pieces of 64 KiB, 98 MB, fetched from
//! copies in the card's memory, and each of them searched from both ends,
//! cleared room for, read from title memory, copied, merged and compared
//! again while it was put, one after the other; a lock and a protection
//! call to open the guard of each, and the kernel's fault on the first
//! write to each 4 KiB page of memory just made writable again.
//!
//! Here a piece is merged in one pass ([`crate::safecopy::merge`]): what
//! the card holds is compared with what it held 32 bytes at a time, title
//! memory is read only where they differ, just before the dwords that
//! change are stored. The pieces of a landing are cut into jobs for a few
//! threads kept for it ([`Pool`]).
//!
//! What stays in order: pieces in the same 64 KiB of title memory are in
//! one job, in the order they were given (two copies may hold the same
//! title memory); a landing's copies in the card's memory come before its
//! other copies; a landing is done, whole, before the title is told
//! anything and before the next one starts (`Host::relay_land`).
//!
//! With `VICTORY_LAND_BESIDE` (on by default) title memory that is a view of
//! the title's physical pages is written through a view of our own of the
//! same pages ([`crate::inplace::beside`]). The guards (`crate::watch`) are
//! read-only title views: they stay as they are, no protection changes, and
//! [`crate::watch::landed_beside`] notes the blocks written afterwards, so
//! that the next refresh takes them as before.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

/// The unit pieces are cut in (of title memory), and the guards' blocks.
pub(crate) const BLOCK: usize = 64 << 10;
/// The unit title memory is there or not in.
const PAGE: usize = 4096;
/// About this many bytes to a job.
const JOB: usize = 256 << 10;

/// See the file.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_LAND").is_none_or(|v| v != "0") && crate::safecopy::on() && crate::shadow::exact_back()
    })
}

/// How many threads land, the relay's own counted (`VICTORY_LAND_THREADS`).
fn threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let asked = std::env::var("VICTORY_LAND_THREADS").ok().and_then(|v| v.trim().parse().ok());
        asked.unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get() / 4).clamp(1, 4)).clamp(1, 16)
    })
}

/// Whether views of the title's pages are written through one of ours.
fn beside_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAND_BESIDE").is_none_or(|v| v != "0"))
}

/// Whether pieces an earlier fetch holds as they are now are left out
/// ([`Had`]; `VICTORY_LAND_SKIP=1`, off by default: counted either way).
pub(crate) fn skip_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAND_SKIP").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line; microseconds first.
pub(crate) mod stat {
    /// Which pieces to fetch; their list recorded and sent.
    pub(crate) const GATHER: usize = 0;
    /// Looking for what shaders wrote to copies in the PC's memory, the part
    /// done while the fetch was on its way.
    pub(crate) const SCAN_BESIDE: usize = 1;
    /// The same, with nothing else to wait for.
    pub(crate) const SCAN: usize = 2;
    /// Merging what was fetched: until the last job is done, and the jobs'
    /// time on all threads.
    pub(crate) const CARD: usize = 3;
    pub(crate) const CARD_ALL: usize = 4;
    /// Merging what the scan found.
    pub(crate) const BACK: usize = 5;
    pub(crate) const BACK_ALL: usize = 6;
    /// In the jobs: waiting for the lock against the title's bytes going in.
    pub(crate) const LOCK: usize = 7;
    /// In the jobs: guards opened before a write, or noted after one.
    pub(crate) const NOTES: usize = 8;
    /// The flights' ranges done with; reading back, resets; what the title
    /// is told; the rest (the line's account).
    pub(crate) const DONE: usize = 9;
    pub(crate) const READ_BACKS: usize = 10;
    pub(crate) const TOLD: usize = 11;
    pub(crate) const REST: usize = 12;
    /// Counts: pieces merged, those with a new byte, their 4 KiB pages,
    /// those with a new byte, blocks of 32 bytes with a new byte, dwords put.
    pub(crate) const PIECES: usize = 13;
    pub(crate) const NEW_PIECES: usize = 14;
    pub(crate) const PAGES: usize = 15;
    pub(crate) const NEW_PAGES: usize = 16;
    pub(crate) const NEW_BLOCKS: usize = 17;
    pub(crate) const DWORDS: usize = 18;
    /// Pieces put through a view of ours, through the title's; pages where
    /// title memory was not there.
    pub(crate) const BESIDE: usize = 19;
    pub(crate) const DIRECT: usize = 20;
    pub(crate) const MISSING: usize = 21;
    /// Bytes asked for twice in a landing (fetched once); pieces and bytes
    /// an earlier fetch held already.
    pub(crate) const TWICE: usize = 22;
    pub(crate) const HAD: usize = 23;
    pub(crate) const HAD_BYTES: usize = 24;
    /// Jobs.
    pub(crate) const JOBS: usize = 25;
    pub(crate) const COUNT: usize = 26;
}

static STATS: [AtomicU64; stat::COUNT] = [const { AtomicU64::new(0) }; stat::COUNT];

pub(crate) fn count(which: usize, n: u64) {
    STATS[which].fetch_add(n, Ordering::Relaxed);
}

/// Adds the microseconds since `from` to `which`; now.
pub(crate) fn spent(which: usize, from: std::time::Instant) -> std::time::Instant {
    let now = std::time::Instant::now();
    count(which, (now - from).as_micros() as u64);
    now
}

/// For the frame-rate line: where landing went, per frame.
pub(crate) fn log(frames: f64) {
    reads::log(frames);
    leave::log(frames);
    let t: Vec<f64> = TAKEN.iter().map(|t| t.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if t[0] > 0.0 {
        tracing::info!(
            "blocks landed in beside the guards per frame: {:.0}, {:.0} of them held by the copy they were landed through, which takes \
             them no more (VICTORY_LAND_TAKEN={})",
            t[0],
            t[1],
            u8::from(taken()),
        );
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if s[stat::PIECES] == 0.0 && s[stat::REST] == 0.0 {
        return;
    }
    let ms = |i: usize| s[i] / 1000.0;
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "landing per frame (VICTORY_LAND={}, {} threads): which pieces to fetch {:.2} ms, then the fetches (the relay's line); \
         looking through copies in the PC's memory {:.2} ms beside them and {:.2} ms more; merging what was fetched {:.2} ms \
         ({:.2} ms on all threads, {:.0} jobs), merging the others {:.2} ms ({:.2} on all threads); of the threads' time \
         {:.2} ms waiting for the title's bytes going in, {:.2} ms opening or noting guards; then ranges done with {:.2} ms, \
         read-backs and lists {:.2}, the title told {:.2}, the rest {:.2}",
        u8::from(on()),
        threads(),
        ms(stat::GATHER),
        ms(stat::SCAN_BESIDE),
        ms(stat::SCAN),
        ms(stat::CARD),
        ms(stat::CARD_ALL),
        s[stat::JOBS],
        ms(stat::BACK),
        ms(stat::BACK_ALL),
        ms(stat::LOCK),
        ms(stat::NOTES),
        ms(stat::DONE),
        ms(stat::READ_BACKS),
        ms(stat::TOLD),
        ms(stat::REST),
    );
    tracing::info!(
        "landed per frame: {:.0} pieces, {:.0} with a new byte; of their {:.0} pages of 4 KiB {:.0} with a new byte ({:.1} MB), \
         {:.1} MB in blocks of 32 bytes with one, {:.2} MB put as dwords; {:.0} pieces through a view of ours \
         (VICTORY_LAND_BESIDE={}), {:.0} through the title's; {:.0} pages not there; asked for twice in a landing {:.1} MB; \
         held already by an earlier fetch {:.0} pieces {:.1} MB (VICTORY_LAND_SKIP={})",
        s[stat::PIECES],
        s[stat::NEW_PIECES],
        s[stat::PAGES],
        s[stat::NEW_PAGES],
        mb(s[stat::NEW_PAGES] * PAGE as f64),
        mb(s[stat::NEW_BLOCKS] * 32.0),
        mb(s[stat::DWORDS] * 4.0),
        s[stat::BESIDE],
        u8::from(beside_on()),
        s[stat::DIRECT],
        s[stat::MISSING],
        mb(s[stat::TWICE]),
        s[stat::HAD],
        mb(s[stat::HAD_BYTES]),
        u8::from(skip_on()),
    );
}

/// Threads kept for landing, and the work they are at.
struct Pool {
    state: Mutex<State>,
    more: Condvar,
    idle: Condvar,
    /// Lock-free index of the next work item in the current batch.
    next: AtomicUsize,
    /// Lock-free mirror of `state.running` so `spin_for` polls without
    /// contending on `state`.
    running_now: AtomicUsize,
    /// One batch at a time.
    turn: Mutex<()>,
    threads: usize,
}

struct State {
    /// What to do with each number below `count`.
    work: Option<Work>,
    count: usize,
    /// Helpers inside a call.
    running: usize,
    panicked: bool,
}

#[derive(Clone, Copy)]
struct Work(*const (dyn Fn(usize) + Sync));

// SAFETY: the closure may be called from any thread (`Sync`), and
// `Pool::each` keeps it alive until no helper is inside a call.
unsafe impl Send for Work {}

impl Pool {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new(name: &'static str, threads: usize) -> &'static Pool {
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            state: Mutex::new(State { work: None, count: 0, running: 0, panicked: false }),
            more: Condvar::new(),
            idle: Condvar::new(),
            next: AtomicUsize::new(0),
            running_now: AtomicUsize::new(0),
            turn: Mutex::new(()),
            threads,
        }));
        for i in 1..threads {
            // (A helper that is not there is only missed.)
            let _ = std::thread::Builder::new().name(format!("{name}-{i}")).spawn(move || {
                if name == "victory-land" {
                    crate::cores::keep_helper_on_fast_cores(name);
                } else {
                    crate::cores::keep_many_on_fast_cores(name);
                }
                pool.help()
            });
        }
        pool
    }

    fn help(&self) {
        // (The thread that calls `each` waits for this one's share.)
        let mut priority = crate::cores::Priority::new();
        let mut state = self.state();
        loop {
            let Some(work) = state.work else {
                state = self.more.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let count = state.count;
            if self.next.load(Ordering::Relaxed) >= count {
                state = self.more.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            state.running += 1;
            self.running_now.fetch_add(1, Ordering::Relaxed);
            drop(state);
            // Hoist timeline span and catch_unwind outside the item loop so tiny
            // per-item dispatches don't pay span and unwind setup per index.
            let working = crate::timeline::span("a landing's job");
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                loop {
                    let i = self.next.fetch_add(1, Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    // SAFETY: counted in `running`, so `each` has not returned.
                    unsafe { (*work.0)(i) };
                }
            }));
            working.end();
            let panicked = ran.is_err();
            priority.keep();
            state = self.state();
            state.running -= 1;
            self.running_now.fetch_sub(1, Ordering::Release);
            state.panicked |= panicked;
            if state.running == 0 && state.work.is_none() {
                self.idle.notify_all();
            }
        }
    }

    /// Calls `f` with every number below `count`, on the pool's threads and
    /// this one, and returns when every call has.
    fn each(&self, count: usize, f: &(dyn Fn(usize) + Sync)) {
        if count < 2 || self.threads < 2 {
            (0..count).for_each(f);
            return;
        }
        let turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        self.each_with_turn(count, f, turn);
    }

    /// Tries to claim `self.turn` without blocking and run across the pool;
    /// returns `false` if another caller already holds the pool.
    fn try_each(&self, count: usize, f: &(dyn Fn(usize) + Sync)) -> bool {
        if count < 2 || self.threads < 2 {
            (0..count).for_each(f);
            return true;
        }
        let turn = match self.turn.try_lock() {
            Ok(turn) => turn,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        self.each_with_turn(count, f, turn);
        true
    }

    fn each_with_turn(&self, count: usize, f: &(dyn Fn(usize) + Sync), _turn: std::sync::MutexGuard<'_, ()>) {
        let _spread = crate::timeline::span("landing: spread over threads");
        // SAFETY: the lifetime is left out only until this call returns, and
        // it does not before no helper is inside `f` and none can enter.
        let work = Work(unsafe { std::mem::transmute::<*const (dyn Fn(usize) + Sync + '_), *const (dyn Fn(usize) + Sync + 'static)>(f) });
        let mut state = self.state();
        self.next.store(0, Ordering::Release);
        (state.work, state.count, state.panicked) = (Some(work), count, false);
        drop(state);
        if count > self.threads {
            self.more.notify_all();
        } else {
            (1..count).for_each(|_| self.more.notify_one());
        }
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loop {
                let i = self.next.fetch_add(1, Ordering::Relaxed);
                if i >= count {
                    break;
                }
                f(i);
            }
        }));
        // (After a panic here: nothing more is begun.)
        self.next.store(count, Ordering::Relaxed);
        let mut state = self.state();
        state.work = None;
        // Awake a little while for the helpers' last calls, if that is asked
        // for (`crate::shadow::wait_spin`): no helper can begin another now,
        // so `running` only falls; the wait below is the one that counts.
        let most = crate::shadow::wait_spin();
        if most > 0 && state.running > 0 {
            drop(state);
            crate::shadow::spin_for(most, || self.running_now.load(Ordering::Acquire) == 0);
            state = self.state();
        }
        while state.running > 0 {
            state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let panicked = state.panicked;
        drop(state);
        if let Err(panic) = ran {
            std::panic::resume_unwind(panic);
        }
        assert!(!panicked, "a job of landing panicked");
    }
}

/// [`Pool::each`] on the threads kept for landing.
pub(crate) fn each(count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool::new("victory-land", threads())).each(count, f);
}

fn under_pool() -> &'static Pool {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::env::var("VICTORY_UNDER_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(6usize);
        Pool::new("victory-under", threads.clamp(1, 16))
    })
}

/// [`Pool::each`] on threads kept for the title's bytes under flights' writes
/// (`VICTORY_UNDER_THREADS`, 6 with this one).
pub(crate) fn each_under(count: usize, f: &(dyn Fn(usize) + Sync)) {
    under_pool().each(count, f);
}

/// Non-blocking [`each_under`]: returns `false` immediately if `victory-under`
/// is already busy so nested callers can fall back to local execution.
pub(crate) fn try_each_under(count: usize, f: &(dyn Fn(usize) + Sync)) -> bool {
    under_pool().try_each(count, f)
}

/// Calls `f` with every number below `count`, on this thread and on threads
/// kept for making descriptors (`VICTORY_VIEW_THREADS`, 4 with this one, 6 for records; 1:
/// on this one alone). Those for `records`, the heaps' records copied as
/// bytes, are others than those for the views picked by index: submissions
/// wait for the first, lists for the second, and each kept the other waiting.
pub(crate) fn each_view(records: bool, count: usize, f: &(dyn Fn(usize) + Sync)) {
    static POOLS: [OnceLock<&'static Pool>; 2] = [const { OnceLock::new() }; 2];
    POOLS[usize::from(records)]
        .get_or_init(|| {
            let threads = std::env::var("VICTORY_VIEW_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(if records { 6usize } else { 4 });
            Pool::new(if records { "victory-records" } else { "victory-views" }, threads.clamp(1, 16))
        })
        .each(count, f);
}

/// A piece to land: the copy's number, the title address, its bytes.
pub(crate) type Piece = (u64, usize, usize);

/// `pieces` in the order they are landed: by the 64 KiB block of title
/// memory they lie in, those in one block in the order given (each is
/// within one block). Where one copy alone has pieces in a block, those
/// that overlap or touch are one piece: a landing's flights declare parts
/// of the same memory, and what overlapped came down and was merged twice.
/// Each with the number of the piece given that it begins with.
pub(crate) fn ordered(pieces: &[Piece]) -> Vec<(usize, usize, usize)> {
    if pieces.is_empty() {
        return Vec::new();
    }
    if pieces.len() == 1 {
        return vec![(0, pieces[0].1, pieces[0].2)];
    }
    let mut order: Vec<usize> = (0..pieces.len()).collect();
    order.sort_by_key(|&i| pieces[i].1 / BLOCK);
    let mut out: Vec<(usize, usize, usize)> = Vec::with_capacity(order.len());
    let mut twice = 0u64;
    for group in order.chunk_by_mut(|&a, &b| pieces[a].1 / BLOCK == pieces[b].1 / BLOCK) {
        let alone = group.len() > 1 && group.iter().all(|&i| pieces[i].0 == pieces[group[0]].0);
        if !alone {
            out.extend(group.iter().map(|&i| (i, pieces[i].1, pieces[i].2)));
            continue;
        }
        group.sort_unstable_by_key(|&i| pieces[i].1);
        let begun = out.len();
        for &i in group.iter() {
            let (_, at, len) = pieces[i];
            match out[begun..].last_mut() {
                Some(last) if at <= last.1 + last.2 => {
                    let end = (last.1 + last.2).max(at + len);
                    twice += (last.2 + len - (end - last.1)) as u64;
                    last.2 = end - last.1;
                }
                _ => out.push((i, at, len)),
            }
        }
    }
    if twice > 0 {
        count(stat::TWICE, twice);
    }
    out
}

/// Pieces (title address, bytes; in [`ordered`]'s order) as jobs: runs of
/// up to [`JOB`] bytes (scaled down to [`BLOCK`] on smaller landings so all
/// worker threads stay busy) that end where a block ends.
pub(crate) fn jobs(pieces: &[(usize, usize)]) -> Vec<std::ops::Range<usize>> {
    jobs_for_threads(pieces, threads())
}

fn jobs_for_threads(pieces: &[(usize, usize)], worker_threads: usize) -> Vec<std::ops::Range<usize>> {
    if pieces.is_empty() {
        return Vec::new();
    }
    let total: usize = pieces.iter().map(|&(_, len)| len).sum();
    let target = if worker_threads > 1 {
        total.div_ceil(worker_threads * 2).clamp(BLOCK, JOB)
    } else {
        JOB
    };
    let mut out: Vec<std::ops::Range<usize>> = Vec::with_capacity(total.div_ceil(target).min(pieces.len()));
    let (mut from, mut bytes) = (0, 0);
    for (i, &(at, len)) in pieces.iter().enumerate() {
        let new_block = i == 0 || pieces[i - 1].0 / BLOCK != at / BLOCK;
        if bytes >= target && new_block {
            out.push(from..i);
            (from, bytes) = (i, 0);
        }
        bytes += len;
    }
    if from < pieces.len() {
        out.push(from..pieces.len());
    }
    out
}

/// What earlier fetches brought, for as long as a flight they ran behind
/// has not landed: per fetch, the value the host's fence had been given
/// behind the last flight sent before it, and by copy (its number) and
/// piece the offsets it brought.
///
/// A fetch on the drawing queue runs behind everything sent before it, so
/// it brings what those flights' shaders wrote too, and the merge of it put
/// that into title memory. Their own landings flag the same pieces and
/// fetched them again, to find every byte merged. A piece that a fetch held
/// whole, behind the flight that flags it, has nothing more of that flight.
/// (Bytes left out of that merge, the title's that went up behind the
/// fetch, went up behind that flight too, and stand over what it wrote.)
/// Sorted `(copy, block, from, to)` spans brought by one fetch.
type HadEntries = Vec<(u64, usize, usize, usize)>;

#[derive(Default)]
pub(crate) struct Had(Vec<(u64, HadEntries)>, Vec<HadEntries>);

impl Had {
    /// Flights from the one behind which `fence` is signalled on are landed
    /// next: what is of no use to them is dropped.
    pub(crate) fn landing(&mut self, fence: u64) {
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i].0 >= fence {
                i += 1;
            } else {
                let (_, mut entries) = self.0.swap_remove(i);
                if self.1.len() < 16 {
                    entries.clear();
                    self.1.push(entries);
                }
            }
        }
    }

    /// A fetch that ran behind every flight up to `fence` brought (copy,
    /// title address, bytes) `pieces`. They are merged before the next ask.
    pub(crate) fn fetched(&mut self, fence: u64, pieces: impl Iterator<Item = Piece>) {
        let mut entries = self.1.pop().unwrap_or_default();
        entries.clear();
        for (copy, at, len) in pieces {
            entries.push((copy, at / BLOCK, at, at + len));
        }
        if entries.is_empty() {
            if self.1.len() < 16 {
                self.1.push(entries);
            }
            return;
        }
        entries.sort_unstable_by_key(|&(copy, block, _, _)| (copy, block));
        // (Two parts of a block that do not touch: the longer one.)
        let mut write = 0usize;
        for read in 0..entries.len() {
            let item = entries[read];
            if write > 0 && entries[write - 1].0 == item.0 && entries[write - 1].1 == item.1 {
                let prev = entries[write - 1];
                if item.3 - item.2 > prev.3 - prev.2 {
                    entries[write - 1] = item;
                }
            } else {
                entries[write] = item;
                write += 1;
            }
        }
        entries.truncate(write);
        self.0.push((fence, entries));
    }

    /// Whether a fetch behind the flight of `fence` brought all of the
    /// piece.
    pub(crate) fn holds(&self, fence: u64, (copy, at, len): Piece) -> bool {
        let block = at / BLOCK;
        let end = at + len;
        self.0.iter().any(|(behind, entries)| {
            *behind >= fence
                && entries
                    .binary_search_by_key(&(copy, block), |&(c, b, _, _)| (c, b))
                    .is_ok_and(|idx| {
                        let (_, _, from, to) = entries[idx];
                        from <= at && end <= to
                    })
        })
    }
}

/// Whether a piece is put through a view of ours while the runtime changes
/// a mapping too (`VICTORY_LAND_ANYTIME=0`: through the title's address, as
/// before).
///
/// While the world streams a change is under way nearly all the time (pages
/// are mapped in groups, eight threads side by side: 28 of 1,620 pieces a
/// frame went through a view of ours in run textures-4, 630 in run n03). Put
/// through the title's address a piece opens the guards of its blocks, 5,000
/// changes of protection a frame, which wait for the address-space lock the
/// mapping wants as well, and every refresh guards them again: the frame went
/// from 105 to 140 ms. The record names a run of a section only while it is
/// mapped there (it is taken out before a view goes and put in when one is
/// there), so the change is one of other memory, or one the title makes of
/// memory its shaders are writing at that moment, which it may not (its
/// fences are signalled after the landing).
fn anytime() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAND_ANYTIME").is_none_or(|v| v != "0"))
}

/// Per-job piece counters flushed once per landing instead of per piece.
#[derive(Default)]
struct PieceStats {
    pieces: u64,
    beside: u64,
    direct: u64,
    new_pieces: u64,
    pages: u64,
    new_pages: u64,
    new_blocks: u64,
    dwords: u64,
    missing: u64,
    put_pieces: u64,
    put_bytes: u64,
}

impl PieceStats {
    fn merge_from(&mut self, other: &mut Self) {
        self.pieces += other.pieces;
        self.beside += other.beside;
        self.direct += other.direct;
        self.new_pieces += other.new_pieces;
        self.pages += other.pages;
        self.new_pages += other.new_pages;
        self.new_blocks += other.new_blocks;
        self.dwords += other.dwords;
        self.missing += other.missing;
        self.put_pieces += other.put_pieces;
        self.put_bytes += other.put_bytes;
        *other = Self::default();
    }

    fn flush(&mut self) {
        if self.pieces == 0 {
            return;
        }
        count(stat::PIECES, self.pieces);
        if self.beside > 0 {
            count(stat::BESIDE, self.beside);
        }
        if self.direct > 0 {
            count(stat::DIRECT, self.direct);
        }
        if self.new_pieces > 0 {
            count(stat::NEW_PIECES, self.new_pieces);
        }
        if self.pages > 0 {
            count(stat::PAGES, self.pages);
        }
        if self.new_pages > 0 {
            count(stat::NEW_PAGES, self.new_pages);
        }
        if self.new_blocks > 0 {
            count(stat::NEW_BLOCKS, self.new_blocks);
        }
        if self.dwords > 0 {
            count(stat::DWORDS, self.dwords);
        }
        if self.missing > 0 {
            count(stat::MISSING, self.missing);
        }
        if self.put_pieces > 0 {
            crate::shadow::PUT[0].fetch_add(self.put_pieces, Ordering::Relaxed);
        }
        if self.put_bytes > 0 {
            crate::shadow::PUT[2].fetch_add(self.put_bytes, Ordering::Relaxed);
        }
        *self = Self::default();
    }
}

/// What a job wrote beside the guards, to be noted ([`Notes::flush`]).
#[derive(Default)]
pub(crate) struct Notes {
    /// Direct landing spans `(at, len)` whose guards were opened ahead of
    /// writing, to be noted in `LANDED` and descriptor remapping on flush.
    direct: Vec<(usize, usize)>,
    /// Pages of 4 KiB, by number.
    pages: Vec<usize>,
    /// Per piece, from the first such page to the last: address, bytes.
    spans: Vec<(usize, usize)>,
    /// Per piece put beside the guards, all of it: its 64 KiB block and the
    /// copy it was landed through (which the job holds until the flush).
    landed: Vec<(usize, *const crate::shadow::Shadow)>,
    /// Job-local stats flushed once with the batch.
    stats: PieceStats,
}

// SAFETY: the pointers are used by the job that has the notes, in `flush`.
unsafe impl Send for Notes {}

impl Drop for Notes {
    fn drop(&mut self) {
        if !self.pages.is_empty() || !self.direct.is_empty() {
            self.flush();
        } else {
            self.stats.flush();
        }
    }
}

/// Whether a copy a landing went through is noted as up to date with it
/// (`VICTORY_LAND_TAKEN=0`: it is not, and the next refresh copies the 64
/// KiB again and sends them up to the card, as before).
///
/// What a landing puts into title memory the copy holds already: the card
/// wrote it there, and a copy in the card's memory was given it on the CPU's
/// side by the same merge. But the block counted as written, for that copy
/// as for every other one, so the next refresh copied the whole block, sent
/// it up and had the card hash it again: some 900 blocks a frame landed
/// beside the guards, of the 103 MB a frame that went up (run record-1).
///
/// Why it may be left out ([`crate::shadow::Shadow::landed`]): the copy held
/// title memory's bytes of the block before the landing, if it had taken it
/// after the block's last noted write and no write was to be noted (the
/// block's bit, `crate::watch::block_published`), and the landing put the
/// same bytes into both. Only where one copy alone landed in the block.
fn taken() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAND_TAKEN").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line: blocks landed in beside the guards, and
/// those of them the copy was noted as up to date with.
static TAKEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Collapses `landed` entries by 64 KiB block: each block appears once with
/// its copy pointer if every entry for that block came through the same copy,
/// or null if multiple copies touched the block.
fn collapse_landed<T>(landed: &mut Vec<(usize, *const T)>) {
    if landed.len() <= 1 {
        return;
    }
    landed.sort_unstable_by_key(|l| l.0);
    let mut write = 0usize;
    for read in 0..landed.len() {
        let (block, copy) = landed[read];
        if write > 0 && landed[write - 1].0 == block {
            if landed[write - 1].1 != copy {
                landed[write - 1].1 = std::ptr::null();
            }
        } else {
            landed[write] = (block, copy);
            write += 1;
        }
    }
    landed.truncate(write);
}

impl Notes {
    /// At the end of a job: what it wrote beside the guards is noted.
    pub(crate) fn flush(&mut self) {
        self.stats.flush();
        if self.pages.is_empty() && self.direct.is_empty() {
            return;
        }
        let noting = std::time::Instant::now();
        if !self.direct.is_empty() {
            crate::watch::landed_direct(&self.direct);
            self.direct.clear();
        }
        if !self.pages.is_empty() {
            let (now, blocks) = crate::watch::landed_beside(&self.pages, &self.spans);
            TAKEN[0].fetch_add(blocks.len() as u64, Ordering::Relaxed);
            if taken() && !blocks.is_empty() && !self.landed.is_empty() {
                collapse_landed(&mut self.landed);
                let mut taken_ok = 0u64;
                for (block, before) in blocks {
                    let Ok(idx) = self.landed.binary_search_by_key(&block, |l| l.0) else {
                        continue;
                    };
                    let copy = self.landed[idx].1;
                    if !copy.is_null() {
                        // SAFETY: the job holds its copies until this is done.
                        let copy = unsafe { &*copy };
                        taken_ok += u64::from(copy.landed(block, before, now));
                    }
                }
                if taken_ok > 0 {
                    TAKEN[1].fetch_add(taken_ok, Ordering::Relaxed);
                }
            }
            self.pages.clear();
            self.spans.clear();
            self.landed.clear();
        }
        spent(stat::NOTES, noting);
    }

    /// Flushes all jobs' notes in one combined batch after `land::each`
    /// finishes, so `JOURNAL`, `VIEWS`, and `REMAPPED` are locked once per
    /// landing instead of once per job across contending worker threads.
    pub(crate) fn flush_all(all: &mut [Notes]) {
        if let [single] = all {
            single.flush();
            return;
        }
        let (mut direct_cap, mut pages_cap, mut spans_cap, mut landed_cap) = (0, 0, 0, 0);
        for n in all.iter() {
            direct_cap += n.direct.len();
            pages_cap += n.pages.len();
            spans_cap += n.spans.len();
            landed_cap += n.landed.len();
        }
        let mut combined = Notes {
            direct: Vec::with_capacity(direct_cap),
            pages: Vec::with_capacity(pages_cap),
            spans: Vec::with_capacity(spans_cap),
            landed: Vec::with_capacity(landed_cap),
            stats: PieceStats::default(),
        };
        for n in all {
            combined.direct.append(&mut n.direct);
            combined.pages.append(&mut n.pages);
            combined.spans.append(&mut n.spans);
            combined.landed.append(&mut n.landed);
            combined.stats.merge_from(&mut n.stats);
        }
        combined.flush();
    }
}

/// Lands one piece: `parts` (offsets from and to) of the bytes at `now`,
/// which the card wrote, go into title memory from `title` on and into
/// `held` ([`crate::safecopy::merge`] says how, and what `take` is). The
/// piece lies in one 64 KiB block of title memory. Returns the bytes put.
///
/// # Safety
/// `now` and `held` are ours from 0 to the last part's end, and nothing but
/// the card writes `now` there, nothing but this call `held`.
pub(crate) unsafe fn piece(
    title: usize,
    now: *const u8,
    held: *mut u8,
    parts: &[(usize, usize)],
    take: bool,
    notes: &mut Notes,
    copy: *const crate::shadow::Shadow,
) -> u64 {
    // SAFETY: the caller's.
    unsafe { piece_at(title, now, held, parts, take, notes, beside_on(), copy) }
}

/// [`piece`], and whether a view of ours is looked for.
///
/// # Safety
/// [`piece`]'s.
#[allow(clippy::too_many_arguments)]
unsafe fn piece_at(
    title: usize,
    now: *const u8,
    held: *mut u8,
    parts: &[(usize, usize)],
    take: bool,
    notes: &mut Notes,
    beside: bool,
    copy: *const crate::shadow::Shadow,
) -> u64 {
    let Some(end) = parts.last().map(|p| p.1) else {
        return 0;
    };
    // From here until the piece is put the runtime changes no mapping: our
    // view's address stays where the title sees `title`. Not waited for: if
    // a change is under way, what the record of the views says now does
    // ([`anytime`]), or the title's own address.
    let reading = beside.then(crate::watch::title_memory_reading_now).flatten();
    let beside = if reading.is_some() || beside && anytime() { crate::inplace::beside(title, end) } else { None };
    notes.stats.pieces += 1;
    if beside.is_some() {
        notes.stats.beside += 1;
    } else {
        notes.stats.direct += 1;
    }
    // The pages that differ, before any is written: none, and the guard
    // stays; else it is opened once for the piece.
    let base = title / PAGE;
    let mut differing_mask = u32::MAX;
    if beside.is_none() {
        drop(reading);
        differing_mask = 0;
        let mut scanned_pages = 0u64;
        for_pages(title, parts, |from, n| {
            scanned_pages += 1;
            // SAFETY: the caller's.
            if unsafe { crate::safecopy::differ(now.add(from), held.add(from), n) } {
                let idx = (title + from) / PAGE - base;
                if idx < 32 {
                    differing_mask |= 1u32 << idx;
                }
            }
        });
        if differing_mask == 0 {
            notes.stats.pages += scanned_pages;
            return 0;
        }
        let first = differing_mask.trailing_zeros() as usize;
        let last = 31 - differing_mask.leading_zeros() as usize;
        let (from, to) = (((base + first) * PAGE).max(title), ((base + last + 1) * PAGE).min(title + end));
        let opening = std::time::Instant::now();
        if reads::on() {
            reads::again(from, to - from);
        }
        crate::watch::landing_open_guards(from, to - from);
        notes.direct.push((from, to - from));
        spent(stat::NOTES, opening);
    }
    let into = beside.unwrap_or(title);
    let since = if beside.is_none() { crate::watch::changes() } else { 0 };
    let (mut pages, mut new_pages, mut blocks, mut dwords, mut missing) = (0, 0u64, 0, 0, 0);
    let mut span: Option<(usize, usize)> = None;
    // Through the title's own address: the parts that changed
    // (`VICTORY_LAND_READS`).
    let mut apart: Vec<(usize, usize)> = Vec::new();
    for_pages(title, parts, |from, n| {
        pages += 1;
        if beside.is_none() {
            let idx = (title + from) / PAGE - base;
            if idx < 32 && (differing_mask & (1u32 << idx)) == 0 {
                return;
            }
        }
        // SIMD 128 B/iter early-out on clean pages and clean prefix/suffix trim
        // for 32-byte-aligned page slices before invoking `safecopy::merge`.
        let (skip, merge_len) = if (title + from).is_multiple_of(32) {
            // SAFETY: the caller's.
            match unsafe { diff_bounds(now.add(from), held.add(from), n) } {
                Some((s, e)) => (s, e - s),
                None => return,
            }
        } else {
            // SAFETY: the caller's.
            if unsafe { first_diff_offset(now.add(from), held.add(from), n) }.is_none() {
                return;
            }
            (0, n)
        };
        // SAFETY: the caller's; title memory, by an address that shows it
        // (`beside`) or the title's own.
        let merge = |take| unsafe {
            crate::safecopy::merge(
                into.wrapping_add(from + skip) as *mut u8,
                now.add(from + skip),
                held.add(from + skip),
                merge_len,
                take,
            )
        };
        let mut done = merge(take && beside.is_some());
        if !done.there && beside.is_none() {
            // Away only while the runtime changes a mapping beside it: the
            // rest of it when that is done. What is still not there then is
            // taken as the caller says.
            let mut put = done.dwords;
            let again = crate::watch::again_after_change(since, || {
                done = merge(false);
                put += done.dwords;
                done.there
            });
            if !again && take {
                done = merge(true);
                put += done.dwords;
            }
            done.dwords = put;
            // (What was new to the first try was new.)
            done.new = done.new.max(1);
        }
        blocks += done.new;
        dwords += done.dwords;
        missing += u64::from(!done.there);
        if done.new > 0 {
            new_pages += 1;
            if beside.is_some() {
                let page = (title + from) / PAGE;
                // (Two parts in one page.)
                if notes.pages.last() != Some(&page) {
                    notes.pages.push(page);
                }
                let s = span.get_or_insert((title + from, title + from + n));
                s.1 = title + from + n;
            } else if reads::on() {
                apart.push((title + from, n));
            }
        }
    });
    if let Some((from, to)) = span {
        notes.spans.push((from, to - from));
        // Not through a copy that is not to be noted, if that is asked: the
        // block then has two.
        let through = if missing == 0 { copy } else { std::ptr::null() };
        notes.landed.push((title / BLOCK, through));
    }
    if !apart.is_empty() {
        reads::watch(&apart);
    }
    notes.stats.new_pieces += u64::from(new_pages > 0);
    notes.stats.pages += pages;
    notes.stats.new_pages += new_pages;
    notes.stats.new_blocks += blocks;
    notes.stats.dwords += dwords;
    notes.stats.missing += missing;
    notes.stats.put_pieces += u64::from(dwords > 0);
    notes.stats.put_bytes += dwords * 4;
    dwords * 4
}

/// `parts` of a piece that begins at `title`, cut where 4 KiB pages of title
/// memory end: offset and bytes.
fn for_pages(title: usize, parts: &[(usize, usize)], mut f: impl FnMut(usize, usize)) {
    for &(from, to) in parts {
        let mut at = from;
        while at < to {
            let n = (PAGE - (title + at) % PAGE).min(to - at);
            f(at, n);
            at += n;
        }
    }
}

/// Returns the largest 32-byte-aligned offset `<= len` before the first byte
/// where `a[..len]` and `b[..len]` differ, or `None` if all `len` bytes match.
///
/// # Safety
/// `a` and `b` must be readable for `len` bytes.
unsafe fn first_diff_offset(a: *const u8, b: *const u8, len: usize) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was verified above; `a` and `b` are valid for `len` bytes.
        return unsafe { first_diff_offset_avx2(a, b, len) };
    }
    // SAFETY: `a` and `b` are valid for `len` bytes.
    unsafe { first_diff_offset_scalar(a, b, len) }
}

/// Returns `(start, end)` aligned to 32-byte block boundaries (except `end`
/// may equal `len` if the tail differs) covering all bytes where `a[..len]`
/// and `b[..len]` differ, or `None` if all `len` bytes match.
///
/// # Safety
/// `a` and `b` must be readable for `len` bytes.
unsafe fn diff_bounds(a: *const u8, b: *const u8, len: usize) -> Option<(usize, usize)> {
    // SAFETY: caller's.
    let start = unsafe { first_diff_offset(a, b, len) }?;
    // SAFETY: `start < len`, caller's.
    let end = unsafe { last_diff_end(a, b, start, len) };
    Some((start, end))
}

/// Returns the end offset (a multiple of 32, or `len` if the tail `< 32`
/// differs) after the last differing byte in `[start..len)`.
///
/// # Safety
/// `a` and `b` must be readable for `len` bytes and `start <= len`.
unsafe fn last_diff_end(a: *const u8, b: *const u8, start: usize, len: usize) -> usize {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was verified above; `a` and `b` are valid for `len` bytes.
        return unsafe { last_diff_end_avx2(a, b, start, len) };
    }
    // SAFETY: `a` and `b` are valid for `len` bytes.
    unsafe { last_diff_end_scalar(a, b, start, len) }
}

/// # Safety
/// `a` and `b` must be readable for `len` bytes.
unsafe fn first_diff_offset_scalar(a: *const u8, b: *const u8, len: usize) -> Option<usize> {
    let mut at = 0usize;
    while at + 32 <= len {
        // SAFETY: `at + 32 <= len`.
        let diff = unsafe {
            (a.add(at).cast::<u64>().read_unaligned() ^ b.add(at).cast::<u64>().read_unaligned())
                | (a.add(at + 8).cast::<u64>().read_unaligned() ^ b.add(at + 8).cast::<u64>().read_unaligned())
                | (a.add(at + 16).cast::<u64>().read_unaligned() ^ b.add(at + 16).cast::<u64>().read_unaligned())
                | (a.add(at + 24).cast::<u64>().read_unaligned() ^ b.add(at + 24).cast::<u64>().read_unaligned())
        };
        if diff != 0 {
            return Some(at);
        }
        at += 32;
    }
    let mut tail = at;
    while tail < len {
        // SAFETY: `tail < len`.
        if unsafe { a.add(tail).read_volatile() != b.add(tail).read_volatile() } {
            return Some(at);
        }
        tail += 1;
    }
    None
}

/// # Safety
/// `a` and `b` must be readable for `len` bytes and `start <= len`.
unsafe fn last_diff_end_scalar(a: *const u8, b: *const u8, start: usize, len: usize) -> usize {
    let aligned_end = len & !31;
    for i in aligned_end..len {
        // SAFETY: `i < len`.
        if unsafe { a.add(i).read_volatile() != b.add(i).read_volatile() } {
            return len;
        }
    }
    let mut end = aligned_end;
    while end >= start + 32 {
        let at = end - 32;
        // SAFETY: `at + 32 <= len`.
        let diff = unsafe {
            (a.add(at).cast::<u64>().read_unaligned() ^ b.add(at).cast::<u64>().read_unaligned())
                | (a.add(at + 8).cast::<u64>().read_unaligned() ^ b.add(at + 8).cast::<u64>().read_unaligned())
                | (a.add(at + 16).cast::<u64>().read_unaligned() ^ b.add(at + 16).cast::<u64>().read_unaligned())
                | (a.add(at + 24).cast::<u64>().read_unaligned() ^ b.add(at + 24).cast::<u64>().read_unaligned())
        };
        if diff != 0 {
            return end;
        }
        end = at;
    }
    (start + 32).min(len)
}

#[cfg(target_arch = "x86_64")]
/// # Safety
/// `a` and `b` must be readable for `len` bytes and the CPU must support AVX2.
#[target_feature(enable = "avx2")]
unsafe fn first_diff_offset_avx2(a: *const u8, b: *const u8, len: usize) -> Option<usize> {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_or_si256, _mm256_testz_si256, _mm256_xor_si256};
    let mut at = 0usize;
    while at + 128 <= len {
        // SAFETY: `at + 128 <= len`.
        let (d0, d1, d2, d3) = unsafe {
            let x0 = _mm256_loadu_si256(a.add(at).cast::<__m256i>());
            let y0 = _mm256_loadu_si256(b.add(at).cast::<__m256i>());
            let x1 = _mm256_loadu_si256(a.add(at + 32).cast::<__m256i>());
            let y1 = _mm256_loadu_si256(b.add(at + 32).cast::<__m256i>());
            let x2 = _mm256_loadu_si256(a.add(at + 64).cast::<__m256i>());
            let y2 = _mm256_loadu_si256(b.add(at + 64).cast::<__m256i>());
            let x3 = _mm256_loadu_si256(a.add(at + 96).cast::<__m256i>());
            let y3 = _mm256_loadu_si256(b.add(at + 96).cast::<__m256i>());
            (
                _mm256_xor_si256(x0, y0),
                _mm256_xor_si256(x1, y1),
                _mm256_xor_si256(x2, y2),
                _mm256_xor_si256(x3, y3),
            )
        };
        let any = _mm256_or_si256(_mm256_or_si256(d0, d1), _mm256_or_si256(d2, d3));
        if _mm256_testz_si256(any, any) == 0 {
            if _mm256_testz_si256(d0, d0) == 0 {
                return Some(at);
            }
            if _mm256_testz_si256(d1, d1) == 0 {
                return Some(at + 32);
            }
            if _mm256_testz_si256(d2, d2) == 0 {
                return Some(at + 64);
            }
            return Some(at + 96);
        }
        at += 128;
    }
    while at + 32 <= len {
        // SAFETY: `at + 32 <= len`.
        let d = unsafe {
            let x = _mm256_loadu_si256(a.add(at).cast::<__m256i>());
            let y = _mm256_loadu_si256(b.add(at).cast::<__m256i>());
            _mm256_xor_si256(x, y)
        };
        if _mm256_testz_si256(d, d) == 0 {
            return Some(at);
        }
        at += 32;
    }
    for i in at..len {
        // SAFETY: `i < len`.
        if unsafe { a.add(i).read_volatile() != b.add(i).read_volatile() } {
            return Some(at);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
/// # Safety
/// `a` and `b` must be readable for `len` bytes, `start <= len`, and the CPU must support AVX2.
#[target_feature(enable = "avx2")]
unsafe fn last_diff_end_avx2(a: *const u8, b: *const u8, start: usize, len: usize) -> usize {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_or_si256, _mm256_testz_si256, _mm256_xor_si256};
    let aligned_end = len & !31;
    for i in aligned_end..len {
        // SAFETY: `i < len`.
        if unsafe { a.add(i).read_volatile() != b.add(i).read_volatile() } {
            return len;
        }
    }
    let mut end = aligned_end;
    while end >= start + 128 {
        let base = end - 128;
        // SAFETY: `base + 128 <= len`.
        let (d0, d1, d2, d3) = unsafe {
            let x0 = _mm256_loadu_si256(a.add(base).cast::<__m256i>());
            let y0 = _mm256_loadu_si256(b.add(base).cast::<__m256i>());
            let x1 = _mm256_loadu_si256(a.add(base + 32).cast::<__m256i>());
            let y1 = _mm256_loadu_si256(b.add(base + 32).cast::<__m256i>());
            let x2 = _mm256_loadu_si256(a.add(base + 64).cast::<__m256i>());
            let y2 = _mm256_loadu_si256(b.add(base + 64).cast::<__m256i>());
            let x3 = _mm256_loadu_si256(a.add(base + 96).cast::<__m256i>());
            let y3 = _mm256_loadu_si256(b.add(base + 96).cast::<__m256i>());
            (
                _mm256_xor_si256(x0, y0),
                _mm256_xor_si256(x1, y1),
                _mm256_xor_si256(x2, y2),
                _mm256_xor_si256(x3, y3),
            )
        };
        let any = _mm256_or_si256(_mm256_or_si256(d0, d1), _mm256_or_si256(d2, d3));
        if _mm256_testz_si256(any, any) == 0 {
            if _mm256_testz_si256(d3, d3) == 0 {
                return end;
            }
            if _mm256_testz_si256(d2, d2) == 0 {
                return base + 96;
            }
            if _mm256_testz_si256(d1, d1) == 0 {
                return base + 64;
            }
            return base + 32;
        }
        end = base;
    }
    while end >= start + 32 {
        let at = end - 32;
        // SAFETY: `at + 32 <= len`.
        let d = unsafe {
            let x = _mm256_loadu_si256(a.add(at).cast::<__m256i>());
            let y = _mm256_loadu_si256(b.add(at).cast::<__m256i>());
            _mm256_xor_si256(x, y)
        };
        if _mm256_testz_si256(d, d) == 0 {
            return end;
        }
        end = at;
    }
    (start + 32).min(len)
}

pub(crate) mod leave;
mod reads;
#[cfg(test)]
mod tests;
