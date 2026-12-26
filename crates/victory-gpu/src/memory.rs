//! Title memory by address, for translated shaders that read and write
//! through raw 40-bit addresses (`victory_shader::emit::SLOT_MEMORY`: the
//! title's programs that walk the console's ray-tracing structures, the
//! only ones whose translations do; the structures lie in plain title
//! memory, in no buffer object, and nothing builds them).
//!
//! The copies are the ones every other access uses ([`crate::shadow`]: a
//! title buffer's copy, or the 4 MiB window of memory outside buffers), so
//! a root view and a raw address reach the same host bytes. This module
//! keeps what a shader needs to find them:
//!
//! - the **directory**: per 64 KiB page of title address space the number
//!   of the copy that holds the page (0: none) and the page's byte offset
//!   in it; one buffer for all lists, entries only ever go from empty to
//!   filled;
//! - per view heap a run of slots with a raw unordered access view of each
//!   numbered copy (slot 0 of the run: a null view, for pages without a
//!   copy);
//! - the **faults**: the page numbers shaders found empty, read back here
//!   once a frame, so the copies exist from the next frame on. A pointer a
//!   shader takes out of memory cannot be known before it runs; the
//!   addresses a dispatch is given as root views are made ready before it.
//!
//! **A page that is not there when a shader touches it is a lost access**:
//! the read gives 0, the store is dropped, and the fault note only helps
//! the next frame. So before a dispatch the host makes ready everything it
//! can see the dispatch name: the whole copy around each root view, around
//! each pair of root constants that is a title address and around each
//! root constant that is one in 256-byte units, and the 4 MiB after each
//! (a structure may cross a window's end).
//!
//! shortcut: a copy that is numbered is kept until nothing named it for
//! [`IDLE_FRAMES`] frames, and there are at most [`COPIES`] of them (4 MiB
//! windows mostly: 4 GiB at most). Every list of such a shader brings up
//! to date the numbered copies something named in the last [`IDLE_FRAMES`]
//! frames and, if it can store by address, declares them written (the
//! bytes are compared on the CPU afterwards, as for any unordered access
//! view): a dirty-page mask written by the shader would bound both.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::host::{FastMap, FastSet};
use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES};
use windows::Win32::Graphics::Direct3D12::*;

use crate::askwhy::{Ask, Who};
use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::shadow::Shadow;

/// Copies that can be numbered (the run of heap slots is one longer). A
/// listed frame of the opening cutscene names about 50 windows.
const COPIES: u32 = 1023;
/// A window of memory outside buffers (`shadow.rs`).
const CELL: u64 = 4 << 20;
/// A directory page.
const PAGE: u64 = 1 << 16;
/// A buffer of pieces (`crate::pieces`) is numbered in sections of this
/// size (a large one is one section): a raw view reaches 2^27 dwords at
/// most, and a directory offset is 32 bits.
const SECTION: u64 = crate::pieces::LARGE;

struct Memory {
    /// Buffer, its mapping, its GPU address.
    directory: (ID3D12Resource, *mut u32, u64),
    /// What the CPU wrote to the directory, two dwords a page: read here,
    /// not through the mapping (shaders never write the directory, and a
    /// directory in the card's memory is slow to read from the CPU).
    entries: Vec<u32>,
    faults: (ID3D12Resource, *mut u32, u64),
    /// Copy `n` is `copies[n - 1]`; None: a number given back
    /// ([`Memory::give_back`]), free for the next copy.
    copies: Vec<Option<Numbered>>,
    /// Numbered copies by their `Arc` (its address while numbered) and
    /// section ([`Numbered::section`]; `u64::MAX` for a whole copy).
    by_shadow: FastMap<(usize, u64), u32>,
    /// Numbers given back, free.
    free: Vec<u32>,
    /// Numbers handed out so far: each hand-out's id (`Numbered::id`).
    handed: u64,
    /// Bounded delta log of `(handed_seq, slot_index)` updates so per-heap
    /// descriptor runs sync O(delta) slots instead of scanning all `COPIES`.
    slot_deltas: VecDeque<(u64, u32)>,
    /// Per host view heap (by address): the first slot of its run, the
    /// hand-out whose view each slot shows (0: the null view), and
    /// `handed` when the run was last brought up to date.
    heaps: FastMap<usize, HeapRun>,
    /// The frame the faults were last read in.
    frame: u64,
    /// The frame now, for `Numbered::used`.
    now: u64,
    /// Pages asked for this frame that are not the title's memory.
    refused: FastSet<u64>,
    /// Pages confirmed to have no covering UAV-capable shadow at `shadow_epoch`.
    no_shadow: FastSet<u64>,
    /// `(shadow::opened_epoch(), pieces::shadows_gen())` when `no_shadow` was valid.
    shadow_epoch: (u64, u64),
    /// Reusable per-`ready()` deduplication set for candidate pages.
    named_pages: FastSet<u64>,
}

