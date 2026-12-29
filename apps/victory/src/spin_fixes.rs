//! Hot-path spin, MPMC job queue pop, and lock-free `g_frameheap` allocator fixes
//! for retail `1.0.2.1`.
//!
//! 1. **`sysCriticalSectionToken::Lock` spin phase (`+0x4B8A..+0x4BAB`)**:
//!    the retail spin loop executes a blind `lock cmpxchg` every iteration (taking the
//!    cache line exclusive on every spinning core) around an out-of-line `pause; ret`
//!    leaf. Replacing only the spin phase (leaving the `+0x4B40` prologue untouched so
//!    `range_allocator` and mods still recognise it) with a test-and-test-and-set stub
//!    keeps spinning cores in Shared state, pauses inline, and caps spins at
//!    [`CRITICAL_SPIN_CAP`] before entering the title's own slow wait (`+0x4BAB`).
//! 2. **2048-slot MPMC job queue pop (`+0x4D9_DA60`, 80 B)**:
//!    verified by BLAKE3 + entry anchor; patches the two retry tails in place to emit
//!    `pause` on both lost CAS and unpublished slot retries.
//! 3. **`g_frameheap` bump allocator (`+0x3_1E30`)**:
//!    replaces the title's double-`div` GCD/alignment loops with fast power-of-two /
//!    `0x30` LCM arithmetic and a per-thread 8 KiB piece cache for small (`<= 1024` B)
//!    allocations. The piece-cache epoch advances on `frameheap_flip` (`+0x267_84B0`)
//!    via [`on_frameheap_flip`], invoked from `heap_events`'s existing `FLIP` detour
//!    (falling back to a standalone `+0x267_84B0` detour only when `heap_events` did
//!    not hook `FLIP`).
//!
//! Controlled by `VICTORY_SPIN_FIXES` (default ON; set `0` to disable).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::patch_util::{
    absolute_jump, env_enabled_by_default, holds, is_retail_1021, jump_near_stub_blake3,
    matches_blake3, within,
};

/// Maximum spin iterations before falling through to the title's slow wait (`+0x4BAB`).
/// Calibrated to `1024` on AMD Zen 4/5 (~65-cycle `PAUSE`) and `512` on Intel
/// 12th-gen+ hybrid cores (~140-cycle `PAUSE`); `VICTORY_TTAS_SPIN_CAP` overrides
/// within `0..=16384`.
pub const CRITICAL_SPIN_CAP: u32 = 1024;
const CRITICAL_SPIN_CAP_INTEL: u32 = 512;

fn is_intel_cpu() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let r = core::arch::x86_64::__cpuid(0);
        // "GenuineIntel": ebx="Genu", edx="ineI", ecx="ntel"
        r.ebx == 0x756e_6547 && r.edx == 0x4965_6e69 && r.ecx == 0x6c65_746e
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

fn critical_spin_cap() -> u32 {
    if let Ok(raw) = std::env::var("VICTORY_TTAS_SPIN_CAP")
        && let Ok(v) = raw.trim().parse::<u32>()
        && v <= 16_384
    {
        return v;
    }
    if is_intel_cpu() {
        CRITICAL_SPIN_CAP_INTEL
    } else {
        CRITICAL_SPIN_CAP
    }
}

/// Owner word representing an unlocked critical section.
const CS_FREE: u64 = 0xFFFF_FFFF_0000_0000;

/// Spin phase inside `sysCriticalSectionToken::Lock` (`+0x4B8A..+0x4BAB`, 33 bytes).
const CRITICAL_SPIN_AT: usize = 0x4B8A;
const CRITICAL_SPIN_LEN: usize = 33;
const CRITICAL_SPIN_BLAKE3: &str =
    "be8899caf11171a7d6066af044b29fc1300dc5cae908186c66601b06cfcf8baa";

/// Continuations after the spin phase: slow path and lock-acquired count store.
const CRITICAL_SLOW: usize = 0x4BAB;
const CRITICAL_ACQUIRED: usize = 0x4BDF;
const CRITICAL_SLOW_HEAD: [u8; 13] = [
    0x49, 0xBE, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x4C, 0x39, 0xF3,
];
const CRITICAL_ACQUIRED_CODE: [u8; 7] = [0xC7, 0x46, 0x10, 0x01, 0x00, 0x00, 0x00];

