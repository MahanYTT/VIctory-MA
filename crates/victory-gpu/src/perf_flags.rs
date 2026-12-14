//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(victory_core::switch::env_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set VICTORY_OPT_COPY_BATCH=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

#[inline]
pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "VICTORY_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

/// Whether to install the title's native fence wait detour on supported builds.
pub fn opt_fence_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_OPT_FENCE_WAIT", "title fence wait")
}

#[inline]
pub(crate) fn opt_skip_untouched_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "VICTORY_OPT_SKIP_UNTOUCHED_LISTS",
        "skip submitting untouched title command lists",
    )
}

#[inline]
pub(crate) fn opt_lru_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_LRU_TABLES", "N-way LRU descriptor-table fill cache")
}

#[inline]
pub(crate) fn opt_shadow_cache() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_OPT_SHADOW_CACHE", "16-entry per-thread shadow lookup cache")
}

#[inline]
pub(crate) fn opt_draw_dedup() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "VICTORY_OPT_DRAW_DEDUP", "fixed-function draw state deduplication")
}

fn offthread_for(value: Option<&std::ffi::OsStr>, _logical_cpus: usize, phase_audit: bool) -> bool {
    if phase_audit {
        return false;
    }
    let trimmed = value.and_then(|v| v.to_str()).map(str::trim);
    matches!(
        trimmed,
        Some(v)
            if v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
    )
}

#[inline]
pub(crate) fn opt_offthread_record() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(8, |n| n.get());
        let audit = crate::phase_audit::enabled();
        let on = offthread_for(victory_core::switch::env_os("VICTORY_OFFTHREAD_RECORD").as_deref(), logical, audit);
        tracing::info!(
            on,
            logical,
            workers = if on { offthread_workers() } else { 0 },
            "perf: off-thread D3D12 command recording & translation (VICTORY_OFFTHREAD_RECORD)"
        );
        on
    })
}

fn offthread_workers_for(value: Option<&std::ffi::OsStr>, logical_cpus: usize) -> usize {
    if let Some(raw) = value.and_then(|v| v.to_str()).map(str::trim)
        && let Ok(n) = raw.parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    (logical_cpus / 4).clamp(2, 6)
}

pub(crate) fn offthread_workers() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(8, |n| n.get());
        offthread_workers_for(victory_core::switch::env_os("VICTORY_OFFTHREAD_WORKERS").as_deref(), logical)
    })
}

fn opt_in_flag(value: Option<&std::ffi::OsStr>) -> bool {
    let trimmed = value.and_then(|v| v.to_str()).map(str::trim);
    matches!(
        trimmed,
        Some(v)
            if v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
    )
}

/// Whether the fed graphics heap backs verified double/triple-buffered CPU
/// frame heaps (1–3) with direct CPU-mapped ReBAR / `GPU_UPLOAD` VRAM writes.
/// Opt-in (`VICTORY_HEAP_REBAR=1|on|true|yes`, default `false`) so GPU-written
/// UAV frame heaps stay on local `DEFAULT` VRAM unless explicitly requested.
#[inline]
pub(crate) fn opt_rebar_frame_heaps() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = opt_in_flag(victory_core::switch::env_os("VICTORY_HEAP_REBAR").as_deref());
        tracing::info!(
            on,
            "perf: zero-copy ReBAR GPU_UPLOAD backing for double-buffered frame heaps (VICTORY_HEAP_REBAR)"
        );
        on
    })
}

/// Bitmask of frame heaps (bit `i` = frame heap `i`) eligible for direct ReBAR
/// writes when [`opt_rebar_frame_heaps`] is on; defaults to `0b1110` (heaps 1–3).
/// Accepts decimal (`14`) or `0x`-prefixed hex (`0xe`) via `VICTORY_HEAP_REBAR_MASK`.
fn parse_rebar_mask(value: Option<&std::ffi::OsStr>) -> u32 {
    const DEFAULT_MASK: u32 = 0b1110;
    let Some(raw) = value.and_then(|v| v.to_str()).map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_MASK;
    };
    let parsed = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        raw.parse::<u32>().ok()
    };
    // Only CPU-written frame heaps 1..=3 are ever eligible; never allow bit 0 or GPU heaps 4..5.
    parsed.unwrap_or(DEFAULT_MASK) & DEFAULT_MASK
}

#[inline]
pub(crate) fn rebar_frame_heap_mask() -> u32 {
    static MASK: OnceLock<u32> = OnceLock::new();
    *MASK.get_or_init(|| {
        if !opt_rebar_frame_heaps() {
            return 0;
        }
        let mask = parse_rebar_mask(victory_core::switch::env_os("VICTORY_HEAP_REBAR_MASK").as_deref());
        tracing::info!(
            mask = format_args!("{mask:#x}"),
            "perf: ReBAR frame-heap direct-write mask (VICTORY_HEAP_REBAR_MASK)"
        );
        mask
    })
}

#[cfg(test)]
mod tests {
    use super::{flag_on, offthread_for, offthread_workers_for, opt_in_flag, parse_rebar_mask};
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(
                !flag_on(Some(OsStr::new(v))),
                "{v:?} should turn the flag off"
            );
        }
    }

    #[test]
    fn offthread_record_auto_gates_by_cores_and_audit() {
        assert!(!offthread_for(None, 8, false));
        assert!(!offthread_for(None, 12, false));
        assert!(!offthread_for(None, 16, false));
        assert!(!offthread_for(None, 16, true));
        assert!(!offthread_for(Some(OsStr::new("1")), 4, true));
        assert!(offthread_for(Some(OsStr::new("1")), 16, false));
        assert!(!offthread_for(Some(OsStr::new("0")), 32, false));
        assert_eq!(offthread_workers_for(None, 16), 4);
        assert_eq!(offthread_workers_for(None, 32), 6);
        assert_eq!(offthread_workers_for(Some(OsStr::new("99")), 16), 16);
    }

    #[test]
    fn rebar_frame_heaps_defaults_off_and_opts_in_explicitly() {
        assert!(!opt_in_flag(None));
        assert!(!opt_in_flag(Some(OsStr::new(""))));
        assert!(!opt_in_flag(Some(OsStr::new("0"))));
        assert!(!opt_in_flag(Some(OsStr::new("off"))));
        assert!(!opt_in_flag(Some(OsStr::new("false"))));
        for v in ["1", "on", "ON", "true", "TRUE", "yes", "YES", " 1 ", "\ton\r\n"] {
            assert!(opt_in_flag(Some(OsStr::new(v))), "{v:?} should opt in");
        }
    }

    #[test]
    fn rebar_frame_heap_mask_parses_dec_hex_and_clamps_to_heaps_1_to_3() {
        assert_eq!(parse_rebar_mask(None), 0b1110);
        assert_eq!(parse_rebar_mask(Some(OsStr::new(""))), 0b1110);
        assert_eq!(parse_rebar_mask(Some(OsStr::new("0"))), 0);
        assert_eq!(parse_rebar_mask(Some(OsStr::new("2"))), 0b0010);
        assert_eq!(parse_rebar_mask(Some(OsStr::new("0x6"))), 0b0110);
        assert_eq!(parse_rebar_mask(Some(OsStr::new("0xFF"))), 0b1110);
        assert_eq!(parse_rebar_mask(Some(OsStr::new("invalid"))), 0b1110);
    }
}
