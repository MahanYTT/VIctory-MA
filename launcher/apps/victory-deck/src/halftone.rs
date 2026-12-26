//! Dot-matrix artwork and icons: brand mark, window notch, PLAY hero, download
//! wave and the icon set.
//!
//! All of it is tessellated geometry held in a [`canvas::Cache`] keyed by what
//! it is drawn from (size, colours, phase). A frame drawn for some other reason
//! replays the cached mesh; only a changed key tessellates again.

use crate::anim::{Clock, damp, lerp_rgb};
use crate::theme::{c3, mix};
use deck_core::palette::Palette;
use iced::advanced::graphics::geometry::Renderer as _;
use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Tree, Widget, tree};
use iced::advanced::{Renderer as _, renderer};
use iced::border::Radius;
use iced::widget::canvas::{self, Action, Frame, Geometry, LineCap, LineJoin, Path, Stroke};
use iced::{Color, Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector, mouse, window};
use std::cell::Cell;
use std::time::Instant;

/// Geometry cache that remembers what it was drawn from.
#[derive(Default)]
pub struct CachedCanvas {
    cache: canvas::Cache,
    key: Cell<Option<u64>>,
}

impl CachedCanvas {
    fn draw(&self, renderer: &Renderer, size: Size, key: u64, paint: impl FnOnce(&mut Frame)) -> Geometry {
        if self.key.replace(Some(key)) != Some(key) {
            self.cache.clear();
        }
        // The cache itself notices a changed size.
        self.cache.draw(renderer, size, paint)
    }
}

/// FNV-1a over the exact bits, so any visible change is a new key.
fn key_of(values: &[f32]) -> u64 {
    values.iter().fold(0xcbf2_9ce4_8422_2325, |h, v| {
        (h ^ u64::from(v.to_bits())).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn colours_key(colours: &[[f32; 3]]) -> u64 {
    key_of(colours.as_flattened())
}

fn dot(frame: &mut Frame, x: f32, y: f32, r: f32, colour: Color) {
    if r < 0.9 {
        frame.fill_rectangle(Point::new(x - r, y - r), Size::new(r * 2.0, r * 2.0), colour);
    } else {
        frame.fill(&Path::circle(Point::new(x, y), r), colour);
    }
}

/// 5x5 dot-matrix "V" with the coral sun between its arms.
pub struct BrandMark {
    pub palette: Palette,
}

impl<Message> canvas::Program<Message> for BrandMark {
    type State = CachedCanvas;

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        const PATTERN: [&[u8; 5]; 5] = [b"V.S.V", b"V...V", b".v.v.", b".V.V.", b"..V.."];
        let p = self.palette;
        let quiet = mix(p.accent, p.ink_1, 0.35);
        vec![state.draw(renderer, bounds.size(), colours_key(&[p.accent, p.partner, quiet]), |frame| {
            let step = bounds.width.min(bounds.height) / 5.0;
            for (row, cells) in PATTERN.iter().enumerate() {
                for (col, cell) in cells.iter().enumerate() {
                    let colour = match cell {
                        b'V' => p.accent,
                        b'v' => quiet,
                        b'S' => p.partner,
                        _ => continue,
                    };
                    dot(frame, (col as f32 + 0.5) * step, (row as f32 + 0.5) * step, step * 0.38, c3(colour));
                }
            }
        })]
    }
}

/// Hanging top-right window-control notch: one closed path with a concave left
/// shoulder, so no seam shows between the bar and the fillet.
pub struct NotchBackdrop {
    pub palette: Palette,
}

impl<Message> canvas::Program<Message> for NotchBackdrop {
    type State = CachedCanvas;

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let p = self.palette;
        let fill = p.bg_elevated;
        let edge = mix(p.bg_canvas, p.ink_1, 0.16);
        vec![state.draw(renderer, bounds.size(), colours_key(&[fill, edge]), |frame| {
            // The outline runs through pixel centres and past the window edge,
            // where the last half pixel of a stroke would otherwise fade out.
            let (w, h) = (bounds.width + 2.0, bounds.height - 0.5);
            let shoulder = 14.0_f32.min(w * 0.25);
            let r = 11.0_f32.min(h * 0.5);
            let outline = |b: &mut canvas::path::Builder| {
                b.move_to(Point::new(0.0, -1.0));
                b.line_to(Point::new(0.0, 0.5));
                b.arc_to(Point::new(shoulder, 0.5), Point::new(shoulder, shoulder), shoulder - 0.5);
                b.line_to(Point::new(shoulder, h - r));
                b.arc_to(Point::new(shoulder, h), Point::new(shoulder + r, h), r);
                b.line_to(Point::new(w, h));
            };
            let body = Path::new(|b| {
                outline(b);
                b.line_to(Point::new(w, -1.0));
                b.close();
            });
            frame.fill(&body, c3(fill));
            frame.stroke(&Path::new(outline), Stroke::default().with_color(c3(edge)).with_width(1.0));
        })]
    }
}

/// What the PLAY hero reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mood {
    /// No game beside `victory.exe`: the display is unlit.
    Dark,
    /// Ready to launch.
    Ready,
    /// The game is running: the sun is up and the valley dims.
    Running,
}

