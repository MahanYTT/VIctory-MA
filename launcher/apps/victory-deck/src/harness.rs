//! Offscreen layout and render harness for the launcher's screens.
//!
//! Builds a real [`App`] over a scratch profile (never the player's config or
//! saves), lays the real `view()` tree out at a given logical size and, where a
//! GPU adapter answers, draws it through the same `wgpu` renderer the window
//! uses. Tests return early when there is no adapter, so a bare CI runner passes.

use crate::theme::FONT_BODY;
use crate::{App, LaunchHost, Message};
use deck_config::DeckPaths;
use deck_core::DeckConfig;
use deck_hw::{GpuVendor, HardwareSpecs};
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Headless};
use iced::advanced::widget::{Id, Operation, Tree};
use iced::advanced::{Renderer as _, Shell, clipboard};
use iced::{Color, Event, Pixels, Point, Rectangle, Size, Theme, mouse, window};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

static NEXT_PROFILE: AtomicU32 = AtomicU32::new(0);

/// A throwaway `VICTORY_HOME` with a stand-in game folder.
pub fn scratch_paths() -> DeckPaths {
    let n = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("victory-deck-test-{}-{n}", std::process::id()));
    DeckPaths {
        data_dir: home.join("data"),
        cache_dir: home.join("cache"),
        logs_dir: home.join("logs"),
        deck_config_path: home.join("deck.json"),
        settings_ini_path: home.join("data").join("settings.ini"),
        bindings_ini_path: home.join("bindings.ini"),
        victory_toml_path: home.join("victory.toml"),
        default_victory_exe: home.join("bin").join("victory.exe"),
        rpc_status_path: home.join("rpc").join("status.json"),
        victory_home: home,
    }
}

pub fn sample_app() -> App {
    let paths = scratch_paths();
    let cfg = DeckConfig {
        rpc_discord_enabled: false,
        rpc_local_enabled: false,
        game_dir: Some(PathBuf::from("D:/Games/Title")),
        ..DeckConfig::default()
    };
    let hw = HardwareSpecs {
        gpu_name: "NVIDIA GeForce RTX 5070 Ti Laptop GPU".into(),
        gpu_vendor: GpuVendor::Nvidia,
        vram_mb: 12_282,
        ram_mb: 32_490,
        cpu_brand: "AMD Ryzen 9 9955HX3D 16-Core Processor".into(),
        logical_cpus: 32,
        cpu_mhz: Some(2500),
        has_avx2: true,
        os_label: "Windows".into(),
        is_hyprland: false,
        nvidia_shader_heap_mb: Some(512),
    };
    let host = LaunchHost {
        embedded_build: Some("v2026.12.23-ma.2".into()),
        ..LaunchHost::default()
    };
    App::assemble(paths, cfg, hw, &host)
}

/// Ten seconds at 60 Hz: whatever still moves then never stops.
const MAX_FRAMES: u32 = 600;

pub struct Stage {
    pub renderer: iced::Renderer,
}

impl Stage {
    /// `None` when the machine has no adapter to draw on.
    pub fn new() -> Option<Self> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        let renderer = rt.block_on(<iced::Renderer as Headless>::new(FONT_BODY, Pixels(16.0), None))?;
        let mut fonts = iced::advanced::graphics::text::font_system()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        for bytes in crate::theme::FONT_FILES {
            fonts.load_font((*bytes).into());
        }
        Some(Self { renderer })
    }

    /// Runs the live tree at 60 Hz until nothing in it asks for another frame,
    /// then returns its image.
    pub fn shoot(&mut self, app: &App, size: Size, scale: f32) -> Vec<u8> {
        let mut ui = Ui::new(self, app, size);
        ui.settle(self);
        ui.draw(self, app);
        let px = Size::new((size.width * scale).round() as u32, (size.height * scale).round() as u32);
        Headless::screenshot(&mut self.renderer, px, scale, Color::BLACK)
    }
}

/// One built screen with its widget state, driven event by event.
struct Ui<'a> {
    root: iced::Element<'a, Message>,
    tree: Tree,
    node: layout::Node,
    viewport: Rectangle,
    cursor: mouse::Cursor,
    now: Instant,
    messages: Vec<Message>,
}

impl<'a> Ui<'a> {
    fn new(stage: &Stage, app: &'a App, size: Size) -> Self {
        let mut root = app.view();
        let mut tree = Tree::new(&root);
        let node = root.as_widget_mut().layout(&mut tree, &stage.renderer, &layout::Limits::new(Size::ZERO, size));
        Self {
            root,
            tree,
            node,
            viewport: Rectangle::with_size(size),
            cursor: mouse::Cursor::Unavailable,
            now: Instant::now(),
            messages: Vec::new(),
        }
    }

