//! Pieces every screen is built from, so one kind of thing looks one way.

use crate::Message;
use crate::controls::{Tactile, tactile};
use crate::halftone::{Glyph, icon};
use crate::theme::{
    CONTROL_H, FONT_BODY, FONT_BODY_BOLD, FONT_BODY_SEMI, FONT_MONO, FONT_MONO_BOLD, T_BODY, T_MICRO, T_SMALL,
    T_TITLE, c3, card_style, chip_style, ghost_skin, hairline, partner_skin, solid_skin, tinted_skin,
};
use deck_core::palette::Palette;
use iced::widget::text::{IntoFragment, Wrapping};
use iced::widget::{Container, Space, Text, container, row, text};
use iced::{Alignment, Border, Element, Length};
use std::path::Path;

/// Caps label over a group of values.
pub fn eyebrow<'a>(p: Palette, label: impl IntoFragment<'a>) -> Text<'a> {
    text(label).size(T_MICRO).font(FONT_MONO_BOLD).color(c3(p.ink_3))
}

/// Headline of a card.
pub fn title<'a>(p: Palette, label: impl IntoFragment<'a>) -> Text<'a> {
    text(label).size(T_TITLE).font(FONT_BODY_BOLD).color(c3(p.ink_1))
}

pub fn strong<'a>(p: Palette, label: impl IntoFragment<'a>) -> Text<'a> {
    text(label).size(T_BODY).font(FONT_BODY_SEMI).color(c3(p.ink_1))
}

pub fn body<'a>(p: Palette, label: impl IntoFragment<'a>) -> Text<'a> {
    text(label).size(T_BODY).font(FONT_BODY).color(c3(p.ink_2))
}

/// Measurements, names of files and anything else copied verbatim.
pub fn mono<'a>(p: Palette, label: impl IntoFragment<'a>) -> Text<'a> {
    text(label).size(T_SMALL).font(FONT_MONO).color(c3(p.ink_3))
}

/// One line that is cut at the edge rather than wrapped into its neighbours.
pub fn one_line<'a>(label: Text<'a>) -> Container<'a, Message> {
    container(label.wrapping(Wrapping::None)).width(Length::Fill).clip(true)
}

pub fn card<'a>(p: Palette, content: impl Into<Element<'a, Message>>) -> Container<'a, Message> {
    container(content).padding(18).width(Length::Fill).style(move |_| card_style(p))
}

pub fn divider<'a>(p: Palette) -> Element<'a, Message> {
    container(Space::new().width(Length::Fill).height(1))
        .style(move |_| container::Style { background: Some(c3(hairline(p)).into()), ..Default::default() })
        .into()
}

pub fn dot<'a>(colour: [f32; 3]) -> Element<'a, Message> {
    container(Space::new().width(6).height(6))
        .style(move |_| container::Style {
            background: Some(c3(colour).into()),
            border: Border { radius: 3.0.into(), ..Default::default() },
            ..Default::default()
        })
        .into()
}

/// Small state label.
pub fn chip<'a>(p: Palette, tint: [f32; 3], label: impl IntoFragment<'a>) -> Element<'a, Message> {
    container(text(label).size(T_MICRO).font(FONT_MONO_BOLD).color(c3(tint)))
        .padding([2, 7])
        .style(move |_| chip_style(p, tint))
        .into()
}

/// Weight of an action.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// The one thing to do here.
    Solid,
    /// Replaces, restarts or removes something.
    Partner,
    /// Anything else.
    Ghost,
    /// Something else, in a warning colour.
    Tinted([f32; 3]),
}