impl Mood {
    /// Brightness of the valley and of the sun.
    fn levels(self) -> (f32, f32) {
        match self {
            Self::Dark => (0.0, 0.0),
            Self::Ready => (1.0, 0.72),
            Self::Running => (0.55, 1.0),
        }
    }
}

/// The brand mark as a dot-matrix display: a V-shaped valley with the coral sun
/// in it.
///
/// Light runs up the valley after something happens (the page opens, a preset
/// is picked, PLAY is hovered) and slows to a stop within a few seconds. A
/// display that never stops would hold the GPU awake for as long as the
/// launcher is on screen.
pub struct HeroMatrix {
    pub palette: Palette,
    pub mood: Mood,
    /// Changes whenever something should set the display in motion.
    pub kick: u64,
    /// Off while the window is in the background or the game runs.
    pub awake: bool,
}

#[derive(Default)]
pub struct HeroState {
    grid: CachedCanvas,
    dots: CachedCanvas,
    clock: Clock,
    kick: Option<u64>,
    energy: f32,
    rate: f32,
    phase: f32,
    valley: f32,
    sun: f32,
}

impl HeroState {
    /// Steps the display; returns whether it is still moving.
    fn step(&mut self, hero: &HeroMatrix, now: Instant) -> bool {
        let (valley, sun) = hero.mood.levels();
        if self.kick != Some(hero.kick) {
            self.energy = 1.0;
            self.kick = Some(hero.kick);
        }
        if !hero.awake {
            (self.valley, self.sun) = (valley, sun);
            (self.energy, self.rate) = (0.0, 0.0);
            self.clock.rest();
            return false;
        }
        let dt = self.clock.tick(now);
        self.energy = damp(self.energy, 0.0, 1.5, dt);
        self.rate = damp(self.rate, self.energy, 7.0, dt);
        self.phase = (self.phase + dt * self.rate * 3.2) % (std::f32::consts::TAU * 64.0);
        self.valley = damp(self.valley, valley, 5.0, dt);
        self.sun = damp(self.sun, sun, 4.0, dt);
        let moving = self.rate > 0.0 || self.energy > 0.0 || self.valley != valley || self.sun != sun;
        if !moving {
            self.clock.rest();
        }
        moving
    }
}

/// Dot spacing that keeps a bounded number of dots on any window size.
fn hero_cell(size: Size) -> f32 {
    (size.width * size.height / 1500.0).sqrt().clamp(10.0, 34.0)
}

