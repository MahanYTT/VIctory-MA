//! Uploads of textures picked by index put in the order lists are submitted,
//! not the order they were translated (`VICTORY_THIN_UPLOAD_ORDER`, on unless
//! `0`, with thin lists, `crate::list::thin`).
//!
//! With thin lists our threads translate lists out of the order they are
//! submitted. The texture pass (`crate::draw::State::heap_textures`) takes a
//! slot out of the queue of due slots and may write its descriptor at once,
//! while the upload into the host copy it points at waits for the pass's own
//! list's prelude at submission ([`super::prelude_uploads`]). A list translated
//! after the pass but submitted before the pass's list finds the slot not
//! due, reads it by index, and samples a host copy whose upload has not run
//! yet: a frame of black skin, or a poster with no alpha.
//!
//! So the uploads a texture pass records are also put in a queue here, and
//! each submission first claims what is queued, in front of its own uploads
//! ([`take`]). A pass holds an [`Open`] guard from before it takes slots out of
//! the queue until it ends; [`take`] closes the epoch and waits (at most
//! [`wait_limit`]) for the passes of the closed epoch. Why that is enough: a
//! list can only skip a slot after some pass took it out; that pass opened
//! its guard before; the list was translated whole before it is submitted;
//! so at its submission the pass is in the closed epoch, is waited for, and
//! its upload is claimed ahead of the list.
//!
//! The wait has a limit, because a pass may block on what only the thread
//! that submits lets go (room for staging, the admission of a texture pass,
//! `ahead::listed`'s wait): what such a pass records later is claimed by the
//! next submission, or by its own list (counted as timeouts).

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::PreludeUpload;

/// Default cap for waiting on an in-flight texture pass (500 µs).
/// Keeping this sub-millisecond prevents multi-millisecond submit-thread stalls
/// while still catching fast passes; anything pushed later is claimed by the
/// next submission. Override with `VICTORY_THIN_UPLOAD_WAIT_US`.
const DEFAULT_WAIT_US: u64 = 500;

/// Power-of-two epoch ring size so a single timed-out slow pass does not
/// repeatedly stall alternating submissions before it completes.
const EPOCH_SLOTS: usize = 8;

/// Whether `VICTORY_THIN_UPLOAD_ORDER` is on (unless `0`; thin lists or not).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_UPLOAD_ORDER").is_none_or(|v| v != "0"))
}

/// Whether uploads recorded by texture passes are claimed at the next
/// submission ([`take`]): asked, and lists are thin.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = wanted() && crate::list::thin::on();
        if on {
            tracing::info!(
                limit_us = wait_limit().as_micros() as u64,
                "thin lists: uploads recorded by texture passes are claimed by the next submission, ahead of its lists \
                 (VICTORY_THIN_UPLOAD_ORDER)"
            );
        }
        on
    })
}

/// How long a submission waits at most for the texture passes it may depend
/// on (`VICTORY_THIN_UPLOAD_WAIT_US`, 500 µs when unset).
pub(crate) fn wait_limit() -> Duration {
    static US: OnceLock<u64> = OnceLock::new();
    Duration::from_micros(*US.get_or_init(|| {
        std::env::var("VICTORY_THIN_UPLOAD_WAIT_US")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_WAIT_US)
    }))
}

thread_local! {
    /// Guards this thread holds: a [`Hoist::take`] on it does not wait for
    /// itself.
    static HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct Queue<T> {
    items: Vec<T>,
    seen: Option<HashSet<usize>>,
}

impl<T> Queue<T> {
    const fn new() -> Self {
        Self { items: Vec::new(), seen: None }
    }
}

/// A queue of items and an epoch ring of open passes.
pub(crate) struct Hoist<T> {
    queue: Mutex<Queue<T>>,
    queued: AtomicU64,
    epoch: AtomicU64,
    open: [AtomicU64; EPOCH_SLOTS],
    total_open: AtomicU64,
    /// Takes waiting for an epoch counter to reach zero.
    waiting: AtomicU64,
    lock: Mutex<()>,
    closed: Condvar,
}

/// What [`Hoist::take`] found.
pub(crate) struct Taken<T> {
    pub(crate) items: Vec<T>,
    pub(crate) waited: Duration,
    /// Passes of the closed epoch were still open at the limit.
    pub(crate) timed_out: bool,
}

/// A pass of the current epoch, open until dropped.
pub(crate) struct Open<'a, T> {
    hoist: &'a Hoist<T>,
    side: usize,
    /// Counted in this thread's [`HELD`] (not for [`Hoist::open_detached`]).
    held: bool,
}

