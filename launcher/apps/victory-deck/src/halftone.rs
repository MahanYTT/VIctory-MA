//! Procedural 4-tier halftone dot-matrix canvas (`●`, `•`, `—`, `|`),
//! unified seamless MA Music notch backdrop, sliding preset rail, animated
//! FPS arc, fractional VRAM bar, and Simple Card icons.

use crate::anim::lerp_rgb;
use crate::theme::{FONT_MONO, c3, c3a, c4};
use deck_core::palette::Palette;
use iced::mouse;
use iced::widget::canvas::{self, Frame, Geometry, Path, Stroke, Text};
use iced::{Point, Rectangle, Size};
use std::f32::consts::PI;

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
                    step * (0.34 + 0.07 * self.pulse)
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

/// Seamless single-path MA Music hanging top-right notch with exact concave left
/// fillet + bottom-left rounded corner + single hairline stroke on the inner edge only.
pub struct NotchBackdrop {
    pub palette: Palette,
}

impl<Message> canvas::Program<Message> for NotchBackdrop {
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
        let w = bounds.width;
        let h = bounds.height;
        let fillet = 14.0_f32.min(w * 0.25);
        let r = 12.0_f32.min(h * 0.5);
        let k = 0.552_284_8_f32;

        // Filled closed silhouette attached cleanly to top ceiling (y=0) & right edge (x=w).
        let shape = Path::new(|b| {
            b.move_to(Point::new(0.0, 0.0));
            b.line_to(Point::new(w, 0.0));
            b.line_to(Point::new(w, h));
            b.line_to(Point::new(fillet + r, h));
            // Convex bottom-left corner (center at (fillet + r, h - r))
            b.bezier_curve_to(
                Point::new(fillet + r * (1.0 - k), h),
                Point::new(fillet, h - r * (1.0 - k)),
                Point::new(fillet, h - r),
            );
            b.line_to(Point::new(fillet, fillet));
            // Concave top-left fillet curving smoothly up into the window ceiling at (0, 0)
            b.bezier_curve_to(
                Point::new(fillet, fillet * (1.0 - k)),
                Point::new(fillet * (1.0 - k), 0.0),
                Point::new(0.0, 0.0),
            );
            b.close();
        });
        frame.fill(&shape, c3(self.palette.bg_elevated));

        // Hairline stroke ONLY along the visible inner curve (zero top/right double border).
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

        vec![frame.into_geometry()]
    }
}

/// Vodka's exact `3px` sliding bottom underline (`.ul`) inside the `44px` `.tabs` strip.
pub struct SettingsTabRail {
    pub palette: Palette,
    pub pos: f32,
    pub count: usize,
}

impl<Message> canvas::Program<Message> for SettingsTabRail {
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
        let n = self.count.max(1) as f32;
        let gap = 22.0_f32;
        let slot_w = ((bounds.width - gap * (n - 1.0)) / n).max(20.0);
        let x = self.pos.clamp(0.0, n - 1.0) * (slot_w + gap);
        let y = (bounds.height - 3.0).max(0.0);
        let ul = Path::rounded_rectangle(Point::new(x, y), Size::new(slot_w, 3.0), 2.0.into());
        frame.fill(&ul, c3(p.green));
        vec![frame.into_geometry()]
    }
}

