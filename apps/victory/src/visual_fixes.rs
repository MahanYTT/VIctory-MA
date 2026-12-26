//! Visual fidelity hooks for retail `1.0.2.1`:
//!
//! 1. **`cull_area`**: computes the cull view's four far frustum corners in `f64`
//!    (`+0xA1_C6C9..+0xA1_C914` calling `+0x55C_A220`), eliminating the ~200-unit
//!    `f32` matrix-inversion jitter that caused nearby foliage/props to pop out for
//!    single frames while the camera stood still.
//! 2. **`photo_flash`**: defers the phone camera's photo copy (`+0x17C_1B25`) while
//!    the shutter flash alpha (`[rdi + 0x10FEC]`) is still above `0.004`, fixing
//!    washed-out photos at frame rates above 30 FPS.
//! 3. **`phone_exposure`**: prevents the phone timecycle modifier (`0x89FC_4A95`)
//!    from resetting the auto-exposure history counter (`+0x765_9800`) when opening
//!    or closing the phone, removing the half-stop brightness jump.
//! 4. **`glass_scene`**: fixes the pass-type test at `+0x20_5046` so pass types
//!    `0xB` and `0x2B` keep the real quarter-size scene copy and depth bound for
//!    glass refraction instead of overwriting them with the title's black default.
//! 5. **`hdr_calibration`**: holds a saved startup profile's pending settings
//!    apply until renderer init stage 2 has registered its HDR calibration
//!    listener (and clamps saved peak nits to the DXGI display peak), fixing the
//!    cold-launch HDR calibration race.
//!
//! Controlled by `VICTORY_VISUAL_FIXES` (default ON for items 1–3),
//! `VICTORY_GLASS_SCENE` (default ON for item 4), and
//! `VICTORY_HDR_CALIBRATION_SYNC` (default ON when HDR10 is active for item 5).

use crate::patch_util::{env_enabled_by_default, is_retail_1021};

/// Returns true while `hdr_calibration` is holding a startup profile block
/// pending renderer init stage 2.
pub(crate) fn hdr_calibration_holding() -> bool {
    hdr_calibration::holding()
}

/// Re-raises `SettingsManager::pending_flag` after `SettingsManager::update`
/// when `hdr_calibration` deferred the pending apply in that update.
pub(crate) fn hdr_calibration_after_update(manager: usize) {
    hdr_calibration::after_update(manager);
}

/// Installs the visual fidelity bundle on the verified retail `1.0.2.1` image.
///
/// # Safety
/// `base..base + size` must be the mapped title image for `hash`, stay mapped for
/// the process lifetime, and no title thread may be executing yet.
pub unsafe fn install(hash: &str, base: usize, size: usize) {
    if !is_retail_1021(hash) {
        tracing::debug!("visual fixes: unavailable for this build");
        return;
    }
    if env_enabled_by_default("VICTORY_VISUAL_FIXES") {
        // SAFETY: forwarded from caller; each helper verifies bounds and bytes/hashes.
        unsafe {
            cull_area::apply(base, size);
            photo_flash::apply(base, size);
            phone_exposure::install(base, size);
        }
    } else {
        tracing::info!("visual fixes: cull_area/photo_flash/phone_exposure disabled by VICTORY_VISUAL_FIXES=0");
    }
    if env_enabled_by_default("VICTORY_GLASS_SCENE") {
        // SAFETY: forwarded from caller.
        unsafe {
            glass_scene::apply(base, size);
        }
    } else {
        tracing::info!("visual fixes: glass_scene disabled by VICTORY_GLASS_SCENE=0");
    }
    if env_enabled_by_default("VICTORY_HDR_CALIBRATION_SYNC") {
        if let Some([_, max_nits, _]) = victory_gpu::hdr::display_info() {
            // SAFETY: forwarded from caller; cooperates with `hooks::settings` detour.
            unsafe {
                hdr_calibration::install(base, size, max_nits.round().clamp(100.0, 10_000.0) as u32);
            }
        }
    } else {
        tracing::info!("visual fixes: hdr_calibration disabled by VICTORY_HDR_CALIBRATION_SYNC=0");
    }
}

/// 1. Double-precision cull-view frustum far corners (`+0x55C_A220`).
mod cull_area {
    use std::cell::UnsafeCell;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::patch_util::{holds, matches_blake3};

