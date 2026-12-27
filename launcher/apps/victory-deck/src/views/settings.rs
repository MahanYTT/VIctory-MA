//! Settings editor: six sections of grouped rows on the left, a fixed inspector
//! on the right.
//!
//! The inspector states where a setting is stored, what it reaches the game as
//! and when it takes hold, from `deck_core::settings::setting_target`; what it
//! affects is given in the catalogue's relative levels, never as an FPS or VRAM
//! estimate. It keeps the
//! last row pointed at, because clearing it between rows made it flicker and
//! put its contents out of reach of the pointer.

use super::parts::{Kind, action, body, chip, clipped, divider, eyebrow, mono, plural, title};
use super::play::preset_rail;
use crate::controls::{PresetRail, RailLook, Stop, Tactile, ToggleSwitch, tactile};
use crate::halftone::{Glyph, icon};
use crate::smooth_scroll::smooth_scroll;
use crate::theme::{
    CONTROL_H, FONT_BODY, FONT_BODY_SEMI, FONT_MONO, FONT_MONO_BOLD, T_BODY, T_LABEL, T_MICRO, T_SMALL, bare_skin, c3,
    card_style, card_tinted, ghost_skin, input_style, mix, pick_list_style, pick_menu_style, row_skin, slider_style,
    solid_skin,
};
use crate::{
    App, Message, SEARCH_ID, effective_setting_value, hw_choices, hw_default_val,
    is_modified_for_hw, override_value, setting_supported, toggle_is_on,
};
use deck_core::palette::Palette;
use deck_core::settings::{
    ALL_SETTINGS, Applies, ENGINE_OVERRIDES, EngineOverrideSpec, KEYBIND_GROUPS, KeybindActionSpec, SettingImpact,
    SettingKind, SettingSpec, SettingsSection, SettingsSubview, setting_target,
};
use deck_core::{DeckConfig, DeckTab, QualityPreset, ThemeKind, VALID_DENSITY_STEPS, VALID_DRAW_SCALE_STEPS};
use iced::widget::{Space, column, container, pick_list, row, slider, stack, text, text_input};
use iced::{Alignment, Border, Color, Element, Length, Padding};
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};

/// Width of the inspector column.
const INSPECTOR_W: f32 = 280.0;
/// Width of dropdowns, sliders and text fields, so their left edges line up.
const FIELD_W: f32 = 216.0;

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

#[cfg(test)]
fn format_choice(key: &str, opt: &str) -> String {
    format_choice_for(key, opt, true)
}

pub(crate) fn format_choice_for(key: &str, opt: &str, upscaler_is_dlss: bool) -> String {
    match (key, opt) {
        ("preset", "max-fps") => "Max FPS".into(),
        ("renderer", "default") => "Default".into(),
        ("renderer", "native") => "Native (Beta)".into(),
        ("first_person", "off") => "Off".into(),
        ("first_person", "on") => "Everywhere".into(),
        ("first_person", "vehicles") => "In vehicles".into(),
        ("upscaler", "default") => "Auto".into(),
        ("upscaler", "off") => "Off".into(),
        ("upscaler", "xess") => "XeSS".into(),
        ("upscaler", v) => v.to_ascii_uppercase(),
        ("upscaler_mode", "ultra performance") => "Ultra Performance".into(),
        ("upscaler_mode", "performance") => "Performance".into(),
        ("upscaler_mode", "balanced") => "Balanced".into(),
        ("upscaler_mode", "quality") => "Quality".into(),
        ("upscaler_mode", "ultra quality") => "Ultra Quality".into(),
        ("upscaler_mode", "native") => {
            if upscaler_is_dlss {
                "Native (DLAA)".into()
            } else {
                "Native".into()
            }
        }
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

/// Few enough short options to show all of them side by side.
fn use_segmented_for(key: &str, opts: &[&str], upscaler_is_dlss: bool) -> bool {
    opts.len() <= 5
        && opts
            .iter()
            .map(|o| format_choice_for(key, o, upscaler_is_dlss).chars().count())
            .sum::<usize>()
            <= 28
}

#[cfg(test)]
fn use_segmented(key: &str, opts: &[&str]) -> bool {
    use_segmented_for(key, opts, true)
}

/// Whether the game accepts what was typed. Text it cannot read is ignored at
/// launch (`deck-platform`), so the field says so instead of looking set.
fn text_is_valid(key: &str, value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return true;
    }
    match key {
        "cardBudget" | "streamBudget" | "keptMipsMb" | "dstorageCacheGb" => v.parse::<u64>().is_ok_and(|n| n > 0),
        "aimSensitivity" | "sensitivity" => v.parse::<f32>().is_ok_and(|n| n.is_finite() && n > 0.0),
        "mipBias" => {
            matches!(v.to_ascii_lowercase().as_str(), "auto" | "auto-soft") || v.parse::<f32>().is_ok_and(f32::is_finite)
        }
        "rpcDiscordAppId" => (17..=21).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit()),
        _ => true,
    }
}

fn override_modified(cfg: &DeckConfig, key: &str) -> bool {
    !override_value(cfg, key).eq_ignore_ascii_case("default")
}

fn active_overrides(cfg: &DeckConfig) -> usize {
    ENGINE_OVERRIDES.iter().filter(|o| override_modified(cfg, o.key)).count()
}

