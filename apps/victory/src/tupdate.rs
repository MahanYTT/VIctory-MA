//! Two verified in-place rewrites on the retail `1.0.2.1` frame path:
//! each target function is verified whole by its exact BLAKE3 digest at runtime, and
//! only the short patched instruction windows are written via `victory_loader::patch`.
//!
//! 1. **Streaming residency bit test-before-`lock or`** (`+0x4D9_EDF0`, 96 B):
//!    the leaf sets a residency bit with `lock or` on every call even though the bit is
//!    almost always already set, pulling the cache line exclusive on every caller. The
//!    rewrite tests the bit with a plain read first (`test [rcx+rax*4], r9d; jne ret`)
//!    and takes the bus lock only when the bit is clear.
//! 2. **Pre-render bucket claim-loop prefetch** (`+0x4EE_A9A0`, 205 B):
//!    drops the redundant `mov eax, eax` after the 32-bit `lock xadd` and uses the freed
//!    bytes for `prefetcht0 [rax+0x40]` (the next bucket record), updating the absent
//!    path's short jump displacement accordingly.
//!
//! Controlled by `VICTORY_TUPDATE_OPT` (default ON; set `0` to disable).

use crate::patch_util::{env_enabled_by_default, is_retail_1021, matches_blake3, within};

/// `vic_MarkStreamingBitRaw` (`+0x4D9_EDF0`, 96 bytes).
const STREAM_BIT_RVA: usize = 0x4D9_EDF0;
const STREAM_BIT_LEN: usize = 96;
const STREAM_BIT_BLAKE3: &str =
    "c3c8c94dc718b100c53d7b577a05f3e390fde2e24e20468b07f0943c6ea1158c";

/// Modified `je whole` short jump displacement (`+0x3C` -> `+0x3E`) at offset 12..14.
const STREAM_BIT_JE_OFF: usize = 12;
const STREAM_BIT_JE_OLD: [u8; 2] = [0x74, 0x3C];
const STREAM_BIT_JE_NEW: [u8; 2] = [0x74, 0x3E];

/// Our generated x86-64 test-before-lock-or sequence replacing offsets 44..76 (32 B):
/// `xor r9d, r9d; bts r9d, r8d; lea rdx, [rdx+rdx*4]; shl rdx, 5; mov rcx, [rcx+rdx+0x58];`
/// `test [rcx+rax*4], r9d; jne +5; lock or [rcx+rax*4], r9d; ret`.
const STREAM_BIT_BODY_OFF: usize = 44;
const STREAM_BIT_BODY_NEW: [u8; 32] = [
    0x45, 0x31, 0xC9, // xor r9d, r9d
    0x45, 0x0F, 0xAB, 0xC1, // bts r9d, r8d
    0x48, 0x8D, 0x14, 0x92, // lea rdx, [rdx+rdx*4]
    0x48, 0xC1, 0xE2, 0x05, // shl rdx, 5
    0x48, 0x8B, 0x4C, 0x11, 0x58, // mov rcx, [rcx+rdx+0x58]
    0x44, 0x85, 0x0C, 0x81, // test [rcx+rax*4], r9d
    0x75, 0x05, // jne ret
    0xF0, 0x44, 0x09, 0x0C, 0x81, // lock or [rcx+rax*4], r9d
    0xC3, // ret
];
/// The whole-entity tail originally lives at offsets 74..93 (19 B) and shifts +2 B to 76..95
/// (with trailing `0xCC` at offset 95). Copying it live from the already-verified image avoids
/// embedding verbatim original bytes in source.
const STREAM_BIT_WHOLE_OLD_OFF: usize = 74;
const STREAM_BIT_WHOLE_NEW_OFF: usize = 76;
const STREAM_BIT_WHOLE_LEN: usize = 19;

/// Pre-render bucket claim loop (`+0x4EE_A9A0`, 205 bytes).
const PREFETCH_RVA: usize = 0x4EE_A9A0;
const PREFETCH_LEN: usize = 205;
const PREFETCH_BLAKE3: &str =
    "45f47cb8dab55d69db4cbedb32a0707c35425df3fa9306bf026103bbe8940e01";

const RECORD_OFF: usize = 0x4EE_AA03 - PREFETCH_RVA;
const RECORD_PREFETCHED: [u8; 24] = [
    0x48, 0xC1, 0xE0, 0x05, // shl rax, 5
    0x48, 0x01, 0xD8, // add rax, rbx
    0x0F, 0x18, 0x48, 0x40, // prefetcht0 [rax+0x40]
    0xF6, 0x40, 0x0C, 0x01, // test byte [rax+0xc], 1
    0x74, 0x55, // je absent
    0x48, 0x8B, 0x10, // mov rdx, [rax]
    0x48, 0x8B, 0x4A, 0x28, // mov rcx, [rdx+0x28]
];

