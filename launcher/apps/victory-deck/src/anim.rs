//! Frame-rate-independent GPU animation state (exponential damping).
//!
//! Drives button hover/press blends, smooth toggle flips, sliding preset pill,
//! download progress smoothing, and palette cross-fades with zero fake metrics.

use deck_core::palette::Palette;
use std::collections::{HashMap, HashSet};

/// Exponentially damp `current` toward `target` using frame time `dt` (seconds).
pub fn damp(current: f32, target: f32, lambda: f32, dt: f32) -> f32 {
    let alpha = 1.0 - (-lambda * dt.clamp(0.0, 0.05)).exp();
    let next = current + (target - current) * alpha;
    if (next - target).abs() < 0.001 {
        target
    } else {
        next
    }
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
    let next_canvas = lerp_rgb(cur.bg_canvas, tgt.bg_canvas, alpha);
    Palette {
        bg_void: lerp_rgb(cur.bg_void, tgt.bg_void, alpha),
        bg_canvas: next_canvas,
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
        is_dark: if cur.is_dark == tgt.is_dark {
            tgt.is_dark
        } else {
            let lum = 0.2126 * next_canvas[0] + 0.7152 * next_canvas[1] + 0.0722 * next_canvas[2];
            lum < 0.5
        },
    }
}

pub struct AnimState {
    pub phase: f32,
    pub palette: Palette,
    pub dl_progress: f32,
    pub preset_pos: f32,
    hovered: HashSet<&'static str>,
    hover_t: HashMap<&'static str, f32>,
    pressed: HashSet<&'static str>,
    press_t: HashMap<&'static str, f32>,
    toggle_t: HashMap<&'static str, f32>,
}

impl AnimState {
    pub fn new(initial_palette: Palette, initial_preset_pos: f32) -> Self {
        Self {
            phase: 0.0,
            palette: initial_palette,
            dl_progress: 0.0,
            preset_pos: initial_preset_pos.clamp(0.0, 3.0),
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

    pub fn snap_preset(&mut self, pos: f32) {
        self.preset_pos = pos.clamp(0.0, 3.0);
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

    pub fn toggle_val(&self, key: &'static str, on: bool) -> f32 {
        self.toggle_t
            .get(key)
            .copied()
            .unwrap_or(if on { 1.0 } else { 0.0 })
    }

    pub fn step_toggle(&mut self, key: &'static str, on: bool, dt: f32) {
        let tgt = if on { 1.0 } else { 0.0 };
        let entry = self.toggle_t.entry(key).or_insert(tgt);
        *entry = damp(*entry, tgt, 24.0, dt);
    }

    fn palette_close(a: Palette, b: Palette) -> bool {
        let rgb_close = |x: [f32; 3], y: [f32; 3]| {
            (x[0] - y[0]).abs() < 0.002
                && (x[1] - y[1]).abs() < 0.002
                && (x[2] - y[2]).abs() < 0.002
        };
        a.is_dark == b.is_dark
            && rgb_close(a.bg_canvas, b.bg_canvas)
            && rgb_close(a.bg_surface, b.bg_surface)
            && rgb_close(a.green, b.green)
            && rgb_close(a.partner, b.partner)
            && rgb_close(a.ink_1, b.ink_1)
    }

    pub fn is_settling(
        &self,
        target_palette: Palette,
        dl_progress: f32,
        preset_pos: f32,
        toggles: &[(&'static str, bool)],
    ) -> bool {
        if !Self::palette_close(self.palette, target_palette)
            || (self.dl_progress - dl_progress.clamp(0.0, 1.0)).abs() > 0.002
            || (self.preset_pos - preset_pos).abs() > 0.002
        {
            return true;
        }
        for (&id, &val) in &self.hover_t {
            let tgt = if self.hovered.contains(id) { 1.0 } else { 0.0 };
            if (val - tgt).abs() > 0.004 {
                return true;
            }
        }
        for &id in &self.hovered {
            if self.hover_t.get(id).copied().unwrap_or(0.0) < 0.996 {
                return true;
            }
        }
        for (&id, &val) in &self.press_t {
            let tgt = if self.pressed.contains(id) { 1.0 } else { 0.0 };
            if (val - tgt).abs() > 0.004 {
                return true;
            }
        }
        for &(key, on) in toggles {
            let tgt = if on { 1.0 } else { 0.0 };
            if let Some(&cur) = self.toggle_t.get(key)
                && (cur - tgt).abs() > 0.003
            {
                return true;
            }
        }
        false
    }

    pub fn step(
        &mut self,
        dt: f32,
        target_palette: Palette,
        dl_progress: f32,
        preset_pos: f32,
    ) {
        let dt = dt.clamp(0.001, 0.05);
        self.phase = (self.phase + dt * 1.15) % (std::f32::consts::TAU * 200.0);

        if Self::palette_close(self.palette, target_palette) {
            self.palette = target_palette;
        } else {
            let pal_alpha = 1.0 - (-14.0 * dt).exp();
            self.palette = lerp_palette(self.palette, target_palette, pal_alpha);
        }

        self.dl_progress = damp(self.dl_progress, dl_progress.clamp(0.0, 1.0), 14.0, dt);
        self.preset_pos = damp(self.preset_pos, preset_pos, 20.0, dt);

        for (&id, val) in self.hover_t.iter_mut() {
            let tgt = if self.hovered.contains(id) { 1.0 } else { 0.0 };
            *val = damp(*val, tgt, 22.0, dt);
        }
        self.hover_t.retain(|_, v| *v > 0.003);

        for (&id, val) in self.press_t.iter_mut() {
            let tgt = if self.pressed.contains(id) { 1.0 } else { 0.0 };
            *val = damp(*val, tgt, 30.0, dt);
        }
        self.press_t.retain(|_, v| *v > 0.003);
    }
}