/// Builds the TTAS spin stub: `rsi` = lock, `r15` = desired owner word, `ebp` = spin count;
/// `r14` and `rax` are scratch.
fn critical_spin_stub(base: usize) -> Vec<u8> {
    let mut code = vec![0x85, 0xED, 0x74, 0x00]; // test ebp, ebp; jz exhausted
    let to_exhausted = code.len() - 1;
    code.push(0xB8); // mov eax, CAP
    code.extend(critical_spin_cap().to_le_bytes());
    code.extend([0x39, 0xC5, 0x0F, 0x47, 0xE8]); // cmp ebp, eax; cmova ebp, eax
    code.extend([0x49, 0xBE]); // movabs r14, CS_FREE
    code.extend(CS_FREE.to_le_bytes());
    let spin = code.len();
    code.extend([0x48, 0x8B, 0x06]); // mov rax, [rsi]
    code.extend([0x4C, 0x39, 0xF0, 0x75, 0x07]); // cmp rax, r14; jne check_retry
    code.extend([0xF0, 0x4C, 0x0F, 0xB1, 0x3E]); // lock cmpxchg [rsi], r15
    code.extend([0x74, 0x00]); // je acquired
    let to_acquired = code.len() - 1;
    // check_retry: skip redundant trailing pause once ebp reaches 0
    code.extend([0xFF, 0xCD, 0x74, 0x00]); // dec ebp; jz exhausted
    let to_exhausted_loop = code.len() - 1;
    code.extend([0xF3, 0x90, 0xEB]); // pause; jmp spin
    code.push((spin as isize - (code.len() + 1) as isize) as i8 as u8);
    let exhausted = code.len();
    code.extend(absolute_jump(base + CRITICAL_SLOW));
    let acquired = code.len();
    code.extend(absolute_jump(base + CRITICAL_ACQUIRED));
    code[to_exhausted] = (exhausted - (to_exhausted + 1)) as u8;
    code[to_exhausted_loop] = (exhausted - (to_exhausted_loop + 1)) as u8;
    code[to_acquired] = (acquired - (to_acquired + 1)) as u8;
    code
}

/// 2048-slot MPMC job queue pop (`+0x4D9_DA60`, 80 bytes including `int3` padding up to `+0x4D9_DAB0`).
const MPMC_POP_AT: usize = 0x4D9_DA60;
const MPMC_POP_LEN: usize = 80;
const MPMC_POP_BLAKE3: &str =
    "6cb0cfb4cb9736094d7af13488ec30da722a32dd8701853c048fd38ed69044f0";
const MPMC_POP_HEAD: [u8; 6] = [0x8B, 0x41, 0x04, 0x41, 0x89, 0xC0];

/// Patch window 1 inside `+0x4D9_DA60`: redirect lost-CAS `jne` to the new `pause; jmp retry` tail.
const MPMC_LOST_OFF: usize = 38;
const MPMC_LOST_OLD: [u8; 2] = [0x75, 0xDB];
const MPMC_LOST_NEW: [u8; 2] = [0x75, 0x1A];

/// Patch window 2 inside `+0x4D9_DA60` (`+60..+73`, 13 bytes):
/// `js empty; pause; jmp reload; pause; jmp retry; xor eax, eax; ret`.
const MPMC_TAIL_OFF: usize = 60;
const MPMC_TAIL_OLD: [u8; 13] = [
    0x79, 0xC2, 0x31, 0xC0, 0xC3, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC, 0xCC,
];
const MPMC_TAIL_NEW: [u8; 13] = [
    0x78, 0x08, // js empty
    0xF3, 0x90, // pause
    0xEB, 0xBE, // jmp reload (+0)
    0xF3, 0x90, // pause
    0xEB, 0xBD, // jmp retry (+3)
    0x31, 0xC0, // xor eax, eax
    0xC3, // ret
];

