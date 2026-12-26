//! High-FPS & X3D stability suite for retail `1.0.2.1`:
//!
//! 1. **`event_pool`**: 64-bit safe bitmask pool allocators (`+0x55D_43A0` event pool,
//!    `+0x0AD_5DB0` lock pool), fixing bit-31 sign-extension wipe, bits 32..39 aliasing,
//!    and empty-mask OOB slot-64 returns.
//! 2. **`x3d_fixes`**:
//!    - Job context pool expansion (`+0x50C_EF40`: `0x2B86_8553` `3 -> 16`, `0xDA79_3F18` `>= 256`);
//!    - `fwPool` 8-worker load race guard (`+0x524_7960` under a recursive Win32
//!      `CRITICAL_SECTION`, plus `+0x267_7460` load-job fast return so 7 workers stay free);
//!    - Null interior bounds AABB guard (`+0x50E_7329`, returning a 16-byte-aligned inverted AABB);
//!    - Early global cbuf upload guard (`+0x4E3_10F0`, skipping `table != 0 && buf == 0` until
//!      ring pool 1 is initialized).
//! 3. **`vehicle_lod`**: Append-site guard at `+0x314_BC94` deduplicating and capping
//!    the vehicle detail extra-point list (`<= 35`) before `+0x3D4_3BD0`'s 256-float
//!    stack array overflows during high-FPS pauses.
//! 4. **`entity_lookup`**: Swiss-table probe termination guard in `+0x50E_B750`
//!    (`+0x50E_B805` null/empty check and `+0x50E_B9D1` `0x80` empty-slot stop) preventing
//!    infinite probe hangs on stale/deleted entities.
//! 5. **`task_delete_sync`**: Unifies all four subsystems updating `g_bAllowImmediateTaskDelete`
//!    (`+0x6C6_FA55`) under one gate mutex so concurrent `CTask::Delete` never destroys a task
//!    mid-update during Ped AI Phase 0.
//! 6. **`entity_components`**: Null-component guards at `+0x69_AF23` (inactive test),
//!    `+0x44F_41A4` (ped writhe state), and `+0x8_F25B` (inherited opacity source).
//! 7. **`page_transitions`**: Resets stale cross-screen animation handles at `+0x2A2_E99A`
//!    and `+0x2A2_EBEE` when a UI page container moves between screens.
//!
//! Controlled by `VICTORY_STABILITY_FIXES` (default ON; set `0` to disable the suite, or
//! individual `VICTORY_FIX_*=0` overrides).

use crate::patch_util::{env_enabled_by_default, is_retail_1021};

#[path = "stability_extra.rs"]
mod extra;

/// Installs all enabled Tier-1 stability fixes on the verified retail `1.0.2.1` image.
///
/// # Safety
/// `base..base + size` must be the mapped title image for `hash`, stay mapped for the
/// lifetime of the process, and no title thread may be executing yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !env_enabled_by_default("VICTORY_STABILITY_FIXES") {
        tracing::info!("stability: disabled by VICTORY_STABILITY_FIXES=0");
        return;
    }
    if !is_retail_1021(hash) {
        tracing::debug!("stability: unavailable for this build");
        return;
    }
    // SAFETY: forwarded from caller; each submodule checks bounds and exact bytes/hashes.
    unsafe {
        if env_enabled_by_default("VICTORY_FIX_EVENT_POOL") {
            event_pool::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_X3D") {
            x3d_fixes::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_VEHICLE_LOD") {
            vehicle_lod::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_ENTITY_LOOKUP") {
            entity_lookup::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_TASK_DELETE") {
            task_delete_sync::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_ENTITY_COMPONENTS") {
            entity_components::install(base, size);
        }
        if env_enabled_by_default("VICTORY_FIX_PAGE_TRANSITIONS") {
            page_transitions::install(base, size);
        }
        extra::install(base, size);
    }
}

/// 1. 64-bit safe bitmask pool allocators (`+0x55D_43A0` and `+0x0AD_5DB0`).
mod event_pool {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use crate::patch_util::{matches_blake3, within};

    const EVENT_ALLOC_RVA: usize = 0x55D_43A0;
    const EVENT_ALLOC_LEN: usize = 48;
    const EVENT_ALLOC_BLAKE3: &str =
        "8a64cff7216a66a94558cbf4c1edbfedd29d287e80931cec8f50aca0380ffa95";
    const EVENT_ALLOC_ENTRY: [u8; 7] = [0x48, 0x8B, 0x05, 0x59, 0x1B, 0xA1, 0x04];
    const EVENT_MASK_RVA: usize = 0x9FE_5F00;
    const EVENT_TABLE_RVA: usize = 0x9FE_5BC0;
    pub(super) const EVENT_STRIDE: usize = 8;
    pub(super) const EVENT_CAPACITY: u32 = 40;

    const LOCK_ALLOC_RVA: usize = 0x0AD_5DB0;
    const LOCK_ALLOC_LEN: usize = 55;
    const LOCK_ALLOC_BLAKE3: &str =
        "9eec7a5d6e9ff747d1abbe17bc5bbc6f721f586324ceda2291024db66641e7a6";
    const LOCK_ALLOC_ENTRY: [u8; 7] = [0x48, 0x8B, 0x05, 0x51, 0x01, 0x51, 0x09];
    const LOCK_MASK_RVA: usize = 0x9FE_5F08;
    const LOCK_TABLE_RVA: usize = 0x9FE_5D00;
    const LOCK_STRIDE: usize = 0x20;
    const LOCK_CAPACITY: u32 = 16;

    static EVENT_MASK: AtomicUsize = AtomicUsize::new(0);
    static EVENT_TABLE: AtomicUsize = AtomicUsize::new(0);
    static LOCK_MASK: AtomicUsize = AtomicUsize::new(0);
    static LOCK_TABLE: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn alloc_slot(mask: &AtomicU64, table: usize, stride: usize, capacity: u32) -> usize {
        debug_assert!(capacity > 0 && capacity < 64);
        let valid_bits = (1u64 << capacity) - 1;
        let mut spins = 0u32;
        let mut cas_fails = 0u32;
        let mut cur = mask.load(Ordering::Relaxed);
        loop {
            let available = cur & valid_bits;
            if available == 0 {
                spins = spins.wrapping_add(1);
                if spins < 128 {
                    std::hint::spin_loop();
                } else if spins < 512 {
                    std::thread::yield_now();
                } else {
                    // Genuine prolonged exhaustion: still avoid pegging 100% CPU forever.
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                cur = mask.load(Ordering::Relaxed);
                continue;
            }
            // Keep lowest free bit when uncontended; scatter retries across disjoint
            // free bits to avoid multi-core CAS herds on the same bit.
            let idx = if cas_fails == 0 {
                available.trailing_zeros()
            } else {
                let rot = (cas_fails.wrapping_mul(7)) & 63;
                (available.rotate_right(rot).trailing_zeros() + rot) & 63
            };
            let next = cur & !(1u64 << idx);
            match mask.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return table + (idx as usize) * stride,
                Err(now) => {
                    cas_fails = cas_fails.wrapping_add(1);
                    for _ in 0..(1u32 << cas_fails.min(5)) {
                        std::hint::spin_loop();
                    }
                    cur = if cas_fails <= 2 { now } else { mask.load(Ordering::Relaxed) };
                }
            }
        }
    }

    extern "system" fn alloc_event_slot() -> usize {
        let mask_ptr = EVENT_MASK.load(Ordering::Relaxed) as *const AtomicU64;
        let table = EVENT_TABLE.load(Ordering::Relaxed);
        // SAFETY: `install` published valid pointers into the mapped title `.data` section.
        let mask = unsafe { &*mask_ptr };
        alloc_slot(mask, table, EVENT_STRIDE, EVENT_CAPACITY)
    }

    extern "system" fn alloc_lock_slot() -> usize {
        let mask_ptr = LOCK_MASK.load(Ordering::Relaxed) as *const AtomicU64;
        let table = LOCK_TABLE.load(Ordering::Relaxed);
        // SAFETY: `install` published valid pointers into the mapped title `.data` section.
        let mask = unsafe { &*mask_ptr };
        alloc_slot(mask, table, LOCK_STRIDE, LOCK_CAPACITY)
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn install_one(
        name: &'static str,
        base: usize,
        size: usize,
        alloc_rva: usize,
        alloc_len: usize,
        alloc_blake3: &str,
        entry: &[u8],
        mask_rva: usize,
        table_rva: usize,
        stride: usize,
        capacity: u32,
        mask_slot: &AtomicUsize,
        table_slot: &AtomicUsize,
        hook: extern "system" fn() -> usize,
    ) {
        let table_bytes = (capacity as usize) * stride;
        if !within(size, alloc_rva, alloc_len)
            || !within(size, mask_rva, size_of::<u64>())
            || !within(size, table_rva, table_bytes)
        {
            tracing::warn!(name, "event pool: RVA outside image, skipped");
            return;
        }
        // SAFETY: bounds checked above against mapped image.
        if !unsafe { matches_blake3(base, size, alloc_rva, alloc_len, alloc_blake3) } {
            tracing::warn!(name, "event pool: BLAKE3 mismatch, keeping retail code");
            return;
        }
        mask_slot.store(base + mask_rva, Ordering::Relaxed);
        table_slot.store(base + table_rva, Ordering::Relaxed);
        // SAFETY: whole leaf verified by BLAKE3; `entry` is its first 7-byte instruction; idle image.
        match unsafe { victory_loader::replace(base + alloc_rva, entry, hook as *const () as usize) } {
            Ok(()) => tracing::info!(
                name,
                rva = format_args!("{alloc_rva:#x}"),
                capacity,
                "event pool: replaced 64-bit bitmask slot allocator"
            ),
            Err(error) => tracing::warn!(
                name,
                rva = format_args!("{alloc_rva:#x}"),
                %error,
                "event pool: allocator not replaced"
            ),
        }
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: forwarded from caller.
        unsafe {
            install_one(
                "batch_event_pool_alloc",
                base,
                size,
                EVENT_ALLOC_RVA,
                EVENT_ALLOC_LEN,
                EVENT_ALLOC_BLAKE3,
                &EVENT_ALLOC_ENTRY,
                EVENT_MASK_RVA,
                EVENT_TABLE_RVA,
                EVENT_STRIDE,
                EVENT_CAPACITY,
                &EVENT_MASK,
                &EVENT_TABLE,
                alloc_event_slot,
            );
            install_one(
                "batch_lock_pool_alloc",
                base,
                size,
                LOCK_ALLOC_RVA,
                LOCK_ALLOC_LEN,
                LOCK_ALLOC_BLAKE3,
                &LOCK_ALLOC_ENTRY,
                LOCK_MASK_RVA,
                LOCK_TABLE_RVA,
                LOCK_STRIDE,
                LOCK_CAPACITY,
                &LOCK_MASK,
                &LOCK_TABLE,
                alloc_lock_slot,
            );
        }
    }
}

/// 2. X3D high-core-count crash fixes (`job_contexts`, `fw_pool_guard`, `interior_pool_aabb`,
///    `global_cbuf_upload`).
mod x3d_fixes {
    use std::cell::UnsafeCell;
    use std::ffi::c_void;
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

