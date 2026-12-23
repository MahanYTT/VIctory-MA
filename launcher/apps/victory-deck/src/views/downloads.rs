use crate::halftone::DownloadWave;
use crate::smooth_scroll::smooth_scroll;
use crate::theme::{
    FONT_BODY, FONT_MONO, FONT_PIXEL, btn_ghost_anim, btn_partner_anim, btn_seg_anim, c3, c3a,
    card_style, card_tinted,
};
use crate::{App, Message};
use deck_core::palette::Palette;
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, text};
use iced::{Alignment, Element, Length};

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let step1_done = app.cfg.has_valid_game_dir();
    let step2_done = app.installed_exe().is_some();

    let steps = row![
        step_card(p, "1", "Pick Game", if step1_done { "Folder found" } else { "Find your dump" }, step1_done),
        step_card(p, "2", "Get Engine", if app.downloading { "Downloading..." } else if step2_done { "Ready" } else { "From GitHub" }, step2_done),
        step_card(p, "3", "Tap Play", if step1_done && step2_done { "All set" } else { "Almost ready" }, step1_done && step2_done),
    ]
    .spacing(10);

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
    } else if step2_done {
        format!(
            "Installed: {}",
            app.installed_tag.as_deref().unwrap_or("victory.exe")
        )
    } else {
        "Downloads open-source victory.exe from MahanYTT/VIctory-MA".into()
    };

    let dl_card = container(
        column![
            row![
                column![
                    text("GITHUB · MahanYTT/VIctory-MA")
                        .size(10)
                        .font(FONT_MONO)
                        .color(c3(p.green)),
                    text(
                        app.latest_release()
                            .map(|r| format!("victory.exe · {}", r.tag))
                            .unwrap_or_else(|| "victory.exe".into())
                    )
                    .size(19)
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
                    .size(34)
                    .font(FONT_MONO)
                    .color(c3(p.green)),
            ]
            .align_y(Alignment::Start),
            canvas(DownloadWave {
                palette: p,
                progress: app.anim.dl_progress,
                phase: app.anim.phase,
            })
            .width(Length::Fill)
            .height(94),
            row![
                mouse_area(
                    button(text("Pick Game Folder").size(12).font(FONT_BODY))
                        .padding([8, 14])
                        .style(btn_ghost_anim(p, app.anim.hover("dl_pick")))
                        .on_press(Message::PickGameFolder),
                )
                .on_enter(Message::Hover("dl_pick", true))
                .on_exit(Message::Hover("dl_pick", false)),
                mouse_area(
                    button(text("Check GitHub").size(12).font(FONT_BODY))
                        .padding([8, 14])
                        .style(btn_ghost_anim(p, app.anim.hover("dl_check")))
                        .on_press(Message::RefreshReleases),
                )
                .on_enter(Message::Hover("dl_check", true))
                .on_exit(Message::Hover("dl_check", false)),
                Space::new().width(Length::Fill),
                if app.downloading {
                    Element::from(
                        mouse_area(
                            button(text("Pause").size(12).font(FONT_BODY))
                                .padding([8, 16])
                                .style(btn_ghost_anim(p, app.anim.hover("dl_pause")))
                                .on_press(Message::CancelDownload),
                        )
                        .on_enter(Message::Hover("dl_pause", true))
                        .on_exit(Message::Hover("dl_pause", false)),
                    )
                } else {
                    Space::new().into()
                },
            ]
            .spacing(8),
        ]
        .spacing(12),
    )
    .padding(18)
    .style(move |_| card_tinted(p, p.green, 0.34, 0.04));

    let legal_note = container(
        text("Only open-source victory.exe is downloaded from GitHub. Never game dumps or third-party archives. Previous builds stay backed up as victory.exe.bak.")
            .size(11)
            .font(FONT_BODY)
            .color(c3(p.ink_3)),
    )
    .padding([10, 12])
    .style(move |_| container::Style {
        background: Some(c3a(p.ink_1, 0.025).into()),
        border: iced::Border {
            color: crate::theme::c4(p.line_subtle),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    });

    let left = column![steps, dl_card, legal_note]
        .spacing(12)
        .width(Length::FillPortion(13));

    let update_header = if let Some(ref rel) = app.available_update {
        column![
            row![
                text("NEW VERSION").size(10).font(FONT_MONO).color(c3(p.partner_soft)),
                Space::new().width(Length::Fill),
                text(&rel.published_at).size(10).font(FONT_MONO).color(c3(p.ink_3)),
            ],
            text(&rel.tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            column(
                rel.body_summary
                    .iter()
                    .map(|l| text(format!("• {l}")).size(12).font(FONT_BODY).color(c3(p.ink_2)).into()),
            )
            .spacing(4),
            mouse_area(
                button(
                    container(
                        text(if app.downloading { "DOWNLOADING..." } else { "UPDATE & KEEP SAVES" })
                            .size(17)
                            .font(FONT_PIXEL),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(iced::alignment::Horizontal::Center)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .height(48)
                .padding(0)
                .style(btn_partner_anim(p, app.anim.hover("upd_btn"), app.anim.press("upd_btn")))
                .on_press_maybe(if app.downloading { None } else { Some(Message::StartDownload(rel.clone())) }),
            )
            .on_enter(Message::Hover("upd_btn", true))
            .on_exit(Message::Hover("upd_btn", false))
            .on_release(Message::Press("upd_btn", false)),
        ]
        .spacing(10)
    } else if let Some(rel) = app.latest_release() {
        column![
            text("LATEST RELEASE").size(10).font(FONT_MONO).color(c3(p.ink_3)),
            text(&rel.tag).size(18).font(FONT_MONO).color(c3(p.ink_1)),
            mouse_area(
                button(
                    container(
                        text(if step2_done { "REINSTALL LATEST" } else { "DOWNLOAD NOW" })
                            .size(17)
                            .font(FONT_PIXEL),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(iced::alignment::Horizontal::Center)
                    .align_y(iced::alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .height(48)
                .padding(0)
                .style(btn_seg_anim(p, true, app.anim.hover("dl_now")))
                .on_press_maybe(if app.downloading { None } else { Some(Message::StartDownload(rel.clone())) }),
            )
            .on_enter(Message::Hover("dl_now", true))
            .on_exit(Message::Hover("dl_now", false)),
        ]
        .spacing(10)
    } else {
        column![
            text("RELEASES").size(10).font(FONT_MONO).color(c3(p.ink_3)),
            text("Click Check GitHub to load releases.")
                .size(12)
                .font(FONT_BODY)
                .color(c3(p.ink_2)),
        ]
        .spacing(8)
    };

    let older_list = smooth_scroll(
        column(app.releases.iter().map(|rel| {
            let active = app.installed_tag.as_deref() == Some(rel.tag.as_str());
            container(
                row![
                    column![
                        text(&rel.tag)
                            .size(12)
                            .font(FONT_MONO)
                            .color(if active { c3(p.green_soft) } else { c3(p.ink_1) }),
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
                    if active {
                        text("ACTIVE").size(10).font(FONT_MONO).color(c3(p.green)).into()
                    } else {
                        Element::from(
                            button(text("Use this →").size(11).font(FONT_MONO))
                                .padding([6, 10])
                                .style(btn_seg_anim(p, false, 0.0))
                                .on_press_maybe(if app.downloading {
                                    None
                                } else {
                                    Some(Message::StartDownload(rel.clone()))
                                }),
                        )
                    },
                ]
                .align_y(Alignment::Center),
            )
            .padding([9, 11])
            .style(move |_| container::Style {
                background: Some(c3a(p.ink_1, 0.03).into()),
                border: iced::Border {
                    color: if active {
                        c3a(p.green, 0.4)
                    } else {
                        crate::theme::c4(p.line_subtle)
                    },
                    width: 1.0,
                    radius: 9.0.into(),
                },
                ..Default::default()
            })
            .into()
        }))
        .spacing(7),
        p,
        0,
    )
    .height(Length::Fill);

    let right = container(
        column![
            update_header,
            text("OLDER VERSIONS (1-CLICK)")
                .size(10)
                .font(FONT_MONO)
                .color(c3(p.ink_3)),
            older_list,
        ]
        .spacing(12),
    )
    .padding(18)
    .width(Length::FillPortion(10))
    .height(Length::Fill)
    .style(move |_| card_style(p));

    row![left, right]
        .spacing(16)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn step_card<'a>(p: Palette, num: &'a str, title: &'a str, sub: &'a str, done: bool) -> Element<'a, Message> {
    let badge = container(
        text(if done { "✓" } else { num })
            .size(15)
            .font(FONT_PIXEL)
            .color(if done { c3(p.green_ink) } else { c3(p.ink_2) }),
    )
    .width(28)
    .height(28)
    .align_x(Alignment::Center)
    .align_y(Alignment::Center)
    .style(move |_| container::Style {
        background: Some(if done { c3(p.green).into() } else { c3(p.bg_panel).into() }),
        border: iced::Border {
            radius: 8.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    container(
        row![
            badge,
            column![
                text(title).size(12).font(FONT_BODY).color(c3(p.ink_1)),
                text(sub)
                    .size(10)
                    .font(FONT_MONO)
                    .color(if done { c3(p.green_soft) } else { c3(p.ink_3) }),
            ]
            .spacing(1),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([10, 12])
    .style(move |_| {
        if done {
            card_tinted(p, p.green, 0.35, 0.06)
        } else {
            card_style(p)
        }
    })
    .into()
}
