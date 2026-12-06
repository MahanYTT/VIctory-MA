//! Smooth anti-aliased GDI canvas renderer (Vice City theme) for the F1 settings
//! menu (`menu.rs`), F2 advisor, and F3 stats panel (`panel.rs`), plus the legacy
//! 5x7 glyph table kept for compatibility with upstream helpers and tests.

use std::ffi::c_void;
use windows::Win32::Graphics::Dxgi::Common::*;

/// RGB tuple (0..=255).
pub(super) type Rgb = (u8, u8, u8);

/// Refined Vice City obsidian-plum color palette with layered surfaces and
/// badge tints for crisp visual hierarchy over bright and dark scenes.
pub(super) mod theme {
    use super::Rgb;
    pub const BG: Rgb = (14, 11, 23);            // #0E0B17 deep obsidian-plum backdrop
    pub const SURFACE: Rgb = (21, 16, 34);       // #151022 elevated header / footer surface
    pub const SURFACE_ALT: Rgb = (18, 14, 29);   // #120E1D subtle alternating row tint
    pub const WELL: Rgb = (10, 8, 18);           // #0A0812 recessed track / tab strip / pill well
    pub const BORDER: Rgb = (62, 48, 90);        // #3E305A outer frame border
    pub const BORDER_SOFT: Rgb = (42, 33, 64);   // #2A2140 inner card / pill stroke
    pub const DIVIDER: Rgb = (44, 34, 67);       // #2C2243 hairline section divider
    pub const ROW_HI: Rgb = (38, 27, 63);        // #261B3F active row highlight
    pub const ROW_HI_BORDER: Rgb = (104, 66, 138); // #68428A active row rim
    pub const TAB_ACTIVE: Rgb = (44, 30, 68);    // #2C1E44 active category tab fill
    pub const TAB_HOVER: Rgb = (31, 23, 50);     // #1F1732 hovered category tab fill
    pub const BADGE_LIVE_BG: Rgb = (15, 46, 38); // #0F2E26 dark mint badge well
    pub const BADGE_AMBER_BG: Rgb = (52, 36, 16); // #342410 dark amber badge well
    pub const BADGE_PINK_BG: Rgb = (54, 19, 42); // #36132A dark pink badge well
    pub const BADGE_CYAN_BG: Rgb = (14, 42, 54); // #0E2A36 dark cyan badge well
    pub const SCROLL_TRACK: Rgb = (22, 17, 36);  // #161124 scrollbar track
    pub const SCROLL_THUMB: Rgb = (106, 86, 148); // #6A5694 scrollbar thumb
    pub const GRAPH_BG: Rgb = (18, 13, 30);      // #120D1E sparkline track
    pub const GRAPH_GRID: Rgb = (34, 26, 54);    // #221A36 sparkline 50% reference line
    pub const PINK: Rgb = (255, 79, 163);        // #FF4FA3 Vice neon pink
    pub const CYAN: Rgb = (92, 235, 255);        // #5CEBFF Vice electric cyan
    pub const MINT: Rgb = (92, 255, 184);        // #5CFFB8 active / ON / FG
    pub const AMBER: Rgb = (255, 190, 92);       // #FFBE5C changed (*) / notice
    pub const CORAL: Rgb = (255, 108, 138);      // #FF6C8A warning / dropped > 0
    pub const TEXT: Rgb = (238, 233, 248);       // #EEE9F8 crisp off-white
    pub const LABEL: Rgb = (200, 192, 222);      // #C8C0DE secondary label
    pub const MUTED: Rgb = (144, 134, 172);      // #9086AC hints / OFF / footer
    pub const DISABLED: Rgb = (90, 82, 114);     // #5A5272 greyed-out unavailable options
    pub const SHADOW: Rgb = (5, 3, 10);          // #05030A 1px drop shadow
}

