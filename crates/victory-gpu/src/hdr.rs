//! HDR10 presentation (`VICTORY_HDR=1`): queries the host display's HDR luminance
//! via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode` and configures
//! the swap chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! Ported from VIctory-MA (`host/hdr.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3,
};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);
static PAPER_WHITE: AtomicU32 = AtomicU32::new(0);

/// Whether HDR10 output was opted in via `VICTORY_HDR=1`.
pub fn hdr_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_HDR").is_ok_and(|v| asked_on(&v))
            || std::env::var("DARNER_HDR").is_ok_and(|v| asked_on(&v))
    })
}

/// Whether a `VICTORY_HDR` value asks for HDR10: `1`, the spaces around it
/// left out (a cmd line's `set VICTORY_HDR=1 && ...` leaves `1 `, which kept
/// HDR off with nothing said), as `VICTORY_HDR_PAPER_WHITE` is read.
fn asked_on(value: &str) -> bool {
    value.trim() == "1"
}

fn parse_paper_white(value: Option<&str>) -> f32 {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(150.0)
        .clamp(80.0, 500.0)
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// SDR UI paper white brightness in nits on an HDR10 output (`VICTORY_HDR_PAPER_WHITE`, 80..=500, default 150).
pub fn paper_white() -> f32 {
    let bits = PAPER_WHITE.load(Ordering::Relaxed);
    if bits != 0 {
        return f32::from_bits(bits);
    }
    let init = parse_paper_white(
        std::env::var("VICTORY_HDR_PAPER_WHITE")
            .or_else(|_| std::env::var("DARNER_HDR_PAPER_WHITE"))
            .ok()
            .as_deref(),
    );
    match PAPER_WHITE.compare_exchange(0, init.to_bits(), Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => init,
        Err(existing) => f32::from_bits(existing),
    }
}

/// Live-updates SDR UI paper white brightness in nits (`80..=500`).
pub fn set_paper_white(nits: f32) {
    let clamped = if nits.is_finite() { nits.clamp(80.0, 500.0) } else { 150.0 };
    PAPER_WHITE.store(clamped.to_bits(), Ordering::Relaxed);
}

fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: standard DXGI enumeration of adapter 0 output 0.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let output = adapter.EnumOutputs(0).ok()?;
        let output6: IDXGIOutput6 = output.cast().ok()?;
        output6.GetDesc1().ok()
    }
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `VICTORY_HDR=1` and the Windows display is in HDR mode.
pub fn display_info() -> Option<[f32; 3]> {
    static INFO: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        let Some(d) = output_desc() else {
            tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
            return None;
        };
        tracing::info!(
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            "HDR display output queried via DXGI"
        );
        if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            tracing::warn!(
                color_space = d.ColorSpace.0,
                "HDR: Windows display is not in HDR mode; falling back to SDR"
            );
            return None;
        }
        let override_max = std::env::var("VICTORY_HDR_MAX_NITS")
            .or_else(|_| std::env::var("DARNER_HDR_MAX_NITS"))
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map(|n| n.clamp(200.0, 10_000.0));
        let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() {
            d.MinLuminance
        } else {
            0.001
        };
        let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() {
            d.MaxLuminance
        } else {
            1000.0
        };
        let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
            d.MaxFullFrameLuminance
        } else {
            max
        };
        if let Some(m) = override_max {
            max = m;
            max_full = max_full.min(m);
        }
        Some([min, max, max_full])
    })
}

/// Configures the swap chain color space for HDR10 when `VICTORY_HDR=1` is active
/// and the back buffer is 10-bit (`DXGI_FORMAT_R10G10B10A2_UNORM`).
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT) {
    let want_hdr = display_info().is_some() && format == DXGI_FORMAT_R10G10B10A2_UNORM;
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    // SAFETY: live swap chain owned by the presenter.
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    HDR_ACTIVE.store(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PAPER_WHITE, asked_on, paper_white, parse_paper_white, set_paper_white};
    use std::sync::atomic::Ordering;

    #[test]
    fn hdr_is_asked_for_by_1_with_spaces_around_it() {
        // `set VICTORY_HDR=1 && victory.exe ...` in cmd leaves `1 `.
        for v in ["1", "1 ", " 1", "\t1\r\n"] {
            assert!(asked_on(v), "{v:?} asks for HDR");
        }
        for v in ["", "0", " 0 ", "10", "on"] {
            assert!(!asked_on(v), "{v:?} does not");
        }
    }

    #[test]
    fn paper_white_clamps_to_safe_nit_range_and_updates_live() {
        assert_eq!(parse_paper_white(None), 150.0);
        assert_eq!(parse_paper_white(Some("200")), 200.0);
        assert_eq!(parse_paper_white(Some("10")), 80.0);
        assert_eq!(parse_paper_white(Some("9000")), 500.0);
        assert_eq!(parse_paper_white(Some("NaN")), 150.0);

        let prev = PAPER_WHITE.swap(0, Ordering::Relaxed);
        set_paper_white(220.0);
        assert_eq!(paper_white(), 220.0);
        set_paper_white(10.0);
        assert_eq!(paper_white(), 80.0);
        set_paper_white(9000.0);
        assert_eq!(paper_white(), 500.0);
        set_paper_white(f32::NAN);
        assert_eq!(paper_white(), 150.0);
        PAPER_WHITE.store(prev, Ordering::Relaxed);
    }
}
