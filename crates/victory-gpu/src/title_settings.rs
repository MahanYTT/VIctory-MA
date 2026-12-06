//! Live bridge to the title's `0x6F8`-byte `SettingsManager` block and
//! streamed-texture mip-band selector (`gamingwithhomie/larp` b76c36c,
//! `crates/larp-game/src/settings.rs`, `crates/larp-hle/src/settings.rs`,
//! GPL-3.0-or-later).
//!
//! - Automatically zeroes `graphics.taa` (`+0x4CC`) when an external upscaler
//!   (`DLSS`, `PC FSR`, or `DittoSR`) is active unless `VICTORY_KEEP_GAME_TAA=1`
//!   or `VICTORY_GAME_TAA` overrides it, eliminating double-TAA blur and saving
//!   a full-screen post pass every frame.
//! - Applies configured `VICTORY_GAME_*` quality settings at boot (`applying`)
//!   and live in-game on the next frame (`asking` -> `vtable + set_slot`)
//!   whenever changed in the F1 menu (`set_live_env`).
//! - Controls `VICTORY_TEXTURE_DROP` (`0` = full, `1` = 1 mip down, `2` = 2 mips
//!   down) read by the `stream_band` hook.

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Byte size of the title's `SettingsManager` block.
pub const BLOCK_SIZE: usize = 0x6F8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Bool,
    U32,
    I32,
    F32,
}

#[derive(Clone, Copy, Debug)]
pub struct TitleField {
    pub env: &'static str,
    pub at: usize,
    pub kind: FieldKind,
}

