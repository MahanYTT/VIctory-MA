//! Radial response for each physical stick during gameplay. Scaling the
//! magnitude preserves direction, including diagonals beyond the unit circle.
//! Menus and wheels keep full travel for selection. Keyboard and mouse
//! emulation merges after shaping.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use victory_game::settings::Stick;

use super::PadState;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Response {
    sensitivity: f32,
    quadratic: bool,
}

impl Response {
    /// Unmodified stick response.
    const PLAIN: Self = Self { sensitivity: 1.0, quadratic: false };

    fn shape(self, x: f32, y: f32) -> (f32, f32) {
        if self == Self::PLAIN {
            return (x, y);
        }
        let reach = x.hypot(y);
        if reach == 0.0 || !reach.is_finite() {
            return (x, y);
        }
        let pushed = reach.min(1.0);
        let eased = if self.quadratic { pushed * pushed } else { pushed };
        let scale = (eased * self.sensitivity).min(1.0) / pushed;
        (x * scale, y * scale)
    }
}

struct Setting {
    percent: AtomicU32,
    quadratic: AtomicBool,
}

impl Setting {
    const fn new() -> Self {
        Self { percent: AtomicU32::new(100), quadratic: AtomicBool::new(false) }
    }

    fn set_sensitivity(&self, factor: f64) {
        self.percent.store((factor * 100.0).round() as u32, Relaxed);
    }

    fn response(&self) -> Response {
        Response { sensitivity: self.percent.load(Relaxed) as f32 / 100.0, quadratic: self.quadratic.load(Relaxed) }
    }
}

static LEFT: Setting = Setting::new();
static RIGHT: Setting = Setting::new();

fn setting(stick: Stick) -> &'static Setting {
    match stick {
        Stick::Left => &LEFT,
        Stick::Right => &RIGHT,
    }
}

/// Sensitivity scale for `stick`; `1.0` leaves it untouched.
pub(crate) fn set_sensitivity(stick: Stick, factor: f64) {
    setting(stick).set_sensitivity(factor);
}

/// Enable quadratic small-move easing on `stick`.
pub(crate) fn set_quadratic(stick: Stick, on: bool) {
    setting(stick).quadratic.store(on, Relaxed);
}

/// Shape physical stick axes during gameplay while leaving scripted overrides
/// and menu/wheel navigation unmodified.
pub(super) fn shaped(
    pad: PadState,
    physical: Option<PadState>,
    slot_zero: Option<PadState>,
    gameplay: impl FnOnce() -> bool,
) -> PadState {
    let (mut left, mut right) = (LEFT.response(), RIGHT.response());
    if (left, right) == (Response::PLAIN, Response::PLAIN) {
        return pad;
    }
    if let Some(slot) = slot_zero.filter(|_| slot_zero != physical) {
        let raw = physical.unwrap_or_default();
        if (slot.left_x, slot.left_y) != (raw.left_x, raw.left_y)
            && (pad.left_x, pad.left_y) == (slot.left_x, slot.left_y)
        {
            left = Response::PLAIN;
        }
        if (slot.right_x, slot.right_y) != (raw.right_x, raw.right_y)
            && (pad.right_x, pad.right_y) == (slot.right_x, slot.right_y)
        {
            right = Response::PLAIN;
        }
    }
    with(pad, left, right, gameplay)
}

fn with(mut pad: PadState, left: Response, right: Response, gameplay: impl FnOnce() -> bool) -> PadState {
    if (left, right) == (Response::PLAIN, Response::PLAIN) || !gameplay() {
        return pad;
    }
    (pad.left_x, pad.left_y) = left.shape(pad.left_x, pad.left_y);
    (pad.right_x, pad.right_y) = right.shape(pad.right_x, pad.right_y);
    pad
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUADRATIC: Response = Response { quadratic: true, ..Response::PLAIN };

    fn strong(sensitivity: f32) -> Response {
        Response { sensitivity, ..Response::PLAIN }
    }

    fn near(a: (f32, f32), b: (f32, f32)) {
        assert!((a.0 - b.0).abs() < 1e-5 && (a.1 - b.1).abs() < 1e-5, "{a:?} {b:?}");
    }

    #[test]
    fn defaults_pass_readings_unchanged_and_quadratic_eases_small_moves() {
        assert_eq!(Setting::new().response(), Response::PLAIN);
        for (x, y) in [(0.0, 0.0), (0.013, -0.2), (1.0, 1.0), (-0.707, 0.708), (f32::NAN, 0.1)] {
            let (a, b) = Response::PLAIN.shape(x, y);
            assert_eq!((a.to_bits(), b.to_bits()), (x.to_bits(), y.to_bits()));
        }
        near(QUADRATIC.shape(0.5, 0.0), (0.25, 0.0));
        near(QUADRATIC.shape(-1.0, 0.0), (-1.0, 0.0));
        near(QUADRATIC.shape(0.9, 0.9), (0.9, 0.9));
        near(strong(0.5).shape(1.0, 0.0), (0.5, 0.0));
        near(strong(2.0).shape(0.8, 0.0), (1.0, 0.0));
    }
}
