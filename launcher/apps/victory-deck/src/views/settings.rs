//! VIctory-MA settings editor: exact-width tab underline, smart controls
//! (segmented pills for 2–4 short options, dropdowns for long lists, smooth
//! switches, snapped sliders, swatches), zero fake FPS/VRAM guesses, and an
//! honest inspector showing each setting's exact config target.

use crate::halftone::{PresetRail, ToggleSwitch};
use crate::smooth_scroll::smooth_scroll;
use crate::theme::{
    FONT_BODY, FONT_BODY_BOLD, FONT_BODY_SEMI, FONT_MONO, FONT_MONO_BOLD, FONT_PIXEL,
    btn_ghost_anim, btn_preset_clear, btn_seg, btn_seg_inner, c3, c3a, c4, card_style,
    input_style, pick_list_style, pick_menu_style, slider_style, tag_style, tag_tinted,
};
use crate::{App, Message, effective_setting_value};
use deck_core::palette::Palette;
use deck_core::settings::{
    ALL_SETTINGS, BINDINGS_PREF_KEYS, ENGINE_OVERRIDES, ENGINE_SETTINGS_KEYS, KEYBIND_GROUPS,
    SettingImpact, SettingKind, SettingSpec, SettingsSection, SettingsSubview,
};
use deck_core::{DeckTab, QualityPreset, ThemeKind, VALID_DENSITY_STEPS, VALID_DRAW_SCALE_STEPS};
use iced::widget::{
    Space, button, canvas, column, container, mouse_area, pick_list, row, rule, slider, stack,
    text, text_input,
};
use iced::{Alignment, Background, Border, Color, Element, Length, Padding};
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChoiceItem {
    value: &'static str,
    label: String,
}

impl fmt::Display for ChoiceItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

fn format_choice(key: &str, opt: &str) -> String {
    match (key, opt) {
        ("upscaler", "default") => "Auto".into(),
        ("upscaler", "off") => "Off".into(),
        ("upscaler", "xess") => "XeSS".into(),
        ("upscaler", v) => v.to_ascii_uppercase(),
        ("upscaler_mode", "ultra performance") => "Ultra Performance".into(),
        ("upscaler_mode", "performance") => "Performance".into(),
        ("upscaler_mode", "balanced") => "Balanced".into(),
        ("upscaler_mode", "quality") => "Quality".into(),
        ("upscaler_mode", "ultra quality") => "Ultra Quality".into(),
        ("upscaler_mode", "native") => "Native (DLAA)".into(),
        ("upscaler_sharpener", "default" | "rcas") => "RCAS".into(),
        ("upscaler_sharpener", v) => v.to_ascii_uppercase(),
        ("frame_generation", "off") => "Off".into(),
        ("frame_generation", v) => v.replace('x', "×"),
        ("frame_generator", "default") => "Auto".into(),
        ("frame_generator", "xess") => "XeSS".into(),
        ("frame_generator", v) => v.to_ascii_uppercase(),
        ("frame_warp_reach", v) => format!("{v}°"),
        ("texture_detail", "0" | "full") => "Full".into(),
        ("texture_detail", "1" | "1 level down") => "-1".into(),
        ("texture_detail", "2" | "2 levels down") => "-2".into(),
        ("texture_sharpness", "default" | "sharp") => "Sharp".into(),
        ("texture_sharpness", "soft") => "Soft".into(),
        ("texture_sharpness", "off") => "Off".into(),
        ("anisotropic_filtering", "default" | "on") => "On".into(),
        ("display_mode", "default" | "borderless") => "Borderless".into(),
        ("display_mode", "windowed") => "Windowed".into(),
        ("resolution", v) => v.replace('x', " × "),
        ("frame_rate", "default") => "Auto".into(),
        ("frame_rate", "unlimited") => "Unlimited".into(),
        ("frame_rate", v) => format!("{v} FPS"),
        ("gamma", "default") => "Auto (2.4)".into(),
        ("gamma", v) => match v.parse::<f32>() {
            Ok(n) => format!("{v} ({:.1})", n * 0.0533 + 1.6),
            Err(_) => v.to_string(),
        },
        ("hdr_peak_brightness", "default") => "Auto (1000 nits)".into(),
        ("hdr_peak_brightness", v) => format!("{v} nits"),
        ("hdr_paper_white", "default") => "Auto (150 nits)".into(),
        ("hdr_paper_white", v) => format!("{v} nits"),
        ("hdr_black_level" | "hdr_brightness", "default") => "Auto (50)".into(),
        ("scaling_mode", "default") => "Auto".into(),
        ("scaling_mode", v) if v.contains('/') => v.to_string(),
        ("sync_interval", "default") => "Auto".into(),
        ("sync_interval", v) => format!("{v}× refresh"),
        ("motion_blur_scale", "default") => "Auto (1×)".into(),
        ("motion_blur_scale", v) => format!("{v}×"),
        ("motion_blur_limit", "default") => "Auto (16 px)".into(),
        ("motion_blur_limit", v) => format!("{v} px"),
        ("first_person_fov", "default") => "Game default".into(),
        ("first_person_fov", v) => format!("{v}°"),
        ("console" | "consolePreset", "series-s") => "Series S".into(),
        ("console" | "consolePreset", "series-x") => "Series X".into(),
        ("console" | "consolePreset", "ps5-pro") => "PS5 Pro".into(),
        ("consolePreset", "default") => "Auto".into(),
        ("rt_parts_off", "default") => "Default".into(),
        ("rt_parts_off", "all on") => "All on".into(),
        ("rt_parts_off", "no shadows") => "No shadows".into(),
        ("rt_parts_off", "no gi") => "No GI".into(),
        ("rt_parts_off", "no gi + shadows") => "No GI + shadows".into(),
        ("rt_parts_off", "no reflections") => "No reflections".into(),
        ("rt_parts_off", "all off") => "All off".into(),
        ("rtNearRadius", "off") => "Off".into(),
        ("rtNearRadius", v) => format!("{v} m"),
        ("fgEdgeGuard", "adaptive") => "Adaptive".into(),
        ("fgEdgeGuard", "standard") => "Standard".into(),
        ("fgEdgeGuard", "off") => "Off".into(),
        ("gpuPacer", "auto") => "Auto".into(),
        ("gpuPacer", "on") => "On".into(),
        ("gpuPacer", "off") => "Off".into(),
        ("prompts", "auto") => "Auto".into(),
        ("prompts", "keys") => "Keys".into(),
        ("prompts", "xbox") => "Xbox".into(),
        ("prompts", "playstation") => "PS".into(),
        ("vehicleAutoCenter", "auto") => "Auto".into(),
        ("vehicleAutoCenter", "on") => "Stock".into(),
        ("sprintMode", "tap") => "Tap A".into(),
        ("sprintMode", "holda") => "Hold A".into(),
        ("sprintMode", "click") => "Click LS".into(),
        ("sprintMode", "hold") => "Hold LS".into(),
        ("dsInput", "native") => "Native".into(),
        ("dsInput", "sdl") => "SDL".into(),
        ("dsTriggerStrength", "strong") => "Strong".into(),
        ("dsTriggerStrength", "medium") => "Med".into(),
        ("dsTriggerStrength", "weak") => "Weak".into(),
        ("left_stick_curve" | "right_stick_curve", "default" | "linear") => "Linear".into(),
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
        ("subrenderWorkers", "0" | "auto") => "Auto".into(),
        ("taa", "default") => "Auto".into(),
        ("rain_fix", "default") => "Default".into(),
        ("perfOverlay", "off") => "Off".into(),
        ("perfOverlay", "small") => "Small".into(),
        ("perfOverlay", "medium") => "Medium".into(),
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

/// Exact config file/mechanism written for each setting key (honest inspector metadata).
fn setting_target_label(key: &str) -> &'static str {
    if matches!(key, "console" | "perfOverlay") {
        "menu_style.ini"
    } else if matches!(
        key,
        "theme"
            | "uiScale"
            | "autoMinimize"
            | "autoRuntimes"
            | "autoCheckUpdates"
            | "useVise"
            | "rememberWindowState"
            | "rpcDiscord"
            | "rpcDiscordAppId"
            | "rpcLocalApi"
            | "rpcShowGpu"
            | "rpcShowButtons"
            | "dataDir"
            | "cacheDir"
            | "bindings"
    ) {
        "deck.json"
    } else if BINDINGS_PREF_KEYS.contains(&key) || key == "keybinds" {
        "bindings.ini"
    } else if ENGINE_SETTINGS_KEYS.contains(&key) {
        "settings.ini"
    } else {
        "launch env"
    }
}

/// Keys shown as crisp segmented pill tracks instead of dropdowns.
fn use_segmented(key: &str, opts: &[&str]) -> bool {
    if opts.len() > 4 {
        return false;
    }
    matches!(
        key,
        "console"
            | "upscaler"
            | "upscaler_sharpener"
            | "frame_generation"
            | "frame_generator"
            | "reflex"
            | "texture_detail"
            | "texture_sharpness"
            | "display_mode"
            | "perfOverlay"
            | "prompts"
            | "vehicleAutoCenter"
            | "sprintMode"
            | "dsInput"
            | "dsTriggerStrength"
            | "left_stick_curve"
            | "right_stick_curve"
            | "rain_fix"
            | "taa"
            | "neural_rendering_scale"
            | "uiScale"
            | "fgEdgeGuard"
            | "gpuPacer"
            | "consolePreset"
    )
}

fn is_modified(app: &App, spec: &SettingSpec) -> bool {
    if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
        return false;
    }
    let cur = effective_setting_value(&app.cfg, spec.key, spec.default_val);
    if spec.kind == SettingKind::Toggle {
        return crate::toggle_is_on(&cur, spec.default_val)
            != crate::toggle_is_on(spec.default_val, spec.default_val);
    }
    !cur.eq_ignore_ascii_case(spec.default_val)
}

