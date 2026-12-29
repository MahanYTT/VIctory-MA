//! Native First-Person suite for retail `1.0.2.1` (`VICTORY_FIRST_PERSON_SUITE`, default ON).
//!
//! Integrates the title's own first-person camera cleanly into gameplay and the camera HUD
//! without conflicting with the existing F7 / F10 toggle (`hooks::first_person` at `+0x83_17a0`)
//! or the first-person FOV handoff (`first_person_fov` at `+0x00c6_cb20`):
//!
//! 1. **View-button 4th-step cycle (`+0x422_42de`)**: wraps the view context update's query for
//!    the unbound first-person toggle action (`0x5596_a781`). When F7 forced first-person mode
//!    (`victory_hle::firstperson::on()`) is off, pressing View at the end of the third-person
//!    distances enters first person via the title's own toggle, and pressing View in first person
//!    exits back to third person cleanly. When F7 is actively pinning first-person mode, synthetic
//!    View/pool toggles yield to F7 so the two never fight or loop fades, while all polish hooks
//!    below remain active. View-state transitions also keep `victory_gpu::framewarp` in sync.
//! 2. **Camera menu "1 / 2 / 3 / 4" (`+0xae_25b4`, `+0x422_446f`)**: relaxes the camera list
//!    fill's state test to accept both normal (`0`) and first-person (`2`) states, then appends
//!    first person (`0xee38_e8e0`) as an entry of its own and lights it while in first person.
//! 3. **Black-fade suppression (`+0x423_8a78`)**: suppresses redundant switch-fade cuts played by
//!    sub-cameras that come up after first person has already been active for 30+ updates (such
//!    as taking out the phone in first person), while preserving real switches into/out of first
//!    person and the third-person phone transition.
//! 4. **Pool cue aiming (`+0x3c0_fc56`)**: observes the pool aiming fade (`0xb3bb_5c45`, 500 ms)
//!    while the pool camera group (`0x25dc_bacc`) is aiming and temporarily switches out to the
//!    title's cue-aligned view, restoring first person once the shot ends or aim is released.
//! 5. **Eye offset preservation (`+0x154_5e04`)**: skips pushing a zero eye offset onto the
//!    first-person camera's y/z bases (`+0xf20`, `+0xb68`) when triggered by the radio-dancing
//!    context (`0xc308_c4bc`), keeping the on-foot eye offset in front of the head instead of
//!    inside the neck. Vehicle zero offsets are preserved.
//! 6. **Two-wheeler shoulder look lift (`+0x425_3a7c`)**: remaps the heading and height of the
//!    two-wheeler eye-offset curve so the eye rises smoothly only when looking far enough to the
//!    side to clear the rider's shoulder (tailored for motorbikes, scooters, and bicycles).
//! 7. **Radio-dancing body animation (`+0x31c_8390`)**: clears the first-person clip-reference
//!    condition bit (`0x20`) while the radio-dancing zero-offset context is active so the body
//!    plays its third-person dance clips instead of freezing in the first-person still idle.
//! 8. **Gas can pour/throw (`+0xbc_1ed0`, `+0x202_6c30`, `+0x38c_4b60`, `+0x38c_4f0b`,
//!    `+0xa6_b984`, `+0xa6_b992`, `+0x58d_20ec`)**: keeps the gas can (`0xa2fb_1cae`) out of the
//!    locked first-person gun state so RB pours and RT throws just like third person.
//! 9. **Phone put-away ease-out (`+0xc7_0a5f`)**: copies the phone blend pair's (`0x0d02_c77e`)
//!    ease-in duration and curve onto its zeroed ease-out timed definition so putting the phone
//!    away eases FOV and pitch limits back smoothly instead of snapping in one frame.

use std::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize};

use crate::patch_util::{
    call_near_stub, env_enabled_by_default, holds, is_retail_1021, matches_fnv64, within,
};

/// Outcome of an individual retail patch step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Patched {
    Done,
    Differs,
    Failed(&'static str),
}

/// Decodes the RVA target of a RIP-relative `rel32` displacement at `disp_offset` inside an
/// instruction of `insn_len` bytes starting at `site_rva`.
fn decode_rel32_target(
    site_rva: usize,
    insn_len: usize,
    disp_offset: usize,
    bytes: &[u8],
) -> Option<usize> {
    if insn_len == 0 || insn_len > bytes.len() || disp_offset.checked_add(4)? > insn_len {
        return None;
    }
    let rel = i32::from_le_bytes(bytes[disp_offset..disp_offset + 4].try_into().ok()?);
    site_rva
        .checked_add(insn_len)
        .map(|next| next.wrapping_add_signed(rel as isize))
}

/// Decodes the RVA target of a 5-byte direct `call rel32` (`0xE8`) at `call_rva`.
fn call_rel32_target(call_rva: usize, call: &[u8; 5]) -> Option<usize> {
    if call[0] != 0xE8 {
        return None;
    }
    decode_rel32_target(call_rva, 5, 1, call)
}

/// Reverts an already-patched idle code range back to its verified `original` bytes on partial
/// installation failure.
///
/// # Safety
/// `addr..addr + original.len()` must be mapped idle code previously patched during this install.
unsafe fn restore_site(addr: usize, original: &[u8]) {
    // SAFETY: mapped idle code written earlier in this installation pass.
    let current = unsafe { std::slice::from_raw_parts(addr as *const u8, original.len()) }.to_vec();
    // SAFETY: reverting our own patch on idle mapped code.
    let _ = unsafe { victory_loader::patch(addr, &current, original) };
}

/// Logs the outcome of one patch step and returns `true` only when placed.
fn report(what: &str, at: usize, done: Patched, without: &str) -> bool {
    let site = format_args!("title+{at:#x}");
    let why = match done {
        Patched::Done => {
            tracing::info!(%site, "first person suite: {what}");
            return true;
        }
        Patched::Differs => "the title's bytes differ",
        Patched::Failed(why) => why,
    };
    tracing::warn!(%site, why, "first person suite: {without}");
    false
}

/// Guarded title memory read/write helpers using Win32 `VirtualQuery` +
/// `ReadProcessMemory` / `WriteProcessMemory` so speculative pointer probes
/// (e.g. `binding - offset` in `eye` and `look_lift`) never fault on unmapped
/// or guard pages and never bypass read-only protection.
mod title_mem {
    const MIN_VALID_ADDR: usize = 0x1_0000;

    #[cfg(windows)]
    mod imp {
        use std::ffi::c_void;
        use std::mem::MaybeUninit;

        #[repr(C)]
        struct MemoryBasicInformation {
            base_address: usize,
            _allocation_base: usize,
            _allocation_protect: u32,
            _partition_id: u16,
            region_size: usize,
            state: u32,
            protect: u32,
            _kind: u32,
        }
        const _: () = assert!(size_of::<MemoryBasicInformation>() == 48);

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn VirtualQuery(
                address: *const c_void,
                buffer: *mut MemoryBasicInformation,
                length: usize,
            ) -> usize;
            fn ReadProcessMemory(
                process: *mut c_void,
                base_address: *const c_void,
                buffer: *mut c_void,
                size: usize,
                bytes_read: *mut usize,
            ) -> i32;
            fn WriteProcessMemory(
                process: *mut c_void,
                base_address: *mut c_void,
                buffer: *const c_void,
                size: usize,
                bytes_written: *mut usize,
            ) -> i32;
        }

        const MEM_COMMIT: u32 = 0x1000;
        const PAGE_NOACCESS: u32 = 0x01;
        const PAGE_GUARD: u32 = 0x100;
        const READ_MASK: u32 = 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
        const WRITE_MASK: u32 = 0x04 | 0x08 | 0x40 | 0x80;

        fn range_accessible(addr: usize, len: usize, write: bool) -> bool {
            if len == 0 || addr < super::MIN_VALID_ADDR {
                return false;
            }
            let Some(end) = addr.checked_add(len) else {
                return false;
            };
            if ((addr as u64) >> 47) != 0 || (((end - 1) as u64) >> 47) != 0 {
                return false;
            }
            let info_size = size_of::<MemoryBasicInformation>();
            let mut cur = addr;
            while cur < end {
                let mut info = MaybeUninit::<MemoryBasicInformation>::uninit();
                // SAFETY: `VirtualQuery` only probes page metadata into a valid Win64 struct.
                if unsafe { VirtualQuery(cur as *const c_void, info.as_mut_ptr(), info_size) }
                    != info_size
                {
                    return false;
                }
                // SAFETY: `VirtualQuery` returned `info_size`, confirming full initialization.
                let info = unsafe { info.assume_init() };
                if info.state != MEM_COMMIT
                    || info.region_size == 0
                    || info.protect & (PAGE_GUARD | PAGE_NOACCESS) != 0
                {
                    return false;
                }
                let mask = if write { WRITE_MASK } else { READ_MASK };
                if info.protect & mask == 0 {
                    return false;
                }
                let Some(limit) = info.base_address.checked_add(info.region_size) else {
                    return false;
                };
                if limit <= cur {
                    return false;
                }
                cur = limit;
            }
            true
        }

        pub(super) fn read_bytes(addr: usize, out: &mut [u8]) -> bool {
            if out.is_empty() {
                return true;
            }
            if !range_accessible(addr, out.len(), false) {
                return false;
            }
            let mut copied = 0usize;
            // SAFETY: range validated committed, non-guard, and readable; kernel-guarded copy.
            let ok = unsafe {
                ReadProcessMemory(
                    GetCurrentProcess(),
                    addr as *const c_void,
                    out.as_mut_ptr().cast::<c_void>(),
                    out.len(),
                    &raw mut copied,
                )
            };
            ok != 0 && copied == out.len()
        }

        pub(super) fn write_bytes(addr: usize, data: &[u8]) -> bool {
            if data.is_empty() {
                return true;
            }
            if !range_accessible(addr, data.len(), true) {
                return false;
            }
            let mut written = 0usize;
            // SAFETY: range validated committed, non-guard, and writable; kernel-guarded copy.
            let ok = unsafe {
                WriteProcessMemory(
                    GetCurrentProcess(),
                    addr as *mut c_void,
                    data.as_ptr().cast::<c_void>(),
                    data.len(),
                    &raw mut written,
                )
            };
            ok != 0 && written == data.len()
        }
    }

    #[cfg(not(windows))]
    mod imp {
        pub(super) fn read_bytes(addr: usize, out: &mut [u8]) -> bool {
            let _ = (addr, out);
            false
        }

        pub(super) fn write_bytes(addr: usize, data: &[u8]) -> bool {
            let _ = (addr, data);
            false
        }
    }

    pub(super) fn read_array<const N: usize>(addr: usize) -> Option<[u8; N]> {
        let mut buf = [0u8; N];
        imp::read_bytes(addr, &mut buf).then_some(buf)
    }

    #[cfg(test)]
    pub(super) fn read_u8(addr: usize) -> Option<u8> {
        read_array::<1>(addr).map(|[b]| b)
    }

    #[cfg(test)]
    pub(super) fn read_u32(addr: usize) -> Option<u32> {
        read_array::<4>(addr).map(u32::from_le_bytes)
    }

    pub(super) fn read_u64(addr: usize) -> Option<u64> {
        read_array::<8>(addr).map(u64::from_le_bytes)
    }

    /// Direct unaligned read for pointers known to be live title objects passed
    /// to a hooked call (avoids kernel `VirtualQuery` + `ReadProcessMemory` VAD
    /// lock contention on hot `SysDependency` worker paths).
    ///
    /// # Safety
    /// Caller must ensure `addr..addr + N` belongs to a live, readable title object
    /// whenever `addr` is a canonical non-null user-space address.
    #[inline]
    pub(super) unsafe fn read_live<T: Copy>(addr: usize) -> Option<T> {
        let len = size_of::<T>();
        if len == 0 || addr < MIN_VALID_ADDR {
            return None;
        }
        let end = addr.checked_add(len)?;
        if ((addr as u64) >> 47) != 0 || (((end - 1) as u64) >> 47) != 0 {
            return None;
        }
        // SAFETY: caller guarantees live readable title object; canonical bounds checked.
        Some(unsafe { (addr as *const T).read_unaligned() })
    }

    /// Reads a `u64` at `live_base - neg_offset`. When `live_base - neg_offset`
    /// stays on the same 4 KiB page as the live `live_base` object, performs a
    /// direct read (zero syscalls); only crosses into `read_u64` (`VirtualQuery`)
    /// when `neg_offset` crosses a page boundary.
    ///
    /// # Safety
    /// `live_base` must point to a currently mapped, readable title object.
    #[inline]
    pub(super) unsafe fn read_neg_u64_from_live(live_base: usize, neg_offset: usize) -> Option<u64> {
        let addr = live_base.checked_sub(neg_offset)?;
        if (live_base & 0xFFF) >= neg_offset && (addr & 0xFFF) <= 0xFF8 {
            // SAFETY: `addr..addr+8` lies strictly within the same committed 4 KiB page as `live_base`.
            unsafe { read_live::<u64>(addr) }
        } else {
            read_u64(addr)
        }
    }

    pub(super) fn write_bytes(addr: usize, data: &[u8]) -> bool {
        imp::write_bytes(addr, data)
    }
}

// ---------------------------------------------------------------------------
// 1 & 2. View-button 4th-step cycle + Camera menu ("1 / 2 / 3 / 4")
// ---------------------------------------------------------------------------

/// The view context's update (image offset), verified by FNV-1a 64 through the hooked call.
const UPDATE: usize = 0x422_40e0;
const UPDATE_LEN: usize = 0x203;
const UPDATE_HASH: u64 = 0xb5b1_3a60_09fe_439d;

/// Window around the toggle-pressed call (`mov rcx, rsi` through `call +0x14c9a0`, 47 bytes).
const WINDOW: usize = 0x422_42b4;
const WINDOW_LEN: usize = 0x2f;
const WINDOW_HASH: u64 = 0xb968_7b48_a1db_c6a0;
const CALL_OFF: usize = 0x2a;
const TOGGLE_CALL_AT: usize = WINDOW + CALL_OFF;
/// `call +0x14c9a0` at `+0x422_42de`.
const TOGGLE_CALL_BYTES: [u8; 5] = [0xe8, 0xbd, 0x86, 0xf2, 0xfb];

/// The title's "pressed this update" (`+0x14c9a0`) and its first 8 bytes.
const PRESSED: usize = 0x14_c9a0;
const PRESSED_HEAD: [u8; 8] = [0x85, 0xc9, 0x74, 0x27, 0x89, 0xc8, 0x45, 0x31];
/// The title's next camera distance (`+0x422_4870`) and its first 8 bytes.
const NEXT: usize = 0x422_4870;
const NEXT_HEAD: [u8; 8] = [0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83];