/// A numbered copy.
struct Numbered {
    shadow: Arc<Shadow>,
    /// Which hand-out of its number this is (unique over the run).
    id: u64,
    /// The last frame something named one of its pages (a root view, a
    /// constant, a fault).
    used: std::cell::Cell<u64>,
    /// The directory pages that show it.
    pages: Vec<u32>,
    /// Of a buffer of pieces: the section numbered, as its offset in the
    /// copy and its bytes; the directory's offsets and the
    /// raw view are the section's.
    section: Option<(u64, u64)>,
}

impl Numbered {
    /// The title memory the number stands for: the copy's, or its section's.
    fn span(&self) -> (u64, u64) {
        let (start, len) = self.shadow.span();
        self.section.map_or((start, len), |(at, n)| (start + at, n))
    }

    fn key(&self) -> (usize, u64) {
        (Arc::as_ptr(&self.shadow) as usize, self.section.map_or(u64::MAX, |s| s.0))
    }
}

struct HeapRun {
    base: u32,
    shown: Vec<u64>,
    handed: u64,
}

/// A number is given back only if nothing named its copy for this many
/// frames: lists recorded since have run by then, and none of those after
/// reaches the copy through the directory (they find the page empty, note
/// a fault, and it gets a number again).
const IDLE_FRAMES: u64 = 8;

/// Per frame: numbers given back, pages left without a copy for want of a
/// number (diagnostics).
static GIVEN_BACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static NO_NUMBER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Per frame, what the lists of shaders that read title memory by address
/// asked of the refreshes ([`ready`]): lists that looked over the numbered
/// copies, then copies and bytes brought up to date, and left out as idle.
static WHOLE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
const W_LISTS: usize = 0;
const W_REFRESHED: usize = 1;
const W_IDLE: usize = 3;

// SAFETY: the mappings are of buffers the struct owns; all access is under
// the mutex.
unsafe impl Send for Memory {}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// What a draw binds.
pub(crate) struct Ready {
    pub(crate) directory: u64,
    pub(crate) faults: u64,
    /// The view heap slot of the null view; copy `n`'s view is `n` further.
    pub(crate) base: u32,
}

impl Memory {
    fn new() -> Option<Memory> {
        let host = host()?;
        let make = |dwords: u64, what: &str| {
            let (buffer, data) = host.shared_buffer(crate::hostmem::Pool::Bind, dwords * 4)?;
            crate::host::name(&buffer, || format!("title memory by address: {what}"));
            // SAFETY: a fresh mapping of at least that many bytes.
            unsafe { std::ptr::write_bytes(data, 0, (dwords * 4) as usize) };
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            Some((buffer, data.cast::<u32>(), gpu))
        };
        tracing::debug!("title memory by address: a shader reads or writes through raw addresses");
        let dwords = u64::from(MEMORY_PAGES) * 2;
        // The directory is in the card's memory where the host can map it
        // there: every access of a shader that walks a structure reads it
        // first, and the next node's address waits for the read. In the
        // PC's memory each was a trip over the bus.
        let directory = match host.card_mapped_buffer(crate::hostmem::Pool::Bind, dwords * 4) {
            Some((buffer, data)) => {
                crate::host::name(&buffer, || "title memory by address: directory, in the card's memory".into());
                // SAFETY: a fresh mapping of that many bytes.
                unsafe { std::ptr::write_bytes(data, 0, (dwords * 4) as usize) };
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                tracing::debug!("title memory by address: the directory is in the card's memory");
                (buffer, data.cast::<u32>(), gpu)
            }
            None => {
                tracing::debug!(
                    "title memory by address: the host maps no buffer in the card's memory; the directory is in the PC's"
                );
                make(dwords, "directory")?
            }
        };
        #[cfg(feature = "diagnostics")]
        DIRECTORY_ON_CARD.store(
            if crate::host::heap_kind(&directory.0).contains("PC memory") { 1 } else { 2 },
            std::sync::atomic::Ordering::Relaxed,
        );
        // The faults: in the PC's memory. Shaders store to them only for a
        // page that has no copy, and the host reads them once a frame (16
        // KiB; from the card's write-combined memory that is a read over the
        // bus).
        let fault_dwords = u64::from(MEMORY_FAULTS);
        let faults = make(fault_dwords, "faults")?;
        Some(Memory {
            directory,
            entries: vec![0; dwords as usize],
            faults,
            copies: Vec::new(),
            by_shadow: FastMap::default(),
            free: Vec::new(),
            handed: 0,
            slot_deltas: VecDeque::with_capacity(256),
            heaps: FastMap::default(),
            frame: u64::MAX,
            now: crate::frame::current(),
            refused: Default::default(),
            no_shadow: Default::default(),
            shadow_epoch: (crate::shadow::opened_epoch(), crate::pieces::shadows_gen()),
            named_pages: Default::default(),
        })
    }

