pub mod palette;
pub mod settings;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const VICTORY_REPO: &str = "MahanYTT/VIctory-MA";
pub const VICTORY_ASSET_NAME: &str = "victory.exe";
pub const GAME_EXE_NAME: &str = "game_scarlett_master.exe";

/// Valid `crowd_density` / `traffic_density` percentages accepted by `victory.exe`.
pub const VALID_DENSITY_STEPS: [u8; 11] = [0, 10, 25, 40, 50, 65, 75, 85, 100, 125, 150];
/// Valid `draw_scale` percentages accepted by `victory.exe`.
pub const VALID_DRAW_SCALE_STEPS: [u8; 11] = [20, 30, 40, 50, 60, 70, 80, 90, 100, 125, 150];

pub fn snap_to_step(pct: u8, steps: &[u8]) -> u8 {
    steps
        .iter()
        .copied()
        .min_by_key(|&s| (i16::from(s) - i16::from(pct)).abs())
        .unwrap_or(100)
}

pub fn snap_density(pct: u8) -> u8 {
    snap_to_step(pct, &VALID_DENSITY_STEPS)
}

pub fn snap_draw_scale(pct: u8) -> u8 {
    snap_to_step(pct, &VALID_DRAW_SCALE_STEPS)
}

/// High-level tabs kept intentionally minimal (4 destinations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeckTab {
    #[default]
    Play,
    Saves,
    Downloads,
    Settings,
}

/// 1-click presets matching VIctory-MA balance tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum QualityPreset {
    Fast,
    #[default]
    Good,
    Pretty,
    Max,
    Custom,
}

