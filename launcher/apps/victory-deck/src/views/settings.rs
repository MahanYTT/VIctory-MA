use crate::halftone::{TileArt, TileKind};
use crate::theme::{
    FONT_BODY, FONT_MONO, FONT_PIXEL, btn_alert_anim, btn_ghost_anim, btn_seg, btn_seg_anim, c3,
    c3a, card_style, dock_style, input_style,
};
use crate::{App, Message};
use deck_core::palette::Palette;
use deck_core::settings::{SettingKind, SettingsSection, VODKA_SETTINGS};
use deck_core::{ConsoleProfile, ThemeKind, Upscaler};
use iced::widget::{
    Space, button, canvas, column, container, mouse_area, row, scrollable, slider, text, text_input,
};
use iced::{Alignment, Element, Length};

pub fn view(app: &App, p: Palette) -> Element<'_, Message> {
    let mode_switch = container(
        row![
            mouse_area(
                button(text("SIMPLE CARDS").size(13).font(FONT_PIXEL))
                    .padding([7, 14])
                    .style(btn_seg_anim(p, !app.pro_settings, app.anim.hover("mode_simple")))
                    .on_press(Message::SetProMode(false)),
            )
            .on_enter(Message::Hover("mode_simple", true))
            .on_exit(Message::Hover("mode_simple", false)),
            mouse_area(
                button(text("PRO (ALL VODKA)").size(13).font(FONT_PIXEL))
                    .padding([7, 14])
                    .style(btn_seg_anim(p, app.pro_settings, app.anim.hover("mode_pro")))
                    .on_press(Message::SetProMode(true)),
            )
            .on_enter(Message::Hover("mode_pro", true))
            .on_exit(Message::Hover("mode_pro", false)),
        ]
        .spacing(4),
    )
    .padding(4)
    .style(move |_| dock_style(p));

    let cat_ids = ["cat_0", "cat_1", "cat_2", "cat_3", "cat_4", "cat_5"];
    let cat_pills = row(SettingsSection::ALL.into_iter().enumerate().map(|(i, sec)| {
        let active = app.settings_section == sec;
        let lbl = if app.pro_settings {
            sec.pro_label()
        } else {
            sec.simple_label()
        };
        let id = cat_ids[i];
        mouse_area(
            button(text(lbl).size(12).font(FONT_BODY))
                .padding([7, 12])
                .style(btn_seg_anim(p, active, app.anim.hover(id)))
                .on_press(Message::SetSettingsSection(sec)),
        )
        .on_enter(Message::Hover(id, true))
        .on_exit(Message::Hover(id, false))
        .into()
    }))
    .spacing(5);

    let search = text_input("Find any setting...", &app.settings_search)
        .on_input(Message::SettingsSearchChanged)
        .padding([8, 12])
        .size(12)
        .font(FONT_BODY)
        .width(220)
        .style(input_style(p));

    let top = row![mode_switch, Space::new().width(Length::Fill), cat_pills, search]
        .spacing(10)
        .align_y(Alignment::Center);

    let body: Element<'_, Message> = if !app.pro_settings && app.settings_search.trim().is_empty() {
        simple_grid(app, p)
    } else {
        pro_list(app, p)
    };

    column![top, body]
        .spacing(12)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn simple_grid<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let t_console = tile(
        app,
        p,
        "Console Brain",
        "Smaller uses less memory.",
        TileKind::Console,
        row![
            seg_anim(app, p, "con_s", "Series S", app.cfg.console == ConsoleProfile::SeriesS, Message::SetConsole(ConsoleProfile::SeriesS)),
            seg_anim(app, p, "con_x", "Series X", app.cfg.console == ConsoleProfile::SeriesX, Message::SetConsole(ConsoleProfile::SeriesX)),
        ]
        .spacing(6)
        .into(),
    );

    let fg_ids = ["fg_1", "fg_2", "fg_3", "fg_4", "fg_6"];
    let t_fg = tile(
        app,
        p,
        "Smoothness Boost",
        "Adds smooth frames in between.",
        TileKind::Frames,
        row([1u8, 2, 3, 4, 6].into_iter().enumerate().map(|(i, m)| {
            let lbl = if m == 1 { "OFF".to_string() } else { format!("{m}×") };
            seg_anim_owned(app, p, fg_ids[i], lbl, app.cfg.frame_gen_mult == m, Message::SetFrameGen(m))
        }))
        .spacing(5)
        .into(),
    );

    let up_ids = ["up_dlss", "up_fsr", "up_xess", "up_off"];
    let t_upscaler = tile(
        app,
        p,
        "Sharpener",
        "Draws fast, looks crisp.",
        TileKind::Sharpen,
        row([Upscaler::Dlss, Upscaler::Fsr, Upscaler::Xess, Upscaler::Off]
            .into_iter()
            .enumerate()
            .map(|(i, u)| seg_anim(app, p, up_ids[i], u.label(), app.cfg.upscaler == u, Message::SetUpscaler(u))))
        .spacing(5)
        .into(),
    );

    let sz_ids = ["sz_720", "sz_1080", "sz_1440", "sz_4k"];
    let t_size = tile(
        app,
        p,
        "Picture Size",
        "How big each frame draws.",
        TileKind::Size,
        row([(1280u32, 720u32, "720p"), (1920, 1080, "1080p"), (2560, 1440, "1440p"), (3840, 2160, "4K")]
            .into_iter()
            .enumerate()
            .map(|(i, (w, h, lbl))| {
                seg_anim(app, p, sz_ids[i], lbl, app.cfg.output_width == w && app.cfg.output_height == h, Message::SetResolution(w, h))
            }))
        .spacing(5)
        .into(),
    );

    let t_crowd = tile(
        app,
        p,
        "People & Cars",
        "Left = faster, right = busier.",
        TileKind::Crowd,
        column![
            slider(25..=100u8, app.cfg.crowd_density_pct, Message::SetCrowd),
            row![
                text("Quiet").size(10).font(FONT_MONO).color(c3(p.ink_3)),
                Space::new().width(Length::Fill),
                text(format!("{}%", app.cfg.crowd_density_pct)).size(11).font(FONT_MONO).color(c3(p.green)),
                Space::new().width(Length::Fill),
                text("Packed").size(10).font(FONT_MONO).color(c3(p.ink_3)),
            ],
        ]
        .spacing(4)
        .into(),
    );

    let colors: [[u8; 3]; 4] = [
        [155, 240, 106],
        [255, 93, 77],
        [255, 196, 87],
        [243, 247, 241],
    ];
    let sw_ids = ["sw_0", "sw_1", "sw_2", "sw_3"];
    let swatches = row(colors.into_iter().enumerate().map(|(i, rgb)| {
        let active = app.cfg.dualsense_color == rgb;
        let h = app.anim.hover(sw_ids[i]);
        let col = iced::Color::from_rgb8(rgb[0], rgb[1], rgb[2]);
        mouse_area(
            button(Space::new().width(22).height(22))
                .padding(3)
                .style(move |_, _| button::Style {
                    background: Some(col.into()),
                    border: iced::Border {
                        color: if active {
                            c3(p.ink_1)
                        } else {
                            c3a(p.ink_1, h * 0.55)
                        },
                        width: if active { 2.5 } else { 1.5 * h },
                        radius: 14.0.into(),
                    },
                    ..Default::default()
                })
                .on_press(Message::SetLightbar(rgb)),
        )
        .on_enter(Message::Hover(sw_ids[i], true))
        .on_exit(Message::Hover(sw_ids[i], false))
        .into()
    }))
    .spacing(8);

    let t_ctrl = tile(
        app,
        p,
        "Glow & Rain Fix",
        "Controller color + weather.",
        TileKind::Controller,
        row![
            swatches,
            Space::new().width(Length::Fill),
            mouse_area(
                button(
                    text(if app.cfg.rain_fix { "Rain Fix ✓" } else { "Rain Fix" })
                        .size(11)
                        .font(FONT_BODY),
                )
                .padding([8, 12])
                .style(btn_alert_anim(p, app.cfg.rain_fix, app.anim.hover("rain_fix")))
                .on_press(Message::ToggleRainFix),
            )
            .on_enter(Message::Hover("rain_fix", true))
            .on_exit(Message::Hover("rain_fix", false)),
        ]
        .align_y(Alignment::Center)
        .into(),
    );

    let theme_bar = row![
        text("Theme:").size(11).font(FONT_MONO).color(c3(p.ink_3)),
        seg_anim(app, p, "th_dark", "Green + Coral", app.cfg.theme == ThemeKind::DotMatrixDark, Message::SetTheme(ThemeKind::DotMatrixDark)),
        seg_anim(app, p, "th_light", "MA Light Mist", app.cfg.theme == ThemeKind::MaLightMist, Message::SetTheme(ThemeKind::MaLightMist)),
        seg_anim(app, p, "th_amber", "Green + Amber", app.cfg.theme == ThemeKind::PhosphorAmber, Message::SetTheme(ThemeKind::PhosphorAmber)),
        Space::new().width(Length::Fill),
        mouse_area(
            button(text("RPC Setup →").size(11).font(FONT_MONO))
                .padding([7, 12])
                .style(btn_ghost_anim(p, app.anim.hover("open_rpc")))
                .on_press(Message::SettingsSearchChanged("rpc".into())),
        )
        .on_enter(Message::Hover("open_rpc", true))
        .on_exit(Message::Hover("open_rpc", false)),
        mouse_area(
            button(text("Open All Vodka Settings →").size(11).font(FONT_MONO))
                .padding([7, 12])
                .style(btn_ghost_anim(p, app.anim.hover("open_pro")))
                .on_press(Message::SetProMode(true)),
        )
        .on_enter(Message::Hover("open_pro", true))
        .on_exit(Message::Hover("open_pro", false)),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    column![
        row![t_console, t_fg, t_upscaler].spacing(12).height(Length::Fill),
        row![t_size, t_crowd, t_ctrl].spacing(12).height(Length::Fill),
        theme_bar,
    ]
    .spacing(12)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn tile<'a>(
    app: &'a App,
    p: Palette,
    title: &'a str,
    desc: &'a str,
    art: TileKind,
    controls: Element<'a, Message>,
) -> Element<'a, Message> {
    container(
        column![
            column![
                text(title).size(17).font(FONT_PIXEL).color(c3(p.ink_1)),
                text(desc).size(11).font(FONT_BODY).color(c3(p.ink_3)),
            ]
            .spacing(2),
            canvas(TileArt {
                palette: p,
                kind: art,
                phase: app.anim.phase,
            })
            .width(Length::Fill)
            .height(Length::Fill),
            controls,
        ]
        .spacing(8),
    )
    .padding(14)
    .width(Length::Fill)
    .height(Length::Fill)
    .style(move |_| card_style(p))
    .into()
}

