use crate::anim::lerp_rgb;
use crate::theme::{
    FONT_BODY, FONT_MONO, FONT_PIXEL, btn_ghost_anim, btn_seg_anim, c3, c3a, card_style,
};
use crate::{App, Message};
use deck_core::ConsoleProfile;
use deck_core::palette::Palette;
use deck_fps::{FitStatus, estimate, recommended_preset};
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, text};
use iced::widget::canvas::{Frame, Geometry, Path};
use iced::{Alignment, Element, Length, Point, Rectangle, Size};

struct SmoothBar {
    palette: Palette,
    value: f32,
    warn_mix: f32,
}

impl<M> iced::widget::canvas::Program<M> for SmoothBar {
    type State = ();
    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let p = self.palette;
        frame.fill(
            &Path::rounded_rectangle(Point::ORIGIN, bounds.size(), 5.0.into()),
            c3a(p.ink_1, 0.06),
        );
        let frac = (self.value / 72.0).clamp(0.04, 1.0);
        let col = c3(lerp_rgb(p.green, p.partner, self.warn_mix));
        frame.fill(
            &Path::rounded_rectangle(Point::ORIGIN, Size::new(bounds.width * frac, bounds.height), 5.0.into()),
            col,
        );
        vec![frame.into_geometry()]
    }
}

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let est = estimate(&app.hw, &app.cfg);
    let rec = recommended_preset(&app.hw);

    let specs = container(
        column![
            text("YOUR PC").size(10).font(FONT_MONO).color(c3(p.ink_3)),
            row![
                spec_box(p, "GRAPHICS CARD", app.hw.gpu_name.clone(), format!("{:.1} GB VRAM", app.hw.vram_gb())),
                spec_box(p, "PROCESSOR", app.hw.cpu_brand.clone(), format!("{} threads · AVX2 {}", app.hw.logical_cpus, if app.hw.has_avx2 { "yes" } else { "no" })),
                spec_box(p, "MEMORY", format!("{:.0} GB RAM", app.hw.ram_mb as f32 / 1024.0), app.hw.os_label.clone()),
            ]
            .spacing(12),
        ]
        .spacing(10),
    )
    .padding(18)
    .style(move |_| card_style(p));

    let mut s_cfg = app.cfg.clone();
    s_cfg.console = ConsoleProfile::SeriesS;
    let mut x_cfg = app.cfg.clone();
    x_cfg.console = ConsoleProfile::SeriesX;
    let s_est = estimate(&app.hw, &s_cfg);
    let x_est = estimate(&app.hw, &x_cfg);

    let compare = container(
        column![
            row![
                text("SPEED CHECK BY PROFILE").size(10).font(FONT_MONO).color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                text(format!(
                    "CPU {:.1} ms  ·  GPU {:.1} ms  ·  VRAM +{:.1} ms  →  {} LIMIT",
                    est.breakdown.cpu_ms,
                    est.breakdown.gpu_ms,
                    est.breakdown.vram_stall_ms + est.breakdown.ram_stall_ms,
                    est.breakdown.bottleneck.label()
                ))
                .size(10.5)
                .font(FONT_MONO)
                .color(c3(p.green_soft)),
                Space::new().width(10),
                mouse_area(
                    button(
                        text(format!("Auto-Pick ({})", rec.label()))
                            .size(11)
                            .font(FONT_MONO),
                    )
                    .padding([6, 12])
                    .style(btn_seg_anim(p, app.cfg.preset == rec, app.anim.hover("auto_pick")))
                    .on_press(Message::SelectPreset(rec)),
                )
                .on_enter(Message::Hover("auto_pick", true))
                .on_exit(Message::Hover("auto_pick", false)),
            ]
            .align_y(Alignment::Center),
            profile_row(
                p,
                "Series S (Lighter VRAM)",
                s_est.base_low,
                s_est.base_high,
                s_est.shown_low,
                s_est.shown_high,
                app.anim.speed_s_hi,
                s_est.vram_used_mb,
                s_est.fit,
            ),
            profile_row(
                p,
                "Series X (Heavier VRAM)",
                x_est.base_low,
                x_est.base_high,
                x_est.shown_low,
                x_est.shown_high,
                app.anim.speed_x_hi,
                x_est.vram_used_mb,
                x_est.fit,
            ),
            text(
                "Real speed is mostly set by your CPU (~20–30 FPS across RTX 2070 to RTX 4090 in VIctory-MA community reports). Frame Gen multiplies displayed smoothness. VRAM overflow drops speed hard (2–12 FPS)."
            )
            .size(12)
            .font(FONT_BODY)
            .color(c3(p.ink_3)),
        ]
        .spacing(12),
    )
    .padding(18)
    .height(Length::Fill)
    .style(move |_| card_style(p));

    let footer = row![
        text(format!(
            "Current estimate: {}-{} real → {}-{} smooth ({}× FG) · {}",
            app.anim.base_low.round() as u32,
            app.anim.base_high.round() as u32,
            app.anim.shown_low.round() as u32,
            app.anim.shown_high.round() as u32,
            app.cfg.frame_gen_mult.max(1),
            est.fit.label()
        ))
        .size(12)
        .font(FONT_MONO)
        .color(c3(p.green_soft)),
        Space::new().width(Length::Fill),
        if est.fit == FitStatus::Overflow {
            Element::from(
                mouse_area(
                    button(text("Switch to Series S").size(12).font(FONT_BODY))
                        .padding([8, 14])
                        .style(btn_seg_anim(p, true, app.anim.hover("switch_s")))
                        .on_press(Message::SetConsole(ConsoleProfile::SeriesS)),
                )
                .on_enter(Message::Hover("switch_s", true))
                .on_exit(Message::Hover("switch_s", false)),
            )
        } else {
            mouse_area(
                button(text("Open Settings →").size(12).font(FONT_BODY))
                    .padding([8, 14])
                    .style(btn_ghost_anim(p, app.anim.hover("open_set")))
                    .on_press(Message::SwitchTab(deck_core::DeckTab::Settings)),
            )
            .on_enter(Message::Hover("open_set", true))
            .on_exit(Message::Hover("open_set", false))
            .into()
        },
    ]
    .align_y(Alignment::Center);

    column![specs, compare, footer]
        .spacing(14)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn spec_box<'a>(p: Palette, title: &'a str, main: String, sub: String) -> Element<'a, Message> {
    container(
        column![
            text(title).size(10).font(FONT_MONO).color(c3(p.ink_3)),
            text(main).size(14).font(FONT_BODY).color(c3(p.ink_1)),
            text(sub).size(11).font(FONT_MONO).color(c3(p.green_soft)),
        ]
        .spacing(4),
    )
    .width(Length::Fill)
    .padding(12)
    .style(move |_| container::Style {
        background: Some(c3a(p.ink_1, 0.03).into()),
        border: iced::Border {
            color: crate::theme::c4(p.line_subtle),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    })
    .into()
}

#[allow(clippy::too_many_arguments)]
fn profile_row<'a>(
    p: Palette,
    label: &'a str,
    b_lo: u32,
    b_hi: u32,
    s_lo: u32,
    s_hi: u32,
    anim_hi: f32,
    vram_mb: i64,
    fit: FitStatus,
) -> Element<'a, Message> {
    let warn_mix = if fit == FitStatus::Overflow { 1.0 } else { 0.0 };
    column![
        row![
            text(label).size(15).font(FONT_PIXEL).color(c3(p.ink_1)),
            Space::new().width(Length::Fill),
            text(format!(
                "{b_lo}-{b_hi} real → {s_lo}-{s_hi} smooth · {:.1} GB VRAM · {}",
                vram_mb as f32 / 1024.0,
                fit.label()
            ))
            .size(11)
            .font(FONT_MONO)
            .color(if fit == FitStatus::Overflow {
                c3(p.partner_soft)
            } else {
                c3(p.green_soft)
            }),
        ],
        canvas(SmoothBar {
            palette: p,
            value: anim_hi,
            warn_mix,
        })
        .width(Length::Fill)
        .height(14),
    ]
    .spacing(6)
    .into()
}