/// Curated title graphics & engine fields inside the `0x6F8` settings block.
pub const FIELDS: &[TitleField] = &[
    TitleField { env: "VICTORY_GAME_TAA", at: 0x4CC, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_RENDER_SCALE", at: 0x594, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_MOTION_BLUR", at: 0x56C, kind: FieldKind::Bool },
    TitleField { env: "VICTORY_GAME_MOTION_BLUR_LIMIT", at: 0x570, kind: FieldKind::F32 },
    TitleField { env: "VICTORY_GAME_MOTION_BLUR_SCALE", at: 0x574, kind: FieldKind::F32 },
    TitleField { env: "VICTORY_GAME_GAMMA", at: 0x490, kind: FieldKind::U32 },
    TitleField { env: "VICTORY_GAME_SYNC_INTERVAL", at: 0x664, kind: FieldKind::U32 },
    TitleField { env: "VICTORY_GAME_SUN_SHADOWS", at: 0x4A0, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_GI", at: 0x4A8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_LIGHTING", at: 0x4B4, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_LOCAL_SHADOWS", at: 0x4B8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_MIRRORS", at: 0x4BC, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_PARTICLES", at: 0x4C0, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_REFLECTIONS", at: 0x4C4, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_SSS", at: 0x4C8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_TESSELLATION", at: 0x4D0, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_VOLUMETRICS", at: 0x4D8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_WATER", at: 0x4DC, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_ASYNC_COMPUTE", at: 0x4F0, kind: FieldKind::Bool },
    TitleField { env: "VICTORY_GAME_BVH_QUALITY", at: 0x4F8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_DECALS", at: 0x500, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_DEEP_SURFACE", at: 0x508, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_GRASS_LOD", at: 0x518, kind: FieldKind::F32 },
    TitleField { env: "VICTORY_GAME_LOD_SCALE", at: 0x524, kind: FieldKind::F32 },
    TitleField { env: "VICTORY_GAME_SMALL_CULL", at: 0x55C, kind: FieldKind::F32 },
    TitleField { env: "VICTORY_GAME_POM", at: 0x584, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_RT_SUN_SHADOWS", at: 0x588, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_RT_LOCAL_SHADOWS", at: 0x58C, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_RT_MOVING_SHADOWS", at: 0x591, kind: FieldKind::Bool },
    TitleField { env: "VICTORY_GAME_SOFT_SHADOWS", at: 0x5AC, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_SSRO_SAMPLES", at: 0x5B8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_TREES", at: 0x5C8, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_IMPOSTERS", at: 0x5D0, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_VEHICLE_LOD", at: 0x5D4, kind: FieldKind::F32 },
    TitleField { env: "VICTORY_GAME_VEHICLE_HD", at: 0x5DC, kind: FieldKind::I32 },
    TitleField { env: "VICTORY_GAME_WATER_SSR", at: 0x5F8, kind: FieldKind::Bool },
    TitleField { env: "VICTORY_GAME_VRS", at: 0x619, kind: FieldKind::Bool },
    TitleField { env: "VICTORY_GAME_MIP_BIAS", at: 0x620, kind: FieldKind::F32 },
];

#[derive(Clone, Copy)]
pub struct ManagerLayout {
    pub current_at: usize,
    pub pending_flag_at: usize,
    pub restart_flag_at: usize,
    pub set_slot: usize,
}

struct EntryState {
    field: &'static TitleField,
    /// `None` = leave at title's own value.
    wanted: Option<f64>,
    queued: Option<Option<f64>>,
    title_default: Option<f64>,
}

struct RuntimeState {
    entries: Vec<EntryState>,
    keep_game_taa: bool,
    keep_taa_queued: bool,
    external_upscaler: bool,
    layout: Option<ManagerLayout>,
    live: bool,
    first_applied: bool,
}

static STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
static QUEUED: AtomicBool = AtomicBool::new(false);
static TEXTURE_DROP: AtomicU32 = AtomicU32::new(u32::MAX);
static EXTERNAL_UPSCALER: AtomicBool = AtomicBool::new(false);

fn parse_texture_drop(val: &str) -> u32 {
    match val.trim() {
        "1" => 1,
        "2" => 2,
        _ => 0,
    }
}

/// Streamed-texture mip drop (`0`..=`2`, `VICTORY_TEXTURE_DROP`).
#[inline]
pub fn texture_drop() -> u32 {
    let cur = TEXTURE_DROP.load(Ordering::Relaxed);
    if cur != u32::MAX {
        return cur;
    }
    let init = std::env::var("VICTORY_TEXTURE_DROP")
        .ok()
        .map_or(0, |v| parse_texture_drop(&v));
    let _ = TEXTURE_DROP.compare_exchange(u32::MAX, init, Ordering::Relaxed, Ordering::Relaxed);
    TEXTURE_DROP.load(Ordering::Relaxed).min(2)
}

pub fn set_texture_drop(drop_levels: u32) {
    TEXTURE_DROP.store(drop_levels.min(2), Ordering::Relaxed);
}

pub fn set_external_upscaler_active(active: bool) {
    EXTERNAL_UPSCALER.store(active, Ordering::Release);
    if let Some(m) = STATE.get() {
        let mut s = m.lock().unwrap_or_else(|e| e.into_inner());
        if s.external_upscaler != active {
            s.external_upscaler = active;
            s.keep_taa_queued = true;
            QUEUED.store(true, Ordering::Release);
        }
    }
}

pub fn external_upscaler_active() -> bool {
    EXTERNAL_UPSCALER.load(Ordering::Acquire)
}

pub fn parse_field_value(kind: FieldKind, raw: &str) -> Option<Option<f64>> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    match kind {
        FieldKind::Bool => match t.to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => Some(Some(1.0)),
            "0" | "off" | "false" | "no" => Some(Some(0.0)),
            _ => None,
        },
        FieldKind::U32 | FieldKind::I32 | FieldKind::F32 => {
            let v = t.parse::<f64>().ok().filter(|v| v.is_finite())?;
            Some(Some(v))
        }
    }
}

fn parse_keep_taa(raw: &str) -> bool {
    matches!(raw.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
}

fn state() -> &'static Mutex<RuntimeState> {
    STATE.get_or_init(|| {
        let keep_game_taa = std::env::var("VICTORY_KEEP_GAME_TAA")
            .ok()
            .is_some_and(|v| parse_keep_taa(&v));
        let entries = FIELDS
            .iter()
            .map(|field| {
                let wanted = std::env::var(field.env)
                    .ok()
                    .and_then(|v| parse_field_value(field.kind, &v))
                    .flatten();
                EntryState {
                    field,
                    wanted,
                    queued: None,
                    title_default: None,
                }
            })
            .collect();
        Mutex::new(RuntimeState {
            entries,
            keep_game_taa,
            keep_taa_queued: false,
            external_upscaler: EXTERNAL_UPSCALER.load(Ordering::Acquire),
            layout: None,
            live: false,
            first_applied: false,
        })
    })
}

/// Registers the hooked `SettingsManager` offsets before title threads start.
pub fn mark_hooked(layout: ManagerLayout, live: bool) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.layout = Some(layout);
    s.live = live;
}

