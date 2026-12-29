//! Shared near-stub placement, byte/BLAKE3 verification, and environment switch
//! helpers for retail `1.0.2.1` title patches in `apps/victory`.
//!
//! `victory_loader::call_stub` is sized for short (`<= 48` byte) stubs and always
//! writes a `call rel32`; several retail patches need larger stubs (up to ~80 B)
//! or a `jmp rel32` into a stub that returns via an absolute jump. This module
//! allocates executable near pages via `victory_loader::near_data` +
//! `VirtualProtect` (`PAGE_EXECUTE_READ`) so every hook compiles independently
//! with no cross-crate API changes.

use std::sync::Mutex;

/// BLAKE3 hex digest of the verified Xbox Series X|S retail `1.0.2.1` image.
pub(crate) const RETAIL_1021: &str =
    "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// `true` when `hash` is the verified retail `1.0.2.1` executable.
pub(crate) fn is_retail_1021(hash: &str) -> bool {
    RETAIL_1021.eq_ignore_ascii_case(hash)
}

/// Default-ON environment switch: returns `false` only when set to `0`, `off`,
/// `false`, or `no` (case-insensitive, trimmed).
pub(crate) fn env_enabled_by_default(name: &str) -> bool {
    env_enabled_by_default_val(std::env::var(name).ok().as_deref())
}

