use crate::anim::{lerp_rgb, lerp_rgba};
use deck_core::palette::Palette;
use iced::overlay::menu;
use iced::widget::{button, container, pick_list, slider, text_input};
use iced::{Background, Border, Color, Font, Shadow, Vector};

pub const PIXEL_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/PixelifySans-SemiBold.ttf");
pub const BODY_MED_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Medium.ttf");
pub const BODY_SEMI_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-SemiBold.ttf");
pub const BODY_BOLD_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk-Bold.ttf");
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
/// exact 8px outer curve and 1px optical bezel — zero double borders.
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

/// GPU-native soft glowing PLAY button with breathing ambience + hover lift + press dip.
pub fn btn_play_anim(
    p: Palette,
    hover: f32,
    press: f32,
    pulse: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        if status == button::Status::Disabled {
            return button::Style {
                background: Some(Background::Color(c3a(p.ink_1, 0.06))),
                text_color: c3(p.ink_3),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 12.0.into(),
                },
                shadow: Shadow::default(),
                ..Default::default()
            };
        }
        let eff_press = if status == button::Status::Pressed {
            press.max(0.85)
        } else {
            press
        };
        let lift = (hover - eff_press * 0.65).clamp(-0.4, 1.0);
        let bg = lerp_rgb(p.green, p.green_soft, (lift * 0.55).clamp(0.0, 1.0));
        let glow_a = (0.14 + 0.06 * pulse + 0.14 * hover - 0.09 * eff_press).clamp(0.05, 0.34);
        let blur = 16.0 + 6.0 * pulse + 10.0 * hover - 6.0 * eff_press;
        let off_y = (4.0 - 1.5 * hover + 2.5 * eff_press).max(1.0);
        button::Style {
            background: Some(Background::Color(c3(bg))),
            text_color: c3(p.green_ink),
            border: Border {
                color: c3a(p.green_soft, 0.32 * hover),
                width: if hover > 0.04 { 1.0 } else { 0.0 },
                radius: 12.0.into(),
            },
            shadow: Shadow {
                color: c3a(p.green, glow_a),
                offset: Vector::new(0.0, off_y),
                blur_radius: blur,
            },
            ..Default::default()
        }
    }
}

pub fn btn_partner_anim(
    p: Palette,
    hover: f32,
    press: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        if status == button::Status::Disabled {
            return button::Style {
                background: Some(Background::Color(c3a(p.partner, 0.16))),
                text_color: c3a(p.ink_1, 0.50),
                border: Border {
                    color: c3a(p.partner, 0.22),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                shadow: Shadow::default(),
                ..Default::default()
            };
        }
        let eff_press = if status == button::Status::Pressed {
            press.max(0.85)
        } else {
            press
        };
        let bg = lerp_rgb(p.partner, p.partner_soft, (hover * 0.40 - eff_press * 0.20).clamp(0.0, 1.0));
        button::Style {
            background: Some(Background::Color(c3(bg))),
            text_color: c3(p.partner_ink),
            border: Border {
                radius: 10.0.into(),
                ..Default::default()
            },
            shadow: Shadow {
                color: c3a(p.partner, 0.12 + 0.14 * hover),
                offset: Vector::new(0.0, 3.0 + 1.5 * eff_press),
                blur_radius: 12.0 + 6.0 * hover,
            },
            ..Default::default()
        }
    }
}

