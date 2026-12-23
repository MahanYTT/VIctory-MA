//! Procedural dot-matrix brand mark, seamless top-right window notch,
//! atmospheric halftone stage backdrop, sliding preset rail, toggle switch,
//! and download wave progress bar.

use crate::anim::lerp_rgb;
use crate::theme::{c3, c3a, c4};
use deck_core::palette::Palette;
use iced::mouse;
use iced::widget::canvas::{self, Frame, Geometry, Path, Stroke};
use iced::{Point, Rectangle, Size};

#[derive(Default)]
pub struct CachedCanvas<const N: usize> {
    cache: canvas::Cache,
    last_key: std::cell::Cell<Option<[u32; N]>>,
}

impl<const N: usize> CachedCanvas<N> {
    fn sync(&self, key: [u32; N]) {
        if self.last_key.get() != Some(key) {
            self.cache.clear();
            self.last_key.set(Some(key));
        }
    }
}

/// 5x5 dot-matrix "V" emblem (green + gently breathing coral top-center dot).
pub struct BrandMark {
    pub palette: Palette,
    pub pulse: f32,
}

impl<Message> canvas::Program<Message> for BrandMark {
    type State = ();
    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let p = self.palette;
        let pattern: [[u8; 5]; 5] = [
            [1, 0, 2, 0, 1],
            [1, 0, 0, 0, 1],
            [0, 3, 0, 3, 0],
            [0, 1, 0, 1, 0],
            [0, 0, 1, 0, 0],
        ];
        let step = bounds.width.min(bounds.height) / 5.0;
        for (ry, row) in pattern.iter().enumerate() {
            for (cx, &cell) in row.iter().enumerate() {
                if cell == 0 {
                    continue;
                }
                let r = if cell == 2 {
                    step * (0.34 + 0.06 * self.pulse)
                } else {
                    step * 0.37
                };
                let col = match cell {
                    1 => c3(p.green),
                    2 => c3(p.partner),
                    _ => c3(p.green_soft),
                };
                let center = Point::new(cx as f32 * step + step / 2.0, ry as f32 * step + step / 2.0);
                frame.fill(&Path::circle(center, r), col);
            }
        }
        vec![frame.into_geometry()]
    }
}

/// Seamless single-path hanging top-right window control notch with concave left fillet.
pub struct NotchBackdrop {
    pub palette: Palette,
}

impl<Message> canvas::Program<Message> for NotchBackdrop {
    type State = CachedCanvas<7>;
    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let e = self.palette.bg_elevated;
        let l = self.palette.line_default;
        state.sync([
            e[0].to_bits(),
            e[1].to_bits(),
            e[2].to_bits(),
            l[0].to_bits(),
            l[1].to_bits(),
            l[2].to_bits(),
            l[3].to_bits(),
        ]);
        let geom = state.cache.draw(renderer, bounds.size(), |frame| {
            let w = bounds.width;
            let h = bounds.height;
            let fillet = 14.0_f32.min(w * 0.25);
            let r = 12.0_f32.min(h * 0.5);
            let k = 0.552_284_8_f32;

            let shape = Path::new(|b| {
                b.move_to(Point::new(0.0, 0.0));
                b.line_to(Point::new(w, 0.0));
                b.line_to(Point::new(w, h));
                b.line_to(Point::new(fillet + r, h));
                b.bezier_curve_to(
                    Point::new(fillet + r * (1.0 - k), h),
                    Point::new(fillet, h - r * (1.0 - k)),
                    Point::new(fillet, h - r),
                );
                b.line_to(Point::new(fillet, fillet));
                b.bezier_curve_to(
                    Point::new(fillet, fillet * (1.0 - k)),
                    Point::new(fillet * (1.0 - k), 0.0),
                    Point::new(0.0, 0.0),
                );
                b.close();
            });
            frame.fill(&shape, c3(self.palette.bg_elevated));

            let edge = Path::new(|b| {
                b.move_to(Point::new(0.0, 0.5));
                b.bezier_curve_to(
                    Point::new(fillet * (1.0 - k), 0.5),
                    Point::new(fillet, fillet * (1.0 - k)),
                    Point::new(fillet, fillet),
                );
                b.line_to(Point::new(fillet, h - r));
                b.bezier_curve_to(
                    Point::new(fillet, h - r * (1.0 - k)),
                    Point::new(fillet + r * (1.0 - k), h - 0.5),
                    Point::new(fillet + r, h - 0.5),
                );
                b.line_to(Point::new(w, h - 0.5));
            });
            frame.stroke(
                &edge,
                Stroke::default()
                    .with_color(c4(self.palette.line_default))
                    .with_width(1.0),
            );
        });
        vec![geom]
    }
}

/// Smooth animated toggle switch pill (Victory Green when on, calm slate when off).
pub struct ToggleSwitch {
    pub palette: Palette,
    pub t: f32,
    pub hover: f32,
}

