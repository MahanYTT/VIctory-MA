//! Buffers a list uses for one recording, taken again instead of made anew
//! (`VICTORY_BUFFER_RECYCLE=1`; off by default).
//!
//! While a place streams in, a list's own buffers are made by the thousand:
//! its upload buffers (one per copy, [`super::HostList::upload`]) and the
//! card buffers its copies of title memory pass through
//! (`place.rs`, `between`). Each new one is made resident and waited for
//! until the card has it mapped ([`super::resident`], [`super::mapped`]),
//! and those waits queue in the system while it streams: about 11,000 of
//! each kind in a minute of the opening cutscene, 7.5 s of waiting on the
//! threads that record and submit (ScarlettPort run PW0, 2026-11-27).
//!
//! A buffer made here is kept, a reference of ours beside the list's. Once
//! ours is the only one left (the list was reset: its work on the card is
//! done) and has been for [`REST_MS`], it is handed out again, of the same
//! size class (powers of two from 64 KiB, the host's own granularity, up to
//! [`LARGEST`]). Its bytes are what its last user left: only callers that
//! write all they read take one.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// Whether the recycler is on (`VICTORY_BUFFER_RECYCLE=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BUFFER_RECYCLE").is_some_and(|v| v == "1"))
}

/// Milliseconds a buffer stays unheld before it is handed out again.
const REST_MS: u64 = 100;
/// Bigger buffers are made as before.
const LARGEST: u64 = 16 << 20;
/// Bytes kept of one kind at most under normal headroom (256 MiB).
const MOST_NORMAL: u64 = 256 << 20;
/// Bytes kept of one kind on limited-RAM hosts (128 MiB).
const MOST_LIMITED: u64 = 128 << 20;
/// Bytes kept of one kind under elevated memory/commit pressure (64 MiB).
const MOST_PRESSURED: u64 = 64 << 20;
/// Bytes kept of one kind under elevated pressure on limited-RAM hosts (32 MiB).
const MOST_PRESSURED_LIMITED: u64 = 32 << 20;
/// Unheld this long under normal headroom: let go (15 s).
const IDLE_MS_NORMAL: u64 = 15_000;
/// Unheld this long on limited-RAM hosts: let go (8 s).
const IDLE_MS_LIMITED: u64 = 8_000;
/// Unheld this long under elevated pressure: let go (3 s).
const IDLE_MS_PRESSURED: u64 = 3_000;
/// Unheld this long under elevated pressure on limited-RAM hosts: let go (1.5 s).
const IDLE_MS_PRESSURED_LIMITED: u64 = 1_500;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// [`super::Host::shared_buffer`]: system memory, CPU mapped.
    Shared = 0,
    /// [`super::Host::upload_buffer`].
    Upload = 1,
    /// [`super::Host::uav_buffer`]: the card's memory.
    #[allow(dead_code)]
    Card = 2,
}

struct Kept {
    buffer: ID3D12Resource,
    data: usize,
}

// SAFETY: D3D12 resources are free-threaded; `data` is a mapping's address.
unsafe impl Send for Kept {}

struct Entry<T> {
    item: T,
    class: u64,
    /// When ours was found the only reference (0: held).
    unheld_since: u64,
}

struct PoolCore<T> {
    kept: Vec<Entry<T>>,
    bytes: u64,
}

impl<T> PoolCore<T> {
    const fn new() -> Self {
        Self { kept: Vec::new(), bytes: 0 }
    }

    fn evict_oldest_unheld(&mut self, target_bytes: u64, evicted: &mut Vec<T>) {
        while self.bytes > target_bytes {
            let oldest = self
                .kept
                .iter()
                .enumerate()
                .filter(|(_, e)| e.unheld_since != 0)
                .min_by_key(|(_, e)| e.unheld_since)
                .map(|(idx, _)| idx);
            let Some(idx) = oldest else {
                break;
            };
            let entry = self.kept.swap_remove(idx);
            self.bytes -= entry.class;
            evicted.push(entry.item);
        }
    }

    fn take_with<R>(
        &mut self,
        class: u64,
        now: u64,
        cap: u64,
        idle_ms: u64,
        is_held: impl Fn(&T) -> bool,
        mut on_take: impl FnMut(&T) -> R,
    ) -> (Option<R>, Vec<T>) {
        let mut found = None;
        let mut evicted = Vec::new();
        let mut i = 0;
        while i < self.kept.len() {
            let e = &mut self.kept[i];
            if is_held(&e.item) {
                e.unheld_since = 0;
                i += 1;
                continue;
            }
            if e.unheld_since == 0 {
                e.unheld_since = now;
            }
            if cap == 0 || now.saturating_sub(e.unheld_since) >= idle_ms {
                let entry = self.kept.swap_remove(i);
                self.bytes -= entry.class;
                evicted.push(entry.item);
                continue;
            }
            if found.is_none() && e.class == class && now.saturating_sub(e.unheld_since) >= REST_MS {
                e.unheld_since = 0;
                found = Some(on_take(&e.item));
            }
            i += 1;
        }
        // Progressively evict oldest unheld buffers when pool bytes exceed the current cap.
        if self.bytes > cap {
            self.evict_oldest_unheld(cap, &mut evicted);
        }
        (found, evicted)
    }

