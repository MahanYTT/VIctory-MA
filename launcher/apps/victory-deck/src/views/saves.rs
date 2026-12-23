//! Pure-Rust Save Manager tab (`SAVES`): active save summary, 1-click backups,
//! folder or `.zip` import with slot-level confirmation preview, restore with
//! undo snapshot, and backup cleanup.

use crate::smooth_scroll::smooth_scroll;
use crate::theme::{
    FONT_BODY, FONT_BODY_BOLD, FONT_MONO, FONT_PIXEL, btn_alert_anim, btn_ghost_anim,
    btn_partner_anim, btn_seg_anim, c3, c3a, card_style, card_tinted,
};
use crate::{App, Message};
use deck_core::palette::Palette;
use iced::widget::{Space, button, column, container, mouse_area, row, text};
use iced::{Alignment, Element, Length};

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_age(unix: u64) -> String {
    let now = deck_rpc::unix_now();
    if unix == 0 || unix > now {
        return "Just now".into();
    }
    let delta = now - unix;
    if delta < 60 {
        "Just now".into()
    } else if delta < 3600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3600)
    } else {
        format!("{}d ago", delta / 86_400)
    }
}

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let busy = app.save_busy || app.is_game_running();

    let active_summary = if app.active_saves.exists {
        format!(
            "{} story {} · {}",
            app.active_saves.slots,
            if app.active_saves.slots == 1 { "slot" } else { "slots" },
            fmt_bytes(app.active_saves.bytes)
        )
    } else {
        "No saves found yet".into()
    };
    let active_sub = if let Some(ref label) = app.active_saves.label {
        format!("Latest: {label}")
    } else if let Some(ts) = app.active_saves.newest_unix {
        format!("Updated {}", fmt_age(ts))
    } else {
        "Launch the game once to create your save folder.".into()
    };

    let active_card = container(
        column![
            row![
                column![
                    text("ACTIVE SAVES").size(10).font(FONT_MONO).color(c3(p.green)),
                    text(active_summary).size(19).font(FONT_MONO).color(c3(p.ink_1)),
                    text(active_sub).size(11.5).font(FONT_BODY).color(c3(p.ink_2)),
                ]
                .spacing(4),
                Space::new().width(Length::Fill),
                if app.is_game_running() {
                    text("CLOSE GAME TO EDIT")
                        .size(10)
                        .font(FONT_MONO)
                        .color(c3(p.partner_soft))
                } else {
                    text(format!("{} backups", app.save_backups.len()))
                        .size(11)
                        .font(FONT_MONO)
                        .color(c3(p.ink_3))
                },
            ]
            .align_y(Alignment::Start),
            row![
                mouse_area(
                    button(text("Backup Now").size(12).font(FONT_BODY_BOLD))
                        .padding([8, 16])
                        .style(btn_seg_anim(p, !busy && app.active_saves.exists, app.anim.hover("sv_bak")))
                        .on_press_maybe(if busy || !app.active_saves.exists {
                            None
                        } else {
                            Some(Message::BackupSavesNow)
                        }),
                )
                .on_enter(Message::Hover("sv_bak", true))
                .on_exit(Message::Hover("sv_bak", false)),
                mouse_area(
                    button(text("Open Folder").size(12).font(FONT_BODY))
                        .padding([8, 14])
                        .style(btn_ghost_anim(p, app.anim.hover("sv_open")))
                        .on_press_maybe(if app.active_saves.exists {
                            Some(Message::OpenSavesFolder(None))
                        } else {
                            None
                        }),
                )
                .on_enter(Message::Hover("sv_open", true))
                .on_exit(Message::Hover("sv_open", false)),
                Space::new().width(Length::Fill),
                mouse_area(
                    button(text("Refresh").size(12).font(FONT_BODY))
                        .padding([8, 12])
                        .style(btn_ghost_anim(p, app.anim.hover("sv_ref")))
                        .on_press(Message::RefreshSaves),
                )
                .on_enter(Message::Hover("sv_ref", true))
                .on_exit(Message::Hover("sv_ref", false)),
            ]
            .spacing(8),
        ]
        .spacing(12),
    )
    .padding(18)
    .style(move |_| card_tinted(p, p.green, 0.34, 0.04));

    let import_card: Element<'_, Message> = if let Some(ref prev) = app.save_import_preview {
        let label_txt = prev
            .label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Story save archive");
        container(
            column![
                text("CONFIRM IMPORT").size(10).font(FONT_MONO).color(c3(p.partner_soft)),
                text(&prev.source_name).size(15).font(FONT_MONO).color(c3(p.ink_1)),
                text(format!(
                    "{label_txt} · {} · {}",
                    if prev.is_zip { "ZIP" } else { "Folder" },
                    fmt_bytes(prev.total_bytes)
                ))
                .size(11.5)
                .font(FONT_BODY)
                .color(c3(p.ink_2)),
                text(format!(
                    "Imports {} · Replaces {} · Adds {} · Keeps {} existing",
                    prev.incoming_slots, prev.replacing_slots, prev.adding_slots, prev.keeping_slots
                ))
                .size(11)
                .font(FONT_MONO)
                .color(c3(p.green_soft)),
                text("Your current saves are backed up automatically before swapping.")
                    .size(11)
                    .font(FONT_BODY)
                    .color(c3(p.ink_3)),
                row![
                    mouse_area(
                        button(
                            container(text("IMPORT & BACKUP").size(15).font(FONT_PIXEL))
                                .width(Length::Fill)
                                .align_x(iced::alignment::Horizontal::Center),
                        )
                        .width(Length::Fill)
                        .padding([9, 14])
                        .style(btn_partner_anim(
                            p,
                            app.anim.hover("sv_imp_ok"),
                            app.anim.press("sv_imp_ok"),
                        ))
                        .on_press_maybe(if busy {
                            None
                        } else {
                            Some(Message::ConfirmImportSaves)
                        }),
                    )
                    .on_enter(Message::Hover("sv_imp_ok", true))
                    .on_exit(Message::Hover("sv_imp_ok", false))
                    .on_release(Message::Press("sv_imp_ok", false)),
                    mouse_area(
                        button(text("Cancel").size(12).font(FONT_BODY))
                            .padding([9, 14])
                            .style(btn_ghost_anim(p, app.anim.hover("sv_imp_no")))
                            .on_press(Message::CancelImportSaves),
                    )
                    .on_enter(Message::Hover("sv_imp_no", true))
                    .on_exit(Message::Hover("sv_imp_no", false)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(9),
        )
        .padding(18)
        .style(move |_| card_tinted(p, p.partner, 0.38, 0.05))
        .into()
    } else {
        container(
            column![
                text("IMPORT SAVES").size(10).font(FONT_MONO).color(c3(p.ink_3)),
                text("Merge story slots from a folder or .zip archive.")
                    .size(13)
                    .font(FONT_BODY_BOLD)
                    .color(c3(p.ink_1)),
                text("Existing slots not replaced by the import are kept, and a backup is always created first.")
                    .size(11.5)
                    .font(FONT_BODY)
                    .color(c3(p.ink_3)),
                row![
                    mouse_area(
                        button(text("Import Folder").size(12).font(FONT_BODY_BOLD))
                            .padding([8, 14])
                            .style(btn_ghost_anim(p, app.anim.hover("sv_imp_dir")))
                            .on_press_maybe(if busy {
                                None
                            } else {
                                Some(Message::PickImportSaves(true))
                            }),
                    )
                    .on_enter(Message::Hover("sv_imp_dir", true))
                    .on_exit(Message::Hover("sv_imp_dir", false)),
                    mouse_area(
                        button(text("Import .zip").size(12).font(FONT_BODY_BOLD))
                            .padding([8, 14])
                            .style(btn_ghost_anim(p, app.anim.hover("sv_imp_zip")))
                            .on_press_maybe(if busy {
                                None
                            } else {
                                Some(Message::PickImportSaves(false))
                            }),
                    )
                    .on_enter(Message::Hover("sv_imp_zip", true))
                    .on_exit(Message::Hover("sv_imp_zip", false)),
                ]
                .spacing(8),
            ]
            .spacing(10),
        )
        .padding(18)
        .style(move |_| card_style(p))
        .into()
    };

    let note_card = container(
        text(
            "Backups live under your VIctory-MA data folder (never inside the game folder). The 10 newest backups and any made within 24 hours are kept automatically."
        )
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

    let left = column![active_card, import_card, note_card]
        .spacing(12)
        .width(Length::FillPortion(11));

    let res_ids: [&'static str; 16] = [
        "sb_r0", "sb_r1", "sb_r2", "sb_r3", "sb_r4", "sb_r5", "sb_r6", "sb_r7",
        "sb_r8", "sb_r9", "sb_r10", "sb_r11", "sb_r12", "sb_r13", "sb_r14", "sb_r15",
    ];
    let del_ids: [&'static str; 16] = [
        "sb_d0", "sb_d1", "sb_d2", "sb_d3", "sb_d4", "sb_d5", "sb_d6", "sb_d7",
        "sb_d8", "sb_d9", "sb_d10", "sb_d11", "sb_d12", "sb_d13", "sb_d14", "sb_d15",
    ];

    let rows: Vec<Element<'_, Message>> = app
        .save_backups
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let rid = res_ids[i.min(res_ids.len() - 1)];
            let did = del_ids[i.min(del_ids.len() - 1)];
            let is_undo = app.last_undo_backup_id.as_deref() == Some(b.id.as_str());
            let bid_res = b.id.clone();
            let bid_open = b.id.clone();
            let bid_del = b.id.clone();
            container(
                row![
                    column![
                        text(&b.reason)
                            .size(12.5)
                            .font(FONT_BODY_BOLD)
                            .color(if is_undo { c3(p.green_soft) } else { c3(p.ink_1) }),
                        text(format!(
                            "{} · {} {} · {}",
                            fmt_age(b.created_unix),
                            b.slots,
                            if b.slots == 1 { "slot" } else { "slots" },
                            fmt_bytes(b.bytes)
                        ))
                        .size(10)
                        .font(FONT_MONO)
                        .color(c3(p.ink_3)),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    mouse_area(
                        button(text(if is_undo { "Undo" } else { "Restore" }).size(11).font(FONT_MONO))
                            .padding([6, 10])
                            .style(btn_seg_anim(p, is_undo, app.anim.hover(rid)))
                            .on_press_maybe(if busy {
                                None
                            } else {
                                Some(Message::RestoreSaveBackup(bid_res))
                            }),
                    )
                    .on_enter(Message::Hover(rid, true))
                    .on_exit(Message::Hover(rid, false)),
                    button(text("Open").size(11).font(FONT_MONO))
                        .padding([6, 9])
                        .style(btn_ghost_anim(p, 0.0))
                        .on_press(Message::OpenSavesFolder(Some(bid_open))),
                    mouse_area(
                        button(text("×").size(12).font(FONT_MONO))
                            .padding([5, 8])
                            .style(btn_alert_anim(p, false, app.anim.hover(did)))
                            .on_press_maybe(if busy {
                                None
                            } else {
                                Some(Message::DeleteSaveBackup(bid_del))
                            }),
                    )
                    .on_enter(Message::Hover(did, true))
                    .on_exit(Message::Hover(did, false)),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .padding([9, 12])
            .style(move |_| container::Style {
                background: Some(c3a(p.ink_1, 0.03).into()),
                border: iced::Border {
                    color: if is_undo {
                        c3a(p.green, 0.42)
                    } else {
                        crate::theme::c4(p.line_subtle)
                    },
                    width: 1.0,
                    radius: 9.0.into(),
                },
                ..Default::default()
            })
            .into()
        })
        .collect();

    let list_body: Element<'_, Message> = if rows.is_empty() {
        text("No backups yet. Click Backup Now or import a save to create your first snapshot.")
            .size(12)
            .font(FONT_BODY)
            .color(c3(p.ink_3))
            .into()
    } else {
        smooth_scroll(
            container(column(rows).spacing(7)).padding(iced::Padding {
                top: 0.0,
                right: 14.0,
                bottom: 8.0,
                left: 0.0,
            }),
            p,
            1,
        )
        .height(Length::Fill)
        .into()
    };

    let right = container(
        column![
            text("BACKUPS").size(10).font(FONT_MONO).color(c3(p.ink_3)),
            list_body,
        ]
        .spacing(12),
    )
    .padding(iced::Padding {
        top: 18.0,
        right: 10.0,
        bottom: 12.0,
        left: 18.0,
    })
    .width(Length::FillPortion(12))
    .height(Length::Fill)
    .style(move |_| card_style(p));

    row![left, right]
        .spacing(16)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
