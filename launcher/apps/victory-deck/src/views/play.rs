//! PLAY: the state of the launch on the left, what it will run with on the
//! right, and one key that starts it.
//!
//! Everything in the read-out is looked up: detected hardware, the saved
//! configuration, files found on disk. The panel comes in three densities: all of
//! it, the shader-heap fix included, has to fit an 860x580 window without
//! looking lost in a maximized one.

use super::parts::{Kind, action, banner, chip, divider, dot, eyebrow, fmt_age, mono, one_line, plural, strong};
use crate::controls::{PresetRail, RailLook, Stop, tactile};
use crate::halftone::{Glyph, HeroMatrix, Mood, icon};
use crate::theme::{
    FONT_BODY, FONT_BODY_SEMI, FONT_MONO, FONT_PIXEL, PLAY_LIP, R_CARD, T_BODY, T_DISPLAY, T_LABEL, T_MICRO, T_SMALL,
    bare_skin, c3, card_style, card_tinted, play_skin,
};
use crate::{App, Message, effective_setting_value};
use deck_core::palette::Palette;
use deck_core::{DeckTab, GAME_EXE_NAME, QualityPreset, Upscaler, UpscalerMode};
use deck_hw::GpuVendor;
use iced::widget::{Column, Space, canvas, column, container, row, text};
use iced::{Alignment, Element, Length, Padding};

/// Row pitch and gaps of the read-out.
#[derive(Clone, Copy)]
struct Density {
    row: f32,
    gap: f32,
    pad: f32,
    compact: bool,
}

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let room = app.viewport();
    let compact = room.height < 660.0 || room.width < 980.0;
    let density = if compact {
        Density { row: 20.0, gap: 9.0, pad: 14.0, compact }
    } else if room.height < 800.0 {
        Density { row: 27.0, gap: 14.0, pad: 20.0, compact }
    } else {
        Density { row: 36.0, gap: 24.0, pad: 26.0, compact }
    };
    row![
        container(stage(app, p, density)).width(Length::FillPortion(13)),
        container(column![readout(app, p, density), launch_key(app, p)].spacing(12)).width(Length::FillPortion(10)),
    ]
    .spacing(14)
    .height(Length::Fill)
    .into()
}

fn stage(app: &App, p: Palette, density: Density) -> Element<'_, Message> {
    let running = app.is_game_running();
    let found = app.cfg.has_valid_game_dir();
    let (mood, headline) = match (running, found) {
        (true, _) => (Mood::Running, "RUNNING"),
        (false, true) => (Mood::Ready, "READY"),
        (false, false) => (Mood::Dark, "GAME NOT FOUND"),
    };
    let detail = if running {
        "Changes made now apply on the next launch".to_owned()
    } else if !found {
        format!("Put victory.exe in the folder that holds {GAME_EXE_NAME}")
    } else if app.active_saves.exists {
        let slots = plural(app.active_saves.slots, "save slot");
        match app.active_saves.newest_unix {
            Some(at) => format!("{slots} · last saved {}", fmt_age(at, deck_rpc::unix_now())),
            None => slots,
        }
    } else {
        "No saves yet".to_owned()
    };

    let is_native = effective_setting_value(&app.cfg, "renderer", "default").eq_ignore_ascii_case("native");
    let mut badges = row![].spacing(6).align_y(Alignment::Center);
    if is_native {
        badges = badges.push(chip(p, p.amber, "NATIVE"));
    }
    badges = badges.push(chip(p, p.ink_3, app.running_tag()));
    let header = row![
        column![
            text(headline).size(T_DISPLAY).line_height(1.0).font(FONT_PIXEL).color(c3(p.ink_1)),
            mono(p, detail),
        ]
        .spacing(6)
        .width(Length::Fill),
        badges,
    ]
    .spacing(12)
    .align_y(Alignment::Start);

    let mut content = column![
        header,
        canvas(HeroMatrix { palette: p, mood, kick: app.hero_kick, awake: app.awake() })
            .width(Length::Fill)
            .height(Length::Fill),
    ]
    .spacing(12);

    if let Some(tag) = &app.pending_restart_tag {
        let label = if running { format!("{tag} is staged; close the game to apply it") } else { format!("{tag} is ready") };
        let button = action(p, Kind::Partner, "Restart", (!running).then_some(Message::RestartApp)).height(28);
        content = content.push(banner(p, p.partner_soft, Glyph::Check, label, button));
    } else if let Some(rel) = &app.available_update {
        let button = action(p, Kind::Tinted(p.partner_soft), "View", Some(Message::SwitchTab(DeckTab::Downloads)));
        content = content.push(banner(p, p.partner_soft, Glyph::ArrowRight, format!("{} is out", rel.tag), button.height(28)));
    }

    let custom = app.cfg.preset == QualityPreset::Custom;
    let mut caption = row![eyebrow(p, "PRESET"), Space::new().width(Length::Fill)].align_y(Alignment::Center);
    if custom {
        caption = caption.push(chip(p, p.accent, "CUSTOM"));
    }
    content = content.push(
        column![caption.height(20), preset_rail(app, p, density.compact)].spacing(6),
    );

    container(content.padding(20)).width(Length::Fill).height(Length::Fill).style(move |_| card_style(p)).into()
}

