//! VIctory-MA — Pure Rust custom frameless launcher (Windows-first + Linux).
//!
//! - Native Windows 11 DWM rounded corners & bezel (`dwm_rounded` eliminates double borders).
//! - Unified single-path hanging top-right notch (`— □ ×`, zero corner seams).
//! - GPU-accelerated VSync animations via `wgpu` on focused `PLAY` & active transitions,
//!   dropping to `0 FPS` when unfocused, while the game is running, or settled on other tabs.
//! - Zero fake FPS/VRAM estimates, zero-picker single-exe experience, SHA-256 verified updates.

mod anim;
mod halftone;
mod smooth_scroll;
mod theme;
mod views;

use anim::AnimState;
use deck_config::saves::{self, ActiveSaves, BackupReason, ImportPreview, SaveBackup};
use deck_config::{
    DeckPaths, build_launch_env, load_config, load_config_for_embedded, resolve_title_dir,
    save_config,
};
use deck_core::palette::Palette;
use deck_core::settings::{
    ALL_SETTINGS, ENGINE_OVERRIDES, KEYBIND_GROUPS, SettingKind, SettingsSection, SettingsSubview,
};
use deck_core::{
    ConsoleProfile, DeckConfig, DeckTab, GAME_EXE_NAME, QualityPreset, ReleaseInfo, ThemeKind,
    Upscaler, UpscalerMode, snap_density, snap_draw_scale,
};
use deck_hw::{GpuVendor, HardwareSpecs};
use deck_rpc::{RpcConfig, RpcService, RpcSnapshot, unix_now};
use deck_updater::{
    DownloadProgress, cleanup_stale_update_files_report, download_and_install, fetch_releases,
    is_newer_release, take_updated_marker, write_updated_marker,
};
use halftone::{BrandMark, NotchBackdrop};
use iced::futures::SinkExt;
use iced::mouse;
use iced::widget::{Space, button, canvas, column, container, mouse_area, row, stack, text};
use iced::window::{self, Direction};
use iced::{Alignment, Element, Length, Padding, Size, Subscription, Task, Theme};
use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

thread_local! {
    static INSTANCE_GUARD: RefCell<Option<deck_platform::LauncherMutex>> = const { RefCell::new(None) };
}

const ICON_64_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");
const LOGO_SVG: &str = include_str!("../assets/logo.svg");
const MIN_WIN_W: f32 = 860.0;
const MIN_WIN_H: f32 = 580.0;
const MAX_WIN_W: f32 = 3840.0;
const MAX_WIN_H: f32 = 2160.0;

use theme::{
    BODY_BOLD_FONT_BYTES, BODY_MED_FONT_BYTES, BODY_SEMI_FONT_BYTES, FONT_BODY, FONT_MONO,
    FONT_PIXEL, MONO_BOLD_FONT_BYTES, MONO_MED_FONT_BYTES, PIXEL_FONT_BYTES,
    btn_tab_anim, btn_wc_anim, c3, dock_style, window_shell,
};

/// Host context supplied when the launcher is compiled directly into `victory.exe`.
#[derive(Debug, Clone, Default)]
pub struct LaunchHost {
    /// Build tag of the running `victory.exe` binary (`None` for standalone builds).
    pub embedded_build: Option<String>,
    /// Optional pre-queried NVIDIA shader heap value (`Some(None)` = 512 MiB driver default).
    pub nv_heap_mb: Option<Option<u32>>,
    /// Async probe run after the window opens (and after `FixNvidiaHeap`) so GUI startup never blocks.
    pub query_nv_heap: Option<fn() -> Option<Option<u32>>>,
}

static HOST_CTX: OnceLock<LaunchHost> = OnceLock::new();

pub fn run() -> iced::Result {
    run_with_host(LaunchHost::default())
}

pub fn run_with_host(host: LaunchHost) -> iced::Result {
    let Some(guard) = deck_platform::try_acquire_launcher_mutex() else {
        return Ok(());
    };
    INSTANCE_GUARD.with(|slot| *slot.borrow_mut() = Some(guard));
    struct ReleaseGuard;
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            INSTANCE_GUARD.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    let _release_on_exit = ReleaseGuard;

    let boot_paths = DeckPaths::resolve();
    let boot_cfg = if host.embedded_build.is_some() {
        load_config_for_embedded(&boot_paths)
    } else {
        load_config(&boot_paths)
    };
    let initial_size = if boot_cfg.remember_window {
        Size::new(
            boot_cfg.window.width.clamp(MIN_WIN_W, MAX_WIN_W),
            boot_cfg.window.height.clamp(MIN_WIN_H, MAX_WIN_H),
        )
    } else {
        Size::new(1120.0, 700.0)
    };

    let _ = HOST_CTX.set(host);
    iced::application(App::boot, App::update, App::view)
        .executor::<CompactTokio>()
        .title("VIctory-MA")
        .theme(App::theme)
        .scale_factor(App::scale_factor)
        .style(App::app_style)
        .subscription(App::subscription)
        .default_font(FONT_BODY)
        .font(PIXEL_FONT_BYTES)
        .font(BODY_MED_FONT_BYTES)
        .font(BODY_SEMI_FONT_BYTES)
        .font(BODY_BOLD_FONT_BYTES)
        .font(MONO_MED_FONT_BYTES)
        .font(MONO_BOLD_FONT_BYTES)
        .window(window::Settings {
            size: initial_size,
            min_size: Some(Size::new(MIN_WIN_W, MIN_WIN_H)),
            icon: window::icon::from_rgba(ICON_64_RGBA.to_vec(), 64, 64).ok(),
            decorations: false,
            transparent: cfg!(target_os = "linux"),
            resizable: true,
            exit_on_close_request: false,
            ..Default::default()
        })
        .centered()
        .run()
}

/// Single-worker Tokio runtime for the launcher UI so we avoid spawning one
/// idle worker thread per CPU core (16+ threads) just for occasional HTTP checks.
struct CompactTokio(tokio::runtime::Runtime);

impl iced::Executor for CompactTokio {
    fn new() -> Result<Self, std::io::Error> {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(4)
            .thread_name("victory-ui-rt")
            .enable_all()
            .build()
            .map(Self)
    }

    fn spawn(&self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        drop(self.0.spawn(future));
    }

    fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.0.enter();
        f()
    }

    fn block_on<T>(&self, future: impl std::future::Future<Output = T>) -> T {
        self.0.block_on(future)
    }
}

/// Real filesystem checks for runtimes used by `victory.exe` (never guessed).
#[derive(Debug, Clone, Default)]
pub struct RuntimeChecks {
    pub agility_ok: bool,
    pub dlss_ok: bool,
    pub fsr_ok: bool,
    pub xess_ok: bool,
}

