//! Premultiplied RGBA software canvas with GDI supersampled `Segoe UI` and
//! `Consolas` typography and 1px `[5, 3, 10]` drop shadow for the painted
//! telemetry cards.

use std::cell::RefCell;

use super::paint::O_SHADOW;

/// A premultiplied RGBA picture (bytes R, G, B, A).
pub(crate) struct Canvas {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
    /// The layout's scale (pixels per reference unit).
    pub k: f32,
}

/// Font family selector: `Ui` (`Segoe UI`) for headings/pills and `Mono`
/// (`Consolas`) for metrics and counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Face {
    #[default]
    Ui,
    Mono,
}

impl Face {
    fn name(self) -> &'static str {
        match self {
            Face::Ui => "Segoe UI",
            Face::Mono => "Consolas",
        }
    }

    fn pitch_family(self) -> u32 {
        use windows_sys::Win32::Graphics::Gdi::{FF_MODERN, FF_SWISS, FIXED_PITCH, VARIABLE_PITCH};
        match self {
            Face::Ui => u32::from(VARIABLE_PITCH | FF_SWISS),
            Face::Mono => u32::from(FIXED_PITCH | FF_MODERN),
        }
    }
}

/// Horizontal text anchor.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Align {
    Left,
    Right,
    Center,
}

impl Canvas {
    pub fn new(w: u32, h: u32) -> Canvas {
        Canvas {
            w,
            h,
            px: vec![0; (w * h * 4) as usize],
            k: 1.0,
        }
    }