    /// Gives the page of `address` its copy, if it has none and the memory
    /// is the title's; why not, if it has none after. A page that has one is
    /// noted used this frame.
    fn map(&mut self, address: u64) -> Result<(), &'static str> {
        let page = address / PAGE;
        // The last entry stays empty: addresses past the directory read it.
        if page >= u64::from(MEMORY_PAGES) - 1 {
            return Err("past the directory");
        }
        let n = self.entry(page).0;
        if n != 0 {
            if let Some(Some(c)) = self.copies.get(n as usize - 1) {
                c_used(c, self.now);
            }
            return Ok(());
        }
        let start = page * PAGE;
        // A shader's pointer, or a constant taken for an address, may be
        // anything: only memory the title has.
        if self.refused.contains(&page) {
            return Err("not the title's memory");
        }
        if self.no_shadow.contains(&page) {
            return Err("no copy holds the page");
        }
        // A piece's address is no memory of the process's (`crate::pieces`).
        if !crate::pieces::holds(start, PAGE) && !crate::texture::committed(start as *const u8, PAGE as usize) {
            self.refused.insert(page);
            return Err("not the title's memory");
        }
        // The copy a root view at that address would get; a buffer that
        // ends inside the page is passed over for what holds all of it.
        let whole = |s: &Arc<Shadow>| s.offset_in(start).is_some_and(|_| s.left(start) >= PAGE);
        let Some(shadow) = crate::shadow::find(start, 1)
            .filter(whole)
            .or_else(|| crate::shadow::find(start, PAGE).filter(whole))
        else {
            self.no_shadow.insert(page);
            return Err("no copy holds the page");
        };
        // SAFETY: a live buffer.
        let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
        if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
            self.no_shadow.insert(page);
            return Err("its copy cannot be written by shaders");
        }
        // A buffer of pieces: the section around the page.
        let section = shadow.pieces_buffer().then(|| {
            let (first, len) = shadow.span();
            let at = (start - first) / SECTION * SECTION;
            (at, SECTION.min(len - at))
        });
        let key = (Arc::as_ptr(&shadow) as usize, section.map_or(u64::MAX, |s| s.0));
        let n = match self.by_shadow.get(&key) {
            Some(&n) => n as usize,
            None => {
                let Some(n) = self.number() else {
                    NO_NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!(
                            COPIES,
                            "title memory by address: no number left for another copy (none given back: every \
                             numbered copy was named in the last frames); its pages read zeros"
                        )
                    });
                    return Err("no number left for another copy");
                };
                self.handed += 1;
                if self.slot_deltas.len() >= 256 {
                    self.slot_deltas.pop_front();
                }
                self.slot_deltas.push_back((self.handed, n as u32));
                self.by_shadow.insert(key, n as u32);
                // Every page the copy holds whole, not only the one asked
                // for: a structure is more than 64 KiB.
                // shortcut: a page of a title buffer inside this one that
                // has a copy of its own is given this copy too.
                let (first, len) = {
                    let (first, len) = shadow.span();
                    section.map_or((first, len), |(at, n)| (first + at, n))
                };
                let mut at = first.next_multiple_of(PAGE);
                let end_limit = (first + len).min((u64::from(MEMORY_PAGES) - 1) * PAGE);
                let max_pages = end_limit.saturating_sub(at) as usize / PAGE as usize;
                let mut pages = Vec::with_capacity(max_pages);
                let num = n as u32 + 1;
                // Two-pass directory fill with a single `SeqCst` fence: avoids
                // 64–8,192 PCIe write-combining drains per mapped buffer while
                // keeping every offset visible before its copy number.
                while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                    let p = at / PAGE;
                    if self.entry(p).0 == 0 {
                        let idx = p as usize * 2;
                        let off = (at - first) as u32;
                        self.entries[idx + 1] = off;
                        self.entries[idx] = num;
                        // SAFETY: `idx + 1 < MEMORY_PAGES * 2`, inside the directory mapping.
                        unsafe { self.directory.1.add(idx + 1).write_volatile(off) };
                        pages.push(p as u32);
                    }
                    at += PAGE;
                }
                if !pages.is_empty() {
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                    for &p in &pages {
                        // SAFETY: `p < MEMORY_PAGES - 1`, inside the directory mapping.
                        unsafe { self.directory.1.add(p as usize * 2).write_volatile(num) };
                    }
                }
                self.copies[n] = Some(Numbered {
                    shadow: shadow.clone(),
                    id: self.handed,
                    used: std::cell::Cell::new(self.now),
                    pages,
                    section,
                });
                n
            }
        };
        let offset = shadow.offset_in(start).unwrap_or(0) - section.map_or(0, |s| s.0);
        if self.entry(page).0 == 0 {
            self.fill(page, n as u32 + 1, offset as u32);
            if let Some(Some(c)) = self.copies.get_mut(n) {
                c.pages.push(page as u32);
            }
        }
        if let Some(Some(c)) = self.copies.get(n) {
            c_used(c, self.now);
        }
        Ok(())
    }

    /// Directory entry `page` as the CPU wrote it: the copy's number (0:
    /// none), the page's byte offset in it.
    fn entry(&self, page: u64) -> (u32, u32) {
        let at = page as usize * 2;
        (self.entries[at], self.entries[at + 1])
    }

    /// Fills directory entry `page`: the offset first, then the number, so
    /// that a shader that sees the number sees the offset too (the fence
    /// keeps the order for a directory in the card's memory, whose mapping
    /// combines writes).
    fn fill(&mut self, page: u64, n: u32, offset: u32) {
        let at = page as usize * 2;
        self.entries[at + 1] = offset;
        self.entries[at] = n;
        // SAFETY: inside the directory's mapping.
        unsafe {
            let entry = self.directory.1.add(at);
            entry.add(1).write_volatile(offset);
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            entry.write_volatile(n);
        }
    }

    /// A free number (index into `copies`, whose entry is then None): a
    /// new one while there are, else one given back, else the one whose
    /// copy was named longest ago, if that was [`IDLE_FRAMES`] or more ago.
    fn number(&mut self) -> Option<usize> {
        if let Some(n) = self.free.pop() {
            return Some(n as usize);
        }
        if self.copies.len() < COPIES as usize {
            self.copies.push(None);
            return Some(self.copies.len() - 1);
        }
        let n = self
            .copies
            .iter()
            .enumerate()
            .filter_map(|(n, c)| c.as_ref().map(|c| (n, c)))
            .filter(|(_, c)| c.used.get() + IDLE_FRAMES <= self.now)
            .min_by_key(|(_, c)| c.used.get())
            .map(|(n, _)| n)?;
        self.give_back(n);
        self.free.pop().map(|n| n as usize)
    }

    /// Takes number `n` (an index) from its copy: clears all directory pages
    /// showing it in two batched passes with a single `SeqCst` fence (avoiding
    /// 1,000-8,000 per-page PCIe WC drains while holding the global `MEMORY` lock).
    fn give_back(&mut self, n: usize) {
        let Some(c) = self.copies.get_mut(n).and_then(Option::take) else {
            return;
        };
        let num = n as u32 + 1;
        let key = c.key();
        let mut pages = c.pages;
        // Pass 1: zero copy numbers first so concurrent shaders never observe (old_num, 0).
        pages.retain(|&page| {
            let idx = page as usize * 2;
            if self.entries[idx] != num {
                return false;
            }
            self.entries[idx] = 0;
            self.entries[idx + 1] = 0;
            // SAFETY: `idx < MEMORY_PAGES * 2`, inside the directory mapping.
            unsafe { self.directory.1.add(idx).write_volatile(0) };
            true
        });
        if !pages.is_empty() {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            pages.sort_unstable();
            let mut i = 0;
            while i < pages.len() {
                let start = pages[i];
                let mut end = start + 1;
                while i + 1 < pages.len() && pages[i + 1] == end {
                    i += 1;
                    end += 1;
                }
                let byte_count = (end - start) as usize * 8;
                // SAFETY: `start..end` are all `< MEMORY_PAGES - 1`, so `[start*2 .. end*2]`
                // lies inside the directory mapping; every copy number in this run was
                // already zeroed before the fence, so coalesced zero bursts keep offsets
                // and numbers zeroed cleanly over PCIe write-combined memory.
                unsafe {
                    std::ptr::write_bytes(
                        self.directory.1.add(start as usize * 2).cast::<u8>(),
                        0,
                        byte_count,
                    );
                }
                i += 1;
            }
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        }
        self.by_shadow.remove(&key);
        self.free.push(n as u32);
        // Bump `handed` so per-heap descriptor runs replace the evicted slot
        // with a null raw UAV on the next `ready()`.
        self.handed += 1;
        if self.slot_deltas.len() >= 256 {
            self.slot_deltas.pop_front();
        }
        self.slot_deltas.push_back((self.handed, n as u32));
        GIVEN_BACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The pages shaders found empty since the last frame: each gets its
    /// copy now.
    fn take_faults(&mut self) {
        let mut pages = Vec::new();
        let total = MEMORY_FAULTS as usize;
        // Read slot 1 (odd index), then scan aligned 64-bit pairs to halve
        // volatile loads across the 16 KiB fault ring.
        if total > 1 {
            // SAFETY: inside the faults' mapping; the GPU may be writing, a
            // number missed now is written again next frame.
            let at = unsafe { self.faults.1.add(1) };
            // SAFETY: `at` points to slot 1 inside the live faults mapping.
            let page = unsafe { at.read_volatile() };
            if page != 0 {
                pages.push(page);
                // SAFETY: `at` points to slot 1 inside the live faults mapping.
                unsafe { at.write_volatile(0) };
            }
        }
        let mut i = 2;
        while i + 1 < total {
            // SAFETY: `i` is even, so `self.faults.1.add(i)` is 8-byte aligned
            // inside the faults mapping.
            let pair_ptr = unsafe { self.faults.1.add(i).cast::<u64>() };
            // SAFETY: `pair_ptr` is aligned and covers slots `i..i+2` in the faults mapping.
            let pair = unsafe { pair_ptr.read_volatile() };
            if pair != 0 {
                let lo = pair as u32;
                let hi = (pair >> 32) as u32;
                if lo != 0 {
                    pages.push(lo);
                    // SAFETY: inside the faults' mapping.
                    unsafe { self.faults.1.add(i).write_volatile(0) };
                }
                if hi != 0 {
                    pages.push(hi);
                    // SAFETY: inside the faults' mapping.
                    unsafe { self.faults.1.add(i + 1).write_volatile(0) };
                }
            }
            i += 2;
        }
        if i < total {
            // SAFETY: inside the faults' mapping.
            let at = unsafe { self.faults.1.add(i) };
            // SAFETY: `at` points to slot `i < total` inside the live faults mapping.
            let page = unsafe { at.read_volatile() };
            if page != 0 {
                pages.push(page);
                // SAFETY: `at` points to slot `i < total` inside the live faults mapping.
                unsafe { at.write_volatile(0) };
            }
        }
        if !pages.is_empty() {
            // Each is an access that read 0 or was dropped.
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 50 {
                tracing::warn!(
                    pages = pages.len(),
                    first = format_args!("{:#x}", u64::from(pages[0]) * PAGE),
                    "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); the copies are made now"
                );
            }
        }
        for page in pages {
            let _ = self.map(u64::from(page) * PAGE);
        }
    }

    /// What a dispatch names: the copy around `address` and the 4 MiB
    /// after it (deduplicated per `ready()` call by 64 KiB page; bounds and
    /// already-mapped directory hits short-circuit before touching `named_pages`).
    fn name(&mut self, address: u64) {
        let limit = u64::from(MEMORY_PAGES) - 1;
        let mut probe = |addr: u64| {
            let page = addr / PAGE;
            if page >= limit {
                return;
            }
            let n = self.entries[page as usize * 2];
            if n != 0 {
                if let Some(Some(c)) = self.copies.get(n as usize - 1) {
                    c_used(c, self.now);
                }
                return;
            }
            if self.named_pages.insert(page) {
                let _ = self.map(addr);
            }
        };
        probe(address);
        if let Some(next) = (address & !(CELL - 1)).checked_add(CELL) {
            probe(next);
        }
    }
}

