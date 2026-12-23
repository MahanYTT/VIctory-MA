use crate::anim::lerp_rgb;
use crate::halftone::{HeroMatrix, PresetRail};
use crate::theme::{
    FONT_BODY, FONT_BODY_BOLD, FONT_BODY_SEMI, FONT_MONO, FONT_MONO_BOLD, FONT_PIXEL,
    btn_alert_anim, btn_ghost_anim, btn_partner_anim, btn_play_anim, btn_preset_clear, c3, c3a,
    c4, card_style, dock_style, tag_tinted,
};
use crate::{App, Message};
use deck_core::palette::Palette;
use deck_core::{DeckTab, GAME_EXE_NAME, QualityPreset, Upscaler};
use deck_hw::GpuVendor;
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, stack, text};
use iced::{Alignment, Border, Element, Length, Padding};

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let pulse = 0.5 + 0.5 * (app.anim.phase * 1.4).sin();
    let has_game = app.cfg.has_valid_game_dir();
    let is_running = app.is_game_running();
    let fg_shown = app.cfg.frame_gen_mult.clamp(1, 4);
    let is_custom = app.cfg.preset == QualityPreset::Custom;

    let build_label = app
        .embedded_build
        .as_deref()
        .or(app.installed_tag.as_deref())
        .unwrap_or("Local build");

    let top_chip: Element<'_, Message> = if let Some(ref tag) = app.pending_restart_tag {
        mouse_area(
            button(
                text(format!("Restart to apply {tag} →"))
                    .size(11)
                    .font(FONT_MONO),
            )
            .padding([6, 12])
            .style(btn_partner_anim(
                p,
                app.anim.hover("restart_chip"),
                app.anim.press("restart_chip"),
            ))
            .on_press(Message::RestartApp),
        )
        .on_enter(Message::Hover("restart_chip", true))
        .on_exit(Message::Hover("restart_chip", false))
        .on_release(Message::Press("restart_chip", false))
        .into()
    } else if let Some(ref rel) = app.available_update {
        mouse_area(
            button(
                text(format!("Update {} →", rel.tag))
                    .size(11)
                    .font(FONT_MONO),
            )
            .padding([6, 12])
            .style(btn_alert_anim(p, true, app.anim.hover("upd_chip")))
            .on_press(Message::SwitchTab(DeckTab::Downloads)),
        )
        .on_enter(Message::Hover("upd_chip", true))
        .on_exit(Message::Hover("upd_chip", false))
        .into()
    } else {
        container(
            text(build_label)
                .size(11)
                .font(FONT_MONO)
                .color(c3(p.ink_3)),
        )
        .padding([4, 10])
        .style(move |_| tag_tinted(p.ink_3, 0.08, 0.22))
        .into()
    };

    // Preset header cleanly indicates CUSTOM instead of leaving an old preset highlighted.
    let mut preset_hdr = row![
        text("PRESET")
            .size(10)
            .font(FONT_MONO_BOLD)
            .color(c3(p.ink_3)),
        Space::new().width(Length::Fill),
    ]
    .align_y(Alignment::Center);
    if is_custom {
        preset_hdr = preset_hdr.push(
            container(
                text("CUSTOM")
                    .size(9.5)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.green_soft)),
            )
            .padding([2, 8])
            .style(move |_| tag_tinted(p.green, 0.14, 0.42)),
        );
    }

    let preset_ids = ["preset_0", "preset_1", "preset_2", "preset_3"];
    let preset_buttons = row(QualityPreset::ALL.into_iter().enumerate().map(|(i, preset)| {
        let active = app.cfg.preset == preset;
        let id = preset_ids[i];
        let h = app.anim.hover(id);
        mouse_area(
            button(
                container(
                    column![
                        text(preset.label())
                            .size(13.5)
                            .font(FONT_PIXEL)
                            .color(c3(if active {
                                p.green
                            } else {
                                lerp_rgb(p.ink_2, p.ink_1, h)
                            })),
                        text(preset.short_hint())
                            .size(9.5)
                            .font(FONT_MONO)
                            .color(c3(if active {
                                p.green_soft
                            } else {
                                lerp_rgb(p.ink_3, p.ink_2, h)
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
            .height(44)
            .padding([0, 4])
            .style(btn_preset_clear(p, active, h))
            .on_press(Message::SelectPreset(preset)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(6)
    .padding(5)
    .width(Length::Fill)
    .height(54)
    .align_y(Alignment::Center);

    let preset_bar = container(stack![
        canvas(PresetRail {
            palette: p,
            pos: app.anim.preset_pos,
            visible: !is_custom,
        })
        .width(Length::Fill)
        .height(54),
        preset_buttons,
    ])
    .width(Length::Fill)
    .height(54)
    .style(move |_| dock_style(p));

    let save_chip_txt = if app.active_saves.exists {
        format!(
            "{} save {}",
            app.active_saves.slots,
            if app.active_saves.slots == 1 { "slot" } else { "slots" }
        )
    } else {
        "No saves yet".into()
    };

    let stage_status_row = row![
        status_pill(
            p,
            if is_running {
                p.green
            } else if has_game {
                p.green_soft
            } else {
                p.partner
            },
            if is_running {
                "GAME RUNNING"
            } else if has_game {
                "READY TO LAUNCH"
            } else {
                "GAME EXE MISSING"
            },
        ),
        status_pill(p, p.ink_3, &save_chip_txt),
        Space::new().width(Length::Fill),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let stage_overlay = column![
        row![
            column![
                text("NATIVE WINDOWS RUNTIME")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.green)),
                text("VIctory-MA")
                    .size(34)
                    .font(FONT_PIXEL)
                    .color(c3(p.ink_1)),
            ]
            .spacing(2),
            Space::new().width(Length::Fill),
            top_chip,
        ]
        .align_y(Alignment::Start),
        Space::new().height(Length::Fill),
        stage_status_row,
        Space::new().height(10),
        column![preset_hdr, preset_bar].spacing(7),
    ]
    .padding(20)
    .width(Length::Fill)
    .height(Length::Fill);

    let stage = container(stack![
        canvas(HeroMatrix {
            palette: p,
            phase: app.anim.phase,
            intensity: if is_running {
                0.38
            } else if has_game {
                0.78
            } else {
                0.55
            },
        })
        .width(Length::Fill)
        .height(Length::Fill),
        stage_overlay,
    ])
    .width(Length::FillPortion(13))
    .height(Length::Fill)
    .style(move |_| card_style(p));

    // ---- Right Column: 100% real hardware, active setup, runtime checks, PLAY CTA ----
    let pc_card = container(
        column![
            text("THIS PC")
                .size(10)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_3)),
            row![
                text(app.hw.gpu_name.as_str())
                    .size(14)
                    .font(FONT_BODY_BOLD)
                    .color(c3(p.ink_1)),
                Space::new().width(Length::Fill),
                text(format!("{:.1} GB VRAM", app.hw.vram_gb()))
                    .size(11)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.green_soft)),
            ]
            .align_y(Alignment::Center),
            row![
                text(app.hw.cpu_brand.as_str())
                    .size(12)
                    .font(FONT_BODY)
                    .color(c3(p.ink_2)),
                Space::new().width(Length::Fill),
                text(format!(
                    "{}T · {:.0} GB RAM",
                    app.hw.logical_cpus,
                    app.hw.ram_mb as f32 / 1024.0
                ))
                .size(11)
                .font(FONT_MONO)
                .color(c3(p.ink_3)),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(7),
    )
    .padding([14, 16])
    .width(Length::Fill)
    .style(move |_| card_style(p));

    let fg_text = if fg_shown > 1 {
        format!("{fg_shown}× FG")
    } else {
        "Off".into()
    };
    let mode_short = match app.cfg.upscaler_mode {
        deck_core::UpscalerMode::UltraPerformance => "Ultra Perf",
        deck_core::UpscalerMode::Performance => "Perf",
        deck_core::UpscalerMode::Balanced => "Balanced",
        deck_core::UpscalerMode::Quality => "Quality",
        deck_core::UpscalerMode::UltraQuality => "Ultra Qual",
        deck_core::UpscalerMode::Native => "Native",
    };
    let upscaler_txt = if app.cfg.upscaler == Upscaler::Off {
        "Title TAAU".into()
    } else {
        format!("{} · {mode_short}", app.cfg.upscaler.label())
    };
    let display_txt = app
        .cfg
        .extra_ini
        .get("display_mode")
        .map(|s| {
            if s.eq_ignore_ascii_case("windowed") {
                "Windowed"
            } else {
                "Borderless"
            }
        })
        .unwrap_or("Borderless");
    let reflex_txt = app
        .cfg
        .extra_ini
        .get("reflex")
        .map(|s| match s.trim().to_ascii_lowercase().as_str() {
            "off" => "Off",
            "boost" => "Boost",
            _ => "On",
        })
        .unwrap_or("On");

    let setup_card = container(
        column![
            row![
                text("ACTIVE SETUP")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                mouse_area(
                    button(text("Edit →").size(11).font(FONT_MONO))
                        .padding([3, 9])
                        .style(btn_ghost_anim(p, app.anim.hover("play_edit")))
                        .on_press(Message::SwitchTab(DeckTab::Settings)),
                )
                .on_enter(Message::Hover("play_edit", true))
                .on_exit(Message::Hover("play_edit", false)),
            ]
            .align_y(Alignment::Center),
            row![
                setup_cell(p, "PROFILE", app.cfg.console.label().into()),
                setup_cell(p, "RESOLUTION", app.cfg.resolution_label()),
                setup_cell(p, "DISPLAY", display_txt.into()),
            ]
            .spacing(8),
            row![
                setup_cell(p, "UPSCALER", upscaler_txt),
                setup_cell(p, "FRAME GEN", fg_text),
                setup_cell(p, "REFLEX", reflex_txt.into()),
            ]
            .spacing(8),
        ]
        .spacing(9),
    )
    .padding([14, 16])
    .width(Length::Fill)
    .style(move |_| card_style(p));

    // Real filesystem & driver checks (zero guesses).
    let (upscaler_lbl, upscaler_ready) = match app.cfg.upscaler {
        Upscaler::Dlss | Upscaler::Nis => ("DLSS / Streamline", app.checks.dlss_ok),
        Upscaler::Fsr => ("AMD FSR", app.checks.fsr_ok),
        Upscaler::Xess => ("Intel XeSS", app.checks.xess_ok),
        Upscaler::Off => ("Upscaler SDK", true),
    };
    let mut check_rows = column![
        text("RUNTIME CHECKS")
            .size(10)
            .font(FONT_MONO_BOLD)
            .color(c3(p.ink_3)),
        check_line(
            p,
            "Game executable",
            if has_game {
                GAME_EXE_NAME
            } else {
                "Place victory.exe beside game"
            },
            has_game,
            false,
        ),
        check_line(
            p,
            "DirectX 12 Agility SDK",
            if app.checks.agility_ok {
                "Installed"
            } else if app.cfg.auto_runtimes {
                "Auto-fetch on launch"
            } else {
                "Missing"
            },
            app.checks.agility_ok,
            !app.checks.agility_ok && app.cfg.auto_runtimes,
        ),
    ]
    .spacing(7);

    if app.cfg.upscaler != Upscaler::Off {
        check_rows = check_rows.push(check_line(
            p,
            upscaler_lbl,
            if upscaler_ready {
                "Installed"
            } else if app.cfg.auto_runtimes {
                "Auto-fetch on launch"
            } else {
                "Missing"
            },
            upscaler_ready,
            !upscaler_ready && app.cfg.auto_runtimes,
        ));
    }

    if app.hw.gpu_vendor == GpuVendor::Nvidia && cfg!(target_os = "windows") {
        if app.hw.needs_nv_heap_fix() {
            let mb = app.hw.nvidia_shader_heap_mb.unwrap_or(512);
            check_rows = check_rows.push(
                row![
                    dot(p.amber),
                    text("NVIDIA shader heap")
                        .size(12)
                        .font(FONT_BODY)
                        .color(c3(p.ink_2)),
                    Space::new().width(Length::Fill),
                    mouse_area(
                        button(
                            text(if app.nv_fix_busy {
                                "Applying..."
                            } else {
                                "Fix (2 GB)"
                            })
                            .size(10.5)
                            .font(FONT_MONO_BOLD),
                        )
                        .padding([3, 10])
                        .style(btn_alert_anim(p, true, app.anim.hover("nv_fix")))
                        .on_press_maybe(if app.nv_fix_busy {
                            None
                        } else {
                            Some(Message::FixNvidiaHeap)
                        }),
                    )
                    .on_enter(Message::Hover("nv_fix", true))
                    .on_exit(Message::Hover("nv_fix", false)),
                    text(format!("{mb} MB"))
                        .size(11)
                        .font(FONT_MONO)
                        .color(c3(p.amber)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        } else if let Some(mb) = app.hw.nvidia_shader_heap_mb {
            check_rows = check_rows.push(check_line(
                p,
                "NVIDIA shader heap",
                &format!("{mb} MB"),
                true,
                false,
            ));
        }
    }

    let checks_card = container(check_rows)
        .padding([14, 16])
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| card_style(p));

    // ---- Primary PLAY CTA ----
    let has_exe = app.installed_exe().is_some();
    let can_play = !is_running && has_exe && has_game;
    let play_sub = if is_running {
        "Close game to change startup options or apply updates".into()
    } else if !has_game {
        format!("Put victory.exe beside {GAME_EXE_NAME}")
    } else {
        format!(
            "{} · {} · {}",
            app.cfg.console.label(),
            app.cfg.resolution_label(),
            app.cfg.upscaler.label()
        )
    };
    let play_title = if is_running { "RUNNING" } else { "PLAY" };
    let play_right = if is_running {
        "ACTIVE"
    } else if can_play {
        "START →"
    } else {
        "WAITING"
    };

    let play_btn = mouse_area(
        button(
            row![
                text(if is_running { "●" } else { "▶" })
                    .size(20)
                    .font(FONT_MONO),
                column![
                    text(play_title).size(26).font(FONT_PIXEL),
                    text(play_sub).size(10.5).font(FONT_MONO),
                ]
                .spacing(0),
                Space::new().width(Length::Fill),
                text(play_right).size(11).font(FONT_MONO_BOLD),
            ]
            .spacing(14)
            .align_y(Alignment::Center)
            .padding([2, 4]),
        )
        .width(Length::Fill)
        .height(66)
        .padding(Padding::from([0, 18]))
        .style(btn_play_anim(
            p,
            app.anim.hover("play_cta"),
            app.anim.press("play_cta"),
            pulse,
        ))
        .on_press_maybe(if can_play {
            Some(Message::PlayClicked)
        } else {
            None
        }),
    )
    .on_enter(Message::Hover("play_cta", true))
    .on_exit(Message::Hover("play_cta", false))
    .on_release(Message::Press("play_cta", false));

    let mut right_col = column![pc_card, setup_card, checks_card].spacing(10);
    if let Some(ref tag) = app.pending_restart_tag {
        right_col = right_col.push(
            mouse_area(
                button(
                    row![
                        text(format!("RESTART TO APPLY ({tag})"))
                            .size(14)
                            .font(FONT_PIXEL),
                        Space::new().width(Length::Fill),
                        text("RESTART →").size(10).font(FONT_MONO_BOLD),
                    ]
                    .align_y(Alignment::Center)
                    .padding([2, 4]),
                )
                .width(Length::Fill)
                .height(42)
                .padding(Padding::from([0, 16]))
                .style(btn_partner_anim(
                    p,
                    app.anim.hover("play_restart"),
                    app.anim.press("play_restart"),
                ))
                .on_press_maybe(if is_running {
                    None
                } else {
                    Some(Message::RestartApp)
                }),
            )
            .on_enter(Message::Hover("play_restart", true))
            .on_exit(Message::Hover("play_restart", false))
            .on_release(Message::Press("play_restart", false)),
        );
    }
    right_col = right_col.push(play_btn);

    row![
        stage,
        right_col.width(Length::FillPortion(10)).height(Length::Fill),
    ]
    .spacing(14)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn setup_cell<'a>(p: Palette, label: &'static str, value: String) -> Element<'a, Message> {
    container(
        column![
            text(label).size(9.5).font(FONT_MONO).color(c3(p.ink_3)),
            text(value)
                .size(12.5)
                .font(FONT_BODY_SEMI)
                .color(c3(p.ink_1)),
        ]
        .spacing(2),
    )
    .width(Length::Fill)
    .padding([8, 10])
    .style(move |_| container::Style {
        background: Some(c3a(p.ink_1, 0.03).into()),
        border: Border {
            color: c4(p.line_subtle),
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    })
    .into()
}

fn status_pill<'a>(p: Palette, tint: [f32; 3], label: &str) -> Element<'a, Message> {
    container(
        row![
            dot(tint),
            text(label.to_string())
                .size(10)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_1)),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    )
    .padding([5, 10])
    .style(move |_| container::Style {
        background: Some(c3a(p.bg_void, 0.65).into()),
        border: Border {
            color: c3a(tint, 0.32),
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    })
    .into()
}

fn dot<'a>(color: [f32; 3]) -> Element<'a, Message> {
    container(Space::new().width(6).height(6))
        .style(move |_| container::Style {
            background: Some(c3(color).into()),
            border: Border {
                radius: 3.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

fn check_line<'a>(
    p: Palette,
    name: &'static str,
    status: &str,
    ok: bool,
    warn: bool,
) -> Element<'a, Message> {
    let col = if ok {
        p.green
    } else if warn {
        p.amber
    } else {
        p.partner
    };
    let txt_col = if ok {
        p.green_soft
    } else if warn {
        p.amber
    } else {
        p.partner_soft
    };
    row![
        dot(col),
        text(name).size(12).font(FONT_BODY).color(c3(p.ink_2)),
        Space::new().width(Length::Fill),
        text(status.to_string())
            .size(11)
            .font(FONT_MONO)
            .color(c3(txt_col)),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}
