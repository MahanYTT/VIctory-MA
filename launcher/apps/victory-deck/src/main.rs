//! VIctory-MA Deck — Pure Rust custom frameless launcher (Windows-first + Linux).
//!
//! - Native Windows 11 DWM rounded corners & bezel (`dwm_rounded` eliminates double borders).
//! - Unified single-path MA Music hanging top-right notch (`— □ ×`, zero corner seams).
//! - Full 60/120fps refresh-locked animation engine for buttons, rolling FPS counters,
//!   VRAM bar, sliding preset pill, tab transitions, download wave, and theme cross-fades.
//! - Zero AI features, zero AI headers, zero small useless green-dot pills.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod anim;
mod halftone;
mod smooth_scroll;
mod theme;
mod views;

use anim::{AnimState, ease_out_cubic};
use deck_config::{DeckPaths, load_config, save_config};
use deck_core::palette::Palette;
use deck_core::settings::{
    ENGINE_OVERRIDES, KEYBIND_GROUPS, SettingKind, SettingsSection, SettingsSubview, VODKA_SETTINGS,
};
use deck_core::{
    ConsoleProfile, DeckConfig, DeckTab, GAME_EXE_NAME, QualityPreset, ReleaseInfo, ThemeKind,
    Upscaler, UpscalerMode,
};
use deck_fps::{FitStatus, estimate};
use deck_hw::HardwareSpecs;
use deck_rpc::{RpcConfig, RpcService, RpcSnapshot, unix_now};
use deck_updater::{DownloadProgress, download_and_install, fetch_releases};
use halftone::{BrandMark, NotchBackdrop};
use iced::mouse;
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, stack, text};
use iced::window::{self, Direction};
use iced::{Alignment, Element, Length, Padding, Size, Subscription, Task, Theme};
use std::path::PathBuf;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const ICON_64_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");
const LOGO_SVG: &str = include_str!("../assets/logo.svg");
use theme::{
    BODY_BOLD_FONT_BYTES, BODY_FONT_BYTES, BODY_MED_FONT_BYTES, BODY_SEMI_FONT_BYTES, FONT_MONO,
    FONT_PIXEL, MONO_BOLD_FONT_BYTES, MONO_FONT_BYTES, MONO_MED_FONT_BYTES, PIXEL_FONT_BYTES,
    btn_tab_anim, btn_wc_anim, c3, dock_style, window_shell,
};

fn main() -> iced::Result {
    iced::application(App::boot, App::update, App::view)
        .title("VIctory-MA")
        .theme(App::theme)
        .style(App::app_style)
        .subscription(App::subscription)
        .font(PIXEL_FONT_BYTES)
        .font(BODY_FONT_BYTES)
        .font(BODY_MED_FONT_BYTES)
        .font(BODY_SEMI_FONT_BYTES)
        .font(BODY_BOLD_FONT_BYTES)
        .font(MONO_FONT_BYTES)
        .font(MONO_MED_FONT_BYTES)
        .font(MONO_BOLD_FONT_BYTES)
        .window(window::Settings {
            size: Size::new(1120.0, 700.0),
            min_size: Some(Size::new(860.0, 580.0)),
            icon: window::icon::from_rgba(ICON_64_RGBA.to_vec(), 64, 64).ok(),
            decorations: false,
            transparent: cfg!(target_os = "linux"),
            resizable: true,
            ..Default::default()
        })
        .centered()
        .run()
}

pub struct App {
    pub paths: DeckPaths,
    pub cfg: DeckConfig,
    pub hw: HardwareSpecs,
    pub tab: DeckTab,
    pub window_id: Option<window::Id>,
    pub maximized: bool,
    pub dwm_rounded: bool,
    pub anim: AnimState,
    last_frame: Instant,

    // Releases & download state
    pub releases: Vec<ReleaseInfo>,
    pub available_update: Option<ReleaseInfo>,
    pub installed_tag: Option<String>,
    pub downloading: bool,
    pub dl_progress: f32,
    pub dl_bytes: u64,
    pub dl_total: u64,
    pub dl_bps: f64,
    pub dl_message: Option<String>,
    cancel_flag: Arc<AtomicBool>,

    // Settings state
    pub settings_section: SettingsSection,
    pub settings_subview: SettingsSubview,
    pub look_keys_open: bool,
    pub settings_changed_only: bool,
    pub settings_search: String,
    pub hovered_setting: Option<&'static str>,
    pub preset_undo: Option<PresetBackup>,

    // Transient bottom message (only shown on real error/action confirmation)
    pub status_toast: Option<String>,

    // Multi-app Rich Presence + live child process tracking
    pub rpc: RpcService,
    rpc_session_start: u64,
    last_rpc_push: Instant,
    game_child: Option<Child>,
    game_started_unix: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PresetBackup {
    pub preset: QualityPreset,
    pub console: ConsoleProfile,
    pub upscaler_mode: UpscalerMode,
    pub frame_gen_mult: u8,
    pub output_width: u32,
    pub output_height: u32,
    pub draw_scale_pct: u8,
    pub crowd_density_pct: u8,
    pub traffic_density_pct: u8,
    pub texture_detail_drop: u8,
}

impl PresetBackup {
    fn from_cfg(c: &DeckConfig) -> Self {
        Self {
            preset: c.preset,
            console: c.console,
            upscaler_mode: c.upscaler_mode,
            frame_gen_mult: c.frame_gen_mult,
            output_width: c.output_width,
            output_height: c.output_height,
            draw_scale_pct: c.draw_scale_pct,
            crowd_density_pct: c.crowd_density_pct,
            traffic_density_pct: c.traffic_density_pct,
            texture_detail_drop: c.texture_detail_drop,
        }
    }

