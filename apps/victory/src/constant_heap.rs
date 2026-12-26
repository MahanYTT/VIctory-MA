//! Demand-committed 256 MiB overflow tail for the title's per-instance shader
//! constant heap on retail `1.0.2.1`.
//!
//! The title's lock-free bitmap allocator (`title+0xF9F00`) manages 18 MiB of
//! 16-byte units from which drawable shaders draw their constant buffers. When
//! no free run remains, stock code marks the entire bitmap used, hands out the
//! 16 bytes ahead of the heap without telling callers, and ends in multi-second
//! freezes followed by the trap at `title+0x3E42D40` or a GPU device loss.
//!
//! This module intercepts the two exhaustion paths (`+0xF9FE9` and `+0xFA018`)
//! and serves overflow allocations from a 256 MiB tail appended to the title's
//! graphics-region placeholder reservation at `+0x1E8645F`. The tail is carved
//! and mapped on demand in 4 MiB chunks via the title's own `xmem.dll` imports
//! (`XMemVirtualAlloc`, `XMemAllocatePhysicalPages`, `XMemMapPhysicalPages`),
//! keeping every overflow block within the 32-bit offset buffer over region 3
//! and the two arenas. Frees outside the title's 18 MiB heap are routed at
//! `+0x4FB0330` back to the overflow bitmap.
//!
//! Note on `victory-gpu` `heapfeed`: widening `+0x1E8645F` by `TAIL` also
//! widens the title's graphics-heap placed buffer by 256 MiB. In `victory-gpu`,
//! `regions::in_graphics_heap` (`flags == 0x27`), `titleviews::shown`, and
//! `heapfeed::fill` expect the fed buffer's full range to be covered by mapped
//! graphics-heap views; leaving the tail unmapped at boot can cause `heapfeed`
//! to refuse or drop overflow updates unless `victory-gpu` handles sparse tails.
//!
//! Controlled by `VICTORY_CONSTANT_HEAP_OVERFLOW` (opt-in, default OFF because
//! widening the graphics heap reservation with an uncommitted tail disables
//! `victory-gpu`'s `heapfeed` fast path; set `1` if hitting constant-heap OOM).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use crate::patch_util::{
    absolute_jump, env_asked, holds, is_retail_1021, matches_fnv64, place_near_stub, within,
};

/// Allocator after its second bitmap pass found no free run:
/// `mov r8d, -1; mov r14d, r15d`. `rcx` = output slot, `rdx` = requested units.
const NO_RUN_RVA: usize = 0xFA_018;
const NO_RUN_BYTES: [u8; 9] = [0x41, 0xB8, 0xFF, 0xFF, 0xFF, 0xFF, 0x45, 0x89, 0xFE];

/// Allocator finding every bitmap word zero: `mov r14d, -1; jmp +0x14`.
const ALL_USED_RVA: usize = 0xF9_FE9;
const ALL_USED_BYTES: [u8; 8] = [0x41, 0xBE, 0xFF, 0xFF, 0xFF, 0xFF, 0xEB, 0x14];

/// Rewrites `mov r14d, -1` (6 B) at `ALL_USED_RVA` to `jmp NO_RUN_RVA` (`+0x2D`) + 4 NOPs,
/// leaving the trailing `jmp +0x14` untouched.
const ALL_USED_PATCH: [u8; 6] = [0xEB, 0x2D, 0x90, 0x90, 0x90, 0x90];

/// Allocator exit: `mov [rcx], rax; mov qword [rcx+8], 0`, then pops and `ret`.
const GIVEN_RVA: usize = 0xFA_09A;
const GIVEN_BYTES: [u8; 11] = [
    0x48, 0x89, 0x01, 0x48, 0xC7, 0x41, 0x08, 0x00, 0x00, 0x00, 0x00,
];

/// Free entry: `lea rax, [rdx + r8 - 1]` (`rcx` = block, `rdx` = bytes, `r8` = 16).
const FREE_RVA: usize = 0x4FB_0330;
const FREE_BYTES: [u8; 5] = [0x4A, 0x8D, 0x44, 0x02, 0xFF];

/// Title import thunks for `XMemVirtualAlloc`, `XMemAllocatePhysicalPages`, and
/// `XMemMapPhysicalPages`.
const VIRTUAL_ALLOC_RVA: usize = 0x5F3_FCC0;
const VIRTUAL_ALLOC_BYTES: [u8; 6] = [0xFF, 0x25, 0x92, 0x3D, 0x85, 0x00];
const ALLOCATE_PAGES_RVA: usize = 0x5F3_FCD0;
const ALLOCATE_PAGES_BYTES: [u8; 6] = [0xFF, 0x25, 0x3A, 0x3D, 0x85, 0x00];
const MAP_PAGES_RVA: usize = 0x5F3_FCE0;
const MAP_PAGES_BYTES: [u8; 6] = [0xFF, 0x25, 0x5A, 0x3D, 0x85, 0x00];

/// Graphics-region placeholder reservation setup in `+0x1E86440` (59 bytes,
/// verified by FNV-1a 64-bit hash + leading/trailing anchors so no >32 B
/// retail slice is stored in source).
const RESERVE_RVA: usize = 0x1E8_645F;
const RESERVE_LEN: usize = 59;
const RESERVE_FNV64: u64 = 0x2110_CD58_08A0_F99A;
/// Leading instruction: `lea rsi, [r8 + r9]`.
const RESERVE_HEAD: [u8; 4] = [0x4B, 0x8D, 0x34, 0x08];
/// Trailing instruction: `xor r15d, r15d`.
const RESERVE_TAIL: [u8; 3] = [0x45, 0x31, 0xFF];