fn seg_anim<'a>(
    app: &'a App,
    p: Palette,
    id: &'static str,
    label: &'a str,
    active: bool,
    msg: Message,
) -> Element<'a, Message> {
    mouse_area(
        button(
            text(label)
                .size(11)
                .font(FONT_BODY)
                .align_x(iced::alignment::Horizontal::Center),
        )
        .width(Length::Fill)
        .padding([9, 6])
        .style(btn_seg_anim(p, active, app.anim.hover(id)))
        .on_press(msg),
    )
    .on_enter(Message::Hover(id, true))
    .on_exit(Message::Hover(id, false))
    .into()
}

fn seg_anim_owned<'a>(
    app: &'a App,
    p: Palette,
    id: &'static str,
    label: String,
    active: bool,
    msg: Message,
) -> Element<'a, Message> {
    mouse_area(
        button(
            text(label)
                .size(11)
                .font(FONT_BODY)
                .align_x(iced::alignment::Horizontal::Center),
        )
        .width(Length::Fill)
        .padding([9, 4])
        .style(btn_seg_anim(p, active, app.anim.hover(id)))
        .on_press(msg),
    )
    .on_enter(Message::Hover(id, true))
    .on_exit(Message::Hover(id, false))
    .into()
}

fn pro_list<'a>(app: &'a App, p: Palette) -> Element<'a, Message> {
    let q = app.settings_search.trim().to_lowercase();
    let rows: Vec<Element<'a, Message>> = VODKA_SETTINGS
        .iter()
        .filter(|spec| {
            if q.is_empty() {
                spec.section == app.settings_section
            } else {
                spec.label.to_lowercase().contains(&q)
                    || spec.key.to_lowercase().contains(&q)
                    || spec.hint.to_lowercase().contains(&q)
            }
        })
        .map(|spec| {
            let live_override: Option<&str> = match spec.key {
                "rpcDiscord" => Some(if app.cfg.rpc_discord_enabled { "on" } else { "off" }),
                "rpcDiscordAppId" => Some(app.cfg.rpc_discord_app_id.as_str()),
                "rpcLocalApi" => Some(if app.cfg.rpc_local_enabled { "on" } else { "off" }),
                "rpcShowGpu" => Some(if app.cfg.rpc_show_gpu { "on" } else { "off" }),
                "rpcShowButtons" => Some(if app.cfg.rpc_show_buttons { "on" } else { "off" }),
                _ => None,
            };
            let cur = live_override
                .or_else(|| app.cfg.extra_ini.get(spec.key).map(String::as_str))
                .unwrap_or(spec.default_val);

            let control: Element<'a, Message> = match spec.kind {
                SettingKind::Toggle => {
                    let is_on = cur.eq_ignore_ascii_case("on") || cur == "true";
                    button(text(if is_on { "ON" } else { "OFF" }).size(11).font(FONT_MONO))
                        .padding([6, 16])
                        .style(btn_seg(p, is_on))
                        .on_press(Message::SetExtraIni(
                            spec.key.into(),
                            if is_on { "off".into() } else { "on".into() },
                        ))
                        .into()
                }
                SettingKind::Choice(opts) => row(opts.iter().map(|opt| {
                    let active = cur.eq_ignore_ascii_case(opt);
                    button(text(*opt).size(10).font(FONT_MONO))
                        .padding([6, 9])
                        .style(btn_seg(p, active))
                        .on_press(Message::SetExtraIni(spec.key.into(), (*opt).into()))
                        .into()
                }))
                .spacing(4)
                .into(),
                SettingKind::Text | SettingKind::Path => {
                    text_input(spec.default_val, cur)
                        .on_input(|val| Message::SetExtraIni(spec.key.into(), val))
                        .padding([6, 10])
                        .size(11)
                        .font(FONT_MONO)
                        .width(200)
                        .style(input_style(p))
                        .into()
                }
            };

            container(
                row![
                    column![
                        row![
                            text(spec.label).size(13).font(FONT_BODY).color(c3(p.ink_1)),
                            text(spec.key).size(10).font(FONT_MONO).color(c3(p.ink_3)),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                        text(spec.hint).size(11).font(FONT_BODY).color(c3(p.ink_3)),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    control,
                ]
                .spacing(12)
                .align_y(Alignment::Center),
            )
            .padding([10, 14])
            .style(move |_| container::Style {
                background: Some(c3a(p.ink_1, 0.025).into()),
                border: iced::Border {
                    color: crate::theme::c4(p.line_subtle),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            })
            .into()
        })
        .collect();

    let mut items: Vec<Element<'a, Message>> = Vec::new();
    if app.settings_section == SettingsSection::Launcher || q.contains("rpc") || q.contains("discord") {
        let st = app.rpc.status();
        let api_txt = st.local_endpoint.unwrap_or_else(|| "off".into());
        items.push(
            container(
                row![
                    column![
                        text("LIVE PRESENCE & APPS API").size(10).font(FONT_MONO).color(c3(p.green)),
                        text(format!(
                            "Discord IPC: {}   ·   Local API: {}   ·   status.json active",
                            st.discord_label, api_txt
                        ))
                        .size(11)
                        .font(FONT_MONO)
                        .color(c3(p.ink_2)),
                    ]
                    .spacing(3),
                    Space::new().width(Length::Fill),
                ]
                .align_y(Alignment::Center),
            )
            .padding([10, 14])
            .style(move |_| container::Style {
                background: Some(c3a(p.green, 0.06).into()),
                border: iced::Border {
                    color: c3a(p.green, 0.34),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            })
            .into(),
        );
    }
    items.extend(rows);

    scrollable(column(items).spacing(7).padding([0, 4]))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
