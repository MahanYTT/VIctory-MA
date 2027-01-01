//! Serialises release of vehicle wheel-contact objects across threads (retail
//! Series X|S 1.0.2.1, `VICTORY_WHEEL_CONTACTS`).
//!
//! A vehicle's wheel state stores its contact object at `+0xC0`. The title's
//! release function reads that pointer, destroys it, and only then writes zero.
//! Both the vehicle-physics task and script-driven freezes can invoke it
//! concurrently on different threads without a shared lock; if both read the
//! pointer before either clears it, the second call double-frees and triggers
//! the title allocator's `0x80000003` trap at `+0x3bf4`.
//!
//! This detour atomically swaps `[wheels + 0xC0]` with zero first so exactly
//! one caller destroys the object, then invokes the original function (which
//! sees null at `+0xC0` and finishes the rest of its cleanup).
//!
//! On by default; `0` leaves the title's code. (From a GPL-3.0-or-later port;
//! all three byte sequences were verified in the image.)

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::patch_util::{env_enabled_by_default, is_retail_1021, within};

const LET_GO: usize = 0x518_d310;
const ENTRY: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
/// `mov rax, [rcx+0C0h]; test rax, rax; jne; mov qword [rcx+0C0h], 0`.
const READS: [u8; 23] = [
    0x48, 0x8b, 0x81, 0xc0, 0, 0, 0, 0x48, 0x85, 0xc0, 0x75, 0x55, 0x48, 0xc7, 0x81, 0xc0, 0, 0, 0,
    0, 0, 0, 0,
];
/// Virtual destructor call sequence on the contact object (`call [r8+8]` with `edx=1`).
const ENDS: (usize, [u8; 18]) = (
    0x518_d378,
    [
        0x4c, 0x8b, 0x00, 0x48, 0x89, 0xce, 0x48, 0x89, 0xc1, 0xba, 0x01, 0, 0, 0, 0x41, 0xff,
        0x50, 0x08,
    ],
);
const TOUCHED: usize = 0xc0;

type LetGo = unsafe extern "system" fn(usize);
type End = unsafe extern "system" fn(usize, u32) -> usize;

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static RACES: AtomicU64 = AtomicU64::new(0);

/// Detour for [`LET_GO`].
unsafe extern "system" fn let_go(wheels: usize) {
    let slot = &ACTIVE[(wheels >> 4) % ACTIVE.len()];
    if slot.swap(wheels, Ordering::AcqRel) == wheels {
        let n = RACES.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(
                "wheel contacts: concurrent release serialised ({n} race(s) caught, VICTORY_WHEEL_CONTACTS)"
            );
        }
    }
    // SAFETY: called with the title's wheel pointer whose `+0xC0` field holds an
    // 8-byte-aligned owning pointer (or null) to an object with deleting
    // destructor at vtable slot `+8`, matching `ENDS`.
    unsafe {
        let object = (*((wheels + TOUCHED) as *const AtomicUsize)).swap(0, Ordering::AcqRel);
        if object != 0 {
            let end = *((*(object as *const usize) + 8) as *const usize);
            std::mem::transmute::<usize, End>(end)(object, 1);
        }
        std::mem::transmute::<usize, LetGo>(ORIGINAL.load(Ordering::Acquire))(wheels);
    }
    let _ = slot.compare_exchange(wheels, 0, Ordering::AcqRel, Ordering::Relaxed);
}

/// # Safety
/// `base..base + size` is the mapped title image for retail 1.0.2.1 and none of
/// its threads are running yet.
unsafe fn place(base: usize, size: usize) -> Result<(), String> {
    for (at, bytes) in [(LET_GO + ENTRY.len(), &READS[..]), (ENDS.0, &ENDS.1[..])] {
        if !within(size, at, bytes.len()) {
            return Err(format!("title+{at:#x} outside image"));
        }
        // SAFETY: bounds checked above.
        if unsafe { std::slice::from_raw_parts((base + at) as *const u8, bytes.len()) } != bytes {
            return Err(format!("unexpected code at title+{at:#x}"));
        }
    }
    if !within(size, LET_GO, ENTRY.len()) {
        return Err(format!("title+{LET_GO:#x} outside image"));
    }
    // SAFETY: whole function prologue verified above, detour signature matches `LET_GO`.
    unsafe {
        victory_loader::detour(base + LET_GO, &ENTRY, &[], let_go as *const () as usize, &ORIGINAL)
    }
    .map_err(|e| e.to_string())
}

/// Installs the atomic wheel-contact release detour before the title starts.
///
/// # Safety
/// `base..base + size` is the mapped title image for `hash`, and none of its
/// code runs yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !is_retail_1021(hash) || !env_enabled_by_default("VICTORY_WHEEL_CONTACTS") {
        return;
    }
    // SAFETY: image hash and idle precondition guaranteed by caller.
    match unsafe { place(base, size) } {
        Ok(()) => tracing::info!(
            "wheel contacts: double-free release race guarded (VICTORY_WHEEL_CONTACTS)"
        ),
        Err(why) => tracing::warn!(%why, "wheel contacts: left as the title has them (VICTORY_WHEEL_CONTACTS)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_threads_release_a_wheel_contact_exactly_once() {
        const ROUNDS: usize = 2000;
        static ENDED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "system" fn end(_: usize, free_memory: u32) -> usize {
            assert_eq!(free_memory, 1);
            ENDED.fetch_add(1, Ordering::Relaxed)
        }
        unsafe extern "system" fn original(wheels: usize) {
            // SAFETY: test-owned wheel buffer with optional object pointer at `+0xC0`.
            unsafe {
                let touched = &*((wheels + TOUCHED) as *const AtomicUsize);
                let object = touched.load(Ordering::Relaxed);
                if object != 0 {
                    std::mem::transmute::<usize, End>(*((*(object as *const usize) + 8) as *const usize))(
                        object, 1,
                    );
                }
                touched.store(0, Ordering::Relaxed);
            }
        }
        ORIGINAL.store(original as *const () as usize, Ordering::Release);
        let vtable = [0usize, end as *const () as usize];
        let object = [vtable.as_ptr() as usize];
        let wheels: [AtomicUsize; 0x20] = std::array::from_fn(|_| AtomicUsize::new(0));
        let (ptr, barrier) = (wheels.as_ptr() as usize, std::sync::Barrier::new(3));
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    for _ in 0..ROUNDS {
                        barrier.wait();
                        // SAFETY: `wheels` is larger than `TOUCHED + 8` and stays alive for the scope.
                        unsafe { let_go(ptr) };
                        barrier.wait();
                    }
                });
            }
            for round in 1..=ROUNDS {
                wheels[TOUCHED / 8].store(object.as_ptr() as usize, Ordering::Release);
                barrier.wait();
                barrier.wait();
                assert_eq!(
                    (ENDED.load(Ordering::Relaxed), wheels[TOUCHED / 8].load(Ordering::Acquire)),
                    (round, 0)
                );
            }
        });
    }
}
