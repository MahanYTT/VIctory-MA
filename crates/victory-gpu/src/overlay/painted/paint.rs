//! What a painted telemetry panel is drawn from: the figures and 2-minute
//! rolling history of the moment ([`Snapshot`]) and the Victory Green + Vice
//! Coral dot-matrix palette (MA Music lineage).

/// The figures a painted panel is drawn from, sampled every half second and
/// smoothly animated between samples on the paint thread.
#[derive(Clone)]
pub(super) struct Snapshot {
    /// True for the full Medium studio telemetry card; false for the Compact HUD card.
    pub(super) mode_medium: bool,
    /// Title's real frame rate, presented screen rate (including FG), frame time, 1% low, worst frame.
    pub(super) fps: f64,
    pub(super) screen_fps: f64,
    pub(super) frame_ms: f64,
    pub(super) low1_fps: f64,
    pub(super) worst_ms: f64,
    /// Animated FPS direction (`-1.0` dipping toward Coral, `0.0` steady Green, `+1.0` rising Pistachio).
    pub(super) trend: f32,
    /// Whether any frame counts yet (at least 100 warm frames for 1% low).
    pub(super) counted: bool,
    /// Frame generation status (`"FG 2X"`..`"FG 6X"`, `"FSR 2X"`, or `"FG"` when off).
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
            trend: 0.0,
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

/// Blends `a` toward `b` by `t` (`0.0..=1.0`).
#[inline]
pub(super) fn mix_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let f = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * f).round() as u8)
}

// Palette (sRGB 0..255): Obsidian Charcoal + Victory Green + Vice Coral (MA Music lineage).
pub(super) const O_BACKDROP: [[f32; 3]; 4] = [
    [11.0, 15.0, 12.0], // top-left
    [19.0, 27.0, 21.0], // top-right
    [8.0, 11.0, 9.0],   // bottom-left
    [14.0, 20.0, 16.0], // bottom-right
];
pub(super) const O_SURFACE: [u8; 3] = [14, 19, 16];      // #0E1310
pub(super) const O_SURFACE_ALT: [u8; 3] = [19, 26, 21];  // #131A15
pub(super) const O_WELL: [u8; 3] = [8, 11, 9];           // #080B09
pub(super) const O_BORDER_SOFT: [u8; 3] = [31, 42, 34];  // #1F2A22
pub(super) const O_DIVIDER: [u8; 3] = [34, 45, 37];      // #222D25
pub(super) const O_GRAPH_BG: [u8; 3] = [11, 15, 12];     // #0B0F0C
pub(super) const O_GRAPH_GRID: [u8; 3] = [24, 34, 27];   // #18221B
pub(super) const O_WHITE: [u8; 3] = [243, 247, 241];     // #F3F7F1
pub(super) const O_LABEL: [u8; 3] = [180, 190, 176];     // #B4BEB0
pub(super) const O_MUTED: [u8; 3] = [118, 128, 115];     // #768073
pub(super) const O_GREEN: [u8; 3] = [155, 240, 106];     // #9BF06A (Victory Green)
pub(super) const O_PISTACHIO: [u8; 3] = [220, 244, 202]; // #DCF4CA (MA Music highlight)
pub(super) const O_GREEN_BG: [u8; 3] = [22, 48, 20];     // #163014
pub(super) const O_CORAL: [u8; 3] = [255, 93, 77];       // #FF5D4D (Vice Coral partner)
pub(super) const O_AMBER: [u8; 3] = [255, 196, 87];      // #FFC457
pub(super) const O_SHADOW: [u8; 3] = [4, 7, 5];          // #040705
