//! 4M-entry scene queue relocation for retail `1.0.2.1`.
//!
//! The title's scene queue at `+0x940BFF0` stores `0x20`-byte entries appended
//! by `+0x25E6310` (`lock xadd $0x20` on the cursor at `+0x957F170`). Because
//! the cursor sits immediately after entry 47,500 (`0x957F170 - 0x940BFF0 ==
//! 47_500 * 0x20`), entry 47,501 overwrites the cursor itself with an object
//! pointer; the periodic compactor at `+0xD31110` then walks from the queue
//! base to that pointer and smears `.data` until faulting in `.pdata`.
//!
//! Because the queue has no runtime bounds check, this module reserves and
//! commits a 128 MiB (`4 << 20` = 4,194,304 entries, 88x stock capacity,
//! demand-paged by Windows on touch) buffer within 32-bit displacement reach
//! of the mapped image and retargets all 47 code references (29 RIP-relative
//! base `lea`s, 1 RIP-relative entry-0 `+0xC` load, 7 `+0x157D0` entry `lea`s,
//! 2 `+0x157E8` entry-`+0x18` `lea`s, 1 `+0x157DC` bucket-field `mov`, 2
//! `-0x157D0` index `lea`s, and 5 `add -0x157D0` arithmetic sites). The cursor
//! stays at `+0x957F170`, so appenders and the compactor agree on the relocated
//! base with zero extra indirection.
//!
//! Controlled by `VICTORY_SCENE_POOL_4M` (default ON; set `0` to disable).
//! Defers cleanly if the legacy opt-in `VICTORY_INSTANCE_LIST_GUARD=1` is set
//! (which validates cursors against the stock `+0x940BFF0..+0x957F170` span).

#[cfg(windows)]
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::patch_util::{env_enabled_by_default, holds, is_retail_1021, within};

/// A verified instruction site inside the title image (each `<= 8` bytes).
#[derive(Clone, Copy)]
struct Site {
    at: usize,
    what: &'static str,
    bytes: &'static [u8],
}

/// Stock queue base in `.data` (`+0x940BFF0`).
const QUEUE: usize = 0x0940_BFF0;
/// Cursor immediately after the 47,500th entry (`+0x957F170`).
const CURSOR: usize = 0x0957_F170;
/// 88 KiB pool preceding the queue; title code adds `0x157D0` to reach `QUEUE`.
const BEFORE: usize = 0x093F_6820;
/// Distance from `BEFORE` to `QUEUE` encoded in title arithmetic.
const GAP: usize = 0x1_57D0;
/// Size of one scene-queue entry.
const ENTRY: usize = 0x20;
const MIB: usize = 1 << 20;

const _: () = assert!(QUEUE - BEFORE == GAP);
const _: () = assert!(CURSOR - QUEUE == 47_500 * ENTRY);

/// 4,194,304 entries (128 MiB): 88x stock capacity, demand-paged by Windows.
const ENTRIES: usize = 4 << 20;
const BYTES: usize = ENTRIES * ENTRY;
const _: () = assert!(BYTES == 128 * MIB);

/// 1 MiB alignment matching the title's pool storage and Windows allocation granularity.
const ALIGN: usize = 0x10_0000;
/// Search window radius around the image base (`1.75 GiB`). Every patched 32-bit
/// displacement stays comfortably within `i32::MIN..=i32::MAX` (lowest RIP site
/// at `+0x80D5D1`, highest at `+0x547BF6C`, `BEFORE` at `+0x93F6820`).
const WINDOW: usize = 0x7000_0000;

/// Entry `+0xC` field read directly via `FIELD_READ` and `ENTRY0`.
const FIELD: usize = 0xC;

/// Relocated queue base, or `0` while the stock `.data` buffer is active.
static MOVED: AtomicUsize = AtomicUsize::new(0);