/// Light at one dot: `(valley, sun)`, each `0.0..=1.0`. `x` and `y` are in half
/// display heights from its centre.
fn hero_light(x: f32, y: f32, phase: f32) -> (f32, f32) {
    const FOOT: (f32, f32) = (0.0, 0.74);
    const TIP: (f32, f32) = (0.80, -0.74);
    const SUN: (f32, f32) = (0.0, -0.46);
    let soft = |edge: f32, width: f32, d: f32| {
        let t = ((edge + width - d) / (2.0 * width)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };

    // Distance to the arm on this side, and how far up the arm.
    let (ax, ay) = (TIP.0 - FOOT.0, TIP.1 - FOOT.1);
    let (px, py) = (x.abs() - FOOT.0, y - FOOT.1);
    let along = ((px * ax + py * ay) / (ax * ax + ay * ay)).clamp(0.0, 1.0);
    let off = (px - along * ax).hypot(py - along * ay);
    let wave = 0.5 + 0.5 * (along * 7.5 - phase).sin();
    let arm = soft(0.15, 0.08, off) * (0.60 + 0.40 * wave);
    let spill = (-(off / 0.36).powi(2)).exp() * (0.16 + 0.16 * wave);

    let from_sun = (x - SUN.0).hypot(y - SUN.1);
    let ring = 0.5 + 0.5 * (from_sun * 10.0 - phase * 0.8).sin();
    let disc = soft(0.20, 0.07, from_sun);
    let glow = (-(from_sun / 0.34).powi(2)).exp() * (0.12 + 0.16 * ring);
    (arm.max(spill), disc.max(glow))
}

impl<Message> canvas::Program<Message> for HeroMatrix {
    type State = HeroState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let Event::Window(window::Event::RedrawRequested(now)) = event else {
            return None;
        };
        state.step(self, *now).then(Action::request_redraw)
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let p = self.palette;
        let size = bounds.size();
        let cell = hero_cell(size);
        let cols = (size.width / cell).floor().max(1.0);
        let rows = (size.height / cell).floor().max(1.0);
        let (x0, y0) = ((size.width - (cols - 1.0) * cell) * 0.5, (size.height - (rows - 1.0) * cell) * 0.5);
        let unit = (size.height * 0.47).min(size.width * 0.44);
        let spots = move || {
            (0..rows as usize).flat_map(move |r| {
                (0..cols as usize).map(move |c| {
                    let (x, y) = (x0 + c as f32 * cell, y0 + r as f32 * cell);
                    (x, y, (x - size.width * 0.5) / unit, (y - size.height * 0.5) / unit)
                })
            })
        };

        let unlit = mix(p.bg_surface, p.ink_1, 0.13);
        let grid = state.grid.draw(renderer, size, colours_key(&[unlit]), |frame| {
            let r = (cell * 0.065).max(0.7);
            for (x, y, _, _) in spots() {
                dot(frame, x, y, r.min(0.89), c3(unlit));
            }
        });

        let colours = [p.accent, p.partner, p.bg_surface, p.ink_1];
        let key = colours_key(&colours) ^ key_of(&[state.phase, state.valley, state.sun]).rotate_left(17);
        let peak = mix(p.accent, p.ink_1, 0.55);
        let lit = state.dots.draw(renderer, size, key, |frame| {
            for (x, y, u, v) in spots() {
                let (valley, sun) = hero_light(u, v, state.phase);
                let (valley, sun) = (valley * state.valley, sun * state.sun);
                let light = valley.max(sun);
                if light < 0.05 {
                    continue;
                }
                let hue = if sun > valley {
                    p.partner
                } else {
                    lerp_rgb(p.accent, peak, ((valley - 0.72) / 0.28).max(0.0))
                };
                let colour = mix(p.bg_surface, hue, 0.30 + 0.70 * light);
                dot(frame, x, y, cell * (0.09 + 0.33 * light), c3(colour));
            }
        });
        vec![grid, lit]
    }
}

/// Dot-matrix transfer bar: lit up to the bytes that have really arrived.
pub struct DownloadWave {
    pub palette: Palette,
    pub progress: f32,
    pub active: bool,
    pub awake: bool,
}

#[derive(Default)]
pub struct WaveState {
    dots: CachedCanvas,
    clock: Clock,
    shown: f32,
    phase: f32,
}

