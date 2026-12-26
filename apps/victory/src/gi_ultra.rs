//! Ultra GI reflection ranges, adapted from aqu1nex (VIctory-MA #533),
//! Nerr/victory-nerr f73e22b and upstream's victory-rt-ultra.
//! Each frame reset computes reciprocals of the three range lengths.
//! The unused Ultra preset ships with three zero denominators.

pub(super) const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
pub(super) const TABLE: u32 = 0x06b4_d760;
const ROW: usize = 0x100;
pub(super) const SIZE: usize = ROW * 4;
const RANGES: [usize; 3] = [0x80, 0x90, 0xa0];
const SHIPPED: [[f32; 4]; 4] = [
    [0.5, 1.0, 0.5, 0.5],
    [0.75, 1.0, 0.75, 0.75],
    [0.0, 0.25, 0.0, 0.0],
    [1.0; 4],
];

/// Validate all twelve entries before changing the prepared copy. Use the
/// console's Medium ranges without touching Ultra's resolution or ray count.
pub(super) fn repair(table: &mut [u8]) -> bool {
    if table.len() != SIZE {
        return false;
    }
    for (row, expected) in SHIPPED.iter().enumerate() {
        for range in RANGES {
            for (word, value) in expected.iter().enumerate() {
                let at = row * ROW + range + word * 4;
                if table[at..at + 4] != value.to_le_bytes() {
                    return false;
                }
            }
        }
    }
    for range in RANGES {
        let start = ROW + range;
        table.copy_within(start..start + 16, 3 * ROW + range);
    }
    true
}

