//! Exact Vodka settings layout, sizing, and spacing (`redesign.css` + `settings.ts`
//! + `vram-fit.css`) rendered in VIctory-MA's Victory Green + Vice Coral palette.
//!
//! Structure:
//! - `.tabs`: 44px strip, 1px bottom divider, 22px tab gap, 3px sliding underline, 190×32 search
//! - `#graphics-top`: full-width verdict h1 + 5-slot preset strip (`MAX FPS | PERFORMANCE | BALANCED | QUALITY | CUSTOM`)
//! - `.settings-layout`: 2 columns, `34px` gap, sticky `300px` `.inspector` right
//! - `#settings-content`: flat borderless rows (no outer group boxes, no dividers, no inline desc),
//!   `226×36` stepper pickers with pips, `46×26` switches, `170px` sliders, `38×30` theme swatches
//! - `.inspector`: `#vram-card` above `#row-info` above `Show changed (N)` + `Reset section`

use crate::anim::ease_out_cubic;
use crate::halftone::{PresetRail, SettingsTabRail, ToggleSwitch, VramFitBar};
use crate::theme::{
    FONT_BODY, FONT_BODY_BOLD, FONT_BODY_SEMI, FONT_MONO, FONT_MONO_BOLD, FONT_PIXEL,
    btn_ghost_anim, btn_preset_clear, btn_seg, c3, c3a, c4, card_style, input_style,
    scrollable_style, slider_style, tag_style,
};
use crate::{App, Message, effective_setting_value};
use deck_core::palette::Palette;
use deck_core::settings::{
    ENGINE_OVERRIDES, KEYBIND_GROUPS, SettingImpact, SettingKind, SettingSpec, SettingsSection,
    SettingsSubview, VODKA_SETTINGS,
};
use deck_core::{DeckTab, QualityPreset, ThemeKind};
use deck_fps::{FitStatus, estimate};
use iced::widget::{
    Space, button, canvas, column, container, mouse_area, row, rule, scrollable, slider, stack,
    text, text_input,
};
use iced::{Alignment, Background, Border, Color, Element, Length, Padding};

struct SliderMeta {
    min: f32,
    max: f32,
    step: f32,
    unit: &'static str,
    decimals: usize,
}

fn slider_meta(key: &str) -> Option<SliderMeta> {
    match key {
        "upscaler_sharpening" => Some(SliderMeta {
            min: 0.0,
            max: 100.0,
            step: 5.0,
            unit: "%",
            decimals: 0,
        }),
        "draw_scale" => Some(SliderMeta {
            min: 50.0,
            max: 100.0,
            step: 5.0,
            unit: "%",
            decimals: 0,
        }),
        "crowd_density" | "traffic_density" => Some(SliderMeta {
            min: 25.0,
            max: 100.0,
            step: 5.0,
            unit: "%",
            decimals: 0,
        }),
        "first_person_fov" => Some(SliderMeta {
            min: 60.0,
            max: 110.0,
            step: 1.0,
            unit: "°",
            decimals: 0,
        }),
        "gamma" => Some(SliderMeta {
            min: 1.6,
            max: 2.8,
            step: 0.05,
            unit: "",
            decimals: 2,
        }),
        "panel_scale" => Some(SliderMeta {
            min: 0.6,
            max: 1.6,
            step: 0.05,
            unit: "×",
            decimals: 2,
        }),
        "aimSensitivity" | "sensitivity" | "left_stick_sensitivity" | "right_stick_sensitivity" => {
            Some(SliderMeta {
                min: 0.2,
                max: 3.0,
                step: 0.05,
                unit: "×",
                decimals: 2,
            })
        }
        "hdr_peak_brightness" => Some(SliderMeta {
            min: 400.0,
            max: 2000.0,
            step: 50.0,
            unit: " nits",
            decimals: 0,
        }),
        "hdr_paper_white" => Some(SliderMeta {
            min: 80.0,
            max: 400.0,
            step: 10.0,
            unit: " nits",
            decimals: 0,
        }),
        "hdr_brightness" => Some(SliderMeta {
            min: 0.5,
            max: 2.0,
            step: 0.05,
            unit: "×",
            decimals: 2,
        }),
        "motion_blur_scale" => Some(SliderMeta {
            min: 0.0,
            max: 2.0,
            step: 0.05,
            unit: "×",
            decimals: 2,
        }),
        "motion_blur_limit" => Some(SliderMeta {
            min: 4.0,
            max: 32.0,
            step: 1.0,
            unit: " px",
            decimals: 0,
        }),
        _ => None,
    }
}