impl<Message> canvas::Program<Message> for ToggleSwitch {
    type State = ();
    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let p = self.palette;
        let t = self.t.clamp(0.0, 1.0);
        let w = bounds.width.max(36.0);
        let h = bounds.height.max(20.0);
        let radius = h * 0.5;

        let off_bg = lerp_rgb(p.bg_elevated, p.ink_1, 0.08 + 0.06 * self.hover);
        let on_bg = lerp_rgb(p.green, p.green_soft, 0.22 * self.hover);
        let track_col = lerp_rgb(off_bg, on_bg, t);
        let track = Path::rounded_rectangle(Point::new(0.5, 0.5), Size::new(w - 1.0, h - 1.0), radius.into());
        frame.fill(&track, c3(track_col));
        let border_col = lerp_rgb(
            lerp_rgb(p.bg_elevated, p.ink_1, 0.22 + 0.16 * self.hover),
            p.green,
            t,
        );
        frame.stroke(
            &track,
            Stroke::default().with_color(c3(border_col)).with_width(1.0),
        );

        let pad = 3.0;
        let knob_r = (h - pad * 2.0) * 0.5;
        let x0 = pad + knob_r;
        let x1 = w - pad - knob_r;
        let cx = x0 + (x1 - x0) * t;
        let knob_col = lerp_rgb(p.ink_1, p.green_ink, t);
        frame.fill(&Path::circle(Point::new(cx, h * 0.5), knob_r), c3(knob_col));
        vec![frame.into_geometry()]
    }
}

/// Smooth sliding green highlight pill behind the 4 preset buttons.
pub struct PresetRail {
    pub palette: Palette,
    pub pos: f32,
    pub visible: bool,
}

impl<Message> canvas::Program<Message> for PresetRail {
    type State = CachedCanvas<8>;
    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let p = self.palette;
        let key = [
            bounds.width.to_bits(),
            bounds.height.to_bits(),
            (self.pos * 100.0).round() as u32,
            u32::from(self.visible),
            p.bg_surface[0].to_bits(),
            p.green[0].to_bits(),
            p.green[1].to_bits(),
            p.green[2].to_bits(),
        ];
        state.sync(key);
        let geom = state.cache.draw(renderer, bounds.size(), |frame| {
            if !self.visible {
                return;
            }
            let gap = 6.0_f32;
            let pad = 5.0_f32;
            let inner_w = (bounds.width - pad * 2.0 - gap * 3.0).max(1.0);
            let slot_w = inner_w / 4.0;
            let x = pad + self.pos.clamp(0.0, 3.0) * (slot_w + gap);
            let h = (bounds.height - pad * 2.0).max(1.0);
            let border_col = lerp_rgb(p.bg_surface, p.green, 0.54);
            let fill_bg = lerp_rgb(p.bg_surface, p.green, 0.14);
            let outer = Path::rounded_rectangle(
                Point::new(x, pad),
                Size::new(slot_w.max(4.0), h.max(4.0)),
                8.0.into(),
            );
            frame.fill(&outer, c3(border_col));
            let inner = Path::rounded_rectangle(
                Point::new(x + 1.0, pad + 1.0),
                Size::new((slot_w - 2.0).max(2.0), (h - 2.0).max(2.0)),
                7.0.into(),
            );
            frame.fill(&inner, c3(fill_bg));
        });
        vec![geom]
    }
}

/// Subtle, refined atmospheric halftone wave field for the PLAY launch stage.
pub struct HeroMatrix {
    pub palette: Palette,
    pub phase: f32,
    pub intensity: f32,
}

impl<Message> canvas::Program<Message> for HeroMatrix {
    type State = ();
    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let cell = 12.0_f32;
        let cols = (bounds.width / cell).floor().max(1.0) as usize;
        let rows = (bounds.height / cell).floor().max(1.0) as usize;
        let ox = (bounds.width - cols as f32 * cell) * 0.5 + cell * 0.5;
        let oy = (bounds.height - rows as f32 * cell) * 0.5 + cell * 0.5;
        let t = self.phase;
        let p = self.palette;
        let scale = self.intensity.clamp(0.1, 1.0);