impl<T> Hoist<T> {
    pub(crate) const fn new() -> Self {
        Self {
            queue: Mutex::new(Queue::new()),
            queued: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            open: [const { AtomicU64::new(0) }; EPOCH_SLOTS],
            total_open: AtomicU64::new(0),
            waiting: AtomicU64::new(0),
            lock: Mutex::new(()),
            closed: Condvar::new(),
        }
    }

    /// Opens a pass in the current epoch.
    pub(crate) fn open(&self) -> Open<'_, T> {
        self.open_on(true)
    }

    /// As [`Hoist::open`], for a guard that may end on another thread (a
    /// pass done aside, `crate::host::aside`): not counted as held by this
    /// thread, so a take here waits for it like for any other.
    pub(crate) fn open_detached(&self) -> Open<'_, T> {
        self.open_on(false)
    }

    fn open_on(&self, held: bool) -> Open<'_, T> {
        loop {
            let epoch = self.epoch.load(SeqCst);
            let side = (epoch as usize) & (EPOCH_SLOTS - 1);
            self.total_open.fetch_add(1, SeqCst);
            self.open[side].fetch_add(1, SeqCst);
            // A take closed the epoch meanwhile: this pass has taken nothing
            // out yet, so it belongs to the new one.
            if self.epoch.load(SeqCst) == epoch {
                if held {
                    HELD.set(HELD.get() + 1);
                }
                return Open { hoist: self, side, held };
            }
            self.close(side);
        }
    }

    fn close(&self, side: usize) {
        let prev = self.open[side].fetch_sub(1, SeqCst);
        self.total_open.fetch_sub(1, SeqCst);
        if prev == 1 && self.waiting.load(SeqCst) > 0 {
            let _lock = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.closed.notify_all();
        }
    }

    pub(crate) fn push(&self, item: T) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.items.push(item);
        self.queued.fetch_add(1, SeqCst);
    }

    /// Pushes `item` only if `key` is not already queued in the current batch.
    /// Returns `true` if `item` was queued, `false` if deduplicated.
    pub(crate) fn push_unique(&self, key: usize, item: T) -> bool {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let seen = q.seen.get_or_insert_with(HashSet::new);
        if !seen.insert(key) {
            return false;
        }
        q.items.push(item);
        self.queued.fetch_add(1, SeqCst);
        true
    }

    /// Closes the current epoch, waits at most `limit` for its passes to
    /// end, and takes what is queued.
    pub(crate) fn take(&self, limit: Duration) -> Taken<T> {
        // Lock-free fast path when no pass is open and nothing is queued.
        if self.total_open.load(SeqCst) == 0 && self.queued.load(SeqCst) == 0 {
            return Taken { items: Vec::new(), waited: Duration::ZERO, timed_out: false };
        }
        let mut waited = Duration::ZERO;
        let mut timed_out = false;
        {
            let mut lock = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let side = (self.epoch.fetch_add(1, SeqCst) as usize) & (EPOCH_SLOTS - 1);
            // (A thread inside a pass would wait for itself.)
            if HELD.get() == 0 && self.open[side].load(SeqCst) > 0 {
                if limit.is_zero() {
                    timed_out = true;
                } else {
                    let started = Instant::now();
                    self.waiting.fetch_add(1, SeqCst);
                    while self.open[side].load(SeqCst) > 0 {
                        let left = limit.saturating_sub(started.elapsed());
                        if left.is_zero() {
                            timed_out = true;
                            break;
                        }
                        lock = self.closed.wait_timeout(lock, left).unwrap_or_else(|e| e.into_inner()).0;
                    }
                    self.waiting.fetch_sub(1, SeqCst);
                    waited = started.elapsed();
                }
            }
        }
        if self.queued.load(SeqCst) == 0 {
            return Taken { items: Vec::new(), waited, timed_out };
        }
        let items = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(seen) = &mut q.seen {
                seen.clear();
            }
            self.queued.store(0, SeqCst);
            std::mem::take(&mut q.items)
        };
        Taken { items, waited, timed_out }
    }
}

impl<T> Drop for Open<'_, T> {
    fn drop(&mut self) {
        if self.held {
            HELD.set(HELD.get().saturating_sub(1));
        }
        self.hoist.close(self.side);
    }
}

static HOISTED: Hoist<PreludeUpload> = Hoist::new();

/// Counts since the last five-second line: pushed, claimed by a submission
/// through here, found with nothing to claim, claimed already when their own
/// list came to them, claimed again by their own list (changed since), takes
/// that waited, wait µs, longest wait µs, timeouts.
static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// Whether an upload still needs hoisting ahead of its own list.
///
/// Only textures that have never been uploaded yet or whose staging buffer is
/// already marked dirty need to be hoisted. Already-uploaded, non-dirty
/// textures already have valid VRAM contents (their own list still refreshes
/// and uploads them if title memory changed), and host-written textures are
/// always skipped at submission.
#[inline]
fn needs_hoist_state(uploaded: bool, dirty: bool, was_hoisted: bool, host_written: bool) -> bool {
    !was_hoisted && !host_written && (!uploaded || dirty)
}

