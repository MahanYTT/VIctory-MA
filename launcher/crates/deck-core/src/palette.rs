//! Launcher palettes.
//!
//! `green` and `partner` are *fills*: they always carry `green_ink` /
//! `partner_ink` on top. Anything drawn straight on a background (text, icons,
//! hairlines) uses `accent`, `partner_soft` or `amber`, because the light
//! theme's pistachio fill is 1.2:1 against its own canvas and vanishes as text.
//! The test below holds every such pair to WCAG AA (4.5:1) in all three themes.

use crate::ThemeKind;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg_void: [f32; 3],
    pub bg_canvas: [f32; 3],
    pub bg_surface: [f32; 3],
    pub bg_elevated: [f32; 3],
    pub bg_panel: [f32; 3],
    pub line_subtle: [f32; 4],
    pub line_default: [f32; 4],
    pub ink_1: [f32; 3],
    pub ink_2: [f32; 3],
    pub ink_3: [f32; 3],
    pub green: [f32; 3],
    pub green_soft: [f32; 3],
    /// `green` under the pointer.
    pub green_hover: [f32; 3],
    /// The brand green, readable straight on any background.
    pub accent: [f32; 3],
    pub green_deep: [f32; 3],
    pub green_ink: [f32; 3],
    pub partner: [f32; 3],
    pub partner_soft: [f32; 3],
    pub partner_deep: [f32; 3],
    pub partner_ink: [f32; 3],
    pub amber: [f32; 3],
    pub is_dark: bool,
}

const fn rgb(hex: u32) -> [f32; 3] {
    [
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
    ]
}

const fn rgba(hex: u32, a: f32) -> [f32; 4] {
    [
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
        a,
    ]
}

impl Palette {
    pub const fn for_theme(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::DotMatrixDark => Self {
                bg_void: rgb(0x070908),
                bg_canvas: rgb(0x0B0E0C),
                bg_surface: rgb(0x111613),
                bg_elevated: rgb(0x161C18),
                bg_panel: rgb(0x1C2420),
                line_subtle: rgba(0xE8F4E4, 0.08),
                line_default: rgba(0xE8F4E4, 0.15),
                ink_1: rgb(0xF3F7F1),
                ink_2: rgb(0xB4BEB0),
                ink_3: rgb(0x858F82),
                green: rgb(0x9BF06A),
                green_soft: rgb(0xDCF4CA),
                green_hover: rgb(0xB6F78F),
                accent: rgb(0x9BF06A),
                green_deep: rgb(0x183214),
                green_ink: rgb(0x0C1409),
                partner: rgb(0xFF5D4D),
                partner_soft: rgb(0xFFB5AD),
                partner_deep: rgb(0x341512),
                partner_ink: rgb(0x160706),
                amber: rgb(0xFFC457),
                is_dark: true,
            },
            ThemeKind::PhosphorAmber => Self {
                bg_void: rgb(0x070908),
                bg_canvas: rgb(0x0B0E0C),
                bg_surface: rgb(0x111613),
                bg_elevated: rgb(0x161C18),
                bg_panel: rgb(0x1C2420),
                line_subtle: rgba(0xE8F4E4, 0.08),
                line_default: rgba(0xE8F4E4, 0.15),
                ink_1: rgb(0xF3F7F1),
                ink_2: rgb(0xB4BEB0),
                ink_3: rgb(0x858F82),
                green: rgb(0x9BF06A),
                green_soft: rgb(0xDCF4CA),
                green_hover: rgb(0xB6F78F),
                accent: rgb(0x9BF06A),
                green_deep: rgb(0x183214),
                green_ink: rgb(0x0C1409),
                partner: rgb(0xFFC457),
                partner_soft: rgb(0xFFE1A3),
                partner_deep: rgb(0x33250C),
                partner_ink: rgb(0x1A1204),
                amber: rgb(0xFF8C52),
                is_dark: true,
            },
            ThemeKind::MaLightMist => Self {
                bg_void: rgb(0xDCE1DA),
                bg_canvas: rgb(0xECEFE9),
                bg_surface: rgb(0xF8FAF6),
                bg_elevated: rgb(0xFFFFFF),
                bg_panel: rgb(0xE1E6DD),
                line_subtle: rgba(0x182117, 0.08),
                line_default: rgba(0x182117, 0.16),
                ink_1: rgb(0x141B12),
                ink_2: rgb(0x465243),
                ink_3: rgb(0x5A6556),
                green: rgb(0xC4E8A8),
                green_soft: rgb(0x4F7B32),
                green_hover: rgb(0xB2DC91),
                accent: rgb(0x3F6B24),
                green_deep: rgb(0xE3F2D7),
                green_ink: rgb(0x10180D),
                partner: rgb(0xCB2F22),
                partner_soft: rgb(0xA62418),
                partner_deep: rgb(0xFDE5E2),
                partner_ink: rgb(0xFFFFFF),
                amber: rgb(0x8A5600),
                is_dark: false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: [f32; 3]) -> f32 {
        let lin = |v: f32| if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    }

    fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_text_colour_is_readable_in_every_theme() {
        for kind in [ThemeKind::DotMatrixDark, ThemeKind::MaLightMist, ThemeKind::PhosphorAmber] {
            let p = Palette::for_theme(kind);
            let inks = [
                ("ink_1", p.ink_1),
                ("ink_2", p.ink_2),
                ("ink_3", p.ink_3),
                ("accent", p.accent),
                ("partner_soft", p.partner_soft),
                ("amber", p.amber),
            ];
            let grounds = [
                ("bg_canvas", p.bg_canvas),
                ("bg_surface", p.bg_surface),
                ("bg_elevated", p.bg_elevated),
            ];
            for (ink, fg) in inks {
                for (ground, bg) in grounds {
                    let c = contrast(fg, bg);
                    assert!(c >= 4.5, "{kind:?}: {ink} on {ground} is {c:.2}:1");
                }
            }
            for (name, fg, bg) in [
                ("green", p.green_ink, p.green),
                ("green_hover", p.green_ink, p.green_hover),
                ("partner", p.partner_ink, p.partner),
            ] {
                let c = contrast(fg, bg);
                assert!(c >= 4.5, "{kind:?}: ink on {name} is {c:.2}:1");
            }
        }
    }
}
