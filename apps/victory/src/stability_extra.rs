//! Wave-2 high-FPS & teardown stability fixes for retail `1.0.2.1`:
//!
//! 8. **`script_shutdown_gc`**: Drains pending async script callbacks (`+0x67_1F60`)
//!    and loops `ShutdownGC` (`+0x404_6C20`) until all finalizers finish before
//!    custom script-object pools are torn down at `+0x3E0_8E30`.
//! 9. **`world_clear_sync`**: Defers ambient-entry pool (`+0xA04_EC10`) active-bit
//!    publication until after page commit & construction, and adds the missing
//!    simulation DAG dependency (`Node 13 -> Node 18`) ordering world clear after
//!    ambient spawning.
//! 10. **`ccd_pair_lookup`**: Adds sentinel, bounds, generation, and null guards to
//!     the physics CCD active-pair worker (`+0x573_7D0 -> +0x51C_3480 -> +0x2FE_AC0`).
//! 11. **`secmo_colliders`**: Checks the dirty bit (`[obj + 0x204] & 0x40`) before
//!     `CAnimDirectorComponentSecMo` collider overlap (`+0x4F0_14E0`) and marks
//!     Swiss tables dirty across pre-reserve reallocs and `add_*` helpers.
//! 12. **`leg_ik_bound`**: Guards all six Leg/Foot IK solver functions against null
//!     `[comp_32 + 0x928]` physics bound pointers during concurrent reset/teardown.

use crate::patch_util::env_enabled_by_default;

/// Installs all enabled Wave-2 stability fixes on the verified retail `1.0.2.1` image.
///
/// # Safety
/// `base..base + size` must be the mapped retail `1.0.2.1` image, stay mapped for
/// the lifetime of the process, and no title thread may be executing yet.
pub(super) unsafe fn install(base: usize, size: usize) {
    // SAFETY: forwarded from caller; each submodule verifies bounds and exact anchors.
    unsafe {
        if env_enabled_by_default("VICTORY_FIX_SCRIPT_SHUTDOWN_GC") {
            script_shutdown_gc::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_WORLD_CLEAR_SYNC") {
            world_clear_sync::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_CCD_PAIR_LOOKUP") {
            ccd_pair_lookup::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_SECMO_COLLIDERS") {
            secmo_colliders::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_LEG_IK_BOUND") {
            leg_ik_bound::install(base, size);
        }
    }
}

/// Helper to revert already-patched sites on partial failure.
///
/// # Safety
/// Each `(addr, expected_current, original)` was previously written by this process
/// on idle code pages.
unsafe fn restore_site(addr: usize, original: &[u8]) {
    // SAFETY: `addr..addr + original.len()` is mapped code patched earlier in this call.
    let current = unsafe { std::slice::from_raw_parts(addr as *const u8, original.len()) }.to_vec();
    // SAFETY: reverting our own patch on idle code.
    let _ = unsafe { victory_loader::patch(addr, &current, original) };
}

fn patch_rel8(code: &mut [u8], pos: usize, target: usize) {
    let rel = isize::try_from(target)
        .expect("target fits isize")
        .checked_sub(isize::try_from(pos + 1).expect("pos fits isize"))
        .expect("rel8 diff fits isize");
    code[pos] = i8::try_from(rel).expect("rel8 in range") as u8;
}

fn patch_rel32(code: &mut [u8], pos: usize, target: usize) {
    let rel = isize::try_from(target)
        .expect("target fits isize")
        .checked_sub(isize::try_from(pos + 4).expect("pos fits isize"))
        .expect("rel32 diff fits isize");
    let bytes = i32::try_from(rel).expect("rel32 in range").to_le_bytes();
    code[pos..pos + 4].copy_from_slice(&bytes);
}

/// 8. Script session-shutdown async callback drain & multi-pass GC finalizer loop.
mod script_shutdown_gc {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::patch_util::{absolute_jump, call_near_stub, holds, matches_fnv64};

    const SHUTDOWN_GC_RVA: usize = 0x404_6C20;
    const DRAIN_ASYNC_QUEUE_RVA: usize = 0x67_1F60;

    const SHUTDOWN_CONTEXT_RVA: usize = 0x29D_FB5A;
    const SHUTDOWN_CONTEXT_LEN: usize = 35;
    const SHUTDOWN_CONTEXT_FNV64: u64 = 0x48a6_6104_72f3_8a68;

    const SHUTDOWN_GC_CALL_RVA: usize = 0x29D_FB69;
    const SHUTDOWN_GC_CALL_BYTES: [u8; 5] = [0xE8, 0xB2, 0x70, 0x66, 0x01];

    const SHUTDOWN_GC_FN: [u8; 31] = [
        0x48, 0x83, 0xEC, 0x28, 0xB9, 0x01, 0x00, 0x00, 0x00, 0x31, 0xD2, 0xE8, 0xC0, 0xEB, 0x9B,
        0xFC, 0xE8, 0xBB, 0x64, 0xC9, 0xFC, 0x90, 0x48, 0x83, 0xC4, 0x28, 0xE9, 0x71, 0x9C, 0xD1,
        0xFD,
    ];

    const DRAIN_ASYNC_QUEUE_FN: [u8; 32] = [
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC,
        0x38, 0x8B, 0x05, 0xCE, 0x25, 0x46, 0x0A, 0x8B, 0x0D, 0xCC, 0x25, 0x46, 0x0A, 0x39, 0xC8,
        0x75, 0x11,
    ];

    const TEARDOWN_POOLS_RVA: usize = 0x3E0_8E30;
    const TEARDOWN_POOLS_LEN: usize = 36;
    const TEARDOWN_POOLS_FNV64: u64 = 0x6dee_2412_cef6_b8f8;

    const MAX_GC_PASSES: u32 = 64;

    type DrainAsyncQueue = unsafe extern "system" fn();
    type ShutdownGc = unsafe extern "system" fn() -> u8;

    static DRAIN_ASYNC_QUEUE: AtomicUsize = AtomicUsize::new(0);
    static SHUTDOWN_GC: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn run_drain_loop(drain: impl FnOnce(), mut gc_pass: impl FnMut() -> u8) -> (u32, u8) {
        drain();
        let mut passes = 0u32;
        let mut last = 0u8;
        while passes < MAX_GC_PASSES {
            passes += 1;
            last = gc_pass();
            if last == 0 {
                break;
            }
        }
        (passes, last)
    }

    extern "system" fn drain_session_gc() -> u8 {
        let drain_addr = DRAIN_ASYNC_QUEUE.load(Ordering::Acquire);
        let gc_addr = SHUTDOWN_GC.load(Ordering::Acquire);
        let (passes, last) = run_drain_loop(
            || {
                if drain_addr != 0 {
                    // SAFETY: verified retail `+0x67_1F60`, called on the session-shutdown thread
                    // after `+0x29D_5DE0` destroyed all script threads.
                    let drain: DrainAsyncQueue = unsafe { std::mem::transmute(drain_addr) };
                    unsafe { drain() };
                }
            },
            || {
                if gc_addr == 0 {
                    return 0;
                }
                // SAFETY: verified retail `+0x404_6C20`, invoked in GC context 2.
                let gc: ShutdownGc = unsafe { std::mem::transmute(gc_addr) };
                unsafe { gc() }
            },
        );
        if last != 0 {
            tracing::warn!(
                passes,
                "script shutdown GC: finalizers remained active after pass limit"
            );
        } else if passes > 1 {
            tracing::info!(
                passes,
                "script shutdown GC: drained finalizer-rescued objects before pool teardown"
            );
        }
        last
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: caller guarantees `base..base + size` is mapped and readable.
        let ok = unsafe {
            matches_fnv64(base, size, SHUTDOWN_CONTEXT_RVA, SHUTDOWN_CONTEXT_LEN, SHUTDOWN_CONTEXT_FNV64)
                && holds(base, size, SHUTDOWN_GC_CALL_RVA, &SHUTDOWN_GC_CALL_BYTES)
                && holds(base, size, SHUTDOWN_GC_RVA, &SHUTDOWN_GC_FN)
                && holds(base, size, DRAIN_ASYNC_QUEUE_RVA, &DRAIN_ASYNC_QUEUE_FN)
                && matches_fnv64(base, size, TEARDOWN_POOLS_RVA, TEARDOWN_POOLS_LEN, TEARDOWN_POOLS_FNV64)
        };
        if !ok {
            tracing::warn!("script shutdown GC: retail anchors did not match; skipped");
            return;
        }
        DRAIN_ASYNC_QUEUE.store(base + DRAIN_ASYNC_QUEUE_RVA, Ordering::Release);
        SHUTDOWN_GC.store(base + SHUTDOWN_GC_RVA, Ordering::Release);
        let stub = absolute_jump(drain_session_gc as *const () as usize);
        // SAFETY: exact 5-byte `call` verified above; `call rel32` into `jmp [rip+0]`
        // preserves Win64 ABI stack alignment on entry to `drain_session_gc`.
        match unsafe { call_near_stub(base + SHUTDOWN_GC_CALL_RVA, &SHUTDOWN_GC_CALL_BYTES, &stub) } {
            Ok(()) => tracing::info!(
                "script shutdown GC: draining pending async callbacks and multi-pass finalizers"
            ),
            Err(error) => tracing::warn!(%error, "script shutdown GC: could not hook ShutdownGC call"),
        }
    }
}

