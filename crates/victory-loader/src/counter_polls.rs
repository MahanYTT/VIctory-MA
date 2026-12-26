//! Automatic detection and pacing of tight `QueryPerformanceCounter` spin-wait
//! loops inside mapped title images and DLLs.
//!
//! Some console middleware (audio mixers, video decoders, frame pacers) waits
//! for a target QPC tick by looping tightly on `QueryPerformanceCounter`:
//!
//! ```text
//! .loop:
//!     lea  rcx, [rsp + off]
//!     call qword ptr [rip + iat_QueryPerformanceCounter]
//!     cmp  [rsp + off], rbx      ; (or cmp rbx, [rsp + off])
//!     jl   .loop                 ; (or jg .loop)
//! ```
//!
//! On Windows this burns 100% of a logical core while waiting for a future
//! deadline. At image-load time we scan executable sections with `iced-x86` for
//! exact instances of this pattern whose deadline lives in a Win64 callee-saved
//! register (`rbx`, `rbp`, `rsi`, `rdi`, `r12`..`r15`), and redirect the
//! 6-byte IAT call (`FF 15 ..`) to a tiny near stub that passes the deadline
//! in `rdx` to [`paced_qpc`].
//!
//! [`paced_qpc`] queries QPC and, when more than `0.4 ms` remains before the
//! deadline (capped to `50 ms` per wait so malformed deadlines cannot stall),
//! parks the thread on a thread-local high-resolution waitable timer
//! (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) until just before the deadline,
//! then re-reads QPC and returns `1`.
//!
//! Controlled by `VICTORY_QPC_SPIN_PACE` (default ON; set `0` or `off` to disable).

#[cfg(windows)]
use std::cell::Cell;
#[cfg(windows)]
use std::sync::OnceLock;
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
#[cfg(windows)]
use victory_pe::{ImageInfo, ImportSymbol};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
};
#[cfg(windows)]
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[cfg(windows)]
const EXECUTE: u32 = 0x2000_0000;
const CALL_LEN: usize = 6;
const STUB_LEN: usize = 32;
/// Win64 ABI non-volatile GPR encodings: `rbx`, `rbp`, `rsi`, `rdi`, `r12`..`r15`.
const KEPT_ACROSS_CALLS: [u8; 8] = [3, 5, 6, 7, 12, 13, 14, 15];

/// Remaining time below which we spin with `pause` rather than arming a timer
/// (400 microseconds keeps wakeup jitter well below audio/frame deadlines).
#[cfg(windows)]
const SPIN_MARGIN_NS: i64 = 400_000;
/// Upper bound on any single sleep so a corrupt or far-future deadline cannot hang.
#[cfg(windows)]
const MAX_SLEEP_NS: i64 = 50_000_000;

#[cfg(windows)]
static PACED_SLEEPS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PollSite {
    /// Absolute address (or offset relative to `at`) of the `FF 15 ..` call.
    call: usize,
    /// Callee-saved GPR number (`3, 5, 6, 7, 12..=15`) holding the target QPC tick.
    until: u8,
}

#[cfg(windows)]
fn qpc_pace_enabled() -> bool {
    std::env::var_os("VICTORY_QPC_SPIN_PACE")
        .and_then(|v| v.into_string().ok())
        .is_none_or(|v| {
            let v = v.trim();
            v != "0" && !v.eq_ignore_ascii_case("off")
        })
}

/// Scans `code` (mapped at address `at`) for tight QPC spin-wait loops whose
/// indirect `call` targets one of the IAT slot addresses in `slots`.
fn find_polls(code: &[u8], at: usize, slots: &[usize]) -> Vec<PollSite> {
    let mut out = Vec::new();
    let limit = code.len().saturating_sub(CALL_LEN);
    #[cfg(windows)]
    let use_avx2 = crate::console_insn::host_has_avx2();
    let mut i = 0;
    while i < limit {
        #[cfg(windows)]
        let Some(pos) = crate::console_insn::find_byte_from(&code[..limit], i, 0xFF, use_avx2)
        else {
            break;
        };
        #[cfg(not(windows))]
        let Some(pos) = code[i..limit].iter().position(|&b| b == 0xFF).map(|o| i + o) else {
            break;
        };
        if code[pos + 1] == 0x15 {
            let disp = i32::from_le_bytes([
                code[pos + 2],
                code[pos + 3],
                code[pos + 4],
                code[pos + 5],
            ]);
            let slot = (at + pos + CALL_LEN).wrapping_add(disp as isize as usize);
            if slots.contains(&slot)
                && let Some(site) = poll_at_matched(code, at, pos)
            {
                out.push(site);
                i = pos + CALL_LEN;
                continue;
            }
        }
        i = pos + 1;
    }
    out
}