impl WaveState {
    fn step(&mut self, wave: &DownloadWave, now: Instant) -> bool {
        let target = wave.progress.clamp(0.0, 1.0);
        if !wave.awake {
            self.shown = target;
            self.clock.rest();
            return false;
        }
        let dt = self.clock.tick(now);
        // A new transfer starts empty instead of draining the previous one.
        self.shown = if target < self.shown { target } else { damp(self.shown, target, 9.0, dt) };
        if wave.active {
            self.phase = (self.phase + dt * 4.2) % std::f32::consts::TAU;
        }
        let moving = wave.active || self.shown != target;
        if !moving {
            self.clock.rest();
        }
        moving
    }
}

impl<Message> canvas::Program<Message> for DownloadWave {
    type State = WaveState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let Event::Window(window::Event::RedrawRequested(now)) = event else {
            return None;
        };
        state.step(self, *now).then(Action::request_redraw)
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let p = self.palette;
        let size = bounds.size();
        let ground = mix(p.bg_canvas, p.ink_1, 0.03);
        let key = colours_key(&[p.accent, p.partner, ground]) ^ key_of(&[state.shown, state.phase]).rotate_left(17);
        vec![state.dots.draw(renderer, size, key, |frame| {
            frame.fill(&Path::rounded_rectangle(Point::ORIGIN, size, Radius::new(8.0)), c3(ground));
            let cell = (size.width / 90.0).clamp(7.0, 14.0);
            let (w, h) = (size.width - 12.0, size.height - 10.0);
            let (cols, rows) = ((w / cell).floor().max(2.0), (h / cell).floor().max(1.0));
            let (x0, y0) = ((size.width - (cols - 1.0) * cell) * 0.5, (size.height - (rows - 1.0) * cell) * 0.5);
            let unlit = c3(mix(ground, p.ink_1, 0.16));
            for c in 0..cols as usize {
                let u = c as f32 / (cols - 1.0);
                let lit = state.shown > 0.0 && u <= state.shown;
                let crest = 0.62 + 0.38 * (u * 26.0 - state.phase).sin();
                let head = self.active && lit && state.shown - u < 0.02;
                for r in 0..rows as usize {
                    let (x, y) = (x0 + c as f32 * cell, y0 + r as f32 * cell);
                    if !lit {
                        dot(frame, x, y, 0.8, unlit);
                        continue;
                    }
                    let v = if rows > 1.0 { (r as f32 / (rows - 1.0) * 2.0 - 1.0).abs() } else { 0.0 };
                    let light = (1.25 - v / crest.max(0.2)).clamp(0.25, 1.0);
                    let hue = if head { p.partner } else { p.accent };
                    dot(frame, x, y, cell * (0.10 + 0.29 * light), c3(mix(ground, hue, 0.45 + 0.55 * light)));
                }
            }
        })]
    }
}

/// Line icons drawn on a 16-unit grid. Font glyphs stood in for these before,
/// and which font a "❐" came from depended on the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Minimize,
    Maximize,
    Restore,
    Close,
    Play,
    Running,
    ArrowRight,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    Check,
    Alert,
    Undo,
    Reset,
    Search,
}

pub struct Icon {
    glyph: Glyph,
    size: f32,
    colour: Option<Color>,
}

/// An icon in the colour of the text around it.
pub fn icon(glyph: Glyph, size: f32) -> Icon {
    Icon { glyph, size, colour: None }
}

impl Icon {
    pub fn colour(mut self, colour: Color) -> Self {
        self.colour = Some(colour);
        self
    }

