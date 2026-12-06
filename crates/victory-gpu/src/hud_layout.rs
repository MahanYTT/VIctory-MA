//! Ultrawide HUD / minimap placement and scale (`VICTORY_HUD_PLACEMENT`, `VICTORY_HUD_SCALE`),
//! applied on the legacy `3840x2160` UI surface before composition.
//!
//! Ported from `gamingwithhomie/larp` (`crates/larp-gpu/src/hud_layout.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

static EDGES: AtomicU32 = AtomicU32::new(u32::MAX);
static SCALE: AtomicU32 = AtomicU32::new(u32::MAX);
static NATIVE_OUTPUT: AtomicU64 = AtomicU64::new(0);
static ENABLED_ONCE: OnceLock<()> = OnceLock::new();
static VIRTUAL_HUD: OnceLock<bool> = OnceLock::new();

fn parse_edges(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "edges" | "edge"))
}

fn parse_scale(value: Option<&str>) -> f32 {
    value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(1.0)
        .clamp(0.5, 1.5)
}

fn ensure_init() {
    ENABLED_ONCE.get_or_init(|| {
        let edges = parse_edges(std::env::var("VICTORY_HUD_PLACEMENT").ok().as_deref());
        let scale = parse_scale(std::env::var("VICTORY_HUD_SCALE").ok().as_deref());
        let _ = EDGES.compare_exchange(u32::MAX, u32::from(edges), Ordering::Relaxed, Ordering::Relaxed);
        let _ = SCALE.compare_exchange(u32::MAX, scale.to_bits(), Ordering::Relaxed, Ordering::Relaxed);
    });
}

/// Records the active patched native output resolution `(width, height)`.
pub fn set_native_output(output: (u32, u32)) {
    ensure_init();
    NATIVE_OUTPUT.store(u64::from(output.0) | (u64::from(output.1) << 32), Ordering::Release);
}

/// Returns the active patched native output resolution `(width, height)`, if set.
pub fn native_output() -> Option<(u32, u32)> {
    let raw = NATIVE_OUTPUT.load(Ordering::Acquire);
    (raw != 0).then_some((raw as u32, (raw >> 32) as u32))
}

/// Live-sets HUD placement (`true` = screen edges, `false` = centered 16:9).
pub fn set_placement_edges(edges: bool) {
    ensure_init();
    EDGES.store(u32::from(edges), Ordering::Relaxed);
}

/// Live-sets HUD / minimap scale (`0.5..=1.5`).
pub fn set_scale(scale: f32) {
    ensure_init();
    let clamped = if scale.is_finite() { scale.clamp(0.5, 1.5) } else { 1.0 };
    SCALE.store(clamped.to_bits(), Ordering::Relaxed);
}

/// Whether screen-edge HUD placement is currently selected.
pub fn selected_edges() -> bool {
    ensure_init();
    EDGES.load(Ordering::Relaxed) == 1
}

/// Current HUD scale factor (`0.5..=1.5`).
pub fn current_scale() -> f32 {
    ensure_init();
    f32::from_bits(SCALE.load(Ordering::Relaxed))
}

/// Whether `VICTORY_EXPERIMENTAL_VIRTUAL_HUD=1` is opted in for map-hover coordinate remapping.
pub fn virtual_hud() -> bool {
    *VIRTUAL_HUD.get_or_init(|| {
        std::env::var("VICTORY_EXPERIMENTAL_VIRTUAL_HUD")
            .ok()
            .is_some_and(|v| v.trim() == "1")
    })
}

/// Virtual stage dimensions `(width, height)` for `output`, `edges`, and `scale`.
pub fn virtual_size(output: (u32, u32), edges: bool, scale: f32) -> Option<(u32, u32)> {
    let (width, height) = output;
    if width == 0 || height == 0 || !scale.is_finite() || !(0.5..=1.5).contains(&scale) {
        return None;
    }
    let base_height = 2160.0_f64 / f64::from(scale);
    let base_width = if edges {
        base_height * f64::from(width) / f64::from(height)
    } else {
        base_height * 16.0 / 9.0
    };
    if base_width > 16384.0 || base_height > 16384.0 {
        return None;
    }
    Some((base_width.round() as u32, base_height.round() as u32))
}

/// Selected virtual stage dimensions for `output` under current HUD settings.
pub fn selected_virtual_size(output: (u32, u32)) -> Option<(u32, u32)> {
    virtual_size(output, selected_edges(), current_scale())
}

pub(crate) fn active() -> bool {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    let Some((w, h)) = native_output() else {
        return false;
    };
    let wider = u64::from(w) * 9 != u64::from(h) * 16;
    let on = !virtual_hud() && (wider || selected_edges() || (current_scale() - 1.0).abs() > 1e-4);
    if on && !LOGGED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            output = ?(w, h),
            edges = selected_edges(),
            scale = current_scale(),
            "HUD layout viewport adjustment active"
        );
    }
    on
}

#[cfg(windows)]
pub(crate) fn viewport(
    original: windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT,
    minimap: bool,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT> {
    if !active() {
        return None;
    }
    let (width, height) = native_output()?;
    let (stage_width, stage_height) = virtual_size((width, height), false, 1.0)?;
    let ratio = (height as f32 * stage_width as f32) / (width as f32 * stage_height as f32);
    let scale = if minimap { current_scale() } else { 1.0 };
    let edges = minimap && selected_edges();
    virtual_size((width, height), edges, scale)?;
    let left = if edges { 0.0 } else { 1920.0 * (1.0 - ratio) };
    Some(windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT {
        TopLeftX: left,
        TopLeftY: 2160.0 * (1.0 - scale),
        Width: 3840.0 * ratio * scale,
        Height: 2160.0 * scale,
        ..original
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_edges, parse_scale, virtual_size};

    #[test]
    fn parses_placement_and_scale_variants() {
        assert!(parse_edges(Some("edges")));
        assert!(parse_edges(Some(" 1 ")));
        assert!(!parse_edges(Some("centered")));
        assert!(!parse_edges(Some("0")));
        assert!(!parse_edges(None));
        assert_eq!(parse_scale(None), 1.0);
        assert_eq!(parse_scale(Some("0.75")), 0.75);
        assert_eq!(parse_scale(Some("0.1")), 0.5);
        assert_eq!(parse_scale(Some("9.0")), 1.5);
    }

    #[test]
    fn virtual_dimensions_preserve_layout_across_aspects_and_scales() {
        assert_eq!(virtual_size((3440, 1440), false, 1.0), Some((3840, 2160)));
        assert_eq!(virtual_size((3440, 1440), true, 1.0), Some((5160, 2160)));
        assert_eq!(virtual_size((3440, 1440), true, 0.75), Some((6880, 2880)));
        assert_eq!(virtual_size((5120, 1440), true, 1.0), Some((7680, 2160)));
        assert_eq!(virtual_size((2560, 1440), true, 1.0), Some((3840, 2160)));
        assert_eq!(virtual_size((0, 1440), true, 1.0), None);
        assert_eq!(virtual_size((3440, 1440), true, f32::NAN), None);
        assert_eq!(virtual_size((16384, 360), true, 0.5), None);
    }
}
