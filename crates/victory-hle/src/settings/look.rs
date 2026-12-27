//! The settings menu's painted Vice City Obsidian-Plum look: a 4-corner deep
//! obsidian-plum backdrop, neon pink-to-cyan crown accent, header status pills
//! and hover-reactive `[X]` close button, slanted category tabs along the top,
//! the tab's rows and recessed controls on the left, and an elevated Help &
//! Options card on the right.
//!
//! Painted on the processor with GDI (Bahnschrift and Verdana) into a picture
//! the size of the output only when something changes, and blended over the
//! game by each pixel's alpha (`victory_gpu::overlay`). Full mouse hover, click,
//! scroll wheel, keyboard, and gamepad navigation are supported.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use victory_game::settings::{Page, When};
use victory_gpu::nvprofile::{self, ApplyResult};
use victory_gpu::overlay::{panels, perf};

use crate::modules::gameinput::mnk;

use super::menu::{
    self, BACK, CONFIRM, ControlRow, DOWN, LEFT, NEXT_PAGE, PREV_PAGE, RESET, RESET_ALL, RIGHT, UP,
};
use super::{PointerEvent, State, console_choice, ps5_pro};
use crate::console::{self, Console};

const RESET_CONTROLS_AGAIN: &str = "Press again to reset all controls to defaults.";

/// Where the cursor and pointer are in the painted look.
#[derive(Default)]
pub(super) struct Place {
    tab: usize,
    /// Per tab: the row picked (an index into the tab's rows).
    row: Vec<usize>,
    /// Asking whether to reset the tab's options to their defaults.
    pub(super) ask_reset: bool,
    /// Choosing a value of the row from its list (Enter opened it): the value the cursor is on.
    pub(super) choosing: Option<usize>,
    /// The last input came from a pad: its buttons are shown at the foot.
    pub(super) pad: bool,
    /// Currently hovered hit target, if any.
    pub(super) hover: Option<HitTarget>,
    /// Manual mouse-wheel scroll offset in reference pixels (`None` follows `picked`).
    pub(super) scroll: Option<f32>,
    /// Backdrop transparency percent (`15`, `0`, `30`, `50`, `70`).
    pub(super) see_idx: usize,
    /// Menu text scale index into [`TEXTS`].
    pub(super) text_idx: usize,
    /// Saved console for a later launch. Never changes the running model.
    next_console: Option<Console>,
    /// Cached NVIDIA driver profile shader heap (`None` = unavailable/non-NVIDIA,
    /// `Some(None)` = 512 MiB driver default, `Some(Some(mb))` = 1024/2048 MiB).
    nv_heap: Option<Option<u32>>,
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

/// A row of a tab in the painted Vice Obsidian menu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Item {
    Opt(usize),
    ConsoleModel,
    NvShaderHeap,
    Style,
    See,
    Text,
    PanelSize,
    PanelCorner,
    PanelOpacity,
    PanelColor,
    PanelSmallDetail,
    Control(ControlRow),
}

struct Section {
    title: &'static str,
    items: Vec<Item>,
}

struct Tab {
    name: &'static str,
    sections: Vec<Section>,
}

const SEE_STEPS: [u8; 6] = [15, 0, 20, 30, 50, 70];
const TEXTS: [(&str, f32); 4] = [
    ("Small", 1.0),
    ("Medium", 1.12),
    ("Large", 1.25),
    ("Extra Large", 1.4),
];
const TEXT_KEYS: [&str; 4] = ["small", "medium", "large", "extra-large"];
const CORNERS: [&str; 4] = ["Top left", "Top right", "Bottom left", "Bottom right"];
const CORNER_KEYS: [&str; 4] = ["top-left", "top-right", "bottom-left", "bottom-right"];
const OPACITIES: [u8; 6] = [80, 100, 60, 40, 20, 0];

const NV_HEAP_CHOICES: [Option<u32>; 3] = [None, Some(1024), Some(2048)];

#[derive(Default)]
struct NvHeapTask {
    in_flight: bool,
    target_mb: Option<u32>,
    finished_saved: Option<Option<u32>>,
    finished_note: Option<String>,
}

static NV_HEAP_TASK: Mutex<NvHeapTask> = Mutex::new(NvHeapTask {
    in_flight: false,
    target_mb: None,
    finished_saved: None,
    finished_note: None,
});

fn nv_heap_choice_idx(mb: Option<u32>) -> usize {
    match mb {
        Some(v) if v >= 2048 => 2,
        Some(v) if v >= 1024 => 1,
        _ => 0,
    }
}

fn nv_heap_choice_label(idx: usize) -> &'static str {
    match idx {
        0 => "512 MiB (Driver Default)",
        1 => "1024 MiB",
        _ => "2048 MiB (Recommended)",
    }
}

fn nv_heap_short_label(mb: Option<u32>) -> String {
    match mb {
        Some(v) if v >= 2048 => "2048 MiB".to_owned(),
        Some(v) if v >= 1024 => "1024 MiB".to_owned(),
        Some(v) => format!("{v} MiB"),
        None => "512 MiB (Driver Default)".to_owned(),
    }
}

/// Refreshes the cached NVIDIA shader heap status when F10 opens.
pub(super) fn on_open(s: &mut State) {
    s.menu.look.nv_heap = nvprofile::startup_heap_mb()
        .map(|startup| nvprofile::current_heap_mb().unwrap_or(startup));
    let _ = poll_async(s);
}

/// Applies completed background UAC `nv-profile` results into menu state.
/// Returns `true` if the menu should repaint.
pub(super) fn poll_async(s: &mut State) -> bool {
    let mut task = NV_HEAP_TASK.lock().unwrap_or_else(|e| e.into_inner());
    let saved = task.finished_saved.take();
    let note = task.finished_note.take();
    drop(task);
    let mut changed = false;
    if let Some(mb) = saved {
        s.menu.look.nv_heap = Some(mb);
        changed = true;
    }
    if let Some(note) = note {
        s.menu.note = Some(note);
        changed = true;
    }
    changed
}

#[cfg(windows)]
#[repr(C)]
#[allow(non_snake_case)]
struct ShellExecuteInfoW {
    cbSize: u32,
    fMask: u32,
    hwnd: *mut c_void,
    lpVerb: *const u16,
    lpFile: *const u16,
    lpParameters: *const u16,
    lpDirectory: *const u16,
    nShow: i32,
    hInstApp: *mut c_void,
    lpIDList: *mut c_void,
    lpClass: *const u16,
    hkeyClass: *mut c_void,
    dwHotKey: u32,
    hIconOrMonitor: *mut c_void,
    hProcess: *mut c_void,
}

#[cfg(windows)]
#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
}

