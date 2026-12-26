//! SAVES: what is on disk now, importing another set, and the backups to go
//! back to.
//!
//! Restoring swaps the active saves and deleting is final, so both ask once, in
//! the row itself. A restore or import backs up the current saves first
//! (`deck_config::saves`), which is what the Undo row brings back.

use super::parts::{Kind, action, body, card, chip, divider, eyebrow, fmt_age, fmt_bytes, mono, one_line, plural, strong, title};
use crate::controls::tactile;
use crate::halftone::{Glyph, icon};
use crate::smooth_scroll::smooth_scroll;
use crate::theme::{FONT_BODY_BOLD, bare_skin, c3, card_style, card_tinted, well_style};
use crate::{App, Message, SaveAction};
use deck_config::saves::{ImportPreview, SaveBackup};
use deck_core::palette::Palette;
use iced::widget::{Space, column, container, row, text};
use iced::{Alignment, Element, Length, Padding};

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let second = match &app.save_import_preview {
        Some(preview) => import_preview(app, p, preview),
        None => import(app, p),
    };
    let left = column![active(app, p), second]
        .spacing(14)
        .width(Length::FillPortion(11));
    row![left, container(backups(app, p)).width(Length::FillPortion(13))].spacing(14).height(Length::Fill).into()
}

fn locked(app: &App) -> bool {
    app.save_busy || app.is_game_running()
}

fn active(app: &App, p: Palette) -> Element<'_, Message> {
    let saves = &app.active_saves;
    let (headline, detail) = if !app.saves_loaded {
        ("Reading saves…".to_owned(), String::new())
    } else if !saves.exists {
        ("No saves yet".to_owned(), "The game creates its save folder on first launch.".to_owned())
    } else {
        let mut parts = Vec::new();
        if let Some(label) = &saves.label {
            parts.push(label.clone());
        }
        if let Some(at) = saves.newest_unix {
            parts.push(format!("saved {}", fmt_age(at, deck_rpc::unix_now())));
        }
        parts.push(fmt_bytes(saves.bytes));
        (plural(saves.slots, "save slot"), parts.join(" · "))
    };
    let state = if app.is_game_running() {
        chip(p, p.amber, "GAME RUNNING")
    } else if app.save_busy {
        chip(p, p.ink_2, "WORKING")
    } else {
        Space::new().into()
    };
    let can_back_up = saves.exists && !locked(app);
    card(
        p,
        column![
            row![eyebrow(p, "ACTIVE SAVES").width(Length::Fill), state].height(20).align_y(Alignment::Center),
            title(p, headline),
            mono(p, detail),
            row![
                action(p, Kind::Solid, "Back up now", can_back_up.then_some(Message::BackupSavesNow)),
                action(p, Kind::Ghost, "Open folder", saves.exists.then_some(Message::OpenSavesFolder(None))),
                action(p, Kind::Ghost, "Refresh", Some(Message::RefreshSaves)),
            ]
            .spacing(8)
            .padding(Padding { top: 6.0, ..Padding::ZERO }),
        ]
        .spacing(7),
    )
    .into()
}

fn import(app: &App, p: Palette) -> Element<'_, Message> {
    let pick = |folder| (!locked(app)).then_some(Message::PickImportSaves(folder));
    card(
        p,
        column![
            eyebrow(p, "IMPORT SAVES").height(20),
            body(p, "Bring in save slots from a folder or a .zip. You see what changes before anything is written, and slots the import does not contain stay."),
            row![
                action(p, Kind::Ghost, "From folder", pick(true)),
                action(p, Kind::Ghost, "From .zip", pick(false)),
            ]
            .spacing(8),
            Space::new().height(Length::Fill),
            divider(p),
            mono(p, "The 10 newest backups are kept, and any from the last 24 hours. They live in the launcher's data folder, not beside the game."),
        ]
        .spacing(10),
    )
    .height(Length::Fill)
    .into()
}