    use crate::patch_util::{holds, matches_blake3, within};

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: forwarded from caller.
        unsafe {
            job_contexts::install(base, size);
            fw_pool_guard::install(base, size);
            interior_pool_aabb::install(base, size);
            global_cbuf_upload::install(base, size);
        }
    }

    pub(super) mod job_contexts {
        use super::*;

        pub(crate) const JOB_CONTEXTS_HASH: u32 = 0x2B86_8553;
        pub(crate) const JOB_CONTEXTS_MIN: u32 = 16;
        const INTERIORS_HASH: u32 = 0xDA79_3F18;
        const INTERIORS_MIN: u32 = 256;

        const POOL_SIZE_RVA: usize = 0x50C_EF40;
        const POOL_SIZE_ENTRY: [u8; 7] = [0x85, 0xD2, 0x74, 0x2A, 0x41, 0x89, 0xD2];

        #[repr(C)]
        pub(crate) struct PoolSize {
            pub(crate) hash: u32,
            pub(crate) size: i32,
            pub(crate) next: *const PoolSize,
        }

        pub(crate) extern "system" fn pool_size_hook(
            table: *const *const PoolSize,
            buckets: u32,
            hash: u32,
            default: u32,
        ) -> u32 {
            let mut size = default;
            if buckets != 0 && !table.is_null() {
                // SAFETY: title's chained hash table of `buckets` entries.
                unsafe {
                    let mut entry = *table.add((hash % buckets) as usize);
                    while !entry.is_null() {
                        if (*entry).hash == hash {
                            if (*entry).size != -1 {
                                size = (*entry).size as u32;
                            }
                            break;
                        }
                        entry = (*entry).next;
                    }
                }
            }
            match hash {
                JOB_CONTEXTS_HASH => size.max(JOB_CONTEXTS_MIN),
                INTERIORS_HASH => size.max(INTERIORS_MIN),
                _ => size,
            }
        }

        pub(super) unsafe fn install(base: usize, size: usize) {
            if !within(size, POOL_SIZE_RVA, POOL_SIZE_ENTRY.len()) {
                tracing::warn!("x3d job contexts: RVA outside image, skipped");
                return;
            }
            // SAFETY: exact 7-byte entry verified by `replace`; idle image.
            match unsafe {
                victory_loader::replace(
                    base + POOL_SIZE_RVA,
                    &POOL_SIZE_ENTRY,
                    pool_size_hook as *const () as usize,
                )
            } {
                Ok(()) => tracing::info!(
                    rva = format_args!("{POOL_SIZE_RVA:#x}"),
                    min_entries = JOB_CONTEXTS_MIN,
                    "x3d job contexts: pool_size replaced (3 -> {JOB_CONTEXTS_MIN} minimum)"
                ),
                Err(error) => tracing::warn!(
                    rva = format_args!("{POOL_SIZE_RVA:#x}"),
                    %error,
                    "x3d job contexts: pool_size not replaced"
                ),
            }
        }
    }

    pub(super) mod fw_pool_guard {
        use super::*;

        const FWPOOL_RVA: usize = 0x524_7960;
        const FWPOOL_PROLOGUE: [u8; 16] = [
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
            0xEC, 0x48,
        ];
        const EMPTY_TEST_RVA: usize = FWPOOL_RVA + 0x10;
        const EMPTY_TEST_LEN: usize = 40;
        const EMPTY_TEST_BLAKE3: &str =
            "abd7d2c65d87d19450464c17222da0df485da5fe207140566aba8bd3f92e6fd7";
        const PENDING_RVA: usize = 0x77A_CCD8;

        const LOAD_JOB_RVA: usize = 0x267_7460;
        const LOAD_JOB_LEN: usize = 81;
        const LOAD_JOB_BLAKE3: &str =
            "d95ab031dab73823e4fda0e2355968a14f55a38940fa0678c45a6d79d31ea427";
        const LOAD_JOB_ENTRY: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];

        /// Windows x86-64 `RTL_CRITICAL_SECTION` (40 bytes, natively recursive).
        #[allow(dead_code)]
        #[repr(C)]
        pub(crate) struct CriticalSection {
            debug_info: *mut c_void,
            lock_count: i32,
            recursion_count: i32,
            owning_thread: *mut c_void,
            lock_semaphore: *mut c_void,
            spin_count: usize,
        }
        const _: () = assert!(size_of::<CriticalSection>() == 40);

