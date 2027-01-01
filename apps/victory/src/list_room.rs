//! Doubles the shared pool for world, interior, and room object lists (retail
//! Series X|S 1.0.2.1, `VICTORY_LIST_ROOM`).
//!
//! The title allocates object lists for the outdoor world, every active
//! interior, and each interior room from one pool of 25,000 80-byte slots.
//! Growing a list acquires the new range before releasing the old one; running
//! short triggers the title's own stop (`+0x43585c`, `+0x7627ec`, and
//! `+0x122643f` for a new list).
//!
//! Raising the pool to 50,000 slots costs 1.9 MiB more and leaves both the
//! slot count and allocation byte count derived from one constant so they
//! cannot drift apart.
//!
//! On by default; `0` leaves the title's 25,000-slot pool. (From a
//! GPL-3.0-or-later port; bytes were verified in the image.)

use crate::patch_util::{env_enabled_by_default, is_retail_1021, within};

const AT: usize = 0x05ad_7a27;
const ENTRY_BYTES: u32 = 0x50;
const ORIGINAL_SLOTS: u32 = 25_000;
const EXPANDED_SLOTS: u32 = 50_000;

/// `mov dword ptr [rcx], slots; mov rsi, rcx; mov edx, slots * 0x50`.
const fn makes(slots: u32) -> [u8; 14] {
    let ([a, b, c, d], [e, f, g, h]) = (slots.to_le_bytes(), (slots * ENTRY_BYTES).to_le_bytes());
    [0xc7, 0x01, a, b, c, d, 0x48, 0x89, 0xce, 0xba, e, f, g, h]
}

/// Installs the expanded world/room object-list pool before the title starts.
///
/// # Safety
/// `base..base + size` is the mapped title image for `hash`, and none of its
/// code runs yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !is_retail_1021(hash) || !env_enabled_by_default("VICTORY_LIST_ROOM") {
        return;
    }
    let old = makes(ORIGINAL_SLOTS);
    if !within(size, AT, old.len()) {
        return;
    }
    let new = makes(EXPANDED_SLOTS);
    // SAFETY: exact 14-byte instruction sequence is verified by `patch` inside
    // the idle mapped image for the matching retail hash.
    match unsafe { victory_loader::patch(base + AT, &old, &new) } {
        Ok(()) => tracing::info!(
            slots = EXPANDED_SLOTS,
            "world/room object-list pool expanded from {ORIGINAL_SLOTS} slots (VICTORY_LIST_ROOM)"
        ),
        Err(why) => tracing::warn!(%why, "world/room object-list pool left at {ORIGINAL_SLOTS} slots (VICTORY_LIST_ROOM)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_size_scales_with_slot_count() {
        let old = makes(ORIGINAL_SLOTS);
        let new = makes(EXPANDED_SLOTS);
        assert_eq!(u32::from_le_bytes(old[2..6].try_into().unwrap()), 25_000);
        assert_eq!(u32::from_le_bytes(old[10..14].try_into().unwrap()), 25_000 * 0x50);
        assert_eq!(u32::from_le_bytes(new[2..6].try_into().unwrap()), 50_000);
        assert_eq!(u32::from_le_bytes(new[10..14].try_into().unwrap()), 50_000 * 0x50);
    }
}