/// Smooth animated toggle switch pill (Victory Green when on, calm charcoal when off).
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

        let off_bg = lerp_rgb(p.bg_elevated, p.ink_1, 0.08 + 0.05 * self.hover);
        let on_bg = lerp_rgb(p.green, p.green_soft, 0.25 * self.hover);
        let track_col = lerp_rgb(off_bg, on_bg, t);
        let track = Path::rounded_rectangle(Point::new(0.5, 0.5), Size::new(w - 1.0, h - 1.0), radius.into());
        frame.fill(&track, c3(track_col));
        let border_col = lerp_rgb(
            lerp_rgb(p.bg_elevated, p.ink_1, 0.22 + 0.14 * self.hover),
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

/// Vodka-inspired VRAM Fit Meter bar with animated fill, subtle segment ticks, and limit marker.
pub struct VramFitBar {
    pub palette: Palette,
    pub ratio: f32,
    pub warn_mix: f32,
}

impl<Message> canvas::Program<Message> for VramFitBar {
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
        let w = bounds.width.max(40.0);
        let h = bounds.height.max(8.0);
        let track_y = (h - 6.0) * 0.5;
        let track = Path::rounded_rectangle(Point::new(0.0, track_y), Size::new(w, 6.0), 3.0.into());
        frame.fill(&track, c3a(p.ink_1, 0.08));

        let fill_col = lerp_rgb(p.green, p.partner, self.warn_mix.clamp(0.0, 1.0));
        // Reserve 8% headroom at the right edge so the budget marker sits inside the bar.
        let limit_x = (w * 0.90).round();
        let fill_w = (self.ratio.clamp(0.0, 1.11) * limit_x).min(w).max(0.0);
        if fill_w > 1.0 {
            let fill = Path::rounded_rectangle(
                Point::new(0.0, track_y),
                Size::new(fill_w, 6.0),
                3.0.into(),
            );
            frame.fill(&fill, c3(fill_col));
        }

        // Quiet internal segment marks (matching Vodka's segmented VRAM breakdown feel).
        for frac in [0.22_f32, 0.48, 0.72] {
            let sx = limit_x * frac;
            if sx < fill_w - 2.0 {
                frame.fill(
                    &Path::rectangle(Point::new(sx, track_y), Size::new(1.5, 6.0)),
                    c3(p.bg_surface),
                );
            }
        }

        // Hardware budget limit tick marker.
        let tick = Path::rounded_rectangle(Point::new(limit_x - 1.5, 0.0), Size::new(3.0, h), 1.5.into());
        frame.fill(&tick, c3(p.bg_surface));
        let inner_tick = Path::rounded_rectangle(
            Point::new(limit_x - 1.0, 1.0),
            Size::new(2.0, (h - 2.0).max(2.0)),
            1.0.into(),
        );
        frame.fill(&inner_tick, c3(fill_col));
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
        if !self.visible {
            return vec![frame.into_geometry()];
        }
        let p = self.palette;
        let gap = 6.0_f32;
        let pad = 5.0_f32;
        let inner_w = (bounds.width - pad * 2.0 - gap * 3.0).max(1.0);
        let slot_w = inner_w / 4.0;
        let x = pad + self.pos.clamp(0.0, 3.0) * (slot_w + gap);
        let h = (bounds.height - pad * 2.0).max(1.0);

        let pill = Path::rounded_rectangle(Point::new(x, pad), Size::new(slot_w, h), 8.0.into());
        frame.fill(&pill, c3a(p.green, 0.16));
        frame.stroke(
            &pill,
            Stroke::default()
                .with_color(c3a(p.green, 0.48))
                .with_width(1.0),
        );
        vec![frame.into_geometry()]
    }
}

/// Smooth 20-block VRAM gauge where the leading block fills fractionally.
pub struct VramBar {
    pub palette: Palette,
    pub ratio: f32,
    pub warn_mix: f32,
}

impl<Message> canvas::Program<Message> for VramBar {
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
        let count = 20usize;
        let gap = 3.0_f32;
        let bw = (bounds.width - gap * (count - 1) as f32) / count as f32;
        let filled_f = self.ratio.clamp(0.0, 1.0) * count as f32;

        for i in 0..count {
            let x = i as f32 * (bw + gap);
            let track = Path::rounded_rectangle(Point::new(x, 0.0), Size::new(bw, bounds.height), 2.0.into());
            frame.fill(&track, c3a(p.ink_1, 0.08));

            let seg = (filled_f - i as f32).clamp(0.0, 1.0);
            if seg > 0.01 {
                let base_col = if i >= 15 { p.amber } else { p.green };
                let col = lerp_rgb(base_col, p.partner, self.warn_mix);
                let fill_p = Path::rounded_rectangle(
                    Point::new(x, 0.0),
                    Size::new(bw * seg, bounds.height),
                    2.0.into(),
                );
                frame.fill(&fill_p, c3(col));
            }
        }
        vec![frame.into_geometry()]
    }
}