        for r in 0..rows {
            for c in 0..cols {
                let nx = if cols > 1 { (c as f32 / (cols - 1) as f32) * 2.0 - 1.0 } else { 0.0 };
                let ny = if rows > 1 { (r as f32 / (rows - 1) as f32) * 2.0 - 1.0 } else { 0.0 };
                let dist = ((nx * 0.90).powi(2) + (ny * 1.18).powi(2)).sqrt();
                let env = (1.0 - (dist / 0.98).powf(2.0)).max(0.0);
                if env <= 0.02 {
                    continue;
                }

                // Gentle flowing wave field with crisp emerald + coral halftone dots.
                let wave_a = 0.5 + 0.5 * (nx * 3.4 - t * 1.05 + (ny * 2.2).sin() * 0.9).sin();
                let wave_b = 0.5 + 0.5 * (ny * 3.8 + t * 0.72 - nx * 1.6).cos();
                let band = (-(ny + 0.04 + (nx * 2.0 - t * 0.75).sin() * 0.16).powi(2) / 0.30).exp();
                let raw = (wave_a * 0.62 + wave_b * 0.38) * (0.48 + band * 0.85);
                let v = (raw * env * 1.18 * scale).min(1.0);
                if v < 0.07 {
                    continue;
                }

                let coral_zone = ((nx - 0.24) * 1.65).clamp(0.0, 1.0)
                    * (-((ny - 0.06 + nx * 0.12) / 0.40).powi(2)).exp();
                let color = if coral_zone > 0.34 && v > 0.30 {
                    if coral_zone > 0.58 {
                        c3a(p.partner, (0.58 + v * 0.40).min(0.96))
                    } else {
                        c3a(p.partner_soft, (0.42 + v * 0.40).min(0.84))
                    }
                } else if v > 0.62 {
                    c3a(if c % 2 == 0 { p.green_soft } else { p.green }, (0.54 + v * 0.40).min(0.94))
                } else if v > 0.38 {
                    c3a(p.green, (0.32 + v * 0.48).min(0.82))
                } else {
                    c3a(p.green_soft, (0.12 + v * 0.36).min(0.50))
                };

                let x = ox + c as f32 * cell;
                let y = oy + r as f32 * cell;
                if v >= 0.38 {
                    let rad = cell * 0.14 + ((v - 0.38) / 0.62) * (cell * 0.28);
                    frame.fill(&Path::circle(Point::new(x, y), rad), color);
                } else if v >= 0.20 {
                    let bw = cell * (0.32 + (v - 0.20) * 0.75);
                    let bh = (cell * 0.15).max(1.7);
                    frame.fill_rectangle(Point::new(x - bw * 0.5, y - bh * 0.5), Size::new(bw, bh), color);
                } else {
                    let bh = cell * (0.24 + v * 0.65);
                    let bw = (cell * 0.11).max(1.2);
                    frame.fill_rectangle(Point::new(x - bw * 0.5, y - bh * 0.5), Size::new(bw, bh), color);
                }
            }
        }
        vec![frame.into_geometry()]
    }
}

/// Sleek dot-matrix progress bar for GitHub downloads (compact & crisp when idle).
pub struct DownloadWave {
    pub palette: Palette,
    pub progress: f32,
    pub phase: f32,
    pub active: bool,
}

impl<Message> canvas::Program<Message> for DownloadWave {
    type State = ();
    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let p = self.palette;
        let bg = Path::rounded_rectangle(Point::ORIGIN, bounds.size(), 8.0.into());
        frame.fill(&bg, c3a(p.bg_void, 0.72));

        let cell = 8.5_f32;
        let cols = (bounds.width / cell).floor().max(1.0) as usize;
        let rows = (bounds.height / cell).floor().max(1.0) as usize;
        let ox = (bounds.width - cols as f32 * cell) * 0.5 + cell * 0.5;
        let oy = (bounds.height - rows as f32 * cell) * 0.5 + cell * 0.5;
        let prog = self.progress.clamp(0.0, 1.0);

        for r in 0..rows {
            for c in 0..cols {
                let u = if cols > 1 { c as f32 / (cols - 1) as f32 } else { 0.0 };
                let ny = if rows > 1 { (r as f32 / (rows - 1) as f32) * 2.0 - 1.0 } else { 0.0 };
                let amp = if self.active { 0.25 } else { 0.12 };
                let wave_h = 0.34 + amp * (u * 11.0 + self.phase * 1.4).sin() + 0.10 * (u * 5.0).cos();
                let band = (1.0 - ny.abs() / (wave_h + 0.18)).max(0.0);
                let (v, col) = if u <= prog && prog > 0.001 {
                    let edge = self.active && u > prog - 0.07 && prog < 0.999;
                    let v = (0.38 + band * 0.68).min(1.0);
                    let col = if edge {
                        c3(p.partner)
                    } else if v > 0.72 {
                        c3(p.green_soft)
                    } else {
                        c3(p.green)
                    };
                    (v, col)
                } else {
                    (0.12 + band * 0.16, c3a(p.green_soft, 0.18))
                };

                let x = ox + c as f32 * cell;
                let y = oy + r as f32 * cell;
                if v >= 0.42 {
                    let rad = cell * 0.15 + ((v - 0.42) / 0.58) * (cell * 0.25);
                    frame.fill(&Path::circle(Point::new(x, y), rad), col);
                } else if v >= 0.22 {
                    frame.fill_rectangle(Point::new(x - 2.4, y - 0.8), Size::new(4.8, 1.6), col);
                } else {
                    frame.fill_rectangle(Point::new(x - 0.7, y - 1.8), Size::new(1.4, 3.6), col);
                }
            }
        }
        vec![frame.into_geometry()]
    }
}