    const CORNER_FN_AT: usize = 0x55C_A220;
    const CORNER_FN_LEN: usize = 104;
    const CORNER_FN_BLAKE3: &str =
        "87b2f046d89d046c0caa5a5ff8e72c5799411d9e42f6f70224ff20db2eec24b6";
    /// Short 7-byte prologue anchor (`sub rsp, 0x88`).
    const CORNER_FN_HEAD: [u8; 7] = [0x48, 0x81, 0xEC, 0x88, 0x00, 0x00, 0x00];

    const CALLS: [(usize, [u8; 5]); 8] = [
        (0xA1_C6C9, [0xE8, 0x52, 0xDB, 0xBA, 0x04]),
        (0xA1_C6E6, [0xE8, 0x35, 0xDB, 0xBA, 0x04]),
        (0xA1_C703, [0xE8, 0x18, 0xDB, 0xBA, 0x04]),
        (0xA1_C720, [0xE8, 0xFB, 0xDA, 0xBA, 0x04]),
        (0xA1_C8AB, [0xE8, 0x70, 0xD9, 0xBA, 0x04]),
        (0xA1_C8CD, [0xE8, 0x4E, 0xD9, 0xBA, 0x04]),
        (0xA1_C8EF, [0xE8, 0x2C, 0xD9, 0xBA, 0x04]),
        (0xA1_C914, [0xE8, 0x07, 0xD9, 0xBA, 0x04]),
    ];

    const CAMERA: usize = 0x40;
    const PROJECTION: usize = 0x80;
    const VIEWPORT: usize = 0x200;

    type CornerFn = unsafe extern "system" fn(*const u8, f32, f32, *mut [f32; 4], *mut [f32; 4]);
    static CORNER_FN: AtomicUsize = AtomicUsize::new(0);

    type Matrix = [[f64; 4]; 4];

    fn widened(m: &[f32; 16]) -> Matrix {
        std::array::from_fn(|r| std::array::from_fn(|c| f64::from(m[r * 4 + c])))
    }

    fn product(a: &Matrix, b: &Matrix) -> Matrix {
        std::array::from_fn(|r| std::array::from_fn(|c| (0..4).map(|k| a[r][k] * b[k][c]).sum()))
    }

    fn inverse(m: &Matrix) -> Option<Matrix> {
        let mut a = *m;
        let mut inv: Matrix =
            std::array::from_fn(|r| std::array::from_fn(|c| if r == c { 1.0 } else { 0.0 }));
        for col in 0..4 {
            let pivot = (col..4).max_by(|&x, &y| a[x][col].abs().total_cmp(&a[y][col].abs()))?;
            a.swap(pivot, col);
            inv.swap(pivot, col);
            let d = a[col][col];
            if d == 0.0 || !d.is_finite() {
                return None;
            }
            if (1e-150..=1e150).contains(&d.abs()) {
                let inv_d = 1.0 / d;
                for c in col..4 {
                    a[col][c] *= inv_d;
                }
                for c in 0..4 {
                    inv[col][c] *= inv_d;
                }
            } else {
                for c in col..4 {
                    a[col][c] /= d;
                }
                for c in 0..4 {
                    inv[col][c] /= d;
                }
            }
            for r in 0..4 {
                if r == col {
                    continue;
                }
                let k = a[r][col];
                for c in col..4 {
                    a[r][c] -= k * a[col][c];
                }
                for c in 0..4 {
                    inv[r][c] -= k * inv[col][c];
                }
            }
        }
        Some(inv)
    }

    #[derive(Clone, Copy)]
    struct CacheEntry {
        valid: bool,
        cam: [u32; 16],
        proj: [u32; 16],
        vp: [u32; 16],
        inv: Option<Matrix>,
    }

    const EMPTY_ENTRY: CacheEntry = CacheEntry {
        valid: false,
        cam: [0; 16],
        proj: [0; 16],
        vp: [0; 16],
        inv: None,
    };

    thread_local! {
        static INV_CACHE: UnsafeCell<[CacheEntry; 4]> = const { UnsafeCell::new([EMPTY_ENTRY; 4]) };
    }

    #[inline(always)]
    fn bits16(m: &[f32; 16]) -> [u32; 16] {
        m.map(f32::to_bits)
    }