fn poll_at_matched(code: &[u8], at: usize, i: usize) -> Option<PollSite> {
    let c = i + CALL_LEN;
    let &[rex, op, modrm] = code.get(c..c + 3)? else {
        return None;
    };
    let loops_while = match op {
        0x39 => Mnemonic::Jl,
        0x3B => Mnemonic::Jg,
        _ => return None,
    };
    let until = ((rex & 4) << 1) | ((modrm >> 3) & 7);
    if rex & 0xF8 != 0x48 || !KEPT_ACROSS_CALLS.contains(&until) {
        return None;
    }
    let mut decoder = Decoder::with_ip(64, &code[c..], (at + c) as u64, DecoderOptions::NONE);
    let compare = decoder.decode();
    if compare.is_invalid()
        || compare.mnemonic() != Mnemonic::Cmp
        || compare.is_ip_rel_memory_operand()
        || !compare.op_kinds().any(|o| o == OpKind::Memory)
    {
        return None;
    }
    // Reconstruct the exact `lea rcx, [mem]` that precedes `call [rip+slot]` on the stack.
    let cmp_len = compare.len();
    if !(3..=15).contains(&cmp_len) {
        return None;
    }
    let mut lea = [0u8; 15];
    lea[0] = 0x48 | (rex & 3);
    lea[1] = 0x8D;
    lea[2] = (modrm & 0xC7) | 0x08;
    lea[3..cmp_len].copy_from_slice(code.get(c + 3..c + cmp_len)?);
    let start = i.checked_sub(cmp_len)?;
    if code[start..i] != lea[..cmp_len] {
        return None;
    }
    let branch = decoder.decode();
    if branch.is_invalid() {
        return None;
    }
    (branch.mnemonic() == loops_while && branch.near_branch_target() == (at + start) as u64)
        .then_some(PollSite {
            call: at + i,
            until,
        })
}

/// Emits a 32-byte trampoline:
/// ```text
/// mov rdx, r{until}
/// jmp qword ptr [rip + 0]
/// .quad to
/// ```
fn build_stub(until: u8, to: usize) -> [u8; STUB_LEN] {
    let mut stub = [0xCC; STUB_LEN];
    stub[..3].copy_from_slice(&[
        0x48 | ((until >> 3) << 2),
        0x89,
        0xC0 | ((until & 7) << 3) | 2,
    ]);
    stub[3..9].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    stub[9..17].copy_from_slice(&(to as u64).to_le_bytes());
    stub
}

#[cfg(windows)]
mod timer {
    use super::*;

    const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateWaitableTimerExW(
            attributes: *const core::ffi::c_void,
            name: *const u16,
            flags: u32,
            desired_access: u32,
        ) -> isize;
        fn SetWaitableTimer(
            timer: isize,
            due_time: *const i64,
            period: i32,
            completion: *const core::ffi::c_void,
            arg: *const core::ffi::c_void,
            resume: i32,
        ) -> i32;
        fn WaitForSingleObject(handle: isize, millis: u32) -> u32;
        fn CloseHandle(handle: isize) -> i32;
        fn SwitchToThread() -> i32;
    }

    struct Handle(isize);

    impl Drop for Handle {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: owned kernel timer handle created by `CreateWaitableTimerExW`.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    thread_local! {
        static HIRES: Cell<Option<Handle>> = const { Cell::new(None) };
        static TRIED: Cell<bool> = const { Cell::new(false) };
    }

    /// Sleeps for `ticks_100ns` 100-nanosecond intervals using a thread-local
    /// high-resolution waitable timer (Win10 1803+), falling back to yielding
    /// the timeslice.
    pub(super) fn sleep_100ns(ticks_100ns: i64) {
        if ticks_100ns <= 0 {
            return;
        }
        let waited = HIRES.with(|cell| {
            let mut handle = cell.take();
            if handle.is_none() && !TRIED.with(|t| t.replace(true)) {
                // SAFETY: null security attributes and unnamed private timer.
                let raw = unsafe {
                    CreateWaitableTimerExW(
                        core::ptr::null(),
                        core::ptr::null(),
                        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                        TIMER_ALL_ACCESS,
                    )
                };
                if raw != 0 {
                    handle = Some(Handle(raw));
                }
            }
            let ok = if let Some(ref h) = handle {
                // Relative negative due time in 100-nanosecond intervals.
                let due_100ns = -(ticks_100ns.max(1));
                // SAFETY: `h.0` is a valid timer handle; `due_100ns` is live on stack.
                let armed = unsafe {
                    SetWaitableTimer(h.0, &due_100ns, 0, core::ptr::null(), core::ptr::null(), 0)
                };
                if armed != 0 {
                    // SAFETY: valid waitable timer handle armed with a finite relative timeout.
                    unsafe { WaitForSingleObject(h.0, INFINITE) };
                    true
                } else {
                    false
                }
            } else {
                false
            };
            cell.set(handle);
            ok
        });
        if !waited {
            // SAFETY: thread yield has no preconditions.
            unsafe {
                SwitchToThread();
            }
        }
    }
}