        #[cfg(windows)]
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn InitializeCriticalSectionAndSpinCount(
                cs: *mut CriticalSection,
                spin_count: u32,
            ) -> i32;
            pub(crate) fn TryEnterCriticalSection(cs: *mut CriticalSection) -> i32;
            pub(crate) fn EnterCriticalSection(cs: *mut CriticalSection);
            pub(crate) fn LeaveCriticalSection(cs: *mut CriticalSection);
        }

        struct RecursiveCs(UnsafeCell<std::mem::MaybeUninit<CriticalSection>>);
        // SAFETY: initialized once via `Once` before any thread acquires it; `CRITICAL_SECTION`
        // is designed for concurrent multi-thread synchronization at a fixed static address.
        unsafe impl Send for RecursiveCs {}
        unsafe impl Sync for RecursiveCs {}

        static CS: RecursiveCs = RecursiveCs(UnsafeCell::new(std::mem::MaybeUninit::uninit()));
        static CS_INIT: Once = Once::new();
        static PENDING: AtomicUsize = AtomicUsize::new(0);
        static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

        pub(crate) fn critical_section() -> *mut CriticalSection {
            CS_INIT.call_once(|| {
                #[cfg(windows)]
                // SAFETY: static storage initialized exactly once before exposure; never moved.
                unsafe {
                    let slot = (*CS.0.get()).as_mut_ptr();
                    InitializeCriticalSectionAndSpinCount(slot, 4000);
                }
            });
            CS.0.get().cast::<CriticalSection>()
        }

        #[inline(always)]
        fn cs_ptr() -> *mut CriticalSection {
            CS.0.get().cast::<CriticalSection>()
        }

        struct CsGuard(*mut CriticalSection);
        impl Drop for CsGuard {
            fn drop(&mut self) {
                #[cfg(windows)]
                // SAFETY: acquired by the owning thread before constructing `CsGuard`.
                unsafe {
                    LeaveCriticalSection(self.0);
                }
            }
        }

        fn empty(slot_idx: u32) -> bool {
            let pending = PENDING.load(Ordering::Relaxed) as *mut usize;
            if pending.is_null() {
                return false;
            }
            // SAFETY: verified title bitset global (`+0x77A_CCD8`), read atomically so
            // unsynchronized fast-path probes do not incur a formal Rust data race.
            let word = unsafe {
                let table = AtomicUsize::from_ptr(pending).load(Ordering::Acquire) as *mut u32;
                if table.is_null() {
                    return false;
                }
                AtomicU32::from_ptr(table.add(slot_idx as usize >> 5)).load(Ordering::Acquire)
            };
            (word >> (slot_idx & 31)) & 1 == 0
        }

        extern "system" fn guarded_worker(slot_idx: u32) {
            if empty(slot_idx) {
                return;
            }
            // `install()` already ran `critical_section()` before placing the detour.
            let cs = cs_ptr();
            #[cfg(windows)]
            // SAFETY: initialized once before detour; natively recursive on the owning thread.
            unsafe {
                if TryEnterCriticalSection(cs) == 0 {
                    EnterCriticalSection(cs);
                }
            }
            let _guard = CsGuard(cs);
            // SAFETY: `detour` published the relocated entry before patching.
            let orig: extern "system" fn(u32) =
                unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
            orig(slot_idx);
        }

        #[repr(C)]
        struct LoadJob {
            _head: [u64; 2],
            _next: *const AtomicU32,
            ended: *const AtomicU32,
        }

        extern "system" fn leave_to_the_starter(job: *const LoadJob) -> u8 {
            if !job.is_null() {
                // SAFETY: title's `LoadJob` passed to `+0x267_7460`; `ended` is the shared atomic counter.
                unsafe {
                    if let Some(ended) = (*job).ended.as_ref() {
                        ended.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            1
        }

        pub(super) unsafe fn install(base: usize, size: usize) {
            // SAFETY: bounds checked by `holds` against caller's mapped image.
            if !unsafe { holds(base, size, FWPOOL_RVA, &FWPOOL_PROLOGUE) } {
                tracing::warn!(
                    rva = format_args!("{FWPOOL_RVA:#x}"),
                    "x3d fwPool guard: prologue mismatch, skipped"
                );
                return;
            }
            if within(size, PENDING_RVA, 8)
                // SAFETY: bounds checked by `matches_blake3` against caller's mapped image.
                && unsafe { matches_blake3(base, size, EMPTY_TEST_RVA, EMPTY_TEST_LEN, EMPTY_TEST_BLAKE3) }
            {
                PENDING.store(base + PENDING_RVA, Ordering::Relaxed);
            } else {
                tracing::warn!("x3d fwPool guard: empty-slot check mismatch; empty slots still take lock");
            }
            let _ = critical_section();
            // SAFETY: verified 16-byte position-independent prologue; idle image.
            match unsafe {
                victory_loader::detour(
                    base + FWPOOL_RVA,
                    &FWPOOL_PROLOGUE,
                    &[],
                    guarded_worker as *const () as usize,
                    &ORIGINAL,
                )
            } {
                Ok(()) => tracing::info!(
                    rva = format_args!("{FWPOOL_RVA:#x}"),
                    "x3d fwPool guard: serialized 8-worker load phase (CRITICAL_SECTION)"
                ),
                Err(error) => {
                    tracing::warn!(rva = format_args!("{FWPOOL_RVA:#x}"), %error, "x3d fwPool guard: not placed");
                    return;
                }
            }
            // SAFETY: bounds checked by `matches_blake3`.
            if unsafe { matches_blake3(base, size, LOAD_JOB_RVA, LOAD_JOB_LEN, LOAD_JOB_BLAKE3) } {
                // SAFETY: verified 81-byte function; `LOAD_JOB_ENTRY` is its 7-byte prologue; idle image.
                match unsafe {
                    victory_loader::replace(
                        base + LOAD_JOB_RVA,
                        &LOAD_JOB_ENTRY,
                        leave_to_the_starter as *const () as usize,
                    )
                } {
                    Ok(()) => tracing::info!(
                        rva = format_args!("{LOAD_JOB_RVA:#x}"),
                        "x3d fwPool load: starter runs every slot, 7 worker threads stay free"
                    ),
                    Err(error) => tracing::warn!(
                        rva = format_args!("{LOAD_JOB_RVA:#x}"),
                        %error,
                        "x3d fwPool load: jobs still queue on lock"
                    ),
                }
            }
        }
    }

    pub(super) mod interior_pool_aabb {
        use super::*;

        const CALL_RVA: usize = 0x50E_7329;
        const CALL_BYTES: [u8; 5] = [0xE8, 0xE2, 0x02, 0x00, 0x00];
        const CONTEXT_RVA: usize = 0x50E_7321;
        const CONTEXT_LEN: usize = 41;
        const CONTEXT_BLAKE3: &str =
            "c2aba0a4af4ba89b41a3adad9456dc7fd8d0ff5d8bc57f6445ef745b4a15446f";
        const CALLEE_RVA: usize = 0x50E_7610;
        const CALLEE_BYTES: [u8; 5] = [0x48, 0x8D, 0x41, 0x70, 0xC3];
        pub(crate) const AABB_OFFSET: usize = 0x70;

        #[allow(dead_code)]
        #[repr(C, align(16))]
        pub(crate) struct EmptyAabb {
            pub(crate) min: [f32; 4],
            pub(crate) max: [f32; 4],
        }

        static EMPTY_AABB: EmptyAabb = EmptyAabb {
            min: [1.0, 1.0, 1.0, 0.0],
            max: [-1.0, -1.0, -1.0, 0.0],
        };
        pub(crate) static NULL_SKIPPED: AtomicU64 = AtomicU64::new(0);

        #[cold]
        #[inline(never)]
        fn null_fallback() -> usize {
            let skipped = NULL_SKIPPED.fetch_add(1, Ordering::Relaxed) + 1;
            if skipped == 1 || skipped.is_power_of_two() {
                tracing::info!(
                    skipped,
                    "x3d interior pool AABB: skipped null bounds pointer (title+0x50e7329)"
                );
            }
            (&raw const EMPTY_AABB) as usize
        }

        pub(crate) extern "system" fn guarded(obj: usize) -> usize {
            if obj != 0 {
                return obj + AABB_OFFSET;
            }
            null_fallback()
        }

        pub(super) unsafe fn install(base: usize, size: usize) {
            // SAFETY: bounds checked by helpers against caller's mapped image.
            let ok = unsafe {
                matches_blake3(base, size, CONTEXT_RVA, CONTEXT_LEN, CONTEXT_BLAKE3)
                    && holds(base, size, CALLEE_RVA, &CALLEE_BYTES)
                    && holds(base, size, CALL_RVA, &CALL_BYTES)
            };
            if !ok {
                tracing::warn!("x3d interior pool AABB: bytes differ, skipped");
                return;
            }
            // SAFETY: verified direct 5-byte `call rel32` site; idle image.
            match unsafe {
                victory_loader::call_site(base + CALL_RVA, &CALL_BYTES, guarded as *const () as usize)
            } {
                Ok(()) => tracing::info!(
                    site = format_args!("{CALL_RVA:#x}"),
                    "x3d interior pool AABB guard: placed"
                ),
                Err(error) => tracing::warn!(
                    site = format_args!("{CALL_RVA:#x}"),
                    %error,
                    "x3d interior pool AABB guard: not placed"
                ),
            }
        }
    }

    pub(super) mod global_cbuf_upload {
        use super::*;

        const UPLOAD_RVA: usize = 0x4E3_10F0;
        const UPLOAD_PROLOGUE: [u8; 10] = [
            0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x70,
        ];
        const RING1_BASE_RVA: usize = 0x77A_E318;
        const RING1_STATE_RVA: usize = 0x77A_E348;

        static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
        static RING1_BASE: AtomicUsize = AtomicUsize::new(0);
        static RING1_STATE: AtomicUsize = AtomicUsize::new(0);
        static READY: AtomicBool = AtomicBool::new(false);
        static SKIPPED: AtomicU64 = AtomicU64::new(0);

        #[inline]
        pub(crate) fn should_skip(table: u64, buf: u64, ring1_base: u64, ring1_state: u64) -> bool {
            table != 0 && buf == 0 && (ring1_base == 0 || ring1_state == 0)
        }

        extern "system" fn guarded(ctx: u64, table: u64, buf: u64) -> u64 {
            // SAFETY: `detour` published the relocated entry before patching.
            let original: extern "system" fn(u64, u64, u64) -> u64 =
                unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
            if table == 0 || buf != 0 || READY.load(Ordering::Acquire) {
                return original(ctx, table, buf);
            }
            let base_addr = RING1_BASE.load(Ordering::Relaxed);
            let state_addr = RING1_STATE.load(Ordering::Relaxed);
            // SAFETY: 8-byte-aligned title globals checked within image at install.
            let ring1_base = unsafe { (base_addr as *const u64).read_volatile() };
            std::sync::atomic::fence(Ordering::Acquire);
            let ring1_state = unsafe { (state_addr as *const u64).read_volatile() };
            if should_skip(table, buf, ring1_base, ring1_state) {
                let skipped = SKIPPED.fetch_add(1, Ordering::Relaxed) + 1;
                if skipped.is_power_of_two() {
                    tracing::info!(
                        skipped,
                        "x3d global cbuf upload guard: skipped early upload before ring pool 1 init"
                    );
                }
                return 0;
            }
            READY.store(true, Ordering::Release);
            original(ctx, table, buf)
        }

        pub(super) unsafe fn install(base: usize, size: usize) {
            if !within(size, RING1_BASE_RVA, 8)
                || !within(size, RING1_STATE_RVA, 8)
                // SAFETY: bounds checked by `holds`.
                || !unsafe { holds(base, size, UPLOAD_RVA, &UPLOAD_PROLOGUE) }
            {
                tracing::warn!("x3d global cbuf upload guard: mismatch, skipped");
                return;
            }
            RING1_BASE.store(base + RING1_BASE_RVA, Ordering::Relaxed);
            RING1_STATE.store(base + RING1_STATE_RVA, Ordering::Relaxed);
            READY.store(false, Ordering::Relaxed);
            // SAFETY: verified 10-byte position-independent prologue; idle image.
            match unsafe {
                victory_loader::detour(
                    base + UPLOAD_RVA,
                    &UPLOAD_PROLOGUE,
                    &[],
                    guarded as *const () as usize,
                    &ORIGINAL,
                )
            } {
                Ok(()) => tracing::info!(
                    rva = format_args!("{UPLOAD_RVA:#x}"),
                    "x3d global cbuf upload guard: placed"
                ),
                Err(error) => tracing::warn!(
                    rva = format_args!("{UPLOAD_RVA:#x}"),
                    %error,
                    "x3d global cbuf upload guard: not placed"
                ),
            }
        }
    }
}

/// 3. Append-site guard preventing stack buffer overflow in vehicle LOD distances (`+0x314_BC94`).
mod vehicle_lod {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use crate::patch_util::{call_near_stub, holds, matches_blake3, within};

    const APPEND_CONTEXT_RVA: usize = 0x314_BC8F;
    const APPEND_CONTEXT_BYTES: [u8; 23] = [
        0x48, 0x8B, 0x54, 0x24, 0x40, 0x8B, 0x85, 0xCC, 0x04, 0x00, 0x00, 0x3B, 0x85, 0xC8, 0x04,
        0x00, 0x00, 0x0F, 0x85, 0xB1, 0x02, 0x00, 0x00,
    ];
    const APPEND_GUARD_RVA: usize = 0x314_BC94;
    const APPEND_GUARD_BYTES: [u8; 12] = [
        0x8B, 0x85, 0xCC, 0x04, 0x00, 0x00, 0x3B, 0x85, 0xC8, 0x04, 0x00, 0x00,
    ];
    const APPEND_STORE_RVA: usize = 0x314_BF57;
    const APPEND_STORE_LEN: usize = 45;
    const APPEND_STORE_BLAKE3: &str =
        "ce2397370d836b8df349c7b585a71239fac71d4a52a1ccfed75b2cd4a0d88b43";

    const STACK_ARRAY_INIT_RVA: usize = 0x3D4_3CE7;
    const STACK_ARRAY_INIT_BYTES: [u8; 12] = [
        0x48, 0xC7, 0x84, 0x24, 0xB8, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    ];
    const EXTRA_COUNT_LOAD_RVA: usize = 0x3D4_3E00;
    const EXTRA_COUNT_LOAD_BYTES: [u8; 7] = [0x44, 0x8B, 0xA6, 0xCC, 0x04, 0x00, 0x00];
    const EXTRA_PTR_LOAD_RVA: usize = 0x3D4_3E15;
    const EXTRA_PTR_LOAD_BYTES: [u8; 7] = [0x4C, 0x8B, 0xAE, 0xD0, 0x04, 0x00, 0x00];
    const CAM_COUNT_CMP_RVA: usize = 0x3D4_4284;
    const CAM_COUNT_CMP_BYTES: [u8; 7] = [0x83, 0x3D, 0x19, 0x2D, 0xE1, 0x06, 0x00];
    const EXTRA_RESET_RVA: usize = 0x3D4_4BD4;
    const EXTRA_RESET_BYTES: [u8; 10] = [0xC7, 0x86, 0xCC, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    const APPEND_PUSH1_RVA: usize = 0x51E_CE45;
    const APPEND_PUSH1_BYTES: [u8; 18] = [
        0x41, 0x8B, 0x4E, 0x04, 0x8D, 0x41, 0x01, 0x41, 0x89, 0x46, 0x04, 0xC4, 0xC1, 0x7A, 0x11,
        0x44, 0x8E, 0x08,
    ];
    const APPEND_PUSH2_RVA: usize = 0x51E_CF70;
    const APPEND_PUSH2_BYTES: [u8; 16] = [
        0x41, 0x89, 0xC1, 0xFF, 0xC0, 0x41, 0x89, 0x46, 0x04, 0xC4, 0x81, 0x7A, 0x11, 0x6C, 0x8E,
        0x08,
    ];

    const CAM_COUNT_RVA: usize = 0xAB5_6FA4;
    pub(super) const STACK_DISTANCES_CAP: usize = 0x100;
    pub(super) const MAX_SECONDARY_CAMS: u32 = 6;
    pub(super) const MAX_SAFE_EXTRA: usize =
        (STACK_DISTANCES_CAP / (MAX_SECONDARY_CAMS as usize + 1)) - 1;
    const EXTRA_COUNT_OFFSET: usize = 0x4CC;
    const EXTRA_PTR_OFFSET: usize = 0x4D0;
    pub(super) const EXTRA_ENTRY_STRIDE: usize = 0x20;
    const EXTRA_KEY_LEN: usize = 21;

    const SHORT_ANCHORS: [(usize, &[u8]); 8] = [
        (APPEND_CONTEXT_RVA, &APPEND_CONTEXT_BYTES),
        (STACK_ARRAY_INIT_RVA, &STACK_ARRAY_INIT_BYTES),
        (EXTRA_COUNT_LOAD_RVA, &EXTRA_COUNT_LOAD_BYTES),
        (EXTRA_PTR_LOAD_RVA, &EXTRA_PTR_LOAD_BYTES),
        (CAM_COUNT_CMP_RVA, &CAM_COUNT_CMP_BYTES),
        (EXTRA_RESET_RVA, &EXTRA_RESET_BYTES),
        (APPEND_PUSH1_RVA, &APPEND_PUSH1_BYTES),
        (APPEND_PUSH2_RVA, &APPEND_PUSH2_BYTES),
    ];

    static CAM_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CLAMPED: AtomicU64 = AtomicU64::new(0);

    #[inline]
    pub(super) fn max_extra_entries(cam_count: u32) -> usize {
        let per_point = cam_count.saturating_add(1).max(MAX_SECONDARY_CAMS + 1) as usize;
        (STACK_DISTANCES_CAP / per_point).saturating_sub(1)
    }

    #[inline]
    pub(super) fn max_before_append(cam_count: u32) -> usize {
        max_extra_entries(cam_count).saturating_sub(1)
    }

    #[inline(always)]
    fn key_parts(entry: &[u8; EXTRA_ENTRY_STRIDE]) -> (u64, u64, u32, u8) {
        (
            u64::from_ne_bytes(entry[0..8].try_into().unwrap()),
            u64::from_ne_bytes(entry[8..16].try_into().unwrap()),
            u32::from_ne_bytes(entry[16..20].try_into().unwrap()),
            entry[20],
        )
    }

    #[inline(always)]
    fn key_hash(k: (u64, u64, u32, u8)) -> usize {
        let mut h = k.0.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ k.1.rotate_left(17)
            ^ u64::from(k.2).wrapping_mul(0xBF58_476D_1CE4_E5B9)
            ^ u64::from(k.3);
        h ^= h >> 32;
        (h as usize) & 63
    }

    /// Deduplicates `entries` in-place by their 21-byte semantic payload, keeping at most
    /// `max_extra` most recent distinct entries in chronological order.
    pub(super) fn compact_extra_entries(
        entries: &mut [[u8; EXTRA_ENTRY_STRIDE]],
        max_extra: usize,
    ) -> usize {
        if entries.len() <= max_extra {
            return entries.len();
        }
        let cap = max_extra.min(MAX_SAFE_EXTRA);
        if cap == 0 {
            return 0;
        }
        const _: () = assert!(EXTRA_KEY_LEN == 21 && MAX_SAFE_EXTRA < 64);
        let mut slots = [u8::MAX; 64];
        let mut kept = [const {
            std::mem::MaybeUninit::<[u8; EXTRA_ENTRY_STRIDE]>::uninit()
        }; MAX_SAFE_EXTRA];
        let mut kept_len = 0usize;
        for entry in entries.iter().rev() {
            let key = key_parts(entry);
            let mut pos = key_hash(key);
            let mut found = false;
            loop {
                let idx = slots[pos];
                if idx == u8::MAX {
                    break;
                }
                // SAFETY: `slots[pos]` only stores indices `< kept_len`, initialized below.
                let existing = unsafe { kept[usize::from(idx)].assume_init_ref() };
                if key_parts(existing) == key {
                    found = true;
                    break;
                }
                pos = (pos + 1) & 63;
            }
            if !found {
                slots[pos] = kept_len as u8;
                kept[kept_len].write(*entry);
                kept_len += 1;
                if kept_len == cap {
                    break;
                }
            }
        }
        for i in 0..kept_len {
            // SAFETY: indices `0..kept_len` were initialized above.
            entries[kept_len - 1 - i] = unsafe { kept[i].assume_init() };
        }
        kept_len
    }

    unsafe fn sanitize_before_append(this: *mut u8, cam_count: u32) -> Option<(u32, u32)> {
        if this.is_null() {
            return None;
        }
        // SAFETY: live vehicle detail component at `rbp` (`+0x4CC` count, `+0x4D0` buffer ptr).
        unsafe {
            let count_ptr = this.add(EXTRA_COUNT_OFFSET).cast::<u32>();
            let count = count_ptr.read();
            if count == 0 {
                return None;
            }
            let data_ptr = this
                .add(EXTRA_PTR_OFFSET)
                .cast::<*mut [u8; EXTRA_ENTRY_STRIDE]>()
                .read();
            if data_ptr.is_null() {
                count_ptr.write(0);
                return Some((count, 0));
            }
            let limit = max_before_append(cam_count);
            if (count as usize) <= limit {
                return None;
            }
            let entries = std::slice::from_raw_parts_mut(data_ptr, count as usize);
            let kept = compact_extra_entries(entries, limit) as u32;
            count_ptr.write(kept);
            Some((count, kept))
        }
    }

    extern "system" fn compact_before_append(component: *mut u8) {
        let cam_count_addr = CAM_COUNT.load(Ordering::Relaxed);
        let cam_count = if cam_count_addr != 0 {
            // SAFETY: 4-byte-aligned title global verified within image.
            unsafe { (cam_count_addr as *const u32).read_volatile() }
        } else {
            MAX_SECONDARY_CAMS
        };
        // SAFETY: `component` is `rbp` at `title+0x314_BC94`.
        if let Some((old_count, new_count)) = unsafe { sanitize_before_append(component, cam_count) } {
            let clamped = CLAMPED.fetch_add(1, Ordering::Relaxed) + 1;
            if clamped == 1 || clamped.is_power_of_two() {
                tracing::info!(
                    clamped,
                    old_count,
                    new_count,
                    cam_count,
                    "vehicle LOD distances: compacted extra-point list before append"
                );
            }
        }
    }

    fn append_guard_stub(helper_addr: usize) -> Vec<u8> {
        let mut slow_path = Vec::with_capacity(32);
        slow_path.push(0x52); // push rdx (saves live rdx, aligns rsp % 16 == 0)
        slow_path.extend_from_slice(&[0x48, 0x83, 0xEC, 0x20]); // sub rsp, 0x20
        slow_path.extend_from_slice(&[0x48, 0x89, 0xE9]); // mov rcx, rbp
        slow_path.extend_from_slice(&[0x48, 0xB8]); // movabs rax, helper_addr
        slow_path.extend_from_slice(&(helper_addr as u64).to_le_bytes());
        slow_path.extend_from_slice(&[0xFF, 0xD0]); // call rax
        slow_path.extend_from_slice(&[0x48, 0x83, 0xC4, 0x20]); // add rsp, 0x20
        slow_path.push(0x5A); // pop rdx
        slow_path.extend_from_slice(&[0x8B, 0x85, 0xCC, 0x04, 0x00, 0x00]); // mov eax, [rbp+0x4cc]

        let skip = i8::try_from(slow_path.len()).expect("slow path fits in rel8");
        let mut stub = Vec::with_capacity(11 + slow_path.len() + 7);
        stub.extend_from_slice(&[0x8B, 0x85, 0xCC, 0x04, 0x00, 0x00]); // mov eax, [rbp+0x4cc]
        stub.extend_from_slice(&[0x83, 0xF8, MAX_SAFE_EXTRA as u8]); // cmp eax, 35
        stub.extend_from_slice(&[0x72, skip as u8]); // jb .done
        stub.extend_from_slice(&slow_path);
        stub.extend_from_slice(&[0x3B, 0x85, 0xC8, 0x04, 0x00, 0x00]); // cmp eax, [rbp+0x4c8]
        stub.push(0xC3); // ret
        stub
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        if !within(size, CAM_COUNT_RVA, size_of::<u32>()) {
            tracing::warn!("vehicle LOD distances: camera count RVA outside image, skipped");
            return;
        }
        // SAFETY: bounds checked by helpers against caller's mapped image.
        let store_ok =
            unsafe { matches_blake3(base, size, APPEND_STORE_RVA, APPEND_STORE_LEN, APPEND_STORE_BLAKE3) };
        let anchors_ok = SHORT_ANCHORS
            .iter()
            // SAFETY: as above.
            .all(|&(rva, expected)| unsafe { holds(base, size, rva, expected) });
        if !store_ok || !anchors_ok {
            tracing::warn!("vehicle LOD distances: retail bytes differ, skipped");
            return;
        }
        CAM_COUNT.store(base + CAM_COUNT_RVA, Ordering::Relaxed);
        let stub = append_guard_stub(compact_before_append as *const () as usize);
        // SAFETY: verified 12-byte instruction pair at `+0x314_BC94`, no mid-sequence branch targets;
        // stub preserves all live registers; idle image.
        match unsafe { call_near_stub(base + APPEND_GUARD_RVA, &APPEND_GUARD_BYTES, &stub) } {
            Ok(()) => tracing::info!(
                rva = format_args!("{APPEND_GUARD_RVA:#x}"),
                max_safe_extra = MAX_SAFE_EXTRA,
                "vehicle LOD distances: append guard placed"
            ),
            Err(error) => tracing::warn!(
                rva = format_args!("{APPEND_GUARD_RVA:#x}"),
                %error,
                "vehicle LOD distances: guard not placed"
            ),
        }
    }
}

/// 4. Swiss-table probe termination fix for draw-list entity lookup (`+0x50E_B750`).
mod entity_lookup {
    use crate::patch_util::{absolute_jump, holds, jump_near_stub};

    const CAP_LOAD_AT: usize = 0x50E_B7B1;
    const CAP_LOAD: [u8; 7] = [0x44, 0x8B, 0x15, 0x90, 0x44, 0x68, 0x03];
    const DEC_CAP_AT: usize = 0x50E_B7DD;
    const DEC_CAP: [u8; 3] = [0x41, 0xFF, 0xCA];
    const PTR_LOAD_AT: usize = 0x50E_B7F4;
    const PTR_LOAD: [u8; 7] = [0x48, 0x8B, 0x15, 0x55, 0x44, 0x68, 0x03];
    const SETUP_XMM0_AT: usize = 0x50E_B805;
    const SETUP_XMM0: [u8; 10] = [0xC4, 0xC1, 0x79, 0x6E, 0xC3, 0xC4, 0xE2, 0x79, 0x78, 0xC0];
    const LOOP_HEAD_AT: usize = 0x50E_B80F;
    const LOOP_HEAD: [u8; 29] = [
        0x44, 0x21, 0xD0, 0x48, 0x8D, 0x1C, 0xC0, 0x48, 0xC1, 0xE3, 0x04, 0xC5, 0xF9, 0x74, 0x0C,
        0x1A, 0xC5, 0x79, 0xD7, 0xD9, 0x45, 0x85, 0xDB, 0x0F, 0x84, 0xA5, 0x01, 0x00, 0x00,
    ];
    const EPILOGUE_AT: usize = 0x50E_B910;
    const EPILOGUE: [u8; 17] = [
        0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41,
        0x5F, 0xC3,
    ];
    const MISS_TAIL_AT: usize = 0x50E_B9C6;
    const MISS_TAIL: [u8; 18] = [
        0xC4, 0xC2, 0x08, 0xF3, 0xCE, 0x0F, 0x85, 0x62, 0xFE, 0xFF, 0xFF, 0xFF, 0xC0, 0xE9, 0x37,
        0xFE, 0xFF, 0xFF,
    ];
    const MISS_NEXT_AT: usize = 0x50E_B9D1;
    const MISS_NEXT: [u8; 7] = [0xFF, 0xC0, 0xE9, 0x37, 0xFE, 0xFF, 0xFF];

    const ANCHORS: [(usize, &[u8]); 7] = [
        (CAP_LOAD_AT, &CAP_LOAD),
        (DEC_CAP_AT, &DEC_CAP),
        (PTR_LOAD_AT, &PTR_LOAD),
        (SETUP_XMM0_AT, &SETUP_XMM0),
        (LOOP_HEAD_AT, &LOOP_HEAD),
        (EPILOGUE_AT, &EPILOGUE),
        (MISS_TAIL_AT, &MISS_TAIL),
    ];

    fn entry_guard_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        code.extend_from_slice(&[0x48, 0x85, 0xD2, 0x74, 0x00]); // test rdx, rdx; je epilogue
        let je_null = code.len() - 1;
        code.extend_from_slice(&[0x41, 0x83, 0xFA, 0xFF, 0x74, 0x00]); // cmp r10d, -1; je epilogue
        let je_empty = code.len() - 1;
        code.extend_from_slice(&SETUP_XMM0);
        code.extend_from_slice(&absolute_jump(base.wrapping_add(LOOP_HEAD_AT)));
        let epilogue = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(EPILOGUE_AT)));
        code[je_null] = (epilogue - (je_null + 1)) as u8;
        code[je_empty] = (epilogue - (je_empty + 1)) as u8;
        code
    }

    fn miss_guard_stub(base: usize) -> Vec<u8> {
        let mut code = Vec::with_capacity(64);
        code.extend_from_slice(&[
            0x48, 0x8D, 0x1C, 0xC0, // lea rbx, [rax + rax*8]
            0x48, 0xC1, 0xE3, 0x04, // shl rbx, 4
            0xC5, 0xF9, 0x6F, 0x0C, 0x1A, // vmovdqa xmm1, [rdx + rbx]
            0xC4, 0xE2, 0x71, 0x08, 0xC9, // vpsignb xmm1, xmm1, xmm1
            0xC5, 0x79, 0xD7, 0xD9, // vpmovmskb r11d, xmm1
            0x45, 0x85, 0xDB, // test r11d, r11d
            0x75, 0x00, // jne epilogue
        ]);
        let jne_epilogue = code.len() - 1;
        code.extend_from_slice(&[0xFF, 0xC0]); // inc eax
        code.extend_from_slice(&absolute_jump(base.wrapping_add(LOOP_HEAD_AT)));
        let epilogue = code.len();
        code.extend_from_slice(&absolute_jump(base.wrapping_add(EPILOGUE_AT)));
        code[jne_epilogue] = (epilogue - (jne_epilogue + 1)) as u8;
        code
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !ANCHORS.iter().all(|&(rva, expected)| unsafe { holds(base, size, rva, expected) }) {
            tracing::warn!("entity lookup: retail bytes differ, probe guard skipped");
            return;
        }
        let miss = miss_guard_stub(base);
        let entry = entry_guard_stub(base);
        // SAFETY: verified idle code; stubs preserve all live registers and jump only to
        // `LOOP_HEAD_AT` or `EPILOGUE_AT`.
        if let Err(error) = unsafe { jump_near_stub(base + MISS_NEXT_AT, &MISS_NEXT, &miss) } {
            tracing::warn!(%error, "entity lookup: could not place empty-slot probe guard");
            return;
        }
        // SAFETY: as above.
        if let Err(error) = unsafe { jump_near_stub(base + SETUP_XMM0_AT, &SETUP_XMM0, &entry) } {
            tracing::warn!(%error, "entity lookup: could not place empty-table guard, restoring probe");
            // SAFETY: revert the idle `MISS_NEXT` site we just patched.
            let written = unsafe { std::slice::from_raw_parts((base + MISS_NEXT_AT) as *const u8, MISS_NEXT.len()) }.to_vec();
            let _ = unsafe { victory_loader::patch(base + MISS_NEXT_AT, &written, &MISS_NEXT) };
            return;
        }
        tracing::info!("entity lookup: Swiss-table probe guard placed");
    }
}