    fn apply(self, c: &mut DeckConfig) {
        c.preset = self.preset;
        c.console = self.console;
        c.upscaler_mode = self.upscaler_mode;
        c.frame_gen_mult = self.frame_gen_mult;
        c.output_width = self.output_width;
        c.output_height = self.output_height;
        c.draw_scale_pct = self.draw_scale_pct;
        c.crowd_density_pct = self.crowd_density_pct;
        c.traffic_density_pct = self.traffic_density_pct;
        c.texture_detail_drop = self.texture_detail_drop;
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    WindowOpened(Option<window::Id>),
    DwmStyled(bool),
    WindowEvent(window::Id, window::Event),
    DragWindow,
    ToggleMaximize,
    MinimizeWindow,
    CloseWindow,
    ResizeWindow(Direction),
    Frame(Instant),
    Hover(&'static str, bool),
    Press(&'static str, bool),

    SwitchTab(DeckTab),
    SelectPreset(QualityPreset),
    SetConsole(ConsoleProfile),
    SetFrameGen(u8),
    SetUpscaler(Upscaler),
    SetResolution(u32, u32),
    SetCrowd(u8),
    SetLightbar([u8; 3]),
    ToggleRainFix,
    SetTheme(ThemeKind),

    SetSettingsSection(SettingsSection),
    SetSettingsSubview(SettingsSubview),
    ToggleLookKeys,
    ToggleChangedOnly,
    SetKeybind(String, String),
    ResetKeybinds,
    ResetExperimental,
    SettingsSearchChanged(String),
    FocusSetting(Option<&'static str>),
    SetExtraIni(String, String),
    ResetSetting(&'static str),
    ResetSettingsSection(SettingsSection),
    UndoPreset,
    PickSettingPath(&'static str, bool),
    SettingPathPicked(&'static str, Option<PathBuf>),

    PickGameFolder,
    GameFolderPicked(Option<PathBuf>),
    FixNvidiaHeap,
    PlayClicked,

    RefreshReleases,
    ReleasesLoaded(Result<Vec<ReleaseInfo>, String>),
    StartDownload(ReleaseInfo),
    CancelDownload,
    DownloadTick(DownloadProgress),
    DownloadFinished(Result<(String, PathBuf), String>),
}

impl App {
    fn boot() -> (Self, Task<Message>) {
        let paths = DeckPaths::resolve();
        let _ = paths.ensure_dirs();
        let cfg = load_config(&paths);
        let hw = HardwareSpecs::detect();
        let auto_check = cfg.auto_check_updates;
        let initial_pal = Palette::for_theme(cfg.theme);
        let rpc_cfg = rpc_config_from(&cfg);
        let rpc = RpcService::start(rpc_cfg, paths.rpc_status_path.clone(), LOGO_SVG);

        let start_tab = match std::env::var("VICTORY_DECK_START_TAB")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "speed" | "fps" => DeckTab::Speed,
            "downloads" => DeckTab::Downloads,
            "settings" => DeckTab::Settings,
            _ => DeckTab::Play,
        };
        let start_section = match std::env::var("VICTORY_DECK_START_SECTION")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "display" => SettingsSection::Display,
            "controls" => SettingsSection::Controls,
            "game" => SettingsSection::Game,
            "launcher" => SettingsSection::Launcher,
            "advanced" => SettingsSection::Advanced,
            _ => SettingsSection::Graphics,
        };
        let start_subview = match std::env::var("VICTORY_DECK_START_SUBVIEW")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "keybinds" => SettingsSubview::Keybinds,
            "experimental" => SettingsSubview::Experimental,
            "version" => SettingsSubview::Version,
            _ => SettingsSubview::None,
        };

        let mut app = Self {
            paths,
            cfg,
            hw,
            tab: start_tab,
            window_id: None,
            maximized: false,
            dwm_rounded: false,
            anim: AnimState::new(initial_pal),
            last_frame: Instant::now(),
            releases: Vec::new(),
            available_update: None,
            installed_tag: None,
            downloading: false,
            dl_progress: 0.0,
            dl_bytes: 0,
            dl_total: 0,
            dl_bps: 0.0,
            dl_message: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            settings_section: start_section,
            settings_subview: start_subview,
            look_keys_open: false,
            settings_changed_only: false,
            settings_search: String::new(),
            hovered_setting: None,
            preset_undo: None,
            status_toast: None,
            rpc,
            rpc_session_start: unix_now(),
            last_rpc_push: Instant::now(),
            game_child: None,
            game_started_unix: None,
        };
        app.push_rpc();

        let get_win = window::oldest().map(Message::WindowOpened);
        let check_rel = if auto_check {
            Task::perform(
                async { fetch_releases().await.map_err(|e| e.to_string()) },
                Message::ReleasesLoaded,
            )
        } else {
            Task::none()
        };

        (app, Task::batch([get_win, check_rel]))
    }

    pub fn installed_exe(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.cfg.victory_exe
            && p.is_file()
        {
            return Some(p.clone());
        }
        if self.paths.default_victory_exe.is_file() {
            return Some(self.paths.default_victory_exe.clone());
        }
        if let Some(ref dir) = self.cfg.game_dir {
            let beside = dir.join("victory.exe");
            if beside.is_file() {
                return Some(beside);
            }
        }
        None
    }

    pub fn latest_release(&self) -> Option<&ReleaseInfo> {
        self.releases.first()
    }

    fn persist(&mut self) {
        if let Err(err) = save_config(&self.paths, &self.cfg) {
            self.status_toast = Some(format!("Save failed: {err}"));
        }
        self.push_rpc();
    }

    fn push_rpc(&mut self) {
        let est = estimate(&self.hw, &self.cfg);
        let playing = self.game_child.is_some();
        let tab_name = match self.tab {
            DeckTab::Play => "PLAY",
            DeckTab::Speed => "FPS LAB",
            DeckTab::Downloads => "DOWNLOADS",
            DeckTab::Settings => "SETTINGS",
        };
        let dl_pct = if self.downloading {
            Some((self.dl_progress * 100.0).round() as u8)
        } else {
            None
        };
        let (details, state, started_unix) = if playing {
            let fg_txt = if self.cfg.frame_gen_mult > 1 {
                format!(" · {}× FG", self.cfg.frame_gen_mult)
            } else {
                String::new()
            };
            (
                "Playing VIctory-MA".to_string(),
                format!(
                    "{} · {} · {}{fg_txt}",
                    self.cfg.console.label(),
                    self.cfg.resolution_label(),
                    self.cfg.upscaler.label()
                ),
                self.game_started_unix.unwrap_or(self.rpc_session_start),
            )
        } else if let Some(pct) = dl_pct {
            (
                "VIctory-MA Deck".to_string(),
                format!("Downloading update ({pct}%)"),
                self.rpc_session_start,
            )
        } else {
            (
                "VIctory-MA Deck".to_string(),
                format!(
                    "{} · {} · Est. {}-{} FPS",
                    self.cfg.console.label(),
                    self.cfg.resolution_label(),
                    est.shown_low,
                    est.shown_high
                ),
                self.rpc_session_start,
            )
        };

        self.rpc.publish(RpcSnapshot {
            app: "VIctory-MA Deck".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            state,
            details,
            playing,
            tab: tab_name.into(),
            preset: self.cfg.preset.label().into(),
            console: self.cfg.console.label().into(),
            resolution: self.cfg.resolution_label(),
            upscaler: self.cfg.upscaler.label().into(),
            frame_gen: self.cfg.frame_gen_mult.max(1),
            gpu: self.hw.gpu_name.clone(),
            fps_low: est.shown_low,
            fps_high: est.shown_high,
            vram_used_mb: est.vram_used_mb,
            vram_budget_mb: est.vram_budget_mb,
            download_pct: dl_pct,
            started_unix,
            updated_unix: unix_now(),
            discord_connected: false,
            discord_status: String::new(),
        });
        self.last_rpc_push = Instant::now();
    }

    fn apply_win_style(&self) -> Task<Message> {
        let Some(id) = self.window_id else {
            return Task::none();
        };
        let maximized = self.maximized;
        window::run(id, move |win| {
            if let Ok(handle) = win.window_handle() {
                deck_platform::style_frameless_window(handle, maximized)
            } else {
                false
            }
        })
        .map(Message::DwmStyled)
    }

    fn theme(&self) -> Theme {
        if Palette::for_theme(self.cfg.theme).is_dark {
            Theme::Dark
        } else {
            Theme::Light
        }
    }

    fn app_style(&self, _theme: &Theme) -> iced::theme::Style {
        let p = self.anim.palette;
        iced::theme::Style {
            background_color: if cfg!(target_os = "linux") {
                iced::Color::TRANSPARENT
            } else {
                c3(p.bg_canvas)
            },
            text_color: c3(p.ink_1),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let frames = window::frames().map(Message::Frame);
        let events = window::events().map(|(id, ev)| Message::WindowEvent(id, ev));
        Subscription::batch([frames, events])
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::WindowOpened(id) => {
                self.window_id = id;
                return self.apply_win_style();
            }
            Message::DwmStyled(ok) => {
                self.dwm_rounded = ok;
            }
            Message::WindowEvent(_, ev) => match ev {
                window::Event::Resized(size) => {
                    if self.cfg.remember_window && !self.maximized {
                        self.cfg.window.width = size.width;
                        self.cfg.window.height = size.height;
                    }
                }
                // MA Music stale-hover fix: drop stuck hover/press states on blur/minimize.
                window::Event::Unfocused => self.anim.clear_pointer(),
                _ => {}
            },
            Message::DragWindow => {
                if let Some(id) = self.window_id {
                    return window::drag(id);
                }
            }
            Message::ToggleMaximize => {
                if let Some(id) = self.window_id {
                    self.maximized = !self.maximized;
                    self.anim.clear_pointer();
                    return Task::batch([window::toggle_maximize(id), self.apply_win_style()]);
                }
            }
            Message::MinimizeWindow => {
                if let Some(id) = self.window_id
                    && !self.hw.is_hyprland
                {
                    self.anim.clear_pointer();
                    return window::minimize(id, true);
                }
            }
            Message::CloseWindow => {
                self.persist();
                if let Some(id) = self.window_id {
                    return window::close(id);
                }
            }
            Message::ResizeWindow(dir) => {
                if let Some(id) = self.window_id
                    && !self.maximized
                {
                    return window::drag_resize(id, dir);
                }
            }
            Message::Frame(now) => {
                let dt = now.saturating_duration_since(self.last_frame).as_secs_f32();
                self.last_frame = now;

                let est = estimate(&self.hw, &self.cfg);
                let mut s_cfg = self.cfg.clone();
                s_cfg.console = ConsoleProfile::SeriesS;
                let mut x_cfg = self.cfg.clone();
                x_cfg.console = ConsoleProfile::SeriesX;
                let s_hi = estimate(&self.hw, &s_cfg).shown_high;
                let x_hi = estimate(&self.hw, &x_cfg).shown_high;

                let preset_pos = match self.cfg.preset {
                    QualityPreset::Fast => 0.0,
                    QualityPreset::Good => 1.0,
                    QualityPreset::Pretty => 2.0,
                    QualityPreset::Max => 3.0,
                    QualityPreset::Custom => self.anim.preset_pos,
                };

                let settings_tab_pos = SettingsSection::ALL
                    .iter()
                    .position(|s| *s == self.settings_section)
                    .unwrap_or(0) as f32;

                self.anim.step(
                    dt,
                    Palette::for_theme(self.cfg.theme),
                    est.base_low,
                    est.base_high,
                    est.shown_low,
                    est.shown_high,
                    est.vram_ratio(),
                    est.fit == FitStatus::Overflow,
                    s_hi,
                    x_hi,
                    self.dl_progress,
                    preset_pos,
                    settings_tab_pos,
                    false,
                );

                // Animate all toggle switches cleanly at display refresh rate.
                for spec in VODKA_SETTINGS {
                    if spec.kind == SettingKind::Toggle {
                        let cur = effective_setting_value(&self.cfg, spec.key, spec.default_val);
                        let is_on = cur.eq_ignore_ascii_case("on") || cur.eq_ignore_ascii_case("true");
                        self.anim.step_toggle(spec.key, is_on, dt);
                    }
                }

                // Poll spawned victory.exe so RPC switches back cleanly when game exits.
                let mut child_exited = false;
                if let Some(ref mut child) = self.game_child
                    && matches!(child.try_wait(), Ok(Some(_)) | Err(_))
                {
                    child_exited = true;
                }
                if child_exited {
                    self.game_child = None;
                    self.game_started_unix = None;
                    self.push_rpc();
                } else if self.last_rpc_push.elapsed().as_secs() >= 4 {
                    self.push_rpc();
                }
            }
            Message::Hover(id, active) => self.anim.set_hover(id, active),
            Message::Press(id, active) => self.anim.set_press(id, active),

            Message::SwitchTab(t) => {
                if self.tab != t {
                    self.tab = t;
                    self.anim.trigger_tab_enter();
                    self.push_rpc();
                }
                self.status_toast = None;
            }
            Message::SelectPreset(preset) => {
                if self.cfg.preset != preset {
                    self.preset_undo = Some(PresetBackup::from_cfg(&self.cfg));
                }
                self.cfg.apply_preset(preset);
                self.persist();
            }
            Message::UndoPreset => {
                if let Some(prev) = self.preset_undo.take() {
                    prev.apply(&mut self.cfg);
                    self.persist();
                }
            }
            Message::SetConsole(c) => {
                self.cfg.console = c;
                self.cfg.preset = QualityPreset::Custom;
                self.persist();
            }
            Message::SetFrameGen(m) => {
                self.cfg.frame_gen_mult = m;
                self.cfg.preset = QualityPreset::Custom;
                self.persist();
            }
            Message::SetUpscaler(u) => {
                self.cfg.upscaler = u;
                self.cfg.preset = QualityPreset::Custom;
                self.persist();
            }
            Message::SetResolution(w, h) => {
                self.cfg.output_width = w;
                self.cfg.output_height = h;
                self.cfg.preset = QualityPreset::Custom;
                self.persist();
            }
            Message::SetCrowd(pct) => {
                self.cfg.crowd_density_pct = pct;
                self.cfg.traffic_density_pct = pct;
                self.cfg.preset = QualityPreset::Custom;
                self.persist();
            }
            Message::SetLightbar(rgb) => {
                self.cfg.dualsense_color = rgb;
                self.persist();
            }
            Message::ToggleRainFix => {
                self.cfg.rain_fix = !self.cfg.rain_fix;
                self.persist();
            }
            Message::SetTheme(theme) => {
                self.cfg.theme = theme;
                self.persist();
            }
            Message::SetSettingsSection(s) => {
                self.settings_section = s;
                self.settings_subview = SettingsSubview::None;
                self.settings_changed_only = false;
                self.hovered_setting = None;
                self.settings_search.clear();
                self.anim.trigger_settings_enter();
            }
            Message::SetSettingsSubview(sub) => {
                if let Some(parent) = sub.parent() {
                    self.settings_section = parent;
                }
                self.settings_subview = sub;
                self.settings_changed_only = false;
                self.hovered_setting = None;
                self.anim.trigger_settings_enter();
            }
            Message::ToggleLookKeys => {
                self.look_keys_open = !self.look_keys_open;
            }
            Message::ToggleChangedOnly => {
                self.settings_changed_only = !self.settings_changed_only;
                self.settings_subview = SettingsSubview::None;
                self.anim.trigger_settings_enter();
            }
            Message::SetKeybind(action, bind) => {
                let t = bind.trim().to_string();
                if t.is_empty() {
                    self.cfg.keybinds.remove(&action);
                } else {
                    self.cfg.keybinds.insert(action, t);
                }
                self.persist();
            }
            Message::ResetKeybinds => {
                self.cfg.keybinds.clear();
                for grp in KEYBIND_GROUPS {
                    for act in grp.actions {
                        if !act.default_bind.is_empty() {
                            self.cfg
                                .keybinds
                                .insert(act.key.to_string(), act.default_bind.to_string());
                        }
                    }
                }
                self.status_toast = Some("Reset key bindings to defaults.".into());
                self.persist();
            }
            Message::ResetExperimental => {
                for ov in ENGINE_OVERRIDES {
                    self.cfg.extra_ini.remove(ov.key);
                }
                self.status_toast = Some("Cleared engine overrides.".into());
                self.persist();
            }
            Message::SettingsSearchChanged(q) => {
                if self.settings_search != q {
                    if !q.trim().is_empty() {
                        self.settings_subview = SettingsSubview::None;
                    }
                    self.settings_search = q;
                    self.anim.trigger_settings_enter();
                }
            }
            Message::FocusSetting(key) => {
                self.hovered_setting = key;
            }
            Message::SetExtraIni(k, v) => {
                let rpc_dirty = apply_setting_value(&mut self.cfg, &k, &v);
                if rpc_dirty {
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                }
                self.persist();
            }
            Message::ResetSetting(key) => {
                if let Some(spec) = VODKA_SETTINGS.iter().find(|s| s.key == key) {
                    let rpc_dirty = apply_setting_value(&mut self.cfg, key, spec.default_val);
                    self.cfg.extra_ini.remove(key);
                    if rpc_dirty {
                        self.rpc.reconfigure(rpc_config_from(&self.cfg));
                    }
                    self.persist();
                }
            }
            Message::ResetSettingsSection(sec) => {
                let mut rpc_dirty = false;
                for spec in VODKA_SETTINGS.iter().filter(|s| s.section == sec) {
                    rpc_dirty |= apply_setting_value(&mut self.cfg, spec.key, spec.default_val);
                    self.cfg.extra_ini.remove(spec.key);
                }
                if rpc_dirty {
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                }
                self.status_toast = Some(format!("Reset {} to defaults.", sec.pro_label()));
                self.persist();
            }
            Message::PickSettingPath(key, is_dir) => {
                return Task::perform(
                    async move {
                        let dialog = rfd::AsyncFileDialog::new().set_title(if is_dir {
                            "Select folder"
                        } else {
                            "Select file"
                        });
                        if is_dir {
                            dialog.pick_folder().await.map(|h| h.path().to_path_buf())
                        } else {
                            dialog.pick_file().await.map(|h| h.path().to_path_buf())
                        }
                    },
                    move |picked| Message::SettingPathPicked(key, picked),
                );
            }
            Message::SettingPathPicked(key, Some(path)) => {
                let val = path.to_string_lossy().into_owned();
                if key == "gameDir" && !path.join(GAME_EXE_NAME).is_file() {
                    self.status_toast = Some(format!("{GAME_EXE_NAME} was not found in that folder."));
                } else {
                    let _ = apply_setting_value(&mut self.cfg, key, &val);
                    self.status_toast = None;
                    self.persist();
                }
            }
            Message::SettingPathPicked(_, None) => {}
            Message::PickGameFolder => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Pick folder with game_scarlett_master.exe")
                            .pick_folder()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    Message::GameFolderPicked,
                );
            }
            Message::GameFolderPicked(Some(dir)) => {
                if dir.join(GAME_EXE_NAME).is_file() {
                    self.cfg.game_dir = Some(dir);
                    self.status_toast = None;
                    self.persist();
                } else {
                    self.status_toast = Some(format!("{GAME_EXE_NAME} was not found in that folder."));
                }
            }
            Message::GameFolderPicked(None) => {}
            Message::FixNvidiaHeap => {
                if let Some(exe) = self.installed_exe() {
                    if let Err(e) = deck_platform::run_nv_heap_fix(&exe) {
                        self.status_toast = Some(e.to_string());
                    } else {
                        self.status_toast = Some("Opened NVIDIA shader heap tool (2048 MB).".into());
                    }
                } else {
                    self.tab = DeckTab::Downloads;
                    self.anim.trigger_tab_enter();
                    self.status_toast = Some("Download victory.exe first.".into());
                }
            }
            Message::PlayClicked => {
                self.anim.set_press("play_cta", true);
                let Some(exe) = self.installed_exe() else {
                    self.tab = DeckTab::Downloads;
                    self.anim.trigger_tab_enter();
                    return Task::none();
                };
                if !self.cfg.has_valid_game_dir() {
                    self.tab = DeckTab::Downloads;
                    self.anim.trigger_tab_enter();
                    self.status_toast = Some("Pick your game folder first.".into());
                    return Task::none();
                }
                self.persist();
                match deck_platform::launch_victory(&exe, &self.cfg) {
                    Ok(child) => {
                        self.game_child = Some(child);
                        self.game_started_unix = Some(unix_now());
                        self.push_rpc();
                        self.status_toast = Some("Launched victory.exe.".into());
                        if self.cfg.auto_minimize
                            && let Some(id) = self.window_id
                        {
                            self.anim.clear_pointer();
                            return window::minimize(id, true);
                        }
                    }
                    Err(e) => self.status_toast = Some(e.to_string()),
                }
            }
            Message::RefreshReleases => {
                self.dl_message = Some("Checking GitHub...".into());
                return Task::perform(
                    async { fetch_releases().await.map_err(|e| e.to_string()) },
                    Message::ReleasesLoaded,
                );
            }
            Message::ReleasesLoaded(Ok(list)) => {
                self.available_update = list.first().and_then(|latest| {
                    if self.installed_tag.as_deref() != Some(latest.tag.as_str())
                        && self.installed_exe().is_some()
                    {
                        Some(latest.clone())
                    } else {
                        None
                    }
                });
                self.dl_message = Some(format!("Found {} releases on GitHub.", list.len()));
                self.releases = list;
            }
            Message::ReleasesLoaded(Err(err)) => {
                self.dl_message = Some(format!("GitHub check failed: {err}"));
            }
            Message::StartDownload(rel) => {
                if self.downloading {
                    return Task::none();
                }
                self.downloading = true;
                self.dl_progress = 0.0;
                self.dl_bytes = 0;
                self.dl_total = rel.asset_size;
                self.dl_message = Some(format!("Downloading {}...", rel.tag));
                self.cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel = Arc::clone(&self.cancel_flag);
                let dest = self.paths.default_victory_exe.clone();
                let tag = rel.tag.clone();

                let stream = iced::stream::channel(
                    32,
                    move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                        let res = download_and_install(&rel, &dest, cancel, |prog| {
                            let _ = out.try_send(Message::DownloadTick(prog));
                        })
                        .await;
                        let final_msg = match res {
                            Ok(p) => Message::DownloadFinished(Ok((tag, p))),
                            Err(e) => Message::DownloadFinished(Err(e.to_string())),
                        };
                        let _ = out.try_send(final_msg);
                    },
                );
                return Task::run(stream, |m| m);
            }
            Message::CancelDownload => {
                self.cancel_flag.store(true, Ordering::Relaxed);
                self.downloading = false;
                self.dl_message = Some("Paused.".into());
            }
            Message::DownloadTick(prog) => {
                self.dl_progress = prog.fraction();
                self.dl_bytes = prog.downloaded;
                self.dl_total = prog.total;
                self.dl_bps = prog.bytes_per_sec;
            }
            Message::DownloadFinished(Ok((tag, path))) => {
                self.downloading = false;
                self.dl_progress = 1.0;
                self.installed_tag = Some(tag.clone());
                self.cfg.victory_exe = Some(path);
                self.available_update = None;
                self.dl_message = Some(format!("Installed {tag}. Ready to play."));
                self.persist();
            }
            Message::DownloadFinished(Err(err)) => {
                self.downloading = false;
                self.dl_message = Some(err);
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let p = self.anim.palette;
        let pulse = 0.5 + 0.5 * (self.anim.phase * 1.4).sin();

        let drag_band = mouse_area(
            row![
                canvas(BrandMark { palette: p, pulse }).width(22).height(22),
                text("VIctory-MA")
                    .size(17)
                    .font(FONT_PIXEL)
                    .color(c3(p.ink_1)),
                Space::new().width(Length::Fill),
            ]
            .spacing(10)
            .padding(Padding::from([0, 18]))
            .height(40)
            .align_y(Alignment::Center),
        )
        .on_press(Message::DragWindow)
        .on_double_click(Message::ToggleMaximize);

        // Unified single-path MA Music notch: seamless concave fillet + buttons!
        let notch_buttons = row![
            Space::new().width(14),
            mouse_area(
                button(
                    text("—")
                        .size(11)
                        .font(FONT_MONO)
                        .align_x(iced::alignment::Horizontal::Center),
                )
                .width(28)
                .height(24)
                .style(btn_wc_anim(p, false, self.hw.is_hyprland, self.anim.hover("wc_min")))
                .on_press_maybe(if self.hw.is_hyprland {
                    None
                } else {
                    Some(Message::MinimizeWindow)
                }),
            )
            .on_enter(Message::Hover("wc_min", true))
            .on_exit(Message::Hover("wc_min", false)),
            mouse_area(
                button(
                    text(if self.maximized { "❐" } else { "□" })
                        .size(11)
                        .font(FONT_MONO)
                        .align_x(iced::alignment::Horizontal::Center),
                )
                .width(28)
                .height(24)
                .style(btn_wc_anim(p, false, false, self.anim.hover("wc_max")))
                .on_press(Message::ToggleMaximize),
            )
            .on_enter(Message::Hover("wc_max", true))
            .on_exit(Message::Hover("wc_max", false)),
            mouse_area(
                button(
                    text("×")
                        .size(13)
                        .font(FONT_MONO)
                        .align_x(iced::alignment::Horizontal::Center),
                )
                .width(28)
                .height(24)
                .style(btn_wc_anim(p, true, false, self.anim.hover("wc_close")))
                .on_press(Message::CloseWindow),
            )
            .on_enter(Message::Hover("wc_close", true))
            .on_exit(Message::Hover("wc_close", false)),
        ]
        .spacing(3)
        .padding(Padding {
            top: 0.0,
            right: 8.0,
            bottom: 2.0,
            left: 8.0,
        })
        .height(34)
        .align_y(Alignment::Center);

        let notch = stack![
            canvas(NotchBackdrop { palette: p }).width(122).height(34),
            notch_buttons,
        ];

        let topbar = row![drag_band, notch]
            .height(40)
            .align_y(Alignment::Start);

        let page: Element<'_, Message> = match self.tab {
            DeckTab::Play => views::play::view(self, p),
            DeckTab::Speed => views::speed::view(self, p),
            DeckTab::Downloads => views::downloads::view(self, p),
            DeckTab::Settings => views::settings::view(self, p),
        };

        // Subtle crisp slide-in transition when changing tabs / settings mode.
        let enter_offset = (1.0 - ease_out_cubic(self.anim.tab_enter)) * 12.0;
        let animated_page = container(page)
            .padding(Padding {
                top: 6.0 + enter_offset,
                right: 18.0,
                bottom: 0.0,
                left: 18.0,
            })
            .width(Length::Fill)
            .height(Length::Fill);

        let tabs = container(
            row![
                tab_btn(self, p, "tab_play", self.tab == DeckTab::Play, "PLAY", DeckTab::Play, false),
                tab_btn(self, p, "tab_speed", self.tab == DeckTab::Speed, "FPS LAB", DeckTab::Speed, false),
                tab_btn(
                    self,
                    p,
                    "tab_dl",
                    self.tab == DeckTab::Downloads,
                    "DOWNLOADS",
                    DeckTab::Downloads,
                    self.available_update.is_some(),
                ),
                tab_btn(self, p, "tab_set", self.tab == DeckTab::Settings, "SETTINGS", DeckTab::Settings, false),
            ]
            .spacing(5),
        )
        .padding(5)
        .style(move |_| dock_style(p));

        let right_footer: Element<'_, Message> = if let Some(ref toast) = self.status_toast {
            text(toast).size(11).font(FONT_MONO).color(c3(p.partner_soft)).into()
        } else if let Some(ref dir) = self.cfg.game_dir {
            text(dir.to_string_lossy().into_owned())
                .size(11)
                .font(FONT_MONO)
                .color(c3(p.ink_3))
                .into()
        } else {
            Space::new().into()
        };

        let dock = row![tabs, Space::new().width(Length::Fill), right_footer]
            .padding(Padding {
                top: 10.0,
                right: 18.0,
                bottom: 14.0,
                left: 18.0,
            })
            .align_y(Alignment::Center);

        let inner = column![topbar, animated_page, dock]
            .width(Length::Fill)
            .height(Length::Fill);

        let shell = container(inner)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| window_shell(p, self.maximized, self.dwm_rounded));

        // Complete 8-direction invisible resize hit borders (4 edges + all 4 corners).
        let nw = mouse_area(Space::new().width(10).height(10))
            .interaction(mouse::Interaction::ResizingDiagonallyDown)
            .on_press(Message::ResizeWindow(Direction::NorthWest));
        let n = mouse_area(Space::new().width(Length::Fill).height(5))
            .interaction(mouse::Interaction::ResizingVertically)
            .on_press(Message::ResizeWindow(Direction::North));
        let ne = mouse_area(Space::new().width(10).height(10))
            .interaction(mouse::Interaction::ResizingDiagonallyUp)
            .on_press(Message::ResizeWindow(Direction::NorthEast));
        let w = mouse_area(Space::new().width(5).height(Length::Fill))
            .interaction(mouse::Interaction::ResizingHorizontally)
            .on_press(Message::ResizeWindow(Direction::West));
        let e = mouse_area(Space::new().width(5).height(Length::Fill))
            .interaction(mouse::Interaction::ResizingHorizontally)
            .on_press(Message::ResizeWindow(Direction::East));
        let sw = mouse_area(Space::new().width(10).height(10))
            .interaction(mouse::Interaction::ResizingDiagonallyUp)
            .on_press(Message::ResizeWindow(Direction::SouthWest));
        let s = mouse_area(Space::new().width(Length::Fill).height(5))
            .interaction(mouse::Interaction::ResizingVertically)
            .on_press(Message::ResizeWindow(Direction::South));
        let se = mouse_area(Space::new().width(12).height(12))
            .interaction(mouse::Interaction::ResizingDiagonallyDown)
            .on_press(Message::ResizeWindow(Direction::SouthEast));

        let resize_overlay = column![
            row![nw, n, ne].align_y(Alignment::Start),
            row![w, Space::new().width(Length::Fill).height(Length::Fill), e].height(Length::Fill),
            row![sw, s, se].align_y(Alignment::End),
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        stack![shell, resize_overlay].into()
    }
}

pub fn effective_setting_value(cfg: &DeckConfig, key: &str, default_val: &str) -> String {
    match key {
        "preset" => match cfg.preset {
            QualityPreset::Fast => "max-fps",
            QualityPreset::Good => "performance",
            QualityPreset::Pretty => "balanced",
            QualityPreset::Max => "quality",
            QualityPreset::Custom => "custom",
        }
        .to_string(),
        "console" => cfg.console.cli_value().to_string(),
        "upscaler" => cfg.upscaler.ini_value().to_string(),
        "upscaler_mode" => cfg.upscaler_mode.ini_value().to_string(),
        "frame_generation" => {
            if cfg.frame_gen_mult <= 1 {
                "off".to_string()
            } else {
                format!("{}x", cfg.frame_gen_mult)
            }
        }
        "resolution" => format!("{}x{}", cfg.output_width, cfg.output_height),
        "draw_scale" => format!("{}%", cfg.draw_scale_pct),
        "crowd_density" => format!("{}%", cfg.crowd_density_pct),
        "traffic_density" => format!("{}%", cfg.traffic_density_pct),
        "texture_detail" => cfg.texture_detail_drop.to_string(),
        "dsLightbar" => format!(
            "#{:02x}{:02x}{:02x}",
            cfg.dualsense_color[0], cfg.dualsense_color[1], cfg.dualsense_color[2]
        ),
        "rainFix" => on_off(cfg.rain_fix).to_string(),
        "weatherFix" => on_off(cfg.weather_fix).to_string(),
        "skipIntro" => on_off(cfg.skip_intro).to_string(),
        "theme" => match cfg.theme {
            ThemeKind::DotMatrixDark => "dark",
            ThemeKind::MaLightMist => "light",
            ThemeKind::PhosphorAmber => "amber",
        }
        .to_string(),
        "uiScale" => format!("{}%", cfg.ui_scale_pct),
        "language" => cfg.language.clone(),
        "autoMinimize" => on_off(cfg.auto_minimize).to_string(),
        "autoRuntimes" => on_off(cfg.auto_runtimes).to_string(),
        "rememberWindowState" => on_off(cfg.remember_window).to_string(),
        "rpcDiscord" => on_off(cfg.rpc_discord_enabled).to_string(),
        "rpcDiscordAppId" => cfg.rpc_discord_app_id.clone(),
        "rpcLocalApi" => on_off(cfg.rpc_local_enabled).to_string(),
        "rpcShowGpu" => on_off(cfg.rpc_show_gpu).to_string(),
        "rpcShowButtons" => on_off(cfg.rpc_show_buttons).to_string(),
        "gameDir" => path_str(&cfg.game_dir),
        "victoryExe" => path_str(&cfg.victory_exe),
        "dataDir" => path_str(&cfg.data_dir),
        "cacheDir" => path_str(&cfg.cache_dir),
        "bindings" => path_str(&cfg.bindings_path),
        "mfgUnlocker" => path_str(&cfg.mfg_unlocker_path),
        "shaderReplace" => path_str(&cfg.shader_replace_dir),
        _ => cfg
            .extra_ini
            .get(key)
            .cloned()
            .unwrap_or_else(|| default_val.to_string()),
    }
}

fn on_off(v: bool) -> &'static str {
    if v { "on" } else { "off" }
}

fn path_str(p: &Option<PathBuf>) -> String {
    p.as_ref()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn opt_path(v: &str) -> Option<PathBuf> {
    let t = v.trim();
    if t.is_empty() {
        None
    } else {
        Some(PathBuf::from(t))
    }
}

fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Applies any Vodka setting key to both strongly typed `DeckConfig` fields and
/// `extra_ini`. Returns `true` if RPC needs live reconfiguration.
pub fn apply_setting_value(cfg: &mut DeckConfig, key: &str, value: &str) -> bool {
    let is_on = value.eq_ignore_ascii_case("on") || value.eq_ignore_ascii_case("true");
    let mut rpc_dirty = false;
    let mut custom_gfx = false;

    match key {
        "preset" => match value.to_ascii_lowercase().as_str() {
            "fast" | "max-fps" => cfg.apply_preset(QualityPreset::Fast),
            "good" | "performance" => cfg.apply_preset(QualityPreset::Good),
            "pretty" | "balanced" => cfg.apply_preset(QualityPreset::Pretty),
            "max" | "quality" => cfg.apply_preset(QualityPreset::Max),
            _ => cfg.preset = QualityPreset::Custom,
        },
        "console" => {
            cfg.console = match value.to_ascii_lowercase().as_str() {
                "series-x" => ConsoleProfile::SeriesX,
                "ps5-pro" => ConsoleProfile::Ps5Pro,
                _ => ConsoleProfile::SeriesS,
            };
            custom_gfx = true;
        }
        "upscaler" => {
            cfg.upscaler = match value.to_ascii_lowercase().as_str() {
                "fsr" => Upscaler::Fsr,
                "xess" => Upscaler::Xess,
                "nis" => Upscaler::Nis,
                "off" => Upscaler::Off,
                _ => Upscaler::Dlss,
            };
            custom_gfx = true;
        }
        "upscaler_mode" => {
            cfg.upscaler_mode = match value.to_ascii_lowercase().as_str() {
                "ultra performance" => UpscalerMode::UltraPerformance,
                "performance" => UpscalerMode::Performance,
                "quality" => UpscalerMode::Quality,
                "ultra quality" => UpscalerMode::UltraQuality,
                "native" => UpscalerMode::Native,
                _ => UpscalerMode::Balanced,
            };
            custom_gfx = true;
        }
        "frame_generation" => {
            cfg.frame_gen_mult = match value.to_ascii_lowercase().as_str() {
                "off" | "1x" => 1,
                "2x" => 2,
                "3x" => 3,
                "4x" => 4,
                "6x" => 6,
                _ => 2,
            };
            custom_gfx = true;
        }
        "resolution" => {
            if let Some((w, h)) = value.split_once('x')
                && let (Ok(wi), Ok(hi)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>())
            {
                cfg.output_width = wi;
                cfg.output_height = hi;
                custom_gfx = true;
            }
        }
        "draw_scale" => {
            if let Ok(pct) = value.trim().trim_end_matches('%').parse::<u8>() {
                cfg.draw_scale_pct = pct.clamp(50, 100);
                custom_gfx = true;
            }
        }
        "crowd_density" => {
            if let Ok(pct) = value.trim().trim_end_matches('%').parse::<u8>() {
                cfg.crowd_density_pct = pct.clamp(25, 100);
                custom_gfx = true;
            }
        }
        "traffic_density" => {
            if let Ok(pct) = value.trim().trim_end_matches('%').parse::<u8>() {
                cfg.traffic_density_pct = pct.clamp(25, 100);
                custom_gfx = true;
            }
        }
        "texture_detail" => {
            if let Ok(drop) = value.trim().parse::<u8>() {
                cfg.texture_detail_drop = drop.min(2);
                custom_gfx = true;
            }
        }
        "dsLightbar" => {
            if let Some(rgb) = parse_hex_rgb(value) {
                cfg.dualsense_color = rgb;
            }
        }
        "rainFix" => cfg.rain_fix = is_on,
        "weatherFix" => cfg.weather_fix = is_on,
        "skipIntro" => cfg.skip_intro = is_on,
        "theme" => {
            cfg.theme = match value.to_ascii_lowercase().as_str() {
                "light" => ThemeKind::MaLightMist,
                "amber" => ThemeKind::PhosphorAmber,
                _ => ThemeKind::DotMatrixDark,
            };
        }
        "uiScale" => {
            if let Ok(pct) = value.trim().trim_end_matches('%').parse::<u16>() {
                cfg.ui_scale_pct = pct.clamp(80, 150);
            }
        }
        "language" => cfg.language = value.to_string(),
        "autoMinimize" => cfg.auto_minimize = is_on,
        "autoRuntimes" => cfg.auto_runtimes = is_on,
        "rememberWindowState" => cfg.remember_window = is_on,
        "rpcDiscord" => {
            cfg.rpc_discord_enabled = is_on;
            rpc_dirty = true;
        }
        "rpcDiscordAppId" => {
            cfg.rpc_discord_app_id = value.trim().to_string();
            rpc_dirty = true;
        }
        "rpcLocalApi" => {
            cfg.rpc_local_enabled = is_on;
            rpc_dirty = true;
        }
        "rpcShowGpu" => {
            cfg.rpc_show_gpu = is_on;
            rpc_dirty = true;
        }
        "rpcShowButtons" => {
            cfg.rpc_show_buttons = is_on;
            rpc_dirty = true;
        }
        "gameDir" => cfg.game_dir = opt_path(value),
        "victoryExe" => cfg.victory_exe = opt_path(value),
        "dataDir" => cfg.data_dir = opt_path(value),
        "cacheDir" => cfg.cache_dir = opt_path(value),
        "bindings" => cfg.bindings_path = opt_path(value),
        "mfgUnlocker" => cfg.mfg_unlocker_path = opt_path(value),
        "shaderReplace" => cfg.shader_replace_dir = opt_path(value),
        _ => {}
    }

    if custom_gfx {
        cfg.preset = QualityPreset::Custom;
    }
    cfg.extra_ini.insert(key.to_string(), value.to_string());
    rpc_dirty
}

fn rpc_config_from(cfg: &DeckConfig) -> RpcConfig {
    RpcConfig {
        discord_enabled: cfg.rpc_discord_enabled,
        discord_app_id: cfg.rpc_discord_app_id.clone(),
        local_enabled: cfg.rpc_local_enabled,
        local_port: cfg.rpc_local_port,
        show_gpu: cfg.rpc_show_gpu,
        show_buttons: cfg.rpc_show_buttons,
        show_elapsed: true,
        large_image: "logo".into(),
    }
}

fn tab_btn<'a>(
    app: &'a App,
    p: Palette,
    id: &'static str,
    active: bool,
    label: &'a str,
    target: DeckTab,
    update_mark: bool,
) -> Element<'a, Message> {
    let text_el = if update_mark && !active {
        format!("{label} •")
    } else {
        label.to_string()
    };
    mouse_area(
        button(text(text_el).size(15).font(FONT_PIXEL))
            .padding([10, 18])
            .style(btn_tab_anim(p, active, app.anim.hover(id)))
            .on_press(Message::SwitchTab(target)),
    )
    .on_enter(Message::Hover(id, true))
    .on_exit(Message::Hover(id, false))
    .into()
}