/// 9. Ambient-entry pool deferred slot publication & world-clear DAG ordering.
mod world_clear_sync {
    use super::restore_site;
    use crate::patch_util::{absolute_jump, call_near_stub, holds, matches_fnv64, within};

    const POOL_GLOBAL_RVA: usize = 0xA04_EC10;
    const ADD_DEPENDENCY_RVA: usize = 0x190_2FD0;
    const CURRENT_NODE_RVA: usize = 0x12E_C1F0;

    const ALLOC_CONTEXT_RVA: usize = 0xE5_0F86;
    const ALLOC_CONTEXT: [u8; 30] = [
        0xF0, 0x4C, 0x0F, 0xB1, 0x59, 0x20, 0x75, 0xD0, 0xF0, 0xFF, 0x41, 0x10, 0x8B, 0x41, 0x30,
        0x4C, 0x8B, 0x41, 0x28, 0x43, 0x09, 0x04, 0x88, 0x48, 0x8B, 0x39, 0x48, 0x85, 0xFF, 0x0F,
    ];
    const ALLOC_PREMATURE_RVA: usize = 0xE5_0F92;
    const ALLOC_PREMATURE_BYTES: [u8; 11] = [
        0x8B, 0x41, 0x30, 0x4C, 0x8B, 0x41, 0x28, 0x43, 0x09, 0x04, 0x88,
    ];

    const ALLOC_TAIL_RVA: usize = 0xE5_1011;
    const ALLOC_TAIL_LEN: usize = 62;
    const ALLOC_TAIL_FNV64: u64 = 0x8e1f_4951_6333_b419;

    const ALLOC_PUBLISH_CALL_RVA: usize = 0xE5_1040;
    const ALLOC_PUBLISH_CALL_BYTES: [u8; 5] = [0xE8, 0xBB, 0x2E, 0x05, 0x04];

    const STORE_A80_RVA: usize = 0x4EA_3F00;
    const STORE_A80_FN: [u8; 4] = [0x48, 0x89, 0x11, 0xC3];

    const DAG_NODE13_SAVE_RVA: usize = 0x2E1_DB5F;
    const DAG_NODE13_SAVE: [u8; 10] = [0x4C, 0x89, 0x64, 0x24, 0x50, 0xE8, 0x67, 0x54, 0xAE, 0xFE];
    const CALLER_NODE13_RSP_OFFSET: u32 = 0x50;

    const DAG_NODE18_RVA: usize = 0x2E1_DCFB;
    const DAG_NODE18_LEN: usize = 69;
    const DAG_NODE18_FNV64: u64 = 0x6369_89af_8d60_ba6a;

    const DAG_NODE18_CURRENT_CALL_RVA: usize = 0x2E1_DD38;
    const DAG_NODE18_CURRENT_CALL_BYTES: [u8; 5] = [0xE8, 0xB3, 0xE4, 0x4C, 0xFE];

    const ADD_DEPENDENCY_FN: [u8; 16] = [
        0x56, 0x53, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x85, 0xC9, 0x74, 0x28, 0x89, 0xD3, 0x48, 0x89,
        0xCE,
    ];
    const CURRENT_NODE_FN: [u8; 16] = [
        0x48, 0x83, 0xEC, 0x28, 0xE8, 0x17, 0x00, 0x00, 0x00, 0x8B, 0x48, 0x3C, 0x48, 0x8B, 0x40,
        0x40,
    ];

    pub(super) fn publish_slot_stub(pool_global: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(30);
        // mov qword ptr [rcx], rdx
        code.extend_from_slice(&[0x48, 0x89, 0x11]);
        // mov rax, imm64 (pool_global)
        code.extend_from_slice(&[0x48, 0xB8]);
        code.extend_from_slice(&(pool_global as u64).to_le_bytes());
        // mov rax, qword ptr [rax]
        code.extend_from_slice(&[0x48, 0x8B, 0x00]);
        // mov r8d, dword ptr [rax + 0x30]
        code.extend_from_slice(&[0x44, 0x8B, 0x40, 0x30]);
        // mov rax, qword ptr [rax + 0x28]
        code.extend_from_slice(&[0x48, 0x8B, 0x40, 0x28]);
        // lock or dword ptr [rax + 4*rdx], r8d
        code.extend_from_slice(&[0xF0, 0x44, 0x09, 0x04, 0x90]);
        // ret
        code.push(0xC3);
        code
    }

    pub(super) fn dag_dependency_stub(add_dependency: usize, current_node: usize) -> Vec<u8> {
        const FRAME_SHIFT: u32 = 8 + 0x28;
        let node13_disp = CALLER_NODE13_RSP_OFFSET + FRAME_SHIFT;
        let mut code = Vec::with_capacity(47);
        code.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]);
        code.extend_from_slice(&[0x48, 0x8B, 0x8C, 0x24]);
        code.extend_from_slice(&node13_disp.to_le_bytes());
        code.extend_from_slice(&[0xBA, 0x01, 0x00, 0x00, 0x00]);
        code.extend_from_slice(&[0x48, 0xB8]);
        code.extend_from_slice(&(add_dependency as u64).to_le_bytes());
        code.extend_from_slice(&[0xFF, 0xD0]);
        code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28]);
        code.extend_from_slice(&absolute_jump(current_node));
        code
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        if !within(size, POOL_GLOBAL_RVA, 8) {
            tracing::warn!("world clear sync: pool global outside image; skipped");
            return;
        }
        // SAFETY: caller guarantees mapped readable image.
        let ok = unsafe {
            holds(base, size, ALLOC_CONTEXT_RVA, &ALLOC_CONTEXT)
                && matches_fnv64(base, size, ALLOC_TAIL_RVA, ALLOC_TAIL_LEN, ALLOC_TAIL_FNV64)
                && holds(base, size, ALLOC_PUBLISH_CALL_RVA, &ALLOC_PUBLISH_CALL_BYTES)
                && holds(base, size, STORE_A80_RVA, &STORE_A80_FN)
                && holds(base, size, DAG_NODE13_SAVE_RVA, &DAG_NODE13_SAVE)
                && matches_fnv64(base, size, DAG_NODE18_RVA, DAG_NODE18_LEN, DAG_NODE18_FNV64)
                && holds(base, size, DAG_NODE18_CURRENT_CALL_RVA, &DAG_NODE18_CURRENT_CALL_BYTES)
                && holds(base, size, ADD_DEPENDENCY_RVA, &ADD_DEPENDENCY_FN)
                && holds(base, size, CURRENT_NODE_RVA, &CURRENT_NODE_FN)
        };
        if !ok {
            tracing::warn!("world clear sync: retail anchors did not match; skipped");
            return;
        }

        let pub_stub = publish_slot_stub(base + POOL_GLOBAL_RVA);
        let dag_stub = dag_dependency_stub(base + ADD_DEPENDENCY_RVA, base + CURRENT_NODE_RVA);

        // SAFETY: all anchor sites verified above; idle image; rollback restores every write.
        unsafe {
            if let Err(error) = call_near_stub(
                base + ALLOC_PUBLISH_CALL_RVA,
                &ALLOC_PUBLISH_CALL_BYTES,
                &pub_stub,
            ) {
                tracing::warn!(%error, "world clear sync: could not place deferred publish stub");
                return;
            }
            if let Err(error) = call_near_stub(
                base + DAG_NODE18_CURRENT_CALL_RVA,
                &DAG_NODE18_CURRENT_CALL_BYTES,
                &dag_stub,
            ) {
                restore_site(base + ALLOC_PUBLISH_CALL_RVA, &ALLOC_PUBLISH_CALL_BYTES);
                tracing::warn!(%error, "world clear sync: could not place DAG ordering stub");
                return;
            }
            if let Err(error) =
                victory_loader::patch(base + ALLOC_PREMATURE_RVA, &ALLOC_PREMATURE_BYTES, &[0x90; 11])
            {
                restore_site(base + DAG_NODE18_CURRENT_CALL_RVA, &DAG_NODE18_CURRENT_CALL_BYTES);
                restore_site(base + ALLOC_PUBLISH_CALL_RVA, &ALLOC_PUBLISH_CALL_BYTES);
                tracing::warn!(%error, "world clear sync: could not NOP premature active-bit store");
                return;
            }
        }
        tracing::info!("world clear sync: deferred ambient pool publication and ordered world-clear DAG node");
    }
}

/// 10. Physics CCD pair-list sentinel, bounds, generation, and null guards.
mod ccd_pair_lookup {
    use super::{patch_rel8, patch_rel32, restore_site};
    use crate::patch_util::{absolute_jump, holds, jump_near_stub, matches_fnv64, within};

    const PH_LEVEL_RVA: usize = 0xABB_F348;