    /// `color` at `alpha` over what is there, at one pixel.
    fn put(&mut self, x: i32, y: i32, [r, g, b]: [u8; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || alpha <= 0.0 {
            return;
        }
        let a = alpha.min(1.0);
        let i = ((y as u32 * self.w + x as u32) * 4) as usize;
        let keep = 1.0 - a;
        let p = &mut self.px[i..i + 4];
        p[0] = (f32::from(r) * a + f32::from(p[0]) * keep).round() as u8;
        p[1] = (f32::from(g) * a + f32::from(p[1]) * keep).round() as u8;
        p[2] = (f32::from(b) * a + f32::from(p[2]) * keep).round() as u8;
        p[3] = (255.0 * a + f32::from(p[3]) * keep).round() as u8;
    }

    /// Fills the entire canvas with the bilinear corner color gradient (`corners`:
    /// top-left, top-right, bottom-left, bottom-right) at `alpha`.
    pub fn fill_backdrop(&mut self, corners: [[f32; 3]; 4], alpha: f32) {
        if self.w == 0 || self.h == 0 || alpha <= 0.0 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        let a_byte = (255.0 * a).round() as u8;
        let max_y = self.h.max(2).saturating_sub(1) as f32;
        let max_x = self.w.max(2).saturating_sub(1) as f32;
        for y in 0..self.h {
            let fy = y as f32 / max_y;
            for x in 0..self.w {
                let fx = x as f32 / max_x;
                let i = ((y * self.w + x) * 4) as usize;
                for c in 0..3 {
                    let top = corners[0][c] + (corners[1][c] - corners[0][c]) * fx;
                    let bot = corners[2][c] + (corners[3][c] - corners[2][c]) * fx;
                    let col = (top + (bot - top) * fy).clamp(0.0, 255.0);
                    self.px[i + c] = (col * a).round().min(255.0) as u8;
                }
                self.px[i + 3] = a_byte;
            }
        }
    }

    /// Clears `[x0, x1) x [y0, y1)` to transparent `[0, 0, 0, 0]` (used for pixel-notched corners).
    pub fn clear_rect(&mut self, x0: u32, y0: u32, x1: u32, y1: u32) {
        let x1 = x1.min(self.w);
        let y1 = y1.min(self.h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            let start = ((y * self.w + x0) * 4) as usize;
            let end = ((y * self.w + x1) * 4) as usize;
            self.px[start..end].fill(0);
        }
    }

    /// Fills `[x0, x1) x [y0, y1)` with `color` at `alpha` over what is there.
    pub fn fill_rect(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, color: [u8; 3], alpha: f32) {
        let x1 = x1.min(self.w);
        let y1 = y1.min(self.h);
        if x0 >= x1 || y0 >= y1 || alpha <= 0.0 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                self.put(x as i32, y as i32, color, alpha);
            }
        }
    }

    /// Strokes an inset `thickness`-pixel border inside `[x0, x1) x [y0, y1)` without
    /// double-compositing corners.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rect(
        &mut self,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        thickness: u32,
        color: [u8; 3],
        alpha: f32,
    ) {
        let x1 = x1.min(self.w);
        let y1 = y1.min(self.h);
        let t = thickness;
        if x0 >= x1 || y0 >= y1 || t == 0 || alpha <= 0.0 {
            return;
        }
        let top_end = (y0 + t).min(y1);
        let bot_start = y1.saturating_sub(t).max(top_end);
        self.fill_rect(x0, y0, x1, top_end, color, alpha);
        self.fill_rect(x0, bot_start, x1, y1, color, alpha);
        if top_end < bot_start {
            let left_end = (x0 + t).min(x1);
            let right_start = x1.saturating_sub(t).max(left_end);
            self.fill_rect(x0, top_end, left_end, bot_start, color, alpha);
            self.fill_rect(right_start, top_end, x1, bot_start, color, alpha);
        }
    }

    /// Fills a chamfered badge pill inside `[x0, x1) x [y0, y1)` with `fill` and
    /// a `border_px` `rim` stroke, touching each covered pixel at most once.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_pill(
        &mut self,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        border_px: u32,
        fill: [u8; 3],
        rim: [u8; 3],
        alpha: f32,
    ) {
        if x0 >= x1 || y0 >= y1 || alpha <= 0.0 {
            return;
        }
        let t = border_px.max(1);
        let cut = t.clamp(1, 2);
        let chamfer = (x1 - x0) > cut * 2 && (y1 - y0) > cut * 2;
        let inner_cut = cut.saturating_sub(1);
        for y in y0..y1.min(self.h) {
            let dy = (y - y0).min(y1 - 1 - y);
            for x in x0..x1.min(self.w) {
                let dx = (x - x0).min(x1 - 1 - x);
                if chamfer && dx + dy < cut {
                    continue;
                }
                let inside = dx >= t && dy >= t && (dx - t) + (dy - t) >= inner_cut;
                self.put(x as i32, y as i32, if inside { fill } else { rim }, alpha);
            }
        }
    }

    /// Measures `text` rendered with `face` at `size` px and `weight`, returning
    /// `(advance_width, line_height)`.
    pub fn measure_face(&self, face: Face, size: f32, weight: i32, text: &str) -> (f32, f32) {
        GDI.with(|g| {
            let mut g = g.borrow_mut();
            let g = g.get_or_insert_with(Gdi::new);
            g.choose(face);
            g.cached(size, weight, text)
        })
        .map_or((0.0, 0.0), |found| (found.adv_w as f32, found.line_h as f32))
    }

    /// Draws `text` with `face`, `size` px, and `weight`, optionally preceded by a
    /// crisp 1px-scaled `[5, 3, 10]` drop shadow at `(+off, +off)`. Returns its
    /// advance width in pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn text_face(
        &mut self,
        face: Face,
        x: f32,
        y: f32,
        size: f32,
        weight: i32,
        color: [u8; 3],
        alpha: f32,
        align: Align,
        shadow: bool,
        text: &str,
    ) -> f32 {
        let Some(found) = GDI.with(|g| {
            let mut g = g.borrow_mut();
            let g = g.get_or_insert_with(Gdi::new);
            g.choose(face);
            g.cached(size, weight, text)
        }) else {
            return 0.0;
        };
        let adv_w = found.adv_w;
        let w = found.w;
        let h = found.h;
        let mask = &found.mask;
        let x0 = match align {
            Align::Left => x,
            Align::Right => x - adv_w as f32,
            Align::Center => x - adv_w as f32 * 0.5,
        }
        .round() as i32;
        let y0 = y.round() as i32;

        if shadow {
            let off = self.k.round().max(1.0) as i32;
            let sa = 0.85 * alpha;
            for yy in 0..h {
                for xx in 0..w {
                    let m = mask[(yy * w + xx) as usize];
                    if m > 0 {
                        self.put(
                            x0 + xx as i32 + off,
                            y0 + yy as i32 + off,
                            O_SHADOW,
                            sa * f32::from(m) / 255.0,
                        );
                    }
                }
            }
        }
        for yy in 0..h {
            for xx in 0..w {
                let m = mask[(yy * w + xx) as usize];
                if m > 0 {
                    self.put(
                        x0 + xx as i32,
                        y0 + yy as i32,
                        color,
                        alpha * f32::from(m) / 255.0,
                    );
                }
            }
        }
        adv_w as f32
    }

    /// Measures a string drawn with crisp MA-style pixel numerals (`measure_pixel`).
    pub fn measure_pixel(&self, text: &str, cell: f32) -> (f32, f32) {
        let px = cell.round().max(1.0);
        let gap = (px * 0.5).round().max(1.0);
        let mut w = 0.0_f32;
        for (i, ch) in text.chars().enumerate() {
            if i > 0 {
                w += gap;
            }
            w += pixel_glyph_width(ch) as f32 * px;
        }
        (w, 7.0 * px)
    }

    /// Draws crisp pixel numerals (`0-9`, `.`, `%`, `/`, `-`, `G`, `m`, `s`, `X`)
    /// inspired by MA Music's `Pixelify Sans` — bold, clean, and easily readable at a glance.
    #[allow(clippy::too_many_arguments)]
    pub fn text_pixel(
        &mut self,
        x: f32,
        y: f32,
        cell: f32,
        color: [u8; 3],
        alpha: f32,
        align: Align,
        shadow: bool,
        text: &str,
    ) -> f32 {
        let (total_w, _) = self.measure_pixel(text, cell);
        let px_i = cell.round().max(1.0) as i32;
        let gap_i = (cell.round().max(1.0) * 0.5).round().max(1.0) as i32;
        let mut cx = match align {
            Align::Left => x,
            Align::Right => x - total_w,
            Align::Center => x - total_w * 0.5,
        }
        .round() as i32;
        let cy = y.round() as i32;
        let sh_off = self.k.round().max(1.0) as i32;

        // Slight crisp gap between large hero pixel blocks gives a clean dot-matrix feel
        // while keeping small HUD numbers solid and razor-sharp.
        let dot = if px_i >= 4 { px_i - 1 } else { px_i };

        for ch in text.chars() {
            let (gw, rows) = pixel_glyph(ch);
            if shadow {
                for (ry, &mask) in rows.iter().enumerate() {
                    for col in 0..gw {
                        if (mask >> (gw - 1 - col)) & 1 != 0 {
                            let sx = cx + col as i32 * px_i + sh_off;
                            let sy = cy + ry as i32 * px_i + sh_off;
                            for dy in 0..dot {
                                for dx in 0..dot {
                                    self.put(sx + dx, sy + dy, O_SHADOW, 0.85 * alpha);
                                }
                            }
                        }
                    }
                }
            }
            for (ry, &mask) in rows.iter().enumerate() {
                for col in 0..gw {
                    if (mask >> (gw - 1 - col)) & 1 != 0 {
                        let sx = cx + col as i32 * px_i;
                        let sy = cy + ry as i32 * px_i;
                        for dy in 0..dot {
                            for dx in 0..dot {
                                self.put(sx + dx, sy + dy, color, alpha);
                            }
                        }
                    }
                }
            }
            cx += gw as i32 * px_i + gap_i;
        }
        total_w
    }

    /// Draws a small crisp upward (`up = true`) or downward (`up = false`) trend arrow.
    pub fn draw_arrow(&mut self, x: i32, y: i32, size: i32, up: bool, color: [u8; 3], alpha: f32) {
        let rows = size.max(3);
        for r in 0..rows {
            let half = if up { r } else { rows - 1 - r };
            for dx in -half..=half {
                self.put(x + dx, y + r, color, alpha);
            }
        }
    }
}