#[cfg(windows)]
fn run_elevated_nvprofile(target_mb: Option<u32>) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

    let exe = std::env::current_exe().map_err(|e| format!("could not locate executable ({e})"))?;
    let mut params = match target_mb {
        Some(mb) => format!("nv-profile --mb {mb} --allow-existing-profile"),
        None => "nv-profile --mb 512 --allow-existing-profile".to_owned(),
    };
    if let Some(title) = std::env::args()
        .nth(2)
        .as_deref()
        .and_then(|a| std::path::Path::new(a).file_name().map(|n| n.to_string_lossy().into_owned()))
        && title.to_ascii_lowercase().ends_with(".exe")
    {
        params.push_str(&format!(" --exe \"{title}\""));
    }
    let wide = |t: &str| t.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, file, params) = (wide("runas"), wide(&exe.to_string_lossy()), wide(&params));
    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    let mut info = ShellExecuteInfoW {
        cbSize: size_of::<ShellExecuteInfoW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: std::ptr::null_mut(),
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: params.as_ptr(),
        lpDirectory: std::ptr::null(),
        nShow: 0, // SW_HIDE
        hInstApp: std::ptr::null_mut(),
        lpIDList: std::ptr::null_mut(),
        lpClass: std::ptr::null(),
        hkeyClass: std::ptr::null_mut(),
        dwHotKey: 0,
        hIconOrMonitor: std::ptr::null_mut(),
        hProcess: std::ptr::null_mut(),
    };
    // SAFETY: `info` carries exact `cbSize`; all UTF-16 buffers outlive `ShellExecuteExW`.
    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        return Err(format!("Administrator prompt cancelled or refused ({})", std::io::Error::last_os_error()));
    }
    if info.hProcess.is_null() {
        return Err("helper returned no process handle".to_owned());
    }
    // SAFETY: `hProcess` is a valid process handle owned via `SEE_MASK_NOCLOSEPROCESS`.
    let wait = unsafe { WaitForSingleObject(info.hProcess, 30_000) };
    let mut exit_code: u32 = 1;
    // SAFETY: `hProcess` is valid until `CloseHandle` below.
    let got_code = wait == WAIT_OBJECT_0 && unsafe { GetExitCodeProcess(info.hProcess, &raw mut exit_code) } != 0;
    // SAFETY: closed once here.
    unsafe { CloseHandle(info.hProcess) };
    if wait != WAIT_OBJECT_0 {
        return Err("timed out waiting for elevated nv-profile helper".to_owned());
    }
    if !got_code || exit_code != 0 {
        return Err(format!("nv-profile exited with code {exit_code}"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn run_elevated_nvprofile(_target_mb: Option<u32>) -> Result<(), String> {
    Err("not supported on this platform".to_owned())
}

fn request_nv_shader_heap(s: &mut State, target_mb: Option<u32>) {
    let label = nv_heap_short_label(target_mb);
    {
        let task = NV_HEAP_TASK.lock().unwrap_or_else(|e| e.into_inner());
        if task.in_flight {
            s.menu.note = Some("Waiting for the Administrator prompt to finish...".to_owned());
            return;
        }
    }
    if s.menu.look.nv_heap == Some(target_mb) {
        s.menu.note = Some(format!("NVIDIA Shader Heap is already set to {label}."));
        return;
    }
    match nvprofile::apply_target_mb(target_mb) {
        ApplyResult::Applied(saved) => {
            s.menu.look.nv_heap = Some(saved);
            tracing::info!(?saved, "settings menu: NVIDIA shader heap updated in-process");
            s.menu.note = Some(format!(
                "NVIDIA Shader Heap set to {}. Takes effect on next launch.",
                nv_heap_short_label(saved)
            ));
        }
        ApplyResult::NeedsAdmin => {
            {
                let mut task = NV_HEAP_TASK.lock().unwrap_or_else(|e| e.into_inner());
                if task.in_flight {
                    s.menu.note = Some("Waiting for the Administrator prompt to finish...".to_owned());
                    return;
                }
                task.in_flight = true;
                task.target_mb = target_mb;
                task.finished_saved = None;
                task.finished_note = None;
            }
            s.menu.note = Some(format!(
                "Approve the Administrator prompt to set NVIDIA Shader Heap to {label}..."
            ));
            let spawned = std::thread::Builder::new()
                .name("victory-nvprofile-uac".into())
                .spawn(move || {
                    let result = run_elevated_nvprofile(target_mb);
                    let mut task = NV_HEAP_TASK.lock().unwrap_or_else(|e| e.into_inner());
                    task.in_flight = false;
                    match result {
                        Ok(()) => {
                            let observed = nvprofile::current_heap_mb().unwrap_or(target_mb);
                            task.finished_saved = Some(observed);
                            task.finished_note = Some(format!(
                                "NVIDIA Shader Heap saved as {} (takes effect on next launch).",
                                nv_heap_short_label(observed)
                            ));
                            tracing::info!(?observed, "settings menu: NVIDIA shader heap saved via elevated helper");
                        }
                        Err(err) => {
                            let cmd_mb = target_mb.unwrap_or(512);
                            tracing::warn!(%err, cmd_mb, "settings menu: elevated nv-profile update failed");
                            task.finished_note = Some(format!(
                                "Could not save NVIDIA Shader Heap ({err}). Run `victory.exe nv-profile --mb {cmd_mb}` as Administrator."
                            ));
                        }
                    }
                });
            if let Err(err) = spawned {
                let mut task = NV_HEAP_TASK.lock().unwrap_or_else(|e| e.into_inner());
                task.in_flight = false;
                s.menu.note = Some(format!("Could not launch Administrator helper ({err})."));
            }
        }
        ApplyResult::Unavailable(why) => {
            s.menu.note = Some(format!("NVIDIA driver profile unavailable ({why})."));
        }
        ApplyResult::Failed(why) => {
            s.menu.note = Some(format!("Could not update NVIDIA Shader Heap ({why})."));
        }
    }
}

fn menu_style_path(s: &State) -> std::path::PathBuf {
    s.path.with_file_name("menu_style.ini")
}

/// Loads persisted Vice Obsidian UI preferences (`menu_style.ini` beside `settings.ini`),
/// leaving any explicit `VICTORY_PERF_OVERLAY` / `VICTORY_PANEL_*` environment overrides intact.
pub(super) fn load_menu_style(s: &mut State) {
    s.menu.look.next_console = console_choice::choice(&s.path);
    s.menu.look.nv_heap = nvprofile::startup_heap_mb();
    let path = menu_style_path(s);
    let Ok(raw) = std::fs::read(&path) else {
        return;
    };
    let text = if raw.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if raw.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&raw).into_owned()
    };
    let perf_env = std::env::var_os("VICTORY_PERF_OVERLAY").is_some_and(|v| !v.is_empty());
    for line in text.trim_start_matches('\u{FEFF}').lines() {
        let line = line.split(';').next().unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "style" => s.menu.classic = v.eq_ignore_ascii_case("classic") || v == "0",
            "see" => {
                if let Ok(pct) = v.parse::<u8>()
                    && let Some(idx) = SEE_STEPS.iter().position(|&x| x == pct)
                {
                    s.menu.look.see_idx = idx;
                }
            }
            "text" => {
                if let Some(idx) = TEXT_KEYS.iter().position(|&tk| tk.eq_ignore_ascii_case(v)) {
                    s.menu.look.text_idx = idx;
                }
            }
            "perf_overlay" if !perf_env => {
                let sz = match v.to_ascii_lowercase().as_str() {
                    "0" | "off" => perf::Size::Off,
                    "1" | "mini" | "small" => perf::Size::Small,
                    "2" | "medium" | "full" => perf::Size::Medium,
                    _ => continue,
                };
                perf::set_size(sz);
            }
            "panel_corner" if std::env::var_os("VICTORY_PANEL_CORNER").is_none_or(|x| x.is_empty()) => {
                panels::set("panel_corner", v);
            }
            "panel_opacity" if std::env::var_os("VICTORY_PANEL_OPACITY").is_none_or(|x| x.is_empty()) => {
                panels::set("panel_opacity", v);
            }
            "panel_color" if std::env::var_os("VICTORY_PANEL_COLOR").is_none_or(|x| x.is_empty()) => {
                panels::set("panel_color", v);
            }
            "panel_small_detail"
                if std::env::var_os("VICTORY_PANEL_SMALL_DETAIL").is_none_or(|x| x.is_empty()) =>
            {
                panels::set("panel_small_detail", v);
            }
            _ => {}
        }
    }
}

/// Saves a single `key = value` preference into `menu_style.ini`, preserving all other lines.
fn save_menu_style_key(s: &State, key: &str, value: &str) {
    let path = menu_style_path(s);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out = Vec::new();
    let mut replaced = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        let is_match = !trimmed.starts_with('#')
            && !trimmed.starts_with(';')
            && !trimmed.starts_with('[')
            && trimmed
                .split_once('=')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key));
        if is_match {
            if !replaced {
                out.push(format!("{key} = {value}"));
                replaced = true;
            }
        } else {
            out.push(line.to_owned());
        }
    }
    if !replaced {
        out.push(format!("{key} = {value}"));
    }
    let mut body = out.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, body);
}