fn total_modified(cfg: &DeckConfig, hw: &deck_hw::HardwareSpecs) -> usize {
    ALL_SETTINGS
        .iter()
        .filter(|s| is_modified_for_hw(cfg, hw, s))
        .count()
        + active_overrides(cfg)
}

/// The key bound to an action; empty when it is unbound.
fn bound_key<'a>(cfg: &'a DeckConfig, act: &'a KeybindActionSpec) -> &'a str {
    let bind = cfg.keybinds.get(act.key).map_or(act.default_bind, String::as_str);
    if bind.eq_ignore_ascii_case("none") { "" } else { bind }
}

fn key_changed(cfg: &DeckConfig, act: &KeybindActionSpec) -> bool {
    let default = if act.default_bind == "none" { "" } else { act.default_bind };
    !bound_key(cfg, act).eq_ignore_ascii_case(default)
}

fn changed_keys(cfg: &DeckConfig) -> usize {
    KEYBIND_GROUPS.iter().flat_map(|g| g.actions).filter(|a| key_changed(cfg, a)).count()
}

fn id_of(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let query = app.settings_search.trim().to_lowercase();
    let filtering = !query.is_empty() || app.settings_changed_only;

    let sections = SettingsSection::ALL
        .into_iter()
        .map(|s| {
            Stop::new(text(s.pro_label()).size(T_LABEL).font(FONT_BODY_SEMI), Message::SetSettingsSection(s))
        })
        .collect();
    let current = SettingsSection::ALL.iter().position(|s| *s == app.settings_section);
    let tabs = PresetRail::new(p, RailLook::Underline, sections, current.filter(|_| !filtering)).slot(CONTROL_H + 6.0, 12.0);

    let mut search = stack![
        text_input("Find a setting", &app.settings_search)
            .id(SEARCH_ID)
            .on_input(Message::SettingsSearchChanged)
            .padding(Padding { top: 8.0, right: 32.0, bottom: 8.0, left: 32.0 })
            .size(T_BODY)
            .font(FONT_BODY)
            .width(212)
            .style(input_style(p, true)),
        container(icon(Glyph::Search, 14.0).colour(c3(p.ink_3)))
            .center_y(Length::Fill)
            .padding(Padding { left: 11.0, ..Padding::ZERO }),
    ];
    if !app.settings_search.is_empty() {
        search = search.push(
            container(
                tactile(p, icon(Glyph::Close, 12.0), bare_skin(p, p.ink_1))
                    .width(26)
                    .height(26)
                    .on_press(Message::SettingsSearchChanged(String::new())),
            )
            .align_right(Length::Fill)
            .center_y(Length::Fill)
            .padding(Padding { right: 4.0, ..Padding::ZERO }),
        );
    }

    let header = column![
        row![tabs, Space::new().width(Length::Fill), container(search).padding(Padding { bottom: 6.0, ..Padding::ZERO })]
            .align_y(Alignment::Center),
        divider(p),
    ];

    let rows = if filtering {
        filtered(app, p, &query)
    } else {
        match app.settings_subview {
            SettingsSubview::None => section(app, p),
            SettingsSubview::Keybinds => keybinds(app, p),
            SettingsSubview::Experimental => overrides(app, p),
            SettingsSubview::Version => version(app, p),
        }
    };
    let place = id_of((&query, app.settings_changed_only, app.settings_section as u8, app.settings_subview as u8));
    let list = smooth_scroll(
        container(column(rows).spacing(14)).padding(Padding { top: 2.0, right: 16.0, bottom: 20.0, left: 0.0 }),
        p,
        place,
    )
    .width(Length::Fill)
    .height(Length::Fill);

    column![
        header,
        toolbar(app, p, filtering, &query),
        row![list, inspector(app, p)].spacing(8).height(Length::Fill),
    ]
    .into()
}

/// What the list shows, and what can be done to all of it.
fn toolbar<'a>(app: &'a App, p: Palette, filtering: bool, query: &str) -> Element<'a, Message> {
    let changed = total_modified(&app.cfg, &app.hw);
    let label = |s: String| text(s).size(T_BODY).font(FONT_BODY_SEMI);
    let filter = {
        let content = row![label("Modified".into()), text(changed.to_string()).size(T_SMALL).font(FONT_MONO_BOLD)]
            .spacing(7)
            .align_y(Alignment::Center);
        if app.settings_changed_only {
            tactile(p, content, solid_skin(p))
        } else {
            tactile(p, content, ghost_skin(p))
        }
    }
    .height(30)
    .padding([0, 12])
    .on_press_maybe((changed > 0 || app.settings_changed_only).then_some(Message::ToggleChangedOnly));

    let undo = tactile(
        p,
        row![icon(Glyph::Undo, 14.0), label(app.undo_label().map_or("Undo".into(), |l| format!("Undo {}", clipped(l, 22))))]
            .spacing(7)
            .align_y(Alignment::Center),
        ghost_skin(p),
    )
    .height(30)
    .padding([0, 12])
    .on_press_maybe(app.undo_label().map(|_| Message::Undo));

    let mut bar = row![].spacing(8).height(50).align_y(Alignment::Center);
    let mut reset = None;
    if filtering {
        let found = count_matches(app, query);
        bar = bar.push(body(p, plural(found, "setting")));
    } else if app.settings_subview == SettingsSubview::None {
        let section = app.settings_section;
        reset = Some((format!("Reset {}", section.pro_label()), Message::ResetSettingsSection(section)));
    } else {
        let parent = app.settings_subview.parent().unwrap_or(app.settings_section);
        bar = bar
            .push(
                tactile(
                    p,
                    row![icon(Glyph::ChevronLeft, 13.0), label(parent.pro_label().into())]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    ghost_skin(p),
                )
                .height(30)
                .padding([0, 12])
                .on_press(Message::SetSettingsSubview(SettingsSubview::None)),
            )
            .push(title(p, app.settings_subview.label()));
        reset = match app.settings_subview {
            SettingsSubview::Keybinds => Some(("Reset all keys".into(), Message::ResetKeybinds)),
            SettingsSubview::Experimental => Some(("Clear overrides".into(), Message::ResetExperimental)),
            _ => None,
        };
    }
    bar = bar.push(filter).push(undo).push(Space::new().width(Length::Fill));
    if let Some((name, message)) = reset {
        bar = bar.push(action(p, Kind::Ghost, name, Some(message)).height(30).padding([0, 12]));
    }
    bar.into()
}