const FRAMEHEAP_AT: usize = 0x3_1E30;
/// `push r15..rbx; sub rsp, 0x38`.
const FRAMEHEAP_ENTRY: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x38,
];
/// Five RIP-relative `lea` instructions inside `+0x3_1E30` addressing the alignment table,
/// per-heap bias, base, buffers (stride `0x18`), and state words.
const FRAMEHEAP_LEAS: [(usize, [u8; 7], usize); 5] = [
    (0x3_1E45, [0x48, 0x8D, 0x15, 0x74, 0x67, 0x1D, 0x06], 0x620_85C0),
    (0x3_1EB2, [0x48, 0x8D, 0x0D, 0xE7, 0xC3, 0x77, 0x07], 0x77A_E2A0),
    (0x3_1EB9, [0x48, 0x8D, 0x35, 0x50, 0xC4, 0x77, 0x07], 0x77A_E310),
    (0x3_1ECE, [0x48, 0x8D, 0x0D, 0xFB, 0xC2, 0x77, 0x07], 0x77A_E1D0),
    (0x3_1EE0, [0x48, 0x8D, 0x05, 0x59, 0xC4, 0x77, 0x07], 0x77A_E340),
];
const FRAMEHEAP_BUFFER_STRIDE: usize = 0x18;
const FRAMEHEAP_TURN_AT: usize = 0x267_84B0;
const FRAMEHEAP_TURN: [u8; 7] = [0x0F, 0xB6, 0x05, 0x4D, 0x5E, 0x13, 0x05];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Placed,
    Differs,
    Failed(&'static str),
}

/// Decodes the target RVA of a 7-byte RIP-relative `lea`.
fn lea_target(at: usize, lea: &[u8; 7]) -> usize {
    let displacement = i32::from_le_bytes([lea[3], lea[4], lea[5], lea[6]]);
    (at + lea.len()).wrapping_add_signed(displacement as isize)
}

/// Advances the thread-local `g_frameheap` piece-cache epoch after `frameheap_flip` finishes.
/// Called from `heap_events::flipping` (or our standalone fallback detour when `heap_events`
/// did not hook `FLIP`).
#[inline]
pub(crate) fn on_frameheap_flip() {
    frameheap::advance_epoch();
}

/// Installs the three hot-path spin & allocator fixes on the verified retail `1.0.2.1` image.
/// Call AFTER `heap_events::heap_events` so `flip_already_hooked` avoids placing a duplicate
/// detour on `+0x267_84B0`.
///
/// # Safety
/// `base..base + size` must be the mapped retail image for `hash`, stay mapped for the process
/// lifetime, and no title thread may be executing yet.
pub unsafe fn install(hash: &str, base: usize, size: usize, flip_already_hooked: bool) {
    if !env_enabled_by_default("VICTORY_SPIN_FIXES") {
        tracing::info!("spin fixes: disabled by VICTORY_SPIN_FIXES=0");
        return;
    }
    if !is_retail_1021(hash) {
        tracing::debug!("spin fixes: unavailable for this build");
        return;
    }
    // SAFETY: forwarded from caller; each helper checks bounds and exact bytes/hashes.
    let done = unsafe {
        [
            ("critical section spin", critical_lock(base, size)),
            ("MPMC job pop", mpmc_pop(base, size)),
            ("frame heap bump", frameheap::install(base, size, flip_already_hooked)),
        ]
    };
    for (what, outcome) in done {
        match outcome {
            Outcome::Placed => tracing::info!("spin fixes: {what} placed"),
            other => tracing::warn!(?other, "spin fixes: {what} left as it is"),
        }
    }
}

/// # Safety
/// As [`install`].
unsafe fn critical_lock(base: usize, size: usize) -> Outcome {
    // SAFETY: bounds checked by helpers against caller's mapped image.
    let ours = unsafe {
        matches_blake3(base, size, CRITICAL_SPIN_AT, CRITICAL_SPIN_LEN, CRITICAL_SPIN_BLAKE3)
            && holds(base, size, CRITICAL_SLOW, &CRITICAL_SLOW_HEAD)
            && holds(base, size, CRITICAL_ACQUIRED, &CRITICAL_ACQUIRED_CODE)
    };
    if !ours {
        return Outcome::Differs;
    }
    // SAFETY: whole instructions verified by BLAKE3; stub preserves all registers required by
    // `+0x4BAB` and `+0x4BDF` and leaves only via absolute jumps to those two continuations.
    match unsafe {
        jump_near_stub_blake3(
            base + CRITICAL_SPIN_AT,
            CRITICAL_SPIN_LEN,
            CRITICAL_SPIN_BLAKE3,
            &critical_spin_stub(base),
        )
    } {
        Ok(()) => Outcome::Placed,
        Err(error) => {
            tracing::warn!(%error, "spin fixes: critical section stub");
            Outcome::Failed("the stub could not be placed")
        }
    }
}