/// Address space appended after the last graphics arena for overflow chunks:
/// 256 MiB (~14x the stock 18 MiB constant heap). Remains under 4 GiB with the
/// title's graphics regions so 32-bit offsets from `CARD_BASE` stay valid.
const TAIL: usize = 256 << 20;

/// Title allocator globals (RVAs): heap `(base, size)`, bitmap pointer, bitmap
/// length in 32-bit words, total 16-byte units, and initialized flag byte.
const HEAP_RVA: usize = 0x760_E158;
const BITMAP_RVA: usize = 0x760_E170;
const WORDS_RVA: usize = 0x760_E178;
const UNITS_RVA: usize = 0x760_E17C;
const MADE_RVA: usize = 0x760_E1E0;

/// Graphics-region layout globals (RVAs): region 3 start (`CARD_BASE`), second
/// arena start (`LAST_ARENA`), and the sizes of region 3 and the two arenas.
const CARD_BASE_RVA: usize = 0x75D_F140;
const LAST_ARENA_RVA: usize = 0x75D_F150;
const SIZES_RVAS: [usize; 3] = [0x75D_F168, 0x75D_F170, 0x75D_F178];

/// Upper sanity bound on bitmap words (a heap under 2 GiB of 16-byte units).
const MOST_WORDS: u32 = 1 << 22;

const UNIT: usize = 16;
/// Demand-committed overflow growth increment (4 MiB).
#[allow(dead_code)]
pub(crate) const CHUNK: usize = 4 << 20;
/// Console physical page granule (64 KiB).
const PAGE: usize = 64 << 10;

/// `XMemVirtualAlloc` parameters the title passes for a graphics-heap arena
/// split from its placeholder: 64 KiB pages, `MEM_RESERVE | MEM_REPLACE_PLACEHOLDER`,
/// graphics heap flags (`0x27`), write-combined GPU read-write (`0x2404`).
const ARENA_KIND: u32 = 0x2040_6000;
const GRAPHICS_HEAP: u64 = 0x27;
const ARENA_PROTECTION: u32 = 0x2404;
/// Physical page allocation flags matching the title's graphics regions.
const PAGE_FLAGS: u64 = 0x280;

/// Rewrites the verified 59-byte graphics-region reservation setup at `+0x1E8645F`
/// so `rsi` includes `tail` (`lea rsi, [r8 + r9 + tail]`), recovering the 4 extra
/// displacement bytes by pushing the 5th argument (`PAGE_NOACCESS = 1`) and loading
/// `r9d = 7` via `lea r9d, [rcx + 7]` after `xor ecx, ecx`.
fn build_reserve_code(orig: &[u8], tail: u32) -> Option<[u8; RESERVE_LEN]> {
    if orig.len() != RESERVE_LEN || orig[..4] != RESERVE_HEAD || orig[56..59] != RESERVE_TAIL {
        return None;
    }
    let mut out = [0u8; RESERVE_LEN];
    // [0..8]: lea rsi, [r8 + r9 + tail]
    out[..4].copy_from_slice(&[0x4B, 0x8D, 0xB4, 0x08]);
    out[4..8].copy_from_slice(&tail.to_le_bytes());
    // [8..31]: orig[4..27] (23 B: register moves and remaining region-size additions)
    out[8..31].copy_from_slice(&orig[4..27]);
    // [31..47]: sub rsp, 8; push 1; sub rsp, 0x20; xor ecx, ecx; lea r9d, [rcx + 7]
    out[31..47].copy_from_slice(&[
        0x48, 0x83, 0xEC, 0x08,
        0x6A, 0x01,
        0x48, 0x83, 0xEC, 0x20,
        0x31, 0xC9,
        0x44, 0x8D, 0x49, 0x07,
    ]);
    // [47..56]: orig[39..48] (9 B: mov rdx, rsi; mov r8d, 0x42000)
    out[47..56].copy_from_slice(&orig[39..48]);
    // [56..59]: orig[56..59] (3 B: xor r15d, r15d)
    out[56..59].copy_from_slice(&orig[56..59]);
    Some(out)
}

/// Encodes a 5-byte relative jump (`E9 rel32`) from `from` to `to`.
fn near_jmp(from: usize, to: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(to as i64 - (from as i64 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xE9, a, b, c, d])
}

/// One demand-mapped chunk of overflow storage: one bit per 16-byte unit, set
/// while free (matching the title's own bitmap semantics, including partial or
/// merged frees).
#[derive(Debug)]
struct Chunk {
    at: usize,
    units: usize,
    free_units: usize,
    free: Vec<u64>,
    /// Next-fit cursor matching the title's allocator scan.
    next: usize,
}

impl Chunk {
    fn new(at: usize, bytes: usize) -> Self {
        let units = bytes / UNIT;
        let mut free = vec![u64::MAX; units.div_ceil(64)];
        if let (Some(last), rest @ 1..) = (free.last_mut(), units % 64) {
            *last = (1u64 << rest) - 1;
        }
        Self { at, units, free_units: units, free, next: 0 }
    }