impl RuntimeChecks {
    pub fn probe(paths: &DeckPaths, cfg: &DeckConfig) -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
        let agility_ok = exe_dir
            .as_ref()
            .is_some_and(|d| d.join("D3D12").join("D3D12Core.dll").is_file());
        let mut nv_dirs = vec![
            paths
                .victory_home
                .join("nvidia-sdk")
                .join("Streamline")
                .join("bin")
                .join("x64"),
            paths.victory_home.join("nvidia-sdk"),
        ];
        let mut fsr_dirs = vec![paths.victory_home.join("amd-fidelityfx")];
        let mut xess_dirs = vec![paths.victory_home.join("xess")];
        if let Some(ref gd) = cfg.game_dir {
            nv_dirs.push(gd.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
            nv_dirs.push(gd.join("nvidia-sdk"));
            fsr_dirs.push(gd.join("amd-fidelityfx"));
            xess_dirs.push(gd.join("xess"));
        }
        if let Some(ref ed) = exe_dir {
            nv_dirs.push(ed.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
            nv_dirs.push(ed.join("nvidia-sdk"));
            fsr_dirs.push(ed.join("amd-fidelityfx"));
            xess_dirs.push(ed.join("xess"));
        }
        let dlss_ok = nv_dirs
            .iter()
            .any(|d| d.join("sl.interposer.dll").is_file() || d.join("nvngx_dlss.dll").is_file());
        let fsr_ok = fsr_dirs
            .iter()
            .any(|d| d.join("amd_fidelityfx_loader_dx12.dll").is_file());
        let xess_ok = xess_dirs
            .iter()
            .any(|d| d.join("libxess.dll").is_file() || d.join("libxess_fg.dll").is_file());
        Self {
            agility_ok,
            dlss_ok,
            fsr_ok,
            xess_ok,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct StatusToast {
    pub text: String,
    pub kind: ToastKind,
    pub created: Instant,
}

pub struct App {
    pub paths: DeckPaths,
    pub cfg: DeckConfig,
    pub hw: HardwareSpecs,
    pub checks: RuntimeChecks,
    pub tab: DeckTab,
    pub window_id: Option<window::Id>,
    pub maximized: bool,
    pub dwm_rounded: bool,
    pub anim: AnimState,
    last_frame: Instant,
    is_focused: bool,

    // Cached toggle flags (recomputed only when cfg changes)
    cached_toggle_states: Vec<(&'static str, bool)>,

    // Releases & self-update state
    pub embedded_build: Option<String>,
    query_nv_heap: Option<fn() -> Option<Option<u32>>>,
    pub nv_fix_busy: bool,
    pub releases: Vec<ReleaseInfo>,
    pub available_update: Option<ReleaseInfo>,
    pub installed_tag: Option<String>,
    pub pending_restart_tag: Option<String>,
    pub pending_confirm_update: Option<ReleaseInfo>,
    pub downloading: bool,
    download_gen: u64,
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

    // Save backup & import state
    pub active_saves: ActiveSaves,
    pub save_backups: Vec<SaveBackup>,
    pub save_import_preview: Option<ImportPreview>,
    pub last_undo_backup_id: Option<String>,
    pub save_busy: bool,

    // Transient bottom status message (severity-colored, auto-clears non-errors).
    pub status_toast: Option<StatusToast>,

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
    PollGameChild,
    ClearToast,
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

    FixNvidiaHeap,
    NvHeapFixDone(Result<(), String>),
    NvHeapQueried { result: Option<Option<u32>>, after_fix: bool },
    PlayClicked,
    RestartApp,

    RefreshReleases,
    ReleasesLoaded(Result<Vec<ReleaseInfo>, String>),
    RequestUpdate(ReleaseInfo),
    ConfirmUpdate,
    CancelUpdate,
    StartDownload(ReleaseInfo),
    CancelDownload,
    DownloadTick(u64, DownloadProgress),
    DownloadFinished(u64, Result<(String, PathBuf), String>),

    RefreshSaves,
    SavesLoaded(ActiveSaves, Vec<SaveBackup>),
    BackupSavesNow,
    RestoreSaveBackup(String),
    DeleteSaveBackup(String),
    OpenSavesFolder(Option<String>),
    OpenConfigFolder,
    PickImportSaves(bool),
    ImportSourcePicked(Option<PathBuf>),
    ImportPreviewReady(Result<ImportPreview, String>),
    ConfirmImportSaves,
    CancelImportSaves,
    SaveActionDone { msg: Result<String, String>, undo_id: Option<String> },
}

impl App {
    fn boot() -> (Self, Task<Message>) {
        let host = HOST_CTX.get().cloned().unwrap_or_default();
        let paths = DeckPaths::resolve();
        let _ = paths.ensure_dirs();
        let mut cfg = if host.embedded_build.is_some() {
            load_config_for_embedded(&paths)
        } else {
            load_config(&paths)
        };
        if !cfg.has_valid_game_dir()
            && let Ok(me) = std::env::current_exe()
            && let Some(parent) = me.parent()
            && parent.join(GAME_EXE_NAME).is_file()
        {
            cfg.game_dir = Some(parent.to_path_buf());
        }
        let updated_toast = take_updated_marker(&paths.victory_home).map(|tag| StatusToast {
            text: format!("Updated to {tag}!"),
            kind: ToastKind::Success,
            created: Instant::now(),
        });
        let mut hw = HardwareSpecs::detect();
        if let Some(live_nv) = host.nv_heap_mb {
            hw.nvidia_shader_heap_mb = Some(live_nv.unwrap_or(512));
        }
        let installed_tag = host.embedded_build.clone();
        let auto_check = cfg.auto_check_updates;
        let initial_maximized = cfg.remember_window && cfg.window.maximized;
        let initial_pal = Palette::for_theme(cfg.theme);
        let rpc_cfg = rpc_config_from(&cfg);
        let rpc = RpcService::start(rpc_cfg, paths.rpc_status_path.clone(), LOGO_SVG);

        let start_tab = match std::env::var("VICTORY_DECK_START_TAB")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "saves" => DeckTab::Saves,
            "downloads" | "updates" => DeckTab::Downloads,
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

        let checks = RuntimeChecks::probe(&paths, &cfg);
        let initial_preset_pos = match cfg.preset {
            QualityPreset::Fast => 0.0,
            QualityPreset::Good => 1.0,
            QualityPreset::Pretty => 2.0,
            QualityPreset::Max => 3.0,
            QualityPreset::Custom => 0.0,
        };
        let cached_toggle_states = compute_toggle_states(&cfg);

        let mut app = Self {
            paths,
            cfg,
            hw,
            checks,
            tab: start_tab,
            window_id: None,
            maximized: initial_maximized,
            dwm_rounded: false,
            anim: AnimState::new(initial_pal, initial_preset_pos),
            last_frame: Instant::now(),
            is_focused: true,
            cached_toggle_states,
            embedded_build: host.embedded_build,
            query_nv_heap: host.query_nv_heap,
            nv_fix_busy: false,
            releases: Vec::new(),
            available_update: None,
            installed_tag,
            pending_restart_tag: None,
            pending_confirm_update: None,
            downloading: false,
            download_gen: 0,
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
            active_saves: ActiveSaves::default(),
            save_backups: Vec::new(),
            save_import_preview: None,
            last_undo_backup_id: None,
            save_busy: false,
            status_toast: updated_toast,
            rpc,
            rpc_session_start: unix_now(),
            last_rpc_push: Instant::now(),
            game_child: None,
            game_started_unix: None,
        };
        app.push_rpc();

        let get_win = window::oldest().map(Message::WindowOpened);
        let cleanup_target = app
            .installed_exe()
            .or_else(|| std::env::current_exe().ok());
        let cleanup_task = if let Some(exe) = cleanup_target {
            Task::perform(
                async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        for _attempt in 0..12 {
                            let (_removed, remaining) = cleanup_stale_update_files_report(&exe);
                            if remaining == 0 {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                    })
                    .await;
                },
                |()| Message::Hover("", false),
            )
        } else {
            Task::none()
        };
        let saves_title = resolve_title_dir(&app.paths, &app.cfg);
        let load_saves = Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    (saves::current_saves(&saves_title), saves::list_backups(&saves_title))
                })
                .await
                .unwrap_or_default()
            },
            |(cur, list)| Message::SavesLoaded(cur, list),
        );
        let check_rel = if auto_check {
            Task::perform(
                async { fetch_releases().await.map_err(|e| e.to_string()) },
                Message::ReleasesLoaded,
            )
        } else {
            Task::none()
        };

        (app, Task::batch([get_win, cleanup_task, load_saves, check_rel]))
    }