fn needs_hoist(upload: &PreludeUpload) -> bool {
    let host_written = super::prelude_recheck() && super::is_host_written(upload.resource);
    needs_hoist_state(
        upload.staging.uploaded.load(Relaxed),
        upload.staging.dirty.load(Relaxed),
        upload.was_hoisted(),
        host_written,
    )
}

#[inline]
fn staging_key(upload: &PreludeUpload) -> usize {
    Arc::as_ptr(&upload.staging) as usize
}

/// Taken by a texture pass before it takes slots out of the due queue, held
/// until it ends.
pub(crate) fn open() -> Open<'static, PreludeUpload> {
    HOISTED.open()
}

/// An upload a texture pass recorded on its list.
pub(crate) fn push(upload: PreludeUpload) {
    if !needs_hoist(&upload) {
        return;
    }
    let key = staging_key(&upload);
    if HOISTED.push_unique(key, upload) {
        STATS[0].fetch_add(1, Relaxed);
    }
}

/// At a submission, before its first list's uploads: the uploads recorded
/// by the passes that may have taken out a slot its lists read.
pub(crate) fn take() -> Vec<PreludeUpload> {
    let mut taken = HOISTED.take(wait_limit());
    let us = taken.waited.as_micros() as u64;
    if us > 0 {
        STATS[5].fetch_add(1, Relaxed);
        STATS[6].fetch_add(us, Relaxed);
        STATS[7].fetch_max(us, Relaxed);
    }
    STATS[8].fetch_add(u64::from(taken.timed_out), Relaxed);
    taken.items.retain(needs_hoist);
    taken.items
}

/// Of the uploads [`take`] gave, `claimed` were claimed and `idle` had
/// nothing to upload.
pub(crate) fn claimed(claimed: usize, idle: usize) {
    STATS[1].fetch_add(claimed as u64, Relaxed);
    STATS[2].fetch_add(idle as u64, Relaxed);
}

/// An upload claimed through here, come to by its own list: `again` if
/// that claimed it once more.
pub(crate) fn own_list(again: bool) {
    STATS[if again { 4 } else { 3 }].fetch_add(1, Relaxed);
}

