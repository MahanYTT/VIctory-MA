//! What a painted telemetry panel is drawn from: the figures and 2-minute
//! rolling history of the moment ([`Snapshot`]) and the Vice Obsidian palette.

/// The figures a painted panel is drawn from, taken every half second.
#[derive(Clone)]
pub(super) struct Snapshot {
    /// True for the full Medium studio telemetry card; false for the Compact HUD card.
    pub(super) mode_medium: bool,
    /// Title's frame rate, presented screen rate (including FG), frame time, 1% low, worst frame.
    pub(super) fps: f64,
    pub(super) screen_fps: f64,
    pub(super) frame_ms: f64,
    pub(super) low1_fps: f64,
    pub(super) worst_ms: f64,
    /// Whether any frame counts yet (at least 100 warm frames for 1% low).
    pub(super) counted: bool,
    /// Frame generation status (`"FG 2X"`..`"FG 6X"`, `"FSR 2X"`, `"MVFG 2X"`, or `"FG"` when off).
    pub(super) fg_label: &'static str,
    pub(super) fg_value: String,
    pub(super) fg_active: bool,
    /// Active upscaler (`"DLSS"`, `"FSR 4"`, `"FSR 3"`, `"DITTO"`, `"UPSCALER"`).
    pub(super) upscaler_label: &'static str,
    pub(super) upscaler_value: String,
    /// Low-latency provider (`"REFLEX ON + BOOST"`, `"REFLEX ON"`, `"ANTI-LAG 2"`, or `"OFF"`).
    pub(super) latency_value: String,
    pub(super) latency_active: bool,
    /// Hardware DXR 1.1 ray tracing active.
    pub(super) rt_active: bool,
    /// Per-second GPU / submission metrics.
    pub(super) draws: f64,
    pub(super) dropped: f64,
    pub(super) prepare_ms: f64,
    pub(super) gpu_busy_pct: f64,
    pub(super) copy_back_ms: f64,
    /// Host RAM / VRAM / CPU figures.
    pub(super) ram_gb: f64,
    pub(super) free_ram_gb: f64,
    pub(super) total_ram_gb: f64,
    pub(super) vram_used_gb: f64,
    pub(super) vram_budget_gb: f64,
    pub(super) shared_gb: f64,
    pub(super) cpu_game_pct: f64,
    pub(super) cpu_pc_pct: f64,
    /// 4 rolling 190-sample ring buffers (`0.0..=1.0`): `[FPS, CPU, RAM, VRAM]`.
    pub(super) history: [Vec<f32>; 4],
    pub(super) height: u32,
}

#[cfg(test)]
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            mode_medium: false,
            fps: 60.0,
            screen_fps: 60.0,
            frame_ms: 16.7,
            low1_fps: 56.0,
            worst_ms: 21.0,
            counted: true,
            fg_label: "FG",
            fg_value: "OFF".to_owned(),
            fg_active: false,
            upscaler_label: "DLSS",
            upscaler_value: "QUALITY (M)".to_owned(),
            latency_value: "REFLEX ON".to_owned(),
            latency_active: true,
            rt_active: false,
            draws: 5200.0,
            dropped: 0.0,
            prepare_ms: 2.1,
            gpu_busy_pct: 74.0,
            copy_back_ms: 0.4,
            ram_gb: 11.4,
            free_ram_gb: 14.2,
            total_ram_gb: 32.0,
            vram_used_gb: 8.6,
            vram_budget_gb: 14.0,
            shared_gb: 0.5,
            cpu_game_pct: 28.0,
            cpu_pc_pct: 36.0,
            history: [
                vec![0.8; 32],
                vec![0.3; 32],
                vec![0.35; 32],
                vec![0.6; 32],
            ],
            height: 941,
        }
    }
}

/// Linearly blends `a` toward `b` by `num / den`.
#[inline]
pub(super) fn blend_rgb(a: [u8; 3], b: [u8; 3], num: u32, den: u32) -> [u8; 3] {
    if den == 0 {
        return a;
    }
    let n = num.min(den);
    let inv = den - n;
    std::array::from_fn(|i| {
        ((u32::from(a[i]) * inv + u32::from(b[i]) * n + den / 2) / den) as u8
    })
}

// Palette (sRGB 0..255), Vice City Obsidian-Plum.
pub(super) const O_SURFACE: [u8; 3] = [21, 16, 34];      // #151022
pub(super) const O_SURFACE_ALT: [u8; 3] = [18, 14, 29];  // #120E1D
pub(super) const O_WELL: [u8; 3] = [10, 8, 18];          // #0A0812
pub(super) const O_BORDER: [u8; 3] = [62, 48, 90];       // #3E305A
pub(super) const O_BORDER_SOFT: [u8; 3] = [42, 33, 64];  // #2A2140
pub(super) const O_DIVIDER: [u8; 3] = [44, 34, 67];      // #2C2243
pub(super) const O_GRAPH_BG: [u8; 3] = [18, 13, 30];     // #120D1E
pub(super) const O_GRAPH_GRID: [u8; 3] = [34, 26, 54];   // #221A36
pub(super) const O_WHITE: [u8; 3] = [238, 233, 248];     // #EEE9F8
pub(super) const O_LABEL: [u8; 3] = [200, 192, 222];     // #C8C0DE
pub(super) const O_MUTED: [u8; 3] = [144, 134, 172];     // #9086AC
pub(super) const O_CYAN: [u8; 3] = [92, 235, 255];       // #5CEBFF
pub(super) const O_MINT: [u8; 3] = [92, 255, 184];       // #5CFFB8
pub(super) const O_MINT_BG: [u8; 3] = [15, 46, 38];      // #0F2E26
pub(super) const O_PINK: [u8; 3] = [255, 79, 163];       // #FF4FA3
pub(super) const O_AMBER: [u8; 3] = [255, 190, 92];      // #FFBE5C
pub(super) const O_CORAL: [u8; 3] = [255, 108, 138];     // #FF6C8A
pub(super) const O_SHADOW: [u8; 3] = [5, 3, 10];         // #05030A