    pub fn is_game_running(&self) -> bool {
        self.game_child.is_some()
    }

    pub fn installed_exe(&self) -> Option<PathBuf> {
        if self.embedded_build.is_some() {
            return std::env::current_exe().ok().filter(|p| p.is_file());
        }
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

    fn recompute_caches(&mut self) {
        self.cached_toggle_states = compute_toggle_states(&self.cfg);
    }

    fn set_toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.status_toast = Some(StatusToast {
            text: text.into(),
            kind,
            created: Instant::now(),
        });
    }

    fn persist(&mut self) {
        self.recompute_caches();
        if let Err(err) = save_config(&self.paths, &self.cfg) {
            self.set_toast(format!("Save failed: {err}"), ToastKind::Error);
        }
        self.push_rpc();
    }

    fn push_rpc(&mut self) {
        let playing = self.game_child.is_some();
        let tab_name = match self.tab {
            DeckTab::Play => "PLAY",
            DeckTab::Saves => "SAVES",
            DeckTab::Downloads => "UPDATES",
            DeckTab::Settings => "SETTINGS",
        };
        let dl_pct = if self.downloading {
            Some((self.dl_progress * 100.0).round() as u8)
        } else {
            None
        };
        let fg = self.cfg.frame_gen_mult.clamp(1, 4);
        let fg_txt = if fg > 1 {
            format!(" · {fg}× FG")
        } else {
            String::new()
        };
        let (details, state, started_unix) = if playing {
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
                "VIctory-MA".to_string(),
                format!("Downloading update ({pct}%)"),
                self.rpc_session_start,
            )
        } else {
            (
                "VIctory-MA".to_string(),
                format!(
                    "{} · {} · {}{fg_txt}",
                    self.cfg.console.label(),
                    self.cfg.resolution_label(),
                    self.cfg.upscaler.label()
                ),
                self.rpc_session_start,
            )
        };