/// View-step guard sequence (`+0x422_4387`, 65 bytes), verified by FNV-1a 64 plus its check call.
const GUARDS: usize = 0x422_4387;
const GUARDS_LEN: usize = 0x41;
const GUARDS_HASH: u64 = 0x5e9d_d5c5_853b_0eb4;
const GUARDS_CALL_AT: usize = GUARDS + 3;
/// `call +0x6de550` at `+0x422_438a`.
const GUARDS_CALL_BYTES: [u8; 5] = [0xe8, 0xc1, 0xa1, 0x4b, 0xfc];
/// The title's View-step check (`+0x6de550`) and its first 8 bytes.
const HELD: usize = 0x6d_e550;
const HELD_HEAD: [u8; 8] = [0x80, 0xb9, 0xdc, 0x00, 0x00, 0x00, 0x01, 0x75];

/// Camera menu list fill (`+0xae_2580`, 64-byte head verified by FNV-1a 64) and its state test.
const LIST: usize = 0xae_2580;
const LIST_HEAD_LEN: usize = 0x40;
const LIST_HEAD_HASH: u64 = 0x18d5_b10d_de49_caaf;
const LIST_TEST_OFF: usize = 0x34;
const LIST_TEST_AT: usize = LIST + LIST_TEST_OFF;
/// `cmp dword ptr [rsi+0x98], eax` at `+0xae_25b4`.
const LIST_TEST_BYTES: [u8; 6] = [0x39, 0x86, 0x98, 0x00, 0x00, 0x00];

/// Update's call to the camera list fill (`mov rcx, rsi; call +0xae2580`).
const LIST_CALL: usize = 0x422_446c;
const LIST_CALL_AT: usize = 3;
const LIST_CALL_BYTES: [u8; 8] = [0x48, 0x89, 0xf1, 0xe8, 0x0c, 0xe1, 0x8b, 0xfc];

/// Camera list fields in the view context.
const SHOWN: usize = 0xf0;
const COUNT: usize = 0x84;
const CAMERAS: usize = 0x88;
const LIST_SLOTS: u32 = 4;
const FIRST_PERSON_CAMERA: u32 = 0xee38_e8e0;

/// Action hashes: unbound first-person toggle and View's two actions.
const TOGGLE: u32 = 0x5596_a781;
const VIEW: [u32; 2] = [0xbd4a_4d8d, 0xb363_75c2];

/// View context field offsets.
const STATE: usize = 0x98;
const DISTANCE: usize = 0xac;
const FOURTH: usize = 0xd9;
const FORCED: usize = 0xd0;
const REQUEST: usize = 0xd6;
const PHONE: [usize; 2] = [0xd7, 0xed];
const LATCH: usize = 0xe9;
const REFUSALS: [usize; 2] = [0xd3, 0xde];
const HOLD: usize = 0xe0;
const HOLD_SET: usize = 0x10;
const HOLD_BEHIND: usize = 0x18;

const NORMAL: i32 = 0;
const FIRST_PERSON: i32 = 2;
const PAST_THREE: i32 = 3;

/// Emits the 11-byte stub replacing `cmp dword ptr [rsi+0x98], eax`:
/// `test dword ptr [rsi+STATE], !FIRST_PERSON; ret` (sets ZF iff state is `0` or `2`,
/// preserving every register).
fn list_stub() -> [u8; 11] {
    let mut code = [0u8; 11];
    code[..2].copy_from_slice(&[0xf7, 0x86]);
    code[2..6].copy_from_slice(&(STATE as u32).to_le_bytes());
    code[6..10].copy_from_slice(&(!(FIRST_PERSON as u32)).to_le_bytes());
    code[10] = 0xc3;
    code
}

/// Emits the 15-byte Win64 tail-call stub for `+0x422_42de`:
/// `mov r9, rsi; movabs rax, hook; jmp rax` (passes `rsi` as the 4th Win64 argument while
/// preserving stack alignment and all non-volatile registers).
fn toggle_stub(hook: usize) -> [u8; 15] {
    let mut code = [0u8; 15];
    code[..3].copy_from_slice(&[0x49, 0x89, 0xf1]);
    code[3..5].copy_from_slice(&[0x48, 0xb8]);
    code[5..13].copy_from_slice(&(hook as u64).to_le_bytes());
    code[13..].copy_from_slice(&[0xff, 0xe0]);
    code
}

/// Step requested of the title's first-person toggle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Enter,
    Leave,
}

/// Snapshot of the view context's own fields during a View press or list fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    state: i32,
    distance: i32,
    fourth: bool,
    forced: bool,
    phone: bool,
    latched: bool,
    held: bool,
    refused: bool,
}

/// Decides whether a View press asks for the first-person toggle.
/// `flag` (the pointer-indirected hold flag behind `+0x18`) is queried last, only where the
/// title's own View path reaches it; `next` is queried only in normal state on distances `0..3`.
fn step(seen: Seen, flag: impl FnOnce() -> bool, next: impl FnOnce() -> i32) -> Option<Step> {
    if seen.phone || seen.latched || seen.held || seen.forced || flag() {
        return None;
    }
    match seen.state {
        FIRST_PERSON => Some(Step::Leave),
        NORMAL
            if !seen.fourth
                && (0..PAST_THREE).contains(&seen.distance)
                && next() >= PAST_THREE =>
        {
            Some(Step::Enter)
        }
        _ => None,
    }
}

/// Computes `(new_count, new_shown)` when first person should be appended to the camera menu
/// list, or `None` when the title's list should be kept as-is.
fn with_first_person(
    seen: Seen,
    count: u32,
    shown: u32,
    flag: impl FnOnce() -> bool,
) -> Option<(u32, u32)> {
    if count == 0 || count >= LIST_SLOTS || seen.phone {
        return None;
    }
    let listed = match seen.state {
        NORMAL if !seen.refused => (count + 1, shown),
        FIRST_PERSON => (count + 1, count),
        _ => return None,
    };
    if seen.held || seen.forced || flag() {
        return None;
    }
    Some(listed)
}

type Answer = (bool, Option<(u32, Seen, Option<Step>)>);

/// Answers the toggle query: checks the title's own `pressed(action)` first, then synthesizes
/// a toggle from View when `action == TOGGLE` and [`step`] asks for one.
fn answer(
    action: u32,
    pressed: impl Fn(u32) -> bool,
    seen: impl FnOnce() -> Seen,
    flag: impl FnOnce() -> bool,
    next: impl FnOnce(i32) -> i32,
) -> Answer {
    if pressed(action) {
        return (true, None);
    }
    if action != TOGGLE {
        return (false, None);
    }
    let Some(view) = VIEW.into_iter().find(|&v| pressed(v)) else {
        return (false, None);
    };
    let seen = seen();
    let asked = step(seen, flag, || next(seen.distance));
    (asked.is_some(), Some((view, seen, asked)))
}

const PROBED: usize = 8;
const PROBED_STATES: usize = 16;

fn first_time(logged: &mut Vec<(u32, Seen)>, press: (u32, Seen)) -> bool {
    if logged.len() >= PROBED || logged.contains(&press) {
        return false;
    }
    logged.push(press);
    true
}

static UNASKED: Mutex<Vec<(u32, Seen)>> = Mutex::new(Vec::new());
static LAST_STATE: AtomicI64 = AtomicI64::new(i64::MIN);
static LAST_F7: AtomicBool = AtomicBool::new(false);
static STATE_CHANGES: AtomicUsize = AtomicUsize::new(0);
static LISTED: AtomicU8 = AtomicU8::new(0);

const FLAGS: [usize; 6] = [0xa8, REQUEST, PHONE[0], PHONE[1], FORCED, LATCH];

static TITLE_PRESSED: AtomicUsize = AtomicUsize::new(0);
static TITLE_NEXT: AtomicUsize = AtomicUsize::new(0);
static TITLE_HELD: AtomicUsize = AtomicUsize::new(0);
static TITLE_FILL: AtomicUsize = AtomicUsize::new(0);

type Pressed = unsafe extern "system" fn(u32, *const usize, u32) -> u8;
type Next = unsafe extern "system" fn(usize, i32) -> i32;
type Held = unsafe extern "system" fn(usize) -> u8;
type Fill = unsafe extern "system" fn(usize);

#[derive(Clone, Copy)]
struct Calls {
    pressed: usize,
    next: usize,
    held: usize,
    fill: usize,
}

impl Calls {
    fn title() -> Self {
        Self {
            pressed: TITLE_PRESSED.load(Acquire),
            next: TITLE_NEXT.load(Acquire),
            held: TITLE_HELD.load(Acquire),
            fill: TITLE_FILL.load(Acquire),
        }
    }
}

/// Reads the view context's own fields without dereferencing external pointers.
///
/// # Safety
/// `context` must be the live view context being updated on this thread and `calls.held` must
/// be the verified title check (or a compatible function).
unsafe fn seen_at(calls: Calls, context: usize) -> Seen {
    let read_i32 = |at: usize| {
        // SAFETY: caller guarantees `context` is the live view context.
        unsafe { std::ptr::read_unaligned((context + at) as *const i32) }
    };
    let read_u8 = |at: usize| {
        // SAFETY: caller guarantees `context` is the live view context.
        let v = unsafe { std::ptr::read((context + at) as *const u8) };
        v != 0
    };
    // SAFETY: caller guarantees `calls.held` matches the title's View-step check.
    let check = unsafe { std::mem::transmute::<usize, Held>(calls.held)(context) } != 0;
    Seen {
        state: read_i32(STATE),
        distance: read_i32(DISTANCE),
        fourth: read_u8(FOURTH),
        forced: read_u8(FORCED),
        phone: read_u8(REQUEST) || PHONE.iter().any(|&at| read_u8(at)),
        latched: read_u8(LATCH),
        held: check || read_u8(HOLD),
        refused: REFUSALS.iter().any(|&at| read_u8(at)),
    }
}

/// Reads the optional hold flag behind `context + 0x18` when both `+0x10` and `+0x18` are non-null.
///
/// # Safety
/// `context` must be the live view context being updated on this thread.
unsafe fn flag_at(context: usize) -> bool {
    let read_ptr = |at: usize| {
        // SAFETY: caller guarantees `context` is the live view context.
        unsafe { std::ptr::read_unaligned((context + at) as *const usize) }
    };
    let (set, behind) = (read_ptr(HOLD_SET), read_ptr(HOLD_BEHIND));
    // SAFETY: `behind` is a live boolean flag pointer owned by the view context when non-null.
    set != 0 && behind != 0 && unsafe { title_mem::read_live::<u8>(behind) }.is_some_and(|b| b != 0)
}

unsafe extern "system" fn toggle_pressed(
    count: u32,
    events: *const usize,
    action: u32,
    context: usize,
) -> u8 {
    let calls = Calls::title();
    if calls.pressed == 0 {
        return 0;
    }
    if context == 0 {
        // SAFETY: verified title `PRESSED` function with original arguments.
        return unsafe { std::mem::transmute::<usize, Pressed>(calls.pressed)(count, events, action) };
    }
    // SAFETY: called synchronously from `+0x422_42de` with the live view context in `rsi`.
    unsafe {
        toggle_pressed_with(
            calls,
            pool::TABLE.get(),
            victory_hle::firstperson::on(),
            count,
            events,
            action,
            context,
        )
    }
}

/// Core toggle-query hook body.
///
/// # Safety
/// `context` must be the live view context on the title's update thread; `calls.pressed`,
/// `calls.next`, and `calls.held` must be valid Win64 functions matching the title signatures.
unsafe fn toggle_pressed_with(
    calls: Calls,
    table: Option<&pool::Table>,
    f7_pinned: bool,
    count: u32,
    events: *const usize,
    action: u32,
    context: usize,
) -> u8 {
    // SAFETY: caller guarantees `calls.pressed` is valid with signature `Pressed`.
    let title = unsafe { std::mem::transmute::<usize, Pressed>(calls.pressed) };
    // SAFETY: `context` is the live view context on this thread.
    let state = i64::from(unsafe { std::ptr::read_unaligned((context + STATE) as *const i32) });
    // SAFETY: phone flag bytes lie inside `context`.
    let phone = [REQUEST, PHONE[0], PHONE[1]]
        .iter()
        .any(|&at| unsafe { std::ptr::read((context + at) as *const u8) } != 0);
    camera_fade::note(state == i64::from(FIRST_PERSON) && !phone);

    let was = LAST_STATE.swap(state, Relaxed);
    let f7_changed = LAST_F7.swap(f7_pinned, Relaxed) != f7_pinned;
    if was != state || f7_changed {
        victory_gpu::framewarp::set_first_person(state == i64::from(FIRST_PERSON) || f7_pinned);
    }
    if was != state && STATE_CHANGES.fetch_add(1, Relaxed) < PROBED_STATES {
        let from = (was != i64::MIN).then_some(was);
        tracing::info!(
            ?from,
            to = state,
            context = format_args!("{context:#x}"),
            "first person suite: view state changed"
        );
    }

    // While F7 / F10 forced first-person lock is active (`hooks::first_person`), defer to F7
    // rather than synthesizing View/pool toggles that the selector hook would immediately undo.
    if f7_pinned {
        if let Some(t) = table {
            let _ = t.toggle(context, true, || {
                // SAFETY: `manual == true` returns before invoking this closure.
                unsafe { seen_at(calls, context) }
            });
        }
        // SAFETY: title's own call with original arguments.
        return unsafe { title(count, events, action) };
    }

    let pressed = |a: u32| {
        // SAFETY: title's own call with original arguments.
        let v = unsafe { title(count, events, a) };
        v != 0
    };
    let seen = || {
        // SAFETY: caller's contract for `context` and `calls.held`.
        unsafe { seen_at(calls, context) }
    };
    let flag = || {
        // SAFETY: caller's contract for `context`.
        unsafe { flag_at(context) }
    };
    let next = |from: i32| {
        // SAFETY: caller guarantees `calls.next` matches the title's next-distance function.
        unsafe { std::mem::transmute::<usize, Next>(calls.next)(context, from) }
    };

    let (yes, asked) = answer(action, pressed, seen, flag, next);
    match asked {
        Some((view, seen, Some(step))) => {
            tracing::info!(
                ?step,
                ?seen,
                view = format_args!("{view:#x}"),
                thread = ?std::thread::current().id(),
                context = format_args!("{context:#x}"),
                "first person suite: View asks for the title's toggle"
            );
        }
        Some((view, seen, None))
            if first_time(&mut UNASKED.lock().unwrap_or_else(|e| e.into_inner()), (view, seen)) =>
        {
            let [a8, d6, d7, ed, d0, e9] = FLAGS.map(|at| {
                // SAFETY: flag bytes lie inside the live view context.
                unsafe { std::ptr::read((context + at) as *const u8) }
            });
            tracing::info!(
                ?seen,
                view = format_args!("{view:#x}"),
                flags = format_args!(
                    "+0xa8 {a8} +0xd6 {d6} +0xd7 {d7} +0xed {ed} +0xd0 {d0} +0xe9 {e9}"
                ),
                context = format_args!("{context:#x}"),
                "first person suite: View pressed, no toggle asked"
            );
        }
        Some(_) | None => {}
    }

    let pool_toggle =
        table.is_some_and(|t| t.toggle(context, action != TOGGLE || yes || asked.is_some(), seen));
    u8::from(yes || pool_toggle)
}