const LAYOUT: &[(&str, &[(&str, &[&str])])] = &[
    (
        "Display",
        &[
            ("Output", &["display_mode", "resolution", "*console_model", "*nv_shader_heap", "frame_rate", "sync_interval", "gamma", "hdr", "hdr_peak_brightness", "hdr_black_level", "hdr_brightness", "hdr_paper_white"]),
            ("Atmosphere & Effects", &["rain_fix", "vignette", "aim_vignette", "dark_edges", "depth_of_field", "heat_haze"]),
            ("Telemetry Overlay (F3 / F9)", &["*panel_size", "*panel_corner", "*panel_color", "*panel_opacity", "*panel_small_detail", "panel_scale"]),
            ("Menu", &["*see", "*text", "*style"]),
        ],
    ),
    (
        "Upscaling",
        &[
            ("Super Resolution", &["upscaler", "upscaler_mode", "scaling_mode", "upscaler_sharpening", "upscaler_sharpener"]),
            ("NVIDIA Neural & Ray Reconstruction", &["ray_reconstruction", "neural_rendering", "neural_rendering_scale"]),
            ("Detail", &["taa", "texture_detail", "texture_sharpness", "anisotropic_filtering", "shadow_smoothing", "full_reflections"]),
        ],
    ),
    (
        "Frames",
        &[
            ("Frame Generation", &["frame_generation", "frame_generator"]),
            ("Low Latency & Frame Warp", &["reflex", "anti_lag", "frame_warp", "frame_warp_reach"]),
            ("Motion Blur", &["motion_blur", "motion_blur_limit", "motion_blur_scale"]),
        ],
    ),
    (
        "Camera & World",
        &[
            ("Camera", &["first_person", "first_person_fov"]),
            ("Controller Sticks", &["left_stick_sensitivity", "left_stick_curve", "right_stick_sensitivity", "right_stick_curve"]),
            ("World & Population", &["draw_scale", "crowd_density", "traffic_density"]),
        ],
    ),
];

const UNTESTED_TABS: [&str; 4] = ["Quality", "Shadows", "Textures", "Water"];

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

fn tabs(s: &State) -> Vec<Tab> {
    let find = |key: &str| {
        s.opts
            .iter()
            .position(|o| o.def.key == key && !o.def.ini_only())
    };
    let mut placed = vec![false; s.opts.len()];
    let mut out: Vec<Tab> = LAYOUT
        .iter()
        .map(|(name, sections)| Tab {
            name,
            sections: sections
                .iter()
                .map(|(title, keys)| Section {
                    title,
                    items: keys
                        .iter()
                        .filter_map(|&k| match k {
                            "*console_model" => Some(Item::ConsoleModel),
                            "*nv_shader_heap" => s.menu.look.nv_heap.map(|_| Item::NvShaderHeap),
                            "*style" => Some(Item::Style),
                            "*see" => Some(Item::See),
                            "*text" => Some(Item::Text),
                            "*panel_size" => Some(Item::PanelSize),
                            "*panel_corner" => Some(Item::PanelCorner),
                            "*panel_opacity" => Some(Item::PanelOpacity),
                            "*panel_color" => Some(Item::PanelColor),
                            "*panel_small_detail" => Some(Item::PanelSmallDetail),
                            _ => {
                                let i = find(k)?;
                                placed[i] = true;
                                Some(Item::Opt(i))
                            }
                        })
                        .collect(),
                })
                .filter(|sec| !sec.items.is_empty())
                .collect(),
        })
        .filter(|t| !t.sections.is_empty())
        .collect();

    let mut extra_pic: Vec<Item> = Vec::new();
    for (i, o) in s.opts.iter().enumerate() {
        if !placed[i] && o.def.page == Page::Picture && !o.def.ini_only() {
            placed[i] = true;
            extra_pic.push(Item::Opt(i));
        }
    }
    if !extra_pic.is_empty()
        && let Some(first) = out.first_mut()
    {
        first.sections.push(Section { title: "Other", items: extra_pic });
    }

    let ctrl_rows = menu::control_rows();
    let mut mouse_items = Vec::new();
    let mut bind_items = Vec::new();
    for r in ctrl_rows {
        match r {
            ControlRow::Bind(_) | ControlRow::ResetDefaults => bind_items.push(Item::Control(r)),
            _ => mouse_items.push(Item::Control(r)),
        }
    }
    let mut ctrl_sections = Vec::new();
    if !mouse_items.is_empty() {
        ctrl_sections.push(Section { title: "Mouse, Camera & Pad", items: mouse_items });
    }
    if !bind_items.is_empty() {
        ctrl_sections.push(Section { title: "Keybindings (bindings.ini)", items: bind_items });
    }
    if !ctrl_sections.is_empty() {
        out.push(Tab { name: "Controls", sections: ctrl_sections });
    }

    let mut buckets: [Vec<Item>; 4] = Default::default();
    for (i, o) in s.opts.iter().enumerate() {
        if !placed[i] && !o.def.ini_only() {
            buckets[untested_tab(o.def.key)].push(Item::Opt(i));
        }
    }
    for (name, items) in UNTESTED_TABS.into_iter().zip(buckets) {
        if !items.is_empty() {
            out.push(Tab {
                name,
                sections: vec![Section { title: name, items }],
            });
        }
    }
    out
}

fn items_of(tab: &Tab) -> Vec<Item> {
    tab.sections.iter().flat_map(|s| s.items.iter().copied()).collect()
}

fn choice_count(s: &State, item: Item) -> usize {
    match item {
        Item::Opt(o) => s.opts[o].def.choices.len() + 1,
        Item::ConsoleModel => 3,
        Item::Style => 2,
        Item::NvShaderHeap => NV_HEAP_CHOICES.len(),
        Item::See => SEE_STEPS.len(),
        Item::Text => TEXTS.len(),
        Item::PanelSize => 3,
        Item::PanelCorner => CORNERS.len(),
        Item::PanelOpacity => OPACITIES.len(),
        Item::PanelColor => panels::COLOURS.len(),
        Item::PanelSmallDetail => 2,
        Item::Control(r) => menu::control_choice_count(r),
    }
}

fn current_choice(s: &State, item: Item) -> usize {
    match item {
        Item::Opt(o) => s.opts[o].wanted.map_or(0, |i| i + 1),
        Item::ConsoleModel => {
            let next = s.menu.look.next_console.unwrap_or_else(console::current);
            if next == Console::SeriesS {
                1
            } else if ps5_pro::is_active(&s.opts) {
                2
            } else {
                0
            }
        }
        Item::NvShaderHeap => nv_heap_choice_idx(s.menu.look.nv_heap.flatten()),
        Item::Style => usize::from(s.menu.classic),
        Item::See => s.menu.look.see_idx % SEE_STEPS.len(),
        Item::Text => s.menu.look.text_idx % TEXTS.len(),
        Item::PanelSize => match perf::size() {
            perf::Size::Off => 0,
            perf::Size::Small => 1,
            perf::Size::Medium => 2,
        },
        Item::PanelCorner => {
            let (right, bottom) = panels::sides();
            usize::from(right) | (usize::from(bottom) << 1)
        }
        Item::PanelOpacity => {
            let cur = (panels::opacity() * 100.0).round() as u8;
            OPACITIES.iter().position(|&v| v == cur).unwrap_or(0)
        }
        Item::PanelColor => {
            let cur = panels::background();
            panels::COLOURS.iter().position(|c| c.1 == cur).unwrap_or(0)
        }
        Item::PanelSmallDetail => usize::from(panels::shows(panels::Part::SmallDetail)),
        Item::Control(r) => menu::control_current_idx(r),
    }
}