/// 5. Linearizes all four subsystems controlling `g_bAllowImmediateTaskDelete` (`+0x6C6_FA55`).
mod task_delete_sync {
    use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

    use crate::patch_util::{holds, matches_blake3, within};

    const FLAG_RVA: usize = 0x6C6_FA55;
    const REFCOUNT_RVA: usize = 0x712_77D8;
    const SIM_DAG_FLAGS_OFFSET: usize = 0x480;

    const SET_IMMEDIATE_RVA: usize = 0x51E_E620;
    const SET_IMMEDIATE_BYTES: [u8; 7] = [0x88, 0x0D, 0x2F, 0x14, 0xA8, 0x01, 0xC3];

    const DAG_ACQUIRE_RVA: usize = 0x51E_E600;
    const DAG_ACQUIRE_BYTES: [u8; 25] = [
        0xB8, 0x01, 0x00, 0x00, 0x00, 0xF0, 0x0F, 0xC1, 0x05, 0xCB, 0x91, 0xF3, 0x01, 0x85, 0xC0,
        0x74, 0x01, 0xC3, 0x31, 0xC9, 0xE9, 0x07, 0x00, 0x00, 0x00,
    ];

    const DAG_RELEASE_RVA: usize = 0x509_8920;
    const DAG_RELEASE_BYTES: [u8; 17] = [
        0xF0, 0xFF, 0x0D, 0xB1, 0xEE, 0x08, 0x02, 0x74, 0x01, 0xC3, 0xB1, 0x01, 0xE9, 0xEF, 0x5C,
        0x15, 0x00,
    ];