/// Three switches per quality level controlling half-grid reflection tracing.
const HALF_GRID: usize = 0x20;
const HALF: [u8; 12] = [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
const FULL: [u8; 12] = [0; 12];

/// Reflection frame check and per-frame toggles (retail `1.0.2.1`):
/// - `FRAME` (`+0x22_AEF9`): calls `CAMERA_CUT` (`+0x202_E660`) once per reflection frame;
/// - `UPSCALE` (`+0x6B4_DF58`): reflection upscale switch (redundant when tracing full-grid!);
/// - `FILTERS` (`+0x6B4_E030`): reflection spatial filter count (zeroed under `VICTORY_RAW_REFLECTIONS=1`);
/// - `CUT` (`+0x6B4_E038`): 1-frame history reset flag;
/// - `SCREEN_SPACE` (`+0x359_2869`): opaque reflections' screen-space ray threshold check.
const FRAME_AT: usize = 0x22_AEF9;
const FRAME_BYTES: [u8; 22] = [
    0xE8, 0x62, 0x37, 0xE0, 0x01, 0x84, 0xC0, 0x75, 0x0D, 0x80, 0x3D, 0x2F, 0x31, 0x92, 0x06, 0x00,
    0x0F, 0x84, 0x03, 0x01, 0x00, 0x00,
];
/// 6-byte NOP tail written at `+0x22_AF09` when `VICTORY_TITLE_DENOISERS` patched it first.
const FRAME_TAIL_NOP: [u8; 6] = [0x90; 6];

fn matches_frame_bytes(slice: &[u8]) -> bool {
    slice.len() == FRAME_BYTES.len()
        && slice[..16] == FRAME_BYTES[..16]
        && (slice[16..22] == FRAME_BYTES[16..22] || slice[16..22] == FRAME_TAIL_NOP)
}

/// # Safety
/// `base..base + size` is the mapped title image.
unsafe fn frame_site_matches(base: usize, size: usize) -> bool {
    if !crate::patch_util::within(size, FRAME_AT, FRAME_BYTES.len()) {
        return false;
    }
    // SAFETY: bounds verified by `within` against caller's mapped image.
    let slice = unsafe { std::slice::from_raw_parts((base + FRAME_AT) as *const u8, FRAME_BYTES.len()) };
    matches_frame_bytes(slice)
}
const UPSCALE_READ_AT: usize = 0x4F9_42D0;
const UPSCALE_READ_BYTES: [u8; 7] = [0x8A, 0x05, 0x82, 0x9C, 0xBB, 0x01, 0xC3];
const FILTERS_READ_AT: usize = 0x52D_22F0;
const FILTERS_READ_BYTES: [u8; 17] = [
    0x83, 0x3D, 0x39, 0xBD, 0x87, 0x01, 0x00, 0x0F, 0x9F, 0xC0, 0x22, 0x05, 0x28, 0xBC, 0x87, 0x01,
    0xC3,
];
const SCREEN_SPACE_AT: usize = 0x359_2869;
const SCREEN_SPACE_BYTES: [u8; 19] = [
    0xC5, 0xFA, 0x10, 0x05, 0x4B, 0x90, 0x5B, 0x07, 0xC5, 0xF8, 0x2E, 0x05, 0x5F, 0x46, 0xA3, 0x02,
    0x0F, 0x93, 0xC0,
];

const CAMERA_CUT: usize = 0x202_E660;
const SCREEN_SPACE_AMOUNT: usize = 0xAB4_B8BC;
const ONE: usize = 0x5FC_6ED8;
const UPSCALE: usize = 0x6B4_DF58;
const FILTERS: usize = 0x6B4_E030;
const CUT: usize = 0x6B4_E038;
const GRID_0: usize = 0x6B4_D780;
const LIGHTING_QUALITY: usize = 0x6B4_DEF4;
const QUALITIES: i32 = 4;

static REFLECTION_BASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static RAW_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RAW_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static WHOLE_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static STOCK_FILTERS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static STOCK_UPSCALE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether opt-in raw reflections (`VICTORY_RAW_REFLECTIONS=1`) was requested.
/// Used by `run::apply_denoiser_patches` to avoid double-patching `+0x22_AF09`.
pub(super) fn raw_reflections_asked() -> bool {
    crate::patch_util::env_asked("VICTORY_RAW_REFLECTIONS")
}

fn screen_space_stub(base: usize) -> Vec<u8> {
    let mut code = vec![0x48, 0xB9]; // movabs rcx, &RAW_ACTIVE
    code.extend((RAW_ACTIVE.as_ptr() as u64).to_le_bytes());
    code.extend([0x80, 0x39, 0x00, 0x74, 0x03, 0x31, 0xC0, 0xC3, 0x48, 0xB9]);
    code.extend(((base + SCREEN_SPACE_AMOUNT) as u64).to_le_bytes());
    code.extend([0xC5, 0xFA, 0x10, 0x01, 0x48, 0xB9]); // vmovss xmm0, [rcx]; movabs rcx, ONE
    code.extend(((base + ONE) as u64).to_le_bytes());
    code.extend([0xC5, 0xF8, 0x2E, 0x01, 0x0F, 0x93, 0xC0, 0xC3]); // vucomiss xmm0, [rcx]; setae al; ret
    code
}

fn traces_whole(base: usize) -> bool {
    use std::sync::atomic::{AtomicI32, Ordering};
    // SAFETY: verified retail globals in the mapped title image.
    unsafe {
        let quality = AtomicI32::from_ptr((base + LIGHTING_QUALITY) as *mut i32).load(Ordering::Relaxed);
        let record = quality.clamp(0, QUALITIES - 1) as usize * ROW;
        ((base + GRID_0 + record) as *const [u8; 12]).read() == FULL
    }
}

extern "system" fn reflection_frame() -> u8 {
    use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
    let base = REFLECTION_BASE.load(Ordering::Acquire);
    if base == 0 {
        return 1;
    }
    let whole = traces_whole(base);
    let raw = RAW_ASKED.load(Ordering::Relaxed);
    let regridded = if WHOLE_ACTIVE.load(Ordering::Relaxed) != whole {
        WHOLE_ACTIVE.swap(whole, Ordering::Relaxed) != whole
    } else {
        false
    };
    let changed = if RAW_ACTIVE.load(Ordering::Relaxed) != raw {
        RAW_ACTIVE.swap(raw, Ordering::Relaxed) != raw
    } else {
        false
    };
    // SAFETY: verified retail reflection globals and `CAMERA_CUT` callee inside mapped image.
    unsafe {
        let upscale = AtomicU8::from_ptr((base + UPSCALE) as *mut u8);
        let filters = AtomicI32::from_ptr((base + FILTERS) as *mut i32);
        if whole {
            if upscale.load(Ordering::Relaxed) != 0 {
                let stock = upscale.swap(0, Ordering::Relaxed);
                if stock != 0 {
                    STOCK_UPSCALE.store(stock, Ordering::Relaxed);
                }
            }
        } else if regridded {
            upscale.store(STOCK_UPSCALE.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        if raw {
            if filters.load(Ordering::Relaxed) != 0 {
                let stock = filters.swap(0, Ordering::Relaxed);
                if stock != 0 {
                    STOCK_FILTERS.store(stock, Ordering::Relaxed);
                }
            }
        } else if changed {
            filters.store(STOCK_FILTERS.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        if changed || regridded {
            AtomicU8::from_ptr((base + CUT) as *mut u8).store(1, Ordering::Relaxed);
        }
        let camera_cut: extern "system" fn() -> u8 = std::mem::transmute(base + CAMERA_CUT);
        camera_cut()
    }
}

fn half_grids(table: &[u8]) -> Option<[usize; 3]> {
    let at = |row: usize| row * ROW + HALF_GRID;
    let is = |row: usize, grid: [u8; 12]| table.get(at(row)..at(row) + grid.len()) == Some(&grid[..]);
    ((0..3).all(|row| is(row, HALF)) && is(3, FULL)).then_some([at(0), at(1), at(2)])
}

/// Enables full-grid reflection tracing at every quality level when requested
/// (`full_reflections` / `VICTORY_FULL_REFLECTIONS`), zeroes the redundant reflection upscale pass
/// (`+0x6B4_DF58`) whenever full-grid reflection tracing is active, and installs opt-in raw
/// reflections (`VICTORY_RAW_REFLECTIONS=1`: zero spatial filters, opaque SSR off, 1-frame cut)
/// on the verified retail build.
///
/// # Safety
/// `base..base + size` is the mapped title image matching `hash`, before any title thread runs.
pub(super) unsafe fn full_reflections(hash: &str, base: usize, size: usize) {
    use std::sync::atomic::Ordering;

    let want_full = victory_hle::settings::full_reflections();
    let want_raw = raw_reflections_asked();
    if hash != BUILD {
        if want_full || want_raw {
            tracing::warn!("reflections: full/raw reflection controls are not known for this game version");
        }
        return;
    }
    if want_full {
        let start = base + TABLE as usize;
        // SAFETY: table lies inside the mapped image; read-only before title threads start.
        let places = if crate::patch_util::within(size, TABLE as usize, SIZE) {
            half_grids(unsafe { std::slice::from_raw_parts(start as *const u8, SIZE) })
        } else {
            None
        };
        if let Some(places) = places {
            // SAFETY: verified offsets inside the mapped image, before any title thread runs.
            match places.iter().try_for_each(|at| unsafe { victory_loader::patch(start + at, &HALF, &FULL) }) {
                Ok(()) => tracing::info!("reflections: full detail enabled at every quality level"),
                Err(e) => tracing::warn!("reflections: full detail not applied at every level: {e}"),
            }
        } else {
            tracing::warn!("reflections: unrecognized quality table, left unchanged");
        }
    }

    // Install the per-frame reflection hook whenever full-grid tracing (upscale bypass) or raw
    // reflections (`VICTORY_RAW_REFLECTIONS=1`) is requested.
    // SAFETY: bounds checked by `holds` against caller's mapped image.
    let hooks_ok = unsafe {
        frame_site_matches(base, size)
            && crate::patch_util::holds(base, size, UPSCALE_READ_AT, &UPSCALE_READ_BYTES)
            && crate::patch_util::holds(base, size, FILTERS_READ_AT, &FILTERS_READ_BYTES)
            && crate::patch_util::holds(base, size, SCREEN_SPACE_AT, &SCREEN_SPACE_BYTES)
            && crate::patch_util::within(size, UPSCALE, 1)
            && crate::patch_util::within(size, FILTERS, 4)
            && crate::patch_util::within(size, CUT, 1)
            && crate::patch_util::within(size, LIGHTING_QUALITY, 4)
    };
    if !hooks_ok {
        tracing::warn!("reflections: frame/upscale hook bytes differ, skipping upscale bypass and raw reflections");
        return;
    }
    REFLECTION_BASE.store(base, Ordering::Release);
    RAW_ASKED.store(want_raw, Ordering::Relaxed);
    let call_old: [u8; 5] = FRAME_BYTES[..5].try_into().expect("5-byte call");
    // SAFETY: verified retail sites in idle mapped image.
    let placed = unsafe {
        let ssr = if want_raw {
            crate::patch_util::call_near_stub(
                base + SCREEN_SPACE_AT,
                &SCREEN_SPACE_BYTES,
                &screen_space_stub(base),
            )
        } else {
            Ok(())
        };
        ssr.and_then(|()| {
            victory_loader::call_site(base + FRAME_AT, &call_old, reflection_frame as *const () as usize)
                .map_err(|e| e.to_string())
        })
    };
    match placed {
        Ok(()) => tracing::info!(
            full_grid = want_full,
            raw = want_raw,
            "reflections: full-grid upscale bypass{} enabled",
            if want_raw { " and raw reflections (SSR off, filters 0)" } else { "" }
        ),
        Err(error) => tracing::warn!(%error, "reflections: per-frame reflection hook not installed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> [u8; SIZE] {
        let mut table = [0xa5; SIZE];
        for (row, values) in SHIPPED.iter().enumerate() {
            for range in RANGES {
                for (word, value) in values.iter().enumerate() {
                    let at = row * ROW + range + word * 4;
                    table[at..at + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
        table
    }

    #[test]
    fn only_the_three_empty_ultra_ranges_change() {
        let mut table = fixture();
        let old = table;
        assert!(repair(&mut table));
        for offset in 0..SIZE {
            let expected = if (0x380..0x3b0).contains(&offset) {
                old[offset - 2 * ROW]
            } else {
                old[offset]
            };
            assert_eq!(table[offset], expected);
        }
        for range in RANGES {
            let at = 3 * ROW + range;
            let read = |i: usize| f32::from_le_bytes(table[i..i + 4].try_into().unwrap());
            assert_eq!((read(at + 4) - read(at)).recip(), 4.0);
        }
        let repaired = table;
        assert!(!repair(&mut table));
        assert_eq!(table, repaired);
    }

    #[test]
    fn unexpected_or_truncated_tables_remain_intact() {
        let mut table = fixture();
        assert!(!repair(&mut table[..SIZE - 1]));
        assert_eq!(table, fixture());
        for row in 0..4 {
            for range in RANGES {
                let mut table = fixture();
                table[row * ROW + range + 15] ^= 0x80;
                let before = table;
                assert!(!repair(&mut table));
                assert_eq!(table, before);
            }
        }
    }

    #[test]
    fn frame_site_matcher_accepts_stock_and_nop_patched_tail() {
        assert!(matches_frame_bytes(&FRAME_BYTES));
        let mut nopped = FRAME_BYTES;
        nopped[16..22].copy_from_slice(&FRAME_TAIL_NOP);
        assert!(matches_frame_bytes(&nopped));
        let mut bad_tail = FRAME_BYTES;
        bad_tail[16] ^= 0xFF;
        assert!(!matches_frame_bytes(&bad_tail));
        let mut bad_head = FRAME_BYTES;
        bad_head[0] = 0x90;
        assert!(!matches_frame_bytes(&bad_head));
        assert!(!matches_frame_bytes(&FRAME_BYTES[..21]));
    }
}