/// Notes copy `c` named in frame `now`.
fn c_used(c: &Numbered, now: u64) {
    c.used.set(c.used.get().max(now));
}

fn memory() -> std::sync::MutexGuard<'static, Option<Memory>> {
    MEMORY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drops the per-heap run record when a title descriptor heap's `HostHeap`
/// is destroyed (`crate::descriptor::Heap::drop`). Rare enough that the
/// lock is fine even when `MEMORY` was never made.
pub(crate) fn forget_heap(host: &HostHeap) {
    let gone = memory()
        .as_mut()
        .and_then(|m| m.heaps.remove(&(std::ptr::from_ref(host) as usize)));
    drop(gone);
}

/// Where the directory is (diagnostics): 0 not made yet, 1 the PC's
/// memory, 2 the card's.
#[cfg(feature = "diagnostics")]
static DIRECTORY_ON_CARD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether the directory of title memory by address is in the PC's memory
/// (diagnostics; `None` before it is made).
#[cfg(feature = "diagnostics")]
pub(crate) fn directory_in_pc() -> Option<bool> {
    match DIRECTORY_ON_CARD.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// What a program that reads title memory by address may reach, for the
/// timing run's report on the slowest programs (diagnostics): the heaps of
/// the directory and the fault notes, and the numbered copies by
/// placement (how many, MB), with those named this frame apart.
#[cfg(feature = "diagnostics")]
pub(crate) fn where_text() -> String {
    let guard = memory();
    let Some(m) = guard.as_ref() else {
        return "directory not made yet".into();
    };
    let mut by: Vec<(&'static str, u64, u64, u64, u64)> = Vec::new();
    for c in m.copies.iter().flatten() {
        let (_, len) = c.span();
        let now = c.used.get() == m.now;
        let place = c.shadow.placement();
        match by.iter_mut().find(|b| b.0 == place) {
            Some(b) => {
                b.1 += 1;
                b.2 += len;
                b.3 += u64::from(now);
                b.4 += if now { len } else { 0 };
            }
            None => by.push((place, 1, len, u64::from(now), if now { len } else { 0 })),
        }
    }
    let copies: Vec<String> = by
        .iter()
        .map(|(p, n, len, n_now, len_now)| {
            format!("{p} {n} ({:.1} MB; named this frame {n_now}, {:.1} MB)", *len as f64 / 1e6, *len_now as f64 / 1e6)
        })
        .collect();
    format!(
        "directory {}, fault notes {}, numbered copies by placement: {}",
        crate::host::heap_kind(&m.directory.0),
        crate::host::heap_kind(&m.faults.0),
        copies.join(", ")
    )
}

/// Copies numbered now, of them named in the last [`IDLE_FRAMES`] frames,
/// how many can be, and since the last call: numbers given back, pages
/// left without a copy for want of a number (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn numbered() -> (usize, usize, u32, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let (now, recent) = memory().as_ref().map_or((0, 0), |m| {
        let now = crate::frame::current();
        let live = m.copies.iter().flatten();
        (live.clone().count(), live.filter(|c| c.used.get() + IDLE_FRAMES > now).count())
    });
    (now, recent, COPIES, GIVEN_BACK.swap(0, Relaxed), NO_NUMBER.swap(0, Relaxed))
}