    /// First contiguous run of `need` free units in `[from, to)` using word-level bit scans.
    fn run(&self, need: usize, from: usize, to: usize) -> Option<usize> {
        if need == 0 || need > self.free_units || to <= from {
            return None;
        }
        let (mut wi, mut bit) = (from / 64, from % 64);
        let mut run_start = 0usize;
        let mut run_len = 0usize;
        let mut unit = from;
        while unit < to {
            let mut word = self.free[wi] >> bit;
            let avail = (64 - bit).min(to - unit);
            if avail < 64 {
                word &= (1u64 << avail) - 1;
            }
            if word == 0 {
                run_len = 0;
                unit += avail;
                wi += 1;
                bit = 0;
                continue;
            }
            if avail == 64 && word == u64::MAX {
                if run_len == 0 {
                    run_start = unit;
                }
                run_len += 64;
                if run_len >= need {
                    return Some(run_start);
                }
                unit += 64;
                wi += 1;
                bit = 0;
                continue;
            }
            let mut off = 0usize;
            while off < avail {
                let shifted = word >> off;
                let zeros = shifted.trailing_zeros() as usize;
                if zeros != 0 {
                    run_len = 0;
                    off += zeros;
                    continue;
                }
                let ones = shifted.trailing_ones() as usize;
                if run_len == 0 {
                    run_start = unit + off;
                }
                run_len += ones;
                if run_len >= need {
                    return Some(run_start);
                }
                off += ones;
            }
            unit += avail;
            wi += 1;
            bit = 0;
        }
        None
    }

    fn set_range(&mut self, first: usize, end: usize, set_free: bool) -> usize {
        let mut flipped = 0usize;
        let mut unit = first;
        while unit < end {
            let wi = unit / 64;
            let bit = unit % 64;
            let count = (64 - bit).min(end - unit);
            let mask = if count == 64 { u64::MAX } else { ((1u64 << count) - 1) << bit };
            let prev = self.free[wi];
            if set_free {
                flipped += (!prev & mask).count_ones() as usize;
                self.free[wi] = prev | mask;
            } else {
                flipped += (prev & mask).count_ones() as usize;
                self.free[wi] = prev & !mask;
            }
            unit += count;
        }
        if set_free {
            self.free_units += flipped;
        } else {
            self.free_units -= flipped;
        }
        flipped
    }

    fn give(&mut self, need: usize) -> Option<usize> {
        if need == 0 || need > self.free_units {
            return None;
        }
        let first = self
            .run(need, self.next, self.units)
            .or_else(|| self.run(need, 0, self.units.min(self.next.saturating_add(need))))?;
        self.set_range(first, first + need, false);
        self.next = first + need;
        Some(self.at + first * UNIT)
    }

    #[inline]
    fn holds(&self, at: usize) -> bool {
        at >= self.at && at - self.at < self.units * UNIT
    }

    /// Frees `units` starting at `at`; returns how many were previously allocated.
    fn take_back(&mut self, at: usize, units: usize) -> usize {
        let Some(offset) = at.checked_sub(self.at) else {
            return 0;
        };
        let first = offset / UNIT;
        if first >= self.units {
            return 0;
        }
        self.set_range(first, first.saturating_add(units).min(self.units), true)
    }
}

/// Demand-grown overflow allocator backing exhausted constant-heap requests.
#[derive(Debug, Default)]
struct Overflow {
    /// Kept sorted by `Chunk::at` for `O(log n)` `take_back` lookups.
    chunks: Vec<Chunk>,
    used: usize,
    held: usize,
}

impl Overflow {
    /// Allocates `units` 16-byte units, calling `more` for a new chunk if existing
    /// chunks have no contiguous run large enough.
    fn give(&mut self, units: usize, more: impl FnOnce() -> Option<(usize, usize)>) -> Option<usize> {
        if units == 0 {
            return None;
        }
        let at = match self.chunks.iter_mut().rev().find_map(|chunk| chunk.give(units)) {
            Some(at) => at,
            None => {
                let (at, bytes) = more()?;
                let mut chunk = Chunk::new(at, bytes);
                let out = chunk.give(units)?;
                self.held = self.held.saturating_add(chunk.units * UNIT);
                let pos = self.chunks.partition_point(|c| c.at < chunk.at);
                self.chunks.insert(pos, chunk);
                out
            }
        };
        self.used = self.used.saturating_add(units * UNIT);
        Some(at)
    }

    /// Returns `units` at `at` to the owning chunk; returns `false` for foreign addresses.
    fn take_back(&mut self, at: usize, units: usize) -> bool {
        let idx = self.chunks.partition_point(|chunk| chunk.at <= at);
        let Some(chunk) = idx
            .checked_sub(1)
            .and_then(|i| self.chunks.get_mut(i))
            .filter(|chunk| chunk.holds(at))
        else {
            return false;
        };
        let freed = chunk.take_back(at, units) * UNIT;
        self.used = self.used.saturating_sub(freed);
        true
    }

    fn held(&self) -> usize {
        self.held
    }
}

static BASE: AtomicUsize = AtomicUsize::new(0);
static OVERFLOW: Mutex<Overflow> = Mutex::new(Overflow { chunks: Vec::new(), used: 0, held: 0 });
static OVERFLOW_HELD: AtomicU64 = AtomicU64::new(0);
static OVERFLOW_USED: AtomicU64 = AtomicU64::new(0);
static OVERFLOW_MOST: AtomicU64 = AtomicU64::new(0);
static STRANGERS: AtomicU64 = AtomicU64::new(0);
static LOWEST: AtomicU32 = AtomicU32::new(u32::MAX);
static TAKEN: Mutex<usize> = Mutex::new(0);
static PLACED: AtomicBool = AtomicBool::new(false);
static WATCH_STARTED: Once = Once::new();

fn overflow() -> std::sync::MutexGuard<'static, Overflow> {
    OVERFLOW.lock().unwrap_or_else(|e| e.into_inner())
}

fn count(overflow: &Overflow) {
    let used = overflow.used as u64;
    OVERFLOW_HELD.store(overflow.held() as u64, Ordering::Relaxed);
    OVERFLOW_USED.store(used, Ordering::Relaxed);
    OVERFLOW_MOST.fetch_max(used, Ordering::Relaxed);
}