/// Updates a live title setting or `VICTORY_TEXTURE_DROP` / `VICTORY_KEEP_GAME_TAA`
/// from the F1 menu (`menu.rs`). Returns `true` if recognized as a live setting.
pub fn set_live_env(var: &str, val: &str) -> bool {
    match var {
        "VICTORY_TEXTURE_DROP" => {
            set_texture_drop(parse_texture_drop(val));
            return true;
        }
        "VICTORY_HDR_PAPER_WHITE" => {
            if val.trim().is_empty() {
                crate::hdr::set_paper_white(150.0);
                return true;
            }
            if let Ok(nits) = val.trim().parse::<f32>() {
                crate::hdr::set_paper_white(nits);
                return true;
            }
            return false;
        }
        "VICTORY_HUD_PLACEMENT" => {
            let edges = matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "edges" | "edge");
            crate::hud_layout::set_placement_edges(edges);
            return true;
        }
        "VICTORY_HUD_SCALE" => {
            if val.trim().is_empty() {
                crate::hud_layout::set_scale(1.0);
                return true;
            }
            if let Ok(scale) = val.trim().parse::<f32>() {
                crate::hud_layout::set_scale(scale);
                return true;
            }
            return false;
        }
        "VICTORY_REFLEX_SLEEP" => {
            #[cfg(windows)]
            {
                crate::streamline::set_reflex_sleep(val);
            }
            return true;
        }
        _ => {}
    }
    if var == "VICTORY_KEEP_GAME_TAA" {
        let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
        s.keep_game_taa = parse_keep_taa(val);
        s.keep_taa_queued = true;
        if s.live {
            QUEUED.store(true, Ordering::Release);
        }
        return true;
    }
    if !var.starts_with("VICTORY_GAME_") {
        return false;
    }
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let live = s.live;
    if let Some(entry) = s.entries.iter_mut().find(|e| e.field.env == var)
        && let Some(parsed) = parse_field_value(entry.field.kind, val)
    {
        entry.wanted = parsed;
        entry.queued = Some(parsed);
        if live {
            QUEUED.store(true, Ordering::Release);
        }
        return true;
    }
    false
}

/// Effective value written for `env` when `explicit` is configured (`None` = default).
pub fn effective_value(
    env: &str,
    explicit: Option<f64>,
    external_upscaler: bool,
    keep_game_taa: bool,
) -> Option<f64> {
    if explicit.is_some() {
        return explicit;
    }
    if env == "VICTORY_GAME_TAA" && external_upscaler && !keep_game_taa {
        return Some(0.0);
    }
    None
}

unsafe fn read_field(block: *const u8, at: usize, kind: FieldKind) -> f64 {
    // SAFETY: `at` lies inside the `0x6F8`-byte settings block.
    unsafe {
        let p = block.add(at);
        match kind {
            FieldKind::Bool => f64::from(p.read()),
            FieldKind::U32 => f64::from(p.cast::<u32>().read_unaligned()),
            FieldKind::I32 => f64::from(p.cast::<i32>().read_unaligned()),
            FieldKind::F32 => f64::from(p.cast::<f32>().read_unaligned()),
        }
    }
}

unsafe fn write_field(block: *mut u8, at: usize, kind: FieldKind, val: f64) {
    // SAFETY: `at` lies inside the writable `0x6F8`-byte settings block.
    unsafe {
        let p = block.add(at);
        match kind {
            FieldKind::Bool => p.write(u8::from(val != 0.0)),
            FieldKind::U32 => p.cast::<u32>().write_unaligned(val as u32),
            FieldKind::I32 => p.cast::<i32>().write_unaligned(val as i32),
            FieldKind::F32 => p.cast::<f32>().write_unaligned(val as f32),
        }
    }
}