static BASE: [Site; 29] = [
    Site { at: 0x080_D5D1, what: "queue base", bytes: &[0x48, 0x8D, 0x0D, 0x18, 0xEA, 0xBF, 0x08] },
    Site { at: 0x0D3_1124, what: "queue base", bytes: &[0x48, 0x8D, 0x0D, 0xC5, 0xAE, 0x6D, 0x08] },
    Site { at: 0x0D3_11BF, what: "queue base", bytes: &[0x48, 0x8D, 0x15, 0x2A, 0xAE, 0x6D, 0x08] },
    Site { at: 0x0D3_11CE, what: "queue base", bytes: &[0x4C, 0x8D, 0x0D, 0x1B, 0xAE, 0x6D, 0x08] },
    Site { at: 0x0D3_1220, what: "queue base", bytes: &[0x48, 0x8D, 0x05, 0xC9, 0xAD, 0x6D, 0x08] },
    Site { at: 0x0E4_9D18, what: "queue base", bytes: &[0x48, 0x8D, 0x05, 0xD1, 0x22, 0x5C, 0x08] },
    Site { at: 0x25F_54CA, what: "queue base", bytes: &[0x48, 0x8D, 0x15, 0x1F, 0x6B, 0xE1, 0x06] },
    Site { at: 0x25F_79E3, what: "queue base", bytes: &[0x4C, 0x8D, 0x3D, 0x06, 0x46, 0xE1, 0x06] },
    Site { at: 0x25F_AE6F, what: "queue base", bytes: &[0x4C, 0x8D, 0x35, 0x7A, 0x11, 0xE1, 0x06] },
    Site { at: 0x25F_C412, what: "queue base", bytes: &[0x4C, 0x8D, 0x3D, 0xD7, 0xFB, 0xE0, 0x06] },
    Site { at: 0x25F_D432, what: "queue base", bytes: &[0x48, 0x8D, 0x1D, 0xB7, 0xEB, 0xE0, 0x06] },
    Site { at: 0x25F_DC55, what: "queue base", bytes: &[0x48, 0x8D, 0x2D, 0x94, 0xE3, 0xE0, 0x06] },
    Site { at: 0x25F_EA4C, what: "queue base", bytes: &[0x48, 0x8D, 0x2D, 0x9D, 0xD5, 0xE0, 0x06] },
    Site { at: 0x260_0186, what: "queue base", bytes: &[0x4C, 0x8D, 0x35, 0x63, 0xBE, 0xE0, 0x06] },
    Site { at: 0x260_098F, what: "queue base", bytes: &[0x4C, 0x8D, 0x2D, 0x5A, 0xB6, 0xE0, 0x06] },
    Site { at: 0x260_15F3, what: "queue base", bytes: &[0x4C, 0x8D, 0x2D, 0xF6, 0xA9, 0xE0, 0x06] },
    Site { at: 0x260_1863, what: "queue base", bytes: &[0x4C, 0x8D, 0x2D, 0x86, 0xA7, 0xE0, 0x06] },
    Site { at: 0x260_1B7E, what: "queue base", bytes: &[0x4C, 0x8D, 0x2D, 0x6B, 0xA4, 0xE0, 0x06] },
    Site { at: 0x260_263C, what: "queue base", bytes: &[0x48, 0x8D, 0x1D, 0xAD, 0x99, 0xE0, 0x06] },
    Site { at: 0x260_2B1D, what: "queue base", bytes: &[0x4C, 0x8D, 0x35, 0xCC, 0x94, 0xE0, 0x06] },
    Site { at: 0x267_86E7, what: "queue base", bytes: &[0x48, 0x8D, 0x05, 0x02, 0x39, 0xD9, 0x06] },
    Site { at: 0x32A_EE16, what: "queue base", bytes: &[0x4C, 0x8D, 0x25, 0xD3, 0xD1, 0x15, 0x06] },
    Site { at: 0x32A_EE47, what: "queue base", bytes: &[0x4C, 0x8D, 0x25, 0xA2, 0xD1, 0x15, 0x06] },
    Site { at: 0x3D7_5839, what: "queue base", bytes: &[0x48, 0x8D, 0x0D, 0xB0, 0x67, 0x69, 0x05] },
    Site { at: 0x3D7_7249, what: "queue base", bytes: &[0x48, 0x8D, 0x0D, 0xA0, 0x4D, 0x69, 0x05] },
    Site { at: 0x544_CB67, what: "queue base", bytes: &[0x48, 0x8D, 0x0D, 0x82, 0xF4, 0xFB, 0x03] },
    Site { at: 0x546_C69D, what: "queue base", bytes: &[0x48, 0x8D, 0x0D, 0x4C, 0xF9, 0xF9, 0x03] },
    Site { at: 0x547_BEA4, what: "queue base", bytes: &[0x48, 0x8D, 0x35, 0x45, 0x01, 0xF9, 0x03] },
    Site { at: 0x547_BEB7, what: "queue base", bytes: &[0x48, 0x8D, 0x15, 0x32, 0x01, 0xF9, 0x03] },
];