/// Whether `[at, at + len)` is addressable as a 32-bit byte offset from `card_base`.
fn in_reach(card_base: usize, at: usize, len: usize) -> bool {
    at.checked_sub(card_base)
        .and_then(|off| off.checked_add(len))
        .is_some_and(|end| (end as u64) <= (1u64 << 32))
}

/// Validates and returns the start of the overflow tail immediately after the
/// title's second graphics arena.
fn tail_start(card_base: usize, last_arena: usize, sizes: [usize; 3]) -> Option<usize> {
    let end = last_arena.checked_add(sizes[2])?;
    let total = sizes[0].checked_add(sizes[1])?.checked_add(sizes[2])?;
    (card_base != 0 && card_base.checked_add(total)? == end && end.is_multiple_of(PAGE))
        .then_some(end)
}

/// Returns `true` when the constant-heap overflow hooks are installed.
#[allow(dead_code)]
pub fn installed() -> bool {
    PLACED.load(Ordering::Acquire)
}

/// Carves the next 4 MiB chunk from the overflow tail if installed.
#[allow(dead_code)]
pub(crate) fn tail() -> Option<(usize, usize)> {
    PLACED
        .load(Ordering::Acquire)
        .then(|| chunk(BASE.load(Ordering::Acquire)))?
}

/// Commits and maps the next 4 MiB chunk of the reserved tail using the title's
/// own `xmem.dll` imports.
fn chunk(base: usize) -> Option<(usize, usize)> {
    let mut held = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    let taken = *held;
    let word = |at: usize| {
        // SAFETY: aligned 8-byte global inside the mapped title image, bounds-checked at install.
        unsafe { ((base + at) as *const usize).read_volatile() }
    };
    let card_base = word(CARD_BASE_RVA);
    let Some(start) = tail_start(card_base, word(LAST_ARENA_RVA), SIZES_RVAS.map(word)) else {
        tracing::error!(
            "constant heap: graphics regions are not where the overflow tail was reserved"
        );
        return None;
    };
    static TAIL_AT: AtomicUsize = AtomicUsize::new(0);
    if let Err(first) = TAIL_AT.compare_exchange(0, start, Ordering::AcqRel, Ordering::Acquire)
        && first != start
    {
        tracing::error!(
            first = format_args!("{first:#x}"),
            now = format_args!("{start:#x}"),
            "constant heap: graphics regions were recreated away from the overflow tail"
        );
        return None;
    }
    let at = start.checked_add(taken)?;
    if taken.checked_add(CHUNK).is_none_or(|next| next > TAIL) || !in_reach(card_base, at, CHUNK) {
        tracing::error!(taken_mb = taken >> 20, "constant heap: overflow tail is spent");
        return None;
    }
    type VirtualAllocFn =
        unsafe extern "system" fn(*mut c_void, usize, u32, u64, u32) -> *mut c_void;
    type AllocPagesFn = unsafe extern "system" fn(u64, *mut usize, *mut usize) -> i32;
    type MapPagesFn = unsafe extern "system" fn(*mut c_void, usize, *const usize) -> *mut c_void;
    // SAFETY: verified title import thunks (`XMemVirtualAlloc`, `XMemAllocatePhysicalPages`,
    // `XMemMapPhysicalPages`), checked at install and bound by the loader before title start.
    let (part, pages_for, map): (VirtualAllocFn, AllocPagesFn, MapPagesFn) = unsafe {
        (
            std::mem::transmute::<usize, VirtualAllocFn>(base + VIRTUAL_ALLOC_RVA),
            std::mem::transmute::<usize, AllocPagesFn>(base + ALLOCATE_PAGES_RVA),
            std::mem::transmute::<usize, MapPagesFn>(base + MAP_PAGES_RVA),
        )
    };
    // SAFETY: `[at, at + CHUNK)` lies inside the placeholder reserved by `+0x1E8645F`.
    if unsafe { part(at as *mut c_void, CHUNK, ARENA_KIND, GRAPHICS_HEAP, ARENA_PROTECTION) }
        as usize
        != at
    {
        tracing::error!(
            at = format_args!("{at:#x}"),
            "constant heap: overflow split of graphics placeholder was refused"
        );
        return None;
    }
    let mut pages = vec![0usize; CHUNK / PAGE];
    let mut given = pages.len();
    // SAFETY: `given` and `pages` are valid writable buffers for `CHUNK / PAGE` page handles.
    if unsafe { pages_for(PAGE_FLAGS, &mut given, pages.as_mut_ptr()) } == 0 || given != pages.len()
    {
        tracing::error!("constant heap: no physical pages available for overflow chunk");
        return None;
    }
    // SAFETY: `pages` holds `given` valid physical page handles just returned by `pages_for`.
    if unsafe { map(at as *mut c_void, pages.len(), pages.as_ptr()) }.is_null() {
        tracing::error!(
            at = format_args!("{at:#x}"),
            "constant heap: could not map overflow physical pages"
        );
        return None;
    }
    *held = taken + CHUNK;
    Some((at, CHUNK))
}

/// Called from `give_stub` when the title's 18 MiB constant heap has no free run.
extern "system" fn give(units: u64) -> u64 {
    let base = BASE.load(Ordering::Acquire);
    let mut overflow = overflow();
    let chunks_before = overflow.chunks.len();
    let req = (units as usize).max(1);
    let Some(at) = overflow.give(req, || chunk(base)) else {
        let held_mb = overflow.held() >> 20;
        drop(overflow);
        tracing::error!(
            units,
            held_mb,
            "constant heap: title heap full and overflow could not supply memory"
        );
        victory_loader::log_crash(&format!(
            "victory: constant heap full and overflow exhausted for {units} units ({held_mb} MiB held)\n"
        ));
        std::process::abort();
    };
    count(&overflow);
    if overflow.chunks.len() != chunks_before {
        tracing::info!(
            units,
            held_mb = overflow.held() >> 20,
            "constant heap: title heap full, overflow grew"
        );
    }
    at as u64
}

