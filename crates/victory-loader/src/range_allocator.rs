//! The title's 16-bit-indexed range allocator (array at +0x908f020, slots
//! at +0x908eff0; game_scarlett_master.exe 1.0.2.1, image offsets): two
//! load-time patches for the long-session hang and -1 link crash.
//!
//! - +0xbc0380 checks a slot's A/B sizes without holding the allocator's
//!   recursive lock (+0x76b8e70, taken via +0x4b40 and released via
//!   +0x4d9dab0), then calls slot_free_a/slot_alloc_a (+0xbc04d0/+0xbc0530)
//!   and slot_free_b/slot_alloc_b (+0xbc05b0/+0xbc0670), each locking and
//!   unlocking around itself, and tail-calls +0xbc0750 (which also reads the
//!   slot before locking). Two workers racing on the same slot can both fail
//!   the size check and overwrite a live node in place, breaking the doubly
//!   linked lists into a cycle (watchdog hang at +0x2215c35) or a dangling -1
//!   link. Wrapping +0xbc0380 with +0x76b8e70 holds the lock across the whole
//!   sequence.
//! - +0xad52d0 (`is_free_node`) checks `cx >= [+0x908f02e]` and
//!   `cx != [+0x908f030]` and `cx != [+0x908f032]`, so 0xffff (-1) passes.
//!   Changing `je` (0x74) at +0xad52e2 to `jbe` (0x76) makes any index
//!   `>= [+0x908f030]` return false.

#[cfg(windows)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// Slot ensure/resize entry point at +0xbc0380: 15-byte prologue signature
/// (no RIP-relative instructions).
#[cfg(windows)]
const SLOT_ENSURE: usize = 0xbc_0380;
#[cfg(windows)]
const SLOT_ENSURE_PROLOGUE: [u8; 15] = [
    0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x41, 0x8b, 0x68, 0x04, 0x4c, 0x89, 0xc7,
];

/// Recursive critical section guarding the range allocator and its
/// lock/unlock helpers.
#[cfg(windows)]
const LOCK_OBJ: usize = 0x76b_8e70;
#[cfg(windows)]
const LOCK_FN: usize = 0x4b40;
#[cfg(windows)]
const UNLOCK_FN: usize = 0x4d9_dab0;

/// Sentinel comparison inside `is_free_node` at +0xad52db (`je` -> `jbe`).
#[cfg(windows)]
const IS_FREE_NODE_HEAD_A_AT: usize = 0xad_52db;
#[cfg(any(windows, test))]
const IS_FREE_NODE_HEAD_A_BYTES: [u8; 9] =
    [0x66, 0x39, 0x0d, 0x4e, 0x9d, 0x5b, 0x08, 0x74, 0x0a];
#[cfg(any(windows, test))]
const IS_FREE_NODE_HEAD_A_FIXED: [u8; 9] =
    [0x66, 0x39, 0x0d, 0x4e, 0x9d, 0x5b, 0x08, 0x76, 0x0a];

#[cfg(windows)]
type SlotEnsureFn = unsafe extern "system" fn(usize, u32, usize) -> usize;
#[cfg(windows)]
type LockFn = unsafe extern "system" fn(usize);

#[cfg(windows)]
static BASE: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
unsafe extern "system" fn wrapped_slot_ensure(this: usize, size: u32, slot: usize) -> usize {
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: `BASE` and `TRAMPOLINE` are initialized before the hook is
    // installed, and the target addresses were verified against the title image.
    unsafe {
        let lock: LockFn = std::mem::transmute(base + LOCK_FN);
        let unlock: LockFn = std::mem::transmute(base + UNLOCK_FN);
        let orig: SlotEnsureFn = std::mem::transmute(TRAMPOLINE.load(Ordering::Relaxed));
        let lock_obj = base + LOCK_OBJ;
        lock(lock_obj);
        let ret = orig(this, size, slot);
        unlock(lock_obj);
        ret
    }
}

#[cfg(any(windows, test))]
fn jump_bytes(to: usize) -> [u8; 14] {
    let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    j[6..].copy_from_slice(&(to as u64).to_le_bytes());
    j
}