    const SIM_DAG_FLAGS_RVA: usize = 0x20A_6230;
    const SIM_DAG_FLAGS_LEN: usize = 51;
    const SIM_DAG_FLAGS_BLAKE3: &str =
        "65f03c566b12bbab29c86ec150e8a1bd95497cf50fd50be2553dcda0b7b0d181";
    const SIM_DAG_FLAGS_ENTRY: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xEC, 0x28];

    const PED_AI_ENTER_CONTEXT_RVA: usize = 0x9_383F;
    const PED_AI_ENTER_CONTEXT_BYTES: [u8; 21] = [
        0x80, 0x3D, 0x0F, 0xC2, 0xBD, 0x06, 0x01, 0x75, 0x0C, 0x31, 0xC9, 0x48, 0x83, 0xC4, 0x30,
        0x5E, 0xE9, 0xCC, 0xAD, 0x15, 0x05,
    ];
    const PED_AI_ENTER_JNE_RVA: usize = 0x9_3846;
    const PED_AI_ENTER_JNE_OLD: [u8; 2] = [0x75, 0x0C];
    const PED_AI_ENTER_JNE_PATCH: [u8; 2] = [0x90, 0x90];
    const PED_AI_ENTER_JMP_RVA: usize = 0x9_384F;
    const PED_AI_ENTER_JMP_BYTES: [u8; 5] = [0xE9, 0xCC, 0xAD, 0x15, 0x05];

    const PED_AI_LEAVE_CALL_RVA: usize = 0x9_36DF;
    const PED_AI_LEAVE_CALL_BYTES: [u8; 5] = [0xE8, 0x3C, 0xAF, 0x15, 0x05];

    const SCOPED_ENTER_CONTEXT_RVA: usize = 0x5BA_6ED7;
    const SCOPED_ENTER_CONTEXT_BYTES: [u8; 20] = [
        0x40, 0x8A, 0x2D, 0x77, 0x8B, 0x0C, 0x01, 0x40, 0x80, 0xFD, 0x01, 0x75, 0x07, 0x31, 0xC9,
        0xE8, 0x35, 0x77, 0x64, 0xFF,
    ];
    const SCOPED_ENTER_LOAD_RVA: usize = 0x5BA_6ED7;
    const SCOPED_ENTER_LOAD_OLD: [u8; 7] = [0x40, 0x8A, 0x2D, 0x77, 0x8B, 0x0C, 0x01];
    const SCOPED_ENTER_LOAD_PATCH: [u8; 7] = [0x40, 0xB5, 0x01, 0x90, 0x90, 0x90, 0x90];
    const SCOPED_ENTER_CALL_RVA: usize = 0x5BA_6EE6;
    const SCOPED_ENTER_CALL_BYTES: [u8; 5] = [0xE8, 0x35, 0x77, 0x64, 0xFF];

    const SCOPED_LEAVE_CONTEXT_RVA: usize = 0x5BA_6F78;
    const SCOPED_LEAVE_CONTEXT_BYTES: [u8; 12] = [
        0x40, 0x84, 0xED, 0x74, 0x07, 0xB1, 0x01, 0xE8, 0x9C, 0x76, 0x64, 0xFF,
    ];
    const SCOPED_LEAVE_CALL_RVA: usize = 0x5BA_6F7F;
    const SCOPED_LEAVE_CALL_BYTES: [u8; 5] = [0xE8, 0x9C, 0x76, 0x64, 0xFF];

    const LOCKED: u64 = 1 << 0;
    const SYNCED: u64 = 1 << 1;
    const PED_AI: u64 = 1 << 2;
    const SIM_DAG: u64 = 1 << 3;
    const DAG_SHIFT: u32 = 4;
    const SCOPED_SHIFT: u32 = 34;
    const COUNT_MAX: u32 = (1 << 30) - 1;
    const COUNT_MASK: u64 = COUNT_MAX as u64;
    const BLOCK_MASK: u64 =
        PED_AI | SIM_DAG | (COUNT_MASK << DAG_SHIFT) | (COUNT_MASK << SCOPED_SHIFT);

    #[repr(align(64))]
    struct AlignedAtomicU64(AtomicU64);

    pub(super) struct Gate {
        state: AlignedAtomicU64,
        underflows: AlignedAtomicU64,
    }

    impl Gate {
        pub(super) const fn new() -> Self {
            Self {
                state: AlignedAtomicU64(AtomicU64::new(0)),
                underflows: AlignedAtomicU64(AtomicU64::new(0)),
            }
        }

        #[inline]
        const fn sim_dag_disables(flags: u32) -> bool {
            (flags & 0x3) == 0x3
        }

        #[inline]
        fn update(
            &self,
            flag: &AtomicU8,
            refcount: &AtomicU32,
            mutate: impl FnOnce(u64) -> (u64, bool),
        ) {
            let mut spins = 0u32;
            let cur = loop {
                let s = self.state.0.load(Ordering::Relaxed);
                if s & LOCKED == 0
                    && self
                        .state
                        .0
                        .compare_exchange_weak(s, s | LOCKED, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                {
                    break s;
                }
                spins = spins.wrapping_add(1);
                if spins < 64 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            };
            let was_synced = cur & SYNCED != 0;
            let prev_dag = (cur >> DAG_SHIFT) & COUNT_MASK;
            let prev_allow = (cur & BLOCK_MASK) == 0;
            let (mut next, underflow) = mutate(cur);
            let new_dag = (next >> DAG_SHIFT) & COUNT_MASK;
            let new_allow = (next & BLOCK_MASK) == 0;
            if !was_synced || new_dag != prev_dag {
                refcount.store(new_dag as u32, Ordering::Release);
            }
            if !was_synced || new_allow != prev_allow {
                flag.store(u8::from(new_allow), Ordering::Release);
            }
            next = (next | SYNCED) & !LOCKED;
            self.state.0.store(next, Ordering::Release);
            if underflow {
                let count = self.underflows.0.fetch_add(1, Ordering::Relaxed) + 1;
                if count == 1 || count.is_power_of_two() {
                    tracing::warn!(
                        count,
                        "task delete sync: hold count underflow saturated at zero"
                    );
                }
            }
        }

        pub(super) fn dag_acquire(&self, flag: &AtomicU8, refcount: &AtomicU32) {
            self.update(flag, refcount, |s| {
                let cur = ((s >> DAG_SHIFT) & COUNT_MASK) as u32;
                let next = cur.saturating_add(1).min(COUNT_MAX);
                ((s & !(COUNT_MASK << DAG_SHIFT)) | (u64::from(next) << DAG_SHIFT), false)
            });
        }
        pub(super) fn dag_release(&self, flag: &AtomicU8, refcount: &AtomicU32) {
            self.update(flag, refcount, |s| {
                let cur = ((s >> DAG_SHIFT) & COUNT_MASK) as u32;
                if let Some(next) = cur.checked_sub(1) {
                    ((s & !(COUNT_MASK << DAG_SHIFT)) | (u64::from(next) << DAG_SHIFT), false)
                } else {
                    (s, true)
                }
            });
        }
        pub(super) fn ped_ai_enter(&self, flag: &AtomicU8, refcount: &AtomicU32) {
            self.update(flag, refcount, |s| (s | PED_AI, false));
        }
        pub(super) fn ped_ai_leave(&self, flag: &AtomicU8, refcount: &AtomicU32) {
            self.update(flag, refcount, |s| (s & !PED_AI, false));
        }
        pub(super) fn sim_dag_set_flags(&self, flag: &AtomicU8, refcount: &AtomicU32, flags: u32) {
            let disable = Self::sim_dag_disables(flags);
            self.update(flag, refcount, |s| {
                (if disable { s | SIM_DAG } else { s & !SIM_DAG }, false)
            });
        }
        pub(super) fn scoped_acquire(&self, flag: &AtomicU8, refcount: &AtomicU32) {
            self.update(flag, refcount, |s| {
                let cur = ((s >> SCOPED_SHIFT) & COUNT_MASK) as u32;
                let next = cur.saturating_add(1).min(COUNT_MAX);
                ((s & !(COUNT_MASK << SCOPED_SHIFT)) | (u64::from(next) << SCOPED_SHIFT), false)
            });
        }
        pub(super) fn scoped_release(&self, flag: &AtomicU8, refcount: &AtomicU32) {
            self.update(flag, refcount, |s| {
                let cur = ((s >> SCOPED_SHIFT) & COUNT_MASK) as u32;
                if let Some(next) = cur.checked_sub(1) {
                    ((s & !(COUNT_MASK << SCOPED_SHIFT)) | (u64::from(next) << SCOPED_SHIFT), false)
                } else {
                    (s, true)
                }
            });
        }
    }

    static GATE: Gate = Gate::new();
    static FLAG_ADDR: AtomicUsize = AtomicUsize::new(0);
    static REFCOUNT_ADDR: AtomicUsize = AtomicUsize::new(0);

    #[inline(always)]
    fn guest_targets() -> (&'static AtomicU8, &'static AtomicU32) {
        let flag_ptr = FLAG_ADDR.load(Ordering::Relaxed) as *mut u8;
        let refcount_ptr = REFCOUNT_ADDR.load(Ordering::Relaxed) as *mut u32;
        // SAFETY: verified aligned globals inside mapped image published before patching.
        unsafe {
            (
                AtomicU8::from_ptr(flag_ptr),
                AtomicU32::from_ptr(refcount_ptr),
            )
        }
    }

    extern "system" fn dag_acquire_hook() {
        let (flag, refcount) = guest_targets();
        GATE.dag_acquire(flag, refcount);
    }
    extern "system" fn dag_release_hook() {
        let (flag, refcount) = guest_targets();
        GATE.dag_release(flag, refcount);
    }
    extern "system" fn ped_ai_enter_hook(_allow: u8) {
        let (flag, refcount) = guest_targets();
        GATE.ped_ai_enter(flag, refcount);
    }
    extern "system" fn ped_ai_leave_hook(_allow: u8) {
        let (flag, refcount) = guest_targets();
        GATE.ped_ai_leave(flag, refcount);
    }
    extern "system" fn sim_dag_set_flags_hook(dag: *mut u8, new_flags: u32) {
        let (flag, refcount) = guest_targets();
        GATE.sim_dag_set_flags(flag, refcount, new_flags);
        if !dag.is_null() {
            // SAFETY: title's `[0xAB7_60A0]` simulation DAG instance; mirrors `mov [rdi+0x480], esi`.
            unsafe {
                dag.add(SIM_DAG_FLAGS_OFFSET).cast::<u32>().write(new_flags);
            }
        }
    }
    extern "system" fn scoped_acquire_hook(_allow: u8) {
        let (flag, refcount) = guest_targets();
        GATE.scoped_acquire(flag, refcount);
    }
    extern "system" fn scoped_release_hook(_allow: u8) {
        let (flag, refcount) = guest_targets();
        GATE.scoped_release(flag, refcount);
    }

    const _: () = {
        assert!(REFCOUNT_RVA.is_multiple_of(4));
        assert!(SIM_DAG_FLAGS_OFFSET.is_multiple_of(4));
    };

    pub(super) unsafe fn install(base: usize, size: usize) {
        if !within(size, FLAG_RVA, 1) || !within(size, REFCOUNT_RVA, 4) {
            tracing::warn!("task delete sync: global RVA outside image, skipped");
            return;
        }
        let checks: [(usize, &[u8]); 8] = [
            (SET_IMMEDIATE_RVA, &SET_IMMEDIATE_BYTES),
            (DAG_ACQUIRE_RVA, &DAG_ACQUIRE_BYTES),
            (DAG_RELEASE_RVA, &DAG_RELEASE_BYTES),
            (PED_AI_ENTER_CONTEXT_RVA, &PED_AI_ENTER_CONTEXT_BYTES),
            (PED_AI_LEAVE_CALL_RVA, &PED_AI_LEAVE_CALL_BYTES),
            (SCOPED_ENTER_CONTEXT_RVA, &SCOPED_ENTER_CONTEXT_BYTES),
            (SCOPED_LEAVE_CONTEXT_RVA, &SCOPED_LEAVE_CONTEXT_BYTES),
            (SIM_DAG_FLAGS_RVA, &SIM_DAG_FLAGS_ENTRY),
        ];
        // SAFETY: bounds checked by helpers against caller's mapped image.
        let all_match = checks.iter().all(|&(rva, bytes)| unsafe { holds(base, size, rva, bytes) })
            && unsafe { matches_blake3(base, size, SIM_DAG_FLAGS_RVA, SIM_DAG_FLAGS_LEN, SIM_DAG_FLAGS_BLAKE3) };
        if !all_match {
            tracing::warn!("task delete sync: retail bytes differ, skipped");
            return;
        }

        FLAG_ADDR.store(base + FLAG_RVA, Ordering::Release);
        REFCOUNT_ADDR.store(base + REFCOUNT_RVA, Ordering::Release);

        // SAFETY: every site verified above in idle mapped image.
        let done = unsafe {
            victory_loader::replace(base + DAG_ACQUIRE_RVA, &DAG_ACQUIRE_BYTES[..5], dag_acquire_hook as *const () as usize)
                .and_then(|()| victory_loader::replace(base + DAG_RELEASE_RVA, &DAG_RELEASE_BYTES, dag_release_hook as *const () as usize))
                .and_then(|()| victory_loader::replace(base + SIM_DAG_FLAGS_RVA, &SIM_DAG_FLAGS_ENTRY, sim_dag_set_flags_hook as *const () as usize))
                .and_then(|()| victory_loader::replace(base + PED_AI_ENTER_JMP_RVA, &PED_AI_ENTER_JMP_BYTES, ped_ai_enter_hook as *const () as usize))
                .and_then(|()| victory_loader::call_site(base + PED_AI_LEAVE_CALL_RVA, &PED_AI_LEAVE_CALL_BYTES, ped_ai_leave_hook as *const () as usize))
                .and_then(|()| victory_loader::call_site(base + SCOPED_ENTER_CALL_RVA, &SCOPED_ENTER_CALL_BYTES, scoped_acquire_hook as *const () as usize))
                .and_then(|()| victory_loader::call_site(base + SCOPED_LEAVE_CALL_RVA, &SCOPED_LEAVE_CALL_BYTES, scoped_release_hook as *const () as usize))
                .and_then(|()| victory_loader::patch(base + PED_AI_ENTER_JNE_RVA, &PED_AI_ENTER_JNE_OLD, &PED_AI_ENTER_JNE_PATCH))
                .and_then(|()| victory_loader::patch(base + SCOPED_ENTER_LOAD_RVA, &SCOPED_ENTER_LOAD_OLD, &SCOPED_ENTER_LOAD_PATCH))
        };
        match done {
            Ok(()) => tracing::info!(
                "task delete sync: unified all four g_bAllowImmediateTaskDelete holders"
            ),
            Err(error) => tracing::warn!(%error, "task delete sync: failed while placing hooks"),
        }
    }
}