/// # Safety
/// As [`install`].
unsafe fn mpmc_pop(base: usize, size: usize) -> Outcome {
    // SAFETY: bounds checked by helpers against caller's mapped image.
    let ok = unsafe {
        matches_blake3(base, size, MPMC_POP_AT, MPMC_POP_LEN, MPMC_POP_BLAKE3)
            && holds(base, size, MPMC_POP_AT, &MPMC_POP_HEAD)
    };
    if !ok {
        return Outcome::Differs;
    }
    let lost = base + MPMC_POP_AT + MPMC_LOST_OFF;
    let tail = base + MPMC_POP_AT + MPMC_TAIL_OFF;
    // SAFETY: whole 80-byte leaf verified by BLAKE3 above; patch both sub-windows with rollback.
    let done = unsafe {
        victory_loader::patch(lost, &MPMC_LOST_OLD, &MPMC_LOST_NEW).and_then(|()| {
            victory_loader::patch(tail, &MPMC_TAIL_OLD, &MPMC_TAIL_NEW).inspect_err(|_| {
                let _ = victory_loader::patch(lost, &MPMC_LOST_NEW, &MPMC_LOST_OLD);
            })
        })
    };
    match done {
        Ok(()) => Outcome::Placed,
        Err(error) => {
            tracing::warn!(%error, "spin fixes: MPMC job pop patch");
            Outcome::Failed("could not patch MPMC job pop")
        }
    }
}

mod frameheap {
    use super::*;

    #[repr(align(64))]
    struct AlignedEpoch(AtomicU64);

    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
    /// Absolute addresses resolved from `FRAMEHEAP_LEAS`: alignments, bias, base, buffers, states.
    static TABLES: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
    static STANDALONE_TURN: AtomicUsize = AtomicUsize::new(0);
    /// Kept on its own cache line so frame flips never invalidate `TABLES` on worker cores;
    /// 64-bit monotonic counter updated atomically via `fetch_add` (zero lost flips or ABA).
    static EPOCH: AlignedEpoch = AlignedEpoch(AtomicU64::new(0));

    type Alloc = extern "system" fn(u64, u64, u64, u64, u64) -> u64;

    pub(super) const PIECE: u32 = 8 * 1024;
    pub(super) const SMALL: u32 = 1024;

    #[derive(Clone, Copy)]
    struct Span {
        start: u32,
        end: u32,
    }

    #[repr(align(64))]
    struct ThreadPieces {
        epoch: u64,
        /// Compacted slots for heaps `[0, 4, 5]` x `[forward, reverse]`:
        /// 8 + 3 * 2 * 8 = 56 bytes (fits inside one 64-byte cache line).
        slots: [[Span; 2]; 3],
    }

    #[inline(always)]
    fn piece_slot(heap: usize) -> Option<usize> {
        match heap {
            0 => Some(0),
            4 => Some(1),
            5 => Some(2),
            _ => None,
        }
    }

    #[inline(always)]
    fn take_span(
        span: &mut Span,
        size: u32,
        reverse: bool,
        delta: u64,
        align: u64,
    ) -> Option<u32> {
        if reverse {
            let top = span.end.checked_sub(size)? & 0xFFFF_FF80;
            let placed = u32::try_from(align_down(u64::from(top), delta, align)).ok()?;
            if placed > top || placed < span.start {
                return None;
            }
            span.end = placed;
            Some(placed)
        } else {
            let placed = u32::try_from(align_up(u64::from(span.start), delta, align)).ok()?;
            let end = placed.checked_add(size)?;
            if placed < span.start || end > span.end {
                return None;
            }
            span.start = end;
            Some(placed)
        }
    }

    #[cfg(test)]
    #[derive(Clone, Copy)]
    pub(super) struct Piece {
        #[allow(dead_code)]
        pub(super) epoch: u64,
        pub(super) start: u32,
        pub(super) end: u32,
    }

    thread_local! {
        static PIECES: std::cell::UnsafeCell<ThreadPieces> = const {
            std::cell::UnsafeCell::new(ThreadPieces {
                epoch: 0,
                slots: [[Span { start: 0, end: 0 }; 2]; 3],
            })
        };
    }