#[cfg(windows)]
unsafe fn hook_slot_ensure(base: usize, size: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if SLOT_ENSURE + SLOT_ENSURE_PROLOGUE.len() > size
        || LOCK_OBJ + 32 > size
        || LOCK_FN + 16 > size
        || UNLOCK_FN + 16 > size
    {
        return;
    }

    let at = base + SLOT_ENSURE;
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, SLOT_ENSURE_PROLOGUE.len()) };
    if found != SLOT_ENSURE_PROLOGUE {
        tracing::warn!(
            site = format_args!("{:#x}", SLOT_ENSURE),
            "range allocator: slot ensure not hooked, unexpected bytes (another build?)"
        );
        return;
    }

    // SAFETY: fresh writable page for the displaced prologue + jump back, switched to RX below.
    let trampoline = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    }
    .cast::<u8>();
    if trampoline.is_null() {
        tracing::warn!("range allocator: VirtualAlloc for trampoline failed");
        return;
    }

    let mut tramp_old = 0;
    // SAFETY: `trampoline` is a fresh allocation we own exclusively.
    let tramp_ok = unsafe {
        std::ptr::copy_nonoverlapping(
            SLOT_ENSURE_PROLOGUE.as_ptr(),
            trampoline,
            SLOT_ENSURE_PROLOGUE.len(),
        );
        let back = jump_bytes(at + SLOT_ENSURE_PROLOGUE.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            trampoline.add(SLOT_ENSURE_PROLOGUE.len()),
            back.len(),
        );
        let ok = VirtualProtect(trampoline.cast(), 64, PAGE_EXECUTE_READ, &mut tramp_old) != 0;
        if ok {
            FlushInstructionCache(
                GetCurrentProcess(),
                trampoline.cast(),
                SLOT_ENSURE_PROLOGUE.len() + back.len(),
            );
        } else {
            VirtualFree(trampoline.cast(), 0, MEM_RELEASE);
        }
        ok
    };
    if !tramp_ok {
        tracing::warn!("range allocator: VirtualProtect for trampoline failed");
        return;
    }

    BASE.store(base, Ordering::Relaxed);
    TRAMPOLINE.store(trampoline as usize, Ordering::Relaxed);

    let mut patch = [0x90u8; SLOT_ENSURE_PROLOGUE.len()];
    patch[..14].copy_from_slice(&jump_bytes(
        wrapped_slot_ensure as unsafe extern "system" fn(usize, u32, usize) -> usize as usize,
    ));

    let mut old = 0;
    // SAFETY: `at` is within the mapped image and nothing runs yet.
    unsafe {
        if VirtualProtect(
            at as *const _,
            patch.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            tracing::warn!("range allocator: VirtualProtect failed for slot ensure hook");
            return;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        FlushInstructionCache(GetCurrentProcess(), at as *const std::ffi::c_void, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
    }
    tracing::info!(
        site = format_args!("{:#x}", SLOT_ENSURE),
        "range allocator: slot ensure wrapped with lock"
    );
}

#[cfg(windows)]
unsafe fn patch_is_free_node(base: usize, size: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if IS_FREE_NODE_HEAD_A_AT + IS_FREE_NODE_HEAD_A_BYTES.len() > size {
        return;
    }

    let at = base + IS_FREE_NODE_HEAD_A_AT;
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    let found = unsafe {
        std::slice::from_raw_parts(at as *const u8, IS_FREE_NODE_HEAD_A_BYTES.len())
    };
    let offset = format!("{:#x}", IS_FREE_NODE_HEAD_A_AT);
    if found != IS_FREE_NODE_HEAD_A_BYTES {
        tracing::warn!(
            site = %offset,
            "range allocator: is_free_node not patched, unexpected bytes (another build?)"
        );
        return;
    }

    let mut old = 0;
    // SAFETY: `at` is within the mapped image and nothing runs yet.
    unsafe {
        if VirtualProtect(
            at as *const _,
            IS_FREE_NODE_HEAD_A_FIXED.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            tracing::warn!(site = %offset, "range allocator: is_free_node VirtualProtect failed");
            return;
        }
        std::ptr::copy_nonoverlapping(
            IS_FREE_NODE_HEAD_A_FIXED.as_ptr(),
            at as *mut u8,
            IS_FREE_NODE_HEAD_A_FIXED.len(),
        );
        FlushInstructionCache(
            GetCurrentProcess(),
            at as *const std::ffi::c_void,
            IS_FREE_NODE_HEAD_A_FIXED.len(),
        );
        VirtualProtect(
            at as *const _,
            IS_FREE_NODE_HEAD_A_FIXED.len(),
            old,
            &mut old,
        );
    }
    tracing::info!(site = %offset, "range allocator: is_free_node sentinel check patched");
}

/// Applies the range-allocator race and sentinel fixes to the title image.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its
/// code yet.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize) {
    // SAFETY: caller's promise.
    unsafe {
        hook_slot_ensure(base, size);
        patch_is_free_node(base, size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_free_node_patch_only_changes_je_to_jbe() {
        assert_eq!(IS_FREE_NODE_HEAD_A_BYTES.len(), IS_FREE_NODE_HEAD_A_FIXED.len());
        assert_eq!(&IS_FREE_NODE_HEAD_A_BYTES[..7], &IS_FREE_NODE_HEAD_A_FIXED[..7]);
        assert_eq!(IS_FREE_NODE_HEAD_A_BYTES[7], 0x74);
        assert_eq!(IS_FREE_NODE_HEAD_A_FIXED[7], 0x76);
        assert_eq!(IS_FREE_NODE_HEAD_A_BYTES[8], IS_FREE_NODE_HEAD_A_FIXED[8]);
    }

    #[test]
    fn jump_bytes_encodes_rip_indirect_jump() {
        let addr = 0x0000_7ff6_1234_5678usize;
        let j = jump_bytes(addr);
        assert_eq!(&j[..6], &[0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(&j[6..], &(addr as u64).to_le_bytes());
    }
}
