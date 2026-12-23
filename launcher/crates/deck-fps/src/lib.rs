//! Dual-bottleneck roofline FPS & VRAM estimation algorithm.
//!
//! Models CPU frame time (`ms`), GPU frame time (`ms`), VRAM paging stall (`ms`),
//! and system RAM pressure (`ms`) independently, then combines them with a
//! soft-max sync term to produce calibrated real and Frame-Gen FPS bands.
//!
//! Anchored to `VIctory-MA/docs/recommended-settings.md` (CPU-bound ~20-30 FPS
//! across RTX 2070 to RTX 4090, severe 2-12 FPS thrash when VRAM overflows).

use deck_core::{ConsoleProfile, DeckConfig, QualityPreset};
use deck_hw::{GpuVendor, HardwareSpecs};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitStatus {
    Safe,
    Tight,
    Overflow,
}

impl FitStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Safe => "SAFE",
            Self::Tight => "TIGHT",
            Self::Overflow => "TOO BIG",
        }
    }

    pub fn mood_label(self, displayed_mid: u32) -> &'static str {
        if self == Self::Overflow {
            "NEEDS FIX"
        } else if displayed_mid >= 48 {
            "PLAYS GOOD"
        } else if displayed_mid >= 28 {
            "PLAYABLE"
        } else {
            "A BIT BUMPY"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bottleneck {
    Cpu,
    Gpu,
    Vram,
}

impl Bottleneck {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Gpu => "GPU",
            Self::Vram => "VRAM",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FpsBreakdown {
    pub cpu_ms: f32,
    pub gpu_ms: f32,
    pub vram_stall_ms: f32,
    pub ram_stall_ms: f32,
    pub total_ms: f32,
    pub cpu_index: f32,
    pub gpu_index: f32,
    pub bottleneck: Bottleneck,
}

#[derive(Debug, Clone)]
pub struct FpsEstimate {
    pub base_low: u32,
    pub base_high: u32,
    pub shown_low: u32,
    pub shown_high: u32,
    pub vram_used_mb: i64,
    pub vram_budget_mb: i64,
    pub fit: FitStatus,
    pub breakdown: FpsBreakdown,
    pub summary: String,
    pub hint: Option<String>,
}

impl FpsEstimate {
    pub fn shown_mid(&self) -> u32 {
        (self.shown_low + self.shown_high) / 2
    }

    pub fn vram_ratio(&self) -> f32 {
        if self.vram_budget_mb <= 0 {
            return 1.0;
        }
        (self.vram_used_mb as f32 / self.vram_budget_mb as f32).clamp(0.0, 1.25)
    }
}

/// Estimates CPU single-thread + L3 cache throughput normalized to Zen 4 desktop (`1.0`).
pub fn score_cpu(brand: &str, logical_cpus: usize, mhz: Option<u32>, has_avx2: bool) -> f32 {
    let s = brand.to_lowercase();
    let is_x3d = s.contains("x3d");
    let is_laptop_word = s.contains("laptop") || s.contains("mobile") || s.contains("max-q");
    let is_model_suffix = |tok: &str, suffixes: &[&str]| {
        suffixes.iter().any(|suf| {
            tok.strip_suffix(suf)
                .is_some_and(|num| num.len() >= 3 && num.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    let tokens: Vec<&str> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let is_laptop_low = tokens.iter().any(|t| is_model_suffix(t, &["u", "p"]));
    let is_laptop_hi = is_laptop_word
        || tokens
            .iter()
            .any(|t| is_model_suffix(t, &["hx3d", "hx", "hs", "hk", "hq", "h"]));

    let mut ipc: f32 = if s.contains("9950") || s.contains("9900") || s.contains("9800") || s.contains("9700") || s.contains("9600") {
        1.14
    } else if s.contains("7950") || s.contains("7900") || s.contains("7800") || s.contains("7700") || s.contains("7600") || s.contains("7500") {
        1.00
    } else if s.contains("5950") || s.contains("5900") || s.contains("5800") || s.contains("5700") || s.contains("5600") || s.contains("5500") {
        0.87
    } else if s.contains("3950") || s.contains("3900") || s.contains("3800") || s.contains("3700") || s.contains("3600") {
        0.74
    } else if s.contains("2700") || s.contains("2600") || s.contains("1700") || s.contains("1600") {
        0.63
    } else if s.contains("ultra 9") || s.contains("ultra 7") || s.contains("ultra 5") {
        1.08
    } else if s.contains("-14900") || s.contains("-14700") || s.contains("-14600") || s.contains("-14500") {
        1.07
    } else if s.contains("-13900") || s.contains("-13700") || s.contains("-13600") || s.contains("-13400") {
        1.03
    } else if s.contains("-12900") || s.contains("-12700") || s.contains("-12600") || s.contains("-12400") {
        0.95
    } else if s.contains("-11900") || s.contains("-11700") || s.contains("-11600") || s.contains("-11400") {
        0.83
    } else if s.contains("-10900") || s.contains("-10700") || s.contains("-10600") || s.contains("-10400") {
        0.77
    } else if s.contains("i9-9") || s.contains("i7-9") || s.contains("i5-9") || s.contains("i7-8") || s.contains("i5-8") {
        0.70
    } else if s.contains("ryzen 9") || s.contains("i9") {
        1.00
    } else if s.contains("ryzen 7") || s.contains("i7") {
        0.92
    } else if s.contains("ryzen 5") || s.contains("i5") {
        0.84
    } else {
        0.80
    };

    if is_x3d {
        ipc *= 1.13; // 3D V-Cache strongly helps Xbox HLE / streaming dispatch.
    }
    if is_laptop_low {
        ipc *= 0.80;
    } else if is_laptop_hi {
        ipc *= 0.90;
    }

    // Subtle clock calibration centered around 3.6 GHz reported base clock (registry ~MHz is base, not boost).
    let clock_factor = mhz
        .map(|m| (m as f32 / 3600.0).powf(0.28).clamp(0.84, 1.16))
        .unwrap_or(1.0);

    // Amdahl scaling across parallel command-recording workers (parallel fraction p = 0.44, capped at 16 useful threads).
    let eff_threads = (logical_cpus.clamp(2, 16)) as f32;
    let ref_threads = 12.0_f32;
    let p_frac = 0.44_f32;
    let speed_t = 1.0 / ((1.0 - p_frac) + p_frac / eff_threads);
    let speed_ref = 1.0 / ((1.0 - p_frac) + p_frac / ref_threads);
    let thread_factor = (speed_t / speed_ref).clamp(0.68, 1.08);

    let avx_factor = if has_avx2 { 1.0 } else { 0.78 };

    (ipc * clock_factor * thread_factor * avx_factor).clamp(0.42, 1.48)
}

/// Estimates raster/shader GPU performance normalized to desktop RTX 4060 (`1.0`).
pub fn score_gpu(name: &str, vram_mb: u64, vendor: GpuVendor) -> f32 {
    let s = name.to_lowercase();
    let is_laptop = s.contains("laptop") || s.contains("mobile") || s.contains("max-q");

    let mut idx: f32 = if s.contains("5090") {
        3.40
    } else if s.contains("5080") {
        2.60
    } else if s.contains("5070 ti") {
        2.15
    } else if s.contains("5070") {
        1.78
    } else if s.contains("5060 ti") {
        1.42
    } else if s.contains("5060") {
        1.20
    } else if s.contains("4090") {
        2.95
    } else if s.contains("4080") {
        2.35
    } else if s.contains("4070 ti super") {
        2.12
    } else if s.contains("4070 ti") {
        1.92
    } else if s.contains("4070 super") {
        1.78
    } else if s.contains("4070") {
        1.52
    } else if s.contains("4060 ti") {
        1.26
    } else if s.contains("4060") {
        1.00
    } else if s.contains("4050") {
        0.74
    } else if s.contains("3090") {
        1.82
    } else if s.contains("3080 ti") {
        1.76
    } else if s.contains("3080") {
        1.56
    } else if s.contains("3070 ti") {
        1.30
    } else if s.contains("3070") {
        1.18
    } else if s.contains("3060 ti") {
        1.04
    } else if s.contains("3060") {
        0.82
    } else if s.contains("3050") {
        0.54
    } else if s.contains("2080 ti") {
        1.28
    } else if s.contains("2080") {
        1.04
    } else if s.contains("2070") {
        0.84
    } else if s.contains("2060") {
        0.66
    } else if s.contains("9070 xt") {
        2.10
    } else if s.contains("9070") {
        1.80
    } else if s.contains("9060 xt") {
        1.15
    } else if s.contains("9060") {
        0.95
    } else if s.contains("7900 xtx") {
        2.25
    } else if s.contains("7900 xt") {
        1.95
    } else if s.contains("7900 gre") {
        1.68
    } else if s.contains("7800 xt") {
        1.55
    } else if s.contains("7700 xt") {
        1.26
    } else if s.contains("7600") {
        0.92
    } else if s.contains("6950") || s.contains("6900") {
        1.58
    } else if s.contains("6800 xt") {
        1.44
    } else if s.contains("6800") {
        1.28
    } else if s.contains("6750") || s.contains("6700 xt") {
        1.08
    } else if s.contains("6650") || s.contains("6600 xt") {
        0.86
    } else if s.contains("6600") {
        0.74
    } else if s.contains("6500") || s.contains("6400") {
        0.42
    } else if s.contains("b580") {
        0.95
    } else if s.contains("b570") {
        0.80
    } else if s.contains("a770") {
        0.82
    } else if s.contains("a750") {
        0.74
    } else if s.contains("gtx") {
        if s.contains("1080 ti") {
            0.70
        } else if s.contains("1080") {
            0.56
        } else if s.contains("1660 super") || s.contains("1660 ti") || s.contains("1070 ti") {
            0.50
        } else if s.contains("1070") {
            0.46
        } else if s.contains("1660") {
            0.44
        } else if s.contains("1650 super") {
            0.40
        } else if s.contains("1060") {
            0.36
        } else if s.contains("1650") {
            0.34
        } else {
            0.32
        }
    } else {
        // VRAM fallback estimate when GPU name is generic (e.g. Linux sysfs).
        let base = (vram_mb as f32 / 8192.0).powf(0.75).clamp(0.45, 2.2);
        if vendor == GpuVendor::Intel { base * 0.8 } else { base }
    };

    if is_laptop {
        idx *= 0.80;
    }
    idx.clamp(0.28, 3.6)
}

pub fn estimate(hw: &HardwareSpecs, cfg: &DeckConfig) -> FpsEstimate {
    let vram_mb = hw.vram_mb as i64;
    // Driver and desktop VRAM reserve (12%, clamped 960..1600 MB).
    let reserve = ((vram_mb * 12) / 100).clamp(960, 1600);
    let usable_vram = (vram_mb - reserve).max(2048);
    let hi_tier = usize::from(vram_mb >= 10240);

    let base_console = match cfg.console {
        ConsoleProfile::SeriesS => [5650i64, 6150][hi_tier],
        ConsoleProfile::SeriesX | ConsoleProfile::Ps5Pro => [6100i64, 7200][hi_tier],
    };
    let vendor_adj = if hw.gpu_vendor == GpuVendor::Amd {
        [260i64, 120][hi_tier]
    } else {
        0
    };
    let tex_save = match cfg.texture_detail_drop {
        0 => 0,
        1 => [150i64, 320][hi_tier],
        _ => [250i64, 560][hi_tier],
    };

    let out_px = (cfg.output_width as f64) * (cfg.output_height as f64);
    let scale = cfg.upscaler_mode.scale_ratio() as f64;
    let in_px = out_px * scale * scale;
    let out_term = (((out_px / 2_073_600.0) - 1.0) * 105.0).round() as i64;
    let in_term = (((in_px / 921_600.0) - 1.0) * 260.0).round() as i64;

    let fg = cfg.frame_gen_mult.clamp(1, 4);
    let fg_mb = match fg {
        1 => 0,
        2 => 290,
        _ => 340,
    };
    let kept_mb = (vram_mb / 24).clamp(128, 512);
    let stream_pressure_mb = match cfg.console {
        ConsoleProfile::SeriesS => 0,
        ConsoleProfile::SeriesX | ConsoleProfile::Ps5Pro => 920,
    };

    let used = (base_console
        + vendor_adj
        - tex_save
        + out_term.clamp(-120, 2000)
        + in_term.clamp(-180, 3000)
        + fg_mb
        + kept_mb
        + stream_pressure_mb)
        .max(2400);

    let fit = if used > usable_vram + 150 {
        FitStatus::Overflow
    } else if used > usable_vram - 384 {
        FitStatus::Tight
    } else {
        FitStatus::Safe
    };

    // --- 1. CPU frame time (ms) ---
    // Calibrated anchor: Zen 4 desktop (cpu_index = 1.0) @ Series S Good ≈ 31.8 ms (~31.4 FPS ceiling).
    let cpu_index = score_cpu(&hw.cpu_brand, hw.logical_cpus, hw.cpu_mhz, hw.has_avx2);
    let console_cpu = match cfg.console {
        ConsoleProfile::SeriesS => 0.94,
        ConsoleProfile::SeriesX => 1.04,
        ConsoleProfile::Ps5Pro => 1.10,
    };
    let density_avg = (cfg.crowd_density_pct as f32 + cfg.traffic_density_pct as f32) * 0.5 / 100.0;
    let density_cpu = 0.85 + density_avg * 0.22;
    let draw_cpu = 0.92 + (cfg.draw_scale_pct as f32 / 100.0) * 0.12;
    let cpu_ms = (32.5 / cpu_index) * console_cpu * density_cpu * draw_cpu;

    // --- 2. GPU frame time (ms) ---
    // Calibrated anchor: RTX 4060 desktop (gpu_index = 1.0) @ 1080p Balanced ≈ 23.0 ms.
    let gpu_index = score_gpu(&hw.gpu_name, hw.vram_mb, hw.gpu_vendor);
    let ref_in_px = 1920.0_f64 * 1080.0 * 0.58 * 0.58; // 697k px
    let pixel_load = (in_px / ref_in_px).powf(0.76) * 0.72 + (out_px / 2_073_600.0).powf(0.62) * 0.28;
    let console_gpu = match cfg.console {
        ConsoleProfile::SeriesS => 0.86,
        ConsoleProfile::SeriesX => 1.14,
        ConsoleProfile::Ps5Pro => 1.32,
    };
    let tex_gpu = 1.0 - (cfg.texture_detail_drop as f32 * 0.055);
    let upscaler_cost = match cfg.upscaler {
        deck_core::Upscaler::Off => 1.08,
        deck_core::Upscaler::Nis => 0.96,
        _ => 1.0,
    };
    let fg_overhead_ms = match fg {
        1 => 0.0,
        2 => 1.6,
        _ => 2.5,
    };
    let gpu_ms = (22.5 / gpu_index) * (pixel_load as f32) * console_gpu * tex_gpu * upscaler_cost
        + fg_overhead_ms;

    // --- 3. Memory paging stalls (ms) ---
    let vram_overflow_mb = (used - (usable_vram + 150)).max(0) as f32;
    let vram_stall_ms = if vram_overflow_mb > 0.0 {
        // Steep WDDM paging cliff (~90–220 ms total -> 4–11 FPS, matching real 8 GB Series X reports).
        65.0 + (vram_overflow_mb / 140.0).powf(1.2) * 18.0
    } else if fit == FitStatus::Tight {
        3.0
    } else {
        0.0
    };
    let ram_stall_ms = if hw.ram_mb < 14_000 {
        11.0
    } else if hw.ram_mb < 18_000 {
        2.5
    } else {
        0.0
    };

    // --- 4. Roofline combine (soft-max accounts for CPU/GPU sync waits) ---
    let dominant_ms = cpu_ms.max(gpu_ms) + 0.14 * cpu_ms.min(gpu_ms);
    let total_ms = (dominant_ms + vram_stall_ms + ram_stall_ms).max(7.0);
    let fps_cap = cfg.extra_ini.get("frame_rate").and_then(|v| {
        let t = v.trim().to_ascii_lowercase();
        if t.is_empty() || matches!(t.as_str(), "default" | "unlimited" | "uncapped" | "0" | "1000")
        {
            None
        } else {
            t.parse::<f32>().ok().filter(|&n| (1.0..1000.0).contains(&n))
        }
    });
    let mut raw_fps = (1000.0 / total_ms).clamp(2.0, 140.0);
    if let Some(cap) = fps_cap {
        raw_fps = raw_fps.min(cap);
    }

    let bottleneck = if vram_overflow_mb > 0.0 {
        Bottleneck::Vram
    } else if gpu_ms > cpu_ms {
        Bottleneck::Gpu
    } else {
        Bottleneck::Cpu
    };

    let mut base_low = (raw_fps * 0.90).floor().max(2.0) as u32;
    let mut base_high = (raw_fps * 1.10).ceil().max(base_low as f32 + 2.0) as u32;
    if let Some(cap) = fps_cap {
        let cap_u = cap.round().max(2.0) as u32;
        base_high = base_high.min(cap_u);
        base_low = base_low.min(base_high);
    }

    let fg = fg as u32;
    let (shown_low, shown_high) = if bottleneck == Bottleneck::Vram {
        (base_low.min(10), base_high.min(12))
    } else {
        (base_low * fg, base_high * fg)
    };

    let summary = match bottleneck {
        Bottleneck::Vram if cfg.console == ConsoleProfile::SeriesS => {
            "Video memory is full. Lower resolution, texture detail, or draw distance to stop freezing.".into()
        }
        Bottleneck::Vram => {
            "Video memory is full. Switch to Series S to stop heavy freezing.".into()
        }
        Bottleneck::Gpu if fg > 1 => {
            format!("GPU sets real speed. {fg}× Frame Gen adds smooth frames.")
        }
        Bottleneck::Gpu => "GPU sets real speed at this resolution. Lower size for more FPS.".into(),
        Bottleneck::Cpu if fg > 1 => {
            format!("CPU sets real speed. {fg}× Frame Gen multiplies smooth display.")
        }
        Bottleneck::Cpu => "CPU sets real speed on this PC. Raise FG for smoother motion.".into(),
    };

    let hint = if bottleneck == Bottleneck::Vram {
        if cfg.console == ConsoleProfile::SeriesS {
            Some("Lower resolution, texture detail, or draw distance to avoid paging stalls.".into())
        } else {
            Some("Switch to Series S to avoid 2–12 FPS paging stalls.".into())
        }
    } else if fit == FitStatus::Tight {
        Some("Close to VRAM limit. Drop Texture Detail by 1.".into())
    } else if hw.needs_nv_heap_fix() {
        Some("Raise NVIDIA Shader Heap to 2 GB once to avoid crashes.".into())
    } else {
        None
    };

    FpsEstimate {
        base_low: if bottleneck == Bottleneck::Vram { base_low.min(10) } else { base_low },
        base_high: if bottleneck == Bottleneck::Vram { base_high.min(12) } else { base_high },
        shown_low,
        shown_high,
        vram_used_mb: used,
        vram_budget_mb: vram_mb,
        fit,
        breakdown: FpsBreakdown {
            cpu_ms,
            gpu_ms,
            vram_stall_ms,
            ram_stall_ms,
            total_ms,
            cpu_index,
            gpu_index,
            bottleneck,
        },
        summary,
        hint,
    }
}

/// Auto-picks the safest balanced preset for the detected card memory.
pub fn recommended_preset(hw: &HardwareSpecs) -> QualityPreset {
    if hw.vram_mb < 7000 {
        QualityPreset::Fast
    } else if hw.vram_mb < 11000 {
        QualityPreset::Good
    } else if hw.vram_mb < 15000 {
        QualityPreset::Pretty
    } else {
        QualityPreset::Max
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(gpu: &str, vram_mb: u64, cpu: &str, cpus: usize, vendor: GpuVendor) -> HardwareSpecs {
        HardwareSpecs {
            gpu_name: gpu.into(),
            gpu_vendor: vendor,
            vram_mb,
            ram_mb: 32768,
            cpu_brand: cpu.into(),
            logical_cpus: cpus,
            cpu_mhz: Some(3600),
            has_avx2: true,
            os_label: "Windows".into(),
            is_hyprland: false,
            nvidia_shader_heap_mb: None,
        }
    }

    #[test]
    fn rtx_4060_8gb_series_x_1440p_flags_overflow() {
        let hw = spec("NVIDIA GeForce RTX 4060", 8192, "AMD Ryzen 5 5600", 12, GpuVendor::Nvidia);
        let mut cfg = DeckConfig::default();
        cfg.apply_preset(QualityPreset::Max);
        let est = estimate(&hw, &cfg);
        assert_eq!(est.fit, FitStatus::Overflow);
        assert_eq!(est.breakdown.bottleneck, Bottleneck::Vram);
        assert!(est.base_high <= 12);
    }

    #[test]
    fn rtx_4060_8gb_series_s_good_runs_smooth() {
        let hw = spec("NVIDIA GeForce RTX 4060", 8192, "AMD Ryzen 5 5600", 12, GpuVendor::Nvidia);
        let mut cfg = DeckConfig::default();
        cfg.apply_preset(QualityPreset::Good);
        let est = estimate(&hw, &cfg);
        assert_ne!(est.fit, FitStatus::Overflow);
        assert!(est.shown_high >= 40);
    }

    #[test]
    fn faster_cpu_scores_higher_base_fps_than_older_cpu() {
        let old = spec("NVIDIA GeForce RTX 4090", 24576, "AMD Ryzen 5 2600", 12, GpuVendor::Nvidia);
        let new = spec("NVIDIA GeForce RTX 4090", 24576, "AMD Ryzen 7 9800X3D", 16, GpuVendor::Nvidia);
        let cfg = DeckConfig::default();
        assert!(estimate(&new, &cfg).base_high > estimate(&old, &cfg).base_high);
    }

    #[test]
    fn raising_resolution_to_4k_increases_gpu_frame_time() {
        let hw = spec("NVIDIA GeForce RTX 4060", 16384, "AMD Ryzen 7 9800X3D", 16, GpuVendor::Nvidia);
        let c1080 = DeckConfig {
            output_width: 1920,
            output_height: 1080,
            ..Default::default()
        };
        let mut c4k = c1080.clone();
        c4k.output_width = 3840;
        c4k.output_height = 2160;
        let e1 = estimate(&hw, &c1080);
        let e4 = estimate(&hw, &c4k);
        assert!(e4.breakdown.gpu_ms > e1.breakdown.gpu_ms * 1.8);
    }

    #[test]
    fn weak_gpu_at_4k_becomes_gpu_bottlenecked() {
        let hw = spec("NVIDIA GeForce RTX 3050", 16384, "AMD Ryzen 7 9800X3D", 16, GpuVendor::Nvidia);
        let cfg = DeckConfig {
            output_width: 3840,
            output_height: 2160,
            upscaler_mode: deck_core::UpscalerMode::Native,
            ..Default::default()
        };
        assert_eq!(estimate(&hw, &cfg).breakdown.bottleneck, Bottleneck::Gpu);
    }

    #[test]
    fn desktop_ryzen_with_igpu_avoids_laptop_penalty() {
        let plain = score_cpu("AMD Ryzen 5 7600 6-Core Processor", 12, Some(3800), true);
        let with_igpu = score_cpu("AMD Ryzen 5 7600 with Radeon Graphics", 12, Some(3800), true);
        let laptop = score_cpu("AMD Ryzen 7 7840HS w/ Radeon 780M Graphics", 16, Some(3800), true);
        assert!((plain - with_igpu).abs() < 1e-4);
        assert!(laptop < with_igpu);
    }

    #[test]
    fn ps5_pro_shares_series_x_vram_budget_and_caps_frame_rate() {
        let hw = spec("NVIDIA GeForce RTX 5090", 32768, "AMD Ryzen 7 9800X3D", 16, GpuVendor::Nvidia);
        let sx = DeckConfig {
            console: ConsoleProfile::SeriesX,
            ..Default::default()
        };
        let mut p5 = sx.clone();
        p5.console = ConsoleProfile::Ps5Pro;
        assert_eq!(estimate(&hw, &sx).vram_used_mb, estimate(&hw, &p5).vram_used_mb);

        let mut capped = sx.clone();
        capped.extra_ini.insert("frame_rate".into(), "30".into());
        assert!(estimate(&hw, &capped).base_high <= 30);
    }

    #[test]
    fn series_s_overflow_advises_lowering_settings() {
        let hw = spec("NVIDIA GeForce RTX 3050", 4096, "AMD Ryzen 5 5600", 12, GpuVendor::Nvidia);
        let cfg = DeckConfig {
            console: ConsoleProfile::SeriesS,
            output_width: 3840,
            output_height: 2160,
            ..Default::default()
        };
        let est = estimate(&hw, &cfg);
        assert_eq!(est.breakdown.bottleneck, Bottleneck::Vram);
        assert!(!est.summary.contains("Switch to Series S"));
        assert!(!est.hint.as_deref().unwrap_or("").contains("Switch to Series S"));
    }

    #[test]
    fn fg_over_4x_is_clamped_to_4x() {
        let hw = spec("NVIDIA GeForce RTX 4060", 16384, "AMD Ryzen 5 5600", 12, GpuVendor::Nvidia);
        let fg4 = DeckConfig {
            frame_gen_mult: 4,
            ..Default::default()
        };
        let mut fg6 = fg4.clone();
        fg6.frame_gen_mult = 6;
        let e4 = estimate(&hw, &fg4);
        let e6 = estimate(&hw, &fg6);
        assert_eq!(e4.vram_used_mb, e6.vram_used_mb);
        assert_eq!(e4.shown_high, e6.shown_high);
    }
}
