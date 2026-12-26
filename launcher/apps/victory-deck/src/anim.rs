//! Frame-rate-independent motion primitives.
//!
//! Every moving part steps by elapsed time, never by frame count, so 60 Hz and
//! 240 Hz panels show the same motion. Widgets own their motion state and ask
//! for the next frame themselves (`controls`, `halftone`, `smooth_scroll`); the
//! one thing animated by the application is the palette cross-fade, because it
//! recolours the whole tree.
//!
//! Everything here lands *exactly* on its target. A value that only approaches
//! it would keep requesting frames forever, and a settled launcher draws none.

use deck_core::palette::Palette;
use std::time::Instant;

/// Seconds a palette cross-fade takes.
const FADE_SECS: f32 = 0.20;
/// First step of a motion that starts from rest.
const FIRST_FRAME: f32 = 1.0 / 120.0;
/// Longest step taken in one frame, so a stall resumes instead of teleporting.
const LONGEST_FRAME: f32 = 0.05;

/// Exponentially damps `current` toward `target` over `dt` seconds.
pub fn damp(current: f32, target: f32, lambda: f32, dt: f32) -> f32 {
    let next = current + (target - current) * (1.0 - (-lambda * dt).exp());
    if (next - target).abs() < 0.001 { target } else { next }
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

/// Frame clock of one motion.
///
/// A widget that has been still for a minute must not see that minute as its
/// first `dt`: the motion would begin with a jump over most of its distance.
#[derive(Debug, Clone, Copy, Default)]
pub struct Clock(Option<Instant>);

impl Clock {
    /// Seconds since this motion's previous frame.
    pub fn tick(&mut self, now: Instant) -> f32 {
        let dt = self.0.map_or(FIRST_FRAME, |prev| {
            now.saturating_duration_since(prev).as_secs_f32().min(LONGEST_FRAME)
        });
        self.0 = Some(now);
        dt
    }

    /// Marks the motion as finished.
    pub fn rest(&mut self) {
        self.0 = None;
    }
}

/// Damped spring stepped by its closed-form solution, so a long frame lands
/// where many short ones would.
#[derive(Debug, Clone, Copy, Default)]
pub struct Spring {
    pub pos: f32,
    vel: f32,
}

impl Spring {
    pub fn snap(&mut self, pos: f32) {
        *self = Self { pos, vel: 0.0 };
    }

    /// Steps toward `target`; `stiffness` is the angular frequency in rad/s and
    /// `damping` the ratio, below 1. Returns whether it is still moving.
    pub fn step(&mut self, target: f32, stiffness: f32, damping: f32, dt: f32) -> bool {
        let decay = damping * stiffness;
        let freq = stiffness * (1.0 - damping * damping).sqrt();
        let (sin, cos) = (freq * dt).sin_cos();
        let envelope = (-decay * dt).exp();
        let x0 = self.pos - target;
        let b = (self.vel + decay * x0) / freq;
        let x = envelope * (x0 * cos + b * sin);
        self.vel = envelope * freq * (b * cos - x0 * sin) - decay * x;
        self.pos = target + x;
        if x.abs() < 0.001 && self.vel.abs() < 0.02 {
            self.snap(target);
        }
        self.pos != target
    }
}

pub fn lerp_palette(a: Palette, b: Palette, t: f32) -> Palette {
    Palette {
        bg_void: lerp_rgb(a.bg_void, b.bg_void, t),
        bg_canvas: lerp_rgb(a.bg_canvas, b.bg_canvas, t),
        bg_surface: lerp_rgb(a.bg_surface, b.bg_surface, t),
        bg_elevated: lerp_rgb(a.bg_elevated, b.bg_elevated, t),
        bg_panel: lerp_rgb(a.bg_panel, b.bg_panel, t),
        line_subtle: lerp_rgba(a.line_subtle, b.line_subtle, t),
        line_default: lerp_rgba(a.line_default, b.line_default, t),
        ink_1: lerp_rgb(a.ink_1, b.ink_1, t),
        ink_2: lerp_rgb(a.ink_2, b.ink_2, t),
        ink_3: lerp_rgb(a.ink_3, b.ink_3, t),
        green: lerp_rgb(a.green, b.green, t),
        green_soft: lerp_rgb(a.green_soft, b.green_soft, t),
        green_hover: lerp_rgb(a.green_hover, b.green_hover, t),
        accent: lerp_rgb(a.accent, b.accent, t),
        green_deep: lerp_rgb(a.green_deep, b.green_deep, t),
        green_ink: lerp_rgb(a.green_ink, b.green_ink, t),
        partner: lerp_rgb(a.partner, b.partner, t),
        partner_soft: lerp_rgb(a.partner_soft, b.partner_soft, t),
        partner_deep: lerp_rgb(a.partner_deep, b.partner_deep, t),
        partner_ink: lerp_rgb(a.partner_ink, b.partner_ink, t),
        amber: lerp_rgb(a.amber, b.amber, t),
        is_dark: if t < 0.5 { a.is_dark } else { b.is_dark },
    }
}

/// The palette on screen, and the cross-fade bringing in the next one.
pub struct AnimState {
    pub palette: Palette,
    fade: Option<Fade>,
}

struct Fade {
    from: Palette,
    to: Palette,
    t: f32,
    clock: Clock,
}

impl AnimState {
    pub fn new(palette: Palette) -> Self {
        Self { palette, fade: None }
    }

    /// Starts cross-fading from whatever is on screen now.
    pub fn fade_to(&mut self, to: Palette) {
        self.fade = Some(Fade { from: self.palette, to, t: 0.0, clock: Clock::default() });
    }

    /// Ends any running fade on its final colours.
    pub fn finish(&mut self) {
        if let Some(fade) = self.fade.take() {
            self.palette = fade.to;
        }
    }

    pub fn is_animating(&self) -> bool {
        self.fade.is_some()
    }

    pub fn step(&mut self, now: Instant) {
        let Some(fade) = &mut self.fade else {
            return;
        };
        fade.t += fade.clock.tick(now) / FADE_SECS;
        if fade.t >= 1.0 {
            self.finish();
        } else {
            let eased = fade.t * fade.t * (3.0 - 2.0 * fade.t);
            self.palette = lerp_palette(fade.from, fade.to, eased);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_core::ThemeKind;
    use std::time::Duration;

    #[test]
    fn a_motion_lands_exactly_on_its_target_at_any_refresh_rate() {
        for hz in [30.0_f32, 60.0, 144.0, 240.0, 500.0] {
            let dt = 1.0 / hz;
            let mut v = 0.0;
            let mut s = Spring::default();
            let mut secs = 0.0;
            while v != 1.0 || s.pos != 1.0 {
                v = damp(v, 1.0, 22.0, dt);
                s.step(1.0, 26.0, 0.9, dt);
                secs += dt;
                assert!(secs < 0.8, "still moving after {secs}s at {hz} Hz");
            }
        }
    }

    #[test]
    fn one_long_frame_equals_many_short_ones() {
        let mut long = Spring::default();
        long.step(1.0, 26.0, 0.8, 0.048);
        let mut short = Spring::default();
        for _ in 0..12 {
            short.step(1.0, 26.0, 0.8, 0.004);
        }
        assert!((long.pos - short.pos).abs() < 1e-3, "{} vs {}", long.pos, short.pos);
    }

    #[test]
    fn a_motion_starting_from_rest_does_not_count_the_time_it_was_still() {
        let mut clock = Clock::default();
        let t0 = Instant::now();
        clock.tick(t0);
        clock.rest();
        assert_eq!(clock.tick(t0 + Duration::from_secs(60)), FIRST_FRAME);
        assert_eq!(clock.tick(t0 + Duration::from_secs(120)), LONGEST_FRAME);
    }

    #[test]
    fn a_fade_ends_on_the_new_palette_and_goes_quiet() {
        let mut anim = AnimState::new(Palette::for_theme(ThemeKind::DotMatrixDark));
        let light = Palette::for_theme(ThemeKind::MaLightMist);
        anim.fade_to(light);
        let t0 = Instant::now();
        let mut frames = 0;
        while anim.is_animating() {
            anim.step(t0 + Duration::from_millis(frames * 7));
            frames += 1;
            assert!(frames < 100);
        }
        assert_eq!(anim.palette.bg_canvas, light.bg_canvas);
        assert!(!anim.palette.is_dark);
    }
}
