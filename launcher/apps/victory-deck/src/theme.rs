use crate::anim::{lerp_rgb, lerp_rgba};
use deck_core::palette::Palette;
use iced::widget::{button, container, scrollable, slider, text_input};
use iced::{Background, Border, Color, Font, Shadow, Vector};

pub const PIXEL_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/PixelifySans-SemiBold.ttf");
pub const BODY_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Regular.ttf");
pub const BODY_MED_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Medium.ttf");
pub const BODY_SEMI_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-SemiBold.ttf");
pub const BODY_BOLD_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Bold.ttf");
pub const MONO_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");
pub const MONO_MED_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf");
pub const MONO_BOLD_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Bold.ttf");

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

pub fn c3(rgb: [f32; 3]) -> Color {
    Color::from_rgb(rgb[0], rgb[1], rgb[2])
}

pub fn c3a(rgb: [f32; 3], a: f32) -> Color {
    Color::from_rgba(rgb[0], rgb[1], rgb[2], a)
}

pub fn c4(rgba: [f32; 4]) -> Color {
    Color::from_rgba(rgba[0], rgba[1], rgba[2], rgba[3])
}

/// On Windows 11 with hardware DWM rounding (`dwm_rounded == true`), DWM owns the
/// exact 8px outer curve and 1px optical bezel — eliminating double borders and
/// transparent-swapchain corner wedges completely!
pub fn window_shell(p: Palette, maximized: bool, dwm_rounded: bool) -> container::Style {
    let radius = if maximized || dwm_rounded {
        0.0
    } else if cfg!(target_os = "linux") {
        12.0
    } else {
        0.0
    };
    let border_w = if maximized || dwm_rounded { 0.0 } else { 1.0 };
    container::Style {
        background: Some(Background::Color(c3(p.bg_canvas))),
        border: Border {
            color: c4(p.line_default),
            width: border_w,
            radius: radius.into(),
        },
        shadow: Shadow::default(),
        ..Default::default()
    }
}

pub fn card_style(p: Palette) -> container::Style {
    container::Style {
        background: Some(Background::Color(c3a(p.bg_surface, 0.96))),
        border: Border {
            color: c4(p.line_default),
            width: 1.0,
            radius: 12.0.into(),
        },
        ..Default::default()
    }
}

pub fn card_tinted(_p: Palette, tint: [f32; 3], border_alpha: f32, bg_alpha: f32) -> container::Style {
    container::Style {
        background: Some(Background::Color(c3a(tint, bg_alpha))),
        border: Border {
            color: c3a(tint, border_alpha),
            width: 1.0,
            radius: 12.0.into(),
        },
        ..Default::default()
    }
}

pub fn dock_style(p: Palette) -> container::Style {
    container::Style {
        background: Some(Background::Color(c3(p.bg_surface))),
        border: Border {
            color: c4(p.line_default),
            width: 1.0,
            radius: 12.0.into(),
        },
        ..Default::default()
    }
}

/// Smoothly animated PLAY button with breathing glow + hover color lift + press dip.
pub fn btn_play_anim(
    p: Palette,
    hover: f32,
    press: f32,
    pulse: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let lift = (hover - press * 0.65).clamp(-0.4, 1.0);
    let bg = lerp_rgb(p.green, p.green_soft, (lift * 0.85).clamp(0.0, 1.0));
    let glow_a = 0.14 + 0.06 * pulse + 0.14 * hover - 0.08 * press;
    let blur = 18.0 + 6.0 * pulse + 10.0 * hover - 6.0 * press;
    let off_y = (5.0 - 2.0 * hover + 3.0 * press).max(1.0);
    move |_, _| button::Style {
        background: Some(Background::Color(c3(bg))),
        text_color: c3(p.green_ink),
        border: Border {
            color: c3a(p.green_soft, 0.25 * hover),
            width: if hover > 0.05 { 1.0 } else { 0.0 },
            radius: 14.0.into(),
        },
        shadow: Shadow {
            color: c3a(p.green, glow_a.clamp(0.05, 0.36)),
            offset: Vector::new(0.0, off_y),
            blur_radius: blur,
        },
        ..Default::default()
    }
}