/// Living halftone dot-matrix wave centerpiece matching the user's reference style.
pub struct HeroMatrix {
    pub palette: Palette,
    pub phase: f32,
    pub intensity: f32,
    pub warn_mix: f32,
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
        let cell = 11.5_f32;
        let cols = (bounds.width / cell).floor().max(1.0) as usize;
        let rows = (bounds.height / cell).floor().max(1.0) as usize;
        let ox = (bounds.width - cols as f32 * cell) * 0.5 + cell * 0.5;
        let oy = (bounds.height - rows as f32 * cell) * 0.5 + cell * 0.5;
        let t = self.phase;
        let p = self.palette;
        let accent = lerp_rgb(p.green, p.partner, self.warn_mix * 0.72);

        for r in 0..rows {
            for c in 0..cols {
                let nx = if cols > 1 { (c as f32 / (cols - 1) as f32) * 2.0 - 1.0 } else { 0.0 };
                let ny = if rows > 1 { (r as f32 / (rows - 1) as f32) * 2.0 - 1.0 } else { 0.0 };
                let dist = ((nx * 0.92).powi(2) + (ny * 1.15).powi(2)).sqrt();
                let env = (1.0 - (dist / 0.98).powf(2.1)).max(0.0);
                if env <= 0.01 {
                    continue;
                }

                let drift = (t * 0.9).sin() * 0.06;
                let breath = 1.0 + (t * 1.35).sin() * 0.06;
                let lobe1 = (-((nx + 0.48 + drift) / 0.25).powi(2) - ((ny + 0.04) / 0.42).powi(2)).exp();
                let ridge = (-((nx + 0.08 + (ny * 2.1 + t).sin() * 0.07) / 0.14).powi(2) - (ny / 0.85).powi(2)).exp();
                let lobe2 = (-((nx - 0.36 - drift) / 0.30).powi(2) - ((ny - 0.02) / 0.46).powi(2)).exp();
                let wave = 0.5 + 0.5 * (nx * 5.2 + t * 0.85 + (ny * 3.1).cos()).sin();
                let raw = lobe1.mul_add(0.92, 0.0).max(ridge * 1.12).max(lobe2 * 0.96) + wave * 0.18 * env;
                let v = (raw * env * 1.24 * breath * self.intensity).min(1.0);
                if v < 0.055 {
                    continue;
                }

                let coral_mix = ((nx - 0.18) * 1.65).clamp(0.0, 1.0)
                    * (-((ny - 0.14 + nx * 0.15) / 0.38).powi(2)).exp();
                let color = if coral_mix > 0.36 && v > 0.36 {
                    if coral_mix > 0.62 { c3(p.partner) } else { c3(p.partner_soft) }
                } else if v > 0.68 {
                    if c % 2 == 0 && v > 0.85 { c3(p.green_soft) } else { c3(accent) }
                } else if v > 0.38 {
                    c3a(accent, (0.42 + v * 0.5).min(1.0))
                } else {
                    c3a(p.green_soft, (0.14 + v * 0.42).min(0.8))
                };

                let x = ox + c as f32 * cell;
                let y = oy + r as f32 * cell;
                if v >= 0.42 {
                    let rad = cell * 0.15 + ((v - 0.42) / 0.58) * (cell * 0.28);
                    frame.fill(&Path::circle(Point::new(x, y), rad), color);
                } else if v >= 0.22 {
                    let bw = cell * (0.36 + (v - 0.22) * 0.8);
                    let bh = (cell * 0.16).max(1.8);
                    frame.fill_rectangle(Point::new(x - bw * 0.5, y - bh * 0.5), Size::new(bw, bh), color);
                } else {
                    let bh = cell * (0.28 + v * 0.7);
                    let bw = (cell * 0.11).max(1.2);
                    frame.fill_rectangle(Point::new(x - bw * 0.5, y - bh * 0.5), Size::new(bw, bh), color);
                }
            }
        }
        vec![frame.into_geometry()]
    }
}

