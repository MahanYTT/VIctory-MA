//! Type scale, shapes and surface styles.
//!
//! Tints are opaque mixes ([`mix`]) rather than translucent overlays. The
//! renderer blends alpha in linear light, where 4% white over near-black comes
//! out as a mid grey slab and 4% green as olive; a mix is the colour it says.

use crate::anim::lerp_rgb;
use crate::controls::{Feel, Skin};
use deck_core::palette::Palette;
use iced::overlay::menu;
use iced::widget::{container, pick_list, slider, text_input};
use iced::{Background, Border, Color, Font, Shadow, Vector};

pub const PIXEL_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/PixelifySans-SemiBold.ttf");
pub const BODY_MED_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Medium.ttf");
pub const BODY_SEMI_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-SemiBold.ttf");
pub const BODY_BOLD_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Bold.ttf");
pub const MONO_MED_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf");
pub const MONO_BOLD_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Bold.ttf");

/// Every face the launcher loads, in load order.
pub const FONT_FILES: &[&[u8]] = &[
    PIXEL_FONT_BYTES,
    BODY_MED_FONT_BYTES,
    BODY_SEMI_FONT_BYTES,
    BODY_BOLD_FONT_BYTES,
    MONO_MED_FONT_BYTES,
    MONO_BOLD_FONT_BYTES,
];

pub const FONT_PIXEL: Font = Font::with_name("Pixelify Sans");
pub const FONT_BODY: Font = Font {
    family: iced::font::Family::Name("Space Grotesk"),
    weight: iced::font::Weight::Medium,
    ..Font::DEFAULT
};
pub const FONT_BODY_SEMI: Font = Font {
    family: iced::font::Family::Name("Space Grotesk"),
    weight: iced::font::Weight::Semibold,
    ..Font::DEFAULT
};
pub const FONT_BODY_BOLD: Font = Font {
    family: iced::font::Family::Name("Space Grotesk"),
    weight: iced::font::Weight::Bold,
    ..Font::DEFAULT
};
pub const FONT_MONO: Font = Font {
    family: iced::font::Family::Name("JetBrains Mono"),
    weight: iced::font::Weight::Medium,
    ..Font::DEFAULT
};
pub const FONT_MONO_BOLD: Font = Font {
    family: iced::font::Family::Name("JetBrains Mono"),
    weight: iced::font::Weight::Bold,
    ..Font::DEFAULT
};

/// Caps labels over a group of values.
pub const T_MICRO: f32 = 10.5;
/// Captions, paths and measurements.
pub const T_SMALL: f32 = 11.5;
/// Running text and button labels.
pub const T_BODY: f32 = 13.0;
/// Names of settings and list entries.
pub const T_LABEL: f32 = 14.0;
/// Headline of a card.
pub const T_TITLE: f32 = 19.0;
/// The one headline of a screen.
pub const T_DISPLAY: f32 = 36.0;

/// Cards and the dock.
pub const R_CARD: f32 = 12.0;
/// Buttons, inputs and rails.
pub const R_CONTROL: f32 = 8.0;
/// Chips and anything nested in a control.
pub const R_CHIP: f32 = 5.0;

/// Height of every ordinary button, input and dropdown.
pub const CONTROL_H: f32 = 34.0;

pub fn c3(rgb: [f32; 3]) -> Color {
    Color::from_rgb(rgb[0], rgb[1], rgb[2])
}

/// `ground` with a share `t` of `ink` in it, both as the eye reads them.
pub fn mix(ground: [f32; 3], ink: [f32; 3], t: f32) -> [f32; 3] {
    lerp_rgb(ground, ink, t)
}

fn outline(colour: [f32; 3], radius: f32) -> Border {
    Border { color: c3(colour), width: 1.0, radius: radius.into() }
}

/// Hairline between things on `bg_canvas` or `bg_surface`.
pub fn hairline(p: Palette) -> [f32; 3] {
    mix(p.bg_surface, p.ink_1, 0.14)
}

/// On Windows 11 DWM rounds the window and draws its bezel, so the shell adds
/// neither; elsewhere it draws its own.
pub fn window_shell(p: Palette, maximized: bool, dwm_rounded: bool) -> container::Style {
    let own_edge = !maximized && !dwm_rounded;
    container::Style {
        background: Some(c3(p.bg_canvas).into()),
        border: Border {
            color: c3(mix(p.bg_canvas, p.ink_1, 0.18)),
            width: if own_edge { 1.0 } else { 0.0 },
            radius: if own_edge && cfg!(target_os = "linux") { 12.0 } else { 0.0 }.into(),
        },
        ..Default::default()
    }
}