fn pixel_glyph_width(ch: char) -> u8 {
    pixel_glyph(ch).0
}

/// Hand-tuned 7-row bold pixel glyphs built for instant peripheral-vision legibility.
fn pixel_glyph(ch: char) -> (u8, [u8; 7]) {
    match ch {
        '0' => (5, [0b01110, 0b10011, 0b10101, 0b11001, 0b10001, 0b10001, 0b01110]),
        '1' => (4, [0b0100, 0b1100, 0b0100, 0b0100, 0b0100, 0b0100, 0b1110]),
        '2' => (5, [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111]),
        '3' => (5, [0b11110, 0b00001, 0b00110, 0b00001, 0b00001, 0b10001, 0b01110]),
        '4' => (5, [0b10010, 0b10010, 0b10010, 0b11111, 0b00010, 0b00010, 0b00010]),
        '5' => (5, [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110]),
        '6' => (5, [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110]),
        '7' => (5, [0b11111, 0b00001, 0b00010, 0b00100, 0b00100, 0b01000, 0b01000]),
        '8' => (5, [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110]),
        '9' => (5, [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100]),
        '.' => (2, [0b00, 0b00, 0b00, 0b00, 0b00, 0b11, 0b11]),
        '-' => (4, [0b0000, 0b0000, 0b0000, 0b1111, 0b0000, 0b0000, 0b0000]),
        '/' => (4, [0b0001, 0b0001, 0b0010, 0b0100, 0b0100, 0b1000, 0b1000]),
        '%' => (5, [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011]),
        'G' => (5, [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111]),
        'm' => (5, [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10001, 0b10001]),
        's' => (4, [0b0000, 0b0000, 0b0111, 0b1000, 0b0110, 0b0001, 0b1110]),
        ' ' => (2, [0; 7]),
        _ => (4, [0b1111, 0b1001, 0b1001, 0b1001, 0b1001, 0b1001, 0b1111]),
    }
}