/// A card of rows under a caption.
fn group<'a>(p: Palette, name: impl text::IntoFragment<'a>, rows: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let mut lines = column![].padding(4);
    for (i, line) in rows.into_iter().enumerate() {
        if i > 0 {
            lines = lines.push(container(divider(p)).padding([0, 10]));
        }
        lines = lines.push(line);
    }
    column![
        container(eyebrow(p, name)).padding(Padding { left: 14.0, ..Padding::ZERO }),
        container(lines).width(Length::Fill).style(move |_| card_style(p)),
    ]
    .spacing(7)
    .into()
}

/// One row: changed-marker, name, reset, control. The marker and the reset keep
/// their place when absent, so nothing shifts as a value changes.
fn frame<'a>(
    p: Palette,
    label: Element<'a, Message>,
    reset: Option<Message>,
    control: Element<'a, Message>,
) -> Tactile<'a, Message> {
    let marked = reset.is_some();
    let marker = container(Space::new().width(3).height(18)).style(move |_| container::Style {
        background: marked.then(|| c3(p.accent).into()),
        border: Border { radius: 1.5.into(), ..Border::default() },
        ..Default::default()
    });
    let undo: Element<'a, Message> = match reset {
        Some(message) => tactile(p, icon(Glyph::Reset, 14.0), bare_skin(p, p.accent))
            .width(28)
            .height(28)
            .on_press(message)
            .into(),
        None => Space::new().width(28).into(),
    };
    tactile(
        p,
        // The strut gives every row one height, whatever control it holds.
        row![marker, container(label).width(Length::Fill), undo, control, Space::new().height(32)]
            .spacing(8)
            .align_y(Alignment::Center),
        row_skin(p),
    )
    .width(Length::Fill)
    .padding(Padding { top: 6.0, right: 2.0, bottom: 6.0, left: 6.0 })
    .hoverable()
}

fn name<'a>(p: Palette, label: &'a str, tag: Option<String>) -> Element<'a, Message> {
    let mut line = row![text(label).size(T_LABEL).font(FONT_BODY).color(c3(p.ink_1))].spacing(8).align_y(Alignment::Center);
    if let Some(tag) = tag {
        line = line.push(chip(p, p.ink_3, tag));
    }
    line.into()
}

fn setting_row<'a>(app: &'a App, p: Palette, spec: &'static SettingSpec) -> Element<'a, Message> {
    let default_val = hw_default_val(&app.hw, spec);
    let cur = effective_setting_value(&app.cfg, spec.key, default_val);
    let reset = is_modified_for_hw(&app.cfg, &app.hw, spec).then_some(Message::ResetSetting(spec.key));
    let tag = match spec.key {
        "experimental" => Some(format!("{} keys", ENGINE_OVERRIDES.len())),
        _ => spec.tag.map(str::to_owned),
    };
    frame(p, name(p, spec.label, tag), reset, control(app, p, spec, cur))
        .on_enter(Message::FocusSetting(spec.key))
        .into()
}

fn override_row<'a>(app: &'a App, p: Palette, ov: &'static EngineOverrideSpec) -> Element<'a, Message> {
    let reset = override_modified(&app.cfg, ov.key).then_some(Message::ResetSetting(ov.key));
    let control = choice(p, ov.key, ov.choices, override_value(&app.cfg, ov.key), false);
    frame(p, name(p, ov.label, None), reset, control).on_enter(Message::FocusSetting(ov.key)).into()
}

/// Rows that only matter while another setting is on.
fn is_dormant(cfg: &DeckConfig, spec: &SettingSpec) -> bool {
    let off = |key| {
        let def = ALL_SETTINGS.iter().find(|s| s.key == key).map_or("off", |s| s.default_val);
        effective_setting_value(cfg, key, def).eq_ignore_ascii_case("off")
    };
    match spec.key {
        "hdr_peak_brightness" | "hdr_paper_white" | "hdr_black_level" | "hdr_brightness" => off("hdr"),
        "panel_scale" => off("perfOverlay"),
        "neural_rendering_scale" => off("neural_rendering"),
        "frame_warp_reach" => off("frame_warp"),
        "frame_generator" => off("frame_generation"),
        "upscaler_mode" => off("upscaler"),
        "dsTriggerStrength" => off("dsTriggers"),
        _ => false,
    }
}