/// Called from `free_stub` when the title frees a block outside its 18 MiB heap.
extern "system" fn take_back(at: u64, bytes: u64) {
    let mut overflow = overflow();
    if overflow.take_back(at as usize, (bytes as usize).div_ceil(UNIT)) {
        count(&overflow);
    } else if STRANGERS.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::error!(
            at = format_args!("{at:#x}"),
            bytes,
            "constant heap: title freed an address outside both its heap and overflow; ignored"
        );
    }
}

/// Near stub entered from `NO_RUN_RVA`: saves `rcx`, passes `rdx` (`units`) to
/// `give`, restores `rcx`, and jumps to `GIVEN_RVA` (`mov [rcx], rax; ...`).
/// The allocator's 7 pushes leave `rsp % 16 == 0`; `push rcx; sub rsp, 0x28`
/// aligns `rsp` to 16 bytes with 32 bytes of Win64 shadow space before `call rax`.
fn give_stub(give_addr: usize, given_addr: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(39);
    // push rcx; sub rsp, 0x28; mov rcx, rdx; movabs rax, give_addr
    code.extend_from_slice(&[0x51, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x89, 0xD1, 0x48, 0xB8]);
    code.extend_from_slice(&(give_addr as u64).to_le_bytes());
    // call rax; add rsp, 0x28; pop rcx
    code.extend_from_slice(&[0xFF, 0xD0, 0x48, 0x83, 0xC4, 0x28, 0x59]);
    code.extend_from_slice(&absolute_jump(given_addr));
    code
}

/// Near stub entered from `FREE_RVA`: if unsigned `(rcx - [heap]) < [heap+8]`,
/// runs the displaced `lea rax, [rdx + r8 - 1]` and jumps to `free_on`; else
/// invokes `take_back(rcx, rdx)` and returns.
fn free_stub(heap_addr: usize, take_back_addr: usize, free_on: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(62);
    // movabs r10, heap_addr
    code.extend_from_slice(&[0x49, 0xBA]);
    code.extend_from_slice(&(heap_addr as u64).to_le_bytes());
    // mov rax, rcx; sub rax, [r10]; cmp rax, [r10 + 8]
    code.extend_from_slice(&[0x48, 0x89, 0xC8, 0x49, 0x2B, 0x02, 0x49, 0x3B, 0x42, 0x08]);
    let mut inside = Vec::with_capacity(FREE_BYTES.len() + 14);
    inside.extend_from_slice(&FREE_BYTES);
    inside.extend_from_slice(&absolute_jump(free_on));
    // jae outside
    code.extend_from_slice(&[0x73, inside.len() as u8]);
    code.extend_from_slice(&inside);
    // outside: sub rsp, 0x28; movabs rax, take_back_addr; call rax; add rsp, 0x28; ret
    code.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28, 0x48, 0xB8]);
    code.extend_from_slice(&(take_back_addr as u64).to_le_bytes());
    code.extend_from_slice(&[0xFF, 0xD0, 0x48, 0x83, 0xC4, 0x28, 0xC3]);
    code
}