const ABSENT_OFF: usize = 0x4EE_AA69 - PREFETCH_RVA;
const ABSENT_OLD: [u8; 4] = [0x31, 0xD2, 0xEB, 0xA7]; // xor edx, edx; jmp +0x4EE_AA14
const ABSENT_NEW: [u8; 4] = [0x31, 0xD2, 0xEB, 0xAA]; // xor edx, edx; jmp +0x4EE_AA17

/// Builds the 96-byte test-before-lock-or image from a verified 96-byte original slice.
fn build_stream_bit_patched(original: &[u8]) -> Option<[u8; STREAM_BIT_LEN]> {
    if original.len() != STREAM_BIT_LEN {
        return None;
    }
    if original[STREAM_BIT_JE_OFF..STREAM_BIT_JE_OFF + 2] != STREAM_BIT_JE_OLD {
        return None;
    }
    let mut out = [0u8; STREAM_BIT_LEN];
    out.copy_from_slice(original);
    out[STREAM_BIT_JE_OFF..STREAM_BIT_JE_OFF + 2].copy_from_slice(&STREAM_BIT_JE_NEW);
    out[STREAM_BIT_BODY_OFF..STREAM_BIT_BODY_OFF + STREAM_BIT_BODY_NEW.len()]
        .copy_from_slice(&STREAM_BIT_BODY_NEW);
    out[STREAM_BIT_WHOLE_NEW_OFF..STREAM_BIT_WHOLE_NEW_OFF + STREAM_BIT_WHOLE_LEN]
        .copy_from_slice(&original[STREAM_BIT_WHOLE_OLD_OFF..STREAM_BIT_WHOLE_OLD_OFF + STREAM_BIT_WHOLE_LEN]);
    out[STREAM_BIT_LEN - 1] = 0xCC;
    Some(out)
}