fn section<'a>(app: &'a App, p: Palette) -> Vec<Element<'a, Message>> {
    let mut out = Vec::new();
    if app.settings_section == SettingsSection::Graphics {
        let mut caption = row![eyebrow(p, "QUALITY PRESET"), Space::new().width(Length::Fill)].align_y(Alignment::Center);
        if app.cfg.preset == QualityPreset::Custom {
            caption = caption.push(chip(p, p.accent, "CUSTOM"));
        }
        let caption = container(caption.height(18)).padding(Padding { left: 14.0, ..Padding::ZERO });
        out.push(column![caption, preset_rail(app, p, false)].spacing(5).into());
    }
    let mut groups: Vec<(&'static str, Vec<Element<'a, Message>>)> = Vec::new();
    for spec in ALL_SETTINGS {
        if spec.section != app.settings_section
            || spec.key == "preset"
            || !setting_supported(&app.hw, spec.key)
            || is_dormant(&app.cfg, spec)
        {
            continue;
        }
        let caption = if spec.key == "console" || spec.key == "renderer" {
            "Console & renderer"
        } else {
            spec.group
        };
        match groups.iter_mut().find(|(g, _)| *g == caption) {
            Some((_, rows)) => rows.push(setting_row(app, p, spec)),
            None => groups.push((caption, vec![setting_row(app, p, spec)])),
        }
    }
    for (caption, mut rows) in groups {
        if caption == "Folders" {
            rows.insert(0, game_folder(app, p));
        }
        out.push(group(p, caption.to_uppercase(), rows));
    }
    out
}

fn matches_query(query: &str, words: &[&str], key: &str) -> bool {
    let env = setting_target(key).map_or(&[][..], |t| t.env);
    words.iter().chain(std::iter::once(&key)).chain(env).any(|w| w.to_lowercase().contains(query))
}

pub(crate) fn shown_settings<'a>(app: &'a App, query: &str) -> impl Iterator<Item = &'static SettingSpec> + use<'a> {
    let query = query.to_owned();
    ALL_SETTINGS.iter().filter(move |s| {
        setting_supported(&app.hw, s.key)
            && (!app.settings_changed_only || is_modified_for_hw(&app.cfg, &app.hw, s))
            && matches_query(&query, &[s.label, s.hint, s.group, s.section.pro_label()], s.key)
    })
}

fn shown_overrides<'a>(app: &'a App, query: &str) -> impl Iterator<Item = &'static EngineOverrideSpec> + use<'a> {
    let query = query.to_owned();
    ENGINE_OVERRIDES.iter().filter(move |o| {
        (!app.settings_changed_only || override_modified(&app.cfg, o.key))
            && matches_query(&query, &[o.label, o.group, "engine override"], o.key)
    })
}

fn count_matches(app: &App, query: &str) -> usize {
    shown_settings(app, query).count() + shown_overrides(app, query).count()
}

fn filtered<'a>(app: &'a App, p: Palette, query: &str) -> Vec<Element<'a, Message>> {
    let mut out = Vec::new();
    for section in SettingsSection::ALL {
        let rows: Vec<_> =
            shown_settings(app, query).filter(|s| s.section == section).map(|s| setting_row(app, p, s)).collect();
        if !rows.is_empty() {
            out.push(group(p, section.pro_label().to_uppercase(), rows));
        }
    }
    let rows: Vec<_> = shown_overrides(app, query).map(|o| override_row(app, p, o)).collect();
    if !rows.is_empty() {
        out.push(group(p, "ENGINE OVERRIDES", rows));
    }
    if out.is_empty() {
        let label = if query.is_empty() {
            "Every setting is at its default.".to_owned()
        } else {
            format!("Nothing matches \u{201c}{query}\u{201d}.")
        };
        out.push(container(body(p, label)).padding([22, 14]).into());
    }
    out
}

fn game_folder<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let found = app.cfg.has_valid_game_dir();
    let path = match &app.cfg.game_dir {
        Some(dir) => super::parts::short_path(dir, 52),
        None => format!("Put victory.exe beside {}", deck_core::GAME_EXE_NAME),
    };
    let label = column![name(p, "Game folder", None), mono(p, path)].spacing(2);
    let state = if found { chip(p, p.accent, "FOUND") } else { chip(p, p.partner_soft, "NOT FOUND") };
    frame(p, label.into(), None, state).into()
}

fn choice<'a>(
    p: Palette,
    key: &'static str,
    opts: &[&'static str],
    cur: &str,
    upscaler_is_dlss: bool,
) -> Element<'a, Message> {
    let at = opts.iter().position(|o| o.eq_ignore_ascii_case(cur));
    if use_segmented_for(key, opts, upscaler_is_dlss) {
        let stops = opts
            .iter()
            .map(|&o| {
                Stop::new(
                    text(format_choice_for(key, o, upscaler_is_dlss)).size(T_BODY).font(FONT_BODY_SEMI),
                    Message::SetExtraIni(key.into(), o.into()),
                )
            })
            .collect();
        return PresetRail::new(p, RailLook::Solid, stops, at).key(id_of(key)).slot(26.0, 10.0).into();
    }
    let items: Vec<ChoiceItem> = opts
        .iter()
        .map(|&value| ChoiceItem { value, label: format_choice_for(key, value, upscaler_is_dlss) })
        .collect();
    let selected = at.map(|i| items[i].clone());
    pick_list(items, selected, move |item| Message::SetExtraIni(key.into(), item.value.into()))
        // A value outside the list (typed into the file, or a custom preset) is
        // shown as what it is, not as the first option.
        .placeholder(format_choice_for(key, cur, upscaler_is_dlss))
        .width(FIELD_W)
        .menu_height(Length::Shrink)
        .padding([7, 12])
        .text_size(T_BODY)
        .font(FONT_BODY_SEMI)
        .style(pick_list_style(p))
        .menu_style(pick_menu_style(p))
        .into()
}