/// The four quality presets; none is marked while the setup is a custom mix.
pub fn preset_rail(app: &App, p: Palette, compact: bool) -> PresetRail<'_, Message> {
    let stops = QualityPreset::ALL
        .into_iter()
        .map(|preset| {
            let hint = preset.short_hint();
            let hint = if compact { hint.split(" · ").next().unwrap_or(&hint).to_owned() } else { hint };
            Stop::new(text(preset.label()).size(T_LABEL).font(FONT_PIXEL), Message::SelectPreset(preset))
                .hint(text(hint).size(T_MICRO).font(FONT_MONO))
        })
        .collect();
    PresetRail::new(p, RailLook::Tint, stops, app.cfg.preset.stop()).fill().slot(46.0, 8.0).frame(4.0, R_CARD)
}

fn readout(app: &App, p: Palette, d: Density) -> Element<'_, Message> {
    let edit = tactile(
        p,
        row![text("Edit").size(T_SMALL).font(FONT_BODY_SEMI), icon(Glyph::ChevronRight, 11.0)]
            .spacing(4)
            .align_y(Alignment::Center),
        bare_skin(p, p.ink_1),
    )
    .height(20)
    .padding([0, 6])
    .on_press(Message::SwitchTab(DeckTab::Settings));

    // Any height left over opens up around the dividers.
    let split = || column![Space::new().height(Length::Fill), divider(p), Space::new().height(Length::Fill)].spacing(d.gap);
    let sections: Column<'_, Message> = column![
        system(app, p, d),
        split(),
        column![
            row![eyebrow(p, "SETUP"), Space::new().width(Length::Fill), edit].height(20).align_y(Alignment::Center),
            setup(app, p, d),
        ]
        .spacing(d.gap * 0.5),
        split(),
        checks(app, p, d),
    ];
    container(sections)
        .padding([d.pad, 18.0])
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| card_style(p))
        .into()
}

fn system(app: &App, p: Palette, d: Density) -> Element<'_, Message> {
    let line = |label: &'static str, name: String, detail: String| {
        row![
            text(label).size(T_SMALL).font(FONT_MONO).color(c3(p.ink_3)).width(36),
            one_line(strong(p, name)),
            text(detail).size(T_SMALL).font(FONT_MONO).color(c3(p.ink_2)),
        ]
        .spacing(8)
        .height(d.row)
        .align_y(Alignment::Center)
    };
    let hw = &app.hw;
    let unknown = || "unknown".to_owned();
    column![
        eyebrow(p, "THIS PC"),
        Space::new().height(d.gap * 0.5),
        line("GPU", hw.gpu_short(), hw.vram_label().unwrap_or_else(unknown)),
        line("CPU", hw.cpu_short(), plural(hw.logical_cpus, "thread")),
        line("RAM", hw.ram_label().unwrap_or_else(unknown), String::new()),
    ]
    .into()
}