    fn paint(&self, frame: &mut Frame, colour: Color) {
        let s = self.size / 16.0;
        let at = |x: f32, y: f32| Point::new(x * s, y * s);
        let line = |points: &[(f32, f32)]| {
            Path::new(|b| {
                for (i, &(x, y)) in points.iter().enumerate() {
                    if i == 0 {
                        b.move_to(at(x, y));
                    } else {
                        b.line_to(at(x, y));
                    }
                }
            })
        };
        let pen = |width: f32| Stroke {
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default().with_color(colour).with_width(width * s)
        };
        // Horizontal and vertical edges sit on whole pixels at 100% scale.
        let frame_box = |x: f32, y: f32, w: f32, h: f32| {
            Path::rounded_rectangle(at(x, y), Size::new(w * s, h * s), Radius::new(1.0 * s))
        };
        let arc = |from: f32, to: f32| {
            Path::new(|b| {
                b.arc(canvas::path::Arc {
                    center: at(8.0, 8.5),
                    radius: 5.0 * s,
                    start_angle: iced::Degrees(from).into(),
                    end_angle: iced::Degrees(to).into(),
                });
            })
        };
        match self.glyph {
            Glyph::Minimize => frame.stroke(&line(&[(3.5, 8.5), (12.5, 8.5)]), pen(1.2)),
            Glyph::Maximize => frame.stroke(&frame_box(3.5, 3.5, 9.0, 9.0), pen(1.2)),
            Glyph::Restore => {
                frame.stroke(&frame_box(2.5, 5.5, 8.0, 8.0), pen(1.2));
                frame.stroke(&line(&[(5.5, 3.0), (12.5, 3.0), (12.5, 10.5)]), pen(1.2));
            }
            Glyph::Close => {
                frame.stroke(&line(&[(4.0, 4.0), (12.0, 12.0)]), pen(1.3));
                frame.stroke(&line(&[(12.0, 4.0), (4.0, 12.0)]), pen(1.3));
            }
            Glyph::Play => {
                let body = Path::new(|b| {
                    b.move_to(at(5.0, 3.0));
                    b.line_to(at(13.0, 8.0));
                    b.line_to(at(5.0, 13.0));
                    b.close();
                });
                frame.fill(&body, colour);
                frame.stroke(&body, pen(1.4));
            }
            Glyph::Running => {
                for (x, h) in [(3.0, 5.0), (7.0, 10.0), (11.0, 7.0)] {
                    let bar = Path::rounded_rectangle(at(x, 13.0 - h), Size::new(2.4 * s, h * s), Radius::new(1.2 * s));
                    frame.fill(&bar, colour);
                }
            }
            Glyph::ArrowRight => {
                frame.stroke(&line(&[(3.0, 8.0), (12.5, 8.0)]), pen(1.6));
                frame.stroke(&line(&[(8.5, 4.0), (12.5, 8.0), (8.5, 12.0)]), pen(1.6));
            }
            Glyph::ChevronLeft => frame.stroke(&line(&[(10.0, 3.5), (5.5, 8.0), (10.0, 12.5)]), pen(1.6)),
            Glyph::ChevronRight => frame.stroke(&line(&[(6.0, 3.5), (10.5, 8.0), (6.0, 12.5)]), pen(1.6)),
            Glyph::ChevronDown => frame.stroke(&line(&[(3.5, 6.0), (8.0, 10.5), (12.5, 6.0)]), pen(1.6)),
            Glyph::Check => frame.stroke(&line(&[(3.0, 8.5), (6.5, 12.0), (13.0, 4.5)]), pen(1.8)),
            Glyph::Alert => {
                frame.stroke(&line(&[(8.0, 3.0), (8.0, 9.0)]), pen(2.0));
                frame.fill(&Path::circle(at(8.0, 12.6), 1.3 * s), colour);
            }
            Glyph::Undo => {
                frame.stroke(&line(&[(6.0, 3.0), (3.0, 6.0), (6.0, 9.0)]), pen(1.5));
                let hook = Path::new(|b| {
                    b.move_to(at(3.0, 6.0));
                    b.line_to(at(9.5, 6.0));
                    b.arc_to(at(13.0, 6.0), at(13.0, 9.5), 3.5 * s);
                    b.arc_to(at(13.0, 13.0), at(9.5, 13.0), 3.5 * s);
                    b.line_to(at(6.0, 13.0));
                });
                frame.stroke(&hook, pen(1.5));
            }
            Glyph::Reset => {
                frame.stroke(&arc(-60.0, 210.0), pen(1.5));
                frame.stroke(&line(&[(11.4, 7.3), (10.2, 4.0), (13.6, 3.3)]), pen(1.5));
            }
            Glyph::Search => {
                frame.stroke(&Path::circle(at(7.0, 7.0), 4.2 * s), pen(1.5));
                frame.stroke(&line(&[(10.2, 10.2), (13.5, 13.5)]), pen(1.5));
            }
        }
    }
}