    /// Feeds one event; returns when the tree wants to be drawn again.
    fn send(&mut self, stage: &Stage, event: &Event) -> window::RedrawRequest {
        let mut shell = Shell::new(&mut self.messages);
        self.root.as_widget_mut().update(
            &mut self.tree,
            event,
            Layout::new(&self.node),
            self.cursor,
            &stage.renderer,
            &mut clipboard::Null,
            &mut shell,
            &self.viewport,
        );
        shell.redraw_request()
    }

    fn frame(&mut self, stage: &Stage) -> window::RedrawRequest {
        self.now += std::time::Duration::from_micros(16_667);
        self.send(stage, &Event::Window(window::Event::RedrawRequested(self.now)))
    }

    /// Frames drawn until the tree is still.
    fn settle(&mut self, stage: &Stage) -> u32 {
        (1..MAX_FRAMES).find(|_| self.frame(stage) != window::RedrawRequest::NextFrame).unwrap_or(MAX_FRAMES)
    }

    fn point_at(&mut self, stage: &Stage, at: Point) {
        self.cursor = mouse::Cursor::Available(at);
        self.send(stage, &Event::Mouse(mouse::Event::CursorMoved { position: at }));
    }

    fn draw(&mut self, stage: &mut Stage, app: &App) {
        let theme = if app.anim.palette.is_dark { Theme::Dark } else { Theme::Light };
        let style = renderer::Style { text_color: app.app_style(&theme).text_color };
        stage.renderer.reset(self.viewport);
        self.root.as_widget().draw(
            &self.tree,
            &mut stage.renderer,
            &theme,
            &style,
            Layout::new(&self.node),
            self.cursor,
            &self.viewport,
        );
    }

    fn operate(&mut self, stage: &Stage, operation: &mut dyn Operation) {
        self.root.as_widget_mut().operate(&mut self.tree, Layout::new(&self.node), &stage.renderer, operation);
    }

    /// Every text outside a scroller, where running over an edge means it is
    /// cut off for good.
    fn fixed_texts(&mut self, stage: &Stage) -> Vec<(String, Rectangle)> {
        let mut found = Texts::default();
        self.operate(stage, &mut found);
        found.texts
    }
}

#[derive(Default)]
struct Texts {
    texts: Vec<(String, Rectangle)>,
    scrolled: bool,
}

impl Operation for Texts {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let outer = std::mem::take(&mut self.scrolled);
        if !outer {
            operate(self);
        }
        self.scrolled = false;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _content: Rectangle,
        _translation: iced::Vector,
        _state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        self.scrolled = true;
    }

    fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
        if !text.trim().is_empty() {
            self.texts.push((text.to_owned(), bounds));
        }
    }
}

#[test]
fn nothing_is_cut_off_or_overlaps_at_any_window_size() {
    let Some(stage) = Stage::new() else {
        return;
    };
    for (name, build) in scenes() {
        for (suffix, native, _) in SIZES {
            for ui_pct in [90, 100, 125, 150] {
                let mut app = build();
                app.native = *native;
                app.cfg.ui_scale_pct = ui_pct;
                let size = app.viewport();
                let texts = Ui::new(&stage, &app, size).fixed_texts(&stage);
                assert!(texts.len() > 8, "{name}{suffix}: found only {} texts", texts.len());
                // A column out of room squeezes what is left of it to nothing
                // instead of running over, so also hold every text to the
                // height it takes when there is room to spare.
                let roomy = Ui::new(&stage, &app, Size::new(size.width, size.height + 4000.0)).fixed_texts(&stage);
                for ((text, at), (_, full)) in texts.iter().zip(&roomy) {
                    let short = full.height - at.height;
                    assert!(short < 0.5, "{name}{suffix} at {ui_pct}%: {text:?} is cut by {short} px");
                }
                let inside = Rectangle::with_size(size).expand(0.5);
                for (i, (text, at)) in texts.iter().enumerate() {
                    let place = format!("{name}{suffix} at {ui_pct}%: {text:?} {at:?}");
                    assert!(at.is_within(&inside), "outside {size:?}: {place}");
                    for (other, there) in &texts[..i] {
                        let hit = at.shrink(1.0).intersection(&there.shrink(1.0));
                        assert!(hit.is_none(), "{place} overlaps {other:?} {there:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn every_screen_comes_to_rest_and_then_draws_nothing() {
    let Some(stage) = Stage::new() else {
        return;
    };
    for (name, build) in scenes() {
        let mut app = build();
        let moving = app.downloading;
        assert!(!app.wants_frames(), "{name}: the application asks for frames");
        let mut ui = Ui::new(&stage, &app, app.viewport());
        let frames = ui.settle(&stage);
        assert_eq!(frames == MAX_FRAMES, moving, "{name}: {frames} frames");
        if !moving {
            assert_eq!(ui.frame(&stage), window::RedrawRequest::Wait, "{name}: woke up by itself");
        }
        assert!(ui.messages.is_empty(), "{name}: idle frames sent {:?}", ui.messages);
        drop(ui);

        // In the background even a running transfer holds still.
        app.is_focused = false;
        let mut ui = Ui::new(&stage, &app, app.viewport());
        assert!(ui.settle(&stage) < 60, "{name}: animates in the background");
    }
}

#[test]
fn play_answers_hover_press_and_click() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let app = installed_app();
    // Stand in for the installed launcher, so the key is live.
    let exe = app.paths.default_victory_exe.clone();
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"stand-in").unwrap();
    let mut ui = Ui::new(&stage, &app, app.viewport());
    ui.settle(&stage);

    let key = ui.fixed_texts(&stage).into_iter().filter(|(t, _)| t == "PLAY").map(|(_, at)| at.center());
    let key = key.max_by(|a, b| a.x.total_cmp(&b.x)).expect("the PLAY key");
    ui.point_at(&stage, key);
    assert_eq!(ui.frame(&stage), window::RedrawRequest::NextFrame, "no hover motion");
    assert!(ui.messages.iter().any(|m| matches!(m, Message::KickHero)));
    ui.settle(&stage);
    ui.messages.clear();

    ui.send(&stage, &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)));
    assert_eq!(ui.frame(&stage), window::RedrawRequest::NextFrame, "no press motion");
    assert!(ui.messages.is_empty(), "fired before the button came up");
    ui.send(&stage, &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)));
    assert!(matches!(ui.messages[..], [Message::PlayClicked]), "{:?}", ui.messages);

    // Pressing and sliding off is how one changes one's mind.
    ui.messages.clear();
    ui.send(&stage, &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)));
    ui.point_at(&stage, Point::new(4.0, 400.0));
    ui.send(&stage, &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)));
    assert!(!ui.messages.iter().any(|m| matches!(m, Message::PlayClicked)));
    let _ = std::fs::remove_dir_all(&app.paths.victory_home);
}