/// A text button; `None` disables it.
pub fn action<'a>(
    p: Palette,
    kind: Kind,
    label: impl IntoFragment<'a>,
    message: Option<Message>,
) -> Tactile<'a, Message> {
    let label = text(label).size(T_BODY).font(FONT_BODY_SEMI);
    match kind {
        Kind::Solid => tactile(p, label, solid_skin(p)),
        Kind::Partner => tactile(p, label, partner_skin(p)),
        Kind::Ghost => tactile(p, label, ghost_skin(p)),
        Kind::Tinted(tint) => tactile(p, label, tinted_skin(p, tint)),
    }
    .height(CONTROL_H)
    .padding([0, 14])
    .on_press_maybe(message)
}

/// Inline notice: what happened, and the one thing to do about it.
pub fn banner<'a>(
    p: Palette,
    tint: [f32; 3],
    glyph: Glyph,
    label: impl IntoFragment<'a>,
    button: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    container(
        row![
            icon(glyph, 15.0).colour(c3(tint)),
            text(label).size(T_BODY).font(FONT_BODY_SEMI).color(c3(p.ink_1)).width(Length::Fill),
            button.into(),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .padding(iced::Padding { top: 6.0, right: 6.0, bottom: 6.0, left: 12.0 })
    .width(Length::Fill)
    .style(move |_| container::Style {
        border: Border { radius: 10.0.into(), ..crate::theme::card_tinted(p, tint).border },
        ..crate::theme::card_tinted(p, tint)
    })
    .into()
}

pub fn fmt_bytes(bytes: u64) -> String {
    match bytes {
        1_048_576.. => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
        1024.. => format!("{:.0} KB", bytes as f64 / 1024.0),
        _ => format!("{bytes} B"),
    }
}

pub fn plural(count: usize, one: &str) -> String {
    if count == 1 { format!("1 {one}") } else { format!("{count} {one}s") }
}

/// How long ago `unix` was, seen from `now`.
pub fn fmt_age(unix: u64, now: u64) -> String {
    match now.saturating_sub(unix) {
        0..60 => "just now".into(),
        s @ 60..3600 => format!("{} min ago", s / 60),
        s @ 3600..86_400 => format!("{} h ago", s / 3600),
        s => format!("{} ago", plural((s / 86_400) as usize, "day")),
    }
}

/// The first `max` characters of a label that must not crowd its neighbours.
pub fn clipped(label: &str, max: usize) -> String {
    if label.chars().count() <= max {
        return label.to_owned();
    }
    let start: String = label.chars().take(max - 1).collect();
    format!("{}…", start.trim_end())
}

/// `path` in at most `max` characters, cut in the middle: its drive and its last
/// folders are what tells it apart.
pub fn short_path(path: &Path, max: usize) -> String {
    let full = path.to_string_lossy();
    let count = full.chars().count();
    if count <= max {
        return full.into_owned();
    }
    let head = 6.min(max / 3);
    let tail = max.saturating_sub(head + 1);
    let start: String = full.chars().take(head).collect();
    let end: String = full.chars().skip(count - tail).collect();
    format!("{start}…{end}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_and_sizes_read_naturally() {
        assert_eq!(fmt_age(1000, 1030), "just now");
        assert_eq!(fmt_age(1000, 900), "just now");
        assert_eq!(fmt_age(0, 7200), "2 h ago");
        assert_eq!(fmt_age(0, 86_400), "1 day ago");
        assert_eq!(fmt_age(0, 3 * 86_400), "3 days ago");
        assert_eq!(fmt_bytes(900), "900 B");
        assert_eq!(fmt_bytes(2_621_440), "2.5 MB");
        assert_eq!(plural(1, "slot"), "1 slot");
        assert_eq!(clipped("Alpha-tested foliage RT shadows", 22), "Alpha-tested foliage…");
    }

    #[test]
    fn long_paths_keep_both_ends() {
        let short = short_path(Path::new("D:\\Games\\A very long library folder name\\Title\\Content"), 30);
        assert_eq!(short.chars().count(), 30);
        assert!(short.starts_with("D:\\Gam…") && short.ends_with("Title\\Content"), "{short}");
        assert_eq!(short_path(Path::new("D:\\Games"), 30), "D:\\Games");
    }
}