impl<M> Widget<M, Theme, Renderer> for Icon {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<CachedCanvas>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(CachedCanvas::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(self.size), Length::Fixed(self.size))
    }

    fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, _limits: &layout::Limits) -> layout::Node {
        layout::Node::new(Size::new(self.size, self.size))
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let colour = self.colour.unwrap_or(style.text_color);
        let key = key_of(&[colour.r, colour.g, colour.b, colour.a, self.glyph as u8 as f32]);
        let cache = tree.state.downcast_ref::<CachedCanvas>();
        let geometry = cache.draw(renderer, bounds.size(), key, |frame| self.paint(frame, colour));
        renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| renderer.draw_geometry(geometry));
    }
}

impl<'a, M: 'a> From<Icon> for Element<'a, M> {
    fn from(widget: Icon) -> Self {
        Element::new(widget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_core::ThemeKind;
    use std::time::Duration;

    fn hero(mood: Mood, kick: u64, awake: bool) -> HeroMatrix {
        HeroMatrix { palette: Palette::for_theme(ThemeKind::DotMatrixDark), mood, kick, awake }
    }

    /// Frames drawn until the display asks for no more, at 144 Hz.
    fn frames_to_rest(state: &mut HeroState, hero: &HeroMatrix, from: Instant) -> u32 {
        (0..2000)
            .find(|i| !state.step(hero, from + Duration::from_micros(u64::from(*i) * 6944)))
            .expect("the hero never settled")
    }

    #[test]
    fn the_hero_settles_and_stays_still_until_something_happens() {
        let mut state = HeroState::default();
        let t0 = Instant::now();
        let frames = frames_to_rest(&mut state, &hero(Mood::Ready, 0, true), t0);
        assert!(frames < 144 * 8, "still moving after {frames} frames");
        assert_eq!((state.valley, state.sun), Mood::Ready.levels());

        let later = t0 + Duration::from_secs(60);
        assert!(!state.step(&hero(Mood::Ready, 0, true), later), "moved with nothing to react to");
        assert!(state.step(&hero(Mood::Ready, 1, true), later), "ignored a kick");
    }

    #[test]
    fn a_sleeping_hero_draws_no_frames_and_shows_its_final_state() {
        let mut state = HeroState::default();
        assert!(!state.step(&hero(Mood::Running, 7, false), Instant::now()));
        assert_eq!((state.valley, state.sun), Mood::Running.levels());
    }

    #[test]
    fn the_wave_runs_only_while_bytes_move() {
        let palette = Palette::for_theme(ThemeKind::DotMatrixDark);
        let wave = |progress, active, awake| DownloadWave { palette, progress, active, awake };
        let mut state = WaveState::default();
        let t0 = Instant::now();
        assert!(!state.step(&wave(0.0, false, true), t0));
        assert!(state.step(&wave(0.4, true, true), t0));
        assert!(!state.step(&wave(0.6, true, false), t0), "animated in the background");
        assert_eq!(state.shown, 0.6);
    }

    #[test]
    fn any_window_size_keeps_the_dot_count_bounded() {
        for (w, h) in [(420.0, 180.0), (640.0, 360.0), (1400.0, 700.0), (3800.0, 1900.0)] {
            let cell = hero_cell(Size::new(w, h));
            assert!((w / cell) * (h / cell) < 6500.0, "{w}x{h}: cell {cell}");
        }
    }
}