#[cfg(windows)]
struct QpcScale {
    freq: i64,
    spin_margin_ticks: i64,
    max_sleep_ticks: i64,
    is_10mhz: bool,
}

#[cfg(windows)]
fn qpc_scale() -> &'static QpcScale {
    static SCALE: OnceLock<QpcScale> = OnceLock::new();
    SCALE.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: `f` is a valid aligned `i64` out-pointer.
        unsafe { QueryPerformanceFrequency(&mut f) };
        let freq = f.max(1);
        let to_ticks = |ns: i64| -> i64 {
            ((ns as i128 * freq as i128) / 1_000_000_000).min(i64::MAX as i128) as i64
        };
        QpcScale {
            freq,
            spin_margin_ticks: to_ticks(SPIN_MARGIN_NS),
            max_sleep_ticks: to_ticks(MAX_SLEEP_NS),
            is_10mhz: freq == 10_000_000,
        }
    })
}

#[cfg(all(windows, test))]
fn qpc_frequency() -> i64 {
    qpc_scale().freq
}

/// Drop-in replacement for `QueryPerformanceCounter(out)` inside a detected
/// spin-wait loop whose target QPC tick is passed in `rdx` (`until`).
#[cfg(windows)]
unsafe extern "system" fn paced_qpc(out: *mut i64, until: i64) -> i32 {
    if out.is_null() {
        return 0;
    }
    // SAFETY: `out` is the title's stack `LARGE_INTEGER*` from `lea rcx, [mem]`.
    let ok = unsafe { QueryPerformanceCounter(out) };
    if ok == 0 {
        return 0;
    }
    // SAFETY: `QueryPerformanceCounter` succeeded and wrote `*out`.
    let now = unsafe { out.read() };
    let remaining = until.saturating_sub(now);
    if remaining <= 0 {
        return ok;
    }
    let scale = qpc_scale();
    if remaining > scale.spin_margin_ticks {
        let sleep_ticks = (remaining - scale.spin_margin_ticks).min(scale.max_sleep_ticks);
        let sleep_100ns = if scale.is_10mhz {
            sleep_ticks
        } else {
            ((sleep_ticks as i128).saturating_mul(10_000_000) / (scale.freq as i128))
                .min(i64::MAX as i128) as i64
        };
        timer::sleep_100ns(sleep_100ns);
        PACED_SLEEPS.fetch_add(1, Relaxed);
        // SAFETY: re-read current QPC into the caller's out-pointer after waking.
        return unsafe { QueryPerformanceCounter(out) };
    }
    std::hint::spin_loop();
    ok
}