    const WALKER_ADVANCE_AT: usize = 0x573_81C;
    const WALKER_ADVANCE: [u8; 7] = [0x89, 0xC1, 0x44, 0x29, 0xF1, 0x76, 0x16];
    const WALKER_LOOP_AT: usize = 0x573_823;
    const WALKER_LOOP: [u8; 22] = [
        0x0F, 0xB7, 0xD5, 0x48, 0x8D, 0x14, 0xD2, 0xC1, 0xE2, 0x04, 0xFF, 0xC9, 0x0F, 0xB7, 0x6C,
        0x13, 0x4E, 0x75, 0xED, 0x41, 0x89, 0xC6,
    ];
    const WALKER_CALL_AT: usize = 0x573_839;
    const WALKER_CALL: [u8; 21] = [
        0x0F, 0xB7, 0xC5, 0x48, 0x89, 0xF2, 0x48, 0x8D, 0x0C, 0xC0, 0xC1, 0xE1, 0x04, 0x48, 0x01,
        0xD9, 0xE8, 0x32, 0xFC, 0xC4, 0x04,
    ];
    const WALKER_EPILOGUE_AT: usize = 0x573_86C;
    const WALKER_EPILOGUE: [u8; 11] = [
        0x48, 0x83, 0xC4, 0x20, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5E, 0xC3,
    ];

    const CCD_HEAD_AT: usize = 0x2FE_B2D;
    const CCD_HEAD: [u8; 27] = [
        0x49, 0x89, 0xD2, 0x8B, 0x41, 0x04, 0x48, 0x8B, 0x15, 0x0E, 0x08, 0x8C, 0x0A, 0x4C, 0x89,
        0x84, 0x24, 0xA8, 0x00, 0x00, 0x00, 0x49, 0x89, 0xCE, 0x4C, 0x89, 0xCB,
    ];
    const CCD_LOOKUP_1_AT: usize = 0x2FE_B48;
    const CCD_LOOKUP_1: [u8; 6] = [0x0F, 0xB7, 0xC8, 0x41, 0x89, 0xC0];
    const CCD_FLAG_TEST_AT: usize = 0x2FE_BA5;
    const CCD_FLAG_TEST: [u8; 11] = [
        0x41, 0xF6, 0x46, 0x68, 0x04, 0x0F, 0x84, 0xB7, 0x05, 0x00, 0x00,
    ];
    const CCD_CONT_AT: usize = 0x2FE_BB0;
    const CCD_CONT: [u8; 11] = [
        0x41, 0x0F, 0xB7, 0x76, 0x5C, 0x81, 0xFE, 0xFF, 0xFF, 0x00, 0x00,
    ];
    const CCD_EXIT_ZERO_AT: usize = 0x2FF_164;
    const CCD_EXIT_ZERO: [u8; 12] = [
        0x45, 0x31, 0xE4, 0xC5, 0xF8, 0x28, 0xB4, 0x24, 0x10, 0x04, 0x00, 0x00,
    ];

    const PROCESS_CALL_CCD_AT: usize = 0x51C_34D7;
    const PROCESS_CALL_CCD: [u8; 5] = [0xE8, 0xE4, 0xB5, 0x13, 0xFB];
    const PROCESS_LOOKUP_AT: usize = 0x51C_34DC;
    const PROCESS_LOOKUP: [u8; 6] = [0x8B, 0x56, 0x04, 0x48, 0x89, 0xF1];
    const PROCESS_LEVEL_LOAD_AT: usize = 0x51C_34E2;
    const PROCESS_LEVEL_LOAD: [u8; 7] = [0x48, 0x8B, 0x35, 0x5F, 0xBE, 0x9F, 0x05];

    const PROCESS_FAULT_SITE_AT: usize = 0x51C_350A;
    const PROCESS_FAULT_SITE_LEN: usize = 38;
    const PROCESS_FAULT_SITE_FNV64: u64 = 0xa2fe_3893_e16e_58ca;

    const PROCESS_CLEAR_CALL_AT: usize = 0x51C_3534;
    const PROCESS_CLEAR_CALL: [u8; 17] = [
        0xE8, 0x17, 0x01, 0x00, 0x00, 0x90, 0x48, 0x81, 0xC4, 0xB0, 0x00, 0x00, 0x00, 0x5B, 0x5F,
        0x5E, 0xC3,
    ];
    const PROCESS_EPILOGUE_AT: usize = 0x51C_3539;
    const PROCESS_HIT_CONT_AT: usize = 0x51C_3556;
    const PROCESS_HIT_CONT: [u8; 13] = [
        0x48, 0x85, 0xD2, 0x41, 0x0F, 0x95, 0xC1, 0x45, 0x20, 0xC8, 0x83, 0xF8, 0x01,
    ];

    const PROCESS_TAIL_IDX_AT: usize = 0x51C_3608;
    const PROCESS_TAIL_IDX: [u8; 5] = [0x0F, 0xB7, 0xC1, 0x89, 0xCA];
    const PROCESS_TAIL_TABLE_AT: usize = 0x51C_360D;
    const PROCESS_TAIL_TABLE: [u8; 15] = [
        0x48, 0x8B, 0x4E, 0x28, 0xC1, 0xEA, 0x10, 0xC1, 0xE0, 0x04, 0x66, 0x39, 0x54, 0x01, 0x08,
    ];

    const BYTE_ANCHORS: [(usize, &[u8]); 16] = [
        (WALKER_ADVANCE_AT, &WALKER_ADVANCE),
        (WALKER_LOOP_AT, &WALKER_LOOP),
        (WALKER_CALL_AT, &WALKER_CALL),
        (WALKER_EPILOGUE_AT, &WALKER_EPILOGUE),
        (CCD_HEAD_AT, &CCD_HEAD),
        (CCD_LOOKUP_1_AT, &CCD_LOOKUP_1),
        (CCD_FLAG_TEST_AT, &CCD_FLAG_TEST),
        (CCD_CONT_AT, &CCD_CONT),
        (CCD_EXIT_ZERO_AT, &CCD_EXIT_ZERO),
        (PROCESS_CALL_CCD_AT, &PROCESS_CALL_CCD),
        (PROCESS_LOOKUP_AT, &PROCESS_LOOKUP),
        (PROCESS_LEVEL_LOAD_AT, &PROCESS_LEVEL_LOAD),
        (PROCESS_CLEAR_CALL_AT, &PROCESS_CLEAR_CALL),
        (PROCESS_HIT_CONT_AT, &PROCESS_HIT_CONT),
        (PROCESS_TAIL_IDX_AT, &PROCESS_TAIL_IDX),
        (PROCESS_TAIL_TABLE_AT, &PROCESS_TAIL_TABLE),
    ];