/// Called at entry to `frame_settings_mgr_apply(manager, block, flag)`.
///
/// # Safety
/// `block` must point to a writable `BLOCK_SIZE`-byte title settings block.
pub unsafe fn applying(block: *mut u8) {
    if block.is_null() {
        return;
    }
    let _ = texture_drop();
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let first = !s.first_applied;
    s.first_applied = true;
    let ext = s.external_upscaler || EXTERNAL_UPSCALER.load(Ordering::Acquire);
    let keep_taa = s.keep_game_taa;
    let mut applied_count = 0usize;
    for entry in &mut s.entries {
        // SAFETY: `entry.field.at` < `BLOCK_SIZE`.
        let was = unsafe { read_field(block, entry.field.at, entry.field.kind) };
        match effective_value(entry.field.env, entry.wanted, ext, keep_taa) {
            None => {
                entry.title_default = Some(was);
            }
            Some(v) => {
                if first || entry.title_default.is_none() {
                    entry.title_default = Some(was);
                }
                // SAFETY: `entry.field.at` < `BLOCK_SIZE` on writable `block`.
                unsafe { write_field(block, entry.field.at, entry.field.kind, v) };
                applied_count += 1;
            }
        }
    }
    if first && applied_count > 0 {
        tracing::info!(
            applied = applied_count,
            bypass_taa = ext && !keep_taa,
            "title settings: applied overrides on initial SettingsManager block"
        );
    }
}

/// Called at entry to `frame_settings_mgr_needs_update(manager)`.
///
/// # Safety
/// `manager` must be the title's live `SettingsManager` instance.
pub unsafe fn asking(manager: usize) {
    if manager == 0 || !QUEUED.load(Ordering::Acquire) {
        return;
    }
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(layout) = s.layout else { return };
    // SAFETY: reading pending/restart flag bytes inside `manager`.
    let busy = unsafe {
        ((manager + layout.pending_flag_at) as *const u8).read() != 0
            || ((manager + layout.restart_flag_at) as *const u8).read() != 0
    };
    if busy {
        return;
    }
    let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
    let block = copy.as_mut_ptr().cast::<u8>();
    // SAFETY: copying the manager's `0x6F8`-byte current block on the manager thread.
    unsafe {
        std::ptr::copy_nonoverlapping((manager + layout.current_at) as *const u8, block, BLOCK_SIZE);
    }
    let ext = s.external_upscaler || EXTERNAL_UPSCALER.load(Ordering::Acquire);
    let keep_taa = s.keep_game_taa;
    let force_taa = std::mem::take(&mut s.keep_taa_queued);
    let mut changed_any = false;
    for entry in &mut s.entries {
        let is_taa = entry.field.env == "VICTORY_GAME_TAA" && force_taa;
        let Some(next) = entry.queued.take().or_else(|| is_taa.then_some(entry.wanted)) else {
            continue;
        };
        entry.wanted = next;
        if let Some(v) = effective_value(entry.field.env, next, ext, keep_taa).or(entry.title_default) {
            // SAFETY: `block` is our aligned `BLOCK_SIZE` buffer.
            unsafe { write_field(block, entry.field.at, entry.field.kind, v) };
            changed_any = true;
        }
    }
    QUEUED.store(false, Ordering::Release);
    drop(s);
    if !changed_any {
        return;
    }
    // SAFETY: invokes `frame_settings_mgr_set(manager, block)` via `vtable + set_slot`.
    unsafe {
        let vtable = *(manager as *const usize);
        if vtable != 0 {
            let set: extern "system" fn(usize, usize) -> u8 =
                std::mem::transmute(*((vtable + layout.set_slot) as *const usize));
            let _ = set(manager, block as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taa_auto_bypasses_only_when_external_upscaler_active_and_not_kept() {
        assert_eq!(effective_value("VICTORY_GAME_TAA", None, true, false), Some(0.0));
        assert_eq!(effective_value("VICTORY_GAME_TAA", None, true, true), None);
        assert_eq!(effective_value("VICTORY_GAME_TAA", None, false, false), None);
        assert_eq!(effective_value("VICTORY_GAME_TAA", Some(1.0), true, false), Some(1.0));
    }

    #[test]
    fn all_field_offsets_fit_within_settings_block() {
        for f in FIELDS {
            let width = match f.kind {
                FieldKind::Bool => 1,
                FieldKind::U32 | FieldKind::I32 | FieldKind::F32 => 4,
            };
            assert!(f.at + width <= BLOCK_SIZE, "{} out of bounds at {:#x}", f.env, f.at);
        }
    }
}