/// Halftone dot-matrix progress bar for GitHub downloads.
pub struct DownloadWave {
    pub palette: Palette,
    pub progress: f32,
    pub phase: f32,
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
        let bg = Path::rounded_rectangle(Point::ORIGIN, bounds.size(), 9.0.into());
        frame.fill(&bg, c3a(p.bg_void, 0.72));

        let cell = 9.0_f32;
        let cols = (bounds.width / cell).floor().max(1.0) as usize;
        let rows = (bounds.height / cell).floor().max(1.0) as usize;
        let ox = (bounds.width - cols as f32 * cell) * 0.5 + cell * 0.5;
        let oy = (bounds.height - rows as f32 * cell) * 0.5 + cell * 0.5;
        let prog = self.progress.clamp(0.0, 1.0);

        for r in 0..rows {
            for c in 0..cols {
                let u = if cols > 1 { c as f32 / (cols - 1) as f32 } else { 0.0 };
                let ny = if rows > 1 { (r as f32 / (rows - 1) as f32) * 2.0 - 1.0 } else { 0.0 };
                let wave_h = 0.34 + 0.25 * (u * 13.0 + self.phase * 1.4).sin() + 0.14 * (u * 6.0).cos();
                let band = (1.0 - ny.abs() / (wave_h + 0.18)).max(0.0);
                let (v, col) = if u <= prog {
                    let edge = u > prog - 0.08 && prog < 0.999;
                    let v = (0.36 + band * 0.72).min(1.0);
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
                    let rad = cell * 0.15 + ((v - 0.42) / 0.58) * (cell * 0.26);
                    frame.fill(&Path::circle(Point::new(x, y), rad), col);
                } else if v >= 0.22 {
                    frame.fill_rectangle(Point::new(x - 2.6, y - 0.9), Size::new(5.2, 1.8), col);
                } else {
                    frame.fill_rectangle(Point::new(x - 0.7, y - 2.0), Size::new(1.4, 4.0), col);
                }
            }
        }
        vec![frame.into_geometry()]
    }
}

/// Smoothly animated radial FPS arc gauge with rolling monospace numeral.
pub struct FpsArc {
    pub palette: Palette,
    pub fps: f32,
    pub warn_mix: f32,
}

impl<Message> canvas::Program<Message> for FpsArc {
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
        let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let radius = bounds.width.min(bounds.height) * 0.41;
        let start = PI * 0.75;
        let sweep = PI * 1.5;

        let track = Path::new(|b| {
            b.arc(canvas::path::Arc {
                center,
                radius,
                start_angle: start.into(),
                end_angle: (start + sweep).into(),
            });
        });
        frame.stroke(
            &track,
            Stroke::default()
                .with_color(c3a(p.green_soft, 0.14))
                .with_width(8.5)
                .with_line_cap(canvas::LineCap::Round),
        );

        let frac = (self.fps / 72.0).clamp(0.03, 1.0);
        let arc_path = Path::new(|b| {
            b.arc(canvas::path::Arc {
                center,
                radius,
                start_angle: start.into(),
                end_angle: (start + sweep * frac).into(),
            });
        });
        let color = c3(lerp_rgb(p.green, p.partner, self.warn_mix));
        frame.stroke(
            &arc_path,
            Stroke::default()
                .with_color(color)
                .with_width(8.5)
                .with_line_cap(canvas::LineCap::Round),
        );

        frame.fill_text(Text {
            content: format!("{}", self.fps.round() as u32),
            position: Point::new(center.x, center.y - 6.0),
            color: c3(p.ink_1),
            size: 29.0.into(),
            font: FONT_MONO,
            align_x: iced::alignment::Horizontal::Center.into(),
            align_y: iced::alignment::Vertical::Center,
            ..Default::default()
        });
        frame.fill_text(Text {
            content: "FPS EST".into(),
            position: Point::new(center.x, center.y + 15.0),
            color: c3(p.ink_3),
            size: 8.5.into(),
            font: FONT_MONO,
            align_x: iced::alignment::Horizontal::Center.into(),
            align_y: iced::alignment::Vertical::Center,
            ..Default::default()
        });

        vec![frame.into_geometry()]
    }
}
