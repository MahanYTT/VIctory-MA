//! The settings menu's painted Vice City Obsidian-Plum look: a 4-corner deep
//! obsidian-plum backdrop, neon pink-to-cyan crown accent, header status pills
//! and hover-reactive `[X]` close button, slanted category tabs along the top,
//! the tab's rows and recessed controls on the left, and an elevated Help &
//! Options card on the right. The rows, their values and what changing them
//! does are the menu's (`super::menu`); this file says which tab and section a
//! row is in, how pointer hit-testing maps onto it, and how it all looks.
//!
//! Painted on the processor with GDI (Bahnschrift and Verdana, rasterised into
//! an offscreen scratch DIB for clean greyscale coverage + 1px drop shadow
//! without zeroing canvas alpha) into a picture the size of the output only
//! when something changes, and blended over the game by each pixel's alpha
//! (`victory_gpu::overlay`). The layout is that of a 1920 x 1080 reference,
//! scaled and kept in a 16:9 area in the middle. If the picture cannot be
//! painted, the classic text panel is shown instead.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use victory_game::settings::{Page, When};

use crate::modules::gameinput::mouse;

use super::{PointerEvent, State};
use super::menu::{self, BACK, CONFIRM, DOWN, LEFT, NEXT_PAGE, PREV_PAGE, RESET, RESET_ALL, RIGHT, UP};

const RESET_CONTROLS_AGAIN: &str = "Press again to reset all controls to Classic PC defaults.";

/// Where the cursor and pointer are in the painted look.
#[derive(Default)]
pub(super) struct Place {
    tab: usize,
    /// Per tab: the row picked (an index into the tab's rows).
    row: Vec<usize>,
    /// Asking whether to reset the tab's options to their defaults.
    ask_reset: bool,
    /// Choosing a value of the row from its list (Enter opened it): the
    /// value the cursor is on.
    pub(super) choosing: Option<usize>,
    /// The last input came from a pad: its buttons are shown at the foot.
    pub(super) pad: bool,
    /// Currently hovered hit target, if any.
    pub(super) hover: Option<HitTarget>,
    /// Manual mouse-wheel scroll offset in reference pixels (`None` follows `picked`).
    pub(super) scroll: Option<f32>,
}

/// Interactive element hit by the mouse pointer in reference `1920 x 1080` space.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum HitTarget {
    Close,
    Tab(usize),
    Row(usize),
    RowPrev(usize),
    RowNext(usize),
    Option(usize),
    ResetYes,
    ResetNo,
}

/// A row of a tab: an option (an index into the state's), a layer/menu control,
/// or a live Mouse & Keyboard binding from `controls.ini`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Item {
    Opt(usize),
    Style,
    Console,
    See,
    /// The size of the painted look's text.
    Text,
    /// NVIDIA's shader heap.
    Heap,
    /// One of `super::extra::STARTS`.
    Start(usize),
    /// Writes every F10 setting to a shareable `.ini` (`super::share`).
    Export,
    /// Reads such a file, chosen in a dialog, and applies it.
    Import,
    /// The recommended settings for this PC, reviewed before anything changes
    /// (`super::recommend`).
    Recommend,
    /// Starts the game again (two presses).
    Restart,
    /// Keyboard driving (takes effect after a restart).
    KeyboardDriving,
    /// Mouse & keyboard preset profile (`Classic PC`, `Modern PC`, `Custom`).
    ControlProfile,
    /// Live Mouse & keyboard master toggle (`controls.ini` `enabled`).
    MnkEnabled,
    /// Rebindable key / mouse control (`mouse::CONTROLS[i]`).
    Bind(usize),
    /// Reset all `controls.ini` bindings & mouse settings to Classic PC defaults.
    ResetControls,
}

struct Section {
    title: &'static str,
    items: Vec<Item>,
}

struct Tab {
    name: &'static str,
    sections: Vec<Section>,
}

/// The tested options' places: tab, then its sections and their keys. A
/// key that is not an option is passed over; `*style` is the menu's style.
const LAYOUT: &[(&str, &[(&str, &[&str])])] = &[
    (
        "look.tab.display",
        &[
            ("look.section.output", &["*console", "+display_mode", "resolution", "frame_rate", "sync_interval"]),
            ("look.section.image", &["gamma", "exposure"]),
            ("look.section.hdr", &["hdr", "hdr_paper_white", "hdr_peak_nits"]),
            ("look.section.effects", &["vignette", "film_grain", "lens_flares"]),
            ("look.section.fov", &["fov_third_on_foot", "fov_third_vehicle", "fov_first_on_foot", "fov_first_vehicle"]),
            ("look.section.language", &["language"]),
            ("look.section.weather", &["weather_fix"]),
            ("look.section.output", &["+stretch"]),
            ("look.section.menu", &["*style", "*see", "*text", "*export", "*import", "*recommend", "*restart"]),
        ],
    ),
    (
        "look.tab.controls",
        &[
            ("look.section.mouse", &["*control_profile", "*mnk_enabled", "+sensitivity", "+invert_y", "+wheel_invert"]),
            ("look.section.camera", &["first_person", "+vehicle_auto_center"]),
            ("look.section.vehicle", &["*keyboard_driving"]),
            ("look.section.pad", &["+controls", "+prompts", "+ds_triggers", "+ds_trigger_strength", "+ds_lightbar", "+ds_haptics", "+haptics_gain"]),
        ],
    ),
    (
        "look.tab.hud",
        &[
            ("look.section.indicators", &["+advisor"]),
            (
                "look.section.panels",
                &["+panel_shown", "+perf_overlay", "+panel_corner", "+panel_scale", "+panel_opacity", "+panel_color"],
            ),
            ("look.section.panel_small", &["+panel_small_detail"]),
        ],
    ),
    (
        "look.tab.memory",
        &[("look.section.memory", &["+stream_budget", "+card_budget", "*heap", "nvapi_cvv"])],
    ),
    (
        "look.tab.upscaling",
        &[
            ("look.section.upscaler", &["upscaler", "scaling_mode", "upscaler_mode", "upscaler_sharpening", "+sharpener"]),
            ("look.section.detail", &["taa", "texture_detail", "draw_distance", "+graphics_preset"]),
        ],
    ),
    (
        "look.tab.frames",
        &[
            ("look.section.generation", &["frame_generation", "frame_generator", "+fg_backend"]),
            ("look.section.compat", &["+mfg_unlocker"]),
            ("look.section.latency", &["reflex"]),
            ("look.section.blur", &["motion_blur", "motion_blur_limit", "motion_blur_scale"]),
        ],
    ),
];

/// The untested options' tabs, by their keys.
const UNTESTED_TABS: [&str; 4] = ["look.tab.quality", "look.tab.shadows", "look.tab.textures", "look.tab.water"];

fn untested_tab(key: &str) -> usize {
    if key.contains("shadow") || key.starts_with("rt_") {
        1
    } else if key.starts_with("water") || key.starts_with("volumetrics") {
        3
    } else if key.starts_with("tex_")
        || key.contains("lod")
        || key.contains("texture")
        || key.contains("mip")
        || key.contains("cull")
        || key.contains("decoration")
        || key == "object_detail_distance"
    {
        2
    } else {
        0
    }
}

/// The tabs with the options there are, every option in one of them.
fn tabs(s: &State) -> Vec<Tab> {
    let find = |key: &str| s.opts.iter().position(|o| o.def.key == key);
    let mut placed = vec![false; s.opts.len()];
    let mut tabs: Vec<Tab> = LAYOUT
        .iter()
        .map(|(name, sections)| Tab {
            name,
            sections: sections
                .iter()
                .map(|(title, keys)| Section {
                    title,
                    items: keys
                        .iter()
                        .filter_map(|&k| {
                            if k == "*style" {
                                return Some(Item::Style);
                            }
                            if k == "*see" {
                                return Some(Item::See);
                            }
                            if k == "*text" {
                                return Some(Item::Text);
                            }
                            if k == "*heap" {
                                return Some(Item::Heap);
                            }
                            if k == "*recommend" {
                                return Some(Item::Recommend);
                            }
                            if k == "*restart" {
                                return Some(Item::Restart);
                            }
                            if k == "*export" {
                                return Some(Item::Export);
                            }
                            if k == "*import" {
                                return Some(Item::Import);
                            }
                            if k == "*keyboard_driving" {
                                return Some(Item::KeyboardDriving);
                            }
                            if k == "*control_profile" {
                                return Some(Item::ControlProfile);
                            }
                            if k == "*mnk_enabled" {
                                return Some(Item::MnkEnabled);
                            }
                            if let Some(key) = k.strip_prefix('+') {
                                return super::extra::start(key).map(Item::Start);
                            }
                            if k == "*console" {
                                return Some(Item::Console);
                            }
                            let o = find(k).filter(|&o| s.opts[o].def.page == Page::Picture)?;
                            placed[o] = true;
                            Some(Item::Opt(o))
                        })
                        .collect(),
                })
                .collect(),
        })
        .collect();
    if let Some(controls_tab) = tabs.iter_mut().find(|t| t.name == "look.tab.controls") {
        let mut binds: Vec<Item> = (0..mouse::CONTROLS.len()).map(Item::Bind).collect();
        binds.push(Item::ResetControls);
        controls_tab.sections.push(Section {
            title: "look.controls.mnk",
            items: binds,
        });
    }
    // Tested options this layout does not name: under "Other" in the first tab.
    let other: Vec<Item> = (0..s.opts.len())
        .filter(|&o| !placed[o] && s.opts[o].def.page == Page::Picture)
        .map(Item::Opt)
        .collect();
    tabs[0].sections.push(Section { title: "look.section.other", items: other });
    let mut untested: Vec<Vec<Item>> = vec![Vec::new(); UNTESTED_TABS.len()];
    for (o, opt) in s.opts.iter().enumerate() {
        if opt.def.page == Page::Untested {
            untested[untested_tab(opt.def.key)].push(Item::Opt(o));
        }
    }
    for (name, items) in UNTESTED_TABS.iter().zip(untested) {
        tabs.push(Tab { name, sections: vec![Section { title: "look.section.untested", items }] });
    }
    for t in &mut tabs {
        t.sections.retain(|s| !s.items.is_empty());
    }
    tabs.retain(|t| !t.sections.is_empty());
    tabs
}

fn rows(tab: &Tab) -> Vec<Item> {
    tab.sections.iter().flat_map(|s| s.items.iter().copied()).collect()
}

fn t(key: &str) -> &str {
    victory_core::i18n::text(key)
}

fn mnk_locked_by_pad_env() -> bool {
    mouse::controls_mode() == mouse::ControlsMode::Pad
}

/// How many values a row has and the index of the one it has, in the order
/// the help lists them; none for a row whose value is not chosen here.
fn values_of(s: &State, item: &Item) -> Option<(usize, usize)> {
    match *item {
        Item::Opt(o) if s.opts[o].env.is_none() => Some((s.opts[o].def.choices.len() + 1, menu::index(s.opts[o].wanted))),
        Item::Style => Some((2, usize::from(menu::classic(s)))),
        Item::Text => Some((TEXTS.len(), TEXTS.iter().position(|t| t.0 == text_size(s).0).unwrap_or(0))),
        Item::Heap => {
            let now = super::extra::asked().or(super::extra::heap().flatten());
            Some((super::extra::HEAPS.len(), super::extra::HEAPS.iter().position(|&mb| Some(mb) == now).unwrap_or(0)))
        }
        Item::Start(i) if !super::extra::fixed(i) => Some((super::extra::STARTS[i].values.len(), super::extra::current(s, i))),
        Item::See => Some((menu::SEES.len(), menu::SEES.iter().position(|&v| v == menu::see(s)).unwrap_or(0))),
        Item::Console if !menu::console_fixed() => Some((2, usize::from(menu::series_s(s)))),
        Item::KeyboardDriving => Some((2, usize::from(mouse::keyboard_driving_wanted()))),
        Item::ControlProfile => {
            let cur = mouse::Profile::ALL.iter().position(|&p| p == mouse::profile()).unwrap_or(0);
            Some((mouse::Profile::ALL.len(), cur))
        }
        Item::MnkEnabled if !mnk_locked_by_pad_env() => Some((2, usize::from(mouse::live_enabled()))),
        _ => None,
    }
}

/// The row given its value `to`, an index as [`values_of`] counts.
fn set_to(s: &mut State, item: Item, to: usize) {
    match item {
        Item::Opt(o) => {
            if let Some(var) = s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
                s.menu.note = Some(victory_core::i18n::format("menu.note.fixed_by_env", &[&var]));
            } else if menu::index(s.opts[o].wanted) != to {
                menu::change(s, o, menu::pick(to));
            }
        }
        Item::Style => {
            if (to == 1) != menu::classic(s) {
                menu::switch_style(s);
            }
        }
        Item::Text => menu::set_value(s, "text", (to != 0).then_some(TEXTS[to].0)),
        Item::Heap => {
            let mb = super::extra::HEAPS[to];
            let now = super::extra::asked().or(super::extra::heap().flatten());
            if Some(mb) != now && !super::extra::set_heap(mb) {
                s.menu.note = Some(t("look.heap.refused").to_owned());
            }
        }
        Item::Start(i) => {
            if super::extra::STARTS[i].key == "graphics_preset" {
                if to == 0 {
                    super::extra::apply_performance_preset(s);
                } else {
                    super::extra::restore_performance_preset(s);
                }
            } else if super::extra::fixed(i) {
                s.menu.note = Some(t("look.start.fixed").to_owned());
            } else if super::extra::current(s, i) != to {
                super::extra::set(s, i, to);
            }
        }
        Item::See => menu::set_see(s, menu::SEES[to]),
        Item::Console => {
            if menu::console_fixed() {
                s.menu.note = Some(t("look.console.cli").to_owned());
            } else if (to == 1) != menu::series_s(s) {
                menu::switch_console(s);
            }
        }
        Item::KeyboardDriving => {
            if (to != 0) != mouse::keyboard_driving_wanted() {
                menu::set_keyboard_driving(s, to != 0);
            }
        }
        Item::ControlProfile => menu::apply_control_edit(s, menu::ControlRow::Profile, to),
        Item::MnkEnabled => {
            if mnk_locked_by_pad_env() {
                s.menu.note = Some(victory_core::i18n::format("menu.note.fixed_by_env", &[&"VICTORY_CONTROLS"]));
            } else if (to != 0) != mouse::live_enabled() {
                menu::apply_control_edit(s, menu::ControlRow::Enabled, usize::from(to != 0));
            }
        }
        Item::Restart | Item::Export | Item::Import | Item::Recommend | Item::Bind(_) | Item::ResetControls => {}
    }
}

