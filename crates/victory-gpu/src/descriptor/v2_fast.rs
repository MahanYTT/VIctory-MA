//! Lock-free dynamic descriptor slot pool (`VICTORY_V2_DESC_FAST`, default ON).
//!
//! Eliminates single-mutex contention across concurrent thin-list drain and
//! recording threads when claiming and releasing dynamic descriptor slots.
#![deny(unsafe_code)]

use std::sync::{
    OnceLock,
    atomic::{
        AtomicU8, AtomicU32, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
};

static ENV_STATE: AtomicU8 = AtomicU8::new(0);

#[inline(always)]
pub(crate) fn enabled() -> bool {
    match ENV_STATE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => init_env_enabled(),
    }
}

#[cold]
#[inline(never)]
fn init_env_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        let enabled = !std::env::var("VICTORY_V2_DESC_FAST").is_ok_and(|value| {
            let value = value.trim();
            ["0", "false", "off", "no"]
                .iter()
                .any(|off| value.eq_ignore_ascii_case(off))
        });
        tracing::info!(
            enabled,
            "descriptors: lock-free dynamic slot pool (VICTORY_V2_DESC_FAST)"
        );
        enabled
    });
    ENV_STATE.store(if enabled { 2 } else { 1 }, Relaxed);
    enabled
}

#[repr(align(64))]
struct CachePaddedCursor(AtomicU32);

/// Distance in words at which `cursor` jumps to follow a newly found run.
const FAR_WORDS: usize = 16;

/// Lock-free bitmap allocator for dynamic descriptor slots (`1` = taken,
/// `0` = free). Each claimed bit belongs exclusively to its caller until
/// released via [`Self::release_with`].
pub(crate) struct AtomicSlotPool {
    total: u32,
    bits: Box<[AtomicU64]>,
    kept_mask: Box<[AtomicU64]>,
    cursor: CachePaddedCursor,
    free: AtomicU32,
    peak: AtomicU32,
}

#[inline]
fn low_bits(len: u32) -> u64 {
    if len == 64 { u64::MAX } else { (1u64 << len) - 1 }
}

/// Bitmask for a non-empty `[start, end)` interval within 64-bit word `w`.
#[inline]
fn word_mask(w: usize, start: u32, end: u32) -> u64 {
    let base = w as u32 * 64;
    let first = start.saturating_sub(base);
    let last = (end - base).min(64);
    low_bits(last) & !low_bits(first)
}

impl AtomicSlotPool {
    pub(crate) fn new(total: u32, fixed: u32) -> Self {
        let words = total.div_ceil(64) as usize;
        let padding = if total.is_multiple_of(64) {
            0
        } else {
            !low_bits(total % 64)
        };
        let fixed = fixed.min(total);
        let pool = Self {
            total,
            bits: (0..words)
                .map(|w| AtomicU64::new(if w + 1 == words { padding } else { 0 }))
                .collect(),
            kept_mask: (0..words).map(|_| AtomicU64::new(0)).collect(),
            cursor: CachePaddedCursor(AtomicU32::new(0)),
            free: AtomicU32::new(total),
            peak: AtomicU32::new(fixed),
        };
        if fixed != 0 {
            assert_eq!(pool.alloc(fixed), Some(0));
        }
        pool
    }

    pub(crate) fn free(&self) -> u32 {
        let free = self.free.load(Relaxed);
        if free <= self.total { free } else { 0 }
    }

    /// Updates the high-water peak and returns `Some(used)` if a new peak was set.
    pub(crate) fn update_peak(&self) -> Option<u32> {
        let used = self.total.saturating_sub(self.free());
        let prev = self.peak.fetch_max(used, Relaxed);
        (used > prev).then_some(used)
    }

    pub(crate) fn alloc(&self, n: u32) -> Option<u32> {
        if n == 0 || n > self.total {
            return None;
        }
        let words = self.bits.len();
        let cursor = self.cursor.0.load(Relaxed) as usize % words;
        for offset in 0..words {
            let w = (cursor + offset) % words;
            let word = &self.bits[w];
            let mut bits = word.load(Relaxed);
            match n {
                1 => {
                    while bits != u64::MAX {
                        let bit = (!bits).trailing_zeros();
                        let mask = 1u64 << bit;
                        let prev = word.fetch_or(mask, Acquire);
                        bits = prev | mask;
                        if prev & mask == 0 {
                            self.claimed(n, w, bits == u64::MAX);
                            return Some(w as u32 * 64 + bit);
                        }
                    }
                }
                64 => {
                    if bits == 0
                        && word
                            .compare_exchange(0, u64::MAX, Acquire, Relaxed)
                            .is_ok()
                    {
                        self.claimed(n, w, true);
                        return Some(w as u32 * 64);
                    }
                }
                _ if n < 64 => {
                    while let Some(bit) = zero_run(bits, n) {
                        let claimed = bits | (low_bits(n) << bit);
                        match word.compare_exchange_weak(bits, claimed, Acquire, Relaxed) {
                            Ok(_) => {
                                self.claimed(n, w, claimed == u64::MAX);
                                return Some(w as u32 * 64 + bit);
                            }
                            Err(current) => bits = current,
                        }
                    }
                }
                _ => break,
            }
        }
        if n == 1 {
            return None;
        }

        // Fallback across word boundaries.
        let mut from = 0;
        while let Some(start) = self.find_run(from, n) {
            if self.claim_run(start, n) {
                let last = ((start + n - 1) / 64) as usize;
                self.claimed(n, last, self.bits[last].load(Relaxed) == u64::MAX);
                return Some(start);
            }
            from = start + 1;
        }
        None
    }