/// Scans executable sections of the newly mapped image for tight
/// `QueryPerformanceCounter` spin-wait loops and patches them to call
/// [`paced_qpc`].
///
/// # Safety
/// `base` is the mapped PE32+ image described by `info`, and no title code is
/// executing in it yet.
#[cfg(windows)]
pub(crate) unsafe fn pace_image(base: usize, info: &ImageInfo) -> anyhow::Result<usize> {
    if !qpc_pace_enabled() {
        return Ok(0);
    }
    let slots: Vec<usize> = info
        .imports
        .iter()
        .chain(&info.delay_imports)
        .flat_map(|m| &m.entries)
        .filter(|e| {
            matches!(
                &e.symbol,
                ImportSymbol::Name { name, .. } if name == "QueryPerformanceCounter"
            )
        })
        .map(|e| base + e.iat_slot_rva as usize)
        .collect();
    if slots.is_empty() {
        return Ok(0);
    }
    let image_len = info.size_of_image as usize;
    let mut section_polls: Vec<(usize, usize, Vec<PollSite>)> = Vec::new();
    let mut total = 0usize;
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & EXECUTE != 0)
    {
        let start_rva = section.rva as usize;
        let raw_len = section.virtual_size.min(section.file_size) as usize;
        let len = raw_len.min(image_len.saturating_sub(start_rva));
        if len < CALL_LEN + 8 {
            continue;
        }
        let start = base + start_rva;
        // SAFETY: executable section of the mapped image, no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let polls = find_polls(code, start, &slots);
        if !polls.is_empty() {
            total += polls.len();
            section_polls.push((start, len, polls));
        }
    }
    if total == 0 {
        return Ok(0);
    }

    let alloc_len = (total * STUB_LEN).max(4096).next_multiple_of(4096);
    let block = match crate::tls::near_block(base, image_len, alloc_len) {
        Ok(b) => b,
        Err(error) => {
            tracing::warn!(%error, total, "qpc spin pace: no near memory for stubs; loops left as-is");
            return Ok(0);
        }
    };
    let target_fn = paced_qpc as *const () as usize;

    // Verify every rel32 displacement before modifying any code section.
    let mut stub_idx = 0usize;
    let mut planned: Vec<(usize, [u8; CALL_LEN])> = Vec::with_capacity(total);
    for (_, _, polls) in &section_polls {
        for poll in polls {
            let stub_addr = block as usize + stub_idx * STUB_LEN;
            let rel = stub_addr as i64 - (poll.call as i64 + 5);
            let Ok(rel32) = i32::try_from(rel) else {
                tracing::warn!("qpc spin pace: stub out of rel32 reach; skipping image");
                return Ok(0);
            };
            let mut call = [0x90u8; CALL_LEN];
            call[0] = 0xE8;
            call[1..5].copy_from_slice(&rel32.to_le_bytes());
            planned.push((poll.call, call));
            stub_idx += 1;
        }
    }

    // Write and seal the stub page first.
    // SAFETY: `block` is a freshly allocated RW region of `alloc_len` bytes.
    unsafe {
        std::ptr::write_bytes(block, 0xCC, alloc_len);
        let mut idx = 0usize;
        for (_, _, polls) in &section_polls {
            for poll in polls {
                let bytes = build_stub(poll.until, target_fn);
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    block.add(idx * STUB_LEN),
                    STUB_LEN,
                );
                idx += 1;
            }
        }
        let mut old = 0u32;
        if VirtualProtect(block as _, alloc_len, PAGE_EXECUTE_READ, &mut old) == 0 {
            anyhow::bail!(
                "VirtualProtect(qpc pace stubs) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        FlushInstructionCache(GetCurrentProcess(), block as _, alloc_len);
    }

    // Patch each executable section in turn and restore its original protection.
    let mut cursor = 0usize;
    for (start, len, polls) in &section_polls {
        let mut old = 0u32;
        // SAFETY: executable section of the mapped image; single-threaded before execution.
        if unsafe { VirtualProtect(*start as _, *len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            anyhow::bail!(
                "VirtualProtect(qpc pace code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        for _ in polls {
            let (call_addr, call_bytes) = planned[cursor];
            cursor += 1;
            // SAFETY: `[call_addr .. call_addr + CALL_LEN]` lies inside `[start .. start + len]` made RWX above.
            unsafe {
                std::ptr::copy_nonoverlapping(call_bytes.as_ptr(), call_addr as *mut u8, CALL_LEN);
            }
        }
        // SAFETY: restore section protection and flush instruction cache.
        unsafe {
            VirtualProtect(*start as _, *len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), *start as _, *len);
        }
    }
    tracing::info!(
        base = format_args!("{base:#x}"),
        polls = total,
        "qpc spin pace: redirected tight QueryPerformanceCounter spin loops to high-res waitable timer"
    );
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_both_jl_and_jg_qpc_spin_loops_and_ignores_volatile_regs() {
        let at = 0x0000_7FF6_1000_0000usize;
        let slot = at + 0x2000;

        // Loop 1: lea rcx, [rsp+0x20]; call [rip+slot]; cmp [rsp+0x20], rbx; jl -18
        // lea rcx, [rsp+0x20] = 48 8D 4C 24 20 (5 bytes)
        // call [rip+disp]     = FF 15 disp32   (6 bytes) -> offset 5, next_ip = at + 11
        // cmp [rsp+0x20], rbx = 48 39 5C 24 20 (5 bytes) -> offset 11
        // jl -18 (0xEE)       = 7C EE          (2 bytes) -> offset 16..18, target = 18 - 18 = 0
        let disp1 = (slot as i64 - (at + 11) as i64) as i32;
        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x20]);
        code.extend_from_slice(&[0xFF, 0x15]);
        code.extend_from_slice(&disp1.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x39, 0x5C, 0x24, 0x20]);
        code.extend_from_slice(&[0x7C, (-18i8) as u8]);

        // Padding
        code.extend_from_slice(&[0x90; 8]);
        let start2 = code.len();
        // Loop 2: lea rcx, [rsp+0x30]; call [rip+slot]; cmp r12, [rsp+0x30]; jg -18
        // cmp r12, [rsp+0x30] = 4C 3B 64 24 30 (REX.W|REX.R, op 0x3B, modrm 01_100_100=0x64, sib 24, disp 30)
        let disp2 = (slot as i64 - (at + start2 + 11) as i64) as i32;
        code.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x30]);
        code.extend_from_slice(&[0xFF, 0x15]);
        code.extend_from_slice(&disp2.to_le_bytes());
        code.extend_from_slice(&[0x4C, 0x3B, 0x64, 0x24, 0x30]);
        code.extend_from_slice(&[0x7F, (-18i8) as u8]);

        // Loop 3 (must be rejected): deadline in volatile reg rax (0)
        code.extend_from_slice(&[0x90; 8]);
        let start3 = code.len();
        let disp3 = (slot as i64 - (at + start3 + 11) as i64) as i32;
        code.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x28]);
        code.extend_from_slice(&[0xFF, 0x15]);
        code.extend_from_slice(&disp3.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x39, 0x44, 0x24, 0x28]); // cmp [rsp+0x28], rax
        code.extend_from_slice(&[0x7C, (-18i8) as u8]);

        let found = find_polls(&code, at, &[slot]);
        assert_eq!(
            found,
            vec![
                PollSite { call: at + 5, until: 3 },
                PollSite { call: at + start2 + 5, until: 12 },
            ]
        );
    }

    #[test]
    fn stubs_decode_cleanly_for_all_callee_saved_registers() {
        let target = 0x0000_7FF7_1234_5678usize;
        for &reg in &KEPT_ACROSS_CALLS {
            let bytes = build_stub(reg, target);
            let mut dec = Decoder::with_ip(64, &bytes[..9], 0x1000, DecoderOptions::NONE);
            let mov = dec.decode();
            assert!(!mov.is_invalid());
            assert_eq!(mov.mnemonic(), Mnemonic::Mov);
            assert_eq!(mov.op0_register(), iced_x86::Register::RDX);
            let jmp = dec.decode();
            assert!(!jmp.is_invalid());
            assert_eq!(jmp.mnemonic(), Mnemonic::Jmp);
            let embedded = u64::from_le_bytes(bytes[9..17].try_into().unwrap());
            assert_eq!(embedded, target as u64);
        }
    }

    #[cfg(windows)]
    #[test]
    fn paced_qpc_handles_past_and_near_future_deadlines() {
        let mut now = 0i64;
        // SAFETY: valid stack out-pointer.
        assert_ne!(unsafe { QueryPerformanceCounter(&mut now) }, 0);
        let mut out = 0i64;
        // Past deadline returns immediately with no sleep.
        let sleeps_before = PACED_SLEEPS.load(Relaxed);
        // SAFETY: valid stack out-pointer.
        assert_ne!(unsafe { paced_qpc(&mut out, now - 100) }, 0);
        assert!(out >= now);
        assert_eq!(PACED_SLEEPS.load(Relaxed), sleeps_before);

        // ~2 ms future deadline triggers a high-res paced sleep and wakes near target.
        let delta = (qpc_frequency() / 500).max(1);
        let target = out + delta;
        let mut after = 0i64;
        // SAFETY: valid stack out-pointer.
        assert_ne!(unsafe { paced_qpc(&mut after, target) }, 0);
        assert!(after > out);
        assert!(PACED_SLEEPS.load(Relaxed) > sleeps_before);
    }
}