    #[inline(always)]
    fn matches_bits(m: &[f32; 16], bits: &[u32; 16]) -> bool {
        m.iter().zip(bits).all(|(&x, &b)| x.to_bits() == b)
    }

    #[inline(always)]
    fn eval_far(from_viewport: &Matrix, x: f32, y: f32) -> Option<[f32; 4]> {
        let at = [f64::from(x), f64::from(y), 1.0, 1.0];
        let h: [f64; 4] = std::array::from_fn(|c| (0..4).map(|k| at[k] * from_viewport[k][c]).sum());
        if h[3] == 0.0 || !h.iter().all(|v| v.is_finite()) {
            return None;
        }
        let inv_w = 1.0 / h[3];
        Some([
            (h[0] * inv_w) as f32,
            (h[1] * inv_w) as f32,
            (h[2] * inv_w) as f32,
            1.0,
        ])
    }

    pub(super) fn far_point(
        camera: &[f32; 16],
        projection: &[f32; 16],
        viewport: &[f32; 16],
        x: f32,
        y: f32,
    ) -> Option<[f32; 4]> {
        INV_CACHE
            .try_with(|cell| {
                // SAFETY: `INV_CACHE` is thread-local and `far_point` is non-reentrant.
                let cache = unsafe { &mut *cell.get() };
                for i in 0..cache.len() {
                    if cache[i].valid
                        && matches_bits(camera, &cache[i].cam)
                        && matches_bits(projection, &cache[i].proj)
                        && matches_bits(viewport, &cache[i].vp)
                    {
                        if i > 0 {
                            cache.swap(0, i);
                        }
                        return cache[0].inv.as_ref().and_then(|inv| eval_far(inv, x, y));
                    }
                }
                let to_viewport = product(
                    &product(&widened(camera), &widened(projection)),
                    &widened(viewport),
                );
                let inv = inverse(&to_viewport);
                cache.rotate_right(1);
                cache[0] = CacheEntry {
                    valid: true,
                    cam: bits16(camera),
                    proj: bits16(projection),
                    vp: bits16(viewport),
                    inv,
                };
                cache[0].inv.as_ref().and_then(|m| eval_far(m, x, y))
            })
            .unwrap_or_else(|_| {
                let to_viewport = product(
                    &product(&widened(camera), &widened(projection)),
                    &widened(viewport),
                );
                inverse(&to_viewport).as_ref().and_then(|m| eval_far(m, x, y))
            })
    }

    unsafe extern "system" fn corner(
        slot: *const u8,
        x: f32,
        y: f32,
        near: *mut [f32; 4],
        far: *mut [f32; 4],
    ) {
        let fn_addr = CORNER_FN.load(Ordering::Relaxed);
        if fn_addr == 0 {
            return;
        }
        // SAFETY: verified title corner function called with the caller's exact arguments.
        let title = unsafe { std::mem::transmute::<usize, CornerFn>(fn_addr) };
        // SAFETY: as above.
        unsafe { title(slot, x, y, near, far) };
        // SAFETY: slot matrices just read by `title`.
        let matrix = |at: usize| unsafe { std::ptr::read_unaligned(slot.add(at).cast::<[f32; 16]>()) };
        if let Some(point) = far_point(&matrix(CAMERA), &matrix(PROJECTION), &matrix(VIEWPORT), x, y) {
            // SAFETY: `far` was just written by `title`.
            unsafe { std::ptr::write_unaligned(far, point) };
        }
    }

    pub(super) unsafe fn apply(base: usize, size: usize) {
        // SAFETY: bounds checked by helpers against caller's mapped image.
        let ok = unsafe {
            holds(base, size, CORNER_FN_AT, &CORNER_FN_HEAD)
                && matches_blake3(base, size, CORNER_FN_AT, CORNER_FN_LEN, CORNER_FN_BLAKE3)
                && CALLS.iter().all(|&(at, call)| holds(base, size, at, &call))
        };
        if !ok {
            tracing::warn!("cull area: retail bytes differ, far corners left to title");
            return;
        }
        CORNER_FN.store(base + CORNER_FN_AT, Ordering::Release);
        for (at, call) in CALLS {
            // SAFETY: verified direct call site in idle mapped image.
            if let Err(error) =
                unsafe { victory_loader::call_site(base + at, &call, corner as *const () as usize) }
            {
                tracing::warn!(%error, at = format_args!("+{at:#x}"), "cull area: call site failed");
                return;
            }
        }
        tracing::info!("cull area: far corners computed in double precision");
    }
}