/// Applies the `tupdate` in-place rewrites on the verified retail `1.0.2.1` image.
///
/// # Safety
/// `base..base + size` must be the mapped title image for `hash` before any title thread runs.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !env_enabled_by_default("VICTORY_TUPDATE_OPT") {
        tracing::info!("tupdate: disabled by VICTORY_TUPDATE_OPT=0");
        return;
    }
    if !is_retail_1021(hash) {
        tracing::debug!("tupdate: unavailable for this build");
        return;
    }

    // 1. Streaming bit test-before-lock-or (`+0x4D9_EDF0`, 96 B).
    // SAFETY: verified bounds and BLAKE3 digest on idle mapped image.
    if unsafe { matches_blake3(base, size, STREAM_BIT_RVA, STREAM_BIT_LEN, STREAM_BIT_BLAKE3) } {
        let target = base + STREAM_BIT_RVA;
        // SAFETY: bounds checked by `matches_blake3` above.
        let orig = unsafe { std::slice::from_raw_parts(target as *const u8, STREAM_BIT_LEN) }.to_vec();
        if let Some(patched) = build_stream_bit_patched(&orig) {
            // SAFETY: exact verified bytes at `target` in idle image, replaced with verified test-before-lock-or body.
            match unsafe { victory_loader::patch(target, &orig, &patched) } {
                Ok(()) => tracing::info!(
                    at = format_args!("{STREAM_BIT_RVA:#x}"),
                    "tupdate: streaming bit test-before-lock-or rewritten in place"
                ),
                Err(error) => tracing::warn!(
                    at = format_args!("{STREAM_BIT_RVA:#x}"),
                    %error,
                    "tupdate: streaming bit rewrite failed, left as it is"
                ),
            }
        }
    } else {
        tracing::warn!(
            at = format_args!("{STREAM_BIT_RVA:#x}"),
            "tupdate: streaming bit BLAKE3 mismatch, left as it is"
        );
    }

    // 2. Pre-render bucket claim loop prefetch (`+0x4EE_A9A0`, 205 B).
    // SAFETY: verified bounds and BLAKE3 digest on idle mapped image.
    if unsafe { matches_blake3(base, size, PREFETCH_RVA, PREFETCH_LEN, PREFETCH_BLAKE3) }
        && within(size, PREFETCH_RVA + RECORD_OFF, RECORD_PREFETCHED.len())
        && within(size, PREFETCH_RVA + ABSENT_OFF, ABSENT_NEW.len())
    {
        let rec_target = base + PREFETCH_RVA + RECORD_OFF;
        let abs_target = base + PREFETCH_RVA + ABSENT_OFF;
        // SAFETY: whole 205-byte function BLAKE3 verified above; copy the 24-byte sub-window
        // to pass as `old` to `victory_loader::patch`.
        let rec_old =
            unsafe { std::slice::from_raw_parts(rec_target as *const u8, RECORD_PREFETCHED.len()) }
                .to_vec();
        // SAFETY: verified idle image; patch both windows atomically with rollback on second failure.
        let done = unsafe {
            victory_loader::patch(rec_target, &rec_old, &RECORD_PREFETCHED).and_then(|()| {
                victory_loader::patch(abs_target, &ABSENT_OLD, &ABSENT_NEW).inspect_err(|_| {
                    let _ = victory_loader::patch(rec_target, &RECORD_PREFETCHED, &rec_old);
                })
            })
        };
        match done {
            Ok(()) => tracing::info!(
                at = format_args!("{PREFETCH_RVA:#x}"),
                "tupdate: pre-render bucket claim loop prefetch rewritten in place"
            ),
            Err(error) => tracing::warn!(
                at = format_args!("{PREFETCH_RVA:#x}"),
                %error,
                "tupdate: pre-render bucket prefetch failed, left as it is"
            ),
        }
    } else {
        tracing::warn!(
            at = format_args!("{PREFETCH_RVA:#x}"),
            "tupdate: pre-render bucket claim loop BLAKE3 mismatch, left as it is"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_bit_builder_shifts_whole_entity_tail_and_updates_branch() {
        let mut fake = [0x90u8; STREAM_BIT_LEN];
        fake[STREAM_BIT_JE_OFF..STREAM_BIT_JE_OFF + 2].copy_from_slice(&STREAM_BIT_JE_OLD);
        for (i, b) in fake[STREAM_BIT_WHOLE_OLD_OFF..STREAM_BIT_WHOLE_OLD_OFF + STREAM_BIT_WHOLE_LEN]
            .iter_mut()
            .enumerate()
        {
            *b = (0xA0 + i) as u8;
        }
        fake[STREAM_BIT_LEN - 3..].fill(0xCC);

        let patched = build_stream_bit_patched(&fake).expect("valid fake layout");
        assert_eq!(&patched[STREAM_BIT_JE_OFF..STREAM_BIT_JE_OFF + 2], &STREAM_BIT_JE_NEW);
        assert_eq!(
            &patched[STREAM_BIT_BODY_OFF..STREAM_BIT_BODY_OFF + STREAM_BIT_BODY_NEW.len()],
            &STREAM_BIT_BODY_NEW
        );
        // Whole-entity tail moved cleanly by +2 bytes to match `je +0x3E` (14 + 0x3E = 76).
        assert_eq!(STREAM_BIT_JE_OFF + 2 + usize::from(STREAM_BIT_JE_NEW[1]), STREAM_BIT_WHOLE_NEW_OFF);
        for i in 0..STREAM_BIT_WHOLE_LEN {
            assert_eq!(patched[STREAM_BIT_WHOLE_NEW_OFF + i], (0xA0 + i) as u8);
        }
        assert_eq!(patched[STREAM_BIT_LEN - 1], 0xCC);
    }

    #[test]
    fn prefetch_offsets_and_short_jumps_are_consistent() {
        assert_eq!(RECORD_OFF, 99);
        assert_eq!(ABSENT_OFF, 201);
        // `je absent` inside RECORD_PREFETCHED at offset 15..17: next RIP = 0x4EE_AA03 + 17 = 0x4EE_AA14.
        // 0x4EE_AA14 + 0x55 = 0x4EE_AA69 == ABSENT!
        let je_next = 0x4EE_AA03 + 17;
        assert_eq!(je_next + usize::from(RECORD_PREFETCHED[16]), 0x4EE_AA69);
        // `jmp` in ABSENT_NEW at 0x4EE_AA69 + 2..4: next RIP = 0x4EE_AA6D; + (-0x56 as i8 = 0xAA) = 0x4EE_AA17.
        // In RECORD_PREFETCHED, `mov rcx, [rdx+0x28]` starts at offset 20 => 0x4EE_AA03 + 20 = 0x4EE_AA17.
        let jmp_next: usize = 0x4EE_AA69 + 4;
        let target = jmp_next.wrapping_add_signed(ABSENT_NEW[3] as i8 as isize);
        assert_eq!(target, 0x4EE_AA03 + 20);
    }
}
