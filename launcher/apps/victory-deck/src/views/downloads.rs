//! UPDATES: the running build, what a download goes through, and every release
//! that can be installed over it, forwards or back.
//!
//! The transfer bar is only on screen while there is a transfer, and the
//! checklist mirrors what `deck_updater::download_and_install` does, in order.

use super::parts::{Kind, action, body, card, chip, divider, eyebrow, mono, one_line, strong, title};
use crate::controls::Tactile;
use crate::halftone::{DownloadWave, Glyph, icon};
use crate::smooth_scroll::smooth_scroll;
use crate::theme::{FONT_BODY, FONT_MONO_BOLD, T_BODY, T_TITLE, c3, card_style, card_tinted, mix};
use crate::{App, Message};
use deck_core::palette::Palette;
use deck_core::{ReleaseInfo, VICTORY_REPO};
use deck_updater::{has_digest, is_newer_release, parse_release_version};
use iced::widget::{canvas, column, container, row, text};
use iced::{Alignment, Element, Length, Padding};

const MB: f64 = 1_048_576.0;

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let left = column![current(app, p), pipeline(app, p)].spacing(14).width(Length::FillPortion(12));
    row![left, container(releases(app, p)).width(Length::FillPortion(12))].spacing(14).height(Length::Fill).into()
}

fn current(app: &App, p: Palette) -> Element<'_, Message> {
    let running = app.running_tag();
    let idle = !app.downloading && !app.checking_releases;
    let check = |label| action(p, Kind::Ghost, label, idle.then_some(Message::RefreshReleases));

    if let Some(rel) = &app.pending_confirm_update {
        return confirm(app, p, rel);
    }
    if app.downloading {
        return transfer(app, p);
    }

    let (state, detail, buttons) = if let Some(tag) = &app.pending_restart_tag {
        let restart = (!app.is_game_running()).then_some(Message::RestartApp);
        let detail = if app.is_game_running() {
            format!("{tag} is staged. Close the game, then restart to apply it.")
        } else {
            format!("{tag} is downloaded and verified. Restart to switch to it.")
        };
        (chip(p, p.partner_soft, "STAGED"), detail, row![action(p, Kind::Partner, "Restart to apply", restart)])
    } else if let Some(rel) = &app.available_update {
        let update = has_digest(rel).then(|| Message::RequestUpdate(rel.clone()));
        let label = format!("Update to {}", rel.tag);
        (
            chip(p, p.partner_soft, "UPDATE AVAILABLE"),
            format!("{} came out on {}.", rel.tag, rel.published_at),
            row![action(p, Kind::Solid, label, update), check("Check again")],
        )
    } else if app.checking_releases {
        (chip(p, p.ink_2, "CHECKING"), "Asking GitHub for releases…".into(), row![check("Check for updates")])
    } else if app.releases.is_empty() {
        (chip(p, p.ink_3, "NOT CHECKED"), "The release list has not been loaded.".into(), row![check("Check for updates")])
    } else if parse_release_version(running).is_none() || running.ends_with("-dirty") {
        let detail = "This build has no release version, so it cannot be compared with one.";
        (chip(p, p.ink_3, "OWN BUILD"), detail.into(), row![check("Check again")])
    } else {
        (chip(p, p.accent, "UP TO DATE"), "No newer release on GitHub.".into(), row![check("Check again")])
    };
    let mut content = column![
        row![eyebrow(p, "RUNNING BUILD").width(Length::Fill), state].height(20).align_y(Alignment::Center),
        one_line(title(p, running)),
        body(p, detail),
    ]
    .spacing(7);
    if let Some(note) = &app.dl_message {
        content = content.push(body(p, note.as_str()).color(c3(p.partner_soft)));
    }
    content = content.push(buttons.spacing(8).padding(Padding { top: 6.0, ..Padding::ZERO }));
    card(p, content).into()
}