/// # Safety
/// `base..base + size` must be the mapped idle retail `1.0.2.1` image.
unsafe fn hook(base: usize, size: usize) -> Result<(), String> {
    // Check every title global read at runtime before touching any code byte.
    let globals = [
        ("heap header", HEAP_RVA, 16),
        ("bitmap pointer", BITMAP_RVA, 8),
        ("bitmap words", WORDS_RVA, 4),
        ("bitmap units", UNITS_RVA, 4),
        ("heap made flag", MADE_RVA, 1),
        ("card base", CARD_BASE_RVA, 8),
        ("last arena", LAST_ARENA_RVA, 8),
        ("region 3 size", SIZES_RVAS[0], 8),
        ("arena 1 size", SIZES_RVAS[1], 8),
        ("arena 2 size", SIZES_RVAS[2], 8),
    ];
    for (what, rva, len) in globals {
        if !within(size, rva, len) {
            return Err(format!("{what} at title+{rva:#x} outside image ({size:#x})"));
        }
    }

    // Verify the 59-byte graphics reservation setup via FNV-1a 64-bit + head/tail.
    // SAFETY: bounds checked by `matches_fnv64` and `holds` against caller's mapped image.
    let reserve_ok = unsafe {
        matches_fnv64(base, size, RESERVE_RVA, RESERVE_LEN, RESERVE_FNV64)
            && holds(base, size, RESERVE_RVA, &RESERVE_HEAD)
            && holds(base, size, RESERVE_RVA + 56, &RESERVE_TAIL)
    };
    if !reserve_ok {
        return Err(format!(
            "graphics region reservation at title+{RESERVE_RVA:#x}: anchor mismatch"
        ));
    }

    // Verify all short instruction anchors (<= 11 B each) before placing any stub.
    let anchors: [(&str, usize, &[u8]); 7] = [
        ("allocator no-run", NO_RUN_RVA, &NO_RUN_BYTES),
        ("allocator all-used", ALL_USED_RVA, &ALL_USED_BYTES),
        ("allocator exit", GIVEN_RVA, &GIVEN_BYTES),
        ("free entry", FREE_RVA, &FREE_BYTES),
        ("XMemVirtualAlloc thunk", VIRTUAL_ALLOC_RVA, &VIRTUAL_ALLOC_BYTES),
        ("XMemAllocatePhysicalPages thunk", ALLOCATE_PAGES_RVA, &ALLOCATE_PAGES_BYTES),
        ("XMemMapPhysicalPages thunk", MAP_PAGES_RVA, &MAP_PAGES_BYTES),
    ];
    for (what, rva, expected) in anchors {
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, rva, expected) } {
            return Err(format!("{what} at title+{rva:#x}: retail bytes differ"));
        }
    }

    // Read verified 59-byte reservation setup live and build the widened code.
    // SAFETY: `RESERVE_RVA..RESERVE_RVA + RESERVE_LEN` verified inside mapped image above.
    let orig_reserve =
        unsafe { std::slice::from_raw_parts((base + RESERVE_RVA) as *const u8, RESERVE_LEN) }
            .to_vec();
    let new_reserve = build_reserve_code(&orig_reserve, TAIL as u32)
        .ok_or_else(|| "could not assemble graphics reservation tail code".to_owned())?;

    // Place both near stubs before patching any byte in the title image.
    let free_on = base + FREE_RVA + FREE_BYTES.len();
    let free_code = free_stub(base + HEAP_RVA, take_back as *const () as usize, free_on);
    let free_stub_at = place_near_stub(base + FREE_RVA, &free_code)
        .map_err(|e| format!("no stub in reach of constant heap free: {e}"))?;
    let to_free = near_jmp(base + FREE_RVA, free_stub_at)
        .ok_or_else(|| "constant heap free stub out of rel32 reach".to_owned())?;

    let give_code = give_stub(give as *const () as usize, base + GIVEN_RVA);
    let give_stub_at = place_near_stub(base + NO_RUN_RVA, &give_code)
        .map_err(|e| format!("no stub in reach of constant heap allocator: {e}"))?;
    let no_run_jmp = near_jmp(base + NO_RUN_RVA, give_stub_at)
        .ok_or_else(|| "constant heap allocator stub out of rel32 reach".to_owned())?;
    let mut to_no_run = [0x90u8; NO_RUN_BYTES.len()];
    to_no_run[..5].copy_from_slice(&no_run_jmp);

    // Patch in order: RESERVE, FREE, NO_RUN, ALL_USED — rollback all earlier writes on failure.
    let edits: [(&str, usize, &[u8], &[u8]); 4] = [
        ("graphics region reservation", base + RESERVE_RVA, &orig_reserve, &new_reserve),
        ("constant heap free", base + FREE_RVA, &FREE_BYTES, &to_free),
        ("constant heap allocator no-run", base + NO_RUN_RVA, &NO_RUN_BYTES, &to_no_run),
        ("constant heap allocator all-used", base + ALL_USED_RVA, &ALL_USED_BYTES[..6], &ALL_USED_PATCH),
    ];
    let mut applied = 0usize;
    for &(what, addr, old, new) in &edits {
        // SAFETY: every site was verified above against the idle mapped image.
        if let Err(error) = unsafe { victory_loader::patch(addr, old, new) } {
            for &(prev_what, prev_addr, prev_old, prev_new) in edits[..applied].iter().rev() {
                // SAFETY: rolling back patches we just wrote on idle code.
                if let Err(revert_err) =
                    unsafe { victory_loader::patch(prev_addr, prev_new, prev_old) }
                {
                    tracing::error!(
                        site = prev_what,
                        addr = format_args!("{prev_addr:#x}"),
                        %revert_err,
                        "constant heap: rollback failed"
                    );
                }
            }
            return Err(format!("{what} at {addr:#x}: {error}"));
        }
        applied += 1;
    }
    Ok(())
}

/// Installs the 256 MiB demand-committed constant-heap overflow tail on verified
/// retail `1.0.2.1` (gated by `VICTORY_CONSTANT_HEAP_OVERFLOW`, opt-in default OFF) and
/// starts the low-watermark watcher thread.
///
/// # Safety
/// `base..base + size` must be the mapped title image for `hash`, stay mapped for
/// the lifetime of the process, and no title thread may be executing yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !env_asked("VICTORY_CONSTANT_HEAP_OVERFLOW") {
        return;
    }
    if !is_retail_1021(hash) {
        tracing::debug!("constant heap: unavailable for this build");
        return;
    }
    // SAFETY: forwarded from caller; `hook` verifies every anchor and rolls back on partial failure.
    match unsafe { hook(base, size) } {
        Ok(()) => {
            BASE.store(base, Ordering::Release);
            PLACED.store(true, Ordering::Release);
            tracing::info!(
                tail_mb = TAIL >> 20,
                chunk_mb = CHUNK >> 20,
                "constant heap: 256 MiB demand-committed overflow tail installed"
            );
            watch();
        }
        Err(why) => {
            tracing::warn!(%why, "constant heap: overflow not installed, keeping retail allocator");
        }
    }
}

/// Snapshot of the title's 18 MiB constant-heap bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Free {
    pub free: u32,
    pub units: u32,
}

fn free_in(bitmap: &[AtomicU32]) -> u32 {
    bitmap
        .iter()
        .map(|word| word.load(Ordering::Relaxed).count_ones())
        .sum()
}

/// Reads the title constant heap's current free-unit count once initialized.
pub fn free() -> Option<Free> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    // SAFETY: title globals inside the mapped image, bounds-checked at install;
    // written once before the title sets `MADE_RVA`.
    let (made, bitmap, words, units) = unsafe {
        (
            ((base + MADE_RVA) as *const u8).read_volatile(),
            ((base + BITMAP_RVA) as *const usize).read_volatile(),
            ((base + WORDS_RVA) as *const u32).read_volatile(),
            ((base + UNITS_RVA) as *const u32).read_volatile(),
        )
    };
    if made == 0 || bitmap == 0 || words == 0 || words > MOST_WORDS {
        return None;
    }
    // SAFETY: the title allocates the bitmap once and modifies bits with locked ops;
    // reading it as `AtomicU32` words matches its concurrent access model.
    let bitmap = unsafe { std::slice::from_raw_parts(bitmap as *const AtomicU32, words as usize) };
    Some(Free { free: free_in(bitmap), units })
}