pub fn card_style(p: Palette) -> container::Style {
    container::Style {
        background: Some(c3(p.bg_surface).into()),
        border: outline(hairline(p), R_CARD),
        ..Default::default()
    }
}

/// Card that asks for attention in `tint`.
pub fn card_tinted(p: Palette, tint: [f32; 3]) -> container::Style {
    container::Style {
        background: Some(c3(mix(p.bg_surface, tint, 0.07)).into()),
        border: outline(mix(p.bg_surface, tint, 0.45), R_CARD),
        ..Default::default()
    }
}

/// Recessed area inside a card.
pub fn well_style(p: Palette) -> container::Style {
    container::Style {
        background: Some(c3(mix(p.bg_surface, p.ink_1, 0.035)).into()),
        border: outline(mix(p.bg_surface, p.ink_1, 0.08), R_CONTROL),
        ..Default::default()
    }
}

pub fn chip_style(p: Palette, tint: [f32; 3]) -> container::Style {
    container::Style {
        background: Some(c3(mix(p.bg_surface, tint, 0.12)).into()),
        border: outline(mix(p.bg_surface, tint, 0.38), R_CHIP),
        ..Default::default()
    }
}

fn disabled(p: Palette) -> Skin {
    Skin {
        fill: Some(c3(mix(p.bg_surface, p.ink_1, 0.04))),
        ink: Some(c3(mix(p.bg_surface, p.ink_3, 0.75))),
        border: outline(mix(p.bg_surface, p.ink_1, 0.09), R_CONTROL),
        ..Skin::default()
    }
}

/// The launch key: a raised cap whose lip closes as it is pressed.
pub fn play_skin(p: Palette) -> impl Fn(Feel) -> Skin {
    move |f| {
        if !f.enabled {
            return Skin { border: outline(hairline(p), R_CARD), ..disabled(p) };
        }
        let lip = mix(p.green, p.bg_void, if p.is_dark { 0.55 } else { 0.30 });
        Skin {
            fill: Some(c3(mix(lerp_rgb(p.green, p.green_hover, f.hover), p.bg_void, 0.10 * f.press))),
            ink: Some(c3(p.green_ink)),
            border: Border { radius: R_CARD.into(), ..Border::default() },
            shadow: Shadow {
                color: c3(lip),
                offset: Vector::new(0.0, PLAY_LIP * (1.0 - f.press)),
                blur_radius: 0.0,
            },
        }
    }
}

/// Height of the lip under [`play_skin`], and how far the key travels.
pub const PLAY_LIP: f32 = 4.0;

/// The main action of a card.
pub fn solid_skin(p: Palette) -> impl Fn(Feel) -> Skin {
    filled(p, p.green, p.green_hover, p.green_ink)
}

/// An action that replaces or restarts something.
pub fn partner_skin(p: Palette) -> impl Fn(Feel) -> Skin {
    filled(p, p.partner, mix(p.partner, [1.0; 3], 0.16), p.partner_ink)
}

fn filled(p: Palette, rest: [f32; 3], hover: [f32; 3], ink: [f32; 3]) -> impl Fn(Feel) -> Skin {
    move |f| {
        if !f.enabled {
            return disabled(p);
        }
        Skin {
            fill: Some(c3(mix(lerp_rgb(rest, hover, f.hover), p.bg_void, 0.16 * f.press))),
            ink: Some(c3(ink)),
            border: Border { radius: R_CONTROL.into(), ..Border::default() },
            ..Skin::default()
        }
    }
}

/// Every secondary action.
pub fn ghost_skin(p: Palette) -> impl Fn(Feel) -> Skin {
    move |f| {
        if !f.enabled {
            return disabled(p);
        }
        Skin {
            fill: Some(c3(mix(p.bg_surface, p.ink_1, 0.05 + 0.06 * f.hover - 0.05 * f.press))),
            ink: Some(c3(lerp_rgb(mix(p.ink_2, p.ink_1, 0.5), p.ink_1, f.hover))),
            border: outline(mix(p.bg_surface, p.ink_1, 0.16 + 0.12 * f.hover), R_CONTROL),
            ..Skin::default()
        }
    }
}

/// A secondary action in a warning colour.
pub fn tinted_skin(p: Palette, tint: [f32; 3]) -> impl Fn(Feel) -> Skin {
    move |f| {
        if !f.enabled {
            return disabled(p);
        }
        Skin {
            fill: Some(c3(mix(p.bg_surface, tint, 0.12 + 0.10 * f.hover - 0.06 * f.press))),
            ink: Some(c3(lerp_rgb(tint, p.ink_1, 0.25 * f.hover))),
            border: outline(mix(p.bg_surface, tint, 0.42 + 0.25 * f.hover), R_CONTROL),
            ..Skin::default()
        }
    }
}