fn choice_text(s: &State, item: Item, idx: usize) -> String {
    match item {
        Item::Opt(o) => s.opts[o].text(idx.checked_sub(1)),
        Item::ConsoleModel => match idx {
            0 => Console::SeriesX.name().to_owned(),
            1 => Console::SeriesS.name().to_owned(),
            _ => "PS5 Pro".to_owned(),
        },
        Item::NvShaderHeap => nv_heap_choice_label(idx % NV_HEAP_CHOICES.len()).to_owned(),
        Item::Style => if idx == 0 { "Vice Obsidian (Painted)" } else { "Classic Text" }.to_owned(),
        Item::See => format!("{}%", SEE_STEPS[idx % SEE_STEPS.len()]),
        Item::Text => TEXTS[idx % TEXTS.len()].0.to_owned(),
        Item::PanelSize => match idx {
            0 => "Off",
            1 => "Compact Card",
            _ => "Full 4-Graph Studio",
        }
        .to_owned(),
        Item::PanelCorner => CORNERS[idx % CORNERS.len()].to_owned(),
        Item::PanelOpacity => format!("{}%", OPACITIES[idx % OPACITIES.len()]),
        Item::PanelColor => {
            let name = panels::COLOURS[idx % panels::COLOURS.len()].0;
            let mut chars = name.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
        Item::PanelSmallDetail => if idx != 0 { "On" } else { "Off" }.to_owned(),
        Item::Control(r) => menu::control_choice_text(r, idx),
    }
}

fn apply_choice(s: &mut State, item: Item, idx: usize) {
    match item {
        Item::Opt(o) => {
            if let Some(var) = s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
                s.menu.note = Some(format!("Fixed by {var} in environment."));
                return;
            }
            if !menu::hidden(s.opts[o].def, idx) {
                menu::change(s, o, idx.checked_sub(1));
            }
        }
        Item::ConsoleModel => {
            if console_choice::command_line_override() {
                s.menu.note = Some("Fixed by this launch's console argument.".to_owned());
                return;
            }
            let pro = idx == 2;
            let next = if idx == 1 { Console::SeriesS } else { Console::SeriesX };
            let was_pro = ps5_pro::is_active(&s.opts);
            if let Err(error) = console_choice::save(&s.path, next) {
                tracing::warn!(%error, "settings: console model not saved");
                s.menu.note = Some("Could not save Console Model. Check file access and try again.".to_owned());
                return;
            }
            s.menu.look.next_console = Some(next);
            let nvidia = victory_gpu::is_nvidia_host();
            if pro {
                match ps5_pro::apply(s, true, nvidia) {
                    Ok((changed, needs_restart)) => {
                        let restart = needs_restart || next != console::current();
                        s.menu.note = Some(if restart {
                            format!("PS5 Pro applied ({changed} settings). Restart for full effect.")
                        } else {
                            format!("PS5 Pro applied ({changed} settings updated).")
                        });
                    }
                    Err(error) => {
                        tracing::warn!(%error, "settings: PS5 Pro overrides not saved");
                        s.menu.note = Some("Could not save PS5 Pro overrides. Check file access.".to_owned());
                    }
                }
            } else if was_pro {
                match ps5_pro::apply(s, false, nvidia) {
                    Ok((reverted, _)) => {
                        s.menu.note = Some(format!(
                            "{} saved ({reverted} PS5 Pro overrides reverted).",
                            next.name()
                        ));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "settings: PS5 Pro revert not saved");
                        s.menu.note = Some("Saved console model, but could not revert PS5 Pro overrides.".to_owned());
                    }
                }
            } else {
                s.menu.note = Some(format!("{} saved for next launch.", next.name()));
            }
        }
        Item::NvShaderHeap => {
            let target = NV_HEAP_CHOICES[idx % NV_HEAP_CHOICES.len()];
            request_nv_shader_heap(s, target);
        }
        Item::Style => {
            s.menu.classic = idx != 0;
            s.menu.look.choosing = None;
            save_menu_style_key(s, "style", if s.menu.classic { "classic" } else { "new" });
        }
        Item::See => {
            let i = idx % SEE_STEPS.len();
            s.menu.look.see_idx = i;
            save_menu_style_key(s, "see", &SEE_STEPS[i].to_string());
        }
        Item::Text => {
            let i = idx % TEXTS.len();
            s.menu.look.text_idx = i;
            save_menu_style_key(s, "text", TEXT_KEYS[i]);
        }
        Item::PanelSize => {
            let (sz, val) = match idx {
                0 => (perf::Size::Off, "0"),
                1 => (perf::Size::Small, "1"),
                _ => (perf::Size::Medium, "2"),
            };
            perf::set_size(sz);
            save_menu_style_key(s, "perf_overlay", val);
        }
        Item::PanelCorner => {
            let val = CORNER_KEYS[idx % CORNER_KEYS.len()];
            panels::set("panel_corner", val);
            save_menu_style_key(s, "panel_corner", val);
        }
        Item::PanelOpacity => {
            let pct = OPACITIES[idx % OPACITIES.len()].to_string();
            panels::set("panel_opacity", &pct);
            save_menu_style_key(s, "panel_opacity", &pct);
        }
        Item::PanelColor => {
            let val = panels::COLOURS[idx % panels::COLOURS.len()].0;
            panels::set("panel_color", val);
            save_menu_style_key(s, "panel_color", val);
        }
        Item::PanelSmallDetail => {
            let val = if idx != 0 { "1" } else { "0" };
            panels::set("panel_small_detail", val);
            save_menu_style_key(s, "panel_small_detail", val);
        }
        Item::Control(r) => menu::apply_control_choice(s, r, idx),
    }
}

/// Visible raw choice indices for `item` (skipping entries hidden by `menu::hidden`).
fn visible_choices(s: &State, item: Item) -> Vec<usize> {
    let n = choice_count(s, item);
    match item {
        Item::Opt(o) => (0..n).filter(|&i| !menu::hidden(s.opts[o].def, i)).collect(),
        Item::ConsoleModel if console_choice::command_line_override() => Vec::new(),
        _ => (0..n).collect(),
    }
}

fn reset_item(s: &mut State, item: Item) {
    match item {
        Item::Opt(o) => {
            if let Some(var) = s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
                s.menu.note = Some(format!("Fixed by {var} in environment."));
            } else {
                menu::change(s, o, None);
                s.menu.note = Some(format!("Reset {} to default.", s.opts[o].def.label));
            }
        }
        Item::ConsoleModel => apply_choice(s, item, 0),
        Item::NvShaderHeap => apply_choice(s, item, 2),
        Item::Style => {
            s.menu.classic = false;
            save_menu_style_key(s, "style", "new");
            s.menu.note = Some("Reset Menu Style to default.".to_owned());
        }
        Item::See => {
            s.menu.look.see_idx = 0;
            save_menu_style_key(s, "see", &SEE_STEPS[0].to_string());
            s.menu.note = Some("Reset Menu Transparency to default.".to_owned());
        }
        Item::Text => {
            s.menu.look.text_idx = 0;
            save_menu_style_key(s, "text", TEXT_KEYS[0]);
            s.menu.note = Some("Reset Menu Text Size to default.".to_owned());
        }
        Item::PanelSize => {
            perf::set_size(perf::Size::Off);
            save_menu_style_key(s, "perf_overlay", "0");
            s.menu.note = Some("Reset Telemetry Card to default.".to_owned());
        }
        Item::PanelCorner => {
            panels::set("panel_corner", "top-left");
            save_menu_style_key(s, "panel_corner", "top-left");
            s.menu.note = Some("Reset Telemetry Corner to default.".to_owned());
        }
        Item::PanelOpacity => {
            panels::set("panel_opacity", "80");
            save_menu_style_key(s, "panel_opacity", "80");
            s.menu.note = Some("Reset Telemetry Opacity to default.".to_owned());
        }
        Item::PanelColor => {
            panels::set("panel_color", "plum");
            save_menu_style_key(s, "panel_color", "plum");
            s.menu.note = Some("Reset Telemetry Theme to default.".to_owned());
        }
        Item::PanelSmallDetail => {
            panels::set("panel_small_detail", "1");
            save_menu_style_key(s, "panel_small_detail", "1");
            s.menu.note = Some("Reset Compact Card 1% Lows to default.".to_owned());
        }
        Item::Control(ControlRow::ResetDefaults) => {
            step_item(s, item, RIGHT, s.menu.note.as_deref() == Some(RESET_CONTROLS_AGAIN));
        }
        Item::Control(ControlRow::Bind(_)) => {
            s.menu.note = Some("Use Reset controls to defaults to restore bindings.ini.".to_owned());
        }
        Item::Control(r) => {
            let def = match r {
                ControlRow::AimSensitivity => 5, // 0.0015
                ControlRow::StickSensitivity => 2, // 0.100
                ControlRow::VehicleAutoCenter => 1, // auto (1.5s)
                ControlRow::KeyboardDriving
                | ControlRow::NativeActions
                | ControlRow::WheelWeaponSwitch
                | ControlRow::AutoPadLayout => 1, // on
                _ => 0,
            };
            menu::apply_control_choice(s, r, def);
        }
    }
}