#[test]
fn frames_stop_in_the_background_and_while_the_game_runs() {
    let mut app = sample_app();
    assert!(!app.wants_frames());
    let _ = app.update(Message::SetExtraIni("theme".into(), "light".into()));
    assert!(app.wants_frames(), "the theme does not cross-fade");
    let id = window::Id::unique();
    let _ = app.update(Message::WindowEvent(id, window::Event::Unfocused));
    assert!(!app.wants_frames());
    assert!(!app.anim.palette.is_dark, "left between two palettes");

    let _ = app.update(Message::WindowEvent(id, window::Event::Focused));
    app.game_started_unix = Some(1);
    let _ = app.update(Message::SetExtraIni("theme".into(), "dark".into()));
    assert!(!app.wants_frames() && app.anim.palette.is_dark);
    let _ = std::fs::remove_dir_all(&app.paths.victory_home);
}

#[test]
fn undo_takes_back_one_change_at_a_time_and_on_disk_too() {
    let mut app = sample_app();
    app.cfg.game_dir = None;
    app.persist();
    let set = |app: &mut App, k: &str, v: &str| drop(app.update(Message::SetExtraIni(k.into(), v.into())));
    set(&mut app, "draw_scale", "90%");
    set(&mut app, "draw_scale", "100%");
    set(&mut app, "tessellation", "high");
    app.persist();
    app.cfg.window.width = 1300.0;

    let _ = app.update(Message::Undo);
    assert_eq!(crate::override_value(&app.cfg, "tessellation"), "default");
    assert_eq!(app.cfg.draw_scale_pct, 100);
    let _ = app.update(Message::Undo);
    assert_eq!(app.cfg.draw_scale_pct, 80, "a dragged slider is one step");
    assert_eq!(app.cfg.preset, deck_core::QualityPreset::Good);
    assert_eq!(app.cfg.window.width, 1300.0, "undo moved the window");
    assert!(app.undo_label().is_none());

    app.persist();
    let reopened = deck_config::load_config(&app.paths);
    assert_eq!(crate::override_value(&reopened, "tessellation"), "default");
    assert_eq!(reopened.draw_scale_pct, 80);
    let _ = std::fs::remove_dir_all(&app.paths.victory_home);
}

/// Whatever the editor offers has to be what is then stored and shown.
#[test]
fn every_offered_option_can_be_chosen() {
    use deck_core::settings::{ALL_SETTINGS, SettingKind};
    for spec in ALL_SETTINGS {
        let SettingKind::Choice(options) = spec.kind else {
            continue;
        };
        for option in options {
            let mut cfg = DeckConfig::default();
            crate::apply_setting_value(&mut cfg, spec.key, option);
            let shown = crate::effective_setting_value(&cfg, spec.key, spec.default_val);
            assert_eq!(shown, *option, "{}", spec.key);
        }
    }
}