    pub(super) fn walker_guard_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(80);
        code.extend_from_slice(&[0x66, 0x85, 0xED, 0x74, 0x00]);
        let je_ep1 = code.len() - 1;
        code.extend_from_slice(&[0x89, 0xC1, 0x44, 0x29, 0xF1, 0x76, 0x00]);
        let jbe_done = code.len() - 1;
        let loop_top = code.len();
        code.extend_from_slice(&[
            0x0F, 0xB7, 0xD5, 0x48, 0x8D, 0x14, 0xD2, 0xC1, 0xE2, 0x04, 0x0F, 0xB7, 0x6C, 0x13,
            0x4E,
        ]);
        code.extend_from_slice(&[0x66, 0x85, 0xED, 0x74, 0x00]);
        let je_ep2 = code.len() - 1;
        code.extend_from_slice(&[0xFF, 0xC9, 0x75, 0x00]);
        let jne_loop = code.len() - 1;
        code.extend_from_slice(&[0x41, 0x89, 0xC6]);
        let done = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(WALKER_CALL_AT)));
        let epilogue = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(WALKER_EPILOGUE_AT)));
        patch_rel8(&mut code, je_ep1, epilogue);
        patch_rel8(&mut code, jbe_done, done);
        patch_rel8(&mut code, je_ep2, epilogue);
        patch_rel8(&mut code, jne_loop, loop_top);
        code
    }

    pub(super) fn ccd_lookup_guard_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(200);
        let mut to_zero = Vec::new();
        let emit_jcc_zero = |code: &mut Vec<u8>, to_zero: &mut Vec<usize>, op: [u8; 2]| {
            code.extend_from_slice(&op);
            to_zero.push(code.len());
            code.extend_from_slice(&[0; 4]);
        };

        code.extend_from_slice(&[0x41, 0xF6, 0x46, 0x68, 0x04]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x84]);
        code.extend_from_slice(&[0x48, 0x85, 0xD2]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x84]);
        code.extend_from_slice(&[
            0x44, 0x8B, 0x4A, 0x24, 0x4C, 0x8B, 0x5A, 0x28, 0x4D, 0x85, 0xDB,
        ]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x84]);

        code.extend_from_slice(&[0x0F, 0xB7, 0xC8, 0x44, 0x39, 0xC9]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x83]);
        code.extend_from_slice(&[
            0x41, 0x89, 0xC0, 0x41, 0xC1, 0xE8, 0x10, 0xC1, 0xE1, 0x04, 0x66, 0x45, 0x39, 0x44,
            0x0B, 0x08,
        ]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x85]);
        code.extend_from_slice(&[0x4D, 0x8B, 0x3C, 0x0B, 0x4D, 0x85, 0xFF]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x84]);

        code.extend_from_slice(&[0x41, 0x8B, 0x16, 0x0F, 0xB7, 0xCA, 0x44, 0x39, 0xC9]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x83]);
        code.extend_from_slice(&[
            0xC1, 0xEA, 0x10, 0xC1, 0xE1, 0x04, 0x66, 0x41, 0x39, 0x54, 0x0B, 0x08,
        ]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x85]);
        code.extend_from_slice(&[0x4D, 0x8B, 0x2C, 0x0B, 0x4D, 0x85, 0xED]);
        emit_jcc_zero(&mut code, &mut to_zero, [0x0F, 0x84]);

        code.extend_from_slice(&[
            0x45, 0x31, 0xE4, 0x4C, 0x89, 0x94, 0x24, 0xF0, 0x00, 0x00, 0x00, 0x4C, 0x89, 0xAC,
            0x24, 0x88, 0x00, 0x00, 0x00, 0x4C, 0x89, 0xBC, 0x24, 0x90, 0x00, 0x00, 0x00,
        ]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(CCD_CONT_AT)));
        let exit_zero = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(CCD_EXIT_ZERO_AT)));
        for pos in to_zero {
            patch_rel32(&mut code, pos, exit_zero);
        }
        code
    }

    pub(super) fn process_lookup_guard_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(256);
        let mut to_epilogue = Vec::new();
        let emit_jcc_ep = |code: &mut Vec<u8>, to_epilogue: &mut Vec<usize>, op: [u8; 2]| {
            code.extend_from_slice(&op);
            to_epilogue.push(code.len());
            code.extend_from_slice(&[0; 4]);
        };

        code.extend_from_slice(&[0x48, 0x89, 0xF1, 0x85, 0xC0, 0x0F, 0x84, 0, 0, 0, 0]);
        let je_clear = code.len() - 4;

        code.extend_from_slice(&[0x48, 0xBE]);
        code.extend_from_slice(&(base.wrapping_add(PH_LEVEL_RVA) as u64).to_le_bytes());
        code.extend_from_slice(&[0x48, 0x8B, 0x36, 0x48, 0x85, 0xF6]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x84]);
        code.extend_from_slice(&[
            0x44, 0x8B, 0x56, 0x24, 0x4C, 0x8B, 0x5E, 0x28, 0x4D, 0x85, 0xDB,
        ]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x84]);

        code.extend_from_slice(&[0x8B, 0x51, 0x04, 0x44, 0x0F, 0xB7, 0xC2, 0x45, 0x39, 0xD0]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x83]);
        code.extend_from_slice(&[
            0x41, 0x89, 0xD1, 0x41, 0xC1, 0xE9, 0x10, 0x41, 0xC1, 0xE0, 0x04, 0x66, 0x47, 0x39,
            0x4C, 0x03, 0x08,
        ]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x85]);
        code.extend_from_slice(&[0x4F, 0x8B, 0x04, 0x03, 0x4D, 0x85, 0xC0]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x84]);

        code.extend_from_slice(&[0x44, 0x8B, 0x09, 0x41, 0x0F, 0xB7, 0xD1, 0x44, 0x39, 0xD2]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x83]);
        code.extend_from_slice(&[
            0x41, 0xC1, 0xE9, 0x10, 0xC1, 0xE2, 0x04, 0x66, 0x45, 0x39, 0x4C, 0x13, 0x08,
        ]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x85]);
        code.extend_from_slice(&[0x49, 0x8B, 0x14, 0x13, 0x48, 0x85, 0xD2]);
        emit_jcc_ep(&mut code, &mut to_epilogue, [0x0F, 0x84]);

        code.extend_from_slice(&[0x80, 0xBA, 0x56, 0x01, 0x00, 0x00, 0x03, 0x74, 0x00]);
        let je_inst0 = code.len() - 1;
        code.extend_from_slice(&[0x41, 0x80, 0xB8, 0x56, 0x01, 0x00, 0x00, 0x03, 0x75, 0x00]);
        let jne_none = code.len() - 1;
        code.extend_from_slice(&[0x48, 0x8B, 0x52, 0x20, 0x41, 0xB0, 0x01, 0xEB, 0x00]);
        let jmp_hit1 = code.len() - 1;

        let inst0_fixed = code.len();
        code.extend_from_slice(&[0x49, 0x8B, 0x50, 0x20, 0x41, 0xB0, 0x01, 0xEB, 0x00]);
        let jmp_hit2 = code.len() - 1;

        let no_fixed = code.len();
        code.extend_from_slice(&[0x45, 0x31, 0xC0, 0x31, 0xD2]);

        let hit_cont = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(PROCESS_HIT_CONT_AT)));
        let call_clear = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(PROCESS_CLEAR_CALL_AT)));
        let epilogue = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(PROCESS_EPILOGUE_AT)));

        patch_rel32(&mut code, je_clear, call_clear);
        for pos in to_epilogue {
            patch_rel32(&mut code, pos, epilogue);
        }
        patch_rel8(&mut code, je_inst0, inst0_fixed);
        patch_rel8(&mut code, jne_none, no_fixed);
        patch_rel8(&mut code, jmp_hit1, hit_cont);
        patch_rel8(&mut code, jmp_hit2, hit_cont);
        code
    }

    pub(super) fn process_tail_guard_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(48);
        code.extend_from_slice(&[0x0F, 0xB7, 0xC1, 0x89, 0xCA, 0x3B, 0x46, 0x24, 0x73, 0x00]);
        let jae_ep = code.len() - 1;
        code.extend_from_slice(&absolute_jump(base.wrapping_add(PROCESS_TAIL_TABLE_AT)));
        let epilogue = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(PROCESS_EPILOGUE_AT)));
        patch_rel8(&mut code, jae_ep, epilogue);
        code
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        if !within(size, PH_LEVEL_RVA, 8) {
            tracing::warn!("ccd pair lookup: physics level global outside image; skipped");
            return;
        }
        // SAFETY: caller guarantees mapped readable image.
        let ok = unsafe {
            BYTE_ANCHORS.iter().all(|&(rva, bytes)| holds(base, size, rva, bytes))
                && matches_fnv64(
                    base,
                    size,
                    PROCESS_FAULT_SITE_AT,
                    PROCESS_FAULT_SITE_LEN,
                    PROCESS_FAULT_SITE_FNV64,
                )
        };
        if !ok {
            tracing::warn!("ccd pair lookup: retail anchors did not match; skipped");
            return;
        }
        let sites: [(usize, &[u8], Vec<u8>); 4] = [
            (WALKER_ADVANCE_AT, &WALKER_ADVANCE, walker_guard_stub(base)),
            (CCD_LOOKUP_1_AT, &CCD_LOOKUP_1, ccd_lookup_guard_stub(base)),
            (PROCESS_LOOKUP_AT, &PROCESS_LOOKUP, process_lookup_guard_stub(base)),
            (PROCESS_TAIL_IDX_AT, &PROCESS_TAIL_IDX, process_tail_guard_stub(base)),
        ];
        let mut placed = 0usize;
        for &(rva, old, ref stub) in &sites {
            // SAFETY: exact retail sequences verified above; idle image; full rollback on error.
            if let Err(error) = unsafe { jump_near_stub(base + rva, old, stub) } {
                tracing::warn!(%error, rva = format_args!("{rva:#x}"), "ccd pair lookup: rollback");
                for &(prev_rva, prev_old, _) in sites[..placed].iter().rev() {
                    // SAFETY: reverting sites we just placed.
                    unsafe { restore_site(base + prev_rva, prev_old) };
                }
                return;
            }
            placed += 1;
        }
        tracing::info!("ccd pair lookup: pair-list and handle lookup guards placed");
    }
}

/// 11. `CAnimDirectorComponentSecMo` collider overlap dirty-table rebuild & invalidation.
mod secmo_colliders {
    use super::restore_site;
    use crate::patch_util::{absolute_jump, holds, jump_near_stub};

    const OVERLAP_ENTRY_AT: usize = 0x4F0_14E0;
    const OVERLAP_ENTRY: [u8; 26] = [
        0x55, 0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x18, 0x48, 0x8D, 0x6C,
        0x24, 0x10, 0x83, 0xB9, 0xAC, 0x00, 0x00, 0x00, 0x00, 0x75, 0x0D,
    ];
    const OVERLAP_LOAD_AT: usize = 0x4F0_1507;
    const OVERLAP_LOAD: [u8; 16] = [
        0x8B, 0x59, 0x78, 0x4C, 0x8B, 0xB1, 0x80, 0x00, 0x00, 0x00, 0x4C, 0x89, 0xC6, 0x48, 0x89,
        0xD7,
    ];
    const OVERLAP_CONT_AT: usize = 0x4F0_1517;
    const OVERLAP_CONT: [u8; 14] = [
        0x48, 0x83, 0xEC, 0x20, 0x89, 0xD9, 0x4C, 0x89, 0xF2, 0xE8, 0xAB, 0x00, 0x00, 0x00,
    ];
    const REBUILD_PROLOGUE_AT: usize = 0x509_0B80;
    const REBUILD_PROLOGUE: [u8; 16] = [
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC,
        0x78,
    ];