/// 2. Phone camera shutter flash wait at >30 FPS (`+0x17C_1B25`).
mod photo_flash {
    use std::sync::atomic::AtomicU32;

    use crate::patch_util::{absolute_jump, call_near_stub, holds};

    const FLASH_LOAD_AT: usize = 0x17C_1AA2;
    const FLASH_LOAD_BYTES: [u8; 8] = [0xC5, 0xF8, 0x28, 0x87, 0xE0, 0x0F, 0x01, 0x00];
    const COPY_CALL_AT: usize = 0x17C_1B25;
    const COPY_CALL_BYTES: [u8; 5] = [0xE8, 0xA6, 0xE9, 0x0F, 0x01];
    const COPY_TARGET: usize = 0x28C_04D0;
    const FLASH_ALPHA: i32 = 0x10FEC;
    const FADED: f32 = 0.004;
    const MOST_FRAMES: u32 = 45;

    static HELD_FRAMES: AtomicU32 = AtomicU32::new(0);

    fn build_stub(copy_target: usize, held: *mut u32) -> Vec<u8> {
        let held_addr = held as usize as u64;
        let mut code = Vec::with_capacity(64);
        code.extend([0x8B, 0x87]); // mov eax, [rdi + FLASH_ALPHA]
        code.extend(FLASH_ALPHA.to_le_bytes());
        code.push(0x3D); // cmp eax, FADED.to_bits()
        code.extend(FADED.to_bits().to_le_bytes());
        code.extend([0x7E, 0x15]); // jle faded
        code.extend([0x48, 0xB8]); // movabs rax, &HELD_FRAMES
        code.extend(held_addr.to_le_bytes());
        code.extend([0xFF, 0x00]); // inc dword [rax]
        code.extend([0x81, 0x38]); // cmp dword [rax], MOST_FRAMES
        code.extend(MOST_FRAMES.to_le_bytes());
        code.extend([0x73, 0x01]); // jae faded
        code.push(0xC3); // ret (defer photo copy one frame)
        // faded:
        code.extend([0x48, 0xB8]); // movabs rax, &HELD_FRAMES
        code.extend(held_addr.to_le_bytes());
        code.extend([0xC7, 0x00, 0, 0, 0, 0]); // mov dword [rax], 0
        code.extend(absolute_jump(copy_target));
        code
    }

    pub(super) unsafe fn apply(base: usize, size: usize) {
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        let ok = unsafe {
            holds(base, size, FLASH_LOAD_AT, &FLASH_LOAD_BYTES)
                && holds(base, size, COPY_CALL_AT, &COPY_CALL_BYTES)
        };
        if !ok {
            tracing::warn!("photo flash: retail bytes differ, skipped");
            return;
        }
        let stub = build_stub(base + COPY_TARGET, HELD_FRAMES.as_ptr());
        // SAFETY: verified direct call at `+0x17C_1B25`; stub either returns cleanly (deferring
        // the copy) or tail-jumps to `+0x28C_04D0` preserving all registers/arguments.
        match unsafe { call_near_stub(base + COPY_CALL_AT, &COPY_CALL_BYTES, &stub) } {
            Ok(()) => tracing::info!(
                site = format_args!("{COPY_CALL_AT:#x}"),
                "photo flash: phone photo copy deferred until shutter flash fades"
            ),
            Err(error) => tracing::warn!(%error, "photo flash: stub not placed"),
        }
    }
}

