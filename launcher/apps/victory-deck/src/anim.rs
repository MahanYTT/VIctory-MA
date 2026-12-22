//! Frame-rate-independent animation engine (exponential damping + easing).
//!
//! Drives button hover blends, rolling FPS counters, smooth VRAM bars,
//! sliding preset indicator, tab entrance transitions, and theme cross-fades.

use deck_core::palette::Palette;
use std::collections::{HashMap, HashSet};

/// Exponentially damp `current` toward `target` using frame time `dt` (seconds).
pub fn damp(current: f32, target: f32, lambda: f32, dt: f32) -> f32 {
    let alpha = 1.0 - (-lambda * dt.clamp(0.0, 0.05)).exp();
    let next = current + (target - current) * alpha;
    if (next - target).abs() < 0.0005 {
        target
    } else {
        next
    }
}

pub fn ease_out_cubic(t: f32) -> f32 {
    let x = 1.0 - t.clamp(0.0, 1.0);
    1.0 - x * x * x
}

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

pub fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [lerp(a[0], b[0], t), lerp(a[1], b[1], t), lerp(a[2], b[2], t)]
}

pub fn lerp_rgba(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        lerp(a[0], b[0], t),
        lerp(a[1], b[1], t),
        lerp(a[2], b[2], t),
        lerp(a[3], b[3], t),
    ]
}

pub fn lerp_palette(cur: Palette, tgt: Palette, alpha: f32) -> Palette {
    Palette {
        bg_void: lerp_rgb(cur.bg_void, tgt.bg_void, alpha),
        bg_canvas: lerp_rgb(cur.bg_canvas, tgt.bg_canvas, alpha),
        bg_surface: lerp_rgb(cur.bg_surface, tgt.bg_surface, alpha),
        bg_elevated: lerp_rgb(cur.bg_elevated, tgt.bg_elevated, alpha),
        bg_panel: lerp_rgb(cur.bg_panel, tgt.bg_panel, alpha),
        line_subtle: lerp_rgba(cur.line_subtle, tgt.line_subtle, alpha),
        line_default: lerp_rgba(cur.line_default, tgt.line_default, alpha),
        ink_1: lerp_rgb(cur.ink_1, tgt.ink_1, alpha),
        ink_2: lerp_rgb(cur.ink_2, tgt.ink_2, alpha),
        ink_3: lerp_rgb(cur.ink_3, tgt.ink_3, alpha),
        green: lerp_rgb(cur.green, tgt.green, alpha),
        green_soft: lerp_rgb(cur.green_soft, tgt.green_soft, alpha),
        green_deep: lerp_rgb(cur.green_deep, tgt.green_deep, alpha),
        green_ink: lerp_rgb(cur.green_ink, tgt.green_ink, alpha),
        partner: lerp_rgb(cur.partner, tgt.partner, alpha),
        partner_soft: lerp_rgb(cur.partner_soft, tgt.partner_soft, alpha),
        partner_deep: lerp_rgb(cur.partner_deep, tgt.partner_deep, alpha),
        partner_ink: lerp_rgb(cur.partner_ink, tgt.partner_ink, alpha),
        amber: lerp_rgb(cur.amber, tgt.amber, alpha),
        is_dark: tgt.is_dark,
    }
}

pub struct AnimState {
    pub phase: f32,
    pub palette: Palette,
    pub fps_mid: f32,
    pub base_low: f32,
    pub base_high: f32,
    pub shown_low: f32,
    pub shown_high: f32,
    pub vram_ratio: f32,
    pub warn_mix: f32,
    pub speed_s_hi: f32,
    pub speed_x_hi: f32,
    pub dl_progress: f32,
    pub preset_pos: f32,
    pub tab_enter: f32,
    pub settings_tab_pos: f32,
    pub settings_enter: f32,
    pub mode_pos: f32,
    hovered: HashSet<&'static str>,
    hover_t: HashMap<&'static str, f32>,
    pressed: HashSet<&'static str>,
    press_t: HashMap<&'static str, f32>,
    toggle_t: HashMap<&'static str, f32>,
}

impl AnimState {
    pub fn new(initial_palette: Palette) -> Self {
        Self {
            phase: 0.0,
            palette: initial_palette,
            fps_mid: 0.0,
            base_low: 0.0,
            base_high: 0.0,
            shown_low: 0.0,
            shown_high: 0.0,
            vram_ratio: 0.0,
            warn_mix: 0.0,
            speed_s_hi: 0.0,
            speed_x_hi: 0.0,
            dl_progress: 0.0,
            preset_pos: 1.0,
            tab_enter: 0.0,
            settings_tab_pos: 0.0,
            settings_enter: 1.0,
            mode_pos: 0.0,
            hovered: HashSet::new(),
            hover_t: HashMap::new(),
            pressed: HashSet::new(),
            press_t: HashMap::new(),
            toggle_t: HashMap::new(),
        }
    }