fn import_preview<'a>(app: &'a App, p: Palette, preview: &'a ImportPreview) -> Element<'a, Message> {
    let count = |label: &'static str, n: usize| {
        column![
            text(n.to_string()).size(20).font(FONT_BODY_BOLD).color(c3(if n > 0 { p.ink_1 } else { p.ink_3 })),
            eyebrow(p, label),
        ]
        .width(Length::Fill)
    };
    let kind = if preview.is_zip { "zip archive" } else { "folder" };
    let mut about = format!("{kind} · {}", fmt_bytes(preview.total_bytes));
    if let Some(label) = preview.label.as_deref().filter(|l| !l.trim().is_empty()) {
        about = format!("{label} · {about}");
    }
    let content = column![
        eyebrow(p, "CONFIRM IMPORT").color(c3(p.partner_soft)).height(20),
        one_line(title(p, preview.source_name.as_str())),
        mono(p, about),
        container(
            row![
                count("NEW", preview.adding_slots),
                count("REPLACED", preview.replacing_slots),
                count("KEPT", preview.keeping_slots),
            ]
            .spacing(12)
        )
        .padding([10, 14])
        .style(move |_| well_style(p)),
        body(p, "Your current saves are backed up first."),
        row![
            action(p, Kind::Partner, "Import", (!locked(app)).then_some(Message::ConfirmImportSaves)),
            action(p, Kind::Ghost, "Cancel", Some(Message::CancelImportSaves)),
        ]
        .spacing(8),
    ]
    .spacing(9);
    container(content).padding(18).width(Length::Fill).style(move |_| card_tinted(p, p.partner)).into()
}

fn backups(app: &App, p: Palette) -> Element<'_, Message> {
    let count = if app.saves_loaded { app.save_backups.len().to_string() } else { String::new() };
    let head = row![eyebrow(p, "BACKUPS").width(Length::Fill), mono(p, count)]
        .height(20)
        .padding(Padding { right: 14.0, ..Padding::ZERO })
        .align_y(Alignment::Center);
    let list: Element<'_, Message> = if app.save_backups.is_empty() {
        let label = if app.saves_loaded { "Nothing backed up yet. Imports, restores and updates add one on their own." } else { "" };
        container(body(p, label)).padding([8, 0]).into()
    } else {
        let mut rows = column![];
        for (i, backup) in app.save_backups.iter().enumerate() {
            if i > 0 {
                rows = rows.push(divider(p));
            }
            rows = rows.push(backup_row(app, p, backup));
        }
        smooth_scroll(container(rows).padding(Padding { right: 14.0, ..Padding::ZERO }), p, 1).into()
    };
    container(column![head, list].spacing(8))
        .padding(Padding { top: 18.0, right: 8.0, bottom: 10.0, left: 18.0 })
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| card_style(p))
        .into()
}

fn backup_row<'a>(app: &'a App, p: Palette, backup: &'a SaveBackup) -> Element<'a, Message> {
    let id = || backup.id.clone();
    let idle = !locked(app);
    let pending = app.pending_save_action.as_ref();
    let question = match pending {
        Some(SaveAction::Restore(at)) if *at == backup.id => {
            Some(("Replace the current saves with this backup?", "They are backed up first, so you can undo it.", "Restore", Message::RestoreSaveBackup(id())))
        }
        Some(SaveAction::Delete(at)) if *at == backup.id => {
            Some(("Delete this backup?", "This cannot be undone.", "Delete", Message::DeleteSaveBackup(id())))
        }
        _ => None,
    };
    let line = if let Some((ask, note, verb, message)) = question {
        row![
            column![strong(p, ask), mono(p, note)].spacing(3).width(Length::Fill),
            action(p, Kind::Partner, verb, idle.then_some(message)),
            action(p, Kind::Ghost, "Cancel", Some(Message::AskSaveAction(None))),
        ]
    } else {
        let is_undo = app.last_undo_backup_id.as_deref() == Some(backup.id.as_str());
        let about = format!(
            "{} · {} · {}",
            fmt_age(backup.created_unix, deck_rpc::unix_now()),
            plural(backup.slots, "slot"),
            fmt_bytes(backup.bytes)
        );
        let restore = if is_undo {
            action(p, Kind::Tinted(p.accent), "Undo", idle.then(|| Message::RestoreSaveBackup(id())))
        } else {
            action(p, Kind::Ghost, "Restore", idle.then(|| Message::AskSaveAction(Some(SaveAction::Restore(id())))))
        };
        row![
            column![
                strong(p, backup.reason.as_str()),
                mono(p, about),
            ]
            .spacing(3)
            .width(Length::Fill),
            restore,
            action(p, Kind::Ghost, "Open", Some(Message::OpenSavesFolder(Some(id())))),
            tactile(p, icon(Glyph::Close, 13.0), bare_skin(p, p.partner_soft))
                .width(30)
                .height(34)
                .on_press_maybe(idle.then(|| Message::AskSaveAction(Some(SaveAction::Delete(id()))))),
        ]
    };
    container(line.spacing(8).align_y(Alignment::Center)).padding([10, 0]).into()
}