#[test]
fn the_layout_always_gets_its_minimum_room() {
    for (w, h) in [(860.0, 580.0), (1120.0, 700.0), (1920.0, 1032.0), (2560.0, 1392.0), (3840.0, 2112.0)] {
        for pct in [90, 100, 110, 125, 150] {
            let scale = crate::ui_scale(Size::new(w, h), pct);
            assert!(w / scale > 859.9 && h / scale > 579.9, "{w}x{h} at {pct}%: scale {scale}");
        }
    }
    assert_eq!(crate::ui_scale(Size::new(1120.0, 700.0), 100), 1.0);
    assert!(crate::ui_scale(Size::new(2560.0, 1392.0), 100) > 1.4);
}

/// How long the processor works on one frame. Run in release:
/// `cargo test --release -p victory-deck frame_cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check"]
fn frame_cost() {
    let Some(mut stage) = Stage::new() else {
        return;
    };
    for (name, build) in scenes() {
        for (suffix, native, dpi) in SIZES {
            let mut app = build();
            app.native = *native;
            let size = app.viewport();
            let t = Instant::now();
            let mut ui = Ui::new(&stage, &app, size);
            let built = t.elapsed();
            let t = Instant::now();
            for _ in 0..60 {
                ui.frame(&stage);
                ui.draw(&mut stage, &app);
            }
            let moving = t.elapsed().as_secs_f64() * 1e3 / 60.0;
            ui.settle(&stage);
            let still = {
                let t = Instant::now();
                for _ in 0..60 {
                    ui.draw(&mut stage, &app);
                }
                t.elapsed().as_secs_f64() * 1e3 / 60.0
            };
            println!(
                "{name:>26}{suffix:<8} dpi {dpi} build+layout {:5.2} ms  moving {moving:5.2} ms  still {still:5.2} ms",
                built.as_secs_f64() * 1e3
            );
        }
    }
}

/// Writes `<w>x<h>-<name>.rgba` files into `VICTORY_DECK_SHOTS`; a name in
/// `VICTORY_DECK_SCENE` draws only the scenes that contain it.
#[test]
#[ignore = "writes screenshots into the folder named by VICTORY_DECK_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("VICTORY_DECK_SHOTS").map(PathBuf::from) else {
        return;
    };
    let Some(mut stage) = Stage::new() else {
        return;
    };
    let only = std::env::var("VICTORY_DECK_SCENE").unwrap_or_default();
    std::fs::create_dir_all(&dir).unwrap();
    for (name, build) in scenes() {
        for (suffix, size, dpi) in SIZES {
            let name = format!("{name}{suffix}");
            if !name.contains(&only) {
                continue;
            }
            let mut app = build();
            app.native = *size;
            let scale = app.scale_factor();
            let logical = app.viewport();
            let rgba = stage.shoot(&app, logical, scale * dpi);
            let px = |v: f32| (v * scale * dpi).round() as u32;
            let file = format!("{}x{}-{name}.rgba", px(logical.width), px(logical.height));
            std::fs::write(dir.join(file), rgba).unwrap();
        }
    }
}

/// Window sizes the screens are drawn and checked at: default, smallest, a
/// maximized 1440p and 4K screen, and the smallest window on a 150% display.
const SIZES: &[(&str, Size, f32)] = &[
    ("", Size::new(1120.0, 700.0), 1.0),
    ("@min", Size::new(860.0, 580.0), 1.0),
    ("@1440p", Size::new(2560.0, 1392.0), 1.0),
    ("@4k", Size::new(3840.0, 2112.0), 1.0),
    ("@min150", Size::new(860.0, 580.0), 1.5),
];

fn themed(mut app: App, theme: deck_core::ThemeKind) -> App {
    app.cfg.theme = theme;
    app.anim.palette = deck_core::palette::Palette::for_theme(theme);
    app
}

fn on_tab(tab: deck_core::DeckTab) -> App {
    let mut app = sample_app();
    app.tab = tab;
    app
}

fn in_settings(section: deck_core::settings::SettingsSection) -> App {
    let mut app = on_tab(deck_core::DeckTab::Settings);
    app.settings_section = section;
    app
}