        let ver = self
            .embedded_build
            .clone()
            .or_else(|| self.installed_tag.clone())
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());

        self.rpc.publish(RpcSnapshot {
            app: "VIctory-MA".into(),
            version: ver,
            state,
            details,
            playing,
            tab: tab_name.into(),
            preset: self.cfg.preset.label().into(),
            console: self.cfg.console.label().into(),
            resolution: self.cfg.resolution_label(),
            upscaler: self.cfg.upscaler.label().into(),
            frame_gen: fg,
            gpu: self.hw.gpu_name.clone(),
            fps_low: 0,
            fps_high: 0,
            vram_used_mb: 0,
            vram_budget_mb: self.hw.vram_mb as i64,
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

    fn query_nv_heap_task(&self, after_fix: bool) -> Task<Message> {
        if self.hw.gpu_vendor != GpuVendor::Nvidia {
            return Task::none();
        }
        let Some(probe) = self.query_nv_heap else {
            return Task::none();
        };
        Task::perform(
            async move { tokio::task::spawn_blocking(probe).await.ok().flatten() },
            move |result| Message::NvHeapQueried { result, after_fix },
        )
    }

    fn scale_factor(&self) -> f32 {
        match self.cfg.ui_scale_pct {
            90 => 0.9,
            100 => 1.0,
            110 => 1.1,
            125 => 1.25,
            other => (other as f32 / 100.0).clamp(0.85, 1.5),
        }
    }

    fn theme(&self) -> Theme {
        if self.anim.palette.is_dark {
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

    fn preset_target_pos(&self) -> f32 {
        match self.cfg.preset {
            QualityPreset::Fast => 0.0,
            QualityPreset::Good => 1.0,
            QualityPreset::Pretty => 2.0,
            QualityPreset::Max => 3.0,
            QualityPreset::Custom => self.anim.preset_pos,
        }
    }

    fn is_animating(&self) -> bool {
        self.anim.is_settling(
            Palette::for_theme(self.cfg.theme),
            self.dl_progress,
            self.preset_target_pos(),
            &self.cached_toggle_states,
        )
    }

    fn poll_game_child(&mut self) -> Task<Message> {
        let mut child_exited = false;
        if let Some(ref mut child) = self.game_child
            && matches!(child.try_wait(), Ok(Some(_)) | Err(_))
        {
            child_exited = true;
        }
        if child_exited {
            self.game_child = None;
            self.game_started_unix = None;
            self.last_frame = Instant::now();
            self.checks = RuntimeChecks::probe(&self.paths, &self.cfg);
            self.push_rpc();
            if self.cfg.auto_minimize
                && let Some(id) = self.window_id
            {
                return window::minimize(id, false);
            }
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        let events = window::events().map(|(id, ev)| Message::WindowEvent(id, ev));
        let mut subs = vec![events];

        if self.is_focused && self.game_child.is_none() {
            // VSync-locked GPU frames on PLAY or during active animations (zero timer-swap hitch).
            if self.is_animating()
                || self.tab == DeckTab::Play
                || (self.tab == DeckTab::Downloads && self.downloading)
            {
                subs.push(window::frames().map(Message::Frame));
            }
        }

        if self.game_child.is_some() {
            subs.push(
                iced::time::every(std::time::Duration::from_secs(1))
                    .map(|_| Message::PollGameChild),
            );
        }

        if let Some(ref toast) = self.status_toast
            && toast.kind != ToastKind::Error
        {
            subs.push(
                iced::time::every(std::time::Duration::from_secs(2))
                    .map(|_| Message::ClearToast),
            );
        }

        Subscription::batch(subs)
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::WindowOpened(id) => {
                self.window_id = id;
                let mut tasks = vec![self.apply_win_style()];
                if self.maximized
                    && let Some(win_id) = id
                {
                    tasks.push(window::maximize(win_id, true));
                }
                if self.query_nv_heap.is_some() {
                    tasks.push(self.query_nv_heap_task(false));
                }
                return Task::batch(tasks);
            }
            Message::DwmStyled(ok) => {
                self.dwm_rounded = ok;
            }
            Message::WindowEvent(id, ev) => match ev {
                window::Event::Resized(size) => {
                    if self.cfg.remember_window && !self.maximized {
                        let w = size.width.clamp(MIN_WIN_W, MAX_WIN_W);
                        let h = size.height.clamp(MIN_WIN_H, MAX_WIN_H);
                        if (self.cfg.window.width - w).abs() >= 1.0
                            || (self.cfg.window.height - h).abs() >= 1.0
                        {
                            self.cfg.window.width = w;
                            self.cfg.window.height = h;
                            self.persist();
                        }
                    }
                }
                window::Event::CloseRequested => {
                    self.persist();
                    return window::close(id);
                }
                window::Event::Focused => {
                    self.is_focused = true;
                    self.last_frame = Instant::now();
                }
                window::Event::Unfocused => {
                    self.is_focused = false;
                    self.anim.clear_pointer();
                }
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
                    self.cfg.window.maximized = self.maximized;
                    self.anim.clear_pointer();
                    self.persist();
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

                let preset_pos = self.preset_target_pos();
                self.anim.step(
                    dt,
                    Palette::for_theme(self.cfg.theme),
                    self.dl_progress,
                    preset_pos,
                );

                for &(key, is_on) in &self.cached_toggle_states {
                    self.anim.step_toggle(key, is_on, dt);
                }

                if self.last_rpc_push.elapsed().as_secs() >= 4 && self.game_child.is_some() {
                    self.push_rpc();
                }
                return self.poll_game_child();
            }
            Message::PollGameChild => {
                return self.poll_game_child();
            }
            Message::ClearToast => {
                if let Some(ref toast) = self.status_toast
                    && toast.kind != ToastKind::Error
                    && toast.created.elapsed().as_secs() >= 5
                {
                    self.status_toast = None;
                }
            }
            Message::Hover(id, active) => {
                if !id.is_empty() {
                    if !self.is_animating() {
                        self.last_frame = Instant::now();
                    }
                    self.anim.set_hover(id, active);
                }
            }
            Message::Press(id, active) => {
                if !self.is_animating() {
                    self.last_frame = Instant::now();
                }
                self.anim.set_press(id, active);
            }

            Message::SwitchTab(t) => {
                if self.tab != t {
                    self.tab = t;
                    self.last_frame = Instant::now();
                    if t == DeckTab::Play {
                        self.checks = RuntimeChecks::probe(&self.paths, &self.cfg);
                    }
                    self.push_rpc();
                }
                if self.status_toast.as_ref().is_some_and(|s| s.kind != ToastKind::Error) {
                    self.status_toast = None;
                }
            }
            Message::SelectPreset(preset) => {
                let was_custom = self.cfg.preset == QualityPreset::Custom;
                if self.cfg.preset != preset {
                    self.preset_undo = Some(PresetBackup::from_cfg(&self.cfg));
                }
                self.cfg.apply_preset(preset);
                if was_custom {
                    let target = match preset {
                        QualityPreset::Fast => 0.0,
                        QualityPreset::Good => 1.0,
                        QualityPreset::Pretty => 2.0,
                        QualityPreset::Max => 3.0,
                        QualityPreset::Custom => 0.0,
                    };
                    self.anim.snap_preset(target);
                }
                self.last_frame = Instant::now();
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
                self.cfg.frame_gen_mult = m.clamp(1, 4);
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
                let snapped = snap_density(pct);
                self.cfg.crowd_density_pct = snapped;
                self.cfg.traffic_density_pct = snapped;
                self.cfg.preset = QualityPreset::Custom;
                self.persist();
            }
            Message::SetLightbar(rgb) => {
                self.cfg.dualsense_color = rgb;
                self.persist();
            }
            Message::ToggleRainFix => {
                self.cfg.rain_fix = !self.cfg.rain_fix;
                self.cfg
                    .extra_ini
                    .insert("rain_fix".into(), on_off(self.cfg.rain_fix).into());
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
            }
            Message::SetSettingsSubview(sub) => {
                if let Some(parent) = sub.parent() {
                    self.settings_section = parent;
                }
                self.settings_subview = sub;
                self.settings_changed_only = false;
                self.hovered_setting = None;
            }
            Message::ToggleLookKeys => {
                self.look_keys_open = !self.look_keys_open;
            }
            Message::ToggleChangedOnly => {
                self.settings_changed_only = !self.settings_changed_only;
                self.settings_subview = SettingsSubview::None;
            }
            Message::SetKeybind(action, bind) => {
                let t = bind.trim();
                if t.is_empty() {
                    self.cfg.keybinds.insert(action, "none".to_string());
                } else {
                    self.cfg.keybinds.insert(action, t.to_string());
                }
                self.persist();
            }
            Message::ResetKeybinds => {
                reset_keybinds_to_default(&mut self.cfg);
                self.set_toast("Reset key bindings to defaults.", ToastKind::Success);
                self.persist();
            }
            Message::ResetExperimental => {
                for ov in ENGINE_OVERRIDES {
                    self.cfg.extra_ini.remove(ov.key);
                }
                self.set_toast("Cleared engine overrides.", ToastKind::Success);
                self.persist();
            }
            Message::SettingsSearchChanged(q) => {
                if self.settings_search != q {
                    if !q.trim().is_empty() {
                        self.settings_subview = SettingsSubview::None;
                    }
                    self.settings_search = q;
                }
            }
            Message::FocusSetting(key) => {
                self.hovered_setting = key;
            }
            Message::SetExtraIni(k, v) => {
                let rpc_dirty = apply_setting_value(&mut self.cfg, &k, &v);
                self.last_frame = Instant::now();
                if rpc_dirty {
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                }
                self.persist();
            }
            Message::ResetSetting(key) => {
                if let Some(spec) = ALL_SETTINGS.iter().find(|s| s.key == key) {
                    if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
                        return Task::none();
                    }
                    let rpc_dirty = apply_setting_value(&mut self.cfg, key, spec.default_val);
                    if deck_core::settings::ENGINE_SETTINGS_KEYS.contains(&key) {
                        self.cfg.extra_ini.insert(key.to_string(), "default".to_string());
                    } else {
                        self.cfg.extra_ini.remove(key);
                    }
                    if rpc_dirty {
                        self.rpc.reconfigure(rpc_config_from(&self.cfg));
                    }
                    self.persist();
                } else if ENGINE_OVERRIDES.iter().any(|ov| ov.key == key) {
                    self.cfg.extra_ini.remove(key);
                    self.persist();
                }
            }
            Message::ResetSettingsSection(sec) => {
                let mut rpc_dirty = false;
                match sec {
                    SettingsSection::Graphics => {
                        for spec in ALL_SETTINGS.iter().filter(|s| s.section == sec) {
                            if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action)
                                || spec.key == "preset"
                            {
                                continue;
                            }
                            rpc_dirty |=
                                apply_setting_value(&mut self.cfg, spec.key, spec.default_val);
                            if deck_core::settings::ENGINE_SETTINGS_KEYS.contains(&spec.key) {
                                self.cfg
                                    .extra_ini
                                    .insert(spec.key.to_string(), "default".to_string());
                            } else {
                                self.cfg.extra_ini.remove(spec.key);
                            }
                        }
                        self.cfg.apply_preset(QualityPreset::Good);
                    }
                    SettingsSection::Launcher => {
                        for spec in ALL_SETTINGS.iter().filter(|s| s.section == sec) {
                            if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action)
                                || matches!(spec.key, "dataDir" | "cacheDir" | "bindings")
                            {
                                continue;
                            }
                            rpc_dirty |=
                                apply_setting_value(&mut self.cfg, spec.key, spec.default_val);
                            self.cfg.extra_ini.remove(spec.key);
                        }
                    }
                    SettingsSection::Controls => {
                        reset_keybinds_to_default(&mut self.cfg);
                        for spec in ALL_SETTINGS.iter().filter(|s| s.section == sec) {
                            if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
                                continue;
                            }
                            rpc_dirty |=
                                apply_setting_value(&mut self.cfg, spec.key, spec.default_val);
                            self.cfg.extra_ini.remove(spec.key);
                        }
                    }
                    SettingsSection::Advanced => {
                        for ov in ENGINE_OVERRIDES {
                            self.cfg.extra_ini.remove(ov.key);
                        }
                        for spec in ALL_SETTINGS.iter().filter(|s| s.section == sec) {
                            if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action)
                                || matches!(spec.key, "mfgUnlocker" | "shaderReplace")
                            {
                                continue;
                            }
                            rpc_dirty |=
                                apply_setting_value(&mut self.cfg, spec.key, spec.default_val);
                            if deck_core::settings::ENGINE_SETTINGS_KEYS.contains(&spec.key) {
                                self.cfg
                                    .extra_ini
                                    .insert(spec.key.to_string(), "default".to_string());
                            } else {
                                self.cfg.extra_ini.remove(spec.key);
                            }
                        }
                    }
                    SettingsSection::Display | SettingsSection::Game => {
                        for spec in ALL_SETTINGS.iter().filter(|s| s.section == sec) {
                            if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
                                continue;
                            }
                            rpc_dirty |=
                                apply_setting_value(&mut self.cfg, spec.key, spec.default_val);
                            if deck_core::settings::ENGINE_SETTINGS_KEYS.contains(&spec.key) {
                                self.cfg
                                    .extra_ini
                                    .insert(spec.key.to_string(), "default".to_string());
                            } else {
                                self.cfg.extra_ini.remove(spec.key);
                            }
                        }
                    }
                }
                if rpc_dirty {
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                }
                self.set_toast(format!("Reset {} to defaults.", sec.pro_label()), ToastKind::Success);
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
                let _ = apply_setting_value(&mut self.cfg, key, &val);
                self.status_toast = None;
                self.persist();
            }
            Message::SettingPathPicked(_, None) => {}
            Message::FixNvidiaHeap => {
                if self.nv_fix_busy {
                    return Task::none();
                }
                let Some(exe) = self.installed_exe() else {
                    self.set_toast("victory.exe path not found.", ToastKind::Error);
                    return Task::none();
                };
                self.nv_fix_busy = true;
                self.set_toast("Waiting for administrator approval...", ToastKind::Info);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || deck_platform::run_nv_heap_fix(&exe))
                            .await
                            .map_err(|e| format!("NVIDIA heap worker failed: {e}"))?
                            .map_err(|e| e.to_string())
                    },
                    Message::NvHeapFixDone,
                );
            }
            Message::NvHeapFixDone(Ok(())) => {
                self.nv_fix_busy = false;
                if self.query_nv_heap.is_some() {
                    self.set_toast("Verifying NVIDIA shader heap...", ToastKind::Info);
                    return self.query_nv_heap_task(true);
                }
                self.set_toast(
                    "Finished NVIDIA shader heap update. Takes effect on next launch.",
                    ToastKind::Success,
                );
            }
            Message::NvHeapFixDone(Err(err)) => {
                self.nv_fix_busy = false;
                self.set_toast(err, ToastKind::Error);
            }
            Message::NvHeapQueried { result, after_fix } => {
                if let Some(live_nv) = result {
                    let mb = live_nv.unwrap_or(512);
                    self.hw.nvidia_shader_heap_mb = Some(mb);
                    if after_fix {
                        if mb >= 1024 {
                            self.set_toast(
                                format!("NVIDIA shader heap set to {mb} MB (takes effect on next launch)."),
                                ToastKind::Success,
                            );
                        } else {
                            self.set_toast(
                                "NVIDIA shader heap is still driver default (512 MB).",
                                ToastKind::Error,
                            );
                        }
                    }
                } else if after_fix {
                    self.set_toast("Finished NVIDIA shader heap update.", ToastKind::Success);
                }
            }
            Message::PlayClicked => {
                if self.game_child.is_some() {
                    self.set_toast("Game is already running.", ToastKind::Info);
                    return Task::none();
                }
                let Some(exe) = self.installed_exe() else {
                    self.set_toast("victory.exe could not be located.", ToastKind::Error);
                    return Task::none();
                };
                if !self.cfg.has_valid_game_dir() {
                    self.set_toast(
                        format!("Put victory.exe beside {GAME_EXE_NAME}."),
                        ToastKind::Error,
                    );
                    return Task::none();
                }
                self.persist();
                let launch_cfg = cfg_for_launch(&self.cfg);
                match deck_platform::launch_victory(&exe, &launch_cfg) {
                    Ok(child) => {
                        self.game_child = Some(child);
                        self.game_started_unix = Some(unix_now());
                        self.push_rpc();
                        self.set_toast("Launched VIctory-MA.", ToastKind::Success);
                        if self.cfg.auto_minimize
                            && let Some(id) = self.window_id
                        {
                            self.anim.clear_pointer();
                            return window::minimize(id, true);
                        }
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastKind::Error),
                }
            }
            Message::RestartApp => {
                if self.game_child.is_some() {
                    self.set_toast(
                        "Close the running game before restarting to apply the update.",
                        ToastKind::Info,
                    );
                    return Task::none();
                }
                self.persist();
                let exe = match std::env::current_exe() {
                    Ok(p) => p,
                    Err(e) => {
                        self.set_toast(format!("Restart failed: {e}"), ToastKind::Error);
                        return Task::none();
                    }
                };
                // Release the single-instance mutex before spawning so the new process does not exit immediately.
                let held = INSTANCE_GUARD.with(|slot| slot.borrow_mut().take());
                match deck_platform::relaunch_self(&exe) {
                    Ok(()) => {
                        if let Some(id) = self.window_id {
                            return window::close(id);
                        }
                    }
                    Err(e) => {
                        if let Some(g) = held {
                            INSTANCE_GUARD.with(|slot| *slot.borrow_mut() = Some(g));
                        }
                        self.set_toast(format!("Restart failed: {e}"), ToastKind::Error);
                    }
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
                let current_tag = self
                    .embedded_build
                    .as_deref()
                    .or(self.installed_tag.as_deref());
                self.available_update = list.first().and_then(|latest| {
                    if self.pending_restart_tag.as_deref() == Some(latest.tag.as_str()) {
                        return None;
                    }
                    let newer = match current_tag {
                        Some(cur) => is_newer_release(cur, &latest.tag),
                        None => false,
                    };
                    if newer {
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
            Message::RequestUpdate(rel) => {
                if !self.downloading {
                    self.pending_confirm_update = Some(rel);
                }
            }
            Message::CancelUpdate => {
                self.pending_confirm_update = None;
            }
            Message::ConfirmUpdate => {
                if let Some(rel) = self.pending_confirm_update.take() {
                    return self.update(Message::StartDownload(rel));
                }
            }
            Message::StartDownload(rel) => {
                if self.downloading {
                    return Task::none();
                }
                let dest = if self.embedded_build.is_some() {
                    match std::env::current_exe() {
                        Ok(p) => p,
                        Err(e) => {
                            let msg = format!("Cannot locate running executable: {e}");
                            self.set_toast(msg.clone(), ToastKind::Error);
                            self.dl_message = Some(msg);
                            return Task::none();
                        }
                    }
                } else {
                    self.paths.default_victory_exe.clone()
                };

                self.download_gen = self.download_gen.wrapping_add(1);
                let dl_gen = self.download_gen;
                self.downloading = true;
                self.dl_progress = 0.0;
                self.dl_bytes = 0;
                self.dl_total = rel.asset_size;
                self.dl_bps = 0.0;
                self.dl_message = Some(if self.game_child.is_some() {
                    format!("Staging {} for next launch...", rel.tag)
                } else {
                    format!("Downloading {}...", rel.tag)
                });
                self.cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel = Arc::clone(&self.cancel_flag);
                let tag = rel.tag.clone();
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                let backup_tag = tag.clone();

                let stream = iced::stream::channel(
                    32,
                    move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                        let res = download_and_install(
                            &rel,
                            &dest,
                            cancel,
                            |prog| {
                                let _ = out.try_send(Message::DownloadTick(dl_gen, prog));
                            },
                            move || {
                                saves::backup_before_update(&title_dir, &backup_tag).map(|_| ())
                            },
                        )
                        .await;
                        let final_msg = match res {
                            Ok(p) => Message::DownloadFinished(dl_gen, Ok((tag, p))),
                            Err(e) => Message::DownloadFinished(dl_gen, Err(e.to_string())),
                        };
                        let _ = out.send(final_msg).await;
                    },
                );
                return Task::run(stream, |m| m);
            }
            Message::CancelDownload => {
                if self.downloading {
                    self.cancel_flag.store(true, Ordering::Relaxed);
                    self.dl_message = Some("Cancelling...".into());
                }
            }
            Message::DownloadTick(dl_gen, prog) => {
                if dl_gen == self.download_gen && self.downloading {
                    self.dl_progress = prog.fraction();
                    self.dl_bytes = prog.downloaded;
                    self.dl_total = prog.total;
                    self.dl_bps = prog.bytes_per_sec;
                }
            }
            Message::DownloadFinished(dl_gen, Ok((tag, path))) => {
                if dl_gen != self.download_gen {
                    return Task::none();
                }
                self.downloading = false;
                self.dl_progress = 1.0;
                self.available_update = None;
                if self.embedded_build.is_some() {
                    if self.game_child.is_none() {
                        write_updated_marker(&self.paths.victory_home, &tag);
                        self.pending_restart_tag = Some(tag);
                        self.persist();
                        return self.update(Message::RestartApp);
                    }
                    self.pending_restart_tag = Some(tag.clone());
                    self.dl_message = Some(format!(
                        "Staged {tag} for next launch. Close the game and restart to apply."
                    ));
                } else {
                    self.installed_tag = Some(tag.clone());
                    self.cfg.victory_exe = Some(path);
                    self.dl_message = Some(format!("Installed {tag}. Ready to play."));
                }
                self.persist();
            }
            Message::DownloadFinished(dl_gen, Err(err)) => {
                if dl_gen != self.download_gen {
                    return Task::none();
                }
                self.downloading = false;
                if self.cancel_flag.load(Ordering::Relaxed) {
                    self.dl_progress = 0.0;
                    self.dl_message = Some("Download cancelled.".into());
                } else {
                    self.dl_message = Some(err.clone());
                    self.set_toast(err, ToastKind::Error);
                }
            }
            Message::RefreshSaves => {
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            (saves::current_saves(&title_dir), saves::list_backups(&title_dir))
                        })
                        .await
                        .unwrap_or_default()
                    },
                    |(cur, list)| Message::SavesLoaded(cur, list),
                );
            }
            Message::SavesLoaded(cur, list) => {
                self.active_saves = cur;
                self.save_backups = list;
            }
            Message::BackupSavesNow => {
                if self.save_busy || self.game_child.is_some() {
                    return Task::none();
                }
                self.save_busy = true;
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            saves::backup_saves(&title_dir, BackupReason::Manual)
                                .map(|b| format!("Backed up {} slots.", b.slots))
                                .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    |msg| Message::SaveActionDone { msg, undo_id: None },
                );
            }
            Message::RestoreSaveBackup(id) => {
                if self.save_busy || self.game_child.is_some() {
                    return Task::none();
                }
                self.save_busy = true;
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            saves::restore_backup(&title_dir, &id)
                                .map(|undo| ("Restored save backup.".to_string(), undo))
                                .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    |res| match res {
                        Ok((m, undo_id)) => Message::SaveActionDone { msg: Ok(m), undo_id },
                        Err(e) => Message::SaveActionDone { msg: Err(e), undo_id: None },
                    },
                );
            }
            Message::DeleteSaveBackup(id) => {
                if self.save_busy {
                    return Task::none();
                }
                self.save_busy = true;
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            saves::delete_backup(&title_dir, &id)
                                .map(|()| "Deleted backup.".to_string())
                                .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    |msg| Message::SaveActionDone { msg, undo_id: None },
                );
            }
            Message::OpenSavesFolder(backup_id) => {
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                let target = match backup_id {
                    Some(id) => title_dir.join(id).join("saves"),
                    None => title_dir.join("saves"),
                };
                if let Err(e) = saves::open_folder(&target) {
                    self.set_toast(e.to_string(), ToastKind::Error);
                }
            }
            Message::OpenConfigFolder => {
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                let target = if title_dir.is_dir() {
                    title_dir
                } else {
                    self.paths.victory_home.clone()
                };
                if let Err(e) = saves::open_folder(&target) {
                    self.set_toast(e.to_string(), ToastKind::Error);
                }
            }
            Message::PickImportSaves(is_folder) => {
                return Task::perform(
                    async move {
                        let dialog = rfd::AsyncFileDialog::new().set_title(if is_folder {
                            "Select save folder to import"
                        } else {
                            "Select save .zip archive to import"
                        });
                        if is_folder {
                            dialog.pick_folder().await.map(|h| h.path().to_path_buf())
                        } else {
                            dialog
                                .add_filter("ZIP archive", &["zip"])
                                .pick_file()
                                .await
                                .map(|h| h.path().to_path_buf())
                        }
                    },
                    Message::ImportSourcePicked,
                );
            }
            Message::ImportSourcePicked(Some(src)) => {
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                self.set_toast("Inspecting save archive...", ToastKind::Info);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            saves::preview_import(&src, &title_dir).map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    Message::ImportPreviewReady,
                );
            }
            Message::ImportSourcePicked(None) => {}
            Message::ImportPreviewReady(Ok(prev)) => {
                self.save_import_preview = Some(prev);
                self.status_toast = None;
            }
            Message::ImportPreviewReady(Err(err)) => {
                self.save_import_preview = None;
                self.set_toast(err, ToastKind::Error);
            }
            Message::CancelImportSaves => {
                self.save_import_preview = None;
            }
            Message::ConfirmImportSaves => {
                if self.save_busy || self.game_child.is_some() {
                    return Task::none();
                }
                let Some(prev) = self.save_import_preview.take() else {
                    return Task::none();
                };
                self.save_busy = true;
                let title_dir = resolve_title_dir(&self.paths, &self.cfg);
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            saves::import_saves(&prev, &title_dir)
                                .map(|r| {
                                    (
                                        format!(
                                            "Imported {} slots (kept {}).",
                                            r.imported_slots, r.kept_slots
                                        ),
                                        r.backup_id,
                                    )
                                })
                                .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    |res| match res {
                        Ok((m, undo_id)) => Message::SaveActionDone { msg: Ok(m), undo_id },
                        Err(e) => Message::SaveActionDone { msg: Err(e), undo_id: None },
                    },
                );
            }
            Message::SaveActionDone { msg, undo_id } => {
                self.save_busy = false;
                if undo_id.is_some() {
                    self.last_undo_backup_id = undo_id;
                }
                match msg {
                    Ok(ok) => self.set_toast(ok, ToastKind::Success),
                    Err(err) => self.set_toast(err, ToastKind::Error),
                }
                return self.update(Message::RefreshSaves);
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
            DeckTab::Saves => views::saves::view(self, p),
            DeckTab::Downloads => views::downloads::view(self, p),
            DeckTab::Settings => views::settings::view(self, p),
        };

        // Zero layout-padding jitter on tab switch — instant crisp native feel.
        let page_wrap = container(page)
            .padding(Padding {
                top: 6.0,
                right: 18.0,
                bottom: 0.0,
                left: 18.0,
            })
            .width(Length::Fill)
            .height(Length::Fill);

        let tabs = container(
            row![
                tab_btn(self, p, "tab_play", self.tab == DeckTab::Play, "PLAY", DeckTab::Play, false),
                tab_btn(self, p, "tab_saves", self.tab == DeckTab::Saves, "SAVES", DeckTab::Saves, false),
                tab_btn(
                    self,
                    p,
                    "tab_dl",
                    self.tab == DeckTab::Downloads,
                    "UPDATES",
                    DeckTab::Downloads,
                    self.available_update.is_some() || self.pending_restart_tag.is_some(),
                ),
                tab_btn(self, p, "tab_set", self.tab == DeckTab::Settings, "SETTINGS", DeckTab::Settings, false),
            ]
            .spacing(5),
        )
        .padding(5)
        .style(move |_| dock_style(p));

        let right_footer: Element<'_, Message> = if let Some(ref toast) = self.status_toast {
            let col = match toast.kind {
                ToastKind::Success => p.green_soft,
                ToastKind::Info => p.ink_2,
                ToastKind::Error => p.partner_soft,
            };
            text(&toast.text).size(11).font(FONT_MONO).color(c3(col)).into()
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

        let inner = column![topbar, page_wrap, dock]
            .width(Length::Fill)
            .height(Length::Fill);

        let shell = container(inner)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| window_shell(p, self.maximized, self.dwm_rounded));

        if self.maximized {
            return shell.into();
        }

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

