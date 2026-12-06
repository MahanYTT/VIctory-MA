//! Detours: our code in place of a title function, which stays callable.
//!
//! Ported from `gamingwithhomie/larp` (`crates/larp-loader/src/detour.rs`,
//! GPL-3.0-or-later).
//!
//! ```text
//! function:  jmp relay              ; E9 rel32, over its first instructions
//! relay:     jmp [rip+0]; <hook>    ; FF 25 00000000, imm64
//! original:  <the instructions the jump displaced>
//!            jmp [rip+0]; <function + their length>
//! ```
//!
//! The relay and the copy lie in a page of ours within reach of a 32-bit
//! jump of the function (via [`crate::tls::near`]); the hook may lie
//! anywhere. Calling `original` runs the function as it was: no register is
//! touched on either way, and from the end of the displaced instructions on
//! the function's frame and unwind data are its own.
//!
//! shortcut: there is no instruction decoder here. The caller names the
//! displaced bytes (whole instructions, five bytes or more, for the one
//! build the hook targets), and they are verified against the mapped image
//! before anything is written so another build is refused safely.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `jmp [rip+0]`, followed by an 8-byte absolute target address.
const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
/// The most bytes a detour displaces: a five-byte jump can end inside an
/// instruction of up to fifteen bytes.
const MAX_DISPLACED: usize = 19;
/// One detour's room in a page: relay, displaced copy, and jump back.
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
/// Maximum distance from a target function to reuse an existing relay page.
const REACH: usize = 0x6000_0000;

/// Our relay pages and bytes used inside each.
static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Failure while validating or placing a checked function detour.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DetourError {
    #[error("a detour displaces 5 to {MAX_DISPLACED} bytes, not {0}")]
    Length(usize),
    #[error("a displacement at {0} is not inside the displaced bytes")]
    Displacement(usize),
    #[error("the code at {0:#x} is not the code the hook was written for")]
    OtherCode(usize),
    #[error("no free page near {0:#x}")]
    NoRoom(usize),
    #[error("{0:#x} is out of reach of a 32-bit displacement")]
    Reach(usize),
    #[error("the code at {0:#x} cannot be made writable")]
    Protect(usize),
}

/// Puts `hook` in place of the function at `target`, whose first bytes must
/// match `displaced`, and stores in `original` a callable trampoline for the
/// original function before patching `target`. `rip_relative` holds the byte
/// offsets within `displaced` of 32-bit RIP-relative displacements to rebase.
/// On error `target` is untouched.
///
/// # Safety
/// `target` is the start of a function in mapped code whose first
/// `displaced.len()` bytes are whole instructions with no relative branch and
/// no internal jump target; `hook` matches the function's calling contract and
/// lives for the process; no thread is currently executing those bytes (install
/// detours before starting the title).
pub unsafe fn detour(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at.saturating_add(4) > len) {
        return Err(DetourError::Displacement(at));
    }
    // SAFETY: mapped code, by caller's contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::OtherCode(target));
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves = |&(page, used): &(usize, usize)| {
        page.abs_diff(target) <= REACH && used + SLOT <= PAGE
    };
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: our relay page is kept executable once written, then `target`'s
    // first `len` bytes are made writable briefly, patched, restored, and flushed.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        pages[index].1 = used + SLOT;
        original.store(copy, Ordering::Release);

        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    tracing::trace!(
        target = format_args!("{target:#x}"),
        relay = format_args!("{relay:#x}"),
        hook = format_args!("{hook:#x}"),
        "detour: placed"
    );
    Ok(())
}

/// Replaces the function at `target` outright with `hook` without creating an
/// original-function trampoline (`expected` may contain short branches such as
/// `74 xx` because displaced bytes are verified and overwritten, never copied).
///
/// # Safety
/// `target` is the start of a function in mapped code whose first
/// `expected.len()` bytes (`>= 5`) match `expected`; `hook` matches the
/// function's calling contract and lives for the process; no thread is
/// executing those bytes yet.
pub unsafe fn replace(
    target: usize,
    expected: &[u8],
    hook: usize,
) -> Result<(), DetourError> {
    let len = expected.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    // SAFETY: mapped code, by caller's contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != expected {
        return Err(DetourError::OtherCode(target));
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let relay_slot = JUMP_LEN.next_multiple_of(16);
    let serves = |&(page, used): &(usize, usize)| {
        page.abs_diff(target) <= REACH && used + relay_slot <= PAGE
    };
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let mut code = [0u8; JUMP_LEN];
    code[..JUMP.len()].copy_from_slice(&JUMP);
    code[JUMP.len()..].copy_from_slice(&(hook as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: writes relay jump into our executable page and patches `target`.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        pages[index].1 = used + relay_slot;

        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DetourError, detour};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };

    static ORIG: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn add_hook(x: u32) -> u32 {
        let f: extern "system" fn(u32) -> u32 =
            // SAFETY: trampoline written by `detour` before redirecting the target.
            unsafe { std::mem::transmute(ORIG.load(Ordering::Acquire)) };
        f(x) + 100
    }

    #[test]
    fn rejects_invalid_lengths_displacements_and_mismatched_bytes() {
        let bytes = [0x90u8; 8];
        let orig = AtomicUsize::new(0);
        // SAFETY: `bytes` is readable for 8 bytes; rejected before any write.
        unsafe {
            assert_eq!(
                detour(bytes.as_ptr() as usize, &[0x90; 4], &[], 0, &orig),
                Err(DetourError::Length(4))
            );
            assert_eq!(
                detour(bytes.as_ptr() as usize, &[0x90; 6], &[3], 0, &orig),
                Err(DetourError::Displacement(3))
            );
            assert_eq!(
                detour(bytes.as_ptr() as usize, &[0xCC; 6], &[], 0, &orig),
                Err(DetourError::OtherCode(bytes.as_ptr() as usize))
            );
        }
        assert_eq!(orig.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn detours_live_function_and_preserves_original_trampoline() {
        // `mov eax, ecx; nop; nop; nop; add eax, 7; ret`
        const STUB: [u8; 9] = [0x89, 0xC8, 0x90, 0x90, 0x90, 0x83, 0xC0, 0x07, 0xC3];
        // SAFETY: private executable test page, freed before return.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            ) as *mut u8;
            assert!(!page.is_null());
            std::ptr::copy_nonoverlapping(STUB.as_ptr(), page, STUB.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(page.cast(), 0x1000, PAGE_EXECUTE_READ, &mut old), 0);
            let func: extern "system" fn(u32) -> u32 = std::mem::transmute(page);
            assert_eq!(func(5), 12);

            detour(page as usize, &STUB[..5], &[], add_hook as *const () as usize, &ORIG)
                .expect("detour install");
            assert_eq!(func(5), 112);

            VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
    }
}