/// [`sample_app`] beside a stand-in game file, so the launch checks pass.
fn installed_app() -> App {
    let mut app = sample_app();
    // One folder for every test and run, so none is left behind per scene.
    let game = std::env::temp_dir().join("victory-deck-test-game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join(deck_core::GAME_EXE_NAME), b"stand-in").unwrap();
    app.cfg.game_dir = Some(game);
    app.checks = crate::RuntimeChecks {
        agility_ok: true,
        dlss_ok: true,
        fsr_ok: true,
        xess_ok: false,
        native_ok: false,
    };
    app
}

fn app_with_gpu(vendor: GpuVendor, gpu_name: &str, cfg: DeckConfig) -> App {
    let paths = scratch_paths();
    let hw = HardwareSpecs {
        gpu_name: gpu_name.into(),
        gpu_vendor: vendor,
        vram_mb: 16_384,
        ram_mb: 32_768,
        cpu_brand: "AMD Ryzen 7 9800X3D 8-Core Processor".into(),
        logical_cpus: 16,
        cpu_mhz: Some(4700),
        has_avx2: true,
        os_label: "Windows".into(),
        is_hyprland: false,
        nvidia_shader_heap_mb: (vendor == GpuVendor::Nvidia).then_some(2048),
    };
    let host = LaunchHost {
        embedded_build: Some("v2026.12.27-ma.1".into()),
        ..LaunchHost::default()
    };
    App::assemble(paths, cfg, hw, &host)
}

fn amd_rx_app() -> App {
    let cfg = DeckConfig {
        rpc_discord_enabled: false,
        rpc_local_enabled: false,
        game_dir: Some(PathBuf::from("D:/Games/Title")),
        ..DeckConfig::default()
    };
    let mut app = app_with_gpu(GpuVendor::Amd, "AMD Radeon RX 9070 XT", cfg);
    app.checks = crate::RuntimeChecks {
        agility_ok: true,
        dlss_ok: false,
        fsr_ok: true,
        xess_ok: false,
        native_ok: false,
    };
    app
}

fn release(tag: &str, date: &str, size: u64) -> deck_core::ReleaseInfo {
    deck_core::ReleaseInfo {
        tag: tag.into(),
        name: tag.into(),
        published_at: date.into(),
        body_summary: vec![
            "Smoother frame pacing under heavy texture streaming on 8 GB and 12 GB cards".into(),
            "Save import keeps the slots that an archive does not contain, as it should".into(),
            "Fixed a hang when alt-tabbing out of borderless with frame generation on…".into(),
        ],
        asset_name: "victory.exe".into(),
        asset_url: format!("https://github.com/o/r/releases/download/{tag}/victory.exe"),
        asset_size: size,
        sha256_url: Some("https://github.com/o/r/releases/download/x/SHA256SUMS.txt".into()),
    }
}

fn with_releases(mut app: App) -> App {
    app.tab = deck_core::DeckTab::Downloads;
    let list = vec![
        release("v2026.12.26-ma.1", "2026-12-26", 61_203_456),
        release("v2026.12.23-ma.2", "2026-12-23", 60_817_408),
        release("v2026.12.23-ma.1", "2026-12-23", 60_811_264),
        release("v2026.12.15-ma.3", "2026-12-15", 58_720_256),
    ];
    let _ = app.update(Message::ReleasesLoaded(Ok(list)));
    app
}

fn with_saves(mut app: App) -> App {
    use deck_config::saves::{ActiveSaves, SaveBackup};
    app.tab = deck_core::DeckTab::Saves;
    let now = deck_rpc::unix_now();
    let backup = |i: u64, reason: &str, ago: u64| SaveBackup {
        id: format!("saves-backup-v1-{i}"),
        path: PathBuf::new(),
        created_unix: now - ago,
        slots: 3,
        bytes: 4_812_800,
        reason: reason.into(),
        managed: true,
    };
    let active = ActiveSaves {
        path: PathBuf::new(),
        exists: true,
        slots: 3,
        bytes: 4_923_000,
        newest_unix: Some(now - 5400),
        label: Some("Chapter 4".into()),
    };
    let list = vec![
        backup(9, "Before import from community-100-percent-save.zip", 40),
        backup(8, "Manual backup", 7300),
        backup(7, "Before update to v2026.12.23-ma.2", 3 * 86_400),
        backup(6, "Manual backup", 6 * 86_400),
    ];
    let _ = app.update(Message::SavesLoaded(active, list));
    app
}

type Scene = (&'static str, fn() -> App);

fn scenes() -> Vec<Scene> {
    use deck_core::ThemeKind;
    use deck_core::settings::{SettingsSection, SettingsSubview};
    vec![
        ("play", || {
            let mut app = with_saves(installed_app());
            app.tab = deck_core::DeckTab::Play;
            app
        }),
        ("play-light", || themed(installed_app(), ThemeKind::MaLightMist)),
        ("play-missing-custom", || {
            let mut app = with_releases(sample_app());
            app.tab = deck_core::DeckTab::Play;
            let _ = app.update(Message::SetExtraIni("reflex".into(), "boost".into()));
            let _ = app.update(Message::SetExtraIni("upscaler_mode".into(), "ultra performance".into()));
            app
        }),
        ("play-running", || {
            let mut app = themed(installed_app(), ThemeKind::PhosphorAmber);
            app.game_started_unix = Some(1);
            app
        }),
        ("play-staged-running", || {
            let mut app = installed_app();
            app.embedded_build = Some("v2026.12.23-ma.12-dirty".into());
            app.pending_restart_tag = Some("v2026.12.26-ma.11".into());
            app.game_started_unix = Some(1);
            app
        }),
        ("saves", || {
            let mut app = with_saves(sample_app());
            app.last_undo_backup_id = Some("saves-backup-v1-9".into());
            app.pending_save_action = Some(crate::SaveAction::Restore("saves-backup-v1-7".into()));
            app
        }),
        ("saves-empty-light", || themed(on_tab(deck_core::DeckTab::Saves), ThemeKind::MaLightMist)),
        ("saves-import", || {
            let mut app = with_saves(sample_app());
            app.save_import_preview = Some(deck_config::saves::ImportPreview {
                source: PathBuf::new(),
                source_name: "community-100-percent-save.zip".into(),
                is_zip: true,
                incoming_slots: 3,
                replacing_slots: 1,
                keeping_slots: 2,
                adding_slots: 2,
                label: None,
                newest_unix: None,
                total_bytes: 3_400_000,
                source_slot_keys: Vec::new(),
                live_slot_keys: Vec::new(),
            });
            app
        }),
        ("updates", || with_releases(sample_app())),
        ("updates-downloading", || {
            let mut app = with_releases(sample_app());
            app.downloading = true;
            app.dl_total = 61_203_456;
            app.dl_bytes = 38_100_000;
            app.dl_progress = 0.6225;
            app.dl_bps = 11_400_000.0;
            app
        }),
        ("updates-confirm-light", || {
            let mut app = themed(with_releases(sample_app()), ThemeKind::MaLightMist);
            app.pending_confirm_update = Some(app.releases[2].clone());
            app
        }),
        ("settings", || {
            let mut app = in_settings(SettingsSection::Graphics);
            app.hovered_setting = Some("upscaler_mode");
            let _ = app.update(Message::SetExtraIni("ray_reconstruction".into(), "on".into()));
            let _ = app.update(Message::SetExtraIni("upscaler_sharpening".into(), "0.6".into()));
            app
        }),
        ("settings-display", || in_settings(SettingsSection::Display)),
        ("settings-controls", || in_settings(SettingsSection::Controls)),
        ("settings-launcher-light", || themed(in_settings(SettingsSection::Launcher), ThemeKind::MaLightMist)),
        ("settings-advanced", || {
            let mut app = in_settings(SettingsSection::Advanced);
            app.hovered_setting = Some("mipStreamingOpt");
            app
        }),
        ("settings-search", || {
            let mut app = in_settings(SettingsSection::Graphics);
            app.settings_search = "shadow".into();
            app.hovered_setting = Some("tessellation");
            app
        }),
        ("settings-keys", || {
            let mut app = in_settings(SettingsSection::Controls);
            app.settings_subview = SettingsSubview::Keybinds;
            let _ = app.update(Message::SetKeybind("Dive".into(), "V".into()));
            let _ = app.update(Message::SetExtraIni("sunAlphaRt".into(), "on".into()));
            app
        }),
        ("settings-overrides", || {
            let mut app = in_settings(SettingsSection::Advanced);
            app.settings_subview = SettingsSubview::Experimental;
            let _ = app.update(Message::SetExtraIni("water_quality".into(), "high".into()));
            app.hovered_setting = Some("water_quality");
            app
        }),
        ("play-amd-rx", amd_rx_app),
        ("settings-amd-rx", || {
            let mut app = amd_rx_app();
            app.tab = deck_core::DeckTab::Settings;
            app.settings_section = SettingsSection::Graphics;
            app
        }),
    ]
}

/// Every "back to default" the launcher offers must survive a restart: the INI
/// files are patched key by key, so a key merely dropped from memory keeps its
/// old line and comes back on the next boot (and the game still reads it).
#[test]
fn resets_survive_a_restart() {
    let reopen = |app: &App| deck_config::load_config(&app.paths);
    let value = |cfg: &DeckConfig, key: &str, def: &str| crate::effective_setting_value(cfg, key, def);

    let mut app = sample_app();
    app.cfg.game_dir = None;
    for (key, val) in [("tessellation", "high"), ("invertY", "on"), ("perfOverlay", "medium")] {
        let _ = app.update(Message::SetExtraIni(key.into(), val.into()));
    }
    for (action, bind) in [("MoveUp", "W"), ("MoveDown", "S"), ("MoveLeft", "A"), ("MoveRight", "D"), ("Sprint", "Z")] {
        let _ = app.update(Message::SetKeybind(action.into(), bind.into()));
    }
    app.persist();
    let cfg = reopen(&app);
    assert_eq!(value(&cfg, "tessellation", "default"), "high");
    assert_eq!(value(&cfg, "invertY", "off"), "on");

    let _ = app.update(Message::ResetExperimental);
    let _ = app.update(Message::ResetSetting("invertY"));
    let _ = app.update(Message::ResetSetting("perfOverlay"));
    let _ = app.update(Message::ResetKeybinds);
    app.persist();
    let cfg = reopen(&app);
    assert_eq!(value(&cfg, "tessellation", "default"), "default", "engine override came back");
    assert_eq!(value(&cfg, "invertY", "off"), "off", "bindings preference came back");
    assert_eq!(value(&cfg, "perfOverlay", "off"), "off", "overlay size came back");
    assert_eq!(cfg.keybinds.get("Sprint").map(String::as_str), Some("none"), "optional bind came back");
    let _ = std::fs::remove_dir_all(&app.paths.victory_home);
}

#[test]
fn hardware_aware_settings_match_detected_gpu() {
    use deck_core::Upscaler;
    use deck_core::settings::ALL_SETTINGS;

    const RTX_ONLY_KEYS: &[&str] = &[
        "ray_reconstruction",
        "rawReflections",
        "rrGlassGuides",
        "rrFireflyDamper",
        "neural_rendering",
        "neural_rendering_scale",
        "frame_warp",
        "frame_warp_reach",
        "dlssPreset",
        "dlssInt8",
        "mfgUnlocker",
    ];
    const NVIDIA_ALL_KEYS: &[&str] = &["reflex", "driverProfile"];

    // 1. AMD Radeon RX 9070 XT: no DLSS, no RR, no DLSS 5 (NR), no Reflex, no 3x/4x MFG;
    //    must show AMD Anti-Lag 2 and sanitize any stale NVIDIA config copied over.
    let mut dirty_rtx_cfg = DeckConfig {
        rpc_discord_enabled: false,
        rpc_local_enabled: false,
        upscaler: Upscaler::Dlss,
        frame_gen_mult: 4,
        ..DeckConfig::default()
    };
    dirty_rtx_cfg.extra_ini.insert("frame_generator".into(), "dlss".into());
    dirty_rtx_cfg.extra_ini.insert("ray_reconstruction".into(), "on".into());
    dirty_rtx_cfg.extra_ini.insert("neural_rendering".into(), "on".into());
    dirty_rtx_cfg.extra_ini.insert("frame_warp".into(), "on".into());
    dirty_rtx_cfg.extra_ini.insert("reflex".into(), "boost".into());
    dirty_rtx_cfg.extra_ini.insert("rawReflections".into(), "on".into());
    dirty_rtx_cfg.extra_ini.insert("rrGlassGuides".into(), "off".into());
    dirty_rtx_cfg.extra_ini.insert("dlssPreset".into(), "K".into());
    dirty_rtx_cfg.extra_ini.insert("dlssInt8".into(), "auto-precision".into());

    let amd = app_with_gpu(GpuVendor::Amd, "AMD Radeon RX 9070 XT", dirty_rtx_cfg);
    assert_eq!(amd.cfg.upscaler, Upscaler::Fsr);
    assert_eq!(amd.cfg.frame_gen_mult, 2);
    assert_eq!(amd.cfg.extra_ini.get("frame_generator").map(String::as_str), Some("default"));
    assert_eq!(amd.cfg.extra_ini.get("ray_reconstruction").map(String::as_str), Some("off"));
    assert_eq!(amd.cfg.extra_ini.get("neural_rendering").map(String::as_str), Some("off"));
    assert_eq!(amd.cfg.extra_ini.get("frame_warp").map(String::as_str), Some("off"));
    assert_eq!(amd.cfg.extra_ini.get("reflex").map(String::as_str), Some("off"));
    assert!(!amd.cfg.extra_ini.contains_key("rawReflections"));
    assert!(!amd.cfg.extra_ini.contains_key("rrGlassGuides"));
    assert!(!amd.cfg.extra_ini.contains_key("dlssPreset"));
    assert!(!amd.cfg.extra_ini.contains_key("dlssInt8"));

    let amd_keys: Vec<&str> = crate::views::settings::shown_settings(&amd, "").map(|s| s.key).collect();
    for key in RTX_ONLY_KEYS.iter().chain(NVIDIA_ALL_KEYS.iter()) {
        assert!(!amd_keys.contains(key), "AMD RX must hide NVIDIA setting {key}");
    }
    for must_show in ["anti_lag", "shadow_smoothing", "renderer", "stereoAudio", "uiPlane4k", "resizableBar"] {
        assert!(amd_keys.contains(&must_show), "AMD RX should show {must_show}");
    }
    assert_eq!(
        crate::hw_choices(&amd.hw, &amd.cfg, "upscaler", &["dlss", "fsr", "xess", "off"]),
        vec!["fsr", "xess", "off"]
    );
    assert_eq!(
        crate::hw_choices(&amd.hw, &amd.cfg, "frame_generator", &["default", "dlss", "fsr", "xess"]),
        vec!["default", "fsr", "xess"]
    );
    assert_eq!(
        crate::hw_choices(&amd.hw, &amd.cfg, "frame_generation", &["off", "2x", "3x", "4x"]),
        vec!["off", "2x"]
    );
    assert_eq!(crate::views::settings::format_choice_for("upscaler_mode", "native", false), "Native");
    assert_eq!(crate::views::settings::format_choice_for("upscaler_mode", "native", true), "Native (DLAA)");

    let upscaler_spec = ALL_SETTINGS.iter().find(|s| s.key == "upscaler").unwrap();
    assert!(!crate::is_modified_for_hw(&amd.cfg, &amd.hw, upscaler_spec));

    // 2. NVIDIA RTX 5070 Ti: shows all RTX + NVIDIA settings, hides Anti-Lag 2, allows 4x MFG.
    let rtx50 = app_with_gpu(
        GpuVendor::Nvidia,
        "NVIDIA GeForce RTX 5070 Ti",
        DeckConfig { rpc_discord_enabled: false, rpc_local_enabled: false, ..DeckConfig::default() },
    );
    let rtx50_keys: Vec<&str> = crate::views::settings::shown_settings(&rtx50, "").map(|s| s.key).collect();
    for key in RTX_ONLY_KEYS.iter().chain(NVIDIA_ALL_KEYS.iter()) {
        assert!(rtx50_keys.contains(key), "RTX 50 must show {key}");
    }
    assert!(!rtx50_keys.contains(&"anti_lag"), "NVIDIA must hide AMD Anti-Lag 2");
    assert_eq!(
        crate::hw_choices(&rtx50.hw, &rtx50.cfg, "frame_generation", &["off", "2x", "3x", "4x"]),
        vec!["off", "2x", "3x", "4x"]
    );

    // 3. NVIDIA RTX 4070 SUPER: caps FG at 2x without an MFG unlocker.
    let rtx40 = app_with_gpu(
        GpuVendor::Nvidia,
        "NVIDIA GeForce RTX 4070 SUPER",
        DeckConfig { rpc_discord_enabled: false, rpc_local_enabled: false, ..DeckConfig::default() },
    );
    assert_eq!(
        crate::hw_choices(&rtx40.hw, &rtx40.cfg, "frame_generation", &["off", "2x", "3x", "4x"]),
        vec!["off", "2x"]
    );

    // 4. NVIDIA GTX 1660 Ti: Reflex & driverProfile only, NO RTX features, NO Anti-Lag 2.
    let gtx = app_with_gpu(
        GpuVendor::Nvidia,
        "NVIDIA GeForce GTX 1660 Ti",
        DeckConfig { rpc_discord_enabled: false, rpc_local_enabled: false, ..DeckConfig::default() },
    );
    assert_eq!(gtx.cfg.upscaler, Upscaler::Fsr);
    let gtx_keys: Vec<&str> = crate::views::settings::shown_settings(&gtx, "").map(|s| s.key).collect();
    for key in RTX_ONLY_KEYS {
        assert!(!gtx_keys.contains(key), "GTX must hide RTX-only setting {key}");
    }
    assert!(gtx_keys.contains(&"reflex"));
    assert!(gtx_keys.contains(&"driverProfile"));
    assert!(!gtx_keys.contains(&"anti_lag"));

    // 5. Intel Arc B580: hides both NVIDIA & AMD vendor features, defaults to XeSS, allows 4x XeSS-FG.
    let arc = app_with_gpu(
        GpuVendor::Intel,
        "Intel(R) Arc(TM) B580 Graphics",
        DeckConfig { rpc_discord_enabled: false, rpc_local_enabled: false, ..DeckConfig::default() },
    );
    assert_eq!(arc.cfg.upscaler, Upscaler::Xess);
    let arc_keys: Vec<&str> = crate::views::settings::shown_settings(&arc, "").map(|s| s.key).collect();
    for key in RTX_ONLY_KEYS.iter().chain(NVIDIA_ALL_KEYS.iter()) {
        assert!(!arc_keys.contains(key), "Intel Arc must hide NVIDIA setting {key}");
    }
    assert!(!arc_keys.contains(&"anti_lag"), "Intel Arc must hide AMD Anti-Lag 2");
    assert_eq!(
        crate::hw_choices(&arc.hw, &arc.cfg, "frame_generation", &["off", "2x", "3x", "4x"]),
        vec!["off", "2x", "3x", "4x"]
    );

    for app in [amd, rtx50, rtx40, gtx, arc] {
        let _ = std::fs::remove_dir_all(&app.paths.victory_home);
    }
}