    fn keep_with(
        &mut self,
        class: u64,
        item: T,
        now: u64,
        cap: u64,
        idle_ms: u64,
        is_held: impl Fn(&T) -> bool,
    ) -> (bool, Vec<T>) {
        let mut evicted = Vec::new();
        let mut i = 0;
        while i < self.kept.len() {
            let e = &mut self.kept[i];
            if is_held(&e.item) {
                e.unheld_since = 0;
                i += 1;
                continue;
            }
            if e.unheld_since == 0 {
                e.unheld_since = now;
            }
            if cap == 0 || now.saturating_sub(e.unheld_since) >= idle_ms {
                let entry = self.kept.swap_remove(i);
                self.bytes -= entry.class;
                evicted.push(entry.item);
                continue;
            }
            i += 1;
        }
        if cap == 0 || class > cap {
            return (false, evicted);
        }
        let target = cap - class;
        if self.bytes > target {
            self.evict_oldest_unheld(target, &mut evicted);
        }
        if self.bytes.saturating_add(class) > cap {
            return (false, evicted);
        }
        self.bytes += class;
        self.kept.push(Entry { item, class, unheld_since: 0 });
        (true, evicted)
    }
}

fn override_cap_mib() -> Option<u64> {
    static CAP: OnceLock<Option<u64>> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_BUFFER_RECYCLE_CAP_MIB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

/// Returns `(cap_bytes, idle_ms)` tightened under memory/commit pressure.
fn policy(override_mib: Option<u64>, pressured: bool, critical: bool, limited_ram: bool) -> (u64, u64) {
    if critical {
        return (0, 0);
    }
    let idle = match (pressured, limited_ram) {
        (true, true) => IDLE_MS_PRESSURED_LIMITED,
        (true, false) => IDLE_MS_PRESSURED,
        (false, true) => IDLE_MS_LIMITED,
        (false, false) => IDLE_MS_NORMAL,
    };
    let cap = if let Some(mib) = override_mib {
        let base = mib.saturating_mul(1 << 20);
        if pressured { base / 4 } else { base }
    } else {
        match (pressured, limited_ram) {
            (true, true) => MOST_PRESSURED_LIMITED,
            (true, false) => MOST_PRESSURED,
            (false, true) => MOST_LIMITED,
            (false, false) => MOST_NORMAL,
        }
    };
    (cap, idle)
}

fn current_policy() -> (u64, u64) {
    let critical = crate::residency::critical_commit();
    let pressured = critical || crate::residency::pressured() || crate::residency::host_room_low();
    let limited = crate::residency::limited_host_ram();
    policy(override_cap_mib(), pressured, critical, limited)
}

static POOLS: [Mutex<PoolCore<Kept>>; 3] = [const { Mutex::new(PoolCore::new()) }; 3];
/// Taken again, made (and kept), made and not kept, let go; per kind.
static COUNTS: [[AtomicU64; 4]; 3] = [const { [const { AtomicU64::new(0) }; 4] }; 3];

/// The size a buffer of `size` bytes is made with, or `None`: not recycled.
pub(crate) fn class(size: u64) -> Option<u64> {
    (size <= LARGEST).then(|| size.max(1 << 16).next_power_of_two())
}

/// A buffer of `class` bytes no one else holds, rested; with its mapping.
pub(crate) fn take(kind: Kind, class: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let now = super::now_ms();
    let (cap, idle_ms) = current_policy();
    let (found, evicted) = POOLS[kind as usize]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take_with(
            class,
            now,
            cap,
            idle_ms,
            |k| super::references(&k.buffer) > 1,
            |k| (k.buffer.clone(), k.data as *mut u8),
        );
    if !evicted.is_empty() {
        COUNTS[kind as usize][3].fetch_add(evicted.len() as u64, Relaxed);
        // Drop D3D12 resources outside the pool lock.
        drop(evicted);
    }
    if found.is_some() {
        let n = COUNTS[kind as usize][0].fetch_add(1, Relaxed) + 1;
        if n.is_power_of_two() && n >= 64 {
            say(kind);
        }
    }
    found
}

/// A buffer just made of `class` bytes: kept, if there is room.
pub(crate) fn keep(kind: Kind, class: u64, buffer: &ID3D12Resource, data: *mut u8) {
    let now = super::now_ms();
    let (cap, idle_ms) = current_policy();
    let (kept, evicted) = POOLS[kind as usize]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keep_with(
            class,
            Kept { buffer: buffer.clone(), data: data as usize },
            now,
            cap,
            idle_ms,
            |k| super::references(&k.buffer) > 1,
        );
    if !evicted.is_empty() {
        COUNTS[kind as usize][3].fetch_add(evicted.len() as u64, Relaxed);
        // Drop D3D12 resources outside the pool lock.
        drop(evicted);
    }
    COUNTS[kind as usize][if kept { 1 } else { 2 }].fetch_add(1, Relaxed);
}

fn say(kind: Kind) {
    let c = &COUNTS[kind as usize];
    let pool = POOLS[kind as usize].lock().unwrap_or_else(|e| e.into_inner());
    tracing::info!(
        kind = ["shared", "upload", "card"][kind as usize],
        again = c[0].load(Relaxed),
        made = c[1].load(Relaxed),
        not_kept = c[2].load(Relaxed),
        let_go = c[3].load(Relaxed),
        kept = pool.kept.len(),
        kept_mb = pool.bytes >> 20,
        "a list's buffers taken again instead of made (VICTORY_BUFFER_RECYCLE=1)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    struct MockBuf {
        id: u32,
        held: AtomicBool,
    }

    impl MockBuf {
        fn new(id: u32, held: bool) -> Self {
            Self { id, held: AtomicBool::new(held) }
        }
    }

    #[test]
    fn sizes_go_to_powers_of_two_from_64_kib() {
        assert_eq!(class(1), Some(1 << 16));
        assert_eq!(class(1 << 16), Some(1 << 16));
        assert_eq!(class((1 << 16) + 1), Some(1 << 17));
        assert_eq!(class(16 << 20), Some(16 << 20));
        assert_eq!(class((16 << 20) + 1), None);
    }

    #[test]
    fn policy_tightens_cap_and_idle_timeout_under_pressure() {
        let (norm_cap, norm_idle) = policy(None, false, false, false);
        let (lim_cap, lim_idle) = policy(None, false, false, true);
        let (pres_cap, pres_idle) = policy(None, true, false, false);
        let (crit_cap, crit_idle) = policy(None, true, true, false);

        assert!(crit_cap == 0 && crit_idle == 0);
        assert!(pres_cap < lim_cap && lim_cap < norm_cap);
        assert!(pres_idle < lim_idle && lim_idle < norm_idle);
        assert_eq!(policy(Some(200), true, false, false).0, 50 << 20);
    }

    #[test]
    fn pool_evicts_oldest_idle_buffers_when_cap_tightens_under_pressure() {
        let mut pool: PoolCore<MockBuf> = PoolCore::new();
        let mib16 = 16 << 20;

        // Keep three 16 MiB buffers (48 MiB total) under a 64 MiB cap.
        for id in 1..=3 {
            let (kept, evicted) = pool.keep_with(mib16, MockBuf::new(id, false), id as u64 * 100, 64 << 20, 15_000, |b| b.held.load(Relaxed));
            assert!(kept);
            assert!(evicted.is_empty());
        }
        assert_eq!(pool.bytes, 48 << 20);

        // Stamp unheld_since at staggered times so buffer 1 is oldest idle, then 2, then 3.
        pool.kept[0].unheld_since = 100;
        pool.kept[1].unheld_since = 200;
        pool.kept[2].unheld_since = 300;

        // Pressure tightens cap to 32 MiB: taking an unmatched class progressively evicts oldest (1).
        let (found, evicted) = pool.take_with(1 << 20, 500, 32 << 20, 3_000, |b| b.held.load(Relaxed), |b| b.id);
        assert_eq!(found, None);
        assert_eq!(evicted.iter().map(|b| b.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(pool.bytes, 32 << 20);

        // Keeping a new 16 MiB buffer under the 32 MiB cap evicts the next oldest idle (2) to make room.
        let (kept, evicted) = pool.keep_with(mib16, MockBuf::new(4, true), 600, 32 << 20, 3_000, |b| b.held.load(Relaxed));
        assert!(kept);
        assert_eq!(evicted.iter().map(|b| b.id).collect::<Vec<_>>(), vec![2]);
        assert_eq!(pool.bytes, 32 << 20);

        // Critical commit (cap = 0) drains remaining unheld buffer (3) while leaving held buffer (4).
        let (found, evicted) = pool.take_with(mib16, 700, 0, 0, |b| b.held.load(Relaxed), |b| b.id);
        assert_eq!(found, None);
        assert_eq!(evicted.iter().map(|b| b.id).collect::<Vec<_>>(), vec![3]);
        assert_eq!(pool.bytes, mib16);
    }
}