fn control<'a>(app: &'a App, p: Palette, spec: &'static SettingSpec, cur: String) -> Element<'a, Message> {
    let key = spec.key;
    match key {
        "theme" => return theme_choice(app, p),
        "dsLightbar" => return lightbar_choice(app, p),
        _ => {}
    }
    if let Some(slider) = step_slider(p, key, &cur) {
        return slider;
    }
    match spec.kind {
        SettingKind::Choice(opts) => {
            let filtered = hw_choices(&app.hw, &app.cfg, key, opts);
            let upscaler_is_dlss = app.cfg.upscaler == deck_core::Upscaler::Dlss;
            choice(p, key, &filtered, &cur, upscaler_is_dlss)
        }
        SettingKind::Toggle => {
            let on = toggle_is_on(&cur, spec.default_val);
            let next = if on { "off" } else { "on" };
            ToggleSwitch::new(p, on, id_of(key), Message::SetExtraIni(key.into(), next.into())).into()
        }
        SettingKind::Subview(sub) => {
            let summary = match sub {
                SettingsSubview::Keybinds => match changed_keys(&app.cfg) {
                    0 => "Default keys".into(),
                    n => format!("{n} changed"),
                },
                SettingsSubview::Experimental => match active_overrides(&app.cfg) {
                    0 => "None set".into(),
                    n => format!("{n} set"),
                },
                _ => app.running_tag().to_owned(),
            };
            tactile(
                p,
                row![text(summary).size(T_BODY).font(FONT_BODY_SEMI), icon(Glyph::ChevronRight, 12.0)]
                    .spacing(8)
                    .align_y(Alignment::Center),
                ghost_skin(p),
            )
            .height(CONTROL_H - 2.0)
            .padding([0, 12])
            .on_press(Message::SetSettingsSubview(sub))
            .into()
        }
        SettingKind::Action => {
            let label = if app.nv_fix_busy { "Applying…" } else { "Apply profile" };
            action(p, Kind::Ghost, label, (!app.nv_fix_busy).then_some(Message::FixNvidiaHeap))
                .height(CONTROL_H - 2.0)
                .into()
        }
        SettingKind::Path => {
            let is_dir = matches!(key, "dataDir" | "cacheDir" | "shaderReplace");
            row![
                field(p, "Default", &cur, true, move |val| Message::SetExtraIni(key.into(), val)).width(FIELD_W - 8.0),
                action(p, Kind::Ghost, "Browse", Some(Message::PickSettingPath(key, is_dir))).height(CONTROL_H - 2.0),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
        }
        SettingKind::Text => {
            let hint = if spec.default_val.is_empty() { "Default" } else { spec.default_val };
            field(p, hint, &cur, text_is_valid(key, &cur), move |val| Message::SetExtraIni(key.into(), val)).into()
        }
    }
}

fn field<'a>(
    p: Palette,
    hint: &str,
    value: &str,
    valid: bool,
    on_input: impl Fn(String) -> Message + 'a,
) -> text_input::TextInput<'a, Message> {
    text_input(hint, value)
        .on_input(on_input)
        .padding([8, 10])
        .size(T_SMALL)
        .font(FONT_MONO)
        .width(FIELD_W)
        .style(input_style(p, valid))
}

fn theme_choice<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    const THEMES: [(ThemeKind, &str, &str); 3] = [
        (ThemeKind::DotMatrixDark, "dark", "Dark"),
        (ThemeKind::MaLightMist, "light", "Light"),
        (ThemeKind::PhosphorAmber, "amber", "Amber"),
    ];
    let half = |colour: [f32; 3], left: f32, right: f32| {
        container(Space::new().width(8).height(14)).style(move |_| container::Style {
            background: Some(c3(colour).into()),
            border: Border {
                color: c3(mix(p.bg_surface, p.ink_1, 0.30)),
                width: 1.0,
                radius: iced::border::Radius { top_left: left, bottom_left: left, top_right: right, bottom_right: right },
            },
            ..Default::default()
        })
    };
    let stops = THEMES
        .into_iter()
        .map(|(kind, value, label)| {
            let own = Palette::for_theme(kind);
            let accent = if kind == ThemeKind::PhosphorAmber { own.partner } else { own.accent };
            Stop::new(
                row![half(own.bg_canvas, 3.0, 0.0), half(accent, 0.0, 3.0), Space::new().width(7), text(label).size(T_BODY).font(FONT_BODY_SEMI)]
                    .align_y(Alignment::Center),
                Message::SetExtraIni("theme".into(), value.into()),
            )
        })
        .collect();
    let at = THEMES.iter().position(|(kind, ..)| *kind == app.cfg.theme);
    PresetRail::new(p, RailLook::Tint, stops, at).key(id_of("theme")).slot(26.0, 10.0).into()
}