/// 3. Suppress auto-exposure history reset on phone timecycle modifier (`+0x3C2_3680`, `+0x3C3_5F40`).
mod phone_exposure {
    use std::sync::atomic::Ordering::{Acquire, Relaxed};
    use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize};

    use crate::patch_util::{holds, matches_fnv64, within};

    const SET: usize = 0x3C2_3680;
    const SET_HEAD: [u8; 6] = [0x48, 0x83, 0xEC, 0x28, 0x89, 0xCA];
    const CLEAR: usize = 0x3C3_5F40;
    const CLEAR_HEAD: [u8; 10] = [0x48, 0xB8, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x80, 0x3F];
    const COUNTER: usize = 0x765_9800;
    const SCRIPT_MODIFIER: usize = 0xAB4_BB04;
    const REQUEST: u32 = 3;
    const PHONE: u32 = 0x89FC_4A95;

    static ORIG_SET: AtomicUsize = AtomicUsize::new(0);
    static ORIG_CLEAR: AtomicUsize = AtomicUsize::new(0);
    static BASE: AtomicUsize = AtomicUsize::new(0);
    static PHONE_INDEX: AtomicI32 = AtomicI32::new(-1);

    pub(super) fn keep_counter(counter: &AtomicU32, phone: bool, call: impl FnOnce()) {
        let before = counter.load(Relaxed);
        call();
        if phone {
            let _ = counter.compare_exchange(REQUEST, before, Relaxed, Relaxed);
        }
    }

    fn is_phone(current: i32, phone: i32) -> bool {
        current >= 0 && current == phone
    }

    fn counter(base: usize) -> &'static AtomicU32 {
        // SAFETY: aligned u32 global inside mapped title image.
        unsafe { AtomicU32::from_ptr((base + COUNTER) as *mut u32) }
    }

    fn script_modifier(base: usize) -> i32 {
        // SAFETY: aligned i32 global inside mapped title image.
        unsafe { ((base + SCRIPT_MODIFIER) as *const i32).read_volatile() }
    }

    unsafe extern "system" fn set(hash: u32) -> u64 {
        // SAFETY: published by `detour` before hooking.
        let title = unsafe {
            std::mem::transmute::<usize, unsafe extern "system" fn(u32) -> u64>(
                ORIG_SET.load(Acquire),
            )
        };
        let base = BASE.load(Relaxed);
        let mut made = 0;
        keep_counter(counter(base), hash == PHONE, || {
            // SAFETY: original title function and argument.
            made = unsafe { title(hash) };
        });
        if hash == PHONE {
            PHONE_INDEX.store(script_modifier(base), Relaxed);
        }
        made
    }

    unsafe extern "system" fn clear() -> u64 {
        // SAFETY: published by `detour` before hooking.
        let title = unsafe {
            std::mem::transmute::<usize, unsafe extern "system" fn() -> u64>(
                ORIG_CLEAR.load(Acquire),
            )
        };
        let base = BASE.load(Relaxed);
        let phone = is_phone(script_modifier(base), PHONE_INDEX.load(Relaxed));
        let mut made = 0;
        keep_counter(counter(base), phone, || {
            // SAFETY: original title function.
            made = unsafe { title() };
        });
        made
    }

    pub(super) unsafe fn install(base: usize, size: usize) {
        let regions = [
            (SET, 0x30, 0x2ED4_31B6_379C_CEA2u64),
            (CLEAR, 0x2C, 0xAC2B_57C5_5CDE_C7C1u64),
            (0x5B7_D8F0, 7, 0x6479_7BED_5051_5227u64),
            (0x555_30A0, 0x1A5, 0x9E59_3AF1_0098_09ACu64),
        ];
        let globals_ok = within(size, COUNTER, 4) && within(size, SCRIPT_MODIFIER, 4);
        // SAFETY: bounds checked by helpers against caller's mapped image.
        let regions_ok = globals_ok
            && unsafe { holds(base, size, SET, &SET_HEAD) && holds(base, size, CLEAR, &CLEAR_HEAD) }
            && regions
                .iter()
                .all(|&(at, len, hash)| unsafe { matches_fnv64(base, size, at, len, hash) });
        if !regions_ok {
            tracing::warn!("phone exposure: retail bytes differ, skipped");
            return;
        }
        BASE.store(base, Relaxed);
        let hooks: [(usize, &[u8], usize, &AtomicUsize); 2] = [
            (SET, &SET_HEAD, set as *const () as usize, &ORIG_SET),
            (CLEAR, &CLEAR_HEAD, clear as *const () as usize, &ORIG_CLEAR),
        ];
        for (at, head, hook, original) in hooks {
            // SAFETY: verified position-independent prologues in idle mapped image.
            if let Err(error) = unsafe { victory_loader::detour(base + at, head, &[], hook, original) } {
                tracing::warn!(%error, "phone exposure: detour failed");
                return;
            }
        }
        tracing::info!("phone exposure: phone modifier preserves exposure easing");
    }
}