/// A bare icon or text button: nothing but ink until the pointer is on it.
pub fn bare_skin(p: Palette, hot: [f32; 3]) -> impl Fn(Feel) -> Skin {
    move |f| Skin {
        fill: (f.hover > 0.0).then(|| c3(mix(p.bg_surface, hot, 0.12 * f.hover + 0.06 * f.press))),
        ink: Some(c3(lerp_rgb(p.ink_2, hot, f.hover))),
        border: Border { radius: 6.0.into(), ..Border::default() },
        ..Skin::default()
    }
}

/// Minimise, maximise and close.
pub fn caption_skin(p: Palette, close: bool) -> impl Fn(Feel) -> Skin {
    move |f| {
        let (hot, ink) = if close { (p.partner, p.partner_ink) } else { (mix(p.bg_elevated, p.ink_1, 0.14), p.ink_1) };
        Skin {
            fill: Some(c3(mix(lerp_rgb(p.bg_elevated, hot, f.hover), p.bg_void, 0.2 * f.press))),
            ink: Some(c3(lerp_rgb(p.ink_2, ink, f.hover))),
            border: Border { radius: 6.0.into(), ..Border::default() },
            ..Skin::default()
        }
    }
}

/// A list row that lights up under the pointer.
pub fn row_skin(p: Palette) -> impl Fn(Feel) -> Skin {
    move |f| Skin {
        fill: (f.hover > 0.0).then(|| c3(mix(p.bg_surface, p.ink_1, 0.045 * f.hover))),
        ink: None,
        border: Border { radius: R_CONTROL.into(), ..Border::default() },
        ..Skin::default()
    }
}

/// `valid: false` marks text the game would ignore.
pub fn input_style(p: Palette, valid: bool) -> impl Fn(&iced::Theme, text_input::Status) -> text_input::Style {
    move |_, status| {
        let edge = match status {
            _ if !valid => p.partner_soft,
            text_input::Status::Focused { .. } => p.accent,
            text_input::Status::Hovered => mix(p.bg_surface, p.ink_1, 0.30),
            _ => mix(p.bg_surface, p.ink_1, 0.18),
        };
        text_input::Style {
            background: c3(mix(p.bg_canvas, p.bg_surface, 0.4)).into(),
            border: outline(edge, R_CONTROL),
            icon: c3(p.ink_3),
            placeholder: c3(p.ink_3),
            value: c3(p.ink_1),
            selection: c3(mix(p.bg_surface, p.accent, 0.35)),
        }
    }
}

pub fn pick_list_style(p: Palette) -> impl Fn(&iced::Theme, pick_list::Status) -> pick_list::Style {
    move |_, status| {
        let opened = matches!(status, pick_list::Status::Opened { .. });
        let hot = opened || matches!(status, pick_list::Status::Hovered);
        let edge = if opened { p.accent } else { mix(p.bg_surface, p.ink_1, if hot { 0.30 } else { 0.18 }) };
        pick_list::Style {
            text_color: c3(p.ink_1),
            placeholder_color: c3(p.ink_2),
            handle_color: c3(if hot { p.accent } else { p.ink_3 }),
            background: c3(mix(p.bg_surface, p.ink_1, if hot { 0.07 } else { 0.03 })).into(),
            border: outline(edge, R_CONTROL),
        }
    }
}

pub fn pick_menu_style(p: Palette) -> impl Fn(&iced::Theme) -> menu::Style {
    move |_| menu::Style {
        background: c3(p.bg_elevated).into(),
        border: outline(mix(p.bg_elevated, p.ink_1, 0.22), R_CONTROL),
        text_color: c3(p.ink_1),
        selected_text_color: c3(p.green_ink),
        selected_background: c3(p.green).into(),
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if p.is_dark { 0.5 } else { 0.18 }),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 18.0,
        },
    }
}

pub fn slider_style(p: Palette) -> impl Fn(&iced::Theme, slider::Status) -> slider::Style {
    move |_, status| {
        let hot = matches!(status, slider::Status::Hovered | slider::Status::Dragged);
        slider::Style {
            rail: slider::Rail {
                backgrounds: (
                    Background::Color(c3(p.accent)),
                    Background::Color(c3(mix(p.bg_surface, p.ink_1, 0.18))),
                ),
                width: 4.0,
                border: Border { radius: 2.0.into(), ..Default::default() },
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle { radius: if hot { 9.0 } else { 8.0 } },
                background: c3(if hot { p.accent } else { p.bg_elevated }).into(),
                border_width: 2.0,
                border_color: c3(p.accent),
            },
        }
    }
}