/// `lea [reg + before + 0x157E8]`: addresses `&queue[index] + 0x18` for backward field reads.
static PLUS_FIELD: [Site; 2] = [
    Site { at: 0x220_117A, what: "entry +0x18 address", bytes: &[0x48, 0x8D, 0xBC, 0x11, 0xE8, 0x57, 0x01, 0x00] },
    Site { at: 0x266_B925, what: "entry +0x18 address", bytes: &[0x4F, 0x8D, 0xAC, 0x02, 0xE8, 0x57, 0x01, 0x00] },
];

/// `lea [reg + before + 0x157D0]`: computes `&queue[index]` from the preceding pool base.
static PLUS: [Site; 7] = [
    Site { at: 0x10E_0D32, what: "entry address", bytes: &[0x4C, 0x8D, 0xAC, 0x11, 0xD0, 0x57, 0x01, 0x00] },
    Site { at: 0x10E_0D3A, what: "entry address", bytes: &[0x48, 0x8D, 0xAC, 0x10, 0xD0, 0x57, 0x01, 0x00] },
    Site { at: 0x25F_550E, what: "entry address", bytes: &[0x48, 0x8D, 0x94, 0x08, 0xD0, 0x57, 0x01, 0x00] },
    Site { at: 0x25F_5516, what: "entry address", bytes: &[0x49, 0x8D, 0x8C, 0x08, 0xD0, 0x57, 0x01, 0x00] },
    Site { at: 0x3D7_58FD, what: "entry address", bytes: &[0x48, 0x8D, 0x84, 0x08, 0xD0, 0x57, 0x01, 0x00] },
    Site { at: 0x3D7_7272, what: "entry address", bytes: &[0x4C, 0x8D, 0x8C, 0x0A, 0xD0, 0x57, 0x01, 0x00] },
    Site { at: 0x547_C0BB, what: "entry address", bytes: &[0x48, 0x8D, 0x84, 0x01, 0xD0, 0x57, 0x01, 0x00] },
];

/// `lea [entry + (-before) - 0x157D0]`: converts a queue pointer back into an offset.
static MINUS: [Site; 2] = [
    Site { at: 0x266_B8B0, what: "entry index", bytes: &[0x48, 0x8D, 0x84, 0x08, 0x30, 0xA8, 0xFE, 0xFF] },
    Site { at: 0x3D7_71D7, what: "entry index", bytes: &[0x48, 0x8D, 0x84, 0x08, 0x30, 0xA8, 0xFE, 0xFF] },
];

/// `mov r10d, [entry + before + 0x157DC]`: reads bucket `+0xC` field relative to `BEFORE`.
static FIELD_READ: Site = Site {
    at: 0x547_BFF3,
    what: "first bucket field",
    bytes: &[0x45, 0x8B, 0x94, 0x02, 0xDC, 0x57, 0x01, 0x00],
};

/// `mov r11d, [rip + disp32]`: reads entry 0's `+0xC` field (`+0x940BFFC`) directly.
static ENTRY0: Site = Site {
    at: 0x547_BF6C,
    what: "first entry field",
    bytes: &[0x44, 0x8B, 0x1D, 0x89, 0x00, 0xF9, 0x03],
};