/// 4. Glass refraction scene-copy preservation on pass types `0xB` and `0x2B` (`+0x20_5046`).
mod glass_scene {
    use crate::patch_util::holds;

    const DEFAULT_TEST_AT: usize = 0x20_5046;
    /// `mov eax, esi; or eax, 0x20; cmp eax, 0x2B` before `je +0x20_533E`.
    const DEFAULT_TEST_OLD: [u8; 8] = [0x89, 0xF0, 0x83, 0xC8, 0x20, 0x83, 0xF8, 0x2B];
    /// `lea eax, [rsi-0xB]; and al, 0xDF; or al, dil` — zero iff pass type is `0xB`/`0x2B` AND `dil == 0`.
    const DEFAULT_TEST_KEEP: [u8; 8] = [0x8D, 0x46, 0xF5, 0x24, 0xDF, 0x40, 0x08, 0xF8];

    pub(super) unsafe fn apply(base: usize, size: usize) {
        // SAFETY: bounds checked by `holds` against caller's mapped image.
        if !unsafe { holds(base, size, DEFAULT_TEST_AT, &DEFAULT_TEST_OLD) } {
            tracing::warn!("glass scene: retail bytes differ at +0x205046, skipped");
            return;
        }
        // SAFETY: exact 8-byte three-instruction sequence replaced by equal-length test setting ZF.
        match unsafe {
            victory_loader::patch(base + DEFAULT_TEST_AT, &DEFAULT_TEST_OLD, &DEFAULT_TEST_KEEP)
        } {
            Ok(()) => tracing::info!(
                at = format_args!("{DEFAULT_TEST_AT:#x}"),
                "glass scene: preserved quarter-size scene copy and depth for glass refraction"
            ),
            Err(error) => tracing::warn!(%error, "glass scene: patch failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn title_like(c: [f32; 3]) -> ([f32; 16], [f32; 16], [f32; 16]) {
        let camera = [
            0.0, 1.0, 0.0, 0.0,
            -1.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            c[1], -c[0], -c[2], 1.0,
        ];
        let projection = [
            1.218_750_1, 0.0, 0.0, 0.0,
            0.0, 2.166_667, 0.0, 0.0,
            0.0, 0.0, -1.000_005, -1.0,
            0.0, 0.0, -0.050_000_25, 0.0,
        ];
        let viewport = [
            208.0, 0.0, 0.0, 0.0,
            0.0, -120.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            208.0, 120.0, 0.0, 1.0,
        ];
        (camera, projection, viewport)
    }

    #[test]
    fn f64_frustum_far_corners_match_analytic_far_plane() {
        let c = [-3805.496_f32, -6096.4756, 2592.5566];
        let (camera, projection, viewport) = title_like(c);
        let p = |i: usize| f64::from(projection[i]);
        let z = p(14) / (p(11) - p(10));
        let cases = [
            ("top left", 0.0, 0.0, -1.0, 1.0),
            ("top right", 416.0, 0.0, 1.0, 1.0),
            ("bottom right", 416.0, 240.0, 1.0, -1.0),
            ("bottom left", 0.0, 240.0, -1.0, -1.0),
        ];
        for (name, x, y, ndc_x, ndc_y) in cases {
            let seen = [ndc_x * -z / p(0), ndc_y * -z / p(5), z];
            let want = [
                f64::from(c[0]) + seen[1],
                f64::from(c[1]) - seen[0],
                f64::from(c[2]) + seen[2],
            ];
            let got = cull_area::far_point(&camera, &projection, &viewport, x, y)
                .expect("invertible view");
            for k in 0..3 {
                assert!(
                    (f64::from(got[k]) - want[k]).abs() < 0.01,
                    "case {name}: {got:?} vs {want:?}"
                );
            }
            assert_eq!(got[3], 1.0, "case {name}");
        }
    }

    #[test]
    fn phone_exposure_counter_restores_only_phone_modifier_reset() {
        let counter = AtomicU32::new(0);
        phone_exposure::keep_counter(&counter, true, || counter.store(3, Ordering::Relaxed));
        assert_eq!(counter.load(Ordering::Relaxed), 0);

        // Non-phone modifier keeps its 3-frame reset.
        phone_exposure::keep_counter(&counter, false, || counter.store(3, Ordering::Relaxed));
        assert_eq!(counter.load(Ordering::Relaxed), 3);

        // If a frame already decremented the counter to 2, leave it untouched.
        counter.store(0, Ordering::Relaxed);
        phone_exposure::keep_counter(&counter, true, || counter.store(2, Ordering::Relaxed));
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn hdr_calibration_clamp_only_copies_when_saved_exceeds_peak() {
        assert_eq!(hdr_calibration::clamped_peak(1500, 1000), Some(1000));
        assert_eq!(hdr_calibration::clamped_peak(800, 1000), None);
        assert_eq!(hdr_calibration::clamped_peak(1000, 1000), None);
    }
}

/// 5. HDR launch calibration race sync & display-peak clamping.
///
/// Cooperates with `hooks::settings` (which already owns the `0xCA_B420`
/// `SettingsManager::update` detour) so only a single detour is placed on
/// `0xCA_B420` in both normal and diagnostics builds.
mod hdr_calibration {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const FN_PENDING_APPLY_RVA: usize = 0x224_6720;
    const FN_RENDER_INIT_RVA: usize = 0x1E7_77E0;
    const FN_CALIBRATION_RVA: usize = 0x25F_3140;
    const RENDER_INIT_LISTENERS_STAGE: u32 = 2;
    const OFF_PENDING_FLAG: usize = 0x2488;
    const OFF_PENDING_BLOCK: usize = 0xF40;
    const OFF_HDR_CALIBRATION: usize = 0x484;
    const SETTINGS_BYTES: usize = 0x6F8;
    const HOLD_LIMIT: Duration = Duration::from_secs(20);

    static DISPLAY_PEAK: OnceLock<u32> = OnceLock::new();
    static ORIG_PENDING_APPLY: AtomicUsize = AtomicUsize::new(0);
    static ORIG_RENDER_INIT: AtomicUsize = AtomicUsize::new(0);
    static ORIG_CALIBRATION: AtomicUsize = AtomicUsize::new(0);
    static LISTENERS_READY: AtomicBool = AtomicBool::new(false);
    static HELD_SINCE: OnceLock<Instant> = OnceLock::new();
    static HELD_NOW: AtomicBool = AtomicBool::new(false);
    static HELD_APPLIED: AtomicBool = AtomicBool::new(false);

    pub(super) fn clamped_peak(saved: u32, peak: u32) -> Option<u32> {
        (saved > peak).then_some(peak)
    }

    pub(super) fn holding() -> bool {
        HELD_SINCE.get().is_some() && !LISTENERS_READY.load(Ordering::Acquire)
    }

    pub(super) fn after_update(manager: usize) {
        if HELD_NOW.swap(false, Ordering::AcqRel) && manager > 0x10000 {
            // SAFETY: `manager` is the title's SettingsManager checked in `hk_pending_apply`.
            unsafe { ((manager + OFF_PENDING_FLAG) as *mut u8).write_volatile(1) };
        }
    }

    fn pending_hdr(manager: usize) -> u32 {
        // SAFETY: `manager` is the title's SettingsManager whose pending block holds the field.
        unsafe { ((manager + OFF_PENDING_BLOCK + OFF_HDR_CALIBRATION) as *const u32).read_unaligned() }
    }

    unsafe extern "system" fn hk_pending_apply(manager: usize) -> u64 {
        // SAFETY: original `SettingsManager::pending_apply` trampoline.
        let orig: extern "system" fn(usize) -> u64 =
            unsafe { std::mem::transmute(ORIG_PENDING_APPLY.load(Ordering::Acquire)) };
        if manager <= 0x10000 {
            return orig(manager);
        }
        if LISTENERS_READY.load(Ordering::Acquire) {
            if HELD_SINCE.get().is_some() && !HELD_APPLIED.swap(true, Ordering::AcqRel) {
                tracing::info!(
                    hdr_calibration = pending_hdr(manager),
                    "HDR calibration: applying held startup settings after listener registration"
                );
            }
            return orig(manager);
        }
        let since = *HELD_SINCE.get_or_init(|| {
            tracing::info!(
                hdr_calibration = pending_hdr(manager),
                "HDR calibration: holding startup settings until renderer init stage 2 registers listeners"
            );
            Instant::now()
        });
        if since.elapsed() >= HOLD_LIMIT {
            LISTENERS_READY.store(true, Ordering::Release);
            tracing::warn!("HDR calibration: timed out waiting for renderer init; applying held settings");
            return orig(manager);
        }
        HELD_NOW.store(true, Ordering::Release);
        0
    }

    unsafe extern "system" fn hk_render_init(stage: u32) -> u64 {
        // SAFETY: original renderer staged init trampoline.
        let orig: extern "system" fn(u32) -> u64 =
            unsafe { std::mem::transmute(ORIG_RENDER_INIT.load(Ordering::Acquire)) };
        let result = orig(stage);
        if stage == RENDER_INIT_LISTENERS_STAGE && !LISTENERS_READY.swap(true, Ordering::AcqRel) {
            tracing::info!(
                held = HELD_SINCE.get().is_some(),
                "HDR calibration: renderer init stage 2 registered listeners"
            );
        }
        result
    }

    unsafe extern "system" fn hk_calibration(previous: usize, current: usize) {
        // SAFETY: original renderer HDR calibration listener trampoline.
        let apply: extern "system" fn(usize, usize) =
            unsafe { std::mem::transmute(ORIG_CALIBRATION.load(Ordering::Acquire)) };
        let Some(&peak) = DISPLAY_PEAK.get() else {
            return apply(previous, current);
        };
        if current <= 0x10000 {
            return apply(previous, current);
        }
        // SAFETY: `current` points to the 0x6F8-byte settings block passed by the manager.
        let saved = unsafe { ((current + OFF_HDR_CALIBRATION) as *const u32).read_unaligned() };
        let Some(clamped) = clamped_peak(saved, peak) else {
            return apply(previous, current);
        };
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            tracing::info!(saved, peak = clamped, "HDR calibration: clamping renderer peak to display capability");
        });
        let mut block = std::mem::MaybeUninit::<[u32; SETTINGS_BYTES / 4]>::uninit();
        // SAFETY: stack copy of the 0x6F8-byte settings block with clamped HDR peak field.
        unsafe {
            let copy = block.as_mut_ptr().cast::<u8>();
            std::ptr::copy_nonoverlapping(current as *const u8, copy, SETTINGS_BYTES);
            copy.add(OFF_HDR_CALIBRATION).cast::<u32>().write_unaligned(clamped);
            apply(previous, copy as usize);
        }
    }

    pub(super) unsafe fn install(base: usize, size: usize, display_peak_nits: u32) {
        if !crate::hooks::settings_update_hooked() {
            tracing::debug!("HDR calibration: SettingsManager::update not hooked; skipping launch hold");
            return;
        }
        let _ = DISPLAY_PEAK.set(display_peak_nits);
        let hooks: [(&str, usize, &[u8], usize, &AtomicUsize); 3] = [
            (
                "SettingsManager pending apply",
                FN_PENDING_APPLY_RVA,
                &[0x80, 0xB9, 0x8B, 0x24, 0x00, 0x00, 0x00],
                hk_pending_apply as *const () as usize,
                &ORIG_PENDING_APPLY,
            ),
            (
                "renderer init",
                FN_RENDER_INIT_RVA,
                &[0x41, 0x56, 0x56, 0x57, 0x53],
                hk_render_init as *const () as usize,
                &ORIG_RENDER_INIT,
            ),
            (
                "renderer HDR calibration",
                FN_CALIBRATION_RVA,
                &[0x56, 0x48, 0x83, 0xEC, 0x20, 0x8B, 0x82, 0x90, 0x04, 0x00, 0x00],
                hk_calibration as *const () as usize,
                &ORIG_CALIBRATION,
            ),
        ];
        for (name, rva, displaced, hook, original) in hooks {
            let placed = if rva + displaced.len() > size {
                Err(victory_loader::DetourError::OtherCode(base + rva))
            } else {
                // SAFETY: verified function prologue inside mapped image before title threads start.
                unsafe { victory_loader::detour(base + rva, displaced, &[], hook, original) }
            };
            if let Err(error) = placed {
                if rva == FN_CALIBRATION_RVA {
                    tracing::warn!(%error, "HDR calibration: display peak clamp not hooked");
                    return;
                }
                LISTENERS_READY.store(true, Ordering::Release);
                tracing::warn!(name, %error, "HDR calibration: launch hold not installed");
                return;
            }
        }
        tracing::info!(
            display_peak_nits,
            "HDR calibration: holding saved launch profile until renderer init stage 2"
        );
    }
}