fn step_or_activate_item(s: &mut State, item: Item, act: u32, armed_restart: bool, armed_reset_controls: bool, from_mouse: bool) {
    let back = act & LEFT != 0;
    match item {
        Item::Export => {
            if act & CONFIRM != 0 {
                s.menu.note = Some(super::share::export(s));
            }
        }
        Item::Import => {
            if act & CONFIRM != 0 {
                s.menu.note = Some(super::share::start_import(s));
            }
        }
        Item::Recommend => {
            if act & CONFIRM != 0 {
                super::recommend::open(s, false);
            }
        }
        Item::Restart => {
            if act & CONFIRM != 0 {
                if !armed_restart {
                    s.menu.note = Some(t("look.restart.again").to_owned());
                } else if !super::extra::restart() {
                    s.menu.note = Some(t("look.restart.failed").to_owned());
                }
            }
        }
        Item::ResetControls => {
            if act & CONFIRM != 0 {
                if !armed_reset_controls {
                    s.menu.note = Some(RESET_CONTROLS_AGAIN.to_owned());
                } else {
                    menu::apply_control_edit(s, menu::ControlRow::ResetDefaults, 1);
                }
            }
        }
        Item::Bind(control_idx) => {
            if act & CONFIRM != 0 {
                menu::start_rebind(s, control_idx, !from_mouse);
            } else if act & RESET != 0 {
                let meta = mouse::CONTROLS[control_idx];
                let Some(clean) = mouse::clean_binding(meta.default_text) else {
                    return;
                };
                let import = mouse::ControlsImport {
                    binds: vec![(meta.key, Some(clean.clone()))],
                    ..Default::default()
                };
                if let Ok(path) = mouse::import_controls(&import) {
                    let shown = if clean == "none" { "(unbound)" } else { &clean };
                    s.menu.note = Some(format!(
                        "Reset {} -> {shown} (saved to {}).",
                        meta.label,
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
            }
        }
        Item::ControlProfile => {
            let n = mouse::Profile::ALL.len();
            let now = mouse::Profile::ALL.iter().position(|&p| p == mouse::profile()).unwrap_or(0);
            let to = if act & RESET != 0 { 0 } else if back { (now + n - 1) % n } else { (now + 1) % n };
            menu::apply_control_edit(s, menu::ControlRow::Profile, to);
        }
        Item::MnkEnabled => {
            if mnk_locked_by_pad_env() {
                s.menu.note = Some(victory_core::i18n::format("menu.note.fixed_by_env", &[&"VICTORY_CONTROLS"]));
            } else {
                let now = usize::from(mouse::live_enabled());
                let to = if act & RESET != 0 { 1 } else { 1 - now };
                if to != now {
                    menu::apply_control_edit(s, menu::ControlRow::Enabled, to);
                }
            }
        }
        Item::Style => {
            if act & RESET == 0 || menu::classic(s) {
                menu::switch_style(s);
            }
        }
        Item::Text => {
            let now = TEXTS.iter().position(|t| t.0 == text_size(s).0).unwrap_or(0);
            let n = TEXTS.len();
            let to = if act & RESET != 0 { 0 } else if back { (now + n - 1) % n } else { (now + 1) % n };
            menu::set_value(s, "text", (to != 0).then_some(TEXTS[to].0));
        }
        Item::Heap => {
            if act & RESET == 0 {
                let now = super::extra::asked().or(super::extra::heap().flatten());
                let to = match now {
                    Some(1024) if !back => 2048,
                    Some(2048) if back => 1024,
                    Some(mb @ (1024 | 2048)) => mb,
                    _ => if back { 2048 } else { 1024 },
                };
                if Some(to) != now && !super::extra::set_heap(to) {
                    s.menu.note = Some(t("look.heap.refused").to_owned());
                }
            }
        }
        Item::Start(i) if super::extra::STARTS[i].key == "graphics_preset" => {
            if act & CONFIRM != 0 {
                super::extra::toggle_performance_preset(s);
            } else if act & RIGHT != 0 {
                super::extra::apply_performance_preset(s);
            } else if act & (RESET | LEFT) != 0 {
                super::extra::restore_performance_preset(s);
            }
        }
        Item::Start(i) if super::extra::fixed(i) => {
            s.menu.note = Some(t("look.start.fixed").to_owned());
        }
        Item::Start(i) => {
            let n = super::extra::STARTS[i].values.len();
            let now = super::extra::current(s, i);
            let to = if act & RESET != 0 { 0 } else if back { (now + n - 1) % n } else { (now + 1) % n };
            super::extra::set(s, i, to);
        }
        Item::See => {
            let now = menu::SEES.iter().position(|&v| v == menu::see(s)).unwrap_or(2);
            let count = menu::SEES.len();
            let to = if act & RESET != 0 {
                menu::SEE_DEFAULT
            } else {
                menu::SEES[if back { (now + count - 1) % count } else { (now + 1) % count }]
            };
            menu::set_see(s, to);
        }
        Item::Console if menu::console_fixed() => {
            s.menu.note = Some(t("look.console.cli").to_owned());
        }
        Item::Console => {
            if act & RESET == 0 || menu::series_s(s) {
                menu::switch_console(s);
            }
        }
        Item::KeyboardDriving => {
            let now = usize::from(mouse::keyboard_driving_wanted());
            let to = if act & RESET != 0 { 0 } else { 1 - now };
            if to != now {
                menu::set_keyboard_driving(s, to != 0);
            }
        }
        Item::Opt(o) => match s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
            Some(var) => s.menu.note = Some(victory_core::i18n::format("menu.note.fixed_by_env", &[&var])),
            None if act & RESET != 0 => menu::change(s, o, None),
            None => {
                let count = s.opts[o].def.choices.len() + 1;
                let now = menu::index(s.opts[o].wanted);
                let next = if back { (now + count - 1) % count } else { (now + 1) % count };
                menu::change(s, o, menu::pick(next));
            }
        },
    }
}

fn reset_tab_options(s: &mut State, list: &[Item]) {
    for item in list {
        if let Item::Opt(o) = *item
            && s.opts[o].env.is_none()
        {
            menu::change(s, o, None);
        }
    }
}

/// The painted look's share of a press: `act`, the actions pressed or repeating.
pub(super) fn act_on(s: &mut State, act: u32) {
    let tabs = tabs(s);
    if tabs.is_empty() {
        return;
    }
    let n = tabs.len();
    s.menu.look.row.resize(n, 0);
    s.menu.look.tab = s.menu.look.tab.min(n - 1);
    let tab = s.menu.look.tab;
    let list = rows(&tabs[tab]);
    let at = s.menu.look.row[tab].min(list.len().saturating_sub(1));
    let armed_restart = s.menu.note.as_deref() == Some(t("look.restart.again"));
    let armed_reset_controls = s.menu.note.as_deref() == Some(RESET_CONTROLS_AGAIN);
    s.menu.note = None;
    // Reset the tab? Yes or no, nothing else.
    if s.menu.look.ask_reset {
        if act & CONFIRM != 0 {
            reset_tab_options(s, &list);
            s.menu.look.ask_reset = false;
        } else if act & BACK != 0 {
            s.menu.look.ask_reset = false;
        }
        return;
    }
    // Choosing from the row's list: up and down move, Enter takes, back leaves.
    if let Some(k) = s.menu.look.choosing {
        let Some((n, _)) = list.get(at).and_then(|i| values_of(s, i)) else {
            s.menu.look.choosing = None;
            return;
        };
        if act & UP != 0 {
            s.menu.look.choosing = Some((k + n - 1) % n);
        } else if act & DOWN != 0 {
            s.menu.look.choosing = Some((k + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.look.choosing = None;
            set_to(s, list[at], k);
        } else if act & BACK != 0 {
            s.menu.look.choosing = None;
        }
        return;
    }
    if act & UP != 0 {
        if !list.is_empty() {
            s.menu.look.row[tab] = (at + list.len() - 1) % list.len();
        }
        s.menu.look.scroll = None;
    } else if act & DOWN != 0 {
        if !list.is_empty() {
            s.menu.look.row[tab] = (at + 1) % list.len();
        }
        s.menu.look.scroll = None;
    } else if act & PREV_PAGE != 0 {
        s.menu.look.tab = (tab + n - 1) % n;
        s.menu.look.scroll = None;
    } else if act & NEXT_PAGE != 0 {
        s.menu.look.tab = (tab + 1) % n;
        s.menu.look.scroll = None;
    } else if act & RESET_ALL != 0 {
        s.menu.look.ask_reset = true;
    } else if act & CONFIRM != 0
        && let Some((n, now)) = list.get(at).and_then(|i| values_of(s, i))
        && n > 2
    {
        s.menu.look.choosing = Some(now);
    } else if act & (LEFT | RIGHT | CONFIRM | RESET) != 0 {
        if let Some(&item) = list.get(at) {
            step_or_activate_item(s, item, act, armed_restart, armed_reset_controls, false);
        }
    } else if act & BACK != 0 {
        menu::close(s);
    }
}

/// Processes a mouse move, click, or wheel scroll in painted mode.
/// Returns `true` only when menu state or hover target changed and a repaint is needed.
pub(super) fn on_pointer(s: &mut State, ev: PointerEvent) -> bool {
    let all_tabs = tabs(s);
    if all_tabs.is_empty() {
        return false;
    }
    let n = all_tabs.len();
    s.menu.look.row.resize(n, 0);
    s.menu.look.tab = s.menu.look.tab.min(n - 1);

    match ev {
        PointerEvent::Move { x, y, w, h } => {
            let (rx, ry) = client_to_ref(x, y, w, h);
            let v = view(s);
            let layout = build_hit_layout(&v);
            let target = hit_test(&layout, rx, ry);
            if s.menu.look.hover != target {
                s.menu.look.hover = target;
                s.menu.look.pad = false;
                return true;
            }
            false
        }
        PointerEvent::Wheel { delta } => {
            if delta == 0 || s.menu.look.ask_reset {
                return false;
            }
            s.menu.look.pad = false;
            let tab = s.menu.look.tab;
            let list = rows(&all_tabs[tab]);
            let at = s.menu.look.row[tab].min(list.len().saturating_sub(1));
            if let Some(k) = s.menu.look.choosing
                && let Some((count, _)) = list.get(at).and_then(|i| values_of(s, i))
                && count > 0
            {
                let steps = (delta.abs() / 120).max(1) as usize;
                let next = if delta > 0 { k.saturating_sub(steps) } else { (k + steps).min(count - 1) };
                if next != k {
                    s.menu.look.choosing = Some(next);
                    return true;
                }
                return false;
            }
            let v = view(s);
            let layout = build_hit_layout(&v);
            if layout.max_scroll > 0.5 {
                let next = (layout.scroll - (delta as f32 / 120.0) * 136.0).clamp(0.0, layout.max_scroll);
                if (next - layout.scroll).abs() > 0.25 {
                    s.menu.look.scroll = Some(next);
                    s.menu.look.hover = None;
                    return true;
                }
                return false;
            }
            if !list.is_empty() {
                let steps = (delta.abs() / 120).max(1) as usize;
                let next = if delta > 0 { at.saturating_sub(steps) } else { (at + steps).min(list.len() - 1) };
                if next != at {
                    s.menu.look.row[tab] = next;
                    return true;
                }
            }
            false
        }
        PointerEvent::LeftDown { x, y, w, h } => {
            s.menu.look.pad = false;
            let (rx, ry) = client_to_ref(x, y, w, h);
            let v = view(s);
            let layout = build_hit_layout(&v);
            let target = hit_test(&layout, rx, ry);
            let hover_changed = s.menu.look.hover != target;
            s.menu.look.hover = target;

            let tab = s.menu.look.tab;
            let list = rows(&all_tabs[tab]);
            let armed_restart = s.menu.note.as_deref() == Some(t("look.restart.again"));
            let armed_reset_controls = s.menu.note.as_deref() == Some(RESET_CONTROLS_AGAIN);

            match target {
                Some(HitTarget::Close) => {
                    menu::close(s);
                    true
                }
                Some(HitTarget::ResetYes) if s.menu.look.ask_reset => {
                    s.menu.note = None;
                    reset_tab_options(s, &list);
                    s.menu.look.ask_reset = false;
                    s.menu.look.hover = None;
                    true
                }
                Some(HitTarget::ResetNo) if s.menu.look.ask_reset => {
                    s.menu.note = None;
                    s.menu.look.ask_reset = false;
                    s.menu.look.hover = None;
                    true
                }
                _ if s.menu.look.ask_reset => hover_changed,
                Some(HitTarget::Tab(i)) if i < n => {
                    if s.menu.look.tab != i {
                        s.menu.look.tab = i;
                        s.menu.look.choosing = None;
                        s.menu.look.scroll = None;
                        s.menu.note = None;
                        true
                    } else {
                        hover_changed
                    }
                }
                Some(HitTarget::Option(opt_idx)) => {
                    let at = s.menu.look.row[tab].min(list.len().saturating_sub(1));
                    s.menu.look.choosing = None;
                    s.menu.note = None;
                    if let Some(&item) = list.get(at) {
                        set_to(s, item, opt_idx);
                    }
                    true
                }
                Some(HitTarget::RowPrev(r)) if r < list.len() => {
                    s.menu.look.row[tab] = r;
                    s.menu.look.choosing = None;
                    s.menu.note = None;
                    step_or_activate_item(s, list[r], LEFT, armed_restart, armed_reset_controls, true);
                    true
                }
                Some(HitTarget::RowNext(r)) if r < list.len() => {
                    s.menu.look.row[tab] = r;
                    s.menu.look.choosing = None;
                    s.menu.note = None;
                    step_or_activate_item(s, list[r], RIGHT, armed_restart, armed_reset_controls, true);
                    true
                }
                Some(HitTarget::Row(r)) if r < list.len() => {
                    s.menu.look.row[tab] = r;
                    s.menu.look.choosing = None;
                    s.menu.note = None;
                    let item = list[r];
                    let act = match item {
                        Item::Export
                        | Item::Import
                        | Item::Restart
                        | Item::ResetControls
                        | Item::Bind(_) => CONFIRM,
                        Item::Start(i) if super::extra::STARTS[i].key == "graphics_preset" => CONFIRM,
                        _ => RIGHT,
                    };
                    step_or_activate_item(s, item, act, armed_restart, armed_reset_controls, true);
                    true
                }
                _ => {
                    if s.menu.look.choosing.take().is_some() {
                        true
                    } else {
                        hover_changed
                    }
                }
            }
        }
        PointerEvent::RightDown { x, y, w, h } => {
            s.menu.look.pad = false;
            let (rx, ry) = client_to_ref(x, y, w, h);
            let v = view(s);
            let layout = build_hit_layout(&v);
            let target = hit_test(&layout, rx, ry);
            let hover_changed = s.menu.look.hover != target;
            s.menu.look.hover = target;

            if s.menu.look.ask_reset {
                s.menu.look.ask_reset = false;
                s.menu.look.hover = None;
                return true;
            }
            if s.menu.look.choosing.take().is_some() {
                return true;
            }
            let tab = s.menu.look.tab;
            let list = rows(&all_tabs[tab]);
            if let Some(HitTarget::Row(r) | HitTarget::RowPrev(r) | HitTarget::RowNext(r)) = target
                && r < list.len()
            {
                let armed_restart = s.menu.note.as_deref() == Some(t("look.restart.again"));
                let armed_reset_controls = s.menu.note.as_deref() == Some(RESET_CONTROLS_AGAIN);
                s.menu.look.row[tab] = r;
                s.menu.note = None;
                let item = list[r];
                if !matches!(item, Item::Export | Item::Import | Item::Restart | Item::ResetControls | Item::Bind(_)) {
                    step_or_activate_item(s, item, LEFT, armed_restart, armed_reset_controls, true);
                }
                return true;
            }
            hover_changed
        }
    }
}

/// A row's control at the right of the list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Control {
    /// Off or on, as a switch.
    Switch(bool),
    /// One of a list: recessed value pill and `<` `>` chevrons.
    Choice,
    /// Live key/mouse binding keycap (`listening` while awaiting next key).
    Keybind { listening: bool },
}

/// A line of the list as it is laid out.
#[derive(Clone)]
enum Line {
    Heading(String),
    Row { label: String, value: String, values: Vec<String>, control: Control, dim: bool, pending: bool },
}

/// What the picture shows, read from the state under its lock, so that the
/// painting (at the present) needs nothing of it.
#[derive(Clone)]
struct View {
    chinese: bool,
    series_s: bool,
    pending_any: bool,
    title: String,
    tabs: Vec<String>,
    tab: usize,
    lines: Vec<Line>,
    picked: usize,
    scroll_override: Option<f32>,
    hover: Option<HitTarget>,
    help_title: String,
    help_text: String,
    options: Vec<(String, bool)>,
    /// The option the cursor is on while a value is chosen from the list.
    pub(super) choosing: Option<usize>,
    notes: Vec<String>,
    foot_note: Option<String>,
    pad: bool,
    ask_reset: bool,
    see: u8,
    /// The text's own scale (letters and button prompts, not the layout).
    text: f32,
    words: Words,
}

/// The look's own words in the language shown.
#[derive(Clone)]
struct Words {
    options: String,
    next_start: String,
    buttons: [(String, char); 5],
    reset_title: String,
    reset_text: String,
    yes: String,
    no: String,
}

fn upper(text: &str, chinese: bool) -> String {
    if chinese { text.to_owned() } else { text.to_uppercase() }
}

/// The sizes of the painted look's text: kept value, message key, scale.
const TEXTS: [(&str, &str, f32); 4] =
    [("small", "look.text.small", 1.0), ("medium", "look.text.medium", 1.12), ("large", "look.text.large", 1.25), ("xlarge", "look.text.xlarge", 1.4)];

fn text_size(s: &State) -> (&'static str, &'static str, f32) {
    let kept = menu::value(s, "text");
    TEXTS.iter().copied().find(|t| Some(t.0) == kept.as_deref()).unwrap_or(TEXTS[0])
}

/// The text size kept in the menu's file, by its name (`small` when none).
pub(super) fn text_name(s: &State) -> &'static str {
    text_size(s).0
}

/// The names of the text sizes, the default first.
pub(super) fn text_names() -> Vec<&'static str> {
    TEXTS.iter().map(|t| t.0).collect()
}

fn heap_name(mb: Option<u32>) -> String {
    match mb {
        Some(mb) => format!("{mb} MiB"),
        None => format!("512 MiB ({})", t("look.heap.driver_default")),
    }
}

fn console_name(series_s: bool) -> &'static str {
    if series_s { "Xbox Series S" } else { "Xbox Series X" }
}