fn lightbar_choice<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    const COLOURS: [([u8; 3], &str); 4] = [
        ([155, 240, 106], "#9bf06a"),
        ([255, 93, 77], "#ff5d4d"),
        ([255, 196, 87], "#ffc457"),
        ([243, 247, 241], "#f3f7f1"),
    ];
    row(COLOURS.into_iter().map(|(rgb, hex)| {
        let active = app.cfg.dualsense_color == rgb;
        let fill = Color::from_rgb8(rgb[0], rgb[1], rgb[2]);
        tactile(p, Space::new(), move |feel| crate::controls::Skin {
            fill: Some(fill),
            border: Border {
                color: c3(mix(p.bg_surface, p.ink_1, if active { 1.0 } else { 0.25 + 0.45 * feel.hover })),
                width: if active { 2.0 } else { 1.0 },
                radius: 12.0.into(),
            },
            ..Default::default()
        })
        .width(32)
        .height(32)
        .inset(4.0)
        .on_press(Message::SetExtraIni("dsLightbar".into(), hex.into()))
        .into()
    }))
    .spacing(2)
    .into()
}

/// Sliders over exactly the steps `victory-game::settings::SETTINGS` accepts.
fn step_slider<'a>(p: Palette, key: &'static str, cur: &str) -> Option<Element<'a, Message>> {
    let auto = cur.eq_ignore_ascii_case("default");
    let number = |fallback: u8| cur.trim().trim_end_matches('%').parse::<u8>().unwrap_or(fallback);
    let send = move |value: String| Message::SetExtraIni(key.into(), value);
    let bar = |max: u8, at: u8, step: u8, to: Box<dyn Fn(u8) -> String + 'a>| {
        slider(0..=max, at, move |i| send(to(i))).step(step).width(FIELD_W - 62.0).height(28).style(slider_style(p))
    };
    let (bar, readout) = match key {
        "draw_scale" | "crowd_density" | "traffic_density" => {
            let steps = if key == "draw_scale" { VALID_DRAW_SCALE_STEPS } else { VALID_DENSITY_STEPS };
            let pct = number(80);
            let at = steps.iter().position(|s| *s == pct).unwrap_or(6) as u8;
            let to = Box::new(move |i: u8| format!("{}%", steps[usize::from(i)]));
            (bar(steps.len() as u8 - 1, at, 1, to), format!("{pct}%"))
        }
        "upscaler_sharpening" => {
            let at = (cur.trim().parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0) * 10.0).round() as u8;
            let to = Box::new(|i: u8| match i {
                0 => "off".into(),
                10 => "1".into(),
                i => format!("0.{i}"),
            });
            (bar(10, at, 1, to), if at == 0 { "Off".into() } else { format!("{:.1}", f32::from(at) / 10.0) })
        }
        "gamma" => {
            let at = number(15).min(30);
            let label = if auto { "Auto".into() } else { format!("{:.1}", f32::from(at) * 0.0533 + 1.6) };
            (bar(30, at, 1, Box::new(|i| i.to_string())), label)
        }
        "hdr_brightness" | "hdr_black_level" => {
            let at = number(50).min(100);
            (bar(100, at, 5, Box::new(|i| i.to_string())), if auto { "Auto".into() } else { at.to_string() })
        }
        "first_person_fov" => {
            let at = number(78).clamp(70, 120);
            let label = if auto { "Auto".into() } else { format!("{at}°") };
            (bar(50, at - 70, 1, Box::new(|i| (i + 70).to_string())), label)
        }
        _ => return None,
    };
    let readout = container(text(readout).size(T_SMALL).font(FONT_MONO_BOLD).color(c3(p.ink_1))).width(50).align_x(Alignment::End);
    Some(row![bar, readout].spacing(12).align_y(Alignment::Center).into())
}

fn keybinds<'a>(app: &'a App, p: Palette) -> Vec<Element<'a, Message>> {
    KEYBIND_GROUPS
        .iter()
        .map(|grp| {
            let rows = grp.actions.iter().map(|act| {
                let key = act.key;
                let reset =
                    key_changed(&app.cfg, act).then(|| Message::SetKeybind(key.into(), act.default_bind.into()));
                let input = field(p, "Unbound", bound_key(&app.cfg, act), true, move |v| Message::SetKeybind(key.into(), v));
                frame(p, name(p, act.label, Some(act.pad.into())), reset, input.width(160).into()).into()
            });
            if !grp.collapsible {
                return group(p, grp.title.to_uppercase(), rows.collect());
            }
            let open = app.look_keys_open;
            let toggle = tactile(
                p,
                row![
                    icon(if open { Glyph::ChevronDown } else { Glyph::ChevronRight }, 13.0),
                    text(grp.title).size(T_LABEL).font(FONT_BODY).color(c3(p.ink_1)).width(Length::Fill),
                    mono(p, "Alt + mouse, or I J K L"),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
                row_skin(p),
            )
            .width(Length::Fill)
            .padding([11, 10])
            .on_press(Message::ToggleLookKeys);
            let mut lines = vec![toggle.into()];
            if open {
                lines.extend(rows);
            }
            group(p, "RIGHT STICK", lines)
        })
        .collect()
}

