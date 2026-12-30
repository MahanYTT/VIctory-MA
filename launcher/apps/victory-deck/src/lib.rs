//! VIctory-MA — pure-Rust frameless launcher (Windows first, plus Linux).
//!
//! - Windows 11 DWM rounds the window and draws its bezel (`dwm_rounded`), so
//!   the shell never draws a second border.
//! - A single-path notch hangs from the top right and holds the window controls.
//! - Nothing is drawn while nothing changes. Widgets animate themselves and stop
//!   (`controls`, `halftone`, `smooth_scroll`); the VSync subscription exists
//!   only for the palette cross-fade ([`App::wants_frames`]); timers are one-shot
//!   ([`after`]) and the game's exit arrives from a thread that waits for it, so
//!   there is no polling tick to wake the renderer.
//! - Every number on screen is read from this machine, this config or GitHub.

mod anim;
mod controls;
mod halftone;
#[cfg(test)]
mod harness;
mod smooth_scroll;
mod theme;
mod views;

use anim::AnimState;
use controls::{PresetRail, RailLook, Stop, reveal, tactile};
use deck_config::saves::{self, ActiveSaves, BackupReason, ImportPreview, SaveBackup};
use deck_config::{
    DeckPaths, build_launch_env, load_config, load_config_for_embedded, resolve_title_dir,
    save_config,
};
use deck_core::palette::Palette;
use deck_core::settings::{
    ALL_SETTINGS, BINDINGS_PREF_KEYS, ENGINE_OVERRIDES, ENGINE_SETTINGS_KEYS, HardwareReq,
    KEYBIND_GROUPS, SettingKind, SettingSpec, SettingsSection, SettingsSubview, setting_hw_req,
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
use halftone::{BrandMark, Glyph, NotchBackdrop, icon};
use iced::futures::SinkExt;
use iced::futures::channel::oneshot;
use iced::keyboard::{self, Key, key::Named};
use iced::mouse;
use iced::widget::{Space, canvas, column, container, mouse_area, row, stack, text};
use iced::window::{self, Direction};
use iced::{Alignment, Element, Event, Length, Padding, Size, Subscription, Task, Theme, event};
use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

thread_local! {
    static INSTANCE_GUARD: RefCell<Option<deck_platform::LauncherMutex>> = const { RefCell::new(None) };
}

const ICON_64_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");
const LOGO_SVG: &str = include_str!("../assets/logo.svg");
const MIN_WIN_W: f32 = 860.0;
const MIN_WIN_H: f32 = 580.0;
const MAX_WIN_W: f32 = 3840.0;
const MAX_WIN_H: f32 = 2160.0;
/// Window size the screens are composed for; larger windows scale up from it.
const ROOMY: Size = Size::new(1440.0, 800.0);
/// How long a change waits for the next one before it is written to disk.
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// How long a message that needs no answer stays up.
const TOAST_LIFE: Duration = Duration::from_secs(6);
/// Changes kept for undo.
const UNDO_DEPTH: usize = 60;
/// Id of the settings search field.
const SEARCH_ID: &str = "settings_search";

use theme::{
    CONTROL_H, FONT_BODY, FONT_FILES, FONT_MONO, FONT_PIXEL, R_CARD, T_LABEL, T_SMALL, bare_skin, c3,
    caption_skin, window_shell,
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
    /// Whether this `victory.exe` carries the self-extracting native PC renderer bundle.
    pub native_embedded: bool,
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
    let mut app = iced::application(App::boot, App::update, App::view)
        .executor::<CompactTokio>()
        .title("VIctory-MA")
        .theme(App::theme)
        .scale_factor(App::scale_factor)
        .style(App::app_style)
        .subscription(App::subscription)
        .default_font(FONT_BODY);
    for face in FONT_FILES {
        app = app.font(*face);
    }
    app.window(window::Settings {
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
    pub native_ok: bool,
}

impl RuntimeChecks {
    pub fn probe(paths: &DeckPaths, cfg: &DeckConfig, native_embedded: bool) -> Self {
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
        let mut native_dirs = vec![paths.victory_home.join("native").join("bin")];
        if let Some(ref gd) = cfg.game_dir {
            nv_dirs.push(gd.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
            nv_dirs.push(gd.join("nvidia-sdk"));
            fsr_dirs.push(gd.join("amd-fidelityfx"));
            xess_dirs.push(gd.join("xess"));
            native_dirs.push(gd.clone());
            native_dirs.push(gd.join("native"));
        }
        if let Some(ref ed) = exe_dir {
            nv_dirs.push(ed.join("nvidia-sdk").join("Streamline").join("bin").join("x64"));
            nv_dirs.push(ed.join("nvidia-sdk"));
            fsr_dirs.push(ed.join("amd-fidelityfx"));
            xess_dirs.push(ed.join("xess"));
            native_dirs.push(ed.clone());
            native_dirs.push(ed.join("native"));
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
        let native_ok = native_embedded
            || native_dirs
                .iter()
                .any(|d| d.join("victory-native.exe").is_file());
        Self {
            agility_ok,
            dlss_ok,
            fsr_ok,
            xess_ok,
            native_ok,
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
    /// Client area in 96-DPI units, before the interface scale.
    native: Size,
    is_focused: bool,
    /// Bumped when something happens the PLAY hero should react to.
    pub hero_kick: u64,

    /// Counts config changes; the delayed save runs if none followed it.
    change_seq: u64,
    saved_seq: u64,
    undo: Vec<UndoStep>,

    // Releases & self-update state
    pub embedded_build: Option<String>,
    pub native_embedded: bool,
    query_nv_heap: Option<fn() -> Option<Option<u32>>>,
    pub nv_fix_busy: bool,
    pub releases: Vec<ReleaseInfo>,
    pub available_update: Option<ReleaseInfo>,
    pub checking_releases: bool,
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

    // Save backup & import state
    pub active_saves: ActiveSaves,
    pub save_backups: Vec<SaveBackup>,
    /// Whether the save folder has been read yet.
    pub saves_loaded: bool,
    pub save_import_preview: Option<ImportPreview>,
    pub last_undo_backup_id: Option<String>,
    /// Restore or delete waiting for a second click.
    pub pending_save_action: Option<SaveAction>,
    pub save_busy: bool,

    // Bottom status message (severity-coloured; errors stay until dismissed).
    pub status_toast: Option<StatusToast>,
    toast_seq: u64,

    // Multi-app Rich Presence + live child process tracking
    pub rpc: RpcService,
    rpc_session_start: u64,
    game_started_unix: Option<u64>,
}

/// A backup operation that replaces or removes data, held until confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveAction {
    Restore(String),
    Delete(String),
}

/// The configuration as it was before a change.
struct UndoStep {
    label: String,
    /// Setting that was changed; consecutive changes to one setting are one step.
    key: Option<String>,
    before: DeckConfig,
}

#[derive(Debug, Clone)]
pub enum Message {
    WindowOpened(Option<window::Id>),
    DwmStyled(bool),
    WindowEvent(window::Id, window::Event),
    WindowMeasured(Option<deck_platform::WindowMetrics>),
    DragWindow,
    ToggleMaximize,
    MinimizeWindow,
    CloseWindow,
    ResizeWindow(Direction),
    Frame(Instant),
    GameExited { code: Option<i32>, ran_secs: u64 },
    SaveIfQuiet(u64),
    ToastExpired(u64),
    DismissToast,
    KickHero,
    FocusNext,
    FocusPrevious,
    FocusSearch,
    Escape,
    Idle,

    SwitchTab(DeckTab),
    SelectPreset(QualityPreset),

    SetSettingsSection(SettingsSection),
    SetSettingsSubview(SettingsSubview),
    ToggleLookKeys,
    ToggleChangedOnly,
    SetKeybind(String, String),
    ResetKeybinds,
    ResetExperimental,
    SettingsSearchChanged(String),
    FocusSetting(&'static str),
    SetExtraIni(String, String),
    ResetSetting(&'static str),
    ResetSettingsSection(SettingsSection),
    Undo,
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
    AskSaveAction(Option<SaveAction>),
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
    /// Builds the launcher state from already-resolved inputs. `boot` feeds it the
    /// real machine; the layout tests feed it a scratch profile so they never
    /// read or write the player's own config or saves.
    fn assemble(paths: DeckPaths, mut cfg: DeckConfig, hw: HardwareSpecs, host: &LaunchHost) -> Self {
        sanitize_config_for_hw(&mut cfg, &hw);
        let checks = RuntimeChecks::probe(&paths, &cfg, host.native_embedded);
        let maximized = cfg.remember_window && cfg.window.maximized;
        let palette = Palette::for_theme(cfg.theme);
        let rpc = RpcService::start(rpc_config_from(&cfg), paths.rpc_status_path.clone(), LOGO_SVG);

        Self {
            paths,
            cfg,
            hw,
            checks,
            tab: DeckTab::Play,
            window_id: None,
            maximized,
            dwm_rounded: false,
            anim: AnimState::new(palette),
            native: Size::new(1120.0, 700.0),
            is_focused: true,
            hero_kick: 0,
            change_seq: 0,
            saved_seq: 0,
            undo: Vec::new(),
            embedded_build: host.embedded_build.clone(),
            native_embedded: host.native_embedded,
            query_nv_heap: host.query_nv_heap,
            nv_fix_busy: false,
            releases: Vec::new(),
            available_update: None,
            checking_releases: false,
            installed_tag: host.embedded_build.clone(),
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
            settings_section: SettingsSection::Graphics,
            settings_subview: SettingsSubview::None,
            look_keys_open: false,
            settings_changed_only: false,
            settings_search: String::new(),
            hovered_setting: None,
            active_saves: ActiveSaves::default(),
            save_backups: Vec::new(),
            saves_loaded: false,
            save_import_preview: None,
            last_undo_backup_id: None,
            pending_save_action: None,
            save_busy: false,
            status_toast: None,
            toast_seq: 0,
            rpc,
            rpc_session_start: unix_now(),
            game_started_unix: None,
        }
    }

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
        let updated_to = take_updated_marker(&paths.victory_home);
        let mut hw = HardwareSpecs::detect();
        if let Some(live_nv) = host.nv_heap_mb {
            hw.nvidia_shader_heap_mb = Some(live_nv.unwrap_or(512));
        }
        let auto_check = cfg.auto_check_updates;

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

        let mut app = Self::assemble(paths, cfg, hw, &host);
        app.tab = start_tab;
        app.settings_section = start_section;
        app.settings_subview = start_subview;
        app.native = window_size(&app.cfg);
        let mut startup = Vec::new();
        if let Some(tag) = updated_to {
            app.set_toast(format!("Updated to {tag}."), ToastKind::Success);
            startup.push(after(TOAST_LIFE, Message::ToastExpired(app.toast_seq)));
        }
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
                |()| Message::Idle,
            )
        } else {
            Task::none()
        };
        let load_saves = app.refresh_saves();
        app.checking_releases = auto_check;
        let check_rel = if auto_check {
            Task::perform(
                async { fetch_releases().await.map_err(|e| e.to_string()) },
                Message::ReleasesLoaded,
            )
        } else {
            Task::none()
        };

        startup.extend([get_win, cleanup_task, load_saves, check_rel]);
        (app, Task::batch(startup))
    }

    pub fn is_game_running(&self) -> bool {
        self.game_started_unix.is_some()
    }

    /// Whether anything on screen may animate right now.
    pub fn awake(&self) -> bool {
        self.is_focused && !self.is_game_running()
    }

    /// The build this window is running, as tagged at build time.
    pub fn running_tag(&self) -> &str {
        self.embedded_build.as_deref().or(self.installed_tag.as_deref()).unwrap_or("Local build")
    }

    /// Whether a running download has been told to stop.
    pub fn cancelling(&self) -> bool {
        self.downloading && self.cancel_flag.load(Ordering::Relaxed)
    }

    /// What undo would take back.
    pub fn undo_label(&self) -> Option<&str> {
        self.undo.last().map(|step| step.label.as_str())
    }

    /// Room the screens have to lay out in, in interface units.
    pub fn viewport(&self) -> Size {
        let scale = self.scale_factor();
        Size::new(self.native.width / scale, self.native.height / scale)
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

    fn set_toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast_seq += 1;
        self.status_toast = Some(StatusToast { text: text.into(), kind });
    }

    /// Notes a changed setting. The files are written once changes pause
    /// ([`Self::update`]): a save flushes up to five files to disk, and doing
    /// that on every step of a dragged slider or window edge stalls the window.
    fn changed(&mut self) {
        self.change_seq += 1;
        self.push_rpc();
    }

    /// Writes any unsaved change now.
    fn persist(&mut self) {
        self.saved_seq = self.change_seq;
        if let Err(err) = save_config(&self.paths, &self.cfg) {
            self.set_toast(format!("Settings could not be saved: {err}"), ToastKind::Error);
        }
    }

    fn persist_pending(&mut self) {
        if self.saved_seq != self.change_seq {
            self.persist();
        }
    }

    /// Remembers the config before a change, so `Undo` can bring it back.
    fn remember(&mut self, label: impl Into<String>, key: Option<&str>) {
        if key.is_some() && self.undo.last().is_some_and(|step| step.key.as_deref() == key) {
            return;
        }
        if self.undo.len() == UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.undo.push(UndoStep {
            label: label.into(),
            key: key.map(str::to_owned),
            before: self.cfg.clone(),
        });
    }

    fn push_rpc(&mut self) {
        let playing = self.is_game_running();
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
                "Playing GTA 6 with VIctory-MA".to_string(),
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
                "Playing GTA 6 with VIctory-MA".to_string(),
                format!(
                    "Launcher · {} · {} · {}{fg_txt}",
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
    }

    fn apply_win_style(&self) -> Task<Message> {
        let Some(id) = self.window_id else {
            return Task::none();
        };
        let maximized = self.maximized;
        let p = Palette::for_theme(self.cfg.theme);
        let edge = theme::mix(p.bg_canvas, p.ink_1, 0.18);
        window::run(id, move |win| {
            win.window_handle()
                .is_ok_and(|handle| deck_platform::style_frameless_window(handle, maximized, edge))
        })
        .map(Message::DwmStyled)
    }

    fn measure_window(&self) -> Task<Message> {
        let Some(id) = self.window_id else {
            return Task::none();
        };
        window::run(id, |win| win.window_handle().ok().and_then(|h| deck_platform::measure_window(h)))
            .map(Message::WindowMeasured)
    }

    fn refresh_saves(&self) -> Task<Message> {
        let title_dir = resolve_title_dir(&self.paths, &self.cfg);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    (saves::current_saves(&title_dir), saves::list_backups(&title_dir))
                })
                .await
                .unwrap_or_default()
            },
            |(cur, list)| Message::SavesLoaded(cur, list),
        )
    }

    /// Escape closes the innermost thing that is open.
    fn step_back(&mut self) {
        match self.tab {
            DeckTab::Downloads => self.pending_confirm_update = None,
            DeckTab::Saves => {
                self.save_import_preview = None;
                self.pending_save_action = None;
            }
            DeckTab::Settings => {
                if !self.settings_search.is_empty() {
                    self.settings_search.clear();
                } else if self.settings_changed_only {
                    self.settings_changed_only = false;
                } else {
                    self.settings_subview = SettingsSubview::None;
                }
            }
            DeckTab::Play => {}
        }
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
        ui_scale(self.native, self.cfg.ui_scale_pct)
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

    /// Whether the application itself needs the next VSync tick. Widgets ask for
    /// their own frames and are not counted here.
    fn wants_frames(&self) -> bool {
        self.awake() && self.anim.is_animating()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![event::listen_with(relevant_event)];
        if self.wants_frames() {
            subs.push(window::frames().map(Message::Frame));
        }
        Subscription::batch(subs)
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        let (toast, change, theme) = (self.toast_seq, self.change_seq, self.cfg.theme);
        let mut tasks = vec![self.handle(msg)];
        if self.toast_seq != toast
            && self.status_toast.as_ref().is_some_and(|t| t.kind != ToastKind::Error)
        {
            tasks.push(after(TOAST_LIFE, Message::ToastExpired(self.toast_seq)));
        }
        if self.change_seq != change && self.saved_seq != self.change_seq {
            tasks.push(after(SAVE_DELAY, Message::SaveIfQuiet(self.change_seq)));
        }
        if self.cfg.theme != theme {
            self.anim.fade_to(Palette::for_theme(self.cfg.theme));
            if !self.awake() {
                self.anim.finish();
            }
            tasks.push(self.apply_win_style());
        }
        Task::batch(tasks)
    }

    fn handle(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::WindowOpened(id) => {
                self.window_id = id;
                let mut tasks = vec![self.apply_win_style()];
                if self.maximized
                    && let Some(win_id) = id
                {
                    tasks.push(window::maximize(win_id, true));
                }
                tasks.push(self.measure_window());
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
                    if cfg!(target_os = "windows") {
                        return self.measure_window();
                    }
                    let scale = self.scale_factor();
                    let (width, height) = (size.width * scale, size.height * scale);
                    return window::is_maximized(id).map(move |maximized| {
                        Message::WindowMeasured(Some(deck_platform::WindowMetrics { width, height, maximized }))
                    });
                }
                window::Event::Rescaled(_) => return self.measure_window(),
                window::Event::CloseRequested => {
                    self.persist();
                    return window::close(id);
                }
                window::Event::Focused => self.is_focused = true,
                window::Event::Unfocused => {
                    self.is_focused = false;
                    self.anim.finish();
                    self.persist_pending();
                }
                _ => {}
            },
            Message::WindowMeasured(None) => {}
            Message::WindowMeasured(Some(m)) => {
                self.native = Size::new(m.width, m.height);
                let toggled = self.maximized != m.maximized;
                self.maximized = m.maximized;
                if self.cfg.remember_window {
                    let user = f32::from(self.cfg.ui_scale_pct) / 100.0;
                    let mut seen = self.cfg.window.clone();
                    seen.maximized = m.maximized;
                    if !m.maximized {
                        seen.width = (m.width / user).clamp(MIN_WIN_W, MAX_WIN_W);
                        seen.height = (m.height / user).clamp(MIN_WIN_H, MAX_WIN_H);
                    }
                    let old = &self.cfg.window;
                    if seen.maximized != old.maximized
                        || (seen.width - old.width).abs() >= 1.0
                        || (seen.height - old.height).abs() >= 1.0
                    {
                        self.cfg.window = seen;
                        self.change_seq += 1;
                    }
                }
                if toggled {
                    return self.apply_win_style();
                }
            }
            Message::DragWindow => {
                if let Some(id) = self.window_id {
                    return window::drag(id);
                }
            }
            Message::ToggleMaximize => {
                // The size event that follows reports what the window became.
                if let Some(id) = self.window_id {
                    return window::toggle_maximize(id);
                }
            }
            Message::MinimizeWindow => {
                if let Some(id) = self.window_id
                    && !self.hw.is_hyprland
                {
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
            Message::Frame(now) => self.anim.step(now),
            Message::GameExited { code, ran_secs } => {
                self.game_started_unix = None;
                self.hero_kick += 1;
                self.checks = RuntimeChecks::probe(&self.paths, &self.cfg, self.native_embedded);
                self.push_rpc();
                if let Some(code) = code.filter(|c| *c != 0 && ran_secs < 20) {
                    self.set_toast(
                        format!("The game closed after {ran_secs} s (exit code {code})."),
                        ToastKind::Error,
                    );
                }
                let restore = match self.window_id {
                    Some(id) if self.cfg.auto_minimize => window::minimize(id, false),
                    _ => Task::none(),
                };
                return Task::batch([restore, self.refresh_saves()]);
            }
            Message::SaveIfQuiet(seq) => {
                if seq == self.change_seq {
                    self.persist_pending();
                }
            }
            Message::ToastExpired(seq) => {
                if seq == self.toast_seq {
                    self.status_toast = None;
                }
            }
            Message::DismissToast => self.status_toast = None,
            Message::KickHero => self.hero_kick += 1,
            Message::FocusNext => return iced::widget::operation::focus_next(),
            Message::FocusPrevious => return iced::widget::operation::focus_previous(),
            Message::FocusSearch => {
                self.tab = DeckTab::Settings;
                self.settings_subview = SettingsSubview::None;
                return iced::widget::operation::focus(SEARCH_ID);
            }
            Message::Escape => self.step_back(),
            Message::Idle => {}

            Message::SwitchTab(t) => {
                if self.tab != t {
                    self.tab = t;
                    if t == DeckTab::Play {
                        self.checks = RuntimeChecks::probe(&self.paths, &self.cfg, self.native_embedded);
                    }
                    self.push_rpc();
                }
            }
            Message::SelectPreset(preset) => {
                if self.cfg.preset != preset {
                    self.remember(format!("{} preset", preset.label()), Some("preset"));
                    self.cfg.apply_preset(preset);
                    sanitize_config_for_hw(&mut self.cfg, &self.hw);
                    self.hero_kick += 1;
                    self.changed();
                }
            }
            Message::Undo => {
                if let Some(step) = self.undo.pop() {
                    restore_settings(&mut self.cfg, step.before);
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                    self.set_toast(format!("Undid {}.", step.label), ToastKind::Info);
                    self.changed();
                }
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
                self.remember(format!("{action} key"), Some(&action));
                let t = bind.trim();
                let bind = if t.is_empty() { "none" } else { t };
                self.cfg.keybinds.insert(action, bind.to_string());
                self.changed();
            }
            Message::ResetKeybinds => {
                self.remember("key binding reset", None);
                reset_keybinds_to_default(&mut self.cfg);
                self.set_toast("Key bindings are back to their defaults.", ToastKind::Success);
                self.changed();
            }
            Message::ResetExperimental => {
                self.remember("engine override reset", None);
                for ov in ENGINE_OVERRIDES {
                    store_default(&mut self.cfg, ov.key);
                }
                self.set_toast("Engine overrides cleared.", ToastKind::Success);
                self.changed();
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
                self.hovered_setting = Some(key);
            }
            Message::SetExtraIni(k, v) => {
                self.remember(setting_label(&k), Some(&k));
                if apply_setting_value(&mut self.cfg, &k, &v) {
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                }
                sanitize_config_for_hw(&mut self.cfg, &self.hw);
                self.changed();
            }
            Message::ResetSetting(key) => {
                self.remember(setting_label(key), Some(key));
                if reset_setting_for_hw(&mut self.cfg, &self.hw, key) {
                    self.rpc.reconfigure(rpc_config_from(&self.cfg));
                }
                self.changed();
            }
            Message::ResetSettingsSection(sec) => {
                self.remember(format!("{} reset", sec.pro_label()), None);
                if sec == SettingsSection::Controls {
                    reset_keybinds_to_default(&mut self.cfg);
                }
                if sec == SettingsSection::Advanced {
                    for ov in ENGINE_OVERRIDES {
                        store_default(&mut self.cfg, ov.key);
                    }
                }
                // Paths point at the player's own files; a reset keeps them.
                for spec in ALL_SETTINGS
                    .iter()
                    .filter(|s| s.section == sec && s.kind != SettingKind::Path && s.key != "preset")
                {
                    reset_setting_for_hw(&mut self.cfg, &self.hw, spec.key);
                }
                if sec == SettingsSection::Graphics {
                    self.cfg.apply_preset(QualityPreset::Good);
                    sanitize_config_for_hw(&mut self.cfg, &self.hw);
                }
                self.rpc.reconfigure(rpc_config_from(&self.cfg));
                self.set_toast(format!("{} settings are back to their defaults.", sec.pro_label()), ToastKind::Success);
                self.changed();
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
                self.remember(setting_label(key), Some(key));
                let val = path.to_string_lossy().into_owned();
                let _ = apply_setting_value(&mut self.cfg, key, &val);
                self.changed();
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
                if self.is_game_running() {
                    self.set_toast("The game is already running.", ToastKind::Info);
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
                        self.game_started_unix = Some(unix_now());
                        self.anim.finish();
                        self.push_rpc();
                        let minimize = match self.window_id {
                            Some(id) if self.cfg.auto_minimize => window::minimize(id, true),
                            _ => Task::none(),
                        };
                        return Task::batch([watch_game(child), minimize]);
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastKind::Error),
                }
            }
            Message::RestartApp => {
                if self.is_game_running() {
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
                self.checking_releases = true;
                self.dl_message = None;
                return Task::perform(
                    async { fetch_releases().await.map_err(|e| e.to_string()) },
                    Message::ReleasesLoaded,
                );
            }
            Message::ReleasesLoaded(Ok(list)) => {
                self.checking_releases = false;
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
                self.dl_message = None;
                self.releases = list;
            }
            Message::ReleasesLoaded(Err(err)) => {
                self.checking_releases = false;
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
                    return self.handle(Message::StartDownload(rel));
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
                self.dl_message = Some(if self.is_game_running() {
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
                    if !self.is_game_running() {
                        write_updated_marker(&self.paths.victory_home, &tag);
                        self.pending_restart_tag = Some(tag);
                        self.persist();
                        return self.handle(Message::RestartApp);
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
            Message::RefreshSaves => return self.refresh_saves(),
            Message::SavesLoaded(cur, list) => {
                self.active_saves = cur;
                self.save_backups = list;
                self.saves_loaded = true;
            }
            Message::BackupSavesNow => {
                if self.save_busy || self.is_game_running() {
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
            Message::AskSaveAction(action) => self.pending_save_action = action,
            Message::RestoreSaveBackup(id) => {
                self.pending_save_action = None;
                if self.save_busy || self.is_game_running() {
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
                self.pending_save_action = None;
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
                self.persist_pending();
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
                if self.save_busy || self.is_game_running() {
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
                return self.refresh_saves();
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let p = self.anim.palette;

        let drag_band = mouse_area(
            row![
                canvas(BrandMark { palette: p }).width(20).height(20),
                text("VIctory-MA").size(17).font(FONT_PIXEL).color(c3(p.ink_1)),
                Space::new().width(Length::Fill),
            ]
            .spacing(10)
            .padding(Padding::from([0, 20]))
            .height(44)
            .align_y(Alignment::Center),
        )
        .on_press(Message::DragWindow)
        .on_double_click(Message::ToggleMaximize);

        let caption = |glyph, close, message| {
            tactile(p, icon(glyph, 16.0), caption_skin(p, close))
                .width(34)
                .height(34)
                .inset(4.0)
                .pointer_only()
                .on_press_maybe(message)
        };
        let notch = stack![
            canvas(NotchBackdrop { palette: p }).width(128).height(36),
            row![
                caption(Glyph::Minimize, false, (!self.hw.is_hyprland).then_some(Message::MinimizeWindow)),
                caption(
                    if self.maximized { Glyph::Restore } else { Glyph::Maximize },
                    false,
                    Some(Message::ToggleMaximize)
                ),
                caption(Glyph::Close, true, Some(Message::CloseWindow)),
            ]
            .padding(Padding { left: 20.0, ..Padding::ZERO }),
        ];
        let topbar = row![drag_band, notch].height(44).align_y(Alignment::Start);

        let page: Element<'_, Message> = match self.tab {
            DeckTab::Play => views::play::view(self, p),
            DeckTab::Saves => views::saves::view(self, p),
            DeckTab::Downloads => views::downloads::view(self, p),
            DeckTab::Settings => views::settings::view(self, p),
        };
        let page = reveal(
            container(page).padding(Padding { top: 4.0, right: 20.0, bottom: 0.0, left: 20.0 }),
            self.tab as u64,
            c3(p.bg_canvas),
        );

        let tab = |label: &'static str, target| {
            Stop::new(text(label).size(T_LABEL).font(FONT_PIXEL), Message::SwitchTab(target))
        };
        let news = self.available_update.is_some() || self.pending_restart_tag.is_some();
        let dock = row![
            PresetRail::new(
                p,
                RailLook::Solid,
                vec![
                    tab("PLAY", DeckTab::Play),
                    tab("SAVES", DeckTab::Saves),
                    tab("UPDATES", DeckTab::Downloads).badge(news),
                    tab("SETTINGS", DeckTab::Settings),
                ],
                Some(self.tab as usize),
            )
            .slot(36.0, 20.0)
            .frame(4.0, R_CARD),
            container(self.footer_status(p)).width(Length::Fill).align_x(Alignment::End),
        ]
        .spacing(20)
        .padding(Padding { top: 12.0, right: 20.0, bottom: 16.0, left: 20.0 })
        .align_y(Alignment::Center);

        let shell = container(column![topbar, page, dock])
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

    /// Right end of the dock: the last message, or the folder being launched.
    fn footer_status(&self, p: Palette) -> Element<'_, Message> {
        let Some(toast) = &self.status_toast else {
            let folder = self.cfg.game_dir.as_ref().map(|d| views::parts::short_path(d, 46)).unwrap_or_default();
            return text(folder).size(T_SMALL).font(FONT_MONO).color(c3(p.ink_3)).into();
        };
        let (tint, glyph) = match toast.kind {
            ToastKind::Success => (p.accent, Glyph::Check),
            ToastKind::Info => (p.ink_2, Glyph::ChevronRight),
            ToastKind::Error => (p.partner_soft, Glyph::Alert),
        };
        row![
            icon(glyph, 14.0).colour(c3(tint)),
            text(&toast.text).size(T_SMALL).font(FONT_MONO).color(c3(tint)),
            tactile(p, icon(Glyph::Close, 12.0), bare_skin(p, p.ink_1))
                .width(CONTROL_H - 6.0)
                .height(CONTROL_H - 6.0)
                .on_press(Message::DismissToast),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    }
}

/// Runs `message` once, `delay` from now. One-shot on purpose: a repeating
/// subscription redraws the window on every tick for as long as it lives.
fn after(delay: Duration, message: Message) -> Task<Message> {
    Task::perform(async move { tokio::time::sleep(delay).await }, move |()| message.clone())
}

/// Reports the game's exit from a thread that does nothing but wait for it.
///
/// Not `spawn_blocking`: the runtime joins its blocking threads when the
/// launcher closes, which would hold the window's process open until the game
/// ends too.
fn watch_game(mut child: Child) -> Task<Message> {
    let (done, exited) = oneshot::channel();
    let started = Instant::now();
    let _ = std::thread::Builder::new().name("victory-ui-game".into()).spawn(move || {
        let _ = done.send(child.wait().ok().and_then(|status| status.code()));
    });
    Task::perform(exited, move |code| Message::GameExited {
        code: code.ok().flatten(),
        ran_secs: started.elapsed().as_secs(),
    })
}

/// The window and keyboard events the launcher acts on. Everything else is
/// dropped here: each message redraws the window, and moving it alone sends
/// hundreds.
fn relevant_event(event: Event, status: event::Status, id: window::Id) -> Option<Message> {
    match event {
        Event::Window(
            ev @ (window::Event::Resized(_)
            | window::Event::Rescaled(_)
            | window::Event::CloseRequested
            | window::Event::Focused
            | window::Event::Unfocused),
        ) => Some(Message::WindowEvent(id, ev)),
        Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
            if status == event::Status::Ignored =>
        {
            match key.as_ref() {
                Key::Named(Named::Tab) if modifiers.shift() => Some(Message::FocusPrevious),
                Key::Named(Named::Tab) => Some(Message::FocusNext),
                Key::Named(Named::Escape) => Some(Message::Escape),
                Key::Character(c) if modifiers.command() => match c {
                    "1" => Some(Message::SwitchTab(DeckTab::Play)),
                    "2" => Some(Message::SwitchTab(DeckTab::Saves)),
                    "3" => Some(Message::SwitchTab(DeckTab::Downloads)),
                    "4" => Some(Message::SwitchTab(DeckTab::Settings)),
                    "f" => Some(Message::FocusSearch),
                    "z" => Some(Message::Undo),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// Client size a new window is asked for, in 96-DPI units.
fn window_size(cfg: &DeckConfig) -> Size {
    let user = f32::from(cfg.ui_scale_pct) / 100.0;
    Size::new(cfg.window.width * user, cfg.window.height * user)
}

/// Interface scale for a window of `native` size (96-DPI units).
///
/// The player's own setting, times a step up on windows much larger than the
/// screens are composed for, so a maximized 1440p or 4K window shows the same
/// layout larger instead of a small one adrift. Never so large that the layout
/// falls below its minimum size and clips.
fn ui_scale(native: Size, user_pct: u16) -> f32 {
    let user = (f32::from(user_pct) / 100.0).clamp(0.85, 1.5);
    let roomy = (native.width / ROOMY.width).min(native.height / ROOMY.height);
    let auto = ((roomy * 8.0).floor() / 8.0).clamp(1.0, 2.5);
    let fits = (native.width / MIN_WIN_W).min(native.height / MIN_WIN_H);
    (user * auto).min(fits.max(0.6))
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

/// Name of a setting for messages.
fn setting_label(key: &str) -> String {
    let known = ALL_SETTINGS.iter().map(|s| (s.key, s.label));
    let overrides = ENGINE_OVERRIDES.iter().map(|o| (o.key, o.label));
    known.chain(overrides).find(|(k, _)| *k == key).map_or(key, |(_, label)| label).to_owned()
}

fn reset_keybinds_to_default(cfg: &mut DeckConfig) {
    // Unbound actions are written as `none`: `bindings.ini` is patched line by
    // line, so an action left out would keep its old key there.
    for act in KEYBIND_GROUPS.iter().flat_map(|g| g.actions) {
        cfg.keybinds.insert(act.key.to_string(), act.default_bind.to_string());
    }
}

/// Puts an untyped setting back to its default in `extra_ini`.
///
/// The INI files are patched key by key and read back on the next start. An
/// entry merely removed here keeps its old line in the file, so the game goes
/// on using it and the launcher shows it again. Keys that live in a file are
/// therefore written back as their default; only launch variables, which exist
/// nowhere else, are dropped.
fn store_default(cfg: &mut DeckConfig, key: &str) {
    if ENGINE_SETTINGS_KEYS.contains(&key) {
        cfg.extra_ini.insert(key.into(), "default".into());
    } else if BINDINGS_PREF_KEYS.contains(&key) || key == "perfOverlay" {
        let default = ALL_SETTINGS.iter().find(|s| s.key == key).map_or("off", |s| s.default_val);
        cfg.extra_ini.insert(key.into(), default.into());
    } else {
        cfg.extra_ini.remove(key);
    }
}

/// Returns whether `key` is supported on the detected GPU hardware.
pub fn setting_supported(hw: &HardwareSpecs, key: &str) -> bool {
    match setting_hw_req(key) {
        HardwareReq::Any => true,
        HardwareReq::Nvidia => hw.is_nvidia(),
        HardwareReq::NvidiaRtx => hw.supports_dlss(),
        HardwareReq::Amd => hw.is_amd(),
    }
}

/// Hardware-appropriate default value for `spec` (e.g. `"fsr"` on AMD RX,
/// `"xess"` on Intel, `"dlss"` on NVIDIA RTX).
pub fn hw_default_val(hw: &HardwareSpecs, spec: &SettingSpec) -> &'static str {
    match spec.key {
        "upscaler" => hw.default_upscaler_str(),
        "reflex" if !hw.supports_reflex() => "off",
        "anti_lag" if !hw.supports_antilag2() => "off",
        _ => spec.default_val,
    }
}

/// Filters `opts` for choice setting `key` down to values supported by `hw`.
pub fn hw_choices(
    hw: &HardwareSpecs,
    cfg: &DeckConfig,
    key: &str,
    opts: &'static [&'static str],
) -> Vec<&'static str> {
    match key {
        "upscaler" | "frame_generator" if !hw.supports_dlss() => opts
            .iter()
            .copied()
            .filter(|&o| !o.eq_ignore_ascii_case("dlss"))
            .collect(),
        "frame_generation" => {
            let unlocker = cfg.mfg_unlocker_path.as_ref().is_some_and(|p| p.is_file());
            let max_fg = hw.max_fg_mult(unlocker);
            opts.iter()
                .copied()
                .filter(|&o| {
                    if o.eq_ignore_ascii_case("off") {
                        return true;
                    }
                    o.trim_end_matches('x')
                        .parse::<u8>()
                        .is_ok_and(|n| n <= max_fg)
                })
                .collect()
        }
        _ => opts.to_vec(),
    }
}

/// Coerces any incompatible vendor settings in `cfg` to safe, supported values
/// for `hw` (for instance when moving a config from an RTX GPU to an AMD RX GPU
/// or booting on a fresh non-NVIDIA machine where `DeckConfig::default()` starts
/// with `Upscaler::Dlss`).
pub fn sanitize_config_for_hw(cfg: &mut DeckConfig, hw: &HardwareSpecs) {
    if !hw.supports_dlss() {
        if matches!(cfg.upscaler, Upscaler::Dlss | Upscaler::Nis) {
            cfg.upscaler = if hw.is_intel() {
                Upscaler::Xess
            } else {
                Upscaler::Fsr
            };
        }
        if cfg
            .extra_ini
            .get("frame_generator")
            .is_some_and(|v| v.eq_ignore_ascii_case("dlss"))
        {
            cfg.extra_ini.insert("frame_generator".into(), "default".into());
        }
        for rtx_engine_toggle in ["ray_reconstruction", "neural_rendering", "frame_warp"] {
            if cfg
                .extra_ini
                .get(rtx_engine_toggle)
                .is_some_and(|v| toggle_is_on(v, "off"))
            {
                cfg.extra_ini.insert(rtx_engine_toggle.into(), "off".into());
            }
        }
        for rtx_env in [
            "rawReflections",
            "rrGlassGuides",
            "rrFireflyDamper",
            "neural_rendering_scale",
            "frame_warp_reach",
            "dlssPreset",
            "dlssInt8",
        ] {
            cfg.extra_ini.remove(rtx_env);
        }
    }
    if !hw.supports_nv_driver_profile() {
        cfg.extra_ini.remove("driverProfile");
    }
    if !hw.supports_reflex()
        && cfg
            .extra_ini
            .get("reflex")
            .is_some_and(|v| !v.eq_ignore_ascii_case("off") && !v.eq_ignore_ascii_case("default"))
    {
        cfg.extra_ini.insert("reflex".into(), "off".into());
    }
    if !hw.supports_antilag2()
        && cfg
            .extra_ini
            .get("anti_lag")
            .is_some_and(|v| !v.eq_ignore_ascii_case("off") && !v.eq_ignore_ascii_case("default"))
    {
        cfg.extra_ini.insert("anti_lag".into(), "off".into());
    }
    let unlocker = cfg.mfg_unlocker_path.as_ref().is_some_and(|p| p.is_file());
    let max_fg = hw.max_fg_mult(unlocker);
    if cfg.frame_gen_mult > max_fg {
        cfg.frame_gen_mult = max_fg;
    }
}

/// Resets one setting or engine override using hardware-aware defaults; returns
/// whether Rich Presence needs reconfiguring.
fn reset_setting_for_hw(cfg: &mut DeckConfig, hw: &HardwareSpecs, key: &str) -> bool {
    let Some(spec) = ALL_SETTINGS.iter().find(|s| s.key == key) else {
        store_default(cfg, key);
        return false;
    };
    if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
        return false;
    }
    let default_val = hw_default_val(hw, spec);
    apply_typed(cfg, key, default_val).unwrap_or_else(|| {
        store_default(cfg, key);
        false
    })
}

/// Whether a setting differs from its hardware-aware default.
pub fn is_modified_for_hw(cfg: &DeckConfig, hw: &HardwareSpecs, spec: &SettingSpec) -> bool {
    if !setting_supported(hw, spec.key)
        || matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action)
    {
        return false;
    }
    let default_val = hw_default_val(hw, spec);
    let cur = effective_setting_value(cfg, spec.key, default_val);
    if spec.kind == SettingKind::Toggle {
        return toggle_is_on(&cur, default_val) != toggle_is_on(default_val, default_val);
    }
    !cur.eq_ignore_ascii_case(default_val)
}

/// Brings back the settings in `before`, keeping what is not a setting (where
/// the window and the game are) and writing defaults over keys set since.
fn restore_settings(cfg: &mut DeckConfig, before: DeckConfig) {
    let now = std::mem::replace(cfg, before);
    cfg.window = now.window;
    cfg.game_dir = now.game_dir;
    cfg.victory_exe = now.victory_exe;
    for key in now.extra_ini.keys() {
        if !cfg.extra_ini.contains_key(key) {
            store_default(cfg, key);
        }
    }
    for action in now.keybinds.into_keys() {
        let default = KEYBIND_GROUPS
            .iter()
            .flat_map(|g| g.actions)
            .find(|a| a.key == action)
            .map_or("none", |a| a.default_bind);
        cfg.keybinds.entry(action).or_insert_with(|| default.into());
    }
}

/// Whether a setting differs from its default.
pub fn is_modified(cfg: &DeckConfig, spec: &SettingSpec) -> bool {
    if matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action) {
        return false;
    }
    let cur = effective_setting_value(cfg, spec.key, spec.default_val);
    if spec.kind == SettingKind::Toggle {
        return toggle_is_on(&cur, spec.default_val) != toggle_is_on(spec.default_val, spec.default_val);
    }
    !cur.eq_ignore_ascii_case(spec.default_val)
}

/// The value of an engine override; `"default"` leaves it to the game.
pub fn override_value<'a>(cfg: &'a DeckConfig, key: &str) -> &'a str {
    cfg.extra_ini.get(key).map_or("default", String::as_str)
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
        // An explicit `default` in the file and no entry at all mean the same.
        _ => cfg
            .extra_ini
            .get(key)
            .filter(|v| !v.eq_ignore_ascii_case("default"))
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

/// Applies a value to a setting or engine override. Rows that only open a page
/// or run an action hold none and are ignored. Returns whether Rich Presence
/// needs reconfiguring.
pub fn apply_setting_value(cfg: &mut DeckConfig, key: &str, value: &str) -> bool {
    if let Some(spec) = ALL_SETTINGS.iter().find(|s| s.key == key)
        && matches!(spec.kind, SettingKind::Subview(_) | SettingKind::Action)
    {
        return false;
    }
    apply_typed(cfg, key, value).unwrap_or_else(|| {
        if value.trim().eq_ignore_ascii_case("default") {
            store_default(cfg, key);
        } else {
            cfg.extra_ini.insert(key.to_string(), value.trim().to_string());
        }
        false
    })
}

/// Applies `value` if `key` is one of `DeckConfig`'s own fields; `None` if it
/// lives in `extra_ini`.
fn apply_typed(cfg: &mut DeckConfig, key: &str, value: &str) -> Option<bool> {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_on = lower == "on" || lower == "true" || lower == "1";
    let mut rpc_dirty = false;
    let mut custom_gfx = false;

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
                    118..=137 => 125,
                    _ => 150,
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
        _ => return None,
    }

    if custom_gfx {
        cfg.preset = QualityPreset::Custom;
    }
    Some(rpc_dirty)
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
        large_image: deck_rpc::DEFAULT_LARGE_IMAGE.into(),
    }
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