struct GlyphBitmap {
    adv_w: u32,
    line_h: u32,
    w: u32,
    h: u32,
    mask: Vec<u8>,
}

thread_local! {
    static GDI: RefCell<Option<Gdi>> = const { RefCell::new(None) };
}

/// A memory device context with a 32-bit DIB to supersample Windows fonts into.
struct Gdi {
    dc: windows_sys::Win32::Graphics::Gdi::HDC,
    bits: *mut u8,
    bitmap: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    bw: u32,
    bh: u32,
    fonts: Vec<((Face, u32, i32), windows_sys::Win32::Graphics::Gdi::HFONT)>,
    face: Face,
    found: std::collections::HashMap<Face, bool>,
    cache: std::collections::HashMap<(Face, u32, i32, String), std::rc::Rc<GlyphBitmap>>,
}

impl Drop for Gdi {
    fn drop(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::{DeleteDC, DeleteObject};
        // SAFETY: our DC is deleted first before the bitmap and created fonts; none is used after.
        unsafe {
            DeleteDC(self.dc);
            DeleteObject(self.bitmap);
            for &(_, font) in &self.fonts {
                DeleteObject(font);
            }
        }
    }
}

impl Gdi {
    fn new() -> Gdi {
        use windows_sys::Win32::Graphics::Gdi::*;
        let (bw, bh) = (4096u32, 512u32);
        // SAFETY: a memory DC and DIB section of our own, selected into it for this thread.
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = bw as i32;
            bi.bmiHeader.biHeight = -(bh as i32);
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            SelectObject(dc, bmp);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, 0x00FF_FFFF);
            Gdi {
                dc,
                bits: bits.cast(),
                bitmap: bmp,
                bw,
                bh,
                fonts: Vec::new(),
                face: Face::Ui,
                found: std::collections::HashMap::new(),
                cache: std::collections::HashMap::new(),
            }
        }
    }

    fn choose(&mut self, face: Face) {
        use windows_sys::Win32::Graphics::Gdi::GetTextFaceW;
        if face != Face::Ui && !self.found.contains_key(&face) {
            self.face = face;
            self.font(20.0, 400);
            let mut name = [0u16; 64];
            // SAFETY: our DC with the font selected; valid local buffer and length.
            let n = unsafe { GetTextFaceW(self.dc, name.len() as i32, name.as_mut_ptr()) };
            let got = String::from_utf16_lossy(&name[..(n.max(0) as usize).min(name.len())]);
            self.found
                .insert(face, got.trim_end_matches('\0') == face.name());
        }
        let here = face == Face::Ui || self.found.get(&face) == Some(&true);
        self.face = if here { face } else { Face::Ui };
    }

    fn font(&mut self, size: f32, weight: i32) {
        use windows_sys::Win32::Graphics::Gdi::*;
        let key = (self.face, size.round().max(1.0) as u32, weight);
        let font = match self.fonts.iter().find(|f| f.0 == key) {
            Some(f) => f.1,
            None => {
                let face: Vec<u16> = self.face.name().encode_utf16().chain([0]).collect();
                // SAFETY: plain GDI font creation owned by `self.fonts`.
                let f = unsafe {
                    CreateFontW(
                        -(key.1 as i32),
                        0,
                        0,
                        0,
                        weight,
                        0,
                        0,
                        0,
                        u32::from(DEFAULT_CHARSET),
                        u32::from(OUT_TT_PRECIS),
                        u32::from(CLIP_DEFAULT_PRECIS),
                        u32::from(ANTIALIASED_QUALITY),
                        self.face.pitch_family(),
                        face.as_ptr(),
                    )
                };
                self.fonts.push((key, f));
                f
            }
        };
        // SAFETY: our DC and a font created by `Self::font`.
        unsafe { SelectObject(self.dc, font) };
    }

    fn times(&self, size: f32) -> u32 {
        (self.bh / (size.round().max(1.0) as u32 * 2)).clamp(1, 4)
    }

    fn cached(
        &mut self,
        size: f32,
        weight: i32,
        text: &str,
    ) -> Option<std::rc::Rc<GlyphBitmap>> {
        let key = (
            self.face,
            (size * 4.0).round() as u32,
            weight,
            text.to_owned(),
        );
        if let Some(found) = self.cache.get(&key) {
            return Some(found.clone());
        }
        if self.cache.len() > 2500 {
            self.cache.clear();
        }
        let made = std::rc::Rc::new(self.draw(size, weight, text)?);
        self.cache.insert(key, made.clone());
        Some(made)
    }

    fn draw(&mut self, size: f32, weight: i32, text: &str) -> Option<GlyphBitmap> {
        use windows_sys::Win32::Graphics::Gdi::*;
        if self.dc.is_null() || self.bits.is_null() || text.is_empty() {
            return None;
        }
        let times = self.times(size);
        self.font(size * times as f32, weight);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = windows_sys::Win32::Foundation::SIZE::default();
        // SAFETY: our DC and owned DIB memory `(bw x bh x 4)` for the live string `wide`.
        unsafe {
            GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut sz);
            let adv_w = (sz.cx.max(1) as u32).div_ceil(times);
            let line_h = (sz.cy.max(1) as u32).div_ceil(times);
            let (w, h) = (
                (adv_w + 4).min(self.bw / times),
                (line_h + 2).min(self.bh / times),
            );
            let (lw, lh) = (w * times, h * times);
            for row in 0..lh {
                std::ptr::write_bytes(
                    self.bits.add((row * self.bw * 4) as usize),
                    0,
                    (lw * 4) as usize,
                );
            }
            TextOutW(self.dc, 0, 0, wide.as_ptr(), wide.len() as i32);
            GdiFlush();
            let mut sum = vec![0u32; (w * h) as usize];
            for row in 0..lh {
                for col in 0..lw {
                    let p = self.bits.add(((row * self.bw + col) * 4) as usize);
                    let cover = (*p).max(*p.add(1)).max(*p.add(2));
                    sum[((row / times) * w + col / times) as usize] += u32::from(cover);
                }
            }
            let whole = (times * times * 255) as f32;
            let mask = sum
                .iter()
                .map(|&v| ((v as f32 / whole).powf(0.8) * 255.0).round() as u8)
                .collect();
            Some(GlyphBitmap { adv_w, line_h, w, h, mask })
        }
    }
}