/// The five-second line (when on).
pub(crate) fn line() {
    if !on() {
        return;
    }
    let [pushed, moved, idle, skipped, again, waits, wait_us, longest, timeouts] = STATS.each_ref().map(|s| s.swap(0, Relaxed));
    tracing::info!(
        "thin upload order: {pushed} uploads from texture passes queued, {moved} claimed ahead by a submission ({idle} had \
         nothing to upload), {skipped} then skipped by their own list ({again} uploaded again); waited for passes {waits} \
         times, {wait_us} us in all, longest {longest} us, {timeouts} timeouts"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    /// With no pass open a take does not wait, and drains the queue.
    #[test]
    fn take_drains_without_waiting() {
        let hoist = Hoist::<u32>::new();
        hoist.push(1);
        hoist.push(2);
        let taken = hoist.take(Duration::from_secs(5));
        assert_eq!(taken.items, vec![1, 2]);
        assert!(!taken.timed_out);
        assert_eq!(taken.waited, Duration::ZERO);
        let empty = hoist.take(Duration::ZERO);
        assert!(empty.items.is_empty());
        assert_eq!(empty.waited, Duration::ZERO);
    }

    /// A take waits for a pass of the epoch it closes, and gets what that
    /// pass pushed before it ended.
    #[test]
    fn take_waits_for_open_pass() {
        let hoist = Arc::new(Hoist::<u32>::new());
        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let pass = {
            let hoist = hoist.clone();
            std::thread::spawn(move || {
                let open = hoist.open();
                opened_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                hoist.push(7);
                drop(open);
            })
        };
        opened_rx.recv().unwrap();
        let taken = hoist.take(Duration::from_secs(10));
        assert!(!taken.timed_out);
        assert_eq!(taken.items, vec![7]);
        assert!(taken.waited >= Duration::from_millis(30));
        pass.join().unwrap();
    }

    /// A pass that does not end within the limit: the take gives up, and
    /// what the pass pushes later goes to the next take.
    #[test]
    fn take_times_out() {
        let hoist = Arc::new(Hoist::<u32>::new());
        let release = Arc::new(AtomicBool::new(false));
        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let pass = {
            let (hoist, release) = (hoist.clone(), release.clone());
            std::thread::spawn(move || {
                let open = hoist.open();
                opened_tx.send(()).unwrap();
                while !release.load(SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                hoist.push(9);
                drop(open);
            })
        };
        opened_rx.recv().unwrap();
        let taken = hoist.take(Duration::from_millis(20));
        assert!(taken.timed_out);
        assert!(taken.items.is_empty());
        assert!(taken.waited >= Duration::from_millis(20));
        release.store(true, SeqCst);
        pass.join().unwrap();
        let taken = hoist.take(Duration::from_secs(5));
        assert_eq!(taken.items, vec![9]);
    }

    /// A take on a thread inside a pass does not wait for that pass (it
    /// would wait for itself until the limit).
    #[test]
    fn take_inside_a_pass_does_not_wait_for_itself() {
        let hoist = Hoist::<u32>::new();
        let _open = hoist.open();
        let taken = hoist.take(Duration::from_secs(5));
        assert!(!taken.timed_out);
        assert_eq!(taken.waited, Duration::ZERO);
    }

    /// A detached guard is waited for even on the thread that opened it, and
    /// may end on another thread.
    #[test]
    fn a_detached_pass_is_waited_for_and_ends_elsewhere() {
        let hoist: &'static Hoist<u32> = Box::leak(Box::new(Hoist::new()));
        let open = hoist.open_detached();
        assert_eq!(HELD.get(), 0);
        assert!(hoist.take(Duration::from_millis(10)).timed_out);
        drop(open);
        let open = hoist.open_detached();
        let pass = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            hoist.push(3);
            drop(open);
        });
        let taken = hoist.take(Duration::from_secs(10));
        assert!(!taken.timed_out);
        assert_eq!(taken.items, vec![3]);
        pass.join().unwrap();
        assert_eq!(HELD.get(), 0);
    }

    /// Multiple epochs: a slow pass that already timed out does not re-stall
    /// subsequent takes while it finishes.
    #[test]
    fn epochs_alternate() {
        let hoist = Arc::new(Hoist::<u32>::new());
        let _ = hoist.take(Duration::ZERO);
        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let (end_tx, end_rx) = std::sync::mpsc::channel::<()>();
        let pass = {
            let hoist = hoist.clone();
            std::thread::spawn(move || {
                let open = hoist.open();
                opened_tx.send(()).unwrap();
                end_rx.recv().unwrap();
                drop(open);
            })
        };
        opened_rx.recv().unwrap();
        assert!(hoist.take(Duration::from_millis(10)).timed_out);
        // Subsequent takes while the slow pass is still open do not stall again.
        for _ in 0..(EPOCH_SLOTS - 1) {
            let next = hoist.take(Duration::from_millis(10));
            assert!(!next.timed_out);
            assert_eq!(next.waited, Duration::ZERO);
        }
        end_tx.send(()).unwrap();
        pass.join().unwrap();
        assert!(!hoist.take(Duration::from_millis(10)).timed_out);
        assert!(!hoist.take(Duration::from_millis(10)).timed_out);
    }

    /// `push_unique` deduplicates items by key within a batch and resets after `take`.
    #[test]
    fn push_unique_deduplicates_within_batch_and_resets_on_take() {
        let hoist = Hoist::<u32>::new();
        assert!(hoist.push_unique(0x1000, 1));
        assert!(!hoist.push_unique(0x1000, 2));
        assert!(hoist.push_unique(0x2000, 3));
        let taken = hoist.take(Duration::ZERO);
        assert_eq!(taken.items, vec![1, 3]);
        // After drain, the same key can be queued in a new batch.
        assert!(hoist.push_unique(0x1000, 4));
        assert_eq!(hoist.take(Duration::ZERO).items, vec![4]);
    }

    /// `needs_hoist_state` skips already-uploaded clean textures, already-hoisted
    /// uploads, and host-written textures, while keeping first-time and dirty ones.
    #[test]
    fn needs_hoist_state_filters_noops() {
        // Never uploaded -> must hoist.
        assert!(needs_hoist_state(false, false, false, false));
        assert!(needs_hoist_state(false, true, false, false));
        // Already uploaded, dirty -> must hoist.
        assert!(needs_hoist_state(true, true, false, false));
        // Already uploaded, clean -> skip (no-op).
        assert!(!needs_hoist_state(true, false, false, false));
        // Already hoisted -> skip.
        assert!(!needs_hoist_state(false, true, true, false));
        // Host-written -> skip.
        assert!(!needs_hoist_state(false, true, false, true));
    }

    /// Zero wait limit times out immediately when a pass is open without sleeping.
    #[test]
    fn zero_limit_times_out_immediately() {
        let hoist = Hoist::<u32>::new();
        let _open = hoist.open_detached();
        let taken = hoist.take(Duration::ZERO);
        assert!(taken.timed_out);
        assert_eq!(taken.waited, Duration::ZERO);
    }
}