fn setup(app: &App, p: Palette, d: Density) -> Element<'_, Message> {
    let cell = |portion: u16, label: &'static str, value: String| {
        container(column![eyebrow(p, label), one_line(strong(p, value))].spacing(2)).width(Length::FillPortion(portion))
    };
    let value = |key: &str, default: &str| effective_setting_value(&app.cfg, key, default);
    let mode = match app.cfg.upscaler_mode {
        UpscalerMode::UltraPerformance => "Ultra Perf",
        UpscalerMode::Performance => "Perf",
        UpscalerMode::Balanced => "Balanced",
        UpscalerMode::Quality => "Quality",
        UpscalerMode::UltraQuality => "Ultra Qual",
        UpscalerMode::Native => "Native",
    };
    let upscaler = match app.cfg.upscaler {
        Upscaler::Off => "Off".to_owned(),
        on => format!("{} {mode}", on.label()),
    };
    let frame_gen = match app.cfg.frame_gen_mult {
        0 | 1 => "Off".to_owned(),
        n => format!("{n}×"),
    };
    let display = if value("display_mode", "borderless") == "windowed" { "Windowed" } else { "Borderless" };
    let (latency_label, latency_val) = if app.hw.supports_reflex() {
        let reflex = match value("reflex", "on").as_str() {
            "off" => "Off",
            "boost" => "Boost",
            _ => "On",
        };
        ("REFLEX", reflex)
    } else if app.hw.supports_antilag2() {
        let al2 = if value("anti_lag", "off").eq_ignore_ascii_case("on") { "On" } else { "Off" };
        ("ANTI-LAG 2", al2)
    } else {
        let pacer = match value("gpuPacer", "auto").as_str() {
            "off" => "Off",
            "on" => "On",
            _ => "Auto",
        };
        ("PACER", pacer)
    };
    column![
        row![
            cell(5, "PROFILE", app.cfg.console.label().into()),
            cell(4, "OUTPUT", app.cfg.resolution_label()),
            cell(4, "DISPLAY", display.into()),
        ]
        .spacing(8),
        row![
            cell(5, "UPSCALER", upscaler),
            cell(4, "FRAME GEN", frame_gen),
            cell(4, latency_label, latency_val.into()),
        ]
        .spacing(8),
    ]
    .spacing(d.gap)
    .into()
}

