use crate::anim::lerp_rgb;
use crate::halftone::{FpsArc, HeroMatrix, PresetRail, VramBar};
use crate::theme::{
    FONT_BODY, FONT_MONO, FONT_PIXEL, btn_alert_anim, btn_ghost_anim, btn_play_anim,
    btn_preset_clear, c3, c3a, card_style, dock_style,
};
use crate::{App, Message};
use deck_core::QualityPreset;
use deck_core::palette::Palette;
use deck_fps::{FitStatus, estimate};
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, stack, text};
use iced::{Alignment, Element, Length, Padding};

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let est = estimate(&app.hw, &app.cfg);
    let warn = est.fit == FitStatus::Overflow;
    let pulse = 0.5 + 0.5 * (app.anim.phase * 1.4).sin();

    let update_chip: Element<'_, Message> = if let Some(ref rel) = app.available_update {
        mouse_area(
            button(
                text(format!("Update: {} →", rel.tag))
                    .size(11)
                    .font(FONT_MONO),
            )
            .padding([6, 12])
            .style(btn_alert_anim(p, true, app.anim.hover("upd_chip")))
            .on_press(Message::SwitchTab(deck_core::DeckTab::Downloads)),
        )
        .on_enter(Message::Hover("upd_chip", true))
        .on_exit(Message::Hover("upd_chip", false))
        .into()
    } else {
        Space::new().into()
    };

    let preset_ids = ["preset_0", "preset_1", "preset_2", "preset_3"];
    let preset_buttons = row(QualityPreset::ALL.into_iter().enumerate().map(|(i, preset)| {
        let active = app.cfg.preset == preset;
        let id = preset_ids[i];
        let h = app.anim.hover(id);
        mouse_area(
            button(
                column![
                    text(preset.label())
                        .size(14)
                        .font(FONT_PIXEL)
                        .color(c3(if active { p.green } else { lerp_rgb(p.ink_2, p.ink_1, h) })),
                    text(preset.short_hint())
                        .size(9)
                        .font(FONT_MONO)
                        .color(c3(if active { p.green_soft } else { lerp_rgb(p.ink_3, p.ink_2, h) })),
                ]
                .align_x(Alignment::Center)
                .spacing(1),
            )
            .width(Length::Fill)
            .padding([8, 4])
            .style(btn_preset_clear(p, active, h))
            .on_press(Message::SelectPreset(preset)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(6)
    .padding(5);

    let preset_bar = container(
        stack![
            canvas(PresetRail {
                palette: p,
                pos: app.anim.preset_pos,
                visible: app.cfg.preset != QualityPreset::Custom,
            })
            .width(Length::Fill)
            .height(54),
            preset_buttons,
        ],
    )
    .style(move |_| dock_style(p));

    let stage_overlay = column![
        row![
            column![
                text("XBOX SERIES")
                    .size(34)
                    .font(FONT_PIXEL)
                    .color(c3(p.ink_1)),
                text("ON PC")
                    .size(34)
                    .font(FONT_PIXEL)
                    .color(c3(p.green)),
            ]
            .spacing(0),
            Space::new().width(Length::Fill),
            update_chip,
        ]
        .align_y(Alignment::Start),
        Space::new().height(Length::Fill),
        preset_bar,
    ]
    .padding(18)
    .width(Length::Fill)
    .height(Length::Fill);

    let stage = container(
        stack![
            canvas(HeroMatrix {
                palette: p,
                phase: app.anim.phase,
                intensity: if app.cfg.has_valid_game_dir() { 1.0 } else { 0.78 },
                warn_mix: app.anim.warn_mix,
            })
            .width(Length::Fill)
            .height(Length::Fill),
            stage_overlay,
        ],
    )
    .width(Length::FillPortion(15))
    .height(Length::Fill)
    .style(move |_| card_style(p));

    // Action row: equal height cards with smooth hover transitions.
    let mut action_row = row![].spacing(8);
    if !app.cfg.has_valid_game_dir() {
        action_row = action_row.push(
            mouse_area(
                button(
                    column![
                        text("Pick Game Folder").size(12).font(FONT_BODY),
                        text("Choose your dump folder")
                            .size(10)
                            .font(FONT_MONO)
                            .color(c3(p.ink_3)),
                    ]
                    .spacing(2),
                )
                .width(Length::Fill)
                .height(58)
                .padding([10, 12])
                .style(btn_ghost_anim(p, app.anim.hover("pick_dir")))
                .on_press(Message::PickGameFolder),
            )
            .on_enter(Message::Hover("pick_dir", true))
            .on_exit(Message::Hover("pick_dir", false)),
        );
    } else {
        action_row = action_row.push(
            container(
                column![
                    text(app.hw.gpu_name.as_str())
                        .size(12)
                        .font(FONT_BODY)
                        .color(c3(p.ink_1)),
                    text(format!(
                        "{} · {} · {}",
                        app.cfg.console.label(),
                        app.cfg.upscaler.label(),
                        app.cfg.resolution_label()
                    ))
                    .size(10)
                    .font(FONT_MONO)
                    .color(c3(p.ink_3)),
                ]
                .spacing(2),
            )
            .width(Length::Fill)
            .height(58)
            .padding([10, 12])
            .style(move |_| container::Style {
                background: Some(c3a(p.ink_1, 0.03).into()),
                border: iced::Border {
                    color: crate::theme::c4(p.line_subtle),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            }),
        );
    }

    if app.hw.needs_nv_heap_fix() {
        action_row = action_row.push(
            mouse_area(
                button(
                    column![
                        text("Fix NV Heap (2 GB)").size(12).font(FONT_BODY),
                        text("One-time click →").size(10).font(FONT_MONO),
                    ]
                    .spacing(2),
                )
                .width(Length::Fill)
                .height(58)
                .padding([10, 12])
                .style(btn_alert_anim(p, true, app.anim.hover("nv_fix")))
                .on_press(Message::FixNvidiaHeap),
            )
            .on_enter(Message::Hover("nv_fix", true))
            .on_exit(Message::Hover("nv_fix", false)),
        );
    }

    // Smooth rolling integer numbers from AnimState!
    let b_lo = app.anim.base_low.round() as u32;
    let b_hi = app.anim.base_high.round() as u32;
    let s_lo = app.anim.shown_low.round() as u32;
    let s_hi = app.anim.shown_high.round() as u32;
    let accent_num = c3(lerp_rgb(p.green, p.partner, app.anim.warn_mix));

    let fps_card = container(
        column![
            row![
                text("ESTIMATED SPEED")
                    .size(10)
                    .font(FONT_MONO)
                    .color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                text(est.fit.mood_label(est.shown_mid()))
                    .size(11)
                    .font(FONT_MONO)
                    .color(accent_num),
            ],
            Space::new().height(Length::Fill),
            row![
                canvas(FpsArc {
                    palette: p,
                    fps: app.anim.fps_mid,
                    warn_mix: app.anim.warn_mix,
                })
                .width(114)
                .height(114),
                column![
                    row![
                        text(format!("{b_lo}-{b_hi}"))
                            .size(21)
                            .font(FONT_MONO)
                            .color(c3(p.ink_1)),
                        text(" REAL → ")
                            .size(10)
                            .font(FONT_MONO)
                            .color(c3(p.ink_3)),
                        text(format!("{s_lo}-{s_hi}"))
                            .size(21)
                            .font(FONT_MONO)
                            .color(accent_num),
                    ]
                    .align_y(Alignment::Center),
                    text(est.summary)
                        .size(12.5)
                        .font(FONT_BODY)
                        .color(c3(p.ink_2)),
                ]
                .spacing(7)
                .width(Length::Fill),
            ]
            .spacing(16)
            .align_y(Alignment::Center),
            Space::new().height(Length::Fill),
            column![
                row![
                    text(format!("VIDEO MEMORY ({})", app.cfg.console.label().to_uppercase()))
                        .size(10)
                        .font(FONT_MONO)
                        .color(c3(p.ink_3)),
                    Space::new().width(Length::Fill),
                    text(format!(
                        "{:.1} / {:.1} GB · {}",
                        est.vram_used_mb as f32 / 1024.0,
                        est.vram_budget_mb as f32 / 1024.0,
                        est.fit.label()
                    ))
                    .size(10)
                    .font(FONT_MONO)
                    .color(if warn { c3(p.partner_soft) } else { c3(p.green_soft) }),
                ],
                canvas(VramBar {
                    palette: p,
                    ratio: app.anim.vram_ratio,
                    warn_mix: app.anim.warn_mix,
                })
                .width(Length::Fill)
                .height(11),
            ]
            .spacing(6),
            action_row,
        ]
        .spacing(12),
    )
    .padding(18)
    .width(Length::Fill)
    .height(Length::Fill)
    .style(move |_| card_style(p));

    let play_sub = if app.installed_exe().is_some() {
        app.installed_tag
            .as_deref()
            .unwrap_or("victory.exe ready")
            .to_string()
    } else {
        "Downloads engine first".into()
    };

    let play_hover = app.anim.hover("play_cta");
    let play_press = app.anim.press("play_cta");
    let play_btn = mouse_area(
        button(
            row![
                text("▶").size(22).font(FONT_MONO),
                column![
                    text("PLAY").size(28).font(FONT_PIXEL),
                    text(play_sub).size(10).font(FONT_MONO),
                ]
                .spacing(0),
                Space::new().width(Length::Fill),
                text(if app.installed_exe().is_some() { "START →" } else { "SETUP →" })
                    .size(11)
                    .font(FONT_MONO),
            ]
            .spacing(14)
            .align_y(Alignment::Center)
            .padding([4, 6]),
        )
        .width(Length::Fill)
        .height(68)
        .padding(Padding::from([0, 18]))
        .style(btn_play_anim(p, play_hover, play_press, pulse))
        .on_press(Message::PlayClicked),
    )
    .on_enter(Message::Hover("play_cta", true))
    .on_exit(Message::Hover("play_cta", false))
    .on_release(Message::Press("play_cta", false));

    let right_col = column![fps_card, play_btn]
        .spacing(14)
        .width(Length::FillPortion(10))
        .height(Length::Fill);

    row![stage, right_col]
        .spacing(16)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