    pub fn set_hover(&mut self, id: &'static str, active: bool) {
        if active {
            self.hovered.insert(id);
            self.hover_t.entry(id).or_insert(0.0);
        } else {
            self.hovered.remove(id);
        }
    }

    pub fn set_press(&mut self, id: &'static str, active: bool) {
        if active {
            self.pressed.insert(id);
            self.press_t.entry(id).or_insert(0.0);
        } else {
            self.pressed.remove(id);
        }
    }

    /// Clears stuck hover/press states when the window loses focus or minimizes.
    pub fn clear_pointer(&mut self) {
        self.hovered.clear();
        self.pressed.clear();
    }

    pub fn hover(&self, id: &'static str) -> f32 {
        self.hover_t.get(id).copied().unwrap_or(0.0)
    }

    pub fn press(&self, id: &'static str) -> f32 {
        self.press_t.get(id).copied().unwrap_or(0.0)
    }

    pub fn trigger_tab_enter(&mut self) {
        self.tab_enter = 0.0;
    }

    pub fn trigger_settings_enter(&mut self) {
        self.settings_enter = 0.0;
    }

    pub fn toggle_val(&self, key: &'static str, on: bool) -> f32 {
        self.toggle_t
            .get(key)
            .copied()
            .unwrap_or(if on { 1.0 } else { 0.0 })
    }

    pub fn step_toggle(&mut self, key: &'static str, on: bool, dt: f32) {
        let tgt = if on { 1.0 } else { 0.0 };
        let entry = self.toggle_t.entry(key).or_insert(tgt);
        *entry = damp(*entry, tgt, 18.0, dt);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        dt: f32,
        target_palette: Palette,
        base_low: u32,
        base_high: u32,
        shown_low: u32,
        shown_high: u32,
        vram_ratio: f32,
        is_warn: bool,
        speed_s_hi: u32,
        speed_x_hi: u32,
        dl_progress: f32,
        preset_pos: f32,
        settings_tab_pos: f32,
        pro_mode: bool,
    ) {
        let dt = dt.clamp(0.001, 0.05);
        self.phase = (self.phase + dt * 1.45) % (std::f32::consts::TAU * 200.0);

        // Smooth palette cross-fade (~180ms settle).
        let pal_alpha = 1.0 - (-11.0 * dt).exp();
        self.palette = lerp_palette(self.palette, target_palette, pal_alpha);

        // Smooth rolling FPS counters & VRAM bar (~220ms settle, counts cleanly from 0 on boot!).
        let mid_target = (shown_low + shown_high) as f32 * 0.5;
        self.fps_mid = damp(self.fps_mid, mid_target, 9.5, dt);
        self.base_low = damp(self.base_low, base_low as f32, 10.5, dt);
        self.base_high = damp(self.base_high, base_high as f32, 10.5, dt);
        self.shown_low = damp(self.shown_low, shown_low as f32, 9.5, dt);
        self.shown_high = damp(self.shown_high, shown_high as f32, 9.5, dt);
        self.vram_ratio = damp(self.vram_ratio, vram_ratio.clamp(0.0, 1.0), 8.5, dt);
        self.warn_mix = damp(self.warn_mix, if is_warn { 1.0 } else { 0.0 }, 10.0, dt);

        // FPS Lab comparison bars.
        self.speed_s_hi = damp(self.speed_s_hi, speed_s_hi as f32, 8.5, dt);
        self.speed_x_hi = damp(self.speed_x_hi, speed_x_hi as f32, 8.5, dt);

        // Liquid download progress bar.
        self.dl_progress = damp(self.dl_progress, dl_progress.clamp(0.0, 1.0), 10.0, dt);

        // Sliding preset pill + settings category rail + tab entrance reveals.
        self.preset_pos = damp(self.preset_pos, preset_pos, 14.0, dt);
        self.settings_tab_pos = damp(self.settings_tab_pos, settings_tab_pos, 15.0, dt);
        self.mode_pos = damp(self.mode_pos, if pro_mode { 1.0 } else { 0.0 }, 14.0, dt);
        self.tab_enter = damp(self.tab_enter, 1.0, 11.5, dt);
        self.settings_enter = damp(self.settings_enter, 1.0, 13.0, dt);

        // Smooth per-button hover & press blends.
        for (&id, val) in self.hover_t.iter_mut() {
            let tgt = if self.hovered.contains(id) { 1.0 } else { 0.0 };
            *val = damp(*val, tgt, 16.0, dt);
        }
        self.hover_t.retain(|_, v| *v > 0.002);

        for (&id, val) in self.press_t.iter_mut() {
            let tgt = if self.pressed.contains(id) { 1.0 } else { 0.0 };
            *val = damp(*val, tgt, 24.0, dt);
        }
        self.press_t.retain(|_, v| *v > 0.002);
    }
}