fn overrides<'a>(app: &'a App, p: Palette) -> Vec<Element<'a, Message>> {
    let notice = row![
        icon(Glyph::Alert, 16.0).colour(c3(p.amber)),
        body(p, "Console engine settings that nobody has tested on PC. They can break rendering; leave them on Auto unless you are looking for something."),
    ]
    .spacing(12)
    .align_y(Alignment::Center);
    let mut out: Vec<Element<'a, Message>> = vec![
        container(notice).padding([12, 16]).width(Length::Fill).style(move |_| card_tinted(p, p.amber)).into(),
    ];
    let mut groups: Vec<(&'static str, Vec<Element<'a, Message>>)> = Vec::new();
    for ov in ENGINE_OVERRIDES {
        match groups.iter_mut().find(|(g, _)| *g == ov.group) {
            Some((_, rows)) => rows.push(override_row(app, p, ov)),
            None => groups.push((ov.group, vec![override_row(app, p, ov)])),
        }
    }
    out.extend(groups.into_iter().map(|(caption, rows)| group(p, caption.to_uppercase(), rows)));
    out
}

fn version<'a>(app: &'a App, p: Palette) -> Vec<Element<'a, Message>> {
    let status = if let Some(tag) = &app.pending_restart_tag {
        format!("{tag} is staged. Restart to apply it.")
    } else if let Some(rel) = &app.available_update {
        format!("{} is available.", rel.tag)
    } else if app.checking_releases {
        "Checking GitHub…".into()
    } else if let Some(problem) = &app.dl_message {
        problem.clone()
    } else if app.releases.is_empty() {
        "Not checked yet.".into()
    } else {
        "No newer release on GitHub.".into()
    };
    let mut actions = row![
        action(p, Kind::Ghost, "Check now", (!app.checking_releases).then_some(Message::RefreshReleases)),
        action(p, Kind::Ghost, "All versions", Some(Message::SwitchTab(DeckTab::Downloads))),
    ]
    .spacing(8);
    if app.pending_restart_tag.is_some() {
        actions = actions.push(action(p, Kind::Partner, "Restart", (!app.is_game_running()).then_some(Message::RestartApp)));
    }
    let content = column![eyebrow(p, "RUNNING"), title(p, app.running_tag()), body(p, status), actions].spacing(10);
    vec![super::parts::card(p, content).into()]
}

fn fact<'a>(p: Palette, label: &'static str, value: impl text::IntoFragment<'a>) -> Element<'a, Message> {
    column![eyebrow(p, label), text(value).size(T_SMALL).font(FONT_MONO).color(c3(p.ink_1))].spacing(2).into()
}

fn inspector<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let shown = app.hovered_setting;
    let spec = shown.and_then(|k| ALL_SETTINGS.iter().find(|s| s.key == k));
    let over = shown.and_then(|k| ENGINE_OVERRIDES.iter().find(|o| o.key == k));
    let content = match (spec, over) {
        (Some(spec), _) => inspect_setting(app, p, spec),
        (None, Some(ov)) => column![
            eyebrow(p, ov.group.to_uppercase()),
            title(p, ov.label),
            body(p, "Untested console engine setting. Auto leaves the choice to the game."),
            target_facts(p, ov.key),
        ]
        .spacing(10)
        .into(),
        (None, None) => active_setup(app, p),
    };
    let card = smooth_scroll(container(content).padding([16, 16]), p, id_of(shown)).width(Length::Fill).height(Length::Fill);
    column![
        container(card).width(Length::Fill).height(Length::Fill).padding(1).style(move |_| card_style(p)),
        action(p, Kind::Ghost, "Open config folder", Some(Message::OpenConfigFolder)).width(Length::Fill),
    ]
    .spacing(8)
    .width(INSPECTOR_W)
    .into()
}

fn inspect_setting<'a>(app: &'a App, p: Palette, spec: &'static SettingSpec) -> Element<'a, Message> {
    let mut content = column![
        eyebrow(p, format!("{} / {}", spec.section.pro_label(), spec.group).to_uppercase()),
        title(p, spec.label),
        body(p, spec.hint),
    ]
    .spacing(10);
    if let Some(affects) = affects(p, spec.impact) {
        content = content.push(affects);
    }
    let default_val = hw_default_val(&app.hw, spec);
    if !default_val.is_empty() {
        let dlss = app.cfg.upscaler == deck_core::Upscaler::Dlss;
        content = content.push(fact(p, "DEFAULT", format_choice_for(spec.key, default_val, dlss)));
    }
    content.push(target_facts(p, spec.key)).into()
}

/// Where the setting is kept, what carries it to the game, and when it counts.
fn target_facts<'a>(p: Palette, key: &str) -> Element<'a, Message> {
    let mut facts = column![].spacing(10);
    let Some(target) = setting_target(key) else {
        return facts.into();
    };
    facts = facts.push(fact(p, "STORED IN", format!("{}\n{}", target.file, target.entry)));
    let carried = target.env.iter().copied().chain(target.flag).collect::<Vec<_>>().join("\n");
    if !carried.is_empty() {
        // Beside an entry of the game's own file, the variable is an override
        // the player may have set; otherwise it is how the value gets there.
        let wins = matches!(target.file, "settings.ini" | "victory.toml");
        facts = facts.push(fact(p, if wins { "OVERRIDDEN BY" } else { "PASSED AS" }, carried));
    }
    let when = match target.applies {
        Applies::RightAway => "Right away",
        Applies::WhenSaved => "Right away, in a running game too",
        Applies::NextLaunch => "On the next launch",
        Applies::NextLaunchOrF10 => "On the next launch, or from the F10 menu while playing",
    };
    facts.push(column![eyebrow(p, "TAKES EFFECT"), text(when).size(T_BODY).font(FONT_BODY).color(c3(p.ink_1))].spacing(2)).into()
}