pub fn btn_tab_anim(
    p: Palette,
    active: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    let bg = if active {
        c3(lerp_rgb(p.green, p.green_soft, hover * 0.28))
    } else {
        c3a(p.ink_1, hover * 0.08)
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

/// Transparent hit target rendered over the sliding `PresetRail` canvas.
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
        c3(lerp_rgb(p.green, p.green_soft, hover * 0.25))
    } else {
        c3a(p.ink_1, 0.035 + hover * 0.07)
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
    move |_, status| {
        if status == button::Status::Disabled {
            return button::Style {
                background: Some(Background::Color(c3a(p.ink_1, 0.04))),
                text_color: c3a(p.ink_3, 0.55),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            };
        }
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_seg(p: Palette, active: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        if status == button::Status::Disabled {
            return button::Style {
                background: Some(Background::Color(c3a(p.ink_1, 0.04))),
                text_color: c3a(p.ink_3, 0.55),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            };
        }
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let (bg, fg, border_c) = if active {
            (c3(p.green), c3(p.green_ink), c3(p.green))
        } else if hovered {
            (c3a(p.ink_1, 0.09), c3(p.ink_1), c4(p.line_default))
        } else {
            (c3a(p.ink_1, 0.03), c3(p.ink_2), c4(p.line_subtle))
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        }
    }
}

/// Compact pill-style segmented button inside a shared bordered track (`Series S | Series X | PS5 Pro`).
pub fn btn_seg_inner(
    p: Palette,
    active: bool,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        if active {
            button::Style {
                background: Some(Background::Color(c3(p.green))),
                text_color: c3(p.green_ink),
                border: Border {
                    radius: 6.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        } else {
            button::Style {
                background: Some(Background::Color(if hovered {
                    c3a(p.ink_1, 0.08)
                } else {
                    Color::TRANSPARENT
                })),
                text_color: c3(if hovered { p.ink_1 } else { p.ink_2 }),
                border: Border {
                    radius: 6.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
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
    move |_, status| {
        if status == button::Status::Disabled || disabled {
            return button::Style {
                background: Some(Background::Color(Color::TRANSPARENT)),
                text_color: c3a(p.ink_3, 0.35),
                border: Border {
                    radius: 6.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            };
        }
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                radius: 6.0.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

pub fn btn_ghost_anim(
    p: Palette,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        if status == button::Status::Disabled {
            return button::Style {
                background: Some(Background::Color(c3a(p.ink_1, 0.025))),
                text_color: c3a(p.ink_3, 0.50),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 9.0.into(),
                },
                ..Default::default()
            };
        }
        button::Style {
            background: Some(Background::Color(c3a(p.ink_1, 0.04 + hover * 0.06))),
            text_color: c3(p.ink_1),
            border: Border {
                color: c4(lerp_rgba(
                    p.line_default,
                    [p.green_soft[0], p.green_soft[1], p.green_soft[2], 0.36],
                    hover,
                )),
                width: 1.0,
                radius: 9.0.into(),
            },
            ..Default::default()
        }
    }
}

pub fn btn_alert_anim(
    p: Palette,
    active: bool,
    hover: f32,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        if status == button::Status::Disabled {
            return button::Style {
                background: Some(Background::Color(c3a(p.ink_1, 0.03))),
                text_color: c3a(p.ink_3, 0.55),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 9.0.into(),
                },
                ..Default::default()
            };
        }
        if active {
            button::Style {
                background: Some(Background::Color(c3a(p.partner, 0.12 + hover * 0.12))),
                text_color: c3(p.partner_soft),
                border: Border {
                    color: c3a(p.partner, 0.44 + hover * 0.25),
                    width: 1.0,
                    radius: 9.0.into(),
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
                    radius: 9.0.into(),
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
                color: if focused {
                    c3a(p.green, 0.60)
                } else {
                    c4(p.line_default)
                },
                width: 1.0,
                radius: 8.0.into(),
            },
            icon: c3(p.ink_3),
            placeholder: c3(p.ink_3),
            value: c3(p.ink_1),
            selection: c3a(p.green, 0.30),
        }
    }
}

/// Obsidian-green dropdown matching the launcher design (replaces default blue).
pub fn pick_list_style(p: Palette) -> impl Fn(&iced::Theme, pick_list::Status) -> pick_list::Style {
    move |_, status| {
        let active = matches!(status, pick_list::Status::Hovered | pick_list::Status::Opened { .. });
        let opened = matches!(status, pick_list::Status::Opened { .. });
        pick_list::Style {
            text_color: c3(p.ink_1),
            placeholder_color: c3(p.ink_3),
            handle_color: c3(if active { p.green } else { p.ink_3 }),
            background: Background::Color(c3(if active { p.bg_elevated } else { p.bg_surface })),
            border: Border {
                color: if opened {
                    c3a(p.green, 0.60)
                } else if active {
                    c4(p.line_default)
                } else {
                    c4(p.line_subtle)
                },
                width: 1.0,
                radius: 8.0.into(),
            },
        }
    }
}

pub fn pick_menu_style(p: Palette) -> impl Fn(&iced::Theme) -> menu::Style {
    move |_| menu::Style {
        background: Background::Color(c3(p.bg_elevated)),
        border: Border {
            color: c4(p.line_default),
            width: 1.0,
            radius: 9.0.into(),
        },
        text_color: c3(p.ink_1),
        selected_text_color: c3(p.green_ink),
        selected_background: Background::Color(c3(p.green)),
        shadow: Shadow {
            color: c3a([0.0, 0.0, 0.0], 0.45),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 18.0,
        },
    }
}

/// Custom Victory Green slider matching the obsidian palette.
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

pub fn tag_tinted(tint: [f32; 3], bg_a: f32, border_a: f32) -> container::Style {
    container::Style {
        background: Some(Background::Color(c3a(tint, bg_a))),
        border: Border {
            color: c3a(tint, border_a),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}