unsafe extern "system" fn fill_list(context: usize) {
    let calls = Calls::title();
    if calls.fill == 0 {
        return;
    }
    // SAFETY: called synchronously from `+0x422_446f` with the live view context.
    unsafe { fill_list_with(calls, context) };
}

/// Core camera-menu list hook body.
///
/// # Safety
/// `context` must be the live view context; `calls.fill` and `calls.held` must be valid.
unsafe fn fill_list_with(calls: Calls, context: usize) {
    // SAFETY: title's own list-fill function with original argument.
    unsafe { std::mem::transmute::<usize, Fill>(calls.fill)(context) };
    if context == 0 {
        return;
    }
    let field = |at: usize| (context + at) as *mut u32;
    let untold = |bit: u8| LISTED.fetch_or(bit, Relaxed) & bit == 0;
    let flag = || {
        // SAFETY: caller's contract for `context`.
        unsafe { flag_at(context) }
    };
    // SAFETY: `context` is the live view context whose list was just populated by `calls.fill`.
    let (seen, count, shown) = unsafe {
        (
            seen_at(calls, context),
            std::ptr::read_unaligned(field(COUNT)),
            std::ptr::read_unaligned(field(SHOWN)),
        )
    };
    match with_first_person(seen, count, shown, flag) {
        Some((now, lit)) => {
            // SAFETY: `with_first_person` guarantees `count < LIST_SLOTS` (4), within `CAMERAS`.
            unsafe {
                std::ptr::write_unaligned(field(CAMERAS + 4 * count as usize), FIRST_PERSON_CAMERA);
                std::ptr::write_unaligned(field(SHOWN), lit);
                std::ptr::write_unaligned(field(COUNT), now);
            }
            if untold(if seen.state == FIRST_PERSON { 2 } else { 1 }) {
                tracing::info!(
                    state = seen.state,
                    count = now,
                    shown = lit,
                    "first person suite: camera menu lists first person as its own entry"
                );
            }
        }
        None if count >= LIST_SLOTS
            && matches!(seen.state, NORMAL | FIRST_PERSON)
            && untold(4) =>
        {
            tracing::info!(
                state = seen.state,
                count,
                "first person suite: camera menu list is full (title fourth view offered)"
            );
        }
        None => {}
    }
}

/// Verifies all view-update anchors and installs the View-button 4th-step toggle hook.
///
/// # Safety
/// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
unsafe fn hook_toggle(base: usize, size: usize) -> Patched {
    if !within(size, UPDATE, UPDATE_LEN)
        || !within(size, WINDOW, WINDOW_LEN)
        || !within(size, GUARDS, GUARDS_LEN)
        || !within(size, PRESSED, PRESSED_HEAD.len())
        || !within(size, NEXT, NEXT_HEAD.len())
        || !within(size, HELD, HELD_HEAD.len())
    {
        return Patched::Failed("outside the image");
    }
    if call_rel32_target(TOGGLE_CALL_AT, &TOGGLE_CALL_BYTES) != Some(PRESSED)
        || call_rel32_target(GUARDS_CALL_AT, &GUARDS_CALL_BYTES) != Some(HELD)
    {
        return Patched::Failed("internal call target mismatch");
    }
    // SAFETY: bounds checked above against caller's mapped image.
    let ok = unsafe {
        matches_fnv64(base, size, UPDATE, UPDATE_LEN, UPDATE_HASH)
            && matches_fnv64(base, size, WINDOW, WINDOW_LEN, WINDOW_HASH)
            && holds(base, size, TOGGLE_CALL_AT, &TOGGLE_CALL_BYTES)
            && holds(base, size, PRESSED, &PRESSED_HEAD)
            && holds(base, size, NEXT, &NEXT_HEAD)
            && matches_fnv64(base, size, GUARDS, GUARDS_LEN, GUARDS_HASH)
            && holds(base, size, GUARDS_CALL_AT, &GUARDS_CALL_BYTES)
            && holds(base, size, HELD, &HELD_HEAD)
    };
    if !ok {
        return Patched::Differs;
    }
    TITLE_PRESSED.store(base + PRESSED, Release);
    TITLE_NEXT.store(base + NEXT, Release);
    TITLE_HELD.store(base + HELD, Release);
    let stub = toggle_stub(toggle_pressed as *const () as usize);
    // SAFETY: verified direct 5-byte call in idle mapped image; stub matches Win64 ABI.
    match unsafe { call_near_stub(base + TOGGLE_CALL_AT, &TOGGLE_CALL_BYTES, &stub) } {
        Ok(()) => Patched::Done,
        Err(error) => {
            tracing::warn!(%error, "first person suite: toggle stub placement failed");
            Patched::Failed("could not place toggle stub")
        }
    }
}

/// Verifies the camera-menu list anchors and atomically installs both the relaxed state test
/// (`+0xae_25b4`) and the 4th camera entry append (`+0x422_446f`), rolling back on partial error.
///
/// # Safety
/// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
unsafe fn hook_camera_menu(base: usize, size: usize) -> Patched {
    if !within(size, LIST, LIST_HEAD_LEN) || !within(size, LIST_CALL, LIST_CALL_BYTES.len()) {
        return Patched::Failed("outside the image");
    }
    let call_bytes: [u8; 5] = match LIST_CALL_BYTES[LIST_CALL_AT..].try_into() {
        Ok(b) => b,
        Err(_) => return Patched::Failed("malformed call slice"),
    };
    if call_rel32_target(LIST_CALL + LIST_CALL_AT, &call_bytes) != Some(LIST) {
        return Patched::Failed("internal list call mismatch");
    }
    // SAFETY: bounds checked above against caller's mapped image.
    let ok = unsafe {
        matches_fnv64(base, size, LIST, LIST_HEAD_LEN, LIST_HEAD_HASH)
            && holds(base, size, LIST_TEST_AT, &LIST_TEST_BYTES)
            && holds(base, size, LIST_CALL, &LIST_CALL_BYTES)
    };
    if !ok {
        return Patched::Differs;
    }
    TITLE_FILL.store(base + LIST, Release);
    let stub = list_stub();
    // SAFETY: verified 6-byte `cmp` instruction in idle mapped image; stub preserves all regs.
    if let Err(error) = unsafe { call_near_stub(base + LIST_TEST_AT, &LIST_TEST_BYTES, &stub) } {
        tracing::warn!(%error, "first person suite: camera menu state test stub failed");
        return Patched::Failed("could not place camera menu state test stub");
    }
    // SAFETY: verified 5-byte `call` to `LIST` in idle mapped image; rollback restores state test.
    if let Err(error) = unsafe {
        victory_loader::call_site(
            base + LIST_CALL + LIST_CALL_AT,
            &call_bytes,
            fill_list as *const () as usize,
        )
    } {
        // SAFETY: reverting `LIST_TEST_AT` just written above on idle code.
        unsafe { restore_site(base + LIST_TEST_AT, &LIST_TEST_BYTES) };
        TITLE_FILL.store(0, Release);
        tracing::warn!(%error, "first person suite: camera menu list call hook failed (rolled back)");
        return Patched::Failed("could not hook camera menu list call");
    }
    Patched::Done
}

// ---------------------------------------------------------------------------
// 3. Black-fade suppression in first person (`camera_fade`)
// ---------------------------------------------------------------------------

mod camera_fade {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use super::{Patched, call_rel32_target, decode_rel32_target, title_mem};
    use crate::patch_util::{call_near_stub, holds, matches_fnv64, within};

    const EFFECT: usize = 0x423_8a40;
    const EFFECT_LEN: usize = 0x42;
    const EFFECT_HASH: u64 = 0xed5d_8eb8_b068_7627;

    /// `mov edi, [+0xabbef44]` at `+0x423_8a47` (6 bytes).
    const COUNT_INSN_AT: usize = EFFECT + 7;
    const COUNT_INSN_BYTES: [u8; 6] = [0x8b, 0x3d, 0xf7, 0x64, 0x98, 0x06];
    const COUNT: usize = 0xabb_ef44;

    /// `mov byte ptr [rsp+0x20], 0; call +0xb2cb00` at `+0x423_8a78` (10 bytes).
    pub(super) const SITE: usize = EFFECT + 0x38;
    const SITE_BYTES: [u8; 10] = [
        0xc6, 0x44, 0x24, 0x20, 0x00, 0xe8, 0x7e, 0x40, 0x8f, 0xfc,
    ];