/// 6. Null-component guards for entity inactive test, ped writhe state, and inherited opacity.
mod entity_components {
    use crate::patch_util::{absolute_jump, call_near_stub, holds, jump_near_stub};

    const INACTIVE_AT: usize = 0x69_AF23;
    const INACTIVE_BYTES: [u8; 7] = [0xF6, 0x40, 0x20, 0x01, 0x0F, 0x94, 0xC0];

    const WRITHE_AT: usize = 0x44F_41A4;
    const WRITHE_BYTES: [u8; 11] = [0x8A, 0x80, 0x5D, 0x0E, 0x00, 0x00, 0x24, 0x40, 0xC0, 0xE8, 0x06];

    const INHERIT_AT: usize = 0x8_F25B;
    const INHERIT_BYTES: [u8; 19] = [
        0x45, 0x84, 0xFF, 0x4C, 0x8D, 0xAF, 0xC4, 0x00, 0x00, 0x00, 0x4C, 0x0F, 0x44, 0xE3, 0x49,
        0x8B, 0x44, 0x24, 0x28,
    ];
    const LOCAL_AT: usize = 0x8_F2CD;
    const LOCAL_BYTES: [u8; 9] = [0x48, 0x85, 0xF6, 0x0F, 0x84, 0xEC, 0x00, 0x00, 0x00];

