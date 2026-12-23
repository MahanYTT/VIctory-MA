use crate::halftone::DownloadWave;
use crate::smooth_scroll::smooth_scroll;
use crate::theme::{
    FONT_BODY, FONT_BODY_BOLD, FONT_BODY_SEMI, FONT_MONO, FONT_MONO_BOLD, FONT_PIXEL,
    btn_ghost_anim, btn_partner_anim, btn_seg_anim, c3, c3a, c4, card_style, card_tinted,
};
use crate::{App, Message};
use deck_core::palette::Palette;
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, text};
use iced::{Alignment, Element, Length, Padding};

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let running_tag = app
        .embedded_build
        .as_deref()
        .or(app.installed_tag.as_deref())
        .unwrap_or("Local build");
    let game_running = app.is_game_running();

    let status_headline = if let Some(ref tag) = app.pending_restart_tag {
        format!("Staged ({tag})")
    } else if app.downloading {
        format!("Downloading… {}%", (app.anim.dl_progress * 100.0).round() as u32)
    } else if let Some(ref rel) = app.available_update {
        format!("Update available: {}", rel.tag)
    } else if app.releases.is_empty() {
        "Not checked yet".into()
    } else if deck_updater::parse_release_version(running_tag).is_none()
        || running_tag.ends_with("-dirty")
    {
        "Dev build".into()
    } else {
        "Up to date".into()
    };

    let status_card = container(
        row![
            column![
                text("CURRENT BUILD")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.ink_3)),
                text(running_tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            ]
            .spacing(3),
            Space::new().width(Length::Fill),
            column![
                text("STATUS")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.ink_3)),
                text(status_headline)
                    .size(13)
                    .font(FONT_BODY_SEMI)
                    .color(if app.pending_restart_tag.is_some() || app.available_update.is_some() {
                        c3(p.partner_soft)
                    } else {
                        c3(p.green_soft)
                    }),
            ]
            .spacing(3)
            .align_x(Alignment::End),
        ]
        .align_y(Alignment::Center),
    )
    .padding([14, 18])
    .style(move |_| card_style(p));

    let pct = (app.anim.dl_progress * 100.0).round() as u32;
    let dl_status = if app.downloading {
        format!(
            "{:.1} MB / {:.1} MB · {:.1} MB/s",
            app.dl_bytes as f64 / 1_048_576.0,
            app.dl_total as f64 / 1_048_576.0,
            app.dl_bps / 1_048_576.0
        )
    } else if let Some(ref msg) = app.dl_message {
        msg.clone()
    } else {
        "Checks MahanYTT/VIctory-MA GitHub releases and replaces victory.exe in place.".into()
    };

    let mut action_bar = row![
        mouse_area(
            button(text("Check for Updates").size(12).font(FONT_BODY_BOLD))
                .padding([8, 14])
                .style(btn_ghost_anim(p, app.anim.hover("dl_check")))
                .on_press_maybe(if app.downloading {
                    None
                } else {
                    Some(Message::RefreshReleases)
                }),
        )
        .on_enter(Message::Hover("dl_check", true))
        .on_exit(Message::Hover("dl_check", false)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if let Some(ref tag) = app.pending_restart_tag {
        action_bar = action_bar.push(
            mouse_area(
                button(text(format!("Restart to Apply ({tag})")).size(12).font(FONT_BODY_BOLD))
                    .padding([8, 14])
                    .style(btn_partner_anim(
                        p,
                        app.anim.hover("dl_restart"),
                        app.anim.press("dl_restart"),
                    ))
                    .on_press_maybe(if game_running {
                        None
                    } else {
                        Some(Message::RestartApp)
                    }),
            )
            .on_enter(Message::Hover("dl_restart", true))
            .on_exit(Message::Hover("dl_restart", false))
            .on_release(Message::Press("dl_restart", false)),
        );
    }

    action_bar = action_bar.push(Space::new().width(Length::Fill));

    if app.downloading {
        action_bar = action_bar.push(
            mouse_area(
                button(text("Cancel").size(12).font(FONT_BODY))
                    .padding([8, 16])
                    .style(btn_ghost_anim(p, app.anim.hover("dl_cancel")))
                    .on_press(Message::CancelDownload),
            )
            .on_enter(Message::Hover("dl_cancel", true))
            .on_exit(Message::Hover("dl_cancel", false)),
        );
    }

    let wave_h = if app.downloading { 74.0 } else { 44.0 };
    let mut dl_col = column![
        row![
            column![
                text("SELF-UPDATE · MahanYTT/VIctory-MA")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.green)),
                text(
                    app.latest_release()
                        .map(|r| format!("victory.exe · {}", r.tag))
                        .unwrap_or_else(|| "victory.exe".into())
                )
                .size(18)
                .font(FONT_MONO)
                .color(c3(p.ink_1)),
                text(dl_status)
                    .size(11)
                    .font(FONT_MONO)
                    .color(c3(p.ink_2)),
            ]
            .spacing(4),
            Space::new().width(Length::Fill),
            text(format!("{pct}%"))
                .size(30)
                .font(FONT_MONO_BOLD)
                .color(c3(p.green)),
        ]
        .align_y(Alignment::Start),
        canvas(DownloadWave {
            palette: p,
            progress: app.anim.dl_progress,
            phase: app.anim.phase,
            active: app.downloading,
        })
        .width(Length::Fill)
        .height(wave_h),
        action_bar,
    ]
    .spacing(12);

    if let Some(rel) = app.available_update.as_ref().or_else(|| app.latest_release())
        && !rel.body_summary.is_empty()
    {
        dl_col = dl_col.push(
            container(
                column![
                    text(format!("HIGHLIGHTS · {}", rel.tag))
                        .size(9.5)
                        .font(FONT_MONO_BOLD)
                        .color(c3(p.ink_3)),
                    column(rel.body_summary.iter().map(|line| {
                        text(format!("• {line}"))
                            .size(12)
                            .font(FONT_BODY)
                            .color(c3(p.ink_2))
                            .into()
                    }))
                    .spacing(4),
                ]
                .spacing(6),
            )
            .padding([10, 12])
            .width(Length::Fill)
            .style(move |_| container::Style {
                background: Some(c3a(p.ink_1, 0.03).into()),
                border: iced::Border {
                    color: c4(p.line_subtle),
                    width: 1.0,
                    radius: 8.0.into(),
                },
                ..Default::default()
            }),
        );
    }

    let dl_card = container(dl_col)
        .padding(18)
        .width(Length::Fill)
        .style(move |_| card_tinted(p, p.green, 0.34, 0.04));

    let legal_note = container(
        text(
            "Downloads only victory.exe from GitHub Releases, checks SHA-256 and PE64 headers, backs up saves automatically before swapping, and removes hidden swap files on relaunch."
        )
        .size(11.5)
        .font(FONT_BODY)
        .color(c3(p.ink_3)),
    )
    .padding([11, 14])
    .width(Length::Fill)
    .style(move |_| container::Style {
        background: Some(c3a(p.ink_1, 0.025).into()),
        border: iced::Border {
            color: c4(p.line_subtle),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    });

    let left = column![status_card, dl_card, Space::new().height(Length::Fill), legal_note]
        .spacing(12)
        .width(Length::FillPortion(13))
        .height(Length::Fill);

    let upd_label = if app.downloading {
        "DOWNLOADING..."
    } else if game_running {
        "STAGE UPDATE"
    } else {
        "UPDATE & REPLACE"
    };

    let update_header: Element<'_, Message> = if let Some(ref rel) = app.pending_confirm_update {
        let confirm_lbl = if game_running {
            "CONFIRM & STAGE"
        } else {
            "CONFIRM & RELAUNCH"
        };
        column![
            text("CONFIRM UPDATE")
                .size(10)
                .font(FONT_MONO_BOLD)
                .color(c3(p.partner_soft)),
            text(&rel.tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            text(if game_running {
                "Downloads, verifies SHA-256, backs up saves, and stages this build for next restart."
            } else {
                "Downloads, verifies SHA-256, backs up saves, replaces victory.exe, and relaunches automatically."
            })
            .size(12)
            .font(FONT_BODY)
            .color(c3(p.ink_2)),
            row![
                mouse_area(
                    button(
                        container(text(confirm_lbl).size(15).font(FONT_PIXEL))
                            .width(Length::Fill)
                            .height(Length::Fill)
                            .align_x(iced::alignment::Horizontal::Center)
                            .align_y(iced::alignment::Vertical::Center),
                    )
                    .width(Length::Fill)
                    .height(44)
                    .padding(0)
                    .style(btn_partner_anim(
                        p,
                        app.anim.hover("upd_ok"),
                        app.anim.press("upd_ok"),
                    ))
                    .on_press(Message::ConfirmUpdate),
                )
                .on_enter(Message::Hover("upd_ok", true))
                .on_exit(Message::Hover("upd_ok", false))
                .on_release(Message::Press("upd_ok", false)),
                mouse_area(
                    button(text("Cancel").size(12).font(FONT_BODY))
                        .height(44)
                        .padding([0, 14])
                        .style(btn_ghost_anim(p, app.anim.hover("upd_no")))
                        .on_press(Message::CancelUpdate),
                )
                .on_enter(Message::Hover("upd_no", true))
                .on_exit(Message::Hover("upd_no", false)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(10)
        .into()
    } else if let Some(ref tag) = app.pending_restart_tag {
        column![
            text("UPDATE READY")
                .size(10)
                .font(FONT_MONO_BOLD)
                .color(c3(p.partner_soft)),
            text(tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            text(if game_running {
                "Staged for next launch. Close the game, then restart to apply."
            } else {
                "Downloaded and verified. Restart to switch to the new build."
            })
            .size(12)
            .font(FONT_BODY)
            .color(c3(p.ink_2)),
            mouse_area(
                button(
                    container(text("RESTART TO APPLY").size(16).font(FONT_PIXEL))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(iced::alignment::Horizontal::Center)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .height(46)
                .padding(0)
                .style(btn_partner_anim(
                    p,
                    app.anim.hover("upd_btn"),
                    app.anim.press("upd_btn"),
                ))
                .on_press_maybe(if game_running {
                    None
                } else {
                    Some(Message::RestartApp)
                }),
            )
            .on_enter(Message::Hover("upd_btn", true))
            .on_exit(Message::Hover("upd_btn", false))
            .on_release(Message::Press("upd_btn", false)),
        ]
        .spacing(10)
        .into()
    } else if let Some(ref rel) = app.available_update {
        column![
            row![
                text("NEW VERSION")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.partner_soft)),
                Space::new().width(Length::Fill),
                text(&rel.published_at)
                    .size(10)
                    .font(FONT_MONO)
                    .color(c3(p.ink_3)),
            ],
            text(&rel.tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            mouse_area(
                button(
                    container(text(upd_label).size(16).font(FONT_PIXEL))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(iced::alignment::Horizontal::Center)
                        .align_y(iced::alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .height(46)
                .padding(0)
                .style(btn_partner_anim(
                    p,
                    app.anim.hover("upd_btn"),
                    app.anim.press("upd_btn"),
                ))
                .on_press_maybe(if app.downloading {
                    None
                } else {
                    Some(Message::RequestUpdate(rel.clone()))
                }),
            )
            .on_enter(Message::Hover("upd_btn", true))
            .on_exit(Message::Hover("upd_btn", false))
            .on_release(Message::Press("upd_btn", false)),
        ]
        .spacing(10)
        .into()
    } else if let Some(rel) = app.latest_release() {
        let same_as_running = app.embedded_build.as_deref() == Some(rel.tag.as_str())
            || app.installed_tag.as_deref() == Some(rel.tag.as_str());
        column![
            row![
                text("LATEST RELEASE")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                text(format!(
                    "{} · {:.1} MB",
                    rel.published_at,
                    rel.asset_size as f64 / 1_048_576.0
                ))
                .size(10)
                .font(FONT_MONO)
                .color(c3(p.ink_3)),
            ],
            text(&rel.tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            mouse_area(
                button(
                    container(
                        text(if app.downloading {
                            "DOWNLOADING..."
                        } else if same_as_running {
                            "REINSTALL LATEST"
                        } else {
                            upd_label
                        })
                        .size(16)
                        .font(FONT_PIXEL),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(iced::alignment::Horizontal::Center)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .height(46)
                .padding(0)
                .style(btn_seg_anim(p, true, app.anim.hover("dl_now")))
                .on_press_maybe(if app.downloading {
                    None
                } else {
                    Some(Message::RequestUpdate(rel.clone()))
                }),
            )
            .on_enter(Message::Hover("dl_now", true))
            .on_exit(Message::Hover("dl_now", false)),
        ]
        .spacing(10)
        .into()
    } else {
        column![
            text("RELEASES")
                .size(10)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_3)),
            text("Click Check for Updates to load releases from GitHub.")
                .size(12)
                .font(FONT_BODY)
                .color(c3(p.ink_2)),
        ]
        .spacing(8)
        .into()
    };

    let rb_ids: [&'static str; 16] = [
        "rb_0", "rb_1", "rb_2", "rb_3", "rb_4", "rb_5", "rb_6", "rb_7",
        "rb_8", "rb_9", "rb_10", "rb_11", "rb_12", "rb_13", "rb_14", "rb_15",
    ];
    let older_rows: Vec<Element<'_, Message>> = app
        .releases
        .iter()
        .skip(1)
        .enumerate()
        .map(|(i, rel)| {
            let active = app.installed_tag.as_deref() == Some(rel.tag.as_str())
                || app.embedded_build.as_deref() == Some(rel.tag.as_str());
            let staged = app.pending_restart_tag.as_deref() == Some(rel.tag.as_str());
            let hid = rb_ids[i.min(rb_ids.len() - 1)];
            let action: Element<'_, Message> = if staged {
                text("STAGED")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.partner_soft))
                    .into()
            } else if active {
                text("ACTIVE")
                    .size(10)
                    .font(FONT_MONO_BOLD)
                    .color(c3(p.green))
                    .into()
            } else {
                mouse_area(
                    button(text("Install").size(11).font(FONT_MONO))
                        .padding([6, 11])
                        .style(btn_seg_anim(p, false, app.anim.hover(hid)))
                        .on_press_maybe(if app.downloading {
                            None
                        } else {
                            Some(Message::RequestUpdate(rel.clone()))
                        }),
                )
                .on_enter(Message::Hover(hid, true))
                .on_exit(Message::Hover(hid, false))
                .into()
            };
            container(
                row![
                    column![
                        text(&rel.tag)
                            .size(12)
                            .font(FONT_MONO)
                            .color(if active {
                                c3(p.green_soft)
                            } else {
                                c3(p.ink_1)
                            }),
                        text(format!(
                            "{} · {:.1} MB",
                            rel.published_at,
                            rel.asset_size as f64 / 1_048_576.0
                        ))
                        .size(10)
                        .font(FONT_MONO)
                        .color(c3(p.ink_3)),
                    ]
                    .spacing(2),
                    Space::new().width(Length::Fill),
                    action,
                ]
                .align_y(Alignment::Center),
            )
            .padding([9, 12])
            .style(move |_| container::Style {
                background: Some(c3a(p.ink_1, 0.03).into()),
                border: iced::Border {
                    color: if active {
                        c3a(p.green, 0.42)
                    } else if staged {
                        c3a(p.partner, 0.42)
                    } else {
                        c4(p.line_subtle)
                    },
                    width: 1.0,
                    radius: 9.0.into(),
                },
                ..Default::default()
            })
            .into()
        })
        .collect();

    let older_body: Element<'_, Message> = if older_rows.is_empty() {
        text("No earlier releases loaded yet.")
            .size(12)
            .font(FONT_BODY)
            .color(c3(p.ink_3))
            .into()
    } else {
        // Right gutter keeps scrollbar completely clear of card borders.
        smooth_scroll(
            container(column(older_rows).spacing(7)).padding(Padding {
                top: 0.0,
                right: 14.0,
                bottom: 8.0,
                left: 0.0,
            }),
            p,
            0,
        )
        .height(Length::Fill)
        .into()
    };

    let right = container(
        column![
            update_header,
            text("OLDER VERSIONS")
                .size(10)
                .font(FONT_MONO_BOLD)
                .color(c3(p.ink_3)),
            older_body,
        ]
        .spacing(12),
    )
    .padding(Padding {
        top: 18.0,
        right: 10.0,
        bottom: 12.0,
        left: 18.0,
    })
    .width(Length::FillPortion(10))
    .height(Length::Fill)
    .style(move |_| card_style(p));

    row![left, right]
        .spacing(14)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