    const REALLOC_COLLIDERS_WRITE_AT: usize = 0x1FC_9847;
    const REALLOC_COLLIDERS_WRITE: [u8; 6] = [0x48, 0x89, 0x5F, 0x08, 0x89, 0x37];
    const REALLOC_COLLIDERS_EPILOGUE_AT: usize = 0x1FC_984D;
    const REALLOC_COLLIDERS_EPILOGUE: [u8; 17] = [
        0x48, 0x83, 0xC4, 0x58, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41,
        0x5F, 0xC3,
    ];
    const REALLOC_CLOTHS_WRITE_AT: usize = 0x1D3_DB0B;
    const REALLOC_CLOTHS_WRITE: [u8; 6] = [0x48, 0x89, 0x47, 0x08, 0x89, 0x37];
    const REALLOC_CLOTHS_EPILOGUE_AT: usize = 0x1D3_DB11;
    const REALLOC_CLOTHS_EPILOGUE: [u8; 17] = [
        0x48, 0x83, 0xC4, 0x48, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41,
        0x5F, 0xC3,
    ];

    const PRESERVE_CHAINS_CTX_AT: usize = 0x2B9_9E8B;
    const PRESERVE_CHAINS_CTX: [u8; 22] = [
        0x49, 0x89, 0x87, 0xB0, 0x00, 0x00, 0x00, 0x41, 0x89, 0xB7, 0xA8, 0x00, 0x00, 0x00, 0x48,
        0x8B, 0x47, 0x08, 0x4C, 0x8B, 0x78, 0x40,
    ];
    const PRESERVE_SIM0_A_CTX_AT: usize = 0x2B9_9F24;
    const PRESERVE_SIM0_B_CTX_AT: usize = 0x2B9_9FA7;
    const PRESERVE_SIM0_C_CTX_AT: usize = 0x2B9_A027;
    const PRESERVE_SIM0_CTX: [u8; 22] = [
        0x49, 0x89, 0x87, 0x90, 0x00, 0x00, 0x00, 0x41, 0x89, 0xB7, 0x88, 0x00, 0x00, 0x00, 0x48,
        0x8B, 0x47, 0x08, 0x4C, 0x8B, 0x78, 0x40,
    ];
    const REDUNDANT_R15_RELOAD: [u8; 8] = [0x48, 0x8B, 0x47, 0x08, 0x4C, 0x8B, 0x78, 0x40];
    const OR_R15_DIRTY: [u8; 8] = [0x41, 0x80, 0x8F, 0x04, 0x02, 0x00, 0x00, 0x40];
    const PRESERVE_PATCH_RVAS: [usize; 4] = [0x2B9_9E99, 0x2B9_9F32, 0x2B9_9FB5, 0x2B9_A035];

    const ADD_CHAINS_DIRTY_CTX_AT: usize = 0x060_46D8;
    const ADD_CHAINS_DIRTY_CTX: [u8; 19] = [
        0x83, 0xB9, 0xCC, 0x00, 0x00, 0x00, 0x00, 0x48, 0x89, 0xCE, 0x74, 0x07, 0x80, 0x8E, 0x04,
        0x02, 0x00, 0x00, 0x40,
    ];
    const ADD_SIM0_DIRTY_CTX_AT: usize = 0x086_95BC;
    const ADD_CLOTHS_DIRTY_CTX_AT: usize = 0x42A_805A;
    const ADD_AUX_DIRTY_CTX_AT: usize = 0x42A_8240;
    const ADD_RSI_DIRTY_CTX: [u8; 16] = [
        0x83, 0xBE, 0xCC, 0x00, 0x00, 0x00, 0x00, 0x74, 0x07, 0x80, 0x8E, 0x04, 0x02, 0x00, 0x00,
        0x40,
    ];
    const JE_SKIP_7: [u8; 2] = [0x74, 0x07];
    const NOP_2: [u8; 2] = [0x90, 0x90];
    const ADD_SKIP_RVAS: [usize; 4] = [0x060_46E2, 0x086_95C3, 0x42A_8061, 0x42A_8247];

    const ANCHORS: [(usize, &[u8]); 16] = [
        (OVERLAP_ENTRY_AT, &OVERLAP_ENTRY),
        (OVERLAP_LOAD_AT, &OVERLAP_LOAD),
        (OVERLAP_CONT_AT, &OVERLAP_CONT),
        (REBUILD_PROLOGUE_AT, &REBUILD_PROLOGUE),
        (REALLOC_COLLIDERS_WRITE_AT, &REALLOC_COLLIDERS_WRITE),
        (REALLOC_COLLIDERS_EPILOGUE_AT, &REALLOC_COLLIDERS_EPILOGUE),
        (REALLOC_CLOTHS_WRITE_AT, &REALLOC_CLOTHS_WRITE),
        (REALLOC_CLOTHS_EPILOGUE_AT, &REALLOC_CLOTHS_EPILOGUE),
        (PRESERVE_CHAINS_CTX_AT, &PRESERVE_CHAINS_CTX),
        (PRESERVE_SIM0_A_CTX_AT, &PRESERVE_SIM0_CTX),
        (PRESERVE_SIM0_B_CTX_AT, &PRESERVE_SIM0_CTX),
        (PRESERVE_SIM0_C_CTX_AT, &PRESERVE_SIM0_CTX),
        (ADD_CHAINS_DIRTY_CTX_AT, &ADD_CHAINS_DIRTY_CTX),
        (ADD_SIM0_DIRTY_CTX_AT, &ADD_RSI_DIRTY_CTX),
        (ADD_CLOTHS_DIRTY_CTX_AT, &ADD_RSI_DIRTY_CTX),
        (ADD_AUX_DIRTY_CTX_AT, &ADD_RSI_DIRTY_CTX),
    ];

    pub(super) fn overlap_rebuild_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(144);
        code.extend_from_slice(&[
            0x4C, 0x89, 0xC6, 0x48, 0x89, 0xD7, 0xF6, 0x81, 0x04, 0x02, 0x00, 0x00, 0x40, 0x75,
            0x00,
        ]);
        let jne_rebuild = code.len() - 1;
        let after_rebuild = code.len();
        code.extend_from_slice(&[
            0x8B, 0x59, 0x78, 0x4C, 0x8B, 0xB1, 0x80, 0x00, 0x00, 0x00,
        ]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(OVERLAP_CONT_AT)));

        let rebuild = code.len();
        code[jne_rebuild] = (rebuild - (jne_rebuild + 1)) as u8;
        code.extend_from_slice(&[
            0x48, 0x89, 0xCB, 0x48, 0x8B, 0x83, 0xE8, 0x00, 0x00, 0x00, 0x48, 0x85, 0xC0, 0x74,
            0x00,
        ]);
        let je_no_child = code.len() - 1;
        code.extend_from_slice(&[0x48, 0x05, 0xC8, 0x00, 0x00, 0x00]);
        let no_child = code.len();
        code[je_no_child] = (no_child - (je_no_child + 1)) as u8;

        code.extend_from_slice(&[
            0x48, 0x8D, 0x4B, 0x68, 0x48, 0x8D, 0x93, 0x88, 0x00, 0x00, 0x00, 0x4C, 0x8D, 0x83,
            0x98, 0x00, 0x00, 0x00, 0x4C, 0x8D, 0x8B, 0xA8, 0x00, 0x00, 0x00, 0x4C, 0x8D, 0x93,
            0xC8, 0x00, 0x00, 0x00, 0x48, 0x83, 0xEC, 0x30, 0x4C, 0x89, 0x54, 0x24, 0x20, 0x48,
            0x89, 0x44, 0x24, 0x28, 0x48, 0xB8,
        ]);
        code.extend_from_slice(&(base.wrapping_add(REBUILD_PROLOGUE_AT) as u64).to_le_bytes());
        code.extend_from_slice(&[
            0xFF, 0xD0, 0x48, 0x83, 0xC4, 0x30, 0x80, 0xA3, 0x04, 0x02, 0x00, 0x00, 0xBF, 0x48,
            0x89, 0xD9, 0x49, 0x89, 0xF0, 0xEB, 0x00,
        ]);
        let jmp_back = code.len() - 1;
        let rel = (after_rebuild as isize) - ((jmp_back + 1) as isize);
        assert!(
            (isize::from(i8::MIN)..=isize::from(i8::MAX)).contains(&rel),
            "overlap_rebuild_stub rel8 displacement out of range: {rel}"
        );
        code[jmp_back] = rel as i8 as u8;
        code
    }

    pub(super) fn realloc_colliders_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(48);
        code.extend_from_slice(&REALLOC_COLLIDERS_WRITE);
        code.extend_from_slice(&[
            0x80, 0x8F, 0x3C, 0x01, 0x00, 0x00, 0x40, 0x48, 0x8B, 0x47, 0x28, 0x48, 0x85, 0xC0,
            0x74, 0x00,
        ]);
        let je_done = code.len() - 1;
        code.extend_from_slice(&[0x80, 0x88, 0x04, 0x02, 0x00, 0x00, 0x40]);
        let done = code.len();
        code[je_done] = (done - (je_done + 1)) as u8;
        code.extend_from_slice(&absolute_jump(base.wrapping_add(REALLOC_COLLIDERS_EPILOGUE_AT)));
        code
    }

    pub(super) fn realloc_cloths_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(32);
        code.extend_from_slice(&REALLOC_CLOTHS_WRITE);
        code.extend_from_slice(&[0x80, 0x8F, 0x6C, 0x01, 0x00, 0x00, 0x40]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(REALLOC_CLOTHS_EPILOGUE_AT)));
        code
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: caller guarantees mapped readable image.
        let ok = unsafe { ANCHORS.iter().all(|&(rva, bytes)| holds(base, size, rva, bytes)) };
        if !ok {
            tracing::warn!("secmo colliders: retail anchors did not match; skipped");
            return;
        }
        let mut placed: Vec<(usize, &'static [u8])> = Vec::with_capacity(11);
        let rollback = |placed: Vec<(usize, &'static [u8])>| {
            for (addr, old) in placed.into_iter().rev() {
                // SAFETY: reverting sites we just patched on idle code.
                unsafe { restore_site(addr, old) };
            }
        };
        let stubs: [(&'static str, usize, &'static [u8], Vec<u8>); 3] = [
            ("overlap rebuild", OVERLAP_LOAD_AT, &OVERLAP_LOAD, overlap_rebuild_stub(base)),
            ("colliders realloc", REALLOC_COLLIDERS_WRITE_AT, &REALLOC_COLLIDERS_WRITE, realloc_colliders_stub(base)),
            ("cloths realloc", REALLOC_CLOTHS_WRITE_AT, &REALLOC_CLOTHS_WRITE, realloc_cloths_stub(base)),
        ];
        for (name, rva, old, stub) in stubs {
            let addr = base + rva;
            // SAFETY: anchors verified above; idle image.
            if let Err(error) = unsafe { jump_near_stub(addr, old, &stub) } {
                tracing::warn!(site = name, %error, "secmo colliders: rollback");
                rollback(placed);
                return;
            }
            placed.push((addr, old));
        }
        for rva in PRESERVE_PATCH_RVAS {
            let addr = base + rva;
            // SAFETY: exact 8-byte redundant reload verified above.
            if let Err(error) = unsafe { victory_loader::patch(addr, &REDUNDANT_R15_RELOAD, &OR_R15_DIRTY) } {
                tracing::warn!(rva = format_args!("{rva:#x}"), %error, "secmo colliders: rollback");
                rollback(placed);
                return;
            }
            placed.push((addr, &REDUNDANT_R15_RELOAD));
        }
        for rva in ADD_SKIP_RVAS {
            let addr = base + rva;
            // SAFETY: exact 2-byte `je +7` skip verified above.
            if let Err(error) = unsafe { victory_loader::patch(addr, &JE_SKIP_7, &NOP_2) } {
                tracing::warn!(rva = format_args!("{rva:#x}"), %error, "secmo colliders: rollback");
                rollback(placed);
                return;
            }
            placed.push((addr, &JE_SKIP_7));
        }
        tracing::info!("secmo colliders: Swiss-table dirty rebuild and invalidation guards placed");
    }
}