    fn component_test(bytes: &[u8], read_len: u8) -> Vec<u8> {
        // test rax, rax; jz +read_len; <bytes>; ret
        let mut code = vec![0x48, 0x85, 0xC0, 0x74, read_len];
        code.extend_from_slice(bytes);
        code.push(0xC3);
        code
    }

    fn opacity_stub(base: usize) -> Vec<u8> {
        let (test, rest) = INHERIT_BYTES.split_at(3);
        let (destination, source) = rest.split_at(7);
        let local = absolute_jump(base + LOCAL_AT);
        let mut code = test.to_vec();
        code.extend_from_slice(source);
        // test rax, rax; jnz +local.len(); jmp LOCAL_AT
        code.extend_from_slice(&[0x48, 0x85, 0xC0, 0x75, local.len() as u8]);
        code.extend_from_slice(&local);
        code.extend_from_slice(destination);
        code.extend_from_slice(&absolute_jump(base + INHERIT_AT + INHERIT_BYTES.len()));
        code
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        let mut placed = 0u32;
        for (what, at, bytes, read_len) in [
            ("inactive component test", INACTIVE_AT, &INACTIVE_BYTES[..], 4u8),
            ("ped writhe state", WRITHE_AT, &WRITHE_BYTES[..], 6u8),
        ] {
            // SAFETY: bounds checked by `holds` against caller's mapped image.
            if !unsafe { holds(base, size, at, bytes) } {
                tracing::warn!(what, "entity components: instructions not recognized, skipped");
                continue;
            }
            let stub = component_test(bytes, read_len);
            // SAFETY: verified idle code; stub checks `rax != 0` before reading `[rax+...]`.
            match unsafe { call_near_stub(base + at, bytes, &stub) } {
                Ok(()) => placed += 1,
                Err(error) => tracing::warn!(what, %error, "entity components: guard not placed"),
            }
        }
        // SAFETY: bounds checked by `holds`.
        let opacity_ok = unsafe {
            holds(base, size, INHERIT_AT, &INHERIT_BYTES)
                && holds(base, size, LOCAL_AT, &LOCAL_BYTES)
        };
        if opacity_ok {
            // SAFETY: verified idle code; stub checks inherited opacity source != null.
            match unsafe { jump_near_stub(base + INHERIT_AT, &INHERIT_BYTES, &opacity_stub(base)) } {
                Ok(()) => placed += 1,
                Err(error) => tracing::warn!(%error, "entity components: opacity guard not placed"),
            }
        } else {
            tracing::warn!("entity components: opacity instructions not recognized, skipped");
        }
        if placed > 0 {
            tracing::info!(placed, "entity components: null-component guards placed");
        }
    }
}

/// 7. Cross-screen UI page transition animation guard (`+0x2A2_E99A`, `+0x2A2_EBEE`).
mod page_transitions {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::patch_util::{holds, matches_blake3};

    const PLAY_AT: usize = 0x2A2_ECF0;
    const PLAY_LEN: usize = 91;
    const PLAY_BLAKE3: &str =
        "e62a3185472fd1ea069a3ead224907d98995a1924fb875145482ad449e3634f1";
    const ENTERS_AT: usize = 0x2A2_E99A;
    const ENTERS_BYTES: [u8; 5] = [0xE8, 0x51, 0x03, 0x00, 0x00];
    const LEAVES_AT: usize = 0x2A2_EBEE;
    const LEAVES_BYTES: [u8; 5] = [0xE8, 0xFD, 0x00, 0x00, 0x00];
    const WIDGET_OF_AT: usize = 0x2A2_C040;
    const WIDGET_OF_BYTES: [u8; 17] = [
        0x48, 0x85, 0xC9, 0x74, 0x09, 0x48, 0x8B, 0x49, 0x08, 0xE9, 0x12, 0x53, 0xB6, 0xFD, 0x31,
        0xC0, 0xC3,
    ];
    const ANIMATIONS_OF_AT: usize = 0x1A3_47F0;
    const ANIMATIONS_OF_BYTES: [u8; 21] = [
        0x48, 0x83, 0xEC, 0x28, 0xE8, 0x77, 0x77, 0xD3, 0xFE, 0x48, 0x89, 0xC1, 0x48, 0x83, 0xC4,
        0x28, 0xE9, 0x6B, 0x8C, 0x8D, 0x03,
    ];

    const PLAYING: usize = 0x2D8;
    const ANIMATED: usize = 0x308;

    #[allow(dead_code)]
    #[repr(C)]
    struct Playing {
        id: u32,
        animations: usize,
    }

    const NOTHING: Playing = Playing {
        id: u32::MAX,
        animations: 0,
    };

    type PlayFn = unsafe extern "system" fn(usize, usize, u32);
    type LookupFn = unsafe extern "system" fn(usize) -> usize;