/// Linearly blends `a` toward `b` by `num / den` (clamped to `0..=den`).
#[inline]
pub(super) fn blend_rgb(a: Rgb, b: Rgb, num: u32, den: u32) -> Rgb {
    if den == 0 {
        return a;
    }
    let n = num.min(den);
    let inv = den - n;
    let mix = |x: u8, y: u8| ((u32::from(x) * inv + u32::from(y) * n + den / 2) / den) as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

#[repr(C)]
struct GdiSize {
    cx: i32,
    cy: i32,
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn CreateDIBSection(
        hdc: *mut c_void,
        pbmi: *const BitmapInfo,
        usage: u32,
        ppv_bits: *mut *mut c_void,
        hsection: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
    fn DeleteObject(ho: *mut c_void) -> i32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        charset: u32,
        out_prec: u32,
        clip_prec: u32,
        quality: u32,
        pitch_family: u32,
        face: *const u16,
    ) -> *mut c_void;
    fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
    fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
    fn TextOutW(hdc: *mut c_void, x: i32, y: i32, lpstring: *const u16, c: i32) -> i32;
    fn GetTextExtentPoint32W(hdc: *mut c_void, lpstring: *const u16, c: i32, psizl: *mut GdiSize) -> i32;
    fn GdiFlush() -> i32;
}

const TRANSPARENT: i32 = 1;
const ANTIALIASED_QUALITY: u32 = 4;
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;

fn colorref((r, g, b): Rgb) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub(super) struct Canvas {
    hdc: *mut c_void,
    bmp: *mut c_void,
    old_bmp: *mut c_void,
    bits: *mut u8,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Canvas {
    pub(super) fn new(width: u32, height: u32) -> Option<Canvas> {
        if width == 0 || height == 0 {
            return None;
        }
        // SAFETY: GDI memory DC and DIB section are created together, verified non-null, and cleaned up on Drop.
        unsafe {
            let hdc = CreateCompatibleDC(std::ptr::null_mut());
            if hdc.is_null() {
                return None;
            }
            let bmi = BitmapInfo {
                header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: width as i32,
                    bi_height: -(height as i32),
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: 0,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                colors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(hdc, &bmi, 0, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(hdc);
                return None;
            }
            let old_bmp = SelectObject(hdc, bmp);
            SetBkMode(hdc, TRANSPARENT);
            Some(Canvas { hdc, bmp, old_bmp, bits: bits.cast::<u8>(), width, height })
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        let len = (self.width as usize) * (self.height as usize) * 4;
        // SAFETY: `self.bits` points to a GDI DIB buffer of `width * height * 4` bytes owned by `Canvas`.
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    pub(super) fn clear(&mut self, (r, g, b): Rgb) {
        let px = [b, g, r, 0xFF];
        for chunk in self.pixels_mut().chunks_exact_mut(4) {
            chunk.copy_from_slice(&px);
        }
    }

    pub(super) fn fill_rect(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, (r, g, b): Rgb) {
        let x0 = x0.min(self.width);
        let x1 = x1.min(self.width);
        let y0 = y0.min(self.height);
        let y1 = y1.min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let w = self.width as usize;
        let px = [b, g, r, 0xFF];
        let buf = self.pixels_mut();
        for y in y0..y1 {
            let row = (y as usize) * w * 4;
            for x in x0..x1 {
                let at = row + (x as usize) * 4;
                buf[at..at + 4].copy_from_slice(&px);
            }
        }
    }

    pub(super) fn stroke_rect(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, thickness: u32, col: Rgb) {
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let t = thickness.max(1);
        self.fill_rect(x0, y0, x1, (y0 + t).min(y1), col);
        self.fill_rect(x0, y1.saturating_sub(t).max(y0), x1, y1, col);
        self.fill_rect(x0, y0, (x0 + t).min(x1), y1, col);
        self.fill_rect(x1.saturating_sub(t).max(x0), y0, x1, y1, col);
    }

    /// Fills an axis-aligned rectangle with `cut`-pixel chamfered corners for
    /// compact tabs, status pills, and value boxes.
    pub(super) fn fill_rect_chamfer(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, cut: u32, col: Rgb) {
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let w = x1 - x0;
        let h = y1 - y0;
        let c = cut.min(w / 3).min(h / 3);
        if c == 0 {
            self.fill_rect(x0, y0, x1, y1, col);
            return;
        }
        self.fill_rect(x0, y0 + c, x1, y1 - c, col);
        for i in 0..c {
            let inset = c - i;
            self.fill_rect(x0 + inset, y0 + i, x1 - inset, y0 + i + 1, col);
            self.fill_rect(x0 + inset, y1 - 1 - i, x1 - inset, y1 - i, col);
        }
    }

    #[allow(clippy::too_many_arguments, reason = "pill rectangle bounds, border thickness, fill, and rim colors")]
    pub(super) fn fill_pill(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, border_px: u32, fill: Rgb, rim: Rgb) {
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cut = border_px.clamp(1, 2);
        self.fill_rect_chamfer(x0, y0, x1, y1, cut, rim);
        let t = border_px.max(1);
        if x1.saturating_sub(x0) > t * 2 && y1.saturating_sub(y0) > t * 2 {
            self.fill_rect_chamfer(x0 + t, y0 + t, x1 - t, y1 - t, cut.saturating_sub(1), fill);
        }
    }

    pub(super) fn stroke_border(&mut self, thickness: u32, col: Rgb) {
        self.stroke_rect(0, 0, self.width, self.height, thickness, col);
    }

    pub(super) fn fill_gradient_h(&mut self, x0: u32, y0: u32, x1: u32, y1: u32, left: Rgb, right: Rgb) {
        let x0 = x0.min(self.width);
        let x1 = x1.min(self.width);
        let y0 = y0.min(self.height);
        let y1 = y1.min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let span = (x1 - x0 - 1).max(1);
        let stride = self.width as usize;
        let buf = self.pixels_mut();
        for x in x0..x1 {
            let (r, g, b) = blend_rgb(left, right, x - x0, span);
            let px = [b, g, r, 0xFF];
            for y in y0..y1 {
                let at = ((y as usize) * stride + (x as usize)) * 4;
                buf[at..at + 4].copy_from_slice(&px);
            }
        }
    }

    pub(super) fn top_gradient_bar(&mut self, bar_h: u32, left: Rgb, right: Rgb) {
        self.fill_gradient_h(0, 0, self.width, bar_h, left, right);
    }

    pub(super) fn measure_text(&mut self, text: &str, face: &str, px_height: i32, bold: bool) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let face_w = wide_z(face);
        // SAFETY: `self.hdc` is a live memory DC and `utf16`/`face_w` remain valid through the GDI calls.
        unsafe {
            let font = CreateFontW(
                -px_height.max(8),
                0,
                0,
                0,
                if bold { FW_BOLD } else { FW_NORMAL },
                0,
                0,
                0,
                0,
                0,
                0,
                ANTIALIASED_QUALITY,
                0,
                face_w.as_ptr(),
            );
            let old_font = if !font.is_null() { SelectObject(self.hdc, font) } else { std::ptr::null_mut() };
            let mut sz = GdiSize { cx: 0, cy: 0 };
            GetTextExtentPoint32W(self.hdc, utf16.as_ptr(), utf16.len() as i32, &mut sz);
            if !font.is_null() {
                SelectObject(self.hdc, old_font);
                DeleteObject(font);
            }
            sz.cx
        }
    }

    #[allow(clippy::too_many_arguments, reason = "centered position, string, font style, color, and drop shadow")]
    pub(super) fn text_center(
        &mut self,
        center_x: i32,
        y: i32,
        text: &str,
        face: &str,
        px_height: i32,
        bold: bool,
        color: Rgb,
        shadow_px: i32,
    ) {
        let w = self.measure_text(text, face, px_height, bold);
        self.text(center_x - w / 2, y, text, face, px_height, bold, color, shadow_px);
    }

    #[allow(clippy::too_many_arguments, reason = "position, string, font style, color, and drop shadow")]
    pub(super) fn text(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        face: &str,
        px_height: i32,
        bold: bool,
        color: Rgb,
        shadow_px: i32,
    ) {
        if text.is_empty() {
            return;
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let face_w = wide_z(face);
        // SAFETY: `self.hdc` is a live memory DC and `utf16`/`face_w` remain valid through the GDI calls.
        unsafe {
            let font = CreateFontW(
                -px_height.max(8),
                0,
                0,
                0,
                if bold { FW_BOLD } else { FW_NORMAL },
                0,
                0,
                0,
                0,
                0,
                0,
                ANTIALIASED_QUALITY,
                0,
                face_w.as_ptr(),
            );
            let old_font = if !font.is_null() { SelectObject(self.hdc, font) } else { std::ptr::null_mut() };
            if shadow_px > 0 {
                SetTextColor(self.hdc, colorref(theme::SHADOW));
                TextOutW(self.hdc, x + shadow_px, y + shadow_px, utf16.as_ptr(), utf16.len() as i32);
            }
            SetTextColor(self.hdc, colorref(color));
            TextOutW(self.hdc, x, y, utf16.as_ptr(), utf16.len() as i32);
            if !font.is_null() {
                SelectObject(self.hdc, old_font);
                DeleteObject(font);
            }
        }
    }

    #[allow(clippy::too_many_arguments, reason = "right-aligned position, string, font style, color, and drop shadow")]
    pub(super) fn text_right(
        &mut self,
        right_x: i32,
        y: i32,
        text: &str,
        face: &str,
        px_height: i32,
        bold: bool,
        color: Rgb,
        shadow_px: i32,
    ) {
        if text.is_empty() {
            return;
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let face_w = wide_z(face);
        // SAFETY: `self.hdc` is a live memory DC and `utf16`/`face_w` remain valid through the GDI calls.
        unsafe {
            let font = CreateFontW(
                -px_height.max(8),
                0,
                0,
                0,
                if bold { FW_BOLD } else { FW_NORMAL },
                0,
                0,
                0,
                0,
                0,
                0,
                ANTIALIASED_QUALITY,
                0,
                face_w.as_ptr(),
            );
            let old_font = if !font.is_null() { SelectObject(self.hdc, font) } else { std::ptr::null_mut() };
            let mut sz = GdiSize { cx: 0, cy: 0 };
            GetTextExtentPoint32W(self.hdc, utf16.as_ptr(), utf16.len() as i32, &mut sz);
            let x = right_x - sz.cx;
            if shadow_px > 0 {
                SetTextColor(self.hdc, colorref(theme::SHADOW));
                TextOutW(self.hdc, x + shadow_px, y + shadow_px, utf16.as_ptr(), utf16.len() as i32);
            }
            SetTextColor(self.hdc, colorref(color));
            TextOutW(self.hdc, x, y, utf16.as_ptr(), utf16.len() as i32);
            if !font.is_null() {
                SelectObject(self.hdc, old_font);
                DeleteObject(font);
            }
        }
    }

    pub(super) fn pack(&self, format: DXGI_FORMAT, pitch: usize) -> Option<Vec<u8>> {
        // SAFETY: flushes GDI draws into `self.bits` before reading.
        unsafe { GdiFlush() };
        let w = self.width as usize;
        let h = self.height as usize;
        // SAFETY: `self.bits` holds `w * h * 4` bytes valid for the lifetime of `self`.
        let src = unsafe { std::slice::from_raw_parts(self.bits, w * h * 4) };
        let mut out = vec![0u8; pitch * h];
        match format {
            DXGI_FORMAT_B8G8R8A8_UNORM => {
                for y in 0..h {
                    let srow = y * w * 4;
                    let drow = y * pitch;
                    for x in 0..w {
                        let s = srow + x * 4;
                        let d = drow + x * 4;
                        out[d] = src[s];
                        out[d + 1] = src[s + 1];
                        out[d + 2] = src[s + 2];
                        out[d + 3] = 0xFF;
                    }
                }
            }
            DXGI_FORMAT_R8G8B8A8_UNORM => {
                for y in 0..h {
                    let srow = y * w * 4;
                    let drow = y * pitch;
                    for x in 0..w {
                        let s = srow + x * 4;
                        let d = drow + x * 4;
                        out[d] = src[s + 2];
                        out[d + 1] = src[s + 1];
                        out[d + 2] = src[s];
                        out[d + 3] = 0xFF;
                    }
                }
            }
            DXGI_FORMAT_R10G10B10A2_UNORM => {
                let hdr_pq = crate::hdr::hdr_active();
                let pw = crate::hdr::paper_white();
                for y in 0..h {
                    let srow = y * w * 4;
                    let drow = y * pitch;
                    for x in 0..w {
                        let s = srow + x * 4;
                        let (r10, g10, b10) = if hdr_pq {
                            srgb_to_hdr10_u10(src[s + 2], src[s + 1], src[s], pw)
                        } else {
                            (
                                (u32::from(src[s + 2]) * 1023 + 127) / 255,
                                (u32::from(src[s + 1]) * 1023 + 127) / 255,
                                (u32::from(src[s]) * 1023 + 127) / 255,
                            )
                        };
                        let packed = r10 | (g10 << 10) | (b10 << 20) | (3u32 << 30);
                        let d = drow + x * 4;
                        out[d..d + 4].copy_from_slice(&packed.to_le_bytes());
                    }
                }
            }
            DXGI_FORMAT_R16G16B16A16_FLOAT => {
                for y in 0..h {
                    let srow = y * w * 4;
                    let drow = y * pitch;
                    for x in 0..w {
                        let s = srow + x * 4;
                        let r = f32_to_f16(srgb_to_lin(src[s + 2]));
                        let g = f32_to_f16(srgb_to_lin(src[s + 1]));
                        let b = f32_to_f16(srgb_to_lin(src[s]));
                        let d = drow + x * 8;
                        out[d..d + 2].copy_from_slice(&r.to_le_bytes());
                        out[d + 2..d + 4].copy_from_slice(&g.to_le_bytes());
                        out[d + 4..d + 6].copy_from_slice(&b.to_le_bytes());
                        out[d + 6..d + 8].copy_from_slice(&0x3C00u16.to_le_bytes());
                    }
                }
            }
            _ => return None,
        }
        Some(out)
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: restores the original bitmap and deletes GDI handles owned by `self`.
        unsafe {
            SelectObject(self.hdc, self.old_bmp);
            DeleteObject(self.bmp);
            DeleteDC(self.hdc);
        }
    }
}

#[inline]
fn srgb_to_lin(c: u8) -> f32 {
    let x = f32::from(c) / 255.0;
    x * x
}

#[inline]
fn linear_to_pq_u10(nits: f32) -> u32 {
    let y = (nits / 10_000.0).clamp(0.0, 1.0);
    let p = y.powf(0.159_301_76);
    let pq = ((0.835_937_5 + 18.851_563 * p) / (1.0 + 18.687_5 * p)).powf(78.843_75);
    (pq * 1023.0 + 0.5).clamp(0.0, 1023.0) as u32
}

#[inline]
fn srgb_to_hdr10_u10(r: u8, g: u8, b: u8, paper_white: f32) -> (u32, u32, u32) {
    let lr = (f32::from(r) / 255.0).powf(2.2);
    let lg = (f32::from(g) / 255.0).powf(2.2);
    let lb = (f32::from(b) / 255.0).powf(2.2);
    let r2020 = (0.627_403_9 * lr + 0.329_283 * lg + 0.043_313_1 * lb) * paper_white;
    let g2020 = (0.069_097_3 * lr + 0.919_540_4 * lg + 0.011_362_3 * lb) * paper_white;
    let b2020 = (0.016_391_4 * lr + 0.088_013_3 * lg + 0.895_595_3 * lb) * paper_white;
    (linear_to_pq_u10(r2020), linear_to_pq_u10(g2020), linear_to_pq_u10(b2020))
}

#[inline]
fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    let mant = bits & 0x007F_FFFF;
    if exp <= 0 {
        sign
    } else if exp >= 31 {
        sign | 0x7C00
    } else {
        sign | ((exp as u16) << 10) | ((mant >> 13) as u16)
    }
}

pub(super) fn bpp(format: DXGI_FORMAT) -> Option<u32> {
    Some(colours(format)?[0].len() as u32)
}

#[rustfmt::skip]
pub(super) const fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        b'1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        b'3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        b'4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        b'5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        b'6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        b'7' => [0b11111, 0b00001, 0b00010, 0b00010, 0b00100, 0b00100, 0b00100],
        b'8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        b'9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        b'A' => [0b00100, 0b01010, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001],
        b'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        b'C' => [0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111],
        b'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        b'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        b'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        b'G' => [0b01111, 0b10000, 0b10000, 0b10011, 0b10001, 0b10001, 0b01111],
        b'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        b'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
        b'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        b'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        b'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        b'N' => [0b10001, 0b11001, 0b11001, 0b10101, 0b10011, 0b10011, 0b10001],
        b'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        b'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        b'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        b'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        b'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        b'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        b'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        b'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        b'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        b'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        b'.' => [0, 0, 0, 0, 0, 0b01100, 0b01100],
        b'/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        b'%' => [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011],
        b'-' => [0, 0, 0, 0b11111, 0, 0, 0],
        b'>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        b'<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        b'*' => [0, 0b00100, 0b10101, 0b01110, 0b10101, 0b00100, 0],
        b':' => [0, 0b01100, 0b01100, 0, 0b01100, 0b01100, 0],
        b'_' => [0, 0, 0, 0, 0, 0, 0b11111],
        b'=' => [0, 0, 0b11111, 0, 0b11111, 0, 0],
        b'(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        b')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        b'+' => [0, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0],
        b',' => [0, 0, 0, 0, 0b01100, 0b00100, 0b01000],
        b'!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0, 0b00100],
        b'?' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0, 0b00100],
        b' ' => [0; 7],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

pub(super) fn colours(format: DXGI_FORMAT) -> Option<[&'static [u8]; 2]> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => [&[0, 0, 0, 0xFF], &[0xFF; 4]],
        DXGI_FORMAT_R10G10B10A2_UNORM => [&[0, 0, 0, 0xC0], &[0xFF; 4]],
        DXGI_FORMAT_R16G16B16A16_FLOAT => [
            &[0, 0, 0, 0, 0, 0, 0, 0x3C],
            &[0, 0x3C, 0, 0x3C, 0, 0x3C, 0, 0x3C],
        ],
        _ => return None,
    })
}