fn view(s: &State) -> View {
    let chinese = victory_core::i18n::language().starts_with("zh");
    let series_s = crate::console::current() == crate::console::Console::SeriesS;
    let tabs = tabs(s);
    let tab = s.menu.look.tab.min(tabs.len() - 1);
    let list = rows(&tabs[tab]);
    let at = s.menu.look.row.get(tab).copied().unwrap_or(0).min(list.len().saturating_sub(1));
    let style_words = [t("look.menu_style.new").to_owned(), t("look.menu_style.classic").to_owned()];
    let console_words = [console_name(false).to_owned(), console_name(true).to_owned()];
    let mut lines = Vec::new();
    let mut picked = 0;
    let mut n = 0;
    let mut pending_any = false;
    for section in &tabs[tab].sections {
        lines.push(Line::Heading(upper(t(section.title), chinese)));
        for item in &section.items {
            if n == at {
                picked = lines.len();
            }
            n += 1;
            lines.push(match *item {
                Item::Style => Line::Row {
                    label: t("look.menu_style.label").to_owned(),
                    value: style_words[usize::from(menu::classic(s))].clone(),
                    values: style_words.to_vec(),
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::Export => Line::Row {
                    label: t("look.share.export.label").to_owned(),
                    value: t("look.share.export.value").to_owned(),
                    values: vec![t("look.share.export.value").to_owned()],
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::Import => Line::Row {
                    label: t("look.share.import.label").to_owned(),
                    value: t("look.share.import.value").to_owned(),
                    values: vec![t("look.share.import.value").to_owned()],
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::Recommend => Line::Row {
                    label: t("recommend.row.label").to_owned(),
                    value: t("recommend.row.value").to_owned(),
                    values: vec![t("recommend.row.value").to_owned()],
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::Restart => Line::Row {
                    label: t("look.restart.label").to_owned(),
                    value: t("look.restart.value").to_owned(),
                    values: vec![t("look.restart.value").to_owned()],
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::KeyboardDriving => {
                    let on = mouse::keyboard_driving_wanted();
                    let pending = on != crate::vehicle::keyboard_driving();
                    pending_any |= pending;
                    Line::Row {
                        label: t("controls.keyboard_driving.label").to_owned(),
                        value: t(if on { "menu.choice.on" } else { "menu.choice.off" }).to_owned(),
                        values: vec![t("menu.choice.off").to_owned(), t("menu.choice.on").to_owned()],
                        control: Control::Switch(on),
                        dim: false,
                        pending,
                    }
                }
                Item::ControlProfile => {
                    let (label, value, _, _) = menu::control_row_info(menu::ControlRow::Profile);
                    Line::Row {
                        label: label.to_owned(),
                        value,
                        values: mouse::Profile::ALL.iter().map(|p| p.label().to_owned()).collect(),
                        control: Control::Choice,
                        dim: false,
                        pending: false,
                    }
                }
                Item::MnkEnabled => {
                    let (label, _, _, _) = menu::control_row_info(menu::ControlRow::Enabled);
                    let on = mouse::live_enabled();
                    Line::Row {
                        label: label.to_owned(),
                        value: t(if on { "menu.choice.on" } else { "menu.choice.off" }).to_owned(),
                        values: vec![t("menu.choice.off").to_owned(), t("menu.choice.on").to_owned()],
                        control: Control::Switch(on),
                        dim: mnk_locked_by_pad_env(),
                        pending: false,
                    }
                }
                Item::Bind(i) => {
                    let listening = s.menu.rebind.is_some_and(|rb| rb.control_idx == i);
                    let (label, bound, _, _) = menu::control_row_info(menu::ControlRow::Bind(i));
                    let dim = !listening && bound == "(unbound)";
                    let value = if listening { "[ Press key... ]".to_owned() } else { bound };
                    Line::Row {
                        label: label.to_owned(),
                        values: vec![value.clone()],
                        value,
                        control: Control::Keybind { listening },
                        dim,
                        pending: false,
                    }
                }
                Item::ResetControls => {
                    let (label, _, _, _) = menu::control_row_info(menu::ControlRow::ResetDefaults);
                    let target = mouse::Profile::Classic.label().to_owned();
                    Line::Row {
                        label: label.to_owned(),
                        value: target.clone(),
                        values: vec![target],
                        control: Control::Choice,
                        dim: false,
                        pending: false,
                    }
                }
                Item::Text => Line::Row {
                    label: t("look.text.label").to_owned(),
                    value: t(text_size(s).1).to_owned(),
                    values: TEXTS.iter().map(|x| t(x.1).to_owned()).collect(),
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::Heap => {
                    let read = super::extra::heap();
                    let pending = super::extra::asked().is_some_and(|a| Some(Some(a)) != read);
                    pending_any |= pending;
                    let shown = super::extra::asked().map(Some).or(read);
                    Line::Row {
                        label: t("look.heap.label").to_owned(),
                        value: shown.map_or_else(|| t("look.heap.unknown").to_owned(), heap_name),
                        values: super::extra::HEAPS.iter().map(|&mb| heap_name(Some(mb))).collect(),
                        control: Control::Choice,
                        dim: read.is_none(),
                        pending,
                    }
                }
                Item::Start(i) => {
                    let o = &super::extra::STARTS[i];
                    let at = super::extra::current(s, i);
                    let fixed = super::extra::fixed(i);
                    let values: Vec<String> = o.values.iter().map(|v| super::extra::name(v.1).to_owned()).collect();
                    let off_on = o.values.len() == 2 && o.values.iter().all(|v| v.1.starts_with("menu.choice.o"));
                    Line::Row {
                        label: t(&format!("look.start.{}.label", o.key)).to_owned(),
                        value: values[at].clone(),
                        control: if off_on { Control::Switch(o.values[at].0 == "1") } else { Control::Choice },
                        values,
                        dim: fixed,
                        pending: false,
                    }
                }
                Item::See => Line::Row {
                    label: t("look.see.label").to_owned(),
                    value: format!("{} %", menu::see(s)),
                    values: menu::SEES.iter().map(|v| format!("{v} %")).collect(),
                    control: Control::Choice,
                    dim: false,
                    pending: false,
                },
                Item::Console => {
                    let chosen = menu::series_s(s);
                    let pending = !menu::console_fixed() && chosen != series_s;
                    pending_any |= pending;
                    Line::Row {
                        label: t("look.console.label").to_owned(),
                        value: console_words[usize::from(chosen)].clone(),
                        values: console_words.to_vec(),
                        control: Control::Choice,
                        dim: menu::console_fixed(),
                        pending,
                    }
                }
                Item::Opt(o) => {
                    let opt = &s.opts[o];
                    let label = menu::setting_label(opt.def).to_owned();
                    match &opt.env {
                        Some((text, _)) => Line::Row {
                            label,
                            value: text.clone(),
                            values: vec![text.clone()],
                            control: Control::Choice,
                            dim: true,
                            pending: false,
                        },
                        None => {
                            let values: Vec<String> = std::iter::once(opt.display_text(None))
                                .chain((0..opt.def.choices.len()).map(|i| opt.display_text(Some(i))))
                                .collect();
                            let texts: Vec<&str> = opt.def.choices.iter().map(|c| c.text).collect();
                            let control = match opt.wanted {
                                Some(i) if texts == ["off", "on"] => Control::Switch(i == 1),
                                _ => Control::Choice,
                            };
                            let pending = opt.wanted != opt.running && matches!(opt.when(s.live), When::Start(_));
                            pending_any |= pending;
                            let values: Vec<String> = values.into_iter().enumerate().map(|(j, v)| with_size(s, opt, j.checked_sub(1), v)).collect();
                            let value = with_size(s, opt, opt.wanted, opt.display_text(opt.wanted));
                            Line::Row { label, value, values, control, dim: unused(s, opt), pending }
                        }
                    }
                }
            });
        }
    }
    let (help_title, help_text, options, mut notes) = match list.get(at) {
        Some(Item::Style) => (
            t("look.menu_style.label").to_owned(),
            t("look.menu_style.about").to_owned(),
            vec![(style_words[0].clone(), !menu::classic(s)), (style_words[1].clone(), menu::classic(s))],
            Vec::new(),
        ),
        Some(Item::Export) => (
            t("look.share.export.label").to_owned(),
            victory_core::i18n::format("look.share.export.about", &[&super::share::FILE_NAME]),
            Vec::new(),
            vec![t("look.share.effect").to_owned()],
        ),
        Some(Item::Import) => (
            t("look.share.import.label").to_owned(),
            t("look.share.import.about").to_owned(),
            Vec::new(),
            vec![t("look.share.effect").to_owned()],
        ),
        Some(Item::Recommend) => (
            t("recommend.row.label").to_owned(),
            t("recommend.row.about").to_owned(),
            Vec::new(),
            Vec::new(),
        ),
        Some(Item::Restart) => (
            t("look.restart.label").to_owned(),
            t("look.restart.about").to_owned(),
            Vec::new(),
            Vec::new(),
        ),
        Some(Item::KeyboardDriving) => (
            t("controls.keyboard_driving.label").to_owned(),
            t("controls.about.keyboard_driving").to_owned(),
            vec![
                (t("menu.choice.off").to_owned(), !mouse::keyboard_driving_wanted()),
                (t("menu.choice.on").to_owned(), mouse::keyboard_driving_wanted()),
            ],
            Vec::new(),
        ),
        Some(Item::ControlProfile) => {
            let (label, _, _, about) = menu::control_row_info(menu::ControlRow::Profile);
            let cur = mouse::profile();
            (
                label.to_owned(),
                about.to_owned(),
                mouse::Profile::ALL.iter().map(|&p| (p.label().to_owned(), p == cur)).collect(),
                vec![format!("\t{}", t("menu.effect.now"))],
            )
        }
        Some(Item::MnkEnabled) => {
            let (label, _, _, about) = menu::control_row_info(menu::ControlRow::Enabled);
            let on = mouse::live_enabled();
            let notes = if mnk_locked_by_pad_env() {
                vec![victory_core::i18n::format("menu.effect.env", &[&"VICTORY_CONTROLS", &"pad"])]
            } else {
                vec![format!("\t{}", t("menu.effect.now"))]
            };
            (
                label.to_owned(),
                about.to_owned(),
                vec![(t("menu.choice.off").to_owned(), !on), (t("menu.choice.on").to_owned(), on)],
                notes,
            )
        }
        Some(&Item::Bind(i)) => {
            let (label, _, _, about) = menu::control_row_info(menu::ControlRow::Bind(i));
            let listening = s.menu.rebind.is_some_and(|rb| rb.control_idx == i);
            let note = if listening {
                "Press any keyboard key or Mouse3/4/5 to bind. Esc cancels; Delete clears.".to_owned()
            } else {
                format!(
                    "\t{} Default: {} (controls.ini).",
                    t("menu.effect.now"),
                    mouse::CONTROLS[i].default_text
                )
            };
            (label.to_owned(), about.to_owned(), Vec::new(), vec![note])
        }
        Some(Item::ResetControls) => {
            let (label, _, _, about) = menu::control_row_info(menu::ControlRow::ResetDefaults);
            (
                label.to_owned(),
                about.to_owned(),
                Vec::new(),
                vec![format!("\t{}", t("menu.effect.now"))],
            )
        }
        Some(Item::Text) => (
            t("look.text.label").to_owned(),
            t("look.text.about").to_owned(),
            TEXTS.iter().map(|x| (t(x.1).to_owned(), x.0 == text_size(s).0)).collect(),
            Vec::new(),
        ),
        Some(Item::Heap) => {
            let read = super::extra::heap();
            let mut notes = vec![t("look.heap.admin").to_owned()];
            if read.is_none() {
                notes.push(t("look.heap.unknown").to_owned());
            }
            if let Some(a) = super::extra::asked() {
                notes.push(format!("\t{}", victory_core::i18n::format("look.heap.asked", &[&heap_name(Some(a))])));
            }
            (
                t("look.heap.label").to_owned(),
                t("look.heap.about").to_owned(),
                super::extra::HEAPS.iter().map(|&mb| (heap_name(Some(mb)), read == Some(Some(mb)))).collect(),
                notes,
            )
        }
        Some(&Item::Start(i)) => {
            let o = &super::extra::STARTS[i];
            let at = super::extra::current(s, i);
            let mut notes = if matches!(
                o.key,
                "display_mode"
                    | "graphics_preset"
                    | "sharpener"
                    | "ds_trigger_strength"
                    | "ds_lightbar"
                    | "haptics_gain"
                    | "sensitivity"
                    | "invert_y"
                    | "wheel_invert"
            ) || o.key.starts_with("panel_")
                || (o.key == "ds_haptics" && crate::modules::gameinput::dualsense_haptics_live())
                || (o.key == "mfg_unlocker" && super::extra::mfg_unlocker_live())
            {
                Vec::new()
            } else {
                vec![t("look.console.next").to_owned()]
            };
            if super::extra::fixed(i) {
                notes.push(victory_core::i18n::format("look.start.fixed_by", &[&o.first.unwrap_or("")]));
            }
            (
                t(&format!("look.start.{}.label", o.key)).to_owned(),
                t(&format!("look.start.{}.about", o.key)).to_owned(),
                o.values.iter().enumerate().map(|(j, v)| (super::extra::name(v.1).to_owned(), j == at)).collect(),
                notes,
            )
        }
        Some(Item::See) => (
            t("look.see.label").to_owned(),
            t("look.see.about").to_owned(),
            menu::SEES.iter().map(|&v| (format!("{v} %"), v == menu::see(s))).collect(),
            Vec::new(),
        ),
        Some(Item::Console) => {
            let chosen = menu::series_s(s);
            let mut notes = vec![t("look.console.next").to_owned()];
            if menu::console_fixed() {
                notes.push(t("look.console.cli").to_owned());
            }
            notes.push(format!("\t{}", victory_core::i18n::format("menu.status.this_run", &[&console_name(series_s)])));
            (
                t("look.console.label").to_owned(),
                t("look.console.about").to_owned(),
                vec![(console_words[0].clone(), !chosen), (console_words[1].clone(), chosen)],
                notes,
            )
        }
        Some(&Item::Opt(o)) => {
            let opt = &s.opts[o];
            // The default named for whose it is: the game's or the layer's.
            let layer = opt.def.target.layer_default().is_some();
            let short = victory_core::i18n::text(if layer { "menu.value.default" } else { "menu.value.title" });
            let shown = opt.display_text(None);
            let whose = t(if layer { "look.default.layer_name" } else { "look.default.title_name" });
            // "Default (Victory): DLSS ...", the value known after a colon.
            let detail = shown.strip_prefix(short).map(str::trim).and_then(|d| d.strip_prefix('(')).and_then(|d| d.strip_suffix(')'));
            let default_text = match detail {
                Some(d) if !d.is_empty() => format!("{whose}: {d}"),
                _ => whose.to_owned(),
            };
            let mut options = vec![(with_size(s, opt, None, default_text), opt.wanted.is_none())];
            options.extend((0..opt.def.choices.len()).map(|i| (with_size(s, opt, Some(i), opt.display_text(Some(i))), opt.wanted == Some(i))));
            let mut notes = Vec::new();
            if matches!(opt.def.key, "scaling_mode" | "upscaler_mode") {
                let (w, h) = output_size(s);
                notes.push(victory_core::i18n::format("look.res.output", &[&format!("{w} × {h}")]));
                if unused(s, opt) {
                    notes.push(t(if opt.def.key == "scaling_mode" { "look.res.unused_upscaler" } else { "look.res.needs_upscaler" }).to_owned());
                }
            }
            match (&opt.env, opt.def.env) {
                (Some((text, _)), Some(var)) => notes.push(victory_core::i18n::format("menu.effect.env", &[&var, text])),
                _ => {
                    let when = opt.when(s.live);
                    let soon = matches!(when, When::Now | When::Reset);
                    let running = if opt.wanted != opt.running && !soon {
                        victory_core::i18n::format("menu.status.this_run", &[&opt.display_text(opt.running)])
                    } else {
                        super::ours_status(opt.def.target)
                    };
                    notes.push(format!("{}\t{running}", super::file::when_localized(when)));
                }
            }
            if opt.env.is_none() {
                let key = if opt.def.target.layer_default().is_some() { "look.default.layer" } else { "look.default.title" };
                notes.push(format!("\t{}", t(key)));
            }
            if s.manager.is_none() && opt.def.target.in_block() {
                notes.push(t("menu.status.no_hooks").to_owned());
            }
            (menu::setting_label(opt.def).to_owned(), menu::setting_about(opt.def).to_owned(), options, notes)
        }
        None => (String::new(), String::new(), Vec::new(), Vec::new()),
    };
    if tabs[tab].sections.iter().any(|s| s.title == "look.section.untested") {
        notes.push(format!("\t{}", t("menu.page_about.untested")));
    }
    let foot_note = match &s.menu.note {
        Some(note) => Some(note.clone()),
        None if pending_any => Some(t("look.pending_restart").to_owned()),
        None => None,
    };
    View {
        chinese,
        series_s,
        pending_any,
        title: t("look.title").to_owned(),
        tabs: tabs.iter().map(|t_| upper(t(t_.name), chinese)).collect(),
        tab,
        lines,
        picked,
        scroll_override: s.menu.look.scroll,
        hover: s.menu.look.hover,
        help_title: upper(&help_title, chinese),
        help_text,
        options,
        choosing: s.menu.look.choosing,
        notes,
        foot_note,
        pad: s.menu.look.pad,
        ask_reset: s.menu.look.ask_reset,
        see: menu::see(s),
        text: text_size(s).2,
        words: Words {
            options: t("look.options").to_owned(),
            next_start: upper(t("menu.when.start"), chinese),
            buttons: [
                (upper(t("look.foot.reset_all"), chinese), 'Y'),
                (upper(t("look.foot.reset_default"), chinese), 'X'),
                (upper(t("look.foot.switch_tab"), chinese), 'T'),
                (upper(t("look.foot.select"), chinese), 'A'),
                (upper(t("look.foot.back"), chinese), 'B'),
            ],
            reset_title: upper(t("look.reset.title"), chinese),
            reset_text: t("look.reset.text").to_owned(),
            yes: upper(t("look.reset.yes"), chinese),
            no: upper(t("look.reset.no"), chinese),
        },
    }
}

fn opt_of<'a>(s: &'a State, key: &str) -> Option<&'a super::Opt> {
    s.opts.iter().find(|o| o.def.key == key)
}

/// The value an option has in the file (the environment's first), if any.
fn value_of(opt: &super::Opt) -> Option<f64> {
    match &opt.env {
        Some((_, v)) => Some(*v),
        None => opt.wanted.map(|i| opt.def.choices[i].value),
    }
}

/// The output size chosen (at the next start), else the console's default.
fn output_size(s: &State) -> (u32, u32) {
    match opt_of(s, "resolution").and_then(value_of) {
        Some(v) => victory_game::settings::size_of(v),
        None if crate::console::current() == crate::console::Console::SeriesS => (1920, 1080),
        None => (3840, 2160),
    }
}

/// Whether DLSS or FSR upscales (the default is the layer's DLSS or FSR).
fn upscaler_on(s: &State) -> bool {
    opt_of(s, "upscaler").and_then(value_of).is_none_or(|v| v != 0.0)
}

/// Whether the option does nothing as the others stand.
fn unused(s: &State, opt: &super::Opt) -> bool {
    match opt.def.key {
        "scaling_mode" => upscaler_on(s),
        "upscaler_mode" => !upscaler_on(s),
        _ => false,
    }
}

/// The render size of a value of the render scale or of the upscaler's mode,
/// after its name: "2/3 · 1280 × 720".
fn with_size(s: &State, opt: &super::Opt, pick: Option<usize>, text: String) -> String {
    let (w, h) = output_size(s);
    let size = match opt.def.key {
        "scaling_mode" => {
            let i = match pick {
                Some(i) => Some(i),
                None => opt.title.map(|v| v as usize),
            };
            i.and_then(|i| opt.def.choices.get(i)).and_then(|c| {
                let (a, b) = c.text.split_once('/')?;
                let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
                Some(((w as f64 * a / b).round() as u32, (h as f64 * a / b).round() as u32))
            })
        }
        "upscaler_mode" => {
            let r = match &opt.env {
                Some((_, v)) => *v,
                None => pick.map_or(0.5, |i| opt.def.choices[i].value),
            };
            let side = |x: u32| (((x as f64 * r) / 16.0).round() as u32 * 16).max(16);
            Some((side(w), side(h)))
        }
        _ => None,
    };
    match size {
        Some((a, b)) => format!("{text} · {a} × {b}"),
        None => text,
    }
}

/// Shows the menu as it stands in the painted look, from the next present on.
/// False if it cannot be (the caller shows the classic panel).
pub(super) fn show(s: &State) -> bool {
    if s.opts.is_empty() {
        return false;
    }
    let v = view(s);
    // A first painting here, small, tells whether GDI paints at all.
    if paint(&v, 320, 180).is_none() {
        return false;
    }
    victory_gpu::overlay::show_painted(Arc::new(move |w, h| paint(&v, w, h)));
    true
}

// --------------------------------------------------- reference layout & hits

type Rect = (f32, f32, f32, f32);

const HEADER_BOTTOM: f32 = 130.0;
const CLOSE_RECT: Rect = (1838.0, 26.0, 1884.0, 64.0);
const TAB_Y0: f32 = 77.0;
const TAB_Y1: f32 = 112.0;
const TAB_ROOM_X0: f32 = 76.0;
const TAB_ROOM_X1: f32 = 985.0;
const TAB_PAD_X: f32 = 16.0;
const TAB_GAP: f32 = 8.0;
const TAB_SLANT: f32 = 6.0;
const TAB_FADE: f32 = 56.0;

const LIST_TOP: f32 = 171.0;
const LIST_BOTTOM: f32 = 850.0;
const ROW_X0: f32 = 33.0;
const ROW_X1: f32 = 970.0;
const CHOICE_PILL_X0: f32 = 575.0;
const CHOICE_PILL_X1: f32 = 954.0;
const CHEVRON_L_X0: f32 = 575.0;
const CHEVRON_L_X1: f32 = 620.0;
const CHEVRON_R_X0: f32 = 909.0;
const CHEVRON_R_X1: f32 = 954.0;

const CARD_X0: f32 = 1148.0;
const CARD_X1: f32 = 1888.0;
const CARD_Y0: f32 = 158.0;
const CARD_Y1: f32 = 972.0;
const HELP_X0: f32 = 1182.0;
const HELP_X1: f32 = 1864.0;

const FOOTER_TOP: f32 = 994.0;

const MODAL_RECT: Rect = (520.0, 330.0, 1400.0, 750.0);
const RESET_YES_RECT: Rect = (960.0, 658.0, 1150.0, 714.0);
const RESET_NO_RECT: Rect = (1170.0, 658.0, 1356.0, 714.0);

#[derive(Clone, Copy, Debug)]
struct RowHit {
    row_idx: usize,
    rect: Rect,
    prev_rect: Option<Rect>,
    next_rect: Option<Rect>,
}

/// Pure geometric layout in `1920 x 1080` reference coordinates shared by
/// [`hit_test`] and [`paint`].
#[derive(Clone, Debug)]
struct HitLayout {
    ask_reset: bool,
    close: Rect,
    reset_yes: Rect,
    reset_no: Rect,
    /// Unclipped `(x0, x1)` of every tab in reference coordinates (after horizontal tab shift).
    tab_spans: Vec<(f32, f32)>,
    tab_row_len: f32,
    tab_shift: f32,
    /// Visible clickable tab boxes `(tab_idx, rect)`.
    tabs: Vec<(usize, Rect)>,
    /// Unscrolled `(y0, y1)` of every `Line` in `v.lines`.
    ys: Vec<(f32, f32)>,
    content_end: f32,
    scroll: f32,
    max_scroll: f32,
    rows: Vec<RowHit>,
    help_lines: Vec<String>,
    options: Vec<(usize, Rect)>,
}

/// Maps window client pixel `(x, y)` inside a `w x h` client area into the
/// centered 16:9 `1920 x 1080` reference coordinate space (accounting for
/// pillarbox bars on ultrawide and letterbox bars on taller aspects).
fn client_to_ref(x: i32, y: i32, w: i32, h: i32) -> (f32, f32) {
    if w <= 0 || h <= 0 {
        return (-1.0, -1.0);
    }
    let (wf, hf) = (w as f32, h as f32);
    let k = (wf / 1920.0).min(hf / 1080.0);
    if k <= 0.0 {
        return (-1.0, -1.0);
    }
    let ox = (wf - 1920.0 * k) * 0.5;
    let oy = (hf - 1080.0 * k) * 0.5;
    ((x as f32 - ox) / k, (y as f32 - oy) / k)
}

fn in_rect((x0, y0, x1, y1): Rect, rx: f32, ry: f32) -> bool {
    (x0..=x1).contains(&rx) && (y0..=y1).contains(&ry)
}

fn hit_test(layout: &HitLayout, rx: f32, ry: f32) -> Option<HitTarget> {
    if layout.ask_reset {
        if in_rect(layout.reset_yes, rx, ry) {
            return Some(HitTarget::ResetYes);
        }
        if in_rect(layout.reset_no, rx, ry) {
            return Some(HitTarget::ResetNo);
        }
        if in_rect(layout.close, rx, ry) {
            return Some(HitTarget::Close);
        }
        return None;
    }
    if in_rect(layout.close, rx, ry) {
        return Some(HitTarget::Close);
    }
    for &(idx, rect) in &layout.tabs {
        if in_rect(rect, rx, ry) {
            return Some(HitTarget::Tab(idx));
        }
    }
    for row in &layout.rows {
        if in_rect(row.rect, rx, ry) {
            if let Some(prev) = row.prev_rect
                && in_rect(prev, rx, ry)
            {
                return Some(HitTarget::RowPrev(row.row_idx));
            }
            if let Some(next) = row.next_rect
                && in_rect(next, rx, ry)
            {
                return Some(HitTarget::RowNext(row.row_idx));
            }
            return Some(HitTarget::Row(row.row_idx));
        }
    }
    for &(opt_idx, rect) in &layout.options {
        if in_rect(rect, rx, ry) {
            return Some(HitTarget::Option(opt_idx));
        }
    }
    None
}

fn ref_px(v: f32, text_scale: f32) -> u32 {
    (v * text_scale).round().max(8.0) as u32
}

fn build_hit_layout(v: &View) -> HitLayout {
    let mut measurer = Canvas::new(16, 16, v.chinese);
    let ref_tab_font = (TITLE_FACE, ref_px(27.0, v.text), 400);
    let widths: Vec<f32> = v
        .tabs
        .iter()
        .map(|name| {
            let tw = measurer
                .as_mut()
                .map_or_else(|| name.chars().count() as f32 * 14.0 * v.text, |c| c.width(name, ref_tab_font));
            tw + 2.0 * TAB_PAD_X
        })
        .collect();
    let mut starts = Vec::with_capacity(widths.len());
    let mut x = 0.0;
    for wd in &widths {
        starts.push(x);
        x += wd + TAB_GAP;
    }
    let tab_row_len = if widths.is_empty() { 0.0 } else { x - TAB_GAP };
    let room = TAB_ROOM_X1 - TAB_ROOM_X0;
    let active_tab = v.tab.min(widths.len().saturating_sub(1));
    let shown_end = if widths.is_empty() {
        0.0
    } else {
        starts[active_tab] + widths[active_tab] + if active_tab + 1 < widths.len() { TAB_FADE } else { 0.0 }
    };
    let tab_shift = (shown_end - room).max(0.0).min((tab_row_len - room).max(0.0));
    let mut tab_spans = Vec::with_capacity(widths.len());
    let mut tabs = Vec::with_capacity(widths.len());
    for i in 0..widths.len() {
        let x0 = TAB_ROOM_X0 + starts[i] - tab_shift;
        let x1 = x0 + widths[i];
        tab_spans.push((x0, x1));
        let cx0 = x0.max(TAB_ROOM_X0);
        let cx1 = x1.min(TAB_ROOM_X1);
        if cx1 - cx0 > 6.0 {
            tabs.push((i, (cx0, TAB_Y0, cx1, TAB_Y1)));
        }
    }

    let mut ys: Vec<(f32, f32)> = Vec::with_capacity(v.lines.len());
    let mut y = LIST_TOP;
    for (i, l) in v.lines.iter().enumerate() {
        if matches!(l, Line::Heading(_)) && i > 0 {
            y += 30.0;
        }
        ys.push((y, y + 68.0));
        y += 68.0;
    }
    let content_end = y;
    let max_scroll = (content_end - LIST_BOTTOM).max(0.0);
    let scroll = match v.scroll_override {
        Some(sc) => sc.clamp(0.0, max_scroll),
        None => {
            let mut auto_scroll: f32 = 0.0;
            if let Some(&(_, end)) = ys.get(v.picked) {
                let at = v.picked;
                let first = if at > 0 && matches!(v.lines[at - 1], Line::Heading(_)) { at - 1 } else { at };
                if end > LIST_BOTTOM {
                    auto_scroll = end - LIST_BOTTOM;
                }
                if ys[first].0 - auto_scroll < LIST_TOP {
                    auto_scroll = ys[first].0 - LIST_TOP;
                }
            }
            auto_scroll.clamp(0.0, max_scroll)
        }
    };

    let mut rows = Vec::new();
    let mut row_ordinal = 0usize;
    for (l, &(y0, y1)) in v.lines.iter().zip(&ys) {
        if let Line::Row { values, control, .. } = l {
            let idx = row_ordinal;
            row_ordinal += 1;
            let (ry0, ry1) = (y0 - scroll, y1 - scroll);
            if ry0 < LIST_TOP - 0.5 || ry1 > LIST_BOTTOM + 0.5 {
                continue;
            }
            let has_chevrons = matches!(control, Control::Choice) && values.len() > 1;
            rows.push(RowHit {
                row_idx: idx,
                rect: (ROW_X0, ry0, ROW_X1, ry1),
                prev_rect: has_chevrons.then_some((CHEVRON_L_X0, ry0, CHEVRON_L_X1, ry1)),
                next_rect: has_chevrons.then_some((CHEVRON_R_X0, ry0, CHEVRON_R_X1, ry1)),
            });
        }
    }

    let ref_help_font = (BODY_FACE, ref_px(25.0, v.text), 400);
    let help_lines = measurer.as_mut().map_or_else(
        || if v.help_text.is_empty() { Vec::new() } else { vec![v.help_text.clone()] },
        |c| c.wrap(&v.help_text, ref_help_font, HELP_X1 - HELP_X0),
    );
    let mut hy = LIST_TOP + 109.0 + 39.0 * help_lines.len() as f32;
    let mut options = Vec::new();
    if v.options.len() > 1 {
        hy += 18.0 + 40.0;
        for n in 0..v.options.len() {
            if hy > CARD_Y1 - 24.0 {
                break;
            }
            options.push((n, (HELP_X0 - 8.0, hy - 19.0, HELP_X1, hy + 19.0)));
            hy += 38.0;
        }
    }

    HitLayout {
        ask_reset: v.ask_reset,
        close: CLOSE_RECT,
        reset_yes: RESET_YES_RECT,
        reset_no: RESET_NO_RECT,
        tab_spans,
        tab_row_len,
        tab_shift,
        tabs,
        ys,
        content_end,
        scroll,
        max_scroll,
        rows,
        help_lines,
        options,
    }
}

// ---------------------------------------------------------------- painting

type Rgb = (u8, u8, u8);

// Vice City Obsidian-Plum palette (matching VIctory-MA theme).
const BG_TL: Rgb = (0x0E, 0x0B, 0x17);
const BG_TR: Rgb = (0x17, 0x11, 0x28);
const BG_BL: Rgb = (0x0A, 0x08, 0x12);
const BG_BR: Rgb = (0x13, 0x0D, 0x20);
const SURFACE: Rgb = (0x15, 0x10, 0x22);
const SURFACE_ALT: Rgb = (0x12, 0x0E, 0x1D);
const WELL: Rgb = (0x0A, 0x08, 0x12);
const BORDER: Rgb = (0x3E, 0x30, 0x5A);
const BORDER_SOFT: Rgb = (0x2A, 0x21, 0x40);
const DIVIDER: Rgb = (0x2C, 0x22, 0x43);
const ROW_HI_L: Rgb = (0x26, 0x1B, 0x3F);
const ROW_HI_R: Rgb = (0x32, 0x22, 0x52);
const ROW_HI_BORDER: Rgb = (0x68, 0x42, 0x8A);
const TAB_ACTIVE: Rgb = (0x2C, 0x1E, 0x44);
const TAB_HOVER: Rgb = (0x1F, 0x17, 0x32);
const BADGE_MINT_BG: Rgb = (0x0F, 0x2E, 0x26);
const BADGE_AMBER_BG: Rgb = (0x34, 0x24, 0x10);
const BADGE_PINK_BG: Rgb = (0x36, 0x13, 0x2A);
const BADGE_CYAN_BG: Rgb = (0x0E, 0x2A, 0x36);
const SCROLL_TRACK: Rgb = (0x16, 0x11, 0x24);
const SCROLL_THUMB: Rgb = (0x6A, 0x56, 0x94);
const PINK: Rgb = (0xFF, 0x4F, 0xA3);
const CYAN: Rgb = (0x5C, 0xEB, 0xFF);
const MINT: Rgb = (0x5C, 0xFF, 0xB8);
const AMBER: Rgb = (0xFF, 0xBE, 0x5C);
const TEXT: Rgb = (0xEE, 0xE9, 0xF8);
const LABEL: Rgb = (0xC8, 0xC0, 0xDE);
const MUTED: Rgb = (0x90, 0x86, 0xAC);
const SHADOW: Rgb = (0x05, 0x03, 0x0A);

const TITLE_FACE: &str = "Bahnschrift SemiBold Condensed";
const HEAD_FACE: &str = "Bahnschrift SemiBold Condensed";
const BODY_FACE: &str = "Verdana";
const CHINESE_FACE: &str = "Microsoft YaHei UI";

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels_per_meter: i32,
    y_pels_per_meter: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

#[repr(C)]
struct GdiSize {
    cx: i32,
    cy: i32,
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn CreateDIBSection(
        hdc: *mut c_void,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, object: *mut c_void) -> *mut c_void;
    fn DeleteObject(object: *mut c_void) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face: *const u16,
    ) -> *mut c_void;
    fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
    fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
    fn TextOutW(hdc: *mut c_void, x: i32, y: i32, text: *const u16, count: i32) -> i32;
    fn GetTextExtentPoint32W(hdc: *mut c_void, text: *const u16, count: i32, size: *mut GdiSize) -> i32;
    fn GdiFlush() -> i32;
}

const TRANSPARENT: i32 = 1;
const ANTIALIASED_QUALITY: u32 = 4;
const DEFAULT_CHARSET: u32 = 1;

type Font = (&'static str, u32, i32);

/// A 32-bit BGRA DIB canvas with a dedicated offscreen scratch GDI DC/DIB for
/// glyph rasterisation: shapes composite straight alpha directly into `bits`,
/// while GDI `TextOutW` renders white glyphs onto the zeroed scratch DIB so
/// anti-aliased fringes composite cleanly via [`Canvas::put`] without ever
/// zeroing the destination alpha channel.
struct Canvas {
    dc: *mut c_void,
    bitmap: *mut c_void,
    old: *mut c_void,
    bits: *mut u8,
    w: i32,
    h: i32,
    scratch_dc: *mut c_void,
    scratch_bmp: *mut c_void,
    scratch_old: *mut c_void,
    scratch_bits: *mut u8,
    scratch_w: i32,
    scratch_h: i32,
    fonts: HashMap<Font, *mut c_void>,
    chinese: bool,
}

impl Canvas {
    fn new(w: u32, h: u32, chinese: bool) -> Option<Canvas> {
        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: size_of::<BitmapInfoHeader>() as u32,
                width: w as i32,
                height: -(h as i32),
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        // SAFETY: a memory DC and top-down 32-bit DIB section of our own, released in `Drop`.
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, std::ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT);
            Some(Canvas {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                w: w as i32,
                h: h as i32,
                scratch_dc: std::ptr::null_mut(),
                scratch_bmp: std::ptr::null_mut(),
                scratch_old: std::ptr::null_mut(),
                scratch_bits: std::ptr::null_mut(),
                scratch_w: 0,
                scratch_h: 0,
                fonts: HashMap::new(),
                chinese,
            })
        }
    }

    fn ensure_scratch(&mut self, min_w: i32, min_h: i32) -> bool {
        if !self.scratch_dc.is_null()
            && !self.scratch_bmp.is_null()
            && !self.scratch_bits.is_null()
            && self.scratch_w >= min_w
            && self.scratch_h >= min_h
        {
            return true;
        }
        let nw = self.scratch_w.max(min_w).max(256);
        let nh = self.scratch_h.max(min_h).max(96);
        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: size_of::<BitmapInfoHeader>() as u32,
                width: nw,
                height: -nh,
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        // SAFETY: allocates or grows the owned offscreen scratch DC and 32-bit DIB; cleaned up in `Drop`.
        unsafe {
            if self.scratch_dc.is_null() {
                let sdc = CreateCompatibleDC(std::ptr::null_mut());
                if sdc.is_null() {
                    return false;
                }
                SetBkMode(sdc, TRANSPARENT);
                SetTextColor(sdc, 0x00FF_FFFF);
                self.scratch_dc = sdc;
            }
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(self.scratch_dc, &info, 0, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                return false;
            }
            if !self.scratch_bmp.is_null() {
                SelectObject(self.scratch_dc, bmp);
                DeleteObject(self.scratch_bmp);
            } else {
                self.scratch_old = SelectObject(self.scratch_dc, bmp);
            }
            self.scratch_bmp = bmp;
            self.scratch_bits = bits.cast();
            self.scratch_w = nw;
            self.scratch_h = nh;
            true
        }
    }

    fn px(&mut self) -> &mut [u8] {
        // SAFETY: `self.bits` owns `self.w * self.h * 4` bytes for the lifetime of `Canvas`.
        unsafe {
            GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize)
        }
    }

    fn font(&mut self, (face, px, weight): Font) -> *mut c_void {
        let face = if self.chinese { CHINESE_FACE } else { face };
        *self.fonts.entry((face, px, weight)).or_insert_with(|| {
            let name: Vec<u16> = face.encode_utf16().chain([0]).collect();
            // SAFETY: creates a GDI font handle owned by `self.fonts` and deleted in `Drop`.
            unsafe { CreateFontW(-(px as i32), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, 0, 0, ANTIALIASED_QUALITY, 0, name.as_ptr()) }
        })
    }

    fn width(&mut self, text: &str, font: Font) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let f = self.font(font);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = GdiSize { cx: 0, cy: 0 };
        // SAFETY: `self.dc` and `f` are valid GDI handles; `wide` and `size` live through the call.
        unsafe {
            SelectObject(self.dc, f);
            GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size);
        }
        size.cx as f32
    }

    /// Anti-aliased text at `x` with its vertical middle at `mid`, rasterised via
    /// the scratch DIB and composited with a 1px drop shadow.
    fn text(&mut self, x: f32, mid: f32, text: &str, font: Font, rgb: Rgb) {
        if text.is_empty() {
            return;
        }
        let f = self.font(font);
        if f.is_null() {
            return;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = GdiSize { cx: 0, cy: 0 };
        // SAFETY: `self.dc` and `f` are valid GDI handles; `wide` and `size` live through the call.
        unsafe {
            SelectObject(self.dc, f);
            GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size);
        }
        let (tw, th) = (size.cx, size.cy);
        if tw <= 0 || th <= 0 {
            return;
        }
        let (rw, rh) = (tw + 8, th + 8);
        if !self.ensure_scratch(rw, rh) {
            return;
        }
        let sw = self.scratch_w as usize;
        // SAFETY: `scratch_bits` owns `scratch_w * scratch_h * 4` bytes and `rw <= scratch_w`, `rh <= scratch_h`.
        unsafe {
            let scratch = std::slice::from_raw_parts_mut(self.scratch_bits, (self.scratch_w * self.scratch_h * 4) as usize);
            for sy in 0..rh as usize {
                let off = sy * sw * 4;
                scratch[off..off + (rw as usize) * 4].fill(0);
            }
            SelectObject(self.scratch_dc, f);
            SetBkMode(self.scratch_dc, TRANSPARENT);
            SetTextColor(self.scratch_dc, 0x00FF_FFFF);
            TextOutW(self.scratch_dc, 2, 2, wide.as_ptr(), wide.len() as i32);
            GdiFlush();
        }

        let top = mid - font.1 as f32 * if font.0 == BODY_FACE { 0.70 } else { 0.62 };
        let ox = x.round() as i32;
        let oy = top.round() as i32;
        let want_shadow = u16::from(rgb.0) + u16::from(rgb.1) + u16::from(rgb.2) >= 180;
        let (cw, ch) = (self.w, self.h);
        // SAFETY: `self.bits` and `self.scratch_bits` are disjoint owned DIB buffers; GDI is flushed.
        let (dst, scratch) = unsafe {
            (
                std::slice::from_raw_parts_mut(self.bits, (cw * ch * 4) as usize),
                std::slice::from_raw_parts(self.scratch_bits, (self.scratch_w * self.scratch_h * 4) as usize),
            )
        };
        if want_shadow {
            for sy in 0..rh {
                let row_off = (sy as usize) * sw * 4;
                let dy = oy + sy - 2 + 1;
                if dy < 0 || dy >= ch {
                    continue;
                }
                for sx in 0..rw {
                    let g = scratch[row_off + (sx as usize) * 4 + 1];
                    if g != 0 {
                        let cov = f32::from(g) / 255.0;
                        Self::put(dst, cw, ch, ox + sx - 2 + 1, dy, SHADOW, cov * 0.72, true);
                    }
                }
            }
        }
        for sy in 0..rh {
            let row_off = (sy as usize) * sw * 4;
            let dy = oy + sy - 2;
            if dy < 0 || dy >= ch {
                continue;
            }
            for sx in 0..rw {
                let g = scratch[row_off + (sx as usize) * 4 + 1];
                if g != 0 {
                    let cov = f32::from(g) / 255.0;
                    Self::put(dst, cw, ch, ox + sx - 2, dy, rgb, cov, true);
                }
            }
        }
    }

    fn text_right(&mut self, right: f32, mid: f32, text: &str, font: Font, rgb: Rgb) {
        let w = self.width(text, font);
        self.text(right - w, mid, text, font, rgb);
    }

    fn text_center(&mut self, cx: f32, mid: f32, text: &str, font: Font, rgb: Rgb) {
        let w = self.width(text, font);
        self.text(cx - w / 2.0, mid, text, font, rgb);
    }

    /// `text` cut with "…" to fit `room`.
    fn fitted(&mut self, text: &str, font: Font, room: f32) -> String {
        if self.width(text, font) <= room {
            return text.to_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        for n in (0..chars.len()).rev() {
            let cut = chars[..n].iter().collect::<String>().trim_end().to_owned() + "…";
            if self.width(&cut, font) <= room {
                return cut;
            }
        }
        String::new()
    }

    /// `text` broken into lines no wider than `room`.
    fn wrap(&mut self, text: &str, font: Font, room: f32) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = String::new();
        let cjk = text.chars().any(|c| victory_core::i18n::char_width(c) > 1);
        let pieces: Vec<String> =
            if cjk { text.chars().map(String::from).collect() } else { text.split_whitespace().map(|w| format!("{w} ")).collect() };
        for p in pieces {
            let next = format!("{line}{p}");
            if !line.is_empty() && self.width(next.trim_end(), font) > room {
                lines.push(line.trim_end().to_owned());
                line = p;
            } else {
                line = next;
            }
        }
        if !line.trim().is_empty() {
            lines.push(line.trim_end().to_owned());
        }
        lines
    }

    /// Straight-alpha Porter-Duff `rgb` over pixel `(x, y)` by `a`; when `solid`
    /// is false, tints RGB while preserving the pixel's translucent backdrop alpha.
    #[allow(clippy::too_many_arguments)]
    fn put(px: &mut [u8], w: i32, h: i32, x: i32, y: i32, (r, g, b): Rgb, a: f32, solid: bool) {
        if x < 0 || y < 0 || x >= w || y >= h || a <= 0.0 {
            return;
        }
        let a = a.min(1.0);
        let i = (y * w + x) as usize * 4;
        let p = &mut px[i..i + 4];
        if solid {
            let old_a = f32::from(p[3]) / 255.0;
            let out_a = a + old_a * (1.0 - a);
            let w_src = if out_a > 1e-6 { (a / out_a).clamp(0.0, 1.0) } else { 1.0 };
            p[0] = mix(p[0], b, w_src);
            p[1] = mix(p[1], g, w_src);
            p[2] = mix(p[2], r, w_src);
            p[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        } else {
            p[0] = mix(p[0], b, a);
            p[1] = mix(p[1], g, a);
            p[2] = mix(p[2], r, a);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, rgb: Rgb, a: f32, solid: bool) {
        let (w, h) = (self.w, self.h);
        let px = self.px();
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(h) {
            let cy = (y1.min(y as f32 + 1.0) - y0.max(y as f32)).clamp(0.0, 1.0);
            for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(w) {
                let cx = (x1.min(x as f32 + 1.0) - x0.max(x as f32)).clamp(0.0, 1.0);
                Self::put(px, w, h, x, y, rgb, a * cx * cy, solid);
            }
        }
    }

    fn gradient(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, left: Rgb, right: Rgb) {
        let (w, h) = (self.w, self.h);
        let px = self.px();
        let span = (x1 - x0).max(1.0);
        for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(w) {
            let t = ((x as f32 + 0.5 - x0) / span).clamp(0.0, 1.0);
            let cx = (x1.min(x as f32 + 1.0) - x0.max(x as f32)).clamp(0.0, 1.0);
            let c = mix_rgb(left, right, t);
            for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(h) {
                let cy = (y1.min(y as f32 + 1.0) - y0.max(y as f32)).clamp(0.0, 1.0);
                Self::put(px, w, h, x, y, c, cx * cy, true);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn outline(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, t: f32, rgb: Rgb, a: f32) {
        self.rect(x0, y0, x1, y0 + t, rgb, a, true);
        self.rect(x0, y1 - t, x1, y1, rgb, a, true);
        self.rect(x0, y0 + t, x0 + t, y1 - t, rgb, a, true);
        self.rect(x1 - t, y0 + t, x1, y1 - t, rgb, a, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn pill_box(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, border_t: f32, fill: Rgb, rim: Rgb) {
        self.rect(x0, y0, x1, y1, fill, 1.0, true);
        self.outline(x0, y0, x1, y1, border_t, rim, 1.0);
    }

    /// A shape by its signed distance (negative inside) over its box, smoothed at the edge.
    fn shape(&mut self, (x0, y0, x1, y1): (f32, f32, f32, f32), rgb: Rgb, a: f32, solid: bool, d: impl Fn(f32, f32) -> f32) {
        let (w, h) = (self.w, self.h);
        let px = self.px();
        for y in (y0.floor() as i32 - 1).max(0)..(y1.ceil() as i32 + 1).min(h) {
            for x in (x0.floor() as i32 - 1).max(0)..(x1.ceil() as i32 + 1).min(w) {
                let cover = (0.5 - d(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
                if cover > 0.0 {
                    Self::put(px, w, h, x, y, rgb, a * cover, solid);
                }
            }
        }
    }

    fn capsule(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: Rgb) {
        let r = h / 2.0;
        let (ax, bx, cy) = (x + r, x + w - r, y + r);
        self.shape((x, y, x + w, y + h), rgb, 1.0, true, |px, py| {
            let qx = px.clamp(ax, bx);
            ((px - qx).powi(2) + (py - cy).powi(2)).sqrt() - r
        });
    }

    fn capsule_outline(&mut self, x: f32, y: f32, w: f32, h: f32, t: f32, rgb: Rgb) {
        let r = h / 2.0;
        let (ax, bx, cy) = (x + r, x + w - r, y + r);
        self.shape((x - t, y - t, x + w + t, y + h + t), rgb, 1.0, true, |px, py| {
            let qx = px.clamp(ax, bx);
            (((px - qx).powi(2) + (py - cy).powi(2)).sqrt() - r).abs() - t / 2.0
        });
    }

    fn disc(&mut self, cx: f32, cy: f32, r: f32, rgb: Rgb) {
        self.shape((cx - r, cy - r, cx + r, cy + r), rgb, 1.0, true, |px, py| ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r);
    }

    fn ring(&mut self, cx: f32, cy: f32, r: f32, t: f32, rgb: Rgb) {
        self.shape((cx - r - t, cy - r - t, cx + r + t, cy + r + t), rgb, 1.0, true, |px, py| {
            (((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r).abs() - t / 2.0
        });
    }

    fn line(&mut self, (ax, ay): (f32, f32), (bx, by): (f32, f32), t: f32, rgb: Rgb) {
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let r = t / 2.0;
        let b = (ax.min(bx) - r, ay.min(by) - r, ax.max(bx) + r, ay.max(by) + r);
        self.shape(b, rgb, 1.0, true, |px, py| {
            let s = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
            ((px - ax - s * dx).powi(2) + (py - ay - s * dy).powi(2)).sqrt() - r
        });
    }

    /// A chevron pointing left or right, its middle at `(x, y)`, `h` high.
    fn chevron(&mut self, x: f32, y: f32, h: f32, right: bool, rgb: Rgb) {
        let w = h * 0.45 * if right { 1.0 } else { -1.0 };
        let t = (h * 0.14).max(1.5);
        self.line((x - w / 2.0, y - h / 2.0), (x + w / 2.0, y), t, rgb);
        self.line((x + w / 2.0, y), (x - w / 2.0, y + h / 2.0), t, rgb);
    }

    /// Converts the BGRA DIB directly to straight-alpha RGBA `[r, g, b, a]`.
    fn finish(mut self) -> Vec<[u8; 4]> {
        self.px().chunks_exact(4).map(|p| [p[2], p[1], p[0], p[3]]).collect()
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: deselects bitmaps and deletes DCs before deleting cached font objects.
        unsafe {
            if !self.scratch_dc.is_null() {
                if !self.scratch_bmp.is_null() {
                    SelectObject(self.scratch_dc, self.scratch_old);
                    DeleteObject(self.scratch_bmp);
                }
                DeleteDC(self.scratch_dc);
            }
            SelectObject(self.dc, self.old);
            DeleteDC(self.dc);
            DeleteObject(self.bitmap);
            for &f in self.fonts.values() {
                DeleteObject(f);
            }
        }
    }
}

fn mix(a: u8, b: u8, t: f32) -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round().clamp(0.0, 255.0) as u8
}

fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    (mix(a.0, b.0, t), mix(a.1, b.1, t), mix(a.2, b.2, t))
}

/// The reference's measures scaled into the picture: `k` reference pixels to one, and the
/// 16:9 area's corner.
#[derive(Clone, Copy)]
struct Geo {
    k: f32,
    ox: f32,
    oy: f32,
    /// The text's own scale ([`TEXTS`]).
    text: f32,
}

impl Geo {
    fn x(&self, v: f32) -> f32 {
        self.ox + v * self.k
    }
    fn y(&self, v: f32) -> f32 {
        self.oy + v * self.k
    }
    fn s(&self, v: f32) -> f32 {
        v * self.k
    }
    fn px(&self, v: f32) -> u32 {
        (v * self.k * self.text).round().max(8.0) as u32
    }
}

fn semantic_choice_color(value: &str, dim: bool, pending: bool, yes_no: (&str, &str)) -> Rgb {
    if dim {
        MUTED
    } else if pending {
        AMBER
    } else if value.eq_ignore_ascii_case(yes_no.1)
        || value.eq_ignore_ascii_case("off")
        || value == "0"
        || value == "0 %"
    {
        MUTED
    } else if value.eq_ignore_ascii_case(yes_no.0)
        || value.eq_ignore_ascii_case("on")
    {
        MINT
    } else {
        CYAN
    }
}

/// A row's control at the right of the list, its middle at `mid`.
#[allow(clippy::too_many_arguments)]
fn draw_control(
    c: &mut Canvas,
    geo: Geo,
    control: Control,
    value: &str,
    values: &[String],
    mid: f32,
    row_idx: usize,
    hover: Option<HitTarget>,
    picked: bool,
    dim: bool,
    pending: bool,
    font: Font,
    yes_no: (&str, &str),
) {
    let border_t = geo.s(1.3).max(1.0);
    let chevron_h = geo.s(15.0);
    match control {
        Control::Switch(on) => {
            let (x, wd, ht) = (geo.x(888.0), geo.s(66.0), geo.s(30.0));
            let (track, rim, knob) = if on {
                (BADGE_MINT_BG, if dim { BORDER } else { MINT }, if dim { MUTED } else { MINT })
            } else {
                (WELL, BORDER, MUTED)
            };
            c.capsule(x, mid - ht / 2.0, wd, ht, track);
            c.capsule_outline(x, mid - ht / 2.0, wd, ht, border_t, rim);
            let r = ht / 2.0 - geo.s(4.0);
            let cx = if on { x + wd - ht / 2.0 } else { x + ht / 2.0 };
            c.disc(cx, mid, r, knob);
            let lbl_col = if dim {
                MUTED
            } else if pending {
                AMBER
            } else if on {
                MINT
            } else {
                MUTED
            };
            c.text_right(geo.x(872.0), mid, if on { yes_no.0 } else { yes_no.1 }, font, lbl_col);
        }
        Control::Choice => {
            let (px0, px1) = (geo.x(CHOICE_PILL_X0), geo.x(CHOICE_PILL_X1));
            let pill_h = geo.s(42.0);
            let (py0, py1) = (mid - pill_h / 2.0, mid + pill_h / 2.0);
            let val_col = semantic_choice_color(value, dim, pending, yes_no);
            let rim = if picked && !dim {
                mix_rgb(BORDER_SOFT, val_col, 0.45)
            } else {
                BORDER_SOFT
            };
            c.pill_box(px0, py0, px1, py1, border_t, WELL, rim);
            let val_font = (BODY_FACE, geo.px(21.0), if picked { 600 } else { 400 });
            if values.len() > 1 {
                let left_cx = geo.x((CHEVRON_L_X0 + CHEVRON_L_X1) * 0.5);
                let right_cx = geo.x((CHEVRON_R_X0 + CHEVRON_R_X1) * 0.5);
                let left_col = if dim {
                    MUTED
                } else if hover == Some(HitTarget::RowPrev(row_idx)) {
                    PINK
                } else if picked {
                    CYAN
                } else {
                    MUTED
                };
                let right_col = if dim {
                    MUTED
                } else if hover == Some(HitTarget::RowNext(row_idx)) {
                    PINK
                } else if picked {
                    CYAN
                } else {
                    MUTED
                };
                c.chevron(left_cx, mid, chevron_h, false, left_col);
                c.chevron(right_cx, mid, chevron_h, true, right_col);
                let room = geo.s(CHEVRON_R_X0 - CHEVRON_L_X1 - 16.0).max(geo.s(80.0));
                let shown = c.fitted(value, val_font, room);
                c.text_center((px0 + px1) * 0.5, mid, &shown, val_font, val_col);
            } else {
                let room = (px1 - px0 - geo.s(24.0)).max(geo.s(80.0));
                let shown = c.fitted(value, val_font, room);
                c.text_center((px0 + px1) * 0.5, mid, &shown, val_font, val_col);
            }
        }
        Control::Keybind { listening } => {
            let kf = (HEAD_FACE, geo.px(21.0), 700);
            let tw = c.width(value, kf);
            let pill_w = (tw + geo.s(36.0)).clamp(geo.s(148.0), geo.s(CHOICE_PILL_X1 - CHOICE_PILL_X0));
            let px1 = geo.x(CHOICE_PILL_X1);
            let px0 = px1 - pill_w;
            let pill_h = geo.s(40.0);
            let (py0, py1) = (mid - pill_h / 2.0, mid + pill_h / 2.0);
            let (fill, rim, fg) = if listening {
                (BADGE_AMBER_BG, AMBER, AMBER)
            } else if dim {
                (WELL, BORDER_SOFT, MUTED)
            } else if picked {
                (WELL, mix_rgb(BORDER, CYAN, 0.5), CYAN)
            } else {
                (WELL, BORDER_SOFT, CYAN)
            };
            c.pill_box(px0, py0, px1, py1, if listening { geo.s(1.8).max(1.0) } else { border_t }, fill, rim);
            let shown = c.fitted(value, kf, (pill_w - geo.s(20.0)).max(geo.s(60.0)));
            c.text_center((px0 + px1) * 0.5, mid, &shown, kf, fg);
        }
    }
}

/// A button's word and its recessed keycap / gamepad ring at the foot, ending at `right`.
#[allow(clippy::too_many_arguments)]
fn foot_button(c: &mut Canvas, geo: Geo, right: f32, mid: f32, word: &str, key: char, pad: bool, px: u32) -> f32 {
    let r = geo.s(16.0) * geo.text;
    let gap = geo.s(12.0) * geo.text;
    let key_font = (HEAD_FACE, geo.px(18.0), 700);
    let border_t = geo.s(1.5).max(1.0);
    let boxed = |c: &mut Canvas, k: &str| {
        let kw = c.width(k, key_font);
        let key_w = (kw + geo.s(22.0)).max(2.0 * r);
        c.pill_box(right - key_w, mid - r, right, mid + r, border_t, WELL, BORDER);
        c.text_center(right - key_w * 0.5, mid, k, key_font, CYAN);
        key_w
    };
    let key_w = if key == 'T' {
        boxed(c, if pad { "LB / RB" } else { "Q / E" })
    } else if pad {
        let cx = right - r;
        c.disc(cx, mid, r - geo.s(1.0), WELL);
        c.ring(cx, mid, r - geo.s(1.0), geo.s(2.0).max(1.0), BORDER);
        let k = key.to_string();
        let kf = (HEAD_FACE, geo.px(20.0), 700);
        c.text_center(cx, mid, &k, kf, CYAN);
        2.0 * r
    } else {
        boxed(
            c,
            match key {
                'A' => "ENTER",
                'X' => "SPACE",
                'Y' => "F",
                _ => "ESC",
            },
        )
    };
    let font = (HEAD_FACE, px, 400);
    let ww = c.width(word, font);
    let x = right - key_w - gap - ww;
    c.text(x, mid, word, font, LABEL);
    x
}

/// The picture of `v` for an output `w` x `h`.
fn paint(v: &View, w: u32, h: u32) -> Option<(u32, u32, Vec<[u8; 4]>)> {
    if w < 64 || h < 36 {
        return None;
    }
    let layout = build_hit_layout(v);
    let mut c = Canvas::new(w, h, v.chinese)?;
    let k = (w as f32 / 1920.0).min(h as f32 / 1080.0);
    let geo = Geo { k, ox: (w as f32 - 1920.0 * k) / 2.0, oy: (h as f32 - 1080.0 * k) / 2.0, text: v.text };

    // 1. 4-corner deep obsidian-plum backdrop respecting `v.see` transparency.
    {
        let alpha = (255.0 * (1.0 - f32::from(v.see) / 100.0)).round() as u8;
        let (fw, fh) = ((w.max(2) - 1) as f32, (h.max(2) - 1) as f32);
        let px = c.px();
        for y in 0..h as usize {
            let t = y as f32 / fh;
            let (l, r) = (mix_rgb(BG_TL, BG_BL, t), mix_rgb(BG_TR, BG_BR, t));
            for x in 0..w as usize {
                let col = mix_rgb(l, r, x as f32 / fw);
                let i = (y * w as usize + x) * 4;
                px[i..i + 4].copy_from_slice(&[col.2, col.1, col.0, alpha]);
            }
        }
    }

    let line_t = geo.s(1.5).max(1.0);
    let border_t = geo.s(1.3).max(1.0);
    let tab_font = (TITLE_FACE, geo.px(27.0), 400);
    let heading_font = (HEAD_FACE, geo.px(33.0), 700);
    let label_font = (BODY_FACE, geo.px(23.0), 400);
    let help_font = (BODY_FACE, geo.px(24.0), 400);
    let help_strong = (BODY_FACE, geo.px(24.0), 700);

    // 2. Frame header in subtle `#151022` surface tint with `#2C2243` bottom hairline
    //    and solid Neon Pink -> Electric Cyan crown bar on top.
    let hdr_bottom = geo.y(HEADER_BOTTOM);
    c.rect(0.0, 0.0, w as f32, hdr_bottom, SURFACE, 0.72, false);
    c.rect(0.0, hdr_bottom - line_t, w as f32, hdr_bottom, DIVIDER, 1.0, true);
    let crown_h = geo.s(3.0).max(2.0);
    c.gradient(0.0, 0.0, w as f32, crown_h, PINK, CYAN);

    // Header title on left + right-aligned badges and hover-reactive `[X]` close pill.
    let hdr_mid = geo.y(45.0);
    c.text(geo.x(33.0), hdr_mid, &v.title, (TITLE_FACE, geo.px(37.0), 700), TEXT);

    let (cx0, cy0, cx1, cy1) = (
        geo.x(layout.close.0),
        geo.y(layout.close.1),
        geo.x(layout.close.2),
        geo.y(layout.close.3),
    );
    let close_hovered = v.hover == Some(HitTarget::Close);
    let (close_fill, close_rim, close_fg) = if close_hovered {
        (BADGE_PINK_BG, PINK, TEXT)
    } else {
        (WELL, BORDER, LABEL)
    };
    c.pill_box(cx0, cy0, cx1, cy1, border_t, close_fill, close_rim);
    let (ccx, ccy, cr) = ((cx0 + cx1) * 0.5, (cy0 + cy1) * 0.5, geo.s(7.0));
    let x_stroke = geo.s(2.2).max(1.4);
    c.line((ccx - cr, ccy - cr), (ccx + cr, ccy + cr), x_stroke, close_fg);
    c.line((ccx - cr, ccy + cr), (ccx + cr, ccy - cr), x_stroke, close_fg);

    let badge_font = (HEAD_FACE, geo.px(19.0), 700);
    let (by0, by1) = (geo.y(28.0), geo.y(62.0));
    let bmid = (by0 + by1) * 0.5;
    let mut badge_right = cx0 - geo.s(12.0);

    let console_tag = if v.series_s { "SERIES S" } else { "SERIES X" };
    let con_w = c.width(console_tag, badge_font) + geo.s(24.0);
    c.pill_box(badge_right - con_w, by0, badge_right, by1, border_t, BADGE_CYAN_BG, CYAN);
    c.text_center(badge_right - con_w * 0.5, bmid, console_tag, badge_font, CYAN);
    badge_right -= con_w + geo.s(10.0);

    if v.pending_any {
        let pend_w = c.width(&v.words.next_start, badge_font) + geo.s(24.0);
        c.pill_box(badge_right - pend_w, by0, badge_right, by1, border_t, BADGE_AMBER_BG, AMBER);
        c.text_center(badge_right - pend_w * 0.5, bmid, &v.words.next_start, badge_font, AMBER);
    }

    // 3. Slanted category tabs + recessed flanking `Q`/`E` or `LB`/`RB` caps.
    let (ty0, ty1) = (geo.y(TAB_Y0), geo.y(TAB_Y1));
    let tmid = (ty0 + ty1) * 0.5;
    let (key_l, key_r) = if v.pad { ("LB", "RB") } else { ("Q", "E") };
    let (room0, room1) = (geo.x(TAB_ROOM_X0), geo.x(TAB_ROOM_X1));
    let (slant, fade) = (geo.s(TAB_SLANT), geo.s(TAB_FADE));

    let (sx0, sx1) = (0u32, ((room1 + slant * 2.0 + geo.s(400.0)) as u32).min(w));
    let (sy0, sy1) = ((ty0.floor() as u32).saturating_sub(1), (ty1.ceil() as u32 + 1).min(h));
    let ground: Vec<[u8; 4]> = {
        let bits = c.px();
        (sy0..sy1)
            .flat_map(|y| (sx0..sx1).map(move |x| (x, y)))
            .map(|(x, y)| {
                let i = ((y * w + x) * 4) as usize;
                [bits[i], bits[i + 1], bits[i + 2], bits[i + 3]]
            })
            .collect()
    };
    for (i, name) in v.tabs.iter().enumerate() {
        let (rx0, rx1) = layout.tab_spans[i];
        let (x0, x1) = (geo.x(rx0), geo.x(rx1));
        if x1 <= room0 - slant || x0 >= room1 + slant {
            continue;
        }
        let active = i == v.tab;
        let hovered = !active && v.hover == Some(HitTarget::Tab(i));
        let (hh, s) = (ty1 - ty0, slant);
        let para_d = |px: f32, py: f32| {
            let off = s * ((py - ty0) / hh - 0.5);
            (x0 - off - px).max(px - (x1 - off)).max(ty0 - py).max(py - ty1)
        };
        if active {
            c.shape((x0 - s, ty0, x1 + s, ty1), TAB_ACTIVE, 1.0, true, para_d);
            let under_h = geo.s(2.5).max(2.0);
            c.gradient(x0 - 0.5 * s, ty1 - under_h, x1 - 0.5 * s, ty1, PINK, CYAN);
        } else if hovered {
            c.shape((x0 - s, ty0, x1 + s, ty1), TAB_HOVER, 1.0, true, para_d);
            c.shape((x0 - s - border_t, ty0 - border_t, x1 + s + border_t, ty1 + border_t), ROW_HI_BORDER, 1.0, true, |px, py| {
                para_d(px, py).abs() - border_t * 0.5
            });
        } else {
            c.shape((x0 - s, ty0, x1 + s, ty1), WELL, 0.48, false, para_d);
        }
        let fg = if active || hovered { TEXT } else { MUTED };
        c.text_center((x0 + x1) * 0.5, tmid, name, tab_font, fg);
    }
    let room = room1 - room0;
    let row_len = geo.s(layout.tab_row_len);
    let shift = geo.s(layout.tab_shift);
    let (hidden_l, hidden_r) = (shift > 0.5, row_len - shift > room + 0.5);
    {
        let out = c.px();
        for y in sy0..sy1 {
            for x in sx0..sx1 {
                let fx = x as f32 + 0.5;
                let back = if fx < room0 || fx > room1 {
                    1.0
                } else if hidden_r && fx > room1 - fade {
                    (fx - (room1 - fade)) / fade
                } else if hidden_l && fx < room0 + fade {
                    ((room0 + fade) - fx) / fade
                } else {
                    0.0
                };
                if back > 0.0 {
                    let g = ground[((y - sy0) * (sx1 - sx0) + (x - sx0)) as usize];
                    let (i, mix_t) = (((y * w + x) * 4) as usize, back.min(1.0));
                    for b in 0..4 {
                        out[i + b] = mix(out[i + b], g[b], mix_t);
                    }
                }
            }
        }
    }
    let right_key = (room0 + row_len.min(room) + geo.s(35.0)).min(room1 + geo.s(35.0));
    for (kname, kx) in [(key_l, geo.x(48.0)), (key_r, right_key)] {
        let kf = (HEAD_FACE, geo.px(18.0), 700);
        let kw = c.width(kname, kf);
        let (bw, bh) = ((kw + geo.s(16.0)).max(geo.s(32.0)), geo.s(26.0));
        c.pill_box(kx - bw * 0.5, tmid - bh * 0.5, kx + bw * 0.5, tmid + bh * 0.5, border_t, WELL, BORDER);
        c.text_center(kx, tmid, kname, kf, CYAN);
    }

    // 4. Left list: section headings, zebra rows, picked gradient + left stripe, recessed controls, scrollbar.
    let scroll = layout.scroll;
    let yes_no = (t("menu.choice.on"), t("menu.choice.off"));
    let mut counter = (0usize, 0usize);
    let mut picked_pending = false;
    for (i, (l, &(y0, y1))) in v.lines.iter().zip(&layout.ys).enumerate() {
        let mut cur_row_idx = 0usize;
        if let Line::Row { pending, .. } = l {
            cur_row_idx = counter.1;
            counter.1 += 1;
            if i == v.picked {
                counter.0 = counter.1;
                picked_pending = *pending;
            }
        }
        let (y0, y1) = (y0 - scroll, y1 - scroll);
        if y0 < LIST_TOP - 0.5 || y1 > LIST_BOTTOM + 0.5 {
            continue;
        }
        if matches!(l, Line::Heading(_))
            && layout.ys.get(i + 1).is_some_and(|&(_, next)| next - scroll > LIST_BOTTOM + 0.5)
        {
            continue;
        }
        let mid = geo.y((y0 + y1) * 0.5);
        match l {
            Line::Heading(title) => {
                c.text(geo.x(ROW_X0), geo.y(y0 + 32.0), title, heading_font, CYAN);
                c.rect(geo.x(ROW_X0), geo.y(y0 + 58.0), geo.x(ROW_X1), geo.y(y0 + 58.0) + line_t, DIVIDER, 1.0, true);
            }
            Line::Row { label, value, values, control, dim, pending } => {
                let picked = i == v.picked;
                let hovered = !picked
                    && matches!(
                        v.hover,
                        Some(HitTarget::Row(r) | HitTarget::RowPrev(r) | HitTarget::RowNext(r)) if r == cur_row_idx
                    );
                let (rx0, rx1) = (geo.x(ROW_X0), geo.x(ROW_X1));
                let (ry0, ry1) = (geo.y(y0 + 2.0), geo.y(y1 - 2.0));
                if picked {
                    c.gradient(rx0, ry0, rx1, ry1, ROW_HI_L, ROW_HI_R);
                    c.outline(rx0, ry0, rx1, ry1, border_t, ROW_HI_BORDER, 1.0);
                    let stripe_w = geo.s(3.5).max(2.0);
                    c.rect(rx0, ry0, rx0 + stripe_w, ry1, if *pending { AMBER } else { PINK }, 1.0, true);
                } else if hovered {
                    c.rect(rx0, ry0, rx1, ry1, TAB_HOVER, 0.90, true);
                    c.outline(rx0, ry0, rx1, ry1, line_t, BORDER, 0.85);
                } else {
                    if cur_row_idx % 2 == 1 {
                        c.rect(rx0, geo.y(y0 + 1.0), rx1, geo.y(y1 - 1.0), SURFACE_ALT, 0.55, false);
                    }
                    c.rect(rx0, geo.y(y1) - line_t, rx1, geo.y(y1), DIVIDER, 0.85, false);
                    if *pending {
                        c.disc(geo.x(ROW_X0 + 8.0), mid, geo.s(3.5), AMBER);
                    }
                }
                let lbl_col = if *dim {
                    MUTED
                } else if picked || hovered {
                    TEXT
                } else {
                    LABEL
                };
                let label = c.fitted(label, label_font, geo.s(500.0));
                c.text(geo.x(ROW_X0 + 18.0), mid, &label, label_font, lbl_col);
                draw_control(
                    &mut c,
                    geo,
                    *control,
                    value,
                    values,
                    mid,
                    cur_row_idx,
                    v.hover,
                    picked,
                    *dim,
                    *pending,
                    label_font,
                    yes_no,
                );
            }
        }
    }

    let total = layout.content_end - LIST_TOP;
    if total > LIST_BOTTOM - LIST_TOP + 0.5 {
        let (bx0, bx1) = (geo.x(978.0), geo.x(985.0));
        c.rect(bx0, geo.y(LIST_TOP), bx1, geo.y(LIST_BOTTOM), SCROLL_TRACK, 1.0, true);
        let shown = (LIST_BOTTOM - LIST_TOP) / total;
        let t0 = LIST_TOP + (LIST_BOTTOM - LIST_TOP) * (scroll / total);
        let t1 = (t0 + (LIST_BOTTOM - LIST_TOP) * shown).min(LIST_BOTTOM);
        c.rect(bx0, geo.y(t0), bx1, geo.y(t1), SCROLL_THUMB, 1.0, true);
        let cap_h = geo.s(2.5).max(2.0).min((geo.y(t1) - geo.y(t0)).max(0.0));
        c.rect(bx0, geo.y(t0), bx1, geo.y(t0) + cap_h, CYAN, 1.0, true);
    }

    // 5. Right Help & Options elevated card.
    let (card_x0, card_x1, card_y0, card_y1) = (
        geo.x(CARD_X0),
        geo.x(CARD_X1),
        geo.y(CARD_Y0),
        geo.y(CARD_Y1),
    );
    c.rect(card_x0, card_y0, card_x1, card_y1, SURFACE, 0.92, true);
    c.outline(card_x0, card_y0, card_x1, card_y1, border_t, BORDER_SOFT, 1.0);
    let card_stripe_w = geo.s(3.5).max(2.0);
    let has_warn_or_notes = picked_pending || !v.notes.is_empty();
    c.rect(card_x0, card_y0, card_x0 + card_stripe_w, card_y1, if has_warn_or_notes { AMBER } else { CYAN }, 1.0, true);

    let mut hy = LIST_TOP;
    let card_text_room = geo.s(HELP_X1 - HELP_X0);
    let title_fitted = c.fitted(&v.help_title, heading_font, card_text_room);
    c.text(geo.x(HELP_X0), geo.y(hy + 32.0), &title_fitted, heading_font, TEXT);
    c.gradient(geo.x(HELP_X0), geo.y(hy + 60.0), geo.x(HELP_X1), geo.y(hy + 60.0) + geo.s(2.0).max(1.0), PINK, CYAN);
    hy += 109.0;
    let step = 39.0;
    for l in &layout.help_lines {
        let fitted = c.fitted(l, help_font, geo.s(CARD_X1 - HELP_X0 - 14.0));
        c.text(geo.x(HELP_X0), geo.y(hy), &fitted, help_font, LABEL);
        hy += step;
    }
    if v.options.len() > 1 {
        hy += 18.0;
        c.text(geo.x(HELP_X0), geo.y(hy), &v.words.options, help_strong, TEXT);
        hy += 40.0;
        for (n, (o, current)) in v.options.iter().enumerate() {
            if hy > CARD_Y1 - 24.0 {
                break;
            }
            let hi = v.choosing == Some(n) || v.hover == Some(HitTarget::Option(n));
            if hi {
                let (ox0, oy0, ox1, oy1) = (
                    geo.x(HELP_X0 - 8.0),
                    geo.y(hy - 19.0),
                    geo.x(HELP_X1),
                    geo.y(hy + 19.0),
                );
                c.rect(ox0, oy0, ox1, oy1, ROW_HI_L, 1.0, true);
                c.rect(ox0, oy0, ox0 + geo.s(4.0).max(2.0), oy1, PINK, 1.0, true);
            }
            if *current {
                c.disc(geo.x(HELP_X0 + 10.0), geo.y(hy), geo.s(4.5), MINT);
            }
            let opt_font = if *current { help_strong } else { help_font };
            let opt_col = if *current {
                MINT
            } else if hi {
                TEXT
            } else {
                LABEL
            };
            let shown = c.fitted(o, opt_font, geo.s(HELP_X1 - HELP_X0 - 30.0));
            c.text(geo.x(HELP_X0 + 26.0), geo.y(hy), &shown, opt_font, opt_col);
            hy += 38.0;
        }
    }
    if !v.notes.is_empty() {
        hy += 16.0;
        for note in &v.notes {
            let (warn, plain) = note.split_once('\t').unwrap_or((note.as_str(), ""));
            for (part, ink, f) in [(warn, AMBER, (BODY_FACE, geo.px(22.0), 600)), (plain, LABEL, (BODY_FACE, geo.px(22.0), 400))] {
                for l in c.wrap(part, f, card_text_room) {
                    if hy > CARD_Y1 - 18.0 {
                        break;
                    }
                    c.text(geo.x(HELP_X0), geo.y(hy), &l, f, ink);
                    hy += 34.0;
                }
            }
        }
    }

    // 6. Framed footer: `#151022` surface, `#2C2243` top rule, status dot + counter + foot_note on left,
    //    recessed `#0A0812`/`#3E305A` keycaps / gamepad rings on right.
    let foot_top = geo.y(FOOTER_TOP);
    c.rect(0.0, foot_top, w as f32, h as f32, SURFACE, 0.90, true);
    c.rect(0.0, foot_top, w as f32, foot_top + line_t, DIVIDER, 1.0, true);

    let foot_mid = geo.y(1037.0);
    let foot_px = geo.px(26.0);
    let mut right = geo.x(1884.0);
    for (word, key) in v.words.buttons.iter().rev() {
        right = foot_button(&mut c, geo, right, foot_mid, word, *key, v.pad, foot_px);
        right -= geo.s(32.0);
    }

    let mut left_x = geo.x(ROW_X0);
    let dot_col = if v.pending_any || v.foot_note.is_some() { AMBER } else { MINT };
    c.disc(left_x + geo.s(6.0), foot_mid, geo.s(4.5), dot_col);
    left_x += geo.s(20.0);

    if counter.0 > 0 {
        let cf = (HEAD_FACE, geo.px(22.0), 700);
        let here = counter.0.to_string();
        let rest = format!(" / {}", counter.1);
        c.text(left_x, foot_mid, &here, cf, TEXT);
        let hw = c.width(&here, cf);
        c.text(left_x + hw, foot_mid, &rest, cf, MUTED);
        left_x += hw + c.width(&rest, cf) + geo.s(18.0);
    }

    if let Some(note) = &v.foot_note {
        if counter.0 > 0 {
            c.rect(left_x, foot_mid - geo.s(12.0), left_x + line_t, foot_mid + geo.s(12.0), DIVIDER, 1.0, true);
            left_x += geo.s(16.0);
        }
        let nf = (BODY_FACE, geo.px(22.0), 400);
        let beside = (right - left_x - geo.s(16.0)).max(0.0);
        if beside >= geo.s(140.0) {
            let fitted = c.fitted(note, nf, beside);
            c.text(left_x, foot_mid, &fitted, nf, AMBER);
        } else {
            let fitted = c.fitted(note, nf, geo.s(930.0));
            c.text(geo.x(ROW_X0), geo.y(970.0), &fitted, nf, AMBER);
        }
    }

    // 7. Reset-tab confirmation modal: centered `#151022` card over 90% `#0E0B17` scrim
    //    with Pink->Cyan top bar and clickable YES/NO pills.
    if v.ask_reset {
        c.rect(0.0, 0.0, w as f32, h as f32, BG_TL, 0.90, true);
        let (mx0, my0, mx1, my1) = (
            geo.x(MODAL_RECT.0),
            geo.y(MODAL_RECT.1),
            geo.x(MODAL_RECT.2),
            geo.y(MODAL_RECT.3),
        );
        c.pill_box(mx0, my0, mx1, my1, geo.s(1.5).max(1.0), SURFACE, BORDER);
        c.gradient(mx0, my0, mx1, my0 + geo.s(4.0).max(2.0), PINK, CYAN);

        let modal_title_font = (HEAD_FACE, geo.px(44.0), 700);
        let inner_x = MODAL_RECT.0 + 44.0;
        let inner_w = MODAL_RECT.2 - MODAL_RECT.0 - 88.0;
        let mut yy = MODAL_RECT.1 + 74.0;
        for l in c.wrap(&v.words.reset_title, modal_title_font, geo.s(inner_w)) {
            c.text(geo.x(inner_x), geo.y(yy), &l, modal_title_font, TEXT);
            yy += 52.0;
        }
        let div_y = yy - 14.0;
        c.gradient(geo.x(inner_x), geo.y(div_y), geo.x(MODAL_RECT.2 - 44.0), geo.y(div_y) + line_t, PINK, CYAN);

        let mut ty = div_y + 42.0;
        for l in c.wrap(&v.words.reset_text, help_font, geo.s(inner_w)) {
            c.text(geo.x(inner_x), geo.y(ty), &l, help_font, LABEL);
            ty += 38.0;
        }

        let btn_font = (HEAD_FACE, geo.px(24.0), 700);
        let yes_hov = v.hover == Some(HitTarget::ResetYes);
        let (yx0, yy0, yx1, yy1) = (
            geo.x(RESET_YES_RECT.0),
            geo.y(RESET_YES_RECT.1),
            geo.x(RESET_YES_RECT.2),
            geo.y(RESET_YES_RECT.3),
        );
        let yes_label = if v.pad { format!("(A)  {}", v.words.yes) } else { format!("{}  [ENTER]", v.words.yes) };
        c.pill_box(
            yx0,
            yy0,
            yx1,
            yy1,
            geo.s(if yes_hov { 2.0 } else { 1.5 }).max(1.0),
            if yes_hov { BADGE_PINK_BG } else { WELL },
            PINK,
        );
        c.text_center((yx0 + yx1) * 0.5, (yy0 + yy1) * 0.5, &yes_label, btn_font, if yes_hov { TEXT } else { PINK });

        let no_hov = v.hover == Some(HitTarget::ResetNo);
        let (nx0, ny0, nx1, ny1) = (
            geo.x(RESET_NO_RECT.0),
            geo.y(RESET_NO_RECT.1),
            geo.x(RESET_NO_RECT.2),
            geo.y(RESET_NO_RECT.3),
        );
        let no_label = if v.pad { format!("(B)  {}", v.words.no) } else { format!("{}  [ESC]", v.words.no) };
        c.pill_box(
            nx0,
            ny0,
            nx1,
            ny1,
            geo.s(if no_hov { 2.0 } else { 1.5 }).max(1.0),
            if no_hov { TAB_HOVER } else { WELL },
            if no_hov { CYAN } else { BORDER },
        );
        c.text_center((nx0 + nx1) * 0.5, (ny0 + ny1) * 0.5, &no_label, btn_font, if no_hov { TEXT } else { LABEL });
    }
    Some((w, h, c.finish()))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // The input store initializes once per process. Run the named test again
    // with its own controls file and known environment defaults.
    pub(in crate::settings) fn with_controls(
        ini: &[u8],
        check: impl FnOnce(&mut State, &std::path::Path),
    ) {
        const CHILD: &str = "VICTORY_TEST_F10_CONTROLS_CHILD";
        let thread = std::thread::current();
        let test = thread.name().expect("named test");
        let name = test.rsplit("::").next().unwrap();
        let scratch = |pid| std::env::temp_dir().join(format!("victory-{name}-{pid}"));
        if std::env::var_os(CHILD).is_none() {
            let dir = scratch(std::process::id());
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("controls.ini");
            std::fs::write(&path, ini).unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, std::process::id().to_string())
                .env("VICTORY_CONTROLS_INI", &path)
                .env("VICTORY_MOUSE_SENS", "0.75")
                .env("VICTORY_MOUSE_INVERT_Y", "1")
                .env("VICTORY_WHEEL_SCROLL_INVERT", "1")
                .env("VICTORY_VEHICLE_AUTO_CENTER", "0")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(dir);
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            return;
        }
        let parent: u32 = std::env::var(CHILD).unwrap().parse().unwrap();
        let path = scratch(parent).join("controls.ini");
        assert_eq!(mouse::controls_path(), path);
        let mut s = State {
            path: path.with_extension("settings.ini"),
            file: super::super::file::File::parse(""),
            opts: Vec::new(),
            menu: menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        };
        check(&mut s, &path);
    }

    #[test]
    fn untested_tabs() {
        assert_eq!(untested_tab("shadow_soft_shadows"), 1);
        assert_eq!(untested_tab("rt_local_shadows"), 1);
        assert_eq!(untested_tab("water_quality"), 3);
        assert_eq!(untested_tab("texture_distance_hd_models"), 2);
        assert_eq!(untested_tab("object_detail_distance"), 2);
        assert_eq!(untested_tab("lighting_quality"), 0);
    }

    #[test]
    fn the_display_tab_has_the_hdr_and_screen_effect_rows_and_each_is_an_option() {
        let display = LAYOUT.iter().find(|(tab, _)| *tab == "look.tab.display").expect("display tab");
        let section = |title: &str| display.1.iter().find(|(t, _)| *t == title).map(|(_, keys)| *keys);
        assert_eq!(section("look.section.hdr"), Some(&["hdr", "hdr_paper_white", "hdr_peak_nits"][..]));
        assert_eq!(section("look.section.effects"), Some(&["vignette", "film_grain", "lens_flares"][..]));
        for key in ["hdr", "hdr_paper_white", "hdr_peak_nits", "vignette", "film_grain", "lens_flares", "motion_blur"] {
            assert!(victory_game::settings::SETTINGS.iter().any(|s| s.key == key), "{key} is no option");
            assert!(
                LAYOUT.iter().flat_map(|(_, sections)| sections.iter()).any(|(_, keys)| keys.contains(&key)),
                "{key} has no row"
            );
        }
    }

    #[test]
    fn the_display_tab_has_the_weather_fix_row_and_it_is_an_option() {
        let display = LAYOUT.iter().find(|(tab, _)| *tab == "look.tab.display").expect("display tab");
        let section = display.1.iter().find(|(title, _)| *title == "look.section.weather").map(|(_, keys)| *keys);
        assert_eq!(section, Some(&["weather_fix"][..]));
        assert!(victory_game::settings::SETTINGS.iter().any(|s| s.key == "weather_fix"), "weather_fix is no option");
        // Its strings are in the catalog (every locale has every English key: `victory_core::i18n`).
        for key in ["look.section.weather", "setting.weather_fix.label", "setting.weather_fix.about"] {
            assert_ne!(victory_core::i18n::text(key), key, "{key} has no text");
        }
    }

    #[test]
    fn controls_tab_includes_keyboard_driving_toggle() {
        let controls = LAYOUT
            .iter()
            .find(|(tab, _)| *tab == "look.tab.controls")
            .expect("controls tab");
        assert!(
            controls
                .1
                .iter()
                .any(|(_, items)| items.contains(&"*keyboard_driving"))
        );
    }

    fn sample(ask_reset: bool) -> View {
        let row = |label: &str, control| Line::Row {
            label: label.into(),
            value: "b".into(),
            values: vec!["a".into(), "b".into()],
            control,
            dim: false,
            pending: true,
        };
        View {
            chinese: false,
            series_s: false,
            pending_any: true,
            title: "VICTORY-MA SETTINGS".into(),
            tabs: (0..7).map(|i| format!("TAB NUMBER {i}")).collect(),
            tab: 5,
            lines: vec![Line::Heading("H".into()), row("one", Control::Choice), row("two", Control::Switch(true))],
            picked: 1,
            scroll_override: None,
            hover: None,
            help_title: "T".into(),
            help_text: "some help text that wraps".into(),
            options: vec![("a".into(), true), ("b".into(), false)],
            choosing: None,
            notes: vec!["note\tplain".into()],
            foot_note: Some("pending".into()),
            pad: false,
            ask_reset,
            see: 20,
            text: 1.0,
            words: Words {
                options: "Options".into(),
                next_start: "NEXT START".into(),
                buttons: [('Y', "RESET ALL"), ('X', "RESET"), ('T', "TAB"), ('A', "SELECT"), ('B', "BACK")].map(|(k, w)| (w.to_owned(), k)),
                reset_title: "RESET?".into(),
                reset_text: "text".into(),
                yes: "YES".into(),
                no: "NO".into(),
            },
        }
    }

    #[test]
    fn paints() {
        for ask in [false, true] {
            let (w, h, px) = paint(&sample(ask), 1280, 720).expect("painted");
            assert_eq!(px.len(), (w * h) as usize);
            assert!(px.iter().any(|p| p[3] == 255));
        }
        // The background is see-through.
        let (_, _, px) = paint(&sample(false), 1280, 720).unwrap();
        assert!(px.iter().any(|p| p[3] == 204));
    }

    #[test]
    fn active_tab_is_solid_and_inactive_tab_stays_translucent() {
        let mut v = sample(false);
        v.tab = 0;
        let layout = build_hit_layout(&v);
        let (w, _, px) = paint(&v, 1920, 1080).expect("painted at 1080p");

        let &(_, active_rect) = layout.tabs.iter().find(|&&(i, _)| i == 0).expect("active tab 0");
        let &(_, inactive_rect) = layout.tabs.iter().find(|&&(i, _)| i == 1).expect("inactive tab 1");
        let mid_y = ((TAB_Y0 + TAB_Y1) * 0.5) as usize;

        // Sample left horizontal padding of active tab (inside parallelogram, clear of centered glyphs & underline): solid alpha 255.
        let ax = (active_rect.0 + 6.0) as usize;
        let active_px = px[mid_y * w as usize + ax];
        assert_eq!(active_px[3], 255, "active tab fill must be solid (alpha 255)");
        assert_eq!(
            (active_px[0], active_px[1], active_px[2]),
            TAB_ACTIVE,
            "active tab fill must use Vice TAB_ACTIVE (#2C1E44)"
        );

        // Sample left horizontal padding of inactive tab (clear of glyphs and fade zone): stays translucent (alpha 204 at see=20).
        let ix = (inactive_rect.0 + 6.0) as usize;
        let inactive_px = px[mid_y * w as usize + ix];
        assert_eq!(
            inactive_px[3], 204,
            "inactive tab well must remain translucent over see=20 backdrop"
        );

        // Hovering tab 1 promotes its fill to solid.
        v.hover = Some(HitTarget::Tab(1));
        let (_, _, px_hover) = paint(&v, 1920, 1080).expect("painted with hovered tab");
        assert_eq!(px_hover[mid_y * w as usize + ix][3], 255, "hovered tab fill must be solid");
    }

    #[test]
    fn text_fringe_has_no_opaque_halo_at_high_transparency() {
        let mut c = Canvas::new(360, 110, false).expect("gdi canvas");
        let bg_alpha: u8 = 51; // see = 80% transparency
        {
            let buf = c.px();
            for chunk in buf.chunks_exact_mut(4) {
                chunk.copy_from_slice(&[BG_TL.2, BG_TL.1, BG_TL.0, bg_alpha]);
            }
        }
        c.text(24.0, 55.0, "Vice City AaGgOoQq", (BODY_FACE, 32, 400), TEXT);
        let rgba = c.finish();

        // Untouched backdrop remains at alpha 51.
        assert_eq!(rgba[0][3], bg_alpha);
        // Glyph stems reach opaque / near-opaque alpha.
        assert!(rgba.iter().any(|p| p[3] >= 245), "glyph interiors should reach high opacity");
        // Anti-aliased glyph edges smoothly interpolate alpha between backdrop (51) and 255
        // rather than snapping every GDI-touched fringe pixel to alpha 255.
        let smooth_fringe_count = rgba.iter().filter(|p| p[3] > bg_alpha && p[3] < 240).count();
        assert!(
            smooth_fringe_count > 30,
            "expected smooth intermediate fringe alphas, got {smooth_fringe_count}"
        );
        // No pixel with alpha 255 may carry dark background-colored RGB (the old p[3]==0 => 255 halo).
        for p in rgba.iter().filter(|p| p[3] == 255) {
            let lum_sum = u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2]);
            assert!(
                lum_sum > 300,
                "found opaque dark halo pixel {p:?} on high-transparency text"
            );
        }
    }

    #[test]
    fn hit_test_maps_letterboxed_and_pillarboxed_pointer_to_tabs_rows_chevrons_and_close() {
        let v = sample(false);
        let layout = build_hit_layout(&v);

        let project = |rx: f32, ry: f32, w: i32, h: i32| -> (i32, i32) {
            let (wf, hf) = (w as f32, h as f32);
            let k = (wf / 1920.0).min(hf / 1080.0);
            let ox = (wf - 1920.0 * k) * 0.5;
            let oy = (hf - 1080.0 * k) * 0.5;
            ((ox + rx * k).round() as i32, (oy + ry * k).round() as i32)
        };
        let probe = |lay: &HitLayout, rx: f32, ry: f32, w: i32, h: i32| -> Option<HitTarget> {
            let (cx, cy) = project(rx, ry, w, h);
            let (mx, my) = client_to_ref(cx, cy, w, h);
            hit_test(lay, mx, my)
        };

        // Test across 16:9 (1920x1080), 21:9 pillarboxed (2560x1080 & 3440x1440), and 16:10/4:3 letterboxed (1920x1200 & 1600x1200).
        for (w, h) in [(1920, 1080), (2560, 1080), (3440, 1440), (1920, 1200), (1600, 1200)] {
            // [X] Close pill
            assert_eq!(probe(&layout, 1861.0, 45.0, w, h), Some(HitTarget::Close), "{w}x{h} close");

            // Active visible tab
            let &(tab_idx, trect) = layout.tabs.last().expect("visible tab");
            let (tx, ty) = ((trect.0 + trect.2) * 0.5, (trect.1 + trect.3) * 0.5);
            assert_eq!(probe(&layout, tx, ty, w, h), Some(HitTarget::Tab(tab_idx)), "{w}x{h} tab");

            // Row 0 (Control::Choice with 2 values): body, left chevron `<`, right chevron `>`
            let r0 = &layout.rows[0];
            let r0_mid = (r0.rect.1 + r0.rect.3) * 0.5;
            assert_eq!(probe(&layout, 220.0, r0_mid, w, h), Some(HitTarget::Row(0)), "{w}x{h} row0 body");
            let prev = r0.prev_rect.expect("choice row has prev chevron");
            let next = r0.next_rect.expect("choice row has next chevron");
            assert_eq!(
                probe(&layout, (prev.0 + prev.2) * 0.5, r0_mid, w, h),
                Some(HitTarget::RowPrev(0)),
                "{w}x{h} row0 prev chevron"
            );
            assert_eq!(
                probe(&layout, (next.0 + next.2) * 0.5, r0_mid, w, h),
                Some(HitTarget::RowNext(0)),
                "{w}x{h} row0 next chevron"
            );

            // Row 1 (Control::Switch): clicking right side hits Row(1), no chevrons
            let r1 = &layout.rows[1];
            let r1_mid = (r1.rect.1 + r1.rect.3) * 0.5;
            assert!(r1.prev_rect.is_none() && r1.next_rect.is_none());
            assert_eq!(probe(&layout, 930.0, r1_mid, w, h), Some(HitTarget::Row(1)), "{w}x{h} row1 switch");

            // Right-column option row
            let &(opt_i, orect) = &layout.options[1];
            assert_eq!(
                probe(&layout, (orect.0 + orect.2) * 0.5, (orect.1 + orect.3) * 0.5, w, h),
                Some(HitTarget::Option(opt_i)),
                "{w}x{h} option"
            );
        }

        // Clicks inside pillarbox bars (2560x1080) or letterbox bars (1920x1200) hit nothing.
        let (px_bar, py_bar) = client_to_ref(40, 500, 2560, 1080);
        assert_eq!(hit_test(&layout, px_bar, py_bar), None, "left pillarbox bar must not hit UI");
        let (lx_bar, ly_bar) = client_to_ref(960, 15, 1920, 1200);
        assert_eq!(hit_test(&layout, lx_bar, ly_bar), None, "top letterbox bar must not hit UI");

        // Reset modal hits ResetYes and ResetNo while blocking underlying rows.
        let modal_layout = build_hit_layout(&sample(true));
        assert_eq!(probe(&modal_layout, 1055.0, 686.0, 2560, 1080), Some(HitTarget::ResetYes));
        assert_eq!(probe(&modal_layout, 1263.0, 686.0, 1920, 1200), Some(HitTarget::ResetNo));
        assert_eq!(probe(&modal_layout, 220.0, 270.0, 1920, 1080), None);
    }

    #[test]
    fn controls_tab_exposes_profile_mnk_toggle_and_all_mouse_bindings() {
        let mut s = State {
            path: std::path::PathBuf::new(),
            file: super::super::file::File::parse(""),
            opts: victory_game::settings::SETTINGS
                .iter()
                .map(|def| super::super::Opt {
                    def,
                    wanted: None,
                    running: None,
                    queued: None,
                    title: None,
                    env: None,
                })
                .collect(),
            menu: menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        };
        let all_tabs = tabs(&s);
        let controls_idx = all_tabs
            .iter()
            .position(|t| t.name == "look.tab.controls")
            .expect("controls tab present");
        let controls_tab = &all_tabs[controls_idx];

        let mouse_sec = controls_tab
            .sections
            .iter()
            .find(|sec| sec.title == "look.section.mouse")
            .expect("mouse section in controls tab");
        assert!(mouse_sec.items.contains(&Item::ControlProfile), "ControlProfile in mouse section");
        assert!(mouse_sec.items.contains(&Item::MnkEnabled), "MnkEnabled in mouse section");

        let bind_sec = controls_tab
            .sections
            .iter()
            .find(|sec| sec.title == "look.controls.mnk")
            .expect("look.controls.mnk section in controls tab");
        assert_eq!(bind_sec.items.len(), mouse::CONTROLS.len() + 1);
        for i in 0..mouse::CONTROLS.len() {
            assert_eq!(bind_sec.items[i], Item::Bind(i));
        }
        assert_eq!(bind_sec.items[mouse::CONTROLS.len()], Item::ResetControls);

        // Selecting a keybind row renders Control::Keybind and reflects live listening state.
        let flat = rows(controls_tab);
        let bind0_pos = flat.iter().position(|&it| it == Item::Bind(0)).expect("Bind(0) row");
        s.menu.look.tab = controls_idx;
        s.menu.look.row = vec![0; all_tabs.len()];
        s.menu.look.row[controls_idx] = bind0_pos;

        let v_idle = view(&s);
        assert!(matches!(
            v_idle.lines[v_idle.picked],
            Line::Row { control: Control::Keybind { listening: false }, .. }
        ));

        s.menu.rebind = Some(menu::Rebind { control_idx: 0, wait_release: true });
        let v_listen = view(&s);
        assert!(matches!(
            v_listen.lines[v_listen.picked],
            Line::Row { control: Control::Keybind { listening: true }, .. }
        ));
        assert!(paint(&v_listen, 1280, 720).is_some());
    }

    /// A picture of the look in `VICTORY_MENU_SHOT` (a .ppm file), to compare with VIctory-MA's.
    #[test]
    #[ignore = "writes a picture; run with VICTORY_MENU_SHOT"]
    fn look_picture() {
        let Some(path) = std::env::var_os("VICTORY_MENU_SHOT") else { return };
        let (w, h, px) = paint(&sample(false), 1920, 1080).unwrap();
        let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
        for p in px {
            ppm.extend_from_slice(&p[..3]);
        }
        std::fs::write(path, ppm).unwrap();
    }
}