/// Files and driver state the launch depends on, as found on this machine.
fn checks(app: &App, p: Palette, d: Density) -> Element<'_, Message> {
    let line = |tint: [f32; 3], name: &'static str, tail: Element<'static, Message>| {
        row![dot(tint), one_line(text(name).size(T_BODY).font(FONT_BODY).color(c3(p.ink_2))), tail]
            .spacing(9)
            .height(d.row)
            .align_y(Alignment::Center)
    };
    let status = |tint: [f32; 3], label: String| -> Element<'static, Message> {
        text(label).size(T_SMALL).font(FONT_MONO).color(c3(tint)).into()
    };
    let component = |name, present: bool| {
        let (tint, label) = if present {
            (p.accent, "installed")
        } else if app.cfg.auto_runtimes {
            (p.amber, "fetched at launch")
        } else {
            (p.partner_soft, "missing")
        };
        line(tint, name, status(tint, label.into()))
    };

    let found = app.cfg.has_valid_game_dir();
    let (tint, label) = if found { (p.accent, "found") } else { (p.partner_soft, "not in this folder") };
    let mut rows = column![
        eyebrow(p, "CHECKS"),
        Space::new().height(d.gap * 0.5),
        line(tint, "Game executable", status(tint, label.into())),
        component("D3D12 Agility SDK", app.checks.agility_ok),
    ];
    match app.cfg.upscaler {
        Upscaler::Dlss | Upscaler::Nis if app.hw.supports_dlss() => {
            rows = rows.push(component("NVIDIA DLSS", app.checks.dlss_ok));
        }
        Upscaler::Fsr => rows = rows.push(component("AMD FSR", app.checks.fsr_ok)),
        Upscaler::Xess => rows = rows.push(component("Intel XeSS", app.checks.xess_ok)),
        Upscaler::Off | Upscaler::Dlss | Upscaler::Nis => {}
    }
    if effective_setting_value(&app.cfg, "renderer", "default").eq_ignore_ascii_case("native") {
        let (ntint, nlabel) = if app.native_embedded {
            (p.accent, "bundled")
        } else if app.checks.native_ok {
            (p.accent, "ready")
        } else {
            (p.amber, "not bundled")
        };
        rows = rows.push(line(ntint, "Native PC renderer", status(ntint, nlabel.into())));
    }
    if app.hw.gpu_vendor == GpuVendor::Nvidia
        && cfg!(target_os = "windows")
        && let Some(mb) = app.hw.nvidia_shader_heap_mb
    {
        rows = rows.push(if app.hw.needs_nv_heap_fix() {
            let label = if app.nv_fix_busy { "Applying…" } else { "Set 2048 MB" };
            let fix = tactile(
                p,
                text(label).size(T_SMALL).font(FONT_BODY_SEMI),
                crate::theme::tinted_skin(p, p.amber),
            )
            .height(20)
            .padding([0, 8])
            .on_press_maybe((!app.nv_fix_busy).then_some(Message::FixNvidiaHeap));
            let tail = row![status(p.amber, format!("{mb} MB")), fix].spacing(8).align_y(Alignment::Center);
            line(p.amber, "Driver shader heap", tail.into())
        } else {
            line(p.accent, "Driver shader heap", status(p.accent, format!("{mb} MB")))
        });
    }
    rows.into()
}

fn launch_key(app: &App, p: Palette) -> Element<'_, Message> {
    let running = app.is_game_running();
    let found = app.cfg.has_valid_game_dir();
    let ready = !running && found && app.installed_exe().is_some();
    let (glyph, label, detail) = if running {
        (Glyph::Running, "RUNNING", "Close the game to launch again")
    } else if ready {
        (Glyph::Play, "PLAY", GAME_EXE_NAME)
    } else if found {
        (Glyph::Alert, "PLAY", "victory.exe is not installed")
    } else {
        (Glyph::Alert, "PLAY", "Game not found in this folder")
    };
    let face = row![
        icon(glyph, 24.0),
        column![
            text(label).size(27).line_height(1.05).font(FONT_PIXEL),
            text(detail).size(T_SMALL).font(FONT_MONO),
        ]
        .spacing(1),
        Space::new().width(Length::Fill),
        if ready { Element::from(icon(Glyph::ArrowRight, 18.0)) } else { Space::new().into() },
    ]
    .spacing(16)
    .align_y(Alignment::Center);

    if running {
        // Lit, but plainly not a button.
        return container(container(face).center_y(Length::Fill))
            .padding([0, 22])
            .width(Length::Fill)
            .height(66)
            .style(move |_| container::Style { text_color: Some(c3(p.accent)), ..card_tinted(p, p.accent) })
            .into();
    }
    container(
        tactile(p, face, play_skin(p))
            .width(Length::Fill)
            .height(66)
            .padding([0, 22])
            .travel(PLAY_LIP)
            .on_enter(Message::KickHero)
            .on_press_maybe(ready.then_some(Message::PlayClicked)),
    )
    .padding(Padding { bottom: PLAY_LIP, ..Padding::ZERO })
    .into()
}