    #[inline]
    pub(super) fn advance_epoch() {
        EPOCH.0.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    impl Piece {
        #[inline(always)]
        pub(super) fn take(
            &mut self,
            size: u32,
            reverse: bool,
            delta: u64,
            align: u64,
        ) -> Option<u32> {
            let mut span = Span { start: self.start, end: self.end };
            let placed = take_span(&mut span, size, reverse, delta, align)?;
            self.start = span.start;
            self.end = span.end;
            Some(placed)
        }
    }

    /// Heaps `1..=3` are `FrameHeapGlobals::written_back`: `heap_events::flip_ranges`
    /// compares the write-back job's high-water mark against `g_frameheap_state[heap]`.
    /// Pre-reserving an 8 KiB thread-local piece on those heaps advances `state` ahead
    /// of CPU writes, causing `flip_ranges` to miss post-writeback small allocations.
    /// Bypass the piece cache on heaps `1..=3` (they still use fast binary-GCD/LCM CAS
    /// `bump()`).
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline(always)]
    pub(super) fn uses_piece_cache(heap: usize) -> bool {
        piece_slot(heap).is_some()
    }

    #[inline(always)]
    pub(super) fn small(
        state: &AtomicU64,
        heap: usize,
        size: u32,
        reverse: bool,
        delta: u64,
        align: u64,
    ) -> Option<u32> {
        let idx = piece_slot(heap)?;
        if size == 0 || size > SMALL || align > u64::from(SMALL) {
            return None;
        }
        let epoch = EPOCH.0.load(Ordering::Acquire);
        if epoch == 0 {
            return None;
        }
        const KEEP_REMAINING: u32 = PIECE / 2;
        PIECES.try_with(|cell| {
            // SAFETY: `PIECES` is thread-local and `small()` is non-reentrant
            // (`take_span` and `bump` never re-enter `PIECES`).
            let cache = unsafe { &mut *cell.get() };
            if cache.epoch != epoch {
                cache.epoch = epoch;
                cache.slots = [[Span { start: 0, end: 0 }; 2]; 3];
            }
            let slot = &mut cache.slots[idx][usize::from(reverse)];
            if let Some(placed) = take_span(slot, size, reverse, delta, align) {
                return Some(placed);
            }
            // Preserve a piece that still holds at least half a piece on a
            // strict-alignment miss; roll a fresh piece once remaining drops
            // below `KEEP_REMAINING` so aligned small requests stop bouncing
            // on the shared global CAS cache line.
            if slot.end.saturating_sub(slot.start) >= KEEP_REMAINING {
                return bump(state, size, reverse, delta, align);
            }
            let piece_align = lcm(align, 128)
                .filter(|&a| a <= u64::from(SMALL))
                .unwrap_or_else(|| align.max(128));
            let start = bump(state, PIECE, reverse, delta, piece_align)?;
            *slot = Span {
                start,
                end: start + PIECE,
            };
            take_span(slot, size, reverse, delta, align)
        }).ok().flatten()
    }