fn step_item(s: &mut State, item: Item, dir: u32, armed_reset_controls: bool) {
    match item {
        Item::Control(ControlRow::Bind(idx)) => {
            menu::begin_rebind(s, idx);
        }
        Item::Control(ControlRow::ResetDefaults) => {
            if armed_reset_controls {
                menu::reset_controls_now(s);
            } else {
                s.menu.note = Some(RESET_CONTROLS_AGAIN.to_owned());
            }
        }
        _ => {
            let n = choice_count(s, item);
            if n <= 1 {
                return;
            }
            let cur = current_choice(s, item);
            let step = if dir & LEFT != 0 { n - 1 } else { 1 };
            let next = if let Item::Opt(o) = item {
                menu::step_choice(s.opts[o].def, cur, step, n)
            } else {
                (cur + step) % n
            };
            apply_choice(s, item, next);
        }
    }
}

pub(super) fn act_on(s: &mut State, act: u32) {
    let all = tabs(s);
    if all.is_empty() {
        return;
    }
    if s.menu.look.row.len() != all.len() {
        s.menu.look.row.resize(all.len(), 0);
    }
    let tab = s.menu.look.tab.min(all.len() - 1);
    s.menu.look.tab = tab;
    let list = items_of(&all[tab]);
    let at = s.menu.look.row[tab].min(list.len().saturating_sub(1));
    s.menu.look.row[tab] = at;
    s.menu.look.scroll = None;

    if s.menu.look.ask_reset {
        if act & CONFIRM != 0 {
            for &item in &list {
                if let Item::Opt(o) = item
                    && s.opts[o].env.is_none()
                {
                    menu::change(s, o, None);
                }
            }
            s.menu.look.ask_reset = false;
            s.menu.look.hover = None;
            s.menu.note = Some("Tab reset to defaults.".to_owned());
        } else if act & BACK != 0 {
            s.menu.look.ask_reset = false;
            s.menu.look.hover = None;
        }
        return;
    }

    let Some(&item) = list.get(at) else { return };
    let armed_reset_controls = s.menu.note.as_deref() == Some(RESET_CONTROLS_AGAIN);

    if let Some(c) = s.menu.look.choosing {
        let vis = visible_choices(s, item);
        let n = vis.len().max(1);
        let cur_vis = c.min(n - 1);
        if act & (UP | LEFT) != 0 {
            s.menu.look.choosing = Some((cur_vis + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.look.choosing = Some((cur_vis + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.look.choosing = None;
            if let Some(&raw) = vis.get(cur_vis) {
                apply_choice(s, item, raw);
            }
        } else if act & BACK != 0 {
            s.menu.look.choosing = None;
        }
        return;
    }

    if act & UP != 0 {
        s.menu.look.row[tab] = if at == 0 { list.len() - 1 } else { at - 1 };
        s.menu.look.hover = None;
        s.menu.note = None;
    } else if act & DOWN != 0 {
        s.menu.look.row[tab] = (at + 1) % list.len();
        s.menu.look.hover = None;
        s.menu.note = None;
    } else if act & PREV_PAGE != 0 {
        s.menu.look.tab = (tab + all.len() - 1) % all.len();
        s.menu.look.choosing = None;
        s.menu.look.scroll = None;
        s.menu.look.hover = None;
        s.menu.note = None;
    } else if act & NEXT_PAGE != 0 {
        s.menu.look.tab = (tab + 1) % all.len();
        s.menu.look.choosing = None;
        s.menu.look.scroll = None;
        s.menu.look.hover = None;
        s.menu.note = None;
    } else if act & (LEFT | RIGHT) != 0 {
        s.menu.look.hover = None;
        s.menu.note = None;
        step_item(s, item, act, armed_reset_controls);
    } else if act & RESET != 0 {
        s.menu.look.choosing = None;
        s.menu.look.hover = None;
        reset_item(s, item);
    } else if act & RESET_ALL != 0 {
        s.menu.look.choosing = None;
        s.menu.look.hover = None;
        if list.iter().any(|&it| matches!(it, Item::Opt(o) if s.opts[o].env.is_none())) {
            s.menu.look.ask_reset = true;
            s.menu.note = None;
        } else {
            s.menu.note = Some("Nothing on this tab to reset.".to_owned());
        }
    } else if act & CONFIRM != 0 {
        s.menu.look.hover = None;
        match item {
            Item::Control(ControlRow::Bind(idx)) => menu::begin_rebind(s, idx),
            Item::Control(ControlRow::ResetDefaults) => {
                step_item(s, item, RIGHT, armed_reset_controls);
            }
            _ => {
                let vis = visible_choices(s, item);
                if vis.len() == 2 {
                    step_item(s, item, RIGHT, armed_reset_controls);
                } else if vis.len() > 2 {
                    if let Item::Opt(o) = item
                        && let Some(var) = s.opts[o].def.env.filter(|_| s.opts[o].env.is_some())
                    {
                        s.menu.note = Some(format!("Fixed by {var} in environment."));
                    } else {
                        let raw_cur = current_choice(s, item);
                        let vis_cur = vis.iter().position(|&raw| raw == raw_cur).unwrap_or(0);
                        s.menu.look.choosing = Some(vis_cur);
                    }
                }
            }
        }
    } else if act & BACK != 0 {
        menu::close(s);
    }
}

pub(super) fn on_pointer(s: &mut State, ev: PointerEvent) -> bool {
    let all = tabs(s);
    if all.is_empty() {
        return false;
    }
    if s.menu.look.row.len() != all.len() {
        s.menu.look.row.resize(all.len(), 0);
    }
    let tab = s.menu.look.tab.min(all.len() - 1);
    s.menu.look.tab = tab;
    let list = items_of(&all[tab]);

    match ev {
        PointerEvent::Wheel { delta } => {
            if delta == 0 {
                return false;
            }
            let v = view(s);
            let layout = build_hit_layout(&v);
            if layout.max_scroll <= 0.0 {
                return false;
            }
            let cur = s.menu.look.scroll.unwrap_or(layout.scroll);
            let step = -(delta as f32 / 120.0) * 84.0;
            let next = (cur + step).clamp(0.0, layout.max_scroll);
            if (next - cur).abs() < 0.5 {
                return false;
            }
            s.menu.look.scroll = Some(next);
            true
        }
        PointerEvent::Move { x, y, w, h } => {
            let v = view(s);
            let layout = build_hit_layout(&v);
            let (rx, ry) = client_to_ref(x, y, w, h);
            let hit = hit_test(&layout, rx, ry);
            if hit != s.menu.look.hover {
                s.menu.look.hover = hit;
                return true;
            }
            false
        }
        PointerEvent::RightDown { x, y, w, h } => {
            let v = view(s);
            let layout = build_hit_layout(&v);
            let (rx, ry) = client_to_ref(x, y, w, h);
            let hit = hit_test(&layout, rx, ry);
            s.menu.look.hover = hit;
            if s.menu.look.ask_reset {
                s.menu.look.ask_reset = false;
                s.menu.look.hover = None;
                return true;
            }
            if s.menu.look.choosing.take().is_some() {
                return true;
            }
            if let Some(HitTarget::Row(r) | HitTarget::RowPrev(r) | HitTarget::RowNext(r)) = hit
                && r < list.len()
            {
                let item = list[r];
                s.menu.look.row[tab] = r;
                s.menu.note = None;
                if !matches!(item, Item::Control(ControlRow::Bind(_) | ControlRow::ResetDefaults)) {
                    step_item(s, item, LEFT, false);
                }
                return true;
            }
            menu::close(s);
            true
        }
        PointerEvent::LeftDown { x, y, w, h } => {
            let v = view(s);
            let layout = build_hit_layout(&v);
            let (rx, ry) = client_to_ref(x, y, w, h);
            let Some(hit) = hit_test(&layout, rx, ry) else {
                return false;
            };
            let armed_reset_controls = s.menu.note.as_deref() == Some(RESET_CONTROLS_AGAIN);
            s.menu.look.hover = Some(hit);
            match hit {
                HitTarget::Close => {
                    menu::close(s);
                    true
                }
                HitTarget::ResetYes => {
                    act_on(s, CONFIRM);
                    true
                }
                HitTarget::ResetNo => {
                    s.menu.look.ask_reset = false;
                    s.menu.look.hover = None;
                    true
                }
                HitTarget::Tab(t) => {
                    if t < all.len() {
                        s.menu.look.tab = t;
                        s.menu.look.choosing = None;
                        s.menu.look.scroll = None;
                        s.menu.look.hover = None;
                        s.menu.note = None;
                    }
                    true
                }
                HitTarget::Row(r) => {
                    if r < list.len() {
                        s.menu.look.row[tab] = r;
                        s.menu.look.choosing = None;
                        s.menu.note = None;
                        step_item(s, list[r], RIGHT, armed_reset_controls);
                    }
                    true
                }
                HitTarget::RowPrev(r) => {
                    if r < list.len() {
                        s.menu.look.row[tab] = r;
                        s.menu.look.choosing = None;
                        s.menu.note = None;
                        step_item(s, list[r], LEFT, armed_reset_controls);
                    }
                    true
                }
                HitTarget::RowNext(r) => {
                    if r < list.len() {
                        s.menu.look.row[tab] = r;
                        s.menu.look.choosing = None;
                        s.menu.note = None;
                        step_item(s, list[r], RIGHT, armed_reset_controls);
                    }
                    true
                }
                HitTarget::Option(vis_idx) => {
                    let r = s.menu.look.row[tab].min(list.len().saturating_sub(1));
                    if let Some(&item) = list.get(r) {
                        s.menu.look.choosing = None;
                        s.menu.note = None;
                        let vis = visible_choices(s, item);
                        if let Some(&raw) = vis.get(vis_idx) {
                            apply_choice(s, item, raw);
                        }
                    }
                    true
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Control {
    Switch(bool),
    Choice,
    Keybind { listening: bool },
}

#[derive(Clone)]
enum Line {
    Heading(String),
    Row {
        label: String,
        value: String,
        values: Vec<String>,
        control: Control,
        dim: bool,
        pending: bool,
    },
}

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
    pub(super) choosing: Option<usize>,
    notes: Vec<String>,
    foot_note: Option<String>,
    pad: bool,
    ask_reset: bool,
    see: u8,
    text: f32,
    words: Words,
}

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

fn item_meta(s: &State, item: Item) -> (String, String, String, Control, bool, bool, Vec<(String, bool)>, Vec<String>) {
    match item {
        Item::Opt(o) => {
            let opt = &s.opts[o];
            let label = opt.def.label.to_owned();
            let value = match &opt.env {
                Some((text, _)) => text.clone(),
                None => opt.text(opt.wanted),
            };
            let about = opt.def.about.to_owned();
            let cur = current_choice(s, item);
            let choices: Vec<(String, bool)> = if opt.env.is_some() {
                Vec::new()
            } else {
                visible_choices(s, item)
                    .into_iter()
                    .map(|i| (opt.text(i.checked_sub(1)), i == cur))
                    .collect()
            };
            let is_off_on = opt.def.choices.len() == 2
                && opt.def.choices[0].text == "off"
                && opt.def.choices[1].text == "on";
            // Only render as an ON/OFF toggle pill once explicitly set to off/on;
            // when on Default (`None`) keep Choice chevrons so the user sees Default
            // and the first click visibly advances to off/on.
            let control = match opt.wanted {
                Some(i) if is_off_on && opt.env.is_none() => Control::Switch(i == 1),
                _ => Control::Choice,
            };
            let dim = opt.env.is_some();
            let pending = opt.wanted != opt.running && matches!(opt.when(s.live), When::Start(_));
            let mut notes = Vec::new();
            if let Some(var) = opt.def.env.filter(|_| opt.env.is_some()) {
                notes.push(format!("Locked by {var} in the environment."));
            } else {
                let status = super::ours_status(opt.def);
                match opt.when(s.live) {
                    When::Now => notes.push(format!("\tTakes effect immediately. {status}").trim_end().to_owned()),
                    When::Reset => notes.push(format!("\tApplies at the next frame reset. {status}").trim_end().to_owned()),
                    When::Start(why) => {
                        notes.push(format!("Takes effect at next start ({why})."));
                        if !status.is_empty() {
                            notes.push(format!("\t{status}"));
                        }
                    }
                }
            }
            (label, value, about, control, dim, pending, choices, notes)
        }
        Item::ConsoleModel => {
            let running = console::current();
            let fixed = console_choice::command_line_override();
            let next = s.menu.look.next_console.unwrap_or(running);
            let pro = next == Console::SeriesX && ps5_pro::is_active(&s.opts);
            let current_name = if fixed {
                if running == Console::SeriesX && ps5_pro::is_active(&s.opts) {
                    "PS5 Pro".to_owned()
                } else {
                    running.name().to_owned()
                }
            } else if pro {
                "PS5 Pro".to_owned()
            } else {
                next.name().to_owned()
            };
            let choices = if fixed {
                Vec::new()
            } else {
                vec![
                    (Console::SeriesX.name().to_owned(), next == Console::SeriesX && !pro),
                    (Console::SeriesS.name().to_owned(), next == Console::SeriesS),
                    ("PS5 Pro".to_owned(), pro),
                ]
            };
            let note = if fixed {
                "Fixed by this launch's console argument.".to_owned()
            } else if pro {
                format!("Series X + 47 PS5 Pro detail overrides (12+ GB VRAM recommended). Running {}.", running.name())
            } else {
                format!("Takes effect at next launch. Running {}.", running.name())
            };
            (
                "Console Model".to_owned(),
                current_name,
                "Console memory model and quality baseline. PS5 Pro adds high-detail RT, shadow, water and texture overrides on Series X.".to_owned(),
                Control::Choice,
                fixed,
                !fixed && next != running,
                choices,
                vec![note],
            )
        }
        Item::NvShaderHeap => {
            let saved = s.menu.look.nv_heap.flatten();
            let startup = nvprofile::startup_heap_mb().flatten();
            let (in_flight, pending_target) = {
                let task = NV_HEAP_TASK.lock().unwrap_or_else(|e| e.into_inner());
                (task.in_flight, task.target_mb)
            };
            let cur_idx = nv_heap_choice_idx(saved);
            let pending = saved != startup;
            let value = if in_flight {
                format!("Setting {}...", nv_heap_short_label(pending_target))
            } else {
                nv_heap_short_label(saved)
            };
            let choices = (0..NV_HEAP_CHOICES.len())
                .map(|i| (nv_heap_choice_label(i).to_owned(), i == cur_idx))
                .collect();
            let mut notes = vec![format!(
                "Takes effect at next launch. Active this run: {}.",
                nv_heap_short_label(startup)
            )];
            if in_flight {
                notes.push("Waiting for Administrator prompt (UAC)...".to_owned());
            } else {
                notes.push("\tChanging triggers a one-time Administrator prompt to update NVIDIA DRS (0x001ABC0F).".to_owned());
            }
            (
                "NVIDIA Shader Heap".to_owned(),
                value,
                "NVIDIA driver shader heap size (setting 0x001ABC0F). Raising from the 512 MiB driver default to 2048 MiB prevents 0x887A0005 device removals with large shader caches.".to_owned(),
                Control::Choice,
                in_flight,
                pending,
                choices,
                notes,
            )
        }
        Item::Style => (
            "Menu Style".to_owned(),
            choice_text(s, item, current_choice(s, item)),
            "Switch between the painted Vice Obsidian menu and the classic text-grid panel.".to_owned(),
            Control::Choice,
            false,
            false,
            vec![
                ("Vice Obsidian (Painted)".to_owned(), !s.menu.classic),
                ("Classic Text".to_owned(), s.menu.classic),
            ],
            vec!["\tTakes effect immediately.".to_owned()],
        ),
        Item::See => {
            let cur = current_choice(s, item);
            (
                "Menu Transparency".to_owned(),
                choice_text(s, item, cur),
                "How see-through the obsidian-plum menu backdrop is over the live game.".to_owned(),
                Control::Choice,
                false,
                false,
                (0..SEE_STEPS.len()).map(|i| (choice_text(s, item, i), i == cur)).collect(),
                vec!["\tTakes effect immediately.".to_owned()],
            )
        }
        Item::Text => {
            let cur = current_choice(s, item);
            (
                "Menu Text Size".to_owned(),
                choice_text(s, item, cur),
                "Scale menu labels, controls, and descriptions without changing the layout.".to_owned(),
                Control::Choice,
                false,
                false,
                (0..TEXTS.len()).map(|i| (choice_text(s, item, i), i == cur)).collect(),
                vec!["\tTakes effect immediately.".to_owned()],
            )
        }
        Item::PanelSize => {
            let cur = current_choice(s, item);
            (
                "Telemetry Card (F3 / F9)".to_owned(),
                choice_text(s, item, cur),
                "Show or cycle the Vice Obsidian performance telemetry overlay (Compact or 4-Graph Studio).".to_owned(),
                Control::Choice,
                false,
                false,
                (0..3).map(|i| (choice_text(s, item, i), i == cur)).collect(),
                vec!["\tTakes effect immediately (F3 or F9 also cycles live).".to_owned()],
            )
        }
        Item::PanelCorner => {
            let cur = current_choice(s, item);
            (
                "Telemetry Corner".to_owned(),
                choice_text(s, item, cur),
                "Screen corner where the F3/F9 telemetry card sits.".to_owned(),
                Control::Choice,
                false,
                false,
                (0..CORNERS.len()).map(|i| (choice_text(s, item, i), i == cur)).collect(),
                vec!["\tTakes effect immediately.".to_owned()],
            )
        }
        Item::PanelOpacity => {
            let cur = current_choice(s, item);
            (
                "Telemetry Opacity".to_owned(),
                choice_text(s, item, cur),
                "Opacity of the Vice Obsidian telemetry card background.".to_owned(),
                Control::Choice,
                false,
                false,
                (0..OPACITIES.len()).map(|i| (choice_text(s, item, i), i == cur)).collect(),
                vec!["\tTakes effect immediately.".to_owned()],
            )
        }
        Item::PanelColor => {
            let cur = current_choice(s, item);
            (
                "Telemetry Theme".to_owned(),
                choice_text(s, item, cur),
                "Background colour palette for the F3/F9 telemetry card.".to_owned(),
                Control::Choice,
                false,
                false,
                (0..panels::COLOURS.len()).map(|i| (choice_text(s, item, i), i == cur)).collect(),
                vec!["\tTakes effect immediately.".to_owned()],
            )
        }
        Item::PanelSmallDetail => {
            let cur = current_choice(s, item);
            (
                "Compact Card 1% Lows".to_owned(),
                choice_text(s, item, cur),
                "Show frame time and 1% low figures on the compact F3/F9 telemetry card.".to_owned(),
                Control::Switch(cur != 0),
                false,
                false,
                vec![("Off".to_owned(), cur == 0), ("On".to_owned(), cur != 0)],
                vec!["\tTakes effect immediately.".to_owned()],
            )
        }
        Item::Control(r) => {
            let (label, value, when, about) = menu::control_row_view(r);
            let listening = matches!(r, ControlRow::Bind(idx) if s.menu.rebind.as_ref().is_some_and(|rb| rb.control_idx == idx));
            let n = menu::control_choice_count(r);
            let cur = menu::control_current_idx(r);
            let choices = (0..n).map(|i| (menu::control_choice_text(r, i), i == cur)).collect();
            let control = match r {
                ControlRow::Bind(_) => Control::Keybind { listening },
                ControlRow::ResetDefaults => Control::Choice,
                _ if n == 2 => Control::Switch(cur != 0),
                _ => Control::Choice,
            };
            let display_val = if listening { "Press key...".to_owned() } else { value };
            let note = if listening {
                "Press any keyboard key or Mouse1..Mouse5. Esc cancels; Delete clears.".to_owned()
            } else if let ControlRow::Bind(idx) = r {
                format!("\tDefault: {}. Saves immediately to bindings.ini.", mnk::CONTROLS[idx].default_text)
            } else if when == "next start" {
                "Takes effect at next start (saved to bindings.ini).".to_owned()
            } else {
                "\tApplies immediately (saved to bindings.ini).".to_owned()
            };
            (label.to_owned(), display_val, about.to_owned(), control, false, false, choices, vec![note])
        }
    }
}

fn view(s: &State) -> View {
    let all = tabs(s);
    let tab = s.menu.look.tab.min(all.len().saturating_sub(1));
    let mut lines = Vec::new();
    let total_rows = all.get(tab).map_or(0, |t| items_of(t).len());
    let picked_row = s.menu.look.row.get(tab).copied().unwrap_or(0).min(total_rows.saturating_sub(1));
    let mut picked_line = 0usize;
    let mut row_idx = 0usize;
    let mut help_title = String::new();
    let mut help_text = String::new();
    let mut options = Vec::new();
    let mut notes = Vec::new();

    if let Some(t) = all.get(tab) {
        for sec in &t.sections {
            lines.push(Line::Heading(sec.title.to_owned()));
            for &item in &sec.items {
                let (label, value, about, control, dim, pending, choices, item_notes) = item_meta(s, item);
                let values = choices.iter().map(|(v, _)| v.clone()).collect();
                if row_idx == picked_row {
                    picked_line = lines.len();
                    help_title = label.clone();
                    help_text = about;
                    options = choices;
                    notes = item_notes;
                }
                lines.push(Line::Row {
                    label,
                    value,
                    values,
                    control,
                    dim,
                    pending,
                });
                row_idx += 1;
            }
        }
    }
    let pending_any = s
        .opts
        .iter()
        .any(|o| o.wanted != o.running && matches!(o.when(s.live), When::Start(_)))
        || (!console_choice::command_line_override()
            && s.menu.look.next_console.is_some_and(|next| next != console::current()))
        || s.menu.look.nv_heap.is_some_and(|saved| saved != nvprofile::startup_heap_mb().flatten());
    let series_s = crate::console::current() == crate::console::Console::SeriesS;

    View {
        chinese: false,
        series_s,
        pending_any,
        title: "VICTORY-MA".to_owned(),
        tabs: all.iter().map(|t| t.name.to_ascii_uppercase()).collect(),
        tab,
        lines,
        picked: picked_line,
        scroll_override: s.menu.look.scroll,
        hover: s.menu.look.hover,
        help_title: help_title.to_ascii_uppercase(),
        help_text,
        options,
        choosing: s.menu.look.choosing,
        notes,
        foot_note: s.menu.note.clone(),
        pad: s.menu.look.pad,
        ask_reset: s.menu.look.ask_reset,
        see: SEE_STEPS[s.menu.look.see_idx % SEE_STEPS.len()],
        text: TEXTS[s.menu.look.text_idx % TEXTS.len()].1,
        words: Words {
            options: "OPTIONS".to_owned(),
            next_start: "NEXT START".to_owned(),
            buttons: [
                ("RESET TAB".to_owned(), 'Y'),
                ("RESET ROW".to_owned(), 'X'),
                ("SWITCH TAB".to_owned(), 'T'),
                ("SELECT".to_owned(), 'A'),
                ("BACK".to_owned(), 'B'),
            ],
            reset_title: "RESET TAB TO DEFAULTS".to_owned(),
            reset_text: "Restore every setting on this tab to its default value?".to_owned(),
            yes: "YES, RESET".to_owned(),
            no: "CANCEL".to_owned(),
        },
    }
}

pub(super) fn show(s: &State) -> bool {
    if s.opts.is_empty() {
        return false;
    }
    let v = view(s);
    // Probe GDI painting once; afterwards skip the throwaway 320x180 pass so
    // mouse hover, scroll, and clicks redraw without extra latency.
    static GDI_OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*GDI_OK.get_or_init(|| paint(&v, 320, 180).is_some()) {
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

    /// `text` cut with "â€¦" to fit `room`.
    fn fitted(&mut self, text: &str, font: Font, room: f32) -> String {
        if self.width(text, font) <= room {
            return text.to_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        for n in (0..chars.len()).rev() {
            let cut = chars[..n].iter().collect::<String>().trim_end().to_owned() + "â€¦";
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
        let cjk = false;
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
    let yes_no = ("ON", "OFF");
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
    let has_warn = picked_pending || v.notes.iter().any(|n| !n.starts_with('\t'));
    c.rect(card_x0, card_y0, card_x0 + card_stripe_w, card_y1, if has_warn { AMBER } else { CYAN }, 1.0, true);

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
mod tests {
    use super::*;
    use crate::settings::{Opt, State, file};
    use victory_game::settings::SETTINGS;

    fn test_state() -> State {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("victory-look-test-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.ini");
        let opts = SETTINGS
            .iter()
            .map(|def| Opt {
                def,
                wanted: None,
                running: None,
                queued: None,
                title: None,
                env: None,
            })
            .collect();
        State {
            path,
            file: file::File::parse(""),
            opts,
            menu: menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        }
    }

    #[test]
    fn display_shows_console_and_resolution_saves_for_restart_only() {
        let mut s = test_state();
        let display = &tabs(&s)[0];
        let output = display.sections.iter().find(|section| section.title == "Output").unwrap();
        assert!(output.items.contains(&Item::ConsoleModel));
        assert!(!output.items.contains(&Item::NvShaderHeap));
        s.menu.look.nv_heap = Some(None);
        let display_nv = &tabs(&s)[0];
        let output_nv = display_nv.sections.iter().find(|section| section.title == "Output").unwrap();
        assert!(output_nv.items.contains(&Item::NvShaderHeap));
        assert_eq!(current_choice(&s, Item::NvShaderHeap), 0);
        let (label, value, _, _, _, pending, choices, _) = item_meta(&s, Item::NvShaderHeap);
        assert_eq!(label, "NVIDIA Shader Heap");
        assert_eq!(value, "512 MiB (Driver Default)");
        assert!(!pending);
        assert_eq!(choices.len(), 3);
        s.menu.look.nv_heap = Some(Some(2048));
        assert_eq!(current_choice(&s, Item::NvShaderHeap), 2);
        let (_, value_2048, _, _, _, pending_2048, _, _) = item_meta(&s, Item::NvShaderHeap);
        assert_eq!(value_2048, "2048 MiB");
        assert!(pending_2048);
        s.menu.look.nv_heap = None;
        let index = s.opts.iter().position(|opt| opt.def.key == "resolution").unwrap();
        let item = Item::Opt(index);
        assert!(output.items.contains(&item));
        let expected = s.opts[index].def.choices.iter().position(|choice| choice.text == "3440x1440").unwrap();
        apply_choice(&mut s, item, expected + 1);
        assert_eq!(s.opts[index].wanted, Some(expected));
        assert_eq!(s.opts[index].running, None);
        assert!(s.opts[index].queued.is_none());
        assert!(s.file.text().contains("resolution = 3440x1440"));
        let (label, _, _, _, _, pending, _, notes) = item_meta(&s, item);
        assert_eq!(label, "Resolution");
        assert!(pending);
        assert!(notes.iter().any(|note| note.contains("next start")));

        s.opts[index].env = Some(("1920x1080".to_owned(), victory_game::settings::size(1920, 1080)));
        let (_, text, _, _, dim, _, _, _) = item_meta(&s, item);
        assert_eq!(text, "1920x1080");
        assert!(dim);
        apply_choice(&mut s, item, 0);
        assert_eq!(s.opts[index].wanted, Some(expected));
    }

    #[test]
    fn picked_indexes_the_selected_row_line_across_section_headings() {
        let mut s = test_state();
        let all = tabs(&s);
        let tab0_rows = items_of(&all[0]);
        assert!(tab0_rows.len() > 8, "Display tab should span multiple sections");

        for target_row in 0..tab0_rows.len() {
            s.menu.look.row = vec![0; all.len()];
            s.menu.look.row[0] = target_row;
            let v = view(&s);
            let picked_line = v.lines.get(v.picked).expect("v.picked must index a valid line");
            match picked_line {
                Line::Row { label, .. } => {
                    assert_eq!(
                        label.to_ascii_uppercase(),
                        v.help_title,
                        "row {target_row} must highlight the same row shown in the Help card"
                    );
                }
                Line::Heading(h) => panic!("v.picked landed on Heading({h:?}) for row {target_row}"),
            }
        }
    }

    #[test]
    fn pointer_click_steps_row_forward_and_right_click_steps_backward() {
        let mut s = test_state();
        let v = view(&s);
        let layout = build_hit_layout(&v);
        let row0 = layout.rows.first().expect("first row visible");
        let cx = ((row0.rect.0 + row0.rect.2) * 0.5).round() as i32;
        let cy = ((row0.rect.1 + row0.rect.3) * 0.5).round() as i32;

        let all = tabs(&s);
        let item0 = items_of(&all[0])[row0.row_idx];
        let before = current_choice(&s, item0);

        assert!(on_pointer(&mut s, PointerEvent::LeftDown { x: cx, y: cy, w: 1920, h: 1080 }));
        let after_left = current_choice(&s, item0);
        assert_ne!(after_left, before, "left click must advance value immediately");

        assert!(on_pointer(&mut s, PointerEvent::RightDown { x: cx, y: cy, w: 1920, h: 1080 }));
        let after_right = current_choice(&s, item0);
        assert_eq!(after_right, before, "right click on a row must step backward, not close");
    }

    #[test]
    fn keyboard_tab_switch_reset_and_choosing_align_with_visible_options() {
        let mut s = test_state();
        let tab_count = tabs(&s).len();
        assert!(tab_count >= 5);

        act_on(&mut s, NEXT_PAGE);
        assert_eq!(s.menu.look.tab, 1);
        act_on(&mut s, PREV_PAGE);
        assert_eq!(s.menu.look.tab, 0);

        // Open choosing list on first multi-choice row and confirm second visible option.
        act_on(&mut s, CONFIRM);
        assert_eq!(s.menu.look.choosing, Some(0));
        act_on(&mut s, DOWN);
        assert_eq!(s.menu.look.choosing, Some(1));
        act_on(&mut s, CONFIRM);
        assert_eq!(s.menu.look.choosing, None);

        // Space / X resets the row back to default (choice 0).
        let item0 = items_of(&tabs(&s)[0])[0];
        assert_ne!(current_choice(&s, item0), 0);
        act_on(&mut s, RESET);
        assert_eq!(current_choice(&s, item0), 0);

        // F / Y opens the reset-tab modal and Esc cancels it cleanly.
        act_on(&mut s, RESET_ALL);
        assert!(s.menu.look.ask_reset);
        act_on(&mut s, BACK);
        assert!(!s.menu.look.ask_reset);
    }

    #[test]
    fn client_to_ref_handles_ultrawide_pillarboxing() {
        // 3440x1440 has scale k = 1440/1080 = 1.3333, ox = (3440 - 2560)/2 = 440.
        let (rx, ry) = client_to_ref(440, 0, 3440, 1440);
        assert!(rx.abs() < 0.01 && ry.abs() < 0.01);
        let (rx2, ry2) = client_to_ref(3000, 1440, 3440, 1440);
        assert!((rx2 - 1920.0).abs() < 0.01 && (ry2 - 1080.0).abs() < 0.01);
    }

    #[test]
    fn menu_style_ini_loads_and_preserves_other_keys() {
        let mut s = test_state();
        let style_path = menu_style_path(&s);
        std::fs::write(&style_path, "advisor = 0\nconsole = series-x\nsee = 20\ntext = large\nstyle = new\n")
            .unwrap();
        load_menu_style(&mut s);
        assert!(!s.menu.classic);
        assert_eq!(SEE_STEPS[s.menu.look.see_idx], 20);
        assert_eq!(TEXT_KEYS[s.menu.look.text_idx], "large");

        apply_choice(&mut s, Item::See, 4); // 50%
        let saved = std::fs::read_to_string(&style_path).unwrap();
        assert!(saved.contains("advisor = 0"), "{saved}");
        assert!(saved.contains("console = series-x"), "{saved}");
        assert!(saved.contains("see = 50"), "{saved}");
    }
}