fn total_modified_count(app: &App) -> usize {
    ALL_SETTINGS.iter().filter(|s| is_modified(app, s)).count()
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

    // ---- 1. Section tabs with exact-width per-tab active underlines (zero slot misalignment) ----
    let tab_ids = ["stab_0", "stab_1", "stab_2", "stab_3", "stab_4", "stab_5"];
    let tab_row = row(SettingsSection::ALL.into_iter().enumerate().map(|(i, sec)| {
        let active = !filtering && app.settings_section == sec;
        let hover = app.anim.hover(tab_ids[i]);
        let id = tab_ids[i];
        let label_col = if active {
            p.ink_1
        } else {
            crate::anim::lerp_rgb(p.ink_3, p.ink_1, hover)
        };
        let underline = container(Space::new().width(Length::Fill).height(2.0)).style(move |_| {
            container::Style {
                background: if active {
                    Some(c3(p.green).into())
                } else if hover > 0.05 {
                    Some(c3a(p.ink_1, 0.22 * hover).into())
                } else {
                    None
                },
                border: Border {
                    radius: 1.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        });
        mouse_area(
            button(
                column![
                    container(text(sec.pro_label()).size(14.5).font(FONT_BODY_SEMI).color(c3(label_col)))
                        .padding(Padding {
                            top: 10.0,
                            right: 12.0,
                            bottom: 9.0,
                            left: 12.0,
                        }),
                    underline,
                ]
                .width(Length::Shrink)
                .spacing(0),
            )
            .padding(0)
            .style(|_, _| button::Style {
                background: None,
                ..Default::default()
            })
            .on_press(Message::SetSettingsSection(sec)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(6)
    .align_y(Alignment::End);

    let search = text_input("Find a setting...", &app.settings_search)
        .on_input(Message::SettingsSearchChanged)
        .padding([7, 11])
        .size(12.5)
        .font(FONT_BODY)
        .width(204)
        .style(move |_, status| {
            let focused = matches!(status, text_input::Status::Focused { .. });
            text_input::Style {
                background: Background::Color(c3(p.bg_surface)),
                border: Border {
                    color: if focused {
                        c3a(p.green, 0.58)
                    } else {
                        c4(p.line_subtle)
                    },
                    width: 1.0,
                    radius: 8.0.into(),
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
            mouse_area(
                button(text("×").size(13).font(FONT_MONO).color(c3(p.ink_2)))
                    .padding([5, 8])
                    .style(btn_ghost_anim(p, app.anim.hover("clear_search")))
                    .on_press(Message::SettingsSearchChanged(String::new())),
            )
            .on_enter(Message::Hover("clear_search", true))
            .on_exit(Message::Hover("clear_search", false)),
        );
    }

    let tabs_bar = column![
        row![tab_row, Space::new().width(Length::Fill), search_wrap]
            .padding(Padding {
                top: 0.0,
                right: 2.0,
                bottom: 0.0,
                left: 0.0,
            })
            .align_y(Alignment::Center),
        rule::horizontal(1),
    ]
    .spacing(0);

    // ---- 2. Scrolled content with clean right gutter (no scrollbar overlap) ----
    let mut scroll_inner: Vec<Element<'_, Message>> = Vec::new();

    if !filtering && app.settings_subview != SettingsSubview::None {
        scroll_inner.push(breadcrumb(app, p, app.settings_subview));
    }

    if !filtering
        && app.settings_subview == SettingsSubview::None
        && app.settings_section == SettingsSection::Graphics
    {
        scroll_inner.push(graphics_top(app, p));
    }

    let main_rows = build_content(app, p, filtering);
    let inspector = build_inspector(app, p, filtering);

    scroll_inner.push(
        row![main_rows, inspector]
            .spacing(28)
            .width(Length::Fill)
            .align_y(Alignment::Start)
            .into(),
    );

    let mut hasher = DefaultHasher::new();
    app.settings_search.trim().to_ascii_lowercase().hash(&mut hasher);
    app.settings_changed_only.hash(&mut hasher);
    let search_hash = hasher.finish();
    let reset_key = search_hash
        ^ ((app.settings_section as u64) << 8)
        ^ (app.settings_subview as u64);

    let scroller = smooth_scroll(
        container(column(scroll_inner).spacing(14).width(Length::Fill)).padding(Padding {
            top: 14.0,
            right: 16.0,
            bottom: 24.0,
            left: 2.0,
        }),
        p,
        reset_key,
    )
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
                .size(13.5)
                .font(FONT_BODY_SEMI)
                .color(c3(p.ink_2)),
        )
        .padding([4, 8])
        .style(move |_, status| {
            let h = matches!(status, button::Status::Hovered | button::Status::Pressed);
            button::Style {
                background: Some(c3a(p.ink_1, if h { 0.07 } else { 0.0 }).into()),
                border: Border {
                    radius: 7.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        })
        .on_press(Message::SetSettingsSubview(SettingsSubview::None)),
        text(sub.label())
            .size(21)
            .font(FONT_PIXEL)
            .color(c3(p.ink_1)),
        Space::new().width(Length::Fill),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

/// Graphics header: 4 clickable presets + compact CUSTOM badge when customized (never a fake button).
fn graphics_top<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let is_custom = app.cfg.preset == QualityPreset::Custom;

    let mut hdr = row![
        column![
            row![
                text("Quality preset")
                    .size(18)
                    .font(FONT_BODY_BOLD)
                    .color(c3(p.ink_1)),
                if is_custom {
                    Element::from(
                        container(
                            text("CUSTOM")
                                .size(9.5)
                                .font(FONT_MONO_BOLD)
                                .color(c3(p.green_soft)),
                        )
                        .padding([2, 8])
                        .style(move |_| tag_tinted(p.green, 0.14, 0.42)),
                    )
                } else {
                    Space::new().into()
                },
            ]
            .spacing(10)
            .align_y(Alignment::Center),
            text("Sets profile, resolution, upscaling mode, frame generation, textures, draw distance, and crowd/traffic density.")
                .size(12)
                .font(FONT_BODY)
                .color(c3(p.ink_3)),
        ]
        .spacing(2),
        Space::new().width(Length::Fill),
    ]
    .spacing(16)
    .align_y(Alignment::Center);

    if app.preset_undo.is_some() {
        hdr = hdr.push(
            mouse_area(
                button(text("Undo preset").size(12).font(FONT_BODY_SEMI))
                    .padding([6, 12])
                    .style(btn_ghost_anim(p, app.anim.hover("undo_preset")))
                    .on_press(Message::UndoPreset),
            )
            .on_enter(Message::Hover("undo_preset", true))
            .on_exit(Message::Hover("undo_preset", false)),
        );
    }

    let pids = ["sp_fast", "sp_good", "sp_pretty", "sp_max"];
    let preset_btns = row(QualityPreset::ALL.into_iter().enumerate().map(|(i, pr)| {
        let active = app.cfg.preset == pr;
        let hover = app.anim.hover(pids[i]);
        let id = pids[i];
        mouse_area(
            button(
                container(
                    column![
                        text(pr.label())
                            .size(14.5)
                            .font(FONT_PIXEL)
                            .color(c3(if active {
                                p.green
                            } else {
                                crate::anim::lerp_rgb(p.ink_2, p.ink_1, hover)
                            })),
                        text(pr.short_hint())
                            .size(10)
                            .font(FONT_MONO)
                            .color(c3(if active {
                                p.green_soft
                            } else {
                                crate::anim::lerp_rgb(p.ink_3, p.ink_2, hover)
                            })),
                    ]
                    .width(Length::Fill)
                    .align_x(Alignment::Center)
                    .spacing(2),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .height(48)
            .padding([0, 6])
            .style(btn_preset_clear(p, active, hover))
            .on_press(Message::SelectPreset(pr)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(6)
    .padding(5)
    .width(Length::Fill)
    .align_y(Alignment::Center);

    let preset_strip = container(stack![
        canvas(PresetRail {
            palette: p,
            pos: app.anim.preset_pos,
            visible: !is_custom,
        })
        .width(Length::Fill)
        .height(58),
        preset_btns,
    ])
    .height(58)
    .width(Length::Fill)
    .style(move |_| container::Style {
        background: Some(c3(p.bg_surface).into()),
        border: Border {
            color: c4(p.line_subtle),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    });

    column![hdr, preset_strip]
        .spacing(10)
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
        !effective_setting_value(&app.cfg, "perfOverlay", "off").eq_ignore_ascii_case("off");

    let mut sections_ui: Vec<Element<'a, Message>> = Vec::new();

    let matching: Vec<&'static SettingSpec> = ALL_SETTINGS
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
                .size(13.5)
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
                ""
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
                    18.0
                };
                sections_ui.push(
                    container(
                        text(group_name)
                            .size(11.5)
                            .font(FONT_MONO_BOLD)
                            .color(c3(p.ink_3)),
                    )
                    .padding(Padding {
                        top: top_pad,
                        right: 10.0,
                        bottom: 4.0,
                        left: 10.0,
                    })
                    .into(),
                );
                if !filtering
                    && app.settings_section == SettingsSection::Launcher
                    && group_name == "Folders"
                {
                    sections_ui.push(detected_game_folder_row(app, p));
                }
            }
            for spec in specs {
                sections_ui.push(setting_row(app, p, spec));
            }
        }
    }

    column(sections_ui).spacing(2).width(Length::Fill).into()
}

fn detected_game_folder_row<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let found = app.cfg.has_valid_game_dir();
    let display_path = app
        .cfg
        .game_dir
        .as_ref()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Put victory.exe beside game_scarlett_master.exe".into());

    container(
        row![
            column![
                text("Game folder (auto-detected)")
                    .size(14.5)
                    .font(FONT_BODY)
                    .color(c3(p.ink_1)),
                text(display_path)
                    .size(11)
                    .font(FONT_MONO)
                    .color(if found {
                        c3(p.ink_3)
                    } else {
                        c3(p.partner_soft)
                    }),
            ]
            .spacing(2)
            .width(Length::Fill),
            container(
                text(if found { "DETECTED" } else { "MISSING" })
                    .size(9.5)
                    .font(FONT_MONO_BOLD)
                    .color(if found {
                        c3(p.green_soft)
                    } else {
                        c3(p.partner_soft)
                    }),
            )
            .padding([3, 8])
            .style(move |_| tag_style(p, !found)),
        ]
        .spacing(12)
        .align_y(Alignment::Center),
    )
    .padding([7, 10])
    .width(Length::Fill)
    .into()
}

fn setting_row<'a>(app: &'a App, p: Palette, spec: &'static SettingSpec) -> Element<'a, Message> {
    let cur = effective_setting_value(&app.cfg, spec.key, spec.default_val);
    let modified = is_modified(app, spec);
    let focused = app.hovered_setting == Some(spec.key);

    let mut label_row = row![
        text(spec.label)
            .size(14.5)
            .font(FONT_BODY)
            .color(c3(p.ink_1)),
    ]
    .spacing(7)
    .align_y(Alignment::Center);

    if modified {
        label_row = label_row.push(
            container(Space::new().width(5).height(5)).style(move |_| container::Style {
                background: Some(c3(p.green).into()),
                border: Border {
                    radius: 2.5.into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
    }

    let tag_text: Option<String> = if spec.key == "experimental" {
        Some(format!("{} keys", ENGINE_OVERRIDES.len()))
    } else {
        spec.tag.map(str::to_string)
    };
    if let Some(tag) = tag_text {
        label_row = label_row.push(
            container(
                text(tag)
                    .size(9.5)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.ink_2)),
            )
            .padding([2, 6])
            .style(move |_| container::Style {
                background: Some(c3(p.bg_elevated).into()),
                border: Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 5.0.into(),
                },
                ..Default::default()
            }),
        );
    }

    let control = build_control(app, p, spec, cur);

    let row_box = container(
        row![container(label_row).width(Length::Fill), control]
            .spacing(16)
            .align_y(Alignment::Center),
    )
    .padding([6, 10])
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
        .on_exit(Message::FocusSetting(None))
        .into()
}

fn build_control<'a>(
    app: &'a App,
    p: Palette,
    spec: &'static SettingSpec,
    cur: String,
) -> Element<'a, Message> {
    if spec.key == "theme" {
        let options = [
            (ThemeKind::DotMatrixDark, "dark", "Dark"),
            (ThemeKind::MaLightMist, "light", "Light"),
            (ThemeKind::PhosphorAmber, "amber", "Amber"),
        ];
        return row(options.into_iter().map(|(kind, val, name)| {
            let tp = Palette::for_theme(kind);
            let active = app.cfg.theme == kind;
            button(
                row![
                    container(Space::new().width(10).height(16)).style(move |_| {
                        container::Style {
                            background: Some(c3(tp.bg_canvas).into()),
                            border: Border {
                                color: c4(p.line_subtle),
                                width: 0.5,
                                radius: iced::border::Radius {
                                    top_left: 3.0,
                                    bottom_left: 3.0,
                                    top_right: 0.0,
                                    bottom_right: 0.0,
                                },
                            },
                            ..Default::default()
                        }
                    }),
                    container(Space::new().width(8).height(16)).style(move |_| {
                        let accent = if kind == ThemeKind::PhosphorAmber {
                            tp.partner
                        } else {
                            tp.green
                        };
                        container::Style {
                            background: Some(c3(accent).into()),
                            border: Border {
                                radius: iced::border::Radius {
                                    top_left: 0.0,
                                    bottom_left: 0.0,
                                    top_right: 3.0,
                                    bottom_right: 3.0,
                                },
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    }),
                    Space::new().width(6),
                    text(name)
                        .size(12)
                        .font(FONT_BODY_SEMI)
                        .color(c3(if active { p.ink_1 } else { p.ink_2 })),
                ]
                .align_y(Alignment::Center),
            )
            .padding([6, 10])
            .style(move |_, status| {
                let h = matches!(status, button::Status::Hovered | button::Status::Pressed);
                button::Style {
                    background: Some(c3(if active {
                        p.bg_elevated
                    } else if h {
                        p.bg_surface
                    } else {
                        p.bg_canvas
                    })
                    .into()),
                    border: Border {
                        color: if active {
                            c3(p.green)
                        } else {
                            c4(p.line_default)
                        },
                        width: if active { 1.5 } else { 1.0 },
                        radius: 8.0.into(),
                    },
                    ..Default::default()
                }
            })
            .on_press(Message::SetExtraIni(spec.key.into(), val.into()))
            .into()
        }))
        .spacing(6)
        .into();
    }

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
                        color: if active {
                            c3(p.ink_1)
                        } else {
                            Color::TRANSPARENT
                        },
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

    // Exact-step sliders matching `victory-game::settings::SETTINGS`.
    if let Some(el) = build_slider_control(p, spec, &cur) {
        return el;
    }

    match spec.kind {
        SettingKind::Choice(opts) if use_segmented(spec.key, opts) => {
            let segs = row(opts.iter().map(|&opt| {
                let active = cur.eq_ignore_ascii_case(opt);
                button(
                    text(format_choice(spec.key, opt))
                        .size(12.5)
                        .font(FONT_BODY_SEMI),
                )
                .padding([6, 12])
                .style(btn_seg_inner(p, active))
                .on_press(Message::SetExtraIni(spec.key.into(), opt.into()))
                .into()
            }))
            .spacing(2)
            .align_y(Alignment::Center);

            container(segs)
                .padding(3)
                .style(move |_| container::Style {
                    background: Some(c3(p.bg_surface).into()),
                    border: Border {
                        color: c4(p.line_subtle),
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    ..Default::default()
                })
                .into()
        }
        SettingKind::Choice(opts) => {
            let items: Vec<ChoiceItem> = opts
                .iter()
                .map(|&opt| ChoiceItem {
                    value: opt,
                    label: format_choice(spec.key, opt),
                })
                .collect();
            let selected = items
                .iter()
                .find(|it| it.value.eq_ignore_ascii_case(&cur))
                .cloned()
                .or_else(|| items.first().cloned());
            let key = spec.key;
            pick_list(items, selected, move |item| {
                Message::SetExtraIni(key.into(), item.value.into())
            })
            .width(220)
            .padding([7, 12])
            .text_size(13.0)
            .font(FONT_BODY_SEMI)
            .style(pick_list_style(p))
            .menu_style(pick_menu_style(p))
            .into()
        }
        SettingKind::Toggle => {
            let is_on = crate::toggle_is_on(&cur, spec.default_val);
            let t = app.anim.toggle_val(spec.key, is_on);
            let hovered = if app.hovered_setting == Some(spec.key) {
                1.0
            } else {
                0.0
            };
            button(
                canvas(ToggleSwitch {
                    palette: p,
                    t,
                    hover: hovered,
                })
                .width(44)
                .height(24),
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
        SettingKind::Subview(sub) => {
            let summary = match sub {
                SettingsSubview::Keybinds => {
                    let bound = app
                        .cfg
                        .keybinds
                        .values()
                        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"))
                        .count();
                    format!("{bound} custom")
                }
                SettingsSubview::Experimental => {
                    let n = experimental_override_count(app);
                    if n == 0 {
                        "Default".into()
                    } else {
                        format!("{n} active")
                    }
                }
                SettingsSubview::Version => app
                    .embedded_build
                    .as_deref()
                    .or(app.installed_tag.as_deref())
                    .unwrap_or("Local build")
                    .to_string(),
                SettingsSubview::None => String::new(),
            };
            button(
                row![
                    text(summary).size(12.5).font(FONT_BODY_SEMI).color(c3(p.ink_2)),
                    text("›").size(15).font(FONT_BODY).color(c3(p.ink_3)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .padding([7, 13])
            .style(move |_, status| {
                let h = matches!(status, button::Status::Hovered | button::Status::Pressed);
                button::Style {
                    background: Some(c3a(p.ink_1, if h { 0.09 } else { 0.045 }).into()),
                    border: Border {
                        color: c4(if h { p.line_default } else { p.line_subtle }),
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    ..Default::default()
                }
            })
            .on_press(Message::SetSettingsSubview(sub))
            .into()
        }
        SettingKind::Action => mouse_area(
            button(
                text(if app.nv_fix_busy {
                    "Applying..."
                } else {
                    "Apply NV Profile"
                })
                .size(12.5)
                .font(FONT_BODY_SEMI),
            )
            .padding([7, 14])
            .style(btn_ghost_anim(p, app.anim.hover("nv_prof")))
            .on_press_maybe(if app.nv_fix_busy {
                None
            } else {
                Some(Message::FixNvidiaHeap)
            }),
        )
        .on_enter(Message::Hover("nv_prof", true))
        .on_exit(Message::Hover("nv_prof", false))
        .into(),
        SettingKind::Path => {
            let is_dir = matches!(spec.key, "dataDir" | "cacheDir" | "shaderReplace");
            let browse_id: &'static str = match spec.key {
                "dataDir" => "browse_data",
                "cacheDir" => "browse_cache",
                "bindings" => "browse_bindings",
                "mfgUnlocker" => "browse_mfg",
                "shaderReplace" => "browse_shader",
                _ => "browse_path",
            };
            row![
                text_input("Default", &cur)
                    .on_input(|val| Message::SetExtraIni(spec.key.into(), val))
                    .padding([6, 10])
                    .size(11.5)
                    .font(FONT_MONO)
                    .width(196)
                    .style(input_style(p)),
                mouse_area(
                    button(text("Browse").size(12).font(FONT_BODY_SEMI))
                        .padding([6, 11])
                        .style(btn_ghost_anim(p, app.anim.hover(browse_id)))
                        .on_press(Message::PickSettingPath(spec.key, is_dir)),
                )
                .on_enter(Message::Hover(browse_id, true))
                .on_exit(Message::Hover(browse_id, false)),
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
        .padding([6, 10])
        .size(12)
        .font(FONT_MONO)
        .width(220)
        .style(input_style(p))
        .into(),
    }
}

fn build_slider_control<'a>(
    p: Palette,
    spec: &'static SettingSpec,
    cur: &str,
) -> Option<Element<'a, Message>> {
    let key = spec.key;
    match key {
        "draw_scale" => {
            let pct = cur.trim().trim_end_matches('%').parse::<u8>().unwrap_or(80);
            let idx = VALID_DRAW_SCALE_STEPS
                .iter()
                .position(|&s| s == pct)
                .unwrap_or(6) as u8;
            let sl = slider(0..=(VALID_DRAW_SCALE_STEPS.len() as u8 - 1), idx, move |i| {
                let val = VALID_DRAW_SCALE_STEPS[i as usize];
                Message::SetExtraIni(key.into(), format!("{val}%"))
            })
            .step(1u8)
            .width(156)
            .style(slider_style(p));
            Some(slider_row(p, sl.into(), format!("{pct}%")))
        }
        "crowd_density" | "traffic_density" => {
            let pct = cur.trim().trim_end_matches('%').parse::<u8>().unwrap_or(75);
            let idx = VALID_DENSITY_STEPS
                .iter()
                .position(|&s| s == pct)
                .unwrap_or(6) as u8;
            let sl = slider(0..=(VALID_DENSITY_STEPS.len() as u8 - 1), idx, move |i| {
                let val = VALID_DENSITY_STEPS[i as usize];
                Message::SetExtraIni(key.into(), format!("{val}%"))
            })
            .step(1u8)
            .width(156)
            .style(slider_style(p));
            Some(slider_row(p, sl.into(), format!("{pct}%")))
        }
        "upscaler_sharpening" => {
            let val = if cur.eq_ignore_ascii_case("off") {
                0.0
            } else {
                cur.trim().parse::<f32>().unwrap_or(0.2).clamp(0.0, 1.0)
            };
            let readout = if val < 0.05 {
                "Off".to_string()
            } else if val >= 0.95 {
                "1.0".to_string()
            } else {
                format!("{val:.1}")
            };
            let sl = slider(0.0..=1.0, val, move |v| {
                let rounded = (v * 10.0).round() / 10.0;
                let s = if rounded <= 0.0 {
                    "off".to_string()
                } else if rounded >= 1.0 {
                    "1".to_string()
                } else {
                    format!("{rounded:.1}")
                };
                Message::SetExtraIni(key.into(), s)
            })
            .step(0.1_f32)
            .width(156)
            .style(slider_style(p));
            Some(slider_row(p, sl.into(), readout))
        }
        "gamma" => {
            let is_default = cur.eq_ignore_ascii_case("default");
            let val = if is_default {
                15u8
            } else {
                cur.trim().parse::<u8>().unwrap_or(15).min(30)
            };
            let readout = if is_default {
                "Auto".to_string()
            } else {
                format!("{:.1}", f32::from(val) * 0.0533 + 1.6)
            };
            let sl = slider(0u8..=30u8, val, move |v| {
                Message::SetExtraIni(key.into(), v.to_string())
            })
            .step(1u8)
            .width(156)
            .style(slider_style(p));
            Some(slider_row(p, sl.into(), readout))
        }
        "hdr_brightness" | "hdr_black_level" => {
            let is_default = cur.eq_ignore_ascii_case("default");
            let val = if is_default {
                50u8
            } else {
                cur.trim().parse::<u8>().unwrap_or(50).min(100)
            };
            let readout = if is_default {
                "Auto".to_string()
            } else {
                format!("{val}")
            };
            let sl = slider(0u8..=100u8, val, move |v| {
                Message::SetExtraIni(key.into(), v.to_string())
            })
            .step(5u8)
            .width(156)
            .style(slider_style(p));
            Some(slider_row(p, sl.into(), readout))
        }
        "first_person_fov" => {
            let is_default = cur.eq_ignore_ascii_case("default");
            let val = if is_default {
                78u8
            } else {
                cur.trim().parse::<u8>().unwrap_or(78).clamp(70, 120)
            };
            let readout = if is_default {
                "Auto".to_string()
            } else {
                format!("{val}°")
            };
            let sl = slider(70u8..=120u8, val, move |v| {
                Message::SetExtraIni(key.into(), v.to_string())
            })
            .step(1u8)
            .width(156)
            .style(slider_style(p));
            Some(slider_row(p, sl.into(), readout))
        }
        _ => None,
    }
}

fn slider_row<'a>(p: Palette, sl: Element<'a, Message>, readout: String) -> Element<'a, Message> {
    row![
        sl,
        container(
            text(readout)
                .size(12)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_1)),
        )
        .width(56)
        .padding([4, 6])
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .style(move |_| container::Style {
            background: Some(c3(p.bg_surface).into()),
            border: Border {
                color: c4(p.line_subtle),
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        }),
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .into()
}

fn build_keybinds_subview<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let mut items: Vec<Element<'a, Message>> = vec![
        row![
            Space::new().width(Length::Fill),
            mouse_area(
                button(text("Reset all keys").size(12).font(FONT_BODY_SEMI))
                    .padding([7, 13])
                    .style(btn_ghost_anim(p, app.anim.hover("reset_kb")))
                    .on_press(Message::ResetKeybinds),
            )
            .on_enter(Message::Hover("reset_kb", true))
            .on_exit(Message::Hover("reset_kb", false)),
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
                            .size(14.5)
                            .font(FONT_BODY_SEMI)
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
                container(
                    text(grp.title)
                        .size(11.5)
                        .font(FONT_MONO_BOLD)
                        .color(c3(p.ink_3)),
                )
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
            let raw = app
                .cfg
                .keybinds
                .get(act.key)
                .map(String::as_str)
                .unwrap_or(act.default_bind);
            let cur = if raw.eq_ignore_ascii_case("none") {
                ""
            } else {
                raw
            };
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
                        .font(FONT_BODY_BOLD)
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
                mouse_area(
                    button(text("Reset all").size(12).font(FONT_BODY_SEMI))
                        .padding([7, 13])
                        .style(btn_ghost_anim(p, app.anim.hover("reset_exp")))
                        .on_press(Message::ResetExperimental),
                )
                .on_enter(Message::Hover("reset_exp", true))
                .on_exit(Message::Hover("reset_exp", false)),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        )
        .padding([12, 14])
        .width(Length::Fill)
        .style(move |_| container::Style {
            background: Some(c3a(p.amber, 0.08).into()),
            border: Border {
                color: c3a(p.amber, 0.34),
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
            container(
                text(gname)
                    .size(11.5)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.ink_3)),
            )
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
            let modified = !cur.eq_ignore_ascii_case("default");
            let focused = app.hovered_setting == Some(ov.key);
            let choice_items: Vec<ChoiceItem> = ov
                .choices
                .iter()
                .map(|&opt| ChoiceItem {
                    value: opt,
                    label: format_choice(ov.key, opt),
                })
                .collect();
            let selected = choice_items
                .iter()
                .find(|it| it.value.eq_ignore_ascii_case(cur))
                .cloned()
                .or_else(|| choice_items.first().cloned());
            let key = ov.key;

            let mut lbl = row![text(ov.label).size(14).font(FONT_BODY).color(c3(p.ink_1))]
                .spacing(7)
                .align_y(Alignment::Center)
                .width(Length::Fill);
            if modified {
                lbl = lbl.push(
                    container(Space::new().width(5).height(5)).style(move |_| container::Style {
                        background: Some(c3(p.amber).into()),
                        border: Border {
                            radius: 2.5.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                );
            }

            let ov_row = container(
                row![
                    lbl,
                    pick_list(choice_items, selected, move |item| {
                        Message::SetExtraIni(key.into(), item.value.into())
                    })
                    .width(180)
                    .padding([6, 11])
                    .text_size(12.5)
                    .font(FONT_BODY_SEMI)
                    .style(pick_list_style(p))
                    .menu_style(pick_menu_style(p)),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
            )
            .padding([6, 10])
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

            items.push(
                mouse_area(ov_row)
                    .on_enter(Message::FocusSetting(Some(ov.key)))
                    .on_exit(Message::FocusSetting(None))
                    .into(),
            );
        }
    }

    column(items).spacing(2).width(Length::Fill).into()
}

fn build_version_subview<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let running_build = app
        .embedded_build
        .as_deref()
        .or(app.installed_tag.as_deref())
        .unwrap_or("Unknown build");

    let mut actions = row![
        button(text("Check for updates").size(13).font(FONT_BODY_SEMI))
            .padding([9, 16])
            .style(btn_seg(p, true))
            .on_press(Message::RefreshReleases),
        mouse_area(
            button(text("Open Updates tab").size(13).font(FONT_BODY_SEMI))
                .padding([9, 16])
                .style(btn_ghost_anim(p, app.anim.hover("open_dl")))
                .on_press(Message::SwitchTab(DeckTab::Downloads)),
        )
        .on_enter(Message::Hover("open_dl", true))
        .on_exit(Message::Hover("open_dl", false)),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    if let Some(ref tag) = app.pending_restart_tag {
        actions = actions.push(
            button(text(format!("Restart to apply {tag}")).size(13).font(FONT_BODY_SEMI))
                .padding([9, 16])
                .style(btn_seg(p, false))
                .on_press(Message::RestartApp),
        );
    }

    let mut col = column![
        text(format!("Running {running_build}"))
            .size(22)
            .font(FONT_PIXEL)
            .color(c3(p.ink_1)),
        text(if let Some(ref tag) = app.pending_restart_tag {
            format!("Staged update ready: {tag}")
        } else if let Some(ref rel) = app.available_update {
            format!("Newer release available: {}", rel.tag)
        } else {
            "Check GitHub Releases for newer builds or install an older release.".into()
        })
        .size(13)
        .font(FONT_MONO)
        .color(c3(p.ink_2)),
        actions,
    ]
    .spacing(14)
    .padding([6, 10])
    .width(Length::Fill);

    if let Some(ref msg) = app.dl_message {
        col = col.push(text(msg).size(12).font(FONT_MONO).color(c3(p.ink_3)));
    }

    col.into()
}

/// Sticky right inspector (`292px`): honest metadata & active setup (zero guessed FPS/VRAM).
fn build_inspector<'a>(app: &'a App, p: Palette, filtering: bool) -> Element<'a, Message> {
    let focused_spec = app
        .hovered_setting
        .and_then(|k| ALL_SETTINGS.iter().find(|s| s.key == k));
    let focused_override = if focused_spec.is_none() {
        app.hovered_setting
            .and_then(|k| ENGINE_OVERRIDES.iter().find(|ov| ov.key == k))
    } else {
        None
    };

    let info_body: Element<'a, Message> = if let Some(spec) = focused_spec {
        let modified = is_modified(app, spec);
        let target = setting_target_label(spec.key);
        let mut col = column![
            row![
                text(target)
                    .size(9.5)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.green_soft)),
                Space::new().width(Length::Fill),
                if spec.restart_only {
                    Element::from(
                        container(
                            text("NEXT LAUNCH")
                                .size(9)
                                .font(FONT_MONO_BOLD)
                                .color(c3(p.amber)),
                        )
                        .padding([2, 6])
                        .style(move |_| tag_tinted(p.amber, 0.12, 0.36)),
                    )
                } else {
                    Element::from(
                        container(
                            text("LIVE")
                                .size(9)
                                .font(FONT_MONO_BOLD)
                                .color(c3(p.ink_3)),
                        )
                        .padding([2, 6])
                        .style(move |_| tag_tinted(p.ink_3, 0.08, 0.22)),
                    )
                },
            ]
            .align_y(Alignment::Center),
            text(spec.label)
                .size(16)
                .font(FONT_BODY_BOLD)
                .color(c3(p.ink_1)),
            text(spec.hint).size(12.5).font(FONT_BODY).color(c3(p.ink_2)),
        ]
        .spacing(7);

        if let Some(meters) = impact_meters(p, spec.impact) {
            col = col.push(Space::new().height(2));
            col = col.push(meters);
        }
        if modified {
            col = col.push(Space::new().height(2));
            col = col.push(
                mouse_area(
                    button(text("Reset to default").size(12).font(FONT_BODY_SEMI))
                        .padding([6, 12])
                        .style(btn_ghost_anim(p, app.anim.hover("reset_insp")))
                        .on_press(Message::ResetSetting(spec.key)),
                )
                .on_enter(Message::Hover("reset_insp", true))
                .on_exit(Message::Hover("reset_insp", false)),
            );
        }
        col.into()
    } else if let Some(ov) = focused_override {
        let cur = app
            .cfg
            .extra_ini
            .get(ov.key)
            .map(String::as_str)
            .unwrap_or("default");
        let modified = !cur.eq_ignore_ascii_case("default");
        let mut col = column![
            text("settings.ini")
                .size(9.5)
                .font(FONT_MONO_BOLD)
                .color(c3(p.amber)),
            text(ov.label)
                .size(16)
                .font(FONT_BODY_BOLD)
                .color(c3(p.ink_1)),
            text(ov.key)
                .size(11.5)
                .font(FONT_MONO)
                .color(c3(p.ink_3)),
            cost_row(p, "Group", ov.group),
            text("Untested console engine override. Leave on Auto unless testing rendering behaviour.")
                .size(12)
                .font(FONT_BODY)
                .color(c3(p.amber)),
        ]
        .spacing(6);
        if modified {
            col = col.push(
                mouse_area(
                    button(text("Reset to default").size(12).font(FONT_BODY_SEMI))
                        .padding([6, 12])
                        .style(btn_ghost_anim(p, app.anim.hover("reset_insp")))
                        .on_press(Message::ResetSetting(ov.key)),
                )
                .on_enter(Message::Hover("reset_insp", true))
                .on_exit(Message::Hover("reset_insp", false)),
            );
        }
        col.into()
    } else {
        column![
            text("ACTIVE SETUP")
                .size(9.5)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_3)),
            text(app.cfg.preset.label())
                .size(16)
                .font(FONT_BODY_BOLD)
                .color(c3(p.ink_1)),
            cost_row(p, "Profile", app.cfg.console.label()),
            cost_row(p, "Resolution", &app.cfg.resolution_label()),
            cost_row(p, "Upscaler", app.cfg.upscaler.label()),
            cost_row(
                p,
                "Mode",
                &format_choice("upscaler_mode", app.cfg.upscaler_mode.ini_value())
            ),
            cost_row(
                p,
                "Frame gen",
                if app.cfg.frame_gen_mult <= 1 {
                    "Off"
                } else {
                    match app.cfg.frame_gen_mult {
                        2 => "2×",
                        3 => "3×",
                        _ => "4×",
                    }
                }
            ),
            cost_row(p, "Draw distance", &format!("{}%", app.cfg.draw_scale_pct)),
            cost_row(p, "Pedestrians", &format!("{}%", app.cfg.crowd_density_pct)),
            cost_row(p, "Traffic", &format!("{}%", app.cfg.traffic_density_pct)),
        ]
        .spacing(3)
        .into()
    };

    let hw_card = container(
        column![
            text("HARDWARE")
                .size(9.5)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_3)),
            text(app.hw.gpu_name.as_str())
                .size(12.5)
                .font(FONT_BODY_SEMI)
                .color(c3(p.ink_1)),
            text(format!(
                "{:.1} GB VRAM · {:.0} GB RAM",
                app.hw.vram_gb(),
                app.hw.ram_mb as f32 / 1024.0
            ))
            .size(11)
            .font(FONT_MONO)
            .color(c3(p.ink_3)),
        ]
        .spacing(3),
    )
    .padding([10, 14])
    .width(Length::Fill)
    .style(move |_| card_style(p));

    let row_info = container(info_body)
        .padding([12, 14])
        .width(Length::Fill)
        .style(move |_| card_style(p));

    let changed_n = total_modified_count(app);
    let tools = column![
        row![
            button(
                row![
                    text("Show changed").size(12.5).font(FONT_BODY_SEMI),
                    text(format!("({changed_n})"))
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(c3(if app.settings_changed_only {
                            p.green_ink
                        } else {
                            p.green
                        })),
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            )
            .padding([6, 12])
            .style(btn_seg(p, app.settings_changed_only))
            .on_press(Message::ToggleChangedOnly),
            if !filtering && app.settings_subview == SettingsSubview::None {
                Element::from(
                    mouse_area(
                        button(text("Reset section").size(12.5).font(FONT_BODY_SEMI))
                            .padding([6, 11])
                            .style(btn_ghost_anim(p, app.anim.hover("reset_sec")))
                            .on_press(Message::ResetSettingsSection(app.settings_section)),
                    )
                    .on_enter(Message::Hover("reset_sec", true))
                    .on_exit(Message::Hover("reset_sec", false)),
                )
            } else {
                Space::new().into()
            },
        ]
        .spacing(6)
        .align_y(Alignment::Center),
        mouse_area(
            button(
                container(text("Open config folder").size(11.5).font(FONT_MONO))
                    .width(Length::Fill)
                    .align_x(iced::alignment::Horizontal::Center),
            )
            .width(Length::Fill)
            .padding([6, 10])
            .style(btn_ghost_anim(p, app.anim.hover("open_cfg")))
            .on_press(Message::OpenConfigFolder),
        )
        .on_enter(Message::Hover("open_cfg", true))
        .on_exit(Message::Hover("open_cfg", false)),
    ]
    .spacing(7);

    column![row_info, hw_card, tools]
        .spacing(8)
        .width(292)
        .into()
}

fn cost_row<'a>(p: Palette, k: &'static str, v: &str) -> Element<'a, Message> {
    row![
        text(k).size(12.5).font(FONT_BODY).color(c3(p.ink_3)),
        Space::new().width(Length::Fill),
        text(v.to_string())
            .size(12.5)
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
                text(lbl).size(12.5).font(FONT_BODY).color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                pips,
            ]
            .align_y(Alignment::Center)
            .into()
        });
    Some(column(rows).spacing(4).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_labels_are_honest_for_wave_engine_and_launch_env_settings() {
        for key in ["rt_parts_off", "light_cache", "colour_filter", "occlusion_batch"] {
            assert_eq!(setting_target_label(key), "settings.ini", "{key}");
        }
        for key in [
            "fastLighting",
            "sharpSunShadows",
            "sunAlphaRt",
            "rtNearRadius",
            "rawReflections",
            "rrGlassGuides",
            "rrFireflyDamper",
            "fastVrs",
            "mipBiasStatic",
            "fgRainFix",
            "fgEdgeGuard",
            "gpuPacer",
            "firstPersonSuite",
            "consolePreset",
            "blobPack",
            "tdrRecovery",
            "stabilityFixes",
            "spinFixes",
            "mipStreamingOpt",
            "detileGpuXor",
            "drawRecords80k",
            "constantHeapOverflow",
        ] {
            assert_eq!(setting_target_label(key), "launch env", "{key}");
        }
    }

    #[test]
    fn choice_formatting_and_segmented_pills_match_curated_settings() {
        assert_eq!(format_choice("rtNearRadius", "off"), "Off");
        assert_eq!(format_choice("rtNearRadius", "150"), "150 m");
        assert_eq!(format_choice("rtNearRadius", "250"), "250 m");
        assert_eq!(format_choice("rtNearRadius", "400"), "400 m");
        assert_eq!(format_choice("rtNearRadius", "600"), "600 m");

        assert_eq!(format_choice("rt_parts_off", "default"), "Default");
        assert_eq!(format_choice("rt_parts_off", "all on"), "All on");
        assert_eq!(format_choice("rt_parts_off", "no gi"), "No GI");
        assert_eq!(format_choice("rt_parts_off", "no gi + shadows"), "No GI + shadows");
        assert_eq!(format_choice("rt_parts_off", "all off"), "All off");

        assert_eq!(format_choice("consolePreset", "default"), "Auto");
        assert_eq!(format_choice("consolePreset", "series-s"), "Series S");
        assert_eq!(format_choice("consolePreset", "series-x"), "Series X");
        assert_eq!(format_choice("consolePreset", "ps5-pro"), "PS5 Pro");

        assert_eq!(format_choice("fgEdgeGuard", "adaptive"), "Adaptive");
        assert_eq!(format_choice("fgEdgeGuard", "standard"), "Standard");
        assert_eq!(format_choice("fgEdgeGuard", "off"), "Off");

        assert_eq!(format_choice("gpuPacer", "auto"), "Auto");
        assert_eq!(format_choice("gpuPacer", "on"), "On");
        assert_eq!(format_choice("gpuPacer", "off"), "Off");

        assert!(use_segmented("fgEdgeGuard", &["adaptive", "standard", "off"]));
        assert!(use_segmented("gpuPacer", &["auto", "on", "off"]));
        assert!(use_segmented(
            "consolePreset",
            &["default", "series-s", "series-x", "ps5-pro"]
        ));
        assert!(!use_segmented("rtNearRadius", &["off", "150", "250", "400", "600"]));
    }
}