pub(crate) fn env_enabled_by_default_val(val: Option<&str>) -> bool {
    !val.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// Default-OFF environment switch: returns `true` only when set to `1`, `on`,
/// `true`, or `yes` (case-insensitive, trimmed).
pub(crate) fn env_asked(name: &str) -> bool {
    env_asked_val(std::env::var(name).ok().as_deref())
}

pub(crate) fn env_asked_val(val: Option<&str>) -> bool {
    val.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

/// Checks whether `[rva, rva + len)` lies inside `0..size`.
#[inline]
pub(crate) fn within(size: usize, rva: usize, len: usize) -> bool {
    rva.checked_add(len).is_some_and(|end| end <= size)
}

/// Checks exact bytes at `base + rva` inside `base..base + size`.
///
/// # Safety
/// `base..base + size` must be mapped and readable.
pub(crate) unsafe fn holds(base: usize, size: usize, rva: usize, expected: &[u8]) -> bool {
    if !within(size, rva, expected.len()) {
        return false;
    }
    let at = base + rva;
    // SAFETY: bounds checked above against caller's mapped image.
    let live = unsafe { std::slice::from_raw_parts(at as *const u8, expected.len()) };
    live == expected || victory_loader::title_code_before_tls(at, live) == expected
}

/// Checks the BLAKE3 hex digest of `len` bytes at `base + rva` inside `base..base + size`.
///
/// # Safety
/// `base..base + size` must be mapped and readable.
pub(crate) unsafe fn matches_blake3(
    base: usize,
    size: usize,
    rva: usize,
    len: usize,
    expected_hex: &str,
) -> bool {
    if !within(size, rva, len) {
        return false;
    }
    let at = base + rva;
    // SAFETY: bounds checked above against caller's mapped image.
    let live = unsafe { std::slice::from_raw_parts(at as *const u8, len) };
    blake3::hash(live).to_hex().as_str().eq_ignore_ascii_case(expected_hex)
        || blake3::hash(&victory_loader::title_code_before_tls(at, live))
            .to_hex()
            .as_str()
            .eq_ignore_ascii_case(expected_hex)
}

/// FNV-1a 64-bit hash for compact region verification.
pub(crate) fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Checks the 64-bit FNV-1a hash of `len` bytes at `base + rva`.
///
/// # Safety
/// `base..base + size` must be mapped and readable.
pub(crate) unsafe fn matches_fnv64(
    base: usize,
    size: usize,
    rva: usize,
    len: usize,
    expected: u64,
) -> bool {
    if !within(size, rva, len) {
        return false;
    }
    let at = base + rva;
    // SAFETY: bounds checked above against caller's mapped image.
    let live = unsafe { std::slice::from_raw_parts(at as *const u8, len) };
    fnv64(live) == expected || fnv64(&victory_loader::title_code_before_tls(at, live)) == expected
}

/// 14-byte position-independent `jmp [rip+0]; dq target`.
pub(crate) fn absolute_jump(target: usize) -> [u8; 14] {
    let mut out = [0u8; 14];
    out[..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    out[6..].copy_from_slice(&(target as u64).to_le_bytes());
    out
}

const PAGE_SIZE: usize = 0x1000;
/// Maximum distance between a cached stub page and a new call/jump site so `rel32` always fits.
const REACH: usize = 0x6000_0000;

static STUB_PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualProtect(
        address: *const std::ffi::c_void,
        size: usize,
        new_protect: u32,
        old_protect: *mut u32,
    ) -> i32;
    fn FlushInstructionCache(
        process: *mut std::ffi::c_void,
        base: *const std::ffi::c_void,
        size: usize,
    ) -> i32;
    fn GetCurrentProcess() -> *mut std::ffi::c_void;
}

#[cfg(windows)]
const PAGE_EXECUTE_READ: u32 = 0x20;
#[cfg(windows)]
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

/// Allocates and commits executable machine code `stub` within 32-bit relative reach of `near_target`.
/// Returns the address of the placed stub.
pub(crate) fn place_near_stub(near_target: usize, stub: &[u8]) -> Result<usize, String> {
    if stub.is_empty() || stub.len() > PAGE_SIZE {
        return Err(format!("stub length {} out of range", stub.len()));
    }
    let aligned_len = stub.len().next_multiple_of(16);
    let mut pages = STUB_PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let index = match pages
        .iter()
        .position(|&(page, used)| page.abs_diff(near_target) <= REACH && used + aligned_len <= PAGE_SIZE)
    {
        Some(i) => i,
        None => {
            let page = victory_loader::near_data(near_target, PAGE_SIZE)
                .map_err(|e| format!("no near stub page: {e}"))?;
            pages.push((page, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let at = page + used;
    #[cfg(windows)]
    {
        // SAFETY: `page` is our own 4 KiB page allocated by `near_data`; we mark it RWX briefly
        // while copying the stub, then lock it to RX and flush the instruction cache.
        unsafe {
            let mut old = 0u32;
            if VirtualProtect(page as *const _, PAGE_SIZE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                return Err(format!("VirtualProtect(RWX) failed on stub page {page:#x}"));
            }
            std::ptr::copy_nonoverlapping(stub.as_ptr(), at as *mut u8, stub.len());
            if VirtualProtect(page as *const _, PAGE_SIZE, PAGE_EXECUTE_READ, &mut old) == 0 {
                return Err(format!("VirtualProtect(RX) failed on stub page {page:#x}"));
            }
            FlushInstructionCache(GetCurrentProcess(), at as *const _, stub.len());
        }
        pages[index].1 = used + aligned_len;
        Ok(at)
    }
    #[cfg(not(windows))]
    {
        let _ = (at, pages, index, aligned_len);
        Err("near stub placement is Windows-only".into())
    }
}

/// Replaces `len` bytes (`>= 5`) at `target` (verified by `old`) with `opcode` (`0xE8` call or
/// `0xE9` jmp) to `stub` placed in an executable near page, padding trailing bytes with `pad`
/// (`0x90` NOP for call stubs or `0xCC` INT3 for jump stubs).
///
/// # Safety
/// `target..target + old.len()` must be idle mapped code whose bytes match `old`, with no branch
/// landing past the first byte, and `stub` must respect the register/stack contract at `target`.
unsafe fn patch_near_branch(
    target: usize,
    old: &[u8],
    stub: &[u8],
    opcode: u8,
    pad: u8,
) -> Result<(), String> {
    if old.len() < 5 {
        return Err(format!("displaced length {} < 5", old.len()));
    }
    // Check before allocating a stub slot.
    // SAFETY: caller guarantees mapped readable code.
    if unsafe { std::slice::from_raw_parts(target as *const u8, old.len()) } != old {
        return Err(format!("code mismatch at {target:#x}"));
    }
    let at = place_near_stub(target, stub)?;
    let rel = i32::try_from(at as i64 - (target + 5) as i64)
        .map_err(|_| format!("stub {at:#x} out of rel32 reach from {target:#x}"))?;
    let mut new = vec![pad; old.len()];
    new[0] = opcode;
    new[1..5].copy_from_slice(&rel.to_le_bytes());
    // SAFETY: verified above, idle image, valid replacement branch.
    unsafe { victory_loader::patch(target, old, &new) }.map_err(|e| e.to_string())
}

/// Places `stub` (arbitrary size `<= 4096`, ending in `ret`) in a near RX page and overwrites
/// `old` at `target` with `call rel32` + `nop` padding.
///
/// # Safety
/// As [`patch_near_branch`].
pub(crate) unsafe fn call_near_stub(target: usize, old: &[u8], stub: &[u8]) -> Result<(), String> {
    // SAFETY: forwarded from caller.
    unsafe { patch_near_branch(target, old, stub, 0xE8, 0x90) }
}

/// Places `stub` (arbitrary size `<= 4096`, ending in absolute jump(s) back into the image) in a
/// near RX page and overwrites `old` at `target` with `jmp rel32` + `int3` padding.
///
/// # Safety
/// As [`patch_near_branch`].
pub(crate) unsafe fn jump_near_stub(target: usize, old: &[u8], stub: &[u8]) -> Result<(), String> {
    // SAFETY: forwarded from caller.
    unsafe { patch_near_branch(target, old, stub, 0xE9, 0xCC) }
}

/// Places `stub` in a near RX page and overwrites `len` bytes at `target` (verified by
/// `expected_blake3`) with `jmp rel32` + `int3` padding.
///
/// # Safety
/// `target..target + len` must be idle mapped code matching `expected_blake3`, with no branch
/// targeting past byte 0, and `stub` must satisfy the register/stack contract at `target`.
pub(crate) unsafe fn jump_near_stub_blake3(
    target: usize,
    len: usize,
    expected_blake3: &str,
    stub: &[u8],
) -> Result<(), String> {
    if len < 5 {
        return Err(format!("displaced length {len} < 5"));
    }
    // SAFETY: caller guarantees mapped readable code.
    let slice = unsafe { std::slice::from_raw_parts(target as *const u8, len) };
    let matches_live = blake3::hash(slice)
        .to_hex()
        .as_str()
        .eq_ignore_ascii_case(expected_blake3);
    let matches_pre_tls = !matches_live
        && blake3::hash(&victory_loader::title_code_before_tls(target, slice))
            .to_hex()
            .as_str()
            .eq_ignore_ascii_case(expected_blake3);
    if !matches_live && !matches_pre_tls {
        return Err(format!("BLAKE3 mismatch at {target:#x}"));
    }
    let old = slice.to_vec();
    // SAFETY: `old` is the exact verified bytes currently at `target`.
    unsafe { jump_near_stub(target, &old, stub) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_helpers_parse_default_on_and_opt_in_values() {
        assert!(env_enabled_by_default_val(None));
        assert!(env_enabled_by_default_val(Some("1")));
        assert!(env_enabled_by_default_val(Some("true")));
        assert!(!env_enabled_by_default_val(Some("0")));
        assert!(!env_enabled_by_default_val(Some(" OFF ")));
        assert!(!env_enabled_by_default_val(Some("false")));
        assert!(!env_enabled_by_default_val(Some("No")));

        assert!(!env_asked_val(None));
        assert!(!env_asked_val(Some("0")));
        assert!(!env_asked_val(Some("off")));
        assert!(env_asked_val(Some("1")));
        assert!(env_asked_val(Some(" true ")));
        assert!(env_asked_val(Some("YES")));
        assert!(env_asked_val(Some("on")));
    }

    #[test]
    fn absolute_jump_encodes_rip_indirect_target() {
        let target = 0x1234_5678_9ABC_DEF0usize;
        let jmp = absolute_jump(target);
        assert_eq!(&jmp[..6], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(jmp[6..14].try_into().unwrap()), target as u64);
    }
}