pub(crate) fn toggle_is_on(cur: &str, default_val: &str) -> bool {
    let eff = if cur.eq_ignore_ascii_case("default") {
        default_val
    } else {
        cur
    };
    eff.eq_ignore_ascii_case("on") || eff.eq_ignore_ascii_case("true") || eff == "1"
}

fn cfg_for_launch(cfg: &DeckConfig) -> DeckConfig {
    let mut launch_cfg = cfg.clone();
    let mut merged = build_launch_env(cfg);
    for (k, v) in &cfg.env_overrides {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            merged.insert(trimmed.to_string(), v.clone());
        }
    }
    launch_cfg.env_overrides = merged;
    launch_cfg
}

fn compute_toggle_states(cfg: &DeckConfig) -> Vec<(&'static str, bool)> {
    ALL_SETTINGS
        .iter()
        .filter(|spec| spec.kind == SettingKind::Toggle)
        .map(|spec| {
            let cur = effective_setting_value(cfg, spec.key, spec.default_val);
            (spec.key, toggle_is_on(&cur, spec.default_val))
        })
        .collect()
}

fn reset_keybinds_to_default(cfg: &mut DeckConfig) {
    cfg.keybinds.clear();
    for grp in KEYBIND_GROUPS {
        for act in grp.actions {
            if !act.default_bind.is_empty() && !act.default_bind.eq_ignore_ascii_case("none") {
                cfg.keybinds
                    .insert(act.key.to_string(), act.default_bind.to_string());
            }
        }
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
            let fg = cfg.frame_gen_mult.clamp(1, 4);
            if fg <= 1 {
                "off".to_string()
            } else {
                format!("{fg}x")
            }
        }
        "resolution" => format!("{}x{}", cfg.output_width, cfg.output_height),
        "draw_scale" => format!("{}%", cfg.draw_scale_pct),
        "crowd_density" => format!("{}%", cfg.crowd_density_pct),
        "traffic_density" => format!("{}%", cfg.traffic_density_pct),
        "texture_detail" => match cfg.texture_detail_drop {
            0 => "full",
            1 => "1 level down",
            _ => "2 levels down",
        }
        .to_string(),
        "rain_fix" => cfg
            .extra_ini
            .get("rain_fix")
            .map(|v| match v.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "1" => "on",
                "off" | "false" | "0" => "off",
                _ => "default",
            })
            .unwrap_or("default")
            .to_string(),
        "weatherFix" => on_off(cfg.weather_fix).to_string(),
        "dsLightbar" => format!(
            "#{:02x}{:02x}{:02x}",
            cfg.dualsense_color[0], cfg.dualsense_color[1], cfg.dualsense_color[2]
        ),
        "theme" => match cfg.theme {
            ThemeKind::DotMatrixDark => "dark",
            ThemeKind::MaLightMist => "light",
            ThemeKind::PhosphorAmber => "amber",
        }
        .to_string(),
        "uiScale" => format!("{}%", cfg.ui_scale_pct),
        "autoMinimize" => on_off(cfg.auto_minimize).to_string(),
        "autoRuntimes" => on_off(cfg.auto_runtimes).to_string(),
        "autoCheckUpdates" => on_off(cfg.auto_check_updates).to_string(),
        "useVise" => on_off(cfg.use_vise).to_string(),
        "rememberWindowState" => on_off(cfg.remember_window).to_string(),
        "rpcDiscord" => on_off(cfg.rpc_discord_enabled).to_string(),
        "rpcDiscordAppId" => cfg.rpc_discord_app_id.clone(),
        "rpcLocalApi" => on_off(cfg.rpc_local_enabled).to_string(),
        "rpcShowGpu" => on_off(cfg.rpc_show_gpu).to_string(),
        "rpcShowButtons" => on_off(cfg.rpc_show_buttons).to_string(),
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