pub fn btn_partner_anim(
    p: Palette,
    hover: f32,
    press: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let bg = lerp_rgb(p.partner, p.partner_soft, (hover * 0.45 - press * 0.2).clamp(0.0, 1.0));
    move |_, _| button::Style {
        background: Some(Background::Color(c3(bg))),
        text_color: c3(p.partner_ink),
        border: Border {
            radius: 11.0.into(),
            ..Default::default()
        },
        shadow: Shadow {
            color: c3a(p.partner, 0.12 + 0.14 * hover),
            offset: Vector::new(0.0, 4.0 + 2.0 * press),
            blur_radius: 14.0 + 8.0 * hover,
        },
        ..Default::default()
    }
}

pub fn btn_tab_anim(
    p: Palette,
    active: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let bg = if active {
        c3(lerp_rgb(p.green, p.green_soft, hover * 0.35))
    } else {
        c3a(p.ink_1, hover * 0.085)
    };
    let fg = if active {
        c3(p.green_ink)
    } else {
        c3(lerp_rgb(p.ink_2, p.ink_1, hover))
    };
    move |_, _| button::Style {
        background: Some(Background::Color(bg)),
        text_color: fg,
        border: Border {
            radius: 9.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Transparent hit target for presets rendered over the sliding `PresetRail` canvas.
pub fn btn_preset_clear(
    p: Palette,
    active: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let bg = if active {
        Color::TRANSPARENT
    } else {
        c3a(p.ink_1, hover * 0.055)
    };
    move |_, _| button::Style {
        background: Some(Background::Color(bg)),
        text_color: c3(if active {
            p.green
        } else {
            lerp_rgb(p.ink_2, p.ink_1, hover)
        }),
        border: Border {
            radius: 8.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn btn_seg_anim(
    p: Palette,
    active: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let bg = if active {
        c3(lerp_rgb(p.green, p.green_soft, hover * 0.35))
    } else {
        c3a(p.ink_1, 0.035 + hover * 0.075)
    };
    let fg = if active {
        c3(p.green_ink)
    } else {
        c3(lerp_rgb(p.ink_2, p.ink_1, hover))
    };
    let border_c = if active {
        c3(p.green)
    } else {
        c4(lerp_rgba(p.line_subtle, p.line_default, hover))
    };
    move |_, _| button::Style {
        background: Some(Background::Color(bg)),
        text_color: fg,
        border: Border {
            color: border_c,
            width: 1.0,
            radius: 9.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_seg(p: Palette, active: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let (bg, fg, border_c) = if active {
            (c3(p.green), c3(p.green_ink), c3(p.green))
        } else if hovered {
            (c3a(p.ink_1, 0.09), c3(p.ink_1), c4(p.line_default))
        } else {
            (c3a(p.ink_1, 0.035), c3(p.ink_2), c4(p.line_subtle))
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 9.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_wc_anim(
    p: Palette,
    is_close: bool,
    disabled: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let bg = if disabled {
        Color::TRANSPARENT
    } else if is_close {
        c3a(p.partner, 0.10 + hover * 0.88)
    } else {
        c3a(p.ink_1, hover * 0.12)
    };
    let fg = if disabled {
        c3a(p.ink_3, 0.35)
    } else if is_close {
        c3(lerp_rgb(p.partner_soft, p.partner_ink, hover))
    } else {
        c3(lerp_rgb(p.ink_2, p.ink_1, hover))
    };
    move |_, _| button::Style {
        background: Some(Background::Color(bg)),
        text_color: fg,
        border: Border {
            radius: 6.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn btn_ghost_anim(
    p: Palette,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, _| button::Style {
        background: Some(Background::Color(c3a(p.ink_1, 0.04 + hover * 0.065))),
        text_color: c3(p.ink_1),
        border: Border {
            color: c4(lerp_rgba(p.line_default, [p.green_soft[0], p.green_soft[1], p.green_soft[2], 0.34], hover)),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

pub fn btn_alert_anim(
    p: Palette,
    active: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, _| {
        if active {
            button::Style {
                background: Some(Background::Color(c3a(p.partner, 0.11 + hover * 0.12))),
                text_color: c3(p.partner_soft),
                border: Border {
                    color: c3a(p.partner, 0.42 + hover * 0.25),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            }
        } else {
            button::Style {
                background: Some(Background::Color(c3a(p.ink_1, 0.04 + hover * 0.06))),
                text_color: c3(p.ink_1),
                border: Border {
                    color: c4(p.line_default),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            }
        }
    }
}

pub fn input_style(p: Palette) -> impl Fn(&iced::Theme, text_input::Status) -> text_input::Style {
    move |_, status| {
        let focused = matches!(status, text_input::Status::Focused { .. });
        text_input::Style {
            background: Background::Color(c3(p.bg_elevated)),
            border: Border {
                color: if focused { c3a(p.green, 0.55) } else { c4(p.line_default) },
                width: 1.0,
                radius: 10.0.into(),
            },
            icon: c3(p.ink_3),
            placeholder: c3(p.ink_3),
            value: c3(p.ink_1),
            selection: c3a(p.green, 0.3),
        }
    }
}

/// Custom Victory Green slider matching the dot-matrix obsidian palette (replaces default blue).
pub fn slider_style(p: Palette) -> impl Fn(&iced::Theme, slider::Status) -> slider::Style {
    move |_, status| {
        let active = matches!(status, slider::Status::Hovered | slider::Status::Dragged);
        slider::Style {
            rail: slider::Rail {
                backgrounds: (
                    Background::Color(c3(if active { p.green_soft } else { p.green })),
                    Background::Color(c3a(p.ink_1, 0.14)),
                ),
                width: 4.0,
                border: Border {
                    radius: 2.0.into(),
                    ..Default::default()
                },
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle {
                    radius: if active { 7.5 } else { 6.5 },
                },
                background: Background::Color(c3(if active { p.green_soft } else { p.ink_1 })),
                border_width: if active { 2.0 } else { 1.5 },
                border_color: c3(p.green),
            },
        }
    }
}

pub fn tag_style(p: Palette, warn: bool) -> container::Style {
    let tint = if warn { p.amber } else { p.ink_3 };
    container::Style {
        background: Some(Background::Color(c3a(tint, if warn { 0.14 } else { 0.10 }))),
        border: Border {
            color: c3a(tint, if warn { 0.42 } else { 0.24 }),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

/// Sleek Obsidian + subtle Victory Green hover scrollbar replacing the thick default rail.
pub fn scrollable_style(p: Palette) -> impl Fn(&iced::Theme, scrollable::Status) -> scrollable::Style {
    move |_, status| {
        let hovered = matches!(
            status,
            scrollable::Status::Hovered { .. } | scrollable::Status::Dragged { .. }
        );
        let scroller_col = if hovered {
            c3a(p.green, 0.55)
        } else {
            c3a(p.ink_1, 0.16)
        };
        let rail = scrollable::Rail {
            background: None,
            border: Border::default(),
            scroller: scrollable::Scroller {
                background: Background::Color(scroller_col),
                border: Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
            },
        };
        scrollable::Style {
            container: container::Style::default(),
            vertical_rail: rail,
            horizontal_rail: rail,
            gap: None,
            auto_scroll: scrollable::AutoScroll {
                background: Background::Color(c3a(p.bg_surface, 0.8)),
                border: Border::default(),
                shadow: Shadow::default(),
                icon: c3(p.ink_2),
            },
        }
    }
}