/// 12. Leg/Foot IK solver null-bound guards across all six solver functions.
mod leg_ik_bound {
    use super::{patch_rel8, restore_site};
    use crate::patch_util::{absolute_jump, holds, jump_near_stub};

    const ASYNC_PELVIS_CHECK_AT: usize = 0x202_15C5;
    const ASYNC_PELVIS_CHECK: [u8; 11] = [
        0x48, 0x83, 0x7E, 0x08, 0x00, 0x0F, 0x84, 0x0D, 0x01, 0x00, 0x00,
    ];
    const ASYNC_PELVIS_CONT: usize = ASYNC_PELVIS_CHECK_AT + ASYNC_PELVIS_CHECK.len();
    const ASYNC_PELVIS_FALLBACK: usize = 0x202_16DD;

    const ASYNC_PELVIS_DEREF_AT: usize = 0x202_1659;
    const ASYNC_PELVIS_DEREF: [u8; 17] = [
        0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0xC4, 0xE2, 0x49, 0xAB, 0xC8, 0xC5, 0xF2, 0x58,
        0x40, 0x28,
    ];
    const ASYNC_PELVIS_DEREF_CONT: usize = ASYNC_PELVIS_DEREF_AT + ASYNC_PELVIS_DEREF.len();

    const ASYNC_FOOT_CHECK_AT: usize = 0x340_A363;
    const ASYNC_FOOT_CHECK: [u8; 7] = [0x48, 0x83, 0x7F, 0x08, 0x00, 0x74, 0x1C];
    const ASYNC_FOOT_CONT: usize = ASYNC_FOOT_CHECK_AT + ASYNC_FOOT_CHECK.len();
    const ASYNC_FOOT_FALLBACK: usize = 0x340_A386;

    const ASYNC_FOOT_DEREF_AT: usize = 0x340_A482;
    const ASYNC_FOOT_DEREF: [u8; 12] = [
        0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0xC5, 0x7A, 0x10, 0x58, 0x28,
    ];
    const ASYNC_FOOT_DEREF_CONT: usize = ASYNC_FOOT_DEREF_AT + ASYNC_FOOT_DEREF.len();

    const SYNC_PELVIS_CHECK_AT: usize = 0x00D_6243;
    const SYNC_PELVIS_CHECK: [u8; 7] = [0x48, 0x83, 0x7E, 0x08, 0x00, 0x74, 0x18];
    const SYNC_PELVIS_CONT: usize = SYNC_PELVIS_CHECK_AT + SYNC_PELVIS_CHECK.len();
    const SYNC_PELVIS_FALLBACK: usize = 0x00D_6262;

    const SYNC_PELVIS_DEREF_AT: usize = 0x00D_644C;
    const SYNC_PELVIS_DEREF: [u8; 17] = [
        0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0xC4, 0xE2, 0x41, 0xAB, 0xC8, 0xC5, 0xF2, 0x58,
        0x40, 0x28,
    ];
    const SYNC_PELVIS_DEREF_CONT: usize = SYNC_PELVIS_DEREF_AT + SYNC_PELVIS_DEREF.len();

    const SYNC_FOOT_CHECK_AT: usize = 0x00D_16FF;
    const SYNC_FOOT_CHECK: [u8; 7] = [0x48, 0x83, 0x7F, 0x08, 0x00, 0x74, 0x19];
    const SYNC_FOOT_CONT: usize = SYNC_FOOT_CHECK_AT + SYNC_FOOT_CHECK.len();
    const SYNC_FOOT_FALLBACK: usize = 0x00D_171F;

    const SYNC_FOOT_DEREF_AT: usize = 0x00D_181C;
    const SYNC_FOOT_DEREF: [u8; 12] = [
        0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0xC5, 0x7A, 0x10, 0x50, 0x28,
    ];
    const SYNC_FOOT_DEREF_CONT: usize = SYNC_FOOT_DEREF_AT + SYNC_FOOT_DEREF.len();

    const ROOT_HELPER_CHECK_AT: usize = 0x00C_AA2A;
    const ROOT_HELPER_CHECK: [u8; 10] = [0x4D, 0x85, 0xF6, 0x0F, 0x94, 0xC1, 0x08, 0xC1, 0x75, 0x5F];
    const ROOT_HELPER_CONT: usize = ROOT_HELPER_CHECK_AT + ROOT_HELPER_CHECK.len();
    const ROOT_HELPER_FALLBACK: usize = 0x00C_AA93;

    const ROOT_HELPER_DEREF_AT: usize = 0x00C_AA76;
    const ROOT_HELPER_DEREF: [u8; 27] = [
        0x49, 0x8B, 0x86, 0x28, 0x09, 0x00, 0x00, 0xC5, 0xF8, 0x59, 0xC6, 0xC4, 0xE2, 0x79, 0x18,
        0x48, 0x28, 0xC5, 0xF8, 0x5C, 0xC9, 0xC4, 0xE3, 0x79, 0x0C, 0xF9, 0x04,
    ];
    const ROOT_HELPER_DEREF_CONT: usize = ROOT_HELPER_DEREF_AT + ROOT_HELPER_DEREF.len();

    const CONTACT_Z_DEREF_AT: usize = 0x202_6FD2;
    const CONTACT_Z_DEREF: [u8; 17] = [
        0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0xC5, 0xC1, 0xC6, 0xC7, 0x01, 0xC5, 0xFA, 0x58,
        0x40, 0x28,
    ];
    const CONTACT_Z_INSERT_AT: usize = 0x202_6FE3;
    const CONTACT_Z_INSERT: [u8; 6] = [0xC4, 0xE3, 0x41, 0x21, 0xF8, 0x20];
    const CONTACT_Z_SKIP: usize = 0x202_6FE9;

    const ANCHORS: [(usize, &[u8]); 12] = [
        (ASYNC_PELVIS_CHECK_AT, &ASYNC_PELVIS_CHECK),
        (ASYNC_PELVIS_DEREF_AT, &ASYNC_PELVIS_DEREF),
        (ASYNC_FOOT_CHECK_AT, &ASYNC_FOOT_CHECK),
        (ASYNC_FOOT_DEREF_AT, &ASYNC_FOOT_DEREF),
        (SYNC_PELVIS_CHECK_AT, &SYNC_PELVIS_CHECK),
        (SYNC_PELVIS_DEREF_AT, &SYNC_PELVIS_DEREF),
        (SYNC_FOOT_CHECK_AT, &SYNC_FOOT_CHECK),
        (SYNC_FOOT_DEREF_AT, &SYNC_FOOT_DEREF),
        (ROOT_HELPER_CHECK_AT, &ROOT_HELPER_CHECK),
        (ROOT_HELPER_DEREF_AT, &ROOT_HELPER_DEREF),
        (CONTACT_Z_DEREF_AT, &CONTACT_Z_DEREF),
        (CONTACT_Z_INSERT_AT, &CONTACT_Z_INSERT),
    ];