    extern "system" fn standalone_turn() -> u64 {
        // SAFETY: `detour` published the relocated `frameheap_flip` entry before installing.
        let original: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(STANDALONE_TURN.load(Ordering::Acquire)) };
        let res = original();
        advance_epoch();
        res
    }

    fn gcd(mut u: u64, mut v: u64) -> u64 {
        if u == 0 || v == 0 {
            return u | v;
        }
        let shift = (u | v).trailing_zeros();
        u >>= u.trailing_zeros();
        loop {
            v >>= v.trailing_zeros();
            if u > v {
                std::mem::swap(&mut u, &mut v);
            }
            v -= u;
            if v == 0 {
                return u << shift;
            }
        }
    }

    /// `table * caller / gcd`, avoiding 64-bit `div` for equal/identity and all
    /// `{2^a, 3 * 2^b}` alignments; `None` when either alignment is zero.
    #[inline(always)]
    pub(super) fn lcm(table: u64, caller: u64) -> Option<u64> {
        if table == 0 || caller == 0 {
            return None;
        }
        // Fast path: both alignments are powers of two (`lcm(2^a, 2^b) == max`).
        if ((table & (table - 1)) | (caller & (caller - 1))) == 0 {
            return Some(table.max(caller));
        }
        if table == caller {
            return Some(table);
        }
        let t_tz = table.trailing_zeros();
        let c_tz = caller.trailing_zeros();
        let t_odd = table >> t_tz;
        let c_odd = caller >> c_tz;
        if matches!(t_odd, 1 | 3) && matches!(c_odd, 1 | 3) {
            let odd = if t_odd == 3 || c_odd == 3 { 3u64 } else { 1u64 };
            let shift = t_tz.max(c_tz);
            return 1u64.checked_shl(shift)?.checked_mul(odd);
        }
        (table / gcd(table, caller)).checked_mul(caller).filter(|&v| v != 0)
    }

    #[inline(always)]
    fn rem(x: u64, align: u64) -> u64 {
        if align.is_power_of_two() {
            return x & (align - 1);
        }
        // Covers `0x30` (48) and every `3 * 2^shift` (`0x60`, `0xC0`, `0x180`, ...)
        // produced by `lcm()`. `3 * 0xAAAA_AAAA_AAAA_AAAB == 2^65 + 1`, so
        // `(u128::from(y) * M) >> 65 == y / 3` exactly for all `y in 0..=u64::MAX`.
        let shift = align.trailing_zeros();
        if shift <= 61 && align == (3u64 << shift) {
            let y = x >> shift;
            let q = ((u128::from(y) * 0xAAAA_AAAA_AAAA_AAABu128) >> 65) as u64;
            let low = x & ((1u64 << shift) - 1);
            return ((y - q * 3) << shift) | low;
        }
        x % align
    }

    /// First offset `>= off` whose address (`delta + off`) is aligned to `align`.
    #[inline(always)]
    pub(super) fn align_up(off: u64, delta: u64, align: u64) -> u64 {
        let r = rem(delta.wrapping_add(off), align);
        if r == 0 {
            off
        } else {
            off.wrapping_add(align - r)
        }
    }

    /// Last offset `<= off` whose address (`delta + off`) is aligned to `align`.
    #[inline(always)]
    pub(super) fn align_down(off: u64, delta: u64, align: u64) -> u64 {
        off.wrapping_sub(rem(delta.wrapping_add(off), align))
    }

    /// Lock-free CAS bump of the heap's packed `(fwd, rev)` state word.
    pub(super) fn bump(
        state: &AtomicU64,
        size: u32,
        reverse: bool,
        delta: u64,
        align: u64,
    ) -> Option<u32> {
        const MAX_OFFSET: u32 = i32::MAX as u32;
        if size > MAX_OFFSET || align == 0 || align > u64::from(MAX_OFFSET) {
            return None;
        }
        let pow2_mask = align.is_power_of_two().then_some(align - 1);
        let align_rem = |x: u64| match pow2_mask {
            Some(mask) => x & mask,
            None => rem(x, align),
        };
        let mut seen = state.load(Ordering::Relaxed);
        let mut backoff = 0u32;
        loop {
            let fwd = seen as u32;
            let rev = (seen >> 32) as u32;
            if fwd > MAX_OFFSET || rev > MAX_OFFSET || fwd > rev {
                return None;
            }
            let (placed, next) = if reverse {
                let top = rev.checked_sub(size)? & 0xFFFF_FF80;
                let top64 = u64::from(top);
                let aligned = top64.wrapping_sub(align_rem(delta.wrapping_add(top64)));
                if aligned > top64 {
                    return None;
                }
                let placed = u32::try_from(aligned).ok()?;
                if placed < fwd || placed > rev {
                    return None;
                }
                (placed, u64::from(fwd) | (u64::from(placed) << 32))
            } else {
                let fwd64 = u64::from(fwd);
                let r = align_rem(delta.wrapping_add(fwd64));
                let aligned = if r == 0 { fwd64 } else { fwd64.wrapping_add(align - r) };
                if aligned < fwd64 {
                    return None;
                }
                let placed = u32::try_from(aligned).ok()?;
                let end = placed.checked_add(size)?;
                if end > MAX_OFFSET || end > rev {
                    return None;
                }
                (placed, u64::from(end) | (u64::from(rev) << 32))
            };
            match state.compare_exchange_weak(seen, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(placed),
                Err(now) => {
                    if backoff == 0 {
                        std::hint::spin_loop();
                        backoff = 2;
                        seen = now;
                    } else {
                        for _ in 0..backoff {
                            std::hint::spin_loop();
                        }
                        backoff = (backoff << 1).min(64);
                        seen = state.load(Ordering::Relaxed);
                    }
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn original(size: u64, reverse: u64, class: u64, align: u64, heap: u64) -> u64 {
        // SAFETY: `detour` published the relocated entry before the hook could be reached.
        let original: Alloc = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
        original(size, reverse, class, align, heap)
    }

    extern "system" fn alloc(size: u64, reverse: u64, class: u64, align: u64, heap: u64) -> u64 {
        let table = |i: usize| TABLES[i].load(Ordering::Relaxed);
        let (aligns, bias_tbl, bases, buffers, states) =
            (table(0), table(1), table(2), table(3), table(4));
        // SAFETY: the title's alignment table, indexed by the class it passes.
        let table_align = unsafe { *((aligns + (class as u32 as usize) * 8) as *const u64) };
        let Some(lcm) = lcm(table_align, align) else {
            return original(size, reverse, class, align, heap);
        };
        let heap_at = heap as u32 as usize;
        // SAFETY: the title's per-heap arrays, indexed by the heap it passes, verified by the
        // five RIP-relative LEAs at install time.
        let (delta, heap_base, state) = unsafe {
            let bias = u64::from(*((bias_tbl + heap_at * 4) as *const u32));
            let heap_base = *((bases + heap_at * 8) as *const u64);
            let buffer = *((buffers + heap_at * FRAMEHEAP_BUFFER_STRIDE) as *const u64);
            let state = AtomicU64::from_ptr((states + heap_at * 8) as *mut u64);
            (bias.wrapping_add(heap_base).wrapping_sub(buffer), heap_base, state)
        };
        let Some(size32) = u32::try_from(size).ok().filter(|&s| s <= i32::MAX as u32) else {
            return original(size, reverse, class, align, heap);
        };
        let reverse_end = reverse as u8 != 0;
        if let Some(offset) = small(state, heap_at, size32, reverse_end, delta, lcm) {
            return u64::from(offset).wrapping_add(heap_base);
        }
        match bump(state, size32, reverse_end, delta, lcm) {
            Some(offset) => u64::from(offset).wrapping_add(heap_base),
            None => original(size, reverse, class, align, heap),
        }
    }

    /// # Safety
    /// As [`super::install`].
    pub(super) unsafe fn install(base: usize, size: usize, flip_already_hooked: bool) -> Outcome {
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        let ours = unsafe {
            holds(base, size, FRAMEHEAP_AT, &FRAMEHEAP_ENTRY)
                && FRAMEHEAP_LEAS.iter().all(|(at, lea, _)| holds(base, size, *at, lea))
        };
        if !ours || FRAMEHEAP_LEAS.iter().any(|&(at, lea, to)| lea_target(at, &lea) != to) {
            return Outcome::Differs;
        }
        for (table, &(_, _, rva)) in TABLES.iter().zip(&FRAMEHEAP_LEAS) {
            table.store(base + rva, Ordering::Relaxed);
        }
        // SAFETY: verified 16-byte position-independent prologue; `alloc` matches the title's
        // five-argument Win64 ABI; no title thread runs yet.
        match unsafe {
            victory_loader::detour(
                base + FRAMEHEAP_AT,
                &FRAMEHEAP_ENTRY,
                &[],
                alloc as *const () as usize,
                &ORIGINAL,
            )
        } {
            Ok(()) => {
                if !flip_already_hooked {
                    if !within(size, FRAMEHEAP_TURN_AT, FRAMEHEAP_TURN.len()) {
                        tracing::warn!(
                            "spin fixes: frameheap_flip outside image; allocations stay shared"
                        );
                    } else {
                        // SAFETY: standalone fallback when `heap_events` did not hook `FLIP`.
                        let turned = unsafe {
                            victory_loader::detour(
                                base + FRAMEHEAP_TURN_AT,
                                &FRAMEHEAP_TURN,
                                &[3],
                                standalone_turn as *const () as usize,
                                &STANDALONE_TURN,
                            )
                        };
                        if let Err(error) = turned {
                            tracing::warn!(
                                %error,
                                "spin fixes: standalone frameheap_flip detour failed; allocations stay shared"
                            );
                        }
                    }
                }
                Outcome::Placed
            }
            Err(error) => {
                tracing::warn!(%error, "spin fixes: frame heap detour");
                Outcome::Failed("the detour could not be placed")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::frameheap::{Piece, align_down, align_up, bump, lcm};
    use super::*;

    #[test]
    fn fast_lcm_matches_exact_arithmetic_for_powers_of_two_and_0x30() {
        assert_eq!(lcm(0, 16), None);
        assert_eq!(lcm(16, 0), None);
        for &a in &[1u64, 4, 16, 32, 64, 128, 256, 0x30, 48, 96, 12] {
            for &b in &[1u64, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 3, 48] {
                let got = lcm(a, b).unwrap();
                // Compute naive LCM in u128 to cross-check.
                let mut x = a as u128;
                let mut y = b as u128;
                while y != 0 {
                    let t = x % y;
                    x = y;
                    y = t;
                }
                let want = ((a as u128 * b as u128) / x) as u64;
                assert_eq!(got, want, "lcm({a}, {b})");
            }
        }
    }

    #[test]
    fn align_up_and_down_respect_delta_and_non_power_of_two_alignments() {
        for &delta in &[0u64, 16, 48, 0x1234] {
            for &align in &[16u64, 48, 128, 256] {
                for off in (0..512u64).step_by(7) {
                    let up = align_up(off, delta, align);
                    assert!(up >= off);
                    assert_eq!((delta + up) % align, 0);
                    assert!(up - off < align);

                    let down = align_down(off, delta, align);
                    if down <= off {
                        assert_eq!((delta + down) % align, 0);
                        assert!(off - down < align);
                    } else {
                        // Wrapped past zero: no non-negative aligned offset exists <= `off`
                        // (`bump` and `Piece::take` reject `down > top`).
                        assert!((delta + off) % align > off);
                    }
                }
            }
        }
    }

    #[test]
    fn frameheap_piece_cache_and_bump_allocate_disjoint_aligned_ranges() {
        let state = AtomicU64::new(0x0010_0000u64 << 32);
        // Forward 8 KiB piece from shared bump state.
        let p_start = bump(&state, 8192, false, 0, 128).unwrap();
        assert_eq!(p_start, 0);
        assert_eq!(state.load(Ordering::Relaxed) as u32, 8192);

        let mut piece = Piece { epoch: 1, start: p_start, end: p_start + 8192 };
        let a = piece.take(64, false, 0, 16).unwrap();
        let b = piece.take(96, false, 0, 48).unwrap();
        assert_eq!(a, 0);
        assert_eq!(b, 96);
        assert_eq!(b % 48, 0);
        assert_eq!(piece.start, 192);

        // Reverse piece from top end.
        let r_start = bump(&state, 8192, true, 0, 128).unwrap();
        assert_eq!(r_start, 0x0010_0000 - 8192);
        let mut rpiece = Piece { epoch: 1, start: r_start, end: r_start + 8192 };
        let r1 = rpiece.take(128, true, 0, 128).unwrap();
        let r2 = rpiece.take(64, true, 0, 48).unwrap();
        assert_eq!(r1, r_start + 8192 - 128);
        assert!(r2 + 64 <= r1);
        assert_eq!(r2 % 48, 0);
    }

    #[test]
    fn frameheap_small_bypasses_writeback_tracked_heaps() {
        frameheap::advance_epoch();
        for heap in 1..=3 {
            assert!(!frameheap::uses_piece_cache(heap));
            let state = AtomicU64::new(0x0010_0000u64 << 32);
            assert_eq!(frameheap::small(&state, heap, 64, false, 0, 16), None);
            assert_eq!(state.load(Ordering::Relaxed), 0x0010_0000u64 << 32);
        }
        for heap in [0usize, 4, 5] {
            assert!(frameheap::uses_piece_cache(heap));
            let state = AtomicU64::new(0x0010_0000u64 << 32);
            assert!(frameheap::small(&state, heap, 64, false, 0, 16).is_some());
        }
    }

    #[test]
    fn frameheap_leas_decode_to_expected_table_rvas() {
        for &(at, lea, expected_target) in &FRAMEHEAP_LEAS {
            assert_eq!(lea_target(at, &lea), expected_target);
        }
    }

    #[test]
    fn critical_spin_stub_branches_land_on_absolute_jumps() {
        let stub = critical_spin_stub(0x1_4000_0000);
        // Must end with two 14-byte absolute jumps (slow, acquired).
        let len = stub.len();
        assert!(len >= 28);
        assert_eq!(&stub[len - 28..len - 22], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(&stub[len - 14..len - 8], &[0xFF, 0x25, 0, 0, 0, 0]);
        // `jz exhausted` at index 3 must point to `len - 28`.
        assert_eq!(4 + usize::from(stub[3]), len - 28);
    }
}