/// Applies any setting key to typed `DeckConfig` fields or (only for untyped
/// engine/override keys) `cfg.extra_ini`. Never writes Subview/Action keys or
/// typed `DeckConfig` fields into `extra_ini`. Returns `true` if RPC needs live
/// reconfiguration.
pub fn apply_setting_value(cfg: &mut DeckConfig, key: &str, value: &str) -> bool {
    if matches!(key, "keybinds" | "experimental" | "version" | "driverProfile") {
        return false;
    }
    if let Some(spec) = ALL_SETTINGS.iter().find(|s| s.key == key)
        && matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action)
    {
        return false;
    }

    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_on = lower == "on" || lower == "true" || lower == "1";
    let mut rpc_dirty = false;
    let mut custom_gfx = false;
    let mut typed = true;

    match key {
        "preset" => match lower.as_str() {
            "fast" | "max-fps" => cfg.apply_preset(QualityPreset::Fast),
            "good" | "performance" => cfg.apply_preset(QualityPreset::Good),
            "pretty" | "balanced" => cfg.apply_preset(QualityPreset::Pretty),
            "max" | "quality" => cfg.apply_preset(QualityPreset::Max),
            _ => cfg.preset = QualityPreset::Custom,
        },
        "console" => {
            cfg.console = match lower.as_str() {
                "series-x" => ConsoleProfile::SeriesX,
                "ps5-pro" => ConsoleProfile::Ps5Pro,
                _ => ConsoleProfile::SeriesS,
            };
            custom_gfx = true;
        }
        "upscaler" => {
            cfg.upscaler = match lower.as_str() {
                "fsr" => Upscaler::Fsr,
                "xess" => Upscaler::Xess,
                "nis" => Upscaler::Nis,
                "off" => Upscaler::Off,
                _ => Upscaler::Dlss,
            };
            custom_gfx = true;
        }
        "upscaler_mode" => {
            cfg.upscaler_mode = match lower.as_str() {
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
            cfg.frame_gen_mult = match lower.as_str() {
                "off" | "0" | "1" | "1x" => 1,
                "2x" | "2" => 2,
                "3x" | "3" => 3,
                "4x" | "4" => 4,
                _ => cfg.frame_gen_mult.clamp(1, 4),
            };
            custom_gfx = true;
        }
        "resolution" => {
            if let Some((w, h)) = lower.split_once('x')
                && let (Ok(wi), Ok(hi)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>())
            {
                cfg.output_width = wi;
                cfg.output_height = hi;
                custom_gfx = true;
            }
        }
        "draw_scale" => {
            if let Ok(pct) = lower.trim_end_matches('%').parse::<u8>() {
                cfg.draw_scale_pct = snap_draw_scale(pct);
                custom_gfx = true;
            }
        }
        "crowd_density" => {
            if let Ok(pct) = lower.trim_end_matches('%').parse::<u8>() {
                cfg.crowd_density_pct = snap_density(pct);
                custom_gfx = true;
            }
        }
        "traffic_density" => {
            if let Ok(pct) = lower.trim_end_matches('%').parse::<u8>() {
                cfg.traffic_density_pct = snap_density(pct);
                custom_gfx = true;
            }
        }
        "texture_detail" => {
            cfg.texture_detail_drop = match lower.as_str() {
                "0" | "full" => 0,
                "1" | "1 level down" => 1,
                _ => 2,
            };
            custom_gfx = true;
        }
        "rain_fix" => match lower.as_str() {
            "default" => {
                cfg.rain_fix = true;
                cfg.extra_ini.insert("rain_fix".into(), "default".into());
            }
            "off" | "false" | "0" => {
                cfg.rain_fix = false;
                cfg.extra_ini.insert("rain_fix".into(), "off".into());
            }
            _ => {
                cfg.rain_fix = true;
                cfg.extra_ini.insert("rain_fix".into(), "on".into());
            }
        },
        "weatherFix" => cfg.weather_fix = is_on,
        "dsLightbar" => {
            if let Some(rgb) = parse_hex_rgb(trimmed) {
                cfg.dualsense_color = rgb;
            }
        }
        "theme" => {
            cfg.theme = match lower.as_str() {
                "light" => ThemeKind::MaLightMist,
                "amber" => ThemeKind::PhosphorAmber,
                _ => ThemeKind::DotMatrixDark,
            };
        }
        "uiScale" => {
            if let Ok(pct) = lower.trim_end_matches('%').parse::<u16>() {
                cfg.ui_scale_pct = match pct {
                    ..=94 => 90,
                    95..=104 => 100,
                    105..=117 => 110,
                    _ => 125,
                };
            }
        }
        "autoMinimize" => cfg.auto_minimize = is_on,
        "autoRuntimes" => cfg.auto_runtimes = is_on,
        "autoCheckUpdates" => cfg.auto_check_updates = is_on,
        "useVise" => cfg.use_vise = is_on,
        "rememberWindowState" => cfg.remember_window = is_on,
        "rpcDiscord" => {
            cfg.rpc_discord_enabled = is_on;
            rpc_dirty = true;
        }
        "rpcDiscordAppId" => {
            cfg.rpc_discord_app_id = trimmed.to_string();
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
        "dataDir" => cfg.data_dir = opt_path(trimmed),
        "cacheDir" => cfg.cache_dir = opt_path(trimmed),
        "bindings" => cfg.bindings_path = opt_path(trimmed),
        "mfgUnlocker" => cfg.mfg_unlocker_path = opt_path(trimmed),
        "shaderReplace" => cfg.shader_replace_dir = opt_path(trimmed),
        _ => {
            typed = false;
        }
    }

    if custom_gfx {
        cfg.preset = QualityPreset::Custom;
    }
    if !typed {
        if let Some(ov) = ENGINE_OVERRIDES.iter().find(|o| o.key == key) {
            let _ = ov;
            if lower == "default" {
                cfg.extra_ini.remove(key);
            } else {
                cfg.extra_ini.insert(key.to_string(), trimmed.to_string());
            }
        } else {
            cfg.extra_ini.insert(key.to_string(), trimmed.to_string());
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_is_on_respects_default_and_bool_words() {
        assert!(!toggle_is_on("default", "off"));
        assert!(toggle_is_on("default", "on"));
        assert!(toggle_is_on("on", "off"));
        assert!(toggle_is_on("true", "off"));
        assert!(toggle_is_on("1", "off"));
        assert!(!toggle_is_on("off", "on"));
        assert!(!toggle_is_on("false", "on"));
        assert!(!toggle_is_on("0", "on"));
    }

    #[test]
    fn cfg_for_launch_merges_build_launch_env_with_manual_overrides_winning() {
        let mut cfg = DeckConfig::default();
        cfg.extra_ini.insert("fastLighting".into(), "on".into());
        cfg.extra_ini.insert("blobPack".into(), "off".into());
        cfg.extra_ini.insert("consolePreset".into(), "ps5-pro".into());
        cfg.env_overrides
            .insert("VICTORY_FAST_LIGHTING".into(), "0".into());
        cfg.env_overrides
            .insert("VICTORY_CUSTOM_TEST".into(), "42".into());

        let launch = cfg_for_launch(&cfg);
        assert_eq!(
            launch.env_overrides.get("VICTORY_FAST_LIGHTING").map(String::as_str),
            Some("0"),
            "explicit manual env_overrides must win over UI launch env"
        );
        assert_eq!(
            launch.env_overrides.get("VICTORY_BLOB_PACK").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            launch.env_overrides.get("VICTORY_CONSOLE_PRESET").map(String::as_str),
            Some("ps5_pro")
        );
        assert_eq!(
            launch.env_overrides.get("VICTORY_CUSTOM_TEST").map(String::as_str),
            Some("42")
        );
    }
}