impl QualityPreset {
    pub const ALL: [Self; 4] = [Self::Fast, Self::Good, Self::Pretty, Self::Max];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fast => "MAX FPS",
            Self::Good => "PERFORMANCE",
            Self::Pretty => "BALANCED",
            Self::Max => "QUALITY",
            Self::Custom => "CUSTOM",
        }
    }

    /// Output size and draw distance this preset sets, read back from
    /// [`DeckConfig::apply_preset`] so the caption cannot drift from it.
    pub fn short_hint(self) -> String {
        if self == Self::Custom {
            return "your own mix".into();
        }
        let mut cfg = DeckConfig::default();
        cfg.apply_preset(self);
        format!("{} · {}% LOD", cfg.resolution_label(), cfg.draw_scale_pct)
    }

    /// Position on the four-stop preset rail; `None` for a custom mix.
    pub fn stop(self) -> Option<usize> {
        Self::ALL.iter().position(|p| *p == self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ConsoleProfile {
    #[default]
    SeriesS,
    SeriesX,
    Ps5Pro,
}

impl ConsoleProfile {
    pub fn cli_value(self) -> &'static str {
        match self {
            Self::SeriesS => "series-s",
            Self::SeriesX => "series-x",
            Self::Ps5Pro => "ps5-pro",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SeriesS => "Series S",
            Self::SeriesX => "Series X",
            Self::Ps5Pro => "PS5 Pro",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Upscaler {
    #[default]
    Dlss,
    Fsr,
    Xess,
    /// Kept for `deck.json` backwards compatibility; `upscaler_sharpener` selects NIS.
    Nis,
    Off,
}

impl Upscaler {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dlss => "DLSS",
            Self::Fsr => "FSR",
            Self::Xess => "XeSS",
            Self::Nis => "NIS",
            Self::Off => "OFF",
        }
    }

    pub fn ini_value(self) -> &'static str {
        match self {
            Self::Dlss => "dlss",
            Self::Fsr => "fsr",
            Self::Xess => "xess",
            Self::Nis => "nis",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum UpscalerMode {
    UltraPerformance,
    Performance,
    #[default]
    Balanced,
    Quality,
    UltraQuality,
    Native,
}

impl UpscalerMode {
    pub fn ini_value(self) -> &'static str {
        match self {
            Self::UltraPerformance => "ultra performance",
            Self::Performance => "performance",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
            Self::UltraQuality => "ultra quality",
            Self::Native => "native",
        }
    }

    pub fn scale_ratio(self) -> f32 {
        match self {
            Self::UltraPerformance => 1.0 / 3.0,
            Self::Performance => 0.5,
            Self::Balanced => 0.58,
            Self::Quality => 2.0 / 3.0,
            Self::UltraQuality => 0.77,
            Self::Native => 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeKind {
    #[default]
    DotMatrixDark,
    MaLightMist,
    PhosphorAmber,
}

impl ThemeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::DotMatrixDark => "Green + Coral",
            Self::MaLightMist => "MA Light Mist",
            Self::PhosphorAmber => "Green + Amber",
        }
    }
}

/// Persistent launcher settings (`deck.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeckConfig {
    pub game_dir: Option<PathBuf>,
    pub victory_exe: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub bindings_path: Option<PathBuf>,
    pub shader_replace_dir: Option<PathBuf>,
    pub mfg_unlocker_path: Option<PathBuf>,
    pub preset: QualityPreset,
    pub console: ConsoleProfile,
    pub upscaler: Upscaler,
    pub upscaler_mode: UpscalerMode,
    pub frame_gen_mult: u8,
    pub output_width: u32,
    pub output_height: u32,
    pub draw_scale_pct: u8,
    pub crowd_density_pct: u8,
    pub traffic_density_pct: u8,
    pub texture_detail_drop: u8,
    pub dualsense_color: [u8; 3],
    pub rain_fix: bool,
    pub weather_fix: bool,
    pub skip_intro: bool,
    pub auto_minimize: bool,
    pub auto_runtimes: bool,
    pub remember_window: bool,
    pub auto_check_updates: bool,
    pub use_vise: bool,
    pub rpc_discord_enabled: bool,
    pub rpc_discord_app_id: String,
    pub rpc_local_enabled: bool,
    pub rpc_local_port: u16,
    pub rpc_show_gpu: bool,
    pub rpc_show_buttons: bool,
    pub theme: ThemeKind,
    pub ui_scale_pct: u16,
    pub language: String,
    pub proton_path: Option<PathBuf>,
    pub wine_prefix: Option<PathBuf>,
    pub window: WindowGeometry,
    /// Engine keys mirrored cleanly to `settings.ini` and curated launch-env
    /// settings persisted in `deck.json`.
    pub extra_ini: std::collections::BTreeMap<String, String>,
    /// Arbitrary `VICTORY_*` overrides written only when set.
    pub env_overrides: std::collections::BTreeMap<String, String>,
    /// Interactive key bindings mirrored to `bindings.ini`.
    pub keybinds: std::collections::BTreeMap<String, String>,
}

impl Default for DeckConfig {
    fn default() -> Self {
        Self {
            game_dir: None,
            victory_exe: None,
            data_dir: None,
            cache_dir: None,
            bindings_path: None,
            shader_replace_dir: None,
            mfg_unlocker_path: None,
            preset: QualityPreset::Good,
            console: ConsoleProfile::SeriesS,
            upscaler: Upscaler::Dlss,
            upscaler_mode: UpscalerMode::Balanced,
            frame_gen_mult: 2,
            output_width: 1920,
            output_height: 1080,
            draw_scale_pct: 80,
            crowd_density_pct: 75,
            traffic_density_pct: 75,
            texture_detail_drop: 0,
            dualsense_color: [155, 240, 106],
            rain_fix: true,
            weather_fix: false,
            skip_intro: true,
            auto_minimize: false,
            auto_runtimes: true,
            remember_window: true,
            auto_check_updates: true,
            use_vise: true,
            rpc_discord_enabled: true,
            rpc_discord_app_id: String::new(),
            rpc_local_enabled: true,
            rpc_local_port: 17421,
            rpc_show_gpu: true,
            rpc_show_buttons: true,
            theme: ThemeKind::DotMatrixDark,
            ui_scale_pct: 100,
            language: "en".into(),
            proton_path: None,
            wine_prefix: None,
            window: WindowGeometry::default(),
            extra_ini: std::collections::BTreeMap::new(),
            env_overrides: std::collections::BTreeMap::new(),
            keybinds: std::collections::BTreeMap::new(),
        }
    }
}

impl DeckConfig {
    pub fn apply_preset(&mut self, preset: QualityPreset) {
        self.preset = preset;
        match preset {
            QualityPreset::Fast => {
                self.console = ConsoleProfile::SeriesS;
                self.upscaler_mode = UpscalerMode::Performance;
                self.output_width = 1280;
                self.output_height = 720;
                self.draw_scale_pct = 50;
                self.crowd_density_pct = 40;
                self.traffic_density_pct = 40;
                self.texture_detail_drop = 2;
                self.frame_gen_mult = 1;
            }
            QualityPreset::Good => {
                self.console = ConsoleProfile::SeriesS;
                self.upscaler_mode = UpscalerMode::Balanced;
                self.output_width = 1920;
                self.output_height = 1080;
                self.draw_scale_pct = 80;
                self.crowd_density_pct = 75;
                self.traffic_density_pct = 75;
                self.texture_detail_drop = 0;
                self.frame_gen_mult = 2;
            }
            QualityPreset::Pretty => {
                self.console = ConsoleProfile::SeriesS;
                self.upscaler_mode = UpscalerMode::Quality;
                self.output_width = 1920;
                self.output_height = 1080;
                self.draw_scale_pct = 90;
                self.crowd_density_pct = 85;
                self.traffic_density_pct = 85;
                self.texture_detail_drop = 0;
                self.frame_gen_mult = 2;
            }
            QualityPreset::Max => {
                self.console = ConsoleProfile::SeriesX;
                self.upscaler_mode = UpscalerMode::Quality;
                self.output_width = 2560;
                self.output_height = 1440;
                self.draw_scale_pct = 100;
                self.crowd_density_pct = 100;
                self.traffic_density_pct = 100;
                self.texture_detail_drop = 0;
                self.frame_gen_mult = 2;
            }
            QualityPreset::Custom => {}
        }
    }

    pub fn resolution_label(&self) -> String {
        match (self.output_width, self.output_height) {
            (1280, 720) => "720p".into(),
            (1920, 1080) => "1080p".into(),
            (2560, 1440) => "1440p".into(),
            (3840, 2160) => "4K".into(),
            (w, h) => format!("{w}×{h}"),
        }
    }

    pub fn has_valid_game_dir(&self) -> bool {
        self.game_dir
            .as_ref()
            .is_some_and(|dir| dir.join(GAME_EXE_NAME).is_file())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self {
            width: 1120.0,
            height: 700.0,
            maximized: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag: String,
    pub name: String,
    pub published_at: String,
    pub body_summary: Vec<String>,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    pub sha256_url: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DeckError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Config parse error: {0}")]
    Parse(String),
    #[error("Network error: {0}")]
    Network(String),
    #[error("Checksum mismatch: expected {expected}, got {actual}")]
    Checksum { expected: String, actual: String },
    #[error("Game executable ({GAME_EXE_NAME}) not found in folder")]
    MissingGameExe,
    #[error("Process error: {0}")]
    Process(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deck_config_defaults_start_without_curated_overrides() {
        let cfg = DeckConfig::default();
        assert_eq!(cfg.preset, QualityPreset::Good);
        assert_eq!(cfg.console, ConsoleProfile::SeriesS);
        assert!(cfg.extra_ini.is_empty());
        assert!(cfg.env_overrides.is_empty());
    }

    #[test]
    fn preset_captions_state_what_the_preset_sets() {
        assert_eq!(QualityPreset::Fast.short_hint(), "720p · 50% LOD");
        assert_eq!(QualityPreset::Max.short_hint(), "1440p · 100% LOD");
        assert_eq!(QualityPreset::Pretty.stop(), Some(2));
        assert_eq!(QualityPreset::Custom.stop(), None);
    }
}