    fn claimed(&self, n: u32, word: usize, full: bool) {
        self.free.fetch_sub(n, Relaxed);
        if !full && word.abs_diff(self.cursor.0.load(Relaxed) as usize) >= FAR_WORDS {
            self.cursor.0.store(word as u32, Relaxed);
        }
        if full {
            self.cursor
                .0
                .store(((word + 1) % self.bits.len()) as u32, Relaxed);
        }
    }

    fn claim_run(&self, start: u32, n: u32) -> bool {
        let end = start + n;
        let (first, last) = ((start / 64) as usize, ((end - 1) / 64) as usize);
        for w in first..=last {
            let mask = word_mask(w, start, end);
            let word = &self.bits[w];
            let mut old = word.load(Relaxed);
            loop {
                if old & mask != 0 {
                    for claimed in first..w {
                        self.bits[claimed]
                            .fetch_and(!word_mask(claimed, start, end), Release);
                    }
                    return false;
                }
                match word.compare_exchange_weak(old, old | mask, Acquire, Relaxed) {
                    Ok(_) => break,
                    Err(now) => old = now,
                }
            }
        }
        true
    }

    fn find_run(&self, mut at: u32, n: u32) -> Option<u32> {
        let mut len = 0;
        while at < self.total {
            let offset = at % 64;
            let bits = self.bits[(at / 64) as usize].load(Relaxed) >> offset;
            if bits & 1 != 0 {
                at += bits.trailing_ones().min(self.total - at);
                len = 0;
            } else {
                let clear = bits.trailing_zeros().min(64 - offset);
                let start = at - len;
                len += clear;
                if len >= n {
                    return Some(start);
                }
                at += clear;
            }
        }
        None
    }

    #[inline]
    pub(crate) fn mark_kept(&self, rel_slot: u32) {
        if rel_slot < self.total {
            self.kept_mask[(rel_slot / 64) as usize]
                .fetch_or(1u64 << (rel_slot % 64), Release);
        }
    }

    #[inline]
    pub(crate) fn clear_kept(&self, rel_slot: u32) {
        if rel_slot < self.total {
            self.kept_mask[(rel_slot / 64) as usize]
                .fetch_and(!(1u64 << (rel_slot % 64)), Release);
        }
    }

    /// Releases `[at, at + n)` from an owned allocation. `on_taken_kept` runs
    /// before the bit is cleared so no concurrent claimant can observe stale
    /// kept resources.
    pub(crate) fn release_with(
        &self,
        at: u32,
        n: u32,
        mut on_taken_kept: impl FnMut(u32),
    ) -> u32 {
        let end = at.saturating_add(n).min(self.total);
        if at >= end {
            return 0;
        }
        let first = (at / 64) as usize;
        let mut freed = 0;
        for w in first..=((end - 1) / 64) as usize {
            let taken = self.bits[w].load(Acquire) & word_mask(w, at, end);
            if taken == 0 {
                continue;
            }
            let kept = self.kept_mask[w].load(Acquire) & taken;
            let mut pending = kept;
            while pending != 0 {
                let bit = pending.trailing_zeros();
                on_taken_kept(w as u32 * 64 + bit);
                pending &= pending - 1;
            }
            if kept != 0 {
                self.kept_mask[w].fetch_and(!kept, Release);
            }
            let prev = self.bits[w].fetch_and(!taken, Release);
            freed += (prev & taken).count_ones();
        }
        if freed != 0 && self.free.fetch_add(freed, Relaxed) == 0 {
            self.cursor.0.store(first as u32, Relaxed);
        }
        freed
    }
}

fn zero_run(mut bits: u64, n: u32) -> Option<u32> {
    let mut offset = 0;
    while offset <= 64 - n {
        let clear = bits.trailing_zeros().min(64 - offset);
        if clear >= n {
            return Some(offset);
        }
        bits >>= clear;
        let taken = bits.trailing_ones();
        offset += clear + taken;
        if taken == 64 {
            break;
        }
        bits >>= taken;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering::AcqRel},
    };

    #[test]
    fn atomic_slot_pool_8thread_no_duplicates_and_exact_reclaim() {
        let total = 2048 + 13;
        let pool = AtomicSlotPool::new(total, 1);
        let live: Vec<_> = (0..total).map(|_| AtomicBool::new(false)).collect();
        let barrier = Barrier::new(8);
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let (pool, live, barrier) = (&pool, &live, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for turn in 0..512 {
                        let n = [1, 16, 64, 128][(turn + worker) % 4];
                        let at = (0..1000)
                            .find_map(|_| {
                                let found = pool.alloc(n);
                                if found.is_none() {
                                    std::thread::yield_now();
                                }
                                found
                            })
                            .expect("room for all eight owners");
                        assert!(at >= 1 && at + n <= total);
                        let mark = |slot: u32| (slot as usize + worker + turn).is_multiple_of(3);
                        for slot in at..at + n {
                            assert!(!live[slot as usize].swap(true, AcqRel), "overlap at {slot}");
                            if mark(slot) {
                                pool.mark_kept(slot);
                            }
                        }
                        let mut next = (at..at + n).filter(|&slot| mark(slot));
                        for slot in at..at + n {
                            assert!(live[slot as usize].swap(false, AcqRel));
                        }
                        let freed = pool.release_with(at, n, |slot| {
                            assert_eq!(next.next(), Some(slot));
                        });
                        assert_eq!(freed, n);
                        assert_eq!(next.next(), None);
                    }
                });
            }
        });
        assert!(live.iter().all(|slot| !slot.load(Relaxed)));
        assert_eq!(pool.free(), total - 1);
    }
}