    const PLAY: usize = 0xb2_cb00;
    const PLAY_HEAD: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];

    const GETTER: usize = 0x507_3c10;
    const GETTER_BYTES: [u8; 8] = [0x48, 0x8b, 0x05, 0xd1, 0xb0, 0x98, 0x04, 0xc3];
    pub(super) const MANAGER: usize = 0x99f_ece8;

    const SWITCH: usize = 0x420_f3e0;
    const SWITCH_LEN: usize = 0x3a;
    const SWITCH_HASH: u64 = 0xe8c5_a26f_317d_9f5c;

    const SETTINGS: usize = 0x270;
    const SWITCH_EFFECT: usize = 0x190;

    const HANDED: usize = 0x1bb_d8fc;
    const HANDED_BYTES: [u8; 0x12] = [
        0xe8, 0x0f, 0x63, 0x4b, 0x03, // call +0x5073c10
        0x48, 0x89, 0xc1, // mov rcx, rax
        0x31, 0xd2, // xor edx, edx
        0x45, 0x31, 0xc0, // xor r8d, r8d
        0xe8, 0xd2, 0x1a, 0x65, 0x02, // call +0x420f3e0
    ];

    const START: usize = 0x70;
    pub(super) const HELD: u32 = 30;
    const NONE: u64 = u64::MAX;

    static SINCE: AtomicU64 = AtomicU64::new(NONE);
    static COUNT_AT: AtomicUsize = AtomicUsize::new(0);
    static TITLE_PLAY: AtomicUsize = AtomicUsize::new(0);
    static MANAGER_AT: AtomicUsize = AtomicUsize::new(0);
    const LOGGED: u64 = 4;
    static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

    type Play = unsafe extern "system" fn(u32, u32, u32, f32, u8);

    pub(super) fn since(was: Option<u32>, own: bool, now: u32) -> Option<u32> {
        own.then(|| was.unwrap_or(now))
    }

    pub(super) fn left_out(
        effect: u32,
        switch: Option<u32>,
        since: Option<u32>,
        start: u32,
    ) -> bool {
        switch == Some(effect)
            && since.is_some_and(|s| (start.wrapping_sub(s) as i32) >= (HELD as i32))
    }

    pub(super) fn note(own: bool) {
        let at = COUNT_AT.load(Acquire);
        if at == 0 {
            return;
        }
        // SAFETY: `COUNT_AT` is the verified mapped global `+0xabb_ef44`.
        let now = unsafe { std::ptr::read_volatile(at as *const u32) };
        let was = SINCE.load(Relaxed);
        let was = (was != NONE).then_some(was as u32);
        SINCE.store(since(was, own, now).map_or(NONE, u64::from), Relaxed);
    }

    fn switch_effect(manager: usize) -> Option<u32> {
        // SAFETY: `MANAGER_AT` is the verified global pointer slot for the live camera manager.
        let mgr = unsafe { title_mem::read_live::<usize>(manager) }?;
        if mgr == 0 {
            return None;
        }
        // SAFETY: `SETTINGS` (+0x30) is an inline pointer field of the live camera manager.
        let settings = unsafe { title_mem::read_live::<usize>(mgr.checked_add(SETTINGS)?) }?;
        if settings == 0 {
            return None;
        }
        // SAFETY: `SWITCH_EFFECT` (+0x2b8) is an inline field of the live camera settings object.
        unsafe { title_mem::read_live::<u32>(settings.checked_add(SWITCH_EFFECT)?) }
    }

    /// Emits the 31-byte Win64 stub replacing `mov byte [rsp+0x20], 0; call +0xb2cb00`:
    /// keeps 16-byte stack alignment (`sub rsp, 0x38` after `call` pushed 8 bytes), writes
    /// arg 5 (`0`) and arg 6 (`rsi`, the camera object), calls `hook`, restores `rsp`, and returns.
    pub(super) fn fade_stub(hook: usize) -> [u8; 31] {
        let mut code = [0u8; 31];
        code[..14].copy_from_slice(&[
            0x48, 0x83, 0xec, 0x38, // sub rsp, 0x38
            0xc6, 0x44, 0x24, 0x20, 0x00, // mov byte ptr [rsp+0x20], 0
            0x48, 0x89, 0x74, 0x24, 0x28, // mov qword ptr [rsp+0x28], rsi
        ]);
        code[14..16].copy_from_slice(&[0x48, 0xb8]);
        code[16..24].copy_from_slice(&(hook as u64).to_le_bytes());
        code[24..].copy_from_slice(&[
            0xff, 0xd0, // call rax
            0x48, 0x83, 0xc4, 0x38, // add rsp, 0x38
            0xc3, // ret
        ]);
        code
    }

    unsafe extern "system" fn play(
        effect: u32,
        second: u32,
        third: u32,
        weight: f32,
        fifth: u8,
        object: usize,
    ) {
        let title = TITLE_PLAY.load(Acquire);
        if title == 0 {
            return;
        }
        let since = SINCE.load(Relaxed);
        let since = (since != NONE).then_some(since as u32);
        // SAFETY: `object` is the live camera object in `rsi` passed from the hooked fade site.
        let start = object
            .checked_add(START)
            .and_then(|a| unsafe { title_mem::read_live::<u32>(a) });
        let switch = switch_effect(MANAGER_AT.load(Acquire));
        if let Some(start) = start
            && left_out(effect, switch, since, start)
        {
            if LEFT_OUT.fetch_add(1, Relaxed) < LOGGED {
                tracing::info!(
                    effect = format_args!("{effect:#x}"),
                    object = format_args!("{object:#x}"),
                    start,
                    since,
                    "first person suite: suppressed sub-camera switch fade"
                );
            }
            return;
        }
        // SAFETY: verified title `PLAY` function invoked with original arguments.
        unsafe { std::mem::transmute::<usize, Play>(title)(effect, second, third, weight, fifth) };
    }

    pub(super) fn anchors_internally_consistent() -> bool {
        let site_call: [u8; 5] = match SITE_BYTES[5..10].try_into() {
            Ok(b) => b,
            Err(_) => return false,
        };
        let handed_get: [u8; 5] = match HANDED_BYTES[0..5].try_into() {
            Ok(b) => b,
            Err(_) => return false,
        };
        let handed_sw: [u8; 5] = match HANDED_BYTES[13..18].try_into() {
            Ok(b) => b,
            Err(_) => return false,
        };
        decode_rel32_target(COUNT_INSN_AT, 6, 2, &COUNT_INSN_BYTES) == Some(COUNT)
            && call_rel32_target(SITE + 5, &site_call) == Some(PLAY)
            && decode_rel32_target(GETTER, 7, 3, &GETTER_BYTES) == Some(MANAGER)
            && call_rel32_target(HANDED, &handed_get) == Some(GETTER)
            && call_rel32_target(HANDED + 13, &handed_sw) == Some(SWITCH)
    }

    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        if !within(size, EFFECT, EFFECT_LEN)
            || !within(size, PLAY, PLAY_HEAD.len())
            || !within(size, GETTER, GETTER_BYTES.len())
            || !within(size, SWITCH, SWITCH_LEN)
            || !within(size, HANDED, HANDED_BYTES.len())
            || !within(size, COUNT, 4)
            || !within(size, MANAGER, 8)
        {
            return Patched::Failed("outside the image");
        }
        if !anchors_internally_consistent() {
            return Patched::Failed("internal fade anchor mismatch");
        }
        // SAFETY: bounds checked above against caller's mapped image.
        let ok = unsafe {
            matches_fnv64(base, size, EFFECT, EFFECT_LEN, EFFECT_HASH)
                && holds(base, size, COUNT_INSN_AT, &COUNT_INSN_BYTES)
                && holds(base, size, SITE, &SITE_BYTES)
                && holds(base, size, PLAY, &PLAY_HEAD)
                && holds(base, size, GETTER, &GETTER_BYTES)
                && matches_fnv64(base, size, SWITCH, SWITCH_LEN, SWITCH_HASH)
                && holds(base, size, HANDED, &HANDED_BYTES)
        };
        if !ok {
            return Patched::Differs;
        }
        TITLE_PLAY.store(base + PLAY, Release);
        MANAGER_AT.store(base + MANAGER, Release);
        let stub = fade_stub(play as *const () as usize);
        // SAFETY: verified 10-byte sequence in idle mapped image; stub matches Win64 ABI.
        match unsafe { call_near_stub(base + SITE, &SITE_BYTES, &stub) } {
            Ok(()) => {
                COUNT_AT.store(base + COUNT, Release);
                Patched::Done
            }
            Err(error) => {
                TITLE_PLAY.store(0, Release);
                MANAGER_AT.store(0, Release);
                tracing::warn!(%error, "first person suite: fade stub placement failed");
                Patched::Failed("could not place fade stub")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Pool cue aiming temporary third-person switch (`pool`)
// ---------------------------------------------------------------------------

mod pool {
    use std::sync::{Mutex, OnceLock};

    use super::{
        FIRST_PERSON, NORMAL, Patched, Seen, call_rel32_target, camera_fade, title_mem,
    };
    use crate::patch_util::{holds, matches_fnv64, within};

    const GROUP: usize = 0x940;
    const AIMING: usize = 0xa93;
    const POOL: u32 = 0x25dc_bacc;
    const FADE: u32 = 0xb3bb_5c45;

    const TIMED: usize = 0x3c2_ac70;
    pub(super) const SITE: usize = 0x3c0_fc56;
    const CALL: [u8; 5] = [0xe8, 0x15, 0xb0, 0x01, 0x00];
    type Timed = unsafe extern "system" fn(u32, u32);

    pub(super) static TABLE: OnceLock<Table> = OnceLock::new();

    #[derive(Default, Debug, PartialEq, Eq)]
    pub(super) enum Aim {
        #[default]
        Idle,
        Cut,
        Waiting(usize),
        Restore(usize),
    }

    pub(super) struct Table {
        manager_at: usize,
        original: Timed,
        aim: Mutex<Aim>,
    }

    impl Table {
        pub(super) fn new(manager_at: usize, original: Timed) -> Self {
            Self {
                manager_at,
                original,
                aim: Mutex::new(Aim::default()),
            }
        }

        fn aiming(&self) -> Option<bool> {
            // SAFETY: `manager_at` is the verified global pointer slot for the camera manager.
            let manager = unsafe { title_mem::read_live::<usize>(self.manager_at) }?;
            // SAFETY: `GROUP` and `AIMING` are inline fields of the live camera manager.
            if manager == 0 || unsafe { title_mem::read_live::<u32>(manager.checked_add(GROUP)?) }? != POOL {
                return None;
            }
            let aim = unsafe { title_mem::read_live::<u8>(manager.checked_add(AIMING)?) }?;
            Some(aim != 0)
        }

        /// # Safety
        /// `self.original` must be valid to call with `(effect, duration)`.
        unsafe fn timed(&self, effect: u32, duration: u32) {
            if effect == FADE && duration == 500 && self.aiming() == Some(true) {
                let mut aim = self.aim.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(*aim, Aim::Idle) {
                    *aim = Aim::Cut;
                }
            }
            // SAFETY: original title function called with its exact arguments, lock dropped.
            unsafe { (self.original)(effect, duration) };
        }

        pub(super) fn toggle(
            &self,
            context: usize,
            manual: bool,
            view: impl FnOnce() -> Seen,
        ) -> bool {
            let mut aim = self.aim.lock().unwrap_or_else(|e| e.into_inner());
            step_aim(&mut aim, context, manual, || self.aiming(), view)
        }
    }

    /// Pure state transition for pool aiming auto-switch, separated for unit testing.
    pub(super) fn step_aim(
        aim: &mut Aim,
        context: usize,
        manual: bool,
        aiming_now: impl FnOnce() -> Option<bool>,
        view: impl FnOnce() -> Seen,
    ) -> bool {
        let pending = std::mem::take(aim);
        match pending {
            Aim::Idle => return false,
            Aim::Waiting(owner) | Aim::Restore(owner) if owner != context => return false,
            _ if manual => return false,
            _ => {}
        }
        let Some(aiming) = aiming_now() else {
            return false;
        };
        let seen = view();
        if seen.phone
            || seen.forced
            || seen.held
            || !matches!(seen.state, FIRST_PERSON | NORMAL)
        {
            return false;
        }
        match pending {
            Aim::Restore(_) if aiming || seen.latched => {
                *aim = pending;
                false
            }
            Aim::Restore(_) => seen.state == NORMAL && !seen.refused,
            _ if aiming && seen.state == FIRST_PERSON => {
                *aim = if seen.latched {
                    Aim::Waiting(context)
                } else {
                    Aim::Restore(context)
                };
                !seen.latched
            }
            _ => false,
        }
    }

    unsafe extern "system" fn timed(effect: u32, duration: u32) {
        if let Some(table) = TABLE.get() {
            // SAFETY: `TABLE` holds the verified `TIMED` function pointer.
            unsafe { table.timed(effect, duration) };
        }
    }

    pub(super) fn call_target_matches() -> bool {
        call_rel32_target(SITE, &CALL) == Some(TIMED)
    }

    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    /// Call only after `camera_fade::apply` verified `camera_fade::MANAGER`.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        let regions = [
            (0x420_d090usize, 22usize, 0xbfeb_6c69_4997_0feau64),
            (0x5da_d9c0, 24, 0x7714_c10d_6842_0744),
            (SITE - 8, 13, 0x5cd6_64bc_c22f_915a),
            (TIMED, 36, 0xb736_02d9_9af5_6fdd),
        ];
        if !call_target_matches() || !within(size, camera_fade::MANAGER, 8) {
            return Patched::Failed("internal pool anchor mismatch");
        }
        for (at, len, hash) in regions {
            if !within(size, at, len) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { matches_fnv64(base, size, at, len, hash) } {
                return Patched::Differs;
            }
        }
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, SITE, &CALL) } {
            return Patched::Differs;
        }
        // SAFETY: verified target function has signature `Timed`.
        let original = unsafe { std::mem::transmute::<usize, Timed>(base + TIMED) };
        let _ = TABLE.set(Table::new(base + camera_fade::MANAGER, original));
        // SAFETY: verified direct 5-byte call in idle mapped image.
        match unsafe { victory_loader::call_site(base + SITE, &CALL, timed as *const () as usize) }
        {
            Ok(()) => Patched::Done,
            Err(error) => {
                tracing::warn!(%error, "first person suite: pool timed call hook failed");
                Patched::Failed("could not hook pool timed effect call")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Eye offset preservation in zero-offset dance context (`eye`)
// ---------------------------------------------------------------------------

mod eye {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use super::{Patched, call_rel32_target, look_lift, title_mem};
    use crate::patch_util::{holds, matches_fnv64, within};

    pub(super) const SITE: usize = 0x154_5e04;
    const CALL: [u8; 5] = [0xe8, 0x17, 0x00, 0x00, 0x00];
    const PUSH: usize = 0x154_5e20;
    type Push = unsafe extern "system" fn(usize, usize, usize);

    const CAMERA: usize = 0x65b_5f10;
    const BASES: [usize; 2] = [0xf20, 0xb68];
    const DESCRIPTOR: usize = 0x664_1410;
    const VALUE: usize = 0x18;
    const RULE_CLASS: usize = 0x65b_b790;
    const RULE_VALUES: [usize; 3] = [0x90, 0xb0, 0xd0];
    const RULE_DEFINITION: usize = 0x48;
    const NO_OFFSET: usize = 0xb8;
    const NAME: usize = 0x8;
    const DANCE: u32 = 0xc308_c4bc;
    const RULE_STATE: usize = 0x30;

    static BASE: AtomicUsize = AtomicUsize::new(0);
    const LOGGED: u64 = 4;
    static LEFT_OUT: AtomicU64 = AtomicU64::new(0);
    static NO_OFFSET_RULE: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum EyePush {
        Other,
        Offset,
        NoOffset(usize),
    }

    pub(super) fn eye_push(
        binding: usize,
        descriptor: usize,
        base: usize,
        read: impl Fn(usize) -> Option<u64>,
    ) -> EyePush {
        let camera = (base + CAMERA) as u64;
        let is_eye = BASES
            .iter()
            .any(|&at| binding.checked_sub(at).and_then(&read) == Some(camera));
        if !is_eye {
            return EyePush::Other;
        }
        let rule = RULE_VALUES.iter().find_map(|&at| {
            descriptor
                .checked_sub(at)
                .filter(|&rule| dance(rule, base, &read))
        });
        let zero = read(descriptor) == Some((base + DESCRIPTOR) as u64)
            && descriptor
                .checked_add(VALUE)
                .and_then(&read)
                .is_some_and(|v| f32::from_bits(v as u32) == 0.0);
        match rule {
            Some(rule) if zero => EyePush::NoOffset(rule),
            _ => EyePush::Offset,
        }
    }

    fn dance(rule: usize, base: usize, read: impl Fn(usize) -> Option<u64>) -> bool {
        read(rule) == Some((base + RULE_CLASS) as u64)
            && rule
                .checked_add(RULE_DEFINITION)
                .and_then(&read)
                .is_some_and(|definition| {
                    let field = |at: usize| (definition as usize).checked_add(at).and_then(&read);
                    field(NAME).is_some_and(|name| name as u32 == DANCE)
                        && field(NO_OFFSET).is_some_and(|flags| flags as u8 != 0)
                })
    }

    pub(super) fn live(rule: usize, base: usize, read: impl Fn(usize) -> Option<u64>) -> bool {
        dance(rule, base, &read)
            && rule
                .checked_add(RULE_STATE)
                .and_then(read)
                .is_some_and(|state| state as u32 == 0)
    }

    pub(super) fn no_offset_context() -> bool {
        let rule = NO_OFFSET_RULE.load(Relaxed);
        if rule == 0 {
            return false;
        }
        let base = BASE.load(Acquire);
        if base == 0 {
            return false;
        }
        if live(rule, base, title_mem::read_u64) {
            return true;
        }
        if NO_OFFSET_RULE
            .compare_exchange(rule, 0, Relaxed, Relaxed)
            .is_ok()
        {
            tracing::info!("first person suite: zero-offset dance context ended");
        }
        false
    }

    unsafe extern "system" fn push(binding: usize, descriptor: usize, entry: usize) {
        let base = BASE.load(Acquire);
        if base == 0 {
            return;
        }
        // SAFETY: `entry` and `descriptor` are live objects passed directly into `PUSH`.
        unsafe { look_lift::note_live(binding, descriptor, entry, base) };
        // Hot-path filter: when not in an active dance zero-offset context (the
        // 99.99% case), only a zero-valued `DESCRIPTOR` embedded inside a
        // `RULE_CLASS` dance rule (`descriptor - 0x90/0xb0/0xd0`) can trigger
        // `NoOffset`. Checking `descriptor` + same-page `RULE_CLASS` first avoids
        // calling `VirtualQuery` + `ReadProcessMemory` on `binding - 0xf20/0xb68`
        // across all `SysDependency` worker threads.
        let need_eye_check = NO_OFFSET_RULE.load(Relaxed) != 0
            || {
                // SAFETY: `descriptor` is a live title descriptor object passed to `PUSH`.
                let vtable = unsafe { title_mem::read_live::<u64>(descriptor) };
                vtable == Some((base + DESCRIPTOR) as u64)
                    && descriptor
                        .checked_add(VALUE)
                        // SAFETY: `VALUE` (+0x18) is an inline field of the verified `DESCRIPTOR` class.
                        .and_then(|a| unsafe { title_mem::read_live::<u32>(a) })
                        .is_some_and(|v| f32::from_bits(v) == 0.0)
                    && RULE_VALUES.iter().any(|&at| {
                        // SAFETY: `descriptor` is a live mapped object; same-page reads avoid syscalls.
                        let vtable = unsafe { title_mem::read_neg_u64_from_live(descriptor, at) };
                        vtable == Some((base + RULE_CLASS) as u64)
                    })
            };
        if need_eye_check {
            match eye_push(binding, descriptor, base, title_mem::read_u64) {
                EyePush::NoOffset(rule) => {
                    if LEFT_OUT.fetch_add(1, Relaxed) < LOGGED {
                        tracing::info!(
                            binding = format_args!("{binding:#x}"),
                            "first person suite: skipped zero eye offset for dance context"
                        );
                    }
                    if NO_OFFSET_RULE.swap(rule, Relaxed) == 0 {
                        tracing::info!("first person suite: zero-offset dance context began");
                    }
                    return;
                }
                EyePush::Offset => {
                    if NO_OFFSET_RULE.swap(0, Relaxed) != 0 {
                        tracing::info!("first person suite: eye-offset context resumed");
                    }
                }
                EyePush::Other => {}
            }
        }
        // SAFETY: verified title `PUSH` function called with its exact arguments.
        unsafe { std::mem::transmute::<usize, Push>(base + PUSH)(binding, descriptor, entry) };
    }

    pub(super) fn call_target_matches() -> bool {
        call_rel32_target(SITE, &CALL) == Some(PUSH)
    }

    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        let regions = [
            (0x154_5de0usize, 0x35usize, 0xa912_a859_c593_96d3u64),
            (PUSH, 0xa, 0x8d7d_d062_28ac_b839),
            (0x41f_a9ed, 0x1c, 0x04db_886d_04bc_f571),
            (0x41f_aaae, 0x1a, 0xf258_7791_c4e0_4cfc),
            (0x585_9718, 0x76, 0x53ac_fa51_a6b9_da7c),
            (0x585_97c0, 0x62, 0x74a8_3a99_0e06_5233),
            (0x1b4_4790, 0x70, 0x1a0d_183a_d9bb_a89a),
            (0x4a_8c10, 0x5c, 0x94a5_c54e_d8ab_5337),
            (0x427_f1f0, 0x101, 0xc1ce_5b40_ba7a_e653),
            (0x427_e18b, 0x3a4, 0x2e57_f94d_9215_a91f),
            (0x427_df60, 0xb8, 0xa628_910c_affd_13c0),
            (0x427_de80, 0xc, 0x3a85_892c_49fd_8ac1),
        ];
        if !call_target_matches() {
            return Patched::Failed("internal eye call mismatch");
        }
        for (at, len, hash) in regions {
            if !within(size, at, len) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { matches_fnv64(base, size, at, len, hash) } {
                return Patched::Differs;
            }
        }
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, SITE, &CALL) } {
            return Patched::Differs;
        }
        BASE.store(base, Release);
        // SAFETY: verified direct 5-byte call in idle mapped image.
        match unsafe { victory_loader::call_site(base + SITE, &CALL, push as *const () as usize) } {
            Ok(()) => Patched::Done,
            Err(error) => {
                BASE.store(0, Release);
                tracing::warn!(%error, "first person suite: eye push hook failed");
                Patched::Failed("could not hook eye binding push")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 6. Two-wheeler shoulder look lift (`look_lift`)
// ---------------------------------------------------------------------------

mod look_lift {
    use std::f32::consts::PI;
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use super::{Patched, call_rel32_target, title_mem};
    use crate::patch_util::{holds, matches_fnv64, within};

    pub(super) const SITE: usize = 0x425_3a7c;
    const CALL: [u8; 5] = [0xe8, 0xcf, 0x02, 0x00, 0x00];
    const CURVES: usize = 0x425_3d50;
    type Curves = unsafe extern "system" fn(usize, usize, f32);

    const MODIFIER_CURVES: usize = 0x10;
    const MODIFIER_DESCRIPTOR: usize = 0xd8;
    const CURVE_Z: usize = 0x20;
    const KEYS: usize = 0x14;
    const SEGMENTS: usize = 0x18;
    const SEGMENT: usize = 0x60;
    const SEGMENT_KEY: usize = 0x8;
    const MOST_KEYS: usize = 16;

    const CAMERA: usize = 0x65b_5f10;
    const OFFSET: usize = 0xa90;
    const ENTRY_NAME: usize = 0x38;
    const TWO_WHEELER: u32 = 0xfb37_0880;

    const PLAYER: usize = 0xab5_6e38;
    const ID: usize = 0x9c;
    const RECORD: usize = 0x4dd_7540;
    const RECORD_FLAGS: usize = 0x10;
    const SEATED: u64 = 0x20;
    const RECORD_VEHICLE: usize = 0x898;
    const ARCHETYPE: usize = 0x20;
    const MODEL_INDEX: usize = 0x5c;
    const MODEL: usize = 0x4e9_29d0;
    const MODEL_KEY: usize = 0x60;
    type Record = unsafe extern "system" fn(u32) -> usize;

    /// Retail scooter model key (reduced shoulder-clearance lift).
    pub(super) const SCOOTER_KEY: u64 = 0x5cc6_2112_f58b_4e42;

    /// Retail bicycle / light-frame model keys (high-angle, low-height lift).
    pub(super) const BICYCLE_KEYS: [u64; 10] = [
        0x3cbd_42c5_0f14_6e14,
        0x80e3_e11f_e143_afd4,
        0xb8a9_409b_d69c_586c,
        0xc688_6898_e7aa_e4af,
        0x8ea8_fc10_3c51_3f9a,
        0x70d5_4e4d_4361_6bcb,
        0xc90b_5928_e300_da7f,
        0x4750_05fa_8339_4e3e,
        0x51fe_2129_8ab0_8763,
        0x7f65_8022_2551_992e,
    ];

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) struct Lift {
        pub(super) start: f32,
        pub(super) full: f32,
        pub(super) height: f32,
    }

    const fn degrees(d: f32) -> f32 {
        d * PI / 180.0
    }

    pub(super) const MOTORBIKE: Lift = Lift {
        start: degrees(10.0),
        full: degrees(75.0),
        height: 0.48,
    };
    pub(super) const SCOOTER: Lift = Lift {
        start: degrees(20.0),
        full: degrees(70.0),
        height: 0.30,
    };
    pub(super) const BICYCLE: Lift = Lift {
        start: degrees(65.0),
        full: degrees(120.0),
        height: 0.18,
    };

    pub(super) fn lift_of(key: u64) -> Lift {
        if key == SCOOTER_KEY {
            SCOOTER
        } else if BICYCLE_KEYS.contains(&key) {
            BICYCLE
        } else {
            MOTORBIKE
        }
    }

    static BASE: AtomicUsize = AtomicUsize::new(0);
    static DESCRIPTOR: AtomicUsize = AtomicUsize::new(0);
    static LOGGED: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) struct Rise {
        pub(super) start: f32,
        pub(super) full: f32,
        pub(super) height: f32,
    }

    impl Rise {
        pub(super) fn of(keys: &[(f32, f32)]) -> Option<Self> {
            let mut side: Vec<(f32, f32)> = keys
                .iter()
                .copied()
                .filter(|&(x, y)| x >= 0.0 && x.is_finite() && y.is_finite())
                .collect();
            side.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (&(_, low), &(_, high)) = (side.first()?, side.last()?);
            if high - low < 0.01 || side.windows(2).any(|w| w[1].1 < w[0].1) {
                return None;
            }
            let start = side.iter().rev().find(|&&(_, y)| y <= low)?.0;
            let full = side.iter().find(|&&(_, y)| y >= high)?.0;
            (start < full && full < PI).then_some(Self {
                start,
                full,
                height: high - low,
            })
        }

        pub(super) fn heading(&self, lift: &Lift, heading: f32) -> f32 {
            if !heading.is_finite() {
                return heading;
            }
            let at = heading.abs().min(PI);
            let moved = if at <= lift.start {
                at * self.start / lift.start
            } else if at <= lift.full {
                self.start
                    + (at - lift.start) * (self.full - self.start) / (lift.full - lift.start)
            } else {
                self.full + (at - lift.full) * (PI - self.full) / (PI - lift.full)
            };
            moved.copysign(heading)
        }

        pub(super) fn scale(&self, lift: &Lift) -> f32 {
            lift.height / self.height
        }
    }

    fn keys(curve: usize, read: impl Fn(usize) -> Option<u64>) -> Option<Vec<(f32, f32)>> {
        let count = read(curve.checked_add(KEYS)?)? as u32 as usize;
        let segments = read(curve.checked_add(SEGMENTS)?)? as usize;
        if count == 0 || count > MOST_KEYS || segments == 0 {
            return None;
        }
        (0..count)
            .map(|i| {
                let seg_off = i.checked_mul(SEGMENT)?.checked_add(SEGMENT_KEY)?;
                let key = read(segments.checked_add(seg_off)?)? as usize;
                let both = read(key)?;
                Some((
                    f32::from_bits(both as u32),
                    f32::from_bits((both >> 32) as u32),
                ))
            })
            .collect()
    }

    fn ridden(
        base: usize,
        read: impl Fn(usize) -> Option<u64>,
        record: impl Fn(u32) -> usize,
        model: impl Fn(u32) -> usize,
    ) -> Option<u64> {
        let player = read(base.checked_add(PLAYER)?)? as usize;
        if player == 0 {
            return None;
        }
        let held = record(read(player.checked_add(ID)?)? as u32);
        if held == 0 || read(held.checked_add(RECORD_FLAGS)?)? & SEATED == 0 {
            return None;
        }
        let vehicle = read(held.checked_add(RECORD_VEHICLE)?)? as usize;
        if vehicle == 0 {
            return None;
        }
        let archetype = read(vehicle.checked_add(ARCHETYPE)?)? as usize;
        if archetype == 0 {
            return None;
        }
        let at = model(read(archetype.checked_add(MODEL_INDEX)?)? as u32);
        if at == 0 {
            return None;
        }
        read(at.checked_add(MODEL_KEY)?).filter(|&key| key != 0)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn note(
        binding: usize,
        descriptor: usize,
        entry: usize,
        base: usize,
        read: impl Fn(usize) -> Option<u64>,
    ) {
        let two_wheeler = entry
            .checked_add(ENTRY_NAME)
            .and_then(&read)
            .is_some_and(|name| name as u32 == TWO_WHEELER);
        if !two_wheeler {
            return;
        }
        let camera = binding.checked_sub(OFFSET).and_then(&read) == Some((base + CAMERA) as u64);
        if camera {
            DESCRIPTOR.store(descriptor, Relaxed);
        }
    }

    /// Hot-path variant for `eye::push`: filters on the live `entry` name first
    /// via a direct read and only performs the guarded negative-offset probe on
    /// `binding - OFFSET` when `entry` actually names `TWO_WHEELER`.
    ///
    /// # Safety
    /// `entry` must be a live title entry pointer (or null/unmapped sentinel < 0x10000).
    pub(super) unsafe fn note_live(binding: usize, descriptor: usize, entry: usize, base: usize) {
        let two_wheeler = entry
            .checked_add(ENTRY_NAME)
            // SAFETY: `entry` is a live title entry object passed into `PUSH`.
            .and_then(|a| unsafe { title_mem::read_live::<u32>(a) })
            .is_some_and(|name| name == TWO_WHEELER);
        if !two_wheeler {
            return;
        }
        if binding.checked_sub(OFFSET).and_then(title_mem::read_u64) == Some((base + CAMERA) as u64)
        {
            DESCRIPTOR.store(descriptor, Relaxed);
        }
    }

    unsafe extern "system" fn curves(at: usize, out: usize, heading: f32) {
        let base = BASE.load(Acquire);
        if base == 0 {
            return;
        }
        // SAFETY: verified title `CURVES` function matching signature `Curves`.
        let title = unsafe { std::mem::transmute::<usize, Curves>(base + CURVES) };
        let ours = DESCRIPTOR.load(Relaxed);
        let desc_matches = ours != 0
            && at
                .checked_sub(MODIFIER_CURVES)
                .and_then(|m| m.checked_add(MODIFIER_DESCRIPTOR))
                .and_then(title_mem::read_u64)
                == Some(ours as u64);
        let rise = if desc_matches {
            at.checked_add(CURVE_Z)
                .and_then(title_mem::read_u64)
                .and_then(|curve| keys(curve as usize, title_mem::read_u64))
                .and_then(|k| Rise::of(&k))
        } else {
            None
        };
        let Some(rise) = rise else {
            // SAFETY: original title call with original arguments.
            unsafe { title(at, out, heading) };
            return;
        };
        // SAFETY: verified pure read lookup functions in the mapped title image.
        let (record, model) = unsafe {
            (
                std::mem::transmute::<usize, Record>(base + RECORD),
                std::mem::transmute::<usize, Record>(base + MODEL),
            )
        };
        let key = ridden(
            base,
            title_mem::read_u64,
            |id| {
                // SAFETY: verified title entity-record lookup.
                unsafe { record(id) }
            },
            |idx| {
                // SAFETY: verified title model-record lookup.
                unsafe { model(idx) }
            },
        )
        .unwrap_or(0);
        let lift = lift_of(key);
        if LOGGED.swap(key, Relaxed) != key {
            tracing::info!(
                model = format_args!("{key:#018x}"),
                start = rise.start.to_degrees(),
                full = rise.full.to_degrees(),
                height = rise.height,
                "first person suite: two-wheeler eye lift remapped to {:.0}..{:.0} deg, {} m",
                lift.start.to_degrees(),
                lift.full.to_degrees(),
                lift.height
            );
        }
        // SAFETY: original title curve evaluator called with remapped heading.
        unsafe { title(at, out, rise.heading(&lift, heading)) };
        if out != 0 {
            let scale = rise.scale(&lift);
            // SAFETY: `out` is the caller's stack vector just written by `title`.
            let mut vec = unsafe { std::ptr::read_unaligned(out as *const [f32; 4]) };
            for v in &mut vec {
                *v *= scale;
            }
            // SAFETY: writing scaled result back to `out`.
            unsafe { std::ptr::write_unaligned(out as *mut [f32; 4], vec) };
        }
    }

    pub(super) fn call_target_matches() -> bool {
        call_rel32_target(SITE, &CALL) == Some(CURVES)
    }

    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    /// Call only after `eye::apply` succeeded.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        let regions = [
            (0x425_3a50usize, 0x31usize, 0x7f5d_b156_246d_f7ebu64),
            (CURVES, 0x90, 0x9dda_aa32_c8df_3359),
            (0x425_3d1f, 0x15, 0x1e22_3343_94d5_c807),
            (0x519_d310, 0x65, 0x33d9_5937_49c0_ff3b),
            (0x519_d380, 0xa9, 0x2d64_6182_e22a_1e69),
            (0x519_d430, 0x45, 0x402c_a16a_3fd1_17af),
            (0x519_d480, 0xae, 0x0fd9_df14_d406_d16e),
            (0x9a_d530, 0x23, 0xf358_113b_d6f5_4185),
            (0x4e5_89b0, 0x21, 0x579b_6925_d59e_f423),
            (RECORD, 0x4b, 0x299e_5518_0c17_befd),
            (0xc5_1630, 0x4c, 0x84bf_daed_ed64_348a),
            (MODEL, 0x57, 0xdd09_0d0c_3054_bc66),
        ];
        if !call_target_matches() || !within(size, PLAYER, 8) {
            return Patched::Failed("internal look-lift anchor mismatch");
        }
        for (at, len, hash) in regions {
            if !within(size, at, len) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { matches_fnv64(base, size, at, len, hash) } {
                return Patched::Differs;
            }
        }
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, SITE, &CALL) } {
            return Patched::Differs;
        }
        BASE.store(base, Release);
        // SAFETY: verified direct 5-byte call in idle mapped image.
        match unsafe { victory_loader::call_site(base + SITE, &CALL, curves as *const () as usize) }
        {
            Ok(()) => Patched::Done,
            Err(error) => {
                BASE.store(0, Release);
                tracing::warn!(%error, "first person suite: look lift call hook failed");
                Patched::Failed("could not hook two-wheeler curve call")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 7. Radio-dancing third-person body animation (`body`)
// ---------------------------------------------------------------------------

mod body {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use super::{Patched, call_rel32_target, eye};
    use crate::patch_util::{holds, matches_fnv64, within};

    pub(super) const SITE: usize = 0x31c_8390;
    const CALL: [u8; 5] = [0xe8, 0x3b, 0x61, 0xca, 0x01];
    const TEST: usize = 0x4e6_e4d0;
    type Test = unsafe extern "system" fn(u32, u32) -> u8;

    const FIRST_PERSON_BIT: u32 = 0x20;

    static BASE: AtomicUsize = AtomicUsize::new(0);
    const LOGGED: u64 = 4;
    static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

    pub(super) fn tested(word: u32, no_offset: bool) -> u32 {
        if no_offset {
            word & !FIRST_PERSON_BIT
        } else {
            word
        }
    }

    unsafe extern "system" fn taken(word: u32, mask: u32) -> u8 {
        let base = BASE.load(Acquire);
        if base == 0 {
            return 0;
        }
        // SAFETY: verified title clip-condition test matching signature `Test`.
        let test = unsafe { std::mem::transmute::<usize, Test>(base + TEST) };
        let no_offset = word & mask & FIRST_PERSON_BIT != 0 && eye::no_offset_context();
        // SAFETY: pure two-integer title test.
        let kept = unsafe { test(tested(word, no_offset), mask) };
        if kept == 0
            // SAFETY: same pure title test with original word for diagnostic logging.
            && unsafe { test(word, mask) } != 0
            && LEFT_OUT.fetch_add(1, Relaxed) < LOGGED
        {
            tracing::info!(
                mask = format_args!("{mask:#x}"),
                "first person suite: skipped first-person idle clip reference during dance"
            );
        }
        kept
    }

    pub(super) fn call_target_matches() -> bool {
        call_rel32_target(SITE, &CALL) == Some(TEST)
    }

    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    /// Call only after `eye::apply` succeeded.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        let regions = [
            (0x31c_81a1usize, 0x46usize, 0x3e12_33c5_a783_0165u64),
            (0x675_6318, 0x4, 0x62c1_0b1b_2d5f_aa36),
            (0x31c_8368, 0x80, 0xe424_d1da_8da9_4ec1),
            (TEST, 0xf, 0x55ea_3f0f_8e2a_ead1),
        ];
        if !call_target_matches() {
            return Patched::Failed("internal body call mismatch");
        }
        for (at, len, hash) in regions {
            if !within(size, at, len) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { matches_fnv64(base, size, at, len, hash) } {
                return Patched::Differs;
            }
        }
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, SITE, &CALL) } {
            return Patched::Differs;
        }
        BASE.store(base, Release);
        // SAFETY: verified direct 5-byte call in idle mapped image.
        match unsafe { victory_loader::call_site(base + SITE, &CALL, taken as *const () as usize) }
        {
            Ok(()) => Patched::Done,
            Err(error) => {
                BASE.store(0, Release);
                tracing::warn!(%error, "first person suite: body clip test hook failed");
                Patched::Failed("could not hook clip-reference condition test")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 8. Gas can pour/throw fix (`gas_can`)
// ---------------------------------------------------------------------------

mod gas_can {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

    use super::{Patched, call_rel32_target, restore_site, title_mem};
    use crate::patch_util::{holds, matches_fnv64, within};

    pub(super) const SITE: usize = 0xbc_1ed0;
    const HEAD: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54];
    type Check = unsafe extern "system" fn(usize, u32) -> u8;

    const HELD: usize = 0x202_6c30;
    const HELD_HEAD: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30];
    type Held = unsafe extern "system" fn(usize) -> u8;

    const SELECTED: usize = 0x213_c790;
    type Selected = unsafe extern "system" fn(usize) -> u32;

    const VIEW: usize = 0x527_f5c0;
    type View = unsafe extern "system" fn(usize, u8, u8, u8) -> u8;
    const VIEW_CALLS: [(usize, [u8; 5]); 2] = [
        (0x38c_4b60, [0xe8, 0x5b, 0xaa, 0x9b, 0x01]),
        (0x38c_4f0b, [0xe8, 0xb0, 0xa6, 0x9b, 0x01]),
    ];

    const FLAGS: [(usize, usize, [u8; 5]); 2] = [
        (0xa6_b9d0, 0xa6_b984, [0xe8, 0x47, 0x00, 0x00, 0x00]),
        (0xa6_bbc0, 0xa6_b992, [0xe8, 0x29, 0x02, 0x00, 0x00]),
    ];
    type Flag = unsafe extern "system" fn(usize) -> u8;

    const FIRST_PERSON: usize = 0x110_a0a0;
    const END_CALL: (usize, [u8; 5]) = (0x58d_20ec, [0xe8, 0xaf, 0x7f, 0x83, 0xfb]);
    type FirstPerson = unsafe extern "system" fn(usize) -> u8;

    pub(super) const GAS_CAN: u32 = 0xa2fb_1cae;

    static BASE: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
    static HELD_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
    static TOLD: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn aims(selected: u32, title: impl FnOnce() -> bool) -> bool {
        selected != GAS_CAN && title()
    }

    fn answer(ped: usize, title: impl FnOnce() -> bool) -> u8 {
        let base = BASE.load(Acquire);
        if base == 0 || ped == 0 {
            return u8::from(title());
        }
        // SAFETY: verified title selected-weapon lookup for the live `ped` passed by caller.
        let selected = unsafe { std::mem::transmute::<usize, Selected>(base + SELECTED)(ped) };
        if selected == GAS_CAN && TOLD.fetch_add(1, Relaxed) == 0 {
            tracing::info!("first person suite: gas can held on foot as in third person");
        }
        u8::from(aims(selected, title))
    }

    unsafe extern "system" fn aims_in_first_person(ped: usize, flag: u32) -> u8 {
        let original = ORIGINAL.load(Acquire);
        if original == 0 {
            return 0;
        }
        answer(ped, || {
            // SAFETY: relocated original check function with original arguments.
            let res = unsafe { std::mem::transmute::<usize, Check>(original)(ped, flag) };
            res & 1 != 0
        })
    }

    unsafe extern "system" fn keeps_aiming(ped: usize) -> u8 {
        let original = HELD_ORIGINAL.load(Acquire);
        if original == 0 {
            return 0;
        }
        answer(ped, || {
            // SAFETY: relocated original held-check function with original argument.
            unsafe { std::mem::transmute::<usize, Held>(original)(ped) != 0 }
        })
    }

    unsafe extern "system" fn first_person_in_gun_state(
        ped: usize,
        a: u8,
        b: u8,
        c: u8,
    ) -> u8 {
        let base = BASE.load(Acquire);
        if base == 0 {
            return 0;
        }
        answer(ped, || {
            // SAFETY: verified title view-query function with original arguments.
            unsafe { std::mem::transmute::<usize, View>(base + VIEW)(ped, a, b, c) != 0 }
        })
    }

    unsafe fn flag_held(index: usize, info: usize) -> u8 {
        let base = BASE.load(Acquire);
        if base == 0 {
            return 0;
        }
        let call_orig = || {
            // SAFETY: verified title flag helper with original `info` argument.
            unsafe { std::mem::transmute::<usize, Flag>(base + FLAGS[index].0)(info) != 0 }
        };
        // SAFETY: `info` is a live title struct pointer passed straight into `FLAGS[index].0(info)`.
        let Some(raw_ped) = info
            .checked_add(8)
            .and_then(|a| unsafe { title_mem::read_live::<usize>(a) })
        else {
            return u8::from(call_orig());
        };
        let ped = raw_ped & !0xf;
        answer(ped, call_orig)
    }

    unsafe extern "system" fn aim_held(info: usize) -> u8 {
        // SAFETY: title call from `+0xa6_b984`.
        unsafe { flag_held(0, info) }
    }

    unsafe extern "system" fn fire_held(info: usize) -> u8 {
        // SAFETY: title call from `+0xa6_b992`.
        unsafe { flag_held(1, info) }
    }

    unsafe extern "system" fn first_person_keeps_aim(ped: usize) -> u8 {
        let base = BASE.load(Acquire);
        if base == 0 {
            return 0;
        }
        answer(ped, || {
            // SAFETY: verified title first-person check with original `ped` argument.
            unsafe { std::mem::transmute::<usize, FirstPerson>(base + FIRST_PERSON)(ped) != 0 }
        })
    }

    pub(super) fn call_targets_match() -> bool {
        VIEW_CALLS
            .iter()
            .all(|&(at, call)| call_rel32_target(at, &call) == Some(VIEW))
            && FLAGS
                .iter()
                .all(|&(target, at, call)| call_rel32_target(at, &call) == Some(target))
            && call_rel32_target(END_CALL.0, &END_CALL.1) == Some(FIRST_PERSON)
    }

    /// Installs all 7 gas-can hooks atomically, rolling back every placed site if any fails.
    ///
    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        let regions = [
            (SITE, 0x139usize, 0x0b9b_a587_717b_6778u64),
            (HELD, 0x85, 0x85dc_9b90_7e14_6154),
            (SELECTED, 0x35, 0xc318_8db4_eb9b_b9ad),
        ];
        if !call_targets_match() {
            return Patched::Failed("internal gas-can call mismatch");
        }
        for (at, len, hash) in regions {
            if !within(size, at, len) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { matches_fnv64(base, size, at, len, hash) } {
                return Patched::Differs;
            }
        }
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        let heads_ok = unsafe { holds(base, size, SITE, &HEAD) && holds(base, size, HELD, &HELD_HEAD) };
        if !heads_ok {
            return Patched::Differs;
        }
        let call_sites: [(usize, &'static [u8; 5], usize); 5] = [
            (
                VIEW_CALLS[0].0,
                &VIEW_CALLS[0].1,
                first_person_in_gun_state as *const () as usize,
            ),
            (
                VIEW_CALLS[1].0,
                &VIEW_CALLS[1].1,
                first_person_in_gun_state as *const () as usize,
            ),
            (FLAGS[0].1, &FLAGS[0].2, aim_held as *const () as usize),
            (FLAGS[1].1, &FLAGS[1].2, fire_held as *const () as usize),
            (
                END_CALL.0,
                &END_CALL.1,
                first_person_keeps_aim as *const () as usize,
            ),
        ];
        for &(at, call, _) in &call_sites {
            if !within(size, at, call.len()) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { holds(base, size, at, call) } {
                return Patched::Differs;
            }
        }

        BASE.store(base, Release);
        let mut placed: Vec<(usize, &'static [u8])> = Vec::with_capacity(7);
        let rollback = |placed: Vec<(usize, &'static [u8])>| {
            for (addr, old) in placed.into_iter().rev() {
                // SAFETY: reverting sites we just patched on idle code.
                unsafe { restore_site(addr, old) };
            }
            ORIGINAL.store(0, Release);
            HELD_ORIGINAL.store(0, Release);
            BASE.store(0, Release);
        };

        let detours: [(usize, &'static [u8], usize, &AtomicUsize); 2] = [
            (
                SITE,
                &HEAD,
                aims_in_first_person as *const () as usize,
                &ORIGINAL,
            ),
            (
                HELD,
                &HELD_HEAD,
                keeps_aiming as *const () as usize,
                &HELD_ORIGINAL,
            ),
        ];
        for (at, head, hook, original) in detours {
            // SAFETY: verified position-independent prologues in idle mapped image.
            if let Err(error) = unsafe { victory_loader::detour(base + at, head, &[], hook, original) }
            {
                tracing::warn!(%error, at = format_args!("{at:#x}"), "first person suite: gas can detour failed (rolling back)");
                rollback(placed);
                return Patched::Failed("could not detour gas can check");
            }
            placed.push((base + at, head));
        }

        for &(at, call, hook) in &call_sites {
            // SAFETY: verified direct 5-byte calls in idle mapped image.
            if let Err(error) = unsafe { victory_loader::call_site(base + at, call, hook) } {
                tracing::warn!(%error, at = format_args!("{at:#x}"), "first person suite: gas can call hook failed (rolling back)");
                rollback(placed);
                return Patched::Failed("could not hook gas can call site");
            }
            placed.push((base + at, &call[..]));
        }
        Patched::Done
    }
}

// ---------------------------------------------------------------------------
// 9. Phone put-away ease-out (`phone_blend`)
// ---------------------------------------------------------------------------

mod phone_blend {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::{Patched, call_rel32_target, title_mem};
    use crate::patch_util::{holds, matches_fnv64, within};

    pub(super) const SITE: usize = 0xc7_0a5f;
    const CALL: [u8; 5] = [0xe8, 0x1c, 0x00, 0x00, 0x00];
    const BUILD: usize = 0xc7_0a80;
    type Build = unsafe extern "system" fn(usize, usize) -> usize;

    const PAIR: usize = 0x65b_6a90;
    const PAIR_DEF: usize = 0x664_15e0;
    const TIMED_DEF: usize = 0x664_1680;
    const PHONE: u32 = 0x0d02_c77e;

    const DEF: usize = 0x8;
    const NAME: usize = 0x8;
    const WAY_IN: usize = 0x50;
    const WAY_OUT: usize = 0x58;
    const ON: usize = 0x34;
    const OFF: usize = 0x38;

    static TITLE_BUILD: AtomicUsize = AtomicUsize::new(0);
    static BASE: AtomicUsize = AtomicUsize::new(0);
    static PATCHED: AtomicBool = AtomicBool::new(false);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Timed {
        pub(super) on: u32,
        pub(super) off: u32,
        pub(super) curve: u32,
    }

    impl Timed {
        pub(super) fn from_bytes(bytes: [u8; 12]) -> Self {
            let word = |i: usize| {
                u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
            };
            Self {
                on: word(0),
                off: word(4),
                curve: word(8),
            }
        }
    }

    pub(super) fn way_back(way_in: Timed, way_out: Timed) -> Option<[u32; 2]> {
        (way_out.on == 0 && way_out.off == 0 && way_in.on > 0)
            .then_some([way_in.on, way_in.curve])
    }

    /// Inspects a freshly constructed `PAIR` node using direct live reads (zero
    /// kernel syscalls on the 99.99% of non-phone `PAIR` nodes), only writing to
    /// `way_out + OFF` once when the phone pair definition is matched.
    ///
    /// # Safety
    /// `node` must be the live `PAIR` node just constructed by `TITLE_BUILD`.
    unsafe fn ease(base: usize, node: usize) -> Option<u32> {
        // SAFETY: `node` is the live constructed `PAIR` node; subsequent pointers are its fields.
        if unsafe { title_mem::read_live::<usize>(node) }? != base + PAIR {
            return None;
        }
        let def = unsafe { title_mem::read_live::<usize>(node.checked_add(DEF)?) }?;
        if unsafe { title_mem::read_live::<usize>(def) }? != base + PAIR_DEF
            || unsafe { title_mem::read_live::<u32>(def.checked_add(NAME)?) }? != PHONE
        {
            return None;
        }
        let way_in = unsafe { title_mem::read_live::<usize>(def.checked_add(WAY_IN)?) }?;
        let way_out = unsafe { title_mem::read_live::<usize>(def.checked_add(WAY_OUT)?) }?;
        if unsafe { title_mem::read_live::<usize>(way_in) }? != base + TIMED_DEF
            || unsafe { title_mem::read_live::<usize>(way_out) }? != base + TIMED_DEF
        {
            return None;
        }
        let [time, curve] = way_back(
            Timed::from_bytes(unsafe { title_mem::read_live::<[u8; 12]>(way_in.checked_add(ON)?) }?),
            Timed::from_bytes(unsafe { title_mem::read_live::<[u8; 12]>(way_out.checked_add(ON)?) }?),
        )?;
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&time.to_le_bytes());
        bytes[4..].copy_from_slice(&curve.to_le_bytes());
        title_mem::write_bytes(way_out.checked_add(OFF)?, &bytes).then_some(time)
    }

    unsafe extern "system" fn built(node: usize, from: usize) -> usize {
        let build = TITLE_BUILD.load(Acquire);
        if build == 0 {
            return node;
        }
        // SAFETY: verified title pair-node constructor with original arguments.
        let made = unsafe { std::mem::transmute::<usize, Build>(build)(node, from) };
        if PATCHED.load(Relaxed) {
            return made;
        }
        let base = BASE.load(Acquire);
        // SAFETY: `node` is the live object constructed by `TITLE_BUILD` above.
        if base != 0
            && let Some(time) = unsafe { ease(base, node) }
        {
            PATCHED.store(true, Release);
            tracing::info!(
                ms = time,
                "first person suite: phone put-away eases back over {time} ms"
            );
        }
        made
    }

    pub(super) fn call_target_matches() -> bool {
        call_rel32_target(SITE, &CALL) == Some(BUILD)
    }

    /// # Safety
    /// `base..base + size` must be the idle mapped retail `1.0.2.1` image.
    pub(super) unsafe fn apply(base: usize, size: usize) -> Patched {
        let regions = [
            (0xc7_0a39usize, 0x35usize, 0x92d3_0b26_fcb5_0ddcu64),
            (BUILD, 0x2c, 0x9950_b508_128f_f47b),
            (0xc7_0ac7, 0x5e, 0xd39c_f26d_791b_6322),
            (0x521_0c70, 0x89, 0xf347_b7c3_db38_370b),
            (0x521_1490, 0x36, 0x5036_c3a2_143f_e525),
        ];
        if !call_target_matches() {
            return Patched::Failed("internal phone-blend call mismatch");
        }
        for (at, len, hash) in regions {
            if !within(size, at, len) {
                return Patched::Failed("outside the image");
            }
            // SAFETY: bounds checked above against caller's mapped image.
            if !unsafe { matches_fnv64(base, size, at, len, hash) } {
                return Patched::Differs;
            }
        }
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, SITE, &CALL) } {
            return Patched::Differs;
        }
        BASE.store(base, Release);
        TITLE_BUILD.store(base + BUILD, Release);
        // SAFETY: verified direct 5-byte call in idle mapped image.
        match unsafe { victory_loader::call_site(base + SITE, &CALL, built as *const () as usize) }
        {
            Ok(()) => Patched::Done,
            Err(error) => {
                BASE.store(0, Release);
                TITLE_BUILD.store(0, Release);
                tracing::warn!(%error, "first person suite: phone blend hook failed");
                Patched::Failed("could not hook phone blend constructor call")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// `true` once the native View-button first-person suite is installed.
static SUITE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Returns `true` if the native first-person View-button suite was installed.
pub(crate) fn active() -> bool {
    SUITE_ACTIVE.load(Acquire)
}

/// Installs the native First-Person suite on the verified retail `1.0.2.1` image.
///
/// Controlled by `VICTORY_FIRST_PERSON_SUITE` (default ON; set `0` to disable).
/// Fails closed on any byte/hash mismatch and rolls back partial multi-site patches on error.
///
/// # Safety
/// `base..base + size` must be the mapped title image for `hash`, stay mapped for the
/// process lifetime, and no title thread may be executing yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !env_enabled_by_default("VICTORY_FIRST_PERSON_SUITE") {
        tracing::info!("first person suite: disabled by VICTORY_FIRST_PERSON_SUITE=0");
        return;
    }
    if base == 0 || !is_retail_1021(hash) {
        tracing::debug!("first person suite: unavailable for this build");
        return;
    }

    // 1. Core View-button 4th-step toggle (required foundation for camera menu, fade & pool).
    // SAFETY: forwarded from caller.
    let view = unsafe { hook_toggle(base, size) };
    if !report(
        "View button cycles into first person as its fourth step",
        TOGGLE_CALL_AT,
        view,
        "View-button fourth step not patched",
    ) {
        return;
    }
    SUITE_ACTIVE.store(true, Release);

    // 2. Black-fade suppression + Pool cue aiming (pool relies on camera_fade's manager check).
    // SAFETY: forwarded from caller.
    let quiet = unsafe { camera_fade::apply(base, size) };
    if report(
        "no fade where a sub-camera comes up in first person (e.g. phone)",
        camera_fade::SITE,
        quiet,
        "sub-cameras coming up in first person still fade to black",
    ) {
        // SAFETY: forwarded from caller; `camera_fade` verified the camera manager getter.
        let aim = unsafe { pool::apply(base, size) };
        report(
            "cue-aligned camera while aiming at pool",
            pool::SITE,
            aim,
            "aiming at pool keeps the first-person camera",
        );
    }

    // 3. Eye offset preservation + Two-wheeler look lift + Radio-dancing body animation.
    // SAFETY: forwarded from caller.
    let eye_ok = unsafe { eye::apply(base, size) };
    if report(
        "eye offset kept in front of the head during radio dancing",
        eye::SITE,
        eye_ok,
        "radio dancing puts the eye inside the neck and leaves the body still",
    ) {
        // SAFETY: forwarded from caller; `eye` push hook is active.
        let lift = unsafe { look_lift::apply(base, size) };
        report(
            "two-wheeler eye lift tailored to clear the rider's shoulder",
            look_lift::SITE,
            lift,
            "two-wheeler eye lift left at stock amplitude",
        );
        // SAFETY: forwarded from caller; `eye` dance-context tracker is active.
        let dance = unsafe { body::apply(base, size) };
        report(
            "body dances at a radio as in third person",
            body::SITE,
            dance,
            "radio dancing leaves the body in first-person idle",
        );
    }

    // 4. Gas can pour/throw fix (all 7 sites atomic with rollback).
    // SAFETY: forwarded from caller.
    let can = unsafe { gas_can::apply(base, size) };
    report(
        "gas can pours with RB and throws with RT in first person",
        gas_can::SITE,
        can,
        "gas can stays locked in throw-only state in first person",
    );

    // 5. Phone put-away ease-out.
    // SAFETY: forwarded from caller.
    let eased = unsafe { phone_blend::apply(base, size) };
    report(
        "phone put-away eases view FOV and pitch back smoothly",
        phone_blend::SITE,
        eased,
        "phone put-away snaps view back in one frame",
    );

    // 6. Camera menu "1 / 2 / 3 / 4" (both sites atomic with rollback).
    // SAFETY: forwarded from caller; View toggle hook is active so CAMERA leaves first person.
    let menu = unsafe { hook_camera_menu(base, size) };
    report(
        "camera menu lists first person as camera 4 and keeps CAMERA usable",
        LIST_TEST_AT,
        menu,
        "camera menu left unchanged (CAMERA stays greyed out in first person)",
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::f32::consts::PI;

    use super::*;

    fn base_seen(state: i32) -> Seen {
        Seen {
            state,
            distance: 2,
            fourth: false,
            forced: false,
            phone: false,
            latched: false,
            held: false,
            refused: false,
        }
    }

    #[test]
    fn emitted_stubs_match_expected_x86_64_encodings() {
        // 1. `toggle_stub`: `mov r9, rsi; movabs rax, hook; jmp rax` (15 bytes).
        let hook = 0x0000_7ff7_1234_5678usize;
        let t = toggle_stub(hook);
        assert_eq!(t.len(), 15);
        assert_eq!(&t[0..3], &[0x49, 0x89, 0xf1]);
        assert_eq!(&t[3..5], &[0x48, 0xb8]);
        assert_eq!(u64::from_le_bytes(t[5..13].try_into().unwrap()), hook as u64);
        assert_eq!(&t[13..15], &[0xff, 0xe0]);

        // 2. `list_stub`: `test dword ptr [rsi+0x98], 0xfffffffd; ret` (11 bytes).
        let l = list_stub();
        assert_eq!(l.len(), 11);
        assert_eq!(&l[0..2], &[0xf7, 0x86]);
        assert_eq!(u32::from_le_bytes(l[2..6].try_into().unwrap()), STATE as u32);
        assert_eq!(
            u32::from_le_bytes(l[6..10].try_into().unwrap()),
            !(FIRST_PERSON as u32)
        );
        assert_eq!(l[10], 0xc3);

        // 3. `camera_fade::fade_stub`: 31 bytes, balanced `sub/add rsp, 0x38` (16-byte aligned).
        let f = camera_fade::fade_stub(hook);
        assert_eq!(f.len(), 31);
        assert_eq!(&f[0..4], &[0x48, 0x83, 0xec, 0x38]);
        assert_eq!(f[3] % 16, 8); // compensates 8-byte return address pushed by `call`
        assert_eq!(&f[4..9], &[0xc6, 0x44, 0x24, 0x20, 0x00]);
        assert_eq!(&f[9..14], &[0x48, 0x89, 0x74, 0x24, 0x28]);
        assert_eq!(&f[14..16], &[0x48, 0xb8]);
        assert_eq!(u64::from_le_bytes(f[16..24].try_into().unwrap()), hook as u64);
        assert_eq!(&f[24..26], &[0xff, 0xd0]);
        assert_eq!(&f[26..30], &[0x48, 0x83, 0xc4, 0x38]);
        assert_eq!(f[30], 0xc3);
    }

    #[test]
    fn all_retail_rel32_call_and_rip_displacements_decode_to_expected_targets() {
        assert_eq!(call_rel32_target(TOGGLE_CALL_AT, &TOGGLE_CALL_BYTES), Some(PRESSED));
        assert_eq!(call_rel32_target(GUARDS_CALL_AT, &GUARDS_CALL_BYTES), Some(HELD));
        let list_call: [u8; 5] = LIST_CALL_BYTES[LIST_CALL_AT..].try_into().unwrap();
        assert_eq!(call_rel32_target(LIST_CALL + LIST_CALL_AT, &list_call), Some(LIST));

        assert!(camera_fade::anchors_internally_consistent());
        assert!(pool::call_target_matches());
        assert!(eye::call_target_matches());
        assert!(look_lift::call_target_matches());
        assert!(body::call_target_matches());
        assert!(gas_can::call_targets_match());
        assert!(phone_blend::call_target_matches());
    }

    #[test]
    fn rel32_decoder_validates_opcode_bounds_and_signed_displacements() {
        // Non-CALL opcode rejected by `call_rel32_target`.
        assert_eq!(call_rel32_target(0x1000, &[0xE9, 0, 0, 0, 0]), None);
        // Forward and backward signed 32-bit displacements.
        let fwd = [0xE8, 0x10, 0x00, 0x00, 0x00];
        assert_eq!(call_rel32_target(0x1000, &fwd), Some(0x1015));
        let back_disp = (-0x20i32).to_le_bytes();
        let back = [0xE8, back_disp[0], back_disp[1], back_disp[2], back_disp[3]];
        assert_eq!(call_rel32_target(0x1000, &back), Some(0x0fe5));

        // Bounds checks on `decode_rel32_target`.
        assert_eq!(decode_rel32_target(0x1000, 0, 0, &[0; 6]), None);
        assert_eq!(decode_rel32_target(0x1000, 8, 2, &[0; 6]), None);
        assert_eq!(decode_rel32_target(0x1000, 5, 2, &[0; 6]), None);
        assert_eq!(decode_rel32_target(usize::MAX - 2, 5, 1, &[0; 5]), None);
    }

    #[test]
    fn view_step_enters_at_end_of_distances_leaves_from_fp_and_queries_flag_last() {
        // Enters first person when normal, not fourth, distance in 0..3, next >= 3.
        assert_eq!(step(base_seen(NORMAL), || false, || 3), Some(Step::Enter));
        assert_eq!(step(base_seen(NORMAL), || false, || 4), Some(Step::Enter));
        assert_eq!(step(base_seen(NORMAL), || false, || 2), None);
        assert_eq!(
            step(Seen { fourth: true, ..base_seen(NORMAL) }, || false, || 3),
            None
        );
        assert_eq!(
            step(Seen { distance: 3, ..base_seen(NORMAL) }, || false, || 3),
            None
        );

        // Leaves first person without calling `next`.
        assert_eq!(
            step(base_seen(FIRST_PERSON), || false, || panic!("next must not run in FP")),
            Some(Step::Leave)
        );
        assert_eq!(step(base_seen(1), || false, || 3), None);

        // Any guard blocks and short-circuits before reading `flag()`.
        for blocked in [
            Seen { phone: true, ..base_seen(NORMAL) },
            Seen { latched: true, ..base_seen(NORMAL) },
            Seen { held: true, ..base_seen(NORMAL) },
            Seen { forced: true, ..base_seen(NORMAL) },
        ] {
            assert_eq!(
                step(blocked, || panic!("flag must not run when earlier guard holds"), || 3),
                None
            );
        }
        assert_eq!(step(base_seen(FIRST_PERSON), || true, || 0), None);
    }

    #[test]
    fn camera_menu_appends_fourth_entry_and_lights_it_in_first_person() {
        assert_eq!(with_first_person(base_seen(NORMAL), 3, 1, || false), Some((4, 1)));
        assert_eq!(
            with_first_person(base_seen(FIRST_PERSON), 3, 0, || false),
            Some((4, 3))
        );
        // Empty or full lists stay untouched without reading `flag()`.
        assert_eq!(
            with_first_person(base_seen(NORMAL), 0, 0, || panic!("no flag on empty list")),
            None
        );
        assert_eq!(
            with_first_person(base_seen(FIRST_PERSON), 4, 0, || panic!("no flag on full list")),
            None
        );
        // Refused in normal state hides entry; in first person still lets user leave.
        assert_eq!(
            with_first_person(
                Seen { refused: true, ..base_seen(NORMAL) },
                3,
                1,
                || panic!("no flag when refused in normal")
            ),
            None
        );
        assert_eq!(
            with_first_person(Seen { refused: true, ..base_seen(FIRST_PERSON) }, 3, 1, || false),
            Some((4, 3))
        );
        // Held/forced/flag hold the list as-is.
        assert_eq!(with_first_person(base_seen(NORMAL), 3, 1, || true), None);
        assert_eq!(
            with_first_person(Seen { phone: true, ..base_seen(FIRST_PERSON) }, 3, 0, || false),
            None
        );
    }

    #[test]
    fn toggle_answer_prefers_title_toggle_and_deduplicates_unasked_logs() {
        // Title's own toggle returns true immediately without querying View or context.
        assert_eq!(
            answer(TOGGLE, |a| a == TOGGLE, || panic!("unused"), || false, |_| 0),
            (true, None)
        );
        // Non-toggle action never synthesizes from View.
        assert_eq!(
            answer(VIEW[0], |a| a == VIEW[1], || panic!("unused"), || false, |_| 0),
            (false, None)
        );
        // View triggers Enter on normal distance 2 -> 3.
        let (yes, asked) = answer(
            TOGGLE,
            |a| a == VIEW[0],
            || base_seen(NORMAL),
            || false,
            |_| 3,
        );
        assert!(yes);
        assert_eq!(asked, Some((VIEW[0], base_seen(NORMAL), Some(Step::Enter))));

        // Deduplication and cap at PROBED.
        let mut logged = Vec::new();
        for i in 0..12 {
            let s = Seen { distance: i, ..base_seen(NORMAL) };
            assert_eq!(first_time(&mut logged, (VIEW[0], s)), (i as usize) < PROBED);
            assert!(!first_time(&mut logged, (VIEW[0], s)));
        }
        assert_eq!(logged.len(), PROBED);
    }

    #[test]
    fn camera_fade_respects_held_threshold_and_u32_wraparound() {
        assert_eq!(camera_fade::since(None, false, 10), None);
        assert_eq!(camera_fade::since(None, true, 10), Some(10));
        assert_eq!(camera_fade::since(Some(10), true, 50), Some(10));
        assert_eq!(camera_fade::since(Some(10), false, 50), None);

        // Threshold check around HELD = 30.
        assert!(!camera_fade::left_out(0xaa, Some(0xaa), Some(100), 129));
        assert!(camera_fade::left_out(0xaa, Some(0xaa), Some(100), 130));
        assert!(!camera_fade::left_out(0xbb, Some(0xaa), Some(100), 150));
        assert!(!camera_fade::left_out(0xaa, None, Some(100), 150));
        assert!(!camera_fade::left_out(0xaa, Some(0xaa), None, 150));

        // Wraparound across u32::MAX -> 0.
        let start_near_max = u32::MAX - 10;
        assert!(!camera_fade::left_out(
            0xaa,
            Some(0xaa),
            Some(start_near_max),
            start_near_max.wrapping_add(camera_fade::HELD - 1)
        ));
        assert!(camera_fade::left_out(
            0xaa,
            Some(0xaa),
            Some(start_near_max),
            start_near_max.wrapping_add(camera_fade::HELD)
        ));
    }

    #[test]
    fn pool_aim_state_machine_switches_out_waits_for_latch_and_restores() {
        let mut aim = pool::Aim::Cut;
        // Latched during Cut -> moves to Waiting(ctx) without firing toggle yet.
        let latched_fp = Seen { latched: true, ..base_seen(FIRST_PERSON) };
        assert!(!pool::step_aim(&mut aim, 0x1000, false, || Some(true), || latched_fp));
        assert_eq!(aim, pool::Aim::Waiting(0x1000));

        // Unlatched -> fires toggle out and moves to Restore(ctx).
        assert!(pool::step_aim(
            &mut aim,
            0x1000,
            false,
            || Some(true),
            || base_seen(FIRST_PERSON)
        ));
        assert_eq!(aim, pool::Aim::Restore(0x1000));

        // Stays parked in Restore while still aiming in normal view.
        assert!(!pool::step_aim(
            &mut aim,
            0x1000,
            false,
            || Some(true),
            || base_seen(NORMAL)
        ));
        assert_eq!(aim, pool::Aim::Restore(0x1000));

        // Aim released -> fires toggle back into first person and returns to Idle.
        assert!(pool::step_aim(
            &mut aim,
            0x1000,
            false,
            || Some(false),
            || base_seen(NORMAL)
        ));
        assert_eq!(aim, pool::Aim::Idle);

        // Manual press or F7 pin cancels any pending Cut immediately.
        aim = pool::Aim::Cut;
        assert!(!pool::step_aim(
            &mut aim,
            0x1000,
            true,
            || panic!("manual must short-circuit"),
            || panic!("manual must short-circuit")
        ));
        assert_eq!(aim, pool::Aim::Idle);
    }

    #[test]
    fn eye_body_and_gas_can_filters_isolate_only_their_target_cases() {
        let base = 0x1_0000_0000usize;
        let cam_addr = 0x2000_0000usize;
        let rule_addr = 0x3000_0000usize;
        let def_addr = 0x4000_0000usize;
        let binding = cam_addr + 0xf20;
        let desc = rule_addr + 0x90;

        let mut mem: HashMap<usize, u64> = HashMap::new();
        mem.insert(cam_addr, (base + 0x65b_5f10) as u64);
        mem.insert(rule_addr, (base + 0x65b_b790) as u64);
        mem.insert(rule_addr + 0x48, def_addr as u64);
        mem.insert(rule_addr + 0x30, 0); // active state
        mem.insert(def_addr + 0x8, 0xc308_c4bc); // dance definition hash
        mem.insert(def_addr + 0xb8, 1); // no-offset flag set
        mem.insert(desc, (base + 0x664_1410) as u64);
        mem.insert(desc + 0x18, 0.0f32.to_bits() as u64);

        assert_eq!(
            eye::eye_push(binding, desc, base, |addr| mem.get(&addr).copied()),
            eye::EyePush::NoOffset(rule_addr)
        );
        assert!(eye::live(rule_addr, base, |addr| mem.get(&addr).copied()));

        // Non-zero eye value is still pushed.
        mem.insert(desc + 0x18, 0.05f32.to_bits() as u64);
        assert_eq!(
            eye::eye_push(binding, desc, base, |addr| mem.get(&addr).copied()),
            eye::EyePush::Offset
        );

        // Vehicle definition hash (non-dance) keeps zero offset.
        mem.insert(desc + 0x18, 0.0f32.to_bits() as u64);
        mem.insert(def_addr + 0x8, 0xb9e3_8cba);
        assert_eq!(
            eye::eye_push(binding, desc, base, |addr| mem.get(&addr).copied()),
            eye::EyePush::Offset
        );

        // Rule state leaving (1) ends live context.
        mem.insert(def_addr + 0x8, 0xc308_c4bc);
        mem.insert(rule_addr + 0x30, 1);
        assert!(!eye::live(rule_addr, base, |addr| mem.get(&addr).copied()));

        // Unrelated binding returns Other.
        assert_eq!(
            eye::eye_push(0x5000_0000, desc, base, |addr| mem.get(&addr).copied()),
            eye::EyePush::Other
        );

        // Body clip filter strips bit 0x20 only during zero-offset dance context.
        assert_eq!(body::tested(0x3f, false), 0x3f);
        assert_eq!(body::tested(0x3f, true), 0x1f);

        // Gas can filter blocks only GAS_CAN and short-circuits title check.
        assert!(!gas_can::aims(gas_can::GAS_CAN, || panic!("must short-circuit")));
        assert!(gas_can::aims(0x1234_5678, || true));
        assert!(!gas_can::aims(0x1234_5678, || false));
    }

    #[test]
    fn look_lift_remaps_headings_scales_heights_and_classifies_two_wheelers() {
        let keys = [(0.0, 0.0), (0.082, 0.0), (0.694, 0.476), (PI, 0.476)];
        let rise = look_lift::Rise::of(&keys).expect("valid monotonic rising curve");
        assert!((rise.start - 0.082).abs() < 1e-6);
        assert!((rise.full - 0.694).abs() < 1e-6);
        assert!((rise.height - 0.476).abs() < 1e-6);

        // Reject flat, non-monotonic, or empty curves.
        assert_eq!(look_lift::Rise::of(&[(0.0, 0.0), (1.0, 0.0)]), None);
        assert_eq!(look_lift::Rise::of(&[(0.0, 0.0), (0.5, 0.4), (1.0, 0.2)]), None);
        assert_eq!(look_lift::Rise::of(&[]), None);

        // Heading remap maps breakpoints exactly and preserves sign.
        let bike = look_lift::BICYCLE;
        assert!(rise.heading(&bike, 0.0).abs() < 1e-6);
        assert!((rise.heading(&bike, bike.start) - rise.start).abs() < 1e-5);
        assert!((rise.heading(&bike, -bike.start) + rise.start).abs() < 1e-5);
        assert!((rise.heading(&bike, bike.full) - rise.full).abs() < 1e-5);
        assert!((rise.heading(&bike, PI) - PI).abs() < 1e-5);
        assert!((rise.heading(&bike, -PI) + PI).abs() < 1e-5);
        assert!((rise.scale(&bike) - (bike.height / rise.height)).abs() < 1e-6);

        // Vehicle category lookup.
        assert_eq!(look_lift::lift_of(look_lift::SCOOTER_KEY), look_lift::SCOOTER);
        for key in look_lift::BICYCLE_KEYS {
            assert_eq!(look_lift::lift_of(key), look_lift::BICYCLE);
        }
        assert_eq!(look_lift::lift_of(0), look_lift::MOTORBIKE);
        assert_eq!(look_lift::lift_of(0xdead_beef_cafe_babe), look_lift::MOTORBIKE);
    }

    #[test]
    fn phone_blend_copies_way_in_only_when_way_out_is_zero() {
        let mut raw = [0u8; 12];
        raw[0..4].copy_from_slice(&800u32.to_le_bytes());
        raw[4..8].copy_from_slice(&0u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0x15u32.to_le_bytes());
        let way_in = phone_blend::Timed::from_bytes(raw);
        let zero_out = phone_blend::Timed { on: 0, off: 0, curve: 0 };
        assert_eq!(phone_blend::way_back(way_in, zero_out), Some([800, 0x15]));
        // Already patched or non-zero way_out must not be overwritten.
        assert_eq!(
            phone_blend::way_back(way_in, phone_blend::Timed { on: 0, off: 800, curve: 0x15 }),
            None
        );
        assert_eq!(
            phone_blend::way_back(way_in, phone_blend::Timed { on: 100, off: 0, curve: 0 }),
            None
        );
        assert_eq!(phone_blend::way_back(zero_out, zero_out), None);
    }

    #[test]
    fn title_mem_guards_invalid_addresses_and_reads_live_memory() {
        assert_eq!(title_mem::read_u64(0), None);
        assert_eq!(title_mem::read_u64(0x1000), None);
        assert_eq!(title_mem::read_u64(usize::MAX), None);
        assert_eq!(title_mem::read_u64(usize::MAX - 2), None);
        assert!(!title_mem::write_bytes(0, &[1, 2, 3, 4]));
        assert!(!title_mem::write_bytes(usize::MAX - 1, &[1, 2, 3, 4]));

        #[cfg(windows)]
        {
            let mut val: u64 = 0x1122_3344_5566_7788;
            let addr = (&raw mut val) as usize;
            assert_eq!(title_mem::read_u64(addr), Some(0x1122_3344_5566_7788));
            assert_eq!(title_mem::read_u32(addr), Some(0x5566_7788));
            assert_eq!(title_mem::read_u8(addr), Some(0x88));
            let next: u64 = 0xaabb_ccdd_eeff_0011;
            assert!(title_mem::write_bytes(addr, &next.to_le_bytes()));
            assert_eq!(val, next);
        }
    }

    #[test]
    fn toggle_pressed_with_yields_to_f7_pin_and_cycles_when_unpinned() {
        unsafe extern "system" fn mock_pressed(_count: u32, _events: *const usize, action: u32) -> u8 {
            u8::from(action == VIEW[0])
        }
        unsafe extern "system" fn mock_next(_ctx: usize, from: i32) -> i32 {
            from + 1
        }
        unsafe extern "system" fn mock_held(_ctx: usize) -> u8 {
            0
        }
        unsafe extern "system" fn mock_fill(_ctx: usize) {}

        let calls = Calls {
            pressed: mock_pressed as *const () as usize,
            next: mock_next as *const () as usize,
            held: mock_held as *const () as usize,
            fill: mock_fill as *const () as usize,
        };
        let mut ctx = [0u8; 0x100];
        let ctx_addr = ctx.as_mut_ptr() as usize;

        // Normal view at distance 2 (next -> 3): unpinned View press triggers Enter (1).
        ctx[STATE..STATE + 4].copy_from_slice(&NORMAL.to_le_bytes());
        ctx[DISTANCE..DISTANCE + 4].copy_from_slice(&2i32.to_le_bytes());
        // SAFETY: aligned local buffer covering all view-context offsets and valid mock calls.
        let entered = unsafe {
            toggle_pressed_with(calls, None, false, 0, std::ptr::null(), TOGGLE, ctx_addr)
        };
        assert_eq!(entered, 1);

        // First person: unpinned View press triggers Leave (1), while F7 pin yields (0).
        ctx[STATE..STATE + 4].copy_from_slice(&FIRST_PERSON.to_le_bytes());
        // SAFETY: as above.
        let left_unpinned = unsafe {
            toggle_pressed_with(calls, None, false, 0, std::ptr::null(), TOGGLE, ctx_addr)
        };
        assert_eq!(left_unpinned, 1);

        // SAFETY: as above.
        let pinned = unsafe {
            toggle_pressed_with(calls, None, true, 0, std::ptr::null(), TOGGLE, ctx_addr)
        };
        assert_eq!(pinned, 0);
    }

    #[test]
    fn look_lift_note_short_circuits_before_probing_binding() {
        let binding = 0x2000_0000usize;
        let entry = 0x3000_0000usize;
        let base = 0x1_4000_0000usize;
        let probed_binding = std::cell::Cell::new(false);
        let probed_entry = std::cell::Cell::new(false);
        look_lift::note(binding, 0x4000_0000, entry, base, |addr| {
            if addr < binding {
                probed_binding.set(true);
            } else if addr >= entry {
                probed_entry.set(true);
            }
            Some(0x1234_5678)
        });
        assert!(probed_entry.get(), "look_lift::note must inspect entry name");
        assert!(
            !probed_binding.get(),
            "look_lift::note must reject non-two-wheeler entries before probing binding - OFFSET"
        );
    }
}