/// What installing `rel` amounts to, seen from the running build.
fn verb(app: &App, rel: &ReleaseInfo) -> &'static str {
    let running = app.running_tag();
    if rel.tag == running {
        "Reinstall"
    } else if is_newer_release(running, &rel.tag) {
        "Update"
    } else if parse_release_version(running).is_some() && !running.ends_with("-dirty") {
        "Roll back"
    } else {
        "Install"
    }
}

fn confirm<'a>(app: &'a App, p: Palette, rel: &'a ReleaseInfo) -> Element<'a, Message> {
    let running = app.is_game_running();
    let effect = if running {
        "The new victory.exe is put in place now and starts with the next launch."
    } else {
        "victory.exe is replaced and the launcher restarts into it."
    };
    let go = if running { "Download and stage" } else { "Download and restart" };
    let content = column![
        eyebrow(p, format!("{} VICTORY.EXE", verb(app, rel).to_uppercase())).color(c3(p.partner_soft)).height(20),
        row![
            mono(p, app.running_tag()).size(T_BODY),
            icon(Glyph::ArrowRight, 14.0).colour(c3(p.ink_3)),
            one_line(title(p, rel.tag.as_str())),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        body(p, effect),
        row![
            action(p, Kind::Partner, go, Some(Message::ConfirmUpdate)),
            action(p, Kind::Ghost, "Cancel", Some(Message::CancelUpdate)),
        ]
        .spacing(8)
        .padding(Padding { top: 6.0, ..Padding::ZERO }),
    ]
    .spacing(7);
    container(content).padding(18).width(Length::Fill).style(move |_| card_tinted(p, p.partner)).into()
}

fn transfer(app: &App, p: Palette) -> Element<'_, Message> {
    let whole = app.dl_total > 0 && app.dl_bytes >= app.dl_total;
    let percent = (app.dl_progress * 100.0).floor() as u32;
    let detail = if whole {
        "Verifying and installing".to_owned()
    } else {
        format!(
            "{:.1} of {:.1} MB · {:.1} MB/s",
            app.dl_bytes as f64 / MB,
            app.dl_total as f64 / MB,
            app.dl_bps / MB
        )
    };
    let cancelling = app.cancelling();
    let cancel = action(
        p,
        Kind::Ghost,
        if cancelling { "Cancelling…" } else { "Cancel" },
        (!cancelling && !whole).then_some(Message::CancelDownload),
    );
    card(
        p,
        column![
            row![
                eyebrow(p, "DOWNLOADING").width(Length::Fill),
                text(format!("{percent}%")).size(T_TITLE).font(FONT_MONO_BOLD).color(c3(p.accent)),
            ]
            .align_y(Alignment::Center),
            canvas(DownloadWave { palette: p, progress: app.dl_progress, active: !whole, awake: app.awake() })
                .width(Length::Fill)
                .height(56),
            row![mono(p, detail).width(Length::Fill), cancel].align_y(Alignment::Center),
        ]
        .spacing(10),
    )
    .into()
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Waiting,
    Active,
    Done,
}