    static BASE: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn play(container: usize, started: usize, name: u32) {
        let base = BASE.load(Ordering::Acquire);
        // SAFETY: verified title functions at their build-specific offsets.
        unsafe {
            let widget_of = std::mem::transmute::<usize, LookupFn>(base + WIDGET_OF_AT);
            let animations_of = std::mem::transmute::<usize, LookupFn>(base + ANIMATIONS_OF_AT);
            let original = std::mem::transmute::<usize, PlayFn>(base + PLAY_AT);
            let animated = widget_of(*((container + ANIMATED) as *const usize));
            let playing = (container + PLAYING) as *mut Playing;
            if animated != 0
                && (*playing).animations != 0
                && (*playing).animations != animations_of(animated)
            {
                *playing = NOTHING;
                tracing::info!(
                    "page transitions: cleared stale animation handle after cross-screen move"
                );
            }
            original(container, started, name);
        }
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        // SAFETY: bounds checked by helpers against caller's mapped image.
        let ok = unsafe {
            matches_blake3(base, size, PLAY_AT, PLAY_LEN, PLAY_BLAKE3)
                && holds(base, size, ENTERS_AT, &ENTERS_BYTES)
                && holds(base, size, LEAVES_AT, &LEAVES_BYTES)
                && holds(base, size, WIDGET_OF_AT, &WIDGET_OF_BYTES)
                && holds(base, size, ANIMATIONS_OF_AT, &ANIMATIONS_OF_BYTES)
        };
        if !ok {
            tracing::warn!("page transitions: retail bytes differ, skipped");
            return;
        }
        BASE.store(base, Ordering::Release);
        let mut placed = 0u32;
        for (what, at, bytes) in [
            ("enters", ENTERS_AT, &ENTERS_BYTES),
            ("leaves", LEAVES_AT, &LEAVES_BYTES),
        ] {
            // SAFETY: verified direct call sites in idle mapped image.
            match unsafe { victory_loader::call_site(base + at, bytes, play as *const () as usize) } {
                Ok(()) => placed += 1,
                Err(error) => tracing::warn!(what, %error, "page transitions: call site not hooked"),
            }
        }
        if placed == 2 {
            tracing::info!("page transitions: cross-screen animation guard placed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn event_pool_64bit_alloc_preserves_upper_bits_across_bit_31_and_waits_when_empty() {
        const TABLE: usize = 0x1000_0000;
        let cases = [
            ("bit 0", (1u64 << 40) - 1, 0usize, ((1u64 << 40) - 1) & !1u64),
            ("bit 31 preserves 32..39", 0x0000_00FF_8000_0000u64, 31usize, 0x0000_00FF_0000_0000u64),
            ("bit 32 clears only bit 32", 0x0000_00FF_0000_0000u64, 32usize, 0x0000_00FE_0000_0000u64),
            ("bit 39 final slot", 1u64 << 39, 39usize, 0u64),
            ("stray bits ignored", (1u64 << 45) | (1u64 << 33), 33usize, 1u64 << 45),
        ];
        for (name, initial, want_idx, want_rem) in cases {
            let mask = AtomicU64::new(initial);
            let got = event_pool::alloc_slot(
                &mask,
                TABLE,
                event_pool::EVENT_STRIDE,
                event_pool::EVENT_CAPACITY,
            );
            assert_eq!(got, TABLE + want_idx * event_pool::EVENT_STRIDE, "{name}");
            assert_eq!(mask.load(Ordering::Relaxed), want_rem, "{name}");
        }

        // Empty mask waits cleanly until another thread frees a high slot.
        let mask = Arc::new(AtomicU64::new(0));
        let entered = Arc::new(Barrier::new(2));
        let (m2, e2) = (Arc::clone(&mask), Arc::clone(&entered));
        let handle = std::thread::spawn(move || {
            e2.wait();
            event_pool::alloc_slot(&m2, TABLE, event_pool::EVENT_STRIDE, event_pool::EVENT_CAPACITY)
        });
        entered.wait();
        mask.fetch_or(1u64 << 35, Ordering::Release);
        assert_eq!(handle.join().unwrap(), TABLE + 35 * event_pool::EVENT_STRIDE);
        assert_eq!(mask.load(Ordering::Acquire), 0);
    }

    #[test]
    fn x3d_job_contexts_and_aabb_and_cbuf_helpers_behave_as_expected() {
        // job_contexts
        let leaf = x3d_fixes::job_contexts::PoolSize {
            hash: x3d_fixes::job_contexts::JOB_CONTEXTS_HASH,
            size: 3,
            next: std::ptr::null(),
        };
        let other = x3d_fixes::job_contexts::PoolSize {
            hash: 0x1234_5678,
            size: 3,
            next: &leaf,
        };
        let buckets = [&other as *const _];
        assert_eq!(
            x3d_fixes::job_contexts::pool_size_hook(
                buckets.as_ptr(),
                1,
                x3d_fixes::job_contexts::JOB_CONTEXTS_HASH,
                1
            ),
            x3d_fixes::job_contexts::JOB_CONTEXTS_MIN
        );
        assert_eq!(
            x3d_fixes::job_contexts::pool_size_hook(buckets.as_ptr(), 1, 0x1234_5678, 1),
            3
        );

        // interior_pool_aabb
        assert_eq!(
            x3d_fixes::interior_pool_aabb::guarded(0x1234_5000),
            0x1234_5000 + x3d_fixes::interior_pool_aabb::AABB_OFFSET
        );
        let ptr = x3d_fixes::interior_pool_aabb::guarded(0);
        assert_eq!(ptr % 16, 0);
        // SAFETY: points to static 16-byte-aligned `EmptyAabb`.
        let aabb = unsafe { &*(ptr as *const x3d_fixes::interior_pool_aabb::EmptyAabb) };
        for i in 0..3 {
            assert!(aabb.min[i] > aabb.max[i]);
        }

        // global_cbuf_upload
        assert!(!x3d_fixes::global_cbuf_upload::should_skip(0, 0, 0, 0));
        assert!(!x3d_fixes::global_cbuf_upload::should_skip(0x1000, 0x2000, 0, 0));
        assert!(x3d_fixes::global_cbuf_upload::should_skip(0x1000, 0, 0, 0));
        assert!(x3d_fixes::global_cbuf_upload::should_skip(0x1000, 0, 0x2000, 0));
        assert!(!x3d_fixes::global_cbuf_upload::should_skip(0x1000, 0, 0x2000, 0x3000));
    }

    #[cfg(windows)]
    #[test]
    fn fw_pool_critical_section_is_recursive_and_blocks_other_threads() {
        let cs = x3d_fixes::fw_pool_guard::critical_section();
        // SAFETY: initialized static Win32 CRITICAL_SECTION.
        unsafe {
            x3d_fixes::fw_pool_guard::EnterCriticalSection(cs);
            assert_ne!(
                x3d_fixes::fw_pool_guard::TryEnterCriticalSection(cs),
                0,
                "owning thread must re-enter"
            );
        }
        let addr = cs as usize;
        let busy = std::thread::spawn(move || {
            // SAFETY: initialized static Win32 CRITICAL_SECTION.
            unsafe {
                x3d_fixes::fw_pool_guard::TryEnterCriticalSection(
                    addr as *mut x3d_fixes::fw_pool_guard::CriticalSection,
                )
            }
        })
        .join()
        .unwrap();
        assert_eq!(busy, 0);
        // SAFETY: release both recursive acquisitions.
        unsafe {
            x3d_fixes::fw_pool_guard::LeaveCriticalSection(cs);
            x3d_fixes::fw_pool_guard::LeaveCriticalSection(cs);
        }
        let acquired = std::thread::spawn(move || {
            // SAFETY: initialized static Win32 CRITICAL_SECTION.
            unsafe {
                let p = addr as *mut x3d_fixes::fw_pool_guard::CriticalSection;
                let ok = x3d_fixes::fw_pool_guard::TryEnterCriticalSection(p);
                if ok != 0 {
                    x3d_fixes::fw_pool_guard::LeaveCriticalSection(p);
                }
                ok
            }
        })
        .join()
        .unwrap();
        assert_ne!(acquired, 0);
    }

    #[test]
    fn vehicle_lod_compaction_deduplicates_and_caps_within_stack_limit() {
        let make = |id: u32, flag: u8, pad: u8| {
            let mut e = [0u8; vehicle_lod::EXTRA_ENTRY_STRIDE];
            e[0..4].copy_from_slice(&(id as f32).to_le_bytes());
            e[20] = flag;
            e[21..].fill(pad);
            e
        };
        let id_of = |e: &[u8; vehicle_lod::EXTRA_ENTRY_STRIDE]| {
            f32::from_le_bytes(e[0..4].try_into().unwrap()) as u32
        };

        for cam_count in [0u32, 1, 6, 7, 15, 128, u32::MAX] {
            let max = vehicle_lod::max_extra_entries(cam_count);
            let before = vehicle_lod::max_before_append(cam_count);
            if max > 0 {
                assert_eq!(before + 1, max);
                let per_point =
                    cam_count.saturating_add(1).max(vehicle_lod::MAX_SECONDARY_CAMS + 1) as usize;
                assert!((1 + max) * per_point <= vehicle_lod::STACK_DISTANCES_CAP);
            }
        }

        // 500 identical pause entries collapse to 1 (ignoring padding bytes 21..32).
        let mut burst: Vec<_> = (0..500u32).map(|i| make(42, 1, (i & 0xFF) as u8)).collect();
        assert_eq!(vehicle_lod::compact_extra_entries(&mut burst, 34), 1);
        assert_eq!(id_of(&burst[0]), 42);
        assert_eq!(burst[0][21], (499 & 0xFF) as u8);

        // 100 distinct entries keep the 34 most recent in order.
        let mut distinct: Vec<_> = (0..100u32).map(|i| make(i, 0, 0)).collect();
        let kept = vehicle_lod::compact_extra_entries(&mut distinct, 34);
        assert_eq!(kept, 34);
        let ids: Vec<u32> = distinct[..kept].iter().map(id_of).collect();
        assert_eq!(ids, (66..100).collect::<Vec<_>>());
    }

    #[test]
    fn task_delete_sync_gate_keeps_immediate_delete_disabled_while_any_holder_active() {
        let gate = task_delete_sync::Gate::new();
        let flag = AtomicU8::new(1);
        let refcount = AtomicU32::new(0);

        gate.sim_dag_set_flags(&flag, &refcount, 3);
        gate.dag_acquire(&flag, &refcount);
        assert_eq!((flag.load(Ordering::Acquire), refcount.load(Ordering::Acquire)), (0, 1));

        gate.sim_dag_set_flags(&flag, &refcount, 0);
        gate.ped_ai_enter(&flag, &refcount);
        gate.dag_release(&flag, &refcount);
        assert_eq!(refcount.load(Ordering::Acquire), 0);
        assert_eq!(flag.load(Ordering::Acquire), 0);

        gate.scoped_acquire(&flag, &refcount);
        gate.ped_ai_leave(&flag, &refcount);
        assert_eq!(flag.load(Ordering::Acquire), 0);

        gate.scoped_release(&flag, &refcount);
        assert_eq!(flag.load(Ordering::Acquire), 1);
    }
}