const SAMPLE_EVERY: Duration = Duration::from_millis(250);
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Starts the background thread that samples the constant heap 4 times/sec and
/// logs its 1-minute low watermark alongside overflow usage (idempotent).
pub fn watch() {
    WATCH_STARTED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("victory-constant-heap".into())
            .spawn(|| {
                let mut lowest: Option<Free> = None;
                let mut since = Instant::now();
                loop {
                    std::thread::sleep(SAMPLE_EVERY);
                    let Some(now) = free() else {
                        continue;
                    };
                    LOWEST.fetch_min(now.free, Ordering::Relaxed);
                    if lowest.is_none_or(|prev| now.free < prev.free) {
                        lowest = Some(now);
                    }
                    if since.elapsed() >= LOG_EVERY {
                        since = Instant::now();
                        if let Some(lowest) = lowest.take() {
                            tracing::info!(
                                free = lowest.free,
                                units = lowest.units,
                                overflow_used_kb = OVERFLOW_USED.load(Ordering::Relaxed) >> 10,
                                overflow_most_kb = OVERFLOW_MOST.load(Ordering::Relaxed) >> 10,
                                overflow_held_mb = OVERFLOW_HELD.load(Ordering::Relaxed) >> 20,
                                "constant heap: lowest free units in the last minute"
                            );
                        }
                    }
                }
            });
        if let Err(why) = spawned {
            tracing::warn!(%why, "constant heap: could not start sampling thread");
        }
    });
}