/// Every step between GitHub and the swapped file.
fn pipeline(app: &App, p: Palette) -> Element<'_, Message> {
    let arrived = app.dl_total > 0 && app.dl_bytes >= app.dl_total;
    let staged = app.pending_restart_tag.is_some();
    // Only two moments are known for certain: the bytes are in, and the install
    // returned. The checks between them run in well under a second.
    let (download, rest) = match (app.downloading, arrived, staged) {
        (true, false, _) => (Step::Active, Step::Waiting),
        (true, true, _) => (Step::Done, Step::Active),
        (false, _, true) => (Step::Done, Step::Done),
        _ => (Step::Waiting, Step::Waiting),
    };
    let steps = [
        (download, "Downloaded from GitHub Releases over HTTPS"),
        (rest, "SHA-256 and size match the published file"),
        (rest, "File is a 64-bit Windows program"),
        (rest, "Saves are backed up"),
        (rest, "victory.exe is swapped, or put back if that fails"),
    ];
    let mut list = column![].spacing(9);
    for (i, (step, label)) in steps.into_iter().enumerate() {
        let (mark, ink): (Element<'_, Message>, _) = match step {
            Step::Done => (icon(Glyph::Check, 14.0).colour(c3(p.accent)).into(), p.ink_1),
            Step::Active => (icon(Glyph::ChevronRight, 14.0).colour(c3(p.accent)).into(), p.ink_1),
            Step::Waiting => (mono(p, (i + 1).to_string()).into(), p.ink_2),
        };
        list = list.push(
            row![
                container(mark).width(16).align_x(Alignment::Center),
                text(label).size(T_BODY).font(FONT_BODY).color(c3(ink)).width(Length::Fill),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );
    }
    let mut content = column![eyebrow(p, "EVERY UPDATE IS CHECKED"), list].spacing(12);
    if let Some(rel) = app.available_update.as_ref().or_else(|| app.latest_release()) {
        let mut notes = column![eyebrow(p, format!("NEW IN {}", rel.tag))].spacing(6);
        for line in &rel.body_summary {
            notes = notes.push(body(p, line.as_str()));
        }
        content = content.push(divider(p)).push(notes);
    }
    let content = container(content).padding(Padding { right: 14.0, bottom: 8.0, ..Padding::ZERO });
    container(smooth_scroll(content, p, 0))
        .padding(Padding { top: 18.0, right: 4.0, bottom: 10.0, left: 18.0 })
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| card_style(p))
        .into()
}

fn releases(app: &App, p: Palette) -> Element<'_, Message> {
    let head = row![eyebrow(p, "RELEASES").width(Length::Fill), mono(p, VICTORY_REPO)]
        .height(20)
        .padding(Padding { right: 14.0, ..Padding::ZERO })
        .align_y(Alignment::Center);
    let list: Element<'_, Message> = if app.releases.is_empty() {
        let label = if app.checking_releases { "Loading…" } else { "Check for updates to load the list." };
        container(body(p, label)).padding([8, 0]).into()
    } else {
        let mut rows = column![];
        for (i, rel) in app.releases.iter().enumerate() {
            if i > 0 {
                rows = rows.push(divider(p));
            }
            rows = rows.push(release_row(app, p, rel, i == 0));
        }
        smooth_scroll(container(rows).padding(Padding { right: 14.0, ..Padding::ZERO }), p, 0).into()
    };
    container(column![head, list].spacing(8))
        .padding(Padding { top: 18.0, right: 8.0, bottom: 10.0, left: 18.0 })
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| card_style(p))
        .into()
}

fn release_row<'a>(app: &'a App, p: Palette, rel: &'a ReleaseInfo, latest: bool) -> Element<'a, Message> {
    let mut name = row![strong(p, rel.tag.as_str())].spacing(8).align_y(Alignment::Center);
    if app.pending_restart_tag.as_deref() == Some(rel.tag.as_str()) {
        name = name.push(chip(p, p.partner_soft, "STAGED"));
    } else if rel.tag == app.running_tag() {
        name = name.push(chip(p, p.accent, "RUNNING"));
    } else if latest {
        name = name.push(chip(p, p.ink_2, "LATEST"));
    }
    let digest = if has_digest(rel) { "SHA-256" } else { "no SHA-256" };
    let about = format!("{} · {:.1} MB · {digest}", rel.published_at, rel.asset_size as f64 / MB);
    let free = !app.downloading && has_digest(rel);
    let button: Tactile<'a, Message> =
        action(p, Kind::Ghost, verb(app, rel), free.then(|| Message::RequestUpdate(rel.clone())));
    let picked = app.pending_confirm_update.as_ref().is_some_and(|r| r.tag == rel.tag);
    let line = row![
        column![name, one_line(mono(p, about))].spacing(4).width(Length::Fill),
        if picked { Element::from(chip(p, p.partner_soft, "CONFIRM")) } else { button.into() },
    ]
    .spacing(10)
    .align_y(Alignment::Center);
    container(line)
        .padding([10, 0])
        .style(move |_| container::Style {
            background: picked.then(|| c3(mix(p.bg_surface, p.partner, 0.07)).into()),
            ..Default::default()
        })
        .into()
}