/// `add reg, -0x157D0`: converts `queue_ptr - before` into a byte offset or index.
static ADD: [Site; 5] = [
    Site { at: 0x220_0F2F, what: "entry index", bytes: &[0x48, 0x81, 0xC7, 0x30, 0xA8, 0xFE, 0xFF] },
    Site { at: 0x3D7_58BD, what: "entry index", bytes: &[0x49, 0x81, 0xC0, 0x30, 0xA8, 0xFE, 0xFF] },
    Site { at: 0x3D7_58EA, what: "entry page count", bytes: &[0x41, 0x81, 0xC0, 0x30, 0xA8, 0xFE, 0xFF] },
    Site { at: 0x546_C604, what: "queue used pages", bytes: &[0x48, 0x81, 0xC1, 0x30, 0xA8, 0xFE, 0xFF] },
    Site { at: 0x547_BF84, what: "queue length", bytes: &[0x48, 0x81, 0xC1, 0x30, 0xA8, 0xFE, 0xFF] },
];

/// Returns `true` if the scene queue was relocated to the 4M-entry buffer.
#[allow(dead_code)]
pub fn relocated() -> bool {
    MOVED.load(Ordering::Acquire) != 0
}

/// Returns the active scene-queue base address (relocated buffer or stock `.data`).
#[allow(dead_code)]
pub fn queue(base: usize) -> usize {
    match MOVED.load(Ordering::Acquire) {
        0 => base + QUEUE,
        moved => moved,
    }
}

/// Restores stock retail instruction bytes inside `code` (a copy of the image
/// starting at RVA `start`) wherever [`install`] retargeted them.
#[allow(dead_code)]
pub fn as_shipped(start: usize, code: &mut [u8]) {
    if MOVED.load(Ordering::Acquire) != 0 {
        put_back(start, code);
    }
}

#[allow(dead_code)]
fn put_back(start: usize, code: &mut [u8]) {
    for site in sites() {
        let slice = site
            .at
            .checked_sub(start)
            .and_then(|at| code.get_mut(at..at + site.bytes.len()));
        if let Some(slice) = slice {
            slice.copy_from_slice(site.bytes);
        }
    }
}

fn sites() -> impl Iterator<Item = &'static Site> {
    BASE.iter()
        .chain(PLUS.iter())
        .chain(PLUS_FIELD.iter())
        .chain(MINUS.iter())
        .chain([&FIELD_READ, &ENTRY0])
        .chain(ADD.iter())
}

/// Instruction end address (`RIP` for RIP-relative encodings).
fn rip(base: usize, site: &Site) -> i64 {
    (base + site.at + site.bytes.len()) as i64
}

fn rewritten(site: &Site, field: usize, value: i64) -> Option<Vec<u8>> {
    let value = i32::try_from(value).ok()?;
    let mut code = site.bytes.to_vec();
    code[field..field + 4].copy_from_slice(&value.to_le_bytes());
    Some(code)
}

/// Builds all 47 retargeted instruction replacements for `new_base`, or `None`
/// if any signed 32-bit displacement/immediate overflows.
fn patches(base: usize, new_base: usize) -> Option<Vec<(&'static Site, Vec<u8>)>> {
    let before = (base + BEFORE) as i64;
    let new_base = new_base as i64;
    let mut out = Vec::with_capacity(47);
    for site in &BASE {
        out.push((site, rewritten(site, 3, new_base - rip(base, site))?));
    }
    for site in &PLUS {
        out.push((site, rewritten(site, 4, new_base - before)?));
    }
    for site in &PLUS_FIELD {
        out.push((site, rewritten(site, 4, new_base + 0x18 - before)?));
    }
    for site in &MINUS {
        out.push((site, rewritten(site, 4, before - new_base)?));
    }
    out.push((
        &FIELD_READ,
        rewritten(&FIELD_READ, 4, new_base + FIELD as i64 - before)?,
    ));
    out.push((
        &ENTRY0,
        rewritten(&ENTRY0, 3, new_base + FIELD as i64 - rip(base, &ENTRY0))?,
    ));
    for site in &ADD {
        out.push((site, rewritten(site, 3, before - new_base)?));
    }
    Some(out)
}