/// The report's line of title memory by address (diagnostics): the numbered copies and what
/// the lists of shaders that read it asked of the refreshes ([`WHOLE`]) since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    if memory().is_none() {
        return;
    }
    let (copies, recent, cap, given_back, no_number) = numbered();
    let w: [u64; 5] = std::array::from_fn(|i| WHOLE[i].swap(0, Relaxed));
    let per = |v: u64| v as f64 / frames;
    let mb = |v: u64| v as f64 / frames / (1 << 20) as f64;
    tracing::debug!(
        "  title memory by address: numbered copies {copies} of {cap}, {recent} of them named in the last \
         {IDLE_FRAMES} frames; per frame {:.1} numbers given back, {:.1} pages left without a copy for want of a \
         number, {:.1} lists looked over the numbered copies and brought {:.0} copies up to date ({:.1} MB), left \
         out {:.0} named by none in the last {IDLE_FRAMES} frames ({:.1} MB)",
        per(given_back),
        per(no_number),
        per(w[W_LISTS]),
        per(w[W_REFRESHED]),
        mb(w[W_REFRESHED + 1]),
        per(w[W_IDLE]),
        mb(w[W_IDLE + 1]),
    );
}

/// Before a draw whose shader reads title memory by address: what its
/// root arguments name gets its copies (`addresses`: its root views;
/// `constants`: its root constants, see the module), every numbered copy
/// has its view in `heap`'s run and is brought up to date when `list` is
/// submitted (and, with `writes`, copied back after). None if the host
/// cannot hold it; the draw is then dropped.
pub(crate) fn ready(
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    constants: &[u32],
    writes: bool,
) -> Option<Ready> {
    let mut guard = memory();
    if guard.is_none() {
        *guard = Memory::new();
    }
    let m = guard.as_mut()?;
    let frame = crate::frame::current();
    m.now = frame;
    let cur_shadow_epoch = (crate::shadow::opened_epoch(), crate::pieces::shadows_gen());
    if m.shadow_epoch != cur_shadow_epoch {
        m.shadow_epoch = cur_shadow_epoch;
        m.no_shadow.clear();
    }
    if m.frame != frame {
        m.frame = frame;
        m.refused.clear();
        m.take_faults();
    }
    m.named_pages.clear();
    for &address in addresses {
        m.name(address);
    }
    // A title address in two constants (low dword, then bits 32 to 39), or
    // in one in 256-byte units. A constant that only looks like one names
    // memory nothing reads; one that is not the title's memory is refused.
    let limit_addr = u64::from(MEMORY_PAGES - 1) * PAGE;
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0xFF).contains(&high)
            && c >= 0x1_0000
        {
            let addr = u64::from(c) | u64::from(high) << 32;
            if addr < limit_addr {
                m.name(addr);
            }
        }
        if c >= 0x0100_0000 {
            let addr = u64::from(c) << 8;
            if addr < limit_addr {
                m.name(addr);
            }
        }
    }
    let key = std::ptr::from_ref(heap) as usize;
    if !m.heaps.contains_key(&key) {
        // Held for the heap's life: not given back with a list's slots.
        let base = heap.dynamic(COPIES + 1)?;
        heap.null_raw_uav_at(base);
        m.heaps.insert(key, HeapRun { base, shown: Vec::new(), handed: 0 });
    }
    let (handed, copies, slot_deltas) = (m.handed, &m.copies, &m.slot_deltas);
    let run = m.heaps.get_mut(&key)?;
    if run.handed != handed {
        // Slots of numbers handed out (or given back) since: patch O(delta)
        // slots when the bounded delta log covers `run.handed`, falling back
        // to a full scan on first sync or >256 updates behind.
        run.shown.resize(copies.len(), 0);
        let first_delta = slot_deltas.front().map_or(u64::MAX, |&(seq, _)| seq);
        if run.handed != 0 && run.handed.saturating_add(1) >= first_delta {
            for &(seq, slot) in slot_deltas {
                if seq <= run.handed {
                    continue;
                }
                let n = slot as usize;
                let Some(c) = copies.get(n) else { continue };
                let id = c.as_ref().map_or(0, |c| c.id);
                if run.shown[n] == id {
                    continue;
                }
                match c {
                    Some(c) => {
                        let (_, len) = c.span();
                        let at = c.section.map_or(0, |s| s.0);
                        heap.raw_uav_at(run.base + 1 + n as u32, &c.shadow.buffer, at, len);
                    }
                    None => heap.null_raw_uav_at(run.base + 1 + n as u32),
                }
                run.shown[n] = id;
            }
        } else {
            for (n, c) in copies.iter().enumerate() {
                let id = c.as_ref().map_or(0, |c| c.id);
                if run.shown[n] == id {
                    continue;
                }
                match c {
                    Some(c) => {
                        let (_, len) = c.span();
                        let at = c.section.map_or(0, |s| s.0);
                        heap.raw_uav_at(run.base + 1 + n as u32, &c.shadow.buffer, at, len);
                    }
                    None => heap.null_raw_uav_at(run.base + 1 + n as u32),
                }
                run.shown[n] = id;
            }
        }
        run.handed = handed;
    }
    let base = run.base;
    const READ: usize = usize::MAX - 0x6d;
    let first_read = list.first_use(READ);
    // Each copy once per list, whichever list numbered it. The title records
    // its lists on several threads, so a copy can be numbered by another list
    // (or by the frame's fault notes) after this list's first dispatch: this
    // list's shaders reach it through the directory all the same, and a copy
    // it has not brought up to date, or not declared written, would be read
    // as it stands and its stores never looked for. Keyed by hand-out (a
    // number given back and handed out again is another copy), and looked
    // over only when numbers were handed out since the list last looked.
    // Keys: bits 63 and 62 set, then the kind in bits 61..59, apart from
    // textures' and the others'.
    //
    // Not every numbered copy: not one nothing named in the last
    // [`IDLE_FRAMES`] frames (by a root view, a constant or a fault). Before,
    // every list with such a shader brought all of them up to date: the 1,023
    // copies of one run, over 4 GB a list, most of the 31 GB a frame asked of
    // the refreshes.
    // shortcut: a shader that reaches a page of an idle copy through a
    // pointer it read (no root view, no constant, no fault: the page has its
    // copy) reads it as it stands; the copy is brought up to date again once
    // something names it.
    let key = |kind: usize, value: u64| 3 << 62 | kind << 59 | (value as usize & ((1 << 59) - 1));
    let do_refresh = list.first_use(key(0, m.handed));
    let do_write = writes && list.first_use(key(1, m.handed));
    let now = m.now;
    let mut to_refresh: smallvec::SmallVec<[(Arc<Shadow>, u64, u64); 64]> = smallvec::SmallVec::new();
    let mut to_write: smallvec::SmallVec<[(Arc<Shadow>, u64, u64); 64]> = smallvec::SmallVec::new();
    let (mut lists, mut ref_n, mut ref_b, mut idle_n, mut idle_b) = (0u64, 0u64, 0u64, 0u64, 0u64);
    if do_refresh || do_write {
        if do_refresh {
            lists += 1;
        }
        for c in m.copies.iter().flatten() {
            let idle = c.used.get() + IDLE_FRAMES <= now;
            if idle {
                if do_refresh && list.first_use(key(4, c.id)) {
                    idle_n += 1;
                    idle_b += c.span().1;
                }
                continue;
            }
            let (mut start, mut len) = (0u64, 0u64);
            let mut have_span = false;
            if do_refresh && list.first_use(key(2, c.id)) {
                (start, len) = c.span();
                have_span = true;
                ref_n += 1;
                ref_b += len;
                to_refresh.push((c.shadow.clone(), start, len));
            }
            if do_write && list.first_use(key(3, c.id)) {
                if c.shadow.uploaded() {
                    // A buffer object the title made for the CPU to write and the
                    // GPU to read: that a program storing by address could reach
                    // its copy through the directory is not a write of it
                    // (counted).
                    crate::bufobj::directory_declared();
                } else {
                    if !have_span {
                        (start, len) = c.span();
                    }
                    to_write.push((c.shadow.clone(), start, len));
                }
            }
        }
    }
    if lists != 0 {
        WHOLE[W_LISTS].fetch_add(lists, std::sync::atomic::Ordering::Relaxed);
    }
    if ref_n != 0 {
        WHOLE[W_REFRESHED].fetch_add(ref_n, std::sync::atomic::Ordering::Relaxed);
        WHOLE[W_REFRESHED + 1].fetch_add(ref_b, std::sync::atomic::Ordering::Relaxed);
    }
    if idle_n != 0 {
        WHOLE[W_IDLE].fetch_add(idle_n, std::sync::atomic::Ordering::Relaxed);
        WHOLE[W_IDLE + 1].fetch_add(idle_b, std::sync::atomic::Ordering::Relaxed);
    }
    let keep_dir = first_read.then(|| (m.directory.0.clone(), m.faults.0.clone()));
    let ready = Ready { directory: m.directory.2, faults: m.faults.2, base };
    // Release the global `MEMORY` lock before recording refreshes, write
    // declarations, and resource keeps so parallel recording threads do not
    // serialize on `Shadow` locks and command-list work.
    drop(guard);
    for (shadow, start, len) in to_refresh {
        shadow.refresh(list, start, len, Ask::sizeless(Who::RtWhole));
    }
    for (shadow, start, len) in to_write {
        shadow.gpu_writes(list, start, len);
    }
    if let Some((directory, faults)) = keep_dir {
        list.keep(&directory);
        list.keep(&faults);
    }
    Some(ready)
}
