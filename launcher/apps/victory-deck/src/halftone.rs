//! Procedural 4-tier halftone dot-matrix canvas (`●`, `•`, `—`, `|`),
//! unified seamless MA Music notch backdrop, sliding preset rail, animated
//! FPS arc, fractional VRAM bar, and Simple Card icons.

use crate::anim::lerp_rgb;
use crate::theme::{FONT_MONO, c3, c3a, c4};
use deck_core::palette::Palette;
use iced::mouse;
use iced::widget::canvas::{self, Frame, Geometry, Path, Stroke, Text};
use iced::{Color, Point, Rectangle, Size};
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

/// Simple visual icons inside the 6 Picture-Card Settings tiles (zero "AI" labels).
#[derive(Clone, Copy)]
pub enum TileKind {
    Console,
    Frames,
    Sharpen,
    Size,
    Crowd,
    Controller,
}

pub struct TileArt {
    pub palette: Palette,
    pub kind: TileKind,
    pub phase: f32,
}

impl<Message> canvas::Program<Message> for TileArt {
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
        let cx = bounds.width * 0.5;
        let cy = bounds.height * 0.5;

        match self.kind {
            TileKind::Console => {
                frame.fill_rectangle(Point::new(cx - 52.0, cy - 8.0), Size::new(48.0, 22.0), c3(p.green_soft));
                frame.fill(&Path::circle(Point::new(cx - 28.0, cy + 3.0), 7.0), c3(p.green_ink));
                let tower = Path::rectangle(Point::new(cx + 22.0, cy - 20.0), Size::new(26.0, 38.0));
                frame.stroke(&tower, Stroke::default().with_color(c3(p.ink_3)).with_width(1.5));
            }
            TileKind::Frames => {
                let bob = (self.phase * 1.8).sin() * 2.0;
                for (i, label) in ["F1", "+FG", "F2", "+FG"].iter().enumerate() {
                    let x = cx - 80.0 + i as f32 * 42.0;
                    let is_gen = i % 2 == 1;
                    let y = cy - 13.0 + if is_gen { bob } else { -bob * 0.4 };
                    let box_p = Path::rounded_rectangle(Point::new(x, y), Size::new(34.0, 26.0), 4.0.into());
                    if is_gen {
                        frame.fill(&box_p, c3a(p.green, 0.16));
                    }
                    frame.stroke(
                        &box_p,
                        Stroke::default()
                            .with_color(if is_gen { c3(p.green) } else { c3(p.green_soft) })
                            .with_width(1.5),
                    );
                    frame.fill_text(Text {
                        content: (*label).into(),
                        position: Point::new(x + 17.0, y + 13.0),
                        color: if is_gen { c3(p.green) } else { c3(p.ink_1) },
                        size: 9.0.into(),
                        font: FONT_MONO,
                        align_x: iced::alignment::Horizontal::Center.into(),
                        align_y: iced::alignment::Vertical::Center,
                        ..Default::default()
                    });
                }
            }
            TileKind::Sharpen => {
                for r in 0..3 {
                    for c in 0..3 {
                        let a = 0.16 + ((r + c) % 3) as f32 * 0.08;
                        frame.fill_rectangle(
                            Point::new(cx - 58.0 + c as f32 * 12.0, cy - 16.0 + r as f32 * 12.0),
                            Size::new(9.5, 9.5),
                            c3a(p.green_soft, a),
                        );
                    }
                }
                frame.fill_text(Text {
                    content: "→".into(),
                    position: Point::new(cx - 8.0, cy),
                    color: c3(p.green),
                    size: 14.0.into(),
                    font: FONT_MONO,
                    align_x: iced::alignment::Horizontal::Center.into(),
                    align_y: iced::alignment::Vertical::Center,
                    ..Default::default()
                });
                for r in 0..5 {
                    for c in 0..6 {
                        let col = if r == 2 && c == 3 {
                            c3(p.partner)
                        } else if (r + c) % 2 == 0 {
                            c3(p.green)
                        } else {
                            c3(p.green_soft)
                        };
                        let pulse = 2.3 + 0.3 * (self.phase * 1.4 + (r + c) as f32 * 0.5).sin();
                        frame.fill(
                            &Path::circle(Point::new(cx + 12.0 + c as f32 * 7.5, cy - 14.0 + r as f32 * 7.0), pulse),
                            col,
                        );
                    }
                }
            }
            TileKind::Size => {
                let rects = [(26.0, 15.0, false), (40.0, 23.0, true), (52.0, 30.0, false), (62.0, 36.0, false)];
                let mut x = cx - 98.0;
                for (w, h, active) in rects {
                    let pt = Point::new(x, cy + 16.0 - h);
                    let rp = Path::rounded_rectangle(pt, Size::new(w, h), 3.0.into());
                    if active {
                        frame.fill(&rp, c3a(p.green, 0.16));
                    }
                    frame.stroke(
                        &rp,
                        Stroke::default()
                            .with_color(if active { c3(p.green) } else { Color::from_rgba(p.ink_3[0], p.ink_3[1], p.ink_3[2], 0.5) })
                            .with_width(if active { 2.0 } else { 1.2 }),
                    );
                    x += w + 8.0;
                }
            }
            TileKind::Crowd => {
                frame.fill_rectangle(Point::new(cx - 86.0, cy + 10.0), Size::new(172.0, 2.0), c3a(p.green_soft, 0.18));
                let spots = [-72.0, -48.0, -28.0, 18.0];
                for sx in spots {
                    frame.fill(&Path::circle(Point::new(cx + sx, cy - 2.0), 4.0), c3(p.green));
                    frame.fill_rectangle(Point::new(cx + sx - 4.0, cy + 3.0), Size::new(8.0, 6.0), c3(p.green));
                }
                let car_drift = (self.phase * 1.1).sin() * 4.0;
                frame.fill_rectangle(Point::new(cx - 12.0 + car_drift, cy - 1.0), Size::new(22.0, 10.0), c3(p.green_soft));
                frame.fill_rectangle(Point::new(cx + 34.0 - car_drift, cy - 1.0), Size::new(24.0, 10.0), c3(p.partner));
                frame.fill(&Path::circle(Point::new(cx + 72.0, cy - 2.0), 4.0), c3a(p.ink_3, 0.45));
            }
            TileKind::Controller => {
                let body = Path::new(|b| {
                    b.move_to(Point::new(cx - 40.0, cy - 12.0));
                    b.line_to(Point::new(cx + 40.0, cy - 12.0));
                    b.line_to(Point::new(cx + 52.0, cy + 16.0));
                    b.line_to(Point::new(cx + 34.0, cy + 16.0));
                    b.line_to(Point::new(cx + 22.0, cy + 2.0));
                    b.line_to(Point::new(cx - 22.0, cy + 2.0));
                    b.line_to(Point::new(cx - 34.0, cy + 16.0));
                    b.line_to(Point::new(cx - 52.0, cy + 16.0));
                    b.close();
                });
                frame.stroke(&body, Stroke::default().with_color(c3a(p.green_soft, 0.45)).with_width(1.5));
                let pad = Path::rounded_rectangle(Point::new(cx - 20.0, cy - 11.0), Size::new(40.0, 12.0), 3.0.into());
                frame.stroke(&pad, Stroke::default().with_color(c3(p.green)).with_width(1.5));
                frame.fill(&Path::circle(Point::new(cx + 32.0, cy - 3.0), 2.8), c3(p.partner));
                frame.fill(&Path::circle(Point::new(cx - 32.0, cy - 3.0), 2.8), c3(p.ink_2));
            }
        }
        vec![frame.into_geometry()]
    }
}