/// Aligned `[lowest, highest)` search range above the mapped image within `WINDOW`.
#[cfg(any(windows, test))]
fn above_window(base: usize, size: usize, len: usize) -> Option<(usize, usize)> {
    let lowest = base.checked_add(size)?.checked_next_multiple_of(ALIGN)?;
    let highest = base.checked_add(WINDOW)?;
    (highest.checked_sub(lowest)? >= len).then_some((lowest, highest))
}

/// Aligned `[lowest, highest)` search range below the mapped image within `WINDOW`.
#[cfg(any(windows, test))]
fn below_window(base: usize, len: usize) -> Option<(usize, usize)> {
    let highest = base & !(ALIGN - 1);
    let lowest = base.saturating_sub(WINDOW).max(ALIGN).checked_next_multiple_of(ALIGN)?;
    (highest.checked_sub(lowest)? >= len).then_some((lowest, highest))
}

#[cfg(windows)]
#[repr(C)]
#[allow(dead_code)]
struct MemoryBasicInformation {
    base_address: usize,
    allocation_base: usize,
    allocation_protect: u32,
    partition_id: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[cfg(all(windows, target_arch = "x86_64"))]
const _: () = assert!(size_of::<MemoryBasicInformation>() == 48);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(
        address: *const c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
    fn VirtualQuery(
        address: *const c_void,
        buffer: *mut MemoryBasicInformation,
        length: usize,
    ) -> usize;
}

#[cfg(windows)]
const MEM_COMMIT: u32 = 0x1000;
#[cfg(windows)]
const MEM_RESERVE: u32 = 0x2000;
#[cfg(windows)]
const MEM_RELEASE: u32 = 0x8000;
#[cfg(windows)]
const MEM_FREE: u32 = 0x1_0000;
#[cfg(windows)]
const PAGE_NOACCESS: u32 = 0x01;
#[cfg(windows)]
const PAGE_READWRITE: u32 = 0x04;

/// Scans `[lowest, highest)` using `VirtualQuery` for a free `ALIGN`-aligned span
/// of `len` bytes, reserves it (`MEM_RESERVE` / `PAGE_NOACCESS`), and commits it
/// (`MEM_COMMIT` / `PAGE_READWRITE`, demand-paged by Windows on first touch).
#[cfg(windows)]
fn reserve_in_window(lowest: usize, highest: usize, len: usize) -> Option<usize> {
    let mut cursor = lowest.checked_next_multiple_of(ALIGN)?;
    while cursor.checked_add(len).is_some_and(|end| end <= highest) {
        // SAFETY: `MemoryBasicInformation` is plain data and filled by `VirtualQuery`.
        let mut mbi: MemoryBasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: queries our own process virtual address space.
        let queried = unsafe {
            VirtualQuery(
                cursor as *const c_void,
                &mut mbi,
                size_of::<MemoryBasicInformation>(),
            )
        };
        if queried == 0 {
            break;
        }
        let region_end = mbi.base_address.saturating_add(mbi.region_size);
        if region_end <= cursor {
            break;
        }
        if mbi.state == MEM_FREE {
            let mut candidate = cursor.checked_next_multiple_of(ALIGN)?;
            while candidate
                .checked_add(len)
                .is_some_and(|end| end <= region_end && end <= highest)
            {
                // SAFETY: reserving a fresh private region at a free aligned address.
                let reserved = unsafe {
                    VirtualAlloc(
                        candidate as *const c_void,
                        len,
                        MEM_RESERVE,
                        PAGE_NOACCESS,
                    )
                };
                if !reserved.is_null() {
                    let at = reserved as usize;
                    let in_bounds = at.is_multiple_of(ALIGN)
                        && at >= lowest
                        && at.checked_add(len).is_some_and(|end| end <= highest);
                    if !in_bounds {
                        // SAFETY: `reserved` was just returned by `VirtualAlloc(MEM_RESERVE)`.
                        unsafe {
                            VirtualFree(reserved, 0, MEM_RELEASE);
                        }
                    } else {
                        // SAFETY: committing our freshly reserved region read-write.
                        let committed = unsafe {
                            VirtualAlloc(reserved, len, MEM_COMMIT, PAGE_READWRITE)
                        };
                        if !committed.is_null() {
                            return Some(at);
                        }
                        // Commit failed (e.g. pagefile commit limit): release and stop scanning.
                        // SAFETY: `reserved` was just returned by `VirtualAlloc(MEM_RESERVE)`.
                        unsafe {
                            VirtualFree(reserved, 0, MEM_RELEASE);
                        }
                        return None;
                    }
                }
                let Some(next) = candidate.checked_add(ALIGN) else {
                    break;
                };
                candidate = next;
            }
        }
        let Some(next) = region_end.checked_next_multiple_of(ALIGN) else {
            break;
        };
        cursor = next;
    }
    None
}

#[cfg(windows)]
fn reserve_near(base: usize, size: usize, len: usize) -> Option<usize> {
    above_window(base, size, len)
        .and_then(|(lo, hi)| reserve_in_window(lo, hi, len))
        .or_else(|| below_window(base, len).and_then(|(lo, hi)| reserve_in_window(lo, hi, len)))
}

#[cfg(not(windows))]
fn reserve_near(_base: usize, _size: usize, _len: usize) -> Option<usize> {
    None
}

#[cfg(windows)]
fn release(at: usize) {
    // SAFETY: `at` is the base returned by `VirtualAlloc(MEM_RESERVE)` in `reserve_in_window`.
    unsafe {
        VirtualFree(at as *mut c_void, 0, MEM_RELEASE);
    }
}

#[cfg(not(windows))]
fn release(_at: usize) {}

/// Relocates the title's scene queue (`+0x940BFF0`, 47,500 entries) to a 128 MiB
/// (`4 << 20` entries) demand-paged Windows buffer within 32-bit displacement
/// reach of the mapped retail `1.0.2.1` image.
///
/// Gated by `VICTORY_SCENE_POOL_4M` (default ON; set `0` to disable). Fails
/// closed without modifying the image if any of the 47 sites differs, if no
/// near 128 MiB window is available, or if `VICTORY_INSTANCE_LIST_GUARD=1` is
/// explicitly enabled.
///
/// # Safety
/// `base..base + size` must be the mapped title image for `hash`, stay mapped
/// for the lifetime of the process, and no title thread may be executing yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !env_enabled_by_default("VICTORY_SCENE_POOL_4M") {
        tracing::info!("scene queue: 4M relocation disabled by VICTORY_SCENE_POOL_4M=0");
        return;
    }
    if !is_retail_1021(hash) {
        tracing::debug!("scene queue: unavailable for this build");
        return;
    }
    if std::env::var_os("VICTORY_INSTANCE_LIST_GUARD").is_some_and(|v| v == "1") {
        tracing::warn!(
            "scene queue: deferred to VICTORY_INSTANCE_LIST_GUARD=1 (which guards the stock \
             +0x940bff0..+0x957f170 span); unset VICTORY_INSTANCE_LIST_GUARD to use the 4M pool"
        );
        return;
    }
    if !within(size, BEFORE, GAP)
        || !within(size, QUEUE, 47_500 * ENTRY)
        || !within(size, CURSOR, size_of::<usize>())
    {
        tracing::warn!(size = format_args!("{size:#x}"), "scene queue: data layout outside image; skipped");
        return;
    }

    // Validate all 47 code sites before reserving 128 MiB or writing a single byte.
    for site in sites() {
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, site.at, site.bytes) } {
            tracing::warn!(
                at = format_args!("{:#x}", site.at),
                what = site.what,
                "scene queue: not moved, retail bytes differ"
            );
            return;
        }
    }

    let Some(new_base) = reserve_near(base, size, BYTES) else {
        tracing::warn!(
            bytes = format_args!("{BYTES:#x}"),
            "scene queue: not moved, no 128 MiB window available within 32-bit reach of image"
        );
        return;
    };
    let Some(writes) = patches(base, new_base) else {
        tracing::warn!(
            new_base = format_args!("{new_base:#x}"),
            "scene queue: not moved, a displacement is out of 32-bit reach"
        );
        release(new_base);
        return;
    };

    let mut applied = 0usize;
    for (site, code) in &writes {
        // SAFETY: every site was verified above against the idle mapped image.
        if let Err(error) = unsafe { victory_loader::patch(base + site.at, site.bytes, code) } {
            let mut all_reverted = true;
            for (prev_site, prev_code) in writes[..applied].iter().rev() {
                // SAFETY: rolling back patches we just applied on idle code.
                if let Err(revert_err) =
                    unsafe { victory_loader::patch(base + prev_site.at, prev_code, prev_site.bytes) }
                {
                    all_reverted = false;
                    tracing::error!(
                        at = format_args!("{:#x}", prev_site.at),
                        what = prev_site.what,
                        %revert_err,
                        "scene queue: rollback failed; leaving relocated buffer mapped"
                    );
                }
            }
            if all_reverted {
                release(new_base);
            }
            tracing::warn!(
                at = format_args!("{:#x}", site.at),
                what = site.what,
                %error,
                "scene queue: patch failed, rolled back"
            );
            return;
        }
        applied += 1;
    }

    MOVED.store(new_base, Ordering::Release);
    tracing::info!(
        from = format_args!("{:#x}", base + QUEUE),
        to = format_args!("{new_base:#x}"),
        entries = ENTRIES,
        size_mb = BYTES >> 20,
        references = applied,
        "scene queue: relocated to 4M-entry demand-paged pool"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch_util::RETAIL_1021;

    fn disp32(code: &[u8], field: usize) -> i64 {
        i64::from(i32::from_le_bytes(
            code[field..field + 4].try_into().unwrap(),
        ))
    }

    fn verify_retargeted(base: usize, new_base: usize) {
        let expected_count =
            BASE.len() + PLUS.len() + PLUS_FIELD.len() + MINUS.len() + 2 + ADD.len();
        assert_eq!(expected_count, 47);

        let moved = patches(base, new_base).expect("relocated queue is in 32-bit reach");
        assert_eq!(moved.len(), expected_count);

        let before = (base + BEFORE) as i64;
        let target = new_base as i64;
        for (site, code) in moved {
            assert_eq!(code.len(), site.bytes.len());
            assert_ne!(code, site.bytes, "nothing changed at {:#x}", site.at);
            let field = code.len() - 4;
            assert_eq!(
                &code[..field],
                &site.bytes[..field],
                "opcode altered at {:#x}",
                site.at
            );
            let d = disp32(&code, field);
            if BASE.iter().any(|s| s.at == site.at) {
                assert_eq!(rip(base, site) + d, target, "BASE at {:#x}", site.at);
            } else if site.at == ENTRY0.at {
                assert_eq!(rip(base, site) + d, target + FIELD as i64, "ENTRY0");
            } else if PLUS.iter().any(|s| s.at == site.at) {
                assert_eq!(before + d, target, "PLUS at {:#x}", site.at);
            } else if PLUS_FIELD.iter().any(|s| s.at == site.at) {
                assert_eq!(before + d, target + 0x18, "PLUS_FIELD at {:#x}", site.at);
            } else if site.at == FIELD_READ.at {
                assert_eq!(before + d, target + FIELD as i64, "FIELD_READ");
            } else if MINUS.iter().any(|s| s.at == site.at) || ADD.iter().any(|s| s.at == site.at) {
                assert_eq!((target - before) + d, 0, "MINUS/ADD at {:#x}", site.at);
                // Site 0x3D7_58EA is 32-bit `add r8d, imm32`; verify mod-2^32 cancellation.
                if site.at == 0x3D7_58EA {
                    let cursor = (new_base + 123_456 * ENTRY) as u32;
                    let diff = cursor
                        .wrapping_sub((base + BEFORE) as u32)
                        .wrapping_add(d as u32);
                    assert_eq!(diff, (123_456 * ENTRY) as u32);
                }
            } else {
                panic!("unclassified site {:#x}", site.at);
            }
        }
    }

    #[test]
    fn patches_retarget_every_site_above_below_and_preserve_stock_identity() {
        let base = 0x7FF7_0000_0000usize;
        let identity = patches(base, base + QUEUE).expect("stock queue is in reach");
        assert_eq!(identity.len(), 47);
        for (site, code) in identity {
            assert_eq!(code, site.bytes, "identity mismatch at {:#x}", site.at);
        }

        // Above the image (near start and upper window edge) and below (near and lower edge).
        verify_retargeted(base, base + 0x1000_0000);
        verify_retargeted(base, base + WINDOW - BYTES);
        verify_retargeted(base, base - 0x1000_0000);
        verify_retargeted(base, base - WINDOW);
    }

    #[test]
    fn patches_reject_out_of_reach_targets() {
        let base = 0x7FF7_0000_0000usize;
        assert!(patches(base, base + 0x8100_0000).is_none());
        assert!(patches(base, base - 0x8000_0000).is_none());
    }

    #[test]
    fn reserve_windows_respect_alignment_and_reach_bounds() {
        let base = 0x7FF7_1000_0000usize;
        let size = 0x0B00_0000usize;
        let (a_lo, a_hi) = above_window(base, size, BYTES).expect("above window");
        assert!(a_lo.is_multiple_of(ALIGN));
        assert!(a_lo >= base + size);
        assert!(a_hi - a_lo >= BYTES);
        assert!(patches(base, a_lo).is_some());
        assert!(patches(base, a_hi - BYTES).is_some());

        let (b_lo, b_hi) = below_window(base, BYTES).expect("below window");
        assert!(b_lo.is_multiple_of(ALIGN));
        assert!(b_hi <= base);
        assert!(b_hi - b_lo >= BYTES);
        assert!(patches(base, b_lo).is_some());
        assert!(patches(base, b_hi - BYTES).is_some());

        assert!(above_window(base, usize::MAX, BYTES).is_none());
        assert!(below_window(0x1000, BYTES).is_none());
    }

    #[test]
    fn put_back_restores_patched_instructions_in_code_slice() {
        let base = 0x7FF7_0000_0000usize;
        let site = &BASE[0];
        let moved = patches(base, base + 0x1000_0000).unwrap();
        let (_, patched_bytes) = moved.iter().find(|(s, _)| s.at == site.at).unwrap();
        let mut buf = patched_bytes.clone();
        assert_ne!(buf.as_slice(), site.bytes);
        put_back(site.at, &mut buf);
        assert_eq!(buf.as_slice(), site.bytes);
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
        assert!(!relocated());
    }

    #[cfg(windows)]
    #[test]
    fn windows_reserve_commit_and_release_round_trips_aligned_buffer() {
        let anchor = windows_reserve_commit_and_release_round_trips_aligned_buffer as *const () as usize;
        let len = ALIGN; // 1 MiB keeps test commit footprint tiny while exercising full Win32 flow.
        let at = reserve_near(anchor, ALIGN, len).expect("free 1 MiB aligned window near test code");
        assert!(at.is_multiple_of(ALIGN));
        assert!(at.abs_diff(anchor) <= WINDOW);
        // SAFETY: `at..at + len` is our freshly committed `PAGE_READWRITE` buffer.
        unsafe {
            let slice = std::slice::from_raw_parts_mut(at as *mut u8, len);
            assert_eq!(slice[0], 0);
            assert_eq!(slice[len - 1], 0);
            slice[0] = 0x5A;
            slice[len - 1] = 0xA5;
            assert_eq!(slice[0], 0x5A);
            assert_eq!(slice[len - 1], 0xA5);
        }
        release(at);
    }
}