    fn state_bound_check_stub(base: usize, load_modrm: u8, cont: usize, fallback: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        // push rax
        code.push(0x50);
        // mov rax, qword ptr [rsi/rdi + 8]; test rax, rax; je fb
        code.extend_from_slice(&[0x48, 0x8B, load_modrm, 0x08, 0x48, 0x85, 0xC0, 0x74, 0x00]);
        let je_null_comp = code.len() - 1;
        // cmp qword ptr [rax + 0x928], 0; je fb
        code.extend_from_slice(&[0x48, 0x83, 0xB8, 0x28, 0x09, 0x00, 0x00, 0x00, 0x74, 0x00]);
        let je_null_bound = code.len() - 1;
        // pop rax; jmp cont
        code.push(0x58);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(cont)));
        let fb = code.len();
        // pop rax; jmp fallback
        code.push(0x58);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(fallback)));
        patch_rel8(&mut code, je_null_comp, fb);
        patch_rel8(&mut code, je_null_bound, fb);
        code
    }

    fn pelvis_deref_stub(base: usize, vfmsub_bytes: &[u8; 5], cont: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        // vfmsub213ss (pure XMM; touches neither rax nor RFLAGS; must run before null_bound)
        code.extend_from_slice(vfmsub_bytes);
        // test rax, rax; je null_bound
        code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0x00]);
        let je_null_comp = code.len() - 1;
        // mov rax, qword ptr [rax + 0x928]; test rax, rax; je null_bound
        code.extend_from_slice(&[
            0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0x48, 0x85, 0xC0, 0x74, 0x00,
        ]);
        let je_null_bound = code.len() - 1;
        // vaddss xmm0, xmm1, dword ptr [rax + 0x28]
        code.extend_from_slice(&[0xC5, 0xF2, 0x58, 0x40, 0x28]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(cont)));
        let null_bound = code.len();
        // vmovaps xmm0, xmm1
        code.extend_from_slice(&[0xC5, 0xF8, 0x28, 0xC1]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(cont)));
        patch_rel8(&mut code, je_null_comp, null_bound);
        patch_rel8(&mut code, je_null_bound, null_bound);
        code
    }

    fn foot_deref_stub(
        base: usize,
        vmovss_bytes: &[u8; 5],
        vxorps_bytes: &[u8; 5],
        cont: usize,
    ) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        // test rax, rax; je null_bound
        code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0x00]);
        let je_null_comp = code.len() - 1;
        // mov rax, qword ptr [rax + 0x928]; test rax, rax; je null_bound
        code.extend_from_slice(&[
            0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0x48, 0x85, 0xC0, 0x74, 0x00,
        ]);
        let je_null_bound = code.len() - 1;
        code.extend_from_slice(vmovss_bytes);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(cont)));
        let null_bound = code.len();
        code.extend_from_slice(vxorps_bytes);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(cont)));
        patch_rel8(&mut code, je_null_comp, null_bound);
        patch_rel8(&mut code, je_null_bound, null_bound);
        code
    }

    fn root_helper_check_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        code.extend_from_slice(&[0x84, 0xC0, 0x75, 0x00]);
        let jne_al = code.len() - 1;
        code.extend_from_slice(&[0x4D, 0x85, 0xF6, 0x74, 0x00]);
        let je_r14 = code.len() - 1;
        code.extend_from_slice(&[0x49, 0x83, 0xBE, 0x28, 0x09, 0x00, 0x00, 0x00, 0x74, 0x00]);
        let je_bound = code.len() - 1;
        code.extend_from_slice(&absolute_jump(base.wrapping_add(ROOT_HELPER_CONT)));
        let fb = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(ROOT_HELPER_FALLBACK)));
        code[jne_al] = (fb - (jne_al + 1)) as u8;
        code[je_r14] = (fb - (je_r14 + 1)) as u8;
        code[je_bound] = (fb - (je_bound + 1)) as u8;
        code
    }

    fn root_helper_deref_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        code.extend_from_slice(&[
            0x49, 0x8B, 0x86, 0x28, 0x09, 0x00, 0x00, 0xC5, 0xF8, 0x59, 0xC6, 0x48, 0x85, 0xC0,
            0x74, 0x00,
        ]);
        let je_null = code.len() - 1;
        code.extend_from_slice(&[
            0xC4, 0xE2, 0x79, 0x18, 0x48, 0x28, 0xC5, 0xF8, 0x5C, 0xC9, 0xC4, 0xE3, 0x79, 0x0C,
            0xF9, 0x04,
        ]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(ROOT_HELPER_DEREF_CONT)));
        let null_bound = code.len();
        code.extend_from_slice(&[0xC5, 0xF8, 0x28, 0xF8]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(ROOT_HELPER_DEREF_CONT)));
        code[je_null] = (null_bound - (je_null + 1)) as u8;
        code
    }

    fn contact_z_deref_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x74, 0x00]);
        let je_comp = code.len() - 1;
        code.extend_from_slice(&[
            0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00, 0x48, 0x85, 0xC0, 0x74, 0x00,
        ]);
        let je_bound = code.len() - 1;
        code.extend_from_slice(&[
            0xC5, 0xC1, 0xC6, 0xC7, 0x01, 0xC5, 0xFA, 0x58, 0x40, 0x28,
        ]);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(CONTACT_Z_INSERT_AT)));
        let skip = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(CONTACT_Z_SKIP)));
        code[je_comp] = (skip - (je_comp + 1)) as u8;
        code[je_bound] = (skip - (je_bound + 1)) as u8;
        code
    }

    pub(super) struct Patch {
        pub(super) name: &'static str,
        pub(super) rva: usize,
        pub(super) old: &'static [u8],
        pub(super) stub: Vec<u8>,
    }

    pub(super) fn build_patches(base: usize) -> [Patch; 11] {
        [
            Patch {
                name: "async pelvis check",
                rva: ASYNC_PELVIS_CHECK_AT,
                old: &ASYNC_PELVIS_CHECK,
                stub: state_bound_check_stub(base, 0x46, ASYNC_PELVIS_CONT, ASYNC_PELVIS_FALLBACK),
            },
            Patch {
                name: "async pelvis deref",
                rva: ASYNC_PELVIS_DEREF_AT,
                old: &ASYNC_PELVIS_DEREF,
                stub: pelvis_deref_stub(base, &[0xC4, 0xE2, 0x49, 0xAB, 0xC8], ASYNC_PELVIS_DEREF_CONT),
            },
            Patch {
                name: "async foot check",
                rva: ASYNC_FOOT_CHECK_AT,
                old: &ASYNC_FOOT_CHECK,
                stub: state_bound_check_stub(base, 0x47, ASYNC_FOOT_CONT, ASYNC_FOOT_FALLBACK),
            },
            Patch {
                name: "async foot deref",
                rva: ASYNC_FOOT_DEREF_AT,
                old: &ASYNC_FOOT_DEREF,
                stub: foot_deref_stub(
                    base,
                    &[0xC5, 0x7A, 0x10, 0x58, 0x28],
                    &[0xC4, 0x41, 0x20, 0x57, 0xDB],
                    ASYNC_FOOT_DEREF_CONT,
                ),
            },
            Patch {
                name: "sync pelvis check",
                rva: SYNC_PELVIS_CHECK_AT,
                old: &SYNC_PELVIS_CHECK,
                stub: state_bound_check_stub(base, 0x46, SYNC_PELVIS_CONT, SYNC_PELVIS_FALLBACK),
            },
            Patch {
                name: "sync pelvis deref",
                rva: SYNC_PELVIS_DEREF_AT,
                old: &SYNC_PELVIS_DEREF,
                stub: pelvis_deref_stub(base, &[0xC4, 0xE2, 0x41, 0xAB, 0xC8], SYNC_PELVIS_DEREF_CONT),
            },
            Patch {
                name: "sync foot check",
                rva: SYNC_FOOT_CHECK_AT,
                old: &SYNC_FOOT_CHECK,
                stub: state_bound_check_stub(base, 0x47, SYNC_FOOT_CONT, SYNC_FOOT_FALLBACK),
            },
            Patch {
                name: "sync foot deref",
                rva: SYNC_FOOT_DEREF_AT,
                old: &SYNC_FOOT_DEREF,
                stub: foot_deref_stub(
                    base,
                    &[0xC5, 0x7A, 0x10, 0x50, 0x28],
                    &[0xC4, 0x41, 0x28, 0x57, 0xD2],
                    SYNC_FOOT_DEREF_CONT,
                ),
            },
            Patch {
                name: "root helper check",
                rva: ROOT_HELPER_CHECK_AT,
                old: &ROOT_HELPER_CHECK,
                stub: root_helper_check_stub(base),
            },
            Patch {
                name: "root helper deref",
                rva: ROOT_HELPER_DEREF_AT,
                old: &ROOT_HELPER_DEREF,
                stub: root_helper_deref_stub(base),
            },
            Patch {
                name: "contact Z deref",
                rva: CONTACT_Z_DEREF_AT,
                old: &CONTACT_Z_DEREF,
                stub: contact_z_deref_stub(base),
            },
        ]
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: caller guarantees mapped readable image.
        let ok = unsafe { ANCHORS.iter().all(|&(rva, bytes)| holds(base, size, rva, bytes)) };
        if !ok {
            tracing::warn!("leg IK bound guard: retail anchors did not match; skipped");
            return;
        }
        let patches = build_patches(base);
        let mut placed: Vec<(usize, &'static [u8])> = Vec::with_capacity(patches.len());
        for patch in &patches {
            let addr = base + patch.rva;
            // SAFETY: exact retail sequences verified above; idle image; full rollback on error.
            if let Err(error) = unsafe { jump_near_stub(addr, patch.old, &patch.stub) } {
                tracing::warn!(site = patch.name, %error, "leg IK bound guard: rollback");
                for (prev_addr, prev_old) in placed.into_iter().rev() {
                    // SAFETY: reverting sites we just placed.
                    unsafe { restore_site(prev_addr, prev_old) };
                }
                return;
            }
            placed.push((addr, patch.old));
        }
        tracing::info!("leg IK bound guard: null-bound guards placed across 6 solver functions");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_shutdown_gc_drains_and_loops_until_finalizers_settle_or_cap() {
        let mut drained = false;
        let mut remaining = 3u32;
        let (passes, last) = script_shutdown_gc::run_drain_loop(
            || drained = true,
            || {
                if remaining > 0 {
                    remaining -= 1;
                    1
                } else {
                    0
                }
            },
        );
        assert!(drained);
        assert_eq!((passes, last), (4, 0));

        let (capped, stuck) = script_shutdown_gc::run_drain_loop(|| {}, || 1);
        assert_eq!((capped, stuck), (64, 1));
    }

    #[test]
    fn wave2_stability_stubs_assemble_cleanly_within_rel8_and_rel32_bounds() {
        let base = 0x1_4000_0000usize;
        assert_eq!(world_clear_sync::publish_slot_stub(base + 0xA04_EC10).len(), 30);
        assert_eq!(
            world_clear_sync::dag_dependency_stub(base + 0x190_2FD0, base + 0x12E_C1F0).len(),
            47
        );
        assert!(!ccd_pair_lookup::walker_guard_stub(base).is_empty());
        assert!(!ccd_pair_lookup::ccd_lookup_guard_stub(base).is_empty());
        assert!(!ccd_pair_lookup::process_lookup_guard_stub(base).is_empty());
        assert!(!ccd_pair_lookup::process_tail_guard_stub(base).is_empty());
        assert!(!secmo_colliders::overlap_rebuild_stub(base).is_empty());
        assert!(!secmo_colliders::realloc_colliders_stub(base).is_empty());
        assert!(!secmo_colliders::realloc_cloths_stub(base).is_empty());
        let ik = leg_ik_bound::build_patches(base);
        assert_eq!(ik.len(), 11);
        assert!(ik.iter().all(|p| !p.stub.is_empty() && p.old.len() >= 5));
    }

    #[test]
    fn secmo_overlap_rebuild_stub_restores_r8_and_jumps_back_cleanly() {
        let base = 0x1_4000_0000usize;
        let stub = secmo_colliders::overlap_rebuild_stub(base);
        assert_eq!(stub.len(), 137);
        // Entry saves r8 in rsi (`mov rsi, r8`) and branches to rebuild at offset 39.
        assert_eq!(&stub[0..3], &[0x4C, 0x89, 0xC6]);
        assert_eq!(stub[13], 0x75);
        assert_eq!(15 + usize::from(stub[14]), 39);
        // `after_rebuild` starts at offset 15 with the displaced collider loads.
        assert_eq!(
            &stub[15..25],
            &[0x8B, 0x59, 0x78, 0x4C, 0x8B, 0xB1, 0x80, 0x00, 0x00, 0x00]
        );
        // Tail restores rcx (`mov rcx, rbx`), restores r8 (`mov r8, rsi`), and jumps to offset 15.
        assert_eq!(&stub[129..132], &[0x48, 0x89, 0xD9]);
        assert_eq!(&stub[132..135], &[0x49, 0x89, 0xF0]);
        assert_eq!(stub[135], 0xEB);
        let rel = stub[136] as i8;
        assert_eq!(rel, -122);
        assert_eq!((stub.len() as isize) + isize::from(rel), 15);
    }

    #[test]
    fn leg_ik_state_bound_check_stubs_preserve_rax_on_both_exits() {
        let base = 0x1_4000_0000usize;
        let patches = leg_ik_bound::build_patches(base);
        for (idx, expected_modrm) in [(0usize, 0x46u8), (2, 0x47), (4, 0x46), (6, 0x47)] {
            let stub = &patches[idx].stub;
            assert_eq!(stub.len(), 50, "site {}", patches[idx].name);
            // Entry: push rax; mov rax, [rsi/rdi + 8]; test rax, rax; je fb (+0x19 -> 35)
            assert_eq!(stub[0], 0x50);
            assert_eq!(&stub[1..5], &[0x48, 0x8B, expected_modrm, 0x08]);
            assert_eq!(&stub[5..9], &[0x48, 0x85, 0xC0, 0x74]);
            assert_eq!(10 + usize::from(stub[9]), 35);
            // cmp qword ptr [rax + 0x928], 0; je fb (+0x0F -> 35)
            assert_eq!(&stub[10..19], &[0x48, 0x83, 0xB8, 0x28, 0x09, 0x00, 0x00, 0x00, 0x74]);
            assert_eq!(20 + usize::from(stub[19]), 35);
            // Cont exit: pop rax; jmp [rip+0]
            assert_eq!(stub[20], 0x58);
            assert_eq!(&stub[21..27], &[0xFF, 0x25, 0, 0, 0, 0]);
            // Fallback exit (offset 35): pop rax; jmp [rip+0]
            assert_eq!(stub[35], 0x58);
            assert_eq!(&stub[36..42], &[0xFF, 0x25, 0, 0, 0, 0]);
        }
    }

    #[test]
    fn leg_ik_deref_stubs_guard_comp_and_bound_with_test_rax() {
        let base = 0x1_4000_0000usize;
        let patches = leg_ik_bound::build_patches(base);

        // Pelvis deref stubs: vfmsub first, then test rax / je null_bound, then deref + test rax / je null_bound.
        for (idx, vfmsub) in [
            (1usize, [0xC4u8, 0xE2, 0x49, 0xAB, 0xC8]),
            (5, [0xC4, 0xE2, 0x41, 0xAB, 0xC8]),
        ] {
            let stub = &patches[idx].stub;
            assert_eq!(stub.len(), 59, "site {}", patches[idx].name);
            assert_eq!(&stub[0..5], &vfmsub);
            assert_eq!(&stub[5..9], &[0x48, 0x85, 0xC0, 0x74]);
            assert_eq!(10 + usize::from(stub[9]), 41);
            assert_eq!(&stub[10..17], &[0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00]);
            assert_eq!(&stub[17..21], &[0x48, 0x85, 0xC0, 0x74]);
            assert_eq!(22 + usize::from(stub[21]), 41);
            assert_eq!(&stub[22..27], &[0xC5, 0xF2, 0x58, 0x40, 0x28]);
            // null_bound (offset 41): vmovaps xmm0, xmm1
            assert_eq!(&stub[41..45], &[0xC5, 0xF8, 0x28, 0xC1]);
        }

        // Foot deref stubs: test rax / je null_bound before deref, then deref + test rax / je null_bound.
        for (idx, vmovss, vxorps) in [
            (
                3usize,
                [0xC5u8, 0x7A, 0x10, 0x58, 0x28],
                [0xC4u8, 0x41, 0x20, 0x57, 0xDB],
            ),
            (
                7,
                [0xC5, 0x7A, 0x10, 0x50, 0x28],
                [0xC4, 0x41, 0x28, 0x57, 0xD2],
            ),
        ] {
            let stub = &patches[idx].stub;
            assert_eq!(stub.len(), 55, "site {}", patches[idx].name);
            assert_eq!(&stub[0..4], &[0x48, 0x85, 0xC0, 0x74]);
            assert_eq!(5 + usize::from(stub[4]), 36);
            assert_eq!(&stub[5..12], &[0x48, 0x8B, 0x80, 0x28, 0x09, 0x00, 0x00]);
            assert_eq!(&stub[12..16], &[0x48, 0x85, 0xC0, 0x74]);
            assert_eq!(17 + usize::from(stub[16]), 36);
            assert_eq!(&stub[17..22], &vmovss);
            assert_eq!(&stub[36..41], &vxorps);
        }
    }

    #[test]
    fn ccd_pair_lookup_skips_when_ph_level_outside_image() {
        let image = [0u8; 64];
        // SAFETY: `image` is a valid readable slice; `PH_LEVEL_RVA` lies outside `image.len()`,
        // so `install` returns early before reading or patching any address.
        unsafe { ccd_pair_lookup::install(image.as_ptr() as usize, image.len()) };
    }
}