/// Logs constant-heap and overflow state for device-loss diagnostics.
#[allow(dead_code)]
pub fn at_device_loss() {
    let overflow_used_kb = OVERFLOW_USED.load(Ordering::Relaxed) >> 10;
    let overflow_most_kb = OVERFLOW_MOST.load(Ordering::Relaxed) >> 10;
    let overflow_held_mb = OVERFLOW_HELD.load(Ordering::Relaxed) >> 20;
    match free() {
        Some(now) => {
            let lowest = LOWEST.load(Ordering::Relaxed).min(now.free);
            tracing::error!(
                free = now.free,
                units = now.units,
                lowest,
                overflow_used_kb,
                overflow_most_kb,
                overflow_held_mb,
                "device fault: title constant heap state"
            );
        }
        None => tracing::error!(
            overflow_used_kb,
            overflow_most_kb,
            overflow_held_mb,
            "device fault: title constant heap not initialized yet"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch_util::RETAIL_1021;

    const CHUNK_AT: usize = 0x1000_0000;

    #[test]
    fn overflow_allocates_splits_reuses_and_deduplicates_frees() {
        let mut overflow = Overflow::default();
        let asked = std::cell::Cell::new(0usize);
        let mut more = || {
            let n = asked.get() + 1;
            asked.set(n);
            Some((CHUNK_AT * n, 4 * UNIT))
        };
        assert_eq!(overflow.give(0, &mut more), None);
        assert_eq!(asked.get(), 0);

        let a = overflow.give(2, &mut more).unwrap();
        let b = overflow.give(2, &mut more).unwrap();
        assert_eq!((a, b), (CHUNK_AT, CHUNK_AT + 2 * UNIT));

        // First chunk full: 3 units draw a second chunk.
        assert_eq!(overflow.give(3, &mut more), Some(2 * CHUNK_AT));
        assert_eq!((overflow.held(), overflow.used), (8 * UNIT, 7 * UNIT));

        // Partial free of block `a`, then reuse of newest chunk's tail and freed unit.
        assert!(overflow.take_back(a + UNIT, 1));
        assert_eq!(overflow.used, 6 * UNIT);
        assert_eq!(overflow.give(1, &mut more), Some(2 * CHUNK_AT + 3 * UNIT));
        assert_eq!(overflow.give(1, &mut more), Some(a + UNIT));

        // Coalesced free across both original blocks in chunk 1, then 4-unit run.
        assert!(overflow.take_back(a, 4));
        assert_eq!(overflow.give(4, &mut more), Some(a));

        // Double free is counted once; foreign address returns false.
        assert!(overflow.take_back(2 * CHUNK_AT, 3));
        assert!(overflow.take_back(2 * CHUNK_AT, 3));
        assert!(!overflow.take_back(0x9999_0000, 1));
        assert_eq!(overflow.used, 5 * UNIT);

        // Request larger than a chunk fails without leaking used count.
        assert_eq!(overflow.give(5, || Some((3 * CHUNK_AT, 4 * UNIT))), None);
        assert_eq!(overflow.used, 5 * UNIT);
        assert_eq!(asked.get(), 2);
    }

    #[test]
    fn reserve_code_rewrites_lea_and_stack_setup_preserving_slices() {
        let mut fake = [0xAAu8; RESERVE_LEN];
        fake[..4].copy_from_slice(&RESERVE_HEAD);
        for (i, b) in fake[4..27].iter_mut().enumerate() {
            *b = 0x10 + i as u8;
        }
        for (i, b) in fake[39..48].iter_mut().enumerate() {
            *b = 0x50 + i as u8;
        }
        fake[56..59].copy_from_slice(&RESERVE_TAIL);

        let out = build_reserve_code(&fake, TAIL as u32).expect("valid 59-byte window");
        assert_eq!(&out[..4], &[0x4B, 0x8D, 0xB4, 0x08]);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), TAIL as u32);
        assert_eq!(&out[8..31], &fake[4..27]);
        assert_eq!(
            &out[31..47],
            &[
                0x48, 0x83, 0xEC, 0x08, 0x6A, 0x01, 0x48, 0x83, 0xEC, 0x20, 0x31, 0xC9, 0x44,
                0x8D, 0x49, 0x07,
            ]
        );
        assert_eq!(&out[47..56], &fake[39..48]);
        assert_eq!(&out[56..59], &RESERVE_TAIL);

        // Rejects wrong length, head, or tail.
        assert!(build_reserve_code(&fake[..58], TAIL as u32).is_none());
        let mut bad_head = fake;
        bad_head[0] ^= 1;
        assert!(build_reserve_code(&bad_head, TAIL as u32).is_none());
        let mut bad_tail = fake;
        bad_tail[58] ^= 1;
        assert!(build_reserve_code(&bad_tail, TAIL as u32).is_none());
    }

    #[test]
    fn give_and_free_stubs_and_all_used_branch_encode_expected_targets() {
        // `ALL_USED_PATCH` short jump from `ALL_USED_RVA` must land exactly on `NO_RUN_RVA`.
        assert_eq!(ALL_USED_PATCH[0], 0xEB);
        assert_eq!(ALL_USED_RVA + 2 + usize::from(ALL_USED_PATCH[1]), NO_RUN_RVA);

        let give_addr = 0x7FF6_1234_5678usize;
        let given_addr = 0x1_400F_A09Ausize;
        let g = give_stub(give_addr, given_addr);
        assert_eq!(g.len(), 39);
        assert_eq!(&g[..10], &[0x51, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x89, 0xD1, 0x48, 0xB8]);
        assert_eq!(u64::from_le_bytes(g[10..18].try_into().unwrap()), give_addr as u64);
        assert_eq!(&g[18..25], &[0xFF, 0xD0, 0x48, 0x83, 0xC4, 0x28, 0x59]);
        assert_eq!(&g[25..31], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(g[31..39].try_into().unwrap()), given_addr as u64);

        let heap_addr = 0x1_4760_E158usize;
        let take_back_addr = 0x7FF6_AABB_CCDDusize;
        let free_on = 0x1_44FB_0335usize;
        let f = free_stub(heap_addr, take_back_addr, free_on);
        assert_eq!(f.len(), 62);
        assert_eq!(&f[..2], &[0x49, 0xBA]);
        assert_eq!(u64::from_le_bytes(f[2..10].try_into().unwrap()), heap_addr as u64);
        // `jae outside` at offset 20..22 skips 5-byte `FREE_BYTES` + 14-byte `absolute_jump`.
        assert_eq!(&f[20..22], &[0x73, 19]);
        assert_eq!(&f[22..27], &FREE_BYTES);
        assert_eq!(&f[27..33], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(f[33..41].try_into().unwrap()), free_on as u64);
        // Outside path starts at offset 41 (`22 + 19`).
        assert_eq!(&f[41..47], &[0x48, 0x83, 0xEC, 0x28, 0x48, 0xB8]);
        assert_eq!(u64::from_le_bytes(f[47..55].try_into().unwrap()), take_back_addr as u64);
        assert_eq!(&f[55..62], &[0xFF, 0xD0, 0x48, 0x83, 0xC4, 0x28, 0xC3]);

        // `near_jmp` encodes rel32 accurately and rejects out-of-range jumps.
        let jmp = near_jmp(0x1_4000_0000, 0x1_4000_1005).unwrap();
        assert_eq!(jmp[0], 0xE9);
        assert_eq!(i32::from_le_bytes(jmp[1..5].try_into().unwrap()), 0x1000);
        assert!(near_jmp(0x1_0000_0000, 0x2_0000_0000).is_none());
    }

    #[test]
    fn tail_start_and_in_reach_enforce_alignment_consistency_and_4g_limit() {
        let card = 0x1000_0000usize;
        let sizes = [0x0400_0000usize, 0x0200_0000, 0x0300_0000];
        let last_arena = card + sizes[0] + sizes[1];
        let expected_end = card + sizes[0] + sizes[1] + sizes[2];
        assert_eq!(tail_start(card, last_arena, sizes), Some(expected_end));
        assert_eq!(tail_start(0, last_arena, sizes), None);
        assert_eq!(tail_start(card, last_arena + PAGE, sizes), None);
        assert_eq!(tail_start(card, last_arena, [sizes[0], sizes[1], sizes[2] + 1]), None);
        assert_eq!(tail_start(card, usize::MAX, sizes), None);

        assert!(in_reach(card, expected_end, CHUNK));
        assert!(in_reach(card, card + ((1u64 << 32) as usize) - CHUNK, CHUNK));
        assert!(!in_reach(card, card + ((1u64 << 32) as usize) - CHUNK + 1, CHUNK));
        assert!(!in_reach(card, card - 1, CHUNK));
        assert!(!in_reach(card, usize::MAX, CHUNK));
    }

    #[test]
    fn install_fails_closed_on_wrong_hash_or_short_image() {
        let buf = [0xCCu8; 64];
        let before = buf;
        // SAFETY: `buf` is mapped and readable for `buf.len()` bytes; both calls fail closed.
        unsafe {
            install("0000000000000000000000000000000000000000000000000000000000000000", buf.as_ptr() as usize, buf.len());
            install(RETAIL_1021, buf.as_ptr() as usize, buf.len());
        }
        assert_eq!(buf, before);
        assert!(!installed());
        assert!(free().is_none());
    }
}