fn format_choice(key: &str, opt: &str) -> String {
    match (key, opt) {
        ("upscaler", "default") => "Auto".into(),
        ("upscaler", "off") => "Game Default (TAAU)".into(),
        ("upscaler", v) => v.to_ascii_uppercase(),
        ("upscaler_mode", "ultra performance") => "Ultra Performance".into(),
        ("upscaler_mode", "performance") => "Performance".into(),
        ("upscaler_mode", "balanced") => "Balanced".into(),
        ("upscaler_mode", "quality") => "Quality".into(),
        ("upscaler_mode", "ultra quality") => "Ultra Quality".into(),
        ("upscaler_mode", "native") => "DLAA".into(),
        ("upscaler_sharpener", "default") => "RCAS".into(),
        ("upscaler_sharpener", v) => v.to_ascii_uppercase(),
        ("frame_generation", "off") => "Off".into(),
        ("frame_generation", v) => v.replace('x', "×"),
        ("frame_generator", "default") => "Auto".into(),
        ("frame_generator", v) => v.to_ascii_uppercase(),
        ("texture_detail", "0") => "Full".into(),
        ("texture_detail", "1") => "Half".into(),
        ("texture_detail", "2") => "Quarter".into(),
        ("texture_sharpness", "default") => "Sharp".into(),
        ("anisotropic_filtering", "default") => "On".into(),
        ("display_mode", "default") => "Borderless".into(),
        ("resolution", "1280x720") => "1280 × 720".into(),
        ("resolution", "1920x1080") => "1920 × 1080".into(),
        ("resolution", "2560x1440") => "2560 × 1440".into(),
        ("resolution", "3840x2160") => "3840 × 2160".into(),
        ("frame_rate", "default") => "Auto".into(),
        ("console", "series-s") => "Series S".into(),
        ("console", "series-x") => "Series X".into(),
        ("console", "ps5-pro") => "PS5 Pro".into(),
        ("prompts", "auto") => "Auto (PC)".into(),
        ("prompts", "keys") => "PC Keys".into(),
        ("prompts", "xbox") => "Xbox".into(),
        ("prompts", "playstation") => "PlayStation".into(),
        ("vehicleAutoCenter", "auto") => "Auto (1.5s)".into(),
        ("vehicleAutoCenter", "on") => "Stock".into(),
        ("sprintMode", "tap") => "Tap A".into(),
        ("sprintMode", "holda") => "Hold A".into(),
        ("sprintMode", "click") => "Click LS".into(),
        ("sprintMode", "hold") => "Hold LS".into(),
        ("dsInput", "native") => "Native input".into(),
        ("dsInput", "sdl") => "SDL".into(),
        ("dsTriggerStrength", "strong") => "Strong (PS5)".into(),
        ("left_stick_curve" | "right_stick_curve", "default") => "Linear".into(),
        ("left_stick_curve" | "right_stick_curve", "quadratic") => "Quadratic".into(),
        ("dlssPreset", "default") => "Auto".into(),
        ("dlssPreset", v) => format!("Preset {v}"),
        ("dlssInt8", "off") => "Off (Stock FP16)".into(),
        ("dlssInt8", "auto-precision") => "Auto · Precision".into(),
        ("dlssInt8", "auto-performance") => "Auto · Perf (2:4)".into(),
        ("dlssInt8", "m-int8") => "Preset M · INT8".into(),
        ("dlssInt8", "m-perf") => "Preset M · 2:4".into(),
        ("dlssInt8", "l-int8") => "Preset L · INT8".into(),
        ("dlssInt8", "l-perf") => "Preset L · 2:4".into(),
        ("subrenderWorkers", "0") => "Auto".into(),
        ("taa", "default") => "Auto".into(),
        ("taa", "0") => "Off".into(),
        ("taa", "1") => "On".into(),
        ("taa", "2") => "On (alternate)".into(),
        ("neural_rendering_scale", "default") => "100%".into(),
        ("neural_rendering_passes", "default") => "1×".into(),
        ("neural_rendering_passes", v) => v.replace('x', "×"),
        ("neural_rendering_style", "default") => "Natural".into(),
        ("neural_rendering_strength" | "neural_rendering_detail", "default") => "100%".into(),
        ("neural_rendering_local_tone", "default") => "0%".into(),
        ("neural_rendering_skin_detail", "default") => "Auto".into(),
        ("neural_rendering_auto_mask", "default") => "On".into(),
        ("neural_rendering_preset", "default") => "Auto".into(),
        ("gameLanguage", "auto") => "System Default".into(),
        ("gameLanguage", "en-US") => "English".into(),
        ("gameLanguage", "fr-FR") => "Français".into(),
        ("gameLanguage", "de-DE") => "Deutsch".into(),
        ("gameLanguage", "it-IT") => "Italiano".into(),
        ("gameLanguage", "es-ES") => "Español (ES)".into(),
        ("gameLanguage", "es-MX") => "Español (MX)".into(),
        ("gameLanguage", "pt-BR") => "Português (BR)".into(),
        ("gameLanguage", "pt-PT") => "Português (PT)".into(),
        ("gameLanguage", "ru-RU") => "Русский".into(),
        ("gameLanguage", "pl-PL") => "Polski".into(),
        ("gameLanguage", "ko-KR") => "한국어".into(),
        ("gameLanguage", "zh-CN") => "简体中文".into(),
        ("gameLanguage", "zh-TW") => "繁體中文".into(),
        ("language", "en") => "English".into(),
        ("language", "de") => "Deutsch".into(),
        ("language", "es") => "Español".into(),
        ("language", "fr") => "Français".into(),
        ("language", "pt-BR") => "Português (BR)".into(),
        ("language", "ru") => "Русский".into(),
        ("language", "ja") => "日本語".into(),
        ("language", "zh-CN") => "简体中文".into(),
        (_, "default") => "Auto".into(),
        (_, "off") => "Off".into(),
        (_, "on") => "On".into(),
        (_, v) => {
            let mut chars = v.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

fn is_modified(app: &App, spec: &SettingSpec) -> bool {
    if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
        return false;
    }
    let cur = effective_setting_value(&app.cfg, spec.key, spec.default_val);
    !cur.eq_ignore_ascii_case(spec.default_val)
}

fn total_modified_count(app: &App) -> usize {
    VODKA_SETTINGS.iter().filter(|s| is_modified(app, s)).count()
}

fn experimental_override_count(app: &App) -> usize {
    ENGINE_OVERRIDES
        .iter()
        .filter(|ov| {
            app.cfg
                .extra_ini
                .get(ov.key)
                .is_some_and(|v| !v.eq_ignore_ascii_case("default"))
        })
        .count()
}

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let filtering = !app.settings_search.trim().is_empty() || app.settings_changed_only;

    // ---- 1. Vodka `.tabs` strip: 44px tall, bottom 1px divider, 22px gap, 3px sliding underline ----
    let tab_ids = ["stab_0", "stab_1", "stab_2", "stab_3", "stab_4", "stab_5"];
    let tab_buttons = row(SettingsSection::ALL.into_iter().enumerate().map(|(i, sec)| {
        let active = !filtering && app.settings_section == sec;
        let hover = app.anim.hover(tab_ids[i]);
        let id = tab_ids[i];
        mouse_area(
            button(
                text(sec.pro_label())
                    .size(15)
                    .font(FONT_BODY_SEMI)
                    .align_x(iced::alignment::Horizontal::Center),
            )
            .width(Length::Fill)
            .height(44)
            .padding(0)
            .style(move |_, _| button::Style {
                background: None,
                text_color: c3(if active {
                    p.ink_1
                } else {
                    crate::anim::lerp_rgb(p.ink_3, p.ink_1, hover)
                }),
                ..Default::default()
            })
            .on_press(Message::SetSettingsSection(sec)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(22)
    .height(44)
    .align_y(Alignment::Center);

    let tab_track = stack![
        tab_buttons,
        canvas(SettingsTabRail {
            palette: p,
            pos: app.anim.settings_tab_pos,
            count: SettingsSection::ALL.len(),
        })
        .width(Length::Fill)
        .height(44),
    ]
    .width(560);

    let search = text_input("Find a setting", &app.settings_search)
        .on_input(Message::SettingsSearchChanged)
        .padding([7, 11])
        .size(13)
        .font(FONT_BODY)
        .width(190)
        .style(move |_, status| {
            let focused = matches!(status, text_input::Status::Focused { .. });
            text_input::Style {
                background: Background::Color(c3(p.bg_surface)),
                border: Border {
                    color: if focused { c3a(p.green, 0.55) } else { Color::TRANSPARENT },
                    width: 1.0,
                    radius: 7.0.into(),
                },
                icon: c3(p.ink_3),
                placeholder: c3(p.ink_3),
                value: c3(p.ink_1),
                selection: c3a(p.green, 0.30),
            }
        });

    let mut search_wrap = row![search].spacing(4).align_y(Alignment::Center);
    if !app.settings_search.is_empty() {
        search_wrap = search_wrap.push(
            button(text("×").size(13).font(FONT_MONO).color(c3(p.ink_2)))
                .padding([5, 8])
                .style(btn_ghost_anim(p, app.anim.hover("clear_search")))
                .on_press(Message::SettingsSearchChanged(String::new())),
        );
    }

    let tabs_bar = column![
        row![tab_track, Space::new().width(Length::Fill), search_wrap]
            .height(44)
            .padding(Padding::from([0, 4]))
            .align_y(Alignment::Center),
        rule::horizontal(1),
    ]
    .spacing(0);

    // ---- 2. Single scroller containing `#breadcrumb` + full-width `#graphics-top` + `.settings-layout` ----
    let slide_y = (1.0 - ease_out_cubic(app.anim.settings_enter)) * 8.0;
    let mut scroll_inner: Vec<Element<'_, Message>> = Vec::new();

    if !filtering && app.settings_subview != SettingsSubview::None {
        scroll_inner.push(breadcrumb(app, p, app.settings_subview));
    }

    // Vodka renders `#graphics-top` FULL WIDTH across both columns!
    if !filtering && app.settings_subview == SettingsSubview::None && app.settings_section == SettingsSection::Graphics {
        scroll_inner.push(graphics_top(app, p));
    }

    let main_rows = build_content(app, p, filtering);
    let inspector = build_inspector(app, p, filtering);

    scroll_inner.push(
        row![main_rows, inspector]
            .spacing(34) // exact Vodka `--gap: 34px`
            .width(Length::Fill)
            .align_y(Alignment::Start)
            .into(),
    );

    let scroller = scrollable(
        container(column(scroll_inner).spacing(22).width(Length::Fill)).padding(Padding {
            top: 20.0 + slide_y,
            right: 12.0,
            bottom: 24.0,
            left: 4.0,
        }),
    )
    .direction(scrollable::Direction::Vertical(
        scrollable::Scrollbar::new().width(6).scroller_width(5).margin(2),
    ))
    .style(scrollable_style(p))
    .width(Length::Fill)
    .height(Length::Fill);

    column![tabs_bar, scroller]
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn breadcrumb<'a>(app: &'a App, p: Palette, sub: SettingsSubview) -> Element<'a, Message> {
    let parent = sub.parent().unwrap_or(app.settings_section);
    row![
        button(
            text(format!("‹  {}", parent.pro_label()))
                .size(14)
                .font(FONT_BODY)
                .color(c3(p.ink_2)),
        )
        .padding([4, 6])
        .style(|_, _| button::Style {
            background: None,
            ..Default::default()
        })
        .on_press(Message::SetSettingsSubview(SettingsSubview::None)),
        text(sub.label())
            .size(22)
            .font(FONT_PIXEL)
            .color(c3(p.ink_1)),
        Space::new().width(Length::Fill),
    ]
    .spacing(16)
    .align_y(Alignment::Center)
    .into()
}

/// Vodka `#graphics-top`: `.verdict` h1 + 5-slot `.looks` preset bar (`Max FPS | Performance | Balanced | Quality | Custom`).
fn graphics_top<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let est = estimate(&app.hw, &app.cfg);
    let is_custom = app.cfg.preset == QualityPreset::Custom;
    let headline = match est.fit {
        FitStatus::Overflow => "VRAM over budget · try Series S or Max FPS".to_string(),
        FitStatus::Tight => format!("{} · tight VRAM ({:.1} GB)", app.cfg.preset.label(), est.vram_used_mb as f32 / 1024.0),
        FitStatus::Safe => {
            if is_custom {
                format!("Custom mix · Est. {}-{} FPS", est.shown_low, est.shown_high)
            } else {
                format!("{} · Est. {}-{} FPS", app.cfg.preset.label(), est.shown_low, est.shown_high)
            }
        }
    };

    let headline_col = if est.fit == FitStatus::Overflow {
        p.partner
    } else {
        p.ink_1
    };
    let mut verdict_row = row![
        text(headline)
            .size(22)
            .font(FONT_BODY_BOLD)
            .color(c3(headline_col)),
        Space::new().width(Length::Fill),
    ]
    .spacing(16)
    .align_y(Alignment::Center);

    if app.preset_undo.is_some() {
        verdict_row = verdict_row.push(
            button(text("Undo").size(13).font(FONT_BODY).color(c3(p.green)))
                .padding([4, 8])
                .style(|_, _| button::Style {
                    background: None,
                    ..Default::default()
                })
                .on_press(Message::UndoPreset),
        );
    }

    let pids = ["sp_fast", "sp_good", "sp_pretty", "sp_max"];
    let preset_btns = row(QualityPreset::ALL.into_iter().enumerate().map(|(i, pr)| {
        let active = app.cfg.preset == pr;
        let hover = app.anim.hover(pids[i]);
        let id = pids[i];
        mouse_area(
            button(
                text(pr.label())
                    .size(16)
                    .font(FONT_PIXEL)
                    .align_x(iced::alignment::Horizontal::Center)
                    .align_y(iced::alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .height(44)
            .padding([0, 12])
            .style(btn_preset_clear(p, active, hover))
            .on_press(Message::SelectPreset(pr)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(7)
    .padding(5)
    .width(Length::Fill)
    .align_y(Alignment::Center);

    let four_presets = container(stack![
        canvas(PresetRail {
            palette: p,
            pos: app.anim.preset_pos,
            visible: !is_custom,
        })
        .width(Length::Fill)
        .height(Length::Fill),
        preset_btns,
    ])
    .height(54)
    .width(Length::Fill)
    .style(move |_| container::Style {
        background: Some(c3(p.bg_surface).into()),
        border: Border {
            color: c4(p.line_subtle),
            width: 1.0,
            radius: 9.0.into(),
        },
        ..Default::default()
    });

    // Vodka's 5th `.look.custom` slot on the right.
    let custom_slot = container(
        text("CUSTOM")
            .size(15)
            .font(FONT_PIXEL)
            .color(c3(if is_custom { p.green_ink } else { p.ink_3 })),
    )
    .width(142)
    .height(54)
    .align_x(iced::alignment::Horizontal::Center)
    .align_y(iced::alignment::Vertical::Center)
    .style(move |_| container::Style {
        background: Some(if is_custom { c3(p.green) } else { Color::TRANSPARENT }.into()),
        border: Border {
            color: if is_custom { c3(p.green) } else { c4(p.line_default) },
            width: 1.5,
            radius: 9.0.into(),
        },
        ..Default::default()
    });

    column![
        verdict_row,
        row![four_presets, custom_slot].spacing(8).width(Length::Fill),
    ]
    .spacing(16)
    .width(Length::Fill)
    .into()
}

fn build_content<'a>(app: &'a App, p: Palette, filtering: bool) -> Element<'a, Message> {
    if !filtering && app.settings_subview != SettingsSubview::None {
        return match app.settings_subview {
            SettingsSubview::Keybinds => build_keybinds_subview(app, p),
            SettingsSubview::Experimental => build_experimental_subview(app, p),
            SettingsSubview::Version => build_version_subview(app, p),
            SettingsSubview::None => unreachable!(),
        };
    }

    let q = app.settings_search.trim().to_lowercase();
    let hdr_on = effective_setting_value(&app.cfg, "hdr", "off").eq_ignore_ascii_case("on");
    let overlay_on =
        effective_setting_value(&app.cfg, "perfOverlay", "off").eq_ignore_ascii_case("on");

    let mut sections_ui: Vec<Element<'a, Message>> = Vec::new();

    if (!filtering && app.settings_section == SettingsSection::Launcher)
        || q.contains("rpc")
        || q.contains("discord")
    {
        let st = app.rpc.status();
        let api_txt = st.local_endpoint.unwrap_or_else(|| "off".into());
        sections_ui.push(
            container(
                row![
                    text("RPC").size(11).font(FONT_MONO).color(c3(p.green)),
                    text(format!("Discord: {}   ·   API: {}", st.discord_label, api_txt))
                        .size(12)
                        .font(FONT_MONO)
                        .color(c3(p.ink_2)),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .padding([8, 12])
            .width(Length::Fill)
            .style(move |_| container::Style {
                background: Some(c3a(p.green, 0.07).into()),
                border: Border {
                    color: c3a(p.green, 0.30),
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            })
            .into(),
        );
    }

    let matching: Vec<&'static SettingSpec> = VODKA_SETTINGS
        .iter()
        .filter(|spec| {
            if app.settings_changed_only && !is_modified(app, spec) {
                return false;
            }
            if !q.is_empty() {
                return spec.label.to_lowercase().contains(&q)
                    || spec.key.to_lowercase().contains(&q)
                    || spec.hint.to_lowercase().contains(&q)
                    || spec.group.to_lowercase().contains(&q)
                    || spec.section.pro_label().to_lowercase().contains(&q);
            }
            if app.settings_changed_only {
                return true;
            }
            if spec.section != app.settings_section {
                return false;
            }
            if spec.section == SettingsSection::Graphics && spec.key == "preset" {
                return false;
            }
            if !hdr_on
                && matches!(
                    spec.key,
                    "hdr_peak_brightness"
                        | "hdr_paper_white"
                        | "hdr_black_level"
                        | "hdr_brightness"
                )
            {
                return false;
            }
            if !overlay_on && spec.key == "panel_scale" {
                return false;
            }
            true
        })
        .collect();

    if matching.is_empty() {
        sections_ui.push(
            container(
                text(if !q.is_empty() {
                    format!("No settings match \"{q}\".")
                } else {
                    "All settings are at default.".into()
                })
                .size(14)
                .font(FONT_BODY)
                .color(c3(p.ink_3)),
            )
            .padding([18, 12])
            .into(),
        );
    } else {
        let mut grouped: Vec<(&'static str, Vec<&'static SettingSpec>)> = Vec::new();
        for spec in matching {
            let group_label = if filtering {
                spec.section.pro_label()
            } else if spec.section == SettingsSection::Graphics && spec.key == "console" {
                "" // Vodka puts Console profile directly above Image quality with no heading!
            } else {
                spec.group
            };
            if let Some((_, list)) = grouped.iter_mut().find(|(g, _)| *g == group_label) {
                list.push(spec);
            } else {
                grouped.push((group_label, vec![spec]));
            }
        }

        for (gi, (group_name, specs)) in grouped.into_iter().enumerate() {
            if !group_name.is_empty() {
                let top_pad = if gi == 0 && sections_ui.is_empty() {
                    0.0
                } else {
                    16.0
                };
                sections_ui.push(
                    container(
                        text(group_name)
                            .size(16)
                            .font(FONT_BODY_BOLD)
                            .color(c3(p.ink_1)),
                    )
                    .padding(Padding {
                        top: top_pad,
                        right: 12.0,
                        bottom: 4.0,
                        left: 10.0,
                    })
                    .into(),
                );
            }
            for spec in specs {
                sections_ui.push(setting_row(app, p, spec));
            }
        }
    }

    column(sections_ui)
        .spacing(2)
        .width(Length::Fill)
        .into()
}

/// Vodka flat `.setting-row`: NO group box, NO divider, NO inline desc — `min-height: 48px`.
fn setting_row<'a>(app: &'a App, p: Palette, spec: &'static SettingSpec) -> Element<'a, Message> {
    let cur = effective_setting_value(&app.cfg, spec.key, spec.default_val);
    let modified = is_modified(app, spec);
    let focused = app.hovered_setting == Some(spec.key);

    let mut label_row = row![
        text(spec.label)
            .size(15)
            .font(FONT_BODY)
            .color(c3(p.ink_1)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    // Exact Vodka modified marker: subtle 7px accent circle right next to label!
    if modified {
        label_row = label_row.push(
            container(Space::new().width(6).height(6)).style(move |_| container::Style {
                background: Some(c3(p.green).into()),
                border: Border {
                    radius: 3.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
    }
    if let Some(tag) = spec.tag {
        label_row = label_row.push(
            container(text(tag).size(10).font(FONT_BODY).color(c3(p.ink_2)))
                .padding([2, 6])
                .style(move |_| container::Style {
                    background: Some(c3(p.bg_elevated).into()),
                    border: Border {
                        radius: 5.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
        );
    }

    let control = build_control(app, p, spec, cur);

    let row_box = container(
        row![container(label_row).width(Length::Fill), control]
            .spacing(20)
            .align_y(Alignment::Center),
    )
    .height(Length::Shrink)
    .padding(Padding {
        top: 6.0,
        right: 10.0,
        bottom: 6.0,
        left: 10.0,
    })
    .width(Length::Fill)
    .style(move |_| container::Style {
        background: if focused {
            Some(c3(p.bg_surface).into())
        } else {
            None
        },
        border: Border {
            color: if focused {
                c4(p.line_default)
            } else {
                Color::TRANSPARENT
            },
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    });

    mouse_area(row_box)
        .on_enter(Message::FocusSetting(Some(spec.key)))
        .into()
}

fn build_control<'a>(
    app: &'a App,
    p: Palette,
    spec: &'static SettingSpec,
    cur: String,
) -> Element<'a, Message> {
    // `#row-console` shows all 3 choices side by side (`Series S | Series X | PS5 Pro`), just like Vodka!
    if spec.key == "console" {
        let opts = [("series-s", "Series S"), ("series-x", "Series X"), ("ps5-pro", "PS5 Pro")];
        return row(opts.into_iter().map(|(val, lbl)| {
            let active = cur.eq_ignore_ascii_case(val);
            button(
                text(lbl)
                    .size(13)
                    .font(FONT_BODY_SEMI)
                    .align_y(iced::alignment::Vertical::Center),
            )
            .padding([7, 14])
            .style(btn_seg(p, active))
            .on_press(Message::SetExtraIni(spec.key.into(), val.into()))
            .into()
        }))
        .spacing(4)
        .align_y(Alignment::Center)
        .into();
    }

    // `#row-theme` compact 38×30 two-tone swatches (`bg` + `green`), exact Vodka sizing!
    if spec.key == "theme" {
        let options = [
            (ThemeKind::DotMatrixDark, "dark"),
            (ThemeKind::MaLightMist, "light"),
            (ThemeKind::PhosphorAmber, "amber"),
        ];
        return row(options.into_iter().map(|(kind, val)| {
            let tp = Palette::for_theme(kind);
            let active = app.cfg.theme == kind;
            button(
                row![
                    container(Space::new().width(20).height(26))
                        .style(move |_| container::Style {
                            background: Some(c3(tp.bg_canvas).into()),
                            border: Border {
                                radius: iced::border::Radius {
                                    top_left: 5.5,
                                    bottom_left: 5.5,
                                    top_right: 0.0,
                                    bottom_right: 0.0,
                                },
                                ..Default::default()
                            },
                            ..Default::default()
                        }),
                    container(Space::new().width(14).height(26))
                        .style(move |_| container::Style {
                            background: Some(c3(tp.green).into()),
                            border: Border {
                                radius: iced::border::Radius {
                                    top_left: 0.0,
                                    bottom_left: 0.0,
                                    top_right: 5.5,
                                    bottom_right: 5.5,
                                },
                                ..Default::default()
                            },
                            ..Default::default()
                        }),
                ]
                .spacing(0),
            )
            .width(38)
            .height(30)
            .padding(2)
            .style(move |_, _| button::Style {
                background: Some(c3(p.bg_canvas).into()),
                border: Border {
                    color: if active { c3(p.ink_1) } else { c4(p.line_default) },
                    width: if active { 2.0 } else { 1.0 },
                    radius: 7.5.into(),
                },
                ..Default::default()
            })
            .on_press(Message::SetExtraIni(spec.key.into(), val.into()))
            .into()
        }))
        .spacing(8)
        .into();
    }

    // Lightbar compact color swatches matching the same 28px visual weight.
    if spec.key == "dsLightbar" {
        let presets: [([u8; 3], &'static str); 4] = [
            ([155, 240, 106], "#9bf06a"),
            ([255, 93, 77], "#ff5d4d"),
            ([255, 196, 87], "#ffc457"),
            ([243, 247, 241], "#f3f7f1"),
        ];
        return row(presets.into_iter().map(|(rgb, hex)| {
            let active = app.cfg.dualsense_color == rgb;
            let col = Color::from_rgb8(rgb[0], rgb[1], rgb[2]);
            button(Space::new().width(22).height(22))
                .padding(0)
                .style(move |_, _| button::Style {
                    background: Some(col.into()),
                    border: Border {
                        color: if active { c3(p.ink_1) } else { Color::TRANSPARENT },
                        width: 2.0,
                        radius: 11.0.into(),
                    },
                    ..Default::default()
                })
                .on_press(Message::SetExtraIni(spec.key.into(), hex.into()))
                .into()
        }))
        .spacing(8)
        .into();
    }

    // Vodka `.slider-control`: `170px` track + `48px` right-aligned readout!
    if let Some(meta) = slider_meta(spec.key) {
        let parsed = cur
            .trim()
            .trim_end_matches('%')
            .parse::<f32>()
            .unwrap_or_else(|_| {
                spec.default_val
                    .trim_end_matches('%')
                    .parse::<f32>()
                    .unwrap_or(meta.min)
            })
            .clamp(meta.min, meta.max);
        let readout = if meta.decimals == 0 {
            format!("{:.0}{}", parsed, meta.unit)
        } else {
            format!("{:.prec$}{}", parsed, meta.unit, prec = meta.decimals)
        };
        let key = spec.key;
        let unit = meta.unit;
        let decimals = meta.decimals;
        let sl = slider(meta.min..=meta.max, parsed, move |v| {
            let formatted = if unit == "%" {
                format!("{v:.0}%")
            } else if decimals == 0 {
                format!("{v:.0}")
            } else {
                format!("{v:.decimals$}")
            };
            Message::SetExtraIni(key.into(), formatted)
        })
        .step(meta.step)
        .width(170)
        .style(slider_style(p));

        return row![
            sl,
            text(readout)
                .size(13)
                .font(FONT_MONO)
                .color(c3(p.ink_1))
                .width(56)
                .align_x(iced::alignment::Horizontal::Right),
        ]
        .spacing(14)
        .align_y(Alignment::Center)
        .into();
    }

    match spec.kind {
        // Exact Vodka `226×36` stepper `.picker` (`[ ‹ ]   Value + pips   [ › ]`)!
        SettingKind::Choice(opts) => {
            let idx = opts
                .iter()
                .position(|o| o.eq_ignore_ascii_case(&cur))
                .unwrap_or(0);
            let prev_opt = idx.checked_sub(1).map(|i| opts[i]);
            let next_opt = if idx + 1 < opts.len() {
                Some(opts[idx + 1])
            } else {
                None
            };
            let label = format_choice(spec.key, opts[idx]);
            let pip_w = if opts.len() > 6 { 7.0 } else { 12.0 };
            let pips: Element<'a, Message> = if opts.len() <= 10 {
                row((0..opts.len()).map(|i| {
                    let on = i == idx;
                    container(Space::new().width(pip_w).height(3.0))
                        .style(move |_| container::Style {
                            background: Some(
                                if on {
                                    c3(p.green)
                                } else {
                                    c4(p.line_default)
                                }
                                .into(),
                            ),
                            border: Border {
                                radius: 1.5.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        })
                        .into()
                }))
                .spacing(3)
                .into()
            } else {
                text(format!("{} / {}", idx + 1, opts.len()))
                    .size(9)
                    .font(FONT_MONO)
                    .color(c3(p.ink_3))
                    .into()
            };

            let step_btn = |sym: &'static str, target: Option<&'static str>| {
                button(
                    text(sym)
                        .size(16)
                        .font(FONT_BODY)
                        .align_x(iced::alignment::Horizontal::Center)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .width(32)
                .height(36)
                .padding(0)
                .style(move |_, status| {
                    let h = matches!(status, button::Status::Hovered | button::Status::Pressed);
                    button::Style {
                        background: Some(c3a(p.ink_1, if h && target.is_some() { 0.08 } else { 0.0 }).into()),
                        text_color: c3a(p.ink_2, if target.is_some() { 1.0 } else { 0.25 }),
                        ..Default::default()
                    }
                })
                .on_press_maybe(target.map(|val| Message::SetExtraIni(spec.key.into(), val.into())))
            };

            let center = column![
                text(label)
                    .size(13)
                    .font(FONT_BODY_SEMI)
                    .color(c3(p.ink_1))
                    .align_x(iced::alignment::Horizontal::Center),
                pips,
            ]
            .spacing(3)
            .width(Length::Fill)
            .align_x(Alignment::Center);

            let next_wrap = opts[(idx + 1) % opts.len()];
            let center_btn = button(center)
                .width(Length::Fill)
                .padding([3, 4])
                .style(move |_, status| {
                    let h = matches!(status, button::Status::Hovered | button::Status::Pressed);
                    button::Style {
                        background: Some(c3a(p.ink_1, if h { 0.06 } else { 0.0 }).into()),
                        ..Default::default()
                    }
                })
                .on_press(Message::SetExtraIni(spec.key.into(), next_wrap.into()));

            container(
                row![step_btn("‹", prev_opt), center_btn, step_btn("›", next_opt)]
                    .align_y(Alignment::Center),
            )
            .width(226)
            .height(36)
            .style(move |_| container::Style {
                background: Some(c3(p.bg_surface).into()),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 7.0.into(),
                },
                ..Default::default()
            })
            .into()
        }
        // Vodka `.switch`: `46×26px`!
        SettingKind::Toggle => {
            let is_on = cur.eq_ignore_ascii_case("on") || cur.eq_ignore_ascii_case("true");
            let t = app.anim.toggle_val(spec.key, is_on);
            let hovered = if app.hovered_setting == Some(spec.key) { 1.0 } else { 0.0 };
            button(
                canvas(ToggleSwitch {
                    palette: p,
                    t,
                    hover: hovered,
                })
                .width(46)
                .height(26),
            )
            .padding(0)
            .style(|_, _| button::Style {
                background: None,
                ..Default::default()
            })
            .on_press(Message::SetExtraIni(
                spec.key.into(),
                if is_on { "off".into() } else { "on".into() },
            ))
            .into()
        }
        // Vodka `.sub-link`: `36px` tall `[summary ›]`!
        SettingKind::Subview(sub) => {
            let summary = match sub {
                SettingsSubview::Keybinds => format!("{} bound", app.cfg.keybinds.len()),
                SettingsSubview::Experimental => {
                    let n = experimental_override_count(app);
                    if n == 0 { String::new() } else { format!("{n} active") }
                }
                SettingsSubview::Version => format!("v{}", env!("CARGO_PKG_VERSION")),
                SettingsSubview::None => String::new(),
            };
            button(
                row![
                    text(summary).size(13).font(FONT_BODY).color(c3(p.ink_2)),
                    text("›").size(15).font(FONT_BODY).color(c3(p.ink_3)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .padding([7, 14])
            .style(move |_, status| {
                let h = matches!(status, button::Status::Hovered | button::Status::Pressed);
                button::Style {
                    background: Some(c3a(p.ink_1, if h { 0.09 } else { 0.05 }).into()),
                    border: Border {
                        radius: 7.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            })
            .on_press(Message::SetSettingsSubview(sub))
            .into()
        }
        SettingKind::Action => button(text("Apply NV Profile").size(13).font(FONT_BODY))
            .padding([7, 14])
            .style(btn_ghost_anim(p, app.anim.hover("nv_prof")))
            .on_press(Message::FixNvidiaHeap)
            .into(),
        SettingKind::Path => {
            let is_dir = matches!(
                spec.key,
                "gameDir" | "dataDir" | "cacheDir" | "shaderReplace"
            );
            row![
                text_input("Default", &cur)
                    .on_input(|val| Message::SetExtraIni(spec.key.into(), val))
                    .padding([7, 10])
                    .size(12)
                    .font(FONT_MONO)
                    .width(200)
                    .style(input_style(p)),
                button(text("Browse").size(12).font(FONT_BODY))
                    .padding([7, 12])
                    .style(btn_ghost_anim(p, 0.0))
                    .on_press(Message::PickSettingPath(spec.key, is_dir)),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
        }
        SettingKind::Text => text_input(
            if spec.default_val.is_empty() {
                "Default"
            } else {
                spec.default_val
            },
            &cur,
        )
        .on_input(|val| Message::SetExtraIni(spec.key.into(), val))
        .padding([7, 10])
        .size(12)
        .font(FONT_MONO)
        .width(226)
        .style(input_style(p))
        .into(),
    }
}

fn build_keybinds_subview<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let mut items: Vec<Element<'a, Message>> = vec![
        row![
            Space::new().width(Length::Fill),
            button(text("Reset all keys").size(12).font(FONT_BODY))
                .height(32)
                .padding([0, 12])
                .style(btn_ghost_anim(p, app.anim.hover("reset_kb")))
                .on_press(Message::ResetKeybinds),
        ]
        .into(),
    ];

    for (gi, grp) in KEYBIND_GROUPS.iter().enumerate() {
        if grp.collapsible {
            let arrow = if app.look_keys_open { "▾" } else { "▸" };
            items.push(
                button(
                    row![
                        text(format!("{arrow}  {}", grp.title))
                            .size(15)
                            .font(FONT_BODY)
                            .color(c3(p.ink_1)),
                        Space::new().width(Length::Fill),
                        text("Alt + mouse or I/J/K/L")
                            .size(11)
                            .font(FONT_MONO)
                            .color(c3(p.ink_3)),
                    ]
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding([12, 10])
                .style(|_, _| button::Style {
                    background: None,
                    ..Default::default()
                })
                .on_press(Message::ToggleLookKeys)
                .into(),
            );
            if !app.look_keys_open {
                continue;
            }
        } else {
            items.push(
                container(text(grp.title).size(15).font(FONT_BODY).color(c3(p.ink_1)))
                    .padding(Padding {
                        top: if gi == 0 { 0.0 } else { 18.0 },
                        right: 10.0,
                        bottom: 4.0,
                        left: 10.0,
                    })
                    .into(),
            );
        }

        for act in grp.actions {
            let cur = app
                .cfg
                .keybinds
                .get(act.key)
                .map(String::as_str)
                .unwrap_or(act.default_bind);
            let k = act.key.to_string();
            items.push(
                row![
                    row![
                        text(act.label).size(14).font(FONT_BODY).color(c3(p.ink_1)),
                        container(text(act.pad).size(10).font(FONT_MONO).color(c3(p.ink_3)))
                            .padding([2, 6])
                            .style(move |_| tag_style(p, false)),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                    text_input("Unbound", cur)
                        .on_input(move |val| Message::SetKeybind(k.clone(), val))
                        .padding([6, 10])
                        .size(12)
                        .font(FONT_MONO)
                        .width(140)
                        .style(input_style(p)),
                ]
                .padding([6, 10])
                .align_y(Alignment::Center)
                .into(),
            );
        }
    }

    column(items).spacing(2).width(Length::Fill).into()
}

fn build_experimental_subview<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let count = experimental_override_count(app);
    let mut items: Vec<Element<'a, Message>> = vec![
        container(
            row![
                column![
                    text("Untested engine settings")
                        .size(14)
                        .font(FONT_BODY)
                        .color(c3(p.amber)),
                    text(if count == 0 {
                        "Untested on PC. May cause rendering errors.".to_string()
                    } else {
                        format!("{count} experimental overrides active")
                    })
                    .size(12)
                    .font(FONT_BODY)
                    .color(c3(p.ink_2)),
                ]
                .spacing(2)
                .width(Length::Fill),
                button(text("Reset").size(12).font(FONT_BODY))
                    .height(32)
                    .padding([0, 12])
                    .style(btn_ghost_anim(p, app.anim.hover("reset_exp")))
                    .on_press(Message::ResetExperimental),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        )
        .padding([12, 14])
        .width(Length::Fill)
        .style(move |_| container::Style {
            background: Some(c3a(p.amber, 0.09).into()),
            border: Border {
                color: c3a(p.amber, 0.35),
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        })
        .into(),
    ];

    for gname in [
        "Shadows and ray tracing",
        "Lighting and fog",
        "Water and reflections",
        "Textures and distance",
        "World, vehicles and people",
    ] {
        let ovs: Vec<_> = ENGINE_OVERRIDES.iter().filter(|o| o.group == gname).collect();
        if ovs.is_empty() {
            continue;
        }
        items.push(
            container(text(gname).size(15).font(FONT_BODY).color(c3(p.ink_1)))
                .padding(Padding {
                    top: 18.0,
                    right: 10.0,
                    bottom: 4.0,
                    left: 10.0,
                })
                .into(),
        );
        for ov in ovs {
            let cur = app
                .cfg
                .extra_ini
                .get(ov.key)
                .map(String::as_str)
                .unwrap_or("default");
            let idx = ov
                .choices
                .iter()
                .position(|o| o.eq_ignore_ascii_case(cur))
                .unwrap_or(0);
            let prev_opt = idx.checked_sub(1).map(|i| ov.choices[i]);
            let next_opt = if idx + 1 < ov.choices.len() {
                Some(ov.choices[idx + 1])
            } else {
                None
            };
            let next_wrap = ov.choices[(idx + 1) % ov.choices.len()];
            let key = ov.key;
            let picker = container(
                row![
                    button(text("‹").size(16).font(FONT_BODY))
                        .width(32)
                        .height(34)
                        .padding(0)
                        .style(move |_, _| button::Style {
                            background: None,
                            text_color: c3a(p.ink_2, if prev_opt.is_some() { 1.0 } else { 0.25 }),
                            ..Default::default()
                        })
                        .on_press_maybe(prev_opt.map(|v| Message::SetExtraIni(key.into(), v.into()))),
                    button(
                        text(format_choice(ov.key, ov.choices[idx]))
                            .size(13)
                            .font(FONT_BODY)
                            .color(c3(p.ink_1))
                            .align_x(iced::alignment::Horizontal::Center),
                    )
                    .width(Length::Fill)
                    .height(34)
                    .style(|_, _| button::Style {
                        background: None,
                        ..Default::default()
                    })
                    .on_press(Message::SetExtraIni(key.into(), next_wrap.into())),
                    button(text("›").size(16).font(FONT_BODY))
                        .width(32)
                        .height(34)
                        .padding(0)
                        .style(move |_, _| button::Style {
                            background: None,
                            text_color: c3a(p.ink_2, if next_opt.is_some() { 1.0 } else { 0.25 }),
                            ..Default::default()
                        })
                        .on_press_maybe(next_opt.map(|v| Message::SetExtraIni(key.into(), v.into()))),
                ]
                .align_y(Alignment::Center),
            )
            .width(226)
            .height(34)
            .style(move |_| container::Style {
                background: Some(c3(p.bg_surface).into()),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 7.0.into(),
                },
                ..Default::default()
            });

            items.push(
                row![
                    text(ov.label)
                        .size(14)
                        .font(FONT_BODY)
                        .color(c3(p.ink_1))
                        .width(Length::Fill),
                    picker,
                ]
                .padding([6, 10])
                .align_y(Alignment::Center)
                .into(),
            );
        }
    }

    column(items).spacing(2).width(Length::Fill).into()
}

fn build_version_subview<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let installed = app.installed_tag.as_deref().unwrap_or("Not installed");
    column![
        text(format!("Installed v{}", env!("CARGO_PKG_VERSION")))
            .size(22)
            .font(FONT_PIXEL)
            .color(c3(p.ink_1)),
        text(format!("VIctory-MA core: {installed}"))
            .size(13)
            .font(FONT_MONO)
            .color(c3(p.ink_2)),
        row![
            button(text("Check for updates").size(13).font(FONT_BODY))
                .height(36)
                .padding([0, 15])
                .style(btn_seg(p, true))
                .on_press(Message::RefreshReleases),
            button(text("Other versions").size(13).font(FONT_BODY))
                .height(36)
                .padding([0, 15])
                .style(btn_ghost_anim(p, app.anim.hover("open_dl")))
                .on_press(Message::SwitchTab(DeckTab::Downloads)),
        ]
        .spacing(10),
    ]
    .spacing(14)
    .padding([6, 10])
    .width(Length::Fill)
    .into()
}

/// Vodka sticky right `.inspector` (`300px` wide, `gap: 10px`):
/// `#vram-card` above `#row-info` above `.settings-tools` (`Show changed (N)` + `Reset section`).
fn build_inspector<'a>(app: &'a App, p: Palette, filtering: bool) -> Element<'a, Message> {
    let est = estimate(&app.hw, &app.cfg);
    let used_gb = est.vram_used_mb as f32 / 1024.0;
    let budget_gb = est.vram_budget_mb as f32 / 1024.0;
    let fit_col = if est.fit == FitStatus::Overflow {
        p.partner
    } else if est.fit == FitStatus::Tight {
        p.amber
    } else {
        p.green
    };

    // 1. `#vram-card` (`.fit-meter`)
    let vram_card = container(
        column![
            row![
                text("Video memory")
                    .size(14)
                    .font(FONT_BODY_SEMI)
                    .color(c3(p.ink_1)),
                Space::new().width(Length::Fill),
                text(format!("{used_gb:.1}")).size(14).font(FONT_MONO_BOLD).color(c3(fit_col)),
                text(format!(" / {budget_gb:.1} GB"))
                    .size(13)
                    .font(FONT_MONO)
                    .color(c3(p.ink_3)),
            ]
            .align_y(Alignment::Center),
            canvas(VramFitBar {
                palette: p,
                ratio: app.anim.vram_ratio,
                warn_mix: app.anim.warn_mix,
            })
            .width(Length::Fill)
            .height(12),
            row![
                text(format!(
                    "Est. {}-{} FPS",
                    app.anim.shown_low.round() as u32,
                    app.anim.shown_high.round() as u32
                ))
                .size(12)
                .font(FONT_MONO)
                .color(c3(p.ink_2)),
                Space::new().width(Length::Fill),
                text(est.fit.label()).size(11).font(FONT_MONO).color(c3(fit_col)),
            ],
        ]
        .spacing(8),
    )
    .padding(Padding {
        top: 12.0,
        right: 18.0,
        bottom: 14.0,
        left: 18.0,
    })
    .width(Length::Fill)
    .style(move |_| card_style(p));

    // 2. `#row-info`
    let focused_spec = app
        .hovered_setting
        .and_then(|k| VODKA_SETTINGS.iter().find(|s| s.key == k));

    let info_body: Element<'a, Message> = if let Some(spec) = focused_spec {
        let modified = is_modified(app, spec);
        let mut col = column![
            text(spec.label).size(17).font(FONT_BODY_BOLD).color(c3(p.ink_1)),
            text(spec.hint).size(13).font(FONT_BODY).color(c3(p.ink_2)),
        ]
        .spacing(6);

        if let Some(meters) = impact_meters(p, spec.impact) {
            col = col.push(Space::new().height(2));
            col = col.push(meters);
        }
        if spec.restart_only {
            col = col.push(
                text("Applies on next launch")
                    .size(12)
                    .font(FONT_BODY)
                    .color(c3(p.amber)),
            );
        }
        if modified {
            col = col.push(
                button(text("Reset to default").size(12).font(FONT_BODY))
                    .height(32)
                    .padding([0, 12])
                    .style(btn_ghost_anim(p, app.anim.hover("reset_insp")))
                    .on_press(Message::ResetSetting(spec.key)),
            );
        }
        col.into()
    } else if app.settings_section == SettingsSection::Graphics {
        // Exact Vodka `showPreset()`: title + description + `<dl class="costs">` summary!
        column![
            text(app.cfg.preset.label())
                .size(17)
                .font(FONT_BODY_BOLD)
                .color(c3(p.ink_1)),
            text(app.cfg.preset.short_hint())
                .size(13)
                .font(FONT_BODY)
                .color(c3(p.ink_2)),
            Space::new().height(4),
            cost_row(p, "Upscaling mode", &format_choice("upscaler_mode", app.cfg.upscaler_mode.ini_value())),
            cost_row(p, "Texture quality", &format_choice("texture_detail", &app.cfg.texture_detail_drop.to_string())),
            cost_row(p, "Draw distance", &format!("{}%", app.cfg.draw_scale_pct)),
            cost_row(p, "Pedestrian density", &format!("{}%", app.cfg.crowd_density_pct)),
            cost_row(p, "Traffic density", &format!("{}%", app.cfg.traffic_density_pct)),
        ]
        .spacing(4)
        .into()
    } else {
        column![
            text(app.settings_section.pro_label())
                .size(17)
                .font(FONT_BODY_BOLD)
                .color(c3(p.ink_1)),
            text("Hover any setting row to see its description, impact, and reset option.")
                .size(13)
                .font(FONT_BODY)
                .color(c3(p.ink_2)),
        ]
        .spacing(6)
        .into()
    };

    let row_info = container(info_body)
        .padding(Padding {
            top: 15.0,
            right: 18.0,
            bottom: 16.0,
            left: 18.0,
        })
        .width(Length::Fill)
        .style(move |_| card_style(p));

    // 3. `.settings-tools`: `Show changed (N)` + `Reset section`
    let changed_n = total_modified_count(app);
    let mut tools = row![
        button(
            row![
                text("Show changed").size(13).font(FONT_BODY_SEMI),
                text(format!("({changed_n})")).size(13).font(FONT_MONO_BOLD).color(c3(
                    if app.settings_changed_only { p.green_ink } else { p.green }
                )),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .padding([8, 14])
        .style(btn_seg(p, app.settings_changed_only))
        .on_press(Message::ToggleChangedOnly),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    if !filtering && app.settings_subview == SettingsSubview::None {
        tools = tools.push(
            button(text("Reset section").size(13).font(FONT_BODY))
                .padding([8, 12])
                .style(btn_ghost_anim(p, app.anim.hover("reset_sec")))
                .on_press(Message::ResetSettingsSection(app.settings_section)),
        );
    }

    column![vram_card, row_info, tools]
        .spacing(10) // exact Vodka `margin-bottom: 10px`
        .width(300)  // exact Vodka `clamp(252px, 28vw, 340px)` at 1120px!
        .into()
}

fn cost_row<'a>(p: Palette, k: &'static str, v: &str) -> Element<'a, Message> {
    row![
        text(k).size(13).font(FONT_BODY).color(c3(p.ink_3)),
        Space::new().width(Length::Fill),
        text(v.to_string())
            .size(13)
            .font(FONT_BODY_SEMI)
            .color(c3(p.ink_1)),
    ]
    .align_y(Alignment::Center)
    .into()
}

fn impact_meters<'a>(p: Palette, impact: SettingImpact) -> Option<Element<'a, Message>> {
    let entries = [
        ("GPU", impact.gpu),
        ("VRAM", impact.vram),
        ("CPU", impact.cpu),
        ("Latency", impact.latency),
    ];
    if !entries.iter().any(|(_, v)| *v > 0) {
        return None;
    }
    let rows = entries
        .into_iter()
        .filter(|(_, v)| *v > 0)
        .map(|(lbl, level)| {
            let col = if level >= 3 {
                p.partner
            } else if level == 2 {
                p.amber
            } else {
                p.green
            };
            let pips = row((0..3u8).map(|i| {
                let on = i < level;
                container(Space::new().width(14).height(5))
                    .style(move |_| container::Style {
                        background: Some(if on { c3(col) } else { c3a(p.ink_1, 0.10) }.into()),
                        border: Border {
                            radius: 2.0.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                    .into()
            }))
            .spacing(3);
            row![
                text(lbl).size(13).font(FONT_BODY).color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                pips,
            ]
            .align_y(Alignment::Center)
            .into()
        });
    Some(column(rows).spacing(4).into())
}