fn active_setup<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let cfg = &app.cfg;
    let line = |label: &'static str, value: String| {
        row![
            text(label).size(T_BODY).font(FONT_BODY).color(c3(p.ink_3)).width(Length::Fill),
            text(value).size(T_BODY).font(FONT_BODY_SEMI).color(c3(p.ink_1)),
        ]
        .spacing(8)
    };
    let frame_gen = if cfg.frame_gen_mult > 1 { format!("{}×", cfg.frame_gen_mult) } else { "Off".into() };
    let dlss = cfg.upscaler == deck_core::Upscaler::Dlss;
    column![
        eyebrow(p, "ACTIVE SETUP"),
        title(p, format_preset(cfg.preset)),
        column![
            line("Profile", cfg.console.label().into()),
            line("Resolution", cfg.resolution_label()),
            line("Upscaler", cfg.upscaler.label().into()),
            line("Mode", format_choice_for("upscaler_mode", cfg.upscaler_mode.ini_value(), dlss)),
            line("Frame generation", frame_gen),
            line("Draw distance", format!("{}%", cfg.draw_scale_pct)),
            line("Pedestrians", format!("{}%", cfg.crowd_density_pct)),
            line("Traffic", format!("{}%", cfg.traffic_density_pct)),
        ]
        .spacing(6),
        mono(p, "Point at a setting to see what it does and where it is stored."),
    ]
    .spacing(12)
    .into()
}

fn format_preset(preset: QualityPreset) -> &'static str {
    match preset {
        QualityPreset::Fast => "Max FPS",
        QualityPreset::Good => "Performance",
        QualityPreset::Pretty => "Balanced",
        QualityPreset::Max => "Quality",
        QualityPreset::Custom => "Custom",
    }
}

/// What the setting bears on, in the catalogue's three relative levels. One
/// colour for all: Reflex moves latency as much as VSync does, for the better.
fn affects<'a>(p: Palette, impact: SettingImpact) -> Option<Element<'a, Message>> {
    let parts: Vec<Element<'a, Message>> =
        [("GPU", impact.gpu), ("VRAM", impact.vram), ("CPU", impact.cpu), ("Latency", impact.latency)]
            .into_iter()
            .filter(|(_, level)| *level > 0)
            .map(|(label, level)| {
                let word = ["low", "medium", "high"][usize::from(level.min(3)) - 1];
                let pips = row((0..3u8).map(|i| {
                    let colour = if i < level { p.accent } else { mix(p.bg_surface, p.ink_1, 0.14) };
                    container(Space::new().width(16).height(4))
                        .style(move |_| container::Style {
                            background: Some(c3(colour).into()),
                            border: Border { radius: 2.0.into(), ..Border::default() },
                            ..Default::default()
                        })
                        .into()
                }))
                .spacing(3);
                row![
                    text(label).size(T_BODY).font(FONT_BODY).color(c3(p.ink_2)).width(Length::Fill),
                    pips,
                    text(word).size(T_MICRO).font(FONT_MONO).color(c3(p.ink_3)).width(42),
                ]
                .spacing(10)
                .align_y(Alignment::Center)
                .into()
            })
            .collect();
    (!parts.is_empty()).then(|| column![eyebrow(p, "AFFECTS"), column(parts).spacing(4)].spacing(4).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_labels_and_control_kinds_match_the_catalogue() {
        assert_eq!(format_choice("rtNearRadius", "off"), "Off");
        assert_eq!(format_choice("rtNearRadius", "150"), "150 m");
        assert_eq!(format_choice("rt_parts_off", "no gi + shadows"), "No GI + shadows");
        assert_eq!(format_choice("consolePreset", "default"), "Auto");
        assert_eq!(format_choice("consolePreset", "ps5-pro"), "PS5 Pro");
        assert_eq!(format_choice("fgEdgeGuard", "adaptive"), "Adaptive");
        assert_eq!(format_choice("preset", "custom"), "Custom");
        assert!(use_segmented("fgEdgeGuard", &["adaptive", "standard", "off"]));
        assert!(use_segmented("gpuPacer", &["auto", "on", "off"]));
        assert!(use_segmented("consolePreset", &["default", "series-s", "series-x", "ps5-pro"]));
        assert!(!use_segmented("upscaler_mode", &["ultra performance", "performance", "balanced", "quality"]));
    }

    #[test]
    fn text_the_game_would_ignore_is_flagged() {
        for (key, good, bad) in [
            ("cardBudget", "8192", "8 GB"),
            ("mipBias", "-0.5", "sharp"),
            ("mipBias", "auto", "nan"),
            ("aimSensitivity", "0.0015", "fast"),
            ("rpcDiscordAppId", "123456789012345678", "1234"),
        ] {
            assert!(text_is_valid(key, good), "{key} {good}");
            assert!(!text_is_valid(key, bad), "{key} {bad}");
            assert!(text_is_valid(key, "  "), "{key} left blank");
        }
    }

    #[test]
    fn binds_count_as_changed_only_when_they_differ() {
        let mut cfg = DeckConfig::default();
        assert_eq!(changed_keys(&cfg), 0);
        crate::reset_keybinds_to_default(&mut cfg);
        assert_eq!(changed_keys(&cfg), 0, "defaults read back from the file are not custom");
        cfg.keybinds.insert("Sprint".into(), "Z".into());
        assert_eq!(changed_keys(&cfg), 1);
    }
}